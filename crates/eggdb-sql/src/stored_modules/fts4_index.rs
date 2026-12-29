//! FTS3's and FTS4's inverted index in the `%_segdir` and `%_segments` tables, from the format
//! SQLite's documentation gives (<https://sqlite.org/fts3.html>, "Data Structures"): segments
//! are b+trees of terms, each with the documents that hold it and the places it stands at.

use super::fts5_index::Place;
use super::{Shadow, common_prefix, malformed};
use crate::error::SqlResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::collections::BTreeMap;

const NODE_BYTES: usize = 2013;
const SEGMENTS_PER_LEVEL: i64 = 16;
const LEVELS_PER_INDEX: i64 = 1024;
const COLUMN_MARK: u64 = 1;
const POSITION_OFFSET: u64 = 2;
const DEEPEST_TREE: usize = 32;

/// The documents of a term, those a segment deletes without a place.
pub(crate) type Documents = BTreeMap<i64, Vec<Place>>;

/// The documents of each term.
pub(crate) type Terms = BTreeMap<Vec<u8>, Documents>;

/// Reads a little-endian varint of FTS3's at `at`.
pub(crate) fn varint(bytes: &[u8], at: &mut usize) -> SqlResult<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *bytes.get(*at).ok_or_else(malformed)?;
        *at += 1;
        if shift < 64 {
            value |= u64::from(byte & 0x7f) << shift;
        }
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(malformed())
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn length(bytes: &[u8], at: &mut usize) -> SqlResult<usize> {
    let value = usize::try_from(varint(bytes, at)?).map_err(|_| malformed())?;
    if value > bytes.len() {
        return Err(malformed());
    }
    Ok(value)
}

fn encode_documents(documents: &Documents, newest_first: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut last: Option<i64> = None;
    let ordered: Vec<(&i64, &Vec<Place>)> = if newest_first {
        documents.iter().rev().collect()
    } else {
        documents.iter().collect()
    };
    for (document, places) in ordered {
        let step = match last {
            None => *document,
            Some(last) if newest_first => last.wrapping_sub(*document),
            Some(last) => document.wrapping_sub(last),
        };
        put_varint(&mut out, step as u64);
        last = Some(*document);
        let (mut column, mut before) = (0, 0);
        for (at, position) in places {
            if *at != column {
                put_varint(&mut out, COLUMN_MARK);
                put_varint(&mut out, u64::from(*at));
                (column, before) = (*at, 0);
            }
            put_varint(&mut out, u64::from(position - before) + POSITION_OFFSET);
            before = *position;
        }
        out.push(0);
    }
    out
}

fn decode_documents(bytes: &[u8], newest_first: bool) -> SqlResult<Documents> {
    let mut documents = Documents::new();
    let mut at = 0;
    let mut document = 0i64;
    let mut first = true;
    let narrow = |value: u64| u32::try_from(value).map_err(|_| malformed());
    while at < bytes.len() {
        let step = varint(bytes, &mut at)? as i64;
        document = match (first, newest_first) {
            (true, _) => step,
            (false, true) => document.wrapping_sub(step),
            (false, false) => document.wrapping_add(step),
        };
        first = false;
        let mut places = Vec::new();
        let (mut column, mut position) = (0u32, 0u32);
        loop {
            match varint(bytes, &mut at)? {
                0 => break,
                COLUMN_MARK => {
                    column = narrow(varint(bytes, &mut at)?)?;
                    position = 0;
                }
                step => {
                    position = position
                        .checked_add(narrow(step - POSITION_OFFSET)?)
                        .ok_or_else(malformed)?;
                    places.push((column, position));
                }
            }
        }
        documents.insert(document, places);
    }
    Ok(documents)
}

struct Segment {
    level: i64,
    place: i64,
    first_block: i64,
    last_leaf: i64,
    last_block: i64,
    root: Vec<u8>,
}

fn segment_of(row: Vec<Value>) -> SqlResult<Segment> {
    let whole = |at: usize| row.get(at).and_then(Value::as_integer).unwrap_or(0);
    let last_block = match row.get(4) {
        Some(Value::Text(text)) => text
            .split(' ')
            .next()
            .and_then(|block| block.parse().ok())
            .unwrap_or(0),
        _ => whole(4),
    };
    Ok(Segment {
        level: whole(0),
        place: whole(1),
        first_block: whole(2),
        last_leaf: whole(3),
        last_block,
        root: super::bytes_of(row.get(5).cloned().ok_or_else(malformed)?),
    })
}

struct LeafTerms<'b> {
    bytes: &'b [u8],
    at: usize,
    term: Vec<u8>,
    first: bool,
}

impl<'b> LeafTerms<'b> {
    fn of(bytes: &'b [u8]) -> SqlResult<Self> {
        let mut at = 0;
        if varint(bytes, &mut at)? != 0 {
            return Err(malformed());
        }
        Ok(Self {
            bytes,
            at,
            term: Vec::new(),
            first: true,
        })
    }

    fn next(&mut self) -> SqlResult<Option<&'b [u8]>> {
        if self.at >= self.bytes.len() {
            return Ok(None);
        }
        let kept = if self.first {
            0
        } else {
            length(self.bytes, &mut self.at)?
        };
        self.first = false;
        let more = length(self.bytes, &mut self.at)?;
        let end = self.at.checked_add(more).ok_or_else(malformed)?;
        let rest = self.bytes.get(self.at..end).ok_or_else(malformed)?;
        if kept > self.term.len() {
            return Err(malformed());
        }
        self.term.truncate(kept);
        self.term.extend_from_slice(rest);
        self.at = end;
        let size = length(self.bytes, &mut self.at)?;
        let end = self.at.checked_add(size).ok_or_else(malformed)?;
        let documents = self.bytes.get(self.at..end).ok_or_else(malformed)?;
        self.at = end;
        Ok(Some(documents))
    }
}

/// The child of an interior node whose terms may hold `term`.
fn child_for(node: &[u8], term: &[u8]) -> SqlResult<i64> {
    let mut at = 0;
    varint(node, &mut at)?;
    let mut child = varint(node, &mut at)? as i64;
    let mut held: Vec<u8> = Vec::new();
    let mut first = true;
    while at < node.len() {
        let kept = if first { 0 } else { length(node, &mut at)? };
        first = false;
        let more = length(node, &mut at)?;
        let end = at.checked_add(more).ok_or_else(malformed)?;
        let rest = node.get(at..end).ok_or_else(malformed)?;
        if kept > held.len() {
            return Err(malformed());
        }
        held.truncate(kept);
        held.extend_from_slice(rest);
        at = end;
        if held.as_slice() > term {
            break;
        }
        child += 1;
    }
    Ok(child)
}

/// The inverted index of one FTS3 or FTS4 table, for one of its prefix lengths and languages.
pub(crate) struct Index {
    directory: Shadow,
    blocks: Shadow,
    newest_first: bool,
}

impl Index {
    pub(crate) fn open(
        reader: &dyn KeyValueRead,
        table: &str,
        newest_first: bool,
    ) -> SqlResult<Self> {
        Ok(Self {
            directory: Shadow::open(reader, table, "segdir")?,
            blocks: Shadow::open(reader, table, "segments")?,
            newest_first,
        })
    }

    pub(crate) fn clear(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        self.directory.clear(writer, &[], &[])?;
        self.blocks.clear(writer, &[], &[])
    }

    fn block(&self, reader: &dyn KeyValueRead, block: i64) -> SqlResult<Vec<u8>> {
        self.blocks
            .blob(reader, &[Value::BigInt(block)], 1)?
            .ok_or_else(malformed)
    }

    /// The segments of index `number`, those with newer documents first.
    fn segments(&self, reader: &dyn KeyValueRead, number: i64) -> SqlResult<Vec<Segment>> {
        let first = number * LEVELS_PER_INDEX;
        let mut found = Vec::new();
        self.directory.scan(
            reader,
            &[Value::BigInt(first)],
            &[Value::BigInt(first + LEVELS_PER_INDEX - 1)],
            ScanDirection::Forward,
            &mut |row| {
                found.push(segment_of(row)?);
                Ok(true)
            },
        )?;
        found.sort_by(|a, b| a.level.cmp(&b.level).then(b.place.cmp(&a.place)));
        Ok(found)
    }

    fn visit(
        &self,
        reader: &dyn KeyValueRead,
        segment: &Segment,
        from: &[u8],
        sink: &mut dyn FnMut(&[u8], &[u8]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let mut visit_leaf = |bytes: &[u8]| -> SqlResult<bool> {
            let mut terms = LeafTerms::of(bytes)?;
            while let Some(documents) = terms.next()? {
                if terms.term.as_slice() >= from && !sink(&terms.term, documents)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        if segment.first_block == 0 {
            return visit_leaf(&segment.root).map(drop);
        }
        let mut node = segment.root.clone();
        let mut leaf = segment.first_block;
        for _ in 0..DEEPEST_TREE {
            let mut at = 0;
            let height = varint(&node, &mut at)?;
            if height == 0 {
                break;
            }
            leaf = child_for(&node, from)?;
            if height == 1 {
                break;
            }
            node = self.block(reader, leaf)?;
        }
        for block in leaf.max(segment.first_block)..=segment.last_leaf {
            crate::cancel::check()?;
            if !visit_leaf(&self.block(reader, block)?)? {
                break;
            }
        }
        Ok(())
    }

    /// The documents of each term that starts with `term`, or is it when `exact`.
    pub(crate) fn terms(
        &self,
        reader: &dyn KeyValueRead,
        number: i64,
        term: &[u8],
        exact: bool,
    ) -> SqlResult<Terms> {
        let mut found = Terms::new();
        for segment in self.segments(reader, number)? {
            self.visit(reader, &segment, term, &mut |held, documents| {
                let wanted = if exact {
                    held == term
                } else {
                    held.starts_with(term)
                };
                if wanted {
                    let known = found.entry(held.to_vec()).or_default();
                    for (document, places) in decode_documents(documents, self.newest_first)? {
                        known.entry(document).or_insert(places);
                    }
                }
                Ok(wanted && !exact)
            })?;
        }
        for documents in found.values_mut() {
            documents.retain(|_, places| !places.is_empty());
        }
        found.retain(|_, documents| !documents.is_empty());
        Ok(found)
    }

    /// Adds a segment of these terms to index `number`, merging the levels that are full.
    pub(crate) fn add(
        &self,
        writer: &mut dyn KeyValueWrite,
        number: i64,
        terms: &Terms,
    ) -> SqlResult<()> {
        if terms.is_empty() {
            return Ok(());
        }
        let mut level = number * LEVELS_PER_INDEX;
        let mut terms = terms.clone();
        loop {
            let segments = self.segments(writer, number)?;
            let here: Vec<&Segment> = segments
                .iter()
                .filter(|segment| segment.level == level)
                .collect();
            let place = here
                .iter()
                .map(|segment| segment.place + 1)
                .max()
                .unwrap_or(0);
            if place < SEGMENTS_PER_LEVEL {
                return self.write(writer, level, place, &terms);
            }
            for segment in &here {
                self.merge_into(writer, segment, &mut terms)?;
            }
            for segment in &here {
                self.drop_segment(writer, segment)?;
            }
            if segments.iter().all(|segment| segment.level <= level) {
                forget_deleted(&mut terms);
            }
            level += 1;
            if terms.is_empty() || level % LEVELS_PER_INDEX == 0 {
                return Ok(());
            }
        }
    }

    fn merge_into(
        &self,
        reader: &dyn KeyValueRead,
        segment: &Segment,
        terms: &mut Terms,
    ) -> SqlResult<()> {
        self.visit(reader, segment, &[], &mut |held, documents| {
            let known = terms.entry(held.to_vec()).or_default();
            for (document, places) in decode_documents(documents, self.newest_first)? {
                known.entry(document).or_insert(places);
            }
            Ok(true)
        })
    }

    fn drop_segment(&self, writer: &mut dyn KeyValueWrite, segment: &Segment) -> SqlResult<()> {
        if segment.first_block != 0 {
            let last = segment.last_block.max(segment.last_leaf);
            self.blocks.clear(
                writer,
                &[Value::BigInt(segment.first_block)],
                &[Value::BigInt(last)],
            )?;
        }
        self.directory.remove(
            writer,
            &[Value::BigInt(segment.level), Value::BigInt(segment.place)],
        )
    }

    /// Every term of index `number` with its documents.
    pub(crate) fn every_term(&self, reader: &dyn KeyValueRead, number: i64) -> SqlResult<Terms> {
        let mut terms = Terms::new();
        for segment in self.segments(reader, number)? {
            self.merge_into(reader, &segment, &mut terms)?;
        }
        forget_deleted(&mut terms);
        Ok(terms)
    }

    /// Merges the segments of index `number` into one.
    pub(crate) fn optimize(&self, writer: &mut dyn KeyValueWrite, number: i64) -> SqlResult<bool> {
        let segments = self.segments(writer, number)?;
        if segments.len() < 2 {
            return Ok(false);
        }
        let terms = self.every_term(writer, number)?;
        let level = segments
            .iter()
            .map(|segment| segment.level)
            .max()
            .unwrap_or(0);
        for segment in &segments {
            self.drop_segment(writer, segment)?;
        }
        if !terms.is_empty() {
            self.write(writer, level, 0, &terms)?;
        }
        Ok(true)
    }

    fn write(
        &self,
        writer: &mut dyn KeyValueWrite,
        level: i64,
        place: i64,
        terms: &Terms,
    ) -> SqlResult<()> {
        let mut leaves: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut node = vec![0u8];
        let mut separator = Vec::new();
        let mut last: Vec<u8> = Vec::new();
        for (term, documents) in terms {
            let list = encode_documents(documents, self.newest_first);
            if node.len() > 1 && node.len() + term.len() + list.len() + 12 > NODE_BYTES {
                leaves.push((
                    std::mem::take(&mut separator),
                    std::mem::replace(&mut node, vec![0]),
                ));
                let shared = common_prefix(&last, term);
                separator = term[..term.len().min(shared + 1)].to_vec();
            }
            if node.len() == 1 {
                put_varint(&mut node, term.len() as u64);
                node.extend_from_slice(term);
            } else {
                let shared = common_prefix(&last, term);
                put_varint(&mut node, shared as u64);
                put_varint(&mut node, (term.len() - shared) as u64);
                node.extend_from_slice(&term[shared..]);
            }
            put_varint(&mut node, list.len() as u64);
            node.extend_from_slice(&list);
            last.clone_from(term);
        }
        leaves.push((separator, node));
        let entry = |blocks: [i64; 3], root: Vec<u8>| {
            [
                Value::BigInt(level),
                Value::BigInt(place),
                Value::BigInt(blocks[0]),
                Value::BigInt(blocks[1]),
                Value::BigInt(blocks[2]),
                Value::Bytea(root),
            ]
        };
        if let [(_, root)] = leaves.as_slice() {
            return self.directory.put(writer, &entry([0; 3], root.clone()));
        }
        let first = self.blocks.last_key(writer)? + 1;
        let mut next = first;
        let mut nodes = leaves;
        let mut height = 0u64;
        let mut last_leaf = first;
        loop {
            let first_here = next;
            for (_, node) in &nodes {
                self.blocks
                    .put(writer, &[Value::BigInt(next), Value::Bytea(node.clone())])?;
                next += 1;
            }
            if height == 0 {
                last_leaf = next - 1;
            }
            let above = parents_of(&nodes, first_here, height + 1);
            height += 1;
            if let [(_, root)] = above.as_slice() {
                return self
                    .directory
                    .put(writer, &entry([first, last_leaf, next - 1], root.clone()));
            }
            nodes = above;
        }
    }
}

/// The nodes above `nodes`, whose blocks start at `first`, each with its own separator.
fn parents_of(nodes: &[(Vec<u8>, Vec<u8>)], first: i64, height: u64) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut above: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut held: Option<Vec<u8>> = None;
    for (block, (separator, _)) in (first..).zip(nodes) {
        let fits = above
            .last()
            .is_some_and(|(_, parent)| parent.len() + separator.len() + 12 <= NODE_BYTES);
        let Some((_, parent)) = above.last_mut().filter(|_| fits) else {
            let mut parent = Vec::new();
            put_varint(&mut parent, height);
            put_varint(&mut parent, block as u64);
            above.push((separator.clone(), parent));
            held = None;
            continue;
        };
        match &held {
            None => {
                put_varint(parent, separator.len() as u64);
                parent.extend_from_slice(separator);
            }
            Some(before) => {
                let shared = common_prefix(before, separator);
                put_varint(parent, shared as u64);
                put_varint(parent, (separator.len() - shared) as u64);
                parent.extend_from_slice(&separator[shared..]);
            }
        }
        held = Some(separator.clone());
    }
    above
}

fn forget_deleted(terms: &mut Terms) {
    for documents in terms.values_mut() {
        documents.retain(|_, places| !places.is_empty());
    }
    terms.retain(|_, documents| !documents.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_are_little_endian() {
        for value in [0, 1, 127, 128, 300, u64::MAX] {
            let mut bytes = Vec::new();
            put_varint(&mut bytes, value);
            let mut at = 0;
            assert_eq!(varint(&bytes, &mut at).unwrap(), value);
            assert_eq!(at, bytes.len());
        }
        let mut bytes = Vec::new();
        put_varint(&mut bytes, 300);
        assert_eq!(bytes, [0xac, 0x02]);
        assert!(varint(&[0x80], &mut 0).is_err());
    }

    #[test]
    fn documents_read_back_in_either_order() {
        let documents = Documents::from([
            (3, vec![(0, 0), (0, 7), (2, 1)]),
            (9, vec![(1, 4)]),
            (12, Vec::new()),
        ]);
        for newest_first in [false, true] {
            let bytes = encode_documents(&documents, newest_first);
            assert_eq!(decode_documents(&bytes, newest_first).unwrap(), documents);
        }
        assert_eq!(
            encode_documents(&Documents::from([(3, vec![(0, 0), (1, 1)])]), false),
            [3, 2, 1, 1, 3, 0]
        );
    }

    #[test]
    fn an_interior_node_sends_a_term_to_its_child() {
        let nodes: Vec<(Vec<u8>, Vec<u8>)> = ["", "ca", "co", "m"]
            .iter()
            .map(|separator| (separator.as_bytes().to_vec(), Vec::new()))
            .collect();
        let above = parents_of(&nodes, 10, 1);
        assert_eq!(above.len(), 1);
        let root = &above[0].1;
        assert_eq!(child_for(root, b"abc").unwrap(), 10);
        assert_eq!(child_for(root, b"cab").unwrap(), 11);
        assert_eq!(child_for(root, b"cz").unwrap(), 12);
        assert_eq!(child_for(root, b"zoo").unwrap(), 13);
    }
}
