//! The server side of PostgreSQL's streaming replication protocol for logical replication
//! (D1031): `IDENTIFY_SYSTEM`, `CREATE_REPLICATION_SLOT ... LOGICAL pgoutput`,
//! `DROP_REPLICATION_SLOT` and `START_REPLICATION SLOT ... LOGICAL`, streaming the changes the
//! engine captured (D1030) as `pgoutput` messages in `XLogData`, so a PostgreSQL subscription,
//! Debezium's PostgreSQL connector or `eggdb follow` can follow EggDB. With `streaming` on
//! (protocol 2 and up) a transaction larger than `logical_decoding_work_mem` is sent in stream
//! blocks before its stream commit; with `two_phase` on (protocol 3 and up) a transaction
//! committed by `COMMIT PREPARED` is sent with its prepare and its commit prepared (#318).

use crate::replication::{format_lsn, parse_lsn};
use eggdb_sql::logical_decoding::{
    DecodedChange, DecodedMessage, DecodedOperation, DecodedTransaction,
};
use eggdb_sql::{Session, SqlType, TimeZone, Value};
use std::collections::HashSet;

/// Microseconds from the Unix epoch to PostgreSQL's epoch, 2000-01-01.
const POSTGRES_EPOCH_MICROS: i64 = 946_684_800_000_000;
const PLUGIN: &str = "pgoutput";

/// A replication command of a `replication=database` connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplicationCommand {
    IdentifySystem,
    CreateSlot {
        name: String,
        export_snapshot: bool,
    },
    DropSlot {
        name: String,
    },
    StartReplication {
        slot: String,
        lsn: u64,
        options: Vec<(String, String)>,
    },
}

/// The highest `pgoutput` protocol version a subscriber may ask for: version 2 adds streamed
/// transactions, 3 two-phase ones and 4 parallel apply of streamed ones (D1243, #318).
pub(crate) const MOST_PROTOCOL_VERSION: u32 = 4;

const STREAMING_VERSION: u32 = 2;
const TWO_PHASE_VERSION: u32 = 3;
const PARALLEL_STREAMING_VERSION: u32 = 4;

/// PostgreSQL's default `logical_decoding_work_mem`, 64 MB: a transaction whose messages are
/// larger is streamed when the subscriber allows it.
const LOGICAL_DECODING_WORK_MEM: usize = 64 * 1024 * 1024;

/// The changes one stream block carries before its Stream Stop.
const STREAM_BLOCK_CHANGES: usize = 4096;

/// How a subscriber asked `START_REPLICATION` to send its changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputOptions {
    pub(crate) binary: bool,
    pub(crate) streaming: bool,
    pub(crate) two_phase: bool,
    pub(crate) messages: bool,
    /// Whether changes that came here from another server are left out (`origin 'none'`).
    pub(crate) skips_foreign_changes: bool,
    pub(crate) stream_above_bytes: usize,
}

fn switch(options: &[(String, String)], name: &str) -> Result<Option<bool>, String> {
    let Some((_, value)) = options.iter().find(|(key, _)| key == name) else {
        return Ok(None);
    };
    match value.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "yes" | "" => Ok(Some(true)),
        "false" | "off" | "0" | "no" => Ok(Some(false)),
        _ => Err(format!("{name} requires a Boolean value")),
    }
}

/// The output options of `START_REPLICATION`, checked against the protocol version as
/// `pgoutput` checks them.
///
/// # Errors
///
/// A bad `proto_version`, an unreadable switch, or streaming, parallel streaming or two-phase
/// asked of a protocol version without them, with PostgreSQL's messages.
pub(crate) fn output_options(options: &[(String, String)]) -> Result<OutputOptions, String> {
    let version = protocol_version(options)?;
    let streaming = match options
        .iter()
        .find(|(key, _)| key == "streaming")
        .map(|(_, value)| value.to_ascii_lowercase())
    {
        Some(value) if value == "parallel" => {
            if version < PARALLEL_STREAMING_VERSION {
                return Err(format!(
                    "requested proto_version={version} does not support parallel streaming, need {PARALLEL_STREAMING_VERSION} or higher"
                ));
            }
            true
        }
        Some(_) => switch(options, "streaming")?.unwrap_or(false),
        None => false,
    };
    if streaming && version < STREAMING_VERSION {
        return Err(format!(
            "requested proto_version={version} does not support streaming, need {STREAMING_VERSION} or higher"
        ));
    }
    let two_phase = switch(options, "two_phase")?.unwrap_or(false);
    if two_phase && version < TWO_PHASE_VERSION {
        return Err(format!(
            "requested proto_version={version} does not support two-phase commit, need {TWO_PHASE_VERSION} or higher"
        ));
    }
    Ok(OutputOptions {
        binary: binary(options),
        streaming,
        two_phase,
        messages: switch(options, "messages")?.unwrap_or(false),
        skips_foreign_changes: skips_foreign_changes(options)?,
        stream_above_bytes: LOGICAL_DECODING_WORK_MEM,
    })
}

fn skips_foreign_changes(options: &[(String, String)]) -> Result<bool, String> {
    match options
        .iter()
        .find(|(key, _)| key == "origin")
        .map(|(_, value)| value.to_ascii_lowercase())
    {
        None => Ok(false),
        Some(origin) if origin == "any" => Ok(false),
        Some(origin) if origin == "none" => Ok(true),
        Some(origin) => Err(format!("unrecognized origin value: \"{origin}\"")),
    }
}

/// The options in parentheses after `START_REPLICATION ... LOGICAL <lsn>`, as name and value
/// with their quotes taken off.
fn replication_options(text: &str) -> Vec<(String, String)> {
    let Some(open) = text.find('(') else {
        return Vec::new();
    };
    let inside = text[open + 1..]
        .trim_end()
        .trim_end_matches(';')
        .trim_end()
        .trim_end_matches(')');
    let mut options = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut pieces = Vec::new();
    for character in inside.chars() {
        match character {
            '\'' => {
                quoted = !quoted;
                current.push(character);
            }
            ',' if !quoted => pieces.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    pieces.push(current);
    for piece in pieces {
        let piece = piece.trim();
        let (name, value) = piece.split_once(char::is_whitespace).unwrap_or((piece, ""));
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
            .map_or_else(|| value.to_owned(), |inner| inner.replace("''", "'"));
        options.push((name.trim_matches('"').to_ascii_lowercase(), value));
    }
    options
}

/// The publications `options` name in `publication_names` (a comma-separated list of
/// identifiers, double-quoted or not).
///
/// # Errors
///
/// No `publication_names` option, as PostgreSQL refuses it.
pub(crate) fn publication_names(options: &[(String, String)]) -> Result<Vec<String>, String> {
    let written = options
        .iter()
        .find(|(name, _)| name == "publication_names")
        .map(|(_, value)| value.as_str())
        .ok_or_else(|| "publication_names parameter missing".to_owned())?;
    let names: Vec<String> = written
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            match name
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
            {
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => name.to_ascii_lowercase(),
            }
        })
        .collect();
    if names.is_empty() {
        return Err("publication_names parameter missing".to_owned());
    }
    Ok(names)
}

/// `transaction` with only the changes `filter` publishes, and its messages when the
/// subscriber asked for them; `None` when nothing is left, since an empty transaction is not
/// sent.
pub(crate) fn published(
    transaction: &DecodedTransaction,
    filter: &eggdb_sql::PublicationFilter,
    options: &OutputOptions,
) -> Option<DecodedTransaction> {
    if options.skips_foreign_changes && transaction.origin.is_some() {
        return None;
    }
    let changes: Vec<_> = transaction
        .changes
        .iter()
        .filter(|change| filter.publishes(change))
        .map(|change| filter.narrowed(change))
        .collect();
    let messages = if options.messages {
        transaction.messages.clone()
    } else {
        Vec::new()
    };
    (!changes.is_empty() || !messages.is_empty()).then(|| DecodedTransaction {
        lsn: transaction.lsn,
        changes,
        messages,
        gid: transaction.gid.clone(),
        origin: transaction.origin.clone(),
    })
}

/// The `pgoutput` protocol version `options` ask for.
///
/// # Errors
///
/// A missing, unreadable or unsupported `proto_version`, with PostgreSQL's messages.
pub(crate) fn protocol_version(options: &[(String, String)]) -> Result<u32, String> {
    let written = options
        .iter()
        .find(|(name, _)| name == "proto_version")
        .map(|(_, value)| value.as_str())
        .ok_or_else(|| "proto_version option missing".to_owned())?;
    let version: u32 = written
        .trim()
        .parse()
        .map_err(|_| format!("invalid proto_version: \"{written}\""))?;
    if version == 0 || version > MOST_PROTOCOL_VERSION {
        return Err(format!(
            "client sent proto_version={version} but server only supports protocol {MOST_PROTOCOL_VERSION} or lower"
        ));
    }
    Ok(version)
}

fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in text.trim().trim_end_matches(';').chars() {
        match character {
            '"' => quoted = !quoted,
            ' ' | '\t' | '\n' | '\r' if !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            '(' if !quoted => break,
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The replication command `text` is, if it is one.
pub(crate) fn replication_command(text: &str) -> Option<ReplicationCommand> {
    let words = words(text);
    let upper: Vec<String> = words.iter().map(|word| word.to_ascii_uppercase()).collect();
    match upper
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["IDENTIFY_SYSTEM"] => Some(ReplicationCommand::IdentifySystem),
        ["CREATE_REPLICATION_SLOT", _, rest @ ..] if rest.contains(&"LOGICAL") => {
            Some(ReplicationCommand::CreateSlot {
                name: words[1].clone(),
                export_snapshot: !rest.contains(&"NOEXPORT_SNAPSHOT")
                    && !rest.contains(&"USE_SNAPSHOT"),
            })
        }
        ["DROP_REPLICATION_SLOT", _, ..] => Some(ReplicationCommand::DropSlot {
            name: words[1].clone(),
        }),
        ["START_REPLICATION", "SLOT", _, "LOGICAL", lsn, ..] => {
            Some(ReplicationCommand::StartReplication {
                slot: words[2].clone(),
                lsn: parse_lsn(lsn).unwrap_or(0),
                options: replication_options(text),
            })
        }
        _ => None,
    }
}

/// The type OID PostgreSQL gives a column of `sql_type`, for the relation message.
fn type_oid(sql_type: SqlType) -> u32 {
    crate::types::oid_of(sql_type)
}

fn put_string(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(text.as_bytes());
    out.push(0);
}

fn with_xid(kind: u8, xid: Option<u32>) -> Vec<u8> {
    let mut out = vec![kind];
    if let Some(xid) = xid {
        out.extend_from_slice(&xid.to_be_bytes());
    }
    out
}

fn relation_message(change: &DecodedChange, xid: Option<u32>) -> Vec<u8> {
    let mut out = with_xid(b'R', xid);
    out.extend_from_slice(&change.table_id.to_be_bytes());
    put_string(&mut out, &change.schema);
    put_string(&mut out, &change.table);
    out.push(b'd');
    out.extend_from_slice(&(change.columns.len() as u16).to_be_bytes());
    for (index, (name, sql_type)) in change.columns.iter().enumerate() {
        out.push(u8::from(change.key_columns.contains(&index)));
        put_string(&mut out, name);
        out.extend_from_slice(&type_oid(*sql_type).to_be_bytes());
        out.extend_from_slice(&(-1i32).to_be_bytes());
    }
    out
}

/// Whether `START_REPLICATION`'s options ask for `binary` tuples (D1263).
pub(crate) fn binary(options: &[(String, String)]) -> bool {
    options.iter().any(|(key, value)| {
        key == "binary"
            && matches!(
                value.to_ascii_lowercase().as_str(),
                "true" | "on" | "1" | "yes"
            )
    })
}

fn binary_column(value: &Value, sql_type: SqlType) -> Option<Vec<u8>> {
    eggdb_sql::encode_pg_binary(value, type_oid(sql_type), TimeZone::UTC)
        .ok()
        .flatten()
}

fn tuple(
    out: &mut Vec<u8>,
    values: &[Value],
    only: Option<&[usize]>,
    binary_types: Option<&[(String, SqlType)]>,
) {
    out.extend_from_slice(&(values.len() as u16).to_be_bytes());
    for (index, value) in values.iter().enumerate() {
        let wanted = only.is_none_or(|columns| columns.contains(&index));
        let binary = binary_types
            .filter(|_| wanted && !matches!(value, Value::Null))
            .and_then(|columns| columns.get(index))
            .and_then(|(_, sql_type)| binary_column(value, *sql_type));
        if let Some(bytes) = binary {
            out.push(b'b');
            out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            out.extend_from_slice(&bytes);
            continue;
        }
        match value.to_text() {
            Some(text) if wanted => {
                out.push(b't');
                out.extend_from_slice(&(text.len() as i32).to_be_bytes());
                out.extend_from_slice(text.as_bytes());
            }
            _ => out.push(b'n'),
        }
    }
}

fn change_message(change: &DecodedChange, binary: bool, xid: Option<u32>) -> Vec<u8> {
    let types = binary.then_some(change.columns.as_slice());
    let kind = match change.operation {
        DecodedOperation::Insert => b'I',
        DecodedOperation::Update => b'U',
        DecodedOperation::Delete => b'D',
        DecodedOperation::Truncate => b'T',
    };
    let mut out = with_xid(kind, xid);
    match change.operation {
        DecodedOperation::Insert => {
            out.extend_from_slice(&change.table_id.to_be_bytes());
            out.push(b'N');
            tuple(
                &mut out,
                change.after.as_deref().unwrap_or_default(),
                None,
                types,
            );
        }
        DecodedOperation::Update => {
            out.extend_from_slice(&change.table_id.to_be_bytes());
            if let Some(before) = &change.before {
                out.push(b'O');
                tuple(&mut out, before, None, types);
            }
            out.push(b'N');
            tuple(
                &mut out,
                change.after.as_deref().unwrap_or_default(),
                None,
                types,
            );
        }
        DecodedOperation::Delete => {
            out.extend_from_slice(&change.table_id.to_be_bytes());
            out.push(b'O');
            tuple(
                &mut out,
                change.before.as_deref().unwrap_or_default(),
                None,
                types,
            );
        }
        DecodedOperation::Truncate => {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.push(0);
            out.extend_from_slice(&change.table_id.to_be_bytes());
        }
    }
    out
}

fn emitted_message(message: &DecodedMessage, lsn: u64, xid: Option<u32>) -> Vec<u8> {
    let mut out = with_xid(b'M', xid);
    out.push(u8::from(message.transactional));
    out.extend_from_slice(&lsn.to_be_bytes());
    put_string(&mut out, &message.prefix);
    out.extend_from_slice(
        &u32::try_from(message.content.len())
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    out.extend_from_slice(&message.content);
    out
}

fn requested_publications(options: &[(String, String)]) -> Result<Vec<String>, String> {
    output_options(options)?;
    publication_names(options)
}

fn requested_messages(
    transaction: &DecodedTransaction,
    described: &mut HashSet<u32>,
    options: &[(String, String)],
    filter: &eggdb_sql::PublicationFilter,
) -> Result<Vec<(u64, Vec<u8>)>, String> {
    let options = output_options(options)?;
    Ok(published(transaction, filter, &options)
        .map(|kept| transaction_messages(&kept, described, &options))
        .unwrap_or_default())
}

/// Lets SQL's `pg_logical_slot_get_binary_changes` answer with the messages this module writes.
pub(crate) fn install_binary_plugin() {
    eggdb_sql::logical_decoding::set_binary_plugin(eggdb_sql::logical_decoding::BinaryPlugin {
        publication_names: requested_publications,
        messages: requested_messages,
    });
}

fn now_postgres_micros() -> i64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_micros()).unwrap_or(i64::MAX)
        });
    unix - POSTGRES_EPOCH_MICROS
}

/// The LSN a transaction's commit is known by: its capture sequence, spaced so the begin and
/// commit positions of one transaction stay below the next.
fn commit_lsn(sequence: u64) -> u64 {
    sequence.saturating_mul(16)
}

/// The capture sequence a subscriber's flushed LSN covers.
pub(crate) fn sequence_of(lsn: u64) -> u64 {
    lsn / 16
}

fn xid_of(sequence: u64) -> u32 {
    (sequence & 0xFFFF_FFFF) as u32
}

fn begin_message(lsn: u64, time: i64, xid: u32) -> Vec<u8> {
    let mut begin = vec![b'B'];
    begin.extend_from_slice(&lsn.to_be_bytes());
    begin.extend_from_slice(&time.to_be_bytes());
    begin.extend_from_slice(&xid.to_be_bytes());
    begin
}

fn commit_message(lsn: u64, time: i64) -> Vec<u8> {
    let mut commit = vec![b'C', 0];
    commit.extend_from_slice(&lsn.to_be_bytes());
    commit.extend_from_slice(&(lsn + 1).to_be_bytes());
    commit.extend_from_slice(&time.to_be_bytes());
    commit
}

fn begin_prepare_message(lsn: u64, time: i64, xid: u32, gid: &str) -> Vec<u8> {
    let mut out = vec![b'b'];
    out.extend_from_slice(&lsn.to_be_bytes());
    out.extend_from_slice(&(lsn + 1).to_be_bytes());
    out.extend_from_slice(&time.to_be_bytes());
    out.extend_from_slice(&xid.to_be_bytes());
    put_string(&mut out, gid);
    out
}

fn prepare_message(kind: u8, lsn: u64, time: i64, xid: u32, gid: &str) -> Vec<u8> {
    let mut out = vec![kind, 0];
    out.extend_from_slice(&lsn.to_be_bytes());
    out.extend_from_slice(&(lsn + 1).to_be_bytes());
    out.extend_from_slice(&time.to_be_bytes());
    out.extend_from_slice(&xid.to_be_bytes());
    put_string(&mut out, gid);
    out
}

fn commit_prepared_message(lsn: u64, time: i64, xid: u32, gid: &str) -> Vec<u8> {
    let mut out = vec![b'K', 0];
    out.extend_from_slice(&(lsn + 2).to_be_bytes());
    out.extend_from_slice(&(lsn + 3).to_be_bytes());
    out.extend_from_slice(&time.to_be_bytes());
    out.extend_from_slice(&xid.to_be_bytes());
    put_string(&mut out, gid);
    out
}

fn stream_start_message(xid: u32, first_segment: bool) -> Vec<u8> {
    let mut out = vec![b'S'];
    out.extend_from_slice(&xid.to_be_bytes());
    out.push(u8::from(first_segment));
    out
}

fn stream_commit_message(xid: u32, lsn: u64, time: i64) -> Vec<u8> {
    let mut out = vec![b'c'];
    out.extend_from_slice(&xid.to_be_bytes());
    out.push(0);
    out.extend_from_slice(&lsn.to_be_bytes());
    out.extend_from_slice(&(lsn + 1).to_be_bytes());
    out.extend_from_slice(&time.to_be_bytes());
    out
}

/// The relation and change messages of `transaction`, each with the transaction ID when it is
/// streamed, in the order they are sent.
fn change_messages(
    transaction: &DecodedTransaction,
    described: &mut HashSet<u32>,
    binary: bool,
    xid: Option<u32>,
) -> Vec<(bool, Vec<u8>)> {
    let mut messages = Vec::with_capacity(transaction.changes.len() + 1);
    for change in &transaction.changes {
        if described.insert(change.table_id) {
            messages.push((false, relation_message(change, xid)));
        }
        messages.push((true, change_message(change, binary, xid)));
    }
    let lsn = commit_lsn(transaction.lsn);
    messages.extend(
        transaction
            .messages
            .iter()
            .map(|message| (true, emitted_message(message, lsn, xid))),
    );
    messages
}

fn streamed_size(transaction: &DecodedTransaction) -> usize {
    transaction
        .changes
        .iter()
        .map(|change| {
            let row = |values: &Option<Vec<Value>>| {
                values
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|value| value.to_text().map_or(1, |text| text.len() + 5))
                    .sum::<usize>()
            };
            8 + row(&change.before) + row(&change.after)
        })
        .sum()
}

/// One transaction as `pgoutput` messages, each with the LSN it is sent at:
/// - whole: begin, a relation message for each table the stream has not described yet, its
///   changes (with binary column values when `options.binary`), commit;
/// - streamed, when `options.streaming` and its messages are larger than
///   `options.stream_above_bytes`: stream blocks of at most [`STREAM_BLOCK_CHANGES`] changes,
///   each between Stream Start and Stream Stop, then Stream Commit;
/// - two-phase, when `options.two_phase` and it was committed by `COMMIT PREPARED`: Begin
///   Prepare, its changes and Prepare (or its stream blocks and Stream Prepare), then Commit
///   Prepared. Its changes are captured at the commit, so its prepare is sent then too, as
///   PostgreSQL does for a transaction prepared before the slot enabled two-phase decoding.
pub(crate) fn transaction_messages(
    transaction: &DecodedTransaction,
    described: &mut HashSet<u32>,
    options: &OutputOptions,
) -> Vec<(u64, Vec<u8>)> {
    let lsn = commit_lsn(transaction.lsn);
    let time = now_postgres_micros();
    let xid = xid_of(transaction.lsn);
    if transaction.changes.is_empty()
        && transaction
            .messages
            .iter()
            .all(|message| !message.transactional)
    {
        return transaction
            .messages
            .iter()
            .map(|message| (lsn, emitted_message(message, lsn, None)))
            .collect();
    }
    let gid = transaction.gid.as_deref().filter(|_| options.two_phase);
    let streamed = options.streaming && streamed_size(transaction) > options.stream_above_bytes;
    let mut messages = Vec::with_capacity(transaction.changes.len() + 4);
    if streamed {
        let changes = change_messages(transaction, described, options.binary, Some(xid));
        let mut in_block = 0usize;
        let mut open = false;
        let mut first_segment = true;
        for (is_change, message) in changes {
            if !open {
                messages.push((lsn, stream_start_message(xid, first_segment)));
                first_segment = false;
                open = true;
            }
            messages.push((lsn, message));
            in_block += usize::from(is_change);
            if in_block >= STREAM_BLOCK_CHANGES {
                messages.push((lsn, vec![b'E']));
                in_block = 0;
                open = false;
            }
        }
        if open {
            messages.push((lsn, vec![b'E']));
        }
        match gid {
            Some(gid) => {
                messages.push((lsn + 1, prepare_message(b'p', lsn, time, xid, gid)));
                messages.push((lsn + 3, commit_prepared_message(lsn, time, xid, gid)));
            }
            None => messages.push((lsn + 1, stream_commit_message(xid, lsn, time))),
        }
        return messages;
    }
    match gid {
        Some(gid) => messages.push((lsn, begin_prepare_message(lsn, time, xid, gid))),
        None => messages.push((lsn, begin_message(lsn, time, xid))),
    }
    messages.extend(
        change_messages(transaction, described, options.binary, None)
            .into_iter()
            .map(|(_, message)| (lsn, message)),
    );
    match gid {
        Some(gid) => {
            messages.push((lsn + 1, prepare_message(b'P', lsn, time, xid, gid)));
            messages.push((lsn + 3, commit_prepared_message(lsn, time, xid, gid)));
        }
        None => messages.push((lsn + 1, commit_message(lsn, time))),
    }
    messages
}

/// `XLogData` carrying one `pgoutput` message.
pub(crate) fn xlog_data(lsn: u64, message: &[u8]) -> Vec<u8> {
    let mut out = vec![b'w'];
    out.extend_from_slice(&lsn.to_be_bytes());
    out.extend_from_slice(&lsn.to_be_bytes());
    out.extend_from_slice(&now_postgres_micros().to_be_bytes());
    out.extend_from_slice(message);
    out
}

/// A primary keepalive message at `lsn`, asking for a reply when `reply`.
pub(crate) fn keepalive(lsn: u64, reply: bool) -> Vec<u8> {
    let mut out = vec![b'k'];
    out.extend_from_slice(&lsn.to_be_bytes());
    out.extend_from_slice(&now_postgres_micros().to_be_bytes());
    out.push(u8::from(reply));
    out
}

/// How far a subscriber says it is, in log positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatusPositions {
    pub(crate) written: u64,
    pub(crate) flushed: u64,
    pub(crate) applied: u64,
}

/// The positions of a standby status update (`r`), if the copy data is one.
pub(crate) fn status_positions(data: &[u8]) -> Option<StatusPositions> {
    if data.first() != Some(&b'r') {
        return None;
    }
    let position = |at: usize| Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?));
    let flushed = position(9)?;
    Some(StatusPositions {
        written: position(1)?,
        flushed,
        applied: position(17).unwrap_or(flushed),
    })
}

/// The row `IDENTIFY_SYSTEM` answers with: system id, timeline, current position, database.
pub(crate) fn identify_row(session: &mut Session<'_>, database: &str) -> Vec<Option<String>> {
    let lsn = session.current_capture_lsn().map(commit_lsn).unwrap_or(0);
    vec![
        Some(eggdb_sql::SYSTEM_IDENTIFIER.to_string()),
        Some("1".to_owned()),
        Some(format_lsn(lsn)),
        Some(database.to_owned()),
    ]
}

/// The row `CREATE_REPLICATION_SLOT` answers with: slot name, consistent point, snapshot name
/// and output plugin. The consistent point lies past the commit of every transaction the snapshot
/// sees, so a subscriber that copied the snapshot skips exactly those.
pub(crate) fn slot_row(name: &str, lsn: u64, snapshot: Option<String>) -> Vec<Option<String>> {
    vec![
        Some(name.to_owned()),
        Some(format_lsn(commit_lsn(lsn) + 1)),
        snapshot,
        Some(PLUGIN.to_owned()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replication_commands_read_as_subscribers_send_them() {
        assert_eq!(
            replication_command("IDENTIFY_SYSTEM"),
            Some(ReplicationCommand::IdentifySystem)
        );
        assert_eq!(
            replication_command(
                "CREATE_REPLICATION_SLOT \"follow_1\" LOGICAL pgoutput EXPORT_SNAPSHOT"
            ),
            Some(ReplicationCommand::CreateSlot {
                name: "follow_1".into(),
                export_snapshot: true
            })
        );
        assert_eq!(
            replication_command(
                "START_REPLICATION SLOT \"s\" LOGICAL 0/10 (proto_version '1', publication_names '\"p\"')"
            ),
            Some(ReplicationCommand::StartReplication {
                slot: "s".into(),
                lsn: 16,
                options: vec![
                    ("proto_version".into(), "1".into()),
                    ("publication_names".into(), "\"p\"".into())
                ],
            })
        );
        assert_eq!(replication_command("SELECT 1"), None);
        assert_eq!(
            status_positions(&[
                b'r', 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0x30, 0, 0, 0, 0, 0, 0, 0,
                0x20
            ]),
            Some(StatusPositions {
                written: 0x40,
                flushed: 0x30,
                applied: 0x20
            })
        );
        assert_eq!(status_positions(&[b'r', 0, 0]), None);
        assert_eq!(status_positions(b"h"), None);
    }

    #[test]
    fn publication_names_are_read_as_postgresql_writes_them() {
        let options = |value: &str| vec![("publication_names".to_owned(), value.to_owned())];
        assert_eq!(
            publication_names(&options("\"Orders\",audit")),
            Ok(vec!["Orders".to_owned(), "audit".to_owned()])
        );
        assert_eq!(
            publication_names(&options("FEED")),
            Ok(vec!["feed".to_owned()])
        );
        assert!(publication_names(&[]).is_err());
        assert!(publication_names(&options("")).is_err());
    }

    #[test]
    fn protocol_versions_one_to_four_are_accepted_and_others_refused() {
        let options = |text: &str| match replication_command(text) {
            Some(ReplicationCommand::StartReplication { options, .. }) => options,
            other => panic!("{other:?}"),
        };
        let four = options(
            "START_REPLICATION SLOT \"s\" LOGICAL 0/10 (proto_version '4', publication_names '\"p\"', streaming 'parallel', binary 'true')",
        );
        assert_eq!(protocol_version(&four), Ok(4));
        assert!(four.contains(&("streaming".to_owned(), "parallel".to_owned())));
        let five = options(
            "START_REPLICATION SLOT \"s\" LOGICAL 0/10 (proto_version '5', publication_names '\"p\"')",
        );
        assert!(
            protocol_version(&five)
                .unwrap_err()
                .contains("only supports protocol 4")
        );
        assert!(protocol_version(&options("START_REPLICATION SLOT \"s\" LOGICAL 0/10")).is_err());
        assert!(binary(&four));
        assert!(!binary(&five));
    }

    #[test]
    fn binary_tuples_carry_each_value_in_its_binary_form() {
        let change = DecodedChange {
            table_id: 7,
            schema: "public".to_owned(),
            table: "eggs".to_owned(),
            columns: vec![
                ("id".to_owned(), SqlType::Integer),
                ("colour".to_owned(), SqlType::Text),
            ],
            key_columns: vec![0],
            generated_columns: Vec::new(),
            operation: DecodedOperation::Insert,
            before: None,
            after: Some(vec![Value::Integer(5), Value::Null]),
        };
        let message = change_message(&change, true, None);
        assert_eq!(&message[..6], &[b'I', 0, 0, 0, 7, b'N']);
        assert_eq!(&message[6..8], &2u16.to_be_bytes());
        assert_eq!(message[8], b'b');
        assert_eq!(&message[9..13], &4i32.to_be_bytes());
        assert_eq!(&message[13..17], &5i32.to_be_bytes());
        assert_eq!(message[17], b'n');
        let text = change_message(&change, false, None);
        assert_eq!(text[8], b't');
        assert_eq!(&text[13..14], b"5");
        let truncate = DecodedChange {
            operation: DecodedOperation::Truncate,
            after: None,
            ..change
        };
        assert_eq!(
            change_message(&truncate, false, None),
            [b'T', 0, 0, 0, 1, 0, 0, 0, 0, 7]
        );
        assert_eq!(
            change_message(&truncate, false, Some(9))[..5],
            [b'T', 0, 0, 0, 9]
        );
    }

    fn eggs_transaction(rows: i32, gid: Option<&str>) -> DecodedTransaction {
        DecodedTransaction {
            lsn: 3,
            changes: (0..rows)
                .map(|row| DecodedChange {
                    table_id: 7,
                    schema: "public".to_owned(),
                    table: "eggs".to_owned(),
                    columns: vec![("id".to_owned(), SqlType::Integer)],
                    key_columns: vec![0],
                    generated_columns: Vec::new(),
                    operation: DecodedOperation::Insert,
                    before: None,
                    after: Some(vec![Value::Integer(row)]),
                })
                .collect(),
            messages: Vec::new(),
            gid: gid.map(str::to_owned),
            origin: None,
        }
    }

    fn kinds(messages: &[(u64, Vec<u8>)]) -> String {
        messages
            .iter()
            .map(|(_, message)| char::from(message[0]))
            .collect()
    }

    fn sent_options(text: &str) -> Result<OutputOptions, String> {
        match replication_command(text) {
            Some(ReplicationCommand::StartReplication { options, .. }) => output_options(&options),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn streaming_and_two_phase_are_refused_below_their_protocol_versions() {
        let start = "START_REPLICATION SLOT \"s\" LOGICAL 0/10 (publication_names '\"p\"', ";
        assert!(
            sent_options(&format!("{start}proto_version '1', streaming 'on')"))
                .unwrap_err()
                .contains("need 2 or higher")
        );
        assert!(
            sent_options(&format!("{start}proto_version '3', streaming 'parallel')"))
                .unwrap_err()
                .contains("need 4 or higher")
        );
        assert!(
            sent_options(&format!("{start}proto_version '2', two_phase 'on')"))
                .unwrap_err()
                .contains("need 3 or higher")
        );
        assert!(sent_options(&format!("{start}proto_version '2', streaming 'maybe')")).is_err());
        let four = sent_options(&format!(
            "{start}proto_version '4', streaming 'parallel', two_phase 'on')"
        ))
        .unwrap();
        assert!(four.streaming && four.two_phase && !four.binary);
        let one = sent_options(&format!("{start}proto_version '1')")).unwrap();
        assert!(!one.streaming && !one.two_phase);
    }

    #[test]
    fn large_transactions_stream_in_blocks_before_their_stream_commit() {
        let options = OutputOptions {
            binary: false,
            streaming: true,
            two_phase: false,
            messages: false,
            skips_foreign_changes: false,
            stream_above_bytes: 0,
        };
        let rows = i32::try_from(STREAM_BLOCK_CHANGES).unwrap() + 1;
        let messages =
            transaction_messages(&eggs_transaction(rows, None), &mut HashSet::new(), &options);
        let sent = kinds(&messages);
        let block = "I".repeat(STREAM_BLOCK_CHANGES - 1);
        assert_eq!(sent, format!("SRI{block}ESIEc"));
        assert_eq!(&messages[0].1, &[b'S', 0, 0, 0, 3, 1]);
        assert_eq!(&messages[1].1[..5], &[b'R', 0, 0, 0, 3]);
        assert_eq!(&messages[2].1[..5], &[b'I', 0, 0, 0, 3]);
        let second_start = messages
            .iter()
            .filter(|(_, message)| message[0] == b'S')
            .nth(1)
            .unwrap();
        assert_eq!(second_start.1[5], 0);
        let commit = &messages.last().unwrap().1;
        assert_eq!(&commit[..6], &[b'c', 0, 0, 0, 3, 0]);
        assert_eq!(&commit[6..14], &48u64.to_be_bytes());
        let small = OutputOptions {
            stream_above_bytes: usize::MAX,
            ..options
        };
        assert_eq!(
            kinds(&transaction_messages(
                &eggs_transaction(2, None),
                &mut HashSet::new(),
                &small
            )),
            "BRIIC"
        );
    }

    #[test]
    fn prepared_transactions_send_their_prepare_and_commit_prepared_when_two_phase_is_on() {
        let options = OutputOptions {
            binary: false,
            streaming: false,
            two_phase: true,
            messages: false,
            stream_above_bytes: usize::MAX,
        };
        let transaction = eggs_transaction(1, Some("order-7"));
        let messages = transaction_messages(&transaction, &mut HashSet::new(), &options);
        assert_eq!(kinds(&messages), "bRIPK");
        let begin = crate::replication::parse_logical_message(&messages[0].1).unwrap();
        assert_eq!(
            begin,
            crate::replication::LogicalMessage::BeginPrepare {
                prepare_lsn: 48,
                end_lsn: 49,
                xid: 3,
                gid: "order-7".to_owned()
            }
        );
        assert!(matches!(
            crate::replication::parse_logical_message(&messages[3].1).unwrap(),
            crate::replication::LogicalMessage::Prepare(prepared) if prepared.gid == "order-7" && prepared.prepare_lsn == 48
        ));
        assert!(matches!(
            crate::replication::parse_logical_message(&messages[4].1).unwrap(),
            crate::replication::LogicalMessage::CommitPrepared { commit_lsn: 50, ref gid, .. } if gid == "order-7"
        ));
        let whole = OutputOptions {
            two_phase: false,
            ..options
        };
        assert_eq!(
            kinds(&transaction_messages(
                &transaction,
                &mut HashSet::new(),
                &whole
            )),
            "BRIC"
        );
        let streamed = OutputOptions {
            streaming: true,
            stream_above_bytes: 0,
            ..options
        };
        assert_eq!(
            kinds(&transaction_messages(
                &transaction,
                &mut HashSet::new(),
                &streamed
            )),
            "SRIEpK"
        );
    }

    #[test]
    fn emitted_messages_are_sent_inside_their_transaction_or_on_their_own() {
        let options = OutputOptions {
            binary: false,
            streaming: false,
            two_phase: false,
            messages: true,
            stream_above_bytes: usize::MAX,
        };
        let message = |transactional| DecodedMessage {
            transactional,
            prefix: "audit".to_owned(),
            content: b"hi".to_vec(),
        };
        let mut transaction = eggs_transaction(1, None);
        transaction.messages.push(message(true));
        let sent = transaction_messages(&transaction, &mut HashSet::new(), &options);
        assert_eq!(kinds(&sent), "BRIMC");
        let body = &sent[3].1;
        assert_eq!(body[1], 1);
        assert_eq!(&body[2..10], &48u64.to_be_bytes());
        assert_eq!(&body[10..], b"audit\0\0\0\0\x02hi");
        let alone = DecodedTransaction {
            changes: Vec::new(),
            messages: vec![message(false)],
            ..transaction
        };
        assert_eq!(
            kinds(&transaction_messages(&alone, &mut HashSet::new(), &options)),
            "M"
        );
    }
}
