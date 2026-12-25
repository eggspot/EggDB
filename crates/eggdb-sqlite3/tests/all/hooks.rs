//! What a program is told of and may refuse.

use crate::common::{Db, c, note, text};
use sqlite3::*;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr;

unsafe extern "C" fn note_update(
    lines: *mut c_void,
    what: c_int,
    _database: *const c_char,
    table: *const c_char,
    rowid: i64,
) {
    note(lines, format!("{what} {} {rowid}", text(table).unwrap()));
}

unsafe extern "C" fn note_preupdate(
    lines: *mut c_void,
    db: *mut Sqlite3,
    what: c_int,
    _database: *const c_char,
    _table: *const c_char,
    before: i64,
    after: i64,
) {
    let mut line = format!(
        "{what} {before}>{after} of {}",
        c!(sqlite3_preupdate_count(db))
    );
    let mut value = ptr::null_mut();
    if c!(sqlite3_preupdate_old(db, 1, &raw mut value)) == SQLITE_OK {
        line += &format!(
            " was {}",
            text(c!(sqlite3_value_text(value)).cast()).unwrap()
        );
    }
    if c!(sqlite3_preupdate_new(db, 1, &raw mut value)) == SQLITE_OK {
        line += &format!(
            " is {}",
            text(c!(sqlite3_value_text(value)).cast()).unwrap()
        );
    }
    note(lines, line);
}

#[test]
fn hooks_are_told_of_each_changed_row() {
    let db = Db::memory();
    db.exec("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)");
    let mut updates: Vec<String> = Vec::new();
    let mut previews: Vec<String> = Vec::new();
    let lines = (&raw mut updates).cast();
    c!(sqlite3_update_hook(db.0, Some(note_update), lines));
    c!(sqlite3_preupdate_hook(
        db.0,
        Some(note_preupdate),
        (&raw mut previews).cast()
    ));
    db.exec("INSERT INTO t VALUES (5, 'a'); UPDATE t SET v = 'b'; DELETE FROM t");
    assert_eq!(c!(sqlite3_update_hook(db.0, None, ptr::null_mut())), lines);
    c!(sqlite3_preupdate_hook(db.0, None, ptr::null_mut()));
    db.exec("INSERT INTO t VALUES (6, 'c')");
    assert_eq!(updates, ["18 t 5", "23 t 5", "9 t 5"]);
    assert_eq!(
        previews,
        [
            "18 5>5 of 2 is a",
            "23 5>5 of 2 was a is b",
            "9 5>5 of 2 was b"
        ]
    );
}

unsafe extern "C" fn refuse_commit(_argument: *mut c_void) -> c_int {
    1
}

unsafe extern "C" fn note_rollback(lines: *mut c_void) {
    note(lines, "rolled back".to_owned());
}

#[test]
fn a_commit_hook_turns_a_commit_into_a_rollback() {
    let db = Db::memory();
    db.exec("CREATE TABLE t (v)");
    let mut lines: Vec<String> = Vec::new();
    c!(sqlite3_commit_hook(
        db.0,
        Some(refuse_commit),
        ptr::null_mut()
    ));
    c!(sqlite3_rollback_hook(
        db.0,
        Some(note_rollback),
        (&raw mut lines).cast()
    ));
    assert_eq!(db.try_exec("INSERT INTO t VALUES (1)"), SQLITE_CONSTRAINT);
    assert_eq!(
        c!(sqlite3_extended_errcode(db.0)),
        SQLITE_CONSTRAINT_COMMITHOOK
    );
    c!(sqlite3_commit_hook(db.0, None, ptr::null_mut()));
    c!(sqlite3_rollback_hook(db.0, None, ptr::null_mut()));
    assert_eq!(db.rows("SELECT count(*) FROM t"), ["0"]);
    assert_eq!(lines, ["rolled back"]);
}

unsafe extern "C" fn guard(
    _argument: *mut c_void,
    action: c_int,
    first: *const c_char,
    second: *const c_char,
    _database: *const c_char,
    _inside: *const c_char,
) -> c_int {
    let (first, second) = (text(first), text(second));
    match (action, first.as_deref(), second.as_deref()) {
        (SQLITE_READ, Some("people"), Some("salary")) => SQLITE_IGNORE,
        (SQLITE_READ, Some("secrets"), _) => SQLITE_DENY,
        _ => SQLITE_OK,
    }
}

#[test]
fn an_authorizer_hides_a_column_and_denies_a_table() {
    let db = Db::memory();
    db.exec("CREATE TABLE people (name, salary); INSERT INTO people VALUES ('Ada', 9); CREATE TABLE secrets (s)");
    c!(sqlite3_set_authorizer(db.0, Some(guard), ptr::null_mut()));
    assert_eq!(db.rows("SELECT name, salary FROM people"), ["Ada|NULL"]);
    assert_eq!(db.try_exec("SELECT s FROM secrets"), SQLITE_AUTH);
    assert_eq!(db.message(), "access to secrets.s is prohibited");
    c!(sqlite3_set_authorizer(db.0, None, ptr::null_mut()));
    assert_eq!(db.rows("SELECT salary FROM people"), ["9"]);
}

unsafe extern "C" fn note_event(
    event: c_uint,
    lines: *mut c_void,
    _about: *mut c_void,
    more: *mut c_void,
) -> c_int {
    let line = match event as c_int {
        SQLITE_TRACE_STMT => text(more.cast()).unwrap(),
        SQLITE_TRACE_ROW => "row".to_owned(),
        SQLITE_TRACE_PROFILE => "done".to_owned(),
        _ => "closed".to_owned(),
    };
    note(lines, line);
    0
}

#[test]
fn a_trace_follows_a_statement_from_start_to_end() {
    let mut lines: Vec<String> = Vec::new();
    let db = Db::memory();
    c!(sqlite3_trace_v2(
        db.0,
        15,
        Some(note_event),
        (&raw mut lines).cast()
    ));
    assert_eq!(db.rows("SELECT 1 UNION ALL SELECT 2"), ["1", "2"]);
    drop(db);
    assert_eq!(
        lines,
        [
            "SELECT 1 UNION ALL SELECT 2",
            "row",
            "row",
            "done",
            "closed"
        ]
    );
}

unsafe extern "C" fn stop_at_once(_argument: *mut c_void) -> c_int {
    1
}

unsafe extern "C" fn give_up_after_three(asked: *mut c_void, before: c_int) -> c_int {
    // SAFETY: the test passes a pointer to its counter.
    unsafe { *asked.cast::<c_int>() = before + 1 };
    c_int::from(before < 2)
}

#[test]
fn a_progress_handler_stops_a_statement() {
    let db = Db::memory();
    db.exec("CREATE TABLE n (v); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5000) INSERT INTO n SELECT x FROM c");
    c!(sqlite3_progress_handler(
        db.0,
        10,
        Some(stop_at_once),
        ptr::null_mut()
    ));
    assert_eq!(
        db.try_exec("SELECT count(*) FROM n a WHERE a.v % 7 = 1"),
        SQLITE_INTERRUPT
    );
    c!(sqlite3_progress_handler(db.0, 0, None, ptr::null_mut()));
    assert_eq!(db.rows("SELECT count(*) FROM n"), ["5000"]);
}

#[test]
fn a_busy_handler_decides_how_long_to_wait_for_another_writer() {
    let name = "file:busy-handler?mode=memory&cache=shared";
    let (writer, other) = (Db::open(name), Db::open(name));
    writer.exec("CREATE TABLE t (v); BEGIN IMMEDIATE; INSERT INTO t VALUES (1)");
    assert_eq!(other.try_exec("INSERT INTO t VALUES (2)"), SQLITE_BUSY);
    let mut asked: c_int = 0;
    let counter = (&raw mut asked).cast();
    c!(sqlite3_busy_handler(
        other.0,
        Some(give_up_after_three),
        counter
    ));
    assert_eq!(other.try_exec("INSERT INTO t VALUES (2)"), SQLITE_BUSY);
    assert_eq!(asked, 3);
    writer.exec("COMMIT");
    other.exec("INSERT INTO t VALUES (2)");
    assert_eq!(writer.rows("SELECT v FROM t"), ["1", "2"]);
}
