use crate::collection;
use crate::collection_counts::{EntryCount, KeptCounts};
use crate::database::Database;
use crate::error::{Error, ErrorKind, Result};
use crate::expiry::{self, Moment};
use crate::lsm_tables::{self, LsmRoutes};
use crate::scan::{KeyRange, Reader, Scan};
use crate::writer_slot::WriterTurn;
use eggdb_platform::DatabaseFile;
use eggdb_storage::{BTree, CommitStamp, Features, LsmTree};
use std::ops::Bound;

/// A consistent, read-only view of a [`Database`]: the last commit before
/// [`Database::begin_read`], unchanged by any commit after it, for as long as it lives.
///
/// Any number of read transactions can be open at once, on any thread, alongside the write
/// transaction; none of them waits for another. Dropping it ends it. A read transaction that
/// lives across many commits keeps the pages it still needs in the snapshot memory (see
/// [`Options::snapshot_memory_bytes`](crate::Options::snapshot_memory_bytes)); if the writer
/// needs that memory, it expires, and its reads fail with
/// [`ErrorKind::SnapshotTooOld`](crate::ErrorKind::SnapshotTooOld).
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let path = std::env::temp_dir().join(format!("eggdb-doc-read-tx-{}.db", std::process::id()));
/// let db = eggdb::Database::open(&path)?;
/// db.put("color", "red")?;
/// let before = db.begin_read()?;
/// db.put("color", "blue")?;
/// assert_eq!(before.get("color")?, Some(b"red".to_vec()));
/// assert_eq!(db.get("color")?, Some(b"blue".to_vec()));
/// # drop(before);
/// # drop(db);
/// # std::fs::remove_file(&path)?;
/// # Ok(()) }
/// ```
pub struct ReadTransaction<'db> {
    inner: eggdb_storage::ReadTransaction<'db, DatabaseFile>,
    tree: Option<BTree>,
    lsm: LsmRoutes,
    expiry_now: Option<Moment>,
    database_address: usize,
}

impl<'db> ReadTransaction<'db> {
    pub(crate) fn begin(database: &'db Database) -> Result<Self> {
        let inner = database.store().begin_read().map_err(Error::storage)?;
        Self::over(database, inner)
    }

    pub(crate) fn begin_from(
        database: &'db Database,
        token: eggdb_storage::SnapshotToken,
    ) -> Result<Self> {
        let inner = database
            .store()
            .begin_read_from(token)
            .map_err(Error::storage)?;
        Self::over(database, inner)
    }

    pub(crate) fn inspect_page(
        &self,
        page: Option<u64>,
    ) -> Result<Option<eggdb_storage::PageInspection>> {
        let Some(page) = page.or_else(|| self.tree.map(|tree| tree.root())) else {
            return Ok(None);
        };
        self.inner.inspect_page(page).map_err(Error::storage)
    }

    pub(crate) fn snapshot_token(&self) -> eggdb_storage::SnapshotToken {
        self.inner.token()
    }

    fn over(
        database: &'db Database,
        inner: eggdb_storage::ReadTransaction<'db, DatabaseFile>,
    ) -> Result<Self> {
        let tree = database.tree_at(inner.catalog_root(), |root| inner.open_tree(root))?;
        let expiry_now = database
            .has_expiring_keys()
            .then(|| database.now_after(inner.stamp()));
        let lsm = if database.has_lsm_tables() {
            LsmRoutes::load(Reader::Snapshot(&inner), tree)?
        } else {
            LsmRoutes::default()
        };
        Ok(Self {
            inner,
            tree,
            lsm,
            expiry_now,
            database_address: std::ptr::from_ref(database).addr(),
        })
    }

    pub(crate) fn database_address(&self) -> usize {
        self.database_address
    }

    /// The value stored under `key` in the default key space, or `None` when the key is
    /// absent or has expired. Keys of [collections](Self::collection) are not in the default
    /// key space.
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let key = key.as_ref();
        if collection::is_reserved(key) {
            return Ok(None);
        }
        self.get_live(key)
    }

    pub(crate) fn get_raw(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(lsm) = self.lsm.route(key) {
            return self.reader().lsm_get(&lsm, key);
        }
        let Some(tree) = &self.tree else {
            return Ok(None);
        };
        self.reader().get(tree, key)
    }

    /// A reader of the value stored under `key` in the default key space, or `None` when the
    /// key is absent or has expired. A value on overflow pages is read a page at a time as the
    /// reader is read, so a value of any size is streamed without being held whole in memory.
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let path = std::env::temp_dir().join(format!("eggdb-doc-get-reader-{}.db", std::process::id()));
    /// use std::io::Read;
    /// let db = eggdb::Database::open(&path)?;
    /// db.put("big", vec![7u8; 100_000])?;
    /// let tx = db.begin_read()?;
    /// let mut reader = tx.get_reader("big")?.expect("stored above");
    /// assert_eq!(reader.len(), 100_000);
    /// let mut first = [0u8; 10];
    /// reader.read_exact(&mut first)?;
    /// assert_eq!(first, [7u8; 10]);
    /// # drop(reader);
    /// # drop(tx);
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok(()) }
    /// ```
    pub fn get_reader(&self, key: impl AsRef<[u8]>) -> Result<Option<ValueReader<'_>>> {
        let key = key.as_ref();
        let Some(tree) = &self.tree else {
            return Ok(None);
        };
        if collection::is_reserved(key) || self.has_expired(key)? {
            return Ok(None);
        }
        let reader = self.inner.value_reader(tree, key).map_err(Error::storage)?;
        Ok(reader.map(|inner| ValueReader { inner }))
    }

    pub(crate) fn get_live(&self, stored: &[u8]) -> Result<Option<Vec<u8>>> {
        let value = self.get_raw(stored)?;
        if value.is_some() && self.has_expired(stored)? {
            return Ok(None);
        }
        Ok(value)
    }

    pub(crate) fn get_live_with<R>(
        &self,
        stored: &[u8],
        read: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        if let Some(lsm) = self.lsm.route(stored) {
            return Ok(self
                .reader()
                .lsm_get(&lsm, stored)?
                .map(|value| read(&value)));
        }
        let Some(tree) = &self.tree else {
            return Ok(None);
        };
        if self.has_expired(stored)? {
            return Ok(None);
        }
        self.reader().get_with(tree, stored, read)
    }

    fn has_expired(&self, stored: &[u8]) -> Result<bool> {
        match (&self.tree, self.expiry_now) {
            (Some(tree), Some(now)) => expiry::has_expired(self.reader(), tree, stored, now),
            _ => Ok(false),
        }
    }

    pub(crate) fn reader(&self) -> Reader<'_> {
        Reader::Snapshot(&self.inner)
    }

    pub(crate) fn tree(&self) -> Option<BTree> {
        self.tree
    }

    pub(crate) fn expiry_now(&self) -> Option<Moment> {
        self.expiry_now
    }

    /// Calls `read` with the value stored under `key` where it lies, without copying it out,
    /// and returns what `read` returns, or `None` when the key is absent. The database is held
    /// while `read` runs, so `read` must not use the same database: beginning, using or
    /// dropping one of its transactions inside it deadlocks.
    pub fn get_with<R>(
        &self,
        key: impl AsRef<[u8]>,
        read: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let key = key.as_ref();
        if collection::is_reserved(key) {
            return Ok(None);
        }
        self.get_live_with(key, read)
    }

    /// The entries of the default key space with keys in `range`, in key order; `.rev()`
    /// gives them largest key first. Expired keys are left out. See [`Scan`] and
    /// [`KeyRange`].
    pub fn scan(&self, range: impl KeyRange) -> Scan<'_> {
        Scan::between(Reader::Snapshot(&self.inner), self.tree, &range)
            .over_lsm_tables(&self.lsm)
            .hiding_expired(self.expiry_now)
    }

    /// The entries of the default key space whose keys start with `prefix`, in key order;
    /// `.rev()` gives them largest key first. The empty prefix scans every entry. Expired keys
    /// are left out.
    pub fn scan_prefix(&self, prefix: impl AsRef<[u8]>) -> Scan<'_> {
        Scan::prefix(Reader::Snapshot(&self.inner), self.tree, prefix.as_ref())
            .over_lsm_tables(&self.lsm)
            .hiding_expired(self.expiry_now)
    }

    /// The stamp of the commit this transaction sees, or [`CommitStamp::NONE`] when nothing
    /// was committed to the database before it began.
    pub(crate) fn raw_scan(&self) -> Scan<'_> {
        if self.lsm.is_empty() {
            return Scan::within_between(self.reader(), self.tree(), b"", &..);
        }
        let segments = vec![
            (
                Bound::Unbounded,
                Bound::Excluded(lsm_tables::routes_start()),
            ),
            (Bound::Included(lsm_tables::routes_end()), Bound::Unbounded),
        ];
        Scan::over_segments(self.reader(), self.tree(), segments).over_lsm_tables(&self.lsm)
    }

    pub fn stamp(&self) -> CommitStamp {
        self.inner.stamp()
    }
}

impl std::fmt::Debug for ReadTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadTransaction")
            .field("stamp", &self.stamp())
            .finish_non_exhaustive()
    }
}

/// The one open write transaction of a [`Database`], from [`Database::begin_write`]. It sees
/// the last commit and its own changes; nobody else sees them before
/// [`WriteTransaction::commit`].
///
/// **Ending it.** [`WriteTransaction::commit`] makes every change visible and durable as the
/// database's [`Durability`](crate::Durability) promises, atomically: after a crash, the
/// database holds all of them or none. [`WriteTransaction::rollback`] drops them, and so
/// does dropping the transaction, for example when `?` returns early.
///
/// **Failures.** A key or value over the size limits fails with
/// [`ErrorKind::TooLarge`](crate::ErrorKind::TooLarge) and changes nothing, and the
/// transaction stays open. Any other failure of a change, such as
/// [`ErrorKind::CacheFull`](crate::ErrorKind::CacheFull) when the transaction outgrows the
/// page cache, rolls the whole transaction back at once: every later call fails with
/// [`ErrorKind::TransactionFailed`](crate::ErrorKind::TransactionFailed), and the next writer
/// can begin.
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let path = std::env::temp_dir().join(format!("eggdb-doc-write-tx-{}.db", std::process::id()));
/// let db = eggdb::Database::open(&path)?;
/// let mut tx = db.begin_write()?;
/// tx.put("a", "1")?;
/// tx.put("b", "2")?;
/// assert!(tx.delete("a")?);
/// assert_eq!(tx.get("b")?, Some(b"2".to_vec()));
/// tx.commit()?;
/// assert_eq!(db.get("a")?, None);
/// # drop(db);
/// # std::fs::remove_file(&path)?;
/// # Ok(()) }
/// ```
pub struct WriteTransaction<'db> {
    database: &'db Database,
    inner: eggdb_storage::WriteTransaction<'db, DatabaseFile>,
    tree: Option<BTree>,
    lsm: LsmRoutes,
    adds_lsm_tables: bool,
    created_tree: bool,
    now: Moment,
    adds_expiring_keys: bool,
    adds_collection_counts: bool,
    sweeps_on_commit: bool,
    journal: Option<Vec<StoredChange>>,
    counts: KeptCounts,
    archived_keys: Option<Vec<Vec<u8>>>,
    captured: Option<std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    sqlite_file: Option<crate::sqlite_link::FileTransaction<'db>>,
    prepared_gid: Option<String>,
    turn: WriterTurn<'db>,
}

pub(crate) type StoredChange = (Vec<u8>, Option<Vec<u8>>);

impl<'db> WriteTransaction<'db> {
    pub(crate) fn begin(
        database: &'db Database,
        turn: WriterTurn<'db>,
        sqlite_file: Option<crate::sqlite_link::FileTransaction<'db>>,
    ) -> Result<Self> {
        let inner = database.store().begin_write().map_err(Error::storage)?;
        let tree = database.tree_at(inner.catalog_root(), |root| inner.open_tree(root))?;
        let now = database.now_after(inner.began_after());
        let lsm = if database.has_lsm_tables() {
            LsmRoutes::load(Reader::Writer(&inner), tree)?
        } else {
            LsmRoutes::default()
        };
        Ok(Self {
            database,
            inner,
            tree,
            lsm,
            adds_lsm_tables: false,
            created_tree: false,
            now,
            adds_expiring_keys: false,
            adds_collection_counts: false,
            sweeps_on_commit: true,
            journal: None,
            counts: KeptCounts::default(),
            archived_keys: (database.change_archive().is_some() || database.primary().is_some())
                .then(Vec::new),
            captured: database
                .row_capture()
                .map(|_| std::collections::BTreeMap::new()),
            prepared_gid: None,
            sqlite_file,
            turn,
        })
    }

    /// The value stored under `key` in the default key space, this transaction's changes
    /// included, or `None` when the key is absent or has expired.
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let key = key.as_ref();
        if collection::is_reserved(key) {
            return Ok(None);
        }
        self.get_live(key)
    }

    pub(crate) fn get_raw(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(lsm) = self.lsm.route(key) {
            return self.reader().lsm_get(&lsm, key);
        }
        let Some(tree) = &self.tree else {
            return Ok(None);
        };
        self.reader().get(tree, key)
    }

    pub(crate) fn reader(&self) -> Reader<'_> {
        Reader::Writer(&self.inner)
    }

    /// A reader of the value stored under `key` in the default key space, this transaction's
    /// changes included, or `None` when the key is absent or has expired (see
    /// [`ReadTransaction::get_reader`]).
    pub fn get_reader(&self, key: impl AsRef<[u8]>) -> Result<Option<ValueReader<'_>>> {
        let key = key.as_ref();
        let Some(tree) = &self.tree else {
            return Ok(None);
        };
        if collection::is_reserved(key) || self.get_live_with(key, |_| ())?.is_none() {
            return Ok(None);
        }
        let reader = self.inner.value_reader(tree, key).map_err(Error::storage)?;
        Ok(reader.map(|inner| ValueReader { inner }))
    }

    /// Stores the `len` bytes read from `source` under `key` in the default key space, as
    /// [`put`](Self::put) stores a value in hand, without holding the value whole in memory: a
    /// value too large for its leaf is written to overflow pages a page at a time as it is
    /// read. Limits are those of [`put`](Self::put), checked before anything is read. A source
    /// that fails, ends before `len` bytes or holds more rolls the transaction back.
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let path = std::env::temp_dir().join(format!("eggdb-doc-put-reader-{}.db", std::process::id()));
    /// let db = eggdb::Database::open(&path)?;
    /// let mut tx = db.begin_write()?;
    /// let value = vec![3u8; 50_000];
    /// tx.put_reader("big", value.len() as u64, &mut value.as_slice())?;
    /// tx.commit()?;
    /// assert_eq!(db.get("big")?, Some(value));
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok(()) }
    /// ```
    pub fn put_reader(
        &mut self,
        key: impl AsRef<[u8]>,
        len: u64,
        source: &mut impl std::io::Read,
    ) -> Result<()> {
        let key = key.as_ref();
        collection::refuse_reserved(key)?;
        self.put_live_from_reader(key, len, source)
    }

    pub(crate) fn put_raw_from_reader(
        &mut self,
        key: &[u8],
        len: u64,
        source: &mut dyn std::io::Read,
    ) -> Result<()> {
        if collection::counted_number(key).is_some() {
            return Err(Error::new(
                ErrorKind::ReservedKey,
                "a collection's entry count is written whole by EggDB, never streamed",
            ));
        }
        if let Some(lsm) = self.lsm.route(key) {
            let value = read_whole(len, source)?;
            return self.put_in_lsm(lsm, key, &value);
        }
        self.note_captured(key)?;
        let previous = self.previous_for_journal(key)?;
        let kept = self.kept_entry(key)?;
        let before = self.value_len_if(kept, key)?;
        let tree = match self.tree {
            Some(tree) => tree,
            None => {
                let length = usize::try_from(len).unwrap_or(usize::MAX);
                self.inner
                    .check_fits_len(key, length)
                    .map_err(Error::storage)?;
                self.create_tree()?
            }
        };
        self.inner
            .put_from_reader(&tree, key, len, source)
            .map_err(Error::storage)?;
        self.note_change(key, previous);
        self.note_archived(key);
        if let Some((number, key_bytes)) = kept {
            self.counts.change(number, key_bytes, before, Some(len));
        }
        Ok(())
    }

    pub(crate) fn tree(&self) -> Option<BTree> {
        self.tree
    }

    pub(crate) fn database(&self) -> &'db Database {
        self.database
    }

    pub(crate) fn max_key_bytes(&self) -> usize {
        self.database.max_key_bytes()
    }

    pub(crate) fn now(&self) -> Moment {
        self.now
    }

    pub(crate) fn expiry_now(&self) -> Option<Moment> {
        self.database.has_expiring_keys().then_some(self.now)
    }

    pub(crate) fn note_expiring_keys(&mut self) {
        self.adds_expiring_keys = true;
        self.database.note_expiring_keys();
    }

    pub(crate) fn skip_sweep_on_commit(&mut self) {
        self.sweeps_on_commit = false;
    }

    /// Calls `read` with the value stored under `key`, this transaction's changes included,
    /// where it lies, and returns what `read` returns, or `None` when the key is absent. As
    /// with [`ReadTransaction::get_with`], `read` must not use the same database.
    pub fn get_with<R>(
        &self,
        key: impl AsRef<[u8]>,
        read: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let key = key.as_ref();
        if collection::is_reserved(key) {
            return Ok(None);
        }
        self.get_live_with(key, read)
    }

    /// The entries of the default key space with keys in `range`, this transaction's changes
    /// included, in key order; `.rev()` gives them largest key first. Expired keys are left
    /// out. See [`Scan`] and [`KeyRange`].
    pub fn scan(&self, range: impl KeyRange) -> Scan<'_> {
        Scan::between(Reader::Writer(&self.inner), self.tree, &range)
            .over_lsm_tables(&self.lsm)
            .hiding_expired(self.expiry_now())
    }

    /// The entries of the default key space whose keys start with `prefix`, this transaction's
    /// changes included, in key order; `.rev()` gives them largest key first. The empty prefix
    /// scans every entry. Expired keys are left out.
    pub fn scan_prefix(&self, prefix: impl AsRef<[u8]>) -> Scan<'_> {
        Scan::prefix(Reader::Writer(&self.inner), self.tree, prefix.as_ref())
            .over_lsm_tables(&self.lsm)
            .hiding_expired(self.expiry_now())
    }

    /// Stores `value` under `key` in the default key space, replacing the value there. Any byte
    /// string is a key, the empty one included, up to [`Database::max_key_bytes`], except those
    /// that start with the bytes EggDB keeps for [collections](Self::collection), `0xff C O L
    /// 0x00`, which fail with [`ErrorKind::ReservedKey`](crate::ErrorKind::ReservedKey). Any
    /// byte string is a value, up to [`Database::max_value_bytes`]. The key loses any time to
    /// live it had (see [`put_with_expiry`](Self::put_with_expiry)).
    ///
    /// A value too large to sit beside its key in a B+tree leaf is stored on overflow pages
    /// of its own. Each of them stays in the page cache until the commit, like every page a
    /// write transaction changes, so a value also needs about its size in cache: one larger
    /// than [`Options::cache_bytes`](crate::Options::cache_bytes) allows fails with
    /// [`ErrorKind::TooLarge`](crate::ErrorKind::TooLarge) and changes nothing.
    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        let key = key.as_ref();
        collection::refuse_reserved(key)?;
        self.put_live(key, value.as_ref())
    }

    pub(crate) fn keep_local(&mut self) {
        self.archived_keys = None;
        self.captured = None;
    }

    pub(crate) fn put_raw(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if let Some(lsm) = self.lsm.route(key) {
            return self.put_in_lsm(lsm, key, value);
        }
        self.note_captured(key)?;
        let previous = self.previous_for_journal(key)?;
        let kept = self.kept_entry(key)?;
        let before = self.value_len_if(kept, key)?;
        let tree = match self.tree {
            Some(tree) => tree,
            None => {
                self.inner.check_fits(key, value).map_err(Error::storage)?;
                self.create_tree()?
            }
        };
        self.inner.put(&tree, key, value).map_err(Error::storage)?;
        self.note_change(key, previous);
        self.note_archived(key);
        if let Some((number, key_bytes)) = kept {
            self.counts
                .change(number, key_bytes, before, Some(value.len() as u64));
        }
        self.note_count_record(key, Some(value))
    }

    pub(crate) fn lsm_route(&self, key: &[u8]) -> Option<LsmTree> {
        self.lsm.route(key)
    }

    fn put_in_lsm(&mut self, lsm: LsmTree, key: &[u8], value: &[u8]) -> Result<()> {
        self.note_captured(key)?;
        let previous = self.previous_for_journal(key)?;
        self.inner
            .lsm_put(&lsm, key, value)
            .map_err(Error::storage)?;
        self.note_change(key, previous);
        self.note_archived(key);
        Ok(())
    }

    fn delete_in_lsm(&mut self, lsm: LsmTree, key: &[u8]) -> Result<bool> {
        self.note_captured(key)?;
        let previous = self.previous_for_journal(key)?;
        let deleted = self.inner.lsm_delete(&lsm, key).map_err(Error::storage)?;
        if deleted {
            self.note_change(key, previous);
            self.note_archived(key);
        }
        Ok(deleted)
    }

    /// Keeps every key that starts with `prefix` in an LSM tree of its own from now on, for a
    /// table created `WITH (storage = lsm)` (D1119): `false` when the prefix already has one.
    /// Refuses an empty or reserved prefix, one that overlaps another LSM table's, and one
    /// that already has keys, with [`ErrorKind::Other`].
    pub(crate) fn store_prefix_in_lsm_tree(&mut self, prefix: &[u8]) -> Result<bool> {
        if prefix.is_empty() || collection::is_reserved(prefix) {
            return Err(Error::new(
                ErrorKind::Other,
                "an LSM table needs a key prefix of its own outside the reserved keys",
            ));
        }
        if self.lsm.has(prefix) {
            return Ok(false);
        }
        if self.lsm.overlaps(prefix) {
            return Err(Error::new(
                ErrorKind::Other,
                "the key prefix overlaps another LSM table's",
            ));
        }
        let has_keys = Scan::prefix(self.reader(), self.tree, prefix)
            .next_entry()?
            .is_some();
        if has_keys {
            return Err(Error::new(
                ErrorKind::Other,
                "only an empty table moves to an LSM tree",
            ));
        }
        if self.tree.is_none() {
            self.create_tree()?;
        }
        let lsm = self.inner.create_lsm_tree().map_err(Error::storage)?;
        self.put_raw(&lsm_tables::route_key(prefix), &lsm.root().to_be_bytes())?;
        self.lsm.add(prefix.to_vec(), lsm);
        self.adds_lsm_tables = true;
        self.database.note_lsm_tables();
        Ok(true)
    }

    /// Removes every key SQL keeps, to read an SQLite file again.
    pub(crate) fn erase_sql(&mut self) -> Result<()> {
        const BATCH: usize = 1024;
        let mut end = eggdb_sql::RESERVED_KEY_PREFIX.to_vec();
        end.push(0xFF);
        loop {
            let mut keys = Vec::with_capacity(BATCH);
            let range = eggdb_sql::RESERVED_KEY_PREFIX.to_vec()..end.clone();
            for entry in Scan::within_between(self.reader(), self.tree(), b"", &range).take(BATCH) {
                keys.push(entry?.0);
            }
            if keys.is_empty() {
                return Ok(());
            }
            for key in &keys {
                self.delete_raw(key)?;
            }
        }
    }

    fn note_for_the_sqlite_file(&mut self, key: &[u8]) -> Result<()> {
        if self.sqlite_file.as_ref().is_none_or(|file| file.knows(key)) {
            return Ok(());
        }
        let before = self.get_raw(key)?;
        if let Some(file) = self.sqlite_file.as_mut() {
            file.note(key, before);
        }
        Ok(())
    }

    fn note_captured(&mut self, key: &[u8]) -> Result<()> {
        self.note_for_the_sqlite_file(key)?;
        let Some(filter) = self.database.row_capture() else {
            return Ok(());
        };
        if !filter(key)
            || self
                .captured
                .as_ref()
                .is_some_and(|captured| captured.contains_key(key))
        {
            return Ok(());
        }
        let before = self.get_raw(key)?;
        if let Some(captured) = self.captured.as_mut() {
            captured.insert(key.to_vec(), before);
        }
        Ok(())
    }

    /// Marks this commit as the `COMMIT PREPARED` of the transaction prepared under `gid`, so
    /// its captured changes carry that identifier for two-phase logical decoding (#318).
    pub(crate) fn commit_as_prepared(&mut self, gid: &str) {
        self.prepared_gid = Some(gid.to_owned());
    }

    fn write_capture_record(&mut self) -> Result<()> {
        let Some(captured) = self.captured.take() else {
            return Ok(());
        };
        let mut keys = Vec::with_capacity(captured.len());
        let mut definitions = Vec::new();
        for (key, before) in captured {
            let after = self.get_raw(&key)?;
            if before == after {
                continue;
            }
            if eggdb_sql::cdc::is_definition_key(&key) {
                definitions.push((key, before, after));
            } else {
                keys.push((key, before, after));
            }
        }
        if keys.is_empty() && definitions.is_empty() {
            return Ok(());
        }
        let sequence = self.next_capture_sequence()?;
        let history = eggdb_sql::cdc::definition_history(sequence, &definitions);
        if keys.is_empty() && history.is_empty() {
            return Ok(());
        }
        for (key, value) in &history {
            self.put_raw(key, value)?;
        }
        let mut record_key = eggdb_sql::cdc::CAPTURE_PREFIX.to_vec();
        record_key.extend_from_slice(&sequence.to_be_bytes());
        let record = match &self.prepared_gid {
            Some(gid) => eggdb_sql::cdc::encode_capture_prepared(&keys, gid),
            None => eggdb_sql::cdc::encode_capture(&keys),
        };
        self.put_raw(&record_key, &record)
    }

    fn next_capture_sequence(&self) -> Result<u64> {
        let mut end = eggdb_sql::cdc::CAPTURE_PREFIX.to_vec();
        end.push(0xFF);
        let last = Scan::within_between(
            self.reader(),
            self.tree(),
            b"",
            &(eggdb_sql::cdc::CAPTURE_PREFIX.to_vec()..end),
        )
        .next_back()
        .transpose()?
        .and_then(|(key, _)| {
            key.get(eggdb_sql::cdc::CAPTURE_PREFIX.len()..)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u64::from_be_bytes)
        });
        if let Some(last) = last {
            return Ok(last + 1);
        }
        let mut passed = 0;
        for prefix in eggdb_sql::cdc::CAPTURE_CONSUMER_PREFIXES {
            let mut end = prefix.to_vec();
            end.push(0xFF);
            for entry in
                Scan::within_between(self.reader(), self.tree(), b"", &(prefix.to_vec()..end))
            {
                let (_, position) = entry?;
                passed = position
                    .get(..8)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map_or(passed, |bytes| passed.max(u64::from_le_bytes(bytes)));
            }
        }
        Ok(passed + 1)
    }

    fn note_archived(&mut self, key: &[u8]) {
        if let Some(keys) = self.archived_keys.as_mut() {
            keys.push(key.to_vec());
        }
    }

    fn archived_changes(&self) -> Result<Option<Vec<crate::change_archive::ArchivedChange>>> {
        let Some(keys) = &self.archived_keys else {
            return Ok(None);
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut changes = Vec::new();
        for key in keys {
            if seen.insert(key.as_slice()) {
                changes.push((key.clone(), self.get_raw(key)?));
            }
        }
        Ok(Some(changes))
    }

    fn previous_for_journal(&self, key: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
        if self.journal.is_none() {
            return Ok(None);
        }
        let kept = collection::counted_number(key).and_then(|number| self.counts.kept(number));
        match kept {
            Some(count) => Ok(Some(Some(count.record().to_vec()))),
            None => self.get_raw(key).map(Some),
        }
    }

    fn kept_entry(&mut self, key: &[u8]) -> Result<Option<(u32, u64)>> {
        let Some((number, key_bytes)) = collection::entry_number(key) else {
            return Ok(None);
        };
        Ok(self.kept_count(number)?.map(|_| (number, key_bytes)))
    }

    #[cfg(test)]
    pub(crate) fn put_unchecked(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        let tree = match self.tree {
            Some(tree) => tree,
            None => self.create_tree()?,
        };
        self.inner.put(&tree, key, value).map_err(Error::storage)
    }

    pub(crate) fn kept_count(&mut self, number: u32) -> Result<Option<EntryCount>> {
        if !self.counts.knows(number) {
            let record = self.get_raw(&collection::count_key(number))?;
            self.counts.learn(number, record.as_deref())?;
        }
        Ok(self.counts.kept(number))
    }

    fn value_len_if(&self, kept: Option<(u32, u64)>, key: &[u8]) -> Result<Option<u64>> {
        let (Some(_), Some(tree)) = (kept, &self.tree) else {
            return Ok(None);
        };
        self.inner.value_len(tree, key).map_err(Error::storage)
    }

    fn note_count_record(&mut self, key: &[u8], record: Option<&[u8]>) -> Result<()> {
        let Some(number) = collection::counted_number(key) else {
            return Ok(());
        };
        self.counts.learn(number, record)?;
        if record.is_some() {
            self.adds_collection_counts = true;
        }
        Ok(())
    }

    fn keep_changed_counts(&mut self) -> Result<()> {
        for (number, count) in self.counts.take_changed() {
            self.put_raw(&collection::count_key(number), &count.record())?;
        }
        Ok(())
    }

    fn note_change(&mut self, key: &[u8], previous: Option<Option<Vec<u8>>>) {
        if let (Some(journal), Some(previous)) = (self.journal.as_mut(), previous) {
            journal.push((key.to_vec(), previous));
        }
    }

    pub(crate) fn start_journal(&mut self) -> bool {
        if self.journal.is_some() {
            return false;
        }
        self.journal = Some(Vec::new());
        true
    }

    pub(crate) fn take_journal(&mut self) -> Vec<StoredChange> {
        self.journal.take().unwrap_or_default()
    }

    pub(crate) fn journaled<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> T,
    ) -> (T, Vec<StoredChange>) {
        self.journal = Some(Vec::new());
        let result = work(self);
        let changes = self.journal.take().unwrap_or_default();
        (result, changes)
    }

    pub(crate) fn restore_stored(&mut self, key: &[u8], previous: Option<&[u8]>) -> Result<()> {
        match previous {
            Some(value) => self.put_raw(key, value),
            None => self.delete_raw(key).map(|_| ()),
        }
    }

    /// Stores `value` under `key` only when `key` is absent or has expired, and returns whether
    /// it stored it; a key that is there keeps its value and its time to live. It finds the place for the key once, where a
    /// [`get`](Self::get) followed by a [`put`](Self::put) searches twice. Limits and failures
    /// are those of [`put`](Self::put).
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let path = std::env::temp_dir().join(format!("eggdb-doc-put-if-absent-{}.db", std::process::id()));
    /// let db = eggdb::Database::open(&path)?;
    /// let mut tx = db.begin_write()?;
    /// assert!(tx.put_if_absent("a", "1")?);
    /// assert!(!tx.put_if_absent("a", "2")?);
    /// assert_eq!(tx.get("a")?, Some(b"1".to_vec()));
    /// tx.commit()?;
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok(()) }
    /// ```
    pub fn put_if_absent(
        &mut self,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
    ) -> Result<bool> {
        let key = key.as_ref();
        collection::refuse_reserved(key)?;
        self.put_if_absent_live(key, value.as_ref())
    }

    pub(crate) fn put_if_absent_raw(&mut self, key: &[u8], value: &[u8]) -> Result<bool> {
        if let Some(lsm) = self.lsm.route(key) {
            if self.reader().lsm_get(&lsm, key)?.is_some() {
                return Ok(false);
            }
            self.put_in_lsm(lsm, key, value)?;
            return Ok(true);
        }
        self.note_captured(key)?;
        let tree = match self.tree {
            Some(tree) => tree,
            None => {
                self.inner.check_fits(key, value).map_err(Error::storage)?;
                self.create_tree()?
            }
        };
        let kept = self.kept_entry(key)?;
        let inserted = self
            .inner
            .put_if_absent(&tree, key, value)
            .map_err(Error::storage)?;
        if inserted {
            self.note_change(key, Some(None));
            self.note_archived(key);
            if let Some((number, key_bytes)) = kept {
                self.counts
                    .change(number, key_bytes, None, Some(value.len() as u64));
            }
            self.note_count_record(key, Some(value))?;
        }
        Ok(inserted)
    }

    /// Removes `key` and its value from the default key space, and returns whether the key was
    /// there; an expired key was not, though what is left of it goes too.
    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> Result<bool> {
        let key = key.as_ref();
        if collection::is_reserved(key) {
            return Ok(false);
        }
        self.delete_live(key)
    }

    pub(crate) fn delete_raw(&mut self, key: &[u8]) -> Result<bool> {
        if let Some(lsm) = self.lsm.route(key) {
            return self.delete_in_lsm(lsm, key);
        }
        let Some(tree) = self.tree else {
            return Ok(false);
        };
        self.note_captured(key)?;
        let previous = self.previous_for_journal(key)?;
        let kept = self.kept_entry(key)?;
        let before = self.value_len_if(kept, key)?;
        let deleted = self.inner.delete(&tree, key).map_err(Error::storage)?;
        if deleted {
            self.note_change(key, previous);
            self.note_archived(key);
            if let Some((number, key_bytes)) = kept {
                self.counts.change(number, key_bytes, before, None);
            }
        }
        self.note_count_record(key, None)?;
        Ok(deleted)
    }

    /// Commits every change atomically and returns the commit's stamp, which is above every
    /// earlier commit's. Read transactions that begin afterwards see the changes. In a
    /// database that has keys with a time to live, the commit also removes up to 32 keys
    /// whose time has run out, and while a dropped collection still has keys (see
    /// [`WriteTransaction::drop_collection`]) up to 32 of them.
    ///
    /// On an error nothing is committed, except after a failed write or sync of the file:
    /// then the commit may or may not have reached the disk, and the database refuses
    /// everything with [`ErrorKind::NeedsReopen`](crate::ErrorKind::NeedsReopen) until it is
    /// opened again.
    pub fn commit(mut self) -> Result<CommitStamp> {
        if let Some(file) = self.sqlite_file.take() {
            file.commit(&self)?;
        }
        if self.sweeps_on_commit && self.database.has_expiring_keys() {
            self.sweep_before_commit()?;
        }
        if self.sweeps_on_commit {
            self.finish_drops_before_commit()?;
        }
        self.keep_changed_counts()?;
        if self.adds_expiring_keys {
            self.inner.add_features(Features {
                read_only_compatible: Features::EXPIRING_KEYS,
                ..Features::default()
            });
        }
        if self.adds_collection_counts {
            self.inner.add_features(Features {
                read_only_compatible: Features::COLLECTION_COUNTS,
                ..Features::default()
            });
        }
        if self.adds_lsm_tables {
            self.inner.add_features(Features {
                incompatible: Features::LSM_TABLES,
                ..Features::default()
            });
        }
        self.write_capture_record()?;
        if let Some(primary) = self.database.primary()
            && self
                .archived_keys
                .as_ref()
                .is_some_and(|keys| !keys.is_empty())
        {
            let position = primary.next_position()?;
            self.put_raw(crate::replication::POSITION_KEY, &position)?;
        }
        let archived = self
            .archived_changes()?
            .filter(|changes| !changes.is_empty());
        if let (Some(changes), Some(archive)) = (&archived, self.database.change_archive()) {
            archive.pending(changes)?;
        }
        let Self {
            database,
            inner,
            tree,
            created_tree,
            turn,
            ..
        } = self;
        let committed = inner.commit().map_err(Error::storage);
        let mut replicated = None;
        if let (Some(changes), Some(primary), Ok(_)) = (&archived, database.primary(), &committed) {
            replicated = primary
                .committed(changes)
                .ok()
                .map(|sequence| (std::sync::Arc::clone(primary), sequence));
        }
        if let (Some(_), Some(archive)) = (&archived, database.change_archive()) {
            match &committed {
                Ok(stamp) => {
                    let _ = archive.committed(*stamp);
                }
                Err(_) => {
                    let _ = archive.aborted();
                }
            }
        }
        let stamp = committed?;
        if let Some(tree) = tree.filter(|_| created_tree) {
            database.remember_tree(tree);
        }
        drop(turn);
        if let Some((primary, sequence)) = replicated
            && !primary.wait_durable(sequence, database.write_timeout())?
        {
            return Err(Error::new(
                ErrorKind::TransactionFailed,
                format!(
                    "the commit stamped {} is durable on this primary, but its replicas did not acknowledge it within {} ms",
                    stamp.bits(),
                    database.write_timeout().as_millis()
                ),
            ));
        }
        Ok(stamp)
    }

    /// Drops every change of the transaction. Dropping the transaction does the same.
    pub fn rollback(self) -> Result<()> {
        self.inner.rollback().map_err(Error::storage)
    }

    fn create_tree(&mut self) -> Result<BTree> {
        let tree = self.inner.create_tree().map_err(Error::storage)?;
        self.inner.set_catalog_root(tree.root());
        self.tree = Some(tree);
        self.created_tree = true;
        Ok(tree)
    }
}

fn read_whole(len: u64, source: &mut dyn std::io::Read) -> Result<Vec<u8>> {
    let length = usize::try_from(len)
        .ok()
        .filter(|length| *length <= LsmTree::MAX_VALUE_BYTES)
        .ok_or_else(|| {
            Error::new(
                ErrorKind::TooLarge,
                "the value is larger than an LSM table holds",
            )
        })?;
    let mut value = vec![0u8; length];
    source
        .read_exact(&mut value)
        .map_err(|error| Error::new(ErrorKind::Io, format!("reading the value: {error}")))?;
    let mut extra = [0u8; 1];
    if source
        .read(&mut extra)
        .map_err(|error| Error::new(ErrorKind::Io, format!("reading the value: {error}")))?
        != 0
    {
        return Err(Error::new(
            ErrorKind::Other,
            "the source holds more than the length given",
        ));
    }
    Ok(value)
}

impl std::fmt::Debug for WriteTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteTransaction")
            .field("began_after", &self.inner.began_after())
            .finish_non_exhaustive()
    }
}

/// A value read a piece at a time (see [`ReadTransaction::get_reader`]). It implements
/// [`std::io::Read`], so it can be copied to a file or a socket with [`std::io::copy`].
#[derive(Debug)]
pub struct ValueReader<'t> {
    inner: eggdb_storage::ValueReader<'t, 't, DatabaseFile>,
}

impl ValueReader<'_> {
    /// The value's length in bytes.
    pub fn len(&self) -> u64 {
        self.inner.len()
    }

    /// Whether the value is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// The bytes not read yet.
    pub fn remaining(&self) -> u64 {
        self.inner.remaining()
    }
}

impl std::io::Read for ValueReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.inner
            .read_into(out)
            .map_err(|error| std::io::Error::other(Error::storage(error)))
    }
}
