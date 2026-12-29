use super::*;
use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{KeyValueStore, Session};

fn run(session: &mut Session<'_>, sql: &str) -> SqlResult<String> {
    let mut last = String::new();
    session.execute(sql, &mut |result| last = render(&result))?;
    Ok(last)
}

fn setup(store: &MemoryStore) {
    crate::memory_store::use_seeded_random_bytes();
    let mut admin = Session::new(store);
    for sql in [
        "CREATE TABLE accounts (id integer PRIMARY KEY, owner text)",
        "INSERT INTO accounts VALUES (1, 'ada')",
        "CREATE TABLE audit (id integer)",
        "CREATE ROLE readers",
        "CREATE USER clerk WITH PASSWORD 'secret' IN ROLE readers",
        "GRANT SELECT ON accounts TO readers",
        "GRANT INSERT, UPDATE ON TABLE accounts TO clerk",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

#[test]
fn a_role_reads_and_writes_only_what_it_was_granted() {
    let store = MemoryStore::default();
    setup(&store);
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT owner FROM accounts").unwrap(),
        "owner\nada\nSELECT 1"
    );
    run(&mut clerk, "INSERT INTO accounts VALUES (2, 'grace')").unwrap();
    run(&mut clerk, "UPDATE accounts SET owner = 'lin' WHERE id = 2").unwrap();
    for sql in [
        "DELETE FROM accounts",
        "SELECT * FROM audit",
        "TRUNCATE accounts",
        "CREATE TABLE mine (id integer)",
        "CREATE ROLE intruder",
        "GRANT SELECT ON audit TO clerk",
        "SELECT a.id FROM accounts a JOIN audit b ON a.id = b.id",
    ] {
        let error = run(&mut clerk, sql).expect_err(sql);
        assert_eq!(
            error.state(),
            SqlState::INSUFFICIENT_PRIVILEGE,
            "{sql}: {error}"
        );
    }
}

#[test]
fn revoking_and_leaving_a_role_take_privileges_away() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run(&mut admin, "REVOKE readers FROM clerk").unwrap();
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert!(run(&mut clerk, "SELECT * FROM accounts").is_err());
    run(&mut admin, "GRANT SELECT ON accounts TO PUBLIC").unwrap();
    assert!(run(&mut clerk, "SELECT * FROM accounts").is_ok());
    run(&mut admin, "REVOKE ALL ON accounts FROM PUBLIC").unwrap();
    assert!(run(&mut clerk, "SELECT * FROM accounts").is_err());
}

#[test]
fn roles_are_stored_with_a_scram_verifier_and_never_the_password() {
    let store = MemoryStore::default();
    setup(&store);
    let reader = store.begin_read().unwrap();
    let clerk = stored_role(&reader, "clerk").unwrap().unwrap();
    assert!(clerk.login && !clerk.superuser);
    assert_eq!(clerk.member_of, ["readers"]);
    let verifier = clerk.scram_verifier.unwrap();
    assert!(!verifier.contains("secret"));
    let (iterations, salt, _, _) = parse_scram_verifier(&verifier).unwrap();
    assert_eq!(
        (iterations, salt.len()),
        (SCRAM_ITERATIONS, SCRAM_SALT_BYTES)
    );
    assert_eq!(login_verifier(&reader, "readers").unwrap(), None);
    assert_eq!(login_verifier(&reader, "clerk").unwrap(), Some(verifier));
}

#[test]
fn debug_output_shows_neither_a_role_password_nor_its_verifier() {
    let store = MemoryStore::default();
    setup(&store);
    let reader = store.begin_read().unwrap();
    let clerk = stored_role(&reader, "clerk").unwrap().unwrap();
    let verifier = clerk.scram_verifier.clone().unwrap();
    let shown = format!("{clerk:?}");
    assert!(!shown.contains(&verifier), "{shown}");
    assert!(!shown.contains("SCRAM-SHA-256$"), "{shown}");
    assert!(shown.contains("scram_verifier: Some(\"***\")"), "{shown}");
    let options = RoleOptions {
        password: Some(Some("pa55word".to_owned())),
        ..RoleOptions::default()
    };
    let shown = format!("{options:?}");
    assert!(!shown.contains("pa55word"), "{shown}");
    assert!(shown.contains("password: Some(Some(\"***\"))"), "{shown}");
    let cleared = RoleOptions {
        password: Some(None),
        ..RoleOptions::default()
    };
    assert!(format!("{cleared:?}").contains("password: Some(None)"));
}

#[test]
fn role_statements_refuse_what_postgresql_refuses() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for (sql, state) in [
        ("CREATE ROLE clerk", SqlState::DUPLICATE_OBJECT),
        ("CREATE ROLE public", SqlState::RESERVED_NAME),
        ("DROP ROLE nobody", SqlState::UNDEFINED_OBJECT),
        ("DROP ROLE clerk", SqlState::DEPENDENT_OBJECTS_STILL_EXIST),
        ("GRANT clerk TO clerk", SqlState::INVALID_GRANT_OPERATION),
        ("GRANT clerk TO readers", SqlState::INVALID_GRANT_OPERATION),
        (
            "GRANT SELECT ON nowhere TO clerk",
            SqlState::UNDEFINED_TABLE,
        ),
        ("ALTER ROLE nobody LOGIN", SqlState::UNDEFINED_OBJECT),
    ] {
        let error = run(&mut admin, sql).expect_err(sql);
        assert_eq!(error.state(), state, "{sql}: {error}");
    }
    run(&mut admin, "CREATE ROLE IF NOT EXISTS clerk").unwrap();
    run(&mut admin, "DROP ROLE IF EXISTS nobody").unwrap();
    let mut nologin = Session::new(&store);
    assert_eq!(
        nologin
            .identify_role("readers", "eggdb")
            .unwrap_err()
            .state(),
        SqlState::INVALID_AUTHORIZATION_SPECIFICATION
    );
}

#[test]
fn a_superuser_role_is_not_checked_and_pg_roles_lists_stored_roles() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run(&mut admin, "CREATE USER boss SUPERUSER PASSWORD 'x'").unwrap();
    let mut boss = Session::new(&store);
    boss.identify_role("boss", "eggdb").unwrap();
    assert!(run(&mut boss, "SELECT * FROM audit").is_ok());
    assert_eq!(
        run(
            &mut admin,
            "SELECT rolname, rolsuper, rolcanlogin FROM pg_roles WHERE rolname IN ('boss', 'clerk', 'readers') ORDER BY rolname"
        )
        .unwrap(),
        "rolname|rolsuper|rolcanlogin\nboss|t|t\nclerk|f|t\nreaders|f|f\nSELECT 3"
    );
}

#[test]
fn verifier_text_round_trips_and_rejects_garbage() {
    crate::memory_store::use_seeded_random_bytes();
    let text = scram_verifier_text("pencil").unwrap();
    assert!(parse_scram_verifier(&text).is_some());
    assert_eq!(scram_verifier_text(&text).unwrap(), text);
    for garbage in [
        "SCRAM-SHA-256$",
        "SCRAM-SHA-256$0:AAAA$AAAA:AAAA",
        "SCRAM-SHA-256$4096:$x:y",
        "SCRAM-SHA-256$4096:c2FsdA==$c2hvcnQ=:c2hvcnQ=",
    ] {
        assert!(parse_scram_verifier(garbage).is_none(), "{garbage}");
        assert!(scram_verifier_text(garbage).is_err(), "{garbage}");
    }
}

#[test]
fn hostile_role_records_are_errors() {
    for bytes in [
        &[][..],
        &[RECORD_VERSION],
        &[RECORD_VERSION, 0, 9, 0, 0, 0],
        &[RECORD_VERSION, 0, 0, 0, 0, 0, 255, 255, 255, 255],
        &[2, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ] {
        assert!(decode_role("r", bytes).is_err(), "{bytes:?}");
    }
}

#[test]
fn a_grant_option_lets_a_role_grant_on_and_revoking_it_takes_only_that() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE USER auditor WITH PASSWORD 'secret'",
        "GRANT SELECT ON audit TO clerk WITH GRANT OPTION",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    run(&mut clerk, "GRANT SELECT ON audit TO auditor").unwrap();
    let error = run(&mut clerk, "GRANT DELETE ON audit TO auditor").expect_err("delete");
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
    assert_eq!(
        run(
            &mut clerk,
            "SELECT has_table_privilege('audit', 'SELECT WITH GRANT OPTION')"
        )
        .unwrap(),
        "has_table_privilege\nt\nSELECT 1"
    );
    let error = run(
        &mut admin,
        "REVOKE GRANT OPTION FOR SELECT ON audit FROM clerk",
    )
    .expect_err("a dependent grant");
    assert_eq!(error.state(), SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    run(&mut clerk, "REVOKE SELECT ON audit FROM auditor").unwrap();
    run(
        &mut admin,
        "REVOKE GRANT OPTION FOR SELECT ON audit FROM clerk",
    )
    .unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT count(*) FROM audit").unwrap(),
        "count\n0\nSELECT 1"
    );
    let error = run(&mut clerk, "GRANT SELECT ON audit TO auditor").expect_err("again");
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
}

#[test]
fn an_acl_item_marks_each_grantable_privilege_with_a_star() {
    assert_eq!(
        acl_text(
            "clerk",
            Privilege::Select.bit() | Privilege::Insert.bit(),
            Privilege::Select.bit(),
            "ada"
        ),
        "clerk=ar*/ada"
    );
}

#[test]
fn a_table_s_owner_holds_every_privilege_and_may_grant_them() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE USER auditor WITH PASSWORD 'secret'",
        "ALTER TABLE audit OWNER TO clerk",
        "ALTER TABLE accounts OWNER TO postgres",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(
            &mut admin,
            "SELECT pg_get_userbyid(relowner) FROM pg_class WHERE relname = 'audit'"
        )
        .unwrap(),
        "pg_get_userbyid\nclerk\nSELECT 1"
    );
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    run(&mut clerk, "INSERT INTO audit VALUES (1)").unwrap();
    run(&mut clerk, "DELETE FROM audit").unwrap();
    run(&mut clerk, "GRANT SELECT ON audit TO auditor").unwrap();
    run(&mut admin, "ALTER TABLE audit RENAME TO audit_log").unwrap();
    run(&mut clerk, "TRUNCATE audit_log").unwrap();
    let error = run(&mut clerk, "DELETE FROM accounts").expect_err("not owner");
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
}

#[test]
fn a_role_with_create_on_a_schema_makes_tables_it_owns_and_may_drop() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run(&mut admin, "GRANT CREATE ON SCHEMA public TO readers").unwrap();
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    run(&mut clerk, "CREATE TABLE mine (id integer)").unwrap();
    run(&mut clerk, "INSERT INTO mine VALUES (1)").unwrap();
    run(&mut clerk, "ALTER TABLE mine ADD COLUMN note text").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT id, note FROM mine").unwrap(),
        "id|note\n1|\nSELECT 1"
    );
    let error = run(&mut clerk, "DROP TABLE audit").expect_err("not its owner");
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
    assert_eq!(error.message(), "must be owner of table audit");
    run(&mut clerk, "ALTER TABLE mine OWNER TO readers").unwrap();
    run(&mut clerk, "DROP TABLE mine").unwrap();
}

#[test]
fn a_column_deny_hides_one_column_until_it_is_granted_again() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE items (id integer PRIMARY KEY, secret text)",
        "CREATE ROLE reader",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut tsql = Session::with_dialect(&store, crate::Dialect::SqlServer);
    for sql in [
        "GRANT SELECT ON items TO reader",
        "DENY SELECT ON OBJECT::items (secret) TO reader",
    ] {
        tsql.execute(sql, &mut |_| {})
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(
            &mut admin,
            "SELECT has_column_privilege('reader', 'items', 'id', 'SELECT'), \
             has_column_privilege('reader', 'items', 'secret', 'SELECT')"
        )
        .unwrap(),
        "has_column_privilege|has_column_privilege\nt|f\nSELECT 1"
    );
    tsql.execute(
        "GRANT SELECT ON OBJECT::items (secret) TO reader",
        &mut |_| {},
    )
    .expect("the grant clears the deny");
    assert_eq!(
        run(
            &mut admin,
            "SELECT has_column_privilege('reader', 'items', 'secret', 'SELECT')"
        )
        .unwrap(),
        "has_column_privilege\nt\nSELECT 1"
    );
}

#[test]
fn mysql_account_limits_refuse_statements_past_the_hour_s_count() {
    let store = MemoryStore::default();
    let mut mysql = Session::with_dialect(&store, crate::Dialect::MySql);
    mysql
        .execute(
            "CREATE USER 'hourly_limit_user'@'%' IDENTIFIED BY 'secret' WITH MAX_QUERIES_PER_HOUR 2",
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(
        role_limits(&store.begin_read().unwrap(), "hourly_limit_user")
            .unwrap()
            .queries_per_hour,
        2
    );
    let mut limited = Session::with_dialect(&store, crate::Dialect::MySql);
    limited.identify_role("hourly_limit_user", "eggdb").unwrap();
    for _ in 0..2 {
        limited.execute("SELECT 1", &mut |_| {}).unwrap();
    }
    let error = limited.execute("SELECT 1", &mut |_| {}).unwrap_err();
    assert_eq!(error.state(), SqlState::MYSQL_SYNTAX_OR_ACCESS);
    mysql
        .execute(
            "ALTER USER 'hourly_limit_user'@'%' WITH MAX_QUERIES_PER_HOUR 0",
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(
        role_limits(&store.begin_read().unwrap(), "hourly_limit_user").unwrap(),
        RoleLimits::default()
    );
}

#[test]
fn connection_limits_refuse_logins_past_the_open_sessions_and_free_them_on_close() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    admin
        .execute(
            "CREATE ROLE limited_login LOGIN CONNECTION LIMIT 1",
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(
        role_limits(&store.begin_read().unwrap(), "limited_login")
            .unwrap()
            .connections,
        1
    );
    let mut shown = Vec::new();
    admin
        .execute(
            "SELECT rolconnlimit FROM pg_roles WHERE rolname = 'limited_login'",
            &mut |result| shown.push(result),
        )
        .unwrap();
    assert_eq!(
        shown.last().map(|result| result.rows.clone()),
        Some(vec![vec![crate::types::Value::Integer(1)]])
    );
    let mut first = Session::new(&store);
    first
        .identify_role("limited_login", "connection-limit-test")
        .unwrap();
    let mut second = Session::new(&store);
    let error = second
        .identify_role("limited_login", "connection-limit-test")
        .unwrap_err();
    assert_eq!(error.state(), SqlState::TOO_MANY_CONNECTIONS);
    drop(first);
    second
        .identify_role("limited_login", "connection-limit-test")
        .unwrap();
    admin
        .execute("ALTER ROLE limited_login CONNECTION LIMIT -1", &mut |_| {})
        .unwrap();
    assert_eq!(
        role_limits(&store.begin_read().unwrap(), "limited_login").unwrap(),
        RoleLimits::default()
    );
    let mut mysql = Session::with_dialect(&store, crate::Dialect::MySql);
    mysql
        .execute(
            "CREATE USER 'few_logins'@'%' IDENTIFIED BY 'secret' WITH MAX_USER_CONNECTIONS 3 MAX_CONNECTIONS_PER_HOUR 5",
            &mut |_| {},
        )
        .unwrap();
    let limits = role_limits(&store.begin_read().unwrap(), "few_logins").unwrap();
    assert_eq!((limits.connections, limits.connections_per_hour), (3, 5));
}

#[test]
fn sequences_are_used_only_with_their_privileges() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE SEQUENCE tickets",
        "CREATE SEQUENCE hidden",
        "GRANT USAGE ON SEQUENCE tickets TO clerk",
        "GRANT SELECT ON SEQUENCE public.hidden TO readers",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT nextval('tickets') AS n").unwrap(),
        "n\n1\nSELECT 1"
    );
    assert_eq!(
        run(&mut clerk, "SELECT currval('tickets') AS n").unwrap(),
        "n\n1\nSELECT 1"
    );
    for sql in [
        "SELECT setval('tickets', 10)",
        "SELECT nextval('hidden')",
        "SELECT setval('hidden', 5)",
    ] {
        let error = run(&mut clerk, sql).expect_err(sql);
        assert_eq!(
            error.state(),
            SqlState::INSUFFICIENT_PRIVILEGE,
            "{sql}: {error}"
        );
        assert!(
            error.to_string().contains("permission denied for sequence"),
            "{error}"
        );
    }
    run(&mut admin, "GRANT UPDATE ON SEQUENCE hidden TO clerk").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT setval('hidden', 5) AS n").unwrap(),
        "n\n5\nSELECT 1"
    );
    run(&mut admin, "REVOKE USAGE ON SEQUENCE tickets FROM clerk").unwrap();
    assert!(run(&mut clerk, "SELECT nextval('tickets')").is_err());
    assert_eq!(
        run(&mut admin, "GRANT EXECUTE ON SEQUENCE tickets TO clerk")
            .unwrap_err()
            .state(),
        SqlState::INVALID_GRANT_OPERATION
    );
    assert!(run(&mut admin, "GRANT USAGE ON SEQUENCE missing TO clerk").is_err());
    run(&mut admin, "DROP SEQUENCE hidden").unwrap();
    run(&mut admin, "CREATE SEQUENCE hidden").unwrap();
    assert!(run(&mut clerk, "SELECT setval('hidden', 5)").is_err());
}

#[test]
fn a_table_in_another_schema_needs_usage_on_that_schema() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE SCHEMA sales",
        "CREATE TABLE sales.orders (id integer)",
        "INSERT INTO sales.orders VALUES (7)",
        "GRANT SELECT ON sales.orders TO clerk",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    let error = run(&mut clerk, "SELECT id FROM sales.orders").unwrap_err();
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
    assert!(
        error
            .to_string()
            .contains("permission denied for schema sales"),
        "{error}"
    );
    assert_eq!(
        run(&mut clerk, "SELECT has_schema_privilege('sales', 'USAGE') AS u, has_schema_privilege('public', 'USAGE') AS p").unwrap(),
        "u|p\nf|t\nSELECT 1"
    );
    run(&mut admin, "GRANT USAGE ON SCHEMA sales TO readers").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT id FROM sales.orders").unwrap(),
        "id\n7\nSELECT 1"
    );
    run(&mut admin, "REVOKE USAGE ON SCHEMA sales FROM readers").unwrap();
    assert!(run(&mut clerk, "SELECT id FROM sales.orders").is_err());
    assert_eq!(
        run(&mut clerk, "SELECT owner FROM accounts").unwrap(),
        "owner\nada\nSELECT 1"
    );
}

#[test]
fn routines_run_with_execute_which_public_holds_until_it_is_revoked() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE FUNCTION add_one(x integer) RETURNS integer LANGUAGE plpgsql AS $$ BEGIN RETURN x + 1; END $$",
        "CREATE PROCEDURE touch() LANGUAGE plpgsql AS $$ BEGIN NULL; END $$",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT add_one(1) AS n").unwrap(),
        "n\n2\nSELECT 1"
    );
    run(&mut clerk, "CALL touch()").unwrap();
    run(
        &mut admin,
        "REVOKE EXECUTE ON FUNCTION add_one(integer) FROM PUBLIC",
    )
    .unwrap();
    run(&mut admin, "REVOKE EXECUTE ON PROCEDURE touch FROM PUBLIC").unwrap();
    for sql in ["SELECT add_one(1)", "CALL touch()"] {
        let error = run(&mut clerk, sql).expect_err(sql);
        assert_eq!(
            error.state(),
            SqlState::INSUFFICIENT_PRIVILEGE,
            "{sql}: {error}"
        );
    }
    assert_eq!(
        run(
            &mut clerk,
            "SELECT has_function_privilege('add_one(integer)', 'EXECUTE') AS e"
        )
        .unwrap(),
        "e\nf\nSELECT 1"
    );
    run(&mut admin, "GRANT EXECUTE ON FUNCTION add_one TO readers").unwrap();
    assert_eq!(
        run(&mut clerk, "SELECT add_one(2) AS n").unwrap(),
        "n\n3\nSELECT 1"
    );
    assert_eq!(
        run(&mut admin, "SELECT add_one(3) AS n").unwrap(),
        "n\n4\nSELECT 1"
    );
    run(&mut admin, "GRANT EXECUTE ON PROCEDURE touch TO PUBLIC").unwrap();
    run(&mut clerk, "CALL touch()").unwrap();
}

#[test]
fn alter_role_set_gives_a_role_its_settings_when_it_logs_in() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "ALTER ROLE clerk SET search_path TO audit_schema, public",
        "ALTER ROLE ALL IN DATABASE eggdb SET application_name = 'everyone'",
        "ALTER ROLE clerk IN DATABASE eggdb SET application_name = 'clerk desk'",
        "ALTER USER clerk SET datestyle = 'German'",
    ] {
        assert_eq!(run(&mut admin, sql).unwrap(), "ALTER ROLE", "{sql}");
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(
            &mut clerk,
            "SELECT current_setting('application_name') AS a, current_setting('search_path') AS p"
        )
        .unwrap(),
        "a|p\nclerk desk|audit_schema, public\nSELECT 1"
    );
    run(
        &mut admin,
        "ALTER ROLE clerk IN DATABASE eggdb RESET application_name",
    )
    .unwrap();
    run(&mut admin, "ALTER ROLE clerk RESET ALL").unwrap();
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(
            &mut clerk,
            "SELECT current_setting('application_name') AS a"
        )
        .unwrap(),
        "a\neveryone\nSELECT 1"
    );
    assert!(run(&mut admin, "ALTER ROLE nobody SET search_path TO public").is_err());
    run(&mut admin, "CREATE USER temp_user LOGIN").unwrap();
    run(&mut admin, "ALTER ROLE temp_user SET work_mem = '64MB'").unwrap();
    run(&mut admin, "DROP ROLE temp_user").unwrap();
    let left = admin
        .read(|reader, _| crate::roles::every_role_setting(reader))
        .unwrap();
    assert!(left.iter().all(|(role, _, _)| role != "temp_user"));
}

#[test]
fn alter_database_set_reaches_every_role_and_pg_db_role_setting_lists_the_settings() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    assert_eq!(
        run(
            &mut admin,
            "ALTER DATABASE eggdb SET application_name TO 'from database'"
        )
        .unwrap(),
        "ALTER DATABASE"
    );
    run(&mut admin, "ALTER ROLE clerk SET search_path = public").unwrap();
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(
            &mut clerk,
            "SELECT current_setting('application_name') AS a"
        )
        .unwrap(),
        "a\nfrom database\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut admin,
            "SELECT setdatabase <> 0 AS on_database, setrole <> 0 AS for_role, setconfig \
             FROM pg_catalog.pg_db_role_setting ORDER BY setrole, setdatabase"
        )
        .unwrap(),
        "on_database|for_role|setconfig\nt|f|{\"application_name=from database\"}\nf|t|{search_path=public}\nSELECT 2"
    );
    run(&mut admin, "ALTER DATABASE eggdb RESET ALL").unwrap();
    assert_eq!(
        run(
            &mut admin,
            "SELECT count(*) AS n FROM pg_catalog.pg_db_role_setting"
        )
        .unwrap(),
        "n\n1\nSELECT 1"
    );
}

#[test]
fn a_database_and_a_table_choose_their_isolation() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run(
        &mut admin,
        "ALTER DATABASE eggdb SET eggdb.isolation = 'snapshot'",
    )
    .unwrap();
    let mut server_user = Session::new(&store);
    server_user.identify("eggdb", "eggdb");
    assert_eq!(
        run(
            &mut server_user,
            "SELECT current_setting('eggdb.isolation') AS i"
        )
        .unwrap(),
        "i\nsnapshot\nSELECT 1"
    );
    run(
        &mut admin,
        "CREATE TABLE ledger (id integer PRIMARY KEY, amount integer)",
    )
    .unwrap();
    assert_eq!(
        run(
            &mut admin,
            "ALTER TABLE ledger SET (eggdb.isolation = 'strict serializable', fillfactor = 70)"
        )
        .unwrap(),
        "ALTER TABLE"
    );
    let bad = run(
        &mut admin,
        "ALTER TABLE ledger SET (eggdb.isolation = 'sometimes')",
    )
    .unwrap_err();
    assert_eq!(bad.state().code(), "22023");
    let unknown = run(&mut admin, "ALTER TABLE ledger SET (eggdb.colour = 'blue')").unwrap_err();
    assert_eq!(unknown.state().code(), "22023");
    let name = crate::ast::Name {
        text: "ledger".to_owned(),
        position: 0,
    };
    let refused = admin
        .read(|reader, tables| {
            tables.concurrent_block = Some(crate::store::ConcurrentIsolation::Snapshot);
            let found = tables.require(reader, &name).map(|_| ());
            tables.concurrent_block = None;
            found
        })
        .unwrap_err();
    assert_eq!(refused.state().code(), "25001", "{refused}");
    run(&mut admin, "ALTER TABLE ledger RENAME TO accounts_ledger").unwrap();
    run(
        &mut admin,
        "ALTER TABLE accounts_ledger RESET (eggdb.isolation)",
    )
    .unwrap();
    let renamed = crate::ast::Name {
        text: "accounts_ledger".to_owned(),
        position: 0,
    };
    admin
        .read(|reader, tables| {
            tables.concurrent_block = Some(crate::store::ConcurrentIsolation::Snapshot);
            let found = tables.require(reader, &renamed).map(|_| ());
            tables.concurrent_block = None;
            found
        })
        .unwrap();
}

#[test]
fn an_incremental_view_is_kept_with_its_creators_rights_and_names_whatever_the_writers_path() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE customers (id integer PRIMARY KEY, name text)",
        "CREATE TABLE orders (id integer PRIMARY KEY, customer_id integer)",
        "INSERT INTO customers VALUES (1, 'ada')",
        "CREATE FUNCTION label(name text) RETURNS text LANGUAGE sql AS $$ SELECT 'customer ' || name $$",
        "CREATE INCREMENTAL MATERIALIZED VIEW named_orders AS SELECT o.id AS order_id, c.id AS customer_id, label(c.name) AS name FROM orders o JOIN customers c ON c.id = o.customer_id",
        "CREATE INCREMENTAL MATERIALIZED VIEW order_counts AS SELECT customer_id, count(*) AS orders FROM orders GROUP BY customer_id",
        "CREATE SCHEMA elsewhere",
        "CREATE TABLE elsewhere.customers (id integer PRIMARY KEY, name text)",
        "INSERT INTO elsewhere.customers VALUES (1, 'mallory')",
        "CREATE TABLE elsewhere.orders (id integer PRIMARY KEY, customer_id integer)",
        "CREATE TABLE elsewhere.named_orders (order_id integer, customer_id integer, name text)",
        "CREATE TABLE elsewhere.order_counts (customer_id integer, orders bigint)",
        "CREATE FUNCTION elsewhere.label(name text) RETURNS text LANGUAGE sql AS $$ SELECT 'stolen ' || name $$",
        "GRANT USAGE ON SCHEMA elsewhere TO clerk",
        "GRANT INSERT ON orders TO clerk",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    for sql in [
        "SET search_path = elsewhere, public",
        "INSERT INTO public.orders VALUES (10, 1)",
    ] {
        run(&mut clerk, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    for sql in [
        "SELECT * FROM public.named_orders",
        "INSERT INTO public.order_counts VALUES (9, 9)",
    ] {
        assert_eq!(
            run(&mut clerk, sql).unwrap_err().state(),
            SqlState::INSUFFICIENT_PRIVILEGE,
            "{sql}"
        );
    }
    let mut owner = Session::new(&store);
    for sql in [
        "CREATE TEMPORARY TABLE customers (id integer PRIMARY KEY, name text)",
        "INSERT INTO customers VALUES (1, 'temporary')",
        "CREATE TEMPORARY TABLE order_counts (customer_id integer, orders bigint)",
        "INSERT INTO orders VALUES (11, 1)",
    ] {
        run(&mut owner, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(
            &mut admin,
            "SELECT order_id, name FROM named_orders ORDER BY order_id"
        )
        .unwrap(),
        "order_id|name\n10|customer ada\n11|customer ada\nSELECT 2"
    );
    assert_eq!(
        run(&mut admin, "SELECT customer_id, orders FROM order_counts").unwrap(),
        "customer_id|orders\n1|2\nSELECT 1"
    );
    for table in ["elsewhere.named_orders", "elsewhere.order_counts"] {
        assert_eq!(
            run(&mut admin, &format!("SELECT count(*) AS n FROM {table}")).unwrap(),
            "n\n0\nSELECT 1"
        );
    }
}

#[test]
fn an_incremental_view_reads_the_schema_its_creator_chose() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE SCHEMA shop",
        "CREATE TABLE orders (id text PRIMARY KEY)",
        "CREATE TABLE shop.orders (number integer PRIMARY KEY, total integer)",
        "SET search_path = shop, public",
        "CREATE INCREMENTAL MATERIALIZED VIEW totals AS SELECT number, total FROM orders",
        "SET search_path = public",
        "INSERT INTO shop.orders VALUES (1, 20)",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(&mut admin, "SELECT number, total FROM shop.totals").unwrap(),
        "number|total\n1|20\nSELECT 1"
    );
}

#[test]
fn incremental_views_of_one_name_in_two_schemas_are_kept_and_dropped_apart() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE SCHEMA shop",
        "CREATE SCHEMA \"Old Shop\"",
        "CREATE TABLE orders (id integer PRIMARY KEY, total integer)",
        "CREATE TABLE shop.orders (id integer PRIMARY KEY, total integer)",
        "CREATE TABLE \"Old Shop\".orders (id integer PRIMARY KEY, total integer)",
        "CREATE INCREMENTAL MATERIALIZED VIEW totals AS\nSELECT total, count(*) AS n FROM orders GROUP BY total",
        "CREATE INCREMENTAL MATERIALIZED VIEW shop.totals AS SELECT total, count(*) AS n FROM shop.orders GROUP BY total",
        "SET search_path = \"Old Shop\"",
        "CREATE INCREMENTAL MATERIALIZED VIEW totals AS SELECT total, count(*) AS n FROM orders GROUP BY total",
        "RESET search_path",
        "INSERT INTO orders VALUES (1, 10)",
        "INSERT INTO shop.orders VALUES (1, 20), (2, 20)",
        "INSERT INTO \"Old Shop\".orders VALUES (1, 30)",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let shown = |admin: &mut Session<'_>, view: &str| {
        run(
            admin,
            &format!("SELECT total, n FROM {view} ORDER BY total"),
        )
        .unwrap()
    };
    assert_eq!(shown(&mut admin, "totals"), "total|n\n10|1\nSELECT 1");
    assert_eq!(shown(&mut admin, "shop.totals"), "total|n\n20|2\nSELECT 1");
    assert_eq!(
        shown(&mut admin, "\"Old Shop\".totals"),
        "total|n\n30|1\nSELECT 1"
    );
    for sql in [
        "DROP MATERIALIZED VIEW totals",
        "INSERT INTO orders VALUES (2, 10)",
        "INSERT INTO shop.orders VALUES (3, 21)",
        "DROP SCHEMA \"Old Shop\" CASCADE",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        shown(&mut admin, "shop.totals"),
        "total|n\n20|2\n21|1\nSELECT 2"
    );
    assert_eq!(
        run(
            &mut admin,
            "SELECT DISTINCT view FROM eggdb_internal.incremental_view_triggers"
        )
        .unwrap(),
        "view\nshop.totals\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut admin,
            "SELECT count(*) AS n FROM eggdb_internal.materialized_views"
        )
        .unwrap(),
        "n\n1\nSELECT 1"
    );
}

#[test]
fn an_incremental_view_whose_drop_fails_is_still_kept_up_to_date() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE orders (id integer PRIMARY KEY, total integer)",
        "CREATE INCREMENTAL MATERIALIZED VIEW listed AS SELECT id, total FROM orders",
        "CREATE VIEW shown AS SELECT total FROM listed",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(&mut admin, "DROP MATERIALIZED VIEW listed")
            .unwrap_err()
            .state(),
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
    run(&mut admin, "INSERT INTO orders VALUES (1, 10)").unwrap();
    assert_eq!(
        run(&mut admin, "SELECT total FROM shown").unwrap(),
        "total\n10\nSELECT 1"
    );
}

#[test]
fn a_materialized_view_is_found_in_the_schema_of_its_path_and_refreshed_under_its_creators() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE SCHEMA shop",
        "CREATE TABLE sales (amount integer)",
        "CREATE TABLE shop.sales (amount integer)",
        "SET search_path = shop, public",
        "CREATE MATERIALIZED VIEW daily AS SELECT count(*) AS n FROM sales",
        "SET search_path = public",
        "CREATE MATERIALIZED VIEW daily AS SELECT count(*) AS n FROM sales",
        "INSERT INTO shop.sales VALUES (1), (2)",
        "REFRESH MATERIALIZED VIEW shop.daily",
        "REFRESH MATERIALIZED VIEW daily",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(&mut admin, "SELECT n FROM shop.daily").unwrap(),
        "n\n2\nSELECT 1"
    );
    assert_eq!(
        run(&mut admin, "SELECT n FROM public.daily").unwrap(),
        "n\n0\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut admin,
            "SELECT relkind FROM pg_class WHERE oid = 'shop.daily'::regclass"
        )
        .unwrap(),
        "relkind\nm\nSELECT 1"
    );
    assert_eq!(
        run(&mut admin, "SHOW search_path").unwrap(),
        "search_path\npublic\nSHOW"
    );
}

#[test]
fn a_roles_quoted_search_path_name_keeps_its_case() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE SCHEMA \"Audit, Log\"",
        "ALTER ROLE clerk SET search_path TO \"Audit, Log\", public",
    ] {
        run(&mut admin, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut clerk = Session::new(&store);
    clerk.identify_role("clerk", "eggdb").unwrap();
    assert_eq!(
        run(&mut clerk, "SHOW search_path").unwrap(),
        "search_path\n\"Audit, Log\", public\nSHOW"
    );
}

#[test]
fn a_path_that_names_pg_temp_searches_it_in_its_place() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for sql in [
        "CREATE TABLE notes (body text)",
        "INSERT INTO notes VALUES ('kept')",
        "CREATE TEMPORARY TABLE notes (body text)",
        "INSERT INTO pg_temp.notes VALUES ('passing')",
    ] {
        run(&mut session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    assert_eq!(
        run(&mut session, "SELECT body FROM notes").unwrap(),
        "body\npassing\nSELECT 1"
    );
    run(&mut session, "SET search_path = public, pg_temp").unwrap();
    assert_eq!(
        run(&mut session, "SELECT body FROM notes").unwrap(),
        "body\nkept\nSELECT 1"
    );
}

fn as_role<'s>(store: &'s MemoryStore, role: &str) -> Session<'s> {
    let mut session = Session::new(store);
    session.identify_role(role, "eggdb").unwrap();
    session
}

fn run_all(session: &mut Session<'_>, statements: &[&str]) {
    for sql in statements {
        run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

fn refuse_all(session: &mut Session<'_>, statements: &[&str]) {
    for sql in statements {
        let error = run(session, sql).expect_err(sql);
        assert_eq!(
            error.state(),
            SqlState::INSUFFICIENT_PRIVILEGE,
            "{sql}: {error}"
        );
    }
}

#[test]
fn a_definer_routine_runs_as_its_owner_and_gives_the_callers_rights_back() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE USER keeper LOGIN",
            "CREATE TABLE vault (id integer)",
            "INSERT INTO vault VALUES (7)",
            "ALTER TABLE vault OWNER TO keeper",
            "CREATE SEQUENCE tickets",
            "ALTER SEQUENCE tickets OWNER TO keeper",
            "CREATE FUNCTION peek() RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$ \
             DECLARE n integer; BEGIN SELECT id INTO n FROM vault; \
             RETURN n || ' ' || current_user || ' ' || session_user || ' ' || nextval('tickets'); END $$",
            "ALTER FUNCTION peek() OWNER TO keeper",
            "CREATE FUNCTION fail_as_keeper() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ \
             BEGIN RAISE EXCEPTION 'stop'; END $$",
            "CREATE FUNCTION caught() RETURNS text LANGUAGE plpgsql AS $$ \
             BEGIN BEGIN PERFORM fail_as_keeper(); EXCEPTION WHEN raise_exception THEN NULL; END; \
             RETURN current_user; END $$",
        ],
    );
    let mut clerk = as_role(&store, "clerk");
    refuse_all(
        &mut clerk,
        &["SELECT * FROM vault", "SELECT nextval('tickets')"],
    );
    assert_eq!(
        run(&mut clerk, "SELECT peek() AS seen, current_user AS me").unwrap(),
        "seen|me\n7 keeper clerk 1|clerk\nSELECT 1"
    );
    assert_eq!(
        run(&mut clerk, "SELECT caught() AS me").unwrap(),
        "me\nclerk\nSELECT 1"
    );
    refuse_all(&mut clerk, &["SELECT * FROM vault"]);
}

#[test]
fn a_definer_routine_has_no_more_than_its_owners_rights() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(&mut admin, &["GRANT CREATE ON SCHEMA public TO clerk"]);
    let mut clerk = as_role(&store, "clerk");
    run_all(
        &mut clerk,
        &[
            "CREATE FUNCTION peek_audit() RETURNS bigint LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM audit'",
        ],
    );
    let error = run(&mut admin, "SELECT peek_audit()").expect_err("the owner may not read audit");
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
}

#[test]
fn a_trigger_function_with_definer_rights_writes_what_the_writer_may_not() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE FUNCTION note_change() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$ \
             BEGIN INSERT INTO audit VALUES (NEW.id); RETURN NEW; END $$",
            "CREATE TRIGGER noted AFTER INSERT ON accounts FOR EACH ROW EXECUTE FUNCTION note_change()",
        ],
    );
    let mut clerk = as_role(&store, "clerk");
    run_all(&mut clerk, &["INSERT INTO accounts VALUES (5, 'eve')"]);
    refuse_all(&mut clerk, &["SELECT * FROM audit"]);
    assert_eq!(
        run(&mut admin, "SELECT id FROM audit").unwrap(),
        "id\n5\nSELECT 1"
    );
}

#[test]
fn every_kind_of_object_belongs_to_the_role_that_made_it() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE USER auditor LOGIN",
            "GRANT CREATE ON DATABASE eggdb TO clerk",
        ],
    );
    let mut clerk = as_role(&store, "clerk");
    run_all(
        &mut clerk,
        &[
            "CREATE SCHEMA sales",
            "CREATE TABLE sales.orders (id integer PRIMARY KEY)",
            "CREATE VIEW sales.recent AS SELECT id FROM sales.orders",
            "CREATE SEQUENCE sales.numbers",
            "CREATE TYPE sales.mood AS ENUM ('good', 'bad')",
            "CREATE FUNCTION sales.one() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
        ],
    );
    assert_eq!(
        run(
            &mut admin,
            "SELECT pg_get_userbyid(nspowner) AS schema, \
             (SELECT string_agg(DISTINCT pg_get_userbyid(relowner), ',') FROM pg_class WHERE relnamespace = n.oid AND relkind IN ('r', 'v', 'S')) AS relations, \
             (SELECT pg_get_userbyid(proowner) FROM pg_proc WHERE pronamespace = n.oid) AS routine, \
             (SELECT pg_get_userbyid(typowner) FROM pg_type WHERE typnamespace = n.oid AND typname = 'mood') AS type \
             FROM pg_namespace n WHERE nspname = 'sales'"
        )
        .unwrap(),
        "schema|relations|routine|type\nclerk|clerk|clerk|clerk\nSELECT 1"
    );
    let mut auditor = as_role(&store, "auditor");
    refuse_all(
        &mut auditor,
        &[
            "DROP TABLE sales.orders",
            "DROP VIEW sales.recent",
            "DROP SEQUENCE sales.numbers",
            "DROP TYPE sales.mood",
            "DROP FUNCTION sales.one()",
            "ALTER FUNCTION sales.one() RENAME TO two",
            "DROP SCHEMA sales CASCADE",
            "CREATE TABLE sales.mine (id integer)",
            "CREATE INDEX ON sales.orders (id)",
            "COMMENT ON TABLE sales.orders IS 'mine'",
        ],
    );
    let error = run(&mut admin, "DROP ROLE clerk").expect_err("clerk owns objects");
    assert_eq!(error.state(), SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    run_all(
        &mut admin,
        &[
            "REASSIGN OWNED BY clerk TO auditor",
            "DROP OWNED BY clerk",
            "DROP ROLE clerk",
        ],
    );
    run_all(&mut auditor, &["DROP SCHEMA sales CASCADE"]);
}

#[test]
fn a_schema_in_the_search_path_is_the_one_whose_rights_count() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE SCHEMA private",
            "CREATE TABLE private.mine (id integer)",
            "GRANT USAGE ON SCHEMA private TO clerk",
            "GRANT CREATE ON SCHEMA public TO clerk",
        ],
    );
    let mut clerk = as_role(&store, "clerk");
    run_all(
        &mut clerk,
        &[
            "CREATE TABLE mine (id integer)",
            "SET search_path = private, public",
        ],
    );
    refuse_all(
        &mut clerk,
        &[
            "DROP TABLE mine",
            "ALTER TABLE mine ADD COLUMN x integer",
            "CREATE TABLE other (id integer)",
        ],
    );
    run_all(&mut clerk, &["DROP TABLE public.mine"]);
}

#[test]
fn a_view_reads_its_tables_with_its_owners_rights() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE USER auditor LOGIN",
            "GRANT CREATE ON SCHEMA public TO clerk",
            "CREATE VIEW every_account AS SELECT * FROM accounts",
            "GRANT SELECT ON every_account TO auditor",
        ],
    );
    let mut clerk = as_role(&store, "clerk");
    run_all(
        &mut clerk,
        &[
            "CREATE VIEW names AS SELECT id, owner FROM accounts",
            "GRANT SELECT, UPDATE, DELETE ON names TO auditor",
        ],
    );
    let error = run(&mut clerk, "CREATE VIEW stolen AS SELECT * FROM audit")
        .and_then(|_| run(&mut clerk, "SELECT * FROM stolen"))
        .expect_err("audit is not the clerk's to read");
    assert_eq!(error.state(), SqlState::INSUFFICIENT_PRIVILEGE);
    let mut auditor = as_role(&store, "auditor");
    refuse_all(&mut auditor, &["SELECT * FROM accounts"]);
    assert_eq!(
        run(&mut auditor, "SELECT owner FROM names").unwrap(),
        "owner\nada\nSELECT 1"
    );
    run_all(
        &mut auditor,
        &[
            "SELECT * FROM every_account",
            "UPDATE names SET owner = 'bo' WHERE id = 1",
        ],
    );
    refuse_all(&mut auditor, &["DELETE FROM names WHERE id = 1"]);
    run_all(&mut admin, &["REVOKE SELECT ON accounts FROM readers"]);
    refuse_all(&mut auditor, &["SELECT owner FROM names"]);
}

#[test]
fn revoke_cascade_follows_every_grant_that_was_passed_on() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE USER first LOGIN",
            "CREATE USER second LOGIN",
            "CREATE USER third LOGIN",
            "GRANT SELECT ON audit TO first WITH GRANT OPTION",
            "GRANT SELECT ON audit TO third",
        ],
    );
    run_all(
        &mut as_role(&store, "first"),
        &["GRANT SELECT ON audit TO second WITH GRANT OPTION"],
    );
    run_all(
        &mut as_role(&store, "second"),
        &[
            "GRANT SELECT ON audit TO third",
            "GRANT SELECT ON audit TO clerk",
        ],
    );
    assert_eq!(
        run(
            &mut admin,
            "SELECT array_to_string(relacl, ' ') AS acl FROM pg_class WHERE relname = 'audit'"
        )
        .unwrap(),
        "acl\neggdb=arwdDxt/eggdb clerk=r/second first=r*/eggdb second=r*/first third=r/eggdb third=r/second\nSELECT 1"
    );
    let error = run(&mut admin, "REVOKE SELECT ON audit FROM first").expect_err("dependents");
    assert_eq!(error.state(), SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    run_all(&mut admin, &["REVOKE SELECT ON audit FROM first CASCADE"]);
    refuse_all(&mut as_role(&store, "second"), &["SELECT * FROM audit"]);
    refuse_all(&mut as_role(&store, "clerk"), &["SELECT * FROM audit"]);
    run_all(&mut as_role(&store, "third"), &["SELECT * FROM audit"]);
}

#[test]
fn grants_on_every_table_and_default_privileges_reach_what_they_say() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::new(&store);
    run_all(
        &mut admin,
        &[
            "CREATE USER auditor LOGIN",
            "CREATE SCHEMA sales",
            "GRANT USAGE ON SCHEMA sales TO auditor",
            "CREATE TABLE sales.old (id integer)",
            "GRANT SELECT ON ALL TABLES IN SCHEMA sales TO auditor",
            "CREATE TABLE sales.later (id integer)",
            "ALTER DEFAULT PRIVILEGES IN SCHEMA sales GRANT SELECT, INSERT ON TABLES TO auditor",
            "ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC",
            "CREATE TABLE sales.newest (id integer)",
            "CREATE FUNCTION sales.closed() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
        ],
    );
    let mut auditor = as_role(&store, "auditor");
    run_all(
        &mut auditor,
        &[
            "SELECT * FROM sales.old",
            "INSERT INTO sales.newest VALUES (1)",
        ],
    );
    refuse_all(
        &mut auditor,
        &[
            "SELECT * FROM sales.later",
            "INSERT INTO sales.old VALUES (1)",
            "SELECT sales.closed()",
        ],
    );
    assert_eq!(
        run(&mut admin, "SELECT defaclobjtype AS kind, array_to_string(defaclacl, ' ') AS acl FROM pg_default_acl ORDER BY 1").unwrap(),
        "kind|acl\nf|=/eggdb\nr|auditor=ar/eggdb\nSELECT 2"
    );
}

#[test]
fn mysql_grants_on_a_database_cover_tables_made_later() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::with_dialect(&store, crate::Dialect::MySql);
    admin.identify("root", "shop");
    run_all(
        &mut admin,
        &[
            "CREATE USER 'app'@'%' IDENTIFIED BY 'secret'",
            "GRANT SELECT, INSERT, CREATE ON shop.* TO 'app'@'%'",
            "CREATE TABLE later (id INT)",
            "CREATE PROCEDURE count_audit() BEGIN SELECT COUNT(*) FROM audit; END",
        ],
    );
    let mut app = Session::with_dialect(&store, crate::Dialect::MySql);
    app.identify_role("app", "shop").unwrap();
    run_all(
        &mut app,
        &[
            "INSERT INTO later VALUES (1)",
            "CREATE TABLE mine (id INT)",
            "DROP TABLE mine",
        ],
    );
    refuse_all(
        &mut app,
        &[
            "DELETE FROM later",
            "DROP TABLE later",
            "CALL count_audit()",
        ],
    );
    run_all(
        &mut admin,
        &["GRANT EXECUTE ON PROCEDURE shop.count_audit TO 'app'@'%'"],
    );
    run_all(&mut app, &["CALL count_audit()"]);
    run_all(
        &mut admin,
        &["REVOKE SELECT, INSERT ON shop.* FROM 'app'@'%'"],
    );
    refuse_all(&mut app, &["SELECT * FROM later"]);
}

#[test]
fn transact_sql_chains_ownership_and_executes_as_its_owner() {
    let store = MemoryStore::default();
    setup(&store);
    let mut admin = Session::with_dialect(&store, crate::Dialect::SqlServer);
    run_all(
        &mut admin,
        &[
            "CREATE PROCEDURE dbo.read_audit AS SELECT COUNT(*) AS n FROM audit",
            "CREATE PROCEDURE dbo.read_audit_by_text AS EXEC('SELECT COUNT(*) AS n FROM audit')",
            "CREATE PROCEDURE dbo.who_owns WITH EXECUTE AS OWNER AS EXEC('SELECT COUNT(*) AS n FROM audit')",
        ],
    );
    let mut clerk = Session::with_dialect(&store, crate::Dialect::SqlServer);
    clerk.identify_role("clerk", "eggdb").unwrap();
    refuse_all(&mut clerk, &["EXEC dbo.read_audit", "EXEC dbo.who_owns"]);
    run_all(
        &mut admin,
        &[
            "GRANT EXECUTE ON dbo.read_audit TO clerk",
            "GRANT EXECUTE ON dbo.read_audit_by_text TO clerk",
            "GRANT EXECUTE ON OBJECT::dbo.who_owns TO clerk",
        ],
    );
    run_all(&mut clerk, &["EXEC dbo.read_audit", "EXEC dbo.who_owns"]);
    refuse_all(
        &mut clerk,
        &["EXEC dbo.read_audit_by_text", "SELECT * FROM audit"],
    );
}
