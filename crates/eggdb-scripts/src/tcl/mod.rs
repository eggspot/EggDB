//! Tcl, for functions written the way PL/Tcl's are. An interpreter of its own: every value of Tcl
//! is a text and every command a list of words, so a syntax tree of expressions says nothing.

mod commands;
mod database;
mod parse;
mod run;
mod texts;
mod value;

use crate::counted::Text;
use crate::{Data, Host, Invocation, Limits, Outcome, ScriptError, Shared};
use database::value_of;
use parse::Script;
use run::{Interpreter, Procedure, Run, Stop, TAIL, Variable, fail, or_fail};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use value::Value;

const MOST_CACHED_FUNCTIONS: usize = 64;

/// PL/Tcl's variables of a trigger function, with their names among the trigger's data.
const TRIGGER_NAMES: [(&str, &str); 8] = [
    ("TG_name", "name"),
    ("TG_relid", "relid"),
    ("TG_table_name", "table_name"),
    ("TG_table_schema", "table_schema"),
    ("TG_when", "when"),
    ("TG_level", "level"),
    ("TG_op", "event"),
    ("TG_tag", "tag"),
];

/// What a kept procedure's name starts with among the session's values.
const PROCEDURE_MARK: &str = "\0proc ";

thread_local! {
    static COMPILED: RefCell<Vec<(Rc<str>, Rc<Script>)>> = const { RefCell::new(Vec::new()) };
}

fn compiled(source: &str) -> Result<Rc<Script>, ScriptError> {
    let known = COMPILED.with_borrow_mut(|cache| {
        let at = cache.iter().position(|(known, _)| &**known == source)?;
        let entry = cache.remove(at);
        let script = Rc::clone(&entry.1);
        cache.push(entry);
        Some(script)
    });
    if let Some(script) = known {
        return Ok(script);
    }
    let script = Rc::new(parse::script(source).map_err(|(message, line)| ScriptError::syntax(line, message))?);
    COMPILED.with_borrow_mut(|cache| {
        if cache.len() >= MOST_CACHED_FUNCTIONS {
            cache.remove(0);
        }
        cache.push((Rc::from(source), Rc::clone(&script)));
    });
    Ok(script)
}

pub(crate) fn check(source: &str) -> Result<(), ScriptError> {
    compiled(source).map(|_| ())
}

pub(crate) fn run(invocation: &Invocation<'_>, shared: &mut Shared, limits: Limits, host: &mut dyn Host) -> Result<Outcome, ScriptError> {
    let script = compiled(invocation.source)?;
    let mut interpreter = Interpreter::new(limits, host);
    let result = run_in(&mut interpreter, &script, invocation, shared);
    result.map_err(|stop| match stop {
        Stop::Fatal(error) => *error,
        Stop::Fault(fault) => match interpreter.raised.take() {
            Some((known, error)) if known == fault.message => ScriptError::of_host(error, interpreter.line),
            _ => ScriptError::raised(interpreter.line, fault.message.to_string()),
        },
        _ => ScriptError::raised(interpreter.line, "the function ended outside of its body"),
    })
}

fn array_of(row: &Data) -> Variable {
    let entries = match row {
        Data::Map(entries) => entries.as_slice(),
        _ => &[],
    };
    let present = entries.iter().filter(|(_, value)| !matches!(value, Data::Null));
    Variable::Array(present.map(|(name, value)| (Text::from(name.as_str()), value_of(value))).collect())
}

fn restore(interpreter: &mut Interpreter<'_>, shared: &Shared) -> Run<()> {
    for (name, data) in &shared.session {
        if name.starts_with(PROCEDURE_MARK) {
            interpreter.eval(&value_of(data))?;
            continue;
        }
        let variable = match data {
            Data::Map(_) => array_of(data),
            other => Variable::Scalar(value_of(other)),
        };
        if let Some(frame) = interpreter.frames.first_mut() {
            frame.variables.insert(Text::from(name.as_str()), variable);
        }
    }
    Ok(())
}

fn kept(variable: &Variable) -> Option<Data> {
    match variable {
        Variable::Scalar(value) => Some(Data::Text(value.to_text().to_string())),
        Variable::Array(entries) => {
            Some(Data::Map(entries.iter().map(|(name, value)| (name.to_string(), Data::Text(value.to_text().to_string()))).collect()))
        }
        Variable::Link(..) => None,
    }
}

fn kept_procedure(name: &str, procedure: &Procedure) -> Data {
    let parameters = procedure.parameters.iter().map(|(name, default)| match default {
        Some(default) => Value::list(vec![Value::Text(name.clone()), default.clone()]),
        None => Value::Text(name.clone()),
    });
    let words = vec!["proc".into(), name.into(), Value::list(parameters.collect()), Value::Text(procedure.body.clone())];
    Data::Text(Value::list(words).to_text().to_string())
}

fn run_in(interpreter: &mut Interpreter<'_>, script: &Script, invocation: &Invocation<'_>, shared: &mut Shared) -> Run<Outcome> {
    restore(interpreter, shared)?;
    interpreter.returns_row = invocation.returns_row;
    interpreter.null_arguments = invocation.arguments.iter().map(|argument| matches!(argument.value, Data::Null)).collect();
    let mut variables = BTreeMap::new();
    let kept_values = shared.function.iter().map(|(name, data)| (Text::from(name.as_str()), value_of(data)));
    variables.insert(Text::from("GD"), Variable::Array(kept_values.collect()));
    for (at, argument) in invocation.arguments.iter().enumerate() {
        let variable = match &argument.value {
            row @ Data::Map(_) => array_of(row),
            other => Variable::Scalar(value_of(other)),
        };
        variables.insert(Text::from((at + 1).to_string()), variable);
    }
    if let Some(trigger) = &invocation.trigger {
        for (name, key) in TRIGGER_NAMES {
            if let Some(value) = trigger.get(key) {
                let name = if key == "event" && trigger.get("tag").is_some() { "TG_event" } else { name };
                variables.insert(Text::from(name), Variable::Scalar(value_of(value)));
            }
        }
        if let Some(Data::List(columns)) = trigger.get("columns") {
            let names = std::iter::once(Value::default()).chain(columns.iter().map(value_of));
            variables.insert(Text::from("TG_relatts"), Variable::Scalar(Value::list(names.collect())));
        }
        for (name, key) in [("NEW", "new"), ("OLD", "old")] {
            variables.insert(Text::from(name), array_of(trigger.get(key).unwrap_or(&Data::Null)));
        }
        if let Some(Data::List(arguments)) = trigger.get("args") {
            for (at, argument) in arguments.iter().enumerate() {
                variables.insert(Text::from((at + 1).to_string()), Variable::Scalar(value_of(argument)));
            }
            variables.insert(Text::from("args"), Variable::Scalar(Value::list(arguments.iter().map(value_of).collect())));
        }
    }
    interpreter.frames.push(run::Frame { variables, call: Vec::new(), caller: 0 });
    interpreter.current = 1;
    let result = match interpreter.run_body(script) {
        Err(Stop::Other(TAIL, words)) => {
            let words = or_fail(words.to_list())?.items().to_vec();
            interpreter.call(words)
        }
        Err(stop) => run::returned(stop),
        value => value,
    }?;
    let mut outcome = Outcome::default();
    if let Some(trigger) = &invocation.trigger {
        match &*result.to_text() {
            _ if trigger.get("tag").is_some() => {}
            "OK" => {}
            "SKIP" => outcome.skips_row = true,
            _ => outcome.new_row = Some(changed_row(interpreter, trigger, &result)?),
        }
    } else if invocation.returns_set {
        outcome.rows = std::mem::take(&mut interpreter.rows);
    } else if !interpreter.returns_null {
        outcome.value = interpreter.data_of(&result, invocation.returns_row)?;
    }
    let frame = interpreter.frames.get(1);
    shared.function = match frame.and_then(|frame| frame.variables.get("GD")).and_then(kept) {
        Some(Data::Map(entries)) => entries,
        _ => Vec::new(),
    };
    let globals = interpreter.frames.first().map(|frame| &frame.variables).into_iter().flatten();
    let globals = globals.filter(|(name, _)| !matches!(&***name, "errorInfo" | "errorCode"));
    let globals = globals.filter_map(|(name, variable)| Some((name.to_string(), kept(variable)?)));
    let procedures = interpreter.procedures.iter().map(|(name, procedure)| (format!("{PROCEDURE_MARK}{}", &**name), kept_procedure(name, procedure)));
    shared.session = globals.chain(procedures).collect();
    Ok(outcome)
}

/// The row a trigger function's list of names and values stands for. A column it leaves out is
/// NULL.
fn changed_row(interpreter: &Interpreter<'_>, trigger: &Data, result: &Value) -> Run<Data> {
    let Data::Map(given) = interpreter.data_of(result, true)? else { return Ok(Data::Null) };
    let Some(Data::Map(columns)) = trigger.get("new").or_else(|| trigger.get("old")) else { return Ok(Data::Null) };
    let mut row: Vec<(String, Data)> = columns.iter().map(|(name, _)| (name.clone(), Data::Null)).collect();
    for (name, value) in given {
        if name == ".tupno" {
            continue;
        }
        match row.iter_mut().find(|(known, _)| *known == name) {
            Some(column) => column.1 = value,
            None => return fail(format!("column name/value list contains nonexistent column name \"{name}\"")),
        }
    }
    Ok(Data::Map(row))
}
