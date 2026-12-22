use super::{QueryResult, Session, materialized_view_key_text};
use crate::ast::{MaterializedViewCommand, Name, Statement};
use crate::copy::CopyIo;
use crate::dump::sql_string;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::schemas::{base_name, is_qualified, qualified, sql_name};
use std::sync::Arc;

const REGISTRY: &str = "materialized_views";
const PATHS: &str = "materialized_view_paths";
const CREATE_REGISTRY: &str = "CREATE SCHEMA IF NOT EXISTS eggdb_internal; CREATE TABLE IF NOT EXISTS eggdb_internal.materialized_views (name text PRIMARY KEY, query text NOT NULL); CREATE TABLE IF NOT EXISTS eggdb_internal.materialized_view_paths (name text PRIMARY KEY, search_path text NOT NULL)";

/// A materialized view as `eggdb_internal` keeps it: the relation that holds its rows, the name
/// it is registered under and the query it was made from.
pub(super) struct RegisteredView {
    internal: String,
    key: String,
    query: String,
}

impl Session<'_> {
    /// The materialized view the relation `internal` is, if it is one. One made while names were
    /// registered as they were written is found by its bare name, unless `public` has a relation
    /// of that name.
    fn registered_view(&mut self, internal: &str) -> SqlResult<Option<RegisteredView>> {
        if !self.internal_table_exists(REGISTRY)? || !self.relation_exists(internal)? {
            return Ok(None);
        }
        let mut keys = vec![materialized_view_key_text(internal)];
        if is_qualified(internal) && !self.relation_exists(base_name(internal))? {
            keys.push(base_name(internal).to_owned());
        }
        for key in keys {
            let rows = self.internal_rows(&format!("SELECT query FROM eggdb_internal.{REGISTRY} WHERE name = {}", sql_string(&key)))?;
            if let Some(query) = rows.into_iter().flatten().next() {
                return Ok(Some(RegisteredView { internal: internal.to_owned(), key, query }));
            }
        }
        Ok(None)
    }

    pub(super) fn materialized_view_query(&mut self, name: &str) -> SqlResult<Option<String>> {
        let internal = self.relation_named(&Name { text: name.to_owned(), position: 0 }, false)?;
        Ok(self.registered_view(&internal)?.map(|view| view.query))
    }

    /// The materialized views in the schemas `names`.
    pub(super) fn materialized_views_in(&mut self, names: &[Name]) -> SqlResult<Vec<RegisteredView>> {
        if !self.internal_table_exists(REGISTRY)? {
            return Ok(Vec::new());
        }
        let mut views = Vec::new();
        for key in self.internal_rows(&format!("SELECT name FROM eggdb_internal.{REGISTRY} ORDER BY name"))?.into_iter().flatten() {
            let Some(tokens) = Some(&key).filter(|key| key.starts_with('"')).and_then(|key| crate::lexer::tokenize(key).ok()) else {
                continue;
            };
            let parts: Vec<String> = tokens.iter().filter_map(crate::incremental_views::word_of).collect();
            if let [schema, view] = parts.as_slice()
                && names.iter().any(|name| name.text == *schema)
            {
                views.extend(self.registered_view(&qualified(schema, view))?);
            }
        }
        Ok(views)
    }

    /// Runs the `DROP SCHEMA` in `statement` after dropping `views`, which are in its schemas,
    /// with all that keeps them, in one transaction.
    pub(super) fn drop_with_materialized_views(
        &mut self,
        views: &[RegisteredView],
        statement: &mut Statement,
        io: &mut CopyIo<'_, '_>,
    ) -> SqlResult<QueryResult> {
        let mut dropped = QueryResult::command("DROP SCHEMA");
        self.atomically(|session| {
            for view in views {
                session.drop_registered_view(view, " CASCADE")?;
            }
            dropped = session.run_statement(statement, io)?;
            Ok(())
        })?;
        Ok(dropped)
    }

    fn drop_registered_view(&mut self, view: &RegisteredView, behavior: &str) -> SqlResult<()> {
        self.drop_incremental_triggers(&view.internal)?;
        self.run_quietly(&format!("DROP TABLE {}{behavior}", sql_name(&view.internal)))?;
        self.forget_view(&view.key)
    }

    fn forget_view(&mut self, key: &str) -> SqlResult<()> {
        for table in [REGISTRY, PATHS] {
            if self.internal_table_exists(table)? {
                self.internal_sql(&format!("DELETE FROM eggdb_internal.{table} WHERE name = {}", sql_string(key)))?;
            }
        }
        Ok(())
    }

    /// Runs `body` with the `search_path` the view registered as `key` was created under, so that
    /// its query's names mean what they meant then.
    fn under_creation_path(&mut self, key: &str, body: impl FnOnce(&mut Self) -> SqlResult<()>) -> SqlResult<()> {
        let path = if self.internal_table_exists(PATHS)? {
            self.internal_rows(&format!("SELECT search_path FROM eggdb_internal.{PATHS} WHERE name = {}", sql_string(key)))?.into_iter().flatten().next()
        } else {
            None
        };
        let Some(path) = path else {
            return body(self);
        };
        let own = Arc::clone(&self.settings);
        Arc::make_mut(&mut self.settings).set("search_path", Some(&path))?;
        let outcome = body(self);
        self.settings = own;
        outcome
    }

    pub(super) fn materialized_view(&mut self, command: &MaterializedViewCommand) -> SqlResult<QueryResult> {
        match command {
            MaterializedViewCommand::Create { name, query, with_data, if_not_exists } => self.create_materialized_view(name, query, *with_data, *if_not_exists),
            MaterializedViewCommand::Refresh { name, with_data } => self.refresh_materialized_view(name, *with_data),
            MaterializedViewCommand::Drop { names, if_exists } => self.drop_materialized_views(names, *if_exists),
        }
    }

    fn create_materialized_view(&mut self, name: &Name, query: &str, with_data: bool, if_not_exists: bool) -> SqlResult<QueryResult> {
        let internal = self.relation_named(name, true)?;
        if self.registered_view(&internal)?.is_some() {
            let shown = base_name(&internal);
            if if_not_exists {
                return Ok(QueryResult::command("CREATE MATERIALIZED VIEW").with_notice(format!("NOTICE:  relation \"{shown}\" already exists, skipping")));
            }
            return Err(SqlError::new(SqlState::DUPLICATE_TABLE, format!("relation \"{shown}\" already exists")));
        }
        let columns: Vec<String> = self
            .run_quietly(&format!("SELECT * FROM ({query}) AS materialized_definition LIMIT 0"))?
            .into_iter()
            .find_map(|result| result.columns)
            .unwrap_or_default()
            .iter()
            .map(|column| {
                let of_type = column.sql_type.map_or_else(|| "text".to_owned(), |sql_type| sql_type.name());
                format!("{} {of_type}", crate::schema::quoted(&column.name))
            })
            .collect();
        let table = sql_name(&internal);
        let key = materialized_view_key_text(&internal);
        self.atomically(|session| {
            let search_path = session.creation_search_path()?;
            session.internal_sql(CREATE_REGISTRY)?;
            session.run_quietly(&format!("CREATE TABLE {table} ({})", columns.join(", ")))?;
            session.forget_view(&key)?;
            session.internal_sql(&format!(
                "INSERT INTO eggdb_internal.{REGISTRY} VALUES ({key}, {}); INSERT INTO eggdb_internal.{PATHS} VALUES ({key}, {})",
                sql_string(query),
                sql_string(&search_path),
                key = sql_string(&key)
            ))?;
            if with_data {
                session.run_quietly(&format!("INSERT INTO {table} {query}"))?;
            }
            Ok(())
        })?;
        Ok(QueryResult::command("CREATE MATERIALIZED VIEW"))
    }

    fn refresh_materialized_view(&mut self, name: &Name, with_data: bool) -> SqlResult<QueryResult> {
        let internal = self.relation_named(name, false)?;
        let Some(view) = self.registered_view(&internal)? else {
            return Err(SqlError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a materialized view", base_name(&internal))));
        };
        let table = sql_name(&view.internal);
        self.atomically(|session| {
            session.run_quietly(&format!("DELETE FROM {table}"))?;
            if with_data {
                session.under_creation_path(&view.key, |session| session.run_quietly(&format!("INSERT INTO {table} {}", view.query)).map(drop))?;
            }
            Ok(())
        })?;
        Ok(QueryResult::command("REFRESH MATERIALIZED VIEW"))
    }

    fn drop_materialized_views(&mut self, names: &[Name], if_exists: bool) -> SqlResult<QueryResult> {
        let mut dropped = Vec::new();
        for name in names {
            let internal = self.relation_named(name, false)?;
            match self.registered_view(&internal)? {
                Some(view) => dropped.push(view),
                None if if_exists => {}
                None => {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_TABLE,
                        format!("materialized view \"{}\" does not exist", crate::schemas::display(&internal)),
                    ));
                }
            }
        }
        self.atomically(|session| dropped.iter().try_for_each(|view| session.drop_registered_view(view, "")))?;
        Ok(QueryResult::command("DROP MATERIALIZED VIEW"))
    }
}
