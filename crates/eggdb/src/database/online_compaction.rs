use super::{COMPACTION_STAGING_SUFFIX, Database, FIRST_BUSY_PAUSE, LONGEST_BUSY_PAUSE, open_or_create, staging_path};
use crate::error::{Error, ErrorKind, Result};
use eggdb_platform::time::Instant;
use eggdb_platform::{FileSystem, OsFileSystem, OsMemory};
use eggdb_storage::{CacheSize, CommitStamp, CopyDestination, CopyKey, Features, StorageError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const COMPACTED_SUFFIX: &str = ".compacted";

/// What [`Database::compact_in_place`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct OnlineCompactReport {
    /// The stamp of the commit the compacted file was made from.
    pub stamp: CommitStamp,
    /// The entries it holds.
    pub entries: u64,
    /// The file's size before, in bytes.
    pub bytes_before: u64,
    /// The file's size now, in bytes.
    pub bytes_after: u64,
}

struct RemovedUnlessPlaced<'p> {
    path: &'p Path,
    placed: bool,
}

impl Drop for RemovedUnlessPlaced<'_> {
    fn drop(&mut self) {
        if !self.placed {
            let _ = OsFileSystem::new().remove_file(self.path);
        }
    }
}

fn directory_of(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

impl Database {
    /// Rewrites the database's file without free pages and goes on with the rewritten one, while
    /// the database stays open (#317): what [`Database::compact`] does for a file nobody else
    /// has to keep serving.
    ///
    /// Writers wait from the start to the end; readers go on during the copy, which is built as
    /// `<path>.compacting`, synced and checked. The swap needs one moment without an open read
    /// transaction and waits for it up to [`Options::write_timeout`](crate::Options::write_timeout),
    /// then gives up with [`ErrorKind::Locked`] and leaves the file as it was. The rewritten
    /// file is opened and locked before it is renamed over the old one, so no other program can
    /// take it in between, and a crash at any moment leaves the old file or the new one, each
    /// whole. A database in memory, read-only or over a page store is refused with
    /// [`ErrorKind::InvalidOption`].
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let path = std::env::temp_dir().join(format!("eggdb-doc-compact-online-{}.db", std::process::id()));
    /// let db = eggdb::Database::open(&path)?;
    /// for i in 0..200 {
    ///     db.put(format!("key{i:04}"), [7u8; 1000])?;
    /// }
    /// db.write(|tx| {
    ///     for i in 1..200 {
    ///         tx.delete(format!("key{i:04}"))?;
    ///     }
    ///     Ok(())
    /// })?;
    /// let report = db.compact_in_place()?;
    /// assert!(report.bytes_after < report.bytes_before);
    /// db.put("after", "still open")?;
    /// assert_eq!(db.get("key0000")?, Some(vec![7u8; 1000]));
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok(()) }
    /// ```
    pub fn compact_in_place(&self) -> Result<OnlineCompactReport> {
        let Some(options) = self.file_options.as_ref().filter(|_| !self.read_only) else {
            return Err(Error::new(
                ErrorKind::InvalidOption,
                "only a database opened for writing from a file of its own is compacted while it is open",
            ));
        };
        if let Some(reason) = self.fenced() {
            return Err(Error::new(ErrorKind::ReadOnly, reason));
        }
        let turn = self.writer.take(self.write_timeout)?;
        let staging = staging_path(&self.path, COMPACTION_STAGING_SUFFIX);
        let compacted: PathBuf = staging_path(&self.path, COMPACTED_SUFFIX);
        let _ = OsFileSystem::new().remove_file(&staging);
        let before = self.store.superblock().map_err(Error::storage)?;
        let lsm_roots = self.lsm_root_range();
        let destination = CopyDestination {
            path: &compacted,
            staging: &staging,
            replaces: true,
            lsm_roots: lsm_roots.as_ref().map(|(start, end)| (start.as_slice(), end.as_slice())),
            key: CopyKey::Same,
        };
        let snapshot = self.store.begin_read().map_err(Error::storage)?;
        let report = snapshot
            .copy_to(&OsFileSystem::new(), &OsMemory::new(), Arc::clone(&self.clock.0), destination)
            .map_err(|failure| self.compaction_failure(failure, destination))?;
        drop(snapshot);
        let mut unplaced = RemovedUnlessPlaced { path: &compacted, placed: false };
        let file = open_or_create(&compacted, &options.clone().create_if_missing(false), self.page_size).map_err(Error::storage)?;
        let cache = Self::page_cache_over(file, &self.path, options)?;
        self.swap_to(cache, &mut unplaced)?;
        drop(unplaced);
        self.after_swap(options)?;
        let synced = OsFileSystem::new().sync_dir(directory_of(&self.path));
        if let Err(error) = synced {
            let message = format!(
                "compacted {}, but cannot sync its directory, so a power loss could still bring back the file from before: {error}. Open the database again to write to it.",
                self.path.display()
            );
            self.fence(message.clone());
            return Err(Error::storage(error.into()).explained(message));
        }
        if let Some(archive) = self.change_archive() {
            archive.pending(&[])?;
            archive.committed(self.store.last_commit().map_err(Error::storage)?)?;
        }
        drop(turn);
        Ok(OnlineCompactReport {
            stamp: report.stamp,
            entries: report.entries,
            bytes_before: self.bytes_of(before.page_count),
            bytes_after: self.bytes_of(report.page_count),
        })
    }

    fn swap_to(
        &self,
        cache: eggdb_storage::PageCache<eggdb_platform::DatabaseFile>,
        unplaced: &mut RemovedUnlessPlaced<'_>,
    ) -> Result<()> {
        let mut cache = Some(cache);
        let give_up = Instant::now().checked_add(self.write_timeout);
        let mut pause = FIRST_BUSY_PAUSE;
        loop {
            let swapped = self.store.replace_cache_with(|| {
                let cache = cache.take().ok_or(StorageError::NeedsReopen)?;
                OsFileSystem::new().rename(unplaced.path, &self.path)?;
                unplaced.placed = true;
                Ok(cache)
            });
            match swapped {
                Ok(()) => return Ok(()),
                Err(StorageError::SnapshotTooOld) => {}
                Err(error) => return Err(Error::storage(error)),
            }
            if give_up.is_some_and(|give_up| Instant::now() >= give_up) {
                return Err(Error::new(
                    ErrorKind::Locked,
                    format!(
                        "cannot compact {}: read transactions stayed open for {:?}; {} is unchanged",
                        self.path.display(),
                        self.write_timeout,
                        self.path.display()
                    ),
                ));
            }
            std::thread::sleep(pause);
            pause = pause.saturating_mul(2).min(LONGEST_BUSY_PAUSE);
        }
    }

    fn after_swap(&self, options: &crate::Options) -> Result<()> {
        let features = self.store.superblock().map_err(Error::storage)?.features;
        self.lsm_tables.store(features.incompatible & Features::LSM_TABLES != 0, Ordering::Release);
        self.store
            .set_durability(options.durability.to_storage())
            .and_then(|()| self.store.set_snapshot_memory(CacheSize::Bytes(options.snapshot_memory())))
            .map_err(Error::storage)?;
        self.set_power_source(self.power_source())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Database, ErrorKind, Options};
    use std::time::Duration;

    fn fresh(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!("eggdb-online-compaction-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn fill_and_thin(db: &Database) {
        db.write(|tx| {
            for i in 0..2_000 {
                tx.put(format!("key{i:04}"), [7u8; 200])?;
            }
            Ok(())
        })
        .unwrap();
        db.write(|tx| {
            for i in 10..2_000 {
                tx.delete(format!("key{i:04}"))?;
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_compacted_file_goes_on_serving_and_opens_again() {
        let directory = fresh("serves");
        let path = directory.join("live.eggdb");
        let db = Database::open(&path).unwrap();
        fill_and_thin(&db);
        let report = db.compact_in_place().unwrap();
        assert!(report.bytes_after < report.bytes_before);
        assert_eq!(report.entries, 10);
        db.put("after", "1").unwrap();
        assert_eq!(db.read(|tx| tx.scan_prefix("").collect::<crate::Result<Vec<_>>>()).unwrap().len(), 11);
        assert_eq!(Database::open(&path).unwrap_err().kind(), ErrorKind::Locked);
        db.compact_in_place().unwrap();
        db.put("again", "2").unwrap();
        drop(db);
        assert!(!directory.join("live.eggdb.compacted").exists());
        assert!(!directory.join("live.eggdb.compacting").exists());
        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.get("after").unwrap(), Some(b"1".to_vec()));
        assert_eq!(reopened.get("again").unwrap(), Some(b"2".to_vec()));
        drop(reopened);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_open_reader_keeps_its_file_and_the_compaction_gives_up() {
        let directory = fresh("reader");
        let db = Database::open_with(directory.join("live.eggdb"), Options::new().write_timeout(Duration::from_millis(50))).unwrap();
        fill_and_thin(&db);
        let reader = db.begin_read().unwrap();
        assert_eq!(db.compact_in_place().unwrap_err().kind(), ErrorKind::Locked);
        assert_eq!(reader.get("key0003").unwrap(), Some(vec![7u8; 200]));
        assert!(!directory.join("live.eggdb.compacted").exists());
        drop(reader);
        db.compact_in_place().unwrap();
        drop(db);
        assert_eq!(Database::in_memory().unwrap().compact_in_place().unwrap_err().kind(), ErrorKind::InvalidOption);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_change_archive_reaches_across_a_compaction() {
        let directory = fresh("archive");
        let archive = directory.join("changes");
        let path = directory.join("live.eggdb");
        let options = || Options::new().archive_changes_to(&archive);
        let db = Database::open_with(&path, options()).unwrap();
        db.put("a", "1").unwrap();
        let snapshot = db.backup_to(directory.join("snapshot.eggdb")).unwrap();
        db.put("b", "2").unwrap();
        db.compact_in_place().unwrap();
        drop(db);
        let db = Database::open_with(&path, options()).unwrap();
        db.put("c", "3").unwrap();
        drop(db);
        let restored = Database::open(directory.join("snapshot.eggdb")).unwrap();
        crate::replay_changes(&restored, &archive, snapshot.stamp, None).unwrap();
        assert_eq!(restored.get("b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(restored.get("c").unwrap(), Some(b"3".to_vec()));
        drop(restored);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
