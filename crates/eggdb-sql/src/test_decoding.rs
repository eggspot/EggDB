//! The text PostgreSQL's `test_decoding` output plugin writes for decoded transactions (#360),
//! which many tests and small consumers of logical decoding read. Written from the plugin's
//! documentation and the output shown there.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::logical_decoding::{DecodedChange, DecodedOperation, DecodedTransaction};
use crate::pg_keywords::quote_ident;
use crate::types::{Conversion, SqlType, Value, convert};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Options {
    transaction_ids: bool,
    skip_empty: bool,
    two_phase: bool,
}

fn switch(name: &str, value: &str) -> SqlResult<bool> {
    let read = convert(Value::Text(value.to_owned()), SqlType::Boolean, Conversion::Explicit);
    read.map(|value| matches!(value, Value::Boolean(true))).map_err(|_| {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("could not parse value \"{value}\" for parameter \"{name}\""),
        )
    })
}

impl Options {
    pub(crate) fn parse(given: &[(String, String)], two_phase: bool) -> SqlResult<Self> {
        let mut options = Self {
            transaction_ids: true,
            skip_empty: false,
            two_phase,
        };
        for (name, value) in given {
            match name.as_str() {
                "include-xids" => options.transaction_ids = switch(name, value)?,
                "skip-empty-xacts" => options.skip_empty = switch(name, value)?,
                "include-timestamp" => {
                    if switch(name, value)? {
                        return Err(SqlError::not_supported(
                            "changes are kept without their commit time, so include-timestamp cannot be on",
                        ));
                    }
                }
                "force-binary" | "only-local" | "include-rewrites" | "stream-changes" => {
                    switch(name, value)?;
                }
                _ => {
                    return Err(SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("option \"{name}\" = \"{value}\" is unknown"),
                    ));
                }
            }
        }
        Ok(options)
    }
}

fn literal(value: &Value) -> String {
    let Some(text) = value.to_text() else {
        return "null".to_owned();
    };
    match value.sql_type() {
        Some(
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt | SqlType::Real | SqlType::Double | SqlType::Numeric(_),
        ) => text,
        Some(SqlType::Boolean) => if matches!(value, Value::Boolean(true)) { "true" } else { "false" }.to_owned(),
        Some(sql_type) if matches!(sql_type.name().split('(').next(), Some("bit" | "bit varying")) => format!("B'{text}'"),
        _ if matches!(value, Value::Oid(_)) => text,
        _ => format!("'{}'", text.replace('\'', "''")),
    }
}

fn tuple(change: &DecodedChange, row: Option<&Vec<Value>>, only_keys: bool) -> String {
    let Some(row) = row else {
        return " (no-tuple-data)".to_owned();
    };
    let mut out = String::new();
    for (at, ((name, sql_type), value)) in change.columns.iter().zip(row).enumerate() {
        if only_keys && (!change.key_columns.contains(&at) || value.is_null()) {
            continue;
        }
        out.push(' ');
        out.push_str(&quote_ident(name));
        out.push('[');
        out.push_str(&sql_type.name());
        out.push_str("]:");
        out.push_str(&literal(value));
    }
    out
}

fn change_line(change: &DecodedChange) -> String {
    let relation = format!("table {}.{}:", quote_ident(&change.schema), quote_ident(&change.table));
    match change.operation {
        DecodedOperation::Insert => format!("{relation} INSERT:{}", tuple(change, change.after.as_ref(), false)),
        DecodedOperation::Update => {
            let key_of = |row: &Vec<Value>| -> Vec<Value> {
                change.key_columns.iter().filter_map(|at| row.get(*at).cloned()).collect()
            };
            let moved = match (&change.before, &change.after) {
                (Some(before), Some(after)) => key_of(before) != key_of(after),
                _ => false,
            };
            let new = tuple(change, change.after.as_ref(), false);
            if moved {
                let old = tuple(change, change.before.as_ref(), true);
                format!("{relation} UPDATE: old-key:{old} new-tuple:{new}")
            } else {
                format!("{relation} UPDATE:{new}")
            }
        }
        DecodedOperation::Delete if change.key_columns.is_empty() => format!("{relation} DELETE: (no-tuple-data)"),
        DecodedOperation::Delete => format!("{relation} DELETE:{}", tuple(change, change.before.as_ref(), true)),
        DecodedOperation::Truncate => format!("{relation} TRUNCATE: (no-flags)"),
    }
}

/// The lines of `transaction`, each with how far past its position it stands.
pub(crate) fn lines(transaction: &DecodedTransaction, options: &Options) -> SqlResult<Vec<(u64, String)>> {
    let messages: Vec<(u64, String)> = transaction
        .messages
        .iter()
        .map(|message| {
            (
                0,
                format!(
                    "message: transactional: {} prefix: {}, sz: {} content:{}",
                    u8::from(message.transactional),
                    message.prefix,
                    message.content.len(),
                    String::from_utf8_lossy(&message.content)
                ),
            )
        })
        .collect();
    if transaction.changes.is_empty() && transaction.messages.iter().all(|message| !message.transactional) {
        if !messages.is_empty() || options.skip_empty {
            return Ok(messages);
        }
    }
    let xid = transaction.lsn & u64::from(u32::MAX);
    let numbered = |word: &str| if options.transaction_ids { format!("{word} {xid}") } else { word.to_owned() };
    let mut out = Vec::with_capacity(transaction.changes.len() + messages.len() + 3);
    out.push((0, numbered("BEGIN")));
    out.extend(transaction.changes.iter().map(|change| (0, change_line(change))));
    out.extend(messages);
    match transaction.gid.as_deref().filter(|_| options.two_phase) {
        Some(gid) => {
            let named = |word: &str| {
                let shown = format!("{word} '{}'", gid.replace('\'', "''"));
                if options.transaction_ids { format!("{shown}, txid {xid}") } else { shown }
            };
            out.push((1, named("PREPARE TRANSACTION")));
            out.push((3, named("COMMIT PREPARED")));
        }
        None => out.push((1, numbered("COMMIT"))),
    }
    Ok(out)
}
