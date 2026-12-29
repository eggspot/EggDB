use super::{QueryResult, Session};
use crate::dialect::Dialect;
use crate::dump::sql_string;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::incremental_joins::{joins_tables, plan_join};
use crate::incremental_views::{
    FUNCTION_PREFIX, INTERNAL_SCHEMA, VIEW_CHANGES, plan, trigger_body, truncate_body,
};
use crate::lexer::{Token, TokenKind};
use std::sync::Arc;

const ONE_TABLE_REGISTRY: &str = "incremental_views";
const REGISTRY: &str = "incremental_view_triggers";
const CREATE_REGISTRY: &str = "CREATE SCHEMA IF NOT EXISTS eggdb_internal; CREATE TABLE IF NOT EXISTS eggdb_internal.incremental_view_triggers (view text NOT NULL, base_table text NOT NULL, trigger_name text NOT NULL, function_name text NOT NULL, PRIMARY KEY (view, trigger_name, base_table)); CREATE TABLE IF NOT EXISTS eggdb_internal.incremental_view_changes (view text PRIMARY KEY, changes bigint NOT NULL)";
const CREATE_WORDS: [&str; 4] = ["create", "incremental", "materialized", "view"];

const READABLE_SUFFIX: usize = 20;

fn plain_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// What the names of the objects that keep the view `internal` end with: the start of its own
/// name, to be read, and a digest of its schema and name, so that no two views share one.
fn object_suffix(internal: &str) -> String {
    let readable: String = plain_name(crate::schemas::base_name(internal))
        .chars()
        .take(READABLE_SUFFIX)
        .collect();
    let digest = eggdb_crypto::sha256(internal.as_bytes());
    digest
        .iter()
        .take(8)
        .fold(format!("{readable}_"), |suffix, byte| {
            suffix + &format!("{byte:02x}")
        })
}

/// The name and the query of the `CREATE INCREMENTAL MATERIALIZED VIEW` statement `text`, or
/// `None` when it is another statement.
fn incremental_view_parts(text: &str) -> SqlResult<Option<(&str, &str)>> {
    let starts_with_create = text
        .get(..CREATE_WORDS[0].len())
        .is_some_and(|word| word.eq_ignore_ascii_case(CREATE_WORDS[0]));
    if !starts_with_create {
        return Ok(None);
    }
    let Ok(tokens) = crate::lexer::tokenize(text) else {
        return Ok(None);
    };
    let is_word = |token: &Token<'_>, wanted: &str| matches!(&token.kind, TokenKind::Word(word) if word.eq_ignore_ascii_case(wanted));
    if tokens.len() <= CREATE_WORDS.len()
        || !tokens
            .iter()
            .zip(CREATE_WORDS)
            .all(|(token, wanted)| is_word(token, wanted))
    {
        return Ok(None);
    }
    let name_starts = tokens[CREATE_WORDS.len()].start;
    tokens[CREATE_WORDS.len()..]
        .iter()
        .find(|token| is_word(token, "as"))
        .map(|separator| {
            Some((
                text[name_starts..separator.start].trim(),
                text[separator.end..].trim(),
            ))
        })
        .ok_or_else(|| {
            SqlError::new(
                SqlState::SYNTAX_ERROR,
                "CREATE INCREMENTAL MATERIALIZED VIEW name AS query",
            )
        })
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
    fn incremental_parts(
        &mut self,
        name: &str,
        query: &str,
        suffix: &str,
    ) -> SqlResult<IncrementalParts> {
        if !joins_tables(query)? {
            let incremental = plan(query, &mut |table| self.primary_key_columns(table))?;
            return Ok(IncrementalParts {
                row_triggers: vec![(
                    incremental.base_table.clone(),
                    trigger_body(name, &incremental),
                )],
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
                .map(|(at, table)| {
                    (
                        table.table.clone(),
                        joined.trigger_body(name, &joined_rows, at),
                    )
                })
                .collect(),
            truncate_body: truncate_body(name, query, &joined.recomputed_joined_rows(&joined_rows)),
            tables_and_indexes,
        })
    }

    fn create_incremental_trigger(
        &mut self,
        view: &str,
        base: &str,
        trigger: &str,
        function: &str,
        events: &str,
    ) -> SqlResult<()> {
        self.internal_sql(&format!(
            "CREATE TRIGGER {trigger} AFTER {events} EXECUTE FUNCTION {function}()"
        ))?;
        self.internal_sql(&format!(
            "INSERT INTO eggdb_internal.{REGISTRY} VALUES ({}, {}, {}, {})",
            sql_string(view),
            sql_string(base),
            sql_string(trigger),
            sql_string(function)
        ))?;
        Ok(())
    }

    pub(super) fn internal_table_exists(&mut self, name: &str) -> SqlResult<bool> {
        self.relation_exists(&crate::schemas::qualified(INTERNAL_SCHEMA, name))
    }

    pub(super) fn relation_exists(&mut self, internal: &str) -> SqlResult<bool> {
        self.read(|reader, _| Ok(reader.get(&crate::encoding::table_key(internal))?.is_some()))
    }

    pub(super) fn internal_sql(&mut self, text: &str) -> SqlResult<Vec<QueryResult>> {
        let dialect = self.dialect;
        self.dialect = Dialect::PostgreSql;
        let caller = self
            .settings
            .login_role
            .is_some()
            .then(|| std::sync::Arc::clone(&self.settings));
        if caller.is_some() {
            std::sync::Arc::make_mut(&mut self.settings).take_every_right();
        }
        let outcome = self.run_quietly(text);
        if let Some(caller) = caller {
            self.settings = caller;
        }
        self.dialect = dialect;
        outcome
    }

    /// The `search_path` that finds what the creator's finds now, whoever's statement runs it:
    /// the schemas that exist, then the temporary one, which would come first if it were left out.
    pub(super) fn creation_search_path(&mut self) -> SqlResult<String> {
        let settings = Arc::clone(&self.settings);
        let path = self.read(|reader, _| crate::schemas::path_under(reader, &settings))?;
        let mut entries: Vec<String> = path
            .iter()
            .filter(|schema| schema.as_str() != crate::temporary::SCHEMA)
            .map(|schema| format!("\"{}\"", schema.replace('"', "\"\"")))
            .collect();
        entries.push(crate::temporary::SCHEMA.to_owned());
        Ok(entries.join(", "))
    }

    /// The relation the SQL text `written` names, found along the search path or, with `new`,
    /// where that path would create it.
    fn relation_written(&mut self, written: &str, new: bool) -> SqlResult<String> {
        let parts: Vec<String> = crate::lexer::tokenize_in(written, Dialect::PostgreSql)?
            .iter()
            .filter_map(crate::incremental_views::word_of)
            .collect();
        let text = match parts.as_slice() {
            [name] => name.clone(),
            [schema, name] => crate::schemas::written_qualified(schema, name),
            _ => {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("\"{written}\" is not the name of a table"),
                ));
            }
        };
        self.relation_named(&crate::ast::Name { text, position: 0 }, new)
    }

    /// [`Self::relation_written`] for a name the parser read.
    pub(super) fn relation_named(
        &mut self,
        name: &crate::ast::Name,
        new: bool,
    ) -> SqlResult<String> {
        let settings = Arc::clone(&self.settings);
        let _entered = crate::schemas::enter(
            &settings,
            Dialect::PostgreSql,
            &crate::schemas::PathCache::default(),
        );
        self.read(|reader, _| {
            if new {
                crate::schemas::creation_name(reader, name)
            } else {
                crate::schemas::resolve_relation(reader, &name.text)
            }
        })
    }

    fn primary_key_columns(&mut self, table: &str) -> SqlResult<Vec<String>> {
        let internal = self.relation_written(table, false)?;
        self.read(|reader, _| {
            let Some(stored) = reader.get(&crate::encoding::table_key(&internal))? else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation \"{table}\" does not exist"),
                ));
            };
            let definition = crate::encoding::TableDefinition::decode(&internal, &stored)?;
            Ok(definition
                .primary_key
                .iter()
                .map(|&index| definition.columns[index].name.to_ascii_lowercase())
                .collect())
        })
    }

    pub(super) fn internal_rows(&mut self, text: &str) -> SqlResult<Vec<Vec<String>>> {
        Ok(self
            .internal_sql(text)?
            .iter()
            .filter(|result| result.columns.is_some())
            .flat_map(|result| result.rows.iter())
            .map(|row| {
                row.iter()
                    .map(|value| value.to_text().unwrap_or_default())
                    .collect()
            })
            .collect())
    }

    /// Runs `CREATE INCREMENTAL MATERIALIZED VIEW` (D1033).
    pub(super) fn prepare_incremental_views(
        &mut self,
        text: &str,
        on_result: &mut dyn FnMut(QueryResult) -> bool,
    ) -> SqlResult<bool> {
        let trimmed = text.trim().trim_end_matches(';').trim_end();
        let Some((written, query)) = incremental_view_parts(trimmed)? else {
            return Ok(false);
        };
        if self.settings.checked_role.is_some() {
            return Err(crate::error::SqlError::new(
                crate::error::SqlState::INSUFFICIENT_PRIVILEGE,
                "permission denied: only a superuser may create an incremental materialized view",
            )
            .with_hint("It is kept with its creator's rights whoever changes its tables; create a materialized view and refresh it instead."));
        }
        let internal = self.relation_written(written, true)?;
        let name = crate::schemas::sql_name(&internal);
        let query = query.to_owned();
        let suffix = object_suffix(&internal);
        let parts = self.incremental_parts(&name, &query, &suffix)?;
        self.atomically(|session| {
            session.internal_sql(&format!("CREATE MATERIALIZED VIEW {name} AS {query}"))?;
            session.internal_sql(CREATE_REGISTRY)?;
            let kept_as = sql_string(&name);
            session.internal_sql(&format!(
                "DELETE FROM eggdb_internal.{VIEW_CHANGES} WHERE view = {kept_as}; INSERT INTO eggdb_internal.{VIEW_CHANGES} VALUES ({kept_as}, 0)"
            ))?;
            for statement in &parts.tables_and_indexes {
                session.internal_sql(statement)?;
            }
            let search_path = sql_string(&session.creation_search_path()?);
            let define = |function: &str, body: &str| {
                format!("CREATE OR REPLACE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER SET search_path = {search_path} AS $eggdb_ivm$ {body} $eggdb_ivm$")
            };
            let truncate = format!("{INTERNAL_SCHEMA}.{FUNCTION_PREFIX}{suffix}_truncate");
            session.internal_sql(&define(&truncate, &parts.truncate_body))?;
            let mut truncated: Vec<String> = Vec::new();
            for (at, (base, body)) in parts.row_triggers.iter().enumerate() {
                let function = format!("{INTERNAL_SCHEMA}.{FUNCTION_PREFIX}{suffix}_{at}");
                let base = crate::schemas::sql_name(&session.relation_written(base, false)?);
                session.internal_sql(&define(&function, body))?;
                session.create_incremental_trigger(
                    &name,
                    &base,
                    &format!("eggdb_ivm_{suffix}_{at}"),
                    &function,
                    &format!("INSERT OR UPDATE OR DELETE ON {base} FOR EACH ROW"),
                )?;
                if !truncated.contains(&base) {
                    session.create_incremental_trigger(
                        &name,
                        &base,
                        &format!("eggdb_ivm_{suffix}_truncate"),
                        &truncate,
                        &format!("TRUNCATE ON {base} FOR EACH STATEMENT"),
                    )?;
                    truncated.push(base);
                }
            }
            Ok(())
        })?;
        on_result(QueryResult::command("CREATE MATERIALIZED VIEW"));
        Ok(true)
    }

    /// Removes the triggers that kept the view `internal` up to date, with their functions and
    /// what they kept beside it. A view made before names were kept with their schema is found by
    /// the name it was written with, unless another schema's view of that name is meant.
    pub(super) fn drop_incremental_triggers(&mut self, internal: &str) -> SqlResult<()> {
        let base_name = crate::schemas::base_name(internal);
        let mut names = vec![(crate::schemas::sql_name(internal), object_suffix(internal))];
        if crate::schemas::schema_of(internal) == crate::schemas::DEFAULT_SCHEMA
            || !self.relation_exists(base_name)?
        {
            names.push((base_name.to_owned(), plain_name(base_name)));
        }
        let with_schema = format!("{}.{base_name}", crate::schemas::schema_of(internal));
        if with_schema != names[0].0 {
            names.push((with_schema.clone(), plain_name(&with_schema)));
        }
        for (name, suffix) in names {
            let kept_as = sql_string(&name);
            let mut triggers = Vec::new();
            for (registry, column) in [(ONE_TABLE_REGISTRY, "name"), (REGISTRY, "view")] {
                if !self.internal_table_exists(registry)? {
                    continue;
                }
                triggers.extend(self.internal_rows(&format!(
                    "SELECT base_table, trigger_name, function_name FROM eggdb_internal.{registry} WHERE {column} = {kept_as}"
                ))?);
                self.internal_sql(&format!(
                    "DELETE FROM eggdb_internal.{registry} WHERE {column} = {kept_as}"
                ))?;
            }
            if self.internal_table_exists(VIEW_CHANGES)? {
                self.internal_sql(&format!(
                    "DELETE FROM eggdb_internal.{VIEW_CHANGES} WHERE view = {kept_as}"
                ))?;
            }
            for row in &triggers {
                if let [base, trigger, _] = row.as_slice()
                    && self
                        .relation_written(base, false)
                        .and_then(|base| self.relation_exists(&base))?
                {
                    self.internal_sql(&format!("DROP TRIGGER IF EXISTS {trigger} ON {base}"))?;
                }
            }
            for row in &triggers {
                if let [_, _, function] = row.as_slice() {
                    self.internal_sql(&format!("DROP FUNCTION IF EXISTS {function}()"))?;
                }
            }
            if !triggers.is_empty() {
                for suffix in [suffix, plain_name(&name)] {
                    self.internal_sql(&format!(
                        "DROP TABLE IF EXISTS {}",
                        joined_rows_table(&suffix)
                    ))?;
                }
            }
        }
        Ok(())
    }
}
