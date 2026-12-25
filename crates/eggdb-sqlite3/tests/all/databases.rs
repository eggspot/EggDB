//! Databases a program names: files in either format, URIs, and file systems of its own.

use crate::common::{Db, c, directory, text};
use sqlite3::*;
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[test]
fn two_connections_of_a_program_share_a_file() {
    let directory = directory("shared");
    let path = directory.join("shared.db");
    let path = path.to_str().unwrap();
    let (one, other) = (Db::open(path), Db::open(path));
    one.exec("CREATE TABLE t (v); INSERT INTO t VALUES (1)");
    assert_eq!(other.rows("SELECT v FROM t"), ["1"]);
    let reader = Db::open(&format!("file:{path}?mode=ro"));
    assert_eq!(c!(sqlite3_db_readonly(reader.0, ptr::null())), 1);
    assert_eq!(reader.try_exec("INSERT INTO t VALUES (2)"), SQLITE_READONLY);
    let name = c!(sqlite3_db_filename(reader.0, c"main".as_ptr()));
    assert_eq!(
        text(c!(sqlite3_uri_parameter(name, c"mode".as_ptr()))).as_deref(),
        Some("ro")
    );
    assert!(
        text(c!(sqlite3_filename_wal(name)))
            .unwrap()
            .ends_with("shared.db-wal")
    );
}

#[test]
fn a_file_that_is_not_there_is_not_made_when_it_must_exist() {
    let directory = directory("missing");
    let uri = format!("file:{}/none.db?mode=rw", directory.display());
    let uri = CString::new(uri).unwrap();
    let mut db = ptr::null_mut();
    let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI;
    let code = c!(sqlite3_open_v2(
        uri.as_ptr(),
        &raw mut db,
        flags,
        ptr::null()
    ));
    assert_eq!(code, SQLITE_CANTOPEN);
    assert!(!db.is_null());
    c!(sqlite3_close(db));
}

static OPENED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn counted_open(
    _vfs: *mut Sqlite3Vfs,
    name: *const c_char,
    file: *mut Sqlite3File,
    flags: c_int,
    answer: *mut c_int,
) -> c_int {
    OPENED.fetch_add(1, Relaxed);
    let real = c!(sqlite3_vfs_find(ptr::null()));
    // SAFETY: the default file system lives as long as the program.
    let open = unsafe { &*real }.open.unwrap();
    // SAFETY: the arguments are those the library passed, for a file of the same size.
    unsafe { open(real, name, file, flags, answer) }
}

#[test]
fn a_database_lives_in_a_file_system_of_the_program() {
    let real = c!(sqlite3_vfs_find(ptr::null()));
    // SAFETY: the default file system lives as long as the program.
    let mut counting = unsafe { *real };
    counting.name = c"counting".as_ptr();
    counting.open = Some(counted_open);
    let counting = Box::into_raw(Box::new(counting));
    assert_eq!(c!(sqlite3_vfs_register(counting, 0)), SQLITE_OK);
    assert_eq!(c!(sqlite3_vfs_find(c"counting".as_ptr())), counting);
    let directory = directory("vfs");
    let path = directory.join("own.db");
    let uri = format!("file:{}?vfs=counting", path.display());
    let db = Db::open(&uri);
    db.exec("CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('kept')");
    drop(db);
    assert!(OPENED.load(Relaxed) > 1);
    assert!(
        std::fs::read(&path)
            .unwrap()
            .starts_with(b"SQLite format 3\0")
    );
    let again = Db::open(&uri);
    assert_eq!(again.rows("SELECT v FROM t"), ["kept"]);
    drop(again);
    assert_eq!(c!(sqlite3_vfs_unregister(counting)), SQLITE_OK);
    assert!(c!(sqlite3_vfs_find(c"counting".as_ptr())).is_null());
}

static STARTED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn start(
    db: *mut Sqlite3,
    _message: *mut *mut c_char,
    _routines: *const c_void,
) -> c_int {
    if text(c!(sqlite3_db_filename(db, ptr::null()))).is_some_and(|name| name.contains("auto-")) {
        STARTED.fetch_add(1, Relaxed);
    }
    SQLITE_OK
}

#[test]
fn an_extension_starts_on_each_new_connection_and_loading_needs_leave() {
    let directory = directory("extension");
    let path = directory.join("auto-1.db");
    assert_eq!(c!(sqlite3_auto_extension(Some(start))), SQLITE_OK);
    let db = Db::open(path.to_str().unwrap());
    assert_eq!(c!(sqlite3_cancel_auto_extension(Some(start))), 1);
    assert_eq!(STARTED.load(Relaxed), 1);
    let load = || {
        let (path, entry) = (c"/no/such/extension".as_ptr(), ptr::null());
        c!(sqlite3_load_extension(db.0, path, entry, ptr::null_mut()))
    };
    assert_eq!(load(), SQLITE_ERROR);
    assert_eq!(db.message(), "not authorized");
    c!(sqlite3_enable_load_extension(db.0, 1));
    assert_eq!(load(), SQLITE_ERROR);
    assert_ne!(db.message(), "not authorized");
}

#[test]
fn switches_answer_how_they_stand() {
    let db = Db::memory();
    let mut now: c_int = -1;
    let answer = &raw mut now;
    // SAFETY: a switch takes an int and a place for the answer.
    let set =
        |switch: c_int, wanted: c_int| unsafe { sqlite3_db_config(db.0, switch, wanted, answer) };
    assert_eq!(set(1002, 1), SQLITE_OK);
    // SAFETY: the answer is the test's own.
    assert_eq!(unsafe { answer.read() }, 1);
    assert_eq!(db.rows("PRAGMA foreign_keys"), ["1"]);
    db.exec("CREATE TABLE t (v); INSERT INTO t VALUES (1)");
    assert_eq!(set(1009, 1), SQLITE_OK);
    db.exec("VACUUM");
    assert_eq!(set(1009, 0), SQLITE_OK);
    assert_eq!(db.rows("SELECT count(*) FROM sqlite_schema"), ["0"]);
}

#[test]
fn a_checkpoint_empties_the_log_of_an_sqlite_file() {
    let directory = directory("log");
    let path = directory.join("log.db");
    let db = Db::open(&format!("file:{}?format=sqlite", path.display()));
    assert_eq!(db.rows("PRAGMA journal_mode = wal"), ["wal"]);
    db.exec("CREATE TABLE t (v); INSERT INTO t VALUES (1)");
    let (mut log, mut copied) = (-1, -1);
    let main = c"main".as_ptr();
    let look = SQLITE_CHECKPOINT_NOOP;
    c!(sqlite3_wal_checkpoint_v2(
        db.0,
        main,
        look,
        &raw mut log,
        &raw mut copied
    ));
    assert!(log > 0 && copied == 0, "{log} {copied}");
    let mode = SQLITE_CHECKPOINT_TRUNCATE;
    let code = c!(sqlite3_wal_checkpoint_v2(
        db.0,
        main,
        mode,
        &raw mut log,
        &raw mut copied
    ));
    assert_eq!((code, log), (SQLITE_OK, copied));
}
