//! Copying a live SQLite file to another machine page by page, sending only the pages that
//! differ, as `sqlite3_rsync` does. Both sides talk over any two byte streams, such as a
//! remote command's input and output. The conversation is this crate's own.

use crate::pager::{AutoVacuum, OpenSettings, SqliteDatabase};
use crate::writer::FileShape;
use crate::{HEADER_BYTES, Result, SqliteFormatError, damaged};
use eggdb_crypto::sha256;
use std::io::{Read, Write};
use std::path::Path;

const GREETING: &[u8; 8] = b"EGGPAGE1";
const HASH_BYTES: usize = 16;
const PAGES_PER_GROUP: u32 = 256;
const MOST_PAGE_SIZE: u32 = 65_536;

/// Which side of a copy failed to follow the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopySide {
    /// The side whose file is copied.
    Origin,
    /// The side that receives the copy.
    Replica,
}

/// What a copy sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PageCopy {
    /// The pages of the file.
    pub pages: u32,
    /// How many of them differed and were sent.
    pub sent: u32,
}

type PageHash = [u8; HASH_BYTES];

fn io(error: &std::io::Error) -> SqliteFormatError {
    SqliteFormatError::Io(error.to_string())
}

fn confused(side: CopySide) -> SqliteFormatError {
    SqliteFormatError::Io(match side {
        CopySide::Origin => {
            "the side that holds the file does not speak this copy protocol".to_owned()
        }
        CopySide::Replica => {
            "the side that receives the copy does not speak this copy protocol".to_owned()
        }
    })
}

fn hash_of(bytes: &[u8]) -> PageHash {
    let whole = sha256(bytes);
    std::array::from_fn(|at| whole[at])
}

fn send_number(out: &mut impl Write, number: u32) -> Result<()> {
    out.write_all(&number.to_be_bytes())
        .map_err(|error| io(&error))
}

fn receive_number(input: &mut impl Read) -> Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes).map_err(|error| io(&error))?;
    Ok(u32::from_be_bytes(bytes))
}

fn receive_hash(input: &mut impl Read) -> Result<PageHash> {
    let mut hash = [0; HASH_BYTES];
    input.read_exact(&mut hash).map_err(|error| io(&error))?;
    Ok(hash)
}

fn group_range(group: u32, pages: u32) -> std::ops::RangeInclusive<u32> {
    let first = group * PAGES_PER_GROUP + 1;
    first..=pages.min(first + PAGES_PER_GROUP - 1)
}

/// A page as both sides compare it: page 1 without the journal mode, which each file keeps.
fn compared(database: &mut SqliteDatabase, number: u32) -> Result<Vec<u8>> {
    if number == database.lock_page() {
        return Ok(vec![0; database.page_size()]);
    }
    let mut page = database.page(number)?.as_ref().clone();
    if number == 1 {
        page[18..20].fill(1);
    }
    Ok(page)
}

fn page_hashes(
    database: &mut SqliteDatabase,
    pages: std::ops::RangeInclusive<u32>,
) -> Result<Vec<PageHash>> {
    pages
        .map(|number| Ok(hash_of(&compared(database, number)?)))
        .collect()
}

/// The origin's side: sends the file at `path`, as one read transaction sees it, to the replica
/// at the other end of the streams.
///
/// # Errors
/// The file cannot be read, the other side breaks the conversation, or a stream fails.
pub fn serve_page_copy(path: &Path, mut input: impl Read, mut out: impl Write) -> Result<PageCopy> {
    let mut origin = SqliteDatabase::open(
        path,
        OpenSettings {
            read_only: true,
            durable: true,
        },
    )?;
    origin.begin_read()?;
    let pages = origin.page_count();
    out.write_all(GREETING).map_err(|error| io(&error))?;
    send_number(&mut out, origin.page_size() as u32)?;
    send_number(&mut out, pages)?;
    out.flush().map_err(|error| io(&error))?;
    let held = receive_number(&mut input)?;
    if held > pages {
        return Err(confused(CopySide::Replica));
    }
    let mut differing = Vec::new();
    for group in 0..held.div_ceil(PAGES_PER_GROUP) {
        let theirs = receive_hash(&mut input)?;
        let ours = page_hashes(&mut origin, group_range(group, held))?.concat();
        if hash_of(&ours) != theirs {
            differing.push(group);
        }
    }
    send_number(&mut out, differing.len() as u32)?;
    for group in &differing {
        send_number(&mut out, *group)?;
    }
    out.flush().map_err(|error| io(&error))?;
    let mut wanted = Vec::new();
    for group in differing {
        for number in group_range(group, held) {
            let theirs = receive_hash(&mut input)?;
            if hash_of(&compared(&mut origin, number)?) != theirs {
                wanted.push(number);
            }
        }
    }
    wanted.extend(held + 1..=pages);
    for number in &wanted {
        send_number(&mut out, *number)?;
        let page = compared(&mut origin, *number)?;
        out.write_all(&page).map_err(|error| io(&error))?;
    }
    send_number(&mut out, 0)?;
    out.flush().map_err(|error| io(&error))?;
    origin.end()?;
    Ok(PageCopy {
        pages,
        sent: wanted.len() as u32,
    })
}

/// The replica's side: makes the SQLite file at `path` the origin's, creating it when it is
/// absent, in one transaction, so its readers see the old file or the whole new one.
///
/// # Errors
/// The other side breaks the conversation, a stream fails, or the file cannot be written.
pub fn take_page_copy(path: &Path, mut input: impl Read, mut out: impl Write) -> Result<PageCopy> {
    let mut greeting = [0; 8];
    input
        .read_exact(&mut greeting)
        .map_err(|error| io(&error))?;
    let page_size = receive_number(&mut input)?;
    let pages = receive_number(&mut input)?;
    if &greeting != GREETING
        || pages == 0
        || !(512..=MOST_PAGE_SIZE).contains(&page_size)
        || !page_size.is_power_of_two()
    {
        return Err(confused(CopySide::Origin));
    }
    let page_size = page_size as usize;
    let settings = OpenSettings::default();
    let is_new = std::fs::metadata(path).map_or(true, |metadata| metadata.len() == 0);
    let mut replica = if is_new {
        let shape = FileShape {
            page_size,
            ..FileShape::default()
        };
        SqliteDatabase::create(path, shape, AutoVacuum::None, settings)?
    } else {
        SqliteDatabase::open(path, settings)?
    };
    if replica.page_size() != page_size {
        return Err(SqliteFormatError::Unsupported(format!(
            "a copy with pages of {page_size} bytes onto a file with pages of {} bytes",
            replica.page_size()
        )));
    }
    replica.begin_write()?;
    let held = if is_new {
        0
    } else {
        replica.page_count().min(pages)
    };
    send_number(&mut out, held)?;
    for group in 0..held.div_ceil(PAGES_PER_GROUP) {
        let hashes = page_hashes(&mut replica, group_range(group, held))?.concat();
        out.write_all(&hash_of(&hashes))
            .map_err(|error| io(&error))?;
    }
    out.flush().map_err(|error| io(&error))?;
    let count = receive_number(&mut input)?;
    if count > held.div_ceil(PAGES_PER_GROUP) {
        return Err(confused(CopySide::Origin));
    }
    let mut groups = Vec::with_capacity(count as usize);
    for _ in 0..count {
        groups.push(receive_number(&mut input)?);
    }
    for group in groups {
        if group >= held.div_ceil(PAGES_PER_GROUP) {
            return Err(confused(CopySide::Origin));
        }
        for hash in page_hashes(&mut replica, group_range(group, held))? {
            out.write_all(&hash).map_err(|error| io(&error))?;
        }
    }
    out.flush().map_err(|error| io(&error))?;
    let mut sent = 0;
    loop {
        let number = receive_number(&mut input)?;
        if number == 0 {
            break;
        }
        if number > pages {
            return Err(confused(CopySide::Origin));
        }
        let mut page = vec![0; page_size];
        input.read_exact(&mut page).map_err(|error| io(&error))?;
        replica.overwrite_page(number, page)?;
        sent += 1;
    }
    replica.resize(pages)?;
    replica.commit()?;
    Ok(PageCopy { pages, sent })
}

impl SqliteDatabase {
    fn overwrite_page(&mut self, number: u32, mut page: Vec<u8>) -> Result<()> {
        if number == 1 {
            let kept = self.page(1)?;
            page.get_mut(18..20)
                .ok_or_else(|| damaged("a page is cut short"))?
                .copy_from_slice(&kept[18..20]);
        }
        self.page_count = self.page_count.max(number);
        self.dirty.insert(number, page);
        Ok(())
    }

    fn resize(&mut self, pages: u32) -> Result<()> {
        if self.page_count < pages {
            return Err(damaged("the copy misses pages"));
        }
        self.page_count = pages;
        self.dirty.retain(|number, _| *number <= pages);
        Ok(())
    }

    /// The first 100 bytes of the file as this transaction sees them.
    ///
    /// # Errors
    /// Reading fails.
    pub fn header(&mut self) -> Result<[u8; HEADER_BYTES]> {
        let page = self.page(1)?;
        let mut header = [0; HEADER_BYTES];
        header.copy_from_slice(&page[..HEADER_BYTES]);
        Ok(header)
    }

    /// Stores `content` as page `number` as it is, for tools that repair a file
    /// (`sqlite_dbpage`).
    ///
    /// # Errors
    /// No write transaction is open, or the content is not one page long.
    pub fn put_page(&mut self, number: u32, content: Vec<u8>) -> Result<()> {
        if !self.is_writing() {
            return Err(SqliteFormatError::ReadOnly);
        }
        if content.len() != self.page_size() || number == 0 || number > self.page_count + 1 {
            return Err(damaged(
                "a page of another size or past the end of the file",
            ));
        }
        self.page_count = self.page_count.max(number);
        self.dirty.insert(number, content);
        Ok(())
    }
}
