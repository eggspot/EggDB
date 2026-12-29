use super::{put_varint, varint};
use crate::memory_store::MemoryStore;
use crate::{Dialect, Session};

struct Tables<'s>(Session<'s>);

impl<'s> Tables<'s> {
    fn on(store: &'s MemoryStore) -> Self {
        Self(Session::with_dialect(store, Dialect::Sqlite))
    }

    fn try_run(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut outputs = Vec::new();
        self.0
            .execute(sql, &mut |result| outputs.push(result.rows))
            .map_err(|error| error.message().to_owned())?;
        let shown = |row: Vec<crate::Value>| -> String {
            row.iter()
                .map(|value| Dialect::Sqlite.value_text(value).unwrap_or_default())
                .collect::<Vec<_>>()
                .join("|")
        };
        Ok(outputs
            .pop()
            .unwrap_or_default()
            .into_iter()
            .map(shown)
            .collect())
    }

    #[track_caller]
    fn rows(&mut self, sql: &str) -> Vec<String> {
        self.try_run(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
    }
}

const WORDS: [&str; 9] = [
    "egg", "eggs", "toast", "omelette", "butter", "zoo", "alpha", "beta", "gamma",
];

/// Texts of these words that differ from row to row and are the same in every run.
fn text_of(row: usize) -> String {
    (0..row % 7 + 1)
        .map(|at| WORDS[(row * 5 + at * at * 3) % WORDS.len()])
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn varints_have_up_to_nine_bytes() {
    for value in [
        0,
        127,
        128,
        16_383,
        16_384,
        (1 << 56) - 1,
        1 << 56,
        u64::MAX,
    ] {
        let mut bytes = Vec::new();
        put_varint(&mut bytes, value);
        let mut at = 0;
        assert_eq!(varint(&bytes, &mut at).unwrap(), value);
        assert_eq!(at, bytes.len());
    }
    let mut bytes = Vec::new();
    put_varint(&mut bytes, u64::MAX);
    assert_eq!(bytes, [0xff; 9]);
}

#[test]
fn fts5_answers_match_rank_and_its_functions() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE notes USING fts5(title, body, tokenize = 'porter unicode61')");
    db.rows(
        "INSERT INTO notes VALUES ('eggs', 'Boil the eggs, then the eggs'), \
         ('toast', 'butter the toast'), ('omelette', 'whisk one egg')",
    );
    let found = "SELECT title FROM notes WHERE notes MATCH 'egg' ORDER BY rank";
    assert_eq!(db.rows(found), ["eggs", "omelette"]);
    assert_eq!(
        db.rows("SELECT title FROM notes('body : egg AND whisk')"),
        ["omelette"]
    );
    assert_eq!(
        db.rows("SELECT rowid FROM notes WHERE title MATCH 'toast'"),
        ["2"]
    );
    assert_eq!(
        db.rows("SELECT rowid FROM notes WHERE notes MATCH 'butt*'"),
        ["2"]
    );
    assert_eq!(
        db.rows("SELECT rowid FROM notes WHERE notes MATCH 'whisk' OR notes MATCH 'butter'"),
        ["2", "3"]
    );
    assert_eq!(
        db.rows("SELECT highlight(notes, 1, '[', ']') FROM notes WHERE notes MATCH 'egg AND boil'"),
        ["[Boil] the [eggs], then the [eggs]"]
    );
    assert_eq!(
        db.rows("SELECT snippet(notes, 1, '[', ']', '..', 2) FROM notes('whisk')"),
        ["[whisk] one.."]
    );
    assert_eq!(
        db.rows("SELECT bm25(notes) = rank, bm25(notes, 10, 1) < 0 FROM notes('egg')"),
        ["1|1", "1|1"]
    );
    assert!(db.try_run("SELECT * FROM notes('AND')").is_err());
    assert_eq!(
        db.try_run("SELECT * FROM missing('x')"),
        Err("no such table: missing".to_owned())
    );
}

#[test]
fn an_fts5_index_follows_every_change_across_its_segments() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE t USING fts5(a, prefix = '2')");
    db.rows("INSERT INTO t(t, rank) VALUES ('pgsz', 64)");
    db.rows("CREATE TABLE plain(id INTEGER PRIMARY KEY, a)");
    for row in 1..=90 {
        let text = text_of(row);
        db.rows(&format!("INSERT INTO t(rowid, a) VALUES ({row}, '{text}')"));
        db.rows(&format!("INSERT INTO plain VALUES ({row}, '{text}')"));
    }
    for table in ["t", "plain"] {
        let key = if table == "t" { "rowid" } else { "id" };
        db.rows(&format!("DELETE FROM {table} WHERE {key} % 10 = 0"));
        db.rows(&format!(
            "UPDATE {table} SET a = 'zoo egg' WHERE {key} % 10 = 3"
        ));
    }
    for commands in ["", "INSERT INTO t(t) VALUES ('optimize')"] {
        db.rows(commands);
        db.rows("INSERT INTO t(t) VALUES ('integrity-check')");
        for word in WORDS {
            assert_eq!(
                db.rows(&format!(
                    "SELECT rowid FROM t WHERE t MATCH '{word}' ORDER BY rowid"
                )),
                db.rows(&format!(
                    "SELECT id FROM plain WHERE ' ' || a || ' ' LIKE '% {word} %' ORDER BY id"
                )),
                "{word} after {commands:?}"
            );
        }
        assert_eq!(
            db.rows("SELECT count(*) FROM t('eg*')"),
            db.rows("SELECT count(*) FROM plain WHERE a LIKE '%egg%'")
        );
    }
    assert_eq!(
        db.rows("SELECT count(DISTINCT segid) FROM t_idx"),
        ["1"],
        "optimize leaves one segment"
    );
}

#[test]
fn fts5_indexes_the_text_of_another_table_or_none() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE TABLE docs(id INTEGER PRIMARY KEY, body TEXT)");
    db.rows("INSERT INTO docs VALUES (4, 'one egg'), (9, 'two eggs')");
    db.rows("CREATE VIRTUAL TABLE found USING fts5(body, content = 'docs', content_rowid = 'id')");
    assert_eq!(
        db.rows("SELECT rowid FROM found('egg')"),
        Vec::<String>::new()
    );
    db.rows("INSERT INTO found(found) VALUES ('rebuild')");
    assert_eq!(
        db.rows("SELECT rowid, body FROM found('egg')"),
        ["4|one egg"]
    );
    db.rows("INSERT INTO found(found, rowid, body) VALUES ('delete', 4, 'one egg')");
    assert_eq!(
        db.rows("SELECT rowid FROM found('egg')"),
        Vec::<String>::new()
    );

    db.rows("CREATE VIRTUAL TABLE bare USING fts5(a, content = '', contentless_delete = 1)");
    db.rows("INSERT INTO bare(rowid, a) VALUES (1, 'egg'), (2, 'egg toast')");
    db.rows("DELETE FROM bare WHERE rowid = 1");
    assert_eq!(db.rows("SELECT rowid, a IS NULL FROM bare('egg')"), ["2|1"]);
}

#[test]
fn fts5_columns_of_detail_answer_without_places() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    for detail in ["column", "none"] {
        db.rows(&format!(
            "CREATE VIRTUAL TABLE t USING fts5(a, b, detail = {detail})"
        ));
        db.rows("INSERT INTO t VALUES ('egg', 'toast'), ('toast', 'zoo')");
        db.rows("DELETE FROM t WHERE rowid = 2");
        assert_eq!(db.rows("SELECT rowid FROM t('toast')"), ["1"], "{detail}");
        assert!(db.try_run("SELECT rowid FROM t('\"egg toast\"')").is_err());
        db.rows("DROP TABLE t");
    }
    assert_eq!(
        db.rows("SELECT name FROM sqlite_schema"),
        Vec::<String>::new()
    );
}

#[test]
fn a_virtual_table_is_renamed_with_its_shadow_tables() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE t USING fts5(a)");
    db.rows("INSERT INTO t VALUES ('egg')");
    db.rows("ALTER TABLE t RENAME TO notes");
    assert_eq!(db.rows("SELECT a FROM notes('egg')"), ["egg"]);
    assert_eq!(
        db.rows("SELECT name FROM sqlite_schema WHERE name LIKE 't%'"),
        Vec::<String>::new()
    );
}

#[test]
fn a_failed_statement_leaves_the_index_as_it_was() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE t USING fts5(a)");
    db.rows("INSERT INTO t(rowid, a) VALUES (1, 'egg')");
    db.rows("BEGIN");
    assert_eq!(
        db.try_run("INSERT INTO t(rowid, a) VALUES (2, 'toast'), (1, 'zoo')"),
        Err("UNIQUE constraint failed: t.rowid".to_owned())
    );
    db.rows("COMMIT");
    assert_eq!(db.rows("SELECT rowid, a FROM t"), ["1|egg"]);
    db.rows("INSERT INTO t(t) VALUES ('integrity-check')");
    db.rows("INSERT OR REPLACE INTO t(rowid, a) VALUES (1, 'zoo')");
    assert_eq!(db.rows("SELECT count(*) FROM t('egg')"), ["0"]);
}

#[test]
fn fts4_answers_its_query_syntax_and_functions() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE mail USING fts4(subject, body, prefix = '2')");
    db.rows(
        "INSERT INTO mail(docid, subject, body) VALUES (3, 'egg order', 'send one egg toast'), \
         (5, 'zoo', 'the egg then came toast'), (8, 'toast', 'no order')",
    );
    let ids = |db: &mut Tables<'_>, query: &str| {
        db.rows(&format!(
            "SELECT docid FROM mail WHERE mail MATCH '{query}'"
        ))
    };
    assert_eq!(ids(&mut db, "egg toast"), ["3", "5"]);
    assert_eq!(ids(&mut db, "\"egg toast\""), ["3"]);
    assert_eq!(ids(&mut db, "subject:order OR zoo"), ["3", "5"]);
    assert_eq!(ids(&mut db, "toast NOT egg"), ["8"]);
    assert_eq!(ids(&mut db, "egg NEAR/1 toast"), ["3"]);
    assert_eq!(ids(&mut db, "egg NEAR/2 toast"), ["3", "5"]);
    assert_eq!(ids(&mut db, "or*"), ["3", "8"]);
    assert_eq!(
        db.rows("SELECT offsets(mail) FROM mail WHERE mail MATCH 'egg' AND docid = 3"),
        ["0 0 0 3 1 0 9 3"]
    );
    assert_eq!(
        db.rows("SELECT snippet(mail, '[', ']') FROM mail WHERE body MATCH 'came'"),
        ["the egg then [came] toast"]
    );
    assert_eq!(
        db.rows("SELECT hex(matchinfo(mail, 'pcn')) FROM mail WHERE mail MATCH 'zoo'"),
        ["010000000200000003000000"]
    );
    db.rows("DELETE FROM mail WHERE docid = 3");
    db.rows("INSERT INTO mail(mail) VALUES ('integrity-check')");
    assert_eq!(ids(&mut db, "egg"), ["5"]);
}

#[test]
fn an_fts4_index_follows_every_change_across_its_levels() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE t USING fts4(a, order = desc)");
    db.rows("CREATE TABLE plain(id INTEGER PRIMARY KEY, a)");
    for row in 1..=60 {
        let text = format!("{} w{row}", text_of(row));
        db.rows(&format!("INSERT INTO t(docid, a) VALUES ({row}, '{text}')"));
        db.rows(&format!("INSERT INTO plain VALUES ({row}, '{text}')"));
    }
    db.rows("DELETE FROM t WHERE docid % 9 = 0");
    db.rows("DELETE FROM plain WHERE id % 9 = 0");
    for command in ["integrity-check", "optimize", "integrity-check"] {
        db.rows(&format!("INSERT INTO t(t) VALUES ('{command}')"));
        for word in WORDS {
            assert_eq!(
                db.rows(&format!("SELECT docid FROM t WHERE t MATCH '{word}'")),
                db.rows(&format!(
                    "SELECT id FROM plain WHERE ' ' || a || ' ' LIKE '% {word} %' ORDER BY id DESC"
                )),
                "{word} after {command}"
            );
        }
    }
    assert_eq!(db.rows("SELECT count(*) FROM t_segdir"), ["1"]);
}

#[test]
fn vocabulary_tables_count_the_terms() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE t USING fts5(a, b)");
    db.rows("INSERT INTO t VALUES ('egg egg', 'toast'), ('toast', 'egg')");
    db.rows("CREATE VIRTUAL TABLE by_row USING fts5vocab('t', 'row')");
    db.rows("CREATE VIRTUAL TABLE by_place USING fts5vocab('t', 'instance')");
    assert_eq!(db.rows("SELECT * FROM by_row"), ["egg|2|3", "toast|2|2"]);
    assert_eq!(
        db.rows("SELECT * FROM by_place WHERE term = 'egg'"),
        ["egg|1|a|0", "egg|1|a|1", "egg|2|b|0"]
    );
    db.rows("CREATE VIRTUAL TABLE old USING fts4(a)");
    db.rows("INSERT INTO old VALUES ('egg egg')");
    db.rows("CREATE VIRTUAL TABLE terms USING fts4aux(old)");
    assert_eq!(db.rows("SELECT * FROM terms"), ["egg|*|1|2", "egg|0|1|2"]);
}

#[test]
fn an_rtree_finds_the_boxes_a_plain_table_finds() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE boxes USING rtree(id, x0, x1, y0, y1, +label TEXT)");
    db.rows("CREATE TABLE plain(id INTEGER PRIMARY KEY, x0, x1, y0, y1)");
    for id in 1..=400i64 {
        let (x, y) = (id * 37 % 101, id * 53 % 97);
        let sides = format!("{id}, {x}, {}, {y}, {}", x + id % 5, y + id % 3);
        db.rows(&format!("INSERT INTO boxes VALUES ({sides}, 'b{id}')"));
        db.rows(&format!("INSERT INTO plain VALUES ({sides})"));
    }
    let same = |db: &mut Tables<'_>| {
        for filter in [
            "x0 >= 10 AND x1 <= 30 AND y0 > 40 AND y1 < 70",
            "x1 >= 50 AND x0 <= 50 AND y1 >= 50 AND y0 <= 50",
            "id = 77",
            "y0 = 12",
        ] {
            let query = |table: &str| format!("SELECT id FROM {table} WHERE {filter} ORDER BY id");
            assert_eq!(
                db.rows(&query("boxes")),
                db.rows(&query("plain")),
                "{filter}"
            );
        }
    };
    same(&mut db);
    assert_ne!(
        db.rows("SELECT rtreedepth(data) FROM boxes_node WHERE nodeno = 1"),
        ["0"]
    );
    for table in ["boxes", "plain"] {
        db.rows(&format!("DELETE FROM {table} WHERE id % 4 <> 0"));
        db.rows(&format!(
            "UPDATE {table} SET x0 = 1, x1 = 2 WHERE id % 8 = 0"
        ));
    }
    same(&mut db);
    db.rows("DELETE FROM boxes WHERE id <> 200");
    assert_eq!(db.rows("SELECT label, x0 FROM boxes"), ["b200|1.0"]);
    assert_eq!(db.rows("SELECT count(*) FROM boxes_node"), ["1"]);
    assert!(
        db.try_run("INSERT INTO boxes VALUES (1, 5, 4, 0, 1, '')")
            .unwrap_err()
            .contains("boxes.(x0<=x1)")
    );
}

#[test]
fn geopoly_finds_the_polygons_over_another() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE areas USING geopoly(name)");
    db.rows(
        "INSERT INTO areas(name, _shape) VALUES ('near', '[[0,0],[4,0],[4,4],[0,4],[0,0]]'), \
         ('far', '[[20,20],[24,20],[24,24],[20,20]]')",
    );
    assert_eq!(
        db.rows(
            "SELECT name FROM areas WHERE geopoly_overlap(_shape, '[[3,3],[9,3],[9,9],[3,3]]')"
        ),
        ["near"]
    );
    assert!(
        db.try_run("INSERT INTO areas VALUES ('no shape', 'x')")
            .is_err()
    );
}

#[test]
fn csv_and_page_tables_are_read() {
    let store = MemoryStore::default();
    let mut db = Tables::on(&store);
    db.rows("CREATE VIRTUAL TABLE people USING csv(data = 'name,age\nAda,36\n\"G, H\",85', header = yes)");
    assert_eq!(
        db.rows("SELECT name, age FROM people"),
        ["Ada|36", "G, H|85"]
    );
    db.rows("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2)");
    assert_eq!(
        db.rows("SELECT pagetype, ncell FROM dbstat WHERE name = 't'"),
        ["leaf|2"]
    );
    assert_eq!(
        db.rows(
            "SELECT substr(data, 1, 6) = CAST('SQLite' AS BLOB) FROM sqlite_dbpage WHERE pgno = 1"
        ),
        ["1"]
    );
}
