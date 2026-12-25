//! The write-ahead log and its index file, as SQLite's "WAL-mode File Format" document lays them
//! out, so frames written here are read by SQLite's own connections and the other way round.

use crate::locks::set;
use crate::storage::FileAccess;
use crate::{
    Result, SqliteFormatError, WAL_FRAME_HEADER_BYTES, WAL_HEADER_BYTES, WAL_MAGIC_BIG,
    WAL_MAGIC_LITTLE, damaged, u32_at, wal_checksum,
};
use eggdb_platform::range_lock::RangeLock;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const WAL_VERSION: u32 = 3_007_000;
const INDEX_VERSION: u32 = 3_007_000;
const INDEX_HEADER_BYTES: usize = 48;
const CHECKPOINT_INFO: usize = 96;
const READ_MARKS: usize = CHECKPOINT_INFO + 4;
const LOCK_BYTES: usize = 120;
const WRITE_LOCK: u64 = 120;
const CHECKPOINT_LOCK: u64 = 121;
const RECOVER_LOCK: u64 = 122;
const FIRST_READ_LOCK: u64 = 123;
const READERS: usize = 5;
const FILE_IN_USE_LOCK: u64 = 128;
const READ_MARK_NOT_USED: u32 = u32::MAX;
const INDEX_REGION_BYTES: usize = 32_768;
const INDEX_FIRST_PAGE_NUMBER: usize = 136;
const HASH_SLOTS: usize = 8192;
const HASH_START: usize = 16_384;
const FRAMES_PER_REGION: u32 = 4096;
const FRAMES_IN_FIRST_REGION: u32 = 4096 - 136 / 4;
const HASH_MULTIPLIER: u32 = 383;

fn io(error: &std::io::Error) -> SqliteFormatError {
    SqliteFormatError::Io(error.to_string())
}

pub(crate) fn read_at(file: &mut File, at: u64, bytes: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(at))
        .and_then(|_| file.read_exact(bytes))
        .map_err(|error| io(&error))
}

pub(crate) fn write_at(file: &mut File, at: u64, bytes: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(at))
        .and_then(|_| file.write_all(bytes))
        .map_err(|error| io(&error))
}

/// What the index says of the log: how far it is committed and what the next frame continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct WalState {
    pub(crate) change: u32,
    pub(crate) last_frame: u32,
    pub(crate) page_count: u32,
    pub(crate) checksum: (u32, u32),
    pub(crate) salts: [u8; 8],
    pub(crate) big_endian: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogLock {
    None,
    Reading,
    Writing,
}

/// One connection to a file's write-ahead log and its `-shm` index.
#[derive(Debug)]
pub(crate) struct WriteAheadLog {
    log: Option<File>,
    log_path: PathBuf,
    index: File,
    index_path: PathBuf,
    page_size: usize,
    read_only: bool,
    held: LogLock,
    state: WalState,
    /// The newest frame of each page, up to `state.last_frame`.
    frames: BTreeMap<u32, u32>,
}

fn native(bytes: &[u8], at: usize) -> u32 {
    bytes.get(at..at + 4).map_or(0, |field| {
        u32::from_ne_bytes([field[0], field[1], field[2], field[3]])
    })
}

fn put_native(bytes: &mut [u8], at: usize, value: u32) {
    if let Some(field) = bytes.get_mut(at..at + 4) {
        field.copy_from_slice(&value.to_ne_bytes());
    }
}

fn native_checksum(bytes: &[u8]) -> (u32, u32) {
    wal_checksum(bytes, cfg!(target_endian = "big"), (0, 0))
}

fn region_of(frame: u32) -> (u64, u32) {
    if frame <= FRAMES_IN_FIRST_REGION {
        (0, frame)
    } else {
        let past = frame - FRAMES_IN_FIRST_REGION - 1;
        (
            u64::from(past / FRAMES_PER_REGION) + 1,
            past % FRAMES_PER_REGION + 1,
        )
    }
}

fn page_number_offset(region: u64, position: u32) -> usize {
    let first = if region == 0 {
        INDEX_FIRST_PAGE_NUMBER
    } else {
        0
    };
    first + (position as usize - 1) * 4
}

impl WriteAheadLog {
    pub(crate) fn open(path: &Path, page_size: usize, read_only: bool) -> Result<Self> {
        let log_path = crate::journal::beside(path, "-wal");
        let index_path = crate::journal::beside(path, "-shm");
        let index = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&index_path)
            .map_err(|error| io(&error))?;
        let mut log = Self {
            log: None,
            log_path,
            index,
            index_path,
            page_size,
            read_only,
            held: LogLock::None,
            state: WalState::default(),
            frames: BTreeMap::new(),
        };
        if set(&log.index, FILE_IN_USE_LOCK, 1, RangeLock::Exclusive)? {
            log.index.set_len(0).map_err(|error| io(&error))?;
            if cfg!(windows) {
                set(&log.index, FILE_IN_USE_LOCK, 1, RangeLock::Unlocked)?;
            }
        }
        if !set(&log.index, FILE_IN_USE_LOCK, 1, RangeLock::Shared)? {
            return Err(SqliteFormatError::Busy);
        }
        Ok(log)
    }

    pub(crate) fn state(&self) -> WalState {
        self.state
    }

    fn log_file(&mut self) -> Result<Option<&mut File>> {
        if self.log.is_none() {
            match OpenOptions::new()
                .read(true)
                .write(!self.read_only)
                .create(!self.read_only)
                .truncate(false)
                .open(&self.log_path)
            {
                Ok(file) => self.log = Some(file),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(io(&error)),
            }
        }
        Ok(self.log.as_mut())
    }

    fn index_bytes(&mut self, at: u64, length: usize) -> Result<Vec<u8>> {
        let size = self.index.metadata().map_err(|error| io(&error))?.len();
        let mut bytes = vec![0; length];
        let present = usize::try_from(size.saturating_sub(at))
            .unwrap_or(usize::MAX)
            .min(length);
        if present > 0 {
            read_at(&mut self.index, at, &mut bytes[..present])?;
        }
        Ok(bytes)
    }

    fn read_header(&mut self) -> Result<Option<WalState>> {
        let bytes = self.index_bytes(0, INDEX_HEADER_BYTES * 2)?;
        let (first, second) = bytes.split_at(INDEX_HEADER_BYTES);
        if first != second || first[12] == 0 || native(first, 0) != INDEX_VERSION {
            return Ok(None);
        }
        if native_checksum(&first[..40]) != (native(first, 40), native(first, 44)) {
            return Ok(None);
        }
        let mut salts = [0; 8];
        salts.copy_from_slice(&first[32..40]);
        Ok(Some(WalState {
            change: native(first, 8),
            last_frame: native(first, 16),
            page_count: native(first, 20),
            checksum: (native(first, 24), native(first, 28)),
            salts,
            big_endian: first[13] != 0,
        }))
    }

    fn write_header(&mut self) -> Result<()> {
        let state = self.state;
        let mut header = [0u8; INDEX_HEADER_BYTES];
        put_native(&mut header, 0, INDEX_VERSION);
        put_native(&mut header, 8, state.change);
        header[12] = 1;
        header[13] = u8::from(state.big_endian);
        let size = if self.page_size == 65_536 {
            1
        } else {
            self.page_size as u16
        };
        header[14..16].copy_from_slice(&size.to_ne_bytes());
        put_native(&mut header, 16, state.last_frame);
        put_native(&mut header, 20, state.page_count);
        put_native(&mut header, 24, state.checksum.0);
        put_native(&mut header, 28, state.checksum.1);
        header[32..40].copy_from_slice(&state.salts);
        let sums = native_checksum(&header[..40]);
        put_native(&mut header, 40, sums.0);
        put_native(&mut header, 44, sums.1);
        write_at(&mut self.index, INDEX_HEADER_BYTES as u64, &header)?;
        write_at(&mut self.index, 0, &header)
    }

    /// Takes the log's write lock, shared to read a snapshot no writer moves or alone to write,
    /// and reads the index, building it anew from the log when it is not valid.
    pub(crate) fn begin(&mut self, writing: bool) -> Result<()> {
        let wanted = if writing {
            LogLock::Writing
        } else {
            LogLock::Reading
        };
        if self.held == LogLock::Writing || self.held == wanted {
            return Ok(());
        }
        let before = self.held;
        if cfg!(windows) && before != LogLock::None {
            set(&self.index, WRITE_LOCK, 1, RangeLock::Unlocked)?;
            self.held = LogLock::None;
        }
        let kind = if writing {
            RangeLock::Exclusive
        } else {
            RangeLock::Shared
        };
        if !set(&self.index, WRITE_LOCK, 1, kind)? {
            return Err(SqliteFormatError::Busy);
        }
        self.held = wanted;
        match self.read_header()? {
            Some(state) => self.follow(state),
            None => self.recover(),
        }
    }

    pub(crate) fn end(&mut self) -> Result<()> {
        if self.held != LogLock::None {
            set(&self.index, WRITE_LOCK, 1, RangeLock::Unlocked)?;
            self.held = LogLock::None;
        }
        Ok(())
    }

    fn follow(&mut self, state: WalState) -> Result<()> {
        let continues =
            state.salts == self.state.salts && state.last_frame >= self.state.last_frame;
        if !continues {
            self.frames.clear();
        }
        let mut next = if continues {
            self.state.last_frame + 1
        } else {
            1
        };
        while next <= state.last_frame {
            let (region, position) = region_of(next);
            let in_region = if region == 0 {
                FRAMES_IN_FIRST_REGION
            } else {
                FRAMES_PER_REGION
            };
            let count = (in_region - position + 1).min(state.last_frame - next + 1);
            let at =
                region * INDEX_REGION_BYTES as u64 + page_number_offset(region, position) as u64;
            let bytes = self.index_bytes(at, count as usize * 4)?;
            for index in 0..count {
                let page = native(&bytes, index as usize * 4);
                if page == 0 {
                    return self.recover();
                }
                self.frames.insert(page, next + index);
            }
            next += count;
        }
        self.state = state;
        Ok(())
    }

    /// Reads the whole log and writes the index anew, as the first connection after a crash
    /// does.
    fn recover(&mut self) -> Result<()> {
        if self.held != LogLock::Writing {
            if cfg!(windows) {
                set(&self.index, WRITE_LOCK, 1, RangeLock::Unlocked)?;
            }
            if !set(&self.index, WRITE_LOCK, 1, RangeLock::Exclusive)? {
                self.held = LogLock::None;
                return Err(SqliteFormatError::Busy);
            }
            self.held = LogLock::Writing;
        }
        if !set(&self.index, RECOVER_LOCK, 1, RangeLock::Exclusive)? {
            return Err(SqliteFormatError::Busy);
        }
        let outcome = self.rebuild_index();
        set(&self.index, RECOVER_LOCK, 1, RangeLock::Unlocked)?;
        outcome
    }

    fn rebuild_index(&mut self) -> Result<()> {
        let page_size = self.page_size;
        let mut bytes = Vec::new();
        if let Some(log) = self.log_file()? {
            log.seek(SeekFrom::Start(0))
                .and_then(|_| log.read_to_end(&mut bytes))
                .map_err(|error| io(&error))?;
        }
        let scan = scan_log(&bytes, page_size);
        self.frames.clear();
        self.index.set_len(0).map_err(|error| io(&error))?;
        for (number, page) in (1u32..).zip(&scan.pages) {
            self.index_frame(number, *page)?;
        }
        self.state = scan.state;
        self.state.change = self.state.change.wrapping_add(1);
        let mut info = [0u8; INDEX_FIRST_PAGE_NUMBER - CHECKPOINT_INFO];
        for reader in 1..READERS {
            let mark = if reader == 1 && scan.state.last_frame > 0 {
                scan.state.last_frame
            } else {
                READ_MARK_NOT_USED
            };
            put_native(&mut info, READ_MARKS - CHECKPOINT_INFO + reader * 4, mark);
        }
        self.write_checkpoint_info(&info)?;
        self.write_header()
    }

    fn write_checkpoint_info(&mut self, info: &[u8]) -> Result<()> {
        write_at(
            &mut self.index,
            CHECKPOINT_INFO as u64,
            &info[..LOCK_BYTES - CHECKPOINT_INFO],
        )?;
        write_at(
            &mut self.index,
            FILE_IN_USE_LOCK,
            &info[FILE_IN_USE_LOCK as usize - CHECKPOINT_INFO..],
        )
    }

    fn index_frame(&mut self, frame: u32, page: u32) -> Result<()> {
        let (region, position) = region_of(frame);
        let base = region * INDEX_REGION_BYTES as u64;
        if position == 1 {
            let from = if region == 0 {
                INDEX_FIRST_PAGE_NUMBER
            } else {
                0
            };
            write_at(
                &mut self.index,
                base + from as u64,
                &vec![0; INDEX_REGION_BYTES - from],
            )?;
        }
        let table = self.index_bytes(base + HASH_START as u64, HASH_SLOTS * 2)?;
        let mut slot = (page.wrapping_mul(HASH_MULTIPLIER) as usize) & (HASH_SLOTS - 1);
        let mut looked = 0;
        while table[slot * 2..slot * 2 + 2] != [0, 0] {
            slot = (slot + 1) & (HASH_SLOTS - 1);
            looked += 1;
            if looked > HASH_SLOTS {
                return Err(damaged("the write-ahead log's index is full"));
            }
        }
        write_at(
            &mut self.index,
            base + page_number_offset(region, position) as u64,
            &page.to_ne_bytes(),
        )?;
        let value =
            u16::try_from(position).map_err(|_| damaged("a log index region overflowed"))?;
        write_at(
            &mut self.index,
            base + HASH_START as u64 + slot as u64 * 2,
            &value.to_ne_bytes(),
        )?;
        self.frames.insert(page, frame);
        Ok(())
    }

    /// Drops the index entries of frames past the last committed one, which a writer that
    /// failed halfway left behind.
    fn forget_uncommitted(&mut self) -> Result<()> {
        if self.state.last_frame == 0 {
            return Ok(());
        }
        let (region, position) = region_of(self.state.last_frame);
        let base = region * INDEX_REGION_BYTES as u64;
        let mut table = self.index_bytes(base + HASH_START as u64, HASH_SLOTS * 2)?;
        let mut changed = false;
        for slot in table.as_chunks_mut::<2>().0 {
            if u32::from(u16::from_ne_bytes(*slot)) > position {
                *slot = [0, 0];
                changed = true;
            }
        }
        if changed {
            write_at(&mut self.index, base + HASH_START as u64, &table)?;
            let from = page_number_offset(region, position + 1);
            write_at(
                &mut self.index,
                base + from as u64,
                &vec![0; HASH_START - from],
            )?;
        }
        Ok(())
    }

    /// The newest committed content of `page` in the log, when the log has it.
    pub(crate) fn page(&mut self, page: u32) -> Result<Option<Vec<u8>>> {
        let Some(&frame) = self.frames.get(&page) else {
            return Ok(None);
        };
        self.frame_content(frame).map(Some)
    }

    fn frame_content(&mut self, frame: u32) -> Result<Vec<u8>> {
        let mut bytes = vec![0; self.page_size];
        let at = self.frame_offset(frame) + WAL_FRAME_HEADER_BYTES as u64;
        let log = self
            .log_file()?
            .ok_or_else(|| damaged("the write-ahead log its index describes is gone"))?;
        read_at(log, at, &mut bytes)?;
        Ok(bytes)
    }

    fn frame_offset(&self, frame: u32) -> u64 {
        WAL_HEADER_BYTES as u64
            + u64::from(frame - 1) * (WAL_FRAME_HEADER_BYTES + self.page_size) as u64
    }

    /// Appends `pages` as one committed transaction that leaves the database `page_count` pages
    /// long, synced when `durable`.
    pub(crate) fn commit(
        &mut self,
        pages: &BTreeMap<u32, Vec<u8>>,
        page_count: u32,
        durable: bool,
    ) -> Result<()> {
        if self.held != LogLock::Writing {
            return Err(SqliteFormatError::Busy);
        }
        if pages.is_empty() {
            return Ok(());
        }
        self.restart_when_copied()?;
        self.forget_uncommitted()?;
        let mut state = self.state;
        let mut bytes = Vec::with_capacity(
            WAL_HEADER_BYTES + pages.len() * (WAL_FRAME_HEADER_BYTES + self.page_size),
        );
        let start = if state.last_frame == 0 {
            state.big_endian = cfg!(target_endian = "big");
            let header = log_header(&state, self.page_size);
            state.checksum = wal_checksum(&header[..24], state.big_endian, (0, 0));
            bytes.extend_from_slice(&header);
            0
        } else {
            self.frame_offset(state.last_frame + 1)
        };
        let last = pages.len() - 1;
        for (position, (number, content)) in pages.iter().enumerate() {
            let mut header = [0u8; WAL_FRAME_HEADER_BYTES];
            header[..4].copy_from_slice(&number.to_be_bytes());
            let size = if position == last { page_count } else { 0 };
            header[4..8].copy_from_slice(&size.to_be_bytes());
            header[8..16].copy_from_slice(&state.salts);
            state.checksum = wal_checksum(&header[..8], state.big_endian, state.checksum);
            state.checksum = wal_checksum(content, state.big_endian, state.checksum);
            header[16..20].copy_from_slice(&state.checksum.0.to_be_bytes());
            header[20..24].copy_from_slice(&state.checksum.1.to_be_bytes());
            bytes.extend_from_slice(&header);
            bytes.extend_from_slice(content);
        }
        let log = self
            .log_file()?
            .ok_or_else(|| damaged("the write-ahead log cannot be created"))?;
        write_at(log, start, &bytes)?;
        if durable {
            log.sync_data().map_err(|error| io(&error))?;
        }
        for number in pages.keys() {
            state.last_frame += 1;
            self.index_frame(state.last_frame, *number)?;
        }
        state.page_count = page_count;
        state.change = state.change.wrapping_add(1);
        self.state = state;
        self.write_header()
    }

    fn restart_when_copied(&mut self) -> Result<()> {
        let last = self.state.last_frame;
        if last == 0 {
            if self.state.salts == [0; 8] {
                self.state.salts = fresh_salts();
            }
            return Ok(());
        }
        let copied = native(&self.index_bytes(CHECKPOINT_INFO as u64, 4)?, 0);
        if copied < last {
            return Ok(());
        }
        let readers = (READERS - 1) as u64;
        if set(
            &self.index,
            FIRST_READ_LOCK + 1,
            readers,
            RangeLock::Exclusive,
        )? {
            let restarted = self.restart();
            set(
                &self.index,
                FIRST_READ_LOCK + 1,
                readers,
                RangeLock::Unlocked,
            )?;
            restarted?;
        }
        Ok(())
    }

    fn restart(&mut self) -> Result<()> {
        let first = u32::from_be_bytes([
            self.state.salts[0],
            self.state.salts[1],
            self.state.salts[2],
            self.state.salts[3],
        ])
        .wrapping_add(1);
        self.state.salts = fresh_salts();
        self.state.salts[..4].copy_from_slice(&first.to_be_bytes());
        self.state.last_frame = 0;
        self.frames.clear();
        let mut info = [0u8; INDEX_FIRST_PAGE_NUMBER - CHECKPOINT_INFO];
        for reader in 2..READERS {
            put_native(
                &mut info,
                READ_MARKS - CHECKPOINT_INFO + reader * 4,
                READ_MARK_NOT_USED,
            );
        }
        self.write_checkpoint_info(&info)?;
        self.write_header()
    }

    /// How many frames the log holds, and how many of them were copied into the file.
    pub(crate) fn progress(&mut self) -> Result<(u32, u32)> {
        let copied = native(&self.index_bytes(CHECKPOINT_INFO as u64, 4)?, 0);
        Ok((self.state.last_frame, copied.min(self.state.last_frame)))
    }

    /// Copies committed frames into the database file as far as no reader needs the old pages.
    /// With `mode` past [`CheckpointMode::Passive`] the caller holds the write lock and the log
    /// starts over once everything is copied.
    pub(crate) fn checkpoint(
        &mut self,
        database: &mut dyn FileAccess,
        mode: CheckpointMode,
    ) -> Result<Checkpoint> {
        if !set(&self.index, CHECKPOINT_LOCK, 1, RangeLock::Exclusive)? {
            return Err(SqliteFormatError::Busy);
        }
        let outcome = self.checkpoint_locked(database, mode);
        set(&self.index, CHECKPOINT_LOCK, 1, RangeLock::Unlocked)?;
        outcome
    }

    fn checkpoint_locked(
        &mut self,
        database: &mut dyn FileAccess,
        mode: CheckpointMode,
    ) -> Result<Checkpoint> {
        let last = self.state.last_frame;
        let (_, mut copied) = self.progress()?;
        let mut safe = last;
        for reader in 1..READERS {
            let mark_at = (READ_MARKS + reader * 4) as u64;
            let mark = native(&self.index_bytes(mark_at, 4)?, 0);
            if safe > mark {
                let lock = FIRST_READ_LOCK + reader as u64;
                if set(&self.index, lock, 1, RangeLock::Exclusive)? {
                    let next = if reader == 1 {
                        safe
                    } else {
                        READ_MARK_NOT_USED
                    };
                    let written = write_at(&mut self.index, mark_at, &next.to_ne_bytes());
                    set(&self.index, lock, 1, RangeLock::Unlocked)?;
                    written?;
                } else {
                    safe = mark;
                }
            }
        }
        let mut busy = safe < last;
        if copied < safe {
            if set(&self.index, FIRST_READ_LOCK, 1, RangeLock::Exclusive)? {
                let done = self.copy_frames(database, copied, safe);
                set(&self.index, FIRST_READ_LOCK, 1, RangeLock::Unlocked)?;
                done?;
                copied = safe;
            } else {
                busy = true;
            }
        }
        if mode >= CheckpointMode::Restart && copied == last && self.held == LogLock::Writing {
            let readers = (READERS - 1) as u64;
            if set(
                &self.index,
                FIRST_READ_LOCK + 1,
                readers,
                RangeLock::Exclusive,
            )? {
                let restarted = self.restart().and_then(|()| {
                    if mode == CheckpointMode::Truncate
                        && let Some(log) = self.log_file()?
                    {
                        log.set_len(0).map_err(|error| io(&error))?;
                    }
                    Ok(())
                });
                set(
                    &self.index,
                    FIRST_READ_LOCK + 1,
                    readers,
                    RangeLock::Unlocked,
                )?;
                restarted?;
                if mode == CheckpointMode::Truncate {
                    return Ok(Checkpoint {
                        busy,
                        frames: 0,
                        copied: 0,
                    });
                }
            } else {
                busy = true;
            }
        }
        Ok(Checkpoint {
            busy: busy && mode > CheckpointMode::Passive,
            frames: last,
            copied,
        })
    }

    fn copy_frames(&mut self, database: &mut dyn FileAccess, copied: u32, safe: u32) -> Result<()> {
        if let Some(log) = self.log_file()? {
            log.sync_data().map_err(|error| io(&error))?;
        }
        write_at(&mut self.index, FILE_IN_USE_LOCK, &safe.to_ne_bytes())?;
        let newest: Vec<(u32, u32)> = if safe == self.state.last_frame {
            self.frames
                .iter()
                .map(|(page, frame)| (*page, *frame))
                .collect()
        } else {
            self.newest_up_to(safe)?.into_iter().collect()
        };
        for (page, frame) in newest {
            if frame <= copied || page > self.state.page_count {
                continue;
            }
            let content = self.frame_content(frame)?;
            database
                .write_all_at(u64::from(page - 1) * self.page_size as u64, &content)
                .map_err(|error| io(&error))?;
        }
        if safe == self.state.last_frame {
            database
                .set_length(u64::from(self.state.page_count) * self.page_size as u64)
                .map_err(|error| io(&error))?;
        }
        database.sync().map_err(|error| io(&error))?;
        write_at(&mut self.index, CHECKPOINT_INFO as u64, &safe.to_ne_bytes())
    }

    fn newest_up_to(&mut self, last: u32) -> Result<BTreeMap<u32, u32>> {
        let mut newest = BTreeMap::new();
        for frame in 1..=last {
            let (region, position) = region_of(frame);
            let at =
                region * INDEX_REGION_BYTES as u64 + page_number_offset(region, position) as u64;
            newest.insert(native(&self.index_bytes(at, 4)?, 0), frame);
        }
        Ok(newest)
    }

    /// Whether this is the only connection to the log; it stays so until it closes.
    pub(crate) fn alone(&mut self) -> Result<bool> {
        if cfg!(windows) {
            set(&self.index, FILE_IN_USE_LOCK, 1, RangeLock::Unlocked)?;
        }
        set(&self.index, FILE_IN_USE_LOCK, 1, RangeLock::Exclusive)
    }

    /// Removes the log and its index, which only the last connection does after copying every
    /// frame.
    pub(crate) fn remove(self) -> Result<()> {
        let Self {
            log,
            log_path,
            index,
            index_path,
            ..
        } = self;
        drop(log);
        drop(index);
        for path in [log_path, index_path] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io(&error)),
            }
        }
        Ok(())
    }
}

/// How far a checkpoint goes, as SQLite's `PRAGMA wal_checkpoint` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckpointMode {
    /// Copies nothing and tells how the log stands.
    Noop,
    /// Copies what it can without waiting for anyone.
    Passive,
    /// Waits for writers, then copies everything readers allow.
    Full,
    /// As `Full`, and the next writer starts the log over.
    Restart,
    /// As `Restart`, and the log is cut to nothing.
    Truncate,
}

/// What a checkpoint did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Checkpoint {
    /// Whether another connection kept it from finishing.
    pub busy: bool,
    /// The frames in the log.
    pub frames: u32,
    /// How many of them are in the database file now.
    pub copied: u32,
}

fn fresh_salts() -> [u8; 8] {
    let mut salts = [0; 8];
    if eggdb_platform::secure_random::fill(&mut salts).is_err() {
        let moment = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |elapsed| elapsed.as_nanos() as u64);
        salts = (moment ^ u64::from(std::process::id()).rotate_left(40)).to_be_bytes();
    }
    salts
}

fn log_header(state: &WalState, page_size: usize) -> [u8; WAL_HEADER_BYTES] {
    let mut header = [0u8; WAL_HEADER_BYTES];
    let magic = if state.big_endian {
        WAL_MAGIC_BIG
    } else {
        WAL_MAGIC_LITTLE
    };
    header[..4].copy_from_slice(&magic.to_be_bytes());
    header[4..8].copy_from_slice(&WAL_VERSION.to_be_bytes());
    header[8..12].copy_from_slice(&(page_size as u32).to_be_bytes());
    header[16..24].copy_from_slice(&state.salts);
    let sums = wal_checksum(&header[..24], state.big_endian, (0, 0));
    header[24..28].copy_from_slice(&sums.0.to_be_bytes());
    header[28..32].copy_from_slice(&sums.1.to_be_bytes());
    header
}

#[derive(Debug, Default)]
struct LogScan {
    state: WalState,
    pages: Vec<u32>,
}

fn scan_log(bytes: &[u8], page_size: usize) -> LogScan {
    let mut scan = LogScan::default();
    let field = |at: usize| u32_at(bytes, at).unwrap_or(0);
    if bytes.len() < WAL_HEADER_BYTES
        || !matches!(field(0), WAL_MAGIC_BIG | WAL_MAGIC_LITTLE)
        || field(8) as usize != page_size
    {
        return scan;
    }
    let big_endian = field(0) == WAL_MAGIC_BIG;
    let mut sums = wal_checksum(&bytes[..24], big_endian, (0, 0));
    if sums != (field(24), field(28)) {
        return scan;
    }
    scan.state.big_endian = big_endian;
    scan.state.salts.copy_from_slice(&bytes[16..24]);
    scan.state.checksum = sums;
    let mut pending = Vec::new();
    for frame in bytes[WAL_HEADER_BYTES..].chunks_exact(WAL_FRAME_HEADER_BYTES + page_size) {
        let (header, content) = frame.split_at(WAL_FRAME_HEADER_BYTES);
        let number = |at: usize| u32_at(header, at).unwrap_or(0);
        sums = wal_checksum(&header[..8], big_endian, sums);
        sums = wal_checksum(content, big_endian, sums);
        if header[8..16] != scan.state.salts || sums != (number(16), number(20)) || number(0) == 0 {
            break;
        }
        pending.push(number(0));
        if number(4) != 0 {
            scan.pages.append(&mut pending);
            scan.state.last_frame = scan.pages.len() as u32;
            scan.state.page_count = number(4);
            scan.state.checksum = sums;
        }
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::FileSystemAccess;

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("eggdb-sqlite-wal-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("data.sqlite");
        std::fs::write(&path, vec![0; 1024]).unwrap();
        path
    }

    fn pages(entries: &[(u32, u8)]) -> BTreeMap<u32, Vec<u8>> {
        entries
            .iter()
            .map(|(page, byte)| (*page, vec![*byte; 512]))
            .collect()
    }

    #[test]
    fn frames_land_in_the_region_and_position_the_index_format_gives() {
        assert_eq!(region_of(1), (0, 1));
        assert_eq!(region_of(4062), (0, 4062));
        assert_eq!(region_of(4063), (1, 1));
        assert_eq!(region_of(4062 + 4096), (1, 4096));
        assert_eq!(region_of(4062 + 4097), (2, 1));
        assert_eq!(page_number_offset(0, 1), 136);
        assert_eq!(page_number_offset(0, 4062), 16_380);
        assert_eq!(page_number_offset(1, 4096), 16_380);
    }

    #[test]
    fn committed_pages_come_back_from_the_log_and_from_an_index_built_anew() {
        let path = scratch("commit");
        let mut log = WriteAheadLog::open(&path, 512, false).unwrap();
        log.begin(true).unwrap();
        log.commit(&pages(&[(1, 7), (2, 8)]), 2, true).unwrap();
        log.commit(&pages(&[(2, 9), (3, 1)]), 3, true).unwrap();
        assert_eq!(log.page(2).unwrap().unwrap(), vec![9; 512]);
        assert_eq!(log.page(4).unwrap(), None);
        let state = log.state();
        assert_eq!((state.last_frame, state.page_count), (4, 3));
        log.end().unwrap();
        drop(log);
        std::fs::write(crate::journal::beside(&path, "-shm"), [0; 200]).unwrap();
        let mut log = WriteAheadLog::open(&path, 512, false).unwrap();
        log.begin(false).unwrap();
        assert_eq!((log.state().last_frame, log.state().page_count), (4, 3));
        assert_eq!(log.state().checksum, state.checksum);
        assert_eq!(log.page(1).unwrap().unwrap(), vec![7; 512]);
        assert_eq!(log.page(3).unwrap().unwrap(), vec![1; 512]);
    }

    #[test]
    fn a_checkpoint_copies_the_newest_pages_and_the_next_write_starts_the_log_over() {
        let path = scratch("checkpoint");
        let mut database = crate::storage::OperatingSystemFiles
            .open(&path, crate::storage::FileRole::Main, false, false)
            .unwrap()
            .unwrap();
        let mut log = WriteAheadLog::open(&path, 512, false).unwrap();
        log.begin(true).unwrap();
        log.commit(&pages(&[(1, 1), (2, 2)]), 2, false).unwrap();
        log.commit(&pages(&[(2, 3), (3, 4)]), 3, false).unwrap();
        let salts = log.state().salts;
        let done = log
            .checkpoint(database.as_mut(), CheckpointMode::Passive)
            .unwrap();
        assert_eq!(
            done,
            Checkpoint {
                busy: false,
                frames: 4,
                copied: 4
            }
        );
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 3 * 512);
        assert_eq!((bytes[0], bytes[512], bytes[1024]), (1, 3, 4));
        log.commit(&pages(&[(1, 5)]), 3, false).unwrap();
        assert_eq!(log.state().last_frame, 1);
        assert_ne!(log.state().salts, salts);
        let done = log
            .checkpoint(database.as_mut(), CheckpointMode::Truncate)
            .unwrap();
        assert_eq!(done, Checkpoint::default());
        assert_eq!(
            std::fs::metadata(crate::journal::beside(&path, "-wal"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(std::fs::read(&path).unwrap()[0], 5);
    }

    #[test]
    fn a_torn_transaction_at_the_end_of_the_log_is_not_read() {
        let path = scratch("torn");
        let mut log = WriteAheadLog::open(&path, 512, false).unwrap();
        log.begin(true).unwrap();
        log.commit(&pages(&[(1, 1)]), 1, false).unwrap();
        log.commit(&pages(&[(1, 2), (2, 2)]), 2, false).unwrap();
        drop(log);
        let log_path = crate::journal::beside(&path, "-wal");
        let mut bytes = std::fs::read(&log_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        let scan = scan_log(&bytes, 512);
        assert_eq!(scan.pages, [1]);
        assert_eq!(scan.state.page_count, 1);
        bytes.truncate(40);
        assert!(scan_log(&bytes, 512).pages.is_empty());
    }
}
