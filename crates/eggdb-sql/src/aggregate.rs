use crate::ast::{
    AggregateFunction, Expr, ExprKind, Literal, OrderItem, Select, SelectItem, SubqueryState,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, check_columns, first_aggregate, output_name};
use crate::hash_index::SeededIntegerHash;
use crate::memory::WorkMemory;
use crate::numeric::Numeric;
use crate::types::{
    SortDirection, SqlType, Value, compare_in_directions, compare_values, decode_directions,
    encode_directions, equality_key, float_overflow,
};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

pub(crate) type RowFeed<'f> =
    dyn FnMut(&mut dyn FnMut(&[Value]) -> SqlResult<bool>) -> SqlResult<()> + 'f;

#[derive(PartialEq, Eq)]
enum GroupColumn {
    Carried(usize),
    Aggregate(usize),
    Grouping(Vec<usize>),
    GroupId,
}

struct Call {
    function: AggregateFunction,
    argument: Option<Expr>,
    argument_type: Option<SqlType>,
    distinct: bool,
    position: usize,
    shape: Expr,
}

pub(crate) const ORDERED_ARGUMENTS: &str = "ordered_aggregate_arguments";
pub(crate) const FILTERED_ARGUMENTS: &str = "filtered_aggregate_arguments";
pub(crate) const ORDERED_SET_ARGUMENTS: &str = "ordered_set_arguments";
pub(crate) const MYSQL_ANY_VALUE: &str = "mysql_any_value";

pub(crate) fn filtered(expr: Expr, condition: Expr) -> Expr {
    let ExprKind::Aggregate {
        function,
        argument,
        distinct,
    } = expr.kind
    else {
        return expr;
    };
    let position = expr.position;
    let mut arguments = vec![condition];
    arguments.extend(argument.map(|argument| *argument));
    Expr {
        kind: ExprKind::Aggregate {
            function,
            argument: Some(Box::new(Expr {
                kind: ExprKind::Function {
                    name: FILTERED_ARGUMENTS.to_owned(),
                    arguments,
                },
                position,
            })),
            distinct,
        },
        position,
    }
}

fn filtered_parts(argument: &Expr) -> (Option<&Expr>, Option<&Expr>) {
    if let ExprKind::Function { name, arguments } = &argument.kind
        && name == FILTERED_ARGUMENTS
        && let [condition, rest @ ..] = arguments.as_slice()
    {
        return (Some(condition), rest.first());
    }
    (None, Some(argument))
}

fn unfiltered(argument: &Expr) -> Option<&Expr> {
    filtered_parts(argument).1
}

pub(crate) fn ordered_arguments(argument: Expr, order: Vec<OrderItem>) -> Expr {
    let position = argument.position;
    let directions = encode_directions(&order.iter().map(SortDirection::of).collect::<Vec<_>>());
    let mut arguments = Vec::with_capacity(order.len() + 2);
    arguments.push(argument);
    arguments.push(Expr {
        kind: ExprKind::Literal(Literal::String(directions)),
        position,
    });
    arguments.extend(order.into_iter().map(|item| item.expr));
    Expr {
        kind: ExprKind::Function {
            name: ORDERED_ARGUMENTS.to_owned(),
            arguments,
        },
        position,
    }
}

/// The value an aggregate takes from each row: what a JSON object's member holds, or the
/// aggregate's only argument.
pub(crate) fn member_value(argument: &Expr) -> &Expr {
    let (argument, _) = ordered_parts(argument);
    joined_parts(argument).map_or(argument, |(_, value)| value)
}

fn ordered_parts(argument: &Expr) -> (&Expr, Option<(&str, &[Expr])>) {
    if let ExprKind::Function { name, arguments } = &argument.kind
        && name == ORDERED_ARGUMENTS
        && let [inner, directions, keys @ ..] = arguments.as_slice()
        && let ExprKind::Literal(Literal::String(directions)) = &directions.kind
    {
        return (inner, Some((directions.as_str(), keys)));
    }
    (argument, None)
}

#[derive(Clone)]
pub(crate) struct OrderedInput {
    keys: Vec<Value>,
    value: Value,
    extra: Option<Value>,
}

pub(crate) struct Grouping {
    keys: Vec<Expr>,
    sets: Option<crate::grouping_sets::ExpandedSets>,
    group_columns: Vec<GroupColumn>,
    calls: Vec<Call>,
    pub(crate) items: Vec<SelectItem>,
    pub(crate) having: Option<Expr>,
    pub(crate) order: Vec<Option<Expr>>,
    pub(crate) distinct_on: Vec<Option<Expr>>,
}

pub(crate) struct OutputItem {
    pub(crate) expr: Expr,
    pub(crate) name: String,
}

fn grouping_error(message: impl Into<String>, position: usize) -> SqlError {
    SqlError::new(SqlState::GROUPING_ERROR, message).at(position)
}

pub(crate) fn rebuild(
    expr: &Expr,
    child: &mut dyn FnMut(&Expr) -> SqlResult<Expr>,
) -> SqlResult<Expr> {
    let kind = match &expr.kind {
        ExprKind::Literal(_)
        | ExprKind::Column { .. }
        | ExprKind::Slot { .. }
        | ExprKind::SessionValue { .. }
        | ExprKind::CurrentSetting { .. }
        | ExprKind::OuterColumn { .. }
        | ExprKind::Constant { .. } => expr.kind.clone(),
        ExprKind::Subquery(subquery) => {
            let mut rebuilt = subquery.clone();
            if let Some(operand) = rebuilt.test.operand_mut() {
                *operand = child(operand)?;
            }
            for aggregate in &mut rebuilt.outer_aggregates {
                *aggregate = child(aggregate)?;
            }
            ExprKind::Subquery(rebuilt)
        }
        ExprKind::Unary(operator, operand) => ExprKind::Unary(*operator, Box::new(child(operand)?)),
        ExprKind::And(operands) => {
            ExprKind::And(operands.iter().map(&mut *child).collect::<SqlResult<_>>()?)
        }
        ExprKind::Or(operands) => {
            ExprKind::Or(operands.iter().map(&mut *child).collect::<SqlResult<_>>()?)
        }
        ExprKind::Binary(operator, left, right) => {
            ExprKind::Binary(*operator, Box::new(child(left)?), Box::new(child(right)?))
        }
        ExprKind::IsNull { expr, negated } => ExprKind::IsNull {
            expr: Box::new(child(expr)?),
            negated: *negated,
        },
        ExprKind::IsTruth {
            expr,
            test,
            negated,
        } => ExprKind::IsTruth {
            expr: Box::new(child(expr)?),
            test: *test,
            negated: *negated,
        },
        ExprKind::IsDistinctFrom {
            left,
            right,
            negated,
        } => ExprKind::IsDistinctFrom {
            left: Box::new(child(left)?),
            right: Box::new(child(right)?),
            negated: *negated,
        },
        ExprKind::Between {
            expr,
            low,
            high,
            negated,
        } => ExprKind::Between {
            expr: Box::new(child(expr)?),
            low: Box::new(child(low)?),
            high: Box::new(child(high)?),
            negated: *negated,
        },
        ExprKind::InList {
            expr,
            list,
            negated,
        } => ExprKind::InList {
            expr: Box::new(child(expr)?),
            list: list.iter().map(&mut *child).collect::<SqlResult<_>>()?,
            negated: *negated,
        },
        ExprKind::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => ExprKind::Like {
            expr: Box::new(child(expr)?),
            pattern: Box::new(child(pattern)?),
            negated: *negated,
            case_insensitive: *case_insensitive,
        },
        ExprKind::Cast { expr, sql_type } => ExprKind::Cast {
            expr: Box::new(child(expr)?),
            sql_type: *sql_type,
        },
        ExprKind::Case {
            operand,
            branches,
            otherwise,
        } => ExprKind::Case {
            operand: operand
                .as_deref()
                .map(|inner| child(inner).map(Box::new))
                .transpose()?,
            branches: branches
                .iter()
                .map(|(condition, result)| Ok((child(condition)?, child(result)?)))
                .collect::<SqlResult<_>>()?,
            otherwise: otherwise
                .as_deref()
                .map(|inner| child(inner).map(Box::new))
                .transpose()?,
        },
        ExprKind::Function { name, arguments } => ExprKind::Function {
            name: name.clone(),
            arguments: arguments
                .iter()
                .map(&mut *child)
                .collect::<SqlResult<_>>()?,
        },
        ExprKind::SqliteFunction { name, arguments } => ExprKind::SqliteFunction {
            name,
            arguments: arguments
                .iter()
                .map(&mut *child)
                .collect::<SqlResult<_>>()?,
        },
        ExprKind::OracleFunction { name, arguments } => ExprKind::OracleFunction {
            name,
            arguments: arguments
                .iter()
                .map(&mut *child)
                .collect::<SqlResult<_>>()?,
        },
        ExprKind::SqlServerFunction {
            function,
            arguments,
        } => ExprKind::SqlServerFunction {
            function: *function,
            arguments: arguments
                .iter()
                .map(&mut *child)
                .collect::<SqlResult<_>>()?,
        },
        ExprKind::Aggregate {
            function,
            argument,
            distinct,
        } => ExprKind::Aggregate {
            function: *function,
            argument: argument
                .as_deref()
                .map(|inner| child(inner).map(Box::new))
                .transpose()?,
            distinct: *distinct,
        },
    };
    Ok(Expr {
        kind,
        position: expr.position,
    })
}

pub(crate) fn bind(expr: &Expr, scope: Scope<'_>) -> SqlResult<Expr> {
    match &expr.kind {
        ExprKind::Column { qualifier, name } => {
            let offset = scope.column(qualifier.as_deref(), name, expr.position)?;
            Ok(Expr {
                kind: ExprKind::Slot {
                    index: offset,
                    sql_type: scope.column_type(offset),
                },
                position: expr.position,
            })
        }
        ExprKind::Function { name, .. } if name == crate::json_functions::WHOLE_ROW => {
            Ok(expr.clone())
        }
        _ => rebuild(expr, &mut |child| bind(child, scope)),
    }
}

fn without_positions(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut parts = text.split("position: ");
    kept.extend(parts.next());
    for part in parts {
        kept.push_str(part.trim_start_matches(|character: char| character.is_ascii_digit()));
    }
    kept
}

/// What makes two correlated subqueries of one query the same grouping expression: the same text
/// over the same outer columns, wherever each stands.
fn correlated_shape(subquery: &crate::ast::Subquery, reads: &[usize]) -> Expr {
    let text = without_positions(&format!(
        "{:?} {:?} {reads:?}",
        subquery.test, subquery.query
    ));
    Expr {
        kind: ExprKind::Function {
            name: "*subquery shape*".to_owned(),
            arguments: vec![Expr {
                kind: ExprKind::Literal(Literal::String(text)),
                position: 0,
            }],
        },
        position: 0,
    }
}

pub(crate) fn shape_of(expr: &Expr) -> Expr {
    if let ExprKind::Subquery(subquery) = &expr.kind
        && let SubqueryState::Correlated { reads, .. } = &subquery.state
    {
        return correlated_shape(subquery, reads);
    }
    let mut stripped = rebuild(expr, &mut |child| Ok(shape_of(child))).unwrap_or(Expr {
        kind: ExprKind::Literal(Literal::Null),
        position: 0,
    });
    stripped.position = 0;
    stripped
}

fn static_type(expr: &Expr, scope: Scope<'_>) -> Option<SqlType> {
    match &expr.kind {
        ExprKind::Slot { sql_type, .. } => *sql_type,
        ExprKind::Column { qualifier, name } => scope
            .column(qualifier.as_deref(), name, expr.position)
            .ok()
            .and_then(|offset| scope.column_type(offset)),
        ExprKind::Cast { sql_type, .. } => Some(*sql_type),
        ExprKind::SqlServerFunction {
            function:
                crate::sqlserver_functions::Function::Convert { target, .. }
                | crate::sqlserver_functions::Function::TryConvert { target, .. },
            ..
        } => Some(target.engine_type()),
        _ => None,
    }
}

fn sqlserver_aggregate_input(
    expr: &Expr,
    scope: Scope<'_>,
) -> Option<(AggregateFunction, Option<SqlType>)> {
    let ExprKind::SqlServerFunction {
        function: crate::sqlserver_functions::Function::AggregateResult { function, .. },
        arguments,
    } = &expr.kind
    else {
        return None;
    };
    let [inner] = arguments.as_slice() else {
        return None;
    };
    let ExprKind::Aggregate {
        function: aggregate,
        argument: Some(argument),
        ..
    } = &inner.kind
    else {
        return Some((*function, None));
    };
    let input = argument_type(*aggregate, argument, scope)
        .or_else(|| crate::typing::static_type(argument, scope));
    Some((*function, input))
}

fn result_type(function: AggregateFunction, argument: Option<SqlType>) -> Option<SqlType> {
    match function {
        AggregateFunction::Count | AggregateFunction::ApproxCountDistinct => Some(SqlType::BigInt),
        AggregateFunction::Avg
        | AggregateFunction::Stddev
        | AggregateFunction::StddevSamp
        | AggregateFunction::StddevPop
        | AggregateFunction::Variance
        | AggregateFunction::VarSamp
        | AggregateFunction::VarPop
        | AggregateFunction::OracleStddev
        | AggregateFunction::OracleVariance => match argument? {
            SqlType::Real | SqlType::Double => Some(SqlType::Double),
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt | SqlType::Numeric(_) => {
                Some(SqlType::Numeric(None))
            }
            _ => None,
        },
        AggregateFunction::Sum => match argument? {
            money if crate::money::is_money(money) => Some(money),
            SqlType::SmallInt | SqlType::Integer => Some(SqlType::BigInt),
            SqlType::BigInt | SqlType::Numeric(_) => Some(SqlType::Numeric(None)),
            SqlType::Real => Some(SqlType::Real),
            SqlType::Double => Some(SqlType::Double),
            _ => None,
        },
        AggregateFunction::Min | AggregateFunction::Max => match argument? {
            SqlType::Varchar(_) => Some(SqlType::Text),
            other => Some(other.without_modifier()),
        },
        AggregateFunction::StringAgg => match argument {
            Some(SqlType::Bytea) => Some(SqlType::Bytea),
            _ => Some(SqlType::Text),
        },
        AggregateFunction::JsonAgg | AggregateFunction::JsonObjectAgg => Some(SqlType::Json),
        AggregateFunction::JsonbAgg | AggregateFunction::JsonbObjectAgg => Some(SqlType::Jsonb),
        AggregateFunction::ArrayAgg => {
            argument.and_then(|sql_type| match sql_type.without_modifier() {
                SqlType::Array(element) => Some(SqlType::Array(element)),
                other => crate::arrays::ArrayElement::of(other).map(SqlType::Array),
            })
        }
        AggregateFunction::BoolAnd | AggregateFunction::BoolOr | AggregateFunction::Every => {
            Some(SqlType::Boolean)
        }
        AggregateFunction::PercentileCont => match argument {
            Some(SqlType::Interval { .. }) => argument,
            _ => Some(SqlType::Double),
        },
        AggregateFunction::ApproxPercentileCont => Some(SqlType::Double),
        AggregateFunction::PercentileDisc | AggregateFunction::Mode => {
            argument.map(SqlType::without_modifier)
        }
        AggregateFunction::Rank | AggregateFunction::DenseRank => Some(SqlType::BigInt),
        AggregateFunction::PercentRank | AggregateFunction::CumeDist => Some(SqlType::Double),
        AggregateFunction::RegrCount => Some(SqlType::BigInt),
        AggregateFunction::RegrSxx
        | AggregateFunction::RegrSyy
        | AggregateFunction::RegrSxy
        | AggregateFunction::RegrAvgx
        | AggregateFunction::RegrAvgy
        | AggregateFunction::RegrR2
        | AggregateFunction::RegrSlope
        | AggregateFunction::RegrIntercept
        | AggregateFunction::CovarPop
        | AggregateFunction::CovarSamp
        | AggregateFunction::Corr
        | AggregateFunction::CorrS
        | AggregateFunction::CorrK => Some(SqlType::Double),
        AggregateFunction::AnyValue => argument.map(SqlType::without_modifier),
        AggregateFunction::Native => None,
        AggregateFunction::RangeAgg => crate::ranges::multiranges::aggregate_type(argument),
        AggregateFunction::RangeIntersectAgg => argument,
    }
}

pub(crate) fn window_result_type(
    function: AggregateFunction,
    argument: Option<SqlType>,
) -> Option<SqlType> {
    result_type(function, argument)
}

pub(crate) fn check_window_argument(
    function: AggregateFunction,
    argument: Option<SqlType>,
) -> SqlResult<()> {
    match argument {
        Some(sql_type) => check_argument_type(function, sql_type),
        None => Ok(()),
    }
}

fn joined_parts(argument: &Expr) -> Option<(&Expr, &Expr)> {
    match &argument.kind {
        ExprKind::Function { name, arguments }
            if name == "string_agg_arguments"
                || name == "object_agg_arguments"
                || name == ORDERED_SET_ARGUMENTS
                || name == crate::bivariate_aggregates::PAIRED_ARGUMENTS =>
        {
            match arguments.as_slice() {
                [value, delimiter] => Some((value, delimiter)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn argument_type(
    function: AggregateFunction,
    argument: &Expr,
    scope: Scope<'_>,
) -> Option<SqlType> {
    let (argument, _) = ordered_parts(unfiltered(argument)?);
    match (function, joined_parts(argument)) {
        (AggregateFunction::StringAgg, Some((value, _))) => {
            static_type(value, scope).or_else(|| crate::typing::static_type(value, scope))
        }
        (function, Some((value, _))) if function.is_ordered_set() => {
            static_type(value, scope).or_else(|| crate::typing::static_type(value, scope))
        }
        (function, None) if function.is_ordered_set() => {
            static_type(argument, scope).or_else(|| crate::typing::static_type(argument, scope))
        }
        _ => static_type(argument, scope),
    }
}

/// The type of what the aggregate `expr` returns over the columns of `scope`.
pub(crate) fn aggregate_type(expr: &Expr, scope: Scope<'_>) -> Option<SqlType> {
    let ExprKind::Aggregate {
        function, argument, ..
    } = &expr.kind
    else {
        return None;
    };
    let argument = argument.as_deref();
    let input = argument.and_then(|argument| argument_type(*function, argument, scope));
    let result = result_type(*function, input);
    if argument.is_some_and(|argument| takes_several_fractions(*function, argument, scope)) {
        return result
            .and_then(|sql_type| crate::arrays::ArrayElement::of(sql_type.without_modifier()))
            .map(SqlType::Array);
    }
    result
}

fn takes_several_fractions(function: AggregateFunction, argument: &Expr, scope: Scope<'_>) -> bool {
    if !matches!(
        function,
        AggregateFunction::PercentileCont | AggregateFunction::PercentileDisc
    ) {
        return false;
    }
    unfiltered(argument)
        .and_then(|argument| joined_parts(ordered_parts(argument).0))
        .and_then(|(_, fraction)| crate::typing::static_type(fraction, scope))
        .is_some_and(|sql_type| matches!(sql_type, SqlType::Array(_)))
}

fn check_pair_types(
    function: AggregateFunction,
    argument: &Expr,
    scope: Scope<'_>,
) -> SqlResult<()> {
    let Some((dependent, independent)) =
        unfiltered(argument).and_then(|argument| joined_parts(ordered_parts(argument).0))
    else {
        return Ok(());
    };
    let (Some(dependent), Some(independent)) = (
        static_type(dependent, scope),
        static_type(independent, scope),
    ) else {
        return Ok(());
    };
    let accepted =
        |sql_type: SqlType| sql_type.is_dynamic() || sql_type.without_modifier().is_numeric();
    if accepted(dependent) && accepted(independent) {
        return Ok(());
    }
    Err(crate::bivariate_aggregates::no_such_function(
        function,
        &dependent.name(),
        &independent.name(),
    ))
}

fn undefined_aggregate(function: AggregateFunction, type_name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("function {}({type_name}) does not exist", function.name()),
    )
    .with_hint(
        "No function matches the given name and argument types. You might need to add explicit type casts.",
    )
}

fn check_argument_type(function: AggregateFunction, sql_type: SqlType) -> SqlResult<()> {
    if sql_type.is_dynamic() {
        return Ok(());
    }
    let name = || sql_type.name();
    match function {
        AggregateFunction::Count | AggregateFunction::ApproxCountDistinct => Ok(()),
        AggregateFunction::Min | AggregateFunction::Max => {
            if sql_type == SqlType::Boolean || sql_type == SqlType::Json {
                Err(undefined_aggregate(function, &name()))
            } else {
                Ok(())
            }
        }
        AggregateFunction::Sum if crate::money::is_money(sql_type) => Ok(()),
        AggregateFunction::RangeAgg | AggregateFunction::RangeIntersectAgg
            if crate::ranges::multiranges::aggregate_type(Some(sql_type)).is_none() =>
        {
            Err(undefined_aggregate(function, &name()))
        }
        AggregateFunction::Sum | AggregateFunction::Avg if !sql_type.is_numeric() => {
            Err(undefined_aggregate(function, &name()))
        }
        function if function.is_statistical() && !sql_type.is_numeric() => {
            Err(undefined_aggregate(function, &name()))
        }
        AggregateFunction::StringAgg if !sql_type.is_character() && sql_type != SqlType::Bytea => {
            Err(undefined_aggregate(
                function,
                &format!("{}, unknown", name()),
            ))
        }
        AggregateFunction::BoolAnd | AggregateFunction::BoolOr | AggregateFunction::Every
            if sql_type != SqlType::Boolean =>
        {
            Err(undefined_aggregate(function, &name()))
        }
        AggregateFunction::ArrayAgg
            if crate::arrays::ArrayElement::of(sql_type.without_modifier()).is_none() =>
        {
            Err(crate::arrays::unsupported_element(sql_type))
        }
        AggregateFunction::ApproxPercentileCont if !sql_type.is_numeric() => Err(
            undefined_aggregate(function, &format!("double precision ORDER BY {}", name())),
        ),
        AggregateFunction::PercentileCont
            if !sql_type.is_numeric()
                && !sql_type.is_dynamic()
                && !matches!(sql_type, SqlType::Interval { .. }) =>
        {
            Err(undefined_aggregate(
                function,
                &format!("double precision ORDER BY {}", name()),
            ))
        }
        _ => Ok(()),
    }
}

pub(crate) fn is_aggregate_query(select: &Select) -> bool {
    !select.group_by.is_empty()
        || select.grouping_sets.is_some()
        || select.having.is_some()
        || select.items.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => first_aggregate(expr).is_some(),
            SelectItem::Wildcard { .. } => false,
        })
        || select
            .order_by
            .iter()
            .any(|item| first_aggregate(&item.expr).is_some())
}

pub(crate) fn output_items(items: &[SelectItem], scope: Scope<'_>) -> SqlResult<Vec<OutputItem>> {
    let mut outputs = Vec::with_capacity(items.len());
    for item in items {
        match item {
            SelectItem::Wildcard {
                qualifier,
                position,
            } => {
                if matches!(scope, Scope::Empty) {
                    return Err(SqlError::syntax(
                        "SELECT * with no tables specified is not valid",
                        *position,
                    ));
                }
                for (offset, name) in scope.wildcard_columns(qualifier.as_deref(), *position)? {
                    if let Some((source, index)) = scope.source_of(offset) {
                        outputs.push(OutputItem {
                            expr: Expr {
                                kind: ExprKind::Column {
                                    qualifier: Some(source.label.to_owned()),
                                    name: source.table.columns[index].name.clone(),
                                },
                                position: *position,
                            },
                            name,
                        });
                    }
                }
            }
            SelectItem::Expr { expr, alias } => outputs.push(OutputItem {
                expr: expr.clone(),
                name: alias.clone().unwrap_or_else(|| output_name(expr)),
            }),
        }
    }
    Ok(outputs)
}

struct Analyzer<'a> {
    scope: Scope<'a>,
    key_shapes: Vec<Expr>,
    key_offsets: Vec<Option<usize>>,
    key_types: Vec<Option<SqlType>>,
    dependent: Vec<std::ops::Range<usize>>,
    group_columns: Vec<GroupColumn>,
    calls: Vec<Call>,
}

impl Analyzer<'_> {
    fn shown_column(&self, offset: usize) -> String {
        match self.scope.source_of(offset) {
            Some((source, index)) => {
                let name = &source.table.columns[index].name;
                let (label, column) =
                    crate::temp_tables::part_of(name).unwrap_or((source.label, name.as_str()));
                format!("{label}.{column}")
            }
            None => format!("column {offset}"),
        }
    }

    fn grouped_subquery(&mut self, expr: &Expr) -> SqlResult<Expr> {
        let rebuilt = rebuild(expr, &mut |child| self.rewrite(child))?;
        let position = rebuilt.position;
        let ExprKind::Subquery(mut subquery) = rebuilt.kind else {
            return Ok(rebuilt);
        };
        let width = self.scope.width();
        let aggregate_slots: Vec<Option<usize>> = subquery
            .outer_aggregates
            .iter()
            .map(|aggregate| match aggregate.kind {
                ExprKind::Slot { index, .. } => Some(index),
                _ => None,
            })
            .collect();
        if let SubqueryState::Correlated { reads, grouped, .. } = &mut subquery.state {
            let mut map = Vec::with_capacity(reads.len());
            for &offset in reads.iter() {
                let aggregate_slot = offset
                    .checked_sub(width)
                    .and_then(|at| aggregate_slots.get(at).copied().flatten());
                let slot = if let Some(index) = aggregate_slot {
                    index
                } else if let Some(index) =
                    self.key_offsets.iter().position(|key| *key == Some(offset))
                {
                    index
                } else if self.dependent.iter().any(|range| range.contains(&offset)) {
                    self.group_column_slot(GroupColumn::Carried(offset))
                } else {
                    return Err(grouping_error(
                        format!(
                            "subquery uses ungrouped column \"{}\" from outer query",
                            self.shown_column(offset)
                        ),
                        position,
                    ));
                };
                map.push((offset, slot));
            }
            *grouped = Some(map.into());
        }
        Ok(Expr {
            kind: ExprKind::Subquery(subquery),
            position,
        })
    }

    fn check_direct_arguments(&mut self, argument: &Expr) -> SqlResult<()> {
        let Some(argument) = unfiltered(argument) else {
            return Ok(());
        };
        for direct in crate::hypothetical_set::direct_arguments(argument) {
            self.rewrite(direct)?;
        }
        Ok(())
    }

    fn group_column_slot(&mut self, column: GroupColumn) -> usize {
        let found = self
            .group_columns
            .iter()
            .position(|existing| *existing == column);
        let index = found.unwrap_or_else(|| {
            self.group_columns.push(column);
            self.group_columns.len() - 1
        });
        self.key_shapes.len() + index
    }

    fn grouping_operation(
        &mut self,
        name: &str,
        arguments: &[Expr],
        position: usize,
    ) -> SqlResult<Expr> {
        let column = if name == crate::grouping_sets::GROUP_ID {
            GroupColumn::GroupId
        } else {
            if arguments.len() > crate::grouping_sets::MAX_GROUPING_ARGUMENTS {
                return Err(SqlError::new(
                    SqlState::TOO_MANY_ARGUMENTS,
                    "GROUPING must have fewer than 32 arguments",
                )
                .at(position));
            }
            let mut keys = Vec::with_capacity(arguments.len());
            for argument in arguments {
                let shape = shape_of(&bind(argument, self.scope)?);
                let key = self
                    .key_shapes
                    .iter()
                    .position(|key| *key == shape)
                    .ok_or_else(|| match crate::constraints::current_dialect() {
                        crate::Dialect::SqlServer => SqlError::new(
                            SqlState::GROUPING_ERROR,
                            "Argument 1 of the GROUPING function does not match any of the expressions in the GROUP BY clause.",
                        )
                        .with_sqlserver_code(8161)
                        .at(argument.position),
                        crate::Dialect::Oracle => SqlError::new(SqlState::GROUPING_ERROR, "not a GROUP BY expression")
                            .with_oracle_code(979)
                            .at(argument.position),
                        _ => grouping_error(
                            "arguments to GROUPING must be grouping expressions of the associated query level",
                            argument.position,
                        ),
                    })?;
                keys.push(key);
            }
            GroupColumn::Grouping(keys)
        };
        Ok(Expr {
            kind: ExprKind::Slot {
                index: self.group_column_slot(column),
                sql_type: Some(SqlType::Integer),
            },
            position,
        })
    }

    fn rewrite(&mut self, expr: &Expr) -> SqlResult<Expr> {
        let shape = shape_of(expr);
        let bound_shape = bind(expr, self.scope).ok().map(|bound| shape_of(&bound));
        if let Some(index) = self
            .key_shapes
            .iter()
            .position(|key| Some(key) == bound_shape.as_ref())
        {
            return Ok(Expr {
                kind: ExprKind::Slot {
                    index,
                    sql_type: self.key_types[index],
                },
                position: expr.position,
            });
        }
        if let Some((function, input)) = sqlserver_aggregate_input(expr, self.scope) {
            let rebuilt = rebuild(expr, &mut |child| self.rewrite(child))?;
            let arguments = match rebuilt.kind {
                ExprKind::SqlServerFunction { arguments, .. } => arguments,
                other => {
                    return Ok(Expr {
                        kind: other,
                        position: rebuilt.position,
                    });
                }
            };
            return Ok(Expr {
                kind: ExprKind::SqlServerFunction {
                    function: crate::sqlserver_functions::Function::AggregateResult {
                        function,
                        input,
                    },
                    arguments,
                },
                position: expr.position,
            });
        }
        match &expr.kind {
            ExprKind::Subquery(subquery)
                if matches!(subquery.state, SubqueryState::Correlated { .. }) =>
            {
                self.grouped_subquery(expr)
            }
            ExprKind::Function { name, arguments } if crate::grouping_sets::is_operation(name) => {
                self.grouping_operation(name, arguments, expr.position)
            }
            ExprKind::Function { name, arguments }
                if name == MYSQL_ANY_VALUE && arguments.len() == 1 =>
            {
                self.rewrite(&Expr {
                    kind: ExprKind::Aggregate {
                        function: AggregateFunction::AnyValue,
                        argument: Some(Box::new(arguments[0].clone())),
                        distinct: false,
                    },
                    position: expr.position,
                })
            }
            ExprKind::Aggregate {
                function,
                argument,
                distinct,
            } => {
                if let Some(argument) = argument {
                    if let Some(inner) = first_aggregate(argument) {
                        return Err(grouping_error(
                            "aggregate function calls cannot be nested",
                            inner.position,
                        ));
                    }
                    check_columns(argument, self.scope)?;
                    if let Some(sql_type) = argument_type(*function, argument, self.scope) {
                        check_argument_type(*function, sql_type)
                            .map_err(|error| error.at(expr.position))?;
                    }
                    if function.is_bivariate() {
                        check_pair_types(*function, argument, self.scope)
                            .map_err(|error| error.at(expr.position))?;
                    }
                    if function.is_hypothetical() {
                        self.check_direct_arguments(argument)?;
                    }
                }
                let call = match self.calls.iter().position(|call| call.shape == shape) {
                    Some(index) => index,
                    None => {
                        self.calls.push(Call {
                            function: *function,
                            argument: argument
                                .as_deref()
                                .map(|argument| bind(argument, self.scope))
                                .transpose()?,
                            argument_type: argument.as_deref().and_then(|argument| {
                                argument_type(*function, argument, self.scope)
                            }),
                            distinct: *distinct,
                            position: expr.position,
                            shape,
                        });
                        self.calls.len() - 1
                    }
                };
                Ok(Expr {
                    kind: ExprKind::Slot {
                        index: self.group_column_slot(GroupColumn::Aggregate(call)),
                        sql_type: aggregate_type(expr, self.scope),
                    },
                    position: expr.position,
                })
            }
            ExprKind::Column { qualifier, name } => {
                let offset = self
                    .scope
                    .column(qualifier.as_deref(), name, expr.position)?;
                if let Some(index) = self.key_offsets.iter().position(|key| *key == Some(offset)) {
                    return Ok(Expr {
                        kind: ExprKind::Slot {
                            index,
                            sql_type: self.key_types[index],
                        },
                        position: expr.position,
                    });
                }
                if self.dependent.iter().any(|range| range.contains(&offset)) {
                    return Ok(Expr {
                        kind: ExprKind::Slot {
                            index: self.group_column_slot(GroupColumn::Carried(offset)),
                            sql_type: self.scope.column_type(offset),
                        },
                        position: expr.position,
                    });
                }
                let shown = match self.scope.source_of(offset) {
                    Some((source, index)) => {
                        format!("{}.{}", source.label, source.table.columns[index].name)
                    }
                    None => name.clone(),
                };
                Err(grouping_error(
                    format!(
                        "column \"{shown}\" must appear in the GROUP BY clause or be used in an aggregate function"
                    ),
                    expr.position,
                ))
            }
            _ => rebuild(expr, &mut |child| self.rewrite(child)),
        }
    }
}

fn is_ordinal(expr: &Expr) -> Option<i64> {
    match expr.kind {
        ExprKind::Literal(Literal::Integer(position)) => Some(position),
        _ => None,
    }
}

fn group_key(key: &Expr, outputs: &[OutputItem], scope: Scope<'_>) -> SqlResult<Expr> {
    let no_aggregates = |expr: &Expr| match first_aggregate(expr) {
        Some(found) => Err(grouping_error(
            "aggregate functions are not allowed in GROUP BY",
            found.position,
        )),
        None => Ok(()),
    };
    if let Some(position) = is_ordinal(key) {
        let output = usize::try_from(position)
            .ok()
            .filter(|&index| index >= 1 && index <= outputs.len())
            .map(|index| &outputs[index - 1])
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    format!("GROUP BY position {position} is not in select list"),
                )
                .at(key.position)
            })?;
        no_aggregates(&output.expr)?;
        return Ok(output.expr.clone());
    }
    no_aggregates(key)?;
    if let ExprKind::Column {
        qualifier: None,
        name,
    } = &key.kind
        && let Err(error) = scope.column(None, name, key.position)
        && error.state() == SqlState::UNDEFINED_COLUMN
    {
        let mut named = outputs.iter().filter(|output| &output.name == name);
        if let Some(output) = named.next() {
            if named.any(|other| shape_of(&other.expr) != shape_of(&output.expr)) {
                return Err(SqlError::new(
                    SqlState::AMBIGUOUS_COLUMN,
                    format!("GROUP BY \"{name}\" is ambiguous"),
                )
                .at(key.position));
            }
            no_aggregates(&output.expr)?;
            return Ok(output.expr.clone());
        }
    }
    check_columns(key, scope)?;
    Ok(key.clone())
}

fn first_equal_keys(key_shapes: &[Expr]) -> Vec<usize> {
    let mut first_with_shape: HashMap<String, usize> = HashMap::with_capacity(key_shapes.len());
    key_shapes
        .iter()
        .enumerate()
        .map(|(at, shape)| *first_with_shape.entry(format!("{shape:?}")).or_insert(at))
        .collect()
}

fn groups_by_every_plain_item(select: &Select) -> bool {
    matches!(
        select.group_by.as_slice(),
        [Expr { kind: ExprKind::Function { name, .. }, .. }] if name == crate::grouping_sets::EVERY_PLAIN_ITEM
    )
}

pub(crate) fn analyze(select: &Select, scope: Scope<'_>) -> SqlResult<Grouping> {
    let outputs = output_items(&select.items, scope)?;
    let keys: Vec<Expr> = if groups_by_every_plain_item(select) {
        outputs
            .iter()
            .map(|output| &output.expr)
            .filter(|expr| {
                first_aggregate(expr).is_none() && crate::window::first_call(expr).is_none()
            })
            .cloned()
            .collect()
    } else {
        select
            .group_by
            .iter()
            .map(|key| group_key(key, &outputs, scope))
            .collect::<SqlResult<_>>()?
    };
    let key_offsets: Vec<Option<usize>> = keys
        .iter()
        .map(|key| match &key.kind {
            ExprKind::Column { qualifier, name } => {
                scope.column(qualifier.as_deref(), name, key.position).ok()
            }
            _ => None,
        })
        .collect();
    let key_shapes: Vec<Expr> = keys
        .iter()
        .map(|key| bind(key, scope).map(|bound| shape_of(&bound)))
        .collect::<SqlResult<_>>()?;
    let sets = select.grouping_sets.as_ref().map(|written| {
        crate::grouping_sets::ExpandedSets::new(written, &first_equal_keys(&key_shapes))
    });
    let always_grouped: Vec<Option<usize>> = key_offsets
        .iter()
        .enumerate()
        .map(|(at, offset)| match &sets {
            Some(sets) if !sets.keeps_in_every_set(at) => None,
            _ => *offset,
        })
        .collect();
    let dependent = scope
        .sources()
        .iter()
        .filter(|source| {
            let grouped = |key: &[usize]| {
                !key.is_empty()
                    && key
                        .iter()
                        .all(|&column| always_grouped.contains(&Some(source.offset + column)))
            };
            grouped(&source.table.primary_key)
                || source
                    .table
                    .primary_index()
                    .is_some_and(|index| index.is_immediate() && grouped(&index.columns))
        })
        .map(|source| source.offset..source.offset + source.table.columns.len())
        .collect();
    let mut analyzer = Analyzer {
        scope,
        key_shapes,
        key_types: key_offsets
            .iter()
            .map(|offset| offset.and_then(|offset| scope.column_type(offset)))
            .collect(),
        key_offsets,
        dependent,
        group_columns: Vec::new(),
        calls: Vec::new(),
    };
    let mut items = Vec::with_capacity(outputs.len());
    for output in &outputs {
        items.push(SelectItem::Expr {
            expr: analyzer.rewrite(&output.expr)?,
            alias: Some(output.name.clone()),
        });
    }
    let having = match &select.having {
        Some(having) => Some(analyzer.rewrite(having)?),
        None => None,
    };
    let mut order = Vec::with_capacity(select.order_by.len());
    for item in &select.order_by {
        let refers_to_output = is_ordinal(&item.expr).is_some()
            || matches!(&item.expr.kind, ExprKind::Column { qualifier: None, name }
                if outputs.iter().any(|output| &output.name == name));
        order.push(if refers_to_output {
            None
        } else {
            Some(analyzer.rewrite(&item.expr)?)
        });
    }
    let mut distinct_on = Vec::with_capacity(select.distinct_on.len());
    for expr in &select.distinct_on {
        let refers_to_output = matches!(&expr.kind, ExprKind::Literal(_))
            || matches!(&expr.kind, ExprKind::Column { qualifier: None, name }
                if outputs.iter().any(|output| &output.name == name));
        distinct_on.push(if refers_to_output {
            None
        } else {
            Some(analyzer.rewrite(expr)?)
        });
    }
    for call in &analyzer.calls {
        if let Some(argument) = &call.argument
            && let Some(sql_type) = argument_type(call.function, argument, scope)
        {
            check_argument_type(call.function, sql_type)
                .map_err(|error| error.at(call.position))?;
        }
    }
    let keys = keys
        .iter()
        .map(|key| bind(key, scope))
        .collect::<SqlResult<_>>()?;
    Ok(Grouping {
        keys,
        sets,
        group_columns: analyzer.group_columns,
        calls: analyzer.calls,
        items,
        having,
        order,
        distinct_on,
    })
}

#[derive(Clone)]
pub(crate) enum Sum {
    Empty,
    Integer { total: i128, wide: bool },
    Real(f32),
    Double(f64),
    Numeric(Numeric),
    Money(i64),
}

#[derive(Clone)]
pub(crate) enum Accumulator {
    Count(i64),
    Sum(Sum),
    Average { sum: Sum, count: i64 },
    Extreme(Value),
    Joined(Option<Value>),
    JsonParts(Option<String>),
    Collected { values: Vec<Value>, bytes: usize },
    Truth(Option<bool>),
    Ordered(Vec<OrderedInput>),
    Digest(Box<crate::tdigest::TDigest>),
    Sketch(crate::hyperloglog::Sketch),
    Moments(crate::statistical_aggregates::Moments),
    Standing(crate::hypothetical_set::Standing),
    Paired(crate::bivariate_aggregates::PairSums),
    NativeRows { rows: Vec<Vec<Value>>, bytes: usize },
}

struct Group {
    set: usize,
    keys: Vec<Value>,
    carried: Vec<Value>,
    accumulators: Vec<Accumulator>,
    seen: Vec<HashSet<Vec<u8>>>,
    held: crate::memory::RowBytes,
}

impl Accumulator {
    fn held_bytes(&self) -> usize {
        match self {
            Self::Extreme(value) | Self::Joined(Some(value)) => crate::memory::held_bytes(value),
            Self::JsonParts(Some(text)) => text.len(),
            Self::Sketch(_) => crate::hyperloglog::Sketch::BYTES,
            Self::Digest(_) => crate::tdigest::TDigest::BYTES,
            Self::Standing(standing) => standing.held_bytes(),
            Self::Collected { bytes, .. } => *bytes,
            Self::Ordered(inputs) => inputs
                .iter()
                .map(|input| {
                    input
                        .keys
                        .iter()
                        .chain(std::iter::once(&input.value))
                        .chain(input.extra.iter())
                        .map(crate::memory::held_bytes)
                        .sum::<usize>()
                })
                .sum(),
            Self::Paired(sums) => sums.held_bytes(),
            Self::NativeRows { bytes, .. } => *bytes,
            _ => 0,
        }
    }
}

fn add_float(total: f64, value: f64) -> SqlResult<f64> {
    let sum = total + value;
    if sum.is_infinite() && total.is_finite() && value.is_finite() {
        return Err(float_overflow());
    }
    Ok(sum)
}

impl Call {
    fn start(&self) -> Accumulator {
        if self.function == AggregateFunction::ApproxPercentileCont {
            return Accumulator::Digest(Box::default());
        }
        if self.function.is_ordered_set()
            || self
                .argument
                .as_ref()
                .and_then(unfiltered)
                .is_some_and(|argument| ordered_parts(argument).1.is_some())
        {
            return Accumulator::Ordered(Vec::new());
        }
        self.start_unordered()
    }

    fn start_unordered(&self) -> Accumulator {
        match self.function {
            AggregateFunction::Count => Accumulator::Count(0),
            AggregateFunction::Sum => Accumulator::Sum(Sum::Empty),
            AggregateFunction::Avg => Accumulator::Average {
                sum: Sum::Empty,
                count: 0,
            },
            AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::AnyValue => {
                Accumulator::Extreme(Value::Null)
            }
            AggregateFunction::Native => Accumulator::NativeRows {
                rows: Vec::new(),
                bytes: 0,
            },
            AggregateFunction::StringAgg => Accumulator::Joined(None),
            AggregateFunction::JsonAgg
            | AggregateFunction::JsonbAgg
            | AggregateFunction::JsonObjectAgg
            | AggregateFunction::JsonbObjectAgg => Accumulator::JsonParts(None),
            AggregateFunction::ArrayAgg
            | AggregateFunction::RangeAgg
            | AggregateFunction::RangeIntersectAgg => Accumulator::Collected {
                values: Vec::new(),
                bytes: 0,
            },
            AggregateFunction::BoolAnd | AggregateFunction::BoolOr | AggregateFunction::Every => {
                Accumulator::Truth(None)
            }
            AggregateFunction::PercentileCont
            | AggregateFunction::PercentileDisc
            | AggregateFunction::Mode => Accumulator::Ordered(Vec::new()),
            AggregateFunction::ApproxCountDistinct => {
                Accumulator::Sketch(crate::hyperloglog::Sketch::new())
            }
            AggregateFunction::Stddev
            | AggregateFunction::StddevSamp
            | AggregateFunction::StddevPop
            | AggregateFunction::Variance
            | AggregateFunction::VarSamp
            | AggregateFunction::VarPop
            | AggregateFunction::OracleStddev
            | AggregateFunction::OracleVariance => {
                Accumulator::Moments(crate::statistical_aggregates::Moments::Empty)
            }
            AggregateFunction::Rank
            | AggregateFunction::DenseRank
            | AggregateFunction::PercentRank
            | AggregateFunction::CumeDist => {
                Accumulator::Standing(crate::hypothetical_set::Standing::default())
            }
            AggregateFunction::RegrCount
            | AggregateFunction::RegrSxx
            | AggregateFunction::RegrSyy
            | AggregateFunction::RegrSxy
            | AggregateFunction::RegrAvgx
            | AggregateFunction::RegrAvgy
            | AggregateFunction::RegrR2
            | AggregateFunction::RegrSlope
            | AggregateFunction::RegrIntercept
            | AggregateFunction::CovarPop
            | AggregateFunction::CovarSamp
            | AggregateFunction::Corr
            | AggregateFunction::CorrS
            | AggregateFunction::CorrK => {
                Accumulator::Paired(crate::bivariate_aggregates::PairSums::default())
            }
        }
    }

    fn feed(
        &self,
        accumulator: &mut Accumulator,
        value: Value,
        extra: Option<Value>,
        whole_row: bool,
    ) -> SqlResult<()> {
        match extra {
            Some(member) if self.function.builds_object() => {
                self.add_member(accumulator, &value, &member)
            }
            Some(independent) if self.function.is_bivariate() => {
                if let Accumulator::Paired(sums) = accumulator {
                    sums.add(self.function, &value, &independent)?;
                }
                Ok(())
            }
            Some(delimiter) => self.join(accumulator, value, delimiter),
            None if self.function.builds_json() => self.add_element(accumulator, &value, whole_row),
            None => self.add(accumulator, value),
        }
    }

    fn finish_ordered(&self, mut inputs: Vec<OrderedInput>) -> SqlResult<Value> {
        let Some((argument, Some((directions, _)))) = self
            .argument
            .as_ref()
            .and_then(unfiltered)
            .map(ordered_parts)
        else {
            return Ok(Value::Null);
        };
        let directions = decode_directions(directions);
        inputs.sort_by(|left, right| compare_in_directions(&directions, &left.keys, &right.keys));
        if self.function.is_ordered_set() {
            return self.ordered_set_result(inputs);
        }
        let whole_row = crate::json_functions::is_whole_row(argument);
        let mut accumulator = self.start_unordered();
        for input in inputs {
            self.feed(&mut accumulator, input.value, input.extra, whole_row)?;
        }
        self.finish(accumulator)
    }

    fn ordered_set_result(&self, inputs: Vec<OrderedInput>) -> SqlResult<Value> {
        if inputs.is_empty() {
            return Ok(Value::Null);
        }
        if self.function == AggregateFunction::Mode {
            let mut best: Option<(usize, usize)> = None;
            let mut run_start = 0;
            for at in 1..=inputs.len() {
                let ends_run = at == inputs.len()
                    || compare_values(&inputs[at].value, &inputs[run_start].value)
                        != Ordering::Equal;
                if ends_run {
                    let length = at - run_start;
                    if best.is_none_or(|(_, longest)| length > longest) {
                        best = Some((run_start, length));
                    }
                    run_start = at;
                }
            }
            return Ok(best
                .and_then(|(at, _)| inputs.into_iter().nth(at))
                .map_or(Value::Null, |input| input.value));
        }
        match inputs.first().and_then(|input| input.extra.as_ref()) {
            None => Ok(Value::Null),
            Some(Value::Array(fractions)) => {
                let values = fractions
                    .items
                    .iter()
                    .map(|fraction| self.percentile(&inputs, fraction))
                    .collect::<SqlResult<Vec<_>>>()?;
                let input_type = self
                    .argument_type
                    .or_else(|| inputs.first().and_then(|input| input.value.sql_type()));
                crate::arrays::from_rows(
                    values,
                    result_type(self.function, input_type).map(SqlType::without_modifier),
                )
            }
            Some(fraction) => self.percentile(&inputs, fraction),
        }
    }

    /// The value at `fraction` of the sorted `inputs`.
    fn percentile(&self, inputs: &[OrderedInput], fraction: &Value) -> SqlResult<Value> {
        if fraction.is_null() || inputs.is_empty() {
            return Ok(Value::Null);
        }
        let fraction = fraction
            .as_float()
            .ok_or_else(|| undefined_aggregate(self.function, &fraction.type_name()))?;
        if !(0.0..=1.0).contains(&fraction) {
            return Err(SqlError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("percentile value {fraction} is not between 0 and 1"),
            ));
        }
        let count = inputs.len();
        if self.function == AggregateFunction::PercentileDisc {
            let wanted = (fraction * count as f64).ceil() as usize;
            let at = wanted.saturating_sub(1).min(count - 1);
            return Ok(inputs
                .get(at)
                .map_or(Value::Null, |input| input.value.clone()));
        }
        let place = fraction * (count - 1) as f64;
        let lower = place.floor() as usize;
        let upper = place.ceil() as usize;
        let value_at = |at: usize| inputs.get(at).map(|input| &input.value);
        let (Some(low), Some(high)) = (value_at(lower), value_at(upper)) else {
            return Ok(Value::Null);
        };
        if let (Value::Interval(low), Value::Interval(high)) = (low, high) {
            if lower == upper {
                return Ok(Value::Interval(*low));
            }
            let part = high.checked_sub(*low)?.multiply(place - lower as f64)?;
            return Ok(Value::Interval(low.checked_add(part)?));
        }
        let (Some(low), Some(high)) = (low.as_float(), high.as_float()) else {
            return Err(undefined_aggregate(self.function, &low.type_name()));
        };
        Ok(Value::Double(low + (place - lower as f64) * (high - low)))
    }

    fn append_json(
        &self,
        accumulator: &mut Accumulator,
        piece: String,
        separator: &str,
    ) -> SqlResult<()> {
        let Accumulator::JsonParts(parts) = accumulator else {
            return Ok(());
        };
        match parts {
            None => {
                crate::memory::check_value_bytes(piece.len())?;
                *parts = Some(piece);
            }
            Some(text) => {
                crate::memory::check_value_bytes(
                    text.len()
                        .saturating_add(separator.len())
                        .saturating_add(piece.len()),
                )?;
                text.push_str(separator);
                text.push_str(&piece);
            }
        }
        Ok(())
    }

    fn add_element(
        &self,
        accumulator: &mut Accumulator,
        value: &Value,
        whole_row: bool,
    ) -> SqlResult<()> {
        let element = crate::json_functions::json_element(value, self.function.builds_jsonb())?;
        let separator = crate::json_functions::aggregate_separator(value, whole_row);
        self.append_json(accumulator, element, separator)
    }

    fn add_member(
        &self,
        accumulator: &mut Accumulator,
        key: &Value,
        value: &Value,
    ) -> SqlResult<()> {
        let binary = self.function.builds_jsonb();
        let key = crate::json_functions::object_key(key)?;
        let value = crate::json_functions::json_element(value, binary)?;
        let member = crate::json_functions::object_member(&key, &value, binary);
        self.append_json(accumulator, member, ", ")
    }

    fn join(&self, accumulator: &mut Accumulator, value: Value, delimiter: Value) -> SqlResult<()> {
        let Accumulator::Joined(joined) = accumulator else {
            return Ok(());
        };
        let value = match value {
            Value::Bpchar(mut text) => {
                text.truncate(crate::types::without_trailing_spaces(&text).len());
                Value::Text(text)
            }
            Value::Text(_) | Value::Bytea(_) => value,
            other => {
                return Err(undefined_aggregate(
                    self.function,
                    &format!("{}, unknown", other.type_name()),
                ));
            }
        };
        let Some(current) = joined.as_mut() else {
            *joined = Some(value);
            return Ok(());
        };
        match (current, value) {
            (Value::Text(text), Value::Text(next)) => {
                let separator = delimiter.character_text().unwrap_or_default();
                crate::memory::check_value_bytes(
                    text.len()
                        .saturating_add(separator.len())
                        .saturating_add(next.len()),
                )?;
                text.push_str(separator);
                text.push_str(&next);
                Ok(())
            }
            (Value::Bytea(bytes), Value::Bytea(next)) => {
                let separator: &[u8] = match &delimiter {
                    Value::Bytea(separator) => separator,
                    _ => &[],
                };
                let size = bytes
                    .len()
                    .saturating_add(separator.len())
                    .saturating_add(next.len());
                crate::bytea::check_size(size)?;
                crate::memory::check_value_bytes(size)?;
                bytes.extend_from_slice(separator);
                bytes.extend_from_slice(&next);
                Ok(())
            }
            (current, next) => Err(undefined_aggregate(
                self.function,
                &format!("{}, {}", current.type_name(), next.type_name()),
            )),
        }
    }

    fn add(&self, accumulator: &mut Accumulator, value: Value) -> SqlResult<()> {
        let always_valid = matches!(
            (self.function, &value),
            (AggregateFunction::Count, _)
                | (
                    AggregateFunction::Sum
                        | AggregateFunction::Avg
                        | AggregateFunction::Stddev
                        | AggregateFunction::StddevSamp
                        | AggregateFunction::StddevPop
                        | AggregateFunction::Variance
                        | AggregateFunction::VarSamp
                        | AggregateFunction::VarPop
                        | AggregateFunction::OracleStddev
                        | AggregateFunction::OracleVariance,
                    Value::SmallInt(_)
                        | Value::Integer(_)
                        | Value::BigInt(_)
                        | Value::Real(_)
                        | Value::Double(_)
                        | Value::Numeric(_)
                )
                | (
                    AggregateFunction::Min | AggregateFunction::Max,
                    Value::SmallInt(_)
                        | Value::Integer(_)
                        | Value::BigInt(_)
                        | Value::Real(_)
                        | Value::Double(_)
                        | Value::Text(_)
                )
        );
        if !always_valid && let Some(sql_type) = value.sql_type() {
            check_argument_type(self.function, sql_type)?;
        }
        match accumulator {
            Accumulator::Count(count) => *count += 1,
            Accumulator::Sum(sum) => add_to_sum(sum, &value)?,
            Accumulator::Average { sum, count } => {
                add_to_sum(sum, &value)?;
                *count += 1;
            }
            Accumulator::Extreme(best) => {
                let ordering = || compare_values(&value, best);
                let replace = best.is_null()
                    || match self.function {
                        AggregateFunction::AnyValue => false,
                        AggregateFunction::Min => ordering() == Ordering::Less,
                        _ => ordering() == Ordering::Greater,
                    };
                if replace {
                    *best = value;
                }
            }
            Accumulator::Collected { values, bytes } => {
                let grown = bytes.saturating_add(crate::arrays::item_bytes(&value));
                crate::memory::check_value_bytes(grown)?;
                *bytes = grown;
                values.push(value);
            }
            Accumulator::Truth(state) => {
                let Value::Boolean(next) = value else {
                    return Err(undefined_aggregate(self.function, &value.type_name()));
                };
                *state = Some(match (*state, self.function) {
                    (None, _) => next,
                    (Some(now), AggregateFunction::BoolOr) => now || next,
                    (Some(now), _) => now && next,
                });
            }
            Accumulator::Sketch(sketch) => sketch.add(&value),
            Accumulator::Moments(moments) => moments.add(&value)?,
            Accumulator::Digest(_)
            | Accumulator::Joined(_)
            | Accumulator::JsonParts(_)
            | Accumulator::Ordered(_)
            | Accumulator::Standing(_)
            | Accumulator::Paired(_)
            | Accumulator::NativeRows { .. } => {}
        }
        Ok(())
    }
}

fn integer_group_key(value: &Value) -> Option<i64> {
    match value {
        Value::SmallInt(_) | Value::Integer(_) | Value::BigInt(_) => value.as_integer(),
        Value::Real(_) | Value::Double(_) => {
            let number = value.as_float().unwrap_or(f64::NAN);
            (number.fract() == 0.0 && number.abs() < 9.0e18).then_some(number as i64)
        }
        _ => None,
    }
}

fn add_to_sum(sum: &mut Sum, value: &Value) -> SqlResult<()> {
    if let Some(cents) = crate::money::cents_of(value) {
        let total = match &*sum {
            Sum::Money(total) => *total,
            _ => 0,
        };
        *sum = Sum::Money(total.checked_add(cents).ok_or_else(|| {
            SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "money out of range")
        })?);
        return Ok(());
    }
    if let Value::Numeric(number) = value {
        *sum = match &*sum {
            Sum::Empty => Sum::Numeric(number.clone()),
            Sum::Numeric(total) => Sum::Numeric(total.add(number)?),
            Sum::Integer { total, .. } => Sum::Numeric(Numeric::from_i128(*total).add(number)?),
            Sum::Real(total) => Sum::Double(add_float(f64::from(*total), number.to_f64())?),
            Sum::Double(total) => Sum::Double(add_float(*total, number.to_f64())?),
            Sum::Money(total) => Sum::Money(*total),
        };
        return Ok(());
    }
    if let Sum::Numeric(total) = &*sum {
        *sum = match value.as_integer() {
            Some(whole) => Sum::Numeric(total.add(&Numeric::from_i64(whole))?),
            None => Sum::Double(add_float(
                total.to_f64(),
                value.as_float().unwrap_or(f64::NAN),
            )?),
        };
        return Ok(());
    }
    let wide_input = matches!(value, Value::BigInt(_));
    let float = || value.as_float().unwrap_or(f64::NAN);
    *sum = match (&*sum, value.as_integer()) {
        (Sum::Empty, Some(number)) => Sum::Integer {
            total: i128::from(number),
            wide: wide_input,
        },
        (Sum::Integer { total, wide }, Some(number)) => Sum::Integer {
            total: total.saturating_add(i128::from(number)),
            wide: *wide || wide_input,
        },
        (Sum::Empty, None) => match value {
            Value::Real(number) => Sum::Real(*number),
            _ => Sum::Double(float()),
        },
        (Sum::Real(total), None) if matches!(value, Value::Real(_)) => {
            let next = total + value.as_float().unwrap_or(f64::NAN) as f32;
            if next.is_infinite() && total.is_finite() && float().is_finite() {
                return Err(float_overflow());
            }
            Sum::Real(next)
        }
        (Sum::Real(total), _) => Sum::Double(add_float(f64::from(*total), float())?),
        (Sum::Integer { total, .. }, None) => Sum::Double(add_float(*total as f64, float())?),
        (Sum::Double(total), _) => Sum::Double(add_float(*total, float())?),
        (Sum::Numeric(total), _) => Sum::Numeric(total.clone()),
        (Sum::Money(total), _) => Sum::Money(*total),
    };
    Ok(())
}

impl Call {
    fn finish(&self, accumulator: Accumulator) -> SqlResult<Value> {
        Ok(match accumulator {
            Accumulator::Count(count) => Value::BigInt(count),
            Accumulator::Sum(Sum::Empty) => Value::Null,
            Accumulator::Sum(Sum::Integer { total, wide: true }) => {
                Value::Numeric(Numeric::from_i128(total))
            }
            Accumulator::Sum(Sum::Integer { total, wide: false }) => match i64::try_from(total) {
                Ok(total) => Value::BigInt(total),
                Err(_) => {
                    return Err(SqlError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "bigint out of range",
                    ));
                }
            },
            Accumulator::Sum(Sum::Real(total)) => Value::Real(total),
            Accumulator::Sum(Sum::Double(total)) => Value::Double(total),
            Accumulator::Sum(Sum::Numeric(total)) => Value::Numeric(total),
            Accumulator::Sum(Sum::Money(total)) => crate::money::value(total),
            Accumulator::Average { count: 0, .. } => Value::Null,
            Accumulator::Average { sum, count } => {
                let count_value = Numeric::from_i64(count);
                match sum {
                    Sum::Empty => Value::Null,
                    Sum::Integer { total, .. } => {
                        Value::Numeric(Numeric::from_i128(total).divide(&count_value)?)
                    }
                    Sum::Numeric(total) => Value::Numeric(total.divide(&count_value)?),
                    Sum::Real(total) => Value::Double(f64::from(total) / count as f64),
                    Sum::Double(total) => Value::Double(total / count as f64),
                    Sum::Money(total) => crate::money::value(total / count),
                }
            }
            Accumulator::Extreme(best) => best,
            Accumulator::Joined(joined) => joined.unwrap_or(Value::Null),
            Accumulator::JsonParts(None) => Value::Null,
            Accumulator::JsonParts(Some(text)) if self.function.builds_object() => {
                crate::json_functions::finish_object(&text, self.function.builds_jsonb())?
            }
            Accumulator::JsonParts(Some(text)) => {
                crate::json_functions::finish_list(&text, self.function.builds_jsonb())?
            }
            Accumulator::Collected { values, .. } if values.is_empty() => Value::Null,
            Accumulator::Collected { values, .. }
                if matches!(
                    self.function,
                    AggregateFunction::RangeAgg | AggregateFunction::RangeIntersectAgg
                ) =>
            {
                crate::ranges::multiranges::aggregate(
                    self.function == AggregateFunction::RangeIntersectAgg,
                    values,
                )?
            }
            Accumulator::Collected { values, .. } => {
                crate::arrays::from_rows(values, self.argument_type.map(SqlType::without_modifier))?
            }
            Accumulator::Truth(state) => state.map_or(Value::Null, Value::Boolean),
            Accumulator::Sketch(sketch) => Value::BigInt(sketch.estimate()),
            Accumulator::Digest(mut digest) => {
                let Some(fraction) = digest.fraction else {
                    return Ok(Value::Null);
                };
                if !(0.0..=1.0).contains(&fraction) {
                    return Err(SqlError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        format!("percentile value {fraction} is not between 0 and 1"),
                    ));
                }
                digest.quantile(fraction).map_or(Value::Null, Value::Double)
            }
            Accumulator::Ordered(inputs) => self.finish_ordered(inputs)?,
            Accumulator::Moments(moments) => moments.finish(self.function)?,
            Accumulator::Standing(standing) => standing.result(self.function),
            Accumulator::Paired(sums) => sums.finish(self.function),
            Accumulator::NativeRows { rows, .. } => {
                let Some((name, inputs)) = self
                    .argument
                    .as_ref()
                    .and_then(unfiltered)
                    .and_then(crate::native_functions::aggregate_parts)
                else {
                    return Err(SqlError::new(
                        SqlState::INTERNAL_ERROR,
                        "an aggregate the program defines lost its arguments",
                    ));
                };
                crate::native_functions::finish_aggregate(name, inputs.len(), &rows)?
            }
        })
    }
}

pub(crate) struct WindowAggregate {
    call: Call,
    accumulator: Accumulator,
}

impl WindowAggregate {
    pub(crate) fn new(
        function: AggregateFunction,
        argument_type: Option<SqlType>,
        position: usize,
    ) -> Self {
        let call = Call {
            function,
            argument: None,
            argument_type,
            distinct: false,
            position,
            shape: Expr {
                kind: ExprKind::Literal(Literal::Null),
                position: 0,
            },
        };
        let accumulator = call.start_unordered();
        Self { call, accumulator }
    }

    pub(crate) fn reset(&mut self) {
        self.accumulator = self.call.start_unordered();
    }

    pub(crate) fn add_row(&mut self) {
        if let Accumulator::Count(count) = &mut self.accumulator {
            *count += 1;
        }
    }

    pub(crate) fn add(&mut self, value: Value, extra: Option<Value>) -> SqlResult<()> {
        if value.is_null() && !self.call.function.keeps_nulls() {
            return Ok(());
        }
        self.call
            .feed(&mut self.accumulator, value, extra, false)
            .map_err(|error| error.at_if_unplaced(self.call.position))
    }

    pub(crate) fn current(&self) -> SqlResult<Value> {
        self.call
            .finish(self.accumulator.clone())
            .map_err(|error| error.at_if_unplaced(self.call.position))
    }
}

impl Grouping {
    fn batched_calls(&self) -> Option<Vec<crate::vector::BatchCall>> {
        if !self.keys.is_empty()
            || self.sets.is_some()
            || self.having.is_some()
            || self
                .group_columns
                .iter()
                .any(|column| !matches!(column, GroupColumn::Aggregate(_)))
        {
            return None;
        }
        self.calls
            .iter()
            .map(|call| {
                if call.distinct {
                    return None;
                }
                let operation = match call.function {
                    AggregateFunction::Count => crate::vector::BatchOperation::Count,
                    AggregateFunction::Sum => crate::vector::BatchOperation::Sum,
                    AggregateFunction::Min => crate::vector::BatchOperation::Min,
                    AggregateFunction::Max => crate::vector::BatchOperation::Max,
                    _ => return None,
                };
                let slot = match &call.argument {
                    None if operation == crate::vector::BatchOperation::Count => None,
                    None => return None,
                    Some(argument) => {
                        let ExprKind::Slot { index, .. } = &argument.kind else {
                            return None;
                        };
                        match call.argument_type? {
                            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => {}
                            _ => return None,
                        }
                        Some(*index)
                    }
                };
                Some(crate::vector::BatchCall { slot, operation })
            })
            .collect()
    }

    fn carried_offsets(&self) -> Vec<usize> {
        self.group_columns
            .iter()
            .filter_map(|column| match column {
                GroupColumn::Carried(offset) => Some(*offset),
                _ => None,
            })
            .collect()
    }

    fn new_group(&self, set: usize, keys: Vec<Value>, row: &[Value], carried: &[usize]) -> Group {
        Group {
            set,
            keys,
            carried: carried
                .iter()
                .map(|&offset| row.get(offset).cloned().unwrap_or(Value::Null))
                .collect(),
            accumulators: self.calls.iter().map(Call::start).collect(),
            seen: self.calls.iter().map(|_| HashSet::new()).collect(),
            held: crate::memory::RowBytes::default(),
        }
    }

    pub(crate) fn run(
        &self,
        scope: Scope<'_>,
        feed: &mut RowFeed<'_>,
        memory: &mut WorkMemory,
        correlation: Option<&crate::subquery::Correlation<'_>>,
    ) -> SqlResult<Vec<Vec<Value>>> {
        if let Some(sets) = &self.sets {
            let groups = self.run_sets(sets, scope, feed, memory, correlation)?;
            return self.finished_rows(groups, correlation);
        }
        let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut integer_index: HashMap<i64, usize, SeededIntegerHash> = HashMap::default();
        let mut groups: Vec<Group> = Vec::new();
        let mut key = Vec::new();
        let mut key_values = Vec::with_capacity(self.keys.len());
        let mut distinct_key = Vec::new();
        let carried = self.carried_offsets();
        if let Some(batched) = self.batched_calls() {
            let mut group = self.new_group(0, Vec::new(), &[], &carried);
            group.accumulators = crate::vector::run_batched(&batched, feed)?;
            groups.push(group);
        } else {
            feed(&mut |row| {
                let evaluator = Evaluator {
                    scope,
                    row,
                    correlation,
                };
                key.clear();
                key_values.clear();
                let mut integer_key = None;
                let mut key_bytes = crate::memory::RowBytes::default();
                if let [expr] = self.keys.as_slice() {
                    let value = evaluator.eval(expr, None)?;
                    key_bytes.add(&value)?;
                    integer_key = integer_group_key(&value);
                    if integer_key.is_none() {
                        equality_key(&mut key, &value);
                        key_bytes.add_bytes(key.len())?;
                    }
                    key_values.push(value);
                } else {
                    for expr in &self.keys {
                        let value = evaluator.eval(expr, None)?;
                        key_bytes.add(&value)?;
                        let before = key.len();
                        equality_key(&mut key, &value);
                        key_bytes.add_bytes(key.len() - before)?;
                        key_values.push(value);
                    }
                }
                let found = if self.keys.is_empty() && !groups.is_empty() {
                    Some(&0)
                } else if let Some(integer_key) = integer_key {
                    integer_index.get(&integer_key)
                } else {
                    index.get(key.as_slice())
                };
                let at = match found {
                    Some(&at) => at,
                    None => {
                        memory.charge_row(&key_values)?;
                        memory.charge(key.len() + self.calls.len() * 64)?;
                        let mut group =
                            self.new_group(0, std::mem::take(&mut key_values), row, &carried);
                        for value in &group.carried {
                            key_bytes.add(value)?;
                        }
                        memory.charge_row(&group.carried)?;
                        group.held = key_bytes;
                        groups.push(group);
                        match integer_key {
                            Some(integer_key) => {
                                integer_index.insert(integer_key, groups.len() - 1)
                            }
                            None => index.insert(key.clone(), groups.len() - 1),
                        };
                        groups.len() - 1
                    }
                };
                self.accumulate(&mut groups[at], &evaluator, memory, &mut distinct_key)?;
                Ok(true)
            })?;
        }
        if groups.is_empty() && self.keys.is_empty() {
            groups.push(self.new_group(0, Vec::new(), &[], &carried));
        }
        self.finished_rows(groups, correlation)
    }

    fn run_sets(
        &self,
        sets: &crate::grouping_sets::ExpandedSets,
        scope: Scope<'_>,
        feed: &mut RowFeed<'_>,
        memory: &mut WorkMemory,
        correlation: Option<&crate::subquery::Correlation<'_>>,
    ) -> SqlResult<Vec<Group>> {
        let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut key = Vec::new();
        let mut values = Vec::with_capacity(self.keys.len());
        let mut distinct_key = Vec::new();
        let carried = self.carried_offsets();
        feed(&mut |row| {
            let evaluator = Evaluator {
                scope,
                row,
                correlation,
            };
            values.clear();
            for expr in &self.keys {
                values.push(evaluator.eval(expr, None)?);
            }
            for set in 0..sets.count() {
                key.clear();
                key.extend_from_slice(&set.to_le_bytes());
                let mut key_bytes = crate::memory::RowBytes::default();
                let mut key_values = Vec::with_capacity(values.len());
                for (at, value) in values.iter().enumerate() {
                    let value = if sets.keeps(set, at) {
                        value.clone()
                    } else {
                        Value::Null
                    };
                    key_bytes.add(&value)?;
                    let before = key.len();
                    equality_key(&mut key, &value);
                    key_bytes.add_bytes(key.len() - before)?;
                    key_values.push(value);
                }
                let found = index.get(key.as_slice()).copied();
                let at = match found {
                    Some(at) => at,
                    None => {
                        memory.charge_row(&key_values)?;
                        memory.charge(key.len() + self.calls.len() * 64)?;
                        let mut group = self.new_group(set, key_values, row, &carried);
                        for value in &group.carried {
                            key_bytes.add(value)?;
                        }
                        memory.charge_row(&group.carried)?;
                        group.held = key_bytes;
                        groups.push(group);
                        index.insert(key.clone(), groups.len() - 1);
                        groups.len() - 1
                    }
                };
                self.accumulate(&mut groups[at], &evaluator, memory, &mut distinct_key)?;
            }
            Ok(true)
        })?;
        for set in 0..sets.count() {
            if sets.keeps_none(set) && !groups.iter().any(|group| group.set == set) {
                groups.push(self.new_group(set, vec![Value::Null; self.keys.len()], &[], &carried));
            }
        }
        if sets.hierarchical {
            groups.sort_by(|left, right| rollup_order(sets, left, right));
        } else {
            groups.sort_by_key(|group| group.set);
        }
        Ok(groups)
    }

    fn accumulate(
        &self,
        group: &mut Group,
        evaluator: &Evaluator<'_>,
        memory: &mut WorkMemory,
        distinct_key: &mut Vec<u8>,
    ) -> SqlResult<()> {
        for (number, call) in self.calls.iter().enumerate() {
            let (condition, argument) = match &call.argument {
                Some(argument) => filtered_parts(argument),
                None => (None, None),
            };
            if let Some(condition) = condition
                && evaluator.boolean(condition, "FILTER")? != Some(true)
            {
                continue;
            }
            if call.function.is_hypothetical() {
                let before = group.accumulators[number].held_bytes();
                if let (Some(argument), Accumulator::Standing(standing)) =
                    (argument, &mut group.accumulators[number])
                {
                    standing
                        .add_row(call.function, argument, evaluator)
                        .map_err(|error| error.at_if_unplaced(call.position))?;
                }
                let grown = group.accumulators[number]
                    .held_bytes()
                    .saturating_sub(before);
                if grown > 0 {
                    group.held.add_bytes(grown)?;
                    memory.charge(grown)?;
                }
                continue;
            }
            if call.function == AggregateFunction::Native {
                if let Some(argument) = argument {
                    Self::step_native(
                        call,
                        argument,
                        group,
                        number,
                        evaluator,
                        memory,
                        distinct_key,
                    )
                    .map_err(|error| error.at_if_unplaced(call.position))?;
                }
                continue;
            }
            let Some(argument) = argument else {
                if let Accumulator::Count(count) = &mut group.accumulators[number] {
                    *count += 1;
                }
                continue;
            };
            let (argument, order) = ordered_parts(argument);
            let (value, delimiter) = match joined_parts(argument) {
                Some((value, fraction)) if call.function.is_ordered_set() => (
                    evaluator.eval(value, None)?,
                    Some(evaluator.eval(fraction, Some(SqlType::Double))?),
                ),
                Some((value, delimiter)) if call.function == AggregateFunction::StringAgg => {
                    let value = evaluator.eval(value, Some(SqlType::Text))?;
                    let hint = if matches!(value, Value::Bytea(_)) {
                        SqlType::Bytea
                    } else {
                        SqlType::Text
                    };
                    (value, Some(evaluator.eval(delimiter, Some(hint))?))
                }
                Some((key, member)) if call.function.builds_object() => (
                    evaluator.eval(key, Some(SqlType::Text))?,
                    Some(evaluator.eval(member, None)?),
                ),
                Some((dependent, independent)) if call.function.is_bivariate() => (
                    evaluator.eval(dependent, Some(SqlType::Double))?,
                    Some(evaluator.eval(independent, Some(SqlType::Double))?),
                ),
                _ => (evaluator.eval(argument, None)?, None),
            };
            if value.is_null() && !call.function.keeps_nulls() {
                continue;
            }
            if call.distinct {
                distinct_key.clear();
                equality_key(distinct_key, &value);
                if call.function.is_bivariate()
                    && let Some(independent) = &delimiter
                {
                    equality_key(distinct_key, independent);
                }
                if group.seen[number].contains(distinct_key.as_slice()) {
                    continue;
                }
                memory.charge(distinct_key.len() + 32)?;
                group.seen[number].insert(distinct_key.clone());
            }
            let before = group.accumulators[number].held_bytes();
            let accumulator = &mut group.accumulators[number];
            match order {
                Some((_, keys)) => {
                    let keys = keys
                        .iter()
                        .map(|key| evaluator.eval(key, None))
                        .collect::<SqlResult<Vec<Value>>>()?;
                    match accumulator {
                        Accumulator::Ordered(inputs) => inputs.push(OrderedInput {
                            keys,
                            value,
                            extra: delimiter,
                        }),
                        Accumulator::Digest(digest) => {
                            if digest.fraction.is_none() {
                                digest.fraction = delimiter.as_ref().and_then(Value::as_float);
                            }
                            if let Some(number) = value.as_float() {
                                digest.add(number);
                            }
                        }
                        _ => {}
                    }
                    Ok(())
                }
                None => call.feed(
                    accumulator,
                    value,
                    delimiter,
                    crate::json_functions::is_whole_row(argument),
                ),
            }
            .map_err(|error| error.at_if_unplaced(call.position))?;
            let grown = group.accumulators[number]
                .held_bytes()
                .saturating_sub(before);
            if grown > 0 {
                group.held.add_bytes(grown)?;
                memory.charge(grown)?;
            }
        }
        Ok(())
    }

    fn step_native(
        call: &Call,
        argument: &Expr,
        group: &mut Group,
        number: usize,
        evaluator: &Evaluator<'_>,
        memory: &mut WorkMemory,
        distinct_key: &mut Vec<u8>,
    ) -> SqlResult<()> {
        let Some((_, inputs)) = crate::native_functions::aggregate_parts(argument) else {
            return Ok(());
        };
        let values = inputs
            .iter()
            .map(|input| evaluator.eval(input, None))
            .collect::<SqlResult<Vec<Value>>>()?;
        if call.distinct {
            if values.iter().all(Value::is_null) {
                return Ok(());
            }
            distinct_key.clear();
            for value in &values {
                equality_key(distinct_key, value);
            }
            if group.seen[number].contains(distinct_key.as_slice()) {
                return Ok(());
            }
            memory.charge(distinct_key.len() + 32)?;
            group.seen[number].insert(distinct_key.clone());
        }
        let Accumulator::NativeRows { rows, bytes } = &mut group.accumulators[number] else {
            return Ok(());
        };
        let grown = values.iter().map(crate::memory::held_bytes).sum::<usize>() + 24;
        let total = bytes.saturating_add(grown);
        crate::memory::check_value_bytes(total)?;
        *bytes = total;
        rows.push(values);
        group.held.add_bytes(grown)?;
        memory.charge(grown)
    }

    fn finished_rows(
        &self,
        groups: Vec<Group>,
        correlation: Option<&crate::subquery::Correlation<'_>>,
    ) -> SqlResult<Vec<Vec<Value>>> {
        let mut rows = Vec::with_capacity(groups.len());
        for group in groups {
            let set = group.set;
            let mut accumulators: Vec<Option<Accumulator>> =
                group.accumulators.into_iter().map(Some).collect();
            let mut carried = group.carried.into_iter();
            let mut row = group.keys;
            for column in &self.group_columns {
                row.push(match column {
                    GroupColumn::Carried(_) => carried.next().unwrap_or(Value::Null),
                    GroupColumn::Aggregate(call) => match accumulators[*call].take() {
                        Some(accumulator) => self.calls[*call]
                            .finish(accumulator)
                            .map_err(|error| error.at_if_unplaced(self.calls[*call].position))?,
                        None => Value::Null,
                    },
                    GroupColumn::Grouping(keys) => Value::Integer(
                        crate::grouping_sets::grouping_bits(self.sets.as_ref(), set, keys),
                    ),
                    GroupColumn::GroupId => {
                        Value::Integer(self.sets.as_ref().map_or(0, |sets| sets.group_id(set)))
                    }
                });
            }
            if let Some(having) = &self.having {
                let evaluator = Evaluator {
                    scope: Scope::empty(),
                    row: &row,
                    correlation,
                };
                if evaluator.boolean(having, "HAVING")? != Some(true) {
                    continue;
                }
            }
            rows.push(row);
        }
        Ok(rows)
    }
}

fn rollup_order(
    sets: &crate::grouping_sets::ExpandedSets,
    left: &Group,
    right: &Group,
) -> Ordering {
    for (key, (left_value, right_value)) in left.keys.iter().zip(&right.keys).enumerate() {
        let rolled_up = |group: &Group| !sets.keeps(group.set, key);
        let order = rolled_up(left)
            .cmp(&rolled_up(right))
            .then_with(|| compare_values(left_value, right_value));
        if order != Ordering::Equal {
            return order;
        }
    }
    left.set.cmp(&right.set)
}
