//! What a program is told of and asked about while a connection works: commits, rollbacks,
//! changed rows, statements, progress and waiting.

use crate::abi::{Destructor, as_int, c_api, call, live, put, release};
use crate::codes::*;
use crate::connection::{Sqlite3, enter, waiting};
use crate::statement::Sqlite3Stmt;
use crate::value::{Datum, Sqlite3Value};
use eggdb::sql::{AuthorizedAction, ObservedChange, SessionObserver};
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_int, c_uint, c_void};
use std::rc::Rc;
use std::time::Duration;

/// Asked before a commit; other than 0 rolls the transaction back.
pub type CommitCallback = Option<unsafe extern "C" fn(*mut c_void) -> c_int>;
/// Told of a rollback.
pub type RollbackCallback = Option<unsafe extern "C" fn(*mut c_void)>;
/// Told of a changed row: what happened, the database, the table and the rowid.
pub type UpdateCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64)>;
/// Told of a changed row with its values at hand.
pub type PreupdateCallback = Option<
    unsafe extern "C" fn(*mut c_void, *mut Sqlite3, c_int, *const c_char, *const c_char, i64, i64),
>;
/// Told of a commit into a write-ahead log and the log's length in pages.
pub type LogCallback =
    Option<unsafe extern "C" fn(*mut c_void, *mut Sqlite3, *const c_char, c_int) -> c_int>;
/// Asked whether a statement may do something.
pub type AuthorizerCallback = Option<
    unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> c_int,
>;
/// Told of a statement's start, row or end, or of the connection's end.
pub type TraceCallback =
    Option<unsafe extern "C" fn(c_uint, *mut c_void, *mut c_void, *mut c_void) -> c_int>;
/// Told of each statement's text.
pub type TextTraceCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;
/// Told how many nanoseconds a statement took.
pub type ProfileCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_char, u64)>;
/// Asked now and then while a statement runs; other than 0 stops it.
pub type ProgressCallback = Option<unsafe extern "C" fn(*mut c_void) -> c_int>;
/// Asked whether to wait for another writer, with how often it was asked before.
pub type BusyCallback = Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>;
/// Asked how many unused pages to give back at a commit.
pub type PagesCallback =
    Option<unsafe extern "C" fn(*mut c_void, *const c_char, c_uint, c_uint, c_uint) -> c_uint>;
/// Told that a lock the program waited for is free.
pub type UnlockCallback = Option<unsafe extern "C" fn(*mut *mut c_void, c_int)>;

/// A function of the program and what it is to be called with.
#[derive(Debug)]
struct Hook<F> {
    function: Cell<Option<F>>,
    argument: Cell<*mut c_void>,
}

impl<F> Default for Hook<F> {
    fn default() -> Self {
        Self {
            function: Cell::new(None),
            argument: Cell::new(std::ptr::null_mut()),
        }
    }
}

impl<F: Copy> Hook<F> {
    fn set(&self, function: Option<F>, argument: *mut c_void) -> *mut c_void {
        self.function.set(function);
        self.argument.replace(argument)
    }

    fn get(&self) -> Option<(F, *mut c_void)> {
        Some((self.function.get()?, self.argument.get()))
    }
}

/// The row a preupdate hook is being told of.
#[derive(Default)]
struct Change {
    before: Vec<Sqlite3Value>,
    after: Vec<Sqlite3Value>,
    width: usize,
    depth: usize,
}

/// The hooks of a connection.
#[derive(Default)]
pub(crate) struct Hooks {
    commit: Hook<unsafe extern "C" fn(*mut c_void) -> c_int>,
    rollback: Hook<unsafe extern "C" fn(*mut c_void)>,
    update: Hook<unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64)>,
    preupdate: Hook<
        unsafe extern "C" fn(
            *mut c_void,
            *mut Sqlite3,
            c_int,
            *const c_char,
            *const c_char,
            i64,
            i64,
        ),
    >,
    log: Hook<unsafe extern "C" fn(*mut c_void, *mut Sqlite3, *const c_char, c_int) -> c_int>,
    authorizer: Hook<
        unsafe extern "C" fn(
            *mut c_void,
            c_int,
            *const c_char,
            *const c_char,
            *const c_char,
            *const c_char,
        ) -> c_int,
    >,
    trace: Hook<unsafe extern "C" fn(c_uint, *mut c_void, *mut c_void, *mut c_void) -> c_int>,
    traced: Cell<c_uint>,
    text_trace: Hook<unsafe extern "C" fn(*mut c_void, *const c_char)>,
    profile: Hook<unsafe extern "C" fn(*mut c_void, *const c_char, u64)>,
    progress: Hook<unsafe extern "C" fn(*mut c_void) -> c_int>,
    progress_every: Cell<c_int>,
    busy: Hook<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    busy_milliseconds: Cell<c_int>,
    change: RefCell<Option<Change>>,
    blob_column: Cell<Option<usize>>,
    committed: Cell<bool>,
    pages: RefCell<Option<PagesHook>>,
}

struct PagesHook {
    argument: *mut c_void,
    destroy: Destructor,
}

impl Drop for PagesHook {
    fn drop(&mut self) {
        release(self.destroy, self.argument);
    }
}

/// The connection's view of its session, as the engine calls it.
pub(crate) struct Watcher {
    connection: *const Sqlite3,
    rows: bool,
}

// SAFETY: the engine calls the observer on the thread that runs the connection's statement, which
// holds the connection.
unsafe impl Send for Watcher {}
// SAFETY: as above.
unsafe impl Sync for Watcher {}

fn as_text(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

fn operation(change: &ObservedChange) -> c_int {
    match (&change.before, &change.after) {
        (None, _) => SQLITE_INSERT,
        (_, None) => SQLITE_DELETE,
        _ => SQLITE_UPDATE,
    }
}

fn values(row: Option<&Vec<eggdb::sql::Value>>) -> Vec<Sqlite3Value> {
    row.map(|row| {
        row.iter()
            .map(|value| Sqlite3Value::new(Datum::of(value)))
            .collect()
    })
    .unwrap_or_default()
}

/// The rowid before a change, which an update of an `INTEGER PRIMARY KEY` moves.
fn rowid_before(change: &ObservedChange, rowid: i64) -> i64 {
    let ([key], Some(before), Some(after)) =
        (change.primary_key.as_slice(), &change.before, &change.after)
    else {
        return rowid;
    };
    let number = |row: &[eggdb::sql::Value]| match row.get(*key).map(Datum::of) {
        Some(Datum::Integer(number)) => Some(number),
        _ => None,
    };
    match (number(before), number(after)) {
        (Some(before), Some(after)) if after == rowid => before,
        _ => rowid,
    }
}

impl Watcher {
    /// What the connection's hooks need to be told, `None` when it has none.
    pub(crate) fn of(connection: &Sqlite3) -> Option<Self> {
        let hooks = &connection.hooks;
        let rows = hooks.update.get().is_some()
            || hooks.preupdate.get().is_some()
            || !connection.sessions.borrow().is_empty();
        let ends = hooks.commit.get().is_some()
            || hooks.rollback.get().is_some()
            || hooks.log.get().is_some();
        (rows || ends).then(|| Self {
            connection: std::ptr::from_ref(connection),
            rows,
        })
    }

    fn connection(&self) -> &Sqlite3 {
        // SAFETY: the connection owns the session that owns this observer, and takes the
        // observer away before it is freed.
        unsafe { &*self.connection }
    }
}

impl SessionObserver for Watcher {
    fn watches_rows(&self) -> bool {
        self.rows
    }

    fn row_changed(&self, change: &ObservedChange) {
        let connection = self.connection();
        let hooks = &connection.hooks;
        crate::session::record(connection, change);
        let (schema, table) = (as_text(&change.schema), as_text(&change.table));
        let what = operation(change);
        let rowid = change.rowid.unwrap_or(0);
        if let Some((function, argument)) = hooks.preupdate.get() {
            hooks.change.replace(Some(Change {
                before: values(change.before.as_ref()),
                after: values(change.after.as_ref()),
                width: change.columns.len(),
                depth: change.depth,
            }));
            let db = connection.as_pointer();
            let before = rowid_before(change, rowid);
            call!(
                function,
                argument,
                db,
                what,
                schema.as_ptr(),
                table.as_ptr(),
                before,
                rowid
            );
            hooks.change.replace(None);
        }
        if hooks.blob_column.get().is_none()
            && change.rowid.is_some()
            && let Some((function, argument)) = hooks.update.get()
        {
            call!(
                function,
                argument,
                what,
                schema.as_ptr(),
                table.as_ptr(),
                rowid
            );
        }
    }

    fn before_commit(&self) -> bool {
        match self.connection().hooks.commit.get() {
            Some((function, argument)) => call!(function, argument) == 0,
            None => true,
        }
    }

    fn committed(&self) {
        self.connection().hooks.committed.set(true);
    }

    fn rolled_back(&self) {
        if let Some((function, argument)) = self.connection().hooks.rollback.get() {
            call!(function, argument);
        }
    }
}

impl Hooks {
    pub(crate) fn authorizes(&self) -> bool {
        self.authorizer.get().is_some()
    }

    pub(crate) fn authorize(&self, action: &AuthorizedAction) -> c_int {
        let Some((function, argument)) = self.authorizer.get() else {
            return SQLITE_OK;
        };
        let parts = [
            &action.first,
            &action.second,
            &action.database,
            &action.inside,
        ]
        .map(|part| part.as_deref().map(as_text));
        let [first, second, database, inside] = parts
            .each_ref()
            .map(|part| part.as_ref().map_or(std::ptr::null(), |part| part.as_ptr()));
        call!(
            function,
            argument,
            action.code,
            first,
            second,
            database,
            inside
        )
    }

    pub(crate) fn progress_check(&self) -> Option<(u32, Rc<dyn Fn() -> bool>)> {
        let (function, argument) = self.progress.get()?;
        let every = u32::try_from(self.progress_every.get())
            .ok()
            .filter(|every| *every > 0)?;
        Some((every, Rc::new(move || call!(function, argument) != 0)))
    }

    fn traces(&self, event: c_int) -> bool {
        self.traced.get() & event as c_uint != 0
    }

    fn trace(&self, event: c_int, about: *mut c_void, more: *mut c_void) {
        if self.traces(event)
            && let Some((function, argument)) = self.trace.get()
        {
            call!(function, event as c_uint, argument, about, more);
        }
    }

    pub(crate) fn starts(&self, _connection: &Sqlite3, statement: &Sqlite3Stmt) {
        let text = statement.sql_text().as_ptr();
        let about = std::ptr::from_ref(statement).cast_mut().cast();
        self.trace(SQLITE_TRACE_STMT, about, text.cast_mut().cast());
        if let Some((function, argument)) = self.text_trace.get() {
            let expanded = as_text(&statement.expanded());
            call!(function, argument, expanded.as_ptr());
        }
    }

    pub(crate) fn gives_row(&self, _connection: &Sqlite3, statement: &Sqlite3Stmt) {
        let about = std::ptr::from_ref(statement).cast_mut().cast();
        self.trace(SQLITE_TRACE_ROW, about, std::ptr::null_mut());
    }

    pub(crate) fn ends(&self, _connection: &Sqlite3, statement: &Sqlite3Stmt, took: Duration) {
        let mut nanoseconds = i64::try_from(took.as_nanos()).unwrap_or(i64::MAX);
        let about = std::ptr::from_ref(statement).cast_mut().cast();
        self.trace(SQLITE_TRACE_PROFILE, about, (&raw mut nanoseconds).cast());
        if let Some((function, argument)) = self.profile.get() {
            call!(
                function,
                argument,
                statement.sql_text().as_ptr(),
                nanoseconds as u64
            );
        }
    }

    pub(crate) fn closing(&self, connection: &Sqlite3) {
        let about = connection.as_pointer().cast();
        self.trace(SQLITE_TRACE_CLOSE, about, std::ptr::null_mut());
        self.trace.set(None, std::ptr::null_mut());
        self.text_trace.set(None, std::ptr::null_mut());
        self.profile.set(None, std::ptr::null_mut());
        self.commit.set(None, std::ptr::null_mut());
        self.rollback.set(None, std::ptr::null_mut());
        self.update.set(None, std::ptr::null_mut());
        self.preupdate.set(None, std::ptr::null_mut());
        self.log.set(None, std::ptr::null_mut());
        self.authorizer.set(None, std::ptr::null_mut());
    }

    /// Tells the log hook of commits a statement made.
    pub(crate) fn after_commit(&self, connection: &Sqlite3) -> Result<(), c_int> {
        if !self.committed.replace(false) {
            return Ok(());
        }
        let Some((function, argument)) = self.log.get() else {
            return Ok(());
        };
        let Some(pages) = crate::serial::log_pages(connection) else {
            return Ok(());
        };
        let db = connection.as_pointer();
        match call!(function, argument, db, c"main".as_ptr(), pages) {
            SQLITE_OK => Ok(()),
            code => Err(code),
        }
    }

    pub(crate) fn apply_busy_handler(&self, connection: &Sqlite3) {
        let milliseconds = self.busy_milliseconds.get();
        let handler = match self.busy.get() {
            Some((function, argument)) => Some(Rc::new(move |asked: u32| {
                call!(function, argument, as_int(asked as usize)) != 0
            }) as Rc<dyn Fn(u32) -> bool>),
            None if milliseconds > 0 => Some(waiting(milliseconds)),
            None => None,
        };
        connection.set_busy_handler(handler);
    }

    pub(crate) fn set_busy_timeout(&self, connection: &Sqlite3, milliseconds: c_int) {
        self.busy.set(None, std::ptr::null_mut());
        self.busy_milliseconds.set(milliseconds.max(0));
        self.apply_busy_handler(connection);
    }

    /// Runs `work`, whose changes come from a blob handle writing a column.
    pub(crate) fn as_blob_write<T>(&self, column: usize, work: impl FnOnce() -> T) -> T {
        self.blob_column.set(Some(column));
        let done = work();
        self.blob_column.set(None);
        done
    }

    fn changed_value(
        &self,
        column: c_int,
        answer: *mut *mut Sqlite3Value,
        row: impl Fn(&Change) -> &[Sqlite3Value],
    ) -> c_int {
        let change = self.change.borrow();
        let Some(change) = change.as_ref() else {
            return SQLITE_MISUSE;
        };
        let row = row(change);
        if row.is_empty() {
            return SQLITE_MISUSE;
        }
        match usize::try_from(column)
            .ok()
            .and_then(|column| row.get(column))
        {
            Some(value) => {
                put!(answer, std::ptr::from_ref(value).cast_mut());
                SQLITE_OK
            }
            None => SQLITE_RANGE,
        }
    }
}

/// Answers the argument a hook had before `set` replaced it, and tells the session.
fn replaced(connection: &Sqlite3, set: impl FnOnce(&Hooks) -> *mut c_void) -> *mut c_void {
    let before = set(&connection.hooks);
    connection.watch();
    before
}

c_api! {
    /// Has `function` asked before each commit, which other than 0 turns into a rollback;
    /// answers the argument of the one before.
    fn sqlite3_commit_hook(
        db: *mut Sqlite3,
        function: CommitCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        let connection = enter!(db, std::ptr::null_mut());
        replaced(&connection, |hooks| hooks.commit.set(function, argument))
    }

    /// Has `function` told of each rollback; answers the argument of the one before.
    fn sqlite3_rollback_hook(
        db: *mut Sqlite3,
        function: RollbackCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        let connection = enter!(db, std::ptr::null_mut());
        replaced(&connection, |hooks| hooks.rollback.set(function, argument))
    }

    /// Has `function` told of each row a statement inserts, updates or deletes in a table with
    /// rowids, when the statement ends; answers the argument of the one before.
    fn sqlite3_update_hook(
        db: *mut Sqlite3,
        function: UpdateCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        let connection = enter!(db, std::ptr::null_mut());
        replaced(&connection, |hooks| hooks.update.set(function, argument))
    }

    /// Has `function` told of each changed row with its values at hand (see
    /// [`sqlite3_preupdate_old`]), before the change is committed; answers the argument of the
    /// one before.
    fn sqlite3_preupdate_hook(
        db: *mut Sqlite3,
        function: PreupdateCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        let connection = enter!(db, std::ptr::null_mut());
        replaced(&connection, |hooks| hooks.preupdate.set(function, argument))
    }

    /// The value a column had before the change a preupdate hook is told of.
    fn sqlite3_preupdate_old(
        db: *mut Sqlite3,
        column: c_int,
        answer: *mut *mut Sqlite3Value,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.hooks.changed_value(column, answer, |change| &change.before)
    }

    /// The value a column has after the change a preupdate hook is told of.
    fn sqlite3_preupdate_new(
        db: *mut Sqlite3,
        column: c_int,
        answer: *mut *mut Sqlite3Value,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.hooks.changed_value(column, answer, |change| &change.after)
    }

    /// The number of columns of the changed row.
    fn sqlite3_preupdate_count(db: *mut Sqlite3) -> c_int {
        let connection = enter!(db, 0);
        let change = connection.hooks.change.borrow();
        change.as_ref().map_or(0, |change| as_int(change.width))
    }

    /// How many triggers the change was made inside.
    fn sqlite3_preupdate_depth(db: *mut Sqlite3) -> c_int {
        let connection = enter!(db, 0);
        let change = connection.hooks.change.borrow();
        change.as_ref().map_or(0, |change| as_int(change.depth))
    }

    /// The column a blob handle is writing, -1 for any other change.
    fn sqlite3_preupdate_blobwrite(db: *mut Sqlite3) -> c_int {
        enter!(db, -1).hooks.blob_column.get().map_or(-1, as_int)
    }

    /// Has `function` told of each commit into the write-ahead log and the log's length; answers
    /// the argument of the one before.
    fn sqlite3_wal_hook(
        db: *mut Sqlite3,
        function: LogCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        let connection = enter!(db, std::ptr::null_mut());
        replaced(&connection, |hooks| hooks.log.set(function, argument))
    }

    /// Has `function` asked, when a statement is prepared, whether it may do each thing it
    /// would: `SQLITE_DENY` fails it, and `SQLITE_IGNORE` makes a column read as NULL or leaves
    /// the action out.
    fn sqlite3_set_authorizer(
        db: *mut Sqlite3,
        function: AuthorizerCallback,
        argument: *mut c_void,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.hooks.authorizer.set(function, argument);
        SQLITE_OK
    }

    /// Has `function` told of the events in `mask`: a statement's start, its end with the time
    /// it took, each row, and the connection's end.
    fn sqlite3_trace_v2(
        db: *mut Sqlite3,
        mask: c_uint,
        function: TraceCallback,
        argument: *mut c_void,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let hooks = &connection.hooks;
        let function = function.filter(|_| mask != 0);
        hooks.traced.set(if function.is_some() { mask } else { 0 });
        hooks.trace.set(function, argument);
        hooks.text_trace.set(None, std::ptr::null_mut());
        SQLITE_OK
    }

    /// Has `function` told of each statement's text, with its values in it, as it starts;
    /// answers the argument of the one before.
    fn sqlite3_trace(
        db: *mut Sqlite3,
        function: TextTraceCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        enter!(db, std::ptr::null_mut()).hooks.text_trace.set(function, argument)
    }

    /// Has `function` told of each statement's text and the nanoseconds it took; answers the
    /// argument of the one before.
    fn sqlite3_profile(
        db: *mut Sqlite3,
        function: ProfileCallback,
        argument: *mut c_void,
    ) -> *mut c_void {
        enter!(db, std::ptr::null_mut()).hooks.profile.set(function, argument)
    }

    /// Has `function` asked after about every `steps` steps of a running statement whether to
    /// stop it, which other than 0 does.
    fn sqlite3_progress_handler(
        db: *mut Sqlite3,
        steps: c_int,
        function: ProgressCallback,
        argument: *mut c_void,
    ) {
        let connection = enter!(db, ());
        let function = function.filter(|_| steps > 0);
        connection.hooks.progress_every.set(steps);
        connection.hooks.progress.set(function, argument);
    }

    /// Has `function` asked, while another connection writes, whether to try again; 0 gives up
    /// with `SQLITE_BUSY`. It takes the place of [`sqlite3_busy_timeout`].
    fn sqlite3_busy_handler(
        db: *mut Sqlite3,
        function: BusyCallback,
        argument: *mut c_void,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.hooks.busy_milliseconds.set(0);
        connection.hooks.busy.set(function, argument);
        connection.hooks.apply_busy_handler(&connection);
        SQLITE_OK
    }

    /// Waits up to `milliseconds` for another connection's write to end; at 0, the start, a
    /// statement answers `SQLITE_BUSY` at once.
    fn sqlite3_busy_timeout(db: *mut Sqlite3, milliseconds: c_int) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.hooks.set_busy_timeout(&connection, milliseconds);
        SQLITE_OK
    }

    /// Sets how long to block for a lock, which here is how long to wait for a writer.
    fn sqlite3_setlk_timeout(db: *mut Sqlite3, milliseconds: c_int, _flags: c_int) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        if milliseconds < -1 {
            return SQLITE_RANGE;
        }
        let milliseconds = if milliseconds < 0 { c_int::MAX } else { milliseconds };
        connection.hooks.set_busy_timeout(&connection, milliseconds);
        SQLITE_OK
    }

    /// Would have `function` say how many unused pages a commit gives back in full auto-vacuum;
    /// every one is given back, so the function is kept, and freed, but not asked.
    fn sqlite3_autovacuum_pages(
        db: *mut Sqlite3,
        function: PagesCallback,
        argument: *mut c_void,
        destroy: Destructor,
    ) -> c_int {
        let Some(connection) = live!(db) else {
            release(destroy, argument);
            return SQLITE_MISUSE;
        };
        connection.mutex.enter();
        let hook = function.map(|_| PagesHook { argument, destroy });
        let before = connection.hooks.pages.replace(hook);
        connection.mutex.leave();
        drop(before);
        SQLITE_OK
    }

    /// Has `function` told once a lock of another connection to a shared cache is free. A
    /// connection here never waits for one, so it is told at once.
    fn sqlite3_unlock_notify(
        db: *mut Sqlite3,
        function: UnlockCallback,
        argument: *mut c_void,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        drop(connection);
        if let Some(function) = function {
            let mut arguments = [argument];
            call!(function, arguments.as_mut_ptr(), 1);
        }
        SQLITE_OK
    }
}
