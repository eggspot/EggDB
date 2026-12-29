//! PostgreSQL's server functions that EggDB declares in one list (#360),
//! `server_functions.txt`: transaction ids, the write-ahead log, replication, statistics,
//! object descriptions and server files. Each line names a function, its parameters and what
//! it returns: a value, a set of values, one record or a set of records. A `?` marks a
//! parameter that may be left out, a `*` one that takes the rest, a leading `@` a function
//! that reads the catalog, a leading `!` one that reads the database or another server while
//! the statement runs, and a leading `~` one that is called even for a NULL argument. A
//! function that returns `given` has the columns its caller lists: `AS t(a int, b text)`.

use crate::arrays::ArrayElement;
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::KeyValueRead;
use crate::types::{Conversion, DefinedType, SqlType, Value, convert};
use std::collections::HashMap;
use std::sync::OnceLock;

const DECLARATIONS: &str = include_str!("server_functions.txt");

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Parameter {
    pub(crate) name: &'static str,
    sql_type: Option<SqlType>,
    optional: bool,
    variadic: bool,
}

/// What a declared function returns.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Shape {
    Scalar(SqlType),
    Set(SqlType),
    Record {
        columns: Vec<(&'static str, SqlType)>,
        many: bool,
    },
    /// Records whose columns the caller lists.
    Given,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServerFunction {
    pub(crate) name: &'static str,
    pub(crate) parameters: Vec<Parameter>,
    pub(crate) shape: Shape,
    reads_catalog: bool,
    reads_store: bool,
    takes_nulls: bool,
}

/// The type PostgreSQL's catalogs call `word`; `None` for `any`.
pub(crate) fn type_called(word: &str) -> Option<SqlType> {
    if let Some(element) = word.strip_prefix('_') {
        return type_called(element)
            .and_then(ArrayElement::of)
            .map(SqlType::Array);
    }
    Some(match word {
        "text" => SqlType::Text,
        "varchar" => SqlType::Varchar(None),
        "bpchar" => SqlType::Bpchar(None),
        "bool" => SqlType::Boolean,
        "int2" => SqlType::SmallInt,
        "int4" => SqlType::Integer,
        "int8" => SqlType::BigInt,
        "float4" => SqlType::Real,
        "float8" => SqlType::Double,
        "numeric" => SqlType::Numeric(None),
        "bytea" => SqlType::Bytea,
        "date" => SqlType::Date,
        "time" => SqlType::Time(None),
        "timetz" => SqlType::TimeTz(None),
        "timestamp" => SqlType::Timestamp(None),
        "timestamptz" => SqlType::TimestampTz(None),
        "interval" => SqlType::INTERVAL,
        "uuid" => SqlType::Uuid,
        "json" => SqlType::Json,
        "jsonb" => SqlType::Jsonb,
        "char" => SqlType::Catalog(crate::pg_catalog::CatalogType::InternalChar),
        "anyarray" => SqlType::Catalog(crate::pg_catalog::CatalogType::AnyArray),
        "record" => SqlType::Defined(DefinedType::RECORD),
        "any" => return None,
        other => {
            return crate::pg_catalog::cast_type_named(other)
                .or_else(|| DefinedType::builtin_base_named(other).map(SqlType::Defined));
        }
    })
}

/// The type with the object identifier `oid` in PostgreSQL's catalog.
pub(crate) fn type_numbered(oid: u32) -> Option<SqlType> {
    let name = match crate::pg_catalog::builtin_type(oid) {
        Some(found) => found.typname,
        None => DefinedType::builtin_base_name(oid)?,
    };
    type_called(name)
}

/// Splits `name type, name type` into its pairs.
pub(crate) fn pairs(list: &'static str) -> impl Iterator<Item = (&'static str, &'static str)> {
    list.split(',')
        .filter_map(|entry| entry.trim().split_once(' '))
}

pub(crate) fn typed_columns(list: &'static str) -> Vec<(&'static str, SqlType)> {
    pairs(list)
        .map(|(name, written)| (name, type_called(written).unwrap_or(SqlType::Text)))
        .collect()
}

fn declaration(line: &'static str) -> Option<ServerFunction> {
    let (line, takes_nulls) = match line.strip_prefix('~') {
        Some(rest) => (rest, true),
        None => (line, false),
    };
    let (line, reads_store) = match line.strip_prefix('!') {
        Some(rest) => (rest, true),
        None => (line, false),
    };
    let (line, reads_catalog) = match line.strip_prefix('@') {
        Some(rest) => (rest, true),
        None => (line, false),
    };
    let (name, rest) = line.split_once('(')?;
    let (parameters, result) = rest.split_once(')')?;
    let parameters = pairs(parameters)
        .map(|(name, written)| Parameter {
            name,
            sql_type: type_called(written.trim_end_matches(['?', '*'])),
            optional: written.ends_with('?'),
            variadic: written.ends_with('*'),
        })
        .collect();
    let result = result.trim();
    let (many, result) = match result.strip_prefix("set ") {
        Some(rest) => (true, rest),
        None => (false, result),
    };
    let shape = match result
        .strip_prefix("record(")
        .and_then(|list| list.strip_suffix(')'))
    {
        Some(list) => Shape::Record {
            columns: typed_columns(list),
            many,
        },
        None if result == "given" => Shape::Given,
        None => {
            let sql_type = type_called(result).unwrap_or(SqlType::Text);
            if many {
                Shape::Set(sql_type)
            } else {
                Shape::Scalar(sql_type)
            }
        }
    };
    Some(ServerFunction {
        name,
        parameters,
        shape,
        reads_catalog,
        reads_store,
        takes_nulls,
    })
}

fn declared() -> &'static HashMap<&'static str, ServerFunction> {
    static DECLARED: OnceLock<HashMap<&'static str, ServerFunction>> = OnceLock::new();
    DECLARED.get_or_init(|| {
        DECLARATIONS
            .lines()
            .filter_map(declaration)
            .map(|function| (function.name, function))
            .collect()
    })
}

fn declared_for_sqlite() -> &'static HashMap<&'static str, ServerFunction> {
    static DECLARED: OnceLock<HashMap<&'static str, ServerFunction>> = OnceLock::new();
    DECLARED.get_or_init(|| {
        crate::sqlite_pragmas::DECLARATIONS
            .lines()
            .chain(crate::native_tables::DECLARATION.lines())
            .filter_map(declaration)
            .map(|function| (function.name, function))
            .collect()
    })
}

/// Every table-valued function of SQLite's dialect, in no particular order.
pub(crate) fn every_of_sqlite() -> impl Iterator<Item = &'static ServerFunction> {
    declared_for_sqlite().values()
}

/// The columns of a table-valued function of SQLite's dialect.
pub(crate) fn sqlite_columns(name: &str) -> Option<&'static [(&'static str, SqlType)]> {
    declared_for_sqlite().get(name).map(ServerFunction::columns)
}

/// Every declared function, in no particular order.
pub(crate) fn every() -> impl Iterator<Item = &'static ServerFunction> {
    declared().values()
}

/// The declared functions whose names have no underscore; every other name without one is
/// turned away before the list is searched.
const WITHOUT_UNDERSCORE: [&str; 18] = [
    "amvalidate",
    "btequalimage",
    "btvarstrequalimage",
    "connectby",
    "crosstab",
    "crosstab2",
    "crosstab3",
    "crosstab4",
    "dblink",
    "oidvectortypes",
    "pgrowlocks",
    "pgstatginindex",
    "pgstathashindex",
    "pgstatindex",
    "pgstattuple",
    "xmlconcat2",
    "xmltext",
    "xmlvalidate",
];

fn may_be_declared(name: &str) -> bool {
    name.contains('_')
        || WITHOUT_UNDERSCORE
            .iter()
            .any(|declared| name.eq_ignore_ascii_case(declared))
}

/// The declared function `name`, in PostgreSQL's dialect or SQLite's.
pub(crate) fn named(name: &str) -> Option<&'static ServerFunction> {
    if crate::constraints::current_dialect() == Dialect::Sqlite {
        return declared_for_sqlite().get(name);
    }
    if !may_be_declared(name) || crate::constraints::current_dialect() != Dialect::PostgreSql {
        return None;
    }
    declared().get(name)
}

/// Whether the function `name` reads the database, or another server, while a statement runs.
pub(crate) fn reads_store(name: &str) -> bool {
    named(name).is_some_and(|function| function.reads_store)
}

/// Whether the caller of the function `name` lists the columns of its records.
pub(crate) fn takes_columns(name: &str) -> bool {
    named(name).is_some_and(|function| matches!(function.shape, Shape::Given))
}

/// The function a call of `name` with `count` arguments means, for the names that return
/// something else with one argument more.
pub(crate) fn overload(name: &str, count: usize) -> Option<&'static str> {
    match (name, count) {
        ("pg_freespace", 2) => Some("pg_freespace_of_block"),
        ("pg_visibility", 2) => Some("pg_visibility_of_block"),
        ("pg_visibility_map", 2) => Some("pg_visibility_map_of_block"),
        _ => None,
    }
}

/// Whether a statement that names `word` needs the catalog loaded for this function.
pub(crate) fn reads_catalog(word: &str) -> bool {
    may_be_declared(word)
        && if word.bytes().any(|byte| byte.is_ascii_uppercase()) {
            declared().get(word.to_ascii_lowercase().as_str())
        } else {
            declared().get(word)
        }
        .is_some_and(|function| function.reads_catalog)
}

/// The names of the function's parameters, for a call that names its arguments.
pub(crate) fn parameter_names(name: &str) -> Option<Vec<&'static str>> {
    named(name)
        .map(|function| {
            function
                .parameters
                .iter()
                .map(|parameter| parameter.name)
                .collect()
        })
        .or_else(|| crate::query_functions::parameter_names(name))
}

pub(crate) fn scalar_type(name: &str) -> Option<SqlType> {
    match named(name)?.shape {
        Shape::Scalar(sql_type) => Some(sql_type),
        _ => None,
    }
}

impl ServerFunction {
    fn undefined(&self, types: &[Option<SqlType>]) -> SqlError {
        let shown: Vec<String> = types
            .iter()
            .map(|sql_type| sql_type.map_or_else(|| "unknown".to_owned(), SqlType::name))
            .collect();
        SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {}({}) does not exist", self.name, shown.join(", ")),
        )
        .with_hint(
            "No function matches the given name and argument types. You might need to add explicit type casts.",
        )
    }

    fn takes(&self, given: usize) -> bool {
        let needed = self
            .parameters
            .iter()
            .filter(|parameter| !parameter.optional && !parameter.variadic)
            .count();
        let variadic = self
            .parameters
            .last()
            .is_some_and(|parameter| parameter.variadic);
        given >= needed && (variadic || given <= self.parameters.len())
    }

    /// The type of the values it returns, for arguments of these types.
    pub(crate) fn output_type(&self, types: &[Option<SqlType>]) -> SqlResult<SqlType> {
        if !self.takes(types.len()) {
            return Err(self.undefined(types));
        }
        Ok(match &self.shape {
            Shape::Scalar(sql_type) | Shape::Set(sql_type) => *sql_type,
            Shape::Record { .. } | Shape::Given => SqlType::Defined(DefinedType::RECORD),
        })
    }

    pub(crate) fn columns(&self) -> &[(&'static str, SqlType)] {
        match &self.shape {
            Shape::Record { columns, .. } => columns,
            _ => &[],
        }
    }

    /// The arguments with the types its parameters declare, and NULL for each one left out;
    /// `None` when an argument that must not be NULL is.
    fn arguments(&self, values: &[Value]) -> SqlResult<Option<Vec<Value>>> {
        if !self.takes(values.len()) {
            return Err(self.undefined(&values.iter().map(Value::sql_type).collect::<Vec<_>>()));
        }
        if !self.takes_nulls && values.iter().any(Value::is_null) {
            return Ok(None);
        }
        let mut typed = Vec::with_capacity(self.parameters.len().max(values.len()));
        for (at, value) in values.iter().enumerate() {
            let declared = self
                .parameters
                .get(at)
                .or(self.parameters.last())
                .and_then(|parameter| parameter.sql_type);
            typed.push(match declared {
                Some(sql_type) if !value.is_null() && value.sql_type() != Some(sql_type) => {
                    convert(value.clone(), sql_type, Conversion::Explicit)?
                }
                _ => value.clone(),
            });
        }
        while typed.len() < self.parameters.len()
            && !self
                .parameters
                .get(typed.len())
                .is_some_and(|parameter| parameter.variadic)
        {
            typed.push(Value::Null);
        }
        Ok(Some(typed))
    }

    fn missing(&self) -> SqlError {
        SqlError::not_supported(format!("the function {}() is not supported yet", self.name))
    }

    fn value(&self, values: &[Value]) -> SqlResult<Value> {
        let Some(values) = self.arguments(values)? else {
            return Ok(Value::Null);
        };
        crate::transaction_ids::function(self.name, &values)
            .or_else(|| crate::log_functions::function(self.name, &values))
            .or_else(|| crate::replication_slots::function(self.name, &values))
            .or_else(|| crate::replication_origins::function(self.name, &values))
            .or_else(|| crate::usage_functions::function(self.name, &values))
            .or_else(|| crate::cancel::function(self.name, &values))
            .or_else(|| crate::type_functions::input_function(self.name, &values))
            .or_else(|| crate::xml_functions::declared_function(self.name, &values))
            .or_else(|| crate::server_files::function(self.name, &values))
            .or_else(|| crate::statistics_functions::function(self.name, &values))
            .or_else(|| crate::ssl_information::function(self.name, &values))
            .or_else(|| crate::xml2::function(self.name, &values))
            .or_else(|| crate::text_search_catalog::function(self.name, &values))
            .or_else(|| crate::large_objects::declared_function(self.name, &values))
            .or_else(|| crate::pg_catalog::object_function(self.name, &values))
            .unwrap_or_else(|| Err(self.missing()))
    }

    fn records(&self, values: &[Value]) -> SqlResult<Vec<Vec<Value>>> {
        let Some(values) = self.arguments(values)? else {
            return Ok(match &self.shape {
                Shape::Record {
                    columns,
                    many: false,
                } => vec![vec![Value::Null; columns.len()]],
                _ => Vec::new(),
            });
        };
        if crate::constraints::current_dialect() == Dialect::Sqlite {
            return Ok(crate::sqlite_pragmas::loaded_rows(self.name));
        }
        if self.reads_store {
            return crate::extension_functions::rows(self.name, &values);
        }
        crate::log_functions::rows(self.name, &values)
            .or_else(|| crate::replication_slots::rows(self.name, &values))
            .or_else(|| crate::replication_origins::rows(self.name, &values))
            .or_else(|| crate::usage_functions::rows(self.name, &values))
            .or_else(|| crate::session_views::rows(self.name).map(Ok))
            .or_else(|| crate::sign_in_rules::rows(self.name))
            .or_else(|| crate::type_functions::input_rows(self.name, &values))
            .or_else(|| crate::server_files::rows(self.name, &values))
            .or_else(|| crate::statistics_functions::rows(self.name, &values))
            .or_else(|| crate::ssl_information::rows(self.name))
            .or_else(|| crate::tablefunc::rows(self.name, &values))
            .or_else(|| crate::pg_catalog::server_relation_rows(self.name, &values))
            .unwrap_or_else(|| Err(self.missing()))
    }
}

/// The names and types of the fields the declared function `name` returns, in every dialect.
pub(crate) fn declared_columns(name: &str) -> Vec<(&'static str, SqlType)> {
    declared()
        .get(name)
        .map_or_else(Vec::new, |function| function.columns().to_vec())
}

/// The rows of the declared function `name` called without arguments, for the view over it.
pub(crate) fn rows_without_arguments(name: &str) -> SqlResult<Vec<Vec<Value>>> {
    declared()
        .get(name)
        .map_or_else(|| Ok(Vec::new()), |function| function.records(&[]))
}

/// The value of the declared function `name` that returns one.
pub(crate) fn scalar(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let function = named(name)?;
    (matches!(function.shape, Shape::Scalar(_)) && !function.reads_store)
        .then(|| function.value(values))
}

/// The value of the declared function `name` that returns one and reads the database for it.
pub(crate) fn scalar_from_store(
    name: &str,
    values: &[Value],
    reader: Option<&dyn KeyValueRead>,
) -> Option<SqlResult<Value>> {
    let function = named(name)
        .filter(|function| function.reads_store && matches!(function.shape, Shape::Scalar(_)))?;
    Some(
        function
            .arguments(values)
            .and_then(|values| match (values, reader) {
                (None, _) => Ok(Value::Null),
                (Some(values), Some(reader)) => {
                    crate::extension_functions::value(name, &values, reader)
                }
                (Some(_), None) => Err(SqlError::not_supported(format!(
                    "{name}() reads the database, which an expression here cannot do"
                ))),
            }),
    )
}

/// The rows of the function `name` whose caller lists the columns, each value in the listed
/// type.
pub(crate) fn given_rows(
    name: &str,
    values: &[Value],
    types: &[SqlType],
    sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    let Some(function) = named(name) else {
        return Ok(());
    };
    if name == crate::native_tables::FUNCTION {
        return crate::native_tables::rows(values, sink);
    }
    let Some(values) = function.arguments(values)? else {
        return Ok(());
    };
    crate::extension_functions::given_rows(name, &values, types, sink)
}

/// The rows of the declared function `name`, each with its fields.
pub(crate) fn record_rows(
    name: &str,
    values: &[Value],
    sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> Option<SqlResult<()>> {
    let function = named(name)?;
    if matches!(function.shape, Shape::Scalar(_)) {
        return None;
    }
    Some(
        function
            .records(values)
            .and_then(|rows| rows.into_iter().try_for_each(sink)),
    )
}

/// The rows of the declared function `name` as single values: a record as one value.
pub(crate) fn value_rows(
    name: &str,
    values: &[Value],
    sink: &mut dyn FnMut(Value) -> SqlResult<()>,
) -> Option<SqlResult<()>> {
    let function = named(name)?;
    let is_record = matches!(function.shape, Shape::Record { .. });
    let names: Vec<String> = function
        .columns()
        .iter()
        .map(|(column, _)| (*column).to_owned())
        .collect();
    record_rows(name, values, &mut |mut row| {
        sink(if is_record {
            crate::records::record_value(crate::records::RECORD_OID, row, names.clone())
        } else {
            row.pop().unwrap_or(Value::Null)
        })
    })
}

/// Reads what a declared function needs from the store before its rows are made.
pub(crate) fn prepare(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<()> {
    if name == crate::native_tables::FUNCTION {
        return crate::native_tables::load(values, reader);
    }
    match named(name) {
        Some(function) if crate::constraints::current_dialect() == Dialect::Sqlite => {
            match function.arguments(values)? {
                Some(values) => crate::sqlite_pragmas::load(function.name, &values, reader),
                None => Ok(()),
            }
        }
        Some(function) if function.reads_store => match function.arguments(values)? {
            Some(values) => crate::extension_functions::load(function.name, &values, reader),
            None => Ok(()),
        },
        Some(function) if crate::replication_slots::reads_changes(function.name) => {
            match function.arguments(values)? {
                Some(values) => {
                    crate::replication_slots::load_changes(reader, function.name, &values)
                }
                None => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_declaration_reads_with_types_the_engine_knows() {
        let lines = DECLARATIONS.lines().filter(|line| !line.is_empty()).count();
        assert_eq!(
            every().count(),
            lines,
            "a line does not read, or two name one function"
        );
        for line in DECLARATIONS.lines() {
            let types = line
                .split(['(', ')', ',', ' '])
                .filter(|word| word.starts_with('_') || word.starts_with("pg_lsn"));
            assert!(
                may_be_declared(
                    line.trim_start_matches(['~', '!', '@'])
                        .split('(')
                        .next()
                        .unwrap()
                ),
                "{line}"
            );
            for word in types {
                let word = word.trim_end_matches(['?', '*']);
                if word.starts_with('_') {
                    assert!(type_called(word).is_some(), "{line}: {word}");
                }
            }
        }
    }
}
