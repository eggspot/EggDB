use crate::bytes::{read_u32, read_u64, write_u32, write_u64};
use crate::error::{FormatError, StorageError};
use crate::format::{
    Access, Features, FileId, HEADER_SLOT_SIZE, NO_PAGE, PAGE_COMPRESSED, PAGE_ENCRYPTED,
    PAGE_HEADER_SIZE, PAGE_VOLUME_MASK, PageChecksum, PageHeader, PageSize, PageType,
    RECYCLED_SEGMENTS, Superblock,
};
use crate::log::{
    self, COMMIT_PAYLOAD, CommitFields, DEFAULT_AUTO_CHECKPOINT_BYTES, Durability, LOG_BLOCK,
    LogGeometry, LogStats, LogWriter, RecycledSegments, SEQUENCE_RESERVATION, Segment, WriterStart,
};
use crate::page_set::PageSet;
#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::prelude::*;
use alloc::collections::{BTreeMap, BTreeSet};
use core::ops::Range;
#[cfg(feature = "std")]
use eggdb_platform::{FileSystem, OpenMode};
use eggdb_platform_core::{ErrorKind, File, FileLock};
#[cfg(feature = "std")]
use std::path::Path;

const FREE_LIST_LAYOUT: u8 = 1;
const FREE_LIST_NEXT_AT: usize = PAGE_HEADER_SIZE;
const FREE_LIST_COUNT_AT: usize = PAGE_HEADER_SIZE + 8;
const FREE_LIST_ENTRIES_AT: usize = PAGE_HEADER_SIZE + 16;
const NORMAL_UNWRITTEN_PAGES: usize = 1024;
const NORMAL_UNSYNCED_LOG_BYTES: u64 = 1 << 20;
const WRITE_AHEAD_BYTES: usize = 4 << 20;
const HOLE_BLOCK: usize = 4096;
pub(crate) const NO_STAMP: u64 = 0;

/// How [`PageFile::create`] sets up a new file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CreateOptions {
    /// The page size, fixed for the file's life.
    pub page_size: PageSize,
    /// The file's identity, which seeds every page checksum.
    pub file_id: FileId,
}

impl CreateOptions {
    /// The default page size and a fresh random identity.
    pub fn new() -> Self {
        Self {
            page_size: PageSize::DEFAULT,
            file_id: FileId::random(),
        }
    }
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// A database file seen as numbered, checksummed pages: the two header slots, page reads and
/// writes, growth, a free list and the write-ahead log (`docs/format.md`).
///
/// Changes become durable only at [`PageFile::commit`]. A commit appends a whole image of every
/// page it writes, and a commit record holding the new page count, free list and catalog root,
/// to the write-ahead log inside the file; with [`Durability::Full`] it then syncs the log, and
/// only after that writes the pages in place. Opening the file replays every committed record
/// since the last checkpoint, so a crash at any moment, even one that tears a page being
/// overwritten in place, leaves exactly the commits whose records were durable. A
/// [`PageFile::checkpoint`], run automatically by commits as [`PageFile::set_auto_checkpoint_bytes`]
/// says, makes the next open replay only the log written after it and lets the log reuse its
/// segments instead of growing the file.
///
/// A page freed since the last commit is not handed out again until a commit has made the
/// free durable, and writes to free pages and to the log's pages are refused.
///
/// Opening for writing takes an exclusive lock on the file and opening for reading a shared
/// one, so a second writer, in this process or another, is refused with
/// [`StorageError::Locked`]. Where the platform has no file locks (WASI), the file opens
/// unlocked. A failed write or sync stops the file accepting changes until it
/// is opened again (D59).
#[derive(Debug)]
pub struct PageFile<F: File> {
    file: F,
    access: Access,
    header: Superblock,
    superblock: Superblock,
    checksums: PageChecksum,
    page_count: u64,
    file_bytes: u64,
    available: BTreeSet<u64>,
    reused: Vec<u64>,
    freed: BTreeSet<u64>,
    free_list_pages: BTreeSet<u64>,
    cipher: Option<crate::page_cipher::PageCipher>,
    key: Option<crate::page_cipher::PageKey>,
    compress_pages: bool,
    staged: BTreeMap<u64, (PageHeader, Vec<u8>)>,
    log: Option<LogWriter>,
    log_pages: BTreeMap<u64, u64>,
    unwritten: BTreeMap<u64, (u64, usize)>,
    durability: Durability,
    auto_checkpoint_bytes: Option<u64>,
    log_stats: LogStats,
    scratch: Vec<u8>,
    page_count_before_commit: Option<u64>,
    damaged_header_slot: Option<usize>,
    older_slot_log_reaches: Option<core::ops::Range<u64>>,
    failed: bool,
    suspended: Option<u32>,
}

impl<F: File> PageFile<F> {
    /// Creates a new database file at `path`, refusing a path that already exists, and makes
    /// the file and its directory entry durable. The log is created by the first change.
    #[cfg(feature = "std")]
    pub fn create<S: FileSystem<File = F>>(
        fs: &S,
        path: &Path,
        options: CreateOptions,
    ) -> Result<Self, StorageError> {
        let file = fs.open(path, OpenMode::CreateNew)?;
        let created = Self::create_in(file, options)?;
        fs.sync_dir(parent_directory(path))?;
        Ok(created)
    }

    /// Makes `file`, a new empty file opened for writing, a database file, as
    /// [`PageFile::create`] does for a path, and makes it durable. A file that lives in memory
    /// is created this way.
    pub fn create_in(file: F, options: CreateOptions) -> Result<Self, StorageError> {
        lock(&file, FileLock::Exclusive)?;
        let page_size = options.page_size;
        let superblock = Superblock {
            page_size,
            generation: 0,
            features: Default::default(),
            file_id: options.file_id,
            page_count: page_size.first_data_page(),
            free_list_head: NO_PAGE,
            free_page_count: 0,
            catalog_root: NO_PAGE,
            checkpoint_lsn: 0,
            log_head_page: NO_PAGE,
            log_head_sequence: 0,
            clock_high_water: 0,
            log_segment_pages: log::default_segment_pages(page_size),
            recycled_segments: [NO_PAGE; RECYCLED_SEGMENTS],
            log_sequence_reserved: 0,
            page_key_check: [0; 16],
            wrapped_page_key: [0; crate::format::WRAPPED_PAGE_KEY_BYTES],
        };
        let file_bytes = superblock.page_count * page_size.bytes() as u64;
        file.set_size(file_bytes)?;
        file.write_all_at(&superblock.encode()?, 0)?;
        file.sync_all()?;
        Ok(Self::from_parts(
            file,
            Access::ReadWrite,
            superblock,
            file_bytes,
        ))
    }

    /// Opens the database file at `path` for `access`: chooses its current superblock, checks
    /// its features and length, replays the commits its log holds since the last checkpoint,
    /// and checks its free list.
    ///
    /// A log damaged where it had been made durable refuses the open with
    /// [`FormatError::CorruptLog`]; a log that ends in records a crash cut off opens at its
    /// last whole commit. Opening for writing writes the replayed pages in place, after
    /// syncing the log, so later commits start from them; opening for reading serves them
    /// from the log. Opening a file with a log for writing also copies the current superblock
    /// to the other header slot, under the next generation, unless that slot already holds a
    /// copy, so later damage to either slot opens the same state (`docs/format.md`, "Damage to
    /// the newest header slot").
    #[cfg(feature = "std")]
    pub fn open<S: FileSystem<File = F>>(
        fs: &S,
        path: &Path,
        access: Access,
    ) -> Result<Self, StorageError> {
        let mode = match access {
            Access::ReadOnly => OpenMode::Read,
            Access::ReadWrite => OpenMode::ReadWrite,
        };
        let file = fs.open(path, mode)?;
        Self::open_in(file, access)
    }

    /// Opens `file`, already opened for `access`, as [`PageFile::open`] does for a path.
    pub fn open_in(file: F, access: Access) -> Result<Self, StorageError> {
        let lock_kind = match access {
            Access::ReadOnly => FileLock::Shared,
            Access::ReadWrite => FileLock::Exclusive,
        };
        lock(&file, lock_kind)?;
        let mut slots = vec![0u8; 2 * HEADER_SLOT_SIZE];
        let read = read_up_to(&file, &mut slots)?;
        if read < HEADER_SLOT_SIZE {
            return Err(FormatError::NotADatabase.into());
        }
        let (slot0, slot1) = slots.split_at(HEADER_SLOT_SIZE);
        let choice = Superblock::choose(slot0, slot1)?;
        let superblock = choice.superblock;
        let older_slot_is_a_copy =
            access == Access::ReadOnly || older_slot_holds_a_copy(&superblock, slot0, slot1);
        superblock.features.check(access)?;
        let expected_bytes = superblock
            .page_count
            .checked_mul(superblock.page_size.bytes() as u64)
            .ok_or(FormatError::InvalidField {
                field: "page_count",
            })?;
        let actual_bytes = file.size()?;
        if actual_bytes < expected_bytes {
            return Err(StorageError::Truncated {
                expected_bytes,
                actual_bytes,
            });
        }
        let mut page_file = Self::from_parts(file, access, superblock, actual_bytes);
        page_file.damaged_header_slot = choice.damaged_slot;
        let resumed = if superblock.log_head_page != NO_PAGE {
            page_file.recover()?
        } else {
            None
        };
        page_file.superblock.features.check(access)?;
        page_file.load_free_list()?;
        if let Some(resumed) = resumed {
            page_file.resume_log(resumed, older_slot_is_a_copy)?;
        }
        Ok(page_file)
    }

    fn from_parts(file: F, access: Access, superblock: Superblock, file_bytes: u64) -> Self {
        Self {
            file,
            access,
            checksums: PageChecksum::new(superblock.file_id, superblock.page_size),
            page_count: superblock.page_count,
            file_bytes,
            header: superblock,
            superblock,
            available: BTreeSet::new(),
            reused: Vec::new(),
            freed: BTreeSet::new(),
            free_list_pages: BTreeSet::new(),
            staged: BTreeMap::new(),
            log: None,
            log_pages: BTreeMap::new(),
            unwritten: BTreeMap::new(),
            durability: Durability::Full,
            auto_checkpoint_bytes: Some(DEFAULT_AUTO_CHECKPOINT_BYTES),
            log_stats: LogStats::default(),
            scratch: Vec::new(),
            cipher: None,
            key: None,
            compress_pages: false,
            page_count_before_commit: None,
            damaged_header_slot: None,
            older_slot_log_reaches: None,
            failed: false,
            suspended: None,
        }
    }

    /// Whether the file's data pages are encrypted (D187).
    pub fn is_encrypted(&self) -> bool {
        self.superblock.features.incompatible & Features::ENCRYPTED_PAGES != 0
    }

    /// Whether the file's pages carry authentication tags and its page key is its own.
    pub fn has_sealed_pages(&self) -> bool {
        self.superblock.page_reserved_tail() != 0
    }

    /// How many bytes of a page its header and contents may take: all of them but the tag's.
    pub fn content_bytes(&self) -> usize {
        self.page_size().bytes() - self.superblock.page_reserved_tail()
    }

    /// Opens an encrypted file with its key, or makes a new, empty file encrypted with a page key
    /// of its own that `key` wraps. Refuses a wrong key with [`StorageError::WrongKey`], and a
    /// file that already holds data without encryption with [`StorageError::NotEncrypted`].
    pub fn use_page_key(&mut self, key: &[u8]) -> Result<(), StorageError> {
        self.use_key(crate::page_cipher::PageKey::new(key)?)
    }

    /// Opens or encrypts the file with `key`, as [`PageFile::use_page_key`] does.
    pub fn use_key(&mut self, key: crate::page_cipher::PageKey) -> Result<(), StorageError> {
        if !self.is_encrypted() {
            return self.encrypt_with(key);
        }
        let cipher = match self.has_sealed_pages() {
            true => key
                .unwrap(&self.superblock.wrapped_page_key, self.superblock.file_id)?
                .cipher()?,
            false => key.cipher()?,
        };
        if !cipher.matches(&self.superblock.page_key_check) {
            return Err(StorageError::WrongKey);
        }
        self.cipher = Some(cipher);
        self.key = Some(key);
        Ok(())
    }

    /// Whether `key` opens this encrypted file.
    pub fn opens_with(&self, key: &[u8]) -> bool {
        let opened = || {
            let key = crate::page_cipher::PageKey::new(key)?;
            let cipher = match self.has_sealed_pages() {
                true => key
                    .unwrap(&self.superblock.wrapped_page_key, self.superblock.file_id)?
                    .cipher()?,
                false => key.cipher()?,
            };
            Ok::<bool, StorageError>(cipher.matches(&self.superblock.page_key_check))
        };
        self.is_encrypted() && opened().unwrap_or(false)
    }

    fn encrypt_with(&mut self, key: crate::page_cipher::PageKey) -> Result<(), StorageError> {
        if self.superblock.catalog_root != NO_PAGE || self.has_uncommitted_changes() {
            return Err(StorageError::NotEncrypted);
        }
        let page_key = crate::page_cipher::PageKey::random()?;
        let cipher = page_key.cipher()?;
        let wrapped = key.wrap(&page_key, self.superblock.file_id)?;
        let key_check = cipher.key_check();
        self.write_key_fields(|superblock| {
            superblock.features.incompatible |= Features::ENCRYPTED_PAGES | Features::SEALED_PAGES;
            superblock.page_key_check = key_check;
            superblock.wrapped_page_key = wrapped;
        })?;
        self.cipher = Some(cipher);
        self.key = Some(key);
        Ok(())
    }

    /// Makes `key` the key the file opens with, without writing its pages again: only the wrapped
    /// page key in the header changes. Fails with [`StorageError::NotEncrypted`] on a file
    /// without encryption, and with [`StorageError::KeyNotWrapped`] on one an earlier release
    /// encrypted with the user's key itself, which has to be rewritten once.
    pub fn change_key(&mut self, key: crate::page_cipher::PageKey) -> Result<(), StorageError> {
        self.check_writable()?;
        if !self.is_encrypted() {
            return Err(StorageError::NotEncrypted);
        }
        if !self.has_sealed_pages() {
            return Err(StorageError::KeyNotWrapped);
        }
        let current = self.key.as_ref().ok_or(StorageError::NeedsKey)?;
        let file_id = self.superblock.file_id;
        let page_key = current.unwrap(&self.superblock.wrapped_page_key, file_id)?;
        let wrapped = key.wrap(&page_key, file_id)?;
        self.write_key_fields(|superblock| superblock.wrapped_page_key = wrapped)?;
        self.key = Some(key);
        Ok(())
    }

    /// Writes what `change` makes of the key's fields to both header slots, one after the other,
    /// so the file opens at every moment and the old key opens neither slot afterwards. The key
    /// is in the header before the first page encrypted with it is in the log.
    fn write_key_fields(&mut self, change: impl Fn(&mut Superblock)) -> Result<(), StorageError> {
        for _ in 0..2 {
            let mut next = self.header;
            next.generation = self.next_generation()?;
            change(&mut next);
            let written = self.write_header(next);
            self.fail_on_error(written)?;
        }
        change(&mut self.superblock);
        Ok(())
    }

    /// The key the file was opened with, for a copy that is encrypted with the same.
    pub fn page_key(&self) -> Option<&crate::page_cipher::PageKey> {
        self.key.as_ref()
    }

    /// The superblock as of the last commit: the header the file opened with, updated by every
    /// commit since. Its generation and log fields are those of the header in the file.
    pub fn superblock(&self) -> &Superblock {
        &self.superblock
    }

    /// The page size of the file.
    pub fn page_size(&self) -> PageSize {
        self.superblock.page_size
    }

    /// How many pages the file holds now, including pages allocated since the last commit.
    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    /// How many free pages [`PageFile::allocate`] can hand out before the file grows. Pages
    /// freed since the last commit are not counted until the next commit.
    pub fn available_pages(&self) -> u64 {
        self.available.len() as u64
    }

    /// The header slot that failed its checksum when the file was opened, if one did: torn by
    /// a crash during a header update, or damaged since.
    pub fn damaged_header_slot(&self) -> Option<usize> {
        self.damaged_header_slot
    }

    /// How commits wait for the disk; [`Durability::Full`] unless changed.
    pub fn durability(&self) -> Durability {
        self.durability
    }

    /// Sets how later commits wait for the disk. Leaving [`Durability::Normal`] first syncs
    /// the commits it left unsynced, as [`PageFile::sync`] does.
    pub fn set_durability(&mut self, durability: Durability) -> Result<(), StorageError> {
        if self.durability == Durability::Normal && durability != Durability::Normal {
            self.sync()?;
        }
        self.durability = durability;
        Ok(())
    }

    /// Makes every commit so far durable with one sync of the log, and then writes the pages
    /// of commits made under [`Durability::Normal`] in place. Commits made since the last sync
    /// share it: this is group commit for a single writer. Does nothing when everything is
    /// already durable or the file has no log yet.
    pub fn sync(&mut self) -> Result<(), StorageError> {
        self.check_writable()?;
        let synced = self.sync_log();
        self.fail_on_error(synced)
    }

    /// How much log a commit may leave since the last checkpoint before it checkpoints
    /// automatically, in bytes; `None` when only [`PageFile::checkpoint`] checkpoints.
    pub fn auto_checkpoint_bytes(&self) -> Option<u64> {
        self.auto_checkpoint_bytes
    }

    /// Sets how much log, in bytes, a commit may leave since the last checkpoint before it
    /// checkpoints automatically; `None` turns automatic checkpoints off. The default is 1 MiB.
    /// A commit also checkpoints once the log since the last checkpoint fills more segments
    /// than the header can recycle, so the log's segments are reused instead of the file
    /// growing; with `None` the log grows until [`PageFile::checkpoint`] is called.
    pub fn set_auto_checkpoint_bytes(&mut self, log_bytes: Option<u64>) {
        self.auto_checkpoint_bytes = log_bytes;
    }

    /// What the log has replayed and checkpointed since the file was opened.
    pub fn log_stats(&self) -> LogStats {
        let bytes_since_checkpoint = self.log.as_ref().map_or(0, |log| {
            log.lsn().saturating_sub(self.header.checkpoint_lsn)
        });
        LogStats {
            bytes_since_checkpoint,
            ..self.log_stats
        }
    }

    /// Writes a checkpoint, so that opening the file replays only the log written after it:
    /// makes the log durable, writes every committed page still only in the log to its place,
    /// syncs, and then writes the next header, which starts the log at the current position
    /// and keeps the log's earlier segments for reuse; segments a flush longer than the reused
    /// ones added at the end of the file are cut off the page count, and the file keeps their
    /// space for the next growth (`docs/format.md`, "Checkpoints"). A crash
    /// at any point leaves the file opening at its last durable commit. Under
    /// [`Durability::Off`] nothing is synced.
    ///
    /// Does nothing when no log was written since the last checkpoint. Changes since the last
    /// commit refuse it with [`StorageError::UncommittedChanges`]; commit or roll them back
    /// first. A failed write or sync stops the file accepting changes until it is opened again
    /// (D59).
    pub fn checkpoint(&mut self) -> Result<(), StorageError> {
        self.check_writable()?;
        if self.has_uncommitted_changes() {
            return Err(StorageError::UncommittedChanges);
        }
        let written = self.write_checkpoint();
        self.fail_on_error(written)
    }

    fn has_uncommitted_changes(&self) -> bool {
        !self.staged.is_empty()
            || !self.reused.is_empty()
            || !self.freed.is_empty()
            || self.page_count != self.superblock.page_count
    }

    fn wants_checkpoint(&self) -> bool {
        let (Some(limit), Some(log)) = (self.auto_checkpoint_bytes, self.log.as_ref()) else {
            return false;
        };
        let since = log.lsn().saturating_sub(self.header.checkpoint_lsn);
        let chain = self
            .log_pages
            .len()
            .saturating_sub(log.unused_recycled_segments());
        let a_flush_like_the_last_needs_a_new_segment = log.unused_recycled_segments() > 0
            && log.room_before_a_new_segment() < log.last_flush_bytes();
        since >= limit || chain > RECYCLED_SEGMENTS || a_flush_like_the_last_needs_a_new_segment
    }

    fn sync_unless_off(&self) -> Result<(), StorageError> {
        if self.durability != Durability::Off {
            self.file.sync_data()?;
        }
        Ok(())
    }

    fn write_checkpoint(&mut self) -> Result<(), StorageError> {
        let Some(log) = self.log.as_mut() else {
            return Ok(());
        };
        let lsn = log.lsn();
        if lsn == self.header.checkpoint_lsn
            && log.segment().first_page == self.header.log_head_page
        {
            return Ok(());
        }
        if self.durability != Durability::Off {
            log.sync_to(&self.file, lsn)?;
        }
        self.drain_unwritten()?;
        let plan = self.plan_checkpoint()?;
        let page_bytes = self.page_size().bytes() as u64;
        let wanted = plan.superblock.page_count * page_bytes;
        if self.file_bytes < wanted {
            self.file.set_size(wanted)?;
            self.file_bytes = wanted;
        }
        if let Some(entries) = &plan.free_entries {
            for &page in &plan.list_pages {
                self.copy_header_before_reusing(page)?;
            }
            self.write_free_list_in_place(&plan.list_pages, entries, lsn)?;
        }
        self.sync_unless_off()?;
        let previous_reservation = self.header.log_sequence_reserved;
        let cut_pages = plan.superblock.page_count..self.superblock.page_count;
        self.write_header(plan.superblock)?;
        if plan.free_entries.is_some() {
            let mut copy = plan.superblock;
            copy.generation = self.next_generation()?;
            self.write_header(copy)?;
        } else if plan.cuts_segments_off {
            self.older_slot_log_reaches = Some(cut_pages);
        }
        if let Some(log) = self.log.as_mut() {
            log.skip_sequences_to(previous_reservation.saturating_add(1));
        }
        self.superblock = self.header;
        self.page_count = plan.superblock.page_count;
        if let Some(entries) = plan.free_entries {
            self.available = entries;
            self.free_list_pages = plan.list_pages.into_iter().collect();
        }
        let segment_pages = u64::from(plan.superblock.log_segment_pages);
        let head = plan.superblock.log_head_page;
        self.log_pages = core::iter::once(head)
            .chain(plan.superblock.recycled_segments)
            .filter(|&first| first != NO_PAGE)
            .map(|first| (first, first + segment_pages))
            .collect();
        if let Some(log) = self.log.as_mut() {
            log.set_recycled(plan.superblock.recycled_segments);
        }
        self.log_stats.checkpoints += 1;
        Ok(())
    }

    fn plan_checkpoint(&self) -> Result<CheckpointPlan, StorageError> {
        let log = self.log.as_ref().ok_or(StorageError::NeedsReopen)?;
        let current = log.segment();
        let mut reusable: Vec<u64> = self
            .log_pages
            .keys()
            .copied()
            .filter(|&first| first != current.first_page)
            .collect();
        let mut extra = reusable.split_off(reusable.len().min(RECYCLED_SEGMENTS));
        let mut recycled: RecycledSegments = [NO_PAGE; RECYCLED_SEGMENTS];
        recycled[..reusable.len()].copy_from_slice(&reusable);
        let mut next = self.superblock;
        next.generation = self.next_generation()?;
        next.checkpoint_lsn = log.lsn();
        next.log_head_page = current.first_page;
        next.log_head_sequence = current.sequence;
        next.recycled_segments = recycled;
        next.log_sequence_reserved = self
            .header
            .log_sequence_reserved
            .max(log.highest_sequence())
            .saturating_add(SEQUENCE_RESERVATION);
        let segment_pages = u64::from(next.log_segment_pages);
        let mut page_count = next.page_count;
        if let Some(end) = page_count_without_segments_at_the_end(&extra, segment_pages, page_count)
        {
            page_count = end;
            extra.clear();
        }
        let (free_entries, list_pages) = if extra.is_empty() {
            (None, Vec::new())
        } else {
            let freed = extra.iter().flat_map(|&first| first..first + segment_pages);
            let (entries, list_pages) = self.plan_free_list(freed, &mut page_count)?;
            next.free_list_head = list_pages.first().copied().unwrap_or(NO_PAGE);
            next.free_page_count = (entries.len() + list_pages.len()) as u64;
            (Some(entries), list_pages)
        };
        next.page_count = page_count;
        next.check()?;
        match &free_entries {
            Some(entries) => check_not_listed(&next, entries, |pages| {
                list_pages.iter().any(|page| pages.contains(page))
            })?,
            None => check_not_listed(&next, &self.available, |pages| {
                self.free_list_pages.range(pages.clone()).next().is_some()
            })?,
        }
        Ok(CheckpointPlan {
            cuts_segments_off: next.page_count < self.superblock.page_count,
            superblock: next,
            free_entries,
            list_pages,
        })
    }

    fn next_generation(&self) -> Result<u64, FormatError> {
        self.header
            .generation
            .checked_add(1)
            .ok_or(FormatError::InvalidField {
                field: "generation",
            })
    }

    fn write_header(&mut self, next: Superblock) -> Result<(), StorageError> {
        let slot = next.encode()?;
        self.file
            .write_all_at(&slot, (next.slot() * HEADER_SLOT_SIZE) as u64)?;
        self.sync_unless_off()?;
        self.header = next;
        self.older_slot_log_reaches = None;
        self.adopt_header_fields();
        Ok(())
    }

    fn copy_header_before_reusing(&mut self, page_id: u64) -> Result<(), StorageError> {
        let reused = self
            .older_slot_log_reaches
            .as_ref()
            .is_some_and(|cut_pages| cut_pages.contains(&page_id));
        if !reused {
            return Ok(());
        }
        let copy = Superblock {
            generation: self.next_generation()?,
            ..self.header
        };
        self.write_header(copy)
    }

    fn adopt_header_fields(&mut self) {
        let header = &self.header;
        self.superblock.generation = header.generation;
        self.superblock.checkpoint_lsn = header.checkpoint_lsn;
        self.superblock.log_head_page = header.log_head_page;
        self.superblock.log_head_sequence = header.log_head_sequence;
        self.superblock.recycled_segments = header.recycled_segments;
        self.superblock.log_sequence_reserved = header.log_sequence_reserved;
    }

    fn reserve_sequences(&mut self) -> Result<(), StorageError> {
        let Some(log) = self.log.as_ref() else {
            return Ok(());
        };
        let highest = log.highest_sequence();
        if highest <= self.header.log_sequence_reserved {
            return Ok(());
        }
        let mut next = self.header;
        next.generation = self.next_generation()?;
        next.log_sequence_reserved = highest.saturating_add(SEQUENCE_RESERVATION);
        self.write_header(next)
    }

    fn sync_log(&mut self) -> Result<(), StorageError> {
        if let Some(log) = self.log.as_mut() {
            let lsn = log.lsn();
            log.sync_to(&self.file, lsn)?;
        }
        self.drain_unwritten()
    }

    /// Stores leaf pages written from now on compressed when that frees at least one block of
    /// 4 KiB, and gives the freed blocks back to the file system (D1334). An encrypted file
    /// keeps its pages whole, so their lengths say nothing about their contents.
    pub fn set_page_compression(&mut self, compress: bool) {
        self.compress_pages = compress && self.cipher.is_none();
    }

    /// Whether leaf pages are stored compressed (see [`PageFile::set_page_compression`]).
    pub fn compresses_pages(&self) -> bool {
        self.compress_pages
    }

    /// Reads data page `page_id` into `page`, which must be one page long, and checks it.
    ///
    /// A page changed through [`PageFile::write_page`] since the last commit reads as changed,
    /// and a committed page whose image is still only in the log is read from there.
    pub fn read_page(&self, page_id: u64, page: &mut [u8]) -> Result<PageHeader, StorageError> {
        self.check_not_suspended()?;
        self.check_data_page(page_id)?;
        self.check_length(page)?;
        if let Some((_, staged)) = self.staged.get(&page_id) {
            page.copy_from_slice(staged);
        } else if let Some(&(offset, length)) = self.unwritten.get(&page_id) {
            let length = length.min(page.len());
            page[length..].fill(0);
            self.file.read_exact_at(&mut page[..length], offset)?;
        } else {
            self.file.read_exact_at(page, self.offset(page_id))?;
        }
        let mut header = self.checksums.verify(page, page_id)?;
        if header.flags & PAGE_COMPRESSED != 0 {
            expand_page(page, page_id)?;
            header.flags &= !PAGE_COMPRESSED;
        }
        let tail = self.superblock.page_reserved_tail();
        if header.flags & PAGE_ENCRYPTED == 0 {
            if tail != 0 && header.page_type != PageType::FreeList {
                return Err(StorageError::PageNotAuthentic { page: page_id });
            }
            return Ok(header);
        }
        let cipher = self.cipher.as_ref().ok_or(StorageError::NeedsKey)?;
        let (contents, tag) = page.split_at_mut(page.len() - tail);
        let contents = &mut contents[PAGE_HEADER_SIZE..];
        if tail != 0 && !cipher.is_authentic(page_id, &header, contents, tag) {
            return Err(StorageError::PageNotAuthentic { page: page_id });
        }
        cipher.apply(contents, page_id, header.lsn);
        tag.fill(0);
        page[6..8].fill(0);
        Ok(PageHeader { flags: 0, ..header })
    }

    /// Writes `header` and the checksum into `page`, which must be one page long, and keeps a
    /// copy of it as data page `page_id` until the next commit logs it and writes it in place,
    /// or a rollback drops it. The page must be in use: allocated, or part of the committed
    /// state and not freed. A write to a free page, to a page freed since the last commit, to
    /// a page of the free list or to a page of the log is refused with
    /// [`StorageError::PageNotInUse`].
    pub fn write_page(
        &mut self,
        page_id: u64,
        page: &mut [u8],
        header: &PageHeader,
    ) -> Result<(), StorageError> {
        self.ensure_log()?;
        self.check_page_writable(page_id)?;
        self.checksums.write(page, page_id, header)?;
        self.staged.insert(page_id, (*header, page.to_vec()));
        Ok(())
    }

    /// Hands out a page to write: a free page of the committed state, or a new page at the end
    /// of the file.
    pub fn allocate(&mut self) -> Result<u64, StorageError> {
        self.ensure_log()?;
        if let Some(page) = self.available.pop_first() {
            self.reused.push(page);
            return Ok(page);
        }
        let copied = self.copy_header_before_reusing(self.page_count);
        self.fail_on_error(copied)?;
        grow(&mut self.page_count)
    }

    /// Gives back a page that is no longer used. It becomes free at the next commit, and is
    /// handed out again only after it.
    pub fn free(&mut self, page_id: u64) -> Result<(), StorageError> {
        self.ensure_log()?;
        self.check_data_page(page_id)?;
        if self.is_log_page(page_id) {
            return Err(StorageError::PageNotInUse { page: page_id });
        }
        if self.available.contains(&page_id)
            || self.freed.contains(&page_id)
            || self.free_list_pages.contains(&page_id)
        {
            return Err(StorageError::DoubleFree { page: page_id });
        }
        self.freed.insert(page_id);
        self.staged.remove(&page_id);
        Ok(())
    }

    /// Drops every change since the last commit: pages written through
    /// [`PageFile::write_page`] are forgotten, and the free pages and the page count are the
    /// committed state's again, so the pages allocated since can be handed out again.
    pub fn rollback(&mut self) -> Result<(), StorageError> {
        self.check_writable()?;
        self.abort_commit();
        self.staged.clear();
        self.available.extend(self.reused.drain(..));
        self.freed.clear();
        self.page_count = self.superblock.page_count;
        Ok(())
    }

    /// Makes every change since the last commit durable: logs an image of each page written
    /// since then and of the new free list, then a commit record with the superblock fields
    /// `update` sets, and, under [`Durability::Full`], syncs the log before writing the pages
    /// in place.
    ///
    /// `update` sets the fields the page file doesn't own: the catalog root, the clock's high
    /// water mark and the feature flags. Whatever it does to the others (page size, identity,
    /// generation, page count, free list and the log's fields) is undone.
    ///
    /// The free list is written to pages that are free in the committed state, or to new pages
    /// at the end, never over the pages of the committed list, and only when it changed. A
    /// commit that can't be made, such as one whose catalog root would be a free page, which
    /// the file could not be opened with again, is refused with [`FormatError::InvalidField`]
    /// before anything is written, and leaves the changes since the last commit in place.
    ///
    /// After it, the commit checkpoints when [`PageFile::set_auto_checkpoint_bytes`] says so. A
    /// checkpoint that fails there leaves the commit made: it still returns `Ok`, and the file
    /// refuses every later change with [`StorageError::NeedsReopen`].
    pub fn commit(&mut self, update: impl FnOnce(&mut Superblock)) -> Result<(), StorageError> {
        let prepared = self.prepare_commit(NO_STAMP, self.staged.len(), update)?;
        let mut staged = core::mem::take(&mut self.staged);
        for (&page_id, (header, page)) in staged.iter_mut() {
            if let Err(error) = self.log_page(page_id, page, header) {
                self.abort_commit();
                self.staged = staged;
                return Err(error);
            }
        }
        let finished = self.finish_commit(prepared);
        if finished.is_err() && !self.failed {
            self.staged = staged;
        }
        finished
    }

    pub(crate) fn prepare_commit(
        &mut self,
        stamp: u64,
        images: usize,
        update: impl FnOnce(&mut Superblock),
    ) -> Result<PreparedCommit, StorageError> {
        self.ensure_log()?;
        self.check_writable()?;
        let list_changed = !self.reused.is_empty()
            || !self.freed.is_empty()
            || self.page_count != self.superblock.page_count;
        let mut page_count = self.page_count;
        let (entries, list_pages) = if list_changed {
            self.next_free_list(&mut page_count)?
        } else {
            (None, Vec::new())
        };
        let mut next = self.superblock;
        update(&mut next);
        let committed = &self.superblock;
        next.page_size = committed.page_size;
        next.file_id = committed.file_id;
        next.generation = committed.generation;
        next.checkpoint_lsn = committed.checkpoint_lsn;
        next.log_head_page = committed.log_head_page;
        next.log_head_sequence = committed.log_head_sequence;
        next.log_segment_pages = committed.log_segment_pages;
        next.recycled_segments = committed.recycled_segments;
        next.log_sequence_reserved = committed.log_sequence_reserved;
        next.page_count = page_count;
        next.free_list_head = committed.free_list_head;
        next.free_page_count = committed.free_page_count;
        if let Some(entries) = &entries {
            next.free_list_head = list_pages.first().copied().unwrap_or(NO_PAGE);
            next.free_page_count = (entries.len() + list_pages.len()) as u64;
        }
        next.check()?;
        for (field, page) in [
            ("catalog_root", next.catalog_root),
            ("free_list_head", next.free_list_head),
        ] {
            if page != NO_PAGE && self.is_log_page(page) {
                return Err(FormatError::InvalidField { field }.into());
            }
        }
        match &entries {
            Some(entries) => check_not_listed(&next, entries, |pages| {
                list_pages.iter().any(|page| pages.contains(page))
            })?,
            None => check_not_listed(&next, &self.available, |pages| {
                self.free_list_pages.range(pages.clone()).next().is_some()
            })?,
        }
        for &page in &list_pages {
            let copied = self.copy_header_before_reusing(page);
            self.fail_on_error(copied)?;
        }
        let log = self.log.as_mut().ok_or(StorageError::NeedsReopen)?;
        let before = self.page_count;
        self.page_count = page_count;
        log.expect_records((images + list_pages.len() + 1) as u64);
        if let Err(error) = log.begin(&mut self.page_count) {
            log.abort();
            self.page_count = before;
            return Err(error);
        }
        self.page_count_before_commit = Some(before);
        Ok(PreparedCommit {
            stamp,
            superblock: next,
            entries,
            list_pages,
        })
    }

    pub(crate) fn log_page(
        &mut self,
        page_id: u64,
        page: &mut [u8],
        header: &PageHeader,
    ) -> Result<u64, StorageError> {
        self.check_page_in_use(page_id)?;
        self.check_length(page)?;
        let compressed = (self.compress_pages
            && self.cipher.is_none()
            && header.page_type == PageType::BTreeLeaf)
            .then(|| compressed_form(page))
            .flatten();
        let logged_bytes = compressed.as_ref().map_or(page.len(), |stored| {
            PAGE_HEADER_SIZE + 4 + read_u32(stored, PAGE_HEADER_SIZE) as usize
        });
        let log = self.log.as_mut().ok_or(StorageError::NeedsReopen)?;
        if log.buffered_bytes() >= WRITE_AHEAD_BYTES {
            log.write_ahead(&self.file)?;
        }
        log.reserve(8 + logged_bytes, &mut self.page_count)?;
        let lsn = log.lsn();
        let header = PageHeader { lsn, ..*header };
        self.checksums.write(page, page_id, &header)?;
        if let Some(mut stored) = compressed {
            let flagged = PageHeader {
                flags: PAGE_COMPRESSED,
                ..header
            };
            self.checksums.write(&mut stored, page_id, &flagged)?;
            log.put_image(page_id, &stored[..logged_bytes]);
            return Ok(lsn);
        }
        match &self.cipher {
            None => log.put_image(page_id, page),
            Some(cipher) => {
                let tail = self.superblock.page_reserved_tail();
                let mut sealed = page.to_vec();
                let encrypted = PageHeader {
                    flags: PAGE_ENCRYPTED,
                    ..header
                };
                let (contents, tag) = sealed.split_at_mut(page.len() - tail);
                let contents = &mut contents[PAGE_HEADER_SIZE..];
                cipher.apply(contents, page_id, lsn);
                if tail != 0 {
                    tag.copy_from_slice(&cipher.tag(page_id, &encrypted, contents));
                }
                self.checksums.write(&mut sealed, page_id, &encrypted)?;
                log.put_image(page_id, &sealed);
            }
        }
        Ok(lsn)
    }

    pub(crate) fn abort_commit(&mut self) {
        if let Some(before) = self.page_count_before_commit.take() {
            self.page_count = before;
            if let Some(log) = self.log.as_mut() {
                log.abort();
            }
        }
    }

    pub(crate) fn finish_commit(&mut self, prepared: PreparedCommit) -> Result<(), StorageError> {
        if let Err(error) = self.seal_commit(&prepared) {
            self.abort_commit();
            return Err(error);
        }
        self.page_count_before_commit = None;
        let written = self.write_commit();
        self.fail_on_error(written)?;
        let PreparedCommit {
            mut superblock,
            entries,
            list_pages,
            ..
        } = prepared;
        superblock.page_count = self.page_count;
        self.superblock = superblock;
        self.adopt_header_fields();
        if let Some(entries) = entries {
            self.available = entries;
            self.free_list_pages = list_pages.into_iter().collect();
        }
        self.reused.clear();
        self.freed.clear();
        if let Some(log) = self.log.as_ref() {
            let segment_pages = u64::from(self.superblock.log_segment_pages);
            for segment in log.new_segments() {
                self.log_pages
                    .insert(segment.first_page, segment.first_page + segment_pages);
            }
        }
        if self.wants_checkpoint() {
            let checkpointed = self.write_checkpoint();
            self.failed |= checkpointed.is_err();
        }
        Ok(())
    }

    fn seal_commit(&mut self, prepared: &PreparedCommit) -> Result<(), StorageError> {
        if let Some(entries) = &prepared.entries {
            self.log_free_list(&prepared.list_pages, entries)?;
        }
        let log = self.log.as_mut().ok_or(StorageError::NeedsReopen)?;
        log.reserve(COMMIT_PAYLOAD, &mut self.page_count)?;
        let mut next = prepared.superblock;
        next.page_count = self.page_count;
        log.put_commit(&CommitFields::of(&next, prepared.stamp));
        log.seal(&mut self.page_count)
    }

    fn write_commit(&mut self) -> Result<(), StorageError> {
        self.reserve_sequences()?;
        let page_bytes = self.page_size().bytes() as u64;
        let wanted = self.page_count * page_bytes;
        let log = self.log.as_mut().ok_or(StorageError::NeedsReopen)?;
        if self.file_bytes < wanted {
            let grown_pages = (wanted - self.file_bytes) / page_bytes;
            let file_pages = self.file_bytes / page_bytes;
            let grown_segments = log
                .new_segments()
                .iter()
                .filter(|segment| segment.first_page >= file_pages)
                .count();
            let segment_pages =
                grown_segments as u64 * u64::from(self.superblock.log_segment_pages);
            let unlogged_pages = grown_pages.saturating_sub(segment_pages);
            self.file.set_size(wanted)?;
            self.file_bytes = wanted;
            if unlogged_pages > log.image_count() as u64 {
                self.file.sync_data()?;
            }
        }
        log.write(&self.file)?;
        for image in log.written_ahead() {
            self.unwritten
                .insert(image.page_id, (image.file_offset, image.length));
        }
        match self.durability {
            Durability::Full => {
                let lsn = log.lsn();
                log.sync_to(&self.file, lsn)?;
                self.drain_unwritten()?;
                self.write_logged_pages_in_place()
            }
            Durability::Off => {
                self.drain_unwritten()?;
                self.write_logged_pages_in_place()
            }
            Durability::Normal => {
                let waiting = self.unwritten.len() + log.images().len();
                if waiting > NORMAL_UNWRITTEN_PAGES
                    || log.unsynced_bytes() >= NORMAL_UNSYNCED_LOG_BYTES
                {
                    let lsn = log.lsn();
                    log.sync_to(&self.file, lsn)?;
                    for image in log.images() {
                        self.unwritten
                            .insert(image.page_id, (image.file_offset, image.length));
                    }
                    return self.drain_unwritten();
                }
                for image in log.images() {
                    self.unwritten
                        .insert(image.page_id, (image.file_offset, image.length));
                }
                Ok(())
            }
        }
    }

    fn write_logged_pages_in_place(&self) -> Result<(), StorageError> {
        let Some(log) = self.log.as_ref() else {
            return Ok(());
        };
        let page_bytes = self.page_size().bytes();
        let mut whole = Vec::new();
        for image in log.images() {
            let bytes = &log.buffer()[image.buffer_start..image.buffer_start + image.length];
            if image.length == page_bytes {
                self.write_in_place(image.page_id, bytes)?;
            } else {
                whole.clear();
                whole.extend_from_slice(bytes);
                whole.resize(page_bytes, 0);
                self.write_in_place(image.page_id, &whole)?;
            }
        }
        Ok(())
    }

    fn write_in_place(&self, page_id: u64, page: &[u8]) -> Result<(), StorageError> {
        let offset = self.offset(page_id);
        self.file.write_all_at(page, offset)?;
        if read_u16_le(page, 6) & PAGE_COMPRESSED != 0 {
            let used = PAGE_HEADER_SIZE + 4 + read_u32(page, PAGE_HEADER_SIZE) as usize;
            let kept = used.next_multiple_of(HOLE_BLOCK).min(page.len());
            if kept < page.len() {
                let _ = self
                    .file
                    .punch_hole(offset + kept as u64, (page.len() - kept) as u64);
            }
        }
        Ok(())
    }

    fn drain_unwritten(&mut self) -> Result<(), StorageError> {
        if self.unwritten.is_empty() {
            return Ok(());
        }
        let mut page = core::mem::take(&mut self.scratch);
        page.resize(self.page_size().bytes(), 0);
        for (&page_id, &(offset, length)) in &self.unwritten {
            let length = length.min(page.len());
            page[length..].fill(0);
            self.file.read_exact_at(&mut page[..length], offset)?;
            self.write_in_place(page_id, &page)?;
        }
        self.unwritten.clear();
        self.scratch = page;
        Ok(())
    }

    fn next_free_list(
        &self,
        page_count: &mut u64,
    ) -> Result<(Option<BTreeSet<u64>>, Vec<u64>), StorageError> {
        let (entries, list_pages) = self.plan_free_list(self.freed.iter().copied(), page_count)?;
        Ok((Some(entries), list_pages))
    }

    fn plan_free_list(
        &self,
        freed: impl IntoIterator<Item = u64>,
        page_count: &mut u64,
    ) -> Result<(BTreeSet<u64>, Vec<u64>), StorageError> {
        let capacity = self.free_list_capacity();
        let mut entries: BTreeSet<u64> = self.available.clone();
        entries.extend(freed);
        entries.extend(self.free_list_pages.iter().copied());
        let mut list_pages = Vec::new();
        let mut reusable = self.available.clone();
        while list_pages.len() * capacity < entries.len() {
            let page = match reusable.pop_first() {
                Some(page) => {
                    entries.remove(&page);
                    page
                }
                None => grow(page_count)?,
            };
            list_pages.push(page);
        }
        Ok((entries, list_pages))
    }

    fn log_free_list(
        &mut self,
        list_pages: &[u64],
        entries: &BTreeSet<u64>,
    ) -> Result<(), StorageError> {
        let capacity = self.free_list_capacity();
        let mut remaining = entries.iter().copied();
        let mut page = core::mem::take(&mut self.scratch);
        page.resize(self.page_size().bytes(), 0);
        let mut logged = Ok(());
        for (index, &page_id) in list_pages.iter().enumerate() {
            let next = list_pages.get(index + 1).copied().unwrap_or(NO_PAGE);
            fill_free_list_page(&mut page, next, remaining.by_ref().take(capacity));
            logged = self.log_list_page(page_id, &mut page, &free_list_header(0));
            if logged.is_err() {
                break;
            }
        }
        self.scratch = page;
        logged
    }

    fn write_free_list_in_place(
        &mut self,
        list_pages: &[u64],
        entries: &BTreeSet<u64>,
        lsn: u64,
    ) -> Result<(), StorageError> {
        let capacity = self.free_list_capacity();
        let mut remaining = entries.iter().copied();
        let mut page = core::mem::take(&mut self.scratch);
        page.resize(self.page_size().bytes(), 0);
        let mut written = Ok(());
        for (index, &page_id) in list_pages.iter().enumerate() {
            let next = list_pages.get(index + 1).copied().unwrap_or(NO_PAGE);
            fill_free_list_page(&mut page, next, remaining.by_ref().take(capacity));
            written = self
                .checksums
                .write(&mut page, page_id, &free_list_header(lsn))
                .map_err(StorageError::from)
                .and_then(|()| Ok(self.file.write_all_at(&page, self.offset(page_id))?));
            if written.is_err() {
                break;
            }
        }
        self.scratch = page;
        written
    }

    fn log_list_page(
        &mut self,
        page_id: u64,
        page: &mut [u8],
        header: &PageHeader,
    ) -> Result<(), StorageError> {
        let log = self.log.as_mut().ok_or(StorageError::NeedsReopen)?;
        log.reserve(8 + page.len(), &mut self.page_count)?;
        let header = PageHeader {
            lsn: log.lsn(),
            ..*header
        };
        self.checksums.write(page, page_id, &header)?;
        log.put_image(page_id, page);
        Ok(())
    }

    fn geometry(&self, segment_pages: u32) -> LogGeometry {
        LogGeometry::new(self.header.file_id, self.header.page_size, segment_pages)
    }

    fn ensure_log(&mut self) -> Result<(), StorageError> {
        self.check_writable()?;
        if self.log.is_some() {
            return Ok(());
        }
        let page_size = self.page_size();
        let segment_pages =
            if crate::format::segment_holds_a_page(page_size, self.header.log_segment_pages) {
                self.header.log_segment_pages
            } else {
                log::default_segment_pages(page_size)
            };
        let first_page = self.superblock.page_count;
        let page_count = first_page
            .checked_add(u64::from(segment_pages))
            .filter(|&count| count & PAGE_VOLUME_MASK == 0)
            .ok_or(StorageError::FileFull)?;
        let sequence_exhausted = FormatError::InvalidField {
            field: "log_sequence_reserved",
        };
        let sequence = self
            .header
            .log_head_sequence
            .max(self.header.log_sequence_reserved)
            .checked_add(1)
            .ok_or(sequence_exhausted)?;
        let next_sequence = sequence.checked_add(1).ok_or(sequence_exhausted)?;
        let capacity = u64::from(segment_pages) * page_size.bytes() as u64 - LOG_BLOCK as u64;
        self.header
            .checkpoint_lsn
            .checked_add(capacity)
            .ok_or(FormatError::InvalidField {
                field: "checkpoint_lsn",
            })?;
        let segment = Segment {
            first_page,
            sequence,
            start_lsn: self.header.checkpoint_lsn,
        };
        let mut next = self.superblock;
        next.generation = self.next_generation()?;
        next.page_count = page_count;
        next.log_head_page = first_page;
        next.log_head_sequence = segment.sequence;
        next.log_sequence_reserved = sequence.saturating_add(SEQUENCE_RESERVATION);
        next.checkpoint_lsn = segment.start_lsn;
        next.log_segment_pages = segment_pages;
        let slot = next.encode()?;
        let geometry = self.geometry(segment_pages);
        let mut block = vec![0u8; LOG_BLOCK];
        geometry.encode_segment_header(&segment, &mut block);
        let created = self.write_new_log(&next, &slot, &block);
        self.fail_on_error(created)?;
        self.header = next;
        self.superblock = next;
        self.page_count = page_count;
        self.log_pages.insert(first_page, page_count);
        for first in next.recycled_segments {
            if first != NO_PAGE {
                self.log_pages
                    .insert(first, first + u64::from(segment_pages));
            }
        }
        self.log = Some(LogWriter::new(
            geometry,
            WriterStart {
                segment,
                offset: LOG_BLOCK,
                needs_fresh_segment: false,
                durable_lsn: segment.start_lsn,
                recycled: next.recycled_segments,
                next_sequence,
            },
        ));
        Ok(())
    }

    fn write_new_log(
        &mut self,
        next: &Superblock,
        slot: &[u8],
        block: &[u8],
    ) -> Result<(), StorageError> {
        let page_bytes = self.page_size().bytes() as u64;
        let segment_start = next.log_head_page * page_bytes;
        if self.file_bytes > segment_start {
            self.file.set_size(segment_start)?;
        }
        self.file_bytes = next.page_count * page_bytes;
        self.file.set_size(self.file_bytes)?;
        self.file.write_all_at(block, segment_start)?;
        self.file.sync_data()?;
        self.file
            .write_all_at(slot, (next.slot() * HEADER_SLOT_SIZE) as u64)?;
        self.file.sync_data()?;
        Ok(())
    }

    fn recover(&mut self) -> Result<Option<ResumedLog>, StorageError> {
        let geometry = self.geometry(self.header.log_segment_pages);
        let scan = log::scan(&self.file, &geometry, &self.checksums, &self.header)?;
        let damaged_commit = || -> StorageError {
            match scan.commit_at {
                Some((segment, offset)) => log::corrupt(&segment, offset),
                None => FormatError::InvalidField {
                    field: "page_count",
                }
                .into(),
            }
        };
        let page_bytes = self.page_size().bytes() as u64;
        let mut state = self.header;
        if let Some(commit) = scan.commit {
            let proven_pages =
                (self.file_bytes / page_bytes).saturating_add(scan.images.len() as u64);
            if commit.page_count < self.header.page_count || commit.page_count > proven_pages {
                return Err(damaged_commit());
            }
            commit.apply(&mut state);
        }
        state.page_count = state.page_count.max(scan.linked_page_count);
        state.check().map_err(|_| damaged_commit())?;
        state.features.check(self.access)?;
        let segment_pages = u64::from(geometry.segment_pages());
        let recycled_firsts = self
            .header
            .recycled_segments
            .into_iter()
            .filter(|&first| first != NO_PAGE);
        for first in scan
            .segments
            .iter()
            .map(|segment| segment.first_page)
            .chain(recycled_firsts)
        {
            self.log_pages.insert(first, first + segment_pages);
        }
        self.log_stats.replayed_bytes = scan.end_lsn.saturating_sub(self.header.checkpoint_lsn);
        self.log_stats.replayed_commits = scan.commits;
        self.log_stats.replayed_pages = scan.images.len() as u64;
        for image in &scan.images {
            if image.page_id < state.page_size.first_data_page()
                || image.page_id >= state.page_count
                || self.is_log_page(image.page_id)
            {
                return Err(self.corrupt_log_at(image.file_offset));
            }
            self.unwritten
                .insert(image.page_id, (image.file_offset, image.length));
        }
        self.superblock = state;
        self.page_count = state.page_count;
        if self.access == Access::ReadOnly {
            return Ok(None);
        }
        let wanted = state
            .page_count
            .checked_mul(page_bytes)
            .ok_or_else(damaged_commit)?;
        let next_sequence =
            self.header
                .log_sequence_reserved
                .checked_add(1)
                .ok_or(FormatError::InvalidField {
                    field: "log_sequence_reserved",
                })?;
        let mut recycled = self.header.recycled_segments;
        for first in &mut recycled {
            if scan
                .segments
                .iter()
                .any(|segment| segment.first_page == *first)
            {
                *first = NO_PAGE;
            }
        }
        Ok(Some(ResumedLog {
            geometry,
            start: WriterStart {
                segment: scan.tail,
                offset: scan.resume_offset,
                needs_fresh_segment: scan.needs_fresh_segment,
                durable_lsn: scan.end_lsn,
                recycled,
                next_sequence,
            },
            file_bytes: wanted,
        }))
    }

    fn resume_log(
        &mut self,
        resumed: ResumedLog,
        older_slot_is_a_copy: bool,
    ) -> Result<(), StorageError> {
        if self.file_bytes != resumed.file_bytes {
            self.file.set_size(resumed.file_bytes)?;
            self.file_bytes = resumed.file_bytes;
        }
        if !older_slot_is_a_copy {
            self.copy_header_to_the_older_slot()?;
        }
        self.file.sync_data()?;
        self.drain_unwritten()?;
        self.log = Some(LogWriter::new(resumed.geometry, resumed.start));
        Ok(())
    }

    #[inline(never)]
    fn copy_header_to_the_older_slot(&mut self) -> Result<(), StorageError> {
        let Ok(generation) = self.next_generation() else {
            return Ok(());
        };
        let copy = Superblock {
            generation,
            ..self.header
        };
        self.file
            .write_all_at(&copy.encode()?, (copy.slot() * HEADER_SLOT_SIZE) as u64)?;
        self.header = copy;
        self.adopt_header_fields();
        Ok(())
    }

    fn corrupt_log_at(&self, file_offset: u64) -> StorageError {
        let page_bytes = self.page_size().bytes() as u64;
        let page = file_offset / page_bytes;
        let segment = self
            .log_pages
            .range(..=page)
            .next_back()
            .map_or(page, |(&first, _)| first);
        FormatError::CorruptLog {
            segment,
            offset: file_offset - segment * page_bytes,
        }
        .into()
    }

    fn load_free_list(&mut self) -> Result<(), StorageError> {
        let capacity = self.free_list_capacity();
        let total = self.superblock.free_page_count;
        let mut entries = BTreeSet::new();
        let mut list_pages = BTreeSet::new();
        let mut next = self.superblock.free_list_head;
        let mut page = vec![0u8; self.page_size().bytes()];
        let listed = |entries: &BTreeSet<u64>, list_pages: &BTreeSet<u64>| {
            (entries.len() + list_pages.len()) as u64
        };
        while next != NO_PAGE {
            if self.check_data_page(next).is_err()
                || entries.contains(&next)
                || !list_pages.insert(next)
                || self.is_in_use(next)
            {
                return Err(corrupt_free_list(next));
            }
            let header = self.read_page(next, &mut page)?;
            if header.page_type != PageType::FreeList || header.layout != FREE_LIST_LAYOUT {
                return Err(corrupt_free_list(next));
            }
            let count = read_u32(&page, FREE_LIST_COUNT_AT) as usize;
            if count > capacity || listed(&entries, &list_pages) + count as u64 > total {
                return Err(corrupt_free_list(next));
            }
            for index in 0..count {
                let entry = read_u64(&page, FREE_LIST_ENTRIES_AT + 8 * index);
                if self.check_data_page(entry).is_err()
                    || self.is_in_use(entry)
                    || list_pages.contains(&entry)
                    || !entries.insert(entry)
                {
                    return Err(corrupt_free_list(next));
                }
            }
            next = read_u64(&page, FREE_LIST_NEXT_AT);
        }
        if listed(&entries, &list_pages) != total {
            return Err(corrupt_free_list(self.superblock.free_list_head));
        }
        self.available = entries;
        self.free_list_pages = list_pages;
        Ok(())
    }

    fn is_in_use(&self, page_id: u64) -> bool {
        self.is_log_page(page_id)
            || pages_in_use_by(&self.superblock).any(|(_, pages)| pages.contains(&page_id))
    }

    fn is_log_page(&self, page_id: u64) -> bool {
        self.log_pages
            .range(..=page_id)
            .next_back()
            .is_some_and(|(_, &end)| page_id < end)
    }

    fn free_list_capacity(&self) -> usize {
        (self.content_bytes() - FREE_LIST_ENTRIES_AT) / 8
    }

    fn offset(&self, page_id: u64) -> u64 {
        page_id * self.page_size().bytes() as u64
    }

    pub(crate) fn check_page_writable(&self, page_id: u64) -> Result<(), StorageError> {
        self.check_writable()?;
        self.check_page_in_use(page_id)
    }

    pub(crate) fn check_page_in_use(&self, page_id: u64) -> Result<(), StorageError> {
        self.check_data_page(page_id)?;
        if self.available.contains(&page_id)
            || self.freed.contains(&page_id)
            || self.free_list_pages.contains(&page_id)
            || self.is_log_page(page_id)
        {
            return Err(StorageError::PageNotInUse { page: page_id });
        }
        Ok(())
    }

    fn check_data_page(&self, page_id: u64) -> Result<(), StorageError> {
        if page_id >= self.page_size().first_data_page() && page_id < self.page_count {
            Ok(())
        } else {
            Err(StorageError::PageOutOfRange {
                page: page_id,
                page_count: self.page_count,
            })
        }
    }

    fn check_length(&self, page: &[u8]) -> Result<(), StorageError> {
        if page.len() == self.page_size().bytes() {
            Ok(())
        } else {
            Err(FormatError::WrongLength {
                expected: self.page_size().bytes(),
                actual: page.len(),
            }
            .into())
        }
    }

    pub(crate) fn account_pages(&self, reachable: &PageSet) -> Result<PageUses, StorageError> {
        let reused: BTreeSet<u64> = self.reused.iter().copied().collect();
        let mut uses = PageUses::default();
        for page in self.page_size().first_data_page()..self.superblock.page_count {
            let found = [
                ("reachable from the tree", reachable.contains(page)),
                (
                    "a free page",
                    self.available.contains(&page) || reused.contains(&page),
                ),
                (
                    "a page of the free list",
                    self.free_list_pages.contains(&page),
                ),
                ("a page of the log", self.is_log_page(page)),
            ];
            let mut present = found.iter().filter(|(_, present)| *present);
            match (present.next(), present.next()) {
                (Some(&(first_use, _)), Some(&(second_use, _))) => {
                    return Err(FormatError::PageUsedTwice {
                        page,
                        first_use,
                        second_use,
                    }
                    .into());
                }
                (Some(_), None) => {}
                _ => uses.leaked += 1,
            }
            uses.free += u64::from(found[1].1 || found[2].1);
            uses.free_list += u64::from(found[2].1);
            uses.log += u64::from(found[3].1);
        }
        Ok(uses)
    }

    pub(crate) fn freed_committed_pages(&self) -> impl Iterator<Item = u64> + '_ {
        self.freed
            .iter()
            .copied()
            .filter(|&page| page < self.superblock.page_count && !self.reused.contains(&page))
    }

    /// Gives the file up while the program is suspended, as iOS does to an app in the
    /// background and Android in Doze (D1088): checkpoints, so the next open replays nothing,
    /// syncs, and releases the file's lock, so the operating system never finds the program
    /// holding a lock while suspended and another program, an app extension, may open the
    /// file meanwhile. Every read and change then fails with [`StorageError::Suspended`] until
    /// [`PageFile::resume`]. Changes since the last commit refuse it with
    /// [`StorageError::UncommittedChanges`]. Suspending twice does nothing.
    pub fn suspend(&mut self) -> Result<(), StorageError> {
        if self.suspended.is_some() {
            return Ok(());
        }
        if self.access == Access::ReadWrite && !self.failed {
            self.checkpoint()?;
            self.sync()?;
        }
        let fingerprint = self.fingerprint()?;
        self.file.unlock()?;
        self.suspended = Some(fingerprint);
        Ok(())
    }

    /// Takes the file back after [`PageFile::suspend`]: locks it again, failing with
    /// [`StorageError::Locked`] while another program holds it (call it again later), and
    /// compares the header slots, the file's size and the log where the next commit would go
    /// with what they were. When another program changed the file meanwhile, the file
    /// refuses everything with [`StorageError::NeedsReopen`], since what this one holds in
    /// memory is out of date. Does nothing when the file is not suspended.
    pub fn resume(&mut self) -> Result<(), StorageError> {
        let Some(before) = self.suspended else {
            return Ok(());
        };
        let kind = match self.access {
            Access::ReadOnly => FileLock::Shared,
            Access::ReadWrite => FileLock::Exclusive,
        };
        lock(&self.file, kind)?;
        self.suspended = None;
        let after = self.fingerprint();
        if after.as_ref().ok() != Some(&before) {
            self.failed = true;
            return Err(StorageError::NeedsReopen);
        }
        Ok(())
    }

    /// Every byte of the file as it is now: after [`PageFile::checkpoint`], an image another
    /// open can start from without replaying anything.
    pub fn image(&self) -> Result<Vec<u8>, StorageError> {
        self.check_not_suspended()?;
        let size = usize::try_from(self.file.size()?).map_err(|_| StorageError::FileFull)?;
        let mut bytes = vec![0u8; size];
        let read = read_up_to(&self.file, &mut bytes)?;
        bytes.truncate(read);
        Ok(bytes)
    }

    /// Whether [`PageFile::suspend`] gave the file up.
    pub fn is_suspended(&self) -> bool {
        self.suspended.is_some()
    }

    fn fingerprint(&self) -> Result<u32, StorageError> {
        let mut slots = vec![0u8; 2 * HEADER_SLOT_SIZE];
        let read = read_up_to(&self.file, &mut slots)?;
        let mut crc = crate::crc32c(&slots[..read]);
        crc = crate::crc32c_append(crc, &self.file.size()?.to_le_bytes());
        if let Some(log) = &self.log {
            let mut next = vec![0u8; LOG_BLOCK];
            let offset = log.next_write_offset();
            let mut filled = 0;
            while filled < next.len() {
                let got = self
                    .file
                    .read_at(&mut next[filled..], offset + filled as u64)?;
                if got == 0 {
                    break;
                }
                filled += got;
            }
            crc = crate::crc32c_append(crc, &next[..filled]);
        }
        Ok(crc)
    }

    pub(crate) fn check_not_suspended(&self) -> Result<(), StorageError> {
        match self.suspended {
            Some(_) => Err(StorageError::Suspended),
            None => Ok(()),
        }
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.failed
    }

    pub(crate) fn check_writable(&self) -> Result<(), StorageError> {
        self.check_not_suspended()?;
        if self.access == Access::ReadOnly {
            return Err(StorageError::ReadOnly);
        }
        if self.failed {
            return Err(StorageError::NeedsReopen);
        }
        Ok(())
    }

    fn fail_on_error<T>(&mut self, result: Result<T, StorageError>) -> Result<T, StorageError> {
        if result.is_err() {
            self.failed = true;
        }
        result
    }
}

#[inline(never)]
fn older_slot_holds_a_copy(newest: &Superblock, slot0: &[u8], slot1: &[u8]) -> bool {
    let older_slot = if newest.slot() == 0 { slot1 } else { slot0 };
    newest.is_copied_in(older_slot)
}

fn lock(file: &impl File, kind: FileLock) -> Result<(), StorageError> {
    match file.try_lock(kind) {
        Err(error) if cfg!(target_os = "wasi") && error.kind() == ErrorKind::Unsupported => Ok(()),
        locked => Ok(locked?),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PageUses {
    pub(crate) free: u64,
    pub(crate) free_list: u64,
    pub(crate) log: u64,
    pub(crate) leaked: u64,
}

#[derive(Debug)]
pub(crate) struct PreparedCommit {
    stamp: u64,
    superblock: Superblock,
    entries: Option<BTreeSet<u64>>,
    list_pages: Vec<u64>,
}

#[derive(Debug)]
struct ResumedLog {
    geometry: LogGeometry,
    start: WriterStart,
    file_bytes: u64,
}

fn page_count_without_segments_at_the_end(
    segments: &[u64],
    segment_pages: u64,
    page_count: u64,
) -> Option<u64> {
    let first = *segments.first()?;
    let contiguous_to_the_end = segments
        .iter()
        .enumerate()
        .all(|(index, &segment)| segment == first + index as u64 * segment_pages)
        && first + segments.len() as u64 * segment_pages == page_count;
    contiguous_to_the_end.then_some(first)
}

#[derive(Debug)]
struct CheckpointPlan {
    cuts_segments_off: bool,
    superblock: Superblock,
    free_entries: Option<BTreeSet<u64>>,
    list_pages: Vec<u64>,
}

fn free_list_header(lsn: u64) -> PageHeader {
    PageHeader {
        page_type: PageType::FreeList,
        layout: FREE_LIST_LAYOUT,
        flags: 0,
        lsn,
    }
}

fn fill_free_list_page(page: &mut [u8], next: u64, entries: impl Iterator<Item = u64>) {
    page.fill(0);
    write_u64(page, FREE_LIST_NEXT_AT, next);
    let mut count = 0;
    for entry in entries {
        write_u64(page, FREE_LIST_ENTRIES_AT + 8 * count, entry);
        count += 1;
    }
    write_u32(page, FREE_LIST_COUNT_AT, count as u32);
}

fn read_u16_le(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn compressed_form(page: &[u8]) -> Option<Vec<u8>> {
    let packed = crate::compression::lz4::compress(&page[PAGE_HEADER_SIZE..]);
    let used = PAGE_HEADER_SIZE + 4 + packed.len();
    if used.next_multiple_of(HOLE_BLOCK) >= page.len() {
        return None;
    }
    let mut stored = Vec::new();
    stored.try_reserve_exact(page.len()).ok()?;
    stored.resize(page.len(), 0);
    write_u32(&mut stored, PAGE_HEADER_SIZE, packed.len() as u32);
    stored[PAGE_HEADER_SIZE + 4..used].copy_from_slice(&packed);
    Some(stored)
}

fn expand_page(page: &mut [u8], page_id: u64) -> Result<(), StorageError> {
    let damaged = || StorageError::Format(FormatError::ChecksumMismatch { page: page_id });
    let length = read_u32(page, PAGE_HEADER_SIZE) as usize;
    let packed = page
        .get(PAGE_HEADER_SIZE + 4..PAGE_HEADER_SIZE + 4 + length)
        .ok_or_else(damaged)?;
    let body = crate::compression::lz4::decompress(packed, page.len() - PAGE_HEADER_SIZE)
        .map_err(|_| damaged())?;
    if body.len() != page.len() - PAGE_HEADER_SIZE {
        return Err(damaged());
    }
    page[PAGE_HEADER_SIZE..].copy_from_slice(&body);
    let flags = read_u16_le(page, 6) & !PAGE_COMPRESSED;
    page[6..8].copy_from_slice(&flags.to_le_bytes());
    Ok(())
}

fn grow(page_count: &mut u64) -> Result<u64, StorageError> {
    let page = *page_count;
    if (page + 1) & PAGE_VOLUME_MASK != 0 {
        return Err(StorageError::FileFull);
    }
    *page_count += 1;
    Ok(page)
}

fn pages_in_use_by(
    superblock: &Superblock,
) -> impl Iterator<Item = (&'static str, Range<u64>)> + '_ {
    let segment = |first: u64| first..first + u64::from(superblock.log_segment_pages);
    let catalog_root = superblock.catalog_root;
    let catalog =
        (catalog_root != NO_PAGE).then(|| ("catalog_root", catalog_root..catalog_root + 1));
    let log_head = (superblock.log_head_page != NO_PAGE)
        .then(|| ("log_head_page", segment(superblock.log_head_page)));
    let recycled = superblock
        .recycled_segments
        .iter()
        .filter(|&&first| first != NO_PAGE)
        .map(move |&first| ("recycled_segments", segment(first)));
    catalog.into_iter().chain(log_head).chain(recycled)
}

fn check_not_listed(
    superblock: &Superblock,
    entries: &BTreeSet<u64>,
    lists_a_page_of: impl Fn(&Range<u64>) -> bool,
) -> Result<(), FormatError> {
    for (field, pages) in pages_in_use_by(superblock) {
        let listed = entries.range(pages.clone()).next().is_some() || lists_a_page_of(&pages);
        if listed {
            return Err(FormatError::InvalidField { field });
        }
    }
    Ok(())
}

fn corrupt_free_list(page: u64) -> StorageError {
    StorageError::CorruptFreeList { page }
}

fn read_up_to(file: &impl File, buf: &mut [u8]) -> Result<usize, StorageError> {
    let mut filled = 0;
    while filled < buf.len() {
        let read = file.read_at(&mut buf[filled..], filled as u64)?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

#[cfg(feature = "std")]
pub(crate) fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::{CreateOptions, PageFile};
    use crate::error::{FormatError, StorageError};
    use crate::format::{
        Access, FileId, HEADER_SLOT_SIZE, NO_PAGE, PageChecksum, PageHeader, PageSize, PageType,
    };
    use crate::test_rng::TestRng;
    use eggdb_platform::{CrashMode, File, FileSystem, OpenMode, SimFile, SimFileSystem};
    use std::collections::BTreeSet;
    use std::path::Path;

    const DB: &str = "db";

    fn options() -> CreateOptions {
        CreateOptions {
            page_size: PageSize::DEFAULT,
            file_id: FileId(*b"page-file-tests!"),
        }
    }

    fn leaf(lsn: u64) -> PageHeader {
        PageHeader {
            page_type: PageType::BTreeLeaf,
            layout: 1,
            flags: 0,
            lsn,
        }
    }

    fn create(fs: &SimFileSystem) -> PageFile<SimFile> {
        PageFile::create(fs, Path::new(DB), options()).unwrap()
    }

    fn open(fs: &SimFileSystem, access: Access) -> Result<PageFile<SimFile>, StorageError> {
        PageFile::open(fs, Path::new(DB), access)
    }

    fn write_filled(file: &mut PageFile<SimFile>, page_id: u64, fill: u8) {
        let mut page = vec![fill; file.page_size().bytes()];
        file.write_page(page_id, &mut page, &leaf(page_id)).unwrap();
    }

    fn read_fill(file: &PageFile<SimFile>, page_id: u64) -> Result<u8, StorageError> {
        let mut page = vec![0; file.page_size().bytes()];
        let header = file.read_page(page_id, &mut page)?;
        assert_eq!(header.page_type, PageType::BTreeLeaf);
        Ok(page[100])
    }

    fn allocate_all(file: &mut PageFile<SimFile>) -> BTreeSet<u64> {
        (0..file.available_pages())
            .map(|_| file.allocate().unwrap())
            .collect()
    }

    #[test]
    fn an_update_of_the_free_list_fields_is_undone_when_the_list_is_unchanged() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let pages: Vec<u64> = (0..3).map(|_| file.allocate().unwrap()).collect();
        for &page in &pages {
            write_filled(&mut file, page, 1);
        }
        file.commit(|_| {}).unwrap();
        file.free(pages[2]).unwrap();
        file.commit(|_| {}).unwrap();
        let listed = *file.superblock();
        assert_ne!(listed.free_list_head, NO_PAGE);
        write_filled(&mut file, pages[0], 2);
        file.commit(|superblock| {
            superblock.free_list_head = NO_PAGE;
            superblock.free_page_count = 0;
        })
        .unwrap();
        assert_eq!(file.superblock().free_list_head, listed.free_list_head);
        assert_eq!(file.superblock().free_page_count, listed.free_page_count);
        drop(file);
        let file = open(&fs, Access::ReadWrite).unwrap();
        assert_eq!(file.available_pages(), listed.free_page_count - 1);
        assert_eq!(read_fill(&file, pages[0]).unwrap(), 2);
    }

    #[test]
    fn written_pages_survive_a_commit_and_a_reopen() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let pages: Vec<u64> = (0..3).map(|_| file.allocate().unwrap()).collect();
        assert_eq!(pages, [18, 19, 20]);
        for &page in &pages {
            write_filled(&mut file, page, page as u8);
        }
        file.commit(|superblock| superblock.catalog_root = 19)
            .unwrap();
        drop(file);
        let file = open(&fs, Access::ReadWrite).unwrap();
        assert_eq!(file.superblock().generation, 2);
        assert_eq!(file.superblock().log_head_page, 2);
        assert_eq!(file.superblock().page_count, 21);
        assert_eq!(file.superblock().catalog_root, 19);
        for &page in &pages {
            assert_eq!(read_fill(&file, page).unwrap(), page as u8);
        }
        assert_eq!(file.damaged_header_slot(), None);
    }

    #[test]
    fn one_writer_or_many_readers_hold_the_file() {
        let fs = SimFileSystem::new();
        let writer = create(&fs);
        assert!(matches!(
            open(&fs, Access::ReadWrite),
            Err(StorageError::Locked)
        ));
        assert!(matches!(
            open(&fs, Access::ReadOnly),
            Err(StorageError::Locked)
        ));
        drop(writer);
        let readers = [open(&fs, Access::ReadOnly), open(&fs, Access::ReadOnly)];
        assert!(readers.iter().all(Result::is_ok));
        assert!(matches!(
            open(&fs, Access::ReadWrite),
            Err(StorageError::Locked)
        ));
        drop(readers);
        open(&fs, Access::ReadWrite).unwrap();
    }

    #[test]
    fn creating_over_an_existing_file_is_refused() {
        let fs = SimFileSystem::new();
        drop(create(&fs));
        let error = PageFile::create(&fs, Path::new(DB), options()).unwrap_err();
        assert!(
            matches!(error, StorageError::Io(error) if error.kind() == eggdb_platform::ErrorKind::AlreadyExists)
        );
    }

    #[test]
    fn a_freed_page_is_handed_out_again_only_after_a_commit() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let (a, b) = (file.allocate().unwrap(), file.allocate().unwrap());
        write_filled(&mut file, a, 1);
        write_filled(&mut file, b, 2);
        file.commit(|_| {}).unwrap();
        file.free(a).unwrap();
        assert_ne!(file.allocate().unwrap(), a);
        file.commit(|_| {}).unwrap();
        assert_eq!(allocate_all(&mut file), BTreeSet::from([a]));
    }

    #[test]
    fn writing_a_free_or_freed_page_is_refused() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let (a, b) = (file.allocate().unwrap(), file.allocate().unwrap());
        write_filled(&mut file, a, 1);
        write_filled(&mut file, b, 1);
        file.commit(|_| {}).unwrap();
        file.free(a).unwrap();
        let mut page = vec![0; 4096];
        assert!(matches!(
            file.write_page(a, &mut page, &leaf(a)),
            Err(StorageError::PageNotInUse { page }) if page == a
        ));
        file.commit(|_| {}).unwrap();
        assert!(matches!(
            file.write_page(a, &mut page, &leaf(a)),
            Err(StorageError::PageNotInUse { .. })
        ));
        let list_page = *file.free_list_pages.first().unwrap();
        assert!(matches!(
            file.write_page(list_page, &mut page, &leaf(list_page)),
            Err(StorageError::PageNotInUse { .. })
        ));
        assert_eq!(file.allocate().unwrap(), a);
        write_filled(&mut file, a, 2);
    }

    #[test]
    fn freeing_twice_or_outside_the_data_pages_is_refused() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let page = file.allocate().unwrap();
        file.free(page).unwrap();
        assert!(matches!(file.free(page), Err(StorageError::DoubleFree { page: p }) if p == page));
        assert!(matches!(
            file.free(1),
            Err(StorageError::PageOutOfRange { page: 1, .. })
        ));
        assert!(matches!(
            file.free(99),
            Err(StorageError::PageOutOfRange { page: 99, .. })
        ));
        let mut buffer = vec![0; 4096];
        assert!(matches!(
            file.read_page(0, &mut buffer),
            Err(StorageError::PageOutOfRange { page: 0, .. })
        ));
    }

    #[test]
    fn a_free_list_spanning_many_pages_survives_a_reopen() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        file.set_auto_checkpoint_bytes(None);
        let pages: Vec<u64> = (0..1500).map(|_| file.allocate().unwrap()).collect();
        for &page in &pages {
            write_filled(&mut file, page, 7);
        }
        file.commit(|_| {}).unwrap();
        for &page in pages.iter().step_by(2) {
            file.free(page).unwrap();
        }
        file.commit(|_| {}).unwrap();
        let free_page_count = file.superblock().free_page_count;
        assert_eq!(free_page_count, 750 + file.free_list_pages.len() as u64);
        assert!(file.free_list_pages.len() > 1);
        drop(file);
        let mut file = open(&fs, Access::ReadWrite).unwrap();
        assert_eq!(file.superblock().free_page_count, free_page_count);
        let reused = allocate_all(&mut file);
        assert_eq!(reused.len(), 750);
        assert!(reused.iter().all(|page| page % 2 == 0));
        for page in pages.iter().skip(1).step_by(2) {
            assert_eq!(read_fill(&file, *page).unwrap(), 7);
        }
        file.commit(|_| {}).unwrap();
    }

    #[derive(Debug, PartialEq)]
    struct Committed {
        generation: u64,
        page_count: u64,
        free: BTreeSet<u64>,
    }

    fn committed(mut file: PageFile<SimFile>) -> Committed {
        let generation = file.superblock().generation;
        let page_count = file.superblock().page_count;
        let mut free = allocate_all(&mut file);
        free.extend(file.free_list_pages.iter().copied());
        Committed {
            generation,
            page_count,
            free,
        }
    }

    fn first_commit(fs: &SimFileSystem) -> (PageFile<SimFile>, Vec<u64>) {
        let mut file = create(fs);
        let pages: Vec<u64> = (0..1400).map(|_| file.allocate().unwrap()).collect();
        for &page in &pages {
            write_filled(&mut file, page, 1);
        }
        file.commit(|_| {}).unwrap();
        for &page in &pages[..600] {
            file.free(page).unwrap();
        }
        file.commit(|_| {}).unwrap();
        assert!(file.available_pages() > 500 && file.free_list_pages.len() > 1);
        (file, pages)
    }

    fn second_commit(fs: &SimFileSystem, fail_at: Option<u64>) -> (Vec<u64>, u64) {
        let (mut file, pages) = first_commit(fs);
        for &page in &pages[600..1200] {
            file.free(page).unwrap();
        }
        let start = fs.operation_count();
        if let Some(offset) = fail_at {
            fs.fail_operation(start + offset);
        }
        let mut write_and_commit = || {
            for _ in 0..3 {
                let page = file.allocate()?;
                let mut buffer = vec![2; 4096];
                file.write_page(page, &mut buffer, &leaf(page))?;
            }
            file.commit(|_| {})
        };
        let committed = write_and_commit();
        assert_eq!(committed.is_ok(), fail_at.is_none());
        (pages, fs.operation_count() - start)
    }

    #[test]
    fn a_crash_at_any_operation_of_a_commit_leaves_the_old_or_the_new_state() {
        let old = {
            let fs = SimFileSystem::new();
            drop(first_commit(&fs));
            committed(open(&fs, Access::ReadWrite).unwrap())
        };
        let (new, operations) = {
            let fs = SimFileSystem::new();
            let operations = second_commit(&fs, None).1;
            (committed(open(&fs, Access::ReadWrite).unwrap()), operations)
        };
        assert_ne!(old, new);
        let mut outcomes = BTreeSet::new();
        for step in 0..operations {
            for seed in 0..4 {
                let fs = SimFileSystem::new();
                let (pages, _) = second_commit(&fs, Some(step));
                fs.crash(CrashMode::Torn { seed });
                let file = open(&fs, Access::ReadWrite).unwrap();
                for &page in &pages[600..] {
                    assert_eq!(read_fill(&file, page).unwrap(), 1, "step {step}");
                }
                let state = committed(file);
                assert!(state == old || state == new, "step {step}: {state:?}");
                outcomes.insert(state == new);
            }
        }
        assert_eq!(outcomes, BTreeSet::from([false, true]));
    }

    #[test]
    fn a_crafted_generation_at_its_limit_refuses_a_commit_before_any_write() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        file.header.generation = u64::MAX;
        let before = fs.operation_count();
        for _ in 0..2 {
            assert!(matches!(
                file.commit(|_| {}),
                Err(StorageError::Format(FormatError::InvalidField {
                    field: "generation"
                }))
            ));
        }
        assert!(file.allocate().is_err());
        assert_eq!(fs.operation_count(), before);
    }

    #[test]
    fn an_invalid_update_writes_nothing() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let page = file.allocate().unwrap();
        write_filled(&mut file, page, 1);
        file.commit(|_| {}).unwrap();
        file.free(page).unwrap();
        let before = fs.operation_count();
        assert!(
            file.commit(|superblock| superblock.catalog_root = 999)
                .is_err()
        );
        assert_eq!(fs.operation_count(), before);
    }

    #[test]
    fn a_commit_that_would_list_the_catalog_root_as_free_is_refused_before_any_write() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let root = file.allocate().unwrap();
        write_filled(&mut file, root, 4);
        file.commit(|superblock| superblock.catalog_root = root)
            .unwrap();
        file.free(root).unwrap();
        let before = fs.operation_count();
        assert!(matches!(
            file.commit(|_| {}),
            Err(StorageError::Format(FormatError::InvalidField {
                field: "catalog_root"
            }))
        ));
        assert_eq!(fs.operation_count(), before);
        file.rollback().unwrap();
        file.commit(|_| {}).unwrap();
        drop(file);
        let file = open(&fs, Access::ReadWrite).unwrap();
        assert_eq!(file.superblock().catalog_root, root);
        assert_eq!(read_fill(&file, root).unwrap(), 4);
    }

    #[test]
    fn the_log_s_pages_can_not_be_freed_written_or_moved_by_a_commit() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        file.allocate().unwrap();
        let log_head = file.superblock().log_head_page;
        assert!(matches!(
            file.free(log_head + 3),
            Err(StorageError::PageNotInUse { .. })
        ));
        let mut page = vec![0; 4096];
        assert!(matches!(
            file.write_page(log_head, &mut page, &leaf(log_head)),
            Err(StorageError::PageNotInUse { .. })
        ));
        file.commit(|superblock| {
            superblock.log_head_page = NO_PAGE;
            superblock.checkpoint_lsn = 77;
        })
        .unwrap();
        assert_eq!(file.superblock().log_head_page, log_head);
        assert_eq!(file.superblock().checkpoint_lsn, 0);
    }

    #[test]
    fn a_rollback_restores_the_committed_free_pages_and_page_count() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let pages: Vec<u64> = (0..4).map(|_| file.allocate().unwrap()).collect();
        for &page in &pages {
            write_filled(&mut file, page, 1);
        }
        file.commit(|_| {}).unwrap();
        file.free(pages[0]).unwrap();
        file.commit(|_| {}).unwrap();
        let committed_count = file.page_count();
        let committed_free = file.available_pages();
        let reused = file.allocate().unwrap();
        let grown = file.allocate().unwrap();
        file.free(pages[1]).unwrap();
        write_filled(&mut file, grown, 2);
        file.rollback().unwrap();
        assert_eq!(file.page_count(), committed_count);
        assert_eq!(file.available_pages(), committed_free);
        assert_eq!(file.allocate().unwrap(), reused);
        assert_eq!(file.allocate().unwrap(), grown);
        file.free(pages[1]).unwrap();
        file.commit(|_| {}).unwrap();
        drop(file);
        let file = open(&fs, Access::ReadOnly).unwrap();
        assert_eq!(file.superblock().page_count, committed_count + 2);
    }

    #[test]
    fn a_read_only_open_refuses_changes_and_unknown_read_only_features_refuse_writers() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        file.commit(|superblock| superblock.features.read_only_compatible = 1 << 5)
            .unwrap();
        drop(file);
        assert!(matches!(
            open(&fs, Access::ReadWrite),
            Err(StorageError::Format(FormatError::ReadOnlyFeatures {
                bits: 32
            }))
        ));
        let mut reader = open(&fs, Access::ReadOnly).unwrap();
        assert!(matches!(reader.allocate(), Err(StorageError::ReadOnly)));
        assert!(matches!(reader.commit(|_| {}), Err(StorageError::ReadOnly)));
    }

    #[test]
    fn a_file_shorter_than_its_header_says_is_refused() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let page = file.allocate().unwrap();
        write_filled(&mut file, page, 3);
        file.commit(|_| {}).unwrap();
        drop(file);
        let raw = fs.open(Path::new(DB), OpenMode::ReadWrite).unwrap();
        raw.set_size(4096 * 2 + 100).unwrap();
        drop(raw);
        assert!(matches!(
            open(&fs, Access::ReadOnly),
            Err(StorageError::Truncated {
                expected_bytes: 73728,
                actual_bytes: 8292
            })
        ));
        let raw = fs.open(Path::new(DB), OpenMode::ReadWrite).unwrap();
        raw.set_size(100).unwrap();
        drop(raw);
        assert!(matches!(
            open(&fs, Access::ReadOnly),
            Err(StorageError::Format(FormatError::NotADatabase))
        ));
    }

    #[test]
    fn a_failed_sync_stops_every_later_change() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        let page = file.allocate().unwrap();
        write_filled(&mut file, page, 3);
        fs.fail_randomly(1, 1_000_000);
        assert!(file.commit(|_| {}).is_err());
        fs.fail_randomly(1, 0);
        assert!(matches!(file.allocate(), Err(StorageError::NeedsReopen)));
        assert!(matches!(
            file.commit(|_| {}),
            Err(StorageError::NeedsReopen)
        ));
    }

    #[test]
    fn a_torn_header_update_is_reported_after_opening_the_older_state() {
        let fs = SimFileSystem::new();
        let mut file = create(&fs);
        file.commit(|_| {}).unwrap();
        drop(file);
        let raw = fs.open(Path::new(DB), OpenMode::ReadWrite).unwrap();
        raw.write_all_at(&[0xFF; 8], HEADER_SLOT_SIZE as u64 + 100)
            .unwrap();
        drop(raw);
        let file = open(&fs, Access::ReadOnly).unwrap();
        assert_eq!(file.superblock().generation, 0);
        assert_eq!(file.superblock().log_head_page, NO_PAGE);
        assert_eq!(file.damaged_header_slot(), Some(1));
    }

    #[test]
    fn large_pages_put_both_header_slots_in_page_zero() {
        let fs = SimFileSystem::new();
        let options = CreateOptions {
            page_size: PageSize::from_log2(16).unwrap(),
            ..options()
        };
        let mut file = PageFile::create(&fs, Path::new(DB), options).unwrap();
        let page = file.allocate().unwrap();
        assert_eq!((file.superblock().log_head_page, page), (1, 3));
        write_filled(&mut file, page, 9);
        file.commit(|_| {}).unwrap();
        drop(file);
        let file = open(&fs, Access::ReadOnly).unwrap();
        assert_eq!(file.page_size().bytes(), 65536);
        assert_eq!(read_fill(&file, 3).unwrap(), 9);
        assert_eq!(file.superblock().log_segment_pages, 2);
    }

    fn without_log(fs: &SimFileSystem) {
        let file = open(fs, Access::ReadWrite).unwrap();
        let mut legacy = *file.superblock();
        legacy.generation = file.header.generation + 1;
        legacy.log_head_page = NO_PAGE;
        legacy.log_head_sequence = 0;
        legacy.checkpoint_lsn = 0;
        let slot = legacy.encode().unwrap();
        file.file.sync_data().unwrap();
        file.file
            .write_all_at(&slot, (legacy.slot() * HEADER_SLOT_SIZE) as u64)
            .unwrap();
        file.file.sync_data().unwrap();
    }

    fn rewrite_checksum(raw: &SimFile, page_id: u64) {
        let checksums = PageChecksum::new(options().file_id, PageSize::DEFAULT);
        let mut page = vec![0u8; 4096];
        raw.read_exact_at(&mut page, page_id * 4096).unwrap();
        let header = PageHeader {
            page_type: PageType::FreeList,
            layout: 1,
            flags: 0,
            lsn: 0,
        };
        checksums.write(&mut page, page_id, &header).unwrap();
        raw.write_all_at(&page, page_id * 4096).unwrap();
    }

    #[test]
    fn hostile_files_never_panic_and_free_lists_never_hand_out_a_page_twice() {
        let pristine = SimFileSystem::new();
        let (list_pages, page_count) = {
            let mut file = create(&pristine);
            let pages: Vec<u64> = (0..1200).map(|_| file.allocate().unwrap()).collect();
            file.commit(|_| {}).unwrap();
            for &page in &pages {
                file.free(page).unwrap();
            }
            file.commit(|_| {}).unwrap();
            (
                file.free_list_pages.iter().copied().collect::<Vec<u64>>(),
                file.page_count(),
            )
        };
        without_log(&pristine);
        let image = {
            let raw = pristine.open(Path::new(DB), OpenMode::Read).unwrap();
            let mut bytes = vec![0u8; raw.size().unwrap() as usize];
            raw.read_exact_at(&mut bytes, 0).unwrap();
            bytes
        };
        let mut rng = TestRng::new(0xBAD_F11E);
        let mut refused_lists = 0;
        let fs = SimFileSystem::new();
        let raw = fs.open(Path::new(DB), OpenMode::CreateNew).unwrap();
        raw.write_all_at(&image, 0).unwrap();
        raw.sync_all().unwrap();
        for case in 0..600 {
            let target = if case % 2 == 0 {
                list_pages[rng.below(list_pages.len())]
            } else {
                rng.below(page_count as usize) as u64
            };
            for _ in 0..1 + rng.below(4) {
                let at = target * 4096 + 16 + rng.below(4080) as u64;
                raw.write_all_at(&[rng.next_u64() as u8], at).unwrap();
            }
            if case % 2 == 0 && target >= 2 {
                rewrite_checksum(&raw, target);
            }
            match open(&fs, Access::ReadWrite) {
                Err(StorageError::CorruptFreeList { .. }) => refused_lists += 1,
                Ok(mut file) => {
                    let mut seen = BTreeSet::new();
                    for page in allocate_all(&mut file) {
                        assert!(seen.insert(page));
                        assert!((2..page_count).contains(&page));
                    }
                }
                Err(_) => {}
            }
            let start = target as usize * 4096;
            raw.set_size(image.len() as u64).unwrap();
            raw.write_all_at(&image[..2 * HEADER_SLOT_SIZE], 0).unwrap();
            raw.write_all_at(&image[start..start + 4096], target * 4096)
                .unwrap();
            raw.sync_all().unwrap();
        }
        assert!(refused_lists > 100);
    }
}
