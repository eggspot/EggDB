use crate::btree::{AppendHint, BTree, TreeReport};
use crate::cursor::{Cursor, KeyAndValue, KeyAndValueLen};
use crate::error::StorageError;
use crate::format::{Features, NO_PAGE, PageSize, Superblock};
use crate::hybrid_clock::{CommitStamp, HybridClock};
use crate::inspect::PageInspection;
use crate::log::{Durability, LogStats};
use crate::lsm::{LsmCursor, LsmReport, LsmTree};
use crate::overflow::{ChainReader, ChainWriter};
use crate::page_cache::{CacheSize, CacheStats, PageCache, PageSource, Snapshot, TreePage};
use crate::page_set::PageSet;
#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::prelude::*;
use crate::sync::{Mutex, MutexGuard};
use crate::tree_page::StoredValue;
use alloc::sync::Arc;
use core::fmt;
use eggdb_platform_core::{Clock, File};

/// A database file's pages with transactions over them (D86): one write transaction at a time,
/// any number of read transactions, each reading a snapshot of the last commit before it
/// began, and a hybrid-clock [`CommitStamp`] for every commit.
///
/// The store owns the [`PageCache`]. It can be shared between threads: each operation of a
/// transaction takes the store for its own duration only, so a reader never waits for a
/// writer's transaction to end, nor a writer for a reader's. A commit holds the store while
/// it writes and syncs, which readers wait out.
///
/// **Snapshots.** Before the writer first changes or frees a page that a read transaction may
/// still need, the store keeps the page's committed image in memory, and a reader whose
/// snapshot predates a page's current version reads that image (D77). Nothing of this reaches
/// the file, so checkpoints, recycled log segments and reused free pages never change what a
/// reader sees. The images are bounded by [`Store::set_snapshot_memory`]; when the writer
/// needs more, the oldest snapshots expire, and their transactions fail with
/// [`StorageError::SnapshotTooOld`] from then on, so the writer is never held back.
///
/// **Writes.** [`Store::begin_write`] fails with [`StorageError::WriterActive`] while another
/// write transaction is open, instead of waiting. A write transaction's changes stay in the
/// cache until [`WriteTransaction::commit`] logs them through the write-ahead log and stamps
/// the commit, or until it is rolled back: explicitly, by being dropped, or by itself when a
/// change fails half-way, so an error never leaves a half-applied change to commit.
pub struct Store<F: File> {
    state: Mutex<State<F>>,
}

/// What [`Store::check`] found in a file whose every page it read passed: the tree, and what
/// every page of the file is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct FileReport {
    /// The stamp of the commit that was checked.
    pub stamp: CommitStamp,
    /// The tree whose root is the catalog root, or `None` when the file has none.
    pub tree: Option<TreeReport>,
    /// The pages of the file, the header slots included.
    pub page_count: u64,
    /// The pages on the free list, the free list's own pages included.
    pub free_pages: u64,
    /// The free list's own pages.
    pub free_list_pages: u64,
    /// The pages of the write-ahead log's segments, the recycled ones included.
    pub log_pages: u64,
    /// Pages neither reachable from the tree, free nor part of the log: space the file lost
    /// track of. They do no harm but are never reused.
    pub leaked_pages: u64,
}

struct State<F: File> {
    cache: PageCache<F>,
    clock: HybridClock,
    last_commit: CommitStamp,
    writer_active: bool,
}

impl<F: File> Store<F> {
    /// Puts transactions over `cache`, stamping commits with `clock`. The first stamp is above
    /// the file's `clock_high_water`, the stamp of its last commit, whatever `clock` says.
    pub fn new(cache: PageCache<F>, clock: Arc<dyn Clock>) -> Self {
        let high_water = cache.superblock().clock_high_water;
        Self {
            state: Mutex::new(State {
                cache,
                clock: HybridClock::new(clock, high_water),
                last_commit: CommitStamp::from_bits(high_water),
                writer_active: false,
            }),
        }
    }

    /// Begins a read transaction, which sees the last commit before it began, and nothing
    /// after it, for as long as it lives. A write transaction open at the time stays
    /// invisible to it, committed or not.
    pub fn begin_read(&self) -> Result<ReadTransaction<'_, F>, StorageError> {
        let mut state = self.lock()?;
        state.cache.check_not_suspended()?;
        let version = state.cache.begin_snapshot()?;
        let superblock = state.cache.superblock();
        Ok(ReadTransaction {
            store: self,
            version,
            stamp: state.last_commit,
            catalog_root: superblock.catalog_root,
            features: superblock.features,
            page_size: state.cache.page_size(),
        })
    }

    /// Begins a read transaction that sees exactly what the read transaction `token` came from
    /// sees, while some read transaction of that snapshot is still open; otherwise it fails
    /// with [`StorageError::SnapshotTooOld`].
    pub fn begin_read_from(
        &self,
        token: SnapshotToken,
    ) -> Result<ReadTransaction<'_, F>, StorageError> {
        let mut state = self.lock()?;
        state.cache.check_not_suspended()?;
        state.cache.join_snapshot(token.version)?;
        Ok(ReadTransaction {
            store: self,
            version: token.version,
            stamp: token.stamp,
            catalog_root: token.catalog_root,
            features: token.features,
            page_size: state.cache.page_size(),
        })
    }

    /// Begins the write transaction. While it is open, another fails with
    /// [`StorageError::WriterActive`]. A store over a file opened read-only refuses it with
    /// [`StorageError::ReadOnly`], and one whose last write or sync failed with
    /// [`StorageError::NeedsReopen`].
    pub fn begin_write(&self) -> Result<WriteTransaction<'_, F>, StorageError> {
        let mut state = self.lock()?;
        if state.writer_active {
            return Err(StorageError::WriterActive);
        }
        state.cache.check_writable()?;
        state.writer_active = true;
        Ok(WriteTransaction {
            store: self,
            failed: false,
            finished: false,
            began_after: state.last_commit,
            catalog_root: state.cache.superblock().catalog_root,
            features: Features::default(),
            append_hint: AppendHint::default(),
        })
    }

    /// The stamp of the last commit, or of the last commit before the file was opened;
    /// [`CommitStamp::NONE`] for a file no transaction has committed to.
    pub fn last_commit(&self) -> Result<CommitStamp, StorageError> {
        Ok(self.lock()?.last_commit)
    }

    /// The superblock of the last commit.
    pub fn superblock(&self) -> Result<Superblock, StorageError> {
        Ok(self.lock()?.cache.superblock())
    }

    /// What the page cache holds and has done, before-images included.
    pub fn cache_stats(&self) -> Result<CacheStats, StorageError> {
        Ok(self.lock()?.cache.stats())
    }

    /// What the log has replayed and checkpointed since the file was opened.
    pub fn log_stats(&self) -> Result<LogStats, StorageError> {
        Ok(self.lock()?.cache.log_stats())
    }

    /// The size of the file's pages.
    pub fn page_size(&self) -> Result<PageSize, StorageError> {
        Ok(self.lock()?.cache.page_size())
    }

    /// Changes the key an encrypted file opens with while it is open, by writing its header
    /// again: the pages keep the key they are encrypted with, which the file holds wrapped.
    pub fn change_key(&self, key: crate::page_cipher::PageKey) -> Result<(), StorageError> {
        self.lock()?.cache.change_key(key)
    }

    /// Sets how much memory the before-images of read transactions' snapshots may take; the
    /// default is as many pages as the page cache holds. Lowering it below what is kept now
    /// expires the oldest snapshots at once. While the open write transaction has changed more
    /// pages than this holds, a read transaction that begins fails with
    /// [`StorageError::SnapshotTooOld`] on its first read.
    pub fn set_snapshot_memory(&self, size: CacheSize) -> Result<(), StorageError> {
        let mut state = self.lock()?;
        let pages = size.pages(state.cache.page_size());
        state.cache.set_before_image_budget(pages);
        Ok(())
    }

    /// Sets how later commits wait for the disk (see [`PageCache::set_durability`]).
    pub fn set_durability(&self, durability: Durability) -> Result<(), StorageError> {
        self.lock()?.cache.set_durability(durability)
    }

    /// Sets how much log a commit may leave before it checkpoints automatically (see
    /// [`PageCache::set_auto_checkpoint_bytes`]).
    pub fn set_auto_checkpoint_bytes(&self, log_bytes: Option<u64>) -> Result<(), StorageError> {
        self.lock()?.cache.set_auto_checkpoint_bytes(log_bytes);
        Ok(())
    }

    /// Makes every commit so far durable with one sync (see [`PageCache::sync`]).
    pub fn sync(&self) -> Result<(), StorageError> {
        self.lock()?.cache.sync()
    }

    /// Writes a checkpoint (see [`PageCache::checkpoint`]). Read transactions are unaffected;
    /// an open write transaction with changes refuses it with
    /// [`StorageError::UncommittedChanges`].
    pub fn checkpoint(&self) -> Result<(), StorageError> {
        self.lock()?.cache.checkpoint()
    }

    /// Gives the file up while the program is suspended (see [`PageCache::suspend`]); fails
    /// with [`StorageError::WriterActive`] while a write transaction is open.
    pub fn suspend(&self) -> Result<(), StorageError> {
        let mut state = self.lock()?;
        if state.writer_active {
            return Err(StorageError::WriterActive);
        }
        state.cache.suspend()
    }

    /// Takes the file back after [`Store::suspend`] (see [`PageCache::resume`]).
    pub fn resume(&self) -> Result<(), StorageError> {
        self.lock()?.cache.resume()
    }

    /// The file's bytes after a checkpoint (see [`PageCache::image`]); fails with
    /// [`StorageError::WriterActive`] while a write transaction is open.
    pub fn image(&self) -> Result<Vec<u8>, StorageError> {
        let mut state = self.lock()?;
        if state.writer_active {
            return Err(StorageError::WriterActive);
        }
        state.cache.image()
    }

    /// Puts the store over `cache` instead, a cache over a newer state of the same database
    /// that another server wrote, such as a page store's next manifest (D1101): later
    /// transactions read it, and the clock moves past its last commit. Refused with
    /// [`StorageError::WriterActive`] while a write transaction is open, and with
    /// [`StorageError::SnapshotTooOld`] while a read transaction is, since both read the cache
    /// being replaced.
    pub fn replace_cache(&self, cache: PageCache<F>) -> Result<(), StorageError> {
        self.replace_cache_with(|| Ok(cache))
    }

    /// Puts the store over the cache `make` returns, as [`Store::replace_cache`] does, calling
    /// `make` only once nothing reads or writes the present cache, and holding the store until
    /// it returns: what must happen together with the change, such as renaming a compacted file
    /// over the present one (#317), belongs in it. When it fails, the store keeps its cache.
    pub fn replace_cache_with(
        &self,
        make: impl FnOnce() -> Result<PageCache<F>, StorageError>,
    ) -> Result<(), StorageError> {
        let mut state = self.lock()?;
        if state.writer_active {
            return Err(StorageError::WriterActive);
        }
        if state.cache.has_open_snapshots() {
            return Err(StorageError::SnapshotTooOld);
        }
        let cache = make()?;
        let high_water = cache.superblock().clock_high_water;
        state.clock.observe(CommitStamp::from_bits(high_water));
        state.last_commit = CommitStamp::from_bits(high_water);
        state.cache = cache;
        Ok(())
    }

    /// Whether [`Store::suspend`] gave the file up.
    pub fn is_suspended(&self) -> Result<bool, StorageError> {
        Ok(self.lock()?.cache.is_suspended())
    }

    /// Checks the last commit's tree, as [`BTree::check`] does, with every chain of overflow
    /// pages, and accounts for every page of the file: each data page must be exactly one of
    /// a page reachable from the tree, a free page, a page of the free list, or a page of the
    /// log. A page with two uses fails with
    /// [`FormatError::PageUsedTwice`](crate::FormatError::PageUsedTwice); a page with none is
    /// counted in [`FileReport::leaked_pages`]. An open write transaction's changes are not
    /// seen. The store is held for the whole walk, so the writer and readers wait until it
    /// ends.
    pub fn check(&self) -> Result<FileReport, StorageError> {
        self.check_with_lsm_roots(None)
    }

    /// Like [`Store::check`], also checking the LSM trees whose manifest roots the catalog tree
    /// holds under keys from `start` (inclusive) to `end` (exclusive), each value an 8-byte
    /// big-endian root, and counting their pages as used: how a file with LSM tables (D1119)
    /// is checked. A value that is not 8 bytes is reported as damage.
    pub fn check_with_lsm_roots(
        &self,
        roots_between: Option<(&[u8], &[u8])>,
    ) -> Result<FileReport, StorageError> {
        let mut state = self.lock()?;
        let version = state.cache.begin_snapshot()?;
        let checked = check_committed(&state, version, roots_between);
        state.cache.end_snapshot(version);
        checked
    }

    fn lock(&self) -> Result<MutexGuard<'_, State<F>>, StorageError> {
        self.state.lock().map_err(|_| StorageError::NeedsReopen)
    }
}

fn check_committed<F: File>(
    state: &State<F>,
    version: u64,
    roots_between: Option<(&[u8], &[u8])>,
) -> Result<FileReport, StorageError> {
    let snapshot = Snapshot {
        cache: &state.cache,
        version,
    };
    let superblock = state.cache.superblock();
    let mut reachable = PageSet::for_pages(snapshot.page_count())?;
    let tree = match superblock.catalog_root {
        NO_PAGE => None,
        root => {
            let catalog = BTree::open_in(&snapshot, root)?;
            let report = catalog.check_marking(&snapshot, &mut reachable)?;
            if let Some((start, end)) = roots_between {
                for lsm_root in lsm_roots(&snapshot, &catalog, start, end)? {
                    LsmTree::open_in(&snapshot, lsm_root)?
                        .check_marking(&snapshot, &mut reachable)?;
                }
            }
            Some(report)
        }
    };
    let uses = state.cache.account_pages(&reachable)?;
    Ok(FileReport {
        stamp: state.last_commit,
        tree,
        page_count: superblock.page_count,
        free_pages: uses.free,
        free_list_pages: uses.free_list,
        log_pages: uses.log,
        leaked_pages: uses.leaked,
    })
}

fn lsm_roots(
    snapshot: &impl PageSource,
    catalog: &BTree,
    start: &[u8],
    end: &[u8],
) -> Result<Vec<u64>, StorageError> {
    let mut cursor = catalog.scan(
        core::ops::Bound::Included(start),
        core::ops::Bound::Excluded(end),
        crate::cursor::ScanOrder::Ascending,
    );
    let mut roots = Vec::new();
    while let Some((_, value)) = cursor.next_in(snapshot)? {
        let bytes: [u8; 8] = value.try_into().map_err(|_| {
            StorageError::from(crate::error::FormatError::CorruptLsm {
                problem: "an LSM table's root is not 8 bytes",
            })
        })?;
        roots.push(u64::from_be_bytes(bytes));
    }
    Ok(roots)
}

impl<F: File> fmt::Debug for Store<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.state.try_lock() {
            Ok(state) => f
                .debug_struct("Store")
                .field("cache", &state.cache)
                .field("clock", &state.clock)
                .field("last_commit", &state.last_commit)
                .field("writer_active", &state.writer_active)
                .finish(),
            Err(_) => f.debug_struct("Store").finish_non_exhaustive(),
        }
    }
}

/// A snapshot of a [`Store`]: what the last commit before [`Store::begin_read`] left, which no
/// later commit changes. Dropping it lets the store forget the before-images it needed.
pub struct ReadTransaction<'s, F: File> {
    store: &'s Store<F>,
    version: u64,
    stamp: CommitStamp,
    catalog_root: u64,
    features: Features,
    page_size: PageSize,
}

/// What [`Store::begin_read_from`] needs to open another read transaction on the snapshot a
/// read transaction sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotToken {
    version: u64,
    stamp: CommitStamp,
    catalog_root: u64,
    features: Features,
}

impl<'s, F: File> ReadTransaction<'s, F> {
    /// The token that opens another read transaction on this one's snapshot.
    pub fn token(&self) -> SnapshotToken {
        SnapshotToken {
            version: self.version,
            stamp: self.stamp,
            catalog_root: self.catalog_root,
            features: self.features,
        }
    }

    /// The stamp of the commit this transaction sees, or [`CommitStamp::NONE`] when no
    /// transaction has committed to the file yet.
    pub fn stamp(&self) -> CommitStamp {
        self.stamp
    }

    /// The catalog root as of the snapshot.
    pub fn catalog_root(&self) -> u64 {
        self.catalog_root
    }

    /// The file's feature flags as of the snapshot.
    pub fn features(&self) -> Features {
        self.features
    }

    /// The file's page size.
    pub fn page_size(&self) -> PageSize {
        self.page_size
    }

    /// The key the file was opened with, which a copy of an encrypted file opens with too
    /// (D187).
    pub fn page_key(&self) -> Result<Option<crate::page_cipher::PageKey>, StorageError> {
        Ok(self.store.lock()?.cache.page_key())
    }

    /// What page `page` holds as of the snapshot, or `None` when the file has no such data
    /// page.
    ///
    /// # Errors
    ///
    /// When the page cannot be read or is damaged.
    pub fn inspect_page(&self, page: u64) -> Result<Option<PageInspection>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        if page < self.page_size.first_data_page() || page >= snapshot.page_count() {
            return Ok(None);
        }
        let found = snapshot.page(page)?;
        Ok(Some(PageInspection::of(page, found.header(), &found)?))
    }

    /// Opens the tree whose root is page `root` as of the snapshot (see [`BTree::open`]).
    pub fn open_tree(&self, root: u64) -> Result<BTree, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        BTree::open_in(&snapshot, root)
    }

    /// Opens the LSM tree whose manifest's root is page `root` as of the snapshot.
    pub fn open_lsm_tree(&self, root: u64) -> Result<LsmTree, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        LsmTree::open_in(&snapshot, root)
    }

    /// The value stored under `key` in the LSM tree as of the snapshot, or `None`.
    pub fn lsm_get(&self, tree: &LsmTree, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        tree.get_in(&snapshot, key)
    }

    /// A cursor over the LSM tree's live entries as of the snapshot, holding no page between
    /// calls.
    pub fn lsm_scan(
        &self,
        tree: &LsmTree,
        start: core::ops::Bound<&[u8]>,
        end: core::ops::Bound<&[u8]>,
        order: crate::cursor::ScanOrder,
    ) -> Result<LsmCursor, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        tree.scan_in(&snapshot, start, end, order)
    }

    /// The next live entry of an LSM cursor, as of the snapshot.
    pub fn lsm_next<'c>(
        &self,
        cursor: &'c mut LsmCursor,
    ) -> Result<Option<crate::lsm::EntryRef<'c>>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        cursor.next_in(&snapshot)
    }

    /// A reader of the value stored under `key` in `tree` as of the snapshot, or `None`. A
    /// value on overflow pages is read a page at a time as the reader is read, so a large value
    /// is never held whole in memory; the store is taken for each read only.
    pub fn value_reader(
        &self,
        tree: &BTree,
        key: &[u8],
    ) -> Result<Option<ValueReader<'_, 's, F>>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        let stored = tree.stored_value_in(&snapshot, key)?;
        stored
            .map(|stored| ValueReader::new(&snapshot, ValueSource::Read(self), stored))
            .transpose()
    }

    /// The value stored under `key` in `tree` as of the snapshot, copied out, or `None`.
    pub fn get(&self, tree: &BTree, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        tree.get_in(&snapshot, key, |value| value.into_vec())
    }

    /// Calls `read` with the value stored under `key` in `tree` as of the snapshot, and
    /// returns what it returns, or `None` when the key is absent. The store is held while
    /// `read` runs, so `read` must not use the store itself: beginning, using or dropping a
    /// transaction of the same store inside it deadlocks.
    pub fn get_with<R>(
        &self,
        tree: &BTree,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        tree.get_in(&snapshot, key, |value| read(value.as_slice()))
    }

    /// Checks every page of `tree` as of the snapshot, as [`BTree::check`] does, and counts what
    /// it holds. The store is held for the whole walk, so the writer and other readers wait
    /// until it ends.
    pub fn check(&self, tree: &BTree) -> Result<TreeReport, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        tree.check_in(&snapshot)
    }

    /// The next entry of `cursor`, from a [`BTree::scan`] or [`BTree::scan_prefix`] of a tree,
    /// as of the snapshot (see [`Cursor::next`]).
    pub fn next<'c>(
        &self,
        cursor: &'c mut Cursor,
    ) -> Result<Option<KeyAndValue<'c>>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        cursor.next_in(&snapshot)
    }

    /// The next key of `cursor` and its value's length, as of the snapshot, without reading
    /// the value (see [`Cursor::next_key_and_value_len`]).
    pub fn next_key_and_value_len<'c>(
        &self,
        cursor: &'c mut Cursor,
    ) -> Result<Option<KeyAndValueLen<'c>>, StorageError> {
        let state = self.store.lock()?;
        let snapshot = Snapshot {
            cache: &state.cache,
            version: self.version,
        };
        cursor.next_key_and_value_len_in(&snapshot)
    }
}

impl<F: File> Drop for ReadTransaction<'_, F> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.store.state.lock() {
            state.cache.end_snapshot(self.version);
        }
    }
}

impl<F: File> fmt::Debug for ReadTransaction<'_, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadTransaction")
            .field("stamp", &self.stamp)
            .field("catalog_root", &self.catalog_root)
            .finish_non_exhaustive()
    }
}

/// The one open write transaction of a [`Store`], from [`Store::begin_write`]. It reads its
/// own changes; nobody else sees them before [`WriteTransaction::commit`].
///
/// Dropping it rolls it back. A change that fails half-way, such as a put whose split finds
/// the cache full, rolls the whole transaction back at once and ends it: every later call
/// fails with [`StorageError::TransactionFailed`], and the store takes a new write
/// transaction. A change refused before it starts, such as a key too long, leaves the
/// transaction as it was.
pub struct WriteTransaction<'s, F: File> {
    store: &'s Store<F>,
    failed: bool,
    finished: bool,
    began_after: CommitStamp,
    catalog_root: u64,
    features: Features,
    append_hint: AppendHint,
}

impl<'s, F: File> WriteTransaction<'s, F> {
    /// The stamp of the last commit before this transaction began.
    pub fn began_after(&self) -> CommitStamp {
        self.began_after
    }

    /// The catalog root this transaction will commit.
    pub fn catalog_root(&self) -> u64 {
        self.catalog_root
    }

    /// Sets the catalog root this transaction will commit, such as the root of a tree it
    /// created.
    pub fn set_catalog_root(&mut self, root: u64) {
        self.catalog_root = root;
    }

    /// Adds `features` to the feature flags this transaction's commit writes, beside the
    /// file's own; a flag once committed stays set.
    pub fn add_features(&mut self, features: Features) {
        self.features = self.features.union(features);
    }

    /// Creates an empty tree (see [`BTree::create`]).
    pub fn create_tree(&mut self) -> Result<BTree, StorageError> {
        self.change(|cache| BTree::create(cache))
    }

    /// Opens the tree whose root is page `root`, this transaction's changes included (see
    /// [`BTree::open`]).
    pub fn open_tree(&self, root: u64) -> Result<BTree, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        BTree::open(&state.cache, root)
    }

    /// Creates an empty LSM tree (see [`LsmTree::create`]).
    pub fn create_lsm_tree(&mut self) -> Result<LsmTree, StorageError> {
        self.change(|cache| LsmTree::create(cache))
    }

    /// Opens the LSM tree whose manifest's root is page `root`, this transaction's changes
    /// included.
    pub fn open_lsm_tree(&self, root: u64) -> Result<LsmTree, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        LsmTree::open(&state.cache, root)
    }

    /// The value stored under `key` in the LSM tree, this transaction's changes included.
    pub fn lsm_get(&self, tree: &LsmTree, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        tree.get(&state.cache, key)
    }

    /// Stores `value` under `key` in the LSM tree (see [`LsmTree::put`]). An error other than
    /// a refused key or value rolls the transaction back.
    pub fn lsm_put(
        &mut self,
        tree: &LsmTree,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), StorageError> {
        self.change(|cache| tree.put(cache, key, value))
    }

    /// Removes `key` from the LSM tree and returns whether it held a value.
    pub fn lsm_delete(&mut self, tree: &LsmTree, key: &[u8]) -> Result<bool, StorageError> {
        self.change(|cache| tree.delete(cache, key))
    }

    /// Finishes the LSM tree's merge in this transaction (see [`LsmTree::finish_merges`]).
    pub fn lsm_finish_merges(&mut self, tree: &LsmTree) -> Result<(), StorageError> {
        self.change(|cache| tree.finish_merges(cache))
    }

    /// A cursor over the LSM tree's live entries, this transaction's changes included.
    pub fn lsm_scan(
        &self,
        tree: &LsmTree,
        start: core::ops::Bound<&[u8]>,
        end: core::ops::Bound<&[u8]>,
        order: crate::cursor::ScanOrder,
    ) -> Result<LsmCursor, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        tree.scan(&state.cache, start, end, order)
    }

    /// The next live entry of an LSM cursor, this transaction's changes included.
    pub fn lsm_next<'c>(
        &self,
        cursor: &'c mut LsmCursor,
    ) -> Result<Option<crate::lsm::EntryRef<'c>>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        cursor.next(&state.cache)
    }

    /// Checks the LSM tree (see [`LsmTree::check`]).
    pub fn lsm_check(&self, tree: &LsmTree) -> Result<LsmReport, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        tree.check(&state.cache)
    }

    /// A reader of the value stored under `key` in `tree`, this transaction's changes
    /// included, or `None` (see [`ReadTransaction::value_reader`]).
    pub fn value_reader(
        &self,
        tree: &BTree,
        key: &[u8],
    ) -> Result<Option<ValueReader<'_, 's, F>>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        let stored = tree.stored_value_in(&state.cache, key)?;
        stored
            .map(|stored| ValueReader::new(&state.cache, ValueSource::Write(self), stored))
            .transpose()
    }

    /// Stores the `value_bytes` bytes read from `source` under `key` in `tree`, as
    /// [`WriteTransaction::put`] stores a value in hand. A value that goes to overflow pages is
    /// written a page at a time as it is read, so it is never held whole in memory, and the
    /// store is taken for each page only. The limits are those of [`BTree::check_fits_len`],
    /// checked before anything is read. A source that ends early or fails, or gives more than
    /// `value_bytes`, rolls the transaction back.
    #[cfg(feature = "std")]
    pub fn put_from_reader(
        &mut self,
        tree: &BTree,
        key: &[u8],
        value_bytes: u64,
        source: &mut dyn std::io::Read,
    ) -> Result<(), StorageError> {
        self.check_open()?;
        let content_bytes = {
            let state = self.store.lock()?;
            let length = usize::try_from(value_bytes).unwrap_or(usize::MAX);
            BTree::check_fits_len(&state.cache, key, length)?;
            state.cache.content_bytes()
        };
        let inline = crate::tree_page::max_inline_entry_bytes(content_bytes);
        if value_bytes as usize + key.len() <= inline {
            let mut value = vec![0; value_bytes as usize];
            let read = read_exactly(source, &mut value).and_then(|()| source_ended(source));
            if let Err(error) = read {
                return self.change(|_| Err(error));
            }
            return self.put(tree, key, &value);
        }
        let mut writer = self.change(|cache| ChainWriter::start(cache, key, value_bytes))?;
        let mut buffer = vec![0; crate::overflow::data_bytes_per_page(content_bytes)];
        while writer.written() < value_bytes {
            let wanted = (value_bytes - writer.written()).min(buffer.len() as u64) as usize;
            if let Err(error) = read_exactly(source, &mut buffer[..wanted]) {
                return self.change(|_| Err(error));
            }
            self.change(|cache| writer.write(cache, &buffer[..wanted]))?;
        }
        if let Err(error) = source_ended(source) {
            return self.change(|_| Err(error));
        }
        let mut hint = core::mem::take(&mut self.append_hint);
        let stored = self.change(|cache| {
            let reference = writer.finish(cache)?;
            tree.put_written_hinted(cache, key, reference, &mut hint)
        });
        self.append_hint = hint;
        stored
    }

    /// The value stored under `key` in `tree`, this transaction's changes included.
    pub fn get(&self, tree: &BTree, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        tree.get_in(&state.cache, key, |value| value.into_vec())
    }

    /// Calls `read` with the value stored under `key` in `tree`, this transaction's changes
    /// included, and returns what it returns, or `None` when the key is absent. The store is
    /// held while `read` runs, so `read` must not use the store itself: beginning, using or
    /// dropping a transaction of the same store inside it deadlocks.
    pub fn get_with<R>(
        &self,
        tree: &BTree,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        tree.get_in(&state.cache, key, |value| read(value.as_slice()))
    }

    /// The next entry of `cursor`, this transaction's changes included (see [`Cursor::next`]).
    pub fn next<'c>(
        &self,
        cursor: &'c mut Cursor,
    ) -> Result<Option<KeyAndValue<'c>>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        cursor.next_in(&state.cache)
    }

    /// The next key of `cursor` and its value's length, this transaction's changes included,
    /// without reading the value (see [`Cursor::next_key_and_value_len`]).
    pub fn next_key_and_value_len<'c>(
        &self,
        cursor: &'c mut Cursor,
    ) -> Result<Option<KeyAndValueLen<'c>>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        cursor.next_key_and_value_len_in(&state.cache)
    }

    /// The length in bytes of the value stored under `key` in `tree`, this transaction's
    /// changes included, or `None` when the key is absent: the length
    /// [`WriteTransaction::next_key_and_value_len`] reports, read without the value's overflow
    /// pages beyond the first.
    pub fn value_len(&self, tree: &BTree, key: &[u8]) -> Result<Option<u64>, StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        match tree.stored_value_in(&state.cache, key)? {
            None => Ok(None),
            Some(StoredValue::Inline(bytes)) => Ok(Some(bytes.len() as u64)),
            Some(StoredValue::Overflow(reference)) => {
                crate::overflow::value_length(&state.cache, &reference).map(|len| Some(len as u64))
            }
        }
    }

    /// Checks that [`WriteTransaction::put_from_reader`] would accept `key` and a value of
    /// `value_bytes` bytes, as [`BTree::check_fits_len`] does, without changing anything.
    pub fn check_fits_len(&self, key: &[u8], value_bytes: usize) -> Result<(), StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        BTree::check_fits_len(&state.cache, key, value_bytes)
    }

    /// Checks that [`WriteTransaction::put`] would accept `key` and `value`, as
    /// [`BTree::check_fits`] does, without changing anything.
    pub fn check_fits(&self, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        self.check_open()?;
        let state = self.store.lock()?;
        BTree::check_fits(&state.cache, key, value)
    }

    /// Stores `value` under `key` in `tree` (see [`BTree::put`]). A key or value over the
    /// limits is refused with nothing changed; any other error rolls the transaction back.
    pub fn put(&mut self, tree: &BTree, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        let mut hint = core::mem::take(&mut self.append_hint);
        let stored = self.change(|cache| tree.put_hinted(cache, key, value, &mut hint));
        self.append_hint = hint;
        stored
    }

    /// Stores `value` under `key` in `tree` only when `key` is absent, and returns whether it
    /// stored it (see [`BTree::put_if_absent`]). Errors are those of
    /// [`WriteTransaction::put`].
    pub fn put_if_absent(
        &mut self,
        tree: &BTree,
        key: &[u8],
        value: &[u8],
    ) -> Result<bool, StorageError> {
        let mut hint = core::mem::take(&mut self.append_hint);
        let stored = self.change(|cache| tree.put_if_absent_hinted(cache, key, value, &mut hint));
        self.append_hint = hint;
        stored
    }

    /// Removes `key` from `tree` and returns whether it was there (see [`BTree::delete`]). An
    /// error rolls the transaction back.
    pub fn delete(&mut self, tree: &BTree, key: &[u8]) -> Result<bool, StorageError> {
        self.append_hint.forget();
        self.change(|cache| tree.delete(cache, key))
    }

    /// Commits every change atomically through the write-ahead log, with a commit stamp above
    /// every earlier one, and returns the stamp. Readers that begin afterwards see the changes.
    ///
    /// On an error nothing is committed and the transaction is rolled back, except after a
    /// failed write or sync: then the commit may or may not have reached the disk, and the
    /// store refuses everything with [`StorageError::NeedsReopen`] until the file is opened
    /// again (D59).
    pub fn commit(mut self) -> Result<CommitStamp, StorageError> {
        self.check_open()?;
        self.finished = true;
        let mut state = self.store.lock()?;
        let state = &mut *state;
        state.writer_active = false;
        let stamp = match state.clock.next() {
            Ok(stamp) => stamp,
            Err(error) => {
                let _ = state.cache.rollback();
                return Err(error);
            }
        };
        let catalog_root = self.catalog_root;
        let features = self.features;
        let committed = state.cache.commit_stamped(stamp.bits(), |superblock| {
            superblock.catalog_root = catalog_root;
            superblock.features = superblock.features.union(features);
            superblock.clock_high_water = stamp.bits();
        });
        match committed {
            Ok(()) => {
                state.last_commit = stamp;
                Ok(stamp)
            }
            Err(error) => {
                let _ = state.cache.rollback();
                Err(error)
            }
        }
    }

    /// Drops every change of the transaction. Dropping the transaction does the same.
    pub fn rollback(mut self) -> Result<(), StorageError> {
        self.finished = true;
        if self.failed {
            return Ok(());
        }
        let mut state = self.store.lock()?;
        state.writer_active = false;
        state.cache.rollback()
    }

    fn check_open(&self) -> Result<(), StorageError> {
        if self.failed {
            return Err(StorageError::TransactionFailed);
        }
        Ok(())
    }

    fn change<T>(
        &mut self,
        change: impl FnOnce(&PageCache<F>) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        self.check_open()?;
        let mut state = self.store.lock()?;
        let changed = change(&state.cache);
        if let Err(error) = &changed
            && !leaves_the_transaction_intact(error)
        {
            self.failed = true;
            state.writer_active = false;
            let _ = state.cache.rollback();
        }
        changed
    }
}

fn leaves_the_transaction_intact(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::KeyTooLarge { .. }
            | StorageError::ValueTooLarge { .. }
            | StorageError::ValueExceedsCache { .. }
    )
}

impl<F: File> Drop for WriteTransaction<'_, F> {
    fn drop(&mut self) {
        if self.finished || self.failed {
            return;
        }
        if let Ok(mut state) = self.store.state.lock() {
            state.writer_active = false;
            let _ = state.cache.rollback();
        }
    }
}

impl<F: File> fmt::Debug for WriteTransaction<'_, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteTransaction")
            .field("failed", &self.failed)
            .field("began_after", &self.began_after)
            .field("catalog_root", &self.catalog_root)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
impl<F: File> Store<F> {
    pub(crate) fn with_cache<R>(&self, use_cache: impl FnOnce(&PageCache<F>) -> R) -> R {
        let state = self.state.lock().unwrap();
        use_cache(&state.cache)
    }
}

#[cfg(feature = "std")]
fn read_exactly(source: &mut dyn std::io::Read, into: &mut [u8]) -> Result<(), StorageError> {
    source
        .read_exact(into)
        .map_err(|error| StorageError::Io(error.into()))
}

#[cfg(feature = "std")]
fn source_ended(source: &mut dyn std::io::Read) -> Result<(), StorageError> {
    let mut extra = [0u8; 1];
    loop {
        match source.read(&mut extra) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                return Err(StorageError::Io(eggdb_platform_core::Error::new(
                    eggdb_platform_core::ErrorKind::InvalidInput,
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(StorageError::Io(error.into())),
        }
    }
}

enum ValueSource<'t, 's, F: File> {
    Read(&'t ReadTransaction<'s, F>),
    Write(&'t WriteTransaction<'s, F>),
}

enum ValueState {
    Inline { bytes: Vec<u8>, offset: usize },
    Chain(ChainReader),
}

/// A value read a piece at a time from a transaction (see [`ReadTransaction::value_reader`] and
/// [`WriteTransaction::value_reader`]). It implements [`std::io::Read`]; a damaged page fails a
/// read with the [`StorageError`] inside the [`std::io::Error`].
pub struct ValueReader<'t, 's, F: File> {
    source: ValueSource<'t, 's, F>,
    state: ValueState,
}

impl<'t, 's, F: File> ValueReader<'t, 's, F> {
    fn new(
        pages: &impl PageSource,
        source: ValueSource<'t, 's, F>,
        stored: StoredValue,
    ) -> Result<Self, StorageError> {
        let state = match stored {
            StoredValue::Inline(bytes) => ValueState::Inline { bytes, offset: 0 },
            StoredValue::Overflow(reference)
                if crate::overflow::is_compressed(crate::overflow::chain_layout(
                    pages, &reference,
                )?) =>
            {
                let mut bytes = Vec::new();
                crate::overflow::read_value(pages, &reference, &mut bytes)?;
                ValueState::Inline { bytes, offset: 0 }
            }
            StoredValue::Overflow(reference) => {
                ValueState::Chain(ChainReader::start(pages, reference)?)
            }
        };
        Ok(Self { source, state })
    }

    /// The value's length in bytes.
    pub fn len(&self) -> u64 {
        match &self.state {
            ValueState::Inline { bytes, .. } => bytes.len() as u64,
            ValueState::Chain(chain) => chain.value_bytes(),
        }
    }

    /// Whether the value is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes not read yet.
    pub fn remaining(&self) -> u64 {
        match &self.state {
            ValueState::Inline { bytes, offset } => (bytes.len() - offset) as u64,
            ValueState::Chain(chain) => chain.remaining(),
        }
    }

    /// Reads the next bytes of the value into `out`, and returns how many: zero at the end.
    pub fn read_into(&mut self, out: &mut [u8]) -> Result<usize, StorageError> {
        match &mut self.state {
            ValueState::Inline { bytes, offset } => {
                let taken = (bytes.len() - *offset).min(out.len());
                out[..taken].copy_from_slice(&bytes[*offset..*offset + taken]);
                *offset += taken;
                Ok(taken)
            }
            ValueState::Chain(chain) => match &self.source {
                ValueSource::Read(transaction) => {
                    let state = transaction.store.lock()?;
                    let snapshot = Snapshot {
                        cache: &state.cache,
                        version: transaction.version,
                    };
                    chain.read(&snapshot, out)
                }
                ValueSource::Write(transaction) => {
                    transaction.check_open()?;
                    let state = transaction.store.lock()?;
                    chain.read(&state.cache, out)
                }
            },
        }
    }
}

#[cfg(feature = "std")]
impl<F: File> std::io::Read for ValueReader<'_, '_, F> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.read_into(out).map_err(std::io::Error::other)
    }
}

impl<F: File> fmt::Debug for ValueReader<'_, '_, F> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValueReader")
            .field("len", &self.len())
            .field("remaining", &self.remaining())
            .finish_non_exhaustive()
    }
}
