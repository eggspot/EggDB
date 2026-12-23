//! Lua, for functions written the way PL/Lua's are, on the interpreter that runs Redis's scripts.

use crate::{
    Argument, Data, Host, HostError, Invocation, Limits, Outcome, QueryAnswer, QueryRequest, ScriptError, Severity, Shared,
};
use eggdb_lua::{Function, Interpreter, Native, TableRef, Unwind, Value};

const MOST_NESTING: usize = 100;
const LARGEST_WHOLE_NUMBER: f64 = 9_007_199_254_740_992.0;
const PLAN_KEY: &str = "\0plan";
const FAILED_COMMIT: &str = "2D000";

/// The words of Lua 5.1 that name no variable.
const KEYWORDS: [&str; 21] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local", "nil", "not", "or",
    "repeat", "return", "then", "true", "until", "while",
];

type Answer = Result<Vec<Value>, Unwind>;

/// The database as the Lua interpreter's host.
struct Session<'h> {
    host: &'h mut dyn Host,
    raised: Option<(String, HostError)>,
    plans: Vec<(String, Vec<String>)>,
    rows: Vec<Data>,
    returns_set: bool,
    row_bytes: usize,
    limits: Limits,
}

fn raise<T>(line: u32, message: impl AsRef<str>) -> Result<T, Unwind> {
    Err(Unwind::Error(Value::string(message.as_ref()), line))
}

fn text_of(value: &Value) -> String {
    match value {
        Value::Nil => "nil".to_owned(),
        Value::Boolean(flag) => flag.to_string(),
        other => other.to_bytes().map_or_else(|| other.type_name().to_owned(), |bytes| String::from_utf8_lossy(&bytes).into_owned()),
    }
}

fn table_of(entries: impl IntoIterator<Item = (Value, Value)>) -> TableRef {
    let table = TableRef::new();
    for (key, value) in entries {
        let _ = table.set(key, value);
    }
    table
}

/// The host's value as one of Lua's. NULL is `nil`, and so a missing entry of a table.
fn value_of(data: &Data) -> Value {
    match data {
        Data::Null | Data::Code(_) => Value::Nil,
        Data::Boolean(flag) => Value::Boolean(*flag),
        Data::Integer(number) if number.unsigned_abs() as f64 <= LARGEST_WHOLE_NUMBER => Value::Number(*number as f64),
        Data::Integer(number) => Value::string(number.to_string()),
        Data::Float(number) => Value::Number(*number),
        Data::Decimal(text) => match text.parse::<f64>() {
            Ok(number) if eggdb_lua::number_text(number) == *text => Value::Number(number),
            _ => Value::string(text),
        },
        Data::Text(text) | Data::Moment(_, text) => Value::string(text),
        Data::Bytes(bytes) => Value::string(bytes),
        Data::List(items) => {
            let numbered = items.iter().enumerate().map(|(at, item)| (Value::Number((at + 1) as f64), value_of(item)));
            Value::Table(table_of(numbered))
        }
        Data::Map(entries) => Value::Table(table_of(entries.iter().map(|(name, value)| (Value::string(name), value_of(value))))),
    }
}

/// Lua's value as one of the host's: a table with the keys 1 to n is a list, any other a map.
fn data_of(value: &Value, nesting: usize) -> Result<Data, String> {
    if nesting > MOST_NESTING {
        return Err("the value nests too deeply".to_owned());
    }
    Ok(match value {
        Value::Nil => Data::Null,
        Value::Boolean(flag) => Data::Boolean(*flag),
        Value::Number(number) if number.fract() == 0.0 && number.abs() <= LARGEST_WHOLE_NUMBER => Data::Integer(*number as i64),
        Value::Number(number) => Data::Float(*number),
        Value::String(bytes) => match std::str::from_utf8(bytes) {
            Ok(text) => Data::Text(text.to_owned()),
            Err(_) => Data::Bytes(bytes.to_vec()),
        },
        Value::Table(table) => {
            let pairs = table.pairs();
            let is_list = !pairs.is_empty() && pairs.len() == table.length();
            if is_list {
                Data::List(pairs.iter().map(|(_, item)| data_of(item, nesting + 1)).collect::<Result<_, _>>()?)
            } else {
                let entries = pairs.iter().map(|(key, item)| Ok((text_of(key), data_of(item, nesting + 1)?)));
                Data::Map(entries.collect::<Result<_, String>>()?)
            }
        }
        Value::Function(_) => return Err("a function has no value in SQL".to_owned()),
    })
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

impl Session<'_> {
    fn failed<T>(&mut self, error: HostError, line: u32) -> Result<T, Unwind> {
        let message = error.message.clone();
        let is_final = error.is_final;
        self.raised = Some((message.clone(), error));
        if is_final { Err(Unwind::Kill(message)) } else { raise(line, message) }
    }

    /// Runs one statement in a subtransaction, so that a `pcall` around it leaves nothing behind.
    fn query(&mut self, sql: &str, types: &[String], arguments: &[Value], line: u32) -> Result<QueryAnswer, Unwind> {
        let mut data = Vec::with_capacity(arguments.len());
        for argument in arguments {
            match data_of(argument, 0) {
                Ok(argument) => data.push(argument),
                Err(message) => return raise(line, message),
            }
        }
        if let Err(error) = self.host.begin_subtransaction() {
            return self.failed(error, line);
        }
        let answer = self.host.query(&QueryRequest { sql, arguments: &data, types, limit: None });
        let ended = self.host.end_subtransaction(answer.is_ok());
        match answer.and_then(|answer| ended.map(|()| answer)) {
            Ok(answer) => Ok(answer),
            Err(error) => self.failed(error, line),
        }
    }

    fn plan(&self, value: Option<&Value>, line: u32) -> Result<(String, Vec<String>), Unwind> {
        let number = match value {
            Some(Value::Table(plan)) => plan.get(&Value::string(PLAN_KEY)).to_number(),
            _ => None,
        };
        match number.and_then(|number| self.plans.get(number as usize)) {
            Some(plan) => Ok(plan.clone()),
            None => raise(line, "a prepared statement expected"),
        }
    }

    fn report(&mut self, severity: Severity, message: String) {
        self.host.report(severity, &HostError { message, ..HostError::default() });
    }

    fn end_transaction(&mut self, line: u32) -> Answer {
        let message = "invalid transaction termination".to_owned();
        self.failed(HostError { sqlstate: FAILED_COMMIT.to_owned(), message, ..HostError::default() }, line)
    }
}

fn rows_table(answer: &QueryAnswer) -> TableRef {
    let columns = answer.columns.as_deref().unwrap_or_default();
    let rows = answer.rows.iter().enumerate().map(|(at, row)| {
        let fields = columns.iter().zip(row).map(|(name, value)| (Value::string(name), value_of(value)));
        (Value::Number((at + 1) as f64), Value::Table(table_of(fields)))
    });
    table_of(rows)
}

/// A statement's rows as a table, or the count of rows it changed.
fn result_of(answer: &QueryAnswer) -> Vec<Value> {
    match &answer.columns {
        Some(_) => vec![Value::Table(rows_table(answer))],
        None => vec![Value::Number(answer.processed as f64)],
    }
}

fn iterator_over(answer: &QueryAnswer) -> Vec<Value> {
    let state = table_of([(Value::string("rows"), Value::Table(rows_table(answer))), (Value::string("at"), Value::Number(0.0))]);
    vec![Value::Function(Function::Native(next_row, "next_row")), Value::Table(state), Value::Nil]
}

impl eggdb_lua::Host for Session<'_> {
    fn command(&mut self, _arguments: &[Vec<u8>]) -> eggdb_lua::Reply {
        eggdb_lua::Reply::Error(b"ERR a function has no key-value server to call".to_vec())
    }

    fn call(&mut self, name: &'static str, arguments: Vec<Value>, line: u32) -> Answer {
        if let Err(error) = self.host.interrupted() {
            return self.failed(error, line);
        }
        match (name, arguments.as_slice()) {
            ("execute", [sql, values @ ..]) => Ok(result_of(&self.query(&text_of(sql), &[], values, line)?)),
            ("rows", [sql, values @ ..]) => Ok(iterator_over(&self.query(&text_of(sql), &[], values, line)?)),
            ("prepare", [sql, rest @ ..]) => {
                let sql = text_of(sql);
                if let Err(error) = self.host.check_query(&sql) {
                    return self.failed(error, line);
                }
                let types = match rest.first() {
                    Some(Value::Table(types)) => types.pairs().iter().map(|(_, name)| text_of(name)).collect(),
                    _ => Vec::new(),
                };
                let plan = table_of([
                    (Value::string(PLAN_KEY), Value::Number(self.plans.len() as f64)),
                    (Value::string("execute"), Value::Function(Function::Native(plan_execute, "execute"))),
                    (Value::string("rows"), Value::Function(Function::Native(plan_rows, "rows"))),
                    (Value::string("numargs"), Value::Function(Function::Native(plan_numargs, "numargs"))),
                    (Value::string("argtype"), Value::Function(Function::Native(plan_argtype, "argtype"))),
                ]);
                self.plans.push((sql, types));
                Ok(vec![Value::Table(plan)])
            }
            ("plan_execute" | "plan_rows", [plan, values @ ..]) => {
                let (sql, types) = self.plan(Some(plan), line)?;
                let answer = self.query(&sql, &types, values, line)?;
                Ok(if name == "plan_rows" { iterator_over(&answer) } else { result_of(&answer) })
            }
            ("plan_numargs", [plan]) => Ok(vec![Value::Number(self.plan(Some(plan), line)?.1.len() as f64)]),
            ("plan_argtype", [plan, number]) => {
                let (_, types) = self.plan(Some(plan), line)?;
                let at = number.to_number().unwrap_or(0.0) - 1.0;
                Ok(vec![types.get(at as usize).filter(|_| at >= 0.0).map_or(Value::Nil, Value::string)])
            }
            ("elog", [level, words @ ..]) => {
                let message = words.iter().map(text_of).collect::<Vec<_>>().join(" ");
                let severity = match text_of(level).to_ascii_lowercase().as_str() {
                    "debug" => Severity::Debug,
                    "log" => Severity::Log,
                    "info" => Severity::Info,
                    "notice" => Severity::Notice,
                    "warning" => Severity::Warning,
                    "error" => return raise(line, message),
                    other => return raise(line, format!("unknown message level \"{other}\"")),
                };
                self.report(severity, message);
                Ok(Vec::new())
            }
            ("print", words) => {
                let message = words.iter().map(text_of).collect::<Vec<_>>().join("\t");
                self.report(Severity::Info, message);
                Ok(Vec::new())
            }
            ("yield", values) => {
                if !self.returns_set {
                    return raise(line, "attempt to yield from outside a coroutine");
                }
                let row = match values {
                    [value] => data_of(value, 0),
                    values => values.iter().map(|value| data_of(value, 0)).collect::<Result<_, _>>().map(Data::List),
                };
                let row = row.or_else(|message| raise(line, message))?;
                self.row_bytes = self.row_bytes.saturating_add(size_of_data(&row));
                if self.row_bytes > self.limits.bytes {
                    return Err(Unwind::Kill("the function returns too many rows to hold in memory".to_owned()));
                }
                self.rows.push(row);
                Ok(Vec::new())
            }
            ("quote_literal", [text]) => Ok(vec![Value::string(crate::quote_literal(&text_of(text)))]),
            ("quote_ident", [name]) => Ok(vec![Value::string(crate::quote_ident(&text_of(name)))]),
            ("quote_nullable", [Value::Nil] | []) => Ok(vec![Value::string("NULL")]),
            ("quote_nullable", [text]) => Ok(vec![Value::string(crate::quote_literal(&text_of(text)))]),
            ("begin", _) => match self.host.begin_subtransaction() {
                Ok(()) => Ok(Vec::new()),
                Err(error) => self.failed(error, line),
            },
            ("end", [keeps]) => match self.host.end_subtransaction(keeps.truthy()) {
                Ok(()) => Ok(Vec::new()),
                Err(error) => self.failed(error, line),
            },
            ("stack", _) => match self.host.check_stack() {
                Ok(()) => Ok(Vec::new()),
                Err(error) => self.failed(error, line),
            },
            ("time", _) => Ok(vec![Value::Number(self.host.now().floor())]),
            ("clock", _) => Ok(vec![Value::Number(self.host.now())]),
            ("random", limits) => {
                let random = self.host.random();
                let (low, high) = match limits {
                    [] => return Ok(vec![Value::Number(random)]),
                    [high] => (1.0, high.to_number().unwrap_or(1.0)),
                    [low, high, ..] => (low.to_number().unwrap_or(1.0), high.to_number().unwrap_or(1.0)),
                };
                if low > high {
                    return raise(line, "bad argument #1 to 'random' (interval is empty)");
                }
                Ok(vec![Value::Number(low + (random * (high - low + 1.0)).floor())])
            }
            ("end_transaction", _) => self.end_transaction(line),
            _ => raise(line, format!("wrong number of arguments to '{name}'")),
        }
    }
}

macro_rules! host_functions {
    ($($function:ident => $name:literal),* $(,)?) => {
        $(fn $function(_: &mut Interpreter, host: &mut dyn eggdb_lua::Host, arguments: Vec<Value>, line: u32) -> Answer {
            host.call($name, arguments, line)
        })*
    };
}

host_functions! {
    execute => "execute",
    rows => "rows",
    prepare => "prepare",
    plan_execute => "plan_execute",
    plan_rows => "plan_rows",
    plan_numargs => "plan_numargs",
    plan_argtype => "plan_argtype",
    elog => "elog",
    print => "print",
    yield_row => "yield",
    quote_literal => "quote_literal",
    quote_ident => "quote_ident",
    quote_nullable => "quote_nullable",
    time => "time",
    clock => "clock",
    random => "random",
    end_transaction => "end_transaction",
}

fn message(level: &str, host: &mut dyn eggdb_lua::Host, mut arguments: Vec<Value>, line: u32) -> Answer {
    arguments.insert(0, Value::string(level));
    host.call("elog", arguments, line)
}

macro_rules! message_functions {
    ($($function:ident => $level:literal),* $(,)?) => {
        $(fn $function(_: &mut Interpreter, host: &mut dyn eggdb_lua::Host, arguments: Vec<Value>, line: u32) -> Answer {
            message($level, host, arguments, line)
        })*
    };
}

message_functions! {
    debug => "debug",
    log => "log",
    info => "info",
    notice => "notice",
    warning => "warning",
}

fn ignore(_: &mut Interpreter, _: &mut dyn eggdb_lua::Host, _: Vec<Value>, _: u32) -> Answer {
    Ok(Vec::new())
}

fn next_row(_: &mut Interpreter, _: &mut dyn eggdb_lua::Host, arguments: Vec<Value>, line: u32) -> Answer {
    let Some(Value::Table(state)) = arguments.first() else { return raise(line, "a row iterator expected") };
    let at = state.get(&Value::string("at")).to_number().unwrap_or(0.0) + 1.0;
    let _ = state.set(Value::string("at"), Value::Number(at));
    Ok(vec![match state.get(&Value::string("rows")) {
        Value::Table(rows) => rows.get(&Value::Number(at)),
        _ => Value::Nil,
    }])
}

/// `pcall` whose changes to the database are undone when the function fails.
fn protected_call(interpreter: &mut Interpreter, host: &mut dyn eggdb_lua::Host, arguments: Vec<Value>, line: u32) -> Answer {
    let mut arguments = arguments.into_iter();
    let Some(function) = arguments.next() else { return raise(line, "bad argument #1 to 'pcall' (value expected)") };
    host.call("stack", Vec::new(), line)?;
    host.call("begin", Vec::new(), line)?;
    let result = interpreter.call(&function, arguments.collect(), host, line);
    host.call("end", vec![Value::Boolean(result.is_ok())], line)?;
    match result {
        Ok(mut values) => {
            values.insert(0, Value::Boolean(true));
            Ok(values)
        }
        Err(Unwind::Error(value, _)) => Ok(vec![Value::Boolean(false), without_place(value)]),
        Err(kill) => Err(kill),
    }
}

/// `xpcall`: as `pcall`, with a function that makes the error what the caller gets.
fn handled_call(interpreter: &mut Interpreter, host: &mut dyn eggdb_lua::Host, mut arguments: Vec<Value>, line: u32) -> Answer {
    if arguments.len() < 2 {
        return raise(line, "bad argument #2 to 'xpcall' (value expected)");
    }
    let handler = arguments.remove(1);
    let mut values = protected_call(interpreter, host, arguments, line)?;
    if values.first().is_some_and(Value::truthy) {
        return Ok(values);
    }
    let error = values.split_off(1);
    let mut handled = interpreter.call(&handler, error, host, line)?;
    handled.insert(0, Value::Boolean(false));
    Ok(handled)
}

/// Drops the script's name and line that `error` puts before a message.
fn without_place(value: Value) -> Value {
    match &value {
        Value::String(bytes) => match std::str::from_utf8(bytes).ok().and_then(split_place) {
            Some((_, message)) => Value::string(message),
            None => value,
        },
        _ => value,
    }
}

/// `user_script:<line>: <message>` as the line and the message.
fn split_place(text: &str) -> Option<(u32, &str)> {
    let (line, message) = text.strip_prefix("user_script:")?.split_once(": ")?;
    Some((line.parse().ok()?, message))
}

fn library(interpreter: &mut Interpreter, functions: &[(&'static str, Native)]) -> TableRef {
    let table = TableRef::new();
    for (name, native) in functions {
        interpreter.register(&table, name, *native);
    }
    table
}

fn install(interpreter: &mut Interpreter) {
    let database = library(
        interpreter,
        &[
            ("execute", execute as Native),
            ("rows", rows),
            ("prepare", prepare),
            ("elog", elog),
            ("debug", debug),
            ("log", log),
            ("info", info),
            ("notice", notice),
            ("warning", warning),
            ("quote_literal", quote_literal),
            ("quote_ident", quote_ident),
            ("quote_nullable", quote_nullable),
            ("commit", end_transaction),
            ("rollback", end_transaction),
        ],
    );
    let coroutine = library(interpreter, &[("yield", yield_row as Native)]);
    let clocks = library(interpreter, &[("time", time as Native), ("clock", clock)]);
    for (name, table) in [("spi", &database), ("server", &database), ("coroutine", &coroutine), ("os", &clocks)] {
        interpreter.set_global(name, Value::Table(table.clone()));
    }
    let globals = interpreter.globals().clone();
    for (name, native) in [("print", print as Native), ("pcall", protected_call), ("xpcall", handled_call), ("subtransaction", protected_call)] {
        interpreter.register(&globals, name, native);
    }
    if let Value::Table(math) = globals.get(&Value::string("math")) {
        interpreter.register(&math, "random", random);
        interpreter.register(&math, "randomseed", ignore);
    }
}

fn is_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
        && !KEYWORDS.contains(&name)
}

/// The body with its named arguments as local variables, on the body's first line.
fn chunk(source: &str, arguments: &[Argument]) -> String {
    let names: Vec<String> = arguments
        .iter()
        .enumerate()
        .map(|(at, argument)| argument.name.clone().filter(|name| is_name(name)).unwrap_or_else(|| format!("_argument_{}", at + 1)))
        .collect();
    if names.is_empty() { source.to_owned() } else { format!("local {} = ... {source}", names.join(", ")) }
}

fn failure(error: eggdb_lua::LuaError) -> ScriptError {
    let (line, message) = match split_place(&error.message) {
        Some((line, message)) => (line, message.to_owned()),
        None => (error.line, error.message.clone()),
    };
    match error.kind {
        eggdb_lua::LuaErrorKind::Syntax => ScriptError::syntax(line, message),
        eggdb_lua::LuaErrorKind::Runtime => match message.strip_prefix("ERR the script ") {
            Some(what) => ScriptError::limit(line, format!("the function {what}")),
            None => ScriptError::raised(line, message),
        },
    }
}

pub(crate) fn check(source: &str) -> Result<(), ScriptError> {
    eggdb_lua::check_syntax(source.as_bytes()).map_err(failure)
}

pub(crate) fn run(invocation: &Invocation<'_>, shared: &mut Shared, limits: Limits, host: &mut dyn Host) -> Result<Outcome, ScriptError> {
    let mut interpreter = Interpreter::new();
    interpreter.limit_memory(limits.bytes);
    install(&mut interpreter);
    let kept = table_of(shared.session.iter().map(|(name, data)| (Value::string(name), value_of(data))));
    interpreter.set_global("shared", Value::Table(kept.clone()));
    let trigger = invocation.trigger.as_ref().map(trigger_table);
    if let Some(trigger) = &trigger {
        interpreter.set_global("trigger", Value::Table(trigger.clone()));
    }
    let mut session =
        Session { host, raised: None, plans: Vec::new(), rows: Vec::new(), returns_set: invocation.returns_set, row_bytes: 0, limits };
    let arguments: Vec<Value> = match invocation.trigger.as_ref().and_then(|trigger| trigger.get("args")) {
        Some(Data::List(arguments)) => arguments.iter().map(value_of).collect(),
        _ => invocation.arguments.iter().map(|argument| value_of(&argument.value)).collect(),
    };
    let source = chunk(invocation.source, &invocation.arguments);
    let values = match interpreter.run_with(source.as_bytes(), arguments, &mut session, limits.steps) {
        Ok(values) => values,
        Err(error) => {
            let error = failure(error);
            return Err(match session.raised.take() {
                Some((known, raised)) if known == error.message => ScriptError::of_host(raised, error.line),
                _ => error,
            });
        }
    };
    let failed = |message| ScriptError::raised(0, message);
    let mut outcome = Outcome::default();
    if let Some(trigger) = trigger {
        match values.first() {
            None => outcome.new_row = changed_row(&trigger, invocation)?,
            Some(Value::Nil) => outcome.skips_row = true,
            Some(row) => outcome.new_row = Some(data_of(row, 0).map_err(failed)?),
        }
    } else if invocation.returns_set {
        outcome.rows = std::mem::take(&mut session.rows);
        if !values.is_empty() {
            outcome.rows.push(returned(&values).map_err(failed)?);
        }
    } else {
        outcome.value = returned(&values).map_err(failed)?;
    }
    shared.session = kept
        .pairs()
        .iter()
        .filter_map(|(name, value)| Some((text_of(name), data_of(value, 0).ok()?)))
        .collect();
    Ok(outcome)
}

/// Several returned values are the columns of a row.
fn returned(values: &[Value]) -> Result<Data, String> {
    match values {
        [] => Ok(Data::Null),
        [value] => data_of(value, 0),
        values => values.iter().map(|value| data_of(value, 0)).collect::<Result<_, _>>().map(Data::List),
    }
}

fn trigger_table(trigger: &Data) -> TableRef {
    let part = |name: &str| trigger.get(name).map_or(Value::Nil, value_of);
    let relation = table_of([
        (Value::string("name"), part("table_name")),
        (Value::string("namespace"), part("table_schema")),
        (Value::string("oid"), part("relid")),
    ]);
    let lower = |name: &str| match trigger.get(name) {
        Some(Data::Text(text)) => Value::string(text.to_lowercase()),
        _ => Value::Nil,
    };
    let row = match part("new") {
        Value::Nil => part("old"),
        new => new,
    };
    table_of([
        (Value::string("name"), part("name")),
        (Value::string("when"), lower("when")),
        (Value::string("level"), lower("level")),
        (Value::string("operation"), lower("event")),
        (Value::string("event"), part("event")),
        (Value::string("tag"), part("tag")),
        (Value::string("relation"), Value::Table(relation)),
        (Value::string("row"), row),
        (Value::string("new"), part("new")),
        (Value::string("old"), part("old")),
    ])
}

/// The row a trigger function left in `trigger.row` or `trigger.new`, when it changed either.
fn changed_row(trigger: &TableRef, invocation: &Invocation<'_>) -> Result<Option<Data>, ScriptError> {
    let Some(Data::Map(columns)) = invocation.trigger.as_ref().and_then(|trigger| trigger.get("new")) else { return Ok(None) };
    let before = value_of(&Data::Map(columns.clone()));
    let before = data_of(&before, 0).unwrap_or_default();
    for name in ["row", "new"] {
        let row = data_of(&trigger.get(&Value::string(name)), 0).map_err(|message| ScriptError::raised(0, message))?;
        if row != before && row != Data::Null {
            return Ok(Some(row));
        }
    }
    Ok(None)
}
