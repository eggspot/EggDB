//! EggDB's reader of SQLite's file format against files SQLite itself writes.

use eggdb_sqlite_format::{SqliteFile, SqliteValue};
use rusqlite::Connection;
use std::path::Path;

fn scratch(name: &str) -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("eggdb-sqlite-files-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    directory.join(name)
}

#[test]
fn files_sqlite_writes_read_back_row_for_row() {
    for wal in [false, true] {
        let path = scratch(if wal { "wal.sqlite" } else { "rollback.sqlite" });
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        if wal {
            connection
                .pragma_update(None, "journal_mode", "WAL")
                .unwrap();
            connection
                .pragma_update(None, "wal_autocheckpoint", 0)
                .unwrap();
        }
        connection
            .execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, score REAL, data BLOB);
                 CREATE INDEX notes_score ON notes(score);
                 CREATE VIEW best AS SELECT id FROM notes WHERE score > 1;",
            )
            .unwrap();
        let long = "x".repeat(20_000);
        for id in 1..=300i64 {
            let body = if id == 7 {
                long.clone()
            } else {
                format!("note {id}")
            };
            connection
                .execute(
                    "INSERT INTO notes VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![id * 3, body, id as f64 / 2.0, vec![id as u8; 3]],
                )
                .unwrap();
        }
        let file = SqliteFile::open(&path).unwrap();
        let schema = file.schema().unwrap();
        let table = schema.iter().find(|entry| entry.name == "notes").unwrap();
        assert!(
            schema
                .iter()
                .any(|entry| entry.kind == "index" && entry.name == "notes_score")
        );
        assert!(
            schema
                .iter()
                .any(|entry| entry.kind == "view" && entry.name == "best")
        );
        let rows = file.rows(table.root_page).unwrap();
        assert_eq!(rows.len(), 300, "wal: {wal}");
        assert_eq!(rows[0].rowid, 3);
        assert_eq!(rows[0].values[0], SqliteValue::Null);
        assert_eq!(rows[6].values[1], SqliteValue::Text(long.clone()));
        assert_eq!(rows[1].values[2], SqliteValue::Real(1.0));
        assert_eq!(rows[299].values[3], SqliteValue::Blob(vec![44; 3]));
        drop(connection);
    }
}

fn integrity(path: &Path) -> String {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap()
}

fn eggdb_runs(path: &Path, statements: &str) {
    let db = eggdb::Database::open(path).unwrap();
    assert!(db.is_sqlite_file());
    db.sql_store()
        .session(eggdb::sql::Dialect::Sqlite)
        .execute(statements, &mut |_| {})
        .unwrap_or_else(|error| panic!("{statements}: {error}"));
    db.close().unwrap();
}

#[test]
fn sqlite_finds_nothing_wrong_with_the_files_eggdb_changes() {
    let modes = [
        "PRAGMA journal_mode = delete",
        "PRAGMA journal_mode = wal",
        "PRAGMA auto_vacuum = full",
        "PRAGMA encoding = 'UTF-16le'",
        "PRAGMA page_size = 512",
    ];
    for (number, mode) in modes.iter().enumerate() {
        let path = scratch(&format!("changed-{number}"));
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(&format!(
                "{mode};
                 CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT COLLATE NOCASE UNIQUE, body);
                 CREATE TABLE tags (tag TEXT PRIMARY KEY, n INT) WITHOUT ROWID;
                 CREATE TABLE plain (a, b);
                 CREATE INDEX by_body ON notes (body DESC, title);
                 CREATE INDEX long_ones ON notes (length(body)) WHERE length(body) > 10;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
                   INSERT INTO notes SELECT i, 'Title ' || i, substr('đường phố', 1, i % 9) || i FROM n;
                 INSERT INTO plain SELECT id, title FROM notes;
                 INSERT INTO tags VALUES ('b', 1), ('a', 2);"
            ))
            .unwrap();
        connection.close().unwrap();
        eggdb_runs(
            &path,
            "BEGIN;
             DELETE FROM notes WHERE id % 3 = 0;
             UPDATE notes SET body = body || ' and more text than before' WHERE id % 5 = 0;
             INSERT INTO notes (title, body) VALUES ('new one', zeroblob(9000)), ('NEWER', 2.5);
             DELETE FROM plain WHERE rowid BETWEEN 10 AND 300;
             UPDATE tags SET n = n + 1;
             INSERT INTO tags VALUES ('c', NULL);
             COMMIT;
             CREATE TABLE added (id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
             INSERT INTO added (v) VALUES ('x'), ('y');
             DROP TABLE plain;
             CREATE INDEX added_v ON added (v)",
        );
        assert_eq!(integrity(&path), "ok", "{mode}");
        let connection = rusqlite::Connection::open(&path).unwrap();
        let count = |sql: &str| {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(count("SELECT count(*) FROM notes"), 500 - 166 + 2, "{mode}");
        assert_eq!(
            count("SELECT id FROM notes WHERE title = 'NEW ONE'"),
            501,
            "{mode}"
        );
        assert_eq!(
            count("SELECT seq FROM sqlite_sequence WHERE name = 'added'"),
            2,
            "{mode}"
        );
        assert_eq!(
            count("SELECT count(*) FROM sqlite_schema WHERE name = 'plain'"),
            0,
            "{mode}"
        );
        connection
            .execute_batch("INSERT INTO added (v) VALUES ('from sqlite'); VACUUM;")
            .unwrap();
        connection.close().unwrap();
        eggdb_runs(&path, "DELETE FROM added WHERE v = 'x'; VACUUM");
        assert_eq!(integrity(&path), "ok", "after both vacuums: {mode}");
    }
}
