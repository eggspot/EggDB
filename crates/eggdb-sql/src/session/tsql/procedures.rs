use super::application_locks::ApplicationLockProcedure;
use super::{Code, DynamicEnd, Level};
use crate::ast::{Expr, ProcedureArgument, ProcedureCall};
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::{Token, tokenize_in};
use crate::parser::{Parameters, Parser};
use crate::routines::{RoutineDefinition, RoutineKind, RoutineLanguage};
use crate::schemas::base_name;
use crate::session::sqlserver::BatchStep;
use crate::session::{QueryResult, Session};
use crate::tsql::{ProcedureRun, Program, ProgramEnd, ScalarVariable, TsqlReturns};
use crate::types::{SqlType, Value};
use std::sync::Arc;

fn function_object(name: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("The request for procedure '{name}' failed because '{name}' is a function object."),
    )
    .with_sqlserver_code(2809)
    .at(position)
}

fn too_many_arguments(procedure: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("Procedure or function {procedure} has too many arguments specified."),
    )
    .with_sqlserver_code(8144)
    .at(position)
}

fn not_a_parameter(name: &str, procedure: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_PARAMETER,
        format!("{name} is not a parameter for procedure {procedure}."),
    )
    .with_sqlserver_code(8145)
    .at(position)
}

fn supplied_twice(name: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("Parameter '{name}' was supplied multiple times."),
    )
    .with_sqlserver_code(8143)
    .at(position)
}

fn not_declared_output(name: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!(
            "The formal parameter \"{name}\" was not declared as an OUTPUT parameter, but the actual parameter passed in requested output."
        ),
    )
    .with_sqlserver_code(8162)
    .at(position)
}

fn not_supplied(procedure: &str, name: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_PARAMETER,
        format!(
            "Procedure or function '{procedure}' expects parameter '{name}', which was not supplied."
        ),
    )
    .with_sqlserver_code(201)
    .at(position)
}

fn mismatching_transaction_count(before: u32, after: u32) -> SqlError {
    SqlError::raised_in_sqlserver(
        266,
        16,
        2,
        format!(
            "Transaction count after EXECUTE indicates a mismatching number of BEGIN and COMMIT statements. Previous count = {before}, current count = {after}."
        ),
        false,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SetOptions {
    no_count: bool,
    implicit_transactions: bool,
    format_only: bool,
    xact_abort: bool,
}

fn return_status(returned: Option<Value>) -> Value {
    match returned.map(|value| crate::sqlserver_conversion::implicit(value, SqlType::Integer)) {
        Some(Ok(Value::Integer(status))) => Value::Integer(status),
        _ => Value::Integer(0),
    }
}

fn parameter_index(
    definition: &RoutineDefinition,
    ordinal: usize,
    argument: &ProcedureArgument,
    position: usize,
) -> SqlResult<usize> {
    let shown = base_name(&definition.name);
    match &argument.name {
        None if ordinal < definition.parameters.len() => Ok(ordinal),
        None => Err(too_many_arguments(shown, position)),
        Some(name) => definition
            .parameters
            .iter()
            .position(|parameter| {
                parameter
                    .name
                    .as_deref()
                    .is_some_and(|known| known.eq_ignore_ascii_case(name))
            })
            .ok_or_else(|| not_a_parameter(name, shown, position)),
    }
}

impl<'s> Session<'s> {
    pub(in crate::session) fn tsql_routine(
        &mut self,
        routine: &str,
    ) -> SqlResult<Option<Arc<RoutineDefinition>>> {
        let found =
            self.read(|reader, tables| crate::routines::resolve(reader, tables, routine))?;
        Ok(found.and_then(|named| {
            named
                .routines
                .iter()
                .find(|definition| definition.language == RoutineLanguage::Tsql)
                .cloned()
        }))
    }

    pub(in crate::session) fn runs_its_body_under_showplan(
        &mut self,
        call: &ProcedureCall,
    ) -> SqlResult<bool> {
        let name = call.procedure.text.as_str();
        Ok(ApplicationLockProcedure::named(name).is_none()
            && !crate::session::sqlserver::is_system_procedure(name)
            && self.batch_resume.is_some()
            && self.tsql_routine(&call.routine)?.is_some())
    }

    pub(in crate::session) fn run_execute(
        &mut self,
        call: &ProcedureCall,
    ) -> SqlResult<QueryResult> {
        if let Some(procedure) = ApplicationLockProcedure::named(&call.procedure.text) {
            return self.run_application_lock_procedure(procedure, call);
        }
        if call
            .procedure
            .text
            .eq_ignore_ascii_case(super::sequence_ranges::PROCEDURE)
        {
            return self.run_sequence_get_range(call);
        }
        let system = crate::session::sqlserver::is_system_procedure(&call.procedure.text);
        if !system
            && let Some(variable) = &call.status_variable
            && let Some(definition) = self.tsql_routine(&call.routine)?
            && definition.kind == RoutineKind::Function
        {
            let value = self.executed_function_value(&definition, call)?;
            self.assign_variable(&variable.text, value)
                .map_err(|error| error.at_if_unplaced(variable.position))?;
            return Ok(QueryResult::command("EXECUTE"));
        }
        if !system
            && self.batch_resume.is_some()
            && let Some(procedure) = self.user_procedure_run(call)?
        {
            self.pending_procedure = Some(procedure);
            return Ok(QueryResult::command("EXECUTE"));
        }
        let mut results = self.procedure_results(call)?.into_iter();
        if system && let Some(variable) = &call.status_variable {
            self.assign_variable(&variable.text, Value::Integer(0))
                .map_err(|error| error.at_if_unplaced(variable.position))?;
        }
        let first = results
            .next()
            .unwrap_or_else(|| QueryResult::command("EXECUTE"));
        self.extra_results.extend(results);
        Ok(first)
    }

    fn executed_function_value(
        &mut self,
        definition: &RoutineDefinition,
        call: &ProcedureCall,
    ) -> SqlResult<Value> {
        let position = call.procedure.position;
        let mut chosen: Vec<Option<Expr>> = vec![None; definition.parameters.len()];
        for (ordinal, argument) in call.arguments.iter().enumerate() {
            let index = parameter_index(definition, ordinal, argument, position)?;
            let slot = chosen
                .get_mut(index)
                .ok_or_else(|| too_many_arguments(base_name(&definition.name), position))?;
            if argument.output_variable.is_some() {
                return Err(not_declared_output(
                    definition.parameters[index]
                        .name
                        .as_deref()
                        .unwrap_or_default(),
                    position,
                ));
            }
            *slot = argument.value.clone();
        }
        let mut arguments = Vec::with_capacity(chosen.len());
        for (parameter, argument) in definition.parameters.iter().zip(chosen) {
            let name = parameter.name.clone().unwrap_or_default();
            arguments.push(match argument {
                Some(expr) => expr,
                None => match &parameter.default {
                    Some(text) => Expr {
                        kind: crate::ast::ExprKind::Constant {
                            value: self.tsql_default(text)?,
                            sql_type: Some(parameter.sql_type),
                        },
                        position,
                    },
                    None => return Err(not_supplied(base_name(&definition.name), &name, position)),
                },
            });
        }
        let shown = if definition.name.contains(crate::schemas::QUALIFIER) {
            crate::schemas::display(&definition.name)
        } else {
            format!("dbo.{}", definition.name)
        };
        let expr = crate::parser::sqlserver_function_call(&shown, arguments, position)?;
        Ok(self
            .evaluate_row(vec![expr])?
            .into_iter()
            .next()
            .unwrap_or(Value::Null))
    }

    pub(in crate::session) fn insert_execute_statement(
        &mut self,
        insert: &crate::ast::InsertExecute,
    ) -> SqlResult<crate::ast::Statement> {
        use crate::ast::{
            Insert, InsertSource, InsertValue, OnDuplicate, Statement, TableReference,
        };
        let mut rows = Vec::new();
        for result in self.procedure_results(&insert.call)? {
            if result.columns.is_none() {
                self.extra_results.push(result);
                continue;
            }
            rows.extend(result.rows);
        }
        if rows.is_empty() {
            return Ok(Statement::Ignored {
                tag: "INSERT 0 0",
                notice: None,
            });
        }
        let position = insert.table.position;
        let values: Vec<Vec<InsertValue>> = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|value| {
                        InsertValue::Expr(Expr {
                            kind: crate::ast::ExprKind::Constant {
                                sql_type: value.sql_type(),
                                value,
                            },
                            position,
                        })
                    })
                    .collect()
            })
            .collect();
        Ok(Statement::Insert(Insert {
            row_security: None,
            table: TableReference::named(insert.table.clone(), None),
            columns: insert.columns.clone(),
            source: InsertSource::Values(values),
            returning: None,
            on_duplicate: OnDuplicate::Fail,
            conflict_target: None,
            rollback_on_conflict: false,
            keeps_changes_on_conflict: false,
            overriding: None,
        }))
    }

    pub(in crate::session) fn user_procedure_run(
        &mut self,
        call: &ProcedureCall,
    ) -> SqlResult<Option<ProcedureRun>> {
        let Some(definition) = self.tsql_routine(&call.routine)? else {
            return Ok(None);
        };
        let position = call.procedure.position;
        if definition.kind != RoutineKind::Procedure {
            return Err(function_object(base_name(&definition.name), position));
        }
        let mut chosen: Vec<Option<&ProcedureArgument>> = vec![None; definition.parameters.len()];
        let mut outputs = Vec::new();
        for (ordinal, argument) in call.arguments.iter().enumerate() {
            let index = parameter_index(&definition, ordinal, argument, position)?;
            let (Some(slot), Some(parameter)) =
                (chosen.get_mut(index), definition.parameters.get(index))
            else {
                return Err(too_many_arguments(base_name(&definition.name), position));
            };
            let name = parameter.name.clone().unwrap_or_default();
            if slot.is_some() {
                return Err(supplied_twice(&name, position));
            }
            *slot = Some(argument);
            if let Some(variable) = &argument.output_variable {
                if !parameter.mode.is_output() {
                    return Err(not_declared_output(&name, position));
                }
                outputs.push((name, variable.clone()));
            }
        }
        let expressions: Vec<Expr> = chosen
            .iter()
            .flatten()
            .filter_map(|argument| argument.value.clone())
            .collect();
        let mut values = if expressions.is_empty() {
            Vec::new()
        } else {
            self.evaluate_row(expressions)?
        }
        .into_iter();
        let mut arguments = Vec::with_capacity(definition.parameters.len());
        for (parameter, argument) in definition.parameters.iter().zip(chosen.iter().copied()) {
            let Some(name) = parameter.name.clone() else {
                continue;
            };
            let value = match argument.and_then(|argument| argument.value.as_ref()) {
                Some(_) => values.next().unwrap_or(Value::Null),
                None => match &parameter.default {
                    Some(text) => self.tsql_default(text)?,
                    None => {
                        return Err(not_supplied(base_name(&definition.name), &name, position));
                    }
                },
            };
            let variable = ScalarVariable {
                name: name.clone(),
                declared: parameter.declared,
                sql_type: Some(parameter.sql_type),
                value: Value::Null,
            };
            let value = variable
                .assigned(value)
                .map_err(|error| error.at_if_unplaced(position))?;
            arguments.push((name, value));
        }
        Ok(Some(ProcedureRun {
            definition,
            arguments,
            outputs,
            status_variable: call
                .status_variable
                .as_ref()
                .map(|variable| variable.text.clone()),
        }))
    }

    fn tsql_default(&mut self, text: &str) -> SqlResult<Value> {
        let query = format!("SELECT {text}");
        let tokens = tokenize_in(&query, Dialect::SqlServer)?;
        let settings = Arc::clone(&self.settings);
        let mut statement = Parser::new(&query, &tokens)
            .with_context(Parameters::Absent, &settings)
            .in_dialect(Dialect::SqlServer)
            .statement()?;
        let result = self.run_query_statement(&mut statement)?;
        Ok(result
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
            .unwrap_or(Value::Null))
    }

    fn compile_procedure(
        &self,
        body: &str,
        tokens: &[Token<'_>],
        definition: &RoutineDefinition,
    ) -> SqlResult<Program> {
        let settings = Arc::clone(&self.settings);
        let returns = definition
            .tsql
            .as_ref()
            .map_or(TsqlReturns::Status, |tsql| tsql.returns.clone());
        let mut parser = Parser::new(body, tokens)
            .with_context(Parameters::Absent, &settings)
            .in_dialect(Dialect::SqlServer);
        parser.compile_routine_body(&definition.parameters, &returns)
    }

    pub(in crate::session) fn procedure_result_sets(
        &mut self,
        procedure: ProcedureRun,
    ) -> SqlResult<Vec<QueryResult>> {
        let outer = self.leave_statement_for_trigger();
        let statement_start = outer.statement_start;
        let mut results = Vec::new();
        let mut failure: Option<SqlError> = None;
        let mut collect = |step: BatchStep| match step.outcome {
            Ok(result) => {
                if result.columns.is_some() || !result.info_messages.is_empty() {
                    results.push(result);
                }
                true
            }
            Err(error) => {
                failure = Some(error);
                false
            }
        };
        let end = self.run_procedure(procedure, statement_start, false, &mut collect);
        self.return_to_statement(outer);
        if let DynamicEnd::Failed(error) = end? {
            return Err(error);
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(results),
        }
    }

    fn set_options(&self) -> SetOptions {
        let sqlserver = &self.settings.sqlserver;
        SetOptions {
            no_count: sqlserver.no_count,
            implicit_transactions: sqlserver.implicit_transactions,
            format_only: sqlserver.format_only,
            xact_abort: sqlserver.xact_abort,
        }
    }

    fn restore_set_options(&mut self, options: SetOptions) {
        if self.set_options() == options {
            return;
        }
        let sqlserver = &mut Arc::make_mut(&mut self.settings).sqlserver;
        sqlserver.no_count = options.no_count;
        sqlserver.implicit_transactions = options.implicit_transactions;
        sqlserver.format_only = options.format_only;
        sqlserver.xact_abort = options.xact_abort;
    }

    /// Runs a procedure with the rights it was created to run with. What `EXECUTE AS` in its body
    /// changed ends with it.
    pub(super) fn run_procedure(
        &mut self,
        procedure: ProcedureRun,
        statement_start: usize,
        in_try: bool,
        on_step: &mut dyn FnMut(BatchStep) -> bool,
    ) -> SqlResult<DynamicEnd> {
        let caller = Arc::clone(&self.settings);
        let definition = Arc::clone(&procedure.definition);
        let entered = self.read(|reader, _| {
            let role = caller.checked_role.as_deref();
            crate::roles::check_execute(reader, role, &definition)?;
            let chain = crate::roles::enter_ownership_chain(reader, role, &definition)?;
            Ok((
                chain,
                crate::roles::definer_settings(reader, &caller, &definition)?,
            ))
        });
        let (_chain, definer) = match entered {
            Ok(entered) => entered,
            Err(error) => return Ok(DynamicEnd::Failed(error.without_position())),
        };
        if let Some(definer) = definer {
            Arc::make_mut(&mut self.settings).take_rights_of(&definer);
        }
        let _signed =
            crate::roles::enter_signed_rights(self.settings.checked_role.as_deref(), &definition);
        let ended = self.run_procedure_body(procedure, statement_start, in_try, on_step);
        if self.settings.checked_role != caller.checked_role
            || self.settings.set_role() != caller.set_role()
        {
            let settings = Arc::make_mut(&mut self.settings);
            settings.take_rights_of(&caller);
            settings
                .role_before_set_role
                .clone_from(&caller.role_before_set_role);
        }
        ended
    }

    fn run_procedure_body(
        &mut self,
        procedure: ProcedureRun,
        statement_start: usize,
        in_try: bool,
        on_step: &mut dyn FnMut(BatchStep) -> bool,
    ) -> SqlResult<DynamicEnd> {
        let _level = match crate::tsql::enter_nesting() {
            Ok(level) => level,
            Err(error) => return Ok(DynamicEnd::Failed(error)),
        };
        let ProcedureRun {
            definition,
            arguments,
            outputs,
            status_variable,
        } = procedure;
        let body = definition.body.as_str();
        let tokens = match tokenize_in(body, Dialect::SqlServer) {
            Ok(tokens) => tokens,
            Err(error) => return Ok(DynamicEnd::Failed(error.without_position())),
        };
        let program = match self.compile_procedure(body, &tokens, &definition) {
            Ok(program) => program,
            Err(error) => return Ok(DynamicEnd::Failed(error.without_position())),
        };
        self.sync_transaction_count();
        let count_before = self.settings.sqlserver.transaction_count;
        let outer_start = std::mem::replace(&mut self.statement_start, 0);
        let outer_returned = self.returned_value.take();
        let outer_options = self.set_options();
        let scope = self.enter_batch_scope(&program, Parameters::Absent);
        self.dynamic_depth += 1;
        let procedure_name = base_name(&definition.name).to_owned();
        {
            let context = Arc::make_mut(&mut self.batch_context);
            context.nest_level = self.dynamic_depth;
            context.procedure = Some(definition.name.clone());
            for (name, value) in arguments {
                if let Some(variable) = context.variable_mut(&name) {
                    variable.value = value;
                }
            }
        }
        let mut forward = |mut step: BatchStep| {
            step.statement_start = statement_start;
            step.outcome = match step.outcome {
                Err(error) => Err(error.without_position()),
                ok => ok,
            };
            on_step(step)
        };
        let code = Code {
            text: body,
            tokens: &tokens,
            program: &program,
        };
        let end = self.run_program(
            code,
            Parameters::Absent,
            None,
            &mut forward,
            Level::Nested { in_try },
        );
        self.dynamic_depth -= 1;
        let finished = self.leave_batch_scope(scope);
        self.drop_local_cursors(self.dynamic_depth.saturating_add(1));
        self.statement_start = outer_start;
        self.restore_set_options(outer_options);
        let returned = std::mem::replace(&mut self.returned_value, outer_returned);
        match end? {
            ProgramEnd::Stopped => return Ok(DynamicEnd::Stopped),
            ProgramEnd::Escaped(error) => {
                return Ok(DynamicEnd::Failed(
                    error.without_position().in_procedure(&procedure_name),
                ));
            }
            ProgramEnd::Finished | ProgramEnd::DialectChanged { .. } => {}
        }
        for (parameter, variable) in &outputs {
            let value = finished
                .variable(parameter)
                .map_or(Value::Null, |found| found.value.clone());
            if let Err(error) = self.assign_variable(variable, value) {
                return Ok(DynamicEnd::Failed(error));
            }
        }
        if let Some(variable) = &status_variable
            && let Err(error) = self.assign_variable(variable, return_status(returned))
        {
            return Ok(DynamicEnd::Failed(error));
        }
        self.sync_transaction_count();
        let count_after = self.settings.sqlserver.transaction_count;
        if count_after != count_before {
            return Ok(DynamicEnd::Failed(mismatching_transaction_count(
                count_before,
                count_after,
            )));
        }
        Ok(DynamicEnd::Done)
    }
}
