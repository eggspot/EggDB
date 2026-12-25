//! The virtual tables of an SQLite file. SQLite keeps what such a table holds in ordinary
//! tables beside it (its shadow tables), which EggDB reads the rows from.

use crate::encoding::TableDefinition;
use crate::error::SqlResult;
use crate::execute::{StoredRows, TableCache};
use crate::lexer::{Token, TokenKind, tokenize_in};
use crate::session::DescribedTable;
use crate::sqlite_files::{ChangedEntries, sqlite_file_error};
use crate::store::{KeyValueStore, KeyValueWrite};
use crate::types::Value;
use crate::{Dialect, Session};
use eggdb_sqlite_format::{SchemaEntry, SqliteDatabase, SqliteValue};

/// A module of SQLite's whose tables EggDB has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Module {
    /// Full-text search, versions 3 and 4.
    Fts4,
    /// Full-text search, version 5.
    Fts5,
    /// R*Tree and Geopoly.
    RTree,
}

const SHADOWS: [(Module, &[&str]); 3] = [
    (
        Module::Fts4,
        &["content", "segments", "segdir", "docsize", "stat"],
    ),
    (
        Module::Fts5,
        &["data", "idx", "content", "docsize", "config"],
    ),
    (Module::RTree, &["node", "parent", "rowid"]),
];

fn word_of<'t>(token: &'t Token<'_>) -> Option<&'t str> {
    match &token.kind {
        TokenKind::Word(word) => Some(word.as_ref()),
        TokenKind::QuotedIdentifier(name) => Some(name.as_str()),
        TokenKind::String(text) => Some(text.as_ref()),
        _ => None,
    }
}

fn module_named(sql: &str) -> Option<Module> {
    let tokens = tokenize_in(sql, Dialect::Sqlite).ok()?;
    let is = |at: usize, word: &str| {
        tokens
            .get(at)
            .and_then(word_of)
            .is_some_and(|found| found.eq_ignore_ascii_case(word))
    };
    if !is(0, "create") || !is(1, "virtual") {
        return None;
    }
    let using = (0..tokens.len()).find(|at| is(*at, "using"))?;
    let name = tokens
        .get(using + 1)
        .and_then(word_of)?
        .to_ascii_lowercase();
    match name.as_str() {
        "fts3" | "fts4" => Some(Module::Fts4),
        "fts5" => Some(Module::Fts5),
        "rtree" | "rtree_i32" | "geopoly" => Some(Module::RTree),
        _ => None,
    }
}

/// Whether a table's text is a `CREATE VIRTUAL TABLE`.
pub(crate) fn is_virtual(sql: &str) -> bool {
    module_named(sql).is_some()
}

/// The module of a virtual table in a file's schema.
pub(crate) fn module_of(entry: &SchemaEntry) -> Option<Module> {
    if entry.kind != "table" || entry.root_page != 0 {
        return None;
    }
    entry.sql.as_deref().and_then(module_named)
}

/// Whether `name` is one of the tables SQLite keeps the content of the virtual table `owner` in.
pub(crate) fn is_shadow(module: Module, owner: &str, name: &str) -> bool {
    let (name, owner) = (name.to_ascii_lowercase(), owner.to_ascii_lowercase());
    let Some(suffix) = name
        .strip_prefix(&owner)
        .and_then(|rest| rest.strip_prefix('_'))
    else {
        return false;
    };
    SHADOWS
        .iter()
        .any(|(known, suffixes)| *known == module && suffixes.contains(&suffix))
}

/// The value of an option such as `content='notes'` of a `CREATE VIRTUAL TABLE`.
pub(crate) fn option_of(sql: &str, option: &str) -> Option<String> {
    let tokens = tokenize_in(sql, Dialect::Sqlite).ok()?;
    tokens.windows(3).find_map(|window| {
        let named = word_of(&window[0]).is_some_and(|word| word.eq_ignore_ascii_case(option));
        let assigned = matches!(&window[1].kind, TokenKind::Operator(symbol) if *symbol == "=");
        let value = match &window[2].kind {
            TokenKind::Integer(digits) => Some(digits.to_string()),
            _ => word_of(&window[2]).map(str::to_owned),
        };
        value.filter(|_| named && assigned)
    })
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn copy_content<S: KeyValueStore>(
    store: &S,
    table: &TableDefinition,
    name: &str,
    content: &str,
    rowid: &str,
) -> SqlResult<()> {
    let columns: Vec<String> = table
        .columns
        .iter()
        .map(|column| quoted(&column.name))
        .collect();
    let columns = columns.join(", ");
    let statement = format!(
        "INSERT INTO {}(rowid, {columns}) SELECT {}, {columns} FROM {}",
        quoted(name),
        quoted(rowid),
        quoted(content)
    );
    Session::with_dialect(store, Dialect::Sqlite).execute(&statement, &mut |_| {})
}

/// Reads the rows of the virtual table `entry` names, which was created in `store` already,
/// from its shadow tables, or from the table its `content` option names.
pub(crate) fn read_table<S: KeyValueStore>(
    store: &S,
    file: &mut SqliteDatabase,
    entry: &SchemaEntry,
    schema: &[SchemaEntry],
    warnings: &mut Vec<String>,
) -> SqlResult<()> {
    let name = entry.name.to_lowercase();
    let sql = entry.sql.as_deref().unwrap_or_default();
    let Some(module) = module_named(sql) else {
        return Ok(());
    };
    let mut writer = store.begin_write()?;
    let mut cache = TableCache::default();
    let Some(table) = cache.table(&writer, &name)? else {
        return writer.rollback();
    };
    if module == Module::RTree {
        return writer.rollback();
    }
    if let Some(content) = option_of(sql, "content") {
        writer.rollback()?;
        if content.is_empty() {
            warnings.push(format!(
                "{name} keeps an index without its text, which cannot be read back"
            ));
            return Ok(());
        }
        let rowid = option_of(sql, "content_rowid").unwrap_or_else(|| "rowid".to_owned());
        return copy_content(store, &table, &name, &content.to_lowercase(), &rowid);
    }
    let shadow = format!("{name}_content");
    let Some(root) = schema
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&shadow))
        .map(|entry| entry.root_page)
    else {
        return writer.rollback();
    };
    let mut stored = StoredRows::new(&table);
    for found in file.tree_rows(root).map_err(sqlite_file_error)? {
        let mut row: Vec<Value> = found
            .values
            .into_iter()
            .skip(1)
            .take(table.columns.len())
            .map(|value| match value {
                SqliteValue::Null => Value::Null,
                SqliteValue::Integer(number) => Value::Text(number.to_string()),
                SqliteValue::Real(number) => {
                    crate::sqlite_functions::real_text(number).map_or(Value::Null, Value::Text)
                }
                SqliteValue::Text(text) => Value::Text(text),
                SqliteValue::Blob(bytes) => {
                    Value::Text(String::from_utf8_lossy(&bytes).into_owned())
                }
            })
            .collect();
        row.resize(table.columns.len(), Value::Null);
        stored.set_next_row_id(found.rowid);
        stored.insert(&mut writer, &mut row)?;
    }
    writer.commit()
}

/// Writes what a transaction changed in virtual tables into their shadow tables.
pub(crate) fn write_tables(
    changed: &ChangedEntries,
    tables: &[DescribedTable],
    file: &mut SqliteDatabase,
) -> SqlResult<()> {
    for table in tables {
        if !is_virtual(&table.sql) {
            continue;
        }
        let touched = changed
            .keys()
            .any(|key| crate::capture_history::row_table(key) == Some(table.definition.id));
        let is_new = !file
            .schema_rows()
            .map_err(sqlite_file_error)?
            .iter()
            .any(|(_, entry)| {
                entry.kind == "table" && entry.name.eq_ignore_ascii_case(&table.name)
            });
        if touched || is_new {
            let what = format!("changes to the virtual table {}", table.name);
            return Err(crate::sqlite_values::not_in_a_file(&what));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_virtual_table_names_its_module_its_shadow_tables_and_its_options() {
        let sql = "CREATE VIRTUAL TABLE \"Notes\" USING fts5(title, body, content='docs', content_rowid=id)";
        assert_eq!(module_named(sql), Some(Module::Fts5));
        assert!(is_shadow(Module::Fts5, "Notes", "notes_data"));
        assert!(!is_shadow(Module::Fts5, "Notes", "notes_segdir"));
        assert!(!is_shadow(Module::Fts5, "Notes", "notes"));
        assert_eq!(option_of(sql, "content"), Some("docs".to_owned()));
        assert_eq!(option_of(sql, "content_rowid"), Some("id".to_owned()));
        assert_eq!(option_of(sql, "tokenize"), None);
        assert!(!is_virtual("CREATE TABLE virtual (using TEXT)"));
    }
}
