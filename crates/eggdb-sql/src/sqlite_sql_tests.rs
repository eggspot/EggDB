use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Dialect, Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<Vec<String>, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs)
}

/// The rows of the last statement, without the column names and the tag.
fn rows(session: &mut Session<'_>, sql: &str) -> Vec<String> {
    match run(session, sql) {
        Ok(outputs) => {
            let lines: Vec<String> = outputs
                .last()
                .map(|last| last.lines().map(str::to_owned).collect())
                .unwrap_or_default();
            let end = lines.len().saturating_sub(1);
            lines.get(1..end).unwrap_or(&[]).to_vec()
        }
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn names(session: &mut Session<'_>, sql: &str) -> String {
    let outputs = run(session, sql).unwrap();
    let last = outputs.last().unwrap();
    last.lines().next().unwrap_or_default().to_owned()
}

fn message(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(outputs) => panic!("{sql} succeeded: {outputs:?}"),
        Err(error) => error.message().to_owned(),
    }
}

fn sqlite(store: &MemoryStore) -> Session<'_> {
    Session::with_dialect(store, Dialect::Sqlite)
}

#[test]
fn casts_never_fail_and_comparisons_take_the_columns_affinity() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    assert_eq!(
        rows(
            &mut session,
            "SELECT CAST('abc' AS INTEGER), CAST('12.7x' AS INT), CAST('1e2' AS REAL), \
             typeof(CAST('3.0' AS NUMERIC)), CAST(1.0 AS TEXT), hex(CAST(7 AS BLOB))"
        ),
        ["0|12|100.0|integer|1.0|37"]
    );
    rows(
        &mut session,
        "CREATE TABLE a (t TEXT, i INTEGER, u); CREATE INDEX a_t ON a (t); \
         INSERT INTO a VALUES ('5', '5', '5'), ('x', 'x', 'x'), (7, 7, 7)",
    );
    let typed = "SELECT typeof(t), typeof(i), typeof(u) FROM a";
    assert_eq!(
        rows(&mut session, typed),
        [
            "text|integer|text",
            "text|text|text",
            "text|integer|integer"
        ]
    );
    assert_eq!(rows(&mut session, "SELECT i FROM a WHERE t = 5"), ["5"]);
    assert_eq!(rows(&mut session, "SELECT i FROM a WHERE i = '7'"), ["7"]);
    assert_eq!(
        rows(&mut session, "SELECT i FROM a WHERE u = 5"),
        Vec::<String>::new()
    );
    assert_eq!(
        rows(&mut session, "SELECT i FROM a WHERE t IN (5, 7) ORDER BY i"),
        ["5", "7"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT count(*) FROM a x JOIN a y ON x.t = y.i"
        ),
        ["3"]
    );
    assert_eq!(
        rows(&mut session, "SELECT i FROM a WHERE t BETWEEN 4 AND 6"),
        ["5"]
    );
}

#[test]
fn json_is_read_as_json5_and_kept_as_jsonb() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    assert_eq!(
        rows(
            &mut session,
            "SELECT json('{a: [1, +2.5, .5,], \"b\": ''x''}')"
        ),
        ["{\"a\":[1,2.5,0.5],\"b\":\"x\"}"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT hex(jsonb('[1,\"x\"]')), json(jsonb('{\"a\":2}')), typeof(jsonb('1')), \
             jsonb('{\"a\":{\"b\":9}}') ->> '$.a.b'"
        ),
        ["4B13311778|{\"a\":2}|blob|9"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT json_valid('{a:1}'), json_valid('{a:1}', 2), json_valid(jsonb('[]'), 8), \
             json_error_position('[1,2'), json_error_position('[1]')"
        ),
        ["0|1|1|5|0"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT json(jsonb_group_array(value)) FROM json_each('[3,4]')"
        ),
        ["[3,4]"]
    );
    assert_eq!(
        rows(&mut session, "SELECT subtype(json('1')), subtype('1')"),
        ["74|0"]
    );
}

#[test]
fn the_newer_functions_and_aggregates_answer() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE n (v); INSERT INTO n VALUES (1), (2), (4), (9)",
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT median(v), percentile(v, 50), percentile_disc(v, 0.5), string_agg(v, '-') FROM n"
        ),
        ["3.0|3.0|2|1-2-4-9"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT iif(0, 'a', 1, 'b', 'c'), if(NULL, 1), concat('a', NULL, 2), \
             concat_ws(',', 1, NULL, 3), octet_length('é'), unistr('\\0041')"
        ),
        ["b||a2|1,3|2|A"]
    );
}

#[test]
fn result_columns_and_tables_keep_the_case_they_were_written_in() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE People (Id INTEGER PRIMARY KEY, FullName TEXT)",
    );
    assert_eq!(names(&mut session, "SELECT * FROM people"), "Id|FullName");
    assert_eq!(
        names(
            &mut session,
            "SELECT ID, fullname AS Label, count(*), max(id)+1 FROM People"
        ),
        "Id|Label|count(*)|max(id)+1"
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT type, name, tbl_name FROM sqlite_schema"
        ),
        ["table|People|People"]
    );
}

#[test]
fn the_schema_is_a_table_like_any_other() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE a (x, y); CREATE TABLE b (z); CREATE TEMP TABLE c (w); \
         CREATE TEMP VIEW v AS SELECT w FROM c",
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT m.name, p.name FROM sqlite_master m JOIN pragma_table_info(m.name) p \
             WHERE m.type = 'table' ORDER BY m.name, p.cid"
        ),
        ["a|x", "a|y", "b|z"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT name FROM temp.sqlite_schema ORDER BY name"
        ),
        ["c", "v"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT count(*) FROM (SELECT 1 FROM main.sqlite_schema) s"
        ),
        ["2"]
    );
}

#[test]
fn autoincrement_never_gives_a_number_twice_and_its_table_can_be_changed() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, v); INSERT INTO t (v) VALUES (1), (2); \
         DELETE FROM t; INSERT INTO t (v) VALUES (3)",
    );
    assert_eq!(rows(&mut session, "SELECT id FROM t"), ["3"]);
    assert_eq!(rows(&mut session, "SELECT * FROM sqlite_sequence"), ["t|3"]);
    rows(
        &mut session,
        "UPDATE sqlite_sequence SET seq = 100 WHERE name = 't'; INSERT INTO t (v) VALUES (4)",
    );
    assert_eq!(rows(&mut session, "SELECT max(id) FROM t"), ["101"]);
    rows(
        &mut session,
        "DELETE FROM t; DELETE FROM sqlite_sequence; INSERT INTO t (v) VALUES (5)",
    );
    assert_eq!(rows(&mut session, "SELECT id FROM t"), ["1"]);
    rows(&mut session, "INSERT INTO t VALUES (0, 'zero')");
    assert_eq!(
        rows(&mut session, "SELECT count(*) FROM t WHERE id = 0"),
        ["1"]
    );
}

#[test]
fn constraints_settle_conflicts_as_their_clauses_say() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE r (k UNIQUE ON CONFLICT REPLACE, n NOT NULL ON CONFLICT IGNORE, \
         d NOT NULL ON CONFLICT REPLACE DEFAULT 7); \
         INSERT INTO r VALUES (1, 'a', 1); INSERT INTO r VALUES (1, 'b', NULL), (2, NULL, 3)",
    );
    assert_eq!(rows(&mut session, "SELECT * FROM r"), ["1|b|7"]);
    assert!(
        message(&mut session, "INSERT OR ABORT INTO r VALUES (3, NULL, 1)").contains("NOT NULL")
    );
    rows(&mut session, "CREATE TABLE f (k UNIQUE ON CONFLICT FAIL)");
    assert!(message(&mut session, "INSERT INTO f VALUES (1), (2), (1), (3)").contains("UNIQUE"));
    assert_eq!(rows(&mut session, "SELECT k FROM f"), ["1", "2"]);
    rows(
        &mut session,
        "CREATE TABLE c (v CHECK (v > 0)); INSERT OR IGNORE INTO c VALUES (1), (-1), (2)",
    );
    assert_eq!(rows(&mut session, "SELECT v FROM c"), ["1", "2"]);
}

#[test]
fn an_index_can_be_named_and_a_program_listed() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE t (a, b); CREATE INDEX t_a ON t (a); INSERT INTO t VALUES (1, 2)",
    );
    assert_eq!(
        rows(&mut session, "SELECT b FROM t INDEXED BY t_a WHERE a = 1"),
        ["2"]
    );
    assert_eq!(
        rows(&mut session, "SELECT b FROM t NOT INDEXED WHERE a = 1"),
        ["2"]
    );
    assert_eq!(
        message(&mut session, "SELECT b FROM t INDEXED BY nope WHERE a = 1"),
        "no such index: nope"
    );
    assert_eq!(
        names(&mut session, "EXPLAIN SELECT b FROM t WHERE a = 1"),
        "addr|opcode|p1|p2|p3|p4|p5|comment"
    );
}

#[test]
fn a_rename_reaches_triggers_and_foreign_keys() {
    let store = MemoryStore::default();
    let mut session = sqlite(&store);
    rows(
        &mut session,
        "CREATE TABLE p (id INTEGER PRIMARY KEY, n); \
         CREATE TABLE c (p_id REFERENCES p (id)); CREATE TABLE log (n); \
         CREATE TRIGGER note AFTER INSERT ON p BEGIN INSERT INTO log SELECT n FROM p WHERE id = new.id; END; \
         ALTER TABLE p RENAME COLUMN n TO title; ALTER TABLE p RENAME TO parents; \
         INSERT INTO parents VALUES (1, 'x')",
    );
    assert_eq!(rows(&mut session, "SELECT n FROM log"), ["x"]);
    assert_eq!(
        rows(
            &mut session,
            "SELECT sql FROM sqlite_schema WHERE name = 'c'"
        ),
        ["CREATE TABLE c (p_id REFERENCES \"parents\" (id))"]
    );
}
