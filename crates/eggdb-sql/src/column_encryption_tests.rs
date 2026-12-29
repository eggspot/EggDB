use crate::memory_store::MemoryStore;
use crate::store::{KeyValueRead, KeyValueStore, ScanDirection};
use crate::tests::render;
use crate::{Dialect, Session, SqlError};

fn try_run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut out = Vec::new();
    session.execute(sql, &mut |result| out.push(render(&result)))?;
    Ok(out.join("\n"))
}

fn run(session: &mut Session<'_>, sql: &str) -> String {
    try_run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn store_shows(store: &MemoryStore, text: &str) -> bool {
    let reader = store.begin_read().unwrap();
    let mut found = false;
    let holds = |bytes: &[u8]| {
        bytes
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    };
    reader
        .scan(
            &[],
            &[0xff; 9],
            ScanDirection::Forward,
            &mut |key, value| {
                found |= holds(key) || holds(value);
                Ok(!found)
            },
        )
        .unwrap();
    found
}

fn people(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    run(
        &mut session,
        "CREATE TABLE people (id int PRIMARY KEY, name text, ssn text);
         INSERT INTO people VALUES (1, 'Ada', '078-05-1120'), (2, 'Grace', '219-09-9999'), (3, 'Edsger', NULL)",
    );
    session
}

#[test]
fn an_encrypted_column_reads_as_before_and_is_not_in_the_store() {
    let store = MemoryStore::default();
    let mut session = people(&store);
    assert!(store_shows(&store, "078-05-1120"));
    run(
        &mut session,
        "ALTER TABLE people ALTER COLUMN ssn SET (eggdb.encrypted = 'on')",
    );
    assert!(!store_shows(&store, "078-05-1120"));
    assert!(store_shows(&store, "Grace"));
    run(
        &mut session,
        "INSERT INTO people VALUES (4, 'Barbara', '123-45-6789')",
    );
    run(
        &mut session,
        "UPDATE people SET ssn = '987-65-4321' WHERE id = 3",
    );
    run(&mut session, "ANALYZE people");
    assert!(!store_shows(&store, "123-45-6789") && !store_shows(&store, "987-65-4321"));
    assert_eq!(
        run(&mut session, "SELECT ssn FROM people ORDER BY id"),
        "ssn\n078-05-1120\n219-09-9999\n987-65-4321\n123-45-6789\nSELECT 4"
    );
    assert_eq!(
        run(
            &mut session,
            "SELECT name FROM people WHERE ssn = '123-45-6789'"
        ),
        "name\nBarbara\nSELECT 1"
    );
    run(
        &mut session,
        "ALTER TABLE people ALTER COLUMN ssn SET (eggdb.encrypted = 'off')",
    );
    assert!(store_shows(&store, "123-45-6789"));
}

#[test]
fn a_unique_index_over_an_encrypted_column_holds_hashes_only() {
    let store = MemoryStore::default();
    let mut session = people(&store);
    run(
        &mut session,
        "ALTER TABLE people ADD CONSTRAINT people_ssn UNIQUE (ssn)",
    );
    let refused = try_run(
        &mut session,
        "ALTER TABLE people ALTER COLUMN ssn SET (eggdb.encrypted = 'on')",
    )
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("an index over it would show its values"),
        "{refused}"
    );
    run(
        &mut session,
        "ALTER TABLE people ALTER COLUMN ssn SET (eggdb.encrypted = 'deterministic')",
    );
    assert!(!store_shows(&store, "078-05-1120"));
    let twice = try_run(
        &mut session,
        "INSERT INTO people VALUES (5, 'Imposter', '078-05-1120')",
    )
    .unwrap_err();
    assert_eq!(twice.state().code(), "23505");
    run(
        &mut session,
        "INSERT INTO people VALUES (6, 'Alan', '111-22-3333')",
    );
    for (wanted, name) in [("111-22-3333", "Alan"), ("219-09-9999", "Grace")] {
        assert_eq!(
            run(
                &mut session,
                &format!("SELECT name FROM people WHERE ssn = '{wanted}'")
            ),
            format!("name\n{name}\nSELECT 1")
        );
    }
    assert_eq!(
        run(
            &mut session,
            "SELECT name FROM people WHERE ssn > '1' ORDER BY ssn"
        ),
        "name\nAlan\nGrace\nSELECT 2"
    );
    assert!(try_run(&mut session, "CREATE INDEX ON people (lower(ssn))").is_err());
    assert!(try_run(&mut session, "CREATE INDEX ON people (name) INCLUDE (ssn)").is_err());
}

#[test]
fn a_tenant_s_destroyed_key_takes_only_its_values_away() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE notes (id int PRIMARY KEY, tenant text, body text);
         ALTER TABLE notes ALTER COLUMN body SET (eggdb.encrypted = 'per tenant');
         INSERT INTO notes VALUES (1, 'acme', 'merger'), (2, 'globex', 'laser'), (3, 'acme', 'layoffs')",
    );
    assert!(!store_shows(&store, "merger"));
    assert_eq!(
        run(&mut session, "SELECT body FROM notes ORDER BY id"),
        "body\nmerger\nlaser\nlayoffs\nSELECT 3"
    );
    assert!(try_run(&mut session, "ALTER TABLE notes DROP COLUMN tenant").is_err());
    run(
        &mut session,
        "ALTER TABLE notes ALTER COLUMN body SET (eggdb.destroy_key_of = 'acme')",
    );
    assert_eq!(
        run(&mut session, "SELECT body FROM notes ORDER BY id"),
        "body\nNULL\nlaser\nNULL\nSELECT 3"
    );
    let refused = try_run(
        &mut session,
        "INSERT INTO notes VALUES (4, 'acme', 'again')",
    )
    .unwrap_err();
    assert!(refused.to_string().contains("was destroyed"), "{refused}");
    run(
        &mut session,
        "INSERT INTO notes VALUES (5, 'globex', 'shrink ray')",
    );
    assert!(
        try_run(
            &mut session,
            "ALTER TABLE notes ALTER COLUMN body SET (eggdb.destroy_key_of = 'initech')"
        )
        .is_err()
    );
}

#[test]
fn a_rolled_back_key_is_not_used_again() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        "CREATE TABLE notes (id int PRIMARY KEY, tenant text, body text);
         ALTER TABLE notes ALTER COLUMN body SET (eggdb.encrypted = 'per tenant')",
    );
    run(
        &mut session,
        "BEGIN; INSERT INTO notes VALUES (1, 'acme', 'draft'); ROLLBACK",
    );
    run(
        &mut session,
        "INSERT INTO notes VALUES (1, 'acme', 'final')",
    );
    let mut other = Session::new(&store);
    assert_eq!(
        run(&mut other, "SELECT body FROM notes"),
        "body\nfinal\nSELECT 1"
    );
}

#[test]
fn keys_rows_and_references_cannot_be_encrypted() {
    let store = MemoryStore::default();
    let mut session = people(&store);
    run(
        &mut session,
        "CREATE TABLE cards (number text UNIQUE, holder int REFERENCES people (id));
         CREATE TABLE uses (card text REFERENCES cards (number))",
    );
    for (table, column, why) in [
        ("people", "id", "primary key"),
        ("cards", "holder", "foreign key"),
        ("cards", "number", "references it"),
    ] {
        let sql = format!(
            "ALTER TABLE {table} ALTER COLUMN {column} SET (eggdb.encrypted = 'deterministic')"
        );
        let error = try_run(&mut session, &sql).unwrap_err().to_string();
        assert!(error.contains(why), "{sql}: {error}");
    }
}

#[test]
fn oracle_s_encrypted_columns_need_an_open_keystore() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    run(
        &mut session,
        "ADMINISTER KEY MANAGEMENT CREATE KEYSTORE IDENTIFIED BY \"first pass\"",
    );
    run(
        &mut session,
        "CREATE TABLE staff (id NUMBER PRIMARY KEY, salary NUMBER(8) ENCRYPT USING 'AES256' NO SALT, note VARCHAR2(40))",
    );
    run(&mut session, "INSERT INTO staff VALUES (1, 90000, 'x')");
    assert_eq!(
        run(
            &mut session,
            "SELECT column_name, salt FROM user_encrypted_columns"
        ),
        "COLUMN_NAME|SALT\nSALARY|NO\nSELECT 1"
    );
    run(&mut session, "ALTER TABLE staff MODIFY (note ENCRYPT)");
    run(&mut session, "ALTER TABLE staff REKEY");
    run(
        &mut session,
        "ADMINISTER KEY MANAGEMENT SET KEYSTORE CLOSE IDENTIFIED BY \"first pass\"",
    );
    let closed = try_run(&mut session, "SELECT salary FROM staff").unwrap_err();
    assert_eq!(closed.vendor_code(), Some(28365));
    assert!(try_run(&mut session, "INSERT INTO staff VALUES (2, 1, 'y')").is_err());
    assert!(
        try_run(
            &mut session,
            "ADMINISTER KEY MANAGEMENT SET KEYSTORE OPEN IDENTIFIED BY \"other\""
        )
        .is_err()
    );
    run(
        &mut session,
        "ADMINISTER KEY MANAGEMENT SET KEYSTORE OPEN IDENTIFIED BY \"first pass\"",
    );
    run(
        &mut session,
        "ADMINISTER KEY MANAGEMENT SET KEY IDENTIFIED BY \"first pass\" WITH BACKUP",
    );
    run(
        &mut session,
        "ADMINISTER KEY MANAGEMENT ALTER KEYSTORE PASSWORD IDENTIFIED BY \"first pass\" SET \"second pass\" WITH BACKUP",
    );
    assert_eq!(
        run(&mut session, "SELECT salary FROM staff"),
        "SALARY\n90000\nSELECT 1"
    );
    run(
        &mut session,
        "ALTER TABLE staff MODIFY (salary DECRYPT, note DECRYPT)",
    );
    assert_eq!(
        run(&mut session, "SELECT salary FROM staff"),
        "SALARY\n90000\nSELECT 1"
    );
}

#[test]
fn a_dropped_table_leaves_no_key_behind() {
    let store = MemoryStore::default();
    let mut session = people(&store);
    run(
        &mut session,
        "ALTER TABLE people ALTER COLUMN ssn SET (eggdb.encrypted = 'on')",
    );
    run(&mut session, "DROP TABLE people");
    let reader = store.begin_read().unwrap();
    let mut prefix = crate::encoding::NAMESPACE.to_vec();
    prefix.extend_from_slice(&[crate::key_vault::KEY_VAULT_SPACE, 1]);
    let mut keys = 0;
    reader
        .scan(
            &prefix,
            &crate::encoding::prefix_end(&prefix),
            ScanDirection::Forward,
            &mut |_, _| {
                keys += 1;
                Ok(true)
            },
        )
        .unwrap();
    assert_eq!(keys, 0);
}

#[test]
fn a_database_without_a_file_says_so() {
    let store = MemoryStore::default();
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    let error = try_run(
        &mut oracle,
        "ALTER TABLESPACE users ENCRYPTION ONLINE USING 'AES256' ENCRYPT",
    )
    .unwrap_err();
    assert!(error.to_string().contains("no file"), "{error}");
    let mut mysql = Session::with_dialect(&store, Dialect::MySql);
    let error = try_run(
        &mut mysql,
        "CREATE TABLE t (id int PRIMARY KEY) ENCRYPTION='Y'",
    )
    .unwrap_err();
    assert_eq!(error.vendor_code(), Some(3185));
    run(
        &mut mysql,
        "CREATE TABLE t (id int PRIMARY KEY) ENCRYPTION='N'",
    );
    let mut tsql = Session::with_dialect(&store, Dialect::SqlServer);
    let error = try_run(&mut tsql, "ALTER DATABASE eggdb SET ENCRYPTION ON").unwrap_err();
    assert_eq!(error.vendor_code(), Some(33107));
}
