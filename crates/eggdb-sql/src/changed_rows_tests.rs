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

fn refused(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

fn holds(session: &mut Session<'_>, condition: &str) {
    let answer = answer(session, &format!("SELECT CASE WHEN {condition} THEN 'yes' ELSE 'no' END"));
    assert!(answer.contains("yes"), "{condition}: {answer}");
}

fn with_stock(session: &mut Session<'_>) {
    answer(session, "CREATE TABLE stock (id integer PRIMARY KEY, held integer DEFAULT 9, note text)");
    answer(session, "INSERT INTO stock VALUES (1, 10, 'a'), (2, 20, 'b')");
}

#[test]
fn subqueries_in_returning_read_the_rows_from_before_the_statement() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    assert_eq!(
        answer(&mut session, "UPDATE stock SET held = held + 1 RETURNING (SELECT sum(held) FROM stock) AS before"),
        "before\n30\n30\nUPDATE 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "INSERT INTO stock (id) VALUES (3), (4) RETURNING id, (SELECT count(*) FROM stock) AS n"
        ),
        "id|n\n3|2\n4|2\nINSERT 0 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "DELETE FROM stock s WHERE id > 2 RETURNING (SELECT count(*) FROM stock o WHERE o.id <= s.id) AS n"
        ),
        "n\n3\n4\nDELETE 2"
    );
}

#[test]
fn every_partition_and_child_is_changed_from_the_rows_before_the_statement() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "CREATE TABLE sales (region text, amount integer) PARTITION BY LIST (region)",
        "CREATE TABLE north PARTITION OF sales FOR VALUES IN ('north')",
        "CREATE TABLE south PARTITION OF sales FOR VALUES IN ('south')",
        "INSERT INTO sales VALUES ('north', 10), ('south', 20)",
        "UPDATE sales SET amount = (SELECT sum(amount) FROM sales)",
    ] {
        answer(&mut session, sql);
    }
    holds(&mut session, "(SELECT array_agg(amount) FROM sales) = '{30,30}'");
    answer(&mut session, "UPDATE sales SET amount = 31 WHERE region = 'north'");
    assert_eq!(
        answer(&mut session, "DELETE FROM sales WHERE amount = (SELECT max(amount) FROM sales)"),
        "DELETE 1"
    );
    for sql in [
        "CREATE TABLE city (name text, people integer)",
        "CREATE TABLE capital (country text) INHERITS (city)",
        "INSERT INTO city VALUES ('a', 1)",
        "INSERT INTO capital VALUES ('b', 2, 'x')",
        "UPDATE city c SET people = (SELECT sum(people) FROM city o WHERE o.name <> c.name)",
    ] {
        answer(&mut session, sql);
    }
    holds(&mut session, "(SELECT array_agg(people ORDER BY name) FROM city) = '{2,1}'");
}

#[test]
fn returning_names_the_row_before_and_after_the_change() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    for (sql, expected) in [
        (
            "UPDATE stock SET held = 11 WHERE id = 1 RETURNING old.held, new.held, held",
            "held|held|held\n10|11|11\nUPDATE 1",
        ),
        (
            "INSERT INTO stock VALUES (3, 5, 'c') RETURNING old.id, new.id",
            "id|id\nNULL|3\nINSERT 0 1",
        ),
        (
            "DELETE FROM stock WHERE id = 3 RETURNING old.*, new.id",
            "id|held|note|id\n3|5|c|NULL\nDELETE 1",
        ),
        (
            "INSERT INTO stock VALUES (1, 4, 'x'), (4, 4, 'y') ON CONFLICT (id) \
             DO UPDATE SET held = stock.held + excluded.held \
             RETURNING WITH (OLD AS o, NEW AS n) o.held AS was, n.held AS is, coalesce(o.id, 0) AS found",
            "was|is|found\n11|15|1\nNULL|4|0\nINSERT 0 2",
        ),
        (
            "UPDATE stock AS old SET held = 1 WHERE id = 4 RETURNING old.held, new.id",
            "held|id\n1|4\nUPDATE 1",
        ),
        (
            "UPDATE stock SET held = held + d.amount FROM (VALUES (1, 5)) AS d (id, amount) WHERE stock.id = d.id \
             RETURNING old.held AS was, new.held AS is, d.amount, (SELECT sum(held) FROM stock) AS before",
            "was|is|amount|before\n15|20|5|36\nUPDATE 1",
        ),
        (
            "DELETE FROM stock USING (VALUES (4)) AS d (id) WHERE stock.id = d.id RETURNING old.held, new.held AS gone",
            "held|gone\n1|NULL\nDELETE 1",
        ),
    ] {
        assert_eq!(answer(&mut session, sql), expected, "{sql}");
    }
    for sql in [
        "UPDATE stock SET held = 1 RETURNING WITH (OLD AS stock) stock.id",
        "UPDATE stock SET held = 1 RETURNING WITH (OLD AS o, NEW AS o) o.id",
    ] {
        assert_eq!(refused(&mut session, sql), "42712", "{sql}");
    }
    assert_eq!(
        refused(&mut session, "UPDATE stock SET held = 1 RETURNING WITH (OLD AS a, OLD AS b) a.id"),
        "42601"
    );
}

#[test]
fn returning_names_both_rows_in_every_partition() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "CREATE TABLE sales (region text, amount integer) PARTITION BY LIST (region)",
        "CREATE TABLE north PARTITION OF sales FOR VALUES IN ('north')",
        "CREATE TABLE south PARTITION OF sales FOR VALUES IN ('south')",
        "INSERT INTO sales VALUES ('north', 10), ('south', 20)",
    ] {
        answer(&mut session, sql);
    }
    assert_eq!(
        answer(
            &mut session,
            "UPDATE sales SET amount = amount + 1 RETURNING old.*, new.amount"
        ),
        "region|amount|amount\nnorth|10|11\nsouth|20|21\nUPDATE 2"
    );
}

#[test]
fn do_update_takes_defaults_and_subqueries_that_name_both_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(
        &mut session,
        "INSERT INTO stock VALUES (1, 0, 'z') ON CONFLICT (id) DO UPDATE SET held = DEFAULT, note = excluded.note",
    );
    holds(&mut session, "(SELECT held || note FROM stock WHERE id = 1) = '9z'");
    answer(
        &mut session,
        "INSERT INTO stock VALUES (1, 1, 'q') ON CONFLICT (id) DO UPDATE \
         SET (held, note) = (SELECT o.held + excluded.held, stock.note || excluded.note FROM stock o WHERE o.id = 2) \
         WHERE EXISTS (SELECT 1 FROM stock p WHERE p.held > excluded.held)",
    );
    holds(&mut session, "(SELECT held || note FROM stock WHERE id = 1) = '21zq'");
    assert_eq!(
        refused(
            &mut session,
            "INSERT INTO stock VALUES (1) ON CONFLICT (id) DO UPDATE SET held = 1, held = 2"
        ),
        "42601"
    );
}

#[test]
fn a_statement_assigns_to_fields_elements_and_slices() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "CREATE TYPE spot AS (x integer, y integer)",
        "CREATE TABLE plan (id integer PRIMARY KEY, cells integer[], place spot, extra jsonb)",
        "INSERT INTO plan (id, cells[1], cells[3], place.x, extra['a']) VALUES (1, 5, 7, 2, '1')",
    ] {
        answer(&mut session, sql);
    }
    holds(&mut session, "(SELECT cells::text FROM plan) = '{5,NULL,7}'");
    holds(&mut session, "(SELECT (place).x FROM plan) = 2 AND (SELECT (place).y FROM plan) IS NULL");
    answer(&mut session, "UPDATE plan SET cells[2] = 6, place.y = (place).x + 1, extra['b'] = '2'");
    holds(&mut session, "(SELECT cells::text FROM plan) = '{5,6,7}'");
    holds(&mut session, "(SELECT (place).x + (place).y FROM plan) = 5");
    holds(&mut session, "(SELECT extra FROM plan) = '{\"a\": 1, \"b\": 2}'");
    answer(&mut session, "UPDATE plan SET cells[1:2] = '{8,9}' WHERE id = 1");
    holds(&mut session, "(SELECT cells::text FROM plan) = '{8,9,7}'");
    answer(
        &mut session,
        "INSERT INTO plan (id, cells[1]) SELECT 1, 40 ON CONFLICT (id) DO UPDATE SET cells[3] = excluded.cells[1] + 2",
    );
    holds(&mut session, "(SELECT cells::text FROM plan) = '{8,9,42}'");
    answer(
        &mut session,
        "MERGE INTO plan p USING (VALUES (1, 3)) AS d (id, n) ON p.id = d.id \
         WHEN MATCHED THEN UPDATE SET cells[1] = d.n, place.x = d.n",
    );
    holds(&mut session, "(SELECT cells[1] + (place).x FROM plan) = 6");
    for (sql, state) in [
        ("UPDATE plan SET id[1] = 1", "42804"),
        ("UPDATE plan SET cells[1] = DEFAULT", "0A000"),
        ("UPDATE plan SET place.z = 1", "42703"),
        ("UPDATE plan SET cells[NULL] = 1", "22004"),
    ] {
        assert_eq!(refused(&mut session, sql), state, "{sql}");
    }
}

#[test]
fn a_joined_statement_tells_equal_rows_without_a_key_apart() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE logs (a integer)");
    answer(&mut session, "INSERT INTO logs VALUES (1), (1), (2), (2), (2)");
    assert_eq!(
        answer(
            &mut session,
            "DELETE FROM logs USING (VALUES (1)) AS v (x) WHERE logs.a = v.x AND logs.ctid = '(0,1)' RETURNING logs.a, x"
        ),
        "a|x\n1|1\nDELETE 1"
    );
    assert_eq!(
        answer(&mut session, "DELETE FROM logs l USING logs k WHERE l.a = k.a AND l.ctid > k.ctid"),
        "DELETE 2"
    );
    holds(&mut session, "(SELECT array_agg(a ORDER BY a) FROM logs) = '{1,2}'");
    answer(&mut session, "UPDATE logs SET a = (SELECT max(o.a) FROM logs o) + k.n FROM (VALUES (1, 10)) AS k (a, n) WHERE logs.a = k.a");
    holds(&mut session, "(SELECT array_agg(a ORDER BY a) FROM logs) = '{2,12}'");
}

#[test]
fn an_upsert_through_a_view_reads_and_writes_its_columns() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(
        &mut session,
        "CREATE VIEW goods AS SELECT id, held AS kept, held * 2 AS twice FROM stock WHERE held < 100 WITH CHECK OPTION",
    );
    assert_eq!(
        answer(
            &mut session,
            "INSERT INTO goods (id, kept) VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET kept = goods.kept + excluded.twice \
             WHERE excluded.kept < 6 RETURNING old.kept, new.kept, new.twice"
        ),
        "kept|kept|twice\n10|20|40\nINSERT 0 1"
    );
    assert_eq!(
        answer(&mut session, "INSERT INTO goods (id, kept) VALUES (1, 5) ON CONFLICT DO NOTHING"),
        "INSERT 0 0"
    );
    assert_eq!(
        refused(
            &mut session,
            "INSERT INTO goods (id, kept) VALUES (1, 100) ON CONFLICT (id) DO UPDATE SET kept = excluded.kept"
        ),
        "44000"
    );
    assert_eq!(
        answer(&mut session, "UPDATE goods SET kept = 1 WHERE id = 2 RETURNING old.*, new.kept"),
        "id|kept|twice|kept\n2|20|40|1\nUPDATE 1"
    );
}

#[test]
fn a_changed_row_shows_its_own_address() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE logs (a integer)");
    assert_eq!(
        answer(&mut session, "INSERT INTO logs VALUES (1), (2) RETURNING ctid, a"),
        "ctid|a\n(0,1)|1\n(0,2)|2\nINSERT 0 2"
    );
    assert_eq!(
        answer(&mut session, "UPDATE logs SET a = 5 WHERE ctid = '(0,2)' RETURNING ctid, old.a"),
        "ctid|a\n(0,2)|2\nUPDATE 1"
    );
    assert_eq!(answer(&mut session, "DELETE FROM logs WHERE ctid = '(0,1)' RETURNING a"), "a\n1\nDELETE 1");
    with_stock(&mut session);
    answer(&mut session, "UPDATE stock SET held = 0 WHERE ctid = (SELECT ctid FROM stock WHERE id = 2)");
    holds(&mut session, "(SELECT array_agg(held ORDER BY id) FROM stock) = '{10,0}'");
}
