//! Functions, window functions and collating sequences a program defines.

use crate::common::{Db, c, text};
use sqlite3::*;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

fn argument(arguments: *mut *mut Sqlite3Value, at: usize) -> *mut Sqlite3Value {
    // SAFETY: the library passes as many values as the call has.
    let place = unsafe { arguments.add(at) };
    // SAFETY: as above.
    unsafe { place.read() }
}

unsafe extern "C" fn total_step(
    context: *mut Sqlite3Context,
    _count: c_int,
    arguments: *mut *mut Sqlite3Value,
) {
    let total = c!(sqlite3_aggregate_context(context, 8)).cast::<i64>();
    let more = c!(sqlite3_value_int64(argument(arguments, 0)));
    // SAFETY: the group's zeroed memory holds one i64.
    unsafe { *total += more };
}

unsafe extern "C" fn total_inverse(
    context: *mut Sqlite3Context,
    _count: c_int,
    arguments: *mut *mut Sqlite3Value,
) {
    let total = c!(sqlite3_aggregate_context(context, 8)).cast::<i64>();
    let less = c!(sqlite3_value_int64(argument(arguments, 0)));
    // SAFETY: the group's memory holds one i64.
    unsafe { *total -= less };
}

unsafe extern "C" fn total_value(context: *mut Sqlite3Context) {
    let total = c!(sqlite3_aggregate_context(context, 8)).cast::<i64>();
    // SAFETY: the group's memory holds one i64.
    let total = unsafe { *total };
    c!(sqlite3_result_int64(context, total));
}

#[test]
fn a_window_function_moves_with_its_frame() {
    let db = Db::memory();
    let code = c!(sqlite3_create_window_function(
        db.0,
        c"moving".as_ptr(),
        1,
        SQLITE_UTF8,
        ptr::null_mut(),
        Some(total_step),
        Some(total_value),
        Some(total_value),
        Some(total_inverse),
        None,
    ));
    assert_eq!(code, SQLITE_OK);
    db.exec("CREATE TABLE n (v INTEGER); INSERT INTO n VALUES (1), (2), (3), (4)");
    let sql = "SELECT moving(v) OVER (ORDER BY v ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM n";
    assert_eq!(db.rows(sql), ["1", "3", "5", "7"]);
    assert_eq!(db.rows("SELECT moving(v) FROM n"), ["10"]);
}

unsafe extern "C" fn backwards(
    _data: *mut c_void,
    left_length: c_int,
    left: *const c_void,
    right_length: c_int,
    right: *const c_void,
) -> c_int {
    // SAFETY: the library passes texts of these lengths.
    let left = unsafe { std::slice::from_raw_parts(left.cast::<u8>(), left_length as usize) };
    // SAFETY: as above.
    let right = unsafe { std::slice::from_raw_parts(right.cast::<u8>(), right_length as usize) };
    right.cmp(left) as c_int
}

unsafe extern "C" fn define_on_demand(
    _argument: *mut c_void,
    db: *mut Sqlite3,
    encoding: c_int,
    name: *const c_char,
) {
    c!(sqlite3_create_collation(
        db,
        name,
        encoding,
        ptr::null_mut(),
        Some(backwards)
    ));
}

#[test]
fn a_collating_sequence_is_asked_for_and_orders() {
    let db = Db::memory();
    db.exec("CREATE TABLE w (v TEXT); INSERT INTO w VALUES ('a'), ('c'), ('b')");
    let code = c!(sqlite3_collation_needed(
        db.0,
        ptr::null_mut(),
        Some(define_on_demand)
    ));
    assert_eq!(code, SQLITE_OK);
    assert_eq!(
        db.rows("SELECT v FROM w ORDER BY v COLLATE backwards"),
        ["c", "b", "a"]
    );
}

unsafe extern "C" fn folded(
    _data: *mut c_void,
    left_length: c_int,
    left: *const c_void,
    right_length: c_int,
    right: *const c_void,
) -> c_int {
    let lower = |text: *const c_void, length: c_int| {
        // SAFETY: the library passes as many bytes as it says.
        unsafe { std::slice::from_raw_parts(text.cast::<u8>(), length as usize) }
            .to_ascii_lowercase()
    };
    lower(left, left_length).cmp(&lower(right, right_length)) as c_int
}

#[test]
fn a_column_and_its_index_go_by_the_program_s_collating_sequence() {
    let directory = crate::common::directory("own-collation");
    let path = directory.join("words.db");
    let path = path.to_str().unwrap();
    let define = |db: &Db| {
        c!(sqlite3_create_collation(
            db.0,
            c"folded".as_ptr(),
            SQLITE_UTF8,
            ptr::null_mut(),
            Some(folded)
        ))
    };
    let db = Db::open(path);
    assert_eq!(define(&db), SQLITE_OK);
    db.exec(
        "CREATE TABLE w (v TEXT COLLATE folded UNIQUE); INSERT INTO w VALUES ('b'), ('A'), ('c')",
    );
    assert_eq!(db.rows("SELECT v FROM w WHERE v = 'a'"), ["A"]);
    assert_eq!(db.rows("SELECT v FROM w ORDER BY v"), ["A", "b", "c"]);
    assert_eq!(db.try_exec("INSERT INTO w VALUES ('B')"), SQLITE_CONSTRAINT);
    drop(db);
    let later = Db::open(path);
    assert_eq!(later.rows("SELECT count(*) FROM w"), ["3"]);
    assert_eq!(later.try_exec("SELECT v FROM w ORDER BY v"), SQLITE_ERROR);
    assert!(
        later
            .message()
            .contains("no such collation sequence: folded")
    );
    assert_eq!(define(&later), SQLITE_OK);
    assert_eq!(later.rows("SELECT v FROM w WHERE v > 'B'"), ["c"]);
}

unsafe extern "C" fn cached(
    context: *mut Sqlite3Context,
    _count: c_int,
    _arguments: *mut *mut Sqlite3Value,
) {
    let made = c!(sqlite3_user_data(context)).cast::<i64>();
    if c!(sqlite3_get_auxdata(context, 0)).is_null() {
        // SAFETY: the test passes a pointer to its counter.
        unsafe { *made += 1 };
        c!(sqlite3_set_auxdata(context, 0, made.cast(), None));
    }
    c!(sqlite3_result_int(context, 1));
}

#[test]
fn a_function_keeps_what_it_made_of_a_constant_argument() {
    let db = Db::memory();
    let mut made = 0i64;
    let data = (&raw mut made).cast();
    let (none, last) = (None, None);
    c!(sqlite3_create_function(
        db.0,
        c"cached".as_ptr(),
        1,
        1,
        data,
        Some(cached),
        none,
        last
    ));
    db.exec("CREATE TABLE n (v); INSERT INTO n VALUES (1), (2), (3)");
    assert_eq!(db.rows("SELECT sum(cached('same') + v * 0) FROM n"), ["3"]);
    assert_eq!(made, 1);
}

unsafe extern "C" fn count_rows_of(
    context: *mut Sqlite3Context,
    _count: c_int,
    _arguments: *mut *mut Sqlite3Value,
) {
    let db = c!(sqlite3_context_db_handle(context));
    let mut statement = ptr::null_mut();
    let sql = c"SELECT count(*) FROM n";
    let nowhere = ptr::null_mut();
    c!(sqlite3_prepare_v2(
        db,
        sql.as_ptr(),
        -1,
        &raw mut statement,
        nowhere
    ));
    c!(sqlite3_step(statement));
    c!(sqlite3_result_value(
        context,
        c!(sqlite3_column_value(statement, 0))
    ));
    c!(sqlite3_finalize(statement));
}

#[test]
fn a_function_runs_sql_on_the_connection_that_calls_it() {
    let db = Db::memory();
    let none = ptr::null_mut();
    let function = Some(count_rows_of as _);
    c!(sqlite3_create_function(
        db.0,
        c"rows_now".as_ptr(),
        0,
        1,
        none,
        function,
        None,
        None
    ));
    db.exec("CREATE TABLE n (v); INSERT INTO n VALUES (1), (2)");
    assert_eq!(db.rows("SELECT rows_now()"), ["2"]);
    db.exec("BEGIN; INSERT INTO n VALUES (3)");
    assert_eq!(db.rows("SELECT rows_now()"), ["3"]);
    db.exec("COMMIT");
}

unsafe extern "C" fn read_pointer(
    context: *mut Sqlite3Context,
    _count: c_int,
    arguments: *mut *mut Sqlite3Value,
) {
    let value = argument(arguments, 0);
    let number = c!(sqlite3_value_pointer(value, c"number".as_ptr())).cast::<i64>();
    if number.is_null() {
        c!(sqlite3_result_error_code(context, SQLITE_MISMATCH));
        return;
    }
    // SAFETY: the test binds a pointer to its number.
    let number = unsafe { *number };
    c!(sqlite3_result_int64(context, number));
}

#[test]
fn a_pointer_reaches_the_function_it_is_for_and_nobody_else() {
    let db = Db::memory();
    let none = ptr::null_mut();
    let function = Some(read_pointer as _);
    c!(sqlite3_create_function(
        db.0,
        c"at".as_ptr(),
        1,
        1,
        none,
        function,
        None,
        None
    ));
    let mut number = 77i64;
    let statement = db.prepare("SELECT at(?1), typeof(?1) = 'null'");
    let pointer = (&raw mut number).cast();
    c!(sqlite3_bind_pointer(
        statement.0,
        1,
        pointer,
        c"number".as_ptr(),
        None
    ));
    assert_eq!(statement.step(), SQLITE_ROW);
    assert_eq!(c!(sqlite3_column_int(statement.0, 0)), 77);
    let refused = db.try_exec("SELECT at('number')");
    assert_eq!(refused, SQLITE_MISMATCH);
    assert_eq!(
        text(c!(sqlite3_errmsg(db.0))).as_deref(),
        Some("datatype mismatch")
    );
}
