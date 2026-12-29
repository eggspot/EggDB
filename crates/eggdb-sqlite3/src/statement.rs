//! Prepared statements, `sqlite3_stmt`. A statement runs at its first step and keeps its rows
//! until it is reset, steps past the last or is finalized.

use crate::abi::{Destructor, as_int, bytes_in, c_api, live, put, release, text_in, units_of};
use crate::codes::*;
use crate::connection::{
    Held, LIMIT_LENGTH, LIMIT_SQL_LENGTH, LIMIT_VARIABLES, Sqlite3, Terms, enter,
};
use crate::declaration::declared_columns;
use crate::memory::copy_text;
use crate::scan::{self, Variables, quoted_name};
use crate::value::{Datum, HeldPointer, Sqlite3Value, datum_of, units_in, wide};
use eggdb::sql::{ColumnOrigin, OutputColumn, Value};
use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_uchar, c_uint, c_void};
use std::ops::Deref;
use std::time::Instant;

const STATUS_RUNS: usize = 6;
const STATUS_ROWS: usize = 4;
const STATUS_MEMORY: c_int = 99;

/// A text a C program may ask for in UTF-8 and in UTF-16.
#[derive(Debug, Default)]
struct Label {
    narrow: CString,
    wide: OnceCell<Vec<u16>>,
}

impl Label {
    fn new(text: &str) -> Self {
        Self {
            narrow: CString::new(text.replace('\0', "")).unwrap_or_default(),
            wide: OnceCell::new(),
        }
    }

    fn wide(&self) -> *const c_void {
        self.wide
            .get_or_init(|| wide(&self.narrow.to_string_lossy()))
            .as_ptr()
            .cast()
    }
}

/// Where a result column comes from, as labels.
#[derive(Debug, Default)]
struct Origin {
    database: Option<Label>,
    table: Option<Label>,
    column: Option<Label>,
    declared_type: Option<Label>,
}

#[derive(Debug, Default)]
struct Binding {
    datum: Datum,
    pointer: Option<HeldPointer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    OnRow,
    Done,
}

/// A prepared statement, `sqlite3_stmt`.
#[derive(Debug)]
pub struct Sqlite3Stmt {
    db: *mut Sqlite3,
    text: CString,
    sql: RefCell<String>,
    explain: Cell<c_int>,
    persistent: bool,
    normalized: OnceCell<CString>,
    variables: Variables,
    variable_names: Vec<Option<CString>>,
    bindings: RefCell<Vec<Binding>>,
    columns: RefCell<Vec<Label>>,
    origins: OnceCell<Vec<Origin>>,
    rows: RefCell<std::vec::IntoIter<Vec<Value>>>,
    row: RefCell<Box<[Sqlite3Value]>>,
    nothing: Sqlite3Value,
    state: Cell<State>,
    last: Cell<c_int>,
    counts: [Cell<c_int>; 10],
    began: Cell<Option<Instant>>,
    terms: Terms,
    is_ignored: bool,
}

/// A statement whose connection this thread holds for one call of the interface.
pub(crate) struct HeldStatement<'a> {
    statement: &'a Sqlite3Stmt,
    pub(crate) connection: Held<'a>,
}

impl Deref for HeldStatement<'_> {
    type Target = Sqlite3Stmt;

    fn deref(&self) -> &Sqlite3Stmt {
        self.statement
    }
}

/// # Safety
/// `statement` is NULL or a statement that is not finalized.
pub(crate) unsafe fn hold<'a>(statement: *mut Sqlite3Stmt) -> Option<HeldStatement<'a>> {
    // SAFETY: the caller passes NULL or a live statement.
    let statement = unsafe { statement.as_ref() }?;
    // SAFETY: a connection outlives its statements.
    let connection = unsafe { crate::connection::enter(statement.db) }?;
    Some(HeldStatement {
        statement,
        connection,
    })
}

macro_rules! statement {
    ($statement:expr, $otherwise:expr) => {{
        // SAFETY: the caller passes NULL or a statement it has not finalized.
        match unsafe { hold($statement) } {
            Some(statement) => statement,
            None => return $otherwise,
        }
    }};
}

fn labels(columns: &[OutputColumn]) -> Vec<Label> {
    columns
        .iter()
        .map(|column| Label::new(&column.name))
        .collect()
}

fn origin(found: Option<ColumnOrigin>) -> Origin {
    let Some(found) = found else {
        return Origin::default();
    };
    Origin {
        database: Some(Label::new(&found.database)),
        table: Some(Label::new(&found.table)),
        column: Some(Label::new(&found.column)),
        declared_type: found
            .declared_type
            .filter(|declared| !declared.is_empty())
            .map(|declared| Label::new(&declared)),
    }
}

/// How the text starts with `EXPLAIN`: 0 not at all, 1 so, 2 with `QUERY PLAN`; and where the
/// statement after it begins.
fn explains(text: &str) -> (c_int, usize) {
    let tokens = scan::tokens(text);
    let mut words = tokens
        .iter()
        .filter(|token| !matches!(token.kind, scan::Kind::Space | scan::Kind::Comment));
    let is = |token: Option<&scan::Token>, word: &str| {
        token.is_some_and(|token| text[token.place.clone()].eq_ignore_ascii_case(word))
    };
    let first = words.next();
    if !is(first, "explain") {
        return (0, first.map_or(0, |token| token.place.start));
    }
    let (second, third) = (words.next(), words.next());
    let start = |token: Option<&scan::Token>| token.map_or(text.len(), |token| token.place.start);
    if is(second, "query") && is(third, "plan") {
        (2, start(words.next()))
    } else {
        (1, start(second))
    }
}

/// What preparing the first statement of a text gives: the statement, none for a text without
/// one, and where the text after it begins.
pub(crate) struct Prepared {
    pub(crate) statement: Option<Box<Sqlite3Stmt>>,
    pub(crate) end: usize,
}

struct Described {
    columns: Vec<OutputColumn>,
    terms: Terms,
    is_ignored: bool,
}

fn missing_collation(message: &str) -> Option<&str> {
    let (_, name) = message.split_once("no such collation sequence: ")?;
    name.split_whitespace().next()
}

impl Sqlite3 {
    /// Asks the program for the collating sequence the last failure misses; `false` when it
    /// misses none, or nobody answers.
    fn defines_missing_collation(&self) -> bool {
        let message = self.message().to_string_lossy().into_owned();
        missing_collation(&message)
            .is_some_and(|name| crate::functions::ask_for_collation(self, name))
    }

    fn list_statements_for(&self, sql: &str) {
        if sql.to_ascii_lowercase().contains("sqlite_stmt") {
            crate::vtab::define_statement_table(self);
        }
    }

    fn describe_once(&self, sql: &str) -> Result<Vec<OutputColumn>, eggdb::sql::SqlError> {
        self.with_session(|session| session.describe(sql, &[]))
            .map(|description| description.columns.unwrap_or_default())
    }

    fn describe(&self, sql: &str) -> Result<Described, c_int> {
        if sql.to_ascii_lowercase().contains("carray") {
            crate::vtab::define_carray(self);
        }
        self.list_statements_for(sql);
        let mut outcome = self.describe_once(sql);
        if let Err(error) = &outcome
            && let Some(name) = missing_collation(error.message())
        {
            crate::functions::ask_for_collation(self, name);
            outcome = self.describe_once(sql);
        }
        if outcome.is_err() && crate::vtab::define_overloads(self, sql) {
            outcome = self.describe_once(sql);
        }
        let columns = outcome.map_err(|error| self.record_error(&error))?;
        let mut described = Described {
            columns,
            terms: Terms::default(),
            is_ignored: false,
        };
        if self.hooks.authorizes() {
            let facts = self
                .with_session(|session| session.statement_facts(sql, &[]))
                .map_err(|error| self.record_error(&error))?;
            for action in &facts.actions {
                match self.hooks.authorize(action) {
                    SQLITE_OK => {}
                    SQLITE_IGNORE if action.code == SQLITE_READ => {
                        let named = |part: &Option<String>| part.clone().unwrap_or_default();
                        described
                            .terms
                            .hidden
                            .push((named(&action.first), named(&action.second)));
                    }
                    SQLITE_IGNORE => described.is_ignored = true,
                    SQLITE_DENY => {
                        let message = match (&action.first, &action.second) {
                            (Some(table), Some(column)) if action.code == SQLITE_READ => {
                                format!("access to {table}.{column} is prohibited")
                            }
                            _ => "not authorized".to_owned(),
                        };
                        return Err(self.record(SQLITE_AUTH, &message));
                    }
                    _ => return Err(self.record(SQLITE_ERROR, "authorizer malfunction")),
                }
            }
        }
        Ok(described)
    }

    /// Prepares the first statement of `text`.
    pub(crate) fn prepare(&self, text: &str, flags: c_uint) -> Result<Prepared, c_int> {
        if text.len() > self.limit(LIMIT_SQL_LENGTH) {
            return Err(self.fail(SQLITE_TOOBIG));
        }
        let end = scan::first_statement_end(text);
        let sql = &text[..end];
        if !scan::has_statement(sql) {
            self.succeeded();
            return Ok(Prepared {
                statement: None,
                end,
            });
        }
        let variables = scan::variables(sql);
        if variables.names.len() > self.limit(LIMIT_VARIABLES) {
            return Err(self.record(SQLITE_ERROR, "too many SQL variables"));
        }
        let described = self.describe(sql)?;
        let variable_names = variables
            .names
            .iter()
            .map(|name| {
                name.as_ref()
                    .and_then(|name| CString::new(name.as_str()).ok())
            })
            .collect();
        let mut bindings = Vec::new();
        bindings.resize_with(variables.names.len(), Binding::default);
        let statement = Box::new(Sqlite3Stmt {
            db: self.as_pointer(),
            text: CString::new(sql).unwrap_or_default(),
            sql: RefCell::new(sql.to_owned()),
            explain: Cell::new(explains(sql).0),
            persistent: flags & 1 != 0,
            normalized: OnceCell::new(),
            variables,
            variable_names,
            bindings: RefCell::new(bindings),
            columns: RefCell::new(labels(&described.columns)),
            origins: OnceCell::new(),
            rows: RefCell::default(),
            row: RefCell::default(),
            nothing: Sqlite3Value::default(),
            state: Cell::new(State::Ready),
            last: Cell::new(SQLITE_OK),
            counts: Default::default(),
            began: Cell::new(None),
            terms: described.terms,
            is_ignored: described.is_ignored,
        });
        self.succeeded();
        Ok(Prepared {
            statement: Some(statement),
            end,
        })
    }

    fn keep(&self, statement: Box<Sqlite3Stmt>) -> *mut Sqlite3Stmt {
        let pointer = Box::into_raw(statement);
        self.statements.borrow_mut().push(pointer);
        pointer
    }
}

impl Sqlite3Stmt {
    fn width(&self) -> usize {
        self.columns.borrow().len()
    }

    fn end_row(&self) {
        self.row.take();
    }

    fn run(&self, connection: &Sqlite3) -> Result<(), c_int> {
        self.began.set(Some(Instant::now()));
        connection.hooks.starts(connection, self);
        self.counts[STATUS_RUNS].set(self.counts[STATUS_RUNS].get().saturating_add(1));
        if self.is_ignored {
            self.rows.take();
            return Ok(());
        }
        let parameters: Vec<_> = self
            .bindings
            .borrow()
            .iter()
            .map(|binding| binding.datum.to_parameter())
            .collect();
        let sql = self.sql.borrow().clone();
        let run = || connection.run(&sql, &parameters, &self.terms);
        let ran = match run() {
            Err(_) if connection.defines_missing_collation() => run(),
            ran => ran,
        };
        let result = ran?.into_iter().next_back();
        let (columns, rows) =
            result.map_or((None, Vec::new()), |result| (result.columns, result.rows));
        if let Some(columns) = columns {
            self.columns.replace(labels(&columns));
        }
        self.rows.replace(rows.into_iter());
        Ok(())
    }

    fn finish_run(&self, connection: &Sqlite3) {
        if let Some(began) = self.began.take() {
            connection.hooks.ends(connection, self, began.elapsed());
        }
    }

    /// Steps to the next row, running the statement first when it has not run.
    pub(crate) fn step(&self, connection: &Sqlite3) -> c_int {
        if self.state.get() != State::OnRow {
            self.end_row();
            connection.list_statements_for(&self.sql.borrow());
            if let Err(code) = self.run(connection) {
                self.state.set(State::Ready);
                self.last.set(code);
                self.finish_run(connection);
                return code;
            }
        }
        let next = self.rows.borrow_mut().next();
        let Some(next) = next else {
            self.end_row();
            self.state.set(State::Done);
            self.last.set(SQLITE_OK);
            self.finish_run(connection);
            connection.succeeded();
            return SQLITE_DONE;
        };
        self.counts[STATUS_ROWS].set(self.counts[STATUS_ROWS].get().saturating_add(1));
        self.row.replace(
            next.iter()
                .map(|value| Sqlite3Value::new(Datum::of(value)))
                .collect(),
        );
        self.state.set(State::OnRow);
        self.last.set(SQLITE_OK);
        connection.hooks.gives_row(connection, self);
        SQLITE_ROW
    }

    pub(crate) fn reset(&self, connection: &Sqlite3) -> c_int {
        self.end_row();
        self.rows.take();
        self.state.set(State::Ready);
        self.finish_run(connection);
        self.last.replace(SQLITE_OK)
    }

    /// The value of a column of the current row; NULL's, with the connection told of the wrong
    /// place, when there is none.
    fn value<T>(&self, column: c_int, read: impl FnOnce(&Sqlite3Value) -> T) -> T {
        let row = self.row.borrow();
        match usize::try_from(column).ok().and_then(|at| row.get(at)) {
            Some(value) => read(value),
            None => read(&self.nothing),
        }
    }

    pub(crate) fn texts(&self) -> Vec<Option<CString>> {
        self.row
            .borrow()
            .iter()
            .map(|value| {
                let datum = value.datum();
                let bytes = datum.bytes()?;
                let end = bytes
                    .iter()
                    .position(|&byte| byte == 0)
                    .unwrap_or(bytes.len());
                CString::new(&bytes[..end]).ok()
            })
            .collect()
    }

    pub(crate) fn column_names(&self) -> Vec<CString> {
        self.columns
            .borrow()
            .iter()
            .map(|label| label.narrow.clone())
            .collect()
    }

    pub(crate) fn sql_text(&self) -> &CStr {
        &self.text
    }

    /// The statement with its values in the place of its parameters.
    pub(crate) fn expanded(&self) -> String {
        let text = self.text.to_string_lossy();
        let bindings = self.bindings.borrow();
        let mut out = String::with_capacity(text.len());
        let mut from = 0;
        for variable in &self.variables.places {
            out.push_str(&text[from..variable.place.start]);
            match bindings.get(variable.slot) {
                Some(binding) => out.push_str(&binding.datum.literal()),
                None => out.push_str("NULL"),
            }
            from = variable.place.end;
        }
        out.push_str(&text[from..]);
        out
    }

    fn origins(&self, connection: &Sqlite3) -> &[Origin] {
        self.origins.get_or_init(|| {
            let sql = self.sql.borrow().clone();
            connection
                .with_session(|session| session.statement_facts(&sql, &[]))
                .map(|facts| facts.origins.into_iter().map(origin).collect())
                .unwrap_or_default()
        })
    }

    fn origin<T>(
        &self,
        connection: &Sqlite3,
        column: c_int,
        part: impl Fn(&Origin) -> Option<&Label>,
        read: impl Fn(&Label) -> *const T,
    ) -> *const T {
        usize::try_from(column)
            .ok()
            .and_then(|column| self.origins(connection).get(column))
            .and_then(|origin| part(origin))
            .map_or(std::ptr::null(), read)
    }

    fn bind(
        &self,
        connection: &Sqlite3,
        index: c_int,
        datum: Datum,
        pointer: Option<HeldPointer>,
    ) -> c_int {
        if self.state.get() == State::OnRow {
            return connection.record(
                SQLITE_MISUSE,
                "bind on a busy prepared statement: reset it first",
            );
        }
        let length = match &datum {
            Datum::Text(text) => text.len(),
            Datum::Blob(bytes) => bytes.len(),
            _ => 0,
        };
        if length > connection.limit(LIMIT_LENGTH) {
            return connection.fail(SQLITE_TOOBIG);
        }
        let mut bindings = self.bindings.borrow_mut();
        let slot = usize::try_from(index)
            .ok()
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| bindings.get_mut(index));
        let Some(slot) = slot else {
            drop(bindings);
            return connection.fail(SQLITE_RANGE);
        };
        let before = std::mem::replace(slot, Binding { datum, pointer });
        drop(bindings);
        drop(before);
        connection.succeeded()
    }
}

impl Drop for Sqlite3Stmt {
    fn drop(&mut self) {
        // SAFETY: the connection outlives its statements and is only read here.
        let Some(connection) = (unsafe { self.db.as_ref() }) else {
            return;
        };
        let address: *const Self = self;
        connection
            .statements
            .borrow_mut()
            .retain(|statement| !std::ptr::eq(*statement, address));
    }
}

fn bind(statement: *mut Sqlite3Stmt, index: c_int, datum: Datum) -> c_int {
    let statement = statement!(statement, SQLITE_MISUSE);
    statement.bind(&statement.connection, index, datum, None)
}

fn prepare(
    db: *mut Sqlite3,
    sql: *const c_char,
    length: c_int,
    flags: c_uint,
    statement: *mut *mut Sqlite3Stmt,
    tail: *mut *const c_char,
) -> c_int {
    if statement.is_null() {
        return SQLITE_MISUSE;
    }
    put!(statement, std::ptr::null_mut());
    let connection = enter!(db, SQLITE_MISUSE);
    let Some(bytes) = bytes_in!(sql, length) else {
        return connection.fail(SQLITE_MISUSE);
    };
    let bytes = bytes.split(|&byte| byte == 0).next().unwrap_or_default();
    let Ok(text) = std::str::from_utf8(bytes) else {
        return connection.record(SQLITE_ERROR, "the SQL text is not UTF-8");
    };
    let prepared = connection.prepare(text, flags);
    let end = match &prepared {
        Ok(prepared) => prepared.end,
        Err(_) => scan::first_statement_end(text),
    };
    // SAFETY: `end` lies within the text the caller passed.
    put!(tail, unsafe { sql.add(end) });
    match prepared {
        Ok(Prepared {
            statement: Some(made),
            ..
        }) => {
            put!(statement, connection.keep(made));
            SQLITE_OK
        }
        Ok(_) => SQLITE_OK,
        Err(code) => code,
    }
}

fn prepare16(
    db: *mut Sqlite3,
    sql: *const c_void,
    length: c_int,
    flags: c_uint,
    statement: *mut *mut Sqlite3Stmt,
    tail: *mut *const c_void,
) -> c_int {
    if statement.is_null() {
        return SQLITE_MISUSE;
    }
    put!(statement, std::ptr::null_mut());
    let connection = enter!(db, SQLITE_MISUSE);
    // SAFETY: the caller passes that many readable bytes or text that ends in a zero unit.
    let Some(units) = (unsafe { units_of(sql, i64::from(length)) }) else {
        return connection.fail(SQLITE_MISUSE);
    };
    let units = units.split(|&unit| unit == 0).next().unwrap_or_default();
    let text = String::from_utf16_lossy(units);
    let prepared = connection.prepare(&text, flags);
    let end = match &prepared {
        Ok(prepared) => prepared.end,
        Err(_) => scan::first_statement_end(&text),
    };
    let passed = text[..end].encode_utf16().count() * 2;
    // SAFETY: the statement's units lie within the text the caller passed.
    put!(tail, unsafe { sql.byte_add(passed) });
    match prepared {
        Ok(Prepared {
            statement: Some(made),
            ..
        }) => {
            put!(statement, connection.keep(made));
            SQLITE_OK
        }
        Ok(_) => SQLITE_OK,
        Err(code) => code,
    }
}

/// Text in one of SQLite's encodings.
pub(crate) fn text_datum(bytes: &[u8], encoding: c_int) -> Option<Datum> {
    let native = if cfg!(target_endian = "big") {
        SQLITE_UTF16BE
    } else {
        SQLITE_UTF16LE
    };
    Some(match encoding {
        SQLITE_UTF8 | SQLITE_UTF8_ZT => Datum::text_of(bytes),
        SQLITE_UTF16 | SQLITE_UTF16_ALIGNED => {
            Datum::text_of_units(&units_in(bytes, native == SQLITE_UTF16BE))
        }
        SQLITE_UTF16LE => Datum::text_of_units(&units_in(bytes, false)),
        SQLITE_UTF16BE => Datum::text_of_units(&units_in(bytes, true)),
        _ => return None,
    })
}

fn bind_bytes(
    statement: *mut Sqlite3Stmt,
    index: c_int,
    bytes: *const c_void,
    length: Option<i64>,
    destructor: Destructor,
    make: impl FnOnce(&[u8]) -> Option<Datum>,
) -> c_int {
    let code = match length {
        None => {
            let statement = statement!(statement, SQLITE_MISUSE);
            statement.connection.fail(SQLITE_TOOBIG)
        }
        Some(length) => match bytes_in!(bytes, length) {
            None => bind(statement, index, Datum::Null),
            Some(found) => match make(found) {
                Some(datum) => bind(statement, index, datum),
                None => SQLITE_MISUSE,
            },
        },
    };
    release(destructor, bytes.cast_mut());
    code
}

/// Runs the statements of `sql` one after another and calls `each` for every row; `each` answers
/// whether to go on.
fn run_script(
    connection: &Sqlite3,
    sql: &str,
    mut each: impl FnMut(&Sqlite3Stmt) -> bool,
) -> c_int {
    let mut rest = sql;
    while !rest.is_empty() {
        let prepared = match connection.prepare(rest, 0) {
            Ok(prepared) => prepared,
            Err(code) => return code,
        };
        rest = &rest[prepared.end..];
        let Some(statement) = prepared.statement else {
            continue;
        };
        loop {
            match statement.step(connection) {
                SQLITE_ROW if each(&statement) => {}
                SQLITE_ROW => return connection.fail(SQLITE_ABORT),
                SQLITE_DONE => break,
                code => return code,
            }
        }
    }
    connection.succeeded()
}

/// The callback `sqlite3_exec` calls for each row.
pub type ExecCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

fn pointers(texts: &[Option<CString>]) -> Vec<*mut c_char> {
    texts
        .iter()
        .map(|text| {
            text.as_ref()
                .map_or(std::ptr::null_mut(), |text| text.as_ptr().cast_mut())
        })
        .chain([std::ptr::null_mut()])
        .collect()
}

c_api! {
    /// Runs every statement in `sql`, calling `callback` for each row of their results; it stops
    /// with `SQLITE_ABORT` when the callback answers other than 0. On failure `*errmsg` gets a
    /// message to free with `sqlite3_free`.
    fn sqlite3_exec(
        db: *mut Sqlite3,
        sql: *const c_char,
        callback: ExecCallback,
        argument: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int {
        put!(errmsg, std::ptr::null_mut());
        let connection = enter!(db, SQLITE_MISUSE);
        let code = match text_in!(sql) {
            None if sql.is_null() => connection.succeeded(),
            None => connection.record(SQLITE_ERROR, "the SQL text is not UTF-8"),
            Some(sql) => run_script(&connection, sql, |statement| {
                let Some(callback) = callback else {
                    return true;
                };
                let texts = statement.texts();
                let names: Vec<Option<CString>> =
                    statement.column_names().into_iter().map(Some).collect();
                let (mut values, mut names) = (pointers(&texts), pointers(&names));
                // SAFETY: the callback keeps SQLite's contract, and the row's texts and the
                // names live until it returns.
                let stop = unsafe {
                    callback(
                        argument,
                        as_int(texts.len()),
                        values.as_mut_ptr(),
                        names.as_mut_ptr(),
                    )
                };
                stop == 0
            }),
        };
        if code != SQLITE_OK {
            put!(errmsg, connection.message_copy());
        }
        code
    }

    /// Runs `sql` and answers its rows as one array of texts, the column names first, to free
    /// with [`sqlite3_free_table`].
    fn sqlite3_get_table(
        db: *mut Sqlite3,
        sql: *const c_char,
        result: *mut *mut *mut c_char,
        rows: *mut c_int,
        columns: *mut c_int,
        errmsg: *mut *mut c_char,
    ) -> c_int {
        put!(result, std::ptr::null_mut());
        put!(rows, 0);
        put!(columns, 0);
        put!(errmsg, std::ptr::null_mut());
        let connection = enter!(db, SQLITE_MISUSE);
        let mut cells: Vec<Option<CString>> = Vec::new();
        let mut width = 0;
        let mut count = 0;
        let mut differs = false;
        let sql = text_in!(sql).unwrap_or_default();
        let mut code = run_script(&connection, sql, |statement| {
            let names = statement.column_names();
            if count == 0 {
                width = names.len();
                cells.extend(names.into_iter().map(Some));
            } else if names.len() != width {
                differs = true;
                return false;
            }
            cells.extend(statement.texts());
            count += 1;
            true
        });
        if differs {
            code = connection.record(
                SQLITE_ERROR,
                "sqlite3_get_table() called with two or more incompatible queries",
            );
        }
        if code != SQLITE_OK {
            put!(errmsg, connection.message_copy());
            return code;
        }
        let bytes = (cells.len() + 1) * size_of::<*mut c_char>();
        let array = crate::memory::allocate(bytes as u64).cast::<*mut c_char>();
        if array.is_null() {
            return connection.fail(SQLITE_NOMEM);
        }
        let texts = cells.iter().map(|cell| {
            cell.as_ref()
                .map_or(std::ptr::null_mut(), |text| copy_text(text.to_bytes()))
        });
        let count_first = std::iter::once(cells.len() as *mut c_char);
        for (at, pointer) in count_first.chain(texts).enumerate() {
            // SAFETY: the array has room for the count and every cell.
            let place = unsafe { array.add(at) };
            put!(place, pointer);
        }
        // SAFETY: the cells follow the hidden count.
        put!(result, unsafe { array.add(1) });
        put!(rows, as_int(count));
        put!(columns, as_int(width));
        SQLITE_OK
    }

    /// Frees what [`sqlite3_get_table`] answered.
    fn sqlite3_free_table(result: *mut *mut c_char) {
        if result.is_null() {
            return;
        }
        // SAFETY: the array came from sqlite3_get_table, which put the count before it.
        let array = unsafe { result.sub(1) };
        // SAFETY: as above.
        let count = unsafe { array.read() } as usize;
        for at in 1..=count {
            // SAFETY: the array holds `count` cells after the count.
            let place = unsafe { array.add(at) };
            // SAFETY: as above.
            let cell = unsafe { place.read() };
            // SAFETY: each cell is NULL or memory of this library, freed once.
            unsafe { crate::memory::free(cell.cast()) };
        }
        // SAFETY: the array is memory of this library, freed once.
        unsafe { crate::memory::free(array.cast()) };
    }

    /// Prepares the first statement of `sql` (`length` bytes, or up to its NUL when negative)
    /// and puts it in `*statement`, NULL when there is none; `*tail` points past it.
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3,
        sql: *const c_char,
        length: c_int,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_char,
    ) -> c_int {
        prepare(db, sql, length, 0, statement, tail)
    }

    /// As [`sqlite3_prepare_v2`]; the form of SQLite 2.
    fn sqlite3_prepare(
        db: *mut Sqlite3,
        sql: *const c_char,
        length: c_int,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_char,
    ) -> c_int {
        prepare(db, sql, length, 0, statement, tail)
    }

    /// As [`sqlite3_prepare_v2`], with flags.
    fn sqlite3_prepare_v3(
        db: *mut Sqlite3,
        sql: *const c_char,
        length: c_int,
        flags: c_uint,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_char,
    ) -> c_int {
        prepare(db, sql, length, flags, statement, tail)
    }

    /// [`sqlite3_prepare_v2`] with UTF-16 text, whose length is in bytes.
    fn sqlite3_prepare16_v2(
        db: *mut Sqlite3,
        sql: *const c_void,
        length: c_int,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_void,
    ) -> c_int {
        prepare16(db, sql, length, 0, statement, tail)
    }

    /// As [`sqlite3_prepare16_v2`]; the form of SQLite 2.
    fn sqlite3_prepare16(
        db: *mut Sqlite3,
        sql: *const c_void,
        length: c_int,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_void,
    ) -> c_int {
        prepare16(db, sql, length, 0, statement, tail)
    }

    /// As [`sqlite3_prepare16_v2`], with flags.
    fn sqlite3_prepare16_v3(
        db: *mut Sqlite3,
        sql: *const c_void,
        length: c_int,
        flags: c_uint,
        statement: *mut *mut Sqlite3Stmt,
        tail: *mut *const c_void,
    ) -> c_int {
        prepare16(db, sql, length, flags, statement, tail)
    }

    /// Steps through the statement's rows, running it at the first step: `SQLITE_ROW` while
    /// there is one, then `SQLITE_DONE`. A step after that runs it again.
    fn sqlite3_step(statement: *mut Sqlite3Stmt) -> c_int {
        let statement = statement!(statement, SQLITE_MISUSE);
        statement.step(&statement.connection)
    }

    /// Makes the statement ready to run again, keeping its bindings; answers the error of its
    /// last step, if that failed.
    fn sqlite3_reset(statement: *mut Sqlite3Stmt) -> c_int {
        let statement = statement!(statement, SQLITE_OK);
        statement.reset(&statement.connection)
    }

    /// Frees the statement; answers the error of its last step, if that failed. NULL does
    /// nothing.
    fn sqlite3_finalize(statement: *mut Sqlite3Stmt) -> c_int {
        let HeldStatement {
            statement: finished,
            connection,
        } = statement!(statement, SQLITE_OK);
        let code = finished.reset(&connection);
        // SAFETY: the caller hands back a statement of this library, used no more.
        drop(unsafe { Box::from_raw(statement) });
        Sqlite3::free_if_done(connection);
        code
    }

    /// Sets every parameter back to NULL.
    fn sqlite3_clear_bindings(statement: *mut Sqlite3Stmt) -> c_int {
        let statement = statement!(statement, SQLITE_MISUSE);
        let count = statement.variables.names.len();
        let mut empty = Vec::new();
        empty.resize_with(count, Binding::default);
        drop(statement.bindings.replace(empty));
        SQLITE_OK
    }

    /// Gives the second statement the values of the first, which must have as many parameters.
    fn sqlite3_transfer_bindings(from: *mut Sqlite3Stmt, to: *mut Sqlite3Stmt) -> c_int {
        let from = statement!(from, SQLITE_MISUSE);
        let to = statement!(to, SQLITE_MISUSE);
        if from.variables.names.len() != to.variables.names.len() {
            return SQLITE_ERROR;
        }
        if !std::ptr::eq(from.statement, to.statement) {
            from.bindings.swap(&to.bindings);
        }
        SQLITE_OK
    }

    /// Binds a 32-bit integer to parameter `index` (from 1).
    fn sqlite3_bind_int(statement: *mut Sqlite3Stmt, index: c_int, value: c_int) -> c_int {
        bind(statement, index, Datum::Integer(i64::from(value)))
    }

    /// Binds a 64-bit integer to parameter `index` (from 1).
    fn sqlite3_bind_int64(statement: *mut Sqlite3Stmt, index: c_int, value: i64) -> c_int {
        bind(statement, index, Datum::Integer(value))
    }

    /// Binds a floating-point number to parameter `index` (from 1); NULL when it is none.
    fn sqlite3_bind_double(statement: *mut Sqlite3Stmt, index: c_int, value: c_double) -> c_int {
        let datum = if value.is_nan() { Datum::Null } else { Datum::Real(value) };
        bind(statement, index, datum)
    }

    /// Binds NULL to parameter `index` (from 1).
    fn sqlite3_bind_null(statement: *mut Sqlite3Stmt, index: c_int) -> c_int {
        bind(statement, index, Datum::Null)
    }

    /// Binds `length` bytes of UTF-8 text (up to its NUL when negative) to parameter `index`.
    /// This library copies the text and then frees it with the destructor.
    fn sqlite3_bind_text(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        text: *const c_char,
        length: c_int,
        destructor: Destructor,
    ) -> c_int {
        let make = |bytes: &[u8]| Some(Datum::text_of(bytes));
        bind_bytes(statement, index, text.cast(), Some(i64::from(length)), destructor, make)
    }

    /// Binds text of a 64-bit length in one of SQLite's encodings to parameter `index`.
    fn sqlite3_bind_text64(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        text: *const c_char,
        length: u64,
        destructor: Destructor,
        encoding: c_uchar,
    ) -> c_int {
        let make = |bytes: &[u8]| text_datum(bytes, c_int::from(encoding));
        let length = i64::try_from(length).ok().filter(|length| *length <= i64::from(i32::MAX));
        bind_bytes(statement, index, text.cast(), length, destructor, make)
    }

    /// Binds `length` bytes of UTF-16 text (up to its zero unit when negative) to parameter
    /// `index`.
    fn sqlite3_bind_text16(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        text: *const c_void,
        length: c_int,
        destructor: Destructor,
    ) -> c_int {
        // SAFETY: the caller passes that many readable bytes or text that ends in a zero unit.
        let units = unsafe { units_of(text, i64::from(length)) };
        let datum = units.map_or(Datum::Null, |units| {
            let units = units.strip_prefix(&[0xfeff]).unwrap_or(&units);
            Datum::text_of_units(units)
        });
        let code = bind(statement, index, datum);
        release(destructor, text.cast_mut());
        code
    }

    /// Binds `length` bytes as a blob to parameter `index`.
    fn sqlite3_bind_blob(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        blob: *const c_void,
        length: c_int,
        destructor: Destructor,
    ) -> c_int {
        if length < 0 {
            release(destructor, blob.cast_mut());
            return SQLITE_MISUSE;
        }
        let make = |bytes: &[u8]| Some(Datum::Blob(bytes.to_vec()));
        bind_bytes(statement, index, blob, Some(i64::from(length)), destructor, make)
    }

    /// Binds a blob of a 64-bit length to parameter `index`.
    fn sqlite3_bind_blob64(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        blob: *const c_void,
        length: u64,
        destructor: Destructor,
    ) -> c_int {
        let make = |bytes: &[u8]| Some(Datum::Blob(bytes.to_vec()));
        let length = i64::try_from(length).ok().filter(|length| *length <= i64::from(i32::MAX));
        bind_bytes(statement, index, blob, length, destructor, make)
    }

    /// Binds a blob of `length` zero bytes (none when negative) to parameter `index`.
    fn sqlite3_bind_zeroblob(statement: *mut Sqlite3Stmt, index: c_int, length: c_int) -> c_int {
        let zeros = vec![0; usize::try_from(length).unwrap_or(0)];
        bind(statement, index, Datum::Blob(zeros))
    }

    /// Binds a blob of a 64-bit number of zero bytes to parameter `index`.
    fn sqlite3_bind_zeroblob64(statement: *mut Sqlite3Stmt, index: c_int, length: u64) -> c_int {
        let held = statement!(statement, SQLITE_MISUSE);
        match usize::try_from(length) {
            Ok(length) if length <= held.connection.limit(LIMIT_LENGTH) => {
                held.bind(&held.connection, index, Datum::Blob(vec![0; length]), None)
            }
            _ => held.connection.fail(SQLITE_TOOBIG),
        }
    }

    /// Binds a copy of a value to parameter `index`.
    fn sqlite3_bind_value(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        value: *const Sqlite3Value,
    ) -> c_int {
        bind(statement, index, datum_of(live!(value)))
    }

    /// Binds a pointer that only a function asking for the same `kind` gets; SQL sees NULL.
    fn sqlite3_bind_pointer(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        pointer: *mut c_void,
        kind: *const c_char,
        destructor: Destructor,
    ) -> c_int {
        let held = HeldPointer::new(pointer, text_in!(kind).unwrap_or_default(), destructor);
        let statement = statement!(statement, SQLITE_MISUSE);
        statement.bind(&statement.connection, index, held.datum(), Some(held))
    }

    /// The number of parameters the statement has: the highest one's index.
    fn sqlite3_bind_parameter_count(statement: *mut Sqlite3Stmt) -> c_int {
        as_int(statement!(statement, 0).variables.names.len())
    }

    /// The name of parameter `index` (from 1): `?NNN`, `:name`, `@name` or `$name`, NULL for a
    /// plain `?`.
    fn sqlite3_bind_parameter_name(statement: *mut Sqlite3Stmt, index: c_int) -> *const c_char {
        let statement = statement!(statement, std::ptr::null());
        usize::try_from(index)
            .ok()
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| statement.variable_names.get(index)?.as_ref())
            .map_or(std::ptr::null(), |name| name.as_ptr())
    }

    /// The index (from 1) of the parameter of a name, 0 when there is none.
    fn sqlite3_bind_parameter_index(statement: *mut Sqlite3Stmt, name: *const c_char) -> c_int {
        let statement = statement!(statement, 0);
        let Some(wanted) = text_in!(name) else {
            return 0;
        };
        statement
            .variables
            .names
            .iter()
            .position(|name| name.as_deref() == Some(wanted))
            .map_or(0, |at| as_int(at + 1))
    }

    /// The number of columns the statement returns.
    fn sqlite3_column_count(statement: *mut Sqlite3Stmt) -> c_int {
        as_int(statement!(statement, 0).width())
    }

    /// The number of values in the current row, 0 when there is none.
    fn sqlite3_data_count(statement: *mut Sqlite3Stmt) -> c_int {
        as_int(statement!(statement, 0).row.borrow().len())
    }

    /// The name of column `column` (from 0), valid until the statement runs again.
    fn sqlite3_column_name(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_char {
        let statement = statement!(statement, std::ptr::null());
        let columns = statement.columns.borrow();
        usize::try_from(column)
            .ok()
            .and_then(|column| columns.get(column))
            .map_or(std::ptr::null(), |label| label.narrow.as_ptr())
    }

    /// The name of column `column` in UTF-16.
    fn sqlite3_column_name16(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        let statement = statement!(statement, std::ptr::null());
        let columns = statement.columns.borrow();
        usize::try_from(column)
            .ok()
            .and_then(|column| columns.get(column))
            .map_or(std::ptr::null(), Label::wide)
    }

    /// The database a result column comes from, NULL for an expression.
    fn sqlite3_column_database_name(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_char {
        let held = statement!(statement, std::ptr::null());
        let part = |origin: &Origin| origin.database.as_ref();
        held.statement.origin(&held.connection, column, part, |label| label.narrow.as_ptr())
    }

    /// The database a result column comes from, in UTF-16.
    fn sqlite3_column_database_name16(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        let held = statement!(statement, std::ptr::null());
        held.statement.origin(&held.connection, column, |origin| origin.database.as_ref(), Label::wide)
    }

    /// The table a result column comes from, NULL for an expression.
    fn sqlite3_column_table_name(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_char {
        let held = statement!(statement, std::ptr::null());
        let part = |origin: &Origin| origin.table.as_ref();
        held.statement.origin(&held.connection, column, part, |label| label.narrow.as_ptr())
    }

    /// The table a result column comes from, in UTF-16.
    fn sqlite3_column_table_name16(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        let held = statement!(statement, std::ptr::null());
        held.statement.origin(&held.connection, column, |origin| origin.table.as_ref(), Label::wide)
    }

    /// The table's column a result column shows, NULL for an expression.
    fn sqlite3_column_origin_name(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_char {
        let held = statement!(statement, std::ptr::null());
        let part = |origin: &Origin| origin.column.as_ref();
        held.statement.origin(&held.connection, column, part, |label| label.narrow.as_ptr())
    }

    /// The table's column a result column shows, in UTF-16.
    fn sqlite3_column_origin_name16(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        let held = statement!(statement, std::ptr::null());
        held.statement.origin(&held.connection, column, |origin| origin.column.as_ref(), Label::wide)
    }

    /// The type the table's column behind a result column was declared with, NULL for an
    /// expression.
    fn sqlite3_column_decltype(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_char {
        let held = statement!(statement, std::ptr::null());
        let part = |origin: &Origin| origin.declared_type.as_ref();
        held.statement.origin(&held.connection, column, part, |label| label.narrow.as_ptr())
    }

    /// The declared type behind a result column, in UTF-16.
    fn sqlite3_column_decltype16(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        let held = statement!(statement, std::ptr::null());
        held.statement.origin(&held.connection, column, |origin| origin.declared_type.as_ref(), Label::wide)
    }

    /// The type of column `column` in the current row: `SQLITE_INTEGER`, `SQLITE_FLOAT`,
    /// `SQLITE_TEXT`, `SQLITE_BLOB` or `SQLITE_NULL`.
    fn sqlite3_column_type(statement: *mut Sqlite3Stmt, column: c_int) -> c_int {
        statement!(statement, SQLITE_NULL).value(column, Sqlite3Value::storage_class)
    }

    /// Column `column` of the current row as a 64-bit integer.
    fn sqlite3_column_int64(statement: *mut Sqlite3Stmt, column: c_int) -> i64 {
        statement!(statement, 0).value(column, Sqlite3Value::integer)
    }

    /// Column `column` of the current row as a 32-bit integer.
    fn sqlite3_column_int(statement: *mut Sqlite3Stmt, column: c_int) -> c_int {
        statement!(statement, 0).value(column, Sqlite3Value::integer) as c_int
    }

    /// Column `column` of the current row as a floating-point number.
    fn sqlite3_column_double(statement: *mut Sqlite3Stmt, column: c_int) -> c_double {
        statement!(statement, 0.0).value(column, Sqlite3Value::real)
    }

    /// Column `column` of the current row as UTF-8 text, valid until the next step, reset or
    /// finalize; NULL for SQL's NULL.
    fn sqlite3_column_text(statement: *mut Sqlite3Stmt, column: c_int) -> *const u8 {
        statement!(statement, std::ptr::null()).value(column, Sqlite3Value::text)
    }

    /// Column `column` of the current row as UTF-16 text, valid as for [`sqlite3_column_text`].
    fn sqlite3_column_text16(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        statement!(statement, std::ptr::null()).value(column, Sqlite3Value::text16)
    }

    /// Column `column` of the current row as a blob, valid as for [`sqlite3_column_text`].
    fn sqlite3_column_blob(statement: *mut Sqlite3Stmt, column: c_int) -> *const c_void {
        statement!(statement, std::ptr::null()).value(column, Sqlite3Value::blob)
    }

    /// The bytes of [`sqlite3_column_text`] or [`sqlite3_column_blob`] for column `column`.
    fn sqlite3_column_bytes(statement: *mut Sqlite3Stmt, column: c_int) -> c_int {
        as_int(statement!(statement, 0).value(column, Sqlite3Value::length))
    }

    /// The bytes of [`sqlite3_column_text16`] for column `column`.
    fn sqlite3_column_bytes16(statement: *mut Sqlite3Stmt, column: c_int) -> c_int {
        as_int(statement!(statement, 0).value(column, Sqlite3Value::length16))
    }

    /// Column `column` of the current row as a value, valid as for [`sqlite3_column_text`].
    fn sqlite3_column_value(statement: *mut Sqlite3Stmt, column: c_int) -> *mut Sqlite3Value {
        let statement = statement!(statement, std::ptr::null_mut());
        statement.value(column, |value| std::ptr::from_ref(value).cast_mut())
    }

    /// The SQL text the statement was prepared from, valid until it is finalized.
    fn sqlite3_sql(statement: *mut Sqlite3Stmt) -> *const c_char {
        statement!(statement, std::ptr::null()).text.as_ptr()
    }

    /// The statement's SQL with its bound values in the place of its parameters, in memory the
    /// caller frees with `sqlite3_free`; NULL for no statement.
    fn sqlite3_expanded_sql(statement: *mut Sqlite3Stmt) -> *mut c_char {
        let statement = statement!(statement, std::ptr::null_mut());
        copy_text(statement.expanded().replace('\0', "").as_bytes())
    }

    /// The statement's SQL with a `?` for each value in it, valid until it is finalized.
    fn sqlite3_normalized_sql(statement: *mut Sqlite3Stmt) -> *const c_char {
        let statement = statement!(statement, std::ptr::null());
        let text = || CString::new(scan::normalized(&statement.text.to_string_lossy()));
        statement
            .statement
            .normalized
            .get_or_init(|| text().unwrap_or_default())
            .as_ptr()
    }

    /// 1 when the statement does not change the database by itself: a `SELECT`, `VALUES`, an
    /// `EXPLAIN`, `BEGIN` and `COMMIT`, or a `PRAGMA` that only reads.
    fn sqlite3_stmt_readonly(statement: *mut Sqlite3Stmt) -> c_int {
        let statement = statement!(statement, 1);
        let words = scan::words(&statement.sql.borrow());
        let writes = |words: &[String]| {
            words.iter().any(|word| {
                matches!(word.as_str(), "insert" | "update" | "delete" | "replace")
            })
        };
        c_int::from(match words.first().map(String::as_str) {
            Some("select" | "values" | "explain" | "commit" | "end" | "rollback" | "savepoint"
            | "release" | "attach" | "detach") => true,
            Some("begin") => !words.iter().any(|word| word == "immediate" || word == "exclusive"),
            Some("with") => !writes(&words),
            Some("pragma") => !statement.text.to_bytes().contains(&b'='),
            None => true,
            _ => false,
        })
    }

    /// Whether the statement explains another: 1 with `EXPLAIN`, 2 with `EXPLAIN QUERY PLAN`.
    fn sqlite3_stmt_isexplain(statement: *mut Sqlite3Stmt) -> c_int {
        statement!(statement, 0).explain.get()
    }

    /// Makes the statement explain itself (1, or 2 for its query plan) or run (0) from now on.
    fn sqlite3_stmt_explain(statement: *mut Sqlite3Stmt, mode: c_int) -> c_int {
        let statement = statement!(statement, SQLITE_MISUSE);
        let prefix = match mode {
            0 => "",
            1 => "EXPLAIN ",
            2 => "EXPLAIN QUERY PLAN ",
            _ => return SQLITE_ERROR,
        };
        if statement.state.get() == State::OnRow {
            return SQLITE_BUSY;
        }
        let text = statement.text.to_string_lossy().into_owned();
        let sql = format!("{prefix}{}", &text[explains(&text).1..]);
        let columns = match statement.connection.describe(&sql) {
            Ok(described) => described.columns,
            Err(code) => return code,
        };
        statement.columns.replace(labels(&columns));
        statement.sql.replace(sql);
        statement.explain.set(mode);
        SQLITE_OK
    }

    /// 1 when the statement has run and has not come to its end or been reset.
    fn sqlite3_stmt_busy(statement: *mut Sqlite3Stmt) -> c_int {
        c_int::from(statement!(statement, 0).state.get() == State::OnRow)
    }

    /// Whether the statement has to be prepared again; EggDB plans it at each run, so never.
    fn sqlite3_expired(_statement: *mut Sqlite3Stmt) -> c_int {
        0
    }

    /// The connection the statement belongs to.
    fn sqlite3_db_handle(statement: *mut Sqlite3Stmt) -> *mut Sqlite3 {
        live!(statement).map_or(std::ptr::null_mut(), |statement| statement.db)
    }

    /// The statement after `statement` on the connection, the first for NULL; NULL after the
    /// last.
    fn sqlite3_next_stmt(db: *mut Sqlite3, statement: *mut Sqlite3Stmt) -> *mut Sqlite3Stmt {
        let connection = enter!(db, std::ptr::null_mut());
        let statements = connection.statements.borrow();
        let at = match statement.is_null() {
            true => Some(0),
            false => statements
                .iter()
                .position(|known| std::ptr::eq(*known, statement))
                .map(|at| at + 1),
        };
        at.and_then(|at| statements.get(at).copied())
            .unwrap_or(std::ptr::null_mut())
    }

    /// A count of the statement's work: how often it ran, the rows it gave, or the bytes it
    /// holds; 0 for what this library does not count.
    fn sqlite3_stmt_status(statement: *mut Sqlite3Stmt, kind: c_int, reset: c_int) -> c_int {
        let statement = statement!(statement, 0);
        if kind == STATUS_MEMORY {
            let row = statement.width() * size_of::<Value>();
            let rows = statement.rows.borrow().len() * row;
            return as_int(size_of::<Sqlite3Stmt>() + statement.text.count_bytes() + rows);
        }
        let Some(count) = usize::try_from(kind).ok().and_then(|kind| statement.counts.get(kind))
        else {
            return 0;
        };
        let before = count.get();
        if reset != 0 {
            count.set(0);
        }
        before
    }

    /// Would tell how each loop of the statement's plan ran, which `EXPLAIN ANALYZE` does here;
    /// answers 1, as SQLite does when it kept no such counts.
    fn sqlite3_stmt_scanstatus(
        _statement: *mut Sqlite3Stmt,
        _loop_at: c_int,
        _kind: c_int,
        _answer: *mut c_void,
    ) -> c_int {
        1
    }

    /// [`sqlite3_stmt_scanstatus`] with flags.
    fn sqlite3_stmt_scanstatus_v2(
        _statement: *mut Sqlite3Stmt,
        _loop_at: c_int,
        _kind: c_int,
        _flags: c_int,
        _answer: *mut c_void,
    ) -> c_int {
        1
    }

    /// Sets the counts of [`sqlite3_stmt_scanstatus`] back.
    fn sqlite3_stmt_scanstatus_reset(_statement: *mut Sqlite3Stmt) {}

    /// Tells of a table's column: its declared type, its collation, and whether it is `NOT
    /// NULL`, in the primary key and `AUTOINCREMENT`. Without a column it only tells whether the
    /// table is there.
    fn sqlite3_table_column_metadata(
        db: *mut Sqlite3,
        schema: *const c_char,
        table: *const c_char,
        column: *const c_char,
        declared_type: *mut *const c_char,
        collation: *mut *const c_char,
        not_null: *mut c_int,
        primary_key: *mut c_int,
        auto_increment: *mut c_int,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let Some(table) = text_in!(table) else {
            return connection.fail(SQLITE_MISUSE);
        };
        let schema = text_in!(schema).unwrap_or("main");
        let missing = |column: Option<&str>| {
            let message = match column {
                Some(column) => format!("no such table column: {table}.{column}"),
                None => format!("no such table: {table}"),
            };
            connection.record(SQLITE_ERROR, &message)
        };
        let text = format!(
            "SELECT sql FROM {}.sqlite_schema WHERE type = 'table' AND name = ? COLLATE NOCASE",
            quoted_name(schema)
        );
        let sql = match connection.rows(&text, &[Datum::Text(table.to_owned())]) {
            Ok(rows) => match rows.into_iter().next().as_deref() {
                Some([Datum::Text(sql)]) => sql.clone(),
                Some(_) => String::new(),
                None => return missing(None),
            },
            Err(code) => return code,
        };
        let Some(name) = text_in!(column) else {
            return connection.succeeded();
        };
        let known = [table, schema].map(|part| Datum::Text(part.to_owned()));
        let facts = "SELECT name, type, \"notnull\", pk FROM pragma_table_xinfo(?1, ?2)";
        let rows = match connection.rows(facts, &known) {
            Ok(rows) => rows,
            Err(code) => return code,
        };
        let found = rows.iter().find_map(|row| match row.as_slice() {
            [Datum::Text(known), kind, not_null, key] if known.eq_ignore_ascii_case(name) => {
                let kind = kind.bytes().unwrap_or_default().into_owned();
                Some((kind, not_null.integer(), key.integer()))
            }
            _ => None,
        });
        let is_rowid = ["rowid", "oid", "_rowid_"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name));
        let (kind, is_not_null, key) = match found {
            Some(found) => found,
            None if is_rowid => (b"INTEGER".to_vec(), 0, 1),
            None => return missing(Some(name)),
        };
        let declared = declared_columns(&sql)
            .into_iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
            .unwrap_or_default();
        let order = declared.collation.unwrap_or_else(|| "BINARY".to_owned());
        let mut keep = |text: Vec<u8>| {
            let text = CString::new(text).unwrap_or_default();
            let mut names = connection.names.borrow_mut();
            let at = names.iter().position(|known| *known == text).unwrap_or_else(|| {
                names.push(text);
                names.len() - 1
            });
            names[at].as_ptr()
        };
        put!(declared_type, keep(kind));
        put!(collation, keep(order.into_bytes()));
        put!(not_null, c_int::from(is_not_null != 0));
        put!(primary_key, c_int::from(key != 0));
        put!(auto_increment, c_int::from(declared.auto_increment));
        connection.succeeded()
    }
}

impl Sqlite3Stmt {
    /// Whether the program means to keep the statement for long.
    pub(crate) fn is_persistent(&self) -> bool {
        self.persistent
    }
}
