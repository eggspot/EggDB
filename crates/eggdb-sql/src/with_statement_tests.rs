use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Session, SqlError};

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

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

#[test]
fn data_modifying_with_queries_feed_the_statement_after_them() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE src (id integer PRIMARY KEY, v text);
         INSERT INTO src VALUES (1, 'a'), (2, 'b'), (3, 'c');
         CREATE TABLE dst (id integer PRIMARY KEY, v text)",
    );
    assert_eq!(
        answer(
            &mut session,
            "WITH moved AS (DELETE FROM src WHERE id >= 2 RETURNING id, v) INSERT INTO dst SELECT * FROM moved"
        ),
        "INSERT 0 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT * FROM dst ORDER BY id"),
        "id|v\n2|b\n3|c\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM src"),
        "count\n1\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "WITH added AS (INSERT INTO src VALUES (9, 'z') RETURNING id) SELECT id * 2 AS twice FROM added"
        ),
        "twice\n18\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "WITH t AS (SELECT 9 AS id) UPDATE src SET v = 'nine' WHERE id IN (SELECT id FROM t) RETURNING id, v"
        ),
        "id|v\n9|nine\nUPDATE 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "WITH gone AS (DELETE FROM dst WHERE id = 2 RETURNING id), kept (n) AS (SELECT count(*) FROM dst) SELECT (SELECT count(*) FROM gone) AS gone"
        ),
        "gone\n1\nSELECT 1"
    );
}

#[test]
fn data_modifying_with_queries_keep_postgresqls_rules() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE t (id integer PRIMARY KEY); INSERT INTO t VALUES (1)",
    );
    assert_eq!(
        state(&mut session, "WITH d AS (DELETE FROM t) SELECT * FROM d"),
        "0A000"
    );
    assert_eq!(
        state(
            &mut session,
            "SELECT * FROM (WITH x AS (DELETE FROM t RETURNING id) SELECT * FROM x) s"
        ),
        "0A000"
    );
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM t"),
        "count\n1\nSELECT 1"
    );
}

#[test]
fn a_with_query_upserts_and_its_conflict_clause_reads_an_earlier_with_query() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE stock (sku text PRIMARY KEY, quantity integer)");
    answer(&mut session, "INSERT INTO stock VALUES ('a', 5)");
    let output = answer(
        &mut session,
        "WITH delivered AS (SELECT 'a' AS sku, 3 AS quantity UNION ALL SELECT 'b', 7), \
         merged AS (INSERT INTO stock SELECT sku, quantity FROM delivered \
           ON CONFLICT (sku) DO UPDATE SET quantity = stock.quantity + (SELECT quantity FROM delivered WHERE delivered.sku = excluded.sku) \
           RETURNING sku, quantity) \
         SELECT sku, quantity FROM merged ORDER BY sku",
    );
    assert_eq!(output, "sku|quantity\na|8\nb|7\nSELECT 2");
    assert_eq!(
        answer(&mut session, "SELECT sum(quantity) FROM stock"),
        "sum\n15\nSELECT 1"
    );
}

#[test]
fn every_part_of_a_with_statement_reads_the_rows_from_before_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE stock (id integer PRIMARY KEY, held integer)");
    answer(&mut session, "INSERT INTO stock VALUES (1, 10), (2, 20)");
    assert_eq!(
        answer(
            &mut session,
            "WITH raised AS (UPDATE stock SET held = held + 1 RETURNING id, held), \
             added AS (INSERT INTO stock SELECT id + 10, held FROM stock RETURNING id, held) \
             SELECT (SELECT sum(held) FROM stock) AS before, (SELECT sum(held) FROM raised) AS raised, \
               (SELECT string_agg(id || ':' || held, ' ' ORDER BY id) FROM added) AS added"
        ),
        "before|raised|added\n30|32|11:10 12:20\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "WITH first AS (UPDATE stock SET held = 0 WHERE id = 1 RETURNING id) \
             UPDATE stock SET held = held + 100 WHERE id <= 2 RETURNING id, held"
        ),
        "id|held\n2|121\nUPDATE 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT held FROM stock WHERE id = 1"),
        "held\n0\nSELECT 1"
    );
}

#[test]
fn a_merge_is_a_part_of_a_with_statement_or_what_follows_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE stock (id integer PRIMARY KEY, held integer)");
    answer(&mut session, "INSERT INTO stock VALUES (1, 10), (2, 20)");
    assert_eq!(
        answer(
            &mut session,
            "WITH delivered (id, amount) AS (VALUES (2, 5), (3, 7)), \
             merged AS (MERGE INTO stock s USING delivered d ON s.id = d.id \
               WHEN MATCHED THEN UPDATE SET held = held + amount \
               WHEN NOT MATCHED THEN INSERT VALUES (id, amount) \
               RETURNING merge_action() AS act, s.id, s.held) \
             SELECT act, id, held FROM merged ORDER BY id"
        ),
        "act|id|held\nUPDATE|2|25\nINSERT|3|7\nSELECT 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "WITH gone AS (DELETE FROM stock WHERE id = 1 RETURNING held) \
             MERGE INTO stock s USING gone g ON s.id = 2 WHEN MATCHED THEN UPDATE SET held = s.held + g.held \
             RETURNING s.id, s.held"
        ),
        "id|held\n2|35\nMERGE 1"
    );
    assert_eq!(
        state(
            &mut session,
            "WITH raised AS (UPDATE stock SET held = 0 WHERE id = 2) \
             MERGE INTO stock s USING (VALUES (2)) d (id) ON s.id = d.id WHEN MATCHED THEN DELETE"
        ),
        "21000"
    );
    assert_eq!(
        state(
            &mut session,
            "WITH m AS (MERGE INTO stock s USING stock d ON false WHEN MATCHED THEN DELETE) SELECT * FROM m"
        ),
        "0A000"
    );
}
