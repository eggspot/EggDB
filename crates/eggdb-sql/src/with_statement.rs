use crate::ast::{
    CommonTable, Expr, ExprKind, FromClause, GeneratedTable, InsertSource, InsertValue, Name,
    Query, Select, SelectItem, SetExpr, Statement, TableReference, WithStatement, WithTable,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::children_mut;
use crate::execute::{self, TableCache};
use crate::name_resolution::Binding;
use crate::routines::Prefetch;
use crate::session::{OutputColumn, QueryResult};
use crate::statement_image::{BeforeStatement, RememberingWrite, RowsRead};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::table_variables::TableVariable;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone)]
struct Materialized {
    name: String,
    variable: Option<String>,
}

type Frame = HashMap<String, TableVariable>;

fn variable_name(number: usize, name: &str) -> String {
    format!(
        "{}with {number} {name}",
        crate::temp_tables::HIDDEN_COLUMN_MARKER
    )
}

fn without_returning(name: &str, position: usize) -> SqlError {
    SqlError::not_supported(format!(
        "WITH query \"{name}\" does not have a RETURNING clause"
    ))
    .with_hint("Add RETURNING to the INSERT, UPDATE, DELETE or MERGE that the query names.")
    .at(position)
}

fn visible_in(query: &Query, materialized: &[Materialized]) -> Vec<Materialized> {
    materialized
        .iter()
        .filter(|found| !query.with.iter().any(|table| table.name.text == found.name))
        .cloned()
        .collect()
}

fn replace_reference(
    reference: &mut TableReference,
    materialized: &[Materialized],
) -> SqlResult<()> {
    if let Some(derived) = &mut reference.derived {
        return replace_in_query(&mut derived.query, materialized);
    }
    if let Some(generated) = &mut reference.generated {
        for expr in crate::set_returning::expressions_mut(generated) {
            replace_in_expr(expr, materialized)?;
        }
        return Ok(());
    }
    let Some(found) = materialized
        .iter()
        .rev()
        .find(|found| found.name == reference.name.text)
    else {
        return Ok(());
    };
    let Some(variable) = &found.variable else {
        return Err(without_returning(&found.name, reference.name.position));
    };
    let label = reference
        .alias
        .clone()
        .unwrap_or_else(|| found.name.clone());
    *reference = TableReference {
        name: Name {
            text: variable.clone(),
            position: reference.name.position,
        },
        alias: Some(label),
        derived: None,
        generated: Some(Box::new(GeneratedTable::Variable(variable.clone()))),
        only: false,
        partition_selection: None,
        system_time: None,
    };
    Ok(())
}

fn replace_in_expr(expr: &mut Expr, materialized: &[Materialized]) -> SqlResult<()> {
    if let ExprKind::Subquery(subquery) = &mut expr.kind {
        replace_in_query(&mut subquery.query, materialized)?;
    }
    for child in children_mut(expr) {
        replace_in_expr(child, materialized)?;
    }
    Ok(())
}

fn replace_in_from(from: &mut FromClause, materialized: &[Materialized]) -> SqlResult<()> {
    replace_reference(&mut from.first, materialized)?;
    for join in &mut from.joins {
        replace_reference(&mut join.table, materialized)?;
        if let crate::ast::JoinCondition::On(on) = &mut join.condition {
            replace_in_expr(on, materialized)?;
        }
    }
    Ok(())
}

fn replace_in_select(select: &mut Select, materialized: &[Materialized]) -> SqlResult<()> {
    if let Some(from) = &mut select.from {
        replace_in_from(from, materialized)?;
    }
    for item in &mut select.items {
        if let SelectItem::Expr { expr, .. } = item {
            replace_in_expr(expr, materialized)?;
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
        replace_in_expr(expr, materialized)?;
    }
    Ok(())
}

fn replace_in_body(body: &mut SetExpr, materialized: &[Materialized]) -> SqlResult<()> {
    match body {
        SetExpr::Select(select) => replace_in_select(select, materialized),
        SetExpr::Operation(operation) => {
            replace_in_body(&mut operation.left, materialized)?;
            replace_in_body(&mut operation.right, materialized)
        }
        SetExpr::Query(query) => replace_in_query(query, materialized),
    }
}

fn replace_in_query(query: &mut Query, materialized: &[Materialized]) -> SqlResult<()> {
    let visible = visible_in(query, materialized);
    for table in &mut query.with {
        replace_in_query(&mut table.query, &visible)?;
    }
    replace_in_body(&mut query.body, &visible)?;
    let rest = query
        .order_by
        .iter_mut()
        .map(|item| &mut item.expr)
        .chain(query.limit.iter_mut())
        .chain(query.offset.iter_mut());
    for expr in rest {
        replace_in_expr(expr, &visible)?;
    }
    Ok(())
}

fn replace_in_returning(
    returning: &mut Option<Vec<SelectItem>>,
    materialized: &[Materialized],
) -> SqlResult<()> {
    for item in returning.iter_mut().flatten() {
        if let SelectItem::Expr { expr, .. } = item {
            replace_in_expr(expr, materialized)?;
        }
    }
    Ok(())
}

fn replace_in_statement(statement: &mut Statement, materialized: &[Materialized]) -> SqlResult<()> {
    match statement {
        Statement::Select(select) => replace_in_select(select, materialized),
        Statement::Query(query) => replace_in_query(query, materialized),
        Statement::Insert(insert) => {
            match &mut insert.source {
                InsertSource::Query(query) => replace_in_query(query, materialized)?,
                InsertSource::Values(rows) => {
                    for value in rows.iter_mut().flatten() {
                        if let InsertValue::Expr(expr) = value {
                            replace_in_expr(expr, materialized)?;
                        }
                    }
                }
                InsertSource::DefaultValues => {}
            }
            if let crate::ast::OnDuplicate::Update(assignments, predicate) = &mut insert.on_duplicate {
                for (_, value) in assignments.iter_mut() {
                    if let InsertValue::Expr(expr) = value {
                        replace_in_expr(expr, materialized)?;
                    }
                }
                if let Some(predicate) = predicate {
                    replace_in_expr(predicate, materialized)?;
                }
            }
            if let Some(crate::ast::ConflictTarget::Inferred {
                predicate: Some(predicate),
                ..
            }) = &mut insert.conflict_target
            {
                replace_in_expr(predicate, materialized)?;
            }
            replace_in_returning(&mut insert.returning, materialized)
        }
        Statement::Update(update) => {
            for (_, value) in &mut update.assignments {
                if let InsertValue::Expr(expr) = value {
                    replace_in_expr(expr, materialized)?;
                }
            }
            if let Some(filter) = &mut update.filter {
                replace_in_expr(filter, materialized)?;
            }
            if let Some(joined) = &mut update.from {
                replace_in_from(&mut joined.tables, materialized)?;
            }
            replace_in_returning(&mut update.returning, materialized)
        }
        Statement::Delete(delete) => {
            if let Some(filter) = &mut delete.filter {
                replace_in_expr(filter, materialized)?;
            }
            if let Some(joined) = &mut delete.using {
                replace_in_from(&mut joined.tables, materialized)?;
            }
            replace_in_returning(&mut delete.returning, materialized)
        }
        Statement::Merge(merge) => {
            replace_in_select(&mut merge.source, materialized)?;
            for expr in merge.clause_exprs_mut() {
                replace_in_expr(expr, materialized)?;
            }
            replace_in_returning(&mut merge.output, materialized)
        }
        _ => Ok(()),
    }
}

pub(crate) fn replace_named_tables(
    statement: &mut Statement,
    variables: &[(String, String)],
) -> SqlResult<()> {
    let materialized: Vec<Materialized> = variables
        .iter()
        .map(|(name, variable)| Materialized {
            name: name.clone(),
            variable: Some(variable.clone()),
        })
        .collect();
    replace_in_statement(statement, &materialized)
}

fn table_query(table: &CommonTable, recursive: bool) -> Query {
    let position = table.name.position;
    let select = Select {
        distinct: false,
        items: vec![SelectItem::Wildcard {
            qualifier: None,
            position,
        }],
        from: Some(FromClause {
            first: TableReference::named(table.name.clone(), None),
            joins: Vec::new(),
        }),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: None,
        locking: None,
        grouping_sets: None,
        distinct_on: Vec::new(),
    };
    Query {
        with: vec![table.clone()],
        recursive,
        body: SetExpr::Select(Box::new(select)),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        position,
    }
}

fn renamed(
    columns: Vec<OutputColumn>,
    names: &[Name],
    table: &Name,
) -> SqlResult<Vec<OutputColumn>> {
    if names.len() > columns.len() {
        let position = names
            .get(columns.len())
            .map_or(table.position, |name| name.position);
        return Err(SqlError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            format!(
                "WITH query \"{}\" has {} columns available but {} columns specified",
                table.text,
                columns.len(),
                names.len()
            ),
        )
        .at(position));
    }
    Ok(columns
        .into_iter()
        .enumerate()
        .map(|(index, column)| match names.get(index) {
            Some(name) => OutputColumn {
                name: name.text.clone(),
                sql_type: column.sql_type,
            },
            None => column,
        })
        .collect())
}

fn entered(frame: &Frame) -> crate::table_variables::EnteredVariables {
    crate::table_variables::enter(&Arc::new(frame.clone()))
}

fn bind(
    binding: &Binding<'_>,
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &mut Statement,
) -> SqlResult<()> {
    let binding = &Binding {
        target_privilege: binding
            .target_privilege
            .map(|_| crate::roles::target_privilege(statement)),
        ..*binding
    };
    match statement {
        Statement::Select(select) => binding.select(reader, tables, select),
        Statement::Query(query) => binding.query(reader, tables, query),
        Statement::Insert(insert) => binding.insert(reader, tables, insert),
        Statement::Update(update) => binding.update(reader, tables, update),
        Statement::Delete(delete) => binding.delete(reader, tables, delete),
        Statement::Merge(merge) => binding.merge(reader, tables, merge),
        _ => Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "a WITH statement holds a statement it cannot run",
        )),
    }
}

/// Finds the routines, casts and operators a PostgreSQL statement calls, as a statement on its
/// own does before it runs.
fn prepare_calls(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    binding: &Binding<'_>,
    statement: &mut Statement,
) -> SqlResult<()> {
    if crate::constraints::current_dialect() != crate::Dialect::PostgreSql {
        return Ok(());
    }
    let settings = binding.settings;
    match statement {
        Statement::Select(select) => {
            crate::routines::prepare_select(writer, tables, settings, select, Prefetch::NonVolatile)
        }
        Statement::Query(query) => {
            crate::routines::prepare_query(writer, tables, settings, query, Prefetch::NonVolatile)
        }
        Statement::Insert(insert) => crate::routines::prepare_insert(writer, tables, settings, insert),
        Statement::Update(update) => crate::routines::prepare_update(writer, tables, settings, update),
        Statement::Delete(delete) => crate::routines::prepare_delete(writer, tables, settings, delete),
        Statement::Merge(merge) => crate::routines::prepare_merge(writer, tables, settings, merge),
        _ => Ok(()),
    }
}

fn run_statement(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    statement: &Statement,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    match statement {
        Statement::Select(select) => {
            let image = BeforeStatement::of(&*writer);
            execute::select(image.reader(rows_read), tables, select, false)
        }
        Statement::Query(query) => {
            let image = BeforeStatement::of(&*writer);
            execute::query(image.reader(rows_read), tables, query, false)
        }
        Statement::Insert(insert) => execute::insert_reading(writer, tables, insert, rows_read),
        Statement::Update(update) => execute::update_reading(writer, tables, update, rows_read),
        Statement::Delete(delete) => execute::delete_reading(writer, tables, delete, rows_read),
        Statement::Merge(merge) => crate::merge::merge_reading(writer, tables, merge, rows_read),
        _ => Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "a WITH statement holds a statement it cannot run",
        )),
    }
}

fn described(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &Statement,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    match statement {
        Statement::Select(select) => Ok(execute::select(reader, tables, select, true)?.columns),
        Statement::Query(query) => Ok(execute::query(reader, tables, query, true)?.columns),
        Statement::Insert(insert) => {
            execute::returning_columns(reader, tables, &insert.table, &insert.returning)
        }
        Statement::Update(update) => crate::joined_dml::update_columns(reader, tables, update),
        Statement::Delete(delete) => crate::joined_dml::delete_columns(reader, tables, delete),
        Statement::Merge(merge) => crate::merge::returned_columns(reader, tables, merge),
        _ => Ok(None),
    }
}

fn record(
    frame: &mut Frame,
    materialized: &mut Vec<Materialized>,
    number: usize,
    name: &Name,
    column_names: &[Name],
    result: Option<QueryResult>,
) -> SqlResult<()> {
    let variable =
        match result.and_then(|result| result.columns.map(|columns| (columns, result.rows))) {
            Some((columns, rows)) => {
                let variable = variable_name(number, &name.text);
                frame.insert(
                    variable.clone(),
                    TableVariable {
                        columns: renamed(columns, column_names, name)?,
                        rows,
                        rules: crate::table_variables::TableVariableRules::default(),
                    },
                );
                Some(variable)
            }
            None => None,
        };
    materialized.push(Materialized {
        name: name.text.clone(),
        variable,
    });
    Ok(())
}

pub(crate) fn run(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    with: &WithStatement,
    binding: &Binding<'_>,
) -> SqlResult<QueryResult> {
    run_checking_targets(writer, tables, with, binding, &|_| Ok(()))
}

pub(crate) fn run_checking_targets(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    with: &WithStatement,
    binding: &Binding<'_>,
    check_target: &dyn Fn(&Statement) -> SqlResult<()>,
) -> SqlResult<QueryResult> {
    let changes_rows = with
        .tables
        .iter()
        .any(|table| matches!(table, WithTable::Modifying { .. }));
    if changes_rows && crate::constraints::current_dialect() == crate::Dialect::PostgreSql {
        let mut remembering = RememberingWrite::new(writer);
        return run_parts(&mut remembering, tables, with, binding, check_target, RowsRead::BeforeStatement);
    }
    run_parts(writer, tables, with, binding, check_target, RowsRead::AsStored)
}

/// Runs the parts one after another. In PostgreSQL they all read the rows as they were before
/// the statement, whatever the parts before them changed.
fn run_parts(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    with: &WithStatement,
    binding: &Binding<'_>,
    check_target: &dyn Fn(&Statement) -> SqlResult<()>,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let mut frame: Frame = (*crate::table_variables::current()).clone();
    let mut materialized: Vec<Materialized> = Vec::with_capacity(with.tables.len());
    for (number, table) in with.tables.iter().enumerate() {
        match table {
            WithTable::Query(common) => {
                let mut statement = Statement::Query(Box::new(table_query(common, with.recursive)));
                replace_in_statement(&mut statement, &materialized)?;
                let result = {
                    let _entered = entered(&frame);
                    bind(binding, writer, tables, &mut statement)?;
                    prepare_calls(writer, tables, binding, &mut statement)?;
                    run_statement(writer, tables, &statement, rows_read)?
                };
                record(
                    &mut frame,
                    &mut materialized,
                    number,
                    &common.name,
                    &common.column_names,
                    Some(result),
                )?;
            }
            WithTable::Modifying {
                name,
                column_names,
                statement,
            } => {
                let mut statement = (**statement).clone();
                replace_in_statement(&mut statement, &materialized)?;
                let result = {
                    let _entered = entered(&frame);
                    bind(binding, writer, tables, &mut statement)?;
                    check_target(&statement)?;
                    prepare_calls(writer, tables, binding, &mut statement)?;
                    run_statement(writer, tables, &statement, rows_read)?
                };
                record(
                    &mut frame,
                    &mut materialized,
                    number,
                    name,
                    column_names,
                    Some(result),
                )?;
            }
        }
    }
    let mut body = with.body.clone();
    replace_in_statement(&mut body, &materialized)?;
    let _entered = entered(&frame);
    bind(binding, writer, tables, &mut body)?;
    check_target(&body)?;
    prepare_calls(writer, tables, binding, &mut body)?;
    run_statement(writer, tables, &body, rows_read)
}

/// The name `variable`, a relation a part of a `WITH` statement reads, was given in the statement.
pub(crate) fn common_table_of(variable: &str) -> Option<&str> {
    let numbered = variable
        .strip_prefix(crate::temp_tables::HIDDEN_COLUMN_MARKER)?
        .strip_prefix("with ")?;
    numbered.split_once(' ').map(|(_, name)| name)
}

/// Hands `visit` each part of `with`, bound where it would run, and last the statement itself,
/// which has no name. No part runs: the later ones see its columns without rows.
pub(crate) fn visit_parts(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    with: &WithStatement,
    binding: &Binding<'_>,
    visit: &mut dyn FnMut(&mut TableCache, Option<&Name>, &Statement) -> SqlResult<()>,
) -> SqlResult<()> {
    let mut frame: Frame = (*crate::table_variables::current()).clone();
    let mut materialized: Vec<Materialized> = Vec::with_capacity(with.tables.len());
    for (number, table) in with.tables.iter().enumerate() {
        let (name, column_names, mut statement) = match table {
            WithTable::Query(common) => (
                &common.name,
                &common.column_names,
                Statement::Query(Box::new(table_query(common, with.recursive))),
            ),
            WithTable::Modifying {
                name,
                column_names,
                statement,
            } => (name, column_names, (**statement).clone()),
        };
        replace_in_statement(&mut statement, &materialized)?;
        let columns = {
            let _entered = entered(&frame);
            bind(binding, reader, tables, &mut statement)?;
            visit(tables, Some(name), &statement)?;
            described(reader, tables, &statement)?
        };
        let result =
            columns.map(|columns| QueryResult::rows("SELECT 0".to_owned(), columns, Vec::new()));
        record(
            &mut frame,
            &mut materialized,
            number,
            name,
            column_names,
            result,
        )?;
    }
    let mut body = with.body.clone();
    replace_in_statement(&mut body, &materialized)?;
    let _entered = entered(&frame);
    bind(binding, reader, tables, &mut body)?;
    visit(tables, None, &body)
}

pub(crate) fn describe(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    with: &WithStatement,
    binding: &Binding<'_>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    let mut columns = None;
    visit_parts(reader, tables, with, binding, &mut |tables, name, statement| {
        if name.is_none() {
            columns = described(reader, tables, statement)?;
        }
        Ok(())
    })?;
    Ok(columns)
}

pub(crate) fn classify(
    with: &WithStatement,
    keys: &mut crate::destructive::CatalogLookup<'_>,
) -> Option<crate::destructive::DestructiveStatement> {
    let mut found = None;
    for table in &with.tables {
        let part = match table {
            WithTable::Modifying { statement, .. } => crate::destructive::classify(statement, keys),
            WithTable::Query(common) => crate::destructive::query_runs_code(&common.query),
        };
        found = crate::destructive::DestructiveStatement::combined(found, part);
    }
    let body = crate::destructive::classify(&with.body, keys);
    crate::destructive::DestructiveStatement::combined(found, body)
}
