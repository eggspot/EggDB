//! What `eggdb_internal` keeps of the materialized views beside the tables that hold their rows:
//! each one's query, the `search_path` it was made under and whether it was ever filled. The
//! relations a materialized view reads are found from its query whenever a statement would drop
//! or change one, so a view restored from a dump is protected like one made here.

use crate::dialect::Dialect;
use crate::encoding::{TableDefinition, ViewColumn, ViewDefinition, decode_row, encode_row, is_view_record, table_key};
use crate::error::{SqlError, SqlResult};
use crate::execute::{TableCache, every_row, row_key};
use crate::incremental_views::{INTERNAL_SCHEMA, word_of};
use crate::name_resolution;
use crate::schemas::{DEFAULT_SCHEMA, base_name, is_qualified, qualified, schema_of, sql_name};
use crate::session::materialized_view_key_text;
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;
use std::collections::{HashSet, VecDeque};

pub(crate) const REGISTRY: &str = "materialized_views";
pub(crate) const PATHS: &str = "materialized_view_paths";
pub(crate) const UNPOPULATED: &str = "unpopulated_materialized_views";
const INCREMENTAL_REGISTRIES: [(&str, &str); 2] = [("incremental_view_triggers", "view"), ("incremental_views", "name")];

/// A materialized view: the relation that holds its rows, the name it is registered under and
/// the query it was made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaterializedView {
    pub(crate) internal: String,
    pub(crate) key: String,
    pub(crate) query: String,
}

fn registry_table(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<TableDefinition>> {
    let internal = qualified(INTERNAL_SCHEMA, name);
    match reader.get(&table_key(&internal))? {
        Some(bytes) if !is_view_record(&bytes) => TableDefinition::decode(&internal, &bytes).map(Some),
        _ => Ok(None),
    }
}

fn registered_row(reader: &dyn KeyValueRead, registry: &str, key: &str) -> SqlResult<Option<Vec<Value>>> {
    let Some(table) = registry_table(reader, registry)? else {
        return Ok(None);
    };
    let row = reader.get(&row_key(&table, &[Value::Text(key.to_owned())]))?;
    row.map(|bytes| decode_row(&bytes, &table.columns)).transpose()
}

fn relation_exists(reader: &dyn KeyValueRead, internal: &str) -> SqlResult<bool> {
    Ok(reader.get(&table_key(internal))?.is_some())
}

fn relation_of_key(key: &str) -> String {
    let parts: Vec<String> = match crate::lexer::tokenize(key) {
        Ok(tokens) if key.starts_with('"') => tokens.iter().filter_map(word_of).collect(),
        _ => Vec::new(),
    };
    match parts.as_slice() {
        [name] => name.clone(),
        [schema, name] => qualified(schema, name),
        _ => key.to_owned(),
    }
}

/// The materialized view the relation `internal` is, if it is one. One made while names were
/// registered as they were written is found by its bare name, unless `public` has a relation of
/// that name.
pub(crate) fn of(reader: &dyn KeyValueRead, internal: &str) -> SqlResult<Option<MaterializedView>> {
    if registry_table(reader, REGISTRY)?.is_none() || !relation_exists(reader, internal)? {
        return Ok(None);
    }
    let mut keys = vec![materialized_view_key_text(internal)];
    if is_qualified(internal) && !relation_exists(reader, base_name(internal))? {
        keys.push(base_name(internal).to_owned());
    }
    for key in keys {
        if let Some(row) = registered_row(reader, REGISTRY, &key)?
            && let Some(Value::Text(query)) = row.into_iter().nth(1)
        {
            return Ok(Some(MaterializedView { internal: internal.to_owned(), key, query }));
        }
    }
    Ok(None)
}

pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<MaterializedView>> {
    let Some(table) = registry_table(reader, REGISTRY)? else {
        return Ok(Vec::new());
    };
    let mut views = Vec::new();
    for (_, row) in every_row(reader, &table)? {
        let [Value::Text(key), Value::Text(query), ..] = row.as_slice() else {
            continue;
        };
        let internal = relation_of_key(key);
        if relation_exists(reader, &internal)? {
            views.push(MaterializedView { internal, key: key.clone(), query: query.clone() });
        }
    }
    Ok(views)
}

/// The `search_path` the view registered as `key` was created under, as `SET` takes it.
pub(crate) fn creation_path(reader: &dyn KeyValueRead, key: &str) -> SqlResult<Option<String>> {
    Ok(match registered_row(reader, PATHS, key)?.and_then(|row| row.into_iter().nth(1)) {
        Some(Value::Text(path)) => Some(path),
        _ => None,
    })
}

fn as_view(reader: &dyn KeyValueRead, view: &MaterializedView) -> SqlResult<ViewDefinition> {
    let mut settings = Settings::default();
    if let Some(path) = creation_path(reader, &view.key)? {
        settings.set("search_path", Some(path.as_str()))?;
    }
    Ok(ViewDefinition {
        name: view.internal.clone(),
        dialect: Dialect::PostgreSql,
        query: view.query.clone(),
        columns: Vec::new(),
        search_path: crate::schemas::path_under(reader, &settings)?.to_vec(),
        references: Vec::new(),
        expands_wildcard: false,
        has_column_list: false,
        check_option: None,
        columns_narrowed: false,
    })
}

/// Whether `error` says the store failed, rather than that a query names what is gone.
fn is_store_failure(error: &SqlError) -> bool {
    ["XX", "53", "57", "58"].iter().any(|class| error.state().code().starts_with(class))
}

/// The relations `view` reads by name; none when its query no longer resolves, since what it
/// read is gone already.
fn references(reader: &dyn KeyValueRead, tables: &mut TableCache, view: &MaterializedView) -> SqlResult<Vec<String>> {
    let mut definition = as_view(reader, view)?;
    let Ok((mut query, _)) = name_resolution::parse_view(&definition, None, crate::parser::Nesting::default()) else {
        return Ok(Vec::new());
    };
    let path = std::mem::take(&mut definition.search_path);
    match name_resolution::resolve_view_body(reader, tables, &view.internal, &mut query, path, None) {
        Ok(resolution) => Ok(resolution.references),
        Err(error) if is_store_failure(&error) => Err(error),
        Err(_) => Ok(Vec::new()),
    }
}

fn every_with_references(reader: &dyn KeyValueRead, tables: &mut TableCache) -> SqlResult<Vec<(MaterializedView, Vec<String>)>> {
    every(reader)?
        .into_iter()
        .map(|view| references(reader, tables, &view).map(|references| (view, references)))
        .collect()
}

/// The materialized views whose queries name the relation `referenced`.
pub(crate) fn dependents(reader: &dyn KeyValueRead, tables: &mut TableCache, referenced: &str) -> SqlResult<Vec<MaterializedView>> {
    Ok(every_with_references(reader, tables)?
        .into_iter()
        .filter(|(view, references)| view.internal != referenced && references.iter().any(|name| name == referenced))
        .map(|(view, _)| view)
        .collect())
}

/// The materialized views that read one of `roots`, directly or through views and other
/// materialized views, each before the ones it reads.
pub(crate) fn every_dependent(reader: &dyn KeyValueRead, tables: &mut TableCache, roots: &[String]) -> SqlResult<Vec<MaterializedView>> {
    let known = every_with_references(reader, tables)?;
    if known.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen: HashSet<String> = roots.iter().cloned().collect();
    let mut queue: VecDeque<String> = roots.iter().cloned().collect();
    let mut found = Vec::new();
    while let Some(name) = queue.pop_front() {
        for view in crate::views::dependents(reader, &name, usize::MAX)? {
            if seen.insert(view.clone()) {
                queue.push_back(view);
            }
        }
        for (view, _) in known.iter().filter(|(_, references)| references.contains(&name)) {
            if seen.insert(view.internal.clone()) {
                queue.push_back(view.internal.clone());
                found.push(view.clone());
            }
        }
    }
    found.reverse();
    Ok(found)
}

/// The queries of the materialized views that read `table`, with the columns they give now, for
/// a change of the table to be checked against.
pub(crate) fn readers_of(reader: &dyn KeyValueRead, tables: &mut TableCache, table: &str) -> SqlResult<Vec<ViewDefinition>> {
    let context = crate::views::ViewContext { settings: None, dialect: Dialect::PostgreSql };
    let mut readers = Vec::new();
    for view in dependents(reader, tables, table)? {
        let mut definition = as_view(reader, &view)?;
        let Ok((mut query, _)) = name_resolution::parse_view(&definition, None, crate::parser::Nesting::default()) else {
            continue;
        };
        let path = definition.search_path.clone();
        match crate::views::describe(reader, tables, &view.internal, &mut query, path, &context) {
            Ok((output, _)) => {
                definition.columns = output
                    .into_iter()
                    .map(|column| ViewColumn { source: column.name.clone(), name: column.name, sql_type: column.sql_type })
                    .collect();
                readers.push(definition);
            }
            Err(error) if is_store_failure(&error) => return Err(error),
            Err(_) => {}
        }
    }
    Ok(readers)
}

fn is_incremental(reader: &dyn KeyValueRead, internal: &str) -> SqlResult<bool> {
    let in_public = schema_of(internal) == DEFAULT_SCHEMA;
    let names = [sql_name(internal), base_name(internal).to_owned()];
    let names = if in_public { &names[..] } else { &names[..1] };
    for (registry, column) in INCREMENTAL_REGISTRIES {
        let Some(table) = registry_table(reader, registry)? else {
            continue;
        };
        let Some(at) = table.column_index(column) else {
            continue;
        };
        let kept = every_row(reader, &table)?
            .into_iter()
            .any(|(_, row)| matches!(row.get(at), Some(Value::Text(view)) if names.contains(view)));
        if kept {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keeps what is registered of the materialized view `from` under its new name `to`; does
/// nothing for any other relation. Runs before the relation itself is renamed.
pub(crate) fn rename(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    let Some(view) = of(&*writer, from)? else {
        return Ok(());
    };
    if is_incremental(&*writer, from)? {
        return Err(SqlError::not_supported("renaming an incremental materialized view")
            .with_hint("Drop the view, then create it under the new name."));
    }
    for registry in [REGISTRY, PATHS, UNPOPULATED] {
        let Some(table) = registry_table(&*writer, registry)? else {
            continue;
        };
        let kept_at = row_key(&table, &[Value::Text(view.key.clone())]);
        let Some(bytes) = writer.get(&kept_at)? else {
            continue;
        };
        let mut row = decode_row(&bytes, &table.columns)?;
        if let Some(name) = row.first_mut() {
            *name = Value::Text(materialized_view_key_text(to));
        }
        writer.delete(&kept_at)?;
        writer.put(&row_key(&table, &row), &encode_row(&row))?;
    }
    Ok(())
}
