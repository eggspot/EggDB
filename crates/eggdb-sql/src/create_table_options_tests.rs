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

#[test]
fn a_typed_table_takes_its_columns_from_the_type_and_options_from_the_statement() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TYPE employee_type AS (name text, salary numeric);
         CREATE TABLE employees OF employee_type (
             PRIMARY KEY (name),
             salary WITH OPTIONS DEFAULT 1000 CHECK (salary > 0)
         );
         CREATE TABLE plain OF employee_type;
         INSERT INTO employees (name) VALUES ('An')",
    );
    assert_eq!(
        answer(&mut session, "SELECT name, salary FROM employees"),
        "name|salary\nAn|1000\nSELECT 1"
    );
    assert_eq!(
        failure(&mut session, "INSERT INTO employees VALUES ('Binh', 0)").state(),
        SqlState::CHECK_VIOLATION
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT reloftype = 'employee_type'::regtype FROM pg_class WHERE relname = 'plain'"
        )
        .lines()
        .nth(1),
        Some("t")
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT user_defined_type_name, is_typed FROM information_schema.tables WHERE table_name = 'plain'"
        ),
        "user_defined_type_name|is_typed\nemployee_type|YES\nSELECT 1"
    );
    for (sql, state) in [
        ("CREATE TABLE bad OF employee_type (age WITH OPTIONS NOT NULL)", SqlState::UNDEFINED_COLUMN),
        ("CREATE TABLE bad OF employee_type (name NOT NULL, name NOT NULL)", SqlState::DUPLICATE_COLUMN),
        ("CREATE TABLE bad OF integer", SqlState::WRONG_OBJECT_TYPE),
        ("ALTER TABLE plain ADD COLUMN age integer", SqlState::WRONG_OBJECT_TYPE),
        ("ALTER TABLE plain DROP COLUMN name", SqlState::WRONG_OBJECT_TYPE),
        ("ALTER TABLE plain RENAME COLUMN name TO title", SqlState::WRONG_OBJECT_TYPE),
        ("ALTER TABLE plain ALTER COLUMN name TYPE varchar(5)", SqlState::WRONG_OBJECT_TYPE),
        ("DROP TYPE employee_type", SqlState::DEPENDENT_OBJECTS_STILL_EXIST),
    ] {
        assert_eq!(failure(&mut session, sql).state(), state, "{sql}");
    }
    answer(&mut session, "DROP TYPE employee_type CASCADE");
    assert_eq!(
        failure(&mut session, "SELECT * FROM plain").state(),
        SqlState::UNDEFINED_TABLE
    );
}

#[test]
fn an_attribute_change_reaches_typed_tables_and_stored_values() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TYPE point_type AS (x integer, y integer);
         CREATE TABLE points OF point_type;
         INSERT INTO points VALUES (1, 2)",
    );
    assert_eq!(
        failure(&mut session, "ALTER TYPE point_type ADD ATTRIBUTE z integer").state(),
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
    answer(
        &mut session,
        "ALTER TYPE point_type ADD ATTRIBUTE z integer CASCADE, DROP ATTRIBUTE x CASCADE;
         ALTER TYPE point_type RENAME ATTRIBUTE y TO height CASCADE;
         ALTER TYPE point_type ALTER ATTRIBUTE height SET DATA TYPE bigint CASCADE",
    );
    assert_eq!(
        answer(&mut session, "SELECT * FROM points"),
        "height|z\n2|\nSELECT 1"
    );
    answer(
        &mut session,
        "DROP TABLE points;
         CREATE TABLE holders (id integer PRIMARY KEY, place point_type);
         INSERT INTO holders VALUES (1, ROW(5, 6)), (2, NULL);
         ALTER TYPE point_type ADD ATTRIBUTE note text;
         ALTER TYPE point_type DROP ATTRIBUTE height",
    );
    assert_eq!(
        answer(&mut session, "SELECT id, (place).z, (place).note FROM holders ORDER BY id"),
        "id|z|note\n1|6|\n2||\nSELECT 2"
    );
    for (sql, state) in [
        ("ALTER TYPE point_type ALTER ATTRIBUTE z TYPE text", SqlState::FEATURE_NOT_SUPPORTED),
        ("ALTER TYPE point_type ADD ATTRIBUTE z text", SqlState::DUPLICATE_COLUMN),
        ("ALTER TYPE point_type DROP ATTRIBUTE gone", SqlState::UNDEFINED_COLUMN),
        ("ALTER TYPE point_type ADD ATTRIBUTE self point_type", SqlState::INVALID_TABLE_DEFINITION),
    ] {
        assert_eq!(failure(&mut session, sql).state(), state, "{sql}");
    }
    answer(&mut session, "ALTER TYPE point_type DROP ATTRIBUTE IF EXISTS gone");
}

#[test]
fn a_table_starts_and_stops_following_a_type() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TYPE pair AS (a integer, b text);
         CREATE TABLE fits (a integer, b text NOT NULL);
         CREATE TABLE swapped (b text, a integer);
         CREATE TABLE longer (a integer, b text, c date);
         CREATE TABLE other (a bigint, b text)",
    );
    for table in ["swapped", "longer", "other"] {
        assert_eq!(
            failure(&mut session, &format!("ALTER TABLE {table} OF pair")).state(),
            SqlState::DATATYPE_MISMATCH
        );
    }
    assert_eq!(
        failure(&mut session, "ALTER TABLE fits NOT OF").state(),
        SqlState::WRONG_OBJECT_TYPE
    );
    answer(&mut session, "ALTER TABLE fits OF pair");
    let script = dump(&mut session);
    assert!(script.contains("ALTER TABLE public.fits OF public.pair;"), "{script}");
    restored(&MemoryStore::default(), &script);
    answer(
        &mut session,
        "ALTER TABLE fits NOT OF; ALTER TABLE fits ADD COLUMN c integer; DROP TYPE pair",
    );
}

#[test]
fn like_takes_only_columns_and_not_null_unless_told_more() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE source (
             id bigint PRIMARY KEY,
             name text NOT NULL DEFAULT 'none' UNIQUE,
             size integer CHECK (size > 0),
             twice integer GENERATED ALWAYS AS (size * 2) STORED
         );
         CREATE TABLE bare (first text, LIKE source, last text);
         CREATE TABLE computed (LIKE source INCLUDING DEFAULTS INCLUDING GENERATED)",
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT string_agg(attname, ',' ORDER BY attnum) AS names FROM pg_attribute
             WHERE attrelid = 'bare'::regclass AND attnum > 0"
        ),
        "names\nfirst,id,name,size,twice,last\nSELECT 1"
    );
    assert_eq!(
        failure(&mut session, "INSERT INTO bare (id) VALUES (1)").state(),
        SqlState::NOT_NULL_VIOLATION
    );
    answer(
        &mut session,
        "INSERT INTO bare (id, name, size, twice) VALUES (1, 'n', -1, 7), (1, 'n', -1, 7);
         INSERT INTO computed (id, size) VALUES (1, -4), (2, -5)",
    );
    assert_eq!(
        answer(&mut session, "SELECT name, twice FROM computed ORDER BY id"),
        "name|twice\nnone|-8\nnone|-10\nSELECT 2"
    );
}

#[test]
fn like_copies_keys_checks_identity_and_comments() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE source (
             id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10 INCREMENT BY 5) PRIMARY KEY,
             name text NOT NULL UNIQUE,
             size integer CONSTRAINT positive CHECK (size > 0)
         );
         COMMENT ON COLUMN source.name IS 'what it is called';
         CREATE TABLE whole (LIKE source INCLUDING ALL)",
    );
    assert_eq!(
        answer(&mut session, "INSERT INTO whole (name, size) VALUES ('a', 4), ('b', 5) RETURNING id"),
        "id\n10\n15\nINSERT 0 2"
    );
    for (sql, state) in [
        ("INSERT INTO whole (name, size) VALUES ('a', 1)", SqlState::UNIQUE_VIOLATION),
        ("INSERT INTO whole (name, size) VALUES ('c', 0)", SqlState::CHECK_VIOLATION),
        ("CREATE TABLE two (own integer PRIMARY KEY, LIKE source INCLUDING INDEXES)", SqlState::INVALID_TABLE_DEFINITION),
        ("CREATE TABLE none (LIKE missing)", SqlState::UNDEFINED_TABLE),
    ] {
        assert_eq!(failure(&mut session, sql).state(), state, "{sql}");
    }
    assert_eq!(
        answer(&mut session, "SELECT col_description('whole'::regclass, 2) AS c"),
        "c\nwhat it is called\nSELECT 1"
    );
    answer(
        &mut session,
        "CREATE TYPE shape AS (sides integer);
         CREATE VIEW named AS SELECT name FROM source;
         CREATE TABLE mixed (LIKE shape, LIKE named)",
    );
    assert_eq!(answer(&mut session, "SELECT * FROM mixed"), "sides|name\nSELECT 0");
}

#[test]
fn a_partition_may_have_defaults_and_constraints_of_its_own() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE readings (city integer NOT NULL, day date NOT NULL, peak integer,
             twice integer GENERATED ALWAYS AS (peak * 2) STORED) PARTITION BY RANGE (day);
         CREATE TABLE readings_2025 PARTITION OF readings (
             peak DEFAULT 7 CHECK (peak < 100),
             CONSTRAINT one_a_day PRIMARY KEY (city, day)
         ) FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
         CREATE TABLE readings_2026 PARTITION OF readings
             FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
         INSERT INTO readings_2025 (city, day) VALUES (1, '2025-05-01');
         INSERT INTO readings (city, day, peak) VALUES (1, '2025-05-02', 9), (1, '2026-05-01', 200)",
    );
    assert_eq!(
        answer(&mut session, "SELECT peak, twice FROM readings ORDER BY day"),
        "peak|twice\n7|14\n9|18\n200|400\nSELECT 3"
    );
    answer(&mut session, "UPDATE readings SET day = '2026-05-03' WHERE peak = 9");
    assert_eq!(
        answer(&mut session, "SELECT peak, twice FROM readings_2026 ORDER BY day"),
        "peak|twice\n200|400\n9|18\nSELECT 2"
    );
    for (sql, state) in [
        ("INSERT INTO readings (city, day, peak) VALUES (2, '2025-06-01', 100)", SqlState::CHECK_VIOLATION),
        ("INSERT INTO readings (city, day) VALUES (1, '2025-05-01')", SqlState::UNIQUE_VIOLATION),
        ("CREATE TABLE p PARTITION OF readings (gone NOT NULL) DEFAULT", SqlState::UNDEFINED_COLUMN),
        ("CREATE TABLE p PARTITION OF readings (city GENERATED ALWAYS AS IDENTITY) DEFAULT", SqlState::FEATURE_NOT_SUPPORTED),
        ("CREATE TABLE p PARTITION OF readings (peak GENERATED ALWAYS AS (city) STORED) DEFAULT", SqlState::INVALID_COLUMN_DEFINITION),
        ("CREATE TABLE q (a integer, b integer GENERATED ALWAYS AS (a) STORED) PARTITION BY LIST (b)", SqlState::INVALID_OBJECT_DEFINITION),
    ] {
        assert_eq!(failure(&mut session, sql).state(), state, "{sql}");
    }
}

#[test]
fn match_full_wants_every_column_or_none() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE parents (a integer, b integer, PRIMARY KEY (a, b));
         INSERT INTO parents VALUES (1, 1);
         CREATE TABLE children (a integer, b integer,
             CONSTRAINT both FOREIGN KEY (a, b) REFERENCES parents MATCH FULL);
         INSERT INTO children VALUES (1, 1), (NULL, NULL)",
    );
    let error = failure(&mut session, "INSERT INTO children VALUES (1, NULL)");
    assert_eq!(error.state(), SqlState::FOREIGN_KEY_VIOLATION);
    assert_eq!(
        error.detail(),
        Some("MATCH FULL does not allow mixing of null and nonnull key values.")
    );
    assert_eq!(
        failure(&mut session, "UPDATE children SET b = NULL WHERE a = 1").state(),
        SqlState::FOREIGN_KEY_VIOLATION
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT confmatchtype AS m, pg_get_constraintdef(oid) AS d FROM pg_constraint WHERE conname = 'both'"
        ),
        "m|d\nf|FOREIGN KEY (a, b) REFERENCES parents(a, b) MATCH FULL\nSELECT 1"
    );
    answer(
        &mut session,
        "CREATE TABLE loose (a integer, b integer); INSERT INTO loose VALUES (NULL, 1)",
    );
    assert_eq!(
        failure(
            &mut session,
            "ALTER TABLE loose ADD FOREIGN KEY (a, b) REFERENCES parents MATCH FULL"
        )
        .state(),
        SqlState::FOREIGN_KEY_VIOLATION
    );
    let script = dump(&mut session);
    assert!(script.contains(" MATCH FULL"), "{script}");
    restored(&MemoryStore::default(), &script);
}

#[test]
fn a_column_added_with_an_identity_or_a_key_numbers_the_rows_there_are() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE notes (body text);
         INSERT INTO notes VALUES ('one'), ('two');
         ALTER TABLE notes ADD COLUMN id integer GENERATED ALWAYS AS IDENTITY (START WITH 5) PRIMARY KEY;
         INSERT INTO notes (body) VALUES ('three')",
    );
    assert_eq!(
        answer(&mut session, "SELECT id, body FROM notes ORDER BY id"),
        "id|body\n5|one\n6|two\n7|three\nSELECT 3"
    );
    for (sql, state) in [
        ("INSERT INTO notes (id, body) VALUES (9, 'x')", SqlState::GENERATED_ALWAYS),
        ("INSERT INTO notes (id, body) OVERRIDING SYSTEM VALUE VALUES (5, 'x')", SqlState::UNIQUE_VIOLATION),
        ("ALTER TABLE notes ADD COLUMN code integer PRIMARY KEY", SqlState::NOT_NULL_VIOLATION),
    ] {
        assert_eq!(failure(&mut session, sql).state(), state, "{sql}");
    }
    answer(
        &mut session,
        "CREATE TABLE lines (body text);
         INSERT INTO lines VALUES ('a');
         ALTER TABLE lines ADD COLUMN IF NOT EXISTS n bigserial PRIMARY KEY;
         ALTER TABLE lines ADD COLUMN IF NOT EXISTS n bigserial PRIMARY KEY;
         INSERT INTO lines (body) VALUES ('b')",
    );
    assert_eq!(
        answer(&mut session, "SELECT n FROM lines ORDER BY n"),
        "n\n1\n2\nSELECT 2"
    );
}

#[test]
fn an_unlogged_table_is_shown_as_one_and_keeps_its_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE UNLOGGED TABLE scratch (a integer);
         INSERT INTO scratch VALUES (1);
         CREATE UNLOGGED TABLE copied AS SELECT * FROM scratch;
         CREATE TEMP TABLE passing (a integer);
         CREATE TABLE kept (a integer)",
    );
    let shown = "SELECT string_agg(relname || relpersistence, ',' ORDER BY relname) AS p FROM pg_class
                 WHERE relname IN ('scratch', 'copied', 'passing', 'kept')";
    assert_eq!(
        answer(&mut session, shown),
        "p\ncopiedu,keptp,passingt,scratchu\nSELECT 1"
    );
    let script = dump(&mut session);
    assert!(script.contains("CREATE UNLOGGED TABLE public.scratch"), "{script}");
    restored(&MemoryStore::default(), &script);
    answer(
        &mut session,
        "ALTER TABLE scratch SET LOGGED; ALTER TABLE kept SET UNLOGGED; ALTER TABLE kept RENAME TO held",
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT string_agg(relname || relpersistence, ',' ORDER BY relname) AS p FROM pg_class
             WHERE relname IN ('scratch', 'held')"
        ),
        "p\nheldu,scratchp\nSELECT 1"
    );
    assert_eq!(
        failure(
            &mut session,
            "CREATE UNLOGGED TABLE parted (a integer) PARTITION BY LIST (a)"
        )
        .state(),
        SqlState::FEATURE_NOT_SUPPORTED
    );
}
