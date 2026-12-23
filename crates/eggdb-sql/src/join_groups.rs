use crate::ast::{
    DerivedTable, Expr, ExprKind, FromClause, GeneratedTable, Join, JoinCondition, JoinKind, Name, Query, Select,
    SelectItem, SetExpr, TableReference,
};
use crate::dialect::Dialect;
use crate::eval::children;
use crate::temp_tables::{HIDDEN_COLUMN_MARKER, part_wildcard, wildcard_part};

const UNNAMED_JOIN: &str = "unnamed_join";

fn group_label(position: usize) -> String {
    format!("{HIDDEN_COLUMN_MARKER}join {position}")
}

fn is_group_label(label: &str) -> bool {
    label
        .strip_prefix(HIDDEN_COLUMN_MARKER)
        .is_some_and(|rest| rest.starts_with("join "))
}

/// The name a plan shows for a `FROM` item: a parenthesized join without an alias has none of
/// its own.
pub(crate) fn shown_label(label: &str) -> &str {
    if is_group_label(label) { UNNAMED_JOIN } else { label }
}

/// The tables of a parenthesized join without an alias, whose own names the query around it can
/// still use; `None` for every other `FROM` item.
pub(crate) fn members(reference: &TableReference) -> Option<&FromClause> {
    if !reference.alias.as_deref().is_some_and(is_group_label) {
        return None;
    }
    match &reference.derived.as_ref()?.query.body {
        SetExpr::Select(select) => select.from.as_ref(),
        _ => None,
    }
}

/// Whether `select` is the query a parenthesized join without an alias became.
pub(crate) fn is_group_select(select: &Select) -> bool {
    select.items.iter().any(
        |item| matches!(item, SelectItem::Wildcard { qualifier: Some(qualifier), .. } if wildcard_part(qualifier).is_some()),
    )
}

fn references(from: &FromClause) -> impl Iterator<Item = &TableReference> {
    std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
}

/// The names the rest of a query can qualify a `FROM` item's columns with: its alias or table
/// name, or for a parenthesized join without an alias, those of everything inside it.
pub(crate) fn labels_of(reference: &TableReference) -> Vec<String> {
    match members(reference) {
        Some(from) => labels_in(from),
        None => vec![reference.alias.clone().unwrap_or_else(|| {
            crate::schemas::base_name(&reference.name.text).to_owned()
        })],
    }
}

fn labels_in(from: &FromClause) -> Vec<String> {
    let mut labels: Vec<String> = references(from)
        .filter(|reference| reference.derived.is_none() || reference.alias.is_some())
        .flat_map(labels_of)
        .collect();
    labels.extend(from.joins.iter().filter_map(|join| match &join.condition {
        JoinCondition::Using { alias, .. } => alias.clone(),
        _ => None,
    }));
    labels
}

fn may_be_lateral(reference: &TableReference) -> bool {
    reference.derived.as_ref().is_some_and(|derived| derived.lateral)
        || matches!(reference.generated.as_deref(), Some(GeneratedTable::Function(_)))
}

fn wildcard(qualifier: Option<String>, position: usize) -> SelectItem {
    SelectItem::Wildcard { qualifier, position }
}

/// A parenthesized join as one `FROM` item: a subquery that reads `*` over it. Without an alias,
/// it also gives every column of each table inside under a hidden name, so the query around it
/// can say `b.x` for `a LEFT JOIN (b JOIN c ON ...) ON ...`.
pub(crate) fn reference(
    tables: FromClause,
    alias: Option<String>,
    column_names: Vec<Name>,
    position: usize,
) -> TableReference {
    let lateral = references(&tables).any(may_be_lateral);
    let mut items = vec![wildcard(None, position)];
    let label = match alias {
        Some(alias) => alias,
        None => {
            items.extend(
                labels_in(&tables)
                    .iter()
                    .map(|label| wildcard(Some(part_wildcard(label)), position)),
            );
            group_label(position)
        }
    };
    let mut select = crate::parser::every_column_of(tables.first, position);
    select.items = items;
    if let Some(from) = &mut select.from {
        from.joins = tables.joins;
    }
    TableReference {
        name: Name {
            text: label.clone(),
            position,
        },
        alias: Some(label),
        derived: Some(Box::new(DerivedTable {
            query: Query::of_select(select, position),
            column_names,
            dialect: Dialect::PostgreSql,
            lateral,
            hierarchy: None,
            barrier: false,
        })),
        generated: None,
        only: false,
        partition_selection: None,
        system_time: None,
    }
}

fn names_only_qualified_columns(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Column { qualifier, .. } => qualifier.is_some(),
        ExprKind::Subquery(_) => false,
        _ => children(expr).into_iter().all(names_only_qualified_columns),
    }
}

fn is_inner(kind: JoinKind) -> bool {
    matches!(kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Comma)
}

fn is_plain_condition(condition: &JoinCondition) -> bool {
    match condition {
        JoinCondition::Always => true,
        JoinCondition::On(on) => names_only_qualified_columns(on),
        JoinCondition::Using { .. } | JoinCondition::Natural => false,
    }
}

fn collect_qualifiers<'e>(expr: &'e Expr, found: &mut Vec<&'e str>) {
    if let ExprKind::Column {
        qualifier: Some(qualifier),
        ..
    } = &expr.kind
    {
        found.push(qualifier);
    }
    for child in children(expr) {
        collect_qualifiers(child, found);
    }
}

fn add_condition(join: &mut Join, extra: Expr) {
    let position = extra.position;
    let condition = match std::mem::replace(&mut join.condition, JoinCondition::Always) {
        JoinCondition::On(existing) => Expr {
            kind: ExprKind::And(vec![existing, extra]),
            position,
        },
        _ => extra,
    };
    join.kind = JoinKind::Inner;
    join.condition = JoinCondition::On(condition);
}

/// Adds the parenthesized join `group` to the joins read so far. After a comma it is the join
/// its tables make without the parentheses; joined by inner joins only, its tables join one after
/// another, each condition at the first table that has its columns, so keys and indexes serve
/// them; anything else is one item of its own.
pub(crate) fn add(joins: &mut Vec<Join>, kind: JoinKind, group: FromClause, condition: JoinCondition, position: usize) {
    let flat = is_inner(kind)
        && is_plain_condition(&condition)
        && group
            .joins
            .iter()
            .all(|join| is_inner(join.kind) && is_plain_condition(&join.condition));
    if kind != JoinKind::Comma && !flat {
        joins.push(Join {
            kind,
            table: reference(group, None, Vec::new(), position),
            condition,
            lateral_keys: None,
        });
        return;
    }
    let start = joins.len();
    joins.push(Join {
        kind: if kind == JoinKind::Comma { kind } else { JoinKind::Cross },
        table: group.first,
        condition: JoinCondition::Always,
        lateral_keys: None,
    });
    joins.extend(group.joins.into_iter().map(|mut join| {
        if kind != JoinKind::Comma && join.kind == JoinKind::Comma {
            join.kind = JoinKind::Cross;
        }
        join
    }));
    let JoinCondition::On(on) = condition else {
        return;
    };
    let conjuncts = match on.kind {
        ExprKind::And(parts) => parts,
        kind => vec![Expr {
            kind,
            position: on.position,
        }],
    };
    for conjunct in conjuncts {
        let mut qualifiers = Vec::new();
        collect_qualifiers(&conjunct, &mut qualifiers);
        let place = joins
            .iter()
            .enumerate()
            .skip(start)
            .rev()
            .find(|(_, join)| {
                labels_of(&join.table)
                    .iter()
                    .any(|label| qualifiers.contains(&label.as_str()))
            })
            .map_or(start, |(at, _)| at);
        if let Some(join) = joins.get_mut(place) {
            add_condition(join, conjunct);
        }
    }
}

fn starts_own_scope(joins: &[Join]) -> bool {
    joins.iter().any(|join| {
        matches!(join.kind, JoinKind::Right | JoinKind::Full)
            || matches!(join.condition, JoinCondition::Using { .. } | JoinCondition::Natural)
    })
}

/// Keeps the comma-separated items of a list with a `LATERAL` item apart: joining a lateral item
/// back on the values it names turns the commas before it into cross joins, which would widen
/// what a later `RIGHT`, `FULL`, `USING` or `NATURAL` join takes as its left side.
pub(crate) fn with_separate_items(from: FromClause) -> FromClause {
    let has_comma = from.joins.iter().any(|join| join.kind == JoinKind::Comma);
    if !has_comma || !references(&from).any(may_be_lateral) {
        return from;
    }
    let mut separate = FromClause {
        first: from.first,
        joins: Vec::new(),
    };
    let mut lists: Vec<FromClause> = Vec::new();
    for join in from.joins {
        if join.kind == JoinKind::Comma {
            lists.push(FromClause {
                first: join.table,
                joins: Vec::new(),
            });
        } else {
            lists.last_mut().unwrap_or(&mut separate).joins.push(join);
        }
    }
    for list in lists {
        let grouped = starts_own_scope(&list.joins);
        let position = list.first.name.position;
        let (table, joins) = if grouped {
            (reference(list, None, Vec::new(), position), Vec::new())
        } else {
            (list.first, list.joins)
        };
        separate.joins.push(Join {
            kind: JoinKind::Comma,
            table,
            condition: JoinCondition::Always,
            lateral_keys: None,
        });
        separate.joins.extend(joins);
    }
    separate
}
