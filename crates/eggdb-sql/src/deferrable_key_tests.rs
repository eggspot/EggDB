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
    run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn state(session: &mut Session<'_>, sql: &str) -> SqlState {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state(),
    }
}

fn restored(session: &mut Session<'_>) -> String {
    let dump = |session: &mut Session<'_>| {
        let mut out = Vec::new();
        crate::dump::dump_sql(session, Dialect::PostgreSql, &mut out).unwrap_or_else(|error| panic!("{error}"));
        String::from_utf8(out).unwrap_or_else(|error| panic!("{error}"))
    };
    let script = dump(session);
    let store = MemoryStore::default();
    let mut target = Session::new(&store);
    let outcome = restore_dump(&mut target, &mut script.as_bytes(), RestoreOptions::default(), &mut |_| {});
    assert!(outcome.error.is_none(), "{:?}\n{script}", outcome.error);
    assert!(outcome.skipped.is_empty(), "{:?}\n{script}", outcome.skipped);
    assert_eq!(dump(&mut target), script);
    script
}

#[test]
fn a_deferrable_unique_constraint_is_checked_when_the_statement_ends() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE seats (id int PRIMARY KEY, place int UNIQUE DEFERRABLE);
         INSERT INTO seats VALUES (1, 1), (2, 2), (3, 3)",
    );
    assert_eq!(answer(&mut session, "UPDATE seats SET place = place + 1"), "UPDATE 3");
    assert_eq!(state(&mut session, "INSERT INTO seats VALUES (4, 2)"), SqlState::UNIQUE_VIOLATION);
    assert_eq!(state(&mut session, "INSERT INTO seats VALUES (4, 9), (5, 9)"), SqlState::UNIQUE_VIOLATION);
    assert_eq!(answer(&mut session, "SELECT id, place FROM seats ORDER BY id"), "id|place\n1|2\n2|3\n3|4\nSELECT 3");
}

#[test]
fn a_deferred_unique_constraint_lets_rows_meet_until_the_commit() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE seats (id int PRIMARY KEY, place int UNIQUE DEFERRABLE);
         INSERT INTO seats VALUES (1, 1), (2, 2)",
    );
    answer(
        &mut session,
        "BEGIN; SET CONSTRAINTS ALL DEFERRED; INSERT INTO seats VALUES (3, 1);
         UPDATE seats SET place = 7 WHERE id = 1; COMMIT",
    );
    assert_eq!(answer(&mut session, "SELECT place FROM seats ORDER BY id"), "place\n7\n2\n1\nSELECT 3");

    answer(&mut session, "BEGIN; SET CONSTRAINTS seats_place_key DEFERRED; INSERT INTO seats VALUES (4, 2)");
    assert_eq!(state(&mut session, "SET CONSTRAINTS seats_place_key IMMEDIATE"), SqlState::UNIQUE_VIOLATION);
    answer(&mut session, "ROLLBACK");

    answer(&mut session, "BEGIN; SET CONSTRAINTS ALL DEFERRED; INSERT INTO seats VALUES (4, 2)");
    assert_eq!(state(&mut session, "ALTER TABLE seats ADD COLUMN note text"), SqlState::OBJECT_IN_USE);
    answer(&mut session, "ROLLBACK");

    answer(&mut session, "BEGIN; SET CONSTRAINTS ALL DEFERRED; INSERT INTO seats VALUES (4, 2)");
    assert_eq!(state(&mut session, "COMMIT"), SqlState::UNIQUE_VIOLATION);
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM seats"), "n\n3\nSELECT 1");
}

#[test]
fn a_statement_in_a_function_checks_its_own_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE seats (id int PRIMARY KEY, place int UNIQUE DEFERRABLE);
         INSERT INTO seats VALUES (1, 1);
         CREATE FUNCTION book(taken int) RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO seats VALUES (2, taken);
           RETURN 'booked';
         EXCEPTION WHEN unique_violation THEN
           RETURN 'taken';
         END $$",
    );
    assert_eq!(answer(&mut session, "SELECT book(1) AS said"), "said\ntaken\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT book(5) AS said"), "said\nbooked\nSELECT 1");
}

#[test]
fn a_primary_key_may_be_deferred_and_include_columns() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE notes (id int, note text, CONSTRAINT notes_key PRIMARY KEY (id) INCLUDE (note) DEFERRABLE INITIALLY DEFERRED);
         CREATE TABLE plain (id int PRIMARY KEY DEFERRABLE)",
    );
    assert_eq!(state(&mut session, "INSERT INTO notes VALUES (NULL, 'a')"), SqlState::NOT_NULL_VIOLATION);
    assert_eq!(state(&mut session, "ALTER TABLE notes ALTER COLUMN id DROP NOT NULL"), SqlState::INVALID_TABLE_DEFINITION);
    assert_eq!(state(&mut session, "ALTER TABLE notes ADD PRIMARY KEY (note)"), SqlState::INVALID_TABLE_DEFINITION);
    assert_eq!(
        state(&mut session, "CREATE TABLE twice (a int PRIMARY KEY, b int PRIMARY KEY DEFERRABLE)"),
        SqlState::INVALID_TABLE_DEFINITION
    );
    answer(&mut session, "BEGIN; INSERT INTO notes VALUES (1, 'a'), (1, 'b')");
    assert_eq!(answer(&mut session, "SELECT note FROM notes WHERE id = 1 ORDER BY note"), "note\na\nb\nSELECT 2");
    assert_eq!(state(&mut session, "COMMIT"), SqlState::UNIQUE_VIOLATION);
    assert_eq!(
        answer(
            &mut session,
            "SELECT conname, contype, condeferrable, condeferred, pg_get_constraintdef(oid) AS def
             FROM pg_constraint WHERE contype = 'p' ORDER BY conname"
        ),
        "conname|contype|condeferrable|condeferred|def\n\
         notes_key|p|t|t|PRIMARY KEY (id) INCLUDE (note) DEFERRABLE INITIALLY DEFERRED\n\
         plain_pkey|p|t|f|PRIMARY KEY (id) DEFERRABLE\nSELECT 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT indisprimary, indisunique, indimmediate, indnatts, indnkeyatts FROM pg_index
             WHERE indexrelid = 'notes_key'::regclass"
        ),
        "indisprimary|indisunique|indimmediate|indnatts|indnkeyatts\nt|t|f|2|1\nSELECT 1"
    );
    let script = restored(&mut session);
    assert!(script.contains("PRIMARY KEY (id) INCLUDE (note) DEFERRABLE INITIALLY DEFERRED;"), "{script}");
}

#[test]
fn a_primary_key_with_included_columns_can_be_referenced_and_a_deferrable_one_cannot() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE notes (id int, note text, PRIMARY KEY (id) INCLUDE (note));
         CREATE TABLE replies (note_id int REFERENCES notes);
         CREATE TABLE later (id int PRIMARY KEY DEFERRABLE, code int UNIQUE DEFERRABLE);
         INSERT INTO notes VALUES (1, 'a')",
    );
    assert_eq!(state(&mut session, "INSERT INTO replies VALUES (2)"), SqlState::FOREIGN_KEY_VIOLATION);
    answer(&mut session, "INSERT INTO replies VALUES (1)");
    for sql in [
        "CREATE TABLE r (a int REFERENCES later)",
        "CREATE TABLE r (a int REFERENCES later (code))",
        "INSERT INTO later VALUES (1, 1) ON CONFLICT DO NOTHING",
        "INSERT INTO later VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET code = 2",
        "INSERT INTO later VALUES (1, 1) ON CONFLICT ON CONSTRAINT later_code_key DO NOTHING",
    ] {
        assert_eq!(state(&mut session, sql), SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "{sql}");
    }
    assert_eq!(
        answer(&mut session, "INSERT INTO notes VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET note = excluded.note RETURNING note"),
        "note\nb\nINSERT 0 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT id, note, count(*) AS n FROM notes GROUP BY id"),
        "id|note|n\n1|b|1\nSELECT 1"
    );
}

#[test]
fn an_exclusion_constraint_may_be_deferred() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE stays (id int PRIMARY KEY, room int, during int4range,
           CONSTRAINT one_guest EXCLUDE USING gist (room WITH =, during WITH &&) WHERE (room > 0) DEFERRABLE);
         INSERT INTO stays VALUES (1, 1, '[1,5)'), (2, 1, '[5,9)')",
    );
    assert_eq!(answer(&mut session, "UPDATE stays SET during = int4range(lower(during) + 4, upper(during) + 4)"), "UPDATE 2");
    assert_eq!(state(&mut session, "INSERT INTO stays VALUES (3, 1, '[6,7)')"), SqlState::EXCLUSION_VIOLATION);
    answer(
        &mut session,
        "BEGIN; SET CONSTRAINTS one_guest DEFERRED; INSERT INTO stays VALUES (3, 1, '[6,7)'); DELETE FROM stays WHERE id = 1; COMMIT",
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT c.condeferrable, o.oprname, o.oprleft::regtype AS compared
             FROM pg_constraint c CROSS JOIN unnest(c.conexclop) WITH ORDINALITY AS u(op, place)
             JOIN pg_operator o ON o.oid = u.op WHERE c.conname = 'one_guest' ORDER BY u.place"
        ),
        "condeferrable|oprname|compared\nt|=|integer\nt|&&|anyrange\nSELECT 2"
    );
    let script = restored(&mut session);
    assert!(script.contains(") DEFERRABLE;"), "{script}");
}

#[test]
fn on_conflict_names_an_exclusion_constraint_of_a_partitioned_table() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE stays (room int, during int4range,
           CONSTRAINT one_guest EXCLUDE USING gist (room WITH =, during WITH &&)) PARTITION BY LIST (room);
         CREATE TABLE stays_1 PARTITION OF stays FOR VALUES IN (1);
         CREATE TABLE stays_2 PARTITION OF stays FOR VALUES IN (2);
         INSERT INTO stays VALUES (1, '[1,5)')",
    );
    assert_eq!(
        answer(
            &mut session,
            "INSERT INTO stays VALUES (1, '[2,3)'), (2, '[2,3)') ON CONFLICT ON CONSTRAINT one_guest DO NOTHING"
        ),
        "INSERT 0 1"
    );
    assert_eq!(
        state(
            &mut session,
            "INSERT INTO stays VALUES (1, '[2,3)') ON CONFLICT ON CONSTRAINT one_guest DO UPDATE SET room = 2"
        ),
        SqlState::WRONG_OBJECT_TYPE
    );
}

#[test]
fn a_partitioned_table_passes_a_deferrable_key_to_its_partitions() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE readings (sensor int, taken int, PRIMARY KEY (sensor, taken) DEFERRABLE) PARTITION BY LIST (sensor);
         CREATE TABLE readings_1 PARTITION OF readings FOR VALUES IN (1);
         INSERT INTO readings VALUES (1, 1), (1, 2);
         BEGIN; SET CONSTRAINTS readings_pkey DEFERRED; INSERT INTO readings VALUES (1, 1)",
    );
    assert_eq!(state(&mut session, "COMMIT"), SqlState::UNIQUE_VIOLATION);
    assert_eq!(answer(&mut session, "UPDATE readings SET taken = taken + 1"), "UPDATE 2");
}

#[test]
fn a_unique_index_becomes_a_constraint() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE people (id int, email text);
         INSERT INTO people VALUES (1, 'a'), (2, 'b');
         CREATE UNIQUE INDEX people_id ON people (id);
         CREATE UNIQUE INDEX people_email ON people (email);
         CREATE UNIQUE INDEX people_lower ON people (lower(email));
         CREATE INDEX people_plain ON people (id);
         ALTER TABLE people ADD CONSTRAINT people_pkey PRIMARY KEY USING INDEX people_id;
         ALTER TABLE people ADD UNIQUE USING INDEX people_email DEFERRABLE",
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT conname, pg_get_constraintdef(oid) AS def FROM pg_constraint ORDER BY conname"
        ),
        "conname|def\npeople_email|UNIQUE (email) DEFERRABLE\npeople_pkey|PRIMARY KEY (id)\nSELECT 2"
    );
    assert_eq!(state(&mut session, "INSERT INTO people VALUES (NULL, 'c')"), SqlState::NOT_NULL_VIOLATION);
    assert_eq!(state(&mut session, "INSERT INTO people VALUES (1, 'c')"), SqlState::UNIQUE_VIOLATION);
    for (sql, expected) in [
        ("ALTER TABLE people ADD UNIQUE USING INDEX people_lower", SqlState::WRONG_OBJECT_TYPE),
        ("ALTER TABLE people ADD UNIQUE USING INDEX people_plain", SqlState::WRONG_OBJECT_TYPE),
        ("ALTER TABLE people ADD UNIQUE USING INDEX people_email", SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
        ("ALTER TABLE people ADD UNIQUE USING INDEX missing", SqlState::UNDEFINED_OBJECT),
    ] {
        assert_eq!(state(&mut session, sql), expected, "{sql}");
    }
    restored(&mut session);
}
