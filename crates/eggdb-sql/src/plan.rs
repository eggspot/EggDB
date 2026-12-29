use crate::ast::{BinaryOperator, Expr, ExprKind, Literal};
use crate::collations::Collation;
use crate::encoding::{
    Column, ESCAPED_END, NULL_IN_KEY, TableDefinition, decode_row, decode_row_into,
    encode_column_key, index_prefix, prefix_end, rows_prefix,
};
use crate::error::SqlResult;
use crate::eval::{Evaluator, Scope, check_columns};
use crate::indexes::{is_entry_of, row_key_of_entry};
use crate::inverted_index::InvertedQuery;
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{Conversion, SqlType, Value, compare_values, convert};
use std::cmp::Ordering;
use std::collections::HashMap;

const MOST_RANGES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyChoice {
    Primary,
    Index(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Path {
    Scan,
    Point(Vec<u8>),
    Ranges {
        key: KeyChoice,
        ranges: Vec<(Vec<u8>, Vec<u8>)>,
        backward: bool,
    },
    /// The rows an inverted index has under the parts a condition asks for.
    Inverted {
        index: usize,
        query: InvertedQuery,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    Scan,
    Point,
    Equal,
    Range,
    Order,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Access {
    pub(crate) path: Path,
    pub(crate) ordered: bool,
    /// How many leading `ORDER BY` items the read delivers in order when it does not deliver
    /// them all (`ordered` false): the rest are sorted within each run of equal leading values.
    pub(crate) ordered_prefix: usize,
    pub(crate) used: Use,
    pub(crate) conditions: Vec<(usize, &'static str)>,
}

impl Access {
    pub(crate) fn scan() -> Self {
        Self {
            path: Path::Scan,
            ordered: false,
            ordered_prefix: 0,
            used: Use::Scan,
            conditions: Vec::new(),
        }
    }

    pub(crate) fn point(key: Vec<u8>) -> Self {
        Self {
            path: Path::Point(key),
            ordered: true,
            ordered_prefix: 0,
            used: Use::Point,
            conditions: Vec::new(),
        }
    }

    pub(crate) fn key(&self) -> Option<KeyChoice> {
        match &self.path {
            Path::Scan => None,
            Path::Point(_) => Some(KeyChoice::Primary),
            Path::Ranges { key, .. } => Some(*key),
            Path::Inverted { index, .. } => Some(KeyChoice::Index(*index)),
        }
    }

    pub(crate) fn backward(&self) -> bool {
        matches!(self.path, Path::Ranges { backward: true, .. })
    }
}

pub(crate) struct OrderRequest {
    pub(crate) columns: Vec<(usize, bool)>,
    pub(crate) limited: bool,
    pub(crate) nulls_at_other_end: Vec<usize>,
}

#[derive(Debug, Clone)]
enum Bound {
    Equal(Vec<Value>),
    Lower(Value, bool),
    Upper(Value, bool),
    Prefix(String),
}

struct Predicate {
    column: usize,
    collation: Option<Collation>,
    bound: Bound,
}

fn conjuncts<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match &expr.kind {
        ExprKind::And(operands) => {
            for operand in operands {
                conjuncts(operand, out);
            }
        }
        _ => out.push(expr),
    }
}

pub(crate) fn column_of(expr: &Expr, scope: Scope<'_>) -> Option<usize> {
    match &expr.kind {
        ExprKind::Column { qualifier, name } => {
            scope.column(qualifier.as_deref(), name, expr.position).ok()
        }
        _ => None,
    }
}

/// `expr` without its `COLLATE`, and the linguistic collation that named.
fn without_collate(expr: &Expr) -> (&Expr, Option<Collation>) {
    match &expr.kind {
        ExprKind::Function { name, arguments } if name == "collate" => match arguments.as_slice() {
            [inner] => (inner, None),
            [
                inner,
                Expr {
                    kind: ExprKind::Literal(Literal::String(named)),
                    ..
                },
            ] => match crate::collations::named(named) {
                Some(collation) => (inner, Some(collation)),
                None => (expr, None),
            },
            _ => (expr, None),
        },
        _ => (expr, None),
    }
}

/// The collation a comparison goes by when its sides name `left` and `right`: `None` when
/// they name different ones.
fn agreed(left: Option<Collation>, right: Option<Collation>) -> Option<Option<Collation>> {
    match (left, right) {
        (Some(left), Some(right)) if left != right => None,
        (left, right) => Some(left.or(right)),
    }
}

/// The value of `expr` when a key of `column` kept by `collation` can be searched for it.
fn collated_constant(expr: &Expr, column: &Column, collation: Option<Collation>) -> Option<Value> {
    if crate::collations::is_applications(column.sql_type.text_order())
        || crate::collations::is_applications(collation.map(|collation| collation.order))
    {
        return None;
    }
    let value = constant(expr, column)?;
    let is_text = matches!(value, Value::Text(_));
    let takes_any = collation.is_some_and(|collation| {
        collation.order != crate::collations::TextOrder::Linguistic && column.sql_type.is_dynamic()
    });
    (collation.is_none() || takes_any || (column.sql_type.is_string() && is_text)).then_some(value)
}

fn same_family(value: &Value, sql_type: SqlType) -> bool {
    match value {
        Value::Text(_) => sql_type.is_string(),
        Value::Bpchar(_) => matches!(sql_type, SqlType::Bpchar(_)),
        Value::Bytea(_) => sql_type == SqlType::Bytea,
        Value::Uuid(_) => sql_type == SqlType::Uuid,
        Value::Time(_) => matches!(sql_type, SqlType::Time(_)),
        Value::TimeTz { .. } => matches!(sql_type, SqlType::TimeTz(_)),
        Value::Interval(_) => matches!(sql_type, SqlType::Interval { .. }),
        Value::Boolean(_) => sql_type == SqlType::Boolean,
        Value::Null | Value::Json(_) => false,
        Value::Jsonb(_) => sql_type == SqlType::Jsonb,
        Value::Date(_) | Value::Timestamp(_) | Value::TimestampTz(_) => sql_type.is_datetime(),
        _ => sql_type.is_numeric(),
    }
}

pub(crate) fn key_lookup_matches_comparison(sql_type: SqlType) -> bool {
    !sql_type.is_dynamic() || crate::constraints::current_dialect() == crate::Dialect::Sqlite
}

thread_local! {
    static EXPLAINING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the plans made until it drops as plans `EXPLAIN` shows (D1349): an uncorrelated
/// scalar subquery, which a run evaluates before it plans, counts as a value of the column it
/// is compared with, so the plan shown uses the key the run uses.
pub(crate) struct Explaining {
    previous: bool,
}

impl Drop for Explaining {
    fn drop(&mut self) {
        EXPLAINING.with(|explaining| explaining.set(self.previous));
    }
}

pub(crate) fn enter_explaining() -> Explaining {
    Explaining {
        previous: EXPLAINING.with(|explaining| explaining.replace(true)),
    }
}

fn placeholder_of(sql_type: SqlType) -> Option<Value> {
    [Value::Integer(0), Value::Text(String::new())]
        .into_iter()
        .find_map(|value| {
            convert(value, sql_type, Conversion::Assignment)
                .ok()
                .filter(|found| !found.is_null())
        })
}

fn constant(expr: &Expr, column: &Column) -> Option<Value> {
    if check_columns(expr, Scope::empty()).is_err() {
        return None;
    }
    if let ExprKind::Subquery(subquery) = &expr.kind
        && subquery.test == crate::ast::SubqueryTest::Scalar
        && !crate::subquery::mentions_correlated(expr)
        && EXPLAINING.with(std::cell::Cell::get)
    {
        return key_lookup_matches_comparison(column.sql_type)
            .then(|| placeholder_of(column.sql_type))
            .flatten();
    }
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    if !key_lookup_matches_comparison(column.sql_type) {
        return None;
    }
    if crate::constraints::current_dialect() == crate::Dialect::Sqlite
        && let SqlType::Dynamic(affinity) = column.sql_type
    {
        let value = (evaluator.eval(expr, None).ok()?, None);
        let nothing = (Value::Null, Some(affinity));
        let compared = crate::type_affinity::compared(nothing, value).1;
        let compared = crate::types::storage_class_value(compared);
        return (!compared.is_null()).then_some(compared);
    }
    let original = evaluator.eval(expr, Some(column.sql_type)).ok()?;
    if !column.sql_type.is_dynamic() && !same_family(&original, column.sql_type) {
        return None;
    }
    let converted = convert(original.clone(), column.sql_type, Conversion::Assignment).ok()?;
    if converted.is_null() || compare_values(&converted, &original) != Ordering::Equal {
        return None;
    }
    Some(converted)
}

fn mirrored(operator: BinaryOperator) -> BinaryOperator {
    match operator {
        BinaryOperator::Less => BinaryOperator::Greater,
        BinaryOperator::LessOrEqual => BinaryOperator::GreaterOrEqual,
        BinaryOperator::Greater => BinaryOperator::Less,
        BinaryOperator::GreaterOrEqual => BinaryOperator::LessOrEqual,
        other => other,
    }
}

fn comparison(operator: BinaryOperator, value: Value) -> Option<Bound> {
    Some(match operator {
        BinaryOperator::Equal => Bound::Equal(vec![value]),
        BinaryOperator::Less => Bound::Upper(value, false),
        BinaryOperator::LessOrEqual => Bound::Upper(value, true),
        BinaryOperator::Greater => Bound::Lower(value, false),
        BinaryOperator::GreaterOrEqual => Bound::Lower(value, true),
        _ => return None,
    })
}

fn like_prefix(pattern: &str) -> Option<String> {
    if pattern.contains('\\') {
        return None;
    }
    let prefix: String = pattern
        .chars()
        .take_while(|&character| character != '%' && character != '_')
        .collect();
    (!prefix.is_empty()).then_some(prefix)
}

fn predicates(expr: &Expr, table: &TableDefinition, scope: Scope<'_>, out: &mut Vec<Predicate>) {
    let known = out.len();
    bounds_of_comparison(expr, table, scope, out);
    let mut at = known;
    while let Some(predicate) = out.get(at) {
        let is_ordered = table
            .columns
            .get(predicate.column)
            .is_some_and(|column| keys_follow_value_order(column.sql_type));
        if is_ordered || matches!(predicate.bound, Bound::Equal(_)) {
            at += 1;
        } else {
            out.remove(at);
        }
    }
}

/// Whether the keys of values of `sql_type` stand in the order the values compare in. A `jsonb`
/// key is the document's text, which finds an equal document but orders none, and an application's
/// collating sequence orders text by its own function.
fn keys_follow_value_order(sql_type: SqlType) -> bool {
    sql_type != SqlType::Jsonb && !crate::collations::is_applications(sql_type.text_order())
}

fn bounds_of_comparison(
    expr: &Expr,
    table: &TableDefinition,
    scope: Scope<'_>,
    out: &mut Vec<Predicate>,
) {
    let found = |column: usize, bound: Bound| Predicate {
        column,
        collation: None,
        bound,
    };
    match &expr.kind {
        ExprKind::Binary(operator, left, right) => {
            let ((left, left_collation), (right, right_collation)) =
                (without_collate(left), without_collate(right));
            let (column, value, operator) = match (column_of(left, scope), column_of(right, scope))
            {
                (Some(column), None) => (column, right, *operator),
                (None, Some(column)) => (column, left, mirrored(*operator)),
                _ => return,
            };
            let Some(collation) = agreed(left_collation, right_collation) else {
                return;
            };
            let Some(value) = collated_constant(value, &table.columns[column], collation) else {
                return;
            };
            if let Some(bound) = comparison(operator, value) {
                out.push(Predicate {
                    column,
                    collation,
                    bound,
                });
            }
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated: false,
        } => {
            let (expr, own) = without_collate(expr);
            let Some(column) = column_of(expr, scope) else {
                return;
            };
            let definition = &table.columns[column];
            for (limit, lower) in [(low, true), (high, false)] {
                let (limit, named) = without_collate(limit);
                if let Some(collation) = agreed(own, named)
                    && let Some(value) = collated_constant(limit, definition, collation)
                {
                    let bound = if lower {
                        Bound::Lower(value, true)
                    } else {
                        Bound::Upper(value, true)
                    };
                    out.push(Predicate {
                        column,
                        collation,
                        bound,
                    });
                }
            }
        }
        ExprKind::InList {
            expr,
            list,
            negated: false,
        } => {
            let (expr, own) = without_collate(expr);
            let Some(column) = column_of(expr, scope) else {
                return;
            };
            if list.len() > MOST_RANGES {
                return;
            }
            let mut values = Vec::with_capacity(list.len());
            for item in list {
                let (item, named) = without_collate(item);
                if named.is_some() && named != own {
                    return;
                }
                match collated_constant(item, &table.columns[column], own) {
                    Some(value) => values.push(value),
                    None if matches!(item.kind, ExprKind::Literal(Literal::Null)) => {}
                    None => return,
                }
            }
            if !values.is_empty() {
                out.push(Predicate {
                    column,
                    collation: own,
                    bound: Bound::Equal(values),
                });
            }
        }
        ExprKind::IsNull {
            expr,
            negated: false,
        } => {
            if let Some(column) = column_of(expr, scope) {
                out.push(found(column, Bound::Equal(vec![Value::Null])));
            }
        }
        ExprKind::Like {
            expr,
            pattern,
            negated: false,
            case_insensitive: false,
        } => {
            let Some(column) = column_of(expr, scope) else {
                return;
            };
            if !table.columns[column].sql_type.is_string() {
                return;
            }
            if let Some(Value::Text(pattern)) = constant(pattern, &table.columns[column])
                && let Some(prefix) = like_prefix(&pattern)
            {
                out.push(found(column, Bound::Prefix(prefix)));
            }
        }
        _ => {}
    }
}

/// Whether every row that meets `given` meets `wanted` too, as far as the planner can tell: the
/// test a query must pass to read a partial index whose predicate is `wanted`.
pub(crate) fn implies(
    given: &Expr,
    wanted: &Expr,
    table: &TableDefinition,
    scope: Scope<'_>,
) -> bool {
    let mut parts = Vec::new();
    conjuncts(wanted, &mut parts);
    parts
        .into_iter()
        .all(|part| implies_part(given, part, table, scope))
}

fn implies_part(given: &Expr, wanted: &Expr, table: &TableDefinition, scope: Scope<'_>) -> bool {
    let mut parts = Vec::new();
    conjuncts(given, &mut parts);
    if parts.contains(&wanted) {
        return true;
    }
    if let ExprKind::Or(branches) = &wanted.kind
        && branches
            .iter()
            .any(|branch| implies(given, branch, table, scope))
    {
        return true;
    }
    let every_branch = |part: &&Expr| match &part.kind {
        ExprKind::Or(branches) => branches
            .iter()
            .all(|branch| implies(branch, wanted, table, scope)),
        _ => false,
    };
    if parts.iter().any(every_branch) {
        return true;
    }
    if let ExprKind::IsNull {
        expr,
        negated: true,
    } = &wanted.kind
    {
        return column_of(expr, scope)
            .is_some_and(|column| rejects_null(Some(given), scope, column));
    }
    let mut demands = Vec::new();
    for part in parts {
        bounds_of_condition(part, table, scope, &mut demands);
    }
    if let ExprKind::Binary(BinaryOperator::NotEqual, left, right) = &wanted.kind {
        let sides = match (column_of(left, scope), column_of(right, scope)) {
            (Some(column), None) => Some((column, right)),
            (None, Some(column)) => Some((column, left)),
            _ => None,
        };
        return sides.is_some_and(|(column, value)| {
            constant(value, &table.columns[column]).is_some_and(|value| {
                demands.iter().any(|demand| {
                    demand.column == column
                        && demand.collation.is_none()
                        && excludes_value(&demand.bound, &value)
                })
            })
        });
    }
    let whole = match &wanted.kind {
        ExprKind::Between { negated: false, .. } => 2,
        ExprKind::Like { .. } => return false,
        _ => 1,
    };
    let mut wanted_bounds = Vec::new();
    bounds_of_condition(wanted, table, scope, &mut wanted_bounds);
    wanted_bounds.len() == whole
        && wanted_bounds.iter().all(|wanted| {
            wanted.collation.is_none()
                && demands.iter().any(|demand| {
                    demand.column == wanted.column
                        && demand.collation.is_none()
                        && lies_within(&demand.bound, &wanted.bound)
                })
        })
}

fn bounds_of_condition(
    expr: &Expr,
    table: &TableDefinition,
    scope: Scope<'_>,
    out: &mut Vec<Predicate>,
) {
    match truth_of(expr, table, scope) {
        Some((column, truth)) => out.push(Predicate {
            column,
            collation: None,
            bound: Bound::Equal(vec![Value::Boolean(truth)]),
        }),
        None => predicates(expr, table, scope, out),
    }
}

/// The boolean column `expr` tests and the value it must have, for `c`, `NOT c`, `c IS TRUE` and
/// `c IS FALSE`.
fn truth_of(expr: &Expr, table: &TableDefinition, scope: Scope<'_>) -> Option<(usize, bool)> {
    let (tested, truth) = match &expr.kind {
        ExprKind::Column { .. } => (expr, true),
        ExprKind::Unary(crate::ast::UnaryOperator::Not, inner) => (inner.as_ref(), false),
        ExprKind::IsTruth {
            expr,
            test,
            negated: false,
        } => match test {
            crate::ast::TruthTest::True => (expr.as_ref(), true),
            crate::ast::TruthTest::False => (expr.as_ref(), false),
            _ => return None,
        },
        _ => return None,
    };
    let column = column_of(tested, scope)?;
    (table.columns.get(column)?.sql_type == SqlType::Boolean).then_some((column, truth))
}

fn excludes_value(bound: &Bound, value: &Value) -> bool {
    match bound {
        Bound::Equal(values) => values
            .iter()
            .all(|found| !found.is_null() && compare_values(found, value) != Ordering::Equal),
        Bound::Lower(low, inclusive) => match compare_values(low, value) {
            Ordering::Greater => true,
            Ordering::Equal => !inclusive,
            Ordering::Less => false,
        },
        Bound::Upper(high, inclusive) => match compare_values(high, value) {
            Ordering::Less => true,
            Ordering::Equal => !inclusive,
            Ordering::Greater => false,
        },
        Bound::Prefix(_) => false,
    }
}

fn lies_within(given: &Bound, wanted: &Bound) -> bool {
    let above = |value: &Value, low: &Value, inclusive: bool| match compare_values(value, low) {
        Ordering::Greater => true,
        Ordering::Equal => inclusive,
        Ordering::Less => false,
    };
    let below = |value: &Value, high: &Value, inclusive: bool| match compare_values(value, high) {
        Ordering::Less => true,
        Ordering::Equal => inclusive,
        Ordering::Greater => false,
    };
    let same = |left: &Value, right: &Value| match (left.is_null(), right.is_null()) {
        (true, true) => true,
        (false, false) => compare_values(left, right) == Ordering::Equal,
        _ => false,
    };
    match (given, wanted) {
        (Bound::Equal(given), Bound::Equal(wanted)) => given
            .iter()
            .all(|value| wanted.iter().any(|allowed| same(value, allowed))),
        (Bound::Equal(given), Bound::Lower(low, inclusive)) => given
            .iter()
            .all(|value| !value.is_null() && above(value, low, *inclusive)),
        (Bound::Equal(given), Bound::Upper(high, inclusive)) => given
            .iter()
            .all(|value| !value.is_null() && below(value, high, *inclusive)),
        (Bound::Lower(given, own), Bound::Lower(low, inclusive)) => {
            above(given, low, *inclusive || !own)
        }
        (Bound::Upper(given, own), Bound::Upper(high, inclusive)) => {
            below(given, high, *inclusive || !own)
        }
        _ => false,
    }
}

fn is_column(expr: &Expr, scope: Scope<'_>, column: usize) -> bool {
    column_of(expr, scope) == Some(column)
}

pub(crate) fn rejects_null(filter: Option<&Expr>, scope: Scope<'_>, column: usize) -> bool {
    let Some(filter) = filter else {
        return false;
    };
    let mut parts = Vec::new();
    conjuncts(filter, &mut parts);
    parts.iter().any(|part| match &part.kind {
        ExprKind::Binary(
            BinaryOperator::Equal
            | BinaryOperator::NotEqual
            | BinaryOperator::Less
            | BinaryOperator::LessOrEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterOrEqual,
            left,
            right,
        ) => is_column(left, scope, column) || is_column(right, scope, column),
        ExprKind::IsNull {
            expr,
            negated: true,
        }
        | ExprKind::Between {
            expr,
            negated: false,
            ..
        }
        | ExprKind::InList {
            expr,
            negated: false,
            ..
        }
        | ExprKind::Like {
            expr,
            negated: false,
            ..
        } => is_column(expr, scope, column),
        _ => false,
    })
}

struct Candidate {
    key: KeyChoice,
    equal: usize,
    ranged: bool,
    single: bool,
    point: bool,
    width: usize,
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
    conditions: Vec<(usize, &'static str)>,
    order_columns: Vec<usize>,
}

impl Candidate {
    fn score(&self) -> (bool, usize, bool, bool, std::cmp::Reverse<usize>) {
        (
            self.point,
            self.equal,
            self.ranged,
            self.key == KeyChoice::Primary,
            std::cmp::Reverse(self.width),
        )
    }
}

fn encoded(value: &Value, sql_type: SqlType) -> Vec<u8> {
    let mut out = Vec::new();
    encode_column_key(&mut out, value, sql_type);
    out
}

fn with(prefix: &[u8], tail: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(prefix.len() + tail.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(tail);
    key
}

#[derive(Default, Clone)]
struct ColumnBounds {
    equal: Option<(Vec<Vec<u8>>, bool)>,
    lower: Option<(Vec<u8>, bool)>,
    upper: Option<(Vec<u8>, bool)>,
    prefix: Option<Vec<u8>>,
}

type KeyColumn = (usize, Option<Collation>);

fn collated_key(value: &Value, whole: bool, collation: Collation) -> Vec<u8> {
    if let Some(sql_type) = crate::indexes::sqlite_order_type(collation) {
        let mut key = encoded(value, sql_type);
        if !whole && value.character_text().is_some() {
            key.truncate(key.len().saturating_sub(ESCAPED_END.len()));
        }
        return key;
    }
    let text = value.character_text().unwrap_or_default();
    if whole {
        return encoded(
            &Value::Bytea(crate::collations::index_key(text, collation)),
            SqlType::Bytea,
        );
    }
    let mut key = encoded(
        &Value::Bytea(crate::collations::sort_key(text, collation)),
        SqlType::Bytea,
    );
    key.truncate(key.len().saturating_sub(ESCAPED_END.len()));
    key
}

/// The bounds a collated column's keys lie in. A bound is a sort key without its end, so it
/// takes in every text that sorts like it, and the filter leaves out those that don't match.
fn add_collated_bound(column: &mut ColumnBounds, bound: Bound, collation: Collation) {
    match bound {
        Bound::Equal(values) if column.equal.is_none() => {
            let mut keys: Vec<Vec<u8>> = values
                .iter()
                .map(|value| collated_key(value, true, collation))
                .collect();
            keys.sort();
            keys.dedup();
            column.equal = Some((keys, false));
        }
        Bound::Lower(value, _) if column.lower.is_none() => {
            column.lower = Some((collated_key(&value, false, collation), true));
        }
        Bound::Upper(value, _) if column.upper.is_none() => {
            column.upper = Some((collated_key(&value, false, collation), true));
        }
        _ => {}
    }
}

fn bounds_by_column(
    found: Vec<Predicate>,
    table: &TableDefinition,
) -> HashMap<KeyColumn, ColumnBounds> {
    let mut bounds: HashMap<KeyColumn, ColumnBounds> = HashMap::new();
    for predicate in found {
        if let Some(collation) = predicate.collation {
            let column = bounds
                .entry((predicate.column, Some(collation)))
                .or_default();
            add_collated_bound(column, predicate.bound, collation);
            continue;
        }
        let sql_type = table.columns[predicate.column].sql_type;
        let key_of = |value: &Value| encoded(value, sql_type);
        let column = bounds.entry((predicate.column, None)).or_default();
        match predicate.bound {
            Bound::Equal(values) if column.equal.is_none() => {
                let has_null = values.iter().any(Value::is_null);
                let mut keys: Vec<Vec<u8>> = values.iter().map(key_of).collect();
                keys.sort();
                keys.dedup();
                column.equal = Some((keys, has_null));
            }
            Bound::Lower(value, inclusive) if column.lower.is_none() => {
                column.lower = Some((key_of(&value), inclusive));
            }
            Bound::Upper(value, inclusive) if column.upper.is_none() => {
                column.upper = Some((key_of(&value), inclusive));
            }
            Bound::Prefix(text) if column.prefix.is_none() => {
                let mut start = key_of(&Value::Text(text));
                start.truncate(start.len().saturating_sub(ESCAPED_END.len()));
                column.prefix = Some(start);
            }
            _ => {}
        }
    }
    bounds
}

/// The bounds on the parts of an index over encrypted columns: only equality can be looked up in
/// it, by the keyed hash that stands for the value. `None` when the key store is closed.
fn blinded_bounds(
    table: &TableDefinition,
    columns: &[KeyColumn],
    bounds: &HashMap<KeyColumn, ColumnBounds>,
) -> Option<HashMap<KeyColumn, ColumnBounds>> {
    let mut blinded = HashMap::new();
    for column in columns {
        let Some(found) = bounds.get(column) else {
            continue;
        };
        let Some(encryption) = table.encryption_of(column.0) else {
            blinded.insert(*column, found.clone());
            continue;
        };
        let equal = match &found.equal {
            Some((keys, nulls)) => {
                let mut hashes = keys
                    .iter()
                    .map(|key| crate::column_encryption::blinded_part(encryption, key))
                    .collect::<Option<Vec<_>>>()?;
                hashes.sort();
                hashes.dedup();
                Some((hashes, *nulls))
            }
            None => None,
        };
        blinded.insert(
            *column,
            ColumnBounds {
                equal,
                ..ColumnBounds::default()
            },
        );
    }
    Some(blinded)
}

fn candidate(
    table: &TableDefinition,
    key: KeyChoice,
    columns: &[KeyColumn],
    unique: bool,
    bounds: &HashMap<KeyColumn, ColumnBounds>,
) -> Option<Candidate> {
    let blinded;
    let bounds = match key {
        KeyChoice::Index(_) if !table.encrypted.is_empty() => {
            blinded = blinded_bounds(table, columns, bounds)?;
            &blinded
        }
        _ => bounds,
    };
    let first = columns.first().and_then(|column| bounds.get(column))?;
    if first.equal.is_none()
        && first.lower.is_none()
        && first.upper.is_none()
        && first.prefix.is_none()
    {
        return None;
    }
    let mut points = vec![key_prefix(table, key)];
    let mut equal = 0;
    let mut single = true;
    let mut has_null = false;
    let mut conditions = Vec::new();
    for &column in columns {
        let Some((keys, nulls)) = bounds.get(&column).and_then(|bounds| bounds.equal.as_ref())
        else {
            break;
        };
        if points.len().saturating_mul(keys.len()) > MOST_RANGES {
            break;
        }
        has_null |= *nulls;
        single &= keys.len() == 1;
        points = points
            .iter()
            .flat_map(|point| keys.iter().map(move |key| with(point, key)))
            .collect();
        conditions.push((column.0, "="));
        equal += 1;
    }
    let mut lower = None;
    let mut upper = None;
    if let Some(&column) = columns.get(equal)
        && let Some(found) = bounds.get(&column)
    {
        let (column, _) = column;
        lower = found.lower.clone();
        upper = found.upper.clone();
        if let Some((_, inclusive)) = &lower {
            conditions.push((column, if *inclusive { ">=" } else { ">" }));
        }
        if let Some((_, inclusive)) = &upper {
            conditions.push((column, if *inclusive { "<=" } else { "<" }));
        }
        if lower.is_none()
            && upper.is_none()
            && let Some(start) = &found.prefix
        {
            lower = Some((start.clone(), true));
            upper = Some((prefix_end(start), false));
            conditions.push((column, ">="));
            conditions.push((column, "<"));
        }
    }
    let ranged = lower.is_some() || upper.is_some();
    if equal == 0 && !ranged {
        return None;
    }
    let mut ranges = Vec::with_capacity(points.len());
    for point in &points {
        let start = match &lower {
            Some((value, true)) => with(point, value),
            Some((value, false)) => prefix_end(&with(point, value)),
            None => point.clone(),
        };
        let end = match &upper {
            Some((value, true)) => prefix_end(&with(point, value)),
            Some((value, false)) => with(point, value),
            None if ranged => with(point, &[NULL_IN_KEY]),
            None => prefix_end(point),
        };
        if start < end {
            ranges.push((start, end));
        }
    }
    ranges.sort();
    Some(Candidate {
        key,
        point: unique && !has_null && single && equal == columns.len(),
        equal,
        ranged,
        single,
        width: columns.len(),
        ranges,
        conditions,
        order_columns: key_columns(table, key),
    })
}

fn order_direction(
    columns: &[usize],
    equal: usize,
    single: bool,
    order: &OrderRequest,
) -> Option<bool> {
    let bound = &columns[..equal.min(columns.len())];
    let remaining: Vec<(usize, bool)> = order
        .columns
        .iter()
        .copied()
        .filter(|(column, _)| !bound.contains(column))
        .collect();
    let Some(&(_, descending)) = remaining.first() else {
        return Some(false);
    };
    if !single && equal > 0 {
        return None;
    }
    let rest = columns.get(equal..)?;
    if remaining.len() > rest.len() {
        return None;
    }
    for ((column, direction), &key_column) in remaining.iter().zip(rest) {
        if *column != key_column || *direction != descending {
            return None;
        }
    }
    Some(descending)
}

fn reads_nulls_apart(
    table: &TableDefinition,
    columns: &[usize],
    equal: usize,
    order: &OrderRequest,
) -> Option<bool> {
    let bound = &columns[..equal.min(columns.len())];
    let moved =
        |column: &usize| order.nulls_at_other_end.contains(column) && !bound.contains(column);
    if !order.nulls_at_other_end.iter().any(moved) {
        return Some(false);
    }
    let mut remaining = order
        .columns
        .iter()
        .map(|(column, _)| *column)
        .filter(|column| !bound.contains(column));
    let first = remaining.next()?;
    if !moved(&first) {
        return None;
    }
    remaining
        .all(|column| table.never_null(column))
        .then_some(true)
}

/// How a read of a key whose columns are `columns`, the first `equal` fixed by `=`, delivers
/// `order`: whether backward, whether its first moved column's NULLs are read apart, and how
/// many leading `ORDER BY` items it delivers in order. All of them when it can (#157); with a
/// `LIMIT`, the longest leading part it can, the rest sorted within each run of equal leading
/// values, so a later column whose NULLs must move, or that may hold NULLs, no longer gives up
/// the key's order.
fn delivered_order(
    table: &TableDefinition,
    columns: &[usize],
    equal: usize,
    single: bool,
    ranged: bool,
    order: &OrderRequest,
) -> Option<(bool, bool, usize)> {
    let whole = order.columns.len();
    let partial: Vec<usize> = if order.limited {
        (1..whole).rev().collect()
    } else {
        Vec::new()
    };
    for length in std::iter::once(whole).chain(partial) {
        let leading = order.columns.get(..length).unwrap_or_default();
        let part = OrderRequest {
            columns: leading.to_vec(),
            limited: order.limited,
            nulls_at_other_end: order
                .nulls_at_other_end
                .iter()
                .copied()
                .filter(|moved| leading.iter().any(|(column, _)| column == moved))
                .collect(),
        };
        let Some(backward) = order_direction(columns, equal, single, &part) else {
            continue;
        };
        let Some(apart) = reads_nulls_apart(table, columns, equal, &part) else {
            continue;
        };
        if apart && ranged {
            continue;
        }
        return Some((backward, apart, length));
    }
    None
}

fn nulls_first_ranges(ranges: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut split = Vec::with_capacity(ranges.len() * 2);
    for (start, _) in ranges {
        let nulls = with(&start, &[NULL_IN_KEY]);
        split.push((nulls.clone(), prefix_end(&nulls)));
        split.push((start, nulls));
    }
    split
}

const IN_ANOTHER_ORDER: usize = usize::MAX;

/// The columns a key's entries are in order of. A column kept by its collation's sort key or in
/// a user's order is in no order a query's plain column asks for, so it stands as one no query names.
fn key_columns(table: &TableDefinition, key: KeyChoice) -> Vec<usize> {
    let ordered = |column: usize| {
        let follows = table
            .columns
            .get(column)
            .is_none_or(|definition| keys_follow_value_order(definition.sql_type));
        if follows { column } else { IN_ANOTHER_ORDER }
    };
    match key {
        KeyChoice::Primary => table.primary_key.iter().copied().map(ordered).collect(),
        KeyChoice::Index(position) => {
            let index = &table.indexes[position];
            let mut columns: Vec<usize> = index
                .columns
                .iter()
                .enumerate()
                .map(|(at, &column)| {
                    let labelled = index.own_orders.get(at).is_some_and(Option::is_some);
                    let hashed = index.encrypted_part(table, at).is_some();
                    if labelled || hashed || index.collation_at(at).is_some() {
                        IN_ANOTHER_ORDER
                    } else {
                        ordered(column)
                    }
                })
                .collect();
            columns.extend(table.primary_key.iter().copied().map(ordered));
            columns
        }
    }
}

fn key_prefix(table: &TableDefinition, key: KeyChoice) -> Vec<u8> {
    match key {
        KeyChoice::Primary => rows_prefix(table.id),
        KeyChoice::Index(position) => index_prefix(table.id, table.indexes[position].id),
    }
}

/// The inverted index that answers the most conditions of `filter`, the first of those that
/// answer as many.
fn inverted_access(table: &TableDefinition, scope: Scope<'_>, filter: &Expr) -> Option<Access> {
    let mut best: Option<(usize, InvertedQuery, Vec<(usize, &'static str)>)> = None;
    for (position, index) in table.indexes.iter().enumerate() {
        if let Some((query, conditions)) =
            crate::inverted_index::planned(table, index, scope, filter)
            && best
                .as_ref()
                .is_none_or(|(_, _, known)| conditions.len() > known.len())
        {
            best = Some((position, query, conditions));
        }
    }
    let (index, query, conditions) = best?;
    Some(Access {
        path: Path::Inverted { index, query },
        ordered: false,
        ordered_prefix: 0,
        used: Use::Range,
        conditions,
    })
}

/// How `table` is best read for `filter` and `order`. Conditions and orders on an expression an
/// index keeps are numbered past the table's columns ([`crate::index_projection`]).
pub(crate) fn plan(
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    order: Option<&OrderRequest>,
) -> Access {
    match crate::index_projection::Projection::of(table, scope, filter) {
        Some(projection) => plan_over(
            &projection.table,
            projection.scope(),
            projection.filter(),
            order,
        ),
        None => plan_over(table, scope, filter, order),
    }
}

fn plan_over(
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    order: Option<&OrderRequest>,
) -> Access {
    if crate::postgresql_settings::index_reads_are_off() {
        return Access::scan();
    }
    let mut found = Vec::new();
    if let Some(filter) = filter {
        let mut parts = Vec::new();
        conjuncts(filter, &mut parts);
        for part in parts {
            predicates(part, table, scope, &mut found);
        }
    }
    let mut keys: Vec<(KeyChoice, Vec<KeyColumn>, bool)> = Vec::new();
    if !table.primary_key.is_empty() {
        keys.push((
            KeyChoice::Primary,
            table
                .primary_key
                .iter()
                .map(|&column| (column, None))
                .collect(),
            true,
        ));
    }
    for (position, index) in table.indexes.iter().enumerate() {
        if index.building || !index.answers_lookups(table) || index.is_exclusion() {
            continue;
        }
        let columns: Vec<KeyColumn> = index
            .columns
            .iter()
            .enumerate()
            .take_while(|&(at, _)| index.own_orders.get(at).is_none_or(Option::is_none))
            .map(|(at, &column)| (column, index.collation_at(at)))
            .collect();
        if !columns.is_empty() {
            keys.push((
                KeyChoice::Index(position),
                columns,
                index.unique && index.is_immediate() && !index.has_own_order(),
            ));
        }
    }
    let bounds = bounds_by_column(found, table);
    let best = keys
        .iter()
        .filter_map(|(key, columns, unique)| candidate(table, *key, columns, *unique, &bounds))
        .max_by(|left, right| left.score().cmp(&right.score()));
    if best.as_ref().is_none_or(|best| best.equal == 0)
        && let Some(access) = filter.and_then(|filter| inverted_access(table, scope, filter))
    {
        return access;
    }
    let whole = order.map_or(0, |order| order.columns.len());
    if let Some(best) = best {
        let direction = order.and_then(|order| {
            delivered_order(
                table,
                &best.order_columns,
                best.equal,
                best.single,
                best.ranged,
                order,
            )
        });
        let used = if best.point {
            Use::Point
        } else if best.ranged {
            Use::Range
        } else {
            Use::Equal
        };
        let mut ranges = best.ranges;
        if let Some((_, true, _)) = direction {
            ranges = nulls_first_ranges(ranges);
        }
        let backward = matches!(direction, Some((true, _, _)));
        let delivered = direction.map_or(0, |(_, _, length)| length);
        if backward {
            ranges.reverse();
        }
        return Access {
            path: Path::Ranges {
                key: best.key,
                ranges,
                backward,
            },
            ordered: direction.is_some() && delivered == whole,
            ordered_prefix: if delivered == whole { 0 } else { delivered },
            used,
            conditions: best.conditions,
        };
    }
    let Some(order) = order else {
        return Access::scan();
    };
    for (key, _, _) in &keys {
        let columns = key_columns(table, *key);
        let Some((backward, apart, delivered)) =
            delivered_order(table, &columns, 0, true, false, order)
        else {
            continue;
        };
        if *key != KeyChoice::Primary
            && !order.limited
            && !crate::postgresql_settings::avoids_sorting()
        {
            continue;
        }
        let prefix = key_prefix(table, *key);
        let end = prefix_end(&prefix);
        let mut ranges = vec![(prefix, end)];
        if apart {
            ranges = nulls_first_ranges(ranges);
            if backward {
                ranges.reverse();
            }
        }
        return Access {
            path: Path::Ranges {
                key: *key,
                ranges,
                backward,
            },
            ordered: delivered == whole,
            ordered_prefix: if delivered == whole { 0 } else { delivered },
            used: Use::Order,
            conditions: Vec::new(),
        };
    }
    Access::scan()
}

pub(crate) type KeyedRowVisitor<'v> = dyn FnMut(&[u8], Vec<Value>) -> SqlResult<bool> + 'v;

pub(crate) fn read_ranges(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    key: KeyChoice,
    ranges: &[(Vec<u8>, Vec<u8>)],
    backward: bool,
    visit: &mut KeyedRowVisitor<'_>,
) -> SqlResult<()> {
    let direction = if backward {
        ScanDirection::Backward
    } else {
        ScanDirection::Forward
    };
    let mut going = true;
    let mut read = 0u64;
    for (start, end) in ranges {
        if !going {
            break;
        }
        match key {
            KeyChoice::Primary => reader.scan(start, end, direction, &mut |row_key, bytes| {
                read += 1;
                going = visit(row_key, decode_row(bytes, &table.columns)?)?;
                Ok(going)
            })?,
            KeyChoice::Index(position) => {
                let index = &table.indexes[position];
                reader.scan(start, end, direction, &mut |entry, _| {
                    let row_key = row_key_of_entry(table, index, entry)?;
                    let mut row = Vec::with_capacity(table.columns.len());
                    let found = reader.get_with(&row_key, &mut |bytes| {
                        decode_row_into(bytes, &table.columns, None, &mut row)
                    })?;
                    if !found || !is_entry_of(reader, table, index, &row, &row_key, entry)? {
                        return Err(crate::encoding::corrupt("index entry"));
                    }
                    read += 1;
                    going = visit(&row_key, row)?;
                    Ok(going)
                })?
            }
        }
    }
    let index = match key {
        KeyChoice::Primary => crate::usage_counters::PRIMARY_KEY,
        KeyChoice::Index(position) => table.indexes[position].id,
    };
    crate::usage_counters::index_scanned(table.id, index, read);
    Ok(())
}
