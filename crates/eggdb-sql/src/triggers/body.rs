use super::{TriggerAction, TriggerDefinition, TriggerTiming, errors};
use crate::ast::{Expr, ExprKind, Select, SelectItem, Statement};
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, TableCache};
use crate::lexer::{Token, tokenize_in};
use crate::name_resolution::Binding;
use crate::parser::{Parameters, Parser};
use crate::session::OutputColumn;
use crate::settings::Settings;
use crate::store::KeyValueWrite;
use crate::types::{Conversion, SqlType, Value, convert};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BodyStep {
    Statement(usize),
    Declare {
        names: Vec<String>,
        sql_type: SqlType,
        default: Option<usize>,
    },
    Assign(Vec<(StepTarget, usize)>),
    If {
        branches: Vec<ConditionalBranch>,
        otherwise: Vec<BodyStep>,
    },
    While {
        label: Option<String>,
        condition: usize,
        body: Vec<BodyStep>,
    },
    Loop {
        label: Option<String>,
        body: Vec<BodyStep>,
    },
    Repeat {
        label: Option<String>,
        body: Vec<BodyStep>,
        until: usize,
    },
    Case {
        operand: Option<usize>,
        branches: Vec<ConditionalBranch>,
        otherwise: Option<Vec<BodyStep>>,
    },
    Leave(String),
    Iterate(String),
    Signal(SignalStep),
    Block(Vec<BodyStep>),
    LabeledBlock {
        label: String,
        steps: Vec<BodyStep>,
    },
    DeclareHandler {
        exit: bool,
        conditions: Vec<HandlerCondition>,
        body: Box<BodyStep>,
    },
    DeclareCursor {
        name: String,
        query: usize,
    },
    Open(String),
    Fetch {
        cursor: String,
        targets: Vec<StepTarget>,
    },
    Close(String),
}

/// What a MySQL `DECLARE ... HANDLER FOR` catches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandlerCondition {
    SqlException,
    SqlWarning,
    NotFound,
    SqlState(String),
    ErrorCode(u16),
}

impl HandlerCondition {
    fn catches(&self, error: &SqlError) -> bool {
        let state = error.state();
        let code = state.code();
        match self {
            Self::SqlException => {
                !code.starts_with("00") && !code.starts_with("01") && !code.starts_with("02")
            }
            Self::SqlWarning => code.starts_with("01"),
            Self::NotFound => code.starts_with("02"),
            Self::SqlState(wanted) => code == wanted,
            Self::ErrorCode(wanted) => error.vendor_code() == Some(*wanted),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Handler {
    exit: bool,
    conditions: Vec<HandlerCondition>,
    body: BodyStep,
    depth: usize,
}

#[derive(Debug)]
struct Cursor {
    name: String,
    query: usize,
    rows: Option<std::vec::IntoIter<Vec<Value>>>,
}

fn cursor_error(code: u16, message: String) -> SqlError {
    SqlError::new(SqlState::MYSQL_GENERAL, message).with_vendor_code(code)
}

fn no_data() -> SqlError {
    SqlError::new(
        SqlState::from_text("02000").unwrap_or(SqlState::MYSQL_GENERAL),
        "No data - zero rows fetched, selected, or processed",
    )
    .with_vendor_code(1329)
}

/// Where control goes after a step: on to the next, or out of the labelled block or loop that
/// `LEAVE` names, or round again to the loop `ITERATE` names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Flow {
    Next,
    Leave(String),
    Iterate(String),
    ExitTo(usize),
}

fn named(label: Option<&String>, wanted: &str) -> bool {
    label.is_some_and(|label| label.eq_ignore_ascii_case(wanted))
}

fn no_such_label(kind: &str, label: &str) -> SqlError {
    SqlError::new(
        SqlState::MYSQL_SYNTAX_OR_ACCESS,
        format!("{kind} with no matching label: {label}"),
    )
    .with_vendor_code(1308)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConditionalBranch {
    pub(crate) condition: usize,
    pub(crate) steps: Vec<BodyStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepTarget {
    New(String),
    Old(String),
    Local(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SignalStep {
    pub(crate) state: String,
    pub(crate) message: Option<usize>,
    pub(crate) code: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
struct LocalVariable {
    name: String,
    sql_type: SqlType,
    value: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TriggerFrame {
    columns: Arc<Vec<OutputColumn>>,
    old: Option<Vec<Value>>,
    new: Option<Vec<Value>>,
    locals: Vec<LocalVariable>,
    dialect: Dialect,
}

fn constant(value: Value, sql_type: Option<SqlType>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Constant {
            sql_type: sql_type.or_else(|| value.sql_type()),
            value,
        },
        position,
    }
}

impl TriggerFrame {
    fn event(&self) -> &'static str {
        match (&self.old, &self.new) {
            (None, _) => "INSERT",
            (Some(_), Some(_)) => "UPDATE",
            (Some(_), None) => "DELETE",
        }
    }

    pub(crate) fn reference(
        &self,
        qualifier: &str,
        column: &str,
        position: usize,
    ) -> SqlResult<Expr> {
        let row = if qualifier == "new" {
            &self.new
        } else {
            &self.old
        };
        let Some(row) = row else {
            return Err(
                errors::missing_row(qualifier, column, self.dialect, self.event()).at(position),
            );
        };
        let Some(index) = self
            .columns
            .iter()
            .position(|known| known.name.eq_ignore_ascii_case(column))
        else {
            return Err(errors::missing_column(qualifier, column, self.dialect).at(position));
        };
        let value = row.get(index).cloned().unwrap_or(Value::Null);
        Ok(constant(value, self.columns[index].sql_type, position))
    }

    pub(crate) fn local(&self, name: &str, position: usize) -> Option<Expr> {
        self.locals
            .iter()
            .rev()
            .find(|local| local.name.eq_ignore_ascii_case(name))
            .map(|local| constant(local.value.clone(), Some(local.sql_type), position))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyEnd {
    Finished,
    Ignored,
}

fn truth(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Boolean(value) => *value,
        Value::SmallInt(value) => *value != 0,
        Value::Integer(value) => *value != 0,
        Value::BigInt(value) => *value != 0,
        other => other
            .to_text()
            .and_then(|text| text.trim().parse::<f64>().ok())
            .is_some_and(|number| number != 0.0),
    }
}

fn single_value_select(expr: Expr) -> Select {
    Select {
        distinct: false,
        items: vec![SelectItem::Expr { expr, alias: None }],
        from: None,
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: None,
        locking: None,
        grouping_sets: None,
        distinct_on: Vec::new(),
    }
}

pub(super) struct FiredTable<'f> {
    pub(super) name: &'f str,
    pub(super) columns: &'f Arc<Vec<OutputColumn>>,
    pub(super) updated: &'f [String],
}

pub(super) fn run_row_trigger(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    fired: &FiredTable<'_>,
    trigger: &TriggerDefinition,
    old: Option<&[Value]>,
    new: Option<&mut Vec<Value>>,
) -> SqlResult<BodyEnd> {
    let table = fired.name;
    let columns = fired.columns;
    if let TriggerAction::Batch(_) = &trigger.action {
        return Err(SqlError::not_supported("row-level Transact-SQL triggers"));
    }
    let _active = super::enter_active(table, trigger)?;
    let _dialect = crate::constraints::enter_with_dialect(trigger.dialect);
    crate::cancel::check()?;
    let settings = super::current_settings();
    if let TriggerAction::PlSql { .. } = &trigger.action {
        let row = super::functions::FiredRow {
            table,
            trigger,
            columns: columns.as_slice(),
            old,
        };
        return super::oracle::run_row_trigger(writer, tables, &settings, row, fired.updated, new);
    }
    let frame = TriggerFrame {
        columns: Arc::clone(columns),
        old: old.map(<[Value]>::to_vec),
        new: new.as_deref().cloned(),
        locals: Vec::new(),
        dialect: trigger.dialect,
    };
    let mut run = Run {
        writer,
        tables,
        settings: &settings,
        dialect: trigger.dialect,
        timing: trigger.timing,
        frame,
        handlers: Vec::new(),
        cursors: Vec::new(),
        depth: 0,
    };
    let text = match &trigger.action {
        TriggerAction::Statements(text) => text,
        _ => {
            if !run.condition_holds(trigger.condition.as_deref())? {
                return Ok(BodyEnd::Finished);
            }
            let fired = super::functions::FiredRow {
                table,
                trigger,
                columns: columns.as_slice(),
                old,
            };
            return super::functions::run_row_function(
                &mut *run.writer,
                &mut *run.tables,
                &settings,
                fired,
                new,
            );
        }
    };
    match run.whole(trigger.condition.as_deref(), text) {
        Ok(()) => {}
        Err(error) if errors::is_ignored_row(&error) => return Ok(BodyEnd::Ignored),
        Err(error) => return Err(error),
    }
    if let Some(new) = new
        && let Some(changed) = run.frame.new.take()
    {
        *new = changed;
    }
    Ok(BodyEnd::Finished)
}

struct Run<'r> {
    writer: &'r mut dyn KeyValueWrite,
    tables: &'r mut TableCache,
    settings: &'r Settings,
    dialect: Dialect,
    timing: TriggerTiming,
    frame: TriggerFrame,
    handlers: Vec<Handler>,
    cursors: Vec<Cursor>,
    depth: usize,
}

pub(super) fn condition_holds(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    trigger: &TriggerDefinition,
    columns: &Arc<Vec<OutputColumn>>,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
) -> SqlResult<bool> {
    let mut run = Run {
        writer,
        tables,
        settings,
        dialect: trigger.dialect,
        timing: trigger.timing,
        frame: TriggerFrame {
            columns: Arc::clone(columns),
            old: old.map(<[Value]>::to_vec),
            new: new.map(<[Value]>::to_vec),
            locals: Vec::new(),
            dialect: trigger.dialect,
        },
        handlers: Vec::new(),
        cursors: Vec::new(),
        depth: 0,
    };
    run.condition_holds(trigger.condition.as_deref())
}

impl Run<'_> {
    fn condition_holds(&mut self, condition: Option<&str>) -> SqlResult<bool> {
        let Some(condition) = condition else {
            return Ok(true);
        };
        let tokens = tokenize_in(condition, self.dialect)?;
        let value = self.value(condition, &tokens, 0)?;
        Ok(truth(&value))
    }

    fn whole(&mut self, condition: Option<&str>, text: &str) -> SqlResult<()> {
        if !self.condition_holds(condition)? {
            return Ok(());
        }
        let tokens = tokenize_in(text, self.dialect)?;
        let steps = Parser::new(text, &tokens)
            .with_context(Parameters::Absent, self.settings)
            .in_dialect(self.dialect)
            .trigger_body()?;
        match self.block(text, &tokens, &steps)? {
            Flow::Next | Flow::ExitTo(_) => Ok(()),
            Flow::Leave(label) => Err(no_such_label("LEAVE", &label)),
            Flow::Iterate(label) => Err(no_such_label("ITERATE", &label)),
        }
    }

    fn steps(&mut self, text: &str, tokens: &[Token<'_>], steps: &[BodyStep]) -> SqlResult<Flow> {
        for step in steps {
            let flow = match self.step(text, tokens, step) {
                Ok(flow) => flow,
                Err(error) => self.handled(text, tokens, error)?,
            };
            if flow != Flow::Next {
                return Ok(flow);
            }
        }
        Ok(Flow::Next)
    }

    fn handled(&mut self, text: &str, tokens: &[Token<'_>], error: SqlError) -> SqlResult<Flow> {
        if errors::is_ignored_row(&error) || error.state() == SqlState::QUERY_CANCELED {
            return Err(error);
        }
        let Some(handler) = self
            .handlers
            .iter()
            .rev()
            .find(|handler| {
                handler
                    .conditions
                    .iter()
                    .any(|condition| condition.catches(&error))
            })
            .cloned()
        else {
            return Err(error);
        };
        let outer: Vec<Handler> = self
            .handlers
            .iter()
            .filter(|known| known.depth < handler.depth)
            .cloned()
            .collect();
        let saved = std::mem::replace(&mut self.handlers, outer);
        let outcome = self.step(text, tokens, &handler.body);
        self.handlers = saved;
        let flow = outcome?;
        if handler.exit {
            return Ok(Flow::ExitTo(handler.depth));
        }
        Ok(flow)
    }

    fn cursor_index(&self, name: &str) -> SqlResult<usize> {
        self.cursors
            .iter()
            .rposition(|cursor| cursor.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| cursor_error(1324, format!("Undefined CURSOR: {name}")))
    }

    fn open_cursor(&mut self, text: &str, tokens: &[Token<'_>], name: &str) -> SqlResult<()> {
        let index = self.cursor_index(name)?;
        if self.cursors[index].rows.is_some() {
            return Err(cursor_error(1325, "Cursor is already open".to_owned()));
        }
        let statement = Parser::new(text, tokens)
            .with_context(Parameters::Absent, self.settings)
            .in_dialect(self.dialect)
            .with_trigger_frame(&self.frame)
            .resuming_at((self.cursors[index].query, 0))
            .statement()?;
        let binding = Binding {
            settings: self.settings,
            walk_expressions: true,
            target_privilege: None,
        };
        let rows = match statement {
            Statement::Select(mut select) => {
                binding.select(&*self.writer, self.tables, &mut select)?;
                execute::select(&*self.writer, self.tables, &select, false)?.rows
            }
            Statement::Query(mut query) => {
                binding.query(&*self.writer, self.tables, &mut query)?;
                execute::query(&*self.writer, self.tables, &query, false)?.rows
            }
            _ => {
                return Err(errors::not_in_trigger(
                    "a cursor that is not a SELECT",
                    self.dialect,
                ));
            }
        };
        self.cursors[index].rows = Some(rows.into_iter());
        Ok(())
    }

    fn fetch_cursor(&mut self, name: &str, targets: &[StepTarget]) -> SqlResult<()> {
        let index = self.cursor_index(name)?;
        let Some(rows) = self.cursors[index].rows.as_mut() else {
            return Err(cursor_error(1326, "Cursor is not open".to_owned()));
        };
        let Some(row) = rows.next() else {
            return Err(no_data());
        };
        if row.len() != targets.len() {
            return Err(cursor_error(
                1328,
                "Incorrect number of FETCH variables".to_owned(),
            ));
        }
        for (target, value) in targets.iter().zip(row) {
            self.assign(target, value)?;
        }
        Ok(())
    }

    fn equal(
        &mut self,
        text: &str,
        tokens: &[Token<'_>],
        left: usize,
        right: usize,
    ) -> SqlResult<bool> {
        let parse = |at: usize, frame: &TriggerFrame| {
            Parser::new(text, tokens)
                .with_context(Parameters::Absent, self.settings)
                .in_dialect(self.dialect)
                .with_trigger_frame(frame)
                .resuming_at((at, 0))
                .expression()
        };
        let left = parse(left, &self.frame)?;
        let right = parse(right, &self.frame)?;
        let position = left.position;
        let compared = Expr {
            kind: ExprKind::Binary(
                crate::ast::BinaryOperator::Equal,
                Box::new(left),
                Box::new(right),
            ),
            position,
        };
        Ok(truth(&self.evaluated(compared)?))
    }

    fn looped(
        &mut self,
        text: &str,
        tokens: &[Token<'_>],
        label: Option<&String>,
        body: &[BodyStep],
    ) -> SqlResult<Option<Flow>> {
        crate::cancel::check()?;
        Ok(match self.block(text, tokens, body)? {
            Flow::Next => None,
            Flow::Iterate(wanted) if named(label, &wanted) => None,
            Flow::Leave(wanted) if named(label, &wanted) => Some(Flow::Next),
            other => Some(other),
        })
    }

    fn step(&mut self, text: &str, tokens: &[Token<'_>], step: &BodyStep) -> SqlResult<Flow> {
        match step {
            BodyStep::Statement(at) => self.statement(text, tokens, *at).map(|()| Flow::Next),
            BodyStep::Declare {
                names,
                sql_type,
                default,
            } => {
                let value = match default {
                    Some(at) => convert(
                        self.value(text, tokens, *at)?,
                        *sql_type,
                        Conversion::Assignment,
                    )?,
                    None => Value::Null,
                };
                for name in names {
                    self.frame.locals.push(LocalVariable {
                        name: name.clone(),
                        sql_type: *sql_type,
                        value: value.clone(),
                    });
                }
                Ok(Flow::Next)
            }
            BodyStep::Assign(targets) => {
                for (target, at) in targets {
                    let value = self.value(text, tokens, *at)?;
                    self.assign(target, value)?;
                }
                Ok(Flow::Next)
            }
            BodyStep::If {
                branches,
                otherwise,
            } => {
                for branch in branches {
                    if truth(&self.value(text, tokens, branch.condition)?) {
                        return self.block(text, tokens, &branch.steps);
                    }
                }
                self.block(text, tokens, otherwise)
            }
            BodyStep::While {
                label,
                condition,
                body,
            } => {
                while truth(&self.value(text, tokens, *condition)?) {
                    if let Some(flow) = self.looped(text, tokens, label.as_ref(), body)? {
                        return Ok(flow);
                    }
                }
                Ok(Flow::Next)
            }
            BodyStep::Loop { label, body } => loop {
                if let Some(flow) = self.looped(text, tokens, label.as_ref(), body)? {
                    return Ok(flow);
                }
            },
            BodyStep::Repeat { label, body, until } => loop {
                if let Some(flow) = self.looped(text, tokens, label.as_ref(), body)? {
                    return Ok(flow);
                }
                if truth(&self.value(text, tokens, *until)?) {
                    return Ok(Flow::Next);
                }
            },
            BodyStep::Case {
                operand,
                branches,
                otherwise,
            } => {
                for branch in branches {
                    let hit = match operand {
                        Some(operand) => self.equal(text, tokens, *operand, branch.condition)?,
                        None => truth(&self.value(text, tokens, branch.condition)?),
                    };
                    if hit {
                        return self.block(text, tokens, &branch.steps);
                    }
                }
                match otherwise {
                    Some(steps) => self.block(text, tokens, steps),
                    None => Err(SqlError::new(
                        SqlState::from_text("20000").unwrap_or(SqlState::MYSQL_GENERAL),
                        "Case not found for CASE statement",
                    )
                    .with_vendor_code(1339)),
                }
            }
            BodyStep::Leave(label) => Ok(Flow::Leave(label.clone())),
            BodyStep::Iterate(label) => Ok(Flow::Iterate(label.clone())),
            BodyStep::Signal(signal) => self.signal(text, tokens, signal).map(|()| Flow::Next),
            BodyStep::Block(steps) => self.block(text, tokens, steps),
            BodyStep::LabeledBlock { label, steps } => {
                Ok(match self.block(text, tokens, steps)? {
                    Flow::Leave(wanted) if label.eq_ignore_ascii_case(&wanted) => Flow::Next,
                    other => other,
                })
            }
            BodyStep::DeclareHandler {
                exit,
                conditions,
                body,
            } => {
                self.handlers.push(Handler {
                    exit: *exit,
                    conditions: conditions.clone(),
                    body: (**body).clone(),
                    depth: self.depth,
                });
                Ok(Flow::Next)
            }
            BodyStep::DeclareCursor { name, query } => {
                self.cursors.push(Cursor {
                    name: name.clone(),
                    query: *query,
                    rows: None,
                });
                Ok(Flow::Next)
            }
            BodyStep::Open(name) => self.open_cursor(text, tokens, name).map(|()| Flow::Next),
            BodyStep::Fetch { cursor, targets } => {
                self.fetch_cursor(cursor, targets).map(|()| Flow::Next)
            }
            BodyStep::Close(name) => {
                let index = self.cursor_index(name)?;
                if self.cursors[index].rows.take().is_none() {
                    return Err(cursor_error(1326, "Cursor is not open".to_owned()));
                }
                Ok(Flow::Next)
            }
        }
    }

    fn block(&mut self, text: &str, tokens: &[Token<'_>], steps: &[BodyStep]) -> SqlResult<Flow> {
        let declared = self.frame.locals.len();
        let handlers = self.handlers.len();
        let cursors = self.cursors.len();
        self.depth += 1;
        let depth = self.depth;
        let outcome = self.steps(text, tokens, steps);
        self.depth -= 1;
        self.frame.locals.truncate(declared);
        self.handlers.truncate(handlers);
        self.cursors.truncate(cursors);
        match outcome {
            Ok(Flow::ExitTo(target)) if target == depth => Ok(Flow::Next),
            other => other,
        }
    }

    fn signal(&mut self, text: &str, tokens: &[Token<'_>], signal: &SignalStep) -> SqlResult<()> {
        if signal.state.starts_with("00") {
            return Err(errors::bad_signal_state(&signal.state));
        }
        if signal.state.starts_with("01") {
            return Ok(());
        }
        let state = SqlState::from_text(&signal.state)
            .ok_or_else(|| errors::bad_signal_state(&signal.state))?;
        let message = match signal.message {
            Some(at) => self.value(text, tokens, at)?.to_text(),
            None => None,
        };
        Err(errors::signal(state, message, signal.code))
    }

    fn assign(&mut self, target: &StepTarget, value: Value) -> SqlResult<()> {
        match target {
            StepTarget::Old(_) => Err(errors::old_row_read_only(self.frame.event())),
            StepTarget::New(_) if self.timing != TriggerTiming::Before => {
                Err(errors::new_row_after())
            }
            StepTarget::New(column) => {
                let event = self.frame.event();
                let dialect = self.dialect;
                let Some(index) = self
                    .frame
                    .columns
                    .iter()
                    .position(|known| known.name.eq_ignore_ascii_case(column))
                else {
                    return Err(errors::missing_column("new", column, dialect));
                };
                let sql_type = self.frame.columns[index].sql_type;
                let Some(row) = self.frame.new.as_mut() else {
                    return Err(errors::missing_row("new", column, dialect, event));
                };
                let value = match sql_type {
                    Some(sql_type) => convert(value, sql_type, Conversion::Assignment)?,
                    None => value,
                };
                if let Some(slot) = row.get_mut(index) {
                    *slot = value;
                }
                Ok(())
            }
            StepTarget::Local(name) => {
                let Some(local) = self
                    .frame
                    .locals
                    .iter_mut()
                    .rev()
                    .find(|local| local.name.eq_ignore_ascii_case(name))
                else {
                    return Err(SqlError::new(
                        SqlState::MYSQL_GENERAL,
                        format!("Unknown system variable '{name}'"),
                    )
                    .with_vendor_code(1193));
                };
                local.value = convert(value, local.sql_type, Conversion::Assignment)?;
                Ok(())
            }
        }
    }

    fn value(&mut self, text: &str, tokens: &[Token<'_>], at: usize) -> SqlResult<Value> {
        let expr = Parser::new(text, tokens)
            .with_context(Parameters::Absent, self.settings)
            .in_dialect(self.dialect)
            .with_trigger_frame(&self.frame)
            .resuming_at((at, 0))
            .expression()?;
        self.evaluated(expr)
    }

    fn evaluated(&mut self, expr: Expr) -> SqlResult<Value> {
        let mut select = single_value_select(expr);
        let binding = Binding {
            settings: self.settings,
            walk_expressions: true,
            target_privilege: None,
        };
        binding.select(&*self.writer, self.tables, &mut select)?;
        let result = execute::select(&*self.writer, self.tables, &select, false)?;
        Ok(result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
            .unwrap_or(Value::Null))
    }

    fn statement(&mut self, text: &str, tokens: &[Token<'_>], at: usize) -> SqlResult<()> {
        crate::cancel::check()?;
        let statement = Parser::new(text, tokens)
            .with_context(Parameters::Absent, self.settings)
            .in_dialect(self.dialect)
            .with_trigger_frame(&self.frame)
            .resuming_at((at, 0))
            .statement()?;
        run_statement(
            self.writer,
            self.tables,
            self.settings,
            statement,
            self.dialect,
        )
    }
}

fn run_statement(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    statement: Statement,
    dialect: Dialect,
) -> SqlResult<()> {
    crate::roles::check_statement(&*writer, settings, &statement)?;
    let binding = Binding {
        settings,
        walk_expressions: true,
        target_privilege: Some(crate::roles::target_privilege(&statement)),
    };
    match statement {
        Statement::Insert(mut insert) => {
            binding.insert(&*writer, tables, &mut insert)?;
            execute::insert(writer, tables, &insert).map(drop)
        }
        Statement::Update(mut update) => {
            binding.update(&*writer, tables, &mut update)?;
            execute::update(writer, tables, &update).map(drop)
        }
        Statement::Delete(mut delete) => {
            binding.delete(&*writer, tables, &mut delete)?;
            execute::delete(writer, tables, &delete).map(drop)
        }
        Statement::Select(mut select) => {
            binding.select(&*writer, tables, &mut select)?;
            execute::select(&*writer, tables, &select, false).map(drop)
        }
        Statement::Query(mut query) => {
            binding.query(&*writer, tables, &mut query)?;
            execute::query(&*writer, tables, &query, false).map(drop)
        }
        Statement::With(with) => {
            crate::with_statement::run(writer, tables, &with, &binding).map(drop)
        }
        _ => Err(errors::not_in_trigger("this statement", dialect)),
    }
}
