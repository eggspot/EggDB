use crate::Session;
use crate::memory_store::MemoryStore;
use crate::server_view_tests::{farm, one, rows, run, state};

#[test]
fn every_built_in_extension_installs() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for name in [
        "tablefunc", "dblink", "postgres_fdw", "file_fdw", "btree_gin", "btree_gist", "bloom", "dict_int", "dict_xsyn", "intagg",
        "lo", "seg", "autoinc", "insert_username", "moddatetime", "refint", "sslinfo", "tcn", "xml2", "pgrowlocks", "pgstattuple",
        "pg_freespacemap", "pg_visibility", "pg_walinspect",
    ] {
        run(&mut session, &[&format!("CREATE EXTENSION {name}")]);
    }
    run(&mut session, &["LOAD 'auto_explain'", "LOAD '$libdir/tablefunc'"]);
    assert_eq!(state(&mut session, "LOAD 'henhouse'"), "58P01");
}

#[test]
fn cross_tabulations_place_values_by_order_or_by_category() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE laid (hen text, month text, eggs integer)",
            "INSERT INTO laid VALUES ('ada', 'jan', 20), ('ada', 'feb', 18), ('bea', 'feb', 9)",
        ],
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT * FROM crosstab('SELECT hen, month, eggs FROM laid ORDER BY 1, 2') AS c(hen text, first integer, second integer)"
        ),
        ["ada|18|20", "bea|9|NULL"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT * FROM crosstab('SELECT hen, month, eggs FROM laid ORDER BY 1', 'VALUES (''jan''), (''feb'')') AS c(hen text, jan integer, feb integer)"
        ),
        ["ada|20|18", "bea|NULL|9"]
    );
    assert_eq!(state(&mut session, "SELECT * FROM crosstab('SELECT hen, month, eggs FROM laid') AS c"), "42601");
}

#[test]
fn trees_are_walked_from_a_start_and_loops_are_found() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE coops (id text, inside text)",
            "INSERT INTO coops VALUES ('farm', NULL), ('barn', 'farm'), ('nest', 'barn'), ('shed', 'farm')",
        ],
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT * FROM connectby('coops', 'id', 'inside', 'farm', 0, '/') AS t(id text, inside text, level integer, branch text)"
        ),
        ["farm|NULL|0|farm", "barn|farm|1|farm/barn", "nest|barn|2|farm/barn/nest", "shed|farm|1|farm/shed"]
    );
    run(&mut session, &["UPDATE coops SET inside = 'nest' WHERE id = 'farm'"]);
    assert_eq!(
        state(
            &mut session,
            "SELECT * FROM connectby('coops', 'id', 'inside', 'farm', 0, '/') AS t(id text, inside text, level integer, branch text)"
        ),
        "42P19"
    );
    assert_eq!(one(&mut session, "SELECT count(*) FROM normal_rand(50, 5, 3)"), "50");
}

#[test]
fn integers_go_into_arrays_and_out_again() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    assert_eq!(one(&mut session, "SELECT int_array_aggregate(id) FROM (SELECT id FROM hens ORDER BY id) AS h"), "{1,2,3}");
    assert_eq!(rows(&mut session, "SELECT * FROM int_array_enum('{4,5}'::integer[])"), ["4", "5"]);
}

#[test]
fn segments_compare_overlap_and_contain() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    assert_eq!(one(&mut session, "SELECT '5(+-)0.3'::seg"), "4.7 .. 5.3");
    assert_eq!(one(&mut session, "SELECT '1 .. 3'::seg && '2 .. 9'::seg, '1 .. 3'::seg << '4'::seg, '1 .. 9'::seg @> '2 .. 3'::seg"), "t|t|t");
    assert_eq!(one(&mut session, "SELECT seg_size('1 .. 3'::seg), seg_union('1 .. 2'::seg, '4'::seg), seg_center('1 .. 2'::seg)"), "2|1 .. 4|1.5");
    assert_eq!(state(&mut session, "SELECT 'three'::seg"), "22P02");
    run(&mut session, &["CREATE TABLE runs (at seg)", "INSERT INTO runs VALUES ('5 .. 6'), ('1 .. 2'), ('<1')"]);
    assert_eq!(rows(&mut session, "SELECT at FROM runs ORDER BY at"), ["<1", "1 .. 2", "5 .. 6"]);
}

#[test]
fn dictionaries_cut_integers_and_add_synonyms() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(
        &mut session,
        &[
            "CREATE TEXT SEARCH DICTIONARY short (TEMPLATE = intdict_template, MAXLEN = 4)",
            "CREATE TEXT SEARCH DICTIONARY strict (TEMPLATE = intdict_template, MAXLEN = 4, REJECTLONG = true, ABSVAL = true)",
            "CREATE TEXT SEARCH DICTIONARY birds (TEMPLATE = xsyn_template, RULELIST = 'hen fowl biddy', MATCHSYNONYMS = true)",
        ],
    );
    assert_eq!(one(&mut session, "SELECT ts_lexize('short', '1234567')"), "{1234}");
    assert_eq!(one(&mut session, "SELECT ts_lexize('strict', '1234567'), ts_lexize('strict', '-12')"), "{}|{12}");
    assert_eq!(one(&mut session, "SELECT ts_lexize('birds', 'fowl'), ts_lexize('birds', 'cow')"), "{hen,fowl,biddy}|NULL");
    assert_eq!(one(&mut session, "SELECT ts_lexize('english_stem', 'stars'), ts_lexize('english_stem', 'a')"), "{star}|{}");
    assert_eq!(state(&mut session, "SELECT ts_lexize('nobody', 'stars')"), "42704");
    run(
        &mut session,
        &[
            "CREATE TEXT SEARCH CONFIGURATION farm (COPY = simple)",
            "ALTER TEXT SEARCH CONFIGURATION farm ALTER MAPPING FOR asciiword WITH birds, simple",
        ],
    );
    assert_eq!(one(&mut session, "SELECT to_tsvector('farm', 'my hen')"), "'biddy':2 'fowl':2 'hen':2 'my':1");
    assert_eq!(one(&mut session, "SELECT to_tsvector('farm', 'my hen') @@ to_tsquery('farm', 'biddy & my')"), "t");
}

#[test]
fn ordinary_columns_are_found_through_gin_gist_brin_and_bloom_indexes() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    run(&mut session, &["DROP INDEX hens_name"]);
    for method in ["gin", "gist", "brin", "bloom"] {
        let with = if method == "bloom" { " WITH (length = 80, col1 = 2)" } else { "" };
        run(&mut session, &[&format!("CREATE INDEX hens_{method} ON hens USING {method} (name){with}")]);
        let plan = rows(&mut session, "EXPLAIN SELECT id FROM hens WHERE name = 'bea'").join("\n");
        assert!(plan.contains(&format!("hens_{method}")), "{plan}");
        assert_eq!(rows(&mut session, "SELECT id FROM hens WHERE name = 'bea'"), ["2"]);
        run(&mut session, &[&format!("DROP INDEX hens_{method}")]);
    }
    assert_eq!(one(&mut session, "SELECT amtype FROM pg_am WHERE amname = 'bloom'"), "i");
    assert_eq!(state(&mut session, "CREATE UNIQUE INDEX one ON hens USING bloom (name)"), "0A000");
}

#[test]
fn trigger_functions_number_stamp_and_check_rows() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    run(
        &mut session,
        &[
            "CREATE SEQUENCE numbers START 7",
            "CREATE TABLE notes (id integer, hen integer, writer text, changed timestamptz)",
            "CREATE TRIGGER a BEFORE INSERT ON notes FOR EACH ROW EXECUTE FUNCTION autoinc(id, numbers)",
            "CREATE TRIGGER b BEFORE INSERT OR UPDATE ON notes FOR EACH ROW EXECUTE FUNCTION insert_username(writer)",
            "CREATE TRIGGER c BEFORE UPDATE ON notes FOR EACH ROW EXECUTE FUNCTION moddatetime(changed)",
            "CREATE TRIGGER d AFTER INSERT OR UPDATE ON notes FOR EACH ROW EXECUTE FUNCTION check_primary_key('hen', 'hens', 'id')",
            "CREATE TRIGGER e AFTER DELETE OR UPDATE ON hens FOR EACH ROW EXECUTE FUNCTION check_foreign_key(1, 'cascade', 'id', 'notes', 'hen')",
            "INSERT INTO notes (hen) VALUES (1), (2)",
        ],
    );
    assert_eq!(rows(&mut session, "SELECT id, writer = current_user, changed IS NULL FROM notes ORDER BY id"), ["7|t|t", "8|t|t"]);
    assert_eq!(state(&mut session, "INSERT INTO notes (hen) VALUES (99)"), "27000");
    run(&mut session, &["UPDATE notes SET hen = 3 WHERE id = 8", "DELETE FROM hens WHERE id = 1"]);
    assert_eq!(rows(&mut session, "SELECT id, hen, changed IS NOT NULL FROM notes"), ["8|3|t"]);
    run(&mut session, &["UPDATE hens SET id = 30 WHERE id = 3"]);
    assert_eq!(one(&mut session, "SELECT hen FROM notes"), "30");
}

#[test]
fn trigger_functions_skip_index_and_unlink() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    run(
        &mut session,
        &[
            "CREATE TABLE pages (id integer PRIMARY KEY, body text, words tsvector, picture lo)",
            "CREATE TRIGGER same BEFORE UPDATE ON pages FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger()",
            "CREATE TRIGGER words BEFORE INSERT OR UPDATE ON pages FOR EACH ROW EXECUTE FUNCTION tsvector_update_trigger(words, 'pg_catalog.english', body)",
            "CREATE TRIGGER picture BEFORE UPDATE OR DELETE ON pages FOR EACH ROW EXECUTE FUNCTION lo_manage(picture)",
            "INSERT INTO pages VALUES (1, 'laying hens', NULL, lo_from_bytea(0, 'x'))",
        ],
    );
    assert_eq!(one(&mut session, "SELECT words FROM pages"), "'hen':2 'lay':1");
    assert_eq!(one(&mut session, "SELECT count(*) FROM pg_largeobject_metadata"), "1");
    run(&mut session, &["UPDATE pages SET picture = NULL"]);
    assert_eq!(one(&mut session, "SELECT count(*) FROM pg_largeobject_metadata"), "0");
}

#[test]
fn storage_functions_describe_a_relation() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    assert_eq!(one(&mut session, "SELECT tuple_count FROM pgstattuple('hens')"), "3");
    assert_eq!(rows(&mut session, "SELECT * FROM pgrowlocks('hens')"), Vec::<String>::new());
    assert_eq!(state(&mut session, "SELECT * FROM pgstattuple('nests')"), "42P01");
    assert_eq!(state(&mut session, "SELECT * FROM pgstatindex('hens')"), "42809");
}

#[test]
fn passwordcheck_refuses_weak_passwords_when_it_is_preloaded() {
    crate::memory_store::use_seeded_random_bytes();
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, &["CREATE ROLE ada LOGIN PASSWORD 'ada'", "SET session_preload_libraries = 'passwordcheck'"]);
    for weak in ["short1", "onlyletters", "1234567890", "xxbea12345"] {
        assert_eq!(state(&mut session, &format!("CREATE ROLE bea LOGIN PASSWORD '{weak}'")), "22023", "{weak}");
    }
    run(&mut session, &["CREATE ROLE bea LOGIN PASSWORD 'nine hens 9'", "SET passwordcheck.min_password_length = 20"]);
    assert_eq!(state(&mut session, "ALTER ROLE bea PASSWORD 'nine hens 9'"), "22023");
}

#[test]
fn auto_explain_gives_the_plan_of_a_slow_statement() {
    let store = MemoryStore::default();
    let mut session = farm(&store);
    let sql = "SELECT name FROM hens WHERE id = 2";
    let second = std::time::Duration::from_secs(1);
    assert_eq!(session.logged_plan(sql, second), None);
    run(&mut session, &["SET auto_explain.log_min_duration = 500"]);
    assert!(session.logs_plans());
    assert_eq!(session.logged_plan(sql, std::time::Duration::from_millis(3)), None);
    assert!(session.logged_plan(sql, second).is_some_and(|plan| plan.contains("hens")));
    assert_eq!(session.logged_plan("CREATE TABLE nests (id integer)", second), None);
    run(&mut session, &["SET auto_explain.log_format = 'json'"]);
    assert!(session.logged_plan(sql, second).is_some_and(|plan| plan.trim_start().starts_with('[')));
}
