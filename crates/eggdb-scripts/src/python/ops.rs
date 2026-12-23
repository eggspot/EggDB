//! Python's operators, attributes, items and comparisons.

use super::methods;
use super::{class_chain_get, class_of, is_exception_class};
use crate::decimal::Decimal;
use crate::machine::tree::{Binary, Unary};
use crate::machine::{Arguments, Done, Iteration, Key, Machine, Object, Ref, Table, Value};
use crate::text::number_text;
use std::cmp::Ordering;
use std::rc::Rc;

const MOST_NESTING: usize = 50;
const TOO_BIG: &str = "the integer has more digits than EggDB's Python keeps (38)";

/// The value of a special method such as `__len__` of an object a class made.
pub(super) fn special(machine: &Machine<'_>, value: &Value, name: &str) -> Option<Value> {
    let Some(Object::Instance(instance)) = machine.object(value) else {
        return None;
    };
    class_chain_get(machine, instance.parent?, name).map(|(function, _)| function)
}

/// Calls a special method when the object has it.
pub(super) fn call_special(machine: &mut Machine<'_>, value: &Value, name: &str, arguments: Vec<Value>) -> Done<Option<Value>> {
    match special(machine, value, name) {
        Some(function) => machine.call(&function, value.clone(), Arguments::of(arguments)).map(Some),
        None => Ok(None),
    }
}

/// The values of an instance of a named tuple.
pub(super) fn named_tuple(machine: &Machine<'_>, value: &Value) -> Option<Vec<Value>> {
    let Some(Object::Instance(instance)) = machine.object(value) else {
        return None;
    };
    let names = class_chain_get(machine, instance.parent?, "_fields")?.0;
    let Some(Object::Tuple(names)) = machine.object(&names) else {
        return None;
    };
    Some(names.iter().map(|name| instance.fields.named(name.as_text().unwrap_or_default()).cloned().unwrap_or(Value::Null)).collect())
}

pub(crate) fn is_true(machine: &mut Machine<'_>, value: &Value) -> Done<bool> {
    let known = match machine.object(value) {
        Some(Object::List(values) | Object::Tuple(values)) => !values.is_empty(),
        Some(Object::Map(table) | Object::Set(table)) => table.len() > 0,
        Some(Object::Bytes(bytes)) => !bytes.is_empty(),
        Some(Object::Range { start, end, step }) => range_length(*start, *end, *step) > 0,
        Some(Object::Instance(_)) => {
            if let Some(answer) = call_special(machine, value, "__bool__", Vec::new())? {
                return Ok(matches!(answer, Value::Boolean(true)));
            }
            if let Some(length) = call_special(machine, value, "__len__", Vec::new())? {
                return Ok(!matches!(length, Value::Integer(0)));
            }
            named_tuple(machine, value).is_none_or(|values| !values.is_empty())
        }
        _ => true,
    };
    Ok(known)
}

pub(super) fn range_length(start: i128, end: i128, step: i128) -> i128 {
    let distance = if step > 0 { end.saturating_sub(start) } else { start.saturating_sub(end) };
    if distance <= 0 || step == 0 { 0 } else { (distance - 1) / step.saturating_abs() + 1 }
}

/// A number as one of Python's: a Boolean counts as an integer.
pub(super) fn plain_number(value: &Value) -> Option<Value> {
    match value {
        Value::Boolean(value) => Some(Value::Integer(i128::from(*value))),
        Value::Integer(_) | Value::Float(_) | Value::Decimal(_) => Some(value.clone()),
        _ => None,
    }
}

pub(super) fn as_float(value: &Value) -> Option<f64> {
    match value {
        Value::Boolean(value) => Some(f64::from(u8::from(*value))),
        Value::Integer(value) => Some(*value as f64),
        Value::Float(value) => Some(*value),
        Value::Decimal(value) => Some(value.number()),
        _ => None,
    }
}

pub(super) fn as_integer(value: &Value) -> Option<i128> {
    match value {
        Value::Boolean(value) => Some(i128::from(*value)),
        Value::Integer(value) => Some(*value),
        _ => None,
    }
}

fn floor_divide(left: i128, right: i128) -> Option<i128> {
    let quotient = left.checked_div(right)?;
    let leaves = left % right != 0 && (left < 0) != (right < 0);
    Some(if leaves { quotient - 1 } else { quotient })
}

fn modulo(left: i128, right: i128) -> Option<i128> {
    let remainder = left.checked_rem(right)?;
    Some(if remainder != 0 && (remainder < 0) != (right < 0) { remainder + right } else { remainder })
}

fn float_modulo(left: f64, right: f64) -> f64 {
    let remainder = left % right;
    if remainder != 0.0 && (remainder < 0.0) != (right < 0.0) { remainder + right } else { remainder }
}

fn symbol(op: Binary) -> &'static str {
    match op {
        Binary::Add => "+",
        Binary::Subtract => "-",
        Binary::Multiply => "*",
        Binary::Divide => "/",
        Binary::FloorDivide => "//",
        Binary::Remainder => "%",
        Binary::Power => "** or pow()",
        Binary::MatrixMultiply => "@",
        Binary::BitAnd => "&",
        Binary::BitOr => "|",
        Binary::BitXor => "^",
        Binary::ShiftLeft => "<<",
        Binary::ShiftRight | Binary::ShiftRightUnsigned => ">>",
        Binary::Less => "<",
        Binary::LessOrEqual => "<=",
        Binary::Greater => ">",
        Binary::GreaterOrEqual => ">=",
        _ => "==",
    }
}

fn special_names(op: Binary) -> Option<(&'static str, &'static str)> {
    Some(match op {
        Binary::Add => ("__add__", "__radd__"),
        Binary::Subtract => ("__sub__", "__rsub__"),
        Binary::Multiply => ("__mul__", "__rmul__"),
        Binary::Divide => ("__truediv__", "__rtruediv__"),
        Binary::FloorDivide => ("__floordiv__", "__rfloordiv__"),
        Binary::Remainder => ("__mod__", "__rmod__"),
        Binary::Power => ("__pow__", "__rpow__"),
        Binary::MatrixMultiply => ("__matmul__", "__rmatmul__"),
        Binary::BitAnd => ("__and__", "__rand__"),
        Binary::BitOr => ("__or__", "__ror__"),
        Binary::BitXor => ("__xor__", "__rxor__"),
        Binary::ShiftLeft => ("__lshift__", "__rlshift__"),
        Binary::ShiftRight => ("__rshift__", "__rrshift__"),
        Binary::Less => ("__lt__", "__gt__"),
        Binary::LessOrEqual => ("__le__", "__ge__"),
        Binary::Greater => ("__gt__", "__lt__"),
        Binary::GreaterOrEqual => ("__ge__", "__le__"),
        _ => return None,
    })
}

fn integers(machine: &mut Machine<'_>, op: Binary, left: i128, right: i128) -> Done<Option<Value>> {
    let result = match op {
        Binary::Add => left.checked_add(right),
        Binary::Subtract => left.checked_sub(right),
        Binary::Multiply => left.checked_mul(right),
        Binary::Divide => {
            if right == 0 {
                return Err(machine.raise("ZeroDivisionError", "division by zero"));
            }
            return Ok(Some(Value::Float(left as f64 / right as f64)));
        }
        Binary::FloorDivide | Binary::Remainder if right == 0 => {
            return Err(machine.raise("ZeroDivisionError", "integer division or modulo by zero"));
        }
        Binary::FloorDivide => floor_divide(left, right),
        Binary::Remainder => modulo(left, right),
        Binary::Power if right < 0 => {
            if left == 0 {
                return Err(machine.raise("ZeroDivisionError", "0.0 cannot be raised to a negative power"));
            }
            return Ok(Some(Value::Float((left as f64).powf(right as f64))));
        }
        Binary::Power => match left {
            0 | 1 => Some(if right == 0 { 1 } else { left }),
            -1 => Some(if right % 2 == 0 { 1 } else { -1 }),
            _ => u32::try_from(right).ok().and_then(|exponent| left.checked_pow(exponent)),
        },
        Binary::BitAnd => Some(left & right),
        Binary::BitOr => Some(left | right),
        Binary::BitXor => Some(left ^ right),
        Binary::ShiftLeft | Binary::ShiftRight if right < 0 => return Err(machine.raise("ValueError", "negative shift count")),
        Binary::ShiftLeft => match u32::try_from(right).ok().filter(|by| *by < 127) {
            _ if left == 0 => Some(0),
            Some(by) => left.checked_mul(1i128 << by),
            None => None,
        },
        Binary::ShiftRight => Some(left >> right.min(127)),
        _ => return Ok(None),
    };
    match result {
        Some(value) => Ok(Some(Value::Integer(value))),
        None => Err(machine.raise("OverflowError", TOO_BIG)),
    }
}

fn floats(machine: &mut Machine<'_>, op: Binary, left: f64, right: f64) -> Done<Option<Value>> {
    let value = match op {
        Binary::Add => left + right,
        Binary::Subtract => left - right,
        Binary::Multiply => left * right,
        Binary::Divide | Binary::FloorDivide | Binary::Remainder if right == 0.0 => {
            let message = if op == Binary::Divide { "float division by zero" } else { "float floor division by zero" };
            return Err(machine.raise("ZeroDivisionError", message));
        }
        Binary::Divide => left / right,
        Binary::FloorDivide => (left / right).floor(),
        Binary::Remainder => float_modulo(left, right),
        Binary::Power if left == 0.0 && right < 0.0 => {
            return Err(machine.raise("ZeroDivisionError", "0.0 cannot be raised to a negative power"));
        }
        Binary::Power => {
            let value = left.powf(right);
            if value.is_infinite() && left.is_finite() && right.is_finite() {
                return Err(machine.raise("OverflowError", "(34, 'Numerical result out of range')"));
            }
            value
        }
        _ => return Ok(None),
    };
    Ok(Some(Value::Float(value)))
}

fn decimals(machine: &mut Machine<'_>, op: Binary, left: Decimal, right: Decimal) -> Done<Option<Value>> {
    let value = match op {
        Binary::Add => left.add(right),
        Binary::Subtract => left.subtract(right),
        Binary::Multiply => left.multiply(right),
        Binary::Divide | Binary::FloorDivide | Binary::Remainder if right.coefficient == 0 => {
            return Err(machine.raise("DivisionByZero", "[<class 'decimal.DivisionByZero'>]"));
        }
        Binary::Divide => left.divide(right),
        Binary::FloorDivide => left.divide(right).map(|quotient| Decimal::from_integer(quotient.whole())),
        Binary::Remainder => left.remainder(right),
        Binary::Power if right.scale == 0 => {
            let mut result = Some(Decimal::from_integer(1));
            for _ in 0..right.coefficient.unsigned_abs().min(200) {
                result = result.and_then(|result| result.multiply(left));
            }
            if right.coefficient < 0 { result.and_then(|result| Decimal::from_integer(1).divide(result)) } else { result }
        }
        Binary::Power => Decimal::parse(&format!("{}", left.number().powf(right.number()))),
        _ => return Ok(None),
    };
    match value {
        Some(value) => Ok(Some(Value::Decimal(value))),
        None => Err(machine.raise("Overflow", "the decimal has more digits than EggDB's Python keeps (38)")),
    }
}

fn arithmetic(machine: &mut Machine<'_>, op: Binary, left: &Value, right: &Value) -> Done<Option<Value>> {
    if let (Value::Boolean(left), Value::Boolean(right)) = (left, right) {
        match op {
            Binary::BitAnd => return Ok(Some(Value::Boolean(left & right))),
            Binary::BitOr => return Ok(Some(Value::Boolean(left | right))),
            Binary::BitXor => return Ok(Some(Value::Boolean(left ^ right))),
            _ => {}
        }
    }
    let (Some(left), Some(right)) = (plain_number(left), plain_number(right)) else {
        return Ok(None);
    };
    match (&left, &right) {
        (Value::Integer(left), Value::Integer(right)) => integers(machine, op, *left, *right),
        (Value::Decimal(left), Value::Decimal(right)) => decimals(machine, op, *left, *right),
        (Value::Decimal(left), Value::Integer(right)) => decimals(machine, op, *left, Decimal::from_integer(*right)),
        (Value::Integer(left), Value::Decimal(right)) => decimals(machine, op, Decimal::from_integer(*left), *right),
        (Value::Decimal(_), _) | (_, Value::Decimal(_)) => Ok(None),
        _ => match (as_float(&left), as_float(&right)) {
            (Some(left), Some(right)) => floats(machine, op, left, right),
            _ => Ok(None),
        },
    }
}

fn repeated<T: Clone>(machine: &mut Machine<'_>, values: &[T], times: i128, bytes: usize) -> Done<Vec<T>> {
    let times = usize::try_from(times.max(0)).unwrap_or(usize::MAX);
    machine.check_text_bytes(values.len().saturating_mul(times).saturating_mul(bytes))?;
    Ok(values.repeat(times))
}

fn sequences(machine: &mut Machine<'_>, op: Binary, left: &Value, right: &Value, in_place: bool) -> Done<Option<Value>> {
    if op == Binary::Multiply {
        let (sequence, times) = match (as_integer(left), as_integer(right)) {
            (Some(times), None) => (right, times),
            (None, Some(times)) => (left, times),
            _ => return Ok(None),
        };
        return Ok(Some(match (sequence, machine.object(sequence)) {
            (Value::Text(text), _) => {
                let bytes = repeated(machine, text.as_bytes(), times, 1)?;
                machine.text(String::from_utf8(bytes).unwrap_or_default())?
            }
            (_, Some(Object::List(values))) => {
                let values = values.clone();
                let values = repeated(machine, &values, times, size_of::<Value>())?;
                machine.list(values)?
            }
            (_, Some(Object::Tuple(values))) => {
                let values = values.clone();
                let values = repeated(machine, &values, times, size_of::<Value>())?;
                machine.tuple(values)?
            }
            (_, Some(Object::Bytes(bytes))) => {
                let bytes = bytes.clone();
                let bytes = repeated(machine, &bytes, times, 1)?;
                machine.add(Object::Bytes(bytes))?
            }
            _ => return Ok(None),
        }));
    }
    if op == Binary::Remainder {
        return match (left, machine.object(left)) {
            (Value::Text(text), _) => {
                let text = super::formats::percent(machine, text, right)?;
                machine.text(text).map(Some)
            }
            _ => Ok(None),
        };
    }
    if op == Binary::Add {
        if let (Value::Text(left), Value::Text(right)) = (left, right) {
            machine.check_text_bytes(left.len() + right.len())?;
            return machine.text(format!("{left}{right}")).map(Some);
        }
        if in_place && matches!(machine.object(left), Some(Object::List(_))) {
            let more = machine.values(right)?;
            machine.charge(more.len() * size_of::<Value>())?;
            if let Some(Object::List(values)) = machine.object_mut(left) {
                values.extend(more);
            }
            return Ok(Some(left.clone()));
        }
        let whole = match (machine.object(left), machine.object(right)) {
            (Some(Object::List(left)), Some(Object::List(right))) => Object::List([left.as_slice(), right].concat()),
            (Some(Object::Tuple(left)), Some(Object::Tuple(right))) => Object::Tuple([left.as_slice(), right].concat()),
            (Some(Object::Bytes(left)), Some(Object::Bytes(right))) => Object::Bytes([left.as_slice(), right].concat()),
            _ => return Ok(None),
        };
        return machine.add(whole).map(Some);
    }
    let whole = match (machine.object(left), machine.object(right)) {
        (Some(Object::Set(first)), Some(Object::Set(second))) => match op {
            Binary::BitOr => Object::Set(methods::union(first, second)),
            Binary::BitAnd => Object::Set(methods::chosen(first, |key| second.has(key))),
            Binary::Subtract => Object::Set(methods::chosen(first, |key| !second.has(key))),
            Binary::BitXor => Object::Set(methods::union(&methods::chosen(first, |key| !second.has(key)), &methods::chosen(second, |key| !first.has(key)))),
            _ => return Ok(None),
        },
        (Some(Object::Map(first)), Some(Object::Map(second))) if op == Binary::BitOr => {
            let mut whole = first.clone();
            for (key, shown, value) in second.iter() {
                whole.insert(key.clone(), shown.clone(), value.clone());
            }
            Object::Map(whole)
        }
        _ => return Ok(None),
    };
    if in_place {
        if let Some(target) = machine.object_mut(left) {
            *target = whole;
        }
        return Ok(Some(left.clone()));
    }
    machine.add(whole).map(Some)
}

pub(crate) fn binary(machine: &mut Machine<'_>, op: Binary, left: Value, right: Value, in_place: bool) -> Done<Value> {
    match op {
        Binary::Equal | Binary::StrictEqual => return equal(machine, &left, &right, 0).map(Value::Boolean),
        Binary::NotEqual | Binary::StrictNotEqual => return equal(machine, &left, &right, 0).map(|same| Value::Boolean(!same)),
        Binary::Is => return Ok(Value::Boolean(left.is_same(&right))),
        Binary::IsNot => return Ok(Value::Boolean(!left.is_same(&right))),
        Binary::In => return contains(machine, &right, &left).map(Value::Boolean),
        Binary::NotIn => return contains(machine, &right, &left).map(|found| Value::Boolean(!found)),
        Binary::Less | Binary::LessOrEqual | Binary::Greater | Binary::GreaterOrEqual => {
            if let Some(answer) = compared(machine, op, &left, &right)? {
                return Ok(answer);
            }
        }
        _ => {
            if let Some(value) = arithmetic(machine, op, &left, &right)? {
                return Ok(value);
            }
            machine.hold(&left);
            machine.hold(&right);
            if let Some(value) = sequences(machine, op, &left, &right, in_place)? {
                return Ok(value);
            }
        }
    }
    if let Some((forward, backward)) = special_names(op) {
        if in_place {
            let name = forward.replacen("__", "__i", 1);
            if let Some(value) = call_special(machine, &left, &name, vec![right.clone()])? {
                return Ok(value);
            }
        }
        for (object, name, other) in [(&left, forward, &right), (&right, backward, &left)] {
            if let Some(value) = call_special(machine, object, name, vec![other.clone()])?
                && !matches!(value, Value::Builtin("NotImplemented"))
            {
                return Ok(value);
            }
        }
    }
    let (first, second) = (type_name(machine, &left), type_name(machine, &right));
    let message = match op {
        Binary::Less | Binary::LessOrEqual | Binary::Greater | Binary::GreaterOrEqual => {
            format!("'{}' not supported between instances of '{first}' and '{second}'", symbol(op))
        }
        Binary::Add if first == "str" => format!("can only concatenate str (not \"{second}\") to str"),
        _ => format!("unsupported operand type(s) for {}: '{first}' and '{second}'", symbol(op)),
    };
    Err(machine.raise("TypeError", message))
}

/// Whether two numbers are the same, or how they are ordered; `None` with a NaN.
fn number_order(left: &Value, right: &Value) -> Option<Option<Ordering>> {
    Some(match (plain_number(left)?, plain_number(right)?) {
        (Value::Integer(left), Value::Integer(right)) => Some(left.cmp(&right)),
        (Value::Decimal(left), Value::Decimal(right)) => Some(left.compare(right)),
        (Value::Decimal(left), Value::Integer(right)) => Some(left.compare(Decimal::from_integer(right))),
        (Value::Integer(left), Value::Decimal(right)) => Some(Decimal::from_integer(left).compare(right)),
        (left, right) => as_float(&left)?.partial_cmp(&as_float(&right)?),
    })
}

pub(super) fn equal(machine: &mut Machine<'_>, left: &Value, right: &Value, nesting: usize) -> Done<bool> {
    if let Some(order) = number_order(left, right) {
        return Ok(order == Some(Ordering::Equal));
    }
    if left.is_same(right) {
        return Ok(true);
    }
    if nesting > MOST_NESTING {
        return Err(machine.raise("RecursionError", "maximum recursion depth exceeded in comparison"));
    }
    if matches!(machine.object(left), Some(Object::Instance(_))) || matches!(machine.object(right), Some(Object::Instance(_))) {
        if let Some(answer) = call_special(machine, left, "__eq__", vec![right.clone()])? {
            return Ok(matches!(answer, Value::Boolean(true)));
        }
        if let Some(answer) = call_special(machine, right, "__eq__", vec![left.clone()])? {
            return Ok(matches!(answer, Value::Boolean(true)));
        }
        let listed = |machine: &Machine<'_>, value: &Value| match machine.object(value) {
            Some(Object::Tuple(values)) => Some(values.clone()),
            _ => named_tuple(machine, value),
        };
        return match (listed(machine, left), listed(machine, right)) {
            (Some(left), Some(right)) => all_equal(machine, &left, &right, nesting),
            _ => Ok(false),
        };
    }
    let (first, second) = match (machine.object(left), machine.object(right)) {
        (Some(Object::List(left)), Some(Object::List(right))) | (Some(Object::Tuple(left)), Some(Object::Tuple(right))) => (left.clone(), right.clone()),
        (Some(Object::Bytes(left)), Some(Object::Bytes(right))) => return Ok(left == right),
        (Some(Object::Set(left)), Some(Object::Set(right))) => return Ok(left.len() == right.len() && left.iter().all(|(key, _, _)| right.has(key))),
        (Some(Object::Range { start, end, step }), Some(Object::Range { start: from, end: to, step: by })) => {
            return Ok((start, end, step) == (from, to, by));
        }
        (Some(Object::Map(left)), Some(Object::Map(right))) => {
            if left.len() != right.len() {
                return Ok(false);
            }
            let mut pairs = (Vec::new(), Vec::new());
            for (key, _, value) in left.iter() {
                match right.get(key) {
                    Some(other) => {
                        pairs.0.push(value.clone());
                        pairs.1.push(other.clone());
                    }
                    None => return Ok(false),
                }
            }
            pairs
        }
        _ => return Ok(false),
    };
    all_equal(machine, &first, &second, nesting)
}

fn all_equal(machine: &mut Machine<'_>, left: &[Value], right: &[Value], nesting: usize) -> Done<bool> {
    if left.len() != right.len() {
        return Ok(false);
    }
    machine.spend(left.len() as u64)?;
    for (left, right) in left.iter().zip(right) {
        if !equal(machine, left, right, nesting + 1)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn wanted(op: Binary, order: Ordering) -> bool {
    match op {
        Binary::Less => order.is_lt(),
        Binary::LessOrEqual => order.is_le(),
        Binary::Greater => order.is_gt(),
        _ => order.is_ge(),
    }
}

fn compared(machine: &mut Machine<'_>, op: Binary, left: &Value, right: &Value) -> Done<Option<Value>> {
    if let Some(order) = number_order(left, right) {
        return Ok(Some(Value::Boolean(order.is_some_and(|order| wanted(op, order)))));
    }
    if let (Value::Text(left), Value::Text(right)) = (left, right) {
        return Ok(Some(Value::Boolean(wanted(op, left.cmp(right)))));
    }
    let (first, second) = match (machine.object(left), machine.object(right)) {
        (Some(Object::List(left)), Some(Object::List(right))) | (Some(Object::Tuple(left)), Some(Object::Tuple(right))) => (left.clone(), right.clone()),
        (Some(Object::Bytes(left)), Some(Object::Bytes(right))) => return Ok(Some(Value::Boolean(wanted(op, left.cmp(right))))),
        (Some(Object::Set(left)), Some(Object::Set(right))) => {
            let (small, large) = if matches!(op, Binary::Less | Binary::LessOrEqual) { (left, right) } else { (right, left) };
            let holds = small.iter().all(|(key, _, _)| large.has(key));
            let is_strict = matches!(op, Binary::Less | Binary::Greater);
            return Ok(Some(Value::Boolean(holds && !(is_strict && small.len() == large.len()))));
        }
        _ => match (named_tuple(machine, left), named_tuple(machine, right)) {
            (Some(left), Some(right)) => (left, right),
            _ => return Ok(None),
        },
    };
    for (left, right) in first.iter().zip(&second) {
        machine.spend(1)?;
        if !equal(machine, left, right, 0)? {
            return binary(machine, op, left.clone(), right.clone(), false).map(Some);
        }
    }
    Ok(Some(Value::Boolean(wanted(op, first.len().cmp(&second.len())))))
}

/// How two values are ordered, for sorting.
pub(super) fn order(machine: &mut Machine<'_>, left: &Value, right: &Value) -> Done<Ordering> {
    if let (Value::Text(left), Value::Text(right)) = (left, right) {
        return Ok(left.cmp(right));
    }
    if let Some(order) = number_order(left, right) {
        return Ok(order.unwrap_or(Ordering::Equal));
    }
    let less = binary(machine, Binary::Less, left.clone(), right.clone(), false)?;
    if machine.is_true(&less)? {
        return Ok(Ordering::Less);
    }
    let more = binary(machine, Binary::Less, right.clone(), left.clone(), false)?;
    Ok(if machine.is_true(&more)? { Ordering::Greater } else { Ordering::Equal })
}

fn contains(machine: &mut Machine<'_>, container: &Value, value: &Value) -> Done<bool> {
    if let Value::Text(text) = container {
        let Some(part) = value.as_text() else {
            let kind = type_name(machine, value);
            return Err(machine.raise("TypeError", format!("'in <string>' requires string as left operand, not {kind}")));
        };
        return Ok(text.contains(part));
    }
    let values = match machine.object(container) {
        Some(Object::Map(_) | Object::Set(_)) => {
            let key = key(machine, value)?;
            return Ok(match machine.object(container) {
                Some(Object::Map(table) | Object::Set(table)) => table.has(&key),
                _ => false,
            });
        }
        Some(Object::Range { start, end, step }) => {
            return Ok(as_integer(value).is_some_and(|number| {
                let inside = if *step > 0 { number >= *start && number < *end } else { number <= *start && number > *end };
                inside && (number - *start) % *step == 0
            }));
        }
        Some(Object::Bytes(bytes)) => {
            let bytes = bytes.clone();
            return Ok(match (as_integer(value), machine.object(value)) {
                (Some(byte), _) => bytes.iter().any(|known| i128::from(*known) == byte),
                (_, Some(Object::Bytes(part))) => part.is_empty() || bytes.windows(part.len()).any(|window| window == part.as_slice()),
                _ => false,
            });
        }
        Some(Object::Instance(_)) => {
            if let Some(answer) = call_special(machine, container, "__contains__", vec![value.clone()])? {
                return machine.is_true(&answer);
            }
            machine.values(container)?
        }
        Some(_) => machine.values(container)?,
        None => {
            let kind = type_name(machine, container);
            return Err(machine.raise("TypeError", format!("argument of type '{kind}' is not iterable")));
        }
    };
    for known in values {
        machine.spend(1)?;
        if equal(machine, &known, value, 0)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn unary(machine: &mut Machine<'_>, op: Unary, value: Value) -> Done<Value> {
    let name = match (op, plain_number(&value)) {
        (Unary::Negate, Some(Value::Integer(number))) => {
            return number.checked_neg().map(Value::Integer).ok_or_else(|| machine.raise("OverflowError", TOO_BIG));
        }
        (Unary::Negate, Some(Value::Float(number))) => return Ok(Value::Float(-number)),
        (Unary::Negate, Some(Value::Decimal(number))) => {
            return Ok(Value::Decimal(Decimal { coefficient: number.coefficient.saturating_neg(), scale: number.scale }));
        }
        (Unary::Plus, Some(number)) => return Ok(number),
        (Unary::Invert, Some(Value::Integer(number))) => return Ok(Value::Integer(!number)),
        (Unary::Negate, _) => "__neg__",
        (Unary::Plus, _) => "__pos__",
        _ => "__invert__",
    };
    if let Some(answer) = call_special(machine, &value, name, Vec::new())? {
        return Ok(answer);
    }
    let kind = type_name(machine, &value);
    let shown = match op {
        Unary::Negate => "-",
        Unary::Plus => "+",
        _ => "~",
    };
    Err(machine.raise("TypeError", format!("bad operand type for unary {shown}: '{kind}'")))
}

pub(crate) fn key(machine: &mut Machine<'_>, value: &Value) -> Done<Key> {
    Ok(match value {
        Value::Unset | Value::Undefined | Value::Null => Key::Null,
        Value::Boolean(value) => Key::Integer(i128::from(*value)),
        Value::Integer(value) => Key::Integer(*value),
        Value::Float(value) if value.fract() == 0.0 && value.abs() < 1e30 => Key::Integer(*value as i128),
        Value::Float(value) => Key::Float(value.to_bits()),
        Value::Decimal(value) => {
            let (mut coefficient, mut scale) = (value.coefficient, value.scale);
            while scale > 0 && coefficient % 10 == 0 {
                coefficient /= 10;
                scale -= 1;
            }
            if scale == 0 { Key::Integer(coefficient) } else { Key::Many(vec![Key::Name("decimal"), Key::Integer(coefficient), Key::Integer(i128::from(scale))]) }
        }
        Value::Text(text) => Key::Text(Rc::clone(text)),
        Value::Builtin(name) => Key::Name(name),
        Value::Method(bound) => Key::Many(vec![key(machine, &bound.0)?, Key::Text(Rc::clone(&bound.1))]),
        Value::Object(at) => match machine.heap.get(*at) {
            Some(Object::Tuple(values)) => {
                let values = values.clone();
                machine.spend(values.len() as u64)?;
                Key::Many(values.iter().map(|value| key(machine, value)).collect::<Done<_>>()?)
            }
            Some(Object::Bytes(bytes)) => Key::Bytes(bytes.clone()),
            Some(Object::List(_) | Object::Map(_) | Object::Set(_) | Object::Slice(..)) => {
                let kind = type_name(machine, value);
                return Err(machine.raise("TypeError", format!("unhashable type: '{kind}'")));
            }
            Some(Object::Instance(_)) => {
                if let Some(hash) = call_special(machine, value, "__hash__", Vec::new())? {
                    Key::Many(vec![Key::Name("hash"), Key::Integer(as_integer(&hash).unwrap_or(0))])
                } else if let Some(values) = named_tuple(machine, value) {
                    Key::Many(values.iter().map(|value| key(machine, value)).collect::<Done<_>>()?)
                } else {
                    Key::Object(*at)
                }
            }
            _ => Key::Object(*at),
        },
    })
}

pub(crate) fn type_name(machine: &Machine<'_>, value: &Value) -> String {
    match value {
        Value::Null | Value::Undefined | Value::Unset => "NoneType",
        Value::Boolean(_) => "bool",
        Value::Integer(_) => "int",
        Value::Float(_) => "float",
        Value::Decimal(_) => "decimal.Decimal",
        Value::Text(_) => "str",
        Value::Builtin(name) if super::TYPES.contains(name) => "type",
        Value::Builtin(_) | Value::Method(_) => "builtin_function_or_method",
        Value::Object(at) => match machine.heap.get(*at) {
            Some(Object::List(_)) => "list",
            Some(Object::Tuple(_)) => "tuple",
            Some(Object::Map(_)) => "dict",
            Some(Object::Set(_)) => "set",
            Some(Object::Range { .. }) => "range",
            Some(Object::Instance(instance)) => {
                return match instance.parent.and_then(|parent| machine.heap.get(parent)) {
                    Some(Object::Class(class)) => class.name.to_string(),
                    _ => "object".to_owned(),
                };
            }
            Some(Object::Class(_)) => "type",
            Some(Object::Function(_)) => "function",
            Some(Object::Generator(_)) => "generator",
            Some(Object::Iterator(_)) => "iterator",
            Some(Object::Bytes(_)) => "bytes",
            Some(Object::Pattern { .. }) => "re.Pattern",
            Some(Object::Match { .. }) => "re.Match",
            Some(Object::Module { .. }) => "module",
            Some(Object::Slice(..)) => "slice",
            Some(Object::Cell(_) | Object::Date(_)) | None => "object",
        },
    }
    .to_owned()
}

fn missing_attribute(machine: &mut Machine<'_>, object: &Value, name: &str) -> crate::machine::Throw {
    let message = match machine.object(object) {
        Some(Object::Module { name: module, .. }) => format!("module '{module}' has no attribute '{name}'"),
        Some(Object::Class(class)) => format!("type object '{}' has no attribute '{name}'", class.name),
        _ => format!("'{}' object has no attribute '{name}'", type_name(machine, object)),
    };
    machine.raise("AttributeError", message)
}

/// What a value found in a class is when it is read from `object`.
fn bound(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>, found: Value) -> Done<Value> {
    if let Value::Method(marked) = &found {
        match &*marked.1 {
            "*property*" => return machine.call(&marked.0, object.clone(), Arguments::default()),
            "*static*" => return Ok(marked.0.clone()),
            "*class*" => {
                let class = if matches!(machine.object(object), Some(Object::Class(_))) { object.clone() } else { class_of(machine, object) };
                return Ok(Value::Method(Rc::new((class, Rc::clone(name)))));
            }
            _ => {}
        }
    }
    let is_function = matches!(found, Value::Builtin(_)) || matches!(machine.object(&found), Some(Object::Function(_)));
    if is_function && !matches!(machine.object(object), Some(Object::Class(_))) {
        return Ok(Value::Method(Rc::new((object.clone(), Rc::clone(name)))));
    }
    Ok(found)
}

pub(crate) fn get_attribute(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>) -> Done<Value> {
    match find_attribute(machine, object, name)? {
        Some(value) => Ok(value),
        None => {
            if let Some(value) = call_special(machine, object, "__getattr__", vec![Value::Text(Rc::clone(name))])? {
                return Ok(value);
            }
            Err(missing_attribute(machine, object, name))
        }
    }
}

pub(super) fn find_attribute(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>) -> Done<Option<Value>> {
    if &**name == "__class__" {
        return Ok(Some(class_of(machine, object)));
    }
    let found = match machine.object(object) {
        Some(Object::Instance(instance)) => {
            if let Some(value) = instance.fields.named(name) {
                return Ok(Some(value.clone()));
            }
            if &**name == "__dict__" {
                let fields = instance.fields.clone();
                return machine.add(Object::Map(fields)).map(Some);
            }
            instance.parent.and_then(|parent| class_chain_get(machine, parent, name)).map(|(value, _)| value)
        }
        Some(Object::Class(class)) => {
            if &**name == "__name__" || &**name == "__qualname__" {
                return Ok(Some(Value::Text(Rc::clone(&class.name))));
            }
            match object {
                Value::Object(at) => class_chain_get(machine, *at, name).map(|(value, _)| value),
                _ => None,
            }
        }
        Some(Object::Module { fields, .. }) => {
            let known = fields.named(name).cloned();
            return match known {
                Some(value) => Ok(Some(value)),
                None => super::modules::late_member(machine, object, name),
            };
        }
        Some(Object::Function(function)) => {
            return Ok(match &**name {
                "__name__" | "__qualname__" => Some(Value::Text(Rc::clone(&function.code.name.0))),
                "__doc__" => Some(Value::Null),
                _ => function.fields.named(name).cloned(),
            });
        }
        Some(Object::Pattern { source, .. }) if &**name == "pattern" => return Ok(Some(Value::Text(Rc::clone(source)))),
        Some(Object::Pattern { pattern, .. }) if &**name == "groups" => return Ok(Some(Value::Integer(pattern.groups as i128))),
        Some(Object::Match { text, .. }) if &**name == "string" => return Ok(Some(Value::Text(Rc::clone(text)))),
        _ => {
            return Ok(match (object, &**name) {
                (Value::Builtin(builtin), "__name__") => Some(Value::text(builtin.rsplit('.').next().unwrap_or(builtin))),
                (Value::Method(bound), "__name__") => Some(Value::Text(Rc::clone(&bound.1))),
                (Value::Method(bound), "setter") if &*bound.1 == "*property*" => return Err(machine.raise("AttributeError", "property setters are not available")),
                (Value::Integer(_) | Value::Boolean(_) | Value::Float(_), "real") => plain_number(object),
                (Value::Integer(_) | Value::Boolean(_), "imag") => Some(Value::Integer(0)),
                (Value::Integer(_) | Value::Boolean(_), "numerator") => plain_number(object),
                (Value::Integer(_) | Value::Boolean(_), "denominator") => Some(Value::Integer(1)),
                _ if methods::has(machine, object, name) => Some(Value::Method(Rc::new((object.clone(), Rc::clone(name))))),
                _ => None,
            });
        }
    };
    match found {
        Some(found) => bound(machine, object, name, found).map(Some),
        None => Ok(None),
    }
}

/// The function a call of `object.name(…)` runs, and what goes in front of its arguments.
pub(crate) fn load_method(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>) -> Done<(Value, Value)> {
    let is_instance = match machine.object(object) {
        Some(Object::Instance(instance)) => {
            if let Some(value) = instance.fields.named(name) {
                return Ok((value.clone(), Value::Unset));
            }
            true
        }
        Some(Object::Class(_)) => false,
        Some(Object::Module { .. } | Object::Function(_)) => return Ok((get_attribute(machine, object, name)?, Value::Unset)),
        _ => return Ok((Value::Method(Rc::new((object.clone(), Rc::clone(name)))), Value::Unset)),
    };
    let class: Option<Ref> = match (machine.object(object), object) {
        (Some(Object::Instance(instance)), _) => instance.parent,
        (_, Value::Object(at)) => Some(*at),
        _ => None,
    };
    let found = class.and_then(|class| class_chain_get(machine, class, name)).map(|(value, _)| value);
    let Some(found) = found else {
        if is_instance && matches!(&**name, "__str__" | "__repr__" | "__init__" | "with_traceback") {
            return Ok((Value::Builtin(match &**name {
                "__str__" => "object.__str__",
                "__repr__" => "object.__repr__",
                "with_traceback" => "object.with_traceback",
                _ => "object.__init__",
            }), object.clone()));
        }
        return Ok((get_attribute(machine, object, name)?, Value::Unset));
    };
    if let Value::Method(marked) = &found {
        match &*marked.1 {
            "*property*" if is_instance => return Ok((machine.call(&marked.0, object.clone(), Arguments::default())?, Value::Unset)),
            "*static*" => return Ok((marked.0.clone(), Value::Unset)),
            "*class*" => return Ok((marked.0.clone(), class.map_or(Value::Null, Value::Object))),
            _ => {}
        }
    }
    let is_function = matches!(found, Value::Builtin(_)) || matches!(machine.object(&found), Some(Object::Function(_)));
    Ok(if is_instance && is_function { (found, object.clone()) } else { (found, Value::Unset) })
}

/// The method `super().name` of the class whose function runs.
pub(crate) fn super_method(machine: &mut Machine<'_>, home: Option<Ref>, name: &Rc<str>) -> Done<Value> {
    let Some(Object::Class(class)) = home.and_then(|home| machine.heap.get(home)) else {
        return Err(machine.raise("RuntimeError", "super(): no arguments"));
    };
    let parent = class.parent;
    if let Some((found, _)) = parent.and_then(|parent| class_chain_get(machine, parent, name)) {
        return Ok(match &found {
            Value::Method(marked) if &*marked.1 == "*property*" || &*marked.1 == "*class*" => marked.0.clone(),
            _ => found,
        });
    }
    let is_exception = parent.is_some_and(|parent| is_exception_class(machine, parent));
    Ok(Value::Builtin(match &**name {
        "__init__" if is_exception => "exception.__init__",
        "__init__" => "object.__init__",
        "__str__" => "object.__str__",
        "__repr__" => "object.__repr__",
        "__setattr__" => "setattr",
        _ => return Err(machine.raise("AttributeError", format!("'super' object has no attribute '{name}'"))),
    }))
}

pub(crate) fn set_attribute(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>, value: Value) -> Done<()> {
    if let Some(Object::Instance(instance)) = machine.object(object)
        && let Some((Value::Method(marked), _)) = instance.parent.and_then(|parent| class_chain_get(machine, parent, name))
        && &*marked.1 == "*property*"
    {
        return Err(machine.raise("AttributeError", format!("property '{name}' has no setter")));
    }
    match machine.object_mut(object) {
        Some(Object::Instance(instance)) if !instance.is_frozen => instance.fields.set_named(name, value),
        Some(Object::Class(class)) => class.fields.set_named(name, value),
        Some(Object::Function(function)) => function.fields.set_named(name, value),
        _ => {
            let kind = type_name(machine, object);
            return Err(machine.raise("AttributeError", format!("'{kind}' object has no attribute '{name}'")));
        }
    }
    Ok(())
}

pub(crate) fn delete_attribute(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>) -> Done<()> {
    let key = Key::Text(Rc::clone(name));
    let removed = match machine.object_mut(object) {
        Some(Object::Instance(instance)) => instance.fields.remove(&key),
        Some(Object::Class(class)) => class.fields.remove(&key),
        _ => None,
    };
    if removed.is_some() { Ok(()) } else { Err(missing_attribute(machine, object, name)) }
}

/// The places a slice takes from a sequence of `length` values.
pub(super) fn slice_places(machine: &mut Machine<'_>, slice: &Value, length: usize) -> Done<Vec<usize>> {
    let Some(Object::Slice(start, end, step)) = machine.object(slice) else {
        return Ok(Vec::new());
    };
    let (start, end, step) = (start.clone(), end.clone(), step.clone());
    let length = length as i128;
    let bound = |machine: &mut Machine<'_>, value: &Value| match value {
        Value::Null => Ok(None),
        value => match as_integer(value) {
            Some(number) => Ok(Some(number)),
            None => Err(machine.raise("TypeError", "slice indices must be integers or None or have an __index__ method")),
        },
    };
    let step = bound(machine, &step)?.unwrap_or(1);
    if step == 0 {
        return Err(machine.raise("ValueError", "slice step cannot be zero"));
    }
    let (low, high) = if step > 0 { (0, length) } else { (-1, length - 1) };
    let place = |value: Option<i128>, default: i128| match value {
        Some(value) => (if value < 0 { value.saturating_add(length) } else { value }).clamp(low, high),
        None => default,
    };
    let from = place(bound(machine, &start)?, if step > 0 { 0 } else { length - 1 });
    let to = place(bound(machine, &end)?, if step > 0 { length } else { -1 });
    let count = range_length(from, to, step);
    machine.spend(count as u64)?;
    Ok((0..count).map(|at| (from + at * step) as usize).collect())
}

fn place(index: i128, length: usize) -> Option<usize> {
    let at = if index < 0 { index.checked_add(length as i128)? } else { index };
    usize::try_from(at).ok().filter(|at| *at < length)
}

fn bad_index(machine: &mut Machine<'_>, kind: &str, index: &Value) -> crate::machine::Throw {
    let shown = type_name(machine, index);
    machine.raise("TypeError", format!("{kind} indices must be integers or slices, not {shown}"))
}

/// Part of a text by the places of its characters.
fn picked_text(text: &str, places: &[usize]) -> String {
    let is_run = places.windows(2).all(|pair| pair[1] == pair[0] + 1);
    if text.is_ascii() {
        if is_run {
            let from = places.first().copied().unwrap_or(0);
            return text.get(from..from + places.len()).unwrap_or_default().to_owned();
        }
        return places.iter().filter_map(|at| text.as_bytes().get(*at)).map(|byte| char::from(*byte)).collect();
    }
    if is_run {
        return text.chars().skip(places.first().copied().unwrap_or(0)).take(places.len()).collect();
    }
    let letters: Vec<char> = text.chars().collect();
    places.iter().filter_map(|at| letters.get(*at)).collect()
}

pub(crate) fn get_index(machine: &mut Machine<'_>, object: &Value, index: &Value) -> Done<Value> {
    let is_slice = matches!(machine.object(index), Some(Object::Slice(..)));
    if let Value::Text(text) = object {
        if is_slice {
            let places = slice_places(machine, index, if text.is_ascii() { text.len() } else { text.chars().count() })?;
            return machine.text(picked_text(text, &places));
        }
        let Some(number) = as_integer(index) else {
            return Err(bad_index(machine, "string", index));
        };
        let letter = if text.is_ascii() {
            place(number, text.len()).and_then(|at| text.get(at..=at)).map(Value::text)
        } else {
            let length = text.chars().count();
            place(number, length).and_then(|at| text.chars().nth(at)).map(|letter| Value::text(letter.to_string()))
        };
        return letter.ok_or_else(|| machine.raise("IndexError", "string index out of range"));
    }
    if let Some(values) = named_tuple(machine, object) {
        let tuple = machine.tuple(values)?;
        return get_index(machine, &tuple, index);
    }
    match machine.object(object) {
        Some(Object::List(values) | Object::Tuple(values)) => {
            let is_list = matches!(machine.object(object), Some(Object::List(_)));
            let kind = if is_list { "list" } else { "tuple" };
            if is_slice {
                let values = values.clone();
                let places = slice_places(machine, index, values.len())?;
                let picked = places.iter().filter_map(|at| values.get(*at)).cloned().collect();
                return if is_list { machine.list(picked) } else { machine.tuple(picked) };
            }
            match as_integer(index) {
                Some(number) => match place(number, values.len()).and_then(|at| values.get(at)) {
                    Some(value) => Ok(value.clone()),
                    None => Err(machine.raise("IndexError", format!("{kind} index out of range"))),
                },
                None => Err(bad_index(machine, kind, index)),
            }
        }
        Some(Object::Map(_)) => {
            let hashed = key(machine, index)?;
            let Some(Object::Map(table)) = machine.object(object) else {
                return Ok(Value::Null);
            };
            if let Some(value) = table.get(&hashed) {
                return Ok(value.clone());
            }
            match table.factory.clone() {
                Some(Value::Builtin("Counter")) => Ok(Value::Integer(0)),
                Some(factory) => {
                    let value = machine.call(&factory, Value::Unset, Arguments::default())?;
                    if let Some(Object::Map(table)) = machine.object_mut(object) {
                        table.insert(hashed, index.clone(), value.clone());
                    }
                    Ok(value)
                }
                None => Err(super::raise_with(machine, "KeyError", vec![index.clone()])),
            }
        }
        Some(Object::Bytes(bytes)) => {
            let bytes = bytes.clone();
            if is_slice {
                let places = slice_places(machine, index, bytes.len())?;
                return machine.add(Object::Bytes(places.iter().filter_map(|at| bytes.get(*at)).copied().collect()));
            }
            match as_integer(index) {
                Some(number) => match place(number, bytes.len()).and_then(|at| bytes.get(at)) {
                    Some(byte) => Ok(Value::Integer(i128::from(*byte))),
                    None => Err(machine.raise("IndexError", "index out of range")),
                },
                None => Err(bad_index(machine, "byte", index)),
            }
        }
        Some(Object::Range { start, end, step }) => {
            let (start, end, step) = (*start, *end, *step);
            let length = usize::try_from(range_length(start, end, step)).unwrap_or(usize::MAX);
            if is_slice {
                let places = slice_places(machine, index, length)?;
                return machine.list(places.iter().map(|at| Value::Integer(start + *at as i128 * step)).collect());
            }
            match as_integer(index).and_then(|number| place(number, length)) {
                Some(at) => Ok(Value::Integer(start + at as i128 * step)),
                None => Err(machine.raise("IndexError", "range object index out of range")),
            }
        }
        Some(Object::Match { .. }) => methods::group(machine, object, index),
        _ => {
            if let Some(value) = call_special(machine, object, "__getitem__", vec![index.clone()])? {
                return Ok(value);
            }
            let kind = type_name(machine, object);
            Err(machine.raise("TypeError", format!("'{kind}' object is not subscriptable")))
        }
    }
}

pub(crate) fn set_index(machine: &mut Machine<'_>, object: &Value, index: &Value, value: Value) -> Done<()> {
    match machine.object(object) {
        Some(Object::List(values)) => {
            let length = values.len();
            if matches!(machine.object(index), Some(Object::Slice(..))) {
                let is_plain = matches!(machine.object(index), Some(Object::Slice(_, _, Value::Null | Value::Integer(1))));
                let places = slice_places(machine, index, length)?;
                let from = match (places.first(), machine.object(index)) {
                    (Some(first), _) => *first,
                    (None, Some(Object::Slice(start, ..))) => match as_integer(start) {
                        Some(start) if start < 0 => usize::try_from(start.saturating_add(length as i128)).unwrap_or(0),
                        Some(start) => usize::try_from(start).unwrap_or(length).min(length),
                        None => 0,
                    },
                    _ => 0,
                };
                let more = machine.values(&value)?;
                if !is_plain && more.len() != places.len() {
                    let message = format!("attempt to assign sequence of size {} to extended slice of size {}", more.len(), places.len());
                    return Err(machine.raise("ValueError", message));
                }
                machine.charge(more.len() * size_of::<Value>())?;
                if let Some(Object::List(values)) = machine.object_mut(object) {
                    if is_plain {
                        values.splice(from..from + places.len(), more);
                    } else {
                        for (at, value) in places.into_iter().zip(more) {
                            if let Some(slot) = values.get_mut(at) {
                                *slot = value;
                            }
                        }
                    }
                }
                return Ok(());
            }
            let Some(number) = as_integer(index) else {
                return Err(bad_index(machine, "list", index));
            };
            match (place(number, length), machine.object_mut(object)) {
                (Some(at), Some(Object::List(values))) => {
                    if let Some(slot) = values.get_mut(at) {
                        *slot = value;
                    }
                    Ok(())
                }
                _ => Err(machine.raise("IndexError", "list assignment index out of range")),
            }
        }
        Some(Object::Map(_)) => {
            let hashed = key(machine, index)?;
            machine.charge(size_of::<Value>() * 3)?;
            if let Some(Object::Map(table)) = machine.object_mut(object) {
                table.insert(hashed, index.clone(), value);
            }
            Ok(())
        }
        _ => {
            if call_special(machine, object, "__setitem__", vec![index.clone(), value])?.is_some() {
                return Ok(());
            }
            let kind = type_name(machine, object);
            Err(machine.raise("TypeError", format!("'{kind}' object does not support item assignment")))
        }
    }
}

pub(crate) fn delete_index(machine: &mut Machine<'_>, object: &Value, index: &Value) -> Done<()> {
    match machine.object(object) {
        Some(Object::List(values)) => {
            let length = values.len();
            let mut places = if matches!(machine.object(index), Some(Object::Slice(..))) {
                slice_places(machine, index, length)?
            } else {
                match as_integer(index).and_then(|number| place(number, length)) {
                    Some(at) => vec![at],
                    None => return Err(machine.raise("IndexError", "list assignment index out of range")),
                }
            };
            places.sort_unstable();
            if let Some(Object::List(values)) = machine.object_mut(object) {
                let mut next = places.into_iter().peekable();
                let mut at = 0;
                values.retain(|_| {
                    let goes = next.next_if_eq(&at).is_some();
                    at += 1;
                    !goes
                });
            }
            Ok(())
        }
        Some(Object::Map(_)) => {
            let hashed = key(machine, index)?;
            let removed = match machine.object_mut(object) {
                Some(Object::Map(table)) => table.remove(&hashed),
                _ => None,
            };
            if removed.is_some() { Ok(()) } else { Err(super::raise_with(machine, "KeyError", vec![index.clone()])) }
        }
        _ => {
            if call_special(machine, object, "__delitem__", vec![index.clone()])?.is_some() {
                return Ok(());
            }
            let kind = type_name(machine, object);
            Err(machine.raise("TypeError", format!("'{kind}' object doesn't support item deletion")))
        }
    }
}

pub(crate) fn iterate(machine: &mut Machine<'_>, value: &Value) -> Done<Value> {
    if let Value::Text(text) = value {
        return machine.add(Object::Iterator(Iteration::Letters { text: Rc::clone(text), at: 0 }));
    }
    if let Some(values) = named_tuple(machine, value) {
        return machine.add(Object::Iterator(Iteration::Values { values, at: 0 }));
    }
    let iteration = match (machine.object(value), value) {
        (Some(Object::Map(_) | Object::Set(_)), Value::Object(table)) => Iteration::Keys { table: *table, at: 0 },
        (Some(Object::Range { start, end, step }), _) => Iteration::Range { next: *start, end: *end, step: *step },
        (Some(Object::Bytes(bytes)), _) => Iteration::Values { values: bytes.iter().map(|byte| Value::Integer(i128::from(*byte))).collect(), at: 0 },
        (Some(Object::Instance(_)), _) => {
            if let Some(iterator) = call_special(machine, value, "__iter__", Vec::new())? {
                return Ok(iterator);
            }
            if special(machine, value, "__getitem__").is_some() {
                let mut values = Vec::new();
                let length = super::builtins::length(machine, value)?;
                for at in 0..length {
                    values.push(get_index(machine, value, &Value::Integer(at as i128))?);
                }
                return machine.add(Object::Iterator(Iteration::Values { values, at: 0 }));
            }
            return Err(not_iterable(machine, value));
        }
        _ => return Err(not_iterable(machine, value)),
    };
    machine.add(Object::Iterator(iteration))
}

fn not_iterable(machine: &mut Machine<'_>, value: &Value) -> crate::machine::Throw {
    let kind = type_name(machine, value);
    machine.raise("TypeError", format!("'{kind}' object is not iterable"))
}

/// The next value of an object with `__next__`.
pub(crate) fn next_of(machine: &mut Machine<'_>, iterator: &Value) -> Done<Option<Value>> {
    let Some(function) = special(machine, iterator, "__next__") else {
        let kind = type_name(machine, iterator);
        return Err(machine.raise("TypeError", format!("'{kind}' object is not an iterator")));
    };
    match machine.call(&function, iterator.clone(), Arguments::default()) {
        Ok(value) => Ok(Some(value)),
        Err(crate::machine::Throw::Value(thrown)) if super::is_exception_of(machine, &thrown, "StopIteration") => Ok(None),
        Err(thrown) => Err(thrown),
    }
}

pub(crate) fn text_of(machine: &mut Machine<'_>, value: &Value) -> Done<String> {
    if let Value::Text(text) = value {
        return Ok(text.to_string());
    }
    if matches!(machine.object(value), Some(Object::Instance(_))) {
        if let Some(text) = call_special(machine, value, "__str__", Vec::new())? {
            return Ok(text.as_text().unwrap_or_default().to_owned());
        }
        return plain_text(machine, value);
    }
    repr(machine, value, 0)
}

/// What `str` shows for an object whose class says nothing else: an exception's message.
pub(super) fn plain_text(machine: &mut Machine<'_>, value: &Value) -> Done<String> {
    let Some(Object::Instance(instance)) = machine.object(value) else {
        return repr(machine, value, 0);
    };
    if !instance.parent.is_some_and(|parent| is_exception_class(machine, parent)) {
        return repr(machine, value, 0);
    }
    let is_key_error = super::is_exception_of(machine, value, "KeyError");
    let arguments = instance.fields.named("args").cloned().unwrap_or(Value::Null);
    let arguments = machine.values(&arguments)?;
    match arguments.as_slice() {
        [] => Ok(String::new()),
        [only] if is_key_error => repr(machine, only, 0),
        [only] => text_of(machine, only),
        _ => {
            let whole = machine.tuple(arguments.clone())?;
            repr(machine, &whole, 0)
        }
    }
}

/// A text as Python writes it in source code.
pub(super) fn quoted(text: &str) -> String {
    let mark = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(mark);
    for letter in text.chars() {
        match letter {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            letter if letter == mark => {
                out.push('\\');
                out.push(letter);
            }
            letter if (letter as u32) < 0x20 || letter as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", letter as u32)),
            letter => out.push(letter),
        }
    }
    out.push(mark);
    out
}

pub(super) fn quoted_bytes(bytes: &[u8]) -> String {
    let mark = if bytes.contains(&b'\'') && !bytes.contains(&b'"') { '"' } else { '\'' };
    let mut out = format!("b{mark}");
    for byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            byte if char::from(*byte) == mark => {
                out.push('\\');
                out.push(mark);
            }
            0x20..=0x7e => out.push(char::from(*byte)),
            byte => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push(mark);
    out
}

pub(super) fn repr(machine: &mut Machine<'_>, value: &Value, nesting: usize) -> Done<String> {
    if nesting > MOST_NESTING {
        return Ok("...".to_owned());
    }
    let whole = match value {
        Value::Null | Value::Undefined | Value::Unset => "None".to_owned(),
        Value::Boolean(value) => if *value { "True" } else { "False" }.to_owned(),
        Value::Integer(value) => value.to_string(),
        Value::Float(value) => number_text(*value, true),
        Value::Decimal(value) if nesting == 0 => value.text(),
        Value::Decimal(value) => format!("Decimal('{}')", value.text()),
        Value::Text(text) => quoted(text),
        Value::Builtin(name) if super::TYPES.contains(name) => format!("<class '{name}'>"),
        Value::Builtin(name) => format!("<built-in function {name}>"),
        Value::Method(bound) => format!("<bound method {}>", bound.1),
        Value::Object(at) => match machine.heap.get(*at) {
            Some(Object::List(values)) => {
                let values = values.clone();
                format!("[{}]", listed(machine, &values, nesting)?)
            }
            Some(Object::Tuple(values)) => {
                let values = values.clone();
                let comma = if values.len() == 1 { "," } else { "" };
                format!("({}{comma})", listed(machine, &values, nesting)?)
            }
            Some(Object::Set(table)) => {
                let values: Vec<Value> = table.iter().map(|(_, shown, _)| shown.clone()).collect();
                if values.is_empty() { "set()".to_owned() } else { format!("{{{}}}", listed(machine, &values, nesting)?) }
            }
            Some(Object::Map(table)) => {
                let entries: Vec<(Value, Value)> = table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect();
                let mut out = String::from("{");
                for (at, (key, value)) in entries.iter().enumerate() {
                    machine.spend(1)?;
                    if at > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&repr(machine, key, nesting + 1)?);
                    out.push_str(": ");
                    out.push_str(&repr(machine, value, nesting + 1)?);
                    machine.check_text_bytes(out.len())?;
                }
                out.push('}');
                out
            }
            Some(Object::Range { start, end, step }) => {
                if *step == 1 { format!("range({start}, {end})") } else { format!("range({start}, {end}, {step})") }
            }
            Some(Object::Bytes(bytes)) => quoted_bytes(bytes),
            Some(Object::Class(class)) => format!("<class '{}'>", class.name),
            Some(Object::Function(function)) => format!("<function {}>", function.code.name.0),
            Some(Object::Module { name, .. }) => format!("<module '{name}'>"),
            Some(Object::Pattern { source, .. }) => format!("re.compile({})", quoted(source)),
            Some(Object::Match { text, spans, .. }) => {
                let (start, end) = spans.first().copied().flatten().unwrap_or((0, 0));
                format!("<re.Match object; span=({start}, {end}), match={}>", quoted(text.get(start..end).unwrap_or_default()))
            }
            Some(Object::Instance(_)) => {
                if let Some(text) = call_special(machine, value, "__repr__", Vec::new())? {
                    return Ok(text.as_text().unwrap_or_default().to_owned());
                }
                return plain_repr(machine, value, nesting);
            }
            _ => format!("<{} object>", type_name(machine, value)),
        },
    };
    machine.check_text_bytes(whole.len())?;
    Ok(whole)
}

/// What `repr` shows for an object whose class says nothing else.
pub(super) fn plain_repr(machine: &mut Machine<'_>, value: &Value, nesting: usize) -> Done<String> {
    let kind = type_name(machine, value);
    let Some(Object::Instance(instance)) = machine.object(value) else {
        return Ok(format!("<{kind} object>"));
    };
    if instance.parent.is_some_and(|parent| is_exception_class(machine, parent)) {
        let arguments = instance.fields.named("args").cloned().unwrap_or(Value::Null);
        let arguments = machine.values(&arguments)?;
        return Ok(format!("{kind}({})", listed(machine, &arguments, nesting)?));
    }
    if let Some(values) = named_tuple(machine, value) {
        let names = instance_names(machine, value);
        let mut parts = Vec::new();
        for (name, value) in names.iter().zip(&values) {
            parts.push(format!("{name}={}", repr(machine, value, nesting + 1)?));
        }
        return Ok(format!("{kind}({})", parts.join(", ")));
    }
    Ok(format!("<{kind} object>"))
}

fn instance_names(machine: &Machine<'_>, value: &Value) -> Vec<String> {
    match machine.object(value) {
        Some(Object::Instance(instance)) => instance.fields.iter().filter_map(|(_, name, _)| name.as_text().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

fn listed(machine: &mut Machine<'_>, values: &[Value], nesting: usize) -> Done<String> {
    let mut out = String::new();
    for (at, value) in values.iter().enumerate() {
        machine.spend(1)?;
        if at > 0 {
            out.push_str(", ");
        }
        out.push_str(&repr(machine, value, nesting + 1)?);
        machine.check_text_bytes(out.len())?;
    }
    Ok(out)
}

/// A table with one entry for each value, for `set` and `dict.fromkeys`.
pub(super) fn table_of(machine: &mut Machine<'_>, values: Vec<Value>, given: &Value) -> Done<Table> {
    let mut table = Table::default();
    for value in values {
        let key = key(machine, &value)?;
        table.insert(key, value, given.clone());
    }
    Ok(table)
}
