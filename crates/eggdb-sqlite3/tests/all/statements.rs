//! Statements, their values and what the interface tells of them.

use crate::common::{Db, c, taken, text};
use sqlite3::*;
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr;

#[test]
fn values_keep_their_storage_class_and_convert_as_sqlite_does() {
    let db = Db::memory();
    let statement = db.prepare("SELECT 12, 1.5, '12abc', x'6100', NULL, 1.0");
    assert_eq!(statement.step(), SQLITE_ROW);
    let class = |at| c!(sqlite3_column_type(statement.0, at));
    let classes: Vec<c_int> = (0..6).map(class).collect();
    assert_eq!(
        classes,
        [
            SQLITE_INTEGER,
            SQLITE_FLOAT,
            SQLITE_TEXT,
            SQLITE_BLOB,
            SQLITE_NULL,
            SQLITE_FLOAT
        ]
    );
    assert_eq!(c!(sqlite3_column_int(statement.0, 2)), 12);
    assert_eq!(c!(sqlite3_column_int(statement.0, 1)), 1);
    assert_eq!(c!(sqlite3_column_bytes(statement.0, 3)), 2);
    assert_eq!(
        text(c!(sqlite3_column_text(statement.0, 5)).cast()).as_deref(),
        Some("1.0")
    );
    assert_eq!(c!(sqlite3_column_type(statement.0, 6)), SQLITE_NULL);
    assert_eq!(c!(sqlite3_data_count(statement.0)), 6);
    let value = c!(sqlite3_column_value(statement.0, 2));
    let copy = c!(sqlite3_value_dup(value));
    assert_eq!(statement.step(), SQLITE_DONE);
    assert_eq!(
        text(c!(sqlite3_value_text(copy)).cast()).as_deref(),
        Some("12abc")
    );
    assert_eq!(c!(sqlite3_value_numeric_type(copy)), SQLITE_TEXT);
    c!(sqlite3_value_free(copy));
}

#[test]
fn text_goes_in_and_out_as_utf16() {
    let db = Db::memory();
    let sql: Vec<u16> = "SELECT ?1 AS größe; rest"
        .encode_utf16()
        .chain([0])
        .collect();
    let mut statement = ptr::null_mut();
    let mut tail = ptr::null();
    let code = c!(sqlite3_prepare16_v2(
        db.0,
        sql.as_ptr().cast(),
        -1,
        &raw mut statement,
        &raw mut tail,
    ));
    assert_eq!(code, SQLITE_OK);
    let passed = tail as usize - sql.as_ptr() as usize;
    assert_eq!(passed, "SELECT ?1 AS größe;".encode_utf16().count() * 2);
    let word: Vec<u16> = "日本𝄞".encode_utf16().collect();
    let bytes = (word.len() * 2) as c_int;
    let bound = c!(sqlite3_bind_text16(
        statement,
        1,
        word.as_ptr().cast(),
        bytes,
        None
    ));
    assert_eq!(bound, SQLITE_OK);
    assert_eq!(c!(sqlite3_step(statement)), SQLITE_ROW);
    assert_eq!(c!(sqlite3_column_bytes16(statement, 0)), bytes);
    assert_eq!(c!(sqlite3_column_bytes(statement, 0)), 10);
    let shown = c!(sqlite3_column_text(statement, 0));
    assert_eq!(text(shown.cast()).as_deref(), Some("日本𝄞"));
    c!(sqlite3_finalize(statement));
}

#[test]
fn a_statement_tells_its_text_parameters_and_columns() {
    let db = Db::memory();
    db.exec("CREATE TABLE eggs (id INTEGER PRIMARY KEY AUTOINCREMENT, kind VARCHAR(9) COLLATE NOCASE NOT NULL)");
    let statement = db.prepare("SELECT kind AS k, id + 1 FROM eggs WHERE id = :id AND kind = 'x'");
    let name = |pointer: *const c_char| text(pointer);
    assert_eq!(
        name(c!(sqlite3_column_name(statement.0, 0))).as_deref(),
        Some("k")
    );
    assert_eq!(
        name(c!(sqlite3_column_table_name(statement.0, 0))).as_deref(),
        Some("eggs")
    );
    assert_eq!(
        name(c!(sqlite3_column_origin_name(statement.0, 0))).as_deref(),
        Some("kind")
    );
    assert_eq!(
        name(c!(sqlite3_column_database_name(statement.0, 0))).as_deref(),
        Some("main")
    );
    assert_eq!(
        name(c!(sqlite3_column_decltype(statement.0, 0))).as_deref(),
        Some("VARCHAR(9)")
    );
    assert_eq!(name(c!(sqlite3_column_decltype(statement.0, 1))), None);
    assert_eq!(
        c!(sqlite3_bind_parameter_index(statement.0, c":id".as_ptr())),
        1
    );
    assert_eq!(c!(sqlite3_bind_int64(statement.0, 1, 7)), SQLITE_OK);
    let expanded = c!(sqlite3_expanded_sql(statement.0));
    assert_eq!(
        text(expanded).as_deref(),
        Some("SELECT kind AS k, id + 1 FROM eggs WHERE id = 7 AND kind = 'x'")
    );
    c!(sqlite3_free(expanded.cast()));
    assert_eq!(
        text(c!(sqlite3_normalized_sql(statement.0))).as_deref(),
        Some("select kind as k,id+? from eggs where id=? and kind=?")
    );
    assert_eq!(c!(sqlite3_next_stmt(db.0, ptr::null_mut())), statement.0);
    assert!(c!(sqlite3_next_stmt(db.0, statement.0)).is_null());

    let (mut kind, mut order) = (ptr::null(), ptr::null());
    let (mut not_null, mut key, mut counts) = (-1, -1, -1);
    let code = c!(sqlite3_table_column_metadata(
        db.0,
        ptr::null(),
        c"eggs".as_ptr(),
        c"KIND".as_ptr(),
        &raw mut kind,
        &raw mut order,
        &raw mut not_null,
        &raw mut key,
        &raw mut counts,
    ));
    assert_eq!(code, SQLITE_OK);
    assert_eq!(text(kind).as_deref(), Some("VARCHAR(9)"));
    assert_eq!(text(order).as_deref(), Some("NOCASE"));
    assert_eq!((not_null, key, counts), (1, 0, 0));
}

#[test]
fn a_statement_that_cannot_run_fails_when_it_is_prepared() {
    let db = Db::memory();
    let mut statement = ptr::null_mut();
    let sql = c"SELECT nope FROM sqlite_schema";
    let nowhere = ptr::null_mut();
    let code = c!(sqlite3_prepare_v2(
        db.0,
        sql.as_ptr(),
        -1,
        &raw mut statement,
        nowhere
    ));
    assert_eq!(code, SQLITE_ERROR);
    assert!(statement.is_null());
    assert!(db.message().contains("nope"));
    assert_eq!(c!(sqlite3_errcode(db.0)), SQLITE_ERROR);
}

#[test]
fn a_failed_step_names_its_constraint_and_reset_answers_it_again() {
    let db = Db::memory();
    db.exec("CREATE TABLE t (a UNIQUE); INSERT INTO t VALUES (1)");
    let insert = db.prepare("INSERT INTO t VALUES (1)");
    assert_eq!(insert.step(), SQLITE_CONSTRAINT);
    assert_eq!(
        c!(sqlite3_extended_errcode(db.0)),
        SQLITE_CONSTRAINT | (8 << 8)
    );
    assert_eq!(c!(sqlite3_reset(insert.0)), SQLITE_CONSTRAINT);
    c!(sqlite3_extended_result_codes(db.0, 1));
    assert_eq!(insert.step(), SQLITE_CONSTRAINT | (8 << 8));
}

#[test]
fn a_table_of_rows_comes_as_one_array() {
    let db = Db::memory();
    let mut cells = ptr::null_mut();
    let (mut rows, mut columns) = (0, 0);
    let sql = c"SELECT 1 AS a, NULL AS b UNION ALL SELECT 2, 'x'";
    let code = c!(sqlite3_get_table(
        db.0,
        sql.as_ptr(),
        &raw mut cells,
        &raw mut rows,
        &raw mut columns,
        ptr::null_mut(),
    ));
    assert_eq!((code, rows, columns), (SQLITE_OK, 2, 2));
    // SAFETY: the array holds a name for each column and a cell for each value.
    let array = unsafe { std::slice::from_raw_parts(cells, 6) };
    let shown: Vec<Option<String>> = array.iter().map(|cell| text(*cell)).collect();
    let expected = [Some("a"), Some("b"), Some("1"), None, Some("2"), Some("x")];
    assert_eq!(shown, expected.map(|cell| cell.map(str::to_owned)));
    c!(sqlite3_free_table(cells));
}

#[test]
fn a_connection_closes_once_its_statements_are_finished() {
    let mut db = ptr::null_mut();
    c!(sqlite3_open(c":memory:".as_ptr(), &raw mut db));
    let mut statement = ptr::null_mut();
    let nowhere = ptr::null_mut();
    c!(sqlite3_prepare_v2(
        db,
        c"SELECT 1".as_ptr(),
        -1,
        &raw mut statement,
        nowhere
    ));
    assert_eq!(c!(sqlite3_close(db)), SQLITE_BUSY);
    assert_eq!(c!(sqlite3_close_v2(db)), SQLITE_OK);
    assert_eq!(c!(sqlite3_step(statement)), SQLITE_ROW);
    assert_eq!(c!(sqlite3_finalize(statement)), SQLITE_OK);
}

#[test]
fn printf_fills_sql_in() {
    let name = CString::new("O'Neil").unwrap();
    let text_of = |pointer: *mut c_char| {
        let shown = text(pointer).unwrap();
        c!(sqlite3_free(pointer.cast()));
        shown
    };
    // SAFETY: the format asks for a text, an int and a double, which follow.
    let made = unsafe {
        sqlite3_mprintf(
            c"%Q, %05d, %.2f".as_ptr(),
            name.as_ptr(),
            42 as c_int,
            2.5f64,
        )
    };
    assert_eq!(text_of(made), "'O''Neil', 00042, 2.50");
    let mut buffer = [1u8; 8];
    // SAFETY: the buffer has eight bytes, and the format asks for a text.
    unsafe {
        sqlite3_snprintf(
            8,
            buffer.as_mut_ptr().cast(),
            c"%s!".as_ptr(),
            c"overlong".as_ptr(),
        )
    };
    assert_eq!(&buffer, b"overlon\0");
    let growing = c!(sqlite3_str_new(ptr::null_mut()));
    c!(sqlite3_str_appendall(growing, c"egg".as_ptr()));
    c!(sqlite3_str_appendchar(growing, 2, b's' as c_char));
    assert_eq!(c!(sqlite3_str_length(growing)), 5);
    assert_eq!(text_of(c!(sqlite3_str_finish(growing))), "eggss");
}

#[test]
fn a_blob_is_read_and_written_in_pieces() {
    let db = Db::memory();
    db.exec(
        "CREATE TABLE files (name TEXT, body BLOB); INSERT INTO files VALUES ('a', zeroblob(6))",
    );
    let mut blob = ptr::null_mut();
    let open = |writes, blob: *mut *mut Sqlite3Blob| {
        let (main, files, body) = (c"main".as_ptr(), c"files".as_ptr(), c"body".as_ptr());
        c!(sqlite3_blob_open(db.0, main, files, body, 1, writes, blob))
    };
    assert_eq!(open(1, &raw mut blob), SQLITE_OK);
    assert_eq!(c!(sqlite3_blob_bytes(blob)), 6);
    assert_eq!(
        c!(sqlite3_blob_write(blob, b"egg".as_ptr().cast(), 3, 2)),
        SQLITE_OK
    );
    assert_eq!(
        c!(sqlite3_blob_write(blob, b"egg".as_ptr().cast(), 3, 4)),
        SQLITE_ERROR
    );
    assert_eq!(db.rows("SELECT hex(body) FROM files"), ["000065676700"]);
    let mut piece = [0u8; 3];
    let into: *mut c_void = piece.as_mut_ptr().cast();
    assert_eq!(c!(sqlite3_blob_read(blob, into, 3, 2)), SQLITE_OK);
    assert_eq!(&piece, b"egg");
    db.exec("UPDATE files SET body = x'00'");
    assert_eq!(c!(sqlite3_blob_read(blob, into, 1, 0)), SQLITE_ABORT);
    assert_eq!(c!(sqlite3_blob_close(blob)), SQLITE_OK);
    let missing = c!(sqlite3_blob_open(
        db.0,
        c"main".as_ptr(),
        c"files".as_ptr(),
        c"body".as_ptr(),
        9,
        0,
        &raw mut blob,
    ));
    assert_eq!(missing, SQLITE_ERROR);
    assert_eq!(db.message(), "no such rowid: 9");
}

#[test]
fn a_database_becomes_bytes_and_bytes_a_database() {
    let db = Db::memory();
    db.exec("CREATE TABLE t (a, b TEXT); INSERT INTO t VALUES (1, 'x'), (2.5, NULL)");
    let mut length = 0;
    let bytes = c!(sqlite3_serialize(
        db.0,
        c"main".as_ptr(),
        &raw mut length,
        0
    ));
    let image = taken(bytes.cast(), length as usize);
    assert!(image.starts_with(b"SQLite format 3\0"));
    let other = Db::memory();
    let size = image.len() as i64;
    let start = image.as_ptr().cast_mut();
    let code = c!(sqlite3_deserialize(
        other.0,
        c"main".as_ptr(),
        start,
        size,
        size,
        0
    ));
    assert_eq!(code, SQLITE_OK, "{}", other.message());
    assert_eq!(other.rows("SELECT * FROM t"), ["1|x", "2.5|NULL"]);
    other.exec("INSERT INTO t VALUES (3, 'more')");
    let again = c!(sqlite3_serialize(
        other.0,
        c"main".as_ptr(),
        &raw mut length,
        0
    ));
    let image = taken(again.cast(), length as usize);
    assert!(image.windows(4).any(|part| part == b"more"));
}
