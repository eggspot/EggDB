//! Index methods of an extension (#360): an operator class for `gin` or `gist`, or for an access
//! method made with their handlers, whose own functions say which parts a value has and which parts
//! a condition asks for. EggDB keeps the parts in an inverted index and reads them itself, so the
//! functions, which may be sandboxed WebAssembly, never touch the storage. A row the parts find is
//! checked against the condition again.
//!
//! `FUNCTION 2` takes a value and returns a set of `bytea`: its parts. `FUNCTION 3` takes the value
//! a condition compares with and the operator's strategy number, and returns either a set of
//! `bytea`, the parts a row needs all of, or a table of an integer and a `bytea`: a row needs all
//! parts of one of the numbered alternatives. No rows mean that the parts cannot tell.

use crate::ast::{Expr, IndexSpec};
use crate::encoding::{IndexDefinition, IndexMethod, TableDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Scope;
use crate::execute::TableCache;
use crate::inverted_index::{InvertedKind, InvertedQuery};
use crate::operator_classes::{
    ClassOperators, NewClass, OwnOrder, base_name, conjuncts, constant, pinned, same_type,
};
use crate::pg_objects::{every_operator_class, type_named};
use crate::plan::{Access, Path, Use};
use crate::routines::{ReturnType, RoutineReturns};
use crate::store::KeyValueRead;
use crate::types::{DefinedValue, SqlType, Value};
use std::collections::{BTreeMap, BTreeSet};

const PARTS_OF_VALUE: u16 = 2;
const PARTS_OF_QUERY: u16 = 3;
const SHOWN_OPERATORS: [&str; 12] = [
    "=", "<", "<=", ">", ">=", "&&", "@>", "<@", "@@", "~", "%", "<->",
];
const ANY_OPERATOR: &str = "operator";

/// The functions a new class for an inverted index gives parts with; `None` when it names built-in
/// ones, whose kind of index EggDB knows by the class's name.
pub(crate) fn functions_of(
    reader: &dyn KeyValueRead,
    class: &NewClass<'_>,
) -> SqlResult<Option<(String, String)>> {
    if !matches!(
        IndexMethod::named(class.method),
        Some(IndexMethod::Gin | IndexMethod::Gist)
    ) {
        return Ok(None);
    }
    let mut tables = TableCache::default();
    let mut found = Vec::new();
    for (number, arguments) in [(PARTS_OF_VALUE, 1), (PARTS_OF_QUERY, 2)] {
        let Some((_, name)) = class.functions.iter().find(|(known, _)| *known == number) else {
            return Ok(None);
        };
        let Some(routines) = crate::routines::resolve(reader, &mut tables, name)? else {
            return Ok(None);
        };
        let fits = routines.routines.iter().any(|routine| {
            routine.input_types().len() == arguments && gives_parts(&routine.returns, number)
        });
        if !fits {
            return Err(SqlError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!(
                    "support function {number} of operator class \"{}\" must take {arguments} arguments and return a set of bytea",
                    class.name
                ),
            ));
        }
        found.push(pinned(&routines.name));
    }
    let [of_value, of_query] =
        <[String; 2]>::try_from(found).map_err(|_| crate::encoding::corrupt("operator class"))?;
    Ok(Some((of_value, of_query)))
}

fn gives_parts(returns: &RoutineReturns, number: u16) -> bool {
    match returns {
        RoutineReturns::Set(ReturnType::Type(SqlType::Bytea)) => true,
        RoutineReturns::Table(columns) => {
            number == PARTS_OF_QUERY
                && matches!(
                    columns.as_slice(),
                    [(_, SqlType::Integer), (_, SqlType::Bytea)]
                )
        }
        _ => false,
    }
}

/// The class of a user's functions each column of a new inverted index is made with: the one it
/// names, or the default one of its type.
pub(crate) fn classes_for(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    spec: &IndexSpec,
) -> SqlResult<Vec<Option<OwnOrder>>> {
    let classes = every_operator_class(reader)?;
    let mut found = Vec::with_capacity(spec.columns.len());
    for (position, name) in spec.columns.iter().enumerate() {
        let sql_type = match (
            spec.computed.expression_at(position),
            table.column_index(&name.text),
        ) {
            (Some(expression), _) => crate::index_expressions::expression_type(table, expression)?,
            (None, Some(column)) => table.columns[column].sql_type,
            (None, None) => {
                found.push(None);
                continue;
            }
        };
        let named = spec
            .operator_classes
            .get(position)
            .and_then(Option::as_deref);
        let class = classes.iter().find(|class| {
            class.method == spec.method.name()
                && class.parts.is_some()
                && named.map_or(class.default, |wanted| base_name(&class.name) == wanted)
                && (named.is_some()
                    || type_named(&class.type_name).is_some_and(|known| same_type(known, sql_type)))
        });
        if let Some(class) = class
            && !type_named(&class.type_name).is_some_and(|known| same_type(known, sql_type))
        {
            return Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "operator class \"{}\" does not accept data type {}",
                    base_name(&class.name),
                    sql_type.name()
                ),
            )
            .at(name.position));
        }
        found.push(class.and_then(|class| {
            let (of_value, of_query) = class.parts.clone()?;
            Some(OwnOrder {
                class: base_name(&class.name).to_owned(),
                function: of_value,
                wanted: Some(of_query),
            })
        }));
    }
    if found.iter().all(Option::is_none) {
        found.clear();
    }
    Ok(found)
}

/// The parts the class of the index's column at `position` finds in `value`.
pub(crate) fn parts_of_value(
    reader: &dyn KeyValueRead,
    index: &IndexDefinition,
    position: usize,
    value: &Value,
) -> SqlResult<Vec<Vec<u8>>> {
    let Some(Some(class)) = index.own_orders.get(position) else {
        return Err(crate::encoding::corrupt("index definition"));
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let mut tables = TableCache::default();
    let parts = crate::routines::call_set_in_row(
        reader,
        &mut tables,
        &class.function,
        &[None],
        vec![value.clone()],
        &[false],
    )?;
    Ok(parts
        .into_iter()
        .filter_map(|part| match part {
            Value::Bytea(bytes) => Some(bytes),
            _ => None,
        })
        .collect())
}

fn asked_parts(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    function: &str,
    value: Value,
    strategy: u16,
    position: usize,
) -> SqlResult<InvertedQuery> {
    let rows = crate::routines::call_set_in_row(
        reader,
        tables,
        function,
        &[None, None],
        vec![value, Value::Integer(i32::from(strategy))],
        &[false, false],
    )?;
    let mut alternatives: BTreeMap<i32, BTreeSet<Vec<u8>>> = BTreeMap::new();
    for row in rows {
        let (alternative, part) = match row {
            Value::Bytea(part) => (0, part),
            Value::Defined(defined) => match defined.as_ref() {
                DefinedValue::Record(record) => match record.fields.as_slice() {
                    [Value::Integer(alternative), Value::Bytea(part)] => {
                        (*alternative, part.clone())
                    }
                    _ => return Ok(InvertedQuery::Anything),
                },
                _ => return Ok(InvertedQuery::Anything),
            },
            _ => return Ok(InvertedQuery::Anything),
        };
        alternatives
            .entry(alternative)
            .or_default()
            .insert(crate::inverted_index::own_part_key(position, &part));
    }
    Ok(InvertedQuery::either(
        alternatives.into_values().map(InvertedQuery::every),
    ))
}

fn shown_operator(symbol: &str) -> &'static str {
    SHOWN_OPERATORS
        .into_iter()
        .find(|known| *known == symbol)
        .unwrap_or(ANY_OPERATOR)
}

fn index_access(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    conditions: &[&Expr],
    at: usize,
) -> SqlResult<Option<Access>> {
    let index = &table.indexes[at];
    let mut tables = TableCache::default();
    let mut queries = Vec::new();
    let mut answered = Vec::new();
    for (position, class) in index.own_orders.iter().enumerate() {
        let (Some(class), Some(&column)) = (class, index.columns.get(position)) else {
            continue;
        };
        let (Some(wanted), Some(definition)) = (&class.wanted, table.columns.get(column)) else {
            continue;
        };
        let Some(operators) =
            ClassOperators::of(reader, &mut tables, index.method.name(), &class.class)?
        else {
            continue;
        };
        for condition in conditions {
            let Some((strategy, left, right)) =
                operators.applied(reader, &mut tables, condition)?
            else {
                continue;
            };
            if crate::plan::column_of(left, scope) != Some(column) {
                continue;
            }
            let Some(value) = constant(right, definition) else {
                continue;
            };
            let query = asked_parts(reader, &mut tables, wanted, value, strategy, position)?;
            if query != InvertedQuery::Anything {
                queries.push(query);
                answered.push((column, shown_operator(operators.symbol_of(strategy))));
            }
        }
    }
    if queries.is_empty() {
        return Ok(None);
    }
    Ok(Some(Access {
        path: Path::Inverted {
            index: at,
            query: InvertedQuery::all(queries),
        },
        ordered: false,
        ordered_prefix: 0,
        used: Use::Range,
        conditions: answered,
    }))
}

/// `access`, or the read of an index made with a user's functions that answers `filter` when
/// `access` would read the whole table.
pub(crate) fn refined(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    access: Access,
) -> SqlResult<Access> {
    let is_own =
        |index: &IndexDefinition| !index.building && index.inverted.contains(&InvertedKind::Own);
    let Some(filter) =
        filter.filter(|_| access.path == Path::Scan && table.indexes.iter().any(is_own))
    else {
        return Ok(access);
    };
    let mut conditions = Vec::new();
    conjuncts(filter, &mut conditions);
    for (at, index) in table.indexes.iter().enumerate() {
        if is_own(index)
            && let Some(found) = index_access(reader, table, scope, &conditions, at)?
        {
            return Ok(found);
        }
    }
    Ok(access)
}
