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
