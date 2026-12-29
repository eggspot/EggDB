//! Reads database files in SQLite's file format, version 3, as SQLite's published "Database File
//! Format" description lays them out: the 100-byte header, table b-tree pages, records and their
//! serial types, overflow pages, the `sqlite_schema` table, and the pages of a write-ahead log up
//! to its last commit. Every length, offset and page number read from the file is checked
//! before it is used, and every walk is bounded, so a hostile file is an error, never a panic or
//! a hang. Text in UTF-8, UTF-16LE and UTF-16BE databases is decoded, and `WITHOUT ROWID`
//! tables, whose rows live in index b-trees, are read through [`SqliteFile::without_rowid_rows`].
//! [`write_database`] writes a whole new file: table and index b-trees, records and
//! overflow pages. [`SqliteDatabase`] edits a file in place beside SQLite's own connections to
//! it: it takes the same locks, commits through the same rollback journal or write-ahead log
//! and its `-shm` index, and keeps the free list and the auto-vacuum pointers right. It also
//! checks a file's structure, tells how its pages are used, and [`recover_rows`] reads what a
//! damaged file still holds.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;

const MAGIC: &[u8; 16] = b"SQLite format 3\0";
const HEADER_BYTES: usize = 100;
const WAL_MAGIC_LITTLE: u32 = 0x377f_0682;
const WAL_MAGIC_BIG: u32 = 0x377f_0683;
const WAL_HEADER_BYTES: usize = 32;
const WAL_FRAME_HEADER_BYTES: usize = 24;
const TABLE_LEAF: u8 = 13;
const TABLE_INTERIOR: u8 = 5;
const INDEX_LEAF: u8 = 10;
const INDEX_INTERIOR: u8 = 2;
const MOST_DEPTH: usize = 64;
const MOST_FILE_BYTES: u64 = 1 << 40;

/// Why a file could not be read as an SQLite database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqliteFormatError {
    /// The file could not be read.
    Io(String),
    /// The file does not start with SQLite's header.
    NotSqlite,
    /// The file uses a part of the format this reader does not read yet.
    Unsupported(String),
    /// The file breaks the format.
    Damaged(String),
    /// Another program holds a lock on the file that this needs.
    Busy,
    /// The file was opened read-only, or no write transaction is open.
    ReadOnly,
}

impl fmt::Display for SqliteFormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "{message}"),
            Self::NotSqlite => formatter.write_str("the file is not an SQLite database"),
            Self::Unsupported(what) => write!(formatter, "{what} is not read yet"),
            Self::Damaged(problem) => write!(formatter, "the SQLite file is damaged: {problem}"),
            Self::Busy => formatter.write_str("database is locked"),
            Self::ReadOnly => formatter.write_str("attempt to write a readonly database"),
        }
    }
}

impl std::error::Error for SqliteFormatError {}

type Result<T> = std::result::Result<T, SqliteFormatError>;

fn damaged(problem: impl Into<String>) -> SqliteFormatError {
    SqliteFormatError::Damaged(problem.into())
}

/// A value of an SQLite record.
#[derive(Debug, Clone, PartialEq)]
pub enum SqliteValue {
    /// NULL.
    Null,
    /// An integer.
    Integer(i64),
    /// A floating-point number.
    Real(f64),
    /// Text, decoded as UTF-8.
    Text(String),
    /// A blob.
    Blob(Vec<u8>),
}

/// One row of the `sqlite_schema` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaEntry {
    /// `table`, `index`, `view` or `trigger`.
    pub kind: String,
    /// The object's name.
    pub name: String,
    /// The table it belongs to.
    pub table: String,
    /// Its root page, 0 for views and triggers.
    pub root_page: u32,
    /// The `CREATE` statement, absent for indexes SQLite makes by itself.
    pub sql: Option<String>,
}

/// How a database file stores text, from its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// UTF-8.
    Utf8,
    /// UTF-16, little-endian.
    Utf16Le,
    /// UTF-16, big-endian.
    Utf16Be,
}

/// One row of a table: its rowid and its record's values.
#[derive(Debug, Clone, PartialEq)]
pub struct SqliteRow {
    /// The rowid, 0 for a row of a `WITHOUT ROWID` table.
    pub rowid: i64,
    /// The record's values, in column order.
    pub values: Vec<SqliteValue>,
}

/// An SQLite database file read whole into memory, with its write-ahead log's committed pages
/// laid over it.
#[derive(Debug)]
pub struct SqliteFile {
    bytes: Vec<u8>,
    page_size: usize,
    usable: usize,
    page_count: u32,
    encoding: TextEncoding,
    wal_pages: HashMap<u32, Vec<u8>>,
    read_budget: Cell<usize>,
}

struct IndexWalk {
    visited: HashSet<u32>,
    overflow_pages: HashSet<u32>,
    records: Vec<Vec<SqliteValue>>,
}

struct TableWalk {
    visited: HashSet<u32>,
    overflow_pages: HashSet<u32>,
    rows: Vec<SqliteRow>,
}

/// Whether `bytes` start with SQLite's header.
pub fn is_sqlite(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    let slice = bytes
        .get(at..at + 2)
        .ok_or_else(|| damaged("a page is cut short"))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| damaged("a page is cut short"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    for index in 0..9 {
        let byte = *bytes
            .get(*at)
            .ok_or_else(|| damaged("a varint runs past its page"))?;
        *at += 1;
        if index == 8 {
            return Ok((value << 8) | u64::from(byte));
        }
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Ok(value)
}

fn wal_checksum(words: &[u8], big_endian: bool, mut sums: (u32, u32)) -> (u32, u32) {
    for pair in words.as_chunks::<8>().0 {
        let word = |bytes: &[u8]| {
            let array = [bytes[0], bytes[1], bytes[2], bytes[3]];
            if big_endian {
                u32::from_be_bytes(array)
            } else {
                u32::from_le_bytes(array)
            }
        };
        sums.0 = sums.0.wrapping_add(word(&pair[..4]).wrapping_add(sums.1));
        sums.1 = sums.1.wrapping_add(word(&pair[4..]).wrapping_add(sums.0));
    }
    sums
}

type LoggedPages = (HashMap<u32, Vec<u8>>, Option<u32>);

fn read_wal(bytes: &[u8], page_size: usize) -> Result<LoggedPages> {
    let mut pages = HashMap::new();
    let mut page_count = None;
    if bytes.len() < WAL_HEADER_BYTES {
        return Ok((pages, None));
    }
    let magic = u32_at(bytes, 0)?;
    let big_endian = match magic {
        WAL_MAGIC_BIG => true,
        WAL_MAGIC_LITTLE => false,
        _ => return Ok((pages, None)),
    };
    let wal_page_size = match u32_at(bytes, 8)? {
        1 => 65_536,
        size => size as usize,
    };
    if wal_page_size != page_size {
        return Ok((pages, None));
    }
    let salts = (u32_at(bytes, 16)?, u32_at(bytes, 20)?);
    let mut sums = wal_checksum(&bytes[..24], big_endian, (0, 0));
    if sums != (u32_at(bytes, 24)?, u32_at(bytes, 28)?) {
        return Ok((pages, None));
    }
    let frame_bytes = WAL_FRAME_HEADER_BYTES + page_size;
    let mut pending: Vec<(u32, &[u8])> = Vec::new();
    let mut at = WAL_HEADER_BYTES;
    while at + frame_bytes <= bytes.len() {
        let header = &bytes[at..at + WAL_FRAME_HEADER_BYTES];
        let page = &bytes[at + WAL_FRAME_HEADER_BYTES..at + frame_bytes];
        if (u32_at(header, 8)?, u32_at(header, 12)?) != salts {
            break;
        }
        sums = wal_checksum(&header[..8], big_endian, sums);
        sums = wal_checksum(page, big_endian, sums);
        if sums != (u32_at(header, 16)?, u32_at(header, 20)?) {
            break;
        }
        let page_number = u32_at(header, 0)?;
        if page_number == 0 {
            break;
        }
        pending.push((page_number, page));
        let committed = u32_at(header, 4)?;
        if committed != 0 {
            page_count = Some(committed);
            for (number, page) in pending.drain(..) {
                pages.insert(number, page.to_vec());
            }
        }
        at += frame_bytes;
    }
    Ok((pages, page_count))
}

impl SqliteFile {
    /// Reads the file at `path`, and its write-ahead log `<path>-wal` when there is one.
    pub fn open(path: &Path) -> Result<Self> {
        let size = std::fs::metadata(path)
            .map_err(|error| SqliteFormatError::Io(error.to_string()))?
            .len();
        if size > MOST_FILE_BYTES {
            return Err(SqliteFormatError::Unsupported(
                "a file larger than 1 TiB".to_owned(),
            ));
        }
        let bytes =
            std::fs::read(path).map_err(|error| SqliteFormatError::Io(error.to_string()))?;
        let mut wal_path = path.as_os_str().to_owned();
        wal_path.push("-wal");
        let wal_path = Path::new(&wal_path);
        let wal_size = std::fs::metadata(wal_path).map_or(0, |metadata| metadata.len());
        if wal_size > MOST_FILE_BYTES {
            return Err(SqliteFormatError::Unsupported(
                "a write-ahead log larger than 1 TiB".to_owned(),
            ));
        }
        let wal = std::fs::read(wal_path).unwrap_or_default();
        Self::from_bytes(bytes, &wal)
    }

    /// Reads a database from its bytes and its write-ahead log's bytes (empty without one).
    pub fn from_bytes(bytes: Vec<u8>, wal: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_BYTES || !is_sqlite(&bytes) {
            return Err(SqliteFormatError::NotSqlite);
        }
        let page_size = match u16_at(&bytes, 16)? {
            1 => 65_536,
            size if size >= 512 && size.is_power_of_two() => usize::from(size),
            _ => {
                return Err(damaged(
                    "the page size is not a power of two from 512 to 65536",
                ));
            }
        };
        let reserved = usize::from(bytes[20]);
        let usable = page_size
            .checked_sub(reserved)
            .filter(|usable| *usable >= 480)
            .ok_or_else(|| damaged("too much reserved space at the end of each page"))?;
        let encoding = match u32_at(&bytes, 56)? {
            0 | 1 => TextEncoding::Utf8,
            2 => TextEncoding::Utf16Le,
            3 => TextEncoding::Utf16Be,
            _ => return Err(damaged("an unknown text encoding")),
        };
        let pages_in_file = u32::try_from(bytes.len() / page_size).unwrap_or(u32::MAX);
        let counter = u32_at(&bytes, 24)?;
        let valid_for = u32_at(&bytes, 92)?;
        let declared = u32_at(&bytes, 28)?;
        let mut page_count = if declared != 0 && counter == valid_for {
            declared.min(pages_in_file)
        } else {
            pages_in_file
        };
        let (wal_pages, wal_page_count) = read_wal(wal, page_size)?;
        if let Some(size) = wal_page_count {
            page_count = size;
        }
        let held_bytes = bytes
            .len()
            .saturating_add(wal_pages.len().saturating_mul(page_size));
        Ok(Self {
            bytes,
            page_size,
            usable,
            page_count,
            encoding,
            wal_pages,
            read_budget: Cell::new(held_bytes.saturating_mul(2).saturating_add(1 << 20)),
        })
    }

    fn spend(&self, bytes: usize) -> Result<()> {
        let left = self
            .read_budget
            .get()
            .checked_sub(bytes)
            .ok_or_else(|| damaged("the tables hold more bytes than the file"))?;
        self.read_budget.set(left);
        Ok(())
    }

    /// The page size in bytes.
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// How the file stores text.
    pub fn text_encoding(&self) -> TextEncoding {
        self.encoding
    }

    /// Every record of the index b-tree whose root is `root_page`, in key order: the entries
    /// of an index, or the rows of a `WITHOUT ROWID` table as SQLite stores them, primary key
    /// columns first.
    pub fn index_records(&self, root_page: u32) -> Result<Vec<Vec<SqliteValue>>> {
        let mut walk = IndexWalk {
            visited: HashSet::new(),
            overflow_pages: HashSet::new(),
            records: Vec::new(),
        };
        self.walk_index(root_page, 0, &mut walk)?;
        Ok(walk.records)
    }

    /// The rows of the `WITHOUT ROWID` table whose b-tree's root is `root_page`, in primary key
    /// order, with their values put back in column order. `columns` is the table's column count
    /// and `primary_key` the positions of its primary key columns in key order; SQLite keeps
    /// those first in each record, then the other columns in table order.
    pub fn without_rowid_rows(
        &self,
        root_page: u32,
        columns: usize,
        primary_key: &[usize],
    ) -> Result<Vec<SqliteRow>> {
        if primary_key.is_empty()
            || primary_key.iter().any(|at| *at >= columns)
            || (1..primary_key.len()).any(|at| primary_key[..at].contains(&primary_key[at]))
        {
            return Err(damaged(
                "a WITHOUT ROWID table's primary key does not fit its columns",
            ));
        }
        let rest: Vec<usize> = (0..columns)
            .filter(|at| !primary_key.contains(at))
            .collect();
        self.index_records(root_page)?
            .into_iter()
            .map(|record| {
                let mut values = vec![SqliteValue::Null; columns];
                let mut stored = record.into_iter();
                for at in primary_key.iter().chain(&rest) {
                    match stored.next() {
                        Some(value) => values[*at] = value,
                        None => break,
                    }
                }
                Ok(SqliteRow { rowid: 0, values })
            })
            .collect()
    }

    fn walk_index(&self, number: u32, depth: usize, walk: &mut IndexWalk) -> Result<()> {
        if depth > MOST_DEPTH || !walk.visited.insert(number) {
            return Err(damaged("a b-tree loops or is too deep"));
        }
        self.spend(self.page_size)?;
        let page = self.page(number)?;
        let start = if number == 1 { HEADER_BYTES } else { 0 };
        let kind = *page.get(start).ok_or_else(|| damaged("an empty page"))?;
        let cells = usize::from(u16_at(page, start + 3)?);
        let (header, interior) = match kind {
            INDEX_LEAF => (8, false),
            INDEX_INTERIOR => (12, true),
            TABLE_LEAF | TABLE_INTERIOR => {
                return Err(damaged(format!(
                    "page {number} is a table page inside an index b-tree"
                )));
            }
            _ => {
                return Err(damaged(format!(
                    "page {number} has an unknown b-tree type {kind}"
                )));
            }
        };
        let mut offsets = HashSet::with_capacity(cells);
        for cell in 0..cells {
            let offset = usize::from(u16_at(page, start + header + cell * 2)?);
            if offset >= self.usable {
                return Err(damaged("a cell pointer lies past the usable page"));
            }
            if !offsets.insert(offset) {
                return Err(damaged("two cells of a page start at the same place"));
            }
            let mut at = offset;
            if interior {
                let child = u32_at(page, offset)?;
                self.walk_index(child, depth + 1, walk)?;
                at += 4;
            }
            let payload_bytes = usize::try_from(varint(page, &mut at)?)
                .ok()
                .filter(|bytes| *bytes <= (1 << 30) + 1024)
                .ok_or_else(|| damaged("a record is larger than any SQLite record can be"))?;
            self.spend(payload_bytes)?;
            let inline_most = ((self.usable - 12) * 64 / 255) - 23;
            let payload = self.payload_up_to(
                page,
                at,
                payload_bytes,
                inline_most,
                &mut walk.overflow_pages,
            )?;
            walk.records.push(record(&payload, self.encoding)?);
        }
        if interior {
            let right = u32_at(page, start + 8)?;
            self.walk_index(right, depth + 1, walk)?;
        }
        Ok(())
    }

    fn page(&self, number: u32) -> Result<&[u8]> {
        if number == 0 || number > self.page_count {
            return Err(damaged(format!("page {number} lies outside the file")));
        }
        if let Some(page) = self.wal_pages.get(&number) {
            return Ok(page);
        }
        let past_end = || damaged(format!("page {number} lies past the end of the file"));
        let start = (number as usize - 1)
            .checked_mul(self.page_size)
            .ok_or_else(past_end)?;
        self.bytes
            .get(start..start + self.page_size)
            .ok_or_else(past_end)
    }

    /// The rows of `sqlite_schema`.
    pub fn schema(&self) -> Result<Vec<SchemaEntry>> {
        let mut entries = Vec::new();
        for row in self.rows(1)? {
            entries.push(create::schema_entry(&row.values));
        }
        Ok(entries)
    }

    /// Every row of the table whose b-tree's root is `root_page`, in rowid order. All the
    /// reads of one file share a budget of twice the bytes it holds, so a damaged file whose
    /// tables share pages fails instead of being read over and over.
    pub fn rows(&self, root_page: u32) -> Result<Vec<SqliteRow>> {
        let mut walk = TableWalk {
            visited: HashSet::new(),
            overflow_pages: HashSet::new(),
            rows: Vec::new(),
        };
        self.walk_table(root_page, 0, &mut walk)?;
        Ok(walk.rows)
    }

    fn walk_table(&self, number: u32, depth: usize, walk: &mut TableWalk) -> Result<()> {
        if depth > MOST_DEPTH || !walk.visited.insert(number) {
            return Err(damaged("a b-tree loops or is too deep"));
        }
        self.spend(self.page_size)?;
        let page = self.page(number)?;
        let start = if number == 1 { HEADER_BYTES } else { 0 };
        let kind = *page.get(start).ok_or_else(|| damaged("an empty page"))?;
        let cells = usize::from(u16_at(page, start + 3)?);
        let (header, interior) = match kind {
            TABLE_LEAF => (8, false),
            TABLE_INTERIOR => (12, true),
            INDEX_LEAF | INDEX_INTERIOR => {
                return Err(SqliteFormatError::Unsupported(
                    "a WITHOUT ROWID table through rows(); without_rowid_rows()".to_owned(),
                ));
            }
            _ => {
                return Err(damaged(format!(
                    "page {number} has an unknown b-tree type {kind}"
                )));
            }
        };
        let mut offsets = HashSet::with_capacity(cells);
        for cell in 0..cells {
            let offset = usize::from(u16_at(page, start + header + cell * 2)?);
            if offset >= self.usable {
                return Err(damaged("a cell pointer lies past the usable page"));
            }
            if !offsets.insert(offset) {
                return Err(damaged("two cells of a page start at the same place"));
            }
            if interior {
                let child = u32_at(page, offset)?;
                self.walk_table(child, depth + 1, walk)?;
            } else {
                let row = self.table_leaf_cell(page, offset, walk)?;
                walk.rows.push(row);
            }
        }
        if interior {
            let right = u32_at(page, start + 8)?;
            self.walk_table(right, depth + 1, walk)?;
        }
        Ok(())
    }

    fn table_leaf_cell(
        &self,
        page: &[u8],
        offset: usize,
        walk: &mut TableWalk,
    ) -> Result<SqliteRow> {
        let mut at = offset;
        let payload_bytes = varint(page, &mut at)?;
        let rowid = varint(page, &mut at)? as i64;
        let payload_bytes = usize::try_from(payload_bytes)
            .ok()
            .filter(|bytes| *bytes <= (1 << 30) + 1024)
            .ok_or_else(|| damaged("a record is larger than any SQLite record can be"))?;
        self.spend(payload_bytes)?;
        let payload = self.payload(page, at, payload_bytes, &mut walk.overflow_pages)?;
        Ok(SqliteRow {
            rowid,
            values: record(&payload, self.encoding)?,
        })
    }

    fn payload(
        &self,
        page: &[u8],
        at: usize,
        total: usize,
        overflow_pages: &mut HashSet<u32>,
    ) -> Result<Vec<u8>> {
        self.payload_up_to(page, at, total, self.usable - 35, overflow_pages)
    }

    fn payload_up_to(
        &self,
        page: &[u8],
        at: usize,
        total: usize,
        inline_most: usize,
        overflow_pages: &mut HashSet<u32>,
    ) -> Result<Vec<u8>> {
        let usable = self.usable;
        let local = if total <= inline_most {
            total
        } else {
            let least = ((usable - 12) * 32 / 255) - 23;
            let candidate = least + ((total - least) % (usable - 4));
            if candidate <= inline_most {
                candidate
            } else {
                least
            }
        };
        let mut payload = Vec::with_capacity(total.min(1 << 24));
        payload.extend_from_slice(
            page.get(at..at + local)
                .ok_or_else(|| damaged("a record runs past its page"))?,
        );
        if local == total {
            return Ok(payload);
        }
        let mut next = u32_at(page, at + local)?;
        while payload.len() < total {
            if !overflow_pages.insert(next) {
                return Err(damaged(
                    "an overflow page loops or belongs to more than one record",
                ));
            }
            let overflow = self.page(next)?;
            let take = (total - payload.len()).min(usable - 4);
            payload.extend_from_slice(
                overflow
                    .get(4..4 + take)
                    .ok_or_else(|| damaged("an overflow page is cut short"))?,
            );
            next = u32_at(overflow, 0)?;
        }
        Ok(payload)
    }
}

fn record(payload: &[u8], encoding: TextEncoding) -> Result<Vec<SqliteValue>> {
    let mut at = 0;
    let header_bytes = usize::try_from(varint(payload, &mut at)?)
        .ok()
        .filter(|bytes| *bytes <= payload.len())
        .ok_or_else(|| damaged("a record's header is longer than the record"))?;
    let mut types = Vec::new();
    while at < header_bytes {
        types.push(varint(payload, &mut at)?);
    }
    let mut body = header_bytes;
    let mut values = Vec::with_capacity(types.len());
    for serial in types {
        let (value, width) = value_of(serial, payload.get(body..).unwrap_or_default(), encoding)?;
        body += width;
        values.push(value);
    }
    Ok(values)
}

fn signed(bytes: &[u8]) -> i64 {
    let mut value: i64 = if bytes.first().is_some_and(|byte| byte & 0x80 != 0) {
        -1
    } else {
        0
    };
    for byte in bytes {
        value = (value << 8) | i64::from(*byte);
    }
    value
}

fn decoded_text(bytes: &[u8], encoding: TextEncoding) -> String {
    let units = |word: fn([u8; 2]) -> u16| {
        bytes
            .chunks_exact(2)
            .map(|pair| word([pair[0], pair[1]]))
            .collect::<Vec<u16>>()
    };
    match encoding {
        TextEncoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        TextEncoding::Utf16Le => String::from_utf16_lossy(&units(u16::from_le_bytes)),
        TextEncoding::Utf16Be => String::from_utf16_lossy(&units(u16::from_be_bytes)),
    }
}

fn value_of(serial: u64, rest: &[u8], encoding: TextEncoding) -> Result<(SqliteValue, usize)> {
    let take = |width: usize| -> Result<&[u8]> {
        rest.get(..width)
            .ok_or_else(|| damaged("a record's value runs past the record"))
    };
    Ok(match serial {
        0 => (SqliteValue::Null, 0),
        1..=4 => {
            let width = serial as usize;
            (SqliteValue::Integer(signed(take(width)?)), width)
        }
        5 => (SqliteValue::Integer(signed(take(6)?)), 6),
        6 => (SqliteValue::Integer(signed(take(8)?)), 8),
        7 => {
            let bytes = take(8)?;
            let mut array = [0u8; 8];
            array.copy_from_slice(bytes);
            (SqliteValue::Real(f64::from_be_bytes(array)), 8)
        }
        8 => (SqliteValue::Integer(0), 0),
        9 => (SqliteValue::Integer(1), 0),
        10 | 11 => return Err(damaged("a record uses a reserved serial type")),
        even if even % 2 == 0 => {
            let width =
                usize::try_from((even - 12) / 2).map_err(|_| damaged("a blob is too long"))?;
            (SqliteValue::Blob(take(width)?.to_vec()), width)
        }
        odd => {
            let width =
                usize::try_from((odd - 13) / 2).map_err(|_| damaged("a text is too long"))?;
            let text = decoded_text(take(width)?, encoding);
            (SqliteValue::Text(text), width)
        }
    })
}

mod check;
mod create;
mod journal;
mod locks;
mod node;
mod pager;
mod pointers;
mod rsync;
mod storage;
mod tree;
mod wal;
mod writer;

pub use check::{CheckedTree, LostRow, PageUse, RecoveredRows, guess_page_size, recover_rows};
pub use journal::change_counter;
pub use pager::{AutoVacuum, FileVersion, JournalMode, OpenSettings, SqliteDatabase};
pub use rsync::{CopySide, PageCopy, serve_page_copy, take_page_copy};
pub use storage::{
    FileAccess, FileHold, FileRole, FileSystemAccess, MemoryFiles, OperatingSystemFiles,
};
pub use tree::TreeKind;
pub use wal::{Checkpoint, CheckpointMode};
pub use writer::{
    FileShape, KeyCollation, KeyOrder, OwnCollation, SqliteObject, compare_collated,
    compare_entries, compare_values, encode_record, encode_record_in, write_database,
    write_database_as,
};

/// Whether an SQLite `CREATE TABLE` statement ends with the `WITHOUT ROWID` option.
pub fn creates_without_rowid(sql: &str) -> bool {
    let Some(options) = sql.rfind(')').map(|at| &sql[at + 1..]) else {
        return false;
    };
    let words: Vec<String> = options
        .split(|character: char| character.is_whitespace() || character == ',' || character == ';')
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    words
        .windows(2)
        .any(|pair| pair[0] == "without" && pair[1] == "rowid")
}

#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod writer_tests;
