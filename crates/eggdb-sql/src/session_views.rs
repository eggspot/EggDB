//! What a session holds open, for `pg_cursors` and `pg_prepared_statements` (#360). The session
//! publishes its prepared statements only for a statement that names one of those views.

use crate::types::Value;
use std::cell::RefCell;

/// A statement the session prepared, with `PREPARE` or through the protocol.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedListing {
    /// The name `EXECUTE` or a bind message uses.
    pub name: String,
    /// The text that was prepared.
    pub text: String,
    /// When, in microseconds since 2000.
    pub prepared_at: i64,
    /// The declared types of its parameters, as `format_type` writes them.
    pub parameter_types: Vec<String>,
    /// Whether `PREPARE` made it, and not the protocol.
    pub from_sql: bool,
    /// How many times it ran with the values of its parameters planned in.
    pub runs: u64,
}

thread_local! {
    static PREPARED: RefCell<Vec<PreparedListing>> = const { RefCell::new(Vec::new()) };
    static CHANNELS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The prepared statements the statement about to run may list.
pub(crate) fn publish(prepared: Vec<PreparedListing>) {
    PREPARED.with(|held| {
        let mut held = held.borrow_mut();
        if !(held.is_empty() && prepared.is_empty()) {
            *held = prepared;
        }
    });
}

/// The channels the session listens on, for `pg_listening_channels`.
pub(crate) fn publish_channels(channels: Vec<String>) {
    CHANNELS.with(|held| *held.borrow_mut() = channels);
}

/// Whether `word` names a view or function over the prepared statements.
pub(crate) fn lists_prepared(word: &str) -> bool {
    word.eq_ignore_ascii_case("pg_prepared_statements") || word.eq_ignore_ascii_case("pg_prepared_statement")
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn cursor_rows() -> Vec<Vec<Value>> {
    crate::portals::listed(|portal| {
        vec![
            text(&portal.name),
            text(&portal.statement),
            Value::Boolean(portal.holdable),
            Value::Boolean(false),
            Value::Boolean(portal.scroll.unwrap_or(true)),
            Value::TimestampTz(portal.opened_at),
        ]
    })
}

fn prepared_rows() -> Vec<Vec<Value>> {
    PREPARED.with(|held| {
        held.borrow()
            .iter()
            .map(|prepared| {
                vec![
                    text(&prepared.name),
                    text(&prepared.text),
                    Value::TimestampTz(prepared.prepared_at),
                    crate::pg_catalog::text_array(prepared.parameter_types.iter().map(String::as_str)),
                    Value::Null,
                    Value::Boolean(prepared.from_sql),
                    Value::BigInt(0),
                    Value::BigInt(i64::try_from(prepared.runs).unwrap_or(i64::MAX)),
                ]
            })
            .collect()
    })
}

/// The rows of `pg_cursor`, `pg_prepared_statement` and `pg_listening_channels`.
pub(crate) fn rows(name: &str) -> Option<Vec<Vec<Value>>> {
    match name {
        "pg_cursor" => Some(cursor_rows()),
        "pg_prepared_statement" => Some(prepared_rows()),
        "pg_listening_channels" => {
            Some(CHANNELS.with(|held| held.borrow().iter().map(|channel| vec![text(channel)]).collect()))
        }
        _ => None,
    }
}
