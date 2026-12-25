//! Logical decoding of the engine's capture records (D1031): replication slots kept in the
//! file, the capture position as a WAL-style LSN, and each captured transaction decoded into
//! row changes with their table's columns, for a PostgreSQL walsender to send as `pgoutput`.

use crate::capture_history::CapturedTables;
use crate::cdc::CAPTURE_PREFIX;
use crate::encoding::{TableDefinition, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{SqlType, Value};

pub(crate) const SLOT_PREFIX: &[u8] = b"\xffCOL\x00\x7fslot\x00";
pub(crate) const CDC_POSITION_KEY: &[u8] = b"\xffCOL\x00\x7fcdc-position";
const MOST_SLOT_NAME_BYTES: usize = 63;

/// What a decoded change did to its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedOperation {
    /// The row is new.
    Insert,
    /// The row changed.
    Update,
    /// The row is gone.
    Delete,
    /// Every row of the table is gone (`TRUNCATE`, D1264); no rows come with it.
    Truncate,
}

/// One row change of a captured transaction, with what a subscriber needs to apply it.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedChange {
    /// The table's id, stable while the table exists.
    pub table_id: u32,
    /// The table's schema.
    pub schema: String,
    /// The table's name in its schema.
    pub table: String,
    /// Its columns: name and type.
    pub columns: Vec<(String, SqlType)>,
    /// The positions of its primary key's columns.
    pub key_columns: Vec<usize>,
    /// The positions of its generated columns.
    pub generated_columns: Vec<usize>,
    /// What happened.
    pub operation: DecodedOperation,
    /// The row before, for an update or a delete.
    pub before: Option<Vec<Value>>,
    /// The row after, for an insert or an update.
    pub after: Option<Vec<Value>>,
}

/// One captured transaction: its position and its row changes in commit order.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedTransaction {
    /// Its capture sequence, used as its LSN.
    pub lsn: u64,
    /// Its row changes.
    pub changes: Vec<DecodedChange>,
    /// The messages `pg_logical_emit_message` put into it.
    pub messages: Vec<DecodedMessage>,
    /// The identifier it was prepared under, when it was committed with `COMMIT PREPARED`.
    pub gid: Option<String>,
    /// The replication origin its changes came from, when another server made them first.
    pub origin: Option<String>,
}

pub use crate::replication_messages::DecodedMessage;

/// How the server's wire protocol writes decoded transactions for `pgoutput`, so SQL can
/// return the same messages (`pg_logical_slot_get_binary_changes`).
#[derive(Debug, Clone, Copy)]
pub struct BinaryPlugin {
    /// The publications the slot's options name.
    pub publication_names: fn(&[(String, String)]) -> Result<Vec<String>, String>,
    /// The messages of one transaction with their positions; the set holds the tables already
    /// described.
    pub messages: BinaryMessages,
}

/// Writes one transaction as `pgoutput` messages.
pub type BinaryMessages = fn(
    &DecodedTransaction,
    &mut std::collections::HashSet<u32>,
    &[(String, String)],
    &crate::publications::PublicationFilter,
) -> Result<Vec<(u64, Vec<u8>)>, String>;

static BINARY_PLUGIN: std::sync::OnceLock<BinaryPlugin> = std::sync::OnceLock::new();

/// Installs the writer of `pgoutput` messages; the first one installed stays.
pub fn set_binary_plugin(plugin: BinaryPlugin) {
    let _ = BINARY_PLUGIN.set(plugin);
}

pub(crate) fn binary_plugin() -> Option<BinaryPlugin> {
    BINARY_PLUGIN.get().copied()
}

pub(crate) fn slot_key(name: &str) -> Vec<u8> {
    let mut key = SLOT_PREFIX.to_vec();
    key.extend_from_slice(name.as_bytes());
    key
}

pub(crate) fn valid_slot_name(name: &str) -> SqlResult<()> {
    let fine = !name.is_empty()
        && name.len() <= MOST_SLOT_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if fine {
        Ok(())
    } else {
        Err(SqlError::new(
            SqlState::INVALID_NAME,
            format!("replication slot name \"{name}\" contains invalid character"),
        )
        .with_hint("Replication slot names may only contain lower case letters, numbers, and the underscore character."))
    }
}

pub(crate) fn number(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?))
}

fn capture_sequence(key: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(
        key.get(CAPTURE_PREFIX.len()..)?.try_into().ok()?,
    ))
}

/// The LSN of the last captured transaction `reader` sees, 0 before the first.
pub fn capture_lsn(reader: &dyn KeyValueRead) -> SqlResult<u64> {
    let mut last = 0;
    reader.scan(
        CAPTURE_PREFIX,
        &prefix_end(CAPTURE_PREFIX),
        ScanDirection::Backward,
        &mut |key, _| {
            last = capture_sequence(key).unwrap_or(0);
            Ok(false)
        },
    )?;
    Ok(last)
}

/// The newest capture sequence known here: the last captured transaction's, or the furthest a
/// consumer has come once the records it passed are gone.
pub(crate) fn log_sequence(reader: &dyn KeyValueRead) -> SqlResult<u64> {
    let slots = crate::replication_slots::every(reader)?;
    let furthest = slots.iter().map(|slot| slot.sequence).max().unwrap_or(0);
    Ok(capture_lsn(reader)?
        .max(cdc_position(reader)?)
        .max(furthest))
}

/// The capture records every consumer has passed: the change data capture deliverer, when it
/// ran, and every replication slot. `None` while there is no consumer.
pub(crate) fn passed_by_all(reader: &dyn KeyValueRead) -> SqlResult<Option<u64>> {
    let mut least: Option<u64> = reader.get(CDC_POSITION_KEY)?.as_deref().and_then(number);
    for slot in crate::replication_slots::every(reader)?
        .iter()
        .filter(|slot| slot.holds_changes())
    {
        least = Some(least.map_or(slot.sequence, |known| known.min(slot.sequence)));
    }
    Ok(least)
}

pub(crate) fn cdc_position(reader: &dyn KeyValueRead) -> SqlResult<u64> {
    Ok(reader
        .get(CDC_POSITION_KEY)?
        .as_deref()
        .and_then(number)
        .unwrap_or(0))
}

pub(crate) fn set_cdc_position(
    write: &mut dyn crate::store::BoxedWrite,
    sequence: u64,
) -> SqlResult<()> {
    write.put(CDC_POSITION_KEY, &sequence.to_le_bytes())
}

/// Removes the capture records every consumer has passed, at most `limit` of them, but never the
/// newest one, whose sequence the next record counts on from, and the table definitions only
/// they needed.
pub(crate) fn prune(write: &mut dyn crate::store::KeyValueWrite, limit: usize) -> SqlResult<usize> {
    let read: &dyn KeyValueRead = &*write;
    let Some(passed) = passed_by_all(read)? else {
        return Ok(0);
    };
    let newest = capture_lsn(read)?;
    let mut stale = Vec::new();
    let mut through = 0;
    read.scan(
        CAPTURE_PREFIX,
        &prefix_end(CAPTURE_PREFIX),
        ScanDirection::Forward,
        &mut |key, _| {
            let Some(sequence) =
                capture_sequence(key).filter(|sequence| *sequence <= passed && *sequence < newest)
            else {
                return Ok(false);
            };
            if stale.len() >= limit {
                return Ok(false);
            }
            through = sequence;
            stale.push(key.to_vec());
            Ok(true)
        },
    )?;
    for key in &stale {
        write.delete(key)?;
    }
    if !stale.is_empty() {
        crate::capture_history::prune(write, through)?;
    }
    Ok(stale.len())
}

fn change_of(
    definition: &TableDefinition,
    operation: DecodedOperation,
    before: Option<Vec<Value>>,
    after: Option<Vec<Value>>,
) -> DecodedChange {
    let schema = crate::schemas::schema_of(&definition.name);
    let schema = if schema.is_empty() {
        crate::schemas::DEFAULT_SCHEMA
    } else {
        schema
    };
    DecodedChange {
        table_id: definition.id,
        schema: schema.to_owned(),
        table: crate::schemas::base_name(&definition.name).to_owned(),
        columns: definition
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.sql_type))
            .collect(),
        key_columns: definition.primary_key.clone(),
        generated_columns: (0..definition.columns.len())
            .filter(|&at| definition.is_generated(at))
            .collect(),
        operation,
        before,
        after,
    }
}

/// The captured transactions after `after`, at most `limit`, each row decoded with
/// the definition its table had at that commit (#319).
pub fn decode_after(
    reader: &dyn KeyValueRead,
    after: u64,
    limit: usize,
) -> SqlResult<Vec<DecodedTransaction>> {
    let mut start = CAPTURE_PREFIX.to_vec();
    start.extend_from_slice(&after.saturating_add(1).to_be_bytes());
    let mut records = Vec::new();
    reader.scan(
        &start,
        &prefix_end(CAPTURE_PREFIX),
        ScanDirection::Forward,
        &mut |key, value| {
            records.push((capture_sequence(key).unwrap_or(0), value.to_vec()));
            Ok(records.len() < limit)
        },
    )?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let tables = CapturedTables::load(reader)?;
    let mut transactions = Vec::with_capacity(records.len());
    for (lsn, value) in records {
        let (keys, gid) = crate::cdc::decode_capture_parts(&value)
            .ok_or_else(|| crate::encoding::corrupt("captured changes"))?;
        let truncated: Vec<u32> = keys
            .iter()
            .filter(|(_, _, after)| after.is_some())
            .filter_map(|(key, _, _)| crate::cdc::truncate_mark_table(key))
            .collect();
        let mut changes: Vec<DecodedChange> = truncated
            .iter()
            .filter_map(|id| tables.after(*id, lsn))
            .map(|definition| change_of(definition, DecodedOperation::Truncate, None, None))
            .collect();
        let messages = keys
            .iter()
            .filter(|(key, _, _)| crate::replication_messages::is_message_key(key))
            .filter_map(|(_, before, after)| {
                crate::replication_messages::decode(before.as_deref(), after.as_deref())
            })
            .flatten()
            .collect();
        let origin = keys
            .iter()
            .find_map(|(key, _, _)| crate::replication_origins::marked_origin(key));
        for (key, before, after) in keys {
            let emptied =
                crate::capture_history::row_table(&key).is_some_and(|id| truncated.contains(&id));
            let captured = (key, before.filter(|_| !emptied), after);
            let Some(row) = tables.row(lsn, &captured)? else {
                continue;
            };
            let operation = match (&row.before, &row.after) {
                (None, Some(_)) => DecodedOperation::Insert,
                (Some(_), Some(_)) => DecodedOperation::Update,
                (Some(_), None) => DecodedOperation::Delete,
                (None, None) => continue,
            };
            changes.push(change_of(row.definition, operation, row.before, row.after));
        }
        transactions.push(DecodedTransaction {
            lsn,
            changes,
            messages,
            gid,
            origin,
        });
    }
    Ok(transactions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_store::MemoryStore;
    use crate::store::{KeyValueStore, KeyValueWrite};

    #[test]
    fn a_truncate_mark_becomes_one_truncate_and_rows_written_after_it_inserts() {
        let store = MemoryStore::default();
        let mut session = crate::Session::new(&store);
        for statement in [
            "CREATE TABLE eggs (id INTEGER PRIMARY KEY, colour TEXT)",
            "INSERT INTO eggs VALUES (1, 'brown'), (2, 'white')",
        ] {
            session.execute(statement, &mut |_| {}).unwrap();
        }
        let read = store.begin_read().unwrap();
        let tables = crate::cdc::table_definitions(&read).unwrap();
        let (&id, _) = tables
            .iter()
            .find(|(_, definition)| definition.name == "eggs")
            .unwrap();
        let prefix = crate::encoding::rows_prefix(id);
        let mut rows = Vec::new();
        read.scan(
            &prefix,
            &prefix_end(&prefix),
            ScanDirection::Forward,
            &mut |key, value| {
                rows.push((key.to_vec(), value.to_vec()));
                Ok(true)
            },
        )
        .unwrap();
        drop(read);
        assert_eq!(rows.len(), 2);
        let keys = vec![
            (rows[0].0.clone(), Some(rows[0].1.clone()), None),
            (
                rows[1].0.clone(),
                Some(rows[1].1.clone()),
                Some(rows[1].1.clone()),
            ),
            (
                crate::cdc::truncate_mark_key(id),
                None,
                Some(1u64.to_le_bytes().to_vec()),
            ),
        ];
        let mut record_key = CAPTURE_PREFIX.to_vec();
        record_key.extend_from_slice(&1u64.to_be_bytes());
        let mut writer = store.begin_write().unwrap();
        writer
            .put(&record_key, &crate::cdc::encode_capture(&keys))
            .unwrap();
        writer.commit().unwrap();
        let read = store.begin_read().unwrap();
        let decoded = decode_after(&read, 0, 10).unwrap();
        let operations: Vec<DecodedOperation> = decoded[0]
            .changes
            .iter()
            .map(|change| change.operation)
            .collect();
        assert_eq!(
            operations,
            [DecodedOperation::Truncate, DecodedOperation::Insert]
        );
        assert_eq!(decoded[0].changes[0].table, "eggs");
        assert_eq!(decoded[0].gid, None);
        assert!(decoded[0].changes[1].before.is_none());
        assert!(crate::cdc::is_row_key(&crate::cdc::truncate_mark_key(id)));
    }
}
