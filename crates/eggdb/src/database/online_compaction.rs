use super::{
    COMPACTION_STAGING_SUFFIX, Database, FIRST_BUSY_PAUSE, LONGEST_BUSY_PAUSE, open_or_create,
    staging_path,
};
use crate::error::{Error, ErrorKind, Result};
use crate::key_store::store_failure;
use crate::options::EncryptionKey;
use eggdb_platform::time::Instant;
use eggdb_platform::{FileSystem, OsFileSystem, OsMemory};
use eggdb_storage::{
    CacheSize, CommitStamp, CopyDestination, CopyKey, Features, PageKey, StorageError,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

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
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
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
    ///
    /// An encrypted file is rewritten under the same key with a new page key, so every page is
    /// encrypted afresh.
    pub fn compact_in_place(&self) -> Result<OnlineCompactReport> {
        self.rewrite_in_place(CopyKey::Same)
    }

    /// Encrypts the database's file with `key` while the database stays open, by rewriting it as
    /// [`Database::compact_in_place`] does: a plain file becomes an encrypted one, and an
    /// encrypted file gets a new page key under the new key. Open it with `key` from now on. The
    /// blocks the old file took on the disk are free, not erased.
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let path = std::env::temp_dir().join(format!("eggdb-doc-encrypt-{}.db", std::process::id()));
    /// let db = eggdb::Database::open(&path)?;
    /// db.put("card", "4111")?;
    /// db.encrypt_in_place([7; 32])?;
    /// db.change_key([8; 32])?;
    /// drop(db);
    /// assert!(eggdb::Database::open(&path).is_err());
    /// let options = eggdb::Options::new().encryption_key([8; 32]);
    /// assert_eq!(eggdb::Database::open_with(&path, options)?.get("card")?, Some(b"4111".to_vec()));
    /// # std::fs::remove_file(&path)?;
    /// # Ok(()) }
    /// ```
    pub fn encrypt_in_place(&self, key: [u8; 32]) -> Result<OnlineCompactReport> {
        self.rewrite_in_place(CopyKey::Use(key))
    }

    /// Rewrites the database's file without encryption while the database stays open. It opens
    /// without a key from now on.
    pub fn decrypt_in_place(&self) -> Result<OnlineCompactReport> {
        self.rewrite_in_place(CopyKey::None)
    }

    /// Makes `key` the key the encrypted database opens with, while it stays open. Only the
    /// file's header is written: the pages keep their page key, which the header holds encrypted
    /// with the user's key. [`Database::compact_in_place`] renews the page key too. A file
    /// an earlier release encrypted has no page key of its own and is rewritten once, as
    /// [`Database::encrypt_in_place`] does. A database that is not encrypted is refused with
    /// [`ErrorKind::InvalidOption`].
    pub fn change_key(&self, key: [u8; 32]) -> Result<()> {
        self.check_rewritable()?;
        let turn = self.writer.take(self.write_timeout)?;
        let wrapping = PageKey::new(&key).map_err(Error::storage)?;
        match self.store.change_key(wrapping) {
            Ok(()) => {
                self.remember_key(Some(key));
                Ok(())
            }
            Err(StorageError::KeyNotWrapped) => {
                drop(turn);
                self.encrypt_in_place(key).map(|_| ())
            }
            Err(error) => Err(Error::storage(error)),
        }
    }

    /// Encrypts the database with the key in its [`KeyStore`](crate::KeyStore), or with a new one put
    /// there, while it stays open. Does nothing for one that is encrypted. Needs
    /// [`Options::key_store`](crate::Options::key_store), else it is refused with
    /// [`ErrorKind::InvalidOption`].
    pub fn turn_encryption_on(&self) -> Result<()> {
        if self.is_encrypted() {
            return Ok(());
        }
        let store = self.key_store()?;
        if let Some(key) = store.key().map_err(store_failure)? {
            return self.encrypt_in_place(key).map(|_| ());
        }
        let key = crate::key_store::random_key()?;
        store.stage(&key).map_err(store_failure)?;
        self.encrypt_in_place(key)?;
        store.adopt().map_err(store_failure)
    }

    /// Changes the key of the encrypted database to a new random one, put in its
    /// [`KeyStore`](crate::KeyStore), as [`Database::change_key`] does.
    pub fn rotate_key(&self) -> Result<()> {
        let key = crate::key_store::random_key()?;
        self.change_stored_key(key)
    }

    /// Changes the key of the encrypted database to `key`, in its file and in its
    /// [`KeyStore`](crate::KeyStore) when it has one.
    pub fn change_stored_key(&self, key: [u8; 32]) -> Result<()> {
        if !self.is_encrypted() {
            return Err(Error::storage(StorageError::NotEncrypted));
        }
        let store = self.key_store()?;
        store.stage(&key).map_err(store_failure)?;
        self.change_key(key)?;
        store.adopt().map_err(store_failure)
    }

    /// Whether the database was opened with a place to keep its key in.
    pub fn has_key_store(&self) -> bool {
        self.key_store().is_ok()
    }

    fn key_store(&self) -> Result<Arc<dyn crate::KeyStore>> {
        self.file_options
            .as_ref()
            .and_then(|options| {
                let options = options.lock().unwrap_or_else(PoisonError::into_inner);
                options.key_store.store().map(Arc::clone)
            })
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidOption,
                    "the database was opened without a place to keep its key: name one with Options::key_store, or --key-store on the command line",
                )
            })
    }

    /// Whether the database's pages are encrypted.
    pub fn is_encrypted(&self) -> bool {
        self.encrypted.load(Ordering::Acquire)
    }

    fn remember_key(&self, key: Option<[u8; 32]>) {
        self.encrypted.store(key.is_some(), Ordering::Release);
        if let Some(options) = &self.file_options {
            let mut options = options.lock().unwrap_or_else(PoisonError::into_inner);
            options.encryption_key = key.map(EncryptionKey);
        }
    }

    fn check_rewritable(&self) -> Result<crate::Options> {
        let Some(options) = self.file_options.as_ref().filter(|_| !self.read_only) else {
            return Err(Error::new(
                ErrorKind::InvalidOption,
                "only a database opened for writing from a file of its own is compacted or given another key while it is open",
            ));
        };
        if let Some(reason) = self.fenced() {
            return Err(Error::new(ErrorKind::ReadOnly, reason));
        }
        Ok(options
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    fn rewrite_in_place(&self, key: CopyKey) -> Result<OnlineCompactReport> {
        self.check_rewritable()?;
        let turn = self.writer.take(self.write_timeout)?;
        let mut options = self.check_rewritable()?;
        match key {
            CopyKey::Same => {}
            CopyKey::None => options.encryption_key = None,
            CopyKey::Use(key) => options.encryption_key = Some(EncryptionKey(key)),
        }
        let options = &options;
        let staging = staging_path(&self.path, COMPACTION_STAGING_SUFFIX);
        let compacted: PathBuf = staging_path(&self.path, COMPACTED_SUFFIX);
        let _ = OsFileSystem::new().remove_file(&staging);
        let before = self.store.superblock().map_err(Error::storage)?;
        let lsm_roots = self.lsm_root_range();
        let destination = CopyDestination {
            path: &compacted,
            staging: &staging,
            replaces: true,
            lsm_roots: lsm_roots
                .as_ref()
                .map(|(start, end)| (start.as_slice(), end.as_slice())),
            key,
        };
        let snapshot = self.store.begin_read().map_err(Error::storage)?;
        let report = snapshot
            .copy_to(
                &OsFileSystem::new(),
                &OsMemory::new(),
                Arc::clone(&self.clock.0),
                destination,
            )
            .map_err(|failure| self.compaction_failure(failure, destination))?;
        drop(snapshot);
        let mut unplaced = RemovedUnlessPlaced {
            path: &compacted,
            placed: false,
        };
        let file = open_or_create(
            &compacted,
            &options.clone().create_if_missing(false),
            self.page_size,
        )
        .map_err(Error::storage)?;
        let cache = Self::page_cache_over(file, &self.path, options)?;
        self.swap_to(cache, &mut unplaced)?;
        drop(unplaced);
        self.remember_key(options.encryption_key.as_ref().map(|key| key.0));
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
        self.lsm_tables.store(
            features.incompatible & Features::LSM_TABLES != 0,
            Ordering::Release,
        );
        self.store
            .set_durability(options.durability.to_storage())
            .and_then(|()| {
                self.store
                    .set_snapshot_memory(CacheSize::Bytes(options.snapshot_memory()))
            })
            .map_err(Error::storage)?;
        self.set_power_source(self.power_source())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Database, ErrorKind, Options};
    use std::time::Duration;

    fn fresh(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "eggdb-online-compaction-{name}-{}",
            std::process::id()
        ));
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
        assert_eq!(
            db.read(|tx| tx.scan_prefix("").collect::<crate::Result<Vec<_>>>())
                .unwrap()
                .len(),
            11
        );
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
        let db = Database::open_with(
            directory.join("live.eggdb"),
            Options::new().write_timeout(Duration::from_millis(50)),
        )
        .unwrap();
        fill_and_thin(&db);
        let reader = db.begin_read().unwrap();
        assert_eq!(db.compact_in_place().unwrap_err().kind(), ErrorKind::Locked);
        assert_eq!(reader.get("key0003").unwrap(), Some(vec![7u8; 200]));
        assert!(!directory.join("live.eggdb.compacted").exists());
        drop(reader);
        db.compact_in_place().unwrap();
        drop(db);
        assert_eq!(
            Database::in_memory()
                .unwrap()
                .compact_in_place()
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidOption
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn with_key(key: u8) -> Options {
        Options::new().encryption_key([key; 32])
    }

    fn holds(path: &std::path::Path, text: &[u8]) -> bool {
        std::fs::read(path)
            .unwrap()
            .windows(text.len())
            .any(|window| window == text)
    }

    #[test]
    fn a_plain_file_is_encrypted_rekeyed_and_decrypted_while_open() {
        let directory = fresh("rekey");
        let path = directory.join("live.eggdb");
        let db = Database::open(&path).unwrap();
        db.put("card", "4111 1111 1111 1111").unwrap();
        assert_eq!(
            db.change_key([1; 32]).unwrap_err().kind(),
            ErrorKind::InvalidOption
        );
        assert!(!db.is_encrypted());
        db.encrypt_in_place([1; 32]).unwrap();
        assert!(db.is_encrypted());
        db.put("phone", "555 0100 2003").unwrap();
        assert!(!holds(&path, b"4111 1111 1111 1111") && !holds(&path, b"555 0100 2003"));
        db.change_key([2; 32]).unwrap();
        db.put("later", "1").unwrap();
        db.compact_in_place().unwrap();
        drop(db);
        assert_eq!(
            Database::open_with(&path, with_key(1)).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        let db = Database::open_with(&path, with_key(2)).unwrap();
        assert_eq!(db.get("later").unwrap(), Some(b"1".to_vec()));
        db.decrypt_in_place().unwrap();
        db.put("plain", "again").unwrap();
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(
            db.get("card").unwrap(),
            Some(b"4111 1111 1111 1111".to_vec())
        );
        assert_eq!(db.get("plain").unwrap(), Some(b"again".to_vec()));
        assert_eq!(db.check().unwrap().entries, 4);
        drop(db);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_changed_key_survives_a_stop_without_a_checkpoint() {
        let directory = fresh("rekey-stop");
        let path = directory.join("live.eggdb");
        let db = Database::open_with(&path, with_key(1)).unwrap();
        db.put("before", "1").unwrap();
        db.change_key([2; 32]).unwrap();
        db.put("after", "2").unwrap();
        let stopped = directory.join("stopped.eggdb");
        std::fs::copy(&path, &stopped).unwrap();
        drop(db);
        assert_eq!(
            Database::open_with(&stopped, with_key(1))
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        let db = Database::open_with(&stopped, with_key(2)).unwrap();
        assert_eq!(db.get("before").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get("after").unwrap(), Some(b"2".to_vec()));
        drop(db);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_backup_of_an_encrypted_file_opens_with_the_same_key_and_shares_no_page() {
        let directory = fresh("backup-key");
        let path = directory.join("live.eggdb");
        let copy = directory.join("copy.eggdb");
        let db = Database::open_with(&path, with_key(1)).unwrap();
        db.write(|tx| (0..500).try_for_each(|i| tx.put(format!("key{i:04}"), [7u8; 100])))
            .unwrap();
        db.backup_to(&copy).unwrap();
        drop(db);
        let (original, copied) = (std::fs::read(&path).unwrap(), std::fs::read(&copy).unwrap());
        let sealed: std::collections::HashSet<&[u8]> = original
            .chunks_exact(4096)
            .filter(|page| page.iter().any(|byte| *byte != 0))
            .collect();
        assert!(!copied.chunks_exact(4096).any(|page| sealed.contains(page)));
        let copy = Database::open_with(&copy, with_key(1)).unwrap();
        assert_eq!(copy.check().unwrap().entries, 500);
        drop(copy);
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
