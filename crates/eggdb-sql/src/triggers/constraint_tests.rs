use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Session, SqlError};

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

fn rows(session: &mut Session<'_>, sql: &str) -> Vec<String> {
    let rendered = answer(session, sql);
    let lines: Vec<&str> = rendered.lines().collect();
    match lines.len() {
        0..=2 => Vec::new(),
        count => lines[1..count - 1]
            .iter()
            .map(|line| (*line).to_owned())
            .collect(),
    }
}

const BALANCED: &str = "CREATE FUNCTION balanced() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT sum(amount) FROM entries WHERE voucher = NEW.voucher) <> 0 THEN
        RAISE EXCEPTION 'voucher % does not balance', NEW.voucher USING ERRCODE = '23514';
    END IF;
    INSERT INTO log (what) VALUES (NEW.voucher || ':' || NEW.amount);
    RETURN NULL;
END $$";

fn ledger<'s>(store: &'s MemoryStore, timing: &str) -> Session<'s> {
    let mut session = Session::new(store);
    for statement in [
        "CREATE TABLE entries (voucher integer, amount integer)",
        "CREATE TABLE log (seq serial PRIMARY KEY, what text)",
        BALANCED,
    ] {
        answer(&mut session, statement);
    }
    answer(
        &mut session,
        &format!(
            "CREATE CONSTRAINT TRIGGER balance AFTER INSERT ON entries {timing} \
             FOR EACH ROW EXECUTE FUNCTION balanced()"
        ),
    );
    session
}

const DEFERRED: &str = "DEFERRABLE INITIALLY DEFERRED";
const LOGGED: &str = "SELECT what FROM log ORDER BY seq";
const COUNTED: &str = "SELECT count(*) FROM entries";

#[test]
fn a_deferred_trigger_waits_for_the_commit() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(&mut session, "BEGIN");
    answer(&mut session, "INSERT INTO entries VALUES (1, 5)");
    assert!(rows(&mut session, LOGGED).is_empty());
    answer(&mut session, "INSERT INTO entries VALUES (1, -5)");
    answer(&mut session, "COMMIT");
    assert_eq!(rows(&mut session, LOGGED), vec!["1:5", "1:-5"]);
    assert_eq!(rows(&mut session, COUNTED), vec!["2"]);
}

#[test]
fn a_deferred_trigger_that_fails_rolls_the_commit_back() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(&mut session, "BEGIN");
    answer(&mut session, "INSERT INTO entries VALUES (1, 5)");
    assert_eq!(refused(&mut session, "COMMIT"), "23514");
    assert_eq!(rows(&mut session, COUNTED), vec!["0"]);
    assert_eq!(refused(&mut session, "INSERT INTO entries VALUES (2, 7)"), "23514");
    assert_eq!(rows(&mut session, COUNTED), vec!["0"]);
    answer(&mut session, "INSERT INTO entries VALUES (3, 7), (3, -7)");
    assert_eq!(rows(&mut session, LOGGED), vec!["3:7", "3:-7"]);
}

#[test]
fn set_constraints_fires_or_defers_a_constraint_trigger() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, "DEFERRABLE");
    answer(&mut session, "BEGIN");
    answer(&mut session, "SET CONSTRAINTS balance DEFERRED");
    answer(&mut session, "INSERT INTO entries VALUES (1, 5)");
    answer(&mut session, "INSERT INTO entries VALUES (1, -5)");
    assert!(rows(&mut session, LOGGED).is_empty());
    answer(&mut session, "SET CONSTRAINTS balance IMMEDIATE");
    assert_eq!(rows(&mut session, LOGGED), vec!["1:5", "1:-5"]);
    assert_eq!(refused(&mut session, "INSERT INTO entries VALUES (2, 1)"), "23514");
    answer(&mut session, "ROLLBACK");
    assert!(rows(&mut session, LOGGED).is_empty());
}

#[test]
fn a_trigger_that_is_not_deferrable_fires_with_its_statement() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, "");
    assert_eq!(refused(&mut session, "INSERT INTO entries VALUES (1, 5)"), "23514");
    answer(&mut session, "BEGIN");
    assert_eq!(refused(&mut session, "SET CONSTRAINTS balance DEFERRED"), "42809");
    answer(&mut session, "ROLLBACK");
}

#[test]
fn rolling_back_to_a_savepoint_forgets_what_was_deferred_after_it() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(&mut session, "BEGIN");
    answer(&mut session, "INSERT INTO entries VALUES (1, 0)");
    answer(&mut session, "SAVEPOINT s");
    answer(&mut session, "INSERT INTO entries VALUES (2, 5)");
    answer(&mut session, "ROLLBACK TO SAVEPOINT s");
    answer(&mut session, "COMMIT");
    assert_eq!(rows(&mut session, LOGGED), vec!["1:0"]);
}

#[test]
fn rolling_back_to_a_savepoint_defers_again_what_fired_after_it() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(&mut session, "BEGIN");
    answer(&mut session, "INSERT INTO entries VALUES (1, 0)");
    answer(&mut session, "SAVEPOINT s");
    answer(&mut session, "SET CONSTRAINTS ALL IMMEDIATE");
    assert_eq!(rows(&mut session, LOGGED), vec!["1:0"]);
    answer(&mut session, "ROLLBACK TO SAVEPOINT s");
    assert!(rows(&mut session, LOGGED).is_empty());
    answer(&mut session, "COMMIT");
    assert_eq!(rows(&mut session, LOGGED), vec!["1:0"]);
}

#[test]
fn a_block_that_handles_an_error_forgets_what_it_deferred() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(
        &mut session,
        "DO $$ BEGIN
           INSERT INTO entries VALUES (1, 0);
           BEGIN
             INSERT INTO entries VALUES (2, 5);
             RAISE EXCEPTION 'undo';
           EXCEPTION WHEN OTHERS THEN
             NULL;
           END;
         END $$",
    );
    assert_eq!(rows(&mut session, LOGGED), vec!["1:0"]);
    assert_eq!(rows(&mut session, COUNTED), vec!["1"]);
}

#[test]
fn what_a_deferred_trigger_defers_fires_before_the_commit() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for statement in [
        "CREATE TABLE steps (n integer)",
        "CREATE FUNCTION next_step() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.n < 3 THEN
        INSERT INTO steps VALUES (NEW.n + 1);
    END IF;
    RETURN NULL;
END $$",
        "CREATE CONSTRAINT TRIGGER step AFTER INSERT ON steps DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION next_step()",
        "BEGIN",
        "INSERT INTO steps VALUES (1)",
    ] {
        answer(&mut session, statement);
    }
    assert_eq!(rows(&mut session, "SELECT count(*) FROM steps"), vec!["1"]);
    answer(&mut session, "COMMIT");
    assert_eq!(rows(&mut session, "SELECT n FROM steps ORDER BY n"), vec!["1", "2", "3"]);
}

#[test]
fn a_when_condition_is_decided_when_the_row_changes() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(&mut session, "DROP TRIGGER balance ON entries");
    answer(
        &mut session,
        "CREATE CONSTRAINT TRIGGER balance AFTER INSERT ON entries DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW WHEN (NEW.amount <> 0) EXECUTE FUNCTION balanced()",
    );
    answer(&mut session, "BEGIN");
    answer(&mut session, "INSERT INTO entries VALUES (1, 0), (2, 5), (2, -5)");
    answer(&mut session, "COMMIT");
    assert_eq!(rows(&mut session, LOGGED), vec!["2:5", "2:-5"]);
}

#[test]
fn a_table_with_triggers_waiting_cannot_be_changed() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    for change in [
        "DROP TABLE entries",
        "ALTER TABLE entries ADD COLUMN note text",
        "TRUNCATE entries",
        "DROP TRIGGER balance ON entries",
    ] {
        answer(&mut session, "BEGIN");
        answer(&mut session, "INSERT INTO entries VALUES (1, 0)");
        assert_eq!(refused(&mut session, change), "55006", "{change}");
        answer(&mut session, "ROLLBACK");
    }
}

#[test]
fn the_catalog_shows_a_constraint_trigger() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    answer(&mut session, "CREATE TABLE vouchers (id integer)");
    answer(&mut session, "DROP TRIGGER balance ON entries");
    let created = "CREATE CONSTRAINT TRIGGER balance AFTER INSERT ON public.entries \
                   FROM public.vouchers DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
                   EXECUTE FUNCTION balanced()";
    answer(&mut session, created);
    assert_eq!(
        rows(
            &mut session,
            "SELECT tgconstrrelid::regclass, tgdeferrable, tginitdeferred, c.contype, \
             pg_get_constraintdef(c.oid) FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint"
        ),
        vec!["vouchers|t|t|t|TRIGGER"]
    );
    assert_eq!(
        rows(&mut session, "SELECT pg_get_triggerdef(oid) FROM pg_trigger"),
        vec![created]
    );
    answer(&mut session, "ALTER TABLE vouchers RENAME TO papers");
    assert_eq!(
        rows(&mut session, "SELECT tgconstrrelid::regclass FROM pg_trigger"),
        vec!["papers"]
    );
    answer(&mut session, "DROP TABLE papers");
    assert!(rows(&mut session, "SELECT tgname FROM pg_trigger").is_empty());
}

#[test]
fn wrong_constraint_triggers_are_refused() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, DEFERRED);
    for (statement, code) in [
        (
            "CREATE OR REPLACE CONSTRAINT TRIGGER t AFTER INSERT ON entries FOR EACH ROW EXECUTE FUNCTION balanced()",
            "0A000",
        ),
        (
            "CREATE CONSTRAINT TRIGGER t BEFORE INSERT ON entries FOR EACH ROW EXECUTE FUNCTION balanced()",
            "42601",
        ),
        (
            "CREATE CONSTRAINT TRIGGER t AFTER INSERT ON entries FOR EACH STATEMENT EXECUTE FUNCTION balanced()",
            "42601",
        ),
        (
            "CREATE CONSTRAINT TRIGGER t AFTER INSERT ON entries NOT DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION balanced()",
            "42601",
        ),
        (
            "CREATE TRIGGER t AFTER INSERT ON entries DEFERRABLE FOR EACH ROW EXECUTE FUNCTION balanced()",
            "42601",
        ),
        (
            "CREATE CONSTRAINT TRIGGER t AFTER INSERT ON entries FROM missing FOR EACH ROW EXECUTE FUNCTION balanced()",
            "42P01",
        ),
        (
            "CREATE OR REPLACE TRIGGER balance AFTER INSERT ON entries FOR EACH ROW EXECUTE FUNCTION balanced()",
            "42710",
        ),
    ] {
        assert_eq!(refused(&mut session, statement), code, "{statement}");
    }
}

#[test]
fn after_row_triggers_see_every_row_the_statement_wrote() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for statement in [
        "CREATE TABLE items (id integer)",
        "CREATE TABLE log (seq serial PRIMARY KEY, what text)",
        "CREATE FUNCTION seen() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO log (what) SELECT NEW.id || ' of ' || count(*) FROM items;
    RETURN NULL;
END $$",
        "CREATE TRIGGER seen AFTER INSERT ON items FOR EACH ROW EXECUTE FUNCTION seen()",
        "INSERT INTO items VALUES (1), (2), (3)",
    ] {
        answer(&mut session, statement);
    }
    assert_eq!(rows(&mut session, LOGGED), vec!["1 of 3", "2 of 3", "3 of 3"]);
}

#[test]
fn a_failing_after_row_trigger_leaves_the_savepoint_usable() {
    let store = MemoryStore::default();
    let mut session = ledger(&store, "");
    answer(&mut session, "BEGIN");
    answer(&mut session, "INSERT INTO entries VALUES (1, 0)");
    answer(&mut session, "SAVEPOINT s");
    assert_eq!(refused(&mut session, "INSERT INTO entries VALUES (2, 5)"), "23514");
    assert_eq!(refused(&mut session, "SELECT 1"), "25P02");
    answer(&mut session, "ROLLBACK TO SAVEPOINT s");
    answer(&mut session, "COMMIT");
    assert_eq!(rows(&mut session, COUNTED), vec!["1"]);
}

#[test]
fn row_triggers_read_the_whole_statements_transition_tables() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for statement in [
        "CREATE TABLE items (id integer, price integer)",
        "CREATE TABLE log (seq serial PRIMARY KEY, what text)",
        "INSERT INTO items VALUES (1, 10), (2, 20)",
        "CREATE FUNCTION share() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO log (what)
        SELECT NEW.id || ': ' || (SELECT sum(price) FROM was) || ' to ' || sum(price) FROM now_is;
    RETURN NULL;
END $$",
        "CREATE TRIGGER share AFTER UPDATE ON items REFERENCING OLD TABLE AS was NEW TABLE AS now_is \
         FOR EACH ROW EXECUTE FUNCTION share()",
        "UPDATE items SET price = price * 2",
    ] {
        answer(&mut session, statement);
    }
    assert_eq!(rows(&mut session, LOGGED), vec!["1: 30 to 60", "2: 30 to 60"]);
    answer(&mut session, "CREATE TABLE more () INHERITS (items)");
    assert_eq!(
        refused(
            &mut session,
            "CREATE TRIGGER share AFTER UPDATE ON more REFERENCING NEW TABLE AS now_is \
             FOR EACH ROW EXECUTE FUNCTION share()"
        ),
        "0A000"
    );
}
