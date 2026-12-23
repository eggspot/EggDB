//! JavaScript's conversions, operators and properties.

use super::{builtins, methods, prototype};
use crate::machine::tree::{Binary, Unary};
use crate::machine::{Arguments, Done, Instance, Iteration, Key, Machine, Object, Ref, Table, Value};
use crate::pattern::{Spans, group_text};
use crate::text::number_text;
use std::cmp::Ordering;
use std::rc::Rc;

const MOST_LINKS: usize = 1000;
const MOST_LENGTH: usize = 1 << 24;

pub(super) const ITERATOR: &str = "@@iterator";
const TO_PRIMITIVE: &str = "@@toPrimitive";
const MOST_SAFE: f64 = 9_007_199_254_740_991.0;

/// What a property's name is when a value is written between brackets.
pub(super) fn property_name(machine: &mut Machine<'_>, key: &Value) -> Done<Rc<str>> {
    match key {
        Value::Text(text) => Ok(Rc::clone(text)),
        key => Ok(Rc::from(text_of(machine, key)?)),
    }
}

/// The place in an array `name` stands for.
pub(super) fn place(name: &str) -> Option<usize> {
    let is_plain = name == "0" || (!name.starts_with('0') && !name.is_empty() && name.bytes().all(|digit| digit.is_ascii_digit()));
    is_plain.then(|| name.parse().ok()).flatten()
}

fn whole_place(number: f64) -> Option<usize> {
    (number >= 0.0 && number.fract() == 0.0 && number < 4_294_967_295.0).then_some(number as usize)
}

/// How many UTF-16 units a text has.
pub(super) fn length(text: &str) -> usize {
    if text.is_ascii() { text.len() } else { text.chars().map(char::len_utf16).sum() }
}

/// The text between two places counted in UTF-16 units.
pub(super) fn part(text: &str, from: usize, to: usize) -> &str {
    if to <= from {
        return "";
    }
    if text.is_ascii() {
        return text.get(from.min(text.len())..to.min(text.len())).unwrap_or_default();
    }
    text.get(byte_place(text, from)..byte_place(text, to)).unwrap_or_default()
}

/// Where the UTF-16 unit `at` is in the text's bytes.
pub(super) fn byte_place(text: &str, at: usize) -> usize {
    if text.is_ascii() {
        return at.min(text.len());
    }
    let mut units = 0;
    for (byte, letter) in text.char_indices() {
        if units >= at {
            return byte;
        }
        units += letter.len_utf16();
    }
    text.len()
}

pub(crate) fn key(value: &Value) -> Key {
    match value {
        Value::Undefined | Value::Unset => Key::Undefined,
        Value::Null => Key::Null,
        Value::Boolean(value) => Key::Boolean(*value),
        Value::Integer(value) => Key::Integer(*value),
        Value::Float(value) if *value == 0.0 => Key::Float(0),
        Value::Float(value) if value.is_nan() => Key::Float(f64::NAN.to_bits()),
        Value::Float(value) => Key::Float(value.to_bits()),
        Value::Decimal(value) => Key::Float(value.number().to_bits()),
        Value::Text(text) => Key::Text(Rc::clone(text)),
        Value::Builtin(name) => Key::Name(name),
        Value::Method(bound) => Key::Many(vec![key(&bound.0), Key::Text(Rc::clone(&bound.1))]),
        Value::Object(at) => Key::Object(*at),
    }
}

pub(crate) fn type_of(machine: &Machine<'_>, value: &Value) -> &'static str {
    match value {
        Value::Undefined | Value::Unset => "undefined",
        Value::Null => "object",
        Value::Boolean(_) => "boolean",
        Value::Integer(_) => "bigint",
        Value::Float(_) | Value::Decimal(_) => "number",
        Value::Text(text) if text.starts_with("@@") => "symbol",
        Value::Text(_) => "string",
        Value::Builtin(name) if matches!(*name, "Math" | "JSON" | "Reflect") => "object",
        Value::Builtin(_) | Value::Method(_) => "function",
        Value::Object(_) if matches!(machine.object(value), Some(Object::Function(_))) => "function",
        Value::Object(_) => "object",
    }
}

pub(super) fn is_callable(machine: &Machine<'_>, value: &Value) -> bool {
    type_of(machine, value) == "function"
}

/// A short form of a value for messages.
pub(crate) fn shown(machine: &Machine<'_>, value: &Value) -> String {
    match value {
        Value::Undefined | Value::Unset => "undefined".to_owned(),
        Value::Null => "null".to_owned(),
        Value::Boolean(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        Value::Float(value) => number_text(*value, false),
        Value::Decimal(value) => value.text(),
        Value::Text(text) => format!("\"{}\"", text.chars().take(80).collect::<String>()),
        Value::Builtin(name) => (*name).to_owned(),
        Value::Method(bound) => bound.1.to_string(),
        Value::Object(_) => match machine.object(value) {
            Some(Object::Function(function)) if !function.code.name.0.is_empty() => function.code.name.0.to_string(),
            Some(Object::Function(_)) => "(intermediate value)".to_owned(),
            Some(Object::List(_)) => "[object Array]".to_owned(),
            _ => "#<Object>".to_owned(),
        },
    }
}

/// The number a text stands for, as `Number(text)` reads it.
pub(super) fn text_number(text: &str) -> f64 {
    let text = text.trim();
    if text.is_empty() {
        return 0.0;
    }
    let based = |digits: &str, radix: u32| {
        let digits: Option<Vec<u32>> = digits.chars().map(|digit| digit.to_digit(radix)).collect();
        match digits {
            Some(digits) if !digits.is_empty() => digits.iter().fold(0.0, |number, digit| number * f64::from(radix) + f64::from(*digit)),
            _ => f64::NAN,
        }
    };
    match text.get(..2) {
        Some("0x" | "0X") => return based(&text[2..], 16),
        Some("0o" | "0O") => return based(&text[2..], 8),
        Some("0b" | "0B") => return based(&text[2..], 2),
        _ => {}
    }
    match text {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if text.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E')) => text.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

pub(super) fn number_of(machine: &mut Machine<'_>, value: &Value) -> Done<f64> {
    Ok(match value {
        Value::Undefined | Value::Unset => f64::NAN,
        Value::Null => 0.0,
        Value::Boolean(value) => f64::from(u8::from(*value)),
        Value::Float(value) => *value,
        Value::Decimal(value) => value.number(),
        Value::Text(text) => text_number(text),
        Value::Integer(_) => return Err(machine.raise("TypeError", "Cannot convert a BigInt value to a number")),
        Value::Builtin(_) | Value::Method(_) => f64::NAN,
        Value::Object(_) => {
            let plain = primitive(machine, value, false)?;
            number_of(machine, &plain)?
        }
    })
}

/// A number rounded toward zero, with what isn't a number as 0.
pub(super) fn whole_of(machine: &mut Machine<'_>, value: &Value) -> Done<f64> {
    let number = number_of(machine, value)?;
    Ok(if number.is_nan() { 0.0 } else { number.trunc() })
}

pub(super) fn to_int32(number: f64) -> i32 {
    if !number.is_finite() {
        return 0;
    }
    number.trunc().rem_euclid(4_294_967_296.0) as u32 as i32
}

pub(crate) fn text_of(machine: &mut Machine<'_>, value: &Value) -> Done<String> {
    Ok(match value {
        Value::Text(text) => text.to_string(),
        Value::Object(_) => {
            let plain = primitive(machine, value, true)?;
            text_of(machine, &plain)?
        }
        Value::Builtin(name) => format!("function {name}() {{ [native code] }}"),
        Value::Method(bound) => format!("function {}() {{ [native code] }}", bound.1),
        value => shown(machine, value),
    })
}

/// The value without its object: what `valueOf` or `toString` gives.
fn primitive(machine: &mut Machine<'_>, value: &Value, wants_text: bool) -> Done<Value> {
    if !matches!(value, Value::Object(_)) {
        return Ok(value.clone());
    }
    if let Some(convert) = find(machine, value, TO_PRIMITIVE)? {
        let hint = Value::text(if wants_text { "string" } else { "number" });
        return machine.call(&convert, value.clone(), Arguments::of(vec![hint]));
    }
    let order = if wants_text { ["toString", "valueOf"] } else { ["valueOf", "toString"] };
    for name in order {
        let (function, this) = load_method(machine, value, &Rc::from(name))?;
        if !is_callable(machine, &function) {
            continue;
        }
        let answer = machine.call(&function, this, Arguments::default())?;
        if !matches!(answer, Value::Object(_)) {
            return Ok(answer);
        }
    }
    Err(machine.raise("TypeError", "Cannot convert object to primitive value"))
}

/// The value without its object, for `+` and `==`: a date gives its text there.
fn default_primitive(machine: &mut Machine<'_>, value: &Value) -> Done<Value> {
    let is_date = matches!(machine.object(value), Some(Object::Date(_)));
    primitive(machine, value, is_date)
}

fn big_operation(machine: &mut Machine<'_>, op: Binary, left: i128, right: i128) -> Done<Value> {
    let shift = |by: i128| u32::try_from(by).ok().filter(|by| *by < 127);
    let result = match op {
        Binary::Add => left.checked_add(right),
        Binary::Subtract => left.checked_sub(right),
        Binary::Multiply => left.checked_mul(right),
        Binary::Divide | Binary::Remainder if right == 0 => return Err(machine.raise("RangeError", "Division by zero")),
        Binary::Divide => left.checked_div(right),
        Binary::Remainder => left.checked_rem(right),
        Binary::Power if right < 0 => return Err(machine.raise("RangeError", "Exponent must be non-negative")),
        Binary::Power => u32::try_from(right).ok().and_then(|right| left.checked_pow(right)),
        Binary::BitAnd => Some(left & right),
        Binary::BitOr => Some(left | right),
        Binary::BitXor => Some(left ^ right),
        Binary::ShiftLeft if right >= 0 => shift(right).and_then(|by| left.checked_mul(1i128 << by)),
        Binary::ShiftLeft => Some(left >> shift(-right).unwrap_or(127)),
        Binary::ShiftRight if right >= 0 => Some(left >> shift(right).unwrap_or(127)),
        Binary::ShiftRight => shift(-right).and_then(|by| left.checked_mul(1i128 << by)),
        _ => return Err(machine.raise("TypeError", "BigInts have no unsigned right shift, use >> instead")),
    };
    match result {
        Some(result) => Ok(Value::Integer(result)),
        None => Err(machine.raise("RangeError", "a BigInt has more digits than EggDB's JavaScript keeps (38)")),
    }
}

pub(super) fn strictly_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Undefined | Value::Unset, Value::Undefined | Value::Unset) => true,
        _ => left.is_same(right),
    }
}

fn loosely_equal(machine: &mut Machine<'_>, left: &Value, right: &Value) -> Done<bool> {
    if left.is_nullish() || right.is_nullish() {
        return Ok(left.is_nullish() && right.is_nullish());
    }
    let is_object = |value: &Value| matches!(value, Value::Object(_) | Value::Builtin(_) | Value::Method(_));
    Ok(match (left, right) {
        _ if is_object(left) && is_object(right) => left.is_same(right),
        (Value::Text(_), Value::Text(_)) | (Value::Boolean(_), Value::Boolean(_)) | (Value::Integer(_), Value::Integer(_)) => left.is_same(right),
        (Value::Integer(big), other) | (other, Value::Integer(big)) if !is_object(other) => number_of(machine, other)? == *big as f64,
        _ if is_object(left) => {
            let left = default_primitive(machine, left)?;
            !is_object(&left) && loosely_equal(machine, &left, right)?
        }
        _ if is_object(right) => {
            let right = default_primitive(machine, right)?;
            !is_object(&right) && loosely_equal(machine, left, &right)?
        }
        _ => number_of(machine, left)? == number_of(machine, right)?,
    })
}

fn compared(machine: &mut Machine<'_>, left: &Value, right: &Value) -> Done<Option<Ordering>> {
    let (left, right) = (primitive(machine, left, false)?, primitive(machine, right, false)?);
    Ok(match (&left, &right) {
        (Value::Text(left), Value::Text(right)) => Some(left.encode_utf16().cmp(right.encode_utf16())),
        (Value::Integer(left), Value::Integer(right)) => Some(left.cmp(right)),
        (Value::Integer(left), right) => (*left as f64).partial_cmp(&number_of(machine, right)?),
        (left, Value::Integer(right)) => number_of(machine, left)?.partial_cmp(&(*right as f64)),
        (left, right) => number_of(machine, left)?.partial_cmp(&number_of(machine, right)?),
    })
}

pub(crate) fn binary(machine: &mut Machine<'_>, op: Binary, left: Value, right: Value) -> Done<Value> {
    let ordered = |wanted: fn(Ordering) -> bool, order: Option<Ordering>| Value::Boolean(order.is_some_and(wanted));
    match op {
        Binary::StrictEqual => return Ok(Value::Boolean(strictly_equal(&left, &right))),
        Binary::StrictNotEqual => return Ok(Value::Boolean(!strictly_equal(&left, &right))),
        Binary::Equal | Binary::Is => return loosely_equal(machine, &left, &right).map(Value::Boolean),
        Binary::NotEqual | Binary::IsNot => return loosely_equal(machine, &left, &right).map(|same| Value::Boolean(!same)),
        Binary::Less => return compared(machine, &left, &right).map(|order| ordered(Ordering::is_lt, order)),
        Binary::LessOrEqual => return compared(machine, &left, &right).map(|order| ordered(Ordering::is_le, order)),
        Binary::Greater => return compared(machine, &left, &right).map(|order| ordered(Ordering::is_gt, order)),
        Binary::GreaterOrEqual => return compared(machine, &left, &right).map(|order| ordered(Ordering::is_ge, order)),
        Binary::In | Binary::NotIn => {
            if !matches!(right, Value::Object(_)) {
                let shown = shown(machine, &right);
                return Err(machine.raise("TypeError", format!("Cannot use 'in' operator to search in {shown}")));
            }
            let name = property_name(machine, &left)?;
            return Ok(Value::Boolean(has_property(machine, &right, &name)));
        }
        Binary::InstanceOf => return is_instance(machine, &left, &right).map(Value::Boolean),
        _ => {}
    }
    let (left, right) = if op == Binary::Add {
        let (left, right) = (default_primitive(machine, &left)?, default_primitive(machine, &right)?);
        let is_text = |value: &Value| matches!(value, Value::Text(_) | Value::Builtin(_) | Value::Method(_));
        if is_text(&left) || is_text(&right) {
            let mut text = text_of(machine, &left)?;
            text.push_str(&text_of(machine, &right)?);
            return machine.text(text);
        }
        (left, right)
    } else {
        (primitive(machine, &left, false)?, primitive(machine, &right, false)?)
    };
    match (&left, &right) {
        (Value::Integer(left), Value::Integer(right)) => return big_operation(machine, op, *left, *right),
        (Value::Integer(_), _) | (_, Value::Integer(_)) => {
            return Err(machine.raise("TypeError", "Cannot mix BigInt and other types, use explicit conversions"));
        }
        _ => {}
    }
    let (left, right) = (number_of(machine, &left)?, number_of(machine, &right)?);
    Ok(Value::Float(match op {
        Binary::Add => left + right,
        Binary::Subtract => left - right,
        Binary::Multiply => left * right,
        Binary::Divide => left / right,
        Binary::Remainder => left % right,
        Binary::Power if right.is_nan() || (left.abs() == 1.0 && right.is_infinite()) => f64::NAN,
        Binary::Power => left.powf(right),
        Binary::BitAnd => f64::from(to_int32(left) & to_int32(right)),
        Binary::BitOr => f64::from(to_int32(left) | to_int32(right)),
        Binary::BitXor => f64::from(to_int32(left) ^ to_int32(right)),
        Binary::ShiftLeft => f64::from(to_int32(left).wrapping_shl(to_int32(right) as u32)),
        Binary::ShiftRight => f64::from(to_int32(left).wrapping_shr(to_int32(right) as u32)),
        Binary::ShiftRightUnsigned => f64::from((to_int32(left) as u32).wrapping_shr(to_int32(right) as u32)),
        _ => f64::NAN,
    }))
}

pub(crate) fn unary(machine: &mut Machine<'_>, op: Unary, value: Value) -> Done<Value> {
    if op == Unary::TypeOf {
        return Ok(Value::text(type_of(machine, &value)));
    }
    if op == Unary::Void {
        return Ok(Value::Undefined);
    }
    let value = primitive(machine, &value, false)?;
    if let Value::Integer(number) = value {
        return match op {
            Unary::Negate => Ok(Value::Integer(-number)),
            Unary::Invert => Ok(Value::Integer(!number)),
            _ => Ok(value),
        };
    }
    let number = number_of(machine, &value)?;
    Ok(Value::Float(match op {
        Unary::Negate => -number,
        Unary::Invert => f64::from(!to_int32(number)),
        _ => number,
    }))
}

fn is_instance(machine: &mut Machine<'_>, value: &Value, class: &Value) -> Done<bool> {
    if !is_callable(machine, class) {
        return Err(machine.raise("TypeError", "Right-hand side of 'instanceof' is not callable"));
    }
    if let Value::Builtin(name) = class {
        let kind = kind_of(machine, value);
        if *name == "Object" {
            return Ok(matches!(value, Value::Object(_) | Value::Method(_) | Value::Builtin(_)));
        }
        if kind == *name {
            return Ok(true);
        }
    }
    let wanted = prototype_of_constructor(machine, class)?;
    let mut above = parent_of(machine, value);
    for _ in 0..MOST_LINKS {
        match above {
            Some(at) if at == wanted => return Ok(true),
            Some(at) => above = parent_of(machine, &Value::Object(at)),
            None => break,
        }
    }
    Ok(false)
}

fn parent_of(machine: &Machine<'_>, value: &Value) -> Option<Ref> {
    match machine.object(value) {
        Some(Object::Instance(instance)) => instance.parent,
        _ => None,
    }
}

/// The constructor a value belongs to by its kind.
pub(super) fn kind_of(machine: &Machine<'_>, value: &Value) -> &'static str {
    match value {
        Value::Text(text) if text.starts_with("@@") => "Symbol",
        Value::Text(_) => "String",
        Value::Float(_) | Value::Decimal(_) => "Number",
        Value::Integer(_) => "BigInt",
        Value::Boolean(_) => "Boolean",
        Value::Builtin(_) | Value::Method(_) => "Function",
        Value::Undefined | Value::Unset | Value::Null => "",
        Value::Object(_) => match machine.object(value) {
            Some(Object::List(_) | Object::Tuple(_) | Object::Match { .. }) => "Array",
            Some(Object::Map(_)) => "Map",
            Some(Object::Set(_)) => "Set",
            Some(Object::Function(_)) => "Function",
            Some(Object::Date(_)) => "Date",
            Some(Object::Pattern { .. }) => "RegExp",
            Some(Object::Bytes(_)) => "Uint8Array",
            Some(Object::Generator(_) | Object::Iterator(_)) => "Iterator",
            _ => "Object",
        },
    }
}

/// The object instances of `constructor` take their methods from.
pub(crate) fn prototype_of_constructor(machine: &mut Machine<'_>, constructor: &Value) -> Done<Ref> {
    if let Value::Builtin(name) = constructor {
        return Ok(prototype(machine, name));
    }
    let known = match machine.object(constructor) {
        Some(Object::Function(function)) => Some(function.prototype),
        _ => None,
    };
    match known {
        Some(Some(prototype)) => Ok(prototype),
        Some(None) => {
            let made = machine.add(Object::Instance(Instance::default()))?;
            let Value::Object(at) = made else {
                return Err(machine.raise("TypeError", "the prototype is not an object"));
            };
            if let Some(Object::Instance(instance)) = machine.heap.get_mut(at) {
                instance.fields.set_named("constructor", constructor.clone());
            }
            if let Some(Object::Function(function)) = machine.object_mut(constructor) {
                function.prototype = Some(at);
            }
            Ok(at)
        }
        None => {
            let shown = shown(machine, constructor);
            Err(machine.raise("TypeError", format!("Class extends value {shown} is not a constructor or null")))
        }
    }
}

/// A field somewhere along the chain of prototypes, as it is stored.
fn chain_get(machine: &Machine<'_>, from: Ref, name: &str) -> Option<Value> {
    let mut at = Some(from);
    for _ in 0..MOST_LINKS {
        let Some(Object::Instance(instance)) = machine.heap.get(at?) else {
            return None;
        };
        if let Some(value) = instance.fields.named(name) {
            return Some(value.clone());
        }
        at = instance.parent;
    }
    None
}

/// Runs a getter; any other value is itself.
fn read(machine: &mut Machine<'_>, stored: Value, this: &Value) -> Done<Value> {
    if let Value::Method(bound) = &stored
        && &*bound.1 == "*property*"
    {
        return machine.call(&bound.0, this.clone(), Arguments::default());
    }
    Ok(stored)
}

/// The names of the built-in classes a built-in object along `value`'s prototypes stands for.
fn built_in_above(machine: &Machine<'_>, value: &Value) -> Vec<&'static str> {
    let mut found = Vec::new();
    let mut at = match value {
        Value::Object(at) => Some(*at),
        _ => None,
    };
    for _ in 0..MOST_LINKS {
        let Some(here) = at else {
            break;
        };
        found.extend(builtins::CLASSES.iter().copied().find(|class| {
            machine.builtin_objects.get(format!("{class}.prototype").as_str()).is_some_and(|known| *known == here)
        }));
        at = parent_of(machine, &Value::Object(here));
    }
    found
}

/// A property of an object that isn't an array's place, or `None`.
pub(super) fn find(machine: &mut Machine<'_>, object: &Value, name: &str) -> Done<Option<Value>> {
    let stored = match machine.object(object) {
        Some(Object::Instance(_)) => match object {
            Value::Object(at) => chain_get(machine, *at, name),
            _ => None,
        },
        Some(Object::Function(function)) => {
            let own = function.fields.named(name).cloned();
            match (own, function.parent.clone()) {
                (Some(value), _) => Some(value),
                (None, Some(parent)) if !parent.is_nullish() && !matches!(name, "prototype" | "name" | "length") => return find(machine, &parent, name),
                _ => None,
            }
        }
        Some(Object::Module { name: "globalThis", .. }) => machine.globals.get(name).cloned().or_else(|| builtins::named(name)),
        Some(Object::Module { fields, .. }) => fields.named(name).cloned(),
        _ => None,
    };
    if let Some(stored) = stored {
        return read(machine, stored, object).map(Some);
    }
    if let Some(value) = builtins::member(machine, object, name)? {
        return Ok(Some(value));
    }
    let kind = kind_of(machine, object);
    let mut kinds = if kind == "Object" { built_in_above(machine, object) } else { vec![kind] };
    kinds.push("Object");
    for kind in kinds {
        if let Some(own) = machine.builtin_objects.get(format!("{kind}.prototype").as_str()).copied()
            && let Some(Object::Instance(instance)) = machine.heap.get(own)
            && let Some(value) = instance.fields.named(name).cloned()
        {
            return read(machine, value, object).map(Some);
        }
        if methods::has(kind, name) {
            return Ok(Some(Value::Method(Rc::new((object.clone(), Rc::from(name))))));
        }
    }
    Ok(None)
}

fn no_properties(machine: &mut Machine<'_>, object: &Value, what: &str, name: &str) -> crate::machine::Throw {
    let shown = shown(machine, object);
    machine.raise("TypeError", format!("Cannot {what} properties of {shown} ({what}ing '{name}')").replace("seting", "setting"))
}

pub(crate) fn get_attribute(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>) -> Done<Value> {
    if object.is_nullish() {
        return Err(no_properties(machine, object, "read", name));
    }
    let held = match (object, machine.object(object)) {
        (Value::Text(text), _) if &**name == "length" => {
            let text = Rc::clone(text);
            machine.spend(text.len() as u64 / 256)?;
            Some(Value::Float(length(&text) as f64))
        }
        (Value::Text(text), _) => place(name).map(|at| letter_at(text, at)),
        (_, Some(Object::List(values) | Object::Tuple(values))) if &**name == "length" => Some(Value::Float(values.len() as f64)),
        (_, Some(Object::List(values) | Object::Tuple(values))) => place(name).map(|at| values.get(at).cloned().unwrap_or(Value::Undefined)),
        (_, Some(Object::Bytes(bytes))) if matches!(&**name, "length" | "byteLength") => Some(Value::Float(bytes.len() as f64)),
        (_, Some(Object::Bytes(bytes))) => place(name).map(|at| bytes.get(at).map_or(Value::Undefined, |byte| Value::Float(f64::from(*byte)))),
        (_, Some(Object::Map(table) | Object::Set(table))) if &**name == "size" => Some(Value::Float(table.len() as f64)),
        (_, Some(Object::Match { text, spans, names })) => match &**name {
            "length" => Some(Value::Float(spans.len() as f64)),
            "input" => Some(Value::Text(Rc::clone(text))),
            "index" => Some(Value::Float(spans.first().copied().flatten().map_or(0, |(start, _)| length(&text[..start])) as f64)),
            "groups" => {
                let groups: Vec<(String, Value)> = names.iter().map(|(name, group)| (name.clone(), group_value(text, spans, *group))).collect();
                Some(if groups.is_empty() { Value::Undefined } else { super::object_of(machine, groups)? })
            }
            name => place(name).map(|at| group_value(text, spans, at)),
        },
        _ => None,
    };
    match held {
        Some(value) => Ok(value),
        None => Ok(find(machine, object, name)?.unwrap_or(Value::Undefined)),
    }
}

pub(super) fn group_value(text: &str, spans: &Spans, group: usize) -> Value {
    group_text(text, spans, group).map_or(Value::Undefined, Value::text)
}

fn letter_at(text: &str, at: usize) -> Value {
    match part(text, at, at + 1) {
        "" if !text.is_ascii() => match part(text, at, at + 2) {
            "" => Value::Undefined,
            pair => Value::text(pair),
        },
        "" => Value::Undefined,
        letter => Value::text(letter),
    }
}

pub(crate) fn get_index(machine: &mut Machine<'_>, object: &Value, key: &Value) -> Done<Value> {
    if let Value::Float(number) = key
        && let Some(at) = whole_place(*number)
    {
        match (object, machine.object(object)) {
            (_, Some(Object::List(values) | Object::Tuple(values))) => return Ok(values.get(at).cloned().unwrap_or(Value::Undefined)),
            (_, Some(Object::Bytes(bytes))) => return Ok(bytes.get(at).map_or(Value::Undefined, |byte| Value::Float(f64::from(*byte)))),
            (Value::Text(text), _) => {
                let text = Rc::clone(text);
                machine.spend(if text.is_ascii() { text.len() as u64 / 1024 } else { text.len() as u64 / 16 })?;
                return Ok(letter_at(&text, at));
            }
            _ => {}
        }
    }
    let name = property_name(machine, key)?;
    get_attribute(machine, object, &name)
}

/// A method with the value it is called on.
pub(crate) fn load_method(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>) -> Done<(Value, Value)> {
    let function = get_attribute(machine, object, name)?;
    if matches!(function, Value::Undefined) {
        let object = shown(machine, object);
        return Err(machine.raise("TypeError", format!("{object}.{name} is not a function")));
    }
    Ok((function, object.clone()))
}

pub(crate) fn super_method(machine: &mut Machine<'_>, home: Option<Ref>, name: &Rc<str>) -> Done<Value> {
    let Some(home) = home else {
        return Err(machine.raise("SyntaxError", "'super' keyword unexpected here"));
    };
    let above = match machine.heap.get(home) {
        Some(Object::Instance(instance)) => instance.parent.map(Value::Object),
        Some(Object::Function(function)) => function.parent.clone(),
        _ => None,
    };
    match above {
        Some(above) => Ok(find(machine, &above, name)?.unwrap_or(Value::Undefined)),
        None if methods::has("Object", name) => Ok(Value::Method(Rc::new((Value::Object(home), Rc::clone(name))))),
        None => Ok(Value::Undefined),
    }
}

/// Makes a list as long as `length` says, with `undefined` in new places.
fn resize(machine: &mut Machine<'_>, list: &Value, length: usize) -> Done<()> {
    let known = match machine.object(list) {
        Some(Object::List(values)) => values.len(),
        _ => return Ok(()),
    };
    if length > known {
        if length > MOST_LENGTH.max(known * 2) {
            return Err(machine.raise("RangeError", "Invalid array length"));
        }
        machine.charge((length - known) * size_of::<Value>())?;
    }
    if let Some(Object::List(values)) = machine.object_mut(list) {
        values.resize(length, Value::Undefined);
    }
    Ok(())
}

pub(crate) fn set_index(machine: &mut Machine<'_>, object: &Value, key: &Value, value: Value) -> Done<()> {
    let at = match key {
        Value::Float(number) => whole_place(*number),
        Value::Text(name) => place(name),
        _ => None,
    };
    if let Some(at) = at {
        match machine.object(object) {
            Some(Object::List(values)) => {
                if at >= values.len() {
                    resize(machine, object, at + 1)?;
                }
                if let Some(Object::List(values)) = machine.object_mut(object)
                    && let Some(slot) = values.get_mut(at)
                {
                    *slot = value;
                }
                return Ok(());
            }
            Some(Object::Bytes(_)) => {
                let byte = to_int32(number_of(machine, &value)?) as u8;
                if let Some(Object::Bytes(bytes)) = machine.object_mut(object)
                    && let Some(slot) = bytes.get_mut(at)
                {
                    *slot = byte;
                }
                return Ok(());
            }
            _ => {}
        }
    }
    let name = property_name(machine, key)?;
    set_attribute(machine, object, &name, value)
}

pub(crate) fn set_attribute(machine: &mut Machine<'_>, object: &Value, name: &Rc<str>, value: Value) -> Done<()> {
    if object.is_nullish() {
        return Err(no_properties(machine, object, "set", name));
    }
    if &**name == "length" && matches!(machine.object(object), Some(Object::List(_))) {
        let length = number_of(machine, &value)?;
        return match whole_place(length) {
            Some(length) => resize(machine, object, length),
            None => Err(machine.raise("RangeError", "Invalid array length")),
        };
    }
    let setter = match object {
        Value::Object(at) => match machine.heap.get(*at) {
            Some(Object::Instance(_)) => chain_get(machine, *at, &format!("*set*{name}")),
            Some(Object::Function(function)) => function.fields.named(&format!("*set*{name}")).cloned(),
            _ => None,
        },
        _ => None,
    };
    if let Some(setter) = setter {
        machine.call(&setter, object.clone(), Arguments::of(vec![value]))?;
        return Ok(());
    }
    let new_prototype = match (&value, &**name) {
        (Value::Object(at), "prototype") => Some(*at),
        _ => None,
    };
    let mut refusal = None;
    let is_global = matches!(machine.object(object), Some(Object::Module { name: "globalThis", .. }));
    if is_global {
        machine.globals.insert(Rc::clone(name), value);
        return Ok(());
    }
    match machine.object_mut(object) {
        Some(Object::Instance(instance)) => {
            let is_getter = matches!(instance.fields.named(name), Some(Value::Method(bound)) if &*bound.1 == "*property*");
            if is_getter {
                refusal = Some(format!("Cannot set property {name} of #<Object> which has only a getter"));
            } else if instance.is_frozen {
                refusal = Some(format!("Cannot assign to read only property '{name}' of object '#<Object>'"));
            } else {
                instance.fields.insert(Key::Text(Rc::clone(name)), Value::Text(Rc::clone(name)), value);
            }
        }
        Some(Object::Function(function)) => match new_prototype {
            Some(at) => function.prototype = Some(at),
            None => function.fields.set_named(name, value),
        },
        Some(Object::Module { fields, .. }) => fields.set_named(name, value),
        Some(Object::Pattern { last, .. }) if &**name == "lastIndex" => {
            if let Value::Float(at) = value {
                *last = at.max(0.0) as usize;
            }
        }
        Some(_) => refusal = Some(format!("Cannot add property {name}: EggDB's JavaScript keeps properties on plain objects only")),
        None => {}
    }
    match refusal {
        Some(message) => Err(machine.raise("TypeError", message)),
        None => Ok(()),
    }
}

pub(crate) fn delete_index(machine: &mut Machine<'_>, object: &Value, key: &Value) -> Done<()> {
    let name = property_name(machine, key)?;
    if object.is_nullish() {
        return Err(machine.raise("TypeError", "Cannot convert undefined or null to object"));
    }
    if matches!(machine.object(object), Some(Object::Module { name: "globalThis", .. })) {
        machine.globals.remove(&name);
        return Ok(());
    }
    let mut is_frozen = false;
    match machine.object_mut(object) {
        Some(Object::Instance(instance)) => {
            is_frozen = instance.is_frozen;
            if !is_frozen {
                instance.fields.remove(&Key::Text(Rc::clone(&name)));
            }
        }
        Some(Object::Module { fields, .. }) => drop(fields.remove(&Key::Text(Rc::clone(&name)))),
        Some(Object::Function(function)) => drop(function.fields.remove(&Key::Text(Rc::clone(&name)))),
        Some(Object::List(values)) => {
            if let Some(slot) = place(&name).and_then(|at| values.get_mut(at)) {
                *slot = Value::Undefined;
            }
        }
        _ => {}
    }
    if is_frozen {
        return Err(machine.raise("TypeError", format!("Cannot delete property '{name}' of #<Object>")));
    }
    Ok(())
}

/// Whether an object has a field of its own, hidden ones included.
pub(super) fn has_own(machine: &Machine<'_>, object: &Value, name: &str) -> bool {
    match (object, machine.object(object)) {
        (Value::Text(text), _) => name == "length" || place(name).is_some_and(|at| at < length(text)),
        (_, Some(Object::Instance(Instance { fields, .. }) | Object::Module { fields, .. })) => fields.named(name).is_some(),
        (_, Some(Object::Function(function))) => function.fields.named(name).is_some() || name == "prototype",
        (_, Some(Object::List(values) | Object::Tuple(values))) => name == "length" || place(name).is_some_and(|at| at < values.len()),
        (_, Some(Object::Bytes(bytes))) => name == "length" || place(name).is_some_and(|at| at < bytes.len()),
        _ => false,
    }
}

fn has_property(machine: &Machine<'_>, object: &Value, name: &str) -> bool {
    if has_own(machine, object, name) {
        return true;
    }
    let is_chained = match object {
        Value::Object(at) => chain_get(machine, *at, name).is_some(),
        _ => false,
    };
    is_chained || methods::has(kind_of(machine, object), name) || methods::has("Object", name)
}

fn is_shown(name: &str, is_error: bool) -> bool {
    !name.starts_with(['*', '#']) && !name.starts_with("@@") && name != "constructor" && !(is_error && matches!(name, "message" | "stack"))
}

fn table_names(table: &Table, is_error: bool, names: &mut Vec<Value>) {
    let mut places: Vec<(usize, Value)> = Vec::new();
    let mut others = Vec::new();
    for (_, shown, _) in table.iter() {
        let Some(name) = shown.as_text().filter(|name| is_shown(name, is_error)) else {
            continue;
        };
        match place(name) {
            Some(at) => places.push((at, shown.clone())),
            None => others.push(shown.clone()),
        }
    }
    places.sort_by_key(|(at, _)| *at);
    names.extend(places.into_iter().map(|(_, name)| name));
    names.extend(others);
}

/// The names of an object's own fields, in JavaScript's order.
pub(crate) fn own_keys(machine: &Machine<'_>, object: &Value) -> Vec<Value> {
    let mut names = Vec::new();
    let count = match (object, machine.object(object)) {
        (Value::Text(text), _) => length(text),
        (_, Some(Object::List(values) | Object::Tuple(values))) => values.len(),
        (_, Some(Object::Bytes(bytes))) => bytes.len(),
        _ => 0,
    };
    names.extend((0..count).map(|at| Value::text(at.to_string())));
    match machine.object(object) {
        Some(Object::Instance(instance)) => table_names(&instance.fields, is_error(machine, object), &mut names),
        Some(Object::Function(function)) => table_names(&function.fields, false, &mut names),
        Some(Object::Module { name: "globalThis", .. }) => {
            let mut known: Vec<Value> = machine.globals.keys().filter(|name| is_shown(name, false)).map(|name| Value::Text(Rc::clone(name))).collect();
            known.sort_by(|left, right| left.as_text().cmp(&right.as_text()));
            names.extend(known);
        }
        Some(Object::Module { fields, .. }) => table_names(fields, false, &mut names),
        _ => {}
    }
    names.retain(|name| name.as_text() != Some("name") || !matches!(machine.object(object), Some(Object::Function(_))));
    names
}

/// The names `for … in` walks over: an object's own and those of its prototypes.
pub(crate) fn enumerable_keys(machine: &mut Machine<'_>, object: &Value) -> Done<Vec<Value>> {
    let mut names = own_keys(machine, object);
    let mut above = parent_of(machine, object);
    for _ in 0..MOST_LINKS {
        let Some(at) = above else {
            break;
        };
        let parent = Value::Object(at);
        for name in own_keys(machine, &parent) {
            let is_method = matches!(machine.heap.get(at), Some(Object::Instance(instance)) if instance.fields.named("constructor").is_some());
            if !is_method && !names.iter().any(|known| known.is_same(&name)) {
                names.push(name);
            }
        }
        above = parent_of(machine, &parent);
        machine.spend(names.len() as u64)?;
    }
    Ok(names)
}

pub(super) fn is_error(machine: &Machine<'_>, value: &Value) -> bool {
    let Some(wanted) = machine.builtin_objects.get("Error.prototype").copied() else {
        return false;
    };
    let mut above = parent_of(machine, value);
    for _ in 0..MOST_LINKS {
        match above {
            Some(at) if at == wanted => return true,
            Some(at) => above = parent_of(machine, &Value::Object(at)),
            None => return false,
        }
    }
    false
}

pub(crate) fn iterate(machine: &mut Machine<'_>, value: &Value) -> Done<Value> {
    if let Value::Text(text) = value {
        return machine.add(Object::Iterator(Iteration::Letters { text: Rc::clone(text), at: 0 }));
    }
    let values = match (value, machine.object(value)) {
        (Value::Object(at), Some(Object::Set(_))) => return machine.add(Object::Iterator(Iteration::Keys { table: *at, at: 0 })),
        (_, Some(Object::Map(table))) => {
            let entries: Vec<(Value, Value)> = table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect();
            let mut pairs = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                pairs.push(machine.list(vec![key, value])?);
            }
            Some(pairs)
        }
        (_, Some(Object::Match { text, spans, .. })) => Some((0..spans.len()).map(|group| group_value(text, spans, group)).collect()),
        (_, Some(Object::Bytes(bytes))) => Some(bytes.iter().map(|byte| Value::Float(f64::from(*byte))).collect()),
        _ => None,
    };
    if let Some(values) = values {
        return machine.add(Object::Iterator(Iteration::Values { values, at: 0 }));
    }
    let own = if value.is_nullish() { None } else { find(machine, value, ITERATOR)? };
    if let Some(make) = own {
        let iterator = machine.call(&make, value.clone(), Arguments::default())?;
        if matches!(iterator, Value::Object(_)) {
            return Ok(iterator);
        }
    }
    let shown = match value {
        Value::Object(_) => "object".to_owned(),
        value => shown(machine, value),
    };
    Err(machine.raise("TypeError", format!("{shown} is not iterable")))
}

/// The next value of an iterator a script wrote.
pub(crate) fn next_of(machine: &mut Machine<'_>, iterator: &Value) -> Done<Option<Value>> {
    let answer = machine.call_named(iterator, "next", Vec::new())?;
    if !matches!(answer, Value::Object(_)) {
        let shown = shown(machine, &answer);
        return Err(machine.raise("TypeError", format!("Iterator result {shown} is not an object")));
    }
    let done = get_attribute(machine, &answer, &Rc::from("done"))?;
    if machine.is_true(&done)? {
        return Ok(None);
    }
    get_attribute(machine, &answer, &Rc::from("value")).map(Some)
}

/// A host's integer: a number while it is exact as one, and a BigInt beyond.
pub(super) fn integer_value(number: i64) -> Value {
    if (number as f64).abs() <= MOST_SAFE { Value::Float(number as f64) } else { Value::Integer(i128::from(number)) }
}
