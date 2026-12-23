use crate::ast::{
    BinaryOperator, Expr, ExprKind, FromClause, Join, JoinCondition, JoinKind, Literal, Select,
    SelectItem, TableReference,
};
use crate::column_statistics::{ColumnStatistics, EveryColumnStatistics};
use crate::error::SqlResult;
use crate::store::KeyValueRead;
use std::collections::HashMap;

const MOST_REORDERED: usize = 12;
const UNKNOWN_SELECTIVITY: f64 = 0.33;
const UNKNOWN_EQUALITY: f64 = 0.1;

struct Relation {
    reference: TableReference,
    label: String,
    rows: f64,
    total: f64,
    key_columns: Vec<String>,
    index_leads: Vec<String>,
    key_pinned: bool,
}

fn label_of(reference: &TableReference) -> String {
    reference
        .alias
        .clone()
        .unwrap_or_else(|| crate::schemas::base_name(&reference.name.text).to_owned())
}

fn plain(reference: &TableReference) -> bool {
    reference.derived.is_none()
        && reference.generated.is_none()
        && reference.partition_selection.is_none()
        && reference.system_time.is_none()
}

/// How many tables lead the `FROM` list joined only by inner and cross joins of plain tables:
/// the part that can be reordered, ahead of the first outer join, which keeps its place, its
/// `ON` and every join after it. `None` when fewer than two do.
fn reorderable_prefix(from: &FromClause) -> Option<usize> {
    if !plain(&from.first) {
        return None;
    }
    let inner = from
        .joins
        .iter()
        .take_while(|join| {
            matches!(join.kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Comma)
                && matches!(join.condition, JoinCondition::Always | JoinCondition::On(_))
                && plain(&join.table)
        })
        .count();
    let tables = inner + 1;
    (inner > 0 && tables <= MOST_REORDERED).then_some(tables)
}

fn conjuncts(expr: Expr, into: &mut Vec<Expr>) {
    match expr.kind {
        ExprKind::And(parts) => {
            for part in parts {
                conjuncts(part, into);
            }
        }
        _ => into.push(expr),
    }
}

fn qualifiers(expr: &Expr, into: &mut Vec<Option<String>>) {
    match &expr.kind {
        ExprKind::Column { qualifier, .. } => into.push(qualifier.clone()),
        ExprKind::Binary(_, left, right) => {
            qualifiers(left, into);
            qualifiers(right, into);
        }
        ExprKind::And(parts) | ExprKind::Or(parts) => {
            for part in parts {
                qualifiers(part, into);
            }
        }
        ExprKind::IsNull { expr, .. } | ExprKind::Cast { expr, .. } => qualifiers(expr, into),
        ExprKind::InList { expr, list, .. } => {
            qualifiers(expr, into);
            for item in list {
                qualifiers(item, into);
            }
        }
        ExprKind::Literal(_) | ExprKind::Constant { .. } => {}
        _ => into.push(None),
    }
}

fn only_on(expr: &Expr, label: &str) -> bool {
    let mut found = Vec::new();
    qualifiers(expr, &mut found);
    !found.is_empty()
        && found
            .iter()
            .all(|qualifier| qualifier.as_deref().is_some_and(|qualifier| qualifier.eq_ignore_ascii_case(label)))
}

fn column_of<'e>(expr: &'e Expr) -> Option<(&'e str, &'e str)> {
    match &expr.kind {
        ExprKind::Column {
            qualifier: Some(qualifier),
            name,
        } => Some((qualifier, name)),
        ExprKind::Cast { expr, .. } => column_of(expr),
        _ => None,
    }
}

fn equality_column(condition: &Expr) -> Option<&str> {
    let ExprKind::Binary(BinaryOperator::Equal, left, right) = &condition.kind else {
        return None;
    };
    match (column_of(left), literal_text(right), column_of(right), literal_text(left)) {
        (Some((_, name)), Some(_), _, _) | (_, _, Some((_, name)), Some(_)) => Some(name),
        _ => None,
    }
}

fn equality_value(condition: &Expr) -> Option<(&str, String)> {
    let ExprKind::Binary(BinaryOperator::Equal, left, right) = &condition.kind else {
        return None;
    };
    match (column_of(left), literal_text(right)) {
        (Some((_, name)), Some(value)) => Some((name, value)),
        _ => match (column_of(right), literal_text(left)) {
            (Some((_, name)), Some(value)) => Some((name, value)),
            _ => None,
        },
    }
}

fn literal_text(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(number)) => Some(number.to_string()),
        ExprKind::Literal(Literal::Decimal(text) | Literal::String(text)) => Some(text.clone()),
        ExprKind::Literal(Literal::Boolean(flag)) => Some(if *flag { "t" } else { "f" }.to_owned()),
        ExprKind::Constant { value, .. } => value.to_text(),
        ExprKind::Cast { expr, .. } => literal_text(expr),
        _ => None,
    }
}

fn distinct_values(column: &ColumnStatistics, rows: f64) -> f64 {
    let distinct = f64::from(column.distinct);
    if distinct < 0.0 {
        (-distinct * rows).max(1.0)
    } else {
        distinct.max(1.0)
    }
}

/// The share of rows whose column equals `value`: its frequency when it is a most common value,
/// else the rest of the rows spread over the other distinct values.
pub(crate) fn equality_selectivity(column: &ColumnStatistics, rows: f64, value: &str) -> f64 {
    if let Some(at) = column.most_common_values.iter().position(|common| common == value) {
        return f64::from(column.most_common_frequencies.get(at).copied().unwrap_or(0.0));
    }
    let common: f64 = column.most_common_frequencies.iter().map(|share| f64::from(*share)).sum();
    let others = (distinct_values(column, rows) - column.most_common_values.len() as f64).max(1.0);
    ((1.0 - common - f64::from(column.null_fraction)).max(0.0) / others).clamp(0.0, 1.0)
}

fn bound_number(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok()
}

/// The share of rows whose column is below `value` (`below`) or above it, read from the
/// histogram's equal-population bounds (D1136); `None` when there is no histogram.
pub(crate) fn range_selectivity(column: &ColumnStatistics, value: &str, below: bool) -> Option<f64> {
    let bounds = &column.histogram_bounds;
    if bounds.len() < 2 {
        return None;
    }
    let buckets = (bounds.len() - 1) as f64;
    let numeric = bound_number(value);
    let position = |bound: &String| match (numeric, bound_number(bound)) {
        (Some(wanted), Some(at)) => at.partial_cmp(&wanted),
        _ => Some(bound.as_str().cmp(value)),
    };
    let mut below_share = 1.0;
    for (index, pair) in bounds.windows(2).enumerate() {
        let upper_above = position(&pair[1]).is_some_and(|ordering| ordering.is_ge());
        if upper_above {
            let within = match (numeric, bound_number(&pair[0]), bound_number(&pair[1])) {
                (Some(wanted), Some(low), Some(high)) if high > low => ((wanted - low) / (high - low)).clamp(0.0, 1.0),
                _ => 0.5,
            };
            below_share = (index as f64 + within) / buckets;
            break;
        }
    }
    if position(&bounds[0]).is_some_and(|ordering| ordering.is_ge()) {
        below_share = 0.0;
    }
    let present = 1.0 - f64::from(column.null_fraction);
    let share = if below { below_share } else { 1.0 - below_share };
    Some((share * present).clamp(0.0, 1.0))
}

fn selectivity(condition: &Expr, statistics: Option<&Vec<ColumnStatistics>>, rows: f64) -> f64 {
    let column_named = |name: &str| statistics.and_then(|columns| columns.iter().find(|column| column.column == name));
    match &condition.kind {
        ExprKind::Binary(operator, left, right) => {
            let (column, value, operator) = match (column_of(left), literal_text(right)) {
                (Some((_, name)), Some(value)) => (name, value, *operator),
                _ => match (column_of(right), literal_text(left)) {
                    (Some((_, name)), Some(value)) => (
                        name,
                        value,
                        match operator {
                            BinaryOperator::Less => BinaryOperator::Greater,
                            BinaryOperator::LessOrEqual => BinaryOperator::GreaterOrEqual,
                            BinaryOperator::Greater => BinaryOperator::Less,
                            BinaryOperator::GreaterOrEqual => BinaryOperator::LessOrEqual,
                            other => *other,
                        },
                    ),
                    _ => return UNKNOWN_SELECTIVITY,
                },
            };
            let Some(stats) = column_named(column) else {
                return if operator == BinaryOperator::Equal { UNKNOWN_EQUALITY } else { UNKNOWN_SELECTIVITY };
            };
            match operator {
                BinaryOperator::Equal => equality_selectivity(stats, rows, &value),
                BinaryOperator::NotEqual => 1.0 - equality_selectivity(stats, rows, &value),
                BinaryOperator::Less | BinaryOperator::LessOrEqual => {
                    range_selectivity(stats, &value, true).unwrap_or(UNKNOWN_SELECTIVITY)
                }
                BinaryOperator::Greater | BinaryOperator::GreaterOrEqual => {
                    range_selectivity(stats, &value, false).unwrap_or(UNKNOWN_SELECTIVITY)
                }
                _ => UNKNOWN_SELECTIVITY,
            }
        }
        ExprKind::IsNull { expr, negated } => match column_of(expr).and_then(|(_, name)| column_named(name)) {
            Some(stats) if *negated => 1.0 - f64::from(stats.null_fraction),
            Some(stats) => f64::from(stats.null_fraction),
            None => UNKNOWN_SELECTIVITY,
        },
        ExprKind::InList { expr, list, negated: false } => {
            match column_of(expr).and_then(|(_, name)| column_named(name)) {
                Some(stats) => list
                    .iter()
                    .filter_map(literal_text)
                    .map(|value| equality_selectivity(stats, rows, &value))
                    .sum::<f64>()
                    .min(1.0),
                None => (UNKNOWN_EQUALITY * list.len() as f64).min(1.0),
            }
        }
        _ => UNKNOWN_SELECTIVITY,
    }
}

/// The cost of joining the tables in one order, as the join step runs them: a table joined by an
/// equality on its whole primary key is looked up once per row joined so far, one joined by an
/// equality on the first column of an index is looked up through it, one joined by any other
/// equality is read once into a hash table and probed, and one joined by none is paired with
/// every row (D178).
struct JoinCosts<'a> {
    relations: &'a [Relation],
    conditions: &'a [Expr],
    columns: &'a EveryColumnStatistics,
}

impl JoinCosts<'_> {
    fn lookup_cost(relation: &Relation) -> f64 {
        relation.total.max(2.0).log2() + 1.0
    }

    fn distinct(&self, relation: &Relation, column: &str) -> f64 {
        if relation.key_columns.len() == 1 && relation.key_columns[0] == column {
            return relation.total.max(1.0);
        }
        self.columns
            .get(&relation.reference.name.text)
            .and_then(|statistics| statistics.iter().find(|found| found.column == column))
            .map_or((relation.total * UNKNOWN_EQUALITY).max(1.0), |found| distinct_values(found, relation.total))
    }

    fn equated(&self, placed: usize, candidate: usize) -> Vec<(String, usize, String)> {
        let label = &self.relations[candidate].label;
        let mut found = Vec::new();
        for condition in self.conditions {
            let ExprKind::Binary(BinaryOperator::Equal, left, right) = &condition.kind else {
                continue;
            };
            let (Some(one), Some(other)) = (column_of(left), column_of(right)) else {
                continue;
            };
            for ((own_label, own_column), (far_label, far_column)) in [(one, other), (other, one)] {
                if !own_label.eq_ignore_ascii_case(label) {
                    continue;
                }
                let earlier = (0..self.relations.len()).find(|&at| {
                    placed & (1 << at) != 0 && self.relations[at].label.eq_ignore_ascii_case(far_label)
                });
                if let Some(earlier) = earlier {
                    found.push((own_column.to_owned(), earlier, far_column.to_owned()));
                }
            }
        }
        found
    }

    fn first(&self, at: usize) -> f64 {
        let relation = &self.relations[at];
        if relation.key_pinned {
            Self::lookup_cost(relation)
        } else {
            relation.total
        }
    }

    fn step(&self, placed: usize, joined_rows: f64, candidate: usize) -> (f64, f64) {
        let relation = &self.relations[candidate];
        let pairs = self.equated(placed, candidate);
        let on = |column: &String| pairs.iter().any(|(own, _, _)| own == column);
        let cost = if pairs.is_empty() {
            relation.total + joined_rows * relation.rows
        } else if !relation.key_columns.is_empty() && relation.key_columns.iter().all(on) {
            joined_rows * Self::lookup_cost(relation)
        } else if relation.index_leads.iter().any(on) {
            joined_rows * Self::lookup_cost(relation) * 2.0
        } else {
            relation.total + joined_rows
        };
        let selectivity: f64 = pairs
            .iter()
            .map(|(own, earlier, far)| {
                let widest = self
                    .distinct(relation, own)
                    .max(self.distinct(&self.relations[*earlier], far));
                1.0 / widest.max(1.0)
            })
            .product();
        (cost, (joined_rows * relation.rows * selectivity).max(1.0))
    }

    /// The cheapest left-deep order of every table, by dynamic programming over the sets of
    /// tables joined so far; ties go to the order written first.
    fn cheapest_order(&self) -> Vec<usize> {
        let count = self.relations.len();
        let every = (1usize << count) - 1;
        let mut best: Vec<Option<(f64, f64, Vec<usize>)>> = vec![None; every + 1];
        for at in 0..count {
            best[1 << at] = Some((self.first(at), self.relations[at].rows, vec![at]));
        }
        for placed in 1..=every {
            let Some((cost, rows, order)) = best[placed].clone() else {
                continue;
            };
            for candidate in (0..count).filter(|&candidate| placed & (1 << candidate) == 0) {
                let (step_cost, step_rows) = self.step(placed, rows, candidate);
                let grown = placed | (1 << candidate);
                let total = cost + step_cost;
                let better = match &best[grown] {
                    None => true,
                    Some((known, _, known_order)) => {
                        total < *known || (total == *known && order.len() < known_order.len())
                    }
                };
                if better {
                    let mut longer = order.clone();
                    longer.push(candidate);
                    best[grown] = Some((total, step_rows, longer));
                }
            }
        }
        best[every]
            .take()
            .map_or_else(|| (0..count).collect(), |(_, _, order)| order)
    }
}

/// Orders the tables a `SELECT`'s `FROM` list leads with, joined only by inner and cross joins of
/// plain tables, by cost (D1136, #152): each table's rows from `ANALYZE` times the selectivity of
/// its own filters, from most common values, histograms and extended statistics, then the order
/// whose joins cost least as the join step runs them ([`JoinCosts`]). Outer joins keep their
/// place after the reordered tables, with their `ON`; the inner joins' `ON` conditions move to
/// `WHERE`, where the join step still finds its key equalities. A query whose output order
/// depends on the `FROM` order (`*`), or with a table never analyzed, is left as written.
pub(crate) fn order_inner_joins(reader: &dyn KeyValueRead, select: &mut Select) -> SqlResult<bool> {
    let Some(from) = &select.from else {
        return Ok(false);
    };
    let Some(prefix) = reorderable_prefix(from) else {
        return Ok(false);
    };
    if select
        .items
        .iter()
        .any(|item| matches!(item, SelectItem::Wildcard { qualifier: None, .. }))
    {
        return Ok(false);
    }
    let counts: HashMap<String, u64> = crate::statistics::every_row_count(reader)?;
    let references: Vec<&TableReference> = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|join| &join.table))
        .take(prefix)
        .collect();
    if references.iter().any(|reference| !counts.contains_key(&reference.name.text)) {
        return Ok(false);
    }
    let columns: EveryColumnStatistics = crate::statistics::every_column_statistics(reader)?;
    let extended = crate::extended_statistics::every(reader)?;
    let Some(from) = select.from.take() else {
        return Ok(false);
    };
    let mut conditions = Vec::new();
    if let Some(filter) = select.filter.take() {
        conjuncts(filter, &mut conditions);
    }
    let FromClause { first, joins: written } = from;
    let mut written = written.into_iter();
    let mut relations = vec![first];
    for Join { table, condition, .. } in written.by_ref().take(prefix - 1) {
        if let JoinCondition::On(on) = condition {
            conjuncts(on, &mut conditions);
        }
        relations.push(table);
    }
    let kept: Vec<Join> = written.collect();
    let mut definitions = crate::execute::TableCache::default();
    let relations: Vec<Relation> = relations
        .into_iter()
        .map(|reference| {
            let definition = definitions.table(reader, &reference.name.text)?;
            let label = label_of(&reference);
            let total = counts.get(&reference.name.text).copied().unwrap_or(0) as f64;
            let statistics = columns.get(&reference.name.text);
            let mut equalities: Vec<(String, f64)> = Vec::new();
            let mut values: Vec<(String, String)> = Vec::new();
            let mut others = 1.0;
            let mut pinned: Vec<String> = Vec::new();
            for condition in conditions.iter().filter(|condition| only_on(condition, &label)) {
                if let Some((column, _)) = equality_value(condition) {
                    pinned.push(column.to_owned());
                }
                let share = selectivity(condition, statistics, total);
                match equality_column(condition) {
                    Some(column) => {
                        equalities.push((column.to_owned(), share));
                        if let Some((column, value)) = equality_value(condition) {
                            values.push((column.to_owned(), value));
                        }
                    }
                    None => others *= share,
                }
            }
            let share = match extended.get(&reference.name.text) {
                Some(objects) if equalities.len() > 1 => {
                    let common = (values.len() == equalities.len())
                        .then(|| crate::extended_statistics::mcv_selectivity(objects, &values))
                        .flatten();
                    common.unwrap_or_else(|| crate::extended_statistics::combined_selectivity(objects, &equalities))
                }
                _ => equalities.iter().map(|(_, share)| share).product(),
            } * others;
            let key_columns: Vec<String> = definition
                .as_ref()
                .map(|table| {
                    table
                        .primary_key
                        .iter()
                        .filter_map(|&at| table.columns.get(at).map(|column| column.name.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let index_leads: Vec<String> = definition
                .as_ref()
                .map(|table| {
                    table
                        .indexes
                        .iter()
                        .filter(|index| !index.building && index.is_over_columns())
                        .filter_map(|index| index.columns.first())
                        .filter_map(|&at| table.columns.get(at).map(|column| column.name.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let key_pinned = !key_columns.is_empty() && key_columns.iter().all(|column| pinned.contains(column));
            Ok(Relation {
                reference,
                label,
                rows: (total * share).max(1.0),
                total,
                key_columns,
                index_leads,
                key_pinned,
            })
        })
        .collect::<SqlResult<_>>()?;
    let order = JoinCosts {
        relations: &relations,
        conditions: &conditions,
        columns: &columns,
    }
    .cheapest_order();
    let mut slots: Vec<Option<Relation>> = relations.into_iter().map(Some).collect();
    let mut ordered = order.iter().filter_map(|&index| slots[index].take().map(|relation| relation.reference));
    let Some(first) = ordered.next() else {
        return Ok(false);
    };
    let joins = ordered
        .map(|table| Join {
            kind: JoinKind::Cross,
            table,
            condition: JoinCondition::Always,
            lateral_keys: None,
        })
        .chain(kept)
        .collect();
    select.from = Some(FromClause { first, joins });
    select.filter = match conditions.len() {
        0 => None,
        1 => conditions.pop(),
        _ => Some(Expr {
            position: conditions[0].position,
            kind: ExprKind::And(conditions),
        }),
    };
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{equality_selectivity, range_selectivity};
    use crate::column_statistics::ColumnStatistics;

    fn statistics() -> ColumnStatistics {
        ColumnStatistics {
            column: "amount".into(),
            null_fraction: 0.0,
            average_width: 4,
            distinct: 100.0,
            most_common_values: vec!["7".into()],
            most_common_frequencies: vec![0.5],
            histogram_bounds: vec!["0".into(), "10".into(), "20".into(), "30".into(), "40".into()],
            correlation: None,
            elements: Default::default(),
        }
    }

    #[test]
    fn common_values_use_their_frequency_and_others_share_the_rest() {
        let column = statistics();
        assert!((equality_selectivity(&column, 1000.0, "7") - 0.5).abs() < 1e-9);
        assert!((equality_selectivity(&column, 1000.0, "8") - 0.5 / 99.0).abs() < 1e-9);
    }

    #[test]
    fn ranges_read_the_histogram_buckets() {
        let column = statistics();
        assert!((range_selectivity(&column, "20", true).unwrap() - 0.5).abs() < 1e-9);
        assert!((range_selectivity(&column, "35", false).unwrap() - 0.125).abs() < 1e-9);
        assert_eq!(range_selectivity(&column, "-5", true), Some(0.0));
    }
}
