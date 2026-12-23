use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{QueryResult, Session, SqlError};

fn results(session: &mut Session<'_>, sql: &str) -> Result<Vec<QueryResult>, SqlError> {
    let mut results = Vec::new();
    session.execute(sql, &mut |result| results.push(result))?;
    Ok(results)
}

fn answer(session: &mut Session<'_>, sql: &str) -> String {
    match results(session, sql) {
        Ok(results) => results.last().map(render).unwrap_or_default(),
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match results(session, sql) {
        Ok(results) => panic!("{sql} succeeded: {:?}", results.last().map(render)),
        Err(error) => error.state().code().to_owned(),
    }
}

fn shown(session: &mut Session<'_>, name: &str) -> String {
    answer(session, &format!("SHOW {name}"))
        .lines()
        .nth(1)
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn every_parameter_reads_its_unit_range_and_choices() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for (name, value, expected) in [
        ("maintenance_work_mem", "'1GB'", "1GB"),
        ("maintenance_work_mem", "2048", "2MB"),
        ("effective_cache_size", "'1GB'", "1GB"),
        ("deadlock_timeout", "'2s'", "2s"),
        ("deadlock_timeout", "1500", "1500ms"),
        ("random_page_cost", "1.1", "1.1"),
        ("enable_seqscan", "no", "off"),
        ("bytea_output", "escape", "escape"),
    ] {
        answer(&mut session, &format!("SET {name} = {value}"));
        assert_eq!(shown(&mut session, name), expected, "{name} = {value}");
    }
    for (sql, code) in [
        ("SET maintenance_work_mem = '1 parsec'", "22023"),
        ("SET random_page_cost = -1", "22023"),
        ("SET enable_seqscan = maybe", "22023"),
        ("SET bytea_output = octal", "22023"),
        ("SET shared_buffers = '1GB'", "55P02"),
        ("SET block_size = 4096", "55P02"),
    ] {
        assert_eq!(state(&mut session, sql), code, "{sql}");
    }
    answer(&mut session, "RESET ALL");
    assert_eq!(shown(&mut session, "enable_seqscan"), "on");
}

#[test]
fn pg_settings_shows_units_ranges_choices_and_contexts() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "SET deadlock_timeout = '3s'");
    assert_eq!(
        answer(
            &mut session,
            "SELECT setting, unit, context, vartype, boot_val, source FROM pg_settings WHERE name = 'deadlock_timeout'"
        ),
        "setting|unit|context|vartype|boot_val|source\n3000|ms|superuser|integer|1000|session\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT enumvals FROM pg_settings WHERE name = 'bytea_output'"),
        "enumvals\n{escape,hex}\nSELECT 1"
    );
}

#[test]
fn alter_system_sets_what_new_sessions_start_with() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    admin.identify("eggdb", "eggdb");
    answer(&mut admin, "ALTER SYSTEM SET random_page_cost = 1.5");
    answer(&mut admin, "ALTER SYSTEM SET max_connections = 250");
    assert_eq!(state(&mut admin, "ALTER SYSTEM SET no_such_setting = 1"), "42704");
    assert_eq!(shown(&mut admin, "random_page_cost"), "4");
    let mut later = Session::new(&store);
    later.identify("eggdb", "eggdb");
    assert_eq!(shown(&mut later, "random_page_cost"), "1.5");
    assert_eq!(shown(&mut later, "max_connections"), "250");
    answer(&mut admin, "ALTER SYSTEM RESET ALL");
    let mut last = Session::new(&store);
    last.identify("eggdb", "eggdb");
    assert_eq!(shown(&mut last, "random_page_cost"), "4");
}

#[test]
fn superuser_settings_need_a_superuser_or_a_grant() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    answer(&mut admin, "CREATE ROLE clerk LOGIN");
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(state(&mut clerk, "SET deadlock_timeout = 10"), "42501");
    assert_eq!(state(&mut clerk, "SET session_replication_role = replica"), "42501");
    answer(&mut clerk, "SET work_mem = '8MB'");
    answer(&mut admin, "GRANT SET ON PARAMETER deadlock_timeout TO clerk");
    answer(&mut clerk, "SET deadlock_timeout = 10");
}

#[test]
fn the_replica_role_skips_triggers_and_foreign_keys() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE parents (id int PRIMARY KEY)");
    answer(&mut session, "CREATE TABLE children (id int PRIMARY KEY, parent int REFERENCES parents)");
    assert_eq!(state(&mut session, "INSERT INTO children VALUES (1, 9)"), "23503");
    answer(&mut session, "SET session_replication_role = replica");
    answer(&mut session, "INSERT INTO children VALUES (1, 9)");
    answer(&mut session, "RESET session_replication_role");
    assert_eq!(state(&mut session, "INSERT INTO children VALUES (2, 9)"), "23503");
}

#[test]
fn null_comparisons_and_null_array_items_follow_their_settings() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(answer(&mut session, "SELECT (NULL = NULL) IS NULL AS unknown"), "unknown\nt\nSELECT 1");
    answer(&mut session, "SET transform_null_equals = on");
    answer(&mut session, "CREATE TABLE notes (id int PRIMARY KEY, body text)");
    answer(&mut session, "INSERT INTO notes VALUES (1, NULL), (2, 'x')");
    assert_eq!(answer(&mut session, "SELECT id FROM notes WHERE body = NULL"), "id\n1\nSELECT 1");
    answer(&mut session, "SET array_nulls = off");
    assert_eq!(
        answer(&mut session, "SELECT ('{a,NULL}'::text[])[2] IS NULL AS missing"),
        "missing\nf\nSELECT 1"
    );
}

#[test]
fn row_security_off_refuses_a_query_a_policy_would_filter() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    answer(&mut admin, "CREATE ROLE clerk LOGIN");
    answer(&mut admin, "CREATE TABLE letters (id int PRIMARY KEY, reader text)");
    answer(&mut admin, "ALTER TABLE letters ENABLE ROW LEVEL SECURITY");
    answer(&mut admin, "CREATE POLICY own ON letters USING (reader = current_user)");
    answer(&mut admin, "GRANT SELECT ON letters TO clerk");
    answer(&mut admin, "INSERT INTO letters VALUES (1, 'clerk'), (2, 'boss')");
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(answer(&mut clerk, "SELECT id FROM letters"), "id\n1\nSELECT 1");
    answer(&mut clerk, "SET row_security = off");
    assert_eq!(state(&mut clerk, "SELECT id FROM letters"), "42501");
    answer(&mut admin, "SET row_security = off");
    assert_eq!(answer(&mut admin, "SELECT count(*) AS n FROM letters"), "n\n2\nSELECT 1");
}
