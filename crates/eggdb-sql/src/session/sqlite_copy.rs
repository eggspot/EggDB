use super::sqlite::{kept_create_text, kept_index_text, listed_views};
use super::{QueryResult, Session};
use crate::ast::VacuumInto;
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::schema::{TableSchema, read_tables};
use crate::store::KeyValueRead;
use crate::types::Value;
use eggdb_sqlite_format::{
    KeyCollation, KeyOrder, OwnCollation, SchemaEntry, SqliteObject, SqliteRow, SqliteValue,
};
use std::sync::Arc;

const CONSTRAINT_INDEX_PREFIX: &str = "sqlite_autoindex_";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstraintKind {
    PrimaryKey,
    Unique,
}

struct Word {
    upper: String,
    depth: usize,
}

fn closing_quote(chars: &[char], open: usize) -> usize {
    let close = if chars[open] == '[' { ']' } else { chars[open] };
    let mut at = open + 1;
    while at < chars.len() {
        if chars[at] == close {
            if close != ']' && chars.get(at + 1) == Some(&close) {
                at += 2;
                continue;
            }
            return at + 1;
        }
        at += 1;
    }
    chars.len()
}

fn words_of(text: &str) -> Vec<Word> {
    let chars: Vec<char> = text.chars().collect();
    let mut words = Vec::new();
    let mut depth = 0usize;
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '\'' | '"' | '`' | '[' => at = closing_quote(&chars, at),
            '(' => {
                depth += 1;
                at += 1;
            }
            ')' => {
                depth = depth.saturating_sub(1);
                at += 1;
            }
            '-' if chars.get(at + 1) == Some(&'-') => {
                while at < chars.len() && chars[at] != '\n' {
                    at += 1;
                }
            }
            letter if letter.is_ascii_alphabetic() || letter == '_' => {
                let start = at;
                while at < chars.len()
                    && (chars[at].is_ascii_alphanumeric() || chars[at] == '_' || chars[at] == '$')
                {
                    at += 1;
                }
                words.push(Word {
                    upper: chars[start..at]
                        .iter()
                        .collect::<String>()
                        .to_ascii_uppercase(),
                    depth,
                });
            }
            _ => at += 1,
        }
    }
    words
}

fn without_rowid(words: &[Word]) -> bool {
    words.windows(2).any(|pair| {
        pair[0].depth == 0
            && pair[1].depth == 0
            && pair[0].upper == "WITHOUT"
            && pair[1].upper == "ROWID"
    })
}

fn constraint_order(words: &[Word]) -> Vec<ConstraintKind> {
    words
        .iter()
        .filter(|word| word.depth == 1)
        .filter_map(|word| match word.upper.as_str() {
            "PRIMARY" => Some(ConstraintKind::PrimaryKey),
            "UNIQUE" => Some(ConstraintKind::Unique),
            _ => None,
        })
        .collect()
}

fn rowid_alias(definition: &TableDefinition) -> Option<usize> {
    match definition.primary_key.as_slice() {
        [only]
            if definition
                .columns
                .get(*only)
                .is_some_and(|column| column.auto_increment) =>
        {
            Some(*only)
        }
        _ => None,
    }
}

fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::SmallInt(number) => Some(i64::from(*number)),
        Value::Integer(number) => Some(i64::from(*number)),
        Value::BigInt(number) => Some(*number),
        _ => None,
    }
}

pub(crate) fn sqlite_value(value: &Value) -> SqliteValue {
    match value {
        Value::Null => SqliteValue::Null,
        Value::Boolean(flag) => SqliteValue::Integer(i64::from(*flag)),
        Value::SmallInt(_) | Value::Integer(_) | Value::BigInt(_) => {
            integer_of(value).map_or(SqliteValue::Null, SqliteValue::Integer)
        }
        Value::Real(number) => SqliteValue::Real(f64::from(*number)),
        Value::Double(number) => SqliteValue::Real(*number),
        Value::Text(text) | Value::Bpchar(text) | Value::Json(text) | Value::Jsonb(text) => {
            SqliteValue::Text(text.clone())
        }
        Value::Bytea(bytes) => SqliteValue::Blob(bytes.clone()),
        Value::Numeric(_) => {
            let text = value.to_text().unwrap_or_default();
            if let Ok(number) = text.parse::<i64>() {
                SqliteValue::Integer(number)
            } else if let Ok(number) = text.parse::<f64>() {
                SqliteValue::Real(number)
            } else {
                SqliteValue::Text(text)
            }
        }
        other => other.to_text().map_or(SqliteValue::Null, SqliteValue::Text),
    }
}

/// Which key of its table an index of an SQLite file keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DescribedKey {
    /// The primary key, which EggDB keeps the rows under.
    PrimaryKey,
    /// The index at this place of the table's definition.
    Index(usize),
}

/// An index as an SQLite file lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DescribedIndex {
    pub(crate) name: String,
    pub(crate) sql: Option<String>,
    pub(crate) key: DescribedKey,
}

/// A table as an SQLite file lists it, and how its rows become records.
#[derive(Debug, Clone)]
pub(crate) struct DescribedTable {
    pub(crate) name: String,
    pub(crate) sql: String,
    pub(crate) definition: Arc<TableDefinition>,
    /// The `INTEGER PRIMARY KEY` column, whose value is the rowid.
    pub(crate) alias: Option<usize>,
    pub(crate) without_rowid: bool,
    pub(crate) autoincrement: bool,
    pub(crate) indexes: Vec<DescribedIndex>,
}

/// Everything of a database an SQLite file holds.
#[derive(Debug, Clone, Default)]
pub(crate) struct DescribedSchema {
    pub(crate) tables: Vec<DescribedTable>,
    /// The views and triggers, whose root page is 0.
    pub(crate) others: Vec<SchemaEntry>,
}

impl DescribedTable {
    /// The rowid of a row, when the row itself or its key tells it; `None` for a table whose
    /// rows are kept under another key.
    pub(crate) fn rowid(&self, row_key: &[u8], row: &[Value]) -> Option<i64> {
        if let Some(alias) = self.alias {
            return row.get(alias).and_then(integer_of);
        }
        if !self.definition.primary_key.is_empty() {
            return None;
        }
        let prefix = crate::encoding::rows_prefix(self.definition.id).len();
        let id: [u8; 8] = row_key.get(prefix..)?.try_into().ok()?;
        Some(u64::from_be_bytes(id) as i64)
    }

    fn is_virtual(&self, column: usize) -> bool {
        self.definition
            .generated
            .iter()
            .any(|generated| generated.column == column && !generated.stored)
    }

    /// The row as the file's record: the primary key's columns first in a `WITHOUT ROWID`
    /// table, NULL for the rowid's column, and no virtual columns.
    pub(crate) fn record(&self, row: &[Value]) -> Vec<SqliteValue> {
        let key: &[usize] = if self.without_rowid {
            &self.definition.primary_key
        } else {
            &[]
        };
        key.iter()
            .copied()
            .chain((0..self.definition.columns.len()).filter(|column| !key.contains(column)))
            .filter(|column| !self.is_virtual(*column))
            .map(|column| {
                if Some(column) == self.alias {
                    SqliteValue::Null
                } else {
                    row.get(column).map_or(SqliteValue::Null, sqlite_value)
                }
            })
            .collect()
    }

    /// The columns a `WITHOUT ROWID` table's index keeps after its own to name the row.
    fn key_columns_after(&self, key: &DescribedKey) -> Vec<usize> {
        let own: &[usize] = match key {
            DescribedKey::PrimaryKey => return Vec::new(),
            DescribedKey::Index(at) => self
                .definition
                .indexes
                .get(*at)
                .map_or(&[], |index| &index.columns),
        };
        self.definition
            .primary_key
            .iter()
            .copied()
            .filter(|column| !own.contains(column))
            .collect()
    }

    /// The index's entry for a row; `None` when a partial index leaves the row out.
    pub(crate) fn entry(
        &self,
        reader: &dyn KeyValueRead,
        key: &DescribedKey,
        row: &[Value],
        rowid: i64,
    ) -> SqlResult<Option<Vec<SqliteValue>>> {
        let of_column = |column: usize| {
            if Some(column) == self.alias {
                SqliteValue::Integer(rowid)
            } else {
                row.get(column).map_or(SqliteValue::Null, sqlite_value)
            }
        };
        let mut entry: Vec<SqliteValue> = match key {
            DescribedKey::PrimaryKey => self
                .definition
                .primary_key
                .iter()
                .copied()
                .map(of_column)
                .collect(),
            DescribedKey::Index(at) => {
                let Some(index) = self.definition.indexes.get(*at) else {
                    return Ok(None);
                };
                let Some(values) = index.key_values(reader, &self.definition, row)? else {
                    return Ok(None);
                };
                (0..values.len())
                    .map(|position| sqlite_value(values.at(position)))
                    .collect()
            }
        };
        if self.without_rowid {
            entry.extend(self.key_columns_after(key).into_iter().map(of_column));
        } else {
            entry.push(SqliteValue::Integer(rowid));
        }
        Ok(Some(entry))
    }

    fn column_order(&self, column: usize) -> KeyOrder {
        KeyOrder {
            descending: false,
            collation: self
                .definition
                .columns
                .get(column)
                .and_then(|column| column.sql_type.text_order())
                .map_or(KeyCollation::Binary, collation_of),
        }
    }

    /// How the entries of an index sort, the values that name the row included.
    pub(crate) fn orders(&self, key: &DescribedKey) -> Vec<KeyOrder> {
        let mut orders: Vec<KeyOrder> = match key {
            DescribedKey::PrimaryKey => self
                .definition
                .primary_key
                .iter()
                .map(|column| self.column_order(*column))
                .collect(),
            DescribedKey::Index(at) => {
                self.definition
                    .indexes
                    .get(*at)
                    .map_or_else(Vec::new, |index| {
                        index
                            .columns
                            .iter()
                            .enumerate()
                            .map(|(position, column)| {
                                let own = index
                                    .collation_at(position)
                                    .map(|own| collation_of(own.order));
                                KeyOrder {
                                    descending: index.sort_options.is_descending(position),
                                    collation: match (own, index.expression_at(position)) {
                                        (Some(own), _) => own,
                                        (None, Some(_)) => KeyCollation::Binary,
                                        (None, None) => self.column_order(*column).collation,
                                    },
                                }
                            })
                            .collect()
                    })
            }
        };
        if self.without_rowid {
            let after = self.key_columns_after(key);
            orders.extend(after.into_iter().map(|column| self.column_order(column)));
        }
        orders
    }
}

fn collation_of(order: crate::collations::TextOrder) -> KeyCollation {
    match order {
        crate::collations::TextOrder::NoCase => KeyCollation::NoCase,
        crate::collations::TextOrder::Rtrim => KeyCollation::Rtrim,
        crate::collations::TextOrder::Application(number) => KeyCollation::Own(OwnCollation {
            number,
            compare: compare_by_function,
        }),
        _ => KeyCollation::Binary,
    }
}

fn compare_by_function(number: u16, left: &str, right: &str) -> std::cmp::Ordering {
    crate::native_functions::compare_collated(number, left, right)
}

fn constraint_keys(
    definition: &TableDefinition,
    primary_key_apart: bool,
    words: &[Word],
) -> Vec<DescribedKey> {
    let mut primary_key = primary_key_apart.then_some(DescribedKey::PrimaryKey);
    let mut uniques = definition
        .indexes
        .iter()
        .enumerate()
        .filter(|(_, index)| index.name.starts_with(CONSTRAINT_INDEX_PREFIX))
        .map(|(at, _)| DescribedKey::Index(at));
    let mut keys = Vec::new();
    for kind in constraint_order(words) {
        match kind {
            ConstraintKind::PrimaryKey => keys.extend(primary_key.take()),
            ConstraintKind::Unique => keys.extend(uniques.next()),
        }
    }
    if let Some(key) = primary_key {
        keys.insert(0, key);
    }
    keys.extend(uniques);
    keys
}

fn describe_table(
    reader: &dyn KeyValueRead,
    cache: &mut TableCache,
    table: &TableSchema,
) -> SqlResult<DescribedTable> {
    let sql = kept_create_text(reader, table)?;
    let words = words_of(&sql);
    let without_rowid = without_rowid(&words);
    let definition = cache.table(reader, &table.name)?.ok_or_else(|| {
        SqlError::new(
            SqlState::INTERNAL_ERROR,
            format!("table \"{}\" vanished while it was copied", table.name),
        )
    })?;
    let alias = if without_rowid {
        None
    } else {
        rowid_alias(&definition)
    };
    let shown_name = crate::schemas::base_name(&table.name);
    let shown_name = crate::sqlite_schema_text::written_table_name(&sql)
        .filter(|written| written.eq_ignore_ascii_case(shown_name))
        .unwrap_or_else(|| shown_name.to_owned());
    let primary_key_apart = !without_rowid && alias.is_none() && !definition.primary_key.is_empty();
    let mut indexes: Vec<DescribedIndex> = constraint_keys(&definition, primary_key_apart, &words)
        .into_iter()
        .enumerate()
        .map(|(number, key)| DescribedIndex {
            name: format!("{CONSTRAINT_INDEX_PREFIX}{shown_name}_{}", number + 1),
            sql: None,
            key,
        })
        .collect();
    for (at, index) in definition.indexes.iter().enumerate() {
        if index.name.starts_with(CONSTRAINT_INDEX_PREFIX) || !index.inverted.is_empty() {
            continue;
        }
        let Some(shown) = table.indexes.iter().find(|shown| shown.name == index.name) else {
            continue;
        };
        if let Some(sql) = kept_index_text(reader, table, shown)? {
            indexes.push(DescribedIndex {
                name: index.name.clone(),
                sql: Some(sql),
                key: DescribedKey::Index(at),
            });
        }
    }
    let autoincrement = alias.is_some() && words.iter().any(|word| word.upper == "AUTOINCREMENT");
    Ok(DescribedTable {
        name: shown_name,
        sql,
        definition,
        alias,
        without_rowid,
        autoincrement,
        indexes,
    })
}

/// What of the database `reader` sees an SQLite file holds: the tables of the default schema
/// with their indexes, the views and the triggers.
pub(crate) fn described_schema(
    reader: &dyn KeyValueRead,
    cache: &mut TableCache,
) -> SqlResult<DescribedSchema> {
    let mut described = DescribedSchema::default();
    for table in read_tables(reader)? {
        if table.schema != crate::schemas::DEFAULT_SCHEMA
            || crate::temporary::is_temporary_name(&table.name)
        {
            continue;
        }
        described
            .tables
            .push(describe_table(reader, cache, &table)?);
    }
    let mut other = |kind: &str, name: String, table: String, sql: String| {
        described.others.push(SchemaEntry {
            kind: kind.to_owned(),
            name,
            table,
            root_page: 0,
            sql: Some(sql),
        });
    };
    for view in listed_views(reader)? {
        if let Some(sql) = view.text {
            other("view", view.name.clone(), view.name, sql);
        }
    }
    for (name, sql) in crate::native_tables::every(reader)? {
        other("table", name.clone(), name, sql);
    }
    for listed in crate::triggers::every_trigger(reader)? {
        for trigger in &listed.triggers {
            let sql = if trigger.dialect == crate::Dialect::Sqlite {
                crate::sqlite_schema_text::stored_trigger_text(&trigger.text)
            } else {
                trigger.text.clone()
            };
            other("trigger", trigger.name.clone(), listed.table.clone(), sql);
        }
    }
    Ok(described)
}

/// What `sqlite_temp_schema` lists: the session's own tables, views and triggers.
pub(crate) fn described_temporary(
    reader: &dyn KeyValueRead,
    cache: &mut TableCache,
) -> SqlResult<DescribedSchema> {
    let mut described = DescribedSchema::default();
    for table in read_tables(reader)? {
        if crate::temporary::is_temporary_name(&table.name) {
            described
                .tables
                .push(describe_table(reader, cache, &table)?);
        }
    }
    let mut other = |kind: &str, name: String, table: String, sql: String| {
        described.others.push(SchemaEntry {
            kind: kind.to_owned(),
            name,
            table,
            root_page: 0,
            sql: Some(sql),
        });
    };
    for view in crate::views::every_view(reader)? {
        if crate::temporary::is_temporary_name(&view.name) {
            let name = crate::schemas::base_name(&view.name).to_owned();
            let sql = super::sqlite::view_text(&view);
            other("view", name.clone(), name, sql);
        }
    }
    for listed in crate::triggers::every_trigger(reader)? {
        if !crate::temporary::is_temporary_name(&listed.table) {
            continue;
        }
        let table = crate::schemas::base_name(&listed.table).to_owned();
        for trigger in &listed.triggers {
            let sql = crate::sqlite_schema_text::stored_trigger_text(&trigger.text);
            other("trigger", trigger.name.clone(), table.clone(), sql);
        }
    }
    Ok(described)
}

fn table_objects(
    reader: &dyn KeyValueRead,
    table: &DescribedTable,
    objects: &mut Vec<SqliteObject>,
) -> SqlResult<()> {
    let stored = crate::execute::every_row(reader, &table.definition)?;
    let mut rows = Vec::with_capacity(stored.len());
    let mut counted = 0i64;
    for (key, row) in stored {
        counted += 1;
        rows.push((table.rowid(&key, &row).unwrap_or(counted), row));
    }
    if table.without_rowid {
        objects.push(SqliteObject::WithoutRowidTable {
            name: table.name.clone(),
            sql: table.sql.clone(),
            rows: rows.iter().map(|(_, row)| table.record(row)).collect(),
            primary_key: (0..table.definition.primary_key.len()).collect(),
            orders: table.orders(&DescribedKey::PrimaryKey),
        });
    } else {
        objects.push(SqliteObject::Table {
            name: table.name.clone(),
            sql: table.sql.clone(),
            rows: rows
                .iter()
                .map(|(rowid, row)| SqliteRow {
                    rowid: *rowid,
                    values: table.record(row),
                })
                .collect(),
        });
    }
    for index in &table.indexes {
        let mut entries = Vec::with_capacity(rows.len());
        for (rowid, row) in &rows {
            entries.extend(table.entry(reader, &index.key, row, *rowid)?);
        }
        objects.push(SqliteObject::Index {
            name: index.name.clone(),
            table: table.name.clone(),
            sql: index.sql.clone(),
            entries,
            orders: table.orders(&index.key),
        });
    }
    Ok(())
}

fn sqlite_objects(
    reader: &dyn KeyValueRead,
    cache: &mut TableCache,
) -> SqlResult<Vec<SqliteObject>> {
    let described = described_schema(reader, cache)?;
    let mut objects = Vec::new();
    for table in &described.tables {
        table_objects(reader, table, &mut objects)?;
    }
    if described.tables.iter().any(|table| table.autoincrement) {
        objects.push(SqliteObject::Table {
            name: SEQUENCE_TABLE.to_owned(),
            sql: SEQUENCE_TABLE_SQL.to_owned(),
            rows: sequence_rows(reader, &described.tables)?,
        });
    }
    objects.extend(described.others.into_iter().map(|entry| {
        let sql = entry.sql.unwrap_or_default();
        if entry.kind == "view" {
            SqliteObject::View {
                name: entry.name,
                sql,
            }
        } else {
            SqliteObject::Trigger {
                name: entry.name,
                table: entry.table,
                sql,
            }
        }
    }));
    Ok(objects)
}

/// The table SQLite keeps the largest rowid of each `AUTOINCREMENT` table in.
pub(crate) const SEQUENCE_TABLE: &str = "sqlite_sequence";
pub(crate) const SEQUENCE_TABLE_SQL: &str = "CREATE TABLE sqlite_sequence(name,seq)";

/// The rows of `sqlite_sequence`: each `AUTOINCREMENT` table that has had rows, with the
/// largest rowid it ever gave.
pub(crate) fn sequence_rows(
    reader: &dyn KeyValueRead,
    tables: &[DescribedTable],
) -> SqlResult<Vec<SqliteRow>> {
    let mut rows = Vec::new();
    for table in tables.iter().filter(|table| table.autoincrement) {
        let Some(largest) = crate::sqlite_values::largest_rowid(reader, &table.definition)? else {
            continue;
        };
        rows.push(SqliteRow {
            rowid: rows.len() as i64 + 1,
            values: vec![
                SqliteValue::Text(table.name.clone()),
                SqliteValue::Integer(largest),
            ],
        });
    }
    Ok(rows)
}

impl Session<'_> {
    fn sqlite_bytes(&mut self, position: usize) -> SqlResult<Vec<u8>> {
        let (objects, header) = self.read(|reader, cache| {
            Ok((
                sqlite_objects(reader, cache)?,
                crate::sqlite_values::header_values(reader)?,
            ))
        })?;
        let shape = eggdb_sqlite_format::FileShape {
            user_version: header.user_version,
            application_id: header.application_id,
            ..eggdb_sqlite_format::FileShape::default()
        };
        eggdb_sqlite_format::write_database_as(&objects, shape).map_err(|error| {
            SqlError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, error.to_string()).at(position)
        })
    }

    /// The database's tables, indexes, views and triggers as the bytes of a whole SQLite
    /// file, as `VACUUM INTO` writes them (D631, D1309).
    ///
    /// # Errors
    /// A transaction block is open, or the database holds what an SQLite file cannot (as for
    /// `VACUUM INTO`).
    pub fn sqlite_file_bytes(&mut self) -> SqlResult<Vec<u8>> {
        if self.in_block() {
            return Err(SqlError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "cannot write an SQLite file from within a transaction",
            ));
        }
        self.sqlite_bytes(0)
    }

    pub(super) fn vacuum_into(&mut self, vacuum: &VacuumInto) -> SqlResult<QueryResult> {
        let position = vacuum.position;
        if self.in_block() {
            return Err(SqlError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "cannot VACUUM from within a transaction",
            )
            .at(position));
        }
        let Some(files) = self.new_file_writer else {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "VACUUM INTO writes a file, which only an embedded database does; a server writes no files for its clients",
            )
            .at(position));
        };
        let bytes = self.sqlite_bytes(position)?;
        files
            .write_new_file(&vacuum.path, &bytes)
            .map_err(|message| SqlError::new(SqlState::IO_ERROR, message).at(position))?;
        Ok(QueryResult::command("VACUUM"))
    }
}

#[cfg(test)]
#[path = "sqlite_copy_tests.rs"]
mod tests;
