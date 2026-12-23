//! The methods of JavaScript's built-in values.

use super::ops::{self, ITERATOR, byte_place, get_attribute, is_callable, length, number_of, part, property_name, text_of, whole_of};
use super::{builtins, object_of};
use crate::calendar::Moment;
use crate::machine::{Arguments, Done, Iteration, Machine, Object, Order, Table, Throw, Value};
use crate::pattern::{Pattern, Spans, group_text};
use crate::text::number_text;
use std::cmp::Ordering;
use std::rc::Rc;

const ARRAY: &[&str] = &[
    "at", "concat", "copyWithin", "entries", "every", "fill", "filter", "find", "findIndex", "findLast", "findLastIndex", "flat", "flatMap",
    "forEach", "includes", "indexOf", "join", "keys", "lastIndexOf", "map", "pop", "push", "reduce", "reduceRight", "reverse", "shift",
    "slice", "some", "sort", "splice", "toReversed", "toSorted", "toSpliced", "toString", "toLocaleString", "unshift", "values", "with",
    ITERATOR,
];
const TEXT: &[&str] = &[
    "at", "charAt", "charCodeAt", "codePointAt", "concat", "endsWith", "includes", "indexOf", "lastIndexOf", "localeCompare", "match",
    "matchAll", "normalize", "padEnd", "padStart", "repeat", "replace", "replaceAll", "search", "slice", "split", "startsWith", "substr",
    "substring", "toLocaleLowerCase", "toLocaleUpperCase", "toLowerCase", "toString", "toUpperCase", "trim", "trimEnd", "trimLeft",
    "trimRight", "trimStart", "valueOf", ITERATOR,
];
const NUMBER: &[&str] = &["toExponential", "toFixed", "toLocaleString", "toPrecision", "toString", "valueOf"];
const FUNCTION: &[&str] = &["apply", "bind", "call", "toString"];
const MAP: &[&str] = &["clear", "delete", "entries", "forEach", "get", "has", "keys", "set", "values", ITERATOR];
const SET: &[&str] = &[
    "add", "clear", "delete", "difference", "entries", "forEach", "has", "intersection", "isDisjointFrom", "isSubsetOf", "isSupersetOf",
    "keys", "symmetricDifference", "union", "values", ITERATOR,
];
const PATTERN: &[&str] = &["exec", "test", "toString"];
const ITERATION: &[&str] = &["next", "return", "throw", "toArray", ITERATOR];
const DATE: &[&str] = &[
    "getDate", "getDay", "getFullYear", "getHours", "getMilliseconds", "getMinutes", "getMonth", "getSeconds", "getTime",
    "getTimezoneOffset", "getUTCDate", "getUTCDay", "getUTCFullYear", "getUTCHours", "getUTCMilliseconds", "getUTCMinutes", "getUTCMonth",
    "getUTCSeconds", "setDate", "setFullYear", "setHours", "setMilliseconds", "setMinutes", "setMonth", "setSeconds", "setTime",
    "setUTCDate", "setUTCFullYear", "setUTCHours", "setUTCMilliseconds", "setUTCMinutes", "setUTCMonth", "setUTCSeconds", "toDateString",
    "toISOString", "toJSON", "toLocaleDateString", "toLocaleString", "toLocaleTimeString", "toString", "toTimeString", "toUTCString",
    "valueOf",
];
const OBJECT: &[&str] = &["hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable", "toLocaleString", "toString", "valueOf"];
const PLAN: &[&str] = &["cursor", "execute", "free"];
const CURSOR: &[&str] = &["close", "fetch", "move"];

pub(super) fn has(kind: &str, name: &str) -> bool {
    let names = match kind {
        "Array" => ARRAY,
        "String" | "Symbol" => TEXT,
        "Number" | "BigInt" => NUMBER,
        "Function" => FUNCTION,
        "Map" => MAP,
        "Set" => SET,
        "RegExp" => PATTERN,
        "Iterator" => ITERATION,
        "Date" => DATE,
        "Uint8Array" => ARRAY,
        "Object" => OBJECT,
        "PreparedPlan" => PLAN,
        "Cursor" => CURSOR,
        "Error" => &["toString"],
        _ => &[],
    };
    names.contains(&name)
}

fn no_method(machine: &mut Machine<'_>, receiver: &Value, name: &str) -> Throw {
    let shown = ops::shown(machine, receiver);
    machine.raise("TypeError", format!("{shown}.{name} is not a function"))
}

pub(crate) fn call_method(machine: &mut Machine<'_>, receiver: &Value, name: &Rc<str>, arguments: Arguments) -> Done<Value> {
    match (&**name, receiver) {
        ("*database*", Value::Text(function)) => return builtins::call_database(machine, function, &arguments),
        ("*bound*", _) => {
            let mut values = machine.values(receiver)?;
            let given = values.split_off(2.min(values.len()));
            let this = values.pop().unwrap_or(Value::Undefined);
            let function = values.pop().unwrap_or(Value::Undefined);
            let values = given.into_iter().chain(arguments.values).collect();
            return machine.call(&function, this, Arguments::of(values));
        }
        _ => {}
    }
    let kind = ops::kind_of(machine, receiver);
    match kind {
        "Function" if FUNCTION.contains(&&**name) => return function_method(machine, receiver, name, &arguments),
        "Array" if ARRAY.contains(&&**name) => return array_method(machine, receiver, name, &arguments),
        "Uint8Array" if ARRAY.contains(&&**name) => return bytes_method(machine, receiver, name, &arguments),
        "String" | "Symbol" if TEXT.contains(&&**name) => {
            if let Value::Text(text) = receiver {
                return text_method(machine, &Rc::clone(text), name, &arguments);
            }
        }
        "Number" | "BigInt" => return number_method(machine, receiver, name, &arguments),
        "Map" if MAP.contains(&&**name) => return map_method(machine, receiver, name, &arguments),
        "Set" if SET.contains(&&**name) => return set_method(machine, receiver, name, &arguments),
        "RegExp" if PATTERN.contains(&&**name) => return pattern_method(machine, receiver, name, &arguments),
        "Iterator" if ITERATION.contains(&&**name) => return iterator_method(machine, receiver, name, &arguments),
        "Date" if DATE.contains(&&**name) => return date_method(machine, receiver, name, &arguments),
        "Object" if PLAN.contains(&&**name) || CURSOR.contains(&&**name) => {
            let function = match &**name {
                "cursor" => "PreparedPlan.cursor",
                "execute" => "PreparedPlan.execute",
                "free" => "PreparedPlan.free",
                "close" => "Cursor.close",
                "fetch" => "Cursor.fetch",
                _ => "Cursor.move",
            };
            return builtins::call_builtin(machine, function, receiver.clone(), arguments);
        }
        _ => {}
    }
    object_method(machine, receiver, name, &arguments)
}

fn object_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    match name {
        "hasOwnProperty" | "propertyIsEnumerable" => {
            let name = property_name(machine, &arguments.at(0))?;
            Ok(Value::Boolean(ops::has_own(machine, receiver, &name)))
        }
        "isPrototypeOf" => {
            let mut above = arguments.at(0);
            for _ in 0..1000 {
                above = match machine.object(&above) {
                    Some(Object::Instance(instance)) => instance.parent.map_or(Value::Null, Value::Object),
                    _ => return Ok(Value::Boolean(false)),
                };
                if above.is_same(receiver) {
                    return Ok(Value::Boolean(true));
                }
            }
            Ok(Value::Boolean(false))
        }
        "valueOf" => Ok(receiver.clone()),
        "toString" | "toLocaleString" => {
            if ops::is_error(machine, receiver) {
                let name = get_attribute(machine, receiver, &Rc::from("name"))?;
                let message = get_attribute(machine, receiver, &Rc::from("message"))?;
                let (name, message) = (text_of(machine, &name)?, text_of(machine, &message)?);
                return Ok(Value::text(match (name.is_empty(), message.is_empty()) {
                    (true, _) => message,
                    (_, true) => name,
                    _ => format!("{name}: {message}"),
                }));
            }
            if let Value::Boolean(value) = receiver {
                return Ok(Value::text(value.to_string()));
            }
            let kind = match receiver {
                Value::Null => "Null",
                Value::Undefined | Value::Unset => "Undefined",
                _ => ops::kind_of(machine, receiver),
            };
            let tag = if kind == "Object" { ops::find(machine, receiver, "@@toStringTag")? } else { None };
            let tag = tag.as_ref().and_then(Value::as_text).unwrap_or(kind).to_owned();
            Ok(Value::text(format!("[object {tag}]")))
        }
        _ => Err(no_method(machine, receiver, name)),
    }
}

fn function_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let this = arguments.at(0);
    let rest = arguments.values.get(1..).unwrap_or_default().to_vec();
    match name {
        "call" | "apply" => {
            let values = if name == "call" {
                rest
            } else {
                match rest.first() {
                    Some(list) if !list.is_nullish() => machine.values(list)?,
                    _ => Vec::new(),
                }
            };
            if let Value::Method(bound) = receiver
                && !bound.1.starts_with('*')
            {
                return call_method(machine, &this, &bound.1, Arguments::of(values));
            }
            machine.call(receiver, this, Arguments::of(values))
        }
        "bind" => {
            let function = match receiver {
                Value::Method(bound) if !bound.1.starts_with('*') => Value::Method(Rc::new((this.clone(), Rc::clone(&bound.1)))),
                receiver => receiver.clone(),
            };
            let kept = machine.tuple([function, this].into_iter().chain(rest).collect())?;
            Ok(Value::Method(Rc::new((kept, Rc::from("*bound*")))))
        }
        _ => match receiver {
            Value::Object(_) => {
                let name = ops::shown(machine, receiver);
                Ok(Value::text(format!("function {name}() {{ [code] }}")))
            }
            _ => text_of(machine, receiver).map(Value::text),
        },
    }
}

/// A place counted from the end when it is negative, within `length`.
fn relative(machine: &mut Machine<'_>, value: &Value, length: usize, missing: usize) -> Done<usize> {
    if matches!(value, Value::Undefined) {
        return Ok(missing);
    }
    let at = whole_of(machine, value)?;
    Ok(if at < 0.0 { (at + length as f64).max(0.0) as usize } else { at.min(length as f64) as usize })
}

fn call_with(machine: &mut Machine<'_>, function: &Value, this: &Value, value: Value, at: usize, list: &Value) -> Done<Value> {
    machine.call(function, this.clone(), Arguments::of(vec![value, Value::Float(at as f64), list.clone()]))
}

fn needs_function(machine: &mut Machine<'_>, function: &Value) -> Done<()> {
    if is_callable(machine, function) {
        return Ok(());
    }
    let shown = ops::shown(machine, function);
    Err(machine.raise("TypeError", format!("{shown} is not a function")))
}

fn list_values(machine: &Machine<'_>, list: &Value) -> Vec<Value> {
    match machine.object(list) {
        Some(Object::List(values) | Object::Tuple(values)) => values.clone(),
        _ => Vec::new(),
    }
}

fn set_values(machine: &mut Machine<'_>, list: &Value, new: Vec<Value>) {
    if let Some(Object::List(values)) = machine.object_mut(list) {
        *values = new;
    }
}

fn sorted(machine: &mut Machine<'_>, mut values: Vec<Value>, compare: &Value) -> Done<Vec<Value>> {
    let before = values.len();
    values.retain(|value| !matches!(value, Value::Undefined));
    let missing = before - values.len();
    machine.spend(before as u64 * 2)?;
    if matches!(compare, Value::Undefined) {
        let mut named = Vec::with_capacity(values.len());
        for value in values {
            named.push((text_of(machine, &value)?.encode_utf16().collect::<Vec<u16>>(), value));
        }
        named.sort_by(|left, right| left.0.cmp(&right.0));
        values = named.into_iter().map(|(_, value)| value).collect();
    } else {
        needs_function(machine, compare)?;
        values = merged(machine, values, compare)?;
    }
    values.extend(std::iter::repeat_n(Value::Undefined, missing));
    Ok(values)
}

fn merged(machine: &mut Machine<'_>, mut left: Vec<Value>, compare: &Value) -> Done<Vec<Value>> {
    if left.len() < 2 {
        return Ok(left);
    }
    let right = left.split_off(left.len() / 2);
    let left = merged(machine, left, compare)?;
    let right = merged(machine, right, compare)?;
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
    while let (Some(first), Some(second)) = (left.peek(), right.peek()) {
        let order = machine.call(compare, Value::Undefined, Arguments::of(vec![first.clone(), second.clone()]))?;
        let takes_right = number_of(machine, &order)? > 0.0;
        out.extend(if takes_right { right.next() } else { left.next() });
    }
    out.extend(left);
    out.extend(right);
    Ok(out)
}

fn flattened(machine: &mut Machine<'_>, values: Vec<Value>, depth: f64, out: &mut Vec<Value>) -> Done<()> {
    machine.spend(values.len() as u64)?;
    machine.charge(values.len() * size_of::<Value>())?;
    for value in values {
        match machine.object(&value) {
            Some(Object::List(inner)) if depth >= 1.0 => {
                let inner = inner.clone();
                flattened(machine, inner, (depth - 1.0).min(100.0), out)?;
            }
            _ => out.push(value),
        }
    }
    Ok(())
}

fn joined(machine: &mut Machine<'_>, values: &[Value], mark: &str) -> Done<Value> {
    let mut out = String::new();
    for (at, value) in values.iter().enumerate() {
        if at > 0 {
            out.push_str(mark);
        }
        if !value.is_nullish() {
            out.push_str(&text_of(machine, value)?);
        }
        machine.check_text_bytes(out.len())?;
    }
    machine.text(out)
}

fn pairs(machine: &mut Machine<'_>, pairs: Vec<(Value, Value)>) -> Done<Value> {
    let mut values = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        values.push(machine.list(vec![key, value])?);
    }
    machine.add(Object::Iterator(Iteration::Values { values, at: 0 }))
}

fn array_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let list = &match machine.object(receiver) {
        Some(Object::Match { .. }) => {
            let values = machine.values(receiver)?;
            machine.list(values)?
        }
        _ => receiver.clone(),
    };
    let count = match machine.object(list) {
        Some(Object::List(values) | Object::Tuple(values)) => values.len(),
        _ => 0,
    };
    let first = arguments.at(0);
    let this = arguments.at(1);
    if !matches!(name, "push" | "pop" | "at" | "entries" | "keys" | "values" | ITERATOR) {
        machine.spend(count as u64 / 8)?;
    }
    match name {
        "push" => {
            machine.charge(arguments.len() * size_of::<Value>())?;
            if let Some(Object::List(values)) = machine.object_mut(list) {
                values.extend(arguments.values.iter().cloned());
            }
            Ok(Value::Float((count + arguments.len()) as f64))
        }
        "pop" => Ok(match machine.object_mut(list) {
            Some(Object::List(values)) => values.pop().unwrap_or(Value::Undefined),
            _ => Value::Undefined,
        }),
        "shift" => Ok(match machine.object_mut(list) {
            Some(Object::List(values)) if !values.is_empty() => values.remove(0),
            _ => Value::Undefined,
        }),
        "unshift" => {
            machine.charge(arguments.len() * size_of::<Value>())?;
            if let Some(Object::List(values)) = machine.object_mut(list) {
                drop(values.splice(0..0, arguments.values.iter().cloned()));
            }
            Ok(Value::Float((count + arguments.len()) as f64))
        }
        "at" => {
            let at = whole_of(machine, &first)?;
            let at = if at < 0.0 { at + count as f64 } else { at };
            Ok(if at < 0.0 { Value::Undefined } else { list_values(machine, list).get(at as usize).cloned().unwrap_or(Value::Undefined) })
        }
        "slice" => {
            let start = relative(machine, &first, count, 0)?;
            let end = relative(machine, &this, count, count)?;
            let values = list_values(machine, list).get(start..end.max(start)).unwrap_or_default().to_vec();
            machine.list(values)
        }
        "splice" | "toSpliced" => {
            let start = relative(machine, &first, count, 0)?;
            let removed = match arguments.len() {
                0 => 0,
                1 => count - start,
                _ => whole_of(machine, &this)?.clamp(0.0, (count - start) as f64) as usize,
            };
            let new = arguments.values.get(2..).unwrap_or_default().to_vec();
            machine.charge(new.len() * size_of::<Value>())?;
            let mut values = list_values(machine, list);
            let taken: Vec<Value> = values.splice(start..start + removed, new).collect();
            if name == "toSpliced" {
                return machine.list(values);
            }
            set_values(machine, list, values);
            machine.list(taken)
        }
        "concat" => {
            let mut values = list_values(machine, list);
            for more in &arguments.values {
                match machine.object(more) {
                    Some(Object::List(more)) => values.extend(more.iter().cloned()),
                    _ => values.push(more.clone()),
                }
            }
            machine.list(values)
        }
        "join" | "toString" | "toLocaleString" => {
            let mark = if name != "join" || matches!(first, Value::Undefined) { ",".to_owned() } else { text_of(machine, &first)? };
            let values = list_values(machine, list);
            joined(machine, &values, &mark)
        }
        "reverse" | "toReversed" => {
            let mut values = list_values(machine, list);
            values.reverse();
            if name == "toReversed" {
                return machine.list(values);
            }
            set_values(machine, list, values);
            Ok(list.clone())
        }
        "sort" | "toSorted" => {
            let values = list_values(machine, list);
            let values = sorted(machine, values, &first)?;
            if name == "toSorted" {
                return machine.list(values);
            }
            set_values(machine, list, values);
            Ok(list.clone())
        }
        "with" => {
            let mut values = list_values(machine, list);
            let at = whole_of(machine, &first)?;
            let at = if at < 0.0 { at + count as f64 } else { at };
            match values.get_mut(at as usize).filter(|_| at >= 0.0) {
                Some(slot) => *slot = this,
                None => return Err(machine.raise("RangeError", "Invalid index")),
            }
            machine.list(values)
        }
        "fill" => {
            let start = relative(machine, &this, count, 0)?;
            let end = relative(machine, &arguments.at(2), count, count)?;
            if let Some(Object::List(values)) = machine.object_mut(list) {
                values.iter_mut().take(end).skip(start).for_each(|slot| *slot = first.clone());
            }
            Ok(list.clone())
        }
        "copyWithin" => {
            let target = relative(machine, &first, count, 0)?;
            let start = relative(machine, &this, count, 0)?;
            let end = relative(machine, &arguments.at(2), count, count)?;
            let mut values = list_values(machine, list);
            let moved = values.get(start..end.max(start)).unwrap_or_default().to_vec();
            for (slot, value) in values.iter_mut().skip(target).zip(moved) {
                *slot = value;
            }
            set_values(machine, list, values);
            Ok(list.clone())
        }
        "flat" => {
            let depth = if matches!(first, Value::Undefined) { 1.0 } else { number_of(machine, &first)? };
            let mut out = Vec::new();
            let values = list_values(machine, list);
            flattened(machine, values, depth, &mut out)?;
            machine.list(out)
        }
        "indexOf" | "includes" | "lastIndexOf" => {
            let values = list_values(machine, list);
            let is_nan = |value: &Value| matches!(value, Value::Float(number) if number.is_nan());
            let matches_first = |value: &Value| ops::strictly_equal(value, &first) || (name == "includes" && is_nan(value) && is_nan(&first));
            if name == "lastIndexOf" {
                return Ok(Value::Float(values.iter().rposition(matches_first).map_or(-1.0, |at| at as f64)));
            }
            let start = relative(machine, &this, count, 0)?;
            let found = values.iter().skip(start).position(matches_first).map(|at| at + start);
            Ok(if name == "includes" { Value::Boolean(found.is_some()) } else { Value::Float(found.map_or(-1.0, |at| at as f64)) })
        }
        "keys" => {
            let values = (0..count).map(|at| Value::Float(at as f64)).collect();
            machine.add(Object::Iterator(Iteration::Values { values, at: 0 }))
        }
        "values" | ITERATOR => match list {
            Value::Object(at) => machine.add(Object::Iterator(Iteration::List { list: *at, at: 0, step: Order::Forward })),
            _ => machine.iterate(list),
        },
        "entries" => {
            let entries = list_values(machine, list).into_iter().enumerate().map(|(at, value)| (Value::Float(at as f64), value)).collect();
            pairs(machine, entries)
        }
        "reduce" | "reduceRight" => {
            needs_function(machine, &first)?;
            let mut values: Vec<(usize, Value)> = list_values(machine, list).into_iter().enumerate().collect();
            if name == "reduceRight" {
                values.reverse();
            }
            let mut values = values.into_iter();
            let mut total = match arguments.values.get(1) {
                Some(start) => start.clone(),
                None => match values.next() {
                    Some((_, value)) => value,
                    None => return Err(machine.raise("TypeError", "Reduce of empty array with no initial value")),
                },
            };
            for (at, value) in values {
                total = machine.call(&first, Value::Undefined, Arguments::of(vec![total, value, Value::Float(at as f64), list.clone()]))?;
            }
            Ok(total)
        }
        "findLast" | "findLastIndex" => {
            needs_function(machine, &first)?;
            for (at, value) in list_values(machine, list).into_iter().enumerate().rev() {
                let answer = call_with(machine, &first, &this, value.clone(), at, list)?;
                if machine.is_true(&answer)? {
                    return Ok(if name == "findLast" { value } else { Value::Float(at as f64) });
                }
            }
            Ok(if name == "findLast" { Value::Undefined } else { Value::Float(-1.0) })
        }
        _ => {
            needs_function(machine, &first)?;
            let mut out = Vec::new();
            for (at, value) in list_values(machine, list).into_iter().enumerate() {
                let answer = call_with(machine, &first, &this, value.clone(), at, list)?;
                match name {
                    "map" => out.push(answer),
                    "forEach" => {}
                    "flatMap" => flattened(machine, vec![answer], 1.0, &mut out)?,
                    _ => {
                        let is_true = machine.is_true(&answer)?;
                        match (name, is_true) {
                            ("filter", true) => out.push(value),
                            ("find", true) => return Ok(value),
                            ("findIndex", true) => return Ok(Value::Float(at as f64)),
                            ("some", true) => return Ok(Value::Boolean(true)),
                            ("every", false) => return Ok(Value::Boolean(false)),
                            _ => {}
                        }
                    }
                }
            }
            Ok(match name {
                "forEach" | "find" => Value::Undefined,
                "findIndex" => Value::Float(-1.0),
                "some" => Value::Boolean(false),
                "every" => Value::Boolean(true),
                _ => machine.list(out)?,
            })
        }
    }
}

fn bytes_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let values = machine.values(receiver)?;
    let list = machine.list(values)?;
    let name: Rc<str> = Rc::from(name);
    let answer = array_method(machine, &list, &name, arguments)?;
    let gives_bytes = matches!(&*name, "slice" | "map" | "filter" | "fill" | "reverse" | "sort" | "with" | "toSorted" | "toReversed");
    if !gives_bytes {
        return Ok(answer);
    }
    let bytes = builtins::construct(machine, "Uint8Array", Arguments::of(vec![answer]))?;
    if matches!(&*name, "fill" | "reverse" | "sort")
        && let Some(Object::Bytes(new)) = machine.object(&bytes)
    {
        let new = new.clone();
        if let Some(Object::Bytes(old)) = machine.object_mut(receiver) {
            *old = new;
        }
        return Ok(receiver.clone());
    }
    Ok(bytes)
}

/// A text the arguments give, `undefined` written out.
fn text_argument(machine: &mut Machine<'_>, arguments: &Arguments, at: usize) -> Done<String> {
    text_of(machine, &arguments.at(at))
}

fn text_method(machine: &mut Machine<'_>, text: &Rc<str>, name: &str, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    machine.spend(text.len() as u64 / 64)?;
    let units = length(text);
    match name {
        "toString" | "valueOf" => Ok(Value::Text(Rc::clone(text))),
        ITERATOR => machine.add(Object::Iterator(Iteration::Letters { text: Rc::clone(text), at: 0 })),
        "at" | "charAt" => {
            let at = whole_of(machine, &first)?;
            let at = if name == "at" && at < 0.0 { at + units as f64 } else { at };
            if at < 0.0 || at >= units as f64 {
                return Ok(if name == "at" { Value::Undefined } else { Value::text("") });
            }
            ops::get_index(machine, &Value::Text(Rc::clone(text)), &Value::Float(at))
        }
        "charCodeAt" | "codePointAt" => {
            let at = whole_of(machine, &first)?;
            if at < 0.0 || at >= units as f64 {
                return Ok(if name == "charCodeAt" { Value::Float(f64::NAN) } else { Value::Undefined });
            }
            let at = at as usize;
            let unit = if text.is_ascii() { text.as_bytes().get(at).map(|byte| u16::from(*byte)) } else { text.encode_utf16().nth(at) };
            let code = u32::from(unit.unwrap_or(0));
            if name == "codePointAt" && (0xd800..0xdc00).contains(&code) {
                let letter = text.get(byte_place(text, at)..).and_then(|rest| rest.chars().next());
                return Ok(Value::Float(letter.map_or(f64::from(code), |letter| f64::from(u32::from(letter)))));
            }
            Ok(Value::Float(f64::from(code)))
        }
        "concat" => {
            let mut out = text.to_string();
            for at in 0..arguments.len() {
                out.push_str(&text_argument(machine, arguments, at)?);
            }
            machine.text(out)
        }
        "includes" | "startsWith" | "endsWith" => {
            if matches!(machine.object(&first), Some(Object::Pattern { .. })) {
                return Err(machine.raise("TypeError", format!("First argument to String.prototype.{name} must not be a regular expression")));
            }
            let wanted = text_of(machine, &first)?;
            let place = arguments.at(1);
            Ok(Value::Boolean(if name == "endsWith" {
                let end = if matches!(place, Value::Undefined) { units } else { whole_of(machine, &place)?.max(0.0) as usize };
                part(text, 0, end).ends_with(&wanted)
            } else {
                let from = byte_place(text, whole_of(machine, &place)?.max(0.0) as usize);
                let rest = text.get(from..).unwrap_or_default();
                if name == "includes" { rest.contains(&wanted) } else { rest.starts_with(&wanted) }
            }))
        }
        "indexOf" | "lastIndexOf" => {
            let wanted = text_of(machine, &first)?;
            let place = arguments.at(1);
            let found = if name == "indexOf" {
                let from = byte_place(text, whole_of(machine, &place)?.max(0.0) as usize);
                text.get(from..).and_then(|rest| rest.find(&wanted)).map(|at| at + from)
            } else {
                let end = if matches!(place, Value::Undefined) { text.len() } else { byte_place(text, whole_of(machine, &place)?.max(0.0) as usize) };
                text.get(..(end + wanted.len()).min(text.len())).unwrap_or(text).rfind(&wanted)
            };
            Ok(Value::Float(found.map_or(-1.0, |at| length(&text[..at]) as f64)))
        }
        "localeCompare" => {
            let other = text_of(machine, &first)?;
            let order = text.to_lowercase().cmp(&other.to_lowercase()).then_with(|| other.as_str().cmp(text));
            Ok(Value::Float(match order {
                Ordering::Less => -1.0,
                Ordering::Equal => 0.0,
                Ordering::Greater => 1.0,
            }))
        }
        "normalize" => Ok(Value::Text(Rc::clone(text))),
        "padEnd" | "padStart" => {
            let width = whole_of(machine, &first)?.max(0.0) as usize;
            let fill = if matches!(arguments.at(1), Value::Undefined) { " ".to_owned() } else { text_argument(machine, arguments, 1)? };
            if width <= units || fill.is_empty() {
                return Ok(Value::Text(Rc::clone(text)));
            }
            machine.check_text_bytes(width.saturating_mul(fill.len()))?;
            let missing = width - units;
            let repeated = fill.repeat(missing / length(&fill) + 1);
            let padding = part(&repeated, 0, missing);
            machine.text(if name == "padEnd" { format!("{text}{padding}") } else { format!("{padding}{text}") })
        }
        "repeat" => {
            let count = whole_of(machine, &first)?;
            if count < 0.0 || count.is_infinite() {
                return Err(machine.raise("RangeError", format!("Invalid count value: {}", number_text(count, false))));
            }
            machine.check_text_bytes((count as usize).saturating_mul(text.len()))?;
            machine.text(text.repeat(count as usize))
        }
        "slice" => {
            let start = relative(machine, &first, units, 0)?;
            let end = relative(machine, &arguments.at(1), units, units)?;
            Ok(Value::text(part(text, start, end)))
        }
        "substring" => {
            let start = whole_of(machine, &first)?.clamp(0.0, units as f64) as usize;
            let end = match arguments.at(1) {
                Value::Undefined => units,
                end => whole_of(machine, &end)?.clamp(0.0, units as f64) as usize,
            };
            Ok(Value::text(part(text, start.min(end), start.max(end))))
        }
        "substr" => {
            let start = relative(machine, &first, units, 0)?;
            let count = match arguments.at(1) {
                Value::Undefined => units,
                count => whole_of(machine, &count)?.max(0.0) as usize,
            };
            Ok(Value::text(part(text, start, start.saturating_add(count))))
        }
        "toLowerCase" | "toLocaleLowerCase" => machine.text(text.to_lowercase()),
        "toUpperCase" | "toLocaleUpperCase" => machine.text(text.to_uppercase()),
        "trim" => Ok(Value::text(text.trim_matches(is_blank))),
        "trimEnd" | "trimRight" => Ok(Value::text(text.trim_end_matches(is_blank))),
        "trimStart" | "trimLeft" => Ok(Value::text(text.trim_start_matches(is_blank))),
        "split" => split(machine, text, &first, &arguments.at(1)),
        "replace" | "replaceAll" => replaced(machine, text, &first, &arguments.at(1), name == "replaceAll"),
        _ => {
            let pattern = match machine.object(&first) {
                Some(Object::Pattern { .. }) => first,
                _ => {
                    let source = if matches!(first, Value::Undefined) { String::new() } else { text_of(machine, &first)? };
                    machine.pattern(&Rc::from(source), &Rc::from(if name == "matchAll" { "g" } else { "" }))?
                }
            };
            let Some(Object::Pattern { pattern: found, flags, .. }) = machine.object(&pattern) else {
                return Ok(Value::Null);
            };
            let (found, is_global) = (Rc::clone(found), flags.contains('g'));
            match name {
                "search" => {
                    let spans = run_pattern(machine, |steps| found.find(text, 0, false, steps))?;
                    let start = spans.and_then(|spans| spans.first().copied().flatten()).map(|(start, _)| start);
                    Ok(Value::Float(start.map_or(-1.0, |start| length(&text[..start]) as f64)))
                }
                "match" if !is_global => executed(machine, &pattern, text),
                "match" => {
                    let matches = run_pattern(machine, |steps| found.find_all(text, usize::MAX, steps))?;
                    if matches.is_empty() {
                        return Ok(Value::Null);
                    }
                    let texts = matches.iter().map(|spans| ops::group_value(text, spans, 0)).collect();
                    machine.list(texts)
                }
                _ => {
                    if !is_global {
                        return Err(machine.raise("TypeError", "String.prototype.matchAll called with a non-global RegExp argument"));
                    }
                    let matches = run_pattern(machine, |steps| found.find_all(text, usize::MAX, steps))?;
                    let mut values = Vec::with_capacity(matches.len());
                    for spans in matches {
                        values.push(matched(machine, &found, text, spans)?);
                    }
                    machine.add(Object::Iterator(Iteration::Values { values, at: 0 }))
                }
            }
        }
    }
}

fn is_blank(letter: char) -> bool {
    letter.is_whitespace() || letter == '\u{feff}'
}

fn matched(machine: &mut Machine<'_>, pattern: &Pattern, text: &Rc<str>, spans: Spans) -> Done<Value> {
    machine.add(Object::Match { text: Rc::clone(text), spans, names: Rc::new(pattern.names.clone()) })
}

fn run_pattern<T>(machine: &mut Machine<'_>, run: impl FnOnce(&mut u64) -> Result<T, String>) -> Done<T> {
    let before = machine.steps_left();
    let mut left = before;
    let result = run(&mut left);
    machine.spend(before.saturating_sub(left))?;
    result.map_err(|message| machine.raise("SyntaxError", message))
}

/// What `exec` answers: the next match from `lastIndex` when the pattern is global or sticky.
fn executed(machine: &mut Machine<'_>, value: &Value, text: &Rc<str>) -> Done<Value> {
    let Some(Object::Pattern { pattern, flags, last, .. }) = machine.object(value) else {
        return Ok(Value::Null);
    };
    let (pattern, is_sticky, last) = (Rc::clone(pattern), flags.contains('y'), *last);
    let keeps_place = is_sticky || flags.contains('g');
    let from = if keeps_place { byte_place(text, last) } else { 0 };
    let spans = if keeps_place && last > length(text) { None } else { run_pattern(machine, |steps| pattern.find(text, from, is_sticky, steps))? };
    let end = spans.as_ref().and_then(|spans| spans.first().copied().flatten()).map_or(0, |(_, end)| length(&text[..end]));
    if keeps_place && let Some(Object::Pattern { last, .. }) = machine.object_mut(value) {
        *last = end;
    }
    match spans {
        Some(spans) => matched(machine, &pattern, text, spans),
        None => Ok(Value::Null),
    }
}

fn split(machine: &mut Machine<'_>, text: &Rc<str>, mark: &Value, most: &Value) -> Done<Value> {
    let most = if matches!(most, Value::Undefined) { usize::MAX } else { whole_of(machine, most)?.max(0.0) as usize };
    if matches!(mark, Value::Undefined) {
        return machine.list(vec![Value::Text(Rc::clone(text))]);
    }
    let mut parts: Vec<Value> = Vec::new();
    let pattern = match machine.object(mark) {
        Some(Object::Pattern { pattern, .. }) => Some(Rc::clone(pattern)),
        _ => None,
    };
    if let Some(pattern) = pattern {
        let matches = run_pattern(machine, |steps| pattern.find_all(text, usize::MAX, steps))?;
        let mut from = 0;
        for spans in matches {
            let Some((start, end)) = spans.first().copied().flatten() else {
                continue;
            };
            if end == start && (start == from || start == text.len()) {
                continue;
            }
            parts.push(Value::text(&text[from..start]));
            parts.extend((1..spans.len()).map(|group| ops::group_value(text, &spans, group)));
            from = end;
        }
        parts.push(Value::text(&text[from..]));
    } else {
        let mark = text_of(machine, mark)?;
        if mark.is_empty() {
            parts.extend(text.chars().take(most).map(|letter| Value::text(letter.encode_utf8(&mut [0; 4]))));
        } else {
            parts.extend(text.split(mark.as_str()).take(most).map(Value::text));
        }
    }
    parts.truncate(most);
    machine.charge(text.len() + parts.len() * 24)?;
    machine.list(parts)
}

/// What a replacement text writes for `$1`, `$&`, `$<name>` and the like.
fn expanded(template: &str, text: &str, spans: &Spans, names: &[(String, usize)], out: &mut String) {
    let (start, end) = spans.first().copied().flatten().unwrap_or((0, 0));
    let mut rest = template;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let next = rest.chars().next();
        match next {
            Some('$') => out.push('$'),
            Some('&') => out.push_str(&text[start..end]),
            Some('`') => out.push_str(&text[..start]),
            Some('\'') => out.push_str(&text[end..]),
            Some('<') if !names.is_empty() && rest.contains('>') => {
                let (name, after) = rest[1..].split_once('>').unwrap_or_default();
                if let Some((_, group)) = names.iter().find(|(known, _)| known == name) {
                    out.push_str(group_text(text, spans, *group).unwrap_or_default());
                }
                rest = after;
                continue;
            }
            Some(digit) if digit.is_ascii_digit() => {
                let two = rest.get(..2).and_then(|digits| digits.parse::<usize>().ok()).filter(|group| (1..spans.len()).contains(group));
                let one = rest[..1].parse::<usize>().ok().filter(|group| (1..spans.len()).contains(group));
                match two.map(|group| (group, 2)).or(one.map(|group| (group, 1))) {
                    Some((group, digits)) => {
                        out.push_str(group_text(text, spans, group).unwrap_or_default());
                        rest = &rest[digits..];
                    }
                    None => out.push('$'),
                }
                continue;
            }
            _ => {
                out.push('$');
                continue;
            }
        }
        rest = &rest[1..];
    }
    out.push_str(rest);
}

fn replaced(machine: &mut Machine<'_>, text: &Rc<str>, wanted: &Value, replacement: &Value, is_all: bool) -> Done<Value> {
    let pattern = match machine.object(wanted) {
        Some(Object::Pattern { pattern, flags, .. }) => Some((Rc::clone(pattern), flags.contains('g'))),
        _ => None,
    };
    let (matches, names) = match &pattern {
        Some((_, false)) if is_all => return Err(machine.raise("TypeError", "replaceAll must be called with a global RegExp")),
        Some((pattern, is_global)) => {
            let most = if *is_global { usize::MAX } else { 1 };
            (run_pattern(machine, |steps| pattern.find_all(text, most, steps))?, pattern.names.clone())
        }
        None => {
            let wanted = text_of(machine, wanted)?;
            let most = if is_all { usize::MAX } else { 1 };
            (text.match_indices(wanted.as_str()).take(most).map(|(at, found)| vec![Some((at, at + found.len()))]).collect(), Vec::new())
        }
    };
    let template = if is_callable(machine, replacement) { None } else { Some(text_of(machine, replacement)?) };
    let mut out = String::new();
    let mut from = 0;
    for spans in &matches {
        let (start, end) = spans.first().copied().flatten().unwrap_or((from, from));
        out.push_str(&text[from..start]);
        from = end;
        match &template {
            Some(template) => expanded(template, text, spans, &names, &mut out),
            None => {
                let mut values: Vec<Value> = (0..spans.len()).map(|group| ops::group_value(text, spans, group)).collect();
                values.push(Value::Float(length(&text[..start]) as f64));
                values.push(Value::Text(Rc::clone(text)));
                if !names.is_empty() {
                    let groups = names.iter().map(|(name, group)| (name.clone(), ops::group_value(text, spans, *group))).collect();
                    values.push(object_of(machine, groups)?);
                }
                let answer = machine.call(replacement, Value::Undefined, Arguments::of(values))?;
                out.push_str(&text_of(machine, &answer)?);
            }
        }
        machine.check_text_bytes(out.len())?;
    }
    out.push_str(&text[from..]);
    machine.text(out)
}

/// A number in another base, with up to 52 digits after its point.
fn in_base(number: f64, radix: u32) -> String {
    let digit = |value: u32| char::from_digit(value, radix).unwrap_or('0');
    if !number.is_finite() {
        return number_text(number, false);
    }
    let (mut whole, mut fraction) = (number.abs().trunc(), number.abs().fract());
    let mut digits = Vec::new();
    while whole >= 1.0 {
        digits.push(digit((whole % f64::from(radix)) as u32));
        whole = (whole / f64::from(radix)).trunc();
    }
    if digits.is_empty() {
        digits.push('0');
    }
    let mut text: String = if number < 0.0 { "-".to_owned() } else { String::new() };
    text.extend(digits.iter().rev());
    if fraction > 0.0 {
        text.push('.');
        for _ in 0..52 {
            fraction *= f64::from(radix);
            text.push(digit(fraction as u32));
            fraction = fraction.fract();
            if fraction == 0.0 {
                break;
            }
        }
    }
    text
}

/// A number with a comma after each three digits.
fn grouped(text: &str) -> String {
    let (sign, digits) = text.strip_prefix('-').map_or(("", text), |digits| ("-", digits));
    let (whole, fraction) = digits.split_once('.').map_or((digits, None), |(whole, fraction)| (whole, Some(fraction)));
    let mut out = sign.to_owned();
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && (whole.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    if let Some(fraction) = fraction {
        out.push('.');
        out.push_str(fraction);
    }
    out
}

/// A decimal with `digits` places, halves away from zero as the number's exact digits say.
fn fixed(number: f64, digits: usize) -> String {
    let exact = format!("{:.*}", digits + 30, number.abs());
    let cut = exact.len() - 30;
    let (kept, dropped) = exact.split_at(cut);
    let mut kept: Vec<u8> = kept.trim_end_matches('.').bytes().collect();
    if dropped.as_bytes().first().is_some_and(|digit| *digit >= b'5') {
        let mut at = kept.len();
        loop {
            if at == 0 {
                kept.insert(0, b'1');
                break;
            }
            at -= 1;
            match kept.get_mut(at) {
                Some(digit) if *digit == b'9' => *digit = b'0',
                Some(digit) if *digit == b'.' => {}
                Some(digit) => {
                    *digit += 1;
                    break;
                }
                None => break,
            }
        }
    }
    let text = String::from_utf8_lossy(&kept).into_owned();
    if number < 0.0 && text.bytes().any(|digit| (b'1'..=b'9').contains(&digit)) { format!("-{text}") } else { text }
}

/// JavaScript's form with an exponent: `1.5e+3`.
fn with_exponent(number: f64, digits: Option<usize>) -> String {
    let text = match digits {
        Some(digits) => format!("{number:.digits$e}"),
        None => format!("{number:e}"),
    };
    match text.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
        _ => text,
    }
}

fn number_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    if let Value::Integer(number) = receiver {
        return Ok(match name {
            "valueOf" => receiver.clone(),
            "toLocaleString" => Value::text(grouped(&number.to_string())),
            _ => Value::text(number.to_string()),
        });
    }
    let number = number_of(machine, receiver)?;
    let digits = if matches!(first, Value::Undefined | Value::Object(_)) { None } else { Some(whole_of(machine, &first)?) };
    let has_bad_digits = match name {
        "toString" => digits.is_some_and(|digits| !(2.0..=36.0).contains(&digits)),
        "toPrecision" => digits.is_some_and(|digits| !(1.0..=100.0).contains(&digits)),
        _ => digits.is_some_and(|digits| !(0.0..=100.0).contains(&digits)),
    };
    if has_bad_digits && name != "toLocaleString" {
        return Err(machine.raise("RangeError", format!("{name}() argument is out of range")));
    }
    let count = digits.unwrap_or(0.0) as usize;
    Ok(Value::text(match name {
        "valueOf" => return Ok(Value::Float(number)),
        "toString" if count != 0 && count != 10 => in_base(number, count as u32),
        "toFixed" if number.is_finite() && number.abs() < 1e21 => fixed(number, count),
        "toExponential" if number.is_finite() => with_exponent(number, digits.map(|_| count)),
        "toPrecision" if number.is_finite() && count > 0 => {
            let written = with_exponent(number, Some(count - 1));
            let exponent: i32 = written.split_once('e').and_then(|(_, exponent)| exponent.parse().ok()).unwrap_or(0);
            if exponent < -6 || exponent >= count as i32 {
                written
            } else {
                format!("{number:.*}", (count as i32 - 1 - exponent).max(0) as usize)
            }
        }
        "toLocaleString" if number.is_finite() => {
            let options = arguments.at(1);
            let mut places = [0usize, 3];
            if !options.is_nullish() {
                for (place, name) in places.iter_mut().zip(["minimumFractionDigits", "maximumFractionDigits"]) {
                    if let Value::Float(count) = get_attribute(machine, &options, &Rc::from(name))? {
                        *place = count.clamp(0.0, 20.0) as usize;
                    }
                }
            }
            let [least, most] = [places[0], places[1].max(places[0])];
            let mut text = fixed(number, most);
            if text.contains('.') {
                let point = text.find('.').unwrap_or(text.len());
                while text.ends_with('0') && text.len() > point + 1 + least {
                    text.pop();
                }
                text.truncate(text.trim_end_matches('.').len());
            }
            grouped(&text)
        }
        _ => number_text(number, false),
    }))
}

fn map_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    let key = ops::key(&first);
    let entries = |machine: &Machine<'_>| -> Vec<(Value, Value)> {
        match machine.object(receiver) {
            Some(Object::Map(table)) => table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect(),
            _ => Vec::new(),
        }
    };
    match name {
        "get" => Ok(match machine.object(receiver) {
            Some(Object::Map(table)) => table.get(&key).cloned().unwrap_or(Value::Undefined),
            _ => Value::Undefined,
        }),
        "set" => {
            machine.charge(size_of::<Value>() * 5)?;
            if let Some(Object::Map(table)) = machine.object_mut(receiver) {
                table.insert(key, first, arguments.at(1));
            }
            Ok(receiver.clone())
        }
        "has" => Ok(Value::Boolean(matches!(machine.object(receiver), Some(Object::Map(table)) if table.has(&key)))),
        "delete" => Ok(Value::Boolean(match machine.object_mut(receiver) {
            Some(Object::Map(table)) => table.remove(&key).is_some(),
            _ => false,
        })),
        "clear" => {
            if let Some(Object::Map(table)) = machine.object_mut(receiver) {
                table.clear();
            }
            Ok(Value::Undefined)
        }
        "forEach" => {
            needs_function(machine, &first)?;
            for (key, value) in entries(machine) {
                machine.call(&first, arguments.at(1), Arguments::of(vec![value, key, receiver.clone()]))?;
            }
            Ok(Value::Undefined)
        }
        "keys" => match receiver {
            Value::Object(at) => machine.add(Object::Iterator(Iteration::Keys { table: *at, at: 0 })),
            _ => Ok(Value::Undefined),
        },
        "values" => {
            let values = entries(machine).into_iter().map(|(_, value)| value).collect();
            machine.add(Object::Iterator(Iteration::Values { values, at: 0 }))
        }
        _ => {
            let entries = entries(machine);
            pairs(machine, entries)
        }
    }
}

fn set_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let first = arguments.at(0);
    let key = ops::key(&first);
    match name {
        "add" => {
            machine.charge(size_of::<Value>() * 5)?;
            if let Some(Object::Set(table)) = machine.object_mut(receiver) {
                table.insert(key, first, Value::Null);
            }
            Ok(receiver.clone())
        }
        "has" => Ok(Value::Boolean(matches!(machine.object(receiver), Some(Object::Set(table)) if table.has(&key)))),
        "delete" => Ok(Value::Boolean(match machine.object_mut(receiver) {
            Some(Object::Set(table)) => table.remove(&key).is_some(),
            _ => false,
        })),
        "clear" => {
            if let Some(Object::Set(table)) = machine.object_mut(receiver) {
                table.clear();
            }
            Ok(Value::Undefined)
        }
        "keys" | "values" | ITERATOR => match receiver {
            Value::Object(at) => machine.add(Object::Iterator(Iteration::Keys { table: *at, at: 0 })),
            _ => Ok(Value::Undefined),
        },
        "forEach" => {
            needs_function(machine, &first)?;
            for value in machine.values(receiver)? {
                machine.call(&first, arguments.at(1), Arguments::of(vec![value.clone(), value, receiver.clone()]))?;
            }
            Ok(Value::Undefined)
        }
        "entries" => {
            let entries = machine.values(receiver)?.into_iter().map(|value| (value.clone(), value)).collect();
            pairs(machine, entries)
        }
        _ => {
            let own = machine.values(receiver)?;
            let other = machine.values(&first)?;
            let own_keys: Table = table_of(&own);
            let other_keys = table_of(&other);
            let within = |values: &[Value], keys: &Table, wanted: bool| -> Vec<Value> {
                values.iter().filter(|value| keys.has(&ops::key(value)) == wanted).cloned().collect()
            };
            let result = match name {
                "isSubsetOf" => return Ok(Value::Boolean(within(&own, &other_keys, false).is_empty())),
                "isSupersetOf" => return Ok(Value::Boolean(within(&other, &own_keys, false).is_empty())),
                "isDisjointFrom" => return Ok(Value::Boolean(within(&own, &other_keys, true).is_empty())),
                "union" => own.iter().chain(&other).cloned().collect(),
                "intersection" => within(&own, &other_keys, true),
                "difference" => within(&own, &other_keys, false),
                _ => within(&own, &other_keys, false).into_iter().chain(within(&other, &own_keys, false)).collect(),
            };
            machine.set_of(result)
        }
    }
}

fn table_of(values: &[Value]) -> Table {
    let mut table = Table::default();
    for value in values {
        table.insert(ops::key(value), value.clone(), Value::Null);
    }
    table
}

fn pattern_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    if name == "toString" {
        return Ok(match machine.object(receiver) {
            Some(Object::Pattern { source, flags, .. }) => Value::text(format!("/{source}/{flags}")),
            _ => Value::Undefined,
        });
    }
    let text: Rc<str> = Rc::from(text_argument(machine, arguments, 0)?);
    let found = executed(machine, receiver, &text)?;
    Ok(if name == "test" { Value::Boolean(!matches!(found, Value::Null)) } else { found })
}

fn iterator_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let result = |machine: &mut Machine<'_>, value: Value, is_done: bool| {
        object_of(machine, vec![("value".to_owned(), value), ("done".to_owned(), Value::Boolean(is_done))])
    };
    let generator = match (receiver, machine.object(receiver)) {
        (Value::Object(at), Some(Object::Generator(_))) => Some(*at),
        _ => None,
    };
    match name {
        ITERATOR => Ok(receiver.clone()),
        "toArray" => {
            let values = machine.values(receiver)?;
            machine.list(values)
        }
        "next" => {
            let next = match generator {
                Some(at) => machine.resume(at, Some(arguments.at(0)))?,
                None => machine.next(receiver)?,
            };
            match next {
                Some(value) => result(machine, value, false),
                None => {
                    let returned = if generator.is_some() { machine.take_returned() } else { Value::Undefined };
                    result(machine, returned, true)
                }
            }
        }
        _ => {
            match machine.object_mut(receiver) {
                Some(Object::Generator(frame)) => *frame = None,
                Some(Object::Iterator(iteration)) => *iteration = Iteration::Values { values: Vec::new(), at: 0 },
                _ => {}
            }
            if name == "throw" { Err(Throw::Value(arguments.at(0))) } else { result(machine, arguments.at(0), true) }
        }
    }
}

/// A moment as `toISOString` writes it.
pub(super) fn iso_text(milliseconds: f64) -> String {
    let moment = Moment::of(milliseconds as i64);
    let year = match moment.year {
        year @ 0..=9999 => format!("{year:04}"),
        year => format!("{year:+07}"),
    };
    format!(
        "{year}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        moment.month, moment.day, moment.hour, moment.minute, moment.second, moment.millisecond
    )
}

fn date_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    const MOST_MILLISECONDS: f64 = 8.64e15;
    let Some(Object::Date(milliseconds)) = machine.object(receiver) else {
        return Ok(Value::Undefined);
    };
    let milliseconds = *milliseconds;
    let is_valid = milliseconds.is_finite() && milliseconds.abs() <= MOST_MILLISECONDS;
    if matches!(name, "getTime" | "valueOf") {
        return Ok(Value::Float(milliseconds));
    }
    let is_utc_text = name == "toUTCString";
    let name = name.replace("UTC", "");
    let mut moment = Moment::of(if is_valid { milliseconds as i64 } else { 0 });
    if name.starts_with("set") {
        let mut values = Vec::with_capacity(arguments.len());
        for value in &arguments.values {
            values.push(whole_of(machine, value)?.clamp(-1e13, 1e13) as i64);
        }
        let mut given = values.into_iter();
        let mut set = |slot: &mut i64, offset: i64| {
            if let Some(value) = given.next() {
                *slot = value + offset;
            }
        };
        match name.as_str() {
            "setTime" => {
                moment = Moment::of(0);
                set(&mut moment.millisecond, 0);
            }
            "setFullYear" => {
                set(&mut moment.year, 0);
                set(&mut moment.month, 1);
                set(&mut moment.day, 0);
                moment.year = moment.year.clamp(-300_000, 300_000);
                moment.month = moment.month.clamp(-1_000_000, 1_000_000);
            }
            "setMonth" => {
                set(&mut moment.month, 1);
                set(&mut moment.day, 0);
                moment.month = moment.month.clamp(-1_000_000, 1_000_000);
            }
            "setDate" => set(&mut moment.day, 0),
            "setHours" => {
                for slot in [&mut moment.hour, &mut moment.minute, &mut moment.second, &mut moment.millisecond] {
                    set(slot, 0);
                }
            }
            "setMinutes" => {
                for slot in [&mut moment.minute, &mut moment.second, &mut moment.millisecond] {
                    set(slot, 0);
                }
            }
            "setSeconds" => {
                set(&mut moment.second, 0);
                set(&mut moment.millisecond, 0);
            }
            _ => set(&mut moment.millisecond, 0),
        }
        let parts = [moment.day, moment.hour, moment.minute, moment.second, moment.millisecond];
        let is_huge = parts.iter().any(|part| part.unsigned_abs() > 10_000_000_000_000);
        let new = if is_huge || moment.day.unsigned_abs() > 200_000_000 { f64::NAN } else { moment.milliseconds() as f64 };
        let new = if new.abs() <= MOST_MILLISECONDS { new } else { f64::NAN };
        if let Some(Object::Date(slot)) = machine.object_mut(receiver) {
            *slot = new;
        }
        return Ok(Value::Float(new));
    }
    if !is_valid {
        return match name.as_str() {
            "toISOString" => Err(machine.raise("RangeError", "Invalid time value")),
            "toJSON" => Ok(Value::Null),
            name if name.starts_with("to") => Ok(Value::text("Invalid Date")),
            _ => Ok(Value::Float(f64::NAN)),
        };
    }
    let hour = (moment.hour + 11) % 12 + 1;
    let half = if moment.hour < 12 { "AM" } else { "PM" };
    let short_date = format!("{}/{}/{}", moment.month, moment.day, moment.year);
    let short_time = format!("{hour}:{:02}:{:02} {half}", moment.minute, moment.second);
    Ok(match name.as_str() {
        "getDate" => Value::Float(moment.day as f64),
        "getDay" => Value::Float(moment.weekday as f64),
        "getFullYear" => Value::Float(moment.year as f64),
        "getHours" => Value::Float(moment.hour as f64),
        "getMilliseconds" => Value::Float(moment.millisecond as f64),
        "getMinutes" => Value::Float(moment.minute as f64),
        "getMonth" => Value::Float((moment.month - 1) as f64),
        "getSeconds" => Value::Float(moment.second as f64),
        "getTimezoneOffset" => Value::Float(0.0),
        "toISOString" | "toJSON" => Value::text(iso_text(milliseconds)),
        "toDateString" => Value::text(moment.formatted("%a %b %d %Y")),
        "toTimeString" => Value::text(moment.formatted("%H:%M:%S GMT+0000 (Coordinated Universal Time)")),
        "toString" if !is_utc_text => {
            Value::text(moment.formatted("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)"))
        }
        "toLocaleDateString" => Value::text(short_date),
        "toLocaleTimeString" => Value::text(short_time),
        "toLocaleString" => Value::text(format!("{short_date}, {short_time}")),
        _ => Value::text(moment.formatted("%a, %d %b %Y %H:%M:%S GMT")),
    })
}
