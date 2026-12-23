//! The functions PostgreSQL's catalog keeps for each of its types beside the operators:
//! comparison and hash support, the larger and the smaller of two values, a value's binary
//! form, the width of a range, window frames, type modifiers, and the transition functions
//! users build their own aggregates on. `pg_catalog/builtin_functions.txt` says which types
//! each takes. The running sums of squares follow Youngs and Cramer's 1971 method.

use crate::arrays::{ArrayElement, ArrayValue};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::numeric::Numeric;
use crate::operator_functions::{by_symbol, converted, fit_types, is_polymorphic, missing};
use crate::pg_catalog::{BuiltinFunction, builtin_functions_named, type_oid};
use crate::types::{SqlType, Value, compare_values};
use std::cmp::{Ordering, Reverse};

/// `JSON_OBJECT(… ABSENT ON NULL)`: the names and values whose value is not NULL.
pub(crate) const JSON_PRESENT_OBJECT: &str = "*json_present_object*";
/// `JSON_ARRAY(… ABSENT ON NULL)`: the values that are not NULL.
pub(crate) const JSON_PRESENT_ARRAY: &str = "*json_present_array*";

const LARGEST_NUMERIC_PRECISION: i64 = 1000;
const LARGEST_TIME_PRECISION: i64 = 6;
const HEADER_BYTES: i64 = 4;
const EVERY_INTERVAL_FIELD: i64 = 0x7FFF;
const DEFAULT_PRECISION: i64 = 0xFFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Comparison,
    Larger,
    Smaller,
    BinaryForm,
    Hash,
    SeededHash,
    RangeWidth,
    CanonicalRange,
    InRange,
    TypeModifier,
    Transition,
    Renamed(&'static str),
}

/// Functions that only give another name to one the engine has.
const RENAMED: [(&str, &str); 15] = [
    ("dexp", "exp"),
    ("dlog1", "ln"),
    ("dlog10", "log"),
    ("dround", "round"),
    ("dtrunc", "trunc"),
    ("numeric_exp", "exp"),
    ("numeric_ln", "ln"),
    ("numeric_log", "log"),
    ("numeric_sqrt", "sqrt"),
    ("numeric_div_trunc", "div"),
    ("textlen", "length"),
    ("json_object", "json_object"),
    ("jsonb_object", "json_object"),
    ("similar_escape", "similar_to_escape"),
    ("notlike", "!~~"),
];

const TRANSITIONS: [&str; 52] = [
    "any_value_transfn", "array_larger", "array_smaller", "float4_accum", "float8_accum", "float8_combine",
    "float8_avg", "float8_var_pop", "float8_var_samp", "float8_stddev_pop", "float8_stddev_samp", "float8_regr_accum",
    "float8_regr_combine", "float8_regr_sxx", "float8_regr_syy", "float8_regr_sxy", "float8_regr_avgx",
    "float8_regr_avgy", "float8_regr_r2", "float8_regr_slope", "float8_regr_intercept", "float8_covar_pop",
    "float8_covar_samp", "float8_corr", "int2_sum", "int4_sum", "int8_sum", "int8inc", "int8inc_any",
    "int8inc_float8_float8", "int8dec", "int8dec_any", "int4inc", "numeric_inc", "int2_avg_accum", "int4_avg_accum",
    "int2_avg_accum_inv", "int4_avg_accum_inv", "int4_avg_combine", "int8_avg", "int2int4_sum",
    "range_intersect_agg_transfn", "multirange_intersect_agg_transfn", "nameconcatoid", "getpgusername",
    "getdatabaseencoding", "unicode_version", "icu_unicode_version", "casefold", "unicode_assigned", "to_ascii",
    "set_byte",
];

fn family(name: &str) -> Option<Family> {
    if let Some((_, own)) = RENAMED.iter().find(|(written, _)| *written == name) {
        return Some(Family::Renamed(own));
    }
    if TRANSITIONS.contains(&name) {
        return Some(Family::Transition);
    }
    let arity = builtin_functions_named(name).next()?.argument_types.len();
    Some(match arity {
        1 if name.ends_with("typmodin") => Family::TypeModifier,
        1 if name.ends_with("send") => Family::BinaryForm,
        1 if name.ends_with("_canonical") => Family::CanonicalRange,
        1 if name.starts_with("hash") || name.ends_with("_hash") => Family::Hash,
        2 if name.starts_with("hash") && name.ends_with("extended") || name.ends_with("_hash_extended") => {
            Family::SeededHash
        }
        2 if name.ends_with("larger") => Family::Larger,
        2 if name.ends_with("smaller") => Family::Smaller,
        2 if name.ends_with("_subdiff") => Family::RangeWidth,
        2 if name.ends_with("cmp") || name.contains("_cmp_") || name == "gin_compare_jsonb" => Family::Comparison,
        5 if name == "in_range" => Family::InRange,
        _ => return None,
    })
}

/// Whether `name` is one of these functions, in PostgreSQL's dialect.
pub(crate) fn is_function(name: &str) -> bool {
    (crate::constraints::current_dialect() == crate::Dialect::PostgreSql && family(name).is_some())
        || name == JSON_PRESENT_OBJECT
        || name == JSON_PRESENT_ARRAY
}

fn overload(name: &str, types: &[Option<SqlType>]) -> Option<&'static BuiltinFunction> {
    builtin_functions_named(name)
        .filter_map(|function| fit_types(&function.argument_types, types).map(|fit| (function, fit)))
        .min_by_key(|(_, fit)| Reverse(*fit))
        .map(|(function, _)| function)
}

/// The type the function answers with for arguments of these types.
pub(crate) fn result_type(name: &str, types: &[Option<SqlType>]) -> Option<SqlType> {
    if name == JSON_PRESENT_OBJECT || name == JSON_PRESENT_ARRAY {
        return Some(SqlType::Json);
    }
    family(name)?;
    let function = overload(name, types)?;
    match is_polymorphic(function.result_type) {
        true => types.iter().flatten().next().copied(),
        false => crate::server_functions::type_numbered(function.result_type),
    }
}

/// Runs the function `name`; `None` when no form of it takes so many arguments.
pub(crate) fn call(evaluator: &Evaluator<'_>, name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if name == JSON_PRESENT_OBJECT {
        let present: Vec<Value> = values.chunks(2).filter(|pair| pair.get(1).is_some_and(|value| !value.is_null())).flatten().cloned().collect();
        return crate::json_functions::function("json_build_object", &present);
    }
    if name == JSON_PRESENT_ARRAY {
        let present: Vec<Value> = values.iter().filter(|value| !value.is_null()).cloned().collect();
        return crate::json_functions::function("json_build_array", &present);
    }
    let family = family(name)?;
    let types: Vec<Option<SqlType>> = values.iter().map(Value::sql_type).collect();
    let function = overload(name, &types)?;
    if function.strict && values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    let arguments: SqlResult<Vec<Value>> = values
        .iter()
        .zip(&function.argument_types)
        .map(|(value, &oid)| if value.is_null() { Ok(Value::Null) } else { converted(value, oid) })
        .collect();
    Some(arguments.and_then(|arguments| run(evaluator, family, function, &arguments)))
}

fn run(evaluator: &Evaluator<'_>, family: Family, function: &BuiltinFunction, values: &[Value]) -> SqlResult<Value> {
    let name = function.name;
    match (family, values) {
        (Family::Comparison, [left, right]) => {
            order(evaluator, name, left, right).map(|order| Value::Integer(order as i32))
        }
        (Family::Larger | Family::Smaller, [left, right]) => {
            let wanted = if family == Family::Larger { Ordering::Greater } else { Ordering::Less };
            order(evaluator, name, left, right).map(|order| if order == wanted { left.clone() } else { right.clone() })
        }
        (Family::BinaryForm, [value]) => {
            let declared = function.argument_types.first().copied().unwrap_or(0);
            let oid = if is_polymorphic(declared) { value.sql_type().map_or(declared, type_oid) } else { declared };
            crate::pg_binary::encode_pg_binary(value, oid, crate::time_zones::TimeZone::UTC)
                .map(|bytes| bytes.map_or(Value::Null, Value::Bytea))
        }
        (Family::Hash, [value]) => {
            crate::hash_functions::of_value(value, None).map(|hash| Value::Integer(hash as u32 as i32))
        }
        (Family::SeededHash, [value, seed]) => {
            let seed = seed.as_integer().unwrap_or(0) as u64;
            crate::hash_functions::of_value(value, Some(seed)).map(|hash| Value::BigInt(hash as i64))
        }
        (Family::RangeWidth, [upper, lower]) => Ok(Value::Double(measured(upper) - measured(lower))),
        (Family::CanonicalRange, [range]) => Ok(range.clone()),
        (Family::InRange, [value, base, offset, before, less]) => {
            in_range(evaluator, [value, base, offset], is_true(before), is_true(less))
        }
        (Family::TypeModifier, [Value::Array(words)]) => type_modifier(name, words).map(Value::Integer),
        (Family::Transition, values) => transition(evaluator, name, values),
        (Family::Renamed(own), values) => renamed(evaluator, name, own, values),
        _ => Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name}() does not exist"))),
    }
}

fn is_true(value: &Value) -> bool {
    matches!(value, Value::Boolean(true))
}

fn renamed(evaluator: &Evaluator<'_>, name: &str, own: &str, values: &[Value]) -> SqlResult<Value> {
    if name == "notlike" {
        return by_symbol(evaluator, own, values).unwrap_or_else(|| Err(missing(own, values)));
    }
    if name == "json_object" {
        return json_object(values);
    }
    if name == "jsonb_object" {
        return json_object(values).and_then(|object| {
            crate::types::convert(object, SqlType::Jsonb, crate::types::Conversion::Explicit)
        });
    }
    let arguments: Vec<crate::ast::Expr> = values.iter().map(crate::operator_functions::constant).collect();
    let call = crate::ast::Expr {
        kind: crate::ast::ExprKind::Function {
            name: own.to_owned(),
            arguments,
        },
        position: 0,
    };
    evaluator.eval(&call, None)
}

fn order(evaluator: &Evaluator<'_>, name: &str, left: &Value, right: &Value) -> SqlResult<Ordering> {
    let bytewise = name.contains("_pattern_");
    let image = name == "btrecordimagecmp";
    if bytewise || image {
        let (less, same) = if image { ("*<", "*=") } else { ("~<~", "=") };
        if holds(evaluator, same, left, right)? {
            return Ok(Ordering::Equal);
        }
        return Ok(if holds(evaluator, less, left, right)? { Ordering::Less } else { Ordering::Greater });
    }
    if left.sql_type() == right.sql_type() {
        return Ok(compare_values(left, right));
    }
    if holds(evaluator, "=", left, right)? {
        return Ok(Ordering::Equal);
    }
    Ok(if holds(evaluator, "<", left, right)? { Ordering::Less } else { Ordering::Greater })
}

fn answer(evaluator: &Evaluator<'_>, symbol: &str, left: &Value, right: &Value) -> SqlResult<Value> {
    let operands = [left.clone(), right.clone()];
    by_symbol(evaluator, symbol, &operands).unwrap_or_else(|| Err(missing(symbol, &operands)))
}

fn holds(evaluator: &Evaluator<'_>, symbol: &str, left: &Value, right: &Value) -> SqlResult<bool> {
    answer(evaluator, symbol, left, right).map(|value| is_true(&value))
}

/// A range's end as the number its width is measured in: a day, a second or one.
fn measured(value: &Value) -> f64 {
    match value {
        Value::Date(days) => f64::from(*days),
        Value::Timestamp(micros) | Value::TimestampTz(micros) => *micros as f64 / 1.0e6,
        other => other.as_float().unwrap_or(0.0),
    }
}

fn in_range(evaluator: &Evaluator<'_>, [value, base, offset]: [&Value; 3], before: bool, less: bool) -> SqlResult<Value> {
    let negative = match offset {
        Value::Interval(interval) => compare_values(offset, &Value::Interval(crate::interval::Interval {
            months: 0,
            days: 0,
            micros: 0,
        })) == Ordering::Less || interval.months < 0 && interval.days == 0 && interval.micros == 0,
        other => other.as_float().is_some_and(|number| number < 0.0 || number.is_nan()),
    };
    if negative {
        return Err(SqlError::new(
            SqlState::INVALID_PRECEDING_OR_FOLLOWING_SIZE,
            "invalid preceding or following size in window function",
        ));
    }
    let edge = match answer(evaluator, if before { "-" } else { "+" }, base, offset) {
        Ok(edge) => edge,
        Err(error)
            if error.state() == SqlState::NUMERIC_VALUE_OUT_OF_RANGE
                || error.state() == SqlState::DATETIME_FIELD_OVERFLOW =>
        {
            return Ok(Value::Boolean(before != less));
        }
        Err(error) => return Err(error),
    };
    holds(evaluator, if less { "<=" } else { ">=" }, value, &edge).map(Value::Boolean)
}

fn refused(message: String) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

/// The number a type's modifiers are kept as in `atttypmod`.
fn type_modifier(name: &str, words: &ArrayValue) -> SqlResult<i32> {
    let numbers: Vec<i64> = words
        .items
        .iter()
        .map(|word| {
            word.to_text().and_then(|word| word.trim().parse().ok()).ok_or_else(|| refused("invalid type modifier".to_owned()))
        })
        .collect::<SqlResult<_>>()?;
    let length = |shown: &str| match numbers.as_slice() {
        [length] if (1..=10_485_760).contains(length) => Ok(*length),
        [length] if *length < 1 => Err(refused(format!("length for type {shown} must be at least 1"))),
        [_] => Err(refused(format!("length for type {shown} cannot exceed 10485760"))),
        _ => Err(refused("invalid type modifier".to_owned())),
    };
    let modifier = match (name, numbers.as_slice()) {
        ("bpchartypmodin", _) => length("char")? + HEADER_BYTES,
        ("varchartypmodin", _) => length("varchar")? + HEADER_BYTES,
        ("bittypmodin", _) => length("bit")?,
        ("varbittypmodin", _) => length("varbit")?,
        ("numerictypmodin", [precision, rest @ ..]) if rest.len() <= 1 => {
            let scale = rest.first().copied().unwrap_or(0);
            if !(1..=LARGEST_NUMERIC_PRECISION).contains(precision) {
                return Err(refused(format!("NUMERIC precision {precision} must be between 1 and 1000")));
            }
            if !(-LARGEST_NUMERIC_PRECISION..=LARGEST_NUMERIC_PRECISION).contains(&scale) {
                return Err(refused(format!("NUMERIC scale {scale} must be between -1000 and 1000")));
            }
            (precision << 16 | scale & 0x7FF) + HEADER_BYTES
        }
        ("intervaltypmodin", [fields]) => (fields & EVERY_INTERVAL_FIELD) << 16 | DEFAULT_PRECISION,
        ("intervaltypmodin", [fields, precision]) => {
            (fields & EVERY_INTERVAL_FIELD) << 16 | (*precision).min(LARGEST_TIME_PRECISION)
        }
        ("timetypmodin" | "timetztypmodin" | "timestamptypmodin" | "timestamptztypmodin", [precision]) if *precision >= 0 => {
            (*precision).min(LARGEST_TIME_PRECISION)
        }
        _ => return Err(refused("invalid type modifier".to_owned())),
    };
    i32::try_from(modifier).map_err(|_| refused("invalid type modifier".to_owned()))
}

fn doubles(state: &Value, name: &str, wanted: usize) -> SqlResult<Vec<f64>> {
    let numbers = match state {
        Value::Array(array) => array.items.iter().map(Value::as_float).collect::<Option<Vec<f64>>>(),
        _ => None,
    };
    numbers.filter(|numbers| numbers.len() == wanted).ok_or_else(|| {
        SqlError::new(SqlState::INTERNAL_ERROR, format!("{name}: expected {wanted}-element float8 array"))
    })
}

fn double_array(numbers: &[f64]) -> SqlResult<Value> {
    if numbers.iter().any(|number| number.is_infinite()) {
        return Err(SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
    }
    let items = numbers.iter().map(|number| Value::Double(*number)).collect();
    Ok(Value::Array(Box::new(ArrayValue::new(ArrayElement::Double, items))))
}

fn counted(state: &Value) -> SqlResult<(i64, i64)> {
    if let Value::Array(array) = state
        && let [count, sum] = array.items.as_slice()
        && let (Some(count), Some(sum)) = (count.as_integer(), sum.as_integer())
    {
        return Ok((count, sum));
    }
    Err(SqlError::new(SqlState::INTERNAL_ERROR, "expected 2-element int8 array"))
}

fn count_array(count: i64, sum: Option<i64>) -> SqlResult<Value> {
    let sum = sum.ok_or_else(bigint_overflow)?;
    Ok(Value::Array(Box::new(ArrayValue::new(ArrayElement::BigInt, vec![Value::BigInt(count), Value::BigInt(sum)]))))
}

fn bigint_overflow() -> SqlError {
    SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
}

/// Adds a value to a count, a sum and the sum of squares around the mean.
fn accumulated(state: &[f64], value: f64) -> Vec<f64> {
    let (count, sum, squares) = (state[0] + 1.0, state[1] + value, state[2]);
    let squares = if state[0] > 0.0 {
        let apart = value * count - sum;
        squares + apart * apart / (count * state[0])
    } else if value.is_finite() {
        squares
    } else {
        f64::NAN
    };
    vec![count, sum, squares]
}

fn combined(left: &[f64], right: &[f64]) -> Vec<f64> {
    if left[0] == 0.0 {
        return right.to_vec();
    }
    if right[0] == 0.0 {
        return left.to_vec();
    }
    let count = left[0] + right[0];
    let apart = left[1] / left[0] - right[1] / right[0];
    let weight = left[0] * right[0] / count;
    let mut whole = vec![count, left[1] + right[1], left[2] + right[2] + weight * apart * apart];
    if let ([_, _, _, ly, lyy, lxy], [_, _, _, ry, ryy, rxy]) = (left, right) {
        let apart_y = ly / left[0] - ry / right[0];
        whole.extend([ly + ry, lyy + ryy + weight * apart_y * apart_y, lxy + rxy + weight * apart * apart_y]);
    }
    whole
}

/// Adds a pair to the six running sums of a regression.
fn regressed(state: &[f64], y: f64, x: f64) -> Vec<f64> {
    let own = accumulated(&state[..3], x);
    let other = accumulated(&[state[0], state[3], state[4]], y);
    let products = if state[0] > 0.0 {
        state[5] + (x * own[0] - own[1]) * (y * own[0] - other[1]) / (own[0] * state[0])
    } else if x.is_finite() && y.is_finite() {
        state[5]
    } else {
        f64::NAN
    };
    vec![own[0], own[1], own[2], other[1], other[2], products]
}

fn spread(name: &str, state: &[f64]) -> Option<f64> {
    let [count, sum, squares] = state else {
        return None;
    };
    let sampled = name.ends_with("_samp");
    if *count < if sampled { 2.0 } else { 1.0 } {
        return None;
    }
    let variance = squares / if sampled { count - 1.0 } else { *count };
    Some(match name {
        "float8_avg" => sum / count,
        "float8_var_pop" | "float8_var_samp" => variance,
        _ => variance.sqrt(),
    })
}

fn regression(name: &str, state: &[f64]) -> Option<f64> {
    let [count, x, squares_x, y, squares_y, products] = state else {
        return None;
    };
    if *count < 1.0 || name == "float8_covar_samp" && *count < 2.0 {
        return None;
    }
    let sloped = *squares_x != 0.0;
    match name {
        "float8_regr_sxx" => Some(*squares_x),
        "float8_regr_syy" => Some(*squares_y),
        "float8_regr_sxy" => Some(*products),
        "float8_regr_avgx" => Some(x / count),
        "float8_regr_avgy" => Some(y / count),
        "float8_covar_pop" => Some(products / count),
        "float8_covar_samp" => Some(products / (count - 1.0)),
        "float8_corr" => (sloped && *squares_y != 0.0).then(|| (products / (squares_x * squares_y).sqrt()).clamp(-1.0, 1.0)),
        "float8_regr_r2" if sloped && *squares_y == 0.0 => Some(1.0),
        "float8_regr_r2" => sloped.then(|| products * products / (squares_x * squares_y)),
        "float8_regr_slope" => sloped.then(|| products / squares_x),
        "float8_regr_intercept" => sloped.then(|| (y - x * products / squares_x) / count),
        _ => None,
    }
}

fn numeric_sum(state: &Value, value: &Value) -> SqlResult<Value> {
    let added = Numeric::from_i64(value.as_integer().unwrap_or(0));
    match state {
        Value::Numeric(sum) => sum.add(&added).map(Value::Numeric),
        _ => Ok(Value::Numeric(added)),
    }
}

fn transition(evaluator: &Evaluator<'_>, name: &str, values: &[Value]) -> SqlResult<Value> {
    let integer = |at: usize| values.get(at).and_then(Value::as_integer);
    let float = |at: usize| values.get(at).and_then(Value::as_float).unwrap_or(0.0);
    let big = |sum: Option<i64>| sum.map(Value::BigInt).ok_or_else(bigint_overflow);
    let shown = |found: Option<f64>| found.map_or(Value::Null, Value::Double);
    match (name, values) {
        ("any_value_transfn", [state, ..]) => Ok(state.clone()),
        ("array_larger" | "array_smaller", [left, right]) => {
            let wanted = if name == "array_larger" { Ordering::Greater } else { Ordering::Less };
            Ok(if compare_values(left, right) == wanted { left.clone() } else { right.clone() })
        }
        ("float4_accum" | "float8_accum", [state, _]) => double_array(&accumulated(&doubles(state, name, 3)?, float(1))),
        ("float8_combine", [left, right]) => {
            double_array(&combined(&doubles(left, name, 3)?, &doubles(right, name, 3)?))
        }
        ("float8_regr_combine", [left, right]) => {
            double_array(&combined(&doubles(left, name, 6)?, &doubles(right, name, 6)?))
        }
        ("float8_regr_accum", [state, _, _]) => double_array(&regressed(&doubles(state, name, 6)?, float(1), float(2))),
        ("float8_avg" | "float8_var_pop" | "float8_var_samp" | "float8_stddev_pop" | "float8_stddev_samp", [state]) => {
            Ok(shown(spread(name, &doubles(state, name, 3)?)))
        }
        (_, [state]) if name.starts_with("float8_regr_") || name.starts_with("float8_co") => {
            Ok(shown(regression(name, &doubles(state, name, 6)?)))
        }
        ("int2_sum" | "int4_sum" | "int8_sum", [state, Value::Null]) => Ok(state.clone()),
        ("int2_sum" | "int4_sum", [_, _]) => big(integer(0).unwrap_or(0).checked_add(integer(1).unwrap_or(0))),
        ("int8_sum", [state, value]) => numeric_sum(state, value),
        ("int8inc" | "int8inc_any" | "int8inc_float8_float8", _) => big(integer(0).unwrap_or(0).checked_add(1)),
        ("int8dec" | "int8dec_any", _) => big(integer(0).unwrap_or(0).checked_sub(1)),
        ("int4inc", _) => crate::types::integer_value(integer(0).unwrap_or(0) + 1, SqlType::Integer),
        ("numeric_inc", [state]) => numeric_sum(state, &Value::Integer(1)),
        ("int2_avg_accum" | "int4_avg_accum", [state, _]) => {
            let (count, sum) = counted(state)?;
            count_array(count.saturating_add(1), sum.checked_add(integer(1).unwrap_or(0)))
        }
        ("int2_avg_accum_inv" | "int4_avg_accum_inv", [state, _]) => {
            let (count, sum) = counted(state)?;
            count_array(count.saturating_sub(1), sum.checked_sub(integer(1).unwrap_or(0)))
        }
        ("int4_avg_combine", [left, right]) => {
            let ((count, sum), (more, added)) = (counted(left)?, counted(right)?);
            count_array(count.saturating_add(more), sum.checked_add(added))
        }
        ("int8_avg" | "int2int4_sum", [state]) => match counted(state)? {
            (0, _) => Ok(Value::Null),
            (count, sum) if name == "int8_avg" => {
                Numeric::from_i64(sum).divide(&Numeric::from_i64(count)).map(Value::Numeric)
            }
            (_, sum) => Ok(Value::BigInt(sum)),
        },
        ("range_intersect_agg_transfn" | "multirange_intersect_agg_transfn", [left, right]) => {
            answer(evaluator, "*", left, right)
        }
        _ => text_function(name, values),
    }
}

fn text_function(name: &str, values: &[Value]) -> SqlResult<Value> {
    let text = |at: usize| values.get(at).and_then(Value::to_text).unwrap_or_default();
    Ok(match (name, values) {
        ("nameconcatoid", [_, _]) => {
            const LONGEST_NAME: usize = 63;
            let number = format!("_{}", text(1));
            let mut start = text(0);
            while start.len() + number.len() > LONGEST_NAME {
                start.pop();
            }
            Value::Text(start + &number)
        }
        ("getpgusername", []) => Value::Text(crate::pg_catalog::session_user().unwrap_or_default()),
        ("getdatabaseencoding", []) => Value::Text("UTF8".to_owned()),
        ("unicode_version", []) => {
            let (major, minor, _) = char::UNICODE_VERSION;
            Value::Text(format!("{major}.{minor}"))
        }
        ("icu_unicode_version", []) => Value::Null,
        ("casefold", [_]) => Value::Text(case_folded(&text(0))),
        ("unicode_assigned", [_]) => Value::Boolean(text(0).chars().all(is_assigned)),
        ("to_ascii", [_, encoding @ ..]) => {
            if let Some(encoding) = encoding.first() {
                let encoding = encoding.to_text().unwrap_or_default();
                let known = crate::encoding_functions::number_of(&encoding) >= 0 || encoding.parse::<u8>().is_ok();
                if !known {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("{encoding} is not a valid encoding name"),
                    ));
                }
            }
            let plain = match crate::unaccent::function("unaccent", &[Value::Text(text(0))]) {
                Some(plain) => plain?.to_text().unwrap_or_default(),
                None => text(0),
            };
            Value::Text(plain.chars().map(|character| if character.is_ascii() { character } else { ' ' }).collect())
        }
        ("set_byte", [Value::Bytea(bytes), at, byte]) => {
            let (at, byte) = (at.as_integer().unwrap_or(-1), byte.as_integer().unwrap_or(0));
            let mut bytes = bytes.clone();
            let last = bytes.len() as i64 - 1;
            let Some(place) = usize::try_from(at).ok().and_then(|at| bytes.get_mut(at)) else {
                return Err(SqlError::new(
                    SqlState::ARRAY_SUBSCRIPT_ERROR,
                    format!("index {at} out of valid range, 0..{last}"),
                ));
            };
            *place = byte as u8;
            Value::Bytea(bytes)
        }
        _ => return Err(SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name}() does not exist"))),
    })
}

/// Whether Unicode has given the character a meaning: private use and invisible characters
/// count, and an unassigned one is written as an escape by the standard library.
fn is_assigned(character: char) -> bool {
    const INVISIBLE: [std::ops::RangeInclusive<char>; 18] = [
        '\u{e000}'..='\u{f8ff}',
        '\u{f0000}'..='\u{ffffd}',
        '\u{100000}'..='\u{10fffd}',
        '\u{600}'..='\u{605}',
        '\u{890}'..='\u{891}',
        '\u{200b}'..='\u{200f}',
        '\u{202a}'..='\u{202e}',
        '\u{2060}'..='\u{2064}',
        '\u{2066}'..='\u{206f}',
        '\u{fff9}'..='\u{fffb}',
        '\u{13430}'..='\u{1343f}',
        '\u{1bca0}'..='\u{1bca3}',
        '\u{1d173}'..='\u{1d17a}',
        '\u{e0020}'..='\u{e007f}',
        '\u{e0001}'..='\u{e0001}',
        '\u{110bd}'..='\u{110bd}',
        '\u{110cd}'..='\u{110cd}',
        '\u{2028}'..='\u{2029}',
    ];
    const ALONE: [char; 9] = ['\u{ad}', '\u{61c}', '\u{6dd}', '\u{70f}', '\u{8e2}', '\u{180e}', '\u{feff}', '\u{a0}', '\u{3000}'];
    character.is_control()
        || character.is_whitespace()
        || ALONE.contains(&character)
        || INVISIBLE.iter().any(|range| range.contains(&character))
        || !format!("a{character}").escape_debug().to_string().contains("\\u{")
}

/// A text with the differences of case taken out, as Unicode's full case folding does for the
/// letters it maps differently from lower case.
fn case_folded(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            'ß' | 'ẞ' => folded.push_str("ss"),
            'ς' => folded.push('σ'),
            'ſ' => folded.push('s'),
            '\u{345}' | '\u{1fbe}' => folded.push('ι'),
            'µ' => folded.push('μ'),
            'ŉ' => folded.push_str("ʼn"),
            'ﬀ' => folded.push_str("ff"),
            'ﬁ' => folded.push_str("fi"),
            'ﬂ' => folded.push_str("fl"),
            'ﬃ' => folded.push_str("ffi"),
            'ﬄ' => folded.push_str("ffl"),
            'ﬅ' | 'ﬆ' => folded.push_str("st"),
            'Ꭰ'..='Ᏽ' => folded.push(character),
            'ꭰ'..='ꮿ' | 'ᏸ'..='ᏽ' => folded.extend(character.to_uppercase()),
            other => folded.extend(other.to_lowercase()),
        }
    }
    folded
}

/// `json_object(text[])` and `json_object(names, values)`: an object of texts.
pub(crate) fn json_object(values: &[Value]) -> SqlResult<Value> {
    let texts = |value: &Value| -> SqlResult<(Vec<Option<String>>, Option<usize>)> {
        let Value::Array(array) = value else {
            let array = SqlType::Array(ArrayElement::Text);
            let read = crate::types::convert(value.clone(), array, crate::types::Conversion::Explicit)?;
            return match read {
                Value::Array(array) => Ok((array.items.iter().map(Value::to_text).collect(), None)),
                _ => Err(refused("json_object takes arrays of text".to_owned())),
            };
        };
        let across = match array.items.first() {
            Some(Value::Array(row)) => Some(row.items.len()),
            _ => None,
        };
        Ok((crate::array_dimensions::leaves(array).into_iter().map(Value::to_text).collect(), across))
    };
    let mismatched = |message: &str| SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, message);
    let pairs: Vec<(Option<String>, Option<String>)> = match values {
        [both] => {
            let (both, across) = texts(both)?;
            if across.is_some_and(|across| across != 2) {
                return Err(mismatched("array must have two columns"));
            }
            if both.len() % 2 != 0 {
                return Err(mismatched("array must have even number of elements"));
            }
            both.chunks(2).map(|pair| (pair[0].clone(), pair[1].clone())).collect()
        }
        [names, texts_of] => {
            let ((names, _), (texts_of, _)) = (texts(names)?, texts(texts_of)?);
            if names.len() != texts_of.len() {
                return Err(mismatched("mismatched array dimensions"));
            }
            names.into_iter().zip(texts_of).collect()
        }
        _ => return Err(refused("json_object takes one or two arrays".to_owned())),
    };
    let mut arguments = Vec::with_capacity(pairs.len() * 2);
    for (name, text) in pairs {
        let name = name.ok_or_else(|| {
            SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "null value not allowed for object key")
        })?;
        arguments.extend([Value::Text(name), text.map_or(Value::Null, Value::Text)]);
    }
    crate::json_functions::function("json_build_object", &arguments)
        .unwrap_or_else(|| Err(refused("json_object takes one or two arrays".to_owned())))
}

/// The type that `text` names, with its modifier.
pub(crate) fn written_type(text: &str) -> SqlResult<SqlType> {
    let tokens = crate::lexer::tokenize(text)?;
    let mut parser = crate::parser::Parser::new(text, &tokens);
    let sql_type = parser.sql_type()?;
    if parser.at_end() {
        return Ok(sql_type);
    }
    Err(SqlError::new(SqlState::SYNTAX_ERROR, format!("invalid type name \"{text}\"")))
}

/// Why `text` is not a value of the type `type_name`, if it is not one.
fn input_error(text: &Value, type_name: &Value) -> SqlResult<Option<SqlError>> {
    let sql_type = written_type(&type_name.to_text().unwrap_or_default())?;
    let read = crate::types::parse_input(&text.to_text().unwrap_or_default(), sql_type)
        .and_then(|value| crate::types::convert(value, sql_type, crate::types::Conversion::Assignment));
    match read {
        Ok(_) => Ok(None),
        Err(error) if ["22", "23"].iter().any(|class| error.state().code().starts_with(class)) => Ok(Some(error)),
        Err(error) => Err(error),
    }
}

/// `pg_input_is_valid`.
pub(crate) fn input_function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    match (name, values) {
        ("pg_input_is_valid", [text, type_name]) => {
            Some(input_error(text, type_name).map(|error| Value::Boolean(error.is_none())))
        }
        _ => None,
    }
}

/// The row of `pg_input_error_info`.
pub(crate) fn input_rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let ("pg_input_error_info", [text, type_name]) = (name, values) else {
        return None;
    };
    let shown = |text: Option<&str>| text.map_or(Value::Null, |text| Value::Text(text.to_owned()));
    Some(input_error(text, type_name).map(|error| {
        vec![match &error {
            Some(error) => vec![
                shown(Some(error.message())),
                shown(error.detail()),
                shown(error.hint()),
                shown(Some(error.state().code())),
            ],
            None => vec![Value::Null; 4],
        }]
    }))
}

#[cfg(test)]
mod tests {
    use crate::memory_store::MemoryStore;
    use crate::server_view_tests::{one, rows, run, state};
    use crate::session::Session;

    #[test]
    fn support_functions_compare_hash_and_send() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        for (call, answer) in [
            ("btint4cmp(1, 2)", "-1"),
            ("btint48cmp(5::int4, 5::int8)", "0"),
            ("numeric_cmp(2.5, 1)", "1"),
            ("date_cmp_timestamp('2024-01-01', '2023-12-31')", "1"),
            ("bttext_pattern_cmp('a', 'B')", "1"),
            ("int4larger(3, 9)", "9"),
            ("text_smaller('b', 'a')", "a"),
            ("hashint4(1)", "-1905060026"),
            ("hashint8extended(1, 0) = hashint4extended(1, 0)", "t"),
            ("encode(int4send(258), 'hex')", "00000102"),
            ("encode(textsend('egg'), 'escape')", "egg"),
            ("numerictypmodin('{10,2}')", "655366"),
            ("varchartypmodin('{20}')", "24"),
            ("daterange_subdiff('2024-01-11', '2024-01-01')", "10"),
            ("in_range(5, 3, 2, false, true)", "t"),
            ("in_range(5, 2147483647, 2, false, true)", "t"),
            ("dexp(0)", "1"),
            ("textlen('eggs')", "4"),
            ("notlike('egg', 'db%')", "t"),
            ("encode(set_byte('\\x0102'::bytea, 1, 255), 'hex')", "01ff"),
            ("casefold('STRAßE')", "strasse"),
            ("getdatabaseencoding()", "UTF8"),
        ] {
            assert_eq!(one(&mut session, &format!("SELECT {call}")), answer, "{call}");
        }
        assert_eq!(state(&mut session, "SELECT in_range(5, 3, -2, false, true)"), "22013");
        assert_eq!(state(&mut session, "SELECT numerictypmodin('{0}')"), "22023");
        assert_eq!(state(&mut session, "SELECT set_byte('\\x01'::bytea, 4, 0)"), "2202E");
    }

    #[test]
    fn a_users_aggregate_runs_on_the_built_in_transition_functions() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        run(
            &mut session,
            &[
                "CREATE AGGREGATE egg_mean(int4) (sfunc = int4_avg_accum, stype = int8[], initcond = '{0,0}', finalfunc = int8_avg)",
                "CREATE AGGREGATE egg_spread(float8) (sfunc = float8_accum, stype = float8[], initcond = '{0,0,0}', finalfunc = float8_var_samp)",
                "CREATE AGGREGATE egg_sum(int4) (sfunc = int4_sum, stype = int8)",
                "CREATE TABLE eggs (size int4, weight float8)",
                "INSERT INTO eggs VALUES (1, 2), (2, 4), (6, 9)",
            ],
        );
        assert_eq!(one(&mut session, "SELECT egg_mean(size)::float8 FROM eggs"), "3");
        assert_eq!(one(&mut session, "SELECT egg_spread(weight) = var_samp(weight) FROM eggs"), "t");
        assert_eq!(one(&mut session, "SELECT egg_sum(size) FROM eggs"), "9");
    }

    #[test]
    fn json_objects_are_built_from_arrays_and_by_the_standard_constructors() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        for (sql, answer) in [
            ("SELECT json_object('{a,1,b,NULL}')", "{\"a\" : \"1\", \"b\" : null}"),
            ("SELECT jsonb_object('{b,a}', '{1,2}')", "{\"a\": \"2\", \"b\": \"1\"}"),
            ("SELECT JSON_OBJECT('a': 1, 'b' VALUE NULL)", "{\"a\" : 1, \"b\" : null}"),
            ("SELECT JSON_OBJECT('a': 1, 'b': NULL ABSENT ON NULL)", "{\"a\" : 1}"),
            ("SELECT JSON_ARRAY(1, NULL, 'x')", "[1, \"x\"]"),
            ("SELECT JSON_ARRAY(1, NULL NULL ON NULL RETURNING jsonb)", "[1, null]"),
            ("SELECT JSON_ARRAY(SELECT n FROM generate_series(1, 3) AS n)", "[1, 2, 3]"),
            ("SELECT json_agg_strict(n) FROM (VALUES (1), (NULL), (3)) AS v(n)", "[1, 3]"),
            ("SELECT JSON_ARRAYAGG(n ORDER BY n DESC NULL ON NULL) FROM (VALUES (1), (3)) AS v(n)", "[3, 1]"),
            ("SELECT json_object_agg_strict(k, v) FROM (VALUES ('a', 1), ('b', NULL)) AS t(k, v)", "{ \"a\" : 1 }"),
        ] {
            assert_eq!(rows(&mut session, sql), [answer], "{sql}");
        }
        for sql in [
            "SELECT json_object_agg_unique(k, 1) FROM (VALUES ('a'), ('a')) AS t(k)",
            "SELECT JSON_OBJECT('a': 1, 'a': 2 WITH UNIQUE KEYS)",
            "SELECT JSON_OBJECTAGG(k: 1 WITH UNIQUE KEYS) FROM (VALUES ('a'), ('a')) AS t(k)",
        ] {
            assert_eq!(state(&mut session, sql), "22030", "{sql}");
        }
        assert_eq!(state(&mut session, "SELECT json_object('{a,1,b}')"), "2202E");
    }
}
