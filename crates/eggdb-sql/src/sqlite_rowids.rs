//! `INSERT INTO t (rowid, …)` in SQLite's dialect, for a table without an `INTEGER PRIMARY KEY`:
//! the rowid is the number EggDB keeps the row under, not a column of it.

use crate::Dialect;
use crate::ast::{Insert, InsertSource, InsertValue};
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope};
use crate::system_columns::SQLITE_ROWIDS;
use crate::types::{SqlType, Value};

/// `insert` without its rowid column, and the rowid each row was given.
pub(crate) type SplitInsert = (Insert, Vec<Option<i64>>);

fn rowid_of(value: &InsertValue) -> SqlResult<Option<i64>> {
    let InsertValue::Expr(expr) = value else {
        return Ok(None);
    };
    let constants = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    match crate::type_affinity::TypeAffinity::Integer.stored(crate::types::storage_class_value(
        constants.eval(expr, Some(SqlType::BigInt))?,
    )) {
        Value::Null => Ok(None),
        Value::BigInt(rowid) => Ok(Some(rowid)),
        _ => Err(
            SqlError::new(SqlState::DATATYPE_MISMATCH, "datatype mismatch").with_sqlite_code(20),
        ),
    }
}

/// Takes the rowid column out of `insert` when it names one that is no column of `table`.
pub(crate) fn split(table: &TableDefinition, insert: &Insert) -> SqlResult<Option<SplitInsert>> {
    if crate::constraints::current_dialect() != Dialect::Sqlite || !table.primary_key.is_empty() {
        return Ok(None);
    }
    let Some(at) = insert.columns.as_ref().and_then(|names| {
        names.iter().position(|name| {
            SQLITE_ROWIDS.contains(&name.text.as_str()) && table.column_index(&name.text).is_none()
        })
    }) else {
        return Ok(None);
    };
    let mut rest = insert.clone();
    if let Some(names) = rest.columns.as_mut() {
        names.remove(at);
    }
    let mut rowids = Vec::new();
    if let InsertSource::Values(rows) = &mut rest.source {
        rowids.reserve(rows.len());
        for row in rows.iter_mut() {
            if at >= row.len() {
                return Err(SqlError::syntax(
                    format!("{} values for {} columns", row.len(), row.len() + 1),
                    insert.table.name.position,
                ));
            }
            rowids.push(rowid_of(&row.remove(at))?);
        }
    }
    Ok(Some((rest, rowids)))
}
