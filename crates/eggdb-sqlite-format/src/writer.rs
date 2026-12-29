use crate::locks::PENDING_BYTE;
use crate::node::{Cell, Node, PageLayout, interior_key};
use crate::{
    HEADER_BYTES, INDEX_INTERIOR, INDEX_LEAF, MAGIC, Result, SqliteFormatError, SqliteRow,
    SqliteValue, TABLE_INTERIOR, TABLE_LEAF, TextEncoding,
};
use std::borrow::Cow;
use std::cmp::Ordering;

pub(crate) const WRITTEN_BY_VERSION: u32 = 3_045_000;
const MOST_FILE_BYTES: usize = 1 << 40;

/// How a key column compares text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyCollation {
    /// Byte by byte, in the file's encoding.
    #[default]
    Binary,
    /// With the 26 ASCII letters folded.
    NoCase,
    /// Without the spaces at the end.
    Rtrim,
    /// By a function of the program that uses the file.
    Own(OwnCollation),
}

/// A program's own order of text.
#[derive(Debug, Clone, Copy)]
pub struct OwnCollation {
    /// What the program knows the order by.
    pub number: u16,
    /// Compares two texts in the order of this number.
    pub compare: fn(u16, &str, &str) -> Ordering,
}

impl PartialEq for OwnCollation {
    fn eq(&self, other: &Self) -> bool {
        self.number == other.number
    }
}

impl Eq for OwnCollation {}

/// How one key column of an index sorts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyOrder {
    /// Whether the column sorts from the largest value to the smallest (`DESC`).
    pub descending: bool,
    /// How it compares text.
    pub collation: KeyCollation,
}

/// The parts of a new file that its tables don't decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileShape {
    /// The page size: a power of two from 512 to 65536.
    pub page_size: usize,
    /// How text is stored.
    pub encoding: TextEncoding,
    /// `PRAGMA user_version`.
    pub user_version: i32,
    /// `PRAGMA application_id`.
    pub application_id: i32,
}

impl Default for FileShape {
    fn default() -> Self {
        Self {
            page_size: 4096,
            encoding: TextEncoding::Utf8,
            user_version: 0,
            application_id: 0,
        }
    }
}

/// One object of a new SQLite file, written in the order given, as `sqlite_schema` lists it.
#[derive(Debug, Clone, PartialEq)]
pub enum SqliteObject {
    /// A rowid table and its rows.
    Table {
        /// The table's name.
        name: String,
        /// Its `CREATE TABLE` statement.
        sql: String,
        /// Its rows, in any order; their rowids must differ.
        rows: Vec<SqliteRow>,
    },
    /// A `WITHOUT ROWID` table and its rows, kept in an index b-tree ordered by the primary key.
    WithoutRowidTable {
        /// The table's name.
        name: String,
        /// Its `CREATE TABLE` statement.
        sql: String,
        /// Its rows' values in column order, in any order; their primary keys must differ.
        rows: Vec<Vec<SqliteValue>>,
        /// The positions of the primary key's columns, in key order.
        primary_key: Vec<usize>,
        /// How each primary key column sorts, in key order; a missing one sorts ascending.
        orders: Vec<KeyOrder>,
    },
    /// An index of a table and its entries.
    Index {
        /// The index's name.
        name: String,
        /// The table it indexes.
        table: String,
        /// Its `CREATE INDEX` statement; `None` for an index a constraint made.
        sql: Option<String>,
        /// One entry per row: the key columns' values followed by the row's rowid.
        entries: Vec<Vec<SqliteValue>>,
        /// How each key column sorts, in key order; a missing one sorts ascending.
        orders: Vec<KeyOrder>,
    },
    /// A view.
    View {
        /// The view's name.
        name: String,
        /// Its `CREATE VIEW` statement.
        sql: String,
    },
    /// A trigger.
    Trigger {
        /// The trigger's name.
        name: String,
        /// The table or view it fires on.
        table: String,
        /// Its `CREATE TRIGGER` statement.
        sql: String,
    },
}

/// The bytes of a new SQLite database file, version 3, holding `objects`: 4,096-byte pages,
/// UTF-8 text, rollback journal mode, and no free pages.
///
/// # Errors
/// Two rows share a key, or the file would be larger than 1 TiB.
pub fn write_database(objects: &[SqliteObject]) -> Result<Vec<u8>> {
    write_database_as(objects, FileShape::default())
}

/// As [`write_database`], with the page size, text encoding and header values of `shape`.
///
/// # Errors
/// As for [`write_database`], or the page size is not one SQLite has.
pub fn write_database_as(objects: &[SqliteObject], shape: FileShape) -> Result<Vec<u8>> {
    let mut pages = Pages::new(shape)?;
    let mut schema = Vec::with_capacity(objects.len());
    for object in objects {
        schema.push(match object {
            SqliteObject::Table { name, sql, rows } => {
                let root = table_tree(&mut pages, rows.clone(), None)?;
                schema_row("table", name, name, root, Some(sql))
            }
            SqliteObject::Index {
                name,
                table,
                sql,
                entries,
                orders,
            } => {
                let root = index_tree(&mut pages, entries, orders)?;
                schema_row("index", name, table, root, sql.as_ref())
            }
            SqliteObject::WithoutRowidTable {
                name,
                sql,
                rows,
                primary_key,
                orders,
            } => {
                let entries = without_rowid_records(rows, primary_key, shape.encoding)?;
                let root = index_tree(&mut pages, &entries, orders)?;
                schema_row("table", name, name, root, Some(sql))
            }
            SqliteObject::View { name, sql } => schema_row("view", name, name, 0, Some(sql)),
            SqliteObject::Trigger { name, table, sql } => {
                schema_row("trigger", name, table, 0, Some(sql))
            }
        });
    }
    let rows = schema
        .into_iter()
        .zip(1i64..)
        .map(|(values, rowid)| SqliteRow { rowid, values })
        .collect();
    table_tree(&mut pages, rows, Some(1))?;
    pages.finish()
}

fn without_rowid_records(
    rows: &[Vec<SqliteValue>],
    primary_key: &[usize],
    encoding: TextEncoding,
) -> Result<Vec<Vec<SqliteValue>>> {
    let columns = rows.first().map_or(0, Vec::len);
    if primary_key.is_empty()
        || primary_key.iter().any(|at| *at >= columns.max(1))
        || (1..primary_key.len()).any(|at| primary_key[..at].contains(&primary_key[at]))
    {
        return Err(SqliteFormatError::Damaged(
            "a WITHOUT ROWID table's primary key does not fit its columns".to_owned(),
        ));
    }
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != columns {
            return Err(SqliteFormatError::Damaged(
                "the rows of a WITHOUT ROWID table differ in length".to_owned(),
            ));
        }
        let mut record: Vec<SqliteValue> = primary_key.iter().map(|at| row[*at].clone()).collect();
        record.extend(
            row.iter()
                .enumerate()
                .filter(|(at, _)| !primary_key.contains(at))
                .map(|(_, value)| value.clone()),
        );
        records.push(record);
    }
    let width = primary_key.len();
    let mut keys: Vec<&[SqliteValue]> = records.iter().map(|record| &record[..width]).collect();
    keys.sort_by(|left, right| compare_entries(left, right, &[], encoding));
    if keys
        .windows(2)
        .any(|pair| compare_entries(pair[0], pair[1], &[], encoding) == Ordering::Equal)
    {
        return Err(SqliteFormatError::Damaged(
            "two rows of a WITHOUT ROWID table share a primary key".to_owned(),
        ));
    }
    Ok(records)
}

fn schema_row(
    kind: &str,
    name: &str,
    table: &str,
    root: u32,
    sql: Option<&String>,
) -> Vec<SqliteValue> {
    vec![
        SqliteValue::Text(kind.to_owned()),
        SqliteValue::Text(name.to_owned()),
        SqliteValue::Text(table.to_owned()),
        SqliteValue::Integer(i64::from(root)),
        sql.map_or(SqliteValue::Null, |text| SqliteValue::Text(text.clone())),
    ]
}

fn too_large() -> SqliteFormatError {
    SqliteFormatError::Unsupported("a database larger than 1 TiB".to_owned())
}

struct Pages {
    pages: Vec<Vec<u8>>,
    layout: PageLayout,
    shape: FileShape,
}

impl Pages {
    fn new(shape: FileShape) -> Result<Self> {
        if !(512..=65_536).contains(&shape.page_size) || !shape.page_size.is_power_of_two() {
            return Err(SqliteFormatError::Unsupported(format!(
                "a page size of {}",
                shape.page_size
            )));
        }
        Ok(Self {
            pages: vec![vec![0; shape.page_size]],
            layout: PageLayout {
                page_size: shape.page_size,
                usable: shape.page_size,
            },
            shape,
        })
    }

    fn allocate(&mut self) -> Result<u32> {
        if self.pages.len() >= MOST_FILE_BYTES / self.layout.page_size {
            return Err(too_large());
        }
        self.pages.push(vec![0; self.layout.page_size]);
        if (self.pages.len() - 1) as u64 == PENDING_BYTE / self.layout.page_size as u64 {
            self.pages.push(vec![0; self.layout.page_size]);
        }
        u32::try_from(self.pages.len()).map_err(|_| too_large())
    }

    fn page(&mut self, number: u32) -> Result<&mut Vec<u8>> {
        (number as usize)
            .checked_sub(1)
            .and_then(|index| self.pages.get_mut(index))
            .ok_or_else(too_large)
    }

    fn put(&mut self, number: u32, node: &Node) -> Result<()> {
        let layout = self.layout;
        node.encode(layout, number, self.page(number)?)
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        let count = u32::try_from(self.pages.len()).map_err(|_| too_large())?;
        let header = file_header(self.shape, count);
        self.pages[0][..HEADER_BYTES].copy_from_slice(&header);
        Ok(self.pages.concat())
    }
}

pub(crate) fn file_header(shape: FileShape, page_count: u32) -> [u8; HEADER_BYTES] {
    let mut header = [0u8; HEADER_BYTES];
    header[..16].copy_from_slice(MAGIC);
    let page_size = u16::try_from(shape.page_size).unwrap_or(1);
    header[16..18].copy_from_slice(&page_size.to_be_bytes());
    header[18] = 1;
    header[19] = 1;
    header[20] = 0;
    header[21] = 64;
    header[22] = 32;
    header[23] = 32;
    let encoding: u32 = match shape.encoding {
        TextEncoding::Utf8 => 1,
        TextEncoding::Utf16Le => 2,
        TextEncoding::Utf16Be => 3,
    };
    for (at, value) in [
        (24, 1),
        (28, page_count),
        (40, 1),
        (44, 4),
        (56, encoding),
        (60, shape.user_version as u32),
        (68, shape.application_id as u32),
        (92, 1),
        (96, WRITTEN_BY_VERSION),
    ] {
        header[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
    }
    header
}

/// The one page of a new database without tables.
pub(crate) fn empty_database(shape: FileShape) -> Result<Vec<u8>> {
    write_database_as(&[], shape)
}

pub(crate) fn put_varint(out: &mut Vec<u8>, value: u64) {
    if value > 0x00ff_ffff_ffff_ffff {
        let mut bytes = [0u8; 9];
        bytes[8] = value.to_be_bytes()[7];
        let mut rest = value >> 8;
        for slot in bytes[..8].iter_mut().rev() {
            *slot = rest.to_be_bytes()[7] & 0x7f | 0x80;
            rest >>= 7;
        }
        out.extend_from_slice(&bytes);
        return;
    }
    let mut groups = Vec::with_capacity(8);
    let mut rest = value;
    loop {
        groups.push(rest.to_be_bytes()[7] & 0x7f);
        rest >>= 7;
        if rest == 0 {
            break;
        }
    }
    let last = groups.len() - 1;
    for (position, group) in groups.iter().rev().enumerate() {
        out.push(if position < last {
            group | 0x80
        } else {
            *group
        });
    }
}

fn varint_bytes(value: u64) -> usize {
    let mut out = Vec::with_capacity(9);
    put_varint(&mut out, value);
    out.len()
}

fn length(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

pub(crate) fn text_bytes(text: &str, encoding: TextEncoding) -> Cow<'_, [u8]> {
    match encoding {
        TextEncoding::Utf8 => Cow::Borrowed(text.as_bytes()),
        TextEncoding::Utf16Le => {
            Cow::Owned(text.encode_utf16().flat_map(u16::to_le_bytes).collect())
        }
        TextEncoding::Utf16Be => {
            Cow::Owned(text.encode_utf16().flat_map(u16::to_be_bytes).collect())
        }
    }
}

fn serial_of(value: &SqliteValue, encoding: TextEncoding) -> (u64, Vec<u8>) {
    match value {
        SqliteValue::Null => (0, Vec::new()),
        SqliteValue::Integer(0) => (8, Vec::new()),
        SqliteValue::Integer(1) => (9, Vec::new()),
        SqliteValue::Integer(number) => {
            let (serial, width) = match *number {
                -0x80..=0x7f => (1, 1),
                -0x8000..=0x7fff => (2, 2),
                -0x80_0000..=0x7f_ffff => (3, 3),
                -0x8000_0000..=0x7fff_ffff => (4, 4),
                -0x8000_0000_0000..=0x7fff_ffff_ffff => (5, 6),
                _ => (6, 8),
            };
            (serial, number.to_be_bytes()[8 - width..].to_vec())
        }
        SqliteValue::Real(number) if number.is_nan() => (0, Vec::new()),
        SqliteValue::Real(number) => (7, number.to_be_bytes().to_vec()),
        SqliteValue::Text(text) => {
            let bytes = text_bytes(text, encoding).into_owned();
            (13 + 2 * length(bytes.len()), bytes)
        }
        SqliteValue::Blob(bytes) => (12 + 2 * length(bytes.len()), bytes.clone()),
    }
}

/// The record SQLite stores for `values`: its header of serial types, then the values' bodies.
pub fn encode_record(values: &[SqliteValue]) -> Vec<u8> {
    encode_record_in(values, TextEncoding::Utf8)
}

/// As [`encode_record`], for a file that stores text in `encoding`.
pub fn encode_record_in(values: &[SqliteValue], encoding: TextEncoding) -> Vec<u8> {
    let serials: Vec<(u64, Vec<u8>)> = values
        .iter()
        .map(|value| serial_of(value, encoding))
        .collect();
    let types_bytes: usize = serials
        .iter()
        .map(|(serial, _)| varint_bytes(*serial))
        .sum();
    let mut header_bytes = types_bytes + 1;
    while types_bytes + varint_bytes(length(header_bytes)) != header_bytes {
        header_bytes = types_bytes + varint_bytes(length(header_bytes));
    }
    let body_bytes: usize = serials.iter().map(|(_, body)| body.len()).sum();
    let mut record = Vec::with_capacity(header_bytes + body_bytes);
    put_varint(&mut record, length(header_bytes));
    for (serial, _) in &serials {
        put_varint(&mut record, *serial);
    }
    for (_, body) in serials {
        record.extend_from_slice(&body);
    }
    record
}

fn spilled(pages: &mut Pages, kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
    let local = pages.layout.local_bytes(kind, payload.len());
    let mut out = payload[..local].to_vec();
    if local == payload.len() {
        return Ok(out);
    }
    let chunks: Vec<&[u8]> = payload[local..].chunks(pages.layout.usable - 4).collect();
    let numbers = chunks
        .iter()
        .map(|_| pages.allocate())
        .collect::<Result<Vec<u32>>>()?;
    for (position, chunk) in chunks.iter().enumerate() {
        let next = numbers.get(position + 1).copied().unwrap_or(0);
        let page = pages.page(numbers[position])?;
        page[..4].copy_from_slice(&next.to_be_bytes());
        page[4..4 + chunk.len()].copy_from_slice(chunk);
    }
    out.extend_from_slice(&numbers[0].to_be_bytes());
    Ok(out)
}

fn write_node(pages: &mut Pages, node: &Node) -> Result<u32> {
    let number = pages.allocate()?;
    pages.put(number, node)?;
    Ok(number)
}

fn write_root(pages: &mut Pages, node: &Node, root: Option<u32>) -> Result<u32> {
    match root {
        Some(number) => {
            pages.put(number, node)?;
            Ok(number)
        }
        None => write_node(pages, node),
    }
}

fn table_tree(pages: &mut Pages, mut rows: Vec<SqliteRow>, root: Option<u32>) -> Result<u32> {
    rows.sort_by_key(|row| row.rowid);
    if rows.windows(2).any(|pair| pair[0].rowid == pair[1].rowid) {
        return Err(SqliteFormatError::Damaged(
            "two rows of a table share a rowid".to_owned(),
        ));
    }
    let capacity = pages.layout.capacity(root.unwrap_or(2));
    let mut level: Vec<(Node, i64)> = Vec::new();
    let mut node = Node::empty_leaf(TABLE_LEAF);
    let mut used = node.space();
    let mut last_rowid = 0i64;
    for row in &rows {
        let payload = encode_record_in(&row.values, pages.shape.encoding);
        let mut body = Vec::new();
        put_varint(&mut body, length(payload.len()));
        put_varint(&mut body, row.rowid as u64);
        body.extend_from_slice(&spilled(pages, TABLE_LEAF, &payload)?);
        let cell = Cell { child: None, body };
        if used + cell.space() > capacity && !node.cells.is_empty() {
            let full = std::mem::replace(&mut node, Node::empty_leaf(TABLE_LEAF));
            level.push((full, last_rowid));
            used = node.space();
        }
        used += cell.space();
        node.cells.push(cell);
        last_rowid = row.rowid;
    }
    level.push((node, last_rowid));
    loop {
        if level.len() == 1 {
            return write_root(pages, &level[0].0, root);
        }
        let mut children = Vec::with_capacity(level.len());
        for (node, key) in &level {
            children.push((write_node(pages, node)?, *key));
        }
        level = table_interior_level(&children, capacity);
    }
}

fn table_interior_level(children: &[(u32, i64)], capacity: usize) -> Vec<(Node, i64)> {
    let cell_of = |(page, key): (u32, i64)| Cell {
        child: Some(page),
        body: interior_key(key),
    };
    let header = Node {
        kind: TABLE_INTERIOR,
        cells: Vec::new(),
        right: None,
    }
    .space();
    let mut groups: Vec<Vec<(u32, i64)>> = Vec::new();
    let mut group: Vec<(u32, i64)> = Vec::new();
    let mut used = header;
    for child in children {
        if let Some(previous) = group.last() {
            let size = cell_of(*previous).space();
            if used + size > capacity {
                groups.push(std::mem::take(&mut group));
                used = header;
            } else {
                used += size;
            }
        }
        group.push(*child);
    }
    groups.push(group);
    if groups.len() > 1 && groups.last().is_some_and(|last| last.len() == 1) {
        let count = groups.len();
        if let Some(moved) = groups[count - 2].pop() {
            groups[count - 1].insert(0, moved);
        }
    }
    groups
        .into_iter()
        .filter_map(|group| {
            let (&(right, key), rest) = group.split_last()?;
            let cells = rest.iter().copied().map(cell_of).collect();
            Some((
                Node {
                    kind: TABLE_INTERIOR,
                    cells,
                    right: Some(right),
                },
                key,
            ))
        })
        .collect()
}

fn class_rank(value: &SqliteValue) -> u8 {
    match value {
        SqliteValue::Null => 0,
        SqliteValue::Integer(_) | SqliteValue::Real(_) => 1,
        SqliteValue::Text(_) => 2,
        SqliteValue::Blob(_) => 3,
    }
}

fn compare_numbers(left: &SqliteValue, right: &SqliteValue) -> Ordering {
    match (left, right) {
        (SqliteValue::Integer(left), SqliteValue::Integer(right)) => left.cmp(right),
        (SqliteValue::Integer(left), SqliteValue::Real(right)) => {
            compare_integer_real(*left, *right)
        }
        (SqliteValue::Real(left), SqliteValue::Integer(right)) => {
            compare_integer_real(*right, *left).reverse()
        }
        (SqliteValue::Real(left), SqliteValue::Real(right)) => {
            left.partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        _ => Ordering::Equal,
    }
}

fn compare_integer_real(integer: i64, real: f64) -> Ordering {
    if real.is_nan() {
        return Ordering::Greater;
    }
    if real < -9.223_372_036_854_775_808e18 {
        return Ordering::Greater;
    }
    if real >= 9.223_372_036_854_775_808e18 {
        return Ordering::Less;
    }
    let truncated = real.trunc() as i64;
    match integer.cmp(&truncated) {
        Ordering::Equal => {
            let fraction = real - real.trunc();
            if fraction > 0.0 {
                Ordering::Less
            } else if fraction < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        other => other,
    }
}

/// How SQLite's `BINARY` collation orders two values of a record in a UTF-8 file.
pub fn compare_values(left: &SqliteValue, right: &SqliteValue) -> Ordering {
    compare_collated(left, right, KeyCollation::Binary, TextEncoding::Utf8)
}

/// How two values of a record order under `collation` in a file that stores text in `encoding`.
pub fn compare_collated(
    left: &SqliteValue,
    right: &SqliteValue,
    collation: KeyCollation,
    encoding: TextEncoding,
) -> Ordering {
    match class_rank(left).cmp(&class_rank(right)) {
        Ordering::Equal => match (left, right) {
            (SqliteValue::Text(left), SqliteValue::Text(right)) => match collation {
                KeyCollation::Binary => {
                    text_bytes(left, encoding).cmp(&text_bytes(right, encoding))
                }
                KeyCollation::NoCase => left
                    .bytes()
                    .map(|byte| byte.to_ascii_lowercase())
                    .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase())),
                KeyCollation::Rtrim => left
                    .trim_end_matches(' ')
                    .as_bytes()
                    .cmp(right.trim_end_matches(' ').as_bytes()),
                KeyCollation::Own(own) => (own.compare)(own.number, left, right),
            },
            (SqliteValue::Blob(left), SqliteValue::Blob(right)) => left.cmp(right),
            (SqliteValue::Null, SqliteValue::Null) => Ordering::Equal,
            _ => compare_numbers(left, right),
        },
        other => other,
    }
}

/// How two records order under `orders`; a missing one sorts ascending in `BINARY`.
pub fn compare_entries(
    left: &[SqliteValue],
    right: &[SqliteValue],
    orders: &[KeyOrder],
    encoding: TextEncoding,
) -> Ordering {
    for (position, (left, right)) in left.iter().zip(right).enumerate() {
        let order = orders.get(position).copied().unwrap_or_default();
        let compared = compare_collated(left, right, order.collation, encoding);
        let compared = if order.descending {
            compared.reverse()
        } else {
            compared
        };
        if compared != Ordering::Equal {
            return compared;
        }
    }
    left.len().cmp(&right.len())
}

fn index_tree(pages: &mut Pages, entries: &[Vec<SqliteValue>], orders: &[KeyOrder]) -> Result<u32> {
    let encoding = pages.shape.encoding;
    let capacity = pages.layout.usable;
    let mut sorted: Vec<&Vec<SqliteValue>> = entries.iter().collect();
    sorted.sort_by(|left, right| compare_entries(left, right, orders, encoding));
    let mut leaves: Vec<Node> = Vec::new();
    let mut dividers: Vec<Cell> = Vec::new();
    let mut node = Node::empty_leaf(INDEX_LEAF);
    let mut used = node.space();
    let mut cells = Vec::with_capacity(sorted.len());
    for entry in sorted {
        let record = encode_record_in(entry, encoding);
        let mut body = Vec::new();
        put_varint(&mut body, length(record.len()));
        body.extend_from_slice(&spilled(pages, INDEX_LEAF, &record)?);
        cells.push(Cell { child: None, body });
    }
    let mut cells = cells.into_iter().peekable();
    while let Some(cell) = cells.next() {
        if used + cell.space() > capacity && !node.cells.is_empty() {
            let divider = if cells.peek().is_some() {
                None
            } else {
                node.cells.pop()
            };
            let full = std::mem::replace(&mut node, Node::empty_leaf(INDEX_LEAF));
            leaves.push(full);
            used = node.space();
            match divider {
                Some(divider) => dividers.push(divider),
                None => {
                    dividers.push(cell);
                    continue;
                }
            }
        }
        used += cell.space();
        node.cells.push(cell);
    }
    leaves.push(node);
    let mut level = leaves;
    loop {
        if level.len() == 1 {
            return write_root(pages, &level[0], None);
        }
        let mut children = Vec::with_capacity(level.len());
        for node in &level {
            children.push(write_node(pages, node)?);
        }
        (level, dividers) = index_interior_level(children, dividers, capacity);
    }
}

fn index_interior_level(
    children: Vec<u32>,
    dividers: Vec<Cell>,
    capacity: usize,
) -> (Vec<Node>, Vec<Cell>) {
    let empty = || Node {
        kind: INDEX_INTERIOR,
        cells: Vec::new(),
        right: None,
    };
    let mut nodes = Vec::new();
    let mut promoted = Vec::new();
    let mut node = empty();
    let mut used = node.space();
    let mut dividers = dividers.into_iter().peekable();
    for child in children {
        let Some(divider) = dividers.next() else {
            node.right = Some(child);
            break;
        };
        let cell = Cell {
            child: Some(child),
            body: divider.body,
        };
        if used + cell.space() <= capacity || node.cells.is_empty() {
            used += cell.space();
            node.cells.push(cell);
            continue;
        }
        if dividers.peek().is_some() {
            node.right = Some(child);
            nodes.push(std::mem::replace(&mut node, empty()));
            promoted.push(Cell {
                child: None,
                body: cell.body,
            });
            used = node.space();
        } else if let Some(last) = node.cells.pop() {
            node.right = last.child;
            nodes.push(std::mem::replace(&mut node, empty()));
            promoted.push(Cell {
                child: None,
                body: last.body,
            });
            used = node.space() + cell.space();
            node.cells.push(cell);
        }
    }
    nodes.push(node);
    (nodes, promoted)
}
