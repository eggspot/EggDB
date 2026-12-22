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

fn with_sales(session: &mut Session<'_>) {
    answer(session, "CREATE TABLE sales (region text, product text, amount integer DEFAULT 7)");
    answer(
        session,
        "INSERT INTO sales VALUES ('north', 'pen', 1), ('north', 'pen', 2), ('south', 'pen', 4), ('south', 'ink', 8)",
    );
}

#[test]
fn a_table_in_from_takes_new_column_names() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_sales(&mut session);
    holds(&mut session, "(SELECT sum(n) FROM sales AS s(place, thing, n) WHERE s.place = 'south') = 12");
    holds(&mut session, "(SELECT sum(amount) FROM sales s(place) WHERE place = 'north') = 3");
    holds(
        &mut session,
        "(SELECT count(*) FROM sales a(r, p, x) JOIN sales b(r2, p2, y) ON a.r = b.r2 AND a.x < b.y) = 2",
    );
    holds(&mut session, "(WITH w AS (SELECT 5 AS v) SELECT z FROM w AS q(z)) = 5");
    assert_eq!(refused(&mut session, "SELECT region FROM sales AS s(place)"), "42703");
    assert_eq!(refused(&mut session, "SELECT 1 FROM sales AS s(a, b, c, d)"), "42P10");
    assert_eq!(refused(&mut session, "DELETE FROM sales AS s(a, b, c)"), "0A000");
}

#[test]
fn group_by_all_groups_by_the_items_without_aggregates() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_sales(&mut session);
    holds(
        &mut session,
        "(SELECT string_agg(g.region || g.total, ',' ORDER BY g.region) \
          FROM (SELECT region, sum(amount) AS total FROM sales GROUP BY ALL) g) = 'north3,south12'",
    );
    holds(
        &mut session,
        "(SELECT count(*) FROM (SELECT region, product, 1 AS one, count(*) FROM sales GROUP BY ALL HAVING count(*) > 0) g) = 3",
    );
    holds(&mut session, "(SELECT count(*) FROM (SELECT sales.* FROM sales GROUP BY ALL) g) = 4");
    holds(&mut session, "(SELECT sum(amount) FROM sales WHERE amount > 100 GROUP BY ALL) IS NULL");
    holds(&mut session, "(SELECT count(*) FROM (SELECT region FROM sales GROUP BY ALL region) g) = 2");
    assert_eq!(refused(&mut session, "SELECT region, sum(amount) + length(product) FROM sales GROUP BY ALL"), "42803");
}

#[test]
fn an_update_assigns_a_list_of_values_to_a_list_of_columns() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_sales(&mut session);
    answer(
        &mut session,
        "UPDATE sales SET (region, amount) = (product, amount * 10), product = region WHERE amount = 8",
    );
    holds(&mut session, "(SELECT product || region || amount FROM sales WHERE amount = 80) = 'southink80'");
    answer(&mut session, "UPDATE sales SET (product, amount) = ROW ('cap', DEFAULT) WHERE amount = 80");
    holds(&mut session, "(SELECT amount FROM sales WHERE product = 'cap') = 7");
    answer(&mut session, "UPDATE sales SET (amount) = (SELECT max(amount) + 1 FROM sales) WHERE product = 'cap'");
    holds(&mut session, "(SELECT amount FROM sales WHERE product = 'cap') = 8");
    assert_eq!(refused(&mut session, "UPDATE sales SET (region, amount) = ('x')"), "42601");
}

#[test]
fn an_update_assigns_the_row_of_one_subquery_to_a_list_of_columns() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE prices (id integer PRIMARY KEY, low integer, high integer, note text)");
    answer(&mut session, "INSERT INTO prices VALUES (1, 0, 0, 'a'), (2, 0, 0, 'b'), (3, 5, 5, 'c')");
    answer(&mut session, "CREATE TABLE offers (price_id integer, amount integer)");
    answer(&mut session, "INSERT INTO offers VALUES (1, 10), (1, 30), (2, 7)");
    answer(
        &mut session,
        "UPDATE prices SET (low, high) = (SELECT min(amount), max(amount) FROM offers WHERE price_id = prices.id), \
         note = note || '!'",
    );
    holds(
        &mut session,
        "(SELECT string_agg(id || ':' || coalesce(low, -1) || '-' || coalesce(high, -1) || note, ' ' ORDER BY id) \
          FROM prices) = '1:10-30a! 2:7-7b! 3:-1--1c!'",
    );
    answer(
        &mut session,
        "UPDATE prices p SET (low, high) = (SELECT o.amount, o.amount + p.id FROM offers o WHERE o.price_id = p.id \
         ORDER BY random() LIMIT 1) WHERE id = 1",
    );
    holds(&mut session, "(SELECT high - low FROM prices WHERE id = 1) = 1");
    answer(&mut session, "UPDATE prices SET (low, high) = (SELECT DISTINCT 3, 4 UNION SELECT 3, 4) WHERE id = 2");
    holds(&mut session, "(SELECT low * 10 + high FROM prices WHERE id = 2) = 34");
    answer(
        &mut session,
        "UPDATE prices p SET (low, high) = (SELECT o.amount, p.id) FROM offers o WHERE o.price_id = p.id AND p.id = 2",
    );
    holds(&mut session, "(SELECT low * 10 + high FROM prices WHERE id = 2) = 72");
    assert_eq!(
        refused(&mut session, "UPDATE prices SET (low, high) = (SELECT amount, amount FROM offers WHERE price_id = 1)"),
        "21000"
    );
    assert_eq!(refused(&mut session, "UPDATE prices SET (low, high) = (SELECT 1)"), "42601");
}

#[test]
fn an_upsert_assigns_a_list_of_values_to_a_list_of_columns() {
    for dialect in [Dialect::PostgreSql, Dialect::Sqlite] {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, dialect);
        answer(&mut session, "CREATE TABLE stock (id integer PRIMARY KEY, name text, held integer)");
        answer(&mut session, "INSERT INTO stock VALUES (1, 'pen', 5)");
        answer(
            &mut session,
            "INSERT INTO stock VALUES (1, 'ink', 6) ON CONFLICT (id) \
             DO UPDATE SET (name, held) = (excluded.name, stock.held + excluded.held)",
        );
        holds(&mut session, "(SELECT count(*) FROM stock WHERE name = 'ink' AND held = 11) = 1");
    }
}
