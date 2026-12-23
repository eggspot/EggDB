use super::{Access, Session};
use crate::cli::args::Format;
use crate::cli::failure::{Exit, Failure};
use crate::cli::render::{self, JsonObject};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use eggdb_platform::time::{SystemTime, UNIX_EPOCH};

pub(super) const MANIFEST: &str = "manifest.jsonl";
const STAGING_SUFFIX: &str = ".restoring";
const UPLOAD_SUFFIX: &str = ".uploading";
pub(super) const BUCKET_SCHEME: &str = "s3://";
const MS_PER_DAY: i64 = 86_400_000;

fn bucket(url: &str) -> Result<eggdb_s3::client::Location, String> {
    let largest = usize::try_from(16u64 << 30).unwrap_or(usize::MAX);
    eggdb_s3::client::Location::parse(url, &|name| std::env::var(name).ok(), largest)
}

/// A page store's objects under an `s3://bucket/prefix` (D1099).
pub(super) struct BucketObjects(eggdb_s3::client::Location);

impl eggdb::page_store::ObjectStore for BucketObjects {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        self.0.bucket.get(&self.0.key(name))
    }

    fn put(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.0.bucket.put(&self.0.key(name), bytes)
    }

    fn delete(&self, name: &str) -> Result<(), String> {
        self.0.bucket.delete(&self.0.key(name))
    }
}

/// The objects of the page store at `url`, with the bucket's settings from the environment.
pub(super) fn page_store_objects(url: &str) -> Result<BucketObjects, String> {
    Ok(BucketObjects(bucket(url)?))
}

/// Archives the open database `db`, whose file is `file`, into the bucket at `url` as
/// `eggdb backup` does, verified and listed in its manifest; returns the archived name. A server
/// that stops when idle calls it before stopping (D1102).
pub(super) fn archive_open_database(db: &eggdb::Database, url: &str, file: &Path) -> Result<String, String> {
    let location = bucket(url)?;
    let taken_at_ms = now_ms();
    let stem = file
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "database".to_owned());
    let stamp: String = rfc3339(taken_at_ms)
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect();
    let name = format!("{stem}-{stamp}.eggdb");
    let shown = file.display().to_string();
    let in_memory = db.stats().is_ok_and(|stats| stats.file_bytes <= IN_MEMORY_UPLOAD_BYTES);
    if in_memory {
        let (bytes, report) = db.backup_to_bytes().map_err(|error| format!("cannot copy {shown} for {url}: {error}"))?;
        upload_copy(&location, UploadedCopy::InMemory(bytes), &name, taken_at_ms, report.stamp.bits(), &shown, None)?;
    } else {
        let mut staging = file.to_path_buf().into_os_string();
        staging.push(format!(".{stamp}{UPLOAD_SUFFIX}"));
        let staging = PathBuf::from(staging);
        let report = db.backup_to(&staging).map_err(|error| format!("cannot copy {shown} for {url}: {error}"))?;
        let outcome = upload_copy(&location, UploadedCopy::Staged(&staging), &name, taken_at_ms, report.stamp.bits(), &shown, None);
        let _ = std::fs::remove_file(&staging);
        outcome?;
    }
    Ok(name)
}

const EDGE_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// The newest edge copy of the bucket at `url` as an edge server serves it (D1105): with no
/// placement rules, the archived copy itself; otherwise a copy beside it, named for the
/// region, without the tables kept off edges or out of `region` and without the rows whose
/// residency leaves `region` out.
pub(super) fn edge_copy_for(url: &str, region: Option<&str>) -> Result<PathBuf, String> {
    let archived = edge_copy(url, None)?;
    let suffix = region.map_or_else(|| "edge".to_owned(), |region| {
        region.chars().filter(|character| character.is_ascii_alphanumeric() || *character == '-').collect()
    });
    let stem = archived.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let placed = archived.with_file_name(format!("{stem}.{suffix}.placed"));
    if placed.exists() {
        return Ok(placed);
    }
    let mut staging = placed.clone().into_os_string();
    staging.push(STAGING_SUFFIX);
    let staging = PathBuf::from(staging);
    let _ = std::fs::remove_file(&staging);
    std::fs::copy(&archived, &staging).map_err(|error| format!("cannot copy {} for this edge: {error}", archived.display()))?;
    let filtered = eggdb::Database::open_with(&staging, eggdb::Options::default().create_if_missing(false))
        .map_err(|error| error.to_string())
        .and_then(|db| {
            let store = db.sql_store();
            let report = eggdb_sql::placement::filter_for_region(&store, region, true).map_err(|error| error.message().to_owned());
            drop(store);
            db.close().map_err(|error| error.to_string())?;
            report
        });
    if let Err(message) = filtered {
        let _ = std::fs::remove_file(&staging);
        return Err(format!("cannot apply the placement rules to {}: {message}", archived.display()));
    }
    std::fs::rename(&staging, &placed).map_err(|error| format!("cannot keep the edge copy {}: {error}", placed.display()))?;
    Ok(placed)
}

fn edge_cache_directory() -> PathBuf {
    std::env::var_os("EGGDB_EDGE_CACHE").map_or_else(|| std::env::temp_dir().join("eggdb-edge"), PathBuf::from)
}

/// Removes cached edge copies other than `keep`, the copies used longest ago first, until the
/// cache holds at most `limit` bytes (D1104); returns how many were removed.
pub(super) fn evict_edge_copies(keep: &Path, limit: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(edge_cache_directory()) else {
        return 0;
    };
    let mut copies: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "eggdb" || extension == "placed"))
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            let used = metadata.accessed().or_else(|_| metadata.modified()).ok()?;
            Some((used, metadata.len(), entry.path()))
        })
        .collect();
    let mut held: u64 = copies.iter().map(|(_, size, _)| size).sum();
    copies.sort_by_key(|(used, _, _)| *used);
    let mut removed = 0;
    for (_, size, path) in copies {
        if held <= limit {
            break;
        }
        if path == keep {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            held = held.saturating_sub(size);
            removed += 1;
        }
    }
    removed
}

/// Keeps a read-only edge server on the newest copy archived in the bucket at `url`, checking
/// its manifest every 30 seconds until `stop`, and keeps the edge cache within `cache_limit`
/// bytes when given (D1104).
pub(super) fn follow_edge(db: &eggdb::Database, url: &str, region: Option<&str>, serving: &Path, cache_limit: Option<u64>, options: &eggdb::Options, stop: &(dyn Fn() -> bool + Sync)) {
    let mut current = serving.to_path_buf();
    let mut waiting: Option<PathBuf> = None;
    let mut last_check: Option<std::time::Instant> = None;
    while !stop() {
        std::thread::sleep(FOLLOW_EVERY);
        if waiting.is_none() && last_check.is_some_and(|checked| checked.elapsed() < EDGE_CHECK_EVERY) {
            continue;
        }
        if waiting.is_none() {
            last_check = Some(std::time::Instant::now());
            match edge_copy_for(url, region) {
                Ok(newest) if newest != current => waiting = Some(newest),
                Ok(_) => {}
                Err(message) => eprintln!("eggdb serve: --edge-of {url}: {message}"),
            }
        }
        let Some(newest) = waiting.clone() else {
            continue;
        };
        match db.switch_to_copy(&newest, options) {
            Ok(()) => {
                current = newest;
                waiting = None;
                if let Some(limit) = cache_limit {
                    evict_edge_copies(&current, limit);
                }
            }
            Err(error) if error.kind() == eggdb::ErrorKind::SnapshotTooOld => {}
            Err(error) => {
                eprintln!("eggdb serve: --edge-of {url}: cannot serve {}: {error}", newest.display());
                waiting = None;
            }
        }
    }
}

const FOLLOW_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// Keeps a read-only server over the page store at `url` on the writer's newest manifest,
/// checking it every two seconds until `stop`: a stateless compute node (D1101).
pub(super) fn follow_page_store(db: &eggdb::Database, url: &str, options: &eggdb::Options, stop: &(dyn Fn() -> bool + Sync)) {
    while !stop() {
        std::thread::sleep(FOLLOW_EVERY);
        let refreshed = page_store_objects(url).and_then(|objects| {
            db.refresh_page_store(objects, options).map_err(|error| match error.kind() {
                eggdb::ErrorKind::SnapshotTooOld => String::new(),
                _ => error.to_string(),
            })
        });
        if let Err(message) = refreshed
            && !message.is_empty()
        {
            eprintln!("eggdb serve: --page-store {url}: {message}");
        }
    }
}

/// Marks a moment written as microseconds since 1970, which is how the commit of a named
/// restore point is passed on.
const EXACT_MOMENT: char = '@';

/// The last microsecond `--at` covers.
fn moment(text: &str) -> Result<u64, String> {
    if let Some(micros) = text.strip_prefix(EXACT_MOMENT).and_then(|micros| micros.parse().ok()) {
        return Ok(micros);
    }
    parse_time(text)
        .map(|at_ms| u64::try_from(at_ms).unwrap_or(0).saturating_mul(1000).saturating_add(999))
        .ok_or_else(|| {
            format!("--at {text}: give a time such as 2026-10-31T12:00:00Z, or the name of a restore point in the change archive")
        })
}

/// `at` with the name of a restore point (`pg_create_restore_point`) replaced by the moment of
/// the commit that made it; the newest one of that name counts.
fn placed(at: Option<&str>, events: &[eggdb::ArchivedEvent]) -> Option<String> {
    let text = at?;
    if moment(text).is_ok() {
        return Some(text.to_owned());
    }
    let key = eggdb_sql::restore_point_key(text);
    let made_at = events.iter().rev().find_map(|event| match event {
        eggdb::ArchivedEvent::Commit(stamp, changes)
            if changes.iter().any(|(changed, value)| *changed == key && value.is_some()) =>
        {
            Some(stamp.unix_micros())
        }
        _ => None,
    });
    Some(made_at.map_or_else(|| text.to_owned(), |micros| format!("{EXACT_MOMENT}{micros}")))
}

fn choose(entries: &[Archived], at: Option<&str>, shown: &str) -> Result<Archived, String> {
    let limit = match at {
        Some(text) => Some(i64::try_from(moment(text)? / 1000).unwrap_or(i64::MAX)),
        None => None,
    };
    entries
        .iter()
        .filter(|entry| limit.is_none_or(|limit| entry.taken_at_ms <= limit))
        .max_by_key(|entry| entry.taken_at_ms)
        .cloned()
        .ok_or_else(|| format!("{shown} holds no archived copy taken at or before that time"))
}

/// A read-only edge copy of what the bucket at `url` archived at or before `at`: the copy kept in
/// the local cache (`EGGDB_EDGE_CACHE`, or `eggdb-edge` in the temporary directory) under its
/// SHA-256, downloaded and checked first when the cache lacks it.
const LOCKED_MANIFEST: &str = "manifest.d/";

/// The archived copies a bucket's manifest lists, each line stored under Object Lock in
/// `manifest.d/` taking the place of its line in `manifest.jsonl`, which stays writable (D1022).
/// Where archived copies are read from: a bucket, or a test's objects (D1100).
trait ArchiveObjects {
    fn object(&self, name: &str) -> Result<Option<Vec<u8>>, String>;
    fn object_at(&self, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn keys_under(&self, name: &str) -> Result<Vec<String>, String>;
}

/// Objects that pruning may also write and remove.
trait PrunableObjects: ArchiveObjects {
    fn name_of(&self, key: &str) -> String;
    fn store(&self, name: &str, bytes: &[u8]) -> Result<(), String>;
    fn remove(&self, name: &str) -> Result<(), String>;
}

impl PrunableObjects for eggdb_s3::client::Location {
    fn name_of(&self, key: &str) -> String {
        key.strip_prefix(&self.key("")).unwrap_or(key).to_owned()
    }

    fn store(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.bucket.put(&self.key(name), bytes)
    }

    fn remove(&self, name: &str) -> Result<(), String> {
        self.bucket.delete(&self.key(name))
    }
}

impl ArchiveObjects for eggdb_s3::client::Location {
    fn object(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        self.bucket.get(&self.key(name))
    }

    fn object_at(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        self.bucket.get(key)
    }

    fn keys_under(&self, name: &str) -> Result<Vec<String>, String> {
        self.bucket.list(&self.key(name))
    }
}

fn bucket_entries(location: &impl ArchiveObjects, url: &str) -> Result<Vec<Archived>, String> {
    let manifest_text = location.object(MANIFEST)?;
    let locked_keys = location.keys_under(LOCKED_MANIFEST)?;
    if manifest_text.is_none() && locked_keys.is_empty() {
        return Err(format!("{url} has no {MANIFEST}: archive into it with eggdb backup <file> {url}"));
    }
    let mut entries = parse_manifest(&String::from_utf8_lossy(&manifest_text.unwrap_or_default()));
    for key in locked_keys {
        let Some(line) = location.object_at(&key)? else {
            continue;
        };
        for locked in parse_manifest(&String::from_utf8_lossy(&line)) {
            entries.retain(|entry| entry.file != locked.file);
            entries.push(locked);
        }
    }
    Ok(entries)
}

pub(super) fn edge_copy(url: &str, at: Option<&str>) -> Result<PathBuf, String> {
    let location = bucket(url)?;
    let chosen = choose(&bucket_entries(&location, url)?, at, url)?;
    if chosen.sha256.len() != 64 || !chosen.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "the manifest of {url} gives {} no valid SHA-256",
            chosen.file
        ));
    }
    let cache = edge_cache_directory();
    let copy = cache.join(format!("{}.eggdb", chosen.sha256));
    if file_sha256(&copy).is_ok_and(|actual| actual == chosen.sha256) {
        return Ok(copy);
    }
    std::fs::create_dir_all(&cache)
        .map_err(|error| format!("cannot create the edge cache {}: {error}", cache.display()))?;
    let bytes = location
        .bucket
        .get(&location.key(&chosen.file))?
        .ok_or_else(|| format!("{} is in the manifest but not in the bucket", chosen.file))?;
    let actual: String = eggdb_crypto::sha256(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if actual != chosen.sha256 {
        return Err(format!(
            "{} has changed since it was archived (its SHA-256 differs from the manifest)",
            chosen.file
        ));
    }
    let mut staging = copy.clone().into_os_string();
    staging.push(STAGING_SUFFIX);
    let staging = PathBuf::from(staging);
    std::fs::File::create(&staging)
        .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&staging, &copy))
        .map_err(|error| format!("cannot keep {} in the edge cache: {error}", chosen.file))?;
    Ok(copy)
}

/// The directory the change archive of the database at `file` is kept in when it ships to a
/// bucket.
pub(super) fn shipped_archive_directory(file: &Path) -> PathBuf {
    let mut local = file.to_path_buf().into_os_string();
    local.push(".changes");
    PathBuf::from(local)
}

/// Restores into the new file `target` the copy archived in the bucket at `url` taken at or
/// before `at` (the newest without it), after checking its SHA-256, and replays the changes
/// shipped beside it (`--archive-changes s3://...`, #316) up to `at`; returns the copy chosen.
pub(super) fn restore_from_bucket_into(
    url: &str,
    at: Option<&str>,
    target: &Path,
) -> Result<(String, i64, u64), String> {
    restore_shipped(&bucket(url)?, url, at, target)
}

fn restore_shipped(location: &impl ArchiveObjects, url: &str, at: Option<&str>, target: &Path) -> Result<(String, i64, u64), String> {
    let archives = shipped_archives(location)?;
    let newest = archives.as_ref().filter(|_| at.is_some()).and_then(|archives| archives.history(None));
    let at = placed(at, newest.as_ref().map_or(&[][..], |history| history.events()));
    let at = at.as_deref();
    let at_micros = at.map(moment).transpose()?;
    let history = archives.and_then(|archives| archives.history(at_micros));
    let (file, taken_at_ms, stamp) = restore_from_objects(location, url, at, target, history.as_ref())?;
    let (Some(history), Some(stamp)) = (history, stamp) else {
        return Ok((file, taken_at_ms, 0));
    };
    match replay_shipped(&history, url, target, eggdb::CommitStamp::from_bits(stamp), at_micros) {
        Ok(commits) => Ok((file, taken_at_ms, commits)),
        Err(message) => {
            let _ = std::fs::remove_file(target);
            Err(message)
        }
    }
}

const LISTING_TRIES: usize = 5;

/// The change archives shipped beside a bucket's copies. A listed object may be gone when it is
/// read, because a server still shipping puts a finished segment in place of its pieces, so the
/// listing is read again then.
fn shipped_archives(location: &impl ArchiveObjects) -> Result<Option<eggdb::ShippedArchives>, String> {
    for _ in 0..LISTING_TRIES {
        let keys = location.keys_under(eggdb::SHIPPED_CHANGES_PREFIX)?;
        if keys.is_empty() {
            return Ok(None);
        }
        let listed = keys.len();
        let mut objects = Vec::with_capacity(listed);
        for key in keys {
            let Some(bytes) = location.object_at(&key)? else {
                break;
            };
            objects.push((key, bytes));
        }
        if objects.len() == listed {
            return eggdb::read_shipped_archives(objects)
                .map(Some)
                .map_err(|error| format!("cannot gather the shipped change archive: {error}"));
        }
    }
    Err("the shipped change archive kept changing while it was read; try again".to_owned())
}

/// Replays `history` onto the restored copy at `target`, which holds the commit `after`, and
/// leaves beside it the identity its own shipped archive continues with. The replayed commits
/// get stamps after every one the bucket holds, whatever this machine's clock says, so copies
/// of either machine stay told apart.
fn replay_shipped(history: &eggdb::ShippedHistory, url: &str, target: &Path, after: eggdb::CommitStamp, at_micros: Option<u64>) -> Result<u64, String> {
    let up_to = at_micros.map(|micros| {
        history
            .events()
            .iter()
            .filter_map(|event| match event {
                eggdb::ArchivedEvent::Commit(found, _) if found.unix_micros() <= micros => Some(*found),
                _ => None,
            })
            .next_back()
            .unwrap_or(after)
    });
    let now_nanos = u64::try_from(now_ms()).unwrap_or(0).saturating_mul(1_000_000);
    let floor_nanos = history.newest_stamp().unix_micros().saturating_add(1).saturating_mul(1000);
    let clock = std::sync::Arc::new(eggdb::SimClock::new(now_nanos.max(floor_nanos)));
    let db = eggdb::Database::open_with(target, eggdb::Options::default().clock(clock)).map_err(|error| format!("cannot open the restored copy: {error}"))?;
    let replayed = eggdb::replay_events(&db, history.events().to_vec(), Path::new(url), after, up_to)
        .map_err(|error| format!("cannot replay the change archive: {error}"));
    let last_commit = db.stats().map(|stats| stats.last_commit).map_err(|error| format!("cannot read the restored copy: {error}"));
    let closed = db.close().map_err(|error| format!("cannot close the restored copy: {error}"));
    let report = replayed?;
    let last_commit = last_commit?;
    closed?;
    let directory = shipped_archive_directory(target);
    if std::fs::symlink_metadata(&directory).is_ok() {
        let mut aside = directory.clone().into_os_string();
        aside.push(format!(".before-{}", now_ms()));
        let aside = PathBuf::from(aside);
        std::fs::rename(&directory, &aside).map_err(|error| format!("cannot move the earlier change archive {} aside: {error}", directory.display()))?;
        eprintln!("eggdb: the change archive of the database that was at {} is kept in {}", target.display(), aside.display());
    }
    eggdb::continue_shipped_archive(&directory, history, report.reached, last_commit)
        .map_err(|error| format!("cannot prepare the restored copy's change archive: {error}"))?;
    Ok(report.commits)
}

fn restore_from_objects(
    location: &impl ArchiveObjects,
    url: &str,
    at: Option<&str>,
    target: &Path,
    history: Option<&eggdb::ShippedHistory>,
) -> Result<(String, i64, Option<u64>), String> {
    let mut entries = bucket_entries(location, url)?;
    choose(&entries, at, url)?;
    if let Some(history) = history {
        entries.retain(|entry| entry.stamp.is_some_and(|stamp| history.holds(eggdb::CommitStamp::from_bits(stamp))));
    }
    let chosen = choose(&entries, at, url).map_err(|message| match history {
        Some(history) => format!(
            "{url} holds no copy that the change archive begun at {begun} continues from, so commits would be missing: archive a new copy with eggdb backup, or restore an earlier state with --at and a time before {begun}",
            begun = rfc3339(i64::try_from(history.begun().unix_micros() / 1000).unwrap_or(i64::MAX))
        ),
        None => message,
    })?;
    let bytes = location
        .object(&chosen.file)?
        .ok_or_else(|| format!("{} is in the manifest but not in the bucket", chosen.file))?;
    let actual: String = eggdb_crypto::sha256(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if actual != chosen.sha256 {
        return Err(format!(
            "{} has changed since it was archived (its SHA-256 differs from the manifest); pick an earlier copy with --at",
            chosen.file
        ));
    }
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(format!(
            "{} exists; restoring an archived copy writes a new file",
            target.display()
        ));
    }
    let mut staging = target.to_path_buf().into_os_string();
    staging.push(STAGING_SUFFIX);
    let staging = PathBuf::from(staging);
    std::fs::File::create(&staging)
        .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()))
        .map_err(|error| format!("cannot write {}: {error}", chosen.file))?;
    std::fs::rename(&staging, target)
        .map_err(|error| format!("cannot move the restored copy into place: {error}"))?;
    Ok((chosen.file, chosen.taken_at_ms, chosen.stamp))
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

pub(super) fn rfc3339(epoch_ms: i64) -> String {
    let (seconds, milliseconds) = (epoch_ms.div_euclid(1_000), epoch_ms.rem_euclid(1_000));
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let of_day = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{milliseconds:03}Z",
        of_day / 3_600,
        of_day / 60 % 60,
        of_day % 60
    )
}

/// Reads `YYYY-MM-DDTHH:MM[:SS[.fff]](Z|±HH:MM)` or a date alone (midnight UTC) as milliseconds
/// since 1970.
pub(super) fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim();
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    if text.get(4..5)? != "-"
        || text.get(7..8)? != "-"
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if text.len() == 10 {
        return Some(days * 86_400_000);
    }
    if !matches!(text.get(10..11)?, "T" | " ") || text.get(13..14)? != ":" {
        return None;
    }
    let (hour, minute) = (number(11, 13)?, number(14, 16)?);
    let mut rest = &text[16..];
    let mut seconds = 0;
    let mut milliseconds = 0;
    if let Some(after) = rest.strip_prefix(':') {
        seconds = after.get(..2)?.parse::<i64>().ok()?;
        rest = &after[2..];
        if let Some(fraction) = rest.strip_prefix('.') {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            milliseconds = format!("{:0<3}", &fraction[..digits.min(3)])
                .parse::<i64>()
                .ok()?;
            rest = &fraction[digits..];
        }
    }
    let offset_minutes = match rest {
        "Z" | "z" | "" => 0,
        zone if zone.len() == 6 && zone.get(3..4) == Some(":") => {
            let sign = match zone.get(..1)? {
                "+" => 1,
                "-" => -1,
                _ => return None,
            };
            sign * (zone.get(1..3)?.parse::<i64>().ok()? * 60
                + zone.get(4..6)?.parse::<i64>().ok()?)
        }
        _ => return None,
    };
    if hour > 23 || minute > 59 || seconds > 60 {
        return None;
    }
    Some(
        (((days * 24 + hour) * 60 + minute - offset_minutes) * 60 + seconds) * 1_000 + milliseconds,
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = eggdb_crypto::Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hash
        .finish()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[derive(Debug, Clone)]
struct Archived {
    file: String,
    taken_at_ms: i64,
    sha256: String,
    stamp: Option<u64>,
    differential: bool,
    base: Option<String>,
    encrypted: bool,
    locked_until_ms: Option<i64>,
}

fn json_field<'l>(line: &'l str, name: &str) -> Option<&'l str> {
    let marker = format!("\"{name}\":");
    let rest = &line[line.find(&marker)? + marker.len()..];
    let rest = rest.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        return quoted.find('"').map(|end| &quoted[..end]);
    }
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}

fn manifest(directory: &Path) -> std::io::Result<Vec<Archived>> {
    Ok(parse_manifest(&std::fs::read_to_string(
        directory.join(MANIFEST),
    )?))
}

fn parse_manifest(text: &str) -> Vec<Archived> {
    let pruned: Vec<&str> = text.lines().filter_map(|line| json_field(line, "pruned")).collect();
    text.lines()
        .filter(|line| json_field(line, "file").is_none_or(|file| !pruned.contains(&file)))
        .filter_map(|line| {
            let file = json_field(line, "file")?;
            if file.contains(['/', '\\']) || file.starts_with('.') {
                return None;
            }
            Some(Archived {
                file: file.to_owned(),
                taken_at_ms: json_field(line, "taken_at_ms")?.parse().ok()?,
                sha256: json_field(line, "sha256")?.to_owned(),
                stamp: json_field(line, "stamp").and_then(|stamp| stamp.parse().ok()),
                differential: json_field(line, "kind") == Some("differential"),
                base: json_field(line, "base").map(str::to_owned),
                encrypted: json_field(line, "encrypted") == Some("true"),
                locked_until_ms: json_field(line, "locked_until").and_then(parse_time),
            })
        })
        .collect()
}

/// The directory of the change archive kept beside the copies of `directory`.
pub(super) const CHANGES: &str = "changes";

/// Replays the change archive beside `directory`'s copies onto the restored copy at `path`,
/// from the copy's stamp up to `at` (every archived commit without it). `None` when there is no
/// change archive, or the copy's manifest line predates stamps.
fn replay_into(path: &Path, directory: &Path, stamp: Option<u64>, at: Option<&str>) -> Result<Option<eggdb::ReplayReport>, String> {
    let changes = directory.join(CHANGES);
    let Some(stamp) = stamp.filter(|_| changes.is_dir()) else {
        return Ok(None);
    };
    replay_from(path, &changes, stamp, at).map(Some)
}

/// Replays the change archive directory `changes` onto the copy at `path`, which holds the
/// commit stamped `stamp`, up to the last commit at or before `at` (every commit without it).
fn replay_from(path: &Path, changes: &Path, stamp: u64, at: Option<&str>) -> Result<eggdb::ReplayReport, String> {
    let up_to = match at {
        Some(text) => {
            let micros = moment(text)?;
            let last = eggdb::read_change_archive(changes)
                .map_err(|error| format!("cannot read the change archive: {error}"))?
                .into_iter()
                .filter_map(|event| match event {
                    eggdb::ArchivedEvent::Commit(found, _) if found.unix_micros() <= micros => Some(found),
                    _ => None,
                })
                .last();
            Some(last.unwrap_or(eggdb::CommitStamp::from_bits(stamp)))
        }
        None => None,
    };
    let db = eggdb::Database::open(path).map_err(|error| format!("cannot open the restored copy: {error}"))?;
    let report = eggdb::replay_changes(&db, changes, eggdb::CommitStamp::from_bits(stamp), up_to)
        .map_err(|error| format!("cannot replay the change archive: {error}"));
    let closed = db.close().map_err(|error| format!("cannot close the restored copy: {error}"));
    let report = report?;
    closed?;
    Ok(report)
}

/// The archived copy in `directory` taken at or before `at` (the newest without it), after
/// checking its SHA-256 against the manifest.
pub(super) fn archived_copy(directory: &Path, at: Option<&str>) -> Result<PathBuf, String> {
    let shown = render::text(directory.display().to_string().as_bytes());
    let entries: Vec<Archived> = manifest(directory)
        .map_err(|error| format!("cannot read {shown}/{MANIFEST}: {error}"))?
        .into_iter()
        .filter(|entry| !entry.differential && !entry.encrypted)
        .collect();
    let chosen = choose(&entries, at, &shown)?;
    let source = directory.join(&chosen.file);
    let actual =
        file_sha256(&source).map_err(|error| format!("cannot read {}: {error}", chosen.file))?;
    if actual != chosen.sha256 {
        return Err(format!(
            "{} has changed since it was archived (its SHA-256 differs from the manifest); pick an earlier copy with --at",
            chosen.file
        ));
    }
    Ok(source)
}

/// A verified copy to upload: a file staged on disk, or its bytes in memory (D1100).
enum UploadedCopy<'a> {
    Staged(&'a Path),
    InMemory(Vec<u8>),
}

/// Copies up to this size are built in memory and uploaded with no staging file (D1100).
const IN_MEMORY_UPLOAD_BYTES: u64 = 1 << 30;

fn hex_of(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn upload_copy(
    location: &eggdb_s3::client::Location,
    copy: UploadedCopy<'_>,
    name: &str,
    taken_at_ms: i64,
    stamp: u64,
    shown: &str,
    locked_until_ms: Option<i64>,
) -> Result<(String, u64), String> {
    let not_verified = |error: eggdb::Error| format!("the copy of {shown} does not verify: {error}");
    let read_back = |error: std::io::Error| format!("cannot read back the copy: {error}");
    let retain_until = locked_until_ms.map(rfc3339);
    let (verified, size, sha256) = match copy {
        UploadedCopy::Staged(staging) => {
            let verified = eggdb::Database::open_with(staging, eggdb::Options::default().read_only(true))
                .and_then(|copy| copy.check())
                .map_err(not_verified)?;
            let size = std::fs::metadata(staging).map_err(read_back)?.len();
            let sha256 = file_sha256(staging).map_err(read_back)?;
            if size > eggdb_s3::client::PART_BYTES as u64 {
                let mut file = std::fs::File::open(staging).map_err(read_back)?;
                location.bucket.put_from(&location.key(name), &mut file, retain_until.as_deref())?;
            } else {
                let bytes = std::fs::read(staging).map_err(read_back)?;
                match &retain_until {
                    Some(until) => location.bucket.put_locked(&location.key(name), &bytes, until)?,
                    None => location.bucket.put(&location.key(name), &bytes)?,
                }
            }
            (verified, size, sha256)
        }
        UploadedCopy::InMemory(bytes) => {
            let verified = eggdb::Database::from_image(bytes.clone(), eggdb::Options::default())
                .and_then(|copy| copy.check())
                .map_err(not_verified)?;
            let size = bytes.len() as u64;
            let sha256 = hex_of(&eggdb_crypto::sha256(&bytes));
            if bytes.len() > eggdb_s3::client::PART_BYTES {
                let mut reader = std::io::Cursor::new(bytes);
                location.bucket.put_from(&location.key(name), &mut reader, retain_until.as_deref())?;
            } else {
                match &retain_until {
                    Some(until) => location.bucket.put_locked(&location.key(name), &bytes, until)?,
                    None => location.bucket.put(&location.key(name), &bytes)?,
                }
            }
            (verified, size, sha256)
        }
    };
    let mut line = JsonObject::new()
        .string("file", name)
        .string("taken_at", &rfc3339(taken_at_ms))
        .number("taken_at_ms", u64::try_from(taken_at_ms).unwrap_or(0))
        .number("bytes", size)
        .number("entries", verified.entries)
        .string("sha256", &sha256)
        .boolean("verified", true)
        .number("stamp", stamp);
    if let Some(until) = locked_until_ms {
        line = line.string("locked_until", &rfc3339(until));
    }
    let line = line.line();
    if let Some(until) = &retain_until {
        location.bucket.put_locked(&location.key(&format!("{LOCKED_MANIFEST}{name}.json")), line.as_bytes(), until)?;
    }
    let mut manifest_text = location
        .bucket
        .get(&location.key(MANIFEST))?
        .unwrap_or_default();
    manifest_text.extend_from_slice(line.as_bytes());
    location
        .bucket
        .put(&location.key(MANIFEST), &manifest_text)?;
    Ok((line, verified.entries))
}

impl Session<'_> {
    pub(super) fn backup_into_directory(&mut self, directory: &Path) -> Result<Exit, Failure> {
        let settings = self.archive_settings();
        let outcome = archive_database(&self.request.file, directory, &settings)
            .map_err(|message| Failure::database(message, Exit::DatabaseError))?;
        self.print_archived(&self.file.clone(), directory, &outcome);
        Ok(Exit::Done)
    }

    fn archive_settings(&self) -> ArchiveSettings {
        ArchiveSettings {
            differential: self.request.differential,
            clone: self.request.clone_copy,
            lock_days: self.request.lock_days,
            key: self.request.backup_key.as_ref().map(|key| key.0),
            retention: self.retention(),
            options: self.database_options(Access::ReadOnly, None),
        }
    }

    fn retention(&self) -> Retention {
        Retention { count: self.request.keep_copies, days: self.request.keep_days }
    }

    fn print_archived(&mut self, file: &str, directory: &Path, outcome: &ArchiveOutcome) {
        let shown = render::text(directory.display().to_string().as_bytes());
        match self.format {
            Format::Json => self.out.text(&outcome.line),
            _ => {
                let kind = if outcome.differential { "a differential backup of " } else { "" };
                self.out.text(&format!(
                    "archived {kind}{file} into {shown}/{} ({} {}, verified{})\n",
                    outcome.name,
                    render::count(outcome.entries),
                    if outcome.differential { "changes" } else { "entries" },
                    if outcome.encrypted { ", encrypted" } else { "" }
                ));
                for file in &outcome.pruned.removed {
                    self.out.text(&format!("pruned {file}\n"));
                }
            }
        }
        if let Some(message) = &outcome.pruned.failure {
            self.messages.text(&format!("warning: the backup is complete, but older copies in {shown} could not all be pruned: {message}; the next backup tries again\n"));
        }
    }

    /// Archives every database of a served directory (`<name>.eggdb`, D1020) into its own
    /// subdirectory of `archive`, several at once.
    pub(super) fn backup_served_directory(&mut self, archive: &Path) -> Result<Exit, Failure> {
        let failed = |message: String| Failure::database(message, Exit::DatabaseError);
        let source = self.request.file.clone();
        let mut databases: Vec<PathBuf> = std::fs::read_dir(&source)
            .map_err(|error| failed(format!("cannot read {}: {error}", self.file)))?
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|extension| extension == "eggdb"))
            .collect();
        databases.sort();
        if databases.is_empty() {
            return Err(failed(format!("{} holds no databases (files named <name>.eggdb)", self.file)));
        }
        let settings = self.archive_settings();
        let workers = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get).min(MOST_PARALLEL_BACKUPS).min(databases.len());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let outcomes: std::sync::Mutex<Vec<(usize, Result<ArchiveOutcome, String>)>> = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(database) = databases.get(index) else {
                            break;
                        };
                        let name = database.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
                        let directory = archive.join(&name);
                        let outcome = std::fs::create_dir_all(&directory)
                            .map_err(|error| format!("cannot create {}: {error}", directory.display()))
                            .and_then(|()| archive_database(database, &directory, &settings));
                        if let Ok(mut outcomes) = outcomes.lock() {
                            outcomes.push((index, outcome));
                        }
                    }
                });
            }
        });
        let mut outcomes = outcomes.into_inner().unwrap_or_default();
        outcomes.sort_by_key(|(index, _)| *index);
        let mut failures = Vec::new();
        for (index, outcome) in outcomes {
            let database = &databases[index];
            let name = database.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            match outcome {
                Ok(outcome) => self.print_archived(&name, &archive.join(&name), &outcome),
                Err(message) => failures.push(format!("{name}: {message}")),
            }
        }
        if failures.is_empty() {
            Ok(Exit::Done)
        } else {
            Err(failed(format!("{} of {} databases were not archived: {}", failures.len(), databases.len(), failures.join("; "))))
        }
    }

    pub(super) fn backup_into_bucket(&mut self, url: &str) -> Result<Exit, Failure> {
        let failed = |message: String| Failure::database(message, Exit::DatabaseError);
        let location = bucket(url).map_err(|message| {
            Failure::usage(message, Some(crate::cli::args::CommandName::Backup))
        })?;
        let taken_at_ms = now_ms();
        let stem = self
            .request
            .file
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "database".to_owned());
        let stamp: String = rfc3339(taken_at_ms)
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .collect();
        let name = format!("{stem}-{stamp}.eggdb");
        let mut staging = self.request.file.clone().into_os_string();
        staging.push(format!(".{stamp}{UPLOAD_SUFFIX}"));
        let staging = PathBuf::from(staging);
        let locked_until_ms = self
            .request
            .lock_days
            .map(|days| taken_at_ms.saturating_add(i64::from(days) * MS_PER_DAY));
        let db = self.open(Access::ReadOnly, None)?;
        let in_memory = db.stats().is_ok_and(|stats| stats.file_bytes <= IN_MEMORY_UPLOAD_BYTES);
        let outcome = if in_memory {
            let copied = db.backup_to_bytes();
            drop(db);
            let (bytes, report) = copied.map_err(|error| failed(format!("cannot copy {} for {url}: {error}", self.file)))?;
            upload_copy(&location, UploadedCopy::InMemory(bytes), &name, taken_at_ms, report.stamp.bits(), &self.file, locked_until_ms)
        } else {
            let copied = db.backup_to(&staging);
            drop(db);
            let report = copied.map_err(|error| failed(format!("cannot copy {} for {url}: {error}", self.file)))?;
            let outcome = upload_copy(&location, UploadedCopy::Staged(&staging), &name, taken_at_ms, report.stamp.bits(), &self.file, locked_until_ms);
            let _ = std::fs::remove_file(&staging);
            outcome
        };
        let (line, entries) = outcome.map_err(failed)?;
        let retention = self.retention();
        let pruned = if retention.prunes() {
            prune_bucket(&location, &retention, url)
        } else {
            Pruned::default()
        };
        match self.format {
            Format::Json => self.out.text(&line),
            _ => {
                self.out.text(&format!(
                    "archived {} into {url} as {name} ({} entries, verified)\n",
                    self.file,
                    render::count(entries)
                ));
                for file in &pruned.removed {
                    self.out.text(&format!("pruned {file}\n"));
                }
            }
        }
        if let Some(message) = &pruned.failure {
            self.messages.text(&format!("warning: the backup is complete, but older copies in {url} could not all be pruned: {message}; the next backup tries again\n"));
        }
        Ok(Exit::Done)
    }

    pub(super) fn restore_from_bucket(
        &mut self,
        url: &str,
        at: Option<&str>,
    ) -> Result<Exit, Failure> {
        let target = self.request.file.clone();
        let (file, taken_at_ms, replayed_commits) = restore_from_bucket_into(url, at, &target)
            .map_err(|message| Failure::database(message, Exit::DatabaseError))?;
        match self.format {
            Format::Json => self.out.text(
                &JsonObject::new()
                    .string("restored", &file)
                    .string("taken_at", &rfc3339(taken_at_ms))
                    .string("into", &self.file_display)
                    .number("replayed_commits", replayed_commits)
                    .line(),
            ),
            _ => self.out.text(&format!(
                "restored {file} (taken {}) from {url} into {}{}\n",
                rfc3339(taken_at_ms),
                self.file,
                if replayed_commits > 0 { format!(", then replayed {} archived commits", render::count(replayed_commits)) } else { String::new() }
            )),
        }
        Ok(Exit::Done)
    }

    pub(super) fn restore_from_archive(
        &mut self,
        directory: &Path,
        at: Option<&str>,
    ) -> Result<Exit, Failure> {
        let failed = |message: String| Failure::database(message, Exit::DatabaseError);
        let shown = render::text(directory.display().to_string().as_bytes());
        let entries = manifest(directory).map_err(|error| failed(format!("cannot read {shown}/{MANIFEST}: {error}")))?;
        let changes = directory.join(CHANGES);
        let at = match at {
            Some(text) if moment(text).is_err() && changes.is_dir() => {
                let events = eggdb::read_change_archive(&changes)
                    .map_err(|error| failed(format!("cannot read the change archive: {error}")))?;
                placed(at, &events)
            }
            _ => at.map(str::to_owned),
        };
        let at = at.as_deref();
        let chosen = choose(&entries, at, &shown).map_err(failed)?;
        let base = match (&chosen.differential, &chosen.base) {
            (true, Some(base)) => entries
                .iter()
                .find(|entry| entry.file == *base)
                .cloned()
                .ok_or_else(|| failed(format!("{} is a differential backup of {base}, which is not in {shown}", chosen.file)))?,
            _ => chosen.clone(),
        };
        let target = self.request.file.clone();
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err(Failure::coded(
                "already_exists",
                format!("{} exists; restoring an archived copy writes a new file", self.file),
                Exit::DatabaseError,
            ));
        }
        let key = self.request.backup_key.as_ref().map(|key| key.0);
        let mut staging = target.clone().into_os_string();
        staging.push(STAGING_SUFFIX);
        let staging = PathBuf::from(staging);
        let (source, temporary) = plain_copy(directory, &base, key.as_ref()).map_err(failed)?;
        let copied = match &temporary {
            Some(temporary) => std::fs::rename(temporary, &staging),
            None => std::fs::copy(&source, &staging).map(drop),
        };
        copied
            .and_then(|()| std::fs::File::open(&staging)?.sync_all())
            .map_err(|error| failed(format!("cannot copy {}: {error}", base.file)))?;
        let mut replayed_commits = 0;
        let mut reached = base.stamp;
        if chosen.differential {
            let applied = apply_differential(&staging, directory, &chosen, base.stamp, key.as_ref());
            match applied {
                Ok(()) => {
                    replayed_commits += 1;
                    reached = chosen.stamp;
                }
                Err(message) => {
                    let _ = std::fs::remove_file(&staging);
                    return Err(failed(message));
                }
            }
        }
        let replayed = match replay_into(&staging, directory, reached, at) {
            Ok(replayed) => replayed,
            Err(message) => {
                let _ = std::fs::remove_file(&staging);
                return Err(failed(message));
            }
        };
        replayed_commits += replayed.map_or(0, |report| report.commits);
        let position = replayed.map(|report| report.reached.bits()).or(reached);
        if let Some(position) = position
            && let Err(message) = record_standby_position(&staging, position)
        {
            let _ = std::fs::remove_file(&staging);
            return Err(failed(message));
        }
        std::fs::rename(&staging, &target)
            .map_err(|error| failed(format!("cannot move the restored copy into place: {error}")))?;
        match self.format {
            Format::Json => self.out.text(
                &JsonObject::new()
                    .string("restored", &chosen.file)
                    .string("taken_at", &rfc3339(chosen.taken_at_ms))
                    .string("into", &self.file_display)
                    .number("replayed_commits", replayed_commits)
                    .line(),
            ),
            _ => self.out.text(&format!(
                "restored {} (taken {}) into {}{}\n",
                chosen.file,
                rfc3339(chosen.taken_at_ms),
                self.file,
                if replayed_commits > 0 { format!(", then replayed {} archived commits", render::count(replayed_commits)) } else { String::new() }
            )),
        }
        Ok(Exit::Done)
    }
}

const MOST_PARALLEL_BACKUPS: usize = 8;

/// How [`archive_database`] archives a database into a directory.
struct ArchiveSettings {
    differential: bool,
    clone: bool,
    lock_days: Option<u32>,
    key: Option<[u8; 32]>,
    retention: Retention,
    options: eggdb::Options,
}

/// Which archived full copies `eggdb backup` keeps (#316): the newest `count`, and every copy
/// taken in the last `days` days with the newest one taken before them, so a restore with the
/// change archive reaches any time in those days. A copy either rule keeps stays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Retention {
    count: Option<u32>,
    days: Option<u32>,
}

impl Retention {
    fn prunes(&self) -> bool {
        self.count.is_some() || self.days.is_some()
    }

    /// The files of the full copies in `entries` this retention keeps at `now_ms`.
    fn kept(&self, entries: &[Archived], now_ms: i64) -> Vec<String> {
        let mut fulls: Vec<&Archived> = entries.iter().filter(|entry| !entry.differential).collect();
        fulls.sort_by_key(|entry| std::cmp::Reverse(entry.taken_at_ms));
        let cutoff = self.days.map(|days| now_ms.saturating_sub(i64::from(days).saturating_mul(MS_PER_DAY)));
        let newest_before = cutoff.and_then(|cutoff| fulls.iter().position(|entry| entry.taken_at_ms < cutoff));
        fulls
            .iter()
            .enumerate()
            .filter(|(index, entry)| {
                self.count.is_some_and(|count| *index < count as usize)
                    || cutoff.is_some_and(|cutoff| entry.taken_at_ms >= cutoff)
                    || newest_before == Some(*index)
            })
            .map(|(_, entry)| entry.file.clone())
            .collect()
    }
}

/// What [`archive_database`] archived.
struct ArchiveOutcome {
    line: String,
    name: String,
    entries: u64,
    differential: bool,
    encrypted: bool,
    pruned: Pruned,
}

/// Archives the database at `source` into `directory` (D208, D1020): a full copy, checked by
/// opening it and reading every page, or with `differential` the changes since the newest
/// full copy there; sealed with the backup key when one is given; recorded in the manifest
/// with its commit stamp; and with `keep`, the older copies beyond it pruned.
fn archive_database(source: &Path, directory: &Path, settings: &ArchiveSettings) -> Result<ArchiveOutcome, String> {
    let shown = render::text(directory.display().to_string().as_bytes());
    let file_shown = source.display().to_string();
    let taken_at_ms = now_ms();
    let stem = source.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_else(|| "database".to_owned());
    let time: String = rfc3339(taken_at_ms).chars().filter(|character| character.is_ascii_alphanumeric()).collect();
    let plain_name = format!("{stem}-{time}.{}", if settings.differential { "eggdelta" } else { "eggdb" });
    let plain = directory.join(&plain_name);
    let open_source = || eggdb::Database::open_with(source, settings.options.clone()).map_err(|error| format!("cannot open {file_shown}: {error}"));
    let (entries, stamp, base) = if settings.differential {
        let known = manifest(directory).unwrap_or_default();
        let base = known
            .iter()
            .filter(|entry| !entry.differential)
            .max_by_key(|entry| entry.taken_at_ms)
            .cloned()
            .ok_or_else(|| format!("{shown} holds no full copy to take a differential backup against; run eggdb backup without --differential first"))?;
        let (base_path, temporary) = plain_copy(directory, &base, settings.key.as_ref())?;
        let outcome = eggdb::Database::open_with(&base_path, eggdb::Options::default().read_only(true))
            .map_err(|error| format!("cannot open the full copy {}: {error}", base.file))
            .and_then(|base_db| {
                let db = open_source()?;
                db.backup_differential_to(&base_db, &plain)
                    .map_err(|error| format!("cannot write a differential backup into {shown}: {error}"))
            });
        if let Some(temporary) = &temporary {
            let _ = std::fs::remove_file(temporary);
        }
        let report = outcome?;
        eggdb::read_change_file(&plain)
            .map_err(|error| format!("the differential backup {plain_name} does not read back: {error}; it was kept for inspection"))?;
        (report.changes, report.stamp.bits(), Some(base.file))
    } else {
        let db = open_source()?;
        let copied = if settings.clone { db.clone_to(&plain).map(|report| report.stamp) } else { db.backup_to(&plain).map(|report| report.stamp) };
        drop(db);
        let copied_stamp = copied.map_err(|error| format!("cannot archive {file_shown} into {shown}: {error}"))?;
        let verified = eggdb::Database::open_with(&plain, eggdb::Options::default().read_only(true))
            .and_then(|copy| copy.check())
            .map_err(|error| format!("the archived copy {plain_name} does not verify: {error}; it was kept for inspection"))?;
        (verified.entries, copied_stamp.bits(), None)
    };
    let (name, stored) = match &settings.key {
        Some(key) => {
            let sealed_name = format!("{plain_name}.enc");
            let sealed = directory.join(&sealed_name);
            super::sealed::seal_file(&plain, &sealed, key)?;
            std::fs::remove_file(&plain).map_err(|error| format!("cannot remove the unencrypted {plain_name}: {error}"))?;
            (sealed_name, sealed)
        }
        None => (plain_name, plain),
    };
    let sha256 = file_sha256(&stored).map_err(|error| format!("cannot read back {name}: {error}"))?;
    let bytes = std::fs::metadata(&stored).map(|metadata| metadata.len()).unwrap_or(0);
    let locked = match settings.lock_days {
        Some(days) => Some((taken_at_ms + i64::from(days) * MS_PER_DAY, lock_local(&stored)?)),
        None => None,
    };
    let mut line = JsonObject::new()
        .string("file", &name)
        .string("taken_at", &rfc3339(taken_at_ms))
        .number("taken_at_ms", u64::try_from(taken_at_ms).unwrap_or(0))
        .number("bytes", bytes)
        .number("entries", entries)
        .string("sha256", &sha256)
        .boolean("verified", true)
        .number("stamp", stamp)
        .boolean("encrypted", settings.key.is_some());
    if let Some(base) = &base {
        line = line.string("kind", "differential").string("base", base);
    }
    if let Some((until, immutable)) = locked {
        line = line.string("locked_until", &rfc3339(until)).boolean("immutable", immutable);
    }
    let line = line.line();
    append_manifest(directory, &line).map_err(|error| format!("cannot record {name} in {shown}/{MANIFEST}: {error}"))?;
    let pruned = if settings.retention.prunes() {
        prune(directory, &settings.retention)
    } else {
        Pruned::default()
    };
    Ok(ArchiveOutcome { line, name, entries, differential: base.is_some(), encrypted: settings.key.is_some(), pruned })
}

/// The plain database file or differential backup an archive entry holds, after checking its
/// SHA-256: the stored file itself, or a decrypted copy beside it (returned second, for the
/// caller to move or remove) when the entry is encrypted.
fn plain_copy(directory: &Path, entry: &Archived, key: Option<&[u8; 32]>) -> Result<(PathBuf, Option<PathBuf>), String> {
    let stored = directory.join(&entry.file);
    let actual = file_sha256(&stored).map_err(|error| format!("cannot read {}: {error}", entry.file))?;
    if actual != entry.sha256 {
        return Err(format!(
            "{} has changed since it was archived (its SHA-256 differs from the manifest); pick an earlier copy with --at",
            entry.file
        ));
    }
    if !entry.encrypted {
        return Ok((stored, None));
    }
    let key = key.ok_or_else(|| format!("{} is encrypted; give the key with --backup-key-file", entry.file))?;
    let opened = directory.join(format!(".{}.opened", entry.file));
    super::sealed::open_file(&stored, &opened, key)?;
    Ok((opened.clone(), Some(opened)))
}

fn apply_differential(staging: &Path, directory: &Path, delta: &Archived, base_stamp: Option<u64>, key: Option<&[u8; 32]>) -> Result<(), String> {
    let base_stamp = base_stamp.ok_or("the full copy's manifest line has no stamp, so its differential cannot be applied")?;
    let (path, temporary) = plain_copy(directory, delta, key)?;
    let events = eggdb::read_change_file(&path).map_err(|error| format!("cannot read {}: {error}", delta.file));
    if let Some(temporary) = &temporary {
        let _ = std::fs::remove_file(temporary);
    }
    let events = events?;
    let db = eggdb::Database::open(staging).map_err(|error| format!("cannot open the restored copy: {error}"))?;
    let applied = eggdb::replay_events(&db, events, &path, eggdb::CommitStamp::from_bits(base_stamp), None)
        .map_err(|error| format!("cannot apply {}: {error}", delta.file));
    let closed = db.close().map_err(|error| format!("cannot close the restored copy: {error}"));
    applied?;
    closed
}

/// Makes an archived file read-only and, where the file system and privileges allow, immutable
/// (D1022); returns whether it is immutable.
fn lock_local(path: &Path) -> Result<bool, String> {
    let mut permissions = std::fs::metadata(path).map_err(|error| format!("cannot lock {}: {error}", path.display()))?.permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(path, permissions).map_err(|error| format!("cannot lock {}: {error}", path.display()))?;
    eggdb_platform::set_immutable(path, true).map_err(|error| format!("cannot lock {}: {error}", path.display()))
}

fn unlock_local(path: &Path) -> std::io::Result<()> {
    eggdb_platform::set_immutable(path, false)?;
    let mut permissions = std::fs::metadata(path)?.permissions();
    owner_writable(&mut permissions);
    std::fs::set_permissions(path, permissions)
}

#[cfg(unix)]
fn owner_writable(permissions: &mut std::fs::Permissions) {
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o600);
}

#[cfg(not(unix))]
fn owner_writable(permissions: &mut std::fs::Permissions) {
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
}

/// Records in a restored copy the stamp of the last archived commit it holds, so it can start
/// as a standby fed by the same change archive (D1027).
fn record_standby_position(path: &Path, stamp: u64) -> Result<(), String> {
    let db = eggdb::Database::open(path).map_err(|error| format!("cannot open the restored copy: {error}"))?;
    let recorded = db
        .set_standby_position(eggdb::CommitStamp::from_bits(stamp))
        .map_err(|error| format!("cannot record the restored copy's position: {error}"));
    let closed = db.close().map_err(|error| format!("cannot close the restored copy: {error}"));
    recorded?;
    closed
}

fn append_manifest(directory: &Path, line: &str) -> std::io::Result<()> {
    let mut manifest = std::fs::OpenOptions::new().create(true).append(true).open(directory.join(MANIFEST))?;
    manifest.write_all(line.as_bytes())?;
    manifest.sync_all()
}

/// The files a manifest records as pruned that none of its `entries` names.
fn pruned_files(manifest_text: &str, entries: &[Archived]) -> Vec<String> {
    let mut files: Vec<String> = manifest_text
        .lines()
        .filter_map(|line| json_field(line, "pruned"))
        .filter(|file| !file.contains(['/', '\\']) && !file.starts_with('.') && *file != MANIFEST)
        .filter(|file| entries.iter().all(|entry| entry.file != *file))
        .map(str::to_owned)
        .collect();
    files.sort();
    files.dedup();
    files
}

fn is_kept(entry: &Archived, kept: &[String], now: i64) -> bool {
    let wanted = if entry.differential { entry.base.as_ref().unwrap_or(&entry.file) } else { &entry.file };
    kept.contains(wanted) || entry.locked_until_ms.is_some_and(|until| until > now)
}

fn oldest_kept_stamp(entries: &[Archived], kept: &[String]) -> Option<u64> {
    entries.iter().filter(|entry| kept.contains(&entry.file)).filter_map(|entry| entry.stamp).min()
}

/// What pruning removed, and why it stopped early when it did.
#[derive(Debug, Default)]
struct Pruned {
    removed: Vec<String>,
    failure: Option<String>,
}

fn remove_unlocking(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            unlock_local(path)?;
            std::fs::remove_file(path)
        }
        outcome => outcome,
    }
}

/// Keeps the full copies in `directory` that `retention` keeps and the differential backups
/// taken against them, and removes the rest, then the change archive's segments the oldest kept
/// copy no longer needs. The manifest records a removal before the file goes, so it never names
/// a copy that is gone, and a file an earlier run recorded but could not remove goes now.
fn prune(directory: &Path, retention: &Retention) -> Pruned {
    let mut pruned = Pruned::default();
    pruned.failure = prune_directory(directory, retention, &mut pruned.removed).err().map(|error| error.to_string());
    pruned
}

fn prune_directory(directory: &Path, retention: &Retention, removed: &mut Vec<String>) -> std::io::Result<()> {
    let manifest_text = std::fs::read_to_string(directory.join(MANIFEST))?;
    let entries = parse_manifest(&manifest_text);
    let now = now_ms();
    let kept = retention.kept(&entries, now);
    for file in pruned_files(&manifest_text, &entries) {
        let path = directory.join(&file);
        if std::fs::symlink_metadata(&path).is_ok() {
            remove_unlocking(&path)?;
            removed.push(file);
        }
    }
    for entry in entries.iter().filter(|entry| !is_kept(entry, &kept, now)) {
        let path = directory.join(&entry.file);
        append_manifest(directory, &JsonObject::new().string("pruned", &entry.file).line())?;
        remove_unlocking(&path)?;
        removed.push(entry.file.clone());
    }
    if let Some(oldest_kept) = oldest_kept_stamp(&entries, &kept) {
        removed.extend(prune_change_segments(&directory.join(CHANGES), oldest_kept)?);
    }
    Ok(())
}

fn segment_latest_stamp(path: &Path) -> Option<u64> {
    std::fs::read(path).ok().and_then(|bytes| eggdb::segment_latest_stamp(&bytes))
}

/// Which segments of a change archive, given by name in order with their newest stamps, only
/// hold commits the copy stamped `oldest_kept` already has, leaving the newest of them, which
/// shows where the archive reaches back to.
fn covered_segments(segments: &[(String, Option<u64>)], oldest_kept: u64) -> Vec<String> {
    let covered: Vec<bool> = segments.iter().map(|(_, latest)| latest.is_some_and(|latest| latest <= oldest_kept)).collect();
    let Some(last_covered) = covered.iter().rposition(|covered| *covered) else {
        return Vec::new();
    };
    segments
        .iter()
        .enumerate()
        .take(last_covered)
        .filter(|(index, _)| covered[*index])
        .map(|(_, (name, _))| name.clone())
        .collect()
}

/// [`prune`] for the bucket at `location`: the copies `retention` does not keep (never one still
/// under Object Lock), then the segments of each shipped change archive the oldest kept copy no
/// longer needs (#316). A copy's line under `manifest.d/` goes before the copy does.
fn prune_bucket(location: &impl PrunableObjects, retention: &Retention, url: &str) -> Pruned {
    let mut pruned = Pruned::default();
    pruned.failure = prune_objects(location, retention, url, &mut pruned.removed).err();
    pruned
}

fn prune_objects(location: &impl PrunableObjects, retention: &Retention, url: &str, removed: &mut Vec<String>) -> Result<(), String> {
    let entries = bucket_entries(location, url)?;
    let now = now_ms();
    let kept = retention.kept(&entries, now);
    let mut manifest_text = location.object(MANIFEST)?.unwrap_or_default();
    let held: Vec<String> = location.keys_under("")?.iter().map(|key| location.name_of(key)).collect();
    let mut leaving: Vec<String> = pruned_files(&String::from_utf8_lossy(&manifest_text), &entries)
        .into_iter()
        .filter(|file| held.contains(file))
        .collect();
    let expired: Vec<&Archived> = entries.iter().filter(|entry| !is_kept(entry, &kept, now)).collect();
    if !expired.is_empty() {
        for entry in &expired {
            manifest_text.extend_from_slice(JsonObject::new().string("pruned", &entry.file).line().as_bytes());
        }
        location.store(MANIFEST, &manifest_text)?;
        leaving.extend(expired.iter().map(|entry| entry.file.clone()));
    }
    for file in leaving {
        let locked_line = format!("{LOCKED_MANIFEST}{file}.json");
        if held.contains(&locked_line) {
            location.remove(&locked_line)?;
        }
        location.remove(&file)?;
        removed.push(file);
    }
    let Some(oldest_kept) = oldest_kept_stamp(&entries, &kept) else {
        return Ok(());
    };
    let mut archives: std::collections::BTreeMap<String, Vec<(String, Option<u64>)>> = std::collections::BTreeMap::new();
    for name in held.iter().filter(|name| name.starts_with(eggdb::SHIPPED_CHANGES_PREFIX) && name.ends_with(".eggcl")) {
        let latest = location.object(name)?.and_then(|bytes| eggdb::segment_latest_stamp(&bytes));
        let archive = name.rsplit_once('/').map_or("", |(archive, _)| archive);
        archives.entry(archive.to_owned()).or_default().push((name.clone(), latest));
    }
    for mut segments in archives.into_values() {
        segments.sort();
        for name in covered_segments(&segments, oldest_kept) {
            location.remove(&name)?;
            removed.push(name);
        }
    }
    let restorable: Vec<&Archived> = entries.iter().filter(|entry| is_kept(entry, &kept, now)).collect();
    let still_held = held.iter().filter(|name| name.starts_with(eggdb::SHIPPED_CHANGES_PREFIX) && !removed.contains(name)).cloned().collect();
    prune_followed_archives(location, &restorable, still_held, removed)
}

/// The order an archive's objects go in, so that one removed only in part still reads: its
/// oldest segments first, each one's pieces from the last, and what names the archive at the end.
fn removal_order(name: &str) -> (bool, &str, std::cmp::Reverse<&str>) {
    let file = name.rsplit_once('/').map_or(name, |(_, file)| file);
    match file.split_once(".eggcl") {
        Some((segment, piece)) => (false, segment, std::cmp::Reverse(piece)),
        None => (true, file, std::cmp::Reverse("")),
    }
}

/// Removes each shipped change archive that no restore from the copies in `restorable` needs,
/// because a machine restored from it ships its own since before the oldest of them.
fn prune_followed_archives(location: &impl PrunableObjects, restorable: &[&Archived], held: Vec<String>, removed: &mut Vec<String>) -> Result<(), String> {
    let several = held.iter().map(|name| eggdb::shipped_archive_of(name)).collect::<std::collections::BTreeSet<_>>().len() > 1;
    let Some(stamps) = restorable.iter().map(|entry| entry.stamp).collect::<Option<Vec<u64>>>().filter(|_| several) else {
        return Ok(());
    };
    let since_micros = restorable
        .iter()
        .zip(&stamps)
        .map(|(entry, stamp)| u64::try_from(entry.taken_at_ms).unwrap_or(0).saturating_mul(1000).min(eggdb::CommitStamp::from_bits(*stamp).unix_micros()))
        .min()
        .unwrap_or(0);
    let mut objects = Vec::with_capacity(held.len());
    for name in &held {
        if let Some(bytes) = location.object(name)? {
            objects.push((name.clone(), bytes));
        }
    }
    let archives = eggdb::read_shipped_archives(objects).map_err(|error| format!("cannot gather the shipped change archives: {error}"))?;
    let kept: Vec<eggdb::CommitStamp> = stamps.into_iter().map(eggdb::CommitStamp::from_bits).collect();
    for archive in archives.unneeded(&kept, since_micros) {
        let mut names: Vec<&String> = held.iter().filter(|name| eggdb::shipped_archive_of(name) == archive).collect();
        names.sort_by_key(|name| removal_order(name));
        for name in names {
            location.remove(name)?;
            removed.push(name.clone());
        }
    }
    Ok(())
}

/// Removes the change archive's segments that only hold commits the oldest kept copy already
/// has, keeping the newest of them, which shows where the archive reaches back to.
fn prune_change_segments(changes: &Path, oldest_kept: u64) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(changes) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut segments: Vec<String> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("changes-") && name.ends_with(".eggcl"))
        .collect();
    segments.sort();
    let stamped: Vec<(String, Option<u64>)> = segments.into_iter().map(|name| {
        let latest = segment_latest_stamp(&changes.join(&name));
        (name, latest)
    }).collect();
    let mut removed = Vec::new();
    for name in covered_segments(&stamped, oldest_kept) {
        std::fs::remove_file(changes.join(&name))?;
        removed.push(format!("{CHANGES}/{name}"));
    }
    Ok(removed)
}

#[cfg(test)]
mod restore_under_failures {
    use super::{ArchiveObjects, MANIFEST, restore_from_objects};
    use std::cell::Cell;
    use std::collections::BTreeMap;

    struct FaultyObjects {
        objects: BTreeMap<String, Vec<u8>>,
        state: Cell<u64>,
    }

    impl FaultyObjects {
        fn next(&self) -> u64 {
            let mut state = self.state.get();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.state.set(state);
            state
        }

        fn served(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
            let found = self.objects.get(key).cloned();
            match self.next() % 10 {
                0 => Err("connection reset by peer".to_owned()),
                1 => Ok(found.map(|bytes| bytes[..bytes.len() / 2].to_vec())),
                2 => Ok(found.map(|mut bytes| {
                    let at = (self.next() as usize) % bytes.len().max(1);
                    if let Some(byte) = bytes.get_mut(at) {
                        *byte ^= 0x5a;
                    }
                    bytes
                })),
                3 => Ok(None),
                _ => Ok(found),
            }
        }
    }

    impl ArchiveObjects for FaultyObjects {
        fn object(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
            self.served(name)
        }

        fn object_at(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
            self.served(key)
        }

        fn keys_under(&self, _: &str) -> Result<Vec<String>, String> {
            match self.next() % 10 {
                0 => Err("the listing timed out".to_owned()),
                _ => Ok(Vec::new()),
            }
        }
    }

    fn archived_copy() -> (Vec<u8>, String) {
        let db = eggdb::Database::in_memory().unwrap();
        db.write(|tx| {
            for index in 0..300u32 {
                tx.put(index.to_be_bytes(), vec![index as u8; 64])?;
            }
            Ok(())
        })
        .unwrap();
        let (bytes, _) = db.backup_to_bytes().unwrap();
        let sha256: String = eggdb_crypto::sha256(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
        (bytes, sha256)
    }

    #[test]
    fn a_restore_under_failures_gives_the_whole_copy_or_no_file() {
        let (bytes, sha256) = archived_copy();
        let manifest = format!("{{\"file\":\"db-1.eggdb\",\"taken_at_ms\":1000,\"sha256\":\"{sha256}\"}}\n");
        let objects = BTreeMap::from([
            (MANIFEST.to_owned(), manifest.into_bytes()),
            ("db-1.eggdb".to_owned(), bytes.clone()),
        ]);
        let directory = std::env::temp_dir().join(format!("eggdb-restore-faults-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut restored = 0;
        for seed in 1..=200u64 {
            let faulty = FaultyObjects { objects: objects.clone(), state: Cell::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1) };
            let target = directory.join(format!("restored-{seed}.eggdb"));
            match restore_from_objects(&faulty, "s3://test/archive", None, &target, None) {
                Ok((file, taken_at_ms, _)) => {
                    assert_eq!((file.as_str(), taken_at_ms), ("db-1.eggdb", 1000));
                    assert_eq!(std::fs::read(&target).unwrap(), bytes, "seed {seed}");
                    let copy = eggdb::Database::open_with(&target, eggdb::Options::new().read_only(true)).unwrap();
                    assert_eq!(copy.check().unwrap().entries, 300, "seed {seed}");
                    restored += 1;
                }
                Err(message) => {
                    assert!(!target.exists(), "seed {seed} failed with {message} but left {}", target.display());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&directory);
        assert!(restored > 20, "only {restored} of 200 restores got through");
        assert!(restored < 200, "no failure was ever injected");
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_time, rfc3339};

    #[test]
    fn times_read_and_write_as_rfc_3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            parse_time("2026-10-31T12:30:15.250Z"),
            Some(1_793_449_815_250)
        );
        assert_eq!(rfc3339(1_793_449_815_250), "2026-10-31T12:30:15.250Z");
        assert_eq!(
            parse_time("2026-10-31T14:30:15.25+02:00"),
            Some(1_793_449_815_250)
        );
        assert_eq!(parse_time("1970-01-02"), Some(86_400_000));
        for bad in [
            "",
            "2026-13-01",
            "2026-10-31T25:00Z",
            "yesterday",
            "2026-10-31T12:00+2",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }
}

#[cfg(test)]
mod shipped_machines {
    use super::{ArchiveObjects, LOCKED_MANIFEST, MANIFEST, PrunableObjects, Retention, prune_bucket, restore_shipped, shipped_archive_directory};
    use eggdb::page_store::{MemoryObjects, ObjectStore};
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::Arc;

    const URL: &str = "s3://test/archive";

    #[derive(Default)]
    struct TestBucket {
        objects: Arc<MemoryObjects>,
        removals_left: Cell<Option<usize>>,
    }

    impl ArchiveObjects for TestBucket {
        fn object(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
            self.objects.get(name)
        }

        fn object_at(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
            self.objects.get(key)
        }

        fn keys_under(&self, name: &str) -> Result<Vec<String>, String> {
            Ok(self.objects.names().into_iter().filter(|key| key.starts_with(name)).collect())
        }
    }

    impl PrunableObjects for TestBucket {
        fn name_of(&self, key: &str) -> String {
            key.to_owned()
        }

        fn store(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
            self.objects.put(name, bytes)
        }

        fn remove(&self, name: &str) -> Result<(), String> {
            if let Some(left) = self.removals_left.get() {
                self.removals_left.set(Some(left.checked_sub(1).ok_or("connection reset by peer")?));
            }
            self.objects.delete(name)
        }
    }

    impl TestBucket {
        fn serve(&self, file: &Path, keys: &[&str], copied: bool) {
            let options = eggdb::Options::new().archive_changes_to(shipped_archive_directory(file)).ship_changes_to(self.objects.clone());
            let db = eggdb::Database::open_with(file, options).unwrap();
            for key in keys {
                db.put(*key, "value").unwrap();
            }
            if copied {
                let (bytes, report) = db.backup_to_bytes().unwrap();
                self.add_copy(&bytes, report.stamp.bits());
            }
            db.close().unwrap();
        }

        fn add_copy(&self, bytes: &[u8], stamp: u64) {
            let mut manifest = self.objects.get(MANIFEST).unwrap().unwrap_or_default();
            let taken = manifest.iter().filter(|byte| **byte == b'\n').count() + 1;
            let name = format!("db-{taken}.eggdb");
            let taken_at_ms = super::now_ms() + i64::try_from(taken).unwrap();
            let sha256 = super::hex_of(&eggdb_crypto::sha256(bytes));
            manifest.extend_from_slice(format!("{{\"file\":\"{name}\",\"taken_at_ms\":{taken_at_ms},\"sha256\":\"{sha256}\",\"stamp\":{stamp}}}\n").as_bytes());
            self.objects.put(&name, bytes).unwrap();
            self.objects.put(MANIFEST, &manifest).unwrap();
        }
    }

    fn holds(file: &Path, key: &str) -> bool {
        eggdb::Database::open_with(file, eggdb::Options::new().read_only(true)).unwrap().get(key).unwrap().is_some()
    }

    #[test]
    fn a_second_restore_brings_back_what_both_machines_shipped() {
        let directory = std::env::temp_dir().join(format!("eggdb-two-machines-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let bucket = TestBucket::default();
        bucket.serve(&directory.join("first.eggdb"), &["copied"], true);
        bucket.serve(&directory.join("first.eggdb"), &["shipped by the first"], false);
        let second = directory.join("second.eggdb");
        assert_eq!(restore_shipped(&bucket, URL, None, &second).unwrap().2, 1);
        bucket.serve(&second, &["shipped by the second", "and again"], false);
        let third = directory.join("third.eggdb");
        assert_eq!(restore_shipped(&bucket, URL, None, &third).unwrap().2, 3);
        for key in ["copied", "shipped by the first", "shipped by the second", "and again"] {
            assert!(holds(&third, key), "{key} is missing");
        }
        bucket.serve(&third, &["shipped by the third"], true);
        let fourth = directory.join("fourth.eggdb");
        assert_eq!(restore_shipped(&bucket, URL, None, &fourth).unwrap().0, "db-2.eggdb");
        assert!(holds(&fourth, "shipped by the third"));
        let _ = std::fs::remove_dir_all(&directory);
    }

    fn shipped_objects(bucket: &TestBucket, archive: &str) -> usize {
        bucket.objects.names().iter().filter(|name| eggdb::shipped_archive_of(name) == archive).count()
    }

    fn archives(bucket: &TestBucket) -> Vec<String> {
        let mut found: Vec<String> = bucket
            .objects
            .names()
            .iter()
            .filter(|name| name.starts_with(eggdb::SHIPPED_CHANGES_PREFIX))
            .map(|name| eggdb::shipped_archive_of(name).to_owned())
            .collect();
        found.sort();
        found.dedup();
        found
    }

    #[test]
    fn a_replaced_machines_archive_goes_once_every_kept_copy_is_from_the_machine_after_it() {
        let directory = std::env::temp_dir().join(format!("eggdb-followed-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let bucket = TestBucket::default();
        let first = directory.join("first.eggdb");
        bucket.serve(&first, &["copied"], true);
        bucket.serve(&first, &["shipped by the first"], false);
        let second = directory.join("second.eggdb");
        restore_shipped(&bucket, URL, None, &second).unwrap();
        bucket.serve(&second, &["shipped by the second"], true);
        bucket.serve(&second, &["and again"], false);
        let [replaced, running] = archives(&bucket).try_into().unwrap();
        let both = prune_bucket(&bucket, &Retention { count: Some(2), days: None }, URL);
        assert_eq!(both.failure, None);
        assert!(shipped_objects(&bucket, &replaced) > 1, "the first copy still needs its archive");
        let newest_only = Retention { count: Some(1), days: None };
        let restores = |name: &str| {
            let restored = directory.join(name);
            restore_shipped(&bucket, URL, None, &restored).unwrap();
            for key in ["copied", "shipped by the first", "shipped by the second", "and again"] {
                assert!(holds(&restored, key), "{key} is missing from {name}");
            }
        };
        for allowed in 1.. {
            bucket.removals_left.set(Some(allowed));
            let pruned = prune_bucket(&bucket, &newest_only, URL);
            restores(&format!("after-{allowed}.eggdb"));
            if pruned.failure.is_none() {
                break;
            }
            assert!(allowed < 100, "{:?}", pruned.failure);
        }
        assert_eq!((shipped_objects(&bucket, &replaced), archives(&bucket)), (0, vec![running]));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_archive_goes_with_its_name_last_and_each_segments_pieces_from_the_end() {
        let mut names = [
            "changes/a-1/archive.txt",
            "changes/a-1/changes-0002.eggcl.0000",
            "changes/a-1/changes-0002.eggcl.0010",
            "changes/a-1/changes-0002.eggcl",
            "changes/a-1/changes-0001.eggcl",
        ];
        names.sort_by_key(|name| super::removal_order(name));
        assert_eq!(
            names,
            [
                "changes/a-1/changes-0001.eggcl",
                "changes/a-1/changes-0002.eggcl.0010",
                "changes/a-1/changes-0002.eggcl.0000",
                "changes/a-1/changes-0002.eggcl",
                "changes/a-1/archive.txt",
            ]
        );
    }

    #[test]
    fn a_restore_refuses_when_the_newest_archive_starts_after_every_copy() {
        let directory = std::env::temp_dir().join(format!("eggdb-lost-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let bucket = TestBucket::default();
        let file = directory.join("first.eggdb");
        bucket.serve(&file, &["copied"], true);
        bucket.serve(&file, &["later"], false);
        std::fs::rename(shipped_archive_directory(&file), directory.join("lost")).unwrap();
        bucket.serve(&file, &["after the loss"], false);
        let restored = directory.join("restored.eggdb");
        let refused = restore_shipped(&bucket, URL, None, &restored).unwrap_err();
        assert!(refused.contains("commits would be missing"), "{refused}");
        assert!(!restored.exists());
        bucket.serve(&file, &[], true);
        restore_shipped(&bucket, URL, None, &restored).unwrap();
        assert!(holds(&restored, "later") && holds(&restored, "after the loss"));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_copy_an_earlier_run_recorded_as_pruned_goes_with_the_next_one() {
        let directory = std::env::temp_dir().join(format!("eggdb-prune-leftover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let mut manifest = String::new();
        for taken in 1..=3 {
            std::fs::write(directory.join(format!("db-{taken}.eggdb")), "copy").unwrap();
            manifest.push_str(&format!("{{\"file\":\"db-{taken}.eggdb\",\"taken_at_ms\":{taken},\"sha256\":\"00\",\"stamp\":{taken}}}\n"));
        }
        manifest.push_str("{\"pruned\":\"db-1.eggdb\"}\n");
        std::fs::write(directory.join(MANIFEST), manifest).unwrap();
        let pruned = super::prune(&directory, &Retention { count: Some(1), days: None });
        assert_eq!((pruned.removed, pruned.failure), (vec!["db-1.eggdb".to_owned(), "db-2.eggdb".to_owned()], None));
        assert!(directory.join("db-3.eggdb").exists() && !directory.join("db-1.eggdb").exists());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn pruning_that_stops_halfway_never_lists_a_copy_that_is_gone() {
        let bucket = TestBucket::default();
        for copy in 1..=4u8 {
            bucket.add_copy(&[copy], u64::from(copy));
        }
        let locked = r#"{"file":"db-1.eggdb","taken_at_ms":1,"sha256":"00","stamp":1,"locked_until":"2020-01-01T00:00:00Z"}"#;
        bucket.objects.put(&format!("{LOCKED_MANIFEST}db-1.eggdb.json"), locked.as_bytes()).unwrap();
        let retention = Retention { count: Some(1), days: None };
        for allowed in [0, 1, 2] {
            bucket.removals_left.set(Some(allowed));
            assert!(prune_bucket(&bucket, &retention, URL).failure.is_some());
            for entry in super::bucket_entries(&bucket, URL).unwrap() {
                assert!(bucket.objects.get(&entry.file).unwrap().is_some(), "{} is listed but gone", entry.file);
            }
        }
        bucket.removals_left.set(None);
        assert!(prune_bucket(&bucket, &retention, URL).failure.is_none());
        assert_eq!(bucket.objects.names(), ["db-4.eggdb", MANIFEST]);
    }
}
