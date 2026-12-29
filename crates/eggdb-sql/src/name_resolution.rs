use crate::OutputColumn;
use crate::ast::{
    AlterAction, AlterTable, ConflictResolution, ConstraintKind, CreateTable, Delete, DerivedTable,
    Expr, ExprKind, FromClause, GeneratedTable, Insert, InsertSource, InsertValue, JoinCondition,
    JoinedTables, MergeStatement, Name, OnDuplicate, Query, RowSecurityConditions, Select,
    SelectItem, SetExpr, Statement, TableReference, TargetRowSecurity, Update,
};
use crate::column_privileges::{ColumnScopes, ScopeItem};
use crate::dialect::Dialect;
use crate::encoding::ViewDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::children_mut;
use crate::execute::{Relation, TableCache};
use crate::lexer::tokenize_in;
use crate::parser::{Nesting, Parameters, Parser};
use crate::schemas::{self, DEFAULT_SCHEMA, base_name, display, is_qualified};
use crate::settings::Settings;
use crate::store::KeyValueRead;
use std::collections::HashSet;
use std::sync::Arc;

const MAX_QUERY_NESTING: usize = 32;
const MAX_NESTING: usize = 64;
const MAX_QUERIES: usize = 1024;
const MAX_VIEW_TEXT_PER_STATEMENT: usize = 64 << 20;

#[derive(Debug, Default)]
pub(crate) struct Resolution {
    pub(crate) references: Vec<String>,
    pub(crate) expanded: Vec<String>,
    recorded: Option<HashSet<String>>,
    seen_expanded: Option<HashSet<String>>,
}

pub(crate) struct Resolver<'a> {
    reader: &'a dyn KeyValueRead,
    tables: &'a mut TableCache,
    settings: Option<&'a Settings>,
    walk_expressions: bool,
    selects: usize,
    view_bytes: usize,
    depth: usize,
    levels: usize,
    recorded_at: Option<usize>,
    stack: Vec<String>,
    invoker_views: Vec<String>,
    view_owners: Vec<Option<Box<Settings>>>,
    /// The columns the innermost query or write names; `None` when it may use any.
    used_columns: Option<HashSet<String>>,
    base_path: Arc<[String]>,
    view_paths: Vec<Arc<[String]>>,
    resolution: Resolution,
    target_privilege: Option<crate::roles::Privilege>,
    columns: ColumnScopes,
    joined_items: Vec<ScopeItem>,
    system_columns_named: bool,
}

fn nested_too_deep(position: usize) -> SqlError {
    SqlError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded")
        .with_hint(format!(
            "The statement and the views it uses nest queries more than {MAX_QUERY_NESTING} levels deep."
        ))
        .at(position)
}

fn too_many_queries(position: usize) -> SqlError {
    SqlError::new(
        SqlState::STATEMENT_TOO_COMPLEX,
        format!("a statement can hold at most {MAX_QUERIES} SELECTs, counting those of its views"),
    )
    .at(position)
}

pub(crate) fn check_view_text(text: &str, dialect: Dialect, settings: &Settings) -> SqlResult<()> {
    let tokens = tokenize_in(text, dialect)?;
    let mut parser = Parser::new(text, &tokens)
        .with_context(Parameters::Absent, settings)
        .in_dialect(dialect);
    parser.view_query().map(|_| ())
}

pub(crate) fn parse_view(
    view: &ViewDefinition,
    settings: Option<&Settings>,
    start: Nesting,
) -> SqlResult<(Query, usize)> {
    let damaged = || crate::encoding::corrupt("view definition");
    let tokens = tokenize_in(&view.query, view.dialect).map_err(|_| damaged())?;
    let defaults;
    let settings = match settings {
        Some(settings) => settings,
        None => {
            defaults = Settings::default();
            &defaults
        }
    };
    let mut parser = Parser::new(&view.query, &tokens)
        .with_context(Parameters::Absent, settings)
        .in_dialect(view.dialect)
        .nested_at(start);
    match parser.view_query() {
        Ok(found) => Ok(found),
        Err(error) if error.state() == SqlState::STATEMENT_TOO_COMPLEX => Err(error),
        Err(_) => Err(damaged()),
    }
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(
        reader: &'a dyn KeyValueRead,
        tables: &'a mut TableCache,
        settings: Option<&'a Settings>,
        walk_expressions: bool,
    ) -> SqlResult<Self> {
        let path = schemas::shared_relation_path(reader)?;
        Ok(Self {
            reader,
            tables,
            settings,
            walk_expressions,
            selects: 0,
            view_bytes: 0,
            depth: 0,
            levels: 0,
            recorded_at: None,
            stack: Vec::new(),
            invoker_views: Vec::new(),
            view_owners: Vec::new(),
            used_columns: None,
            base_path: path,
            view_paths: Vec::new(),
            resolution: Resolution::default(),
            target_privilege: None,
            columns: ColumnScopes::default(),
            joined_items: Vec::new(),
            system_columns_named: false,
        })
    }

    fn with_path(mut self, path: Vec<String>) -> SqlResult<Self> {
        let mut existing = Vec::with_capacity(path.len());
        for schema in path {
            if schemas::schema_exists(self.reader, &schema)? {
                existing.push(schema);
            }
        }
        self.base_path = existing.into();
        Ok(self)
    }

    fn resolve_name(&self, name: &str) -> SqlResult<String> {
        Ok(self.resolved_name(name)?.unwrap_or_else(|| name.to_owned()))
    }

    fn resolved_name(&self, name: &str) -> SqlResult<Option<String>> {
        if crate::constraints::current_dialect() == crate::dialect::Dialect::Oracle
            && !crate::temp_tables::is_temp_table(name)
            && let Some(target) = crate::synonyms::resolved(self.reader, name)?
        {
            return Ok(Some(target));
        }
        if is_qualified(name) {
            let plain = schemas::normalized(name);
            return Ok((plain.len() != name.len()).then(|| plain.to_owned()));
        }
        if crate::temp_tables::is_temp_table(name) {
            return Ok(None);
        }
        let temporary_has_its_place = self
            .base_path
            .iter()
            .any(|schema| schema == crate::temporary::SCHEMA);
        if self.view_paths.is_empty() && crate::temporary::active() && !temporary_has_its_place {
            let temporary = crate::temporary::internal_name(name);
            if self
                .reader
                .get(&crate::encoding::table_key(&temporary))?
                .is_some()
                || self
                    .reader
                    .get(&crate::encoding::sequence_key(&temporary))?
                    .is_some()
            {
                return Ok(Some(temporary));
            }
        }
        let path: &[String] = self.view_paths.last().unwrap_or(&self.base_path);
        if schemas::is_default_path(path) {
            return Ok(None);
        }
        for schema in path {
            let candidate = schemas::qualified(schema, name);
            if self
                .reader
                .get(&crate::encoding::table_key(&candidate))?
                .is_some()
                || self
                    .reader
                    .get(&crate::encoding::sequence_key(&candidate))?
                    .is_some()
            {
                return Ok((candidate != name).then_some(candidate));
            }
        }
        if path.iter().any(|schema| schema == DEFAULT_SCHEMA) {
            Ok(None)
        } else {
            Ok(Some(schemas::unreachable_name(name)))
        }
    }

    pub(crate) fn names(&mut self, names: &mut [Name]) -> SqlResult<()> {
        for name in names {
            crate::pg_catalog::refuse_catalog_change(self.reader, name)?;
            name.text = self.resolve_name(&name.text)?;
        }
        Ok(())
    }

    pub(crate) fn name(&mut self, name: &mut Name) -> SqlResult<()> {
        name.text = self.resolve_name(&name.text)?;
        Ok(())
    }

    pub(crate) fn target(&mut self, reference: &mut TableReference) -> SqlResult<()> {
        self.resolve_target(reference)?;
        if let Some(privilege) = self.target_privilege {
            self.check_privilege(&reference.name.text, privilege)?;
            self.check_new_rows(&reference.name.text, privilege)?;
        }
        Ok(())
    }

    fn resolve_target(&mut self, reference: &mut TableReference) -> SqlResult<()> {
        if let Some(relation) =
            crate::pg_catalog::catalog_reference(self.reader, &reference.name.text)?
        {
            return Err(crate::pg_catalog::read_only(relation.name()).at(reference.name.position));
        }
        let resolved = self.resolve_name(&reference.name.text)?;
        if (is_qualified(&reference.name.text) || crate::temporary::is_temporary_name(&resolved))
            && reference.alias.is_none()
        {
            reference.alias = Some(base_name(&resolved).to_owned());
        }
        reference.name.text = resolved;
        Ok(())
    }

    fn check_written_columns(
        &self,
        table: &str,
        privilege: crate::roles::Privilege,
        written: &[String],
    ) -> SqlResult<()> {
        match self.checked_settings() {
            Some(settings) => crate::roles::check_columns(
                self.reader,
                settings,
                table,
                privilege,
                written.iter().map(String::as_str),
            ),
            _ => Ok(()),
        }
    }

    /// Checks the tables under a `security_invoker` view the statement changes, as if it named
    /// them itself, and tells the last one, whose policies the statement must meet.
    fn check_invoker_tables(
        &mut self,
        target: &TableReference,
        privilege: crate::roles::Privilege,
        written: &[String],
        read: &crate::updatable_views::ColumnsRead,
    ) -> SqlResult<Option<String>> {
        if self.settings.is_none() || self.target_privilege.is_none() {
            return Ok(None);
        }
        let event = match privilege {
            crate::roles::Privilege::Insert => crate::triggers::TriggerEvent::Insert,
            crate::roles::Privilege::Update => crate::triggers::TriggerEvent::Update,
            _ => crate::triggers::TriggerEvent::Delete,
        };
        let used = crate::updatable_views::tables_used_under_views(
            self.reader,
            self.tables,
            target,
            event,
            written,
            read,
        )?;
        let base = used
            .last()
            .filter(|used| used.owner.is_none())
            .map(|used| used.table.clone());
        for used in used {
            if let Some(owner) = &used.owner {
                self.check_owner_changes(owner, &used, privilege)?;
                continue;
            }
            if event == crate::triggers::TriggerEvent::Delete {
                self.check_privilege(&used.table, privilege)?;
            } else {
                self.check_written_columns(&used.table, privilege, &used.written)?;
            }
            if !used.read.is_empty() {
                self.check_written_columns(
                    &used.table,
                    crate::roles::Privilege::Select,
                    &used.read,
                )?;
            }
        }
        Ok(base)
    }

    /// Checks what a statement changes and reads under a view against the privileges of the role
    /// that owns the view.
    fn check_owner_changes(
        &self,
        owner: &str,
        used: &crate::updatable_views::UsedUnderView,
        privilege: crate::roles::Privilege,
    ) -> SqlResult<()> {
        let Some(settings) = self.settings else {
            return Ok(());
        };
        let settings = crate::roles::settings_of_owner(self.reader, settings, Some(owner))?;
        if privilege == crate::roles::Privilege::Delete {
            crate::roles::check_table(self.reader, &settings, &used.table, privilege)?;
        } else {
            crate::roles::check_columns(
                self.reader,
                &settings,
                &used.table,
                privilege,
                used.written.iter().map(String::as_str),
            )?;
        }
        if used.read.is_empty() {
            return Ok(());
        }
        crate::roles::check_columns(
            self.reader,
            &settings,
            &used.table,
            crate::roles::Privilege::Select,
            used.read.iter().map(String::as_str),
        )
    }

    fn open_target_scope(&mut self, reference: &TableReference) -> SqlResult<()> {
        self.columns.open();
        if !self.checks_columns() {
            return Ok(());
        }
        let table = reference.name.text.clone();
        let Some(relation) = self.tables.relation(self.reader, &table)? else {
            return Ok(());
        };
        let label = reference
            .alias
            .clone()
            .unwrap_or_else(|| base_name(&table).to_owned());
        let item = match self.readable_item(label.clone(), &table, &relation) {
            Ok(item) => item,
            Err(error) if error.state() == SqlState::INSUFFICIENT_PRIVILEGE => {
                let columns =
                    crate::roles::relation_columns(self.reader, &table)?.unwrap_or_default();
                ScopeItem::relation(label, table, columns.clone(), columns)
            }
            Err(error) => return Err(error),
        };
        for version in [
            crate::row_versions::OLD_LABEL,
            crate::row_versions::NEW_LABEL,
            crate::row_versions::EXCLUDED_LABEL,
        ] {
            self.columns.add(item.relabelled(version));
        }
        self.columns.add(item);
        Ok(())
    }

    /// Checks that the session may read what `returning` names of the row before and after the
    /// change, which the joined tables do not list.
    fn check_version_reads(
        &mut self,
        reference: &TableReference,
        returning: &Option<Vec<SelectItem>>,
    ) -> SqlResult<()> {
        if !self.checks_columns() || !crate::row_versions::mentions_versions(returning.as_deref()) {
            return Ok(());
        }
        self.open_target_scope(reference)?;
        let checked = self.version_reads_allowed(returning);
        self.columns.close();
        checked
    }

    fn version_reads_allowed(&self, returning: &Option<Vec<SelectItem>>) -> SqlResult<()> {
        let mut checked = Ok(());
        for item in returning.iter().flatten() {
            match item {
                SelectItem::Wildcard {
                    qualifier: Some(qualifier),
                    ..
                } if crate::row_versions::is_version(qualifier) => {
                    self.columns.check_wildcard(Some(qualifier), true)?;
                }
                SelectItem::Wildcard { .. } => {}
                SelectItem::Expr { expr, .. } => crate::expression_walk::visit(expr, &mut |part| {
                    if checked.is_ok()
                        && let ExprKind::Column {
                            qualifier: Some(qualifier),
                            name,
                        } = &part.kind
                        && crate::row_versions::is_version(qualifier)
                    {
                        checked = self.columns.check_column(Some(qualifier), name);
                    }
                }),
            }
        }
        checked
    }

    /// Tells assignments to a part of a column, as in `SET a[1] = 5`, the column's type.
    fn give_part_types(&mut self, table: &str, parts: Vec<(&str, &mut Expr)>) -> SqlResult<()> {
        if parts.is_empty() {
            return Ok(());
        }
        let relation = self.tables.relation(self.reader, table)?;
        crate::assigned_parts::give_types(parts, &|name| match &relation {
            Some(Relation::Table(table)) => {
                let index = table.column_index(name)?;
                table.columns.get(index).map(|column| column.sql_type)
            }
            Some(Relation::View(view)) => {
                let column = view.columns.iter().find(|column| column.name == name)?;
                column.sql_type
            }
            None => None,
        });
        Ok(())
    }

    fn walk_in_target_scope(
        &mut self,
        reference: &TableReference,
        returning: &mut Option<Vec<SelectItem>>,
        exprs: Vec<&mut Expr>,
        read_columns: &[Name],
    ) -> SqlResult<()> {
        self.open_target_scope(reference)?;
        let walked = self.walk_target_reads(returning, exprs, read_columns);
        self.columns.close();
        walked
    }

    fn walk_target_reads(
        &mut self,
        returning: &mut Option<Vec<SelectItem>>,
        exprs: Vec<&mut Expr>,
        read_columns: &[Name],
    ) -> SqlResult<()> {
        let checks_columns = self.columns.has_unreadable();
        if checks_columns {
            for column in read_columns {
                self.columns.check_column(None, &column.text)?;
            }
            for item in returning.iter().flatten() {
                if let SelectItem::Wildcard { qualifier, .. } = item {
                    self.columns.check_wildcard(qualifier.as_deref(), true)?;
                }
            }
        }
        if !self.walk_expressions && !checks_columns {
            return Ok(());
        }
        let mut ctes = Vec::new();
        for expr in exprs.into_iter().chain(returning_exprs(returning)) {
            self.walk_expr(expr, &mut ctes)?;
        }
        Ok(())
    }

    fn walk_policy_expr(&mut self, expr: &mut Expr) -> SqlResult<()> {
        let walk_expressions = std::mem::replace(&mut self.walk_expressions, true);
        let outer_columns = self.columns.suspend();
        let mut ctes = Vec::new();
        let walked = self.walk_expr(expr, &mut ctes);
        self.columns.resume(outer_columns);
        self.walk_expressions = walk_expressions;
        walked
    }

    fn restrict_to_policies(
        &mut self,
        table: &str,
        commands: &[crate::row_security::PolicyCommand],
        filter: &mut Option<Expr>,
    ) -> SqlResult<()> {
        for command in commands {
            if let Some(mut condition) = self.row_security_filter(table, *command)? {
                self.walk_policy_expr(&mut condition)?;
                *filter = Some(crate::row_security::restricted(filter.take(), condition));
            }
        }
        Ok(())
    }

    /// What the role's policies ask of the rows a statement writes to `table`: with `reads_rows`,
    /// also that the role may see them.
    fn new_row_check(
        &mut self,
        table: &str,
        command: crate::row_security::PolicyCommand,
        reads_rows: bool,
    ) -> SqlResult<Option<Expr>> {
        let Some(settings) = self.settings else {
            return Ok(None);
        };
        if self.target_privilege.is_none() || !self.stack.is_empty() {
            return Ok(None);
        }
        let Some(text) = crate::row_security::new_row_condition(
            self.reader,
            settings,
            table,
            command,
            reads_rows,
            self.used_columns.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let mut check = crate::row_security::condition_expression(&text, settings)?;
        self.walk_policy_expr(&mut check)?;
        Ok(Some(check))
    }

    fn add_new_row_check(
        &mut self,
        table: &str,
        command: crate::row_security::PolicyCommand,
        reads_rows: bool,
        returning: &mut Option<Vec<SelectItem>>,
    ) -> SqlResult<()> {
        if let Some(check) = self.new_row_check(table, command, reads_rows)? {
            crate::row_security::append_new_row_check(returning, check);
        }
        Ok(())
    }

    /// What the role's policies on `table` ask of the rows a statement on a view over it changes
    /// and leaves.
    fn security_under_view(
        &mut self,
        table: &str,
        command: crate::row_security::PolicyCommand,
        reads_rows: bool,
    ) -> SqlResult<Option<Box<RowSecurityConditions>>> {
        let mut conditions = RowSecurityConditions::default();
        self.restrict_to_policies(table, &[command], &mut conditions.visible)?;
        if reads_rows {
            let select = crate::row_security::PolicyCommand::Select;
            self.restrict_to_policies(table, &[select], &mut conditions.visible)?;
        }
        if command == crate::row_security::PolicyCommand::Update {
            conditions.updated = self.new_row_check(table, command, reads_rows)?;
        }
        Ok((conditions != RowSecurityConditions::default()).then(|| Box::new(conditions)))
    }

    /// What the role's policies on `table` ask of the rows an `INSERT` proposes and, when it
    /// updates the ones in its way, of those before and after.
    fn security_of_insert(
        &mut self,
        table: &str,
        updates: bool,
        returns_rows: bool,
    ) -> SqlResult<Option<Box<RowSecurityConditions>>> {
        use crate::row_security::PolicyCommand;
        let mut conditions = RowSecurityConditions {
            inserted: self.new_row_check(table, PolicyCommand::Insert, updates || returns_rows)?,
            ..RowSecurityConditions::default()
        };
        if updates {
            let commands = [PolicyCommand::Update, PolicyCommand::Select];
            self.restrict_to_policies(table, &commands, &mut conditions.updatable)?;
            conditions.updated = self.new_row_check(table, PolicyCommand::Update, true)?;
        }
        Ok((conditions != RowSecurityConditions::default()).then(|| Box::new(conditions)))
    }

    fn merge_row_security(
        &mut self,
        table: &str,
        returns_rows: bool,
        checks_new_rows: bool,
    ) -> SqlResult<Option<crate::ast::RowSecurityConditions>> {
        use crate::row_security::PolicyCommand;
        let mut found = crate::ast::RowSecurityConditions {
            visible: self.row_security_filter(table, PolicyCommand::Select)?,
            updatable: self.row_security_filter(table, PolicyCommand::Update)?,
            deletable: self.row_security_filter(table, PolicyCommand::Delete)?,
            updated: None,
            inserted: None,
            checked_by_view: None,
        };
        if checks_new_rows
            && self.stack.is_empty()
            && let Some(settings) = self.settings
        {
            let condition = |command, returns_rows| {
                crate::row_security::new_row_condition(
                    self.reader,
                    settings,
                    table,
                    command,
                    returns_rows,
                    self.used_columns.as_ref(),
                )?
                .map(|text| crate::row_security::condition_expression(&text, settings))
                .transpose()
            };
            found.updated = condition(PolicyCommand::Update, true)?;
            found.inserted = condition(PolicyCommand::Insert, returns_rows)?;
        }
        let mut limited = false;
        for condition in [
            &mut found.visible,
            &mut found.updatable,
            &mut found.deletable,
            &mut found.updated,
            &mut found.inserted,
        ]
        .into_iter()
        .flatten()
        {
            limited = true;
            self.walk_policy_expr(condition)?;
        }
        Ok(limited.then_some(found))
    }

    fn check_conflict_action(&self, table: &str, action: &OnDuplicate) -> SqlResult<()> {
        if self.target_privilege.is_none() {
            return Ok(());
        }
        match action {
            OnDuplicate::Update(assignments, _) => {
                let written: Vec<String> = assignments
                    .iter()
                    .map(|(name, _)| name.text.clone())
                    .collect();
                self.check_written_columns(table, crate::roles::Privilege::Update, &written)
            }
            OnDuplicate::Replace => self.check_replacing_deletes(table, "REPLACE"),
            OnDuplicate::Fail | OnDuplicate::Ignore => Ok(()),
        }
    }

    fn check_replacing_deletes(&self, table: &str, form: &str) -> SqlResult<()> {
        self.check_privilege(table, crate::roles::Privilege::Delete)?;
        self.refuse_under_row_security(table, crate::row_security::PolicyCommand::Delete, form)
    }

    fn refuse_under_row_security(
        &self,
        table: &str,
        command: crate::row_security::PolicyCommand,
        form: &str,
    ) -> SqlResult<()> {
        if self.row_security_filter(table, command)?.is_some() {
            return Err(SqlError::not_supported(format!(
                "{form} on a table with row-level security for this role"
            )));
        }
        Ok(())
    }

    fn check_new_rows(&self, table: &str, privilege: crate::roles::Privilege) -> SqlResult<()> {
        let command = match privilege {
            crate::roles::Privilege::Insert => crate::row_security::PolicyCommand::Insert,
            crate::roles::Privilege::Update => crate::row_security::PolicyCommand::Update,
            _ => return Ok(()),
        };
        match self.settings {
            Some(settings) if self.acts_as_caller() => {
                crate::row_security::check_new_rows(self.reader, settings, table, command)
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn row_security_filter(
        &self,
        table: &str,
        command: crate::row_security::PolicyCommand,
    ) -> SqlResult<Option<Expr>> {
        let Some(settings) = self.settings else {
            return Ok(None);
        };
        let used = self.used_columns.as_ref();
        crate::row_security::visible_table(self.reader, settings, table, command, used)?
            .map(|visible| crate::row_security::condition_expression(&visible.rows, settings))
            .transpose()
    }

    fn row_security_view(
        &mut self,
        reference: &mut TableReference,
        table: &crate::encoding::TableDefinition,
    ) -> SqlResult<bool> {
        let Some(settings) = self.settings else {
            return Ok(false);
        };
        if self.stack.contains(&table.name) {
            return Ok(false);
        }
        let Some(visible) = crate::row_security::visible_table(
            self.reader,
            settings,
            &table.name,
            crate::row_security::PolicyCommand::Select,
            self.used_columns.as_ref(),
        )?
        else {
            return Ok(false);
        };
        let text = &visible.rows;
        let selected = match visible.hidden.is_empty() {
            true => "*".to_owned(),
            false => table
                .columns
                .iter()
                .map(|column| {
                    let name = crate::schema::quoted(&column.name);
                    let hidden = visible
                        .hidden
                        .iter()
                        .find(|(hidden, _)| *hidden == column.name);
                    match hidden {
                        Some((_, shows)) => {
                            format!("CASE WHEN {shows} THEN {name} END AS {name}")
                        }
                        None => name,
                    }
                })
                .collect::<Vec<_>>()
                .join(", "),
        };
        let shown: Vec<String> = display(&table.name)
            .split('.')
            .map(crate::schema::quoted)
            .collect();
        let view = crate::encoding::ViewDefinition {
            name: table.name.clone(),
            dialect: Dialect::PostgreSql,
            query: format!(
                "SELECT {selected} FROM {}{} WHERE {text}",
                if reference.only { "ONLY " } else { "" },
                shown.join(".")
            ),
            columns: table
                .columns
                .iter()
                .map(|column| crate::encoding::ViewColumn {
                    name: column.name.clone(),
                    sql_type: Some(column.sql_type),
                    source: String::new(),
                })
                .collect(),
            search_path: vec!["public".to_owned()],
            references: vec![table.name.clone()],
            expands_wildcard: false,
            has_column_list: false,
            check_option: None,
            columns_narrowed: false,
            security_barrier: true,
            security_invoker: false,
            column_defaults: Vec::new(),
        };
        self.expand(reference, Arc::new(view))?;
        Ok(true)
    }

    fn check_privilege(&self, table: &str, privilege: crate::roles::Privilege) -> SqlResult<()> {
        match self.checked_settings() {
            Some(settings) => crate::roles::check_table(self.reader, settings, table, privilege),
            _ => Ok(()),
        }
    }

    pub(crate) fn query(&mut self, query: &mut Query) -> SqlResult<()> {
        let mut ctes = Vec::new();
        self.walk_query(query, &mut ctes)
    }

    pub(crate) fn select(&mut self, select: &mut Select) -> SqlResult<()> {
        let mut ctes = Vec::new();
        self.walk_select(select, &mut ctes)
    }

    pub(crate) fn expressions<'e>(
        &mut self,
        exprs: impl IntoIterator<Item = &'e mut Expr>,
    ) -> SqlResult<()> {
        if !self.walk_expressions {
            return Ok(());
        }
        let mut ctes = Vec::new();
        for expr in exprs {
            self.walk_expr(expr, &mut ctes)?;
        }
        Ok(())
    }

    fn enter(&mut self, position: usize) -> SqlResult<()> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return Err(nested_too_deep(position));
        }
        Ok(())
    }

    fn nested_query(
        &mut self,
        query: &mut Query,
        ctes: &mut Vec<String>,
        position: usize,
    ) -> SqlResult<()> {
        self.depth += 1;
        self.levels += 1;
        let walked = if self.depth > MAX_NESTING || self.levels > MAX_QUERY_NESTING {
            Err(nested_too_deep(position))
        } else {
            self.walk_query(query, ctes)
        };
        self.depth -= 1;
        self.levels -= 1;
        walked
    }

    fn walk_query(&mut self, query: &mut Query, ctes: &mut Vec<String>) -> SqlResult<()> {
        let base = ctes.len();
        for table in &mut query.with {
            ctes.push(table.name.text.clone());
            self.nested_query(&mut table.query, ctes, table.name.position)?;
        }
        let Query {
            body,
            order_by,
            limit,
            offset,
            ..
        } = query;
        let ordered_with_body = if let SetExpr::Select(select) = &mut *body {
            self.walk_select_ordered(select, ctes, order_by)?;
            self.order_mysql_enums(select, order_by)?;
            true
        } else {
            let mut bodies: Vec<&mut SetExpr> = vec![body];
            while let Some(body) = bodies.pop() {
                match body {
                    SetExpr::Select(select) => self.walk_select(select, ctes)?,
                    SetExpr::Operation(operation) => {
                        bodies.push(&mut operation.right);
                        bodies.push(&mut operation.left);
                    }
                    SetExpr::Query(inner) => {
                        let position = inner.position;
                        self.nested_query(inner, ctes, position)?;
                    }
                }
            }
            false
        };
        if self.walk_expressions || self.columns.has_unreadable() {
            if !ordered_with_body {
                for item in order_by.iter_mut() {
                    self.walk_expr(&mut item.expr, ctes)?;
                }
            }
            for expr in limit.iter_mut().chain(offset.iter_mut()) {
                self.walk_expr(expr, ctes)?;
            }
        }
        ctes.truncate(base);
        Ok(())
    }

    fn order_mysql_enums(
        &mut self,
        select: &Select,
        order_by: &mut [crate::ast::OrderItem],
    ) -> SqlResult<()> {
        if order_by.is_empty() || crate::constraints::current_dialect() != crate::Dialect::MySql {
            return Ok(());
        }
        let Some(from) = &select.from else {
            return Ok(());
        };
        let first = &from.first;
        if !from.joins.is_empty() || first.derived.is_some() || first.generated.is_some() {
            return Ok(());
        }
        let Some(Relation::Table(table)) = self.tables.relation(self.reader, &first.name.text)?
        else {
            return Ok(());
        };
        let own_name = crate::schemas::base_name(&table.name);
        for item in order_by.iter_mut() {
            let ExprKind::Column { qualifier, name } = &item.expr.kind else {
                continue;
            };
            let named_here = qualifier.as_deref().is_none_or(|written| {
                Some(written) == first.alias.as_deref() || written == own_name
            });
            let Some(members) = named_here.then(|| enum_members(&table, name)).flatten() else {
                continue;
            };
            let position = item.expr.position;
            let column = item.expr.clone();
            item.expr = Expr {
                kind: ExprKind::Function {
                    name: crate::mysql_set::ENUM_POSITION_FUNCTION.to_owned(),
                    arguments: std::iter::once(column)
                        .chain(members.into_iter().map(|member| Expr {
                            kind: ExprKind::Literal(crate::ast::Literal::String(member)),
                            position,
                        }))
                        .collect(),
                },
                position,
            };
        }
        Ok(())
    }

    fn walk_select(&mut self, select: &mut Select, ctes: &mut Vec<String>) -> SqlResult<()> {
        self.walk_select_ordered(select, ctes, &mut [])
    }

    fn walk_select_ordered(
        &mut self,
        select: &mut Select,
        ctes: &mut Vec<String>,
        query_order: &mut [crate::ast::OrderItem],
    ) -> SqlResult<()> {
        self.columns.open();
        let walked = self.walk_select_scoped(select, ctes, query_order);
        let items = self.columns.close();
        if crate::join_groups::is_group_select(select) {
            self.joined_items = items;
        }
        walked
    }

    fn walk_select_scoped(
        &mut self,
        select: &mut Select,
        ctes: &mut Vec<String>,
        query_order: &mut [crate::ast::OrderItem],
    ) -> SqlResult<()> {
        self.selects += 1;
        if self.selects > MAX_QUERIES {
            return Err(too_many_queries(0));
        }
        let outer_used = std::mem::replace(
            &mut self.used_columns,
            match self.checks_policies() {
                true => crate::row_security::columns_used_by(select, query_order),
                false => None,
            },
        );
        let walked = self.walk_select_parts(select, ctes, query_order);
        self.used_columns = outer_used;
        walked
    }

    fn checks_policies(&self) -> bool {
        self.settings
            .is_some_and(|settings| settings.checked_role.is_some())
    }

    fn walk_select_parts(
        &mut self,
        select: &mut Select,
        ctes: &mut Vec<String>,
        query_order: &mut [crate::ast::OrderItem],
    ) -> SqlResult<()> {
        {
            let named = matches!(
                crate::constraints::current_dialect(),
                Dialect::PostgreSql | Dialect::Oracle | Dialect::Sqlite
            ) && (crate::system_columns::named_in(select, query_order)
                || self.system_columns_named && crate::join_groups::is_group_select(select));
            let outer = std::mem::replace(&mut self.system_columns_named, named);
            let walked = self.walk_from(select, ctes);
            self.system_columns_named = outer;
            walked?;
        }
        let checks_columns = self.columns.has_unreadable();
        if !self.walk_expressions && !checks_columns {
            return Ok(());
        }
        if checks_columns {
            self.check_select_columns(select)?;
        }
        for item in &mut select.items {
            if let SelectItem::Expr { expr, .. } = item {
                self.walk_expr(expr, ctes)?;
            }
        }
        for item in query_order.iter_mut() {
            self.walk_expr(&mut item.expr, ctes)?;
        }
        let mut others: Vec<&mut Expr> = select.filter.iter_mut().collect();
        others.extend(select.group_by.iter_mut());
        others.extend(select.having.iter_mut());
        others.extend(select.distinct_on.iter_mut());
        others.extend(select.order_by.iter_mut().map(|item| &mut item.expr));
        others.extend(select.limit.iter_mut());
        others.extend(select.offset.iter_mut());
        if let Some(from) = &mut select.from {
            for join in &mut from.joins {
                if let JoinCondition::On(expr) = &mut join.condition {
                    others.push(expr);
                }
            }
        }
        for expr in others {
            self.walk_expr(expr, ctes)?;
        }
        Ok(())
    }

    fn walk_from(&mut self, select: &mut Select, ctes: &mut Vec<String>) -> SqlResult<()> {
        let Select { from, filter, .. } = select;
        if let Some(from) = from {
            let filter = filter.as_ref();
            self.walk_reference(&mut from.first, ctes, filter)?;
            for join in &mut from.joins {
                self.walk_reference(&mut join.table, ctes, filter)?;
            }
        }
        Ok(())
    }

    fn walk_expr(&mut self, expr: &mut Expr, ctes: &mut Vec<String>) -> SqlResult<()> {
        self.enter(expr.position)?;
        let walked = self.walk_expr_inner(expr, ctes);
        self.depth -= 1;
        walked
    }

    fn check_select_columns(&self, select: &Select) -> SqlResult<()> {
        if !crate::join_groups::is_group_select(select) {
            for item in &select.items {
                if let SelectItem::Wildcard { qualifier, .. } = item {
                    self.columns.check_wildcard(qualifier.as_deref(), true)?;
                }
            }
        }
        if let Some(from) = &select.from {
            for (at, join) in from.joins.iter().enumerate() {
                match &join.condition {
                    JoinCondition::Using { names, .. } => self.columns.check_using(names)?,
                    JoinCondition::Natural => self.columns.check_natural(at + 1)?,
                    JoinCondition::On(_) | JoinCondition::Always => {}
                }
            }
        }
        Ok(())
    }

    fn walk_expr_inner(&mut self, expr: &mut Expr, ctes: &mut Vec<String>) -> SqlResult<()> {
        if let ExprKind::Function { name, arguments } = &mut expr.kind
            && crate::sql_json::SCALAR_POPULATE.contains(&name.as_str())
            && let Some(base) = arguments.first_mut()
        {
            self.fill_row_type_marker(base)?;
        }
        match &mut expr.kind {
            ExprKind::Column { qualifier, name } => {
                self.columns.check_column(qualifier.as_deref(), name)
            }
            ExprKind::Subquery(subquery) => {
                if let Some(operand) = subquery.test.operand_mut() {
                    self.walk_expr(operand, ctes)?;
                }
                let position = subquery.query.position;
                self.nested_query(&mut subquery.query, ctes, position)
            }
            ExprKind::SessionValue { name, value } if *name == "current_schema" => {
                *value = schemas::current_schema(self.reader)?.unwrap_or_default();
                Ok(())
            }
            ExprKind::SessionValue { name, value } if *name == "current_schemas" => {
                *value = schemas::current_schemas(self.reader, value == "true")?;
                Ok(())
            }
            _ => {
                for child in children_mut(expr) {
                    self.walk_expr(child, ctes)?;
                }
                Ok(())
            }
        }
    }

    fn fill_row_type_marker(&mut self, base: &mut Expr) -> SqlResult<()> {
        let ExprKind::Function { name, arguments } = &mut base.kind else {
            return Ok(());
        };
        if name.as_str() != crate::sql_json::ROW_TYPE || arguments.len() != 1 {
            return Ok(());
        }
        let ExprKind::Literal(crate::ast::Literal::String(table)) = &arguments[0].kind else {
            return Ok(());
        };
        let position = arguments[0].position;
        let resolved = self.resolve_name(table)?;
        let columns: Vec<(String, crate::types::SqlType)> =
            match self.tables.relation(self.reader, &resolved)? {
                Some(Relation::Table(definition)) => definition
                    .columns
                    .iter()
                    .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
                    .map(|column| (column.name.clone(), column.sql_type))
                    .collect(),
                Some(Relation::View(view)) => view
                    .columns
                    .iter()
                    .map(|column| {
                        (
                            column.name.clone(),
                            column.sql_type.unwrap_or(crate::types::SqlType::Text),
                        )
                    })
                    .collect(),
                None => return Ok(()),
            };
        for (column, sql_type) in columns {
            arguments.push(Expr {
                kind: ExprKind::Literal(crate::ast::Literal::String(column)),
                position,
            });
            arguments.push(Expr {
                kind: ExprKind::Constant {
                    sql_type,
                    value: crate::types::Value::Null,
                },
                position,
            });
        }
        Ok(())
    }

    fn record(&mut self, name: &str) {
        if self.recorded_at == Some(self.stack.len())
            && self
                .resolution
                .recorded
                .get_or_insert_with(HashSet::new)
                .insert(name.to_owned())
        {
            self.resolution.references.push(name.to_owned());
        }
    }

    fn walk_reference(
        &mut self,
        reference: &mut TableReference,
        ctes: &mut Vec<String>,
        filter: Option<&Expr>,
    ) -> SqlResult<()> {
        let item = self.walk_reference_item(reference, ctes, filter)?;
        if self.checks_columns() {
            self.columns.add(item);
        }
        Ok(())
    }

    /// Whether what is being read is checked against the caller's privileges: the statement's own
    /// tables, and those of a `security_invoker` view wherever it is used.
    fn acts_as_caller(&self) -> bool {
        self.stack
            .last()
            .is_none_or(|innermost| self.invoker_views.contains(innermost))
    }

    /// Whose privileges what is being read is checked against: the caller's where it acts as the
    /// caller, and the owner's under a view that a role without a superuser's rights owns. `None`
    /// under a superuser's view, which reads everything.
    fn checked_settings(&self) -> Option<&Settings> {
        match self.acts_as_caller() {
            true => self.settings,
            false => self.view_owners.last().and_then(Option::as_deref),
        }
    }

    fn checks_columns(&self) -> bool {
        self.checked_settings()
            .is_some_and(|settings| settings.checked_role.is_some())
    }

    /// The settings the owner of `view` reads its tables with, when that is not a superuser.
    fn owner_settings(&self, view: &ViewDefinition) -> SqlResult<Option<Box<Settings>>> {
        let stands_for_its_table = view.references.first() == Some(&view.name);
        let Some(settings) = self.settings.filter(|_| !stands_for_its_table) else {
            return Ok(None);
        };
        let Some(owner) = crate::roles::owner_of(self.reader, &view.name)? else {
            return Ok(None);
        };
        let settings =
            crate::roles::settings_of_owner(self.reader, settings, Some(owner.as_str()))?;
        Ok(settings.checked_role.is_some().then(|| Box::new(settings)))
    }

    fn opaque_item(&self, reference: &TableReference) -> ScopeItem {
        if !self.checks_columns() {
            return ScopeItem::opaque(None);
        }
        ScopeItem::opaque(
            reference
                .alias
                .clone()
                .or_else(|| Some(base_name(&reference.name.text).to_owned())),
        )
    }

    fn readable_item(
        &self,
        label: String,
        table: &str,
        relation: &Relation,
    ) -> SqlResult<ScopeItem> {
        let columns: Vec<String> = match relation {
            Relation::Table(definition) => definition
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            Relation::View(view) => view
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
        };
        let unreadable = match self.checked_settings() {
            Some(settings) => {
                let reach = crate::roles::column_reach(
                    self.reader,
                    settings,
                    table,
                    crate::roles::Privilege::Select,
                )?;
                crate::column_privileges::unreadable_columns(&columns, &reach)
            }
            _ => Vec::new(),
        };
        Ok(ScopeItem::relation(
            label,
            table.to_owned(),
            columns,
            unreadable,
        ))
    }

    fn walk_reference_item(
        &mut self,
        reference: &mut TableReference,
        ctes: &mut Vec<String>,
        filter: Option<&Expr>,
    ) -> SqlResult<ScopeItem> {
        if let Some(derived) = &mut reference.derived {
            self.nested_query(&mut derived.query, ctes, reference.name.position)?;
            if self.checks_columns() && crate::join_groups::members(reference).is_some() {
                return Ok(ScopeItem::joined(std::mem::take(&mut self.joined_items)));
            }
            return Ok(self.opaque_item(reference));
        }
        crate::native_tables::narrow(reference, self.reader, filter)?;
        if let Some(generated) = &mut reference.generated {
            self.populate_row_type(generated)?;
            if self.walk_expressions || self.columns.has_unreadable() {
                for expr in crate::set_returning::expressions_mut(generated) {
                    self.walk_expr(expr, ctes)?;
                }
            }
            return Ok(self.opaque_item(reference));
        }
        if reference.system_time.is_some()
            && (ctes.contains(&reference.name.text)
                || crate::pg_catalog::catalog_reference(self.reader, &reference.name.text)?
                    .is_some())
        {
            return Err(not_system_versioned(&reference.name));
        }
        if ctes.contains(&reference.name.text) {
            refuse_partition_selection(reference)?;
            return Ok(self.opaque_item(reference));
        }
        if let Some(relation) =
            crate::pg_catalog::catalog_reference(self.reader, &reference.name.text)?
        {
            refuse_partition_selection(reference)?;
            if reference.alias.is_none() {
                reference.alias = Some(relation.name().to_owned());
            }
            reference.generated = Some(Box::new(GeneratedTable::Catalog(relation)));
            return Ok(self.opaque_item(reference));
        }
        let written_qualified = is_qualified(&reference.name.text);
        if let Some(resolved) = self.resolved_name(&reference.name.text)? {
            reference.name.text = resolved;
        }
        if (written_qualified || crate::temporary::is_temporary_name(&reference.name.text))
            && reference.alias.is_none()
        {
            reference.alias = Some(base_name(&reference.name.text).to_owned());
        }
        let relation = self.tables.relation(self.reader, &reference.name.text)?;
        if let Some(Relation::Table(table)) = &relation
            && self.recorded_at.is_none()
        {
            crate::materialized_views::check_populated(
                self.reader,
                &mut self.tables.view_registries,
                &table.name,
            )
            .map_err(|error| error.at_if_unplaced(reference.name.position))?;
        }
        let item = match &relation {
            Some(found) if self.checks_columns() => {
                let label = reference
                    .alias
                    .clone()
                    .unwrap_or_else(|| base_name(&reference.name.text).to_owned());
                self.readable_item(label, &reference.name.text, found)?
            }
            _ => self.opaque_item(reference),
        };
        if let Some(Relation::Table(table)) = &relation
            && self.row_security_view(reference, table)?
        {
            if reference.partition_selection.is_some() {
                return Err(SqlError::not_supported(
                    "PARTITION () on a table whose row-level security policies apply",
                )
                .at(reference.name.position));
            }
            return Ok(item);
        }
        if relation.is_some() && self.recorded_at.is_some() {
            let name = reference.name.text.clone();
            self.record(&name);
        }
        if relation.is_some()
            && let Some(clause) = reference.system_time.take()
        {
            let Some(Relation::Table(table)) = &relation else {
                return Err(not_system_versioned(&reference.name));
            };
            self.expand_system_time(reference, table, *clause)?;
            return Ok(item);
        }
        match relation {
            Some(Relation::View(view)) => {
                if reference.partition_selection.is_some() {
                    return Err(crate::partition_selection::not_partitioned(&view.name)
                        .at(reference.name.position));
                }
                self.expand(reference, view)?
            }
            Some(Relation::Table(table)) => {
                self.stored_table_reference(reference, &table, filter)?;
            }
            None if crate::constraints::current_dialect() == Dialect::Sqlite => {
                let name = reference.name.text.clone();
                if let Some(table) = crate::native_tables::opened(Some(self.reader), &name)? {
                    crate::native_tables::read_through(
                        reference,
                        &name,
                        table.as_ref(),
                        Vec::new(),
                        filter,
                    );
                }
            }
            None => self.sequence_reference(reference)?,
        }
        Ok(item)
    }

    fn versions_view_of(&mut self, table: &str) -> SqlResult<Option<(String, String, String)>> {
        let registry_name = schemas::qualified(
            crate::temporal_tables::REGISTRY_SCHEMA,
            crate::temporal_tables::REGISTRY_TABLE,
        );
        let Some(registry) = self.tables.table(self.reader, &registry_name)? else {
            return Ok(None);
        };
        let schema = schemas::schema_of(table);
        let schema = if schema.is_empty() {
            DEFAULT_SCHEMA
        } else {
            schema
        };
        let name = base_name(table);
        for (_, row) in crate::execute::every_row(self.reader, &registry)? {
            let text = |at: usize| row.get(at).and_then(crate::types::Value::character_text);
            if text(0) == Some(schema) && text(1) == Some(name) {
                let start = text(6).unwrap_or(crate::temporal_tables::SYSTEM_START);
                let end = text(7).unwrap_or(crate::temporal_tables::SYSTEM_END);
                return Ok(text(4).map(|view| {
                    (
                        schemas::qualified(schema, view),
                        start.to_owned(),
                        end.to_owned(),
                    )
                }));
            }
        }
        Ok(None)
    }

    fn expand_system_time(
        &mut self,
        reference: &mut TableReference,
        table: &crate::encoding::TableDefinition,
        clause: crate::ast::SystemTime,
    ) -> SqlResult<()> {
        use crate::ast::{BinaryOperator, SystemTime};
        let position = reference.name.position;
        let Some((view, start_column, end_column)) = self.versions_view_of(&table.name)? else {
            return Err(not_system_versioned(&reference.name));
        };
        let column = |name: &str| Expr {
            kind: ExprKind::Column {
                qualifier: None,
                name: name.to_owned(),
            },
            position,
        };
        let compare = |left: Expr, operator: BinaryOperator, right: Expr| Expr {
            kind: ExprKind::Binary(operator, Box::new(left), Box::new(right)),
            position,
        };
        let start = || column(&start_column);
        let end = || column(&end_column);
        let conditions = match clause {
            SystemTime::All => Vec::new(),
            SystemTime::AsOf(at) => vec![
                compare(start(), BinaryOperator::LessOrEqual, at.clone()),
                compare(end(), BinaryOperator::Greater, at),
            ],
            SystemTime::FromTo(from, to) => vec![
                compare(start(), BinaryOperator::Less, to),
                compare(end(), BinaryOperator::Greater, from),
            ],
            SystemTime::Between(from, to) => vec![
                compare(start(), BinaryOperator::LessOrEqual, to),
                compare(end(), BinaryOperator::Greater, from),
            ],
            SystemTime::ContainedIn(from, to) => vec![
                compare(start(), BinaryOperator::GreaterOrEqual, from),
                compare(end(), BinaryOperator::LessOrEqual, to),
            ],
        };
        let filter = match conditions.len() {
            0 => None,
            _ => Some(Expr {
                kind: ExprKind::And(conditions),
                position,
            }),
        };
        let label = reference
            .alias
            .clone()
            .unwrap_or_else(|| base_name(&reference.name.text).to_owned());
        let items: Vec<SelectItem> = table
            .columns
            .iter()
            .map(|found| SelectItem::Expr {
                expr: column(&found.name),
                alias: None,
            })
            .collect();
        let mut query = Query {
            with: Vec::new(),
            recursive: false,
            body: crate::ast::SetExpr::Select(Box::new(Select {
                distinct: false,
                items,
                from: Some(FromClause {
                    first: TableReference::named(
                        Name {
                            text: view,
                            position,
                        },
                        None,
                    ),
                    joins: Vec::new(),
                }),
                filter,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
                source_row_limit: None,
                locking: None,
                grouping_sets: None,
                distinct_on: Vec::new(),
            })),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            position,
        };
        let walk_expressions = std::mem::replace(&mut self.walk_expressions, true);
        let walked = self.walk_query(&mut query, &mut Vec::new());
        self.walk_expressions = walk_expressions;
        walked?;
        reference.alias = Some(label);
        reference.derived = Some(Box::new(DerivedTable {
            query,
            column_names: table
                .columns
                .iter()
                .map(|found| Name {
                    text: found.name.clone(),
                    position,
                })
                .collect(),
            dialect: crate::constraints::current_dialect(),
            lateral: false,
            hierarchy: None,
            barrier: false,
        }));
        Ok(())
    }

    fn populate_row_type(&mut self, generated: &mut GeneratedTable) -> SqlResult<()> {
        let Some(row_type) = crate::sql_json::populate_row_type(generated) else {
            return Ok(());
        };
        let columns = match row_type {
            crate::sql_json::RowType::Columns(columns) => columns,
            crate::sql_json::RowType::Table(name) => {
                let resolved = self.resolve_name(&name.text)?;
                match self.tables.relation(self.reader, &resolved)? {
                    Some(Relation::Table(table)) => table
                        .columns
                        .iter()
                        .map(|column| (column.name.clone(), Some(column.sql_type)))
                        .collect(),
                    Some(Relation::View(view)) => view
                        .columns
                        .iter()
                        .map(|column| (column.name.clone(), column.sql_type))
                        .collect(),
                    None => return Err(crate::sql_json::undefined_row_type(&name)),
                }
            }
        };
        crate::sql_json::fill_row_type(generated, columns)
    }

    fn sequence_reference(&mut self, reference: &mut TableReference) -> SqlResult<()> {
        if crate::constraints::current_dialect() != Dialect::PostgreSql
            || !crate::sequences::readable_as_relation(self.reader, &reference.name.text)?
        {
            return Ok(());
        }
        self.check_privilege(&reference.name.text, crate::roles::Privilege::Select)?;
        if reference.alias.is_none() {
            reference.alias = Some(base_name(&reference.name.text).to_owned());
        }
        reference.generated = Some(Box::new(GeneratedTable::Sequence(
            reference.name.text.clone(),
        )));
        Ok(())
    }

    fn stored_table_reference(
        &mut self,
        reference: &mut TableReference,
        table: &crate::encoding::TableDefinition,
        filter: Option<&Expr>,
    ) -> SqlResult<()> {
        let members = self.members_to_read(reference, table, filter)?;
        if let [single] = members.as_slice()
            && self.reads_like(table, single)?
        {
            reference.alias = Some(reference_label(reference));
            reference.name.text = single.clone();
        } else if !members.is_empty() {
            return self.read_members(reference, table, &members);
        }
        if self.system_columns_named && crate::system_columns::wanted_for(table) {
            let label = reference_label(reference);
            let name = reference.name.text.clone();
            let rowid =
                filter.and_then(|filter| crate::system_columns::wanted_rowid(filter, &label));
            reference.alias = Some(label);
            reference.generated = Some(Box::new(match rowid {
                Some(rowid) => GeneratedTable::SystemColumnsAt(name, rowid),
                None => GeneratedTable::SystemColumns(name),
            }));
        }
        Ok(())
    }

    fn reads_like(
        &mut self,
        table: &crate::encoding::TableDefinition,
        member: &str,
    ) -> SqlResult<bool> {
        Ok(self
            .tables
            .table(self.reader, member)?
            .is_some_and(|found| {
                found.columns.len() == table.columns.len()
                    && found
                        .columns
                        .iter()
                        .zip(&table.columns)
                        .all(|(left, right)| left.name == right.name)
            }))
    }

    fn members_to_read(
        &mut self,
        reference: &mut TableReference,
        table: &crate::encoding::TableDefinition,
        filter: Option<&Expr>,
    ) -> SqlResult<Vec<String>> {
        let selection = reference.partition_selection.take();
        let position = reference.name.position;
        let catalog = crate::partitions::catalog(self.reader, self.tables)?;
        if catalog.key_of(&table.name).is_none() {
            if selection.is_some() {
                return Err(crate::partition_selection::not_partitioned(&table.name).at(position));
            }
            if reference.only {
                return Ok(Vec::new());
            }
            let mut members =
                crate::inheritance::members_below(self.reader, self.tables, &table.name)?;
            if !members.is_empty() {
                members.insert(0, table.name.clone());
            }
            return Ok(members);
        }
        if reference.only {
            return Ok(Vec::new());
        }
        let label = reference_label(reference);
        let qualifiers = [label.as_str(), base_name(&table.name)];
        let mut leaves = Vec::new();
        self.surviving_leaves(&catalog, table, filter, &qualifiers, 0, &mut leaves)?;
        if let Some(selection) = &selection {
            let selected =
                crate::partition_selection::SelectedPartitions::of(&catalog, table, selection)
                    .map_err(|error| error.at_if_unplaced(position))?;
            leaves = selected.narrowed(&catalog, leaves);
        }
        Ok(leaves)
    }

    fn read_members(
        &mut self,
        reference: &mut TableReference,
        table: &crate::encoding::TableDefinition,
        members: &[String],
    ) -> SqlResult<()> {
        let position = reference.name.position;
        let mut read: Vec<&str> = table
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        let mut shown = read.clone();
        if self.system_columns_named && crate::system_columns::wanted_for(table) {
            for (written, hidden) in crate::system_columns::written_and_hidden() {
                read.push(written);
                shown.push(hidden);
            }
        }
        let items = column_items(read.into_iter(), position);
        let dialect = crate::constraints::current_dialect();
        let branch = |member: &String| {
            let mut first = TableReference::named(
                Name {
                    text: member.clone(),
                    position,
                },
                None,
            );
            first.only = true;
            crate::ast::SetExpr::Select(Box::new(Select {
                distinct: false,
                items: items.clone(),
                from: Some(crate::ast::FromClause {
                    first,
                    joins: Vec::new(),
                }),
                filter: None,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
                source_row_limit: None,
                locking: None,
                grouping_sets: None,
                distinct_on: Vec::new(),
            }))
        };
        let mut branches = members.iter().map(branch);
        let Some(mut body) = branches.next() else {
            return Ok(());
        };
        for right in branches {
            body = crate::ast::SetExpr::Operation(Box::new(crate::ast::SetOperation {
                operator: crate::ast::SetOperator::Union,
                all: true,
                left: body,
                right,
                dialect,
                position,
            }));
        }
        let mut query = Query {
            with: Vec::new(),
            recursive: false,
            body,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            position,
        };
        let above = self.stack.len();
        self.stack.push(table.name.clone());
        self.stack.extend(members.iter().cloned());
        self.view_paths.push(vec![DEFAULT_SCHEMA.to_owned()].into());
        let walk_expressions = std::mem::replace(&mut self.walk_expressions, true);
        let outer_columns = self.columns.suspend();
        let walked = self.walk_query(&mut query, &mut Vec::new());
        self.columns.resume(outer_columns);
        self.walk_expressions = walk_expressions;
        self.view_paths.pop();
        self.stack.truncate(above);
        walked?;
        reference.alias = Some(reference_label(reference));
        reference.derived = Some(Box::new(DerivedTable {
            query,
            column_names: shown
                .into_iter()
                .map(|name| Name {
                    text: name.to_owned(),
                    position,
                })
                .collect(),
            dialect,
            lateral: false,
            hierarchy: None,
            barrier: false,
        }));
        Ok(())
    }

    fn surviving_leaves(
        &mut self,
        catalog: &crate::partitions::PartitionCatalog,
        table: &crate::encoding::TableDefinition,
        filter: Option<&Expr>,
        qualifiers: &[&str],
        depth: usize,
        leaves: &mut Vec<String>,
    ) -> SqlResult<()> {
        if depth > MAX_QUERY_NESTING {
            return Err(crate::encoding::corrupt("partition tree"));
        }
        let Some(partitioned) = crate::partitions::Partitioned::of(catalog, table, None)? else {
            leaves.push(table.name.clone());
            return Ok(());
        };
        let children: Vec<String> = partitioned
            .surviving(filter, qualifiers)
            .into_iter()
            .map(str::to_owned)
            .collect();
        for child in children {
            let Some(child_table) = self.tables.table(self.reader, &child)? else {
                return Err(crate::encoding::corrupt("partition tree"));
            };
            self.surviving_leaves(catalog, &child_table, filter, qualifiers, depth + 1, leaves)?;
        }
        Ok(())
    }

    fn expand(
        &mut self,
        reference: &mut TableReference,
        view: Arc<ViewDefinition>,
    ) -> SqlResult<()> {
        let position = reference.name.position;
        if self.stack.contains(&view.name) {
            return Err(SqlError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!(
                    "infinite recursion detected in rules for relation \"{}\"",
                    display(&view.name)
                ),
            )
            .at(position));
        }
        let query_depth = self.levels + 1;
        if query_depth > MAX_QUERY_NESTING {
            return Err(nested_too_deep(position));
        }
        self.view_bytes = self.view_bytes.saturating_add(view.query.len());
        if self.view_bytes > MAX_VIEW_TEXT_PER_STATEMENT {
            return Err(SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!(
                    "a statement can expand at most {MAX_VIEW_TEXT_PER_STATEMENT} bytes of view text"
                ),
            )
            .with_hint("Use the views fewer times in one statement, or make them smaller.")
            .at(position));
        }
        let (mut query, selects) = parse_view(
            &view,
            self.settings,
            Nesting {
                depth: self.depth + 1,
                query_depth,
                queries: self.selects,
            },
        )
        .map_err(|error| error.at_if_unplaced(position))?;
        if selects > MAX_QUERIES {
            return Err(too_many_queries(position));
        }
        if self
            .resolution
            .seen_expanded
            .get_or_insert_with(HashSet::new)
            .insert(view.name.clone())
        {
            self.resolution.expanded.push(view.name.clone());
        }
        let mut path = Vec::with_capacity(view.search_path.len());
        for schema in &view.search_path {
            if schemas::schema_exists(self.reader, schema)? {
                path.push(schema.clone());
            }
        }
        let owner = self.owner_settings(&view)?;
        self.stack.push(view.name.clone());
        self.view_owners.push(owner);
        if view.security_invoker && !self.invoker_views.contains(&view.name) {
            self.invoker_views.push(view.name.clone());
        }
        self.view_paths.push(path.into());
        let walk_expressions = std::mem::replace(&mut self.walk_expressions, true);
        let outer_columns = self.columns.suspend();
        self.depth += 1;
        self.levels += 1;
        let mut ctes = Vec::new();
        let walked = self.walk_query(&mut query, &mut ctes);
        self.depth -= 1;
        self.levels -= 1;
        self.columns.resume(outer_columns);
        self.walk_expressions = walk_expressions;
        self.view_paths.pop();
        self.stack.pop();
        self.view_owners.pop();
        walked?;
        let column_names: Vec<Name> = view
            .columns
            .iter()
            .map(|column| Name {
                text: column.name.clone(),
                position,
            })
            .collect();
        let label = base_name(&view.name).to_owned();
        let mut derived = if view.expands_wildcard {
            self.wildcard_view(query, &view, column_names, &label, position)?
        } else {
            DerivedTable {
                query,
                column_names,
                dialect: view.dialect,
                lateral: false,
                hierarchy: None,
                barrier: false,
            }
        };
        derived.barrier = view.security_barrier;
        if reference.alias.is_none() {
            reference.alias = Some(label);
        }
        reference.derived = Some(Box::new(derived));
        Ok(())
    }

    pub(crate) fn finish(self) -> Resolution {
        self.resolution
    }
}

impl Resolver<'_> {
    fn wildcard_view(
        &mut self,
        query: Query,
        view: &ViewDefinition,
        column_names: Vec<Name>,
        label: &str,
        position: usize,
    ) -> SqlResult<DerivedTable> {
        match view.dialect {
            Dialect::PostgreSql => Ok(DerivedTable {
                query: Query::of_select(
                    narrowed(query, column_names, label, view.dialect, position),
                    position,
                ),
                column_names: Vec::new(),
                dialect: view.dialect,
                lateral: false,
                hierarchy: None,
                barrier: false,
            }),
            Dialect::Sqlite if view.has_column_list => {
                let present = self.output_columns(&query)?;
                if present.len() != column_names.len() {
                    return Err(SqlError::new(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        format!(
                            "expected {} columns for '{label}' but got {}",
                            column_names.len(),
                            present.len()
                        ),
                    )
                    .at(position));
                }
                Ok(DerivedTable {
                    query,
                    column_names,
                    dialect: view.dialect,
                    lateral: false,
                    hierarchy: None,
                    barrier: false,
                })
            }
            Dialect::Sqlite => Ok(DerivedTable {
                query,
                column_names: Vec::new(),
                dialect: view.dialect,
                lateral: false,
                hierarchy: None,
                barrier: false,
            }),
            Dialect::MySql | Dialect::Oracle | Dialect::SqlServer => {
                let present = self.output_columns(&query)?;
                let sources = source_positions(view, &present)
                    .ok_or_else(|| invalid_view(view, self.settings))?;
                Ok(DerivedTable {
                    query: Query::of_select(
                        by_source_position(query, view, &present, &sources, label, position),
                        position,
                    ),
                    column_names: Vec::new(),
                    dialect: view.dialect,
                    lateral: false,
                    hierarchy: None,
                    barrier: false,
                })
            }
        }
    }

    fn output_columns(&mut self, query: &Query) -> SqlResult<Vec<OutputColumn>> {
        let described = crate::execute::query(self.reader, self.tables, query, true)?;
        Ok(described.columns.unwrap_or_default())
    }
}

fn same_column_name(dialect: Dialect, left: &str, right: &str) -> bool {
    match dialect {
        Dialect::MySql => left
            .chars()
            .flat_map(char::to_lowercase)
            .eq(right.chars().flat_map(char::to_lowercase)),
        _ => left == right,
    }
}

fn source_positions(view: &ViewDefinition, present: &[OutputColumn]) -> Option<Vec<usize>> {
    let unchanged = present.len() == view.columns.len()
        && present
            .iter()
            .zip(&view.columns)
            .all(|(found, column)| found.name == column.source);
    if unchanged {
        return Some((0..present.len()).collect());
    }
    let mut claimed = vec![false; present.len()];
    let mut positions = Vec::with_capacity(view.columns.len());
    for column in &view.columns {
        let unclaimed = |matches: &dyn Fn(&str) -> bool| {
            present
                .iter()
                .enumerate()
                .position(|(index, found)| !claimed[index] && matches(&found.name))
        };
        let position = unclaimed(&|name| name == column.source)
            .or_else(|| unclaimed(&|name| same_column_name(view.dialect, name, &column.source)))?;
        claimed[position] = true;
        positions.push(position);
    }
    Some(positions)
}

fn invalid_view(view: &ViewDefinition, settings: Option<&Settings>) -> SqlError {
    let name = base_name(&view.name);
    match view.dialect {
        Dialect::MySql => SqlError::new(
            SqlState::MYSQL_GENERAL,
            format!(
                "View '{}.{name}' references invalid table(s) or column(s) or function(s) or definer/invoker of view lack rights to use them",
                settings.map_or_else(|| "eggdb".to_owned(), |settings| settings.database.clone())
            ),
        )
        .with_vendor_code(1356),
        Dialect::SqlServer => SqlError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!(
                "Could not use view or function '{}' because of binding errors.",
                crate::schemas::display(&view.name)
            ),
        )
        .with_sqlserver_code(4413),
        _ => SqlError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!(
                "view \"{}\" has errors",
                crate::lexer::swap_uniform_case(name)
            ),
        )
        .with_oracle_code(4063),
    }
}

fn by_source_position(
    query: Query,
    view: &ViewDefinition,
    present: &[OutputColumn],
    sources: &[usize],
    label: &str,
    position: usize,
) -> Select {
    let mut renamed: Vec<Name> = present
        .iter()
        .enumerate()
        .map(|(index, column)| Name {
            text: format!(
                "{}{}{index}",
                column.name,
                crate::temp_tables::TEMP_TABLE_MARKER
            ),
            position,
        })
        .collect();
    for (column, source) in view.columns.iter().zip(sources) {
        if let Some(name) = renamed.get_mut(*source) {
            name.text.clone_from(&column.name);
        }
    }
    let items = column_items(
        view.columns.iter().map(|column| column.name.as_str()),
        position,
    );
    select_from(items, query, renamed, label, view.dialect, position)
}

fn not_system_versioned(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("table \"{}\" is not system-versioned", display(&name.text)),
    )
    .with_hint("Make it system-versioned with eggdb_temporal.enable(schema, table, key_columns).")
    .at(name.position)
}

fn reference_label(reference: &TableReference) -> String {
    reference
        .alias
        .clone()
        .unwrap_or_else(|| base_name(&reference.name.text).to_owned())
}

fn refuse_partition_selection(reference: &TableReference) -> SqlResult<()> {
    match reference.partition_selection {
        Some(_) => Err(
            crate::partition_selection::not_partitioned(&reference.name.text)
                .at(reference.name.position),
        ),
        None => Ok(()),
    }
}

fn column_items<'n>(names: impl Iterator<Item = &'n str>, position: usize) -> Vec<SelectItem> {
    names
        .map(|name| SelectItem::Expr {
            expr: Expr {
                kind: ExprKind::Column {
                    qualifier: None,
                    name: name.to_owned(),
                },
                position,
            },
            alias: None,
        })
        .collect()
}

fn select_from(
    items: Vec<SelectItem>,
    query: Query,
    column_names: Vec<Name>,
    label: &str,
    dialect: Dialect,
    position: usize,
) -> Select {
    Select {
        distinct: false,
        items,
        from: Some(FromClause {
            first: TableReference {
                name: Name {
                    text: label.to_owned(),
                    position,
                },
                alias: Some(label.to_owned()),
                derived: Some(Box::new(DerivedTable {
                    query,
                    column_names,
                    dialect,
                    lateral: false,
                    hierarchy: None,
                    barrier: false,
                })),
                generated: None,
                only: false,
                partition_selection: None,
                system_time: None,
            },
            joins: Vec::new(),
        }),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: None,
        locking: None,
        grouping_sets: None,
        distinct_on: Vec::new(),
    }
}

fn narrowed(
    query: Query,
    column_names: Vec<Name>,
    label: &str,
    dialect: Dialect,
    position: usize,
) -> Select {
    let items = column_items(column_names.iter().map(|name| name.text.as_str()), position);
    select_from(items, query, column_names, label, dialect, position)
}

pub(crate) fn resolve_view_body(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    view: &str,
    query: &mut Query,
    path: Vec<String>,
    settings: Option<&Settings>,
) -> SqlResult<Resolution> {
    let mut resolver = Resolver::new(reader, tables, settings, true)?.with_path(path)?;
    resolver.stack.push(view.to_owned());
    resolver.recorded_at = Some(1);
    resolver.levels = 1;
    resolver.depth = 1;
    resolver.query(query)?;
    Ok(resolver.finish())
}

/// `reference`, whose name is resolved, as a query reads its relation: a view as the query it
/// stands for, a partitioned or inherited table as the rows of all its members.
pub(crate) fn read_by_query(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: Option<&Settings>,
    reference: &TableReference,
) -> SqlResult<TableReference> {
    let mut read = reference.clone();
    let relation = tables.relation(reader, &read.name.text)?;
    let mut resolver = Resolver::new(reader, tables, settings, true)?;
    match relation {
        Some(Relation::View(view)) => resolver.expand(&mut read, view)?,
        Some(Relation::Table(table)) => resolver.stored_table_reference(&mut read, &table, None)?,
        None => {}
    }
    Ok(read)
}

fn merge_privileges(merge: &MergeStatement) -> Vec<crate::roles::Privilege> {
    let mut privileges = Vec::new();
    let clauses = || merge.matched.iter().chain(&merge.by_source);
    if clauses().any(|clause| !clause.assignments.is_empty()) {
        privileges.push(crate::roles::Privilege::Update);
    }
    if clauses().any(|clause| clause.delete_condition.is_some()) {
        privileges.push(crate::roles::Privilege::Delete);
    }
    if merge.inserts_rows() {
        privileges.push(crate::roles::Privilege::Insert);
    }
    privileges
}

/// The columns of its target `merge` gives values when it uses `privilege`.
fn merged_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    merge: &MergeStatement,
    privilege: crate::roles::Privilege,
) -> SqlResult<Vec<String>> {
    if privilege != crate::roles::Privilege::Insert {
        let clauses = merge.matched.iter().chain(&merge.by_source);
        return Ok(clauses
            .flat_map(|clause| &clause.assignments)
            .map(|(name, _)| name.text.clone())
            .collect());
    }
    let mut written = Vec::new();
    for insert in &merge.inserts {
        let crate::ast::MergeInsertAction::Values {
            columns, values, ..
        } = &insert.action
        else {
            continue;
        };
        match columns {
            Some(columns) => written.extend(columns.iter().map(|name| name.text.clone())),
            None => {
                if let Some(Relation::View(view)) =
                    tables.relation(reader, &merge.target.name.text)?
                {
                    let first = view.columns.iter().take(values.len());
                    written.extend(first.map(|column| column.name.clone()));
                }
            }
        }
    }
    Ok(written)
}

pub(crate) struct Binding<'a> {
    pub(crate) settings: &'a Settings,
    pub(crate) walk_expressions: bool,
    pub(crate) target_privilege: Option<crate::roles::Privilege>,
}

impl Binding<'_> {
    fn resolver<'r>(
        &'r self,
        reader: &'r dyn KeyValueRead,
        tables: &'r mut TableCache,
    ) -> SqlResult<Resolver<'r>> {
        crate::pg_catalog::load_if_wanted(reader)?;
        crate::text_search_catalog::load_if_wanted(reader)?;
        let mut resolver =
            Resolver::new(reader, tables, Some(self.settings), self.walk_expressions)?;
        resolver.target_privilege = self.target_privilege;
        Ok(resolver)
    }

    pub(crate) fn select(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        select: &mut Select,
    ) -> SqlResult<()> {
        self.unmasked_select(reader, tables, select)?;
        crate::masked_outputs::mask_select(reader, tables, self.settings, select)
    }

    /// Resolves the names of a query whose output goes on to the statement around it, which masks
    /// what leaves it.
    fn unmasked_select(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        select: &mut Select,
    ) -> SqlResult<()> {
        self.resolver(reader, tables)?.select(select)
    }

    pub(crate) fn query(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        query: &mut Query,
    ) -> SqlResult<()> {
        self.resolver(reader, tables)?.query(query)?;
        crate::masked_outputs::mask_query(reader, tables, self.settings, query)
    }

    pub(crate) fn names(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        names: &mut [Name],
    ) -> SqlResult<()> {
        self.resolver(reader, tables)?.names(names)
    }

    pub(crate) fn target(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        reference: &mut TableReference,
    ) -> SqlResult<()> {
        self.resolver(reader, tables)?.target(reference)
    }

    pub(crate) fn condition(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        condition: &mut Expr,
    ) -> SqlResult<()> {
        self.resolver(reader, tables)?
            .expressions(std::iter::once(condition))
    }

    pub(crate) fn insert(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        insert: &mut Insert,
    ) -> SqlResult<()> {
        if let InsertSource::Query(query) = &mut insert.source {
            self.query(reader, tables, query)?;
        }
        let mut resolver = self.resolver(reader, tables)?;
        resolver.resolve_target(&mut insert.table)?;
        let table = insert.table.name.text.clone();
        resolver.give_part_types(&table, inserted_parts(insert))?;
        if let OnDuplicate::Update(assignments, _) = &mut insert.on_duplicate {
            resolver.give_part_types(&table, assigned_parts(assignments))?;
        }
        let mut invoked = None;
        if resolver.target_privilege.is_some() {
            let written = inserted_columns(reader, &table, insert)?;
            resolver.check_written_columns(&table, crate::roles::Privilege::Insert, &written)?;
            let mut read = crate::updatable_views::ColumnsRead::of(&insert.returning);
            let mut changed = Vec::new();
            if let OnDuplicate::Update(assignments, filter) = &insert.on_duplicate {
                for (name, value) in assignments {
                    changed.push(name.text.clone());
                    if let InsertValue::Expr(value) = value {
                        read.add(value);
                    }
                }
                if let Some(filter) = filter {
                    read.add(filter);
                }
            }
            invoked = resolver.check_invoker_tables(
                &insert.table,
                crate::roles::Privilege::Insert,
                &written,
                &read,
            )?;
            if !changed.is_empty() {
                resolver.check_invoker_tables(
                    &insert.table,
                    crate::roles::Privilege::Update,
                    &changed,
                    &read,
                )?;
            }
            resolver.check_conflict_action(&table, &insert.on_duplicate)?;
        }
        if self.walk_expressions {
            let mut values: Vec<&mut Expr> = Vec::new();
            if let InsertSource::Values(rows) = &mut insert.source {
                for row in rows {
                    for value in row {
                        if let InsertValue::Expr(expr) = value {
                            values.push(expr);
                        }
                    }
                }
            }
            resolver.expressions(values)?;
        }
        let mut reads: Vec<&mut Expr> = Vec::new();
        if let OnDuplicate::Update(assignments, filter) = &mut insert.on_duplicate {
            reads.extend(assignments.iter_mut().filter_map(|(_, value)| match value {
                InsertValue::Expr(expr) => Some(expr),
                InsertValue::Default => None,
            }));
            reads.extend(filter.as_mut());
        }
        let conflict_columns: Vec<Name> = insert
            .conflict_target
            .as_ref()
            .map(|target| target.columns().to_vec())
            .unwrap_or_default();
        if let Some(target) = &mut insert.conflict_target {
            reads.extend(target.expressions_mut());
        }
        resolver.walk_in_target_scope(
            &insert.table,
            &mut insert.returning,
            reads,
            &conflict_columns,
        )?;
        drop(resolver);
        crate::masked_outputs::mask_insert(reader, tables, self.settings, insert)?;
        let mut resolver = self.resolver(reader, tables)?;
        let returns_rows = insert.returning.is_some();
        let updates = matches!(insert.on_duplicate, OnDuplicate::Update(..));
        if updates || invoked.is_some() {
            let secured = invoked.as_deref().unwrap_or(&table);
            insert.row_security = resolver.security_of_insert(secured, updates, returns_rows)?;
            return Ok(());
        }
        resolver.add_new_row_check(
            &table,
            crate::row_security::PolicyCommand::Insert,
            returns_rows,
            &mut insert.returning,
        )
    }

    fn current_row(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        target: &TableReference,
        filter: &mut Option<Expr>,
        joined: bool,
    ) -> SqlResult<()> {
        if !crate::current_row::names_cursor(filter.as_ref()) {
            return Ok(());
        }
        let mut target = target.clone();
        let mut resolver = self.resolver(reader, tables)?;
        resolver.resolve_target(&mut target)?;
        crate::current_row::resolve(resolver.reader, resolver.tables, &target, filter, joined)
    }

    pub(crate) fn update(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        update: &mut Update,
    ) -> SqlResult<()> {
        self.current_row(
            reader,
            tables,
            &update.table,
            &mut update.filter,
            update.from.is_some(),
        )?;
        if update.from.is_some() {
            return self.joined_update(reader, tables, update);
        }
        let mut resolver = self.resolver(reader, tables)?;
        resolver.resolve_target(&mut update.table)?;
        crate::system_columns::rewrite_update(resolver.reader, resolver.tables, update)?;
        let table = update.table.name.text.clone();
        resolver.give_part_types(&table, assigned_parts(&mut update.assignments))?;
        let mut invoked = None;
        if resolver.target_privilege.is_some() {
            let written: Vec<String> = update
                .assignments
                .iter()
                .map(|(name, _)| name.text.clone())
                .collect();
            resolver.check_written_columns(&table, crate::roles::Privilege::Update, &written)?;
            let mut read = crate::updatable_views::ColumnsRead::of(&update.returning);
            for (_, value) in &update.assignments {
                if let InsertValue::Expr(value) = value {
                    read.add(value);
                }
            }
            if let Some(filter) = &update.filter {
                read.add(filter);
            }
            invoked = resolver.check_invoker_tables(
                &update.table,
                crate::roles::Privilege::Update,
                &written,
                &read,
            )?;
            if update.conflict_resolution == ConflictResolution::Replace {
                resolver.check_replacing_deletes(&table, "UPDATE OR REPLACE")?;
            }
        }
        let reads_rows = update_reads_rows(update);
        let used = crate::row_security::columns_written_by(update);
        let mut exprs: Vec<&mut Expr> = update
            .assignments
            .iter_mut()
            .filter_map(|(_, value)| match value {
                InsertValue::Expr(expr) => Some(expr),
                InsertValue::Default => None,
            })
            .collect();
        exprs.extend(update.filter.iter_mut());
        resolver.walk_in_target_scope(&update.table, &mut update.returning, exprs, &[])?;
        drop(resolver);
        crate::masked_outputs::mask_update(reader, tables, self.settings, update)?;
        let mut resolver = self.resolver(reader, tables)?;
        resolver.used_columns = used;
        if let Some(base) = invoked {
            let command = crate::row_security::PolicyCommand::Update;
            update.row_security = resolver.security_under_view(&base, command, reads_rows)?;
        }
        let commands: &[crate::row_security::PolicyCommand] = if reads_rows {
            &[
                crate::row_security::PolicyCommand::Update,
                crate::row_security::PolicyCommand::Select,
            ]
        } else {
            &[crate::row_security::PolicyCommand::Update]
        };
        resolver.restrict_to_policies(&table, commands, &mut update.filter)?;
        resolver.add_new_row_check(
            &table,
            crate::row_security::PolicyCommand::Update,
            reads_rows,
            &mut update.returning,
        )
    }

    pub(crate) fn merge(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        merge: &mut MergeStatement,
    ) -> SqlResult<()> {
        self.unmasked_select(reader, tables, &mut merge.source)?;
        let mut resolver = self.resolver(reader, tables)?;
        let checked = resolver.target_privilege.take();
        resolver.target(&mut merge.target)?;
        let target = merge.target.name.text.clone();
        for clause in merge.matched.iter_mut().chain(&mut merge.by_source) {
            resolver.give_part_types(&target, assigned_parts(&mut clause.assignments))?;
        }
        for insert in &mut merge.inserts {
            if let crate::ast::MergeInsertAction::Values {
                columns: Some(columns),
                values,
                ..
            } = &mut insert.action
            {
                let parts = crate::assigned_parts::parts_among(columns.iter().zip(values));
                resolver.give_part_types(&target, parts)?;
            }
        }
        if checked.is_some() {
            for privilege in merge_privileges(merge) {
                resolver.check_privilege(&merge.target.name.text, privilege)?;
            }
        }
        resolver.target_privilege = checked;
        if checked.is_some() {
            resolver.open_target_scope(&merge.target)?;
            let hides_columns = resolver.columns.has_unreadable();
            resolver.columns.close();
            if hides_columns {
                return Err(crate::roles::permission_denied(&merge.target.name.text)
                    .with_hint("MERGE reads the target's columns: it needs SELECT on the whole target table."));
            }
        }
        let mut secured = merge.target.name.text.clone();
        for privilege in merge_privileges(merge) {
            let written = merged_columns(resolver.reader, resolver.tables, merge, privilege)?;
            let mut read = crate::updatable_views::ColumnsRead::of(&merge.output);
            for expr in merge.clause_exprs() {
                read.add(expr);
            }
            if let Some(base) =
                resolver.check_invoker_tables(&merge.target, privilege, &written, &read)?
            {
                secured = base;
            }
        }
        merge.row_security = resolver
            .merge_row_security(&secured, merge.output.is_some(), checked.is_some())?
            .map(Box::new);
        if self.walk_expressions {
            resolver.expressions(merge.clause_exprs_mut())?;
            resolver.expressions(returning_exprs(&mut merge.output).collect())?;
        }
        drop(resolver);
        crate::masked_outputs::mask_merge(reader, tables, self.settings, merge)
    }

    pub(crate) fn delete(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        delete: &mut Delete,
    ) -> SqlResult<()> {
        self.current_row(
            reader,
            tables,
            &delete.table,
            &mut delete.filter,
            delete.using.is_some(),
        )?;
        if delete.using.is_some() {
            return self.joined_delete(reader, tables, delete);
        }
        let mut resolver = self.resolver(reader, tables)?;
        resolver.target(&mut delete.table)?;
        crate::system_columns::rewrite_delete(resolver.reader, resolver.tables, delete)?;
        let table = delete.table.name.text.clone();
        let mut read = crate::updatable_views::ColumnsRead::of(&delete.returning);
        if let Some(filter) = &delete.filter {
            read.add(filter);
        }
        let invoked = resolver.check_invoker_tables(
            &delete.table,
            crate::roles::Privilege::Delete,
            &[],
            &read,
        )?;
        let reads_rows = delete.filter.is_some() || delete.returning.is_some();
        let exprs: Vec<&mut Expr> = delete.filter.iter_mut().collect();
        resolver.walk_in_target_scope(&delete.table, &mut delete.returning, exprs, &[])?;
        drop(resolver);
        crate::masked_outputs::mask_delete(reader, tables, self.settings, delete)?;
        let mut resolver = self.resolver(reader, tables)?;
        if let Some(base) = invoked {
            let command = crate::row_security::PolicyCommand::Delete;
            delete.row_security = resolver.security_under_view(&base, command, reads_rows)?;
        }
        let commands: &[crate::row_security::PolicyCommand] = if reads_rows {
            &[
                crate::row_security::PolicyCommand::Delete,
                crate::row_security::PolicyCommand::Select,
            ]
        } else {
            &[crate::row_security::PolicyCommand::Delete]
        };
        resolver.restrict_to_policies(&table, commands, &mut delete.filter)
    }

    pub(crate) fn create_table(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        create: &mut CreateTable,
    ) -> SqlResult<()> {
        let temporary = create.temporary.is_some()
            || crate::temporary::is_sqlserver_temporary(&create.name.text);
        if temporary {
            if is_qualified(&create.name.text)
                && !crate::temporary::is_temporary_name(&create.name.text)
            {
                return Err(SqlError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "cannot create temporary relation in non-temporary schema",
                )
                .at(create.name.position));
            }
            create.name.text = crate::temporary::internal_name(base_name(&create.name.text));
        } else {
            create.name.text = schemas::creation_name(reader, &create.name)?;
        }
        if crate::temporary::is_temporary_name(&create.name.text) && create.temporary.is_none() {
            create.temporary = Some(crate::ast::OnCommit::PreserveRows);
        }
        let mut resolver = self.resolver(reader, tables)?;
        for spec in create
            .columns
            .iter_mut()
            .flat_map(|column| column.constraints.iter_mut())
            .chain(create.constraints.iter_mut())
        {
            if let ConstraintKind::ForeignKey(key) = &mut spec.kind {
                resolver.name(&mut key.parent)?;
            }
        }
        for parent in &mut create.inherits {
            crate::pg_catalog::refuse_catalog_change(reader, parent)?;
            resolver.name(parent)?;
        }
        for like in &mut create.likes {
            resolver.name(&mut like.source)?;
        }
        Ok(())
    }

    pub(crate) fn alter_table(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        alter: &mut AlterTable,
    ) -> SqlResult<()> {
        let mut resolver = self.resolver(reader, tables)?;
        crate::pg_catalog::refuse_catalog_change(reader, &alter.name)?;
        resolver.name(&mut alter.name)?;
        for action in &mut alter.actions {
            match action {
                AlterAction::AddConstraint(crate::ast::ConstraintSpec {
                    kind: ConstraintKind::ForeignKey(key),
                    ..
                }) => resolver.name(&mut key.parent)?,
                AlterAction::Inherit(parent) | AlterAction::NoInherit(parent) => {
                    resolver.name(parent)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn statement(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        statement: &mut Statement,
    ) -> SqlResult<()> {
        match statement {
            Statement::Select(select) => self.select(reader, tables, select),
            Statement::Query(query) => self.query(reader, tables, query),
            Statement::Insert(insert) => self.insert(reader, tables, insert),
            Statement::Update(update) => self.update(reader, tables, update),
            Statement::Delete(delete) => self.delete(reader, tables, delete),
            Statement::Merge(merge) => self.merge(reader, tables, merge),
            Statement::Explain(explain) => self.statement(reader, tables, &mut explain.statement),
            Statement::CreateTableAs(create) => self.statement(reader, tables, &mut create.query),
            _ => Ok(()),
        }
    }
}

fn inserted_columns(
    reader: &dyn KeyValueRead,
    table: &str,
    insert: &Insert,
) -> SqlResult<Vec<String>> {
    if let Some(columns) = &insert.columns {
        return Ok(columns.iter().map(|name| name.text.clone()).collect());
    }
    let width = match &insert.source {
        InsertSource::DefaultValues => return Ok(Vec::new()),
        InsertSource::Values(rows) => Some(rows.iter().map(Vec::len).max().unwrap_or(0)),
        InsertSource::Query(query) => match &query.body {
            SetExpr::Select(select)
                if select
                    .items
                    .iter()
                    .all(|item| matches!(item, SelectItem::Expr { .. })) =>
            {
                Some(select.items.len())
            }
            _ => None,
        },
    };
    let columns: Vec<String> = crate::roles::relation_columns(reader, table)?
        .unwrap_or_default()
        .into_iter()
        .filter(|column| !crate::temp_tables::is_hidden_column(column))
        .collect();
    Ok(match width {
        Some(width) => columns.into_iter().take(width).collect(),
        None => columns,
    })
}

fn update_reads_rows(update: &Update) -> bool {
    update.filter.is_some()
        || update.returning.is_some()
        || update.assignments.iter().any(|(_, value)| match value {
            InsertValue::Expr(expr) => mentions_column(expr),
            InsertValue::Default => false,
        })
}

fn mentions_column(expr: &Expr) -> bool {
    let mut pending = vec![expr];
    while let Some(next) = pending.pop() {
        if matches!(
            next.kind,
            ExprKind::Column { .. } | ExprKind::Subquery(_) | ExprKind::OuterColumn { .. }
        ) {
            return true;
        }
        pending.extend(crate::eval::children(next));
    }
    false
}

fn assigned_parts(assignments: &mut [(Name, InsertValue)]) -> Vec<(&str, &mut Expr)> {
    crate::assigned_parts::parts_among(assignments.iter_mut().map(|(name, value)| (&*name, value)))
}

/// The values of `insert` that assign to a part of a column, in its rows or in the query that
/// gives them.
fn inserted_parts(insert: &mut Insert) -> Vec<(&str, &mut Expr)> {
    let Some(columns) = insert.columns.as_deref() else {
        return Vec::new();
    };
    match &mut insert.source {
        InsertSource::Values(rows) => rows
            .iter_mut()
            .flat_map(|row| crate::assigned_parts::parts_among(columns.iter().zip(row)))
            .collect(),
        InsertSource::Query(query) => {
            let SetExpr::Select(select) = &mut query.body else {
                return Vec::new();
            };
            columns
                .iter()
                .zip(&mut select.items)
                .filter_map(|(column, item)| match item {
                    SelectItem::Expr { expr, .. } if crate::assigned_parts::assigns_part(expr) => {
                        Some((column.text.as_str(), expr))
                    }
                    _ => None,
                })
                .collect()
        }
        InsertSource::DefaultValues => Vec::new(),
    }
}

fn returning_exprs(returning: &mut Option<Vec<SelectItem>>) -> impl Iterator<Item = &mut Expr> {
    returning
        .iter_mut()
        .flatten()
        .filter_map(|item| match item {
            SelectItem::Expr { expr, .. } => Some(expr),
            SelectItem::Wildcard { .. } => None,
        })
}

impl Binding<'_> {
    pub(crate) fn comment(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        comment: &mut crate::ast::Comment,
    ) -> SqlResult<()> {
        use crate::ast::CommentTarget;
        let mut resolver = self.resolver(reader, tables)?;
        match &mut comment.target {
            CommentTarget::Relation { name, .. } => {
                crate::pg_catalog::refuse_catalog_change(reader, name)?;
                resolver.name(name)
            }
            CommentTarget::Column { table, .. } | CommentTarget::Constraint { table, .. } => {
                crate::pg_catalog::refuse_catalog_change(reader, table)?;
                resolver.name(table)
            }
            CommentTarget::Index(_) | CommentTarget::Schema(_) | CommentTarget::Extension(_) => {
                Ok(())
            }
        }
    }
}

fn listed_reference(tables: &FromClause, at: usize) -> Option<&TableReference> {
    match at.checked_sub(1) {
        None => Some(&tables.first),
        Some(join) => tables.joins.get(join).map(|join| &join.table),
    }
}

fn listed_reference_mut(tables: &mut FromClause, at: usize) -> Option<&mut TableReference> {
    match at.checked_sub(1) {
        None => Some(&mut tables.first),
        Some(join) => tables.joins.get_mut(join).map(|join| &mut join.table),
    }
}

/// A target of a joined statement whose rows the role's policies limit, with the reference that
/// reads the table itself in place of the one that shows only what the role may `SELECT`.
struct SecuredTarget {
    reference: TableReference,
    security: TargetRowSecurity,
}

fn secure_targets(joined: &mut JoinedTables, secured: Vec<SecuredTarget>) {
    for SecuredTarget {
        reference,
        security,
    } in secured
    {
        if let Some(listed) = security
            .listed_at
            .and_then(|at| listed_reference_mut(&mut joined.tables, at))
        {
            *listed = reference;
        }
        joined.row_security.push(security);
    }
}

impl Resolver<'_> {
    fn secured_target(
        &mut self,
        reference: &TableReference,
        listed_at: Option<usize>,
        command: crate::row_security::PolicyCommand,
    ) -> SqlResult<Option<SecuredTarget>> {
        use crate::row_security::PolicyCommand;
        let table = reference.name.text.clone();
        let mut visible = None;
        self.restrict_to_policies(&table, &[command, PolicyCommand::Select], &mut visible)?;
        if visible.is_none() {
            return Ok(None);
        }
        let updated = if command == PolicyCommand::Update {
            self.new_row_check(&table, command, true)?
        } else {
            None
        };
        Ok(Some(SecuredTarget {
            reference: reference.clone(),
            security: TargetRowSecurity {
                listed_at,
                table,
                conditions: RowSecurityConditions {
                    visible,
                    updated,
                    ..RowSecurityConditions::default()
                },
            },
        }))
    }

    fn joined_target(
        &mut self,
        reference: &mut TableReference,
        listed_at: Option<usize>,
        command: crate::row_security::PolicyCommand,
        updated_columns: Option<&[String]>,
        read: &crate::updatable_views::ColumnsRead,
    ) -> SqlResult<Option<SecuredTarget>> {
        match updated_columns {
            Some(columns) => {
                self.resolve_target(reference)?;
                if self.target_privilege.is_some() {
                    let privilege = crate::roles::Privilege::Update;
                    self.check_written_columns(&reference.name.text, privilege, columns)?;
                }
            }
            None => self.target(reference)?,
        }
        if !crate::updatable_views::is_view(self.reader, self.tables, reference)? {
            return self.secured_target(reference, listed_at, command);
        }
        let privilege = match updated_columns {
            Some(_) => crate::roles::Privilege::Update,
            None => crate::roles::Privilege::Delete,
        };
        let base =
            self.check_invoker_tables(reference, privilege, updated_columns.unwrap_or(&[]), read)?;
        let conditions = match &base {
            Some(base) => self.security_under_view(base, command, true)?,
            None => None,
        };
        Ok(Some(SecuredTarget {
            reference: reference.clone(),
            security: TargetRowSecurity {
                listed_at,
                table: base.unwrap_or_else(|| reference.name.text.clone()),
                conditions: conditions.map(|found| *found).unwrap_or_default(),
            },
        }))
    }
}

impl Binding<'_> {
    #[allow(clippy::too_many_arguments)]
    fn joined_reads(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        target: &TableReference,
        joined: &mut JoinedTables,
        exprs: Vec<&mut Expr>,
        returning: &mut Option<Vec<SelectItem>>,
        filter: &mut Option<Expr>,
    ) -> SqlResult<()> {
        let mut items: Vec<SelectItem> = exprs
            .iter()
            .map(|expr| SelectItem::Expr {
                expr: (**expr).clone(),
                alias: None,
            })
            .collect();
        items.extend(returning.iter().flatten().cloned());
        let mut select = Select {
            distinct: false,
            items,
            from: Some(crate::joined_dml::full_from(target, joined)),
            filter: filter.take(),
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            source_row_limit: None,
            locking: None,
            grouping_sets: None,
            distinct_on: Vec::new(),
        };
        self.unmasked_select(reader, tables, &mut select)?;
        let mut resolved = select.items.into_iter();
        for expr in exprs {
            if let Some(SelectItem::Expr {
                expr: resolved_expr,
                ..
            }) = resolved.next()
            {
                *expr = resolved_expr;
            }
        }
        for item in returning.iter_mut().flatten() {
            if let Some(resolved_item) = resolved.next() {
                *item = resolved_item;
            }
        }
        *filter = select.filter;
        let Some(from) = select.from else {
            return Ok(());
        };
        joined.tables = match joined.target_at {
            Some(_) => from,
            None => {
                let mut joins = from.joins.into_iter();
                let Some(first) = joins.next() else {
                    return Ok(());
                };
                FromClause {
                    first: first.table,
                    joins: joins.collect(),
                }
            }
        };
        Ok(())
    }

    fn written_tables(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        update: &mut Update,
        written: &FromClause,
    ) -> SqlResult<()> {
        let Some(joined) = &mut update.from else {
            return Ok(());
        };
        if !joined.writes_any_table {
            return Ok(());
        }
        let mut candidates = Vec::new();
        for (at, reference) in joined.references().enumerate() {
            let named = listed_reference(written, at).filter(|named| {
                reference.derived.is_some() && named.derived.is_none() && named.generated.is_none()
            });
            let own_table = match named {
                Some(named) => {
                    let mut named = named.clone();
                    self.resolver(reader, tables)?.resolve_target(&mut named)?;
                    Some(named)
                }
                None => None,
            };
            let reference = own_table.as_ref().unwrap_or(reference);
            if let Some(table) = crate::joined_dml::stored_table(reader, tables, reference)? {
                candidates.push((at, table));
            } else if own_table.is_some()
                && let Some(Relation::View(view)) = tables.relation(reader, &reference.name.text)?
            {
                candidates.push((at, Arc::new(crate::triggers::view_table(&view))));
            }
        }
        joined.assigned_at.resize(update.assignments.len(), None);
        for ((name, _), assigned) in update.assignments.iter().zip(&mut joined.assigned_at) {
            if assigned.is_none() {
                *assigned = Some(crate::joined_dml::column_owner(&candidates, name)?);
            }
        }
        joined.target_at = joined.assigned_at.iter().flatten().next().copied();
        Ok(())
    }

    fn joined_update(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        update: &mut Update,
    ) -> SqlResult<()> {
        let written = match &update.from {
            Some(joined) => joined.tables.clone(),
            None => return Ok(()),
        };
        {
            let Update {
                table,
                assignments,
                filter,
                returning,
                from,
                ..
            } = &mut *update;
            let Some(joined) = from else {
                return Ok(());
            };
            let exprs: Vec<&mut Expr> = assignments
                .iter_mut()
                .filter_map(|(_, value)| match value {
                    InsertValue::Expr(expr) => Some(expr),
                    InsertValue::Default => None,
                })
                .collect();
            self.joined_reads(reader, tables, table, joined, exprs, returning, filter)?;
        }
        crate::masked_outputs::mask_update(reader, tables, self.settings, update)?;
        self.written_tables(reader, tables, update, &written)?;
        let Some(joined) = &update.from else {
            return Ok(());
        };
        let main = joined.target_at;
        if let Some(reference) = main.and_then(|at| listed_reference(&written, at)) {
            update.table = reference.clone();
        }
        let mut written_at: Vec<Option<usize>> = Vec::new();
        for at in &joined.assigned_at {
            if !written_at.contains(at) {
                written_at.push(*at);
            }
        }
        let written_columns = |target: Option<usize>| -> Vec<String> {
            update
                .assignments
                .iter()
                .enumerate()
                .filter(|(at, _)| joined.assigned_at.get(*at).copied().flatten().or(main) == target)
                .map(|(_, (name, _))| name.text.clone())
                .collect()
        };
        let main_columns = written_columns(main);
        let mut resolver = self.resolver(reader, tables)?;
        let update_command = crate::row_security::PolicyCommand::Update;
        let mut read = crate::updatable_views::ColumnsRead::of(&update.returning);
        let assigned = update
            .assignments
            .iter()
            .filter_map(|(_, value)| match value {
                InsertValue::Expr(expr) => Some(expr),
                InsertValue::Default => None,
            });
        assigned
            .chain(&update.filter)
            .chain(crate::joined_dml::join_conditions(joined))
            .for_each(|expr| read.add(expr));
        let mut secured = Vec::new();
        secured.extend(resolver.joined_target(
            &mut update.table,
            main,
            update_command,
            Some(&main_columns),
            &read,
        )?);
        resolver.check_version_reads(&update.table, &update.returning)?;
        let target = update.table.name.text.clone();
        resolver.give_part_types(&target, assigned_parts(&mut update.assignments))?;
        for at in written_at.into_iter().flatten() {
            if Some(at) == main {
                continue;
            }
            if let Some(mut reference) = listed_reference(&written, at).cloned() {
                let columns = written_columns(Some(at));
                secured.extend(resolver.joined_target(
                    &mut reference,
                    Some(at),
                    update_command,
                    Some(&columns),
                    &read,
                )?);
            }
        }
        if let Some(joined) = &mut update.from {
            secure_targets(joined, secured);
        }
        Ok(())
    }

    fn joined_delete(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        delete: &mut Delete,
    ) -> SqlResult<()> {
        let Delete {
            table,
            filter,
            returning,
            using,
            ..
        } = delete;
        let Some(joined) = using else {
            return Ok(());
        };
        let written = joined.tables.clone();
        self.joined_reads(reader, tables, table, joined, Vec::new(), returning, filter)?;
        let mut resolver = self.resolver(reader, tables)?;
        let delete_command = crate::row_security::PolicyCommand::Delete;
        let mut read = crate::updatable_views::ColumnsRead::of(returning);
        filter
            .iter()
            .chain(crate::joined_dml::join_conditions(joined))
            .for_each(|expr| read.add(expr));
        let mut secured = Vec::new();
        secured.extend(resolver.joined_target(
            table,
            joined.target_at,
            delete_command,
            None,
            &read,
        )?);
        resolver.check_version_reads(table, returning)?;
        for &at in &joined.more_targets_at {
            if let Some(mut reference) = listed_reference(&written, at).cloned() {
                secured.extend(resolver.joined_target(
                    &mut reference,
                    Some(at),
                    delete_command,
                    None,
                    &read,
                )?);
            }
        }
        secure_targets(joined, secured);
        Ok(())
    }
}

fn enum_members(table: &crate::encoding::TableDefinition, column: &str) -> Option<Vec<String>> {
    table
        .checks
        .iter()
        .filter(|check| check.dialect == crate::Dialect::MySql)
        .filter_map(|check| crate::constraints::parse_check(check).ok())
        .find_map(|expr| match expr.kind {
            ExprKind::InList {
                expr: checked,
                list,
                negated: false,
            } if matches!(&checked.kind, ExprKind::Column { name, .. } if name == column) => list
                .into_iter()
                .map(|member| match member.kind {
                    ExprKind::Literal(crate::ast::Literal::String(text)) => Some(text),
                    _ => None,
                })
                .collect(),
            _ => None,
        })
}
