//! The methods of Python's built-in types.

use super::builtins::{self, needed, needed_integer, sorted};
use super::ops::{self, as_integer, type_name};
use super::{formats, raise_with};
use crate::decimal::Decimal;
use crate::machine::{Arguments, Done, Iteration, Key, Machine, Object, Table, Throw, Value};
use crate::pattern::{Pattern, Spans, group_text};
use std::rc::Rc;

const TEXT: &[&str] = &[
    "capitalize", "casefold", "center", "count", "encode", "endswith", "expandtabs", "find", "format", "format_map", "index",
    "isalnum", "isalpha", "isascii", "isdecimal", "isdigit", "isidentifier", "islower", "isnumeric", "isprintable", "isspace",
    "istitle", "isupper", "join", "ljust", "lower", "lstrip", "maketrans", "partition", "removeprefix", "removesuffix", "replace",
    "rfind", "rindex", "rjust", "rpartition", "rsplit", "rstrip", "split", "splitlines", "startswith", "strip", "swapcase", "title",
    "translate", "upper", "zfill",
];
const LIST: &[&str] = &[
    "append", "appendleft", "clear", "copy", "count", "extend", "extendleft", "index", "insert", "pop", "popleft", "remove", "reverse",
    "rotate", "sort",
];
const TUPLE: &[&str] = &["count", "index"];
const MAP: &[&str] = &[
    "clear", "copy", "elements", "fromkeys", "get", "items", "keys", "most_common", "move_to_end", "pop", "popitem", "setdefault",
    "subtract", "update", "values",
];
const SET: &[&str] = &[
    "add", "clear", "copy", "difference", "difference_update", "discard", "intersection", "intersection_update", "isdisjoint",
    "issubset", "issuperset", "pop", "remove", "symmetric_difference", "symmetric_difference_update", "union", "update",
];
const BYTES: &[&str] = &[
    "count", "decode", "endswith", "find", "fromhex", "hex", "join", "lower", "replace", "split", "startswith", "strip", "upper",
];
const INTEGER: &[&str] = &["bit_count", "bit_length", "conjugate", "from_bytes", "is_integer", "to_bytes"];
const FLOAT: &[&str] = &["conjugate", "is_integer"];
const DECIMAL: &[&str] = &["compare", "copy_abs", "copy_negate", "is_finite", "is_nan", "is_signed", "is_zero", "normalize", "quantize", "sqrt", "to_integral_value"];
const GENERATOR: &[&str] = &["__iter__", "__next__", "close", "send", "throw"];
const PATTERN: &[&str] = &["findall", "finditer", "fullmatch", "match", "search", "split", "sub", "subn"];
const MATCH: &[&str] = &["end", "expand", "group", "groupdict", "groups", "span", "start"];

pub(super) fn names(machine: &Machine<'_>, value: &Value) -> &'static [&'static str] {
    match value {
        Value::Text(_) | Value::Builtin("str") => TEXT,
        Value::Integer(_) | Value::Boolean(_) | Value::Builtin("int") => INTEGER,
        Value::Float(_) | Value::Builtin("float") => FLOAT,
        Value::Decimal(_) => DECIMAL,
        Value::Builtin("dict" | "Counter" | "defaultdict") => MAP,
        Value::Builtin("list" | "deque") => LIST,
        Value::Builtin("set" | "frozenset") => SET,
        Value::Builtin("bytes" | "bytearray") => BYTES,
        _ => match machine.object(value) {
            Some(Object::List(_)) => LIST,
            Some(Object::Tuple(_)) => TUPLE,
            Some(Object::Map(_)) => MAP,
            Some(Object::Set(_)) => SET,
            Some(Object::Bytes(_)) => BYTES,
            Some(Object::Generator(_) | Object::Iterator(_)) => GENERATOR,
            Some(Object::Pattern { .. }) => PATTERN,
            Some(Object::Match { .. }) => MATCH,
            _ => &[],
        },
    }
}

pub(super) fn has(machine: &Machine<'_>, value: &Value, name: &str) -> bool {
    names(machine, value).contains(&name)
}

pub(super) fn chosen(table: &Table, keeps: impl Fn(&Key) -> bool) -> Table {
    let mut result = Table::default();
    for (key, shown, value) in table.iter().filter(|(key, _, _)| keeps(key)) {
        result.insert(key.clone(), shown.clone(), value.clone());
    }
    result
}

pub(super) fn union(first: &Table, second: &Table) -> Table {
    let mut result = chosen(first, |_| true);
    for (key, shown, value) in second.iter() {
        if !result.has(key) {
            result.insert(key.clone(), shown.clone(), value.clone());
        }
    }
    result
}

/// Adds the entries of a dictionary, or of pairs, to `map`.
pub(super) fn update(machine: &mut Machine<'_>, map: &Value, from: &Value) -> Done<()> {
    let entries: Vec<(Key, Value, Value)> = if let Some(Object::Map(table)) = machine.object(from) {
        table.iter().map(|(key, shown, value)| (key.clone(), shown.clone(), value.clone())).collect()
    } else {
        let mut entries = Vec::new();
        for pair in machine.values(from)? {
            let pair = machine.values(&pair)?;
            let [key, value] = pair.as_slice() else {
                let message = format!("dictionary update sequence element has length {}; 2 is required", pair.len());
                return Err(machine.raise("ValueError", message));
            };
            entries.push((ops::key(machine, key)?, key.clone(), value.clone()));
        }
        entries
    };
    machine.charge(entries.len() * size_of::<Value>() * 5)?;
    if let Some(Object::Map(table)) = machine.object_mut(map) {
        for (key, shown, value) in entries {
            table.insert(key, shown, value);
        }
    }
    Ok(())
}

/// Adds how often each value of `from` occurs to a counter, `by` times.
pub(super) fn count(machine: &mut Machine<'_>, counter: &Value, from: &Value, by: i128) -> Done<()> {
    let is_map = matches!(machine.object(from), Some(Object::Map(_)));
    for value in machine.values(from)? {
        let key = ops::key(machine, &value)?;
        let more = if is_map { as_integer(&ops::get_index(machine, from, &value)?).unwrap_or(0) } else { 1 };
        if let Some(Object::Map(table)) = machine.object_mut(counter) {
            let known = table.get(&key).and_then(as_integer).unwrap_or(0);
            table.insert(key, value, Value::Integer(known.saturating_add(more.saturating_mul(by))));
        }
    }
    Ok(())
}

fn no_method(machine: &mut Machine<'_>, receiver: &Value, name: &str) -> Throw {
    let kind = type_name(machine, receiver);
    machine.raise("AttributeError", format!("'{kind}' object has no attribute '{name}'"))
}

pub(crate) fn call_method(machine: &mut Machine<'_>, receiver: &Value, name: &Rc<str>, arguments: Arguments) -> Done<Value> {
    machine.hold(receiver);
    match receiver {
        Value::Text(text) => return text_method(machine, text, name, &arguments),
        Value::Integer(_) | Value::Boolean(_) | Value::Float(_) => return number_method(machine, receiver, name, &arguments),
        Value::Decimal(number) => return decimal_method(machine, *number, name, &arguments),
        Value::Builtin(kind) => return type_method(machine, kind, name, arguments),
        _ => {}
    }
    match machine.object(receiver) {
        Some(Object::List(_) | Object::Tuple(_)) => list_method(machine, receiver, name, &arguments),
        Some(Object::Map(_)) => map_method(machine, receiver, name, &arguments),
        Some(Object::Set(_)) => set_method(machine, receiver, name, &arguments),
        Some(Object::Bytes(bytes)) => {
            let bytes = bytes.clone();
            bytes_method(machine, receiver, &bytes, name, &arguments)
        }
        Some(Object::Generator(_) | Object::Iterator(_)) => generator_method(machine, receiver, name, &arguments),
        Some(Object::Pattern { pattern, .. }) => {
            let pattern = Rc::clone(pattern);
            pattern_method(machine, &pattern, name, &arguments)
        }
        Some(Object::Match { .. }) => match_method(machine, receiver, name, &arguments),
        _ => Err(no_method(machine, receiver, name)),
    }
}

fn type_method(machine: &mut Machine<'_>, kind: &str, name: &Rc<str>, mut arguments: Arguments) -> Done<Value> {
    match (kind, &**name) {
        ("dict", "fromkeys") => {
            let keys = needed(machine, &arguments, 0, name)?;
            let keys = machine.values(&keys)?;
            let given = arguments.values.get(1).cloned().unwrap_or(Value::Null);
            let table = ops::table_of(machine, keys, &given)?;
            machine.add(Object::Map(table))
        }
        ("str", "maketrans") => text_method(machine, &Rc::from(""), name, &arguments),
        ("bytes" | "bytearray", "fromhex") => {
            let digits = needed(machine, &arguments, 0, name)?;
            let digits: Vec<char> = digits.as_text().unwrap_or_default().chars().filter(|letter| !letter.is_whitespace()).collect();
            let bytes: Option<Vec<u8>> = digits.chunks(2).map(|pair| match pair {
                [high, low] => Some((high.to_digit(16)? * 16 + low.to_digit(16)?) as u8),
                _ => None,
            }).collect();
            match bytes {
                Some(bytes) => machine.add(Object::Bytes(bytes)),
                None => Err(machine.raise("ValueError", "non-hexadecimal number found in fromhex() arg")),
            }
        }
        ("int", "from_bytes") => {
            let bytes = needed(machine, &arguments, 0, name)?;
            let order = arguments.get(1, "byteorder").unwrap_or_else(|| Value::text("big"));
            let is_signed = arguments.named("signed").is_some_and(|value| matches!(value, Value::Boolean(true)));
            let mut bytes = match machine.object(&bytes) {
                Some(Object::Bytes(bytes)) => bytes.clone(),
                _ => return Err(machine.raise("TypeError", "cannot convert object to bytes")),
            };
            if order.as_text() == Some("little") {
                bytes.reverse();
            }
            if bytes.len() > 15 {
                return Err(machine.raise("OverflowError", "the integer has more digits than EggDB's Python keeps (38)"));
            }
            let mut number = bytes.iter().fold(0i128, |number, byte| number << 8 | i128::from(*byte));
            if is_signed && bytes.first().is_some_and(|first| first & 0x80 != 0) {
                number -= 1 << (bytes.len() * 8);
            }
            Ok(Value::Integer(number))
        }
        _ => {
            if arguments.values.is_empty() {
                let receiver = Value::Builtin("object");
                return Err(no_method(machine, &receiver, name));
            }
            let receiver = arguments.values.remove(0);
            call_method(machine, &receiver, name, arguments)
        }
    }
}

fn text_argument(machine: &mut Machine<'_>, arguments: &Arguments, at: usize, name: &str) -> Done<Rc<str>> {
    match needed(machine, arguments, at, name)? {
        Value::Text(text) => Ok(text),
        other => {
            let kind = type_name(machine, &other);
            Err(machine.raise("TypeError", format!("{name}() argument must be str, not {kind}")))
        }
    }
}

/// The part of a text `start` and `end` choose, and where it starts, in characters.
fn text_range<'t>(text: &'t str, arguments: &Arguments, from: usize) -> (&'t str, usize) {
    let bound = |at: usize| arguments.values.get(at).and_then(as_integer);
    let (start, end) = (bound(from), bound(from + 1));
    if start.is_none() && end.is_none() {
        return (text, 0);
    }
    let length = text.chars().count() as i128;
    let place = |bound: i128| (if bound < 0 { bound.saturating_add(length) } else { bound }).clamp(0, length) as usize;
    let (start, end) = (start.map_or(0, place), end.map_or(length as usize, place));
    let byte = |at: usize| text.char_indices().nth(at).map_or(text.len(), |(byte, _)| byte);
    (text.get(byte(start)..byte(end.max(start))).unwrap_or_default(), start)
}

fn any_affix(machine: &mut Machine<'_>, arguments: &Arguments, name: &str, test: impl Fn(&str) -> bool) -> Done<Value> {
    let wanted = needed(machine, arguments, 0, name)?;
    let wanted = if matches!(machine.object(&wanted), Some(Object::Tuple(_))) { machine.values(&wanted)? } else { vec![wanted] };
    for one in &wanted {
        match one.as_text() {
            Some(text) if test(text) => return Ok(Value::Boolean(true)),
            Some(_) => {}
            None => {
                let kind = type_name(machine, one);
                return Err(machine.raise("TypeError", format!("{name} first arg must be str or a tuple of str, not {kind}")));
            }
        }
    }
    Ok(Value::Boolean(false))
}

fn texts(machine: &mut Machine<'_>, parts: Vec<String>) -> Done<Value> {
    machine.charge(parts.iter().map(String::len).sum())?;
    machine.list(parts.into_iter().map(Value::text).collect())
}

fn justified(text: &str, width: usize, fill: char, before: usize, after: usize) -> String {
    let missing = width.saturating_sub(text.chars().count());
    let run = |share: usize| std::iter::repeat_n(fill, share).collect::<String>();
    let left = missing * before / (before + after).max(1);
    format!("{}{text}{}", run(left), run(missing - left))
}

fn titled(text: &str) -> String {
    let mut follows_letter = false;
    let mut out = String::with_capacity(text.len());
    for letter in text.chars() {
        if follows_letter { out.extend(letter.to_lowercase()) } else { out.extend(letter.to_uppercase()) }
        follows_letter = letter.is_alphabetic();
    }
    out
}

fn text_split(machine: &mut Machine<'_>, text: &str, name: &str, arguments: &Arguments) -> Done<Value> {
    let separator = arguments.get(0, "sep").filter(|value| !value.is_nullish());
    let most = arguments.get(1, "maxsplit").as_ref().and_then(as_integer).and_then(|most| usize::try_from(most).ok()).unwrap_or(usize::MAX - 1);
    machine.spend(text.len() as u64 / 16)?;
    let is_last = name == "rsplit";
    let parts: Vec<String> = match &separator {
        Some(separator) => {
            let separator = separator.as_text().unwrap_or_default();
            if separator.is_empty() {
                return Err(machine.raise("ValueError", "empty separator"));
            }
            if is_last {
                let mut parts: Vec<String> = text.rsplitn(most.saturating_add(1), separator).map(str::to_owned).collect();
                parts.reverse();
                parts
            } else {
                text.splitn(most.saturating_add(1), separator).map(str::to_owned).collect()
            }
        }
        None if is_last => {
            let mut parts = Vec::new();
            let mut rest = text.trim_end();
            while !rest.is_empty() {
                let at = if parts.len() < most { rest.rfind(char::is_whitespace) } else { None };
                match at {
                    Some(at) => {
                        let word = rest.get(at..).unwrap_or_default();
                        parts.push(word.trim_start().to_owned());
                        rest = rest.get(..at).unwrap_or_default().trim_end();
                    }
                    None => {
                        parts.push(rest.to_owned());
                        rest = "";
                    }
                }
            }
            parts.reverse();
            parts
        }
        None => {
            let mut parts = Vec::new();
            let mut rest = text.trim_start();
            while !rest.is_empty() {
                let at = if parts.len() < most { rest.find(char::is_whitespace) } else { None };
                match at {
                    Some(at) => {
                        parts.push(rest.get(..at).unwrap_or_default().to_owned());
                        rest = rest.get(at..).unwrap_or_default().trim_start();
                    }
                    None => {
                        parts.push(rest.to_owned());
                        rest = "";
                    }
                }
            }
            parts
        }
    };
    texts(machine, parts)
}

fn text_method(machine: &mut Machine<'_>, text: &Rc<str>, name: &str, arguments: &Arguments) -> Done<Value> {
    machine.spend(text.len() as u64 / 64)?;
    let all = |test: fn(char) -> bool| Value::Boolean(!text.is_empty() && text.chars().all(test));
    let changed = match name {
        "upper" => text.to_uppercase(),
        "lower" | "casefold" => text.to_lowercase(),
        "capitalize" => {
            let mut letters = text.chars();
            letters.next().map(|first| first.to_uppercase().collect::<String>()).unwrap_or_default() + &letters.as_str().to_lowercase()
        }
        "title" => titled(text),
        "swapcase" => {
            let mut out = String::with_capacity(text.len());
            for letter in text.chars() {
                if letter.is_uppercase() { out.extend(letter.to_lowercase()) } else { out.extend(letter.to_uppercase()) }
            }
            out
        }
        "strip" | "lstrip" | "rstrip" => {
            let set = arguments.values.first().and_then(Value::as_text).map(str::to_owned);
            let goes = |letter: char| set.as_ref().map_or(letter.is_whitespace(), |set| set.contains(letter));
            let mut kept: &str = text;
            if name != "rstrip" {
                kept = kept.trim_start_matches(goes);
            }
            if name != "lstrip" {
                kept = kept.trim_end_matches(goes);
            }
            kept.to_owned()
        }
        "replace" => {
            let (from, to) = (text_argument(machine, arguments, 0, name)?, text_argument(machine, arguments, 1, name)?);
            let most = arguments.get(2, "count").as_ref().and_then(as_integer).and_then(|most| usize::try_from(most).ok()).unwrap_or(usize::MAX);
            let found = if from.is_empty() { text.chars().count() + 1 } else { text.matches(&*from).count() };
            machine.check_text_bytes(text.len().saturating_add(found.min(most).saturating_mul(to.len())))?;
            text.replacen(&*from, &to, most)
        }
        "join" => {
            let parts = needed(machine, arguments, 0, name)?;
            let mut out = String::new();
            for (at, part) in machine.values(&parts)?.iter().enumerate() {
                if at > 0 {
                    out.push_str(text);
                }
                match part.as_text() {
                    Some(part) => out.push_str(part),
                    None => {
                        let kind = type_name(machine, part);
                        return Err(machine.raise("TypeError", format!("sequence item {at}: expected str instance, {kind} found")));
                    }
                }
                machine.check_text_bytes(out.len())?;
            }
            out
        }
        "center" | "ljust" | "rjust" | "zfill" => {
            let width = needed(machine, arguments, 0, name)?;
            let width = usize::try_from(needed_integer(machine, &width)?).unwrap_or(0);
            machine.check_text_bytes(width)?;
            let fill = arguments.values.get(1).and_then(Value::as_text).and_then(|fill| fill.chars().next()).unwrap_or(' ');
            match name {
                "center" => justified(text, width, fill, 1, 1),
                "ljust" => justified(text, width, fill, 0, 1),
                "rjust" => justified(text, width, fill, 1, 0),
                _ => match text.strip_prefix(['-', '+']) {
                    Some(digits) => format!("{}{}", text.get(..1).unwrap_or_default(), justified(digits, width.saturating_sub(1), '0', 1, 0)),
                    None => justified(text, width, '0', 1, 0),
                },
            }
        }
        "expandtabs" => {
            let size = arguments.get(0, "tabsize").as_ref().and_then(as_integer).and_then(|size| usize::try_from(size).ok()).unwrap_or(8).min(1024);
            let mut out = String::new();
            let mut column = 0;
            for letter in text.chars() {
                match letter {
                    '\t' if size > 0 => {
                        let missing = size - column % size;
                        out.push_str(&" ".repeat(missing));
                        column += missing;
                    }
                    '\t' => {}
                    '\n' | '\r' => {
                        out.push(letter);
                        column = 0;
                    }
                    letter => {
                        out.push(letter);
                        column += 1;
                    }
                }
                machine.check_text_bytes(out.len())?;
            }
            out
        }
        "removeprefix" => {
            let affix = text_argument(machine, arguments, 0, name)?;
            text.strip_prefix(&*affix).unwrap_or(text).to_owned()
        }
        "removesuffix" => {
            let affix = text_argument(machine, arguments, 0, name)?;
            text.strip_suffix(&*affix).unwrap_or(text).to_owned()
        }
        "format" => formats::format_text(machine, text, arguments, None, 0)?,
        "format_map" => {
            let map = needed(machine, arguments, 0, name)?;
            formats::format_text(machine, text, arguments, Some(&map), 0)?
        }
        "translate" => {
            let map = needed(machine, arguments, 0, name)?;
            let mut out = String::with_capacity(text.len());
            for letter in text.chars() {
                let found = match machine.object(&map) {
                    Some(Object::Map(table)) => table.get(&Key::Integer(i128::from(letter as u32))).cloned(),
                    _ => None,
                };
                match found {
                    None => out.push(letter),
                    Some(Value::Text(text)) => out.push_str(&text),
                    Some(Value::Integer(code)) => out.extend(u32::try_from(code).ok().and_then(char::from_u32)),
                    Some(_) => {}
                }
            }
            out
        }
        "split" | "rsplit" => return text_split(machine, text, name, arguments),
        "splitlines" => {
            let keeps = arguments.get(0, "keepends").is_some_and(|keeps| matches!(keeps, Value::Boolean(true) | Value::Integer(1)));
            let mut lines = Vec::new();
            let mut rest: &str = text;
            while !rest.is_empty() {
                let at = rest.find(['\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}']).unwrap_or(rest.len());
                let after = rest.get(at..).unwrap_or_default();
                let mark = if after.starts_with("\r\n") { 2 } else { after.chars().next().map_or(0, char::len_utf8) };
                lines.push(rest.get(..if keeps { at + mark } else { at }).unwrap_or_default().to_owned());
                rest = rest.get(at + mark..).unwrap_or_default();
            }
            return texts(machine, lines);
        }
        "partition" | "rpartition" => {
            let separator = text_argument(machine, arguments, 0, name)?;
            if separator.is_empty() {
                return Err(machine.raise("ValueError", "empty separator"));
            }
            let found = if name == "partition" { text.split_once(&*separator) } else { text.rsplit_once(&*separator) };
            let parts = match found {
                Some((before, after)) => vec![Value::text(before), Value::Text(separator), Value::text(after)],
                None if name == "partition" => vec![Value::Text(Rc::clone(text)), Value::text(""), Value::text("")],
                None => vec![Value::text(""), Value::text(""), Value::Text(Rc::clone(text))],
            };
            return machine.tuple(parts);
        }
        "find" | "index" | "rfind" | "rindex" => {
            let part = text_argument(machine, arguments, 0, name)?;
            let (range, start) = text_range(text, arguments, 1);
            let at = if name.starts_with('r') { range.rfind(&*part) } else { range.find(&*part) };
            return match at {
                Some(at) => Ok(Value::Integer((start + range.get(..at).unwrap_or_default().chars().count()) as i128)),
                None if name.ends_with("index") => Err(machine.raise("ValueError", "substring not found")),
                None => Ok(Value::Integer(-1)),
            };
        }
        "count" => {
            let part = text_argument(machine, arguments, 0, name)?;
            let (range, _) = text_range(text, arguments, 1);
            return Ok(Value::Integer(if part.is_empty() { range.chars().count() + 1 } else { range.matches(&*part).count() } as i128));
        }
        "startswith" => {
            let (range, _) = text_range(text, arguments, 1);
            return any_affix(machine, arguments, name, |affix| range.starts_with(affix));
        }
        "endswith" => {
            let (range, _) = text_range(text, arguments, 1);
            return any_affix(machine, arguments, name, |affix| range.ends_with(affix));
        }
        "isalnum" => return Ok(all(char::is_alphanumeric)),
        "isalpha" => return Ok(all(char::is_alphabetic)),
        "isascii" => return Ok(Value::Boolean(text.is_ascii())),
        "isdigit" | "isdecimal" | "isnumeric" => return Ok(all(if name == "isnumeric" { char::is_numeric } else { |letter| letter.is_ascii_digit() })),
        "isspace" => return Ok(all(char::is_whitespace)),
        "isprintable" => return Ok(Value::Boolean(!text.chars().any(char::is_control))),
        "islower" => return Ok(Value::Boolean(text.chars().any(char::is_lowercase) && !text.chars().any(char::is_uppercase))),
        "isupper" => return Ok(Value::Boolean(text.chars().any(char::is_uppercase) && !text.chars().any(char::is_lowercase))),
        "istitle" => return Ok(Value::Boolean(text.chars().any(char::is_alphabetic) && titled(text) == **text)),
        "isidentifier" => {
            let is_first = text.starts_with(|first: char| first == '_' || first.is_alphabetic());
            return Ok(Value::Boolean(is_first && text.chars().all(|letter| letter == '_' || letter.is_alphanumeric())));
        }
        "encode" => {
            let encoding = arguments.get(0, "encoding").and_then(|value| value.as_text().map(str::to_lowercase)).unwrap_or_else(|| "utf-8".to_owned());
            let bytes = match encoding.replace('_', "-").as_str() {
                "utf-8" | "utf8" => Some(text.as_bytes().to_vec()),
                "ascii" | "us-ascii" => text.is_ascii().then(|| text.as_bytes().to_vec()),
                "latin-1" | "latin1" | "iso-8859-1" => text.chars().map(|letter| u8::try_from(letter as u32).ok()).collect(),
                "utf-16-le" => Some(text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
                "utf-16-be" => Some(text.encode_utf16().flat_map(u16::to_be_bytes).collect()),
                _ => return Err(machine.raise("LookupError", format!("unknown encoding: {encoding}"))),
            };
            return match bytes {
                Some(bytes) => machine.add(Object::Bytes(bytes)),
                None => Err(machine.raise("UnicodeEncodeError", format!("'{encoding}' codec can't encode a character of the text"))),
            };
        }
        "maketrans" => {
            let mut table = Table::default();
            let mut set = |from: char, to: Value| {
                let code = Value::Integer(i128::from(from as u32));
                table.insert(Key::Integer(i128::from(from as u32)), code, to);
            };
            let first = needed(machine, arguments, 0, name)?;
            if let (Some(from), Some(to)) = (first.as_text(), arguments.values.get(1).and_then(Value::as_text)) {
                for (from, to) in from.chars().zip(to.chars()) {
                    set(from, Value::Integer(i128::from(to as u32)));
                }
                for gone in arguments.values.get(2).and_then(Value::as_text).unwrap_or_default().chars() {
                    set(gone, Value::Null);
                }
            } else if let Some(Object::Map(map)) = machine.object(&first) {
                for (_, key, value) in map.iter() {
                    let from = match key {
                        Value::Text(text) => text.chars().next(),
                        key => as_integer(key).and_then(|code| u32::try_from(code).ok()).and_then(char::from_u32),
                    };
                    if let Some(from) = from {
                        set(from, value.clone());
                    }
                }
            }
            return machine.add(Object::Map(table));
        }
        _ => return Err(no_method(machine, &Value::Text(Rc::clone(text)), name)),
    };
    machine.text(changed)
}

fn list_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    if let Some(Object::Tuple(_)) = machine.object(receiver)
        && !TUPLE.contains(&name)
    {
        return Err(no_method(machine, receiver, name));
    }
    let length = builtins::length(machine, receiver)?;
    match name {
        "append" | "appendleft" => {
            let value = needed(machine, arguments, 0, name)?;
            machine.charge(size_of::<Value>())?;
            if let Some(Object::List(values)) = machine.object_mut(receiver) {
                if name == "append" { values.push(value) } else { values.insert(0, value) }
            }
        }
        "extend" | "extendleft" => {
            let more = needed(machine, arguments, 0, name)?;
            let more = machine.values(&more)?;
            machine.charge(more.len() * size_of::<Value>())?;
            if let Some(Object::List(values)) = machine.object_mut(receiver) {
                if name == "extend" {
                    values.extend(more);
                } else {
                    values.splice(0..0, more.into_iter().rev());
                }
            }
        }
        "insert" => {
            let at = needed(machine, arguments, 0, name)?;
            let at = needed_integer(machine, &at)?;
            let value = needed(machine, arguments, 1, name)?;
            let at = (if at < 0 { at.saturating_add(length as i128) } else { at }).clamp(0, length as i128) as usize;
            machine.charge(size_of::<Value>())?;
            if let Some(Object::List(values)) = machine.object_mut(receiver) {
                values.insert(at, value);
            }
        }
        "pop" | "popleft" => {
            if length == 0 {
                return Err(machine.raise("IndexError", "pop from empty list"));
            }
            let at = match arguments.values.first() {
                Some(at) => {
                    let at = at.clone();
                    needed_integer(machine, &at)?
                }
                None => if name == "pop" { -1 } else { 0 },
            };
            let at = if at < 0 { at.saturating_add(length as i128) } else { at };
            let removed = match (usize::try_from(at), machine.object_mut(receiver)) {
                (Ok(at), Some(Object::List(values))) if at < values.len() => Some(values.remove(at)),
                _ => None,
            };
            return removed.ok_or_else(|| machine.raise("IndexError", "pop index out of range"));
        }
        "remove" | "index" | "count" => {
            let wanted = needed(machine, arguments, 0, name)?;
            let start = arguments.values.get(1).and_then(as_integer).map_or(0, |start| {
                (if start < 0 { start.saturating_add(length as i128) } else { start }).clamp(0, length as i128) as usize
            });
            let mut found = 0i128;
            for (at, value) in machine.values(receiver)?.into_iter().enumerate().skip(start) {
                machine.spend(1)?;
                if ops::equal(machine, &value, &wanted, 0)? {
                    match name {
                        "count" => found += 1,
                        "index" => return Ok(Value::Integer(at as i128)),
                        _ => {
                            if let Some(Object::List(values)) = machine.object_mut(receiver)
                                && at < values.len()
                            {
                                values.remove(at);
                            }
                            return Ok(Value::Null);
                        }
                    }
                }
            }
            if name == "count" {
                return Ok(Value::Integer(found));
            }
            let shown = ops::repr(machine, &wanted, 0)?;
            let message = if name == "index" { format!("{shown} is not in list") } else { "list.remove(x): x not in list".to_owned() };
            return Err(machine.raise("ValueError", message));
        }
        "clear" => {
            if let Some(Object::List(values)) = machine.object_mut(receiver) {
                values.clear();
            }
        }
        "copy" => {
            let values = machine.values(receiver)?;
            return machine.list(values);
        }
        "reverse" => {
            if let Some(Object::List(values)) = machine.object_mut(receiver) {
                values.reverse();
            }
        }
        "rotate" => {
            let by = arguments.values.first().and_then(as_integer).unwrap_or(1);
            if let Some(Object::List(values)) = machine.object_mut(receiver)
                && !values.is_empty()
            {
                let by = by.rem_euclid(values.len() as i128) as usize;
                values.rotate_right(by);
            }
        }
        "sort" => {
            let is_reversed = match arguments.named("reverse") {
                Some(value) => machine.is_true(&value)?,
                None => false,
            };
            let values = machine.values(receiver)?;
            let values = sorted(machine, values, arguments.named("key"), is_reversed)?;
            if let Some(Object::List(slot)) = machine.object_mut(receiver) {
                *slot = values;
            }
        }
        _ => return Err(no_method(machine, receiver, name)),
    }
    Ok(Value::Null)
}

fn map_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let entries = |machine: &Machine<'_>| -> Vec<(Value, Value)> {
        match machine.object(receiver) {
            Some(Object::Map(table)) => table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect(),
            _ => Vec::new(),
        }
    };
    match name {
        "get" | "setdefault" | "pop" => {
            let key = needed(machine, arguments, 0, name)?;
            let hashed = ops::key(machine, &key)?;
            let known = match machine.object_mut(receiver) {
                Some(Object::Map(table)) if name == "pop" => table.remove(&hashed),
                Some(Object::Map(table)) => table.get(&hashed).cloned(),
                _ => None,
            };
            let default = arguments.values.get(1).cloned();
            match (known, default, name) {
                (Some(value), ..) => Ok(value),
                (None, default, "setdefault") => {
                    let value = default.unwrap_or(Value::Null);
                    if let Some(Object::Map(table)) = machine.object_mut(receiver) {
                        table.insert(hashed, key, value.clone());
                    }
                    Ok(value)
                }
                (None, Some(default), _) => Ok(default),
                (None, None, "get") => Ok(Value::Null),
                (None, None, _) => Err(raise_with(machine, "KeyError", vec![key])),
            }
        }
        "keys" => {
            let keys = entries(machine).into_iter().map(|(key, _)| key).collect();
            machine.list(keys)
        }
        "values" => {
            let values = entries(machine).into_iter().map(|(_, value)| value).collect();
            machine.list(values)
        }
        "items" | "most_common" => {
            let mut listed = entries(machine);
            machine.spend(listed.len() as u64)?;
            if name == "most_common" {
                listed.sort_by_key(|(_, count)| std::cmp::Reverse(as_integer(count)));
                if let Some(most) = arguments.values.first().and_then(as_integer) {
                    listed.truncate(usize::try_from(most).unwrap_or(0));
                }
            }
            let mut pairs = Vec::with_capacity(listed.len());
            for (key, value) in listed {
                pairs.push(machine.tuple(vec![key, value])?);
            }
            machine.list(pairs)
        }
        "elements" => {
            let mut values = Vec::new();
            for (key, count) in entries(machine) {
                let count = usize::try_from(as_integer(&count).unwrap_or(0)).unwrap_or(0);
                machine.charge(count.saturating_mul(size_of::<Value>()))?;
                values.extend(std::iter::repeat_n(key, count));
            }
            machine.list(values)
        }
        "copy" => match machine.object(receiver) {
            Some(Object::Map(table)) => {
                let table = table.clone();
                machine.add(Object::Map(table))
            }
            _ => Ok(Value::Null),
        },
        "clear" => {
            if let Some(Object::Map(table)) = machine.object_mut(receiver) {
                table.clear();
            }
            Ok(Value::Null)
        }
        "popitem" => {
            let is_last = arguments.get(0, "last").is_none_or(|value| !matches!(value, Value::Boolean(false)));
            let found = match machine.object(receiver) {
                Some(Object::Map(table)) => if is_last { table.iter().next_back() } else { table.iter().next() }
                    .map(|(key, shown, value)| (key.clone(), shown.clone(), value.clone())),
                _ => None,
            };
            let Some((key, shown, value)) = found else {
                return Err(raise_with(machine, "KeyError", vec![Value::text("popitem(): dictionary is empty")]));
            };
            if let Some(Object::Map(table)) = machine.object_mut(receiver) {
                table.remove(&key);
            }
            machine.tuple(vec![shown, value])
        }
        "move_to_end" => {
            let key = needed(machine, arguments, 0, name)?;
            let hashed = ops::key(machine, &key)?;
            let is_last = arguments.get(1, "last").is_none_or(|value| !matches!(value, Value::Boolean(false)));
            let moved = match machine.object_mut(receiver) {
                Some(Object::Map(table)) => table.remove(&hashed).map(|value| {
                    if is_last {
                        table.insert(hashed, key.clone(), value);
                    } else {
                        let rest = std::mem::take(table);
                        table.factory = rest.factory.clone();
                        table.insert(hashed, key.clone(), value);
                        for (key, shown, value) in rest.iter() {
                            table.insert(key.clone(), shown.clone(), value.clone());
                        }
                    }
                }),
                _ => None,
            };
            if moved.is_some() { Ok(Value::Null) } else { Err(raise_with(machine, "KeyError", vec![key])) }
        }
        "update" | "subtract" => {
            let is_counter = matches!(machine.object(receiver), Some(Object::Map(Table { factory: Some(Value::Builtin("Counter")), .. })));
            if let Some(from) = arguments.values.first() {
                if is_counter || name == "subtract" {
                    count(machine, receiver, from, if name == "update" { 1 } else { -1 })?;
                } else {
                    update(machine, receiver, from)?;
                }
            }
            if let Some(Object::Map(table)) = machine.object_mut(receiver) {
                for (name, value) in &arguments.named {
                    table.set_named(name, value.clone());
                }
            }
            Ok(Value::Null)
        }
        "fromkeys" => type_method(machine, "dict", &Rc::from(name), arguments.clone()),
        _ => Err(no_method(machine, receiver, name)),
    }
}

fn set_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let own = match machine.object(receiver) {
        Some(Object::Set(table)) if !matches!(name, "add" | "discard" | "remove" | "pop" | "clear") => table.clone(),
        _ => Table::default(),
    };
    let mut others = Vec::new();
    if matches!(
        name,
        "union" | "update" | "intersection" | "intersection_update" | "difference" | "difference_update" | "issubset" | "issuperset" | "isdisjoint"
            | "symmetric_difference" | "symmetric_difference_update"
    ) {
        for other in &arguments.values {
            let values = machine.values(other)?;
            others.push(ops::table_of(machine, values, &Value::Null)?);
        }
    }
    let first = others.first();
    let result = match name {
        "add" => {
            let value = needed(machine, arguments, 0, name)?;
            let key = ops::key(machine, &value)?;
            machine.charge(size_of::<Value>() * 5)?;
            if let Some(Object::Set(table)) = machine.object_mut(receiver) {
                table.insert(key, value, Value::Null);
            }
            return Ok(Value::Null);
        }
        "discard" | "remove" => {
            let value = needed(machine, arguments, 0, name)?;
            let key = ops::key(machine, &value)?;
            let removed = match machine.object_mut(receiver) {
                Some(Object::Set(table)) => table.remove(&key).is_some(),
                _ => false,
            };
            return if removed || name == "discard" { Ok(Value::Null) } else { Err(raise_with(machine, "KeyError", vec![value])) };
        }
        "pop" => {
            let found = match machine.object_mut(receiver) {
                Some(Object::Set(table)) => {
                    let first = table.iter().next().map(|(key, shown, _)| (key.clone(), shown.clone()));
                    if let Some((key, _)) = &first {
                        table.remove(key);
                    }
                    first
                }
                _ => None,
            };
            return match found {
                Some((_, value)) => Ok(value),
                None => Err(raise_with(machine, "KeyError", vec![Value::text("pop from an empty set")])),
            };
        }
        "clear" => {
            if let Some(Object::Set(table)) = machine.object_mut(receiver) {
                table.clear();
            }
            return Ok(Value::Null);
        }
        "issubset" => return Ok(Value::Boolean(first.is_some_and(|other| own.iter().all(|(key, _, _)| other.has(key))))),
        "issuperset" => return Ok(Value::Boolean(first.is_some_and(|other| other.iter().all(|(key, _, _)| own.has(key))))),
        "isdisjoint" => return Ok(Value::Boolean(first.is_none_or(|other| !other.iter().any(|(key, _, _)| own.has(key))))),
        "copy" => own,
        "union" | "update" => others.iter().fold(own, |own, other| union(&own, other)),
        "intersection" | "intersection_update" => others.iter().fold(own, |own, other| chosen(&own, |key| other.has(key))),
        "difference" | "difference_update" => others.iter().fold(own, |own, other| chosen(&own, |key| !other.has(key))),
        "symmetric_difference" | "symmetric_difference_update" => {
            others.iter().fold(own, |own, other| union(&chosen(&own, |key| !other.has(key)), &chosen(other, |key| !own.has(key))))
        }
        _ => return Err(no_method(machine, receiver, name)),
    };
    if name.ends_with("update") {
        if let Some(Object::Set(table)) = machine.object_mut(receiver) {
            *table = result;
        }
        return Ok(Value::Null);
    }
    machine.add(Object::Set(result))
}

fn found_in(bytes: &[u8], part: &[u8]) -> Option<usize> {
    if part.is_empty() { Some(0) } else { bytes.windows(part.len()).position(|window| window == part) }
}

fn bytes_method(machine: &mut Machine<'_>, receiver: &Value, bytes: &[u8], name: &str, arguments: &Arguments) -> Done<Value> {
    machine.spend(bytes.len() as u64 / 64)?;
    let part = |machine: &Machine<'_>, at: usize| match arguments.values.get(at).and_then(|value| machine.object(value)) {
        Some(Object::Bytes(bytes)) => bytes.clone(),
        _ => Vec::new(),
    };
    let result = match name {
        "decode" => {
            let encoding = arguments.get(0, "encoding").and_then(|value| value.as_text().map(str::to_lowercase)).unwrap_or_else(|| "utf-8".to_owned());
            let is_lenient = arguments.get(1, "errors").is_some_and(|value| matches!(value.as_text(), Some("replace" | "ignore")));
            let text = match encoding.replace('_', "-").as_str() {
                "latin-1" | "latin1" | "iso-8859-1" => bytes.iter().map(|byte| char::from(*byte)).collect(),
                "utf-8" | "utf8" | "ascii" | "us-ascii" => match std::str::from_utf8(bytes) {
                    Ok(text) => text.to_owned(),
                    Err(_) if is_lenient => String::from_utf8_lossy(bytes).into_owned(),
                    Err(error) => {
                        let at = error.valid_up_to();
                        let byte = bytes.get(at).copied().unwrap_or(0);
                        let message = format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {at}: invalid start byte");
                        return Err(machine.raise("UnicodeDecodeError", message));
                    }
                },
                _ => return Err(machine.raise("LookupError", format!("unknown encoding: {encoding}"))),
            };
            return machine.text(text);
        }
        "hex" => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            return machine.text(digits);
        }
        "find" => {
            let part = part(machine, 0);
            return Ok(Value::Integer(found_in(bytes, &part).map_or(-1, |at| at as i128)));
        }
        "count" => {
            let part = part(machine, 0);
            let mut rest = bytes;
            let mut count = 0;
            while let Some(at) = found_in(rest, &part).filter(|_| !part.is_empty()) {
                count += 1;
                rest = rest.get(at + part.len()..).unwrap_or_default();
            }
            return Ok(Value::Integer(count));
        }
        "startswith" => return Ok(Value::Boolean(bytes.starts_with(&part(machine, 0)))),
        "endswith" => return Ok(Value::Boolean(bytes.ends_with(&part(machine, 0)))),
        "upper" => bytes.to_ascii_uppercase(),
        "lower" => bytes.to_ascii_lowercase(),
        "strip" => bytes.trim_ascii().to_vec(),
        "join" => {
            let parts = needed(machine, arguments, 0, name)?;
            let mut out = Vec::new();
            for (at, value) in machine.values(&parts)?.iter().enumerate() {
                if at > 0 {
                    out.extend_from_slice(bytes);
                }
                if let Some(Object::Bytes(more)) = machine.object(value) {
                    out.extend_from_slice(more);
                }
                machine.check_text_bytes(out.len())?;
            }
            out
        }
        "replace" | "split" => {
            let (from, to) = (part(machine, 0), part(machine, 1));
            if from.is_empty() {
                return Err(machine.raise("ValueError", "empty separator"));
            }
            let mut parts: Vec<Vec<u8>> = Vec::new();
            let mut rest = bytes;
            while let Some(at) = found_in(rest, &from) {
                parts.push(rest.get(..at).unwrap_or_default().to_vec());
                rest = rest.get(at + from.len()..).unwrap_or_default();
            }
            parts.push(rest.to_vec());
            if name == "split" {
                let mut values = Vec::with_capacity(parts.len());
                for part in parts {
                    values.push(machine.add(Object::Bytes(part))?);
                }
                return machine.list(values);
            }
            machine.check_text_bytes(bytes.len().saturating_add(parts.len().saturating_mul(to.len())))?;
            parts.join(to.as_slice())
        }
        _ => return Err(no_method(machine, receiver, name)),
    };
    machine.add(Object::Bytes(result))
}

fn number_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    match (receiver, name) {
        (Value::Float(number), "is_integer") => Ok(Value::Boolean(number.is_finite() && number.fract() == 0.0)),
        (_, "is_integer") => Ok(Value::Boolean(true)),
        (_, "conjugate") => Ok(receiver.clone()),
        (_, "bit_length") => Ok(Value::Integer(i128::from(128 - as_integer(receiver).unwrap_or(0).unsigned_abs().leading_zeros()))),
        (_, "bit_count") => Ok(Value::Integer(i128::from(as_integer(receiver).unwrap_or(0).unsigned_abs().count_ones()))),
        (_, "to_bytes") => {
            let number = as_integer(receiver).unwrap_or(0);
            let length = arguments.get(0, "length").as_ref().and_then(as_integer).and_then(|length| usize::try_from(length).ok()).unwrap_or(1);
            let is_little = arguments.get(1, "byteorder").is_some_and(|order| order.as_text() == Some("little"));
            let is_signed = arguments.named("signed").is_some_and(|value| matches!(value, Value::Boolean(true)));
            machine.check_text_bytes(length)?;
            let all = number.to_be_bytes();
            let fits = length >= all.len() || {
                let bits = u32::try_from(length * 8).unwrap_or(u32::MAX);
                if is_signed { number >= -(1 << (bits - bits.min(1))) && number < 1 << (bits - bits.min(1)) } else { number >= 0 && number >> bits == 0 }
            };
            if !fits || number < 0 && !is_signed {
                return Err(machine.raise("OverflowError", if number < 0 { "can't convert negative int to unsigned" } else { "int too big to convert" }));
            }
            let mut bytes = vec![if number < 0 { 0xff } else { 0 }; length.saturating_sub(all.len())];
            bytes.extend_from_slice(all.get(all.len().saturating_sub(length)..).unwrap_or_default());
            if is_little {
                bytes.reverse();
            }
            machine.add(Object::Bytes(bytes))
        }
        _ => Err(no_method(machine, receiver, name)),
    }
}

fn decimal_method(machine: &mut Machine<'_>, number: Decimal, name: &str, arguments: &Arguments) -> Done<Value> {
    let other = match arguments.values.first() {
        Some(Value::Decimal(other)) => *other,
        Some(value) => Decimal::from_integer(as_integer(value).unwrap_or(0)),
        None => Decimal::from_integer(0),
    };
    let result = match name {
        "quantize" => {
            let mode = arguments.get(1, "rounding").and_then(|mode| mode.as_text().map(str::to_owned));
            let scale = other.scale;
            let nearest = number.rounded(scale);
            match mode.as_deref() {
                None | Some("ROUND_HALF_EVEN") => nearest,
                Some(mode) => {
                    let unit = 10i128.checked_pow(number.scale.saturating_sub(scale)).unwrap_or(1);
                    let (quotient, left) = (number.coefficient / unit, number.coefficient % unit);
                    let away = if number.coefficient < 0 { -1 } else { 1 };
                    let twice = left.unsigned_abs().saturating_mul(2);
                    let steps = match mode {
                        "ROUND_UP" => left != 0,
                        "ROUND_DOWN" => false,
                        "ROUND_CEILING" => left > 0,
                        "ROUND_FLOOR" => left < 0,
                        "ROUND_HALF_DOWN" => twice > unit.unsigned_abs(),
                        _ => twice >= unit.unsigned_abs() && left != 0,
                    };
                    if scale >= number.scale { nearest } else { Some(Decimal { coefficient: if steps { quotient + away } else { quotient }, scale }) }
                }
            }
        }
        "to_integral_value" => number.rounded(0),
        "copy_abs" => Some(Decimal { coefficient: number.coefficient.saturating_abs(), scale: number.scale }),
        "copy_negate" => Some(Decimal { coefficient: number.coefficient.saturating_neg(), scale: number.scale }),
        "normalize" => {
            let mut plain = number;
            while plain.scale > 0 && plain.coefficient % 10 == 0 {
                plain = Decimal { coefficient: plain.coefficient / 10, scale: plain.scale - 1 };
            }
            Some(plain)
        }
        "sqrt" => {
            if number.coefficient < 0 {
                return Err(machine.raise("InvalidOperation", "[<class 'decimal.InvalidOperation'>]"));
            }
            let mut root = Decimal::parse(&format!("{:.17}", number.number().sqrt()));
            for _ in 0..3 {
                let Some(guess) = root.filter(|guess| guess.coefficient != 0) else {
                    break;
                };
                let better = number.divide(guess).and_then(|quotient| quotient.add(guess)).and_then(|sum| sum.divide(Decimal::from_integer(2)));
                root = better.and_then(|better| better.rounded(20)).or(Some(guess));
            }
            root.map(|root| {
                let mut plain = root;
                while plain.scale > 0 && plain.coefficient % 10 == 0 {
                    plain = Decimal { coefficient: plain.coefficient / 10, scale: plain.scale - 1 };
                }
                plain
            })
        }
        "compare" => return Ok(Value::Decimal(Decimal::from_integer(number.compare(other) as i128))),
        "is_nan" => return Ok(Value::Boolean(false)),
        "is_finite" => return Ok(Value::Boolean(true)),
        "is_zero" => return Ok(Value::Boolean(number.coefficient == 0)),
        "is_signed" => return Ok(Value::Boolean(number.coefficient < 0)),
        _ => return Err(no_method(machine, &Value::Decimal(number), name)),
    };
    match result {
        Some(number) => Ok(Value::Decimal(number)),
        None => Err(machine.raise("InvalidOperation", "[<class 'decimal.InvalidOperation'>]")),
    }
}

fn generator_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let next = match (name, receiver, machine.object(receiver)) {
        ("__iter__", ..) => return Ok(receiver.clone()),
        ("send", Value::Object(at), Some(Object::Generator(_))) => machine.resume(*at, arguments.values.first().cloned())?,
        ("close", _, _) => {
            match machine.object_mut(receiver) {
                Some(Object::Generator(frame)) => *frame = None,
                Some(iterator @ Object::Iterator(_)) => *iterator = Object::Iterator(Iteration::Values { values: Vec::new(), at: 0 }),
                _ => {}
            }
            return Ok(Value::Null);
        }
        ("throw", ..) => {
            let thrown = needed(machine, arguments, 0, name)?;
            generator_method(machine, receiver, "close", arguments)?;
            let thrown = super::thrown(machine, thrown)?;
            return Err(Throw::Value(thrown));
        }
        ("__next__", ..) => machine.next(receiver)?,
        _ => return Err(no_method(machine, receiver, name)),
    };
    match next {
        Some(value) => Ok(value),
        None => Err(machine.raise("StopIteration", "")),
    }
}

/// The value of a regular expression's flags as Python's integer writes them.
pub(super) fn options_of(flags: i128) -> crate::pattern::Options {
    crate::pattern::Options { ignore_case: flags & 2 != 0, multiline: flags & 8 != 0, dot_all: flags & 16 != 0, extended: flags & 64 != 0 }
}

fn matched(machine: &mut Machine<'_>, pattern: &Pattern, text: &Rc<str>, spans: Spans) -> Done<Value> {
    machine.add(Object::Match { text: Rc::clone(text), spans, names: Rc::new(pattern.names.clone()) })
}

fn run_pattern<T>(machine: &mut Machine<'_>, run: impl FnOnce(&mut u64) -> Result<T, String>) -> Done<T> {
    let before = machine.steps_left();
    let mut left = before;
    let result = run(&mut left);
    machine.spend(before.saturating_sub(left))?;
    result.map_err(|message| machine.raise("re.error", message))
}

fn group_value(text: &str, spans: &Spans, group: usize) -> Value {
    group_text(text, spans, group).map_or(Value::Null, Value::text)
}

/// What a replacement writes for `\1`, `\g<name>` and the escapes.
fn expanded(machine: &mut Machine<'_>, template: &str, text: &str, spans: &Spans, names: &[(String, usize)]) -> Done<String> {
    let mut out = String::new();
    let mut letters = template.chars().peekable();
    while let Some(letter) = letters.next() {
        if letter != '\\' {
            out.push(letter);
            continue;
        }
        match letters.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('g') if letters.peek() == Some(&'<') => {
                letters.next();
                let name: String = letters.by_ref().take_while(|letter| *letter != '>').collect();
                let group = name.parse().ok().or_else(|| names.iter().find(|(known, _)| *known == name).map(|(_, group)| *group));
                match group.filter(|group| *group < spans.len()) {
                    Some(group) => out.push_str(group_text(text, spans, group).unwrap_or_default()),
                    None => return Err(machine.raise("IndexError", format!("unknown group name '{name}'"))),
                }
            }
            Some(digit @ '0'..='9') => {
                let mut group = digit.to_digit(10).unwrap_or(0) as usize;
                if let Some(second) = letters.peek().and_then(|letter| letter.to_digit(10)).filter(|second| group * 10 + (*second as usize) < spans.len()) {
                    group = group * 10 + second as usize;
                    letters.next();
                }
                if group >= spans.len() {
                    return Err(machine.raise("re.error", format!("invalid group reference {group}")));
                }
                out.push_str(group_text(text, spans, group).unwrap_or_default());
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    Ok(out)
}

pub(super) fn pattern_method(machine: &mut Machine<'_>, pattern: &Rc<Pattern>, name: &str, arguments: &Arguments) -> Done<Value> {
    let subject = if matches!(name, "sub" | "subn") { 1 } else { 0 };
    let text = match arguments.get(subject, "string") {
        Some(Value::Text(text)) => text,
        Some(other) => {
            let kind = type_name(machine, &other);
            return Err(machine.raise("TypeError", format!("expected string or bytes-like object, got '{kind}'")));
        }
        None => return Err(builtins::missing(machine, name)),
    };
    match name {
        "match" | "search" | "fullmatch" => {
            let from = arguments.get(1, "pos").as_ref().and_then(as_integer).and_then(|at| usize::try_from(at).ok()).unwrap_or(0);
            let from = text.char_indices().nth(from).map_or(text.len(), |(byte, _)| byte);
            let spans = if name == "fullmatch" {
                run_pattern(machine, |steps| pattern.find_whole(&text, from, steps))?
            } else {
                run_pattern(machine, |steps| pattern.find(&text, from, name == "match", steps))?
            };
            match spans {
                Some(spans) => matched(machine, pattern, &text, spans),
                None => Ok(Value::Null),
            }
        }
        "findall" | "finditer" => {
            let all = run_pattern(machine, |steps| pattern.find_all(&text, usize::MAX, steps))?;
            let mut values = Vec::with_capacity(all.len());
            for spans in all {
                values.push(if name == "finditer" {
                    matched(machine, pattern, &text, spans)?
                } else {
                    let plain = |group| Value::text(group_text(&text, &spans, group).unwrap_or_default());
                    match pattern.groups {
                        0 => plain(0),
                        1 => plain(1),
                        groups => machine.tuple((1..=groups).map(plain).collect())?,
                    }
                });
            }
            if name == "finditer" { machine.add(Object::Iterator(Iteration::Values { values, at: 0 })) } else { machine.list(values) }
        }
        "split" => {
            let most = arguments.get(1, "maxsplit").as_ref().and_then(as_integer).and_then(|most| usize::try_from(most).ok()).filter(|most| *most > 0);
            let all = run_pattern(machine, |steps| pattern.find_all(&text, most.unwrap_or(usize::MAX), steps))?;
            let mut parts = Vec::new();
            let mut last = 0;
            for spans in &all {
                let (start, end) = spans.first().copied().flatten().unwrap_or((0, 0));
                parts.push(Value::text(text.get(last..start).unwrap_or_default()));
                parts.extend((1..=pattern.groups).map(|group| group_value(&text, spans, group)));
                last = end;
            }
            parts.push(Value::text(text.get(last..).unwrap_or_default()));
            machine.list(parts)
        }
        "sub" | "subn" => {
            let replacement = needed(machine, arguments, 0, name)?;
            let most = arguments.get(2, "count").as_ref().and_then(as_integer).and_then(|most| usize::try_from(most).ok()).filter(|most| *most > 0);
            let all = run_pattern(machine, |steps| pattern.find_all(&text, most.unwrap_or(usize::MAX), steps))?;
            let mut out = String::new();
            let mut last = 0;
            for spans in &all {
                let (start, end) = spans.first().copied().flatten().unwrap_or((0, 0));
                out.push_str(text.get(last..start).unwrap_or_default());
                if let Some(template) = replacement.as_text() {
                    out.push_str(&expanded(machine, template, &text, spans, &pattern.names)?);
                } else {
                    let found = matched(machine, pattern, &text, spans.clone())?;
                    let answer = machine.call(&replacement, Value::Unset, Arguments::of(vec![found]))?;
                    out.push_str(answer.as_text().unwrap_or_default());
                }
                machine.check_text_bytes(out.len())?;
                last = end;
            }
            out.push_str(text.get(last..).unwrap_or_default());
            let whole = machine.text(out)?;
            if name == "subn" { machine.tuple(vec![whole, Value::Integer(all.len() as i128)]) } else { Ok(whole) }
        }
        _ => Err(machine.raise("AttributeError", format!("'re.Pattern' object has no attribute '{name}'"))),
    }
}

/// The group a match's method means: a number or a name.
fn group_number(machine: &mut Machine<'_>, receiver: &Value, group: &Value) -> Done<usize> {
    let found = match machine.object(receiver) {
        Some(Object::Match { spans, names, .. }) => match group {
            Value::Text(name) => names.iter().find(|(known, _)| **known == **name).map(|(_, group)| *group),
            group => as_integer(group).and_then(|group| usize::try_from(group).ok()).filter(|group| *group < spans.len()),
        },
        _ => None,
    };
    found.ok_or_else(|| machine.raise("IndexError", "no such group"))
}

pub(super) fn group(machine: &mut Machine<'_>, receiver: &Value, group: &Value) -> Done<Value> {
    let group = group_number(machine, receiver, group)?;
    Ok(match machine.object(receiver) {
        Some(Object::Match { text, spans, .. }) => group_value(text, spans, group),
        _ => Value::Null,
    })
}

fn match_method(machine: &mut Machine<'_>, receiver: &Value, name: &str, arguments: &Arguments) -> Done<Value> {
    let Some(Object::Match { text, spans, names }) = machine.object(receiver) else {
        return Ok(Value::Null);
    };
    let (text, spans, names) = (Rc::clone(text), spans.clone(), Rc::clone(names));
    let default = arguments.get(0, "default").unwrap_or(Value::Null);
    match name {
        "group" => {
            let mut values = Vec::new();
            for wanted in &arguments.values {
                values.push(group(machine, receiver, wanted)?);
            }
            match values.len() {
                0 => Ok(group_value(&text, &spans, 0)),
                1 => Ok(values.remove(0)),
                _ => machine.tuple(values),
            }
        }
        "groups" => {
            let values = (1..spans.len()).map(|group| group_text(&text, &spans, group).map_or_else(|| default.clone(), Value::text)).collect();
            machine.tuple(values)
        }
        "groupdict" => {
            let mut table = Table::default();
            for (name, group) in names.iter() {
                table.set_named(name, group_text(&text, &spans, *group).map_or_else(|| default.clone(), Value::text));
            }
            machine.add(Object::Map(table))
        }
        "start" | "end" | "span" => {
            let wanted = match arguments.values.first() {
                Some(wanted) => group_number(machine, receiver, wanted)?,
                None => 0,
            };
            let letters = |byte: usize| Value::Integer(text.get(..byte).unwrap_or_default().chars().count() as i128);
            let (start, end) = match spans.get(wanted).copied().flatten() {
                Some((start, end)) => (letters(start), letters(end)),
                None => (Value::Integer(-1), Value::Integer(-1)),
            };
            match name {
                "start" => Ok(start),
                "end" => Ok(end),
                _ => machine.tuple(vec![start, end]),
            }
        }
        "expand" => {
            let template = needed(machine, arguments, 0, name)?;
            let whole = expanded(machine, template.as_text().unwrap_or_default(), &text, &spans, &names)?;
            machine.text(whole)
        }
        _ => Err(no_method(machine, receiver, name)),
    }
}
