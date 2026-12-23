use crate::memory_store::MemoryStore;
use crate::restore::{RestoreOptions, restore_dump};
use crate::server_view_tests::{one, rows, run, state};
use crate::{Dialect, Session};

fn message(session: &mut Session<'_>, sql: &str) -> String {
    match session.execute(sql, &mut |_| {}) {
        Ok(()) => panic!("{sql} succeeded"),
        Err(error) => error.message().to_owned(),
    }
}

fn dump(session: &mut Session<'_>) -> String {
    let mut out = Vec::new();
    crate::dump::dump_sql(session, Dialect::PostgreSql, &mut out).unwrap_or_else(|error| panic!("{error}"));
    String::from_utf8(out).unwrap_or_else(|error| panic!("{error}"))
}

const BOOKINGS: &[&str] = &[
    "CREATE TABLE rooms (id integer, open daterange, PRIMARY KEY (id, open WITHOUT OVERLAPS))",
    "CREATE TABLE bookings (id integer PRIMARY KEY, room integer, stay daterange, \
     CONSTRAINT in_open_room FOREIGN KEY (room, PERIOD stay) REFERENCES rooms (id, PERIOD open))",
    "INSERT INTO rooms VALUES (1, '[2026-01-01,2026-02-01)'), (1, '[2026-02-01,2026-03-01)'), (2, '[2026-01-01,2026-03-01)')",
];

#[test]
fn a_key_without_overlaps_keeps_ranges_of_one_id_apart() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, BOOKINGS);
    assert_eq!(state(&mut session, "INSERT INTO rooms VALUES (1, '[2026-01-15,2026-01-20)')"), "23P01");
    assert_eq!(state(&mut session, "INSERT INTO rooms VALUES (1, NULL)"), "23502");
    assert_eq!(
        message(&mut session, "INSERT INTO rooms VALUES (1, 'empty')"),
        "empty WITHOUT OVERLAPS value found in column \"open\" in relation \"rooms\""
    );
    run(&mut session, &["INSERT INTO rooms VALUES (3, '[2026-01-15,2026-01-20)')"]);
    assert_eq!(
        one(
            &mut session,
            "SELECT pg_get_constraintdef(oid) || ' ' || conperiod::text FROM pg_constraint WHERE conname = 'rooms_pkey'"
        ),
        "PRIMARY KEY (id, open WITHOUT OVERLAPS) true"
    );
    assert_eq!(state(&mut session, "CREATE TABLE one (r daterange, PRIMARY KEY (r WITHOUT OVERLAPS))"), "42601");
    assert_eq!(
        message(&mut session, "CREATE TABLE plain (id integer, n integer, UNIQUE (id, n WITHOUT OVERLAPS))"),
        "column \"n\" in WITHOUT OVERLAPS is not a range or multirange type"
    );
}

#[test]
fn a_period_foreign_key_needs_its_whole_period_covered() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, BOOKINGS);
    run(&mut session, &["INSERT INTO bookings VALUES (1, 1, '[2026-01-20,2026-02-10)')"]);
    assert_eq!(state(&mut session, "INSERT INTO bookings VALUES (2, 1, '[2026-02-20,2026-03-02)')"), "23503");
    assert_eq!(state(&mut session, "INSERT INTO bookings VALUES (2, 9, '[2026-02-20,2026-02-21)')"), "23503");
    run(&mut session, &["INSERT INTO bookings VALUES (2, NULL, '[2026-05-01,2026-05-02)')"]);
    assert_eq!(state(&mut session, "DELETE FROM rooms WHERE id = 1 AND open @> date '2026-02-05'"), "23503");
    assert_eq!(
        state(&mut session, "UPDATE rooms SET open = '[2026-02-05,2026-03-01)' WHERE id = 1 AND open @> date '2026-02-05'"),
        "23503"
    );
    run(
        &mut session,
        &[
            "UPDATE rooms SET open = '[2026-02-01,2026-02-10)' WHERE id = 1 AND open @> date '2026-02-05'",
            "DELETE FROM rooms WHERE id = 2",
        ],
    );
    assert_eq!(
        one(&mut session, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'in_open_room'"),
        "FOREIGN KEY (room, PERIOD stay) REFERENCES rooms(id, PERIOD open)"
    );
}

#[test]
fn a_period_is_written_on_both_sides_and_takes_no_action() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, BOOKINGS);
    for (sql, code) in [
        ("CREATE TABLE a (r integer, p daterange, FOREIGN KEY (r, PERIOD p) REFERENCES rooms (id, open))", "42830"),
        ("CREATE TABLE a (r integer, p daterange, FOREIGN KEY (r, p) REFERENCES rooms (id, PERIOD open))", "42830"),
        ("CREATE TABLE a (r integer, p daterange, FOREIGN KEY (r, p) REFERENCES rooms)", "42830"),
        ("CREATE TABLE a (r integer, p daterange, FOREIGN KEY (r, PERIOD p) REFERENCES rooms ON DELETE CASCADE)", "0A000"),
    ] {
        assert_eq!(state(&mut session, sql), code, "{sql}");
    }
}

#[test]
fn a_constraint_not_enforced_is_kept_and_never_checked() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE parent (id integer PRIMARY KEY)",
            "CREATE TABLE child (id integer PRIMARY KEY, parent integer REFERENCES parent NOT ENFORCED, \
             n integer CONSTRAINT positive CHECK (n > 0) NOT ENFORCED)",
            "INSERT INTO child VALUES (1, 7, -1)",
        ],
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT conname, conenforced, convalidated, pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conrelid = 'child'::regclass AND contype IN ('c', 'f') ORDER BY 1"
        ),
        [
            "child_parent_fkey|f|f|FOREIGN KEY (parent) REFERENCES parent(id) NOT ENFORCED",
            "positive|f|f|CHECK ((n > 0)) NOT ENFORCED",
        ]
    );
    assert_eq!(
        message(&mut session, "ALTER TABLE child VALIDATE CONSTRAINT positive"),
        "cannot validate NOT ENFORCED constraint"
    );
    assert_eq!(state(&mut session, "ALTER TABLE child ALTER CONSTRAINT positive ENFORCED"), "42809");
    assert_eq!(state(&mut session, "ALTER TABLE child ALTER CONSTRAINT child_parent_fkey ENFORCED"), "23503");
    run(
        &mut session,
        &["INSERT INTO parent VALUES (7)", "ALTER TABLE child ALTER CONSTRAINT child_parent_fkey ENFORCED"],
    );
    assert_eq!(state(&mut session, "INSERT INTO child VALUES (2, 8, 1)"), "23503");
    run(
        &mut session,
        &["ALTER TABLE child ALTER CONSTRAINT child_parent_fkey NOT ENFORCED", "INSERT INTO child VALUES (2, 8, 1)"],
    );
    assert_eq!(state(&mut session, "CREATE TABLE k (id integer PRIMARY KEY NOT ENFORCED)"), "42601");
}

#[test]
fn not_null_constraints_have_names_that_can_be_given_renamed_and_dropped() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &["CREATE TABLE people (id integer PRIMARY KEY, name text CONSTRAINT named NOT NULL, age integer NOT NULL, note text)"],
    );
    let names = "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint \
                 WHERE conrelid = 'people'::regclass AND contype = 'n' ORDER BY 1";
    assert_eq!(
        rows(&mut session, names),
        ["named|NOT NULL name", "people_age_not_null|NOT NULL age", "people_id_not_null|NOT NULL id"]
    );
    run(
        &mut session,
        &[
            "ALTER TABLE people RENAME CONSTRAINT people_age_not_null TO aged",
            "ALTER TABLE people DROP CONSTRAINT named",
            "INSERT INTO people VALUES (1, NULL, 3, NULL)",
        ],
    );
    assert_eq!(rows(&mut session, names), ["aged|NOT NULL age", "people_id_not_null|NOT NULL id"]);
    assert_eq!(state(&mut session, "ALTER TABLE people ADD CONSTRAINT noted NOT NULL note"), "23502");
    run(&mut session, &["ALTER TABLE people ADD CONSTRAINT noted NOT NULL note NOT VALID"]);
    assert_eq!(state(&mut session, "INSERT INTO people VALUES (2, 'b', 3, NULL)"), "23502");
    assert_eq!(state(&mut session, "ALTER TABLE people VALIDATE CONSTRAINT noted"), "23502");
    assert_eq!(state(&mut session, "ALTER TABLE people ADD CONSTRAINT again NOT NULL note"), "55000");
    run(
        &mut session,
        &["UPDATE people SET note = ''", "ALTER TABLE people VALIDATE CONSTRAINT noted", "ALTER TABLE people RENAME TO folk"],
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT conname, convalidated FROM pg_constraint WHERE conrelid = 'folk'::regclass AND contype = 'n' ORDER BY 1"
        ),
        ["aged|t", "noted|t", "people_id_not_null|t"]
    );
}

#[test]
fn a_no_inherit_not_null_stays_with_its_table_until_it_is_made_to_inherit() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE top (a integer CONSTRAINT mine NOT NULL NO INHERIT, b integer CONSTRAINT ours NOT NULL)",
            "CREATE TABLE below () INHERITS (top)",
            "INSERT INTO below VALUES (NULL, 1)",
        ],
    );
    assert_eq!(state(&mut session, "INSERT INTO below VALUES (1, NULL)"), "23502");
    assert_eq!(state(&mut session, "INSERT INTO top VALUES (NULL, 1)"), "23502");
    assert_eq!(state(&mut session, "ALTER TABLE below DROP CONSTRAINT ours"), "42P16");
    assert_eq!(state(&mut session, "ALTER TABLE top ALTER CONSTRAINT mine INHERIT"), "23502");
    run(&mut session, &["DELETE FROM below", "ALTER TABLE top ALTER CONSTRAINT mine INHERIT"]);
    assert_eq!(state(&mut session, "INSERT INTO below VALUES (NULL, 1)"), "23502");
    assert_eq!(
        rows(
            &mut session,
            "SELECT conname FROM pg_constraint WHERE conrelid = 'below'::regclass AND contype = 'n' ORDER BY 1"
        ),
        ["mine", "ours"]
    );
}

#[test]
fn partitions_take_the_names_and_the_enforcement_of_their_parent() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE regions (id integer PRIMARY KEY)",
            "CREATE TABLE sales (id integer CONSTRAINT kept NOT NULL, region integer, \
             CONSTRAINT to_region FOREIGN KEY (region) REFERENCES regions NOT ENFORCED) PARTITION BY RANGE (id)",
            "CREATE TABLE sales_low PARTITION OF sales FOR VALUES FROM (0) TO (10)",
            "INSERT INTO sales VALUES (1, 5)",
        ],
    );
    assert_eq!(state(&mut session, "ALTER TABLE sales ALTER CONSTRAINT to_region ENFORCED"), "23503");
    run(
        &mut session,
        &["INSERT INTO regions VALUES (5)", "ALTER TABLE sales ALTER CONSTRAINT to_region ENFORCED"],
    );
    assert_eq!(state(&mut session, "INSERT INTO sales_low VALUES (2, 6)"), "23503");
    assert_eq!(
        one(
            &mut session,
            "SELECT conname FROM pg_constraint WHERE conrelid = 'sales_low'::regclass AND contype = 'n'"
        ),
        "kept"
    );
}

#[test]
fn a_dump_brings_every_kind_back() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, BOOKINGS);
    run(
        &mut session,
        &[
            "INSERT INTO bookings VALUES (1, 1, '[2026-01-20,2026-02-10)')",
            "CREATE TABLE loose (a integer, b integer CONSTRAINT b_set NOT NULL, c integer NOT NULL NO INHERIT, \
             CONSTRAINT a_big CHECK (a > 100) NOT ENFORCED)",
            "INSERT INTO loose VALUES (NULL, 1, 1)",
            "ALTER TABLE loose ADD CONSTRAINT a_later NOT NULL a NOT VALID",
        ],
    );
    let script = dump(&mut session);
    let copy = MemoryStore::default();
    let mut restored = Session::new(&copy);
    let report = restore_dump(&mut restored, &mut script.as_bytes(), RestoreOptions::default(), &mut |_| {});
    assert!(report.succeeded(), "{report:?}\n{script}");
    let constraints = "SELECT conrelid::regclass, conname, contype, conenforced, convalidated, conperiod, connoinherit, \
                       pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid <> 0 ORDER BY conrelid::regclass::text, conname";
    assert_eq!(rows(&mut restored, constraints), rows(&mut session, constraints), "{script}");
    assert_eq!(dump(&mut restored), script);
}

#[test]
fn a_generation_expression_changes_under_a_key() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE doubled (n integer, twice integer GENERATED ALWAYS AS (n * 2) STORED PRIMARY KEY, \
             seen integer GENERATED ALWAYS AS (n + 1) VIRTUAL)",
            "INSERT INTO doubled (n) VALUES (1), (2), (3)",
            "ALTER TABLE doubled ALTER COLUMN twice SET EXPRESSION AS (n * 20)",
        ],
    );
    assert_eq!(rows(&mut session, "SELECT n, seen FROM doubled WHERE twice = 40"), ["2|3"]);
    assert_eq!(state(&mut session, "ALTER TABLE doubled ALTER COLUMN twice SET EXPRESSION AS (n / 10)"), "23505");
    assert_eq!(rows(&mut session, "SELECT twice FROM doubled ORDER BY twice"), ["20", "40", "60"]);
    assert_eq!(state(&mut session, "ALTER TABLE doubled ALTER COLUMN seen DROP EXPRESSION"), "0A000");
}

#[test]
fn sql_server_turns_constraints_off_and_trusts_only_checked_rows() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::SqlServer);
    run(
        &mut session,
        &[
            "CREATE TABLE a (id int PRIMARY KEY, n int CONSTRAINT ck_n CHECK (n > 0))",
            "ALTER TABLE a NOCHECK CONSTRAINT ck_n",
            "INSERT INTO a VALUES (1, -1)",
            "ALTER TABLE a CHECK CONSTRAINT ck_n",
        ],
    );
    let trust = "SELECT CAST(is_disabled AS int), CAST(is_not_trusted AS int) FROM sys.check_constraints";
    assert_eq!(rows(&mut session, trust), ["0|1"]);
    let refused = session.execute("INSERT INTO a VALUES (2, -1)", &mut |_| {}).unwrap_err();
    assert_eq!(refused.vendor_code(), Some(547), "{refused}");
    let refused = session.execute("ALTER TABLE a WITH CHECK CHECK CONSTRAINT ALL", &mut |_| {}).unwrap_err();
    assert_eq!(refused.vendor_code(), Some(547), "{refused}");
    run(&mut session, &["UPDATE a SET n = 1", "ALTER TABLE a WITH CHECK CHECK CONSTRAINT ALL"]);
    assert_eq!(rows(&mut session, trust), ["0|0"]);
    let missing = session.execute("ALTER TABLE a NOCHECK CONSTRAINT nothing", &mut |_| {}).unwrap_err();
    assert_eq!(missing.vendor_code(), Some(4917), "{missing}");
}

#[test]
fn oracle_disables_enables_and_leaves_rows_unvalidated() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    run(
        &mut session,
        &[
            "CREATE TABLE stock (id NUMBER PRIMARY KEY, qty NUMBER CONSTRAINT qty_ck CHECK (qty >= 0) DISABLE)",
            "INSERT INTO stock VALUES (1, -5)",
            "ALTER TABLE stock ENABLE NOVALIDATE CONSTRAINT qty_ck",
        ],
    );
    let shown = "SELECT status || ' ' || validated FROM user_constraints WHERE constraint_name = 'QTY_CK'";
    assert_eq!(one(&mut session, shown), "ENABLED NOT VALIDATED");
    assert_eq!(state(&mut session, "INSERT INTO stock VALUES (2, -1)"), "23514");
    assert_eq!(state(&mut session, "ALTER TABLE stock MODIFY CONSTRAINT qty_ck ENABLE VALIDATE"), "23514");
    run(
        &mut session,
        &["ALTER TABLE stock DISABLE CONSTRAINT qty_ck", "INSERT INTO stock VALUES (2, -1)"],
    );
    assert_eq!(one(&mut session, shown), "DISABLED NOT VALIDATED");
}

#[test]
fn mysql_checks_can_be_not_enforced() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::MySql);
    run(
        &mut session,
        &[
            "CREATE TABLE items (n int, CONSTRAINT small CHECK (n < 10) NOT ENFORCED)",
            "INSERT INTO items VALUES (11)",
        ],
    );
    let refused = session.execute("ALTER TABLE items ALTER CHECK small ENFORCED", &mut |_| {}).unwrap_err();
    assert_eq!(refused.vendor_code(), Some(3819), "{refused}");
    run(&mut session, &["DELETE FROM items", "ALTER TABLE items ALTER CHECK small ENFORCED"]);
    let refused = session.execute("INSERT INTO items VALUES (12)", &mut |_| {}).unwrap_err();
    assert_eq!(refused.vendor_code(), Some(3819), "{refused}");
}
