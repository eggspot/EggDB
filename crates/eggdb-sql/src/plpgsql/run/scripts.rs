use super::{
    FrameVariable, Returned, RoutineFrame, RoutineWriter, Run, Shape, Slot, TriggerCall, column_names, enter_routine,
    parsed_changing_settings, processed_rows, record_of, with_context_line,
};
use crate::deferred_checks::{self, StatementMark};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{Relation, TableCache};
use crate::plpgsql::{RaiseLevel, condition_name, condition_states, push_notice};
use crate::records::{self, RECORD_OID};
use crate::routine_settings::{self, SettingsMark};
use crate::routines::{ReturnType, RoutineDefinition, RoutineKind, RoutineLanguage, RoutineReturns};
use crate::script_routines::{
    ScriptLanguage, StateKey, check_names, data_of, failure, limits_for, natural, record_of as row_of_record, row_data,
    row_of, value_of,
};
use crate::settings::Settings;
use crate::store::KeyValueWrite;
use crate::types::{SqlType, Value};
use eggdb_scripts::{Argument, Data, Host, HostError, Invocation, Outcome, QueryAnswer, QueryRequest, Severity};
use std::sync::Arc;

const TEXT_OID: u32 = 25;
const FRACTION_BITS: u32 = 53;

/// Runs `DO LANGUAGE plpython3u` and the like.
pub(crate) fn run_script_inline(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    language: ScriptLanguage,
    code: &str,
) -> SqlResult<()> {
    let _depth = enter_routine()?;
    let definition = RoutineDefinition { language: RoutineLanguage::Script(language), ..super::inline_definition(code) };
    let label = format!("{} anonymous code block", language.label());
    let mut run = Run::over(RoutineWriter::Atomic(writer), tables, settings, &definition, label);
    run.script_body(language, None).map(drop)
}

/// What a function's result has to be.
enum Wanted {
    Nothing,
    One(Option<String>, SqlType),
    Row(Vec<(String, SqlType)>, u32),
    AnyRow,
}

fn is_a_row(sql_type: SqlType) -> bool {
    matches!(sql_type, SqlType::Json | SqlType::Jsonb | SqlType::Defined(_) | SqlType::Dynamic(_))
}

impl Run<'_> {
    pub(super) fn script_body(&mut self, language: ScriptLanguage, trigger: Option<TriggerCall>) -> SqlResult<Returned> {
        let definition = self.definition;
        let wanted = self.wanted()?;
        let columns = match &trigger {
            Some(trigger) => self.trigger_columns(trigger)?,
            None => Vec::new(),
        };
        let inputs = definition.parameters.iter().filter(|parameter| parameter.mode.is_input());
        let arguments = inputs
            .zip(&self.frame.variables)
            .map(|(parameter, variable)| Argument { name: parameter.name.clone(), value: data_of(&variable.value, language) })
            .collect();
        let fired = match &trigger {
            Some(trigger) => Some(trigger_data(trigger, &columns, language)),
            None if crate::plpgsql::is_event_trigger_function(definition) => {
                let (event, tag) = crate::event_triggers::current_event().unwrap_or_default();
                Some(Data::Map(vec![("event".to_owned(), Data::Text(event)), ("tag".to_owned(), Data::Text(tag))]))
            }
            None => None,
        };
        let invocation = Invocation {
            source: &definition.body,
            arguments,
            trigger: fired,
            returns_set: definition.returns.is_set(),
            returns_row: matches!(wanted, Wanted::Row(..) | Wanted::AnyRow),
        };
        let session = Arc::clone(&self.settings.transaction);
        let key = StateKey::of(language, &self.settings, definition);
        let mut shared = session.scripts().shared(&key);
        let limits = limits_for(&self.settings);
        let mut host = ScriptHost { run: self, language, marks: Vec::new() };
        let ran = eggdb_scripts::run(language.language(), &invocation, &mut shared, limits, &mut host);
        host.release_marks();
        let outcome = ran.map_err(|error| {
            let line = if error.line > 0 { format!(" line {}", error.line) } else { String::new() };
            with_context_line(failure(error), &format!("{}{line}", self.label))
        })?;
        session.scripts().keep(key, shared);
        let returned = match trigger {
            Some(trigger) => changed_row(trigger, outcome, &columns, language).map(Returned::Value),
            None if crate::plpgsql::is_event_trigger_function(definition) => Ok(Returned::Value(Value::Null)),
            None => returned(outcome, &wanted, definition, language),
        };
        returned.map_err(|error| with_context_line(error.without_position(), &self.label))
    }

    fn wanted(&mut self) -> SqlResult<Wanted> {
        let definition = self.definition;
        if definition.kind == RoutineKind::Procedure {
            return Ok(match self.output_columns.is_empty() {
                true => Wanted::Nothing,
                false => Wanted::Row(self.output_columns.clone(), RECORD_OID),
            });
        }
        match &definition.returns {
            RoutineReturns::One(ReturnType::Void | ReturnType::Trigger | ReturnType::EventTrigger) | RoutineReturns::Nothing => {
                return Ok(Wanted::Nothing);
            }
            RoutineReturns::One(ReturnType::Relation(name)) | RoutineReturns::Set(ReturnType::Relation(name)) => {
                return Ok(Wanted::Row(self.columns_of(name)?, RECORD_OID));
            }
            RoutineReturns::One(ReturnType::Type(sql_type @ SqlType::Defined(_)))
            | RoutineReturns::Set(ReturnType::Type(sql_type @ SqlType::Defined(_))) => {
                return Ok(Wanted::One(None, *sql_type));
            }
            _ => {}
        }
        Ok(match self.shape() {
            Shape::Scalar(sql_type) => {
                let name = match &definition.returns {
                    RoutineReturns::Table(columns) => columns.first().map(|(name, _)| name.clone()),
                    _ => self.output_columns.first().map(|(name, _)| name.clone()),
                };
                Wanted::One(name, sql_type.unwrap_or(SqlType::Text))
            }
            Shape::Columns(columns) => Wanted::Row(columns, RECORD_OID),
            Shape::Record => Wanted::AnyRow,
        })
    }

    fn columns_of(&mut self, internal: &str) -> SqlResult<Vec<(String, SqlType)>> {
        Ok(match self.tables.relation(self.writer.read(), internal)? {
            Some(Relation::Table(table)) => {
                table.columns.iter().map(|column| (column.name.clone(), column.sql_type)).collect()
            }
            Some(Relation::View(view)) => {
                let columns = view.columns.iter();
                columns.map(|column| (column.name.clone(), column.sql_type.unwrap_or(SqlType::Text))).collect()
            }
            None => Vec::new(),
        })
    }

    fn trigger_columns(&mut self, trigger: &TriggerCall) -> SqlResult<Vec<(String, SqlType)>> {
        self.columns_of(&crate::schemas::qualified(&trigger.table_schema, &trigger.table_name))
    }
}

fn trigger_data(trigger: &TriggerCall, columns: &[(String, SqlType)], language: ScriptLanguage) -> Data {
    let row = |value: &Option<Value>| match value.as_ref().and_then(record_of) {
        Some(record) => row_data(record, language),
        None => Data::Null,
    };
    let texts = |texts: Vec<String>| Data::List(texts.into_iter().map(Data::Text).collect());
    let arguments = match trigger.arguments.as_slice() {
        [] if language == ScriptLanguage::PlPython3u => Data::Null,
        arguments => texts(arguments.to_vec()),
    };
    let entries = [
        ("name", Data::Text(trigger.name.clone())),
        ("relid", Data::Integer(i64::from(trigger.relation_oid))),
        ("table_name", Data::Text(trigger.table_name.clone())),
        ("table_schema", Data::Text(trigger.table_schema.clone())),
        ("event", Data::Text(trigger.operation.to_owned())),
        ("when", Data::Text(trigger.when.to_owned())),
        ("level", Data::Text(trigger.level.to_owned())),
        ("new", row(&trigger.new)),
        ("old", row(&trigger.old)),
        ("args", arguments),
        ("columns", texts(columns.iter().map(|(name, _)| name.clone()).collect())),
    ];
    Data::Map(entries.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

/// The row a trigger function's call leaves: the one it changed, or the one it was given.
fn changed_row(
    trigger: TriggerCall,
    outcome: Outcome,
    columns: &[(String, SqlType)],
    language: ScriptLanguage,
) -> SqlResult<Value> {
    if outcome.skips_row {
        return Ok(Value::Null);
    }
    let (Some(new), Some(changed)) = (&trigger.new, outcome.new_row) else {
        return Ok(trigger.new.or(trigger.old).unwrap_or(Value::Null));
    };
    let Some(record) = record_of(new) else {
        return Ok(new.clone());
    };
    let names = records::field_names(record);
    let type_of = |name: &str| columns.iter().find(|(known, _)| known == name).map(|(_, sql_type)| *sql_type);
    let typed = |data: Data, name: &str| match type_of(name) {
        Some(sql_type) => value_of(data, sql_type, language),
        None => natural(data, language),
    };
    let entries = match changed {
        Data::Map(entries) => entries,
        Data::List(items) if items.len() == names.len() => names.iter().cloned().zip(items).collect(),
        _ => {
            return Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("the {} trigger function did not return a row of its table", language.label()),
            ));
        }
    };
    check_names(&entries, names.iter().map(String::as_str), language)?;
    let mut fields = Vec::with_capacity(names.len());
    for (name, field) in names.iter().zip(&record.fields) {
        fields.push(match entries.iter().rev().find(|(given, _)| given == name) {
            Some((_, data)) if *data == data_of(field, language) => field.clone(),
            Some((_, data)) => typed(data.clone(), name)?,
            None if language.keeps_unnamed_columns() => field.clone(),
            None => Value::Null,
        });
    }
    Ok(records::record_value(RECORD_OID, fields, names))
}

fn returned(
    outcome: Outcome,
    wanted: &Wanted,
    definition: &RoutineDefinition,
    language: ScriptLanguage,
) -> SqlResult<Returned> {
    let element = |data: Data| match (wanted, data) {
        (Wanted::Nothing, _) => Ok(Value::Null),
        (Wanted::One(Some(name), sql_type), Data::Map(entries))
            if !is_a_row(*sql_type) && entries.len() == 1 && entries[0].0 == *name =>
        {
            let data = entries.into_iter().next().map(|(_, data)| data).unwrap_or_default();
            value_of(data, *sql_type, language)
        }
        (Wanted::One(_, sql_type), data) => value_of(data, *sql_type, language),
        (Wanted::Row(columns, type_oid), data) => {
            let data = match (columns.as_slice(), data) {
                ([(_, SqlType::Array(_))], data @ Data::List(_)) if definition.kind == RoutineKind::Procedure => {
                    Data::List(vec![data])
                }
                ([_], data @ (Data::Text(_) | Data::Null)) if definition.kind == RoutineKind::Procedure => {
                    Data::List(vec![data])
                }
                (columns, Data::Null) if definition.kind == RoutineKind::Procedure => {
                    Data::List(vec![Data::Null; columns.len()])
                }
                (_, data) => data,
            };
            row_of(data, columns, *type_oid, language)
        }
        (Wanted::AnyRow, data) => row_of_record(data, language),
    };
    if definition.returns.is_set() {
        return outcome.rows.into_iter().map(element).collect::<SqlResult<_>>().map(Returned::Set);
    }
    if definition.returns == RoutineReturns::One(ReturnType::Void) {
        return Ok(Returned::Value(Value::Text(String::new())));
    }
    element(outcome.value).map(Returned::Value)
}

struct Mark {
    undo: usize,
    settings: SettingsMark,
    deferred: Option<StatementMark>,
}

/// The database a script reaches: its session's, inside the statement that called it.
struct ScriptHost<'h, 'r> {
    run: &'h mut Run<'r>,
    language: ScriptLanguage,
    marks: Vec<Mark>,
}

fn host_error(error: SqlError) -> HostError {
    let state = error.state();
    HostError {
        sqlstate: state.code().to_owned(),
        message: error.message().to_owned(),
        detail: error.detail().map(str::to_owned),
        hint: error.hint().map(str::to_owned),
        is_final: matches!(state, SqlState::QUERY_CANCELED | SqlState::ADMIN_SHUTDOWN),
    }
}

fn highest_parameter(sql: &str) -> usize {
    let mut highest = 0;
    for part in sql.split('$').skip(1) {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        highest = highest.max(part[..digits].parse().unwrap_or(0));
    }
    highest.min(usize::from(u16::MAX))
}

impl ScriptHost<'_, '_> {
    fn begin(&mut self) {
        let undo = self.run.undo.begin();
        self.marks.push(Mark { undo, settings: routine_settings::mark(), deferred: deferred_checks::statement_mark() });
    }

    fn end(&mut self, keeps: bool) -> SqlResult<()> {
        let Some(mark) = self.marks.pop() else {
            return Err(SqlError::new(SqlState::NO_ACTIVE_SQL_TRANSACTION, "there is no subtransaction to end"));
        };
        if keeps {
            self.run.undo.release();
            routine_settings::release(mark.settings);
            return Ok(());
        }
        routine_settings::undo_since(mark.settings);
        self.run.undo.roll_back(self.run.writer.get(), mark.undo)?;
        deferred_checks::rewind_statement(mark.deferred);
        Ok(())
    }

    fn release_marks(&mut self) {
        while let Some(mark) = self.marks.pop() {
            self.run.undo.release();
            routine_settings::release(mark.settings);
        }
    }

    fn variable(&self, at: usize, argument: &Data, type_name: Option<&String>) -> SqlResult<FrameVariable> {
        let name = format!("${}", at + 1);
        let Some(type_name) = type_name else {
            let mut variable = FrameVariable::new(name, Slot::Untyped, natural(argument.clone(), self.language)?);
            variable.is_literal = matches!(argument, Data::Text(_));
            return Ok(variable);
        };
        let Some(sql_type) = crate::pg_objects::type_named(type_name) else {
            return Err(SqlError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{type_name}\" does not exist")));
        };
        Ok(FrameVariable::new(name, Slot::Typed(sql_type), value_of(argument.clone(), sql_type, self.language)?))
    }

    fn answer(&mut self, request: &QueryRequest<'_>) -> SqlResult<QueryAnswer> {
        let mut frame = RoutineFrame::default();
        for (at, argument) in request.arguments.iter().enumerate() {
            frame.variables.push(self.variable(at, argument, request.types.get(at))?);
            frame.positional.push(at);
        }
        self.run.sync_settings();
        let dialect = self.run.dialect();
        let (statement, changes) =
            parsed_changing_settings(self.run.writer.read(), request.sql, &self.run.settings, &frame, dialect)?;
        let mut result = self.run.execute_changing_settings(statement, changes)?;
        if let Some(limit) = request.limit {
            result.rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        let names = result.columns.is_some().then(|| column_names(&result));
        let types = result.columns.iter().flatten();
        let language = self.language;
        Ok(QueryAnswer {
            command: result.tag.trim_end_matches(|letter: char| letter.is_ascii_digit() || letter == ' ').to_owned(),
            processed: processed_rows(&result),
            columns: names,
            column_types: types.map(|column| column.sql_type.map_or(TEXT_OID, crate::pg_catalog::type_oid)).collect(),
            rows: result.rows.iter().map(|row| row.iter().map(|value| data_of(value, language)).collect()).collect(),
        })
    }
}

impl Host for ScriptHost<'_, '_> {
    fn query(&mut self, request: &QueryRequest<'_>) -> Result<QueryAnswer, HostError> {
        self.begin();
        let answered = self.answer(request);
        let ended = self.end(answered.is_ok());
        let answered = answered.map_err(host_error)?;
        ended.map_err(host_error)?;
        Ok(answered)
    }

    fn check_query(&mut self, sql: &str) -> Result<(), HostError> {
        let mut frame = RoutineFrame::default();
        for at in 0..highest_parameter(sql) {
            frame.variables.push(FrameVariable::new(format!("${}", at + 1), Slot::Untyped, Value::Null));
            frame.positional.push(at);
        }
        self.run.sync_settings();
        let dialect = self.run.dialect();
        parsed_changing_settings(self.run.writer.read(), sql, &self.run.settings, &frame, dialect)
            .map(drop)
            .map_err(host_error)
    }

    fn report(&mut self, severity: Severity, error: &HostError) {
        let level = match severity {
            Severity::Debug => RaiseLevel::Debug,
            Severity::Log => RaiseLevel::Log,
            Severity::Info => RaiseLevel::Info,
            Severity::Notice => RaiseLevel::Notice,
            Severity::Warning => RaiseLevel::Warning,
        };
        let mut message = error.message.clone();
        for (label, more) in [("DETAIL", &error.detail), ("HINT", &error.hint)] {
            if let Some(more) = more {
                message.push_str(&format!("\n{label}:  {more}"));
            }
        }
        push_notice(level, &message, &self.run.settings);
    }

    fn begin_subtransaction(&mut self) -> Result<(), HostError> {
        self.begin();
        Ok(())
    }

    fn end_subtransaction(&mut self, keeps: bool) -> Result<(), HostError> {
        self.end(keeps).map_err(host_error)
    }

    fn call_function(&mut self, name: &str, arguments: &[Data]) -> Result<Data, HostError> {
        let name = name.split('(').next().unwrap_or(name).trim();
        let parameters: Vec<String> = (1..=arguments.len()).map(|number| format!("${number}")).collect();
        let sql = format!("SELECT {name}({})", parameters.join(", "));
        let answer = self.query(&QueryRequest { sql: &sql, arguments, types: &[], limit: None })?;
        Ok(answer.rows.into_iter().next().and_then(|row| row.into_iter().next()).unwrap_or_default())
    }

    fn random(&mut self) -> f64 {
        let mut bytes = [0; 8];
        if crate::random::fill(&mut bytes).is_err() {
            return 0.0;
        }
        (u64::from_le_bytes(bytes) >> (u64::BITS - FRACTION_BITS)) as f64 / (1u64 << FRACTION_BITS) as f64
    }

    fn now(&mut self) -> f64 {
        eggdb_platform_core::time::SystemTime::now()
            .duration_since(eggdb_platform_core::time::UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64())
    }

    fn condition_name(&mut self, sqlstate: &str) -> Option<String> {
        SqlState::from_text(sqlstate).and_then(condition_name).map(str::to_owned)
    }

    fn condition_sqlstate(&mut self, name: &str) -> Option<String> {
        condition_states(name).first().map(|state| state.code().to_owned())
    }

    fn interrupted(&mut self) -> Result<(), HostError> {
        crate::cancel::check().map_err(host_error)
    }

    fn check_stack(&mut self) -> Result<(), HostError> {
        crate::stack_depth::check().map_err(host_error)
    }
}
