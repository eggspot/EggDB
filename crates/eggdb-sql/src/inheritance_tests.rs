use crate::error::SqlState;
use crate::memory_store::MemoryStore;
use crate::restore::{RestoreOptions, restore_dump};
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

fn failure(session: &mut Session<'_>, sql: &str) -> SqlError {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error,
    }
}

fn notices(session: &mut Session<'_>, sql: &str) -> Vec<String> {
    let mut found = Vec::new();
    session
        .execute(sql, &mut |result| found.extend(result.notices.clone()))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    found
}

fn with_cities(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    answer(
        &mut session,
        "CREATE TABLE cities (name text NOT NULL, people integer DEFAULT 0 CONSTRAINT some CHECK (people >= 0));
         CREATE TABLE capitals (country text) INHERITS (cities);
         INSERT INTO cities VALUES ('Hue', 350), ('Da Nang', 1200);
         INSERT INTO capitals VALUES ('Ha Noi', 8000, 'VN')",
    );
    session
}

#[test]
fn a_parent_reads_its_children_and_only_reads_itself() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    assert_eq!(
        answer(&mut session, "SELECT name FROM cities ORDER BY name"),
        "name\nDa Nang\nHa Noi\nHue\nSELECT 3"
    );
    assert_eq!(
        answer(&mut session, "SELECT name FROM ONLY cities ORDER BY name"),
        "name\nDa Nang\nHue\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT name FROM ONLY (cities) WHERE people > 1000"),
        "name\nDa Nang\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT tableoid::regclass::text AS place, count(*) FROM cities* GROUP BY 1 ORDER BY 1"
        ),
        "place|count\ncapitals|1\ncities|2\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT * FROM capitals"),
        "name|people|country\nHa Noi|8000|VN\nSELECT 1"
    );
}

#[test]
fn an_update_or_delete_of_the_parent_reaches_the_children_unless_it_says_only() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    assert_eq!(
        answer(&mut session, "UPDATE ONLY cities SET people = people + 1"),
        "UPDATE 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "UPDATE cities SET people = people + 1 WHERE people > 1000 RETURNING name, people"
        )
        .lines()
        .count(),
        4
    );
    assert_eq!(
        answer(&mut session, "SELECT people FROM capitals"),
        "people\n8001\nSELECT 1"
    );
    assert_eq!(answer(&mut session, "DELETE FROM ONLY cities"), "DELETE 2");
    assert_eq!(answer(&mut session, "DELETE FROM cities"), "DELETE 1");
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM capitals"),
        "count\n0\nSELECT 1"
    );
}

#[test]
fn truncate_reaches_the_children_unless_it_says_only() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    answer(&mut session, "TRUNCATE ONLY cities");
    assert_eq!(
        answer(&mut session, "SELECT name FROM cities"),
        "name\nHa Noi\nSELECT 1"
    );
    answer(&mut session, "TRUNCATE cities");
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM capitals"),
        "count\n0\nSELECT 1"
    );
}

#[test]
fn a_child_has_its_parents_columns_defaults_and_checks() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    answer(&mut session, "INSERT INTO capitals (name) VALUES ('Vientiane')");
    assert_eq!(
        answer(&mut session, "SELECT people, country FROM capitals WHERE name = 'Vientiane'"),
        "people|country\n0|NULL\nSELECT 1"
    );
    let error = failure(&mut session, "INSERT INTO capitals VALUES ('Nowhere', -1, 'XX')");
    assert_eq!(error.state(), SqlState::CHECK_VIOLATION);
    let error = failure(&mut session, "INSERT INTO capitals (country) VALUES ('XX')");
    assert_eq!(error.state(), SqlState::NOT_NULL_VIOLATION);
}

#[test]
fn columns_of_the_same_name_merge_and_conflicts_are_refused() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE a (id integer DEFAULT 1, x text);
         CREATE TABLE b (id integer DEFAULT 2, y text);
         CREATE TABLE other (id text)",
    );
    let error = failure(&mut session, "CREATE TABLE c () INHERITS (a, b)");
    assert!(error.message().contains("inherits conflicting default values"), "{error}");
    assert_eq!(
        notices(&mut session, "CREATE TABLE c (id integer DEFAULT 3) INHERITS (a, b)"),
        [
            "NOTICE:  merging multiple inherited definitions of column \"id\"",
            "NOTICE:  merging column \"id\" with inherited definition"
        ]
    );
    answer(&mut session, "INSERT INTO c (x, y) VALUES ('x', 'y')");
    assert_eq!(answer(&mut session, "SELECT * FROM c"), "id|x|y\n3|x|y\nSELECT 1");
    let error = failure(&mut session, "CREATE TABLE d () INHERITS (a, other)");
    assert!(error.message().contains("has a type conflict"), "{error}");
    let error = failure(&mut session, "CREATE TABLE d () INHERITS (a, a)");
    assert_eq!(error.state(), SqlState::DUPLICATE_TABLE);
}

#[test]
fn a_change_of_the_parent_reaches_every_child() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    answer(
        &mut session,
        "ALTER TABLE cities ADD COLUMN founded integer DEFAULT 1000;
         ALTER TABLE cities RENAME COLUMN people TO residents;
         ALTER TABLE cities ALTER COLUMN residents TYPE bigint;
         ALTER TABLE cities ADD CONSTRAINT named CHECK (name <> '')",
    );
    assert_eq!(
        answer(&mut session, "SELECT residents, country, founded FROM capitals"),
        "residents|country|founded\n8000|VN|1000\nSELECT 1"
    );
    let error = failure(&mut session, "INSERT INTO capitals (name) VALUES ('')");
    assert_eq!(error.state(), SqlState::CHECK_VIOLATION);
    for refused in [
        "ALTER TABLE capitals DROP COLUMN founded",
        "ALTER TABLE capitals RENAME COLUMN founded TO since",
        "ALTER TABLE capitals ALTER COLUMN founded TYPE bigint",
        "ALTER TABLE capitals DROP CONSTRAINT named",
        "ALTER TABLE ONLY cities ADD COLUMN lonely integer",
        "ALTER TABLE ONLY cities RENAME COLUMN founded TO since",
    ] {
        assert_eq!(
            failure(&mut session, refused).state(),
            SqlState::INVALID_TABLE_DEFINITION,
            "{refused}"
        );
    }
    answer(&mut session, "ALTER TABLE cities DROP COLUMN founded");
    assert_eq!(
        answer(&mut session, "SELECT * FROM capitals"),
        "name|residents|country\nHa Noi|8000|VN\nSELECT 1"
    );
}

#[test]
fn a_column_dropped_from_only_the_parent_stays_in_its_children() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    answer(&mut session, "ALTER TABLE ONLY cities DROP COLUMN people");
    assert_eq!(
        answer(&mut session, "SELECT people FROM capitals"),
        "people\n8000\nSELECT 1"
    );
    answer(&mut session, "ALTER TABLE capitals DROP COLUMN people");
}

#[test]
fn a_check_marked_no_inherit_stays_with_its_table() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE p (n integer, CONSTRAINT empty CHECK (n IS NULL) NO INHERIT);
         CREATE TABLE c () INHERITS (p);
         INSERT INTO c VALUES (1)",
    );
    assert_eq!(
        failure(&mut session, "INSERT INTO p VALUES (1)").state(),
        SqlState::CHECK_VIOLATION
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT conrelid::regclass::text AS t, connoinherit, pg_get_constraintdef(oid) AS def FROM pg_constraint WHERE conname = 'empty'"
        ),
        "t|connoinherit|def\np|t|CHECK ((n IS NULL)) NO INHERIT\nSELECT 1"
    );
}

#[test]
fn a_table_joins_and_leaves_a_parent() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    answer(
        &mut session,
        "CREATE TABLE towns (name text NOT NULL, people integer);
         INSERT INTO towns VALUES ('Hoi An', 120)",
    );
    let error = failure(&mut session, "ALTER TABLE towns INHERIT cities");
    assert_eq!(error.message(), "child table is missing constraint \"some\"");
    answer(
        &mut session,
        "ALTER TABLE towns ADD CONSTRAINT some CHECK (people >= 0);
         ALTER TABLE towns INHERIT cities",
    );
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM cities"),
        "count\n4\nSELECT 1"
    );
    assert_eq!(
        failure(&mut session, "ALTER TABLE towns INHERIT cities").state(),
        SqlState::DUPLICATE_TABLE
    );
    assert_eq!(
        failure(&mut session, "ALTER TABLE cities INHERIT towns").state(),
        SqlState::DUPLICATE_TABLE
    );
    answer(&mut session, "ALTER TABLE towns NO INHERIT cities");
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM cities"),
        "count\n3\nSELECT 1"
    );
    answer(&mut session, "ALTER TABLE towns DROP COLUMN people");
}

#[test]
fn a_parent_is_dropped_only_with_its_children() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    let error = failure(&mut session, "DROP TABLE cities");
    assert_eq!(error.state(), SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    answer(&mut session, "DROP TABLE cities CASCADE");
    failure(&mut session, "SELECT * FROM capitals");
    let mut session = with_cities(&store);
    answer(&mut session, "DROP TABLE capitals");
    assert_eq!(
        answer(&mut session, "SELECT count(*) FROM cities"),
        "count\n2\nSELECT 1"
    );
    answer(&mut session, "DROP TABLE cities");
}

#[test]
fn the_catalog_shows_who_inherits_what() {
    let store = MemoryStore::default();
    let mut session = with_cities(&store);
    assert_eq!(
        answer(
            &mut session,
            "SELECT inhrelid::regclass::text AS child, inhparent::regclass::text AS parent, inhseqno FROM pg_inherits"
        ),
        "child|parent|inhseqno\ncapitals|cities|1\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT attname, attislocal, attinhcount FROM pg_attribute WHERE attrelid = 'capitals'::regclass AND attnum > 0 ORDER BY attnum"
        ),
        "attname|attislocal|attinhcount\nname|f|1\npeople|f|1\ncountry|t|0\nSELECT 3"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT relname, relhassubclass FROM pg_class WHERE relname IN ('cities', 'capitals') ORDER BY relname"
        ),
        "relname|relhassubclass\ncapitals|f\ncities|t\nSELECT 2"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT conrelid::regclass::text AS t, conislocal, coninhcount FROM pg_constraint WHERE conname = 'some' ORDER BY 1"
        ),
        "t|conislocal|coninhcount\ncapitals|f|1\ncities|t|0\nSELECT 2"
    );
}

#[test]
fn a_child_draws_from_its_parents_serial_numbers() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE p (id serial, v text);
         CREATE TABLE c () INHERITS (p);
         INSERT INTO p (v) VALUES ('a');
         INSERT INTO c (v) VALUES ('b');
         INSERT INTO p (v) VALUES ('c')",
    );
    assert_eq!(
        answer(&mut session, "SELECT id, v FROM p ORDER BY id"),
        "id|v\n1|a\n2|b\n3|c\nSELECT 3"
    );
}

#[test]
fn a_foreign_key_to_a_partitioned_table_finds_the_row_in_its_partition() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE orders (id integer PRIMARY KEY, note text) PARTITION BY RANGE (id);
         CREATE TABLE orders_low PARTITION OF orders FOR VALUES FROM (0) TO (100);
         CREATE TABLE orders_high PARTITION OF orders FOR VALUES FROM (100) TO (200);
         CREATE TABLE lines (order_id integer REFERENCES orders ON DELETE CASCADE ON UPDATE CASCADE, item text);
         INSERT INTO orders VALUES (1, 'a'), (150, 'b');
         INSERT INTO lines VALUES (1, 'x'), (150, 'y')",
    );
    assert_eq!(
        failure(&mut session, "INSERT INTO lines VALUES (2, 'z')").state(),
        SqlState::FOREIGN_KEY_VIOLATION
    );
    answer(&mut session, "UPDATE orders SET id = 120 WHERE id = 1");
    assert_eq!(
        answer(&mut session, "SELECT order_id FROM lines WHERE item = 'x'"),
        "order_id\n120\nSELECT 1"
    );
    assert_eq!(
        failure(&mut session, "ALTER TABLE orders DETACH PARTITION orders_high").state(),
        SqlState::FOREIGN_KEY_VIOLATION
    );
    answer(&mut session, "DELETE FROM orders_high WHERE id = 150");
    assert_eq!(
        answer(&mut session, "SELECT item FROM lines"),
        "item\nx\nSELECT 1"
    );
}

#[test]
fn a_foreign_key_of_a_partitioned_table_holds_in_every_partition() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE kinds (id integer PRIMARY KEY);
         INSERT INTO kinds VALUES (1);
         CREATE TABLE things (id integer, kind integer) PARTITION BY LIST (id);
         CREATE TABLE things_1 PARTITION OF things FOR VALUES IN (1);
         ALTER TABLE things ADD CONSTRAINT things_kind FOREIGN KEY (kind) REFERENCES kinds;
         CREATE TABLE things_2 (id integer, kind integer);
         ALTER TABLE things ATTACH PARTITION things_2 FOR VALUES IN (2);
         INSERT INTO things VALUES (1, 1), (2, 1)",
    );
    for refused in [
        "INSERT INTO things VALUES (1, 9)",
        "INSERT INTO things_1 VALUES (1, 9)",
        "INSERT INTO things_2 VALUES (2, 9)",
        "DELETE FROM kinds",
    ] {
        assert_eq!(
            failure(&mut session, refused).state(),
            SqlState::FOREIGN_KEY_VIOLATION,
            "{refused}"
        );
    }
    assert_eq!(
        answer(
            &mut session,
            "SELECT count(*) FROM pg_constraint WHERE contype = 'f' AND conparentid <> 0"
        ),
        "count\n2\nSELECT 1"
    );
}

fn dump(session: &mut Session<'_>) -> String {
    let mut out = Vec::new();
    crate::dump::dump_sql(session, Dialect::PostgreSql, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn a_dump_brings_the_family_back_as_it_was() {
    let source = MemoryStore::default();
    let mut session = Session::new(&source);
    answer(
        &mut session,
        "CREATE TABLE z_parent (id serial, v integer DEFAULT 1 CONSTRAINT small CHECK (v < 100), w text,
             CONSTRAINT mine CHECK (w <> 'x') NO INHERIT);
         CREATE TABLE a_child (own text) INHERITS (z_parent);
         CREATE TABLE a_grandchild (v integer DEFAULT 5) INHERITS (a_child);
         ALTER TABLE a_child ALTER COLUMN v SET DEFAULT 7;
         ALTER TABLE a_child ALTER COLUMN w SET NOT NULL;
         ALTER TABLE a_grandchild ALTER COLUMN v SET DEFAULT 5;
         ALTER TABLE z_parent ADD CONSTRAINT later CHECK (v > 0) NOT VALID;
         INSERT INTO z_parent (w) VALUES ('p');
         INSERT INTO a_child (w, own) VALUES ('c', 'o');
         INSERT INTO a_grandchild (w, own) VALUES ('g', 'o')",
    );
    let first = dump(&mut session);
    assert!(first.contains("INHERITS (public.z_parent)"), "{first}");
    assert_eq!(first.matches("later").count(), 1, "{first}");
    assert_eq!(first.matches("small").count(), 1, "{first}");
    let restored = MemoryStore::default();
    let mut target = Session::new(&restored);
    let outcome = restore_dump(
        &mut target,
        &mut first.as_bytes(),
        RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(outcome.error.is_none(), "{:?}\n{first}", outcome.error);
    assert!(outcome.skipped.is_empty(), "{:?}\n{first}", outcome.skipped);
    assert_eq!(dump(&mut target), first);
    assert_eq!(
        answer(&mut target, "SELECT id, v, w FROM z_parent ORDER BY id"),
        "id|v|w\n1|1|p\n2|7|c\n3|5|g\nSELECT 3"
    );
    assert_eq!(
        answer(&mut target, "INSERT INTO a_child (w) VALUES ('n') RETURNING id, v"),
        "id|v\n4|7\nINSERT 0 1"
    );
    answer(&mut target, "ALTER TABLE z_parent DROP CONSTRAINT mine; ALTER TABLE z_parent DROP COLUMN w");
    failure(&mut target, "SELECT w FROM a_grandchild");
}
