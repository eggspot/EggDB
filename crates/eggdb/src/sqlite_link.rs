//! A database whose tables live in an SQLite file. [`Database::open_with`](crate::Database)
//! reads the file into memory, and every commit goes into the file's own b-trees through
//! SQLite's rollback journal or write-ahead log before it counts, so SQLite's programs and
//! EggDB can use the file at the same time. A commit another program made is read when the
//! next transaction begins.

use crate::database::Database;
use crate::error::{Error, ErrorKind, Result};
use crate::options::{Durability, Options};
use crate::transaction::WriteTransaction;
use eggdb_platform::FileIdentity;
use eggdb_sql::{ChangedEntries, SqlError, SqlResult, SqlState};
use eggdb_sqlite_format::{
    AutoVacuum, FileShape, FileVersion, OpenSettings, OperatingSystemFiles, SqliteDatabase,
    SqliteFormatError,
};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const FIRST_PAUSE: Duration = Duration::from_millis(1);
const LONGEST_PAUSE: Duration = Duration::from_millis(50);

#[derive(Debug)]
struct LinkedFile {
    database: SqliteDatabase,
    known: Option<FileVersion>,
}

/// The SQLite file a database's tables live in.
#[derive(Debug)]
pub(crate) struct SqliteLink {
    file: Mutex<Option<LinkedFile>>,
    warnings: Mutex<Vec<String>>,
    timeout: Duration,
    identity: Option<FileIdentity>,
}

/// The SQLite files this program has open: a second handle on one would drop the first one's
/// locks when it closes.
static OPEN_HERE: Mutex<Vec<FileIdentity>> = Mutex::new(Vec::new());

fn open_here() -> MutexGuard<'static, Vec<FileIdentity>> {
    OPEN_HERE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fails when this program has the SQLite file at `path` open already.
pub(crate) fn refuse_second_handle(path: &Path) -> Result<()> {
    if open_here().is_empty() {
        return Ok(());
    }
    match eggdb_platform::file_identity_at(path) {
        Ok(identity) if open_here().contains(&identity) => Err(Error::new(
            ErrorKind::Locked,
            "this program has the SQLite file open already; use that database from every thread",
        )),
        _ => Ok(()),
    }
}

impl Drop for SqliteLink {
    fn drop(&mut self) {
        *self.slot() = None;
        let mut open = open_here();
        if let Some(at) = open
            .iter()
            .position(|identity| Some(*identity) == self.identity)
        {
            open.swap_remove(at);
        }
    }
}

/// Whether the file at `path` starts as an SQLite file does.
pub(crate) fn is_sqlite_file(path: &Path) -> bool {
    let mut start = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok_and(|()| eggdb_sqlite_format::is_sqlite(&start))
}

fn format_error(error: SqliteFormatError) -> Error {
    let kind = match &error {
        SqliteFormatError::Busy => ErrorKind::Locked,
        SqliteFormatError::ReadOnly => ErrorKind::ReadOnly,
        SqliteFormatError::Damaged(_) => ErrorKind::Corrupt,
        SqliteFormatError::NotSqlite => ErrorKind::NotADatabase,
        SqliteFormatError::Unsupported(_) => ErrorKind::Incompatible,
        SqliteFormatError::Io(_) => ErrorKind::Io,
    };
    Error::new(kind, error.to_string())
}

fn sql_error(error: &SqlError) -> Error {
    let kind = match error.state() {
        SqlState::LOCK_NOT_AVAILABLE => ErrorKind::Locked,
        SqlState::READ_ONLY_SQL_TRANSACTION => ErrorKind::ReadOnly,
        SqlState::DATA_CORRUPTED => ErrorKind::Corrupt,
        SqlState::IO_ERROR => ErrorKind::Io,
        _ => ErrorKind::Other,
    };
    Error::new(kind, error.message().to_owned())
}

/// Tries `step` again while another program holds the file, for at most `timeout`.
fn while_busy<T>(
    timeout: Duration,
    mut step: impl FnMut() -> std::result::Result<T, SqliteFormatError>,
) -> Result<T> {
    let began = Instant::now();
    let mut pause = FIRST_PAUSE;
    loop {
        match step() {
            Err(SqliteFormatError::Busy) if began.elapsed() < timeout => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
            other => return other.map_err(format_error),
        }
    }
}

impl SqliteLink {
    fn slot(&self) -> MutexGuard<'_, Option<LinkedFile>> {
        self.file.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Option<LinkedFile> {
        self.slot().take()
    }

    fn give_back(&self, mut file: LinkedFile) {
        let _ = file.database.end();
        *self.slot() = Some(file);
    }

    /// The bytes of the whole file as its last commit left it.
    pub(crate) fn serialized(&self) -> Result<Vec<u8>> {
        let Some(mut file) = self.take() else {
            return Err(Error::new(
                ErrorKind::Locked,
                "a transaction is using the SQLite file",
            ));
        };
        let bytes = while_busy(self.timeout, || file.database.begin_read())
            .and_then(|_| file.database.serialized().map_err(format_error));
        self.give_back(file);
        bytes
    }

    /// What of the file EggDB left out when it last read it, a line for each statement or row.
    pub(crate) fn warnings(&self) -> Vec<String> {
        self.warnings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Reads the file again when another program committed to it since. While a transaction of
    /// this program holds the file nothing else can.
    pub(crate) fn refresh(&self, database: &Database) -> Result<()> {
        let Some(mut file) = self.take() else {
            return Ok(());
        };
        let outcome = self.refresh_file(database, &mut file);
        self.give_back(file);
        outcome
    }

    fn refresh_file(&self, database: &Database, file: &mut LinkedFile) -> Result<()> {
        let version = while_busy(self.timeout, || file.database.begin_read())?;
        self.follow(database, file, version)
    }

    fn follow(
        &self,
        database: &Database,
        file: &mut LinkedFile,
        version: FileVersion,
    ) -> Result<()> {
        if file.known == Some(version) {
            return Ok(());
        }
        file.known = None;
        let mut transaction = database.begin_unlinked_write(self.timeout)?;
        transaction.erase_sql()?;
        let warnings = transaction
            .with_sql_store(|store| eggdb_sql::read_sqlite_file(store, &mut file.database))
            .map_err(|error| sql_error(&error))?;
        transaction.commit()?;
        file.known = Some(version);
        *self.warnings.lock().unwrap_or_else(PoisonError::into_inner) = warnings;
        Ok(())
    }

    /// Takes the file for a write transaction: no other program writes to it until the
    /// transaction ends.
    pub(crate) fn begin_write<'db>(
        &'db self,
        database: &'db Database,
        timeout: Duration,
    ) -> Result<FileTransaction<'db>> {
        let mut file = loop {
            match self.take() {
                Some(file) => break file,
                None => {
                    drop(database.writer_turn(timeout)?);
                    std::thread::yield_now();
                }
            }
        };
        let begun = while_busy(timeout, || file.database.begin_write())
            .and_then(|version| self.follow(database, &mut file, version));
        match begun {
            Ok(()) => Ok(FileTransaction {
                link: self,
                file: Some(file),
                changed: ChangedEntries::new(),
                timeout,
            }),
            Err(error) => {
                self.give_back(file);
                Err(error)
            }
        }
    }
}

impl eggdb_sql::SqliteFileControl for SqliteLink {
    fn with_file(
        &self,
        work: &mut dyn FnMut(&mut SqliteDatabase) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let Some(mut file) = self.take() else {
            return Err(SqlError::store(
                eggdb_sql::StoreFailure::Busy,
                "a transaction is using the SQLite file",
            )
            .with_sqlite_code(5));
        };
        let before = file.known;
        let version = |database: &mut SqliteDatabase| {
            let version = database.begin_read();
            let _ = database.end();
            version.ok()
        };
        let was_current = before.is_some() && version(&mut file.database) == before;
        let outcome = work(&mut file.database);
        let _ = file.database.end();
        file.known = if was_current {
            version(&mut file.database)
        } else {
            None
        };
        self.give_back(file);
        outcome
    }
}

/// The write transaction on the SQLite file that goes with a write transaction in memory, and
/// what the latter changed.
#[derive(Debug)]
pub(crate) struct FileTransaction<'db> {
    link: &'db SqliteLink,
    file: Option<LinkedFile>,
    changed: ChangedEntries,
    timeout: Duration,
}

impl FileTransaction<'_> {
    pub(crate) fn knows(&self, key: &[u8]) -> bool {
        self.changed.contains_key(key)
    }

    pub(crate) fn note(&mut self, key: &[u8], before: Option<Vec<u8>>) {
        self.changed.insert(key.to_vec(), before);
    }

    /// Commits the changes into the file.
    pub(crate) fn commit(mut self, transaction: &WriteTransaction<'_>) -> Result<()> {
        if self.changed.is_empty() {
            return Ok(());
        }
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        let view = crate::sql::WriterView(transaction);
        eggdb_sql::write_sqlite_file(&view, &self.changed, &mut file.database)
            .map_err(|error| sql_error(&error))?;
        if file.database.auto_vacuum().map_err(format_error)? == AutoVacuum::Full {
            file.database
                .give_back_free_pages(None)
                .map_err(format_error)?;
            file.database.follow_moved_roots().map_err(format_error)?;
        }
        let database = &mut file.database;
        file.known = Some(while_busy(self.timeout, || database.commit())?);
        Ok(())
    }
}

impl Drop for FileTransaction<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            self.link.give_back(file);
        }
    }
}

/// Opens the SQLite file at `path`, or creates an empty one there when `create`.
pub(crate) fn open(path: &Path, options: &Options, create: bool) -> Result<Database> {
    let settings = OpenSettings {
        read_only: options.read_only,
        durable: options.durability == Durability::Full,
    };
    let of_the_program = options.sqlite_files.0.clone();
    let is_on_disk = of_the_program.is_none();
    let system = of_the_program.unwrap_or_else(|| Arc::new(OperatingSystemFiles));
    let file = if create {
        let shape = FileShape::default();
        SqliteDatabase::create_in(system, path, shape, AutoVacuum::None, settings)
    } else {
        SqliteDatabase::open_in(system, path, settings)
    }
    .map_err(format_error)?;
    let identity = is_on_disk
        .then(|| eggdb_platform::file_identity_at(path))
        .transpose()
        .map_err(|error| Error::storage(error.into()))?;
    open_here().extend(identity);
    let link = SqliteLink {
        file: Mutex::new(Some(LinkedFile {
            database: file,
            known: None,
        })),
        warnings: Mutex::new(Vec::new()),
        timeout: options.write_timeout,
        identity,
    };
    let mut database = Database::in_memory_with(options.clone().read_only(false))?;
    link.refresh(&database)?;
    let path = match std::fs::canonicalize(path) {
        Ok(whole) if is_on_disk => whole,
        _ => path.to_owned(),
    };
    database.link_sqlite_file(link, path, options.read_only);
    Ok(database)
}
