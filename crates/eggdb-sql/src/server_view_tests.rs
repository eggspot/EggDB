use crate::Session;
use crate::memory_store::MemoryStore;

pub(crate) fn rows(session: &mut Session<'_>, sql: &str) -> Vec<String> {
    let mut shown = Vec::new();
    session
        .execute(sql, &mut |result| {
            shown = result
                .rows
                .iter()
                .map(|row| {
                    let cells: Vec<String> =
                        row.iter().map(|value| value.to_text().unwrap_or_else(|| "NULL".to_owned())).collect();
                    cells.join("|")
                })
                .collect();
        })
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    shown
}

pub(crate) fn one(session: &mut Session<'_>, sql: &str) -> String {
    let rows = rows(session, sql);
    assert_eq!(rows.len(), 1, "{sql}: {rows:?}");
    rows.into_iter().next().unwrap_or_default()
}

pub(crate) fn run(session: &mut Session<'_>, statements: &[&str]) {
    for sql in statements {
        session.execute(sql, &mut |_| {}).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

pub(crate) fn state(session: &mut Session<'_>, sql: &str) -> String {
    session.execute(sql, &mut |_| {}).expect_err(sql).state().code().to_owned()
}

pub(crate) fn farm(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    run(
        &mut session,
        &[
            "CREATE TABLE hens (id integer PRIMARY KEY, name text)",
            "CREATE INDEX hens_name ON hens (name)",
            "INSERT INTO hens VALUES (1, 'ada'), (2, 'bea'), (3, 'cleo')",
        ],
    );
    session
}

#[test]
fn a_tables_figures_count_what_changed_it_and_what_read_it() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    run(
        &mut session,
        &[
            "UPDATE hens SET name = 'dot' WHERE id = 3",
            "DELETE FROM hens WHERE id = 2",
            "SELECT count(*) FROM hens",
        ],
    );
    let written = "SELECT n_tup_ins, n_tup_upd, n_tup_del FROM pg_stat_user_tables WHERE relname = 'hens'";
    assert_eq!(one(&mut session, written), "3|1|1");
    assert_eq!(
        one(&mut session, "SELECT seq_scan > 0, seq_tup_read >= 2 FROM pg_stat_user_tables WHERE relname = 'hens'"),
        "t|t"
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT pg_stat_get_tuples_inserted(relid) = n_tup_ins AND pg_stat_get_tuples_deleted(relid) = n_tup_del \
             FROM pg_stat_all_tables WHERE relname = 'hens'"
        ),
        "t"
    );
    run(&mut session, &["SELECT pg_stat_reset_single_table_counters('hens'::regclass)"]);
    assert_eq!(one(&mut session, written), "0|0|0");
}

#[test]
fn an_indexs_figures_count_its_scans() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    let scans = "SELECT idx_scan FROM pg_stat_user_indexes WHERE indexrelname = 'hens_name'";
    let before: i64 = one(&mut session, scans).parse().unwrap();
    run(&mut session, &["SELECT id FROM hens WHERE name = 'bea'"]);
    assert_eq!(one(&mut session, scans), (before + 1).to_string());
}

#[test]
fn analyze_and_vacuum_leave_their_times() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    let shown = "SELECT analyze_count, last_analyze IS NOT NULL, vacuum_count, last_vacuum IS NOT NULL, \
                 autovacuum_count FROM pg_stat_user_tables WHERE relname = 'hens'";
    assert_eq!(one(&mut session, shown), "0|f|0|f|0");
    run(&mut session, &["ANALYZE hens", "VACUUM hens"]);
    assert_eq!(one(&mut session, shown), "1|t|1|t|0");
}

#[test]
fn the_databases_figures_count_its_transactions() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    let ended = "SELECT xact_commit, xact_rollback FROM pg_stat_database WHERE datname = current_database()";
    let parsed = |shown: String| -> Vec<i64> { shown.split('|').map(|cell| cell.parse().unwrap()).collect() };
    let before = parsed(one(&mut session, ended));
    run(&mut session, &["BEGIN", "INSERT INTO hens VALUES (9, 'zoe')", "ROLLBACK"]);
    let after = parsed(one(&mut session, ended));
    assert_eq!(after[1], before[1] + 1);
    assert!(after[0] > before[0]);
}

#[test]
fn functions_are_counted_only_when_they_are_tracked() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    run(
        &mut session,
        &[
            "CREATE FUNCTION lay(n integer) RETURNS integer LANGUAGE plpgsql AS 'BEGIN RETURN n + 1; END'",
            "SELECT lay(1)",
        ],
    );
    let calls = "SELECT calls FROM pg_stat_user_functions WHERE funcname = 'lay'";
    assert_eq!(rows(&mut session, calls), Vec::<String>::new());
    run(&mut session, &["SET track_functions = 'all'", "SELECT lay(1)", "SELECT lay(2)"]);
    assert_eq!(rows(&mut session, calls), ["2"]);
}

#[test]
fn only_a_superuser_resets_figures() {
    let store = MemoryStore::default();
    crate::memory_store::use_seeded_random_bytes();
    let mut admin = farm(&store);
    run(&mut admin, &["CREATE USER clerk WITH PASSWORD 'secret'"]);
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(state(&mut clerk, "SELECT pg_stat_reset()"), "42501");
    assert_eq!(state(&mut clerk, "SELECT * FROM pg_hba_file_rules"), "42501");
    assert_eq!(state(&mut clerk, "SELECT * FROM pg_authid"), "42501");
}

#[test]
fn cursors_and_prepared_statements_are_listed_with_their_texts() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    run(
        &mut session,
        &["PREPARE find (integer) AS SELECT name FROM hens WHERE id = $1", "EXECUTE find(1)", "EXECUTE find(2)"],
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT name, parameter_types, from_sql, generic_plans, custom_plans FROM pg_prepared_statements"
        ),
        "find|{integer}|t|0|2"
    );
    assert!(one(&mut session, "SELECT statement FROM PG_PREPARED_STATEMENTS").contains("PREPARE find"));
    run(&mut session, &["DEALLOCATE find", "BEGIN", "DECLARE walk SCROLL CURSOR FOR SELECT id FROM hens"]);
    assert_eq!(rows(&mut session, "SELECT name FROM pg_prepared_statements"), Vec::<String>::new());
    assert_eq!(
        one(&mut session, "SELECT name, is_holdable, is_binary, is_scrollable FROM pg_cursors"),
        "walk|f|f|t"
    );
    assert!(one(&mut session, "SELECT statement FROM pg_cursors").contains("DECLARE walk"));
    run(&mut session, &["COMMIT"]);
    assert_eq!(rows(&mut session, "SELECT name FROM pg_cursors"), Vec::<String>::new());
}

#[test]
fn locks_show_who_holds_and_how() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    session.set_backend_pid(4_711);
    run(&mut session, &["SELECT pg_advisory_lock(7)", "SELECT pg_advisory_lock_shared(3, 4)"]);
    let held = "SELECT classid, objid, objsubid, mode, granted, pid FROM pg_locks \
                WHERE locktype = 'advisory' ORDER BY objsubid";
    assert_eq!(
        rows(&mut session, held),
        ["0|7|1|ExclusiveLock|t|4711", "3|4|2|ShareLock|t|4711"]
    );
    assert_eq!(one(&mut session, "SELECT pg_backend_pid()"), "4711");
    run(&mut session, &["SELECT pg_advisory_unlock_all()"]);
    assert_eq!(rows(&mut session, held), Vec::<String>::new());
}

#[test]
fn an_extension_is_listed_from_its_creation_to_its_drop() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let listed = "SELECT extname, extversion FROM pg_extension WHERE extname = 'pg_trgm'";
    let available = "SELECT installed_version FROM pg_available_extensions WHERE name = 'pg_trgm'";
    assert_eq!(rows(&mut session, listed), Vec::<String>::new());
    assert_eq!(one(&mut session, available), "NULL");
    run(&mut session, &["CREATE EXTENSION pg_trgm", "CREATE EXTENSION IF NOT EXISTS pg_trgm"]);
    assert_eq!(state(&mut session, "CREATE EXTENSION pg_trgm"), "42710");
    assert_eq!(rows(&mut session, listed), ["pg_trgm|1.6"]);
    assert_eq!(one(&mut session, available), "1.6");
    run(&mut session, &["ALTER EXTENSION pg_trgm UPDATE", "ALTER EXTENSION pg_trgm UPDATE TO '1.6'"]);
    assert_eq!(state(&mut session, "ALTER EXTENSION pg_trgm UPDATE TO '9.9'"), "22023");
    run(&mut session, &["DROP EXTENSION pg_trgm", "DROP EXTENSION IF EXISTS pg_trgm"]);
    assert_eq!(state(&mut session, "DROP EXTENSION pg_trgm"), "42704");
    assert_eq!(rows(&mut session, listed), Vec::<String>::new());
    assert_eq!(state(&mut session, "CREATE EXTENSION no_such"), "0A000");
}

#[test]
fn an_extension_made_by_a_script_is_dropped_through_its_schema() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, &["CREATE EXTENSION eggdb_ledger"]);
    assert_eq!(rows(&mut session, "SELECT extname FROM pg_extension WHERE extname = 'eggdb_ledger'"), ["eggdb_ledger"]);
    assert_eq!(state(&mut session, "DROP EXTENSION eggdb_ledger"), "0A000");
}

#[test]
fn roles_are_read_through_every_view_of_them() {
    let store = MemoryStore::default();
    crate::memory_store::use_seeded_random_bytes();
    let mut session = Session::new(&store);
    run(&mut session, &["CREATE ROLE keepers", "CREATE USER clerk WITH PASSWORD 'secret' IN ROLE keepers"]);
    assert_eq!(one(&mut session, "SELECT rolcanlogin, rolpassword LIKE 'SCRAM-SHA-256$%' FROM pg_authid WHERE rolname = 'clerk'"), "t|t");
    assert_eq!(one(&mut session, "SELECT usesuper, passwd FROM pg_user WHERE usename = 'clerk'"), "f|********");
    assert_eq!(
        one(
            &mut session,
            "SELECT u.usename FROM pg_group g JOIN pg_user u ON u.usesysid = ANY (g.grolist) WHERE g.groname = 'keepers'"
        ),
        "clerk"
    );
}

#[test]
fn every_server_view_answers_a_plain_select() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    for relation in crate::pg_catalog::server_relation_names() {
        session
            .execute(&format!("SELECT * FROM pg_catalog.{relation}"), &mut |_| {})
            .unwrap_or_else(|error| panic!("{relation}: {error}"));
    }
}

#[test]
fn operator_families_name_their_operators_and_functions() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        rows(
            &mut session,
            "SELECT o.oprname FROM pg_amop a JOIN pg_operator o ON o.oid = a.amopopr \
             JOIN pg_opfamily f ON f.oid = a.amopfamily JOIN pg_am m ON m.oid = f.opfmethod \
             WHERE m.amname = 'btree' AND f.opfname = 'integer_ops' \
             AND a.amoplefttype = 'int4'::regtype AND a.amoprighttype = 'int4'::regtype ORDER BY a.amopstrategy"
        ),
        ["<", "<=", "=", ">=", ">"]
    );
}

#[test]
fn postgresqls_smaller_functions_answer() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    for (call, answer) in [
        ("array_sort(ARRAY[3, NULL, 1])", "{1,3,NULL}"),
        ("array_sort(ARRAY[3, NULL, 1], true)", "{NULL,3,1}"),
        ("array_sort(ARRAY[3, NULL, 1], true, false)", "{3,1,NULL}"),
        ("jsonb_populate_record_valid(NULL::hens, '{\"id\": \"egg\"}')", "f"),
        ("jsonb_populate_record_valid(NULL::hens, '{\"id\": 4}')", "t"),
        ("pg_input_is_valid('42', 'integer')", "t"),
        ("pg_input_is_valid('42000000000', 'integer')", "f"),
        ("(pg_input_error_info('egg', 'integer')).sql_error_code", "22P02"),
        ("COLLATION FOR ('egg' COLLATE \"C\")", "\"C\""),
        ("xmltext('a < b')", "a &lt; b"),
        ("length(pg_sleep_for('0 seconds')::text)", "0"),
    ] {
        assert_eq!(one(&mut session, &format!("SELECT {call}")), answer, "{call}");
    }
    assert_eq!(
        one(&mut session, "SELECT message, sql_error_code FROM pg_input_error_info('300', 'char(2)')"),
        "value too long for type character(2)|22001"
    );
    run(&mut session, &["LISTEN flock"]);
    assert_eq!(rows(&mut session, "SELECT * FROM pg_listening_channels()"), ["flock"]);
}
