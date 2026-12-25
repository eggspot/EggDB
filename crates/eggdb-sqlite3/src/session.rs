//! SQLite's session extension: recording the rows a connection changes, and applying the
//! changes to another database.

use crate::abi::{as_int, bytes_in, c_api, call, live, put, text_in};
use crate::changeset::{
    Change, ChangeSet, Operation, Row, Settled, TableChanges, between, parse_settled, rebased,
    settled_bytes,
};
use crate::codes::*;
use crate::connection::{Sqlite3, Terms, enter};
use crate::memory::{copy_text, copy_with_zeros};
use crate::scan::quoted_name;
use crate::value::{Datum, Sqlite3Value};
use eggdb::sql::ObservedChange;
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_double, c_int, c_void};
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

const OBJECT_SIZE: c_int = 1;
const OBJECT_ROWID: c_int = 2;
const START_INVERT: c_int = 2;
const APPLY_NO_SAVEPOINT: c_int = 1;
const APPLY_INVERT: c_int = 2;
const APPLY_IGNORE_NOOP: c_int = 4;
const APPLY_FK_NO_ACTION: c_int = 8;
const CONFIG_PIECE_BYTES: c_int = 1;
const GROUP_IS_PATCH: c_int = 1;
const ROWID_COLUMN: &str = "_rowid_";

static PIECE_BYTES: AtomicI32 = AtomicI32::new(1024);

/// Asked whether changes of a table are wanted.
pub type TableFilter = Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>;
/// Asked whether a change is wanted.
pub type ChangeFilter =
    Option<unsafe extern "C" fn(*mut c_void, *mut Sqlite3ChangesetIter) -> c_int>;
/// Asked how to settle a conflict.
pub type ConflictCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut Sqlite3ChangesetIter) -> c_int>;
/// Gives the next piece of a changeset.
pub type InputCallback =
    Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_int) -> c_int>;
/// Takes the next piece of a changeset.
pub type OutputCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int>;

/// A table a session records, with the rows it had before the first change of each.
#[derive(Debug, Default)]
struct RecordedTable {
    name: String,
    columns: Vec<String>,
    key: Vec<u8>,
    rows: Vec<RecordedRow>,
}

#[derive(Debug)]
struct RecordedRow {
    key: Vec<Datum>,
    before: Option<Vec<Datum>>,
    indirect: bool,
}

/// Records the rows a connection changes, `sqlite3_session`.
#[derive(Debug)]
pub struct Sqlite3Session {
    db: *mut Sqlite3,
    schema: String,
    is_enabled: Cell<bool>,
    is_indirect: Cell<bool>,
    with_rowids: Cell<bool>,
    counts_size: Cell<bool>,
    every_table: Cell<bool>,
    wanted: RefCell<Vec<String>>,
    filter: Cell<TableFilter>,
    filter_argument: Cell<*mut c_void>,
    tables: RefCell<Vec<RecordedTable>>,
}

fn datums(row: &[eggdb::sql::Value]) -> Vec<Datum> {
    row.iter().map(Datum::of).collect()
}

fn key_of(key: &[u8], row: &[Datum]) -> Vec<Datum> {
    row.iter()
        .zip(key)
        .filter(|(_, place)| **place > 0)
        .map(|(value, _)| value.clone())
        .collect()
}

impl RecordedTable {
    fn note(&mut self, before: Option<Vec<Datum>>, key: Vec<Datum>, indirect: bool) {
        if key.contains(&Datum::Null) {
            return;
        }
        match self.rows.iter_mut().find(|row| row.key == key) {
            Some(row) => row.indirect &= indirect,
            None => self.rows.push(RecordedRow {
                key,
                before,
                indirect,
            }),
        }
    }

    fn condition(&self) -> String {
        condition(&self.columns, &self.key)
    }
}

/// The comparison that finds a row by the values of its key, in their order in the table.
fn condition(columns: &[String], key: &[u8]) -> String {
    let parts: Vec<String> = columns
        .iter()
        .zip(key)
        .filter(|(_, place)| **place > 0)
        .map(|(column, _)| format!("{} IS ?", quoted_name(column)))
        .collect();
    parts.join(" AND ")
}

fn names(columns: &[String]) -> String {
    let names: Vec<String> = columns.iter().map(|column| quoted_name(column)).collect();
    names.join(", ")
}

impl Sqlite3Session {
    fn wants(&self, table: &str) -> bool {
        if table.starts_with("sqlite_") {
            return false;
        }
        let is_named = self
            .wanted
            .borrow()
            .iter()
            .any(|wanted| wanted.eq_ignore_ascii_case(table));
        if is_named {
            return true;
        }
        if !self.every_table.get() {
            return false;
        }
        match self.filter.get() {
            Some(filter) => {
                let name = CString::new(table).unwrap_or_default();
                call!(filter, self.filter_argument.get(), name.as_ptr()) != 0
            }
            None => true,
        }
    }

    fn record(&self, change: &ObservedChange) {
        if !self.is_enabled.get() || !change.schema.eq_ignore_ascii_case(&self.schema) {
            return;
        }
        let mut columns = change.columns.clone();
        let mut key = vec![0u8; columns.len()];
        for (place, &column) in change.primary_key.iter().enumerate() {
            key[column] = u8::try_from(place + 1).unwrap_or(u8::MAX);
        }
        let by_rowid = change.primary_key.is_empty();
        if by_rowid && !self.with_rowids.get() {
            return;
        }
        let known =
            |tables: &[RecordedTable]| tables.iter().position(|table| table.name == change.table);
        let at = known(&self.tables.borrow());
        if at.is_none() && !self.wants(&change.table) {
            return;
        }
        let whole = |row: &Option<Vec<eggdb::sql::Value>>| {
            row.as_ref().map(|row| {
                let mut row = datums(row);
                if by_rowid {
                    row.insert(0, Datum::Integer(change.rowid.unwrap_or(0)));
                }
                row
            })
        };
        if by_rowid {
            columns.insert(0, ROWID_COLUMN.to_owned());
            key.insert(0, 1);
        }
        let mut tables = self.tables.borrow_mut();
        let at = at.unwrap_or_else(|| {
            tables.push(RecordedTable {
                name: change.table.clone(),
                columns,
                key: key.clone(),
                rows: Vec::new(),
            });
            tables.len() - 1
        });
        let table = &mut tables[at];
        if table.key != key {
            return;
        }
        let indirect = self.is_indirect.get() || change.depth > 0;
        let (before, after) = (whole(&change.before), whole(&change.after));
        let before_key = before.as_ref().map(|row| key_of(&key, row));
        let after_key = after.as_ref().map(|row| key_of(&key, row));
        if let Some(after_key) = after_key.filter(|after| Some(after) != before_key.as_ref()) {
            table.note(None, after_key, indirect);
        }
        if let Some(before_key) = before_key {
            table.note(before, before_key, indirect);
        }
    }

    /// The changes from the rows as they were to the rows as they are now.
    fn changes(&self, connection: &Sqlite3, is_patch: bool) -> Result<ChangeSet, c_int> {
        let mut set = ChangeSet {
            is_patch,
            tables: Vec::new(),
        };
        for table in self.tables.borrow().iter() {
            let sql = format!(
                "SELECT {} FROM {}.{} WHERE {}",
                names(&table.columns),
                quoted_name(&self.schema),
                quoted_name(&table.name),
                table.condition()
            );
            let mut changes = Vec::new();
            for row in &table.rows {
                let now = connection.rows(&sql, &row.key)?.into_iter().next();
                let before = row.before.as_deref();
                changes.extend(between(&table.key, before, now.as_deref(), row.indirect));
            }
            set.tables.push(TableChanges {
                name: table.name.clone(),
                key: table.key.clone(),
                changes,
            });
        }
        Ok(set)
    }
}

/// Has every session of a connection record a changed row.
pub(crate) fn record(connection: &Sqlite3, change: &ObservedChange) {
    let sessions = connection.sessions.borrow().clone();
    for session in sessions {
        if let Some(session) = live!(session) {
            session.record(change);
        }
    }
}

/// A walk over the changes of a changeset, `sqlite3_changeset_iter`.
#[derive(Debug, Default)]
pub struct Sqlite3ChangesetIter {
    tables: Vec<TableChanges>,
    at: Option<(usize, usize)>,
    name: CString,
    key: Vec<u8>,
    operation: c_int,
    indirect: bool,
    old: Vec<Option<Sqlite3Value>>,
    new: Vec<Option<Sqlite3Value>>,
    conflict: Option<Vec<Sqlite3Value>>,
    broken_references: Option<c_int>,
    error: c_int,
}

fn shown(row: &Row, width: usize) -> Vec<Option<Sqlite3Value>> {
    (0..width)
        .map(|at| row.get(at).cloned().flatten().map(Sqlite3Value::new))
        .collect()
}

impl Sqlite3ChangesetIter {
    fn over(set: ChangeSet) -> Self {
        Self {
            tables: set.tables,
            ..Self::default()
        }
    }

    fn show(&mut self, table: &TableChanges, change: &Change) {
        let width = table.key.len();
        self.name = CString::new(table.name.as_str()).unwrap_or_default();
        self.key = table.key.clone();
        self.operation = change.operation.code();
        self.indirect = change.indirect;
        self.old = shown(&change.old, width);
        self.new = shown(&change.new, width);
        self.conflict = None;
        self.broken_references = None;
    }

    fn next(&mut self) -> bool {
        let (mut table, mut change) = match self.at {
            Some((table, change)) => (table, change + 1),
            None => (0, 0),
        };
        while let Some(found) = self.tables.get(table) {
            if let Some(current) = found.changes.get(change) {
                let (found, current) = (found.clone_shape(), current.clone());
                self.show(&found, &current);
                self.at = Some((table, change));
                return true;
            }
            table += 1;
            change = 0;
        }
        self.at = Some((self.tables.len(), 0));
        false
    }

    fn current(&self) -> Option<Change> {
        let (table, change) = self.at?;
        self.tables.get(table)?.changes.get(change).cloned()
    }
}

impl TableChanges {
    fn clone_shape(&self) -> Self {
        Self {
            name: self.name.clone(),
            key: self.key.clone(),
            changes: Vec::new(),
        }
    }
}

/// A change being built value by value.
#[derive(Debug)]
struct Draft {
    table: String,
    change: Change,
}

/// Changesets being put together, `sqlite3_changegroup`.
#[derive(Debug, Default)]
pub struct Sqlite3Changegroup {
    set: RefCell<ChangeSet>,
    db: Cell<*mut Sqlite3>,
    schema: RefCell<String>,
    draft: RefCell<Option<Draft>>,
}

/// Changes a changeset for one that was applied before it, `sqlite3_rebaser`.
#[derive(Debug, Default)]
pub struct Sqlite3Rebaser {
    settled: RefCell<Vec<Settled>>,
}

fn gathered(input: InputCallback, argument: *mut c_void) -> Result<Vec<u8>, c_int> {
    let input = input.ok_or(SQLITE_MISUSE)?;
    let room = PIECE_BYTES.load(Relaxed).max(1);
    let mut piece = vec![0u8; room as usize];
    let mut bytes = Vec::new();
    loop {
        let mut length = room;
        let buffer = piece.as_mut_ptr().cast();
        let code = call!(input, argument, buffer, &raw mut length);
        if code != SQLITE_OK {
            return Err(code);
        }
        let Some(filled) = usize::try_from(length).ok().filter(|length| *length > 0) else {
            return Ok(bytes);
        };
        bytes.extend_from_slice(piece.get(..filled).ok_or(SQLITE_MISUSE)?);
    }
}

/// Where a changeset goes: into memory of this library, or piece by piece to the program.
enum Output {
    Memory(*mut c_int, *mut *mut c_void),
    Pieces(OutputCallback, *mut c_void),
}

impl Output {
    fn give(&self, bytes: Result<Vec<u8>, c_int>) -> c_int {
        if let Self::Memory(length, answer) = self {
            put!(*length, 0);
            put!(*answer, std::ptr::null_mut());
        }
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(code) => return code,
        };
        match self {
            Self::Memory(length, answer) => {
                put!(*length, as_int(bytes.len()));
                if !bytes.is_empty() {
                    put!(*answer, copy_with_zeros(&bytes, 0));
                }
                SQLITE_OK
            }
            Self::Pieces(output, argument) => {
                let Some(output) = *output else {
                    return SQLITE_MISUSE;
                };
                let room = PIECE_BYTES.load(Relaxed).max(1) as usize;
                for piece in bytes.chunks(room) {
                    let start = piece.as_ptr().cast();
                    match call!(output, *argument, start, as_int(piece.len())) {
                        SQLITE_OK => {}
                        code => return code,
                    }
                }
                SQLITE_OK
            }
        }
    }
}

fn parsed(bytes: Option<&[u8]>) -> Result<ChangeSet, c_int> {
    ChangeSet::parse(bytes.unwrap_or_default())
}

fn joined(
    first: Result<ChangeSet, c_int>,
    second: Result<ChangeSet, c_int>,
) -> Result<Vec<u8>, c_int> {
    let mut all = first?;
    all.add(second?)?;
    Ok(all.bytes())
}

fn started(
    answer: *mut *mut Sqlite3ChangesetIter,
    bytes: Result<Vec<u8>, c_int>,
    flags: c_int,
) -> c_int {
    put!(answer, std::ptr::null_mut());
    let set = bytes
        .and_then(|bytes| ChangeSet::parse(&bytes))
        .and_then(|set| {
            if flags & START_INVERT != 0 {
                set.inverted()
            } else {
                Ok(set)
            }
        });
    let iterator = match set {
        Ok(set) => Sqlite3ChangesetIter::over(set),
        Err(code) => Sqlite3ChangesetIter {
            error: code,
            ..Sqlite3ChangesetIter::default()
        },
    };
    put!(answer, Box::into_raw(Box::new(iterator)));
    SQLITE_OK
}

/// How changes are to be applied.
struct ApplyTerms {
    filter: Option<ChangeWanted>,
    conflict: ConflictCallback,
    argument: *mut c_void,
    flags: c_int,
}

enum ChangeWanted {
    ByTable(unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int),
    ByChange(unsafe extern "C" fn(*mut c_void, *mut Sqlite3ChangesetIter) -> c_int),
}

/// Why applying changes stopped.
enum Stop {
    Aborted,
    Failed(c_int),
}

impl From<c_int> for Stop {
    fn from(code: c_int) -> Self {
        Self::Failed(code)
    }
}

/// A table changes are applied to.
struct Target<'c> {
    connection: &'c Sqlite3,
    place: String,
    columns: Vec<String>,
    table: TableChanges,
}

impl Target<'_> {
    fn key(&self, change: &Change) -> Vec<Datum> {
        change.key(&self.table.key)
    }

    fn found(&self, change: &Change) -> Result<Option<Vec<Datum>>, c_int> {
        let sql = format!(
            "SELECT {} FROM {} WHERE {}",
            names(&self.columns),
            self.place,
            condition(&self.columns, &self.table.key)
        );
        let rows = self.connection.rows(&sql, &self.key(change))?;
        Ok(rows.into_iter().next())
    }

    fn run(&self, sql: &str, values: &[Datum]) -> Result<(), c_int> {
        let parameters: Vec<_> = values.iter().map(Datum::to_parameter).collect();
        self.connection
            .run(sql, &parameters, &Terms::default())
            .map(drop)
    }

    fn delete(&self, change: &Change) -> Result<(), c_int> {
        let found = condition(&self.columns, &self.table.key);
        let sql = format!("DELETE FROM {} WHERE {found}", self.place);
        self.run(&sql, &self.key(change))
    }

    fn make(&self, change: &Change) -> Result<(), c_int> {
        match change.operation {
            Operation::Delete => self.delete(change),
            Operation::Insert => {
                let marks = vec!["?"; self.columns.len()].join(", ");
                let columns = names(&self.columns);
                let sql = format!("INSERT INTO {} ({columns}) VALUES ({marks})", self.place);
                let values: Vec<Datum> = (0..self.columns.len())
                    .map(|at| change.new.get(at).cloned().flatten().unwrap_or_default())
                    .collect();
                self.run(&sql, &values)
            }
            Operation::Update => {
                let mut set = Vec::new();
                let mut values = Vec::new();
                for (column, value) in self.columns.iter().zip(&change.new) {
                    if let Some(value) = value {
                        set.push(format!("{} = ?", quoted_name(column)));
                        values.push(value.clone());
                    }
                }
                if set.is_empty() {
                    return Ok(());
                }
                values.extend(self.key(change));
                let found = condition(&self.columns, &self.table.key);
                let sql = format!("UPDATE {} SET {} WHERE {found}", self.place, set.join(", "));
                self.run(&sql, &values)
            }
        }
    }

    /// Whether the row is what the change says it was.
    fn is_as_said(&self, change: &Change, row: &[Datum]) -> bool {
        change
            .old
            .iter()
            .zip(row)
            .zip(&self.table.key)
            .all(|((said, found), place)| {
                *place > 0 || said.as_ref().is_none_or(|said| said == found)
            })
    }

    /// Whether the change is made already.
    fn is_made(&self, change: &Change, row: Option<&[Datum]>) -> bool {
        match (change.operation, row) {
            (Operation::Delete, None) => true,
            (Operation::Insert | Operation::Update, Some(row)) => change
                .new
                .iter()
                .zip(row)
                .all(|(wanted, found)| wanted.as_ref().is_none_or(|wanted| wanted == found)),
            _ => false,
        }
    }
}

/// The table of the connection's main database that changes are for, when it has their shape.
fn target_of<'c>(
    connection: &'c Sqlite3,
    table: &TableChanges,
) -> Result<Option<Target<'c>>, c_int> {
    let facts = "SELECT name, pk FROM pragma_table_info(?1, 'main')";
    let rows = self
        .connection
        .rows(facts, &[Datum::Text(table.name.clone())])?;
    let mut columns = Vec::new();
    let mut key = Vec::new();
    for row in &rows {
        if let [Datum::Text(name), place] = row.as_slice() {
            columns.push(name.clone());
            key.push(u8::try_from(place.integer()).unwrap_or(u8::MAX));
        }
    }
    if !columns.is_empty() && key.iter().all(|place| *place == 0) {
        columns.insert(0, ROWID_COLUMN.to_owned());
        key.insert(0, 1);
    }
    let width = table.key.len();
    let same_key = |ours: &[u8], theirs: &[u8]| {
        ours.iter()
            .zip(theirs)
            .all(|(ours, theirs)| (*ours > 0) == (*theirs > 0))
    };
    if width > columns.len() || !same_key(&key, &table.key) {
        return Ok(None);
    }
    columns.truncate(width);
    Ok(Some(Target {
        connection,
        place: format!("main.{}", quoted_name(&table.name)),
        columns,
        table: table.clone(),
    }))
}

struct Applying<'c> {
    connection: &'c Sqlite3,
    terms: &'c ApplyTerms,
    settled: Vec<Settled>,
}

fn is_constraint(code: c_int) -> bool {
    code & 0xff == SQLITE_CONSTRAINT
}

impl Applying<'_> {
    fn ask(&self, kind: c_int, iterator: &mut Sqlite3ChangesetIter) -> c_int {
        match self.terms.conflict {
            Some(conflict) => call!(conflict, self.terms.argument, kind, iterator),
            None => SQLITE_CHANGESET_ABORT,
        }
    }

    /// Asks the program about a conflict; answers whether the change is to be made anyway.
    fn settle(
        &mut self,
        target: &Target<'_>,
        change: &Change,
        kind: c_int,
        row: Option<Vec<Datum>>,
    ) -> Result<bool, Stop> {
        let mut iterator = Sqlite3ChangesetIter::default();
        iterator.show(&target.table, change);
        iterator.conflict = row.map(|row| row.into_iter().map(Sqlite3Value::new).collect());
        let may_replace = matches!(kind, SQLITE_CHANGESET_DATA | SQLITE_CHANGESET_CONFLICT);
        let replaces = match self.ask(kind, &mut iterator) {
            SQLITE_CHANGESET_OMIT => false,
            SQLITE_CHANGESET_REPLACE if may_replace => true,
            SQLITE_CHANGESET_ABORT => return Err(Stop::Aborted),
            _ => return Err(Stop::Failed(SQLITE_MISUSE)),
        };
        if may_replace || kind == SQLITE_CHANGESET_NOTFOUND {
            self.settled
                .push(Settled::of(&target.table, change, replaces));
        }
        Ok(replaces)
    }

    /// Makes one change; `false` when a constraint is in the way and it may work later.
    fn apply(&mut self, target: &Target<'_>, change: &Change) -> Result<bool, Stop> {
        let row = target.found(change)?;
        if self.terms.flags & APPLY_IGNORE_NOOP != 0 && target.is_made(change, row.as_deref()) {
            return Ok(true);
        }
        let conflict = match (change.operation, &row) {
            (Operation::Insert, Some(_)) => Some(SQLITE_CHANGESET_CONFLICT),
            (Operation::Update | Operation::Delete, None) => Some(SQLITE_CHANGESET_NOTFOUND),
            (Operation::Update | Operation::Delete, Some(row))
                if !target.is_as_said(change, row) =>
            {
                Some(SQLITE_CHANGESET_DATA)
            }
            _ => None,
        };
        if let Some(kind) = conflict {
            if !self.settle(target, change, kind, row)? {
                return Ok(true);
            }
            if change.operation == Operation::Insert {
                target.delete(change)?;
            }
        }
        match target.make(change) {
            Ok(()) => Ok(true),
            Err(code) if is_constraint(code) => Ok(false),
            Err(code) => Err(Stop::Failed(code)),
        }
    }

    fn apply_table(&mut self, target: &Target<'_>) -> Result<(), Stop> {
        let mut waiting: Vec<Change> = Vec::new();
        for change in &target.table.changes {
            if !self.wants(&target.table, Some(change)) {
                continue;
            }
            if !self.apply(target, change)? {
                waiting.push(change.clone());
            }
        }
        loop {
            let before = waiting.len();
            let mut still = Vec::new();
            for change in waiting {
                if !self.apply(target, &change)? {
                    still.push(change);
                }
            }
            waiting = still;
            if waiting.is_empty() || waiting.len() == before {
                break;
            }
        }
        for change in waiting {
            self.settle(target, &change, SQLITE_CHANGESET_CONSTRAINT, None)?;
        }
        Ok(())
    }

    fn wants(&self, table: &TableChanges, change: Option<&Change>) -> bool {
        match (&self.terms.filter, change) {
            (Some(ChangeWanted::ByTable(filter)), None) => {
                let name = CString::new(table.name.as_str()).unwrap_or_default();
                call!(filter, self.terms.argument, name.as_ptr()) != 0
            }
            (Some(ChangeWanted::ByChange(filter)), Some(change)) => {
                let mut iterator = Sqlite3ChangesetIter::default();
                iterator.show(table, change);
                call!(filter, self.terms.argument, &raw mut iterator) != 0
            }
            _ => true,
        }
    }

    fn broken_references(&self) -> Result<c_int, c_int> {
        let is_on = crate::serial::pragma_number(self.connection, "foreign_keys");
        if is_on != Some(1) {
            return Ok(0);
        }
        let rows = self.connection.rows("PRAGMA foreign_key_check", &[])?;
        Ok(as_int(rows.len()))
    }

    fn apply_all(&mut self, set: &ChangeSet) -> Result<(), Stop> {
        let before = self.broken_references()?;
        for table in &set.tables {
            if !self.wants(table, None) {
                continue;
            }
            match target_of(self.connection, table)? {
                Some(target) => self.apply_table(&target)?,
                None => {
                    let message = format!("no such table, or one of another shape: {}", table.name);
                    let message = CString::new(message).unwrap_or_default();
                    // SAFETY: the format takes one text.
                    unsafe {
                        crate::system::sqlite3_log(SQLITE_SCHEMA, c"%s".as_ptr(), message.as_ptr())
                    };
                }
            }
        }
        let broken = self.broken_references()? - before;
        if broken > 0 {
            let mut iterator = Sqlite3ChangesetIter {
                broken_references: Some(broken),
                ..Sqlite3ChangesetIter::default()
            };
            if self.ask(SQLITE_CHANGESET_FOREIGN_KEY, &mut iterator) != SQLITE_CHANGESET_OMIT {
                return Err(Stop::Aborted);
            }
        }
        Ok(())
    }
}

fn apply(
    db: *mut Sqlite3,
    set: Result<ChangeSet, c_int>,
    terms: &ApplyTerms,
    rebase: *mut *mut c_void,
    rebase_length: *mut c_int,
) -> c_int {
    put!(rebase, std::ptr::null_mut());
    put!(rebase_length, 0);
    let connection = enter!(db, SQLITE_MISUSE);
    let set = set.and_then(|set| match terms.flags & APPLY_INVERT {
        0 => Ok(set),
        _ => set.inverted(),
    });
    let set = match set {
        Ok(set) => set,
        Err(code) => return connection.fail(code),
    };
    let connection: &Sqlite3 = &connection;
    let has_savepoint = terms.flags & APPLY_NO_SAVEPOINT == 0;
    let run = |sql: &str| connection.rows(sql, &[]).map(drop);
    if has_savepoint && let Err(code) = run("SAVEPOINT changeset_apply") {
        return code;
    }
    let deferred = crate::serial::pragma_number(connection, "defer_foreign_keys") == Some(1);
    let fires = connection.has_triggers();
    let mut applying = Applying {
        connection,
        terms,
        settled: Vec::new(),
    };
    let done = run("PRAGMA defer_foreign_keys = 1")
        .map_err(Stop::Failed)
        .and_then(|()| {
            if terms.flags & APPLY_FK_NO_ACTION != 0 {
                connection.set_triggers(false);
            }
            let done = applying.apply_all(&set);
            connection.set_triggers(fires);
            done
        });
    if !deferred {
        let _ = run("PRAGMA defer_foreign_keys = 0");
    }
    let failure = match done {
        Ok(()) => None,
        Err(Stop::Aborted) => Some((SQLITE_ABORT, None)),
        Err(Stop::Failed(code)) => Some((connection.code().max(code), Some(connection.message()))),
    };
    if has_savepoint {
        if failure.is_some() {
            let _ = run("ROLLBACK TO changeset_apply");
        }
        if let Err(code) = run("RELEASE changeset_apply")
            && failure.is_none()
        {
            let _ = run("ROLLBACK TO changeset_apply");
            let _ = run("RELEASE changeset_apply");
            return code;
        }
    }
    match failure {
        Some((code, Some(message))) => connection.record(code, &message.to_string_lossy()),
        Some((code, None)) => connection.fail(code),
        None => {
            let settled = settled_bytes(&applying.settled);
            if !settled.is_empty() && !rebase.is_null() {
                put!(rebase, copy_with_zeros(&settled, 0));
                put!(rebase_length, as_int(settled.len()));
            }
            connection.succeeded()
        }
    }
}

fn by_table(filter: TableFilter) -> Option<ChangeWanted> {
    filter.map(ChangeWanted::ByTable)
}

fn by_change(filter: ChangeFilter) -> Option<ChangeWanted> {
    filter.map(ChangeWanted::ByChange)
}

fn value_at(
    iterator: *mut Sqlite3ChangesetIter,
    column: c_int,
    answer: *mut *mut Sqlite3Value,
    refused: c_int,
    row: impl Fn(&Sqlite3ChangesetIter) -> &[Option<Sqlite3Value>],
) -> c_int {
    put!(answer, std::ptr::null_mut());
    let Some(iterator) = live!(iterator) else {
        return SQLITE_MISUSE;
    };
    if iterator.operation == 0 || iterator.operation == refused {
        return SQLITE_MISUSE;
    }
    match usize::try_from(column)
        .ok()
        .and_then(|column| row(iterator).get(column))
    {
        Some(value) => {
            let value = value
                .as_ref()
                .map(|value| std::ptr::from_ref(value).cast_mut());
            put!(answer, value.unwrap_or(std::ptr::null_mut()));
            SQLITE_OK
        }
        None => SQLITE_RANGE,
    }
}

impl Sqlite3Changegroup {
    /// The key of a table: that of the changes so far, or of the database the group knows.
    fn key_of(&self, table: &str) -> Result<Vec<u8>, String> {
        let known = self
            .set
            .borrow()
            .tables
            .iter()
            .find(|known| known.name.eq_ignore_ascii_case(table))
            .map(|known| known.key.clone());
        if let Some(key) = known {
            return Ok(key);
        }
        let missing = || format!("no such table: {table}");
        // SAFETY: the program keeps the connection it named open while the group lives.
        let connection = unsafe { crate::connection::enter(self.db.get()) }.ok_or_else(missing)?;
        let wanted =
            [table, self.schema.borrow().as_str()].map(|part| Datum::Text(part.to_owned()));
        let rows = connection
            .rows("SELECT pk FROM pragma_table_info(?1, ?2)", &wanted)
            .map_err(|_| connection.message().to_string_lossy().into_owned())?;
        let place = |row: &Vec<Datum>| u8::try_from(row[0].integer()).unwrap_or(u8::MAX);
        let key: Vec<u8> = rows.iter().map(place).collect();
        if key.is_empty() {
            Err(missing())
        } else {
            Ok(key)
        }
    }

    fn fill(&self, is_new: c_int, column: c_int, value: Datum) -> c_int {
        let mut draft = self.draft.borrow_mut();
        let Some(draft) = draft.as_mut() else {
            return SQLITE_MISUSE;
        };
        let row = match (is_new != 0, draft.change.operation) {
            (true, Operation::Delete) | (false, Operation::Insert) => return SQLITE_MISUSE,
            (true, _) => &mut draft.change.new,
            (false, _) => &mut draft.change.old,
        };
        match usize::try_from(column)
            .ok()
            .and_then(|column| row.get_mut(column))
        {
            Some(slot) => {
                *slot = Some(value);
                SQLITE_OK
            }
            None => SQLITE_RANGE,
        }
    }

    /// Why a change built value by value cannot be added.
    fn fault(draft: &Draft, key: &[u8]) -> Option<&'static str> {
        let has_key = |row: &Row| {
            row.iter()
                .zip(key)
                .all(|(value, place)| *place == 0 || value.is_some())
        };
        let change = &draft.change;
        match change.operation {
            Operation::Insert if change.new.iter().any(Option::is_none) => {
                Some("invalid change: undefined value in new.* record")
            }
            Operation::Delete | Operation::Update if !has_key(&change.old) => {
                Some("invalid change: undefined value in PK of old.* record")
            }
            _ => None,
        }
    }
}

c_api! {
    /// Starts recording what the connection changes in one of its databases. Name the tables
    /// with [`sqlite3session_attach`].
    fn sqlite3session_create(
        db: *mut Sqlite3,
        schema: *const c_char,
        answer: *mut *mut Sqlite3Session,
    ) -> c_int {
        put!(answer, std::ptr::null_mut());
        let connection = enter!(db, SQLITE_MISUSE);
        let session = Box::into_raw(Box::new(Sqlite3Session {
            db,
            schema: text_in!(schema).unwrap_or("main").to_owned(),
            is_enabled: Cell::new(true),
            is_indirect: Cell::new(false),
            with_rowids: Cell::new(false),
            counts_size: Cell::new(false),
            every_table: Cell::new(false),
            wanted: RefCell::default(),
            filter: Cell::new(None),
            filter_argument: Cell::new(std::ptr::null_mut()),
            tables: RefCell::default(),
        }));
        connection.sessions.borrow_mut().push(session);
        connection.watch();
        put!(answer, session);
        SQLITE_OK
    }

    /// Ends a session, before its connection closes.
    fn sqlite3session_delete(session: *mut Sqlite3Session) {
        let Some(ended) = live!(session) else {
            return;
        };
        let connection = enter!(ended.db, ());
        connection.sessions.borrow_mut().retain(|known| !std::ptr::eq(*known, session));
        connection.watch();
        // SAFETY: the caller hands back a session of sqlite3session_create, used no more.
        drop(unsafe { Box::from_raw(session) });
    }

    /// Sets, or with a negative number asks for, how a session works: whether it can tell the
    /// size of its changeset, and whether it records tables without a primary key by rowid.
    fn sqlite3session_object_config(
        session: *mut Sqlite3Session,
        setting: c_int,
        argument: *mut c_void,
    ) -> c_int {
        let Some(session) = live!(session) else {
            return SQLITE_MISUSE;
        };
        let number = argument.cast::<c_int>();
        let wanted = live!(number).copied().unwrap_or(-1);
        let switch = match setting {
            OBJECT_SIZE => &session.counts_size,
            OBJECT_ROWID => &session.with_rowids,
            _ => return SQLITE_MISUSE,
        };
        if wanted >= 0 {
            if !session.tables.borrow().is_empty() {
                return SQLITE_MISUSE;
            }
            switch.set(wanted > 0);
        }
        put!(number, c_int::from(switch.get()));
        SQLITE_OK
    }

    /// Has the session record (1) or not (0), or with a negative number asks whether it does.
    fn sqlite3session_enable(session: *mut Sqlite3Session, on: c_int) -> c_int {
        let Some(session) = live!(session) else {
            return 0;
        };
        if on >= 0 {
            session.is_enabled.set(on > 0);
        }
        c_int::from(session.is_enabled.get())
    }

    /// Has the session mark its changes as indirect (1) or not (0), or with a negative number
    /// asks whether it does. Those of triggers always are.
    fn sqlite3session_indirect(session: *mut Sqlite3Session, on: c_int) -> c_int {
        let Some(session) = live!(session) else {
            return 0;
        };
        if on >= 0 {
            session.is_indirect.set(on > 0);
        }
        c_int::from(session.is_indirect.get())
    }

    /// Has the session record a table, or with NULL every table.
    fn sqlite3session_attach(session: *mut Sqlite3Session, table: *const c_char) -> c_int {
        let Some(session) = live!(session) else {
            return SQLITE_MISUSE;
        };
        match text_in!(table) {
            Some(table) => session.wanted.borrow_mut().push(table.to_owned()),
            None => session.every_table.set(true),
        }
        SQLITE_OK
    }

    /// Has `filter` asked about each table when every one is attached.
    fn sqlite3session_table_filter(
        session: *mut Sqlite3Session,
        filter: TableFilter,
        argument: *mut c_void,
    ) {
        if let Some(session) = live!(session) {
            session.every_table.set(true);
            session.filter.set(filter);
            session.filter_argument.set(argument);
        }
    }

    /// The changes recorded so far, as a changeset to free with `sqlite3_free`.
    fn sqlite3session_changeset(
        session: *mut Sqlite3Session,
        length: *mut c_int,
        answer: *mut *mut c_void,
    ) -> c_int {
        given(session, false, &Output::Memory(length, answer))
    }

    /// The changes recorded so far, as a changeset given piece by piece.
    fn sqlite3session_changeset_strm(
        session: *mut Sqlite3Session,
        output: OutputCallback,
        argument: *mut c_void,
    ) -> c_int {
        given(session, false, &Output::Pieces(output, argument))
    }

    /// The changes recorded so far, as a patchset to free with `sqlite3_free`.
    fn sqlite3session_patchset(
        session: *mut Sqlite3Session,
        length: *mut c_int,
        answer: *mut *mut c_void,
    ) -> c_int {
        given(session, true, &Output::Memory(length, answer))
    }

    /// The changes recorded so far, as a patchset given piece by piece.
    fn sqlite3session_patchset_strm(
        session: *mut Sqlite3Session,
        output: OutputCallback,
        argument: *mut c_void,
    ) -> c_int {
        given(session, true, &Output::Pieces(output, argument))
    }

    /// How many bytes the session's changeset would have; 0 unless
    /// `SQLITE_SESSION_OBJCONFIG_SIZE` was set.
    fn sqlite3session_changeset_size(session: *mut Sqlite3Session) -> i64 {
        let Some(session) = live!(session).filter(|session| session.counts_size.get()) else {
            return 0;
        };
        let connection = enter!(session.db, 0);
        let set = session.changes(&connection, false);
        set.map_or(0, |set| i64::try_from(set.bytes().len()).unwrap_or(i64::MAX))
    }

    /// Records the changes that would make a table of another database of the connection into
    /// the session's.
    fn sqlite3session_diff(
        session: *mut Sqlite3Session,
        from: *const c_char,
        table: *const c_char,
        errmsg: *mut *mut c_char,
    ) -> c_int {
        put!(errmsg, std::ptr::null_mut());
        let (Some(session), Some(from), Some(table)) =
            (live!(session), text_in!(from), text_in!(table))
        else {
            return SQLITE_MISUSE;
        };
        let connection = enter!(session.db, SQLITE_MISUSE);
        match session.compare(&connection, from, table) {
            Ok(()) => SQLITE_OK,
            Err((code, message)) => {
                put!(errmsg, copy_text(message.as_bytes()));
                code
            }
        }
    }

    /// 1 when the session has recorded nothing.
    fn sqlite3session_isempty(session: *mut Sqlite3Session) -> c_int {
        let is_empty = |session: &Sqlite3Session| {
            session.tables.borrow().iter().all(|table| table.rows.is_empty())
        };
        c_int::from(live!(session).is_none_or(is_empty))
    }

    /// About how many bytes the session's records take.
    fn sqlite3session_memory_used(session: *mut Sqlite3Session) -> i64 {
        let size = |datum: &Datum| match datum {
            Datum::Text(text) => size_of::<Datum>() + text.len(),
            Datum::Blob(bytes) => size_of::<Datum>() + bytes.len(),
            _ => size_of::<Datum>(),
        };
        live!(session).map_or(0, |session| {
            let tables = session.tables.borrow();
            let rows = tables.iter().flat_map(|table| &table.rows);
            let bytes: usize = rows
                .flat_map(|row| row.key.iter().chain(row.before.iter().flatten()))
                .map(size)
                .sum();
            i64::try_from(bytes).unwrap_or(i64::MAX)
        })
    }

    /// Sets how the library streams changesets: the bytes of one piece.
    fn sqlite3session_config(setting: c_int, argument: *mut c_void) -> c_int {
        if setting != CONFIG_PIECE_BYTES {
            return SQLITE_MISUSE;
        }
        let number = argument.cast::<c_int>();
        if let Some(bytes) = live!(number).copied().filter(|bytes| *bytes > 0) {
            PIECE_BYTES.store(bytes, Relaxed);
        }
        put!(number, PIECE_BYTES.load(Relaxed));
        SQLITE_OK
    }

    /// Starts a walk over the changes of a changeset or patchset.
    fn sqlite3changeset_start(
        answer: *mut *mut Sqlite3ChangesetIter,
        length: c_int,
        bytes: *mut c_void,
    ) -> c_int {
        started(answer, Ok(bytes_in!(bytes, length.max(0)).unwrap_or_default().to_vec()), 0)
    }

    /// [`sqlite3changeset_start`] with flags, among them to walk the changes that undo it.
    fn sqlite3changeset_start_v2(
        answer: *mut *mut Sqlite3ChangesetIter,
        length: c_int,
        bytes: *mut c_void,
        flags: c_int,
    ) -> c_int {
        started(answer, Ok(bytes_in!(bytes, length.max(0)).unwrap_or_default().to_vec()), flags)
    }

    /// [`sqlite3changeset_start`] for a changeset taken piece by piece.
    fn sqlite3changeset_start_strm(
        answer: *mut *mut Sqlite3ChangesetIter,
        input: InputCallback,
        argument: *mut c_void,
    ) -> c_int {
        started(answer, gathered(input, argument), 0)
    }

    /// [`sqlite3changeset_start_v2`] for a changeset taken piece by piece.
    fn sqlite3changeset_start_v2_strm(
        answer: *mut *mut Sqlite3ChangesetIter,
        input: InputCallback,
        argument: *mut c_void,
        flags: c_int,
    ) -> c_int {
        started(answer, gathered(input, argument), flags)
    }

    /// Moves to the next change: `SQLITE_ROW`, or `SQLITE_DONE` past the last.
    fn sqlite3changeset_next(iterator: *mut Sqlite3ChangesetIter) -> c_int {
        // SAFETY: the caller passes NULL or a live walk that no other call uses.
        let Some(iterator) = (unsafe { iterator.as_mut() }) else {
            return SQLITE_MISUSE;
        };
        match (iterator.error, iterator.next()) {
            (SQLITE_OK, true) => SQLITE_ROW,
            (SQLITE_OK, false) => SQLITE_DONE,
            (code, _) => code,
        }
    }

    /// The current change's table, its number of columns, what happened, and whether it was
    /// indirect.
    fn sqlite3changeset_op(
        iterator: *mut Sqlite3ChangesetIter,
        table: *mut *const c_char,
        columns: *mut c_int,
        operation: *mut c_int,
        indirect: *mut c_int,
    ) -> c_int {
        let Some(iterator) = live!(iterator).filter(|iterator| iterator.operation != 0) else {
            return SQLITE_MISUSE;
        };
        put!(table, iterator.name.as_ptr());
        put!(columns, as_int(iterator.key.len()));
        put!(operation, iterator.operation);
        put!(indirect, c_int::from(iterator.indirect));
        SQLITE_OK
    }

    /// For each column of the current change's table its place in the primary key, or 0.
    fn sqlite3changeset_pk(
        iterator: *mut Sqlite3ChangesetIter,
        key: *mut *mut u8,
        columns: *mut c_int,
    ) -> c_int {
        let Some(iterator) = live!(iterator).filter(|iterator| iterator.operation != 0) else {
            return SQLITE_MISUSE;
        };
        put!(key, iterator.key.as_ptr().cast_mut());
        put!(columns, as_int(iterator.key.len()));
        SQLITE_OK
    }

    /// The value a column had, NULL for one the change says nothing of; for an update or delete.
    fn sqlite3changeset_old(
        iterator: *mut Sqlite3ChangesetIter,
        column: c_int,
        answer: *mut *mut Sqlite3Value,
    ) -> c_int {
        value_at(iterator, column, answer, SQLITE_INSERT, |iterator| &iterator.old)
    }

    /// The value a column gets, NULL for one the change says nothing of; for an update or
    /// insert.
    fn sqlite3changeset_new(
        iterator: *mut Sqlite3ChangesetIter,
        column: c_int,
        answer: *mut *mut Sqlite3Value,
    ) -> c_int {
        value_at(iterator, column, answer, SQLITE_DELETE, |iterator| &iterator.new)
    }

    /// The value a column has in the row a change is in conflict with, inside a conflict
    /// handler.
    fn sqlite3changeset_conflict(
        iterator: *mut Sqlite3ChangesetIter,
        column: c_int,
        answer: *mut *mut Sqlite3Value,
    ) -> c_int {
        put!(answer, std::ptr::null_mut());
        let row = live!(iterator).and_then(|iterator| iterator.conflict.as_ref());
        let Some(row) = row else {
            return SQLITE_MISUSE;
        };
        match usize::try_from(column).ok().and_then(|column| row.get(column)) {
            Some(value) => {
                put!(answer, std::ptr::from_ref(value).cast_mut());
                SQLITE_OK
            }
            None => SQLITE_RANGE,
        }
    }

    /// How many foreign keys the changes broke, inside a conflict handler told of it.
    fn sqlite3changeset_fk_conflicts(
        iterator: *mut Sqlite3ChangesetIter,
        answer: *mut c_int,
    ) -> c_int {
        match live!(iterator).and_then(|iterator| iterator.broken_references) {
            Some(count) => {
                put!(answer, count);
                SQLITE_OK
            }
            None => SQLITE_MISUSE,
        }
    }

    /// Ends a walk; answers the error it ran into, if any.
    fn sqlite3changeset_finalize(iterator: *mut Sqlite3ChangesetIter) -> c_int {
        if iterator.is_null() {
            return SQLITE_OK;
        }
        // SAFETY: the caller hands back a walk of sqlite3changeset_start, used no more.
        unsafe { Box::from_raw(iterator) }.error
    }

    /// The changeset that undoes another.
    fn sqlite3changeset_invert(
        length: c_int,
        bytes: *const c_void,
        answer_length: *mut c_int,
        answer: *mut *mut c_void,
    ) -> c_int {
        let set = parsed(bytes_in!(bytes, length.max(0)));
        let inverted = set.and_then(|set| set.inverted()).map(|set| set.bytes());
        Output::Memory(answer_length, answer).give(inverted)
    }

    /// [`sqlite3changeset_invert`] piece by piece.
    fn sqlite3changeset_invert_strm(
        input: InputCallback,
        input_argument: *mut c_void,
        output: OutputCallback,
        argument: *mut c_void,
    ) -> c_int {
        let set = gathered(input, input_argument).and_then(|bytes| ChangeSet::parse(&bytes));
        let inverted = set.and_then(|set| set.inverted()).map(|set| set.bytes());
        Output::Pieces(output, argument).give(inverted)
    }

    /// The changeset that does what one and then another does.
    fn sqlite3changeset_concat(
        first_length: c_int,
        first: *mut c_void,
        second_length: c_int,
        second: *mut c_void,
        answer_length: *mut c_int,
        answer: *mut *mut c_void,
    ) -> c_int {
        let first = parsed(bytes_in!(first, first_length.max(0)));
        let second = parsed(bytes_in!(second, second_length.max(0)));
        Output::Memory(answer_length, answer).give(joined(first, second))
    }

    /// [`sqlite3changeset_concat`] piece by piece.
    fn sqlite3changeset_concat_strm(
        first: InputCallback,
        first_argument: *mut c_void,
        second: InputCallback,
        second_argument: *mut c_void,
        output: OutputCallback,
        argument: *mut c_void,
    ) -> c_int {
        let read = |input, argument| {
            gathered(input, argument).and_then(|bytes| ChangeSet::parse(&bytes))
        };
        let both = joined(read(first, first_argument), read(second, second_argument));
        Output::Pieces(output, argument).give(both)
    }

    /// Makes the changes of a changeset in the connection's main database, asking `conflict`
    /// about each that does not fit.
    fn sqlite3changeset_apply(
        db: *mut Sqlite3,
        length: c_int,
        bytes: *mut c_void,
        filter: TableFilter,
        conflict: ConflictCallback,
        argument: *mut c_void,
    ) -> c_int {
        let terms = ApplyTerms { filter: by_table(filter), conflict, argument, flags: 0 };
        let nowhere = std::ptr::null_mut();
        apply(db, parsed(bytes_in!(bytes, length.max(0))), &terms, nowhere, std::ptr::null_mut())
    }

    /// [`sqlite3changeset_apply`] with flags, answering how conflicts were settled, for a
    /// rebaser.
    fn sqlite3changeset_apply_v2(
        db: *mut Sqlite3,
        length: c_int,
        bytes: *mut c_void,
        filter: TableFilter,
        conflict: ConflictCallback,
        argument: *mut c_void,
        rebase: *mut *mut c_void,
        rebase_length: *mut c_int,
        flags: c_int,
    ) -> c_int {
        let terms = ApplyTerms { filter: by_table(filter), conflict, argument, flags };
        apply(db, parsed(bytes_in!(bytes, length.max(0))), &terms, rebase, rebase_length)
    }

    /// [`sqlite3changeset_apply_v2`] with a filter that is asked about each change.
    fn sqlite3changeset_apply_v3(
        db: *mut Sqlite3,
        length: c_int,
        bytes: *mut c_void,
        filter: ChangeFilter,
        conflict: ConflictCallback,
        argument: *mut c_void,
        rebase: *mut *mut c_void,
        rebase_length: *mut c_int,
        flags: c_int,
    ) -> c_int {
        let terms = ApplyTerms { filter: by_change(filter), conflict, argument, flags };
        apply(db, parsed(bytes_in!(bytes, length.max(0))), &terms, rebase, rebase_length)
    }

    /// [`sqlite3changeset_apply`] for a changeset taken piece by piece.
    fn sqlite3changeset_apply_strm(
        db: *mut Sqlite3,
        input: InputCallback,
        input_argument: *mut c_void,
        filter: TableFilter,
        conflict: ConflictCallback,
        argument: *mut c_void,
    ) -> c_int {
        let set = gathered(input, input_argument).and_then(|bytes| ChangeSet::parse(&bytes));
        let terms = ApplyTerms { filter: by_table(filter), conflict, argument, flags: 0 };
        apply(db, set, &terms, std::ptr::null_mut(), std::ptr::null_mut())
    }

    /// [`sqlite3changeset_apply_v2`] for a changeset taken piece by piece.
    fn sqlite3changeset_apply_v2_strm(
        db: *mut Sqlite3,
        input: InputCallback,
        input_argument: *mut c_void,
        filter: TableFilter,
        conflict: ConflictCallback,
        argument: *mut c_void,
        rebase: *mut *mut c_void,
        rebase_length: *mut c_int,
        flags: c_int,
    ) -> c_int {
        let set = gathered(input, input_argument).and_then(|bytes| ChangeSet::parse(&bytes));
        let terms = ApplyTerms { filter: by_table(filter), conflict, argument, flags };
        apply(db, set, &terms, rebase, rebase_length)
    }

    /// [`sqlite3changeset_apply_v3`] for a changeset taken piece by piece.
    fn sqlite3changeset_apply_v3_strm(
        db: *mut Sqlite3,
        input: InputCallback,
        input_argument: *mut c_void,
        filter: ChangeFilter,
        conflict: ConflictCallback,
        argument: *mut c_void,
        rebase: *mut *mut c_void,
        rebase_length: *mut c_int,
        flags: c_int,
    ) -> c_int {
        let set = gathered(input, input_argument).and_then(|bytes| ChangeSet::parse(&bytes));
        let terms = ApplyTerms { filter: by_change(filter), conflict, argument, flags };
        apply(db, set, &terms, rebase, rebase_length)
    }

    /// A new, empty group of changesets.
    fn sqlite3changegroup_new(answer: *mut *mut Sqlite3Changegroup) -> c_int {
        put!(answer, Box::into_raw(Box::default()));
        SQLITE_OK
    }

    /// Frees a group.
    fn sqlite3changegroup_delete(group: *mut Sqlite3Changegroup) {
        if !group.is_null() {
            // SAFETY: the caller hands back a group of sqlite3changegroup_new, used no more.
            drop(unsafe { Box::from_raw(group) });
        }
    }

    /// Has the group look tables up in a database, for changes built value by value.
    fn sqlite3changegroup_schema(
        group: *mut Sqlite3Changegroup,
        db: *mut Sqlite3,
        schema: *const c_char,
    ) -> c_int {
        let Some(group) = live!(group) else {
            return SQLITE_MISUSE;
        };
        group.db.set(db);
        group.schema.replace(text_in!(schema).unwrap_or("main").to_owned());
        SQLITE_OK
    }

    /// Sets how the group works: whether it holds a patchset, before the first change.
    fn sqlite3changegroup_config(
        group: *mut Sqlite3Changegroup,
        setting: c_int,
        argument: *mut c_void,
    ) -> c_int {
        let (Some(group), GROUP_IS_PATCH) = (live!(group), setting) else {
            return SQLITE_MISUSE;
        };
        let number = argument.cast::<c_int>();
        let wanted = live!(number).copied().unwrap_or(-1);
        let mut set = group.set.borrow_mut();
        if wanted >= 0 {
            if !set.tables.is_empty() {
                return SQLITE_MISUSE;
            }
            set.is_patch = wanted > 0;
        }
        put!(number, c_int::from(set.is_patch));
        SQLITE_OK
    }

    /// Adds a changeset to the group, after those in it.
    fn sqlite3changegroup_add(
        group: *mut Sqlite3Changegroup,
        length: c_int,
        bytes: *mut c_void,
    ) -> c_int {
        let Some(group) = live!(group) else {
            return SQLITE_MISUSE;
        };
        let more = parsed(bytes_in!(bytes, length.max(0)));
        added(group, more)
    }

    /// [`sqlite3changegroup_add`] piece by piece.
    fn sqlite3changegroup_add_strm(
        group: *mut Sqlite3Changegroup,
        input: InputCallback,
        argument: *mut c_void,
    ) -> c_int {
        let Some(group) = live!(group) else {
            return SQLITE_MISUSE;
        };
        added(group, gathered(input, argument).and_then(|bytes| ChangeSet::parse(&bytes)))
    }

    /// Adds the current change of a walk to the group.
    fn sqlite3changegroup_add_change(
        group: *mut Sqlite3Changegroup,
        iterator: *mut Sqlite3ChangesetIter,
    ) -> c_int {
        let (Some(group), Some(iterator)) = (live!(group), live!(iterator)) else {
            return SQLITE_MISUSE;
        };
        let Some(change) = iterator.current() else {
            return SQLITE_ERROR;
        };
        let name = iterator.name.to_string_lossy();
        match group.set.borrow_mut().table(&name, &iterator.key) {
            Ok(table) => {
                table.add(change);
                SQLITE_OK
            }
            Err(code) => code,
        }
    }

    /// The group's changes as one changeset.
    fn sqlite3changegroup_output(
        group: *mut Sqlite3Changegroup,
        length: *mut c_int,
        answer: *mut *mut c_void,
    ) -> c_int {
        let bytes = live!(group).map(|group| group.set.borrow().bytes());
        Output::Memory(length, answer).give(bytes.ok_or(SQLITE_MISUSE))
    }

    /// [`sqlite3changegroup_output`] piece by piece.
    fn sqlite3changegroup_output_strm(
        group: *mut Sqlite3Changegroup,
        output: OutputCallback,
        argument: *mut c_void,
    ) -> c_int {
        let bytes = live!(group).map(|group| group.set.borrow().bytes());
        Output::Pieces(output, argument).give(bytes.ok_or(SQLITE_MISUSE))
    }

    /// Starts a change of a table, whose values the functions after it fill in.
    fn sqlite3changegroup_change_begin(
        group: *mut Sqlite3Changegroup,
        operation: c_int,
        table: *const c_char,
        indirect: c_int,
        errmsg: *mut *mut c_char,
    ) -> c_int {
        put!(errmsg, std::ptr::null_mut());
        let (Some(group), Some(operation), Some(table)) =
            (live!(group), Operation::of(operation), text_in!(table))
        else {
            return SQLITE_MISUSE;
        };
        if group.draft.borrow().is_some() {
            return SQLITE_MISUSE;
        }
        let width = match group.key_of(table) {
            Ok(key) => key.len(),
            Err(message) => {
                put!(errmsg, copy_text(message.as_bytes()));
                return SQLITE_ERROR;
            }
        };
        let row = |is_there: bool| if is_there { vec![None; width] } else { Row::new() };
        group.draft.replace(Some(Draft {
            table: table.to_owned(),
            change: Change {
                operation,
                indirect: indirect != 0,
                old: row(operation != Operation::Insert),
                new: row(operation != Operation::Delete),
            },
        }));
        SQLITE_OK
    }

    /// Fills in an integer of the change being built, of its new or old row.
    fn sqlite3changegroup_change_int64(
        group: *mut Sqlite3Changegroup,
        is_new: c_int,
        column: c_int,
        value: i64,
    ) -> c_int {
        live!(group).map_or(SQLITE_MISUSE, |group| {
            group.fill(is_new, column, Datum::Integer(value))
        })
    }

    /// Fills in a NULL of the change being built.
    fn sqlite3changegroup_change_null(
        group: *mut Sqlite3Changegroup,
        is_new: c_int,
        column: c_int,
    ) -> c_int {
        live!(group).map_or(SQLITE_MISUSE, |group| group.fill(is_new, column, Datum::Null))
    }

    /// Fills in a floating-point number of the change being built.
    fn sqlite3changegroup_change_double(
        group: *mut Sqlite3Changegroup,
        is_new: c_int,
        column: c_int,
        value: c_double,
    ) -> c_int {
        live!(group).map_or(SQLITE_MISUSE, |group| {
            group.fill(is_new, column, Datum::Real(value))
        })
    }

    /// Fills in a text of the change being built, up to its NUL when the length is negative.
    fn sqlite3changegroup_change_text(
        group: *mut Sqlite3Changegroup,
        is_new: c_int,
        column: c_int,
        text: *const c_char,
        length: c_int,
    ) -> c_int {
        let value = Datum::text_of(bytes_in!(text, length).unwrap_or_default());
        live!(group).map_or(SQLITE_MISUSE, |group| group.fill(is_new, column, value))
    }

    /// Fills in a blob of the change being built.
    fn sqlite3changegroup_change_blob(
        group: *mut Sqlite3Changegroup,
        is_new: c_int,
        column: c_int,
        bytes: *const c_void,
        length: c_int,
    ) -> c_int {
        let value = Datum::Blob(bytes_in!(bytes, length.max(0)).unwrap_or_default().to_vec());
        live!(group).map_or(SQLITE_MISUSE, |group| group.fill(is_new, column, value))
    }

    /// Ends the change being built and adds it to the group, or drops it with `discards`.
    fn sqlite3changegroup_change_finish(
        group: *mut Sqlite3Changegroup,
        discards: c_int,
        errmsg: *mut *mut c_char,
    ) -> c_int {
        put!(errmsg, std::ptr::null_mut());
        let Some(group) = live!(group) else {
            return SQLITE_MISUSE;
        };
        let Some(draft) = group.draft.take().filter(|_| discards == 0) else {
            return SQLITE_OK;
        };
        let refused = |message: &str| {
            put!(errmsg, copy_text(message.as_bytes()));
            SQLITE_ERROR
        };
        let key = match group.key_of(&draft.table) {
            Ok(key) => key,
            Err(message) => return refused(&message),
        };
        if let Some(fault) = Sqlite3Changegroup::fault(&draft, &key) {
            return refused(fault);
        }
        match group.set.borrow_mut().table(&draft.table, &key) {
            Ok(table) => {
                table.add(draft.change);
                SQLITE_OK
            }
            Err(code) => code,
        }
    }

    /// A new rebaser.
    fn sqlite3rebaser_create(answer: *mut *mut Sqlite3Rebaser) -> c_int {
        put!(answer, Box::into_raw(Box::default()));
        SQLITE_OK
    }

    /// Tells the rebaser how the conflicts of a changeset that was applied were settled, as
    /// [`sqlite3changeset_apply_v2`] answered.
    fn sqlite3rebaser_configure(
        rebaser: *mut Sqlite3Rebaser,
        length: c_int,
        bytes: *const c_void,
    ) -> c_int {
        let Some(rebaser) = live!(rebaser) else {
            return SQLITE_MISUSE;
        };
        match parse_settled(bytes_in!(bytes, length.max(0)).unwrap_or_default()) {
            Ok(settled) => {
                rebaser.settled.borrow_mut().extend(settled);
                SQLITE_OK
            }
            Err(code) => code,
        }
    }

    /// The changeset as it would be had it been made after the one that was applied.
    fn sqlite3rebaser_rebase(
        rebaser: *mut Sqlite3Rebaser,
        length: c_int,
        bytes: *const c_void,
        answer_length: *mut c_int,
        answer: *mut *mut c_void,
    ) -> c_int {
        let set = parsed(bytes_in!(bytes, length.max(0)));
        Output::Memory(answer_length, answer).give(rebased_bytes(live!(rebaser), set))
    }

    /// [`sqlite3rebaser_rebase`] piece by piece.
    fn sqlite3rebaser_rebase_strm(
        rebaser: *mut Sqlite3Rebaser,
        input: InputCallback,
        input_argument: *mut c_void,
        output: OutputCallback,
        argument: *mut c_void,
    ) -> c_int {
        let set = gathered(input, input_argument).and_then(|bytes| ChangeSet::parse(&bytes));
        Output::Pieces(output, argument).give(rebased_bytes(live!(rebaser), set))
    }

    /// Frees a rebaser.
    fn sqlite3rebaser_delete(rebaser: *mut Sqlite3Rebaser) {
        if !rebaser.is_null() {
            // SAFETY: the caller hands back a rebaser of sqlite3rebaser_create, used no more.
            drop(unsafe { Box::from_raw(rebaser) });
        }
    }
}

fn given(session: *mut Sqlite3Session, is_patch: bool, output: &Output) -> c_int {
    let Some(session) = live!(session) else {
        return SQLITE_MISUSE;
    };
    let connection = enter!(session.db, SQLITE_MISUSE);
    let changes = session.changes(&connection, is_patch);
    output.give(changes.map(|set| set.bytes()))
}

fn added(group: &Sqlite3Changegroup, more: Result<ChangeSet, c_int>) -> c_int {
    more.and_then(|more| group.set.borrow_mut().add(more))
        .err()
        .unwrap_or(SQLITE_OK)
}

fn rebased_bytes(
    rebaser: Option<&Sqlite3Rebaser>,
    set: Result<ChangeSet, c_int>,
) -> Result<Vec<u8>, c_int> {
    let rebaser = rebaser.ok_or(SQLITE_MISUSE)?;
    Ok(rebased(&set?, &rebaser.settled.borrow()).bytes())
}

impl Sqlite3Session {
    /// Records what makes the table of the database `from` into the session's.
    fn compare(
        &self,
        connection: &Sqlite3,
        from: &str,
        table: &str,
    ) -> Result<(), (c_int, String)> {
        let failed = |code: c_int| (code, connection.message().to_string_lossy().into_owned());
        let shape = |schema: &str| -> Result<Vec<(String, u8)>, (c_int, String)> {
            let wanted = [table, schema].map(|part| Datum::Text(part.to_owned()));
            let rows = connection
                .rows("SELECT name, pk FROM pragma_table_info(?1, ?2)", &wanted)
                .map_err(failed)?;
            Ok(rows
                .into_iter()
                .filter_map(|row| match row.as_slice() {
                    [Datum::Text(name), place] => {
                        let place = u8::try_from(place.integer()).unwrap_or(u8::MAX);
                        Some((name.clone(), place))
                    }
                    _ => None,
                })
                .collect())
        };
        let (ours, theirs) = (shape(&self.schema)?, shape(from)?);
        if ours != theirs || ours.is_empty() {
            return Err((SQLITE_SCHEMA, "table schemas do not match".to_owned()));
        }
        let (columns, key): (Vec<String>, Vec<u8>) = ours.into_iter().unzip();
        if key.iter().all(|place| *place == 0) {
            return Ok(());
        }
        let rows = |schema: &str| {
            let sql = format!(
                "SELECT {} FROM {}.{}",
                names(&columns),
                quoted_name(schema),
                quoted_name(table)
            );
            connection.rows(&sql, &[]).map_err(failed)
        };
        let (now, before) = (rows(&self.schema)?, rows(from)?);
        let mut tables = self.tables.borrow_mut();
        let at = tables
            .iter()
            .position(|known| known.name.eq_ignore_ascii_case(table));
        let at = at.unwrap_or_else(|| {
            tables.push(RecordedTable {
                name: table.to_ascii_lowercase(),
                columns: columns.clone(),
                key: key.clone(),
                rows: Vec::new(),
            });
            tables.len() - 1
        });
        let recorded = &mut tables[at];
        for row in &before {
            let found = key_of(&key, row);
            if now.iter().any(|now| now == row) {
                continue;
            }
            recorded.note(Some(row.clone()), found, self.is_indirect.get());
        }
        for row in &now {
            let found = key_of(&key, row);
            if !before.iter().any(|before| key_of(&key, before) == found) {
                recorded.note(None, found, self.is_indirect.get());
            }
        }
        Ok(())
    }
}
