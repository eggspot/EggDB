use crate::ast::{
    CommonTable, Expr, ExprKind, GeneratedTable, Literal, Query, Select, SetExpr, SetOperator,
    Statement, TableReference,
};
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

/// Whether `select` reads the rows a function, a `VALUES` list or the engine itself makes, which
/// PostgreSQL's plans show.
fn reads_generated_tables(select: &Select) -> bool {
    crate::constraints::current_dialect() == crate::Dialect::PostgreSql
        && !crate::set_returning::select_needs_expansion(select)
        && select.from.as_ref().is_some_and(|from| {
            std::iter::once(&from.first)
                .chain(from.joins.iter().map(|join| &join.table))
                .any(|table| table.generated.is_some())
        })
}

fn label_of(table: &TableReference) -> String {
    table
        .alias
        .clone()
        .unwrap_or_else(|| table.name.text.clone())
}

fn generated_scan(generated: &GeneratedTable, label: &str) -> String {
    match generated {
        GeneratedTable::Values(list) if list.rows.len() == 1 => "Result".to_owned(),
        GeneratedTable::Values(_) => super::VALUES_SCAN.to_owned(),
        GeneratedTable::Function(function) => {
            super::scan_text("Function Scan", &function.name, label)
        }
        GeneratedTable::Catalog(relation) => super::scan_text("Seq Scan", relation.name(), label),
        GeneratedTable::Variable(variable) => {
            match crate::with_statement::common_table_of(variable) {
                Some(name) => super::scan_text("CTE Scan", name, label),
                None => super::scan_text("Named Tuplestore Scan", variable, label),
            }
        }
        GeneratedTable::Sequence(name) | GeneratedTable::SystemColumns(name) => {
            super::scan_text("Seq Scan", crate::schemas::base_name(name), label)
        }
        GeneratedTable::SystemColumnsAt(name, _) => {
            super::scan_text("Tid Scan", crate::schemas::base_name(name), label)
        }
        GeneratedTable::Expansion(_) => "ProjectSet".to_owned(),
    }
}

pub(super) fn names_common_table(select: &Select, ctes: &[CommonTable]) -> bool {
    select.from.as_ref().is_some_and(|from| {
        std::iter::once(&from.first)
            .chain(from.joins.iter().map(|join| &join.table))
            .any(|table| {
                table.derived.is_none() && ctes.iter().any(|cte| cte.name.text == table.name.text)
            })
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
        Statement::Select(select)
            if reads_generated_tables(select)
                || (reads_derived_tables(select)
                    && crate::execute::union_branches(select).is_none()) =>
        {
            explain_select(reader, tables, select, &[], None).map(Some)
        }
        _ => Ok(None),
    }
}

fn literal_count(expr: &Expr) -> Option<u64> {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(number)) => u64::try_from(*number).ok(),
        ExprKind::Constant { value, .. } => value
            .as_integer()
            .and_then(|number| u64::try_from(number).ok()),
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

fn recursive_plan(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    cte: &CommonTable,
    earlier: &[CommonTable],
) -> SqlResult<ExplainedQuery> {
    let SetExpr::Operation(operation) = &cte.query.body else {
        return Err(not_supported("a recursive WITH table that is not a UNION"));
    };
    if operation.operator != SetOperator::Union {
        return Err(not_supported("a recursive WITH table that is not a UNION"));
    }
    let mut in_scope = earlier.to_vec();
    let non_recursive = match &operation.left {
        SetExpr::Select(select) => explain_select(reader, tables, select, &in_scope, None)?,
        SetExpr::Query(query) => explain_query(reader, tables, query, &in_scope)?,
        SetExpr::Operation(_) => {
            return Err(not_supported(
                "a recursive WITH table whose first part is a set operation",
            ));
        }
    };
    in_scope.push(cte.clone());
    let SetExpr::Select(recursive) = &operation.right else {
        return Err(not_supported(
            "a recursive WITH table whose recursive part is not a SELECT",
        ));
    };
    let recursive = explain_select(reader, tables, recursive, &in_scope, Some(&cte.name.text))?;
    let mut plan = ExplainedQuery::default();
    plan.recursive_union = Some(Box::new((non_recursive, recursive)));
    Ok(plan)
}

/// The plan of `query`, which may name the WITH tables of `outer`.
pub(super) fn explain_query(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    query: &Query,
    outer: &[CommonTable],
) -> SqlResult<ExplainedQuery> {
    let mut ctes: Vec<CommonTable> = outer.to_vec();
    let mut cte_plans = Vec::with_capacity(query.with.len());
    for cte in &query.with {
        let plan =
            if query.recursive && crate::subquery::references_table(&cte.query, &cte.name.text) {
                recursive_plan(reader, tables, cte, &ctes)?
            } else {
                explain_query(reader, tables, &cte.query, &ctes)?
            };
        cte_plans.push((cte.name.text.clone(), plan));
        ctes.push(cte.clone());
    }
    let mut explained = match &query.body {
        SetExpr::Select(select) => explain_select(reader, tables, select, &ctes, None)?,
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

fn set_operation(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    body: &SetExpr,
    ctes: &[CommonTable],
) -> SqlResult<SetOperationPlan> {
    let SetExpr::Operation(operation) = body else {
        return Err(not_supported("this set operation"));
    };
    let mut leaves = Vec::new();
    branches(body, operation.operator, operation.all, &mut leaves);
    let mut planned = Vec::with_capacity(leaves.len());
    for leaf in leaves {
        planned.push(match leaf {
            SetExpr::Select(select) => explain_select(reader, tables, select, ctes, None)?,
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

fn with_prepared_names(original: &Select, prepared: &Select) -> Select {
    let mut renamed = original.clone();
    if let (Some(from), Some(prepared_from)) = (&mut renamed.from, &prepared.from) {
        let prepared_tables = std::iter::once(&prepared_from.first)
            .chain(prepared_from.joins.iter().map(|join| &join.table));
        let tables = std::iter::once(&mut from.first)
            .chain(from.joins.iter_mut().map(|join| &mut join.table));
        for (table, prepared_table) in tables.zip(prepared_tables) {
            if table.alias.is_none() {
                table.alias = prepared_table
                    .alias
                    .clone()
                    .or_else(|| Some(table.name.text.clone()));
            }
            table.name.text = prepared_table.name.text.clone();
            table.derived = None;
            table.generated = None;
        }
    }
    renamed
}

fn explain_select(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
    ctes: &[CommonTable],
    worktable: Option<&str>,
) -> SqlResult<ExplainedQuery> {
    let nested = reads_derived_tables(select)
        || reads_generated_tables(select)
        || names_common_table(select, ctes);
    if !nested {
        return if crate::subquery::needs_preparation(select) {
            crate::subquery::explained_with(ctes, || {
                super::explain_subplans(reader, tables, select)
            })
        } else {
            crate::execute::explain_select(reader, tables, select)
        };
    }
    let with_subqueries =
        crate::subquery::select_expressions(select).any(crate::subquery::mentions_subquery);
    let mut scoped = with_scope(&Query::of_select(select.clone(), 0), ctes);
    scoped.recursive = worktable.is_some();
    let mut explained = crate::subquery::explain_prepared_query(
        reader,
        tables,
        &scoped,
        &mut |reader, tables, prepared| {
            if with_subqueries {
                let named = with_prepared_names(select, prepared);
                crate::subquery::explained_with(ctes, || {
                    super::explain_subplans(reader, tables, &named)
                })
            } else {
                crate::execute::explain_select(reader, tables, prepared)
            }
        },
    )?;
    let Some(from) = &select.from else {
        return Ok(explained);
    };
    for table in std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table)) {
        if let Some(generated) = &table.generated {
            let label = label_of(table);
            let scan = generated_scan(generated, &label);
            explained.generated_scans.push((label, scan));
            continue;
        }
        match &table.derived {
            Some(derived) => {
                let label = crate::join_groups::shown_label(
                    table.alias.as_deref().unwrap_or("unnamed_subquery"),
                )
                .to_owned();
                let plan = explain_query(reader, tables, &derived.query, ctes)?;
                explained.derived_plans.push((label, plan));
            }
            None => {
                let label = label_of(table);
                if worktable == Some(table.name.text.as_str()) {
                    explained
                        .worktable_scans
                        .push((label, table.name.text.clone()));
                } else if ctes.iter().any(|cte| cte.name.text == table.name.text) {
                    explained.cte_scans.push((label, table.name.text.clone()));
                }
            }
        }
    }
    Ok(explained)
}
