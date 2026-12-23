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
    run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn state(session: &mut Session<'_>, sql: &str) -> SqlState {
    match run(session, sql) {
        Ok(output) => panic!("{sql} succeeded: {output}"),
        Err(error) => error.state(),
    }
}

fn restored(session: &mut Session<'_>) -> String {
    let dump = |session: &mut Session<'_>| {
        let mut out = Vec::new();
        crate::dump::dump_sql(session, Dialect::PostgreSql, &mut out).unwrap_or_else(|error| panic!("{error}"));
        String::from_utf8(out).unwrap_or_else(|error| panic!("{error}"))
    };
    let script = dump(session);
    let store = MemoryStore::default();
    let mut target = Session::new(&store);
    let outcome = restore_dump(&mut target, &mut script.as_bytes(), RestoreOptions::default(), &mut |_| {});
    assert!(outcome.error.is_none(), "{:?}\n{script}", outcome.error);
    assert!(outcome.skipped.is_empty(), "{:?}\n{script}", outcome.skipped);
    assert_eq!(dump(&mut target), script);
    script
}

fn with_slug(session: &mut Session<'_>) {
    answer(
        session,
        "CREATE SCHEMA tools;
         CREATE FUNCTION tools.slug(name text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT replace(lower(name), '' '', ''-'')';
         CREATE FUNCTION tools.today_of(name text) RETURNS text LANGUAGE sql STABLE AS 'SELECT name'",
    );
}

#[test]
fn an_index_keeps_what_a_users_function_answers() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_slug(&mut session);
    answer(
        &mut session,
        "CREATE TABLE pages (title text);
         INSERT INTO pages VALUES ('Hello World');
         SET search_path = public, tools;
         CREATE UNIQUE INDEX pages_slug ON pages (slug(title));
         CREATE INDEX pages_short ON pages (title) WHERE length(slug(title)) < 5;
         RESET search_path",
    );
    assert_eq!(state(&mut session, "INSERT INTO pages VALUES ('HELLO world')"), SqlState::UNIQUE_VIOLATION);
    answer(&mut session, "INSERT INTO pages VALUES ('Other')");
    assert_eq!(
        answer(&mut session, "SELECT title FROM pages WHERE tools.slug(title) = 'hello-world'"),
        "title\nHello World\nSELECT 1"
    );
    assert_eq!(
        answer(
            &mut session,
            "INSERT INTO pages VALUES ('hello world') ON CONFLICT (tools.slug(title)) DO UPDATE SET title = excluded.title RETURNING title"
        ),
        "title\nhello world\nINSERT 0 1"
    );
    assert_eq!(state(&mut session, "CREATE INDEX ON pages (tools.today_of(title))"), SqlState::INVALID_OBJECT_DEFINITION);
    let script = restored(&mut session);
    assert!(script.contains("tools.slug(title)"), "{script}");
}

#[test]
fn a_function_an_expression_calls_is_dropped_only_with_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    with_slug(&mut session);
    answer(
        &mut session,
        "CREATE TABLE pages (title text, address text GENERATED ALWAYS AS (tools.slug(title)) STORED,
           CONSTRAINT short CHECK (length(tools.slug(title)) < 20));
         CREATE INDEX pages_slug ON pages (tools.slug(title));
         INSERT INTO pages (title) VALUES ('A Page')",
    );
    assert_eq!(answer(&mut session, "SELECT address FROM pages"), "address\na-page\nSELECT 1");
    assert_eq!(
        state(&mut session, "INSERT INTO pages (title) VALUES ('a title that is far too long')"),
        SqlState::CHECK_VIOLATION
    );
    assert_eq!(state(&mut session, "DROP FUNCTION tools.slug(text)"), SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    answer(&mut session, "DROP FUNCTION tools.slug(text) CASCADE");
    assert_eq!(answer(&mut session, "SELECT * FROM pages"), "title\nA Page\nSELECT 1");
    assert_eq!(
        answer(&mut session, "SELECT count(*) AS n FROM pg_index WHERE indrelid = 'pages'::regclass"),
        "n\n0\nSELECT 1"
    );
    answer(&mut session, "INSERT INTO pages VALUES ('a title that is far too long')");
}

#[test]
fn an_index_expression_may_name_its_collation_inside_the_parentheses() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(
        &mut session,
        "CREATE TABLE people (name text);
         CREATE INDEX people_name ON people ((lower(name) COLLATE \"sv-SE-x-icu\"))",
    );
    let shown = answer(&mut session, "SELECT pg_get_indexdef('people_name'::regclass) AS def");
    assert!(shown.contains("lower(name) COLLATE \"sv-SE-x-icu\""), "{shown}");
    restored(&mut session);
}
