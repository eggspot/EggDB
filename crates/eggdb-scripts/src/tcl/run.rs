//! Runs Tcl: variables, calls, control flow and expressions.

use super::parse::{Command, Node, Operator, Part, Script, Word, expression, script};
use super::value::{Dict, List, Value, with_items};
use crate::counted::{Text, live_bytes};
use crate::pattern::Pattern;
use crate::{Data, Host, HostError, Limits, ScriptError};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;

const STEPS_BETWEEN_CHECKS: u64 = 1024;
const MOST_CALL_DEPTH: usize = 200;
const MOST_CACHED: usize = 512;

/// A failure of a command, with what `errorCode` gets.
#[derive(Debug, Clone)]
pub(super) struct Fault {
    pub(super) message: Text,
    pub(super) code: Value,
    pub(super) info: Option<Text>,
}

/// What ends the command that is running.
#[derive(Debug)]
pub(super) enum Stop {
    Fault(Fault),
    /// `return`, with the code it leaves its caller and how many levels up.
    Return { value: Value, code: i64, level: usize, error_code: Option<Value>, info: Option<Text> },
    Break,
    Continue,
    /// `return -code <n>` with a number of the script's own.
    Other(i64, Value),
    /// What no `catch` catches.
    Fatal(Box<ScriptError>),
}

pub(super) type Run<T> = Result<T, Stop>;

#[derive(Debug, Clone)]
pub(super) enum Variable {
    Scalar(Value),
    Array(BTreeMap<Text, Value>),
    /// A variable of another call, or one element of an array there.
    Link(usize, Text, Option<Text>),
}

pub(super) struct Frame {
    pub(super) variables: BTreeMap<Text, Variable>,
    pub(super) call: Vec<Value>,
    /// The call `uplevel` came from, so that `info level` tells where a script runs.
    pub(super) caller: usize,
}

#[derive(Debug, Clone)]
pub(super) struct Procedure {
    pub(super) parameters: Rc<Vec<(Text, Option<Value>)>>,
    pub(super) body: Text,
}

pub(super) struct Interpreter<'h> {
    pub(super) frames: Vec<Frame>,
    /// The frame commands work in.
    pub(super) current: usize,
    pub(super) procedures: BTreeMap<Text, Procedure>,
    pub(super) host: &'h mut dyn Host,
    limits: Limits,
    steps: u64,
    bytes_before: usize,
    pub(super) line: u32,
    depth: usize,
    scripts: BTreeMap<Text, Rc<Script>>,
    expressions: BTreeMap<Text, Rc<Node>>,
    patterns: Vec<(Text, String, Rc<Pattern>)>,
    pub(super) raised: Option<(Text, HostError)>,
    pub(super) rows: Vec<Data>,
    pub(super) row_bytes: usize,
    pub(super) returns_row: bool,
    pub(super) plans: BTreeMap<Text, (String, Vec<String>)>,
    pub(super) made_names: u64,
    pub(super) seed: Option<u64>,
    /// Which arguments are NULL, for `argisnull`.
    pub(super) null_arguments: Vec<bool>,
    pub(super) returns_null: bool,
}

pub(super) fn done() -> Run<Value> {
    Ok(Value::default())
}

pub(super) fn fail<T>(message: impl Into<Text>) -> Run<T> {
    Err(Stop::Fault(Fault { message: message.into(), code: Value::from("NONE"), info: None }))
}

/// A message as a failure of the command.
pub(super) fn or_fail<T>(result: Result<T, String>) -> Run<T> {
    result.or_else(fail)
}

pub(super) fn usage<T>(shown: &str) -> Run<T> {
    fail(format!("wrong # args: should be \"{shown}\""))
}

/// `name(index)` as an array's name and the index.
pub(super) fn split_name(name: &str) -> (Text, Option<Text>) {
    match name.strip_suffix(')').and_then(|name| name.split_once('(')) {
        Some((array, index)) => (Text::from(array), Some(Text::from(index))),
        None => (Text::from(name), None),
    }
}

/// A name without the global namespace's `::`.
pub(super) fn plain(name: &str) -> &str {
    name.trim_start_matches(':')
}

impl<'h> Interpreter<'h> {
    pub(super) fn new(limits: Limits, host: &'h mut dyn Host) -> Self {
        Self {
            frames: vec![Frame { variables: BTreeMap::new(), call: Vec::new(), caller: 0 }],
            current: 0,
            procedures: BTreeMap::new(),
            host,
            limits,
            steps: 0,
            bytes_before: live_bytes(),
            line: 1,
            depth: 0,
            scripts: BTreeMap::new(),
            expressions: BTreeMap::new(),
            patterns: Vec::new(),
            raised: None,
            rows: Vec::new(),
            row_bytes: 0,
            returns_row: false,
            plans: BTreeMap::new(),
            made_names: 0,
            seed: None,
            null_arguments: Vec::new(),
            returns_null: false,
        }
    }

    pub(super) fn fatal<T>(&self, message: &str) -> Run<T> {
        Err(Stop::Fatal(Box::new(ScriptError::limit(self.line, message))))
    }

    /// An error of the database, which `catch` can take unless the statement must end.
    /// `errorCode` gets its parts.
    pub(super) fn host_fault<T>(&mut self, error: HostError) -> Run<T> {
        if error.is_final {
            return Err(Stop::Fatal(Box::new(ScriptError::of_host(error, self.line))));
        }
        let mut code: Vec<Value> = vec!["POSTGRES".into(), "18".into(), "SQLSTATE".into(), error.sqlstate.as_str().into()];
        if let Some(condition) = self.host.condition_name(&error.sqlstate) {
            code.extend(["condition".into(), condition.as_str().into()]);
        }
        code.extend(["message".into(), error.message.as_str().into()]);
        for (name, text) in [("detail", &error.detail), ("hint", &error.hint)] {
            if let Some(text) = text {
                code.extend([name.into(), text.as_str().into()]);
            }
        }
        let message = Text::from(error.message.as_str());
        self.raised = Some((message.clone(), error));
        Err(Stop::Fault(Fault { message, code: Value::list(code), info: None }))
    }

    pub(super) fn spend(&mut self, steps: u64) -> Run<()> {
        let before = self.steps / STEPS_BETWEEN_CHECKS;
        self.steps = self.steps.saturating_add(steps);
        if self.steps > self.limits.steps {
            return self.fatal("the function ran for more steps than a function may take");
        }
        self.room(0)?;
        if self.steps / STEPS_BETWEEN_CHECKS != before {
            if let Err(error) = self.host.interrupted() {
                return Err(Stop::Fatal(Box::new(ScriptError::of_host(error, self.line))));
            }
        }
        Ok(())
    }

    /// Checks that `more` bytes still fit.
    pub(super) fn room(&self, more: usize) -> Run<()> {
        if live_bytes().saturating_sub(self.bytes_before).saturating_add(more) > self.limits.bytes {
            return self.fatal("the function needs more memory than a function may use");
        }
        Ok(())
    }

    /// Runs the matcher with the steps the function has left.
    pub(super) fn matched<T>(&mut self, run: impl FnOnce(&mut u64) -> Result<T, String>) -> Run<T> {
        let mut left = self.limits.steps.saturating_sub(self.steps);
        let before = left;
        let result = run(&mut left);
        self.spend((before - left) / 4 + 1)?;
        match result {
            Ok(result) => Ok(result),
            Err(message) => self.fatal(&message),
        }
    }

    pub(super) fn pattern(&mut self, text: &Text, flags: &str) -> Run<Rc<Pattern>> {
        if let Some((.., pattern)) = self.patterns.iter().find(|(known, known_flags, _)| known == text && known_flags == flags) {
            return Ok(Rc::clone(pattern));
        }
        let options = crate::pattern::Options {
            ignore_case: flags.contains('i'),
            multiline: flags.contains('m'),
            dot_all: !flags.contains('l'),
            extended: flags.contains('x'),
        };
        let pattern = match Pattern::new(text, options) {
            Ok(pattern) => Rc::new(pattern),
            Err(message) => return fail(format!("couldn't compile regular expression pattern: {message}")),
        };
        if self.patterns.len() >= 64 {
            self.patterns.remove(0);
        }
        self.patterns.push((text.clone(), flags.to_owned(), Rc::clone(&pattern)));
        Ok(pattern)
    }
}

impl Interpreter<'_> {
    /// Follows links to the frame, the name and the element a variable stands for.
    fn target(&self, name: &str, index: Option<&Text>) -> (usize, Text, Option<Text>) {
        let mut frame = if name.starts_with("::") { 0 } else { self.current };
        let mut name = Text::from(plain(name));
        let mut index = index.cloned();
        for _ in 0..MOST_CALL_DEPTH {
            match self.frames.get(frame).and_then(|frame| frame.variables.get(&*name)) {
                Some(Variable::Link(there, linked, element)) => {
                    frame = *there;
                    name = linked.clone();
                    index = element.clone().or(index);
                }
                _ => break,
            }
        }
        (frame, name, index)
    }

    pub(super) fn lookup(&self, name: &str) -> Option<&Variable> {
        let (frame, name, index) = self.target(name, None);
        if index.is_some() {
            return None;
        }
        self.frames.get(frame)?.variables.get(&*name)
    }

    pub(super) fn known(&self, name: &str, index: Option<&Text>) -> Option<Value> {
        let (frame, name, index) = self.target(name, index);
        match (self.frames.get(frame)?.variables.get(&*name)?, index) {
            (Variable::Scalar(value), None) => Some(value.clone()),
            (Variable::Array(entries), Some(index)) => entries.get(&*index).cloned(),
            _ => None,
        }
    }

    pub(super) fn read(&self, name: &str, index: Option<&Text>) -> Run<Value> {
        if let Some(value) = self.known(name, index) {
            return Ok(value);
        }
        let shown = match index {
            Some(index) => format!("{name}({})", &**index),
            None => name.to_owned(),
        };
        fail(match (self.lookup(name), index) {
            (Some(Variable::Array(_)), None) => format!("can't read \"{shown}\": variable is array"),
            (Some(Variable::Array(_)), Some(_)) => format!("can't read \"{shown}\": no such element in array"),
            (Some(_), Some(_)) => format!("can't read \"{shown}\": variable isn't array"),
            _ => format!("can't read \"{shown}\": no such variable"),
        })
    }

    pub(super) fn read_named(&self, name: &str) -> Run<Value> {
        let (name, index) = split_name(name);
        self.read(&name, index.as_ref())
    }

    pub(super) fn known_named(&self, name: &str) -> Option<Value> {
        let (name, index) = split_name(name);
        self.known(&name, index.as_ref())
    }

    pub(super) fn write(&mut self, name: &str, value: Value) -> Run<Value> {
        let (array, index) = split_name(name);
        self.write_at(&array, index.as_ref(), value)
    }

    pub(super) fn write_at(&mut self, name: &str, index: Option<&Text>, value: Value) -> Run<Value> {
        let shown = name;
        let (frame, name, index) = self.target(name, index);
        let Some(frame) = self.frames.get_mut(frame) else { return done() };
        match (frame.variables.get_mut(&*name), index) {
            (Some(Variable::Array(_)), None) => fail(format!("can't set \"{shown}\": variable is array")),
            (Some(Variable::Array(entries)), Some(index)) => {
                entries.insert(index, value.clone());
                Ok(value)
            }
            (Some(Variable::Scalar(_)), Some(index)) => fail(format!("can't set \"{shown}({})\": variable isn't array", &*index)),
            (Some(variable), None) => {
                *variable = Variable::Scalar(value.clone());
                Ok(value)
            }
            (Some(Variable::Link(..)), Some(_)) => fail(format!("can't set \"{shown}\": too many levels of links")),
            (None, None) => {
                frame.variables.insert(name, Variable::Scalar(value.clone()));
                Ok(value)
            }
            (None, Some(index)) => {
                frame.variables.insert(name, Variable::Array(BTreeMap::from([(index, value.clone())])));
                Ok(value)
            }
        }
    }

    /// Takes a variable's value out, so that it can be changed in place and written back.
    pub(super) fn take(&mut self, name: &str) -> Option<Value> {
        let (array, index) = split_name(name);
        let (frame, name, index) = self.target(&array, index.as_ref());
        match (self.frames.get_mut(frame)?.variables.get_mut(&*name)?, index) {
            (Variable::Scalar(value), None) => Some(std::mem::take(value)),
            (Variable::Array(entries), Some(index)) => entries.get_mut(&*index).map(std::mem::take),
            _ => None,
        }
    }

    pub(super) fn unset(&mut self, name: &str) -> bool {
        let (array, index) = split_name(name);
        let (frame, name, index) = self.target(&array, index.as_ref());
        let Some(frame) = self.frames.get_mut(frame) else { return false };
        match index {
            None => frame.variables.remove(&*name).is_some(),
            Some(index) => match frame.variables.get_mut(&*name) {
                Some(Variable::Array(entries)) => entries.remove(&*index).is_some(),
                _ => false,
            },
        }
    }

    /// The array `name` stands for, made when it is missing.
    pub(super) fn array_mut(&mut self, name: &str) -> Run<&mut BTreeMap<Text, Value>> {
        let shown = name.to_owned();
        let (frame, name, index) = self.target(name, None);
        if index.is_some() {
            return fail(format!("can't set \"{shown}\": variable isn't array"));
        }
        let Some(frame) = self.frames.get_mut(frame) else { return fail("bad level") };
        match frame.variables.entry(name).or_insert_with(|| Variable::Array(BTreeMap::new())) {
            Variable::Array(entries) => Ok(entries),
            _ => fail(format!("can't array set \"{shown}\": variable isn't array")),
        }
    }

    pub(super) fn link(&mut self, frame: usize, name: &str, here: &str) -> Run<()> {
        let outer = std::mem::replace(&mut self.current, frame);
        let (array, index) = split_name(name);
        let (there, linked, element) = self.target(&array, index.as_ref());
        self.current = outer;
        if there == self.current && &*linked == plain(here) {
            return fail("can't upvar from variable to itself");
        }
        let Some(frame) = self.frames.get_mut(self.current) else { return Ok(()) };
        if matches!(frame.variables.get(here), Some(Variable::Scalar(_) | Variable::Array(_))) {
            return fail(format!("variable \"{here}\" already exists"));
        }
        frame.variables.insert(Text::from(here), Variable::Link(there, linked, element));
        Ok(())
    }
}

impl Interpreter<'_> {
    pub(super) fn parsed(&mut self, text: &Text) -> Run<Rc<Script>> {
        if let Some(known) = self.scripts.get(&**text) {
            return Ok(Rc::clone(known));
        }
        self.spend(text.len() as u64 / 8)?;
        let parsed = match script(text) {
            Ok(parsed) => Rc::new(parsed),
            Err((message, _)) => return fail(message),
        };
        if self.scripts.len() >= MOST_CACHED {
            self.scripts.clear();
        }
        self.scripts.insert(text.clone(), Rc::clone(&parsed));
        Ok(parsed)
    }

    /// Runs a value as a script.
    pub(super) fn eval(&mut self, text: &Value) -> Run<Value> {
        let script = self.parsed(&text.to_text())?;
        self.run(&script)
    }

    /// Runs the function's own body, whose lines are the ones errors name.
    pub(super) fn run_body(&mut self, script: &Script) -> Run<Value> {
        let mut result = Value::default();
        for command in &script.commands {
            self.line = command.line;
            result = self.command(command)?;
        }
        Ok(result)
    }

    pub(super) fn run(&mut self, script: &Script) -> Run<Value> {
        self.depth += 1;
        if self.depth > MOST_CALL_DEPTH * 4 {
            self.depth -= 1;
            return self.fatal("the function calls itself too deeply");
        }
        if let Err(error) = self.host.check_stack() {
            self.depth -= 1;
            return Err(Stop::Fatal(Box::new(ScriptError::of_host(error, self.line))));
        }
        let mut result = Ok(Value::default());
        for command in &script.commands {
            result = self.command(command);
            if result.is_err() {
                break;
            }
        }
        self.depth -= 1;
        result
    }

    fn command(&mut self, command: &Command) -> Run<Value> {
        self.spend(1)?;
        let mut words = Vec::with_capacity(command.words.len());
        for word in &command.words {
            match word {
                Word::Fixed(value) => words.push(value.clone()),
                Word::Parts(parts) => words.push(self.joined(parts)?),
                Word::Spread(word) => {
                    let value = match &**word {
                        Word::Fixed(value) => value.clone(),
                        Word::Parts(parts) => self.joined(parts)?,
                        Word::Spread(_) => return fail("extra characters after {*}"),
                    };
                    words.extend(or_fail(value.to_list())?.items().iter().cloned());
                }
            }
        }
        self.call(words)
    }

    pub(super) fn joined(&mut self, parts: &[Part]) -> Run<Value> {
        if let [part] = parts {
            return self.part(part);
        }
        let mut text = String::new();
        for part in parts {
            if let Part::Text(written) = part {
                text.push_str(written);
                continue;
            }
            let value = self.part(part)?.to_text();
            self.room(text.len() + value.len())?;
            text.push_str(&value);
        }
        Ok(Value::text(text))
    }

    fn part(&mut self, part: &Part) -> Run<Value> {
        match part {
            Part::Text(text) => Ok(Value::Text(text.clone())),
            Part::Variable(name, None) => self.read(name, None),
            Part::Variable(name, Some(index)) => {
                let index = self.joined(index)?.to_text();
                self.read(name, Some(&index))
            }
            Part::Command(script) => self.run(script),
        }
    }

    /// Runs one command, given as its words.
    pub(super) fn call(&mut self, mut words: Vec<Value>) -> Run<Value> {
        loop {
            let Some(first) = words.first() else { return done() };
            let written = first.to_text();
            let name = Text::from(plain(&written));
            let Some(procedure) = self.procedures.get(&*name).cloned() else {
                return self.builtin(&name, &words);
            };
            match self.call_procedure(&name, &procedure, words)? {
                Called::Value(value) => return Ok(value),
                Called::Tail(next) => words = next,
            }
        }
    }

    pub(super) fn call_procedure(&mut self, name: &str, procedure: &Procedure, words: Vec<Value>) -> Run<Called> {
        if self.frames.len() > MOST_CALL_DEPTH {
            return self.fatal("the function calls itself too deeply");
        }
        let mut variables = BTreeMap::new();
        let mut given = words.iter().skip(1);
        let last = procedure.parameters.len().saturating_sub(1);
        let wrong = |name: &str| {
            let mut shown = name.to_owned();
            for (at, (parameter, default)) in procedure.parameters.iter().enumerate() {
                shown.push(' ');
                shown.push_str(&match default {
                    _ if at == last && &**parameter == "args" => "?arg ...?".to_owned(),
                    Some(_) => format!("?{}?", &**parameter),
                    None => parameter.to_string(),
                });
            }
            usage(&shown)
        };
        for (at, (parameter, default)) in procedure.parameters.iter().enumerate() {
            let value = if at == last && &**parameter == "args" {
                Value::list(given.by_ref().cloned().collect())
            } else {
                match given.next().or(default.as_ref()) {
                    Some(value) => value.clone(),
                    None => return wrong(name),
                }
            };
            variables.insert(parameter.clone(), Variable::Scalar(value));
        }
        if given.next().is_some() {
            return wrong(name);
        }
        let body = self.parsed(&procedure.body)?;
        let caller = self.current;
        self.frames.push(Frame { variables, call: words, caller });
        self.current = self.frames.len() - 1;
        let result = self.run(&body);
        self.frames.truncate(self.current);
        self.current = caller;
        match result {
            Ok(value) => Ok(Called::Value(value)),
            Err(Stop::Other(TAIL, next)) => Ok(Called::Tail(or_fail(next.to_list())?.items().to_vec())),
            Err(stop) => returned(stop).map(Called::Value),
        }
    }
}

/// How `tailcall` leaves a procedure.
pub(super) const TAIL: i64 = i64::MIN;

pub(super) enum Called {
    Value(Value),
    Tail(Vec<Value>),
}

/// What a procedure's caller sees of what ended it.
pub(super) fn returned(stop: Stop) -> Run<Value> {
    match stop {
        Stop::Return { value, code, level, error_code, info } if level <= 1 => match code {
            0 => Ok(value),
            1 => Err(Stop::Fault(Fault { message: value.to_text(), code: error_code.unwrap_or_else(|| "NONE".into()), info })),
            2 => Err(Stop::Return { value, code: 0, level: 1, error_code: None, info: None }),
            3 => Err(Stop::Break),
            4 => Err(Stop::Continue),
            other => Err(Stop::Other(other, value)),
        },
        Stop::Return { value, code, level, error_code, info } => Err(Stop::Return { value, code, level: level - 1, error_code, info }),
        Stop::Break => fail("invoked \"break\" outside of a loop"),
        Stop::Continue => fail("invoked \"continue\" outside of a loop"),
        other => Err(other),
    }
}

impl Interpreter<'_> {
    pub(super) fn expression(&mut self, text: &Value) -> Run<Value> {
        if let Value::Integer(_) | Value::Number(_) = text {
            return Ok(text.clone());
        }
        let text = text.to_text();
        let node = match self.expressions.get(&*text) {
            Some(known) => Rc::clone(known),
            None => {
                self.spend(text.len() as u64 / 8)?;
                let node = match expression(&text) {
                    Ok(node) => Rc::new(node),
                    Err((message, _)) => return fail(message),
                };
                if self.expressions.len() >= MOST_CACHED {
                    self.expressions.clear();
                }
                self.expressions.insert(text, Rc::clone(&node));
                node
            }
        };
        self.node(&node)
    }

    pub(super) fn is_true(&mut self, text: &Value) -> Run<bool> {
        let value = self.expression(text)?;
        or_fail(value.boolean())
    }

    fn node(&mut self, node: &Node) -> Run<Value> {
        match node {
            Node::Fixed(value) => Ok(value.numeric().unwrap_or_else(|| value.clone())),
            Node::Parts(parts) => {
                let value = self.joined(parts)?;
                Ok(match &value {
                    Value::Text(text) => super::value::number_of(text).filter(|_| !text.trim().is_empty()).unwrap_or(value),
                    _ => value,
                })
            }
            Node::Not(inner) => {
                let value = self.node(inner)?;
                Ok(Value::truth(!or_fail(value.boolean())?))
            }
            Node::Negate(inner) => {
                let value = self.node(inner)?;
                match operand(&value, "-")? {
                    Value::Integer(number) => checked(number.checked_neg()),
                    other => Ok(Value::Number(-or_fail(other.number())?)),
                }
            }
            Node::Plus(inner) => {
                let value = self.node(inner)?;
                operand(&value, "+")
            }
            Node::Invert(inner) => {
                let value = self.node(inner)?;
                match operand(&value, "~")? {
                    Value::Integer(number) => Ok(Value::Integer(!number)),
                    _ => fail("can't use floating-point value as operand of \"~\""),
                }
            }
            Node::And(left, right) => {
                let left = self.node(left)?;
                if !or_fail(left.boolean())? {
                    return Ok(Value::truth(false));
                }
                let right = self.node(right)?;
                Ok(Value::truth(or_fail(right.boolean())?))
            }
            Node::Or(left, right) => {
                let left = self.node(left)?;
                if or_fail(left.boolean())? {
                    return Ok(Value::truth(true));
                }
                let right = self.node(right)?;
                Ok(Value::truth(or_fail(right.boolean())?))
            }
            Node::Choice(parts) => {
                let (test, yes, no) = &**parts;
                let test = self.node(test)?;
                if or_fail(test.boolean())? { self.node(yes) } else { self.node(no) }
            }
            Node::Binary(operator, left, right) => {
                let left = self.node(left)?;
                let right = self.node(right)?;
                combine(*operator, &left, &right)
            }
            Node::Call(name, arguments) => {
                let mut values = Vec::with_capacity(arguments.len());
                for argument in arguments {
                    values.push(self.node(argument)?);
                }
                self.math(name, &values)
            }
        }
    }

    fn math(&mut self, name: &str, values: &[Value]) -> Run<Value> {
        let argument = |at: usize| match values.get(at) {
            Some(value) => match value.numeric() {
                Some(number) => Ok(number),
                None => fail(format!("expected number but got \"{}\"", &*value.to_text())),
            },
            None => fail(format!("too few arguments for math function \"{name}\"")),
        };
        let most = match name {
            "rand" => 0,
            "atan2" | "fmod" | "hypot" | "pow" => 2,
            "max" | "min" => usize::MAX,
            _ => 1,
        };
        if values.len() > most {
            return fail(format!("too many arguments for math function \"{name}\""));
        }
        let real = |at: usize| argument(at).and_then(|value| or_fail(value.number()));
        let whole = |number: f64| {
            if number.is_finite() && number.abs() < 1.7e38 { Ok(Value::Integer(number as i128)) } else { fail("integer value too large to represent") }
        };
        let number = match name {
            "abs" => {
                return match argument(0)? {
                    Value::Integer(number) => checked(number.checked_abs()),
                    other => Ok(Value::Number(or_fail(other.number())?.abs())),
                };
            }
            "bool" => return Ok(Value::truth(or_fail(values.first().map_or(Ok(false), Value::boolean))?)),
            "int" | "entier" | "wide" => {
                let number = match argument(0)? {
                    Value::Integer(number) => number,
                    other => match whole(or_fail(other.number())?.trunc())? {
                        Value::Integer(number) => number,
                        _ => 0,
                    },
                };
                return Ok(Value::Integer(if name == "entier" { number } else { i128::from(number as i64) }));
            }
            "round" => {
                return match argument(0)? {
                    Value::Integer(number) => Ok(Value::Integer(number)),
                    other => whole(or_fail(other.number())?.round()),
                };
            }
            "max" | "min" => {
                let mut best = argument(0)?;
                for at in 1..values.len() {
                    let value = argument(at)?;
                    let wanted = if name == "max" { Ordering::Greater } else { Ordering::Less };
                    if number_order(&value, &best) == Some(wanted) {
                        best = value;
                    }
                }
                return Ok(best);
            }
            "isqrt" => {
                let Value::Integer(number) = argument(0)? else { return whole(real(0)?.sqrt().floor()) };
                return match u128::try_from(number) {
                    Ok(number) => Ok(Value::Integer(number.isqrt() as i128)),
                    Err(_) => fail("square root of negative argument"),
                };
            }
            "isnan" => return Ok(Value::truth(real(0)?.is_nan())),
            "isinf" => return Ok(Value::truth(real(0)?.is_infinite())),
            "isfinite" => return Ok(Value::truth(real(0)?.is_finite())),
            "rand" => return Ok(Value::Number(self.random())),
            "srand" => {
                self.seed = Some(or_fail(argument(0)?.integer())? as u64);
                return Ok(Value::Number(self.random()));
            }
            "pow" => return combine(Operator::Power, &Value::Number(real(0)?), &Value::Number(real(1)?)),
            "acos" => real(0)?.acos(),
            "asin" => real(0)?.asin(),
            "atan" => real(0)?.atan(),
            "atan2" => real(0)?.atan2(real(1)?),
            "ceil" => real(0)?.ceil(),
            "cos" => real(0)?.cos(),
            "cosh" => real(0)?.cosh(),
            "double" => real(0)?,
            "exp" => real(0)?.exp(),
            "floor" => real(0)?.floor(),
            "fmod" => real(0)? % real(1)?,
            "hypot" => real(0)?.hypot(real(1)?),
            "log" => real(0)?.ln(),
            "log10" => real(0)?.log10(),
            "sin" => real(0)?.sin(),
            "sinh" => real(0)?.sinh(),
            "sqrt" => real(0)?.sqrt(),
            "tan" => real(0)?.tan(),
            "tanh" => real(0)?.tanh(),
            _ => return fail(format!("unknown math function \"{name}\"")),
        };
        if number.is_nan() && !real(0)?.is_nan() {
            return fail("domain error: argument not in valid range");
        }
        Ok(Value::Number(number))
    }

    pub(super) fn random(&mut self) -> f64 {
        let Some(seed) = &mut self.seed else { return self.host.random() };
        *seed = (*seed).max(1).wrapping_mul(16_807) % 2_147_483_647;
        *seed as f64 / 2_147_483_647.0
    }
}

fn checked(number: Option<i128>) -> Run<Value> {
    match number {
        Some(number) => Ok(Value::Integer(number)),
        None => fail("integer value too large to represent"),
    }
}

fn operand(value: &Value, operator: &str) -> Run<Value> {
    match value.numeric() {
        Some(number) => Ok(number),
        None => fail(format!("can't use non-numeric string \"{}\" as operand of \"{operator}\"", &*value.to_text())),
    }
}

fn number_order(left: &Value, right: &Value) -> Option<Ordering> {
    match (left, right) {
        (Value::Integer(left), Value::Integer(right)) => Some(left.cmp(right)),
        _ => left.number().ok()?.partial_cmp(&right.number().ok()?),
    }
}

/// Compares as numbers when both are, and as texts otherwise.
pub(super) fn order(left: &Value, right: &Value) -> Option<Ordering> {
    match (left.numeric(), right.numeric()) {
        (Some(left), Some(right)) => number_order(&left, &right),
        _ => Some(left.to_text().cmp(&right.to_text())),
    }
}

pub(super) fn combine(operator: Operator, left: &Value, right: &Value) -> Run<Value> {
    use Operator as Op;
    let texts = || left.to_text().cmp(&right.to_text());
    Ok(match operator {
        Op::Equal => Value::truth(order(left, right) == Some(Ordering::Equal)),
        Op::NotEqual => Value::truth(order(left, right) != Some(Ordering::Equal)),
        Op::Less => Value::truth(order(left, right) == Some(Ordering::Less)),
        Op::Greater => Value::truth(order(left, right) == Some(Ordering::Greater)),
        Op::LessOrEqual => Value::truth(matches!(order(left, right), Some(Ordering::Less | Ordering::Equal))),
        Op::GreaterOrEqual => Value::truth(matches!(order(left, right), Some(Ordering::Greater | Ordering::Equal))),
        Op::TextEqual => Value::truth(texts().is_eq()),
        Op::TextNotEqual => Value::truth(texts().is_ne()),
        Op::TextLess => Value::truth(texts().is_lt()),
        Op::TextGreater => Value::truth(texts().is_gt()),
        Op::TextLessOrEqual => Value::truth(texts().is_le()),
        Op::TextGreaterOrEqual => Value::truth(texts().is_ge()),
        Op::In | Op::NotIn => {
            let wanted = left.to_text();
            let list = or_fail(right.to_list())?;
            let is_in = list.items().iter().any(|item| item.to_text() == wanted);
            Value::truth(is_in == (operator == Op::In))
        }
        _ => return arithmetic(operator, left, right),
    })
}

fn arithmetic(operator: Operator, left: &Value, right: &Value) -> Run<Value> {
    use Operator as Op;
    let mark = match operator {
        Op::Power => "**",
        Op::Multiply => "*",
        Op::Divide => "/",
        Op::Remainder => "%",
        Op::Add => "+",
        Op::Subtract => "-",
        Op::ShiftLeft => "<<",
        Op::ShiftRight => ">>",
        Op::BitAnd => "&",
        Op::BitXor => "^",
        _ => "|",
    };
    let (left, right) = (operand(left, mark)?, operand(right, mark)?);
    let (Value::Integer(first), Value::Integer(second)) = (&left, &right) else {
        let (first, second) = (or_fail(left.number())?, or_fail(right.number())?);
        return Ok(Value::Number(match operator {
            Op::Power => first.powf(second),
            Op::Multiply => first * second,
            Op::Divide => first / second,
            Op::Add => first + second,
            Op::Subtract => first - second,
            _ => return fail(format!("can't use floating-point value as operand of \"{mark}\"")),
        }));
    };
    let (first, second) = (*first, *second);
    let shift = || match u32::try_from(second) {
        Ok(by) => Ok(by),
        Err(_) if second < 0 => fail("negative shift argument"),
        Err(_) => Ok(u32::MAX),
    };
    match operator {
        Op::Divide | Op::Remainder if second == 0 => {
            let code = Value::list(vec!["ARITH".into(), "DIVZERO".into(), "divide by zero".into()]);
            Err(Stop::Fault(Fault { message: Text::from("divide by zero"), code, info: None }))
        }
        Op::Divide => checked(first.checked_div(second).map(|quotient| {
            if first % second != 0 && (first < 0) != (second < 0) { quotient - 1 } else { quotient }
        })),
        Op::Remainder => {
            let rest = first.checked_rem(second).unwrap_or(0);
            Ok(Value::Integer(if rest != 0 && (rest < 0) != (second < 0) { rest + second } else { rest }))
        }
        Op::Power if second < 0 => match first {
            0 => fail("exponentiation of zero by negative power"),
            1 => Ok(Value::Integer(1)),
            -1 => Ok(Value::Integer(if second % 2 == 0 { 1 } else { -1 })),
            _ => Ok(Value::Integer(0)),
        },
        Op::Power => checked(match first {
            0 | 1 => Some(if second == 0 { 1 } else { first }),
            -1 => Some(if second % 2 == 0 { 1 } else { -1 }),
            _ => u32::try_from(second).ok().and_then(|exponent| first.checked_pow(exponent)),
        }),
        Op::Multiply => checked(first.checked_mul(second)),
        Op::Add => checked(first.checked_add(second)),
        Op::Subtract => checked(first.checked_sub(second)),
        Op::ShiftLeft => {
            let by = shift()?;
            let moved = first.checked_shl(by).filter(|moved| moved.checked_shr(by) == Some(first));
            checked(if first == 0 { Some(0) } else { moved })
        }
        Op::ShiftRight => Ok(Value::Integer(first.checked_shr(shift()?).unwrap_or(if first < 0 { -1 } else { 0 }))),
        Op::BitAnd => Ok(Value::Integer(first & second)),
        Op::BitXor => Ok(Value::Integer(first ^ second)),
        _ => Ok(Value::Integer(first | second)),
    }
}

impl Interpreter<'_> {
    /// One turn of a loop; answers whether the loop goes on.
    pub(super) fn turn(&mut self, body: &Rc<Script>) -> Run<bool> {
        match self.run(body) {
            Ok(_) | Err(Stop::Continue) => Ok(true),
            Err(Stop::Break) => Ok(false),
            Err(stop) => Err(stop),
        }
    }

    pub(super) fn repeat(&mut self, test: &Value, next: Option<&Value>, body: &Value) -> Run<Value> {
        let body = self.parsed(&body.to_text())?;
        while self.is_true(test)? {
            self.spend(1)?;
            if !self.turn(&body)? {
                break;
            }
            if let Some(next) = next {
                match self.eval(next) {
                    Err(Stop::Break) => break,
                    result => result?,
                };
            }
        }
        done()
    }

    /// `foreach` and `lmap`: names and lists in turn, then the body.
    pub(super) fn for_each(&mut self, words: &[Value], collects: bool) -> Run<Value> {
        let Some((body, pairs)) = words.split_last().filter(|(_, pairs)| !pairs.is_empty() && pairs.len().is_multiple_of(2)) else {
            return usage(if collects { "lmap varList list ?varList list ...? command" } else { "foreach varList list ?varList list ...? command" });
        };
        let mut groups: Vec<(Rc<List>, Rc<List>)> = Vec::new();
        let mut turns = 0;
        for [names, values] in pairs.as_chunks::<2>().0 {
            let (names, values) = (or_fail(names.to_list())?, or_fail(values.to_list())?);
            if names.items().is_empty() {
                return fail("foreach varlist is empty");
            }
            turns = turns.max(values.items().len().div_ceil(names.items().len()));
            groups.push((names, values));
        }
        let body = self.parsed(&body.to_text())?;
        let mut made = Rc::new(List::new(Vec::new()));
        for turn in 0..turns {
            self.spend(1)?;
            for (names, values) in &groups {
                let width = names.items().len();
                for (at, name) in names.items().iter().enumerate() {
                    let value = values.items().get(turn * width + at).cloned().unwrap_or_default();
                    self.write(&name.to_text(), value)?;
                }
            }
            match self.run(&body) {
                Ok(value) if collects => made = with_items(made, [value]),
                Ok(_) | Err(Stop::Continue) => {}
                Err(Stop::Break) => break,
                Err(stop) => return Err(stop),
            }
        }
        Ok(if collects { Value::List(made) } else { Value::default() })
    }

    /// The code, the value and the options `catch` and `try` give for what ended a script.
    pub(super) fn caught(&mut self, result: Run<Value>) -> Run<(i64, Value, Value)> {
        let option = |name: &str, value: Value| (Text::from(name), value);
        let plain = |code: i64| Value::Dict(Rc::new(Dict::new([option("-code", Value::Integer(code.into())), option("-level", Value::Integer(0))])));
        Ok(match result {
            Ok(value) => (0, value, plain(0)),
            Err(Stop::Fatal(error)) => return Err(Stop::Fatal(error)),
            Err(Stop::Break) => (3, Value::default(), plain(3)),
            Err(Stop::Continue) => (4, Value::default(), plain(4)),
            Err(Stop::Other(TAIL, value)) => return Err(Stop::Other(TAIL, value)),
            Err(Stop::Other(code, value)) => (code, value, plain(code)),
            Err(Stop::Return { value, code, level, .. }) => {
                let options = [option("-code", Value::Integer(code.into())), option("-level", Value::count(level))];
                (2, value, Value::Dict(Rc::new(Dict::new(options))))
            }
            Err(Stop::Fault(fault)) => {
                let info = fault.info.unwrap_or_else(|| fault.message.clone());
                let globals = std::mem::take(&mut self.current);
                self.write("errorInfo", Value::Text(info.clone()))?;
                self.write("errorCode", fault.code.clone())?;
                self.current = globals;
                let options = [
                    option("-code", Value::Integer(1)),
                    option("-level", Value::Integer(0)),
                    option("-errorcode", fault.code),
                    option("-errorinfo", Value::Text(info)),
                    option("-errorline", Value::Integer(self.line.into())),
                ];
                (1, Value::Text(fault.message), Value::Dict(Rc::new(Dict::new(options))))
            }
        })
    }
}
