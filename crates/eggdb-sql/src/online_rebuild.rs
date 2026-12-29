//! `ALTER TABLE` changes that rewrite every row, run in steps that block neither reads nor writes
//! (#357). The first commit records the table's new definition inside the old one, under a table
//! id of its own; from then on every row written to the table is also written, converted, into the
//! new definition, and every row deleted is deleted there too. Commits of
//! [`REBUILD_STEP_ROWS`] rows copy the rows already there. One short commit then puts the new
//! definition in the old one's place, and later commits erase the old rows and index entries,
//! which no definition names any more.

use crate::encoding::{
    IndexDefinition, TableDefinition, decode_row, index_prefix, prefix_end, rows_prefix, table_key,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::indexes;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{Conversion, Value, convert};

/// The most rows one step copies or erases.
pub(crate) const REBUILD_STEP_ROWS: usize = 4096;

/// Where an online rebuild stands between its commits: the table and the next row to copy.
#[derive(Debug, Clone)]
pub(crate) struct OnlineRebuild {
    pub(crate) table: String,
    pub(crate) next_row: Vec<u8>,
}

/// Stored data no definition names any more, erased in steps: the rows and index entries of a
/// table id.
#[derive(Debug, Clone)]
pub(crate) struct LeftoverData {
    pub(crate) definition: TableDefinition,
    pub(crate) next_index: usize,
}

fn converted(shadow: &TableDefinition, row: &[Value]) -> SqlResult<Vec<Value>> {
    row.iter()
        .zip(&shadow.columns)
        .map(|(value, column)| {
            if matches!(value, Value::Null) {
                Ok(Value::Null)
            } else {
                convert(value.clone(), column.sql_type, Conversion::Assignment).map_err(|error| {
                    if error.state() == SqlState::CANNOT_COERCE {
                        SqlError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!(
                                "column \"{}\" cannot be cast automatically to type {}",
                                column.name,
                                column.sql_type.name()
                            ),
                        )
                    } else {
                        error
                    }
                })
            }
        })
        .collect()
}

fn shadow_key(
    table: &TableDefinition,
    shadow: &TableDefinition,
    row: &[Value],
    key: &[u8],
) -> Vec<u8> {
    if table.primary_key.is_empty() {
        let mut moved = rows_prefix(shadow.id);
        moved.extend_from_slice(key.get(rows_prefix(table.id).len()..).unwrap_or_default());
        moved
    } else {
        crate::execute::row_key(shadow, row)
    }
}

fn remove_shadow_row(
    writer: &mut dyn KeyValueWrite,
    shadow: &TableDefinition,
    key: &[u8],
) -> SqlResult<()> {
    if let Some(bytes) = writer.get(key)? {
        let stored = decode_row(&bytes, &shadow.columns)?;
        indexes::delete_entries(writer, shadow, &stored, key)?;
        writer.delete(key)?;
    }
    Ok(())
}

/// Whether the constraint `rebuilt` backs is deferrable and `table` itself holds the conflict, whose
/// check then waits for the end of the statement or of the transaction.
fn waits_in(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    rebuilt: &IndexDefinition,
    row: &[Value],
    key: &[u8],
) -> SqlResult<bool> {
    if rebuilt.is_immediate() {
        return Ok(false);
    }
    match table
        .indexes
        .iter()
        .find(|index| index.name == rebuilt.name)
    {
        Some(index) => Ok(indexes::unique_conflict(reader, table, index, row, key)?.is_some()),
        None => Ok(false),
    }
}

/// Writes `row`, just stored under `key` in `table`, into the definition an online rebuild is
/// making, converted to its column types; nothing when no rebuild runs. A value that does not
/// convert, or a converted row that collides on a unique index, refuses the write.
pub(crate) fn mirror_write(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
    key: &[u8],
) -> SqlResult<()> {
    let Some(shadow) = &table.rebuild else {
        return Ok(());
    };
    let written = row;
    let row = converted(shadow, row)?;
    let target = shadow_key(table, shadow, &row, key);
    remove_shadow_row(writer, shadow, &target)?;
    for index in &shadow.indexes {
        let Some(other) = indexes::unique_conflict(&*writer, shadow, index, &row, &target)? else {
            continue;
        };
        if !waits_in(&*writer, table, index, written, key)? {
            return Err(indexes::conflict_error(
                &*writer, shadow, index, &row, &other,
            ));
        }
    }
    let encoded = crate::column_encryption::encode_table_row(writer, shadow, &row)?;
    writer.put(&target, &encoded)?;
    indexes::put_entries(writer, shadow, &row, &target)
}

/// Deletes from the definition an online rebuild is making the row `row` that was just deleted
/// from `table` under `key`; nothing when no rebuild runs or the row was never copied.
pub(crate) fn mirror_erase(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
    key: &[u8],
) -> SqlResult<()> {
    let Some(shadow) = &table.rebuild else {
        return Ok(());
    };
    let Ok(row) = converted(shadow, row) else {
        return Ok(());
    };
    let target = shadow_key(table, shadow, &row, key);
    remove_shadow_row(writer, shadow, &target)
}

/// Whether `table` has a rebuild running, which keeps other changes to its definition waiting.
pub(crate) fn refuse_while_rebuilding(table: &TableDefinition) -> SqlResult<()> {
    if table.rebuild.is_some() {
        return Err(SqlError::new(
            SqlState::OBJECT_IN_USE,
            format!(
                "table \"{}\" is being changed by an ALTER TABLE that runs in steps",
                table.name
            ),
        )
        .with_hint("Repeat that ALTER TABLE to finish it, then run this statement again."));
    }
    Ok(())
}

/// The first commit of an online rebuild of `table` into `new`, the definition the `ALTER TABLE`
/// makes: `new` gets a table id of its own and is recorded in `table`, so writes from now on are
/// mirrored into it.
pub(crate) fn begin(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    mut new: TableDefinition,
) -> SqlResult<OnlineRebuild> {
    new.id = crate::alter::next_table_id(writer)?;
    new.rebuild = None;
    let prefix = rows_prefix(new.id);
    let mut taken = false;
    writer.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |_, _| {
            taken = true;
            Ok(false)
        },
    )?;
    if taken {
        return Err(crate::encoding::corrupt("table numbering"));
    }
    let mut recorded = table.clone();
    recorded.rebuild = Some(Box::new(new));
    writer.put(&table_key(&recorded.name), &recorded.encode())?;
    Ok(OnlineRebuild {
        table: table.name.clone(),
        next_row: rows_prefix(table.id),
    })
}

fn rebuilding(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    name: &str,
) -> SqlResult<TableDefinition> {
    let stopped = || {
        SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(
                "the change of table \"{name}\" that ran in steps was stopped by another session"
            ),
        )
    };
    let table = tables.table(reader, name)?.ok_or_else(stopped)?;
    if table.rebuild.is_none() {
        return Err(stopped());
    }
    Ok((*table).clone())
}

/// One later commit: copies up to [`REBUILD_STEP_ROWS`] rows from `rebuild.next_row` on, and says
/// whether every row is copied. A row written by others since the rebuild began is copied again,
/// from its current value, which changes nothing.
pub(crate) fn copy_step(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    rebuild: &mut OnlineRebuild,
) -> SqlResult<bool> {
    let table = rebuilding(writer, tables, &rebuild.table)?;
    let end = prefix_end(&rows_prefix(table.id));
    let mut batch: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
    writer.scan(
        &rebuild.next_row,
        &end,
        ScanDirection::Forward,
        &mut |key, bytes| {
            batch.push((key.to_vec(), decode_row(bytes, &table.columns)?));
            Ok(batch.len() < REBUILD_STEP_ROWS)
        },
    )?;
    let done = batch.len() < REBUILD_STEP_ROWS;
    for (key, row) in &batch {
        mirror_write(writer, &table, row, key)?;
    }
    if let Some((last, _)) = batch.last() {
        rebuild.next_row = last.clone();
        rebuild.next_row.push(0);
    }
    Ok(done)
}

/// The short commit that ends a rebuild: the new definition takes the table's place under its
/// name, and the old definition comes back as data to erase in steps.
pub(crate) fn finish(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    rebuild: &OnlineRebuild,
) -> SqlResult<LeftoverData> {
    let mut table = rebuilding(writer, tables, &rebuild.table)?;
    let Some(new) = table.rebuild.take() else {
        return Err(crate::encoding::corrupt("online rebuild"));
    };
    let mut new = *new;
    (new.referenced, new.owns_sequence) = crate::constraints::flags_of(writer, &table.name)?;
    writer.put(&table_key(&new.name), &new.encode())?;
    Ok(LeftoverData {
        definition: table,
        next_index: 0,
    })
}

/// The commit that stops a rebuild that failed: the table keeps its definition, and the rows the
/// rebuild had copied come back as data to erase in steps. Nothing when no rebuild is recorded.
pub(crate) fn abandon(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
) -> SqlResult<Option<LeftoverData>> {
    let Some(table) = tables.table(writer, name)? else {
        return Ok(None);
    };
    let mut table = (*table).clone();
    let Some(new) = table.rebuild.take() else {
        return Ok(None);
    };
    writer.put(&table_key(&table.name), &table.encode())?;
    Ok(Some(LeftoverData {
        definition: *new,
        next_index: 0,
    }))
}

/// One commit of erasing leftover data: up to [`REBUILD_STEP_ROWS`] keys of its index entries,
/// index by index with the labels of each, then of its rows. Says whether everything is erased.
pub(crate) fn erase_step(
    writer: &mut dyn KeyValueWrite,
    leftover: &mut LeftoverData,
) -> SqlResult<bool> {
    let definition = &leftover.definition;
    let last = definition.indexes.len() * 2;
    let prefix = match definition.indexes.get(leftover.next_index / 2) {
        Some(index) if leftover.next_index.is_multiple_of(2) => {
            index_prefix(definition.id, index.id)
        }
        Some(index) => index_prefix(definition.id, crate::operator_classes::labels_id(index.id)),
        None => rows_prefix(definition.id),
    };
    let mut keys: Vec<Vec<u8>> = Vec::new();
    writer.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, _| {
            keys.push(key.to_vec());
            Ok(keys.len() < REBUILD_STEP_ROWS)
        },
    )?;
    for key in &keys {
        writer.delete(key)?;
    }
    if keys.len() < REBUILD_STEP_ROWS {
        if leftover.next_index >= last {
            return Ok(true);
        }
        leftover.next_index += 1;
    }
    Ok(false)
}
