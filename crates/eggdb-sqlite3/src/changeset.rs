//! Changesets and patchsets, SQLite's record of changed rows: read, written, turned around and
//! put together. The format is the one SQLite's session extension documents.

use crate::codes::{SQLITE_CORRUPT, SQLITE_DELETE, SQLITE_INSERT, SQLITE_UPDATE};
use crate::value::Datum;
use std::ffi::c_int;

const CHANGESET: u8 = b'T';
const PATCHSET: u8 = b'P';
const UNDEFINED: u8 = 0;
const INTEGER: u8 = 1;
const REAL: u8 = 2;
const TEXT: u8 = 3;
const BLOB: u8 = 4;
const NULL: u8 = 5;
const MOST_COLUMNS: u64 = 65_536;

/// What happened to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Insert,
    Update,
    Delete,
}

impl Operation {
    pub(crate) fn code(self) -> c_int {
        match self {
            Self::Insert => SQLITE_INSERT,
            Self::Update => SQLITE_UPDATE,
            Self::Delete => SQLITE_DELETE,
        }
    }

    pub(crate) fn of(code: c_int) -> Option<Self> {
        match code {
            SQLITE_INSERT => Some(Self::Insert),
            SQLITE_UPDATE => Some(Self::Update),
            SQLITE_DELETE => Some(Self::Delete),
            _ => None,
        }
    }
}

/// A row's values, `None` for a column the change says nothing of.
pub(crate) type Row = Vec<Option<Datum>>;

/// One changed row. `old` is empty for an insert and `new` for a delete.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Change {
    pub(crate) operation: Operation,
    pub(crate) indirect: bool,
    pub(crate) old: Row,
    pub(crate) new: Row,
}

/// The changes of one table.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct TableChanges {
    pub(crate) name: String,
    /// For each column its place in the primary key from 1, or 0.
    pub(crate) key: Vec<u8>,
    pub(crate) changes: Vec<Change>,
}

/// The changes of a database.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ChangeSet {
    /// Whether it leaves out the values rows had before.
    pub(crate) is_patch: bool,
    pub(crate) tables: Vec<TableChanges>,
}

struct Reader<'b> {
    bytes: &'b [u8],
}

type Read<T> = Result<T, c_int>;

impl<'b> Reader<'b> {
    fn take(&mut self, count: usize) -> Read<&'b [u8]> {
        let (taken, rest) = self.bytes.split_at_checked(count).ok_or(SQLITE_CORRUPT)?;
        self.bytes = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Read<u8> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Read<u64> {
        let mut number = 0u64;
        for at in 0..9 {
            let byte = self.byte()?;
            if at == 8 {
                return Ok(number << 8 | u64::from(byte));
            }
            number = number << 7 | u64::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                return Ok(number);
            }
        }
        Err(SQLITE_CORRUPT)
    }

    fn eight(&mut self) -> Read<[u8; 8]> {
        self.take(8)?.try_into().map_err(|_| SQLITE_CORRUPT)
    }

    fn name(&mut self) -> Read<String> {
        let end = self
            .bytes
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(SQLITE_CORRUPT)?;
        let name = self.take(end)?;
        self.byte()?;
        String::from_utf8(name.to_vec()).map_err(|_| SQLITE_CORRUPT)
    }

    fn sized(&mut self) -> Read<&'b [u8]> {
        let length = usize::try_from(self.number()?).map_err(|_| SQLITE_CORRUPT)?;
        self.take(length)
    }

    fn value(&mut self) -> Read<Option<Datum>> {
        Ok(Some(match self.byte()? {
            UNDEFINED => return Ok(None),
            INTEGER => Datum::Integer(i64::from_be_bytes(self.eight()?)),
            REAL => Datum::Real(f64::from_be_bytes(self.eight()?)),
            TEXT => Datum::text_of(self.sized()?),
            BLOB => Datum::Blob(self.sized()?.to_vec()),
            NULL => Datum::Null,
            _ => return Err(SQLITE_CORRUPT),
        }))
    }

    fn row(&mut self, width: usize) -> Read<Row> {
        (0..width).map(|_| self.value()).collect()
    }

    fn key_row(&mut self, key: &[u8]) -> Read<Row> {
        key.iter()
            .map(|place| if *place > 0 { self.value() } else { Ok(None) })
            .collect()
    }
}

fn put_number(out: &mut Vec<u8>, number: u64) {
    if number >> 56 != 0 {
        for at in (0..8).rev() {
            out.push(0x80 | ((number >> (8 + at * 7)) & 0x7f) as u8);
        }
        out.push(number as u8);
        return;
    }
    let mut groups = vec![(number & 0x7f) as u8];
    let mut rest = number >> 7;
    while rest > 0 {
        groups.push(0x80 | (rest & 0x7f) as u8);
        rest >>= 7;
    }
    out.extend(groups.into_iter().rev());
}

fn put_value(out: &mut Vec<u8>, value: Option<&Datum>) {
    let mut sized = |kind: u8, bytes: &[u8]| {
        out.push(kind);
        put_number(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    };
    match value {
        Some(Datum::Text(text)) => sized(TEXT, text.as_bytes()),
        Some(Datum::Blob(bytes)) => sized(BLOB, bytes),
        Some(Datum::Integer(number)) => {
            out.push(INTEGER);
            out.extend(number.to_be_bytes());
        }
        Some(Datum::Real(number)) => {
            out.push(REAL);
            out.extend(number.to_be_bytes());
        }
        Some(Datum::Null | Datum::Pointer(_)) => out.push(NULL),
        None => out.push(UNDEFINED),
    }
}

fn put_row(out: &mut Vec<u8>, row: &[Option<Datum>]) {
    for value in row {
        put_value(out, value.as_ref());
    }
}

/// Writes what starts a table's changes.
pub(crate) fn put_table_header(out: &mut Vec<u8>, is_patch: bool, table: &TableChanges) {
    out.push(if is_patch { PATCHSET } else { CHANGESET });
    put_number(out, table.key.len() as u64);
    out.extend_from_slice(&table.key);
    out.extend_from_slice(table.name.as_bytes());
    out.push(0);
}

impl Change {
    /// The value that says which row the change is of, a column of the primary key.
    fn key_value(&self, column: usize) -> Option<&Datum> {
        let of = |row: &Row| row.get(column).and_then(Option::as_ref);
        match self.operation {
            Operation::Insert => self.new.get(column).and_then(Option::as_ref),
            Operation::Delete => self.old.get(column).and_then(Option::as_ref),
            Operation::Update => of(&self.old).or_else(|| of(&self.new)),
        }
    }

    /// The values that say which row the change is of.
    pub(crate) fn key(&self, key: &[u8]) -> Vec<Datum> {
        key.iter()
            .enumerate()
            .filter(|(_, place)| **place > 0)
            .map(|(column, _)| self.key_value(column).cloned().unwrap_or_default())
            .collect()
    }

    fn put(&self, out: &mut Vec<u8>, is_patch: bool, key: &[u8]) {
        out.push(self.operation.code() as u8);
        out.push(u8::from(self.indirect));
        match (self.operation, is_patch) {
            (Operation::Insert, _) => put_row(out, &self.new),
            (Operation::Delete, false) => put_row(out, &self.old),
            (Operation::Delete, true) => {
                for (column, _) in key.iter().enumerate().filter(|(_, place)| **place > 0) {
                    put_value(out, self.key_value(column));
                }
            }
            (Operation::Update, false) => {
                put_row(out, &self.old);
                put_row(out, &self.new);
            }
            (Operation::Update, true) => {
                for (column, place) in key.iter().enumerate() {
                    let value = match place {
                        0 => self.new.get(column).and_then(Option::as_ref),
                        _ => self.key_value(column),
                    };
                    put_value(out, value);
                }
            }
        }
    }

    /// The change that undoes this one.
    fn inverted(&self, key: &[u8]) -> Self {
        let (operation, old, new) = match self.operation {
            Operation::Insert => (Operation::Delete, self.new.clone(), Row::new()),
            Operation::Delete => (Operation::Insert, Row::new(), self.old.clone()),
            Operation::Update => {
                let of_key = |column: usize| key.get(column).is_some_and(|place| *place > 0);
                let old = (0..key.len())
                    .map(|column| match of_key(column) {
                        true => self.old[column].clone(),
                        false => self.new[column].clone(),
                    })
                    .collect();
                let new = (0..key.len())
                    .map(|column| self.old[column].clone().filter(|_| !of_key(column)))
                    .collect();
                (Operation::Update, old, new)
            }
        };
        Self {
            operation,
            indirect: self.indirect,
            old,
            new,
        }
    }
}

/// The change that makes a row that was `before` into `after`; `None` when nothing changed.
pub(crate) fn between(
    key: &[u8],
    before: Option<&[Datum]>,
    after: Option<&[Datum]>,
    indirect: bool,
) -> Option<Change> {
    let whole = |row: &[Datum]| -> Row { row.iter().cloned().map(Some).collect() };
    let (operation, old, new) = match (before, after) {
        (None, None) => return None,
        (None, Some(after)) => (Operation::Insert, Row::new(), whole(after)),
        (Some(before), None) => (Operation::Delete, whole(before), Row::new()),
        (Some(before), Some(after)) => {
            let differs: Vec<bool> = before
                .iter()
                .zip(after)
                .map(|(before, after)| before != after)
                .collect();
            if !differs.contains(&true) {
                return None;
            }
            let old = (0..key.len())
                .map(|at| (key[at] > 0 || differs[at]).then(|| before[at].clone()))
                .collect();
            let new = (0..key.len())
                .map(|at| differs[at].then(|| after[at].clone()))
                .collect();
            (Operation::Update, old, new)
        }
    };
    Some(Change {
        operation,
        indirect,
        old,
        new,
    })
}

fn or_else(first: &Row, second: &Row) -> Row {
    (0..first.len().max(second.len()))
        .map(|at| {
            let of = |row: &Row| row.get(at).cloned().flatten();
            of(first).or_else(|| of(second))
        })
        .collect()
}

/// What two changes of one row, one after the other, come to; `None` when they undo each other.
fn merged(first: &Change, second: &Change, key: &[u8]) -> Option<Change> {
    let indirect = first.indirect && second.indirect;
    let changed = |operation, old: Row, new: Row| Change {
        operation,
        indirect,
        old,
        new,
    };
    let is_key = |at: usize| key[at] > 0;
    match (first.operation, second.operation) {
        (Operation::Insert, Operation::Update) => {
            let new = or_else(&second.new, &first.new);
            Some(changed(Operation::Insert, Row::new(), new))
        }
        (Operation::Insert, Operation::Delete) => None,
        (Operation::Update, Operation::Update) => {
            let mut old = or_else(&first.old, &second.old);
            let mut new = or_else(&second.new, &first.new);
            let mut any = false;
            for at in 0..key.len() {
                if is_key(at) {
                    continue;
                }
                if old[at].is_some() && old[at] == new[at] {
                    old[at] = None;
                    new[at] = None;
                }
                any |= new[at].is_some();
            }
            any.then(|| changed(Operation::Update, old, new))
        }
        (Operation::Update, Operation::Delete) => {
            let old = or_else(&first.old, &second.old);
            Some(changed(Operation::Delete, old, Row::new()))
        }
        (Operation::Delete, Operation::Insert) => {
            if first.old.iter().any(Option::is_none) {
                return Some(changed(Operation::Insert, Row::new(), second.new.clone()));
            }
            let row = |row: &Row| -> Vec<Datum> {
                row.iter()
                    .map(|value| value.clone().unwrap_or_default())
                    .collect()
            };
            between(
                key,
                Some(&row(&first.old)),
                Some(&row(&second.new)),
                indirect,
            )
        }
        _ => Some(first.clone()),
    }
}

impl TableChanges {
    /// Adds a change made after those here.
    pub(crate) fn add(&mut self, change: Change) {
        let wanted = change.key(&self.key);
        let known = self
            .changes
            .iter()
            .position(|known| known.key(&self.key) == wanted);
        match known {
            None => self.changes.push(change),
            Some(at) => match merged(&self.changes[at], &change, &self.key) {
                Some(both) => self.changes[at] = both,
                None => {
                    self.changes.remove(at);
                }
            },
        }
    }
}

impl ChangeSet {
    pub(crate) fn parse(bytes: &[u8]) -> Read<Self> {
        let mut reader = Reader { bytes };
        let mut set = Self::default();
        while let Some(&first) = reader.bytes.first() {
            if first == CHANGESET || first == PATCHSET {
                reader.byte()?;
                let is_patch = first == PATCHSET;
                if !set.tables.is_empty() && is_patch != set.is_patch {
                    return Err(SQLITE_CORRUPT);
                }
                set.is_patch = is_patch;
                let width = reader.number()?;
                if width == 0 || width > MOST_COLUMNS {
                    return Err(SQLITE_CORRUPT);
                }
                let key = reader.take(width as usize)?.to_vec();
                let name = reader.name()?;
                set.tables.push(TableChanges {
                    name,
                    key,
                    changes: Vec::new(),
                });
                continue;
            }
            let is_patch = set.is_patch;
            let table = set.tables.last_mut().ok_or(SQLITE_CORRUPT)?;
            let operation = Operation::of(c_int::from(reader.byte()?)).ok_or(SQLITE_CORRUPT)?;
            let indirect = reader.byte()? != 0;
            let width = table.key.len();
            let (old, new) = match (operation, is_patch) {
                (Operation::Insert, _) => (Row::new(), reader.row(width)?),
                (Operation::Delete, false) => (reader.row(width)?, Row::new()),
                (Operation::Delete, true) => (reader.key_row(&table.key)?, Row::new()),
                (Operation::Update, false) => (reader.row(width)?, reader.row(width)?),
                (Operation::Update, true) => {
                    let row = reader.row(width)?;
                    let part = |of_key: bool| {
                        row.iter()
                            .zip(&table.key)
                            .map(|(value, place)| value.clone().filter(|_| (*place > 0) == of_key))
                            .collect()
                    };
                    (part(true), part(false))
                }
            };
            table.changes.push(Change {
                operation,
                indirect,
                old,
                new,
            });
        }
        Ok(set)
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for table in self.tables.iter().filter(|table| !table.changes.is_empty()) {
            put_table_header(&mut out, self.is_patch, table);
            for change in &table.changes {
                change.put(&mut out, self.is_patch, &table.key);
            }
        }
        out
    }

    /// The changes that undo these; a patchset does not say how.
    pub(crate) fn inverted(&self) -> Read<Self> {
        if self.is_patch {
            return Err(SQLITE_CORRUPT);
        }
        let tables = self
            .tables
            .iter()
            .map(|table| TableChanges {
                changes: table
                    .changes
                    .iter()
                    .map(|change| change.inverted(&table.key))
                    .collect(),
                ..table.clone()
            })
            .collect();
        Ok(Self {
            is_patch: false,
            tables,
        })
    }

    /// The table of a name and key, made when it is not there; fails for one of another shape.
    pub(crate) fn table(&mut self, name: &str, key: &[u8]) -> Read<&mut TableChanges> {
        let at = match self
            .tables
            .iter()
            .position(|table| table.name.eq_ignore_ascii_case(name))
        {
            Some(at) => at,
            None => {
                self.tables.push(TableChanges {
                    name: name.to_owned(),
                    key: key.to_vec(),
                    changes: Vec::new(),
                });
                self.tables.len() - 1
            }
        };
        let table = &mut self.tables[at];
        if table.key != key {
            return Err(crate::codes::SQLITE_SCHEMA);
        }
        Ok(table)
    }

    /// Adds the changes of `more`, made after those here.
    pub(crate) fn add(&mut self, more: Self) -> Read<()> {
        if self.tables.is_empty() {
            self.is_patch = more.is_patch;
        } else if !more.tables.is_empty() && self.is_patch != more.is_patch {
            return Err(crate::codes::SQLITE_ERROR);
        }
        for table in more.tables {
            let kept = self.table(&table.name, &table.key)?;
            for change in table.changes {
                kept.add(change);
            }
        }
        Ok(())
    }
}

/// How a conflict of a change that came from elsewhere was settled.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settled {
    pub(crate) table: String,
    pub(crate) key: Vec<u8>,
    pub(crate) is_delete: bool,
    /// Whether the change from elsewhere took the place of the row here.
    pub(crate) replaced: bool,
    pub(crate) row: Row,
}

impl Settled {
    pub(crate) fn of(table: &TableChanges, change: &Change, replaced: bool) -> Self {
        let is_delete = change.operation == Operation::Delete;
        let row = (0..table.key.len())
            .map(|at| {
                let from_old =
                    is_delete || (change.operation == Operation::Update && table.key[at] > 0);
                let row = if from_old { &change.old } else { &change.new };
                row.get(at).cloned().flatten()
            })
            .collect();
        Self {
            table: table.name.clone(),
            key: table.key.clone(),
            is_delete,
            replaced,
            row,
        }
    }

    fn key_values(&self) -> Vec<Datum> {
        self.row
            .iter()
            .zip(&self.key)
            .filter(|(_, place)| **place > 0)
            .map(|(value, _)| value.clone().unwrap_or_default())
            .collect()
    }
}

/// Writes how conflicts were settled, for a rebaser.
pub(crate) fn settled_bytes(all: &[Settled]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut table = None;
    for settled in all {
        if table != Some(&settled.table) {
            let header = TableChanges {
                name: settled.table.clone(),
                key: settled.key.clone(),
                changes: Vec::new(),
            };
            put_table_header(&mut out, false, &header);
            table = Some(&settled.table);
        }
        let operation = if settled.is_delete {
            Operation::Delete
        } else {
            Operation::Insert
        };
        out.push(operation.code() as u8);
        out.push(u8::from(settled.replaced));
        put_row(&mut out, &settled.row);
    }
    out
}

/// Reads what [`settled_bytes`] wrote.
pub(crate) fn parse_settled(bytes: &[u8]) -> Read<Vec<Settled>> {
    let set = ChangeSet::parse(bytes)?;
    Ok(set
        .tables
        .into_iter()
        .flat_map(|table| {
            let TableChanges { name, key, changes } = table;
            changes.into_iter().map(move |change| {
                let is_delete = change.operation == Operation::Delete;
                Settled {
                    table: name.clone(),
                    key: key.clone(),
                    is_delete,
                    replaced: change.indirect,
                    row: if is_delete { change.old } else { change.new },
                }
            })
        })
        .collect())
}

/// What a change made here comes to once one from elsewhere to the same row was settled; `None`
/// when nothing is left of it.
fn rebased_change(change: &Change, settled: &Settled) -> Option<Change> {
    if settled.replaced {
        if change.operation != Operation::Update || settled.is_delete {
            return None;
        }
        let mut rest = change.clone();
        for at in 0..rest.new.len() {
            if settled.key[at] == 0 && settled.row[at].is_some() {
                rest.old[at] = None;
                rest.new[at] = None;
            }
        }
        return rest.new.iter().any(Option::is_some).then_some(rest);
    }
    match (change.operation, settled.is_delete) {
        (Operation::Insert, false) => {
            let row = |row: &Row| -> Vec<Datum> {
                row.iter()
                    .map(|value| value.clone().unwrap_or_default())
                    .collect()
            };
            let (before, after) = (row(&settled.row), row(&change.new));
            between(&settled.key, Some(&before), Some(&after), change.indirect)
        }
        (Operation::Insert, true) => Some(change.clone()),
        (Operation::Delete, true) => None,
        (Operation::Delete, false) => Some(Change {
            old: or_else(&settled.row, &change.old),
            ..change.clone()
        }),
        (Operation::Update, true) => Some(Change {
            operation: Operation::Insert,
            indirect: change.indirect,
            old: Row::new(),
            new: or_else(&change.new, &settled.row)
                .into_iter()
                .zip(&change.old)
                .map(|(value, old)| value.or_else(|| old.clone()))
                .collect(),
        }),
        (Operation::Update, false) => {
            let old = change
                .old
                .iter()
                .zip(&settled.row)
                .map(|(old, there)| match (old, there) {
                    (Some(_), Some(there)) => Some(there.clone()),
                    _ => old.clone(),
                })
                .collect();
            Some(Change {
                old,
                ..change.clone()
            })
        }
    }
}

/// The changes of `set` as they would be had they been made after those that were settled.
pub(crate) fn rebased(set: &ChangeSet, all: &[Settled]) -> ChangeSet {
    let tables = set
        .tables
        .iter()
        .map(|table| {
            let changes = table
                .changes
                .iter()
                .filter_map(|change| {
                    let wanted = change.key(&table.key);
                    let settled = all.iter().find(|settled| {
                        settled.table.eq_ignore_ascii_case(&table.name)
                            && settled.key == table.key
                            && settled.key_values() == wanted
                    });
                    match settled {
                        Some(settled) => rebased_change(change, settled),
                        None => Some(change.clone()),
                    }
                })
                .collect();
            TableChanges {
                changes,
                ..table.clone()
            }
        })
        .collect();
    ChangeSet {
        is_patch: set.is_patch,
        tables,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 2] = [1, 0];

    fn row(id: i64, word: &str) -> [Datum; 2] {
        [Datum::Integer(id), Datum::Text(word.to_owned())]
    }

    fn change(before: Option<[Datum; 2]>, after: Option<[Datum; 2]>) -> Change {
        let part = |row: &'_ Option<[Datum; 2]>| row.clone().map(Vec::from);
        between(
            &KEY,
            part(&before).as_deref(),
            part(&after).as_deref(),
            false,
        )
        .unwrap()
    }

    fn set(changes: Vec<Change>) -> ChangeSet {
        let table = TableChanges {
            name: "t".to_owned(),
            key: KEY.to_vec(),
            changes,
        };
        ChangeSet {
            is_patch: false,
            tables: vec![table],
        }
    }

    #[test]
    fn a_changeset_has_the_bytes_sqlite_documents_and_is_read_back() {
        let one = set(vec![change(None, Some(row(1, "a")))]);
        let bytes = one.bytes();
        assert_eq!(
            bytes,
            b"T\x02\x01\x00t\x00\x12\x00\x01\0\0\0\0\0\0\0\x01\x03\x01a"
        );
        assert_eq!(ChangeSet::parse(&bytes), Ok(one));
        let all = set(vec![
            change(Some(row(1, "a")), Some(row(1, "b"))),
            change(Some(row(2, "x")), None),
        ]);
        assert_eq!(ChangeSet::parse(&all.bytes()), Ok(all.clone()));
        let patch = ChangeSet {
            is_patch: true,
            ..all
        };
        let read = ChangeSet::parse(&patch.bytes()).unwrap();
        assert_eq!(
            read.tables[0].changes[0].old,
            [Some(Datum::Integer(1)), None]
        );
        assert_eq!(
            read.tables[0].changes[1].old,
            [Some(Datum::Integer(2)), None]
        );
        for end in 1..bytes.len() {
            assert!(ChangeSet::parse(&bytes[..end]).is_err() || end == 6);
        }
    }

    #[test]
    fn changes_of_one_row_come_to_one() {
        let mut all = set(vec![change(None, Some(row(1, "a")))]);
        all.add(set(vec![change(Some(row(1, "a")), Some(row(1, "b")))]))
            .unwrap();
        assert_eq!(all, set(vec![change(None, Some(row(1, "b")))]));
        all.add(set(vec![change(Some(row(1, "b")), None)])).unwrap();
        assert!(all.bytes().is_empty());
        let mut moved = set(vec![change(Some(row(2, "a")), None)]);
        moved
            .add(set(vec![change(None, Some(row(2, "c")))]))
            .unwrap();
        assert_eq!(
            moved,
            set(vec![change(Some(row(2, "a")), Some(row(2, "c")))])
        );
    }

    #[test]
    fn an_inverted_change_goes_back() {
        let all = set(vec![change(Some(row(1, "a")), Some(row(1, "b")))]);
        let back = set(vec![change(Some(row(1, "b")), Some(row(1, "a")))]);
        assert_eq!(all.inverted(), Ok(back));
    }

    #[test]
    fn a_change_here_follows_how_the_one_from_elsewhere_was_settled() {
        let here = set(vec![change(None, Some(row(1, "here")))]);
        let there = change(None, Some(row(1, "there")));
        let table = &here.tables[0];
        let kept = [Settled::of(table, &there, false)];
        let expected = set(vec![change(Some(row(1, "there")), Some(row(1, "here")))]);
        assert_eq!(rebased(&here, &kept), expected);
        let replaced = [Settled::of(table, &there, true)];
        assert!(rebased(&here, &replaced).bytes().is_empty());
        assert_eq!(
            parse_settled(&settled_bytes(&replaced)),
            Ok(replaced.to_vec())
        );
    }
}
