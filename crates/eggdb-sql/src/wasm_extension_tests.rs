use crate::memory_store::MemoryStore;
use crate::server_view_tests::{one, rows, run, state};
use crate::{ProtocolConnection, ProtocolHost, Session};
use std::cell::RefCell;

const I32: u8 = 0x7f;
const I64: u8 = 0x7e;
const RESULT_AT: [u8; 3] = [0xc0, 0xb8, 0x02];

const SCRIPT: &str = "CREATE TYPE word;
CREATE FUNCTION word_in(cstring) RETURNS word LANGUAGE wasm IMMUTABLE STRICT AS 'MODULE_PATHNAME', 'text';
CREATE FUNCTION word_out(word) RETURNS cstring LANGUAGE wasm IMMUTABLE STRICT AS 'MODULE_PATHNAME', 'text';
CREATE TYPE word (INPUT = word_in, OUTPUT = word_out, CATEGORY = 'S', DEFAULT = 'none');
CREATE FUNCTION same_start(word, word) RETURNS boolean LANGUAGE wasm IMMUTABLE STRICT AS 'MODULE_PATHNAME', 'same_start';
CREATE OPERATOR @@@ (FUNCTION = same_start, LEFTARG = word, RIGHTARG = word);
CREATE FUNCTION first_letters(word) RETURNS SETOF bytea LANGUAGE wasm IMMUTABLE STRICT AS 'MODULE_PATHNAME', 'parts';
CREATE FUNCTION asked_letters(word, integer) RETURNS SETOF bytea LANGUAGE wasm IMMUTABLE STRICT AS 'MODULE_PATHNAME', 'wanted';
CREATE ACCESS METHOD letters TYPE INDEX HANDLER ginhandler;
CREATE OPERATOR CLASS letter_ops DEFAULT FOR TYPE word USING letters AS OPERATOR 1 @@@, FUNCTION 2 first_letters, FUNCTION 3 asked_letters;
";

fn leb(mut value: usize, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn sized(bytes: &[u8], out: &mut Vec<u8>) {
    leb(bytes.len(), out);
    out.extend_from_slice(bytes);
}

fn section(id: u8, items: &[Vec<u8>], out: &mut Vec<u8>) {
    let mut body = Vec::new();
    leb(items.len(), &mut body);
    body.extend(items.iter().flatten());
    out.push(id);
    sized(&body, out);
}

fn signature(params: &[u8], results: &[u8]) -> Vec<u8> {
    let mut out = vec![0x60];
    sized(params, &mut out);
    sized(results, &mut out);
    out
}

/// A module whose functions take words apart by their first letter, and that speaks a protocol of
/// three messages: `s` signs in a user of three letters, `q` runs a statement, `x` ends.
fn module(manifest: &str) -> String {
    let import = |name: &str, type_index: u8| {
        let mut out = Vec::new();
        sized(b"eggdb", &mut out);
        sized(name.as_bytes(), &mut out);
        out.extend_from_slice(&[0, type_index]);
        out
    };
    let export = |name: &str, index: u8| {
        let mut out = Vec::new();
        sized(name.as_bytes(), &mut out);
        out.extend_from_slice(&[0, index]);
        out
    };
    let body = |locals: &[u8], code: &[u8]| {
        let mut out = Vec::new();
        sized(&[locals, code].concat(), &mut out);
        out
    };
    let receive = [
        &[0x20, 0, 0x2d, 0, 0, 0x41, 0xf3, 0, 0x46, 0x04, 0x40][..],
        &[
            0x20, 0, 0x41, 1, 0x6a, 0x41, 3, 0x20, 0, 0x41, 4, 0x6a, 0x20, 1, 0x41, 4, 0x6b, 0x10,
            1, 0x1a, 0x0b,
        ],
        &[0x20, 0, 0x2d, 0, 0, 0x41, 0xf1, 0, 0x46, 0x04, 0x40],
        &[
            0x20, 0, 0x41, 1, 0x6a, 0x20, 1, 0x41, 1, 0x6b, 0x10, 2, 0xa7, 0x21, 2, 0x41,
        ],
        &RESULT_AT,
        &[0x10, 3, 0x41],
        &RESULT_AT,
        &[0x20, 2, 0x10, 0, 0x0b],
        &[0x20, 0, 0x2d, 0, 0, 0x41, 0xf8, 0, 0x46, 0x0b],
    ]
    .concat();
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    section(
        1,
        &[
            signature(&[I32], &[I32]),
            signature(&[I32; 2], &[I32; 2]),
            signature(&[I32; 4], &[I32]),
            signature(&[I32; 3], &[I32; 3]),
            signature(&[I32; 4], &[I32; 3]),
            signature(&[I32; 2], &[]),
            signature(&[I32; 2], &[I64]),
            signature(&[I32], &[]),
            signature(&[I32; 2], &[I32]),
        ],
        &mut out,
    );
    section(
        2,
        &[
            import("send", 5),
            import("sign_in", 2),
            import("query", 6),
            import("result", 7),
        ],
        &mut out,
    );
    section(
        3,
        &[vec![0], vec![1], vec![2], vec![3], vec![4], vec![8]],
        &mut out,
    );
    section(5, &[vec![0, 2]], &mut out);
    section(6, &[vec![I32, 1, 0x41, 0x80, 0x08, 0x0b]], &mut out);
    section(
        7,
        &[
            export("eggdb_alloc", 4),
            export("text", 5),
            export("same_start", 6),
            export("parts", 7),
            export("wanted", 8),
            export("eggdb_receive", 9),
        ],
        &mut out,
    );
    section(
        10,
        &[
            body(&[0], &[0x23, 0, 0x23, 0, 0x20, 0, 0x6a, 0x24, 0, 0x0b]),
            body(
                &[0],
                &[0x20, 1, 0x45, 0x04, 0x40, 0, 0x0b, 0x20, 0, 0x20, 1, 0x0b],
            ),
            body(
                &[0],
                &[0x20, 0, 0x2d, 0, 0, 0x20, 2, 0x2d, 0, 0, 0x46, 0x0b],
            ),
            body(&[0], &[0x20, 2, 0x45, 0x20, 0, 0x41, 1, 0x0b]),
            body(&[0], &[0x20, 3, 0x45, 0x20, 0, 0x41, 1, 0x0b]),
            body(&[1, 1, I32], &receive),
        ],
        &mut out,
    );
    let mut custom = Vec::new();
    sized(b"eggdb.extension", &mut custom);
    custom.extend_from_slice(manifest.as_bytes());
    out.push(0);
    sized(&custom, &mut out);
    crate::bytea::format_hex(&out)
}

fn words(version: &str) -> String {
    module(&format!(
        "name = words\nversion = {version}\ncomment = words by their first letter\n---\n{SCRIPT}--- update 1.0\nCREATE FUNCTION sames(word, word) RETURNS boolean LANGUAGE wasm AS 'MODULE_PATHNAME', 'same_start';\n"
    ))
}

fn installed(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    run(
        &mut session,
        &[
            &format!("CREATE EXTENSION words FROM MODULE '{}'", words("1.0")),
            "SET search_path = public, words",
            "CREATE TABLE plants (id integer PRIMARY KEY, name word)",
            "INSERT INTO plants VALUES (1, 'apple'), (2, 'birch'), (3, 'ash'), (4, NULL)",
        ],
    );
    session
}

#[test]
fn an_extensions_type_functions_and_operators_come_from_its_module() {
    let store = MemoryStore::default();
    let mut session = installed(&store);
    assert_eq!(
        rows(
            &mut session,
            "SELECT id, name, pg_typeof(name) FROM plants ORDER BY id"
        ),
        ["1|apple|word", "2|birch|word", "3|ash|word", "4|NULL|word"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT id FROM plants WHERE name @@@ 'acorn' ORDER BY id"
        ),
        ["1", "3"]
    );
    assert_eq!(
        rows(
            &mut session,
            "SELECT name FROM plants WHERE name IS NOT NULL ORDER BY name"
        ),
        ["apple", "ash", "birch"]
    );
    assert_eq!(
        state(&mut session, "INSERT INTO plants VALUES (5, '')"),
        "22P02"
    );
    run(
        &mut session,
        &[
            "CREATE TABLE beds (id integer, first word)",
            "INSERT INTO beds (id) VALUES (1)",
        ],
    );
    assert_eq!(one(&mut session, "SELECT first FROM beds"), "none");
    assert_eq!(
        one(
            &mut session,
            "SELECT typtype || typcategory || typisdefined FROM pg_type WHERE typname = 'word'"
        ),
        "bStrue"
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT extname || ' ' || extversion FROM pg_extension WHERE extname = 'words'"
        ),
        "words 1.0"
    );
    assert_eq!(
        state(&mut session, "CREATE TYPE half; SELECT 'x'::half"),
        "42704"
    );
}

#[test]
fn an_index_method_of_an_extension_answers_its_operator() {
    let store = MemoryStore::default();
    let mut session = installed(&store);
    run(
        &mut session,
        &["CREATE INDEX plants_letters ON plants USING letters (name)"],
    );
    let query = "SELECT id FROM plants WHERE name @@@ 'acorn' ORDER BY id";
    let plan = rows(&mut session, &format!("EXPLAIN {query}")).join("\n");
    assert!(plan.contains("plants_letters"), "{plan}");
    assert_eq!(rows(&mut session, query), ["1", "3"]);
    run(
        &mut session,
        &[
            "UPDATE plants SET name = 'willow' WHERE id = 1",
            "INSERT INTO plants VALUES (6, 'aspen')",
            "DELETE FROM plants WHERE id = 3",
        ],
    );
    assert_eq!(rows(&mut session, query), ["6"]);
    assert_eq!(
        rows(&mut session, "SELECT id FROM plants WHERE name @@@ 'wren'"),
        ["1"]
    );
}

#[test]
fn an_extension_is_updated_and_dropped_without_taking_the_users_columns_along() {
    let store = MemoryStore::default();
    let mut session = installed(&store);
    let newer = words("1.1");
    run(
        &mut session,
        &[&format!(
            "ALTER EXTENSION words UPDATE FROM MODULE '{newer}'"
        )],
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT extversion FROM pg_extension WHERE extname = 'words'"
        ),
        "1.1"
    );
    assert_eq!(one(&mut session, "SELECT sames('ab', 'ac')"), "t");
    assert_eq!(
        state(
            &mut session,
            &format!(
                "ALTER EXTENSION words UPDATE FROM MODULE '{}'",
                words("3.0")
            )
        ),
        "22023"
    );
    assert_eq!(state(&mut session, "DROP EXTENSION words"), "2BP01");
    assert_eq!(one(&mut session, "SELECT count(name) FROM plants"), "3");
    run(&mut session, &["DROP TABLE plants", "DROP EXTENSION words"]);
    assert_eq!(
        one(
            &mut session,
            "SELECT count(*) FROM pg_type WHERE typname = 'word'"
        ),
        "0"
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT count(*) FROM pg_namespace WHERE nspname = 'words'"
        ),
        "0"
    );
    assert_eq!(state(&mut session, "DROP EXTENSION words"), "42704");
}

#[test]
fn only_a_superuser_installs_a_module_and_only_one_with_a_manifest() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let echo = "\\x0061736d01000000";
    assert_eq!(
        state(
            &mut session,
            &format!("CREATE EXTENSION plain FROM MODULE '{echo}'")
        ),
        "42P17"
    );
    assert_eq!(
        state(
            &mut session,
            &format!("CREATE EXTENSION other FROM MODULE '{}'", words("1.0"))
        ),
        "22023"
    );
    run(&mut session, &["CREATE USER ada LOGIN"]);
    let mut ada = Session::new(&store);
    ada.identify_role("ada", "eggdb").unwrap();
    assert_eq!(
        state(
            &mut ada,
            &format!("CREATE EXTENSION words FROM MODULE '{}'", words("1.0"))
        ),
        "42501"
    );
}

#[test]
fn a_dump_restores_an_extension_with_the_tables_that_use_it() {
    let store = MemoryStore::default();
    let mut session = installed(&store);
    run(
        &mut session,
        &["CREATE INDEX plants_letters ON plants USING letters (name)"],
    );
    let mut script = Vec::new();
    crate::dump::dump_sql(&mut session, crate::Dialect::PostgreSql, &mut script).unwrap();
    let restored = MemoryStore::default();
    let mut target = Session::new(&restored);
    let outcome = crate::restore::restore_dump(
        &mut target,
        &mut script.as_slice(),
        crate::restore::RestoreOptions::default(),
        &mut |_| {},
    );
    assert!(
        outcome.error.is_none(),
        "{:?}\n{}",
        outcome.error,
        String::from_utf8_lossy(&script)
    );
    run(&mut target, &["SET search_path = public, words"]);
    assert_eq!(
        rows(
            &mut target,
            "SELECT id FROM plants WHERE name @@@ 'acorn' ORDER BY id"
        ),
        ["1", "3"]
    );
    assert_eq!(state(&mut target, "DROP EXTENSION words"), "2BP01");
}

#[test]
fn an_extensions_protocol_signs_in_and_runs_statements() {
    let store = MemoryStore::default();
    let mut session = installed(&store);
    let protocol = session.extension_protocol("words", "eggdb").unwrap();
    assert_eq!(
        session
            .extension_protocol("citext", "eggdb")
            .unwrap_err()
            .state()
            .code(),
        "42704"
    );
    let session = RefCell::new(Session::new(&store));
    let sent = RefCell::new(Vec::new());
    let host = ProtocolHost {
        send: Box::new(|bytes| {
            sent.borrow_mut()
                .push(String::from_utf8_lossy(bytes).into_owned());
            true
        }),
        knows: Box::new(|user, password| (user, password) == ("ada", "hen")),
        is_owner: Box::new(|user| user == "ada"),
    };
    let mut connection = ProtocolConnection::open(&protocol, &session, host).unwrap();
    assert!(connection.receive(b"qSELECT 1").unwrap());
    assert!(connection.receive(b"sadacow").unwrap());
    assert!(connection.receive(b"qSELECT 1").unwrap());
    assert!(connection.receive(b"sadahen").unwrap());
    assert!(
        connection
            .receive(b"qSELECT id, NULL AS nothing FROM plants WHERE id < 3")
            .unwrap()
    );
    assert!(connection.receive(b"qSELECT 1/0").unwrap());
    assert!(!connection.receive(b"x").unwrap());
    let sent = sent.borrow();
    assert!(
        sent[0].contains("28000") && sent[1].contains("28000"),
        "{sent:?}"
    );
    assert_eq!(
        sent[2],
        "{\"columns\":[\"id\",\"nothing\"],\"rows\":[[\"1\",null],[\"2\",null]],\"tag\":\"SELECT 2\"}"
    );
    assert!(sent[3].contains("22012"), "{sent:?}");
}
