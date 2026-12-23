use crate::memory_store::MemoryStore;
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

fn answers(session: &mut Session<'_>, sql: &str, expected: &str) {
    assert_eq!(answer(session, sql), expected, "{sql}");
}

fn refused(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

const TABLES: &str = "CREATE TABLE a (id integer PRIMARY KEY, n integer);
    INSERT INTO a VALUES (1, 2), (2, 0), (3, 1);
    CREATE TABLE b (id integer PRIMARY KEY, a_id integer, v text);
    INSERT INTO b VALUES (10, 1, 'x'), (11, 1, 'y'), (12, 3, 'z');
    CREATE TABLE c (id integer PRIMARY KEY, b_id integer, w integer);
    INSERT INTO c VALUES (100, 10, 7), (101, 12, 8)";

fn with_tables(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    answer(&mut session, TABLES);
    session
}

#[test]
fn an_outer_join_takes_a_join_in_parentheses_as_its_right_side() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT a.id, b.v, c.w FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id ORDER BY a.id",
        "id|v|w\n1|x|7\n2|NULL|NULL\n3|z|8\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT * FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id WHERE a.id < 3 ORDER BY 1",
        "id|n|id|a_id|v|id|b_id|w\n1|2|10|1|x|100|10|7\n2|0|NULL|NULL|NULL|NULL|NULL|NULL\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT b.*, c.w FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id WHERE a.id = 3",
        "id|a_id|v|w\n12|3|z|8\nSELECT 1",
    );
    answers(
        &mut session,
        "SELECT a.id, count(c.id) FROM a LEFT JOIN (b LEFT JOIN c ON c.b_id = b.id) ON b.a_id = a.id \
         GROUP BY a.id ORDER BY a.id",
        "id|count\n1|1\n2|0\n3|1\nSELECT 3",
    );
    assert_eq!(
        refused(&mut session, "SELECT id FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON true"),
        "42702"
    );
    assert_eq!(
        refused(&mut session, "SELECT 1 FROM a LEFT JOIN (b JOIN c ON c.b_id = a.id) ON true"),
        "42P01"
    );
    assert_eq!(
        refused(&mut session, "SELECT 1 FROM a LEFT JOIN (b JOIN a ON true) ON true"),
        "42712"
    );
    assert_eq!(refused(&mut session, "SELECT 1 FROM a JOIN (b) ON true"), "42601");
    assert_eq!(refused(&mut session, "SELECT 1 FROM a JOIN (b, c) ON true"), "42601");
}

#[test]
fn joins_in_parentheses_nest_and_stand_anywhere_in_the_list() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT x.id, b.v, c.w FROM a x LEFT JOIN (a y LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = y.id) \
         ON y.id = x.id AND b.v IS NOT NULL ORDER BY x.id",
        "id|v|w\n1|x|7\n2|NULL|NULL\n3|z|8\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, b.id, c.id FROM a, (b JOIN c ON c.b_id = b.id) WHERE a.id = b.a_id ORDER BY a.id",
        "id|id|id\n1|10|100\n3|12|101\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT a.id, b.id, c.id FROM a JOIN (b JOIN c ON c.b_id = b.id) ON a.id = b.a_id AND c.w = 8",
        "id|id|id\n3|12|101\nSELECT 1",
    );
    answers(
        &mut session,
        "SELECT count(*) FROM (a CROSS JOIN b) LEFT JOIN (c CROSS JOIN a z) ON c.b_id = b.id AND z.id = a.id",
        "count\n9\nSELECT 1",
    );
}

#[test]
fn a_join_in_parentheses_takes_an_alias_and_column_names() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT j.v, j.w FROM (b JOIN c ON c.b_id = b.id) AS j ORDER BY j.w",
        "v|w\nx|7\nz|8\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT a.id, j.v, j.p FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) AS j (b_key, a_key, v, p) \
         ON j.a_key = a.id ORDER BY a.id",
        "id|v|p\n1|x|100\n2|NULL|NULL\n3|z|101\nSELECT 3",
    );
    assert_eq!(
        refused(&mut session, "SELECT b.v FROM (b JOIN c ON c.b_id = b.id) AS j"),
        "42P01"
    );
    assert_eq!(
        refused(&mut session, "SELECT j.id FROM (b JOIN c ON c.b_id = b.id) AS j"),
        "42702"
    );
}

#[test]
fn using_takes_an_alias_for_its_merged_columns() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE l (k integer, p text); INSERT INTO l VALUES (1, 'a'), (2, 'b');
         CREATE TABLE r (k integer, q text); INSERT INTO r VALUES (2, 'c'), (3, 'd')",
    );
    answers(
        &mut session,
        "SELECT m.k, l.k, r.q FROM l JOIN r USING (k) AS m",
        "k|k|q\n2|2|c\nSELECT 1",
    );
    answers(
        &mut session,
        "SELECT m.*, p, q FROM l FULL JOIN r USING (k) AS m ORDER BY m.k",
        "k|p|q\n1|a|NULL\n2|b|c\n3|NULL|d\nSELECT 3",
    );
    assert_eq!(refused(&mut session, "SELECT m.p FROM l JOIN r USING (k) AS m"), "42703");
    assert_eq!(refused(&mut session, "SELECT 1 FROM l JOIN r USING (k) AS l"), "42712");
}

#[test]
fn mysql_and_sqlite_read_lists_and_single_tables_in_parentheses() {
    let store = MemoryStore::default();
    drop(with_tables(&store));
    for dialect in [Dialect::MySql, Dialect::Sqlite] {
        let mut session = Session::with_dialect(&store, dialect);
        answers(
            &mut session,
            "SELECT a.id, c.w FROM a LEFT JOIN (b, c) ON b.a_id = a.id AND c.b_id = b.id ORDER BY a.id",
            "id|w\n1|7\n2|NULL\n3|8\nSELECT 3",
        );
        answers(
            &mut session,
            "SELECT a.id, b.v FROM (a) JOIN (b) ON b.a_id = a.id WHERE a.id = 3",
            "id|v\n3|z\nSELECT 1",
        );
    }
}

#[test]
fn lateral_items_join_by_name_and_stand_beside_outer_joins() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT id, m FROM a JOIN LATERAL (SELECT a.id, a.n * 2 AS m) s USING (id) ORDER BY id",
        "id|m\n1|4\n2|0\n3|2\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT * FROM a NATURAL LEFT JOIN LATERAL (SELECT 1 AS id, a.n + 5 AS m) s ORDER BY id",
        "id|n|m\n1|2|7\n2|0|NULL\n3|1|NULL\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, c.id, s.k FROM a, b RIGHT JOIN c ON c.b_id = b.id AND b.v = 'x', LATERAL (SELECT a.id + c.w AS k) s \
         WHERE a.id = 2 ORDER BY c.id",
        "id|id|k\n2|100|9\n2|101|10\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT a.id, s.x FROM a, LATERAL (VALUES (a.id), (a.n)) AS s(x) WHERE a.id = 3 ORDER BY s.x",
        "id|x\n3|1\n3|3\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT a.id, t.v, t.w FROM a LEFT JOIN LATERAL (SELECT b.v, c.w FROM b LEFT JOIN c ON c.b_id = b.id \
         WHERE b.a_id = a.id ORDER BY b.id DESC LIMIT 1) t ON true ORDER BY a.id",
        "id|v|w\n1|y|NULL\n2|NULL|NULL\n3|z|8\nSELECT 3",
    );
    assert_eq!(
        refused(&mut session, "SELECT 1 FROM a FULL JOIN LATERAL (SELECT a.id) s USING (id)"),
        "42P10"
    );
}

#[test]
fn a_subquery_names_the_outer_row_in_its_from_list_and_with_queries() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT a.id, (SELECT sum(q.w) FROM (SELECT c.w FROM b JOIN c ON c.b_id = b.id WHERE b.a_id = a.id) q) AS s \
         FROM a ORDER BY a.id",
        "id|s\n1|7\n2|NULL\n3|8\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, (WITH mine AS (SELECT v FROM b WHERE a_id = a.id) SELECT count(*) FROM mine) AS s FROM a ORDER BY a.id",
        "id|s\n1|2\n2|0\n3|1\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, (WITH RECURSIVE up AS (SELECT a.n AS k UNION ALL SELECT k + 1 FROM up WHERE k < a.id) \
         SELECT count(*) FROM up) AS s FROM a ORDER BY a.id",
        "id|s\n1|1\n2|3\n3|3\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id FROM a WHERE EXISTS (SELECT 1 FROM (SELECT DISTINCT a_id FROM b WHERE a_id = a.id) d) ORDER BY a.id",
        "id\n1\n3\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT a.id FROM a WHERE a.n IN (SELECT k FROM (SELECT a.id - 1 AS k) x) ORDER BY a.id",
        "id\nSELECT 0",
    );
    answers(
        &mut session,
        "SELECT a.id, (SELECT (SELECT count(*) FROM (SELECT 1 FROM b WHERE b.a_id = a.id AND c.b_id >= b.id) z) \
         FROM c WHERE c.id = 101) AS s FROM a ORDER BY a.id",
        "id|s\n1|2\n2|0\n3|1\nSELECT 3",
    );
}

#[test]
fn a_subquery_orders_limits_and_expands_by_the_outer_row() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT a.id, (SELECT b.v FROM b ORDER BY abs(b.a_id - a.id), b.id LIMIT 1) AS s FROM a ORDER BY a.id",
        "id|s\n1|x\n2|x\n3|z\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, ARRAY(SELECT b.id FROM b ORDER BY b.id LIMIT a.n) AS s FROM a ORDER BY a.id",
        "id|s\n1|{10,11}\n2|{}\n3|{10}\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, ARRAY(SELECT generate_series(1, a.n)) AS s FROM a ORDER BY a.id",
        "id|s\n1|{1,2}\n2|{}\n3|{1}\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, ARRAY(SELECT b.id AS n FROM b ORDER BY n DESC) AS s FROM a WHERE a.id = 1",
        "id|s\n1|{12,11,10}\nSELECT 1",
    );
}

#[test]
fn a_lateral_item_names_the_query_around_its_own() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT a.id, (SELECT sum(s.k) FROM b, LATERAL (SELECT b.id * a.n AS k) s WHERE b.a_id = a.id) AS t FROM a ORDER BY a.id",
        "id|t\n1|42\n2|NULL\n3|12\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, s.t FROM a, LATERAL (SELECT sum(d.w) AS t FROM (SELECT w FROM c WHERE c.w > a.n + 5) d) s ORDER BY a.id",
        "id|t\n1|8\n2|15\n3|15\nSELECT 3",
    );
}

#[test]
fn correlated_subqueries_stand_in_join_conditions_and_group_by() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT a.id, b.v FROM a LEFT JOIN b ON b.a_id = a.id AND EXISTS (SELECT 1 FROM c WHERE c.b_id = b.id) ORDER BY a.id",
        "id|v\n1|x\n2|NULL\n3|z\nSELECT 3",
    );
    answers(
        &mut session,
        "SELECT a.id, b.id FROM a JOIN b ON b.id = (SELECT max(i.id) FROM b i WHERE i.a_id = a.id) ORDER BY a.id",
        "id|id\n1|11\n3|12\nSELECT 2",
    );
    answers(
        &mut session,
        "SELECT (SELECT count(*) FROM b WHERE b.a_id = a.id) AS many, count(*) AS total FROM a \
         GROUP BY (SELECT count(*) FROM b WHERE b.a_id = a.id) ORDER BY 1",
        "many|total\n0|1\n1|1\n2|1\nSELECT 3",
    );
    assert_eq!(
        refused(
            &mut session,
            "SELECT 1 FROM a JOIN b ON b.id = (SELECT max(b_id) FROM c i WHERE i.id = c.id) JOIN c ON true"
        ),
        "42P01"
    );
}

#[test]
fn rows_inside_a_join_in_parentheses_are_locked_by_their_own_name() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answers(
        &mut session,
        "SELECT b.v FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id WHERE a.id = 1 FOR UPDATE OF a",
        "v\nx\nSELECT 1",
    );
    answers(
        &mut session,
        "SELECT a.id, b.v FROM (b JOIN c ON c.b_id = b.id) JOIN a ON b.a_id = a.id ORDER BY a.id FOR UPDATE OF b",
        "id|v\n1|x\n3|z\nSELECT 2",
    );
    assert_eq!(
        refused(
            &mut session,
            "SELECT 1 FROM a JOIN (b JOIN c ON c.b_id = b.id) ON true FOR UPDATE OF nothing"
        ),
        "42P01"
    );
}

#[test]
fn a_role_needs_only_the_columns_it_names_inside_a_join_in_parentheses() {
    let store = MemoryStore::default();
    let mut session = with_tables(&store);
    answer(
        &mut session,
        "CREATE ROLE reader; GRANT SELECT ON a TO reader; GRANT SELECT ON c TO reader; GRANT SELECT (id, a_id) ON b TO reader; \
         SET ROLE reader",
    );
    answers(
        &mut session,
        "SELECT a.id, b.id FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id ORDER BY a.id",
        "id|id\n1|10\n2|NULL\n3|12\nSELECT 3",
    );
    assert_eq!(
        refused(
            &mut session,
            "SELECT b.v FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id"
        ),
        "42501"
    );
    assert_eq!(
        refused(
            &mut session,
            "SELECT * FROM a LEFT JOIN (b JOIN c ON c.b_id = b.id) ON b.a_id = a.id"
        ),
        "42501"
    );
}
