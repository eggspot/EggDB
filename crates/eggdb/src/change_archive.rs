use crate::{CommitStamp, Error, ErrorKind, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const MAGIC: &[u8; 8] = b"EGGCHG01";
const SEGMENT_BYTES: u64 = 64 << 20;
const PENDING: u8 = 1;
const COMMITTED: u8 = 2;
const ABORTED: u8 = 3;
const BASE: u8 = 4;
const GAP: u8 = 5;
const MOST_RECORD_BYTES: u64 = 1 << 34;
const SEGMENT_PREFIX: &str = "changes-";
const SEGMENT_SUFFIX: &str = ".eggcl";

/// One key's change in an archived commit: its new stored bytes, or `None` once deleted.
pub type ArchivedChange = (Vec<u8>, Option<Vec<u8>>);

/// What the change archive holds, in order: the stamp the archive started from, each commit's
/// changes with its stamp, and the stamps where commits were made without archiving them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchivedEvent {
    /// The archive starts after the commit with this stamp.
    Base(CommitStamp),
    /// One commit: its stamp and every key it changed.
    Commit(CommitStamp, Vec<ArchivedChange>),
    /// Commits up to this stamp were made while the archive was not kept, so no replay may
    /// cross it.
    Gap(CommitStamp),
}

struct Segment {
    file: File,
    bytes: u64,
    number: u64,
}

/// The continuous change archive of a database (D1019): every commit's changed keys,
/// appended before the commit and confirmed after it, in segment files of a directory.
pub(crate) struct ChangeArchive {
    pub(crate) directory: PathBuf,
    segment: Mutex<Option<Segment>>,
    failed: AtomicBool,
    shipper: Option<ChangeShipper>,
}

/// Where shipped objects of the change archive are named: this prefix and the segment's file
/// name, with `.<offset>` in 16 hexadecimal digits for a piece of a segment still growing.
pub const SHIPPED_CHANGES_PREFIX: &str = "changes/";
const SHIPPED_RECORD: &str = "shipped.txt";
const SHIP_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ShippedSegment {
    bytes: u64,
    whole: bool,
    pieces: Vec<u64>,
}

fn shipped_record_line(number: u64, segment: &ShippedSegment) -> String {
    let pieces: Vec<String> = segment.pieces.iter().map(|offset| format!("{offset:x}")).collect();
    format!("{number:x} {:x} {} {}\n", segment.bytes, u8::from(segment.whole), pieces.join(","))
}

fn parse_shipped_record(text: &str) -> std::collections::BTreeMap<u64, ShippedSegment> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let number = u64::from_str_radix(fields.next()?, 16).ok()?;
            let bytes = u64::from_str_radix(fields.next()?, 16).ok()?;
            let whole = fields.next()? == "1";
            let pieces = fields
                .next()
                .unwrap_or("")
                .split(',')
                .filter(|piece| !piece.is_empty())
                .filter_map(|piece| u64::from_str_radix(piece, 16).ok())
                .collect();
            Some((number, ShippedSegment { bytes, whole, pieces }))
        })
        .collect()
}

fn piece_name(number: u64, offset: u64) -> String {
    format!("{SHIPPED_CHANGES_PREFIX}{}.{offset:016x}", segment_name(number))
}

struct ShippingState {
    directory: PathBuf,
    objects: std::sync::Arc<dyn crate::page_store::ObjectStore>,
    shipped: Mutex<std::collections::BTreeMap<u64, ShippedSegment>>,
}

impl ShippingState {
    fn ship(&self) -> std::result::Result<(), String> {
        let mut shipped = self.shipped.lock().map_err(|_| "the change archive's shipping failed".to_owned())?;
        let numbers = segment_numbers(&self.directory).map_err(|error| error.to_string())?;
        let Some(&last) = numbers.last() else {
            return Ok(());
        };
        let mut changed = false;
        for &number in &numbers {
            let path = self.directory.join(segment_name(number));
            let entry = shipped.entry(number).or_default();
            if entry.whole {
                continue;
            }
            let length = std::fs::metadata(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?.len();
            if number < last {
                let bytes = std::fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                self.objects.put(&format!("{SHIPPED_CHANGES_PREFIX}{}", segment_name(number)), &bytes)?;
                for offset in std::mem::take(&mut entry.pieces) {
                    self.objects.delete(&piece_name(number, offset))?;
                }
                *entry = ShippedSegment { bytes: length, whole: true, pieces: Vec::new() };
                changed = true;
                continue;
            }
            if length <= entry.bytes {
                continue;
            }
            let mut file = File::open(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            let Some(new) = bytes.get(usize::try_from(entry.bytes).unwrap_or(usize::MAX)..) else {
                continue;
            };
            self.objects.put(&piece_name(number, entry.bytes), new)?;
            entry.pieces.push(entry.bytes);
            entry.bytes = bytes.len() as u64;
            changed = true;
        }
        if changed {
            let text: String = shipped.iter().map(|(number, segment)| shipped_record_line(*number, segment)).collect();
            std::fs::write(self.directory.join(SHIPPED_RECORD), text)
                .map_err(|error| format!("cannot record what was shipped in {}: {error}", self.directory.display()))?;
        }
        Ok(())
    }
}

struct ChangeShipper {
    state: std::sync::Arc<ShippingState>,
    stop: std::sync::Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ChangeShipper {
    fn start(directory: &Path, objects: std::sync::Arc<dyn crate::page_store::ObjectStore>) -> Self {
        let shipped = std::fs::read_to_string(directory.join(SHIPPED_RECORD)).map(|text| parse_shipped_record(&text)).unwrap_or_default();
        let state = std::sync::Arc::new(ShippingState { directory: directory.to_path_buf(), objects, shipped: Mutex::new(shipped) });
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread = {
            let state = std::sync::Arc::clone(&state);
            let stop = std::sync::Arc::clone(&stop);
            std::thread::Builder::new()
                .name("eggdb-change-shipping".to_owned())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        std::thread::park_timeout(SHIP_EVERY);
                        let _ = state.ship();
                    }
                })
                .ok()
        };
        Self { state, stop, thread }
    }
}

impl Drop for ChangeShipper {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        let _ = self.state.ship();
    }
}

/// Writes the change archive objects shipped by
/// [`Options::ship_changes_to`](crate::Options::ship_changes_to), given as name and bytes, into
/// `directory` as segment files: a segment shipped whole as itself, one still growing as its
/// pieces joined in offset order (a piece overlapping what is already joined adds only what
/// follows). Returns how many segments were written.
///
/// # Errors
///
/// A segment whose pieces leave a hole, or a file that cannot be written.
pub fn assemble_shipped_changes(objects: Vec<(String, Vec<u8>)>, directory: &Path) -> Result<usize> {
    let mut wholes: std::collections::BTreeMap<String, Vec<u8>> = std::collections::BTreeMap::new();
    let mut pieces: std::collections::BTreeMap<String, Vec<(u64, Vec<u8>)>> = std::collections::BTreeMap::new();
    for (name, bytes) in objects {
        let name = name.rsplit('/').next().unwrap_or(&name).to_owned();
        if !name.starts_with(SEGMENT_PREFIX) {
            continue;
        }
        if name.ends_with(SEGMENT_SUFFIX) {
            wholes.insert(name, bytes);
            continue;
        }
        let Some((segment, offset)) = name.rsplit_once('.') else {
            continue;
        };
        let Ok(offset) = u64::from_str_radix(offset, 16) else {
            continue;
        };
        if segment.ends_with(SEGMENT_SUFFIX) {
            pieces.entry(segment.to_owned()).or_default().push((offset, bytes));
        }
    }
    for (segment, mut parts) in pieces {
        if wholes.contains_key(&segment) {
            continue;
        }
        parts.sort_by_key(|(offset, _)| *offset);
        let mut joined: Vec<u8> = Vec::new();
        for (offset, bytes) in parts {
            let at = usize::try_from(offset).unwrap_or(usize::MAX);
            if at > joined.len() {
                return Err(archive_error(format!("the shipped pieces of {segment} leave a hole at byte {}", joined.len())));
            }
            let skip = joined.len() - at;
            if let Some(rest) = bytes.get(skip..) {
                joined.extend_from_slice(rest);
            }
        }
        wholes.insert(segment, joined);
    }
    std::fs::create_dir_all(directory).map_err(|error| archive_error(format!("cannot create {}: {error}", directory.display())))?;
    for (name, bytes) in &wholes {
        let path = directory.join(name);
        std::fs::write(&path, bytes).map_err(|error| archive_error(format!("cannot write {}: {error}", path.display())))?;
    }
    Ok(wholes.len())
}

/// The newest commit stamp the change archive segment `bytes` mentions, or `None` when they
/// are no segment or mention none.
pub fn segment_latest_stamp(bytes: &[u8]) -> Option<u64> {
    records_in(bytes)?
        .iter()
        .filter(|(kind, _)| matches!(*kind, COMMITTED | BASE | GAP))
        .filter_map(|(_, payload)| payload.get(..8).and_then(|stamp| stamp.try_into().ok()).map(u64::from_le_bytes))
        .max()
}

impl std::fmt::Debug for ChangeArchive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChangeArchive").field("directory", &self.directory).finish_non_exhaustive()
    }
}

fn archive_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

fn segment_name(number: u64) -> String {
    format!("{SEGMENT_PREFIX}{number:016x}{SEGMENT_SUFFIX}")
}

fn segment_numbers(directory: &Path) -> Result<Vec<u64>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(archive_error(format!("cannot read the change archive {}: {error}", directory.display()))),
    };
    let mut numbers: Vec<u64> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let hex = name.strip_prefix(SEGMENT_PREFIX)?.strip_suffix(SEGMENT_SUFFIX)?;
            u64::from_str_radix(hex, 16).ok()
        })
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

fn record(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut checked = Vec::with_capacity(payload.len() + 1);
    checked.push(kind);
    checked.extend_from_slice(payload);
    let mut out = Vec::with_capacity(checked.len() + 16);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&eggdb_format::crc32c(&checked).to_le_bytes());
    out.extend_from_slice(&checked);
    out
}

fn changes_payload(changes: &[ArchivedChange]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(changes.len() as u64).to_le_bytes());
    for (key, value) in changes {
        out.extend_from_slice(&(key.len() as u64).to_le_bytes());
        out.extend_from_slice(key);
        match value {
            Some(value) => {
                out.push(1);
                out.extend_from_slice(&(value.len() as u64).to_le_bytes());
                out.extend_from_slice(value);
            }
            None => out.push(0),
        }
    }
    out
}

struct Cursor<'b> {
    bytes: &'b [u8],
    at: usize,
}

impl Cursor<'_> {
    fn take(&mut self, count: u64) -> Option<&[u8]> {
        let count = usize::try_from(count).ok()?;
        let end = self.at.checked_add(count)?;
        let taken = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(taken)
    }

    fn number(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

fn parse_changes(payload: &[u8]) -> Option<Vec<ArchivedChange>> {
    let mut cursor = Cursor { bytes: payload, at: 0 };
    let count = cursor.number()?;
    let mut changes = Vec::with_capacity(usize::try_from(count.min(1 << 16)).ok()?);
    for _ in 0..count {
        let key_length = cursor.number()?;
        let key = cursor.take(key_length)?.to_vec();
        let value = match cursor.take(1)?[0] {
            1 => {
                let length = cursor.number()?;
                Some(cursor.take(length)?.to_vec())
            }
            0 => None,
            _ => return None,
        };
        changes.push((key, value));
    }
    (cursor.at == payload.len()).then_some(changes)
}

/// Every record of one segment file, in order, stopping at the first that is cut short or
/// fails its checksum (a torn tail: the writer stopped while appending it).
fn records(path: &Path) -> Result<Vec<(u8, Vec<u8>)>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .map_err(|error| archive_error(format!("cannot read {}: {error}", path.display())))?;
    records_in(&bytes).ok_or_else(|| Error::new(ErrorKind::Corrupt, format!("{} is not a change archive segment", path.display())))
}

fn records_in(bytes: &[u8]) -> Option<Vec<(u8, Vec<u8>)>> {
    if bytes.get(..MAGIC.len()) != Some(&MAGIC[..]) {
        return None;
    }
    let mut cursor = Cursor { bytes, at: MAGIC.len() };
    let mut out = Vec::new();
    while cursor.at < bytes.len() {
        let Some(length) = cursor.number().filter(|length| *length <= MOST_RECORD_BYTES) else {
            break;
        };
        let Some(checksum) = cursor.take(4).and_then(|found| found.try_into().ok()).map(u32::from_le_bytes) else {
            break;
        };
        let Some(checked) = cursor.take(length + 1) else {
            break;
        };
        if eggdb_format::crc32c(checked) != checksum {
            break;
        }
        out.push((checked[0], checked[1..].to_vec()));
    }
    Some(out)
}

/// Reads a change archive directory into its events, in commit order. A commit whose changes
/// were written but never confirmed (the process stopped between them) is left out.
pub fn read_change_archive(directory: &Path) -> Result<Vec<ArchivedEvent>> {
    let mut files = Vec::new();
    for number in segment_numbers(directory)? {
        files.push(directory.join(segment_name(number)));
    }
    events_of(&files, directory)
}

/// Reads the change archive in `directory` from the segment numbered `first` on and returns
/// its events with the numbers of every segment the archive holds, so a reader that follows a
/// growing archive rereads only its newest segments (D1027).
pub fn read_change_archive_from(directory: &Path, first: u64) -> Result<(Vec<ArchivedEvent>, Vec<u64>)> {
    let numbers = segment_numbers(directory)?;
    let files: Vec<PathBuf> = numbers.iter().filter(|number| **number >= first).map(|number| directory.join(segment_name(*number))).collect();
    Ok((events_of(&files, directory)?, numbers))
}

/// Reads one file in the change archive's format, such as a differential backup, into its
/// events.
pub fn read_change_file(path: &Path) -> Result<Vec<ArchivedEvent>> {
    events_of(&[path.to_path_buf()], path)
}

fn events_of(files: &[PathBuf], shown: &Path) -> Result<Vec<ArchivedEvent>> {
    let directory = shown;
    let mut events = Vec::new();
    let mut pending: Option<Vec<ArchivedChange>> = None;
    for file in files {
        for (kind, payload) in records(file)? {
            let stamp = || payload.get(..8).and_then(|bytes| bytes.try_into().ok()).map(u64::from_le_bytes).map(CommitStamp::from_bits);
            match kind {
                PENDING => {
                    pending = Some(parse_changes(&payload).ok_or_else(|| {
                        Error::new(ErrorKind::Corrupt, format!("a commit in the change archive {} is damaged", directory.display()))
                    })?);
                }
                COMMITTED => {
                    if let (Some(changes), Some(stamp)) = (pending.take(), stamp()) {
                        events.push(ArchivedEvent::Commit(stamp, changes));
                    }
                }
                ABORTED => pending = None,
                BASE => events.extend(stamp().map(ArchivedEvent::Base)),
                GAP => events.extend(stamp().map(ArchivedEvent::Gap)),
                _ => {}
            }
        }
    }
    Ok(events)
}

fn last_known(events: &[ArchivedEvent]) -> Option<CommitStamp> {
    events.iter().rev().map(|event| match event {
        ArchivedEvent::Base(stamp) | ArchivedEvent::Gap(stamp) | ArchivedEvent::Commit(stamp, _) => *stamp,
    }).next()
}

fn unconfirmed(directory: &Path) -> Result<bool> {
    let Some(last) = segment_numbers(directory)?.last().copied() else {
        return Ok(false);
    };
    let mut open = false;
    for (kind, _) in records(&directory.join(segment_name(last)))? {
        match kind {
            PENDING => open = true,
            COMMITTED | ABORTED => open = false,
            _ => {}
        }
    }
    Ok(open)
}

/// Writes a differential backup in the change archive's format: the stamp it starts from,
/// then its changes in records of at most 64 MiB, each confirmed with the stamp it reaches.
pub(crate) struct DeltaWriter {
    file: File,
    stamp: CommitStamp,
    buffered: Vec<ArchivedChange>,
    buffered_bytes: usize,
    written: u64,
}

const DELTA_RECORD_BYTES: usize = 64 << 20;

impl DeltaWriter {
    pub(crate) fn create(path: &Path, base: CommitStamp, stamp: CommitStamp) -> Result<Self> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .map_err(|error| archive_error(format!("cannot create {}: {error}", path.display())))?;
        file.write_all(MAGIC)
            .and_then(|()| file.write_all(&record(BASE, &base.bits().to_le_bytes())))
            .map_err(|error| archive_error(format!("cannot write {}: {error}", path.display())))?;
        Ok(Self { file, stamp, buffered: Vec::new(), buffered_bytes: 0, written: 0 })
    }

    pub(crate) fn push(&mut self, key: Vec<u8>, value: Option<Vec<u8>>) -> Result<()> {
        self.buffered_bytes += key.len() + value.as_ref().map_or(0, Vec::len) + 17;
        self.buffered.push((key, value));
        if self.buffered_bytes >= DELTA_RECORD_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.buffered.is_empty() {
            return Ok(());
        }
        let changes = std::mem::take(&mut self.buffered);
        self.written += changes.len() as u64;
        self.buffered_bytes = 0;
        self.file
            .write_all(&record(PENDING, &changes_payload(&changes)))
            .and_then(|()| self.file.write_all(&record(COMMITTED, &self.stamp.bits().to_le_bytes())))
            .map_err(|error| archive_error(format!("cannot write a differential backup: {error}")))
    }

    /// Writes what is left, syncs, and returns how many keys the delta changes.
    pub(crate) fn finish(mut self) -> Result<u64> {
        self.flush()?;
        if self.written == 0 {
            self.file
                .write_all(&record(PENDING, &changes_payload(&[])))
                .and_then(|()| self.file.write_all(&record(COMMITTED, &self.stamp.bits().to_le_bytes())))
                .map_err(|error| archive_error(format!("cannot write a differential backup: {error}")))?;
        }
        self.file.sync_all().map_err(|error| archive_error(format!("cannot sync a differential backup: {error}")))?;
        Ok(self.written)
    }
}

impl ChangeArchive {
    /// Opens the archive in `directory` for a database whose last commit is `last_commit`,
    /// settling what a stop left: a commit written but not confirmed is confirmed when the
    /// database holds it and dropped when it does not, and commits the archive missed are
    /// marked as a gap.
    pub(crate) fn open(directory: &Path, last_commit: CommitStamp) -> Result<Self> {
        Self::open_shipped(directory, last_commit, None)
    }

    /// [`ChangeArchive::open`], shipping the archive to `objects` as it grows when given.
    pub(crate) fn open_shipped(directory: &Path, last_commit: CommitStamp, objects: Option<std::sync::Arc<dyn crate::page_store::ObjectStore>>) -> Result<Self> {
        std::fs::create_dir_all(directory)
            .map_err(|error| archive_error(format!("cannot create the change archive {}: {error}", directory.display())))?;
        let shipper = objects.map(|objects| ChangeShipper::start(directory, objects));
        let archive = Self { directory: directory.to_path_buf(), segment: Mutex::new(None), failed: AtomicBool::new(false), shipper };
        let events = read_change_archive(directory)?;
        let known = last_known(&events);
        if unconfirmed(directory)? {
            if known.is_some_and(|known| last_commit.bits() > known.bits()) {
                archive.append(COMMITTED, &last_commit.bits().to_le_bytes())?;
            } else {
                archive.append(ABORTED, &[])?;
            }
            return Ok(archive);
        }
        match known {
            None => archive.append(BASE, &last_commit.bits().to_le_bytes())?,
            Some(known) if last_commit.bits() > known.bits() => archive.append(GAP, &last_commit.bits().to_le_bytes())?,
            Some(_) => {}
        }
        Ok(archive)
    }

    fn append(&self, kind: u8, payload: &[u8]) -> Result<()> {
        let bytes = record(kind, payload);
        let mut guard = self.segment.lock().map_err(|_| archive_error("the change archive failed"))?;
        let rotate = guard.as_ref().is_none_or(|segment| segment.bytes + bytes.len() as u64 > SEGMENT_BYTES && segment.bytes > MAGIC.len() as u64);
        if rotate {
            let next = match guard.as_ref() {
                Some(segment) => segment.number + 1,
                None => segment_numbers(&self.directory)?.last().map_or(0, |last| last + 1),
            };
            let path = self.directory.join(segment_name(next));
            let mut file = OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&path)
                .map_err(|error| archive_error(format!("cannot create {}: {error}", path.display())))?;
            file.write_all(MAGIC).and_then(|()| file.sync_all()).map_err(|error| archive_error(format!("cannot write {}: {error}", path.display())))?;
            *guard = Some(Segment { file, bytes: MAGIC.len() as u64, number: next });
        }
        let Some(segment) = guard.as_mut() else {
            return Err(archive_error("the change archive has no segment"));
        };
        let written = segment.file.write_all(&bytes).and_then(|()| segment.file.sync_data());
        if let Err(error) = written {
            self.failed.store(true, Ordering::Release);
            return Err(archive_error(format!("cannot append to the change archive {}: {error}", self.directory.display())));
        }
        segment.bytes += bytes.len() as u64;
        Ok(())
    }

    /// Writes a commit's changes before the commit. After a failed append the archive refuses
    /// every commit until the database is opened again, so it never misses one silently.
    pub(crate) fn pending(&self, changes: &[ArchivedChange]) -> Result<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err(archive_error("the change archive failed earlier; open the database again"));
        }
        self.append(PENDING, &changes_payload(changes))
    }

    /// Confirms the commit whose changes [`ChangeArchive::pending`] wrote.
    pub(crate) fn committed(&self, stamp: CommitStamp) -> Result<()> {
        self.append(COMMITTED, &stamp.bits().to_le_bytes())
    }

    /// Drops the changes [`ChangeArchive::pending`] wrote, for a commit that failed.
    pub(crate) fn aborted(&self) -> Result<()> {
        self.append(ABORTED, &[])
    }
}

/// What a crash can leave at the end of the newest archive segment.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CrashDamage {
    Nothing,
    ConfirmationLost,
    UnconfirmedCommit,
    TornRecord,
}

#[cfg(test)]
pub(crate) fn damage_newest_segment(directory: &Path, damage: CrashDamage) {
    let number = *segment_numbers(directory).unwrap().last().unwrap();
    let path = directory.join(segment_name(number));
    let mut bytes = std::fs::read(&path).unwrap();
    let unconfirmed = record(PENDING, &changes_payload(&[(b"never committed".to_vec(), Some(b"x".to_vec()))]));
    match damage {
        CrashDamage::Nothing => {}
        CrashDamage::ConfirmationLost => {
            let found = records_in(&bytes).unwrap();
            if found.last().is_some_and(|(kind, _)| *kind == COMMITTED) && found.len() > 1 {
                bytes.truncate(bytes.len() - record(COMMITTED, &[0; 8]).len());
            }
        }
        CrashDamage::UnconfirmedCommit => bytes.extend_from_slice(&unconfirmed),
        CrashDamage::TornRecord => bytes.extend_from_slice(&unconfirmed[..unconfirmed.len() / 2]),
    }
    std::fs::write(&path, bytes).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_pieces_and_whole_segments_assemble_into_the_archive() {
        let directory = std::env::temp_dir().join(format!("eggdb-shipped-changes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let objects = std::sync::Arc::new(crate::page_store::MemoryObjects::default());
        let archive = ChangeArchive::open_shipped(&directory.join("local"), CommitStamp::from_bits(10), Some(objects.clone())).unwrap();
        archive.pending(&[(b"a".to_vec(), Some(b"1".to_vec()))]).unwrap();
        archive.committed(CommitStamp::from_bits(11)).unwrap();
        archive.shipper.as_ref().unwrap().state.ship().unwrap();
        archive.pending(&[(b"b".to_vec(), None)]).unwrap();
        archive.committed(CommitStamp::from_bits(12)).unwrap();
        drop(archive);
        let shipped: Vec<(String, Vec<u8>)> = objects.names().into_iter().filter_map(|name| Some((name.clone(), objects.get(&name).ok()??))).collect();
        assert_eq!(shipped.len(), 2);
        assert!(shipped.iter().all(|(name, _)| name.starts_with(SHIPPED_CHANGES_PREFIX)));
        assert_eq!(assemble_shipped_changes(shipped.clone(), &directory.join("restored")).unwrap(), 1);
        assert_eq!(read_change_archive(&directory.join("restored")).unwrap(), read_change_archive(&directory.join("local")).unwrap());
        let mut holed = shipped;
        holed.retain(|(name, _)| !name.ends_with(".0000000000000000"));
        assert!(assemble_shipped_changes(holed, &directory.join("holed")).is_err());
        let record = std::fs::read_to_string(directory.join("local").join(SHIPPED_RECORD)).unwrap();
        assert_eq!(parse_shipped_record(&record).len(), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn commits_read_back_and_an_unconfirmed_one_is_settled_on_open() {
        let directory = std::env::temp_dir().join(format!("eggdb-change-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let archive = ChangeArchive::open(&directory, CommitStamp::from_bits(10)).unwrap();
        archive.pending(&[(b"a".to_vec(), Some(b"1".to_vec())), (b"b".to_vec(), None)]).unwrap();
        archive.committed(CommitStamp::from_bits(11)).unwrap();
        archive.pending(&[(b"c".to_vec(), Some(b"3".to_vec()))]).unwrap();
        drop(archive);
        let reopened = ChangeArchive::open(&directory, CommitStamp::from_bits(12)).unwrap();
        drop(reopened);
        let events = read_change_archive(&directory).unwrap();
        assert_eq!(
            events,
            vec![
                ArchivedEvent::Base(CommitStamp::from_bits(10)),
                ArchivedEvent::Commit(CommitStamp::from_bits(11), vec![(b"a".to_vec(), Some(b"1".to_vec())), (b"b".to_vec(), None)]),
                ArchivedEvent::Commit(CommitStamp::from_bits(12), vec![(b"c".to_vec(), Some(b"3".to_vec()))]),
            ]
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}
