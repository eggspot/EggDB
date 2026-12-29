//! Databases whose tables live in an SQLite file: `Database::open` opens the file as it is, and
//! every commit is written into it.

use crate::common::TempPath;
use eggdb::sql::{Dialect, Value};
use eggdb::{Database, ErrorKind, Options};
use eggdb_sqlite_format::{
    CheckedTree, JournalMode, OpenSettings, SqliteDatabase, SqliteFile, SqliteValue,
};

fn new_file(path: &TempPath, statements: &str) -> Database {
    let db = Database::open_with(path.path(), Options::new().sqlite_file(true)).unwrap();
    assert!(db.is_sqlite_file());
    run(&db, statements);
    db
}

fn run(db: &Database, statements: &str) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    db.sql_store()
        .session(Dialect::Sqlite)
        .execute(statements, &mut |result| rows.extend(result.rows))
        .unwrap_or_else(|error| panic!("{statements}: {error}"));
    rows
}

fn file_rows(path: &TempPath, table: &str) -> Vec<(i64, Vec<SqliteValue>)> {
    let file = SqliteFile::open(path.path()).unwrap();
    let entry = file
        .schema()
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == table)
        .unwrap();
    file.rows(entry.root_page)
        .unwrap()
        .into_iter()
        .map(|row| (row.rowid, row.values))
        .collect()
}

fn check(path: &TempPath) {
    let mut file = SqliteDatabase::open(path.path(), OpenSettings::default()).unwrap();
    file.begin_read().unwrap();
    let trees: Vec<CheckedTree> = file
        .schema_rows()
        .unwrap()
        .into_iter()
        .filter(|(_, entry)| entry.root_page > 0)
        .map(|(_, entry)| CheckedTree {
            root: entry.root_page,
            orders: None,
        })
        .collect();
    assert_eq!(file.check_structure(&trees, 20), Vec::<String>::new());
}

fn text(value: &str) -> SqliteValue {
    SqliteValue::Text(value.to_owned())
}

#[test]
fn commits_go_into_the_file_and_a_rolled_back_block_does_not() {
    let path = TempPath::new("sqlite-link");
    let db = new_file(
        &path,
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT UNIQUE);
         CREATE TABLE plain (v);
         CREATE INDEX longest ON notes (length(body) DESC) WHERE body IS NOT NULL;
         INSERT INTO notes (body) VALUES ('first'), ('second'), (NULL);
         INSERT INTO plain VALUES (1), ('two'), (3.5);",
    );
    assert_eq!(
        file_rows(&path, "notes"),
        [
            (1, vec![SqliteValue::Null, text("first")]),
            (2, vec![SqliteValue::Null, text("second")]),
            (3, vec![SqliteValue::Null, SqliteValue::Null]),
        ]
    );
    run(
        &db,
        "BEGIN; DELETE FROM notes; UPDATE plain SET v = 0; ROLLBACK",
    );
    assert_eq!(file_rows(&path, "notes").len(), 3);
    run(
        &db,
        "BEGIN; UPDATE notes SET body = 'changed' WHERE id = 2; DELETE FROM plain WHERE rowid = 1;
         INSERT INTO plain (rowid, v) VALUES (10, 'ten'); COMMIT",
    );
    assert_eq!(file_rows(&path, "notes")[1].1[1], text("changed"));
    let rowids: Vec<i64> = file_rows(&path, "plain")
        .iter()
        .map(|(rowid, _)| *rowid)
        .collect();
    assert_eq!(rowids, [2, 3, 10]);
    let file = SqliteFile::open(path.path()).unwrap();
    let longest = file
        .schema()
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == "longest")
        .unwrap();
    assert_eq!(
        file.index_records(longest.root_page).unwrap(),
        [
            vec![SqliteValue::Integer(7), SqliteValue::Integer(2)],
            vec![SqliteValue::Integer(5), SqliteValue::Integer(1)],
        ]
    );
    check(&path);
}

#[test]
fn a_file_is_read_back_with_its_rowids_defaults_collations_and_header_values() {
    let path = TempPath::new("sqlite-read-back");
    let db = new_file(
        &path,
        "CREATE TABLE people (name TEXT COLLATE NOCASE PRIMARY KEY, age INTEGER);
         CREATE TABLE codes (code TEXT, n INTEGER, PRIMARY KEY (n, code)) WITHOUT ROWID;
         CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
         INSERT INTO people VALUES ('Ann', 30), ('bob', 40);
         INSERT INTO codes VALUES ('b', 2), ('a', 2), ('c', 1);
         INSERT INTO counted (v) VALUES ('x'), ('y'), ('z');
         DELETE FROM counted WHERE id = 3;
         ALTER TABLE people ADD COLUMN city TEXT DEFAULT 'Huế';
         PRAGMA user_version = 7;
         PRAGMA application_id = 1163347268;",
    );
    db.close().unwrap();
    let db = Database::open(path.path()).unwrap();
    assert_eq!(db.sqlite_file_warnings(), Vec::<String>::new());
    assert_eq!(
        run(&db, "SELECT name, city FROM people WHERE name = 'ANN'"),
        [[Value::Text("Ann".into()), Value::Text("Huế".into())]]
    );
    assert_eq!(
        run(&db, "SELECT code FROM codes ORDER BY n, code"),
        [
            [Value::Text("c".into())],
            [Value::Text("a".into())],
            [Value::Text("b".into())]
        ]
    );
    run(&db, "INSERT INTO counted (v) VALUES ('after')");
    assert_eq!(
        run(&db, "SELECT max(id) FROM counted"),
        [[Value::BigInt(4)]]
    );
    assert_eq!(
        run(&db, "PRAGMA user_version; PRAGMA application_id"),
        [[Value::BigInt(7)], [Value::BigInt(1_163_347_268)]]
    );
    check(&path);
}

#[test]
fn a_commit_another_program_made_is_seen_and_its_lock_is_respected() {
    let path = TempPath::new("sqlite-shared");
    let db = new_file(
        &path,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'a')",
    );
    db.close().unwrap();
    let mut other = SqliteDatabase::open(path.path(), OpenSettings::default()).unwrap();
    other.begin_write().unwrap();
    let root = other
        .schema_rows()
        .unwrap()
        .into_iter()
        .find(|(_, entry)| entry.name == "t")
        .unwrap()
        .1
        .root_page;
    other
        .put_row(root, 2, &[SqliteValue::Null, text("b")])
        .unwrap();
    other.commit().unwrap();
    drop(other);
    let db = Database::open(path.path()).unwrap();
    assert_eq!(run(&db, "SELECT count(*) FROM t"), [[Value::BigInt(2)]]);
    let second = Database::open(path.path()).unwrap_err();
    assert_eq!(second.kind(), ErrorKind::Locked);
}

#[test]
fn a_file_in_write_ahead_log_mode_stays_in_it() {
    let path = TempPath::new("sqlite-wal");
    let db = new_file(&path, "CREATE TABLE t (v TEXT)");
    db.close().unwrap();
    let mut file = SqliteDatabase::open(path.path(), OpenSettings::default()).unwrap();
    assert!(file.set_journal_mode(JournalMode::Wal).unwrap());
    drop(file);
    let db = Database::open(path.path()).unwrap();
    run(&db, "INSERT INTO t VALUES ('logged')");
    let mut log = path.path().as_os_str().to_owned();
    log.push("-wal");
    assert!(std::path::Path::new(&log).exists());
    assert_eq!(file_rows(&path, "t"), [(1, vec![text("logged")])]);
    db.close().unwrap();
    assert!(!std::path::Path::new(&log).exists());
    assert_eq!(file_rows(&path, "t"), [(1, vec![text("logged")])]);
    check(&path);
}

#[test]
fn what_an_sqlite_file_cannot_hold_is_refused_and_undone() {
    let path = TempPath::new("sqlite-refused");
    let db = new_file(&path, "CREATE TABLE t (v TEXT)");
    let refused = db.put("key", "value").unwrap_err();
    assert!(
        refused.to_string().contains("an SQLite file cannot hold"),
        "{refused}"
    );
    assert_eq!(db.get("key").unwrap(), None);
    let error = db
        .sql_store()
        .session(Dialect::PostgreSql)
        .execute("CREATE SCHEMA s; CREATE TABLE s.t (v text)", &mut |_| {})
        .unwrap_err();
    assert!(
        error.to_string().contains("whose schema is not main"),
        "{error}"
    );
    assert_eq!(run(&db, "SELECT count(*) FROM t"), [[Value::BigInt(0)]]);
}

#[test]
fn a_read_only_file_is_read_and_never_written() {
    let path = TempPath::new("sqlite-read-only");
    let db = new_file(
        &path,
        "CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('kept')",
    );
    db.close().unwrap();
    let before = std::fs::read(path.path()).unwrap();
    let db = Database::open_with(path.path(), Options::new().read_only(true)).unwrap();
    assert_eq!(run(&db, "SELECT v FROM t"), [[Value::Text("kept".into())]]);
    let refused = db
        .sql_store()
        .session(Dialect::Sqlite)
        .execute("INSERT INTO t VALUES ('no')", &mut |_| {})
        .unwrap_err();
    assert_eq!(refused.state().code(), "25006", "{refused}");
    drop(db);
    assert_eq!(std::fs::read(path.path()).unwrap(), before);
}

#[test]
fn virtual_tables_live_in_the_file_with_their_shadow_tables() {
    let path = TempPath::new("sqlite-virtual");
    let db = new_file(
        &path,
        "CREATE VIRTUAL TABLE notes USING fts5(body);
         INSERT INTO notes VALUES ('one egg'), ('two eggs');
         CREATE VIRTUAL TABLE boxes USING rtree(id, x0, x1);
         INSERT INTO boxes VALUES (1, 2, 3)",
    );
    db.close().unwrap();
    assert_eq!(file_rows(&path, "notes_content").len(), 2);
    assert_eq!(file_rows(&path, "boxes_node").len(), 1);
    let entry = SqliteFile::open(path.path())
        .unwrap()
        .schema()
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == "notes")
        .unwrap();
    assert_eq!((entry.kind.as_str(), entry.root_page), ("table", 0));
    let db = Database::open(path.path()).unwrap();
    assert_eq!(
        run(&db, "SELECT body FROM notes('egg')"),
        vec![vec![Value::Text("one egg".to_owned())]]
    );
    assert_eq!(run(&db, "SELECT id FROM boxes WHERE x1 > 2").len(), 1);
    run(&db, "VACUUM; INSERT INTO notes VALUES ('egg again')");
    assert_eq!(run(&db, "SELECT rowid FROM notes('egg')").len(), 2);
}
