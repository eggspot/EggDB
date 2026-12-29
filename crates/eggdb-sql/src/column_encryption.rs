//! Encrypted columns: their values are sealed in the stored row under a key of the column's own, or
//! of the tenant the row belongs to, and opened as the row is read.

use crate::encoding::{Column, IndexDefinition, NULL_IN_KEY, TableDefinition, encode_column_key};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::key_vault::{self, HeldKey};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::{SqlType, Value};

/// How a statement asks for a column to be encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnEncryption {
    /// Equal values look different in the file; no index can be over the column.
    Randomized,
    /// As `Randomized` in the rows, and an index may be over the column: it holds a keyed hash of
    /// each value, which shows only which rows have equal ones.
    Deterministic,
    /// Each value under a key of the tenant that this other column of the row names.
    PerTenant(String),
}

/// An encrypted column of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EncryptedColumn {
    pub(crate) column: usize,
    /// The number of its key in the database's key store.
    pub(crate) key: u64,
    pub(crate) deterministic: bool,
    /// The column that names the tenant whose key encrypts a row's value.
    pub(crate) tenant: Option<usize>,
}

impl TableDefinition {
    pub(crate) fn encryption_of(&self, column: usize) -> Option<&EncryptedColumn> {
        self.encrypted.iter().find(|entry| entry.column == column)
    }

    fn set_encryption(&mut self, column: usize, encryption: Option<EncryptedColumn>) {
        self.encrypted.retain(|entry| entry.column != column);
        self.encrypted.extend(encryption);
        self.encrypted.sort_by_key(|entry| entry.column);
    }

    /// The encrypted columns as they are numbered once `place` says where each column went;
    /// `None` for the one that is gone.
    pub(crate) fn encrypted_moved(
        &self,
        place: &dyn Fn(usize) -> Option<usize>,
    ) -> Vec<EncryptedColumn> {
        let mut moved: Vec<EncryptedColumn> = self
            .encrypted
            .iter()
            .filter_map(|entry| {
                Some(EncryptedColumn {
                    column: place(entry.column)?,
                    tenant: match entry.tenant {
                        Some(tenant) => Some(place(tenant)?),
                        None => None,
                    },
                    ..*entry
                })
            })
            .collect();
        moved.sort_by_key(|entry| entry.column);
        moved
    }

    pub(crate) fn encrypted_without_column(&self, removed: usize) -> Vec<EncryptedColumn> {
        self.encrypted_moved(&|column| match column.cmp(&removed) {
            std::cmp::Ordering::Less => Some(column),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(column - 1),
        })
    }

    /// How the statement that made the column would ask for its encryption.
    pub(crate) fn encryption_asked(&self, column: usize) -> Option<ColumnEncryption> {
        let entry = self.encryption_of(column)?;
        let tenant = entry.tenant.and_then(|tenant| self.columns.get(tenant));
        Some(match tenant {
            Some(tenant) => ColumnEncryption::PerTenant(tenant.name.clone()),
            None if entry.deterministic => ColumnEncryption::Deterministic,
            None => ColumnEncryption::Randomized,
        })
    }

    pub(crate) fn encrypted_parts_fit(&self) -> bool {
        self.encrypted.iter().enumerate().all(|(at, entry)| {
            entry.column < self.columns.len()
                && entry.key != 0
                && entry
                    .tenant
                    .is_none_or(|tenant| tenant < self.columns.len() && tenant != entry.column)
                && at
                    .checked_sub(1)
                    .and_then(|previous| self.encrypted.get(previous))
                    .is_none_or(|previous| previous.column < entry.column)
        })
    }
}

impl IndexDefinition {
    /// The encrypted column of `table` that the index's part at `position` is over.
    pub(crate) fn encrypted_part<'t>(
        &self,
        table: &'t TableDefinition,
        position: usize,
    ) -> Option<&'t EncryptedColumn> {
        if table.encrypted.is_empty() || self.expression_at(position).is_some() {
            return None;
        }
        table.encryption_of(*self.columns.get(position)?)
    }

    pub(crate) fn has_encrypted_parts(&self, table: &TableDefinition) -> bool {
        (0..self.columns.len()).any(|position| self.encrypted_part(table, position).is_some())
    }
}

/// Brings the keys of the table's encrypted columns into the process.
pub(crate) fn ensure_loaded(reader: &dyn KeyValueRead, table: &TableDefinition) -> SqlResult<()> {
    match table.encrypted.is_empty() {
        true => Ok(()),
        false => key_vault::ensure_loaded(reader),
    }
}

/// `row` as `table` stores it, its encrypted columns sealed.
pub(crate) fn encode_table_row(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
) -> SqlResult<Vec<u8>> {
    let mut out = Vec::new();
    encode_table_row_into(&mut out, writer, table, row)?;
    Ok(out)
}

pub(crate) fn encode_table_row_into(
    out: &mut Vec<u8>,
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
) -> SqlResult<()> {
    if table.encrypted.is_empty() {
        crate::encoding::encode_row_into(out, row);
        return Ok(());
    }
    crate::encoding::start_row(out, row.len());
    for (column, value) in row.iter().enumerate() {
        match table.encryption_of(column) {
            Some(encryption) if !value.is_null() => {
                let tenant = encryption
                    .tenant
                    .and_then(|tenant| row.get(tenant))
                    .and_then(Value::to_text);
                let id = match tenant {
                    Some(tenant) => key_vault::tenant_key(writer, encryption.key, &tenant)?,
                    None => encryption.key,
                };
                let HeldKey::Usable(key) = key_vault::key(id)? else {
                    return Err(key_vault::closed());
                };
                let mut plain = Vec::new();
                crate::encoding::encode_row_value(&mut plain, value);
                crate::encoding::push_sealed_value(out, id, &key.seal(id, &plain)?);
            }
            _ => crate::encoding::encode_row_value(out, value),
        }
    }
    Ok(())
}

/// The value sealed under the key numbered `id`, NULL once that key is destroyed.
pub(crate) fn open_value(id: u64, sealed: &[u8], column: &Column) -> SqlResult<Value> {
    match key_vault::key(id)? {
        HeldKey::Usable(key) => crate::encoding::decode_row_value(&key.open(id, sealed)?, column),
        HeldKey::Destroyed => Ok(Value::Null),
    }
}

/// The part of an index key that stands for a value of an encrypted column, given the part an
/// index over the plain value would have. `None` when the key store is closed.
pub(crate) fn blinded_part(encryption: &EncryptedColumn, plain: &[u8]) -> Option<Vec<u8>> {
    let mut part = Vec::new();
    if plain == [NULL_IN_KEY] {
        encode_column_key(&mut part, &Value::Null, SqlType::Bytea);
        return Some(part);
    }
    let Ok(HeldKey::Usable(key)) = key_vault::key(encryption.key) else {
        return None;
    };
    encode_column_key(&mut part, &Value::Bytea(key.blinded(plain)), SqlType::Bytea);
    Some(part)
}

fn refused(table: &TableDefinition, column: usize, why: &str) -> SqlError {
    let name = table
        .columns
        .get(column)
        .map_or("?", |column| column.name.as_str());
    SqlError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!(
            "column \"{name}\" of table \"{}\" cannot be encrypted: {why}",
            crate::schemas::base_name(&table.name)
        ),
    )
}

/// Refuses `index` when it would hold a value of an encrypted column readable.
pub(crate) fn check_index(table: &TableDefinition, index: &IndexDefinition) -> SqlResult<()> {
    for entry in &table.encrypted {
        if !index.reads(table, entry.column) {
            continue;
        }
        let hashes_it = entry.deterministic
            && entry.tenant.is_none()
            && index.inverted.is_empty()
            && index.is_over_columns()
            && !index.is_exclusion()
            && !index.has_collations()
            && !index.has_own_order()
            && index
                .columns_read(table)
                .iter()
                .all(|column| index.columns.contains(column));
        if !hashes_it {
            return Err(refused(table, entry.column, "an index over it would show its values")
                .with_hint("Encrypt it as 'deterministic' (NO SALT in Oracle's dialect), which lets a plain index over the column hold keyed hashes, or index eggdb_blind_index(column, key) of another column.")
                .with_oracle_code(28338));
        }
    }
    Ok(())
}

/// Refuses `columns` of `table` in a foreign key when one is encrypted.
pub(crate) fn check_foreign_key(table: &TableDefinition, columns: &[usize]) -> SqlResult<()> {
    match columns
        .iter()
        .find(|&&column| table.encryption_of(column).is_some())
    {
        Some(&column) => {
            Err(refused(table, column, "a foreign key names it").with_oracle_code(28335))
        }
        None => Ok(()),
    }
}

fn check_column(table: &TableDefinition, column: usize) -> SqlResult<()> {
    let Some(found) = table.columns.get(column) else {
        return Err(crate::encoding::corrupt("table definition"));
    };
    if table.primary_key.contains(&column) {
        return Err(refused(table, column, "it is in the primary key, which rows are stored by")
            .with_hint("Use a number or a uuid as the primary key, and a unique constraint on the column encrypted as 'deterministic'."));
    }
    if found.auto_increment {
        return Err(refused(table, column, "it numbers the table's rows"));
    }
    if table.is_generated(column) {
        return Err(refused(table, column, "it is generated from other columns"));
    }
    if !crate::generated_columns::dependents_of(table, column).is_empty() {
        return Err(refused(
            table,
            column,
            "a generated column would show its values",
        ));
    }
    if table
        .foreign_keys
        .iter()
        .any(|key| key.columns.contains(&column))
    {
        return check_foreign_key_of(table, column);
    }
    Ok(())
}

fn check_foreign_key_of(table: &TableDefinition, column: usize) -> SqlResult<()> {
    Err(refused(table, column, "a foreign key names it").with_oracle_code(28335))
}

/// Gives `column` of `table` the encryption a statement asks for, under a new key.
pub(crate) fn define(
    writer: &mut dyn KeyValueWrite,
    table: &mut TableDefinition,
    column: usize,
    asked: &ColumnEncryption,
) -> SqlResult<()> {
    if crate::temporary::is_temporary_name(&table.name)
        || crate::temp_tables::is_temp_table(&table.name)
    {
        return Err(refused(table, column, "the table is temporary"));
    }
    check_column(table, column)?;
    let tenant = match asked {
        ColumnEncryption::PerTenant(name) => {
            let tenant = table
                .column_index(name)
                .filter(|&tenant| tenant != column)
                .ok_or_else(|| {
                    refused(
                        table,
                        column,
                        &format!("the table has no other column \"{name}\" to name the tenant"),
                    )
                })?;
            if table.encryption_of(tenant).is_some() {
                return Err(refused(
                    table,
                    column,
                    "the column that names the tenant is encrypted itself",
                ));
            }
            Some(tenant)
        }
        _ => None,
    };
    if table
        .encrypted
        .iter()
        .any(|entry| entry.tenant == Some(column))
    {
        return Err(refused(
            table,
            column,
            "it names the tenant of another encrypted column",
        ));
    }
    let key = key_vault::new_key(writer)?;
    table.set_encryption(
        column,
        Some(EncryptedColumn {
            column,
            key,
            deterministic: *asked == ColumnEncryption::Deterministic,
            tenant,
        }),
    );
    for index in &table.indexes {
        check_index(table, index)?;
    }
    Ok(())
}

fn stored_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    name: &str,
) -> SqlResult<std::sync::Arc<TableDefinition>> {
    tables.table(reader, name)?.ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!(
                "relation \"{}\" does not exist",
                crate::schemas::base_name(name)
            ),
        )
    })
}

fn position_of(table: &TableDefinition, column: &crate::ast::Name) -> SqlResult<usize> {
    table.column_index(&column.text).ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_COLUMN,
            format!(
                "column \"{}\" of relation \"{}\" does not exist",
                column.text,
                crate::schemas::base_name(&table.name)
            ),
        )
        .at(column.position)
    })
}

/// `ALTER TABLE ... ALTER COLUMN ... SET (eggdb.encrypted = ...)` and Oracle's `MODIFY (c ENCRYPT)`:
/// encrypts the column, under a new key, or no longer, and writes the table's rows again.
pub(crate) fn alter_column(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    column: &crate::ast::Name,
    asked: Option<&ColumnEncryption>,
) -> SqlResult<()> {
    let table = (*stored_table(writer, tables, name)?).clone();
    let position = position_of(&table, column)?;
    let mut changed = table.clone();
    match asked {
        Some(asked) => {
            crate::constraints::refuse_encrypting_referenced(writer, &table, position)?;
            changed.set_encryption(position, None);
            define(writer, &mut changed, position, asked)
                .map_err(|error| error.at_if_unplaced(column.position))?;
        }
        None if table.encryption_of(position).is_none() => {
            return Err(SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("column \"{}\" is not encrypted", column.text),
            )
            .with_oracle_code(28334)
            .at(column.position));
        }
        None => changed.set_encryption(position, None),
    }
    store_again(writer, &table, &changed)
}

/// Oracle's `ALTER TABLE ... REKEY`: every encrypted column gets a new key.
pub(crate) fn rekey_table(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
) -> SqlResult<()> {
    let table = (*stored_table(writer, tables, name)?).clone();
    if table.encrypted.is_empty() {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(
                "table \"{}\" has no encrypted column",
                crate::schemas::base_name(&table.name)
            ),
        )
        .with_oracle_code(28334));
    }
    let mut changed = table.clone();
    for entry in &mut changed.encrypted {
        entry.key = key_vault::new_key(writer)?;
    }
    store_again(writer, &table, &changed)
}

fn store_again(
    writer: &mut dyn KeyValueWrite,
    old: &TableDefinition,
    new: &TableDefinition,
) -> SqlResult<()> {
    if old.rebuild.is_some() {
        return Err(SqlError::new(
            SqlState::OBJECT_IN_USE,
            format!(
                "table \"{}\" is being rebuilt by another ALTER TABLE",
                crate::schemas::base_name(&old.name)
            ),
        ));
    }
    crate::alter::store_rows_again(writer, old, new)?;
    crate::statistics::forget(writer, &new.name)?;
    for entry in &old.encrypted {
        if !new.encrypted.iter().any(|kept| kept.key == entry.key) {
            key_vault::forget_key(writer, entry.key)?;
        }
    }
    Ok(())
}

/// Destroys the key of `tenant`'s values in an encrypted column, which read as NULL from then on.
pub(crate) fn destroy_tenant_key(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    column: &crate::ast::Name,
    tenant: &str,
) -> SqlResult<()> {
    let table = stored_table(writer, tables, name)?;
    let position = position_of(&table, column)?;
    let Some(encryption) = table
        .encryption_of(position)
        .filter(|entry| entry.tenant.is_some())
    else {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("column \"{}\" has no keys per tenant", column.text),
        )
        .at(column.position));
    };
    if key_vault::destroy_tenant_key(writer, encryption.key, tenant)? {
        return key_vault::ensure_loaded(&*writer);
    }
    Err(SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("\"{tenant}\" has no key in column \"{}\"", column.text),
    )
    .at(column.position))
}

/// Removes the keys of a table that is dropped, so nothing left of its encrypted columns in the
/// file can be read.
pub(crate) fn forget_table(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
) -> SqlResult<()> {
    for entry in &table.encrypted {
        key_vault::forget_key(writer, entry.key)?;
    }
    Ok(())
}

/// Refuses to drop a column that names the tenant of an encrypted one.
pub(crate) fn check_drop(table: &TableDefinition, column: usize) -> SqlResult<()> {
    match table
        .encrypted
        .iter()
        .find(|entry| entry.tenant == Some(column))
    {
        Some(entry) => Err(SqlError::new(
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            format!(
                "cannot drop column \"{}\": it names the tenant whose key encrypts column \"{}\"",
                table.columns[column].name, table.columns[entry.column].name
            ),
        )),
        None => Ok(()),
    }
}

/// Whether the statistics of `column` may show its values.
pub(crate) fn shows_values(table: &TableDefinition, column: usize) -> bool {
    table.encryption_of(column).is_none()
}
