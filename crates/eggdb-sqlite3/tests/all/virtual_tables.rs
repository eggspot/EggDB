//! Virtual tables a C program supplies.

use crate::common::{Db, c, text};
use sqlite3::*;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

/// A table of the numbers from 1 to a limit, kept in memory of its own.
#[repr(C)]
struct Numbers {
    base: Sqlite3Vtab,
    values: Vec<i64>,
}

#[repr(C)]
struct NumbersCursor {
    base: Sqlite3VtabCursor,
    at: usize,
    only: Option<i64>,
}

fn numbers<'a>(table: *mut Sqlite3Vtab) -> &'a mut Numbers {
    // SAFETY: the library passes tables this module made, one call at a time.
    unsafe { &mut *table.cast() }
}

fn cursor<'a>(cursor: *mut Sqlite3VtabCursor) -> &'a mut NumbersCursor {
    // SAFETY: the library passes cursors this module made, one call at a time.
    unsafe { &mut *cursor.cast() }
}

unsafe extern "C" fn connect(
    db: *mut Sqlite3,
    _data: *mut c_void,
    count: c_int,
    arguments: *const *const c_char,
    table: *mut *mut Sqlite3Vtab,
    message: *mut *mut c_char,
) -> c_int {
    // SAFETY: the library passes as many texts as it says.
    let arguments = unsafe { std::slice::from_raw_parts(arguments, count as usize) };
    let limit = arguments
        .get(3)
        .and_then(|limit| text(*limit)?.parse::<i64>().ok());
    let Some(limit) = limit else {
        let refusal = c!(sqlite3_vmessage(c"numbers wants a limit"));
        // SAFETY: the library passes memory for a message.
        unsafe { message.write(refusal) };
        return SQLITE_ERROR;
    };
    c!(sqlite3_declare_vtab(
        db,
        c"CREATE TABLE x(value INTEGER, twice HIDDEN)".as_ptr()
    ));
    let made = Box::new(Numbers {
        base: Sqlite3Vtab {
            module: ptr::null(),
            references: 0,
            message: ptr::null_mut(),
        },
        values: (1..=limit).collect(),
    });
    // SAFETY: the library passes memory for the table.
    unsafe { table.write(Box::into_raw(made).cast()) };
    SQLITE_OK
}

unsafe fn sqlite3_vmessage(message: &std::ffi::CStr) -> *mut c_char {
    // SAFETY: the format asks for the text that follows.
    unsafe { sqlite3_mprintf(c"%s".as_ptr(), message.as_ptr()) }
}

unsafe extern "C" fn best_index(_table: *mut Sqlite3Vtab, info: *mut Sqlite3IndexInfo) -> c_int {
    // SAFETY: the library passes its plan for this call.
    let info = unsafe { &mut *info };
    for at in 0..info.constraint_count as usize {
        // SAFETY: the plan has as many constraints as it says.
        let constraint = unsafe { &*info.constraints.add(at) };
        if constraint.usable != 0 && constraint.column == 0 && constraint.operator == 2 {
            // SAFETY: the plan has a usage for each constraint.
            let usage = unsafe { &mut *info.usages.add(at) };
            usage.argument = 1;
            info.index_number = 1;
            break;
        }
    }
    SQLITE_OK
}

unsafe extern "C" fn disconnect(table: *mut Sqlite3Vtab) -> c_int {
    // SAFETY: this module made the table, and the library is done with it.
    drop(unsafe { Box::from_raw(table.cast::<Numbers>()) });
    SQLITE_OK
}

unsafe extern "C" fn open(_table: *mut Sqlite3Vtab, answer: *mut *mut Sqlite3VtabCursor) -> c_int {
    let made = Box::new(NumbersCursor {
        base: Sqlite3VtabCursor {
            table: ptr::null_mut(),
        },
        at: 0,
        only: None,
    });
    // SAFETY: the library passes memory for the cursor.
    unsafe { answer.write(Box::into_raw(made).cast()) };
    SQLITE_OK
}

unsafe extern "C" fn close(cursor: *mut Sqlite3VtabCursor) -> c_int {
    // SAFETY: this module made the cursor, and the library is done with it.
    drop(unsafe { Box::from_raw(cursor.cast::<NumbersCursor>()) });
    SQLITE_OK
}

fn skip_to_match(cursor: &mut NumbersCursor) {
    let values = &numbers(cursor.base.table).values;
    while let (Some(only), Some(value)) = (cursor.only, values.get(cursor.at)) {
        if only == *value {
            break;
        }
        cursor.at += 1;
    }
}

unsafe extern "C" fn filter(
    at: *mut Sqlite3VtabCursor,
    index: c_int,
    _text: *const c_char,
    _count: c_int,
    arguments: *mut *mut Sqlite3Value,
) -> c_int {
    let cursor = cursor(at);
    cursor.at = 0;
    cursor.only = (index == 1).then(|| {
        // SAFETY: the plan asked for one argument.
        let value = unsafe { *arguments };
        c!(sqlite3_value_int64(value))
    });
    skip_to_match(cursor);
    SQLITE_OK
}

unsafe extern "C" fn next(at: *mut Sqlite3VtabCursor) -> c_int {
    let cursor = cursor(at);
    cursor.at += 1;
    skip_to_match(cursor);
    SQLITE_OK
}

unsafe extern "C" fn eof(at: *mut Sqlite3VtabCursor) -> c_int {
    let cursor = cursor(at);
    c_int::from(cursor.at >= numbers(cursor.base.table).values.len())
}

unsafe extern "C" fn column(
    at: *mut Sqlite3VtabCursor,
    context: *mut Sqlite3Context,
    column: c_int,
) -> c_int {
    let cursor = cursor(at);
    let value = numbers(cursor.base.table).values[cursor.at];
    c!(sqlite3_result_int64(context, value * i64::from(column + 1)));
    SQLITE_OK
}

unsafe extern "C" fn rowid(at: *mut Sqlite3VtabCursor, answer: *mut i64) -> c_int {
    // SAFETY: the library passes memory for the rowid.
    unsafe { answer.write(cursor(at).at as i64 + 1) };
    SQLITE_OK
}

unsafe extern "C" fn update(
    table: *mut Sqlite3Vtab,
    count: c_int,
    arguments: *mut *mut Sqlite3Value,
    answer: *mut i64,
) -> c_int {
    // SAFETY: the library passes as many values as it says.
    let arguments = unsafe { std::slice::from_raw_parts(arguments, count as usize) };
    let values = &mut numbers(table).values;
    let old = c!(sqlite3_value_int64(arguments[0])) as usize;
    if count == 1 {
        values.remove(old - 1);
        return SQLITE_OK;
    }
    let value = c!(sqlite3_value_int64(arguments[2]));
    if value < 0 {
        return SQLITE_CONSTRAINT;
    }
    if c!(sqlite3_value_type(arguments[0])) == SQLITE_NULL {
        values.push(value);
        // SAFETY: the library passes memory for the new rowid.
        unsafe { answer.write(values.len() as i64) };
    } else {
        values[old - 1] = value;
    }
    SQLITE_OK
}

static NUMBERS: Sqlite3Module = Sqlite3Module {
    version: 1,
    create: Some(connect),
    connect: Some(connect),
    best_index: Some(best_index),
    disconnect: Some(disconnect),
    destroy: Some(disconnect),
    open: Some(open),
    close: Some(close),
    filter: Some(filter),
    next: Some(next),
    eof: Some(eof),
    column: Some(column),
    rowid: Some(rowid),
    update: Some(update),
    begin: None,
    sync: None,
    commit: None,
    rollback: None,
    find_function: None,
    rename: None,
    savepoint: None,
    release: None,
    rollback_to: None,
    shadow_name: None,
    integrity: None,
};

#[test]
fn a_module_of_the_program_is_read_and_changed_as_a_table() {
    let db = Db::memory();
    let none = ptr::null_mut();
    let code = c!(sqlite3_create_module(
        db.0,
        c"numbers".as_ptr(),
        &raw const NUMBERS,
        none
    ));
    assert_eq!(code, SQLITE_OK);
    assert_eq!(
        db.try_exec("CREATE VIRTUAL TABLE bad USING numbers"),
        SQLITE_ERROR
    );
    assert_eq!(db.message(), "numbers wants a limit");
    db.exec("CREATE VIRTUAL TABLE n USING numbers(4)");
    assert_eq!(db.rows("SELECT * FROM n"), ["1", "2", "3", "4"]);
    assert_eq!(
        db.rows("SELECT value, twice FROM n WHERE value = 3"),
        ["3|6"]
    );
    db.exec("INSERT INTO n (value) VALUES (9); DELETE FROM n WHERE value = 2; UPDATE n SET value = 7 WHERE value = 4");
    assert_eq!(
        db.rows("SELECT value FROM n ORDER BY value"),
        ["1", "3", "7", "9"]
    );
    assert_eq!(
        db.try_exec("INSERT INTO n (value) VALUES (-1)"),
        SQLITE_CONSTRAINT
    );
    db.exec("DROP TABLE n");
    assert_eq!(db.try_exec("SELECT * FROM n"), SQLITE_ERROR);
}

#[test]
fn the_statements_of_the_connection_are_a_table() {
    let db = Db::memory();
    let kept = db.prepare("SELECT 1, 2");
    let query = "SELECT sql, ncol, ro, busy, run FROM sqlite_stmt WHERE sql = 'SELECT 1, 2'";
    assert_eq!(db.rows(query), ["SELECT 1, 2|2|1|0|0"]);
    assert_eq!(kept.rows(), ["1|2"]);
    assert_eq!(db.rows(query), ["SELECT 1, 2|2|1|0|1"]);
}

#[test]
fn an_array_of_the_program_is_a_table() {
    let db = Db::memory();
    db.exec("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3), (4)");
    let statement =
        db.prepare("SELECT id FROM t WHERE id IN (SELECT value FROM carray(?1)) ORDER BY id");
    let wanted = [4i64, 2];
    let items = wanted.as_ptr().cast_mut().cast();
    let kind = SQLITE_CARRAY_INT64;
    assert_eq!(
        c!(sqlite3_carray_bind(statement.0, 1, items, 2, kind, None)),
        SQLITE_OK
    );
    assert_eq!(statement.rows(), ["2", "4"]);
}
