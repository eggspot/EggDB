use super::{QueryResult, Session, materialized_view_key_text};
use crate::ast::{AlterAction, AlterTable, MaterializedViewCommand, Name, Statement};
use crate::copy::CopyIo;
use crate::dialect::Dialect;
use crate::dump::sql_string;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::materialized_views::{
    MaterializedView, PATHS, REGISTRY, UNPOPULATED, describing, maintaining,
};
use crate::schemas::{base_name, display, schema_of, sql_name};
use std::sync::Arc;

const CREATE_REGISTRY: &str = "CREATE SCHEMA IF NOT EXISTS eggdb_internal; CREATE TABLE IF NOT EXISTS eggdb_internal.materialized_views (name text PRIMARY KEY, query text NOT NULL); CREATE TABLE IF NOT EXISTS eggdb_internal.materialized_view_paths (name text PRIMARY KEY, search_path text NOT NULL); CREATE TABLE IF NOT EXISTS eggdb_internal.unpopulated_materialized_views (name text PRIMARY KEY)";

fn not_a_materialized_view(internal: &str) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("\"{}\" is not a materialized view", base_name(internal)),
    )
}

fn materialized_view_named_as(kind: &str, internal: &str) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("\"{}\" is not a {kind}", base_name(internal)),
    )
    .with_hint("Use DROP MATERIALIZED VIEW to remove a materialized view.")
}

/// How PostgreSQL names `action` when it refuses it on a materialized view, or `None` when a
/// materialized view takes it.
fn action_refused_on_view(action: &AlterAction) -> Option<&'static str> {
    Some(match action {
        AlterAction::Accepted
        | AlterAction::OwnerTo(_)
        | AlterAction::RenameColumn { .. }
        | AlterAction::RenameTable(_)
        | AlterAction::SetSchema(_)
        | AlterAction::TableSettings(_) => return None,
        AlterAction::EngineColumnOption { .. } => "ALTER COLUMN ... SET",
        AlterAction::AddColumn { .. } => "ADD COLUMN",
        AlterAction::DropColumn { .. } => "DROP COLUMN",
        AlterAction::SetType { .. } => "ALTER COLUMN ... SET DATA TYPE",
        AlterAction::SetDefault { .. } => "ALTER COLUMN ... SET DEFAULT",
        AlterAction::SetNotNull { not_null: true, .. } => "ALTER COLUMN ... SET NOT NULL",
        AlterAction::SetNotNull { .. } => "ALTER COLUMN ... DROP NOT NULL",
        AlterAction::AddIdentity { .. } => "ALTER COLUMN ... ADD IDENTITY",
        AlterAction::AddConstraint(_) => "ADD CONSTRAINT",
        AlterAction::DropConstraint { .. } => "DROP CONSTRAINT",
        AlterAction::AlterConstraint { .. } => "ALTER CONSTRAINT",
        AlterAction::ValidateConstraint(_) => "VALIDATE CONSTRAINT",
        AlterAction::AttachPartition { .. } => "ATTACH PARTITION",
        AlterAction::DetachPartition(_) => "DETACH PARTITION",
        _ => "ALTER TABLE",
    })
}

impl Session<'_> {
    fn registered_view(&mut self, internal: &str) -> SqlResult<Option<MaterializedView>> {
        self.read(|reader, _| crate::materialized_views::of(reader, internal))
    }

    pub(super) fn materialized_view_query(&mut self, name: &str) -> SqlResult<Option<String>> {
        let internal = self.relation_named(
            &Name {
                text: name.to_owned(),
                position: 0,
            },
            false,
        )?;
        Ok(self.registered_view(&internal)?.map(|view| view.query))
    }

    /// The materialized views that go with what `statement` drops: those its `CASCADE` reaches,
    /// and those in the schemas it drops. A `DROP TABLE` or `DROP VIEW` that names a materialized
    /// view itself is refused.
    pub(super) fn materialized_views_dropped_by(
        &mut self,
        statement: &Statement,
    ) -> SqlResult<Vec<MaterializedView>> {
        let (kind, names, cascade) = match statement {
            Statement::DropTable { names, cascade, .. } => ("table", names, *cascade),
            Statement::DropView { names, cascade, .. } => ("view", names, *cascade),
            Statement::DropSchema {
                names,
                cascade: true,
                ..
            } => return self.materialized_views_of_schemas(names),
            _ => return Ok(Vec::new()),
        };
        if !self.internal_table_exists(REGISTRY)? {
            return Ok(Vec::new());
        }
        let mut dropped = Vec::with_capacity(names.len());
        for name in names {
            let internal = self.relation_named(name, false)?;
            if self.registered_view(&internal)?.is_some() {
                return Err(materialized_view_named_as(kind, &internal).at(name.position));
            }
            dropped.push(internal);
        }
        if !cascade {
            return Ok(Vec::new());
        }
        self.read(|reader, tables| {
            crate::materialized_views::every_dependent(reader, tables, &dropped)
        })
    }

    fn materialized_views_of_schemas(
        &mut self,
        names: &[Name],
    ) -> SqlResult<Vec<MaterializedView>> {
        if !self.internal_table_exists(REGISTRY)? {
            return Ok(Vec::new());
        }
        self.read(|reader, tables| {
            let mut dropped = Vec::new();
            for name in names {
                dropped.extend(crate::schemas::contents(reader, &name.text, usize::MAX)?.relations);
            }
            let mut views = crate::materialized_views::every_dependent(reader, tables, &dropped)?;
            let within = |view: &MaterializedView| {
                names
                    .iter()
                    .any(|name| name.text == schema_of(&view.internal))
            };
            views.extend(
                crate::materialized_views::every(reader)?
                    .into_iter()
                    .filter(within),
            );
            Ok(views)
        })
    }

    /// Runs the `DROP` in `statement` after dropping `views`, which go with it, and all that
    /// keeps them, in one transaction.
    pub(super) fn drop_with_materialized_views(
        &mut self,
        views: &[MaterializedView],
        statement: &mut Statement,
        io: &mut CopyIo<'_, '_>,
    ) -> SqlResult<QueryResult> {
        let mut dropped = QueryResult::command("DROP");
        self.atomically(|session| {
            for view in views {
                session.drop_registered_view(view)?;
            }
            dropped = session.run_statement(statement, io)?;
            Ok(())
        })?;
        let notices = views.iter().map(|view| {
            format!(
                "NOTICE:  drop cascades to materialized view {}",
                display(&view.internal)
            )
        });
        dropped.notices.splice(0..0, notices);
        Ok(dropped)
    }

    fn drop_registered_view(&mut self, view: &MaterializedView) -> SqlResult<()> {
        if !self.relation_exists(&view.internal)? {
            return Ok(());
        }
        self.drop_incremental_triggers(&view.internal)?;
        self.forget_view(&view.key)?;
        self.run_quietly(&format!("DROP TABLE {} CASCADE", sql_name(&view.internal)))
            .map(drop)
    }

    fn forget_view(&mut self, key: &str) -> SqlResult<()> {
        for table in [REGISTRY, PATHS, UNPOPULATED] {
            self.forget_in(table, key)?;
        }
        Ok(())
    }

    fn forget_in(&mut self, registry: &str, key: &str) -> SqlResult<()> {
        if self.internal_table_exists(registry)? {
            self.internal_sql(&format!(
                "DELETE FROM eggdb_internal.{registry} WHERE name = {}",
                sql_string(key)
            ))?;
        }
        Ok(())
    }

    /// Runs `body` with the rights of the role that owns `internal`, so that a superuser who
    /// refreshes a role's view gives its query and the functions in it no more than that role's.
    fn as_the_owner_of(
        &mut self,
        internal: &str,
        body: impl FnOnce(&mut Self) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let caller = Arc::clone(&self.settings);
        let owner = self.read(|reader, _| {
            let owner = crate::roles::owner_of(reader, internal)?;
            owner
                .map(|owner| crate::roles::settings_of_owner(reader, &caller, Some(&owner)))
                .transpose()
        })?;
        let Some(owner) = owner else {
            return body(self);
        };
        Arc::make_mut(&mut self.settings).take_rights_of(&owner);
        let outcome = body(self);
        Arc::make_mut(&mut self.settings).take_rights_of(&caller);
        outcome
    }

    /// Runs `body` with the `search_path` the view registered as `key` was created under, so that
    /// its query's names mean what they meant then.
    fn under_creation_path(
        &mut self,
        key: &str,
        body: impl FnOnce(&mut Self) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let Some(path) =
            self.read(|reader, _| crate::materialized_views::creation_path(reader, key))?
        else {
            return body(self);
        };
        let own = Arc::clone(&self.settings);
        Arc::make_mut(&mut self.settings).set("search_path", Some(&path))?;
        let outcome = body(self);
        self.settings = own;
        outcome
    }

    pub(super) fn materialized_view(
        &mut self,
        command: &MaterializedViewCommand,
        io: &mut CopyIo<'_, '_>,
    ) -> SqlResult<QueryResult> {
        match command {
            MaterializedViewCommand::Create {
                name,
                columns,
                query,
                with_data,
                if_not_exists,
            } => self.create_materialized_view(name, columns, query, *with_data, *if_not_exists),
            MaterializedViewCommand::Refresh { name, with_data } => {
                self.refresh_materialized_view(name, *with_data)
            }
            MaterializedViewCommand::Alter(alter) => self.alter_materialized_view(alter, io),
            MaterializedViewCommand::Drop {
                names,
                if_exists,
                cascade,
            } => self.drop_materialized_views(names, *if_exists, *cascade),
        }
    }

    fn create_materialized_view(
        &mut self,
        name: &Name,
        written: &[Name],
        query: &str,
        with_data: bool,
        if_not_exists: bool,
    ) -> SqlResult<QueryResult> {
        let internal = self.relation_named(name, true)?;
        if self.registered_view(&internal)?.is_some() {
            let shown = base_name(&internal);
            if if_not_exists {
                return Ok(
                    QueryResult::command("CREATE MATERIALIZED VIEW").with_notice(format!(
                        "NOTICE:  relation \"{shown}\" already exists, skipping"
                    )),
                );
            }
            return Err(SqlError::new(
                SqlState::DUPLICATE_TABLE,
                format!("relation \"{shown}\" already exists"),
            ));
        }
        let described = {
            let _describing = describing();
            self.run_quietly(&format!(
                "SELECT * FROM ({query}) AS materialized_definition LIMIT 0"
            ))?
        };
        let output = described
            .into_iter()
            .find_map(|result| result.columns)
            .unwrap_or_default();
        if let Some(extra) = written.get(output.len()) {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                "too many column names were specified",
            )
            .at(extra.position));
        }
        let columns: Vec<String> = output
            .iter()
            .enumerate()
            .map(|(position, column)| {
                let name = written
                    .get(position)
                    .map_or(column.name.as_str(), |name| name.text.as_str());
                let of_type = column
                    .sql_type
                    .map_or_else(|| "text".to_owned(), |sql_type| sql_type.name());
                format!("{} {of_type}", crate::schema::quoted(name))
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
            session.fill_view(&table, &key, query, with_data)
        })?;
        Ok(QueryResult::command("CREATE MATERIALIZED VIEW"))
    }

    fn fill_view(&mut self, table: &str, key: &str, query: &str, with_data: bool) -> SqlResult<()> {
        self.forget_in(UNPOPULATED, key)?;
        if with_data {
            let _maintaining = maintaining(true);
            return self
                .run_quietly(&format!("INSERT INTO {table} {query}"))
                .map(drop);
        }
        self.internal_sql(&format!(
            "INSERT INTO eggdb_internal.{UNPOPULATED} VALUES ({})",
            sql_string(key)
        ))
        .map(drop)
    }

    fn refresh_materialized_view(
        &mut self,
        name: &Name,
        with_data: bool,
    ) -> SqlResult<QueryResult> {
        let internal = self.relation_named(name, false)?;
        let Some(view) = self.registered_view(&internal)? else {
            return Err(not_a_materialized_view(&internal));
        };
        let table = sql_name(&view.internal);
        self.atomically(|session| {
            if !with_data {
                session.internal_sql(CREATE_REGISTRY)?;
            }
            {
                let _maintaining = maintaining(true);
                session.run_quietly(&format!("DELETE FROM {table}"))?;
            }
            session.as_the_owner_of(&view.internal, |session| {
                session.under_creation_path(&view.key, |session| {
                    session.fill_view(&table, &view.key, &view.query, with_data)
                })
            })
        })?;
        Ok(QueryResult::command("REFRESH MATERIALIZED VIEW"))
    }

    fn alter_materialized_view(
        &mut self,
        alter: &AlterTable,
        io: &mut CopyIo<'_, '_>,
    ) -> SqlResult<QueryResult> {
        let mut answer = QueryResult::command("ALTER MATERIALIZED VIEW");
        let internal = self.relation_named(&alter.name, false)?;
        if self.registered_view(&internal)?.is_none() {
            if self.relation_exists(&internal)? {
                return Err(not_a_materialized_view(&internal).at(alter.name.position));
            }
            let missing = format!("relation \"{}\" does not exist", display(&internal));
            if alter.if_exists {
                return Ok(answer.with_notice(format!("NOTICE:  {missing}, skipping")));
            }
            return Err(SqlError::new(SqlState::UNDEFINED_TABLE, missing).at(alter.name.position));
        }
        let mut statement = Statement::AlterTable(alter.clone());
        answer.notices = self.run_statement(&mut statement, io)?.notices;
        Ok(answer)
    }

    /// Refuses the actions of an `ALTER TABLE` or `ALTER MATERIALIZED VIEW` that a materialized
    /// view does not take.
    pub(super) fn check_materialized_view_actions(&mut self, alter: &AlterTable) -> SqlResult<()> {
        let Some(action) = alter.actions.iter().find_map(action_refused_on_view) else {
            return Ok(());
        };
        if self.dialect != Dialect::PostgreSql || !self.internal_table_exists(REGISTRY)? {
            return Ok(());
        }
        let internal = self.relation_named(&alter.name, false)?;
        if self.registered_view(&internal)?.is_none() {
            return Ok(());
        }
        Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!(
                "ALTER action {action} cannot be performed on relation \"{}\"",
                base_name(&internal)
            ),
        )
        .with_detail("This operation is not supported for materialized views.")
        .at(alter.name.position))
    }

    fn drop_materialized_views(
        &mut self,
        names: &[Name],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<QueryResult> {
        let mut answer = QueryResult::command("DROP MATERIALIZED VIEW");
        let mut dropped = Vec::new();
        for name in names {
            let internal = self.relation_named(name, false)?;
            match self.registered_view(&internal)? {
                Some(view) => dropped.push(view),
                None if self.relation_exists(&internal)? => {
                    return Err(not_a_materialized_view(&internal).at(name.position));
                }
                None => {
                    let missing = format!(
                        "materialized view \"{}\" does not exist",
                        display(&internal)
                    );
                    if !if_exists {
                        return Err(
                            SqlError::new(SqlState::UNDEFINED_TABLE, missing).at(name.position)
                        );
                    }
                    answer = answer.with_notice(format!("NOTICE:  {missing}, skipping"));
                }
            }
        }
        let named: Vec<String> = dropped.iter().map(|view| view.internal.clone()).collect();
        if !cascade {
            self.read(|reader, tables| {
                named.iter().try_for_each(|view| {
                    match crate::views::first_dependent_except(reader, tables, view, &named)? {
                        Some(dependent) => Err(crate::views::dependent_objects_error(
                            "materialized view",
                            view,
                            &dependent,
                        )),
                        None => Ok(()),
                    }
                })
            })?;
        }
        let reached = self.read(|reader, tables| {
            crate::materialized_views::every_dependent(reader, tables, &named)
        })?;
        self.atomically(|session| {
            reached
                .iter()
                .chain(&dropped)
                .try_for_each(|view| session.drop_registered_view(view))
        })?;
        for view in &reached {
            answer = answer.with_notice(format!(
                "NOTICE:  drop cascades to materialized view {}",
                display(&view.internal)
            ));
        }
        Ok(answer)
    }
}
