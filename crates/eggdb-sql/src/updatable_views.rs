use crate::ast::{
    ConflictTarget, Delete, Expr, ExprKind, Insert, InsertSource, InsertValue, Name, OnDuplicate,
    SelectItem, SetExpr, TableReference, Update,
};
use crate::encoding::{CheckOption, ViewDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::children_mut;
use crate::execute::{self, Relation, TableCache};
use crate::schemas::{base_name, display};
use crate::session::{OutputColumn, QueryResult};
use crate::row_versions::{is_version, needs_qualifier, relabelled};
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

/// A table or view under a `security_invoker` view, with the columns the statement writes and
/// reads there.
pub(crate) struct UsedByInvoker {
    pub(crate) table: String,
    pub(crate) written: Vec<String>,
    pub(crate) read: Vec<String>,
}

/// What a statement that changes `target` uses under each `security_invoker` view it goes
/// through. Empty when an `INSTEAD OF` trigger does the work: the trigger's own statements are
/// checked when they run.
pub(crate) fn tables_used_by_invoker(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    event: crate::triggers::TriggerEvent,
    written: &[String],
    read: &ColumnsRead,
) -> SqlResult<Vec<UsedByInvoker>> {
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
        if level.invoker {
            used.push(UsedByInvoker {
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
    if !query.with.is_empty() {
        return Err(refused(
            "Views containing WITH are not automatically updatable.",
        ));
    }
    if query.limit.is_some() || query.offset.is_some() {
        return Err(refused(
            "Views containing LIMIT or OFFSET are not automatically updatable.",
        ));
    }
    let SetExpr::Select(select) = &query.body else {
        return Err(refused(
            "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.",
        ));
    };
    if select.removes_duplicates() {
        return Err(refused(
            "Views containing DISTINCT are not automatically updatable.",
        ));
    }
    if !select.group_by.is_empty() {
        return Err(refused(
            "Views containing GROUP BY are not automatically updatable.",
        ));
    }
    if select.having.is_some() {
        return Err(refused(
            "Views containing HAVING are not automatically updatable.",
        ));
    }
    if select.limit.is_some() || select.offset.is_some() || select.source_row_limit.is_some() {
        return Err(refused(
            "Views containing LIMIT or OFFSET are not automatically updatable.",
        ));
    }
    if crate::aggregate::is_aggregate_query(select) {
        return Err(refused(
            "Views that return aggregate functions are not automatically updatable.",
        ));
    }
    if crate::set_returning::select_needs_expansion(select) {
        return Err(refused(
            "Views that return window functions or set-returning functions are not automatically updatable.",
        ));
    }
    let single =
        "Views that do not select from a single table or view are not automatically updatable.";
    let Some(from) = &select.from else {
        return Err(refused(single));
    };
    if !from.joins.is_empty() || from.first.generated.is_some() {
        return Err(refused(single));
    }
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
        _ => return Err(refused(single)),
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
    let condition = select.filter.clone().map(|filter| qualified(filter, &base_label));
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
    })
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
fn with_base_columns(base: &Expr, level: &Level, replacement: &dyn Fn(&str, usize) -> Expr) -> Expr {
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
        (ExprKind::Column { qualifier: None, name }, _) if !qualified_only => base_of(name)?.clone(),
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
    crate::expression_walk::replace(&mut replaced, &mut |part| relabelled(part, &level.base_label, label));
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
) -> SqlResult<Vec<(Name, InsertValue)>> {
    assignments
        .into_iter()
        .map(|(name, value)| {
            let base = base_column(&name, level, "update")?;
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
                let version = qualifier.as_deref().filter(|qualifier| is_version(qualifier));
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
            return Err(SqlError::new(
                SqlState::WITH_CHECK_OPTION_VIOLATION,
                format!(
                    "new row violates check option for view \"{}\"",
                    display(view)
                ),
            ));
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

/// Tells assignments to a part of a column the types of `table`'s columns.
fn type_parts(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    table: &TableReference,
    assignments: &mut [(Name, InsertValue)],
) -> SqlResult<()> {
    let parts = crate::assigned_parts::parts_among(assignments.iter_mut().map(|(name, value)| (&*name, value)));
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

pub(crate) fn update(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let levels = chain(writer, tables, &update.table, "update")?;
    let mut statement = update.clone();
    let user_returning = statement.returning.is_some();
    let mut checks = Checks::new();
    for level in &levels {
        statement.assignments = mapped_assignments(std::mem::take(&mut statement.assignments), level)?;
        let filter = statement.filter.take().map(|filter| mapped(filter, level));
        statement.filter = conjoined(filter, level.condition.clone());
        statement.returning = mapped_returning(statement.returning.take(), level);
        checks.descend(level);
        statement.table = level.base.clone();
    }
    type_parts(&*writer, tables, &statement.table, &mut statement.assignments)?;
    let check = checks.condition();
    with_check(&mut statement.returning, check.as_ref());
    let result = execute::update_reading(writer, tables, &statement, rows_read)?;
    checked(
        result,
        check.is_some(),
        user_returning,
        &first_view(&levels),
    )
}

fn listed_width(source: &InsertSource) -> Option<usize> {
    match source {
        InsertSource::Values(rows) => rows.first().map(Vec::len),
        InsertSource::Query(_) | InsertSource::DefaultValues => None,
    }
}

pub(crate) fn insert(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let levels = chain(writer, tables, &insert.table, "insert into")?;
    let mut statement = insert.clone();
    let user_returning = statement.returning.is_some();
    let defaults_only = matches!(statement.source, InsertSource::DefaultValues);
    let mut checks = Checks::new();
    for level in &levels {
        if !defaults_only {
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
            let base_columns = listed.iter().map(|name| base_column(name, level, "insert into"));
            statement.columns = Some(base_columns.collect::<SqlResult<_>>()?);
        }
        if let OnDuplicate::Update(assignments, filter) = &mut statement.on_duplicate {
            *assignments = mapped_assignments(std::mem::take(assignments), level)?;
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
        type_parts(&*writer, tables, &statement.table, assignments)?;
    }
    let check = checks.condition();
    with_check(&mut statement.returning, check.as_ref());
    let result = execute::insert_reading(writer, tables, &statement, rows_read)?;
    checked(
        result,
        check.is_some(),
        user_returning,
        &first_view(&levels),
    )
}

pub(crate) fn delete(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let levels = chain(writer, tables, &delete.table, "delete from")?;
    let mut statement = delete.clone();
    for level in &levels {
        let filter = statement.filter.take().map(|filter| mapped(filter, level));
        statement.filter = conjoined(filter, level.condition.clone());
        statement.returning = mapped_returning(statement.returning.take(), level);
        statement.table = level.base.clone();
    }
    execute::delete_reading(writer, tables, &statement, rows_read)
}

pub(crate) fn returning_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    items: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    let levels = chain(reader, tables, target, "change")?;
    let mut returning = items.clone();
    let mut table = target.clone();
    for level in &levels {
        returning = mapped_returning(returning, level);
        table = level.base.clone();
    }
    execute::returning_columns(reader, tables, &table, &returning)
}
