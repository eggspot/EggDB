use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Session, SqlError};

const DISTANCE_CLASS: [&str; 12] = [
    "CREATE FUNCTION distance_cmp(int, int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT CASE WHEN abs($1) < abs($2) THEN -1 WHEN abs($1) > abs($2) THEN 1 ELSE 0 END'",
    "CREATE FUNCTION nearer(int, int) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT abs($1) < abs($2)'",
    "CREATE FUNCTION not_farther(int, int) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT abs($1) <= abs($2)'",
    "CREATE FUNCTION as_far(int, int) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT abs($1) = abs($2)'",
    "CREATE FUNCTION not_nearer(int, int) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT abs($1) >= abs($2)'",
    "CREATE FUNCTION farther(int, int) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT abs($1) > abs($2)'",
    "CREATE OPERATOR |<| (FUNCTION = nearer, LEFTARG = int, RIGHTARG = int)",
    "CREATE OPERATOR |<=| (FUNCTION = not_farther, LEFTARG = int, RIGHTARG = int)",
    "CREATE OPERATOR |=| (FUNCTION = as_far, LEFTARG = int, RIGHTARG = int)",
    "CREATE OPERATOR |>=| (FUNCTION = not_nearer, LEFTARG = int, RIGHTARG = int)",
    "CREATE OPERATOR |>| (FUNCTION = public.farther, LEFTARG = int, RIGHTARG = int)",
    "CREATE OPERATOR CLASS distance_ops FOR TYPE int USING btree AS OPERATOR 1 |<|, OPERATOR 2 |<=|, OPERATOR 3 |=|, \
     OPERATOR 4 |>=|, OPERATOR 5 |>| (int, int), FUNCTION 1 (int, int) distance_cmp(int, int)",
];

fn run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs.pop().unwrap_or_default())
}

fn answer(session: &mut Session<'_>, sql: &str) -> String {
    run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

fn with_distances(session: &mut Session<'_>) {
    for statement in DISTANCE_CLASS {
        answer(session, statement);
    }
    answer(session, "CREATE TABLE points (id int PRIMARY KEY, x int)");
    answer(session, "INSERT INTO points VALUES (1, 5), (2, -3), (3, 1), (4, -8), (5, NULL), (6, 4)");
}

fn ids(session: &mut Session<'_>, rest: &str) -> String {
    answer(session, &format!("SELECT coalesce(string_agg(id::text, ','), '') AS ids FROM (SELECT id FROM points {rest}) AS found"))
        .lines()
        .nth(1)
        .unwrap_or_default()
        .to_owned()
}

fn check_sound(session: &mut Session<'_>) {
    answer(session, "CREATE EXTENSION IF NOT EXISTS amcheck");
    answer(session, "SELECT bt_index_check('points_by_distance'::regclass)");
}

#[test]
fn an_index_in_the_order_of_a_users_function_answers_the_operators_of_its_class() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_distances(&mut session);
    let conditions = [
        ("x |<| 4", "2,3"),
        ("x |<=| -4", "2,3,6"),
        ("x |=| 3", "2"),
        ("x |=| 7", ""),
        ("x |>=| 5", "1,4"),
        ("x |>| 5", "4"),
        ("3 |<| x", "1,4,6"),
        ("2 |<| x AND x |<| -6", "1,2,6"),
        ("x |>| 100", ""),
        ("x |<| 0", ""),
    ];
    for (condition, expected) in conditions {
        assert_eq!(ids(&mut session, &format!("WHERE {condition} ORDER BY id")), expected, "{condition} without an index");
    }
    answer(&mut session, "CREATE INDEX points_by_distance ON points (x distance_ops)");
    let plan = answer(&mut session, "EXPLAIN SELECT id FROM points WHERE x |<| 4");
    assert!(plan.contains("points_by_distance"), "{plan}");
    for (condition, expected) in conditions {
        assert_eq!(ids(&mut session, &format!("WHERE {condition} ORDER BY id")), expected, "{condition} with an index");
    }
    assert_eq!(ids(&mut session, "WHERE x < 0 ORDER BY id"), "2,4");
    assert_eq!(ids(&mut session, "WHERE x = 5"), "1");
    check_sound(&mut session);

    answer(&mut session, "UPDATE points SET x = -2 WHERE id = 1");
    answer(&mut session, "DELETE FROM points WHERE x |=| 8");
    answer(&mut session, "INSERT INTO points VALUES (7, 2), (8, 6)");
    assert_eq!(ids(&mut session, "WHERE x |=| 2 ORDER BY id"), "1,7");
    assert_eq!(ids(&mut session, "WHERE x |>| 2 ORDER BY id"), "2,6,8");
    check_sound(&mut session);
    answer(&mut session, "REINDEX INDEX points_by_distance");
    assert_eq!(ids(&mut session, "WHERE x |>| 2 ORDER BY id"), "2,6,8");
    check_sound(&mut session);
    assert_eq!(
        answer(&mut session, "SELECT pg_get_indexdef('points_by_distance'::regclass) AS d"),
        "d\nCREATE INDEX points_by_distance ON public.points USING btree (x distance_ops)\nSELECT 1"
    );
}

#[test]
fn a_unique_index_takes_its_equality_from_the_class() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_distances(&mut session);
    answer(&mut session, "CREATE UNIQUE INDEX points_by_distance ON points (x distance_ops)");
    assert_eq!(state(&mut session, "INSERT INTO points VALUES (9, -5)"), "23505");
    assert_eq!(state(&mut session, "UPDATE points SET x = 3 WHERE id = 1"), "23505");
    answer(&mut session, "INSERT INTO points VALUES (9, NULL), (10, 7)");
    answer(&mut session, "UPDATE points SET x = -5 WHERE id = 1");
    answer(&mut session, "INSERT INTO points VALUES (11, -7) ON CONFLICT DO NOTHING");
    assert_eq!(ids(&mut session, "WHERE x |=| 7"), "10");
    check_sound(&mut session);
    answer(&mut session, "DROP INDEX points_by_distance");
    answer(&mut session, "INSERT INTO points VALUES (12, -7)");
    assert_eq!(state(&mut session, "CREATE UNIQUE INDEX points_by_distance ON points (x distance_ops)"), "23505");
}

#[test]
fn order_by_using_sorts_by_the_class_of_the_operator() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_distances(&mut session);
    for (order, expected) in [
        ("x USING |<|", "3,2,6,1,4,5"),
        ("x USING |>|", "5,4,1,6,2,3"),
        ("x USING |<| NULLS FIRST", "5,3,2,6,1,4"),
        ("x USING |>| NULLS LAST", "4,1,6,2,3,5"),
        ("x USING <", "4,2,3,6,1,5"),
        ("x USING > NULLS LAST", "1,6,3,2,4,5"),
    ] {
        assert_eq!(ids(&mut session, &format!("ORDER BY {order}")), expected, "{order}");
    }
    assert_eq!(
        answer(&mut session, "SELECT x AS far FROM points WHERE x IS NOT NULL ORDER BY far USING |>| LIMIT 2"),
        "far\n-8\n5\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT id, x FROM points WHERE x IS NOT NULL ORDER BY 2 USING |<| LIMIT 2"),
        "id|x\n3|1\n2|-3\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT string_agg(x::text, ',' ORDER BY x USING |<|) AS s FROM points"),
        "s\n1,-3,4,5,-8\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT x FROM points ORDER BY x USING |=|"), "42809");
    assert_eq!(state(&mut session, "SELECT x FROM points ORDER BY x USING ="), "42809");
    assert_eq!(state(&mut session, "SELECT x FROM points ORDER BY x USING |<<<|"), "42883");
    assert_eq!(state(&mut session, "SELECT x FROM points ORDER BY 2 USING |<|"), "42P10");
}

#[test]
fn a_default_class_makes_a_type_without_an_order_indexable() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TYPE version AS (major int, minor int)");
    answer(&mut session, "CREATE TABLE releases (id int PRIMARY KEY, v version)");
    assert_eq!(state(&mut session, "CREATE INDEX releases_v ON releases (v)"), "0A000");
    answer(
        &mut session,
        "CREATE FUNCTION version_cmp(version, version) RETURNS int LANGUAGE sql IMMUTABLE AS \
         'SELECT CASE WHEN ($1).major <> ($2).major THEN sign(($1).major - ($2).major)::int ELSE sign(($1).minor - ($2).minor)::int END'",
    );
    answer(&mut session, "CREATE OPERATOR CLASS version_ops DEFAULT FOR TYPE version USING btree AS FUNCTION 1 version_cmp(version, version)");
    answer(&mut session, "INSERT INTO releases VALUES (1, ROW(1, 2)), (2, ROW(1, 10))");
    answer(&mut session, "CREATE UNIQUE INDEX releases_v ON releases (v)");
    assert_eq!(state(&mut session, "INSERT INTO releases VALUES (3, ROW(1, 10))"), "23505");
    answer(&mut session, "INSERT INTO releases VALUES (3, ROW(0, 9))");
    assert_eq!(
        answer(&mut session, "SELECT pg_get_indexdef('releases_v'::regclass) AS d"),
        "d\nCREATE UNIQUE INDEX releases_v ON public.releases USING btree (v)\nSELECT 1"
    );
    assert_eq!(
        state(
            &mut session,
            "CREATE OPERATOR CLASS version_too DEFAULT FOR TYPE version USING btree AS FUNCTION 1 version_cmp(version, version)"
        ),
        "42710"
    );
}

#[test]
fn a_class_is_checked_when_it_is_made_and_kept_while_it_is_used() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_distances(&mut session);
    let class = |rest: &str| format!("CREATE OPERATOR CLASS other_ops {rest}");
    for (rest, expected) in [
        ("FOR TYPE int USING btree AS OPERATOR 1 |<<<|, FUNCTION 1 distance_cmp(int, int)", "42883"),
        ("FOR TYPE int USING btree AS OPERATOR 6 |<|, FUNCTION 1 distance_cmp(int, int)", "42P17"),
        ("FOR TYPE int USING btree AS OPERATOR 1 |<|, FUNCTION 1 nowhere(int, int)", "42883"),
        ("FOR TYPE int USING btree AS OPERATOR 1 |<|, FUNCTION 1 nearer(int, int)", "42P17"),
        ("DEFAULT FOR TYPE int USING btree AS OPERATOR 1 |<|, FUNCTION 1 distance_cmp(int, int)", "42710"),
    ] {
        assert_eq!(state(&mut session, &class(rest)), expected, "{rest}");
    }
    answer(&mut session, &class("FOR TYPE int USING btree AS OPERATOR 1 <, OPERATOR 3 =, FUNCTION 1 btint4cmp(int, int)"));
    answer(&mut session, "CREATE INDEX points_plain ON points (x other_ops)");
    assert_eq!(state(&mut session, "CREATE INDEX lost ON points (x nowhere)"), "42704");
    answer(&mut session, "CREATE TABLE words (w text)");
    assert_eq!(state(&mut session, "CREATE INDEX lost ON words (w distance_ops)"), "42804");

    answer(&mut session, "CREATE INDEX points_by_distance ON points (x distance_ops)");
    assert_eq!(state(&mut session, "DROP OPERATOR |<| (int, int)"), "2BP01");
    assert_eq!(state(&mut session, "DROP FUNCTION distance_cmp(int, int)"), "2BP01");
    assert_eq!(state(&mut session, "DROP OPERATOR CLASS distance_ops USING btree"), "2BP01");
    assert_eq!(state(&mut session, "ALTER TABLE points ALTER COLUMN x TYPE text"), "42804");
    answer(&mut session, "ALTER FUNCTION distance_cmp(int, int) RENAME TO how_far");
    answer(&mut session, "INSERT INTO points VALUES (20, -20)");
    assert_eq!(ids(&mut session, "WHERE x |>| 10"), "20");
    check_sound(&mut session);
    answer(&mut session, "DROP FUNCTION how_far(int, int) CASCADE");
    assert_eq!(
        answer(&mut session, "SELECT count(*) AS n FROM pg_indexes WHERE indexname = 'points_by_distance'"),
        "n\n0\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT count(*) AS n FROM pg_opclass WHERE opcname = 'distance_ops'"),
        "n\n0\nSELECT 1"
    );
}

#[test]
fn a_comparison_that_answers_null_refuses_the_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE FUNCTION no_answer(int, int) RETURNS int LANGUAGE sql AS 'SELECT NULL::int'");
    answer(&mut session, "CREATE OPERATOR CLASS lost_ops FOR TYPE int USING btree AS FUNCTION 1 no_answer(int, int)");
    answer(&mut session, "CREATE TABLE t (a int)");
    answer(&mut session, "CREATE INDEX t_a ON t (a lost_ops)");
    answer(&mut session, "INSERT INTO t VALUES (1)");
    assert_eq!(state(&mut session, "INSERT INTO t VALUES (2)"), "22004");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM t"), "n\n1\nSELECT 1");
}
