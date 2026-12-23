use super::compile::{Capture, Code, MemberKind, Op};
use super::tree::{Binary, ParameterKind, Unary};
use super::value::{Class, Function, Heap, Instance, Iteration, Key, Object, Order, Ref, Table, Value};
use super::Flavor;
use crate::pattern::{Options, Pattern};
use crate::{Data, Host, HostError, Limits, QueryRequest, ScriptError};
use crate::{javascript, python};
use std::collections::HashMap;
use std::rc::Rc;

const MOST_FRAMES: usize = 1000;
const MOST_NESTED_RUNS: usize = 60;
const MOST_TEXT_BYTES: usize = 64 << 20;
const FIRST_COLLECTION: usize = 8 << 20;
const STEPS_BETWEEN_CHECKS: u64 = 4096;

/// What left a script's normal course.
#[derive(Debug, Clone)]
pub(crate) enum Throw {
    /// An exception the script may catch.
    Value(Value),
    /// A limit or a cancelled statement, which it may not.
    Fatal(Box<ScriptError>),
}

pub(crate) type Done<T> = Result<T, Throw>;

/// The arguments of a call.
#[derive(Debug, Clone, Default)]
pub(crate) struct Arguments {
    pub(crate) values: Vec<Value>,
    pub(crate) named: Vec<(Rc<str>, Value)>,
}

impl Arguments {
    pub(crate) fn of(values: Vec<Value>) -> Self {
        Self { values, named: Vec::new() }
    }

    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    /// The argument at `at`, or the one named `name`.
    pub(crate) fn get(&self, at: usize, name: &str) -> Option<Value> {
        self.values.get(at).cloned().or_else(|| self.named(name))
    }

    pub(crate) fn named(&self, name: &str) -> Option<Value> {
        self.named.iter().find(|(known, _)| &**known == name).map(|(_, value)| value.clone())
    }

    /// The argument at `at`; `undefined` when there is none.
    pub(crate) fn at(&self, at: usize) -> Value {
        self.values.get(at).cloned().unwrap_or(Value::Undefined)
    }
}

#[derive(Debug)]
struct Handler {
    target: u32,
    stack: usize,
    caught: usize,
}

/// One call of a function in progress.
#[derive(Debug)]
pub(crate) struct Frame {
    code: Rc<Code>,
    at: usize,
    slots: Vec<Value>,
    stack: Vec<Value>,
    captured: Vec<Ref>,
    handlers: Vec<Handler>,
    caught: Vec<Value>,
    this: Value,
    home: Option<Ref>,
    parent: Option<Value>,
    generator: Option<Ref>,
    /// The object a constructor makes, returned when the function returns no object itself.
    constructed: Option<Value>,
    given: Option<Vec<Value>>,
}

impl Frame {
    pub(crate) fn each_value(&self, mark: &mut dyn FnMut(&Value)) {
        self.slots.iter().chain(&self.stack).chain(&self.caught).chain(&self.parent).chain(&self.constructed).for_each(&mut *mark);
        self.given.iter().flatten().for_each(&mut *mark);
        mark(&self.this);
        self.captured.iter().chain(&self.home).chain(&self.generator).for_each(|at| mark(&Value::Object(*at)));
    }

    fn line(&self) -> u32 {
        self.code.lines.get(self.at.saturating_sub(1)).copied().unwrap_or(0)
    }
}

/// One run of a script.
pub(crate) struct Machine<'h> {
    pub(crate) flavor: Flavor,
    pub(crate) heap: Heap,
    pub(crate) globals: HashMap<Rc<str>, Value>,
    /// The classes, prototypes and modules the language brings, by name.
    pub(crate) builtin_objects: HashMap<Rc<str>, Ref>,
    pub(crate) host: &'h mut dyn Host,
    /// The rows given one at a time.
    pub(crate) rows: Vec<Data>,
    pub(crate) random_state: Option<u64>,
    frames: Vec<Frame>,
    held: Vec<Value>,
    limits: Limits,
    steps: u64,
    live_bytes: usize,
    fresh_bytes: usize,
    row_bytes: usize,
    nested: usize,
    has_yielded: bool,
    thrown_line: u32,
}

impl<'h> Machine<'h> {
    pub(crate) fn new(flavor: Flavor, limits: Limits, host: &'h mut dyn Host) -> Self {
        Self {
            flavor,
            heap: Heap::default(),
            globals: HashMap::new(),
            builtin_objects: HashMap::new(),
            host,
            rows: Vec::new(),
            random_state: None,
            frames: Vec::new(),
            held: Vec::new(),
            limits,
            steps: 0,
            live_bytes: 0,
            fresh_bytes: 0,
            row_bytes: 0,
            nested: 0,
            has_yielded: false,
            thrown_line: 0,
        }
    }

    /// The line the last exception was thrown on.
    pub(crate) fn thrown_line(&self) -> u32 {
        self.thrown_line
    }

    pub(crate) fn line(&self) -> u32 {
        self.frames.last().map_or(0, Frame::line)
    }

    fn limit(&self, message: &str) -> Throw {
        Throw::Fatal(Box::new(ScriptError::limit(self.line(), message)))
    }

    /// Counts `bytes` a value takes.
    pub(crate) fn charge(&mut self, bytes: usize) -> Done<()> {
        self.fresh_bytes = self.fresh_bytes.saturating_add(bytes);
        if self.fresh_bytes.saturating_add(self.row_bytes) > self.limits.bytes.saturating_mul(2) {
            return Err(self.limit("the function needs more memory than a function may use"));
        }
        Ok(())
    }

    /// Counts the steps a built-in function takes over many values.
    pub(crate) fn spend(&mut self, steps: u64) -> Done<()> {
        let before = self.steps / STEPS_BETWEEN_CHECKS;
        self.steps = self.steps.saturating_add(steps);
        if self.steps > self.limits.steps {
            return Err(self.limit("the function ran for more steps than a function may take"));
        }
        if self.steps / STEPS_BETWEEN_CHECKS != before {
            self.host.interrupted().map_err(|error| Throw::Fatal(Box::new(ScriptError::of_host(error, 0))))?;
        }
        Ok(())
    }

    pub(crate) fn steps_left(&self) -> u64 {
        self.limits.steps.saturating_sub(self.steps)
    }

    /// Puts `object` on the heap. It stays there at least until the instruction ends.
    pub(crate) fn add(&mut self, object: Object) -> Done<Value> {
        self.charge(object.bytes())?;
        let value = Value::Object(self.heap.add(object));
        self.held.push(value.clone());
        Ok(value)
    }

    pub(crate) fn hold(&mut self, value: &Value) {
        self.held.push(value.clone());
    }

    pub(crate) fn text(&mut self, text: impl Into<String>) -> Done<Value> {
        let text = text.into();
        self.check_text_bytes(text.len())?;
        self.charge(text.len())?;
        Ok(Value::Text(Rc::from(text)))
    }

    pub(crate) fn check_text_bytes(&self, bytes: usize) -> Done<()> {
        if bytes > MOST_TEXT_BYTES {
            return Err(self.limit("a text of the function is longer than 64 MB"));
        }
        Ok(())
    }

    pub(crate) fn list(&mut self, values: Vec<Value>) -> Done<Value> {
        self.add(Object::List(values))
    }

    pub(crate) fn tuple(&mut self, values: Vec<Value>) -> Done<Value> {
        self.add(Object::Tuple(values))
    }

    pub(crate) fn object(&self, value: &Value) -> Option<&Object> {
        match value {
            Value::Object(at) => self.heap.get(*at),
            _ => None,
        }
    }

    pub(crate) fn object_mut(&mut self, value: &Value) -> Option<&mut Object> {
        match value {
            Value::Object(at) => self.heap.get_mut(*at),
            _ => None,
        }
    }

    /// An exception of the built-in class `kind`.
    pub(crate) fn raise(&mut self, kind: &str, message: impl Into<String>) -> Throw {
        self.thrown_line = self.line();
        let made = match self.flavor {
            Flavor::Python => python::exception(self, kind, message.into()),
            Flavor::JavaScript => javascript::error(self, kind, message.into()),
        };
        made.map_or_else(|throw| throw, Throw::Value)
    }

    /// The exception for what the host refused.
    pub(crate) fn host_error(&mut self, error: HostError) -> Throw {
        if error.is_final {
            return Throw::Fatal(Box::new(ScriptError::of_host(error, self.line())));
        }
        self.thrown_line = self.line();
        let made = match self.flavor {
            Flavor::Python => python::database_error(self, error),
            Flavor::JavaScript => javascript::database_error(self, error),
        };
        made.map_or_else(|throw| throw, Throw::Value)
    }

    pub(crate) fn query(&mut self, sql: &str, arguments: &[Data], types: &[String], limit: Option<u64>) -> Done<crate::QueryAnswer> {
        let answer = self.host.query(&QueryRequest { sql, arguments, types, limit });
        answer.map_err(|error| self.host_error(error))
    }

    pub(crate) fn add_row(&mut self, row: Data) -> Done<()> {
        self.row_bytes += data_bytes(&row);
        self.rows.push(row);
        self.charge(0)
    }

    fn collect(&mut self) -> Done<()> {
        let Self { heap, frames, held, globals, builtin_objects, .. } = self;
        self.live_bytes = heap.collect(&mut |mark| {
            frames.iter().for_each(|frame| frame.each_value(mark));
            held.iter().chain(globals.values()).for_each(&mut *mark);
            builtin_objects.values().for_each(|at| mark(&Value::Object(*at)));
        });
        self.fresh_bytes = 0;
        if self.live_bytes + self.row_bytes > self.limits.bytes {
            return Err(self.limit("the function needs more memory than a function may use"));
        }
        Ok(())
    }

    fn push(&mut self, value: Value) {
        if let Some(frame) = self.frames.last_mut() {
            frame.stack.push(value);
        }
    }

    fn pop(&mut self) -> Value {
        self.frames.last_mut().and_then(|frame| frame.stack.pop()).unwrap_or_default()
    }

    fn pop_many(&mut self, count: u32) -> Vec<Value> {
        let Some(frame) = self.frames.last_mut() else {
            return Vec::new();
        };
        let from = frame.stack.len().saturating_sub(count as usize);
        frame.stack.split_off(from)
    }

    fn top(&self) -> Value {
        self.frames.last().and_then(|frame| frame.stack.last()).cloned().unwrap_or_default()
    }

    fn jump(&mut self, target: u32) {
        if let Some(frame) = self.frames.last_mut() {
            frame.at = target as usize;
        }
    }

    fn name(&self, at: u32) -> Rc<str> {
        self.frames.last().and_then(|frame| frame.code.names.get(at as usize)).cloned().unwrap_or_else(|| Rc::from(""))
    }

    /// Calls a function and answers what it returned.
    pub(crate) fn call(&mut self, function: &Value, this: Value, arguments: Arguments) -> Done<Value> {
        self.held.extend(arguments.values.iter().chain(arguments.named.iter().map(|(_, value)| value)).cloned());
        self.held.push(this.clone());
        let result = match self.enter(function, this, arguments)? {
            Some(value) => value,
            None => self.run_nested()?,
        };
        self.held.push(result.clone());
        Ok(result)
    }

    /// Calls a method of `object` by name.
    pub(crate) fn call_named(&mut self, object: &Value, name: &str, arguments: Vec<Value>) -> Done<Value> {
        let name: Rc<str> = Rc::from(name);
        let (function, this) = self.method(object, &name)?;
        self.call(&function, this, Arguments::of(arguments))
    }

    fn run_nested(&mut self) -> Done<Value> {
        let base = self.frames.len().saturating_sub(1);
        if self.nested >= MOST_NESTED_RUNS {
            self.frames.truncate(base);
            return Err(self.too_deep());
        }
        if let Err(error) = self.host.check_stack() {
            self.frames.truncate(base);
            return Err(Throw::Fatal(Box::new(ScriptError::of_host(error, self.line()))));
        }
        self.nested += 1;
        let result = self.run_until(base);
        self.nested -= 1;
        result
    }

    fn too_deep(&mut self) -> Throw {
        match self.flavor {
            Flavor::Python => self.raise("RecursionError", "maximum recursion depth exceeded"),
            Flavor::JavaScript => self.raise("RangeError", "Maximum call stack size exceeded"),
        }
    }

    /// Runs `code`, a function without anything around it, to its end.
    pub(crate) fn run(&mut self, code: Rc<Code>, this: Value, arguments: Arguments) -> Done<Value> {
        let function = Function {
            code,
            captured: Vec::new(),
            defaults: Vec::new(),
            this: None,
            home: None,
            parent: None,
            prototype: None,
            fields: Table::default(),
        };
        let function = self.add(Object::Function(Box::new(function)))?;
        self.call(&function, this, arguments)
    }

    /// Starts a call: answers the result of a built-in function, or `None` when a frame was
    /// made that has to run first.
    fn enter(&mut self, function: &Value, this: Value, arguments: Arguments) -> Done<Option<Value>> {
        match function {
            Value::Builtin(name) => match self.flavor {
                Flavor::Python => python::call_builtin(self, name, this, arguments).map(Some),
                Flavor::JavaScript => javascript::call_builtin(self, name, this, arguments).map(Some),
            },
            Value::Method(bound) => {
                let (receiver, name) = &**bound;
                match self.flavor {
                    Flavor::Python if matches!(self.object(receiver), Some(Object::Instance(_) | Object::Class(_))) => {
                        let (function, this) = python::load_method(self, receiver, name)?;
                        if matches!(&function, Value::Method(again) if Rc::ptr_eq(again, bound) || again.1 == *name) {
                            return Err(self.raise("TypeError", format!("'{name}' is not callable")));
                        }
                        self.enter(&function, this, arguments)
                    }
                    Flavor::Python => python::call_method(self, receiver, name, arguments).map(Some),
                    Flavor::JavaScript => javascript::call_method(self, receiver, name, arguments).map(Some),
                }
            }
            Value::Object(at) => match self.heap.get(*at) {
                Some(Object::Function(found)) => {
                    let found = found.clone();
                    self.enter_function(&found, this, arguments, None)
                }
                Some(Object::Class(_)) => python::instantiate(self, *at, arguments).map(Some),
                Some(Object::Instance(_)) if self.flavor == Flavor::Python => {
                    let (found, this) = python::load_method(self, function, &Rc::from("__call__"))?;
                    match found {
                        Value::Method(_) => Err(self.not_callable(function)),
                        found => self.enter(&found, this, arguments),
                    }
                }
                _ => Err(self.not_callable(function)),
            },
            other => Err(self.not_callable(other)),
        }
    }

    fn not_callable(&mut self, value: &Value) -> Throw {
        let message = match self.flavor {
            Flavor::Python => format!("'{}' object is not callable", python::type_name(self, value)),
            Flavor::JavaScript => format!("{} is not a function", javascript::shown(self, value)),
        };
        self.raise("TypeError", message)
    }

    fn enter_function(&mut self, function: &Function, this: Value, arguments: Arguments, constructed: Option<Value>) -> Done<Option<Value>> {
        if self.frames.len() >= MOST_FRAMES {
            return Err(self.too_deep());
        }
        let code = Rc::clone(&function.code);
        let mut slots = vec![Value::Unset; code.slots as usize];
        let mut given = None;
        match self.flavor {
            Flavor::Python => {
                let mut arguments = arguments;
                if !matches!(this, Value::Unset) && !code.is_arrow {
                    arguments.values.insert(0, this.clone());
                }
                self.bind(function, arguments, &mut slots)?;
            }
            Flavor::JavaScript => {
                for (at, parameter) in code.parameters.iter().enumerate() {
                    let value = if parameter.kind == ParameterKind::Rest {
                        self.list(arguments.values.get(at..).unwrap_or_default().to_vec())?
                    } else {
                        arguments.at(at)
                    };
                    if let Some(slot) = slots.get_mut(at) {
                        *slot = value;
                    }
                }
                given = Some(arguments.values);
            }
        }
        for at in &code.cells {
            if let Some(slot) = slots.get_mut(*at as usize) {
                *slot = Value::Object(self.heap.add(Object::Cell(std::mem::take(slot))));
            }
        }
        let this = function.this.clone().filter(|_| code.is_arrow).unwrap_or(this);
        let mut frame = Frame {
            at: 0,
            slots,
            stack: Vec::new(),
            captured: function.captured.clone(),
            handlers: Vec::new(),
            caught: Vec::new(),
            this,
            home: function.home,
            parent: function.parent.clone(),
            generator: None,
            constructed,
            given,
            code,
        };
        self.charge(size_of::<Frame>() + frame.slots.len() * size_of::<Value>())?;
        if frame.code.is_generator {
            let at = self.heap.add(Object::Generator(None));
            self.held.push(Value::Object(at));
            frame.generator = Some(at);
            if let Some(object) = self.heap.get_mut(at) {
                *object = Object::Generator(Some(Box::new(frame)));
            }
            return Ok(Some(Value::Object(at)));
        }
        self.frames.push(frame);
        Ok(None)
    }

    fn bind(&mut self, function: &Function, arguments: Arguments, slots: &mut [Value]) -> Done<()> {
        let code = &function.code;
        let name = &code.name.0;
        let positional = code.parameters.iter().filter(|parameter| matches!(parameter.kind, ParameterKind::Ordinary | ParameterKind::PositionalOnly)).count();
        let rest = code.parameters.iter().position(|parameter| parameter.kind == ParameterKind::Rest);
        let named_rest = code.parameters.iter().position(|parameter| parameter.kind == ParameterKind::NamedRest);
        let count = arguments.values.len();
        if count > positional && rest.is_none() {
            let were = if count == 1 { "was" } else { "were" };
            let plural = if positional == 1 { "" } else { "s" };
            return Err(self.raise("TypeError", format!("{name}() takes {positional} positional argument{plural} but {count} {were} given")));
        }
        let mut more = Vec::new();
        for (at, value) in arguments.values.into_iter().enumerate() {
            if at < positional { slots[at] = value } else { more.push(value) }
        }
        let mut unknown = Table::default();
        for (key, value) in arguments.named {
            let at = code
                .parameters
                .iter()
                .position(|parameter| parameter.name == key && matches!(parameter.kind, ParameterKind::Ordinary | ParameterKind::NamedOnly));
            match at {
                Some(at) if !matches!(slots[at], Value::Unset) => {
                    return Err(self.raise("TypeError", format!("{name}() got multiple values for argument '{key}'")));
                }
                Some(at) => slots[at] = value,
                None if named_rest.is_some() => unknown.set_named(&key, value),
                None => return Err(self.raise("TypeError", format!("{name}() got an unexpected keyword argument '{key}'"))),
            }
        }
        if let Some(at) = rest {
            slots[at] = self.tuple(more)?;
        }
        if let Some(at) = named_rest {
            slots[at] = self.add(Object::Map(unknown))?;
        }
        let mut defaults = function.defaults.iter();
        let mut missing = Vec::new();
        for (at, parameter) in code.parameters.iter().enumerate() {
            let default = if parameter.has_default { defaults.next() } else { None };
            if matches!(slots[at], Value::Unset) {
                match default {
                    Some(default) => slots[at] = default.clone(),
                    None => missing.push(format!("'{}'", parameter.name)),
                }
            }
        }
        if !missing.is_empty() {
            let plural = if missing.len() == 1 { "" } else { "s" };
            return Err(self.raise(
                "TypeError",
                format!("{name}() missing {} required positional argument{plural}: {}", missing.len(), missing.join(" and ")),
            ));
        }
        Ok(())
    }

    /// Makes an object with a JavaScript constructor.
    pub(crate) fn construct(&mut self, constructor: &Value, arguments: Arguments) -> Done<Value> {
        self.held.push(constructor.clone());
        self.held.extend(arguments.values.iter().cloned());
        let result = match self.begin_construct(constructor, arguments)? {
            Some(value) => value,
            None => self.run_nested()?,
        };
        self.held.push(result.clone());
        Ok(result)
    }

    fn begin_construct(&mut self, constructor: &Value, arguments: Arguments) -> Done<Option<Value>> {
        if let Value::Builtin(name) = constructor {
            return javascript::construct(self, name, arguments).map(Some);
        }
        let function = match self.object(constructor) {
            Some(Object::Function(function)) if !function.code.is_arrow && !function.code.is_generator => function.clone(),
            _ => {
                let message = format!("{} is not a constructor", javascript::shown(self, constructor));
                return Err(self.raise("TypeError", message));
            }
        };
        let parent = match function.prototype {
            Some(prototype) => prototype,
            None => {
                let prototype = self.heap.add(Object::Instance(Instance::default()));
                if let Some(Object::Function(function)) = self.object_mut(constructor) {
                    function.prototype = Some(prototype);
                }
                if let Some(Object::Instance(instance)) = self.heap.get_mut(prototype) {
                    instance.fields.set_named("constructor", constructor.clone());
                }
                prototype
            }
        };
        let this = self.add(Object::Instance(Instance { parent: Some(parent), ..Instance::default() }))?;
        self.enter_function(&function, this.clone(), arguments, Some(this))
    }

    /// An iterator over `value`.
    pub(crate) fn iterate(&mut self, value: &Value) -> Done<Value> {
        match self.object(value) {
            Some(Object::Iterator(_) | Object::Generator(_)) => return Ok(value.clone()),
            Some(Object::List(_)) => {
                if let Value::Object(list) = value {
                    return self.add(Object::Iterator(Iteration::List { list: *list, at: 0, step: Order::Forward }));
                }
            }
            Some(Object::Tuple(values)) => {
                let values = values.clone();
                return self.add(Object::Iterator(Iteration::Values { values, at: 0 }));
            }
            _ => {}
        }
        match self.flavor {
            Flavor::Python => python::iterate(self, value),
            Flavor::JavaScript => javascript::iterate(self, value),
        }
    }

    /// The next value of an iterator.
    pub(crate) fn next(&mut self, iterator: &Value) -> Done<Option<Value>> {
        let Value::Object(at) = iterator else {
            return Ok(None);
        };
        let mut waiting = match self.heap.get_mut(*at) {
            Some(Object::Generator(_)) => return self.resume(*at, None),
            Some(Object::Iterator(iteration)) => match iteration {
                Iteration::Values { values, at } | Iteration::Cursor { rows: values, at } => {
                    let value = values.get(*at).cloned();
                    *at += 1;
                    return Ok(value);
                }
                Iteration::Range { next, end, step } => {
                    let is_over = if *step > 0 { *next >= *end } else { *next <= *end };
                    if is_over {
                        return Ok(None);
                    }
                    let value = *next;
                    *next = next.saturating_add(*step);
                    return Ok(Some(Value::Integer(value)));
                }
                Iteration::Letters { text, at } => {
                    let letter = text.get(*at..).and_then(|rest| rest.chars().next());
                    *at += letter.map_or(0, char::len_utf8);
                    return Ok(letter.map(|letter| Value::text(letter.encode_utf8(&mut [0; 4]))));
                }
                Iteration::List { list, at, step } => {
                    let (list, from, order) = (*list, *at, *step);
                    *at += 1;
                    let value = match self.heap.get(list) {
                        Some(Object::List(values)) => match order {
                            Order::Forward => values.get(from).cloned(),
                            Order::Backward => values.len().checked_sub(from + 1).and_then(|at| values.get(at)).cloned(),
                        },
                        _ => None,
                    };
                    return Ok(value);
                }
                Iteration::Keys { table, at } => {
                    let (table, from) = (*table, *at);
                    let found = match self.heap.get(table) {
                        Some(Object::Map(entries) | Object::Set(entries)) => entries.entry_from(from).map(|(next, shown, _)| (next, shown.clone())),
                        _ => None,
                    };
                    if let Some(Object::Iterator(Iteration::Keys { at: place, .. })) = self.object_mut(iterator)
                        && let Some((next, _)) = found
                    {
                        *place = next;
                    }
                    return Ok(found.map(|(_, shown)| shown));
                }
                other => other.clone(),
            },
            _ => {
                return match self.flavor {
                    Flavor::Python => python::next_of(self, iterator),
                    Flavor::JavaScript => javascript::next_of(self, iterator),
                };
            }
        };
        self.spend(1)?;
        let value = match &mut waiting {
            Iteration::Enumerate { inner, next } => match self.next(inner)? {
                Some(value) => {
                    let pair = self.tuple(vec![Value::Integer(*next), value])?;
                    *next += 1;
                    Some(pair)
                }
                None => None,
            },
            Iteration::Zip { inner } => match self.next_of_each(inner)? {
                Some(values) => Some(self.tuple(values)?),
                None => None,
            },
            Iteration::Map { function, inner } => match self.next_of_each(inner)? {
                Some(values) => Some(self.call(function, Value::Unset, Arguments::of(values))?),
                None => None,
            },
            Iteration::Filter { function, inner } => loop {
                let Some(value) = self.next(inner)? else {
                    break None;
                };
                let answer = if function.is_nullish() {
                    value.clone()
                } else {
                    self.call(function, Value::Unset, Arguments::of(vec![value.clone()]))?
                };
                if self.is_true(&answer)? {
                    break Some(value);
                }
                self.spend(1)?;
            },
            Iteration::Chain { inner } => loop {
                let Some(first) = inner.first().cloned() else {
                    break None;
                };
                let first = self.iterate(&first)?;
                if let Some(slot) = inner.first_mut() {
                    *slot = first.clone();
                }
                match self.next(&first)? {
                    Some(value) => break Some(value),
                    None => drop(inner.remove(0)),
                }
            },
            Iteration::Slice { inner, skip, left, step } => {
                if *left == Some(0) {
                    return Ok(None);
                }
                let mut value = None;
                let mut is_over = false;
                for _ in 0..=*skip {
                    value = self.next(inner)?;
                    self.spend(1)?;
                    if value.is_none() {
                        is_over = true;
                        break;
                    }
                }
                *skip = *step - 1;
                *left = if is_over { Some(0) } else { left.map(|left| left.saturating_sub(*step)) };
                value
            }
            Iteration::Count { next, step } => {
                let value = next.clone();
                *next = self.binary(Binary::Add, next.clone(), step.clone(), false)?;
                Some(value)
            }
            Iteration::Repeat { value, left } => match left {
                Some(0) => None,
                left => {
                    *left = left.map(|left| left - 1);
                    Some(value.clone())
                }
            },
            _ => None,
        };
        if let Some(Object::Iterator(iteration)) = self.object_mut(iterator) {
            *iteration = waiting;
        }
        Ok(value)
    }

    fn next_of_each(&mut self, inner: &[Value]) -> Done<Option<Vec<Value>>> {
        let mut values = Vec::with_capacity(inner.len());
        for iterator in inner {
            match self.next(iterator)? {
                Some(value) => {
                    self.held.push(value.clone());
                    values.push(value);
                }
                None => return Ok(None),
            }
        }
        Ok((!values.is_empty()).then_some(values))
    }

    /// Every value of `iterable`.
    pub(crate) fn values(&mut self, iterable: &Value) -> Done<Vec<Value>> {
        if let Some(Object::List(values) | Object::Tuple(values)) = self.object(iterable) {
            let values = values.clone();
            self.held.extend(values.iter().cloned());
            return Ok(values);
        }
        let iterator = self.iterate(iterable)?;
        let mut values = Vec::new();
        while let Some(value) = self.next(&iterator)? {
            self.held.push(value.clone());
            self.charge(size_of::<Value>() * 2)?;
            self.spend(1)?;
            values.push(value);
        }
        Ok(values)
    }

    /// Runs a generator to its next `yield`; `None` when it ended.
    pub(crate) fn resume(&mut self, at: Ref, sent: Option<Value>) -> Done<Option<Value>> {
        let Some(Object::Generator(waiting)) = self.heap.get_mut(at) else {
            return Ok(None);
        };
        let Some(mut frame) = waiting.take() else {
            return Ok(None);
        };
        if frame.at > 0 {
            frame.stack.push(sent.unwrap_or(match self.flavor {
                Flavor::Python => Value::Null,
                Flavor::JavaScript => Value::Undefined,
            }));
        }
        if self.frames.len() >= MOST_FRAMES {
            return Err(self.too_deep());
        }
        self.held.push(Value::Object(at));
        self.frames.push(*frame);
        self.has_yielded = false;
        let value = self.run_nested()?;
        self.held.push(value.clone());
        if std::mem::take(&mut self.has_yielded) {
            return Ok(Some(value));
        }
        self.returned_by_generator(value);
        Ok(None)
    }

    fn returned_by_generator(&mut self, value: Value) {
        self.globals.insert(Rc::from("*returned*"), value);
    }

    /// What the generator that just ended returned.
    pub(crate) fn take_returned(&mut self) -> Value {
        self.globals.remove("*returned*").unwrap_or(Value::Undefined)
    }

    pub(crate) fn is_true(&mut self, value: &Value) -> Done<bool> {
        match value {
            Value::Boolean(value) => Ok(*value),
            Value::Null | Value::Undefined | Value::Unset => Ok(false),
            Value::Integer(value) => Ok(*value != 0),
            Value::Float(value) => Ok(*value != 0.0 && !(value.is_nan() && self.flavor == Flavor::JavaScript)),
            Value::Text(text) => Ok(!text.is_empty()),
            Value::Decimal(value) => Ok(value.number() != 0.0),
            Value::Object(_) if self.flavor == Flavor::Python => python::is_true(self, value),
            _ => Ok(true),
        }
    }

    pub(crate) fn binary(&mut self, op: Binary, left: Value, right: Value, in_place: bool) -> Done<Value> {
        match self.flavor {
            Flavor::Python => python::binary(self, op, left, right, in_place),
            Flavor::JavaScript => javascript::binary(self, op, left, right),
        }
    }

    pub(crate) fn key(&mut self, value: &Value) -> Done<Key> {
        match self.flavor {
            Flavor::Python => python::key(self, value),
            Flavor::JavaScript => Ok(javascript::key(value)),
        }
    }

    pub(crate) fn attribute(&mut self, object: &Value, name: &Rc<str>) -> Done<Value> {
        match self.flavor {
            Flavor::Python => python::get_attribute(self, object, name),
            Flavor::JavaScript => javascript::get_attribute(self, object, name),
        }
    }

    pub(crate) fn method(&mut self, object: &Value, name: &Rc<str>) -> Done<(Value, Value)> {
        match self.flavor {
            Flavor::Python => python::load_method(self, object, name),
            Flavor::JavaScript => javascript::load_method(self, object, name),
        }
    }

    pub(crate) fn index(&mut self, object: &Value, key: &Value) -> Done<Value> {
        match self.flavor {
            Flavor::Python => python::get_index(self, object, key),
            Flavor::JavaScript => javascript::get_index(self, object, key),
        }
    }

    /// The value as text: Python's `str`, JavaScript's `String`.
    pub(crate) fn text_of(&mut self, value: &Value) -> Done<String> {
        match self.flavor {
            Flavor::Python => python::text_of(self, value),
            Flavor::JavaScript => javascript::text_of(self, value),
        }
    }

    fn run_until(&mut self, base: usize) -> Done<Value> {
        let held = self.held.len();
        loop {
            match self.go_on(base, held) {
                Ok(value) => return Ok(value),
                Err(Throw::Value(value)) => {
                    if !self.catch(&value, base) {
                        return Err(Throw::Value(value));
                    }
                }
                Err(fatal) => {
                    self.frames.truncate(base);
                    return Err(fatal);
                }
            }
        }
    }

    /// Finds the handler for a thrown value in the frames above `base`.
    fn catch(&mut self, value: &Value, base: usize) -> bool {
        while self.frames.len() > base {
            if let Some(frame) = self.frames.last_mut()
                && let Some(handler) = frame.handlers.pop()
            {
                frame.stack.truncate(handler.stack);
                frame.caught.truncate(handler.caught);
                frame.stack.push(value.clone());
                frame.at = handler.target as usize;
                return true;
            }
            self.frames.pop();
        }
        false
    }

    fn go_on(&mut self, base: usize, held: usize) -> Done<Value> {
        loop {
            self.held.truncate(held);
            self.steps += 1;
            if self.steps % STEPS_BETWEEN_CHECKS == 0 {
                self.spend(0)?;
                self.host.interrupted().map_err(|error| Throw::Fatal(Box::new(ScriptError::of_host(error, 0))))?;
            }
            if self.fresh_bytes > self.live_bytes.max(FIRST_COLLECTION) || self.fresh_bytes + self.live_bytes > self.limits.bytes {
                self.collect()?;
            }
            let Some(frame) = self.frames.last_mut() else {
                return Ok(Value::Undefined);
            };
            let op = frame.code.ops.get(frame.at).copied().unwrap_or(Op::Return);
            frame.at += 1;
            match op {
                Op::Constant(at) => {
                    let value = frame.code.constants.get(at as usize).cloned().unwrap_or_default();
                    frame.stack.push(value);
                }
                Op::Null => frame.stack.push(Value::Null),
                Op::Undefined => frame.stack.push(Value::Undefined),
                Op::Unset => frame.stack.push(Value::Unset),
                Op::Boolean(value) => frame.stack.push(Value::Boolean(value)),
                Op::LoadLocal(at) => match frame.slots.get(at as usize) {
                    Some(value) if !matches!(value, Value::Unset) => {
                        let value = value.clone();
                        frame.stack.push(value);
                    }
                    _ => {
                        let name = frame.code.slot_names.get(at as usize).cloned();
                        return Err(self.unassigned(name));
                    }
                },
                Op::StoreLocal(at) => {
                    let value = frame.stack.pop().unwrap_or_default();
                    if let Some(slot) = frame.slots.get_mut(at as usize) {
                        *slot = value;
                    }
                }
                Op::LoadCell(at) => {
                    let name = frame.code.slot_names.get(at as usize).cloned();
                    let cell = frame.slots.get(at as usize).cloned().unwrap_or_default();
                    self.load_cell(&cell, name)?;
                }
                Op::StoreCell(at) => {
                    let value = frame.stack.pop().unwrap_or_default();
                    let cell = frame.slots.get(at as usize).cloned().unwrap_or_default();
                    if let Some(Object::Cell(slot)) = self.object_mut(&cell) {
                        *slot = value;
                    }
                }
                Op::LoadCaptured(at) => {
                    let cell = frame.captured.get(at as usize).map_or(Value::Unset, |at| Value::Object(*at));
                    self.load_cell(&cell, None)?;
                }
                Op::StoreCaptured(at) => {
                    let value = frame.stack.pop().unwrap_or_default();
                    let cell = frame.captured.get(at as usize).map_or(Value::Unset, |at| Value::Object(*at));
                    if let Some(Object::Cell(slot)) = self.object_mut(&cell) {
                        *slot = value;
                    }
                }
                Op::LoadGlobal(at) => {
                    let name = self.name(at);
                    match self.global(&name) {
                        Some(value) => self.push(value),
                        None => {
                            return Err(match self.flavor {
                                Flavor::Python => self.raise("NameError", format!("name '{name}' is not defined")),
                                Flavor::JavaScript => self.raise("ReferenceError", format!("{name} is not defined")),
                            });
                        }
                    }
                }
                Op::StoreGlobal(at) => {
                    let name = self.name(at);
                    let value = self.pop();
                    if matches!(value, Value::Unset) {
                        self.globals.remove(&name);
                    } else {
                        self.globals.insert(name, value);
                    }
                }
                Op::TypeOfGlobal(at) => {
                    let name = self.name(at);
                    let value = self.global(&name).unwrap_or(Value::Undefined);
                    let kind = javascript::type_of(self, &value);
                    self.push(Value::text(kind));
                }
                Op::Fresh(at) => {
                    let is_cell = frame.code.cells.contains(&at);
                    let value = if is_cell { Value::Object(self.heap.add(Object::Cell(Value::Unset))) } else { Value::Unset };
                    self.set_slot(at, value);
                }
                Op::CopyFresh(at) => {
                    if frame.code.cells.contains(&at) {
                        let cell = frame.slots.get(at as usize).cloned().unwrap_or_default();
                        let value = match self.object(&cell) {
                            Some(Object::Cell(value)) => value.clone(),
                            _ => Value::Unset,
                        };
                        let cell = Value::Object(self.heap.add(Object::Cell(value)));
                        self.set_slot(at, cell);
                    }
                }
                Op::Pop => {
                    frame.stack.pop();
                }
                Op::Duplicate => {
                    let value = frame.stack.last().cloned().unwrap_or_default();
                    frame.stack.push(value);
                }
                Op::DuplicateTwo => {
                    let from = frame.stack.len().saturating_sub(2);
                    frame.stack.extend_from_within(from..);
                }
                Op::Swap => {
                    let count = frame.stack.len();
                    if count >= 2 {
                        frame.stack.swap(count - 1, count - 2);
                    }
                }
                Op::RotateThree | Op::RotateFour => {
                    let depth = if op == Op::RotateThree { 3 } else { 4 };
                    let from = frame.stack.len().saturating_sub(depth);
                    if let Some(top) = frame.stack.get_mut(from..) {
                        top.rotate_right(1);
                    }
                }
                Op::Unary(Unary::Not) => {
                    let value = self.pop();
                    let value = self.is_true(&value)?;
                    self.push(Value::Boolean(!value));
                }
                Op::Unary(op) => {
                    let value = self.pop();
                    let value = match self.flavor {
                        Flavor::Python => python::unary(self, op, value)?,
                        Flavor::JavaScript => javascript::unary(self, op, value)?,
                    };
                    self.push(value);
                }
                Op::Binary(op) | Op::Update(op) => {
                    let is_update = matches!(frame.code.ops.get(frame.at - 1), Some(Op::Update(_)));
                    let right = frame.stack.pop().unwrap_or_default();
                    let left = frame.stack.pop().unwrap_or_default();
                    let value = match (op, &left, &right) {
                        (Binary::Add, Value::Float(left), Value::Float(right)) => Value::Float(left + right),
                        (Binary::Subtract, Value::Float(left), Value::Float(right)) => Value::Float(left - right),
                        (Binary::Multiply, Value::Float(left), Value::Float(right)) => Value::Float(left * right),
                        (Binary::Less, Value::Float(left), Value::Float(right)) => Value::Boolean(left < right),
                        (Binary::Less, Value::Integer(left), Value::Integer(right)) => Value::Boolean(left < right),
                        _ => self.binary(op, left, right, is_update)?,
                    };
                    self.push(value);
                }
                Op::ToNumber => {
                    let value = self.pop();
                    let value = javascript::unary(self, Unary::Plus, value)?;
                    self.push(value);
                }
                Op::Jump(target) => frame.at = target as usize,
                Op::JumpIfFalse(target) | Op::JumpIfTrue(target) => {
                    let value = self.pop();
                    if self.is_true(&value)? == matches!(op, Op::JumpIfTrue(_)) {
                        self.jump(target);
                    }
                }
                Op::JumpIfFalseKeep(target) | Op::JumpIfTrueKeep(target) => {
                    let value = self.top();
                    if self.is_true(&value)? == matches!(op, Op::JumpIfTrueKeep(_)) {
                        self.jump(target);
                    } else {
                        self.pop();
                    }
                }
                Op::JumpIfPresentKeep(target) => {
                    if self.top().is_nullish() {
                        self.pop();
                    } else {
                        self.jump(target);
                    }
                }
                Op::JumpIfDefined(target) => {
                    if !matches!(self.pop(), Value::Undefined) {
                        self.jump(target);
                    }
                }
                Op::JumpIfNullish(target) => {
                    if self.top().is_nullish() {
                        self.pop();
                        self.push(Value::Undefined);
                        self.jump(target);
                    }
                }
                Op::JumpIfNullishCall(target) => {
                    let this = self.pop();
                    if self.top().is_nullish() {
                        self.pop();
                        self.push(Value::Undefined);
                        self.jump(target);
                    } else {
                        self.push(this);
                    }
                }
                Op::MakeList(count) => {
                    let values = self.pop_many(count);
                    let value = self.list(values)?;
                    self.push(value);
                }
                Op::MakeTuple(count) => {
                    let values = self.pop_many(count);
                    let value = self.tuple(values)?;
                    self.push(value);
                }
                Op::MakeSet(count) => {
                    let values = self.pop_many(count);
                    let value = self.set_of(values)?;
                    self.push(value);
                }
                Op::ListToTuple | Op::ListToSet => {
                    let list = self.pop();
                    let values = self.values(&list)?;
                    let value = if op == Op::ListToTuple { self.tuple(values)? } else { self.set_of(values)? };
                    self.push(value);
                }
                Op::MakeMap => {
                    let value = match self.flavor {
                        Flavor::Python => self.add(Object::Map(Table::default()))?,
                        Flavor::JavaScript => self.add(Object::Instance(Instance::default()))?,
                    };
                    self.push(value);
                }
                Op::MapInsert => {
                    let value = self.pop();
                    let key = self.pop();
                    let map = self.top();
                    self.held.extend([key.clone(), value.clone()]);
                    self.map_insert(&map, &key, value)?;
                }
                Op::MapSpread => {
                    let from = self.pop();
                    let map = self.top();
                    self.held.push(from.clone());
                    self.map_spread(&map, &from)?;
                }
                Op::MapGetter(at) => {
                    let name = self.name(at);
                    let function = self.pop();
                    let map = self.top();
                    if let Some(Object::Instance(instance)) = self.object_mut(&map) {
                        instance.fields.set_named(&name, property(function));
                    }
                }
                Op::MapWithout(count) => {
                    let keys = self.pop_many(count);
                    let from = self.pop();
                    let map = self.add(Object::Instance(Instance::default()))?;
                    self.map_spread(&map, &from)?;
                    for key in keys {
                        let name = self.text_of(&key)?;
                        if let Some(Object::Instance(instance)) = self.object_mut(&map) {
                            instance.fields.remove(&Key::Text(Rc::from(name)));
                        }
                    }
                    self.push(map);
                }
                Op::ListPush => {
                    let value = self.pop();
                    let list = self.top();
                    self.charge(size_of::<Value>())?;
                    if let Some(Object::List(values)) = self.object_mut(&list) {
                        values.push(value);
                    }
                }
                Op::ListSpread => {
                    let from = self.pop();
                    let list = self.top();
                    self.held.push(from.clone());
                    let more = self.values(&from)?;
                    if let Some(Object::List(values)) = self.object_mut(&list) {
                        values.extend(more);
                    }
                }
                Op::SetAdd => {
                    let value = self.pop();
                    let set = self.top();
                    self.held.push(value.clone());
                    let key = self.key(&value)?;
                    self.charge(size_of::<Value>() * 5)?;
                    if let Some(Object::Set(entries)) = self.object_mut(&set) {
                        entries.insert(key, value, Value::Null);
                    }
                }
                Op::LoadAttribute(at) => {
                    let name = self.name(at);
                    let object = self.pop();
                    self.held.push(object.clone());
                    let value = self.attribute(&object, &name)?;
                    self.push(value);
                }
                Op::StoreAttribute(at) => {
                    let name = self.name(at);
                    let value = self.pop();
                    let object = self.pop();
                    self.held.extend([object.clone(), value.clone()]);
                    self.charge(size_of::<Value>())?;
                    match self.flavor {
                        Flavor::Python => python::set_attribute(self, &object, &name, value.clone())?,
                        Flavor::JavaScript => javascript::set_attribute(self, &object, &name, value.clone())?,
                    }
                    self.push(value);
                }
                Op::DeleteAttribute(at) => {
                    let name = self.name(at);
                    let object = self.pop();
                    match self.flavor {
                        Flavor::Python => python::delete_attribute(self, &object, &name)?,
                        Flavor::JavaScript => javascript::delete_index(self, &object, &Value::Text(name))?,
                    }
                    self.push(Value::Boolean(true));
                }
                Op::LoadIndex => {
                    let key = self.pop();
                    let object = self.pop();
                    self.held.extend([object.clone(), key.clone()]);
                    let value = self.index(&object, &key)?;
                    self.push(value);
                }
                Op::StoreIndex => {
                    let value = self.pop();
                    let key = self.pop();
                    let object = self.pop();
                    self.held.extend([object.clone(), key.clone(), value.clone()]);
                    self.charge(size_of::<Value>() * 2)?;
                    match self.flavor {
                        Flavor::Python => python::set_index(self, &object, &key, value.clone())?,
                        Flavor::JavaScript => javascript::set_index(self, &object, &key, value.clone())?,
                    }
                    self.push(value);
                }
                Op::DeleteIndex => {
                    let key = self.pop();
                    let object = self.pop();
                    self.held.extend([object.clone(), key.clone()]);
                    match self.flavor {
                        Flavor::Python => python::delete_index(self, &object, &key)?,
                        Flavor::JavaScript => javascript::delete_index(self, &object, &key)?,
                    }
                    self.push(Value::Boolean(true));
                }
                Op::MakeSlice => {
                    let step = self.pop();
                    let end = self.pop();
                    let start = self.pop();
                    let slice = self.add(Object::Slice(start, end, step))?;
                    self.push(slice);
                }
                Op::LoadMethod(at) => {
                    let name = self.name(at);
                    let object = self.pop();
                    self.held.push(object.clone());
                    let (function, this) = self.method(&object, &name)?;
                    self.push(function);
                    self.push(this);
                }
                Op::LoadIndexMethod => {
                    let key = self.pop();
                    let object = self.pop();
                    self.held.push(object.clone());
                    let name: Rc<str> = Rc::from(self.text_of(&key)?);
                    let (function, this) = if matches!(self.object(&object), Some(Object::List(_))) && matches!(key, Value::Float(_)) {
                        (self.index(&object, &key)?, object)
                    } else {
                        self.method(&object, &name)?
                    };
                    self.push(function);
                    self.push(this);
                }
                Op::LoadSuperMethod(at) => {
                    let name = self.name(at);
                    let (this, home) = self.frames.last().map(|frame| (frame.this.clone(), frame.home)).unwrap_or_default();
                    let function = match self.flavor {
                        Flavor::Python => python::super_method(self, home, &name)?,
                        Flavor::JavaScript => javascript::super_method(self, home, &name)?,
                    };
                    self.push(function);
                    self.push(this);
                }
                Op::LoadSuperConstructor => {
                    let this = frame.this.clone();
                    let parent = frame.parent.clone().unwrap_or(Value::Undefined);
                    frame.stack.push(parent);
                    frame.stack.push(this);
                }
                Op::Call(count) => {
                    let values = self.pop_many(count);
                    let this = self.pop();
                    let function = self.pop();
                    self.begin_call(function, this, Arguments::of(values))?;
                }
                Op::CallSpread => {
                    let named = self.pop();
                    let values = self.pop();
                    let this = self.pop();
                    let function = self.pop();
                    let arguments = self.gathered_arguments(&values, &named)?;
                    self.begin_call(function, this, arguments)?;
                }
                Op::New(count) => {
                    let values = self.pop_many(count);
                    let constructor = self.pop();
                    self.held.extend(values.iter().cloned());
                    if let Some(value) = self.begin_construct(&constructor, Arguments::of(values))? {
                        self.push(value);
                    }
                }
                Op::NewSpread => {
                    let named = self.pop();
                    let values = self.pop();
                    let constructor = self.pop();
                    let arguments = self.gathered_arguments(&values, &named)?;
                    if let Some(value) = self.begin_construct(&constructor, arguments)? {
                        self.push(value);
                    }
                }
                Op::InitializeFields => {
                    let (this, home) = (frame.this.clone(), frame.home);
                    let initializer = match home.and_then(|home| self.heap.get(home)) {
                        Some(Object::Instance(prototype)) => prototype.fields.named("*fields*").cloned(),
                        _ => None,
                    };
                    if let Some(initializer) = initializer {
                        self.call(&initializer, this, Arguments::default())?;
                    }
                }
                Op::MakeFunction(at, defaults) => {
                    let Some(code) = frame.code.functions.get(at as usize).cloned() else {
                        continue;
                    };
                    let captured = code
                        .captures
                        .iter()
                        .filter_map(|capture| match capture {
                            Capture::Local(slot) => match frame.slots.get(*slot as usize) {
                                Some(Value::Object(cell)) => Some(*cell),
                                _ => None,
                            },
                            Capture::Captured(at) => frame.captured.get(*at as usize).copied(),
                        })
                        .collect();
                    let from = frame.stack.len().saturating_sub(defaults as usize);
                    let function = Function {
                        captured,
                        defaults: frame.stack.split_off(from),
                        this: code.is_arrow.then(|| frame.this.clone()),
                        home: if code.is_arrow { frame.home } else { None },
                        parent: None,
                        prototype: None,
                        fields: Table::default(),
                        code,
                    };
                    let value = self.add(Object::Function(Box::new(function)))?;
                    self.push(value);
                }
                Op::MakeClass(at) => {
                    let name = self.name(at);
                    self.make_class(name)?;
                }
                Op::ClassMember(at, kind) => {
                    let name = self.name(at);
                    let member = self.pop();
                    let class = self.top();
                    self.add_member(&class, &name, kind, member);
                }
                Op::This => {
                    let this = match &frame.this {
                        Value::Unset => Value::Undefined,
                        this => this.clone(),
                    };
                    frame.stack.push(this);
                }
                Op::Arguments => {
                    let given = frame.given.clone().unwrap_or_default();
                    let value = self.list(given)?;
                    self.push(value);
                }
                Op::MakePattern(source, flags) => {
                    let (source, flags) = (self.name(source), self.name(flags));
                    let value = self.pattern(&source, &flags)?;
                    self.push(value);
                }
                Op::Iterate => {
                    let value = self.pop();
                    self.held.push(value.clone());
                    let iterator = self.iterate(&value)?;
                    self.push(iterator);
                }
                Op::IterateKeys => {
                    let value = self.pop();
                    let keys = javascript::enumerable_keys(self, &value)?;
                    let iterator = self.add(Object::Iterator(Iteration::Values { values: keys, at: 0 }))?;
                    self.push(iterator);
                }
                Op::NextOr(target) => {
                    let iterator = self.top();
                    match self.next(&iterator)? {
                        Some(value) => self.push(value),
                        None => {
                            self.pop();
                            self.jump(target);
                        }
                    }
                }
                Op::Unpack(count) => self.unpack(count as usize)?,
                Op::UnpackRest(before, after) => self.unpack_rest(before as usize, after as usize)?,
                Op::Join(count) => {
                    let parts = self.pop_many(count);
                    let mut whole = String::new();
                    for part in parts {
                        whole.push_str(part.as_text().unwrap_or_default());
                        self.check_text_bytes(whole.len())?;
                    }
                    let value = self.text(whole)?;
                    self.push(value);
                }
                Op::Format(conversion, has_format) => {
                    let format = if has_format { self.pop() } else { Value::text("") };
                    let value = self.pop();
                    self.held.push(value.clone());
                    let text = match self.flavor {
                        Flavor::Python => python::formatted(self, &value, conversion, format.as_text().unwrap_or_default())?,
                        Flavor::JavaScript => self.text_of(&value)?,
                    };
                    let value = self.text(text)?;
                    self.push(value);
                }
                Op::PushHandler(target) => {
                    let handler = Handler { target, stack: frame.stack.len(), caught: frame.caught.len() };
                    frame.handlers.push(handler);
                }
                Op::PopHandler => {
                    frame.handlers.pop();
                }
                Op::BeginCatch => {
                    let value = frame.stack.pop().unwrap_or_default();
                    frame.caught.push(value);
                }
                Op::LoadCaught => {
                    let value = frame.caught.last().cloned().unwrap_or_default();
                    frame.stack.push(value);
                }
                Op::EndCatch => {
                    frame.caught.pop();
                }
                Op::Matches => {
                    let types = self.pop();
                    let value = self.pop();
                    let matches = python::is_instance(self, &value, &types)?;
                    self.push(Value::Boolean(matches));
                }
                Op::Throw => {
                    let value = frame.stack.pop().unwrap_or_default();
                    self.thrown_line = self.line();
                    let value = match self.flavor {
                        Flavor::Python => python::thrown(self, value)?,
                        Flavor::JavaScript => value,
                    };
                    return Err(Throw::Value(value));
                }
                Op::ThrowAgain => match self.frames.iter().rev().find_map(|frame| frame.caught.last()).cloned() {
                    Some(value) => {
                        if let Some(frame) = self.frames.last_mut() {
                            frame.caught.pop();
                        }
                        return Err(Throw::Value(value));
                    }
                    None => return Err(self.raise("RuntimeError", "No active exception to reraise")),
                },
                Op::ThrowConstant(_) => return Err(self.raise("TypeError", "Assignment to constant variable.")),
                Op::Yield => {
                    let value = frame.stack.pop().unwrap_or_default();
                    self.has_yielded = true;
                    if let Some(frame) = self.frames.pop()
                        && let Some(at) = frame.generator
                        && let Some(Object::Generator(waiting)) = self.heap.get_mut(at)
                    {
                        *waiting = Some(Box::new(frame));
                    }
                    return Ok(value);
                }
                Op::Return => {
                    let value = frame.stack.pop().unwrap_or(Value::Undefined);
                    let constructed = frame.constructed.take();
                    self.frames.pop();
                    let value = match constructed {
                        Some(made) if !matches!(value, Value::Object(_)) => made,
                        _ => value,
                    };
                    if self.frames.len() <= base {
                        return Ok(value);
                    }
                    self.push(value);
                }
                Op::Import(at) => {
                    let name = self.name(at);
                    let module = python::import(self, &name)?;
                    self.push(module);
                }
                Op::FailAssertion => {
                    let message = match self.pop() {
                        Value::Unset => String::new(),
                        value => self.text_of(&value)?,
                    };
                    return Err(self.raise("AssertionError", message));
                }
                Op::Enter => {
                    let manager = self.pop();
                    self.held.push(manager.clone());
                    let value = self.call_named(&manager, "__enter__", Vec::new())?;
                    self.push(value);
                }
                Op::Exit(slot) => {
                    let manager = self.slot_value(slot);
                    self.call_named(&manager, "__exit__", vec![Value::Null, Value::Null, Value::Null])?;
                }
                Op::ExitThrown(slot) => {
                    let manager = self.slot_value(slot);
                    let thrown = self.frames.last().and_then(|frame| frame.caught.last()).cloned().unwrap_or_default();
                    let kind = python::class_of(self, &thrown);
                    let answer = self.call_named(&manager, "__exit__", vec![kind, thrown, Value::Null])?;
                    let is_handled = self.is_true(&answer)?;
                    self.push(Value::Boolean(is_handled));
                }
            }
        }
    }

    fn begin_call(&mut self, function: Value, this: Value, arguments: Arguments) -> Done<()> {
        self.held.extend(arguments.values.iter().chain(arguments.named.iter().map(|(_, value)| value)).cloned());
        self.held.extend([function.clone(), this.clone()]);
        if let Some(value) = self.enter(&function, this, arguments)? {
            self.push(value);
        }
        Ok(())
    }

    fn gathered_arguments(&mut self, values: &Value, named: &Value) -> Done<Arguments> {
        let values = self.values(values)?;
        let mut arguments = Arguments::of(values);
        if let Some(Object::Map(table) | Object::Instance(Instance { fields: table, .. })) = self.object(named) {
            for (key, _, value) in table.iter() {
                if let Key::Text(name) = key {
                    arguments.named.push((Rc::clone(name), value.clone()));
                }
            }
        }
        Ok(arguments)
    }

    fn set_slot(&mut self, at: u32, value: Value) {
        if let Some(slot) = self.frames.last_mut().and_then(|frame| frame.slots.get_mut(at as usize)) {
            *slot = value;
        }
    }

    fn slot_value(&self, at: u32) -> Value {
        self.frames.last().and_then(|frame| frame.slots.get(at as usize)).cloned().unwrap_or_default()
    }

    fn load_cell(&mut self, cell: &Value, name: Option<Rc<str>>) -> Done<()> {
        match self.object(cell) {
            Some(Object::Cell(value)) if !matches!(value, Value::Unset) => {
                let value = value.clone();
                self.push(value);
                Ok(())
            }
            _ => Err(self.unassigned(name)),
        }
    }

    fn unassigned(&mut self, name: Option<Rc<str>>) -> Throw {
        let name = name.as_deref().filter(|name| !name.is_empty()).unwrap_or("variable").to_owned();
        match self.flavor {
            Flavor::Python => {
                self.raise("UnboundLocalError", format!("cannot access local variable '{name}' where it is not associated with a value"))
            }
            Flavor::JavaScript => self.raise("ReferenceError", format!("Cannot access '{name}' before initialization")),
        }
    }

    fn global(&mut self, name: &Rc<str>) -> Option<Value> {
        if let Some(value) = self.globals.get(name) {
            return Some(value.clone());
        }
        match self.flavor {
            Flavor::Python => python::builtin(self, name),
            Flavor::JavaScript => javascript::builtin(self, name),
        }
    }

    pub(crate) fn set_of(&mut self, values: Vec<Value>) -> Done<Value> {
        let mut table = Table::default();
        for value in values {
            let key = self.key(&value)?;
            table.insert(key, value, Value::Null);
        }
        self.add(Object::Set(table))
    }

    fn map_insert(&mut self, map: &Value, key: &Value, value: Value) -> Done<()> {
        self.charge(size_of::<Value>() * 5)?;
        if self.flavor == Flavor::JavaScript {
            let name: Rc<str> = Rc::from(self.text_of(key)?);
            if let Value::Object(function) = &value
                && let Value::Object(home) = map
                && let Some(Object::Function(function)) = self.heap.get_mut(*function)
                && function.home.is_none()
            {
                function.home = Some(*home);
            }
            if let Some(Object::Instance(instance)) = self.object_mut(map) {
                instance.fields.set_named(&name, value);
            }
            return Ok(());
        }
        let hashed = self.key(key)?;
        if let Some(Object::Map(table)) = self.object_mut(map) {
            table.insert(hashed, key.clone(), value);
        }
        Ok(())
    }

    fn map_spread(&mut self, map: &Value, from: &Value) -> Done<()> {
        match self.flavor {
            Flavor::JavaScript => {
                for key in javascript::own_keys(self, from) {
                    let value = self.index(from, &key)?;
                    self.map_insert(map, &key, value)?;
                }
            }
            Flavor::Python => {
                let entries: Vec<(Value, Value)> = match self.object(from) {
                    Some(Object::Map(table)) => table.iter().map(|(_, key, value)| (key.clone(), value.clone())).collect(),
                    _ => {
                        let kind = python::type_name(self, from);
                        return Err(self.raise("TypeError", format!("'{kind}' object is not a mapping")));
                    }
                };
                for (key, value) in entries {
                    self.map_insert(map, &key, value)?;
                }
            }
        }
        Ok(())
    }

    fn make_class(&mut self, name: Rc<str>) -> Done<()> {
        let constructor = self.pop();
        let parent = self.pop();
        self.held.extend([constructor.clone(), parent.clone()]);
        if self.flavor == Flavor::Python {
            let parent = match (&parent, self.object(&parent)) {
                (Value::Object(at), Some(Object::Class(_))) => Some(*at),
                (Value::Unset | Value::Builtin("object"), _) => None,
                _ => return Err(self.raise("TypeError", "a class can only extend a class")),
            };
            let class = self.add(Object::Class(Class { name, parent, fields: Table::default() }))?;
            self.push(class);
            return Ok(());
        }
        let above = match &parent {
            Value::Unset | Value::Null => None,
            parent => Some(javascript::prototype_of_constructor(self, parent)?),
        };
        let prototype = self.add(Object::Instance(Instance { parent: above, ..Instance::default() }))?;
        let Value::Object(home) = prototype else {
            return Ok(());
        };
        if let Some(Object::Instance(instance)) = self.heap.get_mut(home) {
            instance.fields.set_named("constructor", constructor.clone());
        }
        if let Some(Object::Function(function)) = self.object_mut(&constructor) {
            function.prototype = Some(home);
            function.home = Some(home);
            function.parent = Some(parent).filter(|parent| !matches!(parent, Value::Unset));
            function.fields.set_named("name", Value::Text(name));
        }
        self.push(constructor);
        Ok(())
    }

    fn add_member(&mut self, class: &Value, name: &str, kind: MemberKind, member: Value) {
        let Value::Object(at) = class else {
            return;
        };
        let home = match self.heap.get(*at) {
            Some(Object::Function(function)) => function.prototype.unwrap_or(*at),
            _ => *at,
        };
        let inner = match &member {
            Value::Method(bound) => bound.0.clone(),
            other => other.clone(),
        };
        if let Some(Object::Function(function)) = self.object_mut(&inner) {
            function.home = Some(home);
        }
        let (target, name, member) = match kind {
            MemberKind::Method => (home, name.to_owned(), member),
            MemberKind::Getter => (home, name.to_owned(), property(member)),
            MemberKind::Setter => (home, format!("*set*{name}"), member),
            MemberKind::Fields => (home, "*fields*".to_owned(), member),
            MemberKind::Static => (*at, name.to_owned(), member),
            MemberKind::StaticGetter => (*at, name.to_owned(), property(member)),
        };
        match self.heap.get_mut(target) {
            Some(Object::Instance(Instance { fields, .. }) | Object::Class(Class { fields, .. })) => fields.set_named(&name, member),
            Some(Object::Function(function)) => function.fields.set_named(&name, member),
            _ => {}
        }
    }

    /// A regular expression of JavaScript, with its flags.
    pub(crate) fn pattern(&mut self, source: &Rc<str>, flags: &Rc<str>) -> Done<Value> {
        let mut options = Options::default();
        for flag in flags.chars() {
            match flag {
                'i' => options.ignore_case = true,
                'm' => options.multiline = true,
                's' => options.dot_all = true,
                'g' | 'u' | 'y' | 'd' | 'v' => {}
                _ => return Err(self.raise("SyntaxError", format!("Invalid flags supplied to RegExp constructor '{flags}'"))),
            }
        }
        match Pattern::new(source, options) {
            Ok(pattern) => {
                self.add(Object::Pattern { pattern: Rc::new(pattern), source: Rc::clone(source), flags: Rc::clone(flags), last: 0 })
            }
            Err(message) => Err(self.raise("SyntaxError", format!("Invalid regular expression: /{source}/: {message}"))),
        }
    }

    fn unpack(&mut self, count: usize) -> Done<()> {
        let value = self.pop();
        self.held.push(value.clone());
        if self.flavor == Flavor::JavaScript {
            let mut values = Vec::with_capacity(count);
            let iterator = self.iterate(&value)?;
            while values.len() < count {
                match self.next(&iterator)? {
                    Some(value) => values.push(value),
                    None => break,
                }
            }
            values.resize(count, Value::Undefined);
            values.into_iter().rev().for_each(|value| self.push(value));
            return Ok(());
        }
        let values = self.values(&value)?;
        if values.len() < count {
            let message = format!("not enough values to unpack (expected {count}, got {})", values.len());
            return Err(self.raise("ValueError", message));
        }
        if values.len() > count {
            return Err(self.raise("ValueError", format!("too many values to unpack (expected {count})")));
        }
        values.into_iter().rev().for_each(|value| self.push(value));
        Ok(())
    }

    fn unpack_rest(&mut self, before: usize, after: usize) -> Done<()> {
        let value = self.pop();
        self.held.push(value.clone());
        let mut values = self.values(&value)?;
        if values.len() < before + after {
            if self.flavor == Flavor::Python {
                let message = format!("not enough values to unpack (expected at least {}, got {})", before + after, values.len());
                return Err(self.raise("ValueError", message));
            }
            values.resize(before + after, Value::Undefined);
        }
        let last = values.split_off(values.len() - after);
        let middle = values.split_off(before);
        let middle = self.list(middle)?;
        last.into_iter().rev().for_each(|value| self.push(value));
        self.push(middle);
        values.into_iter().rev().for_each(|value| self.push(value));
        Ok(())
    }
}

/// A function that is called when the attribute it stands for is read.
pub(crate) fn property(function: Value) -> Value {
    Value::Method(Rc::new((function, Rc::from("*property*"))))
}

fn data_bytes(data: &Data) -> usize {
    let inner = match data {
        Data::Text(text) | Data::Decimal(text) => text.len(),
        Data::Bytes(bytes) => bytes.len(),
        Data::List(items) => items.iter().map(data_bytes).sum(),
        Data::Map(entries) => entries.iter().map(|(name, value)| name.len() + data_bytes(value)).sum(),
        _ => 0,
    };
    inner + size_of::<Data>()
}
