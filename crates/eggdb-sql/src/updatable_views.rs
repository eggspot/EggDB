use crate::ast::{
    ConflictTarget, Delete, Expr, ExprKind, FromClause, Insert, InsertSource, InsertValue,
    JoinCondition, JoinedTables, MergeInsertAction, MergeStatement, Name, OnDuplicate, Query,
    RowSecurityConditions, SelectItem, SetExpr, TableReference, Update,
};
use crate::encoding::{CheckOption, ViewDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::children_mut;
use crate::execute::{self, Relation, TableCache};
use crate::row_versions::{is_version, needs_qualifier, relabelled};
use crate::schemas::{base_name, display};
use crate::session::{OutputColumn, QueryResult};
use crate::statement_image::RowsRead;
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;

const MOST_VIEW_LEVELS: usize = 32;
const CHECK_LABEL: &str = "\u{2}check option";

struct Level {
    view: String,
    label: String,
    base: TableReference,
    base_label: String,
    columns: Vec<(String, Expr)>,
    condition: Option<Expr>,
    check: Option<CheckOption>,
    invoker: bool,
    defaults: Vec<(String, Expr)>,
}

/// The columns a statement reads of the view it changes: all of them when it asks for `*`, or
/// reads through a subquery, which may name any of them.
#[derive(Debug, Default)]
pub(crate) struct ColumnsRead {
    names: Vec<String>,
    every: bool,
}

impl ColumnsRead {
    pub(crate) fn of(returning: &Option<Vec<SelectItem>>) -> Self {
        let mut read = Self::default();
        for item in returning.iter().flatten() {
            match item {
                SelectItem::Expr { expr, .. } => read.add(expr),
                SelectItem::Wildcard { .. } => read.every = true,
            }
        }
        read
    }

    pub(crate) fn add(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Column { name, .. } => self.names.push(name.clone()),
            ExprKind::Subquery(_) => self.every = true,
            _ => {}
        }
        for child in crate::eval::children(expr) {
            self.add(child);
        }
    }

    fn reads(&self, column: &str) -> bool {
        self.every || self.names.iter().any(|name| name == column)
    }
}

/// A table or view under a view whose use is checked, with the columns the statement writes and
/// reads there: under a `security_invoker` view for the caller, and under one a role owns for its
/// owner.
pub(crate) struct UsedUnderView {
    /// The role whose privileges count; `None` for the caller's.
    pub(crate) owner: Option<String>,
    pub(crate) table: String,
    pub(crate) written: Vec<String>,
    pub(crate) read: Vec<String>,
}

/// What a statement that changes `target` uses under each `security_invoker` view, and each view
/// a role owns, that it goes through. Empty when an `INSTEAD OF` trigger does the work: the trigger's own statements are
/// checked when they run.
pub(crate) fn tables_used_under_views(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    event: crate::triggers::TriggerEvent,
    written: &[String],
    read: &ColumnsRead,
) -> SqlResult<Vec<UsedUnderView>> {
    if !is_view(reader, tables, target)?
        || crate::triggers::has_instead_of(reader, &target.name.text, event)?
    {
        return Ok(Vec::new());
    }
    let Ok(levels) = chain(reader, tables, target, "change") else {
        return Ok(Vec::new());
    };
    let mut written = written.to_vec();
    let mut read = ColumnsRead {
        names: read.names.clone(),
        every: read.every,
    };
    let mut used = Vec::new();
    for level in &levels {
        let mut below = ColumnsRead::default();
        for (_, base) in level.columns.iter().filter(|(name, _)| read.reads(name)) {
            below.add(base);
        }
        if event != crate::triggers::TriggerEvent::Insert
            && let Some(condition) = &level.condition
        {
            below.add(condition);
        }
        written = written
            .iter()
            .filter_map(|name| level.columns.iter().find(|(column, _)| column == name))
            .filter_map(|(_, base)| updatable_column(base, &level.base_label))
            .collect();
        read = below;
        let owner = match level.invoker {
            true => None,
            false => crate::roles::owner_of(reader, &level.view)?,
        };
        if level.invoker || owner.is_some() {
            used.push(UsedUnderView {
                owner,
                table: level.base.name.text.clone(),
                written: written.clone(),
                read: read.names.clone(),
            });
        }
    }
    Ok(used)
}

pub(crate) fn is_view(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
) -> SqlResult<bool> {
    if target.derived.is_some() || target.generated.is_some() {
        return Ok(false);
    }
    Ok(matches!(
        tables
            .relation(reader, &target.name.text)
            .map_err(|error| error.at_if_unplaced(target.name.position))?,
        Some(Relation::View(_))
    ))
}

fn not_automatically_updatable(view: &str, verb: &str, detail: &str) -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("cannot {verb} view \"{}\"", display(view)),
    )
    .with_detail(detail)
    .with_hint("Change the view's table directly, or make the view select straight from one table.")
}

fn not_updatable_column(verb: &str, column: &str, view: &str, position: usize) -> SqlError {
    SqlError::not_supported(format!(
        "cannot {verb} column \"{column}\" of view \"{}\"",
        display(view)
    ))
    .with_detail("View columns that are not columns of their base relation are not updatable.")
    .at(position)
}

fn missing_column(column: &str, view: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_COLUMN,
        format!(
            "column \"{column}\" of relation \"{}\" does not exist",
            display(view)
        ),
    )
    .at(position)
}

fn column_expr(label: &str, name: &str, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Column {
            qualifier: Some(label.to_owned()),
            name: name.to_owned(),
        },
        position,
    }
}

/// `expr` of a view with its columns named by `label`, the table the view selects from.
fn qualified(mut expr: Expr, label: &str) -> Expr {
    fn qualify(expr: &mut Expr, label: &str) {
        if let ExprKind::Column { qualifier, .. } = &mut expr.kind
            && qualifier.is_none()
        {
            *qualifier = Some(label.to_owned());
        }
        for child in children_mut(expr) {
            qualify(child, label);
        }
    }
    qualify(&mut expr, label);
    expr
}

const NOT_SINGLE: &str =
    "Views that do not select from a single table or view are not automatically updatable.";

/// The `SELECT` of a view whose rows are rows of one table or view, or why they are not.
fn single_table_select(query: &crate::ast::Query) -> Result<&crate::ast::Select, &'static str> {
    if !query.with.is_empty() {
        return Err("Views containing WITH are not automatically updatable.");
    }
    if query.limit.is_some() || query.offset.is_some() {
        return Err("Views containing LIMIT or OFFSET are not automatically updatable.");
    }
    let SetExpr::Select(select) = &query.body else {
        return Err(
            "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.",
        );
    };
    if select.removes_duplicates() {
        return Err("Views containing DISTINCT are not automatically updatable.");
    }
    if !select.group_by.is_empty() {
        return Err("Views containing GROUP BY are not automatically updatable.");
    }
    if select.having.is_some() {
        return Err("Views containing HAVING are not automatically updatable.");
    }
    if select.limit.is_some() || select.offset.is_some() || select.source_row_limit.is_some() {
        return Err("Views containing LIMIT or OFFSET are not automatically updatable.");
    }
    if crate::aggregate::is_aggregate_query(select) {
        return Err("Views that return aggregate functions are not automatically updatable.");
    }
    if crate::set_returning::select_needs_expansion(select) {
        return Err(
            "Views that return window functions or set-returning functions are not automatically updatable.",
        );
    }
    match &select.from {
        Some(from) if from.joins.is_empty() && from.first.generated.is_none() => Ok(select),
        _ => Err(NOT_SINGLE),
    }
}

/// The table or view an automatically updatable view selects from, as the view names it, and
/// each column of the view with the column of that table it is, if it is one.
pub(crate) struct UpdatableShape {
    pub(crate) base: String,
    pub(crate) columns: Vec<(String, Option<String>)>,
}

/// What a statement that changes `view` would change, without reading the store; `None` when
/// the view is not automatically updatable. `columns_of` lists the columns of a table or view.
pub(crate) fn updatable_shape(
    view: &ViewDefinition,
    columns_of: &dyn Fn(&str) -> Option<Vec<String>>,
) -> Option<UpdatableShape> {
    let (query, _) =
        crate::name_resolution::parse_view(view, None, crate::parser::Nesting::default()).ok()?;
    let select = single_table_select(&query).ok()?;
    let first = &select.from.as_ref()?.first;
    if first.derived.is_some() {
        return None;
    }
    let base = first.name.text.clone();
    let base_columns = columns_of(&base)?;
    let label = first
        .alias
        .clone()
        .unwrap_or_else(|| base_name(&base).to_owned());
    let mut origins = Vec::with_capacity(view.columns.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard { .. } => origins.extend(base_columns.iter().cloned().map(Some)),
            SelectItem::Expr { expr, .. } => {
                origins.push(
                    updatable_column(expr, &label).filter(|column| base_columns.contains(column)),
                );
            }
        }
    }
    let columns = view
        .columns
        .iter()
        .map(|column| column.name.clone())
        .zip(origins)
        .collect();
    Some(UpdatableShape { base, columns })
}

fn view_level(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    view: &ViewDefinition,
    label: String,
    verb: &str,
) -> SqlResult<Level> {
    if crate::constraints::current_dialect() == crate::dialect::Dialect::Sqlite {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("cannot modify {} because it is a view", display(&view.name)),
        )
        .with_sqlite_code(1));
    }
    let (mut query, _) =
        crate::name_resolution::parse_view(view, None, crate::parser::Nesting::default())?;
    crate::name_resolution::resolve_view_body(
        reader,
        tables,
        &view.name,
        &mut query,
        view.search_path.clone(),
        None,
    )?;
    let refused = |detail: &str| not_automatically_updatable(&view.name, verb, detail);
    let select = single_table_select(&query).map_err(refused)?;
    let Some(from) = &select.from else {
        return Err(refused(NOT_SINGLE));
    };
    let first = &from.first;
    let base_name_text = first.name.text.clone();
    let relation = tables.relation(reader, &base_name_text)?;
    let base_columns: Vec<String> = match &relation {
        Some(Relation::Table(table)) if first.derived.is_none() => table
            .columns
            .iter()
            .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
            .map(|column| column.name.clone())
            .collect(),
        Some(Relation::View(inner)) => inner
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect(),
        _ => return Err(refused(NOT_SINGLE)),
    };
    let base_label = first
        .alias
        .clone()
        .unwrap_or_else(|| base_name_text.clone());
    let position = first.name.position;
    let mut outputs = Vec::with_capacity(view.columns.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard { .. } => outputs.extend(
                base_columns
                    .iter()
                    .map(|name| column_expr(&base_label, name, position)),
            ),
            SelectItem::Expr { expr, .. } => outputs.push(qualified(expr.clone(), &base_label)),
        }
    }
    let columns = view
        .columns
        .iter()
        .zip(outputs)
        .map(|(column, expr)| (column.name.clone(), expr))
        .collect();
    let condition = select
        .filter
        .clone()
        .map(|filter| qualified(filter, &base_label));
    let mut defaults = Vec::with_capacity(view.column_defaults.len());
    for (column, text) in &view.column_defaults {
        if let Some(column) = view.columns.get(*column) {
            defaults.push((column.name.clone(), view_default(text)?));
        }
    }
    Ok(Level {
        view: view.name.clone(),
        label,
        base: TableReference {
            only: first.only,
            ..TableReference::named(first.name.clone(), Some(base_label.clone()))
        },
        base_label,
        columns,
        condition,
        check: view.check_option,
        invoker: view.security_invoker,
        defaults,
    })
}

/// The expression `ALTER VIEW ... ALTER COLUMN ... SET DEFAULT` stored as `text`.
pub(crate) fn view_default(text: &str) -> SqlResult<Expr> {
    crate::row_security::condition_expression(text, &crate::pg_catalog::statement_settings())
}

fn position_of(columns: &[Name], name: &str) -> Option<usize> {
    columns.iter().position(|column| column.text == name)
}

/// Gives the columns an `INSERT` into the view leaves out, or asks the default of, the view's own
/// defaults, which come before those of the table under it.
fn fill_view_defaults(statement: &mut Insert, level: &Level) {
    if level.defaults.is_empty() {
        return;
    }
    let position = statement.table.name.position;
    if matches!(statement.source, InsertSource::DefaultValues) {
        statement.source = InsertSource::Values(vec![Vec::new()]);
        statement.columns = Some(Vec::new());
    }
    let columns = statement.columns.get_or_insert_with(Vec::new);
    if let InsertSource::Values(rows) = &mut statement.source {
        for (name, default) in &level.defaults {
            let Some(at) = position_of(columns, name) else {
                continue;
            };
            for value in rows.iter_mut().filter_map(|row| row.get_mut(at)) {
                if matches!(value, InsertValue::Default) {
                    *value = InsertValue::Expr(default.clone());
                }
            }
        }
    }
    let missing: Vec<&(String, Expr)> = level
        .defaults
        .iter()
        .filter(|(name, _)| position_of(columns, name).is_none())
        .collect();
    if missing.is_empty() {
        return;
    }
    columns.extend(missing.iter().map(|(name, _)| Name {
        text: name.clone(),
        position,
    }));
    match &mut statement.source {
        InsertSource::Values(rows) => {
            for row in rows {
                row.extend(
                    missing
                        .iter()
                        .map(|(_, default)| InsertValue::Expr(default.clone())),
                );
            }
        }
        InsertSource::Query(query) => {
            let rows =
                crate::joined_dml::derived_query(query.as_ref().clone(), "\u{2}inserted", position);
            let mut items = vec![SelectItem::Wildcard {
                qualifier: None,
                position,
            }];
            items.extend(missing.iter().map(|(name, default)| SelectItem::Expr {
                expr: default.clone(),
                alias: Some(name.clone()),
            }));
            let from = FromClause {
                first: rows,
                joins: Vec::new(),
            };
            let select = crate::joined_dml::every_column_select(from, items, None);
            **query = Query::of_select(select, position);
        }
        InsertSource::DefaultValues => {}
    }
}

fn chain(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    verb: &str,
) -> SqlResult<Vec<Level>> {
    let mut levels: Vec<Level> = Vec::new();
    let mut name = target.name.text.clone();
    let mut label = target
        .alias
        .clone()
        .unwrap_or_else(|| base_name(&target.name.text).to_owned());
    loop {
        let relation = tables
            .relation(reader, &name)
            .map_err(|error| error.at_if_unplaced(target.name.position))?;
        let Some(Relation::View(view)) = relation else {
            return Ok(levels);
        };
        if levels.len() >= MOST_VIEW_LEVELS {
            return Err(SqlError::new(
                SqlState::STATEMENT_TOO_COMPLEX,
                format!("a statement can change a table through at most {MOST_VIEW_LEVELS} views"),
            )
            .at(target.name.position));
        }
        let level = view_level(reader, tables, &view, label, verb)
            .map_err(|error| error.at_if_unplaced(target.name.position))?;
        name = level.base.name.text.clone();
        label = level.base_label.clone();
        levels.push(level);
    }
}

fn updatable_column(expr: &Expr, base_label: &str) -> Option<String> {
    match &expr.kind {
        ExprKind::Column { qualifier, name }
            if qualifier
                .as_deref()
                .is_none_or(|qualifier| qualifier == base_label) =>
        {
            Some(name.clone())
        }
        _ => None,
    }
}

/// `base` with every column of its table replaced by what `replacement` makes of its name.
fn with_base_columns(
    base: &Expr,
    level: &Level,
    replacement: &dyn Fn(&str, usize) -> Expr,
) -> Expr {
    let mut replaced = base.clone();
    crate::expression_walk::replace(&mut replaced, &mut |part| match &part.kind {
        ExprKind::Column {
            qualifier: Some(qualifier),
            name,
        } if *qualifier == level.base_label => Some(replacement(name, part.position)),
        _ => None,
    });
    replaced
}

/// The column of `ON DUPLICATE KEY UPDATE`'s `VALUES(column)`, which `excluded.column` also
/// becomes: the value proposed for insertion.
fn proposed_column(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Function { name, arguments } if name == "values" => match arguments.as_slice() {
            [
                Expr {
                    kind: ExprKind::Column { name, .. },
                    ..
                },
            ] => Some(name),
            _ => None,
        },
        _ => None,
    }
}

fn proposed(name: &str, position: usize) -> Expr {
    let column = Expr {
        kind: ExprKind::Column {
            qualifier: None,
            name: name.to_owned(),
        },
        position,
    };
    Expr {
        kind: ExprKind::Function {
            name: "values".to_owned(),
            arguments: vec![column],
        },
        position,
    }
}

/// What `expr` stands for in the relation `level` selects from, when it names a column of the
/// view: of its row, or of the row before the change, after it or proposed for insertion.
fn base_expression(expr: &Expr, level: &Level, qualified_only: bool) -> Option<Expr> {
    let base_of = |name: &str| {
        level
            .columns
            .iter()
            .find(|(column, _)| column == name)
            .map(|(_, base)| base)
    };
    let mut base = match (&expr.kind, proposed_column(expr)) {
        (_, Some(name)) => with_base_columns(base_of(name)?, level, &proposed),
        (
            ExprKind::Column {
                qualifier: None,
                name,
            },
            _,
        ) if !qualified_only => base_of(name)?.clone(),
        (
            ExprKind::Column {
                qualifier: Some(qualifier),
                name,
            },
            _,
        ) if *qualifier == level.label => base_of(name)?.clone(),
        (
            ExprKind::Column {
                qualifier: Some(qualifier),
                name,
            },
            _,
        ) if needs_qualifier(qualifier) => under_label(base_of(name)?, level, qualifier),
        _ => return None,
    };
    base.position = expr.position;
    Some(base)
}

/// `base` with the columns of its table read from the version of the row `label` names.
fn under_label(base: &Expr, level: &Level, label: &str) -> Expr {
    let mut replaced = base.clone();
    crate::expression_walk::replace(&mut replaced, &mut |part| {
        relabelled(part, &level.base_label, label)
    });
    replaced
}

fn map(expr: &mut Expr, level: &Level) {
    if let Some(base) = base_expression(expr, level, false) {
        *expr = base;
        return;
    }
    if let ExprKind::Subquery(subquery) = &mut expr.kind {
        crate::expression_walk::replace_in_query(&mut subquery.query, &mut |part| {
            base_expression(part, level, true)
        });
    }
    for child in children_mut(expr) {
        map(child, level);
    }
}

fn mapped(mut expr: Expr, level: &Level) -> Expr {
    map(&mut expr, level);
    expr
}

/// The assignments to columns of the view as assignments to columns of its base relation.
fn mapped_assignments(
    assignments: Vec<(Name, InsertValue)>,
    level: &Level,
    verb: &str,
) -> SqlResult<Vec<(Name, InsertValue)>> {
    assignments
        .into_iter()
        .map(|(name, value)| {
            let base = base_column(&name, level, verb)?;
            let value = match value {
                InsertValue::Expr(expr) => InsertValue::Expr(mapped(expr, level)),
                InsertValue::Default => InsertValue::Default,
            };
            Ok((base, value))
        })
        .collect()
}

/// The column of the base relation that the view's column `name` shows.
fn base_column(name: &Name, level: &Level, verb: &str) -> SqlResult<Name> {
    let (_, column) = level
        .columns
        .iter()
        .find(|(column, _)| *column == name.text)
        .ok_or_else(|| missing_column(&name.text, &level.view, name.position))?;
    let text = updatable_column(column, &level.base_label)
        .ok_or_else(|| not_updatable_column(verb, &name.text, &level.view, name.position))?;
    Ok(Name {
        text,
        position: name.position,
    })
}

fn mapped_conflict_target(target: ConflictTarget, level: &Level) -> SqlResult<ConflictTarget> {
    let ConflictTarget::Inferred {
        columns,
        expressions,
        predicate,
    } = target
    else {
        return Ok(target);
    };
    let mut inferred_columns = Vec::with_capacity(columns.len());
    let mut inferred_expressions = Vec::with_capacity(expressions.len());
    for column in columns {
        let (_, base) = level
            .columns
            .iter()
            .find(|(name, _)| *name == column.text)
            .ok_or_else(|| missing_column(&column.text, &level.view, column.position))?;
        match updatable_column(base, &level.base_label) {
            Some(text) => inferred_columns.push(Name {
                text,
                position: column.position,
            }),
            None => inferred_expressions.push(base.clone()),
        }
    }
    inferred_expressions.extend(expressions.into_iter().map(|expr| mapped(expr, level)));
    Ok(ConflictTarget::Inferred {
        columns: inferred_columns,
        expressions: inferred_expressions,
        predicate: predicate.map(|predicate| mapped(predicate, level)),
    })
}

fn conjoined(left: Option<Expr>, right: Option<Expr>) -> Option<Expr> {
    match (left, right) {
        (Some(left), Some(right)) => {
            let position = left.position;
            Some(Expr {
                kind: ExprKind::And(vec![left, right]),
                position,
            })
        }
        (left, right) => left.or(right),
    }
}

fn mapped_returning(returning: Option<Vec<SelectItem>>, level: &Level) -> Option<Vec<SelectItem>> {
    let items = returning?;
    let mut mapped_items = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard {
                qualifier,
                position,
            } if qualifier
                .as_deref()
                .is_none_or(|qualifier| qualifier == level.label || is_version(qualifier)) =>
            {
                let version = qualifier
                    .as_deref()
                    .filter(|qualifier| is_version(qualifier));
                for (name, base) in &level.columns {
                    let mut expr = match version {
                        Some(label) => under_label(base, level, label),
                        None => base.clone(),
                    };
                    expr.position = position;
                    mapped_items.push(SelectItem::Expr {
                        expr,
                        alias: Some(name.clone()),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                let alias = alias.or_else(|| Some(crate::eval::output_name(&expr)));
                mapped_items.push(SelectItem::Expr {
                    expr: mapped(expr, level),
                    alias,
                });
            }
            other => mapped_items.push(other),
        }
    }
    Some(mapped_items)
}

struct Checks {
    conditions: Vec<Expr>,
    cascading: bool,
}

impl Checks {
    fn new() -> Self {
        Self {
            conditions: Vec::new(),
            cascading: false,
        }
    }

    fn descend(&mut self, level: &Level) {
        for condition in &mut self.conditions {
            map(condition, level);
        }
        if (level.check.is_some() || self.cascading)
            && let Some(condition) = &level.condition
        {
            self.conditions.push(condition.clone());
        }
        self.cascading |= level.check == Some(CheckOption::Cascaded);
    }

    fn condition(self) -> Option<Expr> {
        self.conditions
            .into_iter()
            .fold(None, |all, condition| conjoined(all, Some(condition)))
    }
}

fn with_check(returning: &mut Option<Vec<SelectItem>>, check: Option<&Expr>) {
    if let Some(check) = check {
        returning
            .get_or_insert_with(Vec::new)
            .push(SelectItem::Expr {
                expr: check.clone(),
                alias: Some(CHECK_LABEL.to_owned()),
            });
    }
}

pub(crate) fn check_option_violation(view: &str) -> SqlError {
    SqlError::new(
        SqlState::WITH_CHECK_OPTION_VIOLATION,
        format!(
            "new row violates check option for view \"{}\"",
            display(view)
        ),
    )
}

fn checked(
    mut result: QueryResult,
    check: bool,
    user_returning: bool,
    view: &str,
) -> SqlResult<QueryResult> {
    if !check {
        return Ok(result);
    }
    for row in &mut result.rows {
        if row.pop() != Some(Value::Boolean(true)) {
            return Err(check_option_violation(view));
        }
    }
    if let Some(columns) = &mut result.columns {
        columns.pop();
    }
    if !user_returning {
        result.columns = None;
        result.rows.clear();
    }
    Ok(result)
}

fn first_view(levels: &[Level]) -> String {
    levels
        .first()
        .map_or_else(String::new, |level| level.view.clone())
}

fn assigned_parts(assignments: &mut [(Name, InsertValue)]) -> Vec<(&str, &mut Expr)> {
    crate::assigned_parts::parts_among(assignments.iter_mut().map(|(name, value)| (&*name, value)))
}

/// Tells `parts`, assignments to a part of a column, the types of `table`'s columns.
fn type_parts(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    table: &TableReference,
    parts: Vec<(&str, &mut Expr)>,
) -> SqlResult<()> {
    if parts.is_empty() {
        return Ok(());
    }
    if let Some(definition) = tables.table(reader, &table.name.text)? {
        crate::assigned_parts::give_types(parts, &|column| {
            let index = definition.column_index(column)?;
            definition.columns.get(index).map(|column| column.sql_type)
        });
    }
    Ok(())
}

/// A statement on a view as the one on the table under it, which also answers whether each row
/// it writes meets the check options of `view`.
pub(crate) struct OnTable<S> {
    pub(crate) statement: S,
    checked: bool,
    view: String,
}

pub(crate) fn update_on_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    update: &Update,
) -> SqlResult<OnTable<Update>> {
    let levels = chain(reader, tables, &update.table, "update")?;
    let mut statement = update.clone();
    let mut checks = Checks::new();
    for level in &levels {
        statement.assignments =
            mapped_assignments(std::mem::take(&mut statement.assignments), level, "update")?;
        let filter = statement.filter.take().map(|filter| mapped(filter, level));
        statement.filter = conjoined(filter, level.condition.clone());
        statement.returning = mapped_returning(statement.returning.take(), level);
        checks.descend(level);
        statement.table = level.base.clone();
    }
    type_parts(
        reader,
        tables,
        &statement.table,
        assigned_parts(&mut statement.assignments),
    )?;
    let check = checks.condition();
    with_check(&mut statement.returning, check.as_ref());
    if let Some(security) = statement.row_security.take() {
        if let Some(visible) = security.visible {
            statement.filter = Some(crate::row_security::restricted(
                statement.filter.take(),
                visible,
            ));
        }
        if let Some(updated) = security.updated {
            crate::row_security::append_new_row_check(&mut statement.returning, updated);
        }
    }
    Ok(OnTable {
        statement,
        checked: check.is_some(),
        view: first_view(&levels),
    })
}

pub(crate) fn update(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let on_table = update_on_table(&*writer, tables, update)?;
    let result = execute::update_reading(writer, tables, &on_table.statement, rows_read)?;
    checked(
        result,
        on_table.checked,
        update.returning.is_some(),
        &on_table.view,
    )
}

fn listed_width(source: &InsertSource) -> Option<usize> {
    match source {
        InsertSource::Values(rows) => rows.first().map(Vec::len),
        InsertSource::Query(_) | InsertSource::DefaultValues => None,
    }
}

pub(crate) fn insert_on_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    insert: &Insert,
) -> SqlResult<OnTable<Insert>> {
    let levels = chain(reader, tables, &insert.table, "insert into")?;
    let mut statement = insert.clone();
    let mut checks = Checks::new();
    for level in &levels {
        if !matches!(statement.source, InsertSource::DefaultValues) || !level.defaults.is_empty() {
            let position = statement.table.name.position;
            let listed: Vec<Name> = match statement.columns.take() {
                Some(columns) => columns,
                None => {
                    let width = listed_width(&statement.source).unwrap_or(level.columns.len());
                    level
                        .columns
                        .iter()
                        .take(width)
                        .map(|(name, _)| Name {
                            text: name.clone(),
                            position,
                        })
                        .collect()
                }
            };
            statement.columns = Some(listed);
            fill_view_defaults(&mut statement, level);
            let listed = statement.columns.take().unwrap_or_default();
            let base_columns = listed
                .iter()
                .map(|name| base_column(name, level, "insert into"));
            statement.columns = Some(base_columns.collect::<SqlResult<_>>()?);
        }
        if let OnDuplicate::Update(assignments, filter) = &mut statement.on_duplicate {
            *assignments = mapped_assignments(std::mem::take(assignments), level, "update")?;
            if let Some(filter) = filter {
                map(filter, level);
            }
        }
        statement.conflict_target = statement
            .conflict_target
            .take()
            .map(|target| mapped_conflict_target(target, level))
            .transpose()?;
        statement.returning = mapped_returning(statement.returning.take(), level);
        checks.descend(level);
        statement.table = level.base.clone();
    }
    if let OnDuplicate::Update(assignments, _) = &mut statement.on_duplicate {
        type_parts(
            reader,
            tables,
            &statement.table,
            assigned_parts(assignments),
        )?;
    }
    let check = checks.condition();
    with_check(&mut statement.returning, check.as_ref());
    Ok(OnTable {
        statement,
        checked: check.is_some(),
        view: first_view(&levels),
    })
}

pub(crate) fn insert(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let on_table = insert_on_table(&*writer, tables, insert)?;
    let result = execute::insert_reading(writer, tables, &on_table.statement, rows_read)?;
    checked(
        result,
        on_table.checked,
        insert.returning.is_some(),
        &on_table.view,
    )
}

pub(crate) fn delete_on_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    delete: &Delete,
) -> SqlResult<Delete> {
    let levels = chain(reader, tables, &delete.table, "delete from")?;
    let mut statement = delete.clone();
    for level in &levels {
        let filter = statement.filter.take().map(|filter| mapped(filter, level));
        statement.filter = conjoined(filter, level.condition.clone());
        statement.returning = mapped_returning(statement.returning.take(), level);
        statement.table = level.base.clone();
    }
    if let Some(visible) = statement
        .row_security
        .take()
        .and_then(|security| security.visible)
    {
        statement.filter = Some(crate::row_security::restricted(
            statement.filter.take(),
            visible,
        ));
    }
    Ok(statement)
}

pub(crate) fn delete(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let on_table = delete_on_table(&*writer, tables, delete)?;
    execute::delete_reading(writer, tables, &on_table, rows_read)
}

/// Which rows a clause of a `MERGE` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidesRead {
    Both,
    Source,
    Target,
}

/// Names the columns a `MERGE` into a view reads by the side they come from, so that no name is
/// taken for another column of the table under the view.
struct MergeNames<'n> {
    view: &'n Level,
    source: &'n [OutputColumn],
    source_label: &'n str,
}

impl MergeNames<'_> {
    fn qualify(&self, expr: &mut Expr, sides: SidesRead) -> SqlResult<()> {
        let position = expr.position;
        if let ExprKind::Column { qualifier, name } = &mut expr.kind {
            let in_view = sides != SidesRead::Source
                && self.view.columns.iter().any(|(column, _)| column == name);
            let in_source =
                sides != SidesRead::Target && self.source.iter().any(|column| column.name == *name);
            let label = match qualifier.as_deref() {
                Some(label)
                    if label == self.view.label && sides != SidesRead::Source && !in_view =>
                {
                    return Err(missing_column(name, &self.view.view, position));
                }
                Some(_) => return Ok(()),
                None => match (in_view, in_source) {
                    (true, false) => self.view.label.as_str(),
                    (false, true) => self.source_label,
                    (true, true) => {
                        return Err(SqlError::new(
                            SqlState::AMBIGUOUS_COLUMN,
                            format!("column reference \"{name}\" is ambiguous"),
                        )
                        .at(position));
                    }
                    (false, false) => {
                        return Err(SqlError::new(
                            SqlState::UNDEFINED_COLUMN,
                            format!("column \"{name}\" does not exist"),
                        )
                        .at(position));
                    }
                },
            };
            *qualifier = Some(label.to_owned());
            return Ok(());
        }
        for child in children_mut(expr) {
            self.qualify(child, sides)?;
        }
        Ok(())
    }

    fn qualify_value(&self, value: &mut InsertValue, sides: SidesRead) -> SqlResult<()> {
        match value {
            InsertValue::Expr(expr) => self.qualify(expr, sides),
            InsertValue::Default => Ok(()),
        }
    }

    fn qualify_statement(&self, merge: &mut MergeStatement) -> SqlResult<()> {
        self.qualify(&mut merge.on, SidesRead::Both)?;
        let matched = merge
            .matched
            .iter_mut()
            .map(|clause| (clause, SidesRead::Both));
        let by_source = merge
            .by_source
            .iter_mut()
            .map(|clause| (clause, SidesRead::Target));
        for (clause, sides) in matched.chain(by_source) {
            for (_, value) in &mut clause.assignments {
                self.qualify_value(value, sides)?;
            }
            for condition in clause
                .condition
                .iter_mut()
                .chain(&mut clause.delete_condition)
            {
                self.qualify(condition, sides)?;
            }
        }
        for insert in &mut merge.inserts {
            if let MergeInsertAction::Values { values, .. } = &mut insert.action {
                for value in values {
                    self.qualify_value(value, SidesRead::Source)?;
                }
            }
            if let Some(condition) = &mut insert.condition {
                self.qualify(condition, SidesRead::Source)?;
            }
        }
        let Some(items) = merge.output.take() else {
            return Ok(());
        };
        let mut named = Vec::with_capacity(items.len() + 1);
        for item in items {
            match item {
                SelectItem::Wildcard {
                    qualifier: None,
                    position,
                } => named.extend([self.source_label, self.view.label.as_str()].map(|label| {
                    SelectItem::Wildcard {
                        qualifier: Some(label.to_owned()),
                        position,
                    }
                })),
                SelectItem::Expr { mut expr, alias } => {
                    let alias = alias.or_else(|| Some(crate::eval::output_name(&expr)));
                    self.qualify(&mut expr, SidesRead::Both)?;
                    named.push(SelectItem::Expr { expr, alias });
                }
                other => named.push(other),
            }
        }
        merge.output = Some(named);
        Ok(())
    }
}

impl Level {
    /// Calls the relation the view selects from `label`.
    fn rename_base(&mut self, label: String) {
        let from = std::mem::replace(&mut self.base_label, label.clone());
        let exprs = self
            .columns
            .iter_mut()
            .map(|(_, base)| base)
            .chain(&mut self.condition);
        for expr in exprs {
            crate::expression_walk::replace(expr, &mut |part| relabelled(part, &from, &label));
        }
        self.base.alias = Some(label);
    }
}

fn map_merge(merge: &mut MergeStatement, level: &Level) -> SqlResult<()> {
    map(&mut merge.on, level);
    for clause in merge.matched.iter_mut().chain(&mut merge.by_source) {
        clause.assignments =
            mapped_assignments(std::mem::take(&mut clause.assignments), level, "merge into")?;
        for condition in clause
            .condition
            .iter_mut()
            .chain(&mut clause.delete_condition)
        {
            map(condition, level);
        }
    }
    let position = merge.target.name.position;
    for insert in &mut merge.inserts {
        if let MergeInsertAction::Values {
            columns, values, ..
        } = &mut insert.action
        {
            let listed = columns.take().unwrap_or_else(|| {
                let first = level.columns.iter().take(values.len());
                first
                    .map(|(name, _)| Name {
                        text: name.clone(),
                        position,
                    })
                    .collect()
            });
            let base = listed
                .iter()
                .map(|name| base_column(name, level, "merge into"));
            *columns = Some(base.collect::<SqlResult<_>>()?);
        }
    }
    merge.output = mapped_returning(merge.output.take(), level);
    Ok(())
}

/// `merge`, whose target is a view, as the statement that changes the table under it: it sees
/// the rows the view shows, and the view's check options test the rows it writes.
pub(crate) fn merge_on_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    merge: &MergeStatement,
    source_columns: &[OutputColumn],
) -> SqlResult<MergeStatement> {
    let mut levels = chain(reader, tables, &merge.target, "merge into")?;
    let source_label = merge.source_label.clone().unwrap_or_default();
    let mut renamed: Option<String> = None;
    for (depth, level) in levels.iter_mut().enumerate() {
        if let Some(label) = renamed.take() {
            level.label = label;
        }
        if level.base_label == source_label {
            let label = format!("\u{2}target {depth}");
            level.rename_base(label.clone());
            renamed = Some(label);
        }
    }
    let mut statement = merge.clone();
    if let Some(view) = levels.first() {
        let names = MergeNames {
            view,
            source: source_columns,
            source_label: &source_label,
        };
        names.qualify_statement(&mut statement)?;
    }
    let mut security = statement
        .row_security
        .take()
        .map(|found| *found)
        .unwrap_or_default();
    let mut shown = None;
    let mut checks = Checks::new();
    for level in &levels {
        map_merge(&mut statement, level)?;
        shown = conjoined(
            shown.map(|condition| mapped(condition, level)),
            level.condition.clone(),
        );
        checks.descend(level);
        statement.target = level.base.clone();
    }
    security.visible = conjoined(shown, security.visible.take());
    security.checked_by_view = checks
        .condition()
        .map(|condition| (first_view(&levels), condition));
    statement.row_security = Some(Box::new(security));
    let table = statement.target.clone();
    for clause in statement.matched.iter_mut().chain(&mut statement.by_source) {
        type_parts(
            reader,
            tables,
            &table,
            assigned_parts(&mut clause.assignments),
        )?;
    }
    for insert in &mut statement.inserts {
        if let MergeInsertAction::Values {
            columns: Some(columns),
            values,
            ..
        } = &mut insert.action
        {
            let parts = crate::assigned_parts::parts_among(columns.iter().zip(values));
            type_parts(reader, tables, &table, parts)?;
        }
    }
    Ok(statement)
}

/// The parts of a joined `UPDATE` or `DELETE` that name the tables it reads and writes.
struct JoinedParts<'s> {
    table: &'s mut TableReference,
    joined: &'s mut JoinedTables,
    assignments: &'s mut Vec<(Name, InsertValue)>,
    filter: &'s mut Option<Expr>,
    returning: &'s mut Option<Vec<SelectItem>>,
}

/// The labels and columns of the tables a joined statement lists.
type ListedColumns = Vec<(String, Vec<String>)>;

/// `update` with each view it changes replaced by the table under it, or `None` when it changes
/// tables only.
pub(crate) fn joined_update_on_tables(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    update: &Update,
    joined: &JoinedTables,
) -> SqlResult<Option<Update>> {
    if !writes_a_view(reader, tables, &update.table, joined)? {
        return Ok(None);
    }
    let mut statement = update.clone();
    let mut joined = joined.clone();
    write_under_views(
        reader,
        tables,
        JoinedParts {
            table: &mut statement.table,
            joined: &mut joined,
            assignments: &mut statement.assignments,
            filter: &mut statement.filter,
            returning: &mut statement.returning,
        },
        "update",
    )?;
    statement.from = Some(joined);
    Ok(Some(statement))
}

/// `delete` with each view it changes replaced by the table under it, or `None` when it changes
/// tables only.
pub(crate) fn joined_delete_on_tables(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    delete: &Delete,
    joined: &JoinedTables,
) -> SqlResult<Option<Delete>> {
    if !writes_a_view(reader, tables, &delete.table, joined)? {
        return Ok(None);
    }
    let mut statement = delete.clone();
    let mut joined = joined.clone();
    write_under_views(
        reader,
        tables,
        JoinedParts {
            table: &mut statement.table,
            joined: &mut joined,
            assignments: &mut Vec::new(),
            filter: &mut statement.filter,
            returning: &mut statement.returning,
        },
        "delete from",
    )?;
    statement.using = Some(joined);
    Ok(Some(statement))
}

fn target_reference<'t>(
    table: &'t TableReference,
    joined: &'t JoinedTables,
    listed_at: Option<usize>,
) -> Option<&'t TableReference> {
    match listed_at {
        None => Some(table),
        Some(at) => joined.references().nth(at),
    }
}

fn writes_a_view(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    table: &TableReference,
    joined: &JoinedTables,
) -> SqlResult<bool> {
    for secured in &joined.row_security {
        if let Some(reference) = target_reference(table, joined, secured.listed_at)
            && is_view(reader, tables, reference)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn listed_mut(from: &mut FromClause, at: usize) -> Option<&mut TableReference> {
    match at.checked_sub(1) {
        None => Some(&mut from.first),
        Some(join) => from.joins.get_mut(join).map(|join| &mut join.table),
    }
}

/// The columns of every table `parts` lists, its views as a query on them reads them.
fn listed_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    parts: &JoinedParts<'_>,
) -> SqlResult<ListedColumns> {
    let mut from = crate::joined_dml::full_from(parts.table, parts.joined);
    for secured in &parts.joined.row_security {
        let at = match secured.listed_at {
            Some(listed) => crate::joined_dml::from_position(parts.joined, listed),
            None => parts.joined.target_at.unwrap_or(0),
        };
        if let Some(reference) = listed_mut(&mut from, at)
            && is_view(reader, tables, reference)?
        {
            *reference = crate::name_resolution::read_by_query(reader, tables, None, reference)?;
        }
    }
    crate::joined_dml::columns_by_label(reader, tables, &from)
}

/// Names each column by the table it comes from, so that none is taken for another column of the
/// table under a view.
fn qualify(expr: &mut Expr, listed: &ListedColumns) -> SqlResult<()> {
    let position = expr.position;
    if let ExprKind::Column { qualifier, name } = &mut expr.kind {
        if qualifier.is_some() {
            return Ok(());
        }
        let mut owners = listed
            .iter()
            .filter(|(_, columns)| columns.contains(name))
            .map(|(label, _)| label);
        return match (owners.next(), owners.next()) {
            (Some(label), None) => {
                *qualifier = Some(label.clone());
                Ok(())
            }
            (None, _) => Err(SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{name}\" does not exist"),
            )
            .at(position)),
            (Some(_), Some(_)) => Err(SqlError::new(
                SqlState::AMBIGUOUS_COLUMN,
                format!("column reference \"{name}\" is ambiguous"),
            )
            .at(position)),
        };
    }
    children_mut(expr)
        .into_iter()
        .try_for_each(|child| qualify(child, listed))
}

fn qualified_returning(
    items: Vec<SelectItem>,
    listed: &ListedColumns,
) -> SqlResult<Vec<SelectItem>> {
    let mut named = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard {
                qualifier: None,
                position,
            } => named.extend(listed.iter().map(|(label, _)| SelectItem::Wildcard {
                qualifier: Some(label.clone()),
                position,
            })),
            SelectItem::Expr { mut expr, alias } => {
                let alias = alias.or_else(|| Some(crate::eval::output_name(&expr)));
                qualify(&mut expr, listed)?;
                named.push(SelectItem::Expr { expr, alias });
            }
            other => named.push(other),
        }
    }
    Ok(named)
}

/// Refuses a `USING` or `NATURAL` join that would read other columns once the table stands in
/// place of the view at `label`.
fn check_joins_by_name(from: &FromClause, levels: &[Level]) -> SqlResult<()> {
    let base_name_of = |name: &str| {
        levels.iter().try_fold(name.to_owned(), |name, level| {
            let (_, base) = level.columns.iter().find(|(column, _)| *column == name)?;
            updatable_column(base, &level.base_label)
        })
    };
    let refused = |position: usize| {
        SqlError::not_supported("a joined UPDATE or DELETE of a view that JOIN ... USING or NATURAL joins by a renamed column")
            .with_hint("Join the view with ON.")
            .at(position)
    };
    for join in &from.joins {
        let position = join.table.name.position;
        match &join.condition {
            JoinCondition::Natural => return Err(refused(position)),
            JoinCondition::Using { names, .. } => {
                for column in names {
                    let is_shown = levels.first().is_some_and(|level| {
                        level.columns.iter().any(|(name, _)| *name == column.text)
                    });
                    if is_shown
                        && base_name_of(&column.text).as_deref() != Some(column.text.as_str())
                    {
                        return Err(refused(column.position));
                    }
                }
            }
            JoinCondition::On(_) | JoinCondition::Always => {}
        }
    }
    Ok(())
}

fn write_under_views(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    parts: JoinedParts<'_>,
    verb: &str,
) -> SqlResult<()> {
    let listed = listed_columns(reader, tables, &parts)?;
    let JoinedParts {
        table,
        joined,
        assignments,
        filter,
        returning,
    } = parts;
    let assigned = assignments.iter_mut().filter_map(|(_, value)| match value {
        InsertValue::Expr(expr) => Some(expr),
        InsertValue::Default => None,
    });
    let conditions = joined
        .tables
        .joins
        .iter_mut()
        .filter_map(|join| match &mut join.condition {
            JoinCondition::On(on) => Some(on),
            _ => None,
        });
    assigned
        .chain(filter.iter_mut())
        .chain(conditions)
        .try_for_each(|expr| qualify(expr, &listed))?;
    *returning = returning
        .take()
        .map(|items| qualified_returning(items, &listed))
        .transpose()?;
    for at in 0..joined.row_security.len() {
        let Some(listed_at) = joined.row_security.get(at).map(|secured| secured.listed_at) else {
            continue;
        };
        let Some(view) = target_reference(table, joined, listed_at).cloned() else {
            continue;
        };
        if !is_view(reader, tables, &view)? {
            continue;
        }
        let mut levels = chain(reader, tables, &view, verb)?;
        let label = view
            .alias
            .clone()
            .unwrap_or_else(|| base_name(&view.name.text).to_owned());
        let last = levels.len().saturating_sub(1);
        let mut above = label.clone();
        for (depth, level) in levels.iter_mut().enumerate() {
            level.label = above;
            above = if depth == last {
                label.clone()
            } else {
                format!("\u{2}target {at} {depth}")
            };
            level.rename_base(above.clone());
        }
        check_joins_by_name(&joined.tables, &levels)?;
        let is_assigned: Vec<bool> = (0..assignments.len())
            .map(|assignment| {
                let written = joined.assigned_at.get(assignment).copied().flatten();
                written.or(joined.target_at) == listed_at
            })
            .collect();
        let mut shown = None;
        let mut checks = Checks::new();
        for level in &levels {
            for ((name, value), is_assigned) in assignments.iter_mut().zip(&is_assigned) {
                if *is_assigned {
                    *name = base_column(name, level, verb)?;
                }
                if let InsertValue::Expr(expr) = value {
                    map(expr, level);
                }
            }
            if let Some(filter) = filter.as_mut() {
                map(filter, level);
            }
            map_joined_tables(&mut joined.tables, level);
            *returning = mapped_returning(returning.take(), level);
            shown = conjoined(
                shown.map(|condition| mapped(condition, level)),
                level.condition.clone(),
            );
            checks.descend(level);
        }
        let Some(base) = levels.last().map(|level| level.base.clone()) else {
            continue;
        };
        if is_assigned.iter().all(|is_assigned| *is_assigned) {
            type_parts(reader, tables, &base, assigned_parts(assignments))?;
        }
        if let Some(secured) = joined.row_security.get_mut(at) {
            secured.table = base.name.text.clone();
            let own = std::mem::take(&mut secured.conditions);
            secured.conditions = RowSecurityConditions {
                visible: conjoined(shown, own.visible),
                updated: own.updated,
                checked_by_view: checks
                    .condition()
                    .map(|condition| (first_view(&levels), condition)),
                ..RowSecurityConditions::default()
            };
        }
        match listed_at {
            None => *table = base,
            Some(listed_at) => {
                if joined.target_at == Some(listed_at) {
                    *table = base.clone();
                }
                if let Some(reference) = listed_mut(&mut joined.tables, listed_at) {
                    *reference = base;
                }
            }
        }
    }
    Ok(())
}

/// Reads the table under the view of `level` in the join conditions and the `LATERAL` items of `from`.
fn map_joined_tables(from: &mut FromClause, level: &Level) {
    for join in &mut from.joins {
        if let JoinCondition::On(on) = &mut join.condition {
            map(on, level);
        }
    }
    let references =
        std::iter::once(&mut from.first).chain(from.joins.iter_mut().map(|join| &mut join.table));
    for reference in references {
        if let Some(derived) = &mut reference.derived {
            crate::expression_walk::replace_in_query(&mut derived.query, &mut |part| {
                base_expression(part, level, true)
            });
        }
        if let Some(generated) = &mut reference.generated {
            for expr in crate::set_returning::expressions_mut(generated) {
                crate::expression_walk::replace(expr, &mut |part| {
                    base_expression(part, level, true)
                });
            }
        }
    }
}

pub(crate) fn returning_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    items: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    if items.is_none() {
        return Ok(None);
    }
    if let Some(columns) = crate::triggers::returned_columns_of_view(reader, tables, target, items)?
    {
        return Ok(Some(columns));
    }
    let levels = chain(reader, tables, target, "change")?;
    let mut returning = items.clone();
    let mut table = target.clone();
    for level in &levels {
        returning = mapped_returning(returning, level);
        table = level.base.clone();
    }
    execute::returning_columns(reader, tables, &table, &returning)
}
