use crate::{Result, SqliteFormatError};
use eggdb_platform::range_lock::{RangeLock, is_range_locked, lock_range};
use std::fs::File;

/// The byte SQLite's locks start at; the page holding it is never used.
pub(crate) const PENDING_BYTE: u64 = 0x4000_0000;
const RESERVED_BYTE: u64 = PENDING_BYTE + 1;
const SHARED_FIRST: u64 = PENDING_BYTE + 2;
const SHARED_BYTES: u64 = 510;

/// How strongly a connection holds an SQLite file, as SQLite's locking document names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LockLevel {
    Unlocked,
    Shared,
    Reserved,
    Exclusive,
}

fn failed(error: &std::io::Error) -> SqliteFormatError {
    SqliteFormatError::Io(format!("cannot lock the file: {error}"))
}

pub(crate) fn set(file: &File, start: u64, length: u64, lock: RangeLock) -> Result<bool> {
    lock_range(file, start, length, lock).map_err(|error| failed(&error))
}

/// The locks one connection holds on the main file.
#[derive(Debug)]
pub(crate) struct FileLocks {
    level: LockLevel,
    pending: bool,
}

impl FileLocks {
    pub(crate) fn new() -> Self {
        Self {
            level: LockLevel::Unlocked,
            pending: false,
        }
    }

    pub(crate) fn level(&self) -> LockLevel {
        self.level
    }

    /// Raises the lock to `level`, one step after another.
    pub(crate) fn raise(&mut self, file: &File, level: LockLevel) -> Result<()> {
        if self.level == LockLevel::Unlocked && level > LockLevel::Unlocked {
            if !set(file, PENDING_BYTE, 1, RangeLock::Shared)? {
                return Err(SqliteFormatError::Busy);
            }
            let shared = set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Shared);
            set(file, PENDING_BYTE, 1, RangeLock::Unlocked)?;
            if !shared? {
                return Err(SqliteFormatError::Busy);
            }
            self.level = LockLevel::Shared;
        }
        if self.level == LockLevel::Shared && level > LockLevel::Shared {
            if !set(file, RESERVED_BYTE, 1, RangeLock::Exclusive)? {
                return Err(SqliteFormatError::Busy);
            }
            self.level = LockLevel::Reserved;
        }
        if self.level == LockLevel::Reserved && level == LockLevel::Exclusive {
            if !self.pending && !set(file, PENDING_BYTE, 1, RangeLock::Exclusive)? {
                return Err(SqliteFormatError::Busy);
            }
            self.pending = true;
            if cfg!(windows) {
                set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Unlocked)?;
            }
            if !set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Exclusive)? {
                if cfg!(windows) && !set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Shared)? {
                    self.level = LockLevel::Unlocked;
                }
                return Err(SqliteFormatError::Busy);
            }
            self.level = LockLevel::Exclusive;
        }
        Ok(())
    }

    /// Lowers the lock to `Shared` or `Unlocked`.
    pub(crate) fn lower(&mut self, file: &File, level: LockLevel) -> Result<()> {
        if self.level <= level && !self.pending {
            return Ok(());
        }
        if self.level > LockLevel::Shared || self.pending {
            if self.level == LockLevel::Exclusive && level == LockLevel::Shared {
                if cfg!(windows) {
                    set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Unlocked)?;
                }
                set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Shared)?;
            }
            set(file, PENDING_BYTE, 1, RangeLock::Unlocked)?;
            self.pending = false;
            set(file, RESERVED_BYTE, 1, RangeLock::Unlocked)?;
            self.level = self.level.min(LockLevel::Shared);
        }
        if level == LockLevel::Unlocked {
            set(file, SHARED_FIRST, SHARED_BYTES, RangeLock::Unlocked)?;
            self.level = LockLevel::Unlocked;
        }
        Ok(())
    }
}

/// Whether another connection is writing: it holds the reserved lock.
pub(crate) fn is_reserved(file: &File) -> Result<bool> {
    is_range_locked(file, RESERVED_BYTE, 1).map_err(|error| failed(&error))
}
