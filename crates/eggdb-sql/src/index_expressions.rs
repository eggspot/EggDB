//! What an index keeps besides plain columns: expressions, the predicate of a partial index, the
//! columns `INCLUDE` names and the operators of an exclusion constraint.

use crate::ast::{Expr, ExprKind, IndexSpec, Name};
use crate::dialect::Dialect;
use crate::encoding::{Column, IndexDefinition, TableDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::tokenize_in;
use crate::parser::Parser;
use crate::partitions::table_scope;
use crate::store::KeyValueRead;
use crate::stored_expressions::{KeptBy, settled};
use crate::types::{SqlType, Value};
use std::sync::OnceLock;

/// An expression a statement writes in an index definition, with its text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExpressionSpec {
    pub(crate) text: String,
    pub(crate) expr: Expr,
    pub(crate) position: usize,
}

/// What a statement says about an index besides its plain columns. An expression's place in the
/// list of columns holds the name PostgreSQL gives it.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ComputedSpec {
    pub(crate) deferral: Deferral,
    pub(crate) primary: bool,
    pub(crate) expressions: Vec<Option<ExpressionSpec>>,
    pub(crate) predicate: Option<ExpressionSpec>,
    pub(crate) included: Vec<Name>,
    pub(crate) operators: Vec<String>,
    pub(crate) without_overlaps: bool,
}

/// The operators of a key whose last column, a range, is `WITHOUT OVERLAPS`.
pub(crate) fn operators_without_overlaps(columns: usize) -> Vec<String> {
    let mut operators = vec!["=".to_owned(); columns.saturating_sub(1)];
    operators.push("&&".to_owned());
    operators
}

pub(crate) fn keeps_periods_apart(operators: &[String]) -> bool {
    operators.len() > 1 && *operators == operators_without_overlaps(operators.len())
}

impl ComputedSpec {
    pub(crate) fn expression_at(&self, position: usize) -> Option<&ExpressionSpec> {
        self.expressions.get(position).and_then(Option::as_ref)
    }
}

/// When a unique or exclusion constraint looks at the rows a statement wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Deferral {
    /// As each row is written.
    #[default]
    NotDeferrable,
    /// `DEFERRABLE`: when the statement ends, unless `SET CONSTRAINTS` puts it off.
    InitiallyImmediate,
    /// `DEFERRABLE INITIALLY DEFERRED`: when the transaction commits.
    InitiallyDeferred,
}

impl Deferral {
    pub(crate) fn is_deferrable(self) -> bool {
        self != Self::NotDeferrable
    }

    /// The words of a constraint's definition, after a space.
    pub(crate) fn words(self) -> &'static str {
        match self {
            Self::NotDeferrable => "",
            Self::InitiallyImmediate => " DEFERRABLE",
            Self::InitiallyDeferred => " DEFERRABLE INITIALLY DEFERRED",
        }
    }
}

/// An expression stored in an index: its text, and the name and type of its value.
#[derive(Debug, Clone)]
pub(crate) struct IndexExpression {
    pub(crate) dialect: Dialect,
    pub(crate) text: String,
    pub(crate) column: Column,
    parsed: OnceLock<Expr>,
}

impl PartialEq for IndexExpression {
    fn eq(&self, other: &Self) -> bool {
        self.dialect == other.dialect && self.text == other.text && self.column == other.column
    }
}

/// What an index keeps besides plain columns.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Computed {
    /// The expression of each part, `None` for a plain column; empty when every part is one.
    pub(crate) expressions: Vec<Option<IndexExpression>>,
    /// The condition a row must meet to be in the index.
    pub(crate) predicate: Option<IndexExpression>,
    /// The columns `INCLUDE` names.
    pub(crate) included: Vec<usize>,
    /// The operator of each part of an exclusion constraint; empty for any other index.
    pub(crate) operators: Vec<String>,
    /// When the constraint the index backs is checked.
    pub(crate) deferral: Deferral,
    /// Whether the index backs the table's primary key. The rows then keep a hidden key of their
    /// own: the primary key is deferrable, or has included columns.
    pub(crate) primary: bool,
    /// Whether the index backs a primary key or unique constraint whose last column is
    /// `WITHOUT OVERLAPS`.
    pub(crate) without_overlaps: bool,
}

/// `expr` with no positions and no table names, so two spellings of one expression are equal.
pub(crate) fn without_places(mut expr: Expr) -> Expr {
    fn clear(expr: &mut Expr) {
        expr.position = 0;
        if let ExprKind::Column { qualifier, .. } = &mut expr.kind {
            *qualifier = None;
        }
        for child in crate::eval::children_mut(expr) {
            clear(child);
        }
    }
    clear(&mut expr);
    expr
}

/// The name of an index's part that is the expression `expr`, as PostgreSQL names it.
pub(crate) fn part_name(expr: &Expr) -> String {
    let name = crate::eval::output_name(expr);
    if name == "?column?" || name.starts_with('*') { "expr".to_owned() } else { name }
}

fn columns_read(expr: &Expr, table: &TableDefinition, found: &mut Vec<usize>) {
    if let ExprKind::Column { name, .. } = &expr.kind
        && let Some(position) = table.column_index(name)
        && !found.contains(&position)
    {
        found.push(position);
    }
    for child in crate::eval::children(expr) {
        columns_read(child, table, found);
    }
}

impl IndexExpression {
    pub(crate) fn new(dialect: Dialect, text: String, name: String, sql_type: SqlType) -> Self {
        Self {
            dialect,
            text,
            column: Column {
                name,
                sql_type,
                not_null: false,
                default: None,
                auto_increment: false,
            },
            parsed: OnceLock::new(),
        }
    }

    fn read(&self) -> SqlResult<Expr> {
        let damaged = || crate::encoding::corrupt("index expression");
        let tokens = tokenize_in(&self.text, self.dialect).map_err(|_| damaged())?;
        let mut parser = Parser::new(&self.text, &tokens).in_dialect(self.dialect);
        let expr = parser.expression().map_err(|_| damaged())?;
        if !parser.at_end() {
            return Err(damaged());
        }
        Ok(expr)
    }

    /// The expression, without positions or table names.
    pub(crate) fn parsed(&self) -> SqlResult<&Expr> {
        if let Some(expr) = self.parsed.get() {
            return Ok(expr);
        }
        let expr = without_places(self.read()?);
        Ok(self.parsed.get_or_init(|| expr))
    }

    fn columns_in(&self, table: &TableDefinition) -> Vec<usize> {
        let mut found = Vec::new();
        if let Ok(expr) = self.parsed() {
            columns_read(expr, table, &mut found);
        }
        found
    }

    fn value(&self, reader: &dyn KeyValueRead, table: &TableDefinition, row: &[Value]) -> SqlResult<Value> {
        let expr = self.parsed()?;
        let value = crate::stored_expressions::evaluate(reader, table_scope(table), row, |evaluator| {
            evaluator.eval(expr, Some(self.column.sql_type))
        })?;
        crate::execute::assignment_rule(self.dialect)(value, &self.column)
    }

    pub(crate) fn with_text(&self, text: String) -> Self {
        Self::new(self.dialect, text, self.column.name.clone(), self.column.sql_type)
    }

    /// The same expression with the column `from` renamed `to`.
    pub(crate) fn renamed(&self, from: &str, to: &str) -> Self {
        let text = crate::constraints::renamed_in_text(&self.text, self.dialect, from, to);
        let name = if self.column.name == from { to.to_owned() } else { self.column.name.clone() };
        Self::new(self.dialect, text, name, self.column.sql_type)
    }

    /// The expression as a statement would write it.
    pub(crate) fn spec(&self) -> Option<ExpressionSpec> {
        Some(ExpressionSpec {
            text: self.text.clone(),
            expr: self.parsed().ok()?.clone(),
            position: 0,
        })
    }
}

/// The values of an index's parts for one row.
pub(crate) enum KeyValues<'r> {
    /// Those of plain columns, read from the row.
    Columns {
        /// The columns, in the index's order.
        columns: &'r [usize],
        /// The row.
        row: &'r [Value],
    },
    /// Those of an index with expressions.
    Computed(Vec<Value>),
}

impl<'r> KeyValues<'r> {
    pub(crate) fn of_columns(index: &'r IndexDefinition, row: &'r [Value]) -> Self {
        Self::Columns { columns: &index.columns, row }
    }

    pub(crate) fn at(&self, position: usize) -> &Value {
        let found = match self {
            Self::Columns { columns, row } => columns.get(position).and_then(|&column| row.get(column)),
            Self::Computed(values) => values.get(position),
        };
        found.unwrap_or(&Value::Null)
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Columns { columns, .. } => columns.len(),
            Self::Computed(values) => values.len(),
        }
    }

    pub(crate) fn has_null(&self) -> bool {
        (0..self.len()).any(|position| self.at(position).is_null())
    }
}

impl TableDefinition {
    /// The index that backs the primary key, when the rows aren't stored under it.
    pub(crate) fn primary_index(&self) -> Option<&IndexDefinition> {
        self.indexes.iter().find(|index| index.computed.primary)
    }

    pub(crate) fn has_primary_key(&self) -> bool {
        !self.primary_key.is_empty() || self.primary_index().is_some()
    }
}

impl IndexDefinition {
    /// Whether the index keeps every row under the values of plain columns, as a key does.
    pub(crate) fn is_over_columns(&self) -> bool {
        self.computed.predicate.is_none() && self.computed.expressions.is_empty() && self.computed.operators.is_empty()
    }

    /// Whether the index makes its columns a key of the table.
    pub(crate) fn is_unique_key(&self) -> bool {
        self.unique && self.is_immediate() && self.is_over_columns()
    }

    /// Whether a foreign key can reference the index's columns, the last one as a `PERIOD` when
    /// the index keeps it `WITHOUT OVERLAPS`.
    pub(crate) fn is_referenced_key(&self) -> bool {
        self.is_unique_key() || (self.computed.without_overlaps && self.is_immediate())
    }

    /// Whether no statement ever sees two rows the index keeps apart.
    pub(crate) fn is_immediate(&self) -> bool {
        !self.computed.deferral.is_deferrable()
    }

    pub(crate) fn is_exclusion(&self) -> bool {
        !self.computed.operators.is_empty()
    }

    /// Whether a constraint of the table owns the index.
    pub(crate) fn is_constraint(&self) -> bool {
        self.backs_unique_constraint || self.is_exclusion()
    }

    pub(crate) fn expression_at(&self, position: usize) -> Option<&IndexExpression> {
        self.computed.expressions.get(position).and_then(Option::as_ref)
    }

    /// The name and type of the index's part at `position`.
    pub(crate) fn key_column<'t>(&'t self, table: &'t TableDefinition, position: usize) -> Option<&'t Column> {
        match self.expression_at(position) {
            Some(expression) => Some(&expression.column),
            None => table.columns.get(*self.columns.get(position)?),
        }
    }

    /// The columns of the parts that are plain ones, with their places.
    pub(crate) fn plain_columns(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.columns
            .iter()
            .enumerate()
            .filter(|(position, _)| self.expression_at(*position).is_none())
            .map(|(position, &column)| (position, column))
    }

    /// Whether the index depends on `column` in any way.
    pub(crate) fn reads(&self, table: &TableDefinition, column: usize) -> bool {
        self.plain_columns().any(|(_, plain)| plain == column)
            || self.computed.included.contains(&column)
            || self
                .computed
                .expressions
                .iter()
                .flatten()
                .chain(&self.computed.predicate)
                .any(|expression| expression.columns_in(table).contains(&column))
    }

    /// Every column the index depends on.
    pub(crate) fn columns_read(&self, table: &TableDefinition) -> Vec<usize> {
        (0..table.columns.len()).filter(|&column| self.reads(table, column)).collect()
    }

    /// Whether `row` meets the predicate of a partial index.
    pub(crate) fn takes(&self, reader: &dyn KeyValueRead, table: &TableDefinition, row: &[Value]) -> SqlResult<bool> {
        let Some(predicate) = &self.computed.predicate else {
            return Ok(true);
        };
        let expr = predicate.parsed()?;
        let answer = crate::stored_expressions::evaluate(reader, table_scope(table), row, |evaluator| {
            evaluator.boolean(expr, "WHERE")
        })?;
        Ok(answer == Some(true))
    }

    /// The values the index keeps `row` under; `None` when it doesn't keep it.
    pub(crate) fn key_values<'r>(
        &'r self,
        reader: &dyn KeyValueRead,
        table: &TableDefinition,
        row: &'r [Value],
    ) -> SqlResult<Option<KeyValues<'r>>> {
        if !self.takes(reader, table, row)? {
            return Ok(None);
        }
        if self.computed.expressions.is_empty() {
            return Ok(Some(KeyValues::of_columns(self, row)));
        }
        let mut values = Vec::with_capacity(self.columns.len());
        for (position, &column) in self.columns.iter().enumerate() {
            values.push(match self.expression_at(position) {
                Some(expression) => expression.value(reader, table, row)?,
                None => row.get(column).cloned().unwrap_or(Value::Null),
            });
        }
        Ok(Some(KeyValues::Computed(values)))
    }

    /// The index after its table's columns moved, `moved` giving each one's new place; `None`
    /// when it reads a column that has none.
    pub(crate) fn with_columns_moved(
        &self,
        table: &TableDefinition,
        moved: &dyn Fn(usize) -> Option<usize>,
    ) -> Option<Self> {
        let gone = (0..table.columns.len()).any(|column| moved(column).is_none() && self.reads(table, column));
        if gone {
            return None;
        }
        let mut new = self.clone();
        for (position, column) in new.columns.iter_mut().enumerate() {
            *column = match (moved(*column), self.expression_at(position)) {
                (Some(place), _) => place,
                (None, Some(_)) => 0,
                (None, None) => return None,
            };
        }
        for column in &mut new.computed.included {
            *column = moved(*column)?;
        }
        Some(new)
    }

    /// Renames a column in the texts of the index's expressions and predicate.
    pub(crate) fn rename_column(&mut self, from: &str, to: &str) {
        for expression in self.computed.expressions.iter_mut().flatten().chain(&mut self.computed.predicate) {
            *expression = expression.renamed(from, to);
        }
    }
}

fn not_immutable(place: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_OBJECT_DEFINITION,
        format!("functions in index {place} must be marked IMMUTABLE"),
    )
    .at(position)
}

fn checked_type(
    table: &TableDefinition,
    spec: &ExpressionSpec,
    clause: (&str, &str),
) -> SqlResult<Option<SqlType>> {
    let (place, aggregates) = clause;
    let expr = &spec.expr;
    if crate::subquery::mentions_subquery(expr) {
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot use subquery in index {place}"),
        )
        .at(spec.position));
    }
    crate::eval::reject_aggregates(expr, aggregates)?;
    crate::eval::check_columns(expr, table_scope(table))?;
    let changing = |part: &Expr| {
        crate::partitions::changes_between_calls(part)
            || crate::partitions::not_known_immutable_in_postgresql(part, table)
    };
    if crate::partitions::any_part(expr, &changing) {
        return Err(not_immutable(place, spec.position));
    }
    Ok(crate::typing::static_type(expr, table_scope(table)))
}

/// The type of the expression `spec` in an index of `table`, checked as PostgreSQL checks it. Its
/// calls of a user's functions are settled first
/// ([`crate::stored_expressions::settled_index`]).
pub(crate) fn expression_type(table: &TableDefinition, spec: &ExpressionSpec) -> SqlResult<SqlType> {
    checked_type(table, spec, ("expression", "index expressions"))?.ok_or_else(|| {
        SqlError::not_supported("an index expression whose type is not known when the index is made")
            .with_hint("Cast the expression to the type to index, such as (expression)::text.")
            .at(spec.position)
    })
}

fn checked_predicate(table: &TableDefinition, spec: &ExpressionSpec, dialect: Dialect) -> SqlResult<IndexExpression> {
    match checked_type(table, spec, ("predicate", "index predicates"))? {
        Some(SqlType::Boolean) | None => Ok(IndexExpression::new(
            dialect,
            spec.text.clone(),
            "where".to_owned(),
            SqlType::Boolean,
        )),
        Some(other) => Err(SqlError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("argument of WHERE must be type boolean, not type {}", other.name()),
        )
        .at(spec.position)),
    }
}

fn included_columns(table: &TableDefinition, spec: &IndexSpec) -> SqlResult<Vec<usize>> {
    let mut found = Vec::with_capacity(spec.computed.included.len());
    for name in &spec.computed.included {
        let column = table.column_index(&name.text).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{}\" does not exist", name.text),
            )
            .at(name.position)
        })?;
        found.push(column);
    }
    Ok(found)
}

/// Checks what `spec` says besides its plain columns and gives what the index stores of it.
pub(crate) fn computed_of(table: &TableDefinition, spec: &IndexSpec, dialect: Dialect) -> SqlResult<Computed> {
    let written = &spec.computed;
    let mut expressions = Vec::new();
    if written.expressions.iter().any(Option::is_some) {
        for (position, name) in spec.columns.iter().enumerate() {
            expressions.push(match written.expression_at(position) {
                Some(part) => Some(IndexExpression::new(
                    dialect,
                    part.text.clone(),
                    name.text.clone(),
                    expression_type(table, part)?,
                )),
                None => None,
            });
        }
    }
    let predicate = match &written.predicate {
        Some(part) => Some(checked_predicate(table, part, dialect)?),
        None => None,
    };
    let mut read = Vec::new();
    for expression in expressions.iter().flatten().chain(&predicate) {
        read.extend(expression.columns_in(table));
    }
    crate::generated_columns::virtual_index_refused(table, &read)?;
    Ok(Computed {
        expressions,
        predicate,
        included: included_columns(table, spec)?,
        operators: written.operators.clone(),
        deferral: written.deferral,
        primary: written.primary,
        without_overlaps: written.without_overlaps,
    })
}

/// Gives the expressions of `table`'s indexes their types again after a column's type changed.
pub(crate) fn retype_expressions(reader: &dyn KeyValueRead, table: &mut TableDefinition) -> SqlResult<()> {
    let mut indexes = std::mem::take(&mut table.indexes);
    for index in &mut indexes {
        for (position, expression) in index.computed.expressions.iter_mut().enumerate() {
            let Some(expression) = expression else {
                continue;
            };
            let Some(mut spec) = expression.spec() else {
                return Err(crate::encoding::corrupt("index expression"));
            };
            if let Some(found) = settled(reader, table, &spec.expr, &spec.text, KeptBy::IndexExpression)? {
                spec.expr = found.shape;
            }
            let sql_type = expression_type(table, &spec)?;
            if index.method.is_searched() && index.own_orders.get(position).is_none_or(Option::is_none) {
                crate::indexes::check_orderable(sql_type, 0)?;
            }
            expression.column.sql_type = sql_type;
        }
        if let Some(mut predicate) = index.computed.predicate.as_ref().and_then(IndexExpression::spec) {
            if let Some(found) = settled(reader, table, &predicate.expr, &predicate.text, KeptBy::IndexPredicate)? {
                predicate.expr = found.shape;
            }
            checked_predicate(table, &predicate, Dialect::PostgreSql)?;
        }
    }
    table.indexes = indexes;
    Ok(())
}

/// The column an expression's place in an index's list of columns names: the first it reads.
pub(crate) fn placeholder_column(table: &TableDefinition, spec: &ExpressionSpec) -> usize {
    let mut found = Vec::new();
    columns_read(&spec.expr, table, &mut found);
    found.first().copied().unwrap_or(0)
}

/// What the index says besides its plain columns, as a statement would write it.
pub(crate) fn computed_spec(table: &TableDefinition, index: &IndexDefinition) -> ComputedSpec {
    ComputedSpec {
        expressions: index
            .computed
            .expressions
            .iter()
            .map(|part| part.as_ref().and_then(IndexExpression::spec))
            .collect(),
        predicate: index.computed.predicate.as_ref().and_then(IndexExpression::spec),
        included: index
            .computed
            .included
            .iter()
            .filter_map(|&column| table.columns.get(column))
            .map(|column| Name {
                text: column.name.clone(),
                position: 0,
            })
            .collect(),
        operators: index.computed.operators.clone(),
        deferral: index.computed.deferral,
        primary: index.computed.primary,
        without_overlaps: index.computed.without_overlaps,
    }
}

/// Whether two indexes, of tables whose columns may stand in other places, compute the same.
pub(crate) fn same_computed(
    left_table: &TableDefinition,
    left: &IndexDefinition,
    right_table: &TableDefinition,
    right: &IndexDefinition,
) -> bool {
    let expressions = |index: &IndexDefinition| -> Vec<Option<Expr>> {
        (0..index.columns.len())
            .map(|position| index.expression_at(position).and_then(|part| part.parsed().ok().cloned()))
            .collect()
    };
    let predicate = |index: &IndexDefinition| index.computed.predicate.as_ref().and_then(|part| part.parsed().ok().cloned());
    let included = |table: &TableDefinition, index: &IndexDefinition| -> Vec<String> {
        index
            .computed
            .included
            .iter()
            .filter_map(|&column| table.columns.get(column).map(|column| column.name.clone()))
            .collect()
    };
    left.computed.operators == right.computed.operators
        && left.computed.deferral == right.computed.deferral
        && left.computed.primary == right.computed.primary
        && left.computed.without_overlaps == right.computed.without_overlaps
        && expressions(left) == expressions(right)
        && predicate(left) == predicate(right)
        && included(left_table, left) == included(right_table, right)
}
