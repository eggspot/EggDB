//! JavaScript's global functions and constructors, and PL/v8's `plv8` object.

use super::ops::{self, ITERATOR, number_of, property_name, shown, text_of, to_int32, whole_of};
use super::{data_of, database_error, error, get_attribute, get_index, methods, object_of, own_keys, prototype, value_of};
use crate::calendar::{self, Moment};
use crate::json::{self, Json};
use crate::machine::{Arguments, Done, Instance, Iteration, Machine, Object, Table, Throw, Value};
use crate::text::number_text;
use crate::{HostError, Severity, quote_ident, quote_literal};
use std::f64::consts;
use std::rc::Rc;

const MOST_NESTING: usize = 200;

pub(super) const ERRORS: [&str; 7] = ["Error", "EvalError", "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError"];

/// The classes whose prototypes scripts can add methods to.
pub(super) const CLASSES: [&str; 23] = [
    "Array", "BigInt", "Boolean", "Date", "Error", "EvalError", "Function", "Iterator", "Map", "Number", "Object", "PreparedPlan", "Cursor",
    "RangeError", "ReferenceError", "RegExp", "Set", "String", "Symbol", "SyntaxError", "TypeError", "URIError", "Uint8Array",
];

const GLOBALS: [&str; 27] = [
    "Array", "BigInt", "Boolean", "Date", "Function", "JSON", "Map", "Math", "Number", "Object", "Reflect", "RegExp", "Set", "String",
    "Symbol", "Uint8Array", "WeakMap", "WeakSet", "decodeURI", "decodeURIComponent", "encodeURI", "encodeURIComponent", "isFinite", "isNaN",
    "parseFloat", "parseInt", "structuredClone",
];

/// The levels of `plv8.elog`, with PostgreSQL's numbers.
const LEVELS: [(&str, f64); 10] = [
    ("DEBUG5", 10.0),
    ("DEBUG4", 11.0),
    ("DEBUG3", 12.0),
    ("DEBUG2", 13.0),
    ("DEBUG1", 14.0),
    ("LOG", 15.0),
    ("INFO", 17.0),
    ("NOTICE", 18.0),
    ("WARNING", 19.0),
    ("ERROR", 21.0),
];

const STATICS: [&str; 114] = [
    "Array.from", "Array.isArray", "Array.of", "BigInt.asIntN", "BigInt.asUintN", "Date.UTC", "Date.now", "Date.parse", "JSON.parse",
    "JSON.stringify", "Map.groupBy", "Math.abs", "Math.acos", "Math.acosh", "Math.asin", "Math.asinh", "Math.atan", "Math.atan2",
    "Math.atanh", "Math.cbrt", "Math.ceil", "Math.clz32", "Math.cos", "Math.cosh", "Math.exp", "Math.expm1", "Math.floor", "Math.fround",
    "Math.hypot", "Math.imul", "Math.log", "Math.log10", "Math.log1p", "Math.log2", "Math.max", "Math.min", "Math.pow", "Math.random",
    "Math.round", "Math.sign", "Math.sin", "Math.sinh", "Math.sqrt", "Math.tan", "Math.tanh", "Math.trunc", "Number.isFinite",
    "Number.isInteger", "Number.isNaN", "Number.isSafeInteger", "Number.parseFloat", "Number.parseInt", "Object.assign", "Object.create",
    "Object.defineProperties", "Object.defineProperty", "Object.entries", "Object.freeze", "Object.fromEntries",
    "Object.getOwnPropertyDescriptor", "Object.getOwnPropertyNames", "Object.getPrototypeOf", "Object.groupBy", "Object.hasOwn", "Object.is",
    "Object.isFrozen", "Object.isSealed", "Object.isExtensible", "Object.keys", "Object.preventExtensions", "Object.seal",
    "Object.setPrototypeOf", "Object.values", "Reflect.apply", "Reflect.construct", "Reflect.deleteProperty", "Reflect.get",
    "Reflect.getPrototypeOf", "Reflect.has", "Reflect.ownKeys", "Reflect.set", "String.fromCharCode", "String.fromCodePoint", "Symbol.for",
    "Uint8Array.from", "Uint8Array.of", "plv8.commit", "plv8.cursor", "plv8.elog", "plv8.execute", "plv8.find_function",
    "plv8.get_window_object", "plv8.prepare", "plv8.quote_ident", "plv8.quote_literal", "plv8.quote_nullable", "plv8.return_next",
    "plv8.rollback", "plv8.subtransaction", "plv8.log", "plv8.debug", "plv8.info", "plv8.notice", "plv8.warning", "plv8.error",
    "PreparedPlan.execute", "PreparedPlan.cursor", "PreparedPlan.free", "Cursor.fetch", "Cursor.move", "Cursor.close", "console.log",
    "console.error", "console.warn",
];

pub(crate) fn named(name: &str) -> Option<Value> {
    if let Some((_, level)) = LEVELS.iter().find(|(known, _)| *known == name) {
        return Some(Value::Float(*level));
    }
    match name {
        "NaN" => Some(Value::Float(f64::NAN)),
        "Infinity" => Some(Value::Float(f64::INFINITY)),
        "undefined" => Some(Value::Undefined),
        "console" => Some(Value::Builtin("console")),
        _ => GLOBALS.iter().chain(&ERRORS).find(|known| **known == name).map(|known| Value::Builtin(known)),
    }
}

fn static_function(object: &str, name: &str) -> Option<Value> {
    STATICS.iter().find(|known| known.split_once('.') == Some((object, name))).map(|known| Value::Builtin(known))
}

fn constant(object: &str, name: &str) -> Option<f64> {
    Some(match (object, name) {
        ("Math", "PI") => consts::PI,
        ("Math", "E") => consts::E,
        ("Math", "LN2") => consts::LN_2,
        ("Math", "LN10") => consts::LN_10,
        ("Math", "LOG2E") => consts::LOG2_E,
        ("Math", "LOG10E") => consts::LOG10_E,
        ("Math", "SQRT2") => consts::SQRT_2,
        ("Math", "SQRT1_2") => consts::FRAC_1_SQRT_2,
        ("Number", "MAX_SAFE_INTEGER") => 9_007_199_254_740_991.0,
        ("Number", "MIN_SAFE_INTEGER") => -9_007_199_254_740_991.0,
        ("Number", "MAX_VALUE") => f64::MAX,
        ("Number", "MIN_VALUE") => 5e-324,
        ("Number", "EPSILON") => f64::EPSILON,
        ("Number", "NaN") => f64::NAN,
        ("Number", "POSITIVE_INFINITY") => f64::INFINITY,
        ("Number", "NEGATIVE_INFINITY") => f64::NEG_INFINITY,
        _ => return None,
    })
}

/// A property a built-in object has.
pub(super) fn member(machine: &mut Machine<'_>, object: &Value, name: &str) -> Done<Option<Value>> {
    if name == "__proto__" {
        return prototype_of(machine, object).map(Some);
    }
    if let Value::Builtin(known) = object {
        if name == "prototype" && (CLASSES.contains(known) || matches!(*known, "WeakMap" | "WeakSet")) {
            return Ok(Some(Value::Object(prototype(machine, known))));
        }
        if name == "name" {
            return Ok(Some(Value::text(known.rsplit('.').next().unwrap_or(known))));
        }
        if *known == "Symbol" && matches!(name, "iterator" | "toPrimitive" | "toStringTag" | "hasInstance" | "asyncIterator" | "species") {
            return Ok(Some(Value::text(format!("@@{name}"))));
        }
        return Ok(constant(known, name).map(Value::Float).or_else(|| static_function(known, name)));
    }
    if let Value::Method(bound) = object {
        return Ok((name == "name").then(|| Value::Text(Rc::clone(&bound.1))));
    }
    if let Value::Text(text) = object
        && name == "description"
        && let Some(symbol) = text.strip_prefix("@@")
    {
        return Ok(Some(Value::text(symbol.split('\u{0}').next().unwrap_or_default())));
    }
    let found = match machine.object(object) {
        Some(Object::Module { name: "plv8", .. }) => match name {
            "version" => Some(Value::text("3.2")),
            _ => static_function("plv8", name),
        },
        Some(Object::Function(function)) => match name {
            "name" => Some(Value::Text(Rc::clone(&function.code.name.0))),
            "length" => Some(Value::Float(function.code.parameters.iter().take_while(|parameter| !parameter.has_default).count() as f64)),
            "prototype" if !function.code.is_arrow => return ops::prototype_of_constructor(machine, object).map(|at| Some(Value::Object(at))),
            _ => None,
        },
        Some(Object::Pattern { source, flags, last, .. }) => match name {
            "source" => Some(Value::Text(Rc::clone(source))),
            "flags" => Some(Value::Text(Rc::clone(flags))),
            "lastIndex" => Some(Value::Float(*last as f64)),
            "global" => Some(Value::Boolean(flags.contains('g'))),
            "ignoreCase" => Some(Value::Boolean(flags.contains('i'))),
            "multiline" => Some(Value::Boolean(flags.contains('m'))),
            "dotAll" => Some(Value::Boolean(flags.contains('s'))),
            "sticky" => Some(Value::Boolean(flags.contains('y'))),
            "unicode" => Some(Value::Boolean(flags.contains('u'))),
            _ => None,
        },
        _ => None,
    };
    if found.is_some() || name != "constructor" {
        return Ok(found);
    }
    let kind = ops::kind_of(machine, object);
    Ok(CLASSES.iter().find(|known| **known == kind).map(|known| Value::Builtin(known)))
}

fn prototype_of(machine: &mut Machine<'_>, value: &Value) -> Done<Value> {
    if let Some(Object::Instance(instance)) = machine.object(value)
        && let Some(parent) = instance.parent
    {
        return Ok(Value::Object(parent));
    }
    let kind = ops::kind_of(machine, value);
    let Some(kind) = CLASSES.iter().find(|known| **known == kind).copied() else {
        return Err(machine.raise("TypeError", "Cannot convert undefined or null to object"));
    };
    let own = Value::Object(prototype(machine, kind));
    Ok(if own.is_same(value) { Value::Null } else { own })
}

fn error_class(name: &str) -> Option<&'static str> {
    ERRORS.iter().find(|known| **known == name).copied()
}

/// Gives an object under construction what the constructor of errors gives.
fn fill_error(machine: &mut Machine<'_>, this: &Value, class: &str, arguments: &Arguments) -> Done<()> {
    let message = match arguments.at(0) {
        Value::Undefined => None,
        message => Some(text_of(machine, &message)?),
    };
    let options = arguments.at(1);
    let cause = if options.is_nullish() { Value::Undefined } else { get_attribute(machine, &options, &Rc::from("cause"))? };
    let line = machine.line();
    if let Some(Object::Instance(instance)) = machine.object_mut(this) {
        instance.fields.set_named("stack", Value::text(format!("{class}: {}\n    at line {line}", message.as_deref().unwrap_or_default())));
        if let Some(message) = message {
            instance.fields.set_named("message", Value::text(message));
        }
        if !cause.is_nullish() {
            instance.fields.set_named("cause", cause);
        }
    }
    Ok(())
}

/// `new` on a built-in constructor.
pub(crate) fn construct(machine: &mut Machine<'_>, name: &'static str, arguments: Arguments) -> Done<Value> {
    if let Some(class) = error_class(name) {
        let parent = Some(prototype(machine, class));
        let made = machine.add(Object::Instance(Instance { parent, ..Instance::default() }))?;
        fill_error(machine, &made, class, &arguments)?;
        return Ok(made);
    }
    let first = arguments.at(0);
    match name {
        "Object" => match first {
            Value::Object(_) => Ok(first),
            _ => object_of(machine, Vec::new()),
        },
        "Array" => {
            if let (Value::Float(length), 1) = (&first, arguments.len()) {
                let list = machine.list(Vec::new())?;
                super::set_attribute(machine, &list, &Rc::from("length"), Value::Float(*length))?;
                return Ok(list);
            }
            machine.list(arguments.values)
        }
        "Map" | "WeakMap" => {
            let mut table = Table::default();
            if !first.is_nullish() {
                for pair in machine.values(&first)? {
                    let key = get_index(machine, &pair, &Value::Float(0.0))?;
                    let value = get_index(machine, &pair, &Value::Float(1.0))?;
                    table.insert(ops::key(&key), key, value);
                }
            }
            machine.add(Object::Map(table))
        }
        "Set" | "WeakSet" => {
            let values = if first.is_nullish() { Vec::new() } else { machine.values(&first)? };
            machine.set_of(values)
        }
        "Uint8Array" => {
            let bytes = match &first {
                Value::Float(length) if *length >= 0.0 && *length < (64 << 20) as f64 => vec![0; *length as usize],
                Value::Undefined => Vec::new(),
                value => {
                    let mut bytes = Vec::new();
                    for value in machine.values(value)? {
                        bytes.push(to_int32(number_of(machine, &value)?) as u8);
                    }
                    bytes
                }
            };
            machine.add(Object::Bytes(bytes))
        }
        "RegExp" => {
            let (source, flags) = match machine.object(&first) {
                Some(Object::Pattern { source, flags, .. }) => (Rc::clone(source), Rc::clone(flags)),
                _ => (Rc::from(if matches!(first, Value::Undefined) { "(?:)".to_owned() } else { text_of(machine, &first)? }), Rc::from("")),
            };
            let flags = match arguments.at(1) {
                Value::Undefined => flags,
                given => Rc::from(text_of(machine, &given)?),
            };
            machine.pattern(&source, &flags)
        }
        "Date" => {
            let milliseconds = match (&first, arguments.len()) {
                (_, 0) => (machine.host.now() * 1000.0).floor(),
                (Value::Text(text), 1) => calendar::parse(text).map_or(f64::NAN, |milliseconds| milliseconds as f64),
                (first, 1) => match machine.object(first) {
                    Some(Object::Date(milliseconds)) => *milliseconds,
                    _ => number_of(machine, first)?.trunc(),
                },
                _ => date_parts(machine, &arguments)?,
            };
            machine.add(Object::Date(milliseconds))
        }
        "String" | "Number" | "Boolean" => call_builtin(machine, name, Value::Undefined, arguments),
        _ => Err(machine.raise("TypeError", format!("{name} is not a constructor"))),
    }
}

fn date_parts(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<f64> {
    let mut parts = [1970.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
    for (part, value) in parts.iter_mut().zip(&arguments.values) {
        *part = number_of(machine, value)?;
    }
    if parts.iter().any(|part| !part.is_finite() || part.abs() > 1e12) {
        return Ok(f64::NAN);
    }
    let [year, month, day, hour, minute, second, millisecond] = parts.map(|part| part as i64);
    let year = if (0..100).contains(&year) { year + 1900 } else { year };
    if year.abs() > 300_000 || month.abs() > 1_000_000 {
        return Ok(f64::NAN);
    }
    let moment = Moment { year, month: month + 1, day, hour, minute, second, millisecond, weekday: 0, day_of_year: 0 };
    Ok(moment.milliseconds() as f64)
}

fn parse_integer(text: &str, radix: f64) -> f64 {
    let text = text.trim_start();
    let (sign, digits) = match text.as_bytes().first() {
        Some(b'-') => (-1.0, &text[1..]),
        Some(b'+') => (1.0, &text[1..]),
        _ => (1.0, text),
    };
    let mut radix = to_int32(radix);
    let mut digits = digits;
    if matches!(radix, 0 | 16)
        && let Some(rest) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X"))
    {
        digits = rest;
        radix = 16;
    }
    let radix = if radix == 0 { 10 } else { radix };
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    let digits: Vec<u32> = digits.chars().map_while(|digit| digit.to_digit(radix as u32)).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    sign * digits.iter().fold(0.0, |number, digit| number * f64::from(radix) + f64::from(*digit))
}

fn parse_float(text: &str) -> f64 {
    let text = text.trim_start();
    if let Some(rest) = text.strip_prefix(['+', '-']).or(Some(text)).filter(|rest| rest.starts_with("Infinity")) {
        return if text.starts_with('-') && rest.len() < text.len() { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    let mut end = 0;
    let (mut has_digit, mut has_point, mut has_exponent) = (false, false, false);
    let bytes = text.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        let before = at.checked_sub(1).and_then(|before| bytes.get(before));
        match byte {
            b'0'..=b'9' => {
                has_digit = true;
                end = at + 1;
            }
            b'+' | b'-' if at == 0 || matches!(before, Some(b'e' | b'E')) => {}
            b'.' if !has_point && !has_exponent => {
                has_point = true;
                if has_digit {
                    end = at + 1;
                }
            }
            b'e' | b'E' if has_digit && !has_exponent => has_exponent = true,
            _ => break,
        }
    }
    text.get(..end).filter(|_| has_digit).and_then(|digits| digits.parse().ok()).unwrap_or(f64::NAN)
}

fn encoded(text: &str, kept: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || kept.as_bytes().contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decoded(text: &str, kept: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digits = std::str::from_utf8(after.get(..2)?).ok()?;
        let byte = u8::from_str_radix(digits, 16).ok()?;
        if kept.as_bytes().contains(&byte) {
            bytes.push(b'%');
            bytes.extend(digits.bytes());
        } else {
            bytes.push(byte);
        }
        rest = after.get(2..)?;
    }
    String::from_utf8(bytes).ok()
}

fn mathematics(machine: &mut Machine<'_>, name: &str, arguments: &Arguments) -> Done<Value> {
    let mut numbers = Vec::with_capacity(arguments.len());
    for value in &arguments.values {
        numbers.push(number_of(machine, value)?);
    }
    let first = numbers.first().copied().unwrap_or(f64::NAN);
    let second = numbers.get(1).copied().unwrap_or(f64::NAN);
    Ok(Value::Float(match name {
        "abs" => first.abs(),
        "acos" => first.acos(),
        "acosh" => first.acosh(),
        "asin" => first.asin(),
        "asinh" => first.asinh(),
        "atan" => first.atan(),
        "atan2" => first.atan2(second),
        "atanh" => first.atanh(),
        "cbrt" => first.cbrt(),
        "ceil" => first.ceil(),
        "clz32" => f64::from((to_int32(first) as u32).leading_zeros()),
        "cos" => first.cos(),
        "cosh" => first.cosh(),
        "exp" => first.exp(),
        "expm1" => first.exp_m1(),
        "floor" => first.floor(),
        "fround" => f64::from(first as f32),
        "hypot" => numbers.iter().copied().fold(0.0, f64::hypot),
        "imul" => f64::from(to_int32(first).wrapping_mul(to_int32(second))),
        "log" => first.ln(),
        "log10" => first.log10(),
        "log1p" => first.ln_1p(),
        "log2" => first.log2(),
        "max" | "min" => {
            let is_max = name == "max";
            let start = if is_max { f64::NEG_INFINITY } else { f64::INFINITY };
            numbers.iter().copied().fold(start, |best, number| {
                if best.is_nan() || number.is_nan() {
                    f64::NAN
                } else if is_max {
                    best.max(number)
                } else {
                    best.min(number)
                }
            })
        }
        "pow" => return super::binary(machine, crate::machine::tree::Binary::Power, Value::Float(first), Value::Float(second)),
        "random" => machine.host.random(),
        "round" => (first + 0.5).floor(),
        "sign" => if first == 0.0 || first.is_nan() { first } else { first.signum() },
        "sin" => first.sin(),
        "sinh" => first.sinh(),
        "sqrt" => first.sqrt(),
        "tan" => first.tan(),
        "tanh" => first.tanh(),
        _ => first.trunc(),
    }))
}

/// An object's own fields with their values.
fn entries(machine: &mut Machine<'_>, object: &Value) -> Done<Vec<(Value, Value)>> {
    if object.is_nullish() {
        return Err(machine.raise("TypeError", "Cannot convert undefined or null to object"));
    }
    let names = own_keys(machine, object);
    machine.spend(names.len() as u64)?;
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let value = get_index(machine, object, &name)?;
        machine.hold(&value);
        entries.push((name, value));
    }
    Ok(entries)
}

fn define(machine: &mut Machine<'_>, object: &Value, name: &Value, descriptor: &Value) -> Done<()> {
    let name = property_name(machine, name)?;
    let getter = get_attribute(machine, descriptor, &Rc::from("get"))?;
    let setter = get_attribute(machine, descriptor, &Rc::from("set"))?;
    let value = get_attribute(machine, descriptor, &Rc::from("value"))?;
    if let Some(Object::Instance(instance)) = machine.object_mut(object) {
        if !matches!(setter, Value::Undefined) {
            instance.fields.set_named(&format!("*set*{name}"), setter);
        }
        let value = if matches!(getter, Value::Undefined) { value } else { crate::machine::property(getter) };
        instance.fields.set_named(&name, value);
        return Ok(());
    }
    super::set_attribute(machine, object, &name, value)
}

fn grouped(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Vec<(Value, Vec<Value>)>> {
    let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
    let mut places = std::collections::HashMap::new();
    for (at, value) in machine.values(&arguments.at(0))?.into_iter().enumerate() {
        let key = machine.call(&arguments.at(1), Value::Undefined, Arguments::of(vec![value.clone(), Value::Float(at as f64)]))?;
        let place = *places.entry(ops::key(&key)).or_insert(groups.len());
        match groups.get_mut(place) {
            Some((_, values)) => values.push(value),
            None => groups.push((key, vec![value])),
        }
    }
    Ok(groups)
}

fn freeze(machine: &mut Machine<'_>, object: Value) -> Value {
    if let Some(Object::Instance(instance)) = machine.object_mut(&object) {
        instance.is_frozen = true;
    }
    object
}

fn objects(machine: &mut Machine<'_>, name: &str, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    match name {
        "keys" | "getOwnPropertyNames" | "ownKeys" => {
            if first.is_nullish() {
                return Err(machine.raise("TypeError", "Cannot convert undefined or null to object"));
            }
            let names = own_keys(machine, &first);
            machine.list(names)
        }
        "values" => {
            let values = entries(machine, &first)?.into_iter().map(|(_, value)| value).collect();
            machine.list(values)
        }
        "entries" => {
            let mut pairs = Vec::new();
            for (name, value) in entries(machine, &first)? {
                pairs.push(machine.list(vec![name, value])?);
            }
            machine.list(pairs)
        }
        "assign" => {
            for source in arguments.values.iter().skip(1).filter(|source| !source.is_nullish()) {
                for (name, value) in entries(machine, source)? {
                    super::set_index(machine, &first, &name, value)?;
                }
            }
            Ok(first)
        }
        "create" => {
            let parent = match &first {
                Value::Object(at) => Some(*at),
                Value::Null => None,
                _ => return Err(machine.raise("TypeError", "Object prototype may only be an Object or null")),
            };
            let made = machine.add(Object::Instance(Instance { parent, ..Instance::default() }))?;
            let properties = arguments.at(1);
            if !properties.is_nullish() {
                for (name, descriptor) in entries(machine, &properties)? {
                    define(machine, &made, &name, &descriptor)?;
                }
            }
            Ok(made)
        }
        "defineProperty" => {
            define(machine, &first, &arguments.at(1), &arguments.at(2))?;
            Ok(first)
        }
        "defineProperties" => {
            for (name, descriptor) in entries(machine, &arguments.at(1))? {
                define(machine, &first, &name, &descriptor)?;
            }
            Ok(first)
        }
        "freeze" | "seal" | "preventExtensions" => Ok(if name == "freeze" { freeze(machine, first) } else { first }),
        "isFrozen" | "isSealed" => Ok(Value::Boolean(match machine.object(&first) {
            Some(Object::Instance(instance)) => instance.is_frozen,
            Some(_) => false,
            None => true,
        })),
        "isExtensible" => Ok(Value::Boolean(!matches!(machine.object(&first), Some(Object::Instance(instance)) if instance.is_frozen))),
        "fromEntries" => {
            let mut fields = Table::default();
            for pair in machine.values(&first)? {
                let key = get_index(machine, &pair, &Value::Float(0.0))?;
                let name = property_name(machine, &key)?;
                let value = get_index(machine, &pair, &Value::Float(1.0))?;
                fields.set_named(&name, value);
            }
            machine.add(Object::Instance(Instance { fields, ..Instance::default() }))
        }
        "getOwnPropertyDescriptor" => {
            let name = property_name(machine, &arguments.at(1))?;
            if !ops::has_own(machine, &first, &name) {
                return Ok(Value::Undefined);
            }
            let value = get_attribute(machine, &first, &name)?;
            let flags = ["writable", "enumerable", "configurable"].map(|name| (name.to_owned(), Value::Boolean(true)));
            object_of(machine, std::iter::once(("value".to_owned(), value)).chain(flags).collect())
        }
        "getPrototypeOf" => prototype_of(machine, &first),
        "setPrototypeOf" => {
            let parent = match arguments.at(1) {
                Value::Object(at) => Some(at),
                _ => None,
            };
            if let Some(Object::Instance(instance)) = machine.object_mut(&first) {
                instance.parent = parent;
            }
            Ok(first)
        }
        "groupBy" => {
            let mut fields = Table::default();
            for (key, values) in grouped(machine, arguments)? {
                let name = property_name(machine, &key)?;
                let values = machine.list(values)?;
                fields.set_named(&name, values);
            }
            machine.add(Object::Instance(Instance { fields, ..Instance::default() }))
        }
        "hasOwn" => {
            let name = property_name(machine, &arguments.at(1))?;
            Ok(Value::Boolean(ops::has_own(machine, &first, &name)))
        }
        _ => {
            let second = arguments.at(1);
            let is_same = match (&first, &second) {
                (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits() || (left.is_nan() && right.is_nan()),
                _ => ops::strictly_equal(&first, &second),
            };
            Ok(Value::Boolean(is_same))
        }
    }
}

fn json_value(machine: &mut Machine<'_>, json: Json) -> Done<Value> {
    machine.spend(1)?;
    Ok(match json {
        Json::Null => Value::Null,
        Json::Boolean(value) => Value::Boolean(value),
        Json::Number(text) => Value::Float(text.parse().unwrap_or(f64::NAN)),
        Json::Text(text) => machine.text(text)?,
        Json::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(json_value(machine, item)?);
            }
            machine.list(values)?
        }
        Json::Map(entries) => {
            let mut fields = Table::default();
            for (name, value) in entries {
                let value = json_value(machine, value)?;
                fields.set_named(&name, value);
            }
            machine.add(Object::Instance(Instance { fields, ..Instance::default() }))?
        }
    })
}

fn revived(machine: &mut Machine<'_>, holder: &Value, name: &Value, reviver: &Value, nesting: usize) -> Done<Value> {
    if nesting > MOST_NESTING {
        return Err(machine.raise("RangeError", "Maximum call stack size exceeded"));
    }
    let value = get_index(machine, holder, name)?;
    if matches!(value, Value::Object(_)) {
        for name in own_keys(machine, &value) {
            let new = revived(machine, &value, &name, reviver, nesting + 1)?;
            if matches!(new, Value::Undefined) {
                super::delete_index(machine, &value, &name)?;
            } else {
                super::set_index(machine, &value, &name, new)?;
            }
        }
    }
    machine.call(reviver, holder.clone(), Arguments::of(vec![name.clone(), value]))
}

struct JsonWriter {
    indent: String,
    replacer: Option<Value>,
    names: Option<Vec<Value>>,
    out: String,
}

impl JsonWriter {
    fn line(&mut self, depth: usize) {
        if !self.indent.is_empty() {
            self.out.push('\n');
            self.out.push_str(&self.indent.repeat(depth));
        }
    }

    /// Writes a value; answers whether it is one JSON has.
    fn write(&mut self, machine: &mut Machine<'_>, holder: &Value, name: &Value, mut value: Value, depth: usize) -> Done<bool> {
        machine.spend(1)?;
        machine.check_text_bytes(self.out.len())?;
        if depth > MOST_NESTING {
            return Err(machine.raise("TypeError", "Converting circular structure to JSON"));
        }
        if matches!(machine.object(&value), Some(Object::Instance(_)))
            && let Some(convert) = ops::find(machine, &value, "toJSON")?
        {
            value = machine.call(&convert, value.clone(), Arguments::of(vec![name.clone()]))?;
        }
        if let Some(replacer) = self.replacer.clone() {
            value = machine.call(&replacer, holder.clone(), Arguments::of(vec![name.clone(), value]))?;
        }
        match &value {
            Value::Undefined | Value::Unset | Value::Builtin(_) | Value::Method(_) => return Ok(false),
            Value::Null => self.out.push_str("null"),
            Value::Boolean(value) => self.out.push_str(if *value { "true" } else { "false" }),
            Value::Float(number) if !number.is_finite() => self.out.push_str("null"),
            Value::Float(number) => self.out.push_str(&number_text(*number, false)),
            Value::Decimal(number) => self.out.push_str(&number.text()),
            Value::Integer(_) => return Err(machine.raise("TypeError", "Do not know how to serialize a BigInt")),
            Value::Text(text) => json::write_string(text, false, &mut self.out),
            Value::Object(_) => return self.write_object(machine, &value, depth),
        }
        Ok(true)
    }

    fn write_object(&mut self, machine: &mut Machine<'_>, value: &Value, depth: usize) -> Done<bool> {
        match machine.object(value) {
            Some(Object::Function(_)) => return Ok(false),
            Some(Object::Date(milliseconds)) => {
                let milliseconds = *milliseconds;
                if milliseconds.is_finite() {
                    json::write_string(&methods::iso_text(milliseconds), false, &mut self.out);
                } else {
                    self.out.push_str("null");
                }
                return Ok(true);
            }
            Some(Object::List(_) | Object::Tuple(_) | Object::Match { .. }) => {
                let values = machine.values(value)?;
                self.out.push('[');
                for (at, inner) in values.iter().enumerate() {
                    if at > 0 {
                        self.out.push(',');
                    }
                    self.line(depth + 1);
                    if !self.write(machine, value, &Value::text(at.to_string()), inner.clone(), depth + 1)? {
                        self.out.push_str("null");
                    }
                }
                if !values.is_empty() {
                    self.line(depth);
                }
                self.out.push(']');
                return Ok(true);
            }
            _ => {}
        }
        let names = match &self.names {
            Some(names) => names.iter().filter(|name| name.as_text().is_some_and(|name| ops::has_own(machine, value, name))).cloned().collect(),
            None => own_keys(machine, value),
        };
        self.out.push('{');
        let mut is_empty = true;
        for name in names {
            let inner = get_index(machine, value, &name)?;
            let before = self.out.len();
            if !is_empty {
                self.out.push(',');
            }
            self.line(depth + 1);
            json::write_string(name.as_text().unwrap_or_default(), false, &mut self.out);
            self.out.push_str(if self.indent.is_empty() { ":" } else { ": " });
            if self.write(machine, value, &name, inner, depth + 1)? {
                is_empty = false;
            } else {
                self.out.truncate(before);
            }
        }
        if !is_empty {
            self.line(depth);
        }
        self.out.push('}');
        Ok(true)
    }
}

pub(super) fn stringify(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let replacer = arguments.at(1);
    let names = match machine.object(&replacer) {
        Some(Object::List(names)) => {
            let names = names.clone();
            let mut texts = Vec::with_capacity(names.len());
            for name in names {
                texts.push(Value::text(text_of(machine, &name)?));
            }
            Some(texts)
        }
        _ => None,
    };
    let indent = match arguments.at(2) {
        Value::Float(count) => " ".repeat(count.clamp(0.0, 10.0) as usize),
        Value::Text(text) => text.chars().take(10).collect(),
        _ => String::new(),
    };
    let replacer = Some(replacer).filter(|replacer| ops::is_callable(machine, replacer));
    let mut writer = JsonWriter { indent, replacer, names, out: String::new() };
    let value = arguments.at(0);
    let holder = object_of(machine, vec![(String::new(), value.clone())])?;
    if writer.write(machine, &holder, &Value::text(""), value, 0)? { machine.text(writer.out) } else { Ok(Value::Undefined) }
}

/// The statement, arguments and types of a call that runs one.
fn query(machine: &mut Machine<'_>, name: &str, statement: &Value, rest: &[Value]) -> Done<Value> {
    let planned = match machine.object(statement) {
        Some(Object::Instance(instance)) => match (instance.fields.named("*plan*"), instance.fields.named("*types*")) {
            (Some(sql), Some(types)) => Some((sql.clone(), types.clone())),
            _ => None,
        },
        _ => None,
    };
    let (sql, types) = match planned {
        Some((sql, types)) => (sql, machine.values(&types)?),
        None => (statement.clone(), Vec::new()),
    };
    let given = match rest {
        [list] if matches!(machine.object(list), Some(Object::List(_))) => machine.values(list)?,
        rest => rest.to_vec(),
    };
    let mut arguments = Vec::with_capacity(given.len());
    for value in &given {
        arguments.push(data_of(machine, value, 0)?);
    }
    let types: Vec<String> = types.iter().map(|name| name.as_text().unwrap_or_default().to_owned()).collect();
    let sql = text_of(machine, &sql)?;
    let answer = machine.query(&sql, &arguments, &types, None)?;
    let Some(names) = &answer.columns else {
        return Ok(Value::Float(answer.processed as f64));
    };
    let mut rows = Vec::with_capacity(answer.rows.len());
    for row in &answer.rows {
        let mut fields = Table::default();
        for (name, value) in names.iter().zip(row) {
            let value = value_of(machine, value)?;
            fields.set_named(name, value);
        }
        rows.push(machine.add(Object::Instance(Instance { fields, ..Instance::default() }))?);
        machine.spend(1)?;
    }
    if name != "cursor" {
        return machine.list(rows);
    }
    let rows = machine.add(Object::Iterator(Iteration::Cursor { rows, at: 0 }))?;
    let mut fields = Table::default();
    fields.set_named("*rows*", rows);
    let parent = Some(prototype(machine, "Cursor"));
    machine.add(Object::Instance(Instance { parent, fields, is_frozen: false }))
}

fn message_of(machine: &mut Machine<'_>, values: &[Value]) -> Done<String> {
    let mut words = Vec::with_capacity(values.len());
    for value in values {
        words.push(text_of(machine, value)?);
    }
    Ok(words.join(" "))
}

fn report(machine: &mut Machine<'_>, level: f64, values: &[Value]) -> Done<Value> {
    let message = message_of(machine, values)?;
    let severity = match level {
        level if level >= 20.0 => return Err(Throw::Value(error(machine, "Error", message)?)),
        level if level >= 19.0 => Severity::Warning,
        level if level >= 18.0 => Severity::Notice,
        level if level >= 17.0 => Severity::Info,
        level if level >= 15.0 => Severity::Log,
        _ => Severity::Debug,
    };
    machine.host.report(severity, &HostError { message, ..HostError::default() });
    Ok(Value::Undefined)
}

fn cursor_rows(machine: &Machine<'_>, cursor: &Value) -> Option<Value> {
    match machine.object(cursor) {
        Some(Object::Instance(instance)) => instance.fields.named("*rows*").cloned(),
        _ => None,
    }
}

fn session(machine: &mut Machine<'_>, name: &str, this: &Value, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    let rest = arguments.values.get(1..).unwrap_or_default();
    match name {
        "plv8.execute" | "plv8.cursor" => query(machine, name.trim_start_matches("plv8."), &first, rest),
        "PreparedPlan.execute" | "PreparedPlan.cursor" => {
            query(machine, name.trim_start_matches("PreparedPlan."), this, &arguments.values)
        }
        "PreparedPlan.free" => Ok(Value::Undefined),
        "plv8.prepare" => {
            let sql = text_of(machine, &first)?;
            let checked = machine.host.check_query(&sql);
            checked.map_err(|refused| machine.host_error(refused))?;
            let types = match rest {
                [list] if matches!(machine.object(list), Some(Object::List(_))) => machine.values(list)?,
                rest => rest.to_vec(),
            };
            let mut fields = Table::default();
            fields.set_named("*plan*", Value::text(sql));
            fields.set_named("*types*", machine.list(types)?);
            let parent = Some(prototype(machine, "PreparedPlan"));
            machine.add(Object::Instance(Instance { parent, fields, is_frozen: false }))
        }
        "Cursor.fetch" | "Cursor.move" => {
            let Some(rows) = cursor_rows(machine, this) else {
                return Err(machine.raise("Error", "the cursor is closed"));
            };
            let Value::Float(count) = first else {
                return Ok(machine.next(&rows)?.unwrap_or(Value::Undefined));
            };
            let count = count.trunc();
            if count < 0.0 {
                if let Some(Object::Iterator(Iteration::Cursor { at, .. })) = machine.object_mut(&rows) {
                    *at = at.saturating_sub(-count as usize);
                }
                return Ok(Value::Undefined);
            }
            let mut fetched = Vec::new();
            while (fetched.len() as f64) < count {
                match machine.next(&rows)? {
                    Some(row) => fetched.push(row),
                    None => break,
                }
                machine.spend(1)?;
            }
            if name == "Cursor.move" { Ok(Value::Undefined) } else { machine.list(fetched) }
        }
        "Cursor.close" => {
            if let Some(Object::Instance(instance)) = machine.object_mut(this) {
                instance.fields.clear();
            }
            Ok(Value::Undefined)
        }
        "plv8.elog" => {
            let level = number_of(machine, &first)?;
            report(machine, level, rest)
        }
        "plv8.return_next" => {
            let row = data_of(machine, &first, 0)?;
            machine.add_row(row)?;
            Ok(Value::Undefined)
        }
        "plv8.subtransaction" => {
            let begun = machine.host.begin_subtransaction();
            begun.map_err(|refused| machine.host_error(refused))?;
            let result = machine.call(&first, Value::Undefined, Arguments::default());
            let ended = machine.host.end_subtransaction(result.is_ok());
            let value = result?;
            ended.map_err(|refused| machine.host_error(refused))?;
            Ok(value)
        }
        "plv8.quote_literal" => text_of(machine, &first).map(|text| Value::text(quote_literal(&text))),
        "plv8.quote_ident" => text_of(machine, &first).map(|text| Value::text(quote_ident(&text))),
        "plv8.quote_nullable" if first.is_nullish() => Ok(Value::text("NULL")),
        "plv8.quote_nullable" => text_of(machine, &first).map(|text| Value::text(quote_literal(&text))),
        "plv8.find_function" => {
            let name = text_of(machine, &first)?;
            Ok(Value::Method(Rc::new((Value::text(name), Rc::from("*database*")))))
        }
        "plv8.commit" | "plv8.rollback" => {
            let refused = HostError { sqlstate: "2D000".to_owned(), message: "invalid transaction termination".to_owned(), ..HostError::default() };
            Err(Throw::Value(database_error(machine, refused)?))
        }
        "plv8.get_window_object" => Err(machine.raise("Error", "window functions can't be written in JavaScript")),
        "console.error" | "console.warn" | "plv8.warning" => report(machine, 19.0, &arguments.values),
        "plv8.log" => report(machine, 15.0, &arguments.values),
        "plv8.debug" => report(machine, 14.0, &arguments.values),
        "plv8.info" => report(machine, 17.0, &arguments.values),
        "plv8.error" => report(machine, 21.0, &arguments.values),
        _ => report(machine, 18.0, &arguments.values),
    }
}

/// Calls a function of the database that `plv8.find_function` found.
pub(super) fn call_database(machine: &mut Machine<'_>, name: &str, arguments: &Arguments) -> Done<Value> {
    let mut data = Vec::with_capacity(arguments.len());
    for value in &arguments.values {
        data.push(data_of(machine, value, 0)?);
    }
    let answer = machine.host.call_function(name, &data);
    let answer = answer.map_err(|refused| machine.host_error(refused))?;
    value_of(machine, &answer)
}

pub(crate) fn call_builtin(machine: &mut Machine<'_>, name: &'static str, this: Value, arguments: Arguments) -> Done<Value> {
    if let Some(class) = error_class(name) {
        if matches!(machine.object(&this), Some(Object::Instance(_))) && ops::is_error(machine, &this) {
            fill_error(machine, &this, class, &arguments)?;
            return Ok(Value::Undefined);
        }
        return construct(machine, class, arguments);
    }
    let first = arguments.at(0);
    if let Some((object, function)) = name.split_once('.') {
        return match object {
            "Math" => mathematics(machine, function, &arguments),
            "plv8" | "PreparedPlan" | "Cursor" | "console" => session(machine, name, &this, &arguments),
            "Object" => objects(machine, function, &arguments),
            _ => static_call(machine, name, function, &arguments),
        };
    }
    match name {
        "Array" | "RegExp" => construct(machine, name, arguments),
        "Object" => match this {
            Value::Object(_) if arguments.values.is_empty() => Ok(Value::Undefined),
            _ => construct(machine, name, arguments),
        },
        "String" => {
            if arguments.values.is_empty() {
                return Ok(Value::text(""));
            }
            let text = text_of(machine, &first)?;
            match text.strip_prefix("@@") {
                Some(symbol) => Ok(Value::text(format!("Symbol({})", symbol.split('\u{0}').next().unwrap_or_default()))),
                None => machine.text(text),
            }
        }
        "Number" => match first {
            Value::Integer(number) => Ok(Value::Float(number as f64)),
            _ if arguments.values.is_empty() => Ok(Value::Float(0.0)),
            first => number_of(machine, &first).map(Value::Float),
        },
        "Boolean" => machine.is_true(&first).map(Value::Boolean),
        "BigInt" => match &first {
            Value::Integer(_) => Ok(first),
            Value::Boolean(value) => Ok(Value::Integer(i128::from(*value))),
            Value::Float(number) if number.fract() == 0.0 && number.abs() < 1.7e38 => Ok(Value::Integer(*number as i128)),
            Value::Float(_) => {
                let shown = shown(machine, &first);
                Err(machine.raise("RangeError", format!("The number {shown} cannot be converted to a BigInt because it is not an integer")))
            }
            _ => {
                let text = text_of(machine, &first)?;
                match text.trim().parse::<i128>() {
                    Ok(number) => Ok(Value::Integer(number)),
                    Err(_) if text.trim().is_empty() => Ok(Value::Integer(0)),
                    Err(_) => Err(machine.raise("SyntaxError", format!("Cannot convert {text} to a BigInt"))),
                }
            }
        },
        "Symbol" => {
            let name = if matches!(first, Value::Undefined) { String::new() } else { text_of(machine, &first)? };
            let unique = machine.heap.add(Object::Cell(Value::Unset));
            machine.hold(&Value::Object(unique));
            let place = machine.builtin_objects.len();
            machine.builtin_objects.insert(Rc::from(format!("symbol:{place}")), unique);
            Ok(Value::text(format!("@@{name}\u{0}{place}")))
        }
        "Date" => {
            let now = machine.host.now() * 1000.0;
            let date = machine.add(Object::Date(now))?;
            text_of(machine, &date).map(Value::text)
        }
        "parseInt" => {
            let text = text_of(machine, &first)?;
            let radix = whole_of(machine, &arguments.at(1))?;
            Ok(Value::Float(parse_integer(&text, radix)))
        }
        "parseFloat" => text_of(machine, &first).map(|text| Value::Float(parse_float(&text))),
        "isNaN" => number_of(machine, &first).map(|number| Value::Boolean(number.is_nan())),
        "isFinite" => number_of(machine, &first).map(|number| Value::Boolean(number.is_finite())),
        "encodeURIComponent" | "encodeURI" => {
            let text = text_of(machine, &first)?;
            let kept = if name == "encodeURI" { "-_.!~*'();/?:@&=+$,#" } else { "-_.!~*'()" };
            machine.text(encoded(&text, kept))
        }
        "decodeURIComponent" | "decodeURI" => {
            let text = text_of(machine, &first)?;
            match decoded(&text, if name == "decodeURI" { ";/?:@&=+$,#" } else { "" }) {
                Some(text) => machine.text(text),
                None => Err(machine.raise("URIError", "URI malformed")),
            }
        }
        "structuredClone" => cloned(machine, &first, 0),
        "Function" => Err(machine.raise("Error", "a database function can't make functions from text")),
        _ => Err(machine.raise("TypeError", format!("Constructor {name} requires 'new'"))),
    }
}

fn cloned(machine: &mut Machine<'_>, value: &Value, nesting: usize) -> Done<Value> {
    if nesting > MOST_NESTING {
        return Err(machine.raise("RangeError", "Maximum call stack size exceeded"));
    }
    machine.spend(1)?;
    match machine.object(value) {
        Some(Object::List(values)) => {
            let values = values.clone();
            let values = values.iter().map(|value| cloned(machine, value, nesting + 1)).collect::<Done<Vec<Value>>>()?;
            machine.list(values)
        }
        Some(Object::Instance(_)) => {
            let mut fields = Table::default();
            for (name, value) in entries(machine, value)? {
                let value = cloned(machine, &value, nesting + 1)?;
                fields.set_named(name.as_text().unwrap_or_default(), value);
            }
            machine.add(Object::Instance(Instance { fields, ..Instance::default() }))
        }
        Some(kept @ (Object::Map(table) | Object::Set(table))) => {
            let is_map = matches!(kept, Object::Map(_));
            let table = table.clone();
            let mut copy = Table::default();
            for (key, shown, value) in table.iter() {
                let value = cloned(machine, value, nesting + 1)?;
                copy.insert(key.clone(), shown.clone(), value);
            }
            machine.add(if is_map { Object::Map(copy) } else { Object::Set(copy) })
        }
        Some(Object::Date(milliseconds)) => {
            let milliseconds = *milliseconds;
            machine.add(Object::Date(milliseconds))
        }
        Some(Object::Bytes(bytes)) => {
            let bytes = bytes.clone();
            machine.add(Object::Bytes(bytes))
        }
        Some(Object::Function(_)) => {
            let shown = shown(machine, value);
            Err(machine.raise("Error", format!("{shown} could not be cloned.")))
        }
        _ => Ok(value.clone()),
    }
}

fn static_call(machine: &mut Machine<'_>, name: &'static str, function: &str, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    match name {
        "Array.isArray" => Ok(Value::Boolean(matches!(machine.object(&first), Some(Object::List(_) | Object::Match { .. })))),
        "Array.of" => machine.list(arguments.values.clone()),
        "Array.from" => {
            let is_iterable = matches!(first, Value::Text(_)) || (!first.is_nullish() && (!matches!(machine.object(&first), Some(Object::Instance(_))) || ops::find(machine, &first, ITERATOR)?.is_some()));
            let values = if is_iterable {
                machine.values(&first)?
            } else {
                let length = get_attribute(machine, &first, &Rc::from("length"))?;
                let length = whole_of(machine, &length)?.max(0.0);
                if length > (1 << 24) as f64 {
                    return Err(machine.raise("RangeError", "Invalid array length"));
                }
                let mut values = Vec::with_capacity(length as usize);
                for at in 0..length as usize {
                    machine.spend(1)?;
                    values.push(get_index(machine, &first, &Value::Float(at as f64))?);
                }
                values
            };
            let convert = arguments.at(1);
            if convert.is_nullish() {
                return machine.list(values);
            }
            let mut converted = Vec::with_capacity(values.len());
            for (at, value) in values.into_iter().enumerate() {
                converted.push(machine.call(&convert, arguments.at(2), Arguments::of(vec![value, Value::Float(at as f64)]))?);
            }
            machine.list(converted)
        }
        "BigInt.asIntN" | "BigInt.asUintN" => {
            let bits = whole_of(machine, &first)?.clamp(0.0, 126.0) as u32;
            let Value::Integer(number) = arguments.at(1) else {
                return Err(machine.raise("TypeError", "Cannot convert the value to a BigInt"));
            };
            let size = 1i128 << bits;
            let unsigned = number.rem_euclid(size);
            Ok(Value::Integer(if function == "asIntN" && unsigned >= size / 2 { unsigned - size } else { unsigned }))
        }
        "Date.now" => Ok(Value::Float((machine.host.now() * 1000.0).floor())),
        "Date.UTC" => date_parts(machine, arguments).map(Value::Float),
        "Date.parse" => {
            let text = text_of(machine, &first)?;
            Ok(Value::Float(calendar::parse(&text).map_or(f64::NAN, |milliseconds| milliseconds as f64)))
        }
        "JSON.stringify" => stringify(machine, arguments),
        "JSON.parse" => {
            let source = text_of(machine, &first)?;
            let value = match json::parse(&source) {
                Ok(json) => json_value(machine, json)?,
                Err((message, at)) => {
                    let place = ops::length(source.get(..at).unwrap_or(&source));
                    return Err(machine.raise("SyntaxError", format!("{message} in JSON at position {place}")));
                }
            };
            let reviver = arguments.at(1);
            if !ops::is_callable(machine, &reviver) {
                return Ok(value);
            }
            let holder = object_of(machine, vec![(String::new(), value)])?;
            revived(machine, &holder, &Value::text(""), &reviver, 0)
        }
        "Map.groupBy" => {
            let mut table = Table::default();
            for (key, values) in grouped(machine, arguments)? {
                let values = machine.list(values)?;
                table.insert(ops::key(&key), key, values);
            }
            machine.add(Object::Map(table))
        }
        "Number.isFinite" => Ok(Value::Boolean(matches!(first, Value::Float(number) if number.is_finite()))),
        "Number.isNaN" => Ok(Value::Boolean(matches!(first, Value::Float(number) if number.is_nan()))),
        "Number.isInteger" => Ok(Value::Boolean(matches!(first, Value::Float(number) if number.is_finite() && number.fract() == 0.0))),
        "Number.isSafeInteger" => {
            Ok(Value::Boolean(matches!(first, Value::Float(number) if number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0)))
        }
        "Number.parseFloat" | "Number.parseInt" => {
            call_builtin(machine, if function == "parseInt" { "parseInt" } else { "parseFloat" }, Value::Undefined, arguments.clone())
        }
        "Reflect.apply" => {
            let values = machine.values(&arguments.at(2))?;
            machine.call(&first, arguments.at(1), Arguments::of(values))
        }
        "Reflect.construct" => {
            let values = machine.values(&arguments.at(1))?;
            machine.construct(&first, Arguments::of(values))
        }
        "Reflect.get" => get_index(machine, &first, &arguments.at(1)),
        "Reflect.set" => super::set_index(machine, &first, &arguments.at(1), arguments.at(2)).map(|()| Value::Boolean(true)),
        "Reflect.deleteProperty" => super::delete_index(machine, &first, &arguments.at(1)).map(|()| Value::Boolean(true)),
        "Reflect.has" => super::binary(machine, crate::machine::tree::Binary::In, arguments.at(1), first),
        "Reflect.ownKeys" | "Reflect.getPrototypeOf" => objects(machine, function, arguments),
        "String.fromCharCode" => {
            let mut units = Vec::with_capacity(arguments.len());
            for value in &arguments.values {
                units.push(to_int32(number_of(machine, value)?) as u16);
            }
            machine.text(String::from_utf16_lossy(&units))
        }
        "String.fromCodePoint" => {
            let mut text = String::new();
            for value in &arguments.values {
                let code = number_of(machine, value)?;
                match char::from_u32(code as u32).filter(|_| code >= 0.0 && code.fract() == 0.0) {
                    Some(letter) => text.push(letter),
                    None => return Err(machine.raise("RangeError", format!("Invalid code point {}", number_text(code, false)))),
                }
            }
            machine.text(text)
        }
        "Symbol.for" => text_of(machine, &first).map(|name| Value::text(format!("@@{name}"))),
        "Uint8Array.from" => construct(machine, "Uint8Array", arguments.clone()),
        "Uint8Array.of" => {
            let values = machine.list(arguments.values.clone())?;
            construct(machine, "Uint8Array", Arguments::of(vec![values]))
        }
        _ => Err(machine.raise("TypeError", format!("{name} is not a function"))),
    }
}
