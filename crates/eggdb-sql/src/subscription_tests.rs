use crate::Session;
use crate::memory_store::MemoryStore;
use crate::server_view_tests::{one, rows, run, state};

const PUBLISHER: &str = "host=db.example.com dbname=shop user=reader";

fn subscribed(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    run(
        &mut session,
        &[
            "CREATE TABLE orders (id integer PRIMARY KEY)",
            &format!(
                "CREATE SUBSCRIPTION feed CONNECTION '{PUBLISHER}' PUBLICATION sales, stock WITH (connect = false, origin = none)"
            ),
        ],
    );
    session
}

#[test]
fn a_subscription_is_stored_shown_changed_and_dropped() {
    let store = MemoryStore::default();
    let mut session = subscribed(&store);
    assert_eq!(
        rows(
            &mut session,
            "SELECT subname, subenabled, substream, subslotname, subpublications, suborigin, subconninfo FROM pg_subscription",
        ),
        [format!("feed|f|p|feed|{{sales,stock}}|none|{PUBLISHER}")]
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT count(*) FROM pg_replication_origin o, pg_subscription s WHERE o.roname = 'pg_' || s.oid",
        ),
        "1"
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT subname, pid IS NULL FROM pg_stat_subscription"
        ),
        ["feed|t"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT subname, apply_error_count FROM pg_stat_subscription_stats"
        ),
        ["feed|0"]
    );
    run(
        &mut session,
        &[
            "ALTER SUBSCRIPTION feed ENABLE",
            "ALTER SUBSCRIPTION feed SET (slot_name = 'other', disable_on_error, streaming = off)",
            "ALTER SUBSCRIPTION feed SKIP (lsn = '0/1F')",
            "ALTER SUBSCRIPTION feed ADD PUBLICATION returns WITH (refresh = false)",
            "ALTER SUBSCRIPTION feed DROP PUBLICATION sales WITH (refresh = false)",
            "ALTER SUBSCRIPTION feed RENAME TO shop_feed",
        ],
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT subname, subenabled, subdisableonerr, substream, subslotname, subpublications, subskiplsn FROM pg_subscription",
        ),
        ["shop_feed|t|t|f|other|{stock,returns}|0/1F"]
    );
    let enabled = session.enabled_subscriptions().unwrap();
    assert_eq!(enabled.len(), 1);
    assert_eq!(
        enabled[0].source,
        "postgresql://reader@db.example.com:5432/shop"
    );
    assert_eq!(
        (enabled[0].slot.as_str(), enabled[0].skipped),
        ("other", 0x1F)
    );
    session.clear_skipped_transaction("shop_feed").unwrap();
    session.disable_subscription("shop_feed").unwrap();
    run(
        &mut session,
        &[
            "ALTER SUBSCRIPTION shop_feed SET (slot_name = NONE)",
            "DROP SUBSCRIPTION shop_feed",
            "DROP SUBSCRIPTION IF EXISTS shop_feed",
        ],
    );
    assert_eq!(
        one(&mut session, "SELECT count(*) FROM pg_subscription"),
        "0"
    );
    assert_eq!(
        one(&mut session, "SELECT count(*) FROM pg_replication_origin"),
        "0"
    );
}

#[test]
fn subscription_statements_refuse_what_postgresql_refuses() {
    let store = MemoryStore::default();
    let mut session = subscribed(&store);
    for (sql, expected) in [
        (
            "CREATE SUBSCRIPTION feed CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)",
            "42710",
        ),
        (
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p, p",
            "42710",
        ),
        (
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false, enabled)",
            "42601",
        ),
        (
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p WITH (slot_name = NONE)",
            "42601",
        ),
        (
            "CREATE SUBSCRIPTION s CONNECTION 'dbname=x' PUBLICATION p WITH (nonsense = 1)",
            "42601",
        ),
        (
            "CREATE SUBSCRIPTION s CONNECTION 'nonsense=1' PUBLICATION p WITH (connect = false)",
            "22023",
        ),
        ("ALTER SUBSCRIPTION missing ENABLE", "42704"),
        (
            "ALTER SUBSCRIPTION feed ADD PUBLICATION sales WITH (refresh = false)",
            "42710",
        ),
        (
            "ALTER SUBSCRIPTION feed DROP PUBLICATION sales, stock WITH (refresh = false)",
            "22023",
        ),
        (
            "ALTER SUBSCRIPTION feed SET (origin = 'elsewhere')",
            "22023",
        ),
        ("ALTER SUBSCRIPTION feed SKIP (lsn = 'x')", "22023"),
        ("ALTER SUBSCRIPTION feed REFRESH PUBLICATION", "55000"),
        ("DROP SUBSCRIPTION missing", "42704"),
    ] {
        assert_eq!(state(&mut session, sql), expected, "{sql}");
    }
    run(&mut session, &["CREATE USER ada LOGIN"]);
    let mut ada = Session::new(&store);
    ada.identify_role("ada", "eggdb").unwrap();
    assert_eq!(state(&mut ada, "ALTER SUBSCRIPTION feed ENABLE"), "42501");
    assert_eq!(
        one(&mut ada, "SELECT subconninfo IS NULL FROM pg_subscription"),
        "t"
    );
}

#[test]
fn a_dump_writes_a_subscription_that_does_not_connect_when_restored() {
    let store = MemoryStore::default();
    let mut session = subscribed(&store);
    let mut script = Vec::new();
    crate::dump::dump_sql(&mut session, crate::Dialect::PostgreSql, &mut script).unwrap();
    let script = String::from_utf8_lossy(&script).into_owned();
    assert!(
        script.contains("CREATE SUBSCRIPTION feed CONNECTION 'host=db.example.com dbname=shop user=reader' PUBLICATION sales, stock WITH (connect = false, slot_name = 'feed'"),
        "{script}"
    );
    let restored = MemoryStore::default();
    let mut target = Session::new(&restored);
    let outcome = crate::restore::restore_dump(
        &mut target,
        &mut script.as_bytes(),
        crate::restore::RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    let shown = "SELECT subname, subenabled, subslotname, subpublications, suborigin, subconninfo FROM pg_subscription";
    assert_eq!(rows(&mut target, shown), rows(&mut session, shown));
}
