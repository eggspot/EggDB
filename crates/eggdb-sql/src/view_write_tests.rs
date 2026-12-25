use crate::Session;
use crate::memory_store::MemoryStore;
use crate::server_view_tests::{one, rows, run, state};

fn shop(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    run(
        &mut session,
        &[
            "CREATE TABLE items (id integer PRIMARY KEY, label text, price integer, hidden boolean DEFAULT false)",
            "INSERT INTO items VALUES (1, 'a', 10, false), (2, 'b', 20, false), (3, 'c', 30, true)",
            "CREATE TABLE raises (item integer PRIMARY KEY, amount integer)",
            "INSERT INTO raises VALUES (1, 5), (3, 7)",
            "CREATE VIEW shown AS SELECT id AS number, label AS title, price FROM items WHERE NOT hidden",
        ],
    );
    session
}

#[test]
fn a_joined_update_and_delete_change_the_table_under_a_view() {
    let store = MemoryStore::default();
    let mut session = shop(&store);
    assert_eq!(
        rows(
            &mut session,
            "UPDATE shown s SET price = s.price + r.amount FROM raises r WHERE r.item = s.number RETURNING s.*, amount",
        ),
        ["1|a|15|5"]
    );
    assert_eq!(
        rows(&mut session, "SELECT id, price FROM items ORDER BY id"),
        ["1|15", "2|20", "3|30"]
    );
    run(
        &mut session,
        &["CREATE VIEW cheap AS SELECT number AS n, price AS cost FROM shown WHERE price < 100"],
    );
    assert_eq!(
        rows(
            &mut session,
            "UPDATE cheap SET cost = amount FROM raises WHERE item = n RETURNING n, cost, item",
        ),
        ["1|5|1"]
    );
    assert_eq!(
        rows(
            &mut session,
            "DELETE FROM cheap USING raises WHERE item = n RETURNING cost"
        ),
        ["5"]
    );
    assert_eq!(one(&mut session, "SELECT count(*) FROM items"), "2");
    assert_eq!(
        state(
            &mut session,
            "UPDATE shown SET price = 1 FROM raises WHERE hidden"
        ),
        "42703"
    );
}

#[test]
fn a_joined_update_of_a_view_meets_its_check_option_and_its_triggers() {
    let store = MemoryStore::default();
    let mut session = shop(&store);
    run(
        &mut session,
        &["CREATE VIEW cheap AS SELECT id, price FROM items WHERE price < 25 WITH CHECK OPTION"],
    );
    assert_eq!(
        state(
            &mut session,
            "UPDATE cheap SET price = 500 FROM raises WHERE item = id"
        ),
        "44000"
    );
    run(
        &mut session,
        &[
            "CREATE VIEW doubled AS SELECT id, price * 2 AS double FROM items",
            "CREATE FUNCTION halve() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             UPDATE items SET price = NEW.double / 2 WHERE id = NEW.id; RETURN NEW; END $$",
            "CREATE TRIGGER halve INSTEAD OF UPDATE ON doubled FOR EACH ROW EXECUTE FUNCTION halve()",
        ],
    );
    assert_eq!(
        rows(
            &mut session,
            "UPDATE doubled d SET double = double + 2 * r.amount FROM raises r WHERE r.item = d.id AND r.item = 1 \
             RETURNING d.id, d.double, r.amount",
        ),
        ["1|30|5"]
    );
    assert_eq!(
        one(&mut session, "SELECT price FROM items WHERE id = 1"),
        "15"
    );
}

#[test]
fn a_view_gives_its_own_defaults_before_those_of_its_table() {
    let store = MemoryStore::default();
    let mut session = shop(&store);
    run(
        &mut session,
        &[
            "ALTER VIEW shown ALTER COLUMN title SET DEFAULT 'new'",
            "ALTER TABLE shown ALTER price SET DEFAULT 1 + 1",
            "INSERT INTO shown (number) VALUES (10)",
            "INSERT INTO shown VALUES (11, DEFAULT, 9)",
            "INSERT INTO shown (number) SELECT 12",
        ],
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT * FROM shown WHERE number >= 10 ORDER BY number"
        ),
        ["10|new|2", "11|new|9", "12|new|2"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT column_name, column_default FROM information_schema.columns \
             WHERE table_name = 'shown' AND column_default IS NOT NULL ORDER BY ordinal_position",
        ),
        ["title|'new'", "price|1 + 1"]
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT count(*) FROM pg_attrdef WHERE adrelid = 'shown'::regclass",
        ),
        "2"
    );
    run(
        &mut session,
        &[
            "ALTER VIEW shown ALTER COLUMN title DROP DEFAULT",
            "INSERT INTO shown (number) VALUES (13)",
        ],
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT title IS NULL FROM shown WHERE number = 13"
        ),
        "t"
    );
    assert_eq!(
        state(
            &mut session,
            "ALTER VIEW shown ALTER COLUMN nosuch SET DEFAULT 1"
        ),
        "42703"
    );
}

fn policies(store: &MemoryStore) {
    let mut admin = Session::new(store);
    run(
        &mut admin,
        &[
            "CREATE TABLE notes (id integer PRIMARY KEY, owner text, body text)",
            "INSERT INTO notes VALUES (1, 'ada', 'a1'), (2, 'grace', 'g1')",
            "CREATE USER ada LOGIN",
            "CREATE VIEW mine WITH (security_invoker) AS SELECT id, owner, body FROM notes",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON notes, mine TO ada",
            "ALTER TABLE notes ENABLE ROW LEVEL SECURITY",
            "CREATE POLICY own ON notes USING (owner = current_user)",
        ],
    );
}

#[test]
fn an_invoker_view_changes_only_the_rows_the_roles_policies_let_through() {
    let store = MemoryStore::default();
    policies(&store);
    let mut ada = Session::new(&store);
    ada.identify_role("ada", "eggdb").unwrap();
    assert_eq!(
        rows(&mut ada, "UPDATE mine SET body = 'x' RETURNING id"),
        ["1"]
    );
    for sql in [
        "UPDATE mine SET owner = 'grace'",
        "INSERT INTO mine VALUES (3, 'grace', 'g2')",
        "INSERT INTO mine VALUES (2, 'ada', 'taken') ON CONFLICT (id) DO UPDATE SET body = 'taken'",
        "MERGE INTO mine m USING (VALUES (1)) v(id) ON m.id = v.id WHEN MATCHED THEN UPDATE SET owner = 'grace'",
    ] {
        assert_eq!(state(&mut ada, sql), "42501", "{sql}");
    }
    run(&mut ada, &["INSERT INTO mine VALUES (4, 'ada', 'a4')"]);
    assert_eq!(
        rows(
            &mut ada,
            "DELETE FROM mine USING (VALUES (1), (2)) v(n) WHERE id = n RETURNING id",
        ),
        ["1"]
    );
    let mut admin = Session::new(&store);
    assert_eq!(
        rows(&mut admin, "SELECT * FROM notes ORDER BY id"),
        ["2|grace|g1", "4|ada|a4"]
    );
}

#[test]
fn on_conflict_do_update_meets_the_policies_of_every_row_it_touches() {
    let store = MemoryStore::default();
    policies(&store);
    let mut ada = Session::new(&store);
    ada.identify_role("ada", "eggdb").unwrap();
    let upsert = |id: i32, owner: &str, change: &str| {
        format!(
            "INSERT INTO notes VALUES ({id}, '{owner}', 'n') ON CONFLICT (id) DO UPDATE SET {change}"
        )
    };
    run(
        &mut ada,
        &[
            &upsert(1, "ada", "body = excluded.body"),
            &upsert(5, "ada", "body = 'never'"),
        ],
    );
    for sql in [
        upsert(2, "ada", "body = 'taken'"),
        upsert(1, "grace", "body = 'x'"),
        upsert(1, "ada", "owner = 'grace'"),
    ] {
        assert_eq!(state(&mut ada, &sql), "42501", "{sql}");
    }
    assert_eq!(
        rows(&mut ada, "SELECT id, body FROM notes ORDER BY id"),
        ["1|n", "5|n"]
    );
}

#[test]
fn restrict_refuses_what_no_action_lets_a_statement_put_back() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE p (id integer PRIMARY KEY)",
            "INSERT INTO p VALUES (1), (2)",
            "CREATE TABLE c (p integer REFERENCES p)",
            "INSERT INTO c VALUES (1), (2)",
            "UPDATE p SET id = 3 - id",
            "CREATE TABLE r (p integer REFERENCES p ON UPDATE RESTRICT ON DELETE RESTRICT)",
            "INSERT INTO r VALUES (1)",
        ],
    );
    assert_eq!(state(&mut session, "UPDATE p SET id = 3 - id"), "23001");
    assert_eq!(state(&mut session, "DELETE FROM p WHERE id = 1"), "23001");
    assert_eq!(state(&mut session, "DELETE FROM p WHERE id = 2"), "23503");
}

#[test]
fn jsonb_sorts_and_compares_as_postgresql_orders_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE j (id integer PRIMARY KEY, v jsonb)",
            "INSERT INTO j VALUES (1, '{\"a\": 1}'), (2, '[0, 0]'), (3, '[9]'), (4, 'true'), (5, 'false'), \
             (6, '10'), (7, '9'), (8, '\"b\"'), (9, '\"ab\"'), (10, 'null'), (11, '[]'), (12, '{}'), (13, '{\"a\": 0, \"b\": 0}')",
            "CREATE INDEX j_v ON j (v)",
        ],
    );
    assert_eq!(
        rows(&mut session, "SELECT id FROM j ORDER BY v"),
        [
            "11", "10", "9", "8", "7", "6", "5", "4", "3", "2", "12", "1", "13"
        ]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT id FROM j WHERE v > '9' AND v < '[1]' ORDER BY v"
        ),
        ["6", "5", "4"]
    );
    assert_eq!(one(&mut session, "SELECT id FROM j WHERE v = '10.0'"), "6");
}

#[test]
fn serial_and_identity_columns_number_as_their_sequence_does() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE s (id serial PRIMARY KEY, name text)",
            "INSERT INTO s (name) VALUES ('a'), ('b')",
            "INSERT INTO s VALUES (0, 'zero')",
            "DELETE FROM s WHERE id = 2",
            "INSERT INTO s (name) VALUES ('c')",
            "CREATE TABLE k (code text PRIMARY KEY, n integer GENERATED ALWAYS AS IDENTITY)",
            "INSERT INTO k (code) VALUES ('x'), ('y')",
            "CREATE TEMP TABLE t (n serial, name text)",
            "INSERT INTO t (name) VALUES ('p'), ('q')",
        ],
    );
    assert_eq!(
        rows(&mut session, "SELECT id FROM s ORDER BY id"),
        ["0", "1", "3"]
    );
    assert_eq!(
        state(&mut session, "INSERT INTO s VALUES (NULL, 'none')"),
        "23502"
    );
    assert_eq!(
        rows(&mut session, "SELECT code, n FROM k ORDER BY n"),
        ["x|1", "y|2"]
    );
    assert_eq!(
        rows(&mut session, "SELECT n, name FROM t ORDER BY n"),
        ["1|p", "2|q"]
    );
    assert_eq!(
        one(&mut session, "SELECT pg_get_serial_sequence('s', 'id')"),
        "public.s_id_seq"
    );
}

#[test]
fn a_subquery_reads_the_merged_column_of_a_full_join() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(
        rows(
            &mut session,
            "SELECT (SELECT max(v) FROM (VALUES (id * 10)) x(v)) FROM (VALUES (1)) a(id) \
             FULL JOIN (VALUES (2)) b(id) USING (id) ORDER BY 1",
        ),
        ["10", "20"]
    );
}

#[test]
fn a_lateral_item_after_a_comma_and_an_outer_join_joins_a_write() {
    let store = MemoryStore::default();
    let mut session = shop(&store);
    run(
        &mut session,
        &[
            "UPDATE items i SET price = g FROM raises a RIGHT JOIN (VALUES (1), (9)) b(n) ON a.item = b.n, \
             LATERAL (SELECT i.id * 100 + coalesce(b.n, 0) AS g) l WHERE i.id = a.item",
        ],
    );
    assert_eq!(
        rows(&mut session, "SELECT id, price FROM items ORDER BY id"),
        ["1|101", "2|20", "3|30"]
    );
}

#[test]
fn renaming_one_of_several_functions_rewrites_only_its_own_calls() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE FUNCTION f(integer) RETURNS integer IMMUTABLE LANGUAGE sql AS 'SELECT $1 + 1'",
            "CREATE FUNCTION f(text) RETURNS integer IMMUTABLE LANGUAGE sql AS 'SELECT length($1)'",
            "CREATE TABLE t (a integer, b text, CHECK (f(a) > 0), CHECK (f(b) < 9))",
            "ALTER FUNCTION f(integer) RENAME TO g",
            "DROP FUNCTION IF EXISTS nosuch()",
            "INSERT INTO t VALUES (1, 'x')",
        ],
    );
    assert_eq!(
        state(&mut session, "INSERT INTO t VALUES (-5, 'x')"),
        "23514"
    );
    assert_eq!(
        state(&mut session, "INSERT INTO t VALUES (1, 'far too long')"),
        "23514"
    );
}

#[test]
fn copy_freeze_needs_a_table_made_or_emptied_in_the_block() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, &["CREATE TABLE t (a integer)"]);
    assert_eq!(
        state(&mut session, "COPY t FROM STDIN WITH (FREEZE)"),
        "55000"
    );
    run(&mut session, &["BEGIN", "TRUNCATE t"]);
    assert_ne!(
        state(&mut session, "COPY t FROM STDIN WITH (FREEZE)"),
        "55000"
    );
    run(&mut session, &["ROLLBACK", "BEGIN"]);
    assert_eq!(
        state(&mut session, "COPY t FROM STDIN WITH (FREEZE)"),
        "55000"
    );
}
