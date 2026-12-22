use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Session, SqlError};

fn run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs.pop().unwrap_or_default())
}

fn answer(session: &mut Session<'_>, sql: &str) -> String {
    run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn state(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state().code().to_owned(),
    }
}

#[test]
fn unique_nulls_not_distinct_treats_nulls_as_equal() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE pairs (a int, b int, UNIQUE NULLS NOT DISTINCT (a, b))");
    answer(&mut session, "INSERT INTO pairs VALUES (1, NULL)");
    assert_eq!(state(&mut session, "INSERT INTO pairs VALUES (1, NULL)"), "23505");
    answer(&mut session, "CREATE TABLE singles (a int UNIQUE NULLS NOT DISTINCT)");
    answer(&mut session, "INSERT INTO singles VALUES (NULL)");
    assert_eq!(state(&mut session, "INSERT INTO singles VALUES (NULL)"), "23505");
    answer(&mut session, "CREATE TABLE indexed (a int)");
    answer(&mut session, "CREATE UNIQUE INDEX indexed_a ON indexed (a) NULLS NOT DISTINCT");
    answer(&mut session, "INSERT INTO indexed VALUES (NULL)");
    assert_eq!(state(&mut session, "INSERT INTO indexed VALUES (NULL)"), "23505");
    answer(&mut session, "CREATE TABLE plain (a int UNIQUE)");
    answer(&mut session, "INSERT INTO plain VALUES (NULL), (NULL)");
    assert_eq!(
        answer(&mut session, "SELECT indnullsnotdistinct AS n FROM pg_index WHERE indexrelid = 'indexed_a'::regclass"),
        "n\nt\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT pg_get_indexdef('indexed_a'::regclass) AS d"),
        "d\nCREATE UNIQUE INDEX indexed_a ON public.indexed USING btree (a) NULLS NOT DISTINCT\nSELECT 1"
    );
}

#[test]
fn user_aggregates_fold_rows_through_state_and_final_functions() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE FUNCTION add_square(bigint, int) RETURNS bigint LANGUAGE sql AS 'SELECT $1 + $2 * $2'");
    answer(&mut session, "CREATE FUNCTION halved(bigint) RETURNS numeric LANGUAGE sql AS 'SELECT $1 / 2.0'");
    answer(&mut session, "CREATE AGGREGATE sum_squares(int) (SFUNC = add_square, STYPE = bigint, INITCOND = '0')");
    answer(&mut session, "CREATE AGGREGATE half_squares(int) (SFUNC = add_square, STYPE = bigint, INITCOND = '0', FINALFUNC = halved)");
    answer(&mut session, "CREATE AGGREGATE my_sum(int) (SFUNC = int4pl, STYPE = int)");
    answer(&mut session, "CREATE AGGREGATE my_max(int) (SFUNC = int4larger, STYPE = int)");
    answer(&mut session, "CREATE TABLE numbers (g int, x int)");
    answer(&mut session, "INSERT INTO numbers VALUES (1, 1), (1, 2), (2, 3), (2, NULL)");
    assert_eq!(
        answer(&mut session, "SELECT g, sum_squares(x) AS s FROM numbers GROUP BY g ORDER BY g"),
        "g|s\n1|5\n2|9\nSELECT 2"
    );
    assert_eq!(answer(&mut session, "SELECT half_squares(x) AS h FROM numbers WHERE g = 1"), "h\n2.5\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT my_sum(x) AS s, my_max(x) AS m FROM numbers"), "s|m\n6|3\nSELECT 1");
    assert_eq!(state(&mut session, "CREATE AGGREGATE my_sum(int) (SFUNC = int4pl, STYPE = int)"), "42723");
    answer(&mut session, "DROP AGGREGATE my_sum(int)");
    assert_eq!(state(&mut session, "DROP AGGREGATE my_sum(int)"), "42883");
    answer(&mut session, "DROP AGGREGATE IF EXISTS my_sum(int)");
}

#[test]
fn tablespaces_languages_access_methods_and_security_labels_are_kept() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLESPACE fast LOCATION '/data/fast'");
    answer(&mut session, "CREATE TABLE placed (a int) TABLESPACE fast");
    answer(&mut session, "ALTER TABLE placed SET TABLESPACE pg_default");
    answer(&mut session, "CREATE INDEX placed_a ON placed (a) TABLESPACE fast");
    answer(&mut session, "ALTER INDEX placed_a SET TABLESPACE fast");
    assert_eq!(state(&mut session, "CREATE TABLE lost (a int) TABLESPACE nowhere"), "42704");
    assert_eq!(
        answer(&mut session, "SELECT spcname FROM pg_tablespace WHERE spcname = 'fast'"),
        "spcname\nfast\nSELECT 1"
    );
    assert_eq!(state(&mut session, "CREATE TABLESPACE pg_mine LOCATION '/x'"), "42939");
    assert_eq!(state(&mut session, "CREATE TABLESPACE fast LOCATION '/y'"), "42710");
    answer(&mut session, "ALTER TABLESPACE fast RENAME TO quick");
    answer(&mut session, "DROP TABLESPACE quick");
    answer(&mut session, "DROP TABLESPACE IF EXISTS quick");
    answer(&mut session, "CREATE OR REPLACE PROCEDURAL LANGUAGE plpgsql");
    assert_eq!(state(&mut session, "CREATE LANGUAGE plperl"), "0A000");
    answer(&mut session, "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler");
    assert_eq!(answer(&mut session, "SELECT amtype FROM pg_am WHERE amname = 'heap2'"), "amtype\nt\nSELECT 1");
    assert_eq!(state(&mut session, "CREATE ACCESS METHOD odd TYPE INDEX HANDLER my_handler"), "42883");
    answer(&mut session, "SECURITY LABEL ON TABLE placed IS 'secret'");
    assert_eq!(
        answer(&mut session, "SELECT label, provider FROM pg_seclabels WHERE objname = 'public.placed'"),
        "label|provider\nsecret|eggdb\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SECURITY LABEL FOR selinux ON TABLE placed IS 'x'"), "22023");
    answer(&mut session, "SECURITY LABEL ON TABLE placed IS NULL");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM pg_seclabel"), "n\n0\nSELECT 1");
}

#[test]
fn user_operators_casts_collations_and_rules_take_effect() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE FUNCTION approx_equal(numeric, numeric) RETURNS boolean LANGUAGE sql AS 'SELECT abs($1 - $2) < 0.01'");
    answer(&mut session, "CREATE OPERATOR ~== (FUNCTION = approx_equal, LEFTARG = numeric, RIGHTARG = numeric)");
    assert_eq!(answer(&mut session, "SELECT 1.001 ~== 1.002 AS a"), "a\nt\nSELECT 1");
    answer(&mut session, "CREATE FUNCTION negated(int) RETURNS int LANGUAGE sql AS 'SELECT -$1'");
    answer(&mut session, "CREATE OPERATOR !- (FUNCTION = negated, RIGHTARG = int)");
    assert_eq!(answer(&mut session, "SELECT !- 5 AS n"), "n\n-5\nSELECT 1");
    assert_eq!(state(&mut session, "SELECT 1 ### 2"), "42883");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM pg_operator WHERE oprname = '~=='"), "n\n1\nSELECT 1");
    answer(&mut session, "DROP OPERATOR ~== (numeric, numeric)");
    assert_eq!(state(&mut session, "SELECT 1.0 ~== 1.0"), "42883");

    answer(&mut session, "CREATE TYPE mood AS ENUM ('sad', 'happy')");
    answer(
        &mut session,
        "CREATE FUNCTION mood_of(int) RETURNS mood LANGUAGE sql AS 'SELECT CASE WHEN $1 > 0 THEN ''happy''::mood ELSE ''sad''::mood END'",
    );
    answer(&mut session, "CREATE CAST (int AS mood) WITH FUNCTION mood_of(int)");
    assert_eq!(answer(&mut session, "SELECT 5::mood AS m"), "m\nhappy\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT 'sad'::mood AS m"), "m\nsad\nSELECT 1");
    answer(&mut session, "DROP CAST (int AS mood)");

    answer(&mut session, "CREATE COLLATION german (provider = icu, locale = 'de-DE')");
    assert_eq!(answer(&mut session, "SELECT 'a' < 'B' COLLATE german AS c"), "c\nt\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT collname FROM pg_collation WHERE collname = 'german'"), "collname\ngerman\nSELECT 1");
    assert_eq!(state(&mut session, "CREATE COLLATION klingon (locale = 'tlh')"), "0A000");
    answer(&mut session, "DROP COLLATION german");

    answer(&mut session, "CREATE TABLE items (id int, name text)");
    answer(&mut session, "CREATE TABLE item_log (id int, action text)");
    answer(&mut session, "CREATE RULE log_insert AS ON INSERT TO items DO ALSO INSERT INTO item_log VALUES (NEW.id, 'insert')");
    answer(&mut session, "INSERT INTO items VALUES (1, 'a')");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM item_log"), "n\n1\nSELECT 1");
    answer(&mut session, "CREATE RULE no_delete AS ON DELETE TO items DO INSTEAD NOTHING");
    answer(&mut session, "DELETE FROM items");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM items"), "n\n1\nSELECT 1");
    assert_eq!(
        answer(&mut session, "SELECT rulename FROM pg_rules ORDER BY rulename"),
        "rulename\nlog_insert\nno_delete\nSELECT 2"
    );
    assert_eq!(state(&mut session, "CREATE RULE no_delete AS ON DELETE TO items DO INSTEAD NOTHING"), "42710");
    answer(&mut session, "DROP RULE no_delete ON items");
    answer(&mut session, "DELETE FROM items");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM items"), "n\n0\nSELECT 1");
    assert_eq!(state(&mut session, "CREATE RULE peek AS ON SELECT TO items DO INSTEAD SELECT 1"), "0A000");
}

#[test]
fn diagnostics_check_indexes_prewarm_tables_and_list_aggregates() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for extension in ["amcheck", "pg_prewarm", "pg_buffercache"] {
        answer(&mut session, &format!("CREATE EXTENSION IF NOT EXISTS {extension}"));
    }
    answer(&mut session, "CREATE TABLE checked (id int PRIMARY KEY, v text)");
    answer(&mut session, "CREATE INDEX checked_v ON checked (v)");
    answer(&mut session, "INSERT INTO checked VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    assert_eq!(answer(&mut session, "SELECT bt_index_check('checked_v'::regclass) AS c"), "c\n\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT pg_prewarm('checked'::regclass) AS n"), "n\n6\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM pg_buffercache"), "n\n0\nSELECT 1");
    answer(&mut session, "CREATE AGGREGATE product_of(int) (SFUNC = int4mul, STYPE = int)");
    assert_eq!(
        answer(&mut session, "SELECT p.prokind, a.aggkind FROM pg_proc p JOIN pg_aggregate a ON a.aggfnoid = p.oid WHERE p.proname = 'product_of'"),
        "prokind|aggkind\na|n\nSELECT 1"
    );
}

#[test]
fn tailored_collations_order_map_case_and_key_unique_indexes() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE words (w text)");
    answer(&mut session, "INSERT INTO words VALUES ('öl'), ('zebra'), ('ål'), ('apa')");
    assert_eq!(
        answer(&mut session, "SELECT w FROM words ORDER BY w COLLATE \"sv-SE-x-icu\""),
        "w\napa\nzebra\nål\nöl\nSELECT 4"
    );
    assert_eq!(
        answer(&mut session, "SELECT upper('istanbul' COLLATE \"tr-TR-x-icu\") AS u, lower('ILIK' COLLATE \"tr-TR-x-icu\") AS l"),
        "u|l\nİSTANBUL|ılık\nSELECT 1"
    );
    answer(&mut session, "CREATE TABLE users (email text)");
    answer(&mut session, "CREATE UNIQUE INDEX users_email ON users (email COLLATE \"und-u-ks-level2\")");
    answer(&mut session, "INSERT INTO users VALUES ('Ann@example.com')");
    assert_eq!(state(&mut session, "INSERT INTO users VALUES ('ann@EXAMPLE.com')"), "23505");
    assert_eq!(
        answer(&mut session, "SELECT pg_get_indexdef('users_email'::regclass) AS d"),
        "d\nCREATE UNIQUE INDEX users_email ON public.users USING btree (email COLLATE \"und-u-ks-level2\")\nSELECT 1"
    );
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM users WHERE email = 'ann@example.com'"), "n\n0\nSELECT 1");
}

#[test]
fn user_aggregates_overload_by_type_and_run_over_windows_and_filters() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE AGGREGATE combined(int) (SFUNC = int4pl, STYPE = int)");
    answer(&mut session, "CREATE AGGREGATE combined(text) (SFUNC = textcat, STYPE = text)");
    answer(
        &mut session,
        "CREATE AGGREGATE moving_sum(int) (SFUNC = int4pl, STYPE = int, MSFUNC = int4pl, MINVFUNC = int4mi, MSTYPE = int)",
    );
    answer(&mut session, "CREATE TABLE parts (x int, w text)");
    answer(&mut session, "INSERT INTO parts VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    assert_eq!(
        answer(&mut session, "SELECT combined(x) AS n, combined(w) AS t FROM parts"),
        "n|t\n6|abc\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT x, combined(x) OVER (ORDER BY x) AS s FROM parts ORDER BY x"),
        "x|s\n1|1\n2|3\n3|6\nSELECT 3"
    );
    assert_eq!(
        answer(
            &mut session,
            "SELECT x, moving_sum(x) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS s FROM parts ORDER BY x"
        ),
        "x|s\n1|1\n2|3\n3|5\nSELECT 3"
    );
    assert_eq!(
        answer(&mut session, "SELECT combined(x) FILTER (WHERE x > 1) FROM parts"),
        "combined\n5\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT combined(x > 1) FROM parts"), "42883");
    assert_eq!(state(&mut session, "SELECT lower(w) FILTER (WHERE x > 1) FROM parts"), "42809");
    assert_eq!(state(&mut session, "SELECT lower(w) OVER () FROM parts"), "42809");
    assert_eq!(
        state(&mut session, "CREATE AGGREGATE half_moving(int) (SFUNC = int4pl, STYPE = int, MSTYPE = int)"),
        "42P13"
    );
    assert_eq!(state(&mut session, "CREATE AGGREGATE combined(text) (SFUNC = textcat, STYPE = text)"), "42723");
    answer(&mut session, "DROP AGGREGATE combined(text)");
    assert_eq!(answer(&mut session, "SELECT combined(x) AS n FROM parts"), "n\n6\nSELECT 1");
}

#[test]
fn operators_and_casts_are_picked_by_the_types_of_their_operands() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE FUNCTION int_near(int, int) RETURNS boolean LANGUAGE sql AS 'SELECT abs($1 - $2) < 2'");
    answer(&mut session, "CREATE FUNCTION text_near(text, text) RETURNS boolean LANGUAGE sql AS 'SELECT lower($1) = lower($2)'");
    answer(&mut session, "CREATE OPERATOR ~== (FUNCTION = int_near, LEFTARG = int, RIGHTARG = int)");
    answer(&mut session, "CREATE OPERATOR ~== (FUNCTION = text_near, LEFTARG = text, RIGHTARG = text)");
    assert_eq!(
        answer(&mut session, "SELECT 1 ~== 2 AS n, 'A'::text ~== 'a' AS t, 1 ~== 5 AS far"),
        "n|t|far\nt|t|f\nSELECT 1"
    );
    assert_eq!(state(&mut session, "SELECT true ~== false"), "42883");

    answer(&mut session, "CREATE TYPE mood AS ENUM ('sad', 'happy')");
    answer(&mut session, "CREATE FUNCTION both_moods(mood, mood) RETURNS text LANGUAGE sql AS 'SELECT $1::text || $2::text'");
    answer(&mut session, "CREATE OPERATOR + (FUNCTION = both_moods, LEFTARG = mood, RIGHTARG = mood)");
    assert_eq!(
        answer(&mut session, "SELECT 'sad'::mood + 'happy'::mood AS m, 1 + 2 AS n"),
        "m|n\nsadhappy|3\nSELECT 1"
    );

    answer(
        &mut session,
        "CREATE FUNCTION mood_rank(mood) RETURNS int LANGUAGE sql AS 'SELECT CASE WHEN $1 = ''happy'' THEN 2 ELSE 1 END'",
    );
    answer(&mut session, "CREATE FUNCTION doubled(int) RETURNS int LANGUAGE sql AS 'SELECT $1 * 2'");
    assert_eq!(state(&mut session, "SELECT doubled('happy'::mood)"), "42883");
    answer(&mut session, "CREATE CAST (mood AS int) WITH FUNCTION mood_rank(mood) AS IMPLICIT");
    assert_eq!(
        answer(&mut session, "SELECT doubled('happy'::mood) AS d, 'happy'::mood * 10 AS t"),
        "d|t\n4|20\nSELECT 1"
    );

    answer(
        &mut session,
        "CREATE FUNCTION mood_of(int) RETURNS mood LANGUAGE sql AS 'SELECT CASE WHEN $1 > 0 THEN ''happy''::mood ELSE ''sad''::mood END'",
    );
    answer(&mut session, "CREATE CAST (int AS mood) WITH FUNCTION mood_of(int) AS ASSIGNMENT");
    answer(&mut session, "CREATE TABLE days (id int, m mood)");
    answer(&mut session, "INSERT INTO days VALUES (1, 5), (2, 0), (3, 'sad')");
    answer(&mut session, "INSERT INTO days SELECT 4, 7");
    answer(&mut session, "UPDATE days SET m = id - 1 WHERE id = 1");
    assert_eq!(
        answer(&mut session, "SELECT id, m FROM days ORDER BY id"),
        "id|m\n1|sad\n2|sad\n3|sad\n4|happy\nSELECT 4"
    );
}

#[test]
fn pageinspect_needs_a_database_file_and_verify_heapam_finds_a_sound_table_clean() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE EXTENSION pageinspect");
    answer(&mut session, "CREATE TABLE sound (id int PRIMARY KEY, v text NOT NULL)");
    answer(&mut session, "INSERT INTO sound VALUES (1, 'a'), (2, 'b')");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM verify_heapam('sound')"), "n\n0\nSELECT 1");
    assert_eq!(state(&mut session, "SELECT * FROM verify_heapam('missing')"), "42P01");
    assert_eq!(state(&mut session, "SELECT * FROM bt_metap('sound')"), "0A000");
}
