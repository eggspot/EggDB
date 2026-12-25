//! The type errors PostgreSQL finds while it reads a statement, for a statement that evaluated its
//! expressions over no row and so met none of them.
//!
//! Each operator is run once over a sample value of each operand's type. Only operands whose type is
//! certain take part: columns of stored tables, casts, literals and operators over them.

use crate::ast::{Expr, ExprKind, InsertValue, JoinCondition, Literal, Name, Select, SelectItem};
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, children};
use crate::types::{Conversion, SqlType, Value, convert, parse_input};

pub(crate) fn check_select(select: &Select, scope: Scope<'_>) -> SqlResult<()> {
    if !applies() {
        return Ok(());
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            sample(expr, scope)?;
        }
    }
    check_truth(select.filter.as_ref(), "WHERE", scope)?;
    if let Some(from) = &select.from {
        for join in &from.joins {
            if let JoinCondition::On(condition) = &join.condition {
                check_truth(Some(condition), "JOIN/ON", scope)?;
            }
        }
    }
    for key in &select.group_by {
        sample(key, scope)?;
    }
    check_truth(select.having.as_ref(), "HAVING", scope)?;
    for item in &select.order_by {
        sample(&item.expr, scope)?;
    }
    Ok(())
}

pub(crate) fn check_condition(filter: Option<&Expr>, scope: Scope<'_>) -> SqlResult<()> {
    if applies() {
        check_truth(filter, "WHERE", scope)
    } else {
        Ok(())
    }
}

pub(crate) fn check_assignments(
    assignments: &[(Name, InsertValue)],
    targets: &[usize],
    table: &TableDefinition,
    scope: Scope<'_>,
) -> SqlResult<()> {
    if !applies() {
        return Ok(());
    }
    for ((_, value), &target) in assignments.iter().zip(targets) {
        let (InsertValue::Expr(expr), Some(column)) = (value, table.columns.get(target)) else {
            continue;
        };
        let Some(found) = sample(expr, scope)? else {
            continue;
        };
        if sample_value(column.sql_type).is_none() {
            continue;
        }
        let checked = match &expr.kind {
            ExprKind::Literal(Literal::String(text)) => parse_input(text, column.sql_type),
            _ => convert(found, column.sql_type, Conversion::Assignment),
        };
        if let Err(error) = checked
            && (is_type_error(error.state()) || is_input_error(error.state()))
        {
            return Err(error.at_if_unplaced(expr.position));
        }
    }
    Ok(())
}

fn applies() -> bool {
    crate::constraints::current_dialect() == Dialect::PostgreSql
}

fn is_type_error(state: SqlState) -> bool {
    [
        SqlState::UNDEFINED_FUNCTION,
        SqlState::DATATYPE_MISMATCH,
        SqlState::AMBIGUOUS_FUNCTION,
    ]
    .contains(&state)
}

fn is_input_error(state: SqlState) -> bool {
    [
        SqlState::INVALID_TEXT_REPRESENTATION,
        SqlState::INVALID_DATETIME_FORMAT,
        SqlState::DATETIME_FIELD_OVERFLOW,
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
    ]
    .contains(&state)
}

fn is_untyped(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Literal(Literal::String(_)))
}

fn check_truth(condition: Option<&Expr>, clause: &str, scope: Scope<'_>) -> SqlResult<()> {
    let Some(condition) = condition else {
        return Ok(());
    };
    let found = sample(condition, scope)?;
    let Some(sql_type) = found.as_ref().and_then(Value::sql_type) else {
        return Ok(());
    };
    if sql_type == SqlType::Boolean || is_untyped(condition) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "argument of {clause} must be type boolean, not type {}",
            sql_type.name()
        ),
    )
    .at(condition.position))
}

/// A value of the type `expr` has, after checking every operator in it; `None` when the type isn't
/// certain.
fn sample(expr: &Expr, scope: Scope<'_>) -> SqlResult<Option<Value>> {
    match &expr.kind {
        ExprKind::Literal(_) => Ok(evaluated(expr.clone(), false)?),
        ExprKind::Constant { value, sql_type } => Ok(if value.is_null() {
            sql_type.and_then(sample_value)
        } else {
            Some(value.clone())
        }),
        ExprKind::Column { qualifier, name } => {
            Ok(
                stored_column_type(qualifier.as_deref(), name, expr.position, scope)
                    .and_then(sample_value),
            )
        }
        ExprKind::Cast {
            expr: operand,
            sql_type,
        } => {
            sample(operand, scope)?;
            Ok(sample_value(*sql_type))
        }
        ExprKind::And(operands) => every_truth(operands, "AND", scope),
        ExprKind::Or(operands) => every_truth(operands, "OR", scope),
        ExprKind::Unary(crate::ast::UnaryOperator::Not, operand) => {
            check_truth(Some(operand), "NOT", scope)?;
            Ok(Some(Value::Boolean(true)))
        }
        ExprKind::Unary(operator, operand) => {
            let Some(operand) = operand_of(operand, scope)? else {
                return Ok(None);
            };
            let untyped = is_untyped(&operand);
            run(
                ExprKind::Unary(*operator, Box::new(operand)),
                expr.position,
                untyped,
            )
        }
        ExprKind::Binary(operator, left, right) => {
            let (left, right) = (operand_of(left, scope)?, operand_of(right, scope)?);
            let (Some(left), Some(right)) = (left, right) else {
                return Ok(None);
            };
            let untyped = is_untyped(&left) || is_untyped(&right);
            run(
                ExprKind::Binary(*operator, Box::new(left), Box::new(right)),
                expr.position,
                untyped,
            )
        }
        ExprKind::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let (left, right) = (operand_of(left, scope)?, operand_of(right, scope)?);
            if let (Some(left), Some(right)) = (left, right) {
                let untyped = is_untyped(&left) || is_untyped(&right);
                run(
                    ExprKind::IsDistinctFrom {
                        left: Box::new(left),
                        right: Box::new(right),
                        negated: *negated,
                    },
                    expr.position,
                    untyped,
                )?;
            }
            Ok(Some(Value::Boolean(true)))
        }
        ExprKind::Like {
            expr: text,
            pattern,
            negated,
            case_insensitive,
        } => {
            let (text, pattern) = (operand_of(text, scope)?, operand_of(pattern, scope)?);
            if let (Some(text), Some(pattern)) = (text, pattern) {
                run(
                    ExprKind::Like {
                        expr: Box::new(text),
                        pattern: Box::new(pattern),
                        negated: *negated,
                        case_insensitive: *case_insensitive,
                    },
                    expr.position,
                    false,
                )?;
            }
            Ok(Some(Value::Boolean(true)))
        }
        ExprKind::Between {
            expr: value,
            low,
            high,
            ..
        } => {
            for (operator, bound) in [
                (crate::ast::BinaryOperator::GreaterOrEqual, low),
                (crate::ast::BinaryOperator::LessOrEqual, high),
            ] {
                compare(operator, value, bound, expr.position, scope)?;
            }
            Ok(Some(Value::Boolean(true)))
        }
        ExprKind::InList {
            expr: value, list, ..
        } => {
            for item in list {
                compare(
                    crate::ast::BinaryOperator::Equal,
                    value,
                    item,
                    expr.position,
                    scope,
                )?;
            }
            Ok(Some(Value::Boolean(true)))
        }
        ExprKind::IsNull { expr: operand, .. } | ExprKind::IsTruth { expr: operand, .. } => {
            sample(operand, scope)?;
            Ok(Some(Value::Boolean(true)))
        }
        ExprKind::Function { name, .. } if name.starts_with('*') => Ok(None),
        ExprKind::Subquery(_) => Ok(None),
        _ => {
            for child in children(expr) {
                sample(child, scope)?;
            }
            Ok(None)
        }
    }
}

fn compare(
    operator: crate::ast::BinaryOperator,
    left: &Expr,
    right: &Expr,
    position: usize,
    scope: Scope<'_>,
) -> SqlResult<()> {
    let (left, right) = (operand_of(left, scope)?, operand_of(right, scope)?);
    if let (Some(left), Some(right)) = (left, right) {
        let untyped = is_untyped(&left) || is_untyped(&right);
        run(
            ExprKind::Binary(operator, Box::new(left), Box::new(right)),
            position,
            untyped,
        )?;
    }
    Ok(())
}

fn every_truth(operands: &[Expr], operator: &str, scope: Scope<'_>) -> SqlResult<Option<Value>> {
    for operand in operands {
        check_truth(Some(operand), operator, scope)?;
    }
    Ok(Some(Value::Boolean(true)))
}

/// `expr` as an operand: a literal as it is written, so it takes its type from the other operand,
/// anything else as a value of its type.
fn operand_of(expr: &Expr, scope: Scope<'_>) -> SqlResult<Option<Expr>> {
    match &expr.kind {
        ExprKind::Literal(Literal::Null) => Ok(None),
        ExprKind::Literal(_) => Ok(Some(expr.clone())),
        _ => Ok(sample(expr, scope)?.map(|value| Expr {
            kind: ExprKind::Constant {
                sql_type: value.sql_type(),
                value,
            },
            position: expr.position,
        })),
    }
}

fn run(kind: ExprKind, position: usize, has_untyped_literal: bool) -> SqlResult<Option<Value>> {
    evaluated(Expr { kind, position }, has_untyped_literal)
}

fn evaluated(expr: Expr, has_untyped_literal: bool) -> SqlResult<Option<Value>> {
    let position = expr.position;
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    match evaluator.eval(&expr, None) {
        Ok(value) => Ok((!value.is_null()).then_some(value)),
        Err(error)
            if is_type_error(error.state())
                || has_untyped_literal && is_input_error(error.state()) =>
        {
            Err(error.at_if_unplaced(position))
        }
        Err(_) => Ok(None),
    }
}

/// The type of a column of a stored table. A derived table's columns have the types its query was
/// read to give, which aren't always certain.
fn stored_column_type(
    qualifier: Option<&str>,
    name: &str,
    position: usize,
    scope: Scope<'_>,
) -> Option<SqlType> {
    let offset = scope.column(qualifier, name, position).ok()?;
    let (source, index) = scope.source_of(offset)?;
    if crate::temp_tables::temp_definition(&source.table.name).is_some() {
        return None;
    }
    source
        .table
        .columns
        .get(index)
        .map(|column| column.sql_type)
}

fn sample_value(sql_type: SqlType) -> Option<Value> {
    let text = match sql_type {
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt | SqlType::Numeric(_) => "1",
        SqlType::Real | SqlType::Double => "1",
        SqlType::Boolean => "true",
        SqlType::Text | SqlType::Varchar(_) | SqlType::Bpchar(_) => "a",
        SqlType::Date | SqlType::Timestamp(_) | SqlType::TimestampTz(_) => "2000-01-01",
        SqlType::Time(_) | SqlType::TimeTz(_) => "00:00:00",
        SqlType::Interval { .. } => "1 day",
        SqlType::Json | SqlType::Jsonb => "{}",
        SqlType::Uuid => "00000000-0000-0000-0000-000000000000",
        SqlType::Bytea => "a",
        _ => return None,
    };
    parse_input(text, sql_type.without_modifier()).ok()
}
