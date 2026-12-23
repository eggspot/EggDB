use super::*;
use crate::Session;
use crate::memory_store::MemoryStore;

fn answer(session: &mut Session<'_>, sql: &str) -> String {
    let mut shown = String::new();
    session
        .execute(sql, &mut |result| {
            if let Some(value) = result.rows.first().and_then(|row| row.first()) {
                shown = value.to_text().unwrap_or_else(|| "NULL".to_owned());
            }
        })
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    shown
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    session.execute(sql, &mut |_| {}).expect_err(sql).state().code().to_owned()
}

#[test]
fn snapshots_read_as_postgresql_reads_them() {
    let snapshot = Snapshot::parse("10:20:10,14,15", u64::MAX).unwrap();
    assert_eq!(snapshot.text(), "10:20:10,14,15");
    assert!(snapshot.sees(9) && snapshot.sees(11) && !snapshot.sees(14) && !snapshot.sees(20));
    assert_eq!(Snapshot::parse("12:16:14,14", u64::MAX).unwrap().text(), "12:16:14");
    for wrong in ["31:12:", "0:1:", "12:13:0", "12:16:14,13", "1:2", "a:2:", "12:16:16"] {
        assert!(Snapshot::parse(wrong, u64::MAX).is_none(), "{wrong}");
    }
}

#[test]
fn a_transaction_keeps_one_id_and_its_end_is_remembered() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    session.execute("BEGIN", &mut |_| {}).unwrap();
    assert_eq!(answer(&mut session, "SELECT pg_current_xact_id_if_assigned()"), "NULL");
    let first = answer(&mut session, "SELECT pg_current_xact_id()");
    assert_eq!(answer(&mut session, "SELECT txid_current()"), first);
    assert_eq!(answer(&mut session, &format!("SELECT pg_xact_status('{first}')")), "in progress");
    session.execute("COMMIT", &mut |_| {}).unwrap();
    assert_eq!(answer(&mut session, &format!("SELECT pg_xact_status('{first}')")), "committed");
    session.execute("BEGIN", &mut |_| {}).unwrap();
    let second = answer(&mut session, "SELECT pg_current_xact_id()");
    session.execute("ROLLBACK", &mut |_| {}).unwrap();
    assert_eq!(answer(&mut session, &format!("SELECT txid_status({second})")), "aborted");
    assert_eq!(answer(&mut session, &format!("SELECT '{second}'::xid8 > '{first}'::xid8")), "t");
    assert_eq!(answer(&mut session, "SELECT pg_xact_status('5'::xid8)"), "NULL");
    assert_eq!(state(&mut session, "SELECT pg_xact_status('18446744073709551615'::xid8)"), "22023");
}

#[test]
fn a_reader_does_not_see_the_writer_that_has_not_committed() {
    let store = MemoryStore::default();
    let mut writer = Session::new(&store);
    let mut reader = Session::new(&store);
    writer.execute("BEGIN READ ONLY", &mut |_| {}).unwrap();
    let running = answer(&mut writer, "SELECT pg_current_xact_id()");
    assert_eq!(answer(&mut reader, "SELECT pg_snapshot_xmin(pg_current_snapshot())"), running);
    assert_eq!(answer(&mut reader, &format!("SELECT pg_visible_in_snapshot('{running}', pg_current_snapshot())")), "f");
    reader.execute("BEGIN READ ONLY", &mut |_| {}).unwrap();
    writer.execute("COMMIT", &mut |_| {}).unwrap();
    assert_eq!(answer(&mut reader, &format!("SELECT pg_visible_in_snapshot('{running}', pg_current_snapshot())")), "f");
    reader.execute("COMMIT", &mut |_| {}).unwrap();
    assert_eq!(answer(&mut reader, &format!("SELECT pg_visible_in_snapshot('{running}', pg_current_snapshot())")), "t");
}

#[test]
fn the_types_compare_as_numbers_and_refuse_what_they_cannot_hold() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(answer(&mut session, "SELECT '9'::xid8 < '10'::xid8"), "t");
    assert_eq!(answer(&mut session, "SELECT '0x1F'::xid8"), "31");
    assert_eq!(answer(&mut session, "SELECT '4294967303'::xid8::xid"), "7");
    assert_eq!(state(&mut session, "SELECT 'x'::xid8"), "22P02");
    assert_eq!(answer(&mut session, "SELECT 'a/9'::pg_lsn < 'a/10'::pg_lsn"), "t");
    assert_eq!(answer(&mut session, "SELECT '0/16'::pg_lsn - '0/10'::pg_lsn"), "6");
    assert_eq!(answer(&mut session, "SELECT '0/10'::pg_lsn + 16"), "0/20");
    assert_eq!(answer(&mut session, "SELECT '1/0'::pg_lsn - 1"), "0/FFFFFFFF");
    assert_eq!(state(&mut session, "SELECT '0/0'::pg_lsn - 1"), "22003");
    session.execute("CREATE TABLE positions (at pg_lsn PRIMARY KEY)", &mut |_| {}).unwrap();
    session.execute("INSERT INTO positions VALUES ('0/9'), ('0/10'), ('1/0')", &mut |_| {}).unwrap();
    assert_eq!(answer(&mut session, "SELECT string_agg(at::text, ' ' ORDER BY at) FROM positions WHERE at >= '0/10'"), "0/10 1/0");
    assert_eq!(answer(&mut session, "SELECT pg_typeof(at) FROM positions LIMIT 1"), "pg_lsn");
}

#[test]
fn commit_times_need_the_setting_that_keeps_them() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(state(&mut session, "SELECT pg_xact_commit_timestamp(pg_current_xact_id()::xid)"), "55000");
    assert_eq!(answer(&mut session, "SELECT age('3'::xid) > 0 OR age('3'::xid) <= 0"), "t");
    assert_eq!(answer(&mut session, "SELECT mxid_age('1'::xid)"), "0");
}
