//! `CREATE AGGREGATE` (#360): aggregates made from a state function, a state type, an initial
//! condition and a final function, as PostgreSQL defines them. A call is rewritten, when a
//! statement is prepared, into one `array_agg` per argument wrapped in a fold that runs the
//! state function over the collected rows and then the final function, so grouping, `FILTER`
//! and the rest of the aggregate machinery work unchanged. State and final functions may be
//! user routines or built-in functions, PostgreSQL's internal names such as `int4pl` and
//! `float8larger` included. Aggregates overload by their number of arguments.

use crate::ast::{AggregateFunction, BinaryOperator, Expr, ExprKind, Literal};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;

pub(crate) const AGGREGATE_SPACE: u8 = 0x27;
const RECORD_VERSION: u8 = 1;
/// The internal function a user aggregate call becomes.
pub(crate) const FOLD_FUNCTION: &str = "*user_aggregate*";
const ROUTINE: &str = "routine";
const BUILT_IN: &str = "built-in";

/// A user aggregate as `CREATE AGGREGATE` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AggregateDefinition {
    pub(crate) name: String,
    pub(crate) argument_types: Vec<String>,
    pub(crate) direct_arguments: usize,
    pub(crate) options: Vec<(String, String)>,
}

impl AggregateDefinition {
    pub(crate) fn option(&self, name: &str) -> Option<&str> {
        self.options.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    fn state_function(&self) -> SqlResult<&str> {
        self.option("sfunc").ok_or_else(|| {
            SqlError::new(SqlState::INVALID_FUNCTION_DEFINITION, "aggregate sfunc must be specified")
        })
    }

    fn state_type(&self) -> SqlResult<&str> {
        self.option("stype").ok_or_else(|| {
            SqlError::new(SqlState::INVALID_FUNCTION_DEFINITION, "aggregate stype must be specified")
        })
    }
}

fn prefix() -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(AGGREGATE_SPACE);
    key
}

fn key(name: &str, arguments: usize) -> Vec<u8> {
    let mut key = prefix();
    key.extend_from_slice(name.to_lowercase().as_bytes());
    key.push(0);
    key.extend_from_slice(&u16::try_from(arguments).unwrap_or(u16::MAX).to_be_bytes());
    key
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&u32::try_from(text.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn encode(definition: &AggregateDefinition) -> Vec<u8> {
    let mut out = vec![RECORD_VERSION];
    put_text(&mut out, &definition.name);
    out.extend_from_slice(&(definition.direct_arguments as u32).to_be_bytes());
    out.extend_from_slice(&(definition.argument_types.len() as u32).to_be_bytes());
    for argument in &definition.argument_types {
        put_text(&mut out, argument);
    }
    out.extend_from_slice(&(definition.options.len() as u32).to_be_bytes());
    for (option, value) in &definition.options {
        put_text(&mut out, option);
        put_text(&mut out, value);
    }
    out
}

struct Reader<'b> {
    bytes: &'b [u8],
    at: usize,
}

impl Reader<'_> {
    fn number(&mut self) -> SqlResult<u32> {
        let four = self
            .bytes
            .get(self.at..self.at + 4)
            .and_then(|four| <[u8; 4]>::try_from(four).ok())
            .ok_or_else(damaged)?;
        self.at += 4;
        Ok(u32::from_be_bytes(four))
    }

    fn text(&mut self) -> SqlResult<String> {
        let length = self.number()? as usize;
        let bytes = self.bytes.get(self.at..self.at.saturating_add(length)).ok_or_else(damaged)?;
        self.at += length;
        String::from_utf8(bytes.to_vec()).map_err(|_| damaged())
    }

    fn count(&mut self) -> SqlResult<usize> {
        let count = self.number()? as usize;
        if count > self.bytes.len() {
            return Err(damaged());
        }
        Ok(count)
    }
}

fn damaged() -> SqlError {
    crate::encoding::corrupt("aggregate definition")
}

fn decode(bytes: &[u8]) -> SqlResult<AggregateDefinition> {
    if bytes.first() != Some(&RECORD_VERSION) {
        return Err(damaged());
    }
    let mut reader = Reader { bytes, at: 1 };
    let name = reader.text()?;
    let direct_arguments = reader.number()? as usize;
    let argument_count = reader.count()?;
    let argument_types = (0..argument_count).map(|_| reader.text()).collect::<SqlResult<Vec<String>>>()?;
    let option_count = reader.count()?;
    let options = (0..option_count)
        .map(|_| Ok((reader.text()?, reader.text()?)))
        .collect::<SqlResult<Vec<(String, String)>>>()?;
    Ok(AggregateDefinition {
        name,
        argument_types,
        direct_arguments,
        options,
    })
}

/// The user aggregate `name` taking `arguments` arguments, if there is one.
pub(crate) fn find(reader: &dyn KeyValueRead, name: &str, arguments: usize) -> SqlResult<Option<AggregateDefinition>> {
    let base = name.strip_prefix("public.").unwrap_or(name);
    reader.get(&key(base, arguments))?.map(|bytes| decode(&bytes)).transpose()
}

/// Every user aggregate.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<AggregateDefinition>> {
    let start = prefix();
    let mut found = Vec::new();
    let mut failure = None;
    reader.scan(&start, &prefix_end(&start), ScanDirection::Forward, &mut |_, value| match decode(value) {
        Ok(definition) => {
            found.push(definition);
            Ok(true)
        }
        Err(error) => {
            failure = Some(error);
            Ok(false)
        }
    })?;
    match failure {
        Some(error) => Err(error),
        None => Ok(found),
    }
}

/// Stores `definition`, replacing one of the same name and arity only with `or_replace`.
pub(crate) fn create(writer: &mut dyn KeyValueWrite, definition: &AggregateDefinition, or_replace: bool) -> SqlResult<()> {
    definition.state_function()?;
    definition.state_type()?;
    let stored_key = key(&definition.name, definition.argument_types.len());
    if writer.get(&stored_key)?.is_some() && !or_replace {
        return Err(SqlError::new(
            SqlState::DUPLICATE_FUNCTION,
            format!(
                "function \"{}\" already exists with the same argument types",
                definition.name
            ),
        ));
    }
    writer.put(&stored_key, &encode(definition))
}

/// Drops the aggregate `name` of `arguments` arguments, or of any arity with `None`.
pub(crate) fn drop(writer: &mut dyn KeyValueWrite, name: &str, arguments: Option<usize>, if_exists: bool) -> SqlResult<bool> {
    let keys: Vec<Vec<u8>> = match arguments {
        Some(count) => vec![key(name, count)],
        None => {
            let mut start = prefix();
            start.extend_from_slice(name.to_lowercase().as_bytes());
            start.push(0);
            let mut found = Vec::new();
            writer.scan(&start, &prefix_end(&start), ScanDirection::Forward, &mut |key, _| {
                found.push(key.to_vec());
                Ok(true)
            })?;
            found
        }
    };
    let mut dropped = false;
    for stored in keys {
        dropped |= writer.delete(&stored)?;
    }
    if !dropped && !if_exists {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("aggregate {name} does not exist"),
        ));
    }
    Ok(dropped)
}

fn literal(text: &str, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::String(text.to_owned())),
        position,
    }
}

/// The fold a call of `definition` with `arguments` becomes; `state_is_routine` and
/// `final_is_routine` say whether those functions are user routines, and `strict` whether the
/// state function is strict.
pub(crate) fn rewritten_call(
    definition: &AggregateDefinition,
    arguments: Vec<Expr>,
    state_is_routine: bool,
    final_is_routine: bool,
    strict: bool,
    position: usize,
) -> SqlResult<Expr> {
    let mut folded = vec![
        literal(&definition.name, position),
        literal(definition.state_function()?, position),
        literal(if state_is_routine { ROUTINE } else { BUILT_IN }, position),
        literal(if strict { "strict" } else { "called" }, position),
        match definition.option("initcond") {
            Some(initial) => literal(initial, position),
            None => Expr {
                kind: ExprKind::Literal(Literal::Null),
                position,
            },
        },
        literal(definition.state_type()?, position),
        literal(definition.option("finalfunc").unwrap_or_default(), position),
        literal(if final_is_routine { ROUTINE } else { BUILT_IN }, position),
        literal(if definition.option("finalfunc_extra").is_some() { "extra" } else { "plain" }, position),
    ];
    let collected = if arguments.is_empty() {
        vec![Expr {
            kind: ExprKind::Literal(Literal::Boolean(true)),
            position,
        }]
    } else {
        arguments
    };
    folded.push(literal(&definition.argument_types.len().to_string(), position));
    for argument in collected {
        folded.push(Expr {
            kind: ExprKind::Aggregate {
                function: AggregateFunction::ArrayAgg,
                argument: Some(Box::new(argument)),
                distinct: false,
            },
            position,
        });
    }
    Ok(Expr {
        kind: ExprKind::Function {
            name: FOLD_FUNCTION.to_owned(),
            arguments: folded,
        },
        position,
    })
}

fn constant(value: Value) -> Expr {
    let sql_type = value.sql_type();
    Expr {
        kind: ExprKind::Constant { value, sql_type },
        position: 0,
    }
}

fn binary(operator: BinaryOperator, left: Expr, right: Expr) -> Expr {
    Expr {
        kind: ExprKind::Binary(operator, Box::new(left), Box::new(right)),
        position: 0,
    }
}

fn function(name: &str, arguments: Vec<Expr>) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: name.to_owned(),
            arguments,
        },
        position: 0,
    }
}

fn internal_call(name: &str, mut arguments: Vec<Expr>) -> Expr {
    let base = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let operator = match base {
        "int2pl" | "int4pl" | "int8pl" | "int24pl" | "int42pl" | "int48pl" | "int84pl" | "float4pl" | "float8pl"
        | "numeric_add" | "interval_pl" | "cash_pl" => Some(BinaryOperator::Add),
        "int2mi" | "int4mi" | "int8mi" | "float4mi" | "float8mi" | "numeric_sub" | "interval_mi" => {
            Some(BinaryOperator::Subtract)
        }
        "int2mul" | "int4mul" | "int8mul" | "float4mul" | "float8mul" | "numeric_mul" => Some(BinaryOperator::Multiply),
        "int4div" | "int8div" | "float4div" | "float8div" | "numeric_div" => Some(BinaryOperator::Divide),
        "textcat" | "byteacat" => Some(BinaryOperator::Concat),
        _ => None,
    };
    if let (Some(operator), 2) = (operator, arguments.len()) {
        let right = arguments.pop().unwrap_or_else(|| constant(Value::Null));
        let left = arguments.pop().unwrap_or_else(|| constant(Value::Null));
        return binary(operator, left, right);
    }
    let renamed = if base.ends_with("larger") || base == "boolor_statefunc" {
        "greatest"
    } else if base.ends_with("smaller") || base == "booland_statefunc" {
        "least"
    } else {
        base
    };
    function(renamed, arguments)
}

fn call(evaluator: &Evaluator<'_>, name: &str, is_routine: bool, values: Vec<Value>) -> SqlResult<Value> {
    let arguments: Vec<Expr> = values.into_iter().map(constant).collect();
    let expr = if is_routine {
        crate::routines::marked_call(name.to_owned(), vec![None; arguments.len()], arguments, 0)
    } else {
        internal_call(name, arguments)
    };
    evaluator.eval(&expr, None)
}

fn initial_state(evaluator: &Evaluator<'_>, initial: &Value, state_type: &str) -> SqlResult<Value> {
    let Value::Text(initial) = initial else {
        return Ok(Value::Null);
    };
    let text = format!("CAST('{}' AS {state_type})", initial.replace('\'', "''"));
    let tokens = crate::lexer::tokenize_in(&text, crate::Dialect::PostgreSql)?;
    let mut parser = crate::parser::Parser::new(&text, &tokens);
    let expr = parser.expression()?;
    evaluator.eval(&expr, None)
}

fn rows_of(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(array) => array.items.clone(),
        _ => Vec::new(),
    }
}

fn text_at(values: &[Value], at: usize) -> String {
    values.get(at).and_then(Value::to_text).unwrap_or_default()
}

/// The fold a user aggregate call became: the state function over every collected row, then
/// the final function.
pub(crate) fn fold(evaluator: &Evaluator<'_>, values: &[Value]) -> SqlResult<Value> {
    if values.len() < 11 {
        return Err(SqlError::new(SqlState::INTERNAL_ERROR, "a user aggregate call lost its parts"));
    }
    let state_function = text_at(values, 1);
    let state_is_routine = text_at(values, 2) == ROUTINE;
    let strict = text_at(values, 3) == "strict";
    let final_function = text_at(values, 6);
    let final_is_routine = text_at(values, 7) == ROUTINE;
    let final_extra = text_at(values, 8) == "extra";
    let declared_arguments: usize = text_at(values, 9).parse().unwrap_or(0);
    let columns: Vec<Vec<Value>> = values[10..].iter().map(rows_of).collect();
    let row_count = columns.first().map_or(0, Vec::len);
    let mut state = initial_state(evaluator, &values[4], &text_at(values, 5))?;
    for row in 0..row_count {
        let inputs: Vec<Value> = if declared_arguments == 0 {
            Vec::new()
        } else {
            columns.iter().map(|column| column.get(row).cloned().unwrap_or(Value::Null)).collect()
        };
        if strict {
            if inputs.iter().any(Value::is_null) {
                continue;
            }
            if state.is_null() {
                if let Some(first) = inputs.first() {
                    state = first.clone();
                    continue;
                }
            }
        }
        let mut arguments = Vec::with_capacity(inputs.len() + 1);
        arguments.push(state);
        arguments.extend(inputs);
        state = call(evaluator, &state_function, state_is_routine, arguments)?;
    }
    if final_function.is_empty() {
        return Ok(state);
    }
    let mut arguments = vec![state];
    if final_extra {
        arguments.extend((0..declared_arguments).map(|_| Value::Null));
    }
    call(evaluator, &final_function, final_is_routine, arguments)
}

#[cfg(test)]
mod tests {
    use super::{AggregateDefinition, decode, encode};

    #[test]
    fn definitions_round_trip() {
        let definition = AggregateDefinition {
            name: "avg2".to_owned(),
            argument_types: vec!["float8".to_owned()],
            direct_arguments: 0,
            options: vec![
                ("sfunc".to_owned(), "float8_accum".to_owned()),
                ("stype".to_owned(), "float8[]".to_owned()),
                ("initcond".to_owned(), "{0,0,0}".to_owned()),
            ],
        };
        assert_eq!(decode(&encode(&definition)).unwrap(), definition);
        assert!(decode(&[9]).is_err());
    }
}
