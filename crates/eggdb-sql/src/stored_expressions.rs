//! Expressions a table keeps as text (those of indexes, generated columns and checks) that call
//! functions made with `CREATE FUNCTION`: how they are evaluated, checked and written down.

use crate::ast::{AlterAction, AlterTable, DropIndex, Expr, ExprKind, IndexSpec, Name};
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope};
use crate::execute::TableCache;
use crate::index_expressions::ExpressionSpec;
use crate::partitions::table_scope;
use crate::renamed_objects::{RenamedKind, RenamedObject};
use crate::routines::{
    ParameterMode, ReturnType, RoutineDefinition, RoutineKind, RoutineReturns, Volatility,
};
use crate::schemas::{display, is_qualified, qualified, schema_of, written_qualified};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::{SqlType, Value};
use std::sync::Arc;

/// Evaluates an expression kept in a table for one row. The functions a user made are looked up
/// only when the expression calls one, so built-in ones cost nothing more.
pub(crate) fn evaluate<T>(
    reader: &dyn KeyValueRead,
    scope: Scope<'_>,
    row: &[Value],
    act: impl Fn(&Evaluator<'_>) -> SqlResult<T>,
) -> SqlResult<T> {
    let plain = act(&Evaluator {
        scope,
        row,
        correlation: None,
    });
    match plain {
        Err(error) if error.state() == SqlState::UNDEFINED_FUNCTION => {
            crate::subquery::with_routines(reader, scope, row, &act)
        }
        other => other,
    }
}

/// What keeps an expression, for the errors about the functions it calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeptBy {
    IndexExpression,
    IndexPredicate,
    GeneratedColumn,
    Check,
}

impl KeptBy {
    fn set_function_refusal(self) -> SqlError {
        let place = match self {
            Self::IndexExpression => "index expressions",
            Self::IndexPredicate => "index predicates",
            Self::GeneratedColumn => "column generation expressions",
            Self::Check => "check constraints",
        };
        SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {place}"),
        )
    }

    fn changing_function_refusal(self) -> Option<SqlError> {
        let message = match self {
            Self::IndexExpression => "functions in index expression must be marked IMMUTABLE",
            Self::IndexPredicate => "functions in index predicate must be marked IMMUTABLE",
            Self::GeneratedColumn => "generation expression is not immutable",
            Self::Check => return None,
        };
        Some(SqlError::new(SqlState::INVALID_OBJECT_DEFINITION, message))
    }
}

/// An expression ready to be kept: its text names each user's function with its schema, so it
/// means the same under every `search_path`; in `shape` each such call stands as a constant of
/// the type it returns, tied to the columns it reads, so the expression can be checked and typed.
pub(crate) struct Settled {
    pub(crate) text: String,
    pub(crate) shape: Expr,
}

/// `expr`, written as `text`, with the functions a user made settled; `None` when it calls none.
pub(crate) fn settled(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    expr: &Expr,
    text: &str,
    kept_by: KeptBy,
) -> SqlResult<Option<Settled>> {
    let mut settling = Settling {
        reader,
        tables: TableCache::default(),
        table,
        kept_by,
        called: Vec::new(),
    };
    let mut shape = expr.clone();
    settling.replace_calls(&mut shape)?;
    if settling.called.is_empty() {
        return Ok(None);
    }
    let mut text = text.to_owned();
    for name in &settling.called {
        let named = RenamedObject {
            kind: RenamedKind::RoutineWithItsSchema,
            from: name,
            to: name,
            overload: None,
        };
        if let Some(written) = named.rewritten(&text, &[schema_of(name).to_owned()]) {
            text = written;
        }
    }
    Ok(Some(Settled { text, shape }))
}

struct Settling<'a> {
    reader: &'a dyn KeyValueRead,
    tables: TableCache,
    table: &'a TableDefinition,
    kept_by: KeptBy,
    called: Vec<String>,
}

impl Settling<'_> {
    fn replace_calls(&mut self, expr: &mut Expr) -> SqlResult<()> {
        for child in crate::eval::children_mut(expr) {
            self.replace_calls(child)?;
        }
        let ExprKind::Function { name, arguments } = &mut expr.kind else {
            return Ok(());
        };
        if name.starts_with('*') || !is_qualified(name) && crate::eval::is_builtin_function(name) {
            return Ok(());
        }
        let Some(found) = crate::routines::resolve(self.reader, &mut self.tables, name)? else {
            return Ok(());
        };
        let candidates = self.candidates(&found.routines, arguments);
        let Some(first) = candidates.first() else {
            return Ok(());
        };
        if candidates.iter().any(|routine| routine.returns.is_set()) {
            return Err(self.kept_by.set_function_refusal().at(expr.position));
        }
        if candidates
            .iter()
            .any(|routine| routine.volatility != Volatility::Immutable)
            && let Some(refusal) = self.kept_by.changing_function_refusal()
        {
            return Err(refusal.at(expr.position));
        }
        let internal = first.name.clone();
        let result = returned_type(first).filter(|&result| {
            candidates
                .iter()
                .all(|routine| returned_type(routine) == Some(result))
        });
        if !self.called.contains(&internal) {
            self.called.push(internal);
        }
        expr.kind = stand_in(std::mem::take(arguments), result, expr.position);
        Ok(())
    }

    /// The functions a call with `arguments` may run: those that take as many, and among them
    /// those whose parameters have exactly the arguments' types when there are any.
    fn candidates(
        &self,
        routines: &[Arc<RoutineDefinition>],
        arguments: &[Expr],
    ) -> Vec<Arc<RoutineDefinition>> {
        let takes_as_many: Vec<Arc<RoutineDefinition>> = routines
            .iter()
            .filter(|routine| {
                routine.kind == RoutineKind::Function && accepts(routine, arguments.len())
            })
            .cloned()
            .collect();
        let types: Vec<Option<SqlType>> = arguments
            .iter()
            .map(|argument| crate::typing::static_type(argument, table_scope(self.table)))
            .collect();
        let exact: Vec<Arc<RoutineDefinition>> = takes_as_many
            .iter()
            .filter(|routine| {
                routine
                    .input_types()
                    .iter()
                    .zip(&types)
                    .all(|(parameter, given)| {
                        given.is_some_and(|given| {
                            given.without_modifier() == parameter.without_modifier()
                        })
                    })
            })
            .cloned()
            .collect();
        if exact.is_empty() {
            takes_as_many
        } else {
            exact
        }
    }
}

fn accepts(routine: &RoutineDefinition, given: usize) -> bool {
    let inputs = || {
        routine
            .parameters
            .iter()
            .filter(|parameter| parameter.mode.is_input())
    };
    let needed = inputs()
        .filter(|parameter| {
            parameter.default.is_none() && parameter.mode != ParameterMode::Variadic
        })
        .count();
    let any_more = inputs().any(|parameter| parameter.mode == ParameterMode::Variadic);
    given >= needed && (any_more || given <= inputs().count())
}

fn returned_type(routine: &RoutineDefinition) -> Option<SqlType> {
    match &routine.returns {
        RoutineReturns::One(ReturnType::Type(sql_type)) => Some(*sql_type),
        _ => None,
    }
}

fn stand_in(arguments: Vec<Expr>, result: Option<SqlType>, position: usize) -> ExprKind {
    let answer = Expr {
        kind: ExprKind::Constant {
            value: Value::Null,
            sql_type: result,
        },
        position,
    };
    ExprKind::Case {
        operand: None,
        branches: arguments
            .into_iter()
            .map(|argument| {
                let position = argument.position;
                let test = Expr {
                    kind: ExprKind::IsNull {
                        expr: Box::new(argument),
                        negated: false,
                    },
                    position,
                };
                (test, answer.clone())
            })
            .collect(),
        otherwise: Some(Box::new(answer)),
    }
}

/// `spec` with the functions a user made settled in its expressions and its predicate.
pub(crate) fn settled_index(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    spec: &IndexSpec,
) -> SqlResult<IndexSpec> {
    let mut spec = spec.clone();
    let settle = |part: &mut ExpressionSpec, kept_by: KeptBy| -> SqlResult<()> {
        let found = settled(reader, table, &part.expr, &part.text, kept_by)
            .map_err(|error| error.at_if_unplaced(part.position))?;
        if let Some(found) = found {
            part.text = found.text;
            part.expr = found.shape;
        }
        Ok(())
    };
    for part in spec.computed.expressions.iter_mut().flatten() {
        settle(part, KeptBy::IndexExpression)?;
    }
    if let Some(predicate) = &mut spec.computed.predicate {
        settle(predicate, KeptBy::IndexPredicate)?;
    }
    Ok(spec)
}

/// The first schema functions are looked up in, which an unqualified call in a statement means:
/// one found further along the path is marked with its schema.
fn first_schema() -> Option<String> {
    crate::schemas::cached_relation_path()
        .into_iter()
        .find(|schema| schema != crate::temporary::SCHEMA)
}

fn with_schema(name: String) -> String {
    if is_qualified(&name) {
        return name;
    }
    match first_schema() {
        Some(schema) => written_qualified(&schema, &name),
        None => name,
    }
}

/// Writes the calls of a user's functions in a statement's `expr` as the texts of tables name
/// them, so the expression can be compared with a stored one.
pub(crate) fn name_calls_as_stored(expr: &mut Expr) {
    for child in crate::eval::children_mut(expr) {
        name_calls_as_stored(child);
    }
    if let Some((name, arguments)) = crate::routines::positional_call(expr) {
        let arguments = arguments.to_vec();
        expr.kind = ExprKind::Function {
            name: with_schema(name),
            arguments,
        };
    }
}

/// The same for an expression whose calls have not been looked up yet.
pub(crate) fn name_unmarked_calls_as_stored(expr: &mut Expr) {
    for child in crate::eval::children_mut(expr) {
        name_unmarked_calls_as_stored(child);
    }
    if let ExprKind::Function { name, .. } = &mut expr.kind
        && !name.starts_with('*')
        && !crate::eval::is_builtin_function(name)
    {
        *name = with_schema(std::mem::take(name));
    }
}

/// What a table keeps that calls a function.
enum Dependent {
    Index(String),
    Constraint(String),
    GeneratedColumn(String),
    Default(String),
}

impl Dependent {
    fn described(&self, table: &str) -> String {
        match self {
            Self::Index(name) => format!("index {name}"),
            Self::Constraint(name) => format!("constraint {name} on table {}", display(table)),
            Self::GeneratedColumn(name) => format!("column {name} of table {}", display(table)),
            Self::Default(name) => {
                format!(
                    "default value for column {name} of table {}",
                    display(table)
                )
            }
        }
    }

    fn drop(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
        table: &str,
    ) -> SqlResult<()> {
        let named = |text: &str| Name {
            text: text.to_owned(),
            position: 0,
        };
        let action = match self {
            Self::Index(index) => {
                let drop = DropIndex {
                    names: vec![named(&qualified(schema_of(table), index))],
                    table: Some(named(table)),
                    if_exists: true,
                    cascade: true,
                    concurrently: false,
                    with_constraint: false,
                };
                crate::indexes::drop_index(writer, tables, &drop, Dialect::PostgreSql)?;
                return Ok(());
            }
            Self::Constraint(name) => AlterAction::DropConstraint {
                name: named(name),
                if_exists: true,
                cascade: true,
            },
            Self::GeneratedColumn(name) => AlterAction::DropColumn {
                name: named(name),
                if_exists: true,
                cascade: true,
            },
            Self::Default(name) => AlterAction::SetDefault {
                column: named(name),
                default: None,
            },
        };
        let alter = AlterTable {
            name: named(table),
            only: false,
            if_exists: true,
            actions: vec![action],
        };
        crate::alter::alter_table_with_its_type(writer, tables, &alter, Dialect::PostgreSql)?;
        Ok(())
    }
}

fn first_dependent(
    reader: &dyn KeyValueRead,
    function: &str,
) -> SqlResult<Option<(String, Dependent)>> {
    let session_path = crate::schemas::relation_path(reader)?;
    let named = RenamedObject {
        kind: RenamedKind::Routine,
        from: function,
        to: function,
        overload: None,
    };
    for table in crate::indexes::every_table(reader)? {
        let mut path = session_path.clone();
        path.push(schema_of(&table.name).to_owned());
        let calls = |text: &str, dialect: Dialect| {
            dialect == Dialect::PostgreSql && named.rewritten(text, &path).is_some()
        };
        let column_name =
            |column: usize| table.columns.get(column).map(|column| column.name.clone());
        let index = table.indexes.iter().find(|index| {
            index
                .computed
                .expressions
                .iter()
                .flatten()
                .chain(&index.computed.predicate)
                .any(|part| calls(&part.text, part.dialect))
        });
        let dependent = if let Some(index) = index {
            Some(if index.is_constraint() {
                Dependent::Constraint(index.name.clone())
            } else {
                Dependent::Index(index.name.clone())
            })
        } else if let Some(check) = table
            .checks
            .iter()
            .find(|check| calls(&check.expression, check.dialect))
        {
            Some(Dependent::Constraint(check.name.clone()))
        } else if let Some(entry) = table
            .generated
            .iter()
            .find(|entry| calls(&entry.expression, entry.dialect))
        {
            column_name(entry.column).map(Dependent::GeneratedColumn)
        } else {
            let elsewhere = |at: usize| {
                table
                    .default_dialects
                    .iter()
                    .any(|entry| entry.column == at && entry.dialect != Dialect::PostgreSql)
            };
            table
                .columns
                .iter()
                .enumerate()
                .find(|(at, column)| {
                    !elsewhere(*at)
                        && column
                            .default
                            .as_deref()
                            .is_some_and(|text| calls(text, Dialect::PostgreSql))
                })
                .map(|(_, column)| Dependent::Default(column.name.clone()))
        };
        if let Some(dependent) = dependent {
            return Ok(Some((table.name.clone(), dependent)));
        }
    }
    Ok(None)
}

/// Settles what the tables keep that calls `function`, whose last definition is about to go:
/// refused without `cascade`, dropped with it. Gives a notice for each thing dropped.
pub(crate) fn release_function(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    function: &str,
    signature: &str,
    cascade: bool,
) -> SqlResult<Vec<String>> {
    let mut notices = Vec::new();
    while let Some((table, dependent)) = first_dependent(&*writer, function)? {
        let described = dependent.described(&table);
        if !cascade {
            return Err(still_needed(&described, signature));
        }
        dependent.drop(writer, tables, &table)?;
        let notice = format!("drop cascades to {described}");
        if notices.contains(&notice) {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                format!("{described} still depends on {signature} after it was dropped"),
            ));
        }
        notices.push(notice);
    }
    while let Some((domain, check)) = domain_check_calling(&*writer, function)? {
        let described = format!("constraint {check} on domain {}", display(&domain));
        if !cascade {
            return Err(still_needed(&described, signature));
        }
        crate::user_types::drop_domain_check(writer, &domain, &check)?;
        notices.push(format!("drop cascades to {described}"));
    }
    Ok(notices)
}

fn still_needed(described: &str, signature: &str) -> SqlError {
    SqlError::new(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("cannot drop {signature} because other objects depend on it"),
    )
    .with_detail(format!("{described} depends on {signature}"))
    .with_hint("Use DROP ... CASCADE to drop the dependent objects too.")
}

fn domain_check_calling(
    reader: &dyn KeyValueRead,
    function: &str,
) -> SqlResult<Option<(String, String)>> {
    let session_path = crate::schemas::relation_path(reader)?;
    let named = RenamedObject {
        kind: RenamedKind::Routine,
        from: function,
        to: function,
        overload: None,
    };
    crate::user_types::domain_check_calling(reader, &|text, schema| {
        let mut path = session_path.clone();
        path.push(schema.to_owned());
        named.rewritten(text, &path).is_some()
    })
}
