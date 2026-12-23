//! Python's `%` operator, `str.format` and `format`.

use super::ops::{self, as_float, as_integer, plain_number};
use crate::machine::{Arguments, Done, Machine, Object, Value};
use crate::text::{Layout, number_text};
use std::rc::Rc;

/// `text % values`.
pub(super) fn percent(machine: &mut Machine<'_>, text: &str, values: &Value) -> Done<String> {
    let listed = match machine.object(values) {
        Some(Object::Tuple(values)) => values.clone(),
        _ => vec![values.clone()],
    };
    let is_map = matches!(machine.object(values), Some(Object::Map(_)));
    let mut given = listed.into_iter();
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('%') {
        out.push_str(rest.get(..at).unwrap_or_default());
        rest = rest.get(at + 1..).unwrap_or_default();
        if let Some(after) = rest.strip_prefix('%') {
            out.push('%');
            rest = after;
            continue;
        }
        let mut named = None;
        if is_map
            && let Some(after) = rest.strip_prefix('(')
            && let Some(end) = after.find(')')
        {
            let name = Value::text(after.get(..end).unwrap_or_default());
            named = Some(ops::get_index(machine, values, &name)?);
            rest = after.get(end + 1..).unwrap_or_default();
        }
        let mut stars = 0usize;
        let mut star = || {
            stars += 1;
            given.next().as_ref().and_then(as_integer).and_then(|number| i64::try_from(number).ok()).unwrap_or(0)
        };
        let Some((layout, used)) = Layout::parse_printf(rest, &mut star) else {
            return Err(machine.raise("ValueError", "incomplete format"));
        };
        rest = rest.get(used..).unwrap_or_default();
        let Some(value) = named.or_else(|| given.next()) else {
            return Err(machine.raise("TypeError", "not enough arguments for format string"));
        };
        out.push_str(&directive(machine, layout, &value)?);
        machine.check_text_bytes(out.len())?;
    }
    if !is_map && given.next().is_some() {
        return Err(machine.raise("TypeError", "not all arguments converted during string formatting"));
    }
    out.push_str(rest);
    Ok(out)
}

fn directive(machine: &mut Machine<'_>, layout: Layout, value: &Value) -> Done<String> {
    let kind = layout.kind.unwrap_or('s');
    match kind {
        's' => {
            let text = ops::text_of(machine, value)?;
            Ok(layout.text(&text))
        }
        'r' | 'a' => {
            let text = ops::repr(machine, value, 0)?;
            Ok(layout.text(&text))
        }
        'c' => match (value.as_text(), as_integer(value)) {
            (Some(text), _) => Ok(layout.text(text)),
            (_, Some(code)) => Ok(layout.text(&u32::try_from(code).ok().and_then(char::from_u32).map(String::from).unwrap_or_default())),
            _ => Err(machine.raise("TypeError", "%c requires int or char")),
        },
        'd' | 'i' | 'u' | 'x' | 'X' | 'o' => match plain_number(value) {
            Some(Value::Integer(number)) => Ok(layout.integer(number)),
            Some(Value::Float(number)) if matches!(kind, 'd' | 'i' | 'u') => Ok(layout.integer(number.trunc() as i128)),
            Some(Value::Decimal(number)) if matches!(kind, 'd' | 'i' | 'u') => Ok(layout.integer(number.whole())),
            _ => {
                let given = ops::type_name(machine, value);
                Err(machine.raise("TypeError", format!("%{kind} format: a real number is required, not {given}")))
            }
        },
        'e' | 'E' | 'f' | 'F' | 'g' | 'G' => match as_float(value) {
            Some(number) => Ok(layout.float(number)),
            None => {
                let given = ops::type_name(machine, value);
                Err(machine.raise("TypeError", format!("must be real number, not {given}")))
            }
        },
        other => Err(machine.raise("ValueError", format!("unsupported format character '{other}'"))),
    }
}

/// `format(value, specification)`.
pub(super) fn format_value(machine: &mut Machine<'_>, value: &Value, specification: &str) -> Done<String> {
    if let Some(text) = ops::call_special(machine, value, "__format__", vec![Value::text(specification)])? {
        return Ok(text.as_text().unwrap_or_default().to_owned());
    }
    if specification.is_empty() {
        return ops::text_of(machine, value);
    }
    let Some(mut layout) = Layout::parse_specification(specification) else {
        let kind = ops::type_name(machine, value);
        return Err(machine.raise("ValueError", format!("Invalid format specifier '{specification}' for object of type '{kind}'")));
    };
    let kind = layout.kind;
    let unknown = |machine: &mut Machine<'_>, value: &Value| {
        let given = ops::type_name(machine, value);
        machine.raise("ValueError", format!("Unknown format code '{}' for object of type '{given}'", kind.unwrap_or(' ')))
    };
    match value {
        Value::Integer(_) | Value::Boolean(_) if !(matches!(value, Value::Boolean(_)) && kind.is_none()) => {
            let number = as_integer(value).unwrap_or(0);
            match kind {
                None | Some('d' | 'n' | 'x' | 'X' | 'o' | 'b') => Ok(layout.integer(number)),
                Some('c') => Ok(layout.text(&u32::try_from(number).ok().and_then(char::from_u32).map(String::from).unwrap_or_default())),
                Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | '%') => Ok(layout.float(number as f64)),
                _ => Err(unknown(machine, value)),
            }
        }
        Value::Float(number) => match kind {
            None if layout.precision.is_none() => {
                layout.align = layout.align.or(Some(if layout.zero { '=' } else { '>' }));
                let sign = if layout.sign == Some('+') && *number >= 0.0 { "+" } else { "" };
                let shown = format!("{sign}{}", number_text(*number, true));
                if layout.zero && layout.fill.is_none() {
                    layout.fill = Some('0');
                }
                if layout.align == Some('=') {
                    layout.align = Some('>');
                }
                Ok(layout.text(&shown))
            }
            None | Some('n') => {
                layout.kind = Some('g');
                Ok(layout.float(*number))
            }
            Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | '%') => Ok(layout.float(*number)),
            _ => Err(unknown(machine, value)),
        },
        Value::Decimal(number) => match kind {
            Some('f' | 'F') => {
                let shown = number.rounded(layout.precision.unwrap_or(number.scale as usize) as u32).unwrap_or(*number).text();
                layout.precision = None;
                Ok(decimal_layout(&layout, &shown))
            }
            None => Ok(decimal_layout(&layout, &number.text())),
            Some('e' | 'E' | 'g' | 'G' | '%') => Ok(layout.float(number.number())),
            _ => Err(unknown(machine, value)),
        },
        _ if matches!(kind, None | Some('s')) => {
            let text = ops::text_of(machine, value)?;
            layout.align = layout.align.or(Some('<'));
            if layout.zero && layout.fill.is_none() {
                layout.fill = Some('0');
            }
            Ok(layout.text(&text))
        }
        _ => Err(unknown(machine, value)),
    }
}

fn decimal_layout(layout: &Layout, shown: &str) -> String {
    let negative = shown.starts_with('-');
    let digits = shown.trim_start_matches('-');
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let mut out = String::new();
    for (at, digit) in whole.chars().enumerate() {
        if let Some(mark) = layout.grouping
            && at > 0
            && (whole.len() - at) % 3 == 0
        {
            out.push(mark);
        }
        out.push(digit);
    }
    if !fraction.is_empty() {
        out.push('.');
        out.push_str(fraction);
    }
    let sign = if negative { "-" } else if layout.sign == Some('+') { "+" } else { "" };
    if layout.zero && layout.align.is_none() {
        let missing = layout.width.saturating_sub(sign.len() + out.len());
        return format!("{sign}{}{out}", "0".repeat(missing));
    }
    layout.text(&format!("{sign}{out}"))
}

/// A value inside an f-string.
pub(crate) fn formatted(machine: &mut Machine<'_>, value: &Value, conversion: Option<char>, specification: &str) -> Done<String> {
    match conversion {
        Some('s') => {
            let text = Value::text(ops::text_of(machine, value)?);
            format_value(machine, &text, specification)
        }
        Some(_) => {
            let text = Value::text(ops::repr(machine, value, 0)?);
            format_value(machine, &text, specification)
        }
        None => format_value(machine, value, specification),
    }
}

/// `text.format(…)`.
pub(super) fn format_text(machine: &mut Machine<'_>, text: &str, arguments: &Arguments, map: Option<&Value>, nesting: usize) -> Done<String> {
    let mut out = String::new();
    let mut rest = text;
    let mut next = 0usize;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(rest.get(..at).unwrap_or_default());
        let brace = rest.as_bytes().get(at).copied().unwrap_or(b'{');
        rest = rest.get(at + 1..).unwrap_or_default();
        if rest.as_bytes().first() == Some(&brace) {
            out.push(char::from(brace));
            rest = rest.get(1..).unwrap_or_default();
            continue;
        }
        if brace == b'}' {
            return Err(machine.raise("ValueError", "Single '}' encountered in format string"));
        }
        let mut depth = 0usize;
        let end = rest.bytes().position(|byte| {
            match byte {
                b'{' => depth += 1,
                b'}' if depth == 0 => return true,
                b'}' => depth -= 1,
                _ => {}
            }
            false
        });
        let Some(end) = end else {
            return Err(machine.raise("ValueError", "expected '}' before end of string"));
        };
        let field = rest.get(..end).unwrap_or_default();
        rest = rest.get(end + 1..).unwrap_or_default();
        let (name, specification) = field.split_once(':').unwrap_or((field, ""));
        let (name, conversion) = match name.split_once('!') {
            Some((name, conversion)) => (name, conversion.chars().next()),
            None => (name, None),
        };
        let value = field_value(machine, name, arguments, map, &mut next)?;
        let specification = if specification.contains('{') && nesting < 2 {
            let mut inner = arguments.clone();
            let used = next.min(inner.values.len());
            inner.values.drain(..used);
            next += specification.matches("{}").count();
            format_text(machine, specification, &inner, map, nesting + 1)?
        } else {
            specification.to_owned()
        };
        out.push_str(&formatted(machine, &value, conversion, &specification)?);
        machine.check_text_bytes(out.len())?;
    }
    out.push_str(rest);
    Ok(out)
}

fn field_value(machine: &mut Machine<'_>, name: &str, arguments: &Arguments, map: Option<&Value>, next: &mut usize) -> Done<Value> {
    let end = name.find(['.', '[']).unwrap_or(name.len());
    let (first, mut path) = name.split_at(end);
    let mut value = if let (Some(map), false) = (map, first.is_empty()) {
        ops::get_index(machine, map, &Value::text(first))?
    } else {
        let at = if first.is_empty() {
            *next += 1;
            Some(*next - 1)
        } else {
            first.parse().ok()
        };
        let found = match at {
            Some(at) => arguments.values.get(at).cloned(),
            None => arguments.named(first),
        };
        match (found, at) {
            (Some(value), _) => value,
            (None, Some(at)) => return Err(machine.raise("IndexError", format!("Replacement index {at} out of range for positional args tuple"))),
            (None, None) => return Err(super::raise_with(machine, "KeyError", vec![Value::text(first)])),
        }
    };
    while !path.is_empty() {
        if let Some(after) = path.strip_prefix('.') {
            let end = after.find(['.', '[']).unwrap_or(after.len());
            let (name, rest) = after.split_at(end);
            value = ops::get_attribute(machine, &value, &Rc::from(name))?;
            path = rest;
        } else {
            let inside = path.strip_prefix('[').unwrap_or_default();
            let Some((key, rest)) = inside.split_once(']') else {
                return Err(machine.raise("ValueError", "Missing ']' in format string"));
            };
            let key = key.parse().map_or_else(|_| Value::text(key), Value::Integer);
            value = ops::get_index(machine, &value, &key)?;
            path = rest;
        }
    }
    Ok(value)
}
