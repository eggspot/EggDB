use super::{OutputColumn, QueryResult, Session};
use crate::ast::{
    Expr, ExprKind, Insert, InsertSource, InsertValue, Literal, Name, OnDuplicate, Statement,
    TableReference,
};
use crate::encoding::{TableDefinition, ViewDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, TableCache};
use crate::schema::{ColumnSchema, IndexSchema, TableSchema};
use crate::store::{EntryVisitor, KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

/// The columns a table was written with, and the definition they were read for.
pub(super) type KnownNames = (Weak<TableDefinition>, Arc<Vec<String>>);

#[derive(Default)]
pub(super) struct Scratch(BTreeMap<Vec<u8>, Vec<u8>>);

impl KeyValueRead for Scratch {
    fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        Ok(self.0.get(key).cloned())
    }

    fn scan(
        &self,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        if start >= end {
            return Ok(());
        }
        let range = self.0.range(start.to_vec()..end.to_vec());
        let entries: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match direction {
            ScanDirection::Forward => Box::new(range),
            ScanDirection::Backward => Box::new(range.rev()),
        };
        for (key, value) in entries {
            if !visit(key, value)? {
                break;
            }
        }
        Ok(())
    }
}

impl KeyValueWrite for Scratch {
    fn put(&mut self, key: &[u8], value: &[u8]) -> SqlResult<()> {
        self.0.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> SqlResult<bool> {
        Ok(self.0.remove(key).is_some())
    }

    fn commit(self) -> SqlResult<()> {
        Ok(())
    }

    fn rollback(self) -> SqlResult<()> {
        Ok(())
    }
}

pub(crate) fn sqlite_type_name(sql_type: SqlType) -> &'static str {
    match sql_type {
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => "INTEGER",
        SqlType::Real | SqlType::Double => "REAL",
        SqlType::Boolean => "BOOLEAN",
        SqlType::Text | SqlType::Varchar(_) => "TEXT",
        SqlType::Numeric(_) => "NUMERIC",
        SqlType::Date => "DATE",
        SqlType::Timestamp(_) => "DATETIME",
        SqlType::TimestampTz(_) => "TIMESTAMP",
        SqlType::Json | SqlType::Jsonb => "JSON",
        SqlType::Bpchar(_) => "CHARACTER",
        SqlType::Bytea => "BLOB",
        SqlType::Time(_) | SqlType::TimeTz(_) => "TIME",
        SqlType::Interval { .. } => "INTERVAL",
        SqlType::Uuid => "UUID",
        SqlType::Dynamic(affinity) => affinity.sqlite_name(),
        SqlType::Array(_) | SqlType::Catalog(_) | SqlType::Defined(_) => "TEXT",
    }
}

fn identifier(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn column_text(table: &TableSchema, column: &ColumnSchema) -> String {
    let mut text = format!(
        "{} {}",
        identifier(&column.name),
        sqlite_type_name(column.sql_type)
    );
    let single_key = table.primary_key.len() == 1 && table.primary_key[0] == column.name;
    if single_key {
        text.push_str(" PRIMARY KEY");
    } else if column.not_null {
        text.push_str(" NOT NULL");
    }
    if let Some(default) = &column.default {
        text.push_str(&format!(" DEFAULT {default}"));
    }
    text
}

pub(crate) fn create_text(table: &TableSchema) -> String {
    let mut parts: Vec<String> = table
        .columns
        .iter()
        .map(|column| column_text(table, column))
        .collect();
    if table.primary_key.len() > 1 {
        let key: Vec<String> = table
            .primary_key
            .iter()
            .map(|name| identifier(name))
            .collect();
        parts.push(format!("PRIMARY KEY ({})", key.join(", ")));
    }
    format!(
        "CREATE TABLE {} ({})",
        identifier(&table.name),
        parts.join(", ")
    )
}

pub(crate) fn index_text(table: &TableSchema, index: &IndexSchema) -> String {
    index
        .create_statement_in(&table.name, crate::Dialect::Sqlite)
        .trim_end_matches(';')
        .to_owned()
}

pub(crate) fn view_text(view: &ViewDefinition) -> String {
    format!(
        "CREATE VIEW {} AS {}",
        identifier(crate::schemas::base_name(&view.name)),
        view.query
    )
}

pub(super) fn kept_index_text(
    reader: &dyn KeyValueRead,
    table: &TableSchema,
    index: &IndexSchema,
) -> SqlResult<Option<String>> {
    if index.name.starts_with("sqlite_autoindex_") {
        return Ok(None);
    }
    let generated = index_text(table, index);
    if table.schema != crate::schemas::DEFAULT_SCHEMA {
        return Ok(Some(generated));
    }
    Ok(Some(
        crate::sqlite_schema_text::original_index_text(
            reader,
            &table.name,
            &index.name,
            &generated,
        )?
        .unwrap_or(generated),
    ))
}

pub(super) struct ListedView {
    pub(super) name: String,
    pub(super) text: Option<String>,
}

pub(super) fn listed_views(reader: &dyn KeyValueRead) -> SqlResult<Vec<ListedView>> {
    let mut listed = Vec::new();
    for view in crate::views::every_view(reader)? {
        if crate::temporary::is_temporary_name(&view.name) {
            continue;
        }
        let text = if view.shown_query().is_none() {
            None
        } else if crate::schemas::schema_of(&view.name) == crate::schemas::DEFAULT_SCHEMA {
            let generated = view_text(&view);
            Some(
                crate::sqlite_schema_text::original_text(reader, &view.name, &generated)?
                    .unwrap_or(generated),
            )
        } else {
            Some(view_text(&view))
        };
        listed.push(ListedView {
            name: crate::schemas::base_name(&view.name).to_owned(),
            text,
        });
    }
    Ok(listed)
}

pub(crate) fn kept_create_text(
    reader: &dyn KeyValueRead,
    table: &TableSchema,
) -> SqlResult<String> {
    let generated = create_text(table);
    if table.schema != crate::schemas::DEFAULT_SCHEMA {
        return Ok(generated);
    }
    Ok(
        crate::sqlite_schema_text::original_text(reader, &table.name, &generated)?
            .unwrap_or(generated),
    )
}

fn text_literal(text: String) -> InsertValue {
    InsertValue::Expr(Expr {
        kind: ExprKind::Literal(Literal::String(text)),
        position: 0,
    })
}

fn integer_literal(number: i64) -> InsertValue {
    InsertValue::Expr(Expr {
        kind: ExprKind::Literal(Literal::Integer(number)),
        position: 0,
    })
}

fn sequence_name() -> Name {
    Name {
        text: super::SEQUENCE_TABLE.to_owned(),
        position: 0,
    }
}

/// Runs a change of `sqlite_sequence` on a table in memory that holds `rows`.
fn on_scratch_sequences(
    scratch: &mut Scratch,
    cache: &mut TableCache,
    rows: Vec<Vec<InsertValue>>,
    statement: &mut Statement,
) -> SqlResult<QueryResult> {
    let tokens = crate::lexer::tokenize_in(super::SEQUENCE_TABLE_SQL, crate::Dialect::Sqlite)?;
    let create = crate::parser::Parser::new(super::SEQUENCE_TABLE_SQL, &tokens)
        .in_dialect(crate::Dialect::Sqlite)
        .reserved_names_allowed()
        .statement()?;
    if let Statement::CreateTable(create) = &create {
        execute::create_table(scratch, cache, create, crate::Dialect::Sqlite)?;
    }
    if !rows.is_empty() {
        let insert = Insert {
            row_security: None,
            table: TableReference::named(sequence_name(), None),
            columns: None,
            source: InsertSource::Values(rows),
            returning: None,
            on_duplicate: OnDuplicate::Fail,
            conflict_target: None,
            rollback_on_conflict: false,
            keeps_changes_on_conflict: false,
            overriding: None,
        };
        execute::insert(scratch, cache, &insert)?;
    }
    match statement {
        Statement::Insert(insert) => {
            insert.table.name = sequence_name();
            execute::insert(scratch, cache, insert)
        }
        Statement::Update(update) => {
            update.table.name = sequence_name();
            execute::update(scratch, cache, update)
        }
        Statement::Delete(delete) => {
            delete.table.name = sequence_name();
            execute::delete(scratch, cache, delete)
        }
        _ => Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "not a change of sqlite_sequence",
        )),
    }
}

fn scratch_rows(scratch: &Scratch, cache: &mut TableCache) -> SqlResult<Vec<Vec<Value>>> {
    let Some(table) = cache.table(scratch, super::SEQUENCE_TABLE)? else {
        return Ok(Vec::new());
    };
    let rows = execute::every_row(scratch, &table)?;
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

pub(super) fn column(name: &str, sql_type: Option<SqlType>) -> OutputColumn {
    OutputColumn {
        name: name.to_owned(),
        sql_type,
    }
}

pub(super) fn rows_result(columns: Vec<OutputColumn>, rows: Vec<Vec<Value>>) -> QueryResult {
    QueryResult::rows(format!("SELECT {}", rows.len()), columns, rows)
}

pub(super) fn single(name: &str, sql_type: SqlType, value: Value) -> QueryResult {
    rows_result(vec![column(name, Some(sql_type))], vec![vec![value]])
}

impl<'s> Session<'s> {
    /// Names a result's columns as SQLite does, from the statement's text and its tables'.
    pub(super) fn name_sqlite_columns(&mut self, text: &str, columns: &mut [OutputColumn]) {
        let written = match &self.last_written {
            Some((known, written)) if known == text => Arc::clone(written),
            _ => {
                let written = Arc::new(crate::sqlite_names::written_items(text));
                self.last_written = Some((text.to_owned(), Arc::clone(&written)));
                written
            }
        };
        let declared: Vec<Arc<Vec<String>>> = written
            .tables
            .iter()
            .filter_map(|table| self.written_columns_of(&table.to_lowercase()))
            .collect();
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        let of_a_table = |name: &str| {
            declared
                .iter()
                .flat_map(|names| names.iter())
                .find(|known| known.eq_ignore_ascii_case(name))
                .cloned()
        };
        let shown = crate::sqlite_names::result_names(&written, &names, of_a_table);
        for (column, name) in columns.iter_mut().zip(shown) {
            if let Some(name) = name {
                column.name = name;
            }
        }
    }

    /// The columns of a table as its `CREATE TABLE` writes them, kept while its definition stays.
    fn written_columns_of(&mut self, table: &str) -> Option<Arc<Vec<String>>> {
        let known = self.sqlite_names.get(table).cloned();
        if let Some((of, names)) = &known
            && let (Some(of), Some(seen)) = (of.upgrade(), self.tables.last_seen(table))
            && Arc::ptr_eq(&of, &seen)
        {
            return Some(Arc::clone(names));
        }
        let read = self.read(|reader, cache| {
            let Some(definition) = cache.table(reader, table)? else {
                return Ok(None);
            };
            if let Some((of, names)) = known
                && of.upgrade().is_some_and(|of| Arc::ptr_eq(&of, &definition))
            {
                return Ok(Some((Arc::downgrade(&definition), names)));
            }
            let text = crate::sqlite_schema_text::written_text(reader, &definition.name)?;
            let names = text.map_or_else(Vec::new, |text| {
                crate::sqlite_schema_text::written_column_names(&text)
            });
            Ok(Some((Arc::downgrade(&definition), Arc::new(names))))
        });
        let found = read.ok().flatten()?;
        let names = Arc::clone(&found.1);
        self.sqlite_names.insert(table.to_owned(), found);
        Some(names)
    }

    /// Runs a change of `sqlite_sequence`, whose rows are the marks of the tables with
    /// `AUTOINCREMENT`: on a copy of it, whose rows then become the marks.
    pub(super) fn run_on_sequence_table(
        &mut self,
        statement: &Statement,
    ) -> SqlResult<Option<QueryResult>> {
        let target = match statement {
            Statement::Insert(insert) => &insert.table.name,
            Statement::Update(update) => &update.table.name,
            Statement::Delete(delete) => &delete.table.name,
            _ => return Ok(None),
        };
        if crate::schemas::base_name(&target.text) != super::SEQUENCE_TABLE {
            return Ok(None);
        }
        let mut statement = statement.clone();
        let position = target.position;
        self.write("UPDATE", move |writer, cache| {
            let described = super::described_schema(&*writer, cache)?;
            let numbered: Vec<_> = described
                .tables
                .iter()
                .filter(|table| table.autoincrement)
                .collect();
            if numbered.is_empty() {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("no such table: {}", super::SEQUENCE_TABLE),
                )
                .with_sqlite_code(1)
                .at(position));
            }
            let mut rows = Vec::new();
            for table in &numbered {
                if let Some(largest) =
                    crate::sqlite_values::largest_rowid(&*writer, &table.definition)?
                {
                    rows.push(vec![
                        text_literal(table.name.clone()),
                        integer_literal(largest),
                    ]);
                }
            }
            let mut scratch = Scratch::default();
            let mut scratch_cache = TableCache::default();
            let result =
                on_scratch_sequences(&mut scratch, &mut scratch_cache, rows, &mut statement)?;
            let kept = scratch_rows(&scratch, &mut scratch_cache)?;
            for table in numbered {
                let found = kept.iter().find_map(|row| match row.as_slice() {
                    [Value::Text(name), largest] if name.eq_ignore_ascii_case(&table.name) => {
                        Some(largest.as_integer().unwrap_or(0))
                    }
                    _ => None,
                });
                crate::sequences::keep_identity(
                    writer,
                    table.definition.id,
                    found.unwrap_or(0).max(0),
                )?;
            }
            Ok(result)
        })
        .map(Some)
    }

    pub(super) fn sqlite_after_statement(&mut self, result: &mut QueryResult) {
        result.notices.clear();
        result.warnings.clear();
        let changed = match result.tag.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["INSERT", _, count] | ["UPDATE", count] | ["DELETE", count] => count.parse().ok(),
            _ => None,
        };
        if let Err(error) = self.report_observed_changes() {
            result.notices.push(error.message().to_owned());
        }
        if changed.is_some() || result.tag == "COMMIT" {
            self.note_own_commit();
        }
        if matches!(result.tag.as_str(), "COMMIT" | "ROLLBACK") {
            self.end_deferred_foreign_keys();
            self.end_native_tables(result.tag == "COMMIT");
        }
        if let (Some(text), Some(columns)) =
            (self.written_statement.take(), result.columns.as_mut())
        {
            self.name_sqlite_columns(&text, columns);
        }
        for value in result.rows.iter_mut().flatten() {
            if matches!(value, Value::Defined(_)) {
                *value = crate::collations::without_order(std::mem::replace(value, Value::Null));
            }
        }
        let state = &mut Arc::make_mut(&mut self.settings).sqlite;
        if let Some(changed) = changed {
            state.changes = changed;
            state.total_changes = state.total_changes.saturating_add(changed);
        }
        if let Some(rowid) = result.last_insert_rowid {
            state.last_insert_rowid = rowid;
        }
    }
}

pub(super) fn transaction_error(state: SqlState, message: &str) -> SqlError {
    SqlError::new(state, message).with_sqlite_code(1)
}
