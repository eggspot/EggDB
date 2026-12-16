//! PostgreSQL's intarray extension (#360), written from its manual: functions and operators
//! over arrays of integers without NULLs (`icount`, `sort`, `sort_asc`, `sort_desc`, `uniq`,
//! `idx`, `subarray`, `intset`, `+`, `-`, `|`, `&`, `#`) and `query_int` queries such as
//! `1&(2|3)` matched with `@@`.

use crate::arrays::{ArrayElement, ArrayValue};
use crate::ast::BinaryOperator;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};

const FUNCTIONS: [&str; 8] = ["icount", "sort", "sort_asc", "sort_desc", "uniq", "idx", "subarray", "intset"];

/// The function prefix `#` stands for.
pub(crate) const COUNT_OPERATOR: &str = "icount";

fn nulls_found() -> SqlError {
    SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array must not contain nulls")
}

fn wrong_arguments(name: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name} does not take these arguments"))
}

fn is_integer_array(value: &Value) -> bool {
    matches!(value, Value::Array(array)
        if matches!(array.element, ArrayElement::Integer | ArrayElement::SmallInt | ArrayElement::BigInt))
}

fn is_integer_array_type(sql_type: Option<SqlType>) -> bool {
    matches!(
        sql_type,
        Some(SqlType::Array(ArrayElement::Integer | ArrayElement::SmallInt | ArrayElement::BigInt))
    )
}

fn integers(value: &Value) -> SqlResult<Vec<i32>> {
    let array = match value {
        Value::Array(array) => std::borrow::Cow::Borrowed(array.as_ref()),
        Value::Text(text) => std::borrow::Cow::Owned(crate::arrays::parse_text(text, ArrayElement::Integer)?),
        _ => return Err(wrong_arguments("intarray")),
    };
    crate::array_dimensions::leaves(&array)
        .into_iter()
        .map(|item| match item {
            Value::Null => Err(nulls_found()),
            other => other
                .as_integer()
                .and_then(|number| i32::try_from(number).ok())
                .ok_or_else(|| SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")),
        })
        .collect()
}

fn array_value(items: Vec<i32>) -> Value {
    Value::Array(Box::new(ArrayValue::new(
        ArrayElement::Integer,
        items.into_iter().map(Value::Integer).collect(),
    )))
}

fn sorted_unique(mut items: Vec<i32>) -> Vec<i32> {
    items.sort_unstable();
    items.dedup();
    items
}

fn integer(value: &Value) -> SqlResult<i64> {
    value.as_integer().ok_or_else(|| wrong_arguments("intarray"))
}

fn position_of(items: &[i32], wanted: i32) -> i32 {
    items.iter().position(|item| *item == wanted).map_or(0, |at| at as i32 + 1)
}

fn sub_array(items: &[i32], start: i64, length: Option<i64>) -> Vec<i32> {
    let count = items.len() as i64;
    let mut from = if start < 0 { count + start } else { start - 1 };
    if from < 0 {
        from = 0;
    }
    let to = match length {
        Some(length) if length < 0 => count + length,
        Some(length) => from + length,
        None => count,
    }
    .min(count);
    if from >= to {
        return Vec::new();
    }
    items[from as usize..to as usize].to_vec()
}

pub(crate) fn result_type(name: &str, first: Option<SqlType>, second: Option<SqlType>) -> Option<SqlType> {
    let array = SqlType::Array(ArrayElement::Integer);
    if is_integer_array_type(first) {
        match name {
            crate::ranges::INTEGER_AND | crate::ranges::INTEGER_OR => return Some(array),
            crate::ranges::INTEGER_XOR => return Some(SqlType::Integer),
            _ => {}
        }
    }
    if is_integer_array_type(second) && name == crate::ranges::INTEGER_OR {
        return Some(array);
    }
    match name {
        "icount" | "idx" => Some(SqlType::Integer),
        "sort" | "sort_asc" | "sort_desc" | "uniq" | "subarray" | "intset" => Some(array),
        _ => None,
    }
}

/// The value of an intarray function, or of `|`, `&` and `#` on integer arrays.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let array_operator = matches!(name, crate::ranges::INTEGER_AND | crate::ranges::INTEGER_OR | crate::ranges::INTEGER_XOR)
        && values.iter().any(is_integer_array);
    let takes_array = FUNCTIONS.contains(&name)
        && (name == "intset" || values.first().is_some_and(|first| is_integer_array(first) || matches!(first, Value::Text(_))));
    if !array_operator && !takes_array {
        return None;
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(call(name, values))
}

fn call(name: &str, values: &[Value]) -> SqlResult<Value> {
    match (name, values) {
        (crate::ranges::INTEGER_AND, [left, right]) => {
            let right = sorted_unique(integers(right)?);
            Ok(array_value(
                sorted_unique(integers(left)?).into_iter().filter(|item| right.binary_search(item).is_ok()).collect(),
            ))
        }
        (crate::ranges::INTEGER_OR, [left, right]) => {
            let mut all = if is_integer_array(left) {
                integers(left)?
            } else {
                vec![i32::try_from(integer(left)?).map_err(|_| wrong_arguments(name))?]
            };
            if is_integer_array(right) {
                all.extend(integers(right)?);
            } else {
                all.push(i32::try_from(integer(right)?).map_err(|_| wrong_arguments(name))?);
            }
            Ok(array_value(sorted_unique(all)))
        }
        (crate::ranges::INTEGER_XOR, [array, wanted]) => {
            let wanted = i32::try_from(integer(wanted)?).map_err(|_| wrong_arguments(name))?;
            Ok(Value::Integer(position_of(&integers(array)?, wanted)))
        }
        ("icount", [array]) => Ok(Value::Integer(integers(array)?.len() as i32)),
        ("sort" | "sort_asc", [array]) => {
            let mut items = integers(array)?;
            items.sort_unstable();
            Ok(array_value(items))
        }
        ("sort", [array, direction]) => {
            let mut items = integers(array)?;
            items.sort_unstable();
            match direction.to_text().unwrap_or_default().trim().to_ascii_lowercase().as_str() {
                "asc" => {}
                "desc" => items.reverse(),
                _ => {
                    return Err(SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "second parameter must be \"ASC\" or \"DESC\"",
                    ));
                }
            }
            Ok(array_value(items))
        }
        ("sort_desc", [array]) => {
            let mut items = integers(array)?;
            items.sort_unstable_by(|a, b| b.cmp(a));
            Ok(array_value(items))
        }
        ("uniq", [array]) => {
            let mut items = integers(array)?;
            items.dedup();
            Ok(array_value(items))
        }
        ("idx", [array, wanted]) => {
            let wanted = i32::try_from(integer(wanted)?).map_err(|_| wrong_arguments(name))?;
            Ok(Value::Integer(position_of(&integers(array)?, wanted)))
        }
        ("subarray", [array, start]) => Ok(array_value(sub_array(&integers(array)?, integer(start)?, None))),
        ("subarray", [array, start, length]) => {
            Ok(array_value(sub_array(&integers(array)?, integer(start)?, Some(integer(length)?))))
        }
        ("intset", [number]) => {
            let number = i32::try_from(integer(number)?).map_err(|_| wrong_arguments(name))?;
            Ok(array_value(vec![number]))
        }
        _ => Err(wrong_arguments(name)),
    }
}

/// `int[] + int`, `int[] + int[]`, `int[] - int` and `int[] - int[]`.
pub(crate) fn arithmetic(operator: BinaryOperator, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    if !matches!(operator, BinaryOperator::Add | BinaryOperator::Subtract) || !is_integer_array(left) {
        return None;
    }
    if right.is_null() {
        return Some(Ok(Value::Null));
    }
    Some((|| {
        let mut items = integers(left)?;
        let right_is_array = is_integer_array(right) || matches!(right, Value::Text(text) if text.trim_start().starts_with('{'));
        match (operator, right_is_array) {
            (BinaryOperator::Add, true) => items.extend(integers(right)?),
            (BinaryOperator::Add, false) => {
                items.push(i32::try_from(integer(right)?).map_err(|_| wrong_arguments("+"))?);
            }
            (_, true) => {
                let removed = sorted_unique(integers(right)?);
                items = sorted_unique(items).into_iter().filter(|item| removed.binary_search(item).is_err()).collect();
            }
            (_, false) => {
                let removed = i32::try_from(integer(right)?).map_err(|_| wrong_arguments("-"))?;
                items.retain(|item| *item != removed);
            }
        }
        Ok(array_value(items))
    })())
}

/// The static type of `int[] + x` and `int[] - x`.
pub(crate) fn arithmetic_type(operator: BinaryOperator, left: Option<SqlType>) -> Option<SqlType> {
    (matches!(operator, BinaryOperator::Add | BinaryOperator::Subtract) && is_integer_array_type(left))
        .then_some(SqlType::Array(ArrayElement::Integer))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IntegerQuery {
    Value(i32),
    Not(Box<IntegerQuery>),
    And(Box<IntegerQuery>, Box<IntegerQuery>),
    Or(Box<IntegerQuery>, Box<IntegerQuery>),
}

struct QueryReader<'t> {
    bytes: &'t [u8],
    at: usize,
}

impl QueryReader<'_> {
    fn invalid(&self) -> SqlError {
        SqlError::new(SqlState::SYNTAX_ERROR, format!("syntax error in query_int at position {}", self.at + 1))
    }

    fn peek(&mut self) -> Option<u8> {
        while self.bytes.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
        self.bytes.get(self.at).copied()
    }

    fn either(&mut self) -> SqlResult<IntegerQuery> {
        let mut left = self.both()?;
        while self.peek() == Some(b'|') {
            self.at += 1;
            left = IntegerQuery::Or(Box::new(left), Box::new(self.both()?));
        }
        Ok(left)
    }

    fn both(&mut self) -> SqlResult<IntegerQuery> {
        let mut left = self.unary()?;
        while self.peek() == Some(b'&') {
            self.at += 1;
            left = IntegerQuery::And(Box::new(left), Box::new(self.unary()?));
        }
        Ok(left)
    }

    fn unary(&mut self) -> SqlResult<IntegerQuery> {
        match self.peek() {
            Some(b'!') => {
                self.at += 1;
                Ok(IntegerQuery::Not(Box::new(self.unary()?)))
            }
            Some(b'(') => {
                self.at += 1;
                let inner = self.either()?;
                if self.peek() != Some(b')') {
                    return Err(self.invalid());
                }
                self.at += 1;
                Ok(inner)
            }
            Some(byte) if byte == b'-' || byte.is_ascii_digit() => {
                let start = self.at;
                self.at += 1;
                while self.bytes.get(self.at).is_some_and(u8::is_ascii_digit) {
                    self.at += 1;
                }
                std::str::from_utf8(&self.bytes[start..self.at])
                    .ok()
                    .and_then(|digits| digits.parse().ok())
                    .map(IntegerQuery::Value)
                    .ok_or_else(|| self.invalid())
            }
            _ => Err(self.invalid()),
        }
    }
}

/// The `query_int` written as `text`.
pub(crate) fn parse_query(text: &str) -> SqlResult<IntegerQuery> {
    let mut reader = QueryReader { bytes: text.as_bytes(), at: 0 };
    let query = reader.either()?;
    if reader.peek().is_some() {
        return Err(reader.invalid());
    }
    Ok(query)
}

fn query_matches(query: &IntegerQuery, sorted: &[i32]) -> bool {
    match query {
        IntegerQuery::Value(number) => sorted.binary_search(number).is_ok(),
        IntegerQuery::Not(inner) => !query_matches(inner, sorted),
        IntegerQuery::And(left, right) => query_matches(left, sorted) && query_matches(right, sorted),
        IntegerQuery::Or(left, right) => query_matches(left, sorted) || query_matches(right, sorted),
    }
}

/// `int[] @@ query_int`.
pub(crate) fn matches_query(array: &Value, query: &Value) -> Option<SqlResult<Value>> {
    if !is_integer_array(array) {
        return None;
    }
    if query.is_null() {
        return Some(Ok(Value::Null));
    }
    let text = match crate::contrib_types::contrib_of(query) {
        Some(contrib) => contrib.text.clone(),
        None => query.to_text().unwrap_or_default(),
    };
    Some(parse_query(&text).and_then(|query| {
        let sorted = sorted_unique(integers(array)?);
        Ok(Value::Boolean(query_matches(&query, &sorted)))
    }))
}

#[cfg(test)]
mod tests {
    use super::{parse_query, query_matches, sub_array};

    #[test]
    fn queries_and_subarrays_follow_the_manual() {
        let query = parse_query("1&(2|3)").unwrap();
        assert!(query_matches(&query, &[1, 3]));
        assert!(!query_matches(&query, &[1, 4]));
        assert!(query_matches(&parse_query("!5").unwrap(), &[1]));
        assert!(parse_query("1&").is_err());
        assert_eq!(sub_array(&[1, 2, 3, 2, 1], 2, Some(3)), vec![2, 3, 2]);
        assert_eq!(sub_array(&[1, 2, 3, 2, 1], -2, None), vec![2, 1]);
    }
}
