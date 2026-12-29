//! FTS5's inverted index in its `%_data` and `%_idx` tables, from the format the comments of
//! SQLite's `fts5_index.c` describe: a structure record that lists the segments of each level,
//! and each segment's terms in order over leaf pages, every term with the rowids that hold it
//! and the places it stands at.

use super::{Shadow, common_prefix, count_of, malformed, put_varint, varint};
use crate::error::SqlResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(crate) const MAIN_INDEX: u8 = b'0';
const AVERAGES_ID: i64 = 1;
const STRUCTURE_ID: i64 = 10;
const SEGMENT_SHIFT: u32 = 37;
const STRUCTURE_WITH_ORIGINS: [u8; 4] = [0xff, 0x00, 0x00, 0x01];
const PAGE_HEADER: usize = 4;
const MOST_SEGMENTS: usize = 2000;
const MOST_SEGMENT_ID: u32 = 65_535;
const POSITION_OFFSET: u64 = 2;
const TOMBSTONE_SEGMENTS: u32 = 1 << 16;
const TOMBSTONE_HEADER: usize = 8;
const COLUMN_MARK: u64 = 1;

/// How much of a token's places the index keeps (`detail=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Detail {
    /// Every place.
    #[default]
    Full,
    /// The columns only.
    Columns,
    /// Only which rows hold the token.
    Rows,
}

/// A place of a token: its column and its number there.
pub(crate) type Place = (u32, u32);

/// What a segment says of a term in one row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Posting {
    /// Whether what older segments say of the row is over.
    pub(crate) deletes: bool,
    /// Whether the row holds the term now.
    pub(crate) holds: bool,
    /// The places, as the index keeps them.
    pub(crate) places: Vec<u8>,
}

/// The rows a term is in.
pub(crate) type Postings = BTreeMap<i64, Posting>;

/// The postings of each term, as they go into a segment.
pub(crate) type PendingTerms = BTreeMap<Vec<u8>, Postings>;

pub(crate) fn encode_places(places: &[Place], detail: Detail) -> Vec<u8> {
    let mut out = Vec::new();
    match detail {
        Detail::Rows => {}
        Detail::Columns => {
            let mut last = 0;
            let mut columns: Vec<u32> = places.iter().map(|(column, _)| *column).collect();
            columns.dedup();
            for column in columns {
                put_varint(&mut out, u64::from(column - last) + POSITION_OFFSET);
                last = column;
            }
        }
        Detail::Full => {
            let (mut column, mut last) = (0, 0);
            for (at, position) in places {
                if *at != column {
                    put_varint(&mut out, COLUMN_MARK);
                    put_varint(&mut out, u64::from(*at));
                    (column, last) = (*at, 0);
                }
                put_varint(&mut out, u64::from(position - last) + POSITION_OFFSET);
                last = *position;
            }
        }
    }
    out
}

pub(crate) fn decode_places(bytes: &[u8], detail: Detail) -> SqlResult<Vec<Place>> {
    let mut places = Vec::new();
    let mut at = 0;
    let narrow = |value: u64| u32::try_from(value).map_err(|_| malformed());
    let (mut column, mut position) = (0u32, 0u32);
    while at < bytes.len() {
        let value = varint(bytes, &mut at)?;
        match detail {
            Detail::Rows => return Err(malformed()),
            Detail::Columns => {
                let step = narrow(value.checked_sub(POSITION_OFFSET).ok_or_else(malformed)?)?;
                column = column.checked_add(step).ok_or_else(malformed)?;
                places.push((column, 0));
            }
            Detail::Full if value == COLUMN_MARK => {
                column = narrow(varint(bytes, &mut at)?)?;
                position = 0;
            }
            Detail::Full => {
                let step = narrow(value.checked_sub(POSITION_OFFSET).ok_or_else(malformed)?)?;
                position = position.checked_add(step).ok_or_else(malformed)?;
                places.push((column, position));
            }
        }
    }
    Ok(places)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    id: u32,
    first_page: u32,
    last_page: u32,
    first_origin: u64,
    last_origin: u64,
    tombstone_pages: u64,
    tombstones: u64,
    entries: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Level {
    merging: u64,
    segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Structure {
    cookie: [u8; 4],
    has_origins: bool,
    origin: u64,
    writes: u64,
    levels: Vec<Level>,
}

impl Structure {
    fn decode(bytes: &[u8]) -> SqlResult<Self> {
        let mut structure = Self {
            cookie: bytes
                .get(..4)
                .and_then(|cookie| cookie.try_into().ok())
                .ok_or_else(malformed)?,
            ..Self::default()
        };
        let mut at = 4;
        if bytes.get(4..8) == Some(&STRUCTURE_WITH_ORIGINS[..]) {
            structure.has_origins = true;
            at = 8;
        }
        let levels = count_of(bytes, &mut at)?;
        let segments = count_of(bytes, &mut at)?;
        structure.writes = varint(bytes, &mut at)?;
        if levels > bytes.len() || segments > MOST_SEGMENTS {
            return Err(malformed());
        }
        let number = |at: &mut usize| {
            varint(bytes, at).and_then(|value| u32::try_from(value).map_err(|_| malformed()))
        };
        for _ in 0..levels {
            let mut level = Level {
                merging: varint(bytes, &mut at)?,
                segments: Vec::new(),
            };
            for _ in 0..count_of(bytes, &mut at)? {
                let mut segment = Segment {
                    id: number(&mut at)?,
                    first_page: number(&mut at)?,
                    last_page: number(&mut at)?,
                    first_origin: 0,
                    last_origin: 0,
                    tombstone_pages: 0,
                    tombstones: 0,
                    entries: 0,
                };
                if segment.last_page < segment.first_page {
                    return Err(malformed());
                }
                if structure.has_origins {
                    for value in [
                        &mut segment.first_origin,
                        &mut segment.last_origin,
                        &mut segment.tombstone_pages,
                        &mut segment.tombstones,
                        &mut segment.entries,
                    ] {
                        *value = varint(bytes, &mut at)?;
                    }
                    structure.origin = structure.origin.max(segment.last_origin);
                }
                level.segments.push(segment);
                if level.segments.len() > MOST_SEGMENTS {
                    return Err(malformed());
                }
            }
            structure.levels.push(level);
        }
        Ok(structure)
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = self.cookie.to_vec();
        if self.has_origins {
            out.extend_from_slice(&STRUCTURE_WITH_ORIGINS);
        }
        let segments: usize = self.levels.iter().map(|level| level.segments.len()).sum();
        for value in [self.levels.len() as u64, segments as u64, self.writes] {
            put_varint(&mut out, value);
        }
        for level in &self.levels {
            put_varint(&mut out, level.merging);
            put_varint(&mut out, level.segments.len() as u64);
            for segment in &level.segments {
                for value in [segment.id, segment.first_page, segment.last_page] {
                    put_varint(&mut out, u64::from(value));
                }
                if self.has_origins {
                    for value in [
                        segment.first_origin,
                        segment.last_origin,
                        segment.tombstone_pages,
                        segment.tombstones,
                        segment.entries,
                    ] {
                        put_varint(&mut out, value);
                    }
                }
            }
        }
        out
    }

    /// The segments, those with newer postings first.
    fn newest_first(&self) -> impl Iterator<Item = &Segment> {
        self.levels
            .iter()
            .flat_map(|level| level.segments.iter().rev())
    }

    fn free_segment_id(&self) -> SqlResult<u32> {
        let taken: BTreeSet<u32> = self.newest_first().map(|segment| segment.id).collect();
        (1..=MOST_SEGMENT_ID)
            .find(|id| !taken.contains(id))
            .ok_or_else(|| super::wrong("the full-text index has too many segments"))
    }
}

fn leaf_key(segment: u32, page: u32) -> i64 {
    (i64::from(segment) << SEGMENT_SHIFT) + i64::from(page)
}

fn first_key_of(segment: u32) -> i64 {
    i64::from(segment) << SEGMENT_SHIFT
}

struct Leaf {
    bytes: Vec<u8>,
    content_end: usize,
    first_rowid: usize,
    terms: Vec<usize>,
}

impl Leaf {
    fn read(bytes: Vec<u8>) -> SqlResult<Self> {
        let short = |at: usize| {
            bytes
                .get(at..at + 2)
                .map(|pair| usize::from(u16::from_be_bytes([pair[0], pair[1]])))
                .ok_or_else(malformed)
        };
        let (first_rowid, content_end) = (short(0)?, short(2)?);
        if content_end < PAGE_HEADER
            || content_end > bytes.len()
            || first_rowid >= content_end.max(1)
        {
            return Err(malformed());
        }
        let mut terms = Vec::new();
        let mut at = content_end;
        let mut place = 0;
        while at < bytes.len() {
            place += count_of(&bytes, &mut at)?;
            if place >= content_end || place < PAGE_HEADER {
                return Err(malformed());
            }
            terms.push(place);
        }
        Ok(Self {
            bytes,
            content_end,
            first_rowid,
            terms,
        })
    }

    fn content(&self) -> &[u8] {
        &self.bytes[..self.content_end]
    }
}

/// Reads the terms of one segment in order, from a page on.
struct SegmentReader<'r> {
    reader: &'r dyn KeyValueRead,
    data: &'r Shadow,
    segment: u32,
    page: u32,
    last_page: u32,
    leaf: Option<Leaf>,
    at: usize,
    term: Vec<u8>,
    detail: Detail,
}

impl<'r> SegmentReader<'r> {
    fn open(
        index: &'r Index,
        reader: &'r dyn KeyValueRead,
        segment: &Segment,
        page: u32,
    ) -> SqlResult<Self> {
        let mut found = Self {
            reader,
            data: &index.data,
            segment: segment.id,
            page,
            last_page: segment.last_page,
            leaf: None,
            at: 0,
            term: Vec::new(),
            detail: index.detail,
        };
        found.load()?;
        if let Some(leaf) = &found.leaf {
            found.at = leaf.terms.first().copied().unwrap_or(leaf.content_end);
        }
        Ok(found)
    }

    fn load(&mut self) -> SqlResult<()> {
        self.leaf = if self.page > self.last_page {
            None
        } else {
            let key = Value::BigInt(leaf_key(self.segment, self.page));
            let bytes = self
                .data
                .blob(self.reader, &[key], 1)?
                .ok_or_else(malformed)?;
            Some(Leaf::read(bytes)?)
        };
        self.at = PAGE_HEADER;
        Ok(())
    }

    fn at_page_end(&mut self) -> SqlResult<bool> {
        while let Some(leaf) = &self.leaf {
            if self.at < leaf.content_end {
                return Ok(false);
            }
            self.page += 1;
            self.load()?;
        }
        Ok(true)
    }

    fn next_varint(&mut self) -> SqlResult<u64> {
        let leaf = self.leaf.as_ref().ok_or_else(malformed)?;
        varint(leaf.content(), &mut self.at)
    }

    fn take(&mut self, mut length: usize, out: &mut Vec<u8>) -> SqlResult<()> {
        while length > 0 {
            if self.at_page_end()? {
                return Err(malformed());
            }
            let leaf = self.leaf.as_ref().ok_or_else(malformed)?;
            let part = length.min(leaf.content_end - self.at);
            out.extend_from_slice(&leaf.bytes[self.at..self.at + part]);
            self.at += part;
            length -= part;
        }
        Ok(())
    }

    fn at_term(&self) -> bool {
        self.leaf
            .as_ref()
            .is_some_and(|leaf| leaf.terms.binary_search(&self.at).is_ok())
    }

    /// Moves to the next term and answers whether there is one; its postings follow.
    fn next_term(&mut self) -> SqlResult<bool> {
        if self.at_page_end()? {
            return Ok(false);
        }
        let leaf = self.leaf.as_ref().ok_or_else(malformed)?;
        if !self.at_term() {
            return Err(malformed());
        }
        let is_first = leaf.terms.first() == Some(&self.at);
        let kept = if is_first {
            0
        } else {
            usize::try_from(self.next_varint()?).map_err(|_| malformed())?
        };
        let more = usize::try_from(self.next_varint()?).map_err(|_| malformed())?;
        if kept > self.term.len() {
            return Err(malformed());
        }
        let leaf = self.leaf.as_ref().ok_or_else(malformed)?;
        let rest = leaf
            .content()
            .get(self.at..)
            .and_then(|rest| rest.get(..more))
            .ok_or_else(malformed)?;
        self.term.truncate(kept);
        self.term.extend_from_slice(rest);
        self.at += more;
        Ok(true)
    }

    /// Sends the postings of the term it stands at, in the order of the rowids.
    fn postings(&mut self, sink: &mut dyn FnMut(i64, Posting)) -> SqlResult<()> {
        let mut rowid = 0i64;
        let mut first = true;
        loop {
            if self.at_page_end()? || (!first && self.at_term()) {
                return if first { Err(malformed()) } else { Ok(()) };
            }
            let starts_page = self
                .leaf
                .as_ref()
                .is_some_and(|leaf| leaf.first_rowid == self.at);
            let value = self.next_varint()? as i64;
            rowid = if first || starts_page {
                value
            } else {
                rowid.wrapping_add(value)
            };
            first = false;
            let mut posting = Posting::default();
            if self.detail == Detail::Rows {
                posting.holds = true;
                if self.takes_zero() {
                    posting.deletes = true;
                    posting.holds = self.takes_zero();
                }
            } else {
                let size = self.next_varint()?;
                posting.deletes = size & 1 == 1;
                let length = usize::try_from(size >> 1).map_err(|_| malformed())?;
                posting.holds = length > 0;
                self.take(length, &mut posting.places)?;
            }
            sink(rowid, posting);
        }
    }

    fn takes_zero(&mut self) -> bool {
        let found = self.leaf.as_ref().is_some_and(|leaf| {
            self.at < leaf.content_end
                && leaf.bytes[self.at] == 0
                && leaf.terms.binary_search(&self.at).is_err()
        });
        self.at += usize::from(found);
        found
    }
}

struct SegmentWriter<'w> {
    data: &'w Shadow,
    index: &'w Shadow,
    segment: u32,
    page: u32,
    page_size: usize,
    detail: Detail,
    content: Vec<u8>,
    first_rowid: usize,
    footer: Vec<u8>,
    last_term_place: usize,
    term: Vec<u8>,
    written: bool,
}

impl SegmentWriter<'_> {
    fn is_full(&self, more: usize) -> bool {
        self.content.len() + self.footer.len() + more >= self.page_size
    }

    fn flush(&mut self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        let mut page = std::mem::replace(&mut self.content, vec![0; PAGE_HEADER]);
        let end = u16::try_from(page.len()).map_err(|_| malformed())?;
        page[..2].copy_from_slice(&(self.first_rowid as u16).to_be_bytes());
        page[2..4].copy_from_slice(&end.to_be_bytes());
        page.append(&mut self.footer);
        self.data.put(
            writer,
            &[
                Value::BigInt(leaf_key(self.segment, self.page)),
                Value::Bytea(page),
            ],
        )?;
        self.page += 1;
        self.first_rowid = 0;
        self.last_term_place = 0;
        self.written = true;
        Ok(())
    }

    fn start_term(&mut self, writer: &mut dyn KeyValueWrite, term: &[u8]) -> SqlResult<()> {
        if self.content.len() > PAGE_HEADER && self.is_full(term.len() + 2) {
            self.flush(writer)?;
        }
        let place = self.content.len();
        let is_first_here = self.footer.is_empty();
        put_varint(&mut self.footer, (place - self.last_term_place) as u64);
        self.last_term_place = place;
        let shared = common_prefix(&self.term, term);
        if is_first_here {
            let separator = if self.term.is_empty() && !self.written {
                Vec::new()
            } else {
                term[..term.len().min(shared + 1)].to_vec()
            };
            self.index.put(
                writer,
                &[
                    Value::BigInt(i64::from(self.segment)),
                    Value::Bytea(separator),
                    Value::BigInt(i64::from(self.page) << 1),
                ],
            )?;
            put_varint(&mut self.content, term.len() as u64);
            self.content.extend_from_slice(term);
        } else {
            put_varint(&mut self.content, shared as u64);
            put_varint(&mut self.content, (term.len() - shared) as u64);
            self.content.extend_from_slice(&term[shared..]);
        }
        self.term = term.to_vec();
        Ok(())
    }

    fn postings(&mut self, writer: &mut dyn KeyValueWrite, postings: &Postings) -> SqlResult<()> {
        let mut last = None;
        for (rowid, posting) in postings {
            if self.is_full(0) {
                self.flush(writer)?;
            }
            let starts_page = self.first_rowid == 0;
            if starts_page {
                self.first_rowid = self.content.len();
            }
            let value = match last {
                Some(last) if !starts_page => rowid.wrapping_sub(last),
                _ => *rowid,
            };
            put_varint(&mut self.content, value as u64);
            last = Some(*rowid);
            if self.detail == Detail::Rows {
                if posting.deletes {
                    self.content.push(0);
                    if posting.holds {
                        self.content.push(0);
                    }
                }
                continue;
            }
            let size = (posting.places.len() as u64) << 1 | u64::from(posting.deletes);
            put_varint(&mut self.content, size);
            self.places(writer, &posting.places)?;
        }
        Ok(())
    }

    fn places(&mut self, writer: &mut dyn KeyValueWrite, places: &[u8]) -> SqlResult<()> {
        let mut at = 0;
        while at < places.len() {
            let start = at;
            while at < places.len() && !self.is_full(at - start) {
                varint(places, &mut at)?;
            }
            self.content.extend_from_slice(&places[start..at]);
            if at < places.len() {
                self.flush(writer)?;
            }
        }
        Ok(())
    }
}

/// The inverted index of one FTS5 table.
pub(crate) struct Index {
    data: Shadow,
    index: Shadow,
    detail: Detail,
    page_size: usize,
    keeps_origins: bool,
}

/// How many rows a table has and how many tokens each column.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Totals {
    pub(crate) rows: u64,
    pub(crate) tokens: Vec<u64>,
}

impl Index {
    pub(crate) fn open(
        reader: &dyn KeyValueRead,
        table: &str,
        detail: Detail,
        page_size: usize,
        keeps_origins: bool,
    ) -> SqlResult<Self> {
        Ok(Self {
            data: Shadow::open(reader, table, "data")?,
            index: Shadow::open(reader, table, "idx")?,
            detail,
            page_size,
            keeps_origins,
        })
    }

    fn structure(&self, reader: &dyn KeyValueRead) -> SqlResult<Structure> {
        match self.data.blob(reader, &[Value::BigInt(STRUCTURE_ID)], 1)? {
            Some(bytes) => Structure::decode(&bytes),
            None => Ok(self.empty_structure()),
        }
    }

    fn empty_structure(&self) -> Structure {
        Structure {
            has_origins: self.keeps_origins,
            ..Structure::default()
        }
    }

    /// The number the next segment and its rows carry in a table that deletes by rowid.
    pub(crate) fn next_origin(&self, reader: &dyn KeyValueRead) -> SqlResult<u64> {
        Ok(self.structure(reader)?.origin + 1)
    }

    /// The rows deleted from a segment without their text, as SQLite marks them.
    fn tombstones(&self, reader: &dyn KeyValueRead, segment: &Segment) -> SqlResult<BTreeSet<i64>> {
        let mut rows = BTreeSet::new();
        for page in 0..segment.tombstone_pages {
            let key = first_key_of(segment.id + TOMBSTONE_SEGMENTS) + page as i64;
            let bytes = self
                .data
                .blob(reader, &[Value::BigInt(key)], 1)?
                .ok_or_else(malformed)?;
            let slots = bytes.get(TOMBSTONE_HEADER..).ok_or_else(malformed)?;
            if bytes[1] != 0 {
                rows.insert(0);
            }
            let width = if bytes[0] == 4 { 4 } else { 8 };
            rows.extend(
                slots
                    .chunks_exact(width)
                    .map(|slot| {
                        slot.iter()
                            .fold(0u64, |row, byte| row << 8 | u64::from(*byte))
                    })
                    .filter(|row| *row != 0)
                    .map(|row| row as i64),
            );
        }
        Ok(rows)
    }

    fn keep_structure(
        &self,
        writer: &mut dyn KeyValueWrite,
        structure: &Structure,
    ) -> SqlResult<()> {
        self.data.put(
            writer,
            &[
                Value::BigInt(STRUCTURE_ID),
                Value::Bytea(structure.encode()),
            ],
        )
    }

    /// Empties the index.
    pub(crate) fn clear(&self, writer: &mut dyn KeyValueWrite, columns: usize) -> SqlResult<()> {
        self.data.clear(writer, &[], &[])?;
        self.index.clear(writer, &[], &[])?;
        self.keep_totals(
            writer,
            &Totals {
                rows: 0,
                tokens: vec![0; columns],
            },
        )?;
        self.keep_structure(writer, &self.empty_structure())
    }

    pub(crate) fn totals(&self, reader: &dyn KeyValueRead, columns: usize) -> SqlResult<Totals> {
        let bytes = self
            .data
            .blob(reader, &[Value::BigInt(AVERAGES_ID)], 1)?
            .unwrap_or_default();
        let mut totals = Totals {
            rows: 0,
            tokens: vec![0; columns],
        };
        let mut at = 0;
        if !bytes.is_empty() {
            totals.rows = varint(&bytes, &mut at)?;
        }
        for tokens in &mut totals.tokens {
            if at < bytes.len() {
                *tokens = varint(&bytes, &mut at)?;
            }
        }
        Ok(totals)
    }

    pub(crate) fn keep_totals(
        &self,
        writer: &mut dyn KeyValueWrite,
        totals: &Totals,
    ) -> SqlResult<()> {
        let mut bytes = Vec::new();
        put_varint(&mut bytes, totals.rows);
        for tokens in &totals.tokens {
            put_varint(&mut bytes, *tokens);
        }
        self.data
            .put(writer, &[Value::BigInt(AVERAGES_ID), Value::Bytea(bytes)])
    }

    fn page_of(&self, reader: &dyn KeyValueRead, segment: &Segment, term: &[u8]) -> SqlResult<u32> {
        let id = Value::BigInt(i64::from(segment.id));
        let mut page = segment.first_page;
        self.index.scan(
            reader,
            std::slice::from_ref(&id),
            &[id.clone(), Value::Bytea(term.to_vec())],
            ScanDirection::Backward,
            &mut |row| {
                let number = row.get(2).and_then(Value::as_integer).unwrap_or(0) >> 1;
                page = u32::try_from(number).map_err(|_| malformed())?;
                Ok(false)
            },
        )?;
        Ok(page.max(segment.first_page))
    }

    /// The rows of each term that starts with `term`, or is it when `exact`.
    pub(crate) fn terms(
        &self,
        reader: &dyn KeyValueRead,
        term: &[u8],
        exact: bool,
    ) -> SqlResult<BTreeMap<Vec<u8>, Postings>> {
        let structure = self.structure(reader)?;
        let mut found: BTreeMap<Vec<u8>, Postings> = BTreeMap::new();
        for segment in structure.newest_first() {
            let gone = self.tombstones(reader, segment)?;
            let page = self.page_of(reader, segment, term)?;
            let mut terms = SegmentReader::open(self, reader, segment, page)?;
            while terms.next_term()? {
                crate::cancel::check()?;
                let wanted = if exact {
                    terms.term == term
                } else {
                    terms.term.starts_with(term)
                };
                if !wanted {
                    if terms.term.as_slice() > term {
                        break;
                    }
                    terms.postings(&mut |_, _| {})?;
                    continue;
                }
                let rows = found.entry(terms.term.clone()).or_default();
                terms.postings(&mut |rowid, posting| {
                    if !gone.contains(&rowid) {
                        merge_posting(rows, rowid, posting);
                    }
                })?;
                if exact {
                    break;
                }
            }
        }
        for rows in found.values_mut() {
            rows.retain(|_, posting| posting.holds);
        }
        found.retain(|_, rows| !rows.is_empty());
        Ok(found)
    }

    /// Adds a segment of these terms, and merges the levels that are full.
    pub(crate) fn add(
        &self,
        writer: &mut dyn KeyValueWrite,
        terms: &PendingTerms,
        automerge: usize,
    ) -> SqlResult<()> {
        if terms.is_empty() {
            return Ok(());
        }
        let mut structure = self.structure(writer)?;
        if structure.levels.is_empty() {
            structure.levels.push(Level::default());
        }
        structure.origin += 1;
        let origins = (structure.origin, structure.origin);
        let segment = self.write_segment(writer, &mut structure, terms, origins)?;
        structure.levels[0].segments.push(segment);
        let mut level = 0;
        while level < structure.levels.len() {
            if structure.levels[level].segments.len() >= automerge.max(2) {
                self.merge_level(writer, &mut structure, level)?;
            }
            level += 1;
        }
        self.keep_structure(writer, &structure)
    }

    fn write_segment(
        &self,
        writer: &mut dyn KeyValueWrite,
        structure: &mut Structure,
        terms: &PendingTerms,
        (first_origin, last_origin): (u64, u64),
    ) -> SqlResult<Segment> {
        let id = structure.free_segment_id()?;
        let mut pages = SegmentWriter {
            data: &self.data,
            index: &self.index,
            segment: id,
            page: 1,
            page_size: self.page_size,
            detail: self.detail,
            content: vec![0; PAGE_HEADER],
            first_rowid: 0,
            footer: Vec::new(),
            last_term_place: 0,
            term: Vec::new(),
            written: false,
        };
        let mut entries = 0;
        for (term, postings) in terms {
            pages.start_term(writer, term)?;
            pages.postings(writer, postings)?;
            entries += postings.len() as u64;
        }
        pages.flush(writer)?;
        structure.writes += u64::from(pages.page - 1);
        Ok(Segment {
            id,
            first_page: 1,
            last_page: pages.page - 1,
            first_origin,
            last_origin,
            tombstone_pages: 0,
            tombstones: 0,
            entries,
        })
    }

    fn drop_segment(&self, writer: &mut dyn KeyValueWrite, segment: &Segment) -> SqlResult<()> {
        for owner in [segment.id, segment.id + TOMBSTONE_SEGMENTS] {
            let (first, next) = (first_key_of(owner), first_key_of(owner + 1));
            self.data
                .clear(writer, &[Value::BigInt(first)], &[Value::BigInt(next - 1)])?;
        }
        let id = [Value::BigInt(i64::from(segment.id))];
        self.index.clear(writer, &id, &id)
    }

    fn merged(
        &self,
        reader: &dyn KeyValueRead,
        segments: &[&Segment],
        is_whole: bool,
    ) -> SqlResult<PendingTerms> {
        let mut merged = PendingTerms::new();
        for segment in segments {
            let gone = self.tombstones(reader, segment)?;
            let mut terms = SegmentReader::open(self, reader, segment, segment.first_page)?;
            while terms.next_term()? {
                crate::cancel::check()?;
                let rows = merged.entry(terms.term.clone()).or_default();
                terms.postings(&mut |rowid, posting| {
                    if !gone.contains(&rowid) {
                        merge_posting(rows, rowid, posting);
                    }
                })?;
            }
        }
        if is_whole {
            for rows in merged.values_mut() {
                rows.retain(|_, posting| posting.holds);
                for posting in rows.values_mut() {
                    posting.deletes = false;
                }
            }
            merged.retain(|_, rows| !rows.is_empty());
        }
        Ok(merged)
    }

    fn merge_level(
        &self,
        writer: &mut dyn KeyValueWrite,
        structure: &mut Structure,
        level: usize,
    ) -> SqlResult<()> {
        let going = std::mem::take(&mut structure.levels[level]).segments;
        let is_whole = structure.levels[level + 1..]
            .iter()
            .all(|older| older.segments.is_empty());
        let newest_first: Vec<&Segment> = going.iter().rev().collect();
        let merged = self.merged(writer, &newest_first, is_whole)?;
        for segment in &going {
            self.drop_segment(writer, segment)?;
        }
        if structure.levels.len() == level + 1 {
            structure.levels.push(Level::default());
        }
        if !merged.is_empty() {
            let segment = self.write_segment(writer, structure, &merged, origins_of(&going))?;
            structure.levels[level + 1].segments.push(segment);
        }
        Ok(())
    }

    /// Merges every segment into one.
    pub(crate) fn optimize(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        let mut structure = self.structure(writer)?;
        let every: Vec<Segment> = structure.newest_first().cloned().collect();
        if every.len() < 2 {
            return Ok(());
        }
        let merged = self.merged(writer, &every.iter().collect::<Vec<_>>(), true)?;
        for segment in &every {
            self.drop_segment(writer, segment)?;
        }
        let depth = structure.levels.len();
        structure.levels = vec![Level::default(); depth];
        if !merged.is_empty() {
            let segment =
                self.write_segment(writer, &mut structure, &merged, origins_of(&every))?;
            if let Some(oldest) = structure.levels.last_mut() {
                oldest.segments.push(segment);
            }
        }
        self.keep_structure(writer, &structure)
    }

    /// Every term of the index with its rows.
    pub(crate) fn every_term(&self, reader: &dyn KeyValueRead) -> SqlResult<PendingTerms> {
        let structure = self.structure(reader)?;
        self.merged(reader, &structure.newest_first().collect::<Vec<_>>(), true)
    }

    pub(crate) fn detail(&self) -> Detail {
        self.detail
    }
}

fn origins_of(segments: &[Segment]) -> (u64, u64) {
    let first = segments.iter().map(|segment| segment.first_origin).min();
    let last = segments.iter().map(|segment| segment.last_origin).max();
    (first.unwrap_or(0), last.unwrap_or(0))
}

/// Adds what an older segment says of a row to what newer ones said.
fn merge_posting(rows: &mut Postings, rowid: i64, older: Posting) {
    match rows.entry(rowid) {
        std::collections::btree_map::Entry::Vacant(place) => {
            place.insert(older);
        }
        std::collections::btree_map::Entry::Occupied(mut place) => {
            let newer = place.get_mut();
            newer.deletes |= older.deletes;
        }
    }
}

/// The tokens of a row's columns as postings of their terms, with those of the prefix indexes.
pub(crate) fn add_row(
    pending: &mut PendingTerms,
    rowid: i64,
    places: &HashMap<String, Vec<Place>>,
    prefixes: &[usize],
    detail: Detail,
    adds: bool,
) {
    let mut note = |term: Vec<u8>, places: &[Place]| {
        let posting = pending.entry(term).or_default().entry(rowid).or_default();
        if adds {
            posting.holds = true;
            posting.places = encode_places(places, detail);
        } else {
            *posting = Posting {
                deletes: true,
                ..Posting::default()
            };
        }
    };
    for (token, found) in places {
        let mut term = vec![MAIN_INDEX];
        term.extend_from_slice(token.as_bytes());
        note(term, found);
    }
    for (at, length) in prefixes.iter().enumerate() {
        let mut starts: BTreeMap<&str, Vec<Place>> = BTreeMap::new();
        for (token, found) in places {
            if let Some(start) = start_of(token, *length) {
                starts.entry(start).or_default().extend_from_slice(found);
            }
        }
        for (start, mut found) in starts {
            found.sort_unstable();
            let mut term = vec![prefix_mark(at)];
            term.extend_from_slice(start.as_bytes());
            note(term, &found);
        }
    }
}

/// The first `length` characters of `token`, when it has as many.
pub(crate) fn start_of(token: &str, length: usize) -> Option<&str> {
    if length == 0 {
        return None;
    }
    let (at, last) = token.char_indices().nth(length - 1)?;
    token.get(..at + last.len_utf8())
}

/// The byte before the terms of the prefix index at this place.
pub(crate) fn prefix_mark(at: usize) -> u8 {
    MAIN_INDEX + 1 + u8::try_from(at).unwrap_or(u8::MAX - MAIN_INDEX - 1)
}
