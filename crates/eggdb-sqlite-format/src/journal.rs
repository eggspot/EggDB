//! SQLite's rollback journal: the old pages a commit is about to overwrite, kept in a file
//! beside the database until the new ones are safe (D1309).

use crate::pager::{CHANGE_COUNTER, JournalMode};
use crate::wal::{read_at, write_at};
use crate::{HEADER_BYTES, SqliteFormatError, is_sqlite, u32_at};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
const SECTOR_BYTES: usize = 512;
const HEADER_FIELDS_BYTES: usize = 28;
const RECORD_COUNT: usize = 8;
const UNKNOWN_RECORD_COUNT: u32 = u32::MAX;
const LONGEST_SUPER_NAME: u32 = 4096;

type Result<T> = std::result::Result<T, SqliteFormatError>;

fn io(error: &std::io::Error) -> SqliteFormatError {
    SqliteFormatError::Io(error.to_string())
}

pub(crate) fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn page_checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut sum = nonce;
    let mut at = page.len().saturating_sub(200);
    while at > 0 {
        sum = sum.wrapping_add(u32::from(page[at]));
        at = at.saturating_sub(200);
    }
    sum
}

fn nonce() -> u32 {
    let mut bytes = [0; 4];
    if eggdb_platform::secure_random::fill(&mut bytes).is_ok() {
        return u32::from_be_bytes(bytes);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    nanos ^ std::process::id().rotate_left(16)
}

fn sync_directory_of(path: &Path) {
    if let Some(directory) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Ok(handle) = File::open(directory)
    {
        let _ = handle.sync_all();
    }
}

/// The file change counter in the header of the SQLite file at `path`, which SQLite raises
/// at every commit in rollback journal mode.
///
/// # Errors
/// The file cannot be read, or is not an SQLite file.
pub fn change_counter(path: &Path) -> Result<u32> {
    let mut header = [0u8; HEADER_BYTES];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|error| io(&error))?;
    if !is_sqlite(&header) {
        return Err(SqliteFormatError::NotSqlite);
    }
    u32_at(&header, CHANGE_COUNTER)
}

/// The journal of one commit while it is written.
#[derive(Debug)]
pub(crate) struct JournalWriter {
    file: File,
    path: PathBuf,
    nonce: u32,
    records: u32,
    bytes: Vec<u8>,
    written: u64,
    durable: bool,
}

const BUFFERED_BYTES: usize = 1 << 20;

impl JournalWriter {
    pub(crate) fn create(
        database: &Path,
        page_size: usize,
        original_pages: u32,
        durable: bool,
    ) -> Result<Self> {
        let path = beside(database, "-journal");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|error| io(&error))?;
        let nonce = nonce();
        let mut bytes = vec![0u8; SECTOR_BYTES];
        bytes[..8].copy_from_slice(&JOURNAL_MAGIC);
        for (at, value) in [
            (12, nonce),
            (16, original_pages),
            (20, SECTOR_BYTES as u32),
            (24, page_size as u32),
        ] {
            bytes[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
        }
        Ok(Self {
            file,
            path,
            nonce,
            records: 0,
            bytes,
            written: 0,
            durable,
        })
    }

    fn flush(&mut self) -> Result<()> {
        write_at(&mut self.file, self.written, &self.bytes)?;
        self.written += self.bytes.len() as u64;
        self.bytes.clear();
        Ok(())
    }

    pub(crate) fn keep(&mut self, number: u32, page: &[u8]) -> Result<()> {
        self.bytes.extend_from_slice(&number.to_be_bytes());
        self.bytes.extend_from_slice(page);
        self.bytes
            .extend_from_slice(&page_checksum(self.nonce, page).to_be_bytes());
        self.records += 1;
        if self.bytes.len() >= BUFFERED_BYTES {
            self.flush()
        } else {
            Ok(())
        }
    }

    /// Makes the journal hot: from here on a crash rolls the database back.
    pub(crate) fn finish(&mut self) -> Result<()> {
        self.flush()?;
        if self.durable {
            self.file.sync_all().map_err(|error| io(&error))?;
        }
        write_at(
            &mut self.file,
            RECORD_COUNT as u64,
            &self.records.to_be_bytes(),
        )?;
        if self.durable {
            self.file.sync_all().map_err(|error| io(&error))?;
            sync_directory_of(&self.path);
        }
        Ok(())
    }

    /// Commits: the journal is no longer hot.
    pub(crate) fn commit(mut self, mode: JournalMode) -> Result<()> {
        match mode {
            JournalMode::Truncate => self.file.set_len(0).map_err(|error| io(&error))?,
            JournalMode::Persist => write_at(&mut self.file, 0, &[0; HEADER_FIELDS_BYTES])?,
            JournalMode::Delete | JournalMode::Wal => {
                drop(self.file);
                std::fs::remove_file(&self.path).map_err(|error| io(&error))?;
                if self.durable {
                    sync_directory_of(&self.path);
                }
                return Ok(());
            }
        }
        if self.durable {
            self.file.sync_all().map_err(|error| io(&error))?;
        }
        Ok(())
    }
}

/// A journal an interrupted commit left beside a database.
#[derive(Debug)]
pub(crate) struct HotJournal {
    file: File,
    path: PathBuf,
    bytes: u64,
    records: u32,
    nonce: u32,
    original_pages: u32,
    sector_bytes: u64,
    page_size: usize,
}

impl HotJournal {
    /// The journal beside `database`, when there is one to roll back.
    pub(crate) fn beside(database: &Path) -> Result<Option<Self>> {
        let path = beside(database, "-journal");
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(&error)),
        };
        let bytes = file.metadata().map_err(|error| io(&error))?.len();
        if bytes < HEADER_FIELDS_BYTES as u64 {
            return Ok(None);
        }
        let mut header = [0u8; HEADER_FIELDS_BYTES];
        read_at(&mut file, 0, &mut header)?;
        let sector_bytes = u32_at(&header, 20)?;
        let page_size = u32_at(&header, 24)?;
        let records = u32_at(&header, RECORD_COUNT)?;
        if header[..8] != JOURNAL_MAGIC
            || records == 0
            || !(32..=65_536).contains(&sector_bytes)
            || !sector_bytes.is_power_of_two()
            || !(512..=65_536).contains(&page_size)
            || !page_size.is_power_of_two()
        {
            return Ok(None);
        }
        let journal = Self {
            nonce: u32_at(&header, 12)?,
            original_pages: u32_at(&header, 16)?,
            sector_bytes: u64::from(sector_bytes),
            page_size: page_size as usize,
            file,
            path,
            bytes,
            records,
        };
        journal.unless_committed()
    }

    fn unless_committed(mut self) -> Result<Option<Self>> {
        if self.bytes < 16 {
            return Ok(Some(self));
        }
        let mut tail = [0u8; 16];
        read_at(&mut self.file, self.bytes - 16, &mut tail)?;
        let length = u32_at(&tail, 0)?;
        if tail[8..] != JOURNAL_MAGIC
            || length == 0
            || length > LONGEST_SUPER_NAME
            || u64::from(length) + 16 > self.bytes
        {
            return Ok(Some(self));
        }
        let mut name = vec![0; length as usize];
        read_at(
            &mut self.file,
            self.bytes - 16 - u64::from(length),
            &mut name,
        )?;
        let sum = name
            .iter()
            .fold(0u32, |sum, byte| sum.wrapping_add(u32::from(*byte)));
        let committed = sum == u32_at(&tail, 4)?
            && String::from_utf8(name).is_ok_and(|name| !Path::new(&name).exists());
        Ok((!committed).then_some(self))
    }

    /// Writes the kept pages back into `database`, cuts it to its old size and deletes the
    /// journal. A record whose checksum fails was never followed by a write to the database, so
    /// the rest is left alone.
    pub(crate) fn restore(mut self, database: &mut File) -> Result<()> {
        let page_size = self.page_size as u64;
        let mut record = vec![0u8; self.page_size + 8];
        let mut at = self.sector_bytes;
        let mut applied = 0u32;
        while (self.records == UNKNOWN_RECORD_COUNT || applied < self.records)
            && at + record.len() as u64 <= self.bytes
        {
            read_at(&mut self.file, at, &mut record)?;
            let number = u32_at(&record, 0)?;
            let page = &record[4..4 + self.page_size];
            if number == 0
                || u32_at(&record, 4 + self.page_size)? != page_checksum(self.nonce, page)
            {
                break;
            }
            if number <= self.original_pages {
                write_at(database, u64::from(number - 1) * page_size, page)?;
            }
            applied = applied.saturating_add(1);
            at += record.len() as u64;
        }
        database
            .set_len(u64::from(self.original_pages) * page_size)
            .and_then(|()| database.flush())
            .and_then(|()| database.sync_all())
            .map_err(|error| io(&error))?;
        drop(self.file);
        std::fs::remove_file(&self.path).map_err(|error| io(&error))?;
        sync_directory_of(&self.path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "eggdb-sqlite-journal-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("data.sqlite")
    }

    #[test]
    fn a_finished_journal_puts_the_old_pages_and_the_old_size_back() {
        let path = scratch("restore");
        let old: Vec<u8> = [vec![1u8; 512], vec![2u8; 512]].concat();
        let mut journal = JournalWriter::create(&path, 512, 2, false).unwrap();
        journal.keep(1, &old[..512]).unwrap();
        journal.keep(2, &old[512..]).unwrap();
        assert!(HotJournal::beside(&path).unwrap().is_none());
        journal.finish().unwrap();
        std::fs::write(&path, vec![9u8; 1536]).unwrap();
        let mut database = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        HotJournal::beside(&path)
            .unwrap()
            .unwrap()
            .restore(&mut database)
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert!(!beside(&path, "-journal").exists());
    }

    #[test]
    fn a_committed_journal_is_not_hot_in_any_mode() {
        let path = scratch("commit");
        for mode in [
            JournalMode::Delete,
            JournalMode::Truncate,
            JournalMode::Persist,
        ] {
            let mut journal = JournalWriter::create(&path, 512, 1, false).unwrap();
            journal.keep(1, &[0; 512]).unwrap();
            journal.finish().unwrap();
            journal.commit(mode).unwrap();
            assert!(HotJournal::beside(&path).unwrap().is_none(), "{mode:?}");
            assert_eq!(
                beside(&path, "-journal").exists(),
                mode != JournalMode::Delete
            );
        }
    }

    #[test]
    fn a_journal_whose_super_journal_is_gone_belongs_to_a_finished_commit() {
        let path = scratch("super");
        let mut journal = JournalWriter::create(&path, 512, 1, false).unwrap();
        journal.keep(1, &[0; 512]).unwrap();
        journal.finish().unwrap();
        drop(journal);
        let journal_path = beside(&path, "-journal");
        let mut bytes = std::fs::read(&journal_path).unwrap();
        let name = beside(&path, "-gone").to_string_lossy().into_owned();
        let sum: u32 = name.bytes().map(u32::from).sum();
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(&(name.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&sum.to_be_bytes());
        bytes.extend_from_slice(&JOURNAL_MAGIC);
        std::fs::write(&journal_path, bytes).unwrap();
        assert!(HotJournal::beside(&path).unwrap().is_none());
    }

    #[test]
    fn checksums_add_every_two_hundredth_byte_from_the_end() {
        let mut page = vec![0u8; 512];
        page[312] = 3;
        page[112] = 4;
        page[0] = 100;
        assert_eq!(page_checksum(10, &page), 17);
    }
}
