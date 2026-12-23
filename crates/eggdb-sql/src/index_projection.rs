//! A table as the planner sees it when an index is partial or keeps expressions: each indexed
//! expression stands as one more column, and an index whose predicate the query doesn't imply is
//! left out.

use crate::ast::{Expr, ExprKind};
use crate::encoding::{IndexDefinition, TableDefinition};
use crate::eval::{Scope, Source};
use crate::index_expressions::{Computed, IndexExpression, without_places};

pub(crate) struct Projection<'s> {
    pub(crate) table: TableDefinition,
    label: &'s str,
    filter: Option<Expr>,
}

fn has_computed_index(table: &TableDefinition) -> bool {
    !table.indexes.iter().all(IndexDefinition::is_over_columns)
}

fn distinct_expressions(table: &TableDefinition) -> Vec<(&Expr, &IndexExpression)> {
    let mut found: Vec<(&Expr, &IndexExpression)> = Vec::new();
    for expression in table.indexes.iter().flat_map(|index| index.computed.expressions.iter().flatten()) {
        if let Ok(parsed) = expression.parsed()
            && !found.iter().any(|(known, _)| *known == parsed)
        {
            found.push((parsed, expression));
        }
    }
    found
}

fn stand_in_name(number: usize) -> String {
    format!("*index_expression_{number}*")
}

/// `expr` with every column named as `table` names it, so it can be compared with an index's
/// expressions. `None` when it names a column of something else.
fn in_table_terms(expr: &Expr, table: &TableDefinition, scope: Scope<'_>) -> Option<Expr> {
    fn renamed(expr: &mut Expr, table: &TableDefinition, scope: Scope<'_>) -> bool {
        if let ExprKind::Column { qualifier, name } = &mut expr.kind {
            let Some(column) = scope
                .column(qualifier.as_deref(), name, 0)
                .ok()
                .and_then(|column| table.columns.get(column))
            else {
                return false;
            };
            name.clone_from(&column.name);
        }
        crate::eval::children_mut(expr)
            .into_iter()
            .all(|child| renamed(child, table, scope))
    }
    let mut expr = expr.clone();
    crate::stored_expressions::name_calls_as_stored(&mut expr);
    renamed(&mut expr, table, scope).then(|| without_places(expr))
}

fn put_stand_ins(expr: &mut Expr, expressions: &[Expr]) {
    if let Some(number) = expressions.iter().position(|known| known == expr) {
        expr.kind = ExprKind::Column {
            qualifier: None,
            name: stand_in_name(number),
        };
        return;
    }
    for child in crate::eval::children_mut(expr) {
        put_stand_ins(child, expressions);
    }
}

fn is_this_table(table: &TableDefinition, scope: Scope<'_>) -> bool {
    matches!(scope, Scope::One(source) if source.offset == 0 && source.table.id == table.id && source.table.columns.len() == table.columns.len())
}

impl<'s> Projection<'s> {
    /// The projection a plan of `table` needs; `None` when its indexes are all over plain columns.
    pub(crate) fn of(table: &TableDefinition, scope: Scope<'s>, filter: Option<&Expr>) -> Option<Self> {
        if !has_computed_index(table) || !is_this_table(table, scope) {
            return None;
        }
        let Scope::One(source) = scope else {
            return None;
        };
        let expressions = distinct_expressions(table);
        let known: Vec<Expr> = expressions.iter().map(|(parsed, _)| (*parsed).clone()).collect();
        let mut projected = table.clone();
        for (number, (_, expression)) in expressions.iter().enumerate() {
            let mut column = expression.column.clone();
            column.name = stand_in_name(number);
            projected.columns.push(column);
        }
        let asked = filter.and_then(|filter| in_table_terms(filter, table, scope));
        for (index, projected) in table.indexes.iter().zip(&mut projected.indexes) {
            let kept = match &index.computed.predicate {
                Some(predicate) => predicate.parsed().is_ok_and(|predicate| {
                    asked.as_ref().is_some_and(|asked| {
                        crate::plan::implies(asked, predicate, table, crate::partitions::table_scope(table))
                    })
                }),
                None => true,
            };
            projected.building |= !kept || index.is_exclusion();
            for (position, column) in projected.columns.iter_mut().enumerate() {
                let Some(expression) = index.expression_at(position) else {
                    continue;
                };
                match expression.parsed().ok().and_then(|parsed| known.iter().position(|known| known == parsed)) {
                    Some(number) => *column = table.columns.len() + number,
                    None => projected.building = true,
                }
            }
            projected.computed = Computed::default();
        }
        let filter = match (asked, filter) {
            (Some(mut asked), _) => {
                put_stand_ins(&mut asked, &known);
                Some(asked)
            }
            (None, filter) => filter.cloned(),
        };
        Some(Self {
            table: projected,
            label: source.label,
            filter,
        })
    }

    pub(crate) fn scope(&self) -> Scope<'_> {
        Scope::One(Source {
            table: &self.table,
            label: self.label,
            offset: 0,
        })
    }

    pub(crate) fn filter(&self) -> Option<&Expr> {
        self.filter.as_ref()
    }
}

/// The number a plan of `table` gives to the indexed expression `expr`, past those of its columns.
pub(crate) fn column_for(table: &TableDefinition, scope: Scope<'_>, expr: &Expr) -> Option<usize> {
    if !has_computed_index(table) || !is_this_table(table, scope) {
        return None;
    }
    let expr = in_table_terms(expr, table, scope)?;
    let number = distinct_expressions(table).iter().position(|(known, _)| **known == expr)?;
    Some(table.columns.len() + number)
}

/// How a plan's condition on `column` is shown: a column's name, or an indexed expression's text.
pub(crate) fn condition_name(table: &TableDefinition, column: usize) -> String {
    if let Some(found) = table.columns.get(column) {
        return found.name.clone();
    }
    column
        .checked_sub(table.columns.len())
        .and_then(|number| distinct_expressions(table).get(number).map(|(_, expression)| expression.text.clone()))
        .unwrap_or_else(|| "<expr>".to_owned())
}
