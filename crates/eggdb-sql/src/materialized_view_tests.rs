use crate::memory_store::MemoryStore;
use crate::session::Session;
use crate::tests::render;

fn run(session: &mut Session<'_>, sql: &str) -> String {
    let mut out = Vec::new();
    session
        .execute(sql, &mut |result| out.push(render(&result)))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    out.join("\n")
}

#[test]
fn materialized_views_hold_results_until_refreshed() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE sales (region text, amount int)");
    run(
        &mut session,
        "INSERT INTO sales VALUES ('north', 10), ('north', 5), ('south', 7)",
    );
    run(
        &mut session,
        "CREATE MATERIALIZED VIEW totals AS SELECT region, sum(amount) AS total FROM sales GROUP BY region",
    );
    let before = run(
        &mut session,
        "SELECT region, total FROM totals ORDER BY region",
    );
    run(&mut session, "INSERT INTO sales VALUES ('south', 3)");
    assert_eq!(
        run(
            &mut session,
            "SELECT region, total FROM totals ORDER BY region"
        ),
        before
    );
    run(&mut session, "REFRESH MATERIALIZED VIEW totals");
    assert_eq!(
        run(
            &mut session,
            "SELECT total FROM totals WHERE region = 'south'"
        ),
        run(&mut session, "SELECT 10::bigint AS total")
    );
    run(
        &mut session,
        "CREATE MATERIALIZED VIEW IF NOT EXISTS totals AS SELECT 1",
    );
    assert!(
        session
            .execute("CREATE MATERIALIZED VIEW totals AS SELECT 1", &mut |_| {})
            .is_err()
    );
    run(
        &mut session,
        "CREATE MATERIALIZED VIEW empty_until_refreshed AS SELECT region FROM sales WITH NO DATA",
    );
    assert_eq!(state(&mut session, "SELECT count(*) FROM empty_until_refreshed"), "55000");
    run(&mut session, "REFRESH MATERIALIZED VIEW empty_until_refreshed");
    assert_eq!(
        run(&mut session, "SELECT count(*) FROM empty_until_refreshed"),
        run(&mut session, "SELECT count(*) FROM sales")
    );
    run(
        &mut session,
        "DROP MATERIALIZED VIEW totals, empty_until_refreshed",
    );
    assert!(
        session
            .execute("SELECT * FROM totals", &mut |_| {})
            .is_err()
    );
    assert!(
        session
            .execute("REFRESH MATERIALIZED VIEW totals", &mut |_| {})
            .is_err()
    );
    run(&mut session, "DROP MATERIALIZED VIEW IF EXISTS totals");
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match session.execute(sql, &mut |_| {}) {
        Ok(()) => panic!("{sql} was not refused"),
        Err(error) => error.state().code().to_owned(),
    }
}

#[test]
fn a_materialized_view_takes_column_names_and_keeps_them_across_a_refresh() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE sales (region text, amount int); INSERT INTO sales VALUES ('north', 10); \
         CREATE MATERIALIZED VIEW totals (area) AS SELECT region, sum(amount) AS total FROM sales GROUP BY region; \
         CREATE UNIQUE INDEX totals_area ON totals (area); \
         INSERT INTO sales VALUES ('south', 4); \
         REFRESH MATERIALIZED VIEW CONCURRENTLY totals",
    );
    assert_eq!(
        run(&mut session, "SELECT area, total FROM totals ORDER BY area"),
        run(&mut session, "VALUES ('north', 10::bigint), ('south', 4::bigint)")
            .replace("column1|column2", "area|total")
    );
    assert_eq!(state(&mut session, "INSERT INTO totals VALUES ('north', 1)"), "42809");
    assert_eq!(state(&mut session, "CREATE MATERIALIZED VIEW more (a, b) AS SELECT 1"), "42601");
    assert_eq!(state(&mut session, "REFRESH MATERIALIZED VIEW CONCURRENTLY totals WITH NO DATA"), "42601");
}

#[test]
fn a_renamed_materialized_view_still_refreshes() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE SCHEMA reports; CREATE SCHEMA archive_of; CREATE TABLE sales (amount int); \
         CREATE MATERIALIZED VIEW totals AS SELECT sum(amount) AS total FROM sales; \
         ALTER MATERIALIZED VIEW totals RENAME TO sums; \
         ALTER MATERIALIZED VIEW sums RENAME COLUMN total TO amount; \
         ALTER MATERIALIZED VIEW sums SET SCHEMA reports; \
         INSERT INTO sales VALUES (3), (4); \
         REFRESH MATERIALIZED VIEW reports.sums",
    );
    assert_eq!(
        run(&mut session, "SELECT amount FROM reports.sums"),
        run(&mut session, "SELECT 7::bigint AS amount")
    );
    run(&mut session, "ALTER SCHEMA reports RENAME TO yearly; INSERT INTO sales VALUES (1); REFRESH MATERIALIZED VIEW yearly.sums");
    assert_eq!(
        run(&mut session, "SELECT amount FROM yearly.sums"),
        run(&mut session, "SELECT 8::bigint AS amount")
    );
    assert_eq!(
        run(&mut session, "SELECT matviewname, ispopulated FROM pg_matviews WHERE schemaname = 'yearly'"),
        "matviewname|ispopulated\nsums|t\nSELECT 1"
    );
    assert_eq!(state(&mut session, "ALTER MATERIALIZED VIEW yearly.sums ADD COLUMN x int"), "42809");
    assert_eq!(state(&mut session, "ALTER TABLE yearly.sums ADD COLUMN x int"), "42809");
    assert_eq!(state(&mut session, "ALTER MATERIALIZED VIEW sales RENAME TO other"), "42809");
    assert_eq!(state(&mut session, "ALTER MATERIALIZED VIEW missing RENAME TO other"), "42P01");
    run(&mut session, "ALTER MATERIALIZED VIEW IF EXISTS missing RENAME TO other");
}

#[test]
fn an_incremental_view_is_not_renamed() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE sales (id int PRIMARY KEY, amount int)",
    );
    run(&mut session, "CREATE INCREMENTAL MATERIALIZED VIEW big AS SELECT id, amount FROM sales WHERE amount > 5");
    assert_eq!(state(&mut session, "ALTER MATERIALIZED VIEW big RENAME TO huge"), "0A000");
    run(&mut session, "INSERT INTO sales VALUES (1, 9)");
    assert_eq!(
        run(&mut session, "SELECT id, amount FROM big"),
        run(&mut session, "SELECT 1 AS id, 9 AS amount")
    );
}

#[test]
fn what_a_materialized_view_reads_is_protected() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE sales (region text, amount int, note text); \
         CREATE VIEW big_sales AS SELECT region, amount FROM sales WHERE amount > 1; \
         CREATE MATERIALIZED VIEW totals AS SELECT region, sum(amount) AS total FROM big_sales GROUP BY region; \
         CREATE MATERIALIZED VIEW regions AS SELECT region FROM totals; \
         CREATE MATERIALIZED VIEW direct AS SELECT amount FROM sales",
    );
    for refused in [
        "DROP TABLE totals",
        "DROP VIEW totals",
        "DROP TABLE IF EXISTS totals CASCADE",
    ] {
        assert_eq!(state(&mut session, refused), "42809", "{refused}");
    }
    for refused in [
        "DROP TABLE sales",
        "DROP VIEW big_sales",
        "DROP MATERIALIZED VIEW totals",
        "ALTER TABLE sales DROP COLUMN amount",
        "ALTER TABLE sales ALTER COLUMN amount TYPE text",
    ] {
        assert_eq!(state(&mut session, refused), "2BP01", "{refused}");
    }
    assert_eq!(state(&mut session, "ALTER TABLE sales RENAME TO sold"), "0A000");
    run(&mut session, "ALTER TABLE sales DROP COLUMN note; ALTER TABLE sales ADD COLUMN day date");
    run(&mut session, "REFRESH MATERIALIZED VIEW totals; REFRESH MATERIALIZED VIEW regions");
    run(&mut session, "DROP VIEW big_sales CASCADE");
    assert_eq!(state(&mut session, "SELECT * FROM regions"), "42P01");
    assert_eq!(
        run(&mut session, "SELECT matviewname FROM pg_matviews"),
        "matviewname\ndirect\nSELECT 1"
    );
    run(&mut session, "DROP TABLE sales CASCADE");
    assert_eq!(state(&mut session, "REFRESH MATERIALIZED VIEW direct"), "42809");
}

#[test]
fn materialized_views_that_read_each_other_are_dropped_together() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let made = "CREATE MATERIALIZED VIEW first AS SELECT 1 AS n; CREATE MATERIALIZED VIEW second AS SELECT n FROM first";
    run(&mut session, made);
    run(&mut session, "DROP MATERIALIZED VIEW first, second");
    run(&mut session, made);
    run(&mut session, "DROP MATERIALIZED VIEW first CASCADE");
    assert_eq!(state(&mut session, "DROP MATERIALIZED VIEW second"), "42P01");
}

#[test]
fn a_view_left_without_data_says_so_until_it_is_refreshed() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE MATERIALIZED VIEW later AS SELECT 1 AS n WITH NO DATA");
    let populated = "SELECT ispopulated FROM pg_matviews WHERE matviewname = 'later'";
    assert_eq!(run(&mut session, populated), "ispopulated\nf\nSELECT 1");
    run(&mut session, "ALTER MATERIALIZED VIEW later RENAME TO sooner; ALTER MATERIALIZED VIEW sooner RENAME TO later");
    assert_eq!(run(&mut session, populated), "ispopulated\nf\nSELECT 1");
    run(&mut session, "REFRESH MATERIALIZED VIEW later");
    assert_eq!(run(&mut session, populated), "ispopulated\nt\nSELECT 1");
}

#[test]
fn an_unfilled_view_can_be_named_but_not_read() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE sales (amount int); INSERT INTO sales VALUES (3); \
         CREATE MATERIALIZED VIEW later AS SELECT amount FROM sales WITH NO DATA; \
         CREATE VIEW over_later AS SELECT amount FROM later; \
         EXPLAIN SELECT amount FROM later",
    );
    for read in [
        "SELECT amount FROM later",
        "SELECT amount FROM over_later",
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM later)",
        "INSERT INTO sales SELECT amount FROM later",
        "CREATE MATERIALIZED VIEW copied AS SELECT amount FROM later",
        "EXPLAIN ANALYZE SELECT amount FROM later",
    ] {
        assert_eq!(state(&mut session, read), "55000", "{read}");
    }
    run(&mut session, "REFRESH MATERIALIZED VIEW later");
    assert_eq!(run(&mut session, "SELECT amount FROM over_later"), "amount\n3\nSELECT 1");
    run(&mut session, "REFRESH MATERIALIZED VIEW later WITH NO DATA");
    assert_eq!(state(&mut session, "SELECT amount FROM over_later"), "55000");
}

#[test]
fn only_a_refresh_changes_the_rows_of_a_materialized_view() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE sales (id int PRIMARY KEY, amount int); INSERT INTO sales VALUES (1, 3); \
         CREATE MATERIALIZED VIEW copied AS SELECT id, amount FROM sales; \
         CREATE INCREMENTAL MATERIALIZED VIEW kept AS SELECT id, amount FROM sales; \
         CREATE FUNCTION meddle() RETURNS int LANGUAGE plpgsql AS $$ BEGIN DELETE FROM copied; RETURN 1; END $$; \
         CREATE MATERIALIZED VIEW meddled AS SELECT meddle() AS n WITH NO DATA",
    );
    for view in ["copied", "kept"] {
        for change in [
            format!("INSERT INTO {view} VALUES (9, 9)"),
            format!("UPDATE {view} SET amount = 0"),
            format!("DELETE FROM {view}"),
            format!("TRUNCATE {view}"),
            format!("MERGE INTO {view} USING sales ON {view}.id = sales.id WHEN MATCHED THEN DELETE"),
        ] {
            assert_eq!(state(&mut session, &change), "42809", "{change}");
        }
    }
    assert_eq!(state(&mut session, "REFRESH MATERIALIZED VIEW meddled"), "42809");
    run(&mut session, "UPDATE sales SET amount = 5; INSERT INTO sales VALUES (2, 7)");
    assert_eq!(run(&mut session, "SELECT id, amount FROM copied"), "id|amount\n1|3\nSELECT 1");
    assert_eq!(
        run(&mut session, "SELECT id, amount FROM kept ORDER BY id"),
        "id|amount\n1|5\n2|7\nSELECT 2"
    );
}

#[test]
fn the_first_materialized_view_is_created_inside_a_transaction_block() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "BEGIN; CREATE TABLE dingalings (dingaling_id int PRIMARY KEY, data varchar(30)); \
         INSERT INTO dingalings VALUES (1, 'one'), (2, 'two'); \
         CREATE VIEW dingalings_plain AS SELECT * FROM dingalings",
    );
    run(
        &mut session,
        "CREATE MATERIALIZED VIEW dingalings_v AS SELECT * FROM dingalings",
    );
    run(
        &mut session,
        "CREATE INDEX mat_index ON dingalings_v (data)",
    );
    assert_eq!(
        run(&mut session, "SELECT count(*) FROM dingalings_v"),
        run(&mut session, "SELECT 2::bigint AS count")
    );
    run(&mut session, "COMMIT");
    assert_eq!(
        run(
            &mut session,
            "SELECT data FROM dingalings_v WHERE dingaling_id = 2"
        ),
        run(&mut session, "SELECT 'two'::varchar(30) AS data")
    );
}

#[test]
fn a_rolled_back_materialized_view_leaves_nothing_behind() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE sales (amount int); BEGIN; \
         CREATE MATERIALIZED VIEW totals AS SELECT sum(amount) AS total FROM sales; ROLLBACK",
    );
    assert!(
        session
            .execute("SELECT * FROM totals", &mut |_| {})
            .is_err()
    );
    run(
        &mut session,
        "CREATE MATERIALIZED VIEW totals AS SELECT sum(amount) AS total FROM sales",
    );
}

#[test]
fn materialized_views_live_in_the_schema_they_are_named_in() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE SCHEMA test_schema; \
         CREATE TABLE dingalings (data varchar(30)); \
         CREATE TABLE test_schema.dingalings (data varchar(30)); \
         INSERT INTO test_schema.dingalings VALUES ('in the schema')",
    );
    run(
        &mut session,
        "BEGIN; \
         CREATE MATERIALIZED VIEW dingalings_v AS SELECT * FROM dingalings; \
         CREATE INDEX mat_index ON dingalings_v (data); \
         CREATE MATERIALIZED VIEW test_schema.dingalings_v AS SELECT * FROM test_schema.dingalings; \
         CREATE INDEX mat_index ON test_schema.dingalings_v (data); \
         COMMIT",
    );
    assert_eq!(
        run(&mut session, "SELECT count(*) FROM dingalings_v"),
        run(&mut session, "SELECT 0::bigint AS count")
    );
    run(
        &mut session,
        "INSERT INTO test_schema.dingalings VALUES ('refreshed'); \
         REFRESH MATERIALIZED VIEW test_schema.dingalings_v",
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT count(*) FROM test_schema.dingalings_v"
        ),
        run(&mut session, "SELECT 2::bigint AS count")
    );
    run(
        &mut session,
        "DROP MATERIALIZED VIEW test_schema.dingalings_v",
    );
    assert!(
        session
            .execute("SELECT * FROM test_schema.dingalings_v", &mut |_| {})
            .is_err()
    );
    assert_eq!(
        run(&mut session, "SELECT count(*) FROM dingalings_v"),
        run(&mut session, "SELECT 0::bigint AS count")
    );
}

#[test]
fn a_schema_qualified_view_and_a_public_view_named_with_a_dot_are_kept_apart() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE SCHEMA reports; \
         CREATE TABLE sales (amount int); \
         INSERT INTO sales VALUES (1), (2)",
    );
    run(
        &mut session,
        "CREATE MATERIALIZED VIEW reports.daily AS SELECT count(*) AS total FROM sales WHERE amount >= 4; \
         CREATE MATERIALIZED VIEW \"reports.daily\" AS SELECT count(*) AS total FROM sales",
    );
    run(
        &mut session,
        "INSERT INTO sales VALUES (4); \
         REFRESH MATERIALIZED VIEW reports.daily",
    );
    assert_eq!(
        run(&mut session, "SELECT total FROM reports.daily"),
        run(&mut session, "SELECT 1::bigint AS total")
    );
    assert_eq!(
        run(&mut session, "SELECT total FROM \"reports.daily\""),
        run(&mut session, "SELECT 2::bigint AS total")
    );
    run(&mut session, "REFRESH MATERIALIZED VIEW \"reports.daily\"");
    assert_eq!(
        run(&mut session, "SELECT total FROM \"reports.daily\""),
        run(&mut session, "SELECT 3::bigint AS total")
    );
    run(&mut session, "DROP MATERIALIZED VIEW reports.daily");
    assert_eq!(
        run(&mut session, "SELECT total FROM \"reports.daily\""),
        run(&mut session, "SELECT 3::bigint AS total")
    );
    run(&mut session, "REFRESH MATERIALIZED VIEW \"reports.daily\"");
}
