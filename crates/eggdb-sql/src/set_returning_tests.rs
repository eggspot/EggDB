use crate::memory::{WORK_MEMORY_LIMIT, WorkMemory, share_statement_memory};
use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::types::SqlType;
use crate::{ArrayElement, Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs.pop().unwrap_or_default())
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

#[test]
fn rows_a_function_generates_count_against_the_statements_memory() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let _shared = share_statement_memory();
    let mut held = WorkMemory::new();
    held.charge(WORK_MEMORY_LIMIT - 100_000).unwrap();
    for sql in [
        "SELECT count(*) FROM generate_series(1, 1000000000000)",
        "SELECT count(*) FROM (SELECT generate_series(1, 1000000000000)) g",
        "SELECT count(*) FROM unnest(ARRAY(SELECT * FROM generate_series(1, 100000)))",
    ] {
        assert_eq!(state(&mut session, sql), "53200", "{sql}");
    }
}

#[test]
fn a_function_in_from_stops_at_a_plain_outer_limit_instead_of_building_every_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let _shared = share_statement_memory();
    let mut held = WorkMemory::new();
    held.charge(WORK_MEMORY_LIMIT - 100_000).unwrap();
    let started = eggdb_platform_core::time::Instant::now();
    for (sql, expected) in [
        (
            "SELECT * FROM generate_series(1, 1000000000000) LIMIT 3",
            "generate_series\n1\n2\n3\nSELECT 3",
        ),
        (
            "SELECT g * 2 AS d FROM generate_series(1, 1000000000000) g LIMIT 2 OFFSET 5",
            "d\n12\n14\nSELECT 2",
        ),
        (
            "SELECT * FROM generate_series(1, 1000000000000) WITH ORDINALITY AS g(n, i) LIMIT 1",
            "n|i\n1|1\nSELECT 1",
        ),
    ] {
        assert_eq!(run(&mut session, sql).unwrap(), expected, "{sql}");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    for sql in [
        "SELECT * FROM generate_series(1, 1000000000000) g ORDER BY g LIMIT 3",
        "SELECT * FROM generate_series(1, 1000000000000) g WHERE g > 5 LIMIT 3",
        "SELECT count(*) FROM generate_series(1, 1000000000000) LIMIT 1",
    ] {
        assert_eq!(state(&mut session, sql), "53200", "{sql}");
    }
}

#[test]
fn a_limit_over_a_function_that_needs_every_row_still_sees_every_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for (sql, expected) in [
        (
            "SELECT * FROM generate_series(1, 10) g ORDER BY g DESC LIMIT 2",
            "g\n10\n9\nSELECT 2",
        ),
        (
            "SELECT g FROM generate_series(1, 10) g WHERE g > 7 LIMIT 2",
            "g\n8\n9\nSELECT 2",
        ),
        (
            "SELECT count(*) FROM generate_series(1, 10) LIMIT 1",
            "count\n10\nSELECT 1",
        ),
        (
            "SELECT count(*) FROM (SELECT DISTINCT g / 3 AS r FROM generate_series(1, 9) g LIMIT 4) d",
            "count\n4\nSELECT 1",
        ),
        (
            "SELECT * FROM unnest(ARRAY[1, 2, 3]) LIMIT 5",
            "unnest\n1\n2\n3\nSELECT 3",
        ),
    ] {
        assert_eq!(run(&mut session, sql).unwrap(), expected, "{sql}");
    }
}

#[test]
fn sets_are_refused_where_postgresql_refuses_them() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE t (n integer PRIMARY KEY)").unwrap();
    run(&mut session, "INSERT INTO t VALUES (1), (2)").unwrap();
    for sql in [
        "SELECT CASE WHEN n > 0 THEN generate_series(1, 2) END FROM t",
        "SELECT coalesce(generate_series(1, 2), 0)",
        "SELECT sum(generate_series(1, 2))",
        "SELECT n FROM t WHERE generate_series(1, 2) = n",
        "SELECT n FROM t GROUP BY n HAVING generate_series(1, 2) = 1",
        "SELECT n FROM t LIMIT generate_series(1, 2)",
        "SELECT * FROM t a JOIN t b ON generate_series(1, 2) = 1",
        "SELECT * FROM generate_series(1, unnest(ARRAY[3]))",
        "UPDATE t SET n = generate_series(1, 2)",
    ] {
        assert_eq!(state(&mut session, sql), "0A000", "{sql}");
    }
    assert_eq!(
        run(
            &mut session,
            "SELECT (SELECT generate_series(1, t.n)) AS g FROM t WHERE n = 1"
        )
        .unwrap(),
        "g\n1\nSELECT 1"
    );
    assert_eq!(
        state(
            &mut session,
            "SELECT (SELECT generate_series(1, t.n)) FROM t"
        ),
        "21000"
    );
    assert_eq!(
        state(&mut session, "SELECT * FROM t, generate_series(1, nosuch)"),
        "42703"
    );
    assert_eq!(
        state(&mut session, "SELECT * FROM t, (VALUES (t.n)) v"),
        "42P01"
    );
    assert_eq!(state(&mut session, "SELECT * FROM unnest('{1}')"), "42725");
    assert_eq!(state(&mut session, "SELECT * FROM unnest(1)"), "42883");
}

#[test]
fn values_and_functions_in_from_are_described_without_running() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let description = session
        .describe(
            "SELECT * FROM generate_series(1, 1000000000000) WITH ORDINALITY AS g(n, i), (VALUES (1, 'a')) v",
            &[],
        )
        .unwrap();
    let columns: Vec<(String, Option<SqlType>)> = description
        .columns
        .unwrap_or_default()
        .into_iter()
        .map(|column| (column.name, column.sql_type))
        .collect();
    assert_eq!(
        columns,
        [
            ("n".to_owned(), Some(SqlType::BigInt)),
            ("i".to_owned(), Some(SqlType::BigInt)),
            ("column1".to_owned(), Some(SqlType::Integer)),
            ("column2".to_owned(), Some(SqlType::Text)),
        ]
    );
    let description = session
        .describe("SELECT ARRAY[1, 2] AS a, unnest(ARRAY['x']) AS u", &[])
        .unwrap();
    let types: Vec<Option<SqlType>> = description
        .columns
        .unwrap_or_default()
        .into_iter()
        .map(|column| column.sql_type)
        .collect();
    assert_eq!(
        types,
        [
            Some(SqlType::Array(ArrayElement::Integer)),
            Some(SqlType::Text)
        ]
    );
}

#[test]
fn a_correlated_function_in_from_runs_for_each_outer_value() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE t (id integer PRIMARY KEY, n integer)",
    )
    .unwrap();
    let rows: Vec<String> = (1..=300).map(|id| format!("({id}, {})", id % 3)).collect();
    run(
        &mut session,
        &format!("INSERT INTO t VALUES {}", rows.join(", ")),
    )
    .unwrap();
    assert_eq!(
        run(
            &mut session,
            "SELECT sum(s) FROM (SELECT (SELECT sum(g) FROM generate_series(1, t.n) g) AS s FROM t) x"
        )
        .unwrap(),
        "sum\n400\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT count(*) FROM t WHERE EXISTS (SELECT 1 FROM unnest(ARRAY[t.n]) u WHERE u = 2)"
        )
        .unwrap(),
        "count\n100\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT count(*) FROM t WHERE n = ANY (ARRAY(SELECT u FROM unnest(ARRAY[t.id % 5, 2]) u))"
        )
        .unwrap(),
        "count\n140\nSELECT 1"
    );
}

#[test]
fn generated_rows_feed_aggregates_and_regular_expressions() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        run(
            &mut session,
            "SELECT count(*), max(g::bigint * g) FROM generate_series(1, 1000) g"
        )
        .unwrap(),
        "count|max\n1000|1000000\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT count(*) FROM generate_series(1, 1000) g WHERE g::text ~ '^1[0-9]*0$'"
        )
        .unwrap(),
        "count\n12\nSELECT 1"
    );
}

#[test]
fn a_function_names_an_earlier_sibling_and_an_outer_query_but_no_later_sibling() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE t1 (x integer PRIMARY KEY)").unwrap();
    run(&mut session, "CREATE TABLE t2 (y integer PRIMARY KEY)").unwrap();
    run(&mut session, "INSERT INTO t1 VALUES (1)").unwrap();
    run(&mut session, "INSERT INTO t2 VALUES (2), (3)").unwrap();
    for sql in [
        "SELECT t2.y, (SELECT count(*) FROM t2, generate_series(t1.x, t2.y) g) FROM t1, t2 ORDER BY 1",
        "SELECT t2.y, (SELECT count(*) FROM t2, generate_series(t1.x, y) g) FROM t1, t2 ORDER BY 1",
    ] {
        assert_eq!(
            run(&mut session, sql).unwrap(),
            "y|count\n2|5\n3|5\nSELECT 2",
            "{sql}"
        );
    }
    assert_eq!(
        state(
            &mut session,
            "SELECT * FROM generate_series(1, g.g) h, generate_series(1, 2) g"
        ),
        "0A000"
    );
}

#[test]
fn a_values_list_in_from_names_the_outer_query_and_never_its_siblings() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE t1 (x integer PRIMARY KEY)").unwrap();
    run(&mut session, "CREATE TABLE t2 (y integer PRIMARY KEY)").unwrap();
    run(&mut session, "INSERT INTO t1 VALUES (1)").unwrap();
    run(&mut session, "INSERT INTO t2 VALUES (2), (3)").unwrap();
    assert_eq!(
        run(
            &mut session,
            "SELECT x, (SELECT max(c) FROM (VALUES (x), (2)) v(c)) FROM (VALUES (1),(3)) t(x) ORDER BY 1"
        )
        .unwrap(),
        "x|max\n1|2\n3|3\nSELECT 2"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT t2.y, (SELECT count(*) FROM t2, (VALUES (t2.y)) v) FROM t1, t2 ORDER BY 1"
        )
        .unwrap(),
        "y|count\n2|2\n3|2\nSELECT 2"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT * FROM (VALUES (1, 'a'), (2, 'b')) AS v(n) ORDER BY n DESC"
        )
        .unwrap(),
        "n|column2\n2|b\n1|a\nSELECT 2"
    );
    assert_eq!(
        state(&mut session, "SELECT * FROM (VALUES (1)) v(a, b)"),
        "42P10"
    );
    assert_eq!(
        state(&mut session, "SELECT * FROM t2, (VALUES (y)) v"),
        "42703"
    );
}

#[test]
fn rows_go_into_the_intermediate_once_and_every_copy_held_is_charged() {
    let budget = 2300 * 1024;
    for (sql, fits) in [
        ("SELECT count(*) FROM generate_series(1, 20000)", true),
        (
            "SELECT count(*) FROM (SELECT generate_series(1, 20000)) g",
            false,
        ),
    ] {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        let _shared = share_statement_memory();
        let mut held = WorkMemory::new();
        held.charge(WORK_MEMORY_LIMIT - budget).unwrap();
        if fits {
            assert_eq!(run(&mut session, sql).unwrap(), "count\n20000\nSELECT 1");
        } else {
            assert_eq!(state(&mut session, sql), "53200", "{sql}");
        }
    }
}

#[test]
fn a_function_in_from_names_a_sibling_through_a_subquery() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for (sql, expected) in [
        (
            "SELECT * FROM (VALUES (2)) w(x), generate_series(1, (SELECT x)) g ORDER BY g",
            "x|g\n2|1\n2|2\nSELECT 2",
        ),
        (
            "SELECT * FROM (VALUES (2)) w(x), unnest((SELECT ARRAY[x])) g",
            "x|g\n2|2\nSELECT 1",
        ),
        (
            "SELECT * FROM (VALUES (2)) w(x), generate_series(1, (SELECT w.x)) g ORDER BY g",
            "x|g\n2|1\n2|2\nSELECT 2",
        ),
    ] {
        assert_eq!(run(&mut session, sql).unwrap(), expected, "{sql}");
    }
    assert_eq!(
        run(
            &mut session,
            "SELECT count(*) AS n FROM (VALUES (5)) w(x), generate_series(1, (SELECT max(x) FROM (VALUES (3)) v(x))) g"
        )
        .unwrap(),
        "n\n3\nSELECT 1"
    );
    assert_eq!(
        state(
            &mut session,
            "SELECT * FROM (VALUES (2)) w(x), generate_series(1, (SELECT nowhere)) g"
        ),
        "42703"
    );
}

#[test]
fn set_returning_functions_in_one_select_list_run_in_lock_step() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE t (n integer PRIMARY KEY)").unwrap();
    run(&mut session, "INSERT INTO t VALUES (1), (2)").unwrap();
    assert_eq!(
        run(
            &mut session,
            "SELECT n, generate_series(1, n) AS g, unnest(ARRAY['a', 'b', 'c']) AS u FROM t ORDER BY n, u"
        )
        .unwrap(),
        "n|g|u\n1|1|a\n1|NULL|b\n1|NULL|c\n2|1|a\n2|2|b\n2|NULL|c\nSELECT 6"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT unnest('{}'::integer[]) AS a, generate_series(1, 0) AS b"
        )
        .unwrap(),
        "a|b\nSELECT 0"
    );
}

#[test]
fn window_ranking_functions_number_rows_and_describe_as_bigint() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE t (id integer PRIMARY KEY, g integer)",
    )
    .unwrap();
    run(&mut session, "INSERT INTO t VALUES (1, 1), (2, 1), (3, 2)").unwrap();
    assert_eq!(
        run(
            &mut session,
            "SELECT id, row_number() OVER (PARTITION BY g ORDER BY id DESC) AS r FROM t ORDER BY id"
        )
        .unwrap(),
        "id|r\n1|2\n2|1\n3|1\nSELECT 3"
    );
    let description = session
        .describe("SELECT id, rank() OVER (ORDER BY g) FROM t", &[])
        .unwrap();
    let types: Vec<Option<SqlType>> = description
        .columns
        .unwrap_or_default()
        .into_iter()
        .map(|column| column.sql_type)
        .collect();
    assert_eq!(types, [Some(SqlType::Integer), Some(SqlType::BigInt)]);
    assert_eq!(
        run(
            &mut session,
            "SELECT row_number() OVER (ORDER BY id) AS n, generate_series(1, 2) AS s FROM t ORDER BY 1, 2"
        )
        .unwrap(),
        "n|s\n1|1\n1|2\n2|1\n2|2\n3|1\n3|2\nSELECT 6"
    );
}

#[test]
fn foreign_sources_stay_off_until_the_program_allows_them() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        state(
            &mut session,
            "SELECT * FROM eggdb_foreign('postgresql://elsewhere/db', 'SELECT 1')"
        ),
        "0A000"
    );
    assert_eq!(
        state(&mut session, "SELECT * FROM eggdb_foreign(1)"),
        "42883"
    );
}

fn checked(session: &mut Session<'_>, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(run(session, sql).unwrap(), *expected, "{sql}");
    }
}

#[test]
fn a_set_multiplies_rows_inside_expressions_and_in_order_by_and_group_by() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE t (n integer PRIMARY KEY)").unwrap();
    run(&mut session, "INSERT INTO t VALUES (1), (2)").unwrap();
    checked(
        &mut session,
        &[
            ("SELECT generate_series(1, 2) + 1 AS n", "n\n2\n3\nSELECT 2"),
            (
                "SELECT n FROM t ORDER BY generate_series(1, 2), n",
                "n\n1\n2\n1\n2\nSELECT 4",
            ),
            (
                "SELECT n, count(*) FROM t GROUP BY n, generate_series(1, 2) ORDER BY n",
                "n|count\n1|1\n1|1\n2|1\n2|1\nSELECT 4",
            ),
            (
                "SELECT generate_series(1, generate_series(1, 3)) AS a, generate_series(2, 4) AS b",
                "a|b\n1|2\n1|3\n2|3\n1|4\n2|4\n3|4\nSELECT 6",
            ),
            (
                "SELECT DISTINCT ON (n % 2) n, row_number() OVER (ORDER BY n) AS r \
                 FROM generate_series(1, 4) n ORDER BY n % 2, n DESC",
                "n|r\n4|4\n3|3\nSELECT 2",
            ),
            (
                "SELECT a.*, row_number() OVER () AS r, b.* FROM (VALUES (1, 2)) a(x, y), (VALUES (3)) b(z)",
                "x|y|r|z\n1|2|1|3\nSELECT 1",
            ),
            ("SELECT * FROM upper('x')", "upper\nX\nSELECT 1"),
            (
                "SELECT * FROM generate_series(1.5, 3) g",
                "g\n1.5\n2.5\nSELECT 2",
            ),
        ],
    );
}

#[test]
fn user_functions_that_return_sets_run_in_select_lists_and_beside_each_other_in_from() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, "CREATE TABLE t (n integer PRIMARY KEY)").unwrap();
    run(&mut session, "INSERT INTO t VALUES (1), (2)").unwrap();
    run(
        &mut session,
        "CREATE FUNCTION upto(last integer) RETURNS SETOF integer LANGUAGE sql \
         AS $$ SELECT generate_series(1, last) $$",
    )
    .unwrap();
    checked(
        &mut session,
        &[
            (
                "SELECT n, upto(n) AS u FROM t ORDER BY n, u",
                "n|u\n1|1\n2|1\n2|2\nSELECT 3",
            ),
            ("SELECT upto(2) + 10 AS u", "u\n11\n12\nSELECT 2"),
            (
                "SELECT upto(2) AS a, upto(3) AS b",
                "a|b\n1|1\n2|2\nNULL|3\nSELECT 3",
            ),
            (
                "SELECT (SELECT sum(u) FROM (SELECT upto(t.n) AS u) s) AS total FROM t ORDER BY n",
                "total\n1\n3\nSELECT 2",
            ),
            (
                "SELECT * FROM ROWS FROM (upto(2), upto(1)) AS r(a, b)",
                "a|b\n1|1\n2|NULL\nSELECT 2",
            ),
            (
                "SELECT n, g, u FROM t, ROWS FROM (generate_series(1, t.n), upto(2)) AS r(g, u) ORDER BY n, u",
                "n|g|u\n1|1|1\n1|NULL|2\n2|1|1\n2|2|2\nSELECT 4",
            ),
        ],
    );
}

#[test]
fn functions_in_from_run_side_by_side() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    checked(
        &mut session,
        &[
            (
                "SELECT * FROM ROWS FROM (generate_series(1, 3), unnest(ARRAY['a', 'b'])) \
                 WITH ORDINALITY AS r(n, t, i)",
                "n|t|i\n1|a|1\n2|b|2\n3|NULL|3\nSELECT 3",
            ),
            (
                "SELECT * FROM unnest(ARRAY[1, 2], ARRAY['x']) AS u(a, b)",
                "a|b\n1|x\n2|NULL\nSELECT 2",
            ),
            (
                "SELECT * FROM ROWS FROM (generate_series(1, 0), generate_series(1, 0)) AS r(a, b)",
                "a|b\nSELECT 0",
            ),
            (
                "SELECT * FROM ROWS FROM (generate_series(1, 2)) AS g",
                "g\n1\n2\nSELECT 2",
            ),
        ],
    );
}

#[test]
fn an_insert_of_one_row_with_a_set_stores_a_row_for_each_value() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE t (n integer PRIMARY KEY, name text)",
    )
    .unwrap();
    run(
        &mut session,
        "INSERT INTO t VALUES (generate_series(5, 7), 'x')",
    )
    .unwrap();
    run(
        &mut session,
        "CREATE TABLE d (id integer PRIMARY KEY, born date)",
    )
    .unwrap();
    run(&mut session, "INSERT INTO d SELECT n, '2026-12-26' FROM t").unwrap();
    checked(
        &mut session,
        &[
            ("SELECT * FROM t WHERE n > 5", "n|name\n6|x\n7|x\nSELECT 2"),
            (
                "SELECT count(*), min(born) FROM d",
                "count|min\n3|2026-12-26\nSELECT 1",
            ),
        ],
    );
    assert_eq!(
        state(&mut session, "INSERT INTO d SELECT 9, 'soon' FROM t"),
        "22007"
    );
}
