use super::{Access, Session};
use crate::cli::args::Format;
use crate::cli::failure::{Exit, Failure};
use crate::cli::render::{self, JsonObject};
use eggdb::sql::Store;
use eggdb::{Database, Error, ErrorKind};
use eggdb_sqlite_format::{OpenSettings, SqliteDatabase};
use std::io::Read;
use std::path::Path;

pub(super) fn is_sqlite_file(path: &Path) -> bool {
    let mut start = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok_and(|()| eggdb_sqlite_format::is_sqlite(&start))
}

/// Reads the SQLite file at `path` into `db`; answers what was left out.
fn import(db: &Database, path: &Path) -> Result<Vec<String>, Error> {
    let failed =
        |error: &dyn std::fmt::Display| Error::new(ErrorKind::Incompatible, error.to_string());
    let settings = OpenSettings {
        read_only: true,
        durable: true,
    };
    let mut file = SqliteDatabase::open(path, settings)
        .or_else(|_| SqliteDatabase::open(path, OpenSettings::default()))
        .map_err(|error| failed(&error))?;
    file.begin_read().map_err(|error| failed(&error))?;
    eggdb_sql::read_sqlite_file(&Store(db), &mut file).map_err(|error| failed(&error))
}

impl Session<'_> {
    /// `eggdb restore <file> app.sqlite`: reads a file in SQLite's format (its tables, rows,
    /// indexes, views and triggers, and committed pages still in its `-wal`) into the EggDB
    /// file, as `eggdb sql` reads one into memory.
    pub(super) fn restore_sqlite(&mut self, dump: &Path) -> Result<Exit, Failure> {
        let shown = render::text(dump.display().to_string().as_bytes());
        let db = self.open(Access::Write { create: true }, None)?;
        let warnings = import(&db, dump).map_err(|error| {
            Failure::database(
                format!("cannot restore {shown}: {error}"),
                Exit::for_error(error.kind()),
            )
        })?;
        match self.format {
            Format::Json => self.out.text(
                &JsonObject::new()
                    .string("format", "sqlite")
                    .number("skipped", warnings.len() as u64)
                    .line(),
            ),
            _ => {
                self.out.text(&format!(
                    "restored {shown} (SQLite file): {} statements skipped\n",
                    warnings.len()
                ));
                for warning in &warnings {
                    self.out
                        .text(&format!("skipped: {}\n", render::text(warning.as_bytes())));
                }
            }
        }
        self.close(db)?;
        Ok(Exit::Done)
    }
}
