//! Perl, for functions written the way PL/Perl's are. An interpreter of its own: Perl's values
//! are places that alias each other, which the machine Python and JavaScript share has no word for.

mod database;
mod functions;
mod parse;
mod run;
mod tree;
mod value;

use crate::counted::Text;
use crate::{Data, Host, Invocation, Limits, Outcome, ScriptError, Shared};
use parse::{SHARED, TRIGGER};
use run::{Given, Interpreter, Run, Stop, Want};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use tree::Program;
use value::{Code, Scalar, Slot, Target, Variable};

const MOST_CACHED_FUNCTIONS: usize = 64;
const MOST_NESTING: usize = 100;

thread_local! {
    static COMPILED: RefCell<Vec<(Rc<str>, Rc<Program>)>> = const { RefCell::new(Vec::new()) };
}

fn compiled(source: &str) -> Result<Rc<Program>, ScriptError> {
    let known = COMPILED.with_borrow_mut(|cache| {
        let at = cache.iter().position(|(known, _)| &**known == source)?;
        let entry = cache.remove(at);
        let program = Rc::clone(&entry.1);
        cache.push(entry);
        Some(program)
    });
    if let Some(program) = known {
        return Ok(program);
    }
    let program = Rc::new(parse::program(source)?);
    COMPILED.with_borrow_mut(|cache| {
        if cache.len() >= MOST_CACHED_FUNCTIONS {
            cache.remove(0);
        }
        cache.push((Rc::from(source), Rc::clone(&program)));
    });
    Ok(program)
}

pub(crate) fn check(source: &str) -> Result<(), ScriptError> {
    compiled(source).map(|_| ())
}

pub(crate) fn run(invocation: &Invocation<'_>, shared: &mut Shared, limits: Limits, host: &mut dyn Host) -> Result<Outcome, ScriptError> {
    let program = compiled(invocation.source)?;
    let mut interpreter = Interpreter::new(&program, limits, host);
    let result = run_in(&mut interpreter, &program, invocation, shared);
    let result = result.map_err(|stop| uncaught(&mut interpreter, stop));
    interpreter.finish();
    result
}

fn uncaught(interpreter: &mut Interpreter<'_>, stop: Stop) -> ScriptError {
    let value = match stop {
        Stop::Fatal(error) => return *error,
        Stop::Die(value) => value,
        Stop::Return | Stop::Leave(..) => Scalar::Undef,
    };
    let text = value.to_text();
    let message = text.trim_end_matches('\n').to_owned();
    match interpreter.raised.take() {
        Some((known, error)) if known == text => ScriptError { message, ..ScriptError::of_host(error, interpreter.line) },
        _ => ScriptError::raised(interpreter.line, message),
    }
}

fn run_in(interpreter: &mut Interpreter<'_>, program: &Program, invocation: &Invocation<'_>, shared: &mut Shared) -> Run<Outcome> {
    let mut entries = BTreeMap::new();
    for (name, data) in &shared.session {
        let value = kept_value(interpreter, program, data)?;
        entries.insert(Text::from(name.as_str()), Slot::new(value));
    }
    interpreter.set_global(SHARED, Variable::Hash(value::Hash::of(entries)));
    let mut arguments = Vec::new();
    for argument in &invocation.arguments {
        arguments.push(Slot::new(value_of(interpreter, &argument.value)?));
    }
    if let Some(trigger) = &invocation.trigger {
        let value = value_of(interpreter, trigger)?;
        if let Scalar::Ref(Target::Hash(hash)) = &value {
            let count = match trigger.get("args") {
                Some(Data::List(arguments)) => arguments.len(),
                _ => 0,
            };
            hash.slot("argc").set(Scalar::count(count));
            if let Some(name) = hash.get("table_name") {
                hash.slot("relname").set(name.get());
            }
        }
        interpreter.set_global(TRIGGER, Variable::Scalar(Slot::new(value)));
    }
    let result = interpreter.run(program, arguments, Want::Scalar)?.scalar();
    let mut outcome = Outcome::default();
    if invocation.trigger.is_some() {
        match result.to_text().as_str() {
            _ if result.is_undef() => {}
            "SKIP" => outcome.skips_row = true,
            "MODIFY" => outcome.new_row = modified_row(interpreter)?,
            _ => return interpreter.die("result of PL/Perl trigger function must be undef, \"SKIP\", or \"MODIFY\""),
        }
    } else if invocation.returns_set {
        match &result {
            Scalar::Ref(Target::Array(array)) => {
                let items: Vec<Slot> = array.items.borrow().clone();
                for item in items {
                    let row = data_of(interpreter, &item.get(), 0, false)?;
                    interpreter.add_row(row)?;
                }
            }
            Scalar::Undef => {}
            _ => {
                return interpreter
                    .die("set-returning PL/Perl function must return reference to array or use return_next");
            }
        }
        outcome.rows = std::mem::take(&mut interpreter.rows);
    } else {
        outcome.value = data_of(interpreter, &result, 0, false)?;
    }
    let kept = match interpreter.globals.get(SHARED as usize) {
        Some(Variable::Hash(hash)) => Rc::clone(hash),
        _ => return Ok(outcome),
    };
    let entries: Vec<(String, Scalar)> = kept.entries.borrow().iter().map(|(name, slot)| (name.to_string(), slot.get())).collect();
    let mut session = Vec::with_capacity(entries.len());
    for (name, value) in entries {
        session.push((name, data_of(interpreter, &value, 0, true)?));
    }
    shared.session = session;
    Ok(outcome)
}

fn modified_row(interpreter: &mut Interpreter<'_>) -> Run<Option<Data>> {
    let trigger = match interpreter.globals.get(TRIGGER as usize) {
        Some(Variable::Scalar(slot)) => slot.get(),
        _ => Scalar::Undef,
    };
    let row = match &trigger {
        Scalar::Ref(Target::Hash(hash)) => hash.get("new").map(|slot| slot.get()).unwrap_or_default(),
        _ => Scalar::Undef,
    };
    match &row {
        Scalar::Ref(Target::Hash(_)) => data_of(interpreter, &row, 0, false).map(Some),
        Scalar::Undef => interpreter.die("$_TD->{new} does not exist"),
        _ => interpreter.die("$_TD->{new} is not a hash reference"),
    }
}

/// A value kept in `%_SHARED`, where a subroutine is kept as its source.
fn kept_value(interpreter: &mut Interpreter<'_>, program: &Program, data: &Data) -> Run<Scalar> {
    let Data::Code(source) = data else {
        return value_of(interpreter, data);
    };
    let known = interpreter.global_names(program);
    let read = match parse::program_with(&format!("sub {source}"), known) {
        Ok(read) => read,
        Err(error) => return Err(Stop::Fatal(Box::new(error))),
    };
    interpreter.add_globals(&read);
    let sub = match read.main.body.statements.first().map(|statement| &statement.kind) {
        Some(tree::StmtKind::Expr(tree::Expr::MakeSub(sub))) => Rc::clone(sub),
        _ => return Ok(Scalar::Undef),
    };
    Ok(Scalar::Ref(Target::Code(Code::new(sub, Vec::new()))))
}

/// A value of the database as Perl sees it: a Boolean is `t` or `f`, bytes are in `\x` form, an
/// array and a row are references.
fn value_of(interpreter: &mut Interpreter<'_>, data: &Data) -> Run<Scalar> {
    interpreter.spend(1)?;
    Ok(match data {
        Data::Null | Data::Code(_) => Scalar::Undef,
        Data::Boolean(value) => Scalar::text(if *value { "t" } else { "f" }),
        Data::Integer(number) => Scalar::Integer(*number),
        Data::Float(number) => Scalar::Number(*number),
        Data::Decimal(text) | Data::Text(text) | Data::Moment(_, text) => Scalar::text(text.as_str()),
        Data::Bytes(bytes) => Scalar::text(functions::hex_bytes(bytes)),
        Data::List(items) => {
            let mut slots = Vec::with_capacity(items.len());
            for item in items {
                slots.push(Slot::new(value_of(interpreter, item)?));
            }
            interpreter.array_reference(slots)
        }
        Data::Map(entries) => {
            let mut slots = BTreeMap::new();
            for (name, item) in entries {
                slots.insert(Text::from(name.as_str()), Slot::new(value_of(interpreter, item)?));
            }
            interpreter.hash_reference(slots)
        }
    })
}

fn data_of(interpreter: &mut Interpreter<'_>, value: &Scalar, depth: usize, keeps_code: bool) -> Run<Data> {
    if depth > MOST_NESTING {
        return interpreter.fatal("a value is nested too deeply to leave the function");
    }
    interpreter.spend(1)?;
    let target = match value {
        Scalar::Undef => return Ok(Data::Null),
        Scalar::Integer(number) => return Ok(Data::Integer(*number)),
        Scalar::Number(number) => return Ok(Data::Float(*number)),
        Scalar::Text(text) => return Ok(Data::Text(text.to_string())),
        Scalar::Ref(target) => target,
    };
    Ok(match target {
        Target::Array(array) => {
            let slots = array.items.borrow().clone();
            let mut items = Vec::with_capacity(slots.len());
            for slot in slots {
                items.push(data_of(interpreter, &slot.get(), depth + 1, keeps_code)?);
            }
            Data::List(items)
        }
        Target::Hash(hash) => {
            let slots: Vec<(String, Slot)> = hash.entries.borrow().iter().map(|(name, slot)| (name.to_string(), slot.clone())).collect();
            let mut entries = Vec::with_capacity(slots.len());
            for (name, slot) in slots {
                entries.push((name, data_of(interpreter, &slot.get(), depth + 1, keeps_code)?));
            }
            Data::Map(entries)
        }
        Target::Scalar(slot) => data_of(interpreter, &slot.get(), depth + 1, keeps_code)?,
        Target::Code(code) if keeps_code => {
            if !code.captured.is_empty() || code.sub.source.is_empty() {
                return interpreter.die("a subroutine kept in %_SHARED can't use variables of the code around it");
            }
            Data::Code(code.sub.source.to_string())
        }
        Target::Code(_) | Target::Pattern(_) => Data::Text(value.to_text()),
    })
}

impl Interpreter<'_> {
    fn add_row(&mut self, row: Data) -> Run<()> {
        self.spend(1)?;
        self.row_bytes = self.row_bytes.saturating_add(size_of_data(&row));
        self.room(self.row_bytes)?;
        self.rows.push(row);
        Ok(())
    }
}

fn size_of_data(data: &Data) -> usize {
    size_of::<Data>()
        + match data {
            Data::Text(text) | Data::Decimal(text) | Data::Moment(_, text) | Data::Code(text) => text.len(),
            Data::Bytes(bytes) => bytes.len(),
            Data::List(items) => items.iter().map(size_of_data).sum(),
            Data::Map(entries) => entries.iter().map(|(name, value)| name.len() + size_of_data(value)).sum(),
            _ => 0,
        }
}

/// The value a subroutine gives where the caller takes one.
fn one(value: Scalar) -> Run<Given> {
    Ok(Given::One(value))
}
