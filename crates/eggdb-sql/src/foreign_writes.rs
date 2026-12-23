//! Writes to foreign tables on PostgreSQL-compatible servers (#360): each row a statement gives
//! the table is written on its server at once, in the transaction [`crate::remote_links`] keeps
//! there until the local one ends.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign::RemoteResult;
use crate::foreign_tables::{ForeignServer, ForeignTable, current_user, is_true, option, server_named, source_quoted, table_named};
use crate::remote_links::{ForeignTarget, of_session};
use crate::schemas::base_name;
use crate::session::OutputColumn;
use crate::store::KeyValueRead;
use crate::string_functions::quote_literal;
use crate::types::{Value, parse_input};

pub(crate) const WRITE_FUNCTION: &str = "eggdb_foreign_write";
const WITHOUT_EQUALITY: [&str; 10] = ["json", "xml", "point", "box", "path", "polygon", "circle", "lseg", "line", "tsquery"];

struct Destination {
    server: ForeignServer,
    table: ForeignTable,
    relation: String,
}

impl Destination {
    fn of(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<Self>> {
        let Some(table) = table_named(reader, name)? else {
            return Ok(None);
        };
        let Some(server) = server_named(reader, &table.server)? else {
            return Err(SqlError::new(SqlState::UNDEFINED_OBJECT, format!("server \"{}\" does not exist", table.server)));
        };
        let remote = option(&table.options, "table_name").unwrap_or_else(|| base_name(name));
        let quoted = source_quoted(&server.source, remote);
        let relation = match option(&table.options, "schema_name") {
            Some(schema) => format!("{}.{quoted}", source_quoted(&server.source, schema)),
            None => quoted,
        };
        Ok(Some(Self { server, table, relation }))
    }

    /// Whether the option `name` allows what it names: the table's own setting, else its
    /// server's, else yes.
    fn allows(&self, name: &str) -> bool {
        option(&self.table.options, name).or_else(|| option(&self.server.options, name)).is_none_or(is_true)
    }

    fn run(&self, reader: &dyn KeyValueRead, sql: &str) -> SqlResult<Vec<RemoteResult>> {
        let role = current_user();
        let source = self.server.source_for(reader, &role)?;
        let user = self.server.user_for(reader, &role)?.unwrap_or(role);
        let target = ForeignTarget {
            server: self.server.name.clone(),
            user,
            source,
            keeps_connection: option(&self.server.options, "keep_connections").is_none_or(is_true),
        };
        let settings = crate::pg_catalog::statement_settings();
        let serializable = settings.get("transaction_isolation").is_ok_and(|level| level.eq_ignore_ascii_case("serializable"));
        of_session().remotes().run_in_transaction(&target, serializable, sql)
    }

    fn remote_name(&self, column: &str) -> String {
        let named = self.table.columns.iter().find(|known| known.name == column).map_or(column, |known| known.remote_name());
        source_quoted(&self.server.source, named)
    }

    fn compares_as_text(&self, column: &str) -> bool {
        self.table.columns.iter().find(|known| known.name == column).is_some_and(|known| {
            let written = known.type_text.trim().to_ascii_lowercase();
            WITHOUT_EQUALITY.contains(&written.as_str())
        })
    }

    fn is_key(&self, column: &str) -> bool {
        self.table.columns.iter().any(|known| known.name == column && known.is_key())
    }

    /// The condition that finds the one row on the server that reads as `old`: by the columns
    /// marked `key`, else by every column.
    fn condition(&self, columns: &[OutputColumn], old: &[Value]) -> String {
        let has_key = columns.iter().any(|column| self.is_key(&column.name));
        let parts: Vec<String> = columns
            .iter()
            .zip(old)
            .filter(|(column, _)| !has_key || self.is_key(&column.name))
            .map(|(column, value)| {
                let cast = if self.compares_as_text(&column.name) { "::text" } else { "" };
                format!("{}{cast} IS NOT DISTINCT FROM {}", self.remote_name(&column.name), literal(value))
            })
            .collect();
        format!(
            "ctid = (SELECT ctid FROM {} WHERE {} LIMIT 1 FOR UPDATE)",
            self.relation,
            parts.join(" AND ")
        )
    }

    fn returning(&self, columns: &[OutputColumn]) -> String {
        let names: Vec<String> = columns.iter().map(|column| self.remote_name(&column.name)).collect();
        names.join(", ")
    }
}

fn literal(value: &Value) -> String {
    value.to_text().map_or_else(|| "NULL".to_owned(), |text| quote_literal(&text))
}

fn refused(name: &str, what: &str) -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("foreign table \"{}\" does not allow {what}", base_name(name)),
    )
}

/// The row a statement's `RETURNING` answered, in the table's types; `None` when it changed
/// none.
fn returned(results: &[RemoteResult], columns: &[OutputColumn]) -> SqlResult<Option<Vec<Value>>> {
    let Some(row) = results.iter().rev().find(|result| !result.columns.is_empty()).and_then(|result| result.rows.first()) else {
        return Ok(None);
    };
    row.iter()
        .zip(columns)
        .map(|(value, column)| match (value, column.sql_type) {
            (None, _) => Ok(Value::Null),
            (Some(text), Some(sql_type)) => parse_input(text, sql_type),
            (Some(text), None) => Ok(Value::Text(text.clone())),
        })
        .collect::<SqlResult<Vec<Value>>>()
        .map(Some)
}

fn row_is_gone(name: &str) -> SqlError {
    SqlError::new(
        SqlState::SERIALIZATION_FAILURE,
        format!("the row of foreign table \"{}\" was changed on its server, or reads differently there", base_name(name)),
    )
    .with_hint("Declare the columns with the server's own types, or mark its key: ALTER FOREIGN TABLE ... ALTER COLUMN ... OPTIONS (ADD key 'true').")
}

/// Writes one row of the foreign table `name` on its server: an insert without `old`, a
/// delete without `new`, else an update. `new` becomes the row as the server keeps it. Answers
/// whether a row was written.
pub(crate) fn write_row(
    reader: &dyn KeyValueRead,
    name: &str,
    columns: &[OutputColumn],
    old: Option<&[Value]>,
    new: Option<&mut Vec<Value>>,
) -> SqlResult<bool> {
    let destination = Destination::of(reader, name)?
        .ok_or_else(|| SqlError::new(SqlState::UNDEFINED_TABLE, format!("foreign table \"{}\" does not exist", base_name(name))))?;
    if !destination.allows("updatable") {
        return Err(refused(
            name,
            match (old, &new) {
                (None, _) => "inserts",
                (_, Some(_)) => "updates",
                (_, None) => "deletes",
            },
        ));
    }
    let relation = &destination.relation;
    match (old, new) {
        (None, Some(new)) => {
            let names = destination.returning(columns);
            let values: Vec<String> = new.iter().map(literal).collect();
            let sql = format!("INSERT INTO {relation} ({names}) VALUES ({}) RETURNING {names}", values.join(", "));
            let Some(row) = returned(&destination.run(reader, &sql)?, columns)? else {
                return Ok(false);
            };
            *new = row;
        }
        (Some(old), Some(new)) => {
            let changes: Vec<String> = columns
                .iter()
                .zip(old.iter().zip(new.iter()))
                .filter(|(_, (before, after))| before != after)
                .map(|(column, (_, after))| format!("{} = {}", destination.remote_name(&column.name), literal(after)))
                .collect();
            if changes.is_empty() {
                return Ok(true);
            }
            let sql = format!(
                "UPDATE {relation} SET {} WHERE {} RETURNING {}",
                changes.join(", "),
                destination.condition(columns, old),
                destination.returning(columns)
            );
            *new = returned(&destination.run(reader, &sql)?, columns)?.ok_or_else(|| row_is_gone(name))?;
        }
        (Some(old), None) => {
            let sql = format!("DELETE FROM {relation} WHERE {}", destination.condition(columns, old));
            let results = destination.run(reader, &sql)?;
            if results.iter().any(|result| result.tag == "DELETE 0") {
                return Err(row_is_gone(name));
            }
        }
        (None, None) => {}
    }
    Ok(true)
}

/// Empties the foreign table `name` on its server; `false` when `name` is not a foreign table.
pub(crate) fn truncate(reader: &dyn KeyValueRead, name: &str, restart_identity: bool, cascade: bool) -> SqlResult<bool> {
    let Some(destination) = Destination::of(reader, name)? else {
        return Ok(false);
    };
    if !destination.server.is_postgresql() || option(&destination.table.options, "query").is_some() || !destination.allows("truncatable") {
        return Err(refused(name, "truncates"));
    }
    let sql = format!(
        "TRUNCATE {} {} IDENTITY {}",
        destination.relation,
        if restart_identity { "RESTART" } else { "CONTINUE" },
        if cascade { "CASCADE" } else { "RESTRICT" }
    );
    destination.run(reader, &sql)?;
    Ok(true)
}
