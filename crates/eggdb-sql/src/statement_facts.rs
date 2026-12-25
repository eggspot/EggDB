//! What a statement would do and where its columns come from, told before it runs: SQLite's
//! authorizer actions and the origins `sqlite3_column_table_name` gives.

use crate::ast::{
    AlterAction, CreateTrigger, Expr, ExprKind, FromClause, InsertSource, InsertValue,
    JoinCondition, Query, SavepointCommand, Select, SelectItem, SetExpr, Statement, TableReference,
};
use crate::encoding::TableDefinition;
use crate::error::SqlResult;
use crate::execute::{Relation, TableCache};
use crate::schemas::{base_name, schema_of};
use crate::store::KeyValueRead;
use std::sync::Arc;

/// One thing a statement would do, by the code SQLite's authorizer gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedAction {
    /// The action: `SQLITE_READ` is 20, and so on.
    pub code: i32,
    /// The action's first argument, such as the table read.
    pub first: Option<String>,
    /// Its second argument, such as the column read.
    pub second: Option<String>,
    /// The database it is in: `main`, `temp` or an attached one.
    pub database: Option<String>,
    /// The view or trigger it is done inside.
    pub inside: Option<String>,
}

/// The column of a table that a column of a result shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ColumnOrigin {
    /// The database.
    pub database: String,
    /// The table.
    pub table: String,
    /// The column.
    pub column: String,
    /// The type the column was declared with, as written.
    pub declared_type: Option<String>,
}

/// What [`crate::Session::statement_facts`] tells of a statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatementFacts {
    /// What it would do, in order.
    pub actions: Vec<AuthorizedAction>,
    /// Where each column of its result comes from, `None` for an expression.
    pub origins: Vec<Option<ColumnOrigin>>,
}

const CREATE_INDEX: i32 = 1;
const CREATE_TABLE: i32 = 2;
const CREATE_TEMP_TABLE: i32 = 4;
const CREATE_TEMP_VIEW: i32 = 6;
const CREATE_TRIGGER: i32 = 7;
const CREATE_VIEW: i32 = 8;
const DELETE: i32 = 9;
const DROP_INDEX: i32 = 10;
const DROP_TABLE: i32 = 11;
const DROP_TRIGGER: i32 = 16;
const DROP_VIEW: i32 = 17;
const INSERT: i32 = 18;
const PRAGMA: i32 = 19;
const READ: i32 = 20;
const SELECT: i32 = 21;
const TRANSACTION: i32 = 22;
const UPDATE: i32 = 23;
const ATTACH: i32 = 24;
const DETACH: i32 = 25;
const ALTER_TABLE: i32 = 26;
const REINDEX: i32 = 27;
const ANALYZE: i32 = 28;
const CREATE_VTABLE: i32 = 29;
const FUNCTION: i32 = 31;
const SAVEPOINT: i32 = 32;
const RECURSIVE: i32 = 33;

struct Source {
    label: String,
    table: Option<Arc<TableDefinition>>,
    name: String,
    columns: Vec<(String, Option<ColumnOrigin>)>,
    read: bool,
}

struct Walker<'r> {
    reader: &'r dyn KeyValueRead,
    cache: &'r mut TableCache,
    facts: StatementFacts,
    common: Vec<(String, Vec<(String, Option<ColumnOrigin>)>)>,
    scopes: Vec<Vec<Source>>,
    inside: Option<String>,
}

fn database_of(name: &str) -> String {
    match schema_of(name) {
        "" | crate::schemas::DEFAULT_SCHEMA => "main".to_owned(),
        schema if schema.starts_with("pg_temp") => "temp".to_owned(),
        schema => schema.to_owned(),
    }
}

impl Walker<'_> {
    fn act(
        &mut self,
        code: i32,
        first: Option<&str>,
        second: Option<&str>,
        database: Option<String>,
    ) {
        self.facts.actions.push(AuthorizedAction {
            code,
            first: first.map(str::to_owned),
            second: second.map(str::to_owned),
            database,
            inside: self.inside.clone(),
        });
    }

    fn declared(&self, table: &TableDefinition) -> SqlResult<Vec<(String, String)>> {
        let Some(schema) = crate::schema::read_table(self.reader, &table.name)? else {
            return Ok(Vec::new());
        };
        let sql = crate::session::kept_create_text(self.reader, &schema)?;
        Ok(crate::sqlite_schema_text::declared_column_types(&sql))
    }

    fn source(&mut self, reference: &TableReference) -> SqlResult<Source> {
        let label = reference
            .alias
            .clone()
            .unwrap_or_else(|| base_name(&reference.name.text).to_owned());
        let mut source = Source {
            label,
            table: None,
            name: String::new(),
            columns: Vec::new(),
            read: false,
        };
        if let Some(derived) = &reference.derived {
            source.columns = self.query(&derived.query)?;
            for (at, name) in derived.column_names.iter().enumerate() {
                if let Some(column) = source.columns.get_mut(at) {
                    column.0.clone_from(&name.text);
                }
            }
            return Ok(source);
        }
        if let Some(generated) = &reference.generated {
            for expr in crate::set_returning::expressions(generated) {
                self.expression(expr);
            }
            return Ok(source);
        }
        let name = &reference.name.text;
        if let Some((_, columns)) = self.common.iter().rev().find(|(common, _)| common == name) {
            source.columns.clone_from(columns);
            return Ok(source);
        }
        let relation = self.cache.relation(self.reader, name)?;
        source.name.clone_from(name);
        match relation {
            Some(Relation::Table(table)) => {
                let declared = self.declared(&table)?;
                source.columns = table
                    .columns
                    .iter()
                    .map(|column| {
                        let written = declared
                            .iter()
                            .find(|(name, _)| name.eq_ignore_ascii_case(&column.name));
                        let origin = ColumnOrigin {
                            database: database_of(&table.name),
                            table: base_name(&table.name).to_owned(),
                            column: written
                                .map_or_else(|| column.name.clone(), |(name, _)| name.clone()),
                            declared_type: written
                                .map(|(_, text)| text.clone())
                                .filter(|text| !text.is_empty()),
                        };
                        (column.name.clone(), Some(origin))
                    })
                    .collect();
                source.table = Some(table);
            }
            Some(Relation::View(view)) => {
                let origins = self.view_origins(&view.name, &view.query)?;
                source.columns = view
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(at, column)| (column.name.clone(), origins.get(at).cloned().flatten()))
                    .collect();
            }
            None => {}
        }
        Ok(source)
    }

    fn view_origins(&mut self, name: &str, query: &str) -> SqlResult<Vec<Option<ColumnOrigin>>> {
        let Ok(tokens) = crate::lexer::tokenize_in(query, crate::Dialect::Sqlite) else {
            return Ok(Vec::new());
        };
        let mut parser =
            crate::parser::Parser::new(query, &tokens).in_dialect(crate::Dialect::Sqlite);
        let Ok(statement) = parser.statement() else {
            return Ok(Vec::new());
        };
        let outer = self.inside.replace(base_name(name).to_owned());
        let scopes = std::mem::take(&mut self.scopes);
        let columns = match &statement {
            Statement::Select(select) => self.select(select),
            Statement::Query(query) => self.query(query),
            _ => Ok(Vec::new()),
        };
        self.scopes = scopes;
        self.inside = outer;
        Ok(columns?.into_iter().map(|(_, origin)| origin).collect())
    }

    fn query(&mut self, query: &Query) -> SqlResult<Vec<(String, Option<ColumnOrigin>)>> {
        let known = self.common.len();
        for common in &query.with {
            if query.recursive {
                self.act(RECURSIVE, None, None, None);
                self.common.push((common.name.text.clone(), Vec::new()));
            }
            let mut columns = self.query(&common.query)?;
            for (at, name) in common.column_names.iter().enumerate() {
                if let Some(column) = columns.get_mut(at) {
                    column.0.clone_from(&name.text);
                }
            }
            if query.recursive {
                self.common.pop();
            }
            self.common.push((common.name.text.clone(), columns));
        }
        let columns = self.body(&query.body)?;
        let rest: Vec<&Expr> = query
            .order_by
            .iter()
            .map(|item| &item.expr)
            .chain(&query.limit)
            .chain(&query.offset)
            .collect();
        for expr in rest {
            self.expression(expr);
        }
        self.common.truncate(known);
        Ok(columns)
    }

    fn body(&mut self, body: &SetExpr) -> SqlResult<Vec<(String, Option<ColumnOrigin>)>> {
        match body {
            SetExpr::Select(select) => self.select(select),
            SetExpr::Query(query) => self.query(query),
            SetExpr::Operation(operation) => {
                let columns = self.body(&operation.left)?;
                self.body(&operation.right)?;
                Ok(columns)
            }
        }
    }

    fn from(&mut self, from: &FromClause) -> SqlResult<Vec<Source>> {
        let mut sources = vec![self.source(&from.first)?];
        for join in &from.joins {
            sources.push(self.source(&join.table)?);
        }
        Ok(sources)
    }

    fn select(&mut self, select: &Select) -> SqlResult<Vec<(String, Option<ColumnOrigin>)>> {
        self.act(SELECT, None, None, None);
        let sources = match &select.from {
            Some(from) => self.from(from)?,
            None => Vec::new(),
        };
        self.scopes.push(sources);
        let mut columns = Vec::new();
        for item in &select.items {
            match item {
                SelectItem::Wildcard { qualifier, .. } => {
                    columns.extend(self.wildcard(qualifier.as_deref()));
                }
                SelectItem::Expr { expr, alias } => {
                    let origin = self.expression(expr);
                    let name = alias
                        .clone()
                        .unwrap_or_else(|| crate::eval::output_name(expr));
                    columns.push((name, origin));
                }
            }
        }
        let mut others: Vec<&Expr> = select
            .filter
            .iter()
            .chain(&select.group_by)
            .chain(&select.having)
            .chain(select.order_by.iter().map(|item| &item.expr))
            .chain(&select.limit)
            .chain(&select.offset)
            .collect();
        if let Some(from) = &select.from {
            others.extend(from.joins.iter().filter_map(|join| match &join.condition {
                JoinCondition::On(condition) => Some(condition),
                _ => None,
            }));
        }
        for expr in others {
            self.expression(expr);
        }
        if let Some(sources) = self.scopes.pop() {
            for source in sources
                .iter()
                .filter(|source| !source.read && !source.name.is_empty())
            {
                self.act(
                    READ,
                    Some(base_name(&source.name)),
                    Some(""),
                    Some(database_of(&source.name)),
                );
            }
        }
        Ok(columns)
    }

    fn wildcard(&mut self, qualifier: Option<&str>) -> Vec<(String, Option<ColumnOrigin>)> {
        let mut reads = Vec::new();
        let mut columns = Vec::new();
        if let Some(scope) = self.scopes.last_mut() {
            for source in scope.iter_mut() {
                if qualifier.is_some_and(|qualifier| !qualifier.eq_ignore_ascii_case(&source.label))
                {
                    continue;
                }
                for (name, origin) in &source.columns {
                    columns.push((name.clone(), origin.clone()));
                    if !source.name.is_empty() {
                        reads.push((source.name.clone(), name.clone()));
                    }
                }
                source.read = true;
            }
        }
        for (table, column) in reads {
            self.act(
                READ,
                Some(base_name(&table)),
                Some(&column),
                Some(database_of(&table)),
            );
        }
        columns
    }

    fn column(&mut self, qualifier: Option<&str>, name: &str) -> Option<ColumnOrigin> {
        let mut found = None;
        'scopes: for scope in self.scopes.iter_mut().rev() {
            for source in scope.iter_mut() {
                if qualifier.is_some_and(|qualifier| !qualifier.eq_ignore_ascii_case(&source.label))
                {
                    continue;
                }
                let place = source
                    .columns
                    .iter()
                    .position(|(column, _)| column.eq_ignore_ascii_case(name))
                    .or_else(|| {
                        source
                            .table
                            .as_ref()
                            .and_then(|table| table.column_index(name))
                    });
                let is_rowid = crate::system_columns::SQLITE_ROWIDS.contains(&name);
                if place.is_none() && !(is_rowid && source.table.is_some()) {
                    continue;
                }
                source.read = true;
                let column = place.and_then(|place| source.columns.get(place));
                let shown = column.map_or_else(|| "ROWID".to_owned(), |(name, _)| name.clone());
                found = Some((
                    source.name.clone(),
                    shown,
                    column.and_then(|(_, origin)| origin.clone()),
                ));
                break 'scopes;
            }
        }
        let (table, column, origin) = found?;
        if !table.is_empty() {
            self.act(
                READ,
                Some(base_name(&table)),
                Some(&column),
                Some(database_of(&table)),
            );
        }
        origin
    }

    fn expression(&mut self, expr: &Expr) -> Option<ColumnOrigin> {
        match &expr.kind {
            ExprKind::Column { qualifier, name } => return self.column(qualifier.as_deref(), name),
            ExprKind::Subquery(subquery) => {
                let _ = self.query(&subquery.query);
            }
            ExprKind::Function { name, .. } if name != "collate" => self.function(name),
            ExprKind::SqliteFunction { name, .. } => self.function(name),
            ExprKind::Aggregate { function, .. } => self.function(function.name()),
            _ => {}
        }
        for child in crate::eval::children(expr) {
            self.expression(child);
        }
        None
    }

    fn function(&mut self, name: &str) {
        let shown = name
            .strip_prefix("sqlite_math_")
            .or_else(|| name.strip_prefix("sqlite_"))
            .unwrap_or(name);
        if !shown.starts_with('\u{2}') {
            self.act(FUNCTION, None, Some(shown), None);
        }
    }

    fn assigned(&mut self, value: &InsertValue) {
        if let InsertValue::Expr(expr) = value {
            self.expression(expr);
        }
    }

    fn returning(&mut self, items: Option<&Vec<SelectItem>>) -> Vec<Option<ColumnOrigin>> {
        let mut origins = Vec::new();
        for item in items.into_iter().flatten() {
            match item {
                SelectItem::Wildcard { qualifier, .. } => origins.extend(
                    self.wildcard(qualifier.as_deref())
                        .into_iter()
                        .map(|(_, origin)| origin),
                ),
                SelectItem::Expr { expr, .. } => {
                    let origin = self.expression(expr);
                    origins.push(origin);
                }
            }
        }
        origins
    }

    fn catalog_change(&mut self, code: i32, name: &str, second: Option<&str>) {
        let database = database_of(name);
        self.act(INSERT, Some("sqlite_master"), None, Some(database.clone()));
        self.act(code, Some(base_name(name)), second, Some(database));
    }

    fn statement(&mut self, statement: &Statement) -> SqlResult<()> {
        match statement {
            Statement::Select(select) => {
                let columns = self.select(select)?;
                self.facts.origins = columns.into_iter().map(|(_, origin)| origin).collect();
            }
            Statement::Query(query) => {
                let columns = self.query(query)?;
                self.facts.origins = columns.into_iter().map(|(_, origin)| origin).collect();
            }
            Statement::Insert(insert) => {
                let name = insert.table.name.text.clone();
                self.act(
                    INSERT,
                    Some(base_name(&name)),
                    None,
                    Some(database_of(&name)),
                );
                match &insert.source {
                    InsertSource::Query(query) => {
                        self.query(query)?;
                    }
                    InsertSource::Values(rows) => {
                        for value in rows.iter().flatten() {
                            self.assigned(value);
                        }
                    }
                    InsertSource::DefaultValues => {}
                }
                if insert.returning.is_some() {
                    let source = self.source(&insert.table)?;
                    self.scopes.push(vec![source]);
                    self.facts.origins = self.returning(insert.returning.as_ref());
                    self.scopes.pop();
                }
            }
            Statement::Update(update) => {
                let name = update.table.name.text.clone();
                let mut sources = vec![self.source(&update.table)?];
                if let Some(from) = &update.from {
                    sources.extend(self.from(&from.tables)?);
                }
                self.scopes.push(sources);
                for (column, value) in &update.assignments {
                    self.assigned(value);
                    self.act(
                        UPDATE,
                        Some(base_name(&name)),
                        Some(&column.text),
                        Some(database_of(&name)),
                    );
                }
                if let Some(filter) = &update.filter {
                    self.expression(filter);
                }
                self.facts.origins = self.returning(update.returning.as_ref());
                self.scopes.pop();
            }
            Statement::Delete(delete) => {
                let name = delete.table.name.text.clone();
                self.act(
                    DELETE,
                    Some(base_name(&name)),
                    None,
                    Some(database_of(&name)),
                );
                let source = self.source(&delete.table)?;
                self.scopes.push(vec![source]);
                if let Some(filter) = &delete.filter {
                    self.expression(filter);
                }
                self.facts.origins = self.returning(delete.returning.as_ref());
                self.scopes.pop();
            }
            Statement::With(with) => self.statement(&with.body)?,
            Statement::CreateTable(create) => {
                let is_virtual = create
                    .sqlite_text
                    .as_deref()
                    .is_some_and(crate::sqlite_virtual_tables::is_virtual);
                let code = match (is_virtual, create.temporary.is_some()) {
                    (true, _) => CREATE_VTABLE,
                    (false, true) => CREATE_TEMP_TABLE,
                    (false, false) => CREATE_TABLE,
                };
                self.catalog_change(code, &create.name.text, None);
            }
            Statement::CreateTableAs(create) => {
                self.catalog_change(CREATE_TABLE, &create.name.text, None);
                self.statement(&create.query)?;
                self.facts.origins.clear();
            }
            Statement::CreateIndex(create) => {
                let table = create.table.text.clone();
                let index = create
                    .index
                    .name
                    .as_ref()
                    .map(|name| name.text.clone())
                    .unwrap_or_default();
                self.catalog_change(CREATE_INDEX, &index, Some(base_name(&table)));
                self.act(REINDEX, Some(&index), None, Some(database_of(&table)));
            }
            Statement::CreateView(create) => {
                let code = if create.temporary {
                    CREATE_TEMP_VIEW
                } else {
                    CREATE_VIEW
                };
                self.catalog_change(code, &create.name.text, None);
            }
            Statement::CreateTrigger(create) => {
                let CreateTrigger { name, table, .. } = create.as_ref();
                let table = table.text.clone();
                self.catalog_change(CREATE_TRIGGER, &name.text, Some(base_name(&table)));
            }
            Statement::DropTable { names, .. } => self.dropped(DROP_TABLE, names),
            Statement::DropView { names, .. } => self.dropped(DROP_VIEW, names),
            Statement::DropIndex(drop) => {
                for name in &drop.names {
                    self.act(DELETE, Some("sqlite_master"), None, Some("main".to_owned()));
                    self.act(
                        DROP_INDEX,
                        Some(base_name(&name.text)),
                        None,
                        Some("main".to_owned()),
                    );
                }
            }
            Statement::DropTrigger(drop) => {
                self.act(DELETE, Some("sqlite_master"), None, Some("main".to_owned()));
                for name in &drop.names {
                    self.act(
                        DROP_TRIGGER,
                        Some(&name.name.text),
                        None,
                        Some("main".to_owned()),
                    );
                }
            }
            Statement::AlterTable(alter) => {
                let name = alter.name.text.clone();
                self.act(
                    ALTER_TABLE,
                    Some(&database_of(&name)),
                    Some(base_name(&name)),
                    None,
                );
                if alter
                    .actions
                    .iter()
                    .any(|action| matches!(action, AlterAction::DropColumn { .. }))
                {
                    self.act(
                        UPDATE,
                        Some("sqlite_master"),
                        Some("sql"),
                        Some(database_of(&name)),
                    );
                }
            }
            Statement::Pragma(pragma) => {
                self.act(PRAGMA, Some(&pragma.name), pragma.argument.as_deref(), None);
            }
            Statement::Begin { .. } => self.act(TRANSACTION, Some("BEGIN"), None, None),
            Statement::Commit => self.act(TRANSACTION, Some("COMMIT"), None, None),
            Statement::Rollback => self.act(TRANSACTION, Some("ROLLBACK"), None, None),
            Statement::Savepoint(command) => {
                let (word, name) = match command {
                    SavepointCommand::Set(name) => ("BEGIN", name),
                    SavepointCommand::RollbackTo(name) => ("ROLLBACK", name),
                    SavepointCommand::Release(name) => ("RELEASE", name),
                };
                self.act(SAVEPOINT, Some(word), Some(&name.text), None);
            }
            Statement::Attach { path, .. } => self.act(ATTACH, Some(path), None, None),
            Statement::Detach(name) => self.act(DETACH, Some(&name.text), None, None),
            Statement::Reindex(_) => self.act(REINDEX, None, None, Some("main".to_owned())),
            Statement::Analyze(names) if names.is_empty() => self.act(ANALYZE, None, None, None),
            Statement::Analyze(names) => {
                for name in names {
                    self.act(
                        ANALYZE,
                        Some(base_name(&name.text)),
                        None,
                        Some(database_of(&name.text)),
                    );
                }
            }
            Statement::Explain(explain) => self.statement(&explain.statement)?,
            _ => {}
        }
        Ok(())
    }

    fn dropped(&mut self, code: i32, names: &[crate::ast::Name]) {
        for name in names {
            let database = database_of(&name.text);
            self.act(DELETE, Some("sqlite_master"), None, Some(database.clone()));
            self.act(code, Some(base_name(&name.text)), None, Some(database));
        }
    }
}

pub(crate) fn facts_of(
    reader: &dyn KeyValueRead,
    cache: &mut TableCache,
    statement: &Statement,
) -> SqlResult<StatementFacts> {
    let mut walker = Walker {
        reader,
        cache,
        facts: StatementFacts::default(),
        common: Vec::new(),
        scopes: Vec::new(),
        inside: None,
    };
    walker.statement(statement)?;
    Ok(walker.facts)
}

/// Reads NULL in place of the columns `hidden` names, each a table and a column, wherever the
/// statement reads them.
pub(crate) fn hide_columns(
    reader: &dyn KeyValueRead,
    cache: &mut TableCache,
    statement: &mut Statement,
    hidden: &[(String, String)],
) -> SqlResult<()> {
    let mut labels: Vec<(String, String)> = Vec::new();
    collect_labels(statement, &mut labels);
    let mut columns_of: Vec<(String, String)> = Vec::new();
    for (label, table) in &labels {
        if let Some(definition) = cache.table(reader, table)? {
            for column in &definition.columns {
                let is_hidden = hidden.iter().any(|(hidden_table, hidden_column)| {
                    hidden_table.eq_ignore_ascii_case(base_name(table))
                        && hidden_column.eq_ignore_ascii_case(&column.name)
                });
                if is_hidden {
                    columns_of.push((label.clone(), column.name.clone()));
                }
            }
        }
    }
    let mut replacement = |expr: &Expr| {
        let ExprKind::Column { qualifier, name } = &expr.kind else {
            return None;
        };
        columns_of
            .iter()
            .any(|(label, column)| {
                column.eq_ignore_ascii_case(name)
                    && qualifier
                        .as_deref()
                        .is_none_or(|qualifier| qualifier.eq_ignore_ascii_case(label))
            })
            .then(|| Expr {
                kind: ExprKind::Literal(crate::ast::Literal::Null),
                position: expr.position,
            })
    };
    match statement {
        Statement::Select(select) => {
            crate::expression_walk::replace_in_select(select, &mut replacement)
        }
        Statement::Query(query) => {
            crate::expression_walk::replace_in_query(query, &mut replacement)
        }
        _ => {}
    }
    Ok(())
}

fn collect_labels(statement: &Statement, labels: &mut Vec<(String, String)>) {
    fn of_from(from: &FromClause, labels: &mut Vec<(String, String)>) {
        for reference in
            std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
        {
            match &reference.derived {
                Some(derived) => of_query(&derived.query, labels),
                None => {
                    let name = reference.name.text.clone();
                    let label = reference
                        .alias
                        .clone()
                        .unwrap_or_else(|| base_name(&name).to_owned());
                    labels.push((label, name));
                }
            }
        }
    }
    fn of_body(body: &SetExpr, labels: &mut Vec<(String, String)>) {
        match body {
            SetExpr::Select(select) => {
                if let Some(from) = &select.from {
                    of_from(from, labels);
                }
            }
            SetExpr::Query(query) => of_query(query, labels),
            SetExpr::Operation(operation) => {
                of_body(&operation.left, labels);
                of_body(&operation.right, labels);
            }
        }
    }
    fn of_query(query: &Query, labels: &mut Vec<(String, String)>) {
        for common in &query.with {
            of_query(&common.query, labels);
        }
        of_body(&query.body, labels);
    }
    match statement {
        Statement::Select(select) => {
            if let Some(from) = &select.from {
                of_from(from, labels);
            }
        }
        Statement::Query(query) => of_query(query, labels),
        _ => {}
    }
}
