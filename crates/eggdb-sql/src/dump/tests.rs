use super::dump_sql;
use crate::dialect::Dialect;
use crate::memory_store::MemoryStore;
use crate::restore::{RestoreOptions, restore_dump};
use crate::session::Session;
use crate::tests::render;

fn run(session: &mut Session<'_>, sql: &str) -> String {
    let mut out = Vec::new();
    session
        .execute(sql, &mut |result| out.push(render(&result)))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    out.join("\n")
}

fn source() -> MemoryStore {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE people (id integer PRIMARY KEY, name text NOT NULL, born date, score numeric(6,2), active boolean, photo bytea, seen timestamp);
         CREATE INDEX people_name ON people (name);
         INSERT INTO people VALUES (1, 'Ada O''Brien', '1815-12-10', 99.50, true, '\\x0102', '2024-01-01 10:00:00'),
                                   (2, 'back\\slash', NULL, NULL, false, NULL, NULL);
         CREATE TABLE empty (x int);",
    );
    let _ = session.close();
    store
}

#[test]
fn a_postgresql_dump_restores_to_equal_rows() {
    let store = source();
    let mut session = Session::new(&store);
    let mut dump = Vec::new();
    let report = dump_sql(&mut session, Dialect::PostgreSql, &mut dump).unwrap();
    assert_eq!((report.tables, report.rows, report.indexes), (2, 2, 1));
    let restored = MemoryStore::default();
    let mut target = Session::new(&restored);
    let mut input = dump.as_slice();
    let outcome = restore_dump(
        &mut target,
        &mut input,
        RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(
        outcome.error.is_none(),
        "{:?}\n{}",
        outcome.error,
        String::from_utf8_lossy(&dump)
    );
    let query = "SELECT id, name, born, score, active, photo, seen FROM people ORDER BY id";
    assert_eq!(run(&mut target, query), run(&mut session, query));
}

#[test]
fn other_dialects_write_their_own_syntax() {
    let store = source();
    let mut session = Session::new(&store);
    for (dialect, expected) in [
        (
            Dialect::MySql,
            "INSERT INTO `people` (`id`, `name`, `born`, `score`, `active`, `photo`, `seen`) VALUES",
        ),
        (Dialect::SqlServer, "N'Ada O''Brien'"),
        (Dialect::Oracle, "HEXTORAW('0102')"),
        (Dialect::Sqlite, "X'0102'"),
    ] {
        let mut dump = Vec::new();
        dump_sql(&mut session, dialect, &mut dump).unwrap();
        let text = String::from_utf8(dump).unwrap();
        assert!(text.contains(expected), "{dialect:?}:\n{text}");
    }
    let mut dump = Vec::new();
    dump_sql(&mut session, Dialect::MySql, &mut dump).unwrap();
    assert!(String::from_utf8(dump).unwrap().contains("'back\\\\slash'"));
    let mut sqlite = Vec::new();
    dump_sql(&mut session, Dialect::Sqlite, &mut sqlite).unwrap();
    let restored = MemoryStore::default();
    let mut target = Session::with_dialect(&restored, Dialect::Sqlite);
    target
        .execute(&String::from_utf8(sqlite).unwrap(), &mut |_| {})
        .unwrap();
    assert_eq!(
        run(&mut target, "SELECT count(*) FROM people"),
        run(&mut target, "SELECT 2 AS \"count(*)\"")
    );
}

#[test]
fn a_dump_in_each_dialect_restores_in_that_dialect_to_the_same_rows() {
    let store = source();
    let mut session = Session::new(&store);
    let expected = run(&mut session, "SELECT id, name FROM people ORDER BY id");
    for dialect in [
        Dialect::Oracle,
        Dialect::MySql,
        Dialect::SqlServer,
        Dialect::Sqlite,
    ] {
        let mut dump = Vec::new();
        dump_sql(&mut session, dialect, &mut dump).unwrap();
        let restored = MemoryStore::default();
        let mut target = Session::with_dialect(&restored, dialect);
        if matches!(dialect, Dialect::Oracle | Dialect::SqlServer) {
            let mut input = dump.as_slice();
            let outcome = restore_dump(
                &mut target,
                &mut input,
                RestoreOptions::default(),
                &mut |_| {},
            );
            assert!(
                outcome.error.is_none(),
                "{dialect:?}: {:?}\n{}",
                outcome.error,
                String::from_utf8_lossy(&dump)
            );
        } else {
            let script = String::from_utf8(dump.clone()).unwrap();
            target
                .execute(&script, &mut |_| {})
                .unwrap_or_else(|error| panic!("{dialect:?}: {error}\n{script}"));
        }
        let _ = target.close();
        let mut reader = Session::new(&restored);
        assert_eq!(
            run(&mut reader, "SELECT id, name FROM people ORDER BY id"),
            expected,
            "{dialect:?}\n{}",
            String::from_utf8_lossy(&dump)
        );
    }
}

#[test]
fn a_postgresql_dump_carries_roles_grants_routines_and_triggers() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE ROLE reader;
         CREATE ROLE ada LOGIN PASSWORD 'secret';
         GRANT reader TO ada;
         CREATE TABLE notes (id integer PRIMARY KEY, body text, touched integer DEFAULT 0);
         GRANT SELECT ON notes TO reader;
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.touched := 1; RETURN NEW; END $$;
         CREATE TRIGGER notes_touch BEFORE INSERT ON notes FOR EACH ROW EXECUTE FUNCTION touch();
         INSERT INTO notes (id, body) VALUES (1, 'hi');",
    );
    let mut dump = Vec::new();
    let report = dump_sql(&mut session, Dialect::PostgreSql, &mut dump).unwrap();
    assert_eq!((report.roles, report.routines, report.triggers), (2, 1, 1));
    assert!(report.grants >= 1);
    let text = String::from_utf8(dump).unwrap();
    for expected in [
        "CREATE ROLE reader NOLOGIN;",
        "CREATE ROLE ada LOGIN PASSWORD 'SCRAM-SHA-256$",
        "GRANT reader TO ada;",
        "GRANT SELECT ON public.notes TO reader;",
        "CREATE OR REPLACE FUNCTION public.touch()",
        "CREATE TRIGGER notes_touch",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(
        text.find("INSERT INTO public.notes").unwrap()
            < text.find("CREATE TRIGGER notes_touch").unwrap()
    );
    assert!(!text.contains("secret"));
}

fn dumped(session: &mut Session<'_>) -> String {
    let mut dump = Vec::new();
    dump_sql(session, Dialect::PostgreSql, &mut dump).unwrap();
    String::from_utf8(dump).unwrap()
}

/// Dumps what `sql` makes, restores it with its roles into an empty database and checks that a
/// dump of that one is the same text.
fn round_trip(sql: &str) -> (MemoryStore, String) {
    let source = MemoryStore::default();
    let mut session = Session::new(&source);
    run(&mut session, sql);
    let first = dumped(&mut session);
    let restored = MemoryStore::default();
    let mut target = Session::new(&restored);
    let mut input = first.as_bytes();
    let options = RestoreOptions {
        roles: true,
        ..RestoreOptions::default()
    };
    let outcome = restore_dump(&mut target, &mut input, options, &mut |_| {});
    assert!(outcome.error.is_none(), "{:?}\n{first}", outcome.error);
    assert!(outcome.skipped.is_empty(), "{:?}\n{first}", outcome.skipped);
    assert!(
        outcome.consequences.is_empty(),
        "{:?}\n{first}",
        outcome.consequences
    );
    let second = dumped(&mut target);
    assert_eq!(first, second);
    let _ = target.close();
    (restored, first)
}

#[test]
fn types_domains_and_generated_and_identity_columns_come_back() {
    let (store, text) = round_trip(
        "CREATE SCHEMA shop;
         CREATE SCHEMA empty;
         CREATE TYPE shop.mood AS ENUM ('calm', 'it''s busy');
         CREATE TYPE pair AS (a integer, feeling shop.mood);
         CREATE DOMAIN positive AS integer DEFAULT 1 NOT NULL CONSTRAINT above_zero CHECK (VALUE > 0);
         CREATE TABLE shop.\"Order\" (
             id bigint GENERATED ALWAYS AS IDENTITY (START WITH 10 INCREMENT BY 5),
             \"select\" shop.mood DEFAULT 'calm',
             n positive,
             both_of pair,
             ratio double precision,
             twice integer GENERATED ALWAYS AS (n * 2) STORED,
             CONSTRAINT order_key PRIMARY KEY (id),
             CONSTRAINT small CHECK (n < 100),
             CONSTRAINT one_mood UNIQUE NULLS NOT DISTINCT (\"select\")
         );
         INSERT INTO shop.\"Order\" (\"select\", n, both_of, ratio) VALUES ('it''s busy', 3, ROW(1, 'calm'), '-0'), ('calm', 4, NULL, 'NaN');",
    );
    assert!(
        text.contains("CREATE SCHEMA IF NOT EXISTS empty;"),
        "{text}"
    );
    assert!(
        text.contains("CONSTRAINT order_key PRIMARY KEY (id)"),
        "{text}"
    );
    assert!(text.contains("OVERRIDING SYSTEM VALUE"), "{text}");
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "INSERT INTO shop.\"Order\" (\"select\", n) VALUES (NULL, 5) RETURNING id, twice"
        ),
        "id|twice\n20|10\nINSERT 0 1"
    );
    assert!(session.execute("SELECT 0::positive", &mut |_| {}).is_err());
}

#[test]
fn partitions_foreign_keys_and_views_come_back_in_an_order_that_loads() {
    let (store, text) = round_trip(
        "CREATE TABLE events (id integer NOT NULL, day date NOT NULL, note text, CONSTRAINT events_pkey PRIMARY KEY (id, day)) PARTITION BY RANGE (day);
         CREATE TABLE events_2024 PARTITION OF events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
         CREATE TABLE events_rest PARTITION OF events DEFAULT;
         CREATE INDEX events_note ON events (note);
         INSERT INTO events VALUES (1, '2024-05-05', 'a'), (2, '2030-01-01', 'b');
         CREATE TABLE a (id integer PRIMARY KEY, b_id integer);
         CREATE TABLE b (id integer PRIMARY KEY, a_id integer CONSTRAINT b_a REFERENCES a (id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED);
         ALTER TABLE a ADD CONSTRAINT a_b FOREIGN KEY (b_id) REFERENCES b (id) NOT VALID;
         CREATE VIEW zz AS SELECT id FROM a;
         CREATE VIEW aa (first) AS SELECT id FROM zz WHERE id > 0 WITH LOCAL CHECK OPTION;",
    );
    assert!(
        text.find("CREATE VIEW public.zz").unwrap() < text.find("CREATE VIEW public.aa").unwrap()
    );
    assert!(!text.contains("INSERT INTO public.events ("), "{text}");
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "SELECT tableoid::regclass::text AS part, id FROM events ORDER BY id"
        ),
        "part|id\nevents_2024|1\nevents_rest|2\nSELECT 2"
    );
    assert!(
        session
            .execute("INSERT INTO aa VALUES (-1)", &mut |_| {})
            .is_err()
    );
}

#[test]
fn materialized_views_come_back_filled_or_not_and_stay_read_only() {
    let (store, text) = round_trip(
        "CREATE TABLE t (id integer PRIMARY KEY, n integer);
         INSERT INTO t VALUES (1, 10), (2, 20);
         CREATE MATERIALIZED VIEW filled (total) AS SELECT sum(n) FROM t;
         CREATE MATERIALIZED VIEW waiting AS SELECT id FROM t WITH NO DATA;
         CREATE UNIQUE INDEX waiting_id ON waiting (id);",
    );
    assert!(!text.contains("eggdb_internal"), "{text}");
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "SELECT total FROM filled"),
        "total\n30\nSELECT 1"
    );
    let unfilled = session
        .execute("SELECT * FROM waiting", &mut |_| {})
        .unwrap_err();
    assert_eq!(unfilled.state().code(), "55000");
    let changed = session
        .execute("DELETE FROM filled", &mut |_| {})
        .unwrap_err();
    assert_eq!(changed.state().code(), "42809");
}

#[test]
fn rules_triggers_policies_comments_and_grants_come_back() {
    let (store, text) = round_trip(
        "CREATE ROLE reader;
         CREATE ROLE ada LOGIN CONNECTION LIMIT 3;
         CREATE TABLE notes (id integer PRIMARY KEY, body text, touched integer DEFAULT 0);
         COMMENT ON TABLE notes IS 'what''s written';
         COMMENT ON COLUMN notes.body IS 'the text';
         CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.touched := 1; RETURN NEW; END $$;
         CREATE TRIGGER notes_touch BEFORE INSERT OR UPDATE OF body ON notes FOR EACH ROW WHEN (NEW.id > 0) EXECUTE FUNCTION touch();
         ALTER TABLE notes DISABLE TRIGGER notes_touch;
         CREATE RULE keep AS ON DELETE TO notes DO INSTEAD NOTHING;
         CREATE POLICY own ON notes AS RESTRICTIVE FOR SELECT TO reader USING (id > 1);
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         ALTER TABLE notes OWNER TO ada;
         GRANT SELECT, INSERT ON notes TO reader WITH GRANT OPTION;
         GRANT UPDATE (body) ON notes TO reader;
         GRANT DELETE ON notes TO PUBLIC;
         INSERT INTO notes (id, body) VALUES (1, 'hi');",
    );
    for expected in [
        "CREATE ROLE ada LOGIN CONNECTION LIMIT 3;",
        "CREATE TRIGGER notes_touch BEFORE INSERT OR UPDATE OF body ON public.notes FOR EACH ROW WHEN (NEW.id > 0) EXECUTE FUNCTION touch();",
        "GRANT SELECT, INSERT ON public.notes TO reader WITH GRANT OPTION;",
        "GRANT UPDATE (body) ON public.notes TO reader;",
        "GRANT DELETE ON public.notes TO PUBLIC;",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert!(!text.contains("eggdb_rule_"), "{text}");
    let mut session = Session::new(&store);
    assert_eq!(
        run(&mut session, "DELETE FROM notes; SELECT touched FROM notes"),
        "DELETE 0\ntouched\n0\nSELECT 1"
    );
}

#[test]
fn what_other_dialects_made_comes_back_in_their_dialect() {
    let source = MemoryStore::default();
    let mut mysql = Session::with_dialect(&source, Dialect::MySql);
    run(
        &mut mysql,
        "CREATE TABLE seen (id int PRIMARY KEY AUTO_INCREMENT, label varchar(20) DEFAULT 'a\\'b', n int, twice int AS (n * 2) STORED, at timestamp DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, CONSTRAINT short CHECK (char_length(label) < 10));
         INSERT INTO seen (n) VALUES (4), (5);
         CREATE VIEW labels AS SELECT concat(label, '!') AS shouted FROM seen;",
    );
    let _ = mysql.close();
    let mut session = Session::new(&source);
    let text = dumped(&mut session);
    assert!(text.contains("DO LANGUAGE mysql"), "{text}");
    assert!(text.contains("eggdb_expression('mysql', "), "{text}");
    let restored = MemoryStore::default();
    let mut target = Session::new(&restored);
    let mut input = text.as_bytes();
    let outcome = restore_dump(
        &mut target,
        &mut input,
        RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(outcome.error.is_none(), "{:?}\n{text}", outcome.error);
    assert_eq!(dumped(&mut target), text);
    let _ = target.close();
    let mut mysql = Session::with_dialect(&restored, Dialect::MySql);
    run(&mut mysql, "INSERT INTO seen (n) VALUES (6)");
    assert_eq!(
        run(
            &mut mysql,
            "SELECT id, twice FROM seen ORDER BY id DESC LIMIT 1"
        ),
        run(&mut mysql, "SELECT 3 AS id, 12 AS twice")
    );
    assert_eq!(
        run(&mut mysql, "SELECT shouted FROM labels LIMIT 1"),
        run(&mut mysql, "SELECT 'a\\'b!' AS shouted")
    );
}

#[test]
fn an_event_trigger_fires_and_comes_back_after_everything_it_would_fire_on() {
    let (store, text) = round_trip(
        "CREATE TABLE log (tag text);
         CREATE FUNCTION note() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO public.log VALUES (tg_tag); END $$;
         CREATE EVENT TRIGGER watch ON ddl_command_end WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION note();
         CREATE TABLE first (id integer);",
    );
    assert!(
        text.rfind("CREATE EVENT TRIGGER watch").unwrap() > text.rfind("CREATE TABLE").unwrap()
    );
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "CREATE TABLE second (id integer); SELECT count(*) FROM log"
        ),
        "CREATE TABLE\ncount\n2\nSELECT 1"
    );
}

fn restored_from(source: &MemoryStore, target: &MemoryStore) -> String {
    let mut session = Session::new(source);
    let mut dump = Vec::new();
    let report = dump_sql(&mut session, Dialect::PostgreSql, &mut dump).unwrap();
    let text = String::from_utf8_lossy(&dump).into_owned();
    assert_eq!(report.notes, 0, "{text}");
    let mut session = Session::new(target);
    let outcome = restore_dump(
        &mut session,
        &mut dump.as_slice(),
        RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(outcome.error.is_none(), "{:?}\n{text}", outcome.error);
    text
}

#[test]
fn a_dump_restores_interval_partitioning_with_its_transition_point() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    run(
        &mut session,
        "CREATE TABLE readings (id NUMBER, n NUMBER) PARTITION BY RANGE (n) INTERVAL (10) (PARTITION low VALUES LESS THAN (10))",
    );
    run(&mut session, "INSERT INTO readings VALUES (1, 5)");
    run(&mut session, "INSERT INTO readings VALUES (2, 47)");
    let restored = MemoryStore::default();
    let text = restored_from(&store, &restored);
    assert!(text.contains("SET INTERVAL (10)"), "{text}");
    let mut target = Session::with_dialect(&restored, Dialect::Oracle);
    run(&mut target, "INSERT INTO readings VALUES (3, 23)");
    run(&mut target, "INSERT INTO readings VALUES (4, 99)");
    assert_eq!(
        run(
            &mut Session::new(&restored),
            "SELECT count(*) FROM pg_inherits"
        ),
        run(
            &mut Session::new(&store),
            "SELECT count(*) + 2 AS count FROM pg_inherits"
        )
    );
    run(&mut target, "ALTER TABLE readings SET INTERVAL ()");
    assert!(
        target
            .execute("INSERT INTO readings VALUES (5, 500)", &mut |_| {})
            .is_err()
    );
}

#[test]
fn a_dump_restores_the_policies_of_dbms_rls() {
    let store = MemoryStore::default();
    run(
        &mut Session::new(&store),
        "CREATE TABLE notes (id integer PRIMARY KEY, owner text);
         INSERT INTO notes VALUES (1, 'ADA'), (2, 'GRACE'), (3, 'ADA')",
    );
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    run(
        &mut oracle,
        "CREATE OR REPLACE FUNCTION first_rows(schema_name IN VARCHAR2, table_name IN VARCHAR2) RETURN VARCHAR2 IS\nBEGIN\n  RETURN 'id < 3';\nEND;",
    );
    for (name, kind) in [
        ("FIRST_ONES", "DBMS_RLS.STATIC"),
        ("ALWAYS_ASKED", "DBMS_RLS.DYNAMIC"),
    ] {
        run(
            &mut oracle,
            &format!(
                "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'NOTES', policy_name => '{name}', policy_function => 'FIRST_ROWS', policy_type => {kind}); END;"
            ),
        );
    }
    let restored = MemoryStore::default();
    let text = restored_from(&store, &restored);
    assert!(text.contains("DBMS_RLS.ENABLE_POLICY("), "{text}");
    let policies = "SELECT policyname, cmd, qual, with_check FROM pg_policies ORDER BY policyname";
    assert_eq!(
        run(&mut Session::new(&restored), policies),
        run(&mut Session::new(&store), policies)
    );
    run(
        &mut Session::new(&restored),
        "CREATE USER ada LOGIN; GRANT SELECT ON notes TO ada",
    );
    let mut ada = Session::new(&restored);
    ada.identify_role("ada", "eggdb").unwrap();
    assert_eq!(
        run(
            &mut ada,
            "SELECT string_agg(id::text, ',' ORDER BY id) AS ids FROM notes"
        ),
        "ids\n1,2\nSELECT 1"
    );
}

#[test]
fn a_dump_restores_the_endpoints_of_sql_server() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::SqlServer);
    run(
        &mut session,
        "CREATE ENDPOINT [Reports in] STATE = STARTED AS TCP (LISTENER_PORT = 14330, LISTENER_IP = (127.0.0.1)) FOR TSQL ()",
    );
    run(
        &mut session,
        "CREATE ENDPOINT mirror STATE = STOPPED AS TCP (LISTENER_PORT = 5022) FOR DATABASE_MIRRORING (ROLE = ALL)",
    );
    let restored = MemoryStore::default();
    restored_from(&store, &restored);
    let listed = "SELECT name, protocol_desc, type_desc, state_desc, port, ip_address FROM sys.tcp_endpoints ORDER BY name";
    assert_eq!(
        run(
            &mut Session::with_dialect(&restored, Dialect::SqlServer),
            listed
        ),
        run(&mut session, listed)
    );
}
