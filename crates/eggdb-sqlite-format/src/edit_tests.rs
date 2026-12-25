use crate::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

struct Sequence(u64);

impl Sequence {
    fn next(&mut self, below: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % below
    }
}

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("eggdb-sqlite-edit-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    directory.join("data.sqlite")
}

fn shape(encoding: TextEncoding) -> FileShape {
    FileShape {
        page_size: 512,
        encoding,
        ..FileShape::default()
    }
}

fn new_file(name: &str, encoding: TextEncoding, auto_vacuum: AutoVacuum) -> SqliteDatabase {
    let settings = OpenSettings {
        read_only: false,
        durable: false,
    };
    SqliteDatabase::create(&scratch(name), shape(encoding), auto_vacuum, settings).unwrap()
}

fn text(value: String) -> SqliteValue {
    SqliteValue::Text(value)
}

fn table(database: &mut SqliteDatabase, name: &str) -> u32 {
    let root = database.create_tree(TreeKind::Table).unwrap();
    database
        .add_schema_row(&SchemaEntry {
            kind: "table".to_owned(),
            name: name.to_owned(),
            table: name.to_owned(),
            root_page: root,
            sql: Some(format!("CREATE TABLE {name} (v TEXT)")),
        })
        .unwrap();
    database.follow_moved_roots().unwrap();
    root
}

fn sound(database: &mut SqliteDatabase, roots: &[u32]) {
    let trees: Vec<CheckedTree> = roots
        .iter()
        .map(|root| CheckedTree {
            root: *root,
            orders: Some(Vec::new()),
        })
        .collect();
    assert_eq!(database.check_structure(&trees, 20), Vec::<String>::new());
}

#[test]
fn a_table_edited_at_random_holds_the_same_rows_as_a_map() {
    for (name, mode) in [("plain", AutoVacuum::None), ("vacuumed", AutoVacuum::Full)] {
        let mut database = new_file(name, TextEncoding::Utf8, mode);
        database.begin_write().unwrap();
        let root = table(&mut database, "t");
        let mut model = BTreeMap::new();
        let mut random = Sequence(7);
        for step in 0..3000 {
            let rowid = random.next(400) as i64 - 50;
            if random.next(10) < 4 {
                assert_eq!(
                    database.delete_row(root, rowid).unwrap(),
                    model.remove(&rowid).is_some()
                );
            } else {
                let length = if random.next(20) == 0 {
                    2500
                } else {
                    random.next(120) as usize
                };
                let values = vec![text("é".repeat(length)), SqliteValue::Integer(step)];
                database.put_row(root, rowid, &values).unwrap();
                model.insert(rowid, values);
            }
        }
        sound(&mut database, &[root]);
        database.commit().unwrap();
        database.begin_read().unwrap();
        let rows: BTreeMap<i64, Vec<SqliteValue>> = database
            .tree_rows(root)
            .unwrap()
            .into_iter()
            .map(|row| (row.rowid, row.values))
            .collect();
        assert_eq!(rows, model);
        let from_reader = SqliteFile::open(database.path())
            .unwrap()
            .rows(root)
            .unwrap();
        assert_eq!(from_reader.len(), model.len());
        database.end().unwrap();
        database.begin_write().unwrap();
        for rowid in model.keys() {
            assert!(database.delete_row(root, *rowid).unwrap());
        }
        assert!(database.tree_rows(root).unwrap().is_empty());
        sound(&mut database, &[root]);
        database.end().unwrap();
        database.begin_read().unwrap();
        assert_eq!(database.tree_rows(root).unwrap().len(), model.len());
    }
}

#[test]
fn an_index_edited_at_random_stays_in_order_in_every_encoding_and_collation() {
    for (name, encoding) in [
        ("utf8", TextEncoding::Utf8),
        ("utf16le", TextEncoding::Utf16Le),
        ("utf16be", TextEncoding::Utf16Be),
    ] {
        let mut database = new_file(name, encoding, AutoVacuum::None);
        let orders = [KeyOrder {
            descending: true,
            collation: KeyCollation::NoCase,
        }];
        database.begin_write().unwrap();
        let root = database.create_tree(TreeKind::Index).unwrap();
        let mut model = BTreeMap::new();
        let mut random = Sequence(11);
        for _ in 0..2500 {
            let rowid = random.next(300) as i64;
            let entry = |word: &str| vec![text(word.to_owned()), SqliteValue::Integer(rowid)];
            if let Some(old) = model.remove(&rowid) {
                assert!(
                    database.delete_entry(root, &entry(&old), &orders).unwrap(),
                    "{old}"
                );
            }
            if random.next(3) > 0 {
                let word = format!(
                    "{}{}",
                    if random.next(2) == 0 {
                        "Đường"
                    } else {
                        "ab"
                    },
                    "Z".repeat(random.next(150) as usize)
                );
                database.put_entry(root, &entry(&word), 2, &orders).unwrap();
                model.insert(rowid, word);
            }
        }
        let trees = [CheckedTree {
            root,
            orders: Some(orders.to_vec()),
        }];
        let problems = database.check_structure(&trees, 20);
        assert_eq!(problems, Vec::<String>::new(), "{name}");
        assert_eq!(database.tree_entries(root).unwrap().len(), model.len());
        assert!(
            !database
                .delete_entry(root, &[text("none".to_owned())], &orders)
                .unwrap()
        );
    }
}

#[test]
fn an_undone_transaction_leaves_the_file_as_it_was() {
    let mut database = new_file("undone", TextEncoding::Utf8, AutoVacuum::None);
    let before = std::fs::read(database.path()).unwrap();
    database.begin_write().unwrap();
    let root = table(&mut database, "t");
    database
        .put_row(root, 1, &[text("x".repeat(5000))])
        .unwrap();
    database.end().unwrap();
    assert_eq!(std::fs::read(database.path()).unwrap(), before);
    assert!(!database.in_transaction());
    assert!(database.put_row(1, 1, &[]).is_err());
}

#[test]
fn dropped_tables_and_deleted_rows_give_their_pages_back() {
    let mut database = new_file("give-back", TextEncoding::Utf8, AutoVacuum::Incremental);
    database.begin_write().unwrap();
    let first = table(&mut database, "a");
    for rowid in 1..=200 {
        database
            .put_row(first, rowid, &[text("a".repeat(100))])
            .unwrap();
    }
    let second = table(&mut database, "b");
    for rowid in 1..=200 {
        database
            .put_row(second, rowid, &[text("b".repeat(900))])
            .unwrap();
    }
    let third = table(&mut database, "c");
    database.put_row(third, 5, &[text("c".to_owned())]).unwrap();
    assert_eq!((first, second, third), (3, 4, 5));
    sound(&mut database, &[first, second, third]);
    database.drop_tree(first).unwrap();
    let (rowid, _) = database
        .schema_rows()
        .unwrap()
        .into_iter()
        .find(|(_, entry)| entry.name == "a")
        .unwrap();
    database.remove_schema_row(rowid).unwrap();
    database.follow_moved_roots().unwrap();
    let roots: BTreeMap<String, u32> = database
        .schema_rows()
        .unwrap()
        .into_iter()
        .map(|(_, entry)| (entry.name, entry.root_page))
        .collect();
    assert_eq!(
        roots,
        BTreeMap::from([("b".to_owned(), 4), ("c".to_owned(), 3)])
    );
    sound(&mut database, &[3, 4]);
    let free = database.free_page_count().unwrap();
    assert!(free > 40);
    assert_eq!(database.give_back_free_pages(Some(10)).unwrap(), 10);
    assert_eq!(database.free_page_count().unwrap(), free - 10);
    sound(&mut database, &[3, 4]);
    database.give_back_free_pages(None).unwrap();
    assert_eq!(database.free_page_count().unwrap(), 0);
    sound(&mut database, &[3, 4]);
    database.commit().unwrap();
    database.begin_read().unwrap();
    assert_eq!(database.tree_rows(4).unwrap().len(), 200);
    assert_eq!(
        database.row(3, 5).unwrap().unwrap().values,
        [text("c".to_owned())]
    );
    let bytes = std::fs::metadata(database.path()).unwrap().len();
    assert_eq!(bytes, u64::from(database.page_count()) * 512);
}

#[test]
fn a_file_in_write_ahead_log_mode_commits_checkpoints_and_leaves_the_mode_again() {
    let mut database = new_file("wal", TextEncoding::Utf8, AutoVacuum::None);
    assert!(database.set_journal_mode(JournalMode::Wal).unwrap());
    database.begin_write().unwrap();
    let root = table(&mut database, "t");
    for rowid in 1..=100 {
        database
            .put_row(root, rowid, &[text("w".repeat(200))])
            .unwrap();
    }
    let version = database.commit().unwrap();
    assert_eq!(database.begin_read().unwrap(), version);
    database.end().unwrap();
    let path = database.path().to_owned();
    assert_eq!(
        SqliteFile::open(&path).unwrap().rows(root).unwrap().len(),
        100
    );
    let done = database.checkpoint(CheckpointMode::Full).unwrap().unwrap();
    assert!(!done.busy && done.frames == done.copied && done.frames > 0);
    assert_eq!(
        database.begin_read().unwrap(),
        version,
        "a checkpoint changes no content"
    );
    database.end().unwrap();
    database.begin_write().unwrap();
    database.delete_row(root, 1).unwrap();
    assert_ne!(database.commit().unwrap(), version);
    assert!(database.set_journal_mode(JournalMode::Delete).unwrap());
    assert_eq!(database.journal_mode(), JournalMode::Delete);
    let alone = SqliteFile::from_bytes(std::fs::read(&path).unwrap(), &[]).unwrap();
    assert_eq!(alone.rows(root).unwrap().len(), 99);
    assert_eq!(database.checkpoint(CheckpointMode::Full).unwrap(), None);
}

#[test]
fn header_values_are_kept_in_the_file() {
    let mut database = new_file("header", TextEncoding::Utf8, AutoVacuum::None);
    database.begin_write().unwrap();
    database.set_user_version(-3).unwrap();
    database.set_application_id(0x4547_4744).unwrap();
    database.commit().unwrap();
    let mut again = SqliteDatabase::open(database.path(), OpenSettings::default()).unwrap();
    again.begin_read().unwrap();
    assert_eq!(again.user_version().unwrap(), -3);
    assert_eq!(again.application_id().unwrap(), 0x4547_4744);
    assert_eq!(change_counter(again.path()).unwrap(), 2);
}

#[test]
fn damage_is_named_and_the_rows_it_left_are_recovered() {
    let mut database = new_file("damage", TextEncoding::Utf8, AutoVacuum::None);
    database.begin_write().unwrap();
    let root = table(&mut database, "t");
    for rowid in 1..=60 {
        database
            .put_row(
                root,
                rowid,
                &[text(format!("row {rowid} {}", "r".repeat(60)))],
            )
            .unwrap();
    }
    database.commit().unwrap();
    let path = database.path().to_owned();
    let mut bytes = std::fs::read(&path).unwrap();
    let page = (root as usize - 1) * 512;
    bytes[page..page + 512].fill(0xAA);
    std::fs::write(&path, &bytes).unwrap();
    let mut damaged = SqliteDatabase::open(&path, OpenSettings::default()).unwrap();
    damaged.begin_read().unwrap();
    let problems = damaged.check_structure(&[CheckedTree { root, orders: None }], 100);
    assert!(
        problems[0].contains(&format!("Tree {root} page {root}")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|problem| problem.ends_with("never used"))
    );
    let found = recover_rows(&bytes, &[root]).unwrap();
    assert_eq!(found.lost.len(), 60);
    assert_eq!(guess_page_size(&bytes), Some(512));
    assert!(recover_rows(&bytes[..50], &[]).is_err());
}

#[test]
fn a_page_copy_sends_only_the_pages_that_differ() {
    let mut origin = new_file("origin", TextEncoding::Utf8, AutoVacuum::None);
    origin.begin_write().unwrap();
    let root = table(&mut origin, "t");
    for rowid in 1..=500 {
        origin
            .put_row(root, rowid, &[text("o".repeat(100))])
            .unwrap();
    }
    origin.commit().unwrap();
    let replica = scratch("replica");
    let copy = |from: &std::path::Path| {
        let (origin_input, replica_out) = std::io::pipe().unwrap();
        let (replica_input, origin_out) = std::io::pipe().unwrap();
        let from = from.to_owned();
        let serving =
            std::thread::spawn(move || serve_page_copy(&from, origin_input, origin_out).unwrap());
        let taken = take_page_copy(&replica, replica_input, replica_out).unwrap();
        assert_eq!(serving.join().unwrap(), taken);
        taken
    };
    let first = copy(origin.path());
    assert_eq!(first.sent, first.pages);
    origin.begin_write().unwrap();
    origin
        .put_row(root, 250, &[text("changed".to_owned())])
        .unwrap();
    origin.commit().unwrap();
    let second = copy(origin.path());
    assert!(second.sent <= 3, "{second:?}");
    let mut copied = SqliteDatabase::open(&scratch("replica"), OpenSettings::default()).unwrap();
    copied.begin_read().unwrap();
    assert_eq!(
        copied.row(root, 250).unwrap().unwrap().values,
        [text("changed".to_owned())]
    );
    sound(&mut copied, &[root]);
}

#[test]
fn page_uses_count_every_page_once() {
    let mut database = new_file("uses", TextEncoding::Utf8, AutoVacuum::None);
    database.begin_write().unwrap();
    let root = table(&mut database, "t");
    for rowid in 1..=30 {
        database
            .put_row(root, rowid, &[text("u".repeat(rowid as usize * 40))])
            .unwrap();
    }
    database.delete_row(root, 30).unwrap();
    let uses = database.page_uses(&[1, root]).unwrap();
    assert_eq!(uses.len(), database.page_count() as usize);
    let cells: usize = uses
        .iter()
        .filter(|used| used.root == root && used.kind == "leaf")
        .map(|used| used.cells)
        .sum();
    assert_eq!(cells, 29);
    assert!(
        uses.iter()
            .any(|used| used.kind == "overflow" && used.path.contains('+'))
    );
    assert!(uses.iter().any(|used| used.kind == "free"));
}
