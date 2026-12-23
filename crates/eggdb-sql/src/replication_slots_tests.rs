use super::*;
use crate::Session;
use crate::capture_history::tests::run_captured;
use crate::memory_store::MemoryStore;

fn rows_of(session: &mut Session<'_>, sql: &str) -> Vec<String> {
    let mut shown = Vec::new();
    session
        .execute(sql, &mut |result| {
            shown = result
                .rows
                .iter()
                .map(|row| {
                    let cells: Vec<String> = row
                        .iter()
                        .map(|value| value.to_text().unwrap_or_else(|| "NULL".to_owned()))
                        .collect();
                    cells.join("|")
                })
                .collect();
        })
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    shown
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    session.execute(sql, &mut |_| {}).expect_err(sql).state().code().to_owned()
}

fn farm() -> MemoryStore {
    let store = MemoryStore::default();
    Session::new(&store)
        .execute("CREATE TABLE eggs (id INTEGER PRIMARY KEY, colour TEXT)", &mut |_| {})
        .unwrap();
    store
}

#[test]
fn a_record_keeps_what_the_slot_is_and_an_old_one_is_a_pgoutput_slot() {
    let slot = Slot {
        name: "eggs".to_owned(),
        sequence: 7,
        plugin: Some(TEST_DECODING.to_owned()),
        two_phase: true,
        failover: false,
        reserved: true,
        owner: None,
        created_at: 5,
    };
    assert_eq!(Slot::decode("eggs", &slot.encode()), slot);
    let moved = Slot::decode("eggs", &advanced(&slot.encode(), 9));
    assert_eq!((moved.sequence, moved.created_at), (9, 5));
    let old = Slot::decode("old", &3u64.to_le_bytes());
    assert_eq!((old.sequence, old.plugin.as_deref(), old.reserved), (3, Some(PGOUTPUT), true));
}

#[test]
fn a_slot_shows_each_change_until_it_is_got() {
    let store = farm();
    let mut session = Session::new(&store);
    assert_eq!(
        rows_of(&mut session, "SELECT * FROM pg_create_logical_replication_slot('hatch', 'test_decoding')"),
        ["hatch|0/0"]
    );
    run_captured(&store, 1, "INSERT INTO eggs VALUES (1, 'brown')");
    run_captured(&store, 2, "UPDATE eggs SET colour = 'it''s white' WHERE id = 1");
    let peeked = rows_of(&mut session, "SELECT data FROM pg_logical_slot_peek_changes('hatch', NULL, NULL)");
    assert_eq!(
        peeked,
        [
            "BEGIN 1",
            "table public.eggs: INSERT: id[integer]:1 colour[text]:'brown'",
            "COMMIT 1",
            "BEGIN 2",
            "table public.eggs: UPDATE: id[integer]:1 colour[text]:'it''s white'",
            "COMMIT 2",
        ]
    );
    assert_eq!(
        rows_of(
            &mut session,
            "SELECT data FROM pg_logical_slot_get_changes('hatch', NULL, 1, 'include-xids', '0')"
        ),
        ["BEGIN", "table public.eggs: INSERT: id[integer]:1 colour[text]:'brown'", "COMMIT"]
    );
    assert_eq!(
        rows_of(&mut session, "SELECT count(*) FROM pg_logical_slot_get_changes('hatch', NULL, NULL)"),
        ["3"]
    );
    assert!(rows_of(&mut session, "SELECT * FROM pg_logical_slot_peek_changes('hatch', NULL, NULL)").is_empty());
}

#[test]
fn a_transactional_message_reaches_the_slot_between_begin_and_commit() {
    let store = farm();
    let mut session = Session::new(&store);
    rows_of(&mut session, "SELECT pg_create_logical_replication_slot('hatch', 'test_decoding')");
    run_captured(&store, 1, "SELECT pg_logical_emit_message(true, 'farm', 'hello')");
    assert_eq!(
        rows_of(&mut session, "SELECT data FROM pg_logical_slot_get_changes('hatch', NULL, NULL)"),
        ["BEGIN 1", "message: transactional: 1 prefix: farm, sz: 5 content:hello", "COMMIT 1"]
    );
}

#[test]
fn slots_are_copied_advanced_listed_and_dropped() {
    let store = farm();
    let mut session = Session::new(&store);
    rows_of(&mut session, "SELECT pg_create_logical_replication_slot('hatch', 'test_decoding')");
    rows_of(&mut session, "SELECT pg_create_physical_replication_slot('barn')");
    assert_eq!(state(&mut session, "SELECT pg_create_physical_replication_slot('barn')"), "42710");
    assert_eq!(state(&mut session, "SELECT pg_create_physical_replication_slot('Barn!')"), "42602");
    assert_eq!(state(&mut session, "SELECT pg_create_logical_replication_slot('x', 'wal2json')"), "58P01");
    assert_eq!(state(&mut session, "SELECT pg_copy_logical_replication_slot('barn', 'x')"), "0A000");
    run_captured(&store, 1, "INSERT INTO eggs VALUES (1, 'brown')");
    rows_of(&mut session, "SELECT pg_copy_logical_replication_slot('hatch', 'nest')");
    assert_eq!(
        rows_of(&mut session, "SELECT * FROM pg_replication_slot_advance('hatch', 'FFFFFFFF/0')"),
        ["hatch|0/10"]
    );
    assert_eq!(
        rows_of(
            &mut session,
            "SELECT slot_name, plugin, slot_type, confirmed_flush_lsn, active FROM pg_get_replication_slots() ORDER BY 1"
        ),
        [
            "barn|NULL|physical|NULL|f",
            "hatch|test_decoding|logical|0/10|f",
            "nest|test_decoding|logical|0/0|f",
        ]
    );
    rows_of(&mut session, "SELECT pg_drop_replication_slot('hatch')");
    assert_eq!(state(&mut session, "SELECT pg_drop_replication_slot('hatch')"), "42704");
}

#[test]
fn a_temporary_slot_ends_with_its_session() {
    let store = farm();
    let mut session = Session::new(&store);
    let mut owner = Session::new(&store);
    rows_of(&mut owner, "SELECT pg_create_logical_replication_slot('brief', 'test_decoding', true)");
    let names = "SELECT slot_name FROM pg_get_replication_slots()";
    assert_eq!(rows_of(&mut session, names), ["brief"]);
    drop(owner);
    assert!(rows_of(&mut session, names).is_empty());
}

#[test]
fn an_origins_progress_belongs_to_the_transaction_that_applied_it() {
    let store = farm();
    let mut session = Session::new(&store);
    assert_eq!(rows_of(&mut session, "SELECT pg_replication_origin_create('north')"), ["1"]);
    assert_eq!(state(&mut session, "SELECT pg_replication_origin_create('north')"), "23505");
    assert_eq!(state(&mut session, "SELECT pg_replication_origin_create('pg_x')"), "42939");
    rows_of(&mut session, "SELECT pg_replication_origin_session_setup('north')");
    let progress = "SELECT pg_replication_origin_progress('north', true)";
    for (end, reached) in [("ROLLBACK", "NULL"), ("COMMIT", "0/ABCD")] {
        session.execute("BEGIN", &mut |_| {}).unwrap();
        session.execute("INSERT INTO eggs VALUES (1, 'brown')", &mut |_| {}).unwrap();
        rows_of(&mut session, "SELECT pg_replication_origin_xact_setup('0/ABCD', now())");
        session.execute(end, &mut |_| {}).unwrap();
        assert_eq!(rows_of(&mut session, progress), [reached], "{end}");
    }
    rows_of(&mut session, "SELECT pg_replication_origin_session_reset()");
    assert_eq!(rows_of(&mut session, "SELECT pg_replication_origin_session_is_setup()"), ["f"]);
    rows_of(&mut session, "SELECT pg_replication_origin_drop('north')");
    assert_eq!(rows_of(&mut session, "SELECT pg_replication_origin_oid('north')"), ["NULL"]);
}

#[test]
fn a_series_takes_fractions_and_points_in_time() {
    let store = farm();
    let mut session = Session::new(&store);
    assert_eq!(rows_of(&mut session, "SELECT * FROM generate_series(1.0, 2.0, 0.5)"), ["1.0", "1.5", "2.0"]);
    assert_eq!(
        rows_of(
            &mut session,
            "SELECT * FROM generate_series(timestamp '2024-01-31', timestamp '2024-04-01', '1 month')"
        ),
        ["2024-01-31 00:00:00", "2024-02-29 00:00:00", "2024-03-29 00:00:00"]
    );
    assert_eq!(
        state(&mut session, "SELECT * FROM generate_series(timestamp '2024-01-31', timestamp '2024-04-01', '0')"),
        "22023"
    );
}
