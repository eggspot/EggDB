use crate::journal::{HotJournal, JournalWriter};
use crate::locks::PENDING_BYTE;
use crate::node::{Node, PageLayout};
use crate::storage::{FileAccess, FileHold, FileRole, FileSystemAccess, OperatingSystemFiles};
use crate::wal::{Checkpoint, CheckpointMode, WriteAheadLog};
use crate::{
    HEADER_BYTES, Result, SqliteFile, SqliteFormatError, TextEncoding, damaged, is_sqlite, u16_at,
    u32_at,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const CHANGE_COUNTER: usize = 24;
const PAGE_COUNT: usize = 28;
const FREE_TRUNK: usize = 32;
const FREE_PAGES: usize = 36;
const SCHEMA_COOKIE: usize = 40;
pub(crate) const LARGEST_ROOT: usize = 52;
const USER_VERSION: usize = 60;
const INCREMENTAL_VACUUM: usize = 64;
const APPLICATION_ID: usize = 68;
const VERSION_VALID_FOR: usize = 92;
const WRITTEN_BY: usize = 96;
const WRITE_FORMAT: usize = 18;
const READ_FORMAT: usize = 19;
const WAL_FORMAT: u8 = 2;
const CACHED_PAGES: usize = 4096;
const FRAMES_BEFORE_CHECKPOINT: u32 = 1000;

fn io(error: &std::io::Error) -> SqliteFormatError {
    SqliteFormatError::Io(error.to_string())
}

/// How an SQLite file commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    /// The old pages go to a rollback journal that the commit deletes.
    Delete,
    /// As `Delete`, but the commit cuts the journal to nothing.
    Truncate,
    /// As `Delete`, but the commit overwrites the journal's header.
    Persist,
    /// The new pages go to a write-ahead log.
    Wal,
}

/// Whether an SQLite file gives free pages back to the file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoVacuum {
    /// Free pages stay in the file for later use.
    #[default]
    None,
    /// Every commit moves pages off the end and cuts the file.
    Full,
    /// `PRAGMA incremental_vacuum` does so when asked.
    Incremental,
}

/// Tells one state of the file from another: it differs after another program's commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileVersion {
    counter: u32,
    log_change: u32,
}

/// How [`SqliteDatabase::open`] opens a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenSettings {
    /// Whether the file is only read.
    pub read_only: bool,
    /// Whether commits wait until the bytes are on the disk (`PRAGMA synchronous`).
    pub durable: bool,
}

impl Default for OpenSettings {
    fn default() -> Self {
        Self {
            read_only: false,
            durable: true,
        }
    }
}

/// An SQLite database file open for reading and for editing in place, one transaction at a
/// time, beside SQLite's own connections to it: it takes the same locks, writes the same
/// rollback journal or write-ahead log, and keeps the file's page size, text encoding, free
/// list and auto-vacuum pointers as they are.
#[derive(Debug)]
pub struct SqliteDatabase {
    pub(crate) file: Box<dyn FileAccess>,
    system: Arc<dyn FileSystemAccess>,
    path: PathBuf,
    settings: OpenSettings,
    pub(crate) layout: PageLayout,
    pub(crate) encoding: TextEncoding,
    hold: FileHold,
    log: Option<WriteAheadLog>,
    journal_mode: JournalMode,
    cache: HashMap<u32, Arc<Vec<u8>>>,
    cached_at: Option<FileVersion>,
    pub(crate) dirty: BTreeMap<u32, Vec<u8>>,
    pub(crate) page_count: u32,
    pages_before: u32,
    reading: bool,
    writing: bool,
    pub(crate) moved_roots: Vec<(u32, u32)>,
}

pub(crate) fn header_layout(header: &[u8]) -> Result<(PageLayout, TextEncoding)> {
    if !is_sqlite(header) || header.len() < HEADER_BYTES {
        return Err(SqliteFormatError::NotSqlite);
    }
    let page_size = match u16_at(header, 16)? {
        1 => 65_536,
        size if size >= 512 && size.is_power_of_two() => usize::from(size),
        _ => {
            return Err(damaged(
                "the page size is not a power of two from 512 to 65536",
            ));
        }
    };
    let usable = page_size
        .checked_sub(usize::from(header[20]))
        .filter(|usable| *usable >= 480)
        .ok_or_else(|| damaged("too much reserved space at the end of each page"))?;
    let encoding = match u32_at(header, 56)? {
        0 | 1 => TextEncoding::Utf8,
        2 => TextEncoding::Utf16Le,
        3 => TextEncoding::Utf16Be,
        _ => return Err(damaged("an unknown text encoding")),
    };
    Ok((PageLayout { page_size, usable }, encoding))
}

impl SqliteDatabase {
    /// Opens the SQLite file at `path`. Nothing is locked until a transaction begins.
    ///
    /// # Errors
    /// The file cannot be opened, or is not an SQLite file.
    pub fn open(path: &Path, settings: OpenSettings) -> Result<Self> {
        Self::open_in(Arc::new(OperatingSystemFiles), path, settings)
    }

    /// Opens the SQLite file at `path` of `system`.
    ///
    /// # Errors
    /// The file cannot be opened, or is not an SQLite file.
    pub fn open_in(
        system: Arc<dyn FileSystemAccess>,
        path: &Path,
        settings: OpenSettings,
    ) -> Result<Self> {
        let mut file = system
            .open(path, FileRole::Main, settings.read_only, false)
            .map_err(|error| io(&error))?
            .ok_or_else(|| SqliteFormatError::Io(format!("{} is not there", path.display())))?;
        let mut header = [0u8; HEADER_BYTES];
        file.read_exact_at(0, &mut header)
            .map_err(|_| SqliteFormatError::NotSqlite)?;
        let (layout, encoding) = header_layout(&header)?;
        Ok(Self {
            file,
            system,
            path: path.to_owned(),
            settings,
            layout,
            encoding,
            hold: FileHold::None,
            log: None,
            journal_mode: JournalMode::Delete,
            cache: HashMap::new(),
            cached_at: None,
            dirty: BTreeMap::new(),
            page_count: 0,
            pages_before: 0,
            reading: false,
            writing: false,
            moved_roots: Vec::new(),
        })
    }

    fn raise(&mut self, hold: FileHold) -> Result<()> {
        if self.hold >= hold {
            return Ok(());
        }
        if !self.file.raise_hold(hold).map_err(|error| io(&error))? {
            return Err(SqliteFormatError::Busy);
        }
        self.hold = hold;
        Ok(())
    }

    fn lower(&mut self, hold: FileHold) -> Result<()> {
        self.file.lower_hold(hold).map_err(|error| io(&error))?;
        self.hold = self.hold.min(hold);
        Ok(())
    }

    fn read_file(&mut self, at: u64, bytes: &mut [u8]) -> Result<()> {
        self.file
            .read_exact_at(at, bytes)
            .map_err(|error| io(&error))
    }

    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The page size in bytes.
    pub fn page_size(&self) -> usize {
        self.layout.page_size
    }

    /// How the file stores text.
    pub fn text_encoding(&self) -> TextEncoding {
        self.encoding
    }

    /// Whether commits wait until the bytes are on the disk.
    pub fn set_durable(&mut self, durable: bool) {
        self.settings.durable = durable;
    }

    /// Whether a transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.reading
    }

    /// Whether a write transaction is open.
    pub fn is_writing(&self) -> bool {
        self.writing
    }

    /// Begins a read transaction: until it ends no other program's commit changes what it
    /// sees. Answers the version of the file it sees.
    ///
    /// # Errors
    /// [`SqliteFormatError::Busy`] while another program commits; reading fails.
    pub fn begin_read(&mut self) -> Result<FileVersion> {
        if !self.reading {
            self.raise(FileHold::Shared)?;
            self.reading = true;
            if let Err(error) = self.settle() {
                let _ = self.end();
                return Err(error);
            }
        }
        self.version()
    }

    fn settle(&mut self) -> Result<()> {
        self.roll_back_hot_journal()?;
        let mut header = [0u8; HEADER_BYTES];
        self.read_file(0, &mut header)?;
        let (layout, encoding) = header_layout(&header)?;
        self.layout = layout;
        self.encoding = encoding;
        if header[READ_FORMAT] == WAL_FORMAT {
            if !self.file.has_shared_memory() {
                return Err(SqliteFormatError::Unsupported(
                    "a file in write-ahead log mode in a file system without shared memory"
                        .to_owned(),
                ));
            }
            if self.log.is_none() {
                let read_only = self.settings.read_only;
                self.log = Some(WriteAheadLog::open(
                    &self.path,
                    layout.page_size,
                    read_only,
                )?);
            }
            self.journal_mode = JournalMode::Wal;
            if let Some(log) = &mut self.log {
                log.begin(false)?;
            }
        } else {
            self.log = None;
            if self.journal_mode == JournalMode::Wal {
                self.journal_mode = JournalMode::Delete;
            }
        }
        let version = self.version()?;
        if self.cached_at != Some(version) {
            self.cache.clear();
            self.cached_at = Some(version);
        }
        let logged = self
            .log
            .as_ref()
            .map(WriteAheadLog::state)
            .filter(|state| state.last_frame > 0);
        self.page_count = match logged {
            Some(state) => state.page_count,
            None => {
                let bytes = self.file.length().map_err(|error| io(&error))?;
                let in_file = u32::try_from(bytes / layout.page_size as u64)
                    .map_err(|_| damaged("the file has more pages than SQLite allows"))?;
                let declared = u32_at(&header, PAGE_COUNT)?;
                let believed = declared != 0
                    && u32_at(&header, CHANGE_COUNTER)? == u32_at(&header, VERSION_VALID_FOR)?;
                if believed {
                    declared.min(in_file)
                } else {
                    in_file
                }
            }
        };
        self.pages_before = self.page_count;
        Ok(())
    }

    fn roll_back_hot_journal(&mut self) -> Result<()> {
        let Some(journal) = HotJournal::beside(self.system.as_ref(), &self.path)? else {
            return Ok(());
        };
        if self.file.is_reserved().map_err(|error| io(&error))? {
            return Ok(());
        }
        if self.settings.read_only {
            return Err(SqliteFormatError::Unsupported(
                "a file with a journal to roll back, opened read-only,".to_owned(),
            ));
        }
        self.raise(FileHold::Exclusive)?;
        let restored = journal.restore(self.system.as_ref(), self.file.as_mut());
        self.lower(FileHold::Shared)?;
        self.cache.clear();
        self.cached_at = None;
        restored
    }

    fn version(&mut self) -> Result<FileVersion> {
        let logged = match &mut self.log {
            Some(log) => log.page(1)?,
            None => None,
        };
        let counter = match logged {
            Some(page) => u32_at(&page, CHANGE_COUNTER)?,
            None => {
                let mut counter = [0u8; 4];
                self.read_file(CHANGE_COUNTER as u64, &mut counter)?;
                u32::from_be_bytes(counter)
            }
        };
        let log_change = self.log.as_ref().map_or(0, |log| log.state().change);
        Ok(FileVersion {
            counter,
            log_change,
        })
    }

    /// Begins the write transaction, from a read transaction when one is open.
    ///
    /// # Errors
    /// [`SqliteFormatError::Busy`] while another program writes; the file is read-only.
    pub fn begin_write(&mut self) -> Result<FileVersion> {
        if self.settings.read_only {
            return Err(SqliteFormatError::ReadOnly);
        }
        if self.writing {
            return self.version();
        }
        let begun = self.reading;
        let before = self.begin_read()?;
        let raised = match &mut self.log {
            Some(log) => log.begin(true),
            None => self.raise(FileHold::Reserved),
        };
        if let Err(error) = raised {
            if !begun {
                self.end()?;
            }
            return Err(error);
        }
        let version = self.version()?;
        if version != before {
            self.cache.clear();
            self.cached_at = Some(version);
            if let Some(state) = self.log.as_ref().map(WriteAheadLog::state)
                && state.last_frame > 0
            {
                self.page_count = state.page_count;
            }
        }
        self.pages_before = self.page_count;
        self.writing = true;
        Ok(version)
    }

    /// Ends the transaction, dropping what it wrote.
    ///
    /// # Errors
    /// Releasing a lock fails.
    pub fn end(&mut self) -> Result<()> {
        self.dirty.clear();
        self.moved_roots.clear();
        self.page_count = self.pages_before;
        self.writing = false;
        self.reading = false;
        if let Some(log) = &mut self.log {
            log.end()?;
            return self.lower(FileHold::Shared);
        }
        self.lower(FileHold::None)
    }

    /// Commits the write transaction, crash-safely, and ends it. Answers the file's new
    /// version.
    ///
    /// # Errors
    /// [`SqliteFormatError::Busy`] while other programs still read (the transaction stays
    /// open, to try again or end); writing or syncing fails, and the transaction is undone.
    pub fn commit(&mut self) -> Result<FileVersion> {
        if !self.writing {
            return Err(SqliteFormatError::ReadOnly);
        }
        if self.dirty.is_empty() {
            let version = self.version()?;
            self.end()?;
            return Ok(version);
        }
        self.finish_header()?;
        if let Some(log) = &mut self.log {
            log.commit(&self.dirty, self.page_count, self.settings.durable)?;
        } else {
            self.raise(FileHold::Exclusive)?;
            self.commit_with_journal()?;
        }
        self.pages_before = self.page_count;
        for (number, page) in std::mem::take(&mut self.dirty) {
            self.cache.insert(number, Arc::new(page));
        }
        let version = self.version()?;
        self.cached_at = Some(version);
        if let Some(log) = &mut self.log
            && log.state().last_frame >= FRAMES_BEFORE_CHECKPOINT
        {
            match log.checkpoint(self.file.as_mut(), CheckpointMode::Passive) {
                Ok(_) | Err(SqliteFormatError::Busy) => {}
                Err(error) => return Err(error),
            }
        }
        self.end()?;
        Ok(version)
    }

    fn finish_header(&mut self) -> Result<()> {
        let count = self.page_count;
        let counter = self.header_field(CHANGE_COUNTER)?.wrapping_add(1);
        self.set_header_field(CHANGE_COUNTER, counter)?;
        self.set_header_field(PAGE_COUNT, count)?;
        self.set_header_field(VERSION_VALID_FOR, counter)?;
        self.set_header_field(WRITTEN_BY, crate::writer::WRITTEN_BY_VERSION)
    }

    fn commit_with_journal(&mut self) -> Result<()> {
        let page_size = self.layout.page_size;
        let mut journal = JournalWriter::create(
            self.system.as_ref(),
            &self.path,
            page_size,
            self.pages_before,
            self.settings.durable,
        )?;
        let mut old = vec![0u8; page_size];
        let touched: BTreeSet<u32> = self
            .dirty
            .keys()
            .copied()
            .chain(self.page_count.saturating_add(1)..=self.pages_before)
            .collect();
        for number in touched {
            if number <= self.pages_before {
                self.read_file(u64::from(number - 1) * page_size as u64, &mut old)?;
                journal.keep(number, &old)?;
            }
        }
        journal.finish()?;
        let written = self.write_pages();
        if let Err(error) = written {
            if let Some(hot) = HotJournal::beside(self.system.as_ref(), &self.path)? {
                hot.restore(self.system.as_ref(), self.file.as_mut())?;
            }
            self.cache.clear();
            self.cached_at = None;
            return Err(error);
        }
        journal.commit(self.system.as_ref(), self.journal_mode)
    }

    fn write_pages(&mut self) -> Result<()> {
        let page_size = self.layout.page_size as u64;
        for (number, page) in &self.dirty {
            if *number <= self.page_count {
                self.file
                    .write_all_at(u64::from(*number - 1) * page_size, page)
                    .map_err(|error| io(&error))?;
            }
        }
        self.file
            .set_length(u64::from(self.page_count) * page_size)
            .map_err(|error| io(&error))?;
        if self.settings.durable {
            self.file.sync().map_err(|error| io(&error))?;
        }
        Ok(())
    }

    /// The content of page `number` as the transaction sees it.
    ///
    /// # Errors
    /// The page lies outside the file, or reading fails.
    pub fn page(&mut self, number: u32) -> Result<Arc<Vec<u8>>> {
        if number == 0 || number > self.page_count {
            return Err(damaged(format!("page {number} lies outside the file")));
        }
        if let Some(page) = self.dirty.get(&number) {
            return Ok(Arc::new(page.clone()));
        }
        if let Some(page) = self.cache.get(&number) {
            return Ok(Arc::clone(page));
        }
        let logged = match &mut self.log {
            Some(log) => log.page(number)?,
            None => None,
        };
        let page = match logged {
            Some(page) => page,
            None => {
                let mut page = vec![0u8; self.layout.page_size];
                let at = u64::from(number - 1) * self.layout.page_size as u64;
                self.read_file(at, &mut page)
                    .map_err(|_| damaged(format!("page {number} lies past the end of the file")))?;
                page
            }
        };
        if self.cache.len() >= CACHED_PAGES {
            self.cache.clear();
        }
        let page = Arc::new(page);
        self.cache.insert(number, Arc::clone(&page));
        Ok(page)
    }

    pub(crate) fn edit_page(&mut self, number: u32) -> Result<&mut Vec<u8>> {
        if !self.writing {
            return Err(SqliteFormatError::ReadOnly);
        }
        if !self.dirty.contains_key(&number) {
            let page = self.page(number)?;
            self.dirty.insert(number, page.as_ref().clone());
        }
        self.dirty
            .get_mut(&number)
            .ok_or(SqliteFormatError::ReadOnly)
    }

    pub(crate) fn node(&mut self, number: u32) -> Result<Node> {
        let page = self.page(number)?;
        Node::decode(self.layout, number, &page)
    }

    pub(crate) fn header_field(&mut self, at: usize) -> Result<u32> {
        let page = self.page(1)?;
        u32_at(&page, at)
    }

    pub(crate) fn set_header_field(&mut self, at: usize, value: u32) -> Result<()> {
        self.edit_page(1)?[at..at + 4].copy_from_slice(&value.to_be_bytes());
        Ok(())
    }

    /// `PRAGMA user_version`'s value, kept in the file's header.
    pub fn user_version(&mut self) -> Result<i32> {
        Ok(self.header_field(USER_VERSION)? as i32)
    }

    /// Changes `PRAGMA user_version`'s value.
    pub fn set_user_version(&mut self, version: i32) -> Result<()> {
        self.set_header_field(USER_VERSION, version as u32)
    }

    /// `PRAGMA application_id`'s value, kept in the file's header.
    pub fn application_id(&mut self) -> Result<i32> {
        Ok(self.header_field(APPLICATION_ID)? as i32)
    }

    /// Changes `PRAGMA application_id`'s value.
    pub fn set_application_id(&mut self, id: i32) -> Result<()> {
        self.set_header_field(APPLICATION_ID, id as u32)
    }

    /// The schema's version, which every schema change raises (`PRAGMA schema_version`).
    pub fn schema_version(&mut self) -> Result<u32> {
        self.header_field(SCHEMA_COOKIE)
    }

    /// Changes the schema's version.
    pub fn set_schema_version(&mut self, version: u32) -> Result<()> {
        self.set_header_field(SCHEMA_COOKIE, version)
    }

    /// The pages of the file.
    pub fn page_count(&self) -> u32 {
        self.page_count
    }

    /// The unused pages of the file (`PRAGMA freelist_count`).
    pub fn free_page_count(&mut self) -> Result<u32> {
        self.header_field(FREE_PAGES)
    }

    /// How the file gives free pages back.
    pub fn auto_vacuum(&mut self) -> Result<AutoVacuum> {
        Ok(if self.header_field(LARGEST_ROOT)? == 0 {
            AutoVacuum::None
        } else if self.header_field(INCREMENTAL_VACUUM)? == 0 {
            AutoVacuum::Full
        } else {
            AutoVacuum::Incremental
        })
    }

    /// Switches between `Full` and `Incremental`; a file without auto-vacuum pointers, or one
    /// that is to lose them, is rewritten instead ([`crate::write_database_as`]).
    pub fn set_auto_vacuum(&mut self, mode: AutoVacuum) -> Result<bool> {
        if self.auto_vacuum()? == mode {
            return Ok(true);
        }
        if self.header_field(LARGEST_ROOT)? == 0 || mode == AutoVacuum::None {
            return Ok(false);
        }
        self.set_header_field(
            INCREMENTAL_VACUUM,
            u32::from(mode == AutoVacuum::Incremental),
        )?;
        Ok(true)
    }

    /// How the file commits.
    pub fn journal_mode(&self) -> JournalMode {
        self.journal_mode
    }

    /// Changes how the file commits, outside a transaction. Leaving or entering the write-ahead
    /// log needs the file alone, as SQLite does; answers whether the mode changed.
    ///
    /// # Errors
    /// Reading or writing fails.
    pub fn set_journal_mode(&mut self, mode: JournalMode) -> Result<bool> {
        if self.reading {
            return Ok(false);
        }
        if mode == JournalMode::Wal && !self.file.has_shared_memory() {
            return Ok(false);
        }
        self.begin_read()?;
        let was_wal = self.log.is_some();
        self.end()?;
        if was_wal == (mode == JournalMode::Wal) {
            self.journal_mode = mode;
            return Ok(true);
        }
        if was_wal && !self.leave_log()? {
            return Ok(false);
        }
        self.begin_write()?;
        let format = if mode == JournalMode::Wal {
            WAL_FORMAT
        } else {
            1
        };
        let header = self.edit_page(1)?;
        header[WRITE_FORMAT] = format;
        header[READ_FORMAT] = format;
        match self.commit() {
            Ok(_) => {}
            Err(SqliteFormatError::Busy) => {
                self.end()?;
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        self.journal_mode = mode;
        Ok(true)
    }

    fn leave_log(&mut self) -> Result<bool> {
        self.begin_read()?;
        let Some(mut log) = self.log.take() else {
            self.end()?;
            return Ok(true);
        };
        let copied = log
            .alone()
            .and_then(|alone| Ok(alone && log.begin(true).is_ok()))
            .and_then(|ready| {
                Ok(ready && {
                    let done = log.checkpoint(self.file.as_mut(), CheckpointMode::Truncate)?;
                    !done.busy
                })
            });
        self.reading = false;
        if !matches!(copied, Ok(true)) {
            log.end()?;
            self.log = Some(log);
            self.lower(FileHold::Shared)?;
            return copied;
        }
        log.end()?;
        log.remove()?;
        self.cache.clear();
        self.cached_at = None;
        self.raise(FileHold::Exclusive)?;
        self.file
            .write_all_at(WRITE_FORMAT as u64, &[1, 1])
            .map_err(|error| io(&error))?;
        self.file.sync().map_err(|error| io(&error))?;
        self.lower(FileHold::None)?;
        Ok(true)
    }

    /// Copies the write-ahead log's pages into the file (`PRAGMA wal_checkpoint`), outside a
    /// transaction; `None` when the file has no write-ahead log.
    ///
    /// # Errors
    /// Reading or writing fails.
    pub fn checkpoint(&mut self, mode: CheckpointMode) -> Result<Option<Checkpoint>> {
        if self.reading {
            return Err(SqliteFormatError::Busy);
        }
        self.begin_read()?;
        let done = match &mut self.log {
            None => Ok(None),
            Some(log) if mode == CheckpointMode::Noop => log.progress().map(|(frames, copied)| {
                Some(Checkpoint {
                    busy: false,
                    frames,
                    copied,
                })
            }),
            Some(log) => {
                let mut mode = mode;
                let mut busy = false;
                if mode > CheckpointMode::Passive {
                    match log.begin(true) {
                        Ok(()) => {}
                        Err(SqliteFormatError::Busy) => {
                            busy = true;
                            mode = CheckpointMode::Passive;
                        }
                        Err(error) => {
                            let _ = self.end();
                            return Err(error);
                        }
                    }
                }
                match log.checkpoint(self.file.as_mut(), mode) {
                    Ok(done) => Ok(Some(Checkpoint {
                        busy: done.busy || busy,
                        ..done
                    })),
                    Err(SqliteFormatError::Busy) => log.progress().map(|(frames, copied)| {
                        Some(Checkpoint {
                            busy: true,
                            frames,
                            copied,
                        })
                    }),
                    Err(error) => Err(error),
                }
            }
        };
        self.end()?;
        done
    }

    /// The whole file as this transaction sees it, for reading every table.
    ///
    /// # Errors
    /// Reading fails.
    pub fn snapshot(&mut self) -> Result<SqliteFile> {
        SqliteFile::from_bytes(self.serialized()?, &[])
    }

    /// The bytes of the whole file as this transaction sees it, its log's pages included.
    ///
    /// # Errors
    /// Reading fails.
    pub fn serialized(&mut self) -> Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(self.page_count as usize * self.layout.page_size);
        for number in 1..=self.page_count {
            if u64::from(number) == PENDING_BYTE / self.layout.page_size as u64 + 1 {
                bytes.resize(bytes.len() + self.layout.page_size, 0);
                continue;
            }
            bytes.extend_from_slice(&self.page(number)?);
        }
        let count = self.page_count.to_be_bytes();
        if let Some(field) = bytes.get_mut(PAGE_COUNT..PAGE_COUNT + 4) {
            field.copy_from_slice(&count);
            let counter: [u8; 4] = std::array::from_fn(|at| bytes[CHANGE_COUNTER + at]);
            bytes[VERSION_VALID_FOR..VERSION_VALID_FOR + 4].copy_from_slice(&counter);
        }
        Ok(bytes)
    }

    /// The number of the page that holds SQLite's lock bytes, which is never used.
    pub(crate) fn lock_page(&self) -> u32 {
        (PENDING_BYTE / self.layout.page_size as u64) as u32 + 1
    }

    fn extend(&mut self) -> Result<u32> {
        let most = u32::MAX - 1;
        loop {
            if self.page_count >= most {
                return Err(SqliteFormatError::Unsupported(
                    "a file with more pages".to_owned(),
                ));
            }
            self.page_count += 1;
            let number = self.page_count;
            if number == self.lock_page() {
                continue;
            }
            self.dirty.insert(number, vec![0; self.layout.page_size]);
            if self.is_pointer_page(number)? {
                continue;
            }
            return Ok(number);
        }
    }

    /// A page to use, from the free list or at the end of the file, filled with zeros.
    pub(crate) fn allocate(&mut self) -> Result<u32> {
        let trunk = self.header_field(FREE_TRUNK)?;
        if trunk == 0 {
            return self.extend();
        }
        let free = self.header_field(FREE_PAGES)?;
        let page = self.page(trunk)?;
        let next = u32_at(&page, 0)?;
        let leaves = u32_at(&page, 4)?;
        if leaves as usize > self.layout.usable / 4 - 2 {
            return Err(damaged(
                "a free list page lists more pages than it can hold",
            ));
        }
        let taken = if leaves == 0 {
            self.set_header_field(FREE_TRUNK, next)?;
            trunk
        } else {
            let at = 8 + (leaves as usize - 1) * 4;
            let taken = u32_at(&page, at)?;
            let page = self.edit_page(trunk)?;
            page[4..8].copy_from_slice(&(leaves - 1).to_be_bytes());
            page[at..at + 4].fill(0);
            taken
        };
        if taken < 2 || taken > self.page_count {
            return Err(damaged("the free list names a page outside the file"));
        }
        self.set_header_field(FREE_PAGES, free.saturating_sub(1))?;
        self.dirty.insert(taken, vec![0; self.layout.page_size]);
        Ok(taken)
    }

    /// Puts a page on the free list.
    pub(crate) fn free(&mut self, number: u32) -> Result<()> {
        if number < 2 || number > self.page_count {
            return Err(damaged(format!("page {number} lies outside the file")));
        }
        let trunk = self.header_field(FREE_TRUNK)?;
        let free = self.header_field(FREE_PAGES)?;
        let most = (self.layout.usable / 4 - 8) as u32;
        let leaves = if trunk == 0 {
            most
        } else {
            u32_at(&self.page(trunk)?, 4)?
        };
        if trunk != 0 && leaves < most {
            let at = 8 + leaves as usize * 4;
            let page = self.edit_page(trunk)?;
            page[4..8].copy_from_slice(&(leaves + 1).to_be_bytes());
            page[at..at + 4].copy_from_slice(&number.to_be_bytes());
        } else {
            let mut page = vec![0; self.layout.page_size];
            page[..4].copy_from_slice(&trunk.to_be_bytes());
            self.dirty.insert(number, page);
            self.set_header_field(FREE_TRUNK, number)?;
        }
        self.set_header_field(FREE_PAGES, free + 1)?;
        self.set_pointer(number, crate::pointers::Owner::Free)
    }

    /// Every page of the free list.
    pub(crate) fn free_pages(&mut self) -> Result<BTreeSet<u32>> {
        let mut free = BTreeSet::new();
        let mut trunk = self.header_field(FREE_TRUNK)?;
        while trunk != 0 {
            if !free.insert(trunk) {
                return Err(damaged("the free list loops"));
            }
            let page = self.page(trunk)?;
            let leaves = u32_at(&page, 4)? as usize;
            if leaves > self.layout.usable / 4 - 2 {
                return Err(damaged(
                    "a free list page lists more pages than it can hold",
                ));
            }
            for index in 0..leaves {
                if !free.insert(u32_at(&page, 8 + index * 4)?) {
                    return Err(damaged("the free list names a page twice"));
                }
            }
            trunk = u32_at(&page, 0)?;
        }
        Ok(free)
    }

    /// Makes `free` the whole free list.
    pub(crate) fn rebuild_free_list(&mut self, free: &BTreeSet<u32>) -> Result<()> {
        self.set_header_field(FREE_TRUNK, 0)?;
        self.set_header_field(FREE_PAGES, 0)?;
        for number in free {
            self.free(*number)?;
        }
        Ok(())
    }
}

impl Drop for SqliteDatabase {
    fn drop(&mut self) {
        let _ = self.end();
        if self.settings.read_only {
            return;
        }
        if self.log.is_some()
            && self.raise(FileHold::Reserved).is_ok()
            && self.raise(FileHold::Exclusive).is_ok()
            && let Some(mut log) = self.log.take()
        {
            let copied = log.begin(true).is_ok()
                && log
                    .checkpoint(self.file.as_mut(), CheckpointMode::Truncate)
                    .is_ok_and(|done| !done.busy);
            let _ = log.end();
            if copied {
                let _ = log.remove();
            }
        }
        let _ = self.lower(FileHold::None);
    }
}
