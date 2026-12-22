use crate::memory_store::MemoryStore;
use crate::tests::render;
use crate::Session;

fn last(session: &mut Session<'_>, sql: &str) -> String {
    let mut outputs = Vec::new();
    session
        .execute(sql, &mut |result| outputs.push(render(&result)))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    outputs.pop().unwrap_or_default()
}

#[test]
fn gin_gist_spgist_and_brin_indexes_are_created_kept_and_answer_queries_like_none() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    last(
        &mut session,
        "CREATE TABLE docs (id integer PRIMARY KEY, tags text[], body tsvector, data jsonb, spot point);
         CREATE INDEX docs_tags ON docs USING gin (tags);
         CREATE INDEX docs_body ON docs USING GIN (body);
         CREATE INDEX docs_data ON docs USING gin (data jsonb_path_ops) WITH (fastupdate = off);
         CREATE INDEX docs_spot ON docs USING gist (spot);
         CREATE INDEX docs_id ON docs USING brin (id) WITH (pages_per_range = 32);
         INSERT INTO docs VALUES (1, ARRAY['a', 'b'], 'fat cat', '{\"k\": 1}', '(1,1)'),
                                 (2, ARRAY['c'], 'lazy dog', '{\"k\": 2}', '(5,5)')",
    );
    assert_eq!(
        last(&mut session, "SELECT id FROM docs WHERE tags @> ARRAY['b'] AND id >= 1 ORDER BY id"),
        "id\n1\nSELECT 1"
    );
    last(&mut session, "UPDATE docs SET tags = ARRAY['b'] WHERE id = 2; DELETE FROM docs WHERE id = 1");
    assert_eq!(
        last(&mut session, "SELECT id FROM docs WHERE tags @> ARRAY['b'] ORDER BY id"),
        "id\n2\nSELECT 1"
    );
    assert_eq!(
        last(
            &mut session,
            "SELECT am.amname FROM pg_class c JOIN pg_am am ON am.oid = c.relam WHERE c.relname IN ('docs_tags', 'docs_spot', 'docs_id') ORDER BY c.relname"
        ),
        "amname\nbrin\ngist\ngin\nSELECT 3"
    );
    let refused = session.execute("CREATE UNIQUE INDEX docs_unique ON docs USING gin (tags)", &mut |_| {}).unwrap_err();
    assert_eq!(refused.state().code(), "0A000");
}

const WORDS: [&str; 12] = [
    "Alpha", "beta", "Gamma ray", "delta-wing", "epsilon", "zeta function", "étude", "Θήτα", "iota", "kappa", "lambda calculus", "100% wool",
];

fn filled<'s>(store: &'s MemoryStore, indexed: bool) -> Session<'s> {
    let mut session = Session::new(store);
    last(
        &mut session,
        "CREATE TABLE things (id integer PRIMARY KEY, name text, tags text[], numbers integer[], body tsvector, data jsonb)",
    );
    let indexes = "CREATE INDEX things_name ON things USING gin (name gin_trgm_ops);
         CREATE INDEX things_tags ON things USING gin (tags, numbers);
         CREATE INDEX things_body ON things USING gist (body);
         CREATE INDEX things_data ON things USING gin (data);
         CREATE INDEX things_paths ON things USING gin (data jsonb_path_ops)";
    for id in 0..240 {
        if indexed && id == 120 {
            last(&mut session, indexes);
        }
        let (one, two) = (WORDS[id % 12], WORDS[(id * 7 + id / 12) % 12]);
        last(
            &mut session,
            &format!(
                "INSERT INTO things VALUES ({id}, {}, ARRAY['{one}', '{two}', NULL], ARRAY[{}, {}], to_tsvector('{one} {two}'), \
                 '{{\"kind\": \"{one}\", \"size\": {}.0, \"parts\": [{{\"name\": \"{two}\"}}, \"{one}\", {id}]}}')",
                if id % 17 == 0 { "NULL".to_owned() } else { format!("'{one} {two} {id}'") },
                id % 5,
                id % 7,
                id % 9
            ),
        );
    }
    last(
        &mut session,
        "UPDATE things SET name = 'renamed ' || id, tags = ARRAY['moved'], data = '{\"kind\": null}' WHERE id % 10 = 3; DELETE FROM things WHERE id % 10 = 4",
    );
    session
}

#[test]
fn inverted_indexes_answer_as_a_scan_does() {
    let (plain_store, indexed_store) = (MemoryStore::default(), MemoryStore::default());
    let mut plain = filled(&plain_store, false);
    let mut indexed = filled(&indexed_store, true);
    let conditions = [
        ("name LIKE '%amma%'", true),
        ("name LIKE 'Alpha%'", true),
        ("name ILIKE '%GAMMA RAY%'", true),
        ("name LIKE '%100\\% w%'", true),
        ("name LIKE '%θήτα%' OR name ILIKE '%ΘΉΤΑ%'", true),
        ("name LIKE '%ab%'", false),
        ("name NOT LIKE '%amma%'", false),
        ("name ~ 'lamb.a (calc|xyz)'", true),
        ("name ~* '^(ALPHA|beta) '", true),
        ("name ~ '^[a-z]'", false),
        ("name % 'gamma ray gamma ray'", true),
        ("'lambda calc' <% name", true),
        ("name %>> 'epsilon'", true),
        ("name = 'renamed 13'", true),
        ("tags @> ARRAY['Alpha', 'beta']", true),
        ("ARRAY['étude'] <@ tags AND name LIKE '%iota%'", true),
        ("tags @> ARRAY[NULL]::text[]", false),
        ("tags && ARRAY['moved', 'kappa']", true),
        ("numbers @> ARRAY[3, 6] AND tags && ARRAY['iota']", true),
        ("numbers = ARRAY[1, 1]", true),
        ("body @@ to_tsquery('gamma & ray')", true),
        ("body @@ to_tsquery('lamb:* | wool')", true),
        ("body @@ to_tsquery('!gamma')", false),
        ("body @@ phraseto_tsquery('zeta function')", true),
        ("data @> '{\"size\": 4}'", true),
        ("data @> '{\"parts\": [{\"name\": \"étude\"}]}'", true),
        ("data @> '{\"kind\": null}'", true),
        ("data @> '{}'", false),
        ("data ? 'size'", true),
        ("data ?| ARRAY['none', 'parts']", true),
        ("data ?& ARRAY['kind', 'size'] AND id < 40", true),
    ];
    for (condition, searched) in conditions {
        let query = format!("SELECT id FROM things WHERE {condition} ORDER BY id");
        assert_eq!(last(&mut indexed, &query), last(&mut plain, &query), "{condition}");
        let plan = last(&mut indexed, &format!("EXPLAIN {query}"));
        let uses_an_inverted_index = plan.replace("using things_pkey", "").contains("using things_");
        assert_eq!(uses_an_inverted_index, searched, "{condition}: {plan}");
    }
    assert!(!last(&mut plain, "SELECT id FROM things WHERE tags @> ARRAY['Alpha', 'beta']").ends_with("SELECT 0"));
    indexed.check_indexes().unwrap();
    last(&mut indexed, "UPDATE things SET name = NULL, tags = NULL, body = NULL, data = NULL");
    indexed.check_indexes().unwrap();
    assert_eq!(last(&mut indexed, "SELECT count(*) AS n FROM things WHERE name LIKE '%amma%'"), "n\n0\nSELECT 1");
}

#[test]
fn index_definitions_keep_their_operator_classes() {
    let store = MemoryStore::default();
    let mut session = filled(&store, true);
    assert_eq!(
        last(&mut session, "SELECT pg_get_indexdef('things_name'::regclass) AS d"),
        "d\nCREATE INDEX things_name ON public.things USING gin (name gin_trgm_ops)\nSELECT 1"
    );
    assert_eq!(
        last(&mut session, "SELECT pg_get_indexdef('things_paths'::regclass) AS d"),
        "d\nCREATE INDEX things_paths ON public.things USING gin (data jsonb_path_ops)\nSELECT 1"
    );
    let refused = session.execute("CREATE INDEX wrong ON things USING gin (id gin_trgm_ops)", &mut |_| {}).unwrap_err();
    assert_eq!(refused.state().code(), "42804");
}

#[test]
fn conditions_with_a_collation_are_looked_up_in_the_index_kept_by_it() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    last(
        &mut session,
        "CREATE TABLE people (id integer PRIMARY KEY, name text);
         CREATE INDEX people_folded ON people (name COLLATE \"und-u-ks-level2\");
         CREATE INDEX people_swedish ON people (name COLLATE \"sv-SE-x-icu\");
         INSERT INTO people VALUES (1, 'Åsa'), (2, 'åsa'), (3, 'Zoe'), (4, 'Örjan'), (5, 'Anna'), (6, NULL), (7, 'zoe'), (8, 'ZOE')",
    );
    let cases = [
        ("name COLLATE \"und-u-ks-level2\" = 'zoe'", "id\n3\n7\n8\nSELECT 3", Some("people_folded")),
        ("name = 'ÅSA' COLLATE \"und-u-ks-level2\"", "id\n1\n2\nSELECT 2", Some("people_folded")),
        ("name COLLATE \"und-u-ks-level2\" IN ('anna', 'ZOE')", "id\n3\n5\n7\n8\nSELECT 4", Some("people_folded")),
        ("name COLLATE \"sv-SE-x-icu\" > 'ZOE'", "id\n1\n2\n4\nSELECT 3", Some("people_swedish")),
        ("name COLLATE \"sv-SE-x-icu\" BETWEEN 'a' AND 'zoe'", "id\n5\n7\nSELECT 2", Some("people_swedish")),
        ("name COLLATE \"sv-SE-x-icu\" = 'zoe'", "id\n7\nSELECT 1", Some("people_swedish")),
        ("name COLLATE \"de-x-icu\" = 'zoe'", "id\n7\nSELECT 1", None),
        ("name = 'zoe'", "id\n7\nSELECT 1", None),
    ];
    for (condition, rows, index) in cases {
        let query = format!("SELECT id FROM people WHERE {condition} ORDER BY id");
        assert_eq!(last(&mut session, &query), rows, "{condition}");
        let plan = last(&mut session, &format!("EXPLAIN SELECT name FROM people WHERE {condition}"));
        match index {
            Some(index) => assert!(plan.contains(&format!("using {index}")), "{condition}: {plan}"),
            None => assert!(!plan.contains("using people_"), "{condition}: {plan}"),
        }
    }
    assert_eq!(
        last(&mut session, "SELECT id FROM people WHERE name IS NOT NULL ORDER BY name LIMIT 2"),
        "id\n5\n8\nSELECT 2"
    );
}
