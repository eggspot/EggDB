use crate::error::SqlState;
use crate::memory_store::MemoryStore;
use crate::restore::{RestoreOptions, restore_dump};
use crate::tests::render;
use crate::{Dialect, Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs.pop().unwrap_or_default())
}

fn answer(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => output,
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn failure(session: &mut Session<'_>, sql: &str) -> SqlError {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error,
    }
}

fn dump(session: &mut Session<'_>) -> String {
    let mut out = Vec::new();
    crate::dump::dump_sql(session, Dialect::PostgreSql, &mut out)
        .unwrap_or_else(|error| panic!("{error}"));
    String::from_utf8(out).unwrap_or_else(|error| panic!("{error}"))
}

fn restored(store: &MemoryStore, script: &str) {
    let mut target = Session::new(store);
    let outcome = restore_dump(
        &mut target,
        &mut script.as_bytes(),
        RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(outcome.error.is_none(), "{:?}\n{script}", outcome.error);
    assert!(outcome.skipped.is_empty(), "{:?}\n{script}", outcome.skipped);
    assert_eq!(dump(&mut target), script);
}

fn uses(session: &mut Session<'_>, query: &str, index: &str) -> bool {
    answer(session, &format!("EXPLAIN {query}")).contains(&format!("using {index} "))
}

#[test]
fn a_unique_index_on_an_expression_keeps_its_values_apart_and_answers_for_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE people (id int PRIMARY KEY, email text, age int);
         INSERT INTO people SELECT n, 'User' || n || '@X.org', n % 90 FROM generate_series(1, 500) n;
         CREATE UNIQUE INDEX people_email ON people (lower(email));
         CREATE INDEX people_sum ON people ((age + id) DESC, email)",
    );
    let again = failure(&mut session, "INSERT INTO people VALUES (900, 'USER7@x.ORG', 1)");
    assert_eq!(again.state(), SqlState::UNIQUE_VIOLATION, "{again}");
    assert_eq!(again.detail(), Some("Key (lower(email))=(user7@x.org) already exists."));
    answer(&mut session, "INSERT INTO people VALUES (901, NULL, 1), (902, NULL, 2)");

    let one = "SELECT id FROM people WHERE lower(email) = 'user42@x.org'";
    assert_eq!(answer(&mut session, one), "id\n42\nSELECT 1");
    assert!(uses(&mut session, one, "people_email"));
    let ranged = "SELECT id FROM people WHERE age + id > 580 ORDER BY age + id DESC, id";
    let with_index = answer(&mut session, ranged);
    answer(&mut session, "DROP INDEX people_sum");
    assert_eq!(answer(&mut session, ranged), with_index);

    answer(&mut session, "UPDATE people SET email = 'new@x.org' WHERE id = 42");
    assert_eq!(answer(&mut session, one), "id\nSELECT 0");
    answer(
        &mut session,
        "INSERT INTO people VALUES (42, 'NEW@x.org', 3) \
         ON CONFLICT (lower(email)) DO UPDATE SET age = excluded.age + 100",
    );
    assert_eq!(
        answer(&mut session, "SELECT id, email, age FROM people WHERE lower(email) = 'new@x.org'"),
        "id|email|age\n42|new@x.org|103\nSELECT 1"
    );
}

#[test]
fn a_partial_index_holds_and_checks_only_the_rows_its_condition_takes() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE jobs (id int PRIMARY KEY, queue text, state text);
         INSERT INTO jobs SELECT n, 'q' || n % 7, CASE WHEN n % 50 = 0 THEN 'open' ELSE 'done' END
         FROM generate_series(1, 400) n;
         CREATE INDEX jobs_open ON jobs (id) WHERE state = 'open';
         CREATE UNIQUE INDEX jobs_running ON jobs (queue) WHERE state = 'running'",
    );
    answer(&mut session, "UPDATE jobs SET state = 'running' WHERE id = 1");
    let second = failure(&mut session, "UPDATE jobs SET state = 'running' WHERE id = 8");
    assert_eq!(second.state(), SqlState::UNIQUE_VIOLATION, "{second}");
    answer(
        &mut session,
        "UPDATE jobs SET state = 'done' WHERE id = 1; UPDATE jobs SET state = 'running' WHERE id = 8",
    );
    assert_eq!(
        answer(&mut session, "SELECT id FROM jobs WHERE state = 'running' AND queue = 'q1'"),
        "id\n8\nSELECT 1"
    );
    let open = "SELECT count(*) FROM jobs WHERE state = 'open' AND id > 100";
    assert_eq!(answer(&mut session, open), "count\n6\nSELECT 1");
    let not_implied = "SELECT id FROM jobs WHERE queue = 'q3' AND id < 20 ORDER BY id";
    assert!(!uses(&mut session, not_implied, "jobs_running"));
    assert_eq!(answer(&mut session, not_implied), "id\n3\n10\n17\nSELECT 3");

    let no_match = failure(
        &mut session,
        "INSERT INTO jobs VALUES (500, 'q1', 'running') ON CONFLICT (queue) DO NOTHING",
    );
    assert_eq!(no_match.state(), SqlState::INVALID_COLUMN_REFERENCE, "{no_match}");
    assert_eq!(
        answer(
            &mut session,
            "INSERT INTO jobs VALUES (500, 'q1', 'running') \
             ON CONFLICT (queue) WHERE state = 'running' DO NOTHING",
        ),
        "INSERT 0 0"
    );
}

#[test]
fn an_exclusion_constraint_keeps_overlapping_ranges_apart() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE stays (room int, during int4range, cancelled boolean DEFAULT false,
           CONSTRAINT stays_apart EXCLUDE USING gist (room WITH =, during WITH &&) WHERE (NOT cancelled));
         INSERT INTO stays VALUES (1, '[1,5)'), (1, '[5,9)'), (2, '[1,9)')",
    );
    let overlap = failure(&mut session, "INSERT INTO stays VALUES (1, '[4,6)')");
    assert_eq!(overlap.state(), SqlState::EXCLUSION_VIOLATION, "{overlap}");
    assert_eq!(
        overlap.message(),
        "conflicting key value violates exclusion constraint \"stays_apart\""
    );
    let covering = failure(&mut session, "INSERT INTO stays VALUES (2, '[0,100)')");
    assert_eq!(covering.state(), SqlState::EXCLUSION_VIOLATION, "{covering}");
    answer(
        &mut session,
        "INSERT INTO stays VALUES (1, '[4,6)', true), (1, NULL, false), (1, 'empty', false), (3, '[4,6)', false)",
    );
    let revived = failure(&mut session, "UPDATE stays SET cancelled = false WHERE cancelled");
    assert_eq!(revived.state(), SqlState::EXCLUSION_VIOLATION, "{revived}");
    assert_eq!(
        answer(&mut session, "INSERT INTO stays VALUES (1, '[2,3)') ON CONFLICT DO NOTHING"),
        "INSERT 0 0"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT contype, pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'stays_apart'"
        ),
        "contype|pg_get_constraintdef\n\
         x|EXCLUDE USING gist (room WITH =, during WITH &&) WHERE ((NOT cancelled))\nSELECT 1"
    );
    let owned = failure(&mut session, "DROP INDEX stays_apart");
    assert_eq!(owned.state(), SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "{owned}");
    answer(
        &mut session,
        "ALTER TABLE stays DROP CONSTRAINT stays_apart; INSERT INTO stays VALUES (1, '[4,6)')",
    );
    let existing = failure(
        &mut session,
        "ALTER TABLE stays ADD EXCLUDE USING gist (room WITH =, during WITH &&)",
    );
    assert_eq!(existing.state(), SqlState::EXCLUSION_VIOLATION, "{existing}");
}

#[test]
fn the_catalogs_and_a_dump_show_every_part_of_an_index() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE t (a int, b text, c int, UNIQUE (a) INCLUDE (c));
         CREATE INDEX t_all ON t (lower(b), a DESC) INCLUDE (c) WHERE a > 0;
         CREATE TABLE stays (room int, during int4range, EXCLUDE USING gist (room WITH =, during WITH &&))",
    );
    assert_eq!(
        answer(&mut session, "SELECT pg_get_indexdef('t_all'::regclass)"),
        "pg_get_indexdef\nCREATE INDEX t_all ON public.t USING btree (lower(b), a DESC) INCLUDE (c) WHERE (a > 0)\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT indnatts, indnkeyatts, indkey FROM pg_index WHERE indexrelid = 't_all'::regclass"
        ),
        "indnatts|indnkeyatts|indkey\n3|2|0 1 3\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT attname FROM pg_attribute WHERE attrelid = 't_all'::regclass ORDER BY attnum"
        ),
        "attname\nlower\na\nc\nSELECT 3"
    );
    let script = dump(&mut session);
    for line in [
        "ALTER TABLE t ADD CONSTRAINT t_a_c_key UNIQUE (a) INCLUDE (c);",
        "CREATE INDEX t_all ON t ((lower(b)), a DESC) INCLUDE (c) WHERE a > 0;",
        "ALTER TABLE stays ADD CONSTRAINT stays_room_during_excl EXCLUDE USING gist (room WITH =, during WITH &&);",
    ] {
        assert!(script.contains(line), "{line}\n{script}");
    }
    restored(&MemoryStore::default(), &script);
}

#[test]
fn altering_a_table_keeps_or_drops_the_indexes_that_read_a_column() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE t (gone int, a int, b text);
         INSERT INTO t VALUES (1, 10, 'X'), (2, 20, 'Y');
         CREATE UNIQUE INDEX t_b ON t (lower(b));
         CREATE INDEX t_partial ON t (a) WHERE b <> 'Z';
         ALTER TABLE t DROP COLUMN gone;
         ALTER TABLE t RENAME COLUMN b TO label",
    );
    let again = failure(&mut session, "INSERT INTO t VALUES (30, 'x')");
    assert_eq!(again.state(), SqlState::UNIQUE_VIOLATION, "{again}");
    assert_eq!(
        answer(&mut session, "SELECT a FROM t WHERE lower(label) = 'y'"),
        "a\n20\nSELECT 1"
    );
    answer(&mut session, "ALTER TABLE t DROP COLUMN label");
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM pg_index WHERE indrelid = 't'::regclass"),
        "count\n0\nSELECT 1"
    );
}

#[test]
fn a_foreign_key_sets_only_the_columns_it_names_on_delete() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE users (tenant int, id int, PRIMARY KEY (tenant, id));
         CREATE TABLE posts (tenant int NOT NULL, id int, author int,
           PRIMARY KEY (tenant, id),
           CONSTRAINT posts_author FOREIGN KEY (tenant, author) REFERENCES users ON DELETE SET NULL (author));
         INSERT INTO users VALUES (1, 1), (1, 2);
         INSERT INTO posts VALUES (1, 10, 1), (1, 11, 2);
         DELETE FROM users WHERE id = 1",
    );
    assert_eq!(
        answer(&mut session, "SELECT tenant, id, author FROM posts ORDER BY id"),
        "tenant|id|author\n1|10|\n1|11|2\nSELECT 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT confdelsetcols, pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'posts_author'"
        ),
        "confdelsetcols|pg_get_constraintdef\n\
         {3}|FOREIGN KEY (tenant, author) REFERENCES users(tenant, id) ON DELETE SET NULL (author)\nSELECT 1"
    );
    let script = dump(&mut session);
    assert!(script.contains("ON DELETE SET NULL (author)"), "{script}");
    restored(&MemoryStore::default(), &script);
    let stranger = failure(
        &mut session,
        "ALTER TABLE posts ADD FOREIGN KEY (tenant, author) REFERENCES users ON DELETE SET NULL (id)",
    );
    assert_eq!(stranger.state(), SqlState::INVALID_COLUMN_REFERENCE, "{stranger}");
}

#[test]
fn statements_an_index_cannot_take_say_why() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE t (a int, b text); CREATE INDEX t_a ON t (a)");
    for (sql, state) in [
        ("CREATE INDEX ON t ((a + random()))", SqlState::INVALID_OBJECT_DEFINITION),
        ("CREATE INDEX ON t (a) WHERE a", SqlState::DATATYPE_MISMATCH),
        ("CREATE INDEX ON t ((count(a)))", SqlState::GROUPING_ERROR),
        ("CREATE INDEX ON t USING hash (a) INCLUDE (b)", SqlState::FEATURE_NOT_SUPPORTED),
        ("CREATE INDEX ON t (lower(missing))", SqlState::UNDEFINED_COLUMN),
        ("ALTER TABLE t ADD UNIQUE ((a + 1))", SqlState::SYNTAX_ERROR),
        ("ALTER TABLE t ADD EXCLUDE (a WITH <)", SqlState::WRONG_OBJECT_TYPE),
        ("BEGIN; DROP INDEX CONCURRENTLY t_a", SqlState::ACTIVE_SQL_TRANSACTION),
        ("ROLLBACK; DROP INDEX CONCURRENTLY t_a CASCADE", SqlState::FEATURE_NOT_SUPPORTED),
    ] {
        let error = failure(&mut session, sql);
        assert_eq!(error.state(), state, "{sql}: {error}");
    }
    answer(&mut session, "DROP INDEX CONCURRENTLY t_a");
}
