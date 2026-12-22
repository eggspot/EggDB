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

#[test]
fn contrib_extensions_install_and_their_functions_answer_as_in_postgresql() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for extension in ["pgcrypto", "\"uuid-ossp\"", "unaccent", "fuzzystrmatch", "pg_trgm", "tsm_system_rows", "tsm_system_time"] {
        answer(&mut session, &format!("CREATE EXTENSION IF NOT EXISTS {extension}"));
    }
    assert_eq!(
        answer(&mut session, "SELECT encode(digest('abc', 'sha256'), 'hex') AS d"),
        "d\nba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT crypt('password', '$1$saltstri') AS c"),
        "c\n$1$saltstri$YMyguxXMBpd2TEZ.vS/3q1\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT crypt('pw', s) = crypt('pw', crypt('pw', s)) AS same FROM (SELECT gen_salt('bf', 4) AS s) AS salts"),
        "same\nt\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT pgp_sym_decrypt(pgp_sym_encrypt('secret', 'key'), 'key') AS p"),
        "p\nsecret\nSELECT 1"
    );
    assert!(run(&mut session, "SELECT pgp_sym_decrypt(pgp_sym_encrypt('secret', 'key'), 'other')").is_err());
    assert_eq!(
        answer(&mut session, "SELECT uuid_generate_v5(uuid_ns_dns(), 'www.example.com') AS u"),
        "u\n2ed6657d-e927-568b-95e1-2665a8aea6a2\nSELECT 1"
    );
    assert_eq!(answer(&mut session, "SELECT substr(uuid_generate_v1()::text, 15, 1) AS v"), "v\n1\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT unaccent('Hôtel Đà Lạt') AS t"), "t\nHotel Da Lat\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT unaccent('unaccent', 'Straße') AS t"), "t\nStrasse\nSELECT 1");
    assert_eq!(
        answer(&mut session, "SELECT dmetaphone('Smith') AS p, dmetaphone_alt('Smith') AS a"),
        "p|a\nSM0|XMT\nSELECT 1"
    );
}

#[test]
fn system_rows_and_system_time_sample_a_table() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE numbers (n integer)");
    answer(&mut session, "INSERT INTO numbers SELECT generate_series(1, 100)");
    assert_eq!(answer(&mut session, "SELECT count(*) AS c FROM numbers TABLESAMPLE system_rows(5)"), "c\n5\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT count(*) AS c FROM numbers TABLESAMPLE system_rows(500)"), "c\n100\nSELECT 1");
    assert_eq!(
        answer(&mut session, "SELECT count(*) AS c FROM numbers TABLESAMPLE system_time(100000)"),
        "c\n100\nSELECT 1"
    );
    let refused = run(&mut session, "SELECT * FROM numbers TABLESAMPLE system_time(10) REPEATABLE (1)").unwrap_err();
    assert_eq!(refused.state().code(), "0A000");
    let negative = run(&mut session, "SELECT * FROM numbers TABLESAMPLE system_rows(-1)").unwrap_err();
    assert_eq!(negative.state().code(), "2202H");
}

#[test]
fn ltree_intarray_isn_cube_and_trigram_operators_answer_as_in_postgresql() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    for extension in ["ltree", "intarray", "isn", "cube", "earthdistance"] {
        answer(&mut session, &format!("CREATE EXTENSION IF NOT EXISTS {extension}"));
    }
    answer(&mut session, "CREATE TABLE tree (path ltree)");
    answer(
        &mut session,
        "INSERT INTO tree VALUES ('Top'), ('Top.Science'), ('Top.Science.Astronomy'), ('Top.Hobbies.Amateurs_Astronomy')",
    );
    assert_eq!(
        answer(&mut session, "SELECT path FROM tree WHERE path <@ 'Top.Science' ORDER BY path"),
        "path\nTop.Science\nTop.Science.Astronomy\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT path FROM tree WHERE path ~ '*.Astronomy' ORDER BY path"),
        "path\nTop.Science.Astronomy\nSELECT 1"
    );
    assert_eq!(
        answer(&mut session, "SELECT path FROM tree WHERE path @ 'Astro*% & !pictures@' ORDER BY path"),
        "path\nTop.Hobbies.Amateurs_Astronomy\nTop.Science.Astronomy\nSELECT 2"
    );
    assert_eq!(answer(&mut session, "SELECT subpath('Top.Child1.Child2', 1) AS p"), "p\nChild1.Child2\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT nlevel('Top.Child1.Child2') AS n"), "n\n3\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT 'a.b'::ltree || 'c' AS p"), "p\na.b.c\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lca('1.2.3', '1.2.3.4.5.6') AS p"), "p\n1.2\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT icount('{1,2,3}'::int[]) AS n"), "n\n3\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT '{1,2,3}'::int[] - 2 AS a"), "a\n{1,3}\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT '{3,1}'::int[] | '{2,1}'::int[] AS a"), "a\n{1,2,3}\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT '{1,2,3}'::int[] @@ '1&(2|4)' AS m"), "m\nt\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT sort_desc('{1,3,2}'::int[]) AS s"), "s\n{3,2,1}\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT '9780393040029'::isbn AS i"), "i\n0-393-04002-X\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT '0-393-04002-X'::isbn13 AS i"), "i\n978-0-393-04002-9\nSELECT 1");
    assert!(run(&mut session, "SELECT '0-393-04002-1'::isbn").is_err());
    assert_eq!(
        answer(&mut session, "SELECT cube_union('(0,0)'::cube, '(1,1)'::cube) AS c"),
        "c\n(0, 0),(1, 1)\nSELECT 1"
    );
    assert_eq!(answer(&mut session, "SELECT '(0,0),(2,2)'::cube @> '(1,1)'::cube AS c"), "c\nt\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT '(1,2),(3,4)'::cube -> 3 AS c"), "c\n3\nSELECT 1");
    assert_eq!(
        answer(&mut session, "SELECT earth_distance(ll_to_earth(0, 0), ll_to_earth(0, 1)) BETWEEN 111000 AND 111700 AS d"),
        "d\nt\nSELECT 1"
    );
    assert_eq!(answer(&mut session, "SELECT 'word' % 'words' AS s"), "s\nt\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT 'word' <-> 'word' AS d"), "d\n0\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT 'word' <% 'two words' AS w"), "w\nt\nSELECT 1");
}

#[test]
fn arrays_of_contrib_types_keep_their_element_type() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "CREATE TABLE routes (id int, paths ltree[])");
    answer(&mut session, "INSERT INTO routes VALUES (1, '{a.b,c}'), (2, ARRAY['x.y'::ltree])");
    assert_eq!(
        answer(&mut session, "SELECT paths, pg_typeof(paths) AS t FROM routes ORDER BY id"),
        "paths|t\n{a.b,c}|ltree[]\n{x.y}|ltree[]\nSELECT 2"
    );
    assert_eq!(
        answer(&mut session, "SELECT nlevel(paths[1]) AS n FROM routes WHERE id = 1"),
        "n\n2\nSELECT 1"
    );
    assert!(run(&mut session, "SELECT '{a..b}'::ltree[]").is_err());
}
