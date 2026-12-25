//! What an SQLite file keeps beside its tables: the header's `user_version` and
//! `application_id`, and the largest rowid of each `AUTOINCREMENT` table.

use crate::encoding::{NAMESPACE, TableDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;

pub(crate) const HEADER_VALUE_SPACE: u8 = 0x2E;
const USER_VERSION: u8 = 1;
const APPLICATION_ID: u8 = 2;

/// The header values a program keeps in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct HeaderValues {
    pub(crate) user_version: i32,
    pub(crate) application_id: i32,
}

fn key_of(which: u8) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(HEADER_VALUE_SPACE);
    key.push(which);
    key
}

fn read(reader: &dyn KeyValueRead, which: u8) -> SqlResult<i32> {
    let bytes = reader.get(&key_of(which))?;
    Ok(bytes
        .and_then(|bytes| <[u8; 4]>::try_from(bytes.as_slice()).ok())
        .map_or(0, i32::from_be_bytes))
}

pub(crate) fn header_values(reader: &dyn KeyValueRead) -> SqlResult<HeaderValues> {
    Ok(HeaderValues {
        user_version: read(reader, USER_VERSION)?,
        application_id: read(reader, APPLICATION_ID)?,
    })
}

pub(crate) fn set_user_version(writer: &mut dyn KeyValueWrite, version: i32) -> SqlResult<()> {
    writer.put(&key_of(USER_VERSION), &version.to_be_bytes())
}

pub(crate) fn set_application_id(writer: &mut dyn KeyValueWrite, id: i32) -> SqlResult<()> {
    writer.put(&key_of(APPLICATION_ID), &id.to_be_bytes())
}

/// The largest rowid an `AUTOINCREMENT` table ever gave, as `sqlite_sequence` shows it; `None`
/// before its first row.
pub(crate) fn largest_rowid(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
) -> SqlResult<Option<i64>> {
    let next = crate::execute::StoredRows::next_identity_value(reader, table)?;
    Ok(next.map(|next| next - 1).filter(|largest| *largest > 0))
}

/// Remembers that the row of an `AUTOINCREMENT` table is gone, so its rowid is not given
/// again. The table has a mark from its creation on; other tables have none.
pub(crate) fn note_deleted(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
) -> SqlResult<()> {
    if table.owns_sequence {
        return Ok(());
    }
    let Some(rowid) = table
        .auto_increment_column()
        .and_then(|at| row.get(at))
        .and_then(Value::as_integer)
    else {
        return Ok(());
    };
    match crate::sequences::drawn_identity(writer, table.id)? {
        Some(largest) if largest < rowid => {
            crate::sequences::keep_identity(writer, table.id, rowid)
        }
        _ => Ok(()),
    }
}

/// The refusal of what an SQLite file cannot hold.
pub(crate) fn not_in_a_file(what: &str) -> SqlError {
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("an SQLite file cannot hold {what}"),
    )
    .with_hint("Copy the data into an EggDB file, which holds it: eggdb restore new.db old.sqlite")
}
