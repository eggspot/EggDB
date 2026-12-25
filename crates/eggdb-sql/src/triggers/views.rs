use super::{Firing, RowOutcome, TriggerEvent, view_columns};
use crate::assigned_rows::{AssignedRow, assigned_field};
use crate::ast::{
    Delete, Expr, ExprKind, FromClause, Insert, InsertSource, InsertValue, Literal, Select,
    SelectItem, TableReference, Update,
};
use crate::encoding::{TableDefinition, ViewDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Scope;
use crate::execute::{self, Relation, TableCache};
use crate::row_versions::RowLayout;
use crate::session::{OutputColumn, QueryResult};
use crate::statement_image::{BeforeStatement, RowsRead};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::subquery::RowSubqueries;
use crate::types::Value;
use std::sync::Arc;

fn view_of(
    writer: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
) -> SqlResult<Option<Arc<ViewDefinition>>> {
    if target.derived.is_some() || target.generated.is_some() {
        return Ok(None);
    }
    Ok(match tables.relation(writer, &target.name.text)? {
        Some(Relation::View(view)) => Some(view),
        _ => None,
    })
}

/// The columns of `view` as a table, for the expressions of a statement its triggers carry out.
pub(crate) fn view_table(view: &ViewDefinition) -> TableDefinition {
    crate::merge::source_definition(&view_columns(view), &view.name)
}

fn label_of<'l>(view: &'l ViewDefinition, target: &'l TableReference) -> &'l str {
    target
        .alias
        .as_deref()
        .unwrap_or_else(|| crate::schemas::base_name(&view.name))
}

/// The columns a statement's `RETURNING` list answers with when `target` is a view with
/// `INSTEAD OF` triggers; `None` for any other target.
pub(crate) fn returned_columns_of_view(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    items: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    let Some(view) = view_of(reader, tables, target)? else {
        return Ok(None);
    };
    let mut has_triggers = false;
    for event in [
        TriggerEvent::Insert,
        TriggerEvent::Update,
        TriggerEvent::Delete,
    ] {
        has_triggers |= super::has_instead_of(reader, &view.name, event)?;
    }
    if !has_triggers {
        return Ok(None);
    }
    let table = view_table(&view);
    let sources = RowLayout::of(&table, items.as_deref()).sources(&table, label_of(&view, target));
    execute::returned_columns(items, Scope::Many(&sources))
}

/// The rows the `INSTEAD OF` triggers of a view took care of, as the statement's `RETURNING`
/// list shows them.
struct TriggeredRows<'t> {
    table: &'t TableDefinition,
    label: &'t str,
    layout: RowLayout,
    returning: Option<Vec<SelectItem>>,
    subqueries: Option<RowSubqueries>,
    rows: Vec<Vec<Value>>,
    count: usize,
}

impl<'t> TriggeredRows<'t> {
    fn new(
        writer: &dyn KeyValueWrite,
        tables: &mut TableCache,
        table: &'t TableDefinition,
        label: &'t str,
        returning: &Option<Vec<SelectItem>>,
        rows_read: RowsRead,
    ) -> SqlResult<Self> {
        let layout = RowLayout::of(table, returning.as_deref());
        let mut returning = returning.clone();
        let sources = layout.sources(table, label);
        let scope = Scope::Many(&sources);
        let subqueries =
            execute::returning_subqueries(writer, tables, &mut returning, scope, rows_read)?;
        Ok(Self {
            table,
            label,
            layout,
            returning,
            subqueries,
            rows: Vec::new(),
            count: 0,
        })
    }

    /// Counts a row unless a PostgreSQL trigger gave it up by answering `NULL`.
    fn note(&mut self, outcome: RowOutcome, old: Option<&[Value]>, new: Option<&[Value]>) {
        let postgresql = crate::constraints::current_dialect() == crate::Dialect::PostgreSql;
        if outcome == RowOutcome::Skip && postgresql {
            return;
        }
        self.count += 1;
        if self.returning.is_some()
            && let Some(current) = new.or(old)
        {
            let shown = self.layout.row(current, || Value::Null, old, new);
            self.rows.push(shown.into_owned());
        }
    }

    fn answer(
        self,
        writer: &dyn KeyValueRead,
        command: &str,
        rows_read: RowsRead,
    ) -> SqlResult<QueryResult> {
        let tag = format!("{command} {}", self.count);
        let sources = self.layout.sources(self.table, self.label);
        let image = BeforeStatement::of(writer);
        let correlation = self
            .subqueries
            .as_ref()
            .filter(|found| found.is_correlated())
            .map(|found| found.correlation(image.reader(rows_read)));
        let returned = execute::returned_rows(
            &self.returning,
            Scope::Many(&sources),
            &self.rows,
            correlation.as_ref(),
        )?;
        Ok(match returned {
            Some((columns, rows)) => QueryResult::rows(tag, columns, rows),
            None => QueryResult::command(tag),
        })
    }
}

fn null_expr(position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::Null),
        position,
    }
}

fn value_expr(value: &InsertValue, position: usize) -> Expr {
    if let Some(field) = assigned_field(value) {
        return field.row.cloned().unwrap_or_else(|| null_expr(position));
    }
    match value {
        InsertValue::Expr(expr) => expr.clone(),
        InsertValue::Default => null_expr(position),
    }
}

/// The rows the view `target` shows, as a query on the view reads them.
fn shown_rows(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    items: Vec<SelectItem>,
    filter: Option<Expr>,
) -> SqlResult<Vec<Vec<Value>>> {
    let settings = super::current_settings();
    let rows = crate::name_resolution::read_by_query(reader, tables, Some(&settings), target)?;
    let select = select_over(rows, items, filter);
    Ok(execute::select(reader, tables, &select, false)?.rows)
}

/// Every row the view `target` shows.
pub(crate) fn every_shown_row(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
) -> SqlResult<Vec<Vec<Value>>> {
    shown_rows(
        reader,
        tables,
        target,
        vec![wildcard(target.name.position)],
        None,
    )
}

fn select_over(rows: TableReference, items: Vec<SelectItem>, filter: Option<Expr>) -> Select {
    Select {
        distinct: false,
        items,
        from: Some(FromClause {
            first: rows,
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
    }
}

pub(crate) fn constant_select(items: Vec<Expr>) -> Select {
    Select {
        distinct: false,
        items: items
            .into_iter()
            .map(|expr| SelectItem::Expr { expr, alias: None })
            .collect(),
        from: None,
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

fn wildcard(position: usize) -> SelectItem {
    SelectItem::Wildcard {
        qualifier: None,
        position,
    }
}

fn missing_view_column(name: &str, view: &ViewDefinition) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_COLUMN,
        format!(
            "column \"{name}\" of relation \"{}\" does not exist",
            crate::schemas::display(&view.name)
        ),
    )
}

fn column_positions(view: &ViewDefinition, names: &[crate::ast::Name]) -> SqlResult<Vec<usize>> {
    names
        .iter()
        .map(|name| {
            view.columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&name.text))
                .ok_or_else(|| missing_view_column(&name.text, view).at(name.position))
        })
        .collect()
}

pub(crate) fn insert_instead_of_view(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
    rows_read: RowsRead,
) -> SqlResult<Option<QueryResult>> {
    let Some(view) = view_of(&*writer, tables, &insert.table)? else {
        return Ok(None);
    };
    let Some(mut firing) =
        Firing::for_view(&mut *writer, tables, &view, TriggerEvent::Insert, &[])?
    else {
        return Ok(None);
    };
    let targets = match &insert.columns {
        Some(names) => column_positions(&view, names)?,
        None => (0..view.columns.len()).collect(),
    };
    let position = insert.table.name.position;
    let given: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut values = Vec::with_capacity(rows.len());
            for row in rows {
                let select = constant_select(
                    row.iter()
                        .map(|value| value_expr(value, position))
                        .collect(),
                );
                let image = BeforeStatement::of(&*writer);
                let result = execute::select(image.reader(rows_read), tables, &select, false)?;
                values.push(result.rows.into_iter().next().unwrap_or_default());
            }
            values
        }
        InsertSource::Query(query) => {
            let image = BeforeStatement::of(&*writer);
            execute::query(image.reader(rows_read), tables, query, false)?.rows
        }
        InsertSource::DefaultValues => vec![Vec::new()],
    };
    let table = view_table(&view);
    let label = label_of(&view, &insert.table);
    let mut changed = TriggeredRows::new(
        &*writer,
        tables,
        &table,
        label,
        &insert.returning,
        rows_read,
    )?;
    let defaulted: Vec<(usize, Expr)> = view
        .column_defaults
        .iter()
        .map(|(column, text)| Ok((*column, crate::updatable_views::view_default(text)?)))
        .collect::<SqlResult<_>>()?;
    let written_defaults = |row: usize| -> Vec<usize> {
        let InsertSource::Values(rows) = &insert.source else {
            return Vec::new();
        };
        rows.get(row)
            .into_iter()
            .flatten()
            .zip(&targets)
            .filter(|(value, _)| matches!(value, InsertValue::Default))
            .map(|(_, &target)| target)
            .collect()
    };
    for (at, values) in given.into_iter().enumerate() {
        let mut row = vec![Value::Null; view.columns.len()];
        let asks_default = written_defaults(at);
        for (value, &target) in values.into_iter().zip(&targets) {
            if let Some(slot) = row.get_mut(target) {
                *slot = value;
            }
        }
        for (column, default) in &defaulted {
            if targets.contains(column) && !asks_default.contains(column) {
                continue;
            }
            let select = constant_select(vec![default.clone()]);
            let image = BeforeStatement::of(&*writer);
            let result = execute::select(image.reader(rows_read), tables, &select, false)?;
            if let (Some(slot), Some(value)) = (
                row.get_mut(*column),
                result.rows.into_iter().flatten().next(),
            ) {
                *slot = value;
            }
        }
        let outcome = firing.instead_row(writer, tables, None, Some(&mut row))?;
        changed.note(outcome, None, Some(row.as_slice()));
    }
    firing.finish();
    changed.answer(&*writer, "INSERT 0", rows_read).map(Some)
}

pub(crate) fn update_instead_of_view(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    rows_read: RowsRead,
) -> SqlResult<Option<QueryResult>> {
    let Some(view) = view_of(&*writer, tables, &update.table)? else {
        return Ok(None);
    };
    let names: Vec<crate::ast::Name> = update
        .assignments
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    let targets = column_positions(&view, &names)?;
    let updated: Vec<&str> = names.iter().map(|name| name.text.as_str()).collect();
    let Some(mut firing) =
        Firing::for_view(&mut *writer, tables, &view, TriggerEvent::Update, &updated)?
    else {
        return Ok(None);
    };
    let position = update.table.name.position;
    let mut items = vec![wildcard(position)];
    items.extend(
        update
            .assignments
            .iter()
            .map(|(_, value)| SelectItem::Expr {
                expr: value_expr(value, position),
                alias: None,
            }),
    );
    let rows = {
        let image = BeforeStatement::of(&*writer);
        shown_rows(
            image.reader(rows_read),
            tables,
            &update.table,
            items,
            update.filter.clone(),
        )?
    };
    let width = view.columns.len();
    let table = view_table(&view);
    let label = label_of(&view, &update.table);
    let mut changed = TriggeredRows::new(
        &*writer,
        tables,
        &table,
        label,
        &update.returning,
        rows_read,
    )?;
    for row in rows {
        let old: Vec<Value> = row.iter().take(width).cloned().collect();
        let mut new = old.clone();
        let mut assigned_row = AssignedRow::default();
        for ((computed, &target), (_, written)) in row
            .into_iter()
            .skip(width)
            .zip(&targets)
            .zip(&update.assignments)
        {
            let value = match assigned_field(written) {
                Some(field) => assigned_row.value(&field, |_| Ok(computed))?,
                None => computed,
            };
            if let Some(slot) = new.get_mut(target) {
                *slot = value;
            }
        }
        let outcome = firing.instead_row(writer, tables, Some(old.as_slice()), Some(&mut new))?;
        changed.note(outcome, Some(old.as_slice()), Some(new.as_slice()));
    }
    firing.finish();
    changed.answer(&*writer, "UPDATE", rows_read).map(Some)
}

pub(crate) fn delete_instead_of_view(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
    rows_read: RowsRead,
) -> SqlResult<Option<QueryResult>> {
    let Some(view) = view_of(&*writer, tables, &delete.table)? else {
        return Ok(None);
    };
    let Some(mut firing) =
        Firing::for_view(&mut *writer, tables, &view, TriggerEvent::Delete, &[])?
    else {
        return Ok(None);
    };
    let position = delete.table.name.position;
    let rows = {
        let image = BeforeStatement::of(&*writer);
        let every_column = vec![wildcard(position)];
        shown_rows(
            image.reader(rows_read),
            tables,
            &delete.table,
            every_column,
            delete.filter.clone(),
        )?
    };
    let table = view_table(&view);
    let label = label_of(&view, &delete.table);
    let mut changed = TriggeredRows::new(
        &*writer,
        tables,
        &table,
        label,
        &delete.returning,
        rows_read,
    )?;
    for row in rows {
        let outcome = firing.instead_row(writer, tables, Some(row.as_slice()), None)?;
        changed.note(outcome, Some(row.as_slice()), None);
    }
    firing.finish();
    changed.answer(&*writer, "DELETE", rows_read).map(Some)
}
