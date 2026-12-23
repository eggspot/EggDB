//! Runs Perl's syntax tree.

use super::parse::{ARGUMENTS, FAULT, LEFT, LIST_SEPARATOR, RIGHT, TOPIC, pattern_options, shown_pattern};
use super::tree::{
    Block, Expr, Leave, Logic, Matcher, Operator, Piece, Place, Program, Replacement, Sigil, Stmt, StmtKind, Sub, Translation,
};
use super::value::{Array, Code, Hash, Kept, PatternValue, Scalar, Slot, Target, Variable};
use crate::counted::{Text, live_bytes};
use crate::pattern::{Pattern, Spans, group_text};
use crate::{Data, Host, HostError, Limits, ScriptError};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::mem;
use std::rc::Rc;

const STEPS_BETWEEN_CHECKS: u64 = 1024;
const MOST_CALL_DEPTH: usize = 200;
const MOST_CACHED_PATTERNS: usize = 64;
const FIRST_KEPT_CHECK: usize = 4096;

/// What ends the statement that is running.
#[derive(Debug)]
pub(super) enum Stop {
    /// `die`, with its value.
    Die(Scalar),
    /// `return`; the value waits in the interpreter.
    Return,
    Leave(Leave, Option<Rc<str>>),
    /// What no `eval` catches.
    Fatal(Box<ScriptError>),
}

pub(super) type Run<T> = Result<T, Stop>;

/// How many values the place that asks wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Want {
    Nothing,
    Scalar,
    List,
}

/// What an expression gave: one value, or a list whose places may be variables'.
#[derive(Debug)]
pub(super) enum Given {
    One(Scalar),
    Many(Vec<Slot>),
}

impl Given {
    pub(super) fn scalar(self) -> Scalar {
        match self {
            Self::One(value) => value,
            Self::Many(values) => values.last().map(Slot::get).unwrap_or_default(),
        }
    }

    pub(super) fn append_to(self, out: &mut Vec<Slot>) {
        match self {
            Self::One(value) => out.push(Slot::new(value)),
            Self::Many(values) => out.extend(values),
        }
    }
}

struct Pad {
    variables: Vec<Variable>,
    /// Which variables their `my` has made already.
    made: Vec<bool>,
    wants: Want,
    called_from: u32,
    name: Rc<str>,
}

/// The last match.
#[derive(Debug)]
pub(super) struct Matched {
    text: Text,
    spans: Spans,
    names: Vec<(String, usize)>,
}

enum Saved {
    Global(u32, Variable),
    Entry(Rc<Hash>, Text, Option<Slot>),
    Element(Rc<Array>, usize, Slot),
}

pub(super) struct Interpreter<'h> {
    pub(super) globals: Vec<Variable>,
    global_places: BTreeMap<(Sigil, Rc<str>), u32>,
    /// The package variables that only code kept in `%_SHARED` names.
    added_globals: Vec<(Sigil, Rc<str>)>,
    subs: BTreeMap<Rc<str>, Rc<Code>>,
    pads: Vec<Pad>,
    pub(super) host: &'h mut dyn Host,
    limits: Limits,
    steps: u64,
    bytes_before: usize,
    pub(super) line: u32,
    returned: Given,
    saved: Vec<Saved>,
    matched: Option<Rc<Matched>>,
    patterns: Vec<(Text, Rc<str>, Rc<Pattern>)>,
    kept: Vec<Kept>,
    kept_check: usize,
    /// The error the database raised last, with the text `$@` gets for it.
    pub(super) raised: Option<(String, HostError)>,
    pub(super) rows: Vec<Data>,
    pub(super) row_bytes: usize,
    pub(super) cursors: BTreeMap<String, std::collections::VecDeque<Scalar>>,
    pub(super) plans: BTreeMap<String, (String, Vec<String>)>,
    pub(super) made_names: u64,
    pub(super) seed: Option<u64>,
}

fn container(sigil: Sigil) -> Variable {
    match sigil {
        Sigil::Scalar => Variable::Scalar(Slot::new(Scalar::Undef)),
        Sigil::Array => Variable::Array(Rc::new(Array::default())),
        Sigil::Hash => Variable::Hash(Rc::new(Hash::default())),
    }
}

fn is_list(target: &Expr) -> bool {
    match target {
        Expr::My(variables, has_parentheses) => *has_parentheses || matches!(variables.as_slice(), [Some((Sigil::Array | Sigil::Hash, _))]),
        Expr::Variable(sigil, _) | Expr::Follow(sigil, _) => *sigil != Sigil::Scalar,
        Expr::List(_) | Expr::Elements(..) | Expr::Entries(..) => true,
        Expr::Local(inner) => is_list(inner),
        _ => false,
    }
}

/// The values with places of their own, ready to be kept.
pub(super) fn owned(values: Vec<Slot>) -> Vec<Slot> {
    values.into_iter().map(|slot| if slot.is_shared() { Slot::new(slot.get()) } else { slot }).collect()
}

impl<'h> Interpreter<'h> {
    pub(super) fn new(program: &Program, limits: Limits, host: &'h mut dyn Host) -> Self {
        let globals: Vec<Variable> = program.globals.iter().map(|(sigil, _)| container(*sigil)).collect();
        let global_places = program.globals.iter().enumerate().map(|(at, (sigil, name))| ((*sigil, Rc::clone(name)), at as u32)).collect();
        let mut made = Self {
            globals,
            global_places,
            added_globals: Vec::new(),
            subs: BTreeMap::new(),
            pads: Vec::new(),
            host,
            limits,
            steps: 0,
            bytes_before: live_bytes(),
            line: 1,
            returned: Given::One(Scalar::Undef),
            saved: Vec::new(),
            matched: None,
            patterns: Vec::new(),
            kept: Vec::new(),
            kept_check: FIRST_KEPT_CHECK,
            raised: None,
            rows: Vec::new(),
            row_bytes: 0,
            cursors: BTreeMap::new(),
            plans: BTreeMap::new(),
            made_names: 0,
            seed: None,
        };
        if let Some(Variable::Scalar(separator)) = made.globals.get(LIST_SEPARATOR as usize) {
            separator.set(Scalar::text(" "));
        }
        if let Some(Variable::Scalar(fault)) = made.globals.get(FAULT as usize) {
            fault.set(Scalar::text(""));
        }
        made
    }

    /// Runs the whole program with `arguments` in `@_`.
    pub(super) fn run(&mut self, program: &Program, arguments: Vec<Slot>, wants: Want) -> Run<Given> {
        self.open_pad(&program.main, &[], wants);
        for sub in &program.subs {
            let captured = self.captured(sub);
            self.subs.insert(Rc::clone(&sub.name), Code::new(Rc::clone(sub), captured));
        }
        self.set_global(ARGUMENTS, Variable::Array(Array::of(arguments)));
        let result = self.body(&program.main.body, wants);
        self.pads.clear();
        result.map(|given| match given {
            Given::Many(values) => Given::Many(owned(values)),
            one => one,
        })
    }

    /// The names of all package variables, in the order of their places.
    pub(super) fn global_names(&self, program: &Program) -> Vec<(Sigil, Rc<str>)> {
        program.globals.iter().chain(&self.added_globals).cloned().collect()
    }

    /// Makes the package variables that only `program` names.
    pub(super) fn add_globals(&mut self, program: &Program) {
        for (sigil, name) in program.globals.iter().skip(self.globals.len()) {
            self.global_places.insert((*sigil, Rc::clone(name)), self.globals.len() as u32);
            self.globals.push(container(*sigil));
            self.added_globals.push((*sigil, Rc::clone(name)));
        }
    }

    /// Lets go of everything a reference leads to, so that values that lead to themselves don't
    /// outlive the run.
    pub(super) fn finish(&mut self) {
        self.subs.clear();
        self.pads.clear();
        self.saved.clear();
        self.globals.clear();
        self.cursors.clear();
        for kept in mem::take(&mut self.kept) {
            kept.clear();
        }
    }

    pub(super) fn keep(&mut self, kept: Kept) {
        self.kept.push(kept);
        if self.kept.len() > self.kept_check {
            self.kept.retain(Kept::is_alive);
            self.kept_check = (self.kept.len() * 2).max(FIRST_KEPT_CHECK);
        }
    }

    pub(super) fn array_reference(&mut self, items: Vec<Slot>) -> Scalar {
        let array = Array::of(items);
        self.keep(Kept::Array(Rc::downgrade(&array)));
        Scalar::Ref(Target::Array(array))
    }

    pub(super) fn hash_reference(&mut self, entries: BTreeMap<Text, Slot>) -> Scalar {
        let hash = Hash::of(entries);
        self.keep(Kept::Hash(Rc::downgrade(&hash)));
        Scalar::Ref(Target::Hash(hash))
    }

    pub(super) fn fatal<T>(&self, message: &str) -> Run<T> {
        Err(Stop::Fatal(Box::new(ScriptError::limit(self.line, message))))
    }

    /// `die` with a message that says where.
    pub(super) fn die<T>(&self, message: impl AsRef<str>) -> Run<T> {
        Err(Stop::Die(Scalar::text(format!("{} at line {}.\n", message.as_ref(), self.line))))
    }

    /// An error of the database, which an `eval` can catch unless the statement must end.
    pub(super) fn host_fault<T>(&mut self, error: HostError) -> Run<T> {
        if error.is_final {
            return Err(Stop::Fatal(Box::new(ScriptError::of_host(error, self.line))));
        }
        let text = format!("{} at line {}.\n", error.message, self.line);
        self.raised = Some((text.clone(), error));
        Err(Stop::Die(Scalar::text(text)))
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
}

impl Interpreter<'_> {
    fn open_pad(&mut self, sub: &Sub, captured: &[Variable], wants: Want) {
        let mut variables: Vec<Variable> = sub.variables.iter().map(|sigil| container(*sigil)).collect();
        let mut made = vec![false; variables.len()];
        for ((_, inner), variable) in sub.captures.iter().zip(captured) {
            if let Some(place) = variables.get_mut(*inner as usize) {
                *place = variable.clone();
            }
            if let Some(is_made) = made.get_mut(*inner as usize) {
                *is_made = true;
            }
        }
        self.pads.push(Pad { variables, made, wants, called_from: self.line, name: Rc::clone(&sub.name) });
    }

    fn captured(&mut self, sub: &Sub) -> Vec<Variable> {
        let mut captured = Vec::with_capacity(sub.captures.len());
        for (outer, _) in &sub.captures {
            let variable = self.variable(Place::Own(*outer));
            self.keep_variable(&variable);
            captured.push(variable);
        }
        captured
    }

    fn keep_variable(&mut self, variable: &Variable) {
        self.keep(match variable {
            Variable::Scalar(slot) => Kept::scalar(slot),
            Variable::Array(array) => Kept::Array(Rc::downgrade(array)),
            Variable::Hash(hash) => Kept::Hash(Rc::downgrade(hash)),
        });
    }

    fn variable(&self, place: Place) -> Variable {
        let found = match place {
            Place::Own(at) => self.pads.last().and_then(|pad| pad.variables.get(at as usize)),
            Place::Global(at) => self.globals.get(at as usize),
        };
        found.cloned().unwrap_or_else(|| container(Sigil::Scalar))
    }

    fn set_variable(&mut self, place: Place, variable: Variable) {
        let found = match place {
            Place::Own(at) => self.pads.last_mut().and_then(|pad| pad.variables.get_mut(at as usize)),
            Place::Global(at) => self.globals.get_mut(at as usize),
        };
        if let Some(found) = found {
            *found = variable;
        }
    }

    pub(super) fn set_global(&mut self, at: u32, variable: Variable) {
        self.set_variable(Place::Global(at), variable);
    }

    fn variable_slot(&self, place: Place) -> Slot {
        match self.variable(place) {
            Variable::Scalar(slot) => slot,
            _ => Slot::new(Scalar::Undef),
        }
    }

    fn variable_array(&self, place: Place) -> Rc<Array> {
        match self.variable(place) {
            Variable::Array(array) => array,
            _ => Rc::new(Array::default()),
        }
    }

    fn variable_hash(&self, place: Place) -> Rc<Hash> {
        match self.variable(place) {
            Variable::Hash(hash) => hash,
            _ => Rc::new(Hash::default()),
        }
    }

    /// What `my` does when it runs: the variable is new, unless this is its first time.
    fn declare(&mut self, sigil: Sigil, at: u32) -> Variable {
        let place = Place::Own(at);
        let variable = self.variable(place);
        let is_made = self.pads.last_mut().and_then(|pad| pad.made.get_mut(at as usize)).is_some_and(|made| mem::replace(made, true));
        if !is_made {
            return variable;
        }
        let fresh = container(sigil);
        self.set_variable(place, fresh.clone());
        fresh
    }

    pub(super) fn call_line(&self, up: usize) -> Option<(u32, Rc<str>, Want)> {
        let at = self.pads.len().checked_sub(up + 1)?;
        if at == 0 {
            return None;
        }
        self.pads.get(at).map(|pad| (pad.called_from, Rc::clone(&pad.name), pad.wants))
    }

    pub(super) fn sub_named(&self, name: &str) -> Option<Rc<Code>> {
        self.subs.get(name).cloned()
    }

    fn package_array(&self, class: &str) -> Option<Rc<Array>> {
        let name: Rc<str> = if class == "main" { Rc::from("ISA") } else { Rc::from(format!("{class}::ISA")) };
        let at = self.global_places.get(&(Sigil::Array, name))?;
        Some(self.variable_array(Place::Global(*at)))
    }

    pub(super) fn parents(&self, class: &str) -> Vec<Text> {
        let Some(array) = self.package_array(class) else { return Vec::new() };
        array.items.borrow().iter().map(|slot| slot.with(Scalar::shared_text)).collect()
    }

    pub(super) fn method(&self, class: &str, name: &str, depth: usize) -> Option<Rc<Code>> {
        let full = if class == "main" { name.to_owned() } else { format!("{class}::{name}") };
        if let Some(code) = self.sub_named(&full) {
            return Some(code);
        }
        if depth > MOST_CALL_DEPTH / 4 {
            return None;
        }
        self.parents(class).iter().find_map(|parent| self.method(parent, name, depth + 1))
    }

    pub(super) fn is_a(&self, class: &str, wanted: &str, depth: usize) -> bool {
        class == wanted || depth < MOST_CALL_DEPTH / 4 && self.parents(class).iter().any(|parent| self.is_a(parent, wanted, depth + 1))
    }

    /// Calls a subroutine with `arguments` as its `@_`.
    pub(super) fn call(&mut self, code: &Rc<Code>, arguments: Rc<Array>, wants: Want) -> Run<Given> {
        self.spend(4)?;
        if self.pads.len() > MOST_CALL_DEPTH {
            return self.fatal("the function calls itself too deeply");
        }
        if let Err(error) = self.host.check_stack() {
            return Err(Stop::Fatal(Box::new(ScriptError::of_host(error, self.line))));
        }
        let outer_line = self.line;
        let outer_arguments = self.variable(Place::Global(ARGUMENTS));
        let outer_match = self.matched.clone();
        let mark = self.saved.len();
        self.open_pad(&code.sub, &code.captured, wants);
        self.set_global(ARGUMENTS, Variable::Array(arguments));
        let result = self.body(&code.sub.body, wants);
        self.pads.pop();
        self.restore(mark);
        self.set_global(ARGUMENTS, outer_arguments);
        self.matched = outer_match;
        if result.is_ok() {
            self.line = outer_line;
        }
        Ok(match result? {
            Given::Many(values) => Given::Many(owned(values)),
            one => one,
        })
    }

    /// A subroutine's statements, with what `return` or the last statement gives.
    fn body(&mut self, body: &Block, wants: Want) -> Run<Given> {
        match self.block_value(body, wants) {
            Err(Stop::Return) => Ok(mem::replace(&mut self.returned, Given::One(Scalar::Undef))),
            Err(Stop::Leave(leave, label)) => {
                let word = match leave {
                    Leave::Next => "next",
                    Leave::Last => "last",
                    Leave::Redo => "redo",
                };
                match label {
                    Some(label) => self.die(format!("Label not found for \"{word} {label}\"")),
                    None => self.die(format!("Can't \"{word}\" outside a loop block")),
                }
            }
            other => other,
        }
    }

    fn restore(&mut self, mark: usize) {
        while self.saved.len() > mark {
            match self.saved.pop() {
                Some(Saved::Global(at, variable)) => self.set_global(at, variable),
                Some(Saved::Entry(hash, key, Some(slot))) => drop(hash.entries.borrow_mut().insert(key, slot)),
                Some(Saved::Entry(hash, key, None)) => drop(hash.entries.borrow_mut().remove(&*key)),
                Some(Saved::Element(array, at, slot)) => {
                    if let Some(place) = array.items.borrow_mut().get_mut(at) {
                        *place = slot;
                    }
                }
                None => return,
            }
        }
    }

    pub(super) fn block(&mut self, block: &Block) -> Run<()> {
        let mark = self.saved.len();
        let result = block.statements.iter().try_for_each(|statement| self.statement(statement));
        if block.has_local {
            self.restore(mark);
        }
        result
    }

    /// Runs a block whose last statement gives its value.
    pub(super) fn block_value(&mut self, block: &Block, wants: Want) -> Run<Given> {
        let mark = self.saved.len();
        let result = self.statements_value(&block.statements, wants);
        if !block.has_local {
            return result;
        }
        let result = match result {
            Ok(Given::Many(values)) => Ok(Given::Many(owned(values))),
            other => other,
        };
        self.restore(mark);
        result
    }

    fn statements_value(&mut self, statements: &[Stmt], wants: Want) -> Run<Given> {
        let nothing = if wants == Want::List { Given::Many(Vec::new()) } else { Given::One(Scalar::Undef) };
        let Some((last, before)) = statements.split_last() else { return Ok(nothing) };
        for statement in before {
            self.statement(statement)?;
        }
        match &last.kind {
            StmtKind::Expr(expr) => {
                self.line = last.line;
                self.spend(1)?;
                self.given(expr, wants)
            }
            StmtKind::If(branches, otherwise) => {
                self.line = last.line;
                self.spend(1)?;
                for (test, body) in branches {
                    let value = self.scalar(test)?;
                    if value.is_true() {
                        return self.block_value(body, wants);
                    }
                }
                match otherwise {
                    Some(body) => self.block_value(body, wants),
                    None => Ok(nothing),
                }
            }
            StmtKind::Block(body, None) => match self.block_value(body, wants) {
                Err(Stop::Leave(Leave::Last | Leave::Next, None)) => Ok(nothing),
                other => other,
            },
            _ => {
                self.statement(last)?;
                Ok(nothing)
            }
        }
    }

    /// Runs a loop's body once; answers whether the loop goes on.
    fn turn(&mut self, body: &Block, label: &Option<Rc<str>>) -> Run<bool> {
        loop {
            let result = self.block(body);
            let Err(Stop::Leave(leave, wanted)) = result else {
                return result.map(|()| true);
            };
            if wanted.is_some() && wanted != *label {
                return Err(Stop::Leave(leave, wanted));
            }
            match leave {
                Leave::Next => return Ok(true),
                Leave::Last => return Ok(false),
                Leave::Redo => self.spend(1)?,
            }
        }
    }

    fn statement(&mut self, statement: &Stmt) -> Run<()> {
        self.line = statement.line;
        self.spend(1)?;
        match &statement.kind {
            StmtKind::Expr(expr) => self.void(expr),
            StmtKind::If(branches, otherwise) => {
                for (test, body) in branches {
                    if self.scalar(test)?.is_true() {
                        return self.block(body);
                    }
                }
                otherwise.as_ref().map_or(Ok(()), |body| self.block(body))
            }
            StmtKind::While { test, is_until, body, next, label, tests_last } => {
                let mut is_first = *tests_last;
                loop {
                    let goes_on = match test {
                        Some(test) if !is_first => self.scalar(test)?.is_true() != *is_until,
                        _ => true,
                    };
                    is_first = false;
                    if !goes_on || !self.turn(body, label)? {
                        return Ok(());
                    }
                    if let Some(next) = next {
                        self.block(next)?;
                    }
                    self.line = statement.line;
                    self.spend(1)?;
                }
            }
            StmtKind::For { start, test, step, body, label } => {
                if let Some(start) = start {
                    self.void(start)?;
                }
                loop {
                    if let Some(test) = test {
                        if !self.scalar(test)?.is_true() {
                            return Ok(());
                        }
                    }
                    if !self.turn(body, label)? {
                        return Ok(());
                    }
                    if let Some(step) = step {
                        self.void(step)?;
                    }
                    self.line = statement.line;
                    self.spend(1)?;
                }
            }
            StmtKind::Each { variable, list, body, label } => {
                let outer = self.variable(*variable);
                let result = self.for_each(*variable, list, body, label);
                self.set_variable(*variable, outer);
                result
            }
            StmtKind::Block(body, label) => self.turn(body, label).map(|_| ()),
        }
    }

    fn for_each(&mut self, variable: Place, list: &Expr, body: &Block, label: &Option<Rc<str>>) -> Run<()> {
        let range = match list {
            Expr::Range(from, to) => Some((from, to)),
            Expr::List(items) => match items.as_slice() {
                [Expr::Range(from, to)] => Some((from, to)),
                _ => None,
            },
            _ => None,
        };
        if let Some((from, to)) = range {
            let (from, to) = (self.scalar(from)?, self.scalar(to)?);
            if from.looks_like_number() || from.is_undef() {
                for number in from.to_integer()..=to.to_integer() {
                    self.spend(1)?;
                    self.set_variable(variable, Variable::Scalar(Slot::new(Scalar::Integer(number))));
                    if !self.turn(body, label)? {
                        break;
                    }
                }
                return Ok(());
            }
        }
        let mut values = Vec::new();
        self.list(list, &mut values)?;
        for slot in values {
            self.spend(1)?;
            self.set_variable(variable, Variable::Scalar(slot));
            if !self.turn(body, label)? {
                break;
            }
        }
        Ok(())
    }

    fn void(&mut self, expr: &Expr) -> Run<()> {
        match expr {
            Expr::List(items) => items.iter().try_for_each(|item| self.void(item)),
            Expr::Logic(logic, left, right) => {
                let left = self.scalar(left)?;
                if goes_right(*logic, &left) { self.void(right) } else { Ok(()) }
            }
            Expr::Choice(parts) => {
                let (test, yes, no) = &**parts;
                if self.scalar(test)?.is_true() { self.void(yes) } else { self.void(no) }
            }
            Expr::Assign(target, value, _) if !is_list(target) => {
                let value = self.scalar(value)?;
                self.store(target, value)
            }
            Expr::Do(block) => self.block(block),
            Expr::CallCode(..) | Expr::CallNamed(..) | Expr::CallMethod { .. } | Expr::Eval(_) | Expr::Function(..) => {
                self.given(expr, Want::Nothing).map(|_| ())
            }
            _ => self.scalar(expr).map(|_| ()),
        }
    }

    pub(super) fn given(&mut self, expr: &Expr, wants: Want) -> Run<Given> {
        match expr {
            Expr::CallCode(code, arguments, line) => {
                let code = self.scalar(code)?;
                let code = self.code_of(&code)?;
                let arguments = self.call_arguments(arguments.as_deref())?;
                self.line = *line;
                self.call(&code, arguments, wants)
            }
            Expr::CallNamed(name, arguments, line) => {
                let Some(code) = self.sub_named(name) else {
                    self.line = *line;
                    let shown = if name.contains("::") { name.to_string() } else { format!("main::{name}") };
                    return self.die(format!("Undefined subroutine &{shown} called"));
                };
                let arguments = self.call_arguments(arguments.as_deref())?;
                self.line = *line;
                self.call(&code, arguments, wants)
            }
            Expr::CallMethod { object, name, dynamic, above, arguments, line } => {
                self.call_method(object, name, dynamic.as_deref(), above.as_deref(), arguments, *line, wants)
            }
            Expr::Function(name, arguments, line) => {
                self.line = *line;
                self.function(name, arguments, wants)
            }
            Expr::Do(block) => self.block_value(block, wants),
            Expr::Eval(block) => self.eval(block, wants),
            Expr::Choice(parts) => {
                let (test, yes, no) = &**parts;
                let branch = if self.scalar(test)?.is_true() { yes } else { no };
                self.given(branch, wants)
            }
            _ if wants == Want::List => {
                let mut values = Vec::new();
                self.list(expr, &mut values)?;
                Ok(Given::Many(values))
            }
            _ => Ok(Given::One(self.scalar(expr)?)),
        }
    }

    fn call_arguments(&mut self, arguments: Option<&[Expr]>) -> Run<Rc<Array>> {
        let Some(arguments) = arguments else {
            return Ok(self.variable_array(Place::Global(ARGUMENTS)));
        };
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            self.list(argument, &mut values)?;
        }
        self.spend(values.len() as u64 / 8)?;
        Ok(Array::of(values))
    }

    pub(super) fn code_of(&mut self, value: &Scalar) -> Run<Rc<Code>> {
        match value {
            Scalar::Ref(Target::Code(code)) => Ok(Rc::clone(code)),
            Scalar::Text(name) => match self.sub_named(name) {
                Some(code) => Ok(code),
                None => self.die(format!("Undefined subroutine &main::{} called", &**name)),
            },
            Scalar::Undef => self.die("Can't use an undefined value as a subroutine reference"),
            _ => self.die("Not a CODE reference"),
        }
    }

    #[expect(clippy::too_many_arguments, reason = "the parts of one kind of expression")]
    fn call_method(
        &mut self,
        object: &Expr,
        name: &str,
        dynamic: Option<&Expr>,
        above: Option<&str>,
        arguments: &[Expr],
        line: u32,
        wants: Want,
    ) -> Run<Given> {
        let object = self.scalar(object)?;
        let dynamic = dynamic.map(|name| self.scalar(name)).transpose()?;
        let mut values = vec![Slot::new(object.clone())];
        for argument in arguments {
            self.list(argument, &mut values)?;
        }
        self.line = line;
        if let Some(Scalar::Ref(Target::Code(code))) = &dynamic {
            return self.call(code, Array::of(values), wants);
        }
        let dynamic = dynamic.map(|name| name.to_text());
        let name = dynamic.as_deref().unwrap_or(name);
        let class = match &object {
            Scalar::Ref(target) => match target.class() {
                Some(class) => class.to_string(),
                None => return self.die(format!("Can't call method \"{name}\" on unblessed reference")),
            },
            Scalar::Undef => return self.die(format!("Can't call method \"{name}\" on an undefined value")),
            text => {
                let class = text.to_text();
                if class.is_empty() {
                    return self.die(format!("Can't call method \"{name}\" without a package or object reference"));
                }
                class
            }
        };
        let found = match above {
            Some(package) => self.parents(package).iter().find_map(|parent| self.method(parent, name, 0)),
            None => match name.rsplit_once("::") {
                Some((class, name)) => self.method(class, name, 0),
                None => self.method(&class, name, 0),
            },
        };
        if let Some(code) = found {
            return self.call(&code, Array::of(values), wants);
        }
        let argument = values.get(1).map(Slot::get).unwrap_or_default().to_text();
        match name {
            "isa" | "DOES" => Ok(Given::One(Scalar::truth(self.is_a(&class, &argument, 0)))),
            "can" => Ok(Given::One(self.method(&class, &argument, 0).map_or_else(|| Scalar::text(""), |code| Scalar::Ref(Target::Code(code))))),
            "import" | "unimport" => Ok(Given::One(Scalar::Undef)),
            _ => self.die(format!("Can't locate object method \"{name}\" via package \"{class}\"")),
        }
    }

    fn eval(&mut self, block: &Block, wants: Want) -> Run<Given> {
        let mark = self.saved.len();
        let pads = self.pads.len();
        let result = self.block_value(block, wants);
        let failed = match result {
            Err(Stop::Die(value)) => value,
            other => {
                if !matches!(other, Err(Stop::Fatal(_))) {
                    self.set_fault(Scalar::text(""));
                }
                return other;
            }
        };
        self.pads.truncate(pads);
        self.restore(mark);
        self.set_fault(failed);
        Ok(if wants == Want::List { Given::Many(Vec::new()) } else { Given::One(Scalar::Undef) })
    }

    fn set_fault(&mut self, value: Scalar) {
        self.variable_slot(Place::Global(FAULT)).set(value);
    }
}

fn goes_right(logic: Logic, left: &Scalar) -> bool {
    match logic {
        Logic::And => left.is_true(),
        Logic::Or => !left.is_true(),
        Logic::Defined => left.is_undef(),
    }
}

impl Interpreter<'_> {
    /// The array an expression names. `creates` makes one where a reference is missing.
    pub(super) fn array(&mut self, expr: &Expr, creates: bool) -> Run<Option<Rc<Array>>> {
        match expr {
            Expr::Variable(Sigil::Array, place) => Ok(Some(self.variable_array(*place))),
            Expr::My(variables, _) => match variables.first() {
                Some(Some((Sigil::Array, at))) => match self.declare(Sigil::Array, *at) {
                    Variable::Array(array) => Ok(Some(array)),
                    _ => Ok(None),
                },
                _ => self.die("Not an ARRAY reference"),
            },
            Expr::Local(inner) => {
                self.localize(inner)?;
                self.array(inner, creates)
            }
            Expr::Follow(Sigil::Array, inner) => {
                if creates && is_place(inner) {
                    let slot = self.slot(inner)?;
                    if slot.with(Scalar::is_undef) {
                        let fresh = self.array_reference(Vec::new());
                        slot.set(fresh);
                    }
                    let value = slot.get();
                    return self.array_of(&value).map(Some);
                }
                let value = self.scalar(inner)?;
                if value.is_undef() { Ok(None) } else { self.array_of(&value).map(Some) }
            }
            other => {
                let value = self.scalar(other)?;
                self.array_of(&value).map(Some)
            }
        }
    }

    pub(super) fn array_of(&self, value: &Scalar) -> Run<Rc<Array>> {
        match value {
            Scalar::Ref(Target::Array(array)) => Ok(Rc::clone(array)),
            Scalar::Ref(_) => self.die("Not an ARRAY reference"),
            Scalar::Undef => self.die("Can't use an undefined value as an ARRAY reference"),
            other => self.die(format!("Can't use string (\"{}\") as an ARRAY ref while \"strict refs\" in use", shortened(&other.to_text()))),
        }
    }

    pub(super) fn hash(&mut self, expr: &Expr, creates: bool) -> Run<Option<Rc<Hash>>> {
        match expr {
            Expr::Variable(Sigil::Hash, place) => Ok(Some(self.variable_hash(*place))),
            Expr::My(variables, _) => match variables.first() {
                Some(Some((Sigil::Hash, at))) => match self.declare(Sigil::Hash, *at) {
                    Variable::Hash(hash) => Ok(Some(hash)),
                    _ => Ok(None),
                },
                _ => self.die("Not a HASH reference"),
            },
            Expr::Local(inner) => {
                self.localize(inner)?;
                self.hash(inner, creates)
            }
            Expr::Follow(Sigil::Hash, inner) => {
                if creates && is_place(inner) {
                    let slot = self.slot(inner)?;
                    if slot.with(Scalar::is_undef) {
                        let fresh = self.hash_reference(BTreeMap::new());
                        slot.set(fresh);
                    }
                    let value = slot.get();
                    return self.hash_of(&value).map(Some);
                }
                let value = self.scalar(inner)?;
                if value.is_undef() { Ok(None) } else { self.hash_of(&value).map(Some) }
            }
            other => {
                let value = self.scalar(other)?;
                self.hash_of(&value).map(Some)
            }
        }
    }

    pub(super) fn hash_of(&self, value: &Scalar) -> Run<Rc<Hash>> {
        match value {
            Scalar::Ref(Target::Hash(hash)) => Ok(Rc::clone(hash)),
            Scalar::Ref(_) => self.die("Not a HASH reference"),
            Scalar::Undef => self.die("Can't use an undefined value as a HASH reference"),
            other => self.die(format!("Can't use string (\"{}\") as a HASH ref while \"strict refs\" in use", shortened(&other.to_text()))),
        }
    }

    pub(super) fn array_slot(&mut self, array: &Array, at: i64) -> Run<Slot> {
        let Some(place) = array.place(at) else {
            return self.die(format!("Modification of non-creatable array value attempted, subscript {at}"));
        };
        let length = array.len();
        if place >= length {
            self.resize(array, place + 1)?;
        }
        Ok(array.items.borrow().get(place).cloned().unwrap_or_else(|| Slot::new(Scalar::Undef)))
    }

    pub(super) fn resize(&mut self, array: &Array, length: usize) -> Run<()> {
        let before = array.len();
        if length > before {
            self.room((length - before).saturating_mul(size_of::<Scalar>() * 4))?;
            self.spend((length - before) as u64)?;
        }
        array.items.borrow_mut().resize_with(length, || Slot::new(Scalar::Undef));
        Ok(())
    }

    /// The place an expression names, made when it is missing.
    pub(super) fn slot(&mut self, expr: &Expr) -> Run<Slot> {
        match expr {
            Expr::Variable(Sigil::Scalar, place) => Ok(self.variable_slot(*place)),
            Expr::My(variables, _) => match variables.first() {
                Some(Some((Sigil::Scalar, at))) => match self.declare(Sigil::Scalar, *at) {
                    Variable::Scalar(slot) => Ok(slot),
                    _ => Ok(Slot::new(Scalar::Undef)),
                },
                _ => self.die("Can't modify a list as one value"),
            },
            Expr::Local(inner) => {
                self.localize(inner)?;
                self.slot(inner)
            }
            Expr::Element(container, index) => {
                let array = self.array(container, true)?.unwrap_or_default();
                let at = self.scalar(index)?.to_integer();
                self.array_slot(&array, at)
            }
            Expr::Entry(container, key) => {
                let hash = self.hash(container, true)?.unwrap_or_default();
                let key = self.scalar(key)?.shared_text();
                Ok(hash.slot(&key))
            }
            Expr::Follow(Sigil::Scalar, inner) => {
                let place = if is_place(inner) { self.slot(inner)? } else { Slot::new(self.scalar(inner)?) };
                match place.get() {
                    Scalar::Ref(Target::Scalar(slot)) => Ok(slot),
                    Scalar::Undef => {
                        let slot = Slot::new(Scalar::Undef);
                        self.keep(Kept::scalar(&slot));
                        place.set(Scalar::Ref(Target::Scalar(slot.clone())));
                        Ok(slot)
                    }
                    _ => self.die("Not a SCALAR reference"),
                }
            }
            Expr::Choice(parts) => {
                let (test, yes, no) = &**parts;
                if self.scalar(test)?.is_true() { self.slot(yes) } else { self.slot(no) }
            }
            Expr::Assign(target, ..) | Expr::Update(_, target, ..) | Expr::UpdateLogic(_, target, _) | Expr::Step(_, true, target) => {
                self.void(expr)?;
                match &**target {
                    Expr::My(variables, _) => match variables.first() {
                        Some(Some((_, at))) => Ok(self.variable_slot(Place::Own(*at))),
                        _ => self.die("Can't modify a list as one value"),
                    },
                    Expr::Local(inner) => self.slot(inner),
                    other => self.slot(other),
                }
            }
            Expr::List(items) if items.len() == 1 => match items.first() {
                Some(item) => self.slot(item),
                None => Ok(Slot::new(Scalar::Undef)),
            },
            other => Ok(Slot::new(self.scalar(other)?)),
        }
    }

    fn localize(&mut self, expr: &Expr) -> Run<()> {
        match expr {
            Expr::Variable(sigil, Place::Global(at)) => {
                let before = self.variable(Place::Global(*at));
                self.saved.push(Saved::Global(*at, before));
                self.set_global(*at, container(*sigil));
                Ok(())
            }
            Expr::Variable(..) => self.die("Can't localize lexical variable"),
            Expr::Entry(container, key) => {
                let hash = self.hash(container, true)?.unwrap_or_default();
                let key = self.scalar(key)?.shared_text();
                let before = hash.entries.borrow_mut().remove(&*key);
                self.saved.push(Saved::Entry(hash, key, before));
                Ok(())
            }
            Expr::Element(container, index) => {
                let array = self.array(container, true)?.unwrap_or_default();
                let at = self.scalar(index)?.to_integer();
                let before = self.array_slot(&array, at)?;
                let at = array.place(at).unwrap_or(0);
                if let Some(place) = array.items.borrow_mut().get_mut(at) {
                    *place = Slot::new(Scalar::Undef);
                }
                self.saved.push(Saved::Element(array, at, before));
                Ok(())
            }
            Expr::List(items) => items.iter().try_for_each(|item| self.localize(item)),
            _ => self.die("Can't localize this expression"),
        }
    }

    /// Stores one value in what `target` names.
    fn store(&mut self, target: &Expr, value: Scalar) -> Run<()> {
        match target {
            Expr::Variable(Sigil::Scalar, place) => {
                match place {
                    Place::Own(at) => {
                        if let Some(Variable::Scalar(slot)) = self.pads.last().and_then(|pad| pad.variables.get(*at as usize)) {
                            slot.set(value);
                        }
                    }
                    Place::Global(_) => self.variable_slot(*place).set(value),
                }
                Ok(())
            }
            Expr::LastIndex(array) => {
                let array = self.array(array, true)?.unwrap_or_default();
                let length = usize::try_from(value.to_integer().saturating_add(1)).unwrap_or(0);
                self.resize(&array, length)
            }
            Expr::Function("substr", arguments, _) => self.store_substring(arguments, &value.to_text()),
            Expr::Function("pos", arguments, _) => {
                let slot = match arguments.first() {
                    Some(target) => self.slot(target)?,
                    None => self.variable_slot(Place::Global(TOPIC)),
                };
                let place = if value.is_undef() {
                    None
                } else {
                    let text = slot.with(Scalar::shared_text);
                    let letters = usize::try_from(value.to_integer()).unwrap_or(0);
                    Some((text.char_indices().nth(letters).map_or(text.len(), |(at, _)| at), false))
                };
                slot.set_place(place);
                Ok(())
            }
            other => {
                let slot = self.slot(other)?;
                slot.set(value);
                Ok(())
            }
        }
    }

    /// Stores a list; the targets take its values in turn. Answers how many values there were.
    fn store_list(&mut self, target: &Expr, value: &Expr, out: Option<&mut Vec<Slot>>) -> Run<usize> {
        let mut values = Vec::new();
        self.list(value, &mut values)?;
        self.spend(values.len() as u64)?;
        self.room(values.len().saturating_mul(size_of::<Scalar>() * 4))?;
        let count = values.len();
        let mut values = owned(values).into_iter();
        let mut stored = Vec::new();
        self.take_values(target, &mut values, out.is_some(), &mut stored)?;
        if let Some(out) = out {
            out.append(&mut stored);
        }
        Ok(count)
    }

    fn take_values(&mut self, target: &Expr, values: &mut std::vec::IntoIter<Slot>, wants: bool, stored: &mut Vec<Slot>) -> Run<()> {
        match target {
            Expr::List(items) => items.iter().try_for_each(|item| self.take_values(item, values, wants, stored)),
            Expr::Undef => {
                values.next();
                Ok(())
            }
            Expr::Local(inner) => {
                self.localize(inner)?;
                self.take_values(inner, values, wants, stored)
            }
            Expr::My(variables, _) => {
                for variable in variables {
                    let Some((sigil, at)) = variable else {
                        values.next();
                        continue;
                    };
                    match self.declare(*sigil, *at) {
                        Variable::Scalar(slot) => {
                            slot.set(values.next().map(|slot| slot.get()).unwrap_or_default());
                            if wants {
                                stored.push(slot);
                            }
                        }
                        Variable::Array(array) => fill_array(&array, values, wants, stored),
                        Variable::Hash(hash) => fill_hash(&hash, values, wants, stored),
                    }
                }
                Ok(())
            }
            Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _) => {
                let array = self.array(target, true)?.unwrap_or_default();
                fill_array(&array, values, wants, stored);
                Ok(())
            }
            Expr::Variable(Sigil::Hash, _) | Expr::Follow(Sigil::Hash, _) => {
                let hash = self.hash(target, true)?.unwrap_or_default();
                fill_hash(&hash, values, wants, stored);
                Ok(())
            }
            Expr::Elements(..) | Expr::Entries(..) => {
                for slot in self.slice(target, true)? {
                    slot.set(values.next().map(|slot| slot.get()).unwrap_or_default());
                    if wants {
                        stored.push(slot);
                    }
                }
                Ok(())
            }
            other => {
                let value = values.next().map(|slot| slot.get()).unwrap_or_default();
                self.store(other, value)?;
                if wants {
                    stored.push(self.slot(other)?);
                }
                Ok(())
            }
        }
    }

    /// The places of `@array[…]` and `@hash{…}`.
    pub(super) fn slice(&mut self, expr: &Expr, creates: bool) -> Run<Vec<Slot>> {
        let missing = || Slot::new(Scalar::Undef);
        let mut slots = Vec::new();
        let mut wanted = Vec::new();
        match expr {
            Expr::Elements(container, index) => {
                let array = self.array(container, creates)?.unwrap_or_default();
                self.list(index, &mut wanted)?;
                for at in wanted {
                    let at = at.get().to_integer();
                    slots.push(if creates { self.array_slot(&array, at)? } else { array.get(at).unwrap_or_else(missing) });
                }
            }
            Expr::Entries(container, keys) => {
                let hash = self.hash(container, creates)?.unwrap_or_default();
                self.list(keys, &mut wanted)?;
                for key in wanted {
                    let key = key.with(Scalar::shared_text);
                    slots.push(if creates { hash.slot(&key) } else { hash.get(&key).unwrap_or_else(missing) });
                }
            }
            _ => {}
        }
        Ok(slots)
    }
}

fn shortened(text: &str) -> String {
    let start: String = text.chars().take(32).collect();
    if start.len() < text.len() { format!("{start}\"...") } else { start }
}

/// Whether the expression names a place that can be made when it is missing.
fn is_place(expr: &Expr) -> bool {
    matches!(expr, Expr::Variable(Sigil::Scalar, _) | Expr::Element(..) | Expr::Entry(..) | Expr::Follow(Sigil::Scalar, _) | Expr::My(..))
}

fn fill_array(array: &Array, values: &mut std::vec::IntoIter<Slot>, wants: bool, stored: &mut Vec<Slot>) {
    let items: Vec<Slot> = values.collect();
    if wants {
        stored.extend(items.iter().cloned());
    }
    drop(array.items.replace(items));
}

fn fill_hash(hash: &Hash, values: &mut std::vec::IntoIter<Slot>, wants: bool, stored: &mut Vec<Slot>) {
    let entries = entries_of(values);
    if wants {
        for (key, slot) in &entries {
            stored.push(Slot::new(Scalar::Text(key.clone())));
            stored.push(slot.clone());
        }
    }
    drop(hash.at.take());
    drop(hash.entries.replace(entries));
}

/// Names and values in turn, as a hash.
pub(super) fn entries_of(values: &mut std::vec::IntoIter<Slot>) -> BTreeMap<Text, Slot> {
    let mut entries = BTreeMap::new();
    while let Some(key) = values.next() {
        let value = values.next().unwrap_or_else(|| Slot::new(Scalar::Undef));
        entries.insert(key.with(Scalar::shared_text), value);
    }
    entries
}

impl Interpreter<'_> {
    pub(super) fn scalar(&mut self, expr: &Expr) -> Run<Scalar> {
        match expr {
            Expr::Undef => Ok(Scalar::Undef),
            Expr::Integer(number) => Ok(Scalar::Integer(*number)),
            Expr::Number(number) => Ok(Scalar::Number(*number)),
            Expr::Text(text) => Ok(Scalar::Text(text.clone())),
            Expr::Joined(pieces) => Ok(Scalar::text(self.joined(pieces)?)),
            Expr::Variable(Sigil::Scalar, Place::Own(at)) => {
                let slot = self.pads.last().and_then(|pad| pad.variables.get(*at as usize));
                Ok(match slot {
                    Some(Variable::Scalar(slot)) => slot.get(),
                    _ => Scalar::Undef,
                })
            }
            Expr::Variable(Sigil::Scalar, place) => Ok(self.variable_slot(*place).get()),
            Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _) => {
                let array = self.array(expr, false)?;
                Ok(Scalar::count(array.map_or(0, |array| array.len())))
            }
            Expr::Variable(Sigil::Hash, _) | Expr::Follow(Sigil::Hash, _) => {
                let hash = self.hash(expr, false)?;
                Ok(Scalar::count(hash.map_or(0, |hash| hash.entries.borrow().len())))
            }
            Expr::Follow(Sigil::Scalar, inner) => match self.scalar(inner)? {
                Scalar::Ref(Target::Scalar(slot)) => Ok(slot.get()),
                Scalar::Undef => self.die("Can't use an undefined value as a SCALAR reference"),
                _ => self.die("Not a SCALAR reference"),
            },
            Expr::LastIndex(array) => {
                let array = self.array(array, false)?;
                Ok(Scalar::Integer(array.map_or(0, |array| array.len() as i64) - 1))
            }
            Expr::My(variables, _) => {
                let mut value = Scalar::Undef;
                for (sigil, at) in variables.iter().flatten() {
                    if let Variable::Scalar(slot) = self.declare(*sigil, *at) {
                        value = slot.get();
                    }
                }
                Ok(value)
            }
            Expr::Local(inner) => {
                self.localize(inner)?;
                Ok(Scalar::Undef)
            }
            Expr::Element(container, index) => {
                let array = self.array(container, false)?;
                let at = self.scalar(index)?.to_integer();
                Ok(array.and_then(|array| array.get(at)).map(|slot| slot.get()).unwrap_or_default())
            }
            Expr::Entry(container, key) => {
                let hash = self.hash(container, false)?;
                let key = self.scalar(key)?;
                let Some(hash) = hash else { return Ok(Scalar::Undef) };
                let slot = match &key {
                    Scalar::Text(key) => hash.get(key),
                    other => hash.get(&other.to_text()),
                };
                Ok(slot.map(|slot| slot.get()).unwrap_or_default())
            }
            Expr::Elements(..) | Expr::Entries(..) => Ok(self.slice(expr, false)?.last().map(Slot::get).unwrap_or_default()),
            Expr::Pairs(..) | Expr::ListSlice(..) => {
                let mut values = Vec::new();
                self.list(expr, &mut values)?;
                Ok(values.last().map(Slot::get).unwrap_or_default())
            }
            Expr::List(items) => {
                let Some((last, before)) = items.split_last() else { return Ok(Scalar::Undef) };
                before.iter().try_for_each(|item| self.void(item))?;
                self.scalar(last)
            }
            Expr::CallCode(..)
            | Expr::CallNamed(..)
            | Expr::CallMethod { .. }
            | Expr::Function(..)
            | Expr::Do(_)
            | Expr::Eval(_)
            | Expr::Choice(_) => self.given(expr, Want::Scalar).map(Given::scalar),
            Expr::Each { name, block, code, list, line } => {
                self.line = *line;
                self.each(name, block.as_deref(), code.as_deref(), list, Want::Scalar).map(Given::scalar)
            }
            Expr::MakeArray(items) => {
                let values = self.values_of(items)?;
                Ok(self.array_reference(owned(values)))
            }
            Expr::MakeHash(items) => {
                let values = self.values_of(items)?;
                Ok(self.hash_reference(entries_of(&mut owned(values).into_iter())))
            }
            Expr::MakeSub(sub) => {
                let captured = self.captured(sub);
                Ok(Scalar::Ref(Target::Code(Code::new(Rc::clone(sub), captured))))
            }
            Expr::NamedCode(name) => match self.sub_named(name) {
                Some(code) => Ok(Scalar::Ref(Target::Code(code))),
                None => self.die(format!("Undefined subroutine &main::{name} called")),
            },
            Expr::Reference(inner) => self.reference(inner),
            Expr::Not(inner) => Ok(Scalar::truth(!self.scalar(inner)?.is_true())),
            Expr::Negate(inner) => {
                let value = self.scalar(inner)?;
                Ok(negated(&value))
            }
            Expr::Invert(inner) => {
                let bits = !(self.scalar(inner)?.to_integer() as u64);
                Ok(i64::try_from(bits).map_or(Scalar::Number(bits as f64), Scalar::Integer))
            }
            Expr::Binary(operator, left, right, line) => {
                let left = self.scalar(left)?;
                let right = self.scalar(right)?;
                self.line = *line;
                self.combine(*operator, &left, &right)
            }
            Expr::Logic(logic, left, right) => {
                let left = self.scalar(left)?;
                if goes_right(*logic, &left) { self.scalar(right) } else { Ok(left) }
            }
            Expr::Exclusive(left, right) => {
                let left = self.scalar(left)?.is_true();
                Ok(Scalar::truth(left != self.scalar(right)?.is_true()))
            }
            Expr::Range(..) => self.die("The range operator needs a list here"),
            Expr::Assign(target, value, _) => {
                if is_list(target) {
                    return self.store_list(target, value, None).map(Scalar::count);
                }
                let value = self.scalar(value)?;
                self.store(target, value.clone())?;
                Ok(value)
            }
            Expr::Update(operator, target, value, line) => self.update(*operator, target, value, *line),
            Expr::UpdateLogic(logic, target, value) => {
                let slot = self.slot(target)?;
                let before = slot.get();
                if !goes_right(*logic, &before) {
                    return Ok(before);
                }
                let value = self.scalar(value)?;
                slot.set(value.clone());
                Ok(value)
            }
            Expr::Step(by, gives_new, target) => self.step(*by, *gives_new, target),
            Expr::Match { .. } => self.matching(expr, Want::Scalar).map(Given::scalar),
            Expr::Substitute { target, pattern, replacement, is_global, returns } => {
                self.substitute(target.as_deref(), pattern, replacement, *is_global, *returns)
            }
            Expr::Translate { target, with } => self.translate(target.as_deref(), with),
            Expr::MakePattern(matcher) => {
                let (pattern, shown) = self.pattern(matcher)?;
                Ok(Scalar::Ref(Target::Pattern(Rc::new(PatternValue { pattern, shown }))))
            }
            Expr::WantArray => Ok(match self.pads.last().map(|pad| pad.wants) {
                Some(Want::List) => Scalar::Integer(1),
                Some(Want::Scalar) => Scalar::Integer(0),
                _ => Scalar::Undef,
            }),
            Expr::Captured(group) => Ok(self.group(*group)),
            Expr::CapturedName(name) => {
                let name = self.scalar(name)?.to_text();
                let groups: Vec<usize> = match &self.matched {
                    Some(matched) => matched.names.iter().filter(|(known, _)| *known == name).map(|(_, group)| *group).collect(),
                    None => Vec::new(),
                };
                Ok(groups.iter().map(|group| self.group(*group)).find(|value| !value.is_undef()).unwrap_or_default())
            }
            Expr::Around(is_after) => {
                let Some(matched) = &self.matched else { return Ok(Scalar::Undef) };
                let (start, end) = matched.spans.first().copied().flatten().unwrap_or_default();
                let around = if *is_after { matched.text.get(end..) } else { matched.text.get(..start) };
                Ok(Scalar::text(around.unwrap_or_default()))
            }
            Expr::Return(value) => {
                let wants = self.pads.last().map_or(Want::Nothing, |pad| pad.wants);
                let given = match value {
                    Some(value) => self.given(value, wants)?,
                    None if wants == Want::List => Given::Many(Vec::new()),
                    None => Given::One(Scalar::Undef),
                };
                self.returned = match given {
                    Given::Many(values) if !self.saved.is_empty() => Given::Many(owned(values)),
                    other => other,
                };
                Err(Stop::Return)
            }
            Expr::Leave(leave, label) => Err(Stop::Leave(*leave, label.clone())),
        }
    }

    pub(super) fn values_of(&mut self, items: &[Expr]) -> Run<Vec<Slot>> {
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            self.list(item, &mut values)?;
        }
        Ok(values)
    }

    pub(super) fn list(&mut self, expr: &Expr, out: &mut Vec<Slot>) -> Run<()> {
        match expr {
            Expr::Variable(Sigil::Scalar, place) => out.push(self.variable_slot(*place)),
            Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _) => {
                if let Some(array) = self.array(expr, false)? {
                    out.extend(array.items.borrow().iter().cloned());
                }
            }
            Expr::Variable(Sigil::Hash, _) | Expr::Follow(Sigil::Hash, _) => {
                if let Some(hash) = self.hash(expr, false)? {
                    for (key, slot) in hash.entries.borrow().iter() {
                        out.push(Slot::new(Scalar::Text(key.clone())));
                        out.push(slot.clone());
                    }
                }
            }
            Expr::My(variables, _) => {
                for (sigil, at) in variables.iter().flatten() {
                    if let Variable::Scalar(slot) = self.declare(*sigil, *at) {
                        out.push(slot);
                    }
                }
            }
            Expr::Local(inner) => {
                self.localize(inner)?;
                self.list(inner, out)?;
            }
            Expr::Element(container, index) => {
                let array = self.array(container, false)?;
                let at = self.scalar(index)?.to_integer();
                out.push(array.and_then(|array| array.get(at)).unwrap_or_else(|| Slot::new(Scalar::Undef)));
            }
            Expr::Entry(container, key) => {
                let hash = self.hash(container, false)?;
                let key = self.scalar(key)?.shared_text();
                out.push(hash.and_then(|hash| hash.get(&key)).unwrap_or_else(|| Slot::new(Scalar::Undef)));
            }
            Expr::Elements(..) | Expr::Entries(..) => out.extend(self.slice(expr, false)?),
            Expr::Pairs(container, keys, is_array) => {
                let mut wanted = Vec::new();
                self.list(keys, &mut wanted)?;
                let slots = if *is_array {
                    let array = self.array(container, false)?.unwrap_or_default();
                    wanted.iter().map(|at| array.get(at.get().to_integer())).collect::<Vec<_>>()
                } else {
                    let hash = self.hash(container, false)?.unwrap_or_default();
                    wanted.iter().map(|key| hash.get(&key.with(Scalar::shared_text))).collect()
                };
                for (key, slot) in wanted.into_iter().zip(slots) {
                    out.push(key);
                    out.push(slot.unwrap_or_else(|| Slot::new(Scalar::Undef)));
                }
            }
            Expr::ListSlice(list, index) => {
                let mut values = Vec::new();
                self.list(list, &mut values)?;
                let mut wanted = Vec::new();
                self.list(index, &mut wanted)?;
                if !values.is_empty() {
                    let values = Array { items: values.into(), ..Array::default() };
                    out.extend(wanted.iter().map(|at| values.get(at.get().to_integer()).unwrap_or_else(|| Slot::new(Scalar::Undef))));
                }
            }
            Expr::List(items) => {
                for item in items {
                    self.list(item, out)?;
                }
            }
            Expr::CallCode(..)
            | Expr::CallNamed(..)
            | Expr::CallMethod { .. }
            | Expr::Function(..)
            | Expr::Do(_)
            | Expr::Eval(_)
            | Expr::Choice(_) => self.given(expr, Want::List)?.append_to(out),
            Expr::Each { name, block, code, list, line } => {
                self.line = *line;
                self.each(name, block.as_deref(), code.as_deref(), list, Want::List)?.append_to(out);
            }
            Expr::Reference(inner) => match &**inner {
                Expr::List(items) => {
                    let mut values = Vec::new();
                    for item in items {
                        if matches!(item, Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _)) && items.len() == 1 {
                            self.list(item, &mut values)?;
                            for slot in values.drain(..) {
                                self.keep(Kept::scalar(&slot));
                                out.push(Slot::new(Scalar::Ref(Target::Scalar(slot))));
                            }
                        } else {
                            let reference = self.reference(item)?;
                            out.push(Slot::new(reference));
                        }
                    }
                }
                inner => {
                    let reference = self.reference(inner)?;
                    out.push(Slot::new(reference));
                }
            },
            Expr::Logic(logic, left, right) => {
                let left = self.scalar(left)?;
                if goes_right(*logic, &left) {
                    self.list(right, out)?;
                } else {
                    out.push(Slot::new(left));
                }
            }
            Expr::Range(from, to) => {
                let (from, to) = (self.scalar(from)?, self.scalar(to)?);
                self.range(&from, &to, out)?;
            }
            Expr::Assign(target, value, _) if is_list(target) => {
                self.store_list(target, value, Some(out))?;
            }
            Expr::Assign(..) | Expr::Update(..) | Expr::UpdateLogic(..) => {
                let slot = self.slot(expr)?;
                out.push(slot);
            }
            Expr::Match { .. } => self.matching(expr, Want::List)?.append_to(out),
            Expr::Binary(Operator::Repeat, left, right, line) if matches!(**left, Expr::List(_)) => {
                let mut values = Vec::new();
                self.list(left, &mut values)?;
                let times = usize::try_from(self.scalar(right)?.to_integer()).unwrap_or(0);
                self.line = *line;
                self.room(values.len().saturating_mul(times).saturating_mul(size_of::<Scalar>() * 4))?;
                self.spend(values.len().saturating_mul(times) as u64)?;
                for _ in 0..times {
                    out.extend(values.iter().map(|slot| Slot::new(slot.get())));
                }
            }
            other => {
                let value = self.scalar(other)?;
                out.push(Slot::new(value));
            }
        }
        Ok(())
    }

    fn range(&mut self, from: &Scalar, to: &Scalar, out: &mut Vec<Slot>) -> Run<()> {
        if from.looks_like_number() || from.is_undef() {
            let (from, to) = (from.to_integer(), to.to_integer());
            let count = usize::try_from(i128::from(to) - i128::from(from) + 1).unwrap_or(0);
            self.room(count.saturating_mul(size_of::<Scalar>() * 4))?;
            self.spend(count as u64)?;
            out.extend((from..=to).map(|number| Slot::new(Scalar::Integer(number))));
            return Ok(());
        }
        let (mut text, last) = (from.to_text(), to.to_text());
        while text.len() <= last.len() {
            self.spend(1)?;
            out.push(Slot::new(Scalar::text(text.as_str())));
            if text == last {
                break;
            }
            text = next_text(&text);
        }
        Ok(())
    }

    fn reference(&mut self, expr: &Expr) -> Run<Scalar> {
        let target = match expr {
            Expr::Variable(Sigil::Array, _) | Expr::Follow(Sigil::Array, _) => Target::Array(self.array(expr, true)?.unwrap_or_default()),
            Expr::Variable(Sigil::Hash, _) | Expr::Follow(Sigil::Hash, _) => Target::Hash(self.hash(expr, true)?.unwrap_or_default()),
            Expr::My(variables, false) => match variables.first() {
                Some(Some((sigil, at))) => match self.declare(*sigil, *at) {
                    Variable::Scalar(slot) => Target::Scalar(slot),
                    Variable::Array(array) => Target::Array(array),
                    Variable::Hash(hash) => Target::Hash(hash),
                },
                _ => return Ok(Scalar::Undef),
            },
            Expr::Assign(target, ..) if is_list(target) => {
                self.void(expr)?;
                let place = match &**target {
                    Expr::My(variables, _) => match variables.first() {
                        Some(Some((sigil, at))) => Expr::Variable(*sigil, Place::Own(*at)),
                        _ => return Ok(Scalar::Undef),
                    },
                    other => other.clone(),
                };
                return self.reference(&place);
            }
            Expr::CallNamed(name, None, _) => return self.scalar(&Expr::NamedCode(Rc::clone(name))),
            Expr::CallCode(code, None, _) => {
                let code = self.scalar(code)?;
                Target::Code(self.code_of(&code)?)
            }
            Expr::List(items) => {
                let mut value = Scalar::Undef;
                for item in items {
                    value = self.reference(item)?;
                }
                return Ok(value);
            }
            other => Target::Scalar(self.slot(other)?),
        };
        match &target {
            Target::Scalar(slot) => self.keep(Kept::scalar(slot)),
            Target::Array(array) => self.keep(Kept::Array(Rc::downgrade(array))),
            Target::Hash(hash) => self.keep(Kept::Hash(Rc::downgrade(hash))),
            Target::Code(_) | Target::Pattern(_) => {}
        }
        Ok(Scalar::Ref(target))
    }

    pub(super) fn joined(&mut self, pieces: &[Piece]) -> Run<String> {
        let mut out = String::new();
        for piece in pieces {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Scalar(expr) => match self.scalar(expr)? {
                    Scalar::Text(text) => {
                        self.room(out.len() + text.len())?;
                        out.push_str(&text);
                    }
                    other => out.push_str(&other.to_text()),
                },
                Piece::List(expr) => {
                    let mut values = Vec::new();
                    self.list(expr, &mut values)?;
                    let separator = self.variable_slot(Place::Global(LIST_SEPARATOR)).get().to_text();
                    let text = self.join(&separator, &values)?;
                    self.room(out.len() + text.len())?;
                    out.push_str(&text);
                }
            }
        }
        Ok(out)
    }

    pub(super) fn join(&mut self, separator: &str, values: &[Slot]) -> Run<String> {
        let mut out = String::new();
        self.spend(values.len() as u64)?;
        for (at, slot) in values.iter().enumerate() {
            if at > 0 {
                out.push_str(separator);
            }
            let text = slot.with(Scalar::shared_text);
            self.room(out.len() + text.len() + separator.len())?;
            out.push_str(&text);
        }
        Ok(out)
    }

    fn update(&mut self, operator: Operator, target: &Expr, value: &Expr, line: u32) -> Run<Scalar> {
        if operator == Operator::Repeat && is_list(target) {
            let repeated = Expr::Binary(operator, Box::new(Expr::List(vec![target.clone()])), Box::new(value.clone()), line);
            return self.store_list(target, &repeated, None).map(Scalar::count);
        }
        if let Expr::Function(..) | Expr::LastIndex(_) = target {
            let left = self.scalar(target)?;
            let right = self.scalar(value)?;
            self.line = line;
            let result = self.combine(operator, &left, &right)?;
            self.store(target, result.clone())?;
            return Ok(result);
        }
        let right = self.scalar(value)?;
        let slot = self.slot(target)?;
        self.line = line;
        if operator == Operator::Concatenate {
            let more = right.shared_text();
            self.room(more.len())?;
            drop(right);
            if !slot.append(&more) {
                let mut text = slot.get().to_text();
                text.push_str(&more);
                slot.set(Scalar::text(text));
            }
            return Ok(slot.get());
        }
        let result = self.combine(operator, &slot.get(), &right)?;
        slot.set(result.clone());
        Ok(result)
    }

    fn step(&mut self, by: i8, gives_new: bool, target: &Expr) -> Run<Scalar> {
        if let Expr::LastIndex(_) = target {
            let before = self.scalar(target)?.to_integer();
            let after = Scalar::Integer(before.saturating_add(i64::from(by)));
            self.store(target, after.clone())?;
            return Ok(if gives_new { after } else { Scalar::Integer(before) });
        }
        let slot = self.slot(target)?;
        let before = slot.get();
        let is_word = |text: &str| {
            let letters = text.trim_end_matches(|digit: char| digit.is_ascii_digit());
            !text.is_empty() && !letters.is_empty() && letters.bytes().all(|letter| letter.is_ascii_alphabetic())
        };
        let after = match &before {
            Scalar::Text(text) if by > 0 && is_word(text) => Scalar::text(next_text(text)),
            other => self.combine(Operator::Add, other, &Scalar::Integer(i64::from(by)))?,
        };
        slot.set(after.clone());
        Ok(match before {
            _ if gives_new => after,
            Scalar::Undef => Scalar::Integer(0),
            before => before,
        })
    }

    pub(super) fn combine(&mut self, operator: Operator, left: &Scalar, right: &Scalar) -> Run<Scalar> {
        use Operator as Op;
        let ordering = |ordering: Option<Ordering>| ordering.map_or(Scalar::Undef, |ordering| Scalar::Integer(ordering as i64));
        Ok(match operator {
            Op::Add | Op::Subtract | Op::Multiply => {
                let (left, right) = (left.numeric(), right.numeric());
                if let (Scalar::Integer(left), Scalar::Integer(right)) = (&left, &right) {
                    let exact = match operator {
                        Op::Add => left.checked_add(*right),
                        Op::Subtract => left.checked_sub(*right),
                        _ => left.checked_mul(*right),
                    };
                    if let Some(number) = exact {
                        return Ok(Scalar::Integer(number));
                    }
                }
                let (left, right) = (left.to_number(), right.to_number());
                Scalar::Number(match operator {
                    Op::Add => left + right,
                    Op::Subtract => left - right,
                    _ => left * right,
                })
            }
            Op::Divide => {
                let (left, right) = (left.numeric(), right.numeric());
                if right.to_number() == 0.0 {
                    return self.die("Illegal division by zero");
                }
                match (&left, &right) {
                    (Scalar::Integer(left), Scalar::Integer(right)) if left.checked_rem(*right) == Some(0) => Scalar::Integer(left / right),
                    _ => Scalar::Number(left.to_number() / right.to_number()),
                }
            }
            Op::Remainder => {
                let (left, right) = (i128::from(left.to_integer()), i128::from(right.to_integer()));
                if right == 0 {
                    return self.die("Illegal modulus zero");
                }
                let rest = left % right;
                let rest = if rest != 0 && (rest < 0) != (right < 0) { rest + right } else { rest };
                Scalar::Integer(rest as i64)
            }
            Op::Power => {
                let (left, right) = (left.numeric(), right.numeric());
                let exact = match (&left, &right) {
                    (Scalar::Integer(base), Scalar::Integer(exponent)) => u32::try_from(*exponent).ok().and_then(|exponent| base.checked_pow(exponent)),
                    _ => None,
                };
                exact.map_or_else(|| Scalar::Number(left.to_number().powf(right.to_number())), Scalar::Integer)
            }
            Op::Concatenate => {
                let (left, right) = (left.shared_text(), right.shared_text());
                self.room(left.len() + right.len())?;
                Scalar::text(format!("{}{}", &*left, &*right))
            }
            Op::Repeat => {
                let text = left.shared_text();
                let times = usize::try_from(right.to_integer()).unwrap_or(0);
                self.room(text.len().saturating_mul(times))?;
                Scalar::text(text.repeat(times))
            }
            Op::BitAnd | Op::BitOr | Op::BitXor | Op::ShiftLeft | Op::ShiftRight => {
                let (left, right) = (bits_of(left), bits_of(right));
                let bits = match operator {
                    Op::BitAnd => left & right,
                    Op::BitOr => left | right,
                    Op::BitXor => left ^ right,
                    Op::ShiftLeft => u32::try_from(right).ok().and_then(|by| left.checked_shl(by)).unwrap_or(0),
                    _ => u32::try_from(right).ok().and_then(|by| left.checked_shr(by)).unwrap_or(0),
                };
                i64::try_from(bits).map_or(Scalar::Number(bits as f64), Scalar::Integer)
            }
            Op::Equal => Scalar::truth(compared(left, right) == Some(Ordering::Equal)),
            Op::NotEqual => Scalar::truth(compared(left, right) != Some(Ordering::Equal)),
            Op::Less => Scalar::truth(compared(left, right) == Some(Ordering::Less)),
            Op::LessOrEqual => Scalar::truth(matches!(compared(left, right), Some(Ordering::Less | Ordering::Equal))),
            Op::Greater => Scalar::truth(compared(left, right) == Some(Ordering::Greater)),
            Op::GreaterOrEqual => Scalar::truth(matches!(compared(left, right), Some(Ordering::Greater | Ordering::Equal))),
            Op::Compare => ordering(compared(left, right)),
            Op::TextEqual => Scalar::truth(text_order(left, right) == Ordering::Equal),
            Op::TextNotEqual => Scalar::truth(text_order(left, right) != Ordering::Equal),
            Op::TextLess => Scalar::truth(text_order(left, right) == Ordering::Less),
            Op::TextLessOrEqual => Scalar::truth(text_order(left, right) != Ordering::Greater),
            Op::TextGreater => Scalar::truth(text_order(left, right) == Ordering::Greater),
            Op::TextGreaterOrEqual => Scalar::truth(text_order(left, right) != Ordering::Less),
            Op::TextCompare => ordering(Some(text_order(left, right))),
        })
    }
}

fn bits_of(value: &Scalar) -> u64 {
    match value.numeric() {
        Scalar::Number(number) if number >= 0.0 => number as u64,
        Scalar::Number(number) => number as i64 as u64,
        other => other.to_integer() as u64,
    }
}

pub(super) fn compared(left: &Scalar, right: &Scalar) -> Option<Ordering> {
    match (left.numeric(), right.numeric()) {
        (Scalar::Integer(left), Scalar::Integer(right)) => Some(left.cmp(&right)),
        (left, right) => left.to_number().partial_cmp(&right.to_number()),
    }
}

/// An order of all numbers, for sorting: exact where two of them are the same `f64`.
fn numeric_order(left: &Scalar, right: &Scalar) -> Ordering {
    let exact = |value: &Scalar| match value.numeric() {
        Scalar::Integer(number) => i128::from(number),
        other => other.to_number() as i128,
    };
    left.to_number().total_cmp(&right.to_number()).then_with(|| exact(left).cmp(&exact(right)))
}

pub(super) fn text_order(left: &Scalar, right: &Scalar) -> Ordering {
    match (left, right) {
        (Scalar::Text(left), Scalar::Text(right)) => left.cmp(right),
        _ => left.to_text().cmp(&right.to_text()),
    }
}

fn negated(value: &Scalar) -> Scalar {
    if let Scalar::Text(text) = value {
        if text.starts_with(|first: char| first == '_' || first.is_alphabetic()) {
            return Scalar::text(format!("-{}", &**text));
        }
        if let Some(rest) = text.strip_prefix('-').filter(|rest| rest.starts_with(|first: char| first == '_' || first.is_alphabetic())) {
            return Scalar::text(format!("+{rest}"));
        }
    }
    match value.numeric() {
        Scalar::Integer(number) => number.checked_neg().map_or_else(|| Scalar::Number(-(number as f64)), Scalar::Integer),
        other => Scalar::Number(-other.to_number()),
    }
}

/// The text after `text` in Perl's counting: `az` goes to `ba`, `Zz` to `AAa`, `a9` to `b0`.
fn next_text(text: &str) -> String {
    let mut letters: Vec<char> = text.chars().collect();
    for at in (0..letters.len()).rev() {
        let Some(letter) = letters.get_mut(at) else { break };
        let (next, carries) = match *letter {
            'z' => ('a', true),
            'Z' => ('A', true),
            '9' => ('0', true),
            other => (char::from_u32(other as u32 + 1).unwrap_or(other), false),
        };
        *letter = next;
        if !carries {
            return letters.into_iter().collect();
        }
        if at == 0 {
            letters.insert(0, if next == '0' { '1' } else { next });
        }
    }
    letters.into_iter().collect()
}

impl Interpreter<'_> {
    fn group(&self, group: usize) -> Scalar {
        let text = self.matched.as_ref().and_then(|matched| group_text(&matched.text, &matched.spans, group));
        text.map_or(Scalar::Undef, Scalar::text)
    }

    /// The pattern a matcher stands for, and how it shows as a text.
    pub(super) fn pattern(&mut self, matcher: &Matcher) -> Run<(Rc<Pattern>, String)> {
        let (pieces, flags) = match matcher {
            Matcher::Fixed(pattern, shown) => return Ok((Rc::clone(pattern), shown.to_string())),
            Matcher::Made(pieces, flags) => (pieces, flags),
        };
        if let ([Piece::Scalar(expr)], true) = (pieces.as_slice(), flags.is_empty()) {
            let value = self.scalar(expr)?;
            if let Scalar::Ref(Target::Pattern(known)) = &value {
                return Ok((Rc::clone(&known.pattern), known.shown.clone()));
            }
            return self.made_pattern(value.shared_text(), flags);
        }
        let text = Text::from(self.joined(pieces)?);
        self.made_pattern(text, flags)
    }

    pub(super) fn made_pattern(&mut self, text: Text, flags: &Rc<str>) -> Run<(Rc<Pattern>, String)> {
        let shown = shown_pattern(&text, flags);
        if let Some((.., pattern)) = self.patterns.iter().find(|(known, known_flags, _)| *known == text && known_flags == flags) {
            return Ok((Rc::clone(pattern), shown));
        }
        let pattern = match Pattern::new(&text, pattern_options(flags)) {
            Ok(pattern) => Rc::new(pattern),
            Err(message) => return self.die(format!("{message} in regex m/{}/", &*text)),
        };
        if self.patterns.len() >= MOST_CACHED_PATTERNS {
            self.patterns.remove(0);
        }
        self.patterns.push((text, Rc::clone(flags), Rc::clone(&pattern)));
        Ok((pattern, shown))
    }

    pub(super) fn find(&mut self, pattern: &Pattern, text: &str, from: usize, anchored: bool) -> Run<Option<Spans>> {
        let mut left = self.limits.steps.saturating_sub(self.steps);
        let before = left;
        let found = pattern.find(text, from, anchored, &mut left);
        self.spend((before - left) / 4 + 1)?;
        match found {
            Ok(found) => Ok(found),
            Err(message) => self.fatal(&message),
        }
    }

    fn remember(&mut self, pattern: &Pattern, text: &Text, spans: Spans) {
        self.matched = Some(Rc::new(Matched { text: text.clone(), spans, names: pattern.names.clone() }));
    }

    fn matching(&mut self, expr: &Expr, wants: Want) -> Run<Given> {
        let Expr::Match { target, pattern, is_global, keeps_place, is_negated, from_place } = expr else {
            return Ok(Given::One(Scalar::Undef));
        };
        let slot = match target {
            Some(target) if *is_global && is_place(target) => self.slot(target)?,
            Some(target) => Slot::new(self.scalar(target)?),
            None => self.variable_slot(Place::Global(TOPIC)),
        };
        let (pattern, _) = self.pattern(pattern)?;
        let text = slot.with(Scalar::shared_text);
        if !*is_global {
            let from = if *from_place { slot.place().map_or(0, |(at, _)| at) } else { 0 };
            let found = self.find(&pattern, &text, from, *from_place)?;
            let is_found = found.is_some();
            let groups = found.as_ref().map(|spans| groups_of(&text, spans));
            if let Some(spans) = found {
                self.remember(&pattern, &text, spans);
            }
            if wants != Want::List || *is_negated {
                return Ok(Given::One(Scalar::truth(is_found != *is_negated)));
            }
            return Ok(Given::Many(match groups {
                Some(groups) if groups.is_empty() => vec![Slot::new(Scalar::Integer(1))],
                Some(groups) => groups,
                None => Vec::new(),
            }));
        }
        let mut out = Vec::new();
        let is_list = wants == Want::List && !*is_negated;
        loop {
            let (from, was_empty) = slot.place().unwrap_or((0, false));
            let mut found = self.find(&pattern, &text, from, *from_place)?;
            let is_empty_here = |spans: &Spans| spans.first().copied().flatten() == Some((from, from));
            if was_empty && found.as_ref().is_some_and(is_empty_here) {
                let next = text.get(from..).and_then(|rest| rest.chars().next());
                found = match next {
                    Some(letter) if !*from_place => self.find(&pattern, &text, from + letter.len_utf8(), false)?,
                    _ => None,
                };
            }
            let Some(spans) = found else {
                if !*keeps_place {
                    slot.set_place(None);
                }
                break;
            };
            let (start, end) = spans.first().copied().flatten().unwrap_or_default();
            slot.set_place(Some((end, start == end)));
            let groups = groups_of(&text, &spans);
            if is_list {
                if groups.is_empty() {
                    out.push(Slot::new(Scalar::text(text.get(start..end).unwrap_or_default())));
                } else {
                    out.extend(groups);
                }
                self.remember(&pattern, &text, spans);
                self.room(0)?;
                continue;
            }
            self.remember(&pattern, &text, spans);
            return Ok(Given::One(Scalar::truth(!*is_negated)));
        }
        Ok(if is_list { Given::Many(out) } else { Given::One(Scalar::truth(*is_negated)) })
    }

    fn substitute(&mut self, target: Option<&Expr>, matcher: &Matcher, replacement: &Replacement, is_global: bool, returns: bool) -> Run<Scalar> {
        let slot = match target {
            Some(target) => self.slot(target)?,
            None => self.variable_slot(Place::Global(TOPIC)),
        };
        let (pattern, _) = self.pattern(matcher)?;
        let text = slot.with(Scalar::shared_text);
        let mut out = String::new();
        let (mut copied, mut from, mut count) = (0, 0, 0);
        while let Some(spans) = self.find(&pattern, &text, from, false)? {
            let (start, end) = spans.first().copied().flatten().unwrap_or_default();
            self.remember(&pattern, &text, spans);
            let new = match replacement {
                Replacement::Text(pieces) => self.joined(pieces)?,
                Replacement::Code(code) => self.scalar(code)?.to_text(),
            };
            self.room(out.len() + new.len() + text.len())?;
            out.push_str(text.get(copied..start).unwrap_or_default());
            out.push_str(&new);
            copied = end;
            count += 1;
            if !is_global {
                break;
            }
            from = if end > start {
                end
            } else {
                match text.get(end..).and_then(|rest| rest.chars().next()) {
                    Some(letter) => end + letter.len_utf8(),
                    None => break,
                }
            };
        }
        if count == 0 {
            return Ok(if returns { Scalar::Text(text) } else { Scalar::text("") });
        }
        out.push_str(text.get(copied..).unwrap_or_default());
        if returns {
            return Ok(Scalar::text(out));
        }
        slot.set(Scalar::text(out));
        Ok(Scalar::Integer(count))
    }

    fn translate(&mut self, target: Option<&Expr>, with: &Translation) -> Run<Scalar> {
        let slot = match target {
            Some(target) => self.slot(target)?,
            None => self.variable_slot(Place::Global(TOPIC)),
        };
        let text = slot.with(Scalar::shared_text);
        self.spend(text.len() as u64 / 4)?;
        let to: &[char] = if with.to.is_empty() && !with.deletes { &with.from } else { &with.to };
        let mut out = String::with_capacity(text.len());
        let mut count = 0;
        let mut last_put = None;
        for letter in text.chars() {
            let place = with.from.iter().position(|known| *known == letter);
            let place = match (place, with.complements) {
                (place, false) => place,
                (None, true) => Some(usize::MAX),
                (Some(_), true) => None,
            };
            let Some(place) = place else {
                out.push(letter);
                last_put = None;
                continue;
            };
            count += 1;
            let new = match to.get(place) {
                Some(new) => Some(*new),
                None if with.deletes => None,
                None if with.complements && with.to.is_empty() => Some(letter),
                None => to.last().copied(),
            };
            let Some(new) = new else { continue };
            if with.squeezes && last_put == Some(new) {
                continue;
            }
            out.push(new);
            last_put = Some(new);
        }
        if with.returns {
            return Ok(Scalar::text(out));
        }
        if *out != *text {
            slot.set(Scalar::text(out));
        }
        Ok(Scalar::Integer(count))
    }

    /// `map`, `grep`, `sort` and the functions of `List::Util` that take a block.
    fn each(&mut self, name: &str, block: Option<&Block>, code: Option<&Expr>, list: &[Expr], wants: Want) -> Run<Given> {
        let values = self.values_of(list)?;
        self.spend(values.len() as u64)?;
        if matches!(name, "sort" | "List::Util::reduce" | "List::Util::reductions") {
            let code = match (block, code) {
                (None, Some(code)) => {
                    let code = self.scalar(code)?;
                    Some(self.code_of(&code)?)
                }
                _ => None,
            };
            let before = (self.variable(Place::Global(LEFT)), self.variable(Place::Global(RIGHT)));
            let result = if name == "sort" {
                self.sorted(values, block, code.as_ref()).map(Given::Many)
            } else {
                self.reduced(values, block, code.as_ref(), name.ends_with("reductions"))
            };
            self.set_global(LEFT, before.0);
            self.set_global(RIGHT, before.1);
            return match result? {
                Given::Many(values) if wants != Want::List => Ok(Given::One(Scalar::count(values.len()))),
                other => Ok(other),
            };
        }
        let topic = self.variable(Place::Global(TOPIC));
        let result = self.each_value(name, block, code, values, wants);
        self.set_global(TOPIC, topic);
        result
    }

    fn each_value(&mut self, name: &str, block: Option<&Block>, code: Option<&Expr>, values: Vec<Slot>, wants: Want) -> Run<Given> {
        let mut out = Vec::new();
        for slot in values {
            self.spend(1)?;
            self.set_global(TOPIC, Variable::Scalar(slot.clone()));
            if name == "map" {
                let given = match (block, code) {
                    (Some(block), _) => self.block_value(block, Want::List)?,
                    (None, Some(code)) => self.given(code, Want::List)?,
                    (None, None) => continue,
                };
                let mut made = Vec::new();
                given.append_to(&mut made);
                out.extend(owned(made));
                continue;
            }
            let is_true = match (block, code) {
                (Some(block), _) => self.block_value(block, Want::Scalar)?.scalar().is_true(),
                (None, Some(code)) => {
                    let value = self.scalar(code)?;
                    if name != "grep" && matches!(value, Scalar::Ref(Target::Code(_))) {
                        let code = self.code_of(&value)?;
                        self.call(&code, Array::of(vec![slot.clone()]), Want::Scalar)?.scalar().is_true()
                    } else {
                        value.is_true()
                    }
                }
                (None, None) => false,
            };
            match (name, is_true) {
                ("grep", true) => out.push(slot),
                ("List::Util::first", true) => return Ok(Given::One(slot.get())),
                ("List::Util::any", true) | ("List::Util::notall", false) => return Ok(Given::One(Scalar::truth(true))),
                ("List::Util::none", true) | ("List::Util::all", false) => return Ok(Given::One(Scalar::truth(false))),
                _ => {}
            }
        }
        Ok(match name {
            "map" | "grep" if wants == Want::List => Given::Many(out),
            "map" | "grep" => Given::One(Scalar::count(out.len())),
            "List::Util::first" => Given::One(Scalar::Undef),
            _ => Given::One(Scalar::truth(matches!(name, "List::Util::none" | "List::Util::all"))),
        })
    }

    fn with_pair(&mut self, left: Slot, right: Slot, block: Option<&Block>, code: Option<&Rc<Code>>) -> Run<Scalar> {
        self.set_global(LEFT, Variable::Scalar(left));
        self.set_global(RIGHT, Variable::Scalar(right));
        match (block, code) {
            (Some(block), _) => self.block_value(block, Want::Scalar).map(Given::scalar),
            (None, Some(code)) => self.call(code, Array::of(Vec::new()), Want::Scalar).map(Given::scalar),
            (None, None) => Ok(Scalar::Undef),
        }
    }

    fn reduced(&mut self, values: Vec<Slot>, block: Option<&Block>, code: Option<&Rc<Code>>, keeps_all: bool) -> Run<Given> {
        let mut values = values.into_iter();
        let Some(mut total) = values.next() else {
            return Ok(if keeps_all { Given::Many(Vec::new()) } else { Given::One(Scalar::Undef) });
        };
        let mut all = vec![Slot::new(total.get())];
        for value in values {
            self.spend(1)?;
            total = Slot::new(self.with_pair(total, value, block, code)?);
            if keeps_all {
                all.push(Slot::new(total.get()));
            }
        }
        Ok(if keeps_all { Given::Many(all) } else { Given::One(total.get()) })
    }

    fn sorted(&mut self, mut values: Vec<Slot>, block: Option<&Block>, code: Option<&Rc<Code>>) -> Run<Vec<Slot>> {
        self.spend(values.len() as u64 * 8)?;
        if block.is_none() && code.is_none() {
            values.sort_by(|left, right| left.with(|left| right.with(|right| text_order(left, right))));
            return Ok(values);
        }
        if let Some((operator, is_reversed)) = block.and_then(simple_order) {
            values.sort_by(|left, right| {
                let (left, right) = if is_reversed { (right, left) } else { (left, right) };
                left.with(|left| {
                    right.with(|right| match operator {
                        Operator::Compare => numeric_order(left, right),
                        _ => text_order(left, right),
                    })
                })
            });
            return Ok(values);
        }
        self.merged(values, block, code)
    }

    /// A merge sort: a comparison that contradicts itself gives some order, and never a crash.
    fn merged(&mut self, mut left: Vec<Slot>, block: Option<&Block>, code: Option<&Rc<Code>>) -> Run<Vec<Slot>> {
        if left.len() < 2 {
            return Ok(left);
        }
        let right = left.split_off(left.len() / 2);
        let left = self.merged(left, block, code)?;
        let right = self.merged(right, block, code)?;
        let mut out = Vec::with_capacity(left.len() + right.len());
        let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());
        while let (Some(first), Some(second)) = (left.peek().cloned(), right.peek().cloned()) {
            self.spend(1)?;
            let takes_right = self.with_pair(first, second, block, code)?.to_number() > 0.0;
            out.extend(if takes_right { right.next() } else { left.next() });
        }
        out.extend(left);
        out.extend(right);
        Ok(out)
    }
}

/// `{ $a <=> $b }` and its like, which need no call for each pair.
fn simple_order(block: &Block) -> Option<(Operator, bool)> {
    let [Stmt { kind: StmtKind::Expr(Expr::Binary(operator @ (Operator::Compare | Operator::TextCompare), left, right, _)), .. }] =
        block.statements.as_slice()
    else {
        return None;
    };
    match (&**left, &**right) {
        (Expr::Variable(Sigil::Scalar, Place::Global(LEFT)), Expr::Variable(Sigil::Scalar, Place::Global(RIGHT))) => Some((*operator, false)),
        (Expr::Variable(Sigil::Scalar, Place::Global(RIGHT)), Expr::Variable(Sigil::Scalar, Place::Global(LEFT))) => Some((*operator, true)),
        _ => None,
    }
}

fn groups_of(text: &str, spans: &Spans) -> Vec<Slot> {
    (1..spans.len()).map(|group| Slot::new(group_text(text, spans, group).map_or(Scalar::Undef, Scalar::text))).collect()
}
