//! The session extension: changes recorded on one connection and applied on another.

use crate::common::{Db, c, note, taken, text};
use sqlite3::*;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT, n INTEGER)";

fn recorded(db: &Db, sql: &str) -> Vec<u8> {
    let mut session = ptr::null_mut();
    c!(sqlite3session_create(
        db.0,
        c"main".as_ptr(),
        &raw mut session
    ));
    c!(sqlite3session_attach(session, ptr::null()));
    db.exec(sql);
    let (mut length, mut changes) = (0, ptr::null_mut());
    let code = c!(sqlite3session_changeset(
        session,
        &raw mut length,
        &raw mut changes
    ));
    assert_eq!(code, SQLITE_OK);
    c!(sqlite3session_delete(session));
    taken(changes, length as usize)
}

unsafe extern "C" fn keep_ours(
    lines: *mut c_void,
    kind: c_int,
    changes: *mut Sqlite3ChangesetIter,
) -> c_int {
    let (mut table, mut columns, mut operation, mut indirect) = (ptr::null(), 0, 0, 0);
    c!(sqlite3changeset_op(
        changes,
        &raw mut table,
        &raw mut columns,
        &raw mut operation,
        &raw mut indirect,
    ));
    let mut ours = ptr::null_mut();
    let found = c!(sqlite3changeset_conflict(changes, 1, &raw mut ours));
    let ours = match found {
        SQLITE_OK => text(c!(sqlite3_value_text(ours)).cast()).unwrap(),
        _ => "nothing".to_owned(),
    };
    note(
        lines,
        format!("{kind} {operation} {} {ours}", text(table).unwrap()),
    );
    SQLITE_CHANGESET_OMIT
}

fn apply(db: &Db, changes: &[u8], lines: &mut Vec<String>) -> c_int {
    let length = changes.len() as c_int;
    let bytes = changes.as_ptr().cast_mut().cast();
    let lines = ptr::from_mut(lines).cast();
    c!(sqlite3changeset_apply(
        db.0,
        length,
        bytes,
        None,
        Some(keep_ours),
        lines
    ))
}

#[test]
fn recorded_changes_are_made_again_on_another_database() {
    let (from, to) = (Db::memory(), Db::memory());
    let rows = "INSERT INTO t VALUES (1, 'a', 1), (2, 'b', 2), (3, 'c', 3)";
    for db in [&from, &to] {
        db.exec(TABLE);
        db.exec(rows);
    }
    let changes = recorded(
        &from,
        "UPDATE t SET v = 'A' WHERE id = 1; DELETE FROM t WHERE id = 2; INSERT INTO t VALUES (4, 'd', NULL); INSERT INTO t VALUES (5, 'e', 5); DELETE FROM t WHERE id = 5",
    );
    let mut conflicts = Vec::new();
    assert_eq!(
        apply(&to, &changes, &mut conflicts),
        SQLITE_OK,
        "{}",
        to.message()
    );
    assert!(conflicts.is_empty());
    let all = "SELECT * FROM t ORDER BY id";
    assert_eq!(to.rows(all), ["1|A|1", "3|c|3", "4|d|NULL"]);
    assert_eq!(to.rows(all), from.rows(all));

    let (mut length, mut undo) = (0, ptr::null_mut());
    let bytes = changes.as_ptr().cast();
    let size = changes.len() as c_int;
    c!(sqlite3changeset_invert(
        size,
        bytes,
        &raw mut length,
        &raw mut undo
    ));
    let undo = taken(undo, length as usize);
    assert_eq!(apply(&to, &undo, &mut conflicts), SQLITE_OK);
    assert_eq!(to.rows(all), ["1|a|1", "2|b|2", "3|c|3"]);
}

#[test]
fn a_conflict_is_told_and_settled() {
    let (from, to) = (Db::memory(), Db::memory());
    for db in [&from, &to] {
        db.exec(TABLE);
    }
    from.exec("INSERT INTO t VALUES (1, 'a', 1)");
    to.exec("INSERT INTO t VALUES (1, 'other', 1), (2, 'mine', 2)");
    let changes = recorded(
        &from,
        "UPDATE t SET v = 'b'; INSERT INTO t VALUES (2, 'theirs', 2)",
    );
    let mut conflicts = Vec::new();
    assert_eq!(apply(&to, &changes, &mut conflicts), SQLITE_OK);
    assert_eq!(conflicts, ["1 23 t other", "3 18 t mine"]);
    assert_eq!(to.rows("SELECT v FROM t ORDER BY id"), ["other", "mine"]);
    let mut walk = ptr::null_mut();
    let bytes = changes.as_ptr().cast_mut().cast();
    c!(sqlite3changeset_start(
        &raw mut walk,
        changes.len() as c_int,
        bytes
    ));
    assert_eq!(c!(sqlite3changeset_next(walk)), SQLITE_ROW);
    let mut value = ptr::null_mut();
    assert_eq!(c!(sqlite3changeset_old(walk, 1, &raw mut value)), SQLITE_OK);
    assert_eq!(
        text(c!(sqlite3_value_text(value)).cast()).as_deref(),
        Some("a")
    );
    assert_eq!(c!(sqlite3changeset_old(walk, 2, &raw mut value)), SQLITE_OK);
    assert!(value.is_null());
    assert_eq!(c!(sqlite3changeset_finalize(walk)), SQLITE_OK);
}

#[test]
fn a_change_built_by_hand_joins_a_group() {
    let db = Db::memory();
    db.exec(TABLE);
    let mut group = ptr::null_mut();
    c!(sqlite3changegroup_new(&raw mut group));
    c!(sqlite3changegroup_schema(group, db.0, c"main".as_ptr()));
    let nowhere: *mut *mut c_char = ptr::null_mut();
    let table = c"t".as_ptr();
    let begun = c!(sqlite3changegroup_change_begin(
        group,
        SQLITE_INSERT,
        table,
        0,
        nowhere
    ));
    assert_eq!(begun, SQLITE_OK);
    c!(sqlite3changegroup_change_int64(group, 1, 0, 8));
    c!(sqlite3changegroup_change_text(
        group,
        1,
        1,
        c"built".as_ptr(),
        -1
    ));
    c!(sqlite3changegroup_change_null(group, 1, 2));
    assert_eq!(
        c!(sqlite3changegroup_change_finish(group, 0, nowhere)),
        SQLITE_OK
    );
    let (mut length, mut changes) = (0, ptr::null_mut());
    c!(sqlite3changegroup_output(
        group,
        &raw mut length,
        &raw mut changes
    ));
    c!(sqlite3changegroup_delete(group));
    let changes = taken(changes, length as usize);
    assert_eq!(apply(&db, &changes, &mut Vec::new()), SQLITE_OK);
    assert_eq!(db.rows("SELECT * FROM t"), ["8|built|NULL"]);
}
