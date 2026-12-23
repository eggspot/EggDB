use super::snapshot::{BUILDS, LOADS};
use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::{Dialect, Session, SqlError};
use eggdb_platform_core::time::Instant;
use std::time::Duration;

fn session(store: &MemoryStore) -> Session<'_> {
    let mut session = Session::new(store);
    session.identify("eggdb", "shapes");
    session
}

fn run(session: &mut Session<'_>, sql: &str) -> Result<Vec<String>, SqlError> {
    let mut outputs = Vec::new();
    session.execute(sql, &mut |result| outputs.push(render(&result)))?;
    Ok(outputs)
}

fn last(session: &mut Session<'_>, sql: &str) -> String {
    match run(session, sql) {
        Ok(outputs) => outputs.last().cloned().unwrap_or_default(),
        Err(error) => panic!("{sql}: {error}"),
    }
}

fn fails(session: &mut Session<'_>, sql: &str) -> SqlError {
    match run(session, sql) {
        Ok(outputs) => panic!("{sql} succeeded: {outputs:?}"),
        Err(error) => error,
    }
}

fn rows_of(rendered: &str) -> Vec<&str> {
    let lines: Vec<&str> = rendered.lines().collect();
    lines
        .get(1..lines.len().saturating_sub(1))
        .unwrap_or(&[])
        .to_vec()
}

const INDEX_QUERY: &str = "SELECT c2.relname, i.indisprimary, i.indisunique, i.indisclustered, i.indisvalid, pg_catalog.pg_get_indexdef(i.indexrelid, 0, true),
  pg_catalog.pg_get_constraintdef(con.oid, true), contype, condeferrable, condeferred, i.indisreplident, c2.reltablespace
FROM pg_catalog.pg_class c, pg_catalog.pg_class c2, pg_catalog.pg_index i
  LEFT JOIN pg_catalog.pg_constraint con ON (conrelid = i.indrelid AND conindid = i.indexrelid AND contype IN ('p','u','x'))
WHERE c.oid = 'TABLE'::regclass AND c.oid = i.indrelid AND i.indexrelid = c2.oid
ORDER BY i.indisprimary DESC, c2.relname";

const COLUMN_QUERY: &str = "SELECT a.attname,
  pg_catalog.format_type(a.atttypid, a.atttypmod),
  (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true)
   FROM pg_catalog.pg_attrdef d
   WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef),
  a.attnotnull,
  (SELECT c.collname FROM pg_catalog.pg_collation c, pg_catalog.pg_type t
   WHERE c.oid = a.attcollation AND t.oid = a.atttypid AND a.attcollation <> t.typcollation) AS attcollation,
  a.attidentity,
  a.attgenerated
FROM pg_catalog.pg_attribute a
WHERE a.attrelid = 'TABLE'::regclass AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum";

fn for_table(query: &str, table: &str) -> String {
    query.replace("TABLE", table)
}

#[test]
fn psql_shapes_over_empty_catalogs_work_on_rows_as_postgresql_16_does() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE t (a integer PRIMARY KEY, b text)",
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT (SELECT a.v FROM unnest(x.r) WITH ORDINALITY AS a(v, depth) ORDER BY a.depth DESC LIMIT 1), \
             (SELECT count(*) FROM pg_catalog.pg_partition_ancestors(x.c) WITH ORDINALITY AS a(relid, depth)) \
             FROM (VALUES ('{10,6171}'::oid[], 't'::regclass)) AS x(r, c)"
        )),
        ["6171|0"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT (SELECT string_agg(attname, ', ') \
               FROM pg_catalog.generate_series(0, pg_catalog.array_upper(v.k::pg_catalog.int2[], 1)) s, \
                    pg_catalog.pg_attribute \
              WHERE attrelid = v.rel AND attnum = k[s]) \
             FROM (VALUES ('1 2'::int2vector, 't'::regclass)) v(k, rel)"
        )),
        ["a, b"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT pg_catalog.array_to_string(array(select rolname from pg_catalog.pg_roles \
             where oid = any (v.r) order by 1),',') FROM (VALUES ('{10,6171}'::oid[])) v(r)"
        )),
        ["eggdb,pg_database_owner"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT r = '{0}', r <> '{0}' FROM (VALUES ('{0}'::oid[]), ('{10}'::oid[])) v(r)"
        )),
        ["t|f", "f|t"]
    );
}

#[test]
fn oid_and_reg_types_read_and_show_as_postgresql_16_does() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE t (a integer PRIMARY KEY, b text)",
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT 't'::regclass, 't'::regclass::oid = c.oid, '99999'::regclass, 'integer'::regtype, \
             23::regtype, 'int4'::regtype::oid, 'public'::regnamespace, \
             'pg_catalog'::regnamespace::oid, 'eggdb'::regrole::oid, '-1'::oid, 4294967295::oid \
             FROM pg_class c WHERE c.relname = 't'"
        )),
        ["t|t|99999|integer|integer|23|public|11|10|4294967295|4294967295"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT format_type(1043, 124), format_type(1042, -1), format_type(1700, 655366), \
             format_type(23, NULL), format_type(9999, -1), pg_get_userbyid(10), pg_get_userbyid(999), \
             pg_encoding_to_char(6), 'abc'::name = 'abc'::text, ('1 2'::int2vector)[1], \
             '1 2'::int2vector::int2[]"
        )),
        [
            "character varying(120)|bpchar|numeric(10,2)|integer|???|eggdb|unknown (OID=999)|UTF8|t|2|[0:1]={1,2}"
        ]
    );
    for (sql, state) in [
        ("SELECT 'nope'::regclass", "42P01"),
        ("SELECT 'shop.x'::regclass", "42P01"),
        ("SELECT '4294967296'::oid", "22003"),
        ("SELECT 'x'::oid", "22P02"),
        ("SELECT 'nope'::regtype", "42704"),
        ("SELECT 'nope'::regnamespace", "3F000"),
    ] {
        assert_eq!(fails(&mut session, sql).state().code(), state, "{sql}");
    }
}

#[test]
fn the_catalog_is_read_only_and_only_the_postgresql_dialect_sees_it() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    for sql in [
        "INSERT INTO pg_class (relname) VALUES ('x')",
        "DELETE FROM pg_catalog.pg_namespace",
        "UPDATE pg_attribute SET attname = 'x'",
    ] {
        assert_eq!(fails(&mut session, sql).state().code(), "42501", "{sql}");
    }
    last(&mut session, "CREATE TABLE public.pg_class (a integer)");
    last(&mut session, "INSERT INTO public.pg_class VALUES (7)");
    assert_eq!(
        rows_of(&last(&mut session, "SELECT a FROM public.pg_class")),
        ["7"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT count(*) > 1 FROM pg_class WHERE relnamespace = 'pg_catalog'::regnamespace"
        )),
        ["t"]
    );
    let mut mysql = Session::with_dialect(&store, Dialect::MySql);
    assert!(run(&mut mysql, "SELECT * FROM pg_namespace").is_err());
}

#[test]
fn a_statement_loads_the_catalog_once_and_builds_each_relation_once() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE parent (id integer PRIMARY KEY, code text UNIQUE)",
    );
    last(
        &mut session,
        "CREATE TABLE child (id serial PRIMARY KEY, parent_id integer REFERENCES parent (id), note text DEFAULT 'x')",
    );
    for query in [INDEX_QUERY, COLUMN_QUERY] {
        let loads = LOADS.with(std::cell::Cell::get);
        let builds = BUILDS.with(std::cell::Cell::get);
        last(&mut session, &for_table(query, "child"));
        assert_eq!(LOADS.with(std::cell::Cell::get) - loads, 1, "{query}");
        assert!(
            BUILDS.with(std::cell::Cell::get) - builds <= 6,
            "{query}: {} relations built",
            BUILDS.with(std::cell::Cell::get) - builds
        );
    }
    last(&mut session, "CREATE SEQUENCE s");
    let loads = LOADS.with(std::cell::Cell::get);
    last(&mut session, "INSERT INTO child (parent_id) VALUES (NULL)");
    last(
        &mut session,
        "SELECT nextval('s'::regclass), currval('public.s'::regclass)",
    );
    assert_eq!(LOADS.with(std::cell::Cell::get), loads);
}

const DESCRIBE_TABLE_QUERIES: [&str; 11] = [
    "SELECT c.relchecks, c.relkind, c.relhasindex, c.relhasrules, c.relhastriggers, c.relrowsecurity, c.relforcerowsecurity, false AS relhasoids, c.relispartition, '', c.reltablespace, CASE WHEN c.reloftype = 0 THEN '' ELSE c.reloftype::pg_catalog.regtype::pg_catalog.text END, c.relpersistence, c.relreplident, am.amname
FROM pg_catalog.pg_class c
 LEFT JOIN pg_catalog.pg_class tc ON (c.reltoastrelid = tc.oid)
LEFT JOIN pg_catalog.pg_am am ON (c.relam = am.oid)
WHERE c.oid = 'OID'",
    "SELECT a.attname,
  pg_catalog.format_type(a.atttypid, a.atttypmod),
  (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true)
   FROM pg_catalog.pg_attrdef d
   WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef),
  a.attnotnull,
  (SELECT c.collname FROM pg_catalog.pg_collation c, pg_catalog.pg_type t
   WHERE c.oid = a.attcollation AND t.oid = a.atttypid AND a.attcollation <> t.typcollation) AS attcollation,
  a.attidentity,
  a.attgenerated
FROM pg_catalog.pg_attribute a
WHERE a.attrelid = 'OID' AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum",
    "SELECT c2.relname, i.indisprimary, i.indisunique, i.indisclustered, i.indisvalid, pg_catalog.pg_get_indexdef(i.indexrelid, 0, true),
  pg_catalog.pg_get_constraintdef(con.oid, true), contype, condeferrable, condeferred, i.indisreplident, c2.reltablespace
FROM pg_catalog.pg_class c, pg_catalog.pg_class c2, pg_catalog.pg_index i
  LEFT JOIN pg_catalog.pg_constraint con ON (conrelid = i.indrelid AND conindid = i.indexrelid AND contype IN ('p','u','x'))
WHERE c.oid = 'OID' AND c.oid = i.indrelid AND i.indexrelid = c2.oid
ORDER BY i.indisprimary DESC, c2.relname",
    "SELECT true as sametable, conname,
  pg_catalog.pg_get_constraintdef(r.oid, true) as condef,
  conrelid::pg_catalog.regclass AS ontable
FROM pg_catalog.pg_constraint r
WHERE r.conrelid = 'OID' AND r.contype = 'f'
     AND conparentid = 0
ORDER BY conname",
    "SELECT conname, conrelid::pg_catalog.regclass AS ontable,
       pg_catalog.pg_get_constraintdef(oid, true) AS condef
  FROM pg_catalog.pg_constraint c
 WHERE confrelid IN (SELECT pg_catalog.pg_partition_ancestors('OID')
                     UNION ALL VALUES ('OID'::pg_catalog.regclass))
       AND contype = 'f' AND conparentid = 0
ORDER BY conname",
    "SELECT pol.polname, pol.polpermissive,
  CASE WHEN pol.polroles = '{0}' THEN NULL ELSE pg_catalog.array_to_string(array(select rolname from pg_catalog.pg_roles where oid = any (pol.polroles) order by 1),',') END,
  pg_catalog.pg_get_expr(pol.polqual, pol.polrelid),
  pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid),
  CASE pol.polcmd
    WHEN 'r' THEN 'SELECT'
    WHEN 'a' THEN 'INSERT'
    WHEN 'w' THEN 'UPDATE'
    WHEN 'd' THEN 'DELETE'
    END AS cmd
FROM pg_catalog.pg_policy pol
WHERE pol.polrelid = 'OID' ORDER BY 1",
    "SELECT oid, stxrelid::pg_catalog.regclass, stxnamespace::pg_catalog.regnamespace::pg_catalog.text AS nsp, stxname,
pg_catalog.pg_get_statisticsobjdef_columns(oid) AS columns,
  'd' = any(stxkind) AS ndist_enabled,
  'f' = any(stxkind) AS deps_enabled,
  'm' = any(stxkind) AS mcv_enabled,
stxstattarget
FROM pg_catalog.pg_statistic_ext
WHERE stxrelid = 'OID'
ORDER BY nsp, stxname",
    "SELECT pubname
     , NULL
     , NULL
FROM pg_catalog.pg_publication p
     JOIN pg_catalog.pg_publication_namespace pn ON p.oid = pn.pnpubid
     JOIN pg_catalog.pg_class pc ON pc.relnamespace = pn.pnnspid
WHERE pc.oid ='OID' and pg_catalog.pg_relation_is_publishable('OID')
UNION
SELECT pubname
     , pg_get_expr(pr.prqual, c.oid)
     , (CASE WHEN pr.prattrs IS NOT NULL THEN
         (SELECT string_agg(attname, ', ')
           FROM pg_catalog.generate_series(0, pg_catalog.array_upper(pr.prattrs::pg_catalog.int2[], 1)) s,
                pg_catalog.pg_attribute
          WHERE attrelid = pr.prrelid AND attnum = prattrs[s])
        ELSE NULL END) FROM pg_catalog.pg_publication p
     JOIN pg_catalog.pg_publication_rel pr ON p.oid = pr.prpubid
     JOIN pg_catalog.pg_class c ON c.oid = pr.prrelid
WHERE pr.prrelid = 'OID'
UNION
SELECT pubname
     , NULL
     , NULL
FROM pg_catalog.pg_publication p
WHERE p.puballtables AND pg_catalog.pg_relation_is_publishable('OID')
ORDER BY 1",
    "SELECT t.tgname, pg_catalog.pg_get_triggerdef(t.oid, true), t.tgenabled, t.tgisinternal,
  CASE WHEN t.tgparentid != 0 THEN
    (SELECT u.tgrelid::pg_catalog.regclass
     FROM pg_catalog.pg_trigger AS u,
          pg_catalog.pg_partition_ancestors(t.tgrelid) WITH ORDINALITY AS a(relid, depth)
     WHERE u.tgname = t.tgname AND u.tgrelid = a.relid
           AND u.tgparentid = 0
     ORDER BY a.depth LIMIT 1)
  END AS parent
FROM pg_catalog.pg_trigger t
WHERE t.tgrelid = 'OID' AND (NOT t.tgisinternal OR (t.tgisinternal AND t.tgenabled = 'D'))
ORDER BY 1",
    "SELECT c.oid::pg_catalog.regclass
FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i
WHERE c.oid = i.inhparent AND i.inhrelid = 'OID'
  AND c.relkind != 'p' AND c.relkind != 'I'
ORDER BY inhseqno",
    "SELECT c.oid::pg_catalog.regclass, c.relkind, inhdetachpending, pg_catalog.pg_get_expr(c.relpartbound, c.oid)
FROM pg_catalog.pg_class c, pg_catalog.pg_inherits i
WHERE c.oid = i.inhrelid AND i.inhparent = 'OID'
ORDER BY pg_catalog.pg_get_expr(c.relpartbound, c.oid) = 'DEFAULT', c.oid::pg_catalog.regclass::pg_catalog.text",
];

fn add_copies_of_table(store: &MemoryStore, model: &str, copies: u32) {
    use crate::encoding::{TableDefinition, table_key};
    use crate::store::{KeyValueRead, KeyValueStore, KeyValueWrite};
    let reader = store.begin_read().unwrap();
    let bytes = reader.get(&table_key(model)).unwrap().unwrap();
    let definition = TableDefinition::decode(model, &bytes).unwrap();
    drop(reader);
    let mut writer = store.begin_write().unwrap();
    for number in 1..copies {
        let name = format!("t{number}");
        let mut copy = definition.clone();
        copy.id = definition.id + number * 16;
        copy.name.clone_from(&name);
        for (at, index) in copy.indexes.iter_mut().enumerate() {
            index.id = copy.id + 1 + at as u32;
            index.name = format!("{name}_u_key");
        }
        writer.put(&table_key(&name), &copy.encode()).unwrap();
    }
    writer.commit().unwrap();
}

#[test]
fn describing_one_table_among_ten_thousand_takes_seconds_not_minutes() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE t0 (id integer PRIMARY KEY, u integer UNIQUE, name text NOT NULL, \
         amount numeric(12,2), note varchar(40) DEFAULT 'x')",
    );
    add_copies_of_table(&store, "t0", 10_000);
    let started = Instant::now();
    let lookup = last(
        &mut session,
        "SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c \
         LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname OPERATOR(pg_catalog.~) '^(t5000)$' COLLATE pg_catalog.default \
         AND pg_catalog.pg_table_is_visible(c.oid) ORDER BY 2, 3",
    );
    let found = rows_of(&lookup);
    assert_eq!(found.len(), 1, "{lookup}");
    let oid = found[0].split('|').next().unwrap_or_default().to_owned();
    let mut shown = Vec::new();
    for query in DESCRIBE_TABLE_QUERIES {
        shown.push(last(&mut session, &query.replace("OID", &oid)));
    }
    let elapsed = started.elapsed();
    assert_eq!(rows_of(&shown[1]).len(), 5, "{}", shown[1]);
    assert_eq!(
        rows_of(&shown[2]),
        [
            "t5000_pkey|t|t|f|t|CREATE UNIQUE INDEX t5000_pkey ON t5000 USING btree (id)|PRIMARY KEY (id)|p|f|f|f|0",
            "t5000_u_key|f|t|f|t|CREATE UNIQUE INDEX t5000_u_key ON t5000 USING btree (u)|UNIQUE (u)|u|f|f|f|0"
        ]
    );
    assert!(
        elapsed < Duration::from_secs(120),
        "psql's queries for \\d of one table among 10,000 took {elapsed:?}"
    );
}

#[test]
fn stored_defaults_checks_and_views_read_the_catalog_when_they_need_it() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE customers (id integer PRIMARY KEY); CREATE SEQUENCE customers_id_seq",
    );
    last(
        &mut session,
        "CREATE TABLE d (v integer, t text DEFAULT 'customers'::regclass::text, \
         o text DEFAULT CAST('customers' AS pg_catalog.regclass)::text)",
    );
    last(&mut session, "INSERT INTO d (v) VALUES (1)");
    last(&mut session, "INSERT INTO d (v) VALUES (1 + 1)");
    assert_eq!(
        rows_of(&last(&mut session, "SELECT v, t, o FROM d ORDER BY v")),
        ["1|customers|customers", "2|customers|customers"]
    );
    last(
        &mut session,
        "CREATE TABLE named (n text CHECK (n::regclass::oid > 0))",
    );
    last(&mut session, "INSERT INTO named VALUES ('customers')");
    assert_eq!(
        fails(&mut session, "INSERT INTO named VALUES ('nosuch')")
            .state()
            .code(),
        "42P01"
    );
    last(
        &mut session,
        "CREATE VIEW shown AS SELECT 'customers'::regclass::text AS r",
    );
    assert_eq!(
        rows_of(&last(&mut session, "SELECT r FROM shown")),
        ["customers"]
    );
    last(
        &mut session,
        "CREATE VIEW names AS SELECT relname::text AS r FROM pg_class WHERE relname = 'd'",
    );
    assert_eq!(rows_of(&last(&mut session, "SELECT r FROM names")), ["d"]);
    let refused = fails(
        &mut session,
        "CREATE VIEW typed AS SELECT relname FROM pg_class",
    );
    assert_eq!(refused.state().code(), "0A000");
    assert!(refused.message().contains("type name"), "{refused}");
    last(
        &mut session,
        "CREATE TABLE serial_cast (id bigint DEFAULT nextval(CAST('customers_id_seq' AS regclass)), v integer)",
    );
    let loads = LOADS.with(std::cell::Cell::get);
    last(&mut session, "INSERT INTO serial_cast (v) VALUES (1)");
    last(&mut session, "INSERT INTO serial_cast (v) VALUES (2)");
    assert_eq!(LOADS.with(std::cell::Cell::get), loads);
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT nextval(CAST('customers_id_seq' AS regclass)), \
             nextval(CAST('customers_id_seq' AS pg_catalog.regclass)), \
             currval('customers_id_seq'::\"regclass\")"
        )),
        ["3|4|4"]
    );
    assert_eq!(LOADS.with(std::cell::Cell::get), loads);
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT id, v FROM serial_cast ORDER BY v"
        )),
        ["1|1", "2|2"]
    );
}

#[test]
fn reg_inputs_outputs_and_errors_follow_postgresql_16() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE customers (id integer PRIMARY KEY, note text DEFAULT 'x')",
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT '0'::regclass, 0::regtype, '-'::regnamespace, 0::regrole, '-'::regproc, \
             '-'::regclass::oid, 'customers'::\"regclass\", regclass('customers'), \
             \"regclass\"('customers'), pg_catalog.regtype('int4')"
        )),
        ["-|-|-|-|-|0|customers|customers|customers|integer"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT 'character varying(10)'::regtype, 'varchar(10)[]'::regtype, \
             'numeric(12,2)'::regtype, 'timestamp(3) with time zone'::regtype, \
             'time(2)'::regtype, 'float(10)'::regtype, 'float(40)'::regtype, \
             'interval year to month'::regtype, 'pg_catalog.varchar(10)'::regtype, \
             'char(2)'::regtype, 'INT4'::regtype, 'int4[]'::regtype"
        )),
        [
            "character varying|character varying[]|numeric|timestamp with time zone|time without time zone|real|double precision|interval|character varying|character|integer|integer[]"
        ]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT 'double precision[3]'::regtype, 'int4[3]'::regtype, 'int4 [ 3 ] [ ]'::regtype, \
             'varchar(10)[3]'::regtype, 'numeric(5,6)'::regtype, '02353'::regclass, \
             '00000000000000000000000000000002353'::regclass, '027'::regtype, '010'::oid, \
             '0x1F'::oid, '-2147483648'::oid, 'customers'::regclass::regclass"
        )),
        [
            "double precision[]|integer[]|integer[]|character varying[]|numeric|pg_class|pg_class|integer|8|31|2147483648|customers"
        ]
    );
    for (sql, state, message) in [
        (
            "SELECT 'a.b.c.d'::regclass",
            "42601",
            "improper relation name (too many dotted names): a.b.c.d",
        ),
        (
            "SELECT 'a.b.c'::regclass",
            "0A000",
            "cross-database references are not implemented: \"a.b.c\"",
        ),
        (
            "SELECT 'a.b.c.d'::regtype",
            "42601",
            "improper qualified name (too many dotted names): a.b.c.d",
        ),
        ("SELECT 'a.b'::regnamespace", "42602", "invalid name syntax"),
        (
            "SELECT '99999999999'::regclass",
            "22003",
            "value \"99999999999\" is out of range for type oid",
        ),
        (
            "SELECT 'int4(10)'::regtype",
            "42601",
            "type modifier is not allowed for type \"int4\"",
        ),
        (
            "SELECT 'nosuch(10)'::regtype",
            "42704",
            "type \"nosuch\" does not exist",
        ),
        (
            "SELECT 'varchar(x)'::regtype",
            "42601",
            "syntax error at or near \"x\"",
        ),
        (
            "SELECT nextval('customers'::regclass)",
            "42809",
            "\"customers\" is not a sequence",
        ),
        (
            "SELECT currval('customers')",
            "42809",
            "\"customers\" is not a sequence",
        ),
        (
            "CREATE TABLE wrong (id bigint DEFAULT nextval('customers'::regclass))",
            "42809",
            "\"customers\" is not a sequence",
        ),
        (
            "SELECT nextval('nosuch'::regclass)",
            "42P01",
            "relation \"nosuch\" does not exist",
        ),
        (
            "SELECT nextval('customers_pkey')",
            "42809",
            "\"customers_pkey\" is not a sequence",
        ),
        (
            "SELECT nextval('pg_class')",
            "42809",
            "\"pg_class\" is not a sequence",
        ),
        (
            "SELECT setval('pg_catalog.pg_class', 1)",
            "42809",
            "\"pg_class\" is not a sequence",
        ),
        (
            "SELECT 'pg_class'::regclass::regtype",
            "42846",
            "cannot cast type regclass to regtype",
        ),
        (
            "SELECT 'integer'::regtype::regclass",
            "42846",
            "cannot cast type regtype to regclass",
        ),
        (
            "SELECT 'numeric(1,2,3)'::regtype",
            "22023",
            "invalid NUMERIC type modifier",
        ),
        (
            "SELECT 'numeric(0)'::regtype",
            "22023",
            "NUMERIC precision 0 must be between 1 and 1000",
        ),
        (
            "SELECT 'numeric(5,1001)'::regtype",
            "22023",
            "NUMERIC scale 1001 must be between -1000 and 1000",
        ),
        (
            "SELECT 'numeric(99999999999)'::regtype",
            "22003",
            "value \"99999999999\" is out of range for type integer",
        ),
        (
            "SELECT 'varchar(0)'::regtype",
            "22023",
            "length for type varchar must be at least 1",
        ),
        (
            "SELECT 'character(0)'::regtype",
            "22023",
            "length for type char must be at least 1",
        ),
        (
            "SELECT 'varchar(10485761)'::regtype",
            "22023",
            "length for type varchar cannot exceed 10485760",
        ),
        (
            "SELECT 'varchar(1,2)'::regtype",
            "42601",
            "syntax error at or near \",\"",
        ),
        (
            "SELECT 'float(54)'::regtype",
            "22023",
            "precision for type float must be less than 54 bits",
        ),
        (
            "SELECT 'float(0)'::regtype",
            "22023",
            "precision for type float must be at least 1 bit",
        ),
        (
            "SELECT 'int4[]['::regtype",
            "42601",
            "syntax error at end of input",
        ),
        (
            "SELECT 'int4[]x'::regtype",
            "42601",
            "syntax error at or near \"x\"",
        ),
        (
            "SELECT 'int4[-1]'::regtype",
            "42601",
            "syntax error at or near \"-\"",
        ),
        (
            "SELECT ' 23 '::regtype",
            "42601",
            "syntax error at or near \"23\"",
        ),
        (
            "SELECT '23x'::regtype",
            "42601",
            "trailing junk after numeric literal at or near \"23x\"",
        ),
        (
            "SELECT '00000000000000000000001259'::regclass",
            "22P02",
            "invalid input syntax for type oid: \"00000000000000000000001259\"",
        ),
        (
            "SELECT ' 1259 '::regclass",
            "42P01",
            "relation \"1259\" does not exist",
        ),
        (
            "SELECT '-1'::regclass",
            "42P01",
            "relation \"-1\" does not exist",
        ),
        (
            "SELECT '08'::oid",
            "22P02",
            "invalid input syntax for type oid: \"08\"",
        ),
        (
            "SELECT '0x'::oid",
            "22P02",
            "invalid input syntax for type oid: \"0x\"",
        ),
        (
            "SELECT '040000000000'::oid",
            "22003",
            "value \"040000000000\" is out of range for type oid",
        ),
        (
            "SELECT pg_get_expr('abc', 1259)",
            "0A000",
            "cannot accept a value of type pg_node_tree",
        ),
        (
            "SELECT 'abc'::pg_node_tree",
            "0A000",
            "cannot accept a value of type pg_node_tree",
        ),
        (
            "SELECT pg_get_expr('abc'::text, 1259)",
            "42883",
            "function pg_get_expr(text, integer) does not exist",
        ),
        (
            "SELECT pg_get_expr(adbin::text, adrelid) FROM pg_attrdef",
            "42883",
            "function pg_get_expr(text, oid) does not exist",
        ),
    ] {
        let error = fails(&mut session, sql);
        assert_eq!(
            (error.state().code(), error.message()),
            (state, message),
            "{sql}"
        );
    }
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT pg_get_expr(NULL, 1259) IS NULL"
        )),
        ["t"]
    );
}

#[test]
fn changing_a_catalog_relation_is_refused_as_postgresql_refuses_it() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    for sql in [
        "DROP TABLE pg_class",
        "DROP TABLE IF EXISTS pg_catalog.pg_class",
        "ALTER TABLE pg_class ADD COLUMN x integer",
        "COMMENT ON TABLE pg_class IS 'x'",
        "COMMENT ON COLUMN pg_class.relname IS 'x'",
        "CREATE INDEX ON pg_class (relname)",
        "DROP VIEW pg_roles",
    ] {
        let error = fails(&mut session, sql);
        assert_eq!(error.state().code(), "42501", "{sql}");
        assert!(
            error.message().ends_with("is a system catalog"),
            "{sql}: {error}"
        );
    }
    last(&mut session, "CREATE TABLE public.pg_class (a integer)");
    last(&mut session, "DROP TABLE public.pg_class");
}

#[test]
fn client_driver_catalog_functions_settings_and_subscripts_answer() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(&mut session, "CREATE SCHEMA app");
    last(
        &mut session,
        "CREATE TABLE app.orders (id serial PRIMARY KEY, note text)",
    );
    last(&mut session, "CREATE TABLE plain (id integer)");
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT pg_get_serial_sequence('app.orders', 'id'), \
             pg_get_serial_sequence('app.orders', 'note'), pg_get_serial_sequence('plain', 'id')"
        )),
        ["app.orders_id_seq|NULL|NULL"]
    );
    assert_eq!(
        fails(&mut session, "SELECT pg_get_serial_sequence('nope', 'id')")
            .state()
            .code(),
        "42P01"
    );
    assert_eq!(
        fails(
            &mut session,
            "SELECT pg_get_serial_sequence('plain', 'nope')"
        )
        .state()
        .code(),
        "42703"
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT to_regclass('app.orders') IS NOT NULL, to_regclass('nope'), \
             to_regtype('integer'), to_regtype('nope')"
        )),
        ["t|NULL|integer|NULL"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT to_regnamespace('app'), to_regnamespace('nope'), to_regproc('nope'), to_regrole('nobody'), \
             inet_server_addr(), array_to_json(ARRAY[1, 2])::text, length(timeofday()) > 20"
        )),
        ["app|NULL|NULL|NULL|NULL|[1,2]|t"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT setting, context FROM pg_catalog.pg_settings WHERE name = 'max_index_keys'"
        )),
        ["32|internal"]
    );
    assert_eq!(rows_of(&last(&mut session, "SHOW max_index_keys")), ["32"]);
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT (SELECT count(*) FROM pg_opclass), (SELECT count(*) FROM pg_enum), \
             (SELECT relkind FROM pg_class WHERE relname = 'pg_settings')"
        )),
        ["0|0|v"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT s FROM generate_subscripts('{7,8,9}'::int[], 1) s"
        )),
        ["1", "2", "3"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT s FROM generate_subscripts('3 4'::int2vector, 1, true) s"
        )),
        ["1", "0"]
    );
}

#[test]
fn array_types_name_array_in_as_their_input_function() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT typname, typinput = 'pg_catalog.array_in'::regproc, typinput::text \
             FROM pg_type WHERE oid IN (23, 1007) ORDER BY oid"
        )),
        ["int4|f|-", "_int4|t|array_in"]
    );
    assert_eq!(
        rows_of(&last(&mut session, "SELECT 'array_in'::regproc::oid")),
        ["750"]
    );
    assert_eq!(
        fails(&mut session, "SELECT 'no_such_function'::regproc")
            .state()
            .code(),
        "42883"
    );
}

#[test]
fn npgsql_loads_every_type_with_arrays_found_by_their_receive_function() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    let outputs = match run(
        &mut session,
        include_str!("../../../eggdb/tests/data/npgsql/load-types.sql"),
    ) {
        Ok(outputs) => outputs,
        Err(error) => panic!("Npgsql's type-loading queries failed: {error}"),
    };
    assert_eq!(outputs.len(), 4, "{outputs:?}");
    assert!(outputs[0].contains("PostgreSQL 16"), "{}", outputs[0]);
    let types = rows_of(&outputs[1]);
    for expected in [
        "pg_catalog|16|bool|b|f|NULL",
        "pg_catalog|23|int4|b|f|NULL",
        "pg_catalog|25|text|b|f|NULL",
        "pg_catalog|1007|_int4|a|f|23",
        "pg_catalog|1009|_text|a|f|25",
    ] {
        assert!(types.contains(&expected), "{expected} in {types:?}");
    }
    let first_array = types
        .iter()
        .position(|row| row.split('|').nth(3) == Some("a"))
        .expect("an array type");
    assert!(
        types[first_array..]
            .iter()
            .all(|row| row.split('|').nth(3) == Some("a")),
        "{types:?}"
    );
    assert!(rows_of(&outputs[2]).is_empty(), "{}", outputs[2]);
    assert!(rows_of(&outputs[3]).is_empty(), "{}", outputs[3]);
}

#[test]
fn array_types_name_their_receive_function_in_pg_proc() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT t.typname, p.proname, p.pronargs, p.prorettype \
             FROM pg_type t JOIN pg_proc p ON p.oid = t.typreceive \
             WHERE t.oid IN (23, 1007) ORDER BY t.oid"
        )),
        ["_int4|array_recv|3|2277"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT typoutput::text, typsend::text FROM pg_type WHERE oid = 1009"
        )),
        ["array_out|array_send"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT (SELECT count(*) FROM pg_range), (SELECT count(*) FROM pg_proc)"
        )),
        ["6|3398"]
    );
}

const SEQUENCE_OWNER_QUERY: &str = "SELECT pg_catalog.quote_ident(nspname) || '.' ||
   pg_catalog.quote_ident(relname) || '.' ||
   pg_catalog.quote_ident(attname),
   d.deptype
FROM pg_catalog.pg_class c
INNER JOIN pg_catalog.pg_depend d ON c.oid=d.refobjid
INNER JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
INNER JOIN pg_catalog.pg_attribute a ON (
 a.attrelid=c.oid AND
 a.attnum=d.refobjsubid)
WHERE d.classid='pg_catalog.pg_class'::pg_catalog.regclass
 AND d.refclassid='pg_catalog.pg_class'::pg_catalog.regclass
 AND d.objid='TABLE'::regclass
 AND d.deptype IN ('a', 'i')";

const INDEX_FOOTER_QUERY: &str = "SELECT i.indisunique, i.indisprimary, a.amname, c2.relname
FROM pg_catalog.pg_index i, pg_catalog.pg_class c, pg_catalog.pg_class c2, pg_catalog.pg_am a
WHERE i.indexrelid = c.oid AND c.oid = 'TABLE'::regclass AND c.relam = a.oid AND i.indrelid = c2.oid";

#[test]
fn index_methods_orders_unique_indexes_and_identities_show_as_postgresql_16_shows_them() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE tickets (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, code text NOT NULL, \
         priority integer, opened timestamptz NOT NULL, closed timestamptz); \
         CREATE TABLE visits (id bigint NOT NULL, page text NOT NULL, seen timestamptz); \
         ALTER TABLE visits ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY ( \
           SEQUENCE NAME public.visits_id_seq START WITH 1 INCREMENT BY 1 NO MINVALUE NO MAXVALUE CACHE 1); \
         ALTER TABLE ONLY visits ADD CONSTRAINT visits_pkey PRIMARY KEY (id); \
         CREATE SEQUENCE notes_id_seq; \
         CREATE TABLE notes (id integer NOT NULL DEFAULT nextval('notes_id_seq'::regclass), body text); \
         ALTER SEQUENCE notes_id_seq OWNED BY notes.id; \
         CREATE UNIQUE INDEX tickets_code_idx ON tickets USING btree (code); \
         CREATE INDEX tickets_opened_idx ON tickets USING btree (opened DESC); \
         CREATE INDEX tickets_priority_idx ON tickets USING btree (priority NULLS FIRST, closed DESC NULLS LAST); \
         CREATE INDEX visits_page_idx ON visits USING hash (page)",
    );
    assert_eq!(
        rows_of(&last(&mut session, &for_table(INDEX_QUERY, "tickets"))),
        [
            "tickets_pkey|t|t|f|t|CREATE UNIQUE INDEX tickets_pkey ON tickets USING btree (id)|PRIMARY KEY (id)|p|f|f|f|0",
            "tickets_code_idx|f|t|f|t|CREATE UNIQUE INDEX tickets_code_idx ON tickets USING btree (code)|NULL|NULL|NULL|NULL|f|0",
            "tickets_opened_idx|f|f|f|t|CREATE INDEX tickets_opened_idx ON tickets USING btree (opened DESC)|NULL|NULL|NULL|NULL|f|0",
            "tickets_priority_idx|f|f|f|t|CREATE INDEX tickets_priority_idx ON tickets USING btree (priority NULLS FIRST, closed DESC NULLS LAST)|NULL|NULL|NULL|NULL|f|0",
        ]
    );
    assert_eq!(
        rows_of(&last(&mut session, &for_table(INDEX_QUERY, "visits"))),
        [
            "visits_pkey|t|t|f|t|CREATE UNIQUE INDEX visits_pkey ON visits USING btree (id)|PRIMARY KEY (id)|p|f|f|f|0",
            "visits_page_idx|f|f|f|t|CREATE INDEX visits_page_idx ON visits USING hash (page)|NULL|NULL|NULL|NULL|f|0",
        ]
    );
    assert_eq!(
        rows_of(&last(&mut session, &for_table(COLUMN_QUERY, "tickets"))),
        [
            "id|integer|NULL|t|NULL|a|",
            "code|text|NULL|t|NULL||",
            "priority|integer|NULL|f|NULL||",
            "opened|timestamp with time zone|NULL|t|NULL||",
            "closed|timestamp with time zone|NULL|f|NULL||",
        ]
    );
    assert_eq!(
        rows_of(&last(&mut session, &for_table(COLUMN_QUERY, "visits"))),
        [
            "id|bigint|NULL|t|NULL|d|",
            "page|text|NULL|t|NULL||",
            "seen|timestamp with time zone|NULL|f|NULL||",
        ]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT indexrelid::regclass::text, indoption FROM pg_index \
             WHERE indrelid = 'tickets'::regclass ORDER BY 1"
        )),
        [
            "tickets_code_idx|0",
            "tickets_opened_idx|3",
            "tickets_pkey|0",
            "tickets_priority_idx|2 1",
        ]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            &for_table(INDEX_FOOTER_QUERY, "tickets_code_idx")
        )),
        ["t|f|btree|tickets"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            &for_table(INDEX_FOOTER_QUERY, "visits_page_idx")
        )),
        ["f|f|hash|visits"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), \
             pg_catalog.pg_get_indexdef(a.attrelid, a.attnum, TRUE) \
             FROM pg_catalog.pg_attribute a WHERE a.attrelid = 'visits_page_idx'::regclass"
        )),
        ["page|integer|page"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            &for_table(SEQUENCE_OWNER_QUERY, "visits_id_seq")
        )),
        ["public.visits.id|i"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            &for_table(SEQUENCE_OWNER_QUERY, "notes_id_seq")
        )),
        ["public.notes.id|a"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT conname, contype FROM pg_constraint \
             WHERE conrelid IN ('tickets'::regclass, 'visits'::regclass) ORDER BY 1"
        )),
        ["tickets_id_not_null|n", "tickets_pkey|p", "visits_id_not_null|n", "visits_pkey|p"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT count(*) FROM pg_attrdef WHERE adrelid = 'visits'::regclass"
        )),
        ["0"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT table_name, column_name, column_default, is_identity, identity_generation, \
             identity_start, identity_increment, identity_maximum, identity_minimum, identity_cycle \
             FROM information_schema.columns WHERE table_schema = 'public' AND column_name = 'id' \
             ORDER BY table_name"
        )),
        [
            "notes|id|nextval('notes_id_seq'::regclass)|NO|NULL|NULL|NULL|NULL|NULL|NO",
            "tickets|id|NULL|YES|ALWAYS|1|1|2147483647|1|NO",
            "visits|id|NULL|YES|BY DEFAULT|1|1|9223372036854775807|1|NO",
        ]
    );
}

#[test]
fn unique_indexes_are_not_constraints_and_identity_defaults_stay_put() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE t (id integer NOT NULL, code text, n integer); \
         ALTER TABLE t ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY; \
         CREATE UNIQUE INDEX t_code_idx ON t (code); \
         ALTER TABLE t ADD CONSTRAINT t_n_key UNIQUE (n)",
    );
    let missing = fails(&mut session, "ALTER TABLE t DROP CONSTRAINT t_code_idx");
    assert_eq!(missing.state().code(), "42704");
    assert_eq!(
        missing.message(),
        "constraint \"t_code_idx\" of relation \"t\" does not exist"
    );
    let refused = fails(&mut session, "ALTER TABLE t ALTER COLUMN id SET DEFAULT 5");
    assert_eq!(refused.state().code(), "42601");
    assert_eq!(
        refused.message(),
        "column \"id\" of relation \"t\" is an identity column"
    );
    assert_eq!(refused.hint(), None);
    let refused = fails(&mut session, "ALTER TABLE t ALTER COLUMN id DROP DEFAULT");
    assert_eq!(
        refused.hint(),
        Some("Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.")
    );
    let twice = fails(
        &mut session,
        "ALTER TABLE t ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY",
    );
    assert_eq!(
        twice.message(),
        "column \"id\" of relation \"t\" is already an identity column"
    );
    let given = fails(&mut session, "INSERT INTO t (id, code) VALUES (7, 'a')");
    assert_eq!(given.state().code(), "428C9");
    assert_eq!(
        given.message(),
        "cannot insert a non-DEFAULT value into column \"id\""
    );
    assert_eq!(
        given.detail(),
        Some("Column \"id\" is an identity column defined as GENERATED ALWAYS.")
    );
    assert_eq!(
        given.hint(),
        Some("Use OVERRIDING SYSTEM VALUE to override.")
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "INSERT INTO t (id, code) VALUES (DEFAULT, 'a') RETURNING id"
        )),
        ["1"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "INSERT INTO t (id, code) OVERRIDING USER VALUE VALUES (70, 'b') RETURNING id"
        )),
        ["2"]
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "INSERT INTO t (id, code) OVERRIDING SYSTEM VALUE VALUES (70, 'c') RETURNING id"
        )),
        ["70"]
    );
    let updated = fails(&mut session, "UPDATE t SET id = 9 WHERE code = 'a'");
    assert_eq!(updated.state().code(), "428C9");
    assert_eq!(
        updated.message(),
        "column \"id\" can only be updated to DEFAULT"
    );
    let selected = fails(&mut session, "INSERT INTO t (id, code) SELECT 8, 'd'");
    assert_eq!(selected.state().code(), "428C9");
    let duplicate = fails(&mut session, "INSERT INTO t (code) VALUES ('a')");
    assert_eq!(duplicate.state().code(), "23505");
    last(&mut session, "ALTER TABLE t DROP CONSTRAINT t_n_key");
    last(&mut session, "DROP INDEX t_code_idx");
    last(&mut session, "INSERT INTO t (code) VALUES ('a')");
}

#[test]
fn administration_tools_find_their_statistics_views_extensions_and_functions() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    run(
        &mut session,
        "CREATE TABLE items (id integer PRIMARY KEY, name text)",
    )
    .unwrap();
    assert!(
        last(
            &mut session,
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active'"
        )
        .contains('1')
    );
    assert!(last(&mut session, "SELECT datname FROM pg_stat_database").contains("shapes"));
    assert!(last(&mut session, "SELECT extname, extversion FROM pg_extension").contains("plpgsql"));
    assert!(last(&mut session, "SELECT has_database_privilege(current_database(), 'CREATE'), has_table_privilege('items', 'SELECT'), has_schema_privilege('public', 'USAGE')").contains('t'));
    assert!(last(&mut session, "SELECT pg_is_in_recovery()").contains('f'));
    assert!(last(&mut session, "SELECT pg_size_pretty(10240::bigint)").contains("10 kB"));
    for relation in [
        "pg_locks",
        "pg_prepared_xacts",
        "pg_event_trigger",
        "pg_foreign_data_wrapper",
        "pg_foreign_server",
        "pg_foreign_table",
        "pg_user_mapping",
        "pg_cast",
        "pg_aggregate",
        "pg_operator",
        "pg_shdescription",
        "pg_replication_slots",
        "pg_stat_replication",
        "pg_partitioned_table",
        "pg_subscription",
        "pg_stat_user_tables",
        "pg_stat_user_indexes",
        "pg_ts_config",
        "pg_ts_dict",
        "pg_ts_parser",
        "pg_ts_template",
        "pg_conversion",
        "pg_opfamily",
    ] {
        run(
            &mut session,
            &format!("SELECT * FROM pg_catalog.{relation}"),
        )
        .unwrap_or_else(|error| panic!("{relation}: {error:?}"));
    }
    assert!(last(&mut session, "SELECT usename, usesuper FROM pg_user").contains('t'));
    assert!(
        last(
            &mut session,
            "SELECT count(*) FROM pg_class WHERE relname = 'pg_stat_activity' AND relkind = 'v'"
        )
        .contains('1')
    );
}

#[test]
fn a_sequence_reads_as_the_one_row_relation_pg_dump_selects() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(&mut session, "CREATE SEQUENCE s START 5 INCREMENT 2");
    assert_eq!(
        last(&mut session, "SELECT * FROM s"),
        "last_value|log_cnt|is_called\n5|0|f\nSELECT 1"
    );
    last(&mut session, "SELECT nextval('s')");
    last(&mut session, "SELECT nextval('s')");
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT last_value, log_cnt, is_called FROM public.s"
        )),
        ["7|0|t"]
    );
    last(&mut session, "SELECT setval('s', 42, false)");
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT x.last_value, x.is_called FROM s AS x"
        )),
        ["42|f"]
    );
    last(&mut session, "CREATE SCHEMA app");
    last(&mut session, "CREATE SEQUENCE app.counter");
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT last_value, is_called FROM app.counter"
        )),
        ["1|f"]
    );
    assert_eq!(
        fails(&mut session, "SELECT last_value FROM no_such_sequence")
            .state()
            .code(),
        "42P01"
    );
}

#[test]
fn an_identity_columns_sequence_reads_as_a_relation_that_setval_round_trips() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE tickets (id integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, code text)",
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT last_value, is_called FROM tickets_id_seq"
        )),
        ["1|f"]
    );
    last(&mut session, "SELECT setval('tickets_id_seq', 1, false)");
    last(
        &mut session,
        "INSERT INTO tickets (code) VALUES ('a'), ('b')",
    );
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT last_value, is_called FROM tickets_id_seq"
        )),
        ["2|t"]
    );
    last(&mut session, "SELECT setval('tickets_id_seq', 2, true)");
}

#[test]
fn pg_sequences_lists_every_sequence_with_postgresql_columns() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE SEQUENCE s START 5 INCREMENT 2 CACHE 3",
    );
    last(&mut session, "CREATE SEQUENCE small AS smallint CYCLE");
    assert_eq!(
        last(
            &mut session,
            "SELECT schemaname, sequencename, data_type, start_value, min_value, max_value, \
             increment_by, cycle, cache_size, last_value FROM pg_sequences ORDER BY sequencename"
        ),
        "schemaname|sequencename|data_type|start_value|min_value|max_value|increment_by|cycle|cache_size|last_value\n\
         public|s|bigint|5|1|9223372036854775807|2|f|3|NULL\n\
         public|small|smallint|1|1|32767|1|t|1|NULL\n\
         SELECT 2"
    );
    last(&mut session, "SELECT nextval('s')");
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT last_value FROM pg_catalog.pg_sequences WHERE sequencename = 's'"
        )),
        ["5"]
    );
    assert!(
        last(
            &mut session,
            "SELECT count(*) FROM pg_class WHERE relname = 'pg_sequences' AND relkind = 'v'"
        )
        .contains('1')
    );
}

#[test]
fn catalog_functions_are_recognised_in_any_case_and_ordinary_words_are_not() {
    let mentions = |sql: &str| {
        let tokens = crate::lexer::tokenize(sql).unwrap();
        super::mentions_catalog(&tokens)
    };
    for function in [
        "has_table_privilege",
        "PG_HAS_ROLE",
        "To_RegClass",
        "regtype",
        "Obj_Description",
        "COL_DESCRIPTION",
        "pg_get_viewdef",
    ] {
        assert!(mentions(&format!("SELECT {function}('x')")), "{function}");
    }
    for ordinary in [
        "SELECT name, score FROM people WHERE id = 7",
        "SELECT has_privileges, pg, total FROM orders",
        "SELECT nextval('s')",
    ] {
        assert!(!mentions(ordinary), "{ordinary}");
    }
}

#[test]
fn every_pg_catalog_relation_name_starts_with_the_prefix_lookups_test_first() {
    let names = super::CatalogRelation::IN_PG_CATALOG
        .into_iter()
        .map(super::CatalogRelation::name)
        .chain(super::monitoring::MonitoringRelation::ALL.map(|relation| relation.name()))
        .chain(super::server_relations::ServerRelation::every().map(|relation| relation.name()));
    for name in names {
        assert!(name.starts_with(super::CATALOG_NAME_PREFIX), "{name}");
        assert!(
            super::CatalogRelation::named_in(crate::schemas::CATALOG_SCHEMA, name).is_some(),
            "{name}"
        );
    }
}

#[test]
fn a_materialized_view_is_relkind_m_and_a_table_stays_r() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(&mut session, "CREATE TABLE orders (id integer PRIMARY KEY, total integer)");
    last(
        &mut session,
        "CREATE MATERIALIZED VIEW order_totals AS SELECT sum(total) AS total FROM orders",
    );
    let kinds = last(
        &mut session,
        "SELECT relname, relkind FROM pg_class WHERE relname IN ('orders', 'order_totals') ORDER BY relname",
    );
    assert_eq!(rows_of(&kinds), ["order_totals|m", "orders|r"]);
}

#[test]
fn pg_cast_lists_the_built_in_casts_with_their_contexts() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    assert!(
        last(
            &mut session,
            "SELECT castcontext FROM pg_cast WHERE castsource = 'integer'::regtype AND casttarget = 'bigint'::regtype"
        )
        .contains('i')
    );
    assert!(
        last(
            &mut session,
            "SELECT castcontext, castmethod FROM pg_cast WHERE castsource = 'bigint'::regtype AND casttarget = 'integer'::regtype"
        )
        .contains("a|f")
    );
    assert!(
        last(
            &mut session,
            "SELECT castmethod FROM pg_cast WHERE castsource = 'text'::regtype AND casttarget = 'character varying'::regtype"
        )
        .contains('b')
    );
    assert!(last(&mut session, "SELECT count(DISTINCT oid) = count(*) FROM pg_cast").contains('t'));
}

#[test]
fn renaming_a_table_keeps_the_oids_of_the_table_its_indexes_and_its_identity() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(
        &mut session,
        "CREATE TABLE ledger (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, code text)",
    );
    last(&mut session, "CREATE INDEX ledger_code ON ledger (code)");
    let query = "SELECT c.oid FROM pg_class c WHERE c.oid = 'TABLE'::regclass OR c.oid IN (SELECT indexrelid FROM pg_index WHERE indrelid = 'TABLE'::regclass) OR c.oid = pg_get_serial_sequence('TABLE', 'id')::regclass ORDER BY c.oid";
    let before = last(&mut session, &for_table(query, "ledger"));
    assert_eq!(rows_of(&before).len(), 4);
    last(&mut session, "ALTER TABLE ledger RENAME TO journal");
    let after = last(&mut session, &for_table(query, "journal"));
    assert_eq!(rows_of(&after), rows_of(&before));
}

#[test]
fn user_tables_answer_tableoid_ctid_xmin_and_the_other_system_columns() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(&mut session, "CREATE TABLE notes (body text)");
    last(&mut session, "INSERT INTO notes VALUES ('a'), ('b')");
    assert!(
        last(
            &mut session,
            "SELECT tableoid = 'notes'::regclass FROM notes LIMIT 1"
        )
        .contains('t')
    );
    let tuples = last(&mut session, "SELECT ctid FROM notes ORDER BY body");
    assert_eq!(rows_of(&tuples), ["(0,1)", "(0,2)"]);
    assert!(last(&mut session, "SELECT body FROM notes n WHERE n.ctid = '(0,2)'").contains('b'));
    let before = last(&mut session, "SELECT xmin FROM notes WHERE body = 'a'");
    last(&mut session, "UPDATE notes SET body = 'c' WHERE body = 'a'");
    let after = last(&mut session, "SELECT xmin FROM notes WHERE body = 'c'");
    assert_ne!(rows_of(&before), rows_of(&after));
    assert_eq!(
        rows_of(&last(
            &mut session,
            "SELECT xmax, cmin, cmax FROM notes WHERE body = 'b'"
        )),
        ["0|0|0"]
    );
    let star = last(&mut session, "SELECT * FROM notes WHERE xmin <> 0 ORDER BY body");
    assert_eq!(rows_of(&star), ["b", "c"]);
    assert!(last(&mut session, "SELECT pg_typeof(ctid), pg_typeof(xmin), pg_typeof(cmin) FROM notes LIMIT 1").contains("tid|xid|cid"));
}

#[test]
fn update_and_delete_use_xmin_as_a_concurrency_token_as_npgsql_does() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(&mut session, "CREATE TABLE blogs (id integer PRIMARY KEY, title text)");
    last(&mut session, "INSERT INTO blogs VALUES (1, 'first')");
    let token = last(&mut session, "SELECT xmin FROM blogs WHERE id = 1");
    let token = rows_of(&token)[0].to_owned();
    let updated = last(
        &mut session,
        &format!("UPDATE blogs SET title = 'second' WHERE id = 1 AND xmin = {token} RETURNING xmin"),
    );
    let new_token = rows_of(&updated)[0].to_owned();
    assert_ne!(new_token, token);
    let current = last(&mut session, "SELECT xmin FROM blogs WHERE id = 1");
    assert_eq!(rows_of(&current), [new_token.as_str()]);
    let stale = last(
        &mut session,
        &format!("UPDATE blogs SET title = 'third' WHERE id = 1 AND xmin = {token} RETURNING id"),
    );
    assert!(rows_of(&stale).is_empty());
    let deleted = last(
        &mut session,
        &format!("DELETE FROM blogs WHERE id = 1 AND xmin = {new_token} RETURNING tableoid = 'blogs'::regclass"),
    );
    assert_eq!(rows_of(&deleted), ["t"]);
}

#[test]
fn composite_types_and_tables_link_their_pg_type_and_pg_class_rows() {
    let store = MemoryStore::default();
    let mut session = session(&store);
    last(&mut session, "CREATE TYPE address AS (street text, zip integer)");
    last(&mut session, "CREATE TABLE customers (id integer, home address)");
    let composite = last(
        &mut session,
        "SELECT c.relkind, c.relnatts, c.reltype = t.oid FROM pg_type t JOIN pg_class c ON c.oid = t.typrelid WHERE t.typname = 'address'",
    );
    assert_eq!(rows_of(&composite), ["c|2|t"]);
    let fields = last(
        &mut session,
        "SELECT a.attname, format_type(a.atttypid, a.atttypmod) FROM pg_type t JOIN pg_attribute a ON a.attrelid = t.typrelid WHERE t.typname = 'address' ORDER BY a.attnum",
    );
    assert_eq!(rows_of(&fields), ["street|text", "zip|integer"]);
    let row_type = last(
        &mut session,
        "SELECT t.typtype, t.typrelid = 'customers'::regclass FROM pg_class c JOIN pg_type t ON t.oid = c.reltype WHERE c.relname = 'customers'",
    );
    assert_eq!(rows_of(&row_type), ["c|t"]);
    let free_standing = last(
        &mut session,
        "SELECT t.typname FROM pg_type t LEFT JOIN pg_class c ON c.oid = t.typrelid WHERE t.typtype = 'c' AND c.relkind = 'c'",
    );
    assert_eq!(rows_of(&free_standing), ["address"]);
    assert!(last(&mut session, "SELECT count(DISTINCT oid) = count(*) FROM pg_type").contains('t'));
}
