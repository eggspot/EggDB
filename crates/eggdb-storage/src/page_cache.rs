use crate::before_images::{BeforeImages, PageImage};
use crate::cells;
use crate::error::{FormatError, StorageError};
use crate::format::{NO_PAGE, PAGE_HEADER_SIZE, PageHeader, PageSize, PageType, Superblock};
use crate::frames::{FrameMut, FrameRef, Frames};
use crate::log::{Durability, LogStats};
use crate::page_file::{NO_STAMP, PageFile, PageUses};
use crate::page_set::PageSet;
use crate::page_table::PageTable;
#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::prelude::*;
use crate::spill::{Spill, SpillOpener, SpilledPage};
use alloc::collections::BTreeMap;
use core::cell::{Cell, Ref, RefCell};
use core::fmt;
use core::ops::{Deref, DerefMut};
#[cfg(feature = "std")]
use eggdb_platform::Memory;
use eggdb_platform_core::{ErrorKind, File};

pub(crate) const MAX_FRAMES: u32 = u32::MAX;

const REFERENCED: u8 = 1;
const DIRTY: u8 = 2;
const CONTENTS_CHECKED: u8 = 4;
const ALLOCATED: u8 = 8;

const EMPTY_FRAME_HEADER: PageHeader = PageHeader {
    page_type: PageType::FreeList,
    layout: 0,
    flags: 0,
    lsn: 0,
};

/// How much memory a [`PageCache`] keeps pages in, fixed when the cache is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheSize {
    /// This many pages.
    Pages(usize),
    /// As many whole pages as fit in this many bytes.
    Bytes(usize),
}

impl CacheSize {
    /// How many pages of `page_size` this size holds.
    pub fn pages(self, page_size: PageSize) -> usize {
        match self {
            Self::Pages(pages) => pages,
            Self::Bytes(bytes) => bytes / page_size.bytes(),
        }
    }
}

/// The page lookups one thread has made in every page cache of the process since it started:
/// the difference between two readings is what the work between them looked up, which
/// `EXPLAIN (ANALYZE, BUFFERS)` reports as `shared hit` and `read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PageLookups {
    /// Lookups answered from memory.
    pub hits: u64,
    /// Lookups that read the page from its file, including reads that failed.
    pub reads: u64,
}

impl PageLookups {
    /// What was looked up since `earlier`, a reading taken before this one on the same thread.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            hits: self.hits.saturating_sub(earlier.hits),
            reads: self.reads.saturating_sub(earlier.reads),
        }
    }
}

#[cfg(feature = "std")]
struct ThreadLookups {
    hits: Cell<u64>,
    reads: Cell<u64>,
}

#[cfg(feature = "std")]
thread_local! {
    static THREAD_LOOKUPS: ThreadLookups = const {
        ThreadLookups {
            hits: Cell::new(0),
            reads: Cell::new(0),
        }
    };
}

#[cfg(not(feature = "std"))]
static LOOKUP_HITS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[cfg(not(feature = "std"))]
static LOOKUP_READS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The page lookups this thread has made so far; without `std`, which has one thread, those of
/// the whole program.
pub fn thread_page_lookups() -> PageLookups {
    #[cfg(feature = "std")]
    let lookups = THREAD_LOOKUPS.with(|lookups| PageLookups {
        hits: lookups.hits.get(),
        reads: lookups.reads.get(),
    });
    #[cfg(not(feature = "std"))]
    let lookups = PageLookups {
        hits: LOOKUP_HITS.load(core::sync::atomic::Ordering::Relaxed) as u64,
        reads: LOOKUP_READS.load(core::sync::atomic::Ordering::Relaxed) as u64,
    };
    lookups
}

fn count_hit() {
    #[cfg(feature = "std")]
    THREAD_LOOKUPS.with(|lookups| lookups.hits.set(lookups.hits.get() + 1));
    #[cfg(not(feature = "std"))]
    LOOKUP_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

fn count_read() {
    #[cfg(feature = "std")]
    THREAD_LOOKUPS.with(|lookups| lookups.reads.set(lookups.reads.get() + 1));
    #[cfg(not(feature = "std"))]
    LOOKUP_READS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// What a [`PageCache`] holds and has done since it was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct CacheStats {
    /// How many pages the cache can hold at once.
    pub frames: usize,
    /// How many pages it holds now.
    pub cached_pages: usize,
    /// How many of them hold changes the next commit writes.
    pub dirty_pages: usize,
    /// Page lookups answered from memory.
    pub hits: u64,
    /// Page lookups that read the page from the file, including reads that failed.
    pub misses: u64,
    /// Pages dropped from memory to make room for others.
    pub evictions: u64,
    /// Pages logged and written to the file by commits.
    pub pages_written: u64,
    /// Committed images of pages changed since read transactions began, kept in memory for
    /// those transactions.
    pub before_images: usize,
}

/// The pages of a [`PageFile`] kept in a fixed amount of memory (D77): the buffer manager that
/// every structure of the engine reads and changes pages through.
///
/// Its memory is allocated once, when it is created, as [`CacheSize`] frames of one page each,
/// and it never grows. [`PageCache::read`] and [`PageCache::write`] pin a page in a frame and
/// return a handle, [`PageRef`] or [`PageMut`], that keeps it there until the handle is
/// dropped; many pages can be pinned at once. A page that is not in memory is read from the
/// file and its checksum verified, in a frame chosen by clock (second-chance) eviction: a
/// frame is taken from a page that is neither pinned nor changed, and was not used since the
/// clock hand last passed it.
///
/// Changed pages stay in memory until [`PageCache::commit`] logs them and writes them through
/// the [`PageFile`] (no-steal): nothing a transaction changes reaches the file before it
/// commits, and [`PageCache::rollback`] drops it all. A transaction that changes more pages
/// than the cache holds, or a cache whose frames are all pinned, fails with
/// [`StorageError::CacheFull`].
///
/// A page being written excludes every other handle to it, and a page being read excludes
/// writers; a conflicting request fails with [`StorageError::PageBorrowed`] rather than
/// waiting. The cache serves one thread; commits and rollbacks need it exclusively, so no page
/// handle outlives them. A [`Store`](crate::Store) puts it behind a lock and adds read
/// transactions, for which the cache keeps the committed images of pages the writer changes
/// (D86).
pub struct PageCache<F: File> {
    file: RefCell<PageFile<F>>,
    content_bytes: usize,
    frames: Frames,
    table: PageTable,
    pages: Box<[Cell<u64>]>,
    headers: Box<[Cell<PageHeader>]>,
    states: Box<[Cell<u8>]>,
    hand: Cell<usize>,
    dirty_pages: Cell<usize>,
    hits: Cell<u64>,
    misses: Cell<u64>,
    evictions: Cell<u64>,
    pages_written: Cell<u64>,
    dirty_frames: RefCell<Vec<usize>>,
    commit_order: Vec<usize>,
    images: RefCell<BeforeImages>,
    new_chains: RefCell<BTreeMap<u64, Box<[u8]>>>,
    value_compression: Cell<crate::compression::ValueCompression>,
    compressed_written: Cell<u64>,
    spill: RefCell<Spill>,
    learned: RefCell<crate::learned::LearnedRuns>,
}

impl<F: File> PageCache<F> {
    /// Lets a transaction change more pages than the cache holds (D1333): when every frame
    /// holds a changed page, one is written to a scratch file that `opener` opens the first
    /// time, and read back when it is needed again or the transaction commits. Without an
    /// opener such a transaction fails with [`StorageError::CacheFull`], as it does for an
    /// encrypted file, whose pages never leave memory in the clear.
    pub fn set_spill_opener(&mut self, opener: SpillOpener) {
        self.spill.get_mut().set_opener(opener);
    }

    /// Stores leaf pages compressed on disk from the next commit on (D1334); see
    /// [`PageFile::set_page_compression`].
    pub fn set_page_compression(&mut self, compress: bool) {
        self.file.get_mut().set_page_compression(compress);
    }

    /// Whether changed pages can move to a scratch file when the cache is full.
    pub fn can_spill(&self) -> bool {
        !self.file.borrow().is_encrypted() && self.spill.borrow().can_spill()
    }

    /// How many changed pages of the open transaction wait in the scratch file.
    pub fn spilled_pages(&self) -> usize {
        self.spill.borrow().pages.len()
    }

    /// Sets whether large values written from now on are compressed (see
    /// [`ValueCompression`](crate::ValueCompression)). Values already written keep their form.
    pub fn set_value_compression(&self, compression: crate::compression::ValueCompression) {
        self.value_compression.set(compression);
    }

    /// Whether large values written from now on are compressed.
    pub fn value_compression(&self) -> crate::compression::ValueCompression {
        self.value_compression.get()
    }

    pub(crate) fn note_compressed_value(&self, feature: u64) {
        self.compressed_written
            .set(self.compressed_written.get() | feature);
    }

    /// Keeps the cache's memory in RAM, never swapped out, for as long as the cache lives.
    /// Fails with the platform's error when the process may not lock that much memory.
    #[cfg(feature = "std")]
    pub fn lock_in_memory(&mut self) -> Result<(), StorageError> {
        self.frames.lock_in_memory().map_err(StorageError::from)
    }

    /// Moves the cache's frames to NUMA node `node` and keeps them there, so a reader pinned to
    /// that node's CPUs reads local memory. Fails with the platform's error for a node the
    /// machine does not have, or where memory cannot be placed (everywhere but Linux and
    /// Android).
    #[cfg(feature = "std")]
    pub fn place_on_numa_node(
        &mut self,
        node: eggdb_platform::NumaNodeId,
    ) -> Result<(), StorageError> {
        self.frames
            .place_on_numa_node(node)
            .map_err(StorageError::from)
    }

    /// Puts `file` behind a cache of `size`, taking its memory from `memory` now and never
    /// again. A size of no pages, or of more pages than [`u32::MAX`], is refused with
    /// [`StorageError::InvalidCacheSize`], and memory that can't be had fails with the
    /// platform's error.
    #[cfg(feature = "std")]
    pub fn new(
        file: PageFile<F>,
        memory: &impl Memory,
        size: CacheSize,
    ) -> Result<Self, StorageError> {
        let page_size = file.page_size();
        let frames = size.pages(page_size);
        if frames == 0 || u32::try_from(frames).is_err() {
            return Err(StorageError::InvalidCacheSize { pages: frames });
        }
        let frame_memory = Frames::new(memory, frames, page_size.bytes())?;
        Self::with_frames(file, frame_memory, frames)
    }

    /// Puts `file` behind a cache whose frames are `buffer`, as many whole pages as it holds:
    /// the fixed-frame cache of a device without an operating system allocator (D223, D1082),
    /// which never allocates frames again. A buffer too small for one page is refused with
    /// [`StorageError::InvalidCacheSize`].
    pub fn with_frame_buffer(
        file: PageFile<F>,
        buffer: &'static mut [u8],
    ) -> Result<Self, StorageError> {
        let page_bytes = file.page_size().bytes();
        let frames = buffer.len() / page_bytes;
        if frames == 0 || u32::try_from(frames).is_err() {
            return Err(StorageError::InvalidCacheSize { pages: frames });
        }
        let frame_memory = Frames::over_buffer(buffer, frames, page_bytes)?;
        Self::with_frames(file, frame_memory, frames)
    }

    fn with_frames(
        file: PageFile<F>,
        frame_memory: Frames,
        frames: usize,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            frames: frame_memory,
            table: PageTable::for_frames(frames)?,
            pages: cells::filled(frames, NO_PAGE)?,
            headers: cells::filled(frames, EMPTY_FRAME_HEADER)?,
            states: cells::filled(frames, 0)?,
            content_bytes: file.content_bytes(),
            file: RefCell::new(file),
            hand: Cell::new(0),
            dirty_pages: Cell::new(0),
            hits: Cell::new(0),
            misses: Cell::new(0),
            evictions: Cell::new(0),
            pages_written: Cell::new(0),
            dirty_frames: RefCell::new(cells::reserved(frames)?),
            commit_order: cells::reserved(frames)?,
            images: RefCell::new(BeforeImages::new(frames)),
            new_chains: RefCell::new(BTreeMap::new()),
            value_compression: Cell::new(crate::compression::ValueCompression::Off),
            compressed_written: Cell::new(0),
            spill: RefCell::new(Spill::default()),
            learned: RefCell::new(crate::learned::LearnedRuns::default()),
        })
    }

    /// The page size of the file.
    pub fn page_size(&self) -> PageSize {
        self.file.borrow().page_size()
    }

    /// How many bytes of a page its header and contents may take, without the tag that ends a
    /// page of an encrypted file.
    pub fn content_bytes(&self) -> usize {
        self.content_bytes
    }

    /// The key the file was opened with, when its pages are encrypted (D187).
    pub fn page_key(&self) -> Option<crate::page_cipher::PageKey> {
        self.file.borrow().page_key().cloned()
    }

    /// Changes the key the file opens with, as [`PageFile::change_key`] does.
    pub fn change_key(&mut self, key: crate::page_cipher::PageKey) -> Result<(), StorageError> {
        self.file.get_mut().change_key(key)
    }

    /// The superblock of the last commit.
    pub fn superblock(&self) -> Superblock {
        *self.file.borrow().superblock()
    }

    /// How commits wait for the disk (see [`PageFile::durability`]).
    pub fn durability(&self) -> Durability {
        self.file.borrow().durability()
    }

    /// Sets how later commits wait for the disk (see [`PageFile::set_durability`]).
    pub fn set_durability(&mut self, durability: Durability) -> Result<(), StorageError> {
        self.file.get_mut().set_durability(durability)
    }

    /// Makes every commit so far durable with one sync (see [`PageFile::sync`]).
    pub fn sync(&mut self) -> Result<(), StorageError> {
        self.file.get_mut().sync()
    }

    /// Writes a checkpoint (see [`PageFile::checkpoint`]). Pages changed since the last commit
    /// refuse it with [`StorageError::UncommittedChanges`]. The pages in memory stay valid: a
    /// checkpoint writes committed pages where they belong, unchanged.
    pub fn checkpoint(&mut self) -> Result<(), StorageError> {
        if self.dirty_pages.get() > 0 {
            return Err(StorageError::UncommittedChanges);
        }
        self.file.get_mut().checkpoint()
    }

    /// How much log a commit may leave before it checkpoints automatically (see
    /// [`PageFile::auto_checkpoint_bytes`]).
    pub fn auto_checkpoint_bytes(&self) -> Option<u64> {
        self.file.borrow().auto_checkpoint_bytes()
    }

    /// Sets how much log a commit may leave before it checkpoints automatically (see
    /// [`PageFile::set_auto_checkpoint_bytes`]).
    pub fn set_auto_checkpoint_bytes(&mut self, log_bytes: Option<u64>) {
        self.file.get_mut().set_auto_checkpoint_bytes(log_bytes);
    }

    /// What the log has replayed and checkpointed since the file was opened (see
    /// [`PageFile::log_stats`]).
    pub fn log_stats(&self) -> LogStats {
        self.file.borrow().log_stats()
    }

    /// What the cache holds and has done.
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            frames: self.frames.count(),
            cached_pages: self.table.len(),
            dirty_pages: self.dirty_pages.get(),
            hits: self.hits.get(),
            misses: self.misses.get(),
            evictions: self.evictions.get(),
            pages_written: self.pages_written.get(),
            before_images: self.images.borrow().len(),
        }
    }

    /// Pins data page `page_id` for reading, reading it from the file and verifying its
    /// checksum if it is not in memory. A page that is free, outside the file or failing its
    /// checksum is refused, the last with [`FormatError::ChecksumMismatch`] naming it.
    /// After a failed commit, or a commit whose automatic checkpoint failed, every page is
    /// refused with [`StorageError::NeedsReopen`].
    #[inline(always)]
    pub fn read(&self, page_id: u64) -> Result<PageRef<'_>, StorageError> {
        let frame = self.locate(page_id)?;
        let bytes = self
            .frames
            .read(frame)
            .ok_or(StorageError::PageBorrowed { page: page_id })?;
        Ok(PageRef {
            bytes,
            content_bytes: self.content_bytes,
            page_id,
            header: &self.headers[frame],
            state: &self.states[frame],
        })
    }

    /// Pins data page `page_id` for changing, reading it in as [`PageCache::read`] does. The
    /// change stays in memory until the next commit. The page must be in use, as for
    /// [`PageFile::write_page`].
    ///
    /// The page counts as unchecked afterwards (see [`PageRef::contents_checked`]): bytes
    /// written through the handle are checked again, by the structure that owns the page,
    /// before it trusts them.
    pub fn write(&self, page_id: u64) -> Result<PageMut<'_>, StorageError> {
        let page = self.write_keeping_check(page_id)?;
        page.state.set(page.state.get() & !CONTENTS_CHECKED);
        Ok(page)
    }

    pub(crate) fn write_keeping_check(&self, page_id: u64) -> Result<PageMut<'_>, StorageError> {
        self.file.borrow().check_writable()?;
        let frame = match self.table.get(page_id) {
            Some(frame) if self.is_dirty(frame as usize) => {
                self.hit(frame as usize);
                frame as usize
            }
            _ => {
                self.file.borrow().check_page_writable(page_id)?;
                self.locate(page_id)?
            }
        };
        let first_change = !self.is_dirty(frame);
        let bytes = self
            .frames
            .write(frame)
            .ok_or(StorageError::PageBorrowed { page: page_id })?;
        if first_change {
            self.keep_before_image(page_id, frame, &bytes)?;
        }
        self.mark_dirty(frame);
        Ok(PageMut {
            bytes,
            content_bytes: self.content_bytes,
            page_id,
            header: &self.headers[frame],
            state: &self.states[frame],
        })
    }

    /// Allocates a page through [`PageFile::allocate`] and pins it for writing, zeroed and with
    /// `header`. It is written to the file at the next commit.
    pub fn allocate(&self, header: PageHeader) -> Result<PageMut<'_>, StorageError> {
        check_header(&header)?;
        self.file.borrow().check_writable()?;
        let (frame, mut bytes) = self.claim_frame()?;
        let page_id = self.file.borrow_mut().allocate()?;
        bytes.fill(0);
        self.install(frame, page_id, header, REFERENCED | ALLOCATED);
        self.mark_dirty(frame);
        Ok(PageMut {
            bytes,
            content_bytes: self.content_bytes,
            page_id,
            header: &self.headers[frame],
            state: &self.states[frame],
        })
    }

    /// Gives page `page_id` back through [`PageFile::free`], dropping it from memory with any
    /// change to it. A pinned page is refused with [`StorageError::PageBorrowed`].
    pub fn free(&self, page_id: u64) -> Result<(), StorageError> {
        let cached = self.table.get(page_id).map(|frame| frame as usize);
        if cached.is_some_and(|frame| self.frames.is_latched(frame)) {
            return Err(StorageError::PageBorrowed { page: page_id });
        }
        self.file.borrow_mut().free(page_id)?;
        if let Ok(mut learned) = self.learned.try_borrow_mut() {
            learned.forget(page_id);
        }
        let spilled = self
            .spill
            .try_borrow_mut()
            .map_err(|_| StorageError::PageBorrowed { page: page_id })?
            .forget(page_id);
        let kept = match (cached, spilled) {
            (Some(frame), _) if self.states[frame].get() & ALLOCATED != 0 => Ok(()),
            (None, Some(spilled)) if spilled.state & ALLOCATED != 0 => Ok(()),
            _ => self.keep_freed_page(page_id, cached),
        };
        if let Some(frame) = cached {
            self.discard(frame);
        }
        kept
    }

    /// Commits every changed page, in page order, through the [`PageFile`]'s write-ahead log
    /// with `update` (see [`PageFile::commit`]): each page is logged whole, and written in
    /// place once the log is durable. The pages stay in memory, no longer changed.
    ///
    /// Everything that can refuse the commit is checked before the first write: the update
    /// (see [`PageFile::commit`]), and that no changed page is still held by a handle, which
    /// only a leaked handle can cause. A refused commit writes nothing and leaves the changes
    /// in memory, to commit again or roll back. A failed write or sync leaves the file refusing
    /// changes until it is opened again (D59).
    pub fn commit(&mut self, update: impl FnOnce(&mut Superblock)) -> Result<(), StorageError> {
        self.commit_stamped(NO_STAMP, update)
    }

    pub(crate) fn commit_stamped(
        &mut self,
        stamp: u64,
        update: impl FnOnce(&mut Superblock),
    ) -> Result<(), StorageError> {
        let mut order = core::mem::take(&mut self.commit_order);
        order.clear();
        let states = &self.states;
        order.extend(
            self.dirty_frames
                .get_mut()
                .iter()
                .copied()
                .filter(|&frame| states[frame].get() & DIRTY != 0),
        );
        order.sort_unstable_by_key(|&frame| (self.pages[frame].get(), frame));
        order.dedup();
        let spilled = self.spill.get_mut().listed();
        let compressed = self.compressed_written.get()
            | if self.file.get_mut().compresses_pages() {
                crate::format::Features::COMPRESSED_PAGES
            } else {
                0
            };
        let committed = self.write_and_commit(&order, &spilled, stamp, |superblock| {
            update(superblock);
            superblock.features.incompatible |= compressed;
        });
        if committed.is_ok() {
            self.compressed_written.set(0);
        }
        if committed.is_ok() {
            self.images.get_mut().commit();
            self.new_chains.get_mut().clear();
            self.spill.get_mut().clear();
            self.pages_written
                .set(self.pages_written.get() + spilled.len() as u64);
        }
        if committed.is_ok() && self.file.get_mut().has_failed() {
            self.drop_every_page();
        } else if committed.is_ok() {
            for &frame in &order {
                self.states[frame].set(self.states[frame].get() & !(DIRTY | ALLOCATED));
            }
            self.dirty_pages.set(0);
            self.dirty_frames.get_mut().clear();
            self.pages_written
                .set(self.pages_written.get() + order.len() as u64);
        } else if self.file.get_mut().has_failed() {
            self.drop_every_page();
        }
        self.commit_order = order;
        committed
    }

    /// Drops every change since the last commit: changed pages leave memory, and pages
    /// allocated or freed since are as the last commit left them (see [`PageFile::rollback`]).
    /// The changed pages leave memory even when the file refuses, such as after a failed
    /// commit.
    pub fn rollback(&mut self) -> Result<(), StorageError> {
        self.new_chains.get_mut().clear();
        self.spill.get_mut().clear();
        self.learned.get_mut().clear();
        self.compressed_written.set(0);
        self.drop_changes();
        self.images.get_mut().discard_pending();
        self.file.get_mut().rollback()
    }

    pub(crate) fn check_writable(&self) -> Result<(), StorageError> {
        self.file.borrow().check_writable()
    }

    pub(crate) fn check_not_suspended(&self) -> Result<(), StorageError> {
        self.file.borrow().check_not_suspended()
    }

    /// Gives the file up while the program is suspended (see [`PageFile::suspend`]). The
    /// pages in memory stay, so the commits after [`PageCache::resume`] find them warm.
    pub fn suspend(&mut self) -> Result<(), StorageError> {
        if self.dirty_pages.get() > 0 {
            return Err(StorageError::UncommittedChanges);
        }
        self.file.get_mut().suspend()
    }

    /// Takes the file back (see [`PageFile::resume`]).
    pub fn resume(&mut self) -> Result<(), StorageError> {
        self.file.get_mut().resume()
    }

    /// The file's bytes after a checkpoint (see [`PageFile::image`]).
    pub fn image(&mut self) -> Result<Vec<u8>, StorageError> {
        self.checkpoint()?;
        self.file.borrow().image()
    }

    /// Whether the file is suspended.
    pub fn is_suspended(&self) -> bool {
        self.file.borrow().is_suspended()
    }

    pub(crate) fn frame_count(&self) -> usize {
        self.frames.count()
    }

    pub(crate) fn allocated_in_this_transaction(&self, page_id: u64) -> bool {
        match self.table.get(page_id) {
            Some(frame) => self.states[frame as usize].get() & ALLOCATED != 0,
            None => self
                .spill
                .borrow()
                .pages
                .get(&page_id)
                .is_some_and(|spilled| spilled.state & ALLOCATED != 0),
        }
    }

    pub(crate) fn record_new_chain(&self, first_page: u64, key: &[u8]) {
        self.new_chains.borrow_mut().insert(first_page, key.into());
    }

    pub(crate) fn forget_new_chain(&self, first_page: u64, key: &[u8]) -> bool {
        let mut new_chains = self.new_chains.borrow_mut();
        if new_chains
            .get(&first_page)
            .is_some_and(|owner| **owner == *key)
        {
            new_chains.remove(&first_page);
            return true;
        }
        false
    }

    pub(crate) fn account_pages(&self, reachable: &PageSet) -> Result<PageUses, StorageError> {
        self.file.borrow().account_pages(reachable)
    }

    pub(crate) fn set_before_image_budget(&mut self, pages: usize) {
        self.images.get_mut().set_budget(pages);
    }

    pub(crate) fn begin_snapshot(&mut self) -> Result<u64, StorageError> {
        let version = self.images.get_mut().register_reader()?;
        let mut images = core::mem::replace(self.images.get_mut(), BeforeImages::new(0));
        let kept = self.keep_uncaptured_changes(&mut images);
        if kept.is_err() {
            images.release_reader(version);
        }
        *self.images.get_mut() = images;
        kept.map(|()| version)
    }

    pub(crate) fn join_snapshot(&mut self, version: u64) -> Result<(), StorageError> {
        self.images.get_mut().join_reader(version)
    }

    /// Whether a read transaction holds a snapshot of this cache.
    pub fn has_open_snapshots(&self) -> bool {
        self.images.borrow().has_readers()
    }

    pub(crate) fn end_snapshot(&mut self, version: u64) {
        self.images.get_mut().release_reader(version);
    }

    pub(crate) fn read_at(
        &self,
        page_id: u64,
        version: u64,
    ) -> Result<SnapshotPage<'_>, StorageError> {
        if self.file.borrow().has_failed() {
            return Err(StorageError::NeedsReopen);
        }
        let images = self
            .images
            .try_borrow()
            .map_err(|_| StorageError::PageBorrowed { page: page_id })?;
        images.check_live(version)?;
        match Ref::filter_map(images, |images| images.image_for(page_id, version)) {
            Ok(image) => Ok(SnapshotPage::Image {
                page_id,
                image,
                content_bytes: self.content_bytes,
            }),
            Err(_) => self.read(page_id).map(SnapshotPage::Current),
        }
    }

    #[cold]
    #[inline(never)]
    fn keep_before_image(
        &self,
        page_id: u64,
        frame: usize,
        page: &[u8],
    ) -> Result<(), StorageError> {
        let mut images = self
            .images
            .try_borrow_mut()
            .map_err(|_| StorageError::PageBorrowed { page: page_id })?;
        if !images.wants_images() {
            return Ok(());
        }
        let checked = self.states[frame].get() & CONTENTS_CHECKED != 0;
        images.keep_pending(page_id, self.headers[frame].get(), checked, page)
    }

    fn keep_freed_page(&self, page_id: u64, cached: Option<usize>) -> Result<(), StorageError> {
        let mut images = self
            .images
            .try_borrow_mut()
            .map_err(|_| StorageError::PageBorrowed { page: page_id })?;
        if !images.wants_image_of(page_id) {
            return Ok(());
        }
        if let Some(frame) = cached.filter(|&frame| !self.is_dirty(frame)) {
            let bytes = self
                .frames
                .read(frame)
                .ok_or(StorageError::PageBorrowed { page: page_id })?;
            let checked = self.states[frame].get() & CONTENTS_CHECKED != 0;
            return images.keep_pending(page_id, self.headers[frame].get(), checked, &bytes);
        }
        self.keep_committed_image(&mut images, page_id)
    }

    fn keep_uncaptured_changes(&self, images: &mut BeforeImages) -> Result<(), StorageError> {
        if !images.wants_images() {
            return Ok(());
        }
        let dirty_frames = self.dirty_frames.borrow();
        for &frame in dirty_frames.iter() {
            let state = self.states[frame].get();
            if state & DIRTY != 0 && state & ALLOCATED == 0 {
                self.keep_committed_image(images, self.pages[frame].get())?;
            }
        }
        let spilled: Vec<u64> = self
            .spill
            .borrow()
            .pages
            .iter()
            .filter(|(_, spilled)| spilled.state & ALLOCATED == 0)
            .map(|(&page_id, _)| page_id)
            .collect();
        for page_id in spilled {
            self.keep_committed_image(images, page_id)?;
        }
        let file = self.file.borrow();
        for page_id in file.freed_committed_pages() {
            self.keep_committed_image(images, page_id)?;
        }
        Ok(())
    }

    fn keep_committed_image(
        &self,
        images: &mut BeforeImages,
        page_id: u64,
    ) -> Result<(), StorageError> {
        if !images.wants_image_of(page_id) {
            return Ok(());
        }
        let page_bytes = self.page_size().bytes();
        let mut page = Vec::new();
        page.try_reserve_exact(page_bytes).map_err(|_| {
            StorageError::Io(eggdb_platform_core::Error::new(ErrorKind::OutOfMemory))
        })?;
        page.resize(page_bytes, 0);
        let header = self.file.borrow().read_page(page_id, &mut page)?;
        images.keep_pending(page_id, header, false, &page)
    }

    fn drop_every_page(&mut self) {
        for frame in 0..self.frames.count() {
            if self.pages[frame].get() != NO_PAGE {
                self.discard(frame);
            }
        }
        self.dirty_frames.get_mut().clear();
        self.images.get_mut().discard_all();
        self.new_chains.get_mut().clear();
        self.spill.get_mut().clear();
        self.learned.get_mut().clear();
    }

    fn drop_changes(&mut self) {
        let dirty_frames = core::mem::take(self.dirty_frames.get_mut());
        for &frame in &dirty_frames {
            if self.is_dirty(frame) {
                self.discard(frame);
            }
        }
        *self.dirty_frames.get_mut() = dirty_frames;
        self.dirty_frames.get_mut().clear();
    }

    fn write_and_commit(
        &mut self,
        order: &[usize],
        spilled: &[(u64, SpilledPage)],
        stamp: u64,
        update: impl FnOnce(&mut Superblock),
    ) -> Result<(), StorageError> {
        self.check_frames_writable(order, spilled)?;
        let prepared =
            self.file
                .get_mut()
                .prepare_commit(stamp, order.len() + spilled.len(), update)?;
        let logged = self
            .log_frames(order)
            .and_then(|()| self.log_spilled(spilled));
        if let Err(error) = logged {
            self.file.get_mut().abort_commit();
            return Err(error);
        }
        self.file.get_mut().finish_commit(prepared)
    }

    fn check_frames_writable(
        &self,
        order: &[usize],
        spilled: &[(u64, SpilledPage)],
    ) -> Result<(), StorageError> {
        let file = self.file.borrow();
        for &frame in order {
            let page_id = self.pages[frame].get();
            if self.frames.is_latched(frame) {
                return Err(StorageError::PageBorrowed { page: page_id });
            }
            file.check_page_writable(page_id)?;
        }
        for &(page_id, _) in spilled {
            file.check_page_writable(page_id)?;
        }
        Ok(())
    }

    fn log_spilled(&mut self, spilled: &[(u64, SpilledPage)]) -> Result<(), StorageError> {
        if spilled.is_empty() {
            return Ok(());
        }
        let mut page = Vec::new();
        page.try_reserve_exact(self.page_size().bytes())
            .map_err(|_| {
                StorageError::Io(eggdb_platform_core::Error::new(ErrorKind::OutOfMemory))
            })?;
        page.resize(self.page_size().bytes(), 0);
        let spill = self.spill.get_mut();
        let file = self.file.get_mut();
        for &(page_id, kept) in spilled {
            spill.read(kept, &mut page)?;
            file.log_page(page_id, &mut page, &kept.header)?;
        }
        Ok(())
    }

    fn log_frames(&self, order: &[usize]) -> Result<(), StorageError> {
        let mut file = self.file.borrow_mut();
        for &frame in order {
            let page_id = self.pages[frame].get();
            let mut bytes = self
                .frames
                .write(frame)
                .ok_or(StorageError::PageBorrowed { page: page_id })?;
            let header = self.headers[frame].get();
            let lsn = file.log_page(page_id, &mut bytes, &header)?;
            self.headers[frame].set(PageHeader { lsn, ..header });
        }
        Ok(())
    }

    #[inline(always)]
    fn locate(&self, page_id: u64) -> Result<usize, StorageError> {
        match self.table.get(page_id) {
            Some(frame) => {
                self.hit(frame as usize);
                Ok(frame as usize)
            }
            None => self.load(page_id),
        }
    }

    #[inline(always)]
    fn hit(&self, frame: usize) {
        self.hits.set(self.hits.get() + 1);
        count_hit();
        self.states[frame].set(self.states[frame].get() | REFERENCED);
    }

    fn load(&self, page_id: u64) -> Result<usize, StorageError> {
        let file = self.file.borrow();
        if file.has_failed() {
            return Err(StorageError::NeedsReopen);
        }
        file.check_page_in_use(page_id)?;
        drop(file);
        let spilled = self.spill.borrow().pages.get(&page_id).copied();
        if let Some(spilled) = spilled {
            return self.load_spilled(page_id, spilled);
        }
        let (frame, mut bytes) = self.claim_frame()?;
        self.misses.set(self.misses.get() + 1);
        count_read();
        let header = self.file.borrow().read_page(page_id, &mut bytes)?;
        drop(bytes);
        self.install(frame, page_id, header, REFERENCED);
        Ok(frame)
    }

    #[cold]
    #[inline(never)]
    fn load_spilled(&self, page_id: u64, spilled: SpilledPage) -> Result<usize, StorageError> {
        let (frame, mut bytes) = self.claim_frame()?;
        let mut spill = self
            .spill
            .try_borrow_mut()
            .map_err(|_| StorageError::PageBorrowed { page: page_id })?;
        spill.read(spilled, &mut bytes)?;
        spill.forget(page_id);
        drop(spill);
        drop(bytes);
        self.install(frame, page_id, spilled.header, REFERENCED | spilled.state);
        self.mark_dirty(frame);
        Ok(frame)
    }

    #[cold]
    #[inline(never)]
    fn spill_one(&self) -> Result<Option<usize>, StorageError> {
        if !self.can_spill() {
            return Ok(None);
        }
        let count = self.frames.count();
        for _ in 0..count {
            let frame = self.hand.get();
            self.hand
                .set(if frame + 1 == count { 0 } else { frame + 1 });
            if !self.is_dirty(frame) || self.frames.is_latched(frame) {
                continue;
            }
            let page_id = self.pages[frame].get();
            let bytes = self
                .frames
                .read(frame)
                .ok_or(StorageError::PageBorrowed { page: page_id })?;
            let state = self.states[frame].get() & (ALLOCATED | CONTENTS_CHECKED);
            self.spill
                .try_borrow_mut()
                .map_err(|_| StorageError::PageBorrowed { page: page_id })?
                .keep(page_id, &bytes, self.headers[frame].get(), state)?;
            drop(bytes);
            self.discard(frame);
            return Ok(Some(frame));
        }
        Ok(None)
    }

    fn claim_frame(&self) -> Result<(usize, FrameMut<'_>), StorageError> {
        let count = self.frames.count();
        for _ in 0..count.saturating_mul(2) {
            let frame = self.hand.get();
            self.hand
                .set(if frame + 1 == count { 0 } else { frame + 1 });
            let state = self.states[frame].get();
            if state & DIRTY != 0 {
                continue;
            }
            if state & REFERENCED != 0 {
                self.states[frame].set(state & !REFERENCED);
                continue;
            }
            if let Some(bytes) = self.frames.write(frame) {
                if self.pages[frame].get() != NO_PAGE {
                    self.evictions.set(self.evictions.get() + 1);
                }
                self.empty(frame);
                return Ok((frame, bytes));
            }
        }
        if let Some(frame) = self.spill_one()?
            && let Some(bytes) = self.frames.write(frame)
        {
            return Ok((frame, bytes));
        }
        Err(self.cache_full())
    }

    fn cache_full(&self) -> StorageError {
        let frames = self.frames.count();
        StorageError::CacheFull {
            frames,
            pinned: (0..frames)
                .filter(|&frame| self.frames.is_latched(frame))
                .count(),
            dirty: self.dirty_pages.get(),
        }
    }

    fn install(&self, frame: usize, page_id: u64, header: PageHeader, state: u8) {
        self.pages[frame].set(page_id);
        self.headers[frame].set(header);
        self.states[frame].set(state);
        self.table.insert(page_id, frame as u32);
    }

    fn discard(&self, frame: usize) {
        if self.is_dirty(frame) {
            self.dirty_pages.set(self.dirty_pages.get() - 1);
        }
        self.empty(frame);
    }

    fn empty(&self, frame: usize) {
        let page_id = self.pages[frame].replace(NO_PAGE);
        if page_id != NO_PAGE {
            self.table.remove(page_id);
        }
        self.states[frame].set(0);
    }

    fn mark_dirty(&self, frame: usize) {
        let state = self.states[frame].get();
        if state & DIRTY == 0 {
            self.states[frame].set(state | DIRTY);
            self.dirty_pages.set(self.dirty_pages.get() + 1);
            let mut dirty_frames = self.dirty_frames.borrow_mut();
            if dirty_frames.len() == dirty_frames.capacity() {
                dirty_frames.retain(|&listed| self.is_dirty(listed) && listed != frame);
                dirty_frames.sort_unstable();
                dirty_frames.dedup();
            }
            dirty_frames.push(frame);
        }
    }

    fn is_dirty(&self, frame: usize) -> bool {
        self.states[frame].get() & DIRTY != 0
    }
}

impl<F: File> fmt::Debug for PageCache<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageCache")
            .field("file", &self.file)
            .field("frames", &self.frames)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

pub(crate) trait TreePage: Deref<Target = [u8]> {
    fn page_id(&self) -> u64;
    fn header(&self) -> PageHeader;
    fn contents_checked(&self) -> bool;
    fn set_contents_checked(&self);
}

pub(crate) trait PageSource {
    type Page<'a>: TreePage
    where
        Self: 'a;

    fn page(&self, page_id: u64) -> Result<Self::Page<'_>, StorageError>;

    fn page_size(&self) -> PageSize;

    fn content_bytes(&self) -> usize;

    fn page_count(&self) -> u64;

    /// The learned models of sealed LSM runs the page cache keeps (D1336), shared by the
    /// writer and every snapshot: a model names the log position of its run's root page, so
    /// a reader whose root differs builds its own.
    fn learned_runs(&self) -> Option<&RefCell<crate::learned::LearnedRuns>> {
        None
    }
}

impl<F: File> PageSource for PageCache<F> {
    type Page<'a>
        = PageRef<'a>
    where
        Self: 'a;

    #[inline(always)]
    fn page(&self, page_id: u64) -> Result<PageRef<'_>, StorageError> {
        self.read(page_id)
    }

    fn page_size(&self) -> PageSize {
        PageCache::page_size(self)
    }

    fn content_bytes(&self) -> usize {
        PageCache::content_bytes(self)
    }

    fn page_count(&self) -> u64 {
        self.file.borrow().page_count()
    }

    fn learned_runs(&self) -> Option<&RefCell<crate::learned::LearnedRuns>> {
        Some(&self.learned)
    }
}

pub(crate) struct Snapshot<'a, F: File> {
    pub(crate) cache: &'a PageCache<F>,
    pub(crate) version: u64,
}

impl<F: File> PageSource for Snapshot<'_, F> {
    type Page<'a>
        = SnapshotPage<'a>
    where
        Self: 'a;

    fn page(&self, page_id: u64) -> Result<SnapshotPage<'_>, StorageError> {
        self.cache.read_at(page_id, self.version)
    }

    fn page_size(&self) -> PageSize {
        self.cache.page_size()
    }

    fn content_bytes(&self) -> usize {
        self.cache.content_bytes()
    }

    fn page_count(&self) -> u64 {
        PageSource::page_count(self.cache)
    }

    fn learned_runs(&self) -> Option<&RefCell<crate::learned::LearnedRuns>> {
        Some(&self.cache.learned)
    }
}

pub(crate) enum SnapshotPage<'a> {
    Current(PageRef<'a>),
    Image {
        page_id: u64,
        image: Ref<'a, PageImage>,
        content_bytes: usize,
    },
}

impl Deref for SnapshotPage<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Current(page) => page,
            Self::Image {
                image,
                content_bytes,
                ..
            } => &image.bytes[PAGE_HEADER_SIZE..*content_bytes],
        }
    }
}

impl TreePage for SnapshotPage<'_> {
    fn page_id(&self) -> u64 {
        match self {
            Self::Current(page) => page.page_id,
            Self::Image { page_id, .. } => *page_id,
        }
    }

    fn header(&self) -> PageHeader {
        match self {
            Self::Current(page) => page.header(),
            Self::Image { image, .. } => image.header,
        }
    }

    fn contents_checked(&self) -> bool {
        match self {
            Self::Current(page) => page.contents_checked(),
            Self::Image { image, .. } => image.checked.get(),
        }
    }

    fn set_contents_checked(&self) {
        match self {
            Self::Current(page) => page.set_contents_checked(),
            Self::Image { image, .. } => image.checked.set(true),
        }
    }
}

impl TreePage for PageRef<'_> {
    #[inline(always)]
    fn page_id(&self) -> u64 {
        self.page_id
    }

    #[inline(always)]
    fn header(&self) -> PageHeader {
        self.header.get()
    }

    #[inline(always)]
    fn contents_checked(&self) -> bool {
        self.state.get() & CONTENTS_CHECKED != 0
    }

    #[inline(always)]
    fn set_contents_checked(&self) {
        self.state.set(self.state.get() | CONTENTS_CHECKED);
    }
}

fn check_header(header: &PageHeader) -> Result<(), StorageError> {
    if header.flags != 0 {
        return Err(FormatError::InvalidField { field: "flags" }.into());
    }
    Ok(())
}

/// A page pinned in a [`PageCache`] for reading, which stays in memory until this handle is
/// dropped. It dereferences to the page's contents after its header.
#[derive(Debug)]
pub struct PageRef<'a> {
    bytes: FrameRef<'a>,
    content_bytes: usize,
    page_id: u64,
    header: &'a Cell<PageHeader>,
    state: &'a Cell<u8>,
}

impl PageRef<'_> {
    /// The page's number.
    pub fn page_id(&self) -> u64 {
        self.page_id
    }

    /// The page's header.
    pub fn header(&self) -> PageHeader {
        self.header.get()
    }

    /// Whether the structure that owns the page has checked its contents since the cache last
    /// read it from the file. The cache clears this whenever it reads a page in, and
    /// [`PageCache::write`] clears it too, so a structure checks each page once per read from
    /// the file, or after a change it did not make itself, instead of on every use (D9).
    pub fn contents_checked(&self) -> bool {
        self.state.get() & CONTENTS_CHECKED != 0
    }

    pub(crate) fn set_contents_checked(&self) {
        self.state.set(self.state.get() | CONTENTS_CHECKED);
    }
}

impl Deref for PageRef<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[PAGE_HEADER_SIZE..self.content_bytes]
    }
}

/// A page pinned in a [`PageCache`] for changing, which no other handle can reach until this
/// one is dropped. It dereferences to the page's contents after its header; the change is
/// written at the next commit.
#[derive(Debug)]
pub struct PageMut<'a> {
    bytes: FrameMut<'a>,
    content_bytes: usize,
    page_id: u64,
    header: &'a Cell<PageHeader>,
    state: &'a Cell<u8>,
}

impl PageMut<'_> {
    /// The page's number.
    pub fn page_id(&self) -> u64 {
        self.page_id
    }

    /// The page's header.
    pub fn header(&self) -> PageHeader {
        self.header.get()
    }

    /// Sets the header the page is written with. Flags other than zero are refused, as the
    /// format requires.
    pub fn set_header(&mut self, header: PageHeader) -> Result<(), StorageError> {
        check_header(&header)?;
        self.header.set(header);
        Ok(())
    }

    /// Whether the structure that owns the page has checked its contents since the cache last
    /// read it from the file (see [`PageRef::contents_checked`]). A page allocated in this
    /// cache starts unchecked.
    pub fn contents_checked(&self) -> bool {
        self.state.get() & CONTENTS_CHECKED != 0
    }

    pub(crate) fn set_contents_checked(&self) {
        self.state.set(self.state.get() | CONTENTS_CHECKED);
    }
}

impl Deref for PageMut<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[PAGE_HEADER_SIZE..self.content_bytes]
    }
}

impl DerefMut for PageMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[PAGE_HEADER_SIZE..self.content_bytes]
    }
}

#[cfg(test)]
mod tests {
    use super::{CacheSize, PageCache, PageLookups, thread_page_lookups};
    use crate::error::{FormatError, StorageError};
    use crate::format::{Access, Features, FileId, PageHeader, PageSize, PageType, Superblock};
    use crate::page_file::{CreateOptions, PageFile};
    use crate::test_rng::TestRng;
    use eggdb_platform::{
        CrashMode, ErrorKind, File, FileSystem, OpenMode, SimFile, SimFileSystem, SimMemory,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    const DB: &str = "db";

    fn leaf() -> PageHeader {
        PageHeader {
            page_type: PageType::BTreeLeaf,
            layout: 1,
            flags: 0,
            lsn: 0,
        }
    }

    fn create(fs: &SimFileSystem, frames: usize) -> PageCache<SimFile> {
        let options = CreateOptions {
            page_size: PageSize::DEFAULT,
            file_id: FileId(*b"page-cache-tests"),
        };
        let file = PageFile::create(fs, Path::new(DB), options).unwrap();
        PageCache::new(file, &SimMemory::new(), CacheSize::Pages(frames)).unwrap()
    }

    fn open(fs: &SimFileSystem, access: Access, frames: usize) -> PageCache<SimFile> {
        let file = PageFile::open(fs, Path::new(DB), access).unwrap();
        PageCache::new(file, &SimMemory::new(), CacheSize::Pages(frames)).unwrap()
    }

    fn allocate_filled(cache: &PageCache<SimFile>, fill: u8) -> u64 {
        let mut page = cache.allocate(leaf()).unwrap();
        page.fill(fill);
        page.page_id()
    }

    fn committed_pages(fs: &SimFileSystem, count: usize, frames: usize) -> Vec<u64> {
        let mut cache = create(fs, frames);
        let mut pages = Vec::new();
        for chunk in 0..count.div_ceil(frames) {
            for _ in 0..frames.min(count - chunk * frames) {
                pages.push(allocate_filled(&cache, pages.len() as u8));
            }
            cache.commit(|_| {}).unwrap();
        }
        pages
    }

    fn fill_of(cache: &PageCache<SimFile>, page_id: u64) -> u8 {
        let page = cache.read(page_id).unwrap();
        assert!(page.iter().all(|&byte| byte == page[0]));
        page[0]
    }

    fn spilling(fs: &SimFileSystem, frames: usize) -> PageCache<SimFile> {
        let mut cache = create(fs, frames);
        let scratch = fs.clone();
        cache.set_spill_opener(Box::new(move || {
            scratch
                .open(Path::new("db-spill"), OpenMode::Create)
                .map(|file| Box::new(file) as Box<dyn File>)
                .map_err(Into::into)
        }));
        cache
    }

    #[test]
    fn a_transaction_larger_than_the_cache_spills_and_commits() {
        let fs = SimFileSystem::new();
        let mut cache = spilling(&fs, 4);
        let pages: Vec<u64> = (0..12)
            .map(|fill| allocate_filled(&cache, fill as u8))
            .collect();
        assert!(cache.spilled_pages() > 0);
        for (fill, &page) in pages.iter().enumerate() {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
        cache.write(pages[0]).unwrap().fill(99);
        cache.commit(|_| {}).unwrap();
        assert_eq!(cache.spilled_pages(), 0);
        drop(cache);
        let cache = open(&fs, Access::ReadOnly, 4);
        assert_eq!(fill_of(&cache, pages[0]), 99);
        for (fill, &page) in pages.iter().enumerate().skip(1) {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
    }

    #[test]
    fn a_rollback_drops_spilled_pages() {
        let fs = SimFileSystem::new();
        let committed = committed_pages(&fs, 4, 4);
        let file = PageFile::open(&fs, Path::new(DB), Access::ReadWrite).unwrap();
        let mut cache = PageCache::new(file, &SimMemory::new(), CacheSize::Pages(4)).unwrap();
        let scratch = fs.clone();
        cache.set_spill_opener(Box::new(move || {
            scratch
                .open(Path::new("db-spill"), OpenMode::Create)
                .map(|file| Box::new(file) as Box<dyn File>)
                .map_err(Into::into)
        }));
        for &page in &committed {
            cache.write(page).unwrap().fill(200);
        }
        for _ in 0..8 {
            allocate_filled(&cache, 7);
        }
        assert!(cache.spilled_pages() > 0);
        cache.rollback().unwrap();
        assert_eq!(cache.spilled_pages(), 0);
        for (fill, &page) in committed.iter().enumerate() {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
    }

    #[test]
    fn a_commit_larger_than_the_log_buffer_writes_ahead_and_survives_a_reopen() {
        let fs = SimFileSystem::new();
        let mut cache = spilling(&fs, 8);
        let pages: Vec<u64> = (0..1_500)
            .map(|index| allocate_filled(&cache, (index % 251) as u8))
            .collect();
        cache.commit(|_| {}).unwrap();
        drop(cache);
        let cache = open(&fs, Access::ReadOnly, 8);
        for (index, &page) in pages.iter().enumerate() {
            assert_eq!(fill_of(&cache, page), (index % 251) as u8);
        }
    }

    #[test]
    fn compressed_leaf_pages_read_back_whole_after_a_reopen() {
        let fs = SimFileSystem::new();
        let options = CreateOptions {
            page_size: PageSize::from_log2(14).unwrap(),
            file_id: FileId(*b"page-cache-tests"),
        };
        let file = PageFile::create(&fs, Path::new(DB), options).unwrap();
        let mut cache = PageCache::new(file, &SimMemory::new(), CacheSize::Pages(8)).unwrap();
        cache.set_page_compression(true);
        let mut pages = Vec::new();
        for fill in 0..4u8 {
            let mut page = cache.allocate(leaf()).unwrap();
            for (at, byte) in page.iter_mut().enumerate().skip(16) {
                *byte = if at % 512 == 0 { fill } else { 0 };
            }
            pages.push(page.page_id());
        }
        cache.commit(|_| {}).unwrap();
        assert_ne!(
            cache.superblock().features.incompatible & Features::COMPRESSED_PAGES,
            0
        );
        drop(cache);
        let raw = fs.open(Path::new(DB), OpenMode::Read).unwrap();
        let mut stored = vec![0; 1 << 14];
        raw.read_exact_at(&mut stored, pages[0] << 14).unwrap();
        assert_eq!(
            u16::from_le_bytes([stored[6], stored[7]]) & crate::format::PAGE_COMPRESSED,
            crate::format::PAGE_COMPRESSED
        );
        let file = PageFile::open(&fs, Path::new(DB), Access::ReadOnly).unwrap();
        let cache = PageCache::new(file, &SimMemory::new(), CacheSize::Pages(8)).unwrap();
        for (fill, &page_id) in pages.iter().enumerate() {
            let page = cache.read(page_id).unwrap();
            assert_eq!(page.header().flags, 0);
            for (at, &byte) in page.iter().enumerate().skip(16) {
                assert_eq!(byte, if at % 512 == 0 { fill as u8 } else { 0 });
            }
        }
    }

    #[test]
    fn compressed_pages_are_logged_short_and_replayed_after_a_crash() {
        let fs = SimFileSystem::new();
        let options = CreateOptions {
            page_size: PageSize::from_log2(14).unwrap(),
            file_id: FileId(*b"page-cache-tests"),
        };
        let file = PageFile::create(&fs, Path::new(DB), options).unwrap();
        let mut cache = PageCache::new(file, &SimMemory::new(), CacheSize::Pages(8)).unwrap();
        cache.set_page_compression(true);
        let page_id = {
            let mut page = cache.allocate(leaf()).unwrap();
            page[16..].fill(0);
            page[100] = 42;
            page.page_id()
        };
        cache.commit(|_| {}).unwrap();
        assert!(cache.log_stats().bytes_since_checkpoint < (1 << 14) as u64);
        drop(cache);
        fs.crash(CrashMode::DropUnsynced);
        let file = PageFile::open(&fs, Path::new(DB), Access::ReadWrite).unwrap();
        let cache = PageCache::new(file, &SimMemory::new(), CacheSize::Pages(8)).unwrap();
        let page = cache.read(page_id).unwrap();
        assert_eq!(page[100], 42);
        assert!(
            page[16..100]
                .iter()
                .chain(&page[101..])
                .all(|&byte| byte == 0)
        );
    }

    #[test]
    fn without_an_opener_a_full_cache_still_refuses() {
        let fs = SimFileSystem::new();
        let cache = create(&fs, 2);
        allocate_filled(&cache, 1);
        allocate_filled(&cache, 2);
        assert!(matches!(
            cache.allocate(leaf()),
            Err(StorageError::CacheFull { .. })
        ));
    }

    #[test]
    fn this_threads_lookups_count_a_read_then_a_hit() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 3, 4);
        let cache = open(&fs, Access::ReadOnly, 4);
        let before = thread_page_lookups();
        assert_eq!(fill_of(&cache, pages[1]), 1);
        assert_eq!(fill_of(&cache, pages[1]), 1);
        let looked_up = thread_page_lookups().since(before);
        assert_eq!(looked_up, PageLookups { hits: 1, reads: 1 });
        let elsewhere = std::thread::spawn(thread_page_lookups).join().unwrap();
        assert_eq!(elsewhere, PageLookups::default());
    }

    #[test]
    fn a_second_read_is_a_hit() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 3, 4);
        let cache = open(&fs, Access::ReadOnly, 4);
        assert_eq!(fill_of(&cache, pages[1]), 1);
        assert_eq!(fill_of(&cache, pages[1]), 1);
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses, stats.evictions), (1, 1, 0));
        assert_eq!((stats.frames, stats.cached_pages), (4, 1));
    }

    #[test]
    fn a_pinned_page_is_never_evicted() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 6, 2);
        let cache = open(&fs, Access::ReadOnly, 2);
        let pinned = cache.read(pages[0]).unwrap();
        for (fill, &page) in pages.iter().enumerate().skip(1) {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
        assert_eq!(pinned[0], 0);
        drop(pinned);
        let before = cache.stats();
        fill_of(&cache, pages[0]);
        assert_eq!(cache.stats().hits, before.hits + 1);
        assert_eq!(before.evictions, 4);
    }

    #[test]
    fn the_clock_gives_a_recently_used_page_a_second_chance() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 5, 3);
        let cache = open(&fs, Access::ReadOnly, 3);
        for &page in &pages[..3] {
            fill_of(&cache, page);
        }
        fill_of(&cache, pages[3]);
        assert!(cache.table.get(pages[0]).is_none());
        fill_of(&cache, pages[1]);
        fill_of(&cache, pages[4]);
        assert!(cache.table.get(pages[1]).is_some());
        assert!(cache.table.get(pages[2]).is_none());
    }

    #[test]
    fn every_frame_pinned_is_a_readable_error() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 3, 2);
        let cache = open(&fs, Access::ReadOnly, 2);
        let _first = cache.read(pages[0]).unwrap();
        let _second = cache.read(pages[1]).unwrap();
        let error = cache.read(pages[2]).unwrap_err();
        assert!(matches!(
            error,
            StorageError::CacheFull {
                frames: 2,
                pinned: 2,
                dirty: 0
            }
        ));
        assert!(error.to_string().contains("2 pinned by open page handles"));
    }

    #[test]
    fn changes_stay_in_memory_until_their_commit_and_beyond_the_budget_fail() {
        let fs = SimFileSystem::new();
        let mut cache = create(&fs, 3);
        cache.commit(|_| {}).unwrap();
        let before = fs.operation_count();
        let pages: Vec<u64> = (0..3).map(|fill| allocate_filled(&cache, fill)).collect();
        assert_eq!(fs.operation_count(), before);
        let error = cache.allocate(leaf()).unwrap_err();
        assert!(matches!(
            error,
            StorageError::CacheFull {
                frames: 3,
                pinned: 0,
                dirty: 3
            }
        ));
        assert!(
            error
                .to_string()
                .contains("3 changed by the uncommitted transaction")
        );
        assert_eq!(fs.operation_count(), before);
        assert_eq!(cache.stats().dirty_pages, 3);
        cache.commit(|_| {}).unwrap();
        assert_eq!(cache.stats().dirty_pages, 0);
        assert_eq!(cache.stats().pages_written, 3);
        let fourth = allocate_filled(&cache, 9);
        assert_eq!(cache.stats().evictions, 1);
        cache.commit(|_| {}).unwrap();
        drop(cache);
        let cache = open(&fs, Access::ReadOnly, 2);
        for (fill, &page) in pages.iter().enumerate() {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
        assert_eq!(fill_of(&cache, fourth), 9);
    }

    #[test]
    fn a_rollback_drops_every_change_since_the_commit() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 2, 4);
        let mut cache = open(&fs, Access::ReadWrite, 4);
        cache.write(pages[0]).unwrap().fill(7);
        let added = allocate_filled(&cache, 8);
        cache.free(pages[1]).unwrap();
        assert_eq!(cache.stats().dirty_pages, 2);
        cache.rollback().unwrap();
        assert_eq!(cache.stats().dirty_pages, 0);
        assert_eq!(fill_of(&cache, pages[0]), 0);
        assert_eq!(fill_of(&cache, pages[1]), 1);
        assert!(matches!(
            cache.read(added),
            Err(StorageError::PageOutOfRange { .. })
        ));
        assert_eq!(allocate_filled(&cache, 3), added);
        cache.commit(|_| {}).unwrap();
    }

    fn assert_refused_commit_wrote_nothing(
        fs: &SimFileSystem,
        mut cache: PageCache<SimFile>,
        update: impl FnOnce(&mut Superblock),
        expected: StorageError,
    ) {
        let before = fs.operation_count();
        let error = cache.commit(update).unwrap_err();
        assert_eq!(error.to_string(), expected.to_string());
        assert_eq!(fs.operation_count(), before);
        assert!(cache.stats().dirty_pages > 0);
        cache.rollback().unwrap();
        assert_eq!(cache.stats().dirty_pages, 0);
        cache.commit(|_| {}).unwrap();
    }

    #[test]
    fn a_commit_refused_for_its_update_writes_no_page() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 2, 4);
        let mut cache = open(&fs, Access::ReadWrite, 4);
        cache
            .commit(|superblock| superblock.catalog_root = pages[0])
            .unwrap();
        cache.write(pages[1]).unwrap().fill(9);
        assert_refused_commit_wrote_nothing(
            &fs,
            cache,
            |superblock| superblock.catalog_root = 999_999_999,
            FormatError::InvalidField {
                field: "catalog_root",
            }
            .into(),
        );
        let cache = open(&fs, Access::ReadOnly, 4);
        assert_eq!(cache.superblock().catalog_root, pages[0]);
        assert_eq!(fill_of(&cache, pages[1]), 1);
    }

    #[test]
    fn a_commit_refused_for_freeing_the_catalog_root_writes_no_page() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 2, 4);
        let mut cache = open(&fs, Access::ReadWrite, 4);
        cache
            .commit(|superblock| superblock.catalog_root = pages[0])
            .unwrap();
        cache.write(pages[1]).unwrap().fill(9);
        cache.free(pages[0]).unwrap();
        assert_refused_commit_wrote_nothing(
            &fs,
            cache,
            |_| {},
            FormatError::InvalidField {
                field: "catalog_root",
            }
            .into(),
        );
        let cache = open(&fs, Access::ReadOnly, 4);
        assert_eq!(fill_of(&cache, pages[0]), 0);
        assert_eq!(fill_of(&cache, pages[1]), 1);
    }

    #[test]
    fn a_leaked_page_handle_refuses_the_commit_before_any_write() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 3, 4);
        let cache = open(&fs, Access::ReadWrite, 4);
        cache.write(pages[0]).unwrap().fill(8);
        let mut leaked = cache.write(pages[2]).unwrap();
        leaked.fill(8);
        std::mem::forget(leaked);
        assert_refused_commit_wrote_nothing(
            &fs,
            cache,
            |_| {},
            StorageError::PageBorrowed { page: pages[2] },
        );
        let cache = open(&fs, Access::ReadOnly, 4);
        for (fill, &page) in pages.iter().enumerate() {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
    }

    #[test]
    fn the_largest_size_is_refused_by_the_memory_budget_without_aborting() {
        let fs = SimFileSystem::new();
        drop(create(&fs, 1));
        let memory = SimMemory::new();
        memory.set_budget(1 << 20);
        let file = PageFile::open(&fs, Path::new(DB), Access::ReadOnly).unwrap();
        let fits_the_address_space = (u32::MAX as usize)
            .checked_mul(file.page_size().bytes())
            .is_some();
        let refused = PageCache::new(file, &memory, CacheSize::Pages(u32::MAX as usize));
        if fits_the_address_space {
            assert!(matches!(
                refused,
                Err(StorageError::Io(error)) if error.kind() == ErrorKind::OutOfMemory
            ));
        } else {
            assert!(matches!(
                refused,
                Err(StorageError::InvalidCacheSize { .. })
            ));
        }
    }

    #[test]
    fn a_page_being_written_excludes_every_other_handle() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 2, 4);
        let cache = open(&fs, Access::ReadWrite, 4);
        let writer = cache.write(pages[0]).unwrap();
        for result in [cache.read(pages[0]).err(), cache.write(pages[0]).err()] {
            assert!(
                matches!(result, Some(StorageError::PageBorrowed { page }) if page == pages[0])
            );
        }
        assert!(matches!(
            cache.free(pages[0]),
            Err(StorageError::PageBorrowed { .. })
        ));
        drop(writer);
        let readers = (cache.read(pages[0]).unwrap(), cache.read(pages[0]).unwrap());
        assert!(matches!(
            cache.write(pages[0]),
            Err(StorageError::PageBorrowed { .. })
        ));
        drop(readers);
        cache.free(pages[0]).unwrap();
        assert!(matches!(
            cache.read(pages[0]),
            Err(StorageError::PageNotInUse { .. })
        ));
    }

    #[test]
    fn a_write_through_a_handle_clears_the_contents_checked_bit_and_the_owners_write_keeps_it() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 1, 4);
        let cache = open(&fs, Access::ReadWrite, 4);
        cache.read(pages[0]).unwrap().set_contents_checked();
        assert!(cache.read(pages[0]).unwrap().contents_checked());
        assert!(
            cache
                .write_keeping_check(pages[0])
                .unwrap()
                .contents_checked()
        );
        assert!(!cache.write(pages[0]).unwrap().contents_checked());
        assert!(!cache.read(pages[0]).unwrap().contents_checked());
    }

    #[test]
    fn freeing_a_changed_page_drops_its_change() {
        let fs = SimFileSystem::new();
        let mut cache = create(&fs, 2);
        let page = allocate_filled(&cache, 1);
        assert_eq!(cache.stats().dirty_pages, 1);
        cache.free(page).unwrap();
        assert_eq!(cache.stats().dirty_pages, 0);
        assert_eq!(cache.stats().cached_pages, 0);
        cache.commit(|_| {}).unwrap();
        assert_eq!(cache.stats().pages_written, 0);
    }

    #[test]
    fn a_damaged_page_fails_its_checksum_by_name_and_is_not_cached() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 2, 4);
        let cache = open(&fs, Access::ReadWrite, 4);
        let raw = fs.open(Path::new(DB), OpenMode::ReadWrite).unwrap();
        raw.write_all_at(&[0xEE], pages[1] * 4096 + 1000).unwrap();
        drop(raw);
        let error = cache.read(pages[1]).unwrap_err();
        assert!(matches!(
            error,
            StorageError::Format(FormatError::ChecksumMismatch { page }) if page == pages[1]
        ));
        assert!(error.to_string().contains(&format!("page {}", pages[1])));
        assert_eq!(cache.stats().cached_pages, 0);
        assert_eq!(fill_of(&cache, pages[0]), 0);
        assert!(cache.read(pages[1]).is_err());
    }

    #[test]
    fn an_injected_read_fault_is_an_error_and_the_next_read_succeeds() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 1, 4);
        let cache = open(&fs, Access::ReadOnly, 4);
        fs.fail_operation(fs.operation_count());
        let error = cache.read(pages[0]).unwrap_err();
        assert!(
            matches!(error, StorageError::Io(error) if error.kind() == ErrorKind::InjectedFault)
        );
        assert_eq!(cache.stats().cached_pages, 0);
        assert_eq!(fill_of(&cache, pages[0]), 0);
    }

    #[test]
    fn after_a_failed_commit_every_read_and_change_is_refused_until_a_reopen() {
        let mut failed = 0;
        for offset in 0..12 {
            let fs = SimFileSystem::new();
            let pages = committed_pages(&fs, 2, 4);
            let mut cache = open(&fs, Access::ReadWrite, 4);
            cache.write(pages[0]).unwrap().fill(7);
            cache.write(pages[1]).unwrap().fill(8);
            assert_eq!(fill_of(&cache, pages[0]), 7);
            fs.fail_operation(fs.operation_count() + offset);
            if cache.commit(|_| {}).is_ok() {
                continue;
            }
            failed += 1;
            assert_eq!(cache.stats().dirty_pages, 0, "offset {offset}");
            assert_eq!(cache.stats().cached_pages, 0, "offset {offset}");
            for &page in &pages {
                assert!(matches!(cache.read(page), Err(StorageError::NeedsReopen)));
            }
            assert!(matches!(cache.rollback(), Err(StorageError::NeedsReopen)));
            assert!(matches!(
                cache.write(pages[0]),
                Err(StorageError::NeedsReopen)
            ));
            assert_eq!(cache.stats().dirty_pages, 0);
        }
        assert!(failed >= 3, "{failed}");
    }

    #[test]
    fn one_frame_serves_one_page_at_a_time() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 3, 1);
        let mut cache = open(&fs, Access::ReadWrite, 1);
        for (fill, &page) in pages.iter().enumerate() {
            assert_eq!(fill_of(&cache, page), fill as u8);
        }
        cache.write(pages[2]).unwrap().fill(5);
        assert!(matches!(
            cache.read(pages[0]),
            Err(StorageError::CacheFull { frames: 1, .. })
        ));
        cache.commit(|_| {}).unwrap();
        assert_eq!(fill_of(&cache, pages[0]), 0);
        assert_eq!(fill_of(&cache, pages[2]), 5);
    }

    #[test]
    fn sizes_outside_the_allowed_range_are_refused() {
        let fs = SimFileSystem::new();
        drop(create(&fs, 1));
        for size in [CacheSize::Pages(0), CacheSize::Bytes(4095)] {
            let file = PageFile::open(&fs, Path::new(DB), Access::ReadOnly).unwrap();
            assert!(matches!(
                PageCache::new(file, &SimMemory::new(), size),
                Err(StorageError::InvalidCacheSize { pages: 0 })
            ));
        }
        let file = PageFile::open(&fs, Path::new(DB), Access::ReadOnly).unwrap();
        let cache = PageCache::new(file, &SimMemory::new(), CacheSize::Bytes(10_000)).unwrap();
        assert_eq!(cache.stats().frames, 2);
    }

    #[test]
    fn memory_that_can_not_be_had_is_an_error() {
        let fs = SimFileSystem::new();
        drop(create(&fs, 1));
        let memory = SimMemory::new();
        memory.set_budget(4096);
        let file = PageFile::open(&fs, Path::new(DB), Access::ReadOnly).unwrap();
        assert!(matches!(
            PageCache::new(file, &memory, CacheSize::Pages(2)),
            Err(StorageError::Io(error)) if error.kind() == ErrorKind::OutOfMemory
        ));
    }

    #[test]
    fn a_read_only_cache_refuses_changes_and_bad_headers_are_refused() {
        let fs = SimFileSystem::new();
        let pages = committed_pages(&fs, 1, 2);
        let cache = open(&fs, Access::ReadOnly, 2);
        assert!(matches!(cache.write(pages[0]), Err(StorageError::ReadOnly)));
        assert!(matches!(
            cache.allocate(leaf()),
            Err(StorageError::ReadOnly)
        ));
        let mut cache = cache;
        assert!(matches!(cache.rollback(), Err(StorageError::ReadOnly)));
        assert!(matches!(cache.commit(|_| {}), Err(StorageError::ReadOnly)));
        drop(cache);
        let cache = open(&fs, Access::ReadWrite, 2);
        let flagged = PageHeader { flags: 1, ..leaf() };
        assert!(matches!(
            cache.allocate(flagged),
            Err(StorageError::Format(FormatError::InvalidField {
                field: "flags"
            }))
        ));
        let mut page = cache.write(pages[0]).unwrap();
        assert!(page.set_header(flagged).is_err());
        page.set_header(PageHeader { lsn: 9, ..leaf() }).unwrap();
        assert_eq!(page.header().lsn, 9);
    }

    #[test]
    fn the_cache_moves_between_threads_with_its_file() {
        fn assert_send<T: Send>() {}
        assert_send::<PageCache<SimFile>>();
    }

    #[test]
    fn large_pages_fill_whole_frames() {
        let fs = SimFileSystem::new();
        let options = CreateOptions {
            page_size: PageSize::from_log2(16).unwrap(),
            file_id: FileId(*b"page-cache-tests"),
        };
        let file = PageFile::create(&fs, Path::new(DB), options).unwrap();
        let mut cache = PageCache::new(file, &SimMemory::new(), CacheSize::Bytes(1 << 17)).unwrap();
        assert_eq!(cache.stats().frames, 2);
        let pages: Vec<u64> = (0..3)
            .map(|fill| {
                let page = allocate_filled(&cache, fill);
                cache.commit(|_| {}).unwrap();
                page
            })
            .collect();
        assert_eq!(cache.superblock().log_segment_pages, 2);
        assert!(pages.windows(2).all(|pair| pair[0] < pair[1]));
        for (fill, &page) in pages.iter().enumerate() {
            let bytes = cache.read(page).unwrap();
            assert_eq!(bytes.len(), 65536 - 16);
            assert!(bytes.iter().all(|&byte| byte == fill as u8));
        }
    }

    #[test]
    fn header_slots_and_pages_past_the_end_are_refused() {
        let fs = SimFileSystem::new();
        let cache = create(&fs, 2);
        for page in [0, 1, 2, u64::MAX] {
            assert!(matches!(
                cache.read(page),
                Err(StorageError::PageOutOfRange { .. })
            ));
            assert!(matches!(
                cache.write(page),
                Err(StorageError::PageOutOfRange { .. })
            ));
        }
        assert_eq!(cache.stats().misses, 0);
    }

    #[test]
    fn a_workload_larger_than_the_cache_matches_a_model() {
        let fs = SimFileSystem::new();
        let mut cache = create(&fs, 8);
        let mut model: BTreeMap<u64, u8> = BTreeMap::new();
        let mut committed = model.clone();
        let mut rng = TestRng::new(0xCAC4E);
        for step in 0..20_000 {
            let pages: Vec<u64> = model.keys().copied().collect();
            let pick = |rng: &mut TestRng| pages[rng.below(pages.len())];
            let outcome = match rng.below(10) {
                0..=3 if !pages.is_empty() => {
                    let page = pick(&mut rng);
                    cache.read(page).map(|bytes| {
                        assert!(
                            bytes.iter().all(|&byte| byte == model[&page]),
                            "step {step}"
                        );
                    })
                }
                4..=5 if !pages.is_empty() => {
                    let page = pick(&mut rng);
                    let fill = rng.next_u64() as u8;
                    cache.write(page).map(|mut bytes| {
                        bytes.fill(fill);
                        model.insert(page, fill);
                    })
                }
                6 if pages.len() > 4 => {
                    let page = pick(&mut rng);
                    cache.free(page).map(|()| {
                        model.remove(&page);
                    })
                }
                7 => {
                    let fill = rng.next_u64() as u8;
                    cache.allocate(leaf()).map(|mut bytes| {
                        bytes.fill(fill);
                        model.insert(bytes.page_id(), fill);
                    })
                }
                8 => cache.commit(|_| {}).map(|()| committed = model.clone()),
                _ => cache.rollback().map(|()| model = committed.clone()),
            };
            match outcome {
                Ok(()) => {}
                Err(StorageError::CacheFull { dirty: 8, .. }) => {
                    cache.commit(|_| {}).unwrap();
                    committed = model.clone();
                }
                Err(error) => panic!("step {step}: {error}"),
            }
            assert!(cache.stats().dirty_pages <= 8);
        }
        cache.commit(|_| {}).unwrap();
        let stats = cache.stats();
        assert!(stats.evictions > 1000 && stats.hits > 1000, "{stats:?}");
        drop(cache);
        let cache = open(&fs, Access::ReadOnly, 3);
        for (&page, &fill) in &model {
            assert_eq!(fill_of(&cache, page), fill);
        }
    }

    fn first_commit(fs: &SimFileSystem) -> Vec<u64> {
        let mut cache = create(fs, 16);
        let pages: Vec<u64> = (0..12).map(|_| allocate_filled(&cache, 1)).collect();
        cache
            .commit(|superblock| superblock.catalog_root = pages[0])
            .unwrap();
        pages
    }

    fn second_commit(fs: &SimFileSystem, pages: &[u64], fail_at: Option<u64>) -> u64 {
        let mut cache = open(fs, Access::ReadWrite, 16);
        for &page in &pages[6..] {
            cache.free(page).unwrap();
        }
        let added: Vec<u64> = (0..8).map(|_| allocate_filled(&cache, 2)).collect();
        let start = fs.operation_count();
        if let Some(offset) = fail_at {
            fs.fail_operation(start + offset);
        }
        let committed = cache.commit(|superblock| superblock.catalog_root = added[0]);
        assert_eq!(committed.is_ok(), fail_at.is_none());
        fs.operation_count() - start
    }

    fn reachable_state(fs: &SimFileSystem, pages: &[u64]) -> (bool, BTreeMap<u64, u8>) {
        let cache = open(fs, Access::ReadOnly, 4);
        let superblock = cache.superblock();
        let in_use: BTreeSet<u64> = if superblock.catalog_root == pages[0] {
            pages.iter().copied().collect()
        } else {
            let added = superblock.catalog_root;
            pages[..6].iter().copied().chain(added..added + 8).collect()
        };
        let fills = in_use
            .into_iter()
            .map(|page| (page, fill_of(&cache, page)))
            .collect();
        (superblock.catalog_root != pages[0], fills)
    }

    #[test]
    fn a_crash_at_any_operation_of_a_commit_leaves_the_last_committed_state_readable() {
        let operations = {
            let fs = SimFileSystem::new();
            let pages = first_commit(&fs);
            second_commit(&fs, &pages, None)
        };
        let mut outcomes = BTreeSet::new();
        for step in 0..operations {
            for seed in 0..4 {
                let fs = SimFileSystem::new();
                let pages = first_commit(&fs);
                second_commit(&fs, &pages, Some(step));
                fs.crash(CrashMode::Torn { seed });
                let (committed, fills) = reachable_state(&fs, &pages);
                let expected_new = |page: &u64| if pages.contains(page) { 1 } else { 2 };
                for (page, fill) in &fills {
                    assert_eq!(*fill, expected_new(page), "step {step}, page {page}");
                }
                outcomes.insert(committed);
            }
        }
        assert_eq!(outcomes, BTreeSet::from([false, true]));
    }
}
