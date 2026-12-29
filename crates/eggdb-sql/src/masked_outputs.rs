//! Dynamic data masking of what a statement returns or copies: every output column is traced to
//! the stored columns it comes from, and one that shows a masked column is computed through the
//! column's mask (D1348). Conditions, joins and orders keep reading the real values, as in SQL
//! Server and Oracle.

use crate::ast::{
    AggregateFunction, CommonTable, Expr, ExprKind, FromClause, GeneratedTable, InsertSource,
    InsertValue, JoinCondition, JoinedTables, Literal, Name, OrderItem, Query, Select, SelectItem,
    SetExpr, SubqueryTest, TableFunction, TableReference,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{Relation, TableCache};
use crate::masking::{MaskFunction, RoleMasks};
use crate::schemas::base_name;
use crate::settings::Settings;
use crate::store::KeyValueRead;

/// The function a masked output is computed through: the mask, as text, and the value.
pub(crate) const MASK_VALUE: &str = "eggdb_masked_value";

const ROW_VERSIONS: [&str; 3] = [
    crate::row_versions::OLD_LABEL,
    crate::row_versions::NEW_LABEL,
    crate::row_versions::EXCLUDED_LABEL,
];

/// How an output is masked; `None` for one that shows nothing masked.
type Trace = Option<MaskFunction>;

fn combined(traces: impl IntoIterator<Item = Trace>) -> Trace {
    traces
        .into_iter()
        .flatten()
        .next()
        .map(|_| MaskFunction::Default)
}

fn same_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn is_label(label: Option<&str>, qualifier: &str) -> bool {
    label.is_some_and(|label| same_name(label, qualifier) || same_name(label, base_name(qualifier)))
}

/// What one `FROM` item offers the rest of its query.
#[derive(Debug, Clone, Default)]
struct Source {
    label: Option<String>,
    columns: Vec<(String, Trace)>,
    /// How a column of it that is not listed is masked.
    others: Trace,
    /// Whether its columns need its label, as `old.x` and `excluded.x` do.
    needs_label: bool,
}

impl Source {
    fn is_masked(&self) -> bool {
        self.others.is_some() || self.columns.iter().any(|(_, trace)| trace.is_some())
    }

    fn trace(&self, name: &str) -> Option<Trace> {
        let mut found = self
            .columns
            .iter()
            .filter(|(known, _)| same_name(known, name))
            .map(|(_, trace)| trace.clone());
        let first = found.next()?;
        Some(match found.any(|other| other != first) {
            true => Some(MaskFunction::Default),
            false => first,
        })
    }

    fn whole(&self) -> Trace {
        combined(
            self.columns
                .iter()
                .map(|(_, trace)| trace.clone())
                .chain([self.others.clone()]),
        )
    }
}

/// One column a `*` stands for.
struct Listed {
    qualifier: Option<String>,
    name: String,
    trace: Trace,
}

/// An output that was masked, with the expression it had.
struct Replaced {
    ordinal: i64,
    name: String,
    original: Expr,
}

struct Tracer<'a> {
    reader: &'a dyn KeyValueRead,
    tables: &'a mut TableCache,
    masks: RoleMasks,
    scopes: Vec<Vec<Source>>,
    common: Vec<(String, Vec<(String, Trace)>)>,
}

fn references(from: &FromClause) -> impl Iterator<Item = &TableReference> {
    std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
}

fn masked(expr: Expr, function: &MaskFunction) -> Expr {
    let position = expr.position;
    let literal = Expr {
        kind: ExprKind::Literal(Literal::String(function.text())),
        position,
    };
    Expr {
        kind: ExprKind::Function {
            name: MASK_VALUE.to_owned(),
            arguments: vec![literal, expr],
        },
        position,
    }
}

fn unlisted(position: usize) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        "permission denied: this role holds no UNMASK, and * here reads masked columns it cannot list",
    )
    .with_hint("Name the columns to read.")
    .at(position)
}

impl Tracer<'_> {
    fn column(&self, qualifier: Option<&str>, name: &str) -> Trace {
        for scope in self.scopes.iter().rev() {
            let mut found: Option<Trace> = None;
            for source in scope {
                let is_named = match qualifier {
                    Some(qualifier) => is_label(source.label.as_deref(), qualifier),
                    None => !source.needs_label,
                };
                if !is_named {
                    continue;
                }
                let trace = match (source.trace(name), qualifier) {
                    (Some(trace), _) => trace,
                    (None, Some(_)) => source.others.clone(),
                    (None, None) => continue,
                };
                found = Some(match found {
                    Some(known) if known != trace => Some(MaskFunction::Default),
                    _ => trace,
                });
            }
            if let Some(found) = found {
                return found;
            }
            if qualifier.is_none() {
                let whole_row = scope.iter().find(|source| {
                    source
                        .label
                        .as_deref()
                        .is_some_and(|label| same_name(label, name))
                });
                if let Some(source) = whole_row {
                    return source.whole();
                }
            }
        }
        combined(
            self.scopes
                .iter()
                .flatten()
                .map(|source| source.others.clone()),
        )
    }

    fn expr(&mut self, expr: &Expr) -> SqlResult<Trace> {
        match &expr.kind {
            ExprKind::Column { qualifier, name } => Ok(self.column(qualifier.as_deref(), name)),
            ExprKind::Aggregate { function, .. }
                if matches!(function, AggregateFunction::Count) =>
            {
                Ok(None)
            }
            ExprKind::Subquery(subquery) => {
                let within = match &subquery.test {
                    SubqueryTest::Exists => return Ok(None),
                    _ => self.query_outputs(&subquery.query)?,
                };
                let mut traces: Vec<Trace> = within.into_iter().map(|(_, trace)| trace).collect();
                for child in crate::eval::children(expr) {
                    traces.push(self.expr(child)?);
                }
                Ok(combined(traces))
            }
            _ => {
                let mut traces = Vec::new();
                for child in crate::eval::children(expr) {
                    traces.push(self.expr(child)?);
                }
                Ok(combined(traces))
            }
        }
    }

    fn table_columns(&mut self, name: &str) -> SqlResult<Vec<(String, Trace)>> {
        Ok(match self.tables.relation(self.reader, name)? {
            Some(Relation::Table(table)) => table
                .columns
                .iter()
                .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
                .map(|column| {
                    let mask = self.masks.of(&table.name, &column.name).cloned();
                    (column.name.clone(), mask)
                })
                .collect(),
            Some(Relation::View(view)) => view
                .columns
                .iter()
                .map(|column| (column.name.clone(), None))
                .collect(),
            None => Vec::new(),
        })
    }

    fn function_trace(&mut self, function: &TableFunction) -> SqlResult<Trace> {
        let mut traces = Vec::new();
        for argument in &function.arguments {
            traces.push(self.expr(argument)?);
        }
        for together in &function.together {
            traces.push(self.function_trace(together)?);
        }
        Ok(combined(traces))
    }

    fn source(&mut self, reference: &TableReference) -> SqlResult<Source> {
        let label = Some(
            reference
                .alias
                .clone()
                .unwrap_or_else(|| base_name(&reference.name.text).to_owned()),
        );
        if let Some(derived) = &reference.derived {
            let mut columns = self.query_outputs(&derived.query)?;
            for ((name, _), given) in columns.iter_mut().zip(&derived.column_names) {
                name.clone_from(&given.text);
            }
            let others = combined(columns.iter().map(|(_, trace)| trace.clone()));
            return Ok(Source {
                label,
                columns,
                others,
                needs_label: false,
            });
        }
        if let Some(generated) = &reference.generated {
            let others = match generated.as_ref() {
                GeneratedTable::Values(values) => {
                    let mut columns: Vec<(String, Trace)> = Vec::new();
                    for row in &values.rows {
                        for (at, value) in row.iter().enumerate() {
                            let trace = self.expr(value)?;
                            match columns.get_mut(at) {
                                Some((_, known)) => {
                                    *known = combined([known.take(), trace]);
                                }
                                None => {
                                    let name = values.column_names.get(at).map_or_else(
                                        || format!("column{}", at + 1),
                                        |name| name.text.clone(),
                                    );
                                    columns.push((name, trace));
                                }
                            }
                        }
                    }
                    return Ok(Source {
                        label,
                        columns,
                        others: None,
                        needs_label: false,
                    });
                }
                GeneratedTable::Function(function) => self.function_trace(function)?,
                GeneratedTable::Expansion(expansion) => {
                    let outputs = self.query_outputs(&expansion.query)?;
                    combined(outputs.into_iter().map(|(_, trace)| trace))
                }
                GeneratedTable::SystemColumns(table)
                | GeneratedTable::SystemColumnsAt(table, _) => {
                    return Ok(Source {
                        label,
                        columns: self.table_columns(table)?,
                        others: None,
                        needs_label: false,
                    });
                }
                GeneratedTable::Catalog(_)
                | GeneratedTable::Variable(_)
                | GeneratedTable::Sequence(_) => None,
            };
            return Ok(Source {
                label,
                columns: Vec::new(),
                others,
                needs_label: false,
            });
        }
        let common = self
            .common
            .iter()
            .rev()
            .find(|(name, _)| *name == reference.name.text)
            .map(|(_, columns)| columns.clone());
        let columns = match common {
            Some(columns) => columns,
            None => self.table_columns(&reference.name.text)?,
        };
        Ok(Source {
            label,
            columns,
            others: None,
            needs_label: false,
        })
    }

    /// Adds what the items of `from` offer to the innermost scope, one after another, so that a
    /// lateral item sees those before it.
    fn add_sources(&mut self, from: &FromClause) -> SqlResult<()> {
        for reference in references(from) {
            if let Some(inner) = crate::join_groups::members(reference) {
                self.add_sources(inner)?;
                continue;
            }
            let source = self.source(reference)?;
            if let Some(scope) = self.scopes.last_mut() {
                scope.push(source);
            }
        }
        Ok(())
    }

    fn open(&mut self, from: Option<&FromClause>) -> SqlResult<()> {
        self.scopes.push(Vec::new());
        match from {
            Some(from) => self.add_sources(from),
            None => Ok(()),
        }
    }

    fn close(&mut self) {
        self.scopes.pop();
    }

    /// The columns `*` over `from` lists, in order: those a `USING` or `NATURAL` join merges
    /// first, then the rest of each side. `next` is the place of `from`'s first item in the
    /// innermost scope.
    fn listed(&self, from: &FromClause, next: &mut usize) -> SqlResult<Vec<Listed>> {
        let mut columns = self.listed_item(&from.first, next)?;
        for join in &from.joins {
            let right = self.listed_item(&join.table, next)?;
            let merged: Vec<String> = match &join.condition {
                JoinCondition::Using { names, .. } => {
                    names.iter().map(|name| name.text.clone()).collect()
                }
                JoinCondition::Natural => columns
                    .iter()
                    .filter(|left| right.iter().any(|other| same_name(&left.name, &other.name)))
                    .map(|left| left.name.clone())
                    .collect(),
                JoinCondition::Always | JoinCondition::On(_) => Vec::new(),
            };
            let is_merged =
                |listed: &Listed| merged.iter().any(|name| same_name(name, &listed.name));
            let mut together: Vec<Listed> = merged
                .iter()
                .map(|name| Listed {
                    qualifier: None,
                    name: name.clone(),
                    trace: combined(
                        columns
                            .iter()
                            .chain(&right)
                            .filter(|listed| same_name(&listed.name, name))
                            .map(|listed| listed.trace.clone()),
                    ),
                })
                .collect();
            together.extend(columns.into_iter().filter(|listed| !is_merged(listed)));
            together.extend(right.into_iter().filter(|listed| !is_merged(listed)));
            columns = together;
        }
        Ok(columns)
    }

    fn listed_item(&self, reference: &TableReference, next: &mut usize) -> SqlResult<Vec<Listed>> {
        if let Some(inner) = crate::join_groups::members(reference) {
            return self.listed(inner, next);
        }
        let source = self.scopes.last().and_then(|scope| scope.get(*next));
        *next += 1;
        let Some(source) = source else {
            return Ok(Vec::new());
        };
        if source.columns.is_empty() && source.others.is_some() {
            return Err(unlisted(reference.name.position));
        }
        Ok(source
            .columns
            .iter()
            .map(|(name, trace)| Listed {
                qualifier: source.label.clone(),
                name: name.clone(),
                trace: trace.clone(),
            })
            .collect())
    }

    /// What a `*` or `label.*` stands for, when it reads a masked column. Every item it reads
    /// must be listable then: a generated table without known columns is not.
    fn wildcard(
        &self,
        from: Option<&FromClause>,
        qualifier: Option<&str>,
        position: usize,
    ) -> SqlResult<Option<Vec<Listed>>> {
        let scope = self.scopes.last().map(Vec::as_slice).unwrap_or_default();
        let read: Vec<&Source> = scope
            .iter()
            .filter(|source| !source.needs_label)
            .filter(|source| match qualifier {
                Some(qualifier) => is_label(source.label.as_deref(), qualifier),
                None => true,
            })
            .collect();
        if !read.iter().any(|source| source.is_masked()) {
            return Ok(None);
        }
        if read.iter().any(|source| source.columns.is_empty()) {
            return Err(unlisted(position));
        }
        if let (None, Some(from)) = (qualifier, from) {
            return self.listed(from, &mut 0).map(Some);
        }
        Ok(Some(
            read.into_iter()
                .flat_map(|source| {
                    source.columns.iter().map(|(name, trace)| Listed {
                        qualifier: source.label.clone(),
                        name: name.clone(),
                        trace: trace.clone(),
                    })
                })
                .collect(),
        ))
    }

    fn item_outputs(
        &mut self,
        items: &[SelectItem],
        from: Option<&FromClause>,
    ) -> SqlResult<Vec<(String, Trace)>> {
        let mut outputs = Vec::new();
        for item in items {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let name = alias
                        .clone()
                        .unwrap_or_else(|| crate::eval::output_name(expr));
                    outputs.push((name, self.expr(expr)?));
                }
                SelectItem::Wildcard {
                    qualifier,
                    position,
                } => match self.wildcard(from, qualifier.as_deref(), *position)? {
                    Some(listed) => {
                        outputs.extend(listed.into_iter().map(|one| (one.name, one.trace)));
                    }
                    None => {
                        let scope = self.scopes.last().map(Vec::as_slice).unwrap_or_default();
                        let open = scope
                            .iter()
                            .filter(|source| !source.needs_label)
                            .flat_map(|source| source.columns.iter().cloned());
                        outputs.extend(open);
                    }
                },
            }
        }
        Ok(outputs)
    }

    fn body_outputs(&mut self, body: &SetExpr) -> SqlResult<Vec<(String, Trace)>> {
        match body {
            SetExpr::Select(select) => {
                self.open(select.from.as_ref())?;
                let outputs = self.item_outputs(&select.items, select.from.as_ref());
                self.close();
                outputs
            }
            SetExpr::Query(query) => self.query_outputs(query),
            SetExpr::Operation(operation) => {
                let left = self.body_outputs(&operation.left)?;
                let right = self.body_outputs(&operation.right)?;
                Ok(left
                    .into_iter()
                    .zip(right.into_iter().map(|(_, trace)| trace))
                    .map(|((name, left), right)| (name, combined([left, right])))
                    .collect())
            }
        }
    }

    fn add_common_table(&mut self, table: &CommonTable, recursive: bool) -> SqlResult<()> {
        let named = |mut outputs: Vec<(String, Trace)>| {
            for ((name, _), given) in outputs.iter_mut().zip(&table.column_names) {
                name.clone_from(&given.text);
            }
            outputs
        };
        if !recursive {
            let outputs = named(self.query_outputs(&table.query)?);
            self.common.push((table.name.text.clone(), outputs));
            return Ok(());
        }
        let at = self.common.len();
        self.common.push((table.name.text.clone(), Vec::new()));
        let rounds = self.masks.len() + 1;
        for _ in 0..rounds {
            let outputs = named(self.query_outputs(&table.query)?);
            let settled = self
                .common
                .get(at)
                .is_some_and(|(_, known)| *known == outputs);
            self.common.truncate(at);
            self.common.push((table.name.text.clone(), outputs));
            if settled {
                return Ok(());
            }
        }
        if let Some((_, columns)) = self.common.get_mut(at)
            && columns.iter().any(|(_, trace)| trace.is_some())
        {
            for (_, trace) in columns {
                *trace = Some(MaskFunction::Default);
            }
        }
        Ok(())
    }

    fn query_outputs(&mut self, query: &Query) -> SqlResult<Vec<(String, Trace)>> {
        let known = self.common.len();
        for table in &query.with {
            self.add_common_table(table, query.recursive)?;
        }
        let outputs = self.body_outputs(&query.body);
        self.common.truncate(known);
        outputs
    }

    /// Masks `items`, and tells which it changed.
    fn mask_items(
        &mut self,
        items: &mut Vec<SelectItem>,
        from: Option<&FromClause>,
    ) -> SqlResult<Vec<Replaced>> {
        let mut replaced = Vec::new();
        let mut listed = Vec::with_capacity(items.len());
        for item in std::mem::take(items) {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let Some(function) = self.expr(&expr)? else {
                        listed.push(SelectItem::Expr { expr, alias });
                        continue;
                    };
                    let name = alias.unwrap_or_else(|| crate::eval::output_name(&expr));
                    replaced.push(Replaced {
                        ordinal: listed.len() as i64 + 1,
                        name: name.clone(),
                        original: expr.clone(),
                    });
                    listed.push(SelectItem::Expr {
                        expr: masked(expr, &function),
                        alias: Some(name),
                    });
                }
                SelectItem::Wildcard {
                    qualifier,
                    position,
                } => {
                    let Some(columns) = self.wildcard(from, qualifier.as_deref(), position)? else {
                        listed.push(SelectItem::Wildcard {
                            qualifier,
                            position,
                        });
                        continue;
                    };
                    for column in columns {
                        let expr = Expr {
                            kind: ExprKind::Column {
                                qualifier: column.qualifier,
                                name: column.name.clone(),
                            },
                            position,
                        };
                        let Some(function) = column.trace else {
                            listed.push(SelectItem::Expr {
                                expr,
                                alias: Some(column.name),
                            });
                            continue;
                        };
                        replaced.push(Replaced {
                            ordinal: listed.len() as i64 + 1,
                            name: column.name.clone(),
                            original: expr.clone(),
                        });
                        listed.push(SelectItem::Expr {
                            expr: masked(expr, &function),
                            alias: Some(column.name),
                        });
                    }
                }
            }
        }
        *items = listed;
        Ok(replaced)
    }

    fn select(&mut self, select: &mut Select, query_order: &mut [OrderItem]) -> SqlResult<()> {
        let from = select.from.take();
        self.open(from.as_ref())?;
        let replaced = self.mask_items(&mut select.items, from.as_ref());
        select.from = from;
        let replaced = replaced?;
        for grouped in &mut select.group_by {
            let is_input = matches!(
                &grouped.kind,
                ExprKind::Column { qualifier: None, name }
                    if self.scopes.last().is_some_and(|scope| {
                        scope.iter().any(|source| source.trace(name).is_some())
                    })
            );
            if !is_input {
                read_the_original(grouped, &replaced);
            }
        }
        if !select.distinct {
            for item in select.order_by.iter_mut().chain(query_order) {
                read_the_original(&mut item.expr, &replaced);
            }
        }
        self.close();
        Ok(())
    }

    fn body(&mut self, body: &mut SetExpr, order: &mut [OrderItem]) -> SqlResult<()> {
        match body {
            SetExpr::Select(select) => self.select(select, order),
            SetExpr::Query(query) => self.query(query),
            SetExpr::Operation(operation) => {
                self.body(&mut operation.left, &mut [])?;
                self.body(&mut operation.right, &mut [])
            }
        }
    }

    fn query(&mut self, query: &mut Query) -> SqlResult<()> {
        let known = self.common.len();
        for table in &query.with {
            self.add_common_table(table, query.recursive)?;
        }
        let walked = self.body(&mut query.body, &mut query.order_by);
        self.common.truncate(known);
        walked
    }

    /// Masks what a write returns of its target's rows.
    fn returning(
        &mut self,
        target: &TableReference,
        from: Option<&FromClause>,
        returning: &mut Option<Vec<SelectItem>>,
    ) -> SqlResult<()> {
        let Some(items) = returning else {
            return Ok(());
        };
        self.open_target(target, from)?;
        let replaced = self.mask_items(items, from);
        self.close();
        replaced.map(drop)
    }

    fn open_target(&mut self, target: &TableReference, from: Option<&FromClause>) -> SqlResult<()> {
        self.open(from)?;
        let source = self.source(target)?;
        let Some(scope) = self.scopes.last_mut() else {
            return Ok(());
        };
        for label in ROW_VERSIONS {
            scope.push(Source {
                label: Some(label.to_owned()),
                needs_label: true,
                ..source.clone()
            });
        }
        let is_listed = scope
            .iter()
            .any(|known| !known.needs_label && known.label == source.label);
        if !is_listed {
            scope.insert(0, source);
        }
        Ok(())
    }

    /// Masks what a write puts in a column that is not masked itself: a masked column's new value
    /// is computed from the real ones, and stays hidden from the role that writes it.
    fn assigned<'v>(
        &mut self,
        table: &str,
        assignments: impl IntoIterator<Item = (&'v Name, &'v mut InsertValue)>,
    ) -> SqlResult<()> {
        for (column, value) in assignments {
            let InsertValue::Expr(expr) = value else {
                continue;
            };
            if self.masks.of(table, &column.text).is_some() {
                continue;
            }
            if let Some(function) = self.expr(expr)? {
                let taken = std::mem::replace(
                    expr,
                    Expr {
                        kind: ExprKind::Literal(Literal::Null),
                        position: 0,
                    },
                );
                *expr = masked(taken, &function);
            }
        }
        Ok(())
    }
}

/// Makes a sort or group key that names an output by its number or its name read what the output
/// was computed from.
fn read_the_original(key: &mut Expr, replaced: &[Replaced]) {
    let found = match &key.kind {
        ExprKind::Literal(Literal::Integer(number)) => {
            replaced.iter().find(|output| output.ordinal == *number)
        }
        ExprKind::Column {
            qualifier: None,
            name,
        } => replaced.iter().find(|output| same_name(&output.name, name)),
        _ => None,
    };
    if let Some(output) = found {
        *key = output.original.clone();
    }
}

fn tracer<'a>(
    reader: &'a dyn KeyValueRead,
    tables: &'a mut TableCache,
    settings: &Settings,
) -> SqlResult<Option<Tracer<'a>>> {
    Ok(RoleMasks::for_role(reader, settings)?.map(|masks| Tracer {
        reader,
        tables,
        masks,
        scopes: Vec::new(),
        common: Vec::new(),
    }))
}

/// Masks the output of `select`, whose names are resolved.
pub(crate) fn mask_select(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    select: &mut Select,
) -> SqlResult<()> {
    match tracer(reader, tables, settings)? {
        Some(mut tracer) => tracer.select(select, &mut []),
        None => Ok(()),
    }
}

/// Masks the output of `query`, whose names are resolved.
pub(crate) fn mask_query(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    query: &mut Query,
) -> SqlResult<()> {
    match tracer(reader, tables, settings)? {
        Some(mut tracer) => tracer.query(query),
        None => Ok(()),
    }
}

/// Masks what an `INSERT` writes from masked columns, in its values and its conflict action, and
/// what it returns.
pub(crate) fn mask_insert(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    insert: &mut crate::ast::Insert,
) -> SqlResult<()> {
    let Some(mut tracer) = tracer(reader, tables, settings)? else {
        return Ok(());
    };
    if let InsertSource::Values(rows) = &mut insert.source {
        for value in rows.iter_mut().flatten() {
            if let InsertValue::Expr(expr) = value
                && let Some(function) = tracer.expr(expr)?
            {
                *expr = masked(expr.clone(), &function);
            }
        }
    }
    if let crate::ast::OnDuplicate::Update(assignments, _) = &mut insert.on_duplicate {
        tracer.open_target(&insert.table, None)?;
        let assigned = assignments.iter_mut().map(|(name, value)| (&*name, value));
        let walked = tracer.assigned(&insert.table.name.text, assigned);
        tracer.close();
        walked?;
    }
    tracer.returning(&insert.table, None, &mut insert.returning)
}

/// Masks what an `UPDATE` writes from masked columns, and what it returns.
pub(crate) fn mask_update(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    update: &mut crate::ast::Update,
) -> SqlResult<()> {
    let Some(mut tracer) = tracer(reader, tables, settings)? else {
        return Ok(());
    };
    let from = update.from.as_ref().map(joined_from);
    tracer.open_target(&update.table, from.as_ref())?;
    let assigned = update
        .assignments
        .iter_mut()
        .map(|(name, value)| (&*name, value));
    let walked = tracer.assigned(&update.table.name.text, assigned);
    tracer.close();
    walked?;
    tracer.returning(&update.table, from.as_ref(), &mut update.returning)
}

/// Masks what a `DELETE` returns.
pub(crate) fn mask_delete(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    delete: &mut crate::ast::Delete,
) -> SqlResult<()> {
    let Some(mut tracer) = tracer(reader, tables, settings)? else {
        return Ok(());
    };
    let from = delete.using.as_ref().map(joined_from);
    tracer.returning(&delete.table, from.as_ref(), &mut delete.returning)
}

/// Masks what a `MERGE` writes from masked columns, and what it returns.
pub(crate) fn mask_merge(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    merge: &mut crate::ast::MergeStatement,
) -> SqlResult<()> {
    let Some(mut tracer) = tracer(reader, tables, settings)? else {
        return Ok(());
    };
    let outputs = {
        tracer.open(merge.source.from.as_ref())?;
        let outputs = tracer.item_outputs(&merge.source.items, merge.source.from.as_ref());
        tracer.close();
        outputs?
    };
    let source = Source {
        label: merge.source_label.clone(),
        others: combined(outputs.iter().map(|(_, trace)| trace.clone())),
        columns: outputs,
        needs_label: false,
    };
    let target = merge.target.name.text.clone();
    tracer.open_target(&merge.target, None)?;
    if let Some(scope) = tracer.scopes.last_mut() {
        scope.push(source.clone());
    }
    let mut walked = Ok(());
    for clause in merge.matched.iter_mut().chain(&mut merge.by_source) {
        let assigned = clause
            .assignments
            .iter_mut()
            .map(|(name, value)| (&*name, value));
        walked = walked.and_then(|()| tracer.assigned(&target, assigned));
    }
    for insert in &mut merge.inserts {
        if let crate::ast::MergeInsertAction::Values { values, .. } = &mut insert.action {
            for value in values {
                if let InsertValue::Expr(expr) = value
                    && let Some(function) = tracer.expr(expr)?
                {
                    *expr = masked(expr.clone(), &function);
                }
            }
        }
    }
    let replaced = match &mut merge.output {
        Some(items) => tracer.mask_items(items, None).map(drop),
        None => Ok(()),
    };
    tracer.close();
    walked.and(replaced)
}

fn joined_from(joined: &JoinedTables) -> FromClause {
    joined.tables.clone()
}

/// The value of [`MASK_VALUE`].
pub(crate) fn mask_value(values: &[crate::types::Value]) -> SqlResult<crate::types::Value> {
    thread_local! {
        static LAST: std::cell::RefCell<Option<(String, MaskFunction)>> =
            const { std::cell::RefCell::new(None) };
    }
    let [crate::types::Value::Text(text), value] = values else {
        return Err(crate::encoding::corrupt("column mask"));
    };
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        if last.as_ref().is_none_or(|(known, _)| known != text) {
            *last = Some((text.clone(), MaskFunction::parse_stored(text)?));
        }
        Ok(match last.as_ref() {
            Some((_, function)) => function.apply(value),
            None => crate::types::Value::Null,
        })
    })
}
