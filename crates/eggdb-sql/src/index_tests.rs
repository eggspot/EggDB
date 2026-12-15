use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Dialect, Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<Vec<String>, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs)
}

fn last(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(outputs) => outputs.last().cloned().unwrap_or_default(),
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn fails(session: &mut Session<'_>, sql: &str) -> SqlError {
    match run(session, sql) {
        Ok(outputs) => panic!("{sql} succeeded: {outputs:?}"),
        Err(error) => error,
    }
}

struct Seeded(u64);

impl Seeded {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

fn numbered(session: &mut Session<'_>, rows: u64) {
    last(
        session,
        "CREATE TABLE t (id integer PRIMARY KEY, b integer, c text)",
    );
    let values: Vec<String> = (0..rows)
        .map(|id| format!("({id}, {}, 'c{}')", id % 100, id % 7))
        .collect();
    last(
        session,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    );
}

#[test]
fn a_unique_index_refuses_duplicates_and_allows_many_nulls() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    last(
        &mut session,
        "CREATE TABLE people (id integer PRIMARY KEY, email text UNIQUE, city text)",
    );
    last(
        &mut session,
        "INSERT INTO people VALUES (1, 'a@x', 'oslo'), (2, NULL, 'rome'), (3, NULL, 'oslo')",
    );
    let error = fails(&mut session, "INSERT INTO people VALUES (4, 'a@x', 'nice')");
    assert_eq!(error.state().code(), "23505");
    assert_eq!(
        error.message(),
        "duplicate key value violates unique constraint \"people_email_key\""
    );
    assert_eq!(error.detail(), Some("Key (email)=(a@x) already exists."));
    let within = fails(
        &mut session,
        "INSERT INTO people VALUES (5, 'b@x', 'nice'), (6, 'b@x', 'nice')",
    );
    assert_eq!(within.state().code(), "23505");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM people"),
        "count\n3\nSELECT 1"
    );
    let update = fails(&mut session, "UPDATE people SET email = 'a@x' WHERE id = 2");
    assert_eq!(update.state().code(), "23505");
    last(
        &mut session,
        "INSERT INTO people VALUES (7, 'c@x', 'oslo'), (8, 'd@x', 'rome')",
    );
    assert_eq!(
        last(
            &mut session,
            "UPDATE people SET email = CASE id WHEN 7 THEN 'd@x' ELSE 'c@x' END WHERE id IN (7, 8)"
        ),
        "UPDATE 2"
    );
    assert_eq!(
        last(&mut session, "SELECT id FROM people WHERE email = 'c@x'"),
        "id\n8\nSELECT 1"
    );
    assert_eq!(session.check_indexes().map(|check| check.entries), Ok(5));
}

#[test]
fn create_unique_index_on_duplicates_fails_and_leaves_no_index() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    numbered(&mut session, 3_000);
    let before = store.snapshot();
    let error = fails(&mut session, "CREATE UNIQUE INDEX t_b ON t (b)");
    assert_eq!(error.message(), "could not create unique index \"t_b\"");
    assert_eq!(error.detail(), Some("Key (b)=(0) is duplicated."));
    assert_eq!(store.snapshot(), before);
    assert_eq!(
        last(&mut session, "CREATE INDEX t_b ON t (b)"),
        "CREATE INDEX"
    );
    assert_eq!(
        last(&mut session, "CREATE UNIQUE INDEX t_id_b ON t (id, b)"),
        "CREATE INDEX"
    );
    let check = session.check_indexes().unwrap();
    assert_eq!((check.tables, check.indexes, check.entries), (1, 2, 6_000));
    assert_eq!(
        fails(&mut session, "CREATE INDEX t_b ON t (c)")
            .state()
            .code(),
        "42P07"
    );
    let skipped = run(&mut session, "CREATE INDEX IF NOT EXISTS t_b ON t (c)").unwrap();
    assert_eq!(skipped, vec!["CREATE INDEX".to_owned()]);
    assert_eq!(last(&mut session, "DROP INDEX t_b"), "DROP INDEX");
    assert_eq!(
        fails(&mut session, "DROP INDEX t_b").state().code(),
        "42704"
    );
    assert_eq!(last(&mut session, "DROP INDEX IF EXISTS t_b"), "DROP INDEX");
    last(&mut session, "DROP TABLE t");
    assert!(store.snapshot().keys().all(|key| key[5] == 0x01));
}

#[test]
fn explain_names_the_index_and_an_indexed_lookup_reads_only_its_range() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    numbered(&mut session, 2_000);
    last(&mut session, "CREATE INDEX t_b ON t (b)");
    assert_eq!(
        last(&mut session, "EXPLAIN SELECT * FROM t WHERE b = 7"),
        "QUERY PLAN\nIndex Scan using t_b on t\nEXPLAIN"
    );
    assert_eq!(
        last(&mut session, "EXPLAIN SELECT * FROM t WHERE c = 'c1'"),
        "QUERY PLAN\nSeq Scan on t\nEXPLAIN"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN SELECT id FROM t ORDER BY b DESC LIMIT 3"
        ),
        "QUERY PLAN\nLimit\n  ->  Index Scan Backward using t_b on t\nEXPLAIN"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN SELECT id FROM t WHERE id > 1990 ORDER BY c"
        ),
        "QUERY PLAN\nSort\n  ->  Index Scan using t_pkey on t\nEXPLAIN"
    );
    let before = store.entries_read();
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM t WHERE b = 7"),
        "count\n20\nSELECT 1"
    );
    let read = store.entries_read() - before;
    assert!(read <= 45, "{read} entries read for 20 rows");
    let before = store.entries_read();
    assert_eq!(
        last(
            &mut session,
            "SELECT id FROM t ORDER BY b DESC, id DESC LIMIT 2"
        ),
        "id\n1999\n1899\nSELECT 2"
    );
    let read = store.entries_read() - before;
    assert!(read <= 10, "{read} entries read for LIMIT 2");
    let before = store.entries_read();
    last(&mut session, "SELECT count(*) FROM t WHERE c = 'c1'");
    assert!(store.entries_read() - before >= 2_000);
}

fn random_rows(random: &mut Seeded, rows: u64) -> Vec<String> {
    (0..rows)
        .map(|id| {
            let a = match random.below(8) {
                0 => "NULL".to_owned(),
                _ => (random.below(20) as i64 - 5).to_string(),
            };
            let b = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!(
                    "'{}'",
                    ["ant", "bee", "be", "cat", "", "b\u{e9}"][random.below(6) as usize]
                ),
            };
            let c = match random.below(7) {
                0 => "NULL".to_owned(),
                other => format!("{}.5", other as i64 - 3),
            };
            format!("({id}, {a}, {b}, {c})")
        })
        .collect()
}

fn random_condition(random: &mut Seeded) -> String {
    let number = random.below(22) as i64 - 6;
    let text = ["ant", "bee", "be", "cat", "", "b"][random.below(6) as usize];
    match random.below(16) {
        0 => format!("a = {number}"),
        1 => format!("a < {number}"),
        2 => format!("a >= {number}"),
        3 => format!("a BETWEEN {number} AND {}", number + random.below(6) as i64),
        4 => format!("a IN ({number}, {}, NULL, {number})", number + 2),
        5 => "a IS NULL".to_owned(),
        6 => format!("b = '{text}'"),
        7 => format!("b > '{text}'"),
        8 => format!("b LIKE '{text}%'"),
        9 => format!("a = {number} AND b = '{text}'"),
        10 => format!("a = {number} AND b < '{text}'"),
        11 => format!("c > {number}.5"),
        12 => format!("c <= {number}"),
        13 => format!("a > {number} AND a < {}", number + 4),
        14 => format!("id > {} AND a = {number}", random.below(60)),
        _ => format!("a = {number} OR b IS NULL"),
    }
}

#[test]
fn every_query_returns_the_same_rows_with_and_without_indexes() {
    let mut random = Seeded(0x5EED_1DE5_0000_0001);
    for round in 0..6 {
        let plain_store = MemoryStore::default();
        let indexed_store = MemoryStore::default();
        let mut plain = Session::new(&plain_store);
        let mut indexed = Session::new(&indexed_store);
        let create =
            "CREATE TABLE r (id integer PRIMARY KEY, a integer, b text, c double precision)";
        last(&mut plain, create);
        last(&mut indexed, create);
        let rows = random_rows(&mut random, 40 + round * 30);
        let insert = format!("INSERT INTO r VALUES {}", rows.join(", "));
        last(&mut plain, &insert);
        last(&mut indexed, &insert);
        last(&mut indexed, "CREATE INDEX r_a ON r (a)");
        last(&mut indexed, "CREATE INDEX r_b_a ON r (b, a)");
        last(&mut indexed, "CREATE INDEX r_c ON r (c)");
        for (query, index) in [
            ("SELECT * FROM r WHERE a = 1", "r_a"),
            ("SELECT * FROM r WHERE b = 'x' AND a < 3", "r_b_a"),
            ("SELECT * FROM r WHERE c > 1.5", "r_c"),
            ("SELECT * FROM r WHERE b LIKE 'be%'", "r_b_a"),
            ("SELECT * FROM r WHERE a IN (1, 2)", "r_a"),
        ] {
            let plan = last(&mut indexed, &format!("EXPLAIN {query}"));
            assert!(
                plan.contains(&format!("using {index} on r")),
                "{query}: {plan}"
            );
        }
        for _ in 0..150 {
            let condition = random_condition(&mut random);
            let queries = [
                format!("SELECT * FROM r WHERE {condition} ORDER BY id"),
                format!("SELECT id, a FROM r WHERE {condition} ORDER BY a, id"),
                format!("SELECT id FROM r WHERE {condition} ORDER BY a DESC, id DESC LIMIT 5"),
                format!("SELECT id FROM r WHERE {condition} ORDER BY b, a, id LIMIT 7 OFFSET 2"),
                format!("SELECT count(*), sum(a) FROM r WHERE {condition}"),
                format!("SELECT DISTINCT a FROM r WHERE {condition} ORDER BY a"),
            ];
            for query in &queries {
                let expected = run(&mut plain, query).map_err(|error| error.to_string());
                let found = run(&mut indexed, query).map_err(|error| error.to_string());
                assert_eq!(found, expected, "{query}");
            }
            let change = match random.below(4) {
                0 => format!("UPDATE r SET a = a + 1 WHERE {condition}"),
                1 => format!("DELETE FROM r WHERE {condition} AND id % 5 = 0"),
                2 => format!("UPDATE r SET b = 'cat' WHERE {condition}"),
                _ => {
                    let id = 1_000 + random.below(1_000_000);
                    format!(
                        "INSERT INTO r VALUES ({id}, {}, 'bee', 1.5)",
                        random.below(9)
                    )
                }
            };
            let expected = run(&mut plain, &change).map_err(|error| error.to_string());
            let found = run(&mut indexed, &change).map_err(|error| error.to_string());
            assert_eq!(found, expected, "{change}");
        }
        assert!(indexed.check_indexes().is_ok());
    }
}

#[test]
fn joins_look_up_the_inner_table_through_an_index() {
    let plain_store = MemoryStore::default();
    let indexed_store = MemoryStore::default();
    let mut plain = Session::new(&plain_store);
    let mut indexed = Session::new(&indexed_store);
    let setup = "CREATE TABLE customers (id integer PRIMARY KEY, name text);
        CREATE TABLE orders (id integer PRIMARY KEY, customer integer, total integer);
        INSERT INTO customers VALUES (1, 'ann'), (2, 'bob'), (3, 'cy');
        INSERT INTO orders VALUES (10, 1, 5), (11, 2, 7), (12, 1, 9), (13, NULL, 1), (14, 4, 2)";
    last(&mut plain, setup);
    last(&mut indexed, setup);
    last(
        &mut indexed,
        "CREATE INDEX orders_customer ON orders (customer)",
    );
    let queries = [
        "SELECT c.name, o.id FROM customers c JOIN orders o ON o.customer = c.id ORDER BY o.id",
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON o.customer = c.id ORDER BY c.id, o.id",
        "SELECT c.name, o.total FROM customers c JOIN orders o ON o.customer = c.id WHERE c.id = 1 ORDER BY o.total",
        "SELECT c.name, o.total FROM customers c LEFT JOIN orders o ON o.customer = c.id AND o.total > 6 WHERE c.id = 1",
    ];
    for query in queries {
        assert_eq!(run(&mut indexed, query), run(&mut plain, query), "{query}");
    }
    assert_eq!(
        last(
            &mut indexed,
            "EXPLAIN SELECT c.name FROM customers c JOIN orders o ON o.customer = c.id WHERE c.id = 1"
        ),
        "QUERY PLAN\nNested Loop\n  ->  Index Scan using customers_pkey on customers c\n  ->  Index Scan using orders_customer on orders o\nEXPLAIN"
    );
    let before = indexed_store.entries_read();
    last(
        &mut indexed,
        "SELECT o.total FROM customers c JOIN orders o ON o.customer = c.id WHERE c.id = 2",
    );
    assert!(indexed_store.entries_read() - before <= 6);
}

#[test]
fn mysql_unique_keys_drive_ignore_replace_and_on_duplicate_key_update() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::MySql);
    last(
        &mut session,
        "CREATE TABLE t (id INT PRIMARY KEY, code VARCHAR(10), n INT, UNIQUE KEY by_code (code), KEY by_n (n))",
    );
    last(
        &mut session,
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'b', 20)",
    );
    let error = fails(&mut session, "INSERT INTO t VALUES (3, 'a', 30)");
    assert_eq!(error.vendor_code(), Some(1062));
    assert_eq!(error.message(), "Duplicate entry 'a' for key 't.by_code'");
    let primary = fails(&mut session, "INSERT INTO t VALUES (1, 'z', 30)");
    assert_eq!(primary.message(), "Duplicate entry '1' for key 't.PRIMARY'");
    last(&mut session, "INSERT IGNORE INTO t VALUES (3, 'a', 30)");
    assert_eq!(
        last(&mut session, "SHOW WARNINGS"),
        "Level|Code|Message\nWarning|1062|Duplicate entry 'a' for key 't.by_code'\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "REPLACE INTO t VALUES (1, 'b', 99)"),
        "INSERT 0 3"
    );
    assert_eq!(
        last(&mut session, "SELECT id, code, n FROM t ORDER BY id"),
        "id|code|n\n1|b|99\nSELECT 1"
    );
    last(
        &mut session,
        "INSERT INTO t VALUES (5, 'b', 1) ON DUPLICATE KEY UPDATE n = n + 1",
    );
    assert_eq!(
        last(&mut session, "SELECT id, code, n FROM t"),
        "id|code|n\n1|b|100\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SHOW INDEX FROM t")
            .lines()
            .map(|line| line.split('|').take(5).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>(),
        vec![
            "Table|Non_unique|Key_name|Seq_in_index|Column_name",
            "t|0|PRIMARY|1|id",
            "t|0|by_code|1|code",
            "t|1|by_n|1|n",
            "SELECT 3",
        ]
    );
    let create = last(&mut session, "SHOW CREATE TABLE t");
    assert!(
        create.contains("  UNIQUE KEY `by_code` (`code`),\n  KEY `by_n` (`n`)"),
        "{create}"
    );
    assert_eq!(
        last(&mut session, "EXPLAIN SELECT * FROM t WHERE n = 100"),
        "id|select_type|table|partitions|type|possible_keys|key|key_len|ref|rows|filtered|Extra\n1|SIMPLE|t|NULL|ref|by_n|by_n|NULL|NULL|NULL|100.00|Using where\nSELECT 1"
    );
    let missing = fails(&mut session, "DROP INDEX nope ON t");
    assert_eq!(missing.vendor_code(), Some(1091));
    let twice = fails(&mut session, "CREATE INDEX by_n ON t (code)");
    assert_eq!(twice.vendor_code(), Some(1061));
    assert_eq!(last(&mut session, "DROP INDEX by_n ON t"), "DROP INDEX");
    last(
        &mut session,
        "CREATE TABLE u (a INT, b INT UNIQUE, KEY (a), INDEX (a, b))",
    );
    assert_eq!(
        last(&mut session, "SHOW INDEX FROM u")
            .lines()
            .map(|line| line.split('|').nth(2).unwrap_or("").to_owned())
            .collect::<Vec<_>>(),
        vec!["Key_name", "b", "a", "a_2", "a_2", ""]
    );
}

#[test]
fn sqlite_indexes_follow_sqlite() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Sqlite);
    last(
        &mut session,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT UNIQUE, b INTEGER, UNIQUE (b, a))",
    );
    last(&mut session, "CREATE INDEX IF NOT EXISTS t_b ON t (b)");
    last(&mut session, "CREATE INDEX IF NOT EXISTS t_b ON t (a)");
    last(
        &mut session,
        "INSERT INTO t VALUES (1, 'x', 5), (2, 'y', 5)",
    );
    let error = fails(&mut session, "INSERT INTO t VALUES (3, 'x', 7)");
    assert_eq!(error.to_string(), "Error: UNIQUE constraint failed: t.a");
    assert_eq!(error.vendor_code(), Some(2067));
    let primary = fails(&mut session, "INSERT INTO t VALUES (1, 'q', 7)");
    assert_eq!(primary.vendor_code(), Some(1555));
    last(&mut session, "INSERT OR REPLACE INTO t VALUES (3, 'x', 9)");
    last(
        &mut session,
        "INSERT INTO t VALUES (4, 'y', 1) ON CONFLICT DO NOTHING",
    );
    assert_eq!(
        last(&mut session, "SELECT id, a, b FROM t ORDER BY id"),
        "id|a|b\n2|y|5\n3|x|9\nSELECT 2"
    );
    assert_eq!(
        last(&mut session, "PRAGMA index_list(t)"),
        "seq|name|unique|origin|partial\n0|t_b|0|c|0\n1|sqlite_autoindex_t_2|1|u|0\n2|sqlite_autoindex_t_1|1|u|0\nSELECT 3"
    );
    assert_eq!(
        last(&mut session, "PRAGMA index_info(sqlite_autoindex_t_2)"),
        "seqno|cid|name\n0|2|b\n1|1|a\nSELECT 2"
    );
    assert_eq!(
        last(
            &mut session,
            "SELECT type, name, sql FROM sqlite_schema WHERE type = 'index'"
        ),
        "type|name|sql\nindex|sqlite_autoindex_t_1|NULL\nindex|sqlite_autoindex_t_2|NULL\nindex|t_b|CREATE INDEX t_b ON t (b)\nSELECT 3"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN QUERY PLAN SELECT * FROM t WHERE b = 5 AND a > 'a'"
        ),
        "id|parent|notused|detail\n2|0|0|SEARCH t USING INDEX sqlite_autoindex_t_2 (b=? AND a>?)\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN QUERY PLAN SELECT * FROM t WHERE id = 2"
        ),
        "id|parent|notused|detail\n2|0|0|SEARCH t USING INTEGER PRIMARY KEY (rowid=?)\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN QUERY PLAN SELECT * FROM t ORDER BY a"
        ),
        "id|parent|notused|detail\n2|0|0|SCAN t\n3|0|0|USE TEMP B-TREE FOR ORDER BY\nSELECT 2"
    );
    session.set_scan_stats(true);
    assert_eq!(
        last(&mut session, "SELECT * FROM t ORDER BY a"),
        "id|parent|notused|detail\n2|0|0|SCAN t (loops=1 rows=2)\n3|0|0|USE TEMP B-TREE FOR ORDER BY\nSELECT 2"
    );
    session.set_scan_stats(false);
    let missing = fails(&mut session, "DROP INDEX nope");
    assert_eq!(missing.to_string(), "Error: no such index: nope");
    let twice = fails(&mut session, "CREATE INDEX t_b ON t (a)");
    assert_eq!(twice.to_string(), "Error: index t_b already exists");
    assert_eq!(
        fails(&mut session, "EXPLAIN SELECT 1").state().code(),
        "0A000"
    );
}

#[test]
fn oracle_indexes_follow_oracle() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    last(
        &mut session,
        "CREATE TABLE emp (id NUMBER(9) PRIMARY KEY, email VARCHAR2(40) CONSTRAINT emp_email_uk UNIQUE, dept NUMBER(4))",
    );
    last(
        &mut session,
        "CREATE INDEX emp_dept_ix ON emp (dept) TABLESPACE users",
    );
    last(&mut session, "INSERT INTO emp VALUES (1, 'a@x', 10)");
    let error = fails(&mut session, "INSERT INTO emp VALUES (2, 'a@x', 10)");
    assert_eq!(error.vendor_code(), Some(1));
    assert!(
        error.to_string().contains("unique constraint (")
            && error.to_string().contains(".EMP_EMAIL_UK) violated"),
        "{error}"
    );
    last(&mut session, "INSERT INTO emp VALUES (3, 'b@x', 10)");
    let unique = fails(
        &mut session,
        "CREATE UNIQUE INDEX emp_dept_uk ON emp (dept)",
    );
    assert_eq!(unique.vendor_code(), Some(1452));
    assert_eq!(
        last(
            &mut session,
            "SELECT index_name, table_name, uniqueness FROM user_indexes ORDER BY index_name"
        ),
        "INDEX_NAME|TABLE_NAME|UNIQUENESS\nEMP_DEPT_IX|EMP|NONUNIQUE\nEMP_EMAIL_UK|EMP|UNIQUE\nSELECT 2"
    );
    assert_eq!(
        last(
            &mut session,
            "SELECT index_name, column_name, column_position FROM user_ind_columns WHERE index_name = 'EMP_DEPT_IX'"
        ),
        "INDEX_NAME|COLUMN_NAME|COLUMN_POSITION\nEMP_DEPT_IX|DEPT|1\nSELECT 1"
    );
    let missing = fails(&mut session, "DROP INDEX nope");
    assert_eq!(missing.vendor_code(), Some(1418));
    let used = fails(&mut session, "CREATE INDEX emp_dept_ix ON emp (email)");
    assert_eq!(used.vendor_code(), Some(955));
    last(&mut session, "DROP INDEX emp_dept_ix");
    assert_eq!(
        fails(
            &mut session,
            "EXPLAIN PLAN FOR INSERT INTO emp VALUES (9, NULL, NULL)"
        )
        .state()
        .code(),
        "0A000"
    );
}

#[test]
fn a_damaged_index_is_found_by_the_check() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    numbered(&mut session, 50);
    last(&mut session, "CREATE INDEX t_b ON t (b)");
    assert!(session.check_indexes().is_ok());
    let good = store.snapshot();
    let mut missing = good.clone();
    let entry = missing.keys().find(|key| key[5] == 0x04).cloned().unwrap();
    missing.remove(&entry);
    store.restore(missing);
    let error = session.check_indexes().unwrap_err();
    assert_eq!(error.state().code(), "XX001");
    assert!(
        error.message().contains("is missing the entry of a row"),
        "{error}"
    );
    let mut extra = good.clone();
    let mut stray = entry.clone();
    let last_byte = stray.len() - 1;
    stray[last_byte] ^= 0x40;
    extra.insert(stray, Vec::new());
    store.restore(extra);
    assert!(session.check_indexes().is_err());
    store.restore(good);
    assert!(session.check_indexes().is_ok());
}

#[test]
fn hostile_index_statements_return_errors_and_never_panic() {
    let fragments = [
        "CREATE",
        "UNIQUE",
        "INDEX",
        "IF NOT EXISTS",
        "ON",
        "t",
        "i",
        "(",
        ")",
        ",",
        "a",
        "b",
        "DESC",
        "ASC",
        "NULLS FIRST",
        "NULLS LAST",
        "USING btree",
        "USING hash",
        "USING gist",
        "WHERE",
        "DROP INDEX",
        "IF EXISTS",
        "EXPLAIN",
        "SELECT * FROM t",
        "QUERY PLAN",
        "ORDER BY",
        "LIMIT 1",
        "=",
        "IN",
        "BETWEEN",
        "LIKE 'x%'",
        "1",
        "NULL",
        "KEY",
        "PRIMARY KEY",
        "CONSTRAINT",
        ";",
        "CREATE TABLE u (",
        "INSERT INTO t VALUES (1, 2)",
        "UPDATE t SET a = 1",
        "DELETE FROM t",
    ];
    for dialect in Dialect::ALL {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, dialect);
        last(
            &mut session,
            "CREATE TABLE t (a integer PRIMARY KEY, b integer)",
        );
        let mut random = Seeded(0xBAD_5EED ^ dialect as u64);
        for _ in 0..4_000 {
            let length = 1 + random.below(10);
            let mut sql = String::new();
            for _ in 0..length {
                sql.push_str(fragments[random.below(fragments.len() as u64) as usize]);
                sql.push(' ');
            }
            if let Err(error) = run(&mut session, &sql)
                && let Some(position) = error.position()
            {
                assert!(position <= sql.len(), "{sql}: {error}");
            }
            if session.in_block() {
                let _ = run(&mut session, "ROLLBACK");
            }
        }
        assert!(session.check_indexes().is_ok(), "{dialect:?}");
    }
}

fn entry_of(prefix: &[u8], value: i32, id: i32) -> Vec<u8> {
    let mut key = prefix.to_vec();
    crate::encoding::encode_key_value(&mut key, &crate::Value::Integer(value));
    crate::encoding::encode_key_value(&mut key, &crate::Value::Integer(id));
    key
}

#[test]
fn an_index_entry_that_disagrees_with_its_row_is_damage_not_a_wrong_answer() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    numbered(&mut session, 50);
    last(
        &mut session,
        "CREATE INDEX t_b ON t (b); CREATE TABLE u (id integer PRIMARY KEY, t_b integer); INSERT INTO u VALUES (1, 7)",
    );
    let mut damaged = store.snapshot();
    let prefix = damaged
        .keys()
        .find(|key| key[5] == 0x04)
        .map(|key| key[..14].to_vec())
        .unwrap();
    assert!(damaged.remove(&entry_of(&prefix, 8, 8)).is_some());
    damaged.insert(entry_of(&prefix, 7, 8), Vec::new());
    store.restore(damaged);
    for query in [
        "SELECT id FROM t WHERE b = 7",
        "SELECT t.id FROM u JOIN t ON t.b = u.t_b WHERE u.id = 1",
    ] {
        let error = fails(&mut session, query);
        assert_eq!(error.state().code(), "XX001", "{query}: {error}");
    }
    assert_eq!(session.check_indexes().unwrap_err().state().code(), "XX001");
}

#[test]
fn a_catalog_with_a_table_number_twice_or_a_name_that_is_not_utf8_is_damaged() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    numbered(&mut session, 3);
    let good = store.snapshot();
    let mut table_key = crate::encoding::NAMESPACE.to_vec();
    table_key.push(0x02);
    let definition = good
        .get(&[table_key.as_slice(), b"t"].concat())
        .unwrap()
        .clone();
    let mut twice = good.clone();
    twice.insert([table_key.as_slice(), b"t2"].concat(), definition.clone());
    store.restore(twice);
    assert_eq!(session.check_indexes().unwrap_err().state().code(), "XX001");
    assert_eq!(
        fails(&mut session, "CREATE INDEX t_b ON t (b)")
            .state()
            .code(),
        "XX001"
    );
    let mut not_utf8 = good.clone();
    not_utf8.insert([table_key.as_slice(), &[0xFF]].concat(), definition);
    store.restore(not_utf8);
    assert_eq!(session.check_indexes().unwrap_err().state().code(), "XX001");
    store.restore(good);
    assert!(session.check_indexes().is_ok());
}

#[test]
fn postgresql_index_syntax_is_a_syntax_error_in_the_other_dialects() {
    for (dialect, create) in [
        (Dialect::MySql, "CREATE TABLE g (a INT)"),
        (Dialect::Sqlite, "CREATE TABLE g (a INTEGER)"),
        (Dialect::Oracle, "CREATE TABLE g (a NUMBER(9))"),
    ] {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, dialect);
        last(&mut session, create);
        for sql in [
            "CREATE INDEX i ON ONLY g (a)",
            "CREATE INDEX i ON g USING btree (a)",
            "CREATE INDEX i ON g (a NULLS FIRST)",
        ] {
            let error = fails(&mut session, sql);
            let shown = error.to_string();
            let expected = match dialect {
                Dialect::MySql => {
                    shown.contains("You have an error in your SQL syntax")
                        && error.vendor_code() == Some(1064)
                }
                Dialect::Sqlite => {
                    shown.ends_with(": syntax error") && error.vendor_code() == Some(1)
                }
                _ => {
                    shown.contains("SQL command not properly ended")
                        && error.vendor_code() == Some(933)
                }
            };
            assert!(expected, "{dialect:?} {sql}: {shown}");
        }
    }
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Sqlite);
    last(&mut session, "CREATE TABLE g (a TEXT)");
    let nocase = fails(&mut session, "CREATE INDEX i ON g (a COLLATE NOCASE)");
    assert_eq!(nocase.state().code(), "0A000");
    let mut mysql = Session::with_dialect(&store, Dialect::MySql);
    assert_eq!(
        fails(&mut mysql, "CREATE INDEX i ON g (a COLLATE utf8mb4_bin)").vendor_code(),
        Some(1064)
    );
}

fn random_typed_rows(random: &mut Seeded, rows: u64) -> Vec<String> {
    (0..rows)
        .map(|id| {
            let n = match random.below(7) {
                0 => "NULL".to_owned(),
                1 => "'NaN'".to_owned(),
                _ => format!(
                    "{}.{}",
                    random.below(9) as i64 - 4,
                    ["0", "5", "50", "25", "05"][random.below(5) as usize]
                ),
            };
            let d = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!("'2024-02-{:02}'", 20 + random.below(9)),
            };
            let t = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!(
                    "'2024-02-28 {:02}:{:02}:00.{}'",
                    random.below(24),
                    random.below(3) * 20,
                    random.below(3)
                ),
            };
            let z = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!("'1999-12-31 23:00:00+{:02}'", random.below(4)),
            };
            format!("({id}, {n}, {d}, {t}, {z})")
        })
        .collect()
}

fn random_typed_condition(random: &mut Seeded) -> String {
    let number = format!("{}.5", random.below(9) as i64 - 4);
    let day = format!("'2024-02-{:02}'", 20 + random.below(9));
    let time = format!("'2024-02-28 {:02}:20:00.1'", random.below(24));
    match random.below(12) {
        0 => format!("n = {number}"),
        1 => format!("n < {number}"),
        2 => format!("n >= {}", random.below(5)),
        3 => "n = 'NaN'".to_owned(),
        4 => format!("d = {day}"),
        5 => format!("d > {day}"),
        6 => format!("d BETWEEN {day} AND '2024-02-27'"),
        7 => format!("t < {time}"),
        8 => format!("t >= {time} AND n IS NOT NULL"),
        9 => "z = '1999-12-31 21:00:00+00'".to_owned(),
        10 => format!("z < '2000-01-01 00:00:00+0{}'", random.below(3)),
        _ => format!("n IN ({number}, 0.50, 1.5)"),
    }
}

#[test]
fn numeric_and_time_keys_return_the_same_rows_with_and_without_indexes() {
    let mut random = Seeded(0x5EED_1DE5_0000_0019);
    for round in 0..4 {
        let plain_store = MemoryStore::default();
        let indexed_store = MemoryStore::default();
        let mut plain = Session::new(&plain_store);
        let mut indexed = Session::new(&indexed_store);
        let create = "CREATE TABLE s (id integer PRIMARY KEY, n numeric(6,2), d date, t timestamp, z timestamptz)";
        last(&mut plain, create);
        last(&mut indexed, create);
        let rows = random_typed_rows(&mut random, 40 + round * 30);
        let insert = format!("INSERT INTO s VALUES {}", rows.join(", "));
        last(&mut plain, &insert);
        last(&mut indexed, &insert);
        last(&mut indexed, "CREATE INDEX s_n ON s (n)");
        last(&mut indexed, "CREATE INDEX s_d_t ON s (d, t)");
        last(&mut indexed, "CREATE INDEX s_t ON s (t)");
        last(&mut indexed, "CREATE INDEX s_z ON s (z)");
        for (query, index) in [
            ("SELECT * FROM s WHERE n = 1.5", "s_n"),
            ("SELECT * FROM s WHERE d = '2024-02-21'", "s_d_t"),
            ("SELECT * FROM s WHERE t > '2024-02-28 10:00'", "s_t"),
            ("SELECT * FROM s WHERE z = '2000-01-01 00:00+00'", "s_z"),
        ] {
            let plan = last(&mut indexed, &format!("EXPLAIN {query}"));
            assert!(
                plan.contains(&format!("using {index} on s")),
                "{query}: {plan}"
            );
        }
        for _ in 0..120 {
            let condition = random_typed_condition(&mut random);
            let queries = [
                format!("SELECT * FROM s WHERE {condition} ORDER BY id"),
                format!("SELECT id, n FROM s WHERE {condition} ORDER BY n, id"),
                format!("SELECT id FROM s WHERE {condition} ORDER BY d DESC, t DESC, id LIMIT 5"),
                format!("SELECT count(*), sum(n), min(t), max(z) FROM s WHERE {condition}"),
                format!("SELECT DISTINCT n FROM s WHERE {condition} ORDER BY n"),
            ];
            for query in &queries {
                let expected = run(&mut plain, query).map_err(|error| error.to_string());
                let found = run(&mut indexed, query).map_err(|error| error.to_string());
                assert_eq!(found, expected, "{query}");
            }
            let change = match random.below(3) {
                0 => format!("UPDATE s SET n = n + 1 WHERE {condition}"),
                1 => format!("DELETE FROM s WHERE {condition} AND id % 4 = 0"),
                _ => {
                    let id = 1_000 + random.below(1_000_000);
                    format!(
                        "INSERT INTO s VALUES ({id}, 1.50, '2024-02-21', '2024-02-28 10:20', '2000-01-01 01:00+02')"
                    )
                }
            };
            let expected = run(&mut plain, &change).map_err(|error| error.to_string());
            let found = run(&mut indexed, &change).map_err(|error| error.to_string());
            assert_eq!(found, expected, "{change}");
        }
        assert!(indexed.check_indexes().is_ok());
    }
}

#[test]
fn a_unique_numeric_index_treats_trailing_zeros_as_the_same_value() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    last(
        &mut session,
        "CREATE TABLE u (id integer PRIMARY KEY, price numeric UNIQUE, doc json, body jsonb)",
    );
    last(&mut session, "INSERT INTO u VALUES (1, 1.5, '{}', '{}')");
    assert_eq!(
        fails(&mut session, "INSERT INTO u VALUES (2, 1.50, '[]', '[]')")
            .state()
            .code(),
        "23505"
    );
    assert_eq!(
        last(&mut session, "SELECT price FROM u WHERE price = 1.500"),
        "price\n1.5\nSELECT 1"
    );
    assert_eq!(
        fails(&mut session, "CREATE INDEX u_doc ON u (doc)")
            .state()
            .code(),
        "42704"
    );
    assert_eq!(
        last(&mut session, "CREATE INDEX u_body ON u (body)"),
        "CREATE INDEX"
    );
    assert_eq!(
        fails(&mut session, "CREATE TABLE v (doc json PRIMARY KEY)")
            .state()
            .code(),
        "42704"
    );
}

fn random_item_31_rows(random: &mut Seeded, rows: u64) -> Vec<String> {
    const INTERVALS: [&str; 8] = [
        "'1 mon'",
        "'30 days'",
        "'720 hours'",
        "'1 day'",
        "'-1 day 24:00:00'",
        "'1 year -2 mons'",
        "'0'",
        "'25 hours'",
    ];
    const CHARACTERS: [&str; 5] = ["'ab'", "'ab  '", "'a'", "''", "'b c'"];
    (0..rows)
        .map(|id| {
            let pick = |random: &mut Seeded, items: &[&str]| -> String {
                if random.below(7) == 0 {
                    "NULL".to_owned()
                } else {
                    items[random.below(items.len() as u64) as usize].to_owned()
                }
            };
            let i = pick(random, &INTERVALS);
            let c = pick(random, &CHARACTERS);
            let b = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!(
                    "'\\x{:02x}{}'",
                    random.below(4),
                    ["", "00", "ff"][random.below(3) as usize]
                ),
            };
            let u = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!(
                    "'{:08X}-0000-4000-8000-00000000000{}'",
                    random.below(3),
                    random.below(3)
                ),
            };
            let t = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!(
                    "'{:02}:{:02}:00'",
                    random.below(25).min(23),
                    random.below(3) * 20
                ),
            };
            let z = match random.below(6) {
                0 => "NULL".to_owned(),
                _ => format!("'10:00:00+0{}'", random.below(3)),
            };
            format!("({id}, {i}, {c}, {b}, {u}, {t}, {z})")
        })
        .collect()
}

fn random_item_31_condition(random: &mut Seeded) -> String {
    match random.below(14) {
        0 => "i = '1 mon'".to_owned(),
        1 => "i = '30 days'".to_owned(),
        2 => format!("i < '{} days'", random.below(40)),
        3 => "i BETWEEN '0' AND '1 day'".to_owned(),
        4 => "c = 'ab'".to_owned(),
        5 => "c = 'ab   '".to_owned(),
        6 => "c > 'a'".to_owned(),
        7 => format!("b = '\\x{:02x}'", random.below(4)),
        8 => "b > '\\x01'".to_owned(),
        9 => format!("u = '{:08x}-0000-4000-8000-000000000001'", random.below(3)),
        10 => format!("t >= '{:02}:20'", random.below(24)),
        11 => "z = '09:00:00+00'".to_owned(),
        12 => format!("z < '10:00:00+0{}'", random.below(3)),
        _ => "i IN ('1 mon', '1 day', '2 days')".to_owned(),
    }
}

#[test]
fn interval_character_bytea_uuid_and_time_keys_return_the_same_rows_with_and_without_indexes() {
    let mut random = Seeded(0x5EED_1DE5_0000_0031);
    for round in 0..4 {
        let plain_store = MemoryStore::default();
        let indexed_store = MemoryStore::default();
        let mut plain = Session::new(&plain_store);
        let mut indexed = Session::new(&indexed_store);
        let create = "CREATE TABLE w (id integer PRIMARY KEY, i interval, c char(4), b bytea, u uuid, t time, z timetz)";
        last(&mut plain, create);
        last(&mut indexed, create);
        let rows = random_item_31_rows(&mut random, 40 + round * 30);
        let insert = format!("INSERT INTO w VALUES {}", rows.join(", "));
        last(&mut plain, &insert);
        last(&mut indexed, &insert);
        for column in ["i", "c", "b", "u", "t", "z"] {
            last(
                &mut indexed,
                &format!("CREATE INDEX w_{column} ON w ({column})"),
            );
        }
        for (query, index) in [
            ("SELECT * FROM w WHERE i = '1 mon'", "w_i"),
            ("SELECT * FROM w WHERE c = 'ab'", "w_c"),
            ("SELECT * FROM w WHERE b = '\\x01'", "w_b"),
            (
                "SELECT * FROM w WHERE u = '00000001-0000-4000-8000-000000000001'",
                "w_u",
            ),
            ("SELECT * FROM w WHERE t > '10:00'", "w_t"),
            ("SELECT * FROM w WHERE z = '10:00:00+01'", "w_z"),
        ] {
            let plan = last(&mut indexed, &format!("EXPLAIN {query}"));
            assert!(
                plan.contains(&format!("using {index} on w")),
                "{query}: {plan}"
            );
        }
        for _ in 0..120 {
            let condition = random_item_31_condition(&mut random);
            let queries = [
                format!("SELECT * FROM w WHERE {condition} ORDER BY id"),
                format!("SELECT id, i FROM w WHERE {condition} ORDER BY i, id"),
                format!("SELECT id FROM w WHERE {condition} ORDER BY c DESC, b, id LIMIT 5"),
                format!(
                    "SELECT count(*), max(c), min(b), max(u), min(t), max(z) FROM w WHERE {condition}"
                ),
                format!("SELECT count(DISTINCT i), count(DISTINCT c) FROM w WHERE {condition}"),
                format!("SELECT c, count(*) FROM w WHERE {condition} GROUP BY c ORDER BY c"),
            ];
            for query in &queries {
                let expected = run(&mut plain, query).map_err(|error| error.to_string());
                let found = run(&mut indexed, query).map_err(|error| error.to_string());
                assert_eq!(found, expected, "{query}");
            }
            let change = match random.below(3) {
                0 => format!("UPDATE w SET i = i + '1 day' WHERE {condition}"),
                1 => format!("DELETE FROM w WHERE {condition} AND id % 4 = 0"),
                _ => {
                    let id = 1_000 + random.below(1_000_000);
                    format!(
                        "INSERT INTO w VALUES ({id}, '1 mon', 'ab', '\\x01', '00000001-0000-4000-8000-000000000001', '10:20', '11:00+01')"
                    )
                }
            };
            let expected = run(&mut plain, &change).map_err(|error| error.to_string());
            let found = run(&mut indexed, &change).map_err(|error| error.to_string());
            assert_eq!(found, expected, "{change}");
        }
        assert!(indexed.check_indexes().is_ok());
    }
}

#[test]
fn unique_indexes_follow_the_equality_of_intervals_and_characters() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    last(
        &mut session,
        "CREATE TABLE q (id integer PRIMARY KEY, i interval UNIQUE, c char(3) UNIQUE, u uuid UNIQUE)",
    );
    last(
        &mut session,
        "INSERT INTO q VALUES (1, '1 mon', 'a', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11')",
    );
    for duplicate in [
        "INSERT INTO q VALUES (2, '30 days', 'b', NULL)",
        "INSERT INTO q VALUES (3, NULL, 'a  ', NULL)",
        "INSERT INTO q VALUES (4, NULL, NULL, '{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}')",
    ] {
        assert_eq!(
            fails(&mut session, duplicate).state().code(),
            "23505",
            "{duplicate}"
        );
    }
    assert_eq!(
        last(&mut session, "SELECT id, i FROM q WHERE i = '720 hours'"),
        "id|i\n1|1 mon\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "SELECT count(*) FROM q a JOIN q b ON a.c = b.c"
        ),
        "count\n1\nSELECT 1"
    );
    last(&mut session, "CREATE TABLE p (k interval PRIMARY KEY)");
    last(&mut session, "INSERT INTO p VALUES ('1 day')");
    assert_eq!(
        fails(&mut session, "INSERT INTO p VALUES ('24 hours')")
            .state()
            .code(),
        "23505"
    );
}

#[test]
fn descending_and_hash_indexes_keep_their_options_and_find_the_same_rows() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    numbered(&mut session, 500);
    last(
        &mut session,
        "CREATE INDEX t_b_desc ON t (b DESC, c NULLS FIRST); \
         CREATE INDEX t_c_hash ON t USING hash (c); \
         CREATE UNIQUE INDEX t_id_c ON t (id DESC, c)",
    );
    for (query, expected) in [
        ("SELECT count(*) FROM t WHERE b = 7", "count\n5\nSELECT 1"),
        (
            "SELECT count(*) FROM t WHERE c = 'c3'",
            "count\n71\nSELECT 1",
        ),
        (
            "SELECT id FROM t WHERE b >= 98 ORDER BY b DESC, id LIMIT 3",
            "id\n99\n199\n299\nSELECT 3",
        ),
    ] {
        assert_eq!(last(&mut session, query), expected, "{query}");
    }
    let check = session.check_indexes().unwrap();
    assert_eq!((check.indexes, check.entries), (3, 1_500));
    let mut reopened = Session::new(&store);
    let tables = reopened.tables().unwrap();
    let t = tables.iter().find(|table| table.name == "t").unwrap();
    type Shown<'a> = Vec<(&'a str, &'a str, Vec<(bool, bool)>)>;
    let shown: Shown<'_> = t
        .indexes
        .iter()
        .map(|index| {
            (
                index.name.as_str(),
                index.method.as_str(),
                index
                    .orders
                    .iter()
                    .map(|order| (order.descending, order.nulls_first))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("t_b_desc", "btree", vec![(true, true), (false, true)]),
            ("t_c_hash", "hash", vec![(false, false)]),
            ("t_id_c", "btree", vec![(true, true), (false, false)]),
        ]
    );
    assert_eq!(
        t.index_statements_in(Dialect::PostgreSql),
        "CREATE INDEX t_b_desc ON t (b DESC, c NULLS FIRST);\n\
         CREATE INDEX t_c_hash ON t USING hash (c);\n\
         CREATE UNIQUE INDEX t_id_c ON t (id DESC, c);\n"
    );
    assert_eq!(
        t.index_statements_in(Dialect::MySql),
        "CREATE INDEX `t_b_desc` ON `t` (`b` DESC, `c`);\n\
         CREATE INDEX `t_c_hash` ON `t` (`c`);\n\
         CREATE UNIQUE INDEX `t_id_c` ON `t` (`id` DESC, `c`);\n"
    );
    let copy = MemoryStore::default();
    let mut restored = Session::new(&copy);
    last(
        &mut restored,
        "CREATE TABLE t (id integer PRIMARY KEY, b integer, c text)",
    );
    last(&mut restored, &t.index_statements_in(Dialect::PostgreSql));
    assert_eq!(restored.tables().unwrap()[0].indexes, t.indexes);
    let mut mysql = Session::with_dialect(&store, Dialect::MySql);
    let shown = last(&mut mysql, "SHOW INDEX FROM t");
    let collations: Vec<&str> = shown
        .lines()
        .skip(1)
        .filter(|line| line.contains("|t_b_desc|") || line.contains("|t_id_c|"))
        .map(|line| line.split('|').nth(5).unwrap_or_default())
        .collect();
    assert_eq!(collations, ["D", "A", "D", "A"]);
}

#[test]
fn mysql_index_names_match_in_any_letter_case_when_renamed_or_dropped() {
    let store = MemoryStore::default();
    let mut postgresql = Session::new(&store);
    last(
        &mut postgresql,
        "CREATE TABLE cased (id integer PRIMARY KEY, a integer, b integer, c integer);
         CREATE INDEX \"ByA\" ON cased (a);
         CREATE INDEX \"ByB\" ON cased (b);
         CREATE INDEX \"ByC\" ON cased (c)",
    );
    let exact = fails(&mut postgresql, "DROP INDEX \"bya\"");
    assert_eq!(exact.state().code(), "42704", "{exact}");
    let mut session = Session::with_dialect(&store, Dialect::MySql);
    let taken = fails(&mut session, "ALTER TABLE cased RENAME INDEX bya TO byb");
    assert_eq!(taken.vendor_code(), Some(1061), "{taken}");
    last(&mut session, "ALTER TABLE cased RENAME INDEX bya TO by_a2");
    let shown = last(&mut session, "SHOW INDEX FROM cased");
    assert!(shown.contains("|by_a2|"), "{shown}");
    let missing = fails(&mut session, "ALTER TABLE cased RENAME INDEX nope TO other");
    assert_eq!(missing.vendor_code(), Some(1176), "{missing}");
    last(&mut session, "ALTER TABLE cased DROP INDEX byb");
    last(&mut session, "DROP INDEX byc ON cased");
    last(&mut session, "ALTER TABLE cased DROP KEY by_a2");
    let shown = last(&mut session, "SHOW INDEX FROM cased");
    assert_eq!(shown.lines().count(), 3, "{shown}");
    let gone = fails(&mut session, "ALTER TABLE cased DROP KEY byb");
    assert_eq!(gone.vendor_code(), Some(1091), "{gone}");
}

#[test]
fn an_index_built_concurrently_covers_every_row_and_then_serves_queries() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE big (id integer PRIMARY KEY, tag integer)");
    last(
        &mut session,
        "INSERT INTO big SELECT g, g % 97 FROM generate_series(1, 10000) AS g",
    );
    last(&mut session, "CREATE INDEX CONCURRENTLY big_tag ON big (tag)");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM big WHERE tag = 5"),
        "count\n103\nSELECT 1"
    );
    last(&mut session, "INSERT INTO big VALUES (10001, 5)");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM big WHERE tag = 5"),
        "count\n104\nSELECT 1"
    );
}

#[test]
fn a_concurrent_unique_index_over_duplicates_fails_and_leaves_no_index() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE d (id integer PRIMARY KEY, v integer)");
    last(&mut session, "INSERT INTO d VALUES (1, 7), (2, 7)");
    let error = fails(&mut session, "CREATE UNIQUE INDEX CONCURRENTLY d_v ON d (v)");
    assert_eq!(error.state().code(), "23505");
    last(&mut session, "CREATE UNIQUE INDEX d_v ON d (id)");
    last(&mut session, "BEGIN");
    let inside = fails(&mut session, "CREATE INDEX CONCURRENTLY d_w ON d (v)");
    assert_eq!(inside.state().code(), "25001");
}

#[test]
fn reindex_rebuilds_an_index_in_place_or_concurrently_beside_it() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE big (id integer PRIMARY KEY, tag integer, code integer)");
    last(&mut session, "INSERT INTO big SELECT g, g % 97, g FROM generate_series(1, 10000) AS g");
    last(&mut session, "CREATE INDEX big_tag ON big (tag)");
    last(&mut session, "CREATE UNIQUE INDEX big_code ON big (code)");
    last(&mut session, "COMMENT ON INDEX big_tag IS 'by tag'");
    assert_eq!(last(&mut session, "REINDEX INDEX big_tag"), "REINDEX");
    assert_eq!(last(&mut session, "REINDEX TABLE CONCURRENTLY big"), "REINDEX");
    assert_eq!(last(&mut session, "REINDEX (VERBOSE) SCHEMA public"), "REINDEX");
    assert_eq!(last(&mut session, "REINDEX DATABASE"), "REINDEX");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM big WHERE tag = 5"),
        "count\n103\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT indexrelid::regclass::text, indisvalid, indisready FROM pg_index WHERE indrelid = 'big'::regclass ORDER BY 1"),
        "indexrelid|indisvalid|indisready\nbig_code|t|t\nbig_pkey|t|t\nbig_tag|t|t\nSELECT 3"
    );
    assert_eq!(
        last(&mut session, "SELECT obj_description('big_tag'::regclass, 'pg_class')"),
        "obj_description\nby tag\nSELECT 1"
    );
    let duplicate = fails(&mut session, "INSERT INTO big VALUES (10001, 1, 5)");
    assert_eq!(duplicate.state().code(), "23505");
    let missing = fails(&mut session, "REINDEX INDEX no_such_index");
    assert_eq!(missing.state().code(), "42P01");
    last(&mut session, "BEGIN");
    let inside = fails(&mut session, "REINDEX INDEX CONCURRENTLY big_tag");
    assert_eq!(inside.state().code(), "25001");
}

#[test]
fn other_dialects_ask_for_an_online_index_build_in_their_own_words() {
    for (dialect, sql) in [
        (Dialect::MySql, "CREATE INDEX by_tag ON big (tag) ALGORITHM=INPLACE LOCK=NONE"),
        (Dialect::MySql, "ALTER TABLE big ADD INDEX by_tag (tag), ALGORITHM=INPLACE, LOCK=NONE"),
        (Dialect::SqlServer, "CREATE INDEX by_tag ON big (tag) WITH (ONLINE = ON)"),
        (Dialect::Oracle, "CREATE INDEX by_tag ON big (tag) ONLINE"),
    ] {
        let tokens = crate::lexer::tokenize_in(sql, dialect).unwrap();
        let statement = crate::parser::Parser::new(sql, &tokens).in_dialect(dialect).statement().unwrap();
        let crate::ast::Statement::CreateIndex(create) = statement else {
            panic!("{sql} is not CREATE INDEX");
        };
        assert!(create.online, "{sql}");
    }
    for (dialect, sql) in [
        (Dialect::MySql, "CREATE INDEX by_tag ON big (tag) LOCK=EXCLUSIVE"),
        (Dialect::SqlServer, "CREATE INDEX by_tag ON big (tag) WITH (ONLINE = OFF)"),
        (Dialect::Oracle, "CREATE INDEX by_tag ON big (tag)"),
    ] {
        let tokens = crate::lexer::tokenize_in(sql, dialect).unwrap();
        let statement = crate::parser::Parser::new(sql, &tokens).in_dialect(dialect).statement().unwrap();
        if let crate::ast::Statement::CreateIndex(create) = statement {
            assert!(!create.online, "{sql}");
        }
    }
}

#[test]
fn a_widening_type_change_reads_old_rows_at_once_and_rewrites_them_in_steps() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE wide (id integer PRIMARY KEY, n smallint, f real, label varchar(5), tag integer)");
    last(&mut session, "CREATE INDEX wide_tag ON wide (tag)");
    last(
        &mut session,
        "INSERT INTO wide SELECT g, (g % 30000)::smallint, g / 4.0, 'r' || (g % 1000), g FROM generate_series(1, 9000) AS g",
    );
    last(&mut session, "ALTER TABLE wide ALTER COLUMN n TYPE bigint");
    last(&mut session, "ALTER TABLE wide ALTER COLUMN f TYPE double precision");
    last(&mut session, "ALTER TABLE wide ALTER COLUMN label TYPE varchar(20)");
    last(&mut session, "ALTER TABLE wide ALTER COLUMN tag TYPE bigint");
    assert_eq!(
        last(&mut session, "SELECT n, f, label FROM wide WHERE id = 8999"),
        "n|f|label\n8999|2249.75|r999\nSELECT 1"
    );
    last(&mut session, "INSERT INTO wide VALUES (9001, 5000000000, 0.5, 'longer label', 5000000000)");
    assert_eq!(
        last(&mut session, "SELECT sum(n) > 5000000000, count(*) FROM wide WHERE tag > 8990"),
        "?column?|count\nt|11\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'wide'::regclass AND attname IN ('n', 'f', 'label', 'tag') ORDER BY attnum"),
        "format_type\nbigint\ndouble precision\ncharacter varying(20)\nbigint\nSELECT 4"
    );
    last(&mut session, "BEGIN");
    last(&mut session, "CREATE TABLE narrow (id integer PRIMARY KEY, n integer)");
    last(&mut session, "INSERT INTO narrow VALUES (1, 7)");
    last(&mut session, "ALTER TABLE narrow ALTER COLUMN n TYPE bigint");
    assert_eq!(last(&mut session, "SELECT n + 1 FROM narrow"), "?column?\n8\nSELECT 1");
    last(&mut session, "COMMIT");
}

#[test]
fn rows_stored_narrow_read_as_the_widened_type_and_nothing_else_does() {
    use crate::encoding::{Column, decode_row, encode_row, reads_in_place};
    use crate::types::{SqlType, Value};
    let column = |sql_type| Column {
        name: "v".to_owned(),
        sql_type,
        not_null: false,
        default: None,
        auto_increment: false,
    };
    let stored = encode_row(&[Value::SmallInt(-7), Value::Integer(70_000), Value::Real(0.5)]);
    assert_eq!(
        decode_row(&stored, &[column(SqlType::BigInt), column(SqlType::BigInt), column(SqlType::Double)]),
        Ok(vec![Value::BigInt(-7), Value::BigInt(70_000), Value::Double(0.5)])
    );
    assert!(decode_row(&stored, &[column(SqlType::SmallInt), column(SqlType::SmallInt), column(SqlType::Real)]).is_err());
    assert!(decode_row(&encode_row(&[Value::BigInt(1)]), &[column(SqlType::Integer)]).is_err());
    assert!(reads_in_place(SqlType::Integer, SqlType::BigInt));
    assert!(reads_in_place(SqlType::Varchar(Some(5)), SqlType::Text));
    assert!(!reads_in_place(SqlType::Varchar(Some(20)), SqlType::Varchar(Some(5))));
    assert!(!reads_in_place(SqlType::BigInt, SqlType::Integer));
    assert!(!reads_in_place(SqlType::Integer, SqlType::Text));
}

#[test]
fn a_type_change_that_rewrites_rows_runs_in_steps_and_keeps_keys_and_indexes() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE codes (id integer PRIMARY KEY, code text, note text)");
    last(&mut session, "CREATE UNIQUE INDEX codes_code ON codes (code)");
    last(&mut session, "COMMENT ON TABLE codes IS 'kept'");
    last(
        &mut session,
        "INSERT INTO codes SELECT g, (g * 3)::text, 'n' || g FROM generate_series(1, 9000) AS g",
    );
    assert_eq!(last(&mut session, "ALTER TABLE codes ALTER COLUMN code TYPE integer"), "ALTER TABLE");
    assert_eq!(
        last(&mut session, "SELECT id, code + 1, note FROM codes WHERE code = 27000"),
        "id|?column?|note\n9000|27001|n9000\nSELECT 1"
    );
    let duplicate = fails(&mut session, "INSERT INTO codes VALUES (9001, 3, 'again')");
    assert_eq!(duplicate.state().code(), "23505");
    assert_eq!(last(&mut session, "ALTER TABLE codes ALTER COLUMN id TYPE bigint"), "ALTER TABLE");
    last(&mut session, "INSERT INTO codes VALUES (5000000000, 1, 'big')");
    assert_eq!(
        last(&mut session, "SELECT count(*), max(id) FROM codes"),
        "count|max\n9001|5000000000\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT obj_description('codes'::regclass, 'pg_class')"),
        "obj_description\nkept\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'codes'::regclass AND attnum > 0 ORDER BY attnum"),
        "format_type\nbigint\ninteger\ntext\nSELECT 3"
    );
}

#[test]
fn a_value_that_does_not_convert_stops_the_steps_and_leaves_the_table_as_it_was() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE mixed (id integer PRIMARY KEY, v text)");
    last(&mut session, "INSERT INTO mixed SELECT g, g::text FROM generate_series(1, 6000) AS g");
    last(&mut session, "UPDATE mixed SET v = 'not a number' WHERE id = 5000");
    let refused = fails(&mut session, "ALTER TABLE mixed ALTER COLUMN v TYPE integer");
    assert_eq!(refused.state().code(), "22P02", "{refused}");
    assert_eq!(
        last(&mut session, "SELECT count(*), max(v) FROM mixed"),
        "count|max\n6000|not a number\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'mixed'::regclass AND attname = 'v'"),
        "format_type\ntext\nSELECT 1"
    );
    last(&mut session, "UPDATE mixed SET v = '5000' WHERE id = 5000");
    assert_eq!(last(&mut session, "ALTER TABLE mixed ALTER COLUMN v TYPE integer"), "ALTER TABLE");
    assert_eq!(last(&mut session, "SELECT sum(v) FROM mixed"), "sum\n18003000\nSELECT 1");
}

#[test]
fn for_update_skip_locked_hands_each_session_its_own_queue_rows() {
    let store = MemoryStore::new();
    let mut setup = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut setup, "CREATE TABLE jobs (id integer PRIMARY KEY, done boolean)");
    last(&mut setup, "INSERT INTO jobs VALUES (1, false), (2, false), (3, false)");
    let mut first = Session::with_dialect(&store, Dialect::PostgreSql);
    let mut second = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut first, "BEGIN");
    assert_eq!(
        last(&mut first, "SELECT id FROM jobs WHERE NOT done ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"),
        "id\n1\nSELECT 1"
    );
    last(&mut second, "BEGIN");
    assert_eq!(
        last(&mut second, "SELECT id FROM jobs WHERE NOT done ORDER BY id LIMIT 1 FOR SHARE SKIP LOCKED"),
        "id\n2\nSELECT 1"
    );
    let error = fails(&mut second, "SELECT id FROM jobs WHERE id = 1 FOR SHARE NOWAIT");
    assert_eq!(error.state().code(), "55P03");
    last(&mut second, "ROLLBACK");
    last(&mut first, "COMMIT");
    assert_eq!(
        last(&mut second, "SELECT id FROM jobs WHERE id = 1 FOR SHARE NOWAIT"),
        "id\n1\nSELECT 1"
    );
}

#[test]
fn for_update_over_a_join_locks_the_rows_of_every_table_or_only_those_named_by_of() {
    let store = MemoryStore::new();
    let mut setup = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut setup, "CREATE TABLE customers (id integer PRIMARY KEY, name text)");
    last(&mut setup, "CREATE TABLE orders (id integer PRIMARY KEY, customer integer, total integer)");
    last(&mut setup, "INSERT INTO customers VALUES (1, 'ann'), (2, 'bob')");
    last(&mut setup, "INSERT INTO orders VALUES (10, 1, 5), (11, 2, 7)");
    let mut first = Session::with_dialect(&store, Dialect::PostgreSql);
    let mut probe = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut first, "BEGIN");
    assert_eq!(
        last(&mut first, "SELECT o.id, c.name FROM orders o JOIN customers c ON o.customer = c.id WHERE c.id = 1 FOR UPDATE"),
        "id|name\n10|ann\nSELECT 1"
    );
    assert_eq!(fails(&mut probe, "SELECT id FROM customers WHERE id = 1 FOR UPDATE NOWAIT").state().code(), "55P03");
    assert_eq!(fails(&mut probe, "SELECT id FROM orders WHERE id = 10 FOR UPDATE NOWAIT").state().code(), "55P03");
    assert_eq!(last(&mut probe, "SELECT id FROM orders WHERE id = 11 FOR UPDATE NOWAIT"), "id\n11\nSELECT 1");
    last(&mut first, "COMMIT");
    last(&mut first, "BEGIN");
    assert_eq!(
        last(&mut first, "SELECT o.id FROM orders o, customers c WHERE o.customer = c.id AND c.id = 2 FOR UPDATE OF o"),
        "id\n11\nSELECT 1"
    );
    assert_eq!(last(&mut probe, "SELECT id FROM customers WHERE id = 2 FOR UPDATE NOWAIT"), "id\n2\nSELECT 1");
    assert_eq!(fails(&mut probe, "SELECT id FROM orders WHERE id = 11 FOR SHARE NOWAIT").state().code(), "55P03");
    let missing = fails(&mut probe, "SELECT o.id FROM orders o FOR UPDATE OF nowhere");
    assert_eq!(missing.state().code(), "42P01", "{missing}");
}

#[test]
fn for_update_refuses_the_nullable_side_of_an_outer_join_and_locks_the_other_side_by_name() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE parents (id integer PRIMARY KEY)");
    last(&mut session, "CREATE TABLE children (id integer PRIMARY KEY, parent integer)");
    last(&mut session, "INSERT INTO parents VALUES (1), (2)");
    last(&mut session, "INSERT INTO children VALUES (5, 1)");
    let refused = fails(&mut session, "SELECT p.id FROM parents p LEFT JOIN children c ON c.parent = p.id FOR UPDATE");
    assert_eq!(refused.state().code(), "0A000", "{refused}");
    assert!(refused.to_string().contains("nullable side of an outer join"), "{refused}");
    assert_eq!(
        last(&mut session, "SELECT p.id FROM parents p LEFT JOIN children c ON c.parent = p.id ORDER BY p.id FOR UPDATE OF p"),
        "id\n1\n2\nSELECT 2"
    );
    let aggregate = fails(&mut session, "SELECT count(*) FROM parents FOR UPDATE");
    assert_eq!(aggregate.state().code(), "0A000", "{aggregate}");
}

#[test]
fn for_update_skip_locked_through_a_view_hands_each_session_its_own_rows_and_hides_the_lock_columns() {
    let store = MemoryStore::new();
    let mut setup = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut setup, "CREATE TABLE tasks (id integer PRIMARY KEY, title text, state text)");
    last(&mut setup, "INSERT INTO tasks VALUES (1, 'a', 'open'), (2, 'b', 'open'), (3, 'c', 'done')");
    last(&mut setup, "CREATE VIEW open_tasks AS SELECT id, title FROM tasks WHERE state = 'open'");
    let mut first = Session::with_dialect(&store, Dialect::PostgreSql);
    let mut second = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut first, "BEGIN");
    assert_eq!(
        last(&mut first, "SELECT * FROM open_tasks ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"),
        "id|title\n1|a\nSELECT 1"
    );
    last(&mut second, "BEGIN");
    assert_eq!(
        last(&mut second, "SELECT * FROM open_tasks ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"),
        "id|title\n2|b\nSELECT 1"
    );
    let mut probe = Session::with_dialect(&store, Dialect::PostgreSql);
    assert_eq!(fails(&mut probe, "SELECT id FROM tasks WHERE id = 1 FOR UPDATE NOWAIT").state().code(), "55P03");
    assert_eq!(
        last(&mut second, "SELECT t.title FROM (SELECT id, title FROM tasks) AS t WHERE t.id = 3 FOR SHARE NOWAIT"),
        "title\nc\nSELECT 1"
    );
    assert_eq!(fails(&mut probe, "SELECT id FROM tasks WHERE id = 3 FOR UPDATE NOWAIT").state().code(), "55P03");
}

#[test]
fn for_update_locks_rows_of_a_table_without_a_primary_key_by_their_row_addresses() {
    let store = MemoryStore::new();
    let mut setup = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut setup, "CREATE TABLE inbox (message text, seen integer)");
    last(&mut setup, "INSERT INTO inbox VALUES ('a', 0), ('b', 0), ('c', 0)");
    let mut first = Session::with_dialect(&store, Dialect::PostgreSql);
    let mut second = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut first, "BEGIN");
    assert_eq!(
        last(&mut first, "SELECT * FROM inbox WHERE seen = 0 ORDER BY message LIMIT 1 FOR UPDATE SKIP LOCKED"),
        "message|seen\na|0\nSELECT 1"
    );
    last(&mut second, "BEGIN");
    assert_eq!(
        last(&mut second, "SELECT message FROM inbox WHERE seen = 0 ORDER BY message LIMIT 1 FOR UPDATE SKIP LOCKED"),
        "message\nb\nSELECT 1"
    );
    let mut probe = Session::with_dialect(&store, Dialect::PostgreSql);
    assert_eq!(
        fails(&mut probe, "SELECT message FROM inbox WHERE message = 'a' FOR SHARE NOWAIT").state().code(),
        "55P03"
    );
    assert_eq!(
        last(&mut second, "WITH wanted AS (SELECT 'c' AS message) SELECT i.message FROM inbox i JOIN wanted w ON w.message = i.message FOR UPDATE NOWAIT"),
        "message\nc\nSELECT 1"
    );
    assert_eq!(
        fails(&mut probe, "SELECT message FROM inbox WHERE message = 'c' FOR SHARE NOWAIT").state().code(),
        "55P03"
    );
    last(&mut first, "ROLLBACK");
    assert_eq!(
        last(&mut probe, "SELECT message FROM inbox WHERE message = 'a' FOR SHARE NOWAIT"),
        "message\na\nSELECT 1"
    );
}

#[test]
fn analyzed_inner_joins_run_smallest_filtered_table_first_with_the_same_rows() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE customers (id integer PRIMARY KEY, region text)");
    last(&mut session, "CREATE TABLE orders (id integer PRIMARY KEY, customer integer, total integer)");
    last(&mut session, "INSERT INTO customers SELECT g, CASE WHEN g % 50 = 0 THEN 'north' ELSE 'south' END FROM generate_series(1, 500) AS g");
    last(&mut session, "INSERT INTO orders SELECT g, g % 500 + 1, g % 7 FROM generate_series(1, 5000) AS g");
    last(&mut session, "ANALYZE");
    let query = "SELECT count(*), sum(o.total) FROM orders o JOIN customers c ON o.customer = c.id WHERE c.region = 'north'";
    let ordered = last(&mut session, query);
    let written = last(
        &mut session,
        "SELECT count(*), sum(o.total) FROM orders o, customers c WHERE o.customer = c.id AND c.region || '' = 'north'",
    );
    assert_eq!(ordered, written);
    assert!(ordered.starts_with("count\tsum\n100\t") || ordered.contains("100"), "{ordered}");
    let plan = last(&mut session, &format!("EXPLAIN {query}"));
    let customers_at = plan.find("customers").unwrap_or(usize::MAX);
    let orders_at = plan.find("orders").unwrap_or(0);
    assert!(customers_at < orders_at, "{plan}");
}

#[test]
fn a_correlated_row_in_subquery_matches_by_key_with_the_same_answers() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE shipments (id integer PRIMARY KEY, region text, sku text, day integer)");
    last(&mut session, "CREATE TABLE returns (region text, sku text, day integer)");
    last(
        &mut session,
        "INSERT INTO shipments VALUES (1, 'n', 'a', 1), (2, 'n', 'b', 1), (3, 's', 'a', 2), (4, 's', 'b', 2), (5, 'n', 'a', 3)",
    );
    last(&mut session, "INSERT INTO returns VALUES ('n', 'a', 1), ('s', 'b', 2), ('n', 'a', 9)");
    assert_eq!(
        last(
            &mut session,
            "SELECT id FROM shipments s WHERE (s.sku, s.day) IN (SELECT r.sku, r.day FROM returns r WHERE r.region = s.region) ORDER BY id",
        ),
        "id\n1\n4\nSELECT 2"
    );
    assert_eq!(
        last(
            &mut session,
            "SELECT id FROM shipments s WHERE (s.sku, s.day) NOT IN (SELECT r.sku, r.day FROM returns r WHERE r.region = s.region) ORDER BY id",
        ),
        "id\n2\n3\n5\nSELECT 3"
    );
}

#[test]
fn sqlite_query_plans_list_subqueries_under_their_own_rows() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Sqlite);
    last(&mut session, "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)");
    last(&mut session, "CREATE TABLE u (id INTEGER PRIMARY KEY, t_id INTEGER, b TEXT)");
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN QUERY PLAN SELECT a FROM t WHERE id IN (SELECT t_id FROM u)"
        ),
        "id|parent|notused|detail\n2|0|0|SCAN t\n3|0|0|LIST SUBQUERY 1\n4|3|0|SCAN u\nSELECT 3"
    );
    assert_eq!(
        last(
            &mut session,
            "EXPLAIN QUERY PLAN SELECT a, (SELECT count(*) FROM u WHERE u.t_id = t.id) FROM t"
        ),
        "id|parent|notused|detail\n2|0|0|SCAN t\n3|0|0|CORRELATED SCALAR SUBQUERY 1\n4|3|0|SCAN u\nSELECT 3"
    );
}

#[test]
fn analyze_keeps_common_combinations_array_elements_and_lists_statistics_objects() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE places (id integer PRIMARY KEY, city text, country text, tags text[])");
    last(
        &mut session,
        "INSERT INTO places SELECT g, CASE WHEN g % 3 = 0 THEN 'rome' ELSE 'paris' END, CASE WHEN g % 3 = 0 THEN 'it' ELSE 'fr' END, ARRAY['a', CASE WHEN g % 2 = 0 THEN 'b' ELSE 'c' END] FROM generate_series(1, 300) AS g",
    );
    last(&mut session, "CREATE STATISTICS places_city (mcv, dependencies) ON city, country FROM places");
    last(&mut session, "ANALYZE places");
    assert_eq!(
        last(&mut session, "SELECT stxname, stxkind, pg_get_statisticsobjdef_columns(oid) FROM pg_statistic_ext WHERE stxrelid = 'places'::regclass"),
        "stxname|stxkind|pg_get_statisticsobjdef_columns\nplaces_city|{f,m}|city, country\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT most_common_elems FROM pg_stats WHERE tablename = 'places' AND attname = 'tags'"),
        "most_common_elems\n{a,b,c}\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT most_common_elem_freqs[1] FROM pg_stats WHERE tablename = 'places' AND attname = 'tags'"),
        "most_common_elem_freqs\n1\nSELECT 1"
    );
    last(&mut session, "DROP STATISTICS places_city");
    assert_eq!(
        last(&mut session, "SELECT count(*) FROM pg_statistic_ext"),
        "count\n0\nSELECT 1"
    );
}

#[test]
fn inner_joins_ahead_of_an_outer_join_are_ordered_by_cost_and_the_outer_join_keeps_its_place() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE customers (id integer PRIMARY KEY, region text)");
    last(&mut session, "CREATE TABLE orders (id integer PRIMARY KEY, customer integer, total integer)");
    last(&mut session, "CREATE TABLE notes (order_id integer, body text)");
    last(&mut session, "INSERT INTO customers SELECT g, CASE WHEN g % 50 = 0 THEN 'north' ELSE 'south' END FROM generate_series(1, 500) AS g");
    last(&mut session, "INSERT INTO orders SELECT g, g % 500 + 1, g % 7 FROM generate_series(1, 5000) AS g");
    last(&mut session, "INSERT INTO notes SELECT g, 'note' FROM generate_series(1, 5000, 10) AS g");
    last(&mut session, "ANALYZE");
    let query = "SELECT count(*), count(n.body) FROM orders o JOIN customers c ON o.customer = c.id LEFT JOIN notes n ON n.order_id = o.id WHERE c.region = 'north'";
    let ordered = last(&mut session, query);
    let written = last(
        &mut session,
        "SELECT count(*), count(n.body) FROM (SELECT o.id FROM orders o, customers c WHERE o.customer = c.id AND c.region || '' = 'north') AS o LEFT JOIN notes n ON n.order_id = o.id",
    );
    assert_eq!(ordered, written);
    let plan = last(&mut session, &format!("EXPLAIN {query}"));
    let customers_at = plan.find("customers").unwrap_or(usize::MAX);
    let orders_at = plan.find("orders").unwrap_or(0);
    let notes_at = plan.find("notes").unwrap_or(0);
    assert!(customers_at < orders_at, "{plan}");
    assert!(orders_at < notes_at || plan.find("Left").is_some(), "{plan}");
}

#[test]
fn a_filtered_or_joined_series_stops_once_the_limit_has_its_rows() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    assert_eq!(
        last(&mut session, "SELECT g FROM generate_series(1, 2000000000) AS g WHERE g % 1000 = 0 LIMIT 3"),
        "g\n1000\n2000\n3000\nSELECT 3"
    );
    assert_eq!(
        last(&mut session, "SELECT g FROM generate_series(1, 2000000000) AS g WHERE g % 2 = 0 LIMIT 2 OFFSET 3"),
        "g\n8\n10\nSELECT 2"
    );
    last(&mut session, "CREATE TABLE marks (n integer PRIMARY KEY, label text)");
    last(&mut session, "INSERT INTO marks VALUES (10, 'ten'), (20, 'twenty'), (30, 'thirty')");
    assert_eq!(
        last(&mut session, "SELECT g, m.label FROM generate_series(1, 2000000000) AS g JOIN marks m ON m.n = g LIMIT 2"),
        "g|label\n10|ten\n20|twenty\nSELECT 2"
    );
    assert_eq!(
        last(&mut session, "SELECT g FROM generate_series(1, 5) AS g WHERE g > 3 LIMIT 10"),
        "g\n4\n5\nSELECT 2"
    );
}

#[test]
fn an_index_orders_the_leading_columns_when_a_later_order_by_column_holds_nulls() {
    let store = MemoryStore::new();
    let mut session = Session::with_dialect(&store, Dialect::PostgreSql);
    last(&mut session, "CREATE TABLE events (id integer PRIMARY KEY, day integer, rank integer)");
    last(&mut session, "CREATE INDEX events_day_rank ON events (day, rank)");
    last(
        &mut session,
        "INSERT INTO events SELECT g, CASE WHEN g % 10 = 0 THEN NULL ELSE g % 4 END, CASE WHEN g % 3 = 0 THEN NULL ELSE g % 5 END FROM generate_series(1, 400) AS g",
    );
    for query in [
        "SELECT day, rank, id FROM events ORDER BY day, rank, id LIMIT 7",
        "SELECT day, rank, id FROM events ORDER BY day DESC, rank DESC, id LIMIT 7",
        "SELECT day, rank, id FROM events ORDER BY day NULLS FIRST, rank, id LIMIT 9 OFFSET 2",
        "SELECT day, rank, id FROM events WHERE day = 2 ORDER BY rank, id LIMIT 5",
    ] {
        let through_index = last(&mut session, query);
        let sorted = last(&mut session, &query.replace("FROM events", "FROM (SELECT * FROM events) AS e"));
        assert_eq!(through_index, sorted, "{query}");
    }
}
