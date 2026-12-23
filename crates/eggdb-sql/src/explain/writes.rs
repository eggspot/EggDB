use super::{ExpressionText, Spelling, explained, joined_write_plan, nested, relation_text};
use crate::ast::{
    Delete, Expr, FromClause, Insert, InsertSource, InsertValue, Join, JoinCondition, JoinKind, MergeStatement,
    OnDuplicate, SelectItem, SetOperator, Statement, TableReference, Update, WithStatement,
};
use crate::error::SqlResult;
use crate::execute::{self, ExplainedQuery, TableCache};
use crate::joined_dml::every_column_select;
use crate::name_resolution::{Binding, read_by_query};
use crate::schemas::base_name;
use crate::settings::Settings;
use crate::store::KeyValueRead;
use crate::triggers::TriggerEvent;

/// PostgreSQL's node for a statement that changes rows: its line (`Update on t`), the lines
/// under it (the partitions it writes, how it settles conflicts) and the plan that finds the rows.
pub(crate) struct Modification {
    pub(super) line: String,
    pub(super) details: Vec<String>,
    pub(super) source: ExplainedQuery,
}

impl Modification {
    fn plan(self) -> ExplainedQuery {
        ExplainedQuery {
            modification: Some(Box::new(self)),
            ..ExplainedQuery::default()
        }
    }
}

/// The plan PostgreSQL's `EXPLAIN` shows for `statement`.
pub(super) fn explain_statement(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    binding: &Binding<'_>,
    statement: &Statement,
) -> SqlResult<ExplainedQuery> {
    match statement {
        Statement::Insert(insert) => explain_insert(reader, tables, binding.settings, insert),
        Statement::Update(update) => explain_update(reader, tables, binding.settings, update),
        Statement::Delete(delete) => explain_delete(reader, tables, binding.settings, delete),
        Statement::Merge(merge) => explain_merge(reader, tables, binding.settings, merge),
        Statement::With(with) => explain_with(reader, tables, binding, with),
        Statement::CreateTableAs(create) => explain_statement(reader, tables, binding, &create.query),
        _ => explained(reader, tables, statement, true),
    }
}

fn target_line(verb: &str, target: &TableReference) -> String {
    let label = target.alias.as_deref().unwrap_or(&target.name.text);
    format!("{verb} on {}", relation_text(&target.name.text, label))
}

/// The rows a statement on the view `target` reads for the view's `INSTEAD OF` triggers; `None`
/// for a table, and for a view without a trigger for `event`.
fn rows_for_triggers(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    target: &TableReference,
    event: TriggerEvent,
) -> SqlResult<Option<TableReference>> {
    if !crate::updatable_views::is_view(reader, tables, target)?
        || !crate::triggers::has_instead_of(reader, &target.name.text, event)?
    {
        return Ok(None);
    }
    read_by_query(reader, tables, Some(settings), target).map(Some)
}

fn select_plan(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    from: FromClause,
    values: Vec<Expr>,
    filter: Option<&Expr>,
) -> SqlResult<ExplainedQuery> {
    let position = from.first.name.position;
    let mut items = vec![SelectItem::Wildcard {
        qualifier: None,
        position,
    }];
    items.extend(values.into_iter().map(|expr| SelectItem::Expr { expr, alias: None }));
    let select = every_column_select(from, items, filter.cloned());
    explained(reader, tables, &Statement::Select(select), true)
}

fn appended(mut plans: Vec<ExplainedQuery>) -> ExplainedQuery {
    if plans.len() < 2 {
        return plans.pop().unwrap_or_default();
    }
    ExplainedQuery {
        set_operation: Some(Box::new(nested::SetOperationPlan {
            operator: SetOperator::Union,
            all: true,
            branches: plans,
        })),
        ..ExplainedQuery::default()
    }
}

/// The partitions or inheriting tables a statement on `target` writes, a line for each, and the
/// plan that finds the rows of all of them, from `plan` for one table.
fn written_members(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    verb: &str,
    target: &TableReference,
    filter: Option<&Expr>,
    plan: &dyn Fn(&mut TableCache, &TableReference) -> SqlResult<ExplainedQuery>,
) -> SqlResult<(Vec<String>, ExplainedQuery)> {
    let table = tables.require(reader, &target.name)?;
    let Some(members) = crate::partition_dml::members_of(reader, tables, &table, target, filter)? else {
        return Ok((Vec::new(), plan(tables, target)?));
    };
    let label = target.alias.clone().unwrap_or_else(|| base_name(&table.name).to_owned());
    let mut lines = Vec::new();
    let mut plans = Vec::new();
    for (at, member) in members.references(target).iter().enumerate() {
        let numbered = format!("{label}_{}", at + 1);
        lines.push(format!("{verb} on {}", relation_text(&member.name.text, &numbered)));
        let mut found = plan(tables, member)?;
        if let Some(source) = found.sources.iter_mut().find(|source| source.label == label) {
            source.label = numbered;
        }
        plans.push(found);
    }
    Ok((lines, appended(plans)))
}

fn assigned_values<'v>(values: impl Iterator<Item = &'v InsertValue>) -> Vec<Expr> {
    values
        .filter_map(|value| match value {
            InsertValue::Expr(expr) if crate::subquery::mentions_subquery(expr) => Some(expr.clone()),
            _ => None,
        })
        .collect()
}

fn explain_update(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    update: &Update,
) -> SqlResult<ExplainedQuery> {
    if let Some(rows) = rows_for_triggers(reader, tables, settings, &update.table, TriggerEvent::Update)? {
        let values = assigned_values(update.assignments.iter().map(|(_, value)| value));
        let from = FromClause {
            first: rows,
            joins: Vec::new(),
        };
        return Ok(Modification {
            line: target_line("Update", &update.table),
            details: Vec::new(),
            source: select_plan(reader, tables, from, values, update.filter.as_ref())?,
        }
        .plan());
    }
    if update.from.is_none() && crate::updatable_views::is_view(reader, tables, &update.table)? {
        let on_table = crate::updatable_views::update_on_table(reader, tables, update)?;
        return explain_update(reader, tables, settings, &on_table.statement);
    }
    let table = tables.require_target(reader, &update.table.name, "update")?;
    let filter = update.filter.as_ref();
    let (details, source) = match &update.from {
        Some(joined) => {
            execute::updated_columns(&table, &update.assignments)?;
            written_members(reader, tables, "Update", &update.table, filter, &|tables, member| {
                joined_write_plan(reader, tables, member, joined, filter, true)
            })?
        }
        None => {
            execute::check_assignments(&table, update)?;
            written_members(reader, tables, "Update", &update.table, filter, &|tables, member| {
                let on_member = Update {
                    table: member.clone(),
                    ..update.clone()
                };
                explained(reader, tables, &Statement::Update(on_member), true)
            })?
        }
    };
    Ok(Modification {
        line: target_line("Update", &update.table),
        details,
        source,
    }
    .plan())
}

fn explain_delete(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    delete: &Delete,
) -> SqlResult<ExplainedQuery> {
    if let Some(rows) = rows_for_triggers(reader, tables, settings, &delete.table, TriggerEvent::Delete)? {
        let from = FromClause {
            first: rows,
            joins: Vec::new(),
        };
        return Ok(Modification {
            line: target_line("Delete", &delete.table),
            details: Vec::new(),
            source: select_plan(reader, tables, from, Vec::new(), delete.filter.as_ref())?,
        }
        .plan());
    }
    if delete.using.is_none() && crate::updatable_views::is_view(reader, tables, &delete.table)? {
        let on_table = crate::updatable_views::delete_on_table(reader, tables, delete)?;
        return explain_delete(reader, tables, settings, &on_table);
    }
    tables.require_target(reader, &delete.table.name, "delete from")?;
    let filter = delete.filter.as_ref();
    let (details, source) = written_members(reader, tables, "Delete", &delete.table, filter, &|tables, member| {
        match &delete.using {
            Some(joined) => joined_write_plan(reader, tables, member, joined, filter, true),
            None => {
                let on_member = Delete {
                    table: member.clone(),
                    ..delete.clone()
                };
                explained(reader, tables, &Statement::Delete(on_member), true)
            }
        }
    })?;
    Ok(Modification {
        line: target_line("Delete", &delete.table),
        details,
        source,
    }
    .plan())
}

fn inserted_rows_plan(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    source: &InsertSource,
) -> SqlResult<ExplainedQuery> {
    match source {
        InsertSource::DefaultValues => Ok(ExplainedQuery::default()),
        InsertSource::Values(rows) => {
            let read = assigned_values(rows.iter().flatten());
            let mut plan = if read.is_empty() {
                ExplainedQuery::default()
            } else {
                let select = crate::triggers::constant_select(read);
                explained(reader, tables, &Statement::Select(select), true)?
            };
            plan.value_rows = rows.len();
            Ok(plan)
        }
        InsertSource::Query(query) => {
            let statement = match query.plain_select() {
                Some(select) => Statement::Select(select.clone()),
                None => Statement::Query(query.clone()),
            };
            explained(reader, tables, &statement, true)
        }
    }
}

fn conflict_details(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    insert: &Insert,
) -> SqlResult<Vec<String>> {
    let (resolution, filter) = match &insert.on_duplicate {
        OnDuplicate::Ignore => ("NOTHING", None),
        OnDuplicate::Update(_, filter) => ("UPDATE", filter.as_ref()),
        OnDuplicate::Fail | OnDuplicate::Replace => return Ok(Vec::new()),
    };
    let mut details = vec![format!("Conflict Resolution: {resolution}")];
    if let Some(target) = &insert.conflict_target {
        let table = tables.require(reader, &insert.table.name)?;
        let index = execute::arbiter_index_name(&table, target, insert.table.alias.as_deref())?;
        details.push(format!("Conflict Arbiter Indexes: {index}"));
    }
    if let Some(filter) = filter {
        let text = ExpressionText {
            spelling: Spelling::PostgreSql,
            qualifier: None,
            bare_columns: false,
            subplans: &[],
            select_numbers: &[],
        }
        .text(filter);
        details.push(format!("Conflict Filter: {text}"));
    }
    Ok(details)
}

fn explain_insert(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    insert: &Insert,
) -> SqlResult<ExplainedQuery> {
    let mut details = Vec::new();
    if crate::updatable_views::is_view(reader, tables, &insert.table)? {
        if !crate::triggers::has_instead_of(reader, &insert.table.name.text, TriggerEvent::Insert)? {
            let on_table = crate::updatable_views::insert_on_table(reader, tables, insert)?;
            return explain_insert(reader, tables, settings, &on_table.statement);
        }
    } else {
        let table = tables.require_target(reader, &insert.table.name, "insert into")?;
        execute::check_insert_columns(&table, insert)?;
        details = conflict_details(reader, tables, insert)?;
    }
    Ok(Modification {
        line: target_line("Insert", &insert.table),
        details,
        source: inserted_rows_plan(reader, tables, &insert.source)?,
    }
    .plan())
}

/// The join a `MERGE` finds its rows with: one that keeps the source rows no target row matches
/// when a `WHEN NOT MATCHED` clause wants them, and the target rows for `BY SOURCE` clauses.
fn merge_join(merge: &MergeStatement) -> JoinKind {
    match (merge.inserts.is_empty(), merge.by_source.is_empty()) {
        (true, true) => JoinKind::Inner,
        (false, true) => JoinKind::Left,
        (true, false) => JoinKind::Right,
        (false, false) => JoinKind::Full,
    }
}

fn explain_merge(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    settings: &Settings,
    merge: &MergeStatement,
) -> SqlResult<ExplainedQuery> {
    let (merge, on_view) = crate::merge::statement_on_target(reader, tables, merge)?;
    let mut details = Vec::new();
    if !on_view {
        let table = tables.require_target(reader, &merge.target.name, "merge into")?;
        if let Some(members) = crate::partition_dml::members_of(reader, tables, &table, &merge.target, None)? {
            let label = merge.target.alias.as_deref().unwrap_or(base_name(&table.name));
            let line = |(at, member): (usize, &TableReference)| {
                format!("Merge on {}", relation_text(&member.name.text, &format!("{label}_{}", at + 1)))
            };
            details = members.references(&merge.target).iter().enumerate().map(line).collect();
        }
    }
    let mut target = read_by_query(reader, tables, Some(settings), &merge.target)?;
    if target.alias.is_none() {
        target.alias = Some(base_name(&merge.target.name.text).to_owned());
    }
    let from = FromClause {
        first: merge_source(&merge),
        joins: vec![Join {
            kind: merge_join(&merge),
            table: target,
            condition: JoinCondition::On(merge.on.clone()),
            lateral_keys: None,
        }],
    };
    Ok(Modification {
        line: target_line("Merge", &merge.target),
        details,
        source: select_plan(reader, tables, from, Vec::new(), None)?,
    }
    .plan())
}

fn merge_source(merge: &MergeStatement) -> TableReference {
    let every_column = matches!(merge.source.items.as_slice(), [SelectItem::Wildcard { qualifier: None, .. }]);
    let single = merge.source.from.as_ref().filter(|from| every_column && from.joins.is_empty());
    let mut source = match single {
        Some(from) if merge.source.filter.is_none() => from.first.clone(),
        _ => {
            let label = merge.source_label.as_deref().unwrap_or("source");
            crate::joined_dml::derived_from(merge.source.clone(), label, merge.target.name.position)
        }
    };
    if let Some(label) = &merge.source_label {
        source.alias = Some(label.clone());
    }
    source
}

fn explain_with(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    binding: &Binding<'_>,
    with: &WithStatement,
) -> SqlResult<ExplainedQuery> {
    let mut parts: Vec<(String, ExplainedQuery)> = Vec::with_capacity(with.tables.len());
    let mut body = ExplainedQuery::default();
    crate::with_statement::visit_parts(reader, tables, with, binding, &mut |tables, name, statement| {
        let mut plan = explain_statement(reader, tables, binding, statement)?;
        match name {
            Some(name) if plan.modification.is_none() => {
                let own = plan.ctes.pop().map_or(plan, |(_, own)| own);
                parts.push((name.text.clone(), own));
            }
            Some(name) => parts.push((name.text.clone(), plan)),
            None => body = plan,
        }
        Ok(())
    })?;
    parts.append(&mut body.ctes);
    body.ctes = parts;
    Ok(body)
}
