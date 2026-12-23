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

fn error_of(session: &mut Session<'_>, sql: &str) -> (String, String) {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => (error.state().code().to_owned(), error.message().to_owned()),
    }
}

fn refused(session: &mut Session<'_>, sql: &str, state: &str, message: &str) {
    let expected = (state.to_owned(), message.to_owned());
    answer(session, "SAVEPOINT before");
    assert_eq!(error_of(session, sql), expected, "{sql}");
    answer(session, "ROLLBACK TO before");
}

fn with_stock(session: &mut Session<'_>) {
    answer(session, "CREATE TABLE stock (id integer PRIMARY KEY, held integer, note text)");
    answer(session, "INSERT INTO stock VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c')");
}

fn stock(session: &mut Session<'_>) -> String {
    answer(session, "SELECT string_agg(id || ':' || held, ' ' ORDER BY id) AS stock FROM stock")
}

fn stock_is(session: &mut Session<'_>, expected: &str) {
    assert_eq!(stock(session), format!("stock\n{expected}\nSELECT 1"));
}

#[test]
fn a_cursor_changes_the_row_it_returned_last() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "BEGIN");
    answer(&mut session, "DECLARE c CURSOR FOR SELECT note FROM stock ORDER BY id DESC");
    assert_eq!(answer(&mut session, "FETCH 2 FROM c"), "note\nc\nb\nFETCH 2");
    assert_eq!(
        answer(&mut session, "UPDATE stock SET held = held + 1 WHERE CURRENT OF c RETURNING id"),
        "id\n2\nUPDATE 1"
    );
    answer(&mut session, "FETCH FROM c");
    assert_eq!(answer(&mut session, "DELETE FROM stock WHERE CURRENT OF c"), "DELETE 1");
    assert_eq!(answer(&mut session, "DELETE FROM stock WHERE CURRENT OF c"), "DELETE 0");
    answer(&mut session, "COMMIT");
    stock_is(&mut session, "2:21 3:30");
}

#[test]
fn a_table_without_a_primary_key_is_changed_by_the_address_of_its_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE log (note text)");
    answer(&mut session, "INSERT INTO log VALUES ('same'), ('same'), ('same')");
    answer(&mut session, "BEGIN");
    answer(&mut session, "DECLARE c CURSOR FOR SELECT * FROM log l WHERE l.note = 'same'");
    assert_eq!(answer(&mut session, "FETCH 2 FROM c"), "note\nsame\nsame\nFETCH 2");
    assert_eq!(
        answer(&mut session, "UPDATE log SET note = 'changed' WHERE CURRENT OF c"),
        "UPDATE 1"
    );
    answer(&mut session, "COMMIT");
    assert_eq!(
        answer(&mut session, "SELECT note, count(*) AS n FROM log GROUP BY note ORDER BY note"),
        "note|n\nchanged|1\nsame|2\nSELECT 2"
    );
}

#[test]
fn a_joined_statement_and_a_with_query_take_the_current_row_too() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "CREATE TABLE delivery (amount integer)");
    answer(&mut session, "INSERT INTO delivery VALUES (5)");
    answer(&mut session, "BEGIN");
    answer(&mut session, "DECLARE c CURSOR FOR SELECT id FROM stock ORDER BY id");
    answer(&mut session, "FETCH FROM c");
    answer(
        &mut session,
        "UPDATE stock s SET held = held + amount FROM delivery WHERE CURRENT OF c",
    );
    answer(&mut session, "FETCH FROM c");
    assert_eq!(
        answer(
            &mut session,
            "WITH gone AS (DELETE FROM stock WHERE CURRENT OF c RETURNING id) SELECT id FROM gone"
        ),
        "id\n2\nSELECT 1"
    );
    answer(&mut session, "COMMIT");
    stock_is(&mut session, "1:15 3:30");
}

#[test]
fn a_row_of_a_partition_or_a_child_table_is_found_through_its_parent() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for statement in [
        "CREATE TABLE sale (id integer, region text, PRIMARY KEY (region, id)) PARTITION BY LIST (region)",
        "CREATE TABLE sale_north PARTITION OF sale FOR VALUES IN ('north')",
        "CREATE TABLE sale_south PARTITION OF sale FOR VALUES IN ('south')",
        "INSERT INTO sale VALUES (1, 'north'), (1, 'south')",
        "BEGIN",
        "DECLARE c CURSOR FOR SELECT region FROM sale ORDER BY region",
        "FETCH 2 FROM c",
    ] {
        answer(&mut session, statement);
    }
    assert_eq!(answer(&mut session, "DELETE FROM sale_north WHERE CURRENT OF c"), "DELETE 0");
    assert_eq!(
        answer(&mut session, "DELETE FROM sale WHERE CURRENT OF c RETURNING region"),
        "region\nsouth\nDELETE 1"
    );
    answer(&mut session, "COMMIT");
    for statement in [
        "CREATE TABLE place (name text)",
        "CREATE TABLE town (size integer) INHERITS (place)",
        "INSERT INTO place VALUES ('hill')",
        "INSERT INTO town VALUES ('hill', 7)",
        "BEGIN",
        "DECLARE c CURSOR FOR SELECT tableoid::regclass::text FROM place ORDER BY 1",
        "FETCH 2 FROM c",
        "UPDATE place SET name = 'vale' WHERE CURRENT OF c",
        "COMMIT",
    ] {
        answer(&mut session, statement);
    }
    assert_eq!(
        answer(&mut session, "SELECT name, tableoid::regclass::text AS held_in FROM place ORDER BY 2"),
        "name|held_in\nhill|place\nvale|town\nSELECT 2"
    );
}

#[test]
fn a_cursor_that_stands_on_no_row_of_the_table_is_refused() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "CREATE TABLE other (id integer PRIMARY KEY)");
    answer(&mut session, "INSERT INTO other VALUES (1)");
    answer(&mut session, "CREATE VIEW shown AS SELECT * FROM stock");
    answer(&mut session, "BEGIN");
    let change = "UPDATE stock SET held = 0 WHERE CURRENT OF c";
    refused(&mut session, change, "34000", "cursor \"c\" does not exist");
    let not_simple = "cursor \"c\" is not a simply updatable scan of table \"stock\"";
    for query in [
        "SELECT id FROM other",
        "SELECT held FROM stock GROUP BY held",
        "SELECT DISTINCT held FROM stock",
        "SELECT s.id FROM stock s JOIN other o ON s.id = o.id",
        "SELECT id FROM stock UNION SELECT id FROM other",
        "SELECT count(*) FROM stock",
    ] {
        answer(&mut session, &format!("DECLARE c CURSOR FOR {query}"));
        answer(&mut session, "FETCH FROM c");
        refused(&mut session, change, "24000", not_simple);
        answer(&mut session, "CLOSE c");
    }
    answer(&mut session, "DECLARE c CURSOR FOR SELECT id FROM stock");
    refused(&mut session, change, "24000", "cursor \"c\" is not positioned on a row");
    answer(&mut session, "FETCH ALL FROM c");
    refused(&mut session, change, "24000", "cursor \"c\" is not positioned on a row");
    refused(
        &mut session,
        "DELETE FROM shown WHERE CURRENT OF c",
        "0A000",
        "WHERE CURRENT OF on a view is not implemented",
    );
    answer(&mut session, "COMMIT");
    stock_is(&mut session, "1:10 2:20 3:30");
}

#[test]
fn for_update_names_the_rows_of_the_tables_it_locks() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "CREATE TABLE other (id integer PRIMARY KEY)");
    answer(&mut session, "INSERT INTO other VALUES (2)");
    answer(&mut session, "BEGIN");
    answer(
        &mut session,
        "DECLARE c CURSOR FOR SELECT o.id FROM stock s JOIN other o ON s.id = o.id FOR UPDATE OF s",
    );
    answer(&mut session, "FETCH FROM c");
    assert_eq!(answer(&mut session, "UPDATE stock SET held = 0 WHERE CURRENT OF c"), "UPDATE 1");
    refused(
        &mut session,
        "DELETE FROM other WHERE CURRENT OF c",
        "24000",
        "cursor \"c\" does not have a FOR UPDATE/SHARE reference to table \"other\"",
    );
    answer(
        &mut session,
        "DECLARE d CURSOR FOR SELECT 1 AS one FROM stock a, stock b WHERE a.id < b.id FOR UPDATE",
    );
    answer(&mut session, "FETCH FROM d");
    refused(
        &mut session,
        "DELETE FROM stock WHERE CURRENT OF d",
        "24000",
        "cursor \"d\" has multiple FOR UPDATE/SHARE references to table \"stock\"",
    );
    answer(&mut session, "COMMIT");
    stock_is(&mut session, "1:10 2:0 3:30");
}

#[test]
fn a_cursor_held_from_an_earlier_transaction_changes_nothing() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(&mut session, "BEGIN");
    answer(&mut session, "DECLARE c CURSOR WITH HOLD FOR SELECT id FROM stock ORDER BY id");
    answer(&mut session, "FETCH FROM c");
    assert_eq!(answer(&mut session, "UPDATE stock SET held = 11 WHERE CURRENT OF c"), "UPDATE 1");
    answer(&mut session, "COMMIT");
    answer(&mut session, "BEGIN");
    assert_eq!(answer(&mut session, "FETCH FROM c"), "id\n2\nFETCH 1");
    refused(
        &mut session,
        "UPDATE stock SET held = 0 WHERE CURRENT OF c",
        "24000",
        "cursor \"c\" is held from a previous transaction",
    );
    answer(&mut session, "COMMIT");
}

#[test]
fn plpgsql_loops_and_cursor_variables_change_their_current_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_stock(&mut session);
    answer(
        &mut session,
        "CREATE FUNCTION double_all() RETURNS integer LANGUAGE plpgsql AS $$
         DECLARE
           every CURSOR (least integer) FOR SELECT held FROM stock WHERE id >= least ORDER BY id;
           changed integer := 0;
         BEGIN
           FOR found IN every(2) LOOP
             UPDATE stock SET held = found.held * 2 WHERE CURRENT OF every;
             changed := changed + 1;
           END LOOP;
           RETURN changed;
         END $$",
    );
    assert_eq!(answer(&mut session, "SELECT double_all() AS n"), "n\n2\nSELECT 1");
    stock_is(&mut session, "1:10 2:40 3:60");
    answer(
        &mut session,
        "CREATE FUNCTION drop_first() RETURNS integer LANGUAGE plpgsql AS $$
         DECLARE
           c refcursor;
           gone integer;
         BEGIN
           OPEN c FOR EXECUTE 'SELECT id FROM stock ORDER BY id' ;
           FETCH c INTO gone;
           DELETE FROM stock WHERE CURRENT OF c;
           CLOSE c;
           RETURN gone;
         END $$",
    );
    assert_eq!(answer(&mut session, "SELECT drop_first() AS n"), "n\n1\nSELECT 1");
    stock_is(&mut session, "2:40 3:60");
}
