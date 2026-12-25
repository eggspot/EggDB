//! Calls of the C interface as a C program makes them, for tests.

use sqlite3::*;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

/// Calls a function of the interface.
macro_rules! c {
    ($function:ident($($argument:expr),* $(,)?)) => {{
        // SAFETY: the test keeps the interface's contract: live objects, texts that end in NUL
        // and writable memory for the answers.
        unsafe { $function($($argument),*) }
    }};
}
pub(crate) use c;

/// A text a function of the interface answered, `None` for NULL.
pub fn text(pointer: *const c_char) -> Option<String> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the interface's texts end in NUL and live until the next call.
    let text = unsafe { CStr::from_ptr(pointer) };
    Some(text.to_string_lossy().into_owned())
}

/// A connection of a test, closed when it goes.
pub struct Db(pub *mut Sqlite3);

impl Db {
    pub fn memory() -> Self {
        Self::open(":memory:")
    }

    pub fn open(name: &str) -> Self {
        let name = CString::new(name).unwrap();
        let mut db = ptr::null_mut();
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI;
        let code = c!(sqlite3_open_v2(
            name.as_ptr(),
            &raw mut db,
            flags,
            ptr::null()
        ));
        assert_eq!(code, SQLITE_OK, "{:?}", text(c!(sqlite3_errmsg(db))));
        Self(db)
    }

    pub fn try_exec(&self, sql: &str) -> c_int {
        let sql = CString::new(sql).unwrap();
        let nowhere = ptr::null_mut();
        c!(sqlite3_exec(
            self.0,
            sql.as_ptr(),
            None,
            ptr::null_mut(),
            nowhere
        ))
    }

    pub fn exec(&self, sql: &str) {
        assert_eq!(self.try_exec(sql), SQLITE_OK, "{sql}: {}", self.message());
    }

    pub fn message(&self) -> String {
        text(c!(sqlite3_errmsg(self.0))).unwrap()
    }

    pub fn prepare(&self, sql: &str) -> Statement {
        let sql = CString::new(sql).unwrap();
        let mut statement = ptr::null_mut();
        let answer = &raw mut statement;
        let code = c!(sqlite3_prepare_v2(
            self.0,
            sql.as_ptr(),
            -1,
            answer,
            ptr::null_mut()
        ));
        assert_eq!(code, SQLITE_OK, "{}", self.message());
        Statement(statement)
    }

    /// The rows of a query, their values as text joined by `|` with `NULL` for NULL.
    pub fn rows(&self, sql: &str) -> Vec<String> {
        self.prepare(sql).rows()
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        c!(sqlite3_close_v2(self.0));
    }
}

/// A statement of a test, finalized when it goes.
pub struct Statement(pub *mut Sqlite3Stmt);

impl Statement {
    pub fn step(&self) -> c_int {
        c!(sqlite3_step(self.0))
    }

    pub fn row(&self) -> String {
        let width = c!(sqlite3_column_count(self.0));
        let cell = |at| {
            text(c!(sqlite3_column_text(self.0, at)).cast()).unwrap_or_else(|| "NULL".to_owned())
        };
        (0..width).map(cell).collect::<Vec<_>>().join("|")
    }

    pub fn rows(&self) -> Vec<String> {
        let mut rows = Vec::new();
        loop {
            match self.step() {
                SQLITE_ROW => rows.push(self.row()),
                code => {
                    assert_eq!(code, SQLITE_DONE);
                    return rows;
                }
            }
        }
    }
}

impl Drop for Statement {
    fn drop(&mut self) {
        c!(sqlite3_finalize(self.0));
    }
}

/// Takes memory of the library as bytes and frees it.
pub fn taken(memory: *mut c_void, length: usize) -> Vec<u8> {
    if memory.is_null() {
        return Vec::new();
    }
    // SAFETY: the interface answered `length` readable bytes.
    let bytes = unsafe { std::slice::from_raw_parts(memory.cast::<u8>(), length) }.to_vec();
    c!(sqlite3_free(memory));
    bytes
}

/// Appends to the list of texts a callback's argument points at.
pub fn note(argument: *mut c_void, line: String) {
    // SAFETY: the test passes a pointer to its list, which outlives the callbacks.
    let lines = unsafe { &mut *argument.cast::<Vec<String>>() };
    lines.push(line);
}

/// An empty directory of a test's own.
pub fn directory(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("eggdb-sqlite3-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}
