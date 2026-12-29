//! SQLite's own virtual tables: full-text search (`fts5`, `fts4`, `fts3` and the vocabulary
//! tables), `rtree`, `rtree_i32` and `geopoly`. Each keeps what it holds in ordinary tables
//! beside it (its shadow tables), in the formats SQLite's documentation gives, so a table made
//! by either program works in the other.

mod fts4;
mod fts4_index;
mod fts5;
mod fts5_index;
mod fts_search;
mod geopoly;
mod pages;
mod rtree;
mod tokenizers;
mod vocabulary;

pub(crate) use fts_search::{MATCH_FUNCTION, function, is_function};
pub(crate) use pages::{CsvModule, PageModule, PageTable, forget as forget_pages};
pub(crate) use tokenizers::TokenizerTable;

use crate::Dialect;
use crate::ast::Statement;
use crate::encoding::{TableDefinition, decode_row, encode_row, prefix_end, rows_prefix};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{TableCache, row_key};
use crate::native_tables::{
    NativeChange, NativeColumn, NativeConflict, NativeConstraint, NativeModule, NativeRowSink,
    NativeTable, module_and_arguments, text_of,
};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::sync::Arc;

const MODULES: [&str; 9] = [
    "fts3",
    "fts4",
    "fts4aux",
    "fts5",
    "fts5vocab",
    "geopoly",
    "rtree",
    "rtree_i32",
    "fts3aux",
];

/// The functions on polygons and tree nodes: each name in SQL, the engine's own, and how many
/// arguments it takes, none listed for any number.
const FUNCTION_NAMES: [(&str, &str, &[usize]); 13] = [
    ("geopoly_area", "sqlite_geopoly_area", &[1]),
    ("geopoly_bbox", "sqlite_geopoly_bbox", &[1]),
    ("geopoly_blob", "sqlite_geopoly_blob", &[1]),
    ("geopoly_ccw", "sqlite_geopoly_ccw", &[1]),
    (
        "geopoly_contains_point",
        "sqlite_geopoly_contains_point",
        &[3],
    ),
    ("geopoly_json", "sqlite_geopoly_json", &[1]),
    ("geopoly_overlap", "sqlite_geopoly_overlap", &[2]),
    ("geopoly_regular", "sqlite_geopoly_regular", &[4]),
    ("geopoly_svg", "sqlite_geopoly_svg", &[]),
    ("geopoly_within", "sqlite_geopoly_within", &[2]),
    ("geopoly_xform", "sqlite_geopoly_xform", &[7]),
    ("rtreedepth", "sqlite_rtreedepth", &[1]),
    ("rtreenode", "sqlite_rtreenode", &[2]),
];

/// The engine's name of a function on polygons or tree nodes, with its argument counts.
pub(crate) fn named(name: &str) -> Option<(&'static str, &'static [usize])> {
    FUNCTION_NAMES
        .iter()
        .find(|(public, _, _)| *public == name)
        .map(|(_, internal, counts)| (*internal, *counts))
}

/// Every such function's name with its argument counts.
pub(crate) fn listed_functions() -> impl Iterator<Item = (&'static str, &'static [usize])> {
    FUNCTION_NAMES
        .iter()
        .map(|(name, _, counts)| (*name, *counts))
}

/// Calls the function the engine names `name`, when it is one of these.
pub(crate) fn call(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let (public, _, _) = FUNCTION_NAMES
        .iter()
        .find(|(_, internal, _)| *internal == name)?;
    Some(if public.starts_with("geopoly_") {
        geopoly::function(public, values)
    } else {
        rtree::function(public, values)
    })
}

/// The functions that a table's index narrows its rows for: the first argument is its shape.
pub(crate) const NARROWING_FUNCTIONS: [&str; 2] =
    ["sqlite_geopoly_overlap", "sqlite_geopoly_within"];

/// A virtual table whose content lies in shadow tables.
pub(crate) trait StoredTable: Send + Sync {
    /// Its columns.
    fn columns(&self) -> Vec<NativeColumn>;

    /// The shadow tables: each name's end after `table_`, and its `CREATE TABLE`.
    fn shadows(&self) -> Vec<(&'static str, String)>;

    /// Fills the shadow tables of a new table.
    fn created(&self, _: &mut dyn KeyValueWrite) -> SqlResult<()> {
        Ok(())
    }

    /// Sends the rows that `constraints` leave to `sink`.
    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()>;

    /// Makes the changes of one statement; answers how many rows it changed and the last rowid
    /// it gave.
    fn change(
        &self,
        writer: &mut dyn KeyValueWrite,
        changes: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)>;
}

/// The error SQLite answers for shadow tables that hold what they should not.
pub(crate) fn malformed() -> SqlError {
    SqlError::new(SqlState::DATA_CORRUPTED, "database disk image is malformed").with_sqlite_code(11)
}

pub(crate) fn wrong(message: impl Into<String>) -> SqlError {
    crate::native_tables::failed(message.into())
}

/// The table `name` with these arguments, when `module` is one of SQLite's own.
fn table_of(
    module: &str,
    name: &str,
    arguments: &[String],
) -> SqlResult<Option<Arc<dyn StoredTable>>> {
    Ok(Some(match module {
        "fts5" => Arc::new(fts5::Fts5Table::new(name, arguments)?),
        "fts3" | "fts4" => Arc::new(fts4::Fts4Table::new(name, arguments, module == "fts4")?),
        "fts5vocab" => Arc::new(vocabulary::Fts5Vocabulary::new(arguments)?),
        "fts4aux" | "fts3aux" => Arc::new(vocabulary::Fts4Terms::new(arguments)?),
        "rtree" | "rtree_i32" => Arc::new(rtree::RTreeTable::new(
            name,
            arguments,
            module == "rtree_i32",
        )?),
        "geopoly" => Arc::new(geopoly::PolygonTable::new(name, arguments)?),
        _ => return Ok(None),
    }))
}

/// Whether `module` keeps its tables' content in shadow tables: one of SQLite's own that the
/// program did not replace.
pub(crate) fn is_stored(module: &str) -> bool {
    MODULES.contains(&module) && !crate::native_functions::replaces_module(module)
}

/// The stored virtual table `name`, when the database has one.
pub(crate) fn opened(
    reader: &dyn KeyValueRead,
    name: &str,
) -> SqlResult<Option<Arc<dyn StoredTable>>> {
    let Some(text) = text_of(reader, name)? else {
        return Ok(None);
    };
    let Some((module, arguments)) = module_and_arguments(&text) else {
        return Ok(None);
    };
    if !is_stored(&module) {
        return Ok(None);
    }
    table_of(&module, name, &arguments)
}

/// The module `name` as the engine's list of modules has it.
pub(crate) fn module(name: &str) -> Option<Arc<dyn NativeModule>> {
    MODULES
        .iter()
        .find(|known| **known == name)
        .map(|known| Arc::new(StoredModule(known)) as Arc<dyn NativeModule>)
}

struct StoredModule(&'static str);

struct ColumnsOnly(Arc<dyn StoredTable>);

impl NativeModule for StoredModule {
    fn open(
        &self,
        name: &str,
        arguments: &[String],
        _: bool,
    ) -> Result<Arc<dyn NativeTable>, String> {
        match table_of(self.0, name, arguments) {
            Ok(Some(table)) => Ok(Arc::new(ColumnsOnly(table))),
            Ok(None) => Err(format!("no such module: {}", self.0)),
            Err(error) => Err(error.message().to_owned()),
        }
    }
}

impl NativeTable for ColumnsOnly {
    fn columns(&self) -> Vec<NativeColumn> {
        self.0.columns()
    }

    fn rows(&self, _: &[NativeConstraint], _: &mut NativeRowSink<'_>) -> Result<(), String> {
        Err("the table can only be read in the FROM of a statement".to_owned())
    }
}

/// The `CREATE TABLE` statement of a shadow table, read.
pub(crate) fn shadow_statement(sql: &str) -> SqlResult<crate::ast::CreateTable> {
    let tokens = crate::lexer::tokenize_in(sql, Dialect::Sqlite)?;
    let statement = crate::parser::Parser::new(sql, &tokens)
        .in_dialect(Dialect::Sqlite)
        .reserved_names_allowed()
        .statement()?;
    match statement {
        Statement::CreateTable(create) => Ok(create),
        _ => Err(malformed()),
    }
}

/// A shadow table, read and written by its key.
pub(crate) struct Shadow {
    definition: Arc<TableDefinition>,
}

impl Shadow {
    pub(crate) fn find(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<Self>> {
        Ok(TableCache::default()
            .table(reader, name)?
            .map(|definition| Self { definition }))
    }

    pub(crate) fn open(reader: &dyn KeyValueRead, table: &str, end: &str) -> SqlResult<Self> {
        Self::find(reader, &format!("{table}_{end}"))?.ok_or_else(malformed)
    }

    pub(crate) fn definition(&self) -> &TableDefinition {
        &self.definition
    }

    fn key(&self, key: &[Value]) -> Vec<u8> {
        let mut encoded = rows_prefix(self.definition.id);
        if self.definition.primary_key.is_empty() {
            if let Some(rowid) = key.first().and_then(Value::as_integer) {
                encoded.extend_from_slice(&(rowid as u64).to_be_bytes());
            }
            return encoded;
        }
        for (value, column) in key.iter().zip(&self.definition.primary_key) {
            crate::encoding::encode_column_key(
                &mut encoded,
                value,
                self.definition.columns[*column].sql_type,
            );
        }
        encoded
    }

    pub(crate) fn get(
        &self,
        reader: &dyn KeyValueRead,
        key: &[Value],
    ) -> SqlResult<Option<Vec<Value>>> {
        reader
            .get(&self.key(key))?
            .map(|bytes| decode_row(&bytes, &self.definition.columns))
            .transpose()
    }

    pub(crate) fn put(&self, writer: &mut dyn KeyValueWrite, row: &[Value]) -> SqlResult<()> {
        let key = if self.definition.primary_key.is_empty() {
            return Err(malformed());
        } else {
            row_key(&self.definition, row)
        };
        writer.put(&key, &encode_row(row))
    }

    pub(crate) fn remove(&self, writer: &mut dyn KeyValueWrite, key: &[Value]) -> SqlResult<()> {
        writer.delete(&self.key(key)).map(drop)
    }

    /// Sends the rows whose key is `from` or later and starts before the end of `to` to `sink`
    /// until it answers `false`.
    pub(crate) fn scan(
        &self,
        reader: &dyn KeyValueRead,
        from: &[Value],
        to: &[Value],
        direction: ScanDirection,
        sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        reader.scan(
            &self.key(from),
            &prefix_end(&self.key(to)),
            direction,
            &mut |_, bytes| sink(decode_row(bytes, &self.definition.columns)?),
        )
    }

    pub(crate) fn every(
        &self,
        reader: &dyn KeyValueRead,
        sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        self.scan(reader, &[], &[], ScanDirection::Forward, sink)
    }

    /// Removes the rows whose key starts within `from` to `to`.
    pub(crate) fn clear(
        &self,
        writer: &mut dyn KeyValueWrite,
        from: &[Value],
        to: &[Value],
    ) -> SqlResult<()> {
        let mut keys = Vec::new();
        writer.scan(
            &self.key(from),
            &prefix_end(&self.key(to)),
            ScanDirection::Forward,
            &mut |key, _| {
                keys.push(key.to_vec());
                Ok(true)
            },
        )?;
        for key in keys {
            writer.delete(&key)?;
        }
        Ok(())
    }

    /// The largest key of a table whose key is one integer; 0 without a row.
    pub(crate) fn last_key(&self, reader: &dyn KeyValueRead) -> SqlResult<i64> {
        let mut last = 0;
        let place = self.definition.primary_key.first().copied().unwrap_or(0);
        self.scan(reader, &[], &[], ScanDirection::Backward, &mut |row| {
            last = row.get(place).and_then(Value::as_integer).unwrap_or(0);
            Ok(false)
        })?;
        Ok(last)
    }

    pub(crate) fn blob(
        &self,
        reader: &dyn KeyValueRead,
        key: &[Value],
        column: usize,
    ) -> SqlResult<Option<Vec<u8>>> {
        Ok(self
            .get(reader, key)?
            .and_then(|mut row| (column < row.len()).then(|| bytes_of(row.swap_remove(column)))))
    }
}

fn is_rowid_name(name: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
}

/// The table another full-text table's `content=` names, when `key` is its rowid, with the
/// places of `columns` in its rows.
fn direct_content(
    reader: &dyn KeyValueRead,
    table: &str,
    key: &str,
    columns: &[String],
) -> SqlResult<Option<(Shadow, Vec<usize>)>> {
    let Some(content) = Shadow::find(reader, table)? else {
        return Ok(None);
    };
    let definition = content.definition();
    let alias = definition
        .auto_increment_column()
        .filter(|column| definition.primary_key == [*column]);
    let is_key = match alias {
        Some(alias) => {
            is_rowid_name(key) || definition.columns[alias].name.eq_ignore_ascii_case(key)
        }
        None => definition.primary_key.is_empty() && is_rowid_name(key),
    };
    let places: Option<Vec<usize>> = columns
        .iter()
        .map(|name| {
            definition
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
        })
        .collect();
    Ok(places.filter(|_| is_key).map(|places| (content, places)))
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The columns of the row `rowid` of the table or view a full-text table indexes.
pub(crate) fn content_row(
    reader: &dyn KeyValueRead,
    table: &str,
    key: &str,
    columns: &[String],
    rowid: i64,
) -> SqlResult<Option<Vec<Value>>> {
    if let Some((content, places)) = direct_content(reader, table, key, columns)? {
        return Ok(content
            .get(reader, &[Value::BigInt(rowid)])?
            .map(|row| places.iter().map(|at| row[*at].clone()).collect()));
    }
    let names: Vec<String> = columns.iter().map(|name| quoted(name)).collect();
    let sql = format!(
        "SELECT {} FROM {} WHERE {} = {rowid}",
        names.join(", "),
        quoted(table),
        quoted(key)
    );
    Ok(crate::plpgsql::read_query(reader, &sql)?
        .rows
        .into_iter()
        .next())
}

/// The rowids of the table or view a full-text table indexes, in order.
pub(crate) fn content_rowids(
    reader: &dyn KeyValueRead,
    table: &str,
    key: &str,
) -> SqlResult<Vec<i64>> {
    let sql = format!(
        "SELECT {0} FROM {1} ORDER BY {0}",
        quoted(key),
        quoted(table)
    );
    Ok(crate::plpgsql::read_query(reader, &sql)?
        .rows
        .iter()
        .filter_map(|row| row.first()?.as_integer())
        .collect())
}

/// A value's bytes, a text's as they are written.
pub(crate) fn bytes_of(value: Value) -> Vec<u8> {
    match value {
        Value::Bytea(bytes) => bytes,
        Value::Null => Vec::new(),
        other => Dialect::Sqlite
            .value_text(&other)
            .unwrap_or_default()
            .into_bytes(),
    }
}

/// A value's text as a full-text table reads it: a blob's bytes as text, NULL as nothing.
pub(crate) fn text_in(value: &Value) -> String {
    match value {
        Value::Bytea(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        other => Dialect::Sqlite.value_text(other).unwrap_or_default(),
    }
}

/// `text` without the quotes around it, their doubled ones single again.
pub(crate) fn dequoted(text: &str) -> String {
    let text = text.trim();
    let mut characters = text.chars();
    let close = match characters.next() {
        Some(quote @ ('\'' | '"' | '`')) => quote,
        Some('[') => ']',
        _ => return text.to_owned(),
    };
    let mut out = String::new();
    let mut rest = characters.peekable();
    while let Some(character) = rest.next() {
        if character != close {
            out.push(character);
        } else if close != ']' && rest.peek() == Some(&close) {
            out.push(close);
            rest.next();
        } else {
            break;
        }
    }
    out
}

/// An argument `name = value` in two, the value without its quotes.
pub(crate) fn option_in(argument: &str) -> Option<(String, String)> {
    let (name, value) = argument.split_once('=')?;
    let name = name.trim();
    name.chars()
        .all(|character| character == '_' || character.is_ascii_alphanumeric())
        .then(|| (name.to_ascii_lowercase(), dequoted(value)))
}

pub(crate) fn hidden_column(name: &str) -> NativeColumn {
    NativeColumn {
        name: name.to_owned(),
        declared_type: String::new(),
        hidden: true,
    }
}

pub(crate) fn shown_column(name: &str, declared_type: &str) -> NativeColumn {
    NativeColumn {
        name: name.to_owned(),
        declared_type: declared_type.to_owned(),
        hidden: false,
    }
}

/// What to do with a row whose rowid is taken: `true` to replace the old one, `false` to leave
/// the new one out.
pub(crate) fn settle_conflict(
    table: &str,
    column: &str,
    on_conflict: NativeConflict,
) -> SqlResult<bool> {
    match on_conflict {
        NativeConflict::Replace => Ok(true),
        NativeConflict::Ignore => Ok(false),
        _ => Err(SqlError::new(
            SqlState::UNIQUE_VIOLATION,
            format!("UNIQUE constraint failed: {table}.{column}"),
        )
        .with_sqlite_code(19)),
    }
}

/// Reads a big-endian varint of SQLite's at `at`.
pub(crate) fn varint(bytes: &[u8], at: &mut usize) -> SqlResult<u64> {
    let mut value = 0u64;
    for place in 0..9 {
        let byte = *bytes.get(*at).ok_or_else(malformed)?;
        *at += 1;
        if place == 8 {
            return Ok(value << 8 | u64::from(byte));
        }
        value = value << 7 | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            break;
        }
    }
    Ok(value)
}

pub(crate) fn put_varint(out: &mut Vec<u8>, value: u64) {
    if value >> 56 != 0 {
        let mut rest = value >> 8;
        let mut bytes = [0u8; 9];
        bytes[8] = value as u8;
        for byte in bytes[..8].iter_mut().rev() {
            *byte = (rest & 0x7f) as u8 | 0x80;
            rest >>= 7;
        }
        out.extend_from_slice(&bytes);
        return;
    }
    let groups = (64 - value.leading_zeros()).div_ceil(7).max(1);
    for group in (0..groups).rev() {
        let more = if group > 0 { 0x80 } else { 0 };
        out.push((value >> (7 * group) & 0x7f) as u8 | more);
    }
}

pub(crate) fn count_of(bytes: &[u8], at: &mut usize) -> SqlResult<usize> {
    usize::try_from(varint(bytes, at)?).map_err(|_| malformed())
}

pub(crate) fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

#[cfg(test)]
mod tests;
