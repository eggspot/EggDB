use crate::Dialect;
use crate::memory_store::MemoryStore;
use crate::session::Session;
use crate::tests::render;

fn run(session: &mut Session<'_>, sql: &str) -> String {
    let mut out = Vec::new();
    session
        .execute(sql, &mut |result| out.push(render(&result)))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    out.join("\n")
}

fn customers() -> MemoryStore {
    let store = MemoryStore::default();
    let mut tsql = Session::with_dialect(&store, Dialect::SqlServer);
    run(
        &mut tsql,
        "CREATE TABLE customers (id int PRIMARY KEY, name varchar(40), email varchar(100) MASKED WITH (FUNCTION = 'email()'), salary int MASKED WITH (FUNCTION = 'default()'))",
    );
    run(
        &mut tsql,
        "INSERT INTO customers VALUES (1, 'Ada', 'ada@example.com', 9000), (2, 'Grace', 'grace@example.com', 8000)",
    );
    tsql.close().unwrap();
    let mut owner = Session::new(&store);
    run(&mut owner, "CREATE ROLE support");
    run(&mut owner, "GRANT SELECT ON customers TO support");
    run(
        &mut owner,
        "CREATE VIEW contacts AS SELECT id, email AS name FROM customers",
    );
    run(&mut owner, "GRANT SELECT ON contacts TO support");
    run(
        &mut owner,
        "CREATE FUNCTION email_of(person int) RETURNS text LANGUAGE sql STABLE AS $$ SELECT email FROM customers WHERE id = person $$",
    );
    owner.close().unwrap();
    store
}

fn as_support(store: &MemoryStore, sql: &str) -> String {
    let mut session = Session::new(store);
    run(&mut session, "SET ROLE support");
    let shown = run(&mut session, sql);
    session.close().unwrap();
    shown
}

#[test]
fn a_role_without_unmask_sees_masked_values_and_filters_on_real_ones() {
    let store = customers();
    assert_eq!(
        as_support(
            &store,
            "SELECT id, name, email, salary FROM customers ORDER BY id"
        ),
        "id|name|email|salary\n1|Ada|aXXX@XXXX.com|0\n2|Grace|gXXX@XXXX.com|0\nSELECT 2"
    );
    assert_eq!(
        as_support(
            &store,
            "SELECT name FROM customers WHERE email = 'grace@example.com'"
        ),
        "name\nGrace\nSELECT 1"
    );
    assert_eq!(
        as_support(
            &store,
            "SELECT upper(email) AS shout, sum(salary) AS total FROM customers GROUP BY email ORDER BY 1"
        ),
        "shout|total\nxxxx|0\nxxxx|0\nSELECT 2"
    );
    for (sql, shown) in [
        (
            "SELECT email AS name FROM customers WHERE id = 1",
            "name\naXXX@XXXX.com\nSELECT 1",
        ),
        (
            "SELECT email name FROM customers WHERE id = 1",
            "name\naXXX@XXXX.com\nSELECT 1",
        ),
        (
            "SELECT name FROM customers WHERE id = 3 UNION ALL SELECT email FROM customers WHERE id = 1",
            "name\naXXX@XXXX.com\nSELECT 1",
        ),
        (
            "SELECT name FROM (SELECT email AS name FROM customers) AS t",
            "name\naXXX@XXXX.com\ngXXX@XXXX.com\nSELECT 2",
        ),
        (
            "SELECT * FROM contacts WHERE id = 2",
            "id|name\n2|gXXX@XXXX.com\nSELECT 1",
        ),
        (
            "SELECT email_of(1) AS contact",
            "contact\naXXX@XXXX.com\nSELECT 1",
        ),
    ] {
        assert_eq!(as_support(&store, sql), shown, "{sql}");
    }
    let mut owner = Session::new(&store);
    assert_eq!(
        run(&mut owner, "SELECT email FROM customers WHERE id = 1"),
        "email\nada@example.com\nSELECT 1"
    );
    run(&mut owner, "GRANT UNMASK TO support");
    owner.close().unwrap();
    assert_eq!(
        as_support(&store, "SELECT email, salary FROM customers WHERE id = 2"),
        "email|salary\ngrace@example.com|8000\nSELECT 1"
    );
    let mut owner = Session::new(&store);
    run(&mut owner, "REVOKE UNMASK FROM support");
    run(
        &mut owner,
        "ALTER TABLE customers ALTER COLUMN salary DROP MASKED",
    );
    run(
        &mut owner,
        "ALTER TABLE customers ALTER COLUMN name ADD MASKED WITH (FUNCTION = 'partial(1, \"***\", 0)')",
    );
    owner.close().unwrap();
    assert_eq!(
        as_support(&store, "SELECT name, salary FROM customers WHERE id = 1"),
        "name|salary\nA***|9000\nSELECT 1"
    );
}

#[test]
fn only_a_superuser_or_the_owner_changes_masks() {
    let store = customers();
    let mut session = Session::new(&store);
    run(&mut session, "SET ROLE support");
    for sql in [
        "ALTER TABLE customers ALTER COLUMN email DROP MASKED",
        "GRANT UNMASK TO support",
    ] {
        let error = session.execute(sql, &mut |_| {}).expect_err(sql);
        assert_eq!(
            error.state(),
            crate::SqlState::INSUFFICIENT_PRIVILEGE,
            "{sql}: {error}"
        );
    }
    session.close().unwrap();
    let mut owner = Session::new(&store);
    let wrong = owner
        .execute(
            "ALTER TABLE customers ALTER COLUMN email ADD MASKED WITH (FUNCTION = 'mask()')",
            &mut |_| {},
        )
        .expect_err("an unknown mask function");
    assert_eq!(wrong.state(), crate::SqlState::INVALID_PARAMETER_VALUE);
    run(&mut owner, "DROP VIEW contacts");
    run(&mut owner, "DROP TABLE customers");
    run(
        &mut owner,
        "CREATE TABLE customers (id int PRIMARY KEY, email text)",
    );
    run(
        &mut owner,
        "INSERT INTO customers VALUES (1, 'ada@example.com')",
    );
    run(&mut owner, "GRANT SELECT ON customers TO support");
    owner.close().unwrap();
    assert_eq!(
        as_support(&store, "SELECT email FROM customers"),
        "email\nada@example.com\nSELECT 1"
    );
}

#[test]
fn a_mask_follows_its_table_and_column_when_they_are_renamed() {
    let store = customers();
    let mut owner = Session::new(&store);
    run(&mut owner, "DROP VIEW contacts");
    run(
        &mut owner,
        "ALTER TABLE customers RENAME COLUMN email TO mail",
    );
    run(&mut owner, "ALTER TABLE customers RENAME TO clients");
    run(&mut owner, "GRANT SELECT ON clients TO support");
    owner.close().unwrap();
    assert_eq!(
        as_support(&store, "SELECT mail FROM clients WHERE id = 1"),
        "mail\naXXX@XXXX.com\nSELECT 1"
    );
}

#[test]
fn what_a_role_without_unmask_copies_is_masked() {
    let store = customers();
    let mut owner = Session::new(&store);
    run(
        &mut owner,
        "CREATE TABLE notes (id int PRIMARY KEY, body text)",
    );
    run(
        &mut owner,
        "GRANT SELECT, INSERT, UPDATE ON notes TO support",
    );
    run(&mut owner, "GRANT UPDATE ON customers TO support");
    owner.close().unwrap();
    let mut session = Session::new(&store);
    run(&mut session, "SET ROLE support");
    for sql in [
        "INSERT INTO notes SELECT id, email FROM customers",
        "INSERT INTO notes VALUES (3, (SELECT email FROM customers WHERE id = 1))",
        "DO $$ DECLARE found text; BEGIN SELECT email INTO found FROM customers WHERE id = 2; INSERT INTO notes VALUES (4, found); END $$",
        "UPDATE customers SET name = email WHERE id = 1",
        "UPDATE customers SET salary = salary + 1 WHERE id = 1",
    ] {
        run(&mut session, sql);
    }
    assert_eq!(
        run(
            &mut session,
            "UPDATE customers SET name = 'Grace H.' WHERE id = 2 RETURNING name, email, salary"
        ),
        "name|email|salary\nGrace H.|gXXX@XXXX.com|0\nUPDATE 1"
    );
    session.close().unwrap();
    let mut owner = Session::new(&store);
    assert_eq!(
        run(
            &mut owner,
            "SELECT string_agg(body, ' ' ORDER BY id) AS copied FROM notes"
        ),
        "copied\naXXX@XXXX.com gXXX@XXXX.com aXXX@XXXX.com gXXX@XXXX.com\nSELECT 1"
    );
    assert_eq!(
        run(
            &mut owner,
            "SELECT name, email, salary FROM customers WHERE id = 1"
        ),
        "name|email|salary\naXXX@XXXX.com|ada@example.com|9001\nSELECT 1"
    );
}

#[test]
fn stars_joins_common_tables_and_keys_by_number_are_masked_and_sorted_by_real_values() {
    let store = customers();
    let mut owner = Session::new(&store);
    run(&mut owner, "CREATE TABLE visits (id int, place text)");
    run(
        &mut owner,
        "INSERT INTO visits VALUES (1, 'Hue'), (2, 'Hanoi')",
    );
    run(&mut owner, "GRANT SELECT ON visits TO support");
    owner.close().unwrap();
    for (sql, shown) in [
        (
            "SELECT * FROM customers JOIN visits USING (id) ORDER BY email DESC",
            "id|name|email|salary|place\n2|Grace|gXXX@XXXX.com|0|Hanoi\n1|Ada|aXXX@XXXX.com|0|Hue\nSELECT 2",
        ),
        (
            "SELECT salary FROM customers ORDER BY 1",
            "salary\n0\n0\nSELECT 2",
        ),
        (
            "WITH c AS (SELECT * FROM customers) SELECT c.email, v.place FROM c JOIN visits v ON v.id = c.id WHERE c.salary > 8500",
            "email|place\naXXX@XXXX.com|Hue\nSELECT 1",
        ),
        ("SELECT count(email) AS n FROM customers", "n\n2\nSELECT 1"),
        (
            "SELECT place, (SELECT max(salary) FROM customers) AS top FROM visits WHERE id = 1",
            "place|top\nHue|0\nSELECT 1",
        ),
    ] {
        assert_eq!(as_support(&store, sql), shown, "{sql}");
    }
}

#[test]
fn unmask_reaches_a_schema_a_table_or_a_column() {
    let store = customers();
    let mut tsql = Session::with_dialect(&store, Dialect::SqlServer);
    run(&mut tsql, "GRANT UNMASK ON dbo.customers(email) TO support");
    let one = "SELECT email, salary FROM customers WHERE id = 1";
    assert_eq!(
        as_support(&store, one),
        "email|salary\nada@example.com|0\nSELECT 1"
    );
    run(
        &mut tsql,
        "REVOKE UNMASK ON dbo.customers(email) FROM support",
    );
    run(&mut tsql, "GRANT UNMASK ON SCHEMA::dbo TO support");
    assert_eq!(
        as_support(&store, one),
        "email|salary\nada@example.com|9000\nSELECT 1"
    );
    run(&mut tsql, "REVOKE UNMASK ON SCHEMA::dbo FROM support");
    assert_eq!(
        run(
            &mut tsql,
            "SELECT name, masking_function FROM sys.masked_columns ORDER BY name"
        ),
        "name|masking_function\nemail|email()\nsalary|default()\nSELECT 2"
    );
}

#[test]
fn oracle_redaction_policies_apply_while_their_expression_holds() {
    let store = customers();
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    for sql in [
        "BEGIN DBMS_REDACT.ADD_POLICY(object_name => 'CUSTOMERS', policy_name => 'HIDE_NAMES', column_name => 'NAME', function_type => DBMS_REDACT.PARTIAL, function_parameters => 'VVV,VVV,*,1,2', expression => 'SYS_CONTEXT(''USERENV'', ''CURRENT_USER'') = ''SUPPORT'''); END;",
        "BEGIN DBMS_REDACT.ALTER_POLICY(object_name => 'CUSTOMERS', policy_name => 'HIDE_NAMES', action => DBMS_REDACT.ADD_COLUMN, column_name => 'EMAIL', function_type => DBMS_REDACT.NULLIFY); END;",
    ] {
        run(&mut oracle, sql);
    }
    let one = "SELECT name, email FROM customers WHERE id = 1";
    assert_eq!(as_support(&store, one), "name|email\n**a|NULL\nSELECT 1");
    assert!(
        run(
            &mut oracle,
            "SELECT column_name, function_type FROM redaction_columns"
        )
        .contains("PARTIAL REDACTION")
    );
    run(
        &mut oracle,
        "BEGIN DBMS_REDACT.ALTER_POLICY(object_name => 'CUSTOMERS', policy_name => 'HIDE_NAMES', action => DBMS_REDACT.MODIFY_EXPRESSION, expression => '1 = 0'); END;",
    );
    assert_eq!(
        as_support(&store, one),
        "name|email\nAda|aXXX@XXXX.com\nSELECT 1"
    );
    run(
        &mut oracle,
        "BEGIN DBMS_REDACT.DROP_POLICY(object_name => 'CUSTOMERS', policy_name => 'HIDE_NAMES'); END;",
    );
    assert!(run(&mut oracle, "SELECT policy_name FROM redaction_policies").contains("SELECT 0"));
}
