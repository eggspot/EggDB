//! The functions of PostgreSQL's extensions that read the database, or another server, while a
//! statement runs (#360): tablefunc, pgstattuple, pgrowlocks, pg_freespacemap, pg_visibility,
//! pg_walinspect, dblink, postgres_fdw's own and xml2's `xpath_table`. A statement reads a
//! function's rows once, before it makes them, and keeps them until it ends, so a query that
//! goes through them in windows sends nothing twice.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::KeyValueRead;
use crate::types::{Conversion, SqlType, Value, convert, parse_input};
use std::cell::RefCell;
use std::rc::Rc;

const MOST_KEPT: usize = 32;

/// How rows whose columns the caller listed meet that list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fit {
    /// Missing columns are NULL, and values past the last one are left out.
    Padded,
    /// Another number of columns is this error.
    Exact(&'static str),
}

#[derive(Debug, Clone)]
pub(crate) struct FunctionRows {
    pub(crate) rows: Vec<Vec<Value>>,
    pub(crate) fit: Fit,
}

impl From<Vec<Vec<Value>>> for FunctionRows {
    fn from(rows: Vec<Vec<Value>>) -> Self {
        Self { rows, fit: Fit::Padded }
    }
}

struct Loaded {
    name: String,
    values: Vec<Value>,
    found: Rc<FunctionRows>,
}

thread_local! {
    static LOADED: RefCell<Vec<Loaded>> = const { RefCell::new(Vec::new()) };
}

/// Lets go of the rows this statement read.
pub(crate) fn forget_loaded() {
    LOADED.with(|loaded| loaded.borrow_mut().clear());
}

fn missing(name: &str) -> SqlError {
    SqlError::not_supported(format!("the function {name}() is not supported yet"))
}

/// Reads the rows a call of the function `name` returns, for [`rows`] and [`given_rows`].
pub(crate) fn load(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<()> {
    let found = crate::tablefunc::load(name, values, reader)
        .or_else(|| crate::storage_statistics::rows(name, values, reader).map(|rows| rows.map(FunctionRows::from)))
        .or_else(|| crate::wal_inspection::rows(name, values, reader).map(|rows| rows.map(FunctionRows::from)))
        .or_else(|| crate::remote_queries::load(name, values, reader))
        .or_else(|| crate::xml2::load(name, values, reader))
        .unwrap_or_else(|| Err(missing(name)))?;
    LOADED.with(|loaded| {
        let mut loaded = loaded.borrow_mut();
        loaded.retain(|kept| kept.name != name || kept.values != values);
        if loaded.len() >= MOST_KEPT {
            loaded.remove(0);
        }
        loaded.push(Loaded {
            name: name.to_owned(),
            values: values.to_vec(),
            found: Rc::new(found),
        });
    });
    Ok(())
}

fn loaded(name: &str, values: &[Value]) -> SqlResult<Rc<FunctionRows>> {
    LOADED
        .with(|loaded| {
            loaded
                .borrow()
                .iter()
                .find(|kept| kept.name == name && kept.values == values)
                .map(|kept| Rc::clone(&kept.found))
        })
        .ok_or_else(|| {
            SqlError::not_supported(format!("{name}() is not supported in this place"))
                .with_hint(format!("Call it in FROM: SELECT * FROM {name}(...)."))
        })
}

/// A value of the type a column has: from its text, as PostgreSQL's extensions pass it, when
/// the types differ.
fn in_type(value: &Value, sql_type: SqlType) -> SqlResult<Value> {
    if value.is_null() || value.sql_type() == Some(sql_type) {
        return Ok(value.clone());
    }
    match value.to_text() {
        Some(text) if !matches!(sql_type, SqlType::Text) => {
            parse_input(&text, sql_type).or_else(|error| convert(value.clone(), sql_type, Conversion::Assignment).map_err(|_| error))
        }
        text => Ok(text.map_or(Value::Null, Value::Text)),
    }
}

/// The rows [`load`] read for the function `name`, whose own declaration names its columns.
pub(crate) fn rows(name: &str, values: &[Value]) -> SqlResult<Vec<Vec<Value>>> {
    let columns = crate::server_functions::declared_columns(name);
    let found = loaded(name, values)?;
    if columns.is_empty() {
        return Ok(found.rows.clone());
    }
    found
        .rows
        .iter()
        .map(|row| {
            columns
                .iter()
                .enumerate()
                .map(|(at, (_, sql_type))| row.get(at).map_or(Ok(Value::Null), |value| in_type(value, *sql_type)))
                .collect()
        })
        .collect()
}

/// The rows [`load`] read for the function `name`, in the types its caller listed.
pub(crate) fn given_rows(
    name: &str,
    values: &[Value],
    types: &[SqlType],
    sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    let found = loaded(name, values)?;
    for row in &found.rows {
        if let Fit::Exact(message) = found.fit
            && row.len() != types.len()
        {
            return Err(SqlError::new(SqlState::DATATYPE_MISMATCH, message).with_detail(format!(
                "The query lists {} columns, and {name} returns {}.",
                types.len(),
                row.len()
            )));
        }
        sink(
            types
                .iter()
                .enumerate()
                .map(|(at, sql_type)| row.get(at).map_or(Ok(Value::Null), |value| in_type(value, *sql_type)))
                .collect::<SqlResult<_>>()?,
        )?;
    }
    Ok(())
}

/// The value of the function `name`, which returns one and reads the database for it.
pub(crate) fn value(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<Value> {
    crate::storage_statistics::value(name, values, reader)
        .or_else(|| crate::remote_queries::value(name, values, reader))
        .unwrap_or_else(|| Err(missing(name)))
}
