//! Connections, `sqlite3`: opening and closing them, their errors, and running SQL on one, also
//! from inside a function its running statement calls.

use crate::abi::{Destructor, c_api, live, put, release, text_in};
use crate::codes::*;
use crate::filename::{FileName, KeptName};
use crate::hooks::{Hooks, Watcher};
use crate::memory::copy_text;
use crate::mutex::Sqlite3Mutex;
use crate::statement::Sqlite3Stmt;
use crate::value::{Datum, HeldPointer, wide};
use eggdb::sql::{
    BusyHandler, CancelSignal, Dialect, NativeFunctions, Parameter, QueryResult, Session,
    SharedWriteStore, SqlError, SqlResult, TransactionStatus, with_native_functions,
    with_progress_check,
};
use eggdb::{Database, ErrorKind, Options};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int, c_void};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

const OPEN: u32 = 0x4547_4744;
const ENDING: u32 = 0x454e_4421;
const CLOSED: u32 = 0;
const CANCELLED: &str = "57014";
const LOCKED: &str = "55P03";
const ROUTINE_FAILED: &str = "38000";
const LONGEST_PAUSE: Duration = Duration::from_millis(100);

const MOST: [c_int; 12] = [
    1_000_000_000,
    1_000_000_000,
    2_000,
    1_000,
    500,
    250_000_000,
    1_000,
    10,
    50_000,
    32_766,
    1_000,
    8,
];
const WORKER_THREADS: usize = 11;
pub(crate) const LIMIT_LENGTH: usize = 0;
pub(crate) const LIMIT_SQL_LENGTH: usize = 1;
pub(crate) const LIMIT_VARIABLES: usize = 9;

/// A database with the store and session a connection runs its SQL on.
pub(crate) struct Engine {
    session: RefCell<Session<'static>>,
    pub(crate) store: Box<SharedWriteStore<'static>>,
    pub(crate) database: Arc<Database>,
    cancel: CancelSignal,
}

impl Engine {
    pub(crate) fn on(database: Arc<Database>) -> Self {
        // SAFETY: the reference points into the Arc's allocation, which stays in place while the
        // engine holds the Arc, and the engine drops the store and session that use it first.
        let borrowed: &'static Database = unsafe { &*Arc::as_ptr(&database) };
        let store = Box::new(SharedWriteStore::new(borrowed));
        let address: *const SharedWriteStore<'static> = &raw const *store;
        // SAFETY: as above, for the boxed store, which the engine drops after the session.
        let borrowed: &'static SharedWriteStore<'static> = unsafe { &*address };
        let mut session = borrowed.session(Dialect::Sqlite);
        session.set_new_file_writer(&eggdb::sql::LOCAL_FILES);
        session.set_file_reader(&eggdb::sql::LOCAL_FILES);
        let cancel = session.cancel_signal();
        Self {
            session: RefCell::new(session),
            store,
            database,
            cancel,
        }
    }

    pub(crate) fn has_open_write(&self) -> bool {
        self.store.with_open_transaction(|_| ()).is_some()
    }
}

#[derive(Debug, Default)]
struct Failure {
    code: c_int,
    text: CString,
    wide: Option<Vec<u16>>,
    offset: Option<usize>,
}

/// What a function call keeps for a later call with the same argument.
pub(crate) struct Kept {
    pub(crate) function: usize,
    pub(crate) place: c_int,
    pub(crate) argument: Datum,
    pub(crate) data: *mut c_void,
    pub(crate) destroy: Destructor,
}

impl Drop for Kept {
    fn drop(&mut self) {
        release(self.destroy, self.data);
    }
}

struct ClientData {
    name: String,
    data: *mut c_void,
    destroy: Destructor,
}

impl Drop for ClientData {
    fn drop(&mut self) {
        release(self.destroy, self.data);
    }
}

/// What functions and tables of the program leave behind while a statement runs.
#[derive(Default)]
pub(crate) struct Running {
    pub(crate) code: Cell<c_int>,
    pub(crate) kept: RefCell<Vec<Kept>>,
    pub(crate) subtypes: RefCell<HashMap<String, u32>>,
    pub(crate) pointers: RefCell<Vec<HeldPointer>>,
}

/// An open database connection, `sqlite3`.
pub struct Sqlite3 {
    state: Cell<u32>,
    pub(crate) mutex: Sqlite3Mutex,
    engine: RefCell<Rc<Engine>>,
    cancel: Mutex<CancelSignal>,
    depth: AtomicU32,
    interrupted: AtomicBool,
    failure: RefCell<Failure>,
    pub(crate) extended: Cell<bool>,
    pub(crate) changes: Cell<i64>,
    pub(crate) total_changes: Cell<i64>,
    pub(crate) last_rowid: Cell<Option<i64>>,
    pub(crate) functions: RefCell<Arc<NativeFunctions>>,
    pub(crate) collation_source: Cell<Option<(crate::functions::CollationSource, *mut c_void)>>,
    pub(crate) hooks: Hooks,
    pub(crate) running: Running,
    pub(crate) statements: RefCell<Vec<*mut Sqlite3Stmt>>,
    pub(crate) blobs: RefCell<Vec<*mut crate::blob::Sqlite3Blob>>,
    pub(crate) users: Cell<usize>,
    pub(crate) version: Cell<u64>,
    limits: RefCell<[c_int; 12]>,
    client_data: RefCell<Vec<ClientData>>,
    pub(crate) options: RefCell<HashMap<c_int, c_int>>,
    pub(crate) names: RefCell<Vec<CString>>,
    pub(crate) tables: crate::vtab::TablesInUse,
    pub(crate) sessions: RefCell<Vec<*mut crate::session::Sqlite3Session>>,
    pub(crate) may_load_extensions: Cell<bool>,
    file: KeptName,
    is_memory: bool,
    pub(crate) read_only: bool,
}

impl std::fmt::Debug for Sqlite3 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sqlite3")
            .field("code", &self.failure.borrow().code)
            .finish_non_exhaustive()
    }
}

/// A connection held by this thread for one call of the interface.
pub(crate) struct Held<'a>(&'a Sqlite3);

impl Deref for Held<'_> {
    type Target = Sqlite3;

    fn deref(&self) -> &Sqlite3 {
        self.0
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.mutex.leave();
    }
}

/// # Safety
/// `db` is NULL or a connection that has not been freed.
pub(crate) unsafe fn enter<'a>(db: *mut Sqlite3) -> Option<Held<'a>> {
    // SAFETY: the caller passes NULL or a connection.
    let connection = unsafe { db.as_ref() }?;
    if connection.state.get() == CLOSED {
        return None;
    }
    connection.mutex.enter();
    Some(Held(connection))
}

/// Holds the connection a C caller passed for the rest of the call, or answers `$otherwise`.
macro_rules! enter {
    ($db:expr, $otherwise:expr) => {{
        // SAFETY: the caller passes NULL or a connection it has not closed.
        match unsafe { $crate::connection::enter($db) } {
            Some(connection) => connection,
            None => return $otherwise,
        }
    }};
}
pub(crate) use enter;

/// The code SQLite's interface gives an error, with its details in the higher bits.
fn code_of(error: &SqlError) -> c_int {
    let state = error.state();
    match (error.vendor_code(), state.code()) {
        (_, CANCELLED) => SQLITE_INTERRUPT,
        (Some(code), _) => c_int::from(code),
        (None, LOCKED) => SQLITE_BUSY,
        (None, code) if code.starts_with("23") => SQLITE_CONSTRAINT,
        _ => SQLITE_ERROR,
    }
}

fn affected(tag: &str) -> Option<i64> {
    let verb = tag.split(' ').next()?;
    if !matches!(verb, "INSERT" | "UPDATE" | "DELETE") {
        return None;
    }
    tag.rsplit(' ').next()?.parse().ok()
}

/// How SQL is to be run: what it reads as NULL because the authorizer said so.
#[derive(Debug, Clone, Default)]
pub(crate) struct Terms {
    pub(crate) hidden: Vec<(String, String)>,
}

impl Sqlite3 {
    pub(crate) fn engine(&self) -> Rc<Engine> {
        Rc::clone(&self.engine.borrow())
    }

    pub(crate) fn as_pointer(&self) -> *mut Self {
        std::ptr::from_ref(self).cast_mut()
    }

    /// Swaps in another database, as `sqlite3_deserialize` does; `false` while SQL runs.
    pub(crate) fn replace_database(&self, database: Arc<Database>) -> bool {
        if self.is_running() {
            return false;
        }
        let engine = Engine::on(database);
        *self.cancel.lock().unwrap_or_else(PoisonError::into_inner) = engine.cancel.clone();
        let before = self.engine.replace(Rc::new(engine));
        drop(before);
        self.watch();
        self.hooks.apply_busy_handler(self);
        true
    }

    pub(crate) fn is_running(&self) -> bool {
        self.depth.load(SeqCst) > 0
    }

    /// Has the session fire triggers or leave them out.
    pub(crate) fn set_triggers(&self, fire: bool) {
        let role = if fire { "origin" } else { "replica" };
        let set =
            self.with_session(|session| session.set_parameter("session_replication_role", role));
        debug_assert!(set.is_ok());
    }

    pub(crate) fn has_triggers(&self) -> bool {
        let options = self.options.borrow();
        options
            .get(&crate::config::ENABLE_TRIGGER)
            .is_none_or(|on| *on != 0)
    }

    /// The code a function of the interface answers for `code`.
    pub(crate) fn answered(&self, code: c_int) -> c_int {
        if self.extended.get() {
            code
        } else {
            code & 0xff
        }
    }

    pub(crate) fn record(&self, code: c_int, message: &str) -> c_int {
        self.failure.replace(Failure {
            code,
            text: CString::new(message.replace('\0', " ")).unwrap_or_default(),
            ..Failure::default()
        });
        self.answered(code)
    }

    /// Records `code` with SQLite's own text for it.
    pub(crate) fn fail(&self, code: c_int) -> c_int {
        self.record(code, &error_text(code).to_string_lossy())
    }

    pub(crate) fn succeeded(&self) -> c_int {
        let mut failure = self.failure.borrow_mut();
        if failure.code != SQLITE_OK || failure.text.is_empty() {
            *failure = Failure {
                text: error_text(SQLITE_OK).to_owned(),
                ..Failure::default()
            };
        }
        SQLITE_OK
    }

    pub(crate) fn record_error(&self, error: &SqlError) -> c_int {
        let of_function = self.running.code.take();
        let code = match of_function {
            code if code != SQLITE_OK && error.state().code() == ROUTINE_FAILED => code,
            _ => code_of(error),
        };
        let answer = self.record(code, error.message());
        self.failure.borrow_mut().offset = error.position();
        answer
    }

    pub(crate) fn message(&self) -> CString {
        self.failure.borrow().text.clone()
    }

    pub(crate) fn code(&self) -> c_int {
        self.failure.borrow().code
    }

    pub(crate) fn limit(&self, kind: usize) -> usize {
        usize::try_from(self.limits.borrow()[kind]).unwrap_or(0)
    }

    pub(crate) fn define(&self, change: impl FnOnce(&mut NativeFunctions)) {
        let mut functions = self.functions.borrow_mut();
        change(Arc::make_mut(&mut functions));
    }

    /// Makes the next statement that reads the module's own table `name` open it anew.
    pub(crate) fn forget_native_table(&self, name: &str) {
        self.functions.borrow().forget_open_table(name);
    }

    /// Tells the session which hooks to call.
    pub(crate) fn watch(&self) {
        let engine = self.engine();
        if let Ok(mut session) = engine.session.try_borrow_mut() {
            let watcher = Watcher::of(self);
            session.set_observer(watcher.map(|watcher| Arc::new(watcher) as _));
        }
    }

    /// Runs `work` on the connection's session, or on one inside its running statement.
    pub(crate) fn with_session<T>(
        &self,
        work: impl FnOnce(&mut Session<'_>) -> SqlResult<T>,
    ) -> SqlResult<T> {
        let engine = self.engine();
        let functions = Arc::clone(&self.functions.borrow());
        let outer = self.depth.fetch_add(1, SeqCst) == 0;
        if outer {
            self.interrupted.store(false, SeqCst);
        }
        let run = || {
            with_native_functions(&functions, || match engine.session.try_borrow_mut() {
                Ok(mut session) => work(&mut session),
                Err(_) => work(&mut engine.store.nested().session(Dialect::Sqlite)),
            })
        };
        let outcome = match self.hooks.progress_check() {
            Some((every, check)) if outer => with_progress_check(every, check, run),
            _ => run(),
        };
        self.depth.fetch_sub(1, SeqCst);
        if outer {
            engine.cancel.clear();
            self.interrupted.store(false, SeqCst);
        }
        outcome
    }

    /// Forgets what functions kept for the statement that ended.
    fn end_statement(&self) {
        if !self.is_running() {
            self.running.kept.borrow_mut().clear();
            self.running.subtypes.borrow_mut().clear();
            self.running.pointers.borrow_mut().clear();
        }
    }

    /// Runs one statement and answers its results.
    pub(crate) fn run(
        &self,
        text: &str,
        parameters: &[Parameter],
        terms: &Terms,
    ) -> Result<Vec<QueryResult>, c_int> {
        if !self.is_running() {
            self.flush_blobs()?;
        }
        let empties = self
            .options
            .borrow()
            .get(&crate::config::RESET_DATABASE)
            .is_some_and(|on| *on != 0);
        if empties && crate::scan::words(text) == ["vacuum"] {
            crate::serial::empty(self)?;
        }
        self.running.code.set(SQLITE_OK);
        let mut results = Vec::new();
        let outcome = self.with_session(|session| {
            session.set_columns_read_as_null(terms.hidden.clone());
            let outcome = session.execute_prepared(text, parameters, &mut |result| {
                results.push(result);
                true
            });
            session.set_columns_read_as_null(Vec::new());
            outcome
        });
        self.end_statement();
        if let Err(error) = outcome {
            return Err(self.record_error(&error));
        }
        for result in &results {
            if let Some(changed) = affected(&result.tag) {
                self.changes.set(changed);
                self.total_changes
                    .set(self.total_changes.get().saturating_add(changed));
                self.version.set(self.version.get() + 1);
            }
            if result.last_insert_rowid.is_some() {
                self.last_rowid.set(result.last_insert_rowid);
            }
        }
        if words_start(text, &["pragma", "busy_timeout"])
            && let Some(milliseconds) = number_assigned(text)
        {
            self.hooks.set_busy_timeout(self, milliseconds);
        }
        if let Err(code) = self.hooks.after_commit(self) {
            return Err(self.fail(code));
        }
        self.succeeded();
        Ok(results)
    }

    /// The rows of one statement this library asks for itself, with their values.
    pub(crate) fn rows(&self, text: &str, parameters: &[Datum]) -> Result<Vec<Vec<Datum>>, c_int> {
        let parameters: Vec<Parameter> = parameters.iter().map(Datum::to_parameter).collect();
        let changes = (self.changes.get(), self.total_changes.get());
        let rowid = self.last_rowid.get();
        let results = self.run(text, &parameters, &Terms::default());
        self.changes.set(changes.0);
        self.total_changes.set(changes.1);
        self.last_rowid.set(rowid);
        Ok(results?
            .into_iter()
            .next_back()
            .map(|result| {
                let row = |row: Vec<_>| row.iter().map(Datum::of).collect();
                result.rows.into_iter().map(row).collect()
            })
            .unwrap_or_default())
    }

    pub(crate) fn is_autocommit(&self) -> bool {
        self.engine()
            .session
            .try_borrow()
            .is_ok_and(|session| session.transaction_status() == TransactionStatus::Idle)
    }

    fn forget_client_data(&self) {
        drop(self.client_data.take());
    }

    /// The name of a database the connection has by its place: `main`, `temp`, then those
    /// attached.
    fn database_name(&self, place: usize) -> Option<String> {
        match place {
            0 => Some("main".to_owned()),
            1 => Some("temp".to_owned()),
            _ => self
                .rows("PRAGMA database_list", &[])
                .ok()?
                .into_iter()
                .filter_map(|row| match row.get(1) {
                    Some(Datum::Text(name)) if name != "main" && name != "temp" => {
                        Some(name.clone())
                    }
                    _ => None,
                })
                .nth(place - 2),
        }
    }

    pub(crate) fn set_busy_handler(&self, handler: Option<BusyHandler>) {
        let refuses: BusyHandler = Rc::new(|_| false);
        let handler = handler.unwrap_or(refuses);
        self.engine().store.set_busy_handler(Some(handler));
    }
}

fn words_start(text: &str, wanted: &[&str]) -> bool {
    text.trim_start()
        .get(..wanted[0].len())
        .is_some_and(|start| start.eq_ignore_ascii_case(wanted[0]))
        && crate::scan::words(text).starts_with(
            &wanted
                .iter()
                .map(|&word| word.to_owned())
                .collect::<Vec<_>>(),
        )
}

fn number_assigned(text: &str) -> Option<c_int> {
    let digits: String = text
        .chars()
        .skip_while(|character| !matches!(character, '=' | '('))
        .skip(1)
        .filter(|character| !character.is_whitespace())
        .take_while(|character| character.is_ascii_digit() || *character == '-')
        .collect();
    digits.parse().ok()
}

/// A handler that waits, a little longer each time, until `milliseconds` have passed.
pub(crate) fn waiting(milliseconds: c_int) -> BusyHandler {
    let limit = Duration::from_millis(u64::try_from(milliseconds).unwrap_or(0));
    let began: Cell<Option<Instant>> = Cell::new(None);
    Rc::new(move |asked| {
        if asked == 0 {
            began.set(Some(Instant::now()));
        }
        let passed = began.get().map_or(Duration::ZERO, |began| began.elapsed());
        if passed >= limit {
            return false;
        }
        let pause = Duration::from_millis(1 << asked.min(7)).min(LONGEST_PAUSE);
        std::thread::sleep(pause.min(limit - passed));
        true
    })
}

struct Shared {
    key: String,
    database: Weak<Database>,
}

/// The files and named memory databases this program has open: connections to the same one share
/// it.
fn shared() -> MutexGuard<'static, Vec<Shared>> {
    static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
    SHARED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn whole_path(path: &str) -> PathBuf {
    let path = Path::new(path);
    if let Ok(whole) = std::fs::canonicalize(path) {
        return whole;
    }
    let directory = path
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match (std::fs::canonicalize(directory), path.file_name()) {
        (Ok(directory), Some(name)) => directory.join(name),
        _ => path.to_owned(),
    }
}

fn open_code(error: &eggdb::Error) -> c_int {
    match error.kind() {
        ErrorKind::Locked | ErrorKind::WriterActive => SQLITE_BUSY,
        ErrorKind::NotADatabase => SQLITE_NOTADB,
        ErrorKind::Corrupt => SQLITE_CORRUPT,
        _ => SQLITE_CANTOPEN,
    }
}

struct Opened {
    database: Arc<Database>,
    path: String,
    is_memory: bool,
    read_only: bool,
}

fn opened(name: &FileName, flags: c_int, system: *const c_char) -> Result<Opened, (c_int, String)> {
    let refused = |code: c_int, message: String| (code, message);
    let failed = |error: eggdb::Error| (open_code(&error), error.to_string());
    let mut flags = flags;
    let mode = name.parameter("mode");
    match mode {
        Some("ro") => {
            flags = (flags & !(SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE)) | SQLITE_OPEN_READONLY
        }
        Some("rw") => flags &= !SQLITE_OPEN_CREATE,
        None | Some("rwc") => {}
        Some("memory") => flags |= SQLITE_OPEN_MEMORY,
        Some(other) => {
            return Err(refused(
                SQLITE_ERROR,
                format!("no such access mode: {other}"),
            ));
        }
    }
    let shares = match name.parameter("cache") {
        Some("shared") => true,
        None => flags & SQLITE_OPEN_SHAREDCACHE != 0 || crate::config::shares_cache(),
        Some("private") => false,
        Some(other) => {
            return Err(refused(
                SQLITE_ERROR,
                format!("no such cache mode: {other}"),
            ));
        }
    };
    let read_only = flags & SQLITE_OPEN_READONLY != 0;
    let wanted_system = name
        .parameter("vfs")
        .map(str::to_owned)
        .or_else(|| text_in!(system).map(str::to_owned));
    let is_named_memory = wanted_system.as_deref() == Some("memdb");
    let shares = shares || (is_named_memory && name.path.starts_with('/'));
    let wanted_system = wanted_system.filter(|_| !is_named_memory);
    let is_memory = flags & SQLITE_OPEN_MEMORY != 0
        || is_named_memory
        || name.path.is_empty()
        || name.path == ":memory:";
    let of_the_program = crate::vfs::files_of(wanted_system.as_deref())
        .map_err(|message| refused(SQLITE_ERROR, message))?;
    if is_memory {
        let key = format!("memory:{}", name.path);
        let mut open = shared();
        open.retain(|shared| shared.database.strong_count() > 0);
        let is_named = shares && !name.path.is_empty();
        let known = open
            .iter()
            .find(|shared| is_named && shared.key == key)
            .and_then(|shared| shared.database.upgrade());
        let database = match known {
            Some(database) => database,
            None => {
                let database = Arc::new(Database::in_memory().map_err(failed)?);
                if is_named {
                    open.push(Shared {
                        key,
                        database: Arc::downgrade(&database),
                    });
                }
                database
            }
        };
        return Ok(Opened {
            database,
            path: String::new(),
            is_memory,
            read_only: false,
        });
    }
    let as_sqlite = match name.parameter("format") {
        Some("sqlite") => true,
        None | Some("eggdb") => crate::config::makes_sqlite_files(),
        Some(other) => {
            return Err(refused(
                SQLITE_ERROR,
                format!("no such file format: {other}"),
            ));
        }
    };
    let mut options = Options::new()
        .read_only(read_only)
        .create_if_missing(flags & SQLITE_OPEN_CREATE != 0)
        .sqlite_file(as_sqlite);
    let (path, key) = match of_the_program {
        Some(files) => {
            let path = files.whole_path(&name.path);
            let key = format!("{}:{path}", files.name());
            options = options.sqlite_file_system(files);
            (path, key)
        }
        None => {
            let path = whole_path(&name.path).to_string_lossy().into_owned();
            let key = format!("file:{path}");
            (path, key)
        }
    };
    let mut open = shared();
    open.retain(|shared| shared.database.strong_count() > 0);
    let known = open
        .iter()
        .find(|shared| shared.key == key)
        .and_then(|shared| shared.database.upgrade())
        .filter(|database| read_only || !database.is_read_only());
    let database = match known {
        Some(database) => database,
        None => {
            let database = Arc::new(Database::open_with(&path, options).map_err(failed)?);
            open.push(Shared {
                key,
                database: Arc::downgrade(&database),
            });
            database
        }
    };
    Ok(Opened {
        read_only: read_only || database.is_read_only(),
        database,
        path,
        is_memory,
    })
}

fn connection(opened: Opened, name: &FileName) -> Box<Sqlite3> {
    let engine = Engine::on(opened.database);
    let kept = FileName {
        path: opened.path,
        parameters: name.parameters.clone(),
    };
    Box::new(Sqlite3 {
        state: Cell::new(OPEN),
        mutex: Sqlite3Mutex::default(),
        cancel: Mutex::new(engine.cancel.clone()),
        engine: RefCell::new(Rc::new(engine)),
        depth: AtomicU32::new(0),
        interrupted: AtomicBool::new(false),
        failure: RefCell::default(),
        extended: Cell::new(false),
        changes: Cell::new(0),
        total_changes: Cell::new(0),
        last_rowid: Cell::new(None),
        functions: RefCell::default(),
        collation_source: Cell::new(None),
        hooks: Hooks::default(),
        running: Running::default(),
        statements: RefCell::default(),
        blobs: RefCell::default(),
        users: Cell::new(0),
        version: Cell::new(0),
        limits: RefCell::new({
            let mut limits = MOST;
            limits[WORKER_THREADS] = 0;
            limits
        }),
        client_data: RefCell::default(),
        options: RefCell::default(),
        names: RefCell::default(),
        tables: crate::vtab::TablesInUse::default(),
        sessions: RefCell::default(),
        may_load_extensions: Cell::new(false),
        file: kept.kept(),
        is_memory: opened.is_memory,
        read_only: opened.read_only,
    })
}

fn open(name: &str, db: *mut *mut Sqlite3, flags: c_int, system: *const c_char) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    let uris = flags & SQLITE_OPEN_URI != 0 || crate::config::reads_uris();
    let parsed = FileName::parse(name, uris);
    let file = parsed.as_ref().cloned().unwrap_or_default();
    let access = flags & (SQLITE_OPEN_READONLY | SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE);
    let is_access = matches!(access, SQLITE_OPEN_READONLY | SQLITE_OPEN_READWRITE | 6);
    let outcome = match parsed {
        _ if !is_access => Err((
            SQLITE_MISUSE,
            error_text(SQLITE_MISUSE).to_string_lossy().into_owned(),
        )),
        Ok(name) => opened(&name, flags, system),
        Err(message) => Err((SQLITE_ERROR, message)),
    };
    let (opened, failure) = match outcome {
        Ok(opened) => (opened, None),
        Err(failure) => match Database::in_memory() {
            Ok(database) => {
                let placeholder = Opened {
                    database: Arc::new(database),
                    path: file.path.clone(),
                    is_memory: true,
                    read_only: false,
                };
                (placeholder, Some(failure))
            }
            Err(_) => {
                put!(db, std::ptr::null_mut());
                return SQLITE_NOMEM;
            }
        },
    };
    let connection = connection(opened, &file);
    connection.extended.set(flags & SQLITE_OPEN_EXRESCODE != 0);
    connection.set_busy_handler(None);
    let pointer = Box::into_raw(connection);
    put!(db, pointer);
    let connection = enter!(pointer, SQLITE_NOMEM);
    if let Some((code, message)) = failure {
        return connection.record(code, &message);
    }
    if connection.read_only
        && let Err(code) = connection.rows("PRAGMA query_only = ON", &[])
    {
        return code;
    }
    connection.succeeded();
    crate::extension::start_automatic(&connection)
}

impl Sqlite3 {
    /// Frees the connection once nothing uses it any more, when it was closed before.
    pub(crate) fn free_if_done(held: Held<'_>) {
        let connection = held.0;
        let is_done = connection.state.get() == ENDING
            && connection.statements.borrow().is_empty()
            && connection.users.get() == 0;
        drop(held);
        if is_done {
            // SAFETY: the connection was closed and its last statement is gone, so no pointer to
            // it is used any more.
            unsafe { free_connection(connection.as_pointer()) };
        }
    }
}

/// # Safety
/// `db` is a connection nothing uses any more.
unsafe fn free_connection(db: *mut Sqlite3) {
    // SAFETY: the caller hands the connection over.
    let connection = unsafe { Box::from_raw(db) };
    connection.hooks.closing(&connection);
    connection.watch();
    if !connection.is_autocommit() {
        let _ = connection.rows("ROLLBACK", &[]);
    }
    connection.forget_client_data();
    connection.state.set(CLOSED);
    drop(connection.functions.take());
    drop(connection);
}

fn close(db: *mut Sqlite3, waits: bool) -> c_int {
    if db.is_null() {
        return SQLITE_OK;
    }
    let connection = enter!(db, SQLITE_MISUSE);
    if connection.state.get() != OPEN {
        return SQLITE_MISUSE;
    }
    let is_used = !connection.statements.borrow().is_empty() || connection.users.get() > 0;
    if is_used && !waits {
        return connection.record(
            SQLITE_BUSY,
            "unable to close due to unfinalized statements or unfinished backups",
        );
    }
    if connection.flush_blobs().is_err() {
        connection.succeeded();
    }
    connection.state.set(ENDING);
    Sqlite3::free_if_done(connection);
    SQLITE_OK
}

c_api! {
    /// Opens the database at `filename`, a path or, with `SQLITE_OPEN_URI`, a `file:` URI, and
    /// puts the connection in `*db`; `":memory:"` and `""` make one in memory. Connections of
    /// one program to the same file share it. `*db` holds a connection even on failure, for
    /// `sqlite3_errmsg`, and is to be closed. A new file is made in EggDB's format unless the URI
    /// says `format=sqlite`; one that exists opens in the format it has.
    fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut Sqlite3,
        flags: c_int,
        system: *const c_char,
    ) -> c_int {
        open(text_in!(filename).unwrap_or_default(), db, flags, system)
    }

    /// Opens or creates the database at `filename` (see [`sqlite3_open_v2`]).
    fn sqlite3_open(filename: *const c_char, db: *mut *mut Sqlite3) -> c_int {
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE;
        open(text_in!(filename).unwrap_or_default(), db, flags, std::ptr::null())
    }

    /// [`sqlite3_open`] with a UTF-16 name.
    fn sqlite3_open16(filename: *const c_void, db: *mut *mut Sqlite3) -> c_int {
        // SAFETY: the caller passes NULL or text that ends in a zero unit.
        let units = unsafe { crate::abi::units_of(filename, -1) }.unwrap_or_default();
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE;
        open(&String::from_utf16_lossy(&units), db, flags, std::ptr::null())
    }

    /// Closes the connection, or answers `SQLITE_BUSY` while statements, blobs or backups of it
    /// are not finished. An open transaction is rolled back. NULL does nothing.
    fn sqlite3_close(db: *mut Sqlite3) -> c_int {
        close(db, false)
    }

    /// Closes the connection once its last statement, blob and backup is finished.
    fn sqlite3_close_v2(db: *mut Sqlite3) -> c_int {
        close(db, true)
    }

    /// The last error's message, valid until the next call on the connection.
    fn sqlite3_errmsg(db: *mut Sqlite3) -> *const c_char {
        let connection = enter!(db, match db.is_null() {
            true => error_text(SQLITE_NOMEM),
            false => error_text(SQLITE_MISUSE),
        }
        .as_ptr());
        if connection.failure.borrow().text.is_empty() {
            connection.succeeded();
        }
        let failure = connection.failure.borrow();
        failure.text.as_ptr()
    }

    /// The last error's message in UTF-16.
    fn sqlite3_errmsg16(db: *mut Sqlite3) -> *const c_void {
        let connection = enter!(db, std::ptr::null());
        if connection.failure.borrow().text.is_empty() {
            connection.succeeded();
        }
        let mut failure = connection.failure.borrow_mut();
        let text = wide(&failure.text.to_string_lossy());
        failure.wide.get_or_insert(text).as_ptr().cast()
    }

    /// The last error's result code.
    fn sqlite3_errcode(db: *mut Sqlite3) -> c_int {
        if db.is_null() {
            return SQLITE_NOMEM;
        }
        let connection = enter!(db, SQLITE_MISUSE);
        connection.answered(connection.code())
    }

    /// The last error's result code with its details in the higher bits.
    fn sqlite3_extended_errcode(db: *mut Sqlite3) -> c_int {
        if db.is_null() {
            return SQLITE_NOMEM;
        }
        enter!(db, SQLITE_MISUSE).code()
    }

    /// Whether functions answer codes with their details in the higher bits; off at first.
    fn sqlite3_extended_result_codes(db: *mut Sqlite3, on: c_int) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.extended.set(on != 0);
        SQLITE_OK
    }

    /// Where in the SQL text the last error is, in bytes from its start; -1 when it has no place.
    fn sqlite3_error_offset(db: *mut Sqlite3) -> c_int {
        let connection = enter!(db, -1);
        let offset = connection.failure.borrow().offset;
        offset.and_then(|offset| c_int::try_from(offset).ok()).unwrap_or(-1)
    }

    /// Sets the error the connection reports, for code built on this interface.
    fn sqlite3_set_errmsg(db: *mut Sqlite3, code: c_int, message: *const c_char) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        match text_in!(message) {
            Some(message) => connection.record(code, message),
            None => connection.fail(code),
        };
        SQLITE_OK
    }

    /// The operating system's number for the last error of a file; EggDB's messages name the
    /// error instead, so 0.
    fn sqlite3_system_errno(_db: *mut Sqlite3) -> c_int {
        0
    }

    /// The rows the last `INSERT`, `UPDATE` or `DELETE` changed.
    fn sqlite3_changes(db: *mut Sqlite3) -> c_int {
        enter!(db, 0).changes.get() as c_int
    }

    /// The rows the last `INSERT`, `UPDATE` or `DELETE` changed, as a 64-bit number.
    fn sqlite3_changes64(db: *mut Sqlite3) -> i64 {
        enter!(db, 0).changes.get()
    }

    /// The rows every `INSERT`, `UPDATE` and `DELETE` on the connection changed.
    fn sqlite3_total_changes(db: *mut Sqlite3) -> c_int {
        enter!(db, 0).total_changes.get() as c_int
    }

    /// The rows every `INSERT`, `UPDATE` and `DELETE` on the connection changed, as a 64-bit
    /// number.
    fn sqlite3_total_changes64(db: *mut Sqlite3) -> i64 {
        enter!(db, 0).total_changes.get()
    }

    /// The rowid of the last row inserted on the connection.
    fn sqlite3_last_insert_rowid(db: *mut Sqlite3) -> i64 {
        enter!(db, 0).last_rowid.get().unwrap_or(0)
    }

    /// Sets what [`sqlite3_last_insert_rowid`] answers until the next insert.
    fn sqlite3_set_last_insert_rowid(db: *mut Sqlite3, rowid: i64) {
        enter!(db, ()).last_rowid.set(Some(rowid));
    }

    /// 1 outside an explicit transaction, 0 inside one.
    fn sqlite3_get_autocommit(db: *mut Sqlite3) -> c_int {
        c_int::from(enter!(db, 1).is_autocommit())
    }

    /// What the connection's transaction does: `SQLITE_TXN_NONE`, `SQLITE_TXN_READ` or
    /// `SQLITE_TXN_WRITE`; -1 for a database it does not have.
    fn sqlite3_txn_state(db: *mut Sqlite3, schema: *const c_char) -> c_int {
        let connection = enter!(db, -1);
        let is_known = text_in!(schema).is_none_or(|schema| {
            (0..).map_while(|place| connection.database_name(place)).any(|name| {
                name.eq_ignore_ascii_case(schema)
            })
        });
        match (is_known, connection.engine().has_open_write()) {
            (false, _) => -1,
            (_, true) => SQLITE_TXN_WRITE,
            _ if connection.is_autocommit() => SQLITE_TXN_NONE,
            _ => SQLITE_TXN_READ,
        }
    }

    /// Stops the statement running on the connection at its next check. Any thread may call it.
    fn sqlite3_interrupt(db: *mut Sqlite3) {
        let Some(connection) = live!(db) else {
            return;
        };
        if connection.is_running() {
            connection.interrupted.store(true, SeqCst);
            connection
                .cancel
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cancel();
        }
    }

    /// Whether an interrupt is stopping the running statement.
    fn sqlite3_is_interrupted(db: *mut Sqlite3) -> c_int {
        live!(db).map_or(0, |connection| c_int::from(connection.interrupted.load(SeqCst)))
    }

    /// The mutex that keeps two threads from using the connection at once.
    fn sqlite3_db_mutex(db: *mut Sqlite3) -> *mut Sqlite3Mutex {
        live!(db).map_or(std::ptr::null_mut(), |connection| {
            std::ptr::from_ref(&connection.mutex).cast_mut()
        })
    }

    /// The connection's limit of one kind, set to `value` unless that is negative; never above
    /// what the library allows. -1 for a kind there is not.
    fn sqlite3_limit(db: *mut Sqlite3, kind: c_int, value: c_int) -> c_int {
        let connection = enter!(db, -1);
        let Some(kind) = usize::try_from(kind).ok().filter(|kind| *kind < MOST.len()) else {
            return -1;
        };
        let mut limits = connection.limits.borrow_mut();
        let before = limits[kind];
        if value >= 0 {
            limits[kind] = value.min(MOST[kind]);
        }
        drop(limits);
        if value >= 0 && kind == LIMIT_LENGTH {
            let most = connection.limit(LIMIT_LENGTH);
            let _ = connection.with_session(|session| {
                session.set_max_value_bytes(most);
                Ok(())
            });
        }
        before
    }

    /// The file name of one of the connection's databases, empty for one in memory; NULL when it
    /// has none of that name.
    fn sqlite3_db_filename(db: *mut Sqlite3, name: *const c_char) -> *const c_char {
        let connection = enter!(db, std::ptr::null());
        let name = text_in!(name).unwrap_or("main");
        if name.eq_ignore_ascii_case("main") {
            return connection.file.pointer();
        }
        let Ok(databases) = connection.rows("PRAGMA database_list", &[]) else {
            return std::ptr::null();
        };
        let found = databases.into_iter().find_map(|row| match row.as_slice() {
            [_, Datum::Text(known), file] if known.eq_ignore_ascii_case(name) => {
                file.bytes().map(|file| file.into_owned())
            }
            _ => None,
        });
        let Some(file) = found.and_then(|file| CString::new(file).ok()) else {
            return std::ptr::null();
        };
        let mut names = connection.names.borrow_mut();
        let at = names.iter().position(|known| *known == file).unwrap_or_else(|| {
            names.push(file);
            names.len() - 1
        });
        names[at].as_ptr()
    }

    /// 1 when a database of the connection can only be read, 0 when not, -1 when it has none of
    /// that name.
    fn sqlite3_db_readonly(db: *mut Sqlite3, name: *const c_char) -> c_int {
        let connection = enter!(db, -1);
        let name = text_in!(name).unwrap_or("main");
        if name.eq_ignore_ascii_case("main") {
            return c_int::from(connection.read_only);
        }
        let is_attached = (2..)
            .map_while(|place| connection.database_name(place))
            .any(|known| known.eq_ignore_ascii_case(name));
        if is_attached { 0 } else { -1 }
    }

    /// The name of the connection's database at a place: `main`, `temp`, then those attached.
    fn sqlite3_db_name(db: *mut Sqlite3, place: c_int) -> *const c_char {
        let connection = enter!(db, std::ptr::null());
        let name = usize::try_from(place)
            .ok()
            .and_then(|place| connection.database_name(place))
            .and_then(|name| CString::new(name).ok());
        let Some(name) = name else {
            return std::ptr::null();
        };
        let mut names = connection.names.borrow_mut();
        let at = names.iter().position(|known| *known == name).unwrap_or_else(|| {
            names.push(name);
            names.len() - 1
        });
        names[at].as_ptr()
    }

    /// Keeps a pointer of the program with the connection under a name, NULL to forget it; the
    /// destructor frees it when it is replaced or the connection closes.
    fn sqlite3_set_clientdata(
        db: *mut Sqlite3,
        name: *const c_char,
        data: *mut c_void,
        destroy: Destructor,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let Some(name) = text_in!(name) else {
            return SQLITE_MISUSE;
        };
        let mut kept = connection.client_data.borrow_mut();
        let before = kept
            .iter()
            .position(|entry| entry.name == name)
            .map(|at| kept.swap_remove(at));
        if !data.is_null() {
            kept.push(ClientData {
                name: name.to_owned(),
                data,
                destroy,
            });
        }
        drop(kept);
        drop(before);
        SQLITE_OK
    }

    /// The pointer kept with the connection under a name, NULL for none.
    fn sqlite3_get_clientdata(db: *mut Sqlite3, name: *const c_char) -> *mut c_void {
        let connection = enter!(db, std::ptr::null_mut());
        let name = text_in!(name).unwrap_or_default();
        let kept = connection.client_data.borrow();
        kept.iter()
            .find(|entry| entry.name == name)
            .map_or(std::ptr::null_mut(), |entry| entry.data)
    }
}

impl Sqlite3 {
    pub(crate) fn is_memory(&self) -> bool {
        self.is_memory
    }

    /// The connection's message as memory the program frees.
    pub(crate) fn message_copy(&self) -> *mut c_char {
        copy_text(self.message().to_bytes())
    }

    /// Whether `name` is the connection's main database.
    pub(crate) fn is_main(&self, name: *const c_char) -> bool {
        text_in!(name).is_none_or(|name| name.is_empty() || name.eq_ignore_ascii_case("main"))
    }
}
