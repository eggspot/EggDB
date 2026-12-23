//! `pg_walinspect` over the changes EggDB captures for logical decoding (#360). EggDB's own
//! write-ahead log holds page contents that only recovery reads, so a record here is one row
//! change, one message or one commit of a captured transaction, at the position
//! `pg_current_wal_lsn()` counts in; a database that captures no changes has none.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::log_positions::{POSITION_STEP, of_value, text_of, value as log_value};
use crate::logical_decoding::{DecodedChange, DecodedOperation, DecodedTransaction, decode_after};
use crate::store::KeyValueRead;
use crate::types::Value;

const TRANSACTIONS_AT_ONCE: usize = 256;
const MANAGERS: [&str; 3] = ["Heap", "LogicalMessage", "Transaction"];

struct Record {
    start: u64,
    end: u64,
    previous: u64,
    xid: u32,
    manager: &'static str,
    kind: &'static str,
    description: String,
    change: Option<DecodedChange>,
    bytes: Vec<u8>,
}

fn row_text(row: &[Value]) -> String {
    row.iter()
        .map(|value| value.to_text().unwrap_or_else(|| "null".to_owned()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn parts(transaction: DecodedTransaction) -> Vec<(&'static str, &'static str, String, Option<DecodedChange>, Vec<u8>)> {
    let mut parts = Vec::with_capacity(transaction.changes.len() + transaction.messages.len() + 1);
    for message in transaction.messages {
        let description = format!(
            "{}, prefix \"{}\"; payload ({} bytes)",
            if message.transactional { "transactional" } else { "non-transactional" },
            message.prefix,
            message.content.len()
        );
        parts.push(("LogicalMessage", "MESSAGE", description, None, message.content));
    }
    for change in transaction.changes {
        let kind = match change.operation {
            DecodedOperation::Insert => "INSERT",
            DecodedOperation::Update => "UPDATE",
            DecodedOperation::Delete => "DELETE",
            DecodedOperation::Truncate => "TRUNCATE",
        };
        let row = change.after.as_ref().or(change.before.as_ref()).map(|row| row_text(row)).unwrap_or_default();
        let description = format!("table {}.{}", change.schema, change.table);
        parts.push(("Heap", kind, description, Some(change), row.into_bytes()));
    }
    let (kind, description) = match &transaction.gid {
        Some(gid) => ("COMMIT_PREPARED", format!("gid {gid}")),
        None => ("COMMIT", String::new()),
    };
    parts.push(("Transaction", kind, description, None, Vec::new()));
    parts
}

/// The records from `start` up to `end`, in order.
fn records(reader: &dyn KeyValueRead, start: u64, end: u64) -> SqlResult<Vec<Record>> {
    let mut found: Vec<Record> = Vec::new();
    let mut sequence = (start / POSITION_STEP).saturating_sub(1);
    loop {
        crate::cancel::check()?;
        let batch = decode_after(reader, sequence, TRANSACTIONS_AT_ONCE)?;
        if batch.is_empty() {
            return Ok(found);
        }
        for transaction in batch {
            sequence = transaction.lsn;
            let last = sequence.saturating_mul(POSITION_STEP);
            let first = last.saturating_sub(POSITION_STEP);
            if first >= end {
                return Ok(found);
            }
            let xid = (sequence & u64::from(u32::MAX)) as u32;
            let parts = parts(transaction);
            let count = parts.len();
            for (at, (manager, kind, description, change, bytes)) in parts.into_iter().enumerate() {
                let place = first + (at as u64).min(POSITION_STEP - 1);
                let is_last = at + 1 == count;
                if place < start || place >= end {
                    continue;
                }
                let previous = found.last().map_or_else(|| place.saturating_sub(1), |record| record.start);
                found.push(Record {
                    start: place,
                    end: if is_last { last } else { first + (at as u64 + 1).min(POSITION_STEP - 1) },
                    previous,
                    xid,
                    manager,
                    kind,
                    description,
                    change,
                    bytes,
                });
            }
        }
    }
}

fn length(bytes: usize) -> Value {
    Value::Integer(i32::try_from(bytes).unwrap_or(i32::MAX))
}

impl Record {
    fn row(&self) -> Vec<Value> {
        let block = self
            .change
            .as_ref()
            .map(|change| format!("blkref #0: rel {}.{} fork main", change.schema, change.table));
        vec![
            log_value(self.start),
            log_value(self.end),
            log_value(self.previous),
            Value::Oid(self.xid),
            Value::Text(self.manager.to_owned()),
            Value::Text(self.kind.to_owned()),
            length(self.bytes.len()),
            length(self.bytes.len()),
            Value::Integer(0),
            Value::Text(self.description.clone()),
            block.map_or(Value::Null, Value::Text),
        ]
    }

    fn block_row(&self, shows_data: bool) -> Option<Vec<Value>> {
        let change = self.change.as_ref()?;
        let relation = crate::pg_catalog::current_snapshot()
            .and_then(|snapshot| snapshot.table_oid(&crate::schemas::qualified(&change.schema, &change.table)))
            .unwrap_or(0);
        Some(vec![
            log_value(self.start),
            log_value(self.end),
            log_value(self.previous),
            Value::SmallInt(0),
            Value::Oid(crate::pg_catalog::DEFAULT_TABLESPACE),
            Value::Oid(crate::pg_catalog::DATABASE_OID),
            Value::Oid(relation),
            Value::SmallInt(0),
            Value::BigInt(0),
            Value::Oid(self.xid),
            Value::Text(self.manager.to_owned()),
            Value::Text(self.kind.to_owned()),
            length(self.bytes.len()),
            Value::Integer(0),
            length(self.bytes.len()),
            Value::Integer(0),
            Value::Null,
            Value::Text(self.description.clone()),
            if shows_data { Value::Bytea(self.bytes.clone()) } else { Value::Null },
            Value::Null,
        ])
    }
}

fn percent(part: usize, whole: usize) -> Value {
    Value::Double(if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 })
}

fn statistics(records: &[Record], per_record: bool) -> Vec<Vec<Value>> {
    let mut groups: Vec<(String, usize, usize)> = if per_record {
        Vec::new()
    } else {
        MANAGERS.iter().map(|manager| ((*manager).to_owned(), 0, 0)).collect()
    };
    for record in records {
        let name = if per_record {
            format!("{}/{}", record.manager, record.kind)
        } else {
            record.manager.to_owned()
        };
        match groups.iter_mut().find(|(known, ..)| *known == name) {
            Some((_, count, bytes)) => {
                *count += 1;
                *bytes += record.bytes.len();
            }
            None => groups.push((name, 1, record.bytes.len())),
        }
    }
    let every: usize = records.iter().map(|record| record.bytes.len()).sum();
    let big = |number: usize| Value::BigInt(i64::try_from(number).unwrap_or(i64::MAX));
    groups
        .into_iter()
        .map(|(name, count, bytes)| {
            vec![
                Value::Text(name),
                big(count),
                percent(count, records.len()),
                big(bytes),
                percent(bytes, every),
                big(0),
                Value::Double(0.0),
                big(bytes),
                percent(bytes, every),
            ]
        })
        .collect()
}

fn check_role(function: &str) -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() || crate::pg_catalog::session_belongs_to_any(&["pg_read_server_files"]) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {function}"),
    ))
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

/// The rows of the function `name`.
pub(crate) fn rows(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> Option<SqlResult<Vec<Vec<Value>>>> {
    matches!(
        name,
        "pg_get_wal_record_info" | "pg_get_wal_records_info" | "pg_get_wal_block_info" | "pg_get_wal_stats"
    )
    .then(|| found_rows(name, values, reader))
}

fn found_rows(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<Vec<Vec<Value>>> {
    check_role(name)?;
    let written = crate::logical_decoding::log_sequence(reader)?.saturating_mul(POSITION_STEP);
    let start = values.first().and_then(of_value).ok_or_else(|| invalid("invalid WAL start LSN"))?;
    if start > written {
        return Err(invalid("WAL start LSN must be less than current LSN")
            .with_detail(format!("Current WAL LSN on the database system is at {}.", text_of(written))));
    }
    let flag = matches!(values.get(2), Some(Value::Boolean(true)));
    if name == "pg_get_wal_record_info" {
        let first = records(reader, start, start.saturating_add(POSITION_STEP))?.into_iter().next();
        let next = match first {
            Some(record) => Some(record),
            None => records(reader, start, u64::MAX)?.into_iter().next(),
        };
        return next.map(|record| vec![record.row()]).ok_or_else(|| {
            invalid(format!("could not find a valid record after {}", text_of(start)))
        });
    }
    let end = values.get(1).and_then(of_value).ok_or_else(|| invalid("invalid WAL end LSN"))?;
    if start > end {
        return Err(invalid("WAL start LSN must be less than end LSN"));
    }
    let found = records(reader, start, end)?;
    Ok(match name {
        "pg_get_wal_records_info" => found.iter().map(Record::row).collect(),
        "pg_get_wal_block_info" => {
            let shows_data = flag || values.get(2).is_none_or(Value::is_null);
            found.iter().filter_map(|record| record.block_row(shows_data)).collect()
        }
        _ => statistics(&found, flag),
    })
}
