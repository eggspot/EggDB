use crate::assigned_rows::{AssignedRow, assigned_field};
use crate::ast::{
    Delete, DerivedTable, Expr, ExprKind, FromClause, GeneratedTable, InsertValue, Join,
    JoinCondition, JoinKind, JoinedTables, Name, Query, Select, SelectItem, TableReference,
    TargetRowSecurity, Update,
};
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, Source, Sources, check_columns, reject_aggregates};
use crate::execute::{self, TableCache};
use crate::memory::WorkMemory;
use crate::merge::{PlannedUpdate, check_updated_rows, source_definition, store_updates_resolving};
use crate::partition_dml::{Members, MovedRow};
use crate::row_versions;
use crate::session::{OutputColumn, QueryResult};
use crate::statement_image::{BeforeStatement, RememberingWrite, RowsRead};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::subquery::RowSubqueries;
use crate::system_columns;
use crate::triggers::{Firing, RowOutcome, TriggerEvent};
use crate::types::Value;
use std::collections::HashSet;
use std::sync::Arc;

struct Item {
    label: String,
    definition: Arc<TableDefinition>,
    stored: Option<Arc<TableDefinition>>,
    only: bool,
    offset: usize,
}

impl Item {
    fn columns(&self) -> std::ops::Range<usize> {
        self.offset..self.offset + self.definition.columns.len()
    }

    /// The key of the row of `table`, the table this item reads, that `joined_row` holds;
    /// `None` where an outer join found none.
    fn key_in(&self, table: &TableDefinition, joined_row: &[Value]) -> Option<Vec<u8>> {
        let part = joined_row.get(self.columns())?;
        if table.primary_key.is_empty() {
            let at = self
                .definition
                .columns
                .iter()
                .position(|column| column.name == system_columns::ROW_ADDRESS_COLUMN)?;
            return match part.get(at)? {
                Value::Text(address) => system_columns::row_key_at_address(table, address),
                _ => None,
            };
        }
        let is_missing = |&index: &usize| part.get(index).is_none_or(Value::is_null);
        if table.primary_key.iter().any(is_missing) {
            return None;
        }
        Some(execute::row_key(table, part))
    }

    /// `reference`, which reads this item, without the rows `visible` does not hold for: nothing
    /// else in the statement reads the rows left out.
    fn visible_rows(&self, reference: &TableReference, visible: &Expr) -> TableReference {
        let position = reference.name.position;
        let items = self
            .definition
            .columns
            .iter()
            .map(|column| SelectItem::Expr {
                expr: Expr {
                    kind: ExprKind::Column {
                        qualifier: Some(self.label.clone()),
                        name: column.name.clone(),
                    },
                    position,
                },
                alias: Some(column.name.clone()),
            })
            .collect();
        let rows = every_column_select(
            FromClause {
                first: reference.clone(),
                joins: Vec::new(),
            },
            items,
            Some(visible.clone()),
        );
        let label = Name {
            text: self.label.clone(),
            position,
        };
        let mut derived = derived_table(rows, position);
        derived.barrier = true;
        TableReference {
            derived: Some(Box::new(derived)),
            ..TableReference::named(label, Some(self.label.clone()))
        }
    }
}

fn derived_table(rows: Select, position: usize) -> DerivedTable {
    DerivedTable {
        query: Query::of_select(rows, position),
        column_names: Vec::new(),
        dialect: crate::constraints::current_dialect(),
        lateral: false,
        hierarchy: None,
        barrier: false,
    }
}

/// A `FROM` item called `label` with the rows of `query`.
pub(crate) fn derived_query(query: Query, label: &str, position: usize) -> TableReference {
    let name = Name {
        text: label.to_owned(),
        position,
    };
    let placeholder = every_column_select(
        FromClause {
            first: TableReference::named(name.clone(), None),
            joins: Vec::new(),
        },
        Vec::new(),
        None,
    );
    TableReference {
        derived: Some(Box::new(DerivedTable {
            query,
            ..derived_table(placeholder, position)
        })),
        ..TableReference::named(name, Some(label.to_owned()))
    }
}

/// `rows` as a table in `FROM`, named `label`.
pub(crate) fn derived_from(rows: Select, label: &str, position: usize) -> TableReference {
    let name = Name {
        text: label.to_owned(),
        position,
    };
    TableReference {
        derived: Some(Box::new(derived_table(rows, position))),
        ..TableReference::named(name, Some(label.to_owned()))
    }
}

struct JoinedSource {
    from: FromClause,
    items: Vec<Item>,
}

/// A table the statement writes and where the joined tables list it.
#[derive(Clone, Copy)]
struct Written<'s> {
    at: usize,
    item: &'s Item,
    table: &'s Arc<TableDefinition>,
}

impl Written<'_> {
    /// `joined_row` with `changed` as this table's row.
    fn with_row(&self, joined_row: &[Value], changed: &[Value]) -> Vec<Value> {
        let mut row = joined_row.to_vec();
        if let Some(part) = row.get_mut(self.item.columns()) {
            for (slot, value) in part.iter_mut().zip(changed) {
                *slot = value.clone();
            }
            system_columns::renew(part, self.table, changed);
        }
        row
    }

    /// `joined_row` as `RETURNING` reads it after its row of this table became `new`, or was
    /// deleted, with both versions after the `width` joined columns when `versions` are read.
    fn returned_row(
        &self,
        joined_row: &[Value],
        new: Option<&[Value]>,
        width: usize,
        versions: bool,
    ) -> Vec<Value> {
        let mut row = match new {
            Some(new) => self.with_row(joined_row, new),
            None => joined_row.to_vec(),
        };
        row.truncate(width);
        if versions {
            let changed = new
                .and_then(|_| row.get(self.item.columns()))
                .map(<[Value]>::to_vec);
            row_versions::append_versions(
                &mut row,
                self.item.definition.columns.len(),
                joined_row.get(self.item.columns()),
                changed.as_deref(),
            );
        }
        row
    }
}

struct Matched {
    key: Vec<u8>,
    joined_row: usize,
}

fn not_writable(verb: &str, item: &Item, position: usize) -> SqlError {
    SqlError::not_supported(format!(
        "{verb} \"{}\" joined with other tables when it is a view, a subquery or a function",
        item.label
    ))
    .at(position)
}

fn width_mismatch() -> SqlError {
    SqlError::new(
        SqlState::INTERNAL_ERROR,
        "the joined rows of an UPDATE or DELETE do not have the joined tables' columns",
    )
}

pub(crate) fn full_from(target: &TableReference, joined: &JoinedTables) -> FromClause {
    if joined.target_at.is_some() {
        return joined.tables.clone();
    }
    let mut joins = Vec::with_capacity(joined.tables.joins.len() + 1);
    joins.push(Join {
        kind: JoinKind::Comma,
        table: joined.tables.first.clone(),
        condition: JoinCondition::Always,
        lateral_keys: None,
    });
    joins.extend(joined.tables.joins.iter().cloned());
    FromClause {
        first: target.clone(),
        joins,
    }
}

pub(crate) fn from_position(joined: &JoinedTables, listed_at: usize) -> usize {
    match joined.target_at {
        Some(_) => listed_at,
        None => listed_at + 1,
    }
}

fn target_position(joined: &JoinedTables) -> usize {
    joined.target_at.unwrap_or(0)
}

fn secured_position(joined: &JoinedTables, secured: &TargetRowSecurity) -> usize {
    match secured.listed_at {
        Some(listed_at) => from_position(joined, listed_at),
        None => target_position(joined),
    }
}

fn references(from: &FromClause) -> impl Iterator<Item = &TableReference> {
    std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
}

pub(crate) fn stored_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    reference: &TableReference,
) -> SqlResult<Option<Arc<TableDefinition>>> {
    if let Some(GeneratedTable::SystemColumns(name) | GeneratedTable::SystemColumnsAt(name, _)) =
        reference.generated.as_deref()
    {
        return tables.table(reader, name);
    }
    if reference.derived.is_some()
        || reference.generated.is_some()
        || crate::updatable_views::is_view(reader, tables, reference)?
    {
        return Ok(None);
    }
    tables.table(reader, &reference.name.text)
}

pub(crate) fn every_column_select(
    from: FromClause,
    items: Vec<SelectItem>,
    filter: Option<Expr>,
) -> Select {
    Select {
        distinct: false,
        items,
        from: Some(from),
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

fn listed_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    from: &FromClause,
    label: &str,
    position: usize,
) -> SqlResult<TableDefinition> {
    let select = every_column_select(
        from.clone(),
        vec![SelectItem::Wildcard {
            qualifier: Some(label.to_owned()),
            position,
        }],
        None,
    );
    let described = execute::select(reader, tables, &select, true)?;
    Ok(source_definition(
        &described.columns.unwrap_or_default(),
        label,
    ))
}

/// Reads `reference`, a table the statement writes, with its rows' addresses when nothing else
/// tells its rows apart or the statement names a system column.
fn show_system_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    reference: &mut TableReference,
    are_named: bool,
) -> SqlResult<()> {
    if reference.generated.is_some() {
        return Ok(());
    }
    let Some(table) = stored_table(reader, tables, reference)? else {
        return Ok(());
    };
    if !table.primary_key.is_empty() && !(are_named && system_columns::wanted_for(&table)) {
        return Ok(());
    }
    let name = reference.name.text.clone();
    if reference.alias.is_none() {
        reference.alias = Some(crate::schemas::base_name(&name).to_owned());
    }
    reference.generated = Some(Box::new(GeneratedTable::SystemColumns(name)));
    Ok(())
}

/// The tables `from` lists, of which the statement writes the ones at `written`.
fn joined_source(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    mut from: FromClause,
    written: &[usize],
    names_system_columns: bool,
) -> SqlResult<JoinedSource> {
    let listed =
        std::iter::once(&mut from.first).chain(from.joins.iter_mut().map(|join| &mut join.table));
    for (at, reference) in listed.enumerate() {
        if written.contains(&at) {
            show_system_columns(reader, tables, reference, names_system_columns)?;
        }
    }
    let mut items = Vec::new();
    let mut offset = 0;
    for reference in references(&from) {
        let stored = stored_table(reader, tables, reference)?;
        let (label, definition) = match &stored {
            Some(table) => (
                reference
                    .alias
                    .clone()
                    .unwrap_or_else(|| table.name.clone()),
                match &reference.generated {
                    Some(_) => Arc::new(system_columns::with_system_columns(table)),
                    None => Arc::clone(table),
                },
            ),
            None => {
                let label = reference
                    .alias
                    .clone()
                    .unwrap_or_else(|| reference.name.text.clone());
                let position = reference.name.position;
                let listed = listed_columns(reader, tables, &from, &label, position)?;
                (label, Arc::new(listed))
            }
        };
        let width = definition.columns.len();
        items.push(Item {
            label,
            definition,
            stored,
            only: reference.only,
            offset,
        });
        offset += width;
    }
    Ok(JoinedSource { from, items })
}

/// The label of each table `from` lists and the names of the columns it shows.
pub(crate) fn columns_by_label(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    from: &FromClause,
) -> SqlResult<Vec<(String, Vec<String>)>> {
    let source = joined_source(reader, tables, from.clone(), &[], false)?;
    Ok(source
        .items
        .iter()
        .map(|item| {
            let columns = item
                .definition
                .columns
                .iter()
                .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
                .map(|column| column.name.clone())
                .collect();
            (item.label.clone(), columns)
        })
        .collect())
}

/// The write `INSTEAD OF` triggers of the view at the main target carry out for each joined row.
struct InsteadOf<'s> {
    event: TriggerEvent,
    target: &'s TableReference,
    joined: &'s JoinedTables,
    assignments: &'s [(Name, InsertValue)],
    filter: Option<&'s Expr>,
    returning: &'s Option<Vec<SelectItem>>,
    rows_read: RowsRead,
}

impl InsteadOf<'_> {
    /// Fires the triggers; `None` when the target is no view that has any for the event.
    fn fire(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
    ) -> SqlResult<Option<QueryResult>> {
        let main = target_position(self.joined);
        let relation = tables.relation(&*writer, &self.target.name.text)?;
        let Some(execute::Relation::View(view)) = relation else {
            return Ok(None);
        };
        let names: Vec<&str> = self
            .assignments
            .iter()
            .map(|(name, _)| name.text.as_str())
            .collect();
        let Some(mut firing) = Firing::for_view(&mut *writer, tables, &view, self.event, &names)?
        else {
            return Ok(None);
        };
        let position = self.target.name.position;
        let mut from = full_from(self.target, self.joined);
        let image = BeforeStatement::of(&*writer);
        let settings = crate::pg_catalog::statement_settings();
        let shown = crate::name_resolution::read_by_query(
            image.reader(self.rows_read),
            tables,
            Some(&settings),
            self.target,
        )?;
        let listed = match main.checked_sub(1) {
            None => Some(&mut from.first),
            Some(join) => from.joins.get_mut(join).map(|join| &mut join.table),
        };
        if let Some(listed) = listed {
            *listed = shown;
        }
        let source = joined_source(image.reader(self.rows_read), tables, from, &[], false)?;
        let extra: Vec<Expr> = self
            .assignments
            .iter()
            .map(
                |(_, value)| match (assigned_field(value).and_then(|field| field.row), value) {
                    (Some(row), _) => row.clone(),
                    (None, InsertValue::Expr(expr)) => expr.clone(),
                    (None, InsertValue::Default) => Expr {
                        kind: ExprKind::Literal(crate::ast::Literal::Null),
                        position,
                    },
                },
            )
            .collect();
        let mut memory = WorkMemory::new();
        let rows = source.joined_rows(
            image.reader(self.rows_read),
            tables,
            self.filter,
            position,
            &extra,
            &mut memory,
        )?;
        let Some(item) = source.items.get(main) else {
            return Ok(None);
        };
        let mut targets = Vec::with_capacity(self.assignments.len());
        for (name, _) in self.assignments {
            targets.push(
                item.definition
                    .column_index(&name.text)
                    .ok_or_else(|| unknown_column(name))?,
            );
        }
        let versions = row_versions::mentions_versions(self.returning.as_deref());
        let width = source.width();
        let may_miss_target = self
            .joined
            .tables
            .joins
            .iter()
            .any(|join| matches!(join.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full));
        let mut answered = Vec::new();
        let mut count = 0usize;
        for row in rows {
            let old: Vec<Value> = row
                .get(item.columns())
                .map(<[Value]>::to_vec)
                .unwrap_or_default();
            if may_miss_target && old.iter().all(Value::is_null) {
                continue;
            }
            let mut new = (self.event == TriggerEvent::Update).then(|| old.clone());
            if let Some(new) = &mut new {
                let mut assigned_row = AssignedRow::default();
                let computed = row.iter().skip(width).cloned();
                for ((value, &target), (_, written)) in computed.zip(&targets).zip(self.assignments)
                {
                    let value = match assigned_field(written) {
                        Some(field) => assigned_row.value(&field, |_| Ok(value))?,
                        None => value,
                    };
                    if let Some(slot) = new.get_mut(target) {
                        *slot = value;
                    }
                }
            }
            let outcome = firing.instead_row(writer, tables, Some(old.as_slice()), new.as_mut())?;
            if outcome == RowOutcome::Skip {
                continue;
            }
            count += 1;
            if self.returning.is_some() {
                let mut shown = row;
                shown.truncate(width);
                if let (Some(part), Some(new)) = (shown.get_mut(item.columns()), &new) {
                    part.clone_from_slice(new);
                }
                if versions {
                    let columns = item.definition.columns.len();
                    row_versions::append_versions(&mut shown, columns, Some(&old), new.as_deref());
                }
                answered.push(shown);
            }
        }
        firing.finish();
        let sources = source.sources(versions.then_some(main));
        let scope = Scope::Many(&sources);
        let mut returning = self.returning.clone();
        let subqueries =
            execute::returning_subqueries(&*writer, tables, &mut returning, scope, self.rows_read)?;
        let command = if self.event == TriggerEvent::Update {
            "UPDATE"
        } else {
            "DELETE"
        };
        let answer = Answer {
            returning: &returning,
            subqueries: subqueries.as_ref(),
            rows_read: self.rows_read,
            rows: answered,
            tag: format!("{command} {count}"),
        };
        answer.result(&*writer, scope).map(Some)
    }
}

impl JoinedSource {
    /// Leaves out the rows of the written tables that the role's policies hide.
    fn hide_secured_rows(&mut self, joined: &JoinedTables) {
        for secured in &joined.row_security {
            let at = secured_position(joined, secured);
            let reference = match at.checked_sub(1) {
                None => Some(&mut self.from.first),
                Some(join) => self.from.joins.get_mut(join).map(|join| &mut join.table),
            };
            if let (Some(item), Some(reference), Some(visible)) =
                (self.items.get(at), reference, &secured.conditions.visible)
            {
                *reference = item.visible_rows(reference, visible);
            }
        }
    }

    fn width(&self) -> usize {
        self.items.last().map_or(0, |item| item.columns().end)
    }

    /// The joined tables, and with `versions_of` the rows of that table before and after the
    /// change, which stand after the joined row.
    fn sources(&self, versions_of: Option<usize>) -> Sources<'_> {
        let mut list: Vec<Source<'_>> = self
            .items
            .iter()
            .map(|item| Source {
                table: &item.definition,
                label: &item.label,
                offset: item.offset,
            })
            .collect();
        if let Some(item) = versions_of.and_then(|at| self.items.get(at)) {
            list.extend(row_versions::version_sources(
                &item.definition,
                self.width(),
            ));
        }
        let star = self
            .items
            .iter()
            .flat_map(|item| {
                item.definition
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, column)| !crate::temp_tables::is_hidden_column(&column.name))
                    .map(move |(index, _)| item.offset + index)
            })
            .collect();
        Sources {
            list,
            merged: Vec::new(),
            out_of_reach: Vec::new(),
            star,
            merged_names: Vec::new(),
            full_merged: Vec::new(),
        }
    }

    fn selection(&self, filter: Option<&Expr>, position: usize, extra: &[Expr]) -> Select {
        let mut items = Vec::with_capacity(self.width() + extra.len());
        for item in &self.items {
            if item.stored.is_none() {
                items.push(SelectItem::Wildcard {
                    qualifier: Some(item.label.clone()),
                    position,
                });
                continue;
            }
            for column in &item.definition.columns {
                items.push(SelectItem::Expr {
                    expr: Expr {
                        kind: ExprKind::Column {
                            qualifier: Some(item.label.clone()),
                            name: column.name.clone(),
                        },
                        position,
                    },
                    alias: None,
                });
            }
        }
        for expr in extra {
            items.push(SelectItem::Expr {
                expr: expr.clone(),
                alias: None,
            });
        }
        every_column_select(self.from.clone(), items, filter.cloned())
    }

    /// The joined rows that pass `filter`, each followed by the values of `extra`.
    fn joined_rows(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        filter: Option<&Expr>,
        position: usize,
        extra: &[Expr],
        memory: &mut WorkMemory,
    ) -> SqlResult<Vec<Vec<Value>>> {
        let selection = self.selection(filter, position, extra);
        let selected = execute::select(reader, tables, &selection, false)?;
        let width = self.width() + extra.len();
        for row in &selected.rows {
            if row.len() != width {
                return Err(width_mismatch());
            }
            memory.charge_row(row)?;
        }
        Ok(selected.rows)
    }

    fn writable(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        at: usize,
        verb: &str,
        position: usize,
    ) -> SqlResult<Written<'_>> {
        let Some(item) = self.items.get(at) else {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "an UPDATE or DELETE writes a table it does not join",
            ));
        };
        let Some(table) = &item.stored else {
            return Err(not_writable(verb, item, position));
        };
        if crate::partition_dml::has_members(reader, tables, &table.name, item.only)? {
            return Err(SqlError::not_supported(format!(
                "{verb} a partitioned or inherited table that the joined tables list by name"
            ))
            .at(position));
        }
        Ok(Written { at, item, table })
    }
}

/// The rows of a written table that the joined rows hold, each once, without those the
/// statement has changed already.
fn matched_rows(
    image: &BeforeStatement<'_>,
    rows_read: RowsRead,
    written: Written<'_>,
    joined_rows: &[Vec<Value>],
    memory: &mut WorkMemory,
) -> SqlResult<Vec<Matched>> {
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut matched = Vec::new();
    for (joined_row, row) in joined_rows.iter().enumerate() {
        let Some(key) = written.item.key_in(written.table, row) else {
            continue;
        };
        if seen.contains(&key) || rows_read == RowsRead::BeforeStatement && image.has_changed(&key)
        {
            continue;
        }
        memory.charge(key.len() * 2)?;
        seen.insert(key.clone());
        matched.push(Matched { key, joined_row });
    }
    Ok(matched)
}

pub(crate) fn join_conditions(joined: &JoinedTables) -> impl Iterator<Item = &Expr> {
    joined
        .tables
        .joins
        .iter()
        .filter_map(|join| match &join.condition {
            JoinCondition::On(on) => Some(on),
            _ => None,
        })
}

fn returning_exprs(returning: &Option<Vec<SelectItem>>) -> impl Iterator<Item = &Expr> {
    returning.iter().flatten().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    })
}

fn ambiguous_column(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::AMBIGUOUS_COLUMN,
        format!("Column '{}' in field list is ambiguous", name.text),
    )
    .with_vendor_code(1052)
    .at(name.position)
}

fn unknown_column(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_COLUMN,
        format!("Unknown column '{}' in 'field list'", name.text),
    )
    .with_vendor_code(1054)
    .at(name.position)
}

pub(crate) fn column_owner(
    references: &[(usize, Arc<TableDefinition>)],
    name: &Name,
) -> SqlResult<usize> {
    let owners: Vec<usize> = references
        .iter()
        .filter(|(_, table)| table.column_index(&name.text).is_some())
        .map(|(at, _)| *at)
        .collect();
    match owners.as_slice() {
        [owner] => Ok(*owner),
        [] => Err(unknown_column(name)),
        _ => Err(ambiguous_column(name)),
    }
}

fn assigned_items(listed: usize, update: &Update, joined: &JoinedTables) -> Vec<usize> {
    let main = target_position(joined);
    (0..update.assignments.len())
        .map(|at| match joined.assigned_at.get(at).copied().flatten() {
            Some(listed_at) => from_position(joined, listed_at).min(listed),
            None => main,
        })
        .collect()
}

type KeyedRow = (Vec<u8>, Vec<Value>);

fn current_rows(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    matched: Vec<Matched>,
) -> SqlResult<(Vec<KeyedRow>, Vec<usize>)> {
    let mut rows = Vec::with_capacity(matched.len());
    let mut joined = Vec::with_capacity(matched.len());
    for Matched { key, joined_row } in matched {
        if let Some(row) = execute::stored_row(reader, table, &key)? {
            rows.push((key, row));
            joined.push(joined_row);
        }
    }
    Ok((rows, joined))
}

/// What a statement answers: its tag, and its `RETURNING` list for each of `rows`.
struct Answer<'a> {
    returning: &'a Option<Vec<SelectItem>>,
    subqueries: Option<&'a RowSubqueries>,
    rows_read: RowsRead,
    rows: Vec<Vec<Value>>,
    tag: String,
}

impl Answer<'_> {
    fn result(self, reader: &dyn KeyValueRead, scope: Scope<'_>) -> SqlResult<QueryResult> {
        let image = BeforeStatement::of(reader);
        let correlation = execute::repeated(self.subqueries)
            .map(|found| found.correlation(image.reader(self.rows_read)));
        let returned =
            execute::returned_rows(self.returning, scope, &self.rows, correlation.as_ref())?;
        Ok(match returned {
            Some((columns, rows)) => QueryResult::rows(self.tag, columns, rows),
            None => QueryResult::command(self.tag),
        })
    }
}

fn assigned_exprs(update: &Update) -> impl Iterator<Item = &Expr> + Clone {
    update
        .assignments
        .iter()
        .filter_map(|(_, value)| match value {
            InsertValue::Expr(expr) => Some(expr),
            InsertValue::Default => None,
        })
}

pub(crate) fn update(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    joined: &JoinedTables,
    mut moved: Option<&mut Vec<MovedRow>>,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let position = update.table.name.position;
    if let Some((table, members)) = target_members(&*writer, tables, &update.table, joined)? {
        return crate::partition_dml::update(
            writer, tables, update, &table, &members, moved, rows_read,
        );
    }
    if rows_read == RowsRead::AsStored && execute::returning_mentions_subquery(&update.returning) {
        let mut remembering = RememberingWrite::new(writer);
        return self::update(
            &mut remembering,
            tables,
            update,
            joined,
            moved,
            RowsRead::BeforeStatement,
        );
    }
    let instead = InsteadOf {
        event: TriggerEvent::Update,
        target: &update.table,
        joined,
        assignments: &update.assignments,
        filter: update.filter.as_ref(),
        returning: &update.returning,
        rows_read,
    };
    if let Some(result) = instead.fire(writer, tables)? {
        return Ok(result);
    }
    let on_tables = {
        let image = BeforeStatement::of(&*writer);
        crate::updatable_views::joined_update_on_tables(
            image.reader(rows_read),
            tables,
            update,
            joined,
        )?
    };
    if let Some(on_tables) = &on_tables
        && let Some(joined) = &on_tables.from
    {
        return self::update(writer, tables, on_tables, joined, moved, rows_read);
    }
    let from = full_from(&update.table, joined);
    let main = target_position(joined);
    let assigned = assigned_items(references(&from).count(), update, joined);
    let mut targets: Vec<usize> = Vec::new();
    for &at in &assigned {
        if !targets.contains(&at) {
            targets.push(at);
        }
    }
    let names_system_columns = system_columns::named_among(
        assigned_exprs(update)
            .chain(&update.filter)
            .chain(returning_exprs(&update.returning))
            .chain(join_conditions(joined)),
    );
    let source = {
        let image = BeforeStatement::of(&*writer);
        let mut source = joined_source(
            image.reader(rows_read),
            tables,
            from,
            &targets,
            names_system_columns,
        )?;
        source.hide_secured_rows(joined);
        source
    };
    let mut written_tables = Vec::with_capacity(targets.len());
    for &at in &targets {
        written_tables.push(source.writable(&*writer, tables, at, "UPDATE", position)?);
    }
    let computed_in_query: Vec<usize> = update
        .assignments
        .iter()
        .enumerate()
        .filter(|(_, (_, value))| matches!(value, InsertValue::Expr(expr) if crate::subquery::mentions_subquery(expr)))
        .map(|(index, _)| index)
        .collect();
    let extra: Vec<Expr> = computed_in_query
        .iter()
        .filter_map(|&index| {
            let value = &update.assignments[index].1;
            match (assigned_field(value).and_then(|field| field.row), value) {
                (Some(subquery), _) => Some(subquery.clone()),
                (None, InsertValue::Expr(expr)) => Some(expr.clone()),
                (None, InsertValue::Default) => None,
            }
        })
        .collect();
    if let Some(filter) = &update.filter {
        reject_aggregates(filter, "WHERE")?;
    }
    let versions = row_versions::mentions_versions(update.returning.as_deref());
    let sources = source.sources(versions.then_some(main));
    let scope = Scope::Many(&sources);
    for expr in assigned_exprs(update) {
        reject_aggregates(expr, "UPDATE")?;
        if !crate::subquery::mentions_subquery(expr) {
            check_columns(expr, scope)?;
        }
    }
    let mut returning = update.returning.clone();
    let subqueries =
        execute::returning_subqueries(&*writer, tables, &mut returning, scope, rows_read)?;
    execute::returned_columns(&returning, scope)?;
    let width = source.width();
    let mut memory = WorkMemory::new();
    let (joined_rows, matches) = {
        let image = BeforeStatement::of(&*writer);
        let filter = update.filter.as_ref();
        let rows = source.joined_rows(
            image.reader(rows_read),
            tables,
            filter,
            position,
            &extra,
            &mut memory,
        )?;
        let mut matches = Vec::with_capacity(written_tables.len());
        for &written in &written_tables {
            matches.push(matched_rows(
                &image,
                rows_read,
                written,
                &rows,
                &mut memory,
            )?);
        }
        (rows, matches)
    };
    let rule = execute::assignment_rule(crate::constraints::current_dialect());
    let mut affected = 0usize;
    let mut returned_rows = Vec::new();
    for (&target, matched) in written_tables.iter().zip(matches) {
        let table = target.table;
        let written: Vec<usize> = (0..assigned.len())
            .filter(|&assignment| assigned[assignment] == target.at)
            .collect();
        let assignments: Vec<(Name, InsertValue)> = written
            .iter()
            .map(|&assignment| update.assignments[assignment].clone())
            .collect();
        let columns = execute::updated_columns(table, &assignments)?;
        execute::check_updated_to_default(table, &columns, &assignments)?;
        let (target_rows, joined_at) = current_rows(&*writer, table, matched)?;
        let mut planned = Vec::with_capacity(target_rows.len());
        for (target_index, ((_, old_row), &joined_row)) in
            target_rows.iter().zip(&joined_at).enumerate()
        {
            let row = target.with_row(&joined_rows[joined_row], old_row);
            let evaluator = Evaluator {
                scope,
                row: &row,
                correlation: None,
            };
            let mut new_row = old_row.clone();
            let mut assigned_row = AssignedRow::default();
            for (((_, value), &column), &assignment) in
                assignments.iter().zip(&columns).zip(&written)
            {
                let computed = computed_in_query
                    .iter()
                    .position(|&index| index == assignment)
                    .and_then(|slot| joined_rows[joined_row].get(width + slot));
                let field_of_row = match assigned_field(value) {
                    Some(field) => Some(
                        assigned_row
                            .value(&field, |_| computed.cloned().ok_or_else(width_mismatch))?,
                    ),
                    None => None,
                };
                let value = match field_of_row.as_ref().or(computed) {
                    Some(computed) => InsertValue::Expr(Expr {
                        kind: ExprKind::Constant {
                            sql_type: computed.sql_type(),
                            value: computed.clone(),
                        },
                        position,
                    }),
                    None => value.clone(),
                };
                new_row[column] = execute::assigned_value(&evaluator, &value, table, column, rule)?;
            }
            memory.charge_row(&new_row)?;
            planned.push(PlannedUpdate {
                target_index,
                new_row,
                source_index: Some(joined_row),
            });
        }
        let stored = store_updates_resolving(
            writer,
            tables,
            table,
            &target_rows,
            &columns,
            planned,
            &mut memory,
            update.conflict_resolution,
            moved.as_deref_mut(),
        )?;
        if let Some(secured) = joined
            .row_security
            .iter()
            .find(|secured| secured_position(joined, secured) == target.at)
        {
            let image = BeforeStatement::of(&*writer);
            let new_rows = stored
                .changes
                .iter()
                .map(|(_, _, new_row)| new_row.as_slice());
            check_updated_rows(
                image.reader(rows_read),
                tables,
                secured,
                table,
                &target.item.label,
                new_rows,
            )?;
        }
        affected += stored.changes.len();
        if target.at == main && update.returning.is_some() {
            for ((_, _, new_row), joined_row) in stored.changes.iter().zip(&stored.sources) {
                let Some(joined_row) = joined_row.and_then(|at| joined_rows.get(at)) else {
                    continue;
                };
                returned_rows.push(target.returned_row(joined_row, Some(new_row), width, versions));
            }
        }
    }
    let answer = Answer {
        returning: &returning,
        subqueries: subqueries.as_ref(),
        rows_read,
        rows: returned_rows,
        tag: format!("UPDATE {affected}"),
    };
    answer.result(&*writer, scope)
}

fn target_members(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    joined: &JoinedTables,
) -> SqlResult<Option<(Arc<TableDefinition>, Members)>> {
    if joined.target_at.is_some() || !joined.more_targets_at.is_empty() {
        return Ok(None);
    }
    let Some(table) = stored_table(reader, tables, target)? else {
        return Ok(None);
    };
    Ok(
        crate::partition_dml::members_of(reader, tables, &table, target, None)?
            .map(|members| (table, members)),
    )
}

fn delete_matched(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    matched: Vec<Matched>,
) -> SqlResult<Vec<usize>> {
    let (rows, joined_at) = current_rows(&*writer, table, matched)?;
    let mut firing = Firing::for_table(&mut *writer, tables, table, TriggerEvent::Delete, &[])?;
    let mut kept = Vec::with_capacity(rows.len());
    let mut kept_joined = Vec::with_capacity(rows.len());
    for ((key, row), joined_row) in rows.into_iter().zip(joined_at) {
        if let Some(firing) = firing.as_mut()
            && firing.has_before()
            && firing.before_row(writer, tables, Some(row.as_slice()), None)? == RowOutcome::Skip
        {
            continue;
        }
        kept.push((key, row));
        kept_joined.push(joined_row);
    }
    let deleted: Vec<Vec<Value>> = match &firing {
        Some(_) => kept.iter().map(|(_, row)| row.clone()).collect(),
        None => Vec::new(),
    };
    execute::delete_rows(writer, tables, table, kept, &mut |_| Ok(()))?;
    if let Some(mut firing) = firing {
        for row in &deleted {
            firing.after_row(writer, tables, Some(row.as_slice()), None)?;
        }
        firing.finish();
    }
    Ok(kept_joined)
}

pub(crate) fn delete(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
    joined: &JoinedTables,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let position = delete.table.name.position;
    if let Some((table, members)) = target_members(&*writer, tables, &delete.table, joined)? {
        return crate::partition_dml::delete(
            writer, tables, delete, &table, &members, true, rows_read,
        );
    }
    if rows_read == RowsRead::AsStored && execute::returning_mentions_subquery(&delete.returning) {
        let mut remembering = RememberingWrite::new(writer);
        return self::delete(
            &mut remembering,
            tables,
            delete,
            joined,
            RowsRead::BeforeStatement,
        );
    }
    let instead = InsteadOf {
        event: TriggerEvent::Delete,
        target: &delete.table,
        joined,
        assignments: &[],
        filter: delete.filter.as_ref(),
        returning: &delete.returning,
        rows_read,
    };
    if let Some(result) = instead.fire(writer, tables)? {
        return Ok(result);
    }
    let on_tables = {
        let image = BeforeStatement::of(&*writer);
        crate::updatable_views::joined_delete_on_tables(
            image.reader(rows_read),
            tables,
            delete,
            joined,
        )?
    };
    if let Some(on_tables) = &on_tables
        && let Some(joined) = &on_tables.using
    {
        return self::delete(writer, tables, on_tables, joined, rows_read);
    }
    let main = target_position(joined);
    let mut targets = vec![main];
    for &listed_at in &joined.more_targets_at {
        let at = from_position(joined, listed_at);
        if !targets.contains(&at) {
            targets.push(at);
        }
    }
    let names_system_columns = system_columns::named_among(
        delete
            .filter
            .iter()
            .chain(returning_exprs(&delete.returning))
            .chain(join_conditions(joined)),
    );
    let source = {
        let image = BeforeStatement::of(&*writer);
        let from = full_from(&delete.table, joined);
        let mut source = joined_source(
            image.reader(rows_read),
            tables,
            from,
            &targets,
            names_system_columns,
        )?;
        source.hide_secured_rows(joined);
        source
    };
    let mut written_tables = Vec::with_capacity(targets.len());
    for &at in &targets {
        written_tables.push(source.writable(&*writer, tables, at, "DELETE FROM", position)?);
    }
    if let Some(filter) = &delete.filter {
        reject_aggregates(filter, "WHERE")?;
    }
    let versions = row_versions::mentions_versions(delete.returning.as_deref());
    let sources = source.sources(versions.then_some(main));
    let scope = Scope::Many(&sources);
    let mut returning = delete.returning.clone();
    let subqueries =
        execute::returning_subqueries(&*writer, tables, &mut returning, scope, rows_read)?;
    execute::returned_columns(&returning, scope)?;
    let mut memory = WorkMemory::new();
    let (joined_rows, matches) = {
        let image = BeforeStatement::of(&*writer);
        let filter = delete.filter.as_ref();
        let rows = source.joined_rows(
            image.reader(rows_read),
            tables,
            filter,
            position,
            &[],
            &mut memory,
        )?;
        let mut matches = Vec::with_capacity(written_tables.len());
        for &written in &written_tables {
            matches.push(matched_rows(
                &image,
                rows_read,
                written,
                &rows,
                &mut memory,
            )?);
        }
        (rows, matches)
    };
    let mut affected = 0usize;
    let mut returned_rows = Vec::new();
    for (&target, matched) in written_tables.iter().zip(matches) {
        let deleted = delete_matched(writer, tables, target.table, matched)?;
        affected += deleted.len();
        if target.at == main && delete.returning.is_some() {
            returned_rows.extend(
                deleted
                    .into_iter()
                    .filter_map(|joined_row| joined_rows.get(joined_row))
                    .map(|joined_row| {
                        target.returned_row(joined_row, None, source.width(), versions)
                    }),
            );
        }
    }
    let answer = Answer {
        returning: &returning,
        subqueries: subqueries.as_ref(),
        rows_read,
        rows: returned_rows,
        tag: format!("DELETE {affected}"),
    };
    answer.result(&*writer, scope)
}

pub(crate) fn update_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    update: &Update,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    match &update.from {
        None => described_columns(reader, tables, &update.table, &update.returning),
        Some(joined) => joined_columns(reader, tables, &update.table, joined, &update.returning),
    }
}

pub(crate) fn delete_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    delete: &Delete,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    match &delete.using {
        None => described_columns(reader, tables, &delete.table, &delete.returning),
        Some(joined) => joined_columns(reader, tables, &delete.table, joined, &delete.returning),
    }
}

fn described_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    returning: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    let described = crate::system_columns::described_returning(reader, tables, target, returning)?;
    execute::returning_columns(reader, tables, target, &described)
}

fn joined_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    joined: &JoinedTables,
    returning: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    if returning.is_none() {
        return Ok(None);
    }
    let main = target_position(joined);
    let names_system_columns = system_columns::named_among(returning_exprs(returning));
    let mut from = full_from(target, joined);
    let shown_at: Vec<usize> = std::iter::once(main)
        .chain(
            joined
                .row_security
                .iter()
                .map(|secured| secured_position(joined, secured)),
        )
        .collect();
    for at in shown_at {
        let listed = match at.checked_sub(1) {
            None => Some(&mut from.first),
            Some(join) => from.joins.get_mut(join).map(|join| &mut join.table),
        };
        if let Some(listed) = listed
            && listed.derived.is_none()
            && listed.generated.is_none()
            && crate::updatable_views::is_view(reader, tables, listed)?
        {
            *listed = crate::name_resolution::read_by_query(reader, tables, None, listed)?;
        }
    }
    let source = joined_source(reader, tables, from, &[main], names_system_columns)?;
    let versions = row_versions::mentions_versions(returning.as_deref());
    let sources = source.sources(versions.then_some(main));
    execute::returned_columns(returning, Scope::Many(&sources))
}
