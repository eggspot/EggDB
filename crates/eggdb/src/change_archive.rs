use crate::{CommitStamp, Error, ErrorKind, Result};
use eggdb_platform::time::{SystemTime, UNIX_EPOCH};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
    confirmed: std::sync::Arc<AtomicU64>,
    shipper: Option<ChangeShipper>,
}

/// Where shipped objects of the change archive are named: this prefix, the archive's own id and
/// the segment's file name, with `.<offset>` in 16 hexadecimal digits for a piece of a segment
/// still growing.
pub const SHIPPED_CHANGES_PREFIX: &str = "changes/";
const SHIPPED_RECORD: &str = "shipped.txt";
const IDENTITY_FILE: &str = "archive.txt";
const SHIP_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
const REPORT_EVERY_MICROS: u64 = 60_000_000;

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX))
}

/// What makes one database's archive its own among those shipped to the same place: a name no
/// other archive has, and the archive and commit it continues from when the database was
/// restored from one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchiveIdentity {
    id: String,
    parent: Option<(String, u64)>,
    begun: u64,
}

/// When the archive named `id` was made, in microseconds since the Unix epoch.
fn created_in(id: &str) -> Option<u64> {
    id.split_once('-').and_then(|(created, _)| u64::from_str_radix(created, 16).ok())
}

impl ArchiveIdentity {
    /// An identity made now, or just after `after_micros` when this machine's clock is behind it,
    /// so an archive always sorts after those it knows of.
    fn new(parent: Option<(String, u64)>, begun: u64, after_micros: u64) -> Self {
        let created = now_micros().max(after_micros.saturating_add(1));
        let random = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), created);
        Self { id: format!("{created:016x}-{random:016x}"), parent, begun }
    }

    fn created_micros(&self) -> u64 {
        created_in(&self.id).unwrap_or(0)
    }

    fn text(&self) -> String {
        let (parent, reached) = self.parent.as_ref().map_or(("-", 0), |(parent, reached)| (parent.as_str(), *reached));
        format!("{} {parent} {reached:x} {:x}\n", self.id, self.begun)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.trim_end().split(' ');
        let id = fields.next().filter(|id| !id.is_empty())?.to_owned();
        let parent = fields.next()?;
        let reached = u64::from_str_radix(fields.next()?, 16).ok()?;
        let begun = u64::from_str_radix(fields.next()?, 16).ok()?;
        let parent = (parent != "-").then(|| (parent.to_owned(), reached));
        fields.next().is_none().then_some(Self { id, parent, begun })
    }

    fn read(directory: &Path) -> Result<Option<Self>> {
        let path = directory.join(IDENTITY_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text)
                .map(Some)
                .ok_or_else(|| Error::new(ErrorKind::Corrupt, format!("{} does not name a change archive", path.display()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(archive_error(format!("cannot read {}: {error}", path.display()))),
        }
    }

    fn write(&self, directory: &Path) -> Result<()> {
        let path = directory.join(IDENTITY_FILE);
        File::create(&path)
            .and_then(|mut file| file.write_all(self.text().as_bytes()).and_then(|()| file.sync_all()))
            .map_err(|error| archive_error(format!("cannot write {}: {error}", path.display())))
    }

    /// The identity of the archive in `directory`, for a database whose last commit is
    /// `last_commit`. One a restore left keeps its parent only while no commit was made since
    /// the restore, because the archive would not hold it.
    fn of(directory: &Path, last_commit: CommitStamp) -> Result<Self> {
        let known = Self::read(directory)?;
        if let Some(known) = &known
            && (known.parent.is_none() || known.begun == last_commit.bits() || !segment_numbers(directory)?.is_empty())
        {
            return Ok(known.clone());
        }
        let identity = Self::new(None, last_commit.bits(), known.as_ref().map_or(0, Self::created_micros));
        std::fs::write(directory.join(SHIPPED_RECORD), "")
            .map_err(|error| archive_error(format!("cannot write {}: {error}", directory.display())))?;
        identity.write(directory)?;
        Ok(identity)
    }
}

/// Prepares the empty archive directory of a database just restored from shipped archives, so
/// that what it ships continues `history` after the commit `reached` instead of being taken for
/// a history of its own. `last_commit` is the restored database's own newest stamp.
///
/// # Errors
///
/// A directory that already holds an archive, or one that cannot be written.
pub fn continue_shipped_archive(directory: &Path, history: &ShippedHistory, reached: CommitStamp, last_commit: CommitStamp) -> Result<()> {
    std::fs::create_dir_all(directory).map_err(|error| archive_error(format!("cannot create {}: {error}", directory.display())))?;
    if ArchiveIdentity::read(directory)?.is_some() || !segment_numbers(directory)?.is_empty() {
        return Err(archive_error(format!("{} already holds a change archive", directory.display())));
    }
    let parent = (history.archive_of(reached).to_owned(), reached.bits());
    ArchiveIdentity::new(Some(parent), last_commit.bits(), history.latest_micros).write(directory)
}

/// How far a database's change archive has been shipped, from
/// [`Database::change_shipping`](crate::Database::change_shipping).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeShipping {
    /// The archive's own name among those shipped to the same place.
    pub archive: String,
    /// The newest commit object storage is known to hold; `None` before the first shipment.
    pub shipped: Option<CommitStamp>,
    /// When object storage last held every commit, in microseconds since the Unix epoch, or
    /// when the database was opened if it has not since.
    pub complete_at_micros: u64,
    /// Why the last shipment failed; `None` once one succeeds.
    pub last_error: Option<String>,
    /// How many shipments failed since the database was opened.
    pub failures: u64,
}

/// Called with the shipping's state when it fails, at most once a minute while it goes on
/// failing, and when it recovers.
pub(crate) type ShippingReport = std::sync::Arc<dyn Fn(&ChangeShipping) + Send + Sync>;

/// Where the change archive ships to, and who hears of failures.
#[derive(Clone)]
pub(crate) struct ShippingTarget {
    pub(crate) objects: std::sync::Arc<dyn crate::page_store::ObjectStore>,
    pub(crate) report: Option<ShippingReport>,
}

struct ShippingProgress {
    state: ChangeShipping,
    reported_at_micros: Option<u64>,
}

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
    format!("{}.{offset:016x}", segment_name(number))
}

struct ShippingState {
    directory: PathBuf,
    target: ShippingTarget,
    identity: ArchiveIdentity,
    identity_shipped: AtomicBool,
    confirmed: std::sync::Arc<AtomicU64>,
    shipped: Mutex<std::collections::BTreeMap<u64, ShippedSegment>>,
    progress: Mutex<ShippingProgress>,
}

impl ShippingState {
    fn object_name(&self, file: &str) -> String {
        format!("{SHIPPED_CHANGES_PREFIX}{}/{file}", self.identity.id)
    }

    /// Ships once and keeps the outcome, reporting a failure or a recovery; `last` reports even
    /// a failure already reported within the minute, because no later try follows.
    fn attempt(&self, last: bool) {
        let reached = self.confirmed.load(Ordering::Acquire);
        let outcome = self.ship();
        let now = now_micros();
        let Ok(mut progress) = self.progress.lock() else {
            return;
        };
        let due = match outcome {
            Ok(()) => {
                progress.state.shipped = (reached != 0).then(|| CommitStamp::from_bits(reached));
                progress.state.complete_at_micros = now;
                let recovered = progress.state.last_error.take().is_some();
                progress.reported_at_micros = None;
                recovered
            }
            Err(message) => {
                progress.state.last_error = Some(message);
                progress.state.failures += 1;
                let due = last || progress.reported_at_micros.is_none_or(|reported| now.saturating_sub(reported) >= REPORT_EVERY_MICROS);
                if due {
                    progress.reported_at_micros = Some(now);
                }
                due
            }
        };
        let state = progress.state.clone();
        drop(progress);
        if let (true, Some(report)) = (due, &self.target.report) {
            report(&state);
        }
    }

    fn ship(&self) -> std::result::Result<(), String> {
        let objects = &self.target.objects;
        if !self.identity_shipped.load(Ordering::Acquire) {
            objects.put(&self.object_name(IDENTITY_FILE), self.identity.text().as_bytes())?;
            self.identity_shipped.store(true, Ordering::Release);
        }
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
                objects.put(&self.object_name(&segment_name(number)), &bytes)?;
                for offset in std::mem::take(&mut entry.pieces) {
                    objects.delete(&self.object_name(&piece_name(number, offset)))?;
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
            objects.put(&self.object_name(&piece_name(number, entry.bytes)), new)?;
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
    fn start(directory: &Path, target: ShippingTarget, identity: ArchiveIdentity, confirmed: std::sync::Arc<AtomicU64>) -> Self {
        let shipped = std::fs::read_to_string(directory.join(SHIPPED_RECORD)).map(|text| parse_shipped_record(&text)).unwrap_or_default();
        let progress = ShippingProgress {
            state: ChangeShipping { archive: identity.id.clone(), shipped: None, complete_at_micros: now_micros(), last_error: None, failures: 0 },
            reported_at_micros: None,
        };
        let state = std::sync::Arc::new(ShippingState {
            directory: directory.to_path_buf(),
            target,
            identity,
            identity_shipped: AtomicBool::new(false),
            confirmed,
            shipped: Mutex::new(shipped),
            progress: Mutex::new(progress),
        });
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread = {
            let state = std::sync::Arc::clone(&state);
            let stop = std::sync::Arc::clone(&stop);
            std::thread::Builder::new()
                .name("eggdb-change-shipping".to_owned())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        std::thread::park_timeout(SHIP_EVERY);
                        if !stop.load(Ordering::Acquire) {
                            state.attempt(false);
                        }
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
        self.state.attempt(true);
    }
}

#[derive(Default)]
struct ShippedObjects {
    identity: Option<ArchiveIdentity>,
    wholes: std::collections::BTreeMap<String, Vec<u8>>,
    pieces: std::collections::BTreeMap<String, Vec<(u64, Vec<u8>)>>,
}

impl ShippedObjects {
    fn add(&mut self, name: &str, bytes: Vec<u8>) -> Result<()> {
        if name == IDENTITY_FILE {
            let identity = ArchiveIdentity::parse(&String::from_utf8_lossy(&bytes))
                .ok_or_else(|| Error::new(ErrorKind::Corrupt, format!("a shipped {IDENTITY_FILE} does not name a change archive")))?;
            self.identity = Some(identity);
            return Ok(());
        }
        if !name.starts_with(SEGMENT_PREFIX) {
            return Ok(());
        }
        if name.ends_with(SEGMENT_SUFFIX) {
            self.wholes.insert(name.to_owned(), bytes);
            return Ok(());
        }
        if let Some((segment, offset)) = name.rsplit_once('.')
            && let Ok(offset) = u64::from_str_radix(offset, 16)
            && segment.ends_with(SEGMENT_SUFFIX)
        {
            self.pieces.entry(segment.to_owned()).or_default().push((offset, bytes));
        }
        Ok(())
    }

    /// Every segment in order: one shipped whole as itself, one still growing as its pieces
    /// joined in offset order, a piece overlapping what is already joined adding only what
    /// follows.
    fn segments(self) -> Result<std::collections::BTreeMap<String, Vec<u8>>> {
        let mut segments = self.wholes;
        for (segment, mut parts) in self.pieces {
            if segments.contains_key(&segment) {
                continue;
            }
            parts.sort_by_key(|(offset, _)| *offset);
            let mut joined: Vec<u8> = Vec::new();
            for (offset, bytes) in parts {
                let at = usize::try_from(offset).unwrap_or(usize::MAX);
                if at > joined.len() {
                    return Err(archive_error(format!("the shipped pieces of {segment} leave a hole at byte {}", joined.len())));
                }
                if let Some(rest) = bytes.get(joined.len() - at..) {
                    joined.extend_from_slice(rest);
                }
            }
            segments.insert(segment, joined);
        }
        Ok(segments)
    }
}

struct ShippedArchive {
    identity: Option<ArchiveIdentity>,
    created_micros: u64,
    events: Vec<ArchivedEvent>,
}

fn stamp_of(event: &ArchivedEvent) -> CommitStamp {
    match event {
        ArchivedEvent::Base(stamp) | ArchivedEvent::Gap(stamp) | ArchivedEvent::Commit(stamp, _) => *stamp,
    }
}

impl ShippedArchive {
    fn new(id: &str, identity: Option<ArchiveIdentity>, events: Vec<ArchivedEvent>) -> Self {
        let created_micros = created_in(id).or_else(|| events.first().map(|event| stamp_of(event).unix_micros())).unwrap_or(0);
        Self { identity, created_micros, events }
    }

    fn parent(&self) -> Option<(&str, u64)> {
        self.identity.as_ref()?.parent.as_ref().map(|(parent, reached)| (parent.as_str(), *reached))
    }

    fn begun(&self) -> u64 {
        self.events
            .first()
            .map(|event| stamp_of(event).bits())
            .or_else(|| self.identity.as_ref().map(|identity| identity.begun))
            .unwrap_or(u64::MAX)
    }
}

/// Every change archive shipped to one place, from [`read_shipped_archives`]: the first
/// machine's, and one for each database restored from them that went on shipping there.
pub struct ShippedArchives(std::collections::BTreeMap<String, ShippedArchive>);

/// The archive the shipped object `name` belongs to; empty for one shipped before archives had
/// names of their own.
pub fn shipped_archive_of(name: &str) -> &str {
    name.rsplit_once('/')
        .and_then(|(path, _)| path.rsplit('/').next())
        .filter(|folder| *folder != SHIPPED_CHANGES_PREFIX.trim_end_matches('/'))
        .unwrap_or("")
}

/// Reads the objects shipped by [`Options::ship_changes_to`](crate::Options::ship_changes_to),
/// given as name and bytes.
///
/// # Errors
///
/// A segment whose pieces leave a hole, or a damaged object.
pub fn read_shipped_archives(objects: Vec<(String, Vec<u8>)>) -> Result<ShippedArchives> {
    let mut grouped: std::collections::BTreeMap<String, ShippedObjects> = std::collections::BTreeMap::new();
    for (name, bytes) in objects {
        let file = name.rsplit_once('/').map_or(name.as_str(), |(_, file)| file);
        grouped.entry(shipped_archive_of(&name).to_owned()).or_default().add(file, bytes)?;
    }
    let mut archives = std::collections::BTreeMap::new();
    for (id, mut objects) in grouped {
        let identity = objects.identity.take();
        let mut reader = EventReader::default();
        for (segment, bytes) in objects.segments()? {
            let records = records_in(&bytes).ok_or_else(|| Error::new(ErrorKind::Corrupt, format!("{segment} is not a change archive segment")))?;
            reader.read(records, &segment)?;
        }
        let archive = ShippedArchive::new(&id, identity, reader.events);
        archives.insert(id, archive);
    }
    Ok(ShippedArchives(archives))
}

impl ShippedArchives {
    /// The history of the archive made last, by `at_micros` (microseconds since the Unix epoch)
    /// when given: its own commits after those of the archives it continues, each up to the
    /// commit the next one was restored to. `None` when there was no archive yet.
    pub fn history(&self, at_micros: Option<u64>) -> Option<ShippedHistory> {
        let (leaf, _) = self
            .0
            .iter()
            .filter(|(_, archive)| !archive.events.is_empty() && at_micros.is_none_or(|at| archive.created_micros <= at))
            .max_by_key(|(id, archive)| (archive.created_micros, *id))?;
        let mut line: Vec<(&str, &ShippedArchive, u64)> = Vec::new();
        let mut next = Some((leaf.as_str(), u64::MAX));
        while let Some((id, limit)) = next.take() {
            let Some((id, archive)) = self.0.get_key_value(id).filter(|(_, archive)| !archive.events.is_empty() && line.iter().all(|(known, _, _)| *known != id)) else {
                break;
            };
            line.push((id.as_str(), archive, limit));
            next = archive.parent();
        }
        let mut history = ShippedHistory {
            begun: line.last().and_then(|(_, archive, _)| archive.events.first()).map_or(CommitStamp::NONE, stamp_of),
            latest_micros: self.0.values().map(|archive| archive.created_micros).max().unwrap_or(0),
            newest_archive: leaf.clone(),
            events: Vec::new(),
            holders: std::collections::BTreeMap::new(),
            elsewhere: self.0.values().flat_map(|archive| archive.events.iter().map(|event| stamp_of(event).bits())).collect(),
        };
        for (id, archive, limit) in line.into_iter().rev() {
            let own = || archive.events.iter().filter(move |event| stamp_of(event).bits() <= limit);
            history.holders.extend(own().map(|event| (stamp_of(event).bits(), id.to_owned())));
            history.events.extend(own().cloned());
            if limit != u64::MAX && !own().any(|event| stamp_of(event).bits() == limit) {
                history.holders.insert(limit, id.to_owned());
                history.events.push(ArchivedEvent::Gap(CommitStamp::from_bits(limit)));
            }
        }
        Some(history)
    }

    /// The archives no restore needs any more from the copies whose last commits are `kept`, for
    /// any time from `since_micros` (microseconds since the Unix epoch) on: a later archive is
    /// followed from then on, and what the ones restored from it took is in every copy. One that
    /// holds a kept copy's last commit stays, because that is how the copy is told to be on the
    /// followed line.
    pub fn unneeded(&self, kept: &[CommitStamp], since_micros: u64) -> Vec<&str> {
        let Some(oldest) = kept.iter().map(|stamp| stamp.bits()).min() else {
            return Vec::new();
        };
        let followed = self
            .0
            .iter()
            .filter(|(_, archive)| !archive.events.is_empty() && archive.created_micros <= since_micros)
            .map(|(id, archive)| (archive.created_micros, id))
            .max();
        self.0
            .iter()
            .filter(|(id, archive)| followed.is_some_and(|followed| (archive.created_micros, *id) < followed))
            .filter(|(_, archive)| {
                archive.events.iter().map(|event| stamp_of(event).bits()).all(|stamp| stamp <= oldest && kept.iter().all(|kept| kept.bits() != stamp))
            })
            .filter(|(id, _)| {
                self.0
                    .values()
                    .filter_map(|child| child.parent().filter(|(parent, _)| parent == id).map(|(_, reached)| reached.max(child.begun())))
                    .all(|needed_to| needed_to <= oldest)
            })
            .map(|(id, _)| id.as_str())
            .collect()
    }
}

/// One line of commits through the archives shipped to one place, from
/// [`ShippedArchives::history`].
pub struct ShippedHistory {
    begun: CommitStamp,
    latest_micros: u64,
    newest_archive: String,
    events: Vec<ArchivedEvent>,
    holders: std::collections::BTreeMap<u64, String>,
    elsewhere: std::collections::BTreeSet<u64>,
}

impl ShippedHistory {
    /// The stamp its first archive starts from.
    pub fn begun(&self) -> CommitStamp {
        self.begun
    }

    /// Its events in order, for [`replay_events`](crate::replay_events).
    pub fn events(&self) -> &[ArchivedEvent] {
        &self.events
    }

    /// The newest stamp any archive shipped to the same place holds, on this line or not.
    pub fn newest_stamp(&self) -> CommitStamp {
        CommitStamp::from_bits(self.elsewhere.last().copied().unwrap_or(0))
    }

    /// Whether a copy whose last commit is `stamp` belongs to this line: one of its commits, or
    /// a later one no archive holds, which a machine made and copied but did not ship.
    pub fn holds(&self, stamp: CommitStamp) -> bool {
        self.holders.contains_key(&stamp.bits())
            || (!self.elsewhere.contains(&stamp.bits())
                && self.events.last().is_none_or(|last| stamp.bits() > stamp_of(last).bits()))
    }

    /// The archive that holds the commit `stamp`, or the line's newest when none does.
    pub fn archive_of(&self, stamp: CommitStamp) -> &str {
        self.holders.get(&stamp.bits()).unwrap_or(&self.newest_archive)
    }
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
    let mut reader = EventReader::default();
    for file in files {
        reader.read(records(file)?, &shown.display().to_string())?;
    }
    Ok(reader.events)
}

/// Turns the records of an archive's segments, given in order, into its events. A commit may
/// be confirmed in the segment after the one that holds its changes.
#[derive(Default)]
struct EventReader {
    events: Vec<ArchivedEvent>,
    pending: Option<Vec<ArchivedChange>>,
}

impl EventReader {
    fn read(&mut self, records: Vec<(u8, Vec<u8>)>, shown: &str) -> Result<()> {
        for (kind, payload) in records {
            let stamp = || payload.get(..8).and_then(|bytes| bytes.try_into().ok()).map(u64::from_le_bytes).map(CommitStamp::from_bits);
            match kind {
                PENDING => {
                    let changes = parse_changes(&payload)
                        .ok_or_else(|| Error::new(ErrorKind::Corrupt, format!("a commit in the change archive {shown} is damaged")))?;
                    self.pending = Some(changes);
                }
                COMMITTED => {
                    if let (Some(changes), Some(stamp)) = (self.pending.take(), stamp()) {
                        self.events.push(ArchivedEvent::Commit(stamp, changes));
                    }
                }
                ABORTED => self.pending = None,
                BASE => self.events.extend(stamp().map(ArchivedEvent::Base)),
                GAP => self.events.extend(stamp().map(ArchivedEvent::Gap)),
                _ => {}
            }
        }
        Ok(())
    }
}

fn last_known(events: &[ArchivedEvent]) -> Option<CommitStamp> {
    events.last().map(stamp_of)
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

    /// [`ChangeArchive::open`], shipping the archive to `target` as it grows when given.
    pub(crate) fn open_shipped(directory: &Path, last_commit: CommitStamp, target: Option<ShippingTarget>) -> Result<Self> {
        std::fs::create_dir_all(directory)
            .map_err(|error| archive_error(format!("cannot create the change archive {}: {error}", directory.display())))?;
        let identity = target.as_ref().map(|_| ArchiveIdentity::of(directory, last_commit)).transpose()?;
        let mut archive = Self {
            directory: directory.to_path_buf(),
            segment: Mutex::new(None),
            failed: AtomicBool::new(false),
            confirmed: std::sync::Arc::new(AtomicU64::new(0)),
            shipper: None,
        };
        archive.settle(last_commit)?;
        archive.confirmed.store(last_commit.bits(), Ordering::Release);
        archive.shipper = target
            .zip(identity)
            .map(|(target, identity)| ChangeShipper::start(directory, target, identity, std::sync::Arc::clone(&archive.confirmed)));
        Ok(archive)
    }

    fn settle(&self, last_commit: CommitStamp) -> Result<()> {
        let known = last_known(&read_change_archive(&self.directory)?);
        if unconfirmed(&self.directory)? {
            return if known.is_some_and(|known| last_commit.bits() > known.bits()) {
                self.append(COMMITTED, &last_commit.bits().to_le_bytes())
            } else {
                self.append(ABORTED, &[])
            };
        }
        match known {
            None => self.append(BASE, &last_commit.bits().to_le_bytes()),
            Some(known) if last_commit.bits() > known.bits() => self.append(GAP, &last_commit.bits().to_le_bytes()),
            Some(_) => Ok(()),
        }
    }

    /// How far the archive has been shipped, when it is.
    pub(crate) fn shipping(&self) -> Option<ChangeShipping> {
        let progress = self.shipper.as_ref()?.state.progress.lock().ok()?;
        Some(progress.state.clone())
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
        self.append(COMMITTED, &stamp.bits().to_le_bytes())?;
        self.confirmed.store(stamp.bits(), Ordering::Release);
        Ok(())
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
    use crate::page_store::ObjectStore;

    fn shipping_to(objects: &std::sync::Arc<crate::page_store::MemoryObjects>) -> Option<ShippingTarget> {
        Some(ShippingTarget { objects: objects.clone(), report: None })
    }

    fn shipped(objects: &crate::page_store::MemoryObjects) -> Vec<(String, Vec<u8>)> {
        objects.names().into_iter().filter_map(|name| Some((name.clone(), objects.get(&name).ok()??))).collect()
    }

    fn commit(archive: &ChangeArchive, stamp: u64) {
        archive.pending(&[(stamp.to_be_bytes().to_vec(), Some(b"v".to_vec()))]).unwrap();
        archive.committed(CommitStamp::from_bits(stamp)).unwrap();
    }

    fn stamps(history: &ShippedHistory) -> Vec<u64> {
        history.events().iter().filter(|event| matches!(event, ArchivedEvent::Commit(..))).map(|event| stamp_of(event).bits()).collect()
    }

    #[test]
    fn shipped_pieces_and_whole_segments_read_back_as_the_archive() {
        let directory = std::env::temp_dir().join(format!("eggdb-shipped-changes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let objects = std::sync::Arc::new(crate::page_store::MemoryObjects::default());
        let archive = ChangeArchive::open_shipped(&directory, CommitStamp::from_bits(10), shipping_to(&objects)).unwrap();
        commit(&archive, 11);
        archive.shipper.as_ref().unwrap().state.attempt(false);
        assert_eq!(archive.shipping().unwrap().shipped, Some(CommitStamp::from_bits(11)));
        commit(&archive, 12);
        drop(archive);
        let found = shipped(&objects);
        assert!(found.len() >= 3);
        assert!(found.iter().all(|(name, _)| name.starts_with(SHIPPED_CHANGES_PREFIX)));
        let history = read_shipped_archives(found.clone()).unwrap().history(None).unwrap();
        assert_eq!(history.events(), read_change_archive(&directory).unwrap());
        let mut holed = found;
        holed.retain(|(name, _)| !name.ends_with(".0000000000000000"));
        assert!(read_shipped_archives(holed).is_err());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_restored_machine_ships_beside_the_first_one_and_neither_loses_a_commit() {
        let directory = std::env::temp_dir().join(format!("eggdb-shipped-machines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let objects = std::sync::Arc::new(crate::page_store::MemoryObjects::default());
        let first = ChangeArchive::open_shipped(&directory.join("first"), CommitStamp::from_bits(10), shipping_to(&objects)).unwrap();
        for stamp in [11, 12, 13] {
            commit(&first, stamp);
        }
        drop(first);
        let history = read_shipped_archives(shipped(&objects)).unwrap().history(None).unwrap();
        let second_directory = directory.join("second");
        continue_shipped_archive(&second_directory, &history, CommitStamp::from_bits(12), CommitStamp::from_bits(20)).unwrap();
        let second = ChangeArchive::open_shipped(&second_directory, CommitStamp::from_bits(20), shipping_to(&objects)).unwrap();
        commit(&second, 21);
        drop(second);
        let history = read_shipped_archives(shipped(&objects)).unwrap().history(None).unwrap();
        assert_eq!(stamps(&history), [11, 12, 21]);
        let holds = |stamp| history.holds(CommitStamp::from_bits(stamp));
        assert!(holds(10) && holds(12) && holds(20) && holds(21) && holds(22));
        assert!(!holds(13), "a commit the restore left out belongs to the first machine only");
        assert_eq!(history.newest_stamp(), CommitStamp::from_bits(21));
        assert!(continue_shipped_archive(&second_directory, &history, CommitStamp::from_bits(12), CommitStamp::from_bits(20)).is_err());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn commits_the_first_archive_never_shipped_show_as_a_gap() {
        let directory = std::env::temp_dir().join(format!("eggdb-shipped-gap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let objects = std::sync::Arc::new(crate::page_store::MemoryObjects::default());
        let first = ChangeArchive::open_shipped(&directory.join("first"), CommitStamp::from_bits(10), shipping_to(&objects)).unwrap();
        commit(&first, 11);
        drop(first);
        let history = read_shipped_archives(shipped(&objects)).unwrap().history(None).unwrap();
        continue_shipped_archive(&directory.join("second"), &history, CommitStamp::from_bits(15), CommitStamp::from_bits(15)).unwrap();
        drop(ChangeArchive::open_shipped(&directory.join("second"), CommitStamp::from_bits(15), shipping_to(&objects)).unwrap());
        let history = read_shipped_archives(shipped(&objects)).unwrap().history(None).unwrap();
        assert!(history.events().contains(&ArchivedEvent::Gap(CommitStamp::from_bits(15))));
        continue_shipped_archive(&directory.join("third"), &history, CommitStamp::from_bits(11), CommitStamp::from_bits(30)).unwrap();
        drop(ChangeArchive::open_shipped(&directory.join("third"), CommitStamp::from_bits(31), shipping_to(&objects)).unwrap());
        let history = read_shipped_archives(shipped(&objects)).unwrap().history(None).unwrap();
        assert!(!history.holds(CommitStamp::from_bits(11)), "commits made before archiving resumed cut the line");
        let _ = std::fs::remove_dir_all(&directory);
    }

    struct Unreachable;

    impl crate::page_store::ObjectStore for Unreachable {
        fn get(&self, _: &str) -> std::result::Result<Option<Vec<u8>>, String> {
            Err("no route".to_owned())
        }

        fn put(&self, _: &str, _: &[u8]) -> std::result::Result<(), String> {
            Err("no route".to_owned())
        }

        fn delete(&self, _: &str) -> std::result::Result<(), String> {
            Err("no route".to_owned())
        }
    }

    #[test]
    fn failed_shipments_are_counted_and_reported_once_a_minute_and_at_the_end() {
        let directory = std::env::temp_dir().join(format!("eggdb-shipping-fails-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let reported = std::sync::Arc::new(Mutex::new(Vec::new()));
        let heard = std::sync::Arc::clone(&reported);
        let report: ShippingReport = std::sync::Arc::new(move |state: &ChangeShipping| heard.lock().unwrap().push(state.last_error.clone()));
        let target = ShippingTarget { objects: std::sync::Arc::new(Unreachable), report: Some(report) };
        let archive = ChangeArchive::open_shipped(&directory, CommitStamp::from_bits(10), Some(target)).unwrap();
        for _ in 0..3 {
            archive.shipper.as_ref().unwrap().state.attempt(false);
        }
        let state = archive.shipping().unwrap();
        assert!(state.failures >= 3 && state.shipped.is_none());
        assert_eq!(state.last_error.as_deref(), Some("no route"));
        drop(archive);
        assert_eq!(*reported.lock().unwrap(), vec![Some("no route".to_owned()); 2]);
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
