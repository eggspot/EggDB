use crate::memory_store::MemoryStore;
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

fn refused(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

fn holds(session: &mut Session<'_>, condition: &str) {
    let answer = answer(session, &format!("SELECT CASE WHEN {condition} THEN 'yes' ELSE 'no' END"));
    assert!(answer.contains("yes"), "{condition}: {answer}");
}

#[test]
fn a_schema_is_created_with_what_it_holds_or_not_at_all() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE SCHEMA hollywood
             CREATE VIEW winners AS SELECT title FROM films WHERE awards > 0
             CREATE TABLE films (title text PRIMARY KEY, awards integer DEFAULT nextval('wins'))
             CREATE SEQUENCE wins
             CREATE INDEX by_awards ON films (awards)",
    );
    answer(&mut session, "INSERT INTO hollywood.films (title) VALUES ('Casablanca')");
    holds(&mut session, "(SELECT title FROM hollywood.winners) = 'Casablanca'");
    holds(&mut session, "to_regclass('public.films') IS NULL");
    holds(&mut session, "current_schema() = 'public'");
    assert_eq!(
        refused(&mut session, "CREATE SCHEMA broken CREATE TABLE a (x int) CREATE VIEW v AS SELECT y FROM a"),
        "42703"
    );
    assert_eq!(refused(&mut session, "CREATE TABLE broken.b (x int)"), "3F000");
    assert_eq!(refused(&mut session, "CREATE SCHEMA other CREATE TABLE public.a (x int)"), "42P15");
    assert_eq!(refused(&mut session, "CREATE SCHEMA IF NOT EXISTS other CREATE TABLE a (x int)"), "0A000");
    assert_eq!(refused(&mut session, "CREATE SCHEMA other CREATE ROLE r"), "42601");
}

#[test]
fn a_view_column_is_renamed_unless_a_view_reads_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE t (a int, b int); INSERT INTO t VALUES (1, 2)");
    answer(&mut session, "CREATE VIEW v AS SELECT * FROM t; CREATE VIEW w AS SELECT b FROM v");
    answer(&mut session, "ALTER VIEW v RENAME COLUMN a TO first");
    holds(&mut session, "(SELECT first FROM v) = 1");
    answer(&mut session, "ALTER TABLE v RENAME first TO head");
    holds(&mut session, "(SELECT head FROM v) = 1");
    assert_eq!(refused(&mut session, "ALTER VIEW v RENAME COLUMN b TO second"), "2BP01");
    assert_eq!(refused(&mut session, "ALTER VIEW v RENAME COLUMN a TO c"), "42703");
    assert_eq!(refused(&mut session, "ALTER VIEW v RENAME COLUMN head TO b"), "42701");
}

#[test]
fn view_options_are_shown_changed_and_dumped() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE t (a int)");
    answer(
        &mut session,
        "CREATE VIEW v WITH (security_barrier, security_invoker = on, check_option = 'local') AS SELECT a FROM t WHERE a > 0",
    );
    let options = "(SELECT reloptions::text FROM pg_class WHERE relname = 'v')";
    holds(&mut session, &format!("{options} = '{{security_barrier=true,security_invoker=true,check_option=local}}'"));
    holds(&mut session, "(SELECT check_option FROM information_schema.views WHERE table_name = 'v') = 'LOCAL'");
    assert_eq!(refused(&mut session, "INSERT INTO v VALUES (0)"), "44000");
    let mut script = Vec::new();
    crate::dump::dump_sql(&mut session, Dialect::PostgreSql, &mut script)
        .unwrap_or_else(|error| panic!("{error}"));
    let script = String::from_utf8_lossy(&script).into_owned();
    assert!(script.contains("WITH (security_barrier=true, security_invoker=true) AS"), "{script}");
    assert!(script.contains("WITH LOCAL CHECK OPTION"), "{script}");
    answer(&mut session, "ALTER VIEW v RESET (check_option, security_barrier)");
    holds(&mut session, &format!("{options} = '{{security_invoker=true}}'"));
    answer(&mut session, "INSERT INTO v VALUES (0)");
    answer(&mut session, "ALTER VIEW v SET (security_invoker = false)");
    holds(&mut session, &format!("{options} IS NULL"));
    assert_eq!(refused(&mut session, "ALTER VIEW v SET (fillfactor = 70)"), "22023");
    assert_eq!(refused(&mut session, "ALTER VIEW v SET (security_barrier = maybe)"), "22023");
}

#[test]
fn a_security_invoker_view_needs_the_callers_privileges_on_its_table() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE pay (name text, amount int);
         INSERT INTO pay VALUES ('An', 10);
         CREATE VIEW as_owner AS SELECT name, amount FROM pay;
         CREATE VIEW as_caller WITH (security_invoker) AS SELECT name, amount FROM pay;
         CREATE VIEW around AS SELECT name FROM as_caller;
         CREATE ROLE clerk;
         GRANT SELECT, UPDATE, DELETE ON as_owner, as_caller, around TO clerk;
         SET ROLE clerk",
    );
    holds(&mut session, "(SELECT amount FROM as_owner) = 10");
    assert_eq!(refused(&mut session, "SELECT amount FROM as_caller"), "42501");
    assert_eq!(refused(&mut session, "SELECT name FROM around"), "42501");
    assert_eq!(refused(&mut session, "UPDATE as_caller SET amount = 11"), "42501");
    assert_eq!(refused(&mut session, "DELETE FROM as_caller"), "42501");
    answer(&mut session, "UPDATE as_owner SET amount = 11");
    answer(&mut session, "RESET ROLE; GRANT SELECT, UPDATE (amount) ON pay TO clerk; SET ROLE clerk");
    holds(&mut session, "(SELECT amount FROM as_caller) = 11");
    answer(&mut session, "UPDATE as_caller SET amount = 12 WHERE name = 'An'");
    assert_eq!(refused(&mut session, "UPDATE as_caller SET name = 'Binh'"), "42501");
}

#[test]
fn renaming_a_sequence_function_or_type_renames_it_in_what_uses_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE SEQUENCE numbers;
         CREATE TYPE mood AS ENUM ('ok', 'sad');
         CREATE FUNCTION twice(n int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT n * 2';
         CREATE TABLE t (id bigint DEFAULT nextval('numbers'), felt mood DEFAULT 'ok'::mood, n int CHECK (twice(n) < 100));
         CREATE VIEW v AS SELECT twice(n) AS double FROM t WHERE felt = 'ok'::mood",
    );
    answer(&mut session, "ALTER SEQUENCE numbers RENAME TO \"Order numbers\"");
    answer(&mut session, "CREATE SCHEMA app; ALTER TYPE mood SET SCHEMA app; ALTER FUNCTION twice(int) RENAME TO doubled");
    answer(&mut session, "INSERT INTO t (n) VALUES (7)");
    holds(&mut session, "(SELECT id FROM t) = 1");
    holds(&mut session, "(SELECT double FROM v) = 14");
    assert_eq!(refused(&mut session, "INSERT INTO t (n) VALUES (50)"), "23514");
}

#[test]
fn an_insert_returns_the_table_of_each_row_and_whether_it_replaced_one() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE t (id int PRIMARY KEY, n int);
         CREATE TABLE m (id int) PARTITION BY RANGE (id);
         CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (0) TO (10);
         CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (10) TO (20)",
    );
    let upsert = "INSERT INTO t VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET n = t.n + 1 RETURNING (xmax = 0) AS inserted, tableoid::regclass";
    let first = answer(&mut session, upsert);
    let second = answer(&mut session, upsert);
    assert!(first.contains('t') && first != second, "{first}\n{second}");
    let placed = answer(&mut session, "INSERT INTO m VALUES (1), (11) RETURNING tableoid::regclass, xmax");
    assert!(placed.contains("m1") && placed.contains("m2"), "{placed}");
}

#[test]
fn a_function_checks_deferred_constraints_when_it_asks_for_them() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE parent (id int PRIMARY KEY);
         CREATE TABLE child (p int CONSTRAINT child_parent REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
         CREATE FUNCTION settled() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
             SET CONSTRAINTS child_parent IMMEDIATE;
             RETURN 'settled';
         EXCEPTION WHEN foreign_key_violation THEN
             RETURN 'missing';
         END $$",
    );
    answer(&mut session, "BEGIN; INSERT INTO child VALUES (1)");
    holds(&mut session, "settled() = 'missing'");
    answer(&mut session, "INSERT INTO parent VALUES (1)");
    holds(&mut session, "settled() = 'settled'");
    assert_eq!(refused(&mut session, "INSERT INTO child VALUES (2)"), "23503");
    answer(&mut session, "ROLLBACK");
    assert_eq!(refused(&mut session, "DO $$ BEGIN SET CONSTRAINTS nothing DEFERRED; END $$"), "42704");
}
