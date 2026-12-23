//! Python's built-in functions.

use super::ops::{self, as_float, as_integer, plain_number, repr, text_of, type_name};
use super::{class_chain_get, class_of, extends, formats, methods, modules};
use crate::decimal::Decimal;
use crate::machine::tree::Binary;
use crate::machine::{Arguments, Done, Iteration, Key, Machine, Object, Order, Table, Value, property};
use crate::{HostError, Severity};
use std::cmp::Ordering;
use std::rc::Rc;

const FUNCTIONS: [&str; 63] = [
    "abs", "all", "any", "ascii", "bin", "bool", "bytes", "bytearray", "callable", "chr", "classmethod", "delattr", "dict", "dir",
    "divmod", "enumerate", "filter", "float", "format", "frozenset", "getattr", "hasattr", "hash", "hex", "id", "int", "isinstance",
    "issubclass", "iter", "len", "list", "map", "max", "min", "next", "object", "oct", "ord", "pow", "print", "property", "range",
    "repr", "reversed", "round", "set", "setattr", "slice", "sorted", "staticmethod", "str", "sum", "tuple", "type", "vars", "zip",
    "Ellipsis", "NotImplemented", "*bytes*", "*query*", "*digest*", "*random_bytes*", "*report*",
];

pub(super) fn named(name: &str) -> Option<Value> {
    FUNCTIONS.iter().find(|known| **known == name).map(|name| Value::Builtin(name))
}

pub(super) fn length(machine: &mut Machine<'_>, value: &Value) -> Done<usize> {
    if let Value::Text(text) = value {
        return Ok(if text.is_ascii() { text.len() } else { text.chars().count() });
    }
    match machine.object(value) {
        Some(Object::List(values) | Object::Tuple(values)) => return Ok(values.len()),
        Some(Object::Map(table) | Object::Set(table)) => return Ok(table.len()),
        Some(Object::Bytes(bytes)) => return Ok(bytes.len()),
        Some(Object::Range { start, end, step }) => return Ok(usize::try_from(ops::range_length(*start, *end, *step)).unwrap_or(usize::MAX)),
        _ => {}
    }
    if let Some(length) = ops::call_special(machine, value, "__len__", Vec::new())? {
        return Ok(as_integer(&length).and_then(|length| usize::try_from(length).ok()).unwrap_or(0));
    }
    if let Some(values) = ops::named_tuple(machine, value) {
        return Ok(values.len());
    }
    let kind = type_name(machine, value);
    Err(machine.raise("TypeError", format!("object of type '{kind}' has no len()")))
}

pub(super) fn missing(machine: &mut Machine<'_>, function: &str) -> crate::machine::Throw {
    machine.raise("TypeError", format!("{function}() is missing a required argument"))
}

pub(super) fn needed(machine: &mut Machine<'_>, arguments: &Arguments, at: usize, function: &str) -> Done<Value> {
    match arguments.values.get(at) {
        Some(value) => Ok(value.clone()),
        None => Err(missing(machine, function)),
    }
}

pub(super) fn needed_integer(machine: &mut Machine<'_>, value: &Value) -> Done<i128> {
    match as_integer(value) {
        Some(number) => Ok(number),
        None => {
            let kind = type_name(machine, value);
            Err(machine.raise("TypeError", format!("'{kind}' object cannot be interpreted as an integer")))
        }
    }
}

/// Whether `value` is of one of the types `types` names.
pub(crate) fn is_instance(machine: &mut Machine<'_>, value: &Value, types: &Value) -> Done<bool> {
    if let Some(Object::Tuple(types)) = machine.object(types) {
        for one in types.clone() {
            if is_instance(machine, value, &one)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    match (types, machine.object(types)) {
        (Value::Object(class), Some(Object::Class(_))) => Ok(match machine.object(value) {
            Some(Object::Instance(instance)) => instance.parent.is_some_and(|parent| extends(machine, parent, *class)),
            _ => false,
        }),
        (Value::Builtin(name), _) => Ok(match (*name, value) {
            ("object", _) => true,
            ("int", Value::Boolean(_)) => true,
            ("dict", _) => matches!(machine.object(value), Some(Object::Map(_))),
            ("Counter" | "defaultdict", _) => matches!(machine.object(value), Some(Object::Map(table)) if table.factory.is_some()),
            ("deque", _) => matches!(machine.object(value), Some(Object::List(_))),
            ("tuple", _) if ops::named_tuple(machine, value).is_some() => true,
            ("bytearray", _) => type_name(machine, value) == "bytes",
            ("frozenset", _) => type_name(machine, value) == "set",
            ("type", _) => type_name(machine, value) == "type",
            (name, _) => matches!(class_of(machine, value), Value::Builtin(found) if found == name) && name != "object",
        }),
        _ => Err(machine.raise("TypeError", "isinstance() arg 2 must be a type, a tuple of types, or a union")),
    }
}

pub(super) fn parse_integer(text: &str, base: u32) -> Option<i128> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let lower = digits.to_ascii_lowercase();
    let (base, digits) = match (base, lower.get(..2)) {
        (0 | 16, Some("0x")) => (16, lower.get(2..)?.to_owned()),
        (0 | 8, Some("0o")) => (8, lower.get(2..)?.to_owned()),
        (0 | 2, Some("0b")) => (2, lower.get(2..)?.to_owned()),
        (0, _) => (10, lower),
        (base, _) => (base, lower),
    };
    if digits.is_empty() || digits.starts_with(['_', '+', '-']) || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let number = i128::from_str_radix(&digits.replace('_', ""), base).ok()?;
    Some(if negative { -number } else { number })
}

fn integer(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let Some(value) = arguments.values.first().cloned() else {
        return Ok(Value::Integer(0));
    };
    if let Value::Text(text) = &value {
        let base = match arguments.get(1, "base") {
            Some(base) => u32::try_from(needed_integer(machine, &base)?).ok().filter(|base| *base == 0 || (2..=36).contains(base)),
            None => Some(10),
        };
        let Some(base) = base else {
            return Err(machine.raise("ValueError", "int() base must be >= 2 and <= 36, or 0"));
        };
        let digits = text.trim().trim_start_matches(['-', '+']);
        let is_long = base == 10 && !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
        return match parse_integer(text, base) {
            Some(number) => Ok(Value::Integer(number)),
            None if is_long => Err(machine.raise("OverflowError", "the integer has more digits than EggDB's Python keeps (38)")),
            None => Err(machine.raise("ValueError", format!("invalid literal for int() with base {base}: {}", ops::quoted(text)))),
        };
    }
    match plain_number(&value) {
        Some(Value::Integer(number)) => Ok(Value::Integer(number)),
        Some(Value::Decimal(number)) => Ok(Value::Integer(number.whole())),
        Some(Value::Float(number)) if number.is_nan() => Err(machine.raise("ValueError", "cannot convert float NaN to integer")),
        Some(Value::Float(number)) if number.abs() < 1.7e38 => Ok(Value::Integer(number.trunc() as i128)),
        Some(Value::Float(_)) => Err(machine.raise("OverflowError", "cannot convert float infinity to integer")),
        _ => {
            for name in ["__int__", "__index__"] {
                if let Some(number) = ops::call_special(machine, &value, name, Vec::new())? {
                    return Ok(number);
                }
            }
            let kind = type_name(machine, &value);
            Err(machine.raise("TypeError", format!("int() argument must be a string, a bytes-like object or a real number, not '{kind}'")))
        }
    }
}

fn float(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let Some(value) = arguments.values.first().cloned() else {
        return Ok(Value::Float(0.0));
    };
    if let Value::Text(text) = &value {
        let cleaned = text.trim().replace('_', "").to_ascii_lowercase();
        let number = match cleaned.trim_start_matches(['+', '-']) {
            "inf" | "infinity" => Some(if cleaned.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY }),
            "nan" => Some(f64::NAN),
            digits if digits.starts_with(|first: char| first.is_ascii_digit() || first == '.') => cleaned.parse().ok(),
            _ => None,
        };
        return match number {
            Some(number) => Ok(Value::Float(number)),
            None => Err(machine.raise("ValueError", format!("could not convert string to float: {}", ops::quoted(text)))),
        };
    }
    if let Some(number) = as_float(&value) {
        return Ok(Value::Float(number));
    }
    if let Some(number) = ops::call_special(machine, &value, "__float__", Vec::new())? {
        return Ok(number);
    }
    let kind = type_name(machine, &value);
    Err(machine.raise("TypeError", format!("float() argument must be a string or a real number, not '{kind}'")))
}

fn decimal(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let value = arguments.get(0, "value").unwrap_or(Value::Integer(0));
    let number = match &value {
        Value::Text(text) => Decimal::parse(text.trim()),
        Value::Float(number) => Decimal::parse(&format!("{number}")),
        other => match plain_number(other) {
            Some(Value::Integer(number)) => Some(Decimal::from_integer(number)),
            Some(Value::Decimal(number)) => Some(number),
            _ => None,
        },
    };
    match number {
        Some(number) => Ok(Value::Decimal(number)),
        None => Err(machine.raise("InvalidOperation", "[<class 'decimal.ConversionSyntax'>]")),
    }
}

fn round(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let value = needed(machine, arguments, 0, "round")?;
    let digits = arguments.get(1, "ndigits").filter(|digits| !digits.is_nullish());
    let places = match &digits {
        Some(digits) => Some(needed_integer(machine, digits)?.clamp(-330, 330) as i32),
        None => None,
    };
    match (plain_number(&value), places) {
        (Some(Value::Integer(number)), Some(places)) if places < 0 => {
            let Some(unit) = 10i128.checked_pow(places.unsigned_abs()) else {
                return Ok(Value::Integer(0));
            };
            let rounded = Decimal { coefficient: number, scale: places.unsigned_abs() }.rounded(0).map_or(0, |number| number.coefficient);
            Ok(Value::Integer(rounded.saturating_mul(unit)))
        }
        (Some(Value::Integer(number)), _) => Ok(Value::Integer(number)),
        (Some(Value::Float(number)), None) => {
            if !number.is_finite() || number.abs() > 1.7e38 {
                return Err(machine.raise("OverflowError", "cannot convert float infinity to integer"));
            }
            Ok(Value::Integer(number.round_ties_even() as i128))
        }
        (Some(Value::Float(number)), Some(places)) if places >= 0 => {
            let places = places as usize;
            Ok(Value::Float(if number.is_finite() { format!("{number:.places$}").parse().unwrap_or(number) } else { number }))
        }
        (Some(Value::Float(number)), Some(places)) => {
            let unit = 10f64.powi(-places);
            Ok(Value::Float((number / unit).round_ties_even() * unit))
        }
        (Some(Value::Decimal(number)), None) => Ok(Value::Integer(number.rounded(0).map_or(0, |number| number.coefficient))),
        (Some(Value::Decimal(number)), Some(places)) => {
            Ok(Value::Decimal(number.rounded(u32::try_from(places).unwrap_or(0)).unwrap_or(number)))
        }
        _ => {
            let more = digits.into_iter().collect();
            if let Some(value) = ops::call_special(machine, &value, "__round__", more)? {
                return Ok(value);
            }
            let kind = type_name(machine, &value);
            Err(machine.raise("TypeError", format!("type {kind} doesn't define __round__ method")))
        }
    }
}

/// Sorts values by their keys, keeping the order of equal ones.
pub(super) fn sorted(machine: &mut Machine<'_>, values: Vec<Value>, key: Option<Value>, is_reversed: bool) -> Done<Vec<Value>> {
    let key = key.filter(|key| !key.is_nullish());
    let mut pairs = Vec::with_capacity(values.len());
    for value in values {
        let by = match &key {
            Some(key) => machine.call(key, Value::Unset, Arguments::of(vec![value.clone()]))?,
            None => value.clone(),
        };
        pairs.push((by, value));
    }
    machine.spend(pairs.len() as u64 * 4)?;
    if is_reversed {
        pairs.reverse();
    }
    let all = |test: fn(&Value) -> bool| pairs.iter().all(|(by, _)| test(by));
    if all(|by| matches!(by, Value::Text(_))) {
        pairs.sort_by(|left, right| left.0.as_text().cmp(&right.0.as_text()));
    } else if all(|by| matches!(by, Value::Integer(_) | Value::Boolean(_))) {
        pairs.sort_by_key(|(by, _)| as_integer(by));
    } else if all(|by| matches!(by, Value::Float(number) if !number.is_nan())) {
        pairs.sort_by(|left, right| as_float(&left.0).partial_cmp(&as_float(&right.0)).unwrap_or(Ordering::Equal));
    } else {
        pairs = merge_sorted(machine, pairs)?;
    }
    if is_reversed {
        pairs.reverse();
    }
    Ok(pairs.into_iter().map(|(_, value)| value).collect())
}

fn merge_sorted(machine: &mut Machine<'_>, mut pairs: Vec<(Value, Value)>) -> Done<Vec<(Value, Value)>> {
    let mut width = 1;
    while width < pairs.len() {
        let mut merged = Vec::with_capacity(pairs.len());
        for run in pairs.chunks(width * 2) {
            let (mut left, mut right) = run.split_at(width.min(run.len()));
            while let (Some(first), Some(second)) = (left.first(), right.first()) {
                machine.spend(1)?;
                if ops::order(machine, &second.0, &first.0)? == Ordering::Less {
                    merged.push(second.clone());
                    right = right.get(1..).unwrap_or_default();
                } else {
                    merged.push(first.clone());
                    left = left.get(1..).unwrap_or_default();
                }
            }
            merged.extend_from_slice(left);
            merged.extend_from_slice(right);
        }
        pairs = merged;
        width *= 2;
    }
    Ok(pairs)
}

fn extreme(machine: &mut Machine<'_>, name: &str, arguments: &Arguments) -> Done<Value> {
    let values = if arguments.values.len() == 1 {
        let only = needed(machine, arguments, 0, name)?;
        machine.values(&only)?
    } else {
        arguments.values.clone()
    };
    let wanted = if name == "max" { Ordering::Greater } else { Ordering::Less };
    let key = arguments.named("key").filter(|key| !key.is_nullish());
    let mut best: Option<(Value, Value)> = None;
    for value in values {
        machine.spend(1)?;
        let by = match &key {
            Some(key) => machine.call(key, Value::Unset, Arguments::of(vec![value.clone()]))?,
            None => value.clone(),
        };
        let is_better = match &best {
            Some((known, _)) => ops::order(machine, &by, known)? == wanted,
            None => true,
        };
        if is_better {
            best = Some((by, value));
        }
    }
    match (best, arguments.named("default")) {
        (Some((_, value)), _) | (None, Some(value)) => Ok(value),
        (None, None) => Err(machine.raise("ValueError", format!("{name}() iterable argument is empty"))),
    }
}

fn map_of(machine: &mut Machine<'_>, arguments: &Arguments, factory: Option<Value>) -> Done<Value> {
    let map = machine.add(Object::Map(Table { factory, ..Table::default() }))?;
    if let Some(from) = arguments.values.first() {
        methods::update(machine, &map, from)?;
    }
    for (name, value) in &arguments.named {
        if let Some(Object::Map(table)) = machine.object_mut(&map) {
            table.set_named(name, value.clone());
        }
    }
    Ok(map)
}

fn bytes_of(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let bytes = match arguments.values.first() {
        None => Vec::new(),
        Some(Value::Text(text)) => text.as_bytes().to_vec(),
        Some(value) if as_integer(value).is_some() => {
            let count = usize::try_from(as_integer(value).unwrap_or(0)).unwrap_or(0);
            machine.check_text_bytes(count)?;
            vec![0; count]
        }
        Some(value) => {
            let value = value.clone();
            if let Some(Object::Bytes(bytes)) = machine.object(&value) {
                bytes.clone()
            } else {
                let mut bytes = Vec::new();
                for value in machine.values(&value)? {
                    match as_integer(&value).and_then(|number| u8::try_from(number).ok()) {
                        Some(byte) => bytes.push(byte),
                        None => return Err(machine.raise("ValueError", "bytes must be in range(0, 256)")),
                    }
                }
                bytes
            }
        }
    };
    machine.add(Object::Bytes(bytes))
}

pub(super) fn report(machine: &mut Machine<'_>, severity: Severity, message: String) {
    machine.host.report(severity, &HostError { message, ..HostError::default() });
}

fn based(number: i128, prefix: &str, digits: String) -> Value {
    Value::text(format!("{}0{prefix}{digits}", if number < 0 { "-" } else { "" }))
}

pub(crate) fn call_builtin(machine: &mut Machine<'_>, name: &'static str, this: Value, arguments: Arguments) -> Done<Value> {
    let mut arguments = arguments;
    if !matches!(this, Value::Unset) {
        arguments.values.insert(0, this);
    }
    let first = arguments.values.first().cloned();
    Ok(match name {
        "len" => {
            let value = needed(machine, &arguments, 0, name)?;
            Value::Integer(length(machine, &value)? as i128)
        }
        "str" => match (&first, arguments.values.len()) {
            (None, _) => Value::text(""),
            (Some(value), 1) => {
                let text = text_of(machine, value)?;
                machine.text(text)?
            }
            (Some(value), _) => methods::call_method(machine, value, &Rc::from("decode"), Arguments::of(arguments.values.split_off(1)))?,
        },
        "repr" | "ascii" => {
            let value = needed(machine, &arguments, 0, name)?;
            let text = repr(machine, &value, 0)?;
            machine.text(text)?
        }
        "int" => integer(machine, &arguments)?,
        "float" => float(machine, &arguments)?,
        "Decimal" => decimal(machine, &arguments)?,
        "bool" => match &first {
            Some(value) => Value::Boolean(machine.is_true(value)?),
            None => Value::Boolean(false),
        },
        "bytes" | "bytearray" => bytes_of(machine, &arguments)?,
        "*bytes*" => {
            let bytes = first.as_ref().and_then(Value::as_text).unwrap_or_default().chars().map(|letter| letter as u32 as u8).collect();
            machine.add(Object::Bytes(bytes))?
        }
        "list" | "deque" => {
            let values = match &first {
                Some(value) => machine.values(value)?,
                None => Vec::new(),
            };
            machine.list(values)?
        }
        "tuple" => {
            let values = match &first {
                Some(value) => machine.values(value)?,
                None => Vec::new(),
            };
            machine.tuple(values)?
        }
        "set" | "frozenset" => {
            let values = match &first {
                Some(value) => machine.values(value)?,
                None => Vec::new(),
            };
            machine.set_of(values)?
        }
        "dict" => map_of(machine, &arguments, None)?,
        "defaultdict" => {
            let factory = first.filter(|factory| !factory.is_nullish());
            arguments.values = arguments.values.split_off(arguments.values.len().min(1));
            map_of(machine, &arguments, factory)?
        }
        "Counter" => {
            let counter = machine.add(Object::Map(Table { factory: Some(Value::Builtin("Counter")), ..Table::default() }))?;
            if let Some(from) = &first {
                methods::count(machine, &counter, from, 1)?;
            }
            for (name, value) in &arguments.named {
                if let Some(Object::Map(table)) = machine.object_mut(&counter) {
                    table.set_named(name, value.clone());
                }
            }
            counter
        }
        "range" => {
            let mut bounds = Vec::new();
            for value in &arguments.values {
                bounds.push(needed_integer(machine, value)?);
            }
            let (start, end, step) = match bounds.as_slice() {
                [end] => (0, *end, 1),
                [start, end] => (*start, *end, 1),
                [start, end, step] => (*start, *end, *step),
                _ => return Err(machine.raise("TypeError", "range expected at least 1 argument, got 0")),
            };
            if step == 0 {
                return Err(machine.raise("ValueError", "range() arg 3 must not be zero"));
            }
            machine.add(Object::Range { start, end, step })?
        }
        "slice" => {
            let bound = |at: usize| arguments.values.get(at).cloned().unwrap_or(Value::Null);
            let slice = if arguments.values.len() == 1 { (Value::Null, bound(0), Value::Null) } else { (bound(0), bound(1), bound(2)) };
            machine.add(Object::Slice(slice.0, slice.1, slice.2))?
        }
        "object" => machine.add(Object::Instance(crate::machine::Instance::default()))?,
        "type" => class_of(machine, &needed(machine, &arguments, 0, name)?),
        "abs" => {
            let value = needed(machine, &arguments, 0, name)?;
            match plain_number(&value) {
                Some(Value::Integer(number)) => Value::Integer(number.saturating_abs()),
                Some(Value::Float(number)) => Value::Float(number.abs()),
                Some(Value::Decimal(number)) => Value::Decimal(Decimal { coefficient: number.coefficient.saturating_abs(), scale: number.scale }),
                _ => match ops::call_special(machine, &value, "__abs__", Vec::new())? {
                    Some(value) => value,
                    None => {
                        let kind = type_name(machine, &value);
                        return Err(machine.raise("TypeError", format!("bad operand type for abs(): '{kind}'")));
                    }
                },
            }
        }
        "all" | "any" => {
            let value = needed(machine, &arguments, 0, name)?;
            let iterator = machine.iterate(&value)?;
            let looks_for = name == "any";
            while let Some(value) = machine.next(&iterator)? {
                machine.spend(1)?;
                if machine.is_true(&value)? == looks_for {
                    return Ok(Value::Boolean(looks_for));
                }
            }
            Value::Boolean(!looks_for)
        }
        "sum" => {
            let value = needed(machine, &arguments, 0, name)?;
            let mut total = arguments.get(1, "start").unwrap_or(Value::Integer(0));
            for value in machine.values(&value)? {
                machine.spend(1)?;
                total = ops::binary(machine, Binary::Add, total, value, false)?;
            }
            total
        }
        "min" | "max" => extreme(machine, name, &arguments)?,
        "round" => round(machine, &arguments)?,
        "divmod" => {
            let (left, right) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            let quotient = ops::binary(machine, Binary::FloorDivide, left.clone(), right.clone(), false)?;
            let remainder = ops::binary(machine, Binary::Remainder, left, right, false)?;
            machine.tuple(vec![quotient, remainder])?
        }
        "pow" => {
            let (base, exponent) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            match arguments.get(2, "mod") {
                Some(modulus) if !modulus.is_nullish() => {
                    let (base, exponent, modulus) = (needed_integer(machine, &base)?, needed_integer(machine, &exponent)?, needed_integer(machine, &modulus)?);
                    if modulus == 0 || exponent < 0 || modulus.unsigned_abs() > u128::from(u64::MAX) {
                        return Err(machine.raise("ValueError", "pow() with three arguments needs a modulus from 1 to 2^64 and no negative exponent"));
                    }
                    let mut result = 1i128.rem_euclid(modulus);
                    let mut square = base.rem_euclid(modulus);
                    let mut left = exponent;
                    while left > 0 {
                        if left & 1 == 1 {
                            result = (result as u128 * square as u128 % modulus.unsigned_abs()) as i128;
                        }
                        square = (square as u128 * square as u128 % modulus.unsigned_abs()) as i128;
                        left >>= 1;
                    }
                    Value::Integer(result)
                }
                _ => ops::binary(machine, Binary::Power, base, exponent, false)?,
            }
        }
        "bin" | "oct" | "hex" => {
            let value = needed(machine, &arguments, 0, name)?;
            let number = needed_integer(machine, &value)?;
            let size = number.unsigned_abs();
            match name {
                "bin" => based(number, "b", format!("{size:b}")),
                "oct" => based(number, "o", format!("{size:o}")),
                _ => based(number, "x", format!("{size:x}")),
            }
        }
        "chr" => {
            let value = needed(machine, &arguments, 0, name)?;
            match u32::try_from(needed_integer(machine, &value)?).ok().and_then(char::from_u32) {
                Some(letter) => Value::text(letter.to_string()),
                None => return Err(machine.raise("ValueError", "chr() arg not in range(0x110000)")),
            }
        }
        "ord" => {
            let value = needed(machine, &arguments, 0, name)?;
            let mut letters = value.as_text().unwrap_or_default().chars();
            match (letters.next(), letters.next(), machine.object(&value)) {
                (Some(letter), None, _) => Value::Integer(i128::from(letter as u32)),
                (_, _, Some(Object::Bytes(bytes))) if bytes.len() == 1 => Value::Integer(i128::from(bytes.first().copied().unwrap_or(0))),
                _ => return Err(machine.raise("TypeError", "ord() expected a character")),
            }
        }
        "sorted" => {
            let value = needed(machine, &arguments, 0, name)?;
            let values = machine.values(&value)?;
            let is_reversed = match arguments.named("reverse") {
                Some(value) => machine.is_true(&value)?,
                None => false,
            };
            let values = sorted(machine, values, arguments.named("key"), is_reversed)?;
            machine.list(values)?
        }
        "reversed" => {
            let value = needed(machine, &arguments, 0, name)?;
            if let (Value::Object(list), Some(Object::List(_))) = (&value, machine.object(&value)) {
                return machine.add(Object::Iterator(Iteration::List { list: *list, at: 0, step: Order::Backward }));
            }
            if let Some(iterator) = ops::call_special(machine, &value, "__reversed__", Vec::new())? {
                return Ok(iterator);
            }
            let mut values = machine.values(&value)?;
            values.reverse();
            machine.add(Object::Iterator(Iteration::Values { values, at: 0 }))?
        }
        "enumerate" => {
            let value = needed(machine, &arguments, 0, name)?;
            let inner = machine.iterate(&value)?;
            let next = arguments.get(1, "start").as_ref().and_then(as_integer).unwrap_or(0);
            machine.add(Object::Iterator(Iteration::Enumerate { inner, next }))?
        }
        "zip" => {
            let mut inner = Vec::new();
            for value in &arguments.values {
                inner.push(machine.iterate(value)?);
            }
            machine.add(Object::Iterator(Iteration::Zip { inner }))?
        }
        "map" => {
            let function = needed(machine, &arguments, 0, name)?;
            let mut inner = Vec::new();
            for value in arguments.values.iter().skip(1) {
                inner.push(machine.iterate(value)?);
            }
            machine.add(Object::Iterator(Iteration::Map { function, inner }))?
        }
        "filter" => {
            let (function, value) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            let inner = machine.iterate(&value)?;
            machine.add(Object::Iterator(Iteration::Filter { function, inner }))?
        }
        "iter" => {
            let value = needed(machine, &arguments, 0, name)?;
            machine.iterate(&value)?
        }
        "next" => {
            let value = needed(machine, &arguments, 0, name)?;
            if !matches!(machine.object(&value), Some(Object::Iterator(_) | Object::Generator(_) | Object::Instance(_))) {
                let kind = type_name(machine, &value);
                return Err(machine.raise("TypeError", format!("'{kind}' object is not an iterator")));
            }
            match (machine.next(&value)?, arguments.values.get(1)) {
                (Some(value), _) => value,
                (None, Some(default)) => default.clone(),
                (None, None) => return Err(machine.raise("StopIteration", "")),
            }
        }
        "isinstance" => {
            let (value, types) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            Value::Boolean(is_instance(machine, &value, &types)?)
        }
        "issubclass" => {
            let (value, wanted) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            let wanted = if matches!(machine.object(&wanted), Some(Object::Tuple(_))) { machine.values(&wanted)? } else { vec![wanted] };
            Value::Boolean(wanted.iter().any(|wanted| match (&value, wanted) {
                (_, Value::Builtin("object")) => true,
                (Value::Object(class), Value::Object(wanted)) => extends(machine, *class, *wanted),
                (Value::Builtin("bool"), Value::Builtin("int")) => true,
                (value, wanted) => value.is_same(wanted),
            }))
        }
        "callable" => {
            let value = needed(machine, &arguments, 0, name)?;
            Value::Boolean(match machine.object(&value) {
                Some(Object::Function(_) | Object::Class(_)) => true,
                Some(Object::Instance(_)) => ops::special(machine, &value, "__call__").is_some(),
                _ => matches!(value, Value::Builtin(_) | Value::Method(_)),
            })
        }
        "getattr" | "hasattr" => {
            let (object, attribute) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            let attribute: Rc<str> = Rc::from(attribute.as_text().unwrap_or_default());
            let found = ops::find_attribute(machine, &object, &attribute)?;
            if name == "hasattr" {
                return Ok(Value::Boolean(found.is_some()));
            }
            match (found, arguments.values.get(2)) {
                (Some(value), _) => value,
                (None, Some(default)) => default.clone(),
                (None, None) => ops::get_attribute(machine, &object, &attribute)?,
            }
        }
        "setattr" => {
            let (object, attribute) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            let value = needed(machine, &arguments, 2, name)?;
            ops::set_attribute(machine, &object, &Rc::from(attribute.as_text().unwrap_or_default()), value)?;
            Value::Null
        }
        "delattr" => {
            let (object, attribute) = (needed(machine, &arguments, 0, name)?, needed(machine, &arguments, 1, name)?);
            ops::delete_attribute(machine, &object, &Rc::from(attribute.as_text().unwrap_or_default()))?;
            Value::Null
        }
        "vars" => {
            let value = needed(machine, &arguments, 0, name)?;
            ops::get_attribute(machine, &value, &Rc::from("__dict__"))?
        }
        "dir" => {
            let value = needed(machine, &arguments, 0, name)?;
            let mut names: Vec<String> = methods::names(machine, &value).iter().map(|name| (*name).to_owned()).collect();
            if let Some(Object::Instance(crate::machine::Instance { fields, .. }) | Object::Module { fields, .. }) = machine.object(&value) {
                names.extend(fields.iter().filter_map(|(_, name, _)| name.as_text().map(str::to_owned)));
            }
            names.sort();
            machine.list(names.into_iter().map(Value::text).collect())?
        }
        "id" => match needed(machine, &arguments, 0, name)? {
            Value::Object(at) => Value::Integer(i128::from(at) + 1),
            other => hash(machine, &other)?,
        },
        "hash" => {
            let value = needed(machine, &arguments, 0, name)?;
            hash(machine, &value)?
        }
        "format" => {
            let value = needed(machine, &arguments, 0, name)?;
            let specification = arguments.values.get(1).and_then(Value::as_text).unwrap_or_default().to_owned();
            let text = formats::format_value(machine, &value, &specification)?;
            machine.text(text)?
        }
        "print" => {
            let mut parts = Vec::new();
            for value in &arguments.values {
                parts.push(text_of(machine, value)?);
            }
            let separator = arguments.named("sep").and_then(|value| value.as_text().map(str::to_owned)).unwrap_or_else(|| " ".to_owned());
            report(machine, Severity::Log, parts.join(&separator));
            Value::Null
        }
        "property" => property(needed(machine, &arguments, 0, name)?),
        "staticmethod" => Value::Method(Rc::new((needed(machine, &arguments, 0, name)?, Rc::from("*static*")))),
        "classmethod" => Value::Method(Rc::new((needed(machine, &arguments, 0, name)?, Rc::from("*class*")))),
        "object.__init__" => Value::Null,
        "exception.__init__" => {
            let object = needed(machine, &arguments, 0, name)?;
            let given = machine.tuple(arguments.values.split_off(1))?;
            if let Some(Object::Instance(instance)) = machine.object_mut(&object) {
                instance.fields.set_named("args", given);
                for (name, value) in arguments.named {
                    instance.fields.set_named(&name, value);
                }
            }
            Value::Null
        }
        "object.__str__" => {
            let object = needed(machine, &arguments, 0, name)?;
            let text = ops::plain_text(machine, &object)?;
            machine.text(text)?
        }
        "object.__repr__" => {
            let object = needed(machine, &arguments, 0, name)?;
            let text = ops::plain_repr(machine, &object, 0)?;
            machine.text(text)?
        }
        "object.with_traceback" => needed(machine, &arguments, 0, name)?,
        "Ellipsis" | "NotImplemented" => return Err(machine.raise("TypeError", format!("'{name}' object is not callable"))),
        _ => modules::call(machine, name, arguments)?,
    })
}

fn hash(machine: &mut Machine<'_>, value: &Value) -> Done<Value> {
    let key = ops::key(machine, value)?;
    if let Key::Integer(number) = key {
        return Ok(Value::Integer(number));
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in format!("{key:?}").bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    Ok(Value::Integer(i128::from(hash.cast_signed())))
}

/// The function a class member is, for `functools` and `copy`.
pub(super) fn member(machine: &Machine<'_>, value: &Value, name: &str) -> Option<Value> {
    match machine.object(value) {
        Some(Object::Instance(instance)) => class_chain_get(machine, instance.parent?, name).map(|(value, _)| value),
        _ => None,
    }
}
