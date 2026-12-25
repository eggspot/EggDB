//! Reading and writing one blob piece by piece, `sqlite3_blob`. What a program writes is kept
//! with the handle and reaches the table before the connection's next statement, and at the
//! latest when the handle closes.

use crate::abi::{as_int, c_api, live, put, text_in};
use crate::codes::*;
use crate::connection::{Held, Sqlite3, Terms, enter};
use crate::scan::quoted_name;
use crate::value::Datum;
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void};

/// An open blob, `sqlite3_blob`.
#[derive(Debug)]
pub struct Sqlite3Blob {
    db: *mut Sqlite3,
    place: String,
    column: String,
    column_place: usize,
    writes: bool,
    rowid: Cell<i64>,
    is_text: Cell<bool>,
    bytes: RefCell<Vec<u8>>,
    changed: Cell<bool>,
    expired: Cell<bool>,
    version: Cell<u64>,
}

fn class_name(datum: &Datum) -> &'static str {
    match datum {
        Datum::Integer(_) => "integer",
        Datum::Real(_) => "real",
        _ => "null",
    }
}

impl Sqlite3Blob {
    /// The value the blob is of now, `None` when its row is gone.
    fn found(&self, connection: &Sqlite3) -> Result<Option<Datum>, c_int> {
        let sql = format!(
            "SELECT {} FROM {} WHERE rowid = ?",
            quoted_name(&self.column),
            self.place
        );
        let rows = connection.rows(&sql, &[Datum::Integer(self.rowid.get())])?;
        Ok(rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next()))
    }

    /// Reads the blob of a row into the handle.
    fn read_row(&self, connection: &Sqlite3, rowid: i64) -> Result<(), c_int> {
        self.rowid.set(rowid);
        self.expired.set(true);
        let (is_text, bytes) = match self.found(connection)? {
            Some(Datum::Blob(bytes)) => (false, bytes),
            Some(Datum::Text(text)) => (true, text.into_bytes()),
            Some(other) => {
                let class = class_name(&other);
                let message = format!("cannot open value of type {class}");
                return Err(connection.record(SQLITE_ERROR, &message));
            }
            None => {
                let message = format!("no such rowid: {rowid}");
                return Err(connection.record(SQLITE_ERROR, &message));
            }
        };
        self.is_text.set(is_text);
        self.bytes.replace(bytes);
        self.changed.set(false);
        self.expired.set(false);
        self.version.set(connection.version.get());
        Ok(())
    }

    fn datum(&self) -> Datum {
        let bytes = self.bytes.borrow();
        if self.is_text.get() {
            Datum::text_of(&bytes)
        } else {
            Datum::Blob(bytes.clone())
        }
    }

    /// Whether the row still holds what the handle does, once statements ran since it was read.
    fn is_current(&self, connection: &Sqlite3) -> Result<bool, c_int> {
        if self.expired.get() {
            return Ok(false);
        }
        if self.changed.get() || self.version.get() == connection.version.get() {
            return Ok(true);
        }
        let is_current = self.found(connection)? == Some(self.datum());
        self.expired.set(!is_current);
        self.version.set(connection.version.get());
        Ok(is_current)
    }

    fn flush(&self, connection: &Sqlite3) -> Result<(), c_int> {
        if !self.changed.replace(false) || self.expired.get() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE {} SET {} = ? WHERE rowid = ?",
            self.place,
            quoted_name(&self.column)
        );
        let parameters = [
            self.datum().to_parameter(),
            Datum::Integer(self.rowid.get()).to_parameter(),
        ];
        let counts = (connection.changes.get(), connection.total_changes.get());
        let fires = connection.has_triggers();
        connection.set_triggers(false);
        let written = connection.hooks.as_blob_write(self.column_place, || {
            connection.run(&sql, &parameters, &Terms::default())
        });
        connection.set_triggers(fires);
        let is_there = connection.changes.get() > 0;
        connection.changes.set(counts.0);
        connection.total_changes.set(counts.1);
        self.version.set(connection.version.get());
        written?;
        if !is_there {
            self.expired.set(true);
            return Err(connection.fail(SQLITE_ABORT));
        }
        Ok(())
    }

    fn piece(&self, length: c_int, offset: c_int) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(length).ok()?)?;
        (end <= self.bytes.borrow().len()).then_some(start..end)
    }
}

impl Sqlite3 {
    /// Writes what the program put into its open blobs into their tables.
    pub(crate) fn flush_blobs(&self) -> Result<(), c_int> {
        let open = self.blobs.borrow().clone();
        for blob in open {
            // SAFETY: a blob leaves the list before it is freed.
            let blob = unsafe { &*blob };
            blob.flush(self)?;
        }
        Ok(())
    }

    /// The place of a column among its table's; fails when either is not there.
    fn column_place(&self, schema: &str, table: &str, column: &str) -> Result<usize, c_int> {
        let names = [table, schema].map(|name| Datum::Text(name.to_owned()));
        let rows = self.rows("SELECT name FROM pragma_table_info(?1, ?2)", &names)?;
        if rows.is_empty() {
            let message = format!("no such table: {schema}.{table}");
            return Err(self.record(SQLITE_ERROR, &message));
        }
        rows.iter()
            .position(|row| {
                matches!(row.first(), Some(Datum::Text(name)) if name.eq_ignore_ascii_case(column))
            })
            .ok_or_else(|| {
                let message = format!("no such column: \"{column}\"");
                self.record(SQLITE_ERROR, &message)
            })
    }
}

macro_rules! blob {
    ($blob:expr) => {{
        let Some(blob) = live!($blob) else {
            return SQLITE_MISUSE;
        };
        (blob, enter!(blob.db, SQLITE_MISUSE))
    }};
}

c_api! {
    /// Opens the blob or text in a column of the row `rowid` for reading, or writing with
    /// `writes`.
    fn sqlite3_blob_open(
        db: *mut Sqlite3,
        schema: *const c_char,
        table: *const c_char,
        column: *const c_char,
        rowid: i64,
        writes: c_int,
        answer: *mut *mut Sqlite3Blob,
    ) -> c_int {
        put!(answer, std::ptr::null_mut());
        let connection = enter!(db, SQLITE_MISUSE);
        let (Some(table), Some(column)) = (text_in!(table), text_in!(column)) else {
            return connection.fail(SQLITE_MISUSE);
        };
        let schema = text_in!(schema).unwrap_or("main");
        let column_place = match connection.column_place(schema, table, column) {
            Ok(place) => place,
            Err(code) => return code,
        };
        if writes != 0 && connection.read_only {
            return connection.fail(SQLITE_READONLY);
        }
        let blob = Box::new(Sqlite3Blob {
            db,
            place: format!("{}.{}", quoted_name(schema), quoted_name(table)),
            column: column.to_owned(),
            column_place,
            writes: writes != 0,
            rowid: Cell::new(rowid),
            is_text: Cell::new(false),
            bytes: RefCell::default(),
            changed: Cell::new(false),
            expired: Cell::new(false),
            version: Cell::new(0),
        });
        if let Err(code) = blob.read_row(&connection, rowid) {
            return code;
        }
        let blob = Box::into_raw(blob);
        connection.blobs.borrow_mut().push(blob);
        connection.users.set(connection.users.get() + 1);
        put!(answer, blob);
        connection.succeeded()
    }

    /// Moves the handle to the same column of another row.
    fn sqlite3_blob_reopen(blob: *mut Sqlite3Blob, rowid: i64) -> c_int {
        let (blob, connection) = blob!(blob);
        if let Err(code) = blob
            .flush(&connection)
            .and_then(|()| blob.read_row(&connection, rowid))
        {
            return code;
        }
        connection.succeeded()
    }

    /// Writes what is still to be written and closes the handle. NULL does nothing.
    fn sqlite3_blob_close(blob: *mut Sqlite3Blob) -> c_int {
        if blob.is_null() {
            return SQLITE_OK;
        }
        let (open, connection) = blob!(blob);
        let written = open.flush(&connection);
        connection.blobs.borrow_mut().retain(|known| !std::ptr::eq(*known, blob));
        connection.users.set(connection.users.get().saturating_sub(1));
        // SAFETY: the caller hands back a blob of sqlite3_blob_open, used no more.
        drop(unsafe { Box::from_raw(blob) });
        end_use(connection);
        written.err().unwrap_or(SQLITE_OK)
    }

    /// How many bytes the blob has.
    fn sqlite3_blob_bytes(blob: *mut Sqlite3Blob) -> c_int {
        live!(blob).map_or(0, |blob| as_int(blob.bytes.borrow().len()))
    }

    /// Copies `length` bytes of the blob from `offset` on into `buffer`; `SQLITE_ABORT` when the
    /// row changed since the handle opened.
    fn sqlite3_blob_read(
        blob: *mut Sqlite3Blob,
        buffer: *mut c_void,
        length: c_int,
        offset: c_int,
    ) -> c_int {
        let (blob, connection) = blob!(blob);
        let Some(piece) = blob.piece(length, offset) else {
            return connection.fail(SQLITE_ERROR);
        };
        match blob.is_current(&connection) {
            Ok(true) => {}
            Ok(false) => return connection.fail(SQLITE_ABORT),
            Err(code) => return code,
        }
        let bytes = blob.bytes.borrow();
        let from = &bytes[piece];
        if !from.is_empty() {
            // SAFETY: the caller passes `length` writable bytes.
            unsafe { std::ptr::copy_nonoverlapping(from.as_ptr(), buffer.cast(), from.len()) };
        }
        connection.succeeded()
    }

    /// Writes `length` bytes into the blob from `offset` on, whose size stays as it is;
    /// `SQLITE_ABORT` when the row changed since the handle opened.
    fn sqlite3_blob_write(
        blob: *mut Sqlite3Blob,
        bytes: *const c_void,
        length: c_int,
        offset: c_int,
    ) -> c_int {
        let (blob, connection) = blob!(blob);
        if !blob.writes {
            return connection.fail(SQLITE_READONLY);
        }
        let Some(piece) = blob.piece(length, offset) else {
            return connection.fail(SQLITE_ERROR);
        };
        match blob.is_current(&connection) {
            Ok(true) => {}
            Ok(false) => return connection.fail(SQLITE_ABORT),
            Err(code) => return code,
        }
        if let Some(more) = crate::abi::bytes_in!(bytes, length).filter(|more| !more.is_empty()) {
            blob.bytes.borrow_mut()[piece].copy_from_slice(more);
            blob.changed.set(true);
        }
        connection.succeeded()
    }
}

/// Lets go of a connection that something stopped using, freeing it when it was closed.
pub(crate) fn end_use(connection: Held<'_>) {
    Sqlite3::free_if_done(connection);
}
