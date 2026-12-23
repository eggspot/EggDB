//! Turns a function's syntax tree into the machine's instructions. Names are resolved here:
//! a variable an inner function uses lives in a cell both share.

use super::tree::{
    Argument, Binary, CatchClause, ClassDef, Clause, Declared, Expr, FunctionDef, Gathered, Logic, MapItem, Member, Name,
    Parameter, ParameterKind, Part, Stmt, StmtKind, Unary,
};
use super::value::Value;
use super::Flavor;
use crate::ScriptError;
use std::rc::Rc;

/// One instruction. What an instruction takes from the stack is written before `->`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Op {
    Constant(u32),
    Null,
    Undefined,
    Unset,
    Boolean(bool),
    LoadLocal(u32),
    StoreLocal(u32),
    LoadCell(u32),
    StoreCell(u32),
    LoadCaptured(u32),
    StoreCaptured(u32),
    LoadGlobal(u32),
    StoreGlobal(u32),
    TypeOfGlobal(u32),
    /// Empties a variable, in a new cell when it is captured.
    Fresh(u32),
    /// Gives a captured variable a new cell with the same value.
    CopyFresh(u32),
    Pop,
    Duplicate,
    DuplicateTwo,
    Swap,
    RotateThree,
    RotateFour,
    Unary(Unary),
    Binary(Binary),
    Update(Binary),
    ToNumber,
    Jump(u32),
    JumpIfFalse(u32),
    JumpIfTrue(u32),
    JumpIfFalseKeep(u32),
    JumpIfTrueKeep(u32),
    JumpIfPresentKeep(u32),
    JumpIfDefined(u32),
    JumpIfNullish(u32),
    JumpIfNullishCall(u32),
    MakeList(u32),
    MakeTuple(u32),
    MakeSet(u32),
    MakeMap,
    MapInsert,
    MapSpread,
    MapGetter(u32),
    MapWithout(u32),
    ListPush,
    ListSpread,
    SetAdd,
    ListToTuple,
    ListToSet,
    LoadAttribute(u32),
    StoreAttribute(u32),
    DeleteAttribute(u32),
    LoadIndex,
    StoreIndex,
    DeleteIndex,
    MakeSlice,
    LoadMethod(u32),
    LoadIndexMethod,
    LoadSuperMethod(u32),
    LoadSuperConstructor,
    Call(u32),
    CallSpread,
    New(u32),
    NewSpread,
    InitializeFields,
    MakeFunction(u32, u32),
    MakeClass(u32),
    ClassMember(u32, MemberKind),
    This,
    Arguments,
    MakePattern(u32, u32),
    Iterate,
    IterateKeys,
    NextOr(u32),
    Unpack(u32),
    UnpackRest(u32, u32),
    Join(u32),
    Format(Option<char>, bool),
    PushHandler(u32),
    PopHandler,
    BeginCatch,
    LoadCaught,
    EndCatch,
    Matches,
    Throw,
    ThrowAgain,
    ThrowConstant(u32),
    Yield,
    Return,
    Import(u32),
    FailAssertion,
    Enter,
    Exit(u32),
    ExitThrown(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberKind {
    Method,
    Static,
    Getter,
    Setter,
    StaticGetter,
    Fields,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capture {
    Local(u32),
    Captured(u32),
}

#[derive(Debug, Clone)]
pub(crate) struct Slot {
    pub(crate) name: Name,
    pub(crate) kind: ParameterKind,
    pub(crate) has_default: bool,
}

/// A compiled function. Its parameters take the first slots, in order.
#[derive(Debug, Default)]
pub(crate) struct Code {
    pub(crate) name: FunctionName,
    pub(crate) ops: Vec<Op>,
    pub(crate) lines: Vec<u32>,
    pub(crate) constants: Vec<Value>,
    pub(crate) names: Vec<Name>,
    pub(crate) functions: Vec<Rc<Code>>,
    pub(crate) parameters: Vec<Slot>,
    pub(crate) slots: u32,
    pub(crate) slot_names: Vec<Name>,
    pub(crate) cells: Vec<u32>,
    pub(crate) captures: Vec<Capture>,
    pub(crate) is_generator: bool,
    pub(crate) is_arrow: bool,
}

/// A function's name, empty until it is known.
#[derive(Debug, Clone)]
pub(crate) struct FunctionName(pub(crate) Name);

impl Default for FunctionName {
    fn default() -> Self {
        Self(Rc::from(""))
    }
}

#[derive(Debug, Default)]
struct Scope {
    names: Vec<(Name, u32, bool)>,
    is_class: bool,
}

#[derive(Debug)]
enum Control {
    Loop { label: Option<Name>, breaks: Vec<usize>, continues: Vec<usize>, has_iterator: bool, takes_break: bool, takes_continue: bool },
    Handler,
    Catch,
    Finally(Rc<[Stmt]>),
    With(u32),
}

#[derive(Debug, Default)]
struct FunctionState {
    code: Code,
    scopes: Vec<Scope>,
    controls: Vec<Control>,
    captured: Vec<bool>,
    globals: Vec<Name>,
    chains: Vec<Vec<usize>>,
    line: u32,
    /// Whether this is the constructor of a class that extends another.
    is_derived: bool,
}

#[derive(Debug, Clone, Copy)]
enum Place {
    Local(u32, bool),
    Captured(u32),
    Global,
}

pub(crate) struct Compiler {
    flavor: Flavor,
    functions: Vec<FunctionState>,
}

type Result<T, E = ScriptError> = std::result::Result<T, E>;

const MOST_OPS: usize = 4_000_000;

/// Compiles a function that no other encloses.
pub(crate) fn compile(flavor: Flavor, function: &FunctionDef) -> Result<Rc<Code>> {
    let mut compiler = Compiler { flavor, functions: Vec::new() };
    compiler.function(function, false, false)
}

impl Compiler {
    fn state(&mut self) -> &mut FunctionState {
        if self.functions.is_empty() {
            self.functions.push(FunctionState::default());
        }
        let last = self.functions.len() - 1;
        &mut self.functions[last]
    }

    fn error<T>(&mut self, message: impl Into<String>) -> Result<T> {
        let line = self.state().line;
        Err(ScriptError::syntax(line, message))
    }

    fn emit(&mut self, op: Op) -> usize {
        let state = self.state();
        state.code.ops.push(op);
        state.code.lines.push(state.line);
        state.code.ops.len() - 1
    }

    fn here(&mut self) -> u32 {
        self.state().code.ops.len() as u32
    }

    fn patch(&mut self, at: usize) {
        let target = self.here();
        let Some(op) = self.state().code.ops.get_mut(at) else {
            return;
        };
        *op = match *op {
            Op::Jump(_) => Op::Jump(target),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(target),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(target),
            Op::JumpIfFalseKeep(_) => Op::JumpIfFalseKeep(target),
            Op::JumpIfTrueKeep(_) => Op::JumpIfTrueKeep(target),
            Op::JumpIfPresentKeep(_) => Op::JumpIfPresentKeep(target),
            Op::JumpIfDefined(_) => Op::JumpIfDefined(target),
            Op::JumpIfNullish(_) => Op::JumpIfNullish(target),
            Op::JumpIfNullishCall(_) => Op::JumpIfNullishCall(target),
            Op::NextOr(_) => Op::NextOr(target),
            Op::PushHandler(_) => Op::PushHandler(target),
            other => other,
        };
    }

    fn patch_all(&mut self, jumps: Vec<usize>) {
        for at in jumps {
            self.patch(at);
        }
    }

    fn name(&mut self, name: &Name) -> u32 {
        let names = &mut self.state().code.names;
        match names.iter().position(|known| known == name) {
            Some(at) => at as u32,
            None => {
                names.push(Rc::clone(name));
                (names.len() - 1) as u32
            }
        }
    }

    fn constant(&mut self, value: Value) {
        let constants = &mut self.state().code.constants;
        constants.push(value);
        let at = constants.len() - 1;
        self.emit(Op::Constant(at as u32));
    }

    fn slot(&mut self, name: &str) -> u32 {
        let state = self.state();
        let slot = state.code.slots;
        state.code.slots += 1;
        state.code.slot_names.push(Rc::from(name));
        state.captured.push(false);
        slot
    }

    fn declare(&mut self, name: &Name, is_constant: bool) -> u32 {
        let known = self.state().scopes.last().and_then(|scope| scope.names.iter().find(|(known, _, _)| known == name).map(|found| found.1));
        if let Some(slot) = known {
            return slot;
        }
        let slot = self.slot(name);
        if let Some(scope) = self.state().scopes.last_mut() {
            scope.names.push((Rc::clone(name), slot, is_constant));
        }
        slot
    }

    fn find(&mut self, depth: usize, name: &Name) -> Option<Place> {
        let is_current = depth + 1 == self.functions.len();
        let state = self.functions.get(depth)?;
        if state.globals.contains(name) {
            return None;
        }
        let local = state
            .scopes
            .iter()
            .rev()
            .filter(|scope| is_current || !scope.is_class)
            .find_map(|scope| scope.names.iter().rev().find(|(known, _, _)| known == name));
        if let Some((_, slot, is_constant)) = local {
            return Some(Place::Local(*slot, *is_constant));
        }
        let source = match self.find(depth.checked_sub(1)?, name)? {
            Place::Local(slot, _) => {
                if let Some(captured) = self.functions[depth - 1].captured.get_mut(slot as usize) {
                    *captured = true;
                }
                Capture::Local(slot)
            }
            Place::Captured(at) => Capture::Captured(at),
            Place::Global => return None,
        };
        let captures = &mut self.functions[depth].code.captures;
        let at = captures.iter().position(|known| *known == source).unwrap_or_else(|| {
            captures.push(source);
            captures.len() - 1
        });
        Some(Place::Captured(at as u32))
    }

    fn place(&mut self, name: &Name) -> Place {
        self.find(self.functions.len().saturating_sub(1), name).unwrap_or(Place::Global)
    }

    fn load_name(&mut self, name: &Name) {
        let op = match self.place(name) {
            Place::Local(slot, _) => Op::LoadLocal(slot),
            Place::Captured(at) => Op::LoadCaptured(at),
            Place::Global if self.flavor == Flavor::JavaScript && &**name == "undefined" => Op::Undefined,
            Place::Global if self.flavor == Flavor::JavaScript && &**name == "arguments" => Op::Arguments,
            Place::Global => Op::LoadGlobal(self.name(name)),
        };
        self.emit(op);
    }

    fn store_name(&mut self, name: &Name, is_first: bool) {
        let op = match self.place(name) {
            Place::Local(_, true) if !is_first => Op::ThrowConstant(self.name(name)),
            Place::Local(slot, _) => Op::StoreLocal(slot),
            Place::Captured(at) => Op::StoreCaptured(at),
            Place::Global => Op::StoreGlobal(self.name(name)),
        };
        self.emit(op);
    }

    /// Compiles `function` as a function of its own; its code is not made a value yet.
    fn function(&mut self, function: &FunctionDef, is_derived: bool, initializes: bool) -> Result<Rc<Code>> {
        let mut state = FunctionState { line: function.line, is_derived, ..FunctionState::default() };
        state.code.name = FunctionName(Rc::clone(&function.name));
        state.code.is_generator = function.is_generator;
        state.code.is_arrow = function.is_arrow;
        state.scopes.push(Scope::default());
        self.functions.push(state);
        let mut patterns = Vec::new();
        for Parameter { target, default, kind } in &function.parameters {
            let name: Name = match target {
                Expr::Name(name) => Rc::clone(name),
                _ => Rc::from(""),
            };
            let slot = if name.is_empty() { self.slot("") } else { self.declare(&name, false) };
            if slot as usize != self.state().code.parameters.len() {
                return self.error(format!("duplicate argument '{name}' in function definition"));
            }
            self.state().code.parameters.push(Slot { name: Rc::clone(&name), kind: *kind, has_default: default.is_some() });
            patterns.push((slot, target, default));
        }
        if self.flavor == Flavor::JavaScript {
            for (slot, target, default) in patterns {
                if let Some(default) = default {
                    self.emit(Op::LoadLocal(slot));
                    let given = self.emit(Op::JumpIfDefined(0));
                    self.expr(default)?;
                    self.emit(Op::StoreLocal(slot));
                    self.patch(given);
                }
                if !matches!(target, Expr::Name(_)) {
                    let mut names = Vec::new();
                    target_names(target, &mut names);
                    for name in names {
                        self.declare(&name, false);
                    }
                    self.emit(Op::LoadLocal(slot));
                    self.store(target, true)?;
                }
            }
            if initializes && !is_derived {
                self.emit(Op::InitializeFields);
            }
            let mut variables = Vec::new();
            hoisted(&function.body, &mut variables);
            for name in variables {
                let known = self.state().code.slots;
                let slot = self.declare(&name, false);
                if slot == known {
                    self.emit(Op::Undefined);
                    self.emit(Op::StoreLocal(slot));
                }
            }
            self.state().scopes.push(Scope::default());
            self.block(&function.body)?;
        } else {
            let (mut assigned, mut globals, mut nonlocals) = (Vec::new(), Vec::new(), Vec::new());
            assignments(&function.body, &mut assigned, &mut globals, &mut nonlocals);
            for name in &nonlocals {
                let depth = self.functions.len() - 1;
                if self.find(depth, name).is_none() {
                    return self.error(format!("no binding for nonlocal '{name}' found"));
                }
            }
            if let Some(name) = globals.iter().find(|name| function.parameters.iter().any(|known| matches!(&known.target, Expr::Name(known) if known == *name))) {
                return self.error(format!("name '{name}' is parameter and global"));
            }
            self.state().globals = globals;
            for name in assigned {
                if !self.state().globals.contains(&name) && !nonlocals.contains(&name) {
                    self.declare(&name, false);
                }
            }
            self.statements(&function.body)?;
        }
        self.emit(if self.flavor == Flavor::Python { Op::Null } else { Op::Undefined });
        self.emit(Op::Return);
        let mut state = self.functions.pop().unwrap_or_default();
        if state.code.ops.len() > MOST_OPS {
            return Err(ScriptError::limit(function.line, "the function is too long"));
        }
        let captured = &state.captured;
        let is_cell = |slot: u32| captured.get(slot as usize).copied().unwrap_or(false);
        for op in &mut state.code.ops {
            match *op {
                Op::LoadLocal(slot) if is_cell(slot) => *op = Op::LoadCell(slot),
                Op::StoreLocal(slot) if is_cell(slot) => *op = Op::StoreCell(slot),
                _ => {}
            }
        }
        state.code.cells = (0..state.code.slots).filter(|slot| is_cell(*slot)).collect();
        Ok(Rc::new(state.code))
    }

    fn make_function(&mut self, function: &FunctionDef, is_derived: bool, initializes: bool) -> Result<()> {
        let mut defaults = 0;
        if self.flavor == Flavor::Python {
            for default in function.parameters.iter().filter_map(|parameter| parameter.default.as_ref()) {
                self.expr(default)?;
                defaults += 1;
            }
        }
        let code = self.function(function, is_derived, initializes)?;
        let functions = &mut self.state().code.functions;
        functions.push(code);
        let at = functions.len() - 1;
        self.emit(Op::MakeFunction(at as u32, defaults));
        Ok(())
    }

    /// A JavaScript block: its `let`, `const`, class and function names are declared first.
    fn block(&mut self, body: &[Stmt]) -> Result<()> {
        for statement in body {
            match &statement.kind {
                StmtKind::Declare(declared @ (Declared::Let | Declared::Const), targets) => {
                    for (target, _) in targets {
                        let mut names = Vec::new();
                        target_names(target, &mut names);
                        for name in names {
                            let is_known = self.state().scopes.last().is_some_and(|scope| scope.names.iter().any(|(known, _, _)| *known == name));
                            if is_known {
                                self.state().line = statement.line;
                                return self.error(format!("Identifier '{name}' has already been declared"));
                            }
                            let slot = self.declare(&name, *declared == Declared::Const);
                            self.emit(Op::Fresh(slot));
                        }
                    }
                }
                StmtKind::Class(class) => {
                    let slot = self.declare(&class.name, false);
                    self.emit(Op::Fresh(slot));
                }
                StmtKind::Function(function) => {
                    let slot = self.declare(&function.name, false);
                    self.emit(Op::Fresh(slot));
                }
                _ => {}
            }
        }
        for statement in body {
            if let StmtKind::Function(function) = &statement.kind {
                self.state().line = statement.line;
                self.make_function(function, false, false)?;
                self.store_name(&function.name, true);
            }
        }
        self.statements(body)
    }

    fn scoped(&mut self, body: &[Stmt]) -> Result<()> {
        if self.flavor == Flavor::Python {
            return self.statements(body);
        }
        self.state().scopes.push(Scope::default());
        self.block(body)?;
        self.state().scopes.pop();
        Ok(())
    }

    fn statements(&mut self, body: &[Stmt]) -> Result<()> {
        body.iter().try_for_each(|statement| self.statement(statement))
    }

    /// Leaves every control above `depth`; `keeps_value` when a value to return is on the stack.
    fn unwind(&mut self, depth: usize, keeps_value: bool) -> Result<()> {
        let controls = &mut self.state().controls;
        let mut left = controls.split_off(depth.min(controls.len()));
        let mut outer: Vec<Control> = Vec::new();
        while let Some(control) = left.pop() {
            match &control {
                Control::Handler => {
                    self.emit(Op::PopHandler);
                }
                Control::Catch => {
                    self.emit(Op::EndCatch);
                }
                Control::Loop { has_iterator: true, .. } if !keeps_value => {
                    self.emit(Op::Pop);
                }
                Control::Loop { .. } => {}
                Control::With(slot) => {
                    self.emit(Op::PopHandler);
                    self.emit(Op::Exit(*slot));
                }
                Control::Finally(body) => {
                    self.emit(Op::PopHandler);
                    let body = Rc::clone(body);
                    let line = self.state().line;
                    self.state().controls.append(&mut left);
                    let depth_now = self.state().controls.len();
                    self.scoped(&body)?;
                    left = self.state().controls.split_off(depth.min(depth_now));
                    self.state().line = line;
                }
            }
            outer.push(control);
        }
        outer.reverse();
        self.state().controls.extend(outer);
        Ok(())
    }

    fn enter_loop(&mut self, label: &Option<Name>, has_iterator: bool) {
        self.state().controls.push(Control::Loop {
            label: label.clone(),
            breaks: Vec::new(),
            continues: Vec::new(),
            has_iterator,
            takes_break: true,
            takes_continue: true,
        });
    }

    fn patch_continues(&mut self) {
        if let Some(Control::Loop { continues, .. }) = self.state().controls.last_mut() {
            let jumps = std::mem::take(continues);
            self.patch_all(jumps);
        }
    }

    fn leave_loop(&mut self) -> Vec<usize> {
        match self.state().controls.pop() {
            Some(Control::Loop { breaks, .. }) => breaks,
            _ => Vec::new(),
        }
    }

    fn leave(&mut self, wanted: &Option<Name>, is_continue: bool) -> Result<()> {
        let found = self.state().controls.iter().rposition(|control| match control {
            Control::Loop { label, takes_break, takes_continue, .. } => {
                let takes = if is_continue { *takes_continue } else { *takes_break || wanted.is_some() };
                takes && (wanted.is_none() || wanted == label)
            }
            _ => false,
        });
        let Some(depth) = found else {
            return self.error(match (wanted, is_continue, self.flavor) {
                (Some(label), ..) => format!("Undefined label '{label}'"),
                (None, true, Flavor::Python) => "'continue' not properly in loop".to_owned(),
                (None, false, Flavor::Python) => "'break' outside loop".to_owned(),
                (None, true, _) => "Illegal continue statement: no surrounding iteration statement".to_owned(),
                (None, false, _) => "Illegal break statement".to_owned(),
            });
        };
        self.unwind(depth + 1, false)?;
        if !is_continue && matches!(self.state().controls.get(depth), Some(Control::Loop { has_iterator: true, .. })) {
            self.emit(Op::Pop);
        }
        let jump = self.emit(Op::Jump(0));
        if let Some(Control::Loop { breaks, continues, .. }) = self.state().controls.get_mut(depth) {
            if is_continue { continues.push(jump) } else { breaks.push(jump) }
        }
        Ok(())
    }

    fn statement(&mut self, statement: &Stmt) -> Result<()> {
        self.state().line = statement.line;
        match &statement.kind {
            StmtKind::Expr(value) => {
                self.expr(value)?;
                self.emit(Op::Pop);
            }
            StmtKind::Declare(declared, targets) => {
                for (target, value) in targets {
                    match value {
                        Some(value) => self.named_value(target, value)?,
                        None if *declared == Declared::Var => continue,
                        None => {
                            self.emit(Op::Undefined);
                        }
                    }
                    self.store(target, true)?;
                }
            }
            StmtKind::Assign(targets, value) => {
                self.expr(value)?;
                for (at, target) in targets.iter().enumerate() {
                    if at + 1 < targets.len() {
                        self.emit(Op::Duplicate);
                    }
                    self.store(target, false)?;
                }
            }
            StmtKind::If(test, then, otherwise) => {
                self.expr(test)?;
                let skip = self.emit(Op::JumpIfFalse(0));
                self.scoped(then)?;
                if otherwise.is_empty() {
                    self.patch(skip);
                } else {
                    let end = self.emit(Op::Jump(0));
                    self.patch(skip);
                    self.scoped(otherwise)?;
                    self.patch(end);
                }
            }
            StmtKind::While { test, body, otherwise, label } => {
                let start = self.here();
                self.expr(test)?;
                let end = self.emit(Op::JumpIfFalse(0));
                self.enter_loop(label, false);
                self.scoped(body)?;
                self.patch_continues();
                self.emit(Op::Jump(start));
                let breaks = self.leave_loop();
                self.patch(end);
                self.statements(otherwise)?;
                self.patch_all(breaks);
            }
            StmtKind::DoWhile { body, test, label } => {
                let start = self.here();
                self.enter_loop(label, false);
                self.scoped(body)?;
                self.patch_continues();
                self.expr(test)?;
                self.emit(Op::JumpIfTrue(start));
                let breaks = self.leave_loop();
                self.patch_all(breaks);
            }
            StmtKind::For { start, test, update, body, label } => {
                self.state().scopes.push(Scope::default());
                let mut own = Vec::new();
                if let Some(start) = start {
                    self.block(std::slice::from_ref(start))?;
                    if matches!(start.kind, StmtKind::Declare(Declared::Let, _)) {
                        own = self.state().scopes.last().map(|scope| scope.names.iter().map(|(_, slot, _)| *slot).collect()).unwrap_or_default();
                    }
                }
                let top = self.here();
                let end = match test {
                    Some(test) => {
                        self.expr(test)?;
                        Some(self.emit(Op::JumpIfFalse(0)))
                    }
                    None => None,
                };
                self.enter_loop(label, false);
                self.scoped(body)?;
                self.patch_continues();
                for slot in own {
                    self.emit(Op::CopyFresh(slot));
                }
                if let Some(update) = update {
                    self.expr(update)?;
                    self.emit(Op::Pop);
                }
                self.emit(Op::Jump(top));
                let breaks = self.leave_loop();
                self.patch_all(end.into_iter().chain(breaks).collect());
                self.state().scopes.pop();
            }
            StmtKind::Each { declared, target, iterable, by_name, body, otherwise, label } => {
                self.expr(iterable)?;
                self.emit(if *by_name { Op::IterateKeys } else { Op::Iterate });
                self.state().scopes.push(Scope::default());
                let mut slots = Vec::new();
                if matches!(declared, Declared::Let | Declared::Const) {
                    let mut names = Vec::new();
                    target_names(target, &mut names);
                    slots.extend(names.iter().map(|name| self.declare(name, *declared == Declared::Const)));
                }
                let top = self.here();
                let end = self.emit(Op::NextOr(0));
                for slot in slots {
                    self.emit(Op::Fresh(slot));
                }
                self.enter_loop(label, true);
                self.store(target, *declared != Declared::No)?;
                self.scoped(body)?;
                self.patch_continues();
                self.emit(Op::Jump(top));
                let breaks = self.leave_loop();
                self.state().scopes.pop();
                self.patch(end);
                self.statements(otherwise)?;
                self.patch_all(breaks);
            }
            StmtKind::Switch(value, cases) => {
                self.expr(value)?;
                let subject = self.slot("");
                self.emit(Op::StoreLocal(subject));
                self.state().scopes.push(Scope::default());
                let mut jumps = Vec::new();
                for (test, _) in cases {
                    if let Some(test) = test {
                        self.emit(Op::LoadLocal(subject));
                        self.expr(test)?;
                        self.emit(Op::Binary(Binary::StrictEqual));
                        jumps.push(Some(self.emit(Op::JumpIfTrue(0))));
                    } else {
                        jumps.push(None);
                    }
                }
                let otherwise = self.emit(Op::Jump(0));
                self.state().controls.push(Control::Loop {
                    label: None,
                    breaks: Vec::new(),
                    continues: Vec::new(),
                    has_iterator: false,
                    takes_break: true,
                    takes_continue: false,
                });
                let mut has_default = false;
                for ((_, body), jump) in cases.iter().zip(jumps) {
                    self.patch(jump.unwrap_or(otherwise));
                    has_default |= jump.is_none();
                    self.scoped(body)?;
                }
                if !has_default {
                    self.patch(otherwise);
                }
                let breaks = self.leave_loop();
                self.patch_all(breaks);
                self.state().scopes.pop();
            }
            StmtKind::Break(label) => self.leave(label, false)?,
            StmtKind::Continue(label) => self.leave(label, true)?,
            StmtKind::Return(value) => {
                match value {
                    Some(value) => self.expr(value)?,
                    None if self.flavor == Flavor::Python => {
                        self.emit(Op::Null);
                    }
                    None => {
                        self.emit(Op::Undefined);
                    }
                }
                self.unwind(0, true)?;
                self.emit(Op::Return);
            }
            StmtKind::Throw(Some(value)) => {
                self.expr(value)?;
                self.emit(Op::Throw);
            }
            StmtKind::Throw(None) => {
                self.emit(Op::ThrowAgain);
            }
            StmtKind::Try { body, catches, otherwise, finally } => self.guarded(body, catches, otherwise, finally)?,
            StmtKind::With { manager, target, body } => {
                self.expr(manager)?;
                let slot = self.slot("");
                self.emit(Op::Duplicate);
                self.emit(Op::StoreLocal(slot));
                self.emit(Op::Enter);
                match target {
                    Some(target) => self.store(target, false)?,
                    None => {
                        self.emit(Op::Pop);
                    }
                }
                let thrown = self.emit(Op::PushHandler(0));
                self.state().controls.push(Control::With(slot));
                self.statements(body)?;
                self.state().controls.pop();
                self.emit(Op::PopHandler);
                self.emit(Op::Exit(slot));
                let end = self.emit(Op::Jump(0));
                self.patch(thrown);
                self.emit(Op::BeginCatch);
                self.emit(Op::ExitThrown(slot));
                let handled = self.emit(Op::JumpIfTrue(0));
                self.emit(Op::ThrowAgain);
                self.patch(handled);
                self.emit(Op::EndCatch);
                self.patch(end);
            }
            StmtKind::Function(function) => {
                if self.flavor == Flavor::Python {
                    self.decorated(&function.decorators, |compiler| compiler.make_function(function, false, false))?;
                    self.store_name(&function.name, false);
                }
            }
            StmtKind::Class(class) => {
                self.decorated(&class.decorators, |compiler| compiler.class(class))?;
                self.store_name(&class.name, true);
            }
            StmtKind::Global(_) | StmtKind::Nonlocal(_) | StmtKind::Pass => {}
            StmtKind::Delete(targets) => targets.iter().try_for_each(|target| self.delete(target))?,
            StmtKind::Import { module, target } => {
                let name = self.name(module);
                self.emit(Op::Import(name));
                self.store_name(target, false);
            }
            StmtKind::ImportFrom { module, names } => {
                let module = self.name(module);
                self.emit(Op::Import(module));
                for (name, target) in names {
                    self.emit(Op::Duplicate);
                    let name = self.name(name);
                    self.emit(Op::LoadAttribute(name));
                    self.store_name(target, false);
                }
                self.emit(Op::Pop);
            }
            StmtKind::Assert(test, message) => {
                self.expr(test)?;
                let holds = self.emit(Op::JumpIfTrue(0));
                match message {
                    Some(message) => self.expr(message)?,
                    None => {
                        self.emit(Op::Unset);
                    }
                }
                self.emit(Op::FailAssertion);
                self.patch(holds);
            }
            StmtKind::Block(body, label) => {
                if label.is_some() {
                    self.state().controls.push(Control::Loop {
                        label: label.clone(),
                        breaks: Vec::new(),
                        continues: Vec::new(),
                        has_iterator: false,
                        takes_break: false,
                        takes_continue: false,
                    });
                }
                self.scoped(body)?;
                if label.is_some() {
                    let breaks = self.leave_loop();
                    self.patch_all(breaks);
                }
            }
        }
        Ok(())
    }

    fn decorated(&mut self, decorators: &[Expr], make: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        for decorator in decorators {
            self.expr(decorator)?;
            self.emit(Op::Unset);
        }
        make(self)?;
        for _ in decorators {
            self.emit(Op::Call(1));
        }
        Ok(())
    }

    fn guarded(&mut self, body: &[Stmt], catches: &[CatchClause], otherwise: &[Stmt], finally: &[Stmt]) -> Result<()> {
        if !finally.is_empty() {
            let thrown = self.emit(Op::PushHandler(0));
            self.state().controls.push(Control::Finally(Rc::from(finally)));
            self.guarded(body, catches, otherwise, &[])?;
            self.state().controls.pop();
            self.emit(Op::PopHandler);
            self.scoped(finally)?;
            let end = self.emit(Op::Jump(0));
            self.patch(thrown);
            self.emit(Op::BeginCatch);
            self.state().controls.push(Control::Catch);
            self.scoped(finally)?;
            self.state().controls.pop();
            self.emit(Op::ThrowAgain);
            self.patch(end);
            return Ok(());
        }
        if catches.is_empty() {
            self.scoped(body)?;
            return self.statements(otherwise);
        }
        let thrown = self.emit(Op::PushHandler(0));
        self.state().controls.push(Control::Handler);
        self.scoped(body)?;
        self.state().controls.pop();
        self.emit(Op::PopHandler);
        self.statements(otherwise)?;
        let mut ends = vec![self.emit(Op::Jump(0))];
        self.patch(thrown);
        self.emit(Op::BeginCatch);
        self.state().controls.push(Control::Catch);
        for clause in catches {
            let skip = match &clause.types {
                Some(types) => {
                    self.emit(Op::LoadCaught);
                    self.expr(types)?;
                    self.emit(Op::Matches);
                    Some(self.emit(Op::JumpIfFalse(0)))
                }
                None => None,
            };
            self.state().scopes.push(Scope::default());
            if let Some(target) = &clause.target {
                let is_own = self.flavor == Flavor::JavaScript;
                if is_own {
                    let mut names = Vec::new();
                    target_names(target, &mut names);
                    for name in names {
                        let slot = self.declare(&name, false);
                        self.emit(Op::Fresh(slot));
                    }
                }
                self.emit(Op::LoadCaught);
                self.store(target, is_own)?;
            }
            self.scoped(&clause.body)?;
            self.state().scopes.pop();
            self.emit(Op::EndCatch);
            ends.push(self.emit(Op::Jump(0)));
            if let Some(skip) = skip {
                self.patch(skip);
            }
        }
        self.state().controls.pop();
        self.emit(Op::ThrowAgain);
        self.patch_all(ends);
        Ok(())
    }

    fn class(&mut self, class: &ClassDef) -> Result<()> {
        let name = self.name(&class.name);
        match &class.parent {
            Some(parent) => self.expr(parent)?,
            None => {
                self.emit(Op::Unset);
            }
        }
        self.state().scopes.push(Scope { names: Vec::new(), is_class: self.flavor == Flavor::Python });
        if self.flavor == Flavor::JavaScript {
            self.declare(&class.name, false);
            let is_derived = class.parent.is_some();
            let written = class.members.iter().find_map(|member| match member {
                Member::Method { name, function, is_static: false, .. } if &**name == "constructor" => Some(Rc::clone(function)),
                _ => None,
            });
            let constructor = written.unwrap_or_else(|| Rc::new(default_constructor(class, is_derived)));
            self.make_function(&constructor, is_derived, true)?;
        } else {
            self.emit(Op::Unset);
        }
        self.emit(Op::MakeClass(name));
        if self.flavor == Flavor::JavaScript {
            self.emit(Op::Duplicate);
            self.store_name(&class.name, true);
        }
        let mut fields = Vec::new();
        for member in &class.members {
            match member {
                Member::Method { name, .. } if self.flavor == Flavor::JavaScript && &**name == "constructor" => {}
                Member::Method { name, function, is_static, is_getter, is_setter } => {
                    self.decorated(&function.decorators, |compiler| compiler.make_function(function, false, false))?;
                    let kind = match (is_static, is_getter, is_setter) {
                        (true, true, _) => MemberKind::StaticGetter,
                        (true, ..) => MemberKind::Static,
                        (_, true, _) => MemberKind::Getter,
                        (_, _, true) => MemberKind::Setter,
                        _ => MemberKind::Method,
                    };
                    let at = self.name(name);
                    self.emit(Op::ClassMember(at, kind));
                }
                Member::Field { name, value, is_static } if *is_static || self.flavor == Flavor::Python => {
                    match value {
                        Some(value) => self.expr(value)?,
                        None => {
                            self.emit(Op::Undefined);
                        }
                    }
                    if self.flavor == Flavor::Python {
                        self.emit(Op::Duplicate);
                        let slot = self.declare(name, false);
                        self.emit(Op::StoreLocal(slot));
                    }
                    let at = self.name(name);
                    self.emit(Op::ClassMember(at, MemberKind::Static));
                }
                Member::Field { name, value, .. } => fields.push(Stmt {
                    line: class.line,
                    kind: StmtKind::Expr(Expr::Assign(
                        Box::new(Expr::Attribute(Box::new(Expr::This), Rc::clone(name), false, class.line)),
                        Box::new(value.clone().unwrap_or(Expr::Undefined)),
                    )),
                }),
            }
        }
        if !fields.is_empty() {
            let initializer = FunctionDef {
                name: Rc::from("fields"),
                parameters: Vec::new(),
                body: fields,
                is_generator: false,
                is_arrow: false,
                decorators: Vec::new(),
                line: class.line,
            };
            self.make_function(&initializer, false, false)?;
            self.emit(Op::ClassMember(name, MemberKind::Fields));
        }
        self.state().scopes.pop();
        Ok(())
    }

    fn delete(&mut self, target: &Expr) -> Result<()> {
        match target {
            Expr::Name(name) => {
                self.load_name(name);
                self.emit(Op::Pop);
                self.emit(Op::Unset);
                self.store_name(name, false);
            }
            Expr::Attribute(object, name, _, line) => {
                self.expr(object)?;
                self.state().line = *line;
                let name = self.name(name);
                self.emit(Op::DeleteAttribute(name));
                self.emit(Op::Pop);
            }
            Expr::Index(object, key, _, line) => {
                self.expr(object)?;
                self.expr(key)?;
                self.state().line = *line;
                self.emit(Op::DeleteIndex);
                self.emit(Op::Pop);
            }
            Expr::Tuple(targets) | Expr::List(targets) => targets.iter().try_for_each(|target| self.delete(target))?,
            _ => return self.error("cannot delete expression"),
        }
        Ok(())
    }

    /// Stores the value on the stack in `target` and takes it from the stack.
    fn store(&mut self, target: &Expr, is_first: bool) -> Result<()> {
        match target {
            Expr::Name(name) => self.store_name(name, is_first),
            Expr::Attribute(object, name, _, line) => {
                self.expr(object)?;
                self.emit(Op::Swap);
                self.state().line = *line;
                let name = self.name(name);
                self.emit(Op::StoreAttribute(name));
                self.emit(Op::Pop);
            }
            Expr::Index(object, key, _, line) => {
                self.expr(object)?;
                self.emit(Op::Swap);
                self.expr(key)?;
                self.emit(Op::Swap);
                self.state().line = *line;
                self.emit(Op::StoreIndex);
                self.emit(Op::Pop);
            }
            Expr::Defaulted(target, default) => {
                self.emit(Op::Duplicate);
                let given = self.emit(Op::JumpIfDefined(0));
                self.emit(Op::Pop);
                self.expr(default)?;
                self.patch(given);
                self.store(target, is_first)?;
            }
            Expr::Tuple(targets) | Expr::List(targets) => {
                match targets.iter().position(|target| matches!(target, Expr::Spread(_))) {
                    Some(at) => {
                        if self.flavor == Flavor::JavaScript && at + 1 != targets.len() {
                            return self.error("Rest element must be last element");
                        }
                        self.emit(Op::UnpackRest(at as u32, (targets.len() - at - 1) as u32));
                    }
                    None => {
                        self.emit(Op::Unpack(targets.len() as u32));
                    }
                }
                for target in targets {
                    match target {
                        Expr::Spread(rest) if matches!(**rest, Expr::Spread(_)) => return self.error("multiple starred expressions in assignment"),
                        Expr::Spread(rest) => self.store(rest, is_first)?,
                        Expr::Undefined => {
                            self.emit(Op::Pop);
                        }
                        target => self.store(target, is_first)?,
                    }
                }
            }
            Expr::Map(items) => {
                let mut taken = 0;
                for item in items {
                    match item {
                        MapItem::Entry(key, target) => {
                            self.emit(Op::Duplicate);
                            self.expr(key)?;
                            self.emit(Op::LoadIndex);
                            self.store(target, is_first)?;
                            taken += 1;
                        }
                        MapItem::Spread(rest) => {
                            for item in items {
                                if let MapItem::Entry(key, _) = item {
                                    self.expr(key)?;
                                }
                            }
                            self.emit(Op::MapWithout(taken));
                            self.store(rest, is_first)?;
                        }
                        MapItem::Getter(..) => return self.error("Invalid destructuring assignment target"),
                    }
                }
                if !matches!(items.last(), Some(MapItem::Spread(_))) {
                    self.emit(Op::Pop);
                }
            }
            _ => {
                return self.error(match self.flavor {
                    Flavor::Python => "cannot assign to expression",
                    Flavor::JavaScript => "Invalid left-hand side in assignment",
                });
            }
        }
        Ok(())
    }

    /// A value that is assigned to `target`; a function or class without a name takes the target's.
    fn named_value(&mut self, target: &Expr, value: &Expr) -> Result<()> {
        if let (Expr::Name(name), Expr::Function(function)) = (target, value)
            && function.name.is_empty()
        {
            let named = FunctionDef { name: Rc::clone(name), ..FunctionDef::clone(function) };
            return self.make_function(&named, false, false);
        }
        self.expr(value)
    }

    fn arguments(&mut self, arguments: &[Argument]) -> Result<Option<u32>> {
        if arguments.iter().all(|argument| matches!(argument, Argument::Value(_))) {
            for argument in arguments {
                if let Argument::Value(value) = argument {
                    self.expr(value)?;
                }
            }
            return Ok(Some(arguments.len() as u32));
        }
        self.emit(Op::MakeList(0));
        for argument in arguments {
            match argument {
                Argument::Value(value) => {
                    self.expr(value)?;
                    self.emit(Op::ListPush);
                }
                Argument::Spread(value) => {
                    self.expr(value)?;
                    self.emit(Op::ListSpread);
                }
                Argument::Named(..) | Argument::SpreadNamed(_) => {}
            }
        }
        self.emit(Op::MakeMap);
        for argument in arguments {
            match argument {
                Argument::Named(name, value) => {
                    self.constant(Value::Text(Rc::clone(name)));
                    self.expr(value)?;
                    self.emit(Op::MapInsert);
                }
                Argument::SpreadNamed(value) => {
                    self.expr(value)?;
                    self.emit(Op::MapSpread);
                }
                Argument::Value(_) | Argument::Spread(_) => {}
            }
        }
        Ok(None)
    }

    fn missing_link(&mut self, op: Op) {
        let jump = self.emit(op);
        match self.state().chains.last_mut() {
            Some(chain) => chain.push(jump),
            None => self.patch(jump),
        }
    }

    fn call(&mut self, callee: &Expr, arguments: &[Argument], is_optional: bool, line: u32) -> Result<()> {
        let is_super = matches!(callee, Expr::Super) && self.flavor == Flavor::JavaScript;
        match callee {
            Expr::Super if is_super => {
                self.emit(Op::LoadSuperConstructor);
            }
            Expr::Attribute(object, name, is_link, _) => {
                let name = self.name(name);
                if matches!(**object, Expr::Super) {
                    self.emit(Op::LoadSuperMethod(name));
                } else {
                    self.expr(object)?;
                    if *is_link {
                        self.missing_link(Op::JumpIfNullish(0));
                    }
                    self.state().line = line;
                    self.emit(Op::LoadMethod(name));
                }
            }
            Expr::Index(object, key, is_link, _) if self.flavor == Flavor::JavaScript => {
                self.expr(object)?;
                if *is_link {
                    self.missing_link(Op::JumpIfNullish(0));
                }
                self.expr(key)?;
                self.emit(Op::LoadIndexMethod);
            }
            callee => {
                self.expr(callee)?;
                self.emit(Op::Unset);
            }
        }
        if is_optional {
            self.missing_link(Op::JumpIfNullishCall(0));
        }
        let count = self.arguments(arguments)?;
        self.state().line = line;
        self.emit(count.map_or(Op::CallSpread, Op::Call));
        if is_super && self.state().is_derived {
            self.emit(Op::InitializeFields);
        }
        Ok(())
    }

    fn gather(&mut self, kind: Gathered, element: &Expr, value: Option<&Expr>, clauses: &[Clause]) -> Result<()> {
        let Some((first, rest)) = clauses.split_first() else {
            return self.error("a comprehension needs a for clause");
        };
        if kind == Gathered::Generator {
            let source: Name = Rc::from(".0");
            let mut body = vec![Stmt { line: self.state().line, kind: StmtKind::Expr(Expr::Yield(Some(Box::new(element.clone())), false)) }];
            let first = Clause { target: first.target.clone(), iterable: Expr::Name(Rc::clone(&source)), conditions: first.conditions.clone() };
            for clause in rest.iter().rev().chain(std::iter::once(&first)) {
                for condition in clause.conditions.iter().rev() {
                    body = vec![Stmt { line: self.state().line, kind: StmtKind::If(condition.clone(), body, Vec::new()) }];
                }
                body = vec![Stmt {
                    line: self.state().line,
                    kind: StmtKind::Each {
                        declared: Declared::No,
                        target: clause.target.clone(),
                        iterable: clause.iterable.clone(),
                        by_name: false,
                        body,
                        otherwise: Vec::new(),
                        label: None,
                    },
                }];
            }
            let function = FunctionDef {
                name: Rc::from("<genexpr>"),
                parameters: vec![Parameter { target: Expr::Name(source), default: None, kind: ParameterKind::Ordinary }],
                body,
                is_generator: true,
                is_arrow: true,
                decorators: Vec::new(),
                line: self.state().line,
            };
            self.make_function(&function, false, false)?;
            self.emit(Op::Unset);
            let iterable = clauses.first().map(|clause| clause.iterable.clone()).unwrap_or(Expr::Null);
            self.expr(&iterable)?;
            self.emit(Op::Iterate);
            self.emit(Op::Call(1));
            return Ok(());
        }
        let result = self.slot("");
        self.emit(match kind {
            Gathered::Map => Op::MakeMap,
            Gathered::Set => Op::MakeSet(0),
            _ => Op::MakeList(0),
        });
        self.emit(Op::StoreLocal(result));
        self.expr(&first.iterable)?;
        self.state().scopes.push(Scope::default());
        self.gather_from(kind, element, value, first, rest, result)?;
        self.state().scopes.pop();
        self.emit(Op::LoadLocal(result));
        Ok(())
    }

    fn gather_from(&mut self, kind: Gathered, element: &Expr, value: Option<&Expr>, clause: &Clause, rest: &[Clause], result: u32) -> Result<()> {
        self.emit(Op::Iterate);
        let mut names = Vec::new();
        target_names(&clause.target, &mut names);
        for name in names {
            self.declare(&name, false);
        }
        let top = self.here();
        let end = self.emit(Op::NextOr(0));
        self.store(&clause.target, true)?;
        for condition in &clause.conditions {
            self.expr(condition)?;
            self.emit(Op::JumpIfFalse(top));
        }
        match rest.split_first() {
            Some((next, rest)) => {
                self.expr(&next.iterable)?;
                self.gather_from(kind, element, value, next, rest, result)?;
            }
            None => {
                self.emit(Op::LoadLocal(result));
                self.expr(element)?;
                match (kind, value) {
                    (Gathered::Map, Some(value)) => {
                        self.expr(value)?;
                        self.emit(Op::MapInsert);
                    }
                    (Gathered::Set, _) => {
                        self.emit(Op::SetAdd);
                    }
                    _ => {
                        self.emit(Op::ListPush);
                    }
                }
                self.emit(Op::Pop);
            }
        }
        self.emit(Op::Jump(top));
        self.patch(end);
        Ok(())
    }

    fn values(&mut self, values: &[Expr], whole: fn(u32) -> Op, from_list: Option<Op>) -> Result<()> {
        if values.iter().any(|value| matches!(value, Expr::Spread(_))) {
            self.emit(Op::MakeList(0));
            for value in values {
                if let Expr::Spread(value) = value {
                    self.expr(value)?;
                    self.emit(Op::ListSpread);
                } else {
                    self.expr(value)?;
                    self.emit(Op::ListPush);
                }
            }
            if let Some(op) = from_list {
                self.emit(op);
            }
            return Ok(());
        }
        values.iter().try_for_each(|value| self.expr(value))?;
        self.emit(whole(values.len() as u32));
        Ok(())
    }

    fn parts(&mut self, parts: &[Part]) -> Result<()> {
        for part in parts {
            match part {
                Part::Text(text) => self.constant(Value::Text(Rc::clone(text))),
                Part::Value { value, conversion, format } => {
                    self.expr(value)?;
                    if let Some(format) = format {
                        self.parts(format)?;
                    }
                    self.emit(Op::Format(*conversion, format.is_some()));
                }
            }
        }
        self.emit(Op::Join(parts.len() as u32));
        Ok(())
    }

    fn expr(&mut self, value: &Expr) -> Result<()> {
        match value {
            Expr::Null => {
                self.emit(Op::Null);
            }
            Expr::Undefined => {
                self.emit(Op::Undefined);
            }
            Expr::Boolean(value) => {
                self.emit(Op::Boolean(*value));
            }
            Expr::Integer(value) => self.constant(Value::Integer(*value)),
            Expr::Float(value) => self.constant(Value::Float(*value)),
            Expr::Text(text) => self.constant(Value::Text(Rc::clone(text))),
            Expr::Bytes(bytes) => {
                let text: String = bytes.iter().map(|byte| char::from(*byte)).collect();
                let name = self.name(&Rc::from("*bytes*"));
                self.emit(Op::LoadGlobal(name));
                self.emit(Op::Unset);
                self.constant(Value::text(text));
                self.emit(Op::Call(1));
            }
            Expr::Name(name) => self.load_name(name),
            Expr::This => {
                self.emit(Op::This);
            }
            Expr::Super => return self.error("'super' keyword unexpected here"),
            Expr::Pattern(source, flags) => {
                let (source, flags) = (self.name(source), self.name(flags));
                self.emit(Op::MakePattern(source, flags));
            }
            Expr::Joined(parts) => self.parts(parts)?,
            Expr::List(values) => self.values(values, Op::MakeList, None)?,
            Expr::Tuple(values) => self.values(values, Op::MakeTuple, Some(Op::ListToTuple))?,
            Expr::Set(values) => self.values(values, Op::MakeSet, Some(Op::ListToSet))?,
            Expr::Map(items) => {
                self.emit(Op::MakeMap);
                for item in items {
                    match item {
                        MapItem::Entry(key, value) => {
                            self.expr(key)?;
                            match key {
                                Expr::Text(name) => self.named_value(&Expr::Name(Rc::clone(name)), value)?,
                                _ => self.expr(value)?,
                            }
                            self.emit(Op::MapInsert);
                        }
                        MapItem::Spread(value) => {
                            self.expr(value)?;
                            self.emit(Op::MapSpread);
                        }
                        MapItem::Getter(name, function) => {
                            self.make_function(function, false, false)?;
                            let name = self.name(name);
                            self.emit(Op::MapGetter(name));
                        }
                    }
                }
            }
            Expr::Spread(_) => return self.error("can't use starred expression here"),
            Expr::Defaulted(..) => return self.error("Invalid shorthand property initializer"),
            Expr::Unary(Unary::TypeOf, value) => {
                if let Expr::Name(name) = &**value
                    && matches!(self.place(name), Place::Global)
                {
                    let name = self.name(name);
                    self.emit(Op::TypeOfGlobal(name));
                } else {
                    self.expr(value)?;
                    self.emit(Op::Unary(Unary::TypeOf));
                }
            }
            Expr::Unary(op, value) => {
                self.expr(value)?;
                self.emit(Op::Unary(*op));
            }
            Expr::Binary(op, left, right, line) => {
                self.expr(left)?;
                self.expr(right)?;
                self.state().line = *line;
                self.emit(Op::Binary(*op));
            }
            Expr::Compare(left, rest, line) => {
                self.expr(left)?;
                let mut failed = Vec::new();
                for (at, (op, right)) in rest.iter().enumerate() {
                    self.expr(right)?;
                    self.state().line = *line;
                    if at + 1 == rest.len() {
                        self.emit(Op::Binary(*op));
                    } else {
                        self.emit(Op::Duplicate);
                        self.emit(Op::RotateThree);
                        self.emit(Op::Binary(*op));
                        failed.push(self.emit(Op::JumpIfFalseKeep(0)));
                    }
                }
                if !failed.is_empty() {
                    let end = self.emit(Op::Jump(0));
                    self.patch_all(failed);
                    self.emit(Op::Swap);
                    self.emit(Op::Pop);
                    self.patch(end);
                }
            }
            Expr::Logic(logic, left, right) => {
                self.expr(left)?;
                let jump = self.emit(logic_jump(*logic));
                self.expr(right)?;
                self.patch(jump);
            }
            Expr::Choice(choice) => {
                let (test, then, otherwise) = &**choice;
                self.expr(test)?;
                let skip = self.emit(Op::JumpIfFalse(0));
                self.expr(then)?;
                let end = self.emit(Op::Jump(0));
                self.patch(skip);
                self.expr(otherwise)?;
                self.patch(end);
            }
            Expr::Assign(target, value) => {
                self.named_value(target, value)?;
                self.emit(Op::Duplicate);
                self.store(target, false)?;
            }
            Expr::Update(op, target, value, line) => {
                self.load_target(target)?;
                self.expr(value)?;
                self.state().line = *line;
                self.emit(Op::Update(*op));
                self.store_loaded(target)?;
            }
            Expr::UpdateLogic(logic, target, value) => {
                self.expr(target)?;
                let jump = self.emit(logic_jump(*logic));
                self.named_value(target, value)?;
                self.emit(Op::Duplicate);
                self.store(target, false)?;
                self.patch(jump);
            }
            Expr::Step(by, is_prefix, target, line) => {
                self.state().line = *line;
                self.load_target(target)?;
                self.emit(Op::ToNumber);
                if !is_prefix {
                    self.emit(Op::Duplicate);
                    match &**target {
                        Expr::Attribute(..) => {
                            self.emit(Op::RotateThree);
                        }
                        Expr::Index(..) => {
                            self.emit(Op::RotateFour);
                        }
                        _ => {}
                    }
                }
                self.constant(Value::Float(f64::from(*by)));
                self.emit(Op::Binary(Binary::Add));
                self.store_loaded(target)?;
                if !is_prefix {
                    self.emit(Op::Pop);
                }
            }
            Expr::Attribute(object, name, is_link, line) => {
                if matches!(**object, Expr::Super) {
                    let name = self.name(name);
                    self.emit(Op::LoadSuperMethod(name));
                    self.emit(Op::Pop);
                    return Ok(());
                }
                self.expr(object)?;
                if *is_link {
                    self.missing_link(Op::JumpIfNullish(0));
                }
                self.state().line = *line;
                let name = self.name(name);
                self.emit(Op::LoadAttribute(name));
            }
            Expr::Index(object, key, is_link, line) => {
                self.expr(object)?;
                if *is_link {
                    self.missing_link(Op::JumpIfNullish(0));
                }
                self.expr(key)?;
                self.state().line = *line;
                self.emit(Op::LoadIndex);
            }
            Expr::Slice(bounds) => {
                for bound in bounds.iter() {
                    match bound {
                        Some(bound) => self.expr(bound)?,
                        None => {
                            self.emit(Op::Null);
                        }
                    }
                }
                self.emit(Op::MakeSlice);
            }
            Expr::Call(callee, arguments, is_optional, line) => self.call(callee, arguments, *is_optional, *line)?,
            Expr::New(callee, arguments, line) => {
                self.expr(callee)?;
                let count = self.arguments(arguments)?;
                self.state().line = *line;
                self.emit(count.map_or(Op::NewSpread, Op::New));
            }
            Expr::Chain(inner) => {
                self.state().chains.push(Vec::new());
                self.expr(inner)?;
                let jumps = self.state().chains.pop().unwrap_or_default();
                self.patch_all(jumps);
            }
            Expr::Function(function) => {
                let is_named = self.flavor == Flavor::JavaScript && !function.is_arrow && !function.name.is_empty();
                if is_named {
                    self.state().scopes.push(Scope::default());
                    let slot = self.declare(&function.name, false);
                    self.emit(Op::Fresh(slot));
                }
                self.make_function(function, false, false)?;
                if is_named {
                    self.emit(Op::Duplicate);
                    self.store_name(&function.name, true);
                    self.state().scopes.pop();
                }
            }
            Expr::Class(class) => self.class(class)?,
            Expr::Gather { kind, element, value, clauses } => self.gather(*kind, element, value.as_deref(), clauses)?,
            Expr::Yield(value, is_delegating) => {
                if !self.state().code.is_generator {
                    return self.error("'yield' outside function");
                }
                match value {
                    Some(value) => self.expr(value)?,
                    None if self.flavor == Flavor::Python => {
                        self.emit(Op::Null);
                    }
                    None => {
                        self.emit(Op::Undefined);
                    }
                }
                if *is_delegating {
                    self.emit(Op::Iterate);
                    let top = self.here();
                    let end = self.emit(Op::NextOr(0));
                    self.emit(Op::Yield);
                    self.emit(Op::Pop);
                    self.emit(Op::Jump(top));
                    self.patch(end);
                    self.emit(Op::Null);
                } else {
                    self.emit(Op::Yield);
                }
            }
            Expr::Delete(target) => {
                match &**target {
                    Expr::Attribute(object, name, ..) => {
                        self.expr(object)?;
                        let name = self.name(name);
                        self.emit(Op::DeleteAttribute(name));
                    }
                    Expr::Index(object, key, ..) => {
                        self.expr(object)?;
                        self.expr(key)?;
                        self.emit(Op::DeleteIndex);
                    }
                    _ => return self.error("Delete of an unqualified identifier in strict mode."),
                }
            }
            Expr::Sequence(values) => {
                for (at, value) in values.iter().enumerate() {
                    if at > 0 {
                        self.emit(Op::Pop);
                    }
                    self.expr(value)?;
                }
            }
        }
        Ok(())
    }

    fn load_target(&mut self, target: &Expr) -> Result<()> {
        match target {
            Expr::Name(name) => self.load_name(name),
            Expr::Attribute(object, name, ..) => {
                self.expr(object)?;
                self.emit(Op::Duplicate);
                let name = self.name(name);
                self.emit(Op::LoadAttribute(name));
            }
            Expr::Index(object, key, ..) => {
                self.expr(object)?;
                self.expr(key)?;
                self.emit(Op::DuplicateTwo);
                self.emit(Op::LoadIndex);
            }
            _ => return self.error("illegal expression for augmented assignment"),
        }
        Ok(())
    }

    /// Stores into a target [`Self::load_target`] loaded, and keeps the value.
    fn store_loaded(&mut self, target: &Expr) -> Result<()> {
        match target {
            Expr::Attribute(_, name, ..) => {
                let name = self.name(name);
                self.emit(Op::StoreAttribute(name));
            }
            Expr::Index(..) => {
                self.emit(Op::StoreIndex);
            }
            target => {
                self.emit(Op::Duplicate);
                self.store(target, false)?;
            }
        }
        Ok(())
    }
}

fn logic_jump(logic: Logic) -> Op {
    match logic {
        Logic::And => Op::JumpIfFalseKeep(0),
        Logic::Or => Op::JumpIfTrueKeep(0),
        Logic::Default => Op::JumpIfPresentKeep(0),
    }
}

fn default_constructor(class: &ClassDef, is_derived: bool) -> FunctionDef {
    let given: Name = Rc::from("given");
    let mut constructor = FunctionDef {
        name: Rc::clone(&class.name),
        parameters: Vec::new(),
        body: Vec::new(),
        is_generator: false,
        is_arrow: false,
        decorators: Vec::new(),
        line: class.line,
    };
    if is_derived {
        constructor.parameters.push(Parameter { target: Expr::Name(Rc::clone(&given)), default: None, kind: ParameterKind::Rest });
        let call = Expr::Call(Box::new(Expr::Super), vec![Argument::Spread(Expr::Name(given))], false, class.line);
        constructor.body.push(Stmt { line: class.line, kind: StmtKind::Expr(call) });
    }
    constructor
}

/// The names a target assigns to.
fn target_names(target: &Expr, names: &mut Vec<Name>) {
    match target {
        Expr::Name(name) => names.push(Rc::clone(name)),
        Expr::Tuple(targets) | Expr::List(targets) => targets.iter().for_each(|target| target_names(target, names)),
        Expr::Spread(target) | Expr::Defaulted(target, _) => target_names(target, names),
        Expr::Map(items) => {
            for item in items {
                if let MapItem::Entry(_, target) | MapItem::Spread(target) = item {
                    target_names(target, names);
                }
            }
        }
        _ => {}
    }
}

/// The `var` names of a JavaScript function's body, its inner functions left out.
fn hoisted(body: &[Stmt], names: &mut Vec<Name>) {
    for statement in body {
        match &statement.kind {
            StmtKind::Declare(Declared::Var, targets) => targets.iter().for_each(|(target, _)| target_names(target, names)),
            StmtKind::If(_, then, otherwise) => {
                hoisted(then, names);
                hoisted(otherwise, names);
            }
            StmtKind::While { body, .. } | StmtKind::DoWhile { body, .. } | StmtKind::Block(body, _) => hoisted(body, names),
            StmtKind::For { start, body, .. } => {
                if let Some(start) = start {
                    hoisted(std::slice::from_ref(start), names);
                }
                hoisted(body, names);
            }
            StmtKind::Each { declared, target, body, .. } => {
                if *declared == Declared::Var {
                    target_names(target, names);
                }
                hoisted(body, names);
            }
            StmtKind::Switch(_, cases) => cases.iter().for_each(|(_, body)| hoisted(body, names)),
            StmtKind::Try { body, catches, finally, .. } => {
                hoisted(body, names);
                catches.iter().for_each(|clause| hoisted(&clause.body, names));
                hoisted(finally, names);
            }
            _ => {}
        }
    }
}

/// The names a Python function's body assigns to, and those it declares global or nonlocal.
fn assignments(body: &[Stmt], names: &mut Vec<Name>, globals: &mut Vec<Name>, nonlocals: &mut Vec<Name>) {
    for statement in body {
        match &statement.kind {
            StmtKind::Expr(value) | StmtKind::Return(Some(value)) | StmtKind::Throw(Some(value)) => walrus(value, names),
            StmtKind::Assign(targets, value) => {
                targets.iter().for_each(|target| target_names(target, names));
                walrus(value, names);
            }
            StmtKind::If(test, then, otherwise) => {
                walrus(test, names);
                assignments(then, names, globals, nonlocals);
                assignments(otherwise, names, globals, nonlocals);
            }
            StmtKind::While { test, body, otherwise, .. } => {
                walrus(test, names);
                assignments(body, names, globals, nonlocals);
                assignments(otherwise, names, globals, nonlocals);
            }
            StmtKind::Each { target, body, otherwise, .. } => {
                target_names(target, names);
                assignments(body, names, globals, nonlocals);
                assignments(otherwise, names, globals, nonlocals);
            }
            StmtKind::Try { body, catches, otherwise, finally } => {
                assignments(body, names, globals, nonlocals);
                for clause in catches {
                    if let Some(target) = &clause.target {
                        target_names(target, names);
                    }
                    assignments(&clause.body, names, globals, nonlocals);
                }
                assignments(otherwise, names, globals, nonlocals);
                assignments(finally, names, globals, nonlocals);
            }
            StmtKind::With { target, body, .. } => {
                if let Some(target) = target {
                    target_names(target, names);
                }
                assignments(body, names, globals, nonlocals);
            }
            StmtKind::Block(body, _) => assignments(body, names, globals, nonlocals),
            StmtKind::Function(function) => names.push(Rc::clone(&function.name)),
            StmtKind::Class(class) => names.push(Rc::clone(&class.name)),
            StmtKind::Global(listed) => globals.extend(listed.iter().cloned()),
            StmtKind::Nonlocal(listed) => nonlocals.extend(listed.iter().cloned()),
            StmtKind::Import { target, .. } => names.push(Rc::clone(target)),
            StmtKind::ImportFrom { names: listed, .. } => names.extend(listed.iter().map(|(_, target)| Rc::clone(target))),
            StmtKind::Delete(targets) => targets.iter().for_each(|target| target_names(target, names)),
            _ => {}
        }
    }
}

/// The names assigned inside an expression: `:=`, and `+=`, which the parser writes as one.
fn walrus(value: &Expr, names: &mut Vec<Name>) {
    match value {
        Expr::Assign(target, value) | Expr::Update(_, target, value, _) => {
            target_names(target, names);
            walrus(value, names);
        }
        Expr::Unary(_, value) | Expr::Attribute(value, ..) | Expr::Spread(value) => walrus(value, names),
        Expr::Binary(_, left, right, _) | Expr::Logic(_, left, right) | Expr::Index(left, right, ..) => {
            walrus(left, names);
            walrus(right, names);
        }
        Expr::Compare(left, rest, _) => {
            walrus(left, names);
            rest.iter().for_each(|(_, right)| walrus(right, names));
        }
        Expr::Choice(choice) => {
            walrus(&choice.0, names);
            walrus(&choice.1, names);
            walrus(&choice.2, names);
        }
        Expr::Call(callee, arguments, ..) => {
            walrus(callee, names);
            for argument in arguments {
                let (Argument::Value(value) | Argument::Named(_, value) | Argument::Spread(value) | Argument::SpreadNamed(value)) = argument;
                walrus(value, names);
            }
        }
        Expr::List(values) | Expr::Tuple(values) | Expr::Set(values) => values.iter().for_each(|value| walrus(value, names)),
        Expr::Gather { clauses, .. } => clauses.iter().flat_map(|clause| &clause.conditions).for_each(|value| walrus(value, names)),
        _ => {}
    }
}
