use std::cell::RefCell;
use std::sync::OnceLock;

/// Reads a database file for SQLite's `ATTACH` (D1131): given the file's path and the alias it
/// is attached as, the SQL that recreates its tables and rows under `"alias"."table"`, in
/// SQLite's dialect, and the file itself, or why the file cannot be read.
pub type AttachReader = Box<dyn Fn(&str, &str) -> Result<Attached, String> + Send + Sync>;

/// A database file as `ATTACH` reads it.
pub struct Attached {
    /// The SQL that recreates its tables and rows under the alias.
    pub statements: Vec<String>,
    /// The file, to write changes back to.
    pub database: Box<dyn AttachedDatabase>,
}

impl std::fmt::Debug for Attached {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Attached")
            .field("statements", &self.statements.len())
            .finish_non_exhaustive()
    }
}

/// A table of an attached database as a transaction leaves it.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachedTable {
    /// Its name.
    pub name: String,
    /// The `CREATE TABLE` that makes it where it is not there yet, without the alias.
    pub create: String,
    /// Its columns.
    pub columns: Vec<String>,
    /// Its rows.
    pub rows: Vec<Vec<crate::Value>>,
}

/// A database file that a session has attached.
pub trait AttachedDatabase: Send + Sync {
    /// Makes the file hold `tables` and no others, in one transaction that ends as `commit`
    /// does: it is called once the file is ready, commits the session's own database, and when
    /// it fails the file stays as it was.
    ///
    /// # Errors
    /// The file cannot be changed, or what `commit` fails with.
    fn write_around(
        &self,
        tables: &[AttachedTable],
        commit: &mut dyn FnMut() -> crate::SqlResult<()>,
    ) -> crate::SqlResult<()>;
}

static READER: OnceLock<AttachReader> = OnceLock::new();

/// Sets how `ATTACH 'file' AS alias` reads a file, once per process; later calls keep the
/// first reader. Without one, only `ATTACH ':memory:'` works.
pub fn set_attach_reader(reader: AttachReader) {
    let _ = READER.set(reader);
}

pub(crate) fn read(path: &str, alias: &str) -> Option<Result<Attached, String>> {
    READER.get().map(|reader| reader(path, alias))
}

pub(crate) const MARKER: &str = "eggdb: attached by ATTACH";

thread_local! {
    static ACTIVE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(crate) struct EnteredAliases {
    previous: Vec<String>,
}

impl Drop for EnteredAliases {
    fn drop(&mut self) {
        let previous = std::mem::take(&mut self.previous);
        ACTIVE.with(|active| *active.borrow_mut() = previous);
    }
}

/// Makes `aliases` the attached databases the statements parsed until the guard drops can
/// name, as `alias.table`.
pub(crate) fn enter(aliases: &[String]) -> EnteredAliases {
    let previous =
        ACTIVE.with(|active| std::mem::replace(&mut *active.borrow_mut(), aliases.to_vec()));
    EnteredAliases { previous }
}

pub(crate) fn is_attached(alias: &str) -> bool {
    ACTIVE.with(|active| {
        active
            .borrow()
            .iter()
            .any(|attached| attached.eq_ignore_ascii_case(alias))
    })
}

pub(crate) fn is_memory(path: &str) -> bool {
    path.is_empty() || path == ":memory:" || path.starts_with("file::memory:")
}
