mod estimates;
mod expression_text;
mod mysql_json;
mod mysql_tree;
mod nested;
mod oracle_plan;
mod postgres_formats;
#[cfg(test)]
mod session_tests;
mod showplan;
mod subplans;
mod writes;

pub(crate) use nested::SetOperationPlan;
pub(crate) use oracle_plan::{
    DisplayedRow, MOST_DISPLAYED_ROWS, PLAN_DISPLAY_FUNCTION, PLAN_TABLE, PlanRow,
    create_plan_table, display_lines, display_result, insert_plan_row, missing_plan_lines,
    plan_rows, written_plan_table,
};
pub(crate) use showplan::{showplan_all, showplan_text};
pub(crate) use subplans::{Subplan, explain_subplans};
pub(crate) use writes::Modification;

use crate::ast::{
    ExplainStyle, Expr, ExprKind, JoinedTables, Select, SelectItem, Statement, TableReference,
    Update,
};
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::SqlResult;
use crate::execute::{self, ExplainedQuery, ExplainedSource, TableCache};
use crate::join::JoinMethod;
use crate::name_resolution::Binding;
use crate::plan::{KeyChoice, Use};
use crate::session::{OutputColumn, QueryResult};
use crate::step_times::{MeasuredSelect, MeasuredSubplan, RowTimes};
use crate::store::{KeyValueRead, PageLookups};
use crate::types::{SqlType, Value};
use estimates::TableRows;
use expression_text::{ExpressionText, Spelling};
use std::time::Duration;

const MYSQL_COLUMNS: [&str; 12] = [
    "id",
    "select_type",
    "table",
    "partitions",
    "type",
    "possible_keys",
    "key",
    "key_len",
    "ref",
    "rows",
    "filtered",
    "Extra",
];

pub(crate) fn columns(style: ExplainStyle, dialect: Dialect) -> Vec<OutputColumn> {
    let text = |name: &str| OutputColumn {
        name: name.to_owned(),
        sql_type: Some(SqlType::Text),
    };
    let number = |name: &str| OutputColumn {
        name: name.to_owned(),
        sql_type: Some(SqlType::BigInt),
    };
    match (style, dialect) {
        (ExplainStyle::Tree | ExplainStyle::Json, _) => vec![text("EXPLAIN")],
        (ExplainStyle::PostgresJson, _) => vec![OutputColumn {
            name: "QUERY PLAN".to_owned(),
            sql_type: Some(SqlType::Json),
        }],
        (ExplainStyle::PostgresYaml | ExplainStyle::PostgresXml, _) => vec![text("QUERY PLAN")],
        (ExplainStyle::Plan, Dialect::Sqlite) => vec![
            number("addr"),
            text("opcode"),
            number("p1"),
            number("p2"),
            number("p3"),
            text("p4"),
            number("p5"),
            text("comment"),
        ],
        (ExplainStyle::QueryPlan, _) => vec![
            number("id"),
            number("parent"),
            number("notused"),
            text("detail"),
        ],
        (ExplainStyle::Plan, Dialect::MySql) => MYSQL_COLUMNS
            .iter()
            .map(|&name| {
                if name == "id" {
                    number(name)
                } else {
                    text(name)
                }
            })
            .collect(),
        (ExplainStyle::Plan, _) => vec![text("QUERY PLAN")],
    }
}

pub(crate) fn shows_subplans(style: ExplainStyle, dialect: Dialect) -> bool {
    match style {
        ExplainStyle::Tree
        | ExplainStyle::PostgresJson
        | ExplainStyle::PostgresYaml
        | ExplainStyle::PostgresXml => true,
        ExplainStyle::Plan => matches!(
            dialect,
            Dialect::PostgreSql | Dialect::Sqlite | Dialect::MySql
        ),
        ExplainStyle::QueryPlan => true,
        ExplainStyle::Json => false,
    }
}

const MOST_AGGREGATE_DEPTH: usize = 32;
const VALUES_SCAN: &str = "Values Scan on \"*VALUES*\"";

/// What `EXPLAIN` knows of a `SELECT`'s aggregation: whether it has groups (`GROUP BY` or
/// grouping sets), the aggregate calls of its select list, `HAVING` and `ORDER BY`, and its
/// `HAVING` condition.
pub(crate) struct ExplainedGrouping {
    pub(crate) keyed: bool,
    pub(crate) aggregates: Vec<Expr>,
    pub(crate) having: Option<Expr>,
}

fn collect_aggregates<'e>(expr: &'e Expr, depth: usize, out: &mut Vec<&'e Expr>) {
    if depth > MOST_AGGREGATE_DEPTH {
        return;
    }
    match &expr.kind {
        ExprKind::Aggregate { .. } => out.push(expr),
        ExprKind::Subquery(_) => {}
        _ => {
            for child in crate::eval::children(expr) {
                collect_aggregates(child, depth + 1, out);
            }
        }
    }
}

impl ExplainedGrouping {
    pub(crate) fn of(select: &Select) -> Self {
        let mut aggregates = Vec::new();
        let expressions = select
            .items
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr { expr, .. } => Some(expr),
                SelectItem::Wildcard { .. } => None,
            })
            .chain(select.having.iter())
            .chain(select.order_by.iter().map(|item| &item.expr));
        for expr in expressions {
            collect_aggregates(expr, 0, &mut aggregates);
        }
        Self {
            keyed: !select.group_by.is_empty() || select.grouping_sets.is_some(),
            aggregates: aggregates.into_iter().cloned().collect(),
            having: select.having.clone(),
        }
    }
}

/// The table an `UPDATE` or `DELETE` writes, as MySQL's plans name it: the positions of the
/// written tables among the plan's sources, and whether the statement joins other tables.
pub(crate) struct PlannedWrite {
    pub(crate) statement: PlannedStatement,
    pub(crate) targets: Vec<usize>,
    pub(crate) joined: bool,
}

/// A statement planned for `EXPLAIN`: the planner's steps, the tables an `UPDATE` or `DELETE`
/// writes in MySQL's dialect, and the row counts MySQL's tree and JSON forms
/// estimate from.
pub(crate) struct Planned {
    pub(crate) query: ExplainedQuery,
    pub(crate) write: Option<PlannedWrite>,
    pub(crate) table_rows: TableRows,
    pub(crate) costs: bool,
}

impl Planned {
    /// Estimates the plan's costs for `EXPLAIN (COSTS)`, from the tables' row counts.
    pub(crate) fn add_costs(&mut self, reader: &dyn KeyValueRead) -> SqlResult<()> {
        self.table_rows = TableRows::read(reader, &self.query)?;
        self.costs = true;
        Ok(())
    }

    pub(crate) fn cost_rows(&self) -> Option<&TableRows> {
        self.costs.then_some(&self.table_rows)
    }
}

fn explained(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &Statement,
    with_subplans: bool,
) -> SqlResult<ExplainedQuery> {
    if with_subplans && let Some(query) = nested::explain_statement(reader, tables, statement)? {
        return Ok(query);
    }
    if with_subplans {
        execute::explain_with_subplans(reader, tables, statement)
    } else {
        execute::explain(reader, tables, statement)
    }
}

fn joined_write_plan(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &TableReference,
    joined: &JoinedTables,
    filter: Option<&Expr>,
    with_subplans: bool,
) -> SqlResult<ExplainedQuery> {
    let select = crate::joined_dml::every_column_select(
        crate::joined_dml::full_from(target, joined),
        vec![SelectItem::Wildcard {
            qualifier: None,
            position: target.name.position,
        }],
        filter.cloned(),
    );
    explained(reader, tables, &Statement::Select(select), with_subplans)
}

fn update_targets(update: &Update, joined: &JoinedTables) -> Vec<usize> {
    let main = joined.target_at.unwrap_or(0);
    let mut targets = Vec::new();
    for at in 0..update.assignments.len() {
        let target = match joined.assigned_at.get(at).copied().flatten() {
            Some(listed_at) => crate::joined_dml::from_position(joined, listed_at),
            None => main,
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    if targets.is_empty() {
        targets.push(main);
    }
    targets
}

fn delete_targets(joined: &JoinedTables) -> Vec<usize> {
    let mut targets = vec![joined.target_at.unwrap_or(0)];
    for &listed_at in &joined.more_targets_at {
        let target = crate::joined_dml::from_position(joined, listed_at);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

/// Plans `statement`, which `binding` has bound (or, for a `WITH` that changes rows, will bind
/// part by part), for `EXPLAIN` in `style`: with subplans where the style draws them, a MySQL
/// multi-table `UPDATE` or `DELETE` as the join it reads, and the tables' row counts
/// when MySQL's tree or JSON form will print estimates.
pub(crate) fn plan(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    binding: &Binding<'_>,
    statement: &Statement,
    style: ExplainStyle,
    dialect: Dialect,
) -> SqlResult<Planned> {
    let _explaining = crate::plan::enter_explaining();
    let with_subplans = shows_subplans(style, dialect);
    let mysql = dialect == Dialect::MySql;
    let postgresql_text = dialect == Dialect::PostgreSql
        && matches!(
            style,
            ExplainStyle::Plan
                | ExplainStyle::PostgresJson
                | ExplainStyle::PostgresYaml
                | ExplainStyle::PostgresXml
        );
    let (query, write) = match statement {
        _ if postgresql_text => (
            writes::explain_statement(reader, tables, binding, statement)?,
            None,
        ),
        Statement::Update(update) if mysql => {
            let (query, targets, joined) = match &update.from {
                Some(joined) => (
                    joined_write_plan(
                        reader,
                        tables,
                        &update.table,
                        joined,
                        update.filter.as_ref(),
                        with_subplans,
                    )?,
                    update_targets(update, joined),
                    true,
                ),
                None => (execute::explain(reader, tables, statement)?, vec![0], false),
            };
            let write = PlannedWrite {
                statement: PlannedStatement::Update,
                targets,
                joined,
            };
            (query, Some(write))
        }
        Statement::Delete(delete) if mysql => {
            let (query, targets, joined) = match &delete.using {
                Some(joined) => (
                    joined_write_plan(
                        reader,
                        tables,
                        &delete.table,
                        joined,
                        delete.filter.as_ref(),
                        with_subplans,
                    )?,
                    delete_targets(joined),
                    true,
                ),
                None => (execute::explain(reader, tables, statement)?, vec![0], false),
            };
            let write = PlannedWrite {
                statement: PlannedStatement::Delete,
                targets,
                joined,
            };
            (query, Some(write))
        }
        _ => (explained(reader, tables, statement, with_subplans)?, None),
    };
    let table_rows = if mysql && matches!(style, ExplainStyle::Tree | ExplainStyle::Json) {
        TableRows::read(reader, &query)?
    } else {
        TableRows::default()
    };
    Ok(Planned {
        query,
        write,
        table_rows,
        costs: false,
    })
}

pub(crate) fn render(planned: &Planned, style: ExplainStyle, dialect: Dialect) -> QueryResult {
    let query = &planned.query;
    let rows = match (style, dialect) {
        (ExplainStyle::Tree, _) => vec![vec![Value::Text(mysql_tree::tree_text(planned, None))]],
        (ExplainStyle::Json, _) => vec![vec![Value::Text(mysql_json::json_text(planned))]],
        (ExplainStyle::PostgresJson, _) => {
            vec![vec![Value::Json(postgres_formats::json(
                &postgresql_lines(query, planned.cost_rows()),
            ))]]
        }
        (ExplainStyle::PostgresYaml, _) => {
            vec![vec![Value::Text(postgres_formats::yaml(
                &postgresql_lines(query, planned.cost_rows()),
            ))]]
        }
        (ExplainStyle::PostgresXml, _) => {
            vec![vec![Value::Text(postgres_formats::xml(&postgresql_lines(
                query,
                planned.cost_rows(),
            )))]]
        }
        (ExplainStyle::Plan, Dialect::Sqlite) => sqlite_program(&sqlite_rows(query)),
        (ExplainStyle::QueryPlan, _) => sqlite_rows(query),
        (ExplainStyle::Plan, Dialect::MySql) => mysql_rows(query),
        (ExplainStyle::Plan, _) => postgresql_lines(query, planned.cost_rows())
            .into_iter()
            .map(|line| vec![Value::Text(line)])
            .collect(),
    };
    let tag = match dialect {
        Dialect::PostgreSql => "EXPLAIN".to_owned(),
        _ => format!("SELECT {}", rows.len()),
    };
    QueryResult::rows(tag, columns(style, dialect), rows)
}

pub(crate) struct Buffers {
    pub(crate) planning: PageLookups,
    pub(crate) execution: PageLookups,
}

pub(crate) struct Analyzed {
    pub(crate) rows: u64,
    pub(crate) returned_rows: u64,
    pub(crate) planning: Duration,
    pub(crate) execution: Duration,
    pub(crate) buffers: Option<Buffers>,
    pub(crate) selects: Vec<MeasuredSelect>,
    pub(crate) subplans: Vec<MeasuredSubplan>,
    pub(crate) joins: Vec<Vec<crate::step_times::MeasuredLevel>>,
    pub(crate) subplan_joins: Vec<crate::step_times::SubplanJoin>,
}

/// What the executor measured inside subplans: each subplan's nodes and its joins.
#[derive(Clone, Copy)]
struct SubplanMeasures<'a> {
    subplans: &'a [MeasuredSubplan],
    joins: &'a [crate::step_times::SubplanJoin],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Measured {
    Ran(RowTimes),
    Looped { times: RowTimes, loops: u64 },
    NeverExecuted,
}

fn subplan_measured(
    measured: &[MeasuredSubplan],
    position: usize,
    part: crate::step_times::SubplanPart,
) -> Measured {
    match measured
        .iter()
        .find(|subplan| subplan.position == position && subplan.part == part && subplan.loops > 0)
    {
        None => Measured::NeverExecuted,
        Some(subplan) => {
            let loops = u32::try_from(subplan.loops).unwrap_or(u32::MAX).max(1);
            let per_loop = subplan.total / loops;
            Measured::Looped {
                times: RowTimes {
                    first_row: per_loop,
                    last_row: per_loop,
                    rows: rows_per_loop(subplan.rows, subplan.loops),
                },
                loops: subplan.loops,
            }
        }
    }
}

fn rows_per_loop(rows: u64, loops: u64) -> u64 {
    let Some(whole) = rows.checked_div(loops) else {
        return rows;
    };
    let left = rows % loops;
    let doubled = u128::from(left) * 2;
    let rounds_up = doubled > u128::from(loops) || (doubled == u128::from(loops) && whole % 2 == 1);
    whole.saturating_add(u64::from(rounds_up))
}

fn top_node_details_end(lines: &[String]) -> usize {
    let details = lines
        .iter()
        .skip(1)
        .take_while(|line| {
            line.strip_prefix("  ").is_some_and(|rest| {
                !rest.starts_with(' ')
                    && !rest.starts_with("->")
                    && !rest.starts_with("SubPlan ")
                    && !rest.starts_with("InitPlan ")
                    && !rest.starts_with("CTE ")
            })
        })
        .count();
    (1 + details).min(lines.len())
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn actual_group(measured: Measured) -> String {
    match measured {
        Measured::NeverExecuted => " (never executed)".to_owned(),
        Measured::Ran(times) => format!(
            " (actual time={:.3}..{:.3} rows={} loops=1)",
            milliseconds(times.first_row.min(times.last_row)),
            milliseconds(times.last_row),
            times.rows
        ),
        Measured::Looped { times, loops } => format!(
            " (actual time={:.3}..{:.3} rows={} loops={loops})",
            milliseconds(times.first_row.min(times.last_row)),
            milliseconds(times.last_row),
            times.rows
        ),
    }
}

fn source_measured(select: &MeasuredSelect) -> Measured {
    select.source.map_or(Measured::NeverExecuted, Measured::Ran)
}

fn sort_measured(select: &MeasuredSelect) -> Measured {
    let Some(source) = select.source else {
        return Measured::NeverExecuted;
    };
    Measured::Ran(RowTimes {
        first_row: source.last_row.min(select.output.last_row),
        last_row: select.output.last_row,
        rows: select
            .output
            .rows
            .saturating_add(select.skipped)
            .min(source.rows),
    })
}

fn top_measured(measured: &[Option<Measured>], analyzed: &Analyzed) -> Measured {
    let own = measured.first().copied().flatten();
    let first_ran = measured.iter().take(2).find_map(|step| match step {
        Some(Measured::Ran(times)) => Some(times.first_row),
        _ => None,
    });
    let last_row = match own {
        Some(Measured::Ran(times)) => times.last_row,
        _ => analyzed.execution,
    };
    Measured::Ran(RowTimes {
        first_row: first_ran.unwrap_or(last_row).min(last_row),
        last_row,
        rows: analyzed.rows,
    })
}

fn measured_steps(query: &ExplainedQuery, analyzed: &Analyzed) -> Vec<Option<Measured>> {
    let mut measured = vec![None; steps(query).len()];
    let wrappers = usize::from(query.limited) + usize::from(query.sorted);
    if query.appended {
        let branches = analyzed.selects.iter().take(query.sources.len());
        for (position, select) in branches.enumerate() {
            if let Some(step) = measured.get_mut(wrappers + 1 + position) {
                *step = Some(source_measured(select));
            }
        }
    } else if let Some(select) = analyzed.selects.first() {
        if let Some(step) = measured.get_mut(wrappers) {
            *step = Some(source_measured(select));
        }
        if query.sorted
            && let Some(step) = measured.get_mut(usize::from(query.limited))
        {
            *step = Some(sort_measured(select));
        }
    }
    let mut top = top_measured(&measured, analyzed);
    if wrappers == 0
        && !query.appended
        && let Some(select) = analyzed.selects.first()
        && let Some(source) = select.source
        && let Measured::Ran(times) = &mut top
    {
        times.rows = times.rows.saturating_add(select.skipped).min(source.rows);
    }
    if let Some(step) = measured.first_mut() {
        *step = Some(top);
    }
    if !query.appended
        && let Some(levels) = analyzed.joins.first()
    {
        join_measured(query, levels, &mut measured);
    }
    measured
}

fn level_times(level: crate::step_times::MeasuredLevel, rows: u64) -> Option<RowTimes> {
    let last_row = level.last_row?;
    Some(RowTimes {
        first_row: level.first_row.unwrap_or(last_row),
        last_row,
        rows,
    })
}

fn join_measured(
    query: &ExplainedQuery,
    levels: &[crate::step_times::MeasuredLevel],
    measured: &mut [Option<Measured>],
) {
    let count = query.sources.len();
    let mut joins_seen = 0usize;
    let mut hashing = false;
    for (index, (_, step)) in steps(query).iter().enumerate() {
        let Some(slot) = measured.get_mut(index) else {
            continue;
        };
        let source_of = |source: &ExplainedSource| {
            query
                .sources
                .iter()
                .position(|found| std::ptr::eq(found, source))
        };
        let found = match step {
            Step::NestedLoop | Step::HashJoin => {
                let joined = count.saturating_sub(1 + joins_seen);
                joins_seen += 1;
                levels
                    .get(joined)
                    .map(|level| match level_times(*level, level.rows) {
                        Some(times) => Measured::Ran(times),
                        None => Measured::NeverExecuted,
                    })
            }
            Step::Hash => {
                hashing = true;
                None
            }
            Step::FullScan(_) if std::mem::take(&mut hashing) => None,
            Step::Scan(source) | Step::FullScan(source) | Step::KeyLookup(source, _) => {
                match source_of(*source) {
                    Some(0) => levels
                        .first()
                        .map(|level| match level_times(*level, level.rows) {
                            Some(times) => Measured::Ran(times),
                            None => Measured::NeverExecuted,
                        }),
                    Some(position) => match (levels.get(position - 1), levels.get(position)) {
                        (Some(outer), Some(inner)) if outer.rows > 0 => {
                            Some(match level_times(*inner, inner.rows / outer.rows) {
                                Some(times) => Measured::Looped {
                                    times,
                                    loops: outer.rows,
                                },
                                None => Measured::Looped {
                                    times: RowTimes {
                                        first_row: Duration::ZERO,
                                        last_row: Duration::ZERO,
                                        rows: 0,
                                    },
                                    loops: outer.rows,
                                },
                            })
                        }
                        (Some(_), Some(_)) => Some(Measured::NeverExecuted),
                        _ => None,
                    },
                    None => None,
                }
            }
            _ => None,
        };
        if slot.is_none() {
            *slot = found;
        }
    }
}

fn buffers_line(indent: &str, lookups: PageLookups) -> Option<String> {
    let mut parts = Vec::new();
    if lookups.hits > 0 {
        parts.push(format!("hit={}", lookups.hits));
    }
    if lookups.reads > 0 {
        parts.push(format!("read={}", lookups.reads));
    }
    (!parts.is_empty()).then(|| format!("{indent}Buffers: shared {}", parts.join(" ")))
}

/// `EXPLAIN ANALYZE` in PostgreSQL's text form: the plan with `(actual time=a..b rows=n
/// loops=1)` on the top node and on each scan, join, sort and append branch the executor
/// measured (milliseconds from the start of execution to the step's first and last row;
/// `(never executed)` for a step it never read), the rows the statement returned or changed on
/// the top line, under `BUFFERS` the page lookups of the whole statement under the top node and
/// those of planning under `Planning:`, and the planning and execution times.
pub(crate) fn render_analyzed(
    query: &ExplainedQuery,
    analyzed: Analyzed,
    costs: Option<&TableRows>,
) -> QueryResult {
    let mut lines = analyzed_plan_lines(query, &analyzed, costs);
    if let Some(buffers) = &analyzed.buffers
        && let Some(line) = buffers_line("  ", buffers.planning)
    {
        lines.push("Planning:".to_owned());
        lines.push(line);
    }
    lines.push(format!(
        "Planning Time: {:.3} ms",
        milliseconds(analyzed.planning)
    ));
    lines.push(format!(
        "Execution Time: {:.3} ms",
        milliseconds(analyzed.execution)
    ));
    QueryResult::rows(
        "EXPLAIN".to_owned(),
        columns(ExplainStyle::Plan, Dialect::PostgreSql),
        lines
            .into_iter()
            .map(|line| vec![Value::Text(line)])
            .collect(),
    )
}

/// `EXPLAIN (ANALYZE, FORMAT JSON | YAML | XML)`: the measured plan as a tree with each node's
/// actual times, rows and loops, and the planning and execution times beside it.
pub(crate) fn render_analyzed_formatted(
    query: &ExplainedQuery,
    analyzed: Analyzed,
    style: ExplainStyle,
    costs: Option<&TableRows>,
) -> QueryResult {
    let lines = analyzed_plan_lines(query, &analyzed, costs);
    let (planning, execution) = (
        milliseconds(analyzed.planning),
        milliseconds(analyzed.execution),
    );
    let value = match style {
        ExplainStyle::PostgresYaml => {
            Value::Text(postgres_formats::yaml_analyzed(&lines, planning, execution))
        }
        ExplainStyle::PostgresXml => {
            Value::Text(postgres_formats::xml_analyzed(&lines, planning, execution))
        }
        _ => Value::Json(postgres_formats::json_analyzed(&lines, planning, execution)),
    };
    QueryResult::rows(
        "EXPLAIN".to_owned(),
        columns(style, Dialect::PostgreSql),
        vec![vec![value]],
    )
}

fn analyzed_plan_lines(
    query: &ExplainedQuery,
    analyzed: &Analyzed,
    costs: Option<&TableRows>,
) -> Vec<String> {
    let mut lines = match &query.modification {
        Some(modification) => {
            let source =
                measured_lines(&modification.source, arrow_column(None, 1), analyzed, costs);
            let mut lines = modification_lines(query, modification, None, costs, source);
            if let Some(first) = lines.first_mut() {
                first.push_str(&actual_group(Measured::Ran(RowTimes {
                    first_row: analyzed.execution,
                    last_row: analyzed.execution,
                    rows: analyzed.returned_rows,
                })));
            }
            lines
        }
        None => measured_lines(query, None, analyzed, costs),
    };
    if let Some(buffers) = &analyzed.buffers
        && let Some(line) = buffers_line("  ", buffers.execution)
    {
        lines.insert(top_node_details_end(&lines), line);
    }
    lines
}

fn measured_lines(
    query: &ExplainedQuery,
    base: Option<usize>,
    analyzed: &Analyzed,
    costs: Option<&TableRows>,
) -> Vec<String> {
    let mut lines = postgresql_step_lines(query, base, costs);
    if query.has_nested() {
        if let Some(first) = lines.first_mut() {
            first.push_str(&actual_group(Measured::Ran(RowTimes {
                first_row: analyzed.execution,
                last_row: analyzed.execution,
                rows: analyzed.rows,
            })));
        }
        add_subplans(query, base, &mut lines, None, costs);
        return lines;
    }
    for (line, measured) in lines.iter_mut().zip(measured_steps(query, analyzed)) {
        if let Some(measured) = measured {
            line.push_str(&actual_group(measured));
        }
    }
    let measures = SubplanMeasures {
        subplans: &analyzed.subplans,
        joins: &analyzed.subplan_joins,
    };
    add_subplans(query, base, &mut lines, Some(measures), costs);
    lines
}

fn key_name(table: &TableDefinition, key: KeyChoice, dialect: Dialect) -> String {
    match (key, dialect) {
        (KeyChoice::Index(position), _) => table.indexes[position].name.clone(),
        (KeyChoice::Primary, Dialect::MySql) => "PRIMARY".to_owned(),
        (KeyChoice::Primary, _) => table.primary_key_constraint_name(),
    }
}

fn named_relation(source: &ExplainedSource) -> String {
    relation_text(&source.table.name, &source.label)
}

/// A relation as a plan's lines name it: its name, and `label` when the statement calls it by
/// another one.
fn relation_text(name: &str, label: &str) -> String {
    let relation = crate::schemas::base_name(name);
    if label == name || label == relation {
        relation.to_owned()
    } else if label.starts_with(crate::temp_tables::HIDDEN_COLUMN_MARKER) {
        format!("{relation} {relation}_1")
    } else {
        format!("{relation} {label}")
    }
}

fn postgresql_scan(source: &ExplainedSource) -> String {
    let relation = named_relation(source);
    match source.access.key() {
        None => format!("Seq Scan on {relation}"),
        Some(key) => format!(
            "Index Scan{} using {} on {relation}",
            if source.access.backward() {
                " Backward"
            } else {
                ""
            },
            key_name(&source.table, key, Dialect::PostgreSql)
        ),
    }
}

enum Step<'q> {
    Result,
    Append,
    Sort,
    Limit,
    NestedLoop,
    HashJoin,
    Hash,
    Scan(&'q ExplainedSource),
    FullScan(&'q ExplainedSource),
    KeyLookup(&'q ExplainedSource, KeyChoice),
}

fn inner_steps(source: &ExplainedSource, method: JoinMethod) -> Vec<(usize, Step<'_>)> {
    match method {
        JoinMethod::PrimaryKey => vec![(0, Step::KeyLookup(source, KeyChoice::Primary))],
        JoinMethod::Index(position) => {
            vec![(0, Step::KeyLookup(source, KeyChoice::Index(position)))]
        }
        JoinMethod::Hash => vec![(0, Step::Hash), (1, Step::FullScan(source))],
        JoinMethod::Loop => vec![(0, Step::FullScan(source))],
    }
}

fn join_steps(query: &ExplainedQuery, upto: usize) -> Vec<(usize, Step<'_>)> {
    let Some(source) = query.sources.get(upto) else {
        return Vec::new();
    };
    let Some(method) = source.join else {
        return vec![(0, Step::Scan(source))];
    };
    let mut steps = vec![(
        0,
        match method {
            JoinMethod::Hash => Step::HashJoin,
            _ => Step::NestedLoop,
        },
    )];
    let outer = join_steps(query, upto.saturating_sub(1));
    steps.extend(outer.into_iter().map(|(level, step)| (level + 1, step)));
    steps.extend(
        inner_steps(source, method)
            .into_iter()
            .map(|(level, step)| (level + 1, step)),
    );
    steps
}

fn under<'q>(top: Step<'q>, steps: Vec<(usize, Step<'q>)>) -> Vec<(usize, Step<'q>)> {
    std::iter::once((0, top))
        .chain(steps.into_iter().map(|(level, step)| (level + 1, step)))
        .collect()
}

fn steps(query: &ExplainedQuery) -> Vec<(usize, Step<'_>)> {
    let mut steps = if query.sources.is_empty() {
        vec![(0, Step::Result)]
    } else if query.appended {
        under(
            Step::Append,
            query
                .sources
                .iter()
                .map(|source| (0, Step::Scan(source)))
                .collect(),
        )
    } else {
        join_steps(query, query.sources.len() - 1)
    };
    if query.sorted {
        steps = under(Step::Sort, steps);
    }
    if query.limited {
        steps = under(Step::Limit, steps);
    }
    steps
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlannedStatement {
    Select,
    Update,
    Delete,
}

impl PlannedStatement {
    pub(crate) fn of(statement: &Statement) -> Option<Self> {
        match statement {
            Statement::Select(_) | Statement::Query(_) => Some(Self::Select),
            Statement::Update(_) => Some(Self::Update),
            Statement::Delete(_) => Some(Self::Delete),
            _ => None,
        }
    }
}

fn steps_without_hashes(query: &ExplainedQuery) -> Vec<(usize, Step<'_>)> {
    let mut ancestors: Vec<(usize, bool)> = Vec::new();
    let mut kept = Vec::new();
    for (level, step) in steps(query) {
        while ancestors.last().is_some_and(|(at, _)| *at >= level) {
            ancestors.pop();
        }
        let hashes = ancestors.iter().filter(|(_, hash)| *hash).count();
        let hash = matches!(step, Step::Hash);
        ancestors.push((level, hash));
        if !hash {
            kept.push((level.saturating_sub(hashes), step));
        }
    }
    kept
}

fn postgresql_step(step: &Step<'_>) -> String {
    match step {
        Step::Result => "Result".to_owned(),
        Step::Append => "Append".to_owned(),
        Step::Sort => "Sort".to_owned(),
        Step::Limit => "Limit".to_owned(),
        Step::NestedLoop => "Nested Loop".to_owned(),
        Step::HashJoin => "Hash Join".to_owned(),
        Step::Hash => "Hash".to_owned(),
        Step::Scan(source) => postgresql_scan(source),
        Step::FullScan(source) => format!("Seq Scan on {}", named_relation(source)),
        Step::KeyLookup(source, key) => format!(
            "Index Scan using {} on {}",
            key_name(&source.table, *key, Dialect::PostgreSql),
            named_relation(source)
        ),
    }
}

fn arrow_column(base: Option<usize>, level: usize) -> Option<usize> {
    match (base, level) {
        (None, 0) => None,
        (None, level) => Some(6 * level - 4),
        (Some(column), level) => Some(column + 6 * level),
    }
}

fn property_column(base: Option<usize>, level: usize) -> usize {
    arrow_column(base, level).map_or(2, |column| column + 6)
}

fn arrowed(base: Option<usize>, level: usize, text: &str) -> String {
    match arrow_column(base, level) {
        None => text.to_owned(),
        Some(column) => format!("{}->  {text}", " ".repeat(column)),
    }
}

fn quoted_label(label: &str) -> String {
    if !label.is_empty()
        && label.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
    {
        label.to_owned()
    } else {
        format!("\"{}\"", label.replace('"', "\"\""))
    }
}

fn derived_plan<'q>(
    query: &'q ExplainedQuery,
    source: &ExplainedSource,
) -> Option<&'q ExplainedQuery> {
    query
        .derived_plans
        .iter()
        .find(|(label, _)| *label == source.label)
        .map(|(_, plan)| plan)
}

fn scan_text(node: &str, name: &str, label: &str) -> String {
    if name == label {
        format!("{node} on {}", quoted_label(name))
    } else {
        format!("{node} on {} {}", quoted_label(name), quoted_label(label))
    }
}

fn generated_scan<'q>(query: &'q ExplainedQuery, source: &ExplainedSource) -> Option<&'q str> {
    let found = query
        .generated_scans
        .iter()
        .find(|(label, _)| *label == source.label);
    found.map(|(_, text)| text.as_str())
}

fn cte_scanned<'q>(
    query: &'q ExplainedQuery,
    source: &ExplainedSource,
) -> Option<(&'static str, &'q str)> {
    query
        .worktable_scans
        .iter()
        .find(|(label, _)| *label == source.label)
        .map(|(_, name)| ("WorkTable Scan", name.as_str()))
        .or_else(|| {
            query
                .cte_scans
                .iter()
                .find(|(label, _)| *label == source.label)
                .map(|(_, name)| ("CTE Scan", name.as_str()))
        })
}

/// The lines of a plan inside another one, with its subplans, its top node at `base`.
fn inner_plan_lines(
    plan: &ExplainedQuery,
    base: Option<usize>,
    costs: Option<&TableRows>,
) -> Vec<String> {
    let mut lines = postgresql_step_lines(plan, base, costs);
    add_subplans(plan, base, &mut lines, None, costs);
    lines
}

fn common_table_lines(
    query: &ExplainedQuery,
    base: Option<usize>,
    costs: Option<&TableRows>,
) -> Vec<String> {
    let column = property_column(base, 0);
    let indent = " ".repeat(column);
    let mut lines = Vec::new();
    for (name, plan) in &query.ctes {
        lines.push(format!("{indent}CTE {}", quoted_label(name)));
        lines.extend(inner_plan_lines(plan, Some(column + 2), costs));
    }
    lines
}

/// PostgreSQL's node for a statement that changes rows, over `source`, the lines of the plan that
/// finds the rows.
fn modification_lines(
    query: &ExplainedQuery,
    modification: &Modification,
    base: Option<usize>,
    costs: Option<&TableRows>,
    source: Vec<String>,
) -> Vec<String> {
    let mut line = arrowed(base, 0, &modification.line);
    if let Some(table_rows) = costs {
        line.push_str(&root_cost(query, table_rows).group());
    }
    let mut lines = vec![line];
    let indent = " ".repeat(property_column(base, 0));
    lines.extend(
        modification
            .details
            .iter()
            .map(|detail| format!("{indent}{detail}")),
    );
    lines.extend(common_table_lines(query, base, costs));
    lines.extend(source);
    lines
}

fn postgresql_step_lines(
    query: &ExplainedQuery,
    base: Option<usize>,
    costs: Option<&TableRows>,
) -> Vec<String> {
    if let Some(modification) = &query.modification {
        let source = inner_plan_lines(&modification.source, arrow_column(base, 1), costs);
        return modification_lines(query, modification, base, costs, source);
    }
    if let Some(set) = &query.set_operation {
        return set_operation_lines(query, set, base, costs);
    }
    if let Some(parts) = &query.recursive_union {
        let (non_recursive, recursive) = parts.as_ref();
        let mut line = arrowed(base, 0, "Recursive Union");
        if let Some(table_rows) = costs {
            let (first, second) = (
                root_cost(non_recursive, table_rows),
                root_cost(recursive, table_rows),
            );
            line.push_str(
                &NodeCost {
                    startup: first.startup,
                    total: first.total + second.total * 10.0,
                    rows: first.rows + second.rows * 10.0,
                    width: first.width.max(second.width),
                }
                .group(),
            );
        }
        let mut lines = vec![line];
        for part in [non_recursive, recursive] {
            lines.extend(inner_plan_lines(part, arrow_column(base, 1), costs));
        }
        return lines;
    }
    let all = steps(query);
    let estimated = costs.map(|table_rows| step_costs(query, &all, table_rows));
    let mut lines = Vec::with_capacity(all.len());
    for (at, (level, step)) in all.iter().enumerate() {
        let source = match step {
            Step::Scan(source) | Step::FullScan(source) => Some(*source),
            _ => None,
        };
        let nested = source.and_then(|source| derived_plan(query, source));
        let text = match (source, nested) {
            (Some(source), Some(_)) => format!("Subquery Scan on {}", quoted_label(&source.label)),
            (Some(source), None) => {
                match (cte_scanned(query, source), generated_scan(query, source)) {
                    (Some((node, name)), _) => scan_text(node, name, &source.label),
                    (None, Some(text)) => text.to_owned(),
                    (None, None) => postgresql_step(step),
                }
            }
            _ if matches!(step, Step::Result) && query.value_rows > 1 => VALUES_SCAN.to_owned(),
            _ => postgresql_step(step),
        };
        let mut line = arrowed(base, *level, &text);
        if let Some(cost) = estimated.as_ref().and_then(|estimated| estimated.get(at)) {
            line.push_str(&cost.group());
        }
        lines.push(line);
        if let Some(plan) = nested {
            lines.extend(inner_plan_lines(plan, arrow_column(base, level + 1), costs));
        }
    }
    if !query.ctes.is_empty() {
        let below = lines.split_off(1.min(lines.len()));
        lines.extend(common_table_lines(query, base, costs));
        lines.extend(below);
    }
    lines
}

fn set_operation_node(set: &SetOperationPlan) -> Option<&'static str> {
    match (set.operator, set.all) {
        (crate::ast::SetOperator::Union, true) => None,
        (crate::ast::SetOperator::Union, false) => Some("HashAggregate"),
        (crate::ast::SetOperator::Intersect, false) => Some("HashSetOp Intersect"),
        (crate::ast::SetOperator::Intersect, true) => Some("HashSetOp Intersect All"),
        (crate::ast::SetOperator::Except, false) => Some("HashSetOp Except"),
        (crate::ast::SetOperator::Except, true) => Some("HashSetOp Except All"),
    }
}

fn set_operation_costs(
    query: &ExplainedQuery,
    set: &SetOperationPlan,
    table_rows: &TableRows,
) -> Vec<NodeCost> {
    let branches: Vec<NodeCost> = set
        .branches
        .iter()
        .map(|branch| root_cost(branch, table_rows))
        .collect();
    let append = branches
        .iter()
        .fold(NodeCost::default(), |sum, branch| NodeCost {
            startup: sum.startup,
            total: sum.total + branch.total,
            rows: sum.rows + branch.rows,
            width: sum.width.max(branch.width),
        });
    let mut chain = vec![append];
    if set_operation_node(set).is_some() {
        let rows = match set.operator {
            crate::ast::SetOperator::Union => append.rows,
            _ => branches.first().map_or(0.0, |first| first.rows),
        };
        let hashed = append.total + estimates::ROW_COST * append.rows;
        chain.insert(
            0,
            NodeCost {
                startup: hashed,
                total: hashed,
                rows,
                width: append.width,
            },
        );
    }
    let below = chain[0];
    if query.sorted {
        let sorted = below.total + estimates::sort_cost(below.rows);
        chain.insert(
            0,
            NodeCost {
                startup: sorted,
                total: sorted + estimates::ROW_COST * below.rows,
                ..below
            },
        );
    }
    if query.limited {
        let below = chain[0];
        let left = (below.rows - query.row_offset as f64).max(0.0);
        let rows = query.row_limit.map_or(left, |limit| left.min(limit as f64));
        chain.insert(0, NodeCost { rows, ..below });
    }
    chain
}

fn root_cost(query: &ExplainedQuery, table_rows: &TableRows) -> NodeCost {
    if let Some(modification) = &query.modification {
        return NodeCost {
            rows: 0.0,
            width: 0,
            ..root_cost(&modification.source, table_rows)
        };
    }
    if let Some(parts) = &query.recursive_union {
        let (first, second) = (
            root_cost(&parts.0, table_rows),
            root_cost(&parts.1, table_rows),
        );
        return NodeCost {
            startup: first.startup,
            total: first.total + second.total * 10.0,
            rows: first.rows + second.rows * 10.0,
            width: first.width.max(second.width),
        };
    }
    match &query.set_operation {
        Some(set) => set_operation_costs(query, set, table_rows)
            .first()
            .copied()
            .unwrap_or_default(),
        None => {
            let all = steps(query);
            step_costs(query, &all, table_rows)
                .first()
                .copied()
                .unwrap_or_default()
        }
    }
}

fn set_operation_lines(
    query: &ExplainedQuery,
    set: &SetOperationPlan,
    base: Option<usize>,
    costs: Option<&TableRows>,
) -> Vec<String> {
    let estimated = costs.map(|table_rows| set_operation_costs(query, set, table_rows));
    let mut nodes: Vec<&str> = Vec::new();
    if query.limited {
        nodes.push("Limit");
    }
    if query.sorted {
        nodes.push("Sort");
    }
    if let Some(node) = set_operation_node(set) {
        nodes.push(node);
    }
    nodes.push("Append");
    let mut lines = Vec::new();
    for (level, node) in nodes.iter().enumerate() {
        let mut line = arrowed(base, level, node);
        if let Some(cost) = estimated
            .as_ref()
            .and_then(|estimated| estimated.get(level))
        {
            line.push_str(&cost.group());
        }
        lines.push(line);
    }
    let append_level = nodes.len() - 1;
    let wrapped = set.operator != crate::ast::SetOperator::Union;
    for (number, branch) in set.branches.iter().enumerate() {
        let child_level = append_level + 1;
        let plan_level = if wrapped {
            let mut line = arrowed(
                base,
                child_level,
                &format!("Subquery Scan on \"*SELECT* {}\"", number + 1),
            );
            if let Some(table_rows) = costs {
                line.push_str(&root_cost(branch, table_rows).group());
            }
            lines.push(line);
            child_level + 1
        } else {
            child_level
        };
        lines.extend(inner_plan_lines(
            branch,
            arrow_column(base, plan_level),
            costs,
        ));
    }
    lines
}

/// A node's estimate as PostgreSQL prints it: the cost before its first row and of all its
/// rows, the rows it hands up and their average width in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct NodeCost {
    startup: f64,
    total: f64,
    rows: f64,
    width: u64,
}

impl NodeCost {
    fn group(self) -> String {
        format!(
            "  (cost={:.2}..{:.2} rows={} width={})",
            self.startup,
            self.total,
            self.rows
                .round()
                .max(if self.rows > 0.0 { 1.0 } else { 0.0 }) as u64,
            self.width
        )
    }
}

fn type_width(sql_type: SqlType) -> u64 {
    match sql_type {
        SqlType::Boolean => 1,
        SqlType::SmallInt => 2,
        SqlType::Integer | SqlType::Real | SqlType::Date => 4,
        SqlType::BigInt
        | SqlType::Double
        | SqlType::Timestamp(_)
        | SqlType::TimestampTz(_)
        | SqlType::Time(_) => 8,
        SqlType::Uuid | SqlType::Interval { .. } => 16,
        SqlType::Numeric(_) => 8,
        _ => 32,
    }
}

fn source_width(source: &ExplainedSource) -> u64 {
    source
        .table
        .columns
        .iter()
        .map(|column| type_width(column.sql_type))
        .sum::<u64>()
        .max(1)
}

fn child_positions_of(all: &[(usize, Step<'_>)], at: usize) -> Vec<usize> {
    let Some((level, _)) = all.get(at) else {
        return Vec::new();
    };
    let mut children = Vec::new();
    for (position, (child_level, _)) in all.iter().enumerate().skip(at + 1) {
        if *child_level <= *level {
            break;
        }
        if *child_level == level + 1 {
            children.push(position);
        }
    }
    children
}

fn step_source<'q>(all: &[(usize, Step<'q>)], at: usize) -> Option<&'q ExplainedSource> {
    match all.get(at).map(|(_, step)| step) {
        Some(Step::Scan(source) | Step::FullScan(source) | Step::KeyLookup(source, _)) => {
            Some(source)
        }
        Some(Step::Hash) => child_positions_of(all, at)
            .first()
            .and_then(|child| step_source(all, *child)),
        _ => None,
    }
}

fn step_costs(
    query: &ExplainedQuery,
    all: &[(usize, Step<'_>)],
    table_rows: &TableRows,
) -> Vec<NodeCost> {
    let mut costs = vec![NodeCost::default(); all.len()];
    let single_source = query.sources.len() == 1 && !query.appended;
    for at in (0..all.len()).rev() {
        let children: Vec<NodeCost> = child_positions_of(all, at)
            .into_iter()
            .map(|child| costs[child])
            .collect();
        let first = children.first().copied().unwrap_or_default();
        let estimated = match &all[at].1 {
            Step::Result if query.value_rows > 1 => {
                let rows = query.value_rows as f64;
                NodeCost {
                    startup: 0.0,
                    total: estimates::VALUES_ROW_COST * rows,
                    rows,
                    width: 4,
                }
            }
            Step::Result => NodeCost {
                startup: 0.0,
                total: 0.01,
                rows: 1.0,
                width: 4,
            },
            Step::Append => children
                .iter()
                .fold(NodeCost::default(), |sum, child| NodeCost {
                    startup: sum.startup,
                    total: sum.total + child.total,
                    rows: sum.rows + child.rows,
                    width: sum.width.max(child.width),
                }),
            Step::Sort => {
                let sorted = first.total + estimates::sort_cost(first.rows);
                NodeCost {
                    startup: sorted,
                    total: sorted + estimates::ROW_COST * first.rows,
                    rows: first.rows,
                    width: first.width,
                }
            }
            Step::Limit => {
                let left = (first.rows - query.row_offset as f64).max(0.0);
                let rows = query.row_limit.map_or(left, |limit| left.min(limit as f64));
                let fraction = if first.rows > 0.0 {
                    ((rows + query.row_offset as f64) / first.rows).min(1.0)
                } else {
                    1.0
                };
                NodeCost {
                    startup: first.startup,
                    total: first.startup + (first.total - first.startup) * fraction,
                    rows,
                    width: first.width,
                }
            }
            Step::Hash => NodeCost {
                startup: first.total,
                ..first
            },
            Step::NestedLoop | Step::HashJoin => {
                let inner = children.get(1).copied().unwrap_or_default();
                let inner_position = child_positions_of(all, at).get(1).copied();
                let inner_source = inner_position.and_then(|position| step_source(all, position));
                let looked_up = inner_position
                    .is_some_and(|position| matches!(all[position].1, Step::KeyLookup(..)));
                let fraction = if looked_up {
                    1.0
                } else {
                    inner_source
                        .and_then(|source| {
                            query
                                .sources
                                .iter()
                                .position(|candidate| std::ptr::eq(candidate, source))
                        })
                        .and_then(|position| query.join_conditions.get(position))
                        .and_then(Option::as_ref)
                        .map_or(1.0, estimates::selectivity)
                };
                let rows = first.rows * inner.rows * fraction;
                let (startup, total) = if matches!(all[at].1, Step::HashJoin) {
                    (
                        inner.total,
                        first.total + inner.total + estimates::ROW_COST * (first.rows + inner.rows),
                    )
                } else {
                    (
                        first.startup + inner.startup,
                        first.total + first.rows * inner.total,
                    )
                };
                NodeCost {
                    startup,
                    total,
                    rows,
                    width: first.width + inner.width,
                }
            }
            Step::Scan(source) | Step::FullScan(source)
                if derived_plan(query, source).is_some() =>
            {
                let nested = derived_plan(query, source)
                    .map(|plan| root_cost(plan, table_rows))
                    .unwrap_or_default();
                NodeCost {
                    startup: nested.startup,
                    total: nested.total + estimates::ROW_COST * nested.rows,
                    ..nested
                }
            }
            Step::Scan(source) | Step::FullScan(source) => {
                let read = table_rows.of(&source.table);
                let mut rows = if matches!(all[at].1, Step::Scan(_)) {
                    estimates::scanned_rows(source, table_rows)
                } else {
                    read
                };
                if single_source && let Some(filter) = &query.filter {
                    rows *= estimates::selectivity(filter);
                }
                NodeCost {
                    startup: 0.0,
                    total: estimates::SEEK_COST + estimates::ROW_COST * read,
                    rows,
                    width: source_width(source),
                }
            }
            Step::KeyLookup(source, key) => {
                let rows = estimates::lookup_rows(source, *key, table_rows);
                NodeCost {
                    startup: estimates::SEEK_COST,
                    total: estimates::SEEK_COST + estimates::ROW_COST * rows,
                    rows,
                    width: source_width(source),
                }
            }
        };
        costs[at] = estimated;
    }
    costs
}

fn subplan_lines(
    subplan: &Subplan,
    column: usize,
    measured: Option<SubplanMeasures<'_>>,
    costs: Option<&TableRows>,
) -> Vec<String> {
    use crate::step_times::SubplanPart;
    let base = Some(column);
    let mut lines = postgresql_step_lines(&subplan.plan, base, costs);
    if let Some(measures) = measured {
        let plan = &subplan.plan;
        let mut per_step: Vec<Option<Measured>> = vec![None; lines.len()];
        if let Some(top) = per_step.first_mut() {
            *top = Some(subplan_measured(
                measures.subplans,
                subplan.position,
                SubplanPart::Top,
            ));
        }
        if plan.sorted
            && plan.limited
            && let Some(sort) = per_step.get_mut(1)
        {
            *sort = Some(subplan_measured(
                measures.subplans,
                subplan.position,
                SubplanPart::Sort,
            ));
        }
        if per_step.len() > 1
            && plan.sources.len() == 1
            && !plan.appended
            && let Some(leaf) = per_step.last_mut()
        {
            *leaf = Some(subplan_measured(
                measures.subplans,
                subplan.position,
                SubplanPart::Scan,
            ));
        }
        if !plan.appended
            && let Some(join) = measures
                .joins
                .iter()
                .find(|join| join.position == subplan.position)
        {
            let mut joined: Vec<Option<Measured>> = vec![None; per_step.len()];
            join_measured(plan, &join.per_run(), &mut joined);
            for (slot, found) in per_step.iter_mut().zip(joined) {
                if slot.is_none() {
                    *slot = found.map(|found| match found {
                        Measured::Ran(times) => Measured::Looped {
                            times,
                            loops: join.runs,
                        },
                        Measured::Looped { times, loops } => Measured::Looped {
                            times,
                            loops: loops.saturating_mul(join.runs),
                        },
                        Measured::NeverExecuted => Measured::NeverExecuted,
                    });
                }
            }
        }
        for (line, found) in lines.iter_mut().zip(per_step) {
            if let Some(found) = found {
                line.push_str(&actual_group(found));
            }
        }
    }
    add_subplans(&subplan.plan, base, &mut lines, measured, costs);
    lines
}

fn add_subplans(
    query: &ExplainedQuery,
    base: Option<usize>,
    lines: &mut Vec<String>,
    measured: Option<SubplanMeasures<'_>>,
    costs: Option<&TableRows>,
) {
    if query.subplans.is_empty() {
        return;
    }
    let attach = usize::from(query.limited) + usize::from(query.sorted);
    let column = property_column(base, attach);
    let indent = " ".repeat(column);
    let mut under_attach = Vec::new();
    if let Some(filter) = query
        .filter
        .as_ref()
        .filter(|filter| subplans::mentions_subplan(filter))
    {
        let text = ExpressionText {
            spelling: Spelling::PostgreSql,
            qualifier: None,
            bare_columns: query.sources.len() <= 1,
            subplans: &query.subplans,
            select_numbers: &[],
        }
        .text(filter);
        under_attach.push(format!("{indent}Filter: {text}"));
    }
    let initial = |subplan: &&Subplan| matches!(subplan.role, subplans::SubplanRole::Init { .. });
    for subplan in query.subplans.iter().filter(initial) {
        under_attach.push(format!("{indent}{}", subplans::subplan_label(subplan)));
        under_attach.extend(subplan_lines(subplan, column + 2, measured, costs));
    }
    let below = lines.split_off((attach + 1).min(lines.len()));
    lines.extend(under_attach);
    lines.extend(below);
    for subplan in query.subplans.iter().filter(|subplan| !initial(subplan)) {
        lines.push(format!("{indent}{}", subplans::subplan_label(subplan)));
        lines.extend(subplan_lines(subplan, column + 2, measured, costs));
    }
}

fn postgresql_lines(query: &ExplainedQuery, costs: Option<&TableRows>) -> Vec<String> {
    inner_plan_lines(query, None, costs)
}

pub(crate) fn render_analyzed_tree(planned: &Planned, analyzed: Analyzed) -> QueryResult {
    QueryResult::rows(
        "SELECT 1".to_owned(),
        columns(ExplainStyle::Tree, Dialect::MySql),
        vec![vec![Value::Text(mysql_tree::tree_text(
            planned,
            Some(&analyzed),
        ))]],
    )
}

fn mysql_access(source: &ExplainedSource) -> (&'static str, Option<KeyChoice>) {
    match source.join {
        Some(JoinMethod::PrimaryKey) => ("eq_ref", Some(KeyChoice::Primary)),
        Some(JoinMethod::Index(index)) => ("ref", Some(KeyChoice::Index(index))),
        Some(JoinMethod::Hash | JoinMethod::Loop) => ("ALL", None),
        None => (
            match source.access.used {
                Use::Scan => "ALL",
                Use::Point => "const",
                Use::Equal => "ref",
                Use::Range => "range",
                Use::Order => "index",
            },
            source.access.key(),
        ),
    }
}

fn mysql_rows(query: &ExplainedQuery) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let select_type = if query.subplans.is_empty() {
        "SIMPLE"
    } else {
        "PRIMARY"
    };
    let mut next = 2;
    mysql_select_rows(query, 1, select_type, &mut next, &mut rows);
    rows
}

fn mysql_select_rows(
    query: &ExplainedQuery,
    id: i64,
    select_type: &str,
    next: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) {
    rows.extend(mysql_source_rows(query, id, select_type));
    for subplan in &query.subplans {
        let subquery_id = *next;
        *next += 1;
        let kind = if subplan.correlated {
            "DEPENDENT SUBQUERY"
        } else {
            "SUBQUERY"
        };
        mysql_select_rows(&subplan.plan, subquery_id, kind, next, rows);
    }
}

fn mysql_source_rows(query: &ExplainedQuery, id: i64, select_type: &str) -> Vec<Vec<Value>> {
    let null = || Value::Null;
    let text = |text: &str| Value::Text(text.to_owned());
    query
        .sources
        .iter()
        .enumerate()
        .map(|(position, source)| {
            let table = &source.table;
            let (kind, key) = mysql_access(source);
            let mut extra = Vec::new();
            if query.filtered && kind != "const" {
                extra.push("Using where");
            }
            if source.join == Some(JoinMethod::Hash) {
                extra.push("Using join buffer (hash join)");
            }
            if source.join.is_none() && source.access.backward() {
                extra.push("Backward index scan");
            }
            if position == 0 && query.sorted {
                extra.push("Using filesort");
            }
            let key = key.map(|key| key_name(table, key, Dialect::MySql));
            vec![
                Value::BigInt(id),
                text(select_type),
                text(&source.label),
                null(),
                text(kind),
                key.as_deref().map_or(Value::Null, text),
                key.as_deref().map_or(Value::Null, text),
                null(),
                null(),
                null(),
                text("100.00"),
                if extra.is_empty() {
                    Value::Null
                } else {
                    text(&extra.join("; "))
                },
            ]
        })
        .collect()
}

fn sqlite_conditions(
    table: &TableDefinition,
    conditions: &[(usize, &'static str)],
    rowid: bool,
) -> String {
    let parts: Vec<String> = conditions
        .iter()
        .map(|&(column, operator)| {
            let name = if rowid {
                "rowid".to_owned()
            } else {
                crate::index_projection::condition_name(table, column)
            };
            let operator = match operator {
                ">=" => ">",
                "<=" => "<",
                other => other,
            };
            format!("{name}{operator}?")
        })
        .collect();
    format!("({})", parts.join(" AND "))
}

fn rowid_key(table: &TableDefinition) -> bool {
    matches!(table.primary_key.as_slice(), [only] if table.columns[*only].auto_increment)
}

fn sqlite_detail(source: &ExplainedSource) -> String {
    let table = &source.table;
    let label = &source.label;
    if let Some(method) = source.join {
        return match method {
            JoinMethod::PrimaryKey if rowid_key(table) => {
                format!("SEARCH {label} USING INTEGER PRIMARY KEY (rowid=?)")
            }
            JoinMethod::PrimaryKey => {
                let conditions: Vec<(usize, &'static str)> = table
                    .primary_key
                    .iter()
                    .map(|&column| (column, "="))
                    .collect();
                format!(
                    "SEARCH {label} USING PRIMARY KEY {}",
                    sqlite_conditions(table, &conditions, false)
                )
            }
            JoinMethod::Index(position) => {
                let index = &table.indexes[position];
                format!(
                    "SEARCH {label} USING INDEX {} ({}=?)",
                    index.name,
                    index
                        .key_column(table, 0)
                        .map_or("<expr>", |column| column.name.as_str())
                )
            }
            JoinMethod::Hash | JoinMethod::Loop => format!("SCAN {label}"),
        };
    }
    let access = &source.access;
    match (access.key(), access.used) {
        (None, _) | (Some(KeyChoice::Primary), Use::Order) => format!("SCAN {label}"),
        (Some(KeyChoice::Index(position)), Use::Order) => {
            format!("SCAN {label} USING INDEX {}", table.indexes[position].name)
        }
        (Some(KeyChoice::Primary), _) if rowid_key(table) => format!(
            "SEARCH {label} USING INTEGER PRIMARY KEY {}",
            sqlite_conditions(table, &access.conditions, true)
        ),
        (Some(KeyChoice::Primary), _) => format!(
            "SEARCH {label} USING PRIMARY KEY {}",
            sqlite_conditions(table, &access.conditions, false)
        ),
        (Some(KeyChoice::Index(position)), _) => format!(
            "SEARCH {label} USING INDEX {} {}",
            table.indexes[position].name,
            sqlite_conditions(table, &access.conditions, false)
        ),
    }
}

/// SQLite's `.scanstats on` output for a `SELECT` that ran: its `QUERY PLAN` rows, each scan's
/// detail followed by `(loops=1 rows=n)` with the rows the executor read from it.
pub(crate) fn render_scan_stats(query: &ExplainedQuery, selects: &[MeasuredSelect]) -> QueryResult {
    let mut rows = sqlite_rows(query);
    for (position, row) in rows.iter_mut().take(query.sources.len()).enumerate() {
        let measured = if query.appended {
            selects.get(position)
        } else if position == 0 {
            selects.first()
        } else {
            None
        };
        if let (Some(source), Some(Value::Text(detail))) =
            (measured.and_then(|select| select.source), row.get_mut(3))
        {
            detail.push_str(&format!(" (loops=1 rows={})", source.rows));
        }
    }
    let tag = format!("SELECT {}", rows.len());
    QueryResult::rows(tag, columns(ExplainStyle::QueryPlan, Dialect::Sqlite), rows)
}

fn sqlite_subquery_label(subplan: &Subplan) -> String {
    let kind = match subplan.role {
        subplans::SubplanRole::Sub { hashed: true } => "LIST SUBQUERY",
        _ => "SCALAR SUBQUERY",
    };
    let correlated = if subplan.correlated {
        "CORRELATED "
    } else {
        ""
    };
    format!("{correlated}{kind} {}", subplan.number)
}

fn sqlite_row(detail: String, parent: i64, next: &mut i64, rows: &mut Vec<Vec<Value>>) -> i64 {
    let id = *next;
    *next += 1;
    rows.push(vec![
        Value::BigInt(id),
        Value::BigInt(parent),
        Value::BigInt(0),
        Value::Text(detail),
    ]);
    id
}

fn sqlite_plan_rows(
    query: &ExplainedQuery,
    parent: i64,
    next: &mut i64,
    rows: &mut Vec<Vec<Value>>,
) {
    for source in &query.sources {
        sqlite_row(sqlite_detail(source), parent, next, rows);
    }
    if query.sorted {
        sqlite_row(
            "USE TEMP B-TREE FOR ORDER BY".to_owned(),
            parent,
            next,
            rows,
        );
    }
    for subplan in &query.subplans {
        let id = sqlite_row(sqlite_subquery_label(subplan), parent, next, rows);
        sqlite_plan_rows(&subplan.plan, id, next, rows);
    }
}

fn sqlite_rows(query: &ExplainedQuery) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let mut next = 2;
    sqlite_plan_rows(query, 0, &mut next, &mut rows);
    rows
}

/// The plan as a listing in the shape of SQLite's bytecode: a program opens a cursor for each
/// table, seeks or scans it, and answers a row from the innermost loop. EggDB runs its own plan,
/// so the listing tells its steps and is not what runs.
fn sqlite_program(plan: &[Vec<Value>]) -> Vec<Vec<Value>> {
    struct Step {
        opcode: &'static str,
        numbers: [i64; 3],
        detail: String,
        comment: String,
    }
    let step = |opcode, numbers, detail: &str, comment: &str| Step {
        opcode,
        numbers,
        detail: detail.to_owned(),
        comment: comment.to_owned(),
    };
    let details: Vec<&str> = plan
        .iter()
        .filter_map(|row| match row.last() {
            Some(Value::Text(detail)) => Some(detail.as_str()),
            _ => None,
        })
        .collect();
    let loops: Vec<&str> = details
        .iter()
        .copied()
        .filter(|detail| detail.starts_with("SCAN") || detail.starts_with("SEARCH"))
        .collect();
    let sorts = details.iter().any(|detail| detail.contains("ORDER BY"));
    let mut steps = vec![step("Init", [0, 0, 0], "", "Start of the program")];
    for (cursor, detail) in loops.iter().enumerate() {
        let table = detail.split_whitespace().nth(1).unwrap_or_default();
        steps.push(step("OpenRead", [cursor as i64, 0, 0], table, detail));
    }
    if sorts {
        steps.push(step(
            "SorterOpen",
            [loops.len() as i64, 0, 0],
            "",
            "ORDER BY",
        ));
    }
    let mut starts = Vec::new();
    for (cursor, detail) in loops.iter().enumerate() {
        let opcode = if detail.starts_with("SEARCH") {
            "SeekGE"
        } else {
            "Rewind"
        };
        steps.push(step(opcode, [cursor as i64, 0, 0], "", ""));
        starts.push(steps.len());
    }
    let answers = if sorts { "SorterInsert" } else { "ResultRow" };
    steps.push(step(answers, [1, 1, 0], "", "The row"));
    for (cursor, start) in starts.into_iter().enumerate().rev() {
        steps.push(step("Next", [cursor as i64, start as i64, 0], "", ""));
        steps[start - 1].numbers[1] = steps.len() as i64;
    }
    if sorts {
        steps.push(step("SorterSort", [loops.len() as i64, 0, 0], "", ""));
        steps.push(step("ResultRow", [1, 1, 0], "", "The row"));
        steps.push(step(
            "SorterNext",
            [loops.len() as i64, steps.len() as i64 - 1, 0],
            "",
            "",
        ));
    }
    steps.push(step("Halt", [0, 0, 0], "", ""));
    steps[0].numbers[1] = steps.len() as i64;
    steps.push(step("Transaction", [0, 0, 0], "", ""));
    steps.push(step("Goto", [0, 1, 0], "", ""));
    steps
        .into_iter()
        .enumerate()
        .map(|(address, step)| {
            let [first, second, third] = step.numbers.map(Value::BigInt);
            let or_null = |text: String| match text.is_empty() {
                true => Value::Null,
                false => Value::Text(text),
            };
            vec![
                Value::BigInt(address as i64),
                Value::Text(step.opcode.to_owned()),
                first,
                second,
                third,
                or_null(step.detail),
                Value::BigInt(0),
                or_null(step.comment),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_loops_over_each_table_of_the_plan() {
        let plan = ["SCAN a", "SEARCH b USING INDEX i (x=?)"].map(|detail| {
            vec![
                Value::BigInt(1),
                Value::BigInt(0),
                Value::BigInt(0),
                Value::Text(detail.into()),
            ]
        });
        let program = sqlite_program(&plan);
        let shown: Vec<String> = program
            .iter()
            .map(|row| {
                let [_, opcode, first, second, ..] = row.as_slice() else {
                    panic!("a step has eight columns");
                };
                let text = |value: &Value| value.to_text().unwrap_or_default();
                format!("{} {} {}", text(opcode), text(first), text(second))
            })
            .collect();
        assert_eq!(
            shown,
            [
                "Init 0 9",
                "OpenRead 0 0",
                "OpenRead 1 0",
                "Rewind 0 8",
                "SeekGE 1 7",
                "ResultRow 1 1",
                "Next 1 5",
                "Next 0 4",
                "Halt 0 0",
                "Transaction 0 0",
                "Goto 0 1"
            ]
        );
    }

    #[test]
    fn buffers_print_only_the_counts_that_are_not_zero() {
        let lookups = |hits, reads| PageLookups { hits, reads };
        assert_eq!(
            buffers_line("  ", lookups(3, 2)).as_deref(),
            Some("  Buffers: shared hit=3 read=2")
        );
        assert_eq!(
            buffers_line("  ", lookups(0, 4)).as_deref(),
            Some("  Buffers: shared read=4")
        );
        assert_eq!(
            buffers_line("  ", lookups(5, 0)).as_deref(),
            Some("  Buffers: shared hit=5")
        );
        assert_eq!(buffers_line("  ", lookups(0, 0)), None);
    }

    fn micros(first_row: u64, last_row: u64, rows: u64) -> RowTimes {
        RowTimes {
            first_row: Duration::from_micros(first_row),
            last_row: Duration::from_micros(last_row),
            rows,
        }
    }

    fn analyzed(rows: u64, selects: Vec<MeasuredSelect>) -> Analyzed {
        Analyzed {
            rows,
            returned_rows: rows,
            planning: Duration::from_micros(7),
            execution: Duration::from_micros(100),
            buffers: None,
            selects,
            subplans: Vec::new(),
            joins: Vec::new(),
            subplan_joins: Vec::new(),
        }
    }

    fn plan_lines(query: &ExplainedQuery, analyzed: Analyzed) -> Vec<String> {
        render_analyzed(query, analyzed, None)
            .rows
            .into_iter()
            .filter_map(|row| match row.into_iter().next() {
                Some(Value::Text(line)) => Some(line),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_measured_step_prints_postgresqls_actual_time_rows_and_loops() {
        let measured = MeasuredSelect {
            source: Some(micros(10, 25, 1)),
            output: micros(10, 30, 1),
            skipped: 0,
        };
        let lines = plan_lines(&ExplainedQuery::default(), analyzed(1, vec![measured]));
        assert_eq!(lines[0], "Result (actual time=0.010..0.025 rows=1 loops=1)");
        assert_eq!(lines[1], "Planning Time: 0.007 ms");
        assert_eq!(lines[2], "Execution Time: 0.100 ms");
    }

    #[test]
    fn a_scan_on_top_of_an_offset_only_select_counts_the_rows_it_handed_up() {
        let measured = MeasuredSelect {
            source: Some(micros(10, 25, 1)),
            output: micros(10, 30, 0),
            skipped: 1,
        };
        let lines = plan_lines(&ExplainedQuery::default(), analyzed(0, vec![measured]));
        assert_eq!(lines[0], "Result (actual time=0.010..0.025 rows=1 loops=1)");
    }

    #[test]
    fn a_sort_under_a_limit_starts_when_its_input_ends_and_counts_what_it_handed_up() {
        let query = ExplainedQuery {
            sorted: true,
            limited: true,
            ..ExplainedQuery::default()
        };
        let measured = MeasuredSelect {
            source: Some(micros(5, 40, 3)),
            output: micros(5, 60, 1),
            skipped: 1,
        };
        let lines = plan_lines(&query, analyzed(1, vec![measured]));
        assert_eq!(
            lines[..3],
            [
                "Limit (actual time=0.040..0.100 rows=1 loops=1)",
                "  ->  Sort (actual time=0.040..0.060 rows=2 loops=1)",
                "        ->  Result (actual time=0.005..0.040 rows=3 loops=1)",
            ]
        );
    }

    #[test]
    fn a_step_the_executor_never_read_says_never_executed() {
        let query = ExplainedQuery {
            sorted: true,
            limited: true,
            ..ExplainedQuery::default()
        };
        let measured = MeasuredSelect {
            source: None,
            output: micros(50, 50, 0),
            skipped: 0,
        };
        let lines = plan_lines(&query, analyzed(0, vec![measured]));
        assert_eq!(
            lines[..3],
            [
                "Limit (actual time=0.100..0.100 rows=0 loops=1)",
                "  ->  Sort (never executed)",
                "        ->  Result (never executed)",
            ]
        );
    }

    #[test]
    fn without_measured_steps_the_top_node_carries_the_statements_rows_and_time() {
        assert_eq!(
            plan_lines(&ExplainedQuery::default(), analyzed(4, Vec::new()))[0],
            "Result (actual time=0.100..0.100 rows=4 loops=1)"
        );
    }
}
