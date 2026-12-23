//! Trigger functions PostgreSQL has built in or ships in extensions (#360), run without a
//! routine of their own: `suppress_redundant_updates_trigger`, `tsvector_update_trigger`, spi's
//! `autoinc`, `insert_username`, `moddatetime` and `refint`, lo's `lo_manage`, tcn's
//! `triggered_change_notification`, and what writes foreign tables.

use super::TriggerTiming;
use super::body::BodyEnd;
use super::functions::FiredRow;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::schemas::base_name;
use crate::settings::Settings;
use crate::store::KeyValueWrite;
use crate::string_functions::quote_literal;
use crate::types::{Conversion, Value, convert};

const NAMES: [&str; 11] = [
    "suppress_redundant_updates_trigger",
    "tsvector_update_trigger",
    "tsvector_update_trigger_column",
    "autoinc",
    "insert_username",
    "moddatetime",
    "check_primary_key",
    "check_foreign_key",
    "lo_manage",
    "triggered_change_notification",
    crate::foreign_writes::WRITE_FUNCTION,
];

/// The function `written` names, with or without its schema.
pub(super) fn named(written: &str) -> Option<&'static str> {
    let name = base_name(written);
    let name = name.rsplit('.').next().unwrap_or(name);
    NAMES.into_iter().find(|known| *known == name)
}

fn misused(message: String) -> SqlError {
    SqlError::new(SqlState::from_text("39P01").unwrap_or(SqlState::TRIGGERED_ACTION_EXCEPTION), message)
}

/// The error for a function that needs a row, in a trigger that fires once per statement.
pub(super) fn needs_rows(name: &str) -> SqlError {
    misused(format!("{name}: must be fired for row"))
}

struct Change<'c, 'r> {
    name: &'static str,
    fired: &'c FiredRow<'r>,
    arguments: &'c [String],
}

impl Change<'_, '_> {
    fn requires(&self, timing: TriggerTiming, word: &str) -> SqlResult<()> {
        if self.fired.trigger.timing == timing {
            Ok(())
        } else {
            Err(misused(format!("{}: must be fired {word} event", self.name)))
        }
    }

    fn column(&self, name: &str) -> SqlResult<usize> {
        self.fired.columns.iter().position(|column| column.name == name).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("\"{}\" has no attribute \"{name}\"", base_name(self.fired.table)),
            )
        })
    }

    fn argument(&self, at: usize) -> SqlResult<&str> {
        self.arguments.get(at).map(String::as_str).ok_or_else(|| {
            SqlError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{}: too few arguments were given", self.name))
        })
    }

    fn assigned(&self, at: usize, value: Value) -> SqlResult<Value> {
        match self.fired.columns.get(at).and_then(|column| column.sql_type) {
            Some(sql_type) => convert(value, sql_type, Conversion::Assignment),
            None => Ok(value),
        }
    }
}

struct Database<'d> {
    writer: &'d mut dyn KeyValueWrite,
    tables: &'d mut TableCache,
    settings: &'d Settings,
}

impl Database<'_> {
    fn run(&mut self, text: &str) -> SqlResult<Vec<Vec<Value>>> {
        crate::plpgsql::run_statement(self.writer, self.tables, self.settings, text).map(|result| result.rows)
    }

    fn value(&mut self, text: &str) -> SqlResult<Value> {
        Ok(self.run(text)?.into_iter().next().and_then(|row| row.into_iter().next()).unwrap_or(Value::Null))
    }
}

fn condition<'v>(columns: &[String], values: impl IntoIterator<Item = &'v Value>) -> String {
    let parts: Vec<String> = columns
        .iter()
        .zip(values)
        .map(|(column, value)| match value.to_text() {
            Some(text) => format!("{column} = {}", quote_literal(&text)),
            None => format!("{column} IS NULL"),
        })
        .collect();
    parts.join(" AND ")
}

fn search_vector(change: &Change<'_, '_>, new: &mut [Value], configuration_in_column: bool) -> SqlResult<()> {
    let target = change.column(change.argument(0)?)?;
    let configuration = if configuration_in_column {
        let column = change.column(change.argument(1)?)?;
        new.get(column).and_then(Value::to_text).ok_or_else(|| {
            SqlError::new(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                format!("configuration column \"{}\" must not be null", change.arguments.get(1).map_or("", String::as_str)),
            )
        })?
    } else {
        let written = change.argument(1)?;
        if !written.contains('.') {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                format!("text search configuration name \"{written}\" must be schema-qualified"),
            ));
        }
        written.to_owned()
    };
    let mut texts = Vec::new();
    for column in change.arguments.get(2..).unwrap_or_default() {
        if let Some(text) = new.get(change.column(column)?).and_then(Value::to_text) {
            texts.push(text);
        }
    }
    let vector = crate::text_search::function(
        "to_tsvector",
        &[Value::Text(configuration.trim_start_matches("pg_catalog.").to_owned()), Value::Text(texts.join(" "))],
    )?;
    if let Some(slot) = new.get_mut(target) {
        *slot = change.assigned(target, vector)?;
    }
    Ok(())
}

fn numbered(change: &Change<'_, '_>, database: &mut Database<'_>, new: &mut [Value]) -> SqlResult<()> {
    let (pairs, rest) = change.arguments.as_chunks::<2>();
    if pairs.is_empty() || !rest.is_empty() {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("autoinc ({}): even number gt 0 of arguments was expected", base_name(change.fired.table)),
        ));
    }
    for [column, sequence] in pairs {
        let at = change.column(column)?;
        let has_number = new.get(at).and_then(Value::to_text).is_some_and(|text| text != "0");
        if has_number {
            continue;
        }
        let next = format!("SELECT nextval({})", quote_literal(sequence));
        let mut number = database.value(&next)?;
        if number.to_text().as_deref() == Some("0") {
            number = database.value(&next)?;
        }
        if let Some(slot) = new.get_mut(at) {
            *slot = change.assigned(at, number)?;
        }
    }
    Ok(())
}

fn stamped(change: &Change<'_, '_>, new: &mut [Value], value: Value) -> SqlResult<()> {
    if change.arguments.len() != 1 {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{} ({}): one argument was expected", change.name, base_name(change.fired.table)),
        ));
    }
    let at = change.column(change.argument(0)?)?;
    if let Some(slot) = new.get_mut(at) {
        *slot = change.assigned(at, value)?;
    }
    Ok(())
}

/// `check_primary_key(column, ..., table, key column, ...)`: the row must refer to one of
/// `table`.
fn check_primary_key(change: &Change<'_, '_>, database: &mut Database<'_>, new: &[Value]) -> SqlResult<()> {
    let count = change.arguments.len();
    if count.is_multiple_of(2) || count < 3 {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "check_primary_key: odd number of arguments should be specified",
        ));
    }
    let width = count / 2;
    let mut key = Vec::with_capacity(width);
    for column in change.arguments.get(..width).unwrap_or_default() {
        match new.get(change.column(column)?) {
            Some(value) if !value.is_null() => key.push(value),
            _ => return Ok(()),
        }
    }
    let table = change.argument(width)?;
    let columns = change.arguments.get(width + 1..).unwrap_or_default();
    let found = database.run(&format!("SELECT 1 FROM {table} WHERE {} LIMIT 1", condition(columns, key)))?;
    if found.is_empty() {
        return Err(SqlError::new(SqlState::TRIGGERED_DATA_CHANGE_VIOLATION, "tuple references non-existent key").with_detail(
            format!("Trigger \"{}\" found tuple referencing non-existent key in \"{table}\".", change.fired.trigger.name),
        ));
    }
    Ok(())
}

/// `check_foreign_key(tables, action, key column, ..., table, column, ...)`: what happens to
/// the rows of other tables that refer to a deleted or changed key.
fn check_foreign_key(change: &Change<'_, '_>, database: &mut Database<'_>, old: &[Value], new: Option<&[Value]>) -> SqlResult<()> {
    let malformed = |what: &str| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, format!("check_foreign_key: {what}"));
    let tables = change
        .argument(0)?
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|tables| (1..=change.arguments.len()).contains(tables))
        .ok_or_else(|| malformed("invalid number of references"))?;
    let action = change.argument(1)?.trim().to_ascii_lowercase();
    let others = change.arguments.len().saturating_sub(2 + tables);
    let width = others / (tables + 1);
    if width == 0 || !others.is_multiple_of(tables + 1) {
        return Err(malformed("invalid number of arguments for the references"));
    }
    let positions = change
        .arguments
        .iter()
        .skip(2)
        .take(width)
        .map(|column| change.column(column))
        .collect::<SqlResult<Vec<usize>>>()?;
    let key_of = |row: &[Value]| -> Vec<Value> {
        positions.iter().map(|at| row.get(*at).cloned().unwrap_or(Value::Null)).collect()
    };
    let old_key = key_of(old);
    if old_key.iter().any(Value::is_null) {
        return Ok(());
    }
    let new_key = new.map(key_of);
    if new_key.as_ref() == Some(&old_key) {
        return Ok(());
    }
    let references = change.arguments.get(2 + width..).unwrap_or_default();
    for reference in references.chunks_exact(width + 1) {
        let Some((table, columns)) = reference.split_first() else {
            continue;
        };
        let refers = condition(columns, &old_key);
        let set = |values: Vec<String>| {
            let changes: Vec<String> = columns.iter().zip(values).map(|(column, value)| format!("{column} = {value}")).collect();
            format!("UPDATE {table} SET {} WHERE {refers}", changes.join(", "))
        };
        match (action.chars().next(), &new_key) {
            (Some('r'), _) => {
                if !database.run(&format!("SELECT 1 FROM {table} WHERE {refers} LIMIT 1"))?.is_empty() {
                    return Err(SqlError::new(SqlState::TRIGGERED_DATA_CHANGE_VIOLATION, format!(
                        "\"{}\": tuple is referenced in \"{table}\"",
                        change.fired.trigger.name
                    )));
                }
            }
            (Some('c'), None) => {
                database.run(&format!("DELETE FROM {table} WHERE {refers}"))?;
            }
            (Some('c'), Some(key)) => {
                let values = key
                    .iter()
                    .map(|value| value.to_text().map_or_else(|| "NULL".to_owned(), |text| quote_literal(&text)))
                    .collect();
                database.run(&set(values))?;
            }
            (Some('s'), _) => {
                database.run(&set(vec!["NULL".to_owned(); width]))?;
            }
            _ => return Err(malformed(&format!("invalid action {action}"))),
        }
    }
    Ok(())
}

fn unlink_replaced(change: &Change<'_, '_>, database: &mut Database<'_>, old: &[Value], new: Option<&[Value]>) -> SqlResult<()> {
    let at = change.column(change.argument(0)?)?;
    let object = |row: &[Value]| row.get(at).and_then(Value::to_text).filter(|oid| oid != "0");
    let Some(before) = object(old) else {
        return Ok(());
    };
    if new.and_then(object).as_ref() == Some(&before) {
        return Ok(());
    }
    let oid = Value::Oid(before.parse().map_err(|_| {
        SqlError::new(SqlState::DATATYPE_MISMATCH, format!("lo_manage: \"{before}\" is not a large object's OID"))
    })?);
    crate::large_objects::call(database.writer, "lo_unlink", &[oid]).map(drop)
}

/// The notification `triggered_change_notification` sends: the table, `I`, `U` or `D`, and the
/// row's primary key.
fn notify_change(change: &Change<'_, '_>, database: &mut Database<'_>, old: Option<&[Value]>, new: Option<&[Value]>) -> SqlResult<()> {
    if change.arguments.len() > 1 {
        return Err(misused("triggered_change_notification: must not be called with more than one parameter".to_owned()));
    }
    let table = database.tables.table(&*database.writer, change.fired.table)?;
    let key = table.map(|table| table.primary_key.clone()).filter(|key| !key.is_empty()).ok_or_else(|| {
        misused("triggered_change_notification: must be called on a table with a primary key".to_owned())
    })?;
    let letter = match (old, new) {
        (None, _) => 'I',
        (Some(_), Some(_)) => 'U',
        (Some(_), None) => 'D',
    };
    let quoted = |text: &str, mark: char| format!("{mark}{}{mark}", text.replace(mark, &format!("{mark}{mark}")));
    let mut payload = format!("{},{letter}", quoted(base_name(change.fired.table), '"'));
    let row = old.or(new).unwrap_or_default();
    for at in key {
        let name = change.fired.columns.get(at).map_or("", |column| column.name.as_str());
        let value = row.get(at).and_then(Value::to_text).unwrap_or_default();
        payload.push_str(&format!(",{}={}", quoted(name, '"'), quoted(&value, '\'')));
    }
    let channel = change.arguments.first().map_or("tcn", String::as_str);
    crate::notifications::raise(channel, &payload)
}

/// Runs the built-in trigger function `name` for one row.
pub(super) fn run_row(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    name: &'static str,
    fired: &FiredRow<'_>,
    arguments: &[String],
    new: Option<&mut Vec<Value>>,
) -> SqlResult<BodyEnd> {
    let change = Change { name, fired, arguments };
    let old = fired.old;
    if name == crate::foreign_writes::WRITE_FUNCTION {
        change.requires(TriggerTiming::InsteadOf, "instead of the")?;
        let written = crate::foreign_writes::write_row(&*writer, fired.table, fired.columns, old, new)?;
        return Ok(if written { BodyEnd::Finished } else { BodyEnd::Ignored });
    }
    let mut database = Database { writer, tables, settings };
    match (name, new) {
        ("suppress_redundant_updates_trigger", Some(new)) => {
            change.requires(TriggerTiming::Before, "before")?;
            if old == Some(new.as_slice()) {
                return Ok(BodyEnd::Ignored);
            }
        }
        ("tsvector_update_trigger", Some(new)) => {
            change.requires(TriggerTiming::Before, "before")?;
            search_vector(&change, new, false)?;
        }
        ("tsvector_update_trigger_column", Some(new)) => {
            change.requires(TriggerTiming::Before, "before")?;
            search_vector(&change, new, true)?;
        }
        ("autoinc", Some(new)) => {
            change.requires(TriggerTiming::Before, "before")?;
            numbered(&change, &mut database, new)?;
        }
        ("insert_username", Some(new)) => {
            change.requires(TriggerTiming::Before, "before")?;
            stamped(&change, new, Value::Text(crate::foreign_tables::current_user()))?;
        }
        ("moddatetime", Some(new)) => {
            change.requires(TriggerTiming::Before, "before")?;
            let now = database.value("SELECT CURRENT_TIMESTAMP")?;
            stamped(&change, new, now)?;
        }
        ("check_primary_key", Some(new)) => check_primary_key(&change, &mut database, new)?,
        ("check_foreign_key", new) => {
            if let Some(old) = old {
                check_foreign_key(&change, &mut database, old, new.as_deref().map(Vec::as_slice))?;
            }
        }
        ("lo_manage", new) => {
            change.requires(TriggerTiming::Before, "before")?;
            if let Some(old) = old {
                unlink_replaced(&change, &mut database, old, new.as_deref().map(Vec::as_slice))?;
            }
        }
        ("triggered_change_notification", new) => {
            change.requires(TriggerTiming::After, "after")?;
            notify_change(&change, &mut database, old, new.as_deref().map(Vec::as_slice))?;
        }
        _ => return Err(misused(format!("{name}: cannot process DELETE events"))),
    }
    Ok(BodyEnd::Finished)
}
