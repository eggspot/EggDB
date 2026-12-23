//! The diagnostics extensions PostgreSQL administrators use (#360), over EggDB's own storage:
//! amcheck's `bt_index_check` and `bt_index_parent_check`, which verify every index entry
//! against its row and every unique index against duplicates; `pg_prewarm`, which reads a
//! table's rows and index entries into the page cache and answers how many it read; and
//! pg_buffercache's `pg_buffercache` view and `pg_buffercache_summary()`, from the page cache's
//! own figures. EggDB's pages belong to one B-tree store rather than to per-relation files, so
//! a buffer's relation columns are NULL.

use crate::encoding::{index_prefix, prefix_end, rows_prefix};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{CacheSummary, KeyValueRead, PreparedTransactionInfo, ScanDirection};
use crate::types::{SqlType, Value};
use std::cell::{Cell, RefCell};

pub(crate) const FUNCTIONS: [&str; 5] = [
    "bt_index_check",
    "bt_index_parent_check",
    "pg_prewarm",
    "pg_buffercache_summary",
    "get_raw_page",
];

thread_local! {
    static CACHE: Cell<Option<CacheSummary>> = const { Cell::new(None) };
    static PREPARED: RefCell<Vec<PreparedTransactionInfo>> = const { RefCell::new(Vec::new()) };
}

/// Keeps the prepared transactions for the statement about to run, when it reads
/// `pg_prepared_xacts`.
pub(crate) fn note_prepared(prepared: Vec<PreparedTransactionInfo>) {
    PREPARED.with(|held| {
        let mut held = held.borrow_mut();
        if !(held.is_empty() && prepared.is_empty()) {
            *held = prepared;
        }
    });
}

pub(crate) fn prepared_transactions() -> Vec<PreparedTransactionInfo> {
    PREPARED.with(|held| held.borrow().clone())
}

/// Keeps the page cache's figures for the statement about to run, when it reads
/// `pg_buffercache` or a statistics view.
pub(crate) fn note_cache(summary: Option<CacheSummary>) {
    CACHE.with(|held| held.set(summary));
}

pub(crate) fn cache() -> Option<CacheSummary> {
    CACHE.with(Cell::get)
}

pub(crate) fn function_named(name: &str) -> Option<&'static str> {
    let base = name.strip_prefix("pg_catalog.").or_else(|| name.strip_prefix("public.")).unwrap_or(name);
    FUNCTIONS.iter().copied().find(|known| *known == base)
}

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    Some(match function_named(name)? {
        "pg_prewarm" => SqlType::BigInt,
        "get_raw_page" => SqlType::Bytea,
        _ => SqlType::Text,
    })
}

fn relation_name(value: &Value) -> Option<String> {
    match value {
        Value::Reg(reg) => Some(reg.name.clone()),
        Value::Text(text) => Some(text.clone()),
        _ => None,
    }
}

fn count_entries(reader: &dyn KeyValueRead, prefix: &[u8]) -> SqlResult<i64> {
    let mut count = 0i64;
    reader.scan(prefix, &prefix_end(prefix), ScanDirection::Forward, &mut |_, _| {
        count += 1;
        Ok(true)
    })?;
    Ok(count)
}

/// Runs a diagnostics function with read access, as a statement is prepared.
pub(crate) fn call(reader: &dyn KeyValueRead, name: &str, values: &[Value]) -> SqlResult<Value> {
    let name = function_named(name).unwrap_or(name);
    match (name, values) {
        ("bt_index_check" | "bt_index_parent_check", [index, ..]) => {
            if index.is_null() {
                return Ok(Value::Null);
            }
            crate::indexes::check_indexes(reader)?;
            Ok(Value::Text(String::new()))
        }
        ("pg_prewarm", [relation, ..]) => {
            let Some(wanted) = relation_name(relation) else {
                return Ok(Value::Null);
            };
            let base = crate::schemas::base_name(&wanted).to_owned();
            let table = crate::indexes::every_table(reader)?
                .into_iter()
                .find(|table| table.name == wanted || crate::schemas::base_name(&table.name) == base)
                .ok_or_else(|| {
                    SqlError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{wanted}\" does not exist"))
                })?;
            let mut read = count_entries(reader, &rows_prefix(table.id))?;
            for index in &table.indexes {
                read += count_entries(reader, &index_prefix(table.id, index.id))?;
            }
            Ok(Value::BigInt(read))
        }
        ("get_raw_page", _) => crate::page_inspection::raw_page(reader, values),
        ("pg_buffercache_summary", []) => Ok(Value::Text(match cache() {
            Some(summary) => format!(
                "({},{},{},0,)",
                summary.cached_pages,
                summary.frames.saturating_sub(summary.cached_pages),
                summary.dirty_pages
            ),
            None => "(0,0,0,0,)".to_owned(),
        })),
        _ => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {name} does not take these arguments"),
        )),
    }
}
