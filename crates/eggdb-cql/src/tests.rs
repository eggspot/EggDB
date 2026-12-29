use crate::cql::{Assignment, Statement, Term, parse};
use crate::frame::{
    AUTH_RESPONSE, AUTH_SUCCESS, AUTHENTICATE, Body, ERROR, EXECUTE, Out, PREPARE, QUERY, RESULT,
    STARTUP,
};
use crate::server::{ServerConfig, serve_stream};
use crate::translate::{Catalog, Outcome, TableInfo, translate};
use crate::types::{CqlType, encode_value, parameter_text, varint_round_trip};
use eggdb_sql::{
    EntryVisitor, KeyValueRead, KeyValueStore, KeyValueWrite, ScanDirection, Session, SqlResult,
    Value,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

type Map = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Default)]
struct MemoryStore {
    committed: Mutex<Arc<Map>>,
}

struct Snapshot(Arc<Map>);

struct Writer<'s> {
    store: &'s MemoryStore,
    map: Map,
}

fn scan(
    map: &Map,
    start: &[u8],
    end: &[u8],
    direction: ScanDirection,
    visit: &mut EntryVisitor<'_>,
) -> SqlResult<()> {
    if start >= end {
        return Ok(());
    }
    let range = map.range(start.to_vec()..end.to_vec());
    let entries: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match direction {
        ScanDirection::Forward => Box::new(range),
        ScanDirection::Backward => Box::new(range.rev()),
    };
    for (key, value) in entries {
        if !visit(key, value)? {
            break;
        }
    }
    Ok(())
}

impl KeyValueRead for Snapshot {
    fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        Ok(self.0.get(key).cloned())
    }

    fn scan(
        &self,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        scan(&self.0, start, end, direction, visit)
    }
}

impl KeyValueRead for Writer<'_> {
    fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        Ok(self.map.get(key).cloned())
    }

    fn scan(
        &self,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        scan(&self.map, start, end, direction, visit)
    }
}

impl KeyValueWrite for Writer<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> SqlResult<()> {
        self.map.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> SqlResult<bool> {
        Ok(self.map.remove(key).is_some())
    }

    fn commit(self) -> SqlResult<()> {
        *self.store.committed.lock().unwrap() = Arc::new(self.map);
        Ok(())
    }

    fn rollback(self) -> SqlResult<()> {
        Ok(())
    }
}

impl KeyValueStore for MemoryStore {
    type Read<'s> = Snapshot;
    type Write<'s> = Writer<'s>;

    fn begin_read(&self) -> SqlResult<Snapshot> {
        Ok(Snapshot(Arc::clone(&self.committed.lock().unwrap())))
    }

    fn begin_write(&self) -> SqlResult<Writer<'_>> {
        let map = self.committed.lock().unwrap().as_ref().clone();
        Ok(Writer { store: self, map })
    }
}

struct FixedCatalog;

impl Catalog for FixedCatalog {
    fn table(&mut self, keyspace: &str, table: &str) -> Result<TableInfo, String> {
        Ok(TableInfo {
            keyspace: keyspace.to_owned(),
            table: table.to_owned(),
            columns: vec![
                ("k".to_owned(), CqlType::Varchar),
                ("c".to_owned(), CqlType::Int),
                ("v".to_owned(), CqlType::Counter),
            ],
            partition: vec!["k".to_owned()],
            clustering: vec!["c".to_owned()],
            descending: vec!["c".to_owned()],
        })
    }
}

fn sql(cql: &str, values: &[Option<&str>]) -> String {
    let (statement, markers) = parse(cql).unwrap();
    let translation = translate(&statement, markers, Some("ks"), &mut FixedCatalog).unwrap();
    translation.render(
        &values
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect::<Vec<_>>(),
    )
}

#[test]
fn statements_parse_into_their_parts() {
    let (statement, markers) =
        parse("UPDATE ks.t USING TTL 0 SET v = v + ?, \"Name\" = 'it''s' WHERE k = ? AND c = 3;")
            .unwrap();
    assert_eq!(markers, 2);
    let Statement::Update {
        assignments,
        relations,
        ..
    } = statement
    else {
        panic!("{statement:?}")
    };
    assert_eq!(
        assignments[0],
        ("v".to_owned(), Assignment::Add(Term::Marker(0)))
    );
    assert_eq!(
        assignments[1],
        (
            "Name".to_owned(),
            Assignment::Set(Term::Text("it's".to_owned()))
        )
    );
    assert_eq!(relations[0].terms, [Term::Marker(1)]);
    let (create, _) = parse("CREATE TABLE IF NOT EXISTS t (a int, b text, c uuid, PRIMARY KEY ((a, b), c)) WITH CLUSTERING ORDER BY (c DESC) AND comment = 'x' AND compaction = {'class': 'X'}").unwrap();
    let Statement::CreateTable {
        partition,
        clustering,
        descending,
        ..
    } = create
    else {
        panic!()
    };
    assert_eq!(
        (partition.len(), clustering, descending),
        (2, vec!["c".to_owned()], vec!["c".to_owned()])
    );
    assert!(matches!(
        parse("SELECT * FROM t WHERE id = 123e4567-e89b-12d3-a456-426614174000")
            .unwrap()
            .0,
        Statement::Select { .. }
    ));
    assert!(
        matches!(parse("BEGIN BATCH INSERT INTO t (a) VALUES (1); DELETE FROM t WHERE a = 2; APPLY BATCH").unwrap().0, Statement::Batch(children) if children.len() == 2)
    );
    for refused in [
        "INSERT INTO t (a) VALUES (1) USING TTL 60",
        "CREATE TABLE t (a list<int> PRIMARY KEY)",
        "UPDATE t SET a = 1 WHERE b = 2 IF EXISTS",
        "SELECT * FROM t WHERE a = 'unclosed",
        "GRANT ALL ON t TO x",
        "SELECT * FROM t extra",
    ] {
        assert!(parse(refused).is_err(), "{refused}");
    }
}

#[test]
fn statements_translate_into_upserts_and_ordered_selects() {
    assert_eq!(
        sql("INSERT INTO t (k, c) VALUES ('a', ?)", &[Some("1")]),
        "INSERT INTO \"ks\".\"t\" (\"k\", \"c\") VALUES ('a'::text, '1'::integer) ON CONFLICT (\"k\", \"c\") DO NOTHING"
    );
    assert_eq!(
        sql("UPDATE t SET v = v + 2 WHERE k = 'a' AND c = 1", &[]),
        "INSERT INTO \"ks\".\"t\" (\"k\", \"c\", \"v\") VALUES ('a'::text, 1::integer, 2::bigint) ON CONFLICT (\"k\", \"c\") DO UPDATE SET \"v\" = COALESCE(\"t\".\"v\", 0) + EXCLUDED.\"v\""
    );
    assert_eq!(
        sql("SELECT k, v FROM t WHERE k = ? LIMIT 5", &[Some("o'k")]),
        "SELECT \"k\", \"v\" FROM \"ks\".\"t\" WHERE \"k\" = 'o''k'::text ORDER BY \"k\", \"c\" DESC LIMIT 5::integer"
    );
    assert_eq!(
        sql("DELETE v FROM t WHERE k IN ('a', 'b')", &[]),
        "UPDATE \"ks\".\"t\" SET \"v\" = NULL WHERE \"k\" IN ('a'::text, 'b'::text)"
    );
    let (statement, markers) = parse("UPDATE t SET v = 1 WHERE k = 'a'").unwrap();
    assert!(
        translate(&statement, markers, Some("ks"), &mut FixedCatalog)
            .unwrap_err()
            .contains("missing: c")
    );
    let (statement, markers) = parse("SELECT * FROM t").unwrap();
    assert!(
        translate(&statement, markers, None, &mut FixedCatalog)
            .unwrap_err()
            .contains("No keyspace")
    );
}

#[test]
fn values_convert_between_cql_bytes_and_sql() {
    for number in [
        "0",
        "127",
        "128",
        "-128",
        "-129",
        "255",
        "-1",
        "123456789012345678901234567890",
        "-98765432109876543210",
    ] {
        assert_eq!(varint_round_trip(number), number);
    }
    assert_eq!(
        parameter_text(Some(&0i64.to_be_bytes()), CqlType::Timestamp)
            .unwrap()
            .unwrap(),
        "1970-01-01 00:00:00.000+00"
    );
    assert_eq!(
        parameter_text(Some(&951_782_400_123i64.to_be_bytes()), CqlType::Timestamp)
            .unwrap()
            .unwrap(),
        "2000-02-29 00:00:00.123+00"
    );
    assert_eq!(
        parameter_text(Some(&(1u32 << 31).to_be_bytes()), CqlType::Date)
            .unwrap()
            .unwrap(),
        "1970-01-01"
    );
    assert_eq!(
        parameter_text(Some(&[0, 0, 0, 2, 0x30, 0x39]), CqlType::Decimal)
            .unwrap()
            .unwrap(),
        "123.45"
    );
    assert_eq!(
        parameter_text(Some(&[0, 0, 0, 3, 0xff]), CqlType::Decimal)
            .unwrap()
            .unwrap(),
        "-0.001"
    );
    assert_eq!(
        parameter_text(Some(&[127, 0, 0, 1]), CqlType::Inet)
            .unwrap()
            .unwrap(),
        "127.0.0.1"
    );
    assert!(parameter_text(Some(&[1, 2]), CqlType::Int).is_err());
    assert_eq!(
        encode_value(&Value::TimestampTz(0), CqlType::Timestamp)
            .unwrap()
            .unwrap(),
        946_684_800_000i64.to_be_bytes()
    );
    assert_eq!(
        encode_value(&Value::Date(0), CqlType::Date)
            .unwrap()
            .unwrap(),
        ((1u32 << 31) + 10_957).to_be_bytes()
    );
    assert_eq!(
        encode_value(&Value::Text("127.0.0.1".to_owned()), CqlType::Inet)
            .unwrap()
            .unwrap(),
        [127, 0, 0, 1]
    );
    assert_eq!(encode_value(&Value::Null, CqlType::Int).unwrap(), None);
}

fn frame(stream: i16, opcode: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![4, 0];
    out.extend_from_slice(&stream.to_be_bytes());
    out.push(opcode);
    out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn query(stream: i16, text: &str) -> Vec<u8> {
    let mut body = Out::default();
    body.int(i32::try_from(text.len()).unwrap());
    body.bytes.extend_from_slice(text.as_bytes());
    body.short(1);
    body.bytes.push(0);
    frame(stream, QUERY, &body.bytes)
}

fn login(password: &str) -> Vec<u8> {
    let mut startup = Out::default();
    startup.short(1).string("CQL_VERSION").string("3.0.0");
    let mut token = b"\0cassandra\0".to_vec();
    token.extend_from_slice(password.as_bytes());
    let mut auth = Out::default();
    auth.bytes(Some(&token));
    [
        frame(1, STARTUP, &startup.bytes),
        frame(2, AUTH_RESPONSE, &auth.bytes),
    ]
    .concat()
}

fn responses(output: &[u8]) -> Vec<(i16, u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 9 <= output.len() {
        let length = u32::from_be_bytes(output[at + 5..at + 9].try_into().unwrap()) as usize;
        out.push((
            i16::from_be_bytes([output[at + 2], output[at + 3]]),
            output[at + 4],
            output[at + 9..at + 9 + length].to_vec(),
        ));
        at += 9 + length;
    }
    out
}

fn skip_option(body: &mut Body<'_>) {
    match body.short().unwrap() {
        0x0020 | 0x0022 => skip_option(body),
        0x0021 => {
            skip_option(body);
            skip_option(body);
        }
        _ => {}
    }
}

type Rows = (Vec<String>, Vec<Vec<Option<Vec<u8>>>>);

fn rows(body: &[u8]) -> Rows {
    let mut body = Body::new(body);
    assert_eq!(body.int().unwrap(), 2);
    let flags = body.int().unwrap();
    let count = body.int().unwrap();
    if flags & 1 != 0 {
        body.string().unwrap();
        body.string().unwrap();
    }
    let mut names = Vec::new();
    for _ in 0..count {
        names.push(body.string().unwrap());
        skip_option(&mut body);
    }
    let row_count = body.int().unwrap();
    let rows = (0..row_count)
        .map(|_| (0..count).map(|_| body.bytes().unwrap()).collect())
        .collect();
    assert!(body.is_empty());
    (names, rows)
}

fn config() -> ServerConfig {
    ServerConfig {
        user: "cassandra".to_owned(),
        password_sha256: eggdb_crypto::sha256(b"secret"),
        database: "eggdb".to_owned(),
        max_connections: 4,
        memory_budget: Arc::default(),
    }
}

fn converse(store: &MemoryStore, input: &[u8]) -> Vec<(i16, u8, Vec<u8>)> {
    converse_with(store, &config(), input)
}

fn converse_with(
    store: &MemoryStore,
    config: &ServerConfig,
    input: &[u8],
) -> Vec<(i16, u8, Vec<u8>)> {
    let mut output = Vec::new();
    serve_stream(
        store,
        config,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        input,
        &mut output,
        &|| false,
    )
    .unwrap();
    responses(&output)
}

#[test]
fn a_driver_session_creates_writes_and_reads_tables_that_sql_also_sees() {
    let store = MemoryStore::default();
    let mut input = login("secret");
    for (stream, text) in [
        (
            3,
            "CREATE KEYSPACE shop WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        ),
        (4, "USE shop"),
        (
            5,
            "CREATE TABLE orders (customer text, placed timestamp, total decimal, items int, PRIMARY KEY (customer, placed)) WITH CLUSTERING ORDER BY (placed DESC)",
        ),
        (
            6,
            "INSERT INTO orders (customer, placed, total, items) VALUES ('ada', '2026-10-01 10:00:00+00', 12.50, 2)",
        ),
        (
            7,
            "INSERT INTO orders (customer, placed, total, items) VALUES ('ada', '2026-10-02 10:00:00+00', 3.25, 1)",
        ),
        (
            8,
            "UPDATE orders SET items = 5 WHERE customer = 'ada' AND placed = '2026-10-01 10:00:00+00'",
        ),
        (
            9,
            "SELECT placed, total, items FROM orders WHERE customer = 'ada'",
        ),
        (10, "SELECT * FROM system.local WHERE key = 'local'"),
        (
            11,
            "SELECT keyspace_name, column_name, kind FROM system_schema.columns WHERE keyspace_name = 'shop'",
        ),
        (
            12,
            "INSERT INTO orders (customer, placed) VALUES ('ada', '2026-10-01 10:00:00+00') IF NOT EXISTS",
        ),
        (13, "SELECT * FROM nowhere"),
    ] {
        input.extend(query(stream, text));
    }
    let counted = "SELECT count(*) FROM shop.orders WHERE customer = ?";
    let mut prepare = Out::default();
    prepare.int(i32::try_from(counted.len()).unwrap());
    prepare.bytes.extend_from_slice(counted.as_bytes());
    input.extend(frame(14, PREPARE, &prepare.bytes));
    let replies = converse(&store, &input);
    assert_eq!(replies[0].1, AUTHENTICATE);
    assert_eq!(replies[1].1, AUTH_SUCCESS);
    for reply in &replies[2..13] {
        if reply.0 != 13 {
            assert_eq!(
                reply.1,
                RESULT,
                "stream {}: {:?}",
                reply.0,
                String::from_utf8_lossy(&reply.2)
            );
        }
    }
    let (names, selected) = rows(&replies[8].2);
    assert_eq!(names, ["placed", "total", "items"]);
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0][2], Some(1i32.to_be_bytes().to_vec()));
    assert_eq!(selected[1][2], Some(5i32.to_be_bytes().to_vec()));
    assert_eq!(selected[1][1], Some(vec![0, 0, 0, 2, 0x04, 0xe2]));
    let (local, _) = rows(&replies[9].2);
    assert!(local.contains(&"release_version".to_owned()));
    let (_, columns) = rows(&replies[10].2);
    assert_eq!(columns.len(), 4);
    assert!(columns.iter().any(
        |row| row[1].as_deref() == Some(b"placed") && row[2].as_deref() == Some(b"clustering")
    ));
    assert_eq!(rows(&replies[11].2).1, [vec![Some(vec![0])]]);
    assert_eq!(replies[12].1, ERROR);
    let mut prepared = Body::new(&replies[13].2);
    assert_eq!(prepared.int().unwrap(), 4);
    let id = prepared.short_bytes().unwrap();
    let mut execute = Out::default();
    execute.short_bytes(&id).short(1);
    execute.bytes.push(1);
    execute.short(1).bytes(Some(b"ada"));
    let mut again = login("secret");
    again.extend(frame(15, EXECUTE, &execute.bytes));
    let replies = converse(&store, &again);
    assert_eq!(
        replies[2].1, ERROR,
        "a prepared id belongs to its connection"
    );
    let mut session = Session::new(&store);
    let mut count = None;
    session
        .execute("SELECT sum(items) FROM shop.orders", &mut |result| {
            count = result.rows.first().and_then(|row| row.first().cloned())
        })
        .unwrap();
    assert_eq!(
        count.and_then(|value| value.to_text()),
        Some("6".to_owned())
    );
}

#[test]
fn wrong_passwords_and_early_queries_are_refused() {
    let store = MemoryStore::default();
    let replies = converse(
        &store,
        &[query(1, "SELECT * FROM system.local"), login("wrong")].concat(),
    );
    assert_eq!(
        replies.iter().map(|reply| reply.1).collect::<Vec<_>>(),
        [ERROR, AUTHENTICATE, ERROR]
    );
    let mut body = Body::new(&replies[2].2);
    assert_eq!(body.int().unwrap(), 0x0100);
    let mut wrong_version = frame(1, 0x05, &[]);
    wrong_version[0] = 5;
    assert_eq!(converse(&store, &wrong_version)[0].1, ERROR);
}

#[test]
fn nested_batches_and_oversized_numbers_are_refused() {
    let nested = format!(
        "{}INSERT INTO t (k) VALUES ('a') APPLY BATCH",
        "BEGIN BATCH ".repeat(3)
    );
    let refused = parse(&nested).unwrap_err();
    assert!(refused.contains("another batch"), "{refused}");
    let mut huge_scale = i32::MAX.to_be_bytes().to_vec();
    huge_scale.push(1);
    assert!(
        crate::types::parameter_text(Some(&huge_scale), crate::types::CqlType::Decimal).is_err()
    );
    let long_varint = vec![1u8; 1 << 20];
    assert!(
        crate::types::parameter_text(Some(&long_varint), crate::types::CqlType::Varint).is_err()
    );
}

#[test]
fn frames_and_results_past_the_memory_budget_get_overloaded_and_other_sessions_go_on() {
    let store = MemoryStore::default();
    let budget = Arc::new(eggdb_platform::connection_limits::MemoryBudget::new(
        256 * 1024,
    ));
    let config = ServerConfig {
        memory_budget: Arc::clone(&budget),
        ..config()
    };
    let error_code = |body: &[u8]| i32::from_be_bytes(body[..4].try_into().unwrap());
    let mut input = login("secret");
    input.extend(query(
        3,
        "CREATE KEYSPACE big WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    ));
    input.extend(query(4, "USE big"));
    input.extend(query(5, "CREATE TABLE t (id int PRIMARY KEY, v text)"));
    let value = "x".repeat(10 * 1024);
    for id in 0..30i16 {
        input.extend(query(
            10 + id,
            &format!("INSERT INTO t (id, v) VALUES ({id}, '{value}')"),
        ));
    }
    input.extend(query(100, "SELECT v FROM t"));
    input.extend(query(101, "SELECT id FROM t WHERE id = 1"));
    let answered = converse_with(&store, &config, &input);
    let (stream, opcode, body) = &answered[answered.len() - 2];
    assert_eq!((*stream, *opcode), (100, ERROR));
    assert_eq!(error_code(body), 0x1001);
    let (stream, opcode, _) = &answered[answered.len() - 1];
    assert_eq!((*stream, *opcode), (101, RESULT));
    assert!(
        answered[..answered.len() - 2]
            .iter()
            .all(|(_, opcode, _)| *opcode != ERROR),
        "{answered:?}"
    );
    assert_eq!(budget.used_bytes(), 0);

    let mut greedy = login("secret");
    let mut header = vec![4, 0];
    header.extend_from_slice(&7i16.to_be_bytes());
    header.push(QUERY);
    header.extend_from_slice(&(300u32 * 1024).to_be_bytes());
    greedy.extend(header);
    let refused = converse_with(&store, &config, &greedy);
    let (stream, opcode, body) = refused.last().unwrap();
    assert_eq!((*stream, *opcode), (7, ERROR));
    assert_eq!(error_code(body), 0x1001);
    assert_eq!(budget.used_bytes(), 0);
}

#[test]
fn alter_table_adds_drops_and_renames_and_keeps_the_cql_types() {
    let added = sql("ALTER TABLE t ADD (note text, seen timestamp)", &[]);
    assert!(
        added.contains("ALTER TABLE \"ks\".\"t\" ADD COLUMN \"note\""),
        "{added}"
    );
    assert!(added.contains("UPDATE eggdb_cql.tables"), "{added}");
    assert!(added.contains("note\ttext"), "{added}");
    let dropped = sql("ALTER TABLE t DROP v", &[]);
    assert!(dropped.contains("DROP COLUMN \"v\""), "{dropped}");
    let renamed = sql("ALTER TABLE t RENAME c TO position", &[]);
    assert!(
        renamed.contains("RENAME COLUMN \"c\" TO \"position\""),
        "{renamed}"
    );
    assert_eq!(sql("ALTER TABLE t WITH comment = 'x'", &[]), "");
    let refused = |cql: &str| {
        let (statement, markers) = parse(cql).unwrap();
        translate(&statement, markers, Some("ks"), &mut FixedCatalog).unwrap_err()
    };
    assert!(refused("ALTER TABLE t DROP k").contains("PRIMARY KEY"));
    assert!(refused("ALTER TABLE t ADD v int").contains("conflicts"));
    assert!(refused("ALTER TABLE t RENAME v TO w").contains("non PRIMARY KEY"));
}

#[test]
fn secondary_indexes_become_sql_indexes() {
    let created = sql("CREATE INDEX IF NOT EXISTS ON t (v)", &[]);
    assert!(
        created.contains("CREATE INDEX IF NOT EXISTS \"t_v_idx\" ON \"ks\".\"t\" (\"v\")"),
        "{created}"
    );
    let named = sql(
        "CREATE CUSTOM INDEX by_c ON ks.t (c) USING 'StorageAttachedIndex'",
        &[],
    );
    assert!(named.contains("\"by_c\""), "{named}");
    assert!(sql("DROP INDEX IF EXISTS by_c", &[]).contains("DROP INDEX IF EXISTS \"ks\".\"by_c\""));
    let (statement, markers) = parse("CREATE INDEX ON t (missing)").unwrap();
    assert!(translate(&statement, markers, Some("ks"), &mut FixedCatalog).is_err());
}

#[test]
fn conditional_updates_and_deletes_report_whether_they_applied() {
    let updated = sql(
        "UPDATE t SET v = v + 1 WHERE k = 'a' AND c = 1 IF EXISTS",
        &[],
    );
    assert!(
        updated.starts_with("UPDATE \"ks\".\"t\" SET \"v\" = COALESCE(\"v\", 0) + "),
        "{updated}"
    );
    assert!(updated.ends_with(" RETURNING 1"), "{updated}");
    let checked = sql("UPDATE t SET v = 5 WHERE k = 'a' AND c = 1 IF v = 4", &[]);
    assert!(checked.contains(" AND \"v\" = "), "{checked}");
    let deleted = sql("DELETE FROM t WHERE k = 'a' AND c = 1 IF EXISTS", &[]);
    assert!(
        deleted.starts_with("DELETE FROM") && deleted.ends_with(" RETURNING 1"),
        "{deleted}"
    );
    let (statement, markers) = parse("UPDATE t SET v = 1 WHERE k = 'a' IF EXISTS").unwrap();
    assert!(translate(&statement, markers, Some("ks"), &mut FixedCatalog).is_err());
}

struct CollectionCatalog;

impl Catalog for CollectionCatalog {
    fn table(&mut self, keyspace: &str, table: &str) -> Result<TableInfo, String> {
        let text = crate::types::interned(CqlType::Varchar)?;
        let int = crate::types::interned(CqlType::Int)?;
        Ok(TableInfo {
            keyspace: keyspace.to_owned(),
            table: table.to_owned(),
            columns: vec![
                ("k".to_owned(), CqlType::Varchar),
                ("tags".to_owned(), CqlType::Set(text)),
                ("scores".to_owned(), CqlType::Map(text, int)),
                ("items".to_owned(), CqlType::List(int)),
                ("hits".to_owned(), CqlType::Counter),
            ],
            partition: vec!["k".to_owned()],
            clustering: Vec::new(),
            descending: Vec::new(),
        })
    }
}

fn collection_sql(cql: &str, values: &[Option<&str>]) -> Result<String, String> {
    let (statement, markers) = parse(cql)?;
    let translation = translate(&statement, markers, Some("ks"), &mut CollectionCatalog)?;
    Ok(translation.render(
        &values
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect::<Vec<_>>(),
    ))
}

#[test]
fn collection_updates_parse_into_their_assignments() {
    let (statement, _) = parse(
        "UPDATE t SET tags = tags - {'a'}, items = [0] + items, scores['x'] = 3 WHERE k = 'a'",
    )
    .unwrap();
    let Statement::Update { assignments, .. } = statement else {
        panic!("an update");
    };
    assert!(matches!(&assignments[0].1, Assignment::Remove(Term::Set(items)) if items.len() == 1));
    assert!(matches!(
        &assignments[1].1,
        Assignment::Prepend(Term::List(_))
    ));
    assert!(
        matches!(&assignments[2].1, Assignment::Element(Term::Text(key), Term::Number(value)) if key == "x" && value == "3")
    );
}

#[test]
fn collection_updates_merge_with_the_stored_value() {
    let added = collection_sql("UPDATE t SET tags = tags + {'b', 'a'} WHERE k = 'a'", &[]).unwrap();
    assert!(added.contains("SELECT DISTINCT item.value FROM jsonb_array_elements(COALESCE(\"t\".\"tags\", '[]')::jsonb || EXCLUDED.\"tags\"::jsonb)"), "{added}");
    let removed = collection_sql("UPDATE t SET tags = tags - {'a'} WHERE k = 'a'", &[]).unwrap();
    assert!(removed.contains("VALUES ('a'::text, NULL)"), "{removed}");
    assert!(
        removed.contains("@> jsonb_build_array(item.value)"),
        "{removed}"
    );
    let put = collection_sql(
        "UPDATE t SET scores[?] = ? WHERE k = 'a'",
        &[Some("x"), Some("3")],
    )
    .unwrap();
    assert!(put.contains("jsonb_build_array(jsonb_build_array(to_jsonb('x'::text), to_jsonb('3'::integer)))::text"), "{put}");
    let dropped =
        collection_sql("UPDATE t SET scores = scores - {'x'} WHERE k = 'a'", &[]).unwrap();
    assert!(
        dropped.contains("@> jsonb_build_array(item.value -> 0)"),
        "{dropped}"
    );
    let indexed = collection_sql("UPDATE t SET items[1] = 9 WHERE k = 'a'", &[]).unwrap();
    assert!(indexed.contains("jsonb_set(COALESCE(\"t\".\"items\", '[]')::jsonb, ARRAY[(1::integer)::text], to_jsonb(9::integer))"), "{indexed}");
    let prepended = collection_sql("UPDATE t SET items = [1] + items WHERE k = 'a'", &[]).unwrap();
    assert!(
        prepended.contains(
            "(EXCLUDED.\"items\"::jsonb || COALESCE(\"t\".\"items\", '[]')::jsonb)::text"
        ),
        "{prepended}"
    );
    let counted = collection_sql("UPDATE t SET hits = hits - 2 WHERE k = 'a'", &[]).unwrap();
    assert!(counted.contains("-(2::"), "{counted}");
    assert!(
        counted.contains("COALESCE(\"t\".\"hits\", 0) - 2::"),
        "{counted}"
    );
    assert!(collection_sql("UPDATE t SET tags[0] = 'x' WHERE k = 'a'", &[]).is_err());
}

#[test]
fn contains_and_contains_key_filter_collections() {
    let tagged = collection_sql(
        "SELECT k FROM t WHERE tags CONTAINS 'a' ALLOW FILTERING",
        &[],
    )
    .unwrap();
    assert!(
        tagged.contains("\"tags\"::jsonb @> jsonb_build_array(to_jsonb('a'::text))"),
        "{tagged}"
    );
    let keyed = collection_sql(
        "SELECT k FROM t WHERE scores CONTAINS KEY ? ALLOW FILTERING",
        &[Some("x")],
    )
    .unwrap();
    assert!(
        keyed.contains("entry.value -> 0 = to_jsonb('x'::text)"),
        "{keyed}"
    );
    let valued = collection_sql(
        "SELECT k FROM t WHERE scores CONTAINS 3 ALLOW FILTERING",
        &[],
    )
    .unwrap();
    assert!(
        valued.contains("entry.value -> 1 = to_jsonb(3::integer)"),
        "{valued}"
    );
    assert!(
        collection_sql(
            "SELECT k FROM t WHERE tags CONTAINS KEY 'a' ALLOW FILTERING",
            &[]
        )
        .is_err()
    );
    assert!(collection_sql("SELECT k FROM t WHERE k CONTAINS 'a' ALLOW FILTERING", &[]).is_err());
}

#[test]
fn single_map_entries_and_list_items_are_deleted() {
    let entry = collection_sql("DELETE scores['x'], tags FROM t WHERE k = 'a'", &[]).unwrap();
    assert!(
        entry.starts_with("UPDATE \"ks\".\"t\" SET \"tags\" = NULL, \"scores\" = (SELECT"),
        "{entry}"
    );
    assert!(
        entry.contains("item.value -> 0 <> to_jsonb('x'::text)"),
        "{entry}"
    );
    let item = collection_sql("DELETE items[?] FROM t WHERE k = 'a'", &[Some("2")]).unwrap();
    assert!(
        item.contains(
            "\"items\" = (COALESCE(\"items\", '[]')::jsonb #- ARRAY[('2'::integer)::text])::text"
        ),
        "{item}"
    );
    assert!(collection_sql("DELETE tags['a'] FROM t WHERE k = 'a'", &[]).is_err());
}

struct TypedCatalog;

impl Catalog for TypedCatalog {
    fn table(&mut self, keyspace: &str, table: &str) -> Result<TableInfo, String> {
        Ok(TableInfo {
            keyspace: keyspace.to_owned(),
            table: table.to_owned(),
            columns: vec![
                ("k".to_owned(), CqlType::Varchar),
                ("home".to_owned(), self.user_type(keyspace, "address")?),
            ],
            partition: vec!["k".to_owned()],
            clustering: Vec::new(),
            descending: Vec::new(),
        })
    }

    fn user_type(&mut self, keyspace: &str, name: &str) -> Result<CqlType, String> {
        if name != "address" {
            return Err(format!("Unknown type {keyspace}.{name}"));
        }
        Ok(CqlType::Udt(crate::types::interned_user_type(
            crate::types::UserType {
                keyspace: keyspace.to_owned(),
                name: name.to_owned(),
                fields: vec![
                    ("street".to_owned(), CqlType::Varchar),
                    ("number".to_owned(), CqlType::Int),
                ],
            },
        )?))
    }
}

fn typed_sql(cql: &str) -> Result<String, String> {
    let (statement, markers) = parse(cql)?;
    Ok(translate(&statement, markers, Some("ks"), &mut TypedCatalog)?.render(&[]))
}

#[test]
fn user_defined_types_are_created_stored_and_used_in_tables() {
    let created =
        typed_sql("CREATE TYPE IF NOT EXISTS ks.point (x int, y int, tags list<text>)").unwrap();
    assert!(created.contains("INSERT INTO eggdb_cql.types VALUES ('ks', 'point', 'udt<ks.point, x int, y int, tags list<text>>') ON CONFLICT"), "{created}");
    assert!(parse("CREATE TYPE point (x int, x int)").is_err());
    let table = typed_sql("CREATE TABLE people (k text PRIMARY KEY, home frozen<address>, past list<frozen<address>>)").unwrap();
    assert!(
        table.contains("home\tudt<ks.address, street text, number int>"),
        "{table}"
    );
    assert!(
        table.contains("past\tlist<udt<ks.address, street text, number int>>"),
        "{table}"
    );
    assert!(typed_sql("CREATE TABLE people (k text PRIMARY KEY, home missing)").is_err());
    let inserted =
        typed_sql("INSERT INTO people (k, home) VALUES ('a', {street: 'Main', number: 5})")
            .unwrap();
    assert!(inserted.contains("'[\"Main\",5]'::text"), "{inserted}");
    let partial = typed_sql("UPDATE people SET home = {number: 7} WHERE k = 'a'").unwrap();
    assert!(partial.contains("'[null,7]'::text"), "{partial}");
    assert!(typed_sql("UPDATE people SET home = {floor: 2} WHERE k = 'a'").is_err());
    assert!(
        typed_sql("DROP TYPE address")
            .unwrap()
            .contains("DELETE FROM eggdb_cql.types")
    );
    assert!(typed_sql("DROP TYPE missing").is_err());
    assert!(typed_sql("DROP TYPE IF EXISTS missing").is_ok());
}

#[test]
fn alter_type_adds_and_renames_fields_in_place() {
    let added = typed_sql("ALTER TYPE address ADD zip text").unwrap();
    assert!(
        added.contains("SET definition = 'udt<ks.address, street text, number int, zip text>'"),
        "{added}"
    );
    assert!(added.contains("replace(column_types, 'udt<ks.address, street text, number int>', 'udt<ks.address, street text, number int, zip text>')"), "{added}");
    let renamed =
        typed_sql("ALTER TYPE address RENAME street TO road AND number TO house").unwrap();
    assert!(
        renamed.contains("'udt<ks.address, road text, house int>'"),
        "{renamed}"
    );
    assert!(typed_sql("ALTER TYPE address ADD street text").is_err());
    assert!(typed_sql("ALTER TYPE address RENAME floor TO level").is_err());
    assert!(typed_sql("ALTER TYPE missing ADD x int").is_err());
}

#[test]
fn stored_user_types_read_back_without_a_lookup() {
    let stored = "list<udt<ks.address, street text, number int>>";
    let parsed = CqlType::parse(stored).expect("a stored type");
    assert_eq!(parsed.stored_name(), stored);
    assert_eq!(parsed.name(), "list<frozen<address>>");
    let CqlType::List(element) = parsed else {
        panic!("a list");
    };
    assert_eq!(element.id(), 0x0030);
    let bytes = crate::types::encode_text("[\"Main\",null]", *element).unwrap();
    assert_eq!(
        parameter_text(Some(&bytes), *element).unwrap().as_deref(),
        Some("[\"Main\",null]")
    );
}

#[test]
fn user_type_fields_are_selected_by_name() {
    let selected =
        typed_sql("SELECT k, home.street, home.number AS n FROM people WHERE k = 'a'").unwrap();
    assert!(
        selected.starts_with("SELECT \"k\", ((\"home\")::jsonb -> 0) AS \"home.street\", ((\"home\")::jsonb -> 1) AS \"n\" FROM"),
        "{selected}"
    );
    assert!(typed_sql("SELECT home.floor FROM people").is_err());
    assert!(typed_sql("SELECT k.street FROM people").is_err());
    let (statement, markers) = parse("SELECT home.number AS n FROM people").unwrap();
    let translated = translate(&statement, markers, Some("ks"), &mut TypedCatalog).unwrap();
    let Outcome::Rows(_, columns) = &translated.outcome else {
        panic!("a rows outcome");
    };
    assert_eq!(columns[0].name, "n");
    assert_eq!(columns[0].cql, CqlType::Int);
    assert!(columns[0].json_element);
    let number =
        crate::types::encode_json_element(&eggdb_sql::Value::Text("5".to_owned()), CqlType::Int)
            .unwrap();
    assert_eq!(number, Some(5i32.to_be_bytes().to_vec()));
    let street = crate::types::encode_json_element(
        &eggdb_sql::Value::Text("\"Main\"".to_owned()),
        CqlType::Varchar,
    )
    .unwrap();
    assert_eq!(street, Some(b"Main".to_vec()));
    assert_eq!(
        crate::types::encode_json_element(&eggdb_sql::Value::Text("null".to_owned()), CqlType::Int)
            .unwrap(),
        None
    );
}

#[test]
fn single_user_type_fields_are_updated_in_place() {
    let updated =
        typed_sql("UPDATE people SET home.number = 9, home.street = 'Elm' WHERE k = 'a'").unwrap();
    assert!(
        updated.contains("jsonb_build_array(to_jsonb('Elm'::text), to_jsonb(9::integer))::text"),
        "{updated}"
    );
    assert!(
        updated.contains("\"home\" = jsonb_build_array((EXCLUDED.\"home\")::jsonb -> 0, (EXCLUDED.\"home\")::jsonb -> 1)::text"),
        "{updated}"
    );
    let one = typed_sql("UPDATE people SET home.number = 9 WHERE k = 'a'").unwrap();
    assert!(
        one.contains("COALESCE((\"people\".\"home\")::jsonb -> 0, 'null'::jsonb)"),
        "{one}"
    );
    assert!(typed_sql("UPDATE people SET home.floor = 2 WHERE k = 'a'").is_err());
    assert!(typed_sql("UPDATE people SET k.x = 2 WHERE k = 'a'").is_err());
    assert!(
        parse("UPDATE people SET home = {number: 1}, home.street = 'x' WHERE k = 'a'").is_err()
    );
}

fn login_as(user: &str, password: &str) -> Vec<u8> {
    let mut startup = Out::default();
    startup.short(1).string("CQL_VERSION").string("3.0.0");
    let mut input = frame(1, STARTUP, &startup.bytes);
    let token = format!("\0{user}\0{password}").into_bytes();
    let mut auth = Out::default();
    auth.bytes(Some(&token));
    input.extend(frame(2, AUTH_RESPONSE, &auth.bytes));
    input
}

#[test]
fn a_stored_role_signs_in_with_its_own_password_and_rights() {
    let store = MemoryStore::default();
    let mut admin = login("secret");
    for (stream, text) in [
        (
            3,
            "CREATE KEYSPACE shop WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        ),
        (
            4,
            "CREATE TABLE shop.orders (id int PRIMARY KEY, total int)",
        ),
        (5, "INSERT INTO shop.orders (id, total) VALUES (1, 9)"),
        (
            6,
            "CREATE ROLE app WITH PASSWORD = 'pass phrase' AND LOGIN = true",
        ),
        (7, "GRANT SELECT ON KEYSPACE shop TO app"),
        (8, "LIST ROLES"),
    ] {
        admin.extend(query(stream, text));
    }
    let replies = converse(&store, &admin);
    assert!(
        replies.iter().all(|(_, opcode, _)| *opcode != ERROR),
        "{replies:?}"
    );
    let mut app = login_as("app", "pass phrase");
    app.extend(query(3, "SELECT total FROM shop.orders WHERE id = 1"));
    app.extend(query(
        4,
        "INSERT INTO shop.orders (id, total) VALUES (2, 1)",
    ));
    app.extend(query(5, "CREATE ROLE other"));
    let opcodes: Vec<u8> = converse(&store, &app)
        .into_iter()
        .map(|(_, opcode, _)| opcode)
        .collect();
    assert_eq!(opcodes, [AUTHENTICATE, AUTH_SUCCESS, RESULT, ERROR, ERROR]);
    for (user, password) in [("app", "wrong"), ("nobody", "pass phrase"), ("app", "")] {
        let replies = converse(&store, &login_as(user, password));
        assert_eq!(replies[1].1, ERROR, "{user}");
    }
}
