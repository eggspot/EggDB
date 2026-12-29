use crate::args;
use crate::database::EggdbDb;
use crate::status::{EGGDB_ERR_IN_USE, EGGDB_ERR_INTERNAL, EGGDB_ERR_IO, Failure, guarded};
use crate::transaction::shared_database;
use eggdb::Database;
use eggdb::sql::{
    CancelSignal, CopyChannel, Dialect, OutputColumn, Parameter, QueryResult, Session, SqlResult,
    Store, Value,
};
use eggdb_pgwire::client::{Answer, CancelRequest, ClientError, PgClient, QueryRows};
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `eggdb_value.kind`: SQL's NULL; `data` is NULL.
pub const EGGDB_NULL: i32 = 0;
/// `eggdb_value.kind`: a boolean or an integer, in `integer`.
pub const EGGDB_INTEGER: i32 = 1;
/// `eggdb_value.kind`: a floating-point number, in `real`.
pub const EGGDB_REAL: i32 = 2;
/// `eggdb_value.kind`: any other value, as the dialect's clients print it, in `data`.
pub const EGGDB_TEXT: i32 = 3;
/// `eggdb_value.kind`: binary data (`bytea`, `BLOB`, `varbinary`), its bytes in `data`.
pub const EGGDB_BLOB: i32 = 4;

/// One value of a SQL result (`eggdb_value` in `eggdb.h`). Every value but NULL also has its
/// text, as the dialect's clients print it, in `data` (UTF-8 followed by a NUL byte not counted
/// in `len`); a BLOB's `data` is its bytes instead.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EggdbValue {
    /// `EGGDB_NULL`, `EGGDB_INTEGER`, `EGGDB_REAL`, `EGGDB_TEXT` or `EGGDB_BLOB`.
    pub kind: i32,
    /// The value of an `EGGDB_INTEGER` (1 and 0 for booleans), else 0.
    pub integer: i64,
    /// The value of an `EGGDB_REAL`, else 0.
    pub real: f64,
    /// The text or the bytes; NULL for SQL's NULL.
    pub data: *const u8,
    /// The length of `data` in bytes.
    pub len: usize,
}

/// One parameter of [`eggdb_sql_execute_with_parameters`] (`eggdb_parameter` in `eggdb.h`):
/// the value in text form, as the dialect reads a literal of the placeholder's type (`42`,
/// `2.5`, `2026-10-30`, `\x0001` for PostgreSQL's `bytea`), or SQL's NULL.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EggdbParameter {
    /// The value's UTF-8 text, `len` bytes, not NUL-terminated; NULL for SQL's NULL.
    pub text: *const u8,
    /// The length of `text` in bytes; 0 with NULL.
    pub len: usize,
}

/// The result of one SQL statement (`eggdb_result` in `eggdb.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct EggdbResult {
    /// The command tag, such as `"SELECT 2"` or `"INSERT 0 1"`.
    pub tag: *const c_char,
    /// The number of columns; 0 for a statement that returns no rows.
    pub column_count: usize,
    /// The columns' names, `column_count` of them.
    pub column_names: *const *const c_char,
    /// The number of rows.
    pub row_count: usize,
    /// The values, row by row: `row_count × column_count` of them.
    pub values: *const EggdbValue,
}

pub(crate) type SqlSession = Session<'static>;

const OID_BOOL: u32 = 16;
const OID_BYTEA: u32 = 17;
const OID_INT8: u32 = 20;
const OID_INT2: u32 = 21;
const OID_INT4: u32 = 23;
const OID_OID: u32 = 26;
const OID_FLOAT4: u32 = 700;
const OID_FLOAT8: u32 = 701;

#[derive(Debug, Clone, Copy)]
struct PendingValue {
    kind: i32,
    integer: i64,
    real: f64,
    text: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy)]
struct PendingResult {
    tag: usize,
    first_name: usize,
    column_count: usize,
    first_value: usize,
    row_count: usize,
}

#[derive(Debug, Default)]
pub(crate) struct ResultBatch {
    bytes: Vec<u8>,
    name_offsets: Vec<usize>,
    pending_values: Vec<PendingValue>,
    pending_results: Vec<PendingResult>,
    names: Vec<*const c_char>,
    values: Vec<EggdbValue>,
    results: Vec<EggdbResult>,
}

pub(crate) fn kind_and_number(value: &Value) -> (i32, i64, f64) {
    match value {
        Value::Null => (EGGDB_NULL, 0, 0.0),
        Value::Boolean(flag) => (EGGDB_INTEGER, i64::from(*flag), 0.0),
        Value::SmallInt(number) => (EGGDB_INTEGER, i64::from(*number), 0.0),
        Value::Integer(number) => (EGGDB_INTEGER, i64::from(*number), 0.0),
        Value::BigInt(number) => (EGGDB_INTEGER, *number, 0.0),
        Value::Oid(number) => (EGGDB_INTEGER, i64::from(*number), 0.0),
        Value::Real(number) => (EGGDB_REAL, 0, f64::from(*number)),
        Value::Double(number) => (EGGDB_REAL, 0, *number),
        Value::Bytea(_) => (EGGDB_BLOB, 0, 0.0),
        _ => (EGGDB_TEXT, 0, 0.0),
    }
}

fn published_value(base: *const u8, pending: &PendingValue) -> EggdbValue {
    EggdbValue {
        kind: pending.kind,
        integer: pending.integer,
        real: pending.real,
        data: pending
            .text
            .map_or(std::ptr::null(), |(start, _)| base.wrapping_add(start)),
        len: pending.text.map_or(0, |(_, len)| len),
    }
}

pub(crate) fn remote_kind(type_oid: u32) -> i32 {
    match type_oid {
        0 => EGGDB_NULL,
        OID_BOOL | OID_INT2 | OID_INT4 | OID_INT8 | OID_OID => EGGDB_INTEGER,
        OID_FLOAT4 | OID_FLOAT8 => EGGDB_REAL,
        OID_BYTEA => EGGDB_BLOB,
        _ => EGGDB_TEXT,
    }
}

impl ResultBatch {
    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
        self.name_offsets.clear();
        self.pending_values.clear();
        self.pending_results.clear();
        self.names.clear();
        self.values.clear();
        self.results.clear();
    }

    fn keep(&mut self, bytes: &[u8]) -> (usize, usize) {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(bytes);
        self.bytes.push(0);
        (start, bytes.len())
    }

    fn add_value(&mut self, value: &Value, column: &OutputColumn, dialect: Dialect) {
        let (kind, integer, real) = kind_and_number(value);
        let text = match value {
            Value::Null => None,
            Value::Bytea(bytes) => Some(self.keep(bytes)),
            _ => {
                let printed = dialect
                    .value_text_typed(value, column.sql_type)
                    .unwrap_or_default();
                Some(self.keep(printed.as_bytes()))
            }
        };
        self.pending_values.push(PendingValue {
            kind,
            integer,
            real,
            text,
        });
    }

    fn add_remote_value(&mut self, text: Option<&str>, type_oid: u32) {
        let Some(text) = text else {
            self.pending_values.push(PendingValue {
                kind: EGGDB_NULL,
                integer: 0,
                real: 0.0,
                text: None,
            });
            return;
        };
        let (kind, integer, real, bytes) = match type_oid {
            OID_BOOL => (
                EGGDB_INTEGER,
                i64::from(text == "t"),
                0.0,
                text.as_bytes().to_vec(),
            ),
            OID_INT2 | OID_INT4 | OID_INT8 | OID_OID => match text.parse::<i64>() {
                Ok(number) => (EGGDB_INTEGER, number, 0.0, text.as_bytes().to_vec()),
                Err(_) => (EGGDB_TEXT, 0, 0.0, text.as_bytes().to_vec()),
            },
            OID_FLOAT4 | OID_FLOAT8 => match text.parse::<f64>() {
                Ok(number) => (EGGDB_REAL, 0, number, text.as_bytes().to_vec()),
                Err(_) => (EGGDB_TEXT, 0, 0.0, text.as_bytes().to_vec()),
            },
            OID_BYTEA => match hex_bytes(text) {
                Some(bytes) => (EGGDB_BLOB, 0, 0.0, bytes),
                None => (EGGDB_TEXT, 0, 0.0, text.as_bytes().to_vec()),
            },
            _ => (EGGDB_TEXT, 0, 0.0, text.as_bytes().to_vec()),
        };
        let kept = self.keep(&bytes);
        self.pending_values.push(PendingValue {
            kind,
            integer,
            real,
            text: Some(kept),
        });
    }

    fn add_remote_bytes(&mut self, value: Option<&[u8]>, type_oid: u32, is_binary: bool) {
        let Some(bytes) = value else {
            return self.add_remote_value(None, type_oid);
        };
        let Some(value) = is_binary.then(|| binary_value(bytes, type_oid)).flatten() else {
            return self.add_remote_value(Some(&String::from_utf8_lossy(bytes)), type_oid);
        };
        let (kind, integer, real) = kind_and_number(&value);
        let text = match &value {
            Value::Bytea(bytes) => self.keep(bytes),
            other => self.keep(other.to_text().unwrap_or_default().as_bytes()),
        };
        self.pending_values.push(PendingValue {
            kind,
            integer,
            real,
            text: Some(text),
        });
    }

    fn add_answered(&mut self, result: &AnsweredRows) {
        let (tag, _) = self.keep(result.tag.as_bytes());
        let first_name = self.name_offsets.len();
        for column in &result.columns {
            let (name, _) = self.keep(column.as_bytes());
            self.name_offsets.push(name);
        }
        let first_value = self.pending_values.len();
        let column_count = result.columns.len();
        let row_count = if column_count == 0 {
            0
        } else {
            result.rows.len()
        };
        for row in result.rows.iter().take(row_count) {
            for column in 0..column_count {
                let type_oid = result.types.get(column).copied().unwrap_or(0);
                let is_binary = result.binary.get(column).copied().unwrap_or(false);
                let value = row.get(column).and_then(Option::as_deref);
                self.add_remote_bytes(value, type_oid, is_binary);
            }
        }
        self.pending_results.push(PendingResult {
            tag,
            first_name,
            column_count,
            first_value,
            row_count,
        });
    }

    pub(crate) fn add_remote(&mut self, result: &QueryRows) {
        let (tag, _) = self.keep(result.tag.as_bytes());
        let first_name = self.name_offsets.len();
        for column in &result.columns {
            let (name, _) = self.keep(column.as_bytes());
            self.name_offsets.push(name);
        }
        let first_value = self.pending_values.len();
        let column_count = result.columns.len();
        let row_count = if column_count == 0 {
            0
        } else {
            result.rows.len()
        };
        for row in result.rows.iter().take(row_count) {
            for column in 0..column_count {
                let text = row.get(column).and_then(Option::as_deref);
                let type_oid = result.column_types.get(column).copied().unwrap_or(0);
                self.add_remote_value(text, type_oid);
            }
        }
        self.pending_results.push(PendingResult {
            tag,
            first_name,
            column_count,
            first_value,
            row_count,
        });
    }

    pub(crate) fn add(&mut self, result: &QueryResult, dialect: Dialect) {
        let (tag, _) = self.keep(result.tag.as_bytes());
        let columns = result.columns.as_deref().unwrap_or_default();
        let first_name = self.name_offsets.len();
        for column in columns {
            let (name, _) = self.keep(column.name.as_bytes());
            self.name_offsets.push(name);
        }
        let first_value = self.pending_values.len();
        let row_count = if columns.is_empty() {
            0
        } else {
            result.rows.len()
        };
        for row in result.rows.iter().take(row_count) {
            for (index, column) in columns.iter().enumerate() {
                match row.get(index) {
                    Some(value) => self.add_value(value, column, dialect),
                    None => self.add_value(&Value::Null, column, dialect),
                }
            }
        }
        self.pending_results.push(PendingResult {
            tag,
            first_name,
            column_count: columns.len(),
            first_value,
            row_count,
        });
    }

    pub(crate) fn publish(&mut self) -> (*const EggdbResult, usize) {
        let base = self.bytes.as_ptr();
        self.names.extend(
            self.name_offsets
                .iter()
                .map(|&offset| base.wrapping_add(offset).cast::<c_char>()),
        );
        self.values.extend(
            self.pending_values
                .iter()
                .map(|pending| published_value(base, pending)),
        );
        let names = self.names.as_ptr();
        let values = self.values.as_ptr();
        self.results
            .extend(self.pending_results.iter().map(|pending| EggdbResult {
                tag: base.wrapping_add(pending.tag).cast::<c_char>(),
                column_count: pending.column_count,
                column_names: if pending.column_count == 0 {
                    std::ptr::null()
                } else {
                    names.wrapping_add(pending.first_name)
                },
                row_count: pending.row_count,
                values: if pending.column_count == 0 || pending.row_count == 0 {
                    std::ptr::null()
                } else {
                    values.wrapping_add(pending.first_value)
                },
            }));
        self.published()
    }

    pub(crate) fn published(&self) -> (*const EggdbResult, usize) {
        if self.results.is_empty() {
            return (std::ptr::null(), 0);
        }
        (self.results.as_ptr(), self.results.len())
    }

    pub(crate) fn set_local_row(
        &mut self,
        row: &[Value],
        columns: &[OutputColumn],
        dialect: Dialect,
    ) {
        self.clear();
        for (index, column) in columns.iter().enumerate() {
            match row.get(index) {
                Some(value) => self.add_value(value, column, dialect),
                None => self.add_value(&Value::Null, column, dialect),
            }
        }
        self.publish_row();
    }

    pub(crate) fn set_remote_row(&mut self, row: &[Option<String>], column_types: &[u32]) {
        self.clear();
        for (index, value) in row.iter().enumerate() {
            let type_oid = column_types.get(index).copied().unwrap_or(0);
            self.add_remote_value(value.as_deref(), type_oid);
        }
        self.publish_row();
    }

    pub(crate) fn set_binary_row(
        &mut self,
        row: &[Option<Vec<u8>>],
        column_types: &[u32],
        binary: &[bool],
    ) {
        self.clear();
        for (index, value) in row.iter().enumerate() {
            let type_oid = column_types.get(index).copied().unwrap_or(0);
            let is_binary = binary.get(index).copied().unwrap_or(false);
            self.add_remote_bytes(value.as_deref(), type_oid, is_binary);
        }
        self.publish_row();
    }

    fn publish_row(&mut self) {
        let base = self.bytes.as_ptr();
        self.values.extend(
            self.pending_values
                .iter()
                .map(|pending| published_value(base, pending)),
        );
    }

    pub(crate) fn row_values(&self) -> &[EggdbValue] {
        &self.values
    }

    pub(crate) fn row_bytes(&self, column: usize) -> Option<&[u8]> {
        let (start, len) = self.pending_values.get(column)?.text?;
        self.bytes.get(start..start.checked_add(len)?)
    }
}

/// The columns whose values are asked for in binary: numbers, truth values and byte strings,
/// which then need no digits read or written on the way.
pub(crate) fn binary_columns(types: &[u32]) -> Vec<bool> {
    types
        .iter()
        .map(|oid| {
            matches!(
                *oid,
                OID_BOOL
                    | OID_BYTEA
                    | OID_INT2
                    | OID_INT4
                    | OID_INT8
                    | OID_OID
                    | OID_FLOAT4
                    | OID_FLOAT8
            )
        })
        .collect()
}

fn binary_value(bytes: &[u8], type_oid: u32) -> Option<Value> {
    Some(match type_oid {
        OID_BOOL => Value::Boolean(bytes.first()? != &0),
        OID_BYTEA => Value::Bytea(bytes.to_vec()),
        OID_INT2 => Value::SmallInt(i16::from_be_bytes(bytes.try_into().ok()?)),
        OID_INT4 => Value::Integer(i32::from_be_bytes(bytes.try_into().ok()?)),
        OID_INT8 => Value::BigInt(i64::from_be_bytes(bytes.try_into().ok()?)),
        OID_OID => Value::Oid(u32::from_be_bytes(bytes.try_into().ok()?)),
        OID_FLOAT4 => Value::Real(f32::from_be_bytes(bytes.try_into().ok()?)),
        OID_FLOAT8 => Value::Double(f64::from_be_bytes(bytes.try_into().ok()?)),
        _ => return None,
    })
}

/// A statement's rows as the server sent them.
#[derive(Debug, Default)]
struct AnsweredRows {
    tag: String,
    columns: Vec<String>,
    types: Vec<u32>,
    binary: Vec<bool>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
}

fn answered_rows(client: &mut PgClient) -> Result<Vec<AnsweredRows>, ClientError> {
    let mut current = AnsweredRows::default();
    let mut results = Vec::new();
    loop {
        match client.next_answer()? {
            Answer::Columns {
                names,
                types,
                binary,
            } => {
                current.columns = names;
                current.types = types;
                current.binary = binary;
            }
            Answer::Row(row) => current.rows.push(
                row.into_iter()
                    .map(|value| value.map(String::into_bytes))
                    .collect(),
            ),
            Answer::BinaryRow(row) => current.rows.push(row),
            Answer::Complete(tag) => {
                current.tag = tag;
                results.push(std::mem::take(&mut current));
            }
            Answer::Ready => return Ok(results),
        }
    }
}

fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("\\x")?;
    if digits.len() % 2 != 0 {
        return None;
    }
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(digits.get(at..at + 2)?, 16).ok())
        .collect()
}

pub(crate) enum Backend {
    Local {
        session: Box<SqlSession>,
        store: Arc<Store<'static>>,
        database: Arc<Database>,
        functions: crate::functions::DefinedFunctions,
    },
    Remote(Box<RemoteSession>),
    MySql(Box<crate::text_backend::MySqlRemote>),
}

const BROKEN_CONNECTION: &str = "the connection to the server broke during an earlier call; close this session with eggdb_sql_close and connect again";

pub(crate) struct RemoteSession {
    client: PgClient,
    broken: bool,
    statements_to_close: Vec<String>,
}

impl RemoteSession {
    pub(crate) fn client(&mut self) -> Result<&mut PgClient, Failure> {
        if self.broken {
            return Err(Failure::new(EGGDB_ERR_IO, BROKEN_CONNECTION));
        }
        Ok(&mut self.client)
    }

    pub(crate) fn ready_client(&mut self) -> Result<&mut PgClient, Failure> {
        if self.broken {
            return Err(Failure::new(EGGDB_ERR_IO, BROKEN_CONNECTION));
        }
        while let Some(name) = self.statements_to_close.pop() {
            match self.client.close_statement(&name) {
                Ok(()) | Err(ClientError::Server { .. }) => {}
                Err(error) => return Err(self.failed(error)),
            }
        }
        Ok(&mut self.client)
    }

    pub(crate) fn failed(&mut self, error: ClientError) -> Failure {
        if !matches!(error, ClientError::Server { .. }) {
            self.broken = true;
        }
        remote_failure(error)
    }

    pub(crate) fn close_later(&mut self, statement: String) {
        self.statements_to_close.push(statement);
    }
}

enum Canceller {
    Local(CancelSignal),
    Remote(Option<CancelRequest>),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Holder {
    Stepping(u64),
    Copy(u64),
}

/// A SQL session (`eggdb_sql` in `eggdb.h`): on a database opened in the process, from
/// [`eggdb_sql_open`], or on an EggDB server, from [`eggdb_sql_connect`]; closed by
/// [`eggdb_sql_close`]. Outside a `BEGIN` block each statement is its own transaction; a block
/// holds the database's one write transaction until `COMMIT` or `ROLLBACK`. One call at a time
/// may use it and the statements and copies made on it, from any thread; [`eggdb_sql_cancel`]
/// is the one call that may come from another thread meanwhile. While a statement steps
/// through its rows or a `COPY` is open, other calls that run statements on the session fail
/// with `EGGDB_ERR_IN_USE`.
pub struct EggdbSql {
    canceller: Canceller,
    open_statements: AtomicUsize,
    running: std::sync::atomic::AtomicBool,
    state: UnsafeCell<SessionState>,
}

pub(crate) struct SessionState {
    pub(crate) backend: Backend,
    results: ResultBatch,
    holder: Option<Holder>,
    handles_made: u64,
}

impl std::fmt::Debug for EggdbSql {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EggdbSql")
            .field(
                "on_a_server",
                &matches!(self.canceller, Canceller::Remote(_)),
            )
            .field(
                "open_statements",
                &self.open_statements.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

impl EggdbSql {
    fn new(backend: Backend) -> Self {
        let canceller = match &backend {
            Backend::Local { session, .. } => Canceller::Local(session.cancel_signal()),
            Backend::Remote(remote) => Canceller::Remote(remote.client.cancel_request()),
            Backend::MySql(_) => Canceller::Remote(None),
        };
        Self {
            canceller,
            open_statements: AtomicUsize::new(0),
            running: std::sync::atomic::AtomicBool::new(false),
            state: UnsafeCell::new(SessionState {
                backend,
                results: ResultBatch::default(),
                holder: None,
                handles_made: 0,
            }),
        }
    }

    pub(crate) fn statement_prepared(&self) {
        self.open_statements.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn statement_finalized(&self) {
        let _ = self
            .open_statements
            .try_update(Ordering::AcqRel, Ordering::Acquire, |open| {
                open.checked_sub(1)
            });
    }
}

impl SessionState {
    /// The functions defined on an embedded session (D1266).
    pub(crate) fn defined_functions(
        &mut self,
    ) -> Result<&mut crate::functions::DefinedFunctions, Failure> {
        match &mut self.backend {
            Backend::Local { functions, .. } => Ok(functions),
            _ => Err(Failure::invalid_argument(
                "functions are defined on an embedded session; a server session runs the server's own",
            )),
        }
    }
}

pub(crate) unsafe fn session_state<'a>(
    sql: *mut EggdbSql,
    what: &str,
) -> Result<&'a mut SessionState, Failure> {
    // SAFETY: eggdb.h asks for a live SQL session handle.
    let sql: &'a EggdbSql = unsafe { args::handle(sql, what) }?;
    if sql.running.load(Ordering::Acquire) {
        return Err(Failure::new(
            EGGDB_ERR_IN_USE,
            "the session is running an asynchronous call; wait for its callback",
        ));
    }
    // SAFETY: eggdb.h lets one call at a time use a session, its statements and its copies,
    // so no other reference to the state is live; eggdb_sql_cancel, the one call allowed
    // alongside, reads only `canceller`, outside the cell.
    Ok(unsafe { &mut *sql.state.get() })
}

/// The state of a session an asynchronous call owns (D1347): `session_state` refuses everyone
/// else until the call's callback.
///
/// # Safety
/// `sql` is a live handle whose `running` flag this call set, so no other call reaches the state.
pub(crate) unsafe fn owned_session_state<'a>(sql: &'a EggdbSql) -> &'a mut SessionState {
    // SAFETY: the asynchronous call set `running`, which keeps every other call out of the cell until it clears it.
    unsafe { &mut *sql.state.get() }
}

impl EggdbSql {
    pub(crate) fn claim_for_asynchronous_call(&self) -> Result<(), Failure> {
        self.running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| {
                Failure::new(
                    EGGDB_ERR_IN_USE,
                    "the session is running an asynchronous call; wait for its callback",
                )
            })
    }

    pub(crate) fn release_after_asynchronous_call(&self) {
        self.running.store(false, Ordering::Release);
    }
}

impl SessionState {
    pub(crate) fn run_for_asynchronous_call(
        &mut self,
        text: &str,
        parameters: Option<&[Parameter]>,
    ) -> Result<(*const EggdbResult, usize), Failure> {
        self.run(text, parameters)
    }
}

fn dialect_named(name: Option<&str>) -> Result<Dialect, Failure> {
    let Some(name) = name else {
        return Ok(Dialect::default());
    };
    Dialect::named(name).ok_or_else(|| {
        let known: Vec<&str> = Dialect::accepted_names().collect();
        Failure::invalid_argument(format!(
            "unknown SQL dialect \"{name}\"; use one of {}",
            known.join(", ")
        ))
    })
}

/// Opens a SQL session on the database in `dialect` (`"postgresql"`, `"mysql"`, `"sqlite"`,
/// `"oracle"` or `"sqlserver"`; NULL: PostgreSQL's) and puts its handle in `*sql` (NULL on
/// failure). Every dialect works on the same tables.
///
/// # Safety
/// `db` is a handle from `eggdb_open`, `dialect` NULL or a NUL-terminated string, and `sql`
/// points to writable memory for one handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eggdb_sql_open(
    db: *mut EggdbDb,
    dialect: *const c_char,
    sql: *mut *mut EggdbSql,
) -> c_int {
    guarded(|| {
        // SAFETY: eggdb.h asks for writable memory for one handle at `sql`.
        unsafe { args::write(sql, std::ptr::null_mut(), "sql") }?;
        // SAFETY: eggdb.h asks for a live handle from eggdb_open.
        let db = unsafe { args::handle(db, "db") }?;
        // SAFETY: eggdb.h asks for NULL or a NUL-terminated dialect name.
        let dialect = dialect_named(unsafe { args::optional_text(dialect, "dialect") }?)?;
        let (database, database_ref) = shared_database(&db.database);
        let store = Arc::new(database_ref.sql_store());
        // SAFETY: the reference points into the Arc's allocation, which never moves and lives
        // while the handle's `store` clone does; the handle drops `session`, its only user,
        // before `store` (field order).
        let store_ref: &'static Store<'static> = unsafe { &*Arc::as_ptr(&store) };
        let session = store_ref.session(dialect);
        let handle = args::give(EggdbSql::new(Backend::Local {
            session: Box::new(session),
            store,
            database,
            functions: Arc::default(),
        }));
        // SAFETY: as for the first write to `sql`.
        unsafe { args::write(sql, handle, "sql") }
    })
}

impl SessionState {
    pub(crate) fn ensure_free(&self) -> Result<(), Failure> {
        match self.holder {
            None => Ok(()),
            Some(Holder::Stepping(_)) => Err(Failure::new(
                EGGDB_ERR_IN_USE,
                "a prepared statement is still stepping through its rows on this session; step it to its end or reset it with eggdb_stmt_reset first",
            )),
            Some(Holder::Copy(_)) => Err(Failure::new(
                EGGDB_ERR_IN_USE,
                "a COPY is still open on this session; end it with eggdb_copy_end or free it with eggdb_copy_free first",
            )),
        }
    }

    pub(crate) fn hold(&mut self, holder: Holder) {
        self.holder = Some(holder);
    }

    pub(crate) fn release(&mut self, holder: Holder) {
        let held_by_it = match (self.holder, holder) {
            (Some(Holder::Stepping(held)), Holder::Stepping(releasing))
            | (Some(Holder::Copy(held)), Holder::Copy(releasing)) => held == releasing,
            _ => false,
        };
        if held_by_it {
            self.holder = None;
        }
    }

    pub(crate) fn next_handle_id(&mut self) -> u64 {
        self.handles_made = self.handles_made.wrapping_add(1);
        self.handles_made
    }

    pub(crate) fn remote(&mut self) -> Result<&mut RemoteSession, Failure> {
        match &mut self.backend {
            Backend::Remote(remote) => Ok(&mut **remote),
            Backend::Local { .. } | Backend::MySql(_) => Err(Failure::new(
                EGGDB_ERR_INTERNAL,
                "a handle that reads from a server is used on a session in the process",
            )),
        }
    }

    pub(crate) fn parts(&mut self) -> (&mut Backend, &mut ResultBatch) {
        (&mut self.backend, &mut self.results)
    }

    fn run(
        &mut self,
        text: &str,
        parameters: Option<&[Parameter]>,
    ) -> Result<(*const EggdbResult, usize), Failure> {
        self.ensure_free()?;
        run_on(&mut self.backend, &mut self.results, text, parameters, None)
    }

    pub(crate) fn run_statement_into(
        &mut self,
        batch: &mut ResultBatch,
        text: &str,
        remote_statement: Option<(&str, &[bool])>,
        parameters: &[Parameter],
    ) -> Result<(*const EggdbResult, usize), Failure> {
        self.ensure_free()?;
        match (&mut self.backend, remote_statement) {
            (Backend::Remote(remote), Some((name, binary))) => {
                batch.clear();
                let bound = text_values(parameters);
                let started = remote
                    .ready_client()?
                    .start_prepared_in_formats(name, &bound, binary);
                started.map_err(|error| remote.failed(error))?;
                let answered = answered_rows(remote.client()?);
                let gathered = answered.map_err(|error| remote.failed(error))?;
                for result in &gathered {
                    batch.add_answered(result);
                }
                Ok(batch.publish())
            }
            (backend, _) => run_on(backend, batch, text, Some(parameters), None),
        }
    }

    pub(crate) fn run_copy_into(
        &mut self,
        batch: &mut ResultBatch,
        text: &str,
        copy: &mut dyn CopyChannel,
    ) -> Result<(*const EggdbResult, usize), Failure> {
        self.ensure_free()?;
        run_on(&mut self.backend, batch, text, None, Some(copy))
    }
}

pub(crate) fn text_values(parameters: &[Parameter]) -> Vec<Option<&[u8]>> {
    parameters
        .iter()
        .map(|value| value.value.as_deref().map(str::as_bytes))
        .collect()
}

pub(crate) fn gather_local(
    session: &mut SqlSession,
    functions: &crate::functions::DefinedFunctions,
    text: &str,
    parameters: Option<&[Parameter]>,
    copy: Option<&mut dyn CopyChannel>,
) -> Result<Vec<QueryResult>, Failure> {
    eggdb::sql::with_native_functions(functions, || {
        gather_local_now(session, text, parameters, copy)
    })
}

fn gather_local_now(
    session: &mut SqlSession,
    text: &str,
    parameters: Option<&[Parameter]>,
    copy: Option<&mut dyn CopyChannel>,
) -> Result<Vec<QueryResult>, Failure> {
    session.cancel_signal().clear();
    let mut gathered: Vec<QueryResult> = Vec::new();
    let mut on_result = |result: QueryResult| {
        gathered.push(result);
        true
    };
    let ran: SqlResult<()> = match (parameters, copy) {
        (Some(values), Some(copy)) => {
            session.execute_prepared_with_copy(text, values, &mut on_result, copy)
        }
        (Some(values), None) => session.execute_prepared(text, values, &mut on_result),
        (None, Some(copy)) => session.execute_with_copy(text, &mut on_result, copy),
        (None, None) => session.execute_while(text, &mut on_result),
    };
    ran.map_err(|error| Failure::sql(&error))?;
    Ok(gathered)
}

pub(crate) fn run_on(
    backend: &mut Backend,
    batch: &mut ResultBatch,
    text: &str,
    parameters: Option<&[Parameter]>,
    copy: Option<&mut dyn CopyChannel>,
) -> Result<(*const EggdbResult, usize), Failure> {
    batch.clear();
    match backend {
        Backend::Local {
            session, functions, ..
        } => {
            let gathered = gather_local(session, functions, text, parameters, copy)?;
            let dialect = session.dialect();
            for result in &gathered {
                batch.add(result, dialect);
            }
        }
        Backend::Remote(remote) => {
            if copy.is_some() {
                return Err(Failure::new(
                    EGGDB_ERR_INTERNAL,
                    "a COPY on a server session goes through the copy sub-protocol, not a query",
                ));
            }
            let answered = match parameters {
                Some(values) => {
                    let bound = text_values(values);
                    remote.ready_client()?.execute_with_parameters(text, &bound)
                }
                None => remote.ready_client()?.simple_query(text),
            };
            let gathered = answered.map_err(|error| remote.failed(error))?;
            for result in &gathered {
                batch.add_remote(result);
            }
        }
        Backend::MySql(remote) => {
            if copy.is_some() {
                return Err(Failure::invalid_argument(
                    "COPY is not available on a mysql:// session; use LOAD DATA or INSERT",
                ));
            }
            for result in &remote.run(text, parameters)? {
                batch.add_remote(result);
            }
        }
    }
    Ok(batch.publish())
}

pub(crate) unsafe fn parameters(
    given: *const EggdbParameter,
    count: usize,
) -> Result<Vec<Parameter>, Failure> {
    if count == 0 {
        return Ok(Vec::new());
    }
    if given.is_null() {
        return Err(Failure::invalid_argument(format!(
            "parameters is NULL but parameter_count is {count}; pass an array of {count} eggdb_parameter, or a count of 0"
        )));
    }
    if count > isize::MAX as usize / std::mem::size_of::<EggdbParameter>() {
        return Err(Failure::invalid_argument(format!(
            "parameter_count is {count}, more than any array can hold"
        )));
    }
    // SAFETY: eggdb.h asks for `count` initialized eggdb_parameter at a non-NULL, aligned
    // `given` that stay unchanged during the call; the array's size fits an isize.
    let given = unsafe { std::slice::from_raw_parts(given, count) };
    let mut converted = Vec::with_capacity(count);
    for (index, parameter) in given.iter().enumerate() {
        let what = format!("parameter {}", index + 1);
        // SAFETY: eggdb.h asks for NULL or `len` readable bytes at each parameter's `text`.
        let bytes = unsafe { args::optional_bytes(parameter.text, parameter.len, &what) }?;
        let value = match bytes {
            None => None,
            Some(bytes) => Some(
                std::str::from_utf8(bytes)
                    .map_err(|_| {
                        Failure::invalid_argument(format!(
                            "{what} is not UTF-8; parameters are text in UTF-8"
                        ))
                    })?
                    .to_owned(),
            ),
        };
        converted.push(Parameter {
            declared_type: None,
            value,
        });
    }
    Ok(converted)
}

/// Runs every statement in `text` (UTF-8, separated by semicolons) in order and puts their
/// results in `*results`, one per statement, and their number in `*count`. The results belong
/// to the session and stay valid until its next `eggdb_sql_execute`,
/// `eggdb_sql_execute_with_parameters`, `eggdb_sql_copy_in` or `eggdb_sql_close`. It stops at
/// the first statement that fails, with `EGGDB_ERR_SQL`, its message from `eggdb_last_error` and its SQLSTATE from
/// `eggdb_last_sqlstate`; the statements before it keep their effects, committed outside a
/// block and pending inside one, and no results are given.
///
/// # Safety
/// `sql` is a handle from `eggdb_sql_open` used by this call alone, `text` a NUL-terminated
/// string, and `results` and `count` point to writable memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eggdb_sql_execute(
    sql: *mut EggdbSql,
    text: *const c_char,
    results: *mut *const EggdbResult,
    count: *mut usize,
) -> c_int {
    guarded(|| {
        // SAFETY: eggdb.h asks for writable memory for one pointer at `results`.
        unsafe { args::write(results, std::ptr::null(), "results") }?;
        // SAFETY: eggdb.h asks for writable memory for one size_t at `count`.
        unsafe { args::write(count, 0, "count") }?;
        // SAFETY: eggdb.h asks for a live SQL session handle used by this call alone.
        let state = unsafe { session_state(sql, "sql") }?;
        // SAFETY: eggdb.h asks for a NUL-terminated statement text.
        let text = unsafe { args::text(text, "text") }?;
        let (published, len) = state.run(text, None)?;
        // SAFETY: as for the first write to `results`.
        unsafe { args::write(results, published, "results") }?;
        // SAFETY: as for the first write to `count`.
        unsafe { args::write(count, len, "count") }
    })
}

/// Runs the statements in `text` as `eggdb_sql_execute` does, with `parameter_count` values for
/// their placeholders (`$1` in PostgreSQL's and Oracle's dialects, `?` or `?1` in SQLite's and
/// MySQL's) given as text, so values never need quoting into the SQL. A parameter's type is
/// the one its place in the statement asks for.
///
/// # Safety
/// As for `eggdb_sql_execute`; `parameters` is NULL with a count of 0 or points to
/// `parameter_count` `eggdb_parameter`, each NULL or pointing to its `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eggdb_sql_execute_with_parameters(
    sql: *mut EggdbSql,
    text: *const c_char,
    parameters: *const EggdbParameter,
    parameter_count: usize,
    results: *mut *const EggdbResult,
    count: *mut usize,
) -> c_int {
    guarded(|| {
        // SAFETY: eggdb.h asks for writable memory for one pointer at `results`.
        unsafe { args::write(results, std::ptr::null(), "results") }?;
        // SAFETY: eggdb.h asks for writable memory for one size_t at `count`.
        unsafe { args::write(count, 0, "count") }?;
        // SAFETY: eggdb.h asks for a live SQL session handle used by this call alone.
        let state = unsafe { session_state(sql, "sql") }?;
        // SAFETY: eggdb.h asks for a NUL-terminated statement text.
        let text = unsafe { args::text(text, "text") }?;
        // SAFETY: eggdb.h asks for `parameter_count` parameters at `parameters`.
        let values = unsafe { self::parameters(parameters, parameter_count) }?;
        let (published, len) = state.run(text, Some(&values))?;
        // SAFETY: as for the first write to `results`.
        unsafe { args::write(results, published, "results") }?;
        // SAFETY: as for the first write to `count`.
        unsafe { args::write(count, len, "count") }
    })
}

fn remote_failure(error: ClientError) -> Failure {
    match error {
        ClientError::Server { code, message } => Failure::remote_sql(&code, &message),
        other => Failure::new(EGGDB_ERR_IO, other.to_string()),
    }
}

/// Connects to an EggDB server (or any server speaking PostgreSQL's protocol) at `url`, a
/// `postgresql://user:password@host:port/database?sslmode=...` URL, and puts a SQL session on
/// it in `*sql` (NULL on failure). The session works as one from [`eggdb_sql_open`]:
/// `eggdb_sql_execute` sends the simple query protocol, `eggdb_sql_execute_with_parameters`
/// the extended one with the parameters bound as text (`$1`, `$2` placeholders), and values
/// come back typed from the columns' types. Prepared statements are named statements on the
/// server, stepped rows are read from the connection as they are stepped, `COPY` uses the
/// copy sub-protocol piece by piece, and [`eggdb_sql_cancel`] sends a cancel request.
///
/// A `mysql://user@host:port/database` URL connects to a MySQL server (EggDB's own or any
/// other) over MySQL's text protocol instead, with the password from `MYSQL_PWD`: parameters
/// are sent inlined as escaped literals, values come back as text, and prepared statements,
/// `COPY` and cancel are refused for now.
///
/// # Safety
/// `url` is a NUL-terminated string and `sql` points to writable memory for one handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eggdb_sql_connect(url: *const c_char, sql: *mut *mut EggdbSql) -> c_int {
    guarded(|| {
        // SAFETY: eggdb.h asks for writable memory for one handle at `sql`.
        unsafe { args::write(sql, std::ptr::null_mut(), "sql") }?;
        // SAFETY: eggdb.h asks for a NUL-terminated URL.
        let url = unsafe { args::text(url, "url") }?;
        let handle = connected(url)?;
        // SAFETY: as for the first write to `sql`.
        unsafe { args::write(sql, handle, "sql") }
    })
}

/// A new session handle connected to the server at `url`, as `eggdb_sql_connect` makes one.
pub(crate) fn connected(url: &str) -> Result<*mut EggdbSql, Failure> {
    if crate::text_backend::is_mysql_url(url) {
        let remote = crate::text_backend::MySqlRemote::connect(url)?;
        return Ok(args::give(EggdbSql::new(Backend::MySql(Box::new(remote)))));
    }
    let options = eggdb_pgwire::client::parse_postgres_url_with_password(url)
        .map_err(Failure::invalid_argument)?;
    let client = PgClient::connect(&options).map_err(remote_failure)?;
    Ok(args::give(EggdbSql::new(Backend::Remote(Box::new(
        RemoteSession {
            client,
            broken: false,
            statements_to_close: Vec::new(),
        },
    )))))
}

impl EggdbSql {
    /// How many prepared statements and `COPY` handles still use the session.
    pub(crate) fn open_statements(&self) -> usize {
        self.open_statements.load(Ordering::Acquire)
    }
}

impl SessionState {
    /// Runs `text` on the session and drops its results, for the library's own housekeeping.
    pub(crate) fn run_quietly(&mut self, text: &str) -> Result<(), Failure> {
        self.run(text, None).map(drop)
    }

    /// Whether a server session lost its connection, so it is closed rather than reused.
    pub(crate) fn connection_broken(&self) -> bool {
        matches!(&self.backend, Backend::Remote(remote) if remote.broken)
    }
}

/// Ends the SQL session and frees its handle: an open `BEGIN` block is rolled back. NULL does
/// nothing. While statements prepared on it are not finalized it fails with `EGGDB_ERR_IN_USE`
/// and leaves the session open.
///
/// # Safety
/// `sql` is NULL or a handle from `eggdb_sql_open` not closed yet; unless the status is
/// `EGGDB_ERR_IN_USE`, it and its results must not be used afterwards, whatever the status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eggdb_sql_close(sql: *mut EggdbSql) -> c_int {
    guarded(|| {
        if sql.is_null() {
            return Ok(());
        }
        // SAFETY: eggdb.h asks for a live SQL session handle.
        let live = unsafe { args::handle(sql, "sql") }?;
        if live.running.load(Ordering::Acquire) {
            return Err(Failure::new(
                EGGDB_ERR_IN_USE,
                "the session is running an asynchronous call; close it after its callback",
            ));
        }
        let open = live.open_statements.load(Ordering::Acquire);
        if open > 0 {
            return Err(Failure::new(
                EGGDB_ERR_IN_USE,
                format!(
                    "{open} prepared statement(s) or COPY handle(s) still use this session; finalize them with eggdb_stmt_finalize and free them with eggdb_copy_free, then close it"
                ),
            ));
        }
        // SAFETY: the caller gives the handle up with this call (eggdb.h).
        let Some(handle) = (unsafe { args::take(sql) }) else {
            return Ok(());
        };
        let EggdbSql { state, .. } = *handle;
        let SessionState {
            backend, results, ..
        } = state.into_inner();
        drop(results);
        match backend {
            Backend::Local {
                session,
                store,
                database,
                functions,
            } => {
                let closed = session.close();
                drop(functions);
                drop(store);
                drop(database);
                closed.map(|_| ()).map_err(|error| Failure::sql(&error))
            }
            Backend::Remote(remote) => {
                remote.client.terminate();
                Ok(())
            }
            Backend::MySql(remote) => {
                drop(remote);
                Ok(())
            }
        }
    })
}

/// Cancels the statement the session is running, as PostgreSQL's cancel request does: it stops
/// at its next row (within ten milliseconds in `pg_sleep`) and its call returns `EGGDB_ERR_SQL`
/// with SQLSTATE `57014`, rolled back as any failing statement is. It may be called from any
/// thread while another thread runs `eggdb_sql_execute`, `eggdb_sql_execute_with_parameters`,
/// `eggdb_sql_copy_in`, `eggdb_stmt_execute`, `eggdb_stmt_step` or a `eggdb_copy_*` call on the
/// session. A cancel that comes while no statement runs does nothing: the session's next call
/// starts afresh. On a session from `eggdb_sql_connect` it sends the server a cancel request
/// over a new connection and returns once the server has read it; a server that gave the
/// connection no cancel key fails with `EGGDB_ERR_INVALID_ARGUMENT`, and one that cannot be
/// reached with `EGGDB_ERR_IO`.
///
/// # Safety
/// `sql` is a handle from `eggdb_sql_open` or `eggdb_sql_connect` that stays open during the
/// call (closing it on another thread at the same time is not allowed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn eggdb_sql_cancel(sql: *mut EggdbSql) -> c_int {
    guarded(|| {
        // SAFETY: eggdb.h asks for a live SQL session handle; this reads only `canceller`,
        // which no other call changes, so it may run beside the call using the session's state.
        let sql = unsafe { args::handle(sql, "sql") }?;
        match &sql.canceller {
            Canceller::Local(signal) => {
                signal.cancel();
                Ok(())
            }
            Canceller::Remote(Some(request)) => request.send().map_err(|error| {
                Failure::new(
                    EGGDB_ERR_IO,
                    format!("the cancel request did not reach the server: {error}"),
                )
            }),
            Canceller::Remote(None) => Err(Failure::invalid_argument(
                "the server gave this connection no cancel key (BackendKeyData), so its statements cannot be cancelled",
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        EGGDB_BLOB, EGGDB_INTEGER, EGGDB_NULL, EGGDB_REAL, EGGDB_TEXT, EggdbParameter,
        dialect_named, kind_and_number, parameters,
    };
    use eggdb::sql::{Dialect, Value};

    fn parameter(text: Option<&[u8]>) -> EggdbParameter {
        EggdbParameter {
            text: text.map_or(std::ptr::null(), <[u8]>::as_ptr),
            len: text.map_or(0, <[u8]>::len),
        }
    }

    #[test]
    fn parameters_become_text_values_or_null() {
        let given = [
            parameter(Some(b"42")),
            parameter(None),
            parameter(Some(b"")),
        ];
        // SAFETY: three parameters, each NULL or pointing to its bytes.
        let converted = unsafe { parameters(given.as_ptr(), given.len()) }
            .unwrap_or_else(|failure| panic!("{failure:?}"));
        let values: Vec<Option<&str>> = converted
            .iter()
            .map(|parameter| parameter.value.as_deref())
            .collect();
        assert_eq!(values, [Some("42"), None, Some("")]);
        assert!(
            converted
                .iter()
                .all(|parameter| parameter.declared_type.is_none())
        );
    }

    #[test]
    fn bad_parameters_are_refused() {
        // SAFETY: a count of 0 reads nothing.
        assert!(unsafe { parameters(std::ptr::null(), 0) }.is_ok_and(|none| none.is_empty()));
        // SAFETY: NULL with a count is refused before anything is read.
        assert!(unsafe { parameters(std::ptr::null(), 2) }.is_err());
        let not_utf8 = [parameter(Some(b"\xff"))];
        // SAFETY: one parameter pointing to its byte.
        assert!(unsafe { parameters(not_utf8.as_ptr(), 1) }.is_err());
        let null_with_length = [EggdbParameter {
            text: std::ptr::null(),
            len: 3,
        }];
        // SAFETY: a NULL text with a length is refused before it is read.
        assert!(unsafe { parameters(null_with_length.as_ptr(), 1) }.is_err());
    }

    #[test]
    fn values_get_the_kind_their_type_reads_as() {
        assert_eq!(kind_and_number(&Value::Null).0, EGGDB_NULL);
        assert_eq!(kind_and_number(&Value::Boolean(true)).1, 1);
        assert_eq!(
            kind_and_number(&Value::BigInt(-7)),
            (EGGDB_INTEGER, -7, 0.0)
        );
        assert_eq!(kind_and_number(&Value::Double(2.5)), (EGGDB_REAL, 0, 2.5));
        assert_eq!(kind_and_number(&Value::Text("x".into())).0, EGGDB_TEXT);
        assert_eq!(kind_and_number(&Value::Bytea(vec![1])).0, EGGDB_BLOB);
    }

    #[test]
    fn dialects_are_found_by_any_of_their_names() {
        assert_eq!(dialect_named(None).ok(), Some(Dialect::PostgreSql));
        assert_eq!(dialect_named(Some("SQLite")).ok(), Some(Dialect::Sqlite));
        assert_eq!(dialect_named(Some("tsql")).ok(), Some(Dialect::SqlServer));
        assert!(dialect_named(Some("cobol")).is_err());
    }
}
