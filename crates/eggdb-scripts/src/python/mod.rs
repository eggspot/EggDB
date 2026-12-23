//! Python functions: PL/Python's calling convention, its `plpy` module, and the language's
//! classes and exceptions.

mod builtins;
mod formats;
mod methods;
mod modules;
mod ops;
mod parse;

pub(crate) use builtins::{call_builtin, is_instance};
pub(crate) use formats::formatted;
pub(crate) use methods::call_method;
pub(crate) use modules::import;
pub(crate) use ops::{
    binary, delete_attribute, delete_index, get_attribute, get_index, is_true, iterate, key, load_method, next_of, set_attribute,
    set_index, super_method, text_of, type_name, unary,
};

use crate::decimal::Decimal;
use crate::machine::compile::{Code, compile};
use crate::machine::tree::FunctionDef;
use crate::machine::{Arguments, Class, Done, Flavor, Instance, Machine, Object, Ref, Table, Throw, Value};
use crate::{Data, Host, HostError, Invocation, Limits, Outcome, ScriptError, Shared};
use std::cell::RefCell;
use std::rc::Rc;

const MOST_CACHED_FUNCTIONS: usize = 64;
const MOST_NESTING: usize = 60;
const FUNCTION_NAME: &str = "__plpython_procedure";

/// The built-in types, which are also functions that make their values.
const TYPES: [&str; 20] = [
    "object", "bool", "int", "float", "str", "bytes", "bytearray", "list", "tuple", "dict", "set", "frozenset", "range", "type",
    "slice", "Decimal", "Counter", "defaultdict", "property", "deque",
];

/// The built-in exceptions with the class each extends.
const EXCEPTIONS: [(&str, &str); 48] = [
    ("BaseException", ""),
    ("Exception", "BaseException"),
    ("SystemExit", "BaseException"),
    ("KeyboardInterrupt", "BaseException"),
    ("GeneratorExit", "BaseException"),
    ("ArithmeticError", "Exception"),
    ("ZeroDivisionError", "ArithmeticError"),
    ("OverflowError", "ArithmeticError"),
    ("FloatingPointError", "ArithmeticError"),
    ("DecimalException", "ArithmeticError"),
    ("InvalidOperation", "DecimalException"),
    ("DivisionByZero", "DecimalException"),
    ("Overflow", "DecimalException"),
    ("LookupError", "Exception"),
    ("IndexError", "LookupError"),
    ("KeyError", "LookupError"),
    ("AssertionError", "Exception"),
    ("AttributeError", "Exception"),
    ("BufferError", "Exception"),
    ("EOFError", "Exception"),
    ("ImportError", "Exception"),
    ("ModuleNotFoundError", "ImportError"),
    ("MemoryError", "Exception"),
    ("NameError", "Exception"),
    ("UnboundLocalError", "NameError"),
    ("OSError", "Exception"),
    ("IOError", "OSError"),
    ("FileNotFoundError", "OSError"),
    ("PermissionError", "OSError"),
    ("TimeoutError", "OSError"),
    ("RuntimeError", "Exception"),
    ("RecursionError", "RuntimeError"),
    ("NotImplementedError", "RuntimeError"),
    ("StopIteration", "Exception"),
    ("SyntaxError", "Exception"),
    ("TypeError", "Exception"),
    ("ValueError", "Exception"),
    ("UnicodeError", "ValueError"),
    ("UnicodeDecodeError", "UnicodeError"),
    ("UnicodeEncodeError", "UnicodeError"),
    ("Warning", "Exception"),
    ("UserWarning", "Warning"),
    ("DeprecationWarning", "Warning"),
    ("json.JSONDecodeError", "ValueError"),
    ("re.error", "Exception"),
    ("plpy.Error", "Exception"),
    ("plpy.Fatal", "Exception"),
    ("plpy.SPIError", "plpy.Error"),
];

thread_local! {
    static COMPILED: RefCell<Vec<(Rc<str>, Rc<Code>)>> = const { RefCell::new(Vec::new()) };
}

fn compiled(source: &str) -> Result<Rc<Code>, ScriptError> {
    let known = COMPILED.with_borrow_mut(|cache| {
        let at = cache.iter().position(|(known, _)| &**known == source)?;
        let entry = cache.remove(at);
        cache.push(entry);
        cache.last().map(|(_, code)| Rc::clone(code))
    });
    if let Some(code) = known {
        return Ok(code);
    }
    let (body, is_generator) = parse::body(source)?;
    let function = FunctionDef {
        name: Rc::from(FUNCTION_NAME),
        parameters: Vec::new(),
        body,
        is_generator,
        is_arrow: false,
        decorators: Vec::new(),
        line: 1,
    };
    let code = compile(Flavor::Python, &function)?;
    COMPILED.with_borrow_mut(|cache| {
        if cache.len() >= MOST_CACHED_FUNCTIONS {
            cache.remove(0);
        }
        cache.push((Rc::from(source), Rc::clone(&code)));
    });
    Ok(code)
}

pub(crate) fn check(source: &str) -> Result<(), ScriptError> {
    compiled(source).map(|_| ())
}

pub(crate) fn run(invocation: &Invocation<'_>, shared: &mut Shared, limits: Limits, host: &mut dyn Host) -> Result<Outcome, ScriptError> {
    let code = compiled(invocation.source)?;
    let mut machine = Machine::new(Flavor::Python, limits, host);
    let result = run_in(&mut machine, code, invocation, shared);
    result.map_err(|throw| uncaught(&mut machine, throw))
}

fn run_in(machine: &mut Machine<'_>, code: Rc<Code>, invocation: &Invocation<'_>, shared: &mut Shared) -> Done<Outcome> {
    let mut arguments = Vec::new();
    for argument in &invocation.arguments {
        let value = value_of(machine, &argument.value)?;
        machine.hold(&value);
        if let Some(name) = &argument.name {
            machine.globals.insert(Rc::from(name.as_str()), value.clone());
        }
        arguments.push(value);
    }
    let listed = machine.list(arguments)?;
    machine.globals.insert(Rc::from("args"), listed);
    for (name, kept) in [("SD", &shared.function), ("GD", &shared.session)] {
        let value = value_of(machine, &Data::Map(kept.clone()))?;
        machine.globals.insert(Rc::from(name), value);
    }
    let trigger = match &invocation.trigger {
        Some(trigger) => trigger_data(machine, trigger)?,
        None => Value::Null,
    };
    machine.globals.insert(Rc::from("TD"), trigger.clone());
    let result = machine.run(code, Value::Unset, Arguments::default())?;
    machine.hold(&result);
    let mut outcome = Outcome::default();
    if invocation.returns_set {
        if !matches!(result, Value::Null) {
            let is_text = matches!(result, Value::Text(_));
            if is_text || !can_iterate(machine, &result) {
                return Err(raise_with(machine, "TypeError", vec![Value::text("PL/Python set-returning functions must return an iterable object.")]));
            }
            let iterator = machine.iterate(&result)?;
            while let Some(value) = machine.next(&iterator)? {
                let row = data_of(machine, &value, 0)?;
                machine.add_row(row)?;
                machine.spend(1)?;
            }
        }
        outcome.rows = std::mem::take(&mut machine.rows);
    } else {
        outcome.value = data_of(machine, &result, 0)?;
    }
    if invocation.trigger.is_some() {
        let verdict = match &result {
            Value::Null => "OK".to_owned(),
            Value::Text(text) => text.to_uppercase(),
            _ => return Err(raise_with(machine, "plpy.Error", vec![Value::text("unexpected return value from trigger procedure: expected None or a string")])),
        };
        match verdict.as_str() {
            "OK" => {}
            "SKIP" => outcome.skips_row = true,
            "MODIFY" => {
                let row = get_index(machine, &trigger, &Value::text("new"))?;
                if !matches!(machine.object(&row), Some(Object::Map(_))) {
                    return Err(raise_with(machine, "plpy.Error", vec![Value::text("TD[\"new\"] deleted, cannot modify row")]));
                }
                outcome.new_row = Some(data_of(machine, &row, 0)?);
            }
            _ => {
                let message = "unexpected return value from trigger procedure: expected None, \"OK\", \"SKIP\", or \"MODIFY\"";
                return Err(raise_with(machine, "plpy.Error", vec![Value::text(message)]));
            }
        }
    }
    for (name, kept) in [("SD", &mut shared.function), ("GD", &mut shared.session)] {
        let Some(value) = machine.globals.get(name).cloned() else {
            continue;
        };
        if let Some(Object::Map(table)) = machine.object(&value) {
            let entries: Vec<(Value, Value)> = table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect();
            kept.clear();
            for (key, value) in entries {
                let name = text_of(machine, &key)?;
                if is_plain_data(machine, &value) {
                    kept.push((name, data_of(machine, &value, 0)?));
                }
            }
        }
    }
    Ok(outcome)
}

fn can_iterate(machine: &Machine<'_>, value: &Value) -> bool {
    match machine.object(value) {
        Some(Object::Instance(_)) => ops::special(machine, value, "__iter__").is_some() || ops::special(machine, value, "__next__").is_some(),
        Some(Object::Function(_) | Object::Class(_) | Object::Module { .. }) | None => false,
        Some(_) => true,
    }
}

fn is_plain_data(machine: &Machine<'_>, value: &Value) -> bool {
    match machine.object(value) {
        None => !matches!(value, Value::Builtin(_) | Value::Method(_)),
        Some(Object::Instance(instance)) => instance.fields.named("*plan*").is_some(),
        Some(Object::List(_) | Object::Tuple(_) | Object::Map(_) | Object::Set(_) | Object::Bytes(_)) => true,
        Some(_) => false,
    }
}

fn trigger_data(machine: &mut Machine<'_>, trigger: &Data) -> Done<Value> {
    let mut table = Table::default();
    for name in ["name", "relid", "table_name", "table_schema", "event", "when", "level", "new", "old", "args", "tag"] {
        let value = match trigger.get(name) {
            Some(Data::Null) if name == "args" => Value::Null,
            Some(data) => value_of(machine, data)?,
            None => Value::Null,
        };
        machine.hold(&value);
        table.set_named(name, value);
    }
    machine.add(Object::Map(table))
}

/// The host's value as one of Python's.
pub(super) fn value_of(machine: &mut Machine<'_>, data: &Data) -> Done<Value> {
    Ok(match data {
        Data::Null => Value::Null,
        Data::Boolean(value) => Value::Boolean(*value),
        Data::Integer(value) => Value::Integer(i128::from(*value)),
        Data::Float(value) => Value::Float(*value),
        Data::Decimal(text) => Decimal::parse(text).map_or_else(|| Value::Float(text.parse().unwrap_or(f64::NAN)), Value::Decimal),
        Data::Code(_) => Value::Null,
        Data::Text(text) | Data::Moment(_, text) => machine.text(text.as_str())?,
        Data::Bytes(bytes) => machine.add(Object::Bytes(bytes.clone()))?,
        Data::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(value_of(machine, item)?);
            }
            machine.list(values)?
        }
        Data::Map(entries) => {
            if let [(plan, Data::Text(sql)), (_, types)] = entries.as_slice()
                && plan == "*plan*"
            {
                let module = import(machine, &Rc::from("plpy"))?;
                let types = value_of(machine, types)?;
                return machine.call_named(&module, "restored_plan", vec![Value::text(sql), types]);
            }
            let mut table = Table::default();
            for (name, value) in entries {
                let value = value_of(machine, value)?;
                table.set_named(name, value);
            }
            machine.add(Object::Map(table))?
        }
    })
}

/// A value of Python as one for the host.
pub(super) fn data_of(machine: &mut Machine<'_>, value: &Value, nesting: usize) -> Done<Data> {
    if nesting > MOST_NESTING {
        return Err(machine.raise("ValueError", "the value is nested too deeply"));
    }
    machine.spend(1)?;
    let listed = |machine: &mut Machine<'_>, values: Vec<Value>| -> Done<Data> {
        values.iter().map(|value| data_of(machine, value, nesting + 1)).collect::<Done<Vec<Data>>>().map(Data::List)
    };
    Ok(match value {
        Value::Null | Value::Undefined | Value::Unset => Data::Null,
        Value::Boolean(value) => Data::Boolean(*value),
        Value::Integer(value) => i64::try_from(*value).map_or_else(|_| Data::Decimal(value.to_string()), Data::Integer),
        Value::Float(value) => Data::Float(*value),
        Value::Decimal(value) => Data::Decimal(value.text()),
        Value::Text(text) => Data::Text(text.to_string()),
        Value::Builtin(_) | Value::Method(_) => Data::Text(text_of(machine, value)?),
        Value::Object(_) => match machine.object(value) {
            Some(Object::List(values) | Object::Tuple(values)) => {
                let values = values.clone();
                listed(machine, values)?
            }
            Some(Object::Set(_) | Object::Range { .. } | Object::Generator(_) | Object::Iterator(_)) => {
                let values = machine.values(value)?;
                listed(machine, values)?
            }
            Some(Object::Bytes(bytes)) => Data::Bytes(bytes.clone()),
            Some(Object::Map(table)) => {
                let entries: Vec<(Value, Value)> = table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect();
                let mut map = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    map.push((text_of(machine, &key)?, data_of(machine, &value, nesting + 1)?));
                }
                Data::Map(map)
            }
            Some(Object::Instance(instance)) => {
                if let (Some(sql), Some(types)) = (instance.fields.named("*plan*").cloned(), instance.fields.named("*types*").cloned()) {
                    let types = data_of(machine, &types, nesting + 1)?;
                    return Ok(Data::Map(vec![("*plan*".to_owned(), Data::Text(sql.as_text().unwrap_or_default().to_owned())), ("*types*".to_owned(), types)]));
                }
                let fields: Vec<(Value, Value)> = instance.fields.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect();
                if ops::special(machine, value, "__str__").is_some() || fields.is_empty() {
                    return Ok(Data::Text(text_of(machine, value)?));
                }
                let mut map = Vec::with_capacity(fields.len());
                for (key, value) in fields {
                    map.push((key.as_text().unwrap_or_default().to_owned(), data_of(machine, &value, nesting + 1)?));
                }
                Data::Map(map)
            }
            _ => Data::Text(text_of(machine, value)?),
        },
    })
}

/// What an exception nothing caught tells the host.
fn uncaught(machine: &mut Machine<'_>, throw: Throw) -> ScriptError {
    let value = match throw {
        Throw::Fatal(error) => return *error,
        Throw::Value(value) => value,
    };
    let line = machine.thrown_line();
    machine.hold(&value);
    let kind = type_name(machine, &value);
    let message = text_of(machine, &value).unwrap_or_default();
    let message = if message.is_empty() { kind } else { format!("{kind}: {message}") };
    let mut error = ScriptError::raised(line, message);
    if let Some(Object::Instance(instance)) = machine.object(&value) {
        let field = |name: &str| instance.fields.named(name).and_then(Value::as_text).map(str::to_owned);
        if let Some(sqlstate) = field("sqlstate") {
            error.sqlstate = sqlstate;
        }
        error.detail = field("detail");
        error.hint = field("hint");
    }
    error
}

/// The class of a built-in exception.
pub(super) fn exception_class(machine: &mut Machine<'_>, name: &str) -> Option<Ref> {
    if let Some(known) = machine.builtin_objects.get(name) {
        return Some(*known);
    }
    let parent = match EXCEPTIONS.iter().find(|(known, _)| *known == name) {
        Some((_, "")) => None,
        Some((_, parent)) => Some(exception_class(machine, parent)?),
        None if name.starts_with("spiexceptions.") => Some(exception_class(machine, "plpy.SPIError")?),
        None => return None,
    };
    let shown = name.strip_prefix("json.").or(name.strip_prefix("re.")).unwrap_or(name);
    let class = machine.heap.add(Object::Class(Class { name: Rc::from(shown), parent, fields: Table::default() }));
    machine.builtin_objects.insert(Rc::from(name), class);
    Some(class)
}

/// The class of the exceptions a SQLSTATE's condition raises.
pub(super) fn condition_class(machine: &mut Machine<'_>, condition: &str) -> Option<Ref> {
    let mut name = String::from("spiexceptions.");
    for word in condition.split('_') {
        let mut letters = word.chars();
        name.extend(letters.next().map(|first| first.to_ascii_uppercase()));
        name.push_str(letters.as_str());
    }
    exception_class(machine, &name)
}

pub(super) fn raise_with(machine: &mut Machine<'_>, kind: &str, arguments: Vec<Value>) -> Throw {
    match made_exception(machine, kind, arguments) {
        Ok(value) => Throw::Value(value),
        Err(throw) => throw,
    }
}

fn made_exception(machine: &mut Machine<'_>, kind: &str, arguments: Vec<Value>) -> Done<Value> {
    let parent = exception_class(machine, kind);
    let arguments = machine.tuple(arguments)?;
    let mut fields = Table::default();
    fields.set_named("args", arguments);
    machine.add(Object::Instance(Instance { parent, fields, is_frozen: false }))
}

pub(crate) fn exception(machine: &mut Machine<'_>, kind: &str, message: String) -> Done<Value> {
    let arguments = if message.is_empty() { Vec::new() } else { vec![machine.text(message)?] };
    made_exception(machine, kind, arguments)
}

/// The exception for an error of the database.
pub(crate) fn database_error(machine: &mut Machine<'_>, error: HostError) -> Done<Value> {
    let condition = machine.host.condition_name(&error.sqlstate);
    let class = condition.and_then(|condition| condition_class(machine, &condition));
    let value = exception(machine, "plpy.SPIError", error.message)?;
    if let Some(Object::Instance(instance)) = machine.object_mut(&value) {
        instance.parent = class.or(instance.parent);
        let optional = |text: Option<String>| text.map_or(Value::Null, Value::text);
        instance.fields.set_named("sqlstate", Value::text(error.sqlstate));
        instance.fields.set_named("detail", optional(error.detail));
        instance.fields.set_named("hint", optional(error.hint));
        for name in ["query", "schema_name", "table_name", "column_name", "datatype_name", "constraint_name"] {
            instance.fields.set_named(name, Value::Null);
        }
    }
    Ok(value)
}

/// What `raise value` raises: a class makes its exception first.
pub(crate) fn thrown(machine: &mut Machine<'_>, value: Value) -> Done<Value> {
    let value = match (&value, machine.object(&value)) {
        (Value::Object(at), Some(Object::Class(_))) => instantiate(machine, *at, Arguments::default())?,
        _ => value,
    };
    let is_exception = match machine.object(&value) {
        Some(Object::Instance(instance)) => instance.parent.is_some_and(|parent| is_exception_class(machine, parent)),
        _ => false,
    };
    if is_exception { Ok(value) } else { Err(machine.raise("TypeError", "exceptions must derive from BaseException")) }
}

/// The member `name` of a class or of one it extends, with the class that has it.
pub(super) fn class_chain_get(machine: &Machine<'_>, class: Ref, name: &str) -> Option<(Value, Ref)> {
    let mut at = Some(class);
    for _ in 0..64 {
        let Some(Object::Class(class)) = machine.heap.get(at?) else {
            return None;
        };
        if let Some(value) = class.fields.named(name) {
            return Some((value.clone(), at?));
        }
        at = class.parent;
    }
    None
}

pub(super) fn extends(machine: &Machine<'_>, class: Ref, wanted: Ref) -> bool {
    let mut at = Some(class);
    for _ in 0..64 {
        match at {
            Some(found) if found == wanted => return true,
            Some(found) => at = if let Some(Object::Class(class)) = machine.heap.get(found) { class.parent } else { None },
            None => return false,
        }
    }
    false
}

pub(super) fn is_exception_class(machine: &Machine<'_>, class: Ref) -> bool {
    machine.builtin_objects.get("BaseException").is_some_and(|base| extends(machine, class, *base))
}

pub(super) fn is_exception_of(machine: &mut Machine<'_>, value: &Value, kind: &str) -> bool {
    let parent = match machine.object(value) {
        Some(Object::Instance(instance)) => instance.parent,
        _ => None,
    };
    let class = exception_class(machine, kind);
    parent.zip(class).is_some_and(|(parent, class)| extends(machine, parent, class))
}

/// The value `type(value)` answers.
pub(crate) fn class_of(machine: &Machine<'_>, value: &Value) -> Value {
    if let Some(Object::Instance(instance)) = machine.object(value) {
        return instance.parent.map_or(Value::Builtin("object"), Value::Object);
    }
    let name = type_name(machine, value);
    let name = name.rsplit('.').next().unwrap_or_default();
    Value::Builtin(TYPES.iter().find(|known| **known == name).copied().unwrap_or("object"))
}

/// Calls a class: makes an object and runs its `__init__`.
pub(crate) fn instantiate(machine: &mut Machine<'_>, class: Ref, arguments: Arguments) -> Done<Value> {
    let is_exception = is_exception_class(machine, class);
    let object = machine.add(Object::Instance(Instance { parent: Some(class), ..Instance::default() }))?;
    if is_exception {
        let given = machine.tuple(arguments.values.clone())?;
        if let Some(Object::Instance(instance)) = machine.object_mut(&object) {
            instance.fields.set_named("args", given);
        }
    }
    match class_chain_get(machine, class, "__init__") {
        Some((function, _)) => {
            machine.call(&function, object.clone(), arguments)?;
        }
        None if is_exception => {
            if let Some(Object::Instance(instance)) = machine.object_mut(&object) {
                for (name, value) in arguments.named {
                    instance.fields.set_named(&name, value);
                }
            }
        }
        None if !arguments.values.is_empty() || !arguments.named.is_empty() => {
            let kind = type_name(machine, &object);
            return Err(machine.raise("TypeError", format!("{kind}() takes no arguments")));
        }
        None => {}
    }
    Ok(object)
}

/// A built-in name.
pub(crate) fn builtin(machine: &mut Machine<'_>, name: &Rc<str>) -> Option<Value> {
    if let Some(found) = builtins::named(name) {
        return Some(found);
    }
    if &**name == "plpy" {
        return import(machine, name).ok();
    }
    if name.contains('.') {
        return None;
    }
    exception_class(machine, name).map(Value::Object)
}
