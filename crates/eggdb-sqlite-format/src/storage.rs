//! The files an SQLite database is made of, behind a trait, so a program can keep them somewhere
//! else than in the operating system's file system.

use crate::locks::{FileLocks, LockLevel, is_reserved};
use std::collections::HashMap;
use std::fmt::Debug;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// How strongly a connection holds a database file, as SQLite's locking document names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileHold {
    /// Not at all.
    None,
    /// Beside other readers.
    Shared,
    /// Beside readers, as the one that will write.
    Reserved,
    /// Alone.
    Exclusive,
}

/// What a file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRole {
    /// The database.
    Main,
    /// Its rollback journal.
    Journal,
}

/// One open file.
pub trait FileAccess: Debug + Send {
    /// Fills `bytes` from the file at `at`.
    ///
    /// # Errors
    /// Reading fails, or the file ends before.
    fn read_exact_at(&mut self, at: u64, bytes: &mut [u8]) -> io::Result<()>;

    /// Writes `bytes` at `at`, making the file longer when it must be.
    ///
    /// # Errors
    /// Writing fails.
    fn write_all_at(&mut self, at: u64, bytes: &[u8]) -> io::Result<()>;

    /// The file's length.
    ///
    /// # Errors
    /// The length cannot be read.
    fn length(&mut self) -> io::Result<u64>;

    /// Cuts the file, or makes it longer.
    ///
    /// # Errors
    /// The length cannot be changed.
    fn set_length(&mut self, length: u64) -> io::Result<()>;

    /// Waits until what was written is on the disk.
    ///
    /// # Errors
    /// Syncing fails.
    fn sync(&mut self) -> io::Result<()>;

    /// Raises the hold on the file step by step; `false` when another connection is in the way.
    ///
    /// # Errors
    /// Locking fails.
    fn raise_hold(&mut self, hold: FileHold) -> io::Result<bool>;

    /// Lowers the hold to `Shared` or `None`.
    ///
    /// # Errors
    /// Unlocking fails.
    fn lower_hold(&mut self, hold: FileHold) -> io::Result<()>;

    /// Whether some connection holds the file as the one that will write.
    ///
    /// # Errors
    /// The locks cannot be read.
    fn is_reserved(&mut self) -> io::Result<bool>;

    /// Whether a write-ahead log can be kept beside the file: its index is a file that
    /// connections share.
    fn has_shared_memory(&self) -> bool {
        false
    }
}

/// Where a database's files are.
pub trait FileSystemAccess: Debug + Send + Sync {
    /// Opens a file; `None` when it is not there and `create` is not set.
    ///
    /// # Errors
    /// The file cannot be opened.
    fn open(
        &self,
        path: &Path,
        role: FileRole,
        read_only: bool,
        create: bool,
    ) -> io::Result<Option<Box<dyn FileAccess>>>;

    /// Removes a file; one that is not there is fine.
    ///
    /// # Errors
    /// The file cannot be removed.
    fn remove(&self, path: &Path, sync_directory: bool) -> io::Result<()>;

    /// Whether a file is there.
    fn exists(&self, path: &Path) -> bool;
}

/// The operating system's file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct OperatingSystemFiles;

#[derive(Debug)]
struct OperatingSystemFile {
    file: File,
    locks: FileLocks,
}

fn locking(error: &crate::SqliteFormatError) -> io::Error {
    io::Error::other(error.to_string())
}

fn level_of(hold: FileHold) -> LockLevel {
    match hold {
        FileHold::None => LockLevel::Unlocked,
        FileHold::Shared => LockLevel::Shared,
        FileHold::Reserved => LockLevel::Reserved,
        FileHold::Exclusive => LockLevel::Exclusive,
    }
}

impl FileAccess for OperatingSystemFile {
    fn read_exact_at(&mut self, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read_exact(bytes)
    }

    fn write_all_at(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(at))?;
        self.file.write_all(bytes)
    }

    fn length(&mut self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_length(&mut self, length: u64) -> io::Result<()> {
        self.file.set_len(length)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn raise_hold(&mut self, hold: FileHold) -> io::Result<bool> {
        match self.locks.raise(&self.file, level_of(hold)) {
            Ok(()) => Ok(true),
            Err(crate::SqliteFormatError::Busy) => Ok(false),
            Err(error) => Err(locking(&error)),
        }
    }

    fn lower_hold(&mut self, hold: FileHold) -> io::Result<()> {
        self.locks
            .lower(&self.file, level_of(hold))
            .map_err(|error| locking(&error))
    }

    fn is_reserved(&mut self) -> io::Result<bool> {
        is_reserved(&self.file).map_err(|error| locking(&error))
    }

    fn has_shared_memory(&self) -> bool {
        true
    }
}

impl FileSystemAccess for OperatingSystemFiles {
    fn open(
        &self,
        path: &Path,
        _role: FileRole,
        read_only: bool,
        create: bool,
    ) -> io::Result<Option<Box<dyn FileAccess>>> {
        let opened = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .create(create && !read_only)
            .truncate(false)
            .open(path);
        match opened {
            Ok(file) => Ok(Some(Box::new(OperatingSystemFile {
                file,
                locks: FileLocks::new(),
            }))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn remove(&self, path: &Path, sync_directory: bool) -> io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        if sync_directory
            && let Some(directory) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            && let Ok(handle) = File::open(directory)
        {
            let _ = handle.sync_all();
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Files in memory that one database at a time uses, for an SQLite database that is never
/// written to disk.
#[derive(Debug, Default)]
pub struct MemoryFiles {
    files: Mutex<HashMap<PathBuf, SharedBytes>>,
}

type SharedBytes = Arc<Mutex<Vec<u8>>>;

#[derive(Debug)]
struct MemoryFile {
    bytes: SharedBytes,
}

fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MemoryFiles {
    /// Files in memory of which one, at `path`, holds `bytes`.
    #[must_use]
    pub fn with_file(path: &Path, bytes: Vec<u8>) -> Self {
        let file = Arc::new(Mutex::new(bytes));
        Self {
            files: Mutex::new(HashMap::from([(path.to_owned(), file)])),
        }
    }
}

impl MemoryFile {
    fn place(at: u64, length: usize) -> io::Result<std::ops::Range<usize>> {
        let start = usize::try_from(at).map_err(io::Error::other)?;
        let end = start
            .checked_add(length)
            .ok_or_else(|| io::Error::other("the file is too long for memory"))?;
        Ok(start..end)
    }
}

impl FileAccess for MemoryFile {
    fn read_exact_at(&mut self, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        let place = Self::place(at, bytes.len())?;
        let held = locked(&self.bytes);
        let found = held
            .get(place)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        bytes.copy_from_slice(found);
        Ok(())
    }

    fn write_all_at(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        let place = Self::place(at, bytes.len())?;
        let mut held = locked(&self.bytes);
        if held.len() < place.end {
            held.resize(place.end, 0);
        }
        held[place].copy_from_slice(bytes);
        Ok(())
    }

    fn length(&mut self) -> io::Result<u64> {
        Ok(locked(&self.bytes).len() as u64)
    }

    fn set_length(&mut self, length: u64) -> io::Result<()> {
        let length = usize::try_from(length).map_err(io::Error::other)?;
        locked(&self.bytes).resize(length, 0);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn raise_hold(&mut self, _hold: FileHold) -> io::Result<bool> {
        Ok(true)
    }

    fn lower_hold(&mut self, _hold: FileHold) -> io::Result<()> {
        Ok(())
    }

    fn is_reserved(&mut self) -> io::Result<bool> {
        Ok(false)
    }
}

impl FileSystemAccess for MemoryFiles {
    fn open(
        &self,
        path: &Path,
        _role: FileRole,
        _read_only: bool,
        create: bool,
    ) -> io::Result<Option<Box<dyn FileAccess>>> {
        let mut files = locked(&self.files);
        if create && !files.contains_key(path) {
            files.insert(path.to_owned(), SharedBytes::default());
        }
        Ok(files.get(path).map(|bytes| {
            let bytes = Arc::clone(bytes);
            Box::new(MemoryFile { bytes }) as Box<dyn FileAccess>
        }))
    }

    fn remove(&self, path: &Path, _sync_directory: bool) -> io::Result<()> {
        locked(&self.files).remove(path);
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        locked(&self.files).contains_key(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AutoVacuum, FileShape, OpenSettings, SqliteDatabase};

    #[test]
    fn a_database_in_memory_keeps_its_commits_and_leaves_no_journal() {
        let path = Path::new("memory");
        let files: Arc<dyn FileSystemAccess> = Arc::new(MemoryFiles::default());
        let settings = OpenSettings {
            read_only: false,
            durable: true,
        };
        let mut database = SqliteDatabase::create_in(
            Arc::clone(&files),
            path,
            FileShape::default(),
            AutoVacuum::None,
            settings,
        )
        .unwrap();
        database.begin_write().unwrap();
        database.set_schema_version(7).unwrap();
        database.commit().unwrap();
        drop(database);
        assert!(!files.exists(Path::new("memory-journal")));
        let mut again = SqliteDatabase::open_in(files, path, settings).unwrap();
        again.begin_read().unwrap();
        assert_eq!(again.schema_version().unwrap(), 7);
    }
}
