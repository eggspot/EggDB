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
fn large_objects_are_written_read_through_descriptors_listed_and_unlinked() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    answer(&mut session, "BEGIN");
    assert_eq!(answer(&mut session, "SELECT lo_from_bytea(0, '\\x68656c6c6f') AS o"), "o\n16384\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT encode(lo_get(16384), 'escape') AS t"), "t\nhello\nSELECT 1");
    answer(&mut session, "SELECT lo_put(16384, 5, '\\x21')");
    assert_eq!(answer(&mut session, "SELECT encode(lo_get(16384), 'escape') AS t"), "t\nhello!\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT encode(lo_get(16384, 1, 3), 'escape') AS t"), "t\nell\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_open(16384, 393216) AS fd"), "fd\n0\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT encode(loread(0, 3), 'escape') AS t"), "t\nhel\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_tell(0) AS p"), "p\n3\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lowrite(0, '\\x4c4c') AS n"), "n\n2\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_lseek(0, 0, 2) AS p"), "p\n6\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_truncate(0, 4) AS r"), "r\n0\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_close(0) AS c"), "c\n0\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT encode(lo_get(16384), 'escape') AS t"), "t\nhelL\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_create(0) AS o"), "o\n16385\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM pg_largeobject_metadata"), "n\n2\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT count(*) AS n FROM pg_largeobject WHERE loid = 16384"), "n\n1\nSELECT 1");
    assert_eq!(answer(&mut session, "SELECT lo_unlink(16384) AS u"), "u\n1\nSELECT 1");
    let gone = run(&mut session, "SELECT lo_get(16384)").unwrap_err();
    assert_eq!(gone.state().code(), "42704");
    let refused = run(&mut session, "SELECT lo_import('/etc/passwd')").unwrap_err();
    assert_eq!(refused.state().code(), "42501");
}
