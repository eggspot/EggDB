use super::{QueryResult, Session};
use crate::dialect::Dialect;
use crate::dump::sql_string;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::incremental_joins::{joins_tables, plan_join};
use crate::incremental_views::{FUNCTION_PREFIX, INTERNAL_SCHEMA, VIEW_CHANGES, plan, trigger_body, truncate_body};
use std::sync::Arc;

const ONE_TABLE_REGISTRY: &str = "incremental_views";
const REGISTRY: &str = "incremental_view_triggers";
const CREATE_REGISTRY: &str = "CREATE SCHEMA IF NOT EXISTS eggdb_internal; CREATE TABLE IF NOT EXISTS eggdb_internal.incremental_view_triggers (view text NOT NULL, base_table text NOT NULL, trigger_name text NOT NULL, function_name text NOT NULL, PRIMARY KEY (view, trigger_name, base_table)); CREATE TABLE IF NOT EXISTS eggdb_internal.incremental_view_changes (view text PRIMARY KEY, changes bigint NOT NULL)";
const CREATE_PREFIX: &str = "create incremental materialized view ";

fn object_suffix(name: &str) -> String {
    name.chars().map(|character| if character.is_ascii_alphanumeric() { character.to_ascii_lowercase() } else { '_' }).collect()
}

/// A row trigger's base table and function body, one per joined table, and what goes with them.
struct IncrementalParts {
    row_triggers: Vec<(String, String)>,
    truncate_body: String,
    tables_and_indexes: Vec<String>,
}

fn joined_rows_table(suffix: &str) -> String {
    format!("eggdb_internal.ivm_rows_{suffix}")
}

impl Session<'_> {
    fn incremental_parts(&mut self, name: &str, query: &str, suffix: &str) -> SqlResult<IncrementalParts> {
        if !joins_tables(query)? {
            let incremental = plan(query, &mut |table| self.primary_key_columns(table))?;
            return Ok(IncrementalParts {
                row_triggers: vec![(incremental.base_table.clone(), trigger_body(name, &incremental))],
                truncate_body: truncate_body(name, query, ""),
                tables_and_indexes: Vec::new(),
            });
        }
        let joined = plan_join(query, &mut |table| self.primary_key_columns(table))?;
        let joined_rows = joined_rows_table(suffix);
        let mut tables_and_indexes = joined.view_index_statements(name, suffix);
        if joined.keeps_joined_rows() {
            tables_and_indexes.extend(joined.joined_rows_statements(&joined_rows));
        }
        Ok(IncrementalParts {
            row_triggers: joined
                .tables
                .iter()
                .enumerate()
                .map(|(at, table)| (table.table.clone(), joined.trigger_body(name, &joined_rows, at)))
                .collect(),
            truncate_body: truncate_body(name, query, &joined.recomputed_joined_rows(&joined_rows)),
            tables_and_indexes,
        })
    }

    fn create_incremental_trigger(&mut self, view: &str, base: &str, trigger: &str, function: &str, events: &str) -> SqlResult<()> {
        self.incremental_sql(&format!("CREATE TRIGGER {trigger} AFTER {events} EXECUTE FUNCTION {function}()"))?;
        self.incremental_sql(&format!(
            "INSERT INTO eggdb_internal.{REGISTRY} VALUES ({}, {}, {}, {})",
            sql_string(&view.to_ascii_lowercase()),
            sql_string(base),
            sql_string(trigger),
            sql_string(function)
        ))?;
        Ok(())
    }

    fn internal_table_exists(&mut self, name: &str) -> SqlResult<bool> {
        let internal = crate::schemas::qualified("eggdb_internal", name);
        self.read(|reader, _| Ok(reader.get(&crate::encoding::table_key(&internal))?.is_some()))
    }

    fn incremental_sql(&mut self, text: &str) -> SqlResult<Vec<QueryResult>> {
        let dialect = self.dialect;
        self.dialect = Dialect::PostgreSql;
        let outcome = self.run_quietly(text);
        self.dialect = dialect;
        outcome
    }

    /// The `search_path` that finds what the creator's finds now, whoever's statement runs it:
    /// the schemas that exist, then the temporary one, which would come first if it were left out.
    fn creation_search_path(&mut self) -> SqlResult<String> {
        let settings = Arc::clone(&self.settings);
        let path = self.read(|reader, _| crate::schemas::path_under(reader, &settings))?;
        let mut entries: Vec<String> = path
            .iter()
            .filter(|schema| schema.as_str() != crate::temporary::SCHEMA)
            .map(|schema| format!("\"{}\"", schema.replace('"', "\"\"")))
            .collect();
        entries.push(crate::temporary::SCHEMA.to_owned());
        Ok(sql_string(&entries.join(", ")))
    }

    fn primary_key_columns(&mut self, table: &str) -> SqlResult<Vec<String>> {
        let settings = Arc::clone(&self.settings);
        let _entered = crate::schemas::enter(&settings, Dialect::PostgreSql, &crate::schemas::PathCache::default());
        self.read(|reader, _| {
            let internal = match table.split_once('.') {
                Some((schema, name)) => crate::schemas::qualified(&schema.to_ascii_lowercase(), &name.to_ascii_lowercase()),
                None => crate::schemas::resolve_relation(reader, &table.to_ascii_lowercase())?,
            };
            let Some(stored) = reader.get(&crate::encoding::table_key(&internal))? else {
                return Err(SqlError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{table}\" does not exist")));
            };
            let definition = crate::encoding::TableDefinition::decode(&internal, &stored)?;
            Ok(definition.primary_key.iter().map(|&index| definition.columns[index].name.to_ascii_lowercase()).collect())
        })
    }

    fn incremental_rows(&mut self, text: &str) -> Vec<Vec<String>> {
        self.incremental_sql(text)
            .map(|results| {
                results
                    .iter()
                    .filter(|result| result.columns.is_some())
                    .flat_map(|result| result.rows.iter())
                    .map(|row| row.iter().map(|value| value.to_text().unwrap_or_default()).collect())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Runs `CREATE INCREMENTAL MATERIALIZED VIEW`, and before `DROP MATERIALIZED VIEW` removes
    /// the triggers that kept the view up to date (D1033).
    pub(super) fn prepare_incremental_views(&mut self, text: &str, on_result: &mut dyn FnMut(QueryResult) -> bool) -> SqlResult<bool> {
        let trimmed = text.trim().trim_end_matches(';').trim_end();
        let lowered = trimmed.to_ascii_lowercase();
        if lowered.starts_with("drop materialized view ") {
            self.drop_incremental_triggers(&lowered["drop materialized view ".len()..])?;
            return Ok(false);
        }
        if !lowered.starts_with(CREATE_PREFIX) {
            return Ok(false);
        }
        let rest = &trimmed[CREATE_PREFIX.len()..];
        let as_at = rest
            .to_ascii_lowercase()
            .find(" as ")
            .ok_or_else(|| SqlError::new(SqlState::SYNTAX_ERROR, "CREATE INCREMENTAL MATERIALIZED VIEW name AS query"))?;
        let name = rest[..as_at].trim().to_owned();
        let query = rest[as_at + 4..].trim().to_owned();
        let suffix = object_suffix(&name);
        let parts = self.incremental_parts(&name, &query, &suffix)?;
        self.atomically(|session| {
            session.incremental_sql(&format!("CREATE MATERIALIZED VIEW {name} AS {query}"))?;
            session.incremental_sql(CREATE_REGISTRY)?;
            let kept_as = sql_string(&name.to_ascii_lowercase());
            session.incremental_sql(&format!(
                "DELETE FROM eggdb_internal.{VIEW_CHANGES} WHERE view = {kept_as}; INSERT INTO eggdb_internal.{VIEW_CHANGES} VALUES ({kept_as}, 0)"
            ))?;
            for statement in &parts.tables_and_indexes {
                session.incremental_sql(statement)?;
            }
            let search_path = session.creation_search_path()?;
            let define = |function: &str, body: &str| {
                format!("CREATE OR REPLACE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path = {search_path} AS $eggdb_ivm$ {body} $eggdb_ivm$")
            };
            let truncate = format!("{INTERNAL_SCHEMA}.{FUNCTION_PREFIX}{suffix}_truncate");
            session.incremental_sql(&define(&truncate, &parts.truncate_body))?;
            let mut truncated: Vec<&str> = Vec::new();
            for (at, (base, body)) in parts.row_triggers.iter().enumerate() {
                let function = format!("{INTERNAL_SCHEMA}.{FUNCTION_PREFIX}{suffix}_{at}");
                session.incremental_sql(&define(&function, body))?;
                session.create_incremental_trigger(
                    &name,
                    base,
                    &format!("eggdb_ivm_{suffix}_{at}"),
                    &function,
                    &format!("INSERT OR UPDATE OR DELETE ON {base} FOR EACH ROW"),
                )?;
                if !truncated.contains(&base.as_str()) {
                    truncated.push(base);
                    session.create_incremental_trigger(
                        &name,
                        base,
                        &format!("eggdb_ivm_{suffix}_truncate"),
                        &truncate,
                        &format!("TRUNCATE ON {base} FOR EACH STATEMENT"),
                    )?;
                }
            }
            Ok(())
        })?;
        on_result(QueryResult::command("CREATE MATERIALIZED VIEW"));
        Ok(true)
    }

    fn drop_incremental_triggers(&mut self, names: &str) -> SqlResult<()> {
        let names = names.trim().strip_prefix("if exists ").unwrap_or(names).trim();
        let names = names.trim_end_matches(" cascade").trim_end_matches(" restrict");
        for name in names.split(',').map(str::trim).filter(|name| !name.is_empty()) {
            let mut triggers = Vec::new();
            for (registry, column) in [(ONE_TABLE_REGISTRY, "name"), (REGISTRY, "view")] {
                if !self.internal_table_exists(registry)? {
                    continue;
                }
                let kept_as = sql_string(name);
                triggers.extend(self.incremental_rows(&format!(
                    "SELECT base_table, trigger_name, function_name FROM eggdb_internal.{registry} WHERE {column} = {kept_as}"
                )));
                self.incremental_sql(&format!("DELETE FROM eggdb_internal.{registry} WHERE {column} = {kept_as}"))?;
            }
            if self.internal_table_exists(VIEW_CHANGES)? {
                self.incremental_sql(&format!("DELETE FROM eggdb_internal.{VIEW_CHANGES} WHERE view = {}", sql_string(name)))?;
            }
            for row in &triggers {
                if let [base, trigger, _] = row.as_slice() {
                    self.incremental_sql(&format!("DROP TRIGGER IF EXISTS {trigger} ON {base}"))?;
                }
            }
            for row in &triggers {
                if let [_, _, function] = row.as_slice() {
                    self.incremental_sql(&format!("DROP FUNCTION IF EXISTS {function}()"))?;
                }
            }
            if !triggers.is_empty() {
                self.incremental_sql(&format!("DROP TABLE IF EXISTS {}", joined_rows_table(&object_suffix(name))))?;
            }
        }
        Ok(())
    }
}
