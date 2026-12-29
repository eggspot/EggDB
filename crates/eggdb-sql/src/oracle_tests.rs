use crate::datetime::{MICROS_PER_DAY, days_from_civil};
use crate::memory_store::MemoryStore;
use crate::oracle_nls::{NlsParameters, enter};
use crate::types::SqlType;
use crate::{Dialect, QueryResult, Session, SqlError, Value};
use std::sync::Arc;

fn values(session: &mut Session<'_>, text: &str) -> Vec<Vec<Value>> {
    let mut last = None;
    session
        .execute(text, &mut |result: QueryResult| last = Some(result.rows))
        .unwrap_or_else(|error| panic!("{text}: {error}"));
    last.unwrap_or_default()
}

fn failure(session: &mut Session<'_>, text: &str) -> SqlError {
    session
        .execute(text, &mut |_| {})
        .expect_err("the statement fails")
}

fn number(value: i64) -> Value {
    Value::Numeric(crate::numeric::Numeric::from_i64(value))
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

#[test]
fn a_text_constant_meets_a_date_through_the_nls_format_under_the_statement_guards() {
    let _context = crate::constraints::enter(
        Dialect::Oracle,
        true,
        String::new(),
        String::new(),
        None,
        false,
        crate::roles::ActingRole::default(),
    );
    let _clock = crate::datetime::enter_statement(crate::time_zones::TimeZone::UTC);
    let _nls = enter(Arc::new(NlsParameters::default()));
    let june = days_from_civil(2003, 6, 17) * MICROS_PER_DAY;
    assert_eq!(
        crate::eval::string_constant("17-JUN-03", Some(SqlType::Timestamp(Some(0)))),
        Ok(Value::Timestamp(june))
    );
    assert_eq!(
        crate::eval::string_constant("2003-06-17", Some(SqlType::Timestamp(Some(0)))),
        Ok(Value::Timestamp(june))
    );
    assert!(crate::eval::string_constant("now", Some(SqlType::Timestamp(Some(0)))).is_err());
    assert_eq!(
        crate::eval::string_constant("20.5", Some(SqlType::SmallInt)),
        Ok(Value::Numeric(
            crate::numeric::Numeric::parse("20.5").expect("decimal")
        ))
    );
}

#[test]
fn other_dialects_keep_their_own_conversions() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    values(
        &mut session,
        "CREATE TABLE t (id integer PRIMARY KEY, d timestamp)",
    );
    values(
        &mut session,
        "INSERT INTO t VALUES (5, '2024-02-03 10:00:00')",
    );
    assert_eq!(
        failure(&mut session, "SELECT d + 1 FROM t").state().code(),
        "42883"
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT CAST('2024-02-03' AS date) - DATE '2024-02-01'"
        ),
        vec![vec![Value::Integer(2)]]
    );
    for dialect in [
        Dialect::PostgreSql,
        Dialect::MySql,
        Dialect::Sqlite,
        Dialect::Oracle,
        Dialect::SqlServer,
    ] {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, dialect);
        values(&mut session, "CREATE TABLE five (id INTEGER PRIMARY KEY)");
        values(&mut session, "INSERT INTO five VALUES (5)");
        assert_eq!(
            values(&mut session, "SELECT id FROM five WHERE id = '5'").len(),
            1,
            "{dialect:?}"
        );
    }
}

#[test]
fn nls_settings_last_for_the_session_and_reach_every_statement() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-DD-MM' NLS_SORT = BINARY",
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(DATE '2024-02-03', 'DD MON'), TO_CHAR(CAST('2024-02-03' AS DATE), 'DD MON') FROM dual"
        ),
        vec![vec![text("03 FEB"), text("02 MAR")]]
    );
    values(&mut session, "ALTER SESSION SET NLS_TERRITORY = America");
    assert_eq!(
        values(&mut session, "SELECT TO_CHAR(DATE '2024-02-03') FROM dual"),
        vec![vec![text("03-FEB-24")]]
    );
    assert_eq!(
        failure(&mut session, "ALTER SESSION SET NO_SUCH_THING = 1").vendor_code(),
        Some(2248)
    );
    assert_eq!(
        failure(&mut session, "ALTER SESSION SET CURRENT_SCHEMA = nowhere").vendor_code(),
        Some(1435)
    );
}

#[test]
fn current_schema_sets_the_search_path() {
    let store = MemoryStore::default();
    let mut setup = Session::new(&store);
    values(&mut setup, "CREATE SCHEMA hr");
    values(
        &mut setup,
        "CREATE TABLE hr.regions (id integer PRIMARY KEY)",
    );
    values(&mut setup, "INSERT INTO hr.regions VALUES (1)");
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(&mut session, "ALTER SESSION SET CURRENT_SCHEMA = HR");
    assert_eq!(session.parameter("search_path").ok().as_deref(), Some("hr"));
    assert_eq!(values(&mut session, "SELECT id FROM regions").len(), 1);
}

#[test]
fn to_char_is_refused_before_it_builds_past_the_value_limit() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    session.set_max_value_bytes(16);
    let error = failure(
        &mut session,
        "SELECT TO_CHAR(SYSDATE, 'MONTH MONTH MONTH') FROM dual",
    );
    assert_eq!(error.vendor_code(), Some(1489));
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(DATE '2024-02-03', 'DD') FROM dual"
        ),
        vec![vec![text("03")]]
    );
}

#[test]
fn merge_that_updates_or_deletes_is_destructive_and_one_that_only_inserts_is_not() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    session
        .execute(
            "CREATE TABLE t (id NUMBER PRIMARY KEY, v NUMBER, k NUMBER); CREATE TABLE s (id NUMBER, v NUMBER, k NUMBER)",
            &mut |_| {},
        )
        .unwrap();
    let classify = |session: &mut Session<'_>, text: &str| {
        session
            .destructive_statement(text)
            .map(|found| found.is_some())
            .unwrap_or_else(|_| panic!("{text}"))
    };
    for on in [
        "t.id = s.id",
        "t.id = s.id AND t.v > 0",
        "s.id = t.id",
        "t.id = 5",
        "(t.id = s.id AND t.k = s.k)",
        "1 = 1",
        "t.id = t.id",
        "t.id IS NOT NULL",
        "t.id = s.id OR 1 = 1",
        "t.id = id",
    ] {
        for then in [
            "UPDATE SET t.v = s.v",
            "UPDATE SET t.v = s.v DELETE WHERE s.v > 1",
        ] {
            let text = format!("MERGE INTO t USING s ON ({on}) WHEN MATCHED THEN {then}");
            assert!(classify(&mut session, &text), "{text}");
        }
    }
    assert!(classify(
        &mut session,
        "MERGE INTO accounts a USING (SELECT 1 x FROM dual) s ON (a.id = s.x) WHEN MATCHED THEN UPDATE SET a.balance = 0"
    ));
    assert!(!classify(
        &mut session,
        "MERGE INTO t USING s ON (1 = 1) WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v)"
    ));
}

#[test]
fn merge_resolves_names_against_both_tables() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "CREATE TABLE t (id NUMBER PRIMARY KEY, v NUMBER)",
    );
    values(
        &mut session,
        "CREATE TABLE s (id NUMBER, v NUMBER, w NUMBER)",
    );
    values(&mut session, "INSERT INTO s VALUES (1, 10, 100)");
    let code = |session: &mut Session<'_>, text: &str| failure(session, text).vendor_code();
    assert_eq!(
        code(
            &mut session,
            "MERGE INTO t USING s ON (t.id = s.id) WHEN NOT MATCHED THEN INSERT (id, v) VALUES (id, v)"
        ),
        Some(918)
    );
    assert_eq!(
        code(
            &mut session,
            "MERGE INTO t USING s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.id = s.w"
        ),
        Some(38104)
    );
    assert_eq!(
        code(
            &mut session,
            "MERGE INTO t USING s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.nothing = 1"
        ),
        Some(904)
    );
    values(
        &mut session,
        "MERGE INTO t USING s ON (t.id = s.id) WHEN NOT MATCHED THEN INSERT (t.id, t.v) VALUES (s.id, w)",
    );
    assert_eq!(
        values(&mut session, "SELECT id, v FROM t"),
        vec![vec![number(1), number(100)]]
    );
}

#[test]
fn the_session_users_own_tables_stay_its_own_after_current_schema() {
    let store = MemoryStore::default();
    let mut setup = Session::new(&store);
    for statement in [
        "CREATE SCHEMA hr",
        "CREATE TABLE hr.t (a integer)",
        "INSERT INTO hr.t VALUES (2)",
        "CREATE TABLE t (a integer)",
        "INSERT INTO t VALUES (1)",
        "CREATE SCHEMA \"Mixed\"",
        "CREATE TABLE \"Mixed\".m (a integer)",
        "INSERT INTO \"Mixed\".m VALUES (3)",
    ] {
        values(&mut setup, statement);
    }
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(&mut session, "ALTER SESSION SET CURRENT_SCHEMA = hr");
    assert_eq!(
        values(&mut session, "SELECT a FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    assert_eq!(
        values(&mut session, "SELECT a FROM eggdb.t"),
        vec![vec![Value::Integer(1)]]
    );
    values(&mut session, "UPDATE eggdb.t SET a = 10");
    values(&mut session, "DELETE FROM eggdb.t WHERE a = 10");
    values(&mut session, "COMMIT");
    assert_eq!(
        values(&mut setup, "SELECT a FROM hr.t"),
        vec![vec![Value::Integer(2)]]
    );
    assert!(values(&mut setup, "SELECT a FROM public.t").is_empty());
    values(&mut session, "ALTER SESSION SET CURRENT_SCHEMA = \"Mixed\"");
    assert_eq!(
        values(&mut session, "SELECT a FROM m"),
        vec![vec![Value::Integer(3)]]
    );
    assert_eq!(
        failure(&mut session, "ALTER SESSION SET CURRENT_SCHEMA = 'hr'").vendor_code(),
        Some(922)
    );
}

#[test]
fn a_schema_named_like_the_session_user_does_not_hide_its_own_tables_in_oracle() {
    let store = MemoryStore::default();
    let mut setup = Session::new(&store);
    for statement in [
        "CREATE SCHEMA eggdb",
        "CREATE TABLE eggdb.t (a integer)",
        "INSERT INTO eggdb.t VALUES (2)",
        "CREATE TABLE public.t (a integer)",
        "INSERT INTO public.t VALUES (1)",
    ] {
        values(&mut setup, statement);
    }
    assert_eq!(
        values(&mut setup, "SELECT a FROM t"),
        vec![vec![Value::Integer(2)]]
    );
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    assert_eq!(
        values(&mut session, "SELECT a FROM t"),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(
        values(&mut session, "SELECT a FROM eggdb.t"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn oracle_written_dates_and_views_read_the_same_from_postgresql() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    for statement in [
        "ALTER SESSION SET NLS_DATE_FORMAT = 'DD/MM/YYYY'",
        "CREATE TABLE hires (id NUMBER(4) PRIMARY KEY, hired DATE)",
        "INSERT INTO hires VALUES (1, '17/06/2013')",
        "CREATE VIEW hires_shown AS SELECT id, TO_CHAR(hired, 'DD-MON-YYYY') AS shown FROM hires",
        "COMMIT",
    ] {
        values(&mut session, statement);
    }
    let june = days_from_civil(2013, 6, 17) * MICROS_PER_DAY;
    let mut postgresql = Session::new(&store);
    assert_eq!(
        values(&mut postgresql, "SELECT hired FROM hires"),
        vec![vec![Value::Timestamp(june)]]
    );
    assert_eq!(
        values(&mut postgresql, "SELECT shown FROM hires_shown"),
        vec![vec![text("17-JUN-2013")]]
    );
}

#[test]
fn a_source_named_with_its_owner_is_referred_to_by_its_own_name() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    for statement in [
        "CREATE TABLE t (id NUMBER PRIMARY KEY, v NUMBER)",
        "CREATE TABLE s (id NUMBER, v NUMBER)",
        "INSERT INTO t VALUES (1, 0)",
        "INSERT INTO s VALUES (1, 10)",
        "MERGE INTO t USING eggdb.s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.v = s.v",
    ] {
        values(&mut session, statement);
    }
    assert_eq!(
        values(&mut session, "SELECT v FROM t"),
        vec![vec![number(10)]]
    );
}

fn rendered(session: &mut Session<'_>, text: &str) -> String {
    let mut last = String::new();
    session
        .execute(text, &mut |result: QueryResult| {
            last = crate::tests::render(&result);
        })
        .unwrap_or_else(|error| panic!("{text}: {error}"));
    last
}

#[test]
fn generated_always_identities_refuse_given_values_with_oracle_numbers() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    rendered(
        &mut session,
        "CREATE TABLE tickets (id NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, code VARCHAR2(10))",
    );
    rendered(&mut session, "INSERT INTO tickets (code) VALUES ('a')");
    rendered(
        &mut session,
        "INSERT INTO tickets (id, code) VALUES (DEFAULT, 'b')",
    );
    let inserted = failure(
        &mut session,
        "INSERT INTO tickets (id, code) VALUES (5, 'c')",
    );
    assert_eq!(
        inserted.to_string(),
        "ORA-32795: cannot insert into a generated always identity column"
    );
    assert_eq!(inserted.hint(), None);
    let updated = failure(&mut session, "UPDATE tickets SET id = 9 WHERE code = 'a'");
    assert_eq!(
        updated.to_string(),
        "ORA-32796: cannot update a generated always identity column"
    );
    assert_eq!(
        rendered(&mut session, "SELECT id, code FROM tickets ORDER BY id"),
        "ID|CODE\n1|a\n2|b\nSELECT 2"
    );
    rendered(
        &mut session,
        "CREATE TABLE free (id NUMBER GENERATED BY DEFAULT ON NULL FOR INSERT ONLY AS IDENTITY PRIMARY KEY, code VARCHAR2(10))",
    );
    rendered(&mut session, "INSERT INTO free (id, code) VALUES (7, 'c')");
    rendered(&mut session, "INSERT INTO free (code) VALUES ('d')");
    rendered(
        &mut session,
        "INSERT INTO free (id, code) VALUES (NULL, 'e')",
    );
    assert_eq!(
        rendered(&mut session, "SELECT id FROM free ORDER BY id"),
        "ID\n7\n8\n9\nSELECT 3"
    );
    assert_eq!(
        rendered(
            &mut session,
            "SELECT table_name, column_name, generation_type FROM user_tab_identity_cols ORDER BY table_name"
        ),
        "TABLE_NAME|COLUMN_NAME|GENERATION_TYPE\nFREE|ID|BY DEFAULT ON NULL\nTICKETS|ID|ALWAYS\nSELECT 2"
    );
}

#[test]
fn identity_options_set_the_first_value_and_the_step_and_refuse_what_eggdb_cannot_keep() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    rendered(
        &mut session,
        "CREATE TABLE stepped (id NUMBER GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10) PRIMARY KEY, code VARCHAR2(5))",
    );
    rendered(
        &mut session,
        "CREATE TABLE exported (\"ID\" NUMBER GENERATED ALWAYS AS IDENTITY MINVALUE 1 MAXVALUE 9999999999999999999999999999 INCREMENT BY 1 START WITH 21 CACHE 20 NOORDER NOCYCLE NOKEEP NOSCALE NOT NULL ENABLE, \"CODE\" VARCHAR2(5), CONSTRAINT \"EXPORTED_PK\" PRIMARY KEY (\"ID\") USING INDEX ENABLE)",
    );
    rendered(
        &mut session,
        "CREATE TABLE falling (id NUMBER GENERATED AS IDENTITY (INCREMENT BY -1) PRIMARY KEY, code VARCHAR2(5))",
    );
    for table in ["stepped", "exported", "falling"] {
        rendered(
            &mut session,
            &format!("INSERT INTO {table} (code) VALUES ('a')"),
        );
        rendered(
            &mut session,
            &format!("INSERT INTO {table} (code) VALUES ('b')"),
        );
    }
    assert_eq!(
        rendered(&mut session, "SELECT id FROM stepped ORDER BY id"),
        "ID\n100\n110\nSELECT 2"
    );
    assert_eq!(
        rendered(&mut session, "SELECT id FROM exported ORDER BY id"),
        "ID\n21\n22\nSELECT 2"
    );
    assert_eq!(
        rendered(&mut session, "SELECT id FROM falling ORDER BY id"),
        "ID\n-2\n-1\nSELECT 2"
    );
    assert_eq!(
        rendered(
            &mut session,
            "SELECT identity_options FROM user_tab_identity_cols WHERE table_name = 'STEPPED'"
        ),
        "IDENTITY_OPTIONS\nSTART WITH: 100, INCREMENT BY: 10, MAX_VALUE: 9999999999999999999999999999, MIN_VALUE: 1, CYCLE_FLAG: N, CACHE_SIZE: 20, ORDER_FLAG: N, SCALE_FLAG: N, EXTEND_FLAG: N, SESSION_FLAG: N, KEEP_VALUE: N\nSELECT 1"
    );
    for (options, code) in [
        ("(INCREMENT BY 0)", 4002),
        ("(START WITH 0 MINVALUE 1)", 4006),
        ("(MINVALUE 5 MAXVALUE 5)", 4004),
        ("(MAXVALUE 1000)", 3001),
        ("(CYCLE)", 3001),
        ("(START WITH LIMIT VALUE)", 3001),
    ] {
        let error = failure(
            &mut session,
            &format!(
                "CREATE TABLE refused (id NUMBER GENERATED AS IDENTITY {options} PRIMARY KEY)"
            ),
        );
        assert_eq!(error.vendor_code(), Some(code), "{options}: {error}");
    }
}

#[test]
fn a_key_using_an_index_of_another_name_takes_it_over_when_the_columns_match() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    for statement in [
        "CREATE TABLE emp (id NUMBER(6), email VARCHAR2(25), dept NUMBER(4))",
        "INSERT INTO emp VALUES (1, 'ada@example.com', 10)",
        "CREATE UNIQUE INDEX emp_id_ix ON emp (id)",
        "ALTER TABLE emp ADD CONSTRAINT emp_pk PRIMARY KEY (id) USING INDEX emp_id_ix ENABLE",
        "CREATE INDEX emp_mail_dept_ix ON emp (email, dept)",
        "ALTER TABLE emp ADD (CONSTRAINT emp_mail_uk UNIQUE (email) USING INDEX emp_mail_dept_ix)",
    ] {
        rendered(&mut session, statement);
    }
    assert_eq!(
        rendered(
            &mut session,
            "SELECT index_name, uniqueness FROM user_indexes WHERE table_name = 'EMP' ORDER BY index_name"
        ),
        "INDEX_NAME|UNIQUENESS\nEMP_MAIL_DEPT_IX|NONUNIQUE\nEMP_MAIL_UK|UNIQUE\nSELECT 2"
    );
    assert_eq!(
        rendered(
            &mut session,
            "SELECT constraint_name, constraint_type FROM user_constraints WHERE table_name = 'EMP' AND constraint_type IN ('P', 'U') ORDER BY constraint_name"
        ),
        "CONSTRAINT_NAME|CONSTRAINT_TYPE\nEMP_MAIL_UK|U\nEMP_PK|P\nSELECT 2"
    );
    let not_leading = failure(
        &mut session,
        "ALTER TABLE emp ADD CONSTRAINT emp_dept_uk UNIQUE (dept) USING INDEX emp_mail_dept_ix",
    );
    assert_eq!(not_leading.vendor_code(), Some(14196));
    let missing = failure(
        &mut session,
        "ALTER TABLE emp ADD CONSTRAINT emp_dept_uk UNIQUE (dept) USING INDEX no_such_ix",
    );
    assert_eq!(missing.vendor_code(), Some(1418));
    let duplicate = failure(
        &mut session,
        "INSERT INTO emp VALUES (1, 'grace@example.com', 20)",
    );
    assert_eq!(duplicate.vendor_code(), Some(1));
}

#[test]
fn a_function_date_language_names_months_and_days_in_that_language() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(DATE '2024-03-05', 'DD MONTH DAY', 'NLS_DATE_LANGUAGE = German'), \
             TO_CHAR(DATE '2024-03-05', 'fmmonth Dy', 'NLS_DATE_LANGUAGE = German') FROM dual"
        ),
        vec![vec![
            text(&format!("05 {:<9} {:<10}", "MÄRZ", "DIENSTAG")),
            text("märz Di"),
        ]]
    );
    for language in [
        "German",
        "French",
        "Spanish",
        "Italian",
        "Portuguese",
        "Dutch",
    ] {
        let round_trip = format!(
            "SELECT TO_CHAR(DATE '2024-02-07', 'DD MON YYYY DY', 'NLS_DATE_LANGUAGE = {language}'), \
             TO_CHAR(TO_DATE(TO_CHAR(DATE '2024-02-07', 'fmDD Mon YYYY Day', 'NLS_DATE_LANGUAGE = {language}'), \
             'fmDD Mon YYYY Day', 'NLS_DATE_LANGUAGE = {language}'), 'YYYY-MM-DD') FROM dual"
        );
        let rows = values(&mut session, &round_trip);
        assert_eq!(rows[0][1], text("2024-02-07"), "{language}");
        let expected = match language {
            "German" => "07 FEB 2024 MI",
            "French" => "07 FÉVR. 2024 MER.",
            "Spanish" => "07 FEB 2024 MIÉ",
            "Italian" => "07 FEB 2024 MER",
            "Portuguese" => "07 FEV 2024 QUA",
            _ => "07 FEB 2024 WO",
        };
        assert_eq!(rows[0][0], text(expected), "{language}");
    }
    assert_eq!(
        failure(
            &mut session,
            "SELECT TO_CHAR(SYSDATE, 'MON', 'NLS_DATE_LANGUAGE = Klingon') FROM dual"
        )
        .vendor_code(),
        Some(12702)
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(DATE '2024-03-05', 'MON') FROM dual"
        ),
        vec![vec![text("MAR")]]
    );
}

#[test]
fn the_session_date_language_reaches_conversions_next_day_and_the_nls_views() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "ALTER SESSION SET NLS_DATE_LANGUAGE = SPANISH",
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(DATE '2024-01-15', 'fmDay DD Month'), \
             TO_CHAR(TO_DATE('15-ENE-24'), 'YYYY-MM-DD'), \
             TO_CHAR(NEXT_DAY(DATE '2024-01-15', 'miércoles'), 'YYYY-MM-DD') FROM dual"
        ),
        vec![vec![
            text("Lunes 15 Enero"),
            text("2024-01-15"),
            text("2024-01-17"),
        ]]
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT value FROM nls_session_parameters WHERE parameter = 'NLS_DATE_LANGUAGE'"
        ),
        vec![vec![text("SPANISH")]]
    );
    values(&mut session, "ALTER SESSION SET NLS_LANGUAGE = 'FRENCH'");
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(DATE '2024-08-01', 'MON') FROM dual"
        ),
        vec![vec![text("AOÛT")]]
    );
    assert_eq!(
        failure(
            &mut session,
            "ALTER SESSION SET NLS_DATE_LANGUAGE = KLINGON"
        )
        .vendor_code(),
        Some(12705)
    );
}

#[test]
fn session_currency_and_numeric_characters_shape_to_char_and_to_number() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(1234.5, '9G999D99', 'NLS_NUMERIC_CHARACTERS = '',.'''), \
             TO_CHAR(1234.5, '9,999.99', 'NLS_NUMERIC_CHARACTERS = '',.''') FROM dual"
        ),
        vec![vec![text(" 1.234,50"), text(" 1,234.50")]]
    );
    values(
        &mut session,
        "ALTER SESSION SET NLS_CURRENCY = '€' NLS_ISO_CURRENCY = GERMANY NLS_NUMERIC_CHARACTERS = ',.'",
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(1234.5, 'FML9G999D99'), TO_CHAR(1234.5, 'FMC9G999D99'), \
             TO_CHAR(TO_NUMBER('€1.234,50', 'L9G999D99'), 'FM9999D99'), \
             TO_CHAR(TO_NUMBER('1.234,50', '9G999D99'), 'FM9999D99') FROM dual"
        ),
        vec![vec![
            text("€1.234,5"),
            text("EUR1.234,5"),
            text("1234,5"),
            text("1234,5"),
        ]]
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(9.5, 'FML9D99', 'NLS_CURRENCY = ''CHF'' NLS_NUMERIC_CHARACTERS = ''.,''') FROM dual"
        ),
        vec![vec![text("CHF9.5")]]
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT parameter, value FROM nls_session_parameters \
             WHERE parameter IN ('NLS_CURRENCY', 'NLS_ISO_CURRENCY', 'NLS_NUMERIC_CHARACTERS') \
             ORDER BY parameter"
        ),
        vec![
            vec![text("NLS_CURRENCY"), text("€")],
            vec![text("NLS_ISO_CURRENCY"), text("GERMANY")],
            vec![text("NLS_NUMERIC_CHARACTERS"), text(",.")],
        ]
    );
    values(&mut session, "ALTER SESSION SET NLS_TERRITORY = AMERICA");
    assert_eq!(
        values(
            &mut session,
            "SELECT TO_CHAR(1234.5, 'FML9G999D99') FROM dual"
        ),
        vec![vec![text("$1,234.5")]]
    );
}

fn parameterized(
    session: &mut Session<'_>,
    text: &str,
    parameters: &[crate::NamedParameter],
) -> Vec<Result<Vec<Vec<Value>>, SqlError>> {
    let mut outcomes = Vec::new();
    let ran = session.execute_parameterized_batch(text, parameters, &mut |step| {
        outcomes.push(step.outcome.map(|result| result.rows));
        true
    });
    if let Err(error) = ran {
        outcomes.push(Err(error));
    }
    outcomes
}

#[test]
fn at_sign_parameters_bind_by_name_in_any_order_in_oracle_sql() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "CREATE TABLE emp (id NUMBER PRIMARY KEY, name VARCHAR2(20))",
    );
    let parameters = [
        crate::NamedParameter {
            name: "@P1".to_owned(),
            declared_type: Some(SqlType::Text),
            value: text("Ada"),
        },
        crate::NamedParameter {
            name: "@P0".to_owned(),
            declared_type: Some(SqlType::BigInt),
            value: Value::BigInt(1),
        },
    ];
    let inserted = parameterized(
        &mut session,
        "INSERT INTO emp VALUES (@P0, @P1)",
        &parameters,
    );
    assert!(inserted.iter().all(Result::is_ok), "{inserted:?}");
    let selected = parameterized(
        &mut session,
        "SELECT NVL(name, 'x') FROM emp WHERE id = @p0 AND name = @P1",
        &parameters,
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].as_ref().ok(), Some(&vec![vec![text("Ada")]]));
    let missing = parameterized(&mut session, "SELECT @P2 FROM dual", &parameters);
    assert!(missing.iter().any(Result::is_err), "{missing:?}");
}

#[test]
fn cast_takes_a_default_on_conversion_error_and_validate_conversion_tests_it() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    let rows = values(
        &mut session,
        "SELECT CAST('abc' AS NUMBER DEFAULT 0 ON CONVERSION ERROR), \
         CAST('12' AS NUMBER DEFAULT 0 ON CONVERSION ERROR), \
         VALIDATE_CONVERSION('abc' AS NUMBER), \
         VALIDATE_CONVERSION('12' AS NUMBER), \
         VALIDATE_CONVERSION(NULL AS NUMBER) FROM dual",
    );
    assert_eq!(
        rows,
        vec![vec![
            number(0),
            number(12),
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(1)
        ]]
    );
    let both_bad = failure(
        &mut session,
        "SELECT CAST('abc' AS NUMBER DEFAULT 'xyz' ON CONVERSION ERROR) FROM dual",
    );
    assert!(both_bad.state().code().starts_with("22"), "{both_bad}");
    let other = Session::with_dialect(&store, Dialect::PostgreSql).execute(
        "SELECT CAST('1' AS int DEFAULT 0 ON CONVERSION ERROR)",
        &mut |_| {},
    );
    assert!(other.is_err());
}

#[test]
fn listagg_distinct_over_a_partition_lists_each_value_once() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "CREATE TABLE staff (dept NUMBER, name VARCHAR2(10))",
    );
    for (dept, name) in [(1, "b"), (1, "a"), (1, "b"), (2, "c")] {
        values(
            &mut session,
            &format!("INSERT INTO staff VALUES ({dept}, '{name}')"),
        );
    }
    let rows = values(
        &mut session,
        "SELECT dept, LISTAGG(DISTINCT name, ',') WITHIN GROUP (ORDER BY name) OVER (PARTITION BY dept) \
         FROM staff ORDER BY dept, name",
    );
    assert_eq!(
        rows,
        vec![
            vec![number(1), text("a,b")],
            vec![number(1), text("a,b")],
            vec![number(1), text("a,b")],
            vec![number(2), text("c")],
        ]
    );
}

#[test]
fn dbms_lob_procedures_build_and_read_a_clob_variable() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(&mut session, "CREATE TABLE notes (body CLOB)");
    values(
        &mut session,
        "DECLARE
           v CLOB;
           part VARCHAR2(20);
           amount NUMBER := 3;
         BEGIN
           DBMS_LOB.CREATETEMPORARY(v, TRUE);
           DBMS_LOB.WRITEAPPEND(v, 5, 'hello world');
           DBMS_LOB.APPEND(v, ', there');
           DBMS_LOB.WRITE(v, 1, 1, 'J');
           DBMS_LOB.READ(v, amount, 2, part);
           INSERT INTO notes VALUES (v || '|' || part || '|' || amount);
           DBMS_LOB.TRIM(v, 4);
           INSERT INTO notes VALUES (v);
           DBMS_LOB.FREETEMPORARY(v);
         END;",
    );
    assert_eq!(
        values(&mut session, "SELECT body FROM notes ORDER BY body"),
        vec![vec![text("Jell")], vec![text("Jello, there|ell|3")]]
    );
}

#[test]
fn scheduler_chains_run_their_steps_by_their_rules() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(&mut session, "CREATE TABLE trail (step VARCHAR2(10))");
    for (program, action) in [
        ("p_a", "INSERT INTO trail VALUES (''a'');"),
        ("p_b", "INSERT INTO trail VALUES (''b'');"),
        ("p_fail", "INSERT INTO no_such_table VALUES (1);"),
        ("p_c", "INSERT INTO trail VALUES (''c'');"),
        ("p_never", "INSERT INTO trail VALUES (''never'');"),
    ] {
        values(
            &mut session,
            &format!(
                "BEGIN DBMS_SCHEDULER.CREATE_PROGRAM(program_name => '{program}', program_type => 'PLSQL_BLOCK', program_action => '{action}', enabled => TRUE); END;"
            ),
        );
    }
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_CHAIN(chain_name => 'load_chain'); END;",
    );
    for (step, program) in [
        ("a", "p_a"),
        ("b", "p_b"),
        ("f", "p_fail"),
        ("c", "p_c"),
        ("n", "p_never"),
    ] {
        values(
            &mut session,
            &format!(
                "BEGIN DBMS_SCHEDULER.DEFINE_CHAIN_STEP(chain_name => 'load_chain', step_name => '{step}', program_name => '{program}'); END;"
            ),
        );
    }
    for (rule, condition, action) in [
        ("r1", "TRUE", "START a"),
        ("r2", "a SUCCEEDED", "START b, f"),
        ("r3", "b COMPLETED AND f FAILED", "START c"),
        ("r4", "f SUCCEEDED", "START n"),
        ("r5", "c COMPLETED", "END"),
    ] {
        values(
            &mut session,
            &format!(
                "BEGIN DBMS_SCHEDULER.DEFINE_CHAIN_RULE(chain_name => 'load_chain', condition => '{condition}', action => '{action}', rule_name => '{rule}'); END;"
            ),
        );
    }
    failure(
        &mut session,
        "BEGIN DBMS_SCHEDULER.RUN_CHAIN(chain_name => 'load_chain', job_name => NULL); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.ENABLE('load_chain'); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_JOB(job_name => 'chain_job', job_type => 'CHAIN', job_action => 'load_chain', enabled => TRUE); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.RUN_JOB('chain_job'); END;",
    );
    assert_eq!(
        values(&mut session, "SELECT step FROM trail ORDER BY step"),
        vec![vec![text("a")], vec![text("b")], vec![text("c")]]
    );
    failure(
        &mut session,
        "BEGIN DBMS_SCHEDULER.DEFINE_CHAIN_RULE(chain_name => 'load_chain', condition => 'a FINISHED', action => 'END'); END;",
    );
    failure(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_JOB(job_name => 'lost', job_type => 'CHAIN', job_action => 'no_chain'); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.DROP_CHAIN('load_chain'); END;",
    );
    failure(
        &mut session,
        "BEGIN DBMS_SCHEDULER.DROP_CHAIN('load_chain'); END;",
    );
}

#[test]
fn scheduler_jobs_take_their_action_from_a_program_and_their_timing_from_a_schedule() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(&mut session, "CREATE TABLE ticks (n NUMBER)");
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_PROGRAM(program_name => 'tick_program', program_type => 'PLSQL_BLOCK', program_action => 'INSERT INTO ticks VALUES (1);', enabled => TRUE); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_SCHEDULE(schedule_name => 'nightly', repeat_interval => 'FREQ=DAILY;BYHOUR=2'); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_JOB(job_name => 'tick_job', program_name => 'tick_program', schedule_name => 'nightly', enabled => TRUE); END;",
    );
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.RUN_JOB('tick_job'); END;",
    );
    assert_eq!(
        values(&mut session, "SELECT COUNT(*) FROM ticks"),
        vec![vec![number(1)]]
    );
    let missing = failure(
        &mut session,
        "BEGIN DBMS_SCHEDULER.CREATE_JOB(job_name => 'orphan', program_name => 'no_such_program'); END;",
    );
    assert!(missing.message().contains("does not exist"), "{missing}");
    values(
        &mut session,
        "BEGIN DBMS_SCHEDULER.DROP_PROGRAM('tick_program'); END;",
    );
    failure(
        &mut session,
        "BEGIN DBMS_SCHEDULER.DROP_PROGRAM('tick_program'); END;",
    );
    assert!(
        session
            .execute(
                "BEGIN DBMS_SCHEDULER.CREATE_SCHEDULE(schedule_name => 'broken', repeat_interval => 'FREQ=SOMETIMES'); END;",
                &mut |_| {}
            )
            .is_err()
    );
}

#[test]
fn column_policies_limit_statements_that_use_a_column_or_hide_its_values() {
    crate::memory_store::use_seeded_random_bytes();
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE staff (id integer PRIMARY KEY, name text, salary integer)",
        "INSERT INTO staff VALUES (1, 'ADA', 900), (2, 'GRACE', 800)",
        "CREATE USER ada LOGIN",
        "GRANT SELECT ON staff TO ada",
    ] {
        values(&mut admin, sql);
    }
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut oracle,
        "CREATE OR REPLACE FUNCTION own_pay(schema_name IN VARCHAR2, table_name IN VARCHAR2) RETURN VARCHAR2 IS\nBEGIN\n  RETURN 'name = SYS_CONTEXT(''USERENV'', ''SESSION_USER'')';\nEND;",
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'STAFF', policy_name => 'PAY', policy_function => 'OWN_PAY', policy_type => DBMS_RLS.STATIC, sec_relevant_cols => 'SALARY'); END;",
    );
    let as_ada = |sql: &str| {
        let mut ada = Session::with_dialect(&store, Dialect::Oracle);
        ada.identify_role("ada", "eggdb").unwrap();
        values(&mut ada, sql)
    };
    assert_eq!(as_ada("SELECT id FROM staff").len(), 2);
    assert_eq!(as_ada("SELECT id FROM staff WHERE salary > 0").len(), 1);
    assert_eq!(as_ada("SELECT * FROM staff").len(), 1);
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.DROP_POLICY(object_name => 'STAFF', policy_name => 'PAY'); END;",
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'STAFF', policy_name => 'PAY', policy_function => 'OWN_PAY', statement_types => 'SELECT', policy_type => DBMS_RLS.STATIC, sec_relevant_cols => 'SALARY', sec_relevant_cols_opt => DBMS_RLS.ALL_ROWS); END;",
    );
    assert_eq!(
        as_ada("SELECT id, salary FROM staff ORDER BY id"),
        vec![
            vec![Value::Integer(1), Value::Integer(900)],
            vec![Value::Integer(2), Value::Null],
        ]
    );
}

#[test]
fn a_grouped_policy_applies_when_the_driving_context_names_its_group() {
    crate::memory_store::use_seeded_random_bytes();
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE orders (id integer PRIMARY KEY, region text)",
        "INSERT INTO orders VALUES (1, 'EU'), (2, 'US')",
        "CREATE USER ada LOGIN",
        "GRANT SELECT ON orders TO ada",
    ] {
        values(&mut admin, sql);
    }
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    for (function, predicate) in [
        ("eu_only", "region = ''EU''"),
        ("us_only", "region = ''US''"),
    ] {
        values(
            &mut oracle,
            &format!(
                "CREATE OR REPLACE FUNCTION {function}(schema_name IN VARCHAR2, table_name IN VARCHAR2) RETURN VARCHAR2 IS\nBEGIN\n  RETURN '{predicate}';\nEND;"
            ),
        );
    }
    for sql in [
        "BEGIN DBMS_RLS.CREATE_POLICY_GROUP(object_name => 'ORDERS', policy_group => 'EUROPE'); END;",
        "BEGIN DBMS_RLS.CREATE_POLICY_GROUP(object_name => 'ORDERS', policy_group => 'AMERICA'); END;",
        "BEGIN DBMS_RLS.ADD_GROUPED_POLICY(object_name => 'ORDERS', policy_group => 'EUROPE', policy_name => 'ROWS_IN', policy_function => 'EU_ONLY', policy_type => DBMS_RLS.STATIC); END;",
        "BEGIN DBMS_RLS.ADD_GROUPED_POLICY(object_name => 'ORDERS', policy_group => 'AMERICA', policy_name => 'ROWS_IN', policy_function => 'US_ONLY', policy_type => DBMS_RLS.STATIC); END;",
    ] {
        values(&mut oracle, sql);
    }
    let count = |store: &MemoryStore| {
        let mut ada = Session::with_dialect(store, Dialect::Oracle);
        ada.identify_role("ada", "eggdb").unwrap();
        values(&mut ada, "SELECT id FROM orders").len()
    };
    assert_eq!(count(&store), 0);
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY_CONTEXT(object_name => 'ORDERS', namespace => 'USERENV', attribute => 'SESSION_USER'); END;",
    );
    assert_eq!(count(&store), 2);
    failure(
        &mut oracle,
        "BEGIN DBMS_RLS.DELETE_POLICY_GROUP(object_name => 'ORDERS', policy_group => 'EUROPE'); END;",
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.DROP_GROUPED_POLICY(object_name => 'ORDERS', group_name => 'EUROPE', policy_name => 'ROWS_IN'); END;",
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.DELETE_POLICY_GROUP(object_name => 'ORDERS', policy_group => 'EUROPE'); END;",
    );
}

#[test]
fn static_vpd_policies_filter_and_check_rows_for_every_user() {
    let store = MemoryStore::default();
    crate::memory_store::use_seeded_random_bytes();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE notes (id integer PRIMARY KEY, owner text, body text)",
        "INSERT INTO notes VALUES (1, 'ADA', 'a1'), (2, 'GRACE', 'g1'), (3, 'ADA', 'a2')",
        "CREATE USER ada LOGIN",
        "CREATE USER grace LOGIN",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO ada, grace",
    ] {
        values(&mut admin, sql);
    }
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut oracle,
        "CREATE OR REPLACE FUNCTION own_rows(schema_name IN VARCHAR2, table_name IN VARCHAR2) RETURN VARCHAR2 IS\nBEGIN\n  RETURN 'owner = SYS_CONTEXT(''USERENV'', ''SESSION_USER'')';\nEND;",
    );
    failure(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'NOTES', policy_name => 'OWN', policy_function => 'OWN_ROWS', policy_type => 'NOT_A_TYPE'); END;",
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'NOTES', policy_name => 'OWN', policy_function => 'OWN_ROWS', statement_types => 'SELECT, INSERT, UPDATE, DELETE', update_check => TRUE, policy_type => DBMS_RLS.STATIC); END;",
    );
    failure(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'NOTES', policy_name => 'OWN', policy_function => 'OWN_ROWS', static_policy => TRUE); END;",
    );
    let as_user = |user: &str| {
        let mut session = Session::with_dialect(&store, Dialect::Oracle);
        session.identify_role(user, "eggdb").unwrap();
        session
    };
    let mut ada = as_user("ada");
    assert_eq!(
        values(&mut ada, "SELECT id FROM notes ORDER BY id"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
    failure(&mut ada, "INSERT INTO notes VALUES (4, 'GRACE', 'g2')");
    values(&mut ada, "INSERT INTO notes VALUES (5, 'ADA', 'a3')");
    let mut grace = as_user("grace");
    assert_eq!(
        values(&mut grace, "SELECT id FROM notes ORDER BY id"),
        vec![vec![Value::Integer(2)]]
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ENABLE_POLICY(object_name => 'NOTES', policy_name => 'OWN', enable => FALSE); END;",
    );
    let mut grace = as_user("grace");
    assert_eq!(
        values(&mut grace, "SELECT count(*) FROM notes"),
        vec![vec![number(4)]]
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ENABLE_POLICY(object_name => 'NOTES', policy_name => 'OWN', enable => TRUE); END;",
    );
    let mut grace = as_user("grace");
    assert_eq!(
        values(&mut grace, "SELECT count(*) FROM notes"),
        vec![vec![number(1)]]
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.DROP_POLICY(NULL, 'NOTES', 'OWN'); END;",
    );
    failure(
        &mut oracle,
        "BEGIN DBMS_RLS.DROP_POLICY(NULL, 'NOTES', 'OWN'); END;",
    );
    let mut ada = as_user("ada");
    assert_eq!(
        values(&mut ada, "SELECT count(*) FROM notes"),
        vec![vec![number(4)]]
    );
}

#[test]
fn a_dynamic_vpd_policy_asks_its_function_at_every_statement() {
    let store = MemoryStore::default();
    let mut admin = Session::new(&store);
    for sql in [
        "CREATE TABLE notes (id integer PRIMARY KEY, body text)",
        "INSERT INTO notes VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "CREATE TABLE vpd_config (min_id integer)",
        "INSERT INTO vpd_config VALUES (1)",
        "CREATE USER ada LOGIN",
        "GRANT SELECT ON notes TO ada",
        "GRANT SELECT ON vpd_config TO ada",
    ] {
        values(&mut admin, sql);
    }
    let mut oracle = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut oracle,
        "CREATE OR REPLACE FUNCTION from_config(schema_name IN VARCHAR2, table_name IN VARCHAR2) RETURN VARCHAR2 IS\n  floor_id NUMBER;\nBEGIN\n  SELECT min_id INTO floor_id FROM vpd_config;\n  RETURN 'id >= ' || floor_id;\nEND;",
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ADD_POLICY(object_name => 'NOTES', policy_name => 'FLOOR', policy_function => 'FROM_CONFIG', statement_types => 'SELECT'); END;",
    );
    let as_ada = || {
        let mut session = Session::with_dialect(&store, Dialect::Oracle);
        session.identify_role("ada", "eggdb").unwrap();
        session
    };
    let mut ada = as_ada();
    assert_eq!(
        values(&mut ada, "SELECT count(*) FROM notes"),
        vec![vec![number(3)]]
    );
    values(&mut admin, "UPDATE vpd_config SET min_id = 3");
    assert_eq!(
        values(&mut ada, "SELECT count(*) FROM notes"),
        vec![vec![number(1)]]
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.ENABLE_POLICY(object_name => 'NOTES', policy_name => 'FLOOR', enable => FALSE); END;",
    );
    let mut ada = as_ada();
    assert_eq!(
        values(&mut ada, "SELECT count(*) FROM notes"),
        vec![vec![number(3)]]
    );
    values(
        &mut oracle,
        "BEGIN DBMS_RLS.DROP_POLICY(NULL, 'NOTES', 'FLOOR'); END;",
    );
}

#[test]
fn application_info_and_the_client_identifier_show_in_sys_context() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "BEGIN DBMS_APPLICATION_INFO.SET_MODULE('billing', 'close month'); DBMS_SESSION.SET_IDENTIFIER('ada@web'); END;",
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT SYS_CONTEXT('USERENV', 'MODULE'), SYS_CONTEXT('USERENV', 'ACTION'), SYS_CONTEXT('USERENV', 'CLIENT_IDENTIFIER') FROM dual"
        ),
        vec![vec![text("billing"), text("close month"), text("ada@web")]]
    );
    values(
        &mut session,
        "BEGIN DBMS_APPLICATION_INFO.SET_ACTION(NULL); DBMS_SESSION.CLEAR_IDENTIFIER; DBMS_LOCK.SLEEP(0); END;",
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT SYS_CONTEXT('USERENV', 'ACTION'), SYS_CONTEXT('USERENV', 'CLIENT_IDENTIFIER') FROM dual"
        ),
        vec![vec![Value::Null, Value::Null]]
    );
    failure(&mut session, "BEGIN DBMS_LOCK.SLEEP(-1); END;");
    values(&mut session, "CREATE TABLE stats_target (id NUMBER)");
    values(
        &mut session,
        "BEGIN DBMS_STATS.GATHER_TABLE_STATS(ownname => NULL, tabname => 'STATS_TARGET'); DBMS_STATS.GATHER_SCHEMA_STATS(USER); END;",
    );
    failure(&mut session, "BEGIN DBMS_SESSION.NO_SUCH_MEMBER; END;");
}

#[test]
fn application_contexts_are_set_only_by_their_trusted_package() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "CREATE OR REPLACE PACKAGE tenant_ctx AS\n  PROCEDURE choose(tenant VARCHAR2);\n  PROCEDURE forget;\nEND tenant_ctx;",
    );
    values(
        &mut session,
        "CREATE OR REPLACE PACKAGE BODY tenant_ctx AS\n  PROCEDURE choose(tenant VARCHAR2) IS\n  BEGIN\n    DBMS_SESSION.SET_CONTEXT('app_ctx', 'tenant', tenant);\n  END choose;\n  PROCEDURE forget IS\n  BEGIN\n    DBMS_SESSION.CLEAR_CONTEXT('app_ctx', NULL, 'tenant');\n  END forget;\nEND tenant_ctx;",
    );
    failure(&mut session, "BEGIN tenant_ctx.choose('acme'); END;");
    values(&mut session, "CREATE CONTEXT app_ctx USING tenant_ctx");
    failure(&mut session, "CREATE CONTEXT app_ctx USING tenant_ctx");
    values(
        &mut session,
        "CREATE OR REPLACE CONTEXT app_ctx USING tenant_ctx",
    );
    values(&mut session, "BEGIN tenant_ctx.choose('acme'); END;");
    assert_eq!(
        values(
            &mut session,
            "SELECT SYS_CONTEXT('APP_CTX', 'TENANT'), SYS_CONTEXT('app_ctx', 'other') FROM dual"
        ),
        vec![vec![text("acme"), Value::Null]]
    );
    failure(
        &mut session,
        "BEGIN DBMS_SESSION.SET_CONTEXT('app_ctx', 'tenant', 'spoofed'); END;",
    );
    assert_eq!(
        values(
            &mut session,
            "SELECT SYS_CONTEXT('app_ctx', 'tenant') FROM dual"
        ),
        vec![vec![text("acme")]]
    );
    values(&mut session, "BEGIN tenant_ctx.forget; END;");
    assert_eq!(
        values(
            &mut session,
            "SELECT SYS_CONTEXT('app_ctx', 'tenant') FROM dual"
        ),
        vec![vec![Value::Null]]
    );
    values(&mut session, "DROP CONTEXT app_ctx");
    failure(&mut session, "DROP CONTEXT app_ctx");
}

#[test]
fn dbms_metadata_get_ddl_writes_tables_and_views_in_oracle_form() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "CREATE TABLE emp (id NUMBER(6) PRIMARY KEY, name VARCHAR2(20) NOT NULL)",
    );
    values(
        &mut session,
        "CREATE VIEW emp_names AS SELECT name FROM emp",
    );
    let table = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('TABLE', 'EMP') FROM dual",
    );
    let Value::Text(table) = &table[0][0] else {
        panic!("text DDL: {table:?}");
    };
    assert!(table.starts_with("CREATE TABLE"), "{table}");
    assert!(table.contains("EMP"), "{table}");
    assert!(table.contains("NAME"), "{table}");
    let view = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('VIEW', 'EMP_NAMES') FROM dual",
    );
    let Value::Text(view) = &view[0][0] else {
        panic!("text DDL: {view:?}");
    };
    assert!(
        view.starts_with("CREATE OR REPLACE FORCE VIEW EMP_NAMES AS"),
        "{view}"
    );
    let missing = failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('TABLE', 'NOPE') FROM dual",
    );
    assert!(missing.message().starts_with("ORA-31603"), "{missing}");
    let wrong = failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('SYNONYMISH', 'EMP') FROM dual",
    );
    assert!(wrong.message().starts_with("ORA-31600"), "{wrong}");
    failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('VIEW', 'EMP') FROM dual",
    );
    values(
        &mut session,
        "CREATE UNIQUE INDEX emp_name_ix ON emp (name)",
    );
    values(
        &mut session,
        "CREATE SEQUENCE emp_seq START WITH 10 INCREMENT BY 5 CACHE 20",
    );
    let index = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('INDEX', 'EMP_NAME_IX') FROM dual",
    );
    assert_eq!(
        index[0][0],
        Value::Text("CREATE UNIQUE INDEX \"EMP_NAME_IX\" ON \"EMP\" (\"NAME\");".to_owned())
    );
    let sequence = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('SEQUENCE', 'EMP_SEQ') FROM dual",
    );
    let Value::Text(sequence) = &sequence[0][0] else {
        panic!("text DDL: {sequence:?}");
    };
    assert!(
        sequence.starts_with("CREATE SEQUENCE \"EMP_SEQ\" MINVALUE 1 "),
        "{sequence}"
    );
    assert!(
        sequence.contains("INCREMENT BY 5 START WITH 10 CACHE 20 NOCYCLE;"),
        "{sequence}"
    );
    failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('INDEX', 'EMP_SEQ') FROM dual",
    );
    values(&mut session, "CREATE USER scott IDENTIFIED BY tiger");
    values(&mut session, "GRANT SELECT, UPDATE ON emp TO scott");
    let user = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('USER', 'SCOTT') FROM dual",
    );
    let Value::Text(user) = &user[0][0] else {
        panic!("text DDL: {user:?}");
    };
    assert!(
        user.starts_with("CREATE USER \"SCOTT\" IDENTIFIED BY VALUES"),
        "{user}"
    );
    let granted = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_GRANTED_DDL('OBJECT_GRANT', 'SCOTT') FROM dual",
    );
    let Value::Text(granted) = &granted[0][0] else {
        panic!("text DDL: {granted:?}");
    };
    assert!(
        granted.contains("GRANT SELECT ON \"EMP\" TO \"SCOTT\""),
        "{granted}"
    );
    assert!(
        granted.contains("GRANT UPDATE ON \"EMP\" TO \"SCOTT\""),
        "{granted}"
    );
    let none = failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_GRANTED_DDL('OBJECT_GRANT', 'NOBODY') FROM dual",
    );
    assert!(none.message().starts_with("ORA-31603"), "{none}");
    values(&mut session, "CREATE ROLE clerk");
    values(&mut session, "GRANT clerk TO scott");
    let roles = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_GRANTED_DDL('ROLE_GRANT', 'SCOTT') FROM dual",
    );
    let Value::Text(roles) = &roles[0][0] else {
        panic!("text DDL: {roles:?}");
    };
    assert!(roles.contains("GRANT \"CLERK\" TO \"SCOTT\""), "{roles}");
    assert!(!roles.contains(" ON "), "{roles}");
    values(&mut session, "CREATE SYNONYM staff FOR emp");
    values(&mut session, "CREATE PUBLIC SYNONYM everyone FOR emp");
    let private = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('SYNONYM', 'STAFF') FROM dual",
    );
    let Value::Text(private) = &private[0][0] else {
        panic!("text DDL: {private:?}");
    };
    assert!(
        private.starts_with("CREATE OR REPLACE EDITIONABLE SYNONYM "),
        "{private}"
    );
    assert!(
        private.contains(".\"STAFF\" FOR ") && private.ends_with(".\"EMP\";"),
        "{private}"
    );
    let public = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('SYNONYM', 'EVERYONE', 'PUBLIC') FROM dual",
    );
    let Value::Text(public) = &public[0][0] else {
        panic!("text DDL: {public:?}");
    };
    assert!(
        public.starts_with("CREATE OR REPLACE PUBLIC SYNONYM \"EVERYONE\" FOR "),
        "{public}"
    );
    failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('SYNONYM', 'EVERYONE') FROM dual",
    );
    let indexes = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('INDEX', 'EMP') FROM dual",
    );
    let Value::Text(indexes) = &indexes[0][0] else {
        panic!("text DDL: {indexes:?}");
    };
    assert!(
        indexes.contains("CREATE UNIQUE INDEX \"EMP_NAME_IX\" ON \"EMP\" (\"NAME\");"),
        "{indexes}"
    );
    let grants = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('OBJECT_GRANT', 'EMP') FROM dual",
    );
    let Value::Text(grants) = &grants[0][0] else {
        panic!("text DDL: {grants:?}");
    };
    assert!(
        grants.contains("GRANT SELECT ON \"EMP\" TO \"SCOTT\";"),
        "{grants}"
    );
    values(
        &mut session,
        "ALTER TABLE emp ADD CONSTRAINT emp_name_long CHECK (LENGTH(name) > 1)",
    );
    values(&mut session, "COMMENT ON TABLE emp IS 'People''s rows'");
    let checks = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('CONSTRAINT', 'EMP') FROM dual",
    );
    let Value::Text(checks) = &checks[0][0] else {
        panic!("text DDL: {checks:?}");
    };
    assert!(
        checks.contains("ALTER TABLE \"EMP\" ADD CONSTRAINT \"EMP_NAME_LONG\" CHECK"),
        "{checks}"
    );
    let comments = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('COMMENT', 'EMP') FROM dual",
    );
    let Value::Text(comments) = &comments[0][0] else {
        panic!("text DDL: {comments:?}");
    };
    assert!(
        comments.contains("COMMENT ON TABLE \"EMP\" IS 'People''s rows';"),
        "{comments}"
    );
    let no_keys = failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('REF_CONSTRAINT', 'EMP') FROM dual",
    );
    assert!(no_keys.message().starts_with("ORA-31608"), "{no_keys}");
    let none = failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DEPENDENT_DDL('OBJECT_GRANT', 'EMP_NAMES') FROM dual",
    );
    assert!(none.message().starts_with("ORA-31603"), "{none}");
    values(
        &mut session,
        "CREATE OR REPLACE FUNCTION double_it(n NUMBER) RETURN NUMBER IS BEGIN RETURN n * 2; END;",
    );
    let function = values(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('FUNCTION', 'DOUBLE_IT') FROM dual",
    );
    let Value::Text(function) = &function[0][0] else {
        panic!("text DDL: {function:?}");
    };
    assert!(
        function.to_ascii_uppercase().contains("FUNCTION DOUBLE_IT"),
        "{function}"
    );
    assert!(function.contains("RETURN n * 2"), "{function}");
    failure(
        &mut session,
        "SELECT DBMS_METADATA.GET_DDL('PROCEDURE', 'DOUBLE_IT') FROM dual",
    );
}

#[test]
fn rowid_xmltype_vector_spatial_and_long_raw_columns_take_their_values() {
    let store = MemoryStore::default();
    let mut session = Session::with_dialect(&store, Dialect::Oracle);
    values(
        &mut session,
        "CREATE TABLE things (id NUMBER PRIMARY KEY, kept UROWID(4000), doc XMLTYPE, embedding VECTOR(3, FLOAT32), shape SDO_GEOMETRY, raw LONG RAW)",
    );
    values(
        &mut session,
        "INSERT INTO things (id, kept, doc, raw) VALUES (1, 'AAAR3sAAEAAAACXAAA', '<a>1</a>', HEXTORAW('00FF'))",
    );
    assert_eq!(
        values(&mut session, "SELECT kept, doc FROM things"),
        vec![vec![text("AAAR3sAAEAAAACXAAA"), text("<a>1</a>")]]
    );
    let refused = failure(&mut session, "CREATE TABLE files (f BFILE)");
    assert!(refused.message().contains("BFILE"), "{refused}");
}
