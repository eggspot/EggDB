use crate::Dialect;
use crate::assigned_rows::{AssignedRow, assigned_field};
use crate::ast::{
    BinaryOperator, Expr, ExprKind, Insert, InsertSource, InsertValue, MergeInsertAction,
    MergeStatement, MergeUpdate, Name, OnDuplicate, Overriding, RowSecurityConditions, SelectItem,
    TableReference, TargetRowSecurity,
};
use crate::constraints::PreparedChecks;
use crate::encoding::{Column, TableDefinition, ViewDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, Source, Sources, check_columns, reject_aggregates};
use crate::execute::{self, Relation, TableCache};
use crate::memory::WorkMemory;
use crate::partition_dml::{Members, MovedRow};
use crate::session::{OutputColumn, QueryResult};
use crate::statement_image::{BeforeStatement, RememberingWrite, RowsRead};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::subquery::{Correlation, RowSubqueries};
use crate::triggers::{Firing, RoutedStatement, RowOutcome, TriggerEvent};
use crate::types::{SqlType, Value, equality_key};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

pub(crate) const MERGE_ACTION: &str = "*merge_action*";
pub(crate) const ACTION_SOURCE: &str = "*merge action*";
pub(crate) const ACTION_COLUMN: &str = "$action";
const VIEW_CHECK: &str = "\u{2}view check";

fn unstable_rows() -> SqlError {
    if crate::constraints::current_dialect() == Dialect::PostgreSql {
        return SqlError::new(
            SqlState::CARDINALITY_VIOLATION,
            "MERGE command cannot affect row a second time",
        )
        .with_hint("Ensure that not more than one source row matches any one target row.");
    }
    SqlError::new(
        SqlState::CARDINALITY_VIOLATION,
        "unable to get a stable set of rows in the source tables",
    )
    .with_oracle_code(30926)
}

fn on_column_updated(name: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_COLUMN_REFERENCE,
        format!(
            "Columns referenced in the ON Clause cannot be updated: \"{}\"",
            crate::lexer::swap_uniform_case(name)
        ),
    )
    .with_oracle_code(38104)
    .at(position)
}

fn subquery_refused(clause: &str, position: usize) -> SqlError {
    SqlError::not_supported(format!("subqueries in the {clause} clause of MERGE")).at(position)
}

pub(crate) fn source_definition(
    columns: &[crate::session::OutputColumn],
    label: &str,
) -> TableDefinition {
    TableDefinition {
        name: label.to_owned(),
        columns: columns
            .iter()
            .map(|column| Column {
                name: column.name.clone(),
                sql_type: column.sql_type.unwrap_or(SqlType::Text),
                not_null: false,
                default: None,
                auto_increment: false,
            })
            .collect(),
        primary_key: Vec::new(),
        ..TableDefinition::default()
    }
}

fn target_columns_in(expr: &Expr, scope: Scope<'_>, width: usize, found: &mut Vec<usize>) {
    if let ExprKind::Column { qualifier, name } = &expr.kind
        && let Ok(offset) = scope.column(qualifier.as_deref(), name, expr.position)
        && offset < width
    {
        found.push(offset);
    }
    for child in crate::eval::children(expr) {
        target_columns_in(child, scope, width, found);
    }
}

fn assigned_columns(table: &TableDefinition, update: &MergeUpdate) -> SqlResult<Vec<usize>> {
    let mut columns = Vec::with_capacity(update.assignments.len());
    for (name, _) in &update.assignments {
        let index = target_index(table, name)?;
        if columns.contains(&index) {
            return Err(
                SqlError::new(SqlState::DUPLICATE_COLUMN, "duplicate column name")
                    .with_oracle_code(957)
                    .at(name.position),
            );
        }
        columns.push(index);
    }
    Ok(columns)
}

fn target_index(table: &TableDefinition, name: &Name) -> SqlResult<usize> {
    table.column_index(&name.text).ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{}\" does not exist", name.text),
        )
        .at(name.position)
    })
}

fn same_family(a: SqlType, b: SqlType) -> bool {
    let exact = |sql_type: SqlType| {
        matches!(
            sql_type,
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt | SqlType::Numeric(_)
        )
    };
    (exact(a) && exact(b)) || crate::join::type_family(a) == crate::join::type_family(b)
}

fn equality_columns(
    on: &Expr,
    scope: Scope<'_>,
    target: &TableDefinition,
    source_types: &[Option<SqlType>],
) -> Vec<(usize, usize)> {
    let width = target.columns.len();
    let conjuncts: Vec<&Expr> = match &on.kind {
        ExprKind::And(parts) => parts.iter().collect(),
        _ => vec![on],
    };
    let offset = |expr: &Expr| match &expr.kind {
        ExprKind::Column { qualifier, name } => {
            scope.column(qualifier.as_deref(), name, expr.position).ok()
        }
        _ => None,
    };
    let mut pairs = Vec::new();
    for conjunct in conjuncts {
        let ExprKind::Binary(BinaryOperator::Equal, left, right) = &conjunct.kind else {
            continue;
        };
        let (Some(a), Some(b)) = (offset(left), offset(right)) else {
            continue;
        };
        let (on_target, on_source) = match (a < width, b < width) {
            (true, false) => (a, b - width),
            (false, true) => (b, a - width),
            _ => continue,
        };
        if source_types[on_source]
            .is_some_and(|source_type| same_family(target.columns[on_target].sql_type, source_type))
        {
            pairs.push((on_target, on_source));
        }
    }
    pairs
}

fn key_of(row: &[Value], columns: impl Iterator<Item = usize>) -> Option<Vec<u8>> {
    let mut key = Vec::new();
    for column in columns {
        let value = row.get(column)?;
        if value.is_null() {
            return None;
        }
        equality_key(&mut key, value);
    }
    Some(key)
}

struct SourceIndex {
    rows: HashMap<Vec<u8>, Vec<usize>>,
}

impl SourceIndex {
    fn build(
        equalities: &[(usize, usize)],
        rows: &[Vec<Value>],
        memory: &mut WorkMemory,
    ) -> SqlResult<Option<Self>> {
        if equalities.is_empty() {
            return Ok(None);
        }
        let mut index: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        for (position, row) in rows.iter().enumerate() {
            let Some(key) = key_of(row, equalities.iter().map(|(_, source)| *source)) else {
                continue;
            };
            memory.charge(key.len() + std::mem::size_of::<usize>() * 2)?;
            index.entry(key).or_default().push(position);
        }
        Ok(Some(Self { rows: index }))
    }

    fn candidates(&self, equalities: &[(usize, usize)], target_row: &[Value]) -> &[usize] {
        key_of(target_row, equalities.iter().map(|(target, _)| *target))
            .and_then(|key| self.rows.get(&key))
            .map_or(&[], Vec::as_slice)
    }
}

struct Joined<'a> {
    scope: Scope<'a>,
    target_width: usize,
    correlation: Option<&'a Correlation<'a>>,
}

impl Joined<'_> {
    fn row(&self, target: &[Value], source: &[Value]) -> Vec<Value> {
        let mut row = Vec::with_capacity(self.target_width + source.len());
        if target.is_empty() {
            row.resize(self.target_width, Value::Null);
        } else {
            row.extend_from_slice(target);
        }
        row.extend_from_slice(source);
        row
    }

    fn evaluator<'e>(&'e self, row: &'e [Value]) -> Evaluator<'e> {
        Evaluator {
            scope: self.scope,
            row,
            correlation: self.correlation,
        }
    }

    fn holds(&self, condition: Option<&Expr>, row: &[Value], clause: &str) -> SqlResult<bool> {
        match condition {
            Some(condition) => Ok(self.evaluator(row).boolean(condition, clause)? == Some(true)),
            None => Ok(true),
        }
    }

    fn value(&self, expr: &Expr, row: &[Value], hint: Option<SqlType>) -> SqlResult<Value> {
        self.evaluator(row).eval(expr, hint)
    }

    fn target_type(&self, column: usize) -> Option<SqlType> {
        self.scope.column_type(column)
    }

    fn source_width(&self) -> usize {
        self.scope
            .sources()
            .get(1)
            .map_or(0, |source| source.table.columns.len())
    }
}

struct TargetPart {
    table: Arc<TableDefinition>,
    columns: Option<Vec<usize>>,
    rows: Vec<(Vec<u8>, Vec<Value>)>,
}

impl TargetPart {
    fn of(
        reader: &dyn KeyValueRead,
        table: &Arc<TableDefinition>,
        named: &TableDefinition,
        memory: &mut WorkMemory,
    ) -> SqlResult<Self> {
        let columns = named
            .columns
            .iter()
            .map(|column| {
                table.column_index(&column.name).ok_or_else(|| {
                    SqlError::new(
                        SqlState::INTERNAL_ERROR,
                        format!("table \"{}\" lacks column \"{}\"", table.name, column.name),
                    )
                })
            })
            .collect::<SqlResult<Vec<usize>>>()?;
        let same_layout = columns.len() == table.columns.len()
            && columns.iter().enumerate().all(|(at, &column)| at == column);
        let rows = execute::every_row(reader, table)?;
        for (key, row) in &rows {
            memory.charge(WorkMemory::row_bytes(row) + key.len())?;
        }
        Ok(Self {
            table: Arc::clone(table),
            columns: (!same_layout).then_some(columns),
            rows,
        })
    }

    fn column(&self, named: usize) -> usize {
        match &self.columns {
            Some(columns) => columns.get(named).copied().unwrap_or(named),
            None => named,
        }
    }

    fn as_named<'r>(&self, row: &'r [Value]) -> Cow<'r, [Value]> {
        match &self.columns {
            Some(columns) => Cow::Owned(
                columns
                    .iter()
                    .map(|&column| row.get(column).cloned().unwrap_or(Value::Null))
                    .collect(),
            ),
            None => Cow::Borrowed(row),
        }
    }
}

struct Targets {
    parts: Vec<TargetPart>,
    members: Option<Members>,
}

impl Targets {
    fn read(
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        table: &Arc<TableDefinition>,
        written: &TableReference,
        memory: &mut WorkMemory,
    ) -> SqlResult<Self> {
        let mut parts = Vec::new();
        let members = Self::collect(reader, tables, table, table, written, memory, &mut parts)?;
        Ok(Self { parts, members })
    }

    fn collect(
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        table: &Arc<TableDefinition>,
        named: &TableDefinition,
        written: &TableReference,
        memory: &mut WorkMemory,
        parts: &mut Vec<TargetPart>,
    ) -> SqlResult<Option<Members>> {
        let Some(members) = crate::partition_dml::members_of(reader, tables, table, written, None)?
        else {
            parts.push(TargetPart::of(reader, table, named, memory)?);
            return Ok(None);
        };
        for reference in members.references(written) {
            let member = tables.require_target(reader, &reference.name, "merge into")?;
            Self::collect(reader, tables, &member, named, &reference, memory, parts)?;
        }
        Ok(Some(members))
    }

    /// The rows `view` shows, for a statement its `INSTEAD OF` triggers carry out.
    fn of_view(
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        table: &Arc<TableDefinition>,
        view: &TableReference,
        memory: &mut WorkMemory,
    ) -> SqlResult<Self> {
        let mut rows = Vec::new();
        for row in crate::triggers::every_shown_row(reader, tables, view)? {
            memory.charge_row(&row)?;
            rows.push((Vec::new(), row));
        }
        let shown = TargetPart {
            table: Arc::clone(table),
            columns: None,
            rows,
        };
        Ok(Self {
            parts: vec![shown],
            members: None,
        })
    }

    fn row(&self, place: RowPlace) -> (&TargetPart, &(Vec<u8>, Vec<Value>)) {
        let part = &self.parts[place.part];
        (part, &part.rows[place.row])
    }

    fn places(&self) -> impl Iterator<Item = RowPlace> + '_ {
        self.parts
            .iter()
            .enumerate()
            .flat_map(|(part, found)| (0..found.rows.len()).map(move |row| RowPlace { part, row }))
    }
}

#[derive(Clone, Copy)]
struct RowPlace {
    part: usize,
    row: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClauseSide {
    Matched,
    BySource,
}

struct RowAction {
    side: ClauseSide,
    clause_index: usize,
    place: RowPlace,
    source_index: Option<usize>,
}

impl RowAction {
    fn clause<'m>(&self, merge: &'m MergeStatement) -> &'m MergeUpdate {
        match self.side {
            ClauseSide::Matched => &merge.matched[self.clause_index],
            ClauseSide::BySource => &merge.by_source[self.clause_index],
        }
    }

    fn output_order(&self, deletes: bool) -> (u8, usize) {
        match (self.side, deletes) {
            (ClauseSide::Matched, _) => (0, self.clause_index),
            (ClauseSide::BySource, true) => (1, 0),
            (ClauseSide::BySource, false) => (2, self.clause_index),
        }
    }
}

struct InsertedSource {
    source_index: usize,
    clause_index: usize,
}

struct PlannedActions {
    rows: Vec<RowAction>,
    inserted: Vec<InsertedSource>,
}

impl PlannedActions {
    fn limit_to(&mut self, top: Option<&Expr>) -> SqlResult<()> {
        let limit = execute::row_limit(top)?;
        if !limit.is_limited() {
            return Ok(());
        }
        let mut room = limit.rows_to_take(self.rows.len() + self.inserted.len());
        self.rows.truncate(room);
        room -= self.rows.len();
        self.inserted.truncate(room);
        Ok(())
    }
}

struct PlannedInsert {
    source_index: usize,
    values: Vec<(usize, InsertValue)>,
}

struct PlannedWrites {
    actions: Vec<RowAction>,
    deletes: Vec<Vec<PlannedDelete>>,
    updates: Vec<Vec<PlannedUpdate>>,
    inserts: Vec<(Option<Overriding>, Vec<PlannedInsert>)>,
}

struct PlannedDelete {
    key: Vec<u8>,
    row: Vec<Value>,
    action: usize,
}

/// What a row an `INSERT ... ON CONFLICT` handles is to its table, which tells the policies it must meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckedRow {
    Proposed,
    InTheWay,
    Updated,
}

pub(crate) struct Security<'m> {
    policies: Option<Cow<'m, RowSecurityConditions>>,
    subqueries: Option<RowSubqueries>,
}

impl<'m> Security<'m> {
    /// Refuses `row` of `table` unless it meets what the role's policies ask of it.
    pub(crate) fn check(
        &self,
        reader: &dyn KeyValueRead,
        scope: Scope<'_>,
        table: &str,
        row: &[Value],
        checked: CheckedRow,
    ) -> SqlResult<()> {
        let correlation = self.correlation(reader);
        let rows = PolicyRows {
            scope,
            correlation: correlation.as_ref(),
            policies: self.policies(),
            table,
        };
        match checked {
            CheckedRow::Updated => rows.check_updated(row),
            CheckedRow::Proposed => {
                let condition = rows
                    .policies
                    .and_then(|policies| policies.inserted.as_ref());
                if rows.meets(condition, row)? {
                    Ok(())
                } else {
                    Err(crate::row_security::new_row_violation(table))
                }
            }
            CheckedRow::InTheWay => {
                let condition = rows
                    .policies
                    .and_then(|policies| policies.updatable.as_ref());
                if rows.meets(condition, row)? {
                    Ok(())
                } else {
                    Err(crate::row_security::conflicting_row_violation(table))
                }
            }
        }
    }

    pub(crate) fn prepare(
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        written: Option<&'m RowSecurityConditions>,
        scope: Scope<'_>,
    ) -> SqlResult<Self> {
        let Some(written) = written else {
            return Ok(Self {
                policies: None,
                subqueries: None,
            });
        };
        let mut policies = written.clone();
        let conditions: Vec<&mut Expr> = [
            &mut policies.visible,
            &mut policies.updatable,
            &mut policies.deletable,
            &mut policies.updated,
            &mut policies.inserted,
        ]
        .into_iter()
        .flatten()
        .chain(
            policies
                .checked_by_view
                .iter_mut()
                .map(|(_, condition)| condition),
        )
        .collect();
        if !conditions
            .iter()
            .any(|condition| crate::subquery::mentions_subquery(condition))
        {
            return Ok(Self {
                policies: Some(Cow::Borrowed(written)),
                subqueries: None,
            });
        }
        let subqueries = crate::subquery::prepare_in_place(reader, tables, conditions, scope)?;
        Ok(Self {
            policies: Some(Cow::Owned(policies)),
            subqueries: Some(subqueries),
        })
    }

    fn policies(&self) -> Option<&RowSecurityConditions> {
        self.policies.as_deref()
    }

    fn correlation<'a>(&'a self, reader: &'a dyn KeyValueRead) -> Option<Correlation<'a>> {
        correlation_of(self.subqueries.as_ref(), reader)
    }
}

fn correlation_of<'a>(
    subqueries: Option<&'a RowSubqueries>,
    reader: &'a dyn KeyValueRead,
) -> Option<Correlation<'a>> {
    subqueries
        .filter(|found| found.is_correlated())
        .map(|found| found.correlation(reader))
}

fn first_holding(
    joined: &Joined<'_>,
    clauses: &[MergeUpdate],
    row: &[Value],
    clause_name: &str,
) -> SqlResult<Option<usize>> {
    for (index, clause) in clauses.iter().enumerate() {
        if joined.holds(clause.condition.as_ref(), row, clause_name)? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

fn checked_assignments(
    table: &TableDefinition,
    clause: &MergeUpdate,
    on_columns: &[usize],
) -> SqlResult<Vec<usize>> {
    let columns = assigned_columns(table, clause)?;
    for ((name, _), index) in clause.assignments.iter().zip(&columns) {
        if on_columns.contains(index) {
            return Err(on_column_updated(&name.text, name.position));
        }
    }
    execute::check_updated_to_default(table, &columns, &clause.assignments)?;
    Ok(columns)
}

struct Labels {
    target: String,
    source: String,
}

impl Labels {
    fn of(merge: &MergeStatement, target_name: &str) -> SqlResult<Self> {
        let target = merge
            .target
            .alias
            .clone()
            .unwrap_or_else(|| crate::schemas::base_name(target_name).to_owned());
        let source = merge.source_label.clone().unwrap_or_default();
        if target == source && crate::constraints::current_dialect() == Dialect::PostgreSql {
            return Err(SqlError::new(
                SqlState::DUPLICATE_ALIAS,
                format!("name \"{target}\" specified more than once"),
            )
            .with_detail("The name is used both as MERGE target table and data source.")
            .at(merge.target.name.position));
        }
        Ok(Self { target, source })
    }
}

fn joined_sources<'a>(
    table: &'a TableDefinition,
    source_table: &'a TableDefinition,
    labels: &'a Labels,
) -> Sources<'a> {
    let target_width = table.columns.len();
    Sources {
        list: vec![
            Source {
                table,
                label: &labels.target,
                offset: 0,
            },
            Source {
                table: source_table,
                label: &labels.source,
                offset: target_width,
            },
        ],
        merged: Vec::new(),
        out_of_reach: Vec::new(),
        star: (0..target_width + source_table.columns.len()).collect(),
        merged_names: Vec::new(),
        full_merged: Vec::new(),
    }
}

/// PostgreSQL's `WHEN NOT MATCHED` clauses read the source alone and its `WHEN NOT MATCHED BY
/// SOURCE` clauses the target alone, since the other side has no row: an unqualified name is a
/// column of the side they read, and one of the other side is refused.
fn name_one_side(
    merge: &mut MergeStatement,
    table: &TableDefinition,
    source_table: &TableDefinition,
    labels: &Labels,
    scope: Scope<'_>,
) -> SqlResult<()> {
    let width = table.columns.len();
    for insert in &mut merge.inserts {
        let mut exprs: Vec<&mut Expr> = insert.condition.iter_mut().collect();
        if let MergeInsertAction::Values { values, .. } = &mut insert.action {
            exprs.extend(values.iter_mut().filter_map(assigned_expr));
        }
        for expr in exprs {
            name_columns_of(expr, source_table, &labels.source);
            refuse_columns_in(expr, scope, &(0..width))?;
        }
    }
    for clause in &mut merge.by_source {
        let values = clause
            .assignments
            .iter_mut()
            .filter_map(|(_, value)| assigned_expr(value));
        for expr in values.chain(&mut clause.condition) {
            name_columns_of(expr, table, &labels.target);
            refuse_columns_in(expr, scope, &(width..usize::MAX))?;
        }
    }
    Ok(())
}

fn assigned_expr(value: &mut InsertValue) -> Option<&mut Expr> {
    match value {
        InsertValue::Expr(expr) => Some(expr),
        InsertValue::Default => None,
    }
}

fn name_columns_of(expr: &mut Expr, table: &TableDefinition, label: &str) {
    if let ExprKind::Column { qualifier, name } = &mut expr.kind
        && qualifier.is_none()
        && table.column_index(name).is_some()
    {
        *qualifier = Some(label.to_owned());
    }
    for child in crate::eval::children_mut(expr) {
        name_columns_of(child, table, label);
    }
}

fn refuse_columns_in(expr: &Expr, scope: Scope<'_>, absent: &Range<usize>) -> SqlResult<()> {
    if let ExprKind::Column { qualifier, name } = &expr.kind
        && let Ok(offset) = scope.column(qualifier.as_deref(), name, expr.position)
        && absent.contains(&offset)
    {
        return Err(column_of_absent_row(qualifier.as_deref(), name).at(expr.position));
    }
    for child in crate::eval::children(expr) {
        refuse_columns_in(child, scope, absent)?;
    }
    Ok(())
}

fn column_of_absent_row(qualifier: Option<&str>, name: &str) -> SqlError {
    match qualifier {
        Some(label) => SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!("invalid reference to FROM-clause entry for table \"{label}\""),
        )
        .with_detail(format!(
            "There is an entry for table \"{label}\", but it cannot be referenced from this part of the query."
        )),
        None => SqlError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{name}\" does not exist"),
        )
        .with_detail(format!(
            "There is a column named \"{name}\", but it cannot be referenced from this part of the query."
        )),
    }
}

fn check_clauses(merge: &MergeStatement) -> SqlResult<()> {
    for expr in merge.clause_exprs() {
        reject_aggregates(expr, "MERGE")?;
    }
    if crate::constraints::current_dialect() == Dialect::PostgreSql {
        return Ok(());
    }
    for item in merge.output.iter().flatten() {
        if let SelectItem::Expr { expr, .. } = item
            && crate::subquery::mentions_subquery(expr)
        {
            return Err(subquery_refused("OUTPUT", expr.position));
        }
    }
    Ok(())
}

/// Whether `merge` runs subqueries after its first write: those of `RETURNING`, and of a
/// `DELETE WHERE` that tests the updated rows.
fn reads_while_writing(merge: &MergeStatement) -> bool {
    let tests_updated_rows = |clause: &MergeUpdate| {
        !clause.assignments.is_empty()
            && clause
                .delete_condition
                .as_ref()
                .is_some_and(crate::subquery::mentions_subquery)
    };
    execute::returning_mentions_subquery(&merge.output)
        || merge
            .matched
            .iter()
            .chain(&merge.by_source)
            .any(tests_updated_rows)
}

/// What a `MERGE` changes: the table it names, the table under the view it names (with the
/// statement that changes it), or the view itself when its `INSTEAD OF` triggers do the work.
enum MergeTarget {
    Table,
    TableOfView(Box<MergeStatement>),
    View(Arc<ViewDefinition>),
}

impl MergeTarget {
    fn of(
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        merge: &MergeStatement,
        source_columns: &[OutputColumn],
    ) -> SqlResult<Self> {
        if !matches!(
            crate::constraints::current_dialect(),
            Dialect::PostgreSql | Dialect::Oracle
        ) {
            return Ok(Self::Table);
        }
        let relation = tables
            .relation(reader, &merge.target.name.text)
            .map_err(|error| error.at_if_unplaced(merge.target.name.position))?;
        let Some(Relation::View(view)) = relation else {
            return Ok(Self::Table);
        };
        Labels::of(merge, &view.name)?;
        if replaced_by_triggers(reader, merge, &view)? {
            return Ok(Self::View(view));
        }
        let on_table =
            crate::updatable_views::merge_on_table(reader, tables, merge, source_columns)?;
        Ok(Self::TableOfView(Box::new(on_table)))
    }

    fn statement<'m>(&'m self, written: &'m MergeStatement) -> &'m MergeStatement {
        match self {
            Self::TableOfView(on_table) => on_table,
            Self::Table | Self::View(_) => written,
        }
    }

    fn definition(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        merge: &MergeStatement,
    ) -> SqlResult<Arc<TableDefinition>> {
        match self {
            Self::View(view) => Ok(Arc::new(crate::triggers::view_table(view))),
            Self::Table | Self::TableOfView(_) => {
                tables.require_target(reader, &merge.target.name, "merge into")
            }
        }
    }
}

fn replaced_by_triggers(
    reader: &dyn KeyValueRead,
    merge: &MergeStatement,
    view: &ViewDefinition,
) -> SqlResult<bool> {
    let clauses = || merge.matched.iter().chain(&merge.by_source);
    let used = [
        (merge.inserts_rows(), TriggerEvent::Insert),
        (
            clauses().any(|clause| !clause.assignments.is_empty()),
            TriggerEvent::Update,
        ),
        (
            clauses().any(MergeUpdate::only_deletes),
            TriggerEvent::Delete,
        ),
    ];
    let mut replaced = 0usize;
    let mut kept = 0usize;
    for (_, event) in used.into_iter().filter(|(is_used, _)| *is_used) {
        if crate::triggers::has_instead_of(reader, &view.name, event)? {
            replaced += 1;
        } else {
            kept += 1;
        }
    }
    if replaced == 0 {
        return Ok(false);
    }
    let position = merge.target.name.position;
    if crate::constraints::current_dialect() == Dialect::Oracle {
        return Err(SqlError::not_supported(
            "MERGE not supported on join view or view with INSTEAD OF trigger.",
        )
        .with_oracle_code(38106)
        .at(position));
    }
    if kept > 0 {
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot merge into view \"{}\"", crate::schemas::display(&view.name)),
        )
        .with_detail("MERGE is not supported for views with INSTEAD OF triggers for some actions but not all.")
        .with_hint(
            "To enable merging into the view, either provide a full set of INSTEAD OF triggers or drop the existing INSTEAD OF triggers.",
        )
        .at(position));
    }
    Ok(true)
}

pub(crate) fn merge(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    merge: &MergeStatement,
) -> SqlResult<QueryResult> {
    merge_reading(writer, tables, merge, RowsRead::AsStored)
}

/// [`merge`] whose source, target rows and subqueries are the rows `rows_read` tells.
pub(crate) fn merge_reading(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    merge: &MergeStatement,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    check_clauses(merge)?;
    if rows_read == RowsRead::AsStored && reads_while_writing(merge) {
        let mut remembering = RememberingWrite::new(writer);
        return merge_reading(&mut remembering, tables, merge, RowsRead::BeforeStatement);
    }
    let postgresql = crate::constraints::current_dialect() == Dialect::PostgreSql;
    let source = {
        let image = BeforeStatement::of(&*writer);
        execute::select(image.reader(rows_read), tables, &merge.source, false)?
    };
    let source_columns = source.columns.clone().unwrap_or_default();
    let mut memory = WorkMemory::new();
    for row in &source.rows {
        memory.charge_row(row)?;
    }
    let target = MergeTarget::of(&*writer, tables, merge, &source_columns)?;
    let written = target.statement(merge);
    let table = target.definition(&*writer, tables, written)?;
    let mut targets = {
        let image = BeforeStatement::of(&*writer);
        let reader = image.reader(rows_read);
        match &target {
            MergeTarget::View(_) => {
                Targets::of_view(reader, tables, &table, &written.target, &mut memory)?
            }
            MergeTarget::Table | MergeTarget::TableOfView(_) => {
                Targets::read(reader, tables, &table, &written.target, &mut memory)?
            }
        }
    };
    let labels = Labels::of(written, &table.name)?;
    let source_table = source_definition(&source_columns, &labels.source);
    let sources = joined_sources(&table, &source_table, &labels);
    let scope = Scope::Many(&sources);
    let target_scope = Scope::One(Source {
        table: &table,
        label: &labels.target,
        offset: 0,
    });
    let mut prepared = written.clone();
    if postgresql {
        name_one_side(&mut prepared, &table, &source_table, &labels, scope)?;
    }
    let mentions_subquery = prepared
        .clause_exprs()
        .into_iter()
        .any(crate::subquery::mentions_subquery);
    let subqueries = if mentions_subquery {
        let image = BeforeStatement::of(&*writer);
        let exprs = prepared.clause_exprs_mut();
        Some(crate::subquery::prepare_in_place(
            image.reader(rows_read),
            tables,
            exprs,
            scope,
        )?)
    } else {
        None
    };
    let merge = &prepared;
    for expr in merge.clause_exprs() {
        check_columns(expr, scope)?;
    }
    let security = {
        let image = BeforeStatement::of(&*writer);
        Security::prepare(
            image.reader(rows_read),
            tables,
            written.row_security.as_deref(),
            target_scope,
        )?
    };
    let action_table = action_definition();
    let shows_versions = crate::row_versions::mentions_versions(merge.output.as_deref());
    let output_sources = returning_sources(
        &table,
        &source_table,
        &action_table,
        &labels,
        shows_versions,
    );
    let output_scope = Scope::Many(&output_sources);
    let mut returned = merge.output.clone();
    let output_subqueries = if postgresql {
        execute::returning_subqueries(&*writer, tables, &mut returned, output_scope, rows_read)?
    } else {
        None
    };
    let mut on_columns = Vec::new();
    if crate::constraints::current_dialect() == Dialect::Oracle {
        target_columns_in(&merge.on, scope, table.columns.len(), &mut on_columns);
    }
    let matched_columns = merge
        .matched
        .iter()
        .map(|clause| checked_assignments(&table, clause, &on_columns))
        .collect::<SqlResult<Vec<_>>>()?;
    let by_source_columns = merge
        .by_source
        .iter()
        .map(|clause| checked_assignments(&table, clause, &[]))
        .collect::<SqlResult<Vec<_>>>()?;
    let mut updated_columns: Vec<usize> = Vec::new();
    for &column in matched_columns.iter().chain(&by_source_columns).flatten() {
        if !updated_columns.contains(&column) {
            updated_columns.push(column);
        }
    }
    let insert_columns = merge
        .inserts
        .iter()
        .map(|insert| inserted_columns(&table, &insert.action, merge.target.name.position))
        .collect::<SqlResult<Vec<_>>>()?;
    let planned = {
        let image = BeforeStatement::of(&*writer);
        let reader = image.reader(rows_read);
        let correlation = correlation_of(subqueries.as_ref(), reader);
        let joined = Joined {
            scope,
            target_width: table.columns.len(),
            correlation: correlation.as_ref(),
        };
        let policy_correlation = security.correlation(reader);
        let policies = PolicyRows {
            scope: target_scope,
            correlation: policy_correlation.as_ref(),
            policies: security.policies(),
            table: &table.name,
        };
        policies.keep_visible(&mut targets)?;
        let mut actions = plan_actions(
            merge,
            &joined,
            &table,
            &source_columns,
            &source.rows,
            &targets,
            &mut memory,
        )?;
        actions.limit_to(merge.top.as_ref())?;
        for action in &actions.rows {
            let (_, (key, _)) = targets.row(action.place);
            if image.has_changed(key) {
                return Err(unstable_rows());
            }
        }
        plan_writes(
            merge,
            &joined,
            &policies,
            &targets,
            &source.rows,
            [&matched_columns, &by_source_columns],
            &insert_columns,
            actions,
            &mut memory,
        )?
    };
    let run = MergeRun {
        merge,
        written,
        table: &table,
        targets: &targets,
        scope,
        target_scope,
        source_rows: &source.rows,
        security: &security,
        subqueries: subqueries.as_ref(),
        updated_columns: &updated_columns,
        rows_read,
    };
    let mut outputs: Vec<OutputRow> = Vec::new();
    let affected = match &target {
        MergeTarget::View(view) => {
            run.fire_instead_of(writer, tables, view, planned, &mut outputs)?
        }
        MergeTarget::Table | MergeTarget::TableOfView(_) => {
            run.write(writer, tables, planned, &mut memory, &mut outputs)?
        }
    };
    let tag = format!("MERGE {affected}");
    let Some(items) = &merge.output else {
        return Ok(QueryResult::command(tag));
    };
    outputs.sort_by_key(|output| output.order);
    let (columns, rows) = if postgresql {
        let rows = returning_input(
            source_table.columns.len(),
            table.columns.len(),
            &source.rows,
            outputs,
            shows_versions,
        );
        let image = BeforeStatement::of(&*writer);
        let correlation = correlation_of(output_subqueries.as_ref(), image.reader(rows_read));
        execute::returned_rows(&returned, output_scope, &rows, correlation.as_ref())?
            .unwrap_or_default()
    } else {
        output_rows(
            items,
            &table,
            &source_table,
            &labels.source,
            &source.rows,
            outputs,
        )?
    };
    Ok(QueryResult::rows(tag, columns, rows))
}

/// A planned `MERGE` on its way to the store: `merge` is the statement with its subqueries
/// prepared, `written` the one before.
struct MergeRun<'a> {
    merge: &'a MergeStatement,
    written: &'a MergeStatement,
    table: &'a Arc<TableDefinition>,
    targets: &'a Targets,
    scope: Scope<'a>,
    target_scope: Scope<'a>,
    source_rows: &'a [Vec<Value>],
    security: &'a Security<'a>,
    subqueries: Option<&'a RowSubqueries>,
    updated_columns: &'a [usize],
    rows_read: RowsRead,
}

impl MergeRun<'_> {
    fn clauses(&self) -> impl Iterator<Item = &MergeUpdate> {
        self.merge.matched.iter().chain(&self.merge.by_source)
    }

    fn write(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
        planned: PlannedWrites,
        memory: &mut WorkMemory,
        outputs: &mut Vec<OutputRow>,
    ) -> SqlResult<usize> {
        let PlannedWrites {
            actions,
            deletes,
            updates,
            inserts,
        } = planned;
        let mut affected = 0usize;
        if self.clauses().any(MergeUpdate::only_deletes) {
            affected += self.delete(writer, tables, &actions, deletes, outputs)?;
        }
        if !self.updated_columns.is_empty() {
            affected += self.update(writer, tables, &actions, updates, memory, outputs)?;
        }
        for (overriding, rows) in inserts {
            affected += insert_planned(
                writer,
                tables,
                self.written,
                self.table,
                overriding,
                rows,
                outputs,
            )?;
        }
        Ok(affected)
    }

    fn delete(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
        actions: &[RowAction],
        deletes: Vec<Vec<PlannedDelete>>,
        outputs: &mut Vec<OutputRow>,
    ) -> SqlResult<usize> {
        let mut affected = 0usize;
        let routed = open_route(
            writer,
            tables,
            self.table,
            self.targets,
            TriggerEvent::Delete,
            &[],
        )?;
        for (part, rows) in self.targets.parts.iter().zip(deletes) {
            if rows.is_empty() && self.targets.members.is_some() {
                continue;
            }
            for PlannedDelete { row, action, .. } in
                delete_planned(writer, tables, &part.table, rows)?
            {
                affected += 1;
                if self.merge.output.is_some() {
                    let action = &actions[action];
                    outputs.push(OutputRow {
                        order: action.output_order(true),
                        inserted: None,
                        deleted: Some(part.as_named(&row).into_owned()),
                        source_index: action.source_index,
                        action: "DELETE",
                    });
                }
            }
        }
        if let Some(routed) = routed {
            routed.finish();
        }
        Ok(affected)
    }

    fn update(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
        actions: &[RowAction],
        updates: Vec<Vec<PlannedUpdate>>,
        memory: &mut WorkMemory,
        outputs: &mut Vec<OutputRow>,
    ) -> SqlResult<usize> {
        let mut affected = 0usize;
        let targets = self.targets;
        let deletes_updated = self
            .clauses()
            .any(|clause| !clause.only_deletes() && clause.delete_condition.is_some());
        let routed = open_route(
            writer,
            tables,
            self.table,
            targets,
            TriggerEvent::Update,
            self.updated_columns,
        )?;
        let mut moved: Vec<MovedRow> = Vec::new();
        let moves = !deletes_updated
            && targets
                .members
                .as_ref()
                .is_some_and(Members::are_partitions);
        for (part, rows) in targets.parts.iter().zip(updates) {
            if rows.is_empty() && targets.members.is_some() {
                continue;
            }
            let columns: Vec<usize> = self
                .updated_columns
                .iter()
                .map(|&column| part.column(column))
                .collect();
            let stored = store_updates_resolving(
                writer,
                tables,
                &part.table,
                &part.rows,
                &columns,
                rows,
                memory,
                crate::ast::ConflictResolution::Abort,
                if moves { Some(&mut moved) } else { None },
            )?;
            affected += stored.changes.len();
            let removed = self.note_updated(&*writer, part, actions, stored, outputs)?;
            if !removed.is_empty() {
                delete_planned(writer, tables, &part.table, removed)?;
            }
        }
        if let Some(members) = &targets.members {
            crate::partition_dml::store_moved_rows(
                writer,
                tables,
                members,
                &self.merge.target,
                moved,
            )?;
        }
        if let Some(routed) = routed {
            routed.finish();
        }
        Ok(affected)
    }

    /// Checks the rows an update stored and shows them to `RETURNING`; answers with those its
    /// `DELETE WHERE` removes.
    fn note_updated(
        &self,
        writer: &dyn KeyValueRead,
        part: &TargetPart,
        actions: &[RowAction],
        stored: StoredUpdates,
        outputs: &mut Vec<OutputRow>,
    ) -> SqlResult<Vec<PlannedDelete>> {
        let image = BeforeStatement::of(writer);
        let reader = image.reader(self.rows_read);
        let policy_correlation = self.security.correlation(reader);
        let policies = PolicyRows {
            scope: self.target_scope,
            correlation: policy_correlation.as_ref(),
            policies: self.security.policies(),
            table: &self.table.name,
        };
        for (_, _, new_row) in &stored.changes {
            policies.check_updated(&part.as_named(new_row))?;
        }
        let correlation = correlation_of(self.subqueries, reader);
        let joined = Joined {
            scope: self.scope,
            target_width: self.table.columns.len(),
            correlation: correlation.as_ref(),
        };
        let mut removed = Vec::new();
        for (((_, new_key, new_row), old_row), action_index) in stored
            .changes
            .into_iter()
            .zip(stored.old_rows)
            .zip(stored.sources)
        {
            let Some(action) = action_index.and_then(|index| actions.get(index)) else {
                continue;
            };
            let removes = match &action.clause(self.merge).delete_condition {
                Some(condition) => {
                    let source_row = action
                        .source_index
                        .and_then(|index| self.source_rows.get(index));
                    let row = joined.row(
                        &part.as_named(&new_row),
                        source_row.map_or(&[][..], Vec::as_slice),
                    );
                    joined.holds(Some(condition), &row, "DELETE WHERE")?
                }
                None => false,
            };
            if self.merge.output.is_some() {
                outputs.push(OutputRow {
                    order: action.output_order(false),
                    inserted: (!removes).then(|| part.as_named(&new_row).into_owned()),
                    deleted: Some(part.as_named(&old_row).into_owned()),
                    source_index: action.source_index,
                    action: if removes { "DELETE" } else { "UPDATE" },
                });
            }
            if removes {
                removed.push(PlannedDelete {
                    key: new_key,
                    row: new_row,
                    action: 0,
                });
            }
        }
        Ok(removed)
    }

    /// Fires the `INSTEAD OF` triggers of `view` for each planned action. A row a trigger
    /// answers `NULL` for is neither counted nor returned.
    fn fire_instead_of(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
        view: &ViewDefinition,
        planned: PlannedWrites,
        outputs: &mut Vec<OutputRow>,
    ) -> SqlResult<usize> {
        let shown = outputs.len();
        if let Some(mut firing) =
            Firing::for_view(&mut *writer, tables, view, TriggerEvent::Delete, &[])?
        {
            for PlannedDelete { row, action, .. } in planned.deletes.into_iter().flatten() {
                let action = &planned.actions[action];
                if firing.instead_row(writer, tables, Some(row.as_slice()), None)?
                    == RowOutcome::Skip
                {
                    continue;
                }
                outputs.push(OutputRow {
                    order: action.output_order(true),
                    inserted: None,
                    deleted: Some(row),
                    source_index: action.source_index,
                    action: "DELETE",
                });
            }
            firing.finish();
        }
        let updated: Vec<&str> = self
            .updated_columns
            .iter()
            .filter_map(|&index| {
                self.table
                    .columns
                    .get(index)
                    .map(|column| column.name.as_str())
            })
            .collect();
        if !updated.is_empty()
            && let Some(mut firing) =
                Firing::for_view(&mut *writer, tables, view, TriggerEvent::Update, &updated)?
        {
            for (part, rows) in self.targets.parts.iter().zip(planned.updates) {
                for PlannedUpdate {
                    target_index,
                    mut new_row,
                    source_index,
                } in rows
                {
                    let (_, old_row) = &part.rows[target_index];
                    let outcome = firing.instead_row(
                        writer,
                        tables,
                        Some(old_row.as_slice()),
                        Some(&mut new_row),
                    )?;
                    let action = source_index.and_then(|index| planned.actions.get(index));
                    let (RowOutcome::Write, Some(action)) = (outcome, action) else {
                        continue;
                    };
                    outputs.push(OutputRow {
                        order: action.output_order(false),
                        inserted: Some(new_row),
                        deleted: Some(old_row.clone()),
                        source_index: action.source_index,
                        action: "UPDATE",
                    });
                }
            }
            firing.finish();
        }
        let inserted: Vec<PlannedInsert> = planned
            .inserts
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .collect();
        if self.merge.inserts_rows()
            && let Some(mut firing) =
                Firing::for_view(&mut *writer, tables, view, TriggerEvent::Insert, &[])?
        {
            for PlannedInsert {
                source_index,
                values,
            } in inserted
            {
                let mut new_row = self.view_row(values)?;
                if firing.instead_row(writer, tables, None, Some(&mut new_row))? == RowOutcome::Skip
                {
                    continue;
                }
                outputs.push(OutputRow {
                    order: (3, 0),
                    inserted: Some(new_row),
                    deleted: None,
                    source_index: Some(source_index),
                    action: "INSERT",
                });
            }
            firing.finish();
        }
        Ok(outputs.len() - shown)
    }

    fn view_row(&self, values: Vec<(usize, InsertValue)>) -> SqlResult<Vec<Value>> {
        let rule = execute::assignment_rule(crate::constraints::current_dialect());
        let mut row = vec![Value::Null; self.table.columns.len()];
        for (index, value) in values {
            if let InsertValue::Expr(Expr {
                kind: ExprKind::Constant { value, .. },
                ..
            }) = value
                && let Some(column) = self.table.columns.get(index)
            {
                row[index] = rule(value, column)?;
            }
        }
        Ok(row)
    }
}

fn open_route(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &TableDefinition,
    targets: &Targets,
    event: TriggerEvent,
    updated: &[usize],
) -> SqlResult<Option<RoutedStatement>> {
    match &targets.members {
        Some(members) => {
            RoutedStatement::open(writer, tables, table, event, updated, members.every_name())
                .map(Some)
        }
        None => Ok(None),
    }
}

struct PolicyRows<'a> {
    scope: Scope<'a>,
    correlation: Option<&'a Correlation<'a>>,
    policies: Option<&'a RowSecurityConditions>,
    table: &'a str,
}

impl PolicyRows<'_> {
    fn meets(&self, condition: Option<&Expr>, row: &[Value]) -> SqlResult<bool> {
        let Some(condition) = condition else {
            return Ok(true);
        };
        let evaluator = Evaluator {
            scope: self.scope,
            row,
            correlation: self.correlation,
        };
        Ok(evaluator.boolean(condition, "POLICY")? == Some(true))
    }

    fn keep_visible(&self, targets: &mut Targets) -> SqlResult<()> {
        let Some(visible) = self.policies.and_then(|policies| policies.visible.as_ref()) else {
            return Ok(());
        };
        for part in &mut targets.parts {
            let mut kept = Vec::with_capacity(part.rows.len());
            for (key, row) in std::mem::take(&mut part.rows) {
                if self.meets(Some(visible), &part.as_named(&row))? {
                    kept.push((key, row));
                }
            }
            part.rows = kept;
        }
        Ok(())
    }

    fn check_target(&self, deletes: bool, row: &[Value]) -> SqlResult<()> {
        let condition = self.policies.and_then(|policies| {
            if deletes {
                policies.deletable.as_ref()
            } else {
                policies.updatable.as_ref()
            }
        });
        if self.meets(condition, row)? {
            Ok(())
        } else {
            Err(crate::row_security::target_row_violation(self.table))
        }
    }

    fn check_updated(&self, row: &[Value]) -> SqlResult<()> {
        if !self.meets(
            self.policies.and_then(|policies| policies.updated.as_ref()),
            row,
        )? {
            return Err(crate::row_security::new_row_violation(self.table));
        }
        match self
            .policies
            .and_then(|policies| policies.checked_by_view.as_ref())
        {
            Some((view, condition)) if !self.meets(Some(condition), row)? => {
                Err(crate::updatable_views::check_option_violation(view))
            }
            _ => Ok(()),
        }
    }
}

/// Refuses `rows`, the rows of `table` as an `UPDATE` left them, unless each meets what the
/// role's policies ask of a new row.
pub(crate) fn check_updated_rows<'r>(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    secured: &TargetRowSecurity,
    table: &TableDefinition,
    label: &str,
    rows: impl Iterator<Item = &'r [Value]>,
) -> SqlResult<()> {
    let scope = Scope::One(Source {
        table,
        label,
        offset: 0,
    });
    let security = Security::prepare(reader, tables, Some(&secured.conditions), scope)?;
    let correlation = security.correlation(reader);
    let policies = PolicyRows {
        scope,
        correlation: correlation.as_ref(),
        policies: security.policies(),
        table: &secured.table,
    };
    for row in rows {
        policies.check_updated(row)?;
    }
    Ok(())
}

fn plan_actions(
    merge: &MergeStatement,
    joined: &Joined<'_>,
    table: &TableDefinition,
    source_columns: &[OutputColumn],
    source_rows: &[Vec<Value>],
    targets: &Targets,
    memory: &mut WorkMemory,
) -> SqlResult<PlannedActions> {
    let source_types: Vec<Option<SqlType>> = source_columns
        .iter()
        .map(|column| column.sql_type)
        .collect();
    let equalities = equality_columns(&merge.on, joined.scope, table, &source_types);
    let candidates = SourceIndex::build(&equalities, source_rows, memory)?;
    let every_source: Vec<usize> = (0..source_rows.len()).collect();
    let absent_source = vec![Value::Null; source_columns.len()];
    let mut matched_sources = vec![false; source_rows.len()];
    let mut matched = Vec::new();
    let mut by_source = Vec::new();
    for place in targets.places() {
        crate::cancel::check()?;
        let (part, (_, stored_row)) = targets.row(place);
        let target_row = part.as_named(stored_row);
        let sources = match &candidates {
            Some(index) => index.candidates(&equalities, &target_row),
            None => &every_source,
        };
        let mut is_matched = false;
        let mut chosen = None;
        for &source_index in sources {
            let row = joined.row(&target_row, &source_rows[source_index]);
            if !joined.holds(Some(&merge.on), &row, "ON")? {
                continue;
            }
            matched_sources[source_index] = true;
            is_matched = true;
            let Some(clause_index) = first_holding(joined, &merge.matched, &row, "WHERE")? else {
                continue;
            };
            if merge.matched[clause_index].does_nothing() {
                continue;
            }
            if chosen.is_some() {
                return Err(unstable_rows());
            }
            chosen = Some(RowAction {
                side: ClauseSide::Matched,
                clause_index,
                place,
                source_index: Some(source_index),
            });
        }
        if let Some(action) = chosen {
            memory.charge(std::mem::size_of::<RowAction>())?;
            matched.push(action);
        }
        if is_matched || merge.by_source.is_empty() {
            continue;
        }
        let row = joined.row(&target_row, &absent_source);
        if let Some(clause_index) = first_holding(joined, &merge.by_source, &row, "AND")?
            && !merge.by_source[clause_index].does_nothing()
        {
            memory.charge(std::mem::size_of::<RowAction>())?;
            by_source.push(RowAction {
                side: ClauseSide::BySource,
                clause_index,
                place,
                source_index: None,
            });
        }
    }
    matched.append(&mut by_source);
    let mut inserted = Vec::new();
    if merge.inserts_rows() {
        for (source_index, source_row) in source_rows.iter().enumerate() {
            if matched_sources[source_index] {
                continue;
            }
            let row = joined.row(&[], source_row);
            for (clause_index, insert) in merge.inserts.iter().enumerate() {
                if !joined.holds(insert.condition.as_ref(), &row, "WHERE")? {
                    continue;
                }
                if insert.action != MergeInsertAction::Nothing {
                    memory.charge(std::mem::size_of::<InsertedSource>())?;
                    inserted.push(InsertedSource {
                        source_index,
                        clause_index,
                    });
                }
                break;
            }
        }
    }
    Ok(PlannedActions {
        rows: matched,
        inserted,
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_writes(
    merge: &MergeStatement,
    joined: &Joined<'_>,
    policies: &PolicyRows<'_>,
    targets: &Targets,
    source_rows: &[Vec<Value>],
    assigned: [&[Vec<usize>]; 2],
    insert_columns: &[Vec<usize>],
    planned: PlannedActions,
    memory: &mut WorkMemory,
) -> SqlResult<PlannedWrites> {
    let mut deletes: Vec<Vec<PlannedDelete>> = targets.parts.iter().map(|_| Vec::new()).collect();
    let mut updates: Vec<Vec<PlannedUpdate>> = targets.parts.iter().map(|_| Vec::new()).collect();
    let absent_source = vec![Value::Null; joined.source_width()];
    for (index, action) in planned.rows.iter().enumerate() {
        let (part, (key, stored_row)) = targets.row(action.place);
        let target_row = part.as_named(stored_row);
        let clause = action.clause(merge);
        policies.check_target(clause.only_deletes(), &target_row)?;
        if clause.only_deletes() {
            memory.charge(WorkMemory::row_bytes(stored_row) + key.len())?;
            deletes[action.place.part].push(PlannedDelete {
                key: key.clone(),
                row: stored_row.clone(),
                action: index,
            });
            continue;
        }
        let source_row = action
            .source_index
            .map_or(absent_source.as_slice(), |source| {
                source_rows[source].as_slice()
            });
        let row = joined.row(&target_row, source_row);
        let columns = match action.side {
            ClauseSide::Matched => &assigned[0][action.clause_index],
            ClauseSide::BySource => &assigned[1][action.clause_index],
        };
        let new_row = assigned_row(joined, part, clause, columns, stored_row, &row)?;
        memory.charge_row(&new_row)?;
        updates[action.place.part].push(PlannedUpdate {
            target_index: action.place.row,
            new_row,
            source_index: Some(index),
        });
    }
    let mut inserts: Vec<(Option<Overriding>, Vec<PlannedInsert>)> = Vec::new();
    for InsertedSource {
        source_index,
        clause_index,
    } in planned.inserted
    {
        let row = joined.row(&[], &source_rows[source_index]);
        let (values, overriding) = match &merge.inserts[clause_index].action {
            MergeInsertAction::Values {
                values, overriding, ..
            } => (values.as_slice(), *overriding),
            MergeInsertAction::DefaultValues | MergeInsertAction::Nothing => (&[][..], None),
        };
        let mut written = Vec::with_capacity(values.len());
        for (value, &column) in values.iter().zip(&insert_columns[clause_index]) {
            let value = match value {
                InsertValue::Default => InsertValue::Default,
                InsertValue::Expr(expr) => {
                    let sql_type = joined.target_type(column);
                    let value = joined.value(expr, &row, sql_type)?;
                    memory.charge(WorkMemory::row_bytes(std::slice::from_ref(&value)))?;
                    InsertValue::Expr(Expr {
                        kind: ExprKind::Constant {
                            sql_type: value.sql_type(),
                            value,
                        },
                        position: expr.position,
                    })
                }
            };
            written.push((column, value));
        }
        let planned = PlannedInsert {
            source_index,
            values: written,
        };
        match inserts.iter_mut().find(|(kind, _)| *kind == overriding) {
            Some((_, rows)) => rows.push(planned),
            None => inserts.push((overriding, vec![planned])),
        }
    }
    Ok(PlannedWrites {
        actions: planned.rows,
        deletes,
        updates,
        inserts,
    })
}

fn delete_planned(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    rows: Vec<PlannedDelete>,
) -> SqlResult<Vec<PlannedDelete>> {
    let mut firing = Firing::for_table(&mut *writer, tables, table, TriggerEvent::Delete, &[])?;
    let mut kept = rows;
    if let Some(firing) = firing.as_mut()
        && firing.has_before()
    {
        let mut passed = Vec::with_capacity(kept.len());
        for planned in kept {
            if firing.before_row(writer, tables, Some(planned.row.as_slice()), None)?
                != RowOutcome::Skip
            {
                passed.push(planned);
            }
        }
        kept = passed;
    }
    let erased = kept
        .iter()
        .map(|planned| (planned.key.clone(), planned.row.clone()))
        .collect();
    execute::delete_rows(writer, tables, table, erased, &mut |_| Ok(()))?;
    if let Some(mut firing) = firing {
        for planned in &kept {
            firing.after_row(writer, tables, Some(planned.row.as_slice()), None)?;
        }
        firing.finish();
    }
    Ok(kept)
}

fn inserted_columns(
    table: &TableDefinition,
    action: &MergeInsertAction,
    position: usize,
) -> SqlResult<Vec<usize>> {
    let MergeInsertAction::Values {
        columns, values, ..
    } = action
    else {
        return Ok(Vec::new());
    };
    let postgresql = crate::constraints::current_dialect() == Dialect::PostgreSql;
    let targets: Vec<usize> = match columns {
        Some(names) => names
            .iter()
            .map(|name| target_index(table, name))
            .collect::<SqlResult<_>>()?,
        None if postgresql => (0..table.columns.len().min(values.len())).collect(),
        None => (0..table.columns.len()).collect(),
    };
    for (at, column) in targets.iter().enumerate() {
        if targets[..at].contains(column) {
            return Err(SqlError::new(
                SqlState::DUPLICATE_COLUMN,
                format!(
                    "column \"{}\" specified more than once",
                    table.columns[*column].name
                ),
            )
            .at(position));
        }
    }
    if targets.len() == values.len() {
        return Ok(targets);
    }
    let too_few = targets.len() > values.len();
    let message = match (postgresql, too_few) {
        (true, true) => "INSERT has more target columns than expressions",
        (true, false) => "INSERT has more expressions than target columns",
        (false, true) => "not enough values",
        (false, false) => "too many values",
    };
    Err(SqlError::new(SqlState::SYNTAX_ERROR, message)
        .with_oracle_code(if too_few { 947 } else { 913 })
        .at(position))
}

fn insert_planned(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    merge: &MergeStatement,
    table: &TableDefinition,
    overriding: Option<Overriding>,
    planned: Vec<PlannedInsert>,
    outputs: &mut Vec<OutputRow>,
) -> SqlResult<usize> {
    let position = merge.target.name.position;
    let mut columns: Vec<usize> = planned
        .iter()
        .flat_map(|insert| insert.values.iter().map(|(column, _)| *column))
        .collect();
    columns.sort_unstable();
    columns.dedup();
    if columns.is_empty() && !table.columns.is_empty() {
        columns.push(0);
    }
    let mut inserted_sources = Vec::with_capacity(planned.len());
    let mut rows = Vec::with_capacity(planned.len());
    for PlannedInsert {
        source_index,
        values,
    } in planned
    {
        let mut row = vec![InsertValue::Default; columns.len()];
        for (column, value) in values {
            if let Ok(slot) = columns.binary_search(&column) {
                row[slot] = value;
            }
        }
        rows.push(row);
        inserted_sources.push(source_index);
    }
    let mut returning = merge.output.as_ref().map(|_| {
        vec![SelectItem::Wildcard {
            qualifier: None,
            position,
        }]
    });
    let checked_by_view = merge
        .row_security
        .as_ref()
        .and_then(|policies| policies.checked_by_view.as_ref());
    if let Some((_, condition)) = checked_by_view {
        returning
            .get_or_insert_with(Vec::new)
            .push(SelectItem::Expr {
                expr: condition.clone(),
                alias: Some(VIEW_CHECK.to_owned()),
            });
    }
    if let Some(check) = merge
        .row_security
        .as_ref()
        .and_then(|policies| policies.inserted.clone())
    {
        crate::row_security::append_new_row_check(&mut returning, check);
    }
    let stored = execute::insert(
        writer,
        tables,
        &Insert {
            row_security: None,
            table: merge.target.clone(),
            columns: Some(
                columns
                    .iter()
                    .map(|&column| Name {
                        text: table.columns[column].name.clone(),
                        position,
                    })
                    .collect(),
            ),
            source: InsertSource::Values(rows),
            returning,
            on_duplicate: OnDuplicate::Fail,
            conflict_target: None,
            rollback_on_conflict: false,
            keeps_changes_on_conflict: false,
            overriding,
        },
    )?;
    let count = usize::try_from(crate::partition_dml::affected(&stored.tag)).unwrap_or(usize::MAX);
    for (mut inserted, source_index) in stored.rows.into_iter().zip(inserted_sources) {
        if let Some((view, _)) = checked_by_view
            && inserted.pop() != Some(Value::Boolean(true))
        {
            return Err(crate::updatable_views::check_option_violation(view));
        }
        outputs.push(OutputRow {
            order: (3, 0),
            inserted: Some(inserted),
            deleted: None,
            source_index: Some(source_index),
            action: "INSERT",
        });
    }
    Ok(count)
}

struct OutputRow {
    order: (u8, usize),
    inserted: Option<Vec<Value>>,
    deleted: Option<Vec<Value>>,
    source_index: Option<usize>,
    action: &'static str,
}

pub(crate) struct PlannedUpdate {
    pub(crate) target_index: usize,
    pub(crate) new_row: Vec<Value>,
    pub(crate) source_index: Option<usize>,
}

#[derive(Default)]
pub(crate) struct StoredUpdates {
    pub(crate) changes: Vec<execute::RowUpdate>,
    pub(crate) old_rows: Vec<Vec<Value>>,
    pub(crate) sources: Vec<Option<usize>>,
}

fn assigned_row(
    joined: &Joined<'_>,
    part: &TargetPart,
    update: &MergeUpdate,
    columns: &[usize],
    stored_row: &[Value],
    row: &[Value],
) -> SqlResult<Vec<Value>> {
    let rule = execute::assignment_rule(crate::constraints::current_dialect());
    let mut new_row = stored_row.to_vec();
    let mut shared_row = AssignedRow::default();
    for ((_, value), &named) in update.assignments.iter().zip(columns) {
        let index = part.column(named);
        let column = &part.table.columns[index];
        new_row[index] = match (assigned_field(value), value) {
            (Some(field), _) => rule(
                shared_row.value(&field, |subquery| joined.value(subquery, row, None))?,
                column,
            )?,
            (None, InsertValue::Default) => execute::default_value(&part.table, index)?,
            (None, InsertValue::Expr(expr)) => {
                let value = joined.value(expr, row, Some(column.sql_type))?;
                rule(value, column).map_err(|error| error.at_if_unplaced(expr.position))?
            }
        };
    }
    Ok(new_row)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn store_updates_resolving(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    target_rows: &[(Vec<u8>, Vec<Value>)],
    updated_columns: &[usize],
    planned: Vec<PlannedUpdate>,
    memory: &mut WorkMemory,
    resolution: crate::ast::ConflictResolution,
    moved: Option<&mut Vec<MovedRow>>,
) -> SqlResult<StoredUpdates> {
    let row_by_row = resolution.resolves_row_by_row();
    let mut stopped: Option<SqlError> = None;
    let checks = PreparedChecks::of(table)?.with_partitions(writer, tables, table)?;
    let mut stored = StoredUpdates {
        changes: Vec::with_capacity(planned.len()),
        old_rows: Vec::with_capacity(planned.len()),
        sources: Vec::with_capacity(planned.len()),
    };
    let mut firing = Firing::for_table(
        &mut *writer,
        tables,
        table,
        TriggerEvent::Update,
        updated_columns,
    )?;
    for PlannedUpdate {
        target_index,
        mut new_row,
        source_index,
    } in planned
    {
        let (old_key, old_row) = &target_rows[target_index];
        crate::on_update_timestamps::stamp(table, old_row, &mut new_row, updated_columns)?;
        if let Some(firing) = firing.as_mut()
            && firing.has_before()
            && firing.before_row(writer, tables, Some(old_row.as_slice()), Some(&mut new_row))?
                == RowOutcome::Skip
        {
            continue;
        }
        checks.generate(&*writer, table, &mut new_row)?;
        let fits = execute::check_not_null_of(table, &new_row).and_then(|()| {
            if checks.is_empty() || (moved.is_some() && !checks.fits_partition(&new_row)) {
                Ok(())
            } else {
                checks.check(&*writer, table, &new_row)
            }
        });
        match fits {
            Ok(()) => {}
            Err(_) if row_by_row && resolution == crate::ast::ConflictResolution::Ignore => {
                continue;
            }
            Err(error) if row_by_row && resolution == crate::ast::ConflictResolution::Fail => {
                stopped = Some(error);
                break;
            }
            Err(error) => return Err(error),
        }
        let new_key = if table.primary_key.is_empty() {
            old_key.clone()
        } else {
            execute::row_key(table, &new_row)
        };
        memory.charge_row(&new_row)?;
        memory.charge_row(old_row)?;
        stored.old_rows.push(old_row.clone());
        stored.changes.push((old_key.clone(), new_key, new_row));
        stored.sources.push(source_index);
    }
    let left = match moved {
        Some(moved) => move_leaving_rows(writer, tables, table, &checks, &mut stored, moved)?,
        None => None,
    };
    if row_by_row {
        let resolved = crate::conflict_resolution::write_updated_rows_resolving_conflicts(
            writer,
            tables,
            table,
            &stored.changes,
            &stored.old_rows,
            resolution,
        )?;
        if stopped.is_none() {
            stopped = resolved.stopped;
        }
        let mut written = resolved.written.into_iter();
        let mut kept = StoredUpdates {
            changes: Vec::with_capacity(stored.changes.len()),
            old_rows: Vec::with_capacity(stored.changes.len()),
            sources: Vec::with_capacity(stored.changes.len()),
        };
        for ((change, old_row), source) in stored
            .changes
            .into_iter()
            .zip(stored.old_rows)
            .zip(stored.sources)
        {
            if written.next() == Some(true) {
                kept.changes.push(change);
                kept.old_rows.push(old_row);
                kept.sources.push(source);
            }
        }
        stored = kept;
    } else {
        execute::write_updated_rows(
            writer,
            tables,
            table,
            &stored.changes,
            &stored.old_rows,
            &mut |_| Ok(()),
        )?;
    }
    if let Some(mut firing) = firing {
        for ((_, _, new_row), old_row) in stored.changes.iter().zip(&stored.old_rows) {
            firing.after_row(
                writer,
                tables,
                Some(old_row.as_slice()),
                Some(new_row.as_slice()),
            )?;
        }
        firing.finish();
    }
    if let Some(error) = stopped {
        return Err(error);
    }
    if let Some(left) = left {
        stored.changes.extend(left.changes);
        stored.old_rows.extend(left.old_rows);
        stored.sources.extend(left.sources);
    }
    Ok(stored)
}

fn move_leaving_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    checks: &PreparedChecks,
    stored: &mut StoredUpdates,
    moved: &mut Vec<MovedRow>,
) -> SqlResult<Option<StoredUpdates>> {
    if stored
        .changes
        .iter()
        .all(|(_, _, new_row)| checks.fits_partition(new_row))
    {
        return Ok(None);
    }
    let mut staying = StoredUpdates::default();
    let mut left = StoredUpdates::default();
    let StoredUpdates {
        changes,
        old_rows,
        sources,
    } = std::mem::take(stored);
    for ((change, old_row), source) in changes.into_iter().zip(old_rows).zip(sources) {
        let part = if checks.fits_partition(&change.2) {
            &mut staying
        } else {
            let gone = crate::partition_dml::move_out(
                writer,
                tables,
                table,
                checks,
                &mut vec![change.clone()],
                &mut vec![old_row.clone()],
                moved,
            )?;
            if gone == 0 {
                continue;
            }
            &mut left
        };
        part.changes.push(change);
        part.old_rows.push(old_row);
        part.sources.push(source);
    }
    *stored = staying;
    Ok(Some(left))
}

fn action_definition() -> TableDefinition {
    TableDefinition {
        name: ACTION_SOURCE.to_owned(),
        columns: vec![Column {
            name: ACTION_COLUMN.to_owned(),
            sql_type: SqlType::Varchar(Some(10)),
            not_null: false,
            default: None,
            auto_increment: false,
        }],
        primary_key: Vec::new(),
        ..TableDefinition::default()
    }
}

fn returning_sources<'a>(
    table: &'a TableDefinition,
    source_table: &'a TableDefinition,
    action_table: &'a TableDefinition,
    labels: &'a Labels,
    shows_versions: bool,
) -> Sources<'a> {
    let source_width = source_table.columns.len();
    let width = source_width + table.columns.len();
    let mut list = vec![
        Source {
            table: source_table,
            label: &labels.source,
            offset: 0,
        },
        Source {
            table,
            label: &labels.target,
            offset: source_width,
        },
        Source {
            table: action_table,
            label: ACTION_SOURCE,
            offset: width,
        },
    ];
    if shows_versions {
        list.extend(crate::row_versions::version_sources(table, width + 1));
    }
    Sources {
        list,
        merged: vec![width],
        out_of_reach: Vec::new(),
        star: (0..width).collect(),
        merged_names: Vec::new(),
        full_merged: Vec::new(),
    }
}

/// `merge` as `EXPLAIN` shows it: the statement on the table it changes, and whether its target
/// is a view whose `INSTEAD OF` triggers do the work.
pub(crate) fn statement_on_target(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    merge: &MergeStatement,
) -> SqlResult<(MergeStatement, bool)> {
    check_clauses(merge)?;
    let source_columns = execute::select(reader, tables, &merge.source, true)?
        .columns
        .unwrap_or_default();
    let target = MergeTarget::of(reader, tables, merge, &source_columns)?;
    let on_view = matches!(target, MergeTarget::View(_));
    Ok((target.statement(merge).clone(), on_view))
}

/// The columns a `MERGE ... RETURNING` answers with, without running it.
pub(crate) fn returned_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    merge: &MergeStatement,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    if merge.output.is_none() {
        return Ok(None);
    }
    let source_columns = execute::select(reader, tables, &merge.source, true)?
        .columns
        .unwrap_or_default();
    let target = MergeTarget::of(reader, tables, merge, &source_columns)?;
    let merge = target.statement(merge);
    let table = target.definition(reader, tables, merge)?;
    let labels = Labels::of(merge, &table.name)?;
    let source_table = source_definition(&source_columns, &labels.source);
    let action_table = action_definition();
    let shows_versions = crate::row_versions::mentions_versions(merge.output.as_deref());
    let sources = returning_sources(
        &table,
        &source_table,
        &action_table,
        &labels,
        shows_versions,
    );
    execute::returned_columns(&merge.output, Scope::Many(&sources))
}

/// The rows `RETURNING` reads, laid out as [`returning_sources`] tells.
fn returning_input(
    source_width: usize,
    width: usize,
    source_rows: &[Vec<Value>],
    outputs: Vec<OutputRow>,
    shows_versions: bool,
) -> Vec<Vec<Value>> {
    outputs
        .into_iter()
        .map(|output| {
            let mut row = match output.source_index.and_then(|index| source_rows.get(index)) {
                Some(source_row) => source_row.clone(),
                None => vec![Value::Null; source_width],
            };
            let current = output.inserted.as_ref().or(output.deleted.as_ref());
            row.extend(current.into_iter().flatten().cloned());
            row.resize(source_width + width, Value::Null);
            row.push(Value::Text(output.action.to_owned()));
            if shows_versions {
                let (old, new) = (output.deleted.as_deref(), output.inserted.as_deref());
                crate::row_versions::append_versions(&mut row, width, old, new);
            }
            row
        })
        .collect()
}

fn output_rows(
    items: &[SelectItem],
    table: &TableDefinition,
    source_table: &TableDefinition,
    source_label: &str,
    source_rows: &[Vec<Value>],
    outputs: Vec<OutputRow>,
) -> SqlResult<(Vec<OutputColumn>, Vec<Vec<Value>>)> {
    let width = table.columns.len();
    let action_table = action_definition();
    let sources = Sources {
        list: vec![
            Source {
                table,
                label: "inserted",
                offset: 0,
            },
            Source {
                table,
                label: "deleted",
                offset: width,
            },
            Source {
                table: source_table,
                label: source_label,
                offset: width * 2,
            },
            Source {
                table: &action_table,
                label: ACTION_SOURCE,
                offset: width * 2 + source_table.columns.len(),
            },
        ],
        merged: Vec::new(),
        out_of_reach: Vec::new(),
        star: (0..width * 2 + source_table.columns.len()).collect(),
        merged_names: Vec::new(),
        full_merged: Vec::new(),
    };
    let mut rows = Vec::with_capacity(outputs.len());
    for output in outputs {
        let mut row = Vec::with_capacity(width * 2 + source_table.columns.len() + 1);
        for side in [output.inserted, output.deleted] {
            match side {
                Some(values) => row.extend(values),
                None => row.resize(row.len() + width, Value::Null),
            }
        }
        match output.source_index.and_then(|index| source_rows.get(index)) {
            Some(source_row) => row.extend_from_slice(source_row),
            None => row.resize(row.len() + source_table.columns.len(), Value::Null),
        }
        row.push(Value::Text(output.action.to_owned()));
        rows.push(row);
    }
    execute::project_rows(items, Scope::Many(&sources), &rows)
}
