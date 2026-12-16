use crate::ast::{CommonTable, Expr, ExprKind, Literal, Query, Select, SetExpr, SetOperator, Statement};
use crate::error::{SqlError, SqlResult};
use crate::execute::{ExplainedQuery, TableCache};
use crate::store::KeyValueRead;

/// A set operation in a plan: its operator and its branches, a chain of the same operator
/// flattened into one list as PostgreSQL's `Append` holds it.
pub(crate) struct SetOperationPlan {
    pub(crate) operator: SetOperator,
    pub(crate) all: bool,
    pub(crate) branches: Vec<ExplainedQuery>,
}

fn not_supported(what: &str) -> SqlError {
    SqlError::not_supported(format!("EXPLAIN of {what}"))
}

fn reads_derived_tables(select: &Select) -> bool {
    select.from.as_ref().is_some_and(|from| {
        std::iter::once(&from.first)
            .chain(from.joins.iter().map(|join| &join.table))
            .any(|table| table.derived.is_some())
    })
}

fn names_common_table(select: &Select, ctes: &[CommonTable]) -> bool {
    select.from.as_ref().is_some_and(|from| {
        std::iter::once(&from.first)
            .chain(from.joins.iter().map(|join| &join.table))
            .any(|table| table.derived.is_none() && ctes.iter().any(|cte| cte.name.text == table.name.text))
    })
}

/// The plan of `statement` when it reads derived tables, common tables or set operations,
/// which the planner's own EXPLAIN does not cover; `None` for every other statement.
pub(crate) fn explain_statement(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &Statement,
) -> SqlResult<Option<ExplainedQuery>> {
    match statement {
        Statement::Query(query) => explain_query(reader, tables, query, &[]).map(Some),
        Statement::Select(select) if reads_derived_tables(select) && crate::execute::union_branches(select).is_none() => {
            explain_select(reader, tables, select, &[]).map(Some)
        }
        _ => Ok(None),
    }
}

fn literal_count(expr: &Expr) -> Option<u64> {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(number)) => u64::try_from(*number).ok(),
        ExprKind::Constant { value, .. } => value.as_integer().and_then(|number| u64::try_from(number).ok()),
        _ => None,
    }
}

fn with_scope(query: &Query, ctes: &[CommonTable]) -> Query {
    let mut scoped = query.clone();
    let mut with = ctes.to_vec();
    with.append(&mut scoped.with);
    scoped.with = with;
    scoped
}

fn explain_query(reader: &dyn KeyValueRead, tables: &mut TableCache, query: &Query, outer: &[CommonTable]) -> SqlResult<ExplainedQuery> {
    if query.recursive {
        return Err(not_supported("WITH RECURSIVE"));
    }
    let mut ctes: Vec<CommonTable> = outer.to_vec();
    let mut cte_plans = Vec::with_capacity(query.with.len());
    for cte in &query.with {
        let plan = explain_query(reader, tables, &cte.query, &ctes)?;
        cte_plans.push((cte.name.text.clone(), plan));
        ctes.push(cte.clone());
    }
    let mut explained = match &query.body {
        SetExpr::Select(select) => explain_select(reader, tables, select, &ctes)?,
        SetExpr::Query(inner) => explain_query(reader, tables, inner, &ctes)?,
        SetExpr::Operation(_) => {
            let mut plan = ExplainedQuery::default();
            plan.set_operation = Some(Box::new(set_operation(reader, tables, &query.body, &ctes)?));
            plan
        }
    };
    explained.ctes.extend(cte_plans);
    if !query.order_by.is_empty() {
        explained.sorted = true;
        explained.order_by = query.order_by.clone();
    }
    if query.limit.is_some() || query.offset.is_some() {
        explained.limited = true;
        explained.row_limit = query.limit.as_ref().and_then(literal_count);
        explained.row_offset = query.offset.as_ref().and_then(literal_count).unwrap_or(0);
    }
    Ok(explained)
}

fn branches<'q>(body: &'q SetExpr, operator: SetOperator, all: bool, out: &mut Vec<&'q SetExpr>) {
    match body {
        SetExpr::Operation(operation) if operation.operator == operator && operation.all == all => {
            branches(&operation.left, operator, all, out);
            branches(&operation.right, operator, all, out);
        }
        other => out.push(other),
    }
}

fn set_operation(reader: &dyn KeyValueRead, tables: &mut TableCache, body: &SetExpr, ctes: &[CommonTable]) -> SqlResult<SetOperationPlan> {
    let SetExpr::Operation(operation) = body else {
        return Err(not_supported("this set operation"));
    };
    let mut leaves = Vec::new();
    branches(body, operation.operator, operation.all, &mut leaves);
    let mut planned = Vec::with_capacity(leaves.len());
    for leaf in leaves {
        planned.push(match leaf {
            SetExpr::Select(select) => explain_select(reader, tables, select, ctes)?,
            SetExpr::Query(query) => explain_query(reader, tables, query, ctes)?,
            nested @ SetExpr::Operation(_) => {
                let mut plan = ExplainedQuery::default();
                plan.set_operation = Some(Box::new(set_operation(reader, tables, nested, ctes)?));
                plan
            }
        });
    }
    Ok(SetOperationPlan {
        operator: operation.operator,
        all: operation.all,
        branches: planned,
    })
}

fn explain_select(reader: &dyn KeyValueRead, tables: &mut TableCache, select: &Select, ctes: &[CommonTable]) -> SqlResult<ExplainedQuery> {
    let nested = reads_derived_tables(select) || names_common_table(select, ctes);
    if !nested {
        return if crate::subquery::needs_preparation(select) {
            super::explain_subplans(reader, tables, select)
        } else {
            crate::execute::explain_select(reader, tables, select)
        };
    }
    if crate::subquery::select_expressions(select).any(crate::subquery::mentions_subquery) {
        return Err(not_supported("a subquery in an expression of a query that reads derived tables or WITH tables"));
    }
    let scoped = with_scope(&Query::of_select(select.clone(), 0), ctes);
    let mut explained = crate::subquery::explain_prepared_query(reader, tables, &scoped, &mut |reader, tables, rewritten| {
        crate::execute::explain_select(reader, tables, rewritten)
    })?;
    let Some(from) = &select.from else {
        return Ok(explained);
    };
    for table in std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table)) {
        match &table.derived {
            Some(derived) => {
                let label = table.alias.clone().unwrap_or_else(|| "unnamed_subquery".to_owned());
                let plan = explain_query(reader, tables, &derived.query, ctes)?;
                explained.derived_plans.push((label, plan));
            }
            None => {
                if ctes.iter().any(|cte| cte.name.text == table.name.text) {
                    let label = table.alias.clone().unwrap_or_else(|| table.name.text.clone());
                    explained.cte_scans.push((label, table.name.text.clone()));
                }
            }
        }
    }
    Ok(explained)
}
