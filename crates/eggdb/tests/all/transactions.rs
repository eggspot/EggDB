//! Read and write transactions through the embedded API: commits, rollbacks, snapshots, threads and failures.

use crate::common;

use common::TempPath;
use eggdb::{CommitStamp, Database, ErrorKind, Options};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

fn key(index: u32) -> [u8; 4] {
    index.to_be_bytes()
}

#[test]
fn a_commit_is_seen_by_later_transactions_and_returns_a_rising_stamp() {
    let file = TempPath::new("commit");
    let db = Database::open(file.path()).unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.put("a", "1").unwrap();
    let first = tx.commit().unwrap();
    assert!(first > CommitStamp::NONE);
    let mut tx = db.begin_write().unwrap();
    tx.put("a", "2").unwrap();
    let second = tx.commit().unwrap();
    assert!(second > first);
    let read = db.begin_read().unwrap();
    assert_eq!(read.stamp(), second);
    assert_eq!(read.get("a").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn get_with_reads_a_value_in_place_in_both_kinds_of_transaction() {
    let file = TempPath::new("get-with");
    let db = Database::open(file.path()).unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(read.get_with("a", <[u8]>::len).unwrap(), None);
    drop(read);
    db.put("a", "123").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.put("b", "45").unwrap();
    assert_eq!(tx.get_with("a", <[u8]>::len).unwrap(), Some(3));
    assert_eq!(
        tx.get_with("b", <[u8]>::to_vec).unwrap(),
        Some(b"45".to_vec())
    );
    assert_eq!(tx.get_with("c", <[u8]>::len).unwrap(), None);
    tx.commit().unwrap();
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.get_with("b", <[u8]>::to_vec).unwrap(),
        Some(b"45".to_vec())
    );
}

#[test]
fn put_if_absent_stores_a_new_key_once_and_a_rollback_forgets_it() {
    let file = TempPath::new("put-if-absent");
    let db = Database::open(file.path()).unwrap();
    let mut tx = db.begin_write().unwrap();
    assert!(tx.put_if_absent("a", "1").unwrap());
    assert!(!tx.put_if_absent("a", "2").unwrap());
    tx.commit().unwrap();
    let mut tx = db.begin_write().unwrap();
    assert!(!tx.put_if_absent("a", "3").unwrap());
    assert!(tx.put_if_absent("b", "4").unwrap());
    tx.rollback().unwrap();
    assert_eq!(db.get("a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get("b").unwrap(), None);
    assert_eq!(db.check().unwrap().entries, 1);
}

#[test]
fn a_rollback_or_a_drop_forgets_every_change() {
    let file = TempPath::new("rollback");
    let db = Database::open(file.path()).unwrap();
    db.put("kept", "1").unwrap();

    let mut tx = db.begin_write().unwrap();
    tx.put("kept", "2").unwrap();
    tx.put("new", "x").unwrap();
    assert_eq!(tx.get("new").unwrap(), Some(b"x".to_vec()));
    tx.rollback().unwrap();

    let mut tx = db.begin_write().unwrap();
    assert!(tx.delete("kept").unwrap());
    drop(tx);

    assert_eq!(db.get("kept").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get("new").unwrap(), None);
}

#[test]
fn rolling_back_the_first_put_leaves_an_empty_database() {
    let file = TempPath::new("first-put");
    let db = Database::open(file.path()).unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.put("a", "1").unwrap();
    tx.rollback().unwrap();
    assert_eq!(db.get("a").unwrap(), None);
    assert_eq!(db.check().unwrap().tree_pages, 0);
    assert!(!db.delete("a").unwrap());
    assert_eq!(db.begin_read().unwrap().scan(..).count(), 0);
    db.put("b", "2").unwrap();
    drop(db);
    assert_eq!(
        Database::open(file.path()).unwrap().get("b").unwrap(),
        Some(b"2".to_vec())
    );
}

#[test]
fn write_commits_on_ok_and_rolls_back_on_err() {
    let file = TempPath::new("write-closure");
    let db = Database::open(file.path()).unwrap();
    let returned = db
        .write(|tx| {
            tx.put("a", "1")?;
            Ok(42)
        })
        .unwrap();
    assert_eq!(returned, 42);
    let error = db
        .write(|tx| {
            tx.put("a", "2")?;
            tx.put("b", "2")?;
            tx.put(vec![0; 600], "")
        })
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TooLarge);
    assert_eq!(db.get("a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get("b").unwrap(), None);
    assert_eq!(db.read(|tx| tx.get("a")).unwrap(), Some(b"1".to_vec()));
}

#[test]
fn a_read_transaction_keeps_its_snapshot_across_later_commits() {
    let file = TempPath::new("snapshot");
    let db = Database::open(file.path()).unwrap();
    db.write(|tx| {
        for index in 0..2000 {
            tx.put(key(index), "old")?;
        }
        Ok(())
    })
    .unwrap();
    let before = db.begin_read().unwrap();
    db.write(|tx| {
        for index in 0..2000 {
            if index % 2 == 0 {
                tx.delete(key(index))?;
            } else {
                tx.put(key(index), "new")?;
            }
        }
        tx.put(key(5000), "added")?;
        Ok(())
    })
    .unwrap();
    let after = db.begin_read().unwrap();
    assert!(after.stamp() > before.stamp());

    assert_eq!(before.get(key(10)).unwrap(), Some(b"old".to_vec()));
    assert_eq!(before.get(key(5000)).unwrap(), None);
    assert_eq!(before.scan(..).count(), 2000);
    assert!(
        before
            .scan(..)
            .all(|entry| entry.unwrap().1 == b"old".to_vec())
    );
    assert_eq!(after.get(key(10)).unwrap(), None);
    assert_eq!(after.get(key(11)).unwrap(), Some(b"new".to_vec()));
    assert_eq!(after.scan(..).count(), 1001);
}

#[test]
fn a_reader_does_not_see_the_open_write_transaction() {
    let file = TempPath::new("uncommitted");
    let db = Database::open(file.path()).unwrap();
    db.put("a", "1").unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.put("a", "2").unwrap();
    tx.put("b", "2").unwrap();
    let reader = db.begin_read().unwrap();
    assert_eq!(reader.get("a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get("b").unwrap(), None);
    tx.commit().unwrap();
    assert_eq!(reader.get("a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get("b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn readers_on_other_threads_always_see_one_whole_commit() {
    let file = TempPath::new("threads");
    let db =
        Database::open_with(file.path(), Options::new().snapshot_memory_bytes(64 << 20)).unwrap();
    db.write(|tx| {
        for index in 0..100 {
            tx.put(key(index), 0u32.to_be_bytes())?;
        }
        Ok(())
    })
    .unwrap();
    let db = Arc::new(db);
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for _ in 0..200 {
                    let tx = db.begin_read().unwrap();
                    let values: Vec<Vec<u8>> = tx.scan(..).map(|entry| entry.unwrap().1).collect();
                    assert_eq!(values.len(), 100);
                    assert!(values.windows(2).all(|pair| pair[0] == pair[1]));
                }
            })
        })
        .collect();
    for round in 1..=50u32 {
        db.write(|tx| {
            for index in 0..100 {
                tx.put(key(index), round.to_be_bytes())?;
            }
            Ok(())
        })
        .unwrap();
    }
    for reader in readers {
        reader.join().unwrap();
    }
}

#[test]
fn a_second_writer_waits_for_the_first_to_end() {
    let file = TempPath::new("writer-waits");
    let db = Database::open(file.path()).unwrap();
    let started = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut tx = db.begin_write().unwrap();
            tx.put("first", "1").unwrap();
            started.wait();
            thread::sleep(Duration::from_millis(100));
            tx.commit().unwrap();
        });
        started.wait();
        let began = Instant::now();
        let mut tx = db.begin_write().unwrap();
        assert!(began.elapsed() >= Duration::from_millis(50));
        assert_eq!(tx.get("first").unwrap(), Some(b"1".to_vec()));
        tx.put("second", "2").unwrap();
        tx.commit().unwrap();
    });
    assert_eq!(db.check().unwrap().entries, 2);
}

#[test]
fn a_writer_that_waits_too_long_fails_with_writer_active() {
    let file = TempPath::new("writer-timeout");
    let options = Options::new().write_timeout(Duration::from_millis(50));
    let db = Database::open_with(file.path(), options).unwrap();
    let holding = Barrier::new(2);
    let done = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            let tx = db.begin_write().unwrap();
            holding.wait();
            done.wait();
            drop(tx);
        });
        holding.wait();
        let error = db.try_begin_write().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WriterActive);
        let began = Instant::now();
        let error = db.begin_write().unwrap_err();
        assert!(began.elapsed() >= Duration::from_millis(50));
        assert_eq!(error.kind(), ErrorKind::WriterActive);
        assert!(error.to_string().contains("write_timeout"), "{error}");
        assert_eq!(
            db.put("k", "v").unwrap_err().kind(),
            ErrorKind::WriterActive
        );
        done.wait();
    });
    db.put("k", "v").unwrap();
}

#[test]
fn a_thread_that_holds_the_writer_is_refused_a_second_one_at_once() {
    let file = TempPath::new("same-thread");
    let db = Database::open_with(
        file.path(),
        Options::new().write_timeout(Duration::from_secs(60)),
    )
    .unwrap();
    let tx = db.begin_write().unwrap();
    let began = Instant::now();
    let error = db.put("k", "v").unwrap_err();
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(error.kind(), ErrorKind::WriterActive);
    assert!(error.to_string().contains("this thread"), "{error}");
    let error = db.checkpoint().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WriterActive);
    drop(tx);
    db.put("k", "v").unwrap();
    db.checkpoint().unwrap();
}

#[test]
fn a_transaction_larger_than_the_cache_fails_and_is_rolled_back() {
    let file = TempPath::new("cache-full");
    let db = Database::open_with(file.path(), Options::new().cache_bytes(16 * 4096).spill_changes(false)).unwrap();
    db.put("before", "1").unwrap();
    let mut tx = db.begin_write().unwrap();
    let error = (0..10_000u32)
        .map(|index| tx.put(key(index), [0; 200]))
        .find_map(Result::err)
        .unwrap();
    assert_eq!(error.kind(), ErrorKind::CacheFull);
    assert!(error.to_string().contains("larger cache"), "{error}");
    let error = tx.put("after", "1").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TransactionFailed);
    assert_eq!(
        tx.get("before").unwrap_err().kind(),
        ErrorKind::TransactionFailed
    );
    assert_eq!(
        tx.commit().unwrap_err().kind(),
        ErrorKind::TransactionFailed
    );

    db.put("next", "1").unwrap();
    assert_eq!(db.check().unwrap().entries, 2);
    assert_eq!(db.get(key(0)).unwrap(), None);
}

#[test]
fn a_transaction_larger_than_the_cache_spills_and_commits() {
    let file = TempPath::new("cache-spill");
    let spill = {
        let mut name = file.path().as_os_str().to_owned();
        name.push("-spill");
        std::path::PathBuf::from(name)
    };
    let db = Database::open_with(file.path(), Options::new().cache_bytes(16 * 4096)).unwrap();
    db.write(|tx| {
        for index in 0..10_000u32 {
            tx.put(key(index), [index as u8; 200])?;
        }
        tx.put("large", vec![7u8; 40 * 4096])
    })
    .unwrap();
    assert_eq!(db.check().unwrap().entries, 10_001);
    assert_eq!(db.get(key(9_999)).unwrap(), Some(vec![9_999u32 as u8; 200]));
    assert_eq!(db.get("large").unwrap().unwrap().len(), 40 * 4096);
    drop(db);
    assert!(!spill.exists());
    let db = Database::open_with(file.path(), Options::new().read_only(true)).unwrap();
    assert_eq!(db.check().unwrap().entries, 10_001);
}

#[test]
fn a_snapshot_that_outgrows_its_memory_expires() {
    let file = TempPath::new("snapshot-too-old");
    let options = Options::new().snapshot_memory_bytes(4 * 4096);
    let db = Database::open_with(file.path(), options).unwrap();
    db.write(|tx| {
        for index in 0..3000 {
            tx.put(key(index), [1; 100])?;
        }
        Ok(())
    })
    .unwrap();
    let old = db.begin_read().unwrap();
    db.write(|tx| {
        for index in 0..3000 {
            tx.put(key(index), [2; 100])?;
        }
        Ok(())
    })
    .unwrap();
    let error = old.get(key(1)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SnapshotTooOld);
    let mut scan = old.scan(..);
    assert_eq!(
        scan.next().unwrap().unwrap_err().kind(),
        ErrorKind::SnapshotTooOld
    );
    assert!(scan.next().is_none());
    assert_eq!(db.get(key(1)).unwrap(), Some(vec![2; 100]));
}

#[test]
fn reads_of_an_empty_database_find_nothing() {
    let file = TempPath::new("empty");
    let db = Database::open(file.path()).unwrap();
    let tx = db.begin_read().unwrap();
    assert_eq!(tx.stamp(), CommitStamp::NONE);
    assert_eq!(tx.get("a").unwrap(), None);
    assert_eq!(tx.scan(..).count(), 0);
    assert_eq!(tx.scan_prefix("").rev().count(), 0);
    drop(tx);
    let mut tx = db.begin_write().unwrap();
    assert!(!tx.delete("a").unwrap());
    assert_eq!(tx.scan(..).next_back().map(|entry| entry.is_ok()), None);
    tx.commit().unwrap();
}

#[test]
fn a_refused_first_put_leaves_a_database_with_no_tree() {
    let file = TempPath::new("refused-first-put");
    let db = Database::open(file.path()).unwrap();
    let mut tx = db.begin_write().unwrap();
    assert_eq!(
        tx.put(vec![0; 513], "").unwrap_err().kind(),
        ErrorKind::TooLarge
    );
    assert_eq!(
        tx.put("k", vec![0; 17 << 20]).unwrap_err().kind(),
        ErrorKind::TooLarge
    );
    tx.commit().unwrap();
    let report = db.check().unwrap();
    assert_eq!((report.tree_height, report.tree_pages), (0, 0));
    db.put("k", "v").unwrap();
    assert_eq!(db.check().unwrap().tree_height, 1);
}

#[test]
fn key_value_writes_and_sql_share_one_commit_or_one_rollback() {
    use eggdb::sql::Dialect;
    let file = common::TempPath::new("kv-and-sql");
    let db = eggdb::Database::open(file.path()).unwrap();
    db.sql_store()
        .session(Dialect::PostgreSql)
        .execute(
            "CREATE TABLE orders (id integer PRIMARY KEY, total integer)",
            &mut |_| {},
        )
        .unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.put("order:1:status", "paid").unwrap();
    tx.sql(Dialect::PostgreSql, "INSERT INTO orders VALUES (1, 50)")
        .unwrap();
    let error = tx
        .sql(
            Dialect::PostgreSql,
            "INSERT INTO orders VALUES (2, 10), (1, 99)",
        )
        .unwrap_err();
    assert_eq!(error.state().code(), "23505");
    let counted = tx
        .sql(Dialect::PostgreSql, "SELECT count(*) FROM orders")
        .unwrap();
    assert_eq!(counted[0].rows[0][0], eggdb::sql::Value::BigInt(1));
    tx.commit().unwrap();
    assert_eq!(db.get("order:1:status").unwrap(), Some(b"paid".to_vec()));
    let mut tx = db.begin_write().unwrap();
    tx.put("order:2:status", "paid").unwrap();
    tx.sql(Dialect::PostgreSql, "INSERT INTO orders VALUES (2, 10)")
        .unwrap();
    tx.rollback().unwrap();
    assert_eq!(db.get("order:2:status").unwrap(), None);
    let mut rows = Vec::new();
    db.sql_store()
        .session(Dialect::PostgreSql)
        .execute("SELECT id FROM orders ORDER BY id", &mut |result| {
            rows.extend(result.rows)
        })
        .unwrap();
    assert_eq!(rows, vec![vec![eggdb::sql::Value::Integer(1)]]);
}

#[test]
fn a_memory_limit_gives_half_to_the_page_cache_unless_the_cache_is_chosen() {
    let file = TempPath::new("memory-limit");
    let db = Database::open_with(file.path(), Options::new().memory_limit(32 << 20)).unwrap();
    let stats = db.stats().unwrap();
    assert!(stats.cache_pages * stats.page_size <= 16 << 20);
    assert!(stats.cache_pages * stats.page_size > 15 << 20);
    db.close().unwrap();
    let db = Database::open_with(
        file.path(),
        Options::new().memory_limit(32 << 20).cache_bytes(4 << 20),
    )
    .unwrap();
    let stats = db.stats().unwrap();
    assert!(stats.cache_pages * stats.page_size <= 4 << 20);
}

#[test]
fn a_low_battery_holds_automatic_checkpoints_until_the_mains_return() {
    let file = TempPath::new("power-source");
    let db = Database::open_with(
        file.path(),
        Options::new().auto_checkpoint_log_bytes(Some(64 << 10)),
    )
    .unwrap();
    assert_eq!(db.power_source(), eggdb::PowerSource::Mains);
    db.set_power_source(eggdb::PowerSource::LowBattery).unwrap();
    assert_eq!(db.power_source(), eggdb::PowerSource::LowBattery);
    for index in 0..40u32 {
        db.write(|tx| tx.put(key(index), vec![7u8; 4096])).unwrap();
    }
    let held = db.stats().unwrap().log_bytes_since_checkpoint;
    assert!(held > 64 << 10, "log since the last checkpoint: {held}");
    db.set_power_source(eggdb::PowerSource::Mains).unwrap();
    db.write(|tx| tx.put(key(40), vec![7u8; 4096])).unwrap();
    assert!(db.stats().unwrap().log_bytes_since_checkpoint < held);
    for index in 0..41u32 {
        let value = db.read(|tx| tx.get(key(index))).unwrap();
        assert_eq!(value.map(|value| value.len()), Some(4096), "key {index}");
    }
}

#[test]
fn a_suspended_database_holds_no_lock_and_resumes_where_it_was() {
    let file = TempPath::new("suspend");
    let db = Database::open(file.path()).unwrap();
    db.write(|tx| tx.put("before", "1")).unwrap();
    db.suspend().unwrap();
    db.suspend().unwrap();
    assert!(db.is_suspended());
    assert_eq!(db.begin_read().err().map(|error| error.kind()), Some(ErrorKind::Suspended));
    assert_eq!(db.begin_write().err().map(|error| error.kind()), Some(ErrorKind::Suspended));
    let reader = Database::open_with(file.path(), Options::new().read_only(true)).unwrap();
    assert_eq!(reader.read(|tx| tx.get("before")).unwrap(), Some(b"1".to_vec()));
    drop(reader);
    db.resume().unwrap();
    assert!(!db.is_suspended());
    db.write(|tx| tx.put("after", "2")).unwrap();
    assert_eq!(db.read(|tx| tx.get("before")).unwrap(), Some(b"1".to_vec()));
    assert!(db.stats().unwrap().log_bytes_since_checkpoint > 0);
}

#[test]
fn a_database_changed_by_another_program_while_suspended_must_be_reopened() {
    let file = TempPath::new("suspend-changed");
    let db = Database::open(file.path()).unwrap();
    db.write(|tx| tx.put("k", "mine")).unwrap();
    db.suspend().unwrap();
    let extension = Database::open(file.path()).unwrap();
    extension.write(|tx| tx.put("k", "theirs")).unwrap();
    assert_eq!(db.resume().err().map(|error| error.kind()), Some(ErrorKind::Locked));
    extension.close().unwrap();
    assert_eq!(db.resume().err().map(|error| error.kind()), Some(ErrorKind::NeedsReopen));
    drop(db);
    let reopened = Database::open(file.path()).unwrap();
    assert_eq!(reopened.read(|tx| tx.get("k")).unwrap(), Some(b"theirs".to_vec()));
}

#[test]
fn an_image_reopens_in_memory_with_every_commit() {
    let db = Database::in_memory().unwrap();
    db.write(|tx| tx.put("kept", "yes")).unwrap();
    let image = db.image().unwrap();
    let copy = Database::from_image(image, Options::new()).unwrap();
    assert!(copy.is_in_memory());
    assert_eq!(copy.read(|tx| tx.get("kept")).unwrap(), Some(b"yes".to_vec()));
    copy.write(|tx| tx.put("more", "1")).unwrap();
    assert_eq!(db.read(|tx| tx.get("more")).unwrap(), None);
    let again = Database::from_image(copy.image().unwrap(), Options::new()).unwrap();
    assert_eq!(again.read(|tx| tx.get("more")).unwrap(), Some(b"1".to_vec()));
    assert_eq!(
        Database::from_image(b"not a database".to_vec(), Options::new()).err().map(|error| error.kind()),
        Some(ErrorKind::NotADatabase)
    );
}

#[test]
fn a_page_store_database_reopens_on_a_new_cache_from_its_objects() {
    use eggdb::page_store::MemoryObjects;
    use std::sync::Arc;
    let objects = Arc::new(MemoryObjects::default());
    let first = TempPath::new("page-store-first");
    let db = Database::open_page_store(Arc::clone(&objects), first.path(), Options::new()).unwrap();
    db.write(|tx| {
        for index in 0..200u32 {
            tx.put(key(index), vec![index as u8; 1000])?;
        }
        Ok(())
    })
    .unwrap();
    db.close().unwrap();
    assert!(objects.names().iter().any(|name| name == "manifest"));
    let second = TempPath::new("page-store-second");
    let db = Database::open_page_store(Arc::clone(&objects), second.path(), Options::new()).unwrap();
    assert_eq!(db.read(|tx| tx.get(key(150))).unwrap(), Some(vec![150u8; 1000]));
    db.write(|tx| tx.put(key(1), "changed")).unwrap();
    drop(db);
    let third = TempPath::new("page-store-third");
    let db = Database::open_page_store(objects, third.path(), Options::new()).unwrap();
    assert_eq!(db.read(|tx| tx.get(key(1))).unwrap(), Some(b"changed".to_vec()));
}

#[test]
fn a_read_only_compute_node_follows_the_writers_manifest() {
    use eggdb::page_store::MemoryObjects;
    use std::sync::Arc;
    let objects = Arc::new(MemoryObjects::default());
    let writer_cache = TempPath::new("compute-writer");
    let writer = Database::open_page_store(Arc::clone(&objects), writer_cache.path(), Options::new()).unwrap();
    writer.write(|tx| tx.put("count", "1")).unwrap();
    let reader_cache = TempPath::new("compute-reader");
    let options = Options::new().read_only(true);
    let reader = Database::open_page_store(Arc::clone(&objects), reader_cache.path(), options.clone()).unwrap();
    assert_eq!(reader.read(|tx| tx.get("count")).unwrap(), Some(b"1".to_vec()));
    assert!(!reader.refresh_page_store(Arc::clone(&objects), &options).unwrap());
    writer.write(|tx| tx.put("count", "2")).unwrap();
    let held = reader.begin_read().unwrap();
    assert_eq!(
        reader.refresh_page_store(Arc::clone(&objects), &options).err().map(|error| error.kind()),
        Some(ErrorKind::SnapshotTooOld)
    );
    drop(held);
    assert!(reader.refresh_page_store(Arc::clone(&objects), &options).unwrap());
    assert_eq!(reader.read(|tx| tx.get("count")).unwrap(), Some(b"2".to_vec()));
    writer.write(|tx| tx.put("count", "3")).unwrap();
    assert!(reader.refresh_page_store(objects, &options).unwrap());
    assert_eq!(reader.read(|tx| tx.get("count")).unwrap(), Some(b"3".to_vec()));
}

#[test]
fn a_read_only_database_moves_to_a_newer_copy_when_no_reader_holds_the_old_one() {
    let source = TempPath::new("edge-source");
    let db = Database::open(source.path()).unwrap();
    db.write(|tx| tx.put("version", "1")).unwrap();
    let first = TempPath::new("edge-first");
    db.backup_to(first.path()).unwrap();
    db.write(|tx| tx.put("version", "2")).unwrap();
    let second = TempPath::new("edge-second");
    db.backup_to(second.path()).unwrap();
    let options = Options::new().read_only(true);
    let edge = Database::open_with(first.path(), options.clone()).unwrap();
    assert_eq!(edge.read(|tx| tx.get("version")).unwrap(), Some(b"1".to_vec()));
    let held = edge.begin_read().unwrap();
    assert_eq!(
        edge.switch_to_copy(second.path(), &options).err().map(|error| error.kind()),
        Some(ErrorKind::SnapshotTooOld)
    );
    drop(held);
    edge.switch_to_copy(second.path(), &options).unwrap();
    assert_eq!(edge.read(|tx| tx.get("version")).unwrap(), Some(b"2".to_vec()));
    assert_eq!(
        db.switch_to_copy(first.path(), &options).err().map(|error| error.kind()),
        Some(ErrorKind::InvalidOption)
    );
}

#[test]
fn a_serializable_sql_block_that_read_a_row_another_block_changed_fails_its_commit_with_40001() {
    use eggdb::sql::Dialect;
    let file = TempPath::new("sql-concurrent");
    let db = Database::open(file.path()).unwrap();
    let store = db.sql_store();
    let mut setup = store.session(Dialect::PostgreSql);
    setup
        .execute("CREATE TABLE accounts (id integer PRIMARY KEY, balance integer)", &mut |_| {})
        .unwrap();
    setup
        .execute("INSERT INTO accounts VALUES (1, 100), (2, 100)", &mut |_| {})
        .unwrap();
    let mut first = store.session(Dialect::PostgreSql);
    let mut second = store.session(Dialect::PostgreSql);
    first
        .execute("BEGIN ISOLATION LEVEL SERIALIZABLE", &mut |_| {})
        .unwrap();
    second
        .execute("BEGIN ISOLATION LEVEL SERIALIZABLE", &mut |_| {})
        .unwrap();
    first
        .execute("UPDATE accounts SET balance = balance - 30 WHERE id = 1", &mut |_| {})
        .unwrap();
    first.execute("COMMIT", &mut |_| {}).unwrap();
    second
        .execute("UPDATE accounts SET balance = balance - 50 WHERE id = 1", &mut |_| {})
        .unwrap();
    let error = second.execute("COMMIT", &mut |_| {}).unwrap_err();
    assert_eq!(error.state().code(), "40001");
    let mut balances = Vec::new();
    setup
        .execute("SELECT balance FROM accounts ORDER BY id", &mut |result| {
            balances.extend(result.rows)
        })
        .unwrap();
    assert_eq!(
        balances,
        vec![
            vec![eggdb::sql::Value::Integer(70)],
            vec![eggdb::sql::Value::Integer(100)]
        ]
    );
}

#[test]
fn snapshot_sql_blocks_on_different_rows_both_commit() {
    use eggdb::sql::Dialect;
    let file = TempPath::new("sql-snapshot");
    let db = Database::open(file.path()).unwrap();
    let store = db.sql_store();
    let mut setup = store.session(Dialect::PostgreSql);
    setup
        .execute("CREATE TABLE seats (id integer PRIMARY KEY, taken boolean)", &mut |_| {})
        .unwrap();
    setup
        .execute("INSERT INTO seats VALUES (1, false), (2, false)", &mut |_| {})
        .unwrap();
    let mut first = store.session(Dialect::PostgreSql);
    let mut second = store.session(Dialect::PostgreSql);
    for (session, seat) in [(&mut first, 1), (&mut second, 2)] {
        session
            .execute("BEGIN ISOLATION LEVEL REPEATABLE READ", &mut |_| {})
            .unwrap();
        session
            .execute(&format!("UPDATE seats SET taken = true WHERE id = {seat}"), &mut |_| {})
            .unwrap();
    }
    first.execute("COMMIT", &mut |_| {}).unwrap();
    second.execute("COMMIT", &mut |_| {}).unwrap();
    let mut taken = Vec::new();
    setup
        .execute("SELECT count(*) FROM seats WHERE taken", &mut |result| taken.extend(result.rows))
        .unwrap();
    assert_eq!(taken, vec![vec![eggdb::sql::Value::BigInt(2)]]);
}

#[test]
fn blocks_side_by_side_never_leave_a_row_out_of_an_incremental_view() {
    use eggdb::sql::{Dialect, Value};
    let file = TempPath::new("sql-incremental-views-side-by-side");
    let db = Database::open(file.path()).unwrap();
    let store = db.sql_store();
    let mut setup = store.session(Dialect::PostgreSql);
    for statement in [
        "CREATE TABLE customers (id integer PRIMARY KEY, name text)",
        "CREATE TABLE orders (id integer PRIMARY KEY, customer_id integer)",
        "CREATE INCREMENTAL MATERIALIZED VIEW named_orders AS SELECT o.id AS order_id, c.id AS customer_id, c.name FROM orders o JOIN customers c ON c.id = o.customer_id",
        "CREATE INCREMENTAL MATERIALIZED VIEW order_counts AS SELECT customer_id, count(*) AS orders FROM orders GROUP BY customer_id",
    ] {
        setup.execute(statement, &mut |_| {}).unwrap();
    }
    let side_by_side = |one: &str, other: &str| {
        let mut first = store.session(Dialect::PostgreSql);
        let mut second = store.session(Dialect::PostgreSql);
        for session in [&mut first, &mut second] {
            session.execute("BEGIN ISOLATION LEVEL REPEATABLE READ", &mut |_| {}).unwrap();
            session.execute("SELECT count(*) FROM orders", &mut |_| {}).unwrap();
        }
        first.execute(one, &mut |_| {}).unwrap();
        let written = second.execute(other, &mut |_| {});
        first.execute("COMMIT", &mut |_| {}).unwrap();
        let refused = written.and_then(|_| second.execute("COMMIT", &mut |_| {})).unwrap_err();
        assert_eq!(refused.state().code(), "40001");
        let mut again = store.session(Dialect::PostgreSql);
        again.execute(other, &mut |_| {}).unwrap();
    };
    side_by_side("INSERT INTO customers VALUES (1, 'Ada')", "INSERT INTO orders VALUES (10, 1)");
    side_by_side("INSERT INTO orders VALUES (11, 2)", "INSERT INTO orders VALUES (12, 2)");
    let mut answers = Vec::new();
    for query in ["SELECT name FROM named_orders", "SELECT orders FROM order_counts WHERE customer_id = 2"] {
        setup.execute(query, &mut |result| answers.extend(result.rows)).unwrap();
    }
    assert_eq!(answers, vec![vec![Value::Text("Ada".to_owned())], vec![Value::BigInt(2)]]);
}

#[test]
fn a_prepared_transaction_survives_a_reopen_and_commits_from_another_session() {
    use eggdb::sql::Dialect;
    let file = TempPath::new("two-phase");
    {
        let db = Database::open(file.path()).unwrap();
        let store = db.sql_store();
        let mut session = store.session(Dialect::PostgreSql);
        session
            .execute("CREATE TABLE ledger (id integer PRIMARY KEY, amount integer)", &mut |_| {})
            .unwrap();
        session
            .execute("BEGIN ISOLATION LEVEL SERIALIZABLE", &mut |_| {})
            .unwrap();
        session
            .execute("INSERT INTO ledger VALUES (1, 25)", &mut |_| {})
            .unwrap();
        session
            .execute("PREPARE TRANSACTION 'payment-1'", &mut |_| {})
            .unwrap();
        let mut counted = Vec::new();
        session
            .execute("SELECT count(*) FROM ledger", &mut |result| counted.extend(result.rows))
            .unwrap();
        assert_eq!(counted, vec![vec![eggdb::sql::Value::BigInt(0)]]);
        session.execute("BEGIN", &mut |_| {}).unwrap();
        session.execute("INSERT INTO ledger VALUES (2, 5)", &mut |_| {}).unwrap();
        let refused = session
            .execute("PREPARE TRANSACTION 'payment-2'", &mut |_| {})
            .unwrap_err();
        assert_eq!(refused.state().code(), "0A000");
    }
    let db = Database::open(file.path()).unwrap();
    let prepared = db.prepared_transactions().unwrap();
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].gid, "payment-1");
    let store = db.sql_store();
    let mut other = store.session(Dialect::PostgreSql);
    other
        .execute("COMMIT PREPARED 'payment-1'", &mut |_| {})
        .unwrap();
    let missing = other
        .execute("ROLLBACK PREPARED 'payment-1'", &mut |_| {})
        .unwrap_err();
    assert_eq!(missing.state().code(), "42704");
    let mut rows = Vec::new();
    other
        .execute("SELECT amount FROM ledger", &mut |result| rows.extend(result.rows))
        .unwrap();
    assert_eq!(rows, vec![vec![eggdb::sql::Value::Integer(25)]]);
}

#[test]
fn sqlite_sessions_attach_memory_and_eggdb_files_under_an_alias() {
    use eggdb::sql::{Dialect, Value};
    let other_file = TempPath::new("attach-other");
    {
        let other = Database::open(other_file.path()).unwrap();
        let mut session = other.sql_store().session(Dialect::Sqlite);
        session
            .execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)", &mut |_| {})
            .unwrap();
        session
            .execute("INSERT INTO items VALUES (1, 'kettle'), (2, 'pan')", &mut |_| {})
            .unwrap();
        drop(session);
        other.close().unwrap();
    }
    let file = TempPath::new("attach-main");
    let db = Database::open(file.path()).unwrap();
    let store = db.sql_store();
    let mut session = store.session(Dialect::Sqlite);
    let path = other_file.path().display().to_string().replace('\'', "''");
    session
        .execute(&format!("ATTACH DATABASE '{path}' AS shop"), &mut |_| {})
        .unwrap();
    let mut rows = Vec::new();
    session
        .execute("SELECT name FROM shop.items ORDER BY id", &mut |result| rows.extend(result.rows))
        .unwrap();
    assert_eq!(
        rows,
        vec![vec![Value::Text("kettle".into())], vec![Value::Text("pan".into())]]
    );
    session.execute("ATTACH ':memory:' AS scratch", &mut |_| {}).unwrap();
    session.execute("CREATE TABLE scratch.notes (body TEXT)", &mut |_| {}).unwrap();
    session.execute("INSERT INTO scratch.notes VALUES ('hi')", &mut |_| {}).unwrap();
    let error = session.execute("ATTACH ':memory:' AS scratch", &mut |_| {}).unwrap_err();
    assert!(error.to_string().contains("already in use"), "{error}");
    session.execute("DETACH DATABASE scratch", &mut |_| {}).unwrap();
    assert!(session.execute("SELECT * FROM scratch.notes", &mut |_| {}).is_err());
    session.execute("DETACH shop", &mut |_| {}).unwrap();
}
