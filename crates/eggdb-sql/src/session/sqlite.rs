use super::{OutputColumn, QueryResult, Session};
use crate::ast::{
    ColumnDefinition, CreateTable, Expr, ExprKind, Insert, InsertSource, InsertValue, Literal,
    Name, OnDuplicate, Select, TableReference,
};
use crate::encoding::ViewDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, TableCache};
use crate::schema::{ColumnSchema, IndexSchema, TableSchema, read_tables};
use crate::store::{EntryVisitor, KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

const SCHEMA_COLUMNS: [(&str, SqlType); 5] = [
    ("type", SqlType::Text),
    ("name", SqlType::Text),
    ("tbl_name", SqlType::Text),
    ("rootpage", SqlType::BigInt),
    ("sql", SqlType::Text),
];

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

pub(super) fn kept_create_text(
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

fn null_literal() -> InsertValue {
    InsertValue::Expr(Expr {
        kind: ExprKind::Literal(Literal::Null),
        position: 0,
    })
}

fn integer_literal(number: i64) -> InsertValue {
    InsertValue::Expr(Expr {
        kind: ExprKind::Literal(Literal::Integer(number)),
        position: 0,
    })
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
    pub(super) fn select_schema(
        &mut self,
        select: &Select,
        columns_only: bool,
    ) -> SqlResult<QueryResult> {
        let Some(from) = &select.from else {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a schema query without FROM",
            ));
        };
        let temporary = from.first.name.text.starts_with("sqlite_temp");
        let (tables, texts, views, triggers) = if temporary {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new())
        } else {
            self.read(|reader, _| {
                let tables = read_tables(reader)?;
                let texts = tables
                    .iter()
                    .map(|table| {
                        let indexes = table
                            .indexes
                            .iter()
                            .map(|index| kept_index_text(reader, table, index))
                            .collect::<SqlResult<Vec<_>>>()?;
                        Ok((kept_create_text(reader, table)?, indexes))
                    })
                    .collect::<SqlResult<Vec<_>>>()?;
                Ok((
                    tables,
                    texts,
                    listed_views(reader)?,
                    crate::triggers::every_trigger(reader)?,
                ))
            })?
        };
        let name = from.first.name.text.clone();
        let mut scratch = Scratch::default();
        let mut cache = TableCache::default();
        let create = CreateTable {
            system_versioning: None,
            of_type: None,
            likes: Vec::new(),
            unlogged: false,
            rowversion_column: None,
            lsm_storage: false,
            comment: None,
            partition_by: None,
            inherits: Vec::new(),
            partition_of: None,
            temporary: None,
            name: Name {
                text: name.clone(),
                position: 0,
            },
            if_not_exists: false,
            columns: SCHEMA_COLUMNS
                .iter()
                .map(|(column, sql_type)| ColumnDefinition {
                    name: Name {
                        text: (*column).to_owned(),
                        position: 0,
                    },
                    sql_type: *sql_type,
                    not_null: false,
                    primary_key: false,
                    default: None,
                    default_dialect: crate::Dialect::PostgreSql,
                    auto_increment: false,
                    serial: false,
                    identity_seed: None,
                    generated_always: false,
                    identity_on_null: false,
                    sequence_identity: None,
                    on_update_current_timestamp: false,
                    unique: None,
                    unique_nulls_not_distinct: false,
                    constraints: Vec::new(),
                    comment: None,
                    generated: None,
                })
                .collect(),
            primary_key: None,
            primary_key_name: None,
            indexes: Vec::new(),
            constraints: Vec::new(),
            sqlite_text: None,
        };
        execute::create_table(
            &mut scratch,
            &mut cache,
            &create,
            crate::Dialect::PostgreSql,
        )?;
        if !tables.is_empty() || !views.is_empty() || !triggers.is_empty() {
            let mut rootpage = 1;
            let mut rows = Vec::new();
            for (table, (text, index_texts)) in tables.iter().zip(texts) {
                rootpage += 1;
                rows.push(vec![
                    text_literal("table".to_owned()),
                    text_literal(table.name.clone()),
                    text_literal(table.name.clone()),
                    integer_literal(rootpage),
                    text_literal(text),
                ]);
                for (index, index_text) in table.indexes.iter().zip(index_texts) {
                    rootpage += 1;
                    let sql = index_text.map_or_else(null_literal, text_literal);
                    rows.push(vec![
                        text_literal("index".to_owned()),
                        text_literal(index.name.clone()),
                        text_literal(table.name.clone()),
                        integer_literal(rootpage),
                        sql,
                    ]);
                }
            }
            for view in views {
                rows.push(vec![
                    text_literal("view".to_owned()),
                    text_literal(view.name.clone()),
                    text_literal(view.name),
                    integer_literal(0),
                    view.text.map_or_else(null_literal, text_literal),
                ]);
            }
            for listed in &triggers {
                for trigger in &listed.triggers {
                    let text = if trigger.dialect == crate::Dialect::Sqlite {
                        crate::sqlite_schema_text::stored_trigger_text(&trigger.text)
                    } else {
                        trigger.text.clone()
                    };
                    rows.push(vec![
                        text_literal("trigger".to_owned()),
                        text_literal(trigger.name.clone()),
                        text_literal(listed.table.clone()),
                        integer_literal(0),
                        text_literal(text),
                    ]);
                }
            }
            let insert = Insert {
                row_security: None,
                table: TableReference::named(
                    Name {
                        text: name,
                        position: 0,
                    },
                    None,
                ),
                columns: None,
                source: InsertSource::Values(rows),
                returning: None,
                on_duplicate: OnDuplicate::Fail,
                conflict_target: None,
                rollback_on_conflict: false,
                keeps_changes_on_conflict: false,
                overriding: None,
            };
            execute::insert(&mut scratch, &mut cache, &insert)?;
        }
        execute::select(&scratch, &mut cache, select, columns_only)
    }

    pub(super) fn sqlite_after_statement(&mut self, result: &mut QueryResult) {
        result.notices.clear();
        result.warnings.clear();
        let changed = match result.tag.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["INSERT", _, count] | ["UPDATE", count] | ["DELETE", count] => count.parse().ok(),
            _ => None,
        };
        if changed.is_some() || result.tag == "COMMIT" {
            self.note_own_commit();
        }
        if matches!(result.tag.as_str(), "COMMIT" | "ROLLBACK") {
            self.end_deferred_foreign_keys();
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
