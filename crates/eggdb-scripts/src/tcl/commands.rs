//! Tcl's own commands: variables, control flow, lists and dictionaries.

use super::parse::{self, Substitutes};
use super::run::{Called, Fault, Interpreter, Procedure, Run, Stop, TAIL, Variable, done, fail, or_fail, order, plain, returned, split_name, usage};
use super::value::{Dict, List, Value, with_entry, with_items, without_entry};
use crate::Severity;
use crate::counted::Text;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;

/// `3`, `end`, `end-1` or `2+1` as a place in a list of `length` values; it may be outside.
pub(super) fn place(index: &Value, length: usize) -> Run<i128> {
    let written = index.to_text();
    let bad = || fail(format!("bad index \"{}\": must be integer?[+-]integer? or end?[+-]integer?", &*written));
    let (start, rest) = match written.strip_prefix("end") {
        Some(rest) => (length as i128 - 1, rest),
        None => match index.integer() {
            Ok(number) => return Ok(number),
            Err(_) => (0, &*written),
        },
    };
    if rest.is_empty() {
        return if written.is_empty() { bad() } else { Ok(start) };
    }
    if written.starts_with("end") {
        return match rest.parse::<i64>() {
            Ok(by) if rest.starts_with(['+', '-']) => Ok(start + i128::from(by)),
            _ => bad(),
        };
    }
    let split = rest.get(1..).and_then(|after| after.find(['+', '-'])).map(|at| at + 1);
    let parts = split.map(|at| (rest.get(..at).unwrap_or_default(), rest.get(at..).unwrap_or_default()));
    match parts.map(|(first, second)| (first.parse::<i64>(), second.parse::<i64>())) {
        Some((Ok(first), Ok(second))) => Ok(i128::from(first) + i128::from(second)),
        _ => bad(),
    }
}

/// The part of a list from `first` to `last`, both included.
pub(super) fn span(first: i128, last: i128, length: usize) -> std::ops::Range<usize> {
    let start = usize::try_from(first.max(0)).unwrap_or(usize::MAX).min(length);
    let end = usize::try_from((last + 1).max(0)).unwrap_or(usize::MAX).min(length);
    start..end.max(start)
}

fn code_of(word: &Value) -> Run<i64> {
    Ok(match &*word.to_text() {
        "ok" => 0,
        "error" => 1,
        "return" => 2,
        "break" => 3,
        "continue" => 4,
        other => match other.parse::<i32>() {
            Ok(code) => i64::from(code),
            Err(_) => return fail(format!("bad completion code \"{other}\": must be ok, error, return, break, continue, or an integer")),
        },
    })
}

pub(super) fn texts(words: &[Value]) -> Vec<Text> {
    words.iter().map(Value::to_text).collect()
}

impl Interpreter<'_> {
    pub(super) fn builtin(&mut self, name: &str, words: &[Value]) -> Run<Value> {
        let arguments = words.get(1..).unwrap_or_default();
        match (name, arguments) {
            ("set", [name]) => self.read_named(&name.to_text()),
            ("set", [name, value]) => self.write(&name.to_text(), value.clone()),
            ("set", _) => usage("set varName ?newValue?"),
            ("expr", []) => usage("expr arg ?arg ...?"),
            ("expr", [one]) => self.expression(one),
            ("expr", many) => {
                let text = texts(many).iter().map(|text| text.to_string()).collect::<Vec<_>>().join(" ");
                self.expression(&Value::text(text))
            }
            ("if", _) => self.choose(arguments),
            ("while", [test, body]) => self.repeat(test, None, body),
            ("while", _) => usage("while test command"),
            ("for", [start, test, next, body]) => {
                self.eval(start)?;
                self.repeat(test, Some(next), body)
            }
            ("for", _) => usage("for start test next command"),
            ("foreach", _) => self.for_each(arguments, false),
            ("lmap", _) => self.for_each(arguments, true),
            ("break", []) => Err(Stop::Break),
            ("continue", []) => Err(Stop::Continue),
            ("incr", [name]) => self.increase(&name.to_text(), 1),
            ("incr", [name, by]) => {
                let by = or_fail(by.integer())?;
                self.increase(&name.to_text(), by)
            }
            ("incr", _) => usage("incr varName ?increment?"),
            ("append", [name, values @ ..]) => self.append(&name.to_text(), values),
            ("proc", [name, parameters, body]) => self.define(&name.to_text(), parameters, body),
            ("proc", _) => usage("proc name args body"),
            ("return", _) => self.leave(arguments),
            ("error", [message, rest @ ..]) if rest.len() < 3 => {
                let info = rest.first().map(Value::to_text).filter(|info| !info.is_empty());
                let code = rest.get(1).cloned().unwrap_or_else(|| "NONE".into());
                Err(Stop::Fault(Fault { message: message.to_text(), code, info }))
            }
            ("error", _) => usage("error message ?errorInfo? ?errorCode?"),
            ("throw", [code, message]) => Err(Stop::Fault(Fault { message: message.to_text(), code: code.clone(), info: None })),
            ("throw", _) => usage("throw type message"),
            ("catch", [body, rest @ ..]) if rest.len() < 3 => {
                let result = self.eval(body);
                let (code, value, options) = self.caught(result)?;
                if let Some(name) = rest.first() {
                    self.write(&name.to_text(), value)?;
                }
                if let Some(name) = rest.get(1) {
                    self.write(&name.to_text(), options)?;
                }
                Ok(Value::Integer(code.into()))
            }
            ("catch", _) => usage("catch script ?resultVarName? ?optionVarName?"),
            ("try", [body, handlers @ ..]) => self.attempt(body, handlers),
            ("switch", _) => self.switch(arguments),
            ("eval", [one]) => self.eval(one),
            ("eval", [_, ..]) => {
                let script = concatenated(arguments);
                self.eval(&script)
            }
            ("uplevel", [_, ..]) => {
                let (frame, rest) = self.level(arguments)?;
                let outer = std::mem::replace(&mut self.current, frame);
                let script = if let [one] = rest { one.clone() } else { concatenated(rest) };
                let result = self.eval(&script);
                self.current = outer;
                result
            }
            ("upvar", [_, _, ..]) => {
                let (frame, rest) = if arguments.len().is_multiple_of(2) { (self.frame_above(1), arguments) } else { self.level(arguments)? };
                for [there, here] in rest.as_chunks::<2>().0 {
                    self.link(frame, &there.to_text(), &here.to_text())?;
                }
                done()
            }
            ("global" | "variable", names) => {
                let step = if name == "variable" { 2 } else { 1 };
                for pair in names.chunks(step) {
                    let Some(written) = pair.first().map(Value::to_text) else { continue };
                    let here = written.rsplit("::").next().unwrap_or(&written).to_owned();
                    if self.current != 0 {
                        self.link(0, &written, &here)?;
                    }
                    if let Some(value) = pair.get(1) {
                        self.write(&here, value.clone())?;
                    }
                }
                done()
            }
            ("unset", _) => {
                let mut complains = true;
                let mut names = arguments;
                while let Some((first, rest)) = names.split_first() {
                    match &*first.to_text() {
                        "-nocomplain" => complains = false,
                        "--" => {
                            names = rest;
                            break;
                        }
                        _ => break,
                    }
                    names = rest;
                }
                for name in names {
                    let name = name.to_text();
                    if !self.unset(&name) && complains {
                        return fail(format!("can't unset \"{}\": no such variable", &*name));
                    }
                }
                done()
            }
            ("apply", [function, _values @ ..]) => {
                let parts = or_fail(function.to_list())?;
                let [parameters, body, ..] = parts.items() else {
                    return fail(format!("can't interpret \"{}\" as a lambda expression", &*function.to_text()));
                };
                let procedure = Procedure { parameters: Rc::new(parameters_of(parameters)?), body: body.to_text() };
                match self.call_procedure("apply lambdaExpr", &procedure, arguments.to_vec())? {
                    Called::Value(value) => Ok(value),
                    Called::Tail(words) => self.call(words),
                }
            }
            ("tailcall", _) => Err(Stop::Other(TAIL, Value::list(arguments.to_vec()))),
            ("subst", _) => self.subst(arguments),
            ("time", [body, rest @ ..]) if rest.len() < 2 => {
                let times = rest.first().map_or(Ok(1), Value::integer);
                let times = or_fail(times)?.max(0);
                let start = self.host.now();
                for _ in 0..times {
                    self.eval(body)?;
                }
                let microseconds = (self.host.now() - start) * 1e6 / times.max(1) as f64;
                Ok(Value::text(format!("{} microseconds per iteration", microseconds.max(0.0))))
            }
            ("puts", _) => {
                let words = arguments.iter().filter(|word| !matches!(&*word.to_text(), "-nonewline" | "stdout" | "stderr"));
                let text = words.map(|word| word.to_text().to_string()).collect::<Vec<_>>().join(" ");
                self.message(Severity::Log, &text);
                done()
            }
            ("rename", [old, new]) => {
                let (old, new) = (old.to_text(), new.to_text());
                let Some(procedure) = self.procedures.remove(plain(&old)) else {
                    return fail(format!("can't rename \"{}\": command doesn't exist", &*old));
                };
                if !new.is_empty() {
                    self.procedures.insert(Text::from(plain(&new)), procedure);
                }
                done()
            }
            ("namespace", [what, rest @ ..]) => self.namespace(&what.to_text(), rest),
            ("package", _) => done(),
            ("array", [what, name, rest @ ..]) => self.array(&what.to_text(), &name.to_text(), rest),
            ("info", [what, rest @ ..]) => self.info(&what.to_text(), rest),
            ("dict", [what, rest @ ..]) => self.dict(&what.to_text(), rest),
            ("concat", _) => Ok(concatenated(arguments)),
            (
                "lappend" | "lassign" | "lindex" | "linsert" | "list" | "llength" | "lpop" | "lrange" | "lremove" | "lrepeat" | "lreplace"
                | "lreverse" | "lsearch" | "lset" | "lsort" | "join" | "split",
                _,
            ) => self.lists(name, arguments),
            ("string" | "format" | "scan" | "regexp" | "regsub" | "binary" | "clock" | "encoding", _) => self.text_command(name, arguments),
            (
                "spi_exec" | "spi_prepare" | "spi_execp" | "spi_lastoid" | "quote" | "elog" | "return_next" | "return_null" | "argisnull"
                | "subtransaction" | "commit" | "rollback",
                _,
            ) => self.database(name, arguments),
            _ => fail(format!("invalid command name \"{name}\"")),
        }
    }

    pub(super) fn message(&mut self, severity: Severity, text: &str) {
        self.host.report(severity, &crate::HostError { message: text.to_owned(), ..crate::HostError::default() });
    }

    fn choose(&mut self, words: &[Value]) -> Run<Value> {
        let mut rest = words;
        loop {
            let Some((test, after)) = rest.split_first() else { return usage("if test script ?elseif test script? ?else script?") };
            let after = match after.split_first() {
                Some((word, after)) if &*word.to_text() == "then" => after,
                _ => after,
            };
            let Some((body, after)) = after.split_first() else {
                return fail(format!("wrong # args: no script following \"{}\" argument", &*test.to_text()));
            };
            if self.is_true(test)? {
                return self.eval(body);
            }
            let Some((word, after)) = after.split_first() else { return done() };
            match &*word.to_text() {
                "elseif" => rest = after,
                "else" => {
                    return match after {
                        [body] => self.eval(body),
                        _ => fail("wrong # args: no script following \"else\" argument"),
                    };
                }
                _ if after.is_empty() => return self.eval(word),
                _ => return fail("wrong # args: extra words after \"else\" clause in \"if\" command"),
            }
        }
    }

    fn increase(&mut self, name: &str, by: i128) -> Run<Value> {
        let before = match self.known_named(name) {
            Some(value) => or_fail(value.integer())?,
            None => 0,
        };
        match before.checked_add(by) {
            Some(after) => self.write(name, Value::Integer(after)),
            None => fail("integer value too large to represent"),
        }
    }

    fn append(&mut self, name: &str, values: &[Value]) -> Run<Value> {
        if values.is_empty() {
            return self.read_named(name);
        }
        let more = texts(values);
        self.room(more.iter().map(|text| text.len()).sum())?;
        let mut text = match self.take(name) {
            Some(Value::Text(text)) => text,
            Some(other) => other.to_text(),
            None => Text::from(""),
        };
        for more in more {
            text.push_str(&more);
        }
        self.write(name, Value::Text(text))
    }

    fn define(&mut self, name: &str, parameters: &Value, body: &Value) -> Run<Value> {
        let parameters = Rc::new(parameters_of(parameters)?);
        self.procedures.insert(Text::from(plain(name)), Procedure { parameters, body: body.to_text() });
        done()
    }

    fn leave(&mut self, words: &[Value]) -> Run<Value> {
        let (pairs, last) = words.as_chunks::<2>();
        let value = last.first().cloned().unwrap_or_default();
        let (mut code, mut level, mut error_code, mut info) = (0, 1, None, None);
        let mut options: Vec<(Text, Value)> = Vec::new();
        for [name, value] in pairs {
            let name = name.to_text();
            if &*name == "-options" {
                options.extend(or_fail(value.to_dict())?.entries().iter().cloned());
            } else {
                options.push((name, value.clone()));
            }
        }
        for (name, value) in options {
            match &*name {
                "-code" => code = code_of(&value)?,
                "-level" => level = usize::try_from(or_fail(value.integer())?).unwrap_or(0),
                "-errorcode" => error_code = Some(value),
                "-errorinfo" => info = Some(value.to_text()),
                "-errorline" | "-errorstack" => {}
                other => return fail(format!("bad option \"{other}\": must be -code, -errorcode, -errorinfo, -level, or -options")),
            }
        }
        let stop = Stop::Return { value, code, level, error_code, info };
        if level == 0 { returned(stop) } else { Err(stop) }
    }

    /// The frame `level` calls above the running one.
    fn frame_above(&self, level: usize) -> usize {
        let mut frame = self.current;
        for _ in 0..level {
            frame = self.frames.get(frame).map_or(0, |frame| frame.caller);
        }
        frame
    }

    /// The level a command starts with, and the words after it.
    fn level<'w>(&self, words: &'w [Value]) -> Run<(usize, &'w [Value])> {
        let Some((first, rest)) = words.split_first() else { return usage("uplevel ?level? command ?arg ...?") };
        let written = first.to_text();
        if let Some(number) = written.strip_prefix('#') {
            return match number.parse::<usize>() {
                Ok(level) if level < self.frames.len() => Ok((level, rest)),
                _ => fail(format!("bad level \"{}\"", &*written)),
            };
        }
        match written.parse::<usize>() {
            Ok(level) if !rest.is_empty() => Ok((self.frame_above(level), rest)),
            _ => Ok((self.frame_above(1), words)),
        }
    }

    fn attempt(&mut self, body: &Value, handlers: &[Value]) -> Run<Value> {
        let result = self.eval(body);
        let fatal = matches!(&result, Err(Stop::Fatal(_) | Stop::Other(TAIL, _)));
        if fatal {
            return result;
        }
        let mut rest = handlers;
        let mut outcome = result;
        let mut is_handled = false;
        let mut finally = None;
        let kept = match &mut outcome {
            Err(Stop::Fault(fault)) => Some((1, fault.code.clone())),
            Err(Stop::Return { .. }) => Some((2, Value::default())),
            Err(Stop::Break) => Some((3, Value::default())),
            Err(Stop::Continue) => Some((4, Value::default())),
            Err(Stop::Other(code, _)) => Some((*code, Value::default())),
            _ => Some((0, Value::default())),
        };
        let (code, error_code) = kept.unwrap_or_default();
        while let Some((word, after)) = rest.split_first() {
            match (&*word.to_text(), after) {
                ("finally", [script]) => {
                    finally = Some(script.clone());
                    rest = &[];
                }
                (kind @ ("on" | "trap"), [wanted, names, script, after @ ..]) => {
                    rest = after;
                    let fits = if kind == "on" {
                        code == code_of(wanted)?
                    } else {
                        let (wanted, given) = (or_fail(wanted.to_list())?, or_fail(error_code.to_list())?);
                        code == 1
                            && wanted.items().len() <= given.items().len()
                            && wanted.items().iter().zip(given.items()).all(|(wanted, given)| wanted.to_text() == given.to_text())
                    };
                    if !fits || is_handled {
                        continue;
                    }
                    is_handled = true;
                    let (_, value, options) = self.caught(std::mem::replace(&mut outcome, done()))?;
                    let names = or_fail(names.to_list())?;
                    for (name, value) in names.items().iter().zip([value, options]) {
                        self.write(&name.to_text(), value)?;
                    }
                    let mut script = script.clone();
                    let mut following = after;
                    while &*script.to_text() == "-" {
                        let [_, _, _, next, further @ ..] = following else { return fail("last non-finally clause must not have a body of \"-\"") };
                        script = next.clone();
                        following = further;
                    }
                    outcome = self.eval(&script);
                }
                (other, _) => return fail(format!("bad handler \"{other}\": must be finally, on, or trap")),
            }
        }
        if matches!(&outcome, Err(Stop::Fatal(_))) {
            return outcome;
        }
        if let Some(script) = finally {
            self.eval(&script)?;
        }
        outcome
    }

    fn switch(&mut self, words: &[Value]) -> Run<Value> {
        let mut mode = "-exact".to_owned();
        let mut ignores_case = false;
        let mut match_name = None;
        let mut rest = words;
        while let Some((first, after)) = rest.split_first() {
            let option = first.to_text();
            match &*option {
                "-exact" | "-glob" | "-regexp" => mode = option.to_string(),
                "-nocase" => ignores_case = true,
                "-matchvar" | "-indexvar" => {
                    match_name = after.first().filter(|_| &*option == "-matchvar").map(Value::to_text);
                    rest = after.get(1..).unwrap_or_default();
                    continue;
                }
                "--" => {
                    rest = after;
                    break;
                }
                other if other.starts_with('-') && rest.len() > 2 => return fail(format!("bad option \"{other}\": must be -exact, -glob, -indexvar, -matchvar, -nocase, -regexp, or --")),
                _ => break,
            }
            rest = after;
        }
        let shown = "switch ?-option ...? string ?pattern body ...? ?default body?";
        let Some((value, cases)) = rest.split_first() else { return usage(shown) };
        let listed;
        let cases = if let [one] = cases {
            listed = or_fail(one.to_list())?;
            listed.items()
        } else {
            cases
        };
        let (pairs, odd) = cases.as_chunks::<2>();
        if !odd.is_empty() || pairs.is_empty() {
            return fail("extra switch pattern with no body");
        }
        let text = value.to_text();
        for (at, [pattern, _]) in pairs.iter().enumerate() {
            let pattern = pattern.to_text();
            let is_default = &*pattern == "default" && at + 1 == pairs.len();
            let fits = is_default
                || match mode.as_str() {
                    "-glob" => super::texts::fits_glob(&pattern, &text, ignores_case),
                    "-regexp" => {
                        let compiled = self.pattern(&pattern, if ignores_case { "i" } else { "" })?;
                        let found = self.matched(|steps| compiled.find(&text, 0, false, steps))?;
                        if let (Some(name), Some(spans)) = (&match_name, &found) {
                            let groups = (0..spans.len()).map(|group| Value::from(crate::pattern::group_text(&text, spans, group).unwrap_or_default()));
                            self.write(name, Value::list(groups.collect()))?;
                        }
                        found.is_some()
                    }
                    _ if ignores_case => pattern.to_lowercase() == text.to_lowercase(),
                    _ => pattern == text,
                };
            if !fits {
                continue;
            }
            let body = pairs.iter().skip(at).map(|[_, body]| body).find(|body| &*body.to_text() != "-");
            return match body {
                Some(body) => self.eval(body),
                None => fail(format!("no body specified for pattern \"{}\"", &*pattern)),
            };
        }
        done()
    }

    fn subst(&mut self, words: &[Value]) -> Run<Value> {
        let Some((text, options)) = words.split_last() else { return usage("subst ?-nobackslashes? ?-nocommands? ?-novariables? string") };
        let mut with = Substitutes { escapes: true, variables: true, commands: true };
        for option in options {
            match &*option.to_text() {
                "-nobackslashes" => with.escapes = false,
                "-nocommands" => with.commands = false,
                "-novariables" => with.variables = false,
                other => return fail(format!("bad switch \"{other}\": must be -nobackslashes, -nocommands, or -novariables")),
            }
        }
        match parse::substituted(&text.to_text(), with) {
            Ok(parts) => {
                let value = self.joined(&parts)?;
                Ok(Value::Text(value.to_text()))
            }
            Err((message, _)) => fail(message),
        }
    }

    fn namespace(&mut self, what: &str, words: &[Value]) -> Run<Value> {
        match (what, words) {
            ("eval", [_, script]) => {
                let outer = std::mem::take(&mut self.current);
                let result = self.eval(script);
                self.current = outer;
                result
            }
            ("current", []) => Ok("::".into()),
            ("tail", [name]) => Ok(Value::from(name.to_text().rsplit("::").next().unwrap_or_default())),
            ("qualifiers", [name]) => Ok(Value::from(name.to_text().rsplit_once("::").map_or("", |(before, _)| before))),
            ("exists", [name]) => Ok(Value::truth(plain(&name.to_text()).is_empty())),
            ("which", [.., name]) => {
                let name = name.to_text();
                Ok(if self.procedures.contains_key(plain(&name)) { Value::text(format!("::{}", plain(&name))) } else { Value::default() })
            }
            ("export" | "import" | "ensemble" | "path", _) => done(),
            _ => fail(format!("bad option \"{what}\": must be current, eval, exists, qualifiers, tail, or which")),
        }
    }

    fn array(&mut self, what: &str, name: &str, words: &[Value]) -> Run<Value> {
        let entries = match self.lookup(name) {
            Some(Variable::Array(entries)) => Some(entries),
            _ => None,
        };
        let chosen = |pattern: Option<&Value>| {
            let pattern = pattern.map(Value::to_text);
            entries.into_iter().flatten().filter(move |(key, _)| pattern.as_ref().is_none_or(|pattern| super::texts::fits_glob(pattern, key, false)))
        };
        match (what, words) {
            ("exists", []) => Ok(Value::truth(entries.is_some())),
            ("size", []) => Ok(Value::count(entries.map_or(0, BTreeMap::len))),
            ("names", []) => Ok(Value::list(chosen(None).map(|(key, _)| Value::Text(key.clone())).collect())),
            ("names", [.., pattern]) => {
                let is_exact = words.len() > 1 && words.first().is_some_and(|mode| &*mode.to_text() == "-exact");
                if is_exact {
                    let wanted = pattern.to_text();
                    let is_there = entries.is_some_and(|entries| entries.contains_key(&*wanted));
                    return Ok(Value::list(if is_there { vec![pattern.clone()] } else { Vec::new() }));
                }
                Ok(Value::list(chosen(Some(pattern)).map(|(key, _)| Value::Text(key.clone())).collect()))
            }
            ("get", [] | [_]) => {
                let pairs = chosen(words.first()).flat_map(|(key, value)| [Value::Text(key.clone()), value.clone()]);
                Ok(Value::list(pairs.collect()))
            }
            ("set", [list]) => {
                let list = or_fail(list.to_list())?;
                let (pairs, odd) = list.items().as_chunks::<2>();
                if !odd.is_empty() {
                    return fail("list must have an even number of elements");
                }
                self.spend(pairs.len() as u64)?;
                let array = self.array_mut(name)?;
                for [key, value] in pairs {
                    array.insert(key.to_text(), value.clone());
                }
                done()
            }
            ("unset", []) => {
                self.unset(name);
                done()
            }
            ("unset", [pattern]) => {
                let keys: Vec<Text> = chosen(Some(pattern)).map(|(key, _)| key.clone()).collect();
                if !keys.is_empty() {
                    let array = self.array_mut(name)?;
                    keys.iter().for_each(|key| drop(array.remove(&**key)));
                }
                done()
            }
            _ => fail(format!("bad option \"{what}\": must be exists, get, names, set, size, or unset")),
        }
    }

    fn info(&mut self, what: &str, words: &[Value]) -> Run<Value> {
        let pattern = words.first().map(Value::to_text);
        let fits = |name: &str| pattern.as_ref().is_none_or(|pattern| super::texts::fits_glob(pattern, name, false));
        let names = |names: Vec<Text>| Ok(Value::list(names.into_iter().filter(|name| fits(name)).map(Value::Text).collect()));
        match (what, words) {
            ("exists", [name]) => {
                let name = name.to_text();
                Ok(Value::truth(self.known_named(&name).is_some() || matches!(self.lookup(&name), Some(Variable::Array(_)))))
            }
            ("procs" | "commands", _) => names(self.procedures.keys().cloned().collect()),
            ("vars" | "locals", _) => names(self.frames.get(self.current).map(|frame| frame.variables.keys().cloned().collect()).unwrap_or_default()),
            ("globals", _) => names(self.frames.first().map(|frame| frame.variables.keys().cloned().collect()).unwrap_or_default()),
            ("level", []) => Ok(Value::count(self.current)),
            ("level", [level]) => {
                let level = or_fail(level.integer())?;
                let frame = if level > 0 { usize::try_from(level).ok() } else { usize::try_from(level.unsigned_abs()).ok().map(|up| self.frame_above(up)) };
                match frame.and_then(|frame| self.frames.get(frame)) {
                    Some(frame) => Ok(Value::list(frame.call.clone())),
                    None => fail(format!("bad level \"{level}\"")),
                }
            }
            ("args" | "body", [name]) => {
                let name = name.to_text();
                let Some(procedure) = self.procedures.get(plain(&name)) else {
                    return fail(format!("\"{}\" isn't a procedure", &*name));
                };
                Ok(if what == "body" {
                    Value::Text(procedure.body.clone())
                } else {
                    Value::list(procedure.parameters.iter().map(|(name, _)| Value::Text(name.clone())).collect())
                })
            }
            ("default", [name, parameter, variable]) => {
                let (name, parameter) = (name.to_text(), parameter.to_text());
                let default = self.procedures.get(plain(&name)).and_then(|procedure| {
                    procedure.parameters.iter().find(|(known, _)| *known == parameter).map(|(_, default)| default.clone())
                });
                let Some(default) = default else {
                    return fail(format!("procedure \"{}\" doesn't have an argument \"{}\"", &*name, &*parameter));
                };
                let is_there = default.is_some();
                self.write(&variable.to_text(), default.unwrap_or_default())?;
                Ok(Value::truth(is_there))
            }
            ("complete", [text]) => Ok(Value::truth(parse::is_complete(&text.to_text()))),
            ("tclversion", []) => Ok("8.6".into()),
            ("patchlevel", []) => Ok("8.6.0".into()),
            _ => fail(format!(
                "unknown or ambiguous subcommand \"{what}\": must be args, body, commands, complete, default, exists, globals, level, locals, patchlevel, procs, tclversion, or vars"
            )),
        }
    }
}

fn parameters_of(list: &Value) -> Run<Vec<(Text, Option<Value>)>> {
    let mut parameters = Vec::new();
    for parameter in or_fail(list.to_list())?.items() {
        let parts = or_fail(parameter.to_list())?;
        match parts.items() {
            [name] => parameters.push((name.to_text(), None)),
            [name, default] => parameters.push((name.to_text(), Some(default.clone()))),
            [] => return fail("argument with no name"),
            _ => return fail(format!("too many fields in argument specifier \"{}\"", &*parameter.to_text())),
        }
    }
    Ok(parameters)
}

/// The words with single spaces between them and none around them, as `concat` joins them.
fn concatenated(words: &[Value]) -> Value {
    if words.iter().all(|word| matches!(word, Value::List(_))) {
        let items = words.iter().filter_map(|word| word.to_list().ok()).flat_map(|list| list.items().to_vec()).collect();
        return Value::list(items);
    }
    let parts: Vec<String> = words.iter().map(|word| word.to_text().trim().to_owned()).filter(|word| !word.is_empty()).collect();
    Value::text(parts.join(" "))
}

/// The value at a path of indexes, or an empty one where the path leaves the list.
fn at_path(value: &Value, path: &[Value]) -> Run<Value> {
    let mut value = value.clone();
    for index in path {
        let list = or_fail(value.to_list())?;
        let at = place(index, list.items().len())?;
        let Some(item) = usize::try_from(at).ok().and_then(|at| list.items().get(at)) else { return done() };
        value = item.clone();
    }
    Ok(value)
}

fn with_path(value: &Value, path: &[Value], new: &Value) -> Run<Value> {
    let Some((index, rest)) = path.split_first() else { return Ok(new.clone()) };
    let list = or_fail(value.to_list())?;
    let mut items = list.items().to_vec();
    let at = place(index, items.len())?;
    match usize::try_from(at) {
        Ok(at) if at < items.len() => {
            if let Some(item) = items.get_mut(at) {
                *item = with_path(item, rest, new)?;
            }
        }
        Ok(at) if at == items.len() => items.push(with_path(&Value::default(), rest, new)?),
        _ => return fail(format!("index \"{}\" out of range", &*index.to_text())),
    }
    Ok(Value::list(items))
}

impl Interpreter<'_> {
    fn list(&mut self, value: &Value) -> Run<Rc<List>> {
        let list = or_fail(value.to_list())?;
        if !matches!(value, Value::List(_)) {
            self.spend(list.items().len() as u64 / 4)?;
        }
        Ok(list)
    }

    fn lists(&mut self, name: &str, words: &[Value]) -> Run<Value> {
        match (name, words) {
            ("list", _) => Ok(Value::list(words.to_vec())),
            ("llength", [list]) => Ok(Value::count(self.list(list)?.items().len())),
            ("llength", _) => usage("llength list"),
            ("lindex", [list]) => Ok(list.clone()),
            ("lindex", [list, index]) => {
                if index.integer().is_err() {
                    if let Ok(path) = index.to_list() {
                        if path.items().len() != 1 {
                            return at_path(list, path.items());
                        }
                    }
                }
                let list = self.list(list)?;
                let at = place(index, list.items().len())?;
                Ok(usize::try_from(at).ok().and_then(|at| list.items().get(at)).cloned().unwrap_or_default())
            }
            ("lindex", [list, path @ ..]) => at_path(list, path),
            ("lappend", [name, values @ ..]) => {
                let name = name.to_text();
                let list = match self.take(&name) {
                    Some(Value::List(list)) => list,
                    Some(other) => match other.to_list() {
                        Ok(list) => list,
                        Err(message) => {
                            self.write(&name, other)?;
                            return fail(message);
                        }
                    },
                    None => Rc::new(List::new(Vec::new())),
                };
                let list = with_items(list, values.iter().cloned());
                self.write(&name, Value::List(list))
            }
            ("lassign", [list, names @ ..]) => {
                let list = self.list(list)?;
                for (at, name) in names.iter().enumerate() {
                    self.write(&name.to_text(), list.items().get(at).cloned().unwrap_or_default())?;
                }
                Ok(Value::list(list.items().get(names.len()..).unwrap_or_default().to_vec()))
            }
            ("linsert", [list, index, values @ ..]) => {
                let list = self.list(list)?;
                let mut items = list.items().to_vec();
                let is_from_end = index.to_text().starts_with("end");
                let at = place(index, items.len())? + i128::from(is_from_end);
                let at = usize::try_from(at.max(0)).unwrap_or(usize::MAX).min(items.len());
                items.splice(at..at, values.iter().cloned());
                Ok(Value::list(items))
            }
            ("lrange", [list, first, last]) => {
                let list = self.list(list)?;
                let length = list.items().len();
                let range = span(place(first, length)?, place(last, length)?, length);
                Ok(Value::list(list.items().get(range).unwrap_or_default().to_vec()))
            }
            ("lrange", _) => usage("lrange list first last"),
            ("lreplace", [list, first, last, values @ ..]) => {
                let list = self.list(list)?;
                let mut items = list.items().to_vec();
                let range = span(place(first, items.len())?, place(last, items.len())?, items.len());
                items.splice(range, values.iter().cloned());
                Ok(Value::list(items))
            }
            ("lremove", [list, indexes @ ..]) => {
                let list = self.list(list)?;
                let length = list.items().len();
                let gone = indexes.iter().map(|index| place(index, length)).collect::<Run<Vec<_>>>()?;
                let kept = list.items().iter().enumerate().filter(|(at, _)| !gone.contains(&(*at as i128)));
                Ok(Value::list(kept.map(|(_, item)| item.clone()).collect()))
            }
            ("lpop", [name, rest @ ..]) => {
                let name = name.to_text();
                let list = or_fail(self.read_named(&name)?.to_list())?;
                let mut items = list.items().to_vec();
                let at = match rest.first() {
                    Some(index) => place(index, items.len())?,
                    None => items.len() as i128 - 1,
                };
                let Some(at) = usize::try_from(at).ok().filter(|at| *at < items.len()) else { return fail("index out of range") };
                let value = items.remove(at);
                self.write(&name, Value::list(items))?;
                Ok(value)
            }
            ("lset", [name, path @ .., value]) => {
                let name = name.to_text();
                let before = self.read_named(&name)?;
                let listed;
                let path = if let [one] = path {
                    listed = if one.integer().is_ok() { Rc::new(List::new(vec![one.clone()])) } else { or_fail(one.to_list())? };
                    listed.items()
                } else {
                    path
                };
                self.spend(or_fail(before.to_list())?.items().len() as u64 / 8)?;
                let after = with_path(&before, path, value)?;
                self.write(&name, after)
            }
            ("lrepeat", [count, values @ ..]) => {
                let count = usize::try_from(or_fail(count.integer())?).ok();
                let Some(count) = count else { return fail("bad count: must be integer >= 0") };
                self.room(count.saturating_mul(values.len()).saturating_mul(size_of::<Value>() * 2))?;
                self.spend(count.saturating_mul(values.len()) as u64)?;
                Ok(Value::list((0..count).flat_map(|_| values.iter().cloned()).collect()))
            }
            ("lreverse", [list]) => Ok(Value::list(self.list(list)?.items().iter().rev().cloned().collect())),
            ("join", [list, rest @ ..]) if rest.len() < 2 => {
                let separator = rest.first().map_or_else(|| Text::from(" "), Value::to_text);
                let list = self.list(list)?;
                let mut text = String::new();
                for (at, item) in list.items().iter().enumerate() {
                    if at > 0 {
                        text.push_str(&separator);
                    }
                    let item = item.to_text();
                    self.room(text.len() + item.len() + separator.len())?;
                    text.push_str(&item);
                }
                Ok(Value::text(text))
            }
            ("split", [text, rest @ ..]) if rest.len() < 2 => {
                let text = text.to_text();
                let marks = rest.first().map_or_else(|| Text::from(" \n\t\r"), Value::to_text);
                self.spend(text.len() as u64 / 4)?;
                if text.is_empty() {
                    return Ok(Value::list(Vec::new()));
                }
                if marks.is_empty() {
                    self.room(text.len().saturating_mul(size_of::<Value>() * 2))?;
                    return Ok(Value::list(text.chars().map(|letter| Value::text(letter.to_string())).collect()));
                }
                Ok(Value::list(text.split(|letter| marks.contains(letter)).map(Value::from).collect()))
            }
            ("lsearch", _) => self.search(words),
            ("lsort", _) => self.sort(words),
            _ => usage(&format!("{name} arg ?arg ...?")),
        }
    }

    fn search(&mut self, words: &[Value]) -> Run<Value> {
        let [options @ .., list, wanted] = words else { return usage("lsearch ?-option value ...? list pattern") };
        let (mut mode, mut is_all, mut is_inline, mut is_not, mut ignores_case, mut is_number) = ("-glob".to_owned(), false, false, false, false, false);
        let (mut start, mut index) = (None, None);
        let mut rest = options.iter();
        while let Some(option) = rest.next() {
            let option = option.to_text();
            match &*option {
                "-exact" | "-glob" | "-regexp" => mode = option.to_string(),
                "-sorted" | "-bisect" => mode = "-exact".to_owned(),
                "-all" => is_all = true,
                "-inline" => is_inline = true,
                "-not" => is_not = true,
                "-nocase" => ignores_case = true,
                "-integer" | "-real" => is_number = true,
                "-ascii" | "-dictionary" | "-increasing" | "-decreasing" | "-subindices" => {}
                "-start" => start = rest.next(),
                "-index" => index = rest.next(),
                other => return fail(format!("bad option \"{other}\": must be -all, -exact, -glob, -index, -inline, -integer, -nocase, -not, -real, -regexp, or -start")),
            }
        }
        let list = self.list(list)?;
        let length = list.items().len();
        let start = match start {
            Some(start) => usize::try_from(place(start, length)?.max(0)).unwrap_or(usize::MAX),
            None => 0,
        };
        let path = index.map(|index| or_fail(index.to_list())).transpose()?;
        let wanted_text = wanted.to_text();
        let compiled = if mode == "-regexp" { Some(self.pattern(&wanted_text, if ignores_case { "i" } else { "" })?) } else { None };
        let mut found = Vec::new();
        for (at, item) in list.items().iter().enumerate().skip(start) {
            self.spend(1)?;
            let value = match &path {
                Some(path) => at_path(item, path.items())?,
                None => item.clone(),
            };
            let text = value.to_text();
            let fits = match &compiled {
                Some(compiled) => self.matched(|steps| compiled.find(&text, 0, false, steps))?.is_some(),
                None if mode == "-glob" => super::texts::fits_glob(&wanted_text, &text, ignores_case),
                None if is_number => order(&value, wanted) == Some(Ordering::Equal),
                None if ignores_case => text.to_lowercase() == wanted_text.to_lowercase(),
                None => text == wanted_text,
            };
            if fits == is_not {
                continue;
            }
            let result = if is_inline { item.clone() } else { Value::count(at) };
            if !is_all {
                return Ok(result);
            }
            found.push(result);
        }
        Ok(match (is_all, is_inline) {
            (true, _) => Value::list(found),
            (false, true) => Value::default(),
            (false, false) => Value::Integer(-1),
        })
    }

    fn sort(&mut self, words: &[Value]) -> Run<Value> {
        let Some((list, options)) = words.split_last() else { return usage("lsort ?-option value ...? list") };
        let (mut kind, mut is_reversed, mut is_unique, mut ignores_case, mut gives_places) = ("-ascii".to_owned(), false, false, false, false);
        let (mut command, mut index, mut stride) = (None, None, 1);
        let mut rest = options.iter();
        while let Some(option) = rest.next() {
            let option = option.to_text();
            match &*option {
                "-ascii" | "-dictionary" | "-integer" | "-real" => kind = option.to_string(),
                "-increasing" => is_reversed = false,
                "-decreasing" => is_reversed = true,
                "-unique" => is_unique = true,
                "-nocase" => ignores_case = true,
                "-indices" => gives_places = true,
                "-command" => command = rest.next().cloned(),
                "-index" => index = rest.next().map(|index| or_fail(index.to_list())).transpose()?,
                "-stride" => stride = usize::try_from(or_fail(rest.next().map_or(Ok(1), Value::integer))?).unwrap_or(1).max(1),
                other => {
                    return fail(format!(
                        "bad option \"{other}\": must be -ascii, -command, -decreasing, -dictionary, -increasing, -index, -indices, -integer, -nocase, -real, -stride, or -unique"
                    ));
                }
            }
        }
        let list = self.list(list)?;
        if !list.items().len().is_multiple_of(stride) {
            return fail("list size must be a multiple of the stride length");
        }
        self.spend(list.items().len() as u64 * 8)?;
        let mut rows: Vec<Row> = Vec::new();
        for (at, group) in list.items().chunks(stride).enumerate() {
            let key = match (&index, group) {
                (Some(path), group) if stride > 1 => {
                    let (first, rest) = path.items().split_first().map_or((Value::Integer(0), &[][..]), |(first, rest)| (first.clone(), rest));
                    let inside = usize::try_from(place(&first, stride)?).ok().and_then(|at| group.get(at)).cloned().unwrap_or_default();
                    at_path(&inside, rest)?
                }
                (Some(path), [item]) => at_path(item, path.items())?,
                (_, group) => group.first().cloned().unwrap_or_default(),
            };
            let text = key.to_text();
            let number = match kind.as_str() {
                "-integer" => Some(Value::Integer(or_fail(key.integer())?)),
                "-real" => Some(Value::Number(or_fail(key.number())?)),
                _ => None,
            };
            let text = if ignores_case { Text::from(text.to_lowercase()) } else { text };
            rows.push(Row { at, key, text, number, items: group.to_vec() });
        }
        if let Some(command) = &command {
            rows = self.merged(rows, command)?;
            if is_reversed {
                rows.reverse();
            }
        } else {
            let compare = |left: &Row, right: &Row| match (&left.number, &right.number) {
                (Some(Value::Integer(left)), Some(Value::Integer(right))) => left.cmp(right),
                (Some(Value::Number(left)), Some(Value::Number(right))) => left.total_cmp(right),
                _ if kind == "-dictionary" => dictionary_order(&left.text, &right.text),
                _ => left.text.cmp(&right.text),
            };
            rows.sort_by(|left, right| if is_reversed { compare(right, left) } else { compare(left, right) });
            if is_unique {
                let mut kept: Vec<Row> = Vec::with_capacity(rows.len());
                for row in rows {
                    match kept.last_mut() {
                        Some(last) if compare(last, &row).is_eq() => *last = row,
                        _ => kept.push(row),
                    }
                }
                rows = kept;
            }
        }
        if gives_places {
            return Ok(Value::list(rows.iter().map(|row| Value::count(row.at * stride)).collect()));
        }
        Ok(Value::list(rows.into_iter().flat_map(|row| row.items).collect()))
    }

    /// A merge sort: a command that contradicts itself gives some order, and never a crash.
    fn merged(&mut self, mut left: Vec<Row>, command: &Value) -> Run<Vec<Row>> {
        if left.len() < 2 {
            return Ok(left);
        }
        let right = left.split_off(left.len() / 2);
        let left = self.merged(left, command)?;
        let right = self.merged(right, command)?;
        let mut out = Vec::with_capacity(left.len() + right.len());
        let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
        while let (Some(first), Some(second)) = (left.peek(), right.peek()) {
            let mut words = or_fail(command.to_list())?.items().to_vec();
            words.extend([first.key.clone(), second.key.clone()]);
            let answer = self.call(words)?;
            let takes_right = or_fail(answer.integer())? > 0;
            out.extend(if takes_right { right.next() } else { left.next() });
        }
        out.extend(left);
        out.extend(right);
        Ok(out)
    }
}

struct Row {
    at: usize,
    key: Value,
    text: Text,
    number: Option<Value>,
    items: Vec<Value>,
}

/// `x9` before `x10`, and letters without their case first.
fn dictionary_order(left: &str, right: &str) -> Ordering {
    let (mut first, mut second) = (left.chars().peekable(), right.chars().peekable());
    loop {
        match (first.peek().copied(), second.peek().copied()) {
            (None, None) => return left.cmp(right),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) if a.is_ascii_digit() && b.is_ascii_digit() => {
                let digits = |letters: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut digits = String::new();
                    while let Some(digit) = letters.next_if(char::is_ascii_digit) {
                        digits.push(digit);
                    }
                    digits.trim_start_matches('0').to_owned()
                };
                let (a, b) = (digits(&mut first), digits(&mut second));
                let order = a.len().cmp(&b.len()).then_with(|| a.cmp(&b));
                if order.is_ne() {
                    return order;
                }
            }
            (Some(a), Some(b)) => {
                let order = a.to_lowercase().cmp(b.to_lowercase());
                if order.is_ne() {
                    return order;
                }
                first.next();
                second.next();
            }
        }
    }
}

impl Interpreter<'_> {
    fn dict_value(&mut self, value: &Value) -> Run<Rc<Dict>> {
        let dict = or_fail(value.to_dict())?;
        if !matches!(value, Value::Dict(_)) {
            self.spend(dict.entries().len() as u64 / 2)?;
        }
        Ok(dict)
    }

    fn dict_variable(&mut self, name: &str) -> Run<Rc<Dict>> {
        match self.take(name) {
            None => Ok(Rc::new(Dict::new([]))),
            Some(value) => match value.to_dict() {
                Ok(dict) => Ok(dict),
                Err(message) => {
                    self.write(name, value)?;
                    fail(message)
                }
            },
        }
    }

    /// The value at a path of keys; `None` where a key is missing.
    fn dict_path(&mut self, value: &Value, keys: &[Value]) -> Run<Option<Value>> {
        let mut value = value.clone();
        for key in keys {
            let dict = self.dict_value(&value)?;
            match dict.get(&key.to_text()) {
                Some(found) => value = found.clone(),
                None => return Ok(None),
            }
        }
        Ok(Some(value))
    }

    fn dict_with(&mut self, dict: Rc<Dict>, keys: &[Value], new: Option<&Value>) -> Run<Rc<Dict>> {
        let Some((key, rest)) = keys.split_first() else { return Ok(dict) };
        let key = key.to_text();
        if rest.is_empty() {
            return Ok(match new {
                Some(value) => with_entry(dict, key, value.clone()),
                None => without_entry(dict, &key),
            });
        }
        let inner = match (dict.get(&key), new) {
            (Some(value), _) => self.dict_value(&value.clone())?,
            (None, Some(_)) => Rc::new(Dict::new([])),
            (None, None) => return fail(format!("key \"{}\" not known in dictionary", &*key)),
        };
        let inner = self.dict_with(inner, rest, new)?;
        Ok(with_entry(dict, key, Value::Dict(inner)))
    }

    fn dict(&mut self, what: &str, words: &[Value]) -> Run<Value> {
        match (what, words) {
            ("create", _) => {
                let (pairs, odd) = words.as_chunks::<2>();
                if !odd.is_empty() {
                    return usage("dict create ?key value ...?");
                }
                Ok(Value::Dict(Rc::new(Dict::new(pairs.iter().map(|[key, value]| (key.to_text(), value.clone()))))))
            }
            ("get", [dict, keys @ ..]) => match self.dict_path(dict, keys)? {
                Some(value) => Ok(value),
                None => fail(format!("key \"{}\" not known in dictionary", keys.last().map(|key| key.to_text().to_string()).unwrap_or_default())),
            },
            ("getdef" | "getwithdefault", [dict, keys @ .., default]) if !keys.is_empty() => {
                Ok(self.dict_path(dict, keys)?.unwrap_or_else(|| default.clone()))
            }
            ("exists", [dict, keys @ ..]) => match self.dict_path(dict, keys) {
                Ok(found) => Ok(Value::truth(found.is_some())),
                Err(Stop::Fault(_)) => Ok(Value::truth(false)),
                Err(stop) => Err(stop),
            },
            ("size", [dict]) => Ok(Value::count(self.dict_value(dict)?.entries().len())),
            ("keys" | "values", [dict, rest @ ..]) => {
                let dict = self.dict_value(dict)?;
                let pattern = rest.first().map(Value::to_text);
                let parts = dict.entries().iter().map(|(key, value)| if what == "keys" { Value::Text(key.clone()) } else { value.clone() });
                let fits = |part: &Value| pattern.as_ref().is_none_or(|pattern| super::texts::fits_glob(pattern, &part.to_text(), false));
                Ok(Value::list(parts.filter(fits).collect()))
            }
            ("replace", [dict, rest @ ..]) => {
                let mut dict = self.dict_value(dict)?;
                for [key, value] in rest.as_chunks::<2>().0 {
                    dict = with_entry(dict, key.to_text(), value.clone());
                }
                Ok(Value::Dict(dict))
            }
            ("remove", [dict, keys @ ..]) => {
                let mut dict = self.dict_value(dict)?;
                for key in keys {
                    dict = without_entry(dict, &key.to_text());
                }
                Ok(Value::Dict(dict))
            }
            ("merge", _) => {
                let mut merged = Rc::new(Dict::new([]));
                for dict in words {
                    for (key, value) in self.dict_value(dict)?.entries() {
                        merged = with_entry(merged, key.clone(), value.clone());
                    }
                }
                Ok(Value::Dict(merged))
            }
            ("set", [name, keys @ .., value]) if !keys.is_empty() => {
                let name = name.to_text();
                let dict = self.dict_variable(&name)?;
                let dict = self.dict_with(dict, keys, Some(value))?;
                self.write(&name, Value::Dict(dict))
            }
            ("unset", [name, keys @ ..]) if !keys.is_empty() => {
                let name = name.to_text();
                let before = self.known_named(&name).unwrap_or_default();
                let dict = self.dict_value(&before)?;
                let dict = self.dict_with(dict, keys, None)?;
                self.write(&name, Value::Dict(dict))
            }
            ("incr" | "append" | "lappend", [name, key, rest @ ..]) => {
                let (name, key) = (name.to_text(), key.to_text());
                let before = self.known_named(&name).unwrap_or_default();
                let dict = self.dict_value(&before)?;
                let old = dict.get(&key).cloned();
                let new = match what {
                    "incr" => {
                        let by = or_fail(rest.first().map_or(Ok(1), Value::integer))?;
                        let old = or_fail(old.map_or(Ok(0), |old| old.integer()))?;
                        match old.checked_add(by) {
                            Some(number) => Value::Integer(number),
                            None => return fail("integer value too large to represent"),
                        }
                    }
                    "append" => {
                        let mut text = old.unwrap_or_default().to_text();
                        texts(rest).iter().for_each(|more| text.push_str(more));
                        Value::Text(text)
                    }
                    _ => Value::List(with_items(or_fail(old.unwrap_or_default().to_list())?, rest.iter().cloned())),
                };
                drop(before);
                self.take(&name);
                self.write(&name, Value::Dict(with_entry(dict, key, new)))
            }
            ("for" | "map", [names, dict, body]) => {
                let names = texts(or_fail(names.to_list())?.items());
                let [key_name, value_name] = names.as_slice() else { return fail("must have exactly two variable names") };
                let dict = self.dict_value(dict)?;
                let body = self.parsed(&body.to_text())?;
                let mut made = Rc::new(Dict::new([]));
                for (key, value) in dict.entries() {
                    self.spend(1)?;
                    self.write(key_name, Value::Text(key.clone()))?;
                    self.write(value_name, value.clone())?;
                    match self.run(&body) {
                        Ok(value) if what == "map" => {
                            let key = self.read_named(key_name)?.to_text();
                            made = with_entry(made, key, value);
                        }
                        Ok(_) | Err(Stop::Continue) => {}
                        Err(Stop::Break) => break,
                        Err(stop) => return Err(stop),
                    }
                }
                Ok(if what == "map" { Value::Dict(made) } else { Value::default() })
            }
            ("filter", [dict, kind, rest @ ..]) => {
                let dict = self.dict_value(dict)?;
                let kind = kind.to_text();
                let mut kept = Vec::new();
                for (key, value) in dict.entries() {
                    self.spend(1)?;
                    let fits = match (&*kind, rest) {
                        ("key", patterns) => patterns.iter().any(|pattern| super::texts::fits_glob(&pattern.to_text(), key, false)),
                        ("value", patterns) => patterns.iter().any(|pattern| super::texts::fits_glob(&pattern.to_text(), &value.to_text(), false)),
                        ("script", [names, body]) => {
                            let names = texts(or_fail(names.to_list())?.items());
                            let [key_name, value_name] = names.as_slice() else { return fail("must have exactly two variable names") };
                            self.write(key_name, Value::Text(key.clone()))?;
                            self.write(value_name, value.clone())?;
                            match self.eval(body) {
                                Ok(value) => or_fail(value.boolean())?,
                                Err(Stop::Continue) => false,
                                Err(Stop::Break) => break,
                                Err(stop) => return Err(stop),
                            }
                        }
                        _ => return fail(format!("bad filterType \"{}\": must be key, script, or value", &*kind)),
                    };
                    if fits {
                        kept.push((key.clone(), value.clone()));
                    }
                }
                Ok(Value::Dict(Rc::new(Dict::new(kept))))
            }
            ("update", [name, pairs @ .., body]) => {
                let name = name.to_text();
                let dict = or_fail(self.read_named(&name)?.to_dict())?;
                let pairs = pairs.as_chunks::<2>().0;
                for [key, variable] in pairs {
                    if let Some(value) = dict.get(&key.to_text()) {
                        self.write(&variable.to_text(), value.clone())?;
                    }
                }
                let result = self.eval(body);
                let mut dict = or_fail(self.read_named(&name)?.to_dict())?;
                for [key, variable] in pairs {
                    dict = match self.known_named(&variable.to_text()) {
                        Some(value) => with_entry(dict, key.to_text(), value),
                        None => without_entry(dict, &key.to_text()),
                    };
                }
                self.write(&name, Value::Dict(dict))?;
                result
            }
            ("with", [name, keys @ .., body]) => {
                let name = name.to_text();
                let whole = self.read_named(&name)?;
                let Some(inner) = self.dict_path(&whole, keys)? else { return fail("key not known in dictionary") };
                let names: Vec<Text> = self.dict_value(&inner)?.entries().iter().map(|(key, _)| key.clone()).collect();
                for (key, value) in self.dict_value(&inner)?.entries() {
                    self.write_at(&split_name(key).0, split_name(key).1.as_ref(), value.clone())?;
                }
                let result = self.eval(body);
                let whole = self.read_named(&name)?;
                let mut inner = match self.dict_path(&whole, keys)? {
                    Some(inner) => self.dict_value(&inner)?,
                    None => return result,
                };
                for key in names {
                    inner = match self.known_named(&key) {
                        Some(value) => with_entry(inner, key, value),
                        None => without_entry(inner, &key),
                    };
                }
                let changed = if keys.is_empty() {
                    inner
                } else {
                    let whole = self.dict_value(&whole)?;
                    self.dict_with(whole, keys, Some(&Value::Dict(inner)))?
                };
                self.write(&name, Value::Dict(changed))?;
                result
            }
            _ => fail(format!(
                "unknown or ambiguous subcommand \"{what}\": must be append, create, exists, filter, for, get, getdef, getwithdefault, incr, keys, lappend, map, merge, remove, replace, set, size, unset, update, values, or with"
            )),
        }
    }
}
