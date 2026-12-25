//! A connection's whole database: as bytes, copied into another, its write-ahead log, and
//! snapshots of it.

use crate::abi::{bytes_in, c_api, live, put};
use crate::codes::*;
use crate::connection::{Sqlite3, enter};
use crate::memory::{copy_with_zeros, free};
use crate::value::Datum;
use eggdb::{Database, ErrorKind, Options, SQL_COLLECTION};
use std::ffi::{c_char, c_int, c_uint};
use std::sync::Arc;

/// An online backup in progress, `sqlite3_backup`.
#[derive(Debug)]
pub struct Sqlite3Backup {
    destination: *mut Sqlite3,
    source: *mut Sqlite3,
    from: Arc<Database>,
    page_count: c_int,
    is_done: std::cell::Cell<bool>,
    code: std::cell::Cell<c_int>,
}

/// Makes `target` hold what `source` does and nothing else.
pub(crate) fn copy_everything(source: &Database, target: &Database) -> eggdb::Result<()> {
    let read = source.begin_read()?;
    let mut write = target.begin_write()?;
    let old: Vec<Vec<u8>> = write
        .scan(..)
        .map(|entry| entry.map(|(key, _)| key))
        .collect::<eggdb::Result<_>>()?;
    for key in old {
        write.delete(&key)?;
    }
    for name in write.collection_names()? {
        if name != SQL_COLLECTION {
            write.drop_collection(&name)?;
        }
    }
    for entry in read.scan(..) {
        let (key, value) = entry?;
        write.put(&key, &value)?;
    }
    for name in read.collection_names()? {
        if name == SQL_COLLECTION {
            continue;
        }
        write.create_collection(&name)?;
        let from = read.collection(&name)?;
        let entries: Vec<(Vec<u8>, Vec<u8>)> = from.scan(..).collect::<eggdb::Result<_>>()?;
        let mut collection = write.collection(&name)?;
        for (key, value) in entries {
            collection.put(&key, &value)?;
        }
    }
    write.commit()?;
    Ok(())
}

fn code_of(error: &eggdb::Error) -> c_int {
    match error.kind() {
        ErrorKind::WriterActive | ErrorKind::Locked => SQLITE_BUSY,
        ErrorKind::ReadOnly => SQLITE_READONLY,
        ErrorKind::Corrupt => SQLITE_CORRUPT,
        ErrorKind::NotADatabase => SQLITE_NOTADB,
        ErrorKind::DatabaseFull => SQLITE_FULL,
        ErrorKind::Io => SQLITE_IOERR,
        _ => SQLITE_ERROR,
    }
}

/// How long the write-ahead log is, for a database that keeps one.
pub(crate) fn log_pages(connection: &Sqlite3) -> Option<c_int> {
    let database = Arc::clone(&connection.engine().database);
    if !database.is_sqlite_file() {
        let stats = database.stats().ok()?;
        let pages = stats
            .log_bytes_since_checkpoint
            .div_ceil(stats.page_size as u64);
        return c_int::try_from(pages).ok();
    }
    let rows = connection.rows("PRAGMA wal_checkpoint(NOOP)", &[]).ok()?;
    let pages = rows.first()?.get(1)?.integer();
    c_int::try_from(pages).ok().filter(|pages| *pages >= 0)
}

fn checkpoint(
    db: *mut Sqlite3,
    schema: *const c_char,
    mode: c_int,
    log: *mut c_int,
    copied: *mut c_int,
) -> c_int {
    put!(log, -1);
    put!(copied, -1);
    let connection = enter!(db, SQLITE_MISUSE);
    let mode = match mode {
        SQLITE_CHECKPOINT_NOOP => "NOOP",
        SQLITE_CHECKPOINT_PASSIVE => "PASSIVE",
        SQLITE_CHECKPOINT_FULL => "FULL",
        SQLITE_CHECKPOINT_RESTART => "RESTART",
        SQLITE_CHECKPOINT_TRUNCATE => "TRUNCATE",
        _ => return SQLITE_MISUSE,
    };
    if !connection.is_main(schema) {
        return connection.record(SQLITE_ERROR, "unknown database");
    }
    let rows = match connection.rows(&format!("PRAGMA wal_checkpoint({mode})"), &[]) {
        Ok(rows) => rows,
        Err(code) => return code,
    };
    let database = Arc::clone(&connection.engine().database);
    if !database.is_sqlite_file()
        && mode != "NOOP"
        && let Err(error) = database.checkpoint()
    {
        return connection.record(code_of(&error), &error.to_string());
    }
    let number = |at: usize| {
        rows.first()
            .and_then(|row| row.get(at))
            .map_or(0, |datum| datum.integer() as c_int)
    };
    put!(log, number(1));
    put!(copied, number(2));
    if number(0) != 0 {
        return connection.fail(SQLITE_BUSY);
    }
    connection.succeeded()
}

/// A state of the database a program may read again while it is the last one,
/// `sqlite3_snapshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Sqlite3Snapshot {
    stamp: eggdb::CommitStamp,
}

fn snapshot_of(connection: &Sqlite3) -> Option<Sqlite3Snapshot> {
    let stats = connection.engine().database.stats().ok()?;
    Some(Sqlite3Snapshot {
        stamp: stats.last_commit,
    })
}

c_api! {
    /// Starts copying the database `source` has open into the one `destination` has open, each
    /// named `main`. NULL, with the error on `destination`, when they are the same connection or
    /// a name is another.
    fn sqlite3_backup_init(
        destination: *mut Sqlite3,
        destination_name: *const c_char,
        source: *mut Sqlite3,
        source_name: *const c_char,
    ) -> *mut Sqlite3Backup {
        let to = enter!(destination, std::ptr::null_mut());
        if std::ptr::eq(destination, source) {
            to.record(SQLITE_ERROR, "source and destination must be distinct");
            return std::ptr::null_mut();
        }
        let from = enter!(source, std::ptr::null_mut());
        if !to.is_main(destination_name) || !from.is_main(source_name) {
            to.record(SQLITE_ERROR, "unknown database; only main can be backed up");
            return std::ptr::null_mut();
        }
        if !to.is_autocommit() {
            to.record(SQLITE_ERROR, "destination database is in use");
            return std::ptr::null_mut();
        }
        let database = Arc::clone(&from.engine().database);
        let page_count = database
            .stats()
            .map_or(0, |stats| c_int::try_from(stats.page_count).unwrap_or(c_int::MAX));
        to.users.set(to.users.get() + 1);
        from.users.set(from.users.get() + 1);
        to.succeeded();
        Box::into_raw(Box::new(Sqlite3Backup {
            destination,
            source,
            from: database,
            page_count,
            is_done: std::cell::Cell::new(false),
            code: std::cell::Cell::new(SQLITE_OK),
        }))
    }

    /// Copies the source into the destination, all of it in one transaction whatever `pages`
    /// asks for, so the first step answers `SQLITE_DONE`; `SQLITE_BUSY` while another connection
    /// writes to the destination, after which it may be stepped again.
    fn sqlite3_backup_step(backup: *mut Sqlite3Backup, pages: c_int) -> c_int {
        let Some(backup) = live!(backup) else {
            return SQLITE_MISUSE;
        };
        let to = enter!(backup.destination, SQLITE_MISUSE);
        if backup.is_done.get() {
            return SQLITE_DONE;
        }
        if pages == 0 {
            return SQLITE_OK;
        }
        let target = Arc::clone(&to.engine().database);
        match copy_everything(&backup.from, &target) {
            Ok(()) => {
                backup.is_done.set(true);
                backup.code.set(SQLITE_OK);
                to.version.set(to.version.get() + 1);
                SQLITE_DONE
            }
            Err(error) => {
                let code = code_of(&error);
                if code != SQLITE_BUSY {
                    backup.code.set(code);
                }
                to.record(code, &error.to_string())
            }
        }
    }

    /// Ends the backup and frees it; answers the error of a step that failed, else `SQLITE_OK`.
    fn sqlite3_backup_finish(backup: *mut Sqlite3Backup) -> c_int {
        if backup.is_null() {
            return SQLITE_OK;
        }
        // SAFETY: the caller hands back a backup of sqlite3_backup_init, used no more.
        let backup = unsafe { Box::from_raw(backup) };
        for db in [backup.destination, backup.source] {
            let connection = enter!(db, SQLITE_MISUSE);
            connection.users.set(connection.users.get().saturating_sub(1));
            crate::blob::end_use(connection);
        }
        backup.code.get()
    }

    /// The pages left to copy: 0 once the backup is done, else the source's page count.
    fn sqlite3_backup_remaining(backup: *mut Sqlite3Backup) -> c_int {
        live!(backup).map_or(0, |backup| match backup.is_done.get() {
            true => 0,
            false => backup.page_count,
        })
    }

    /// The source's page count when the backup began.
    fn sqlite3_backup_pagecount(backup: *mut Sqlite3Backup) -> c_int {
        live!(backup).map_or(0, |backup| backup.page_count)
    }

    /// The connection's main database as the bytes of an SQLite file, in memory to free with
    /// `sqlite3_free`. With `SQLITE_SERIALIZE_NOCOPY` it only tells the size, since the database
    /// is not kept as one piece of memory.
    fn sqlite3_serialize(
        db: *mut Sqlite3,
        schema: *const c_char,
        size: *mut i64,
        flags: c_uint,
    ) -> *mut u8 {
        put!(size, -1);
        let connection = enter!(db, std::ptr::null_mut());
        if !connection.is_main(schema) {
            connection.record(SQLITE_ERROR, "unknown database");
            return std::ptr::null_mut();
        }
        if connection.flush_blobs().is_err() {
            return std::ptr::null_mut();
        }
        let image = match connection.engine().database.sqlite_image() {
            Ok(image) => image,
            Err(error) => {
                connection.record(code_of(&error), &error.to_string());
                return std::ptr::null_mut();
            }
        };
        put!(size, image.len() as i64);
        connection.succeeded();
        if flags & SQLITE_SERIALIZE_NOCOPY as c_uint != 0 {
            return std::ptr::null_mut();
        }
        copy_with_zeros(&image, 0).cast()
    }

    /// Makes the connection's main database the one in `bytes`, those of an SQLite file, kept in
    /// memory from then on. The bytes are copied, and freed at once with
    /// `SQLITE_DESERIALIZE_FREEONCLOSE`.
    fn sqlite3_deserialize(
        db: *mut Sqlite3,
        schema: *const c_char,
        bytes: *mut u8,
        length: i64,
        _room: i64,
        flags: c_uint,
    ) -> c_int {
        let has = |flag: c_int| flags & flag as c_uint != 0;
        let copy = bytes_in!(bytes, length.max(0)).unwrap_or_default().to_vec();
        if has(SQLITE_DESERIALIZE_FREEONCLOSE) {
            // SAFETY: with this flag the caller hands over memory of this library.
            unsafe { free(bytes.cast()) };
        }
        let connection = enter!(db, SQLITE_MISUSE);
        if !connection.is_main(schema) {
            return connection.record(SQLITE_ERROR, "unknown database");
        }
        if !connection.is_autocommit() {
            return connection.fail(SQLITE_BUSY);
        }
        let options = Options::new().read_only(has(SQLITE_DESERIALIZE_READONLY));
        let database = match Database::from_sqlite_image(copy, options) {
            Ok(database) => database,
            Err(error) => return connection.record(code_of(&error), &error.to_string()),
        };
        if !connection.replace_database(Arc::new(database)) {
            return connection.fail(SQLITE_BUSY);
        }
        connection.version.set(connection.version.get() + 1);
        connection.succeeded()
    }

    /// Moves the write-ahead log into the database as `mode` says, and tells how many pages the
    /// log has and how many of them were moved; -1 for a database without a log.
    fn sqlite3_wal_checkpoint_v2(
        db: *mut Sqlite3,
        schema: *const c_char,
        mode: c_int,
        log: *mut c_int,
        copied: *mut c_int,
    ) -> c_int {
        checkpoint(db, schema, mode, log, copied)
    }

    /// Moves what it can of the write-ahead log into the database.
    fn sqlite3_wal_checkpoint(db: *mut Sqlite3, schema: *const c_char) -> c_int {
        let nowhere = std::ptr::null_mut();
        checkpoint(db, schema, SQLITE_CHECKPOINT_PASSIVE, nowhere, nowhere)
    }

    /// Has the log moved into the database once it has `pages` pages; 0 never.
    fn sqlite3_wal_autocheckpoint(db: *mut Sqlite3, pages: c_int) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let sql = format!("PRAGMA wal_autocheckpoint = {}", pages.max(0));
        connection.rows(&sql, &[]).err().unwrap_or(SQLITE_OK)
    }

    /// Names the state of the database the connection's open transaction reads.
    fn sqlite3_snapshot_get(
        db: *mut Sqlite3,
        schema: *const c_char,
        answer: *mut *mut Sqlite3Snapshot,
    ) -> c_int {
        put!(answer, std::ptr::null_mut());
        let connection = enter!(db, SQLITE_MISUSE);
        if connection.is_autocommit() || !connection.is_main(schema) {
            return connection.fail(SQLITE_ERROR);
        }
        match snapshot_of(&connection) {
            Some(snapshot) => {
                put!(answer, Box::into_raw(Box::new(snapshot)));
                connection.succeeded()
            }
            None => connection.fail(SQLITE_ERROR),
        }
    }

    /// Has the connection's open transaction read the state a snapshot names;
    /// `SQLITE_ERROR_SNAPSHOT` once a later commit has taken its place.
    fn sqlite3_snapshot_open(
        db: *mut Sqlite3,
        schema: *const c_char,
        snapshot: *mut Sqlite3Snapshot,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let Some(snapshot) = live!(snapshot) else {
            return connection.fail(SQLITE_MISUSE);
        };
        if connection.is_autocommit() || !connection.is_main(schema) {
            return connection.fail(SQLITE_ERROR);
        }
        if snapshot_of(&connection) != Some(*snapshot) {
            return connection.fail(SQLITE_ERROR_SNAPSHOT);
        }
        connection.succeeded()
    }

    /// Frees a snapshot.
    fn sqlite3_snapshot_free(snapshot: *mut Sqlite3Snapshot) {
        if !snapshot.is_null() {
            // SAFETY: the caller hands back a snapshot of sqlite3_snapshot_get, used no more.
            drop(unsafe { Box::from_raw(snapshot) });
        }
    }

    /// Which of two snapshots of one database is older: below 0 the first, above 0 the second.
    fn sqlite3_snapshot_cmp(first: *mut Sqlite3Snapshot, second: *mut Sqlite3Snapshot) -> c_int {
        match (live!(first), live!(second)) {
            (Some(first), Some(second)) => first.cmp(second) as c_int,
            _ => 0,
        }
    }

    /// Would make the snapshots in a log known again; every commit is known here already.
    fn sqlite3_snapshot_recover(db: *mut Sqlite3, _schema: *const c_char) -> c_int {
        enter!(db, SQLITE_MISUSE).succeeded()
    }

    /// Writes changed pages to the disk early; each commit writes its own.
    fn sqlite3_db_cacheflush(db: *mut Sqlite3) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.flush_blobs().err().unwrap_or(SQLITE_OK)
    }

    /// Gives back memory the connection does not need; its caches keep to their own size.
    fn sqlite3_db_release_memory(db: *mut Sqlite3) -> c_int {
        let _held = enter!(db, SQLITE_MISUSE);
        SQLITE_OK
    }
}

/// Empties the connection's database, as `SQLITE_DBCONFIG_RESET_DATABASE` and a `VACUUM` do.
pub(crate) fn empty(connection: &Sqlite3) -> Result<(), c_int> {
    let target = Arc::clone(&connection.engine().database);
    let emptied = Database::in_memory().and_then(|nothing| copy_everything(&nothing, &target));
    emptied.map_err(|error| connection.record(code_of(&error), &error.to_string()))
}

/// A number the connection's database keeps, by its pragma.
pub(crate) fn pragma_number(connection: &Sqlite3, name: &str) -> Option<i64> {
    let rows = connection.rows(&format!("PRAGMA {name}"), &[]).ok()?;
    rows.first()?.first().map(Datum::integer)
}
