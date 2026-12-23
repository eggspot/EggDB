//! What a function written in Tcl asks of the database: `spi_exec` and the rest.

use super::run::{Interpreter, Run, done, fail, or_fail, usage};
use super::value::{List, Value, with_items};
use crate::counted::Text;
use crate::{Data, HostError, QueryAnswer, QueryRequest, Severity};
use std::rc::Rc;

/// The options `spi_exec` and `spi_execp` start with, and the words after them.
struct Options<'w> {
    limit: Option<u64>,
    array: Option<Text>,
    nulls: Option<Text>,
    rest: &'w [Value],
}

fn options(words: &[Value]) -> Run<Options<'_>> {
    let mut found = Options { limit: None, array: None, nulls: None, rest: words };
    while let [option, value, rest @ ..] = found.rest {
        match &*option.to_text() {
            "-count" => found.limit = u64::try_from(or_fail(value.integer())?).ok().filter(|limit| *limit > 0),
            "-array" => found.array = Some(value.to_text()),
            "-nulls" => found.nulls = Some(value.to_text()),
            _ => return Ok(found),
        }
        found.rest = rest;
    }
    Ok(found)
}

impl Interpreter<'_> {
    pub(super) fn database(&mut self, name: &str, words: &[Value]) -> Run<Value> {
        match (name, words) {
            ("quote", [text]) => Ok(Value::text(text.to_text().replace('\'', "''").replace('\\', "\\\\"))),
            ("elog", [level, message]) => {
                let severity = match &*level.to_text() {
                    "DEBUG" => Severity::Debug,
                    "LOG" => Severity::Log,
                    "INFO" => Severity::Info,
                    "NOTICE" => Severity::Notice,
                    "WARNING" => Severity::Warning,
                    "ERROR" | "FATAL" => return fail(message.to_text()),
                    other => return fail(format!("bad priority \"{other}\": must be DEBUG, LOG, INFO, NOTICE, WARNING, ERROR, or FATAL")),
                };
                self.message(severity, &message.to_text());
                done()
            }
            ("elog", _) => usage("elog level msg"),
            ("argisnull", [number]) => {
                let number = or_fail(number.integer())?;
                let known = usize::try_from(number - 1).ok().and_then(|at| self.null_arguments.get(at));
                match known {
                    Some(is_null) => Ok(Value::truth(*is_null)),
                    None => fail("argno out of range"),
                }
            }
            ("argisnull", _) => usage("argisnull argno"),
            ("return_null", []) => {
                self.returns_null = true;
                Err(super::run::Stop::Return { value: Value::default(), code: 0, level: 1, error_code: None, info: None })
            }
            ("return_next", [value]) => {
                self.returns_null = false;
                let row = self.data_of(value, self.returns_row)?;
                self.add_row(row)?;
                done()
            }
            ("return_next", _) => usage("return_next result"),
            ("subtransaction", [body]) => {
                if let Err(error) = self.host.begin_subtransaction() {
                    return self.host_fault(error);
                }
                let result = self.eval(body);
                let keeps = !matches!(result, Err(super::run::Stop::Fault(_) | super::run::Stop::Fatal(_)));
                if let Err(error) = self.host.end_subtransaction(keeps) {
                    result?;
                    return self.host_fault(error);
                }
                result
            }
            ("subtransaction", _) => usage("subtransaction command"),
            ("spi_exec", _) => {
                let options = options(words)?;
                let (query, body) = match options.rest {
                    [query] => (query, None),
                    [query, body] => (query, Some(body)),
                    _ => return usage("spi_exec ?-count n? ?-array name? query ?loop body?"),
                };
                let answer = self.run_query(&query.to_text(), &[], &[], options.limit)?;
                self.take_rows(answer, options.array.as_ref(), body)
            }
            ("spi_prepare", [query, types]) => {
                let query = query.to_text();
                let types = or_fail(types.to_list())?.items().iter().map(|name| name.to_text().to_string()).collect();
                if let Err(error) = self.host.check_query(&query) {
                    return self.host_fault(error);
                }
                self.made_names += 1;
                let plan = Text::from(format!("plan{}", self.made_names));
                self.plans.insert(plan.clone(), (query.to_string(), types));
                Ok(Value::Text(plan))
            }
            ("spi_prepare", _) => usage("spi_prepare query argtypes"),
            ("spi_execp", _) => self.run_plan(words),
            ("spi_lastoid", _) => Ok(Value::Integer(0)),
            ("commit" | "rollback", _) => {
                let message = "invalid transaction termination".to_owned();
                self.host_fault(HostError { sqlstate: "2D000".to_owned(), message, ..HostError::default() })
            }
            _ => usage(name),
        }
    }

    /// Runs one statement in a subtransaction, so that a `catch` around it leaves nothing behind.
    fn run_query(&mut self, sql: &str, arguments: &[Data], types: &[String], limit: Option<u64>) -> Run<QueryAnswer> {
        self.spend(16)?;
        if let Err(error) = self.host.begin_subtransaction() {
            return self.host_fault(error);
        }
        let answer = self.host.query(&QueryRequest { sql, arguments, types, limit });
        let ended = self.host.end_subtransaction(answer.is_ok());
        match answer.and_then(|answer| ended.map(|()| answer)) {
            Ok(answer) => Ok(answer),
            Err(error) => self.host_fault(error),
        }
    }

    fn run_plan(&mut self, words: &[Value]) -> Run<Value> {
        let options = options(words)?;
        let shown = "spi_execp ?-count n? ?-array name? ?-nulls string? query ?args? ?loop body?";
        let Some((plan, rest)) = options.rest.split_first() else { return usage(shown) };
        let plan = plan.to_text();
        let Some((sql, types)) = self.plans.get(&*plan).cloned() else { return fail(format!("invalid queryid '{}'", &*plan)) };
        let (values, body) = match rest {
            [] if types.is_empty() => (Rc::new(List::new(Vec::new())), None),
            [body] if types.is_empty() => (Rc::new(List::new(Vec::new())), Some(body)),
            [values] => (or_fail(values.to_list())?, None),
            [values, body] => (or_fail(values.to_list())?, Some(body)),
            _ => return usage(shown),
        };
        if values.items().len() != types.len() {
            return fail(format!("argument list length doesn't match number of arguments for query: expected {}, got {}", types.len(), values.items().len()));
        }
        if options.nulls.as_ref().is_some_and(|nulls| nulls.chars().count() != types.len()) {
            return fail("length of nulls string doesn't match number of arguments");
        }
        let nulls: Vec<char> = options.nulls.as_ref().map(|nulls| nulls.chars().collect()).unwrap_or_default();
        let arguments: Vec<Data> = values
            .items()
            .iter()
            .enumerate()
            .map(|(at, value)| if nulls.get(at) == Some(&'n') { Data::Null } else { Data::Text(value.to_text().to_string()) })
            .collect();
        let answer = self.run_query(&sql, &arguments, &types, options.limit)?;
        self.take_rows(answer, options.array.as_ref(), body)
    }

    /// Puts a statement's rows in variables: the first one, or, with a body, each in turn.
    fn take_rows(&mut self, answer: QueryAnswer, array: Option<&Text>, body: Option<&Value>) -> Run<Value> {
        let count = Value::Integer(answer.processed.into());
        let Some(columns) = &answer.columns else { return Ok(count) };
        let Some(body) = body else {
            if let Some(row) = answer.rows.first() {
                self.set_row(columns, row, 0, array)?;
            }
            return Ok(count);
        };
        let body = self.parsed(&body.to_text())?;
        for (at, row) in answer.rows.iter().enumerate() {
            self.spend(1)?;
            self.set_row(columns, row, at, array)?;
            if !self.turn(&body)? {
                break;
            }
        }
        Ok(count)
    }

    /// A column that is NULL leaves its variable unset.
    fn set_row(&mut self, columns: &[String], row: &[Data], at: usize, array: Option<&Text>) -> Run<()> {
        if let Some(array) = array {
            self.write_at(array, Some(&Text::from(".tupno")), Value::count(at))?;
        }
        for (name, value) in columns.iter().zip(row) {
            let name = Text::from(name.as_str());
            let value = if matches!(value, Data::Null) { None } else { Some(value_of(value)) };
            match (array, value) {
                (Some(array), Some(value)) => drop(self.write_at(array, Some(&name), value)?),
                (Some(array), None) => drop(self.unset(&format!("{}({})", &**array, &*name))),
                (None, Some(value)) => drop(self.write_at(&name, None, value)?),
                (None, None) => drop(self.unset(&name)),
            }
        }
        Ok(())
    }

    pub(super) fn add_row(&mut self, row: Data) -> Run<()> {
        self.spend(1)?;
        let bytes = match &row {
            Data::Text(text) => text.len(),
            Data::Map(entries) => entries.iter().map(|(name, value)| name.len() + size_of::<Data>() + if let Data::Text(text) = value { text.len() } else { 0 }).sum(),
            _ => 0,
        };
        self.row_bytes = self.row_bytes.saturating_add(bytes + size_of::<Data>());
        self.room(self.row_bytes)?;
        self.rows.push(row);
        Ok(())
    }

    /// What leaves the function: a text, or a row of names and values.
    pub(super) fn data_of(&self, value: &Value, is_row: bool) -> Run<Data> {
        if !is_row {
            return Ok(Data::Text(value.to_text().to_string()));
        }
        let list = or_fail(value.to_list())?;
        let (pairs, odd) = list.items().as_chunks::<2>();
        if !odd.is_empty() {
            return fail("column name/value list must have even number of elements");
        }
        Ok(Data::Map(pairs.iter().map(|[name, value]| (name.to_text().to_string(), Data::Text(value.to_text().to_string()))).collect()))
    }
}

/// A value of the database as Tcl sees it.
pub(super) fn value_of(data: &Data) -> Value {
    match data {
        Data::Null => Value::default(),
        Data::Boolean(value) => Value::from(if *value { "t" } else { "f" }),
        Data::Integer(number) => Value::Integer((*number).into()),
        Data::Float(number) => Value::text(crate::text::number_text(*number, false)),
        Data::Decimal(text) | Data::Text(text) | Data::Moment(_, text) | Data::Code(text) => Value::from(text.as_str()),
        Data::Bytes(bytes) => Value::text(bytes.iter().fold(String::from("\\x"), |text, byte| text + &format!("{byte:02x}"))),
        Data::List(items) => {
            let mut text = String::from("{");
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    text.push(',');
                }
                match item {
                    Data::Null => text.push_str("NULL"),
                    Data::List(_) => text.push_str(&value_of(item).to_text()),
                    Data::Integer(_) | Data::Float(_) | Data::Decimal(_) | Data::Boolean(_) => text.push_str(&value_of(item).to_text()),
                    other => {
                        text.push('"');
                        text.push_str(&value_of(other).to_text().replace('\\', "\\\\").replace('"', "\\\""));
                        text.push('"');
                    }
                }
            }
            text.push('}');
            Value::text(text)
        }
        Data::Map(entries) => {
            let pairs = entries.iter().filter(|(_, value)| !matches!(value, Data::Null));
            let items = pairs.flat_map(|(name, value)| [Value::from(name.as_str()), value_of(value)]);
            Value::List(with_items(Rc::new(List::new(Vec::new())), items))
        }
    }
}
