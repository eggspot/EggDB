use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::sync::OnceLock;

/// One call of `eggdb_foreign(source, query)`: the source's URL, what to read there, and the
/// role asking, `None` for a superuser.
#[derive(Debug, Clone, Copy)]
pub struct ForeignRequest<'a> {
    /// The source, a URL.
    pub source: &'a str,
    /// What to read there.
    pub query: &'a str,
    /// The role that called, or `None` when a superuser did.
    pub role: Option<&'a str>,
}

/// Why a foreign read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForeignFailure {
    /// The calling role may not read this source (SQLSTATE `42501`).
    Denied(String),
    /// The source could not be read (SQLSTATE `HV000`).
    Failed(String),
}

/// Reads a foreign source for `eggdb_foreign(source, query)`; each row goes to the sink as the
/// text of one JSON object, and the sink's error stops the read.
pub type ForeignSource = Box<
    dyn Fn(&ForeignRequest<'_>, &mut dyn FnMut(String) -> Result<(), String>) -> Result<(), ForeignFailure>
        + Send
        + Sync,
>;

static SOURCE: OnceLock<ForeignSource> = OnceLock::new();

/// What a session asks a [`RemoteConnector`] for: a connection it keeps.
#[derive(Clone, Copy)]
pub struct RemoteRequest<'a> {
    /// The server, a `postgresql://` URL without a password.
    pub source: &'a str,
    /// The password the statement gave, if any; it is never stored.
    pub password: Option<&'a str>,
    /// The role that asks, or `None` when a superuser does.
    pub role: Option<&'a str>,
}

impl std::fmt::Debug for RemoteRequest<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteRequest")
            .field("source", &self.source)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

/// What one statement returned on another server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteResult {
    /// The columns' names; none for a statement that returns no rows.
    pub columns: Vec<String>,
    /// The columns' type OIDs, in PostgreSQL's numbering.
    pub column_types: Vec<u32>,
    /// The rows, as text.
    pub rows: Vec<Vec<Option<String>>>,
    /// The command tag, such as `INSERT 0 1`.
    pub tag: String,
}

/// Why another server did not run a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteFailure {
    /// The calling role may not connect to this server.
    Denied(String),
    /// The server refused the statement; the connection goes on.
    Server {
        /// The SQLSTATE.
        code: String,
        /// The message.
        message: String,
    },
    /// The connection could not be made, or broke.
    Lost(String),
}

/// A `NOTIFY` another server sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNotification {
    /// The channel.
    pub channel: String,
    /// The backend that sent it.
    pub process_id: i32,
    /// Its payload.
    pub payload: String,
}

/// Cancels the statement a [`RemoteConnection`] runs; callable from any thread.
pub type RemoteCanceller = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

/// A connection to another PostgreSQL-compatible server, kept by a session.
pub trait RemoteConnection: Send {
    /// Runs `sql`, one or more statements, and returns what each returned.
    fn run(&mut self, sql: &str) -> Result<Vec<RemoteResult>, RemoteFailure>;
    /// What cancels a running statement; `None` when the server gave no key for it.
    fn canceller(&self) -> Option<RemoteCanceller>;
    /// Takes the notifications that arrived.
    fn notifications(&mut self) -> Vec<RemoteNotification>;
    /// Whether a transaction block is open.
    fn in_transaction(&self) -> bool;
    /// The process id of the server's backend, when it told one.
    fn backend_pid(&self) -> Option<i32>;
}

/// Connects to another server.
pub type RemoteConnector =
    Box<dyn Fn(&RemoteRequest<'_>) -> Result<Box<dyn RemoteConnection>, RemoteFailure> + Send + Sync>;

static CONNECTOR: OnceLock<RemoteConnector> = OnceLock::new();

/// Sets what `dblink` and writable foreign tables connect with. The first registration wins for
/// the life of the process; until one is set they answer SQLSTATE `0A000`.
pub fn set_remote_connector(connector: RemoteConnector) {
    let _ = CONNECTOR.set(connector);
}

const SESSION_SETUP: &str = "SET datestyle = 'ISO'; SET intervalstyle = 'postgres'; SET extra_float_digits = 3";

fn sources_are_off() -> SqlError {
    SqlError::not_supported(
        "foreign sources are off: the program running this SQL allows none (eggdb reads EGGDB_FOREIGN_SOURCES)",
    )
}

pub(crate) fn connect(source: &str, password: Option<&str>, role: Option<&str>) -> SqlResult<Box<dyn RemoteConnection>> {
    let connector = CONNECTOR.get().ok_or_else(sources_are_off)?;
    let refused = |failure: RemoteFailure| match failure {
        RemoteFailure::Denied(message) => {
            SqlError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to connect to {message}"))
                .with_hint("A superuser may use every allowed source; other roles only those whose EGGDB_FOREIGN_SOURCES entry names them.")
        }
        RemoteFailure::Server { message, .. } | RemoteFailure::Lost(message) => {
            SqlError::new(SqlState::from_text("08001").unwrap_or(SqlState::CONNECTION_FAILURE), "could not establish connection")
                .with_detail(message)
        }
    };
    let mut connection = connector(&RemoteRequest { source, password, role }).map_err(refused)?;
    connection.run(SESSION_SETUP).map_err(refused)?;
    Ok(connection)
}

const JSON_TYPES: [u32; 2] = [114, 3802];

/// A result's rows as the text of JSON objects, as `eggdb_foreign` returns them: JSON columns
/// as they are, every other value as a string.
pub fn rows_as_objects(result: &RemoteResult) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| {
            let mut text = String::from("{");
            for (at, value) in row.iter().enumerate() {
                if at > 0 {
                    text.push(',');
                }
                crate::json::write_string(result.columns.get(at).map_or("", String::as_str), &mut text);
                text.push(':');
                match value {
                    None => text.push_str("null"),
                    Some(value) if result.column_types.get(at).is_some_and(|kind| JSON_TYPES.contains(kind)) => {
                        text.push_str(value);
                    }
                    Some(value) => crate::json::write_string(value, &mut text),
                }
            }
            text.push('}');
            text
        })
        .collect()
}

/// Sets the process's reader of foreign sources. The first registration wins for the life of the
/// process. Until one is set, `eggdb_foreign` answers SQLSTATE `0A000`, so SQL reaches nothing
/// outside the database unless the program that runs it chose to allow it.
pub fn set_foreign_source(source: ForeignSource) {
    let _ = SOURCE.set(source);
}

/// Every row `query` returns at `source`, as JSON objects' text, read through the process's
/// foreign source reader as `eggdb_foreign` reads it, for `role` (`None` for a superuser).
/// Callable from several threads at once.
pub(crate) fn read_rows(source: &str, query: &str, role: Option<&str>) -> SqlResult<Vec<String>> {
    let Some(reader) = SOURCE.get() else {
        return Err(SqlError::not_supported(
            "foreign sources are off: the program running this SQL allows none (eggdb reads EGGDB_FOREIGN_SOURCES)",
        ));
    };
    let mut rows = Vec::new();
    let request = ForeignRequest { source, query, role };
    reader(&request, &mut |row| {
        rows.push(row);
        Ok(())
    })
    .map_err(|failure| match failure {
        ForeignFailure::Denied(message) => SqlError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to read {message}")),
        ForeignFailure::Failed(message) => SqlError::new(SqlState::FDW_ERROR, format!("eggdb_foreign({source}): {message}")),
    })?;
    Ok(rows)
}

pub(crate) fn foreign_type(types: &[Option<SqlType>]) -> SqlResult<SqlType> {
    match types {
        [source, query]
            if source.as_ref().is_none_or(|kind| kind.is_character())
                && query.as_ref().is_none_or(|kind| kind.is_character()) =>
        {
            Ok(SqlType::Json)
        }
        _ => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            "function eggdb_foreign takes a source and a query, both text",
        )),
    }
}

pub(crate) fn foreign_rows(
    values: &[Value],
    _: SqlType,
    sink: &mut crate::set_returning::RowSink<'_>,
) -> SqlResult<()> {
    let (Some(source), Some(query)) = (
        values.first().and_then(Value::to_text),
        values.get(1).and_then(Value::to_text),
    ) else {
        return Ok(());
    };
    if let Some(found) = crate::remote_links::of_session().remotes().read_in_transaction(&source, &query) {
        let results = found?;
        if let Some(result) = results.iter().rev().find(|result| !result.columns.is_empty()) {
            for row in rows_as_objects(result) {
                sink(Value::Json(row))?;
            }
        }
        return Ok(());
    }
    let role = crate::constraints::checked_role();
    let Some(reader) = SOURCE.get() else {
        return Err(SqlError::not_supported(
            "foreign sources are off: the program running this SQL allows none (eggdb reads EGGDB_FOREIGN_SOURCES)",
        ));
    };
    let mut failure = None;
    let request = ForeignRequest { source: &source, query: &query, role: role.as_deref() };
    let outcome = reader(&request, &mut |row| {
        sink(Value::Json(row)).map_err(|error| {
            let message = error.message().to_owned();
            failure = Some(error);
            message
        })
    });
    if let Some(error) = failure {
        return Err(error);
    }
    outcome.map_err(|failure| match failure {
        ForeignFailure::Denied(message) => SqlError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to read {message}"))
            .with_hint("A superuser may read every allowed source; other roles only those whose EGGDB_FOREIGN_SOURCES entry names them."),
        ForeignFailure::Failed(message) => SqlError::new(SqlState::FDW_ERROR, format!("eggdb_foreign({source}): {message}")),
    })
}
