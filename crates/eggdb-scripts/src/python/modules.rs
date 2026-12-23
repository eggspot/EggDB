//! The modules a Python function may import: those written natively, and those written in
//! Python in `prelude.py`.

use super::builtins::{self, needed, needed_integer};
use super::ops::{self, as_float, as_integer, quoted, type_name};
use super::{compiled, condition_class, data_of, exception_class, methods, value_of};
use crate::json::{self, Json};
use crate::machine::tree::Binary;
use crate::machine::{Arguments, Done, Machine, Object, Table, Value};
use crate::pattern::{self, Pattern};
use crate::text::number_text;
use crate::{HostError, Severity, quote_ident, quote_literal};
use std::f64::consts;
use std::rc::Rc;

const PRELUDE: &str = include_str!("prelude.py");
const MOST_NESTING: usize = 100;

/// The native functions, by module.
const NATIVE: &[(&str, &[&str])] = &[
    ("json", &["json.dumps", "json.loads"]),
    (
        "math",
        &[
            "math.acos", "math.acosh", "math.asin", "math.asinh", "math.atan", "math.atan2", "math.atanh", "math.cbrt", "math.ceil",
            "math.comb", "math.copysign", "math.cos", "math.cosh", "math.degrees", "math.dist", "math.exp", "math.expm1", "math.fabs",
            "math.factorial", "math.floor", "math.fmod", "math.fsum", "math.gcd", "math.hypot", "math.isclose", "math.isfinite",
            "math.isinf", "math.isnan", "math.isqrt", "math.lcm", "math.log", "math.log10", "math.log1p", "math.log2", "math.modf",
            "math.perm", "math.pow", "math.prod", "math.radians", "math.sin", "math.sinh", "math.sqrt", "math.tan", "math.tanh",
            "math.trunc",
        ],
    ),
    ("re", &["re.compile", "re.escape", "re.findall", "re.finditer", "re.fullmatch", "re.match", "re.purge", "re.search", "re.split", "re.sub", "re.subn"]),
    (
        "random",
        &[
            "random.choice", "random.choices", "random.gauss", "random.randint", "random.random", "random.randrange", "random.sample",
            "random.seed", "random.shuffle", "random.uniform",
        ],
    ),
    ("time", &["time.monotonic", "time.perf_counter", "time.time", "time.time_ns"]),
    ("copy", &["copy.copy", "copy.deepcopy"]),
    ("base64", &["base64.b64decode", "base64.b64encode", "base64.urlsafe_b64decode", "base64.urlsafe_b64encode"]),
    ("binascii", &["binascii.hexlify", "binascii.unhexlify"]),
];

/// The names only `prelude.py`'s modules see, each after `raw_`.
const PRELUDE_FUNCTIONS: [(&str, &str, &str); 10] = [
    ("hashlib", "digest", "*digest*"),
    ("uuid", "random_bytes", "*random_bytes*"),
    ("plpy", "run_query", "*query*"),
    ("plpy", "query_check", "plpy.check"),
    ("plpy", "report", "*report*"),
    ("plpy", "subtransaction_begin", "plpy.begin"),
    ("plpy", "subtransaction_end", "plpy.end"),
    ("plpy", "quote_literal", "plpy.quote_literal"),
    ("plpy", "quote_nullable", "plpy.quote_nullable"),
    ("plpy", "quote_ident", "plpy.quote_ident"),
];

const NAMES_WITHOUT_MEANING: [&str; 17] = [
    "Any", "Callable", "Dict", "Generator", "Iterable", "Iterator", "List", "Literal", "Mapping", "NamedTuple", "Optional", "Sequence",
    "Set", "Tuple", "Type", "Union", "annotations",
];

fn prelude_source(name: &str) -> Option<&'static str> {
    let mark = format!("# module {name}\n");
    let from = PRELUDE.find(&mark)? + mark.len();
    let rest = PRELUDE.get(from..)?;
    Some(rest.split("\n# module ").next().unwrap_or(rest))
}

/// The module `name`; an exception when EggDB's Python doesn't have it.
pub(crate) fn import(machine: &mut Machine<'_>, name: &Rc<str>) -> Done<Value> {
    let kept = format!("module:{name}");
    if let Some(known) = machine.builtin_objects.get(kept.as_str()) {
        return Ok(Value::Object(*known));
    }
    let mut fields = Table::default();
    let native = NATIVE.iter().find(|(module, _)| **module == **name);
    for function in native.map(|(_, functions)| *functions).unwrap_or_default() {
        fields.set_named(function.rsplit('.').next().unwrap_or(function), Value::Builtin(function));
    }
    let source = prelude_source(name);
    if source.is_none() && native.is_none() && !matches!(&**name, "string" | "decimal" | "typing" | "__future__" | "sys" | "numbers") {
        let message = format!("No module named {}: a database function reaches only the modules EggDB brings", quoted(name));
        return Err(machine.raise("ModuleNotFoundError", message));
    }
    let shown: &'static str = NATIVE.iter().map(|(module, _)| *module).chain(["functools", "itertools", "operator", "statistics", "collections", "hashlib", "uuid", "datetime", "plpy", "string", "decimal", "typing", "sys"])
        .find(|known| **known == **name)
        .unwrap_or("module");
    if let Some(source) = source {
        let code = compiled(source).map_err(|error| crate::machine::Throw::Fatal(Box::new(error)))?;
        let mut raw: Vec<(Rc<str>, Value)> = PRELUDE_FUNCTIONS
            .iter()
            .filter(|(module, ..)| *module == &**name)
            .map(|(_, function, builtin)| (Rc::from(format!("raw_{function}")), Value::Builtin(*builtin)))
            .collect();
        if &**name == "plpy" {
            for class in ["Error", "Fatal", "SPIError"] {
                if let Some(found) = exception_class(machine, &format!("plpy.{class}")) {
                    raw.push((Rc::from(format!("raw_{class}")), Value::Object(found)));
                }
            }
        }
        let before: Vec<(Rc<str>, Option<Value>)> =
            raw.into_iter().map(|(name, value)| (Rc::clone(&name), machine.globals.insert(name, value))).collect();
        let made = machine.run(code, Value::Unset, Arguments::default());
        for (name, value) in before {
            match value {
                Some(value) => machine.globals.insert(name, value),
                None => machine.globals.remove(&name),
            };
        }
        if let Some(Object::Map(table)) = machine.object(&made?) {
            for (_, name, value) in table.iter() {
                fields.set_named(name.as_text().unwrap_or_default(), value.clone());
            }
        }
    }
    constants(machine, name, &mut fields)?;
    let module = machine.heap.add(Object::Module { name: shown, fields });
    machine.builtin_objects.insert(Rc::from(kept), module);
    Ok(Value::Object(module))
}

fn constants(machine: &mut Machine<'_>, name: &str, fields: &mut Table) -> Done<()> {
    let mut set = |name: &str, value: Value| fields.set_named(name, value);
    match name {
        "math" => {
            for (name, value) in [("pi", consts::PI), ("e", consts::E), ("tau", consts::TAU), ("inf", f64::INFINITY), ("nan", f64::NAN)] {
                set(name, Value::Float(value));
            }
        }
        "re" => {
            for (names, value) in [("I IGNORECASE", 2), ("M MULTILINE", 8), ("S DOTALL", 16), ("U UNICODE", 32), ("X VERBOSE", 64), ("A ASCII", 256)] {
                names.split(' ').for_each(|name| set(name, Value::Integer(value)));
            }
            if let Some(class) = exception_class(machine, "re.error") {
                set("error", Value::Object(class));
            }
        }
        "json" => {
            if let Some(class) = exception_class(machine, "json.JSONDecodeError") {
                set("JSONDecodeError", Value::Object(class));
            }
        }
        "string" => {
            let lower = "abcdefghijklmnopqrstuvwxyz";
            let upper = lower.to_uppercase();
            set("ascii_letters", Value::text(format!("{lower}{upper}")));
            set("ascii_lowercase", Value::text(lower));
            set("ascii_uppercase", Value::text(upper));
            set("digits", Value::text("0123456789"));
            set("hexdigits", Value::text("0123456789abcdefABCDEF"));
            set("octdigits", Value::text("01234567"));
            set("punctuation", Value::text("!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~"));
            set("whitespace", Value::text(" \t\n\r\u{b}\u{c}"));
        }
        "decimal" => {
            set("Decimal", Value::Builtin("Decimal"));
            for mode in ["ROUND_UP", "ROUND_DOWN", "ROUND_CEILING", "ROUND_FLOOR", "ROUND_HALF_UP", "ROUND_HALF_DOWN", "ROUND_HALF_EVEN"] {
                set(mode, Value::text(mode));
            }
            for class in ["DecimalException", "InvalidOperation", "DivisionByZero", "Overflow"] {
                if let Some(found) = exception_class(machine, class) {
                    set(class, Value::Object(found));
                }
            }
        }
        "collections" => {
            for name in ["Counter", "defaultdict", "deque"] {
                set(name, Value::Builtin(name));
            }
            set("OrderedDict", Value::Builtin("dict"));
        }
        "typing" | "__future__" | "numbers" => {
            for name in NAMES_WITHOUT_MEANING {
                set(name, Value::Builtin("object"));
            }
            for name in ["Number", "Real", "Integral"] {
                set(name, Value::Builtin(if name == "Integral" { "int" } else { "float" }));
            }
        }
        "sys" => {
            set("maxsize", Value::Integer(i128::from(i64::MAX)));
            set("version", Value::text("3.13 (EggDB)"));
        }
        _ => {}
    }
    Ok(())
}

/// A member a module makes when it is first asked for.
pub(super) fn late_member(machine: &mut Machine<'_>, module: &Value, name: &Rc<str>) -> Done<Option<Value>> {
    let Some(Object::Module { name: shown, .. }) = machine.object(module) else {
        return Ok(None);
    };
    match *shown {
        "plpy" if &**name == "spiexceptions" => {
            let made = machine.heap.add(Object::Module { name: "spiexceptions", fields: Table::default() });
            if let Some(Object::Module { fields, .. }) = machine.object_mut(module) {
                fields.set_named(name, Value::Object(made));
            }
            Ok(Some(Value::Object(made)))
        }
        "spiexceptions" => {
            let mut condition = String::new();
            for letter in name.chars() {
                if letter.is_ascii_uppercase() && !condition.is_empty() {
                    condition.push('_');
                }
                condition.push(letter.to_ascii_lowercase());
            }
            if machine.host.condition_sqlstate(&condition).is_none() {
                return Ok(None);
            }
            Ok(condition_class(machine, &condition).map(Value::Object))
        }
        _ => Ok(None),
    }
}

fn json_value(machine: &mut Machine<'_>, json: Json) -> Done<Value> {
    machine.spend(1)?;
    Ok(match json {
        Json::Null => Value::Null,
        Json::Boolean(value) => Value::Boolean(value),
        Json::Number(text) => match text.parse::<i128>() {
            Ok(number) if !text.contains(['.', 'e', 'E']) => Value::Integer(number),
            _ => Value::Float(text.parse().unwrap_or(f64::NAN)),
        },
        Json::Text(text) => machine.text(text)?,
        Json::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(json_value(machine, item)?);
            }
            machine.list(values)?
        }
        Json::Map(entries) => {
            let mut table = Table::default();
            for (name, value) in entries {
                let value = json_value(machine, value)?;
                table.set_named(&name, value);
            }
            machine.add(Object::Map(table))?
        }
    })
}

struct JsonLayout {
    indent: Option<String>,
    item: String,
    key: String,
    sorts: bool,
    ascii: bool,
    default: Option<Value>,
}

fn write_json(machine: &mut Machine<'_>, value: &Value, layout: &JsonLayout, nesting: usize, out: &mut String) -> Done<()> {
    machine.spend(1)?;
    machine.check_text_bytes(out.len())?;
    if nesting > MOST_NESTING {
        return Err(machine.raise("ValueError", "Circular reference detected"));
    }
    let line = |out: &mut String, depth: usize| {
        if let Some(indent) = &layout.indent {
            out.push('\n');
            out.push_str(&indent.repeat(depth));
        }
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Boolean(value) => out.push_str(if *value { "true" } else { "false" }),
        Value::Integer(number) => out.push_str(&number.to_string()),
        Value::Float(number) if number.is_nan() => out.push_str("NaN"),
        Value::Float(number) if number.is_infinite() => out.push_str(if *number > 0.0 { "Infinity" } else { "-Infinity" }),
        Value::Float(number) => out.push_str(&number_text(*number, true)),
        Value::Text(text) => json::write_string(text, layout.ascii, out),
        _ => {
            let listed = match machine.object(value) {
                Some(Object::List(values) | Object::Tuple(values)) => Some(values.clone()),
                _ => ops::named_tuple(machine, value),
            };
            if let Some(values) = listed {
                if values.is_empty() {
                    out.push_str("[]");
                    return Ok(());
                }
                out.push('[');
                for (at, value) in values.iter().enumerate() {
                    if at > 0 {
                        out.push_str(&layout.item);
                    }
                    line(out, nesting + 1);
                    write_json(machine, value, layout, nesting + 1, out)?;
                }
                line(out, nesting);
                out.push(']');
                return Ok(());
            }
            let Some(Object::Map(table)) = machine.object(value) else {
                if let Some(default) = &layout.default {
                    let given = machine.call(default, Value::Unset, Arguments::of(vec![value.clone()]))?;
                    return write_json(machine, &given, layout, nesting + 1, out);
                }
                let kind = type_name(machine, value);
                let kind = kind.rsplit('.').next().unwrap_or_default().to_owned();
                return Err(machine.raise("TypeError", format!("Object of type {kind} is not JSON serializable")));
            };
            let mut entries: Vec<(Value, Value)> = table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect();
            if entries.is_empty() {
                out.push_str("{}");
                return Ok(());
            }
            let mut named = Vec::with_capacity(entries.len());
            for (key, value) in entries.drain(..) {
                let name = match &key {
                    Value::Text(text) => text.to_string(),
                    Value::Null => "null".to_owned(),
                    Value::Boolean(value) => value.to_string(),
                    Value::Integer(_) | Value::Float(_) => ops::repr(machine, &key, 0)?,
                    _ => {
                        let kind = type_name(machine, &key);
                        return Err(machine.raise("TypeError", format!("keys must be str, int, float, bool or None, not {kind}")));
                    }
                };
                named.push((name, value));
            }
            if layout.sorts {
                named.sort_by(|left, right| left.0.cmp(&right.0));
            }
            out.push('{');
            for (at, (name, value)) in named.iter().enumerate() {
                if at > 0 {
                    out.push_str(&layout.item);
                }
                line(out, nesting + 1);
                json::write_string(name, layout.ascii, out);
                out.push_str(&layout.key);
                write_json(machine, value, layout, nesting + 1, out)?;
            }
            line(out, nesting);
            out.push('}');
        }
    }
    Ok(())
}

fn dumps(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let value = needed(machine, arguments, 0, "dumps")?;
    let flag = |machine: &mut Machine<'_>, name: &str, default: bool| match arguments.named(name) {
        Some(value) => machine.is_true(&value),
        None => Ok(default),
    };
    let indent = match arguments.named("indent") {
        Some(Value::Text(text)) => Some(text.to_string()),
        Some(value) => as_integer(&value).map(|count| " ".repeat(count.clamp(0, 32) as usize)),
        None => None,
    };
    let separators = match arguments.named("separators").filter(|value| !value.is_nullish()) {
        Some(value) => machine.values(&value)?.iter().map(|text| text.as_text().unwrap_or_default().to_owned()).collect(),
        None => vec![if indent.is_some() { "," } else { ", " }.to_owned(), ": ".to_owned()],
    };
    let layout = JsonLayout {
        indent,
        item: separators.first().cloned().unwrap_or_default(),
        key: separators.get(1).cloned().unwrap_or_default(),
        sorts: flag(machine, "sort_keys", false)?,
        ascii: flag(machine, "ensure_ascii", true)?,
        default: arguments.named("default").filter(|value| !value.is_nullish()),
    };
    let mut out = String::new();
    write_json(machine, &value, &layout, 0, &mut out)?;
    machine.text(out)
}

fn next_random(machine: &mut Machine<'_>) -> f64 {
    let Some(state) = machine.random_state.as_mut() else {
        return machine.host.random();
    };
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut mixed = *state;
    mixed = (mixed ^ mixed >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^= mixed >> 31;
    (mixed >> 11) as f64 / (1u64 << 53) as f64
}

fn below(machine: &mut Machine<'_>, count: usize) -> usize {
    ((next_random(machine) * count as f64) as usize).min(count.saturating_sub(1))
}

fn random(machine: &mut Machine<'_>, name: &str, arguments: &Arguments) -> Done<Value> {
    match name {
        "random.random" => Ok(Value::Float(next_random(machine))),
        "random.uniform" => {
            let (low, high) = (needed(machine, arguments, 0, "uniform")?, needed(machine, arguments, 1, "uniform")?);
            let (low, high) = (as_float(&low).unwrap_or(0.0), as_float(&high).unwrap_or(0.0));
            Ok(Value::Float(low + (high - low) * next_random(machine)))
        }
        "random.gauss" => {
            let (mean, spread) = (arguments.get(0, "mu"), arguments.get(1, "sigma"));
            let (mean, spread) = (mean.as_ref().and_then(as_float).unwrap_or(0.0), spread.as_ref().and_then(as_float).unwrap_or(1.0));
            let (first, second) = (1.0 - next_random(machine), next_random(machine));
            Ok(Value::Float(mean + spread * (-2.0 * first.ln()).sqrt() * (consts::TAU * second).cos()))
        }
        "random.randint" | "random.randrange" => {
            let mut bounds = Vec::new();
            for value in &arguments.values {
                bounds.push(needed_integer(machine, value)?);
            }
            let (start, end, step) = match bounds.as_slice() {
                [end] => (0, *end, 1),
                [start, end] => (*start, if name == "random.randint" { end.saturating_add(1) } else { *end }, 1),
                [start, end, step] => (*start, *end, *step),
                _ => return Err(builtins::missing(machine, name)),
            };
            let count = ops::range_length(start, end, step);
            if count <= 0 {
                return Err(machine.raise("ValueError", format!("empty range in randrange({start}, {end})")));
            }
            let at = (next_random(machine) * count as f64) as i128;
            Ok(Value::Integer(start + at.min(count - 1) * step))
        }
        "random.choice" => {
            let value = needed(machine, arguments, 0, "choice")?;
            let count = builtins::length(machine, &value)?;
            if count == 0 {
                return Err(machine.raise("IndexError", "Cannot choose from an empty sequence"));
            }
            let at = below(machine, count);
            ops::get_index(machine, &value, &Value::Integer(at as i128))
        }
        "random.choices" => {
            let value = needed(machine, arguments, 0, "choices")?;
            let values = machine.values(&value)?;
            let weights = match arguments.get(1, "weights").filter(|weights| !weights.is_nullish()) {
                Some(weights) => machine.values(&weights)?.iter().map(|weight| as_float(weight).unwrap_or(0.0)).collect(),
                None => vec![1.0; values.len()],
            };
            let total: f64 = weights.iter().sum();
            let count = arguments.named("k").as_ref().and_then(as_integer).and_then(|count| usize::try_from(count).ok()).unwrap_or(1);
            machine.check_text_bytes(count.saturating_mul(size_of::<Value>()))?;
            let mut chosen = Vec::with_capacity(count);
            for _ in 0..count {
                machine.spend(1 + values.len() as u64 / 8)?;
                let mut left = next_random(machine) * total;
                let at = weights.iter().position(|weight| {
                    left -= weight;
                    left < 0.0
                });
                chosen.extend(values.get(at.unwrap_or(values.len().saturating_sub(1))).cloned());
            }
            machine.list(chosen)
        }
        "random.shuffle" | "random.sample" => {
            let value = needed(machine, arguments, 0, "shuffle")?;
            let mut values = machine.values(&value)?;
            for at in (1..values.len()).rev() {
                let other = below(machine, at + 1);
                values.swap(at, other);
            }
            machine.spend(values.len() as u64)?;
            if name == "random.sample" {
                let count = arguments.get(1, "k").as_ref().and_then(as_integer).and_then(|count| usize::try_from(count).ok()).unwrap_or(0);
                if count > values.len() {
                    return Err(machine.raise("ValueError", "Sample larger than population or is negative"));
                }
                values.truncate(count);
                return machine.list(values);
            }
            if let Some(Object::List(slot)) = machine.object_mut(&value) {
                *slot = values;
            }
            Ok(Value::Null)
        }
        _ => {
            let seed = arguments.values.first().map(|seed| as_integer(seed).map_or_else(|| seed.as_text().unwrap_or_default().to_owned(), |seed| seed.to_string()));
            machine.random_state = seed.map(|seed| seed.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)));
            Ok(Value::Null)
        }
    }
}

fn greatest_divisor(mut left: i128, mut right: i128) -> i128 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left.saturating_abs()
}

fn mathematics(machine: &mut Machine<'_>, name: &str, arguments: &Arguments) -> Done<Value> {
    let function = name.strip_prefix("math.").unwrap_or(name);
    let first = needed(machine, arguments, 0, function)?;
    let whole = |machine: &mut Machine<'_>, number: f64| {
        if number.is_finite() && number.abs() < 1.7e38 {
            Ok(Value::Integer(number as i128))
        } else {
            Err(machine.raise("OverflowError", "cannot convert float infinity to integer"))
        }
    };
    match function {
        "floor" | "ceil" | "trunc" => {
            return match &first {
                Value::Integer(_) => Ok(first.clone()),
                Value::Decimal(number) => {
                    let whole = number.whole();
                    let is_exact = number.compare(crate::decimal::Decimal::from_integer(whole)).is_eq();
                    let step = match function {
                        "floor" if !is_exact && number.coefficient < 0 => -1,
                        "ceil" if !is_exact && number.coefficient > 0 => 1,
                        _ => 0,
                    };
                    Ok(Value::Integer(whole + step))
                }
                value => match as_float(value) {
                    Some(number) => whole(machine, match function {
                        "floor" => number.floor(),
                        "ceil" => number.ceil(),
                        _ => number.trunc(),
                    }),
                    None => Err(not_real(machine, value)),
                },
            };
        }
        "gcd" | "lcm" => {
            let mut result = needed_integer(machine, &first)?.saturating_abs();
            for value in arguments.values.iter().skip(1) {
                let other = needed_integer(machine, value)?;
                let divisor = greatest_divisor(result, other);
                result = if function == "gcd" { divisor } else if divisor == 0 { 0 } else { (result / divisor).saturating_mul(other.saturating_abs()) };
            }
            return Ok(Value::Integer(result));
        }
        "factorial" | "comb" | "perm" => {
            let count = needed_integer(machine, &first)?;
            let chosen = match arguments.values.get(1) {
                Some(chosen) => {
                    let chosen = chosen.clone();
                    needed_integer(machine, &chosen)?
                }
                None => count,
            };
            if count < 0 || chosen < 0 {
                return Err(machine.raise("ValueError", format!("{function}() not defined for negative values")));
            }
            if chosen > count {
                return Ok(Value::Integer(0));
            }
            let steps = if function == "comb" { chosen.min(count - chosen) } else { chosen };
            let mut result = Some(1i128);
            for step in 0..steps {
                machine.spend(1)?;
                result = result.and_then(|result| result.checked_mul(count - step)).map(|result| if function == "comb" { result / (step + 1) } else { result });
                if result.is_none() {
                    break;
                }
            }
            return match result {
                Some(result) => Ok(Value::Integer(result)),
                None => Err(machine.raise("OverflowError", "the integer has more digits than EggDB's Python keeps (38)")),
            };
        }
        "isqrt" => {
            let number = needed_integer(machine, &first)?;
            return if number < 0 { Err(machine.raise("ValueError", "isqrt() argument must be nonnegative")) } else { Ok(Value::Integer(number.isqrt())) };
        }
        "fsum" => {
            let values = machine.values(&first)?;
            let (mut total, mut lost) = (0.0f64, 0.0f64);
            for value in &values {
                let number = as_float(value).unwrap_or(0.0);
                let next = total + number;
                lost += if total.abs() >= number.abs() { (total - next) + number } else { (number - next) + total };
                total = next;
            }
            return Ok(Value::Float(total + lost));
        }
        "prod" => {
            let mut result = arguments.named("start").unwrap_or(Value::Integer(1));
            for value in machine.values(&first)? {
                result = ops::binary(machine, Binary::Multiply, result, value, false)?;
            }
            return Ok(result);
        }
        "hypot" | "dist" => {
            let numbers: Vec<f64> = if function == "hypot" {
                arguments.values.iter().map(|value| as_float(value).unwrap_or(f64::NAN)).collect()
            } else {
                let second = needed(machine, arguments, 1, function)?;
                let (left, right) = (machine.values(&first)?, machine.values(&second)?);
                left.iter().zip(&right).map(|(left, right)| as_float(left).unwrap_or(f64::NAN) - as_float(right).unwrap_or(f64::NAN)).collect()
            };
            return Ok(Value::Float(numbers.into_iter().fold(0.0, f64::hypot)));
        }
        _ => {}
    }
    let Some(number) = as_float(&first) else {
        return Err(not_real(machine, &first));
    };
    let second = arguments.values.get(1).and_then(as_float);
    let result = match function {
        "sqrt" => number.sqrt(),
        "cbrt" => number.cbrt(),
        "fabs" => number.abs(),
        "exp" => number.exp(),
        "expm1" => number.exp_m1(),
        "log" if number <= 0.0 => f64::NAN,
        "log" => match second {
            Some(base) => number.ln() / base.ln(),
            None => number.ln(),
        },
        "log2" | "log10" if number <= 0.0 => f64::NAN,
        "log2" => number.log2(),
        "log10" => number.log10(),
        "log1p" => number.ln_1p(),
        "sin" => number.sin(),
        "cos" => number.cos(),
        "tan" => number.tan(),
        "asin" => number.asin(),
        "acos" => number.acos(),
        "atan" => number.atan(),
        "sinh" => number.sinh(),
        "cosh" => number.cosh(),
        "tanh" => number.tanh(),
        "asinh" => number.asinh(),
        "acosh" => number.acosh(),
        "atanh" => number.atanh(),
        "degrees" => number.to_degrees(),
        "radians" => number.to_radians(),
        "pow" => number.powf(second.unwrap_or(1.0)),
        "atan2" => number.atan2(second.unwrap_or(0.0)),
        "fmod" => number % second.unwrap_or(1.0),
        "copysign" => number.copysign(second.unwrap_or(1.0)),
        "modf" => {
            let parts = vec![Value::Float(number.fract()), Value::Float(number.trunc())];
            return machine.tuple(parts);
        }
        "isnan" => return Ok(Value::Boolean(number.is_nan())),
        "isinf" => return Ok(Value::Boolean(number.is_infinite())),
        "isfinite" => return Ok(Value::Boolean(number.is_finite())),
        _ => {
            let other = second.unwrap_or(0.0);
            let relative = arguments.named("rel_tol").as_ref().and_then(as_float).unwrap_or(1e-9);
            let absolute = arguments.named("abs_tol").as_ref().and_then(as_float).unwrap_or(0.0);
            return Ok(Value::Boolean(number == other || (number - other).abs() <= (relative * number.abs().max(other.abs())).max(absolute)));
        }
    };
    if result.is_nan() && !number.is_nan() && !second.is_some_and(f64::is_nan) {
        return Err(machine.raise("ValueError", "math domain error"));
    }
    if result.is_infinite() && number.is_finite() && second.is_none_or(f64::is_finite) {
        return Err(machine.raise("OverflowError", "math range error"));
    }
    Ok(Value::Float(result))
}

fn not_real(machine: &mut Machine<'_>, value: &Value) -> crate::machine::Throw {
    let kind = type_name(machine, value);
    machine.raise("TypeError", format!("must be real number, not {kind}"))
}

fn expressions(machine: &mut Machine<'_>, function: &str, arguments: &Arguments) -> Done<Value> {
    let first = needed(machine, arguments, 0, function)?;
    if function == "escape" {
        return machine.text(pattern::escaped(first.as_text().unwrap_or_default()));
    }
    let flags_at = match function {
        "compile" => 1,
        "sub" | "subn" => 4,
        "split" => 3,
        _ => 2,
    };
    let flags = arguments.get(flags_at, "flags").as_ref().and_then(as_integer).unwrap_or(0);
    let found = if let Some(Object::Pattern { pattern, .. }) = machine.object(&first) {
        Rc::clone(pattern)
    } else {
        let Some(source) = first.as_text() else {
            return Err(machine.raise("TypeError", "first argument must be string or compiled pattern"));
        };
        match Pattern::new(source, methods::options_of(flags)) {
            Ok(pattern) => Rc::new(pattern),
            Err(message) => return Err(machine.raise("re.error", message)),
        }
    };
    if function == "compile" {
        let source: Rc<str> = Rc::from(first.as_text().unwrap_or_default());
        return machine.add(Object::Pattern { pattern: found, source, flags: Rc::from(""), last: 0 });
    }
    let mut rest = arguments.clone();
    rest.values.remove(0);
    rest.values.truncate(flags_at - 1);
    if !matches!(function, "sub" | "subn" | "split") {
        rest.values.truncate(1);
    }
    methods::pattern_method(machine, &found, function, &rest)
}

fn copied(machine: &mut Machine<'_>, value: &Value, is_deep: bool, nesting: usize) -> Done<Value> {
    if nesting > MOST_NESTING {
        return Err(machine.raise("RecursionError", "maximum recursion depth exceeded"));
    }
    let mut inner = |machine: &mut Machine<'_>, value: &Value| if is_deep { copied(machine, value, true, nesting + 1) } else { Ok(value.clone()) };
    match machine.object(value) {
        Some(Object::List(values)) => {
            let values = values.clone();
            let values = values.iter().map(|value| inner(machine, value)).collect::<Done<Vec<Value>>>()?;
            machine.list(values)
        }
        Some(Object::Tuple(values)) if is_deep => {
            let values = values.clone();
            let values = values.iter().map(|value| inner(machine, value)).collect::<Done<Vec<Value>>>()?;
            machine.tuple(values)
        }
        Some(Object::Map(table)) => {
            let table = table.clone();
            let mut copy = Table { factory: table.factory.clone(), ..Table::default() };
            for (key, shown, value) in table.iter() {
                let value = inner(machine, value)?;
                copy.insert(key.clone(), shown.clone(), value);
            }
            machine.add(Object::Map(copy))
        }
        Some(Object::Set(table)) => {
            let table = table.clone();
            machine.add(Object::Set(table))
        }
        Some(Object::Instance(instance)) => {
            let mut copy = instance.clone();
            let fields = std::mem::take(&mut copy.fields);
            for (key, shown, value) in fields.iter() {
                let value = inner(machine, value)?;
                copy.fields.insert(key.clone(), shown.clone(), value);
            }
            machine.add(Object::Instance(copy))
        }
        _ => Ok(value.clone()),
    }
}

fn bytes_argument(machine: &mut Machine<'_>, arguments: &Arguments, at: usize) -> Done<Vec<u8>> {
    let value = needed(machine, arguments, at, "function")?;
    if let Value::Text(text) = &value {
        return Ok(text.as_bytes().to_vec());
    }
    match machine.object(&value) {
        Some(Object::Bytes(bytes)) => Ok(bytes.clone()),
        _ => {
            let kind = type_name(machine, &value);
            Err(machine.raise("TypeError", format!("a bytes-like object is required, not '{kind}'")))
        }
    }
}

fn answered(machine: &mut Machine<'_>, arguments: &Arguments) -> Done<Value> {
    let sql = needed(machine, arguments, 0, "execute")?;
    let given = needed(machine, arguments, 1, "execute")?;
    let mut data = Vec::new();
    for value in machine.values(&given)? {
        data.push(data_of(machine, &value, 0)?);
    }
    let types = needed(machine, arguments, 2, "execute")?;
    let types: Vec<String> = machine.values(&types)?.iter().map(|name| name.as_text().unwrap_or_default().to_owned()).collect();
    let limit = arguments.values.get(3).and_then(as_integer).and_then(|limit| u64::try_from(limit).ok()).filter(|limit| *limit > 0);
    let answer = machine.query(sql.as_text().unwrap_or_default(), &data, &types, limit)?;
    let names = answer.columns.clone().unwrap_or_default();
    let mut rows = Vec::with_capacity(answer.rows.len());
    for row in &answer.rows {
        let mut table = Table::default();
        for (name, value) in names.iter().zip(row) {
            let value = value_of(machine, value)?;
            table.set_named(name, value);
        }
        rows.push(machine.add(Object::Map(table))?);
        machine.spend(1)?;
    }
    let rows = machine.list(rows)?;
    let columns = match &answer.columns {
        Some(names) => machine.list(names.iter().map(Value::text).collect())?,
        None => Value::Null,
    };
    let types = machine.list(answer.column_types.iter().map(|number| Value::Integer(i128::from(*number))).collect())?;
    machine.tuple(vec![Value::text(answer.command), Value::Integer(i128::from(answer.processed)), columns, types, rows])
}

/// Calls a module's native function.
pub(super) fn call(machine: &mut Machine<'_>, name: &'static str, arguments: Arguments) -> Done<Value> {
    if name.starts_with("math.") {
        return mathematics(machine, name, &arguments);
    }
    if name.starts_with("random.") {
        return random(machine, name, &arguments);
    }
    if let Some(function) = name.strip_prefix("re.") {
        return if function == "purge" { Ok(Value::Null) } else { expressions(machine, function, &arguments) };
    }
    let text = |at: usize| arguments.values.get(at).and_then(Value::as_text).unwrap_or_default().to_owned();
    Ok(match name {
        "json.dumps" => dumps(machine, &arguments)?,
        "json.loads" => {
            let value = needed(machine, &arguments, 0, "loads")?;
            let source = match (&value, machine.object(&value)) {
                (Value::Text(text), _) => text.to_string(),
                (_, Some(Object::Bytes(bytes))) => String::from_utf8_lossy(bytes).into_owned(),
                _ => {
                    let kind = type_name(machine, &value);
                    return Err(machine.raise("TypeError", format!("the JSON object must be str, bytes or bytearray, not {kind}")));
                }
            };
            match json::parse(&source) {
                Ok(json) => json_value(machine, json)?,
                Err((message, at)) => {
                    let before = source.get(..at).unwrap_or(&source);
                    let line = before.matches('\n').count() + 1;
                    let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
                    let place = before.chars().count();
                    return Err(machine.raise("json.JSONDecodeError", format!("{message}: line {line} column {column} (char {place})")));
                }
            }
        }
        "time.time" | "time.monotonic" | "time.perf_counter" => Value::Float(machine.host.now()),
        "time.time_ns" => Value::Integer((machine.host.now() * 1e9) as i128),
        "copy.copy" | "copy.deepcopy" => {
            let value = needed(machine, &arguments, 0, "copy")?;
            copied(machine, &value, name == "copy.deepcopy", 0)?
        }
        "base64.b64encode" | "base64.urlsafe_b64encode" => {
            let bytes = bytes_argument(machine, &arguments, 0)?;
            let mut text = eggdb_crypto::base64_encode(&bytes);
            if name.contains("urlsafe") {
                text = text.replace('+', "-").replace('/', "_");
            }
            machine.add(Object::Bytes(text.into_bytes()))?
        }
        "base64.b64decode" | "base64.urlsafe_b64decode" => {
            let mut bytes = bytes_argument(machine, &arguments, 0)?;
            if name.contains("urlsafe") {
                for byte in &mut bytes {
                    *byte = match byte {
                        b'-' => b'+',
                        b'_' => b'/',
                        other => *other,
                    };
                }
            }
            match eggdb_crypto::base64_decode(&bytes) {
                Ok(bytes) => machine.add(Object::Bytes(bytes))?,
                Err(_) => return Err(machine.raise("ValueError", "Incorrect padding")),
            }
        }
        "binascii.hexlify" => {
            let bytes = bytes_argument(machine, &arguments, 0)?;
            machine.add(Object::Bytes(bytes.iter().flat_map(|byte| format!("{byte:02x}").into_bytes()).collect()))?
        }
        "binascii.unhexlify" => {
            let digits = bytes_argument(machine, &arguments, 0)?;
            let digits = Value::text(String::from_utf8_lossy(&digits));
            methods::call_method(machine, &Value::Builtin("bytes"), &Rc::from("fromhex"), Arguments::of(vec![digits]))?
        }
        "*digest*" => {
            let bytes = bytes_argument(machine, &arguments, 1)?;
            let digest = match text(0).replace('-', "").to_lowercase().as_str() {
                "md5" => eggdb_crypto::md5_checksum(&bytes).to_vec(),
                "sha1" => eggdb_crypto::sha1(&bytes).to_vec(),
                "sha224" => eggdb_crypto::sha224(&bytes).to_vec(),
                "sha256" => eggdb_crypto::sha256(&bytes).to_vec(),
                "sha384" => eggdb_crypto::sha384(&bytes).to_vec(),
                "sha512" => eggdb_crypto::sha512(&bytes).to_vec(),
                other => return Err(machine.raise("ValueError", format!("unsupported hash type {other}"))),
            };
            machine.add(Object::Bytes(digest))?
        }
        "*random_bytes*" => {
            let count = arguments.values.first().and_then(as_integer).and_then(|count| usize::try_from(count).ok()).unwrap_or(0).min(1024);
            let bytes = (0..count).map(|_| (machine.host.random() * 256.0) as u8).collect();
            machine.add(Object::Bytes(bytes))?
        }
        "*query*" => answered(machine, &arguments)?,
        "plpy.check" => {
            let checked = machine.host.check_query(&text(0));
            checked.map_err(|error| machine.host_error(error))?;
            Value::Null
        }
        "plpy.begin" => {
            let begun = machine.host.begin_subtransaction();
            begun.map_err(|error| machine.host_error(error))?;
            Value::Null
        }
        "plpy.end" => {
            let keeps = matches!(arguments.values.first(), Some(Value::Boolean(true)));
            let ended = machine.host.end_subtransaction(keeps);
            ended.map_err(|error| machine.host_error(error))?;
            Value::Null
        }
        "*report*" => {
            let severity = match text(0).as_str() {
                "debug" => Severity::Debug,
                "log" => Severity::Log,
                "info" => Severity::Info,
                "notice" => Severity::Notice,
                _ => Severity::Warning,
            };
            let optional = |at: usize| arguments.values.get(at).and_then(Value::as_text).map(str::to_owned);
            let error = HostError { message: text(1), detail: optional(2), hint: optional(3), sqlstate: optional(4).unwrap_or_default(), is_final: false };
            machine.host.report(severity, &error);
            Value::Null
        }
        "plpy.quote_literal" | "plpy.quote_ident" => {
            let value = needed(machine, &arguments, 0, "quote_literal")?;
            let Some(text) = value.as_text() else {
                let kind = type_name(machine, &value);
                return Err(machine.raise("TypeError", format!("quote_literal() argument 1 must be str, not {kind}")));
            };
            Value::text(if name == "plpy.quote_ident" { quote_ident(text) } else { quote_literal(text) })
        }
        "plpy.quote_nullable" => match needed(machine, &arguments, 0, "quote_nullable")? {
            Value::Text(text) => Value::text(quote_literal(&text)),
            _ => Value::text("NULL"),
        },
        _ => return Err(machine.raise("NameError", format!("name '{name}' is not defined"))),
    })
}
