use crate::bytes::{read_u16, read_u32, read_u64, write_u16, write_u32, write_u64};
use crate::error::FormatError;
use crate::format::{NO_PAGE, PAGE_HEADER_SIZE, PageHeader, PageType};
use crate::overflow::{OverflowReference, REFERENCE_BYTES};
#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::prelude::*;
use core::cmp::Ordering;

pub(crate) const LAYOUT: u8 = 1;
pub(crate) const MAX_HEIGHT: u8 = 48;

const fn at(absolute: usize) -> usize {
    absolute - PAGE_HEADER_SIZE
}

const COUNT: usize = at(16);
const PREFIX_LEN: usize = at(18);
const LOW_LEN: usize = at(20);
const HIGH_LEN: usize = at(22);
const LEVEL: usize = at(24);
const FIRST_RESERVED: usize = at(25);
const CELL_START: usize = at(28);
const RIGHT_CHILD: usize = at(32);
const GARBAGE: usize = at(40);
const SECOND_RESERVED: usize = at(44);
const FENCES: usize = at(48);
const TREE_HEADER_END: usize = 48;
const SLOT: usize = 2;
const LEAF_CELL_HEADER: usize = 4;
const INNER_CELL_HEADER: usize = 10;
const OVERFLOW_FLAG: u16 = 0x8000;
const OVERFLOW_LENGTH_FIELD: u16 = OVERFLOW_FLAG | REFERENCE_BYTES as u16;

pub(crate) fn max_key_bytes(page_size: usize) -> usize {
    page_size.next_power_of_two() / 8
}

pub(crate) fn max_inline_entry_bytes(page_size: usize) -> usize {
    page_size * 3 / 16 - 18
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StoredValue {
    Inline(Vec<u8>),
    Overflow(OverflowReference),
}

impl StoredValue {
    pub(crate) fn cell_bytes(&self) -> usize {
        match self {
            Self::Inline(value) => value.len(),
            Self::Overflow(_) => REFERENCE_BYTES,
        }
    }

    pub(crate) fn value_bytes(&self) -> u64 {
        match self {
            Self::Inline(value) => value.len() as u64,
            Self::Overflow(reference) => reference.value_bytes,
        }
    }

    fn as_leaf_value(&self) -> LeafValue<'_> {
        match self {
            Self::Inline(value) => LeafValue::Inline(value),
            Self::Overflow(reference) => LeafValue::Overflow(reference.encode()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum LeafValue<'a> {
    Inline(&'a [u8]),
    Overflow([u8; REFERENCE_BYTES]),
}

impl LeafValue<'_> {
    pub(crate) fn cell_bytes(&self) -> usize {
        match self {
            Self::Inline(value) => value.len(),
            Self::Overflow(_) => REFERENCE_BYTES,
        }
    }

    fn length_field(&self) -> u16 {
        match self {
            Self::Inline(value) => value.len() as u16,
            Self::Overflow(_) => OVERFLOW_LENGTH_FIELD,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Inline(value) => value,
            Self::Overflow(reference) => reference,
        }
    }

    fn write_cell(&self, body: &mut [u8], offset: usize, suffix: &[u8]) {
        write_u16(body, offset, suffix.len() as u16);
        write_u16(body, offset + 2, self.length_field());
        let key_start = offset + LEAF_CELL_HEADER;
        let value_start = key_start + suffix.len();
        body[key_start..value_start].copy_from_slice(suffix);
        let value = self.bytes();
        body[value_start..value_start + value.len()].copy_from_slice(value);
    }
}

pub(crate) fn header_for(level: u8, lsn: u64) -> PageHeader {
    PageHeader {
        page_type: if level == 0 {
            PageType::BTreeLeaf
        } else {
            PageType::BTreeInner
        },
        layout: LAYOUT,
        flags: 0,
        lsn,
    }
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

fn fence_prefix(low: &[u8], high: Option<&[u8]>) -> usize {
    high.map_or(0, |high| common_prefix(low, high))
}

pub(crate) fn shortest_separator(left: &[u8], right: &[u8]) -> Vec<u8> {
    let shared = common_prefix(left, right);
    right[..(shared + 1).min(right.len())].to_vec()
}

pub(crate) struct CellRef<'a> {
    pub(crate) key: &'a [u8],
    pub(crate) payload: &'a [u8],
    pub(crate) overflow: bool,
    pub(crate) offset: usize,
    pub(crate) len: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Shape {
    pub(crate) page: u64,
    pub(crate) level: u8,
    pub(crate) count: usize,
    pub(crate) prefix_len: usize,
    low_len: usize,
    high_len: Option<usize>,
    pub(crate) cell_start: usize,
    pub(crate) garbage: usize,
    right: u64,
    body_len: usize,
}

impl Shape {
    pub(crate) fn parse(page: u64, header: PageHeader, body: &[u8]) -> Result<Self, FormatError> {
        let corrupt = |problem| FormatError::CorruptTree { page, problem };
        if body.len() < FENCES {
            return Err(corrupt("the page is too small for a tree page"));
        }
        let level = body[LEVEL];
        let expected_type = if level == 0 {
            PageType::BTreeLeaf
        } else {
            PageType::BTreeInner
        };
        if header.page_type != expected_type {
            return Err(corrupt("the page type does not match the page's level"));
        }
        if header.layout != LAYOUT {
            return Err(corrupt("the page has an unknown layout"));
        }
        if level >= MAX_HEIGHT {
            return Err(corrupt("the page's level is above the height limit"));
        }
        if body[FIRST_RESERVED..CELL_START] != [0; 3] || body[SECOND_RESERVED..FENCES] != [0; 4] {
            return Err(corrupt("a reserved field is not zero"));
        }
        let page_size = body.len() + PAGE_HEADER_SIZE;
        let max_key = max_key_bytes(page_size);
        let count = usize::from(read_u16(body, COUNT));
        let prefix_len = usize::from(read_u16(body, PREFIX_LEN));
        let low_len = usize::from(read_u16(body, LOW_LEN));
        let high_len = match read_u16(body, HIGH_LEN) {
            0 => None,
            len => Some(usize::from(len)),
        };
        if low_len > max_key || high_len.is_some_and(|len| len > max_key) {
            return Err(corrupt("a fence key is longer than the key limit"));
        }
        if prefix_len > low_len || prefix_len > high_len.unwrap_or(0) {
            return Err(corrupt("the prefix is longer than a fence key"));
        }
        let cell_start = (read_u32(body, CELL_START) as usize)
            .checked_sub(PAGE_HEADER_SIZE)
            .ok_or(corrupt("the cell area starts inside the page header"))?;
        let right = read_u64(body, RIGHT_CHILD);
        if (level == 0) != (right == NO_PAGE) {
            return Err(corrupt(
                "the rightmost child does not match the page's level",
            ));
        }
        let shape = Self {
            page,
            level,
            count,
            prefix_len,
            low_len,
            high_len,
            cell_start,
            garbage: read_u32(body, GARBAGE) as usize,
            right,
            body_len: body.len(),
        };
        if shape.slots_end() > cell_start || cell_start > body.len() {
            return Err(corrupt(
                "the slots and the cell area overlap or leave the page",
            ));
        }
        if shape.garbage > body.len() - cell_start {
            return Err(corrupt("the unused cell bytes exceed the cell area"));
        }
        Ok(shape)
    }

    pub(crate) fn corrupt(&self, problem: &'static str) -> FormatError {
        FormatError::CorruptTree {
            page: self.page,
            problem,
        }
    }

    pub(crate) fn is_leaf(&self) -> bool {
        self.level == 0
    }

    pub(crate) fn has_fences(&self) -> bool {
        self.low_len != 0 || self.high_len.is_some()
    }

    pub(crate) fn has_high_fence(&self) -> bool {
        self.high_len.is_some()
    }

    pub(crate) fn used_bytes(&self) -> usize {
        PAGE_HEADER_SIZE + self.slots_end() + (self.body_len - self.cell_start - self.garbage)
    }

    pub(crate) fn merged_size(
        &self,
        body: &[u8],
        separator: &[u8],
        right: &Self,
        right_body: &[u8],
    ) -> usize {
        let low = (self.prefix(body), self.low_suffix(body));
        let high = right
            .high_suffix(right_body)
            .map(|high| (right.prefix(right_body), high));
        let prefix = high.map_or(0, |high| {
            low.0
                .iter()
                .chain(low.1)
                .zip(high.0.iter().chain(high.1))
                .take_while(|(a, b)| a == b)
                .count()
        });
        let fences = self.low_len + high.map_or(0, |(head, tail)| head.len() + tail.len() - prefix);
        let longer_keys = |shape: &Self| shape.count * shape.prefix_len.saturating_sub(prefix);
        let separator_cell = if self.is_leaf() {
            0
        } else {
            SLOT + INNER_CELL_HEADER + separator.len().saturating_sub(prefix)
        };
        TREE_HEADER_END
            + fences
            + self.entry_bytes()
            + longer_keys(self)
            + right.entry_bytes()
            + longer_keys(right)
            + separator_cell
    }

    fn entry_bytes(&self) -> usize {
        self.count * SLOT + (self.body_len - self.cell_start - self.garbage)
    }

    fn high_suffix_len(&self) -> usize {
        self.high_len.map_or(0, |len| len - self.prefix_len)
    }

    fn slots_start(&self) -> usize {
        FENCES + self.low_len + self.high_suffix_len()
    }

    pub(crate) fn slots_end(&self) -> usize {
        self.slots_start() + self.count * SLOT
    }

    fn free(&self) -> usize {
        self.cell_start - self.slots_end()
    }

    pub(crate) fn prefix<'a>(&self, body: &'a [u8]) -> &'a [u8] {
        &body[FENCES..FENCES + self.prefix_len]
    }

    pub(crate) fn low_suffix<'a>(&self, body: &'a [u8]) -> &'a [u8] {
        &body[FENCES + self.prefix_len..FENCES + self.low_len]
    }

    pub(crate) fn high_suffix<'a>(&self, body: &'a [u8]) -> Option<&'a [u8]> {
        let start = FENCES + self.low_len;
        self.high_len
            .map(|_| &body[start..start + self.high_suffix_len()])
    }

    pub(crate) fn key_suffix<'k>(
        &self,
        body: &[u8],
        key: &'k [u8],
    ) -> Result<&'k [u8], FormatError> {
        let outside = || self.corrupt("the key lies outside the page's fence keys");
        if key.get(..self.prefix_len) != Some(self.prefix(body)) {
            return Err(outside());
        }
        let suffix = &key[self.prefix_len..];
        if suffix < self.low_suffix(body) {
            return Err(outside());
        }
        if self.high_suffix(body).is_some_and(|high| suffix >= high) {
            return Err(outside());
        }
        Ok(suffix)
    }

    pub(crate) fn suffix_below<'k>(
        &self,
        body: &[u8],
        key: &'k [u8],
    ) -> Result<&'k [u8], FormatError> {
        let outside = || self.corrupt("no key below the one sought lies within the fence keys");
        if key.get(..self.prefix_len) != Some(self.prefix(body)) {
            return Err(outside());
        }
        let suffix = &key[self.prefix_len..];
        if suffix <= self.low_suffix(body) {
            return Err(outside());
        }
        if self.high_suffix(body).is_some_and(|high| suffix > high) {
            return Err(outside());
        }
        Ok(suffix)
    }

    pub(crate) fn cell_at<'a>(
        &self,
        body: &'a [u8],
        index: usize,
    ) -> Result<CellRef<'a>, FormatError> {
        let slot = self.slots_start() + index * SLOT;
        if index >= self.count {
            return Err(self.corrupt("a slot past the slot count was read"));
        }
        let outside = || self.corrupt("a cell lies outside the cell area");
        let offset = usize::from(read_u16(body, slot))
            .checked_sub(PAGE_HEADER_SIZE)
            .filter(|&offset| offset >= self.cell_start)
            .ok_or_else(outside)?;
        let header_len = if self.is_leaf() {
            LEAF_CELL_HEADER
        } else {
            INNER_CELL_HEADER
        };
        let header = body.get(offset..offset + header_len).ok_or_else(outside)?;
        let key_len = usize::from(read_u16(header, 0));
        let (payload_len, overflow) = if self.is_leaf() {
            let value_len = read_u16(header, 2);
            let overflow = value_len & OVERFLOW_FLAG != 0;
            if overflow && value_len != OVERFLOW_LENGTH_FIELD {
                return Err(self.corrupt("a large value's reference is not 16 bytes"));
            }
            (usize::from(value_len & !OVERFLOW_FLAG), overflow)
        } else {
            (0, false)
        };
        let key_start = offset + header_len;
        let len = header_len + key_len + payload_len;
        let key = body
            .get(key_start..key_start + key_len)
            .ok_or_else(outside)?;
        let payload = if self.is_leaf() {
            body.get(key_start + key_len..offset + len)
                .ok_or_else(outside)?
        } else {
            &header[2..10]
        };
        Ok(CellRef {
            key,
            payload,
            overflow,
            offset,
            len,
        })
    }

    pub(crate) fn overflow_reference(
        &self,
        cell: &CellRef<'_>,
    ) -> Result<Option<OverflowReference>, FormatError> {
        if !cell.overflow {
            return Ok(None);
        }
        OverflowReference::decode(cell.payload)
            .map(Some)
            .map_err(|problem| self.corrupt(problem))
    }

    pub(crate) fn stored_value(&self, cell: &CellRef<'_>) -> Result<StoredValue, FormatError> {
        Ok(match self.overflow_reference(cell)? {
            Some(reference) => StoredValue::Overflow(reference),
            None => StoredValue::Inline(cell.payload.to_vec()),
        })
    }

    pub(crate) fn child_at(&self, body: &[u8], index: usize) -> Result<u64, FormatError> {
        if self.is_leaf() {
            return Err(self.corrupt("a leaf page has no children"));
        }
        if index == self.count {
            return Ok(self.right);
        }
        let child = read_u64(self.cell_at(body, index)?.payload, 0);
        if child == NO_PAGE {
            return Err(self.corrupt("a child pointer is zero"));
        }
        Ok(child)
    }

    pub(crate) fn search(
        &self,
        body: &[u8],
        suffix: &[u8],
    ) -> Result<Result<usize, usize>, FormatError> {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            match self.cell_at(body, middle)?.key.cmp(suffix) {
                Ordering::Less => low = middle + 1,
                Ordering::Greater => high = middle,
                Ordering::Equal => return Ok(Ok(middle)),
            }
        }
        Ok(Err(low))
    }

    pub(crate) fn child_for(&self, body: &[u8], suffix: &[u8]) -> Result<u64, FormatError> {
        self.child_at(body, self.child_index_for(body, suffix)?)
    }

    pub(crate) fn child_index_for(&self, body: &[u8], suffix: &[u8]) -> Result<usize, FormatError> {
        Ok(match self.search(body, suffix)? {
            Ok(index) => index + 1,
            Err(index) => index,
        })
    }

    pub(crate) fn child_index_below(
        &self,
        body: &[u8],
        suffix: &[u8],
    ) -> Result<usize, FormatError> {
        Ok(match self.search(body, suffix)? {
            Ok(index) | Err(index) => index,
        })
    }

    pub(crate) fn validate(&self, body: &[u8]) -> Result<(), FormatError> {
        let low = self.low_suffix(body);
        if let Some(high) = self.high_suffix(body) {
            let ordered = match (low.first(), high.first()) {
                (None, Some(_)) => true,
                (Some(low), Some(high)) => low < high,
                _ => false,
            };
            if !ordered {
                return Err(
                    self.corrupt("the fence keys are out of order or share more than the prefix")
                );
            }
        }
        let page_size = self.body_len + PAGE_HEADER_SIZE;
        let max_key = max_key_bytes(page_size);
        let max_entry = max_inline_entry_bytes(page_size);
        let mut cells = Vec::new();
        cells
            .try_reserve_exact(self.count)
            .map_err(|_| self.corrupt("the page has too many slots"))?;
        let mut previous: Option<&[u8]> = None;
        for index in 0..self.count {
            let cell = self.cell_at(body, index)?;
            let key_len = self.prefix_len + cell.key.len();
            if key_len > max_key {
                return Err(self.corrupt("a key is longer than the key limit"));
            }
            if self.is_leaf() {
                if key_len + cell.payload.len() > max_entry {
                    return Err(self.corrupt("an entry is longer than the entry limit"));
                }
                self.overflow_reference(&cell)?;
            } else if read_u64(cell.payload, 0) == NO_PAGE {
                return Err(self.corrupt("a child pointer is zero"));
            }
            let in_order = match previous {
                Some(previous) => previous < cell.key,
                None if self.is_leaf() => cell.key >= low,
                None => cell.key > low,
            };
            if !in_order {
                return Err(self.corrupt(
                    "the keys are not in strictly increasing order within the fence keys",
                ));
            }
            previous = Some(cell.key);
            cells.push((cell.offset, cell.len));
        }
        if let (Some(last), Some(high)) = (previous, self.high_suffix(body))
            && last >= high
        {
            return Err(self.corrupt("a key is not below the high fence key"));
        }
        cells.sort_unstable();
        let mut end = self.cell_start;
        let mut used = 0;
        for (offset, len) in cells {
            if offset < end {
                return Err(self.corrupt("two cells overlap"));
            }
            end = offset + len;
            used += len;
        }
        if used + self.garbage != self.body_len - self.cell_start {
            return Err(self.corrupt("the cell area's used and unused bytes do not add up"));
        }
        Ok(())
    }

    pub(crate) fn leaf_fits(&self, suffix_len: usize, value: &LeafValue<'_>) -> bool {
        self.free() >= SLOT + LEAF_CELL_HEADER + suffix_len + value.cell_bytes()
    }

    pub(crate) fn fits_with_high_fence(&self, body: &[u8], high: &[u8]) -> bool {
        let prefix = common_prefix(self.low_suffix(body), high);
        let page_size = self.body_len + PAGE_HEADER_SIZE;
        self.is_leaf()
            && !self.has_high_fence()
            && self.used_bytes() + high.len() - prefix <= page_size + prefix * self.count
    }

    pub(crate) fn take_high_fence(&self, body: &mut [u8], high: &[u8]) -> Result<(), FormatError> {
        if !self.fits_with_high_fence(body, high) {
            return Err(self.corrupt("a high fence key does not fit in the page"));
        }
        let old = body.to_vec();
        let low = self.low_suffix(&old);
        if high <= low {
            return Err(self.corrupt("a high fence key is not above the low fence key"));
        }
        let prefix = common_prefix(low, high);
        body[..FENCES].fill(0);
        write_u16(body, COUNT, self.count as u16);
        write_u16(body, PREFIX_LEN, prefix as u16);
        write_u16(body, LOW_LEN, low.len() as u16);
        write_u16(body, HIGH_LEN, high.len() as u16);
        let mut at = FENCES;
        for part in [low, &high[prefix..]] {
            body[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        let slots = at;
        let mut cell_start = body.len();
        for index in 0..self.count {
            let cell = self.cell_at(&old, index)?;
            if cell.key.get(..prefix) != Some(&high[..prefix]) || cell.key >= high {
                return Err(self.corrupt("a key is not below the new high fence key"));
            }
            let suffix = &cell.key[prefix..];
            let value = if cell.overflow {
                LeafValue::Overflow(
                    cell.payload
                        .try_into()
                        .map_err(|_| self.corrupt("a large value's reference is not 16 bytes"))?,
                )
            } else {
                LeafValue::Inline(cell.payload)
            };
            cell_start -= LEAF_CELL_HEADER + suffix.len() + value.cell_bytes();
            value.write_cell(body, cell_start, suffix);
            write_u16(
                body,
                slots + index * SLOT,
                (cell_start + PAGE_HEADER_SIZE) as u16,
            );
        }
        body[slots + self.count * SLOT..cell_start].fill(0);
        write_u32(body, CELL_START, (cell_start + PAGE_HEADER_SIZE) as u32);
        Ok(())
    }

    pub(crate) fn inner_fits(&self, suffix_len: usize) -> bool {
        self.free() >= SLOT + INNER_CELL_HEADER + suffix_len
    }

    pub(crate) fn insert_leaf(
        &mut self,
        body: &mut [u8],
        index: usize,
        suffix: &[u8],
        value: &LeafValue<'_>,
    ) {
        let len = LEAF_CELL_HEADER + suffix.len() + value.cell_bytes();
        let offset = self.open_slot(body, index, len);
        value.write_cell(body, offset, suffix);
    }

    pub(crate) fn insert_inner(
        &mut self,
        body: &mut [u8],
        index: usize,
        suffix: &[u8],
        child: u64,
    ) {
        let len = INNER_CELL_HEADER + suffix.len();
        let offset = self.open_slot(body, index, len);
        write_u16(body, offset, suffix.len() as u16);
        write_u64(body, offset + 2, child);
        body[offset + INNER_CELL_HEADER..offset + len].copy_from_slice(suffix);
    }

    fn open_slot(&mut self, body: &mut [u8], index: usize, len: usize) -> usize {
        self.cell_start -= len;
        let slot = self.slots_start() + index * SLOT;
        body.copy_within(slot..self.slots_end(), slot + SLOT);
        write_u16(body, slot, (self.cell_start + PAGE_HEADER_SIZE) as u16);
        self.count += 1;
        self.store_header(body);
        self.cell_start
    }

    pub(crate) fn remove(&mut self, body: &mut [u8], index: usize) -> Result<(), FormatError> {
        let cell = self.cell_at(body, index)?;
        let (offset, len) = (cell.offset, cell.len);
        body[offset..offset + len].fill(0);
        let slot = self.slots_start() + index * SLOT;
        body.copy_within(slot + SLOT..self.slots_end(), slot);
        self.count -= 1;
        let end = self.slots_end();
        body[end..end + SLOT].fill(0);
        if offset == self.cell_start {
            self.cell_start += len;
        } else {
            self.garbage += len;
        }
        self.store_header(body);
        Ok(())
    }

    pub(crate) fn overwrite_value(
        &self,
        body: &mut [u8],
        index: usize,
        value: &[u8],
    ) -> Result<(), FormatError> {
        let cell = self.cell_at(body, index)?;
        if cell.overflow || cell.payload.len() != value.len() {
            return Err(self.corrupt("a value was overwritten with one of another length"));
        }
        let start = cell.offset + cell.len - value.len();
        body[start..start + value.len()].copy_from_slice(value);
        Ok(())
    }

    pub(crate) fn set_child(
        &mut self,
        body: &mut [u8],
        index: usize,
        child: u64,
    ) -> Result<(), FormatError> {
        if self.is_leaf() {
            return Err(self.corrupt("a leaf page has no children"));
        }
        if index == self.count {
            self.right = child;
            write_u64(body, RIGHT_CHILD, child);
            return Ok(());
        }
        let offset = self.cell_at(body, index)?.offset;
        write_u64(body, offset + 2, child);
        Ok(())
    }

    fn store_header(&self, body: &mut [u8]) {
        write_u16(body, COUNT, self.count as u16);
        write_u32(
            body,
            CELL_START,
            (self.cell_start + PAGE_HEADER_SIZE) as u32,
        );
        write_u32(body, GARBAGE, self.garbage as u32);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) level: u8,
    pub(crate) low: Vec<u8>,
    pub(crate) high: Option<Vec<u8>>,
    pub(crate) keys: Vec<Vec<u8>>,
    pub(crate) values: Vec<StoredValue>,
    pub(crate) children: Vec<u64>,
}

pub(crate) struct Split {
    pub(crate) left: Node,
    pub(crate) separator: Vec<u8>,
    pub(crate) right: Node,
}

impl Node {
    pub(crate) fn empty_leaf() -> Self {
        Self {
            level: 0,
            low: Vec::new(),
            high: None,
            keys: Vec::new(),
            values: Vec::new(),
            children: Vec::new(),
        }
    }

    pub(crate) fn decode(shape: &Shape, body: &[u8]) -> Result<Self, FormatError> {
        let prefix = shape.prefix(body);
        let with_prefix = |suffix: &[u8]| [prefix, suffix].concat();
        let mut node = Self {
            level: shape.level,
            low: with_prefix(shape.low_suffix(body)),
            high: shape.high_suffix(body).map(with_prefix),
            keys: Vec::with_capacity(shape.count + 1),
            values: Vec::new(),
            children: Vec::new(),
        };
        for index in 0..shape.count {
            let cell = shape.cell_at(body, index)?;
            node.keys.push(with_prefix(cell.key));
            if shape.is_leaf() {
                node.values.push(shape.stored_value(&cell)?);
            } else {
                node.children.push(shape.child_at(body, index)?);
            }
        }
        if !shape.is_leaf() {
            node.children.push(shape.right);
        }
        Ok(node)
    }

    pub(crate) fn merge(mut self, separator: Vec<u8>, right: Self) -> Self {
        self.high = right.high;
        if self.level != 0 {
            self.keys.push(separator);
        }
        self.keys.extend(right.keys);
        self.values.extend(right.values);
        self.children.extend(right.children);
        self
    }

    pub(crate) fn size(&self) -> usize {
        size_of(
            self.level,
            &self.low,
            self.high.as_deref(),
            &self.keys,
            &self.values,
        )
    }

    pub(crate) fn encode(&self, page: u64, body: &mut [u8]) -> Result<(), FormatError> {
        let corrupt = |problem| FormatError::CorruptTree { page, problem };
        if self.size() > body.len() + PAGE_HEADER_SIZE {
            return Err(corrupt("the page's entries do not fit in it"));
        }
        let prefix = fence_prefix(&self.low, self.high.as_deref());
        if self
            .keys
            .iter()
            .any(|key| key.get(..prefix) != Some(&self.low[..prefix]))
        {
            return Err(corrupt("a key does not share the page's prefix"));
        }
        body[..FENCES].fill(0);
        write_u16(body, COUNT, self.keys.len() as u16);
        write_u16(body, PREFIX_LEN, prefix as u16);
        write_u16(body, LOW_LEN, self.low.len() as u16);
        write_u16(
            body,
            HIGH_LEN,
            self.high.as_ref().map_or(0, |high| high.len() as u16),
        );
        body[LEVEL] = self.level;
        if self.level != 0 {
            write_u64(
                body,
                RIGHT_CHILD,
                self.children.last().copied().unwrap_or(NO_PAGE),
            );
        }
        let mut at = FENCES;
        for part in [
            &self.low[..],
            self.high.as_deref().map_or(&[][..], |high| &high[prefix..]),
        ] {
            body[at..at + part.len()].copy_from_slice(part);
            at += part.len();
        }
        let slots = at;
        let mut cell_start = body.len();
        for (index, key) in self.keys.iter().enumerate() {
            let suffix = &key[prefix..];
            if self.level == 0 {
                let value = self.values[index].as_leaf_value();
                cell_start -= LEAF_CELL_HEADER + suffix.len() + value.cell_bytes();
                value.write_cell(body, cell_start, suffix);
            } else {
                cell_start -= INNER_CELL_HEADER + suffix.len();
                write_u16(body, cell_start, suffix.len() as u16);
                write_u64(body, cell_start + 2, self.children[index]);
                body[cell_start + INNER_CELL_HEADER..cell_start + INNER_CELL_HEADER + suffix.len()]
                    .copy_from_slice(suffix);
            }
            write_u16(
                body,
                slots + index * SLOT,
                (cell_start + PAGE_HEADER_SIZE) as u16,
            );
        }
        body[slots + self.keys.len() * SLOT..cell_start].fill(0);
        write_u32(body, CELL_START, (cell_start + PAGE_HEADER_SIZE) as u32);
        Ok(())
    }

    pub(crate) fn split(self, page_size: usize, inserted: usize) -> Option<Split> {
        let count = self.keys.len();
        if count < 2 {
            return None;
        }
        let mut candidates = Vec::with_capacity(count + 2);
        if self.level == 0 {
            if inserted + 1 == count && self.high.is_none() {
                candidates.push(count - 1);
            }
            if inserted == 0 && self.low.is_empty() {
                candidates.push(1);
            }
        }
        let middle = self.middle().clamp(1, count - 1);
        candidates.push(middle);
        candidates.extend(1..count);
        if self.level != 0 {
            candidates.push(0);
        }
        let (at, separator) = candidates
            .into_iter()
            .find_map(|at| self.separator_fitting(at, page_size).map(|sep| (at, sep)))?;
        Some(self.split_at(at, separator))
    }

    fn middle(&self) -> usize {
        let total: usize = (0..self.keys.len())
            .map(|index| self.entry_bytes(index))
            .sum();
        let mut running = 0;
        for index in 0..self.keys.len() {
            running += self.entry_bytes(index);
            if running * 2 >= total {
                return index + 1;
            }
        }
        self.keys.len() / 2
    }

    fn entry_bytes(&self, index: usize) -> usize {
        self.keys[index].len() + self.values.get(index).map_or(8, StoredValue::cell_bytes)
    }

    fn separator_fitting(&self, at: usize, page_size: usize) -> Option<Vec<u8>> {
        let (separator, right_keys) = if self.level == 0 {
            (
                shortest_separator(&self.keys[at - 1], &self.keys[at]),
                at..self.keys.len(),
            )
        } else {
            (self.keys[at].clone(), at + 1..self.keys.len())
        };
        let values = |range: core::ops::Range<usize>| {
            if self.level == 0 {
                &self.values[range]
            } else {
                &[]
            }
        };
        let left_size = size_of(
            self.level,
            &self.low,
            Some(&separator),
            &self.keys[..at],
            values(0..at),
        );
        let right_size = size_of(
            self.level,
            &separator,
            self.high.as_deref(),
            &self.keys[right_keys.clone()],
            values(right_keys),
        );
        (left_size <= page_size && right_size <= page_size).then_some(separator)
    }

    fn split_at(mut self, at: usize, separator: Vec<u8>) -> Split {
        let right_from = if self.level == 0 { at } else { at + 1 };
        let right_keys = self.keys.split_off(right_from);
        let right_values = if self.level == 0 {
            self.values.split_off(at)
        } else {
            Vec::new()
        };
        let right_children = if self.level == 0 {
            Vec::new()
        } else {
            self.keys.truncate(at);
            self.children.split_off(at + 1)
        };
        let right = Self {
            level: self.level,
            low: separator.clone(),
            high: self.high.take(),
            keys: right_keys,
            values: right_values,
            children: right_children,
        };
        self.high = Some(separator.clone());
        Split {
            left: self,
            separator,
            right,
        }
    }
}

fn size_of(
    level: u8,
    low: &[u8],
    high: Option<&[u8]>,
    keys: &[Vec<u8>],
    values: &[StoredValue],
) -> usize {
    let prefix = fence_prefix(low, high);
    let fences = low.len() + high.map_or(0, |high| high.len() - prefix);
    let cells: usize = keys
        .iter()
        .enumerate()
        .map(|(index, key)| {
            let suffix = key.len().saturating_sub(prefix);
            if level == 0 {
                SLOT + LEAF_CELL_HEADER
                    + suffix
                    + values.get(index).map_or(0, StoredValue::cell_bytes)
            } else {
                SLOT + INNER_CELL_HEADER + suffix
            }
        })
        .sum();
    TREE_HEADER_END + fences + cells
}
