//! SQLite's result codes and the numbers its interface gives them.

use std::ffi::{CStr, c_int};

/// `SQLITE_OK`.
pub const SQLITE_OK: c_int = 0;
/// `SQLITE_ERROR`.
pub const SQLITE_ERROR: c_int = 1;
/// `SQLITE_INTERNAL`.
pub const SQLITE_INTERNAL: c_int = 2;
/// `SQLITE_PERM`.
pub const SQLITE_PERM: c_int = 3;
/// `SQLITE_ABORT`.
pub const SQLITE_ABORT: c_int = 4;
/// `SQLITE_BUSY`.
pub const SQLITE_BUSY: c_int = 5;
/// `SQLITE_LOCKED`.
pub const SQLITE_LOCKED: c_int = 6;
/// `SQLITE_NOMEM`.
pub const SQLITE_NOMEM: c_int = 7;
/// `SQLITE_READONLY`.
pub const SQLITE_READONLY: c_int = 8;
/// `SQLITE_INTERRUPT`.
pub const SQLITE_INTERRUPT: c_int = 9;
/// `SQLITE_IOERR`.
pub const SQLITE_IOERR: c_int = 10;
/// `SQLITE_CORRUPT`.
pub const SQLITE_CORRUPT: c_int = 11;
/// `SQLITE_NOTFOUND`.
pub const SQLITE_NOTFOUND: c_int = 12;
/// `SQLITE_FULL`.
pub const SQLITE_FULL: c_int = 13;
/// `SQLITE_CANTOPEN`.
pub const SQLITE_CANTOPEN: c_int = 14;
/// `SQLITE_PROTOCOL`.
pub const SQLITE_PROTOCOL: c_int = 15;
/// `SQLITE_EMPTY`.
pub const SQLITE_EMPTY: c_int = 16;
/// `SQLITE_SCHEMA`.
pub const SQLITE_SCHEMA: c_int = 17;
/// `SQLITE_TOOBIG`.
pub const SQLITE_TOOBIG: c_int = 18;
/// `SQLITE_CONSTRAINT`.
pub const SQLITE_CONSTRAINT: c_int = 19;
/// `SQLITE_MISMATCH`.
pub const SQLITE_MISMATCH: c_int = 20;
/// `SQLITE_MISUSE`.
pub const SQLITE_MISUSE: c_int = 21;
/// `SQLITE_NOLFS`.
pub const SQLITE_NOLFS: c_int = 22;
/// `SQLITE_AUTH`.
pub const SQLITE_AUTH: c_int = 23;
/// `SQLITE_FORMAT`.
pub const SQLITE_FORMAT: c_int = 24;
/// `SQLITE_RANGE`.
pub const SQLITE_RANGE: c_int = 25;
/// `SQLITE_NOTADB`.
pub const SQLITE_NOTADB: c_int = 26;
/// `SQLITE_NOTICE`.
pub const SQLITE_NOTICE: c_int = 27;
/// `SQLITE_WARNING`.
pub const SQLITE_WARNING: c_int = 28;
/// `SQLITE_ROW`.
pub const SQLITE_ROW: c_int = 100;
/// `SQLITE_DONE`.
pub const SQLITE_DONE: c_int = 101;
/// `SQLITE_ERROR_MISSING_COLLSEQ`.
pub const SQLITE_ERROR_MISSING_COLLSEQ: c_int = 257;
/// `SQLITE_ERROR_SNAPSHOT`.
pub const SQLITE_ERROR_SNAPSHOT: c_int = 769;
/// `SQLITE_IOERR_READ`.
pub const SQLITE_IOERR_READ: c_int = 266;
/// `SQLITE_IOERR_SHORT_READ`.
pub const SQLITE_IOERR_SHORT_READ: c_int = 522;
/// `SQLITE_IOERR_WRITE`.
pub const SQLITE_IOERR_WRITE: c_int = 778;
/// `SQLITE_BUSY_SNAPSHOT`.
pub const SQLITE_BUSY_SNAPSHOT: c_int = 517;
/// `SQLITE_CORRUPT_VTAB`.
pub const SQLITE_CORRUPT_VTAB: c_int = 267;
/// `SQLITE_CONSTRAINT_COMMITHOOK`.
pub const SQLITE_CONSTRAINT_COMMITHOOK: c_int = 531;
/// `SQLITE_CONSTRAINT_VTAB`.
pub const SQLITE_CONSTRAINT_VTAB: c_int = 2323;
/// `SQLITE_OPEN_READONLY`.
pub const SQLITE_OPEN_READONLY: c_int = 1;
/// `SQLITE_OPEN_READWRITE`.
pub const SQLITE_OPEN_READWRITE: c_int = 2;
/// `SQLITE_OPEN_CREATE`.
pub const SQLITE_OPEN_CREATE: c_int = 4;
/// `SQLITE_OPEN_DELETEONCLOSE`.
pub const SQLITE_OPEN_DELETEONCLOSE: c_int = 8;
/// `SQLITE_OPEN_EXCLUSIVE`.
pub const SQLITE_OPEN_EXCLUSIVE: c_int = 16;
/// `SQLITE_OPEN_URI`.
pub const SQLITE_OPEN_URI: c_int = 64;
/// `SQLITE_OPEN_MEMORY`.
pub const SQLITE_OPEN_MEMORY: c_int = 128;
/// `SQLITE_OPEN_MAIN_DB`.
pub const SQLITE_OPEN_MAIN_DB: c_int = 256;
/// `SQLITE_OPEN_MAIN_JOURNAL`.
pub const SQLITE_OPEN_MAIN_JOURNAL: c_int = 2048;
/// `SQLITE_OPEN_WAL`.
pub const SQLITE_OPEN_WAL: c_int = 524_288;
/// `SQLITE_OPEN_SHAREDCACHE`.
pub const SQLITE_OPEN_SHAREDCACHE: c_int = 131_072;
/// `SQLITE_OPEN_EXRESCODE`.
pub const SQLITE_OPEN_EXRESCODE: c_int = 33_554_432;
/// `SQLITE_INTEGER`.
pub const SQLITE_INTEGER: c_int = 1;
/// `SQLITE_FLOAT`.
pub const SQLITE_FLOAT: c_int = 2;
/// `SQLITE_TEXT`.
pub const SQLITE_TEXT: c_int = 3;
/// `SQLITE_BLOB`.
pub const SQLITE_BLOB: c_int = 4;
/// `SQLITE_NULL`.
pub const SQLITE_NULL: c_int = 5;
/// `SQLITE_UTF8`.
pub const SQLITE_UTF8: c_int = 1;
/// `SQLITE_UTF16LE`.
pub const SQLITE_UTF16LE: c_int = 2;
/// `SQLITE_UTF16BE`.
pub const SQLITE_UTF16BE: c_int = 3;
/// `SQLITE_UTF16`.
pub const SQLITE_UTF16: c_int = 4;
/// `SQLITE_ANY`.
pub const SQLITE_ANY: c_int = 5;
/// `SQLITE_UTF16_ALIGNED`.
pub const SQLITE_UTF16_ALIGNED: c_int = 8;
/// `SQLITE_UTF8_ZT`.
pub const SQLITE_UTF8_ZT: c_int = 16;
/// `SQLITE_DETERMINISTIC`.
pub const SQLITE_DETERMINISTIC: c_int = 2048;
/// `SQLITE_DIRECTONLY`.
pub const SQLITE_DIRECTONLY: c_int = 524_288;
/// `SQLITE_TXN_NONE`.
pub const SQLITE_TXN_NONE: c_int = 0;
/// `SQLITE_TXN_READ`.
pub const SQLITE_TXN_READ: c_int = 1;
/// `SQLITE_TXN_WRITE`.
pub const SQLITE_TXN_WRITE: c_int = 2;
/// `SQLITE_DENY`.
pub const SQLITE_DENY: c_int = 1;
/// `SQLITE_IGNORE`.
pub const SQLITE_IGNORE: c_int = 2;
/// `SQLITE_READ`.
pub const SQLITE_READ: c_int = 20;
/// `SQLITE_TRACE_STMT`.
pub const SQLITE_TRACE_STMT: c_int = 1;
/// `SQLITE_TRACE_PROFILE`.
pub const SQLITE_TRACE_PROFILE: c_int = 2;
/// `SQLITE_TRACE_ROW`.
pub const SQLITE_TRACE_ROW: c_int = 4;
/// `SQLITE_TRACE_CLOSE`.
pub const SQLITE_TRACE_CLOSE: c_int = 8;
/// `SQLITE_INSERT`.
pub const SQLITE_INSERT: c_int = 18;
/// `SQLITE_DELETE`.
pub const SQLITE_DELETE: c_int = 9;
/// `SQLITE_UPDATE`.
pub const SQLITE_UPDATE: c_int = 23;
/// `SQLITE_ROLLBACK`.
pub const SQLITE_ROLLBACK: c_int = 1;
/// `SQLITE_FAIL`.
pub const SQLITE_FAIL: c_int = 3;
/// `SQLITE_REPLACE`.
pub const SQLITE_REPLACE: c_int = 5;
/// `SQLITE_LOCK_NONE`.
pub const SQLITE_LOCK_NONE: c_int = 0;
/// `SQLITE_LOCK_SHARED`.
pub const SQLITE_LOCK_SHARED: c_int = 1;
/// `SQLITE_LOCK_RESERVED`.
pub const SQLITE_LOCK_RESERVED: c_int = 2;
/// `SQLITE_LOCK_PENDING`.
pub const SQLITE_LOCK_PENDING: c_int = 3;
/// `SQLITE_LOCK_EXCLUSIVE`.
pub const SQLITE_LOCK_EXCLUSIVE: c_int = 4;
/// `SQLITE_SYNC_FULL`.
pub const SQLITE_SYNC_FULL: c_int = 3;
/// `SQLITE_ACCESS_EXISTS`.
pub const SQLITE_ACCESS_EXISTS: c_int = 0;
/// `SQLITE_ACCESS_READWRITE`.
pub const SQLITE_ACCESS_READWRITE: c_int = 1;
/// `SQLITE_CHECKPOINT_NOOP`.
pub const SQLITE_CHECKPOINT_NOOP: c_int = -1;
/// `SQLITE_CHECKPOINT_PASSIVE`.
pub const SQLITE_CHECKPOINT_PASSIVE: c_int = 0;
/// `SQLITE_CHECKPOINT_FULL`.
pub const SQLITE_CHECKPOINT_FULL: c_int = 1;
/// `SQLITE_CHECKPOINT_RESTART`.
pub const SQLITE_CHECKPOINT_RESTART: c_int = 2;
/// `SQLITE_CHECKPOINT_TRUNCATE`.
pub const SQLITE_CHECKPOINT_TRUNCATE: c_int = 3;
/// `SQLITE_CHANGESET_DATA`.
pub const SQLITE_CHANGESET_DATA: c_int = 1;
/// `SQLITE_CHANGESET_NOTFOUND`.
pub const SQLITE_CHANGESET_NOTFOUND: c_int = 2;
/// `SQLITE_CHANGESET_CONFLICT`.
pub const SQLITE_CHANGESET_CONFLICT: c_int = 3;
/// `SQLITE_CHANGESET_CONSTRAINT`.
pub const SQLITE_CHANGESET_CONSTRAINT: c_int = 4;
/// `SQLITE_CHANGESET_FOREIGN_KEY`.
pub const SQLITE_CHANGESET_FOREIGN_KEY: c_int = 5;
/// `SQLITE_CHANGESET_OMIT`.
pub const SQLITE_CHANGESET_OMIT: c_int = 0;
/// `SQLITE_CHANGESET_REPLACE`.
pub const SQLITE_CHANGESET_REPLACE: c_int = 1;
/// `SQLITE_CHANGESET_ABORT`.
pub const SQLITE_CHANGESET_ABORT: c_int = 2;
/// `SQLITE_CARRAY_INT32`.
pub const SQLITE_CARRAY_INT32: c_int = 0;
/// `SQLITE_CARRAY_INT64`.
pub const SQLITE_CARRAY_INT64: c_int = 1;
/// `SQLITE_CARRAY_DOUBLE`.
pub const SQLITE_CARRAY_DOUBLE: c_int = 2;
/// `SQLITE_CARRAY_TEXT`.
pub const SQLITE_CARRAY_TEXT: c_int = 3;
/// `SQLITE_CARRAY_BLOB`.
pub const SQLITE_CARRAY_BLOB: c_int = 4;
/// `SQLITE_SERIALIZE_NOCOPY`.
pub const SQLITE_SERIALIZE_NOCOPY: c_int = 1;
/// `SQLITE_DESERIALIZE_FREEONCLOSE`.
pub const SQLITE_DESERIALIZE_FREEONCLOSE: c_int = 1;
/// `SQLITE_DESERIALIZE_READONLY`.
pub const SQLITE_DESERIALIZE_READONLY: c_int = 4;

/// The version of SQLite this library's interface is that of.
pub(crate) const VERSION: &CStr = c"3.51.0-eggdb";
/// The same as a number.
pub(crate) const VERSION_NUMBER: c_int = 3_051_000;

/// The English text SQLite gives a result code.
pub(crate) fn error_text(code: c_int) -> &'static CStr {
    match code {
        SQLITE_ROW => return c"another row available",
        SQLITE_DONE => return c"no more rows available",
        516 => return c"abort due to ROLLBACK",
        _ => {}
    }
    match code & 0xff {
        SQLITE_OK => c"not an error",
        SQLITE_ERROR => c"SQL logic error",
        SQLITE_INTERNAL => c"internal logic error",
        SQLITE_PERM => c"access permission denied",
        SQLITE_ABORT => c"query aborted",
        SQLITE_BUSY => c"database is locked",
        SQLITE_LOCKED => c"database table is locked",
        SQLITE_NOMEM => c"out of memory",
        SQLITE_READONLY => c"attempt to write a readonly database",
        SQLITE_INTERRUPT => c"interrupted",
        SQLITE_IOERR => c"disk I/O error",
        SQLITE_CORRUPT => c"database disk image is malformed",
        SQLITE_NOTFOUND => c"unknown operation",
        SQLITE_FULL => c"database or disk is full",
        SQLITE_CANTOPEN => c"unable to open database file",
        SQLITE_PROTOCOL => c"locking protocol",
        SQLITE_SCHEMA => c"database schema has changed",
        SQLITE_TOOBIG => c"string or blob too big",
        SQLITE_CONSTRAINT => c"constraint failed",
        SQLITE_MISMATCH => c"datatype mismatch",
        SQLITE_MISUSE => c"bad parameter or other API misuse",
        SQLITE_AUTH => c"authorization denied",
        SQLITE_RANGE => c"column index out of range",
        SQLITE_NOTADB => c"file is not a database",
        SQLITE_NOTICE => c"notification message",
        SQLITE_WARNING => c"warning message",
        _ => c"unknown error",
    }
}
