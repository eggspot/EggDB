/// Creates the files that statements such as SQLite's `VACUUM INTO` write. An embedded database
/// gives its sessions one with [`crate::Session::set_new_file_writer`]; a server gives none, so
/// its clients cannot write files on the server's machine.
pub trait NewFileWriter: Sync {
    /// Creates the file at `path` holding `bytes`, and fails when a file is already there.
    fn write_new_file(&self, path: &str, bytes: &[u8]) -> Result<(), String>;
}

/// Reads files that SQL functions such as `read_parquet` open. An embedded database gives its
/// sessions one with [`crate::Session::set_file_reader`]; a server gives none, so its clients
/// cannot read files on the server's machine.
pub trait FileReader: Sync {
    /// The bytes of the file at `path`, or an error when it is missing, unreadable or larger
    /// than `most_bytes`.
    fn read_file(&self, path: &str, most_bytes: usize) -> Result<Vec<u8>, String>;

    /// What is known of the file or directory at `path`; `None` when there is none.
    fn file_facts(&self, path: &str) -> Result<Option<FileFacts>, String> {
        Err(format!("cannot look at {path}: this program only reads files"))
    }

    /// The names in the directory at `path`; `None` when there is none.
    fn list_directory(&self, path: &str) -> Result<Option<Vec<String>>, String> {
        Err(format!("cannot list {path}: this program only reads files"))
    }
}

/// What a [`FileReader`] knows of a file, its times in microseconds since 2000.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileFacts {
    /// How large it is.
    pub bytes: u64,
    /// When it was last read, where the system keeps that.
    pub read_at: Option<i64>,
    /// When its contents last changed.
    pub changed_at: Option<i64>,
    /// When its name, owner or permissions last changed, on Unix.
    pub status_changed_at: Option<i64>,
    /// When it was made, where the system keeps that.
    pub created_at: Option<i64>,
    /// Whether it is a directory.
    pub is_directory: bool,
}

thread_local! {
    static CURRENT_READER: std::cell::Cell<Option<&'static dyn FileReader>> = const { std::cell::Cell::new(None) };
}

/// Runs `body` with `reader` as the file reader of the statements it runs on this thread.
pub(crate) fn with_reader<T>(reader: Option<&'static dyn FileReader>, body: impl FnOnce() -> T) -> T {
    let earlier = CURRENT_READER.with(|current| current.replace(reader));
    let outcome = body();
    CURRENT_READER.with(|current| current.set(earlier));
    outcome
}

fn through_reader<T>(read: impl FnOnce(&'static dyn FileReader) -> Result<T, String>) -> crate::error::SqlResult<T> {
    let Some(reader) = CURRENT_READER.with(std::cell::Cell::get) else {
        return Err(crate::error::SqlError::new(
            crate::error::SqlState::FEATURE_NOT_SUPPORTED,
            "this session cannot read files on the server's machine",
        ));
    };
    read(reader).map_err(|message| crate::error::SqlError::new(crate::error::SqlState::UNDEFINED_FILE, message))
}

/// The bytes of the file at `path`, through the running session's reader; `0A000` when the
/// session has none, as a server's sessions do.
pub(crate) fn read_file(path: &str, most_bytes: usize) -> crate::error::SqlResult<Vec<u8>> {
    through_reader(|reader| reader.read_file(path, most_bytes))
}

pub(crate) fn file_facts(path: &str) -> crate::error::SqlResult<Option<FileFacts>> {
    through_reader(|reader| reader.file_facts(path))
}

pub(crate) fn list_directory(path: &str) -> crate::error::SqlResult<Option<Vec<String>>> {
    through_reader(|reader| reader.list_directory(path))
}
