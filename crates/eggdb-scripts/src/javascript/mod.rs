//! JavaScript on the shared machine, for functions written the way PL/v8's are.

mod builtins;
mod lex;
mod methods;
mod ops;
mod parse;

pub(crate) use builtins::{call_builtin, construct, named as builtin_named};
pub(crate) use methods::call_method;
pub(crate) use ops::{
    binary, delete_index, enumerable_keys, get_attribute, get_index, iterate, key, load_method, next_of, own_keys,
    prototype_of_constructor, set_attribute, set_index, shown, super_method, text_of, type_of, unary,
};

use crate::machine::compile::{Code, compile};
use crate::machine::tree::{Expr, FunctionDef, Parameter, ParameterKind};
use crate::machine::{Arguments, Done, Flavor, Instance, Machine, Object, Ref, Table, Throw, Value};
use crate::{Data, Host, HostError, Invocation, Limits, Outcome, ScriptError, Shared};
use std::cell::RefCell;
use std::rc::Rc;

const MOST_CACHED_FUNCTIONS: usize = 64;
const MOST_NESTING: usize = 100;

/// PL/v8's variables of a trigger function, with their names among the trigger's data.
const TRIGGER_NAMES: [(&str, &str); 12] = [
    ("NEW", "new"),
    ("OLD", "old"),
    ("TG_NAME", "name"),
    ("TG_WHEN", "when"),
    ("TG_LEVEL", "level"),
    ("TG_OP", "event"),
    ("TG_RELID", "relid"),
    ("TG_TABLE_NAME", "table_name"),
    ("TG_TABLE_SCHEMA", "table_schema"),
    ("TG_ARGV", "args"),
    ("TG_EVENT", "event"),
    ("TG_TAG", "tag"),
];

type Compiled = (Rc<str>, Vec<String>, Rc<Code>);

thread_local! {
    static COMPILED: RefCell<Vec<Compiled>> = const { RefCell::new(Vec::new()) };
}

fn compiled(source: &str, names: Vec<String>) -> Result<Rc<Code>, ScriptError> {
    let known = COMPILED.with_borrow_mut(|cache| {
        let at = cache.iter().position(|(known, parameters, _)| &**known == source && *parameters == names)?;
        let entry = cache.remove(at);
        cache.push(entry);
        cache.last().map(|(.., code)| Rc::clone(code))
    });
    if let Some(code) = known {
        return Ok(code);
    }
    let parameters = names
        .iter()
        .map(|name| Parameter { target: Expr::Name(Rc::from(name.as_str())), default: None, kind: ParameterKind::Ordinary })
        .collect();
    let function = FunctionDef {
        name: Rc::from("anonymous"),
        parameters,
        body: parse::body(source)?,
        is_generator: false,
        is_arrow: false,
        decorators: Vec::new(),
        line: 1,
    };
    let code = compile(Flavor::JavaScript, &function)?;
    COMPILED.with_borrow_mut(|cache| {
        if cache.len() >= MOST_CACHED_FUNCTIONS {
            cache.remove(0);
        }
        cache.push((Rc::from(source), names, Rc::clone(&code)));
    });
    Ok(code)
}

pub(crate) fn check(source: &str) -> Result<(), ScriptError> {
    compiled(source, Vec::new()).map(|_| ())
}

pub(crate) fn run(invocation: &Invocation<'_>, shared: &mut Shared, limits: Limits, host: &mut dyn Host) -> Result<Outcome, ScriptError> {
    let mut names: Vec<String> =
        invocation.arguments.iter().enumerate().map(|(at, argument)| argument.name.clone().unwrap_or_else(|| format!("${}", at + 1))).collect();
    if invocation.trigger.is_some() {
        names.extend(TRIGGER_NAMES.iter().map(|(name, _)| (*name).to_owned()));
    }
    let code = compiled(invocation.source, names)?;
    let mut machine = Machine::new(Flavor::JavaScript, limits, host);
    let result = run_in(&mut machine, code, invocation, shared);
    result.map_err(|throw| uncaught(&mut machine, throw))
}

fn run_in(machine: &mut Machine<'_>, code: Rc<Code>, invocation: &Invocation<'_>, shared: &mut Shared) -> Done<Outcome> {
    let plv8 = module(machine, "plv8")?;
    for (name, data) in &shared.session {
        let value = value_of(machine, data)?;
        match name.strip_prefix("plv8.") {
            Some(name) => set_attribute(machine, &plv8, &Rc::from(name), value)?,
            None => drop(machine.globals.insert(Rc::from(name.as_str()), value)),
        }
    }
    let mut arguments = Vec::new();
    for argument in &invocation.arguments {
        let value = value_of(machine, &argument.value)?;
        machine.hold(&value);
        arguments.push(value);
    }
    if let Some(trigger) = &invocation.trigger {
        for (_, name) in TRIGGER_NAMES {
            let value = match trigger.get(name) {
                Some(Data::Null) | None => Value::Undefined,
                Some(data) => value_of(machine, data)?,
            };
            machine.hold(&value);
            arguments.push(value);
        }
    }
    let this = module(machine, "globalThis")?;
    let result = machine.run(code, this, Arguments::of(arguments))?;
    machine.hold(&result);
    let mut outcome = Outcome::default();
    if invocation.trigger.is_some() {
        match &result {
            Value::Undefined | Value::Unset => {}
            Value::Null => outcome.skips_row = true,
            row => outcome.new_row = Some(data_of(machine, row, 0)?),
        }
    } else if invocation.returns_set {
        if !result.is_nullish() {
            let rows = if matches!(machine.object(&result), Some(Object::List(_))) { machine.values(&result)? } else { vec![result.clone()] };
            for row in rows {
                let row = data_of(machine, &row, 0)?;
                machine.add_row(row)?;
            }
        }
        outcome.rows = std::mem::take(&mut machine.rows);
    } else {
        outcome.value = data_of(machine, &result, 0)?;
    }
    keep(machine, &plv8, shared)?;
    Ok(outcome)
}

/// Keeps what the function left on `globalThis` and `plv8` for the session's next calls.
fn keep(machine: &mut Machine<'_>, plv8: &Value, shared: &mut Shared) -> Done<()> {
    let mut kept: Vec<(String, Value)> =
        machine.globals.iter().filter(|(name, _)| !name.starts_with('*')).map(|(name, value)| (name.to_string(), value.clone())).collect();
    if let Some(Object::Module { fields, .. }) = machine.object(plv8) {
        kept.extend(fields.iter().map(|(_, name, value)| (format!("plv8.{}", name.as_text().unwrap_or_default()), value.clone())));
    }
    kept.sort_by(|left, right| left.0.cmp(&right.0));
    shared.session.clear();
    for (name, value) in kept {
        let is_data = match machine.object(&value) {
            None => !matches!(value, Value::Builtin(_) | Value::Method(_)),
            Some(Object::Instance(_) | Object::List(_) | Object::Bytes(_) | Object::Date(_)) => true,
            Some(_) => false,
        };
        if is_data {
            let data = data_of(machine, &value, 0)?;
            shared.session.push((name, data));
        }
    }
    Ok(())
}

/// The global object, or the `plv8` one.
pub(super) fn module(machine: &mut Machine<'_>, name: &'static str) -> Done<Value> {
    if let Some(known) = machine.builtin_objects.get(name) {
        return Ok(Value::Object(*known));
    }
    let made = machine.heap.add(Object::Module { name, fields: Table::default() });
    machine.builtin_objects.insert(Rc::from(name), made);
    Ok(Value::Object(made))
}

pub(crate) fn builtin(machine: &mut Machine<'_>, name: &Rc<str>) -> Option<Value> {
    match &**name {
        "globalThis" | "plv8" => {
            let name = if &**name == "plv8" { "plv8" } else { "globalThis" };
            module(machine, name).ok()
        }
        name => builtin_named(name),
    }
}

/// The object the methods scripts add to a built-in class are kept on.
pub(super) fn prototype(machine: &mut Machine<'_>, class: &'static str) -> Ref {
    let class = match class {
        "WeakMap" => "Map",
        "WeakSet" => "Set",
        class => class,
    };
    let name = format!("{class}.prototype");
    if let Some(known) = machine.builtin_objects.get(name.as_str()) {
        return *known;
    }
    let parent = (class != "Error" && class.ends_with("Error")).then(|| prototype(machine, "Error"));
    let mut fields = Table::default();
    fields.set_named("constructor", Value::Builtin(class));
    if class.ends_with("Error") {
        fields.set_named("name", Value::text(class));
        fields.set_named("message", Value::text(""));
    }
    let made = machine.heap.add(Object::Instance(Instance { parent, fields, is_frozen: false }));
    machine.builtin_objects.insert(Rc::from(name), made);
    made
}

pub(super) fn object_of(machine: &mut Machine<'_>, entries: Vec<(String, Value)>) -> Done<Value> {
    let mut fields = Table::default();
    for (name, value) in entries {
        fields.set_named(&name, value);
    }
    machine.add(Object::Instance(Instance { fields, ..Instance::default() }))
}

pub(crate) fn error(machine: &mut Machine<'_>, kind: &str, message: String) -> Done<Value> {
    let class = builtins::ERRORS.iter().find(|known| **known == kind).copied().unwrap_or("Error");
    let parent = Some(prototype(machine, class));
    let mut fields = Table::default();
    fields.set_named("stack", Value::text(format!("{class}: {message}\n    at line {}", machine.line())));
    fields.set_named("message", machine.text(message)?);
    machine.add(Object::Instance(Instance { parent, fields, is_frozen: false }))
}

/// The error for what the database refused, with PL/v8's `sqlerrcode`, `detail` and `hint`.
pub(crate) fn database_error(machine: &mut Machine<'_>, refused: HostError) -> Done<Value> {
    let value = error(machine, "Error", refused.message)?;
    if let Some(Object::Instance(instance)) = machine.object_mut(&value) {
        instance.fields.set_named("sqlerrcode", Value::text(&refused.sqlstate));
        for (name, text) in [("detail", refused.detail), ("hint", refused.hint)] {
            if let Some(text) = text {
                instance.fields.set_named(name, Value::text(text));
            }
        }
    }
    Ok(value)
}

fn uncaught(machine: &mut Machine<'_>, throw: Throw) -> ScriptError {
    let value = match throw {
        Throw::Fatal(error) => return *error,
        Throw::Value(value) => value,
    };
    let line = machine.thrown_line();
    machine.hold(&value);
    let message = text_of(machine, &value).unwrap_or_else(|_| "an exception was thrown".to_owned());
    let mut error = ScriptError::raised(line, message);
    if let Some(Object::Instance(instance)) = machine.object(&value) {
        let field = |name: &str| instance.fields.named(name).and_then(Value::as_text).map(str::to_owned);
        if let Some(sqlstate) = field("sqlerrcode").or_else(|| field("sqlstate")).or_else(|| field("code")).filter(|state| state.len() == 5) {
            error.message = field("message").unwrap_or(error.message);
            error.sqlstate = sqlstate;
        }
        error.detail = field("detail");
        error.hint = field("hint");
    }
    error
}

/// The host's value as one of JavaScript's.
pub(super) fn value_of(machine: &mut Machine<'_>, data: &Data) -> Done<Value> {
    Ok(match data {
        Data::Null => Value::Null,
        Data::Boolean(value) => Value::Boolean(*value),
        Data::Integer(value) => ops::integer_value(*value),
        Data::Float(value) => Value::Float(*value),
        Data::Decimal(text) => Value::Float(text.parse().unwrap_or(f64::NAN)),
        Data::Text(text) => machine.text(text.as_str())?,
        Data::Code(_) => Value::Undefined,
        Data::Moment(milliseconds, _) => machine.add(Object::Date(*milliseconds))?,
        Data::Bytes(bytes) => machine.add(Object::Bytes(bytes.clone()))?,
        Data::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(value_of(machine, item)?);
            }
            machine.list(values)?
        }
        Data::Map(entries) => {
            let mut fields = Table::default();
            for (name, value) in entries {
                let value = value_of(machine, value)?;
                fields.set_named(name, value);
            }
            let parent = fields.named("*plan*").is_some().then(|| prototype(machine, "PreparedPlan"));
            machine.add(Object::Instance(Instance { parent, fields, is_frozen: false }))?
        }
    })
}

/// A value of JavaScript as one for the host.
pub(super) fn data_of(machine: &mut Machine<'_>, value: &Value, nesting: usize) -> Done<Data> {
    if nesting > MOST_NESTING {
        return Err(machine.raise("TypeError", "Converting circular structure to JSON"));
    }
    machine.spend(1)?;
    let mut value = value.clone();
    if matches!(machine.object(&value), Some(Object::Instance(_)))
        && let Some(convert) = ops::find(machine, &value, "toJSON")?
    {
        value = machine.call(&convert, value.clone(), Arguments::default())?;
    }
    Ok(match &value {
        Value::Undefined | Value::Unset | Value::Null | Value::Method(_) | Value::Builtin(_) => Data::Null,
        Value::Boolean(value) => Data::Boolean(*value),
        Value::Integer(value) => i64::try_from(*value).map_or_else(|_| Data::Decimal(value.to_string()), Data::Integer),
        Value::Float(value) if value.fract() == 0.0 && value.abs() < 9e15 && !(*value == 0.0 && value.is_sign_negative()) => Data::Integer(*value as i64),
        Value::Float(value) => Data::Float(*value),
        Value::Decimal(value) => Data::Decimal(value.text()),
        Value::Text(text) => Data::Text(text.to_string()),
        Value::Object(_) => match machine.object(&value) {
            Some(Object::Bytes(bytes)) => Data::Bytes(bytes.clone()),
            Some(Object::Date(milliseconds)) if milliseconds.is_finite() => {
                let milliseconds = *milliseconds;
                Data::Moment(milliseconds, methods::iso_text(milliseconds))
            }
            Some(Object::Date(_) | Object::Function(_)) => Data::Null,
            Some(Object::List(_) | Object::Tuple(_) | Object::Match { .. }) => {
                let values = machine.values(&value)?;
                Data::List(values.iter().map(|value| data_of(machine, value, nesting + 1)).collect::<Done<_>>()?)
            }
            _ => {
                let is_plan = matches!(machine.object(&value), Some(Object::Instance(instance)) if instance.fields.named("*plan*").is_some());
                let mut names = own_keys(machine, &value);
                if is_plan {
                    names = vec![Value::text("*plan*"), Value::text("*types*")];
                }
                let mut entries = Vec::with_capacity(names.len());
                for name in names {
                    let field = get_index(machine, &value, &name)?;
                    if matches!(field, Value::Undefined) || type_of(machine, &field) == "function" {
                        continue;
                    }
                    entries.push((name.as_text().unwrap_or_default().to_owned(), data_of(machine, &field, nesting + 1)?));
                }
                Data::Map(entries)
            }
        },
    })
}
