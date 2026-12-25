use crate::memory_store::MemoryStore;
use crate::server_view_tests::{run, state};
use crate::{Dialect, Session};

#[test]
fn a_statement_over_an_empty_table_reports_the_type_errors_a_full_one_would() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &["CREATE TABLE people (id integer PRIMARY KEY, name text, born date)"],
    );
    for (sql, expected) in [
        ("SELECT * FROM people WHERE name = 5", "42883"),
        ("SELECT name + 1 FROM people", "42883"),
        ("SELECT * FROM people WHERE id + 1 = 'x'", "22P02"),
        ("SELECT * FROM people WHERE born = 'nonsense'", "22007"),
        ("SELECT * FROM people WHERE id", "42804"),
        ("SELECT * FROM people WHERE id = 1 AND name", "42804"),
        ("SELECT * FROM people WHERE NOT id", "42804"),
        ("SELECT * FROM people WHERE name IN ('a', 5)", "42883"),
        ("SELECT * FROM people WHERE name BETWEEN 1 AND 2", "42883"),
        ("SELECT count(*) FROM people WHERE name = 5", "42883"),
        (
            "SELECT * FROM people a JOIN people b ON a.name = b.id",
            "42883",
        ),
        ("UPDATE people SET id = name", "42804"),
        ("UPDATE people SET born = 'nonsense'", "22007"),
        ("UPDATE people SET name = 'x' WHERE name = 5", "42883"),
        ("DELETE FROM people WHERE name > 3", "42883"),
    ] {
        assert_eq!(state(&mut session, sql), expected, "{sql}");
    }
}

#[test]
fn a_well_typed_statement_over_an_empty_table_stays_quiet() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE people (id integer PRIMARY KEY, name text, born date, seen timestamptz, facts jsonb)",
            "SELECT * FROM people WHERE id = '7' AND name LIKE 'a%' AND born > '2026-01-01'",
            "SELECT id + 1.5, name || id, born - 7, seen - interval '1 day', facts ->> 'a' FROM people",
            "SELECT 10 / (id - 1) FROM people WHERE id BETWEEN '1' AND 5",
            "SELECT * FROM people WHERE id IN (1, '2', NULL) OR NULL OR name IS NULL",
            "SELECT * FROM (SELECT name AS label FROM people) p WHERE label = 'x'",
            "UPDATE people SET name = 5, born = '2026-12-26', facts = '{}'",
            "DELETE FROM people WHERE seen < now()",
        ],
    );
}

#[test]
fn other_dialects_find_type_errors_only_in_rows() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Sqlite);
    run(
        &mut session,
        &[
            "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)",
            "SELECT * FROM people WHERE name = 5",
            "SELECT * FROM people WHERE id",
        ],
    );
}
