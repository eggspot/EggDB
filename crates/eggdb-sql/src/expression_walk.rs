use crate::ast::{Expr, ExprKind, FromClause, JoinCondition, Query, Select, SelectItem, SetExpr};
use crate::eval::{children, children_mut};

/// Replaces every part of `expr` for which `replacement` gives an expression, in its subqueries
/// too. A replaced part is not looked into again.
pub(crate) fn replace(expr: &mut Expr, replacement: &mut dyn FnMut(&Expr) -> Option<Expr>) {
    if let Some(replaced) = replacement(expr) {
        *expr = replaced;
        return;
    }
    if let ExprKind::Subquery(subquery) = &mut expr.kind {
        replace_in_query(&mut subquery.query, replacement);
    }
    for child in children_mut(expr) {
        replace(child, replacement);
    }
}

/// [`replace`] in every expression of `query`.
pub(crate) fn replace_in_query(
    query: &mut Query,
    replacement: &mut dyn FnMut(&Expr) -> Option<Expr>,
) {
    for table in &mut query.with {
        replace_in_query(&mut table.query, replacement);
    }
    replace_in_body(&mut query.body, replacement);
    let rest = query
        .order_by
        .iter_mut()
        .map(|item| &mut item.expr)
        .chain(query.limit.iter_mut())
        .chain(query.offset.iter_mut());
    for expr in rest {
        replace(expr, replacement);
    }
}

fn replace_in_body(body: &mut SetExpr, replacement: &mut dyn FnMut(&Expr) -> Option<Expr>) {
    match body {
        SetExpr::Select(select) => replace_in_select(select, replacement),
        SetExpr::Operation(operation) => {
            replace_in_body(&mut operation.left, replacement);
            replace_in_body(&mut operation.right, replacement);
        }
        SetExpr::Query(query) => replace_in_query(query, replacement),
    }
}

/// [`replace`] in the subqueries, functions and join conditions of `from`.
pub(crate) fn replace_in_from(
    from: &mut FromClause,
    replacement: &mut dyn FnMut(&Expr) -> Option<Expr>,
) {
    let references =
        std::iter::once(&mut from.first).chain(from.joins.iter_mut().map(|join| &mut join.table));
    for reference in references {
        if let Some(derived) = &mut reference.derived {
            replace_in_query(&mut derived.query, replacement);
        }
        if let Some(generated) = &mut reference.generated {
            for expr in crate::set_returning::expressions_mut(generated) {
                replace(expr, replacement);
            }
        }
    }
    for join in &mut from.joins {
        if let JoinCondition::On(on) = &mut join.condition {
            replace(on, replacement);
        }
    }
}

pub(crate) fn replace_in_select(
    select: &mut Select,
    replacement: &mut dyn FnMut(&Expr) -> Option<Expr>,
) {
    if let Some(from) = &mut select.from {
        replace_in_from(from, replacement);
    }
    for item in &mut select.items {
        if let SelectItem::Expr { expr, .. } = item {
            replace(expr, replacement);
        }
    }
    let rest = select
        .filter
        .iter_mut()
        .chain(select.group_by.iter_mut())
        .chain(select.having.iter_mut())
        .chain(select.distinct_on.iter_mut())
        .chain(select.order_by.iter_mut().map(|item| &mut item.expr))
        .chain(select.limit.iter_mut())
        .chain(select.offset.iter_mut());
    for expr in rest {
        replace(expr, replacement);
    }
}

/// Calls `seen` with `expr` and every part of it, its subqueries included.
pub(crate) fn visit(expr: &Expr, seen: &mut dyn FnMut(&Expr)) {
    seen(expr);
    if let ExprKind::Subquery(subquery) = &expr.kind {
        visit_query(&subquery.query, seen);
    }
    for child in children(expr) {
        visit(child, seen);
    }
}

/// Calls `seen` with every expression of `query`, those of its subqueries included.
pub(crate) fn visit_query(query: &Query, seen: &mut dyn FnMut(&Expr)) {
    for table in &query.with {
        visit_query(&table.query, seen);
    }
    visit_body(&query.body, seen);
    let rest = query
        .order_by
        .iter()
        .map(|item| &item.expr)
        .chain(&query.limit)
        .chain(&query.offset);
    for expr in rest {
        visit(expr, seen);
    }
}

fn visit_body(body: &SetExpr, seen: &mut dyn FnMut(&Expr)) {
    match body {
        SetExpr::Select(select) => {
            if let Some(from) = &select.from {
                visit_from(from, seen);
            }
            crate::subquery::select_expressions(select).for_each(|expr| visit(expr, seen));
        }
        SetExpr::Operation(operation) => {
            visit_body(&operation.left, seen);
            visit_body(&operation.right, seen);
        }
        SetExpr::Query(query) => visit_query(query, seen),
    }
}

fn visit_from(from: &FromClause, seen: &mut dyn FnMut(&Expr)) {
    for reference in std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table)) {
        if let Some(derived) = &reference.derived {
            visit_query(&derived.query, seen);
        }
    }
}
