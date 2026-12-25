//! Settings of the library and of a connection, and the figures both keep.

use crate::abi::{c_api, c_api_safe, live, put};
use crate::codes::*;
use crate::connection::{Sqlite3, enter};
use crate::memory::{copy_text, figures};
use crate::serial::pragma_number;
use std::ffi::{VaList, c_char, c_int, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static READS_URIS: AtomicBool = AtomicBool::new(false);
static SHARES_CACHE: AtomicBool = AtomicBool::new(false);
static MAKES_SQLITE_FILES: AtomicBool = AtomicBool::new(false);

const CONFIG_LOG: c_int = 16;
const CONFIG_URI: c_int = 17;
/// EggDB's own setting: whether new files are made in SQLite's format.
const CONFIG_SQLITE_FILES: c_int = 10_000;

const MAIN_NAME: c_int = 1000;
const LOOKASIDE: c_int = 1001;
const ENABLE_FKEY: c_int = 1002;
/// The setting that has triggers fire.
pub(crate) const ENABLE_TRIGGER: c_int = 1003;
const ENABLE_LOAD_EXTENSION: c_int = 1005;
const NO_CHECKPOINT_ON_CLOSE: c_int = 1006;
/// The setting that has the next `VACUUM` empty the database.
pub(crate) const RESET_DATABASE: c_int = 1009;
const WRITABLE_SCHEMA: c_int = 1011;
const LEGACY_ALTER_TABLE: c_int = 1012;
const DQS_DML: c_int = 1013;
const DQS_DDL: c_int = 1014;
const ENABLE_VIEW: c_int = 1015;
const TRUSTED_SCHEMA: c_int = 1017;
const REVERSE_SCANORDER: c_int = 1019;
const ATTACH_CREATE: c_int = 1020;
const ATTACH_WRITE: c_int = 1021;
const COMMENTS: c_int = 1022;
const LAST_SWITCH: c_int = 1024;

/// Whether every file name that starts with `file:` is a URI.
pub(crate) fn reads_uris() -> bool {
    READS_URIS.load(Relaxed)
}

/// Whether connections share named memory databases without being asked to.
pub(crate) fn shares_cache() -> bool {
    SHARES_CACHE.load(Relaxed)
}

/// Whether new files are made in SQLite's format without a URI asking for it.
pub(crate) fn makes_sqlite_files() -> bool {
    MAKES_SQLITE_FILES.load(Relaxed)
}

/// # Safety
/// The next argument is an `int`.
unsafe fn next_int(arguments: &mut VaList<'_>) -> c_int {
    // SAFETY: the caller says an int is next.
    unsafe { arguments.next_arg::<c_int>() }
}

/// # Safety
/// The next argument is a pointer.
unsafe fn next_pointer(arguments: &mut VaList<'_>) -> *mut c_void {
    // SAFETY: the caller says a pointer is next.
    unsafe { arguments.next_arg::<*mut c_void>() }
}

type LogCallback = unsafe extern "C" fn(*mut c_void, c_int, *const c_char);

/// Sets how the library works for every connection: `SQLITE_CONFIG_URI` and `SQLITE_CONFIG_LOG`
/// take effect, the settings of SQLite's memory and caches are accepted and change nothing, and
/// those that ask for a table of functions are refused.
///
/// # Safety
/// The arguments are those SQLite's interface names for `setting`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_config(setting: c_int, mut arguments: ...) -> c_int {
    match setting {
        CONFIG_URI => {
            // SAFETY: this setting takes an int.
            let on = unsafe { next_int(&mut arguments) };
            READS_URIS.store(on != 0, Relaxed);
        }
        CONFIG_SQLITE_FILES => {
            // SAFETY: this setting takes an int.
            let on = unsafe { next_int(&mut arguments) };
            MAKES_SQLITE_FILES.store(on != 0, Relaxed);
        }
        CONFIG_LOG => {
            // SAFETY: this setting takes a function, passed as a pointer.
            let function = unsafe { next_pointer(&mut arguments) };
            // SAFETY: a data pointer follows the function.
            let argument = unsafe { next_pointer(&mut arguments) };
            // SAFETY: the pointer is NULL or a function of this type, as the setting asks.
            let function: Option<LogCallback> = unsafe { std::mem::transmute(function) };
            crate::system::set_log(function, argument);
        }
        5 | 11 | 15 | 19 => return SQLITE_ERROR,
        1..=30 => {}
        _ => return SQLITE_ERROR,
    }
    SQLITE_OK
}

/// How a switch of a connection is kept.
enum Switch {
    /// By a pragma of this name.
    Pragma(&'static str),
    /// By a number the library keeps and acts on.
    Kept,
    /// By the session, which leaves triggers out while it is off.
    Triggers,
    /// Not at all: it stays at this.
    Fixed(c_int),
}

fn switch(setting: c_int) -> Switch {
    match setting {
        ENABLE_FKEY => Switch::Pragma("foreign_keys"),
        WRITABLE_SCHEMA => Switch::Pragma("writable_schema"),
        LEGACY_ALTER_TABLE => Switch::Pragma("legacy_alter_table"),
        TRUSTED_SCHEMA => Switch::Pragma("trusted_schema"),
        REVERSE_SCANORDER => Switch::Pragma("reverse_unordered_selects"),
        ENABLE_LOAD_EXTENSION | NO_CHECKPOINT_ON_CLOSE | RESET_DATABASE => Switch::Kept,
        ENABLE_TRIGGER => Switch::Triggers,
        DQS_DML | DQS_DDL | ENABLE_VIEW | ATTACH_CREATE | ATTACH_WRITE | COMMENTS => {
            Switch::Fixed(1)
        }
        _ => Switch::Fixed(0),
    }
}

/// Sets one of a connection's switches, or with a negative number asks for it, and answers how it
/// stands. A switch EggDB does not have stays as it is, which the answer tells.
///
/// # Safety
/// `db` is a live connection, and the arguments are those SQLite's interface names for `setting`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_config(
    db: *mut Sqlite3,
    setting: c_int,
    mut arguments: ...
) -> c_int {
    let connection = enter!(db, SQLITE_MISUSE);
    if setting == MAIN_NAME || setting == LOOKASIDE {
        return SQLITE_OK;
    }
    if !(ENABLE_FKEY..=LAST_SWITCH).contains(&setting) {
        return SQLITE_ERROR;
    }
    // SAFETY: a switch takes an int.
    let wanted = unsafe { next_int(&mut arguments) };
    // SAFETY: a pointer to an int for the answer follows.
    let answer = unsafe { next_pointer(&mut arguments) }.cast::<c_int>();
    let now = match switch(setting) {
        Switch::Fixed(value) => value,
        Switch::Triggers => {
            if wanted >= 0 {
                connection.set_triggers(wanted > 0);
                connection
                    .options
                    .borrow_mut()
                    .insert(setting, c_int::from(wanted > 0));
            }
            c_int::from(connection.has_triggers())
        }
        Switch::Kept => {
            let mut options = connection.options.borrow_mut();
            if wanted >= 0 {
                options.insert(setting, c_int::from(wanted > 0));
            }
            let now = options.get(&setting).copied().unwrap_or(0);
            if setting == ENABLE_LOAD_EXTENSION {
                connection.may_load_extensions.set(now != 0);
            }
            now
        }
        Switch::Pragma(name) => {
            if wanted >= 0 {
                let sql = format!("PRAGMA {name} = {}", c_int::from(wanted > 0));
                if let Err(code) = connection.rows(&sql, &[]) {
                    return code;
                }
            }
            pragma_number(&connection, name).map_or(0, |value| c_int::from(value != 0))
        }
    };
    put!(answer, now);
    SQLITE_OK
}

/// Helps SQLite's own tests; 0 for every request.
///
/// # Safety
/// The arguments are those SQLite's interface names for `request`; none is read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_test_control(_request: c_int, _arguments: ...) -> c_int {
    0
}

fn connection_figures(connection: &Sqlite3, kind: c_int) -> Option<(i64, i64)> {
    let stats = || connection.engine().database.stats().ok();
    let bytes = |pages: usize, page: usize| i64::try_from(pages * page).unwrap_or(i64::MAX);
    let whole = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
    Some(match kind {
        1 | 11 => (
            stats().map_or(0, |stats| bytes(stats.cached_pages, stats.page_size)),
            0,
        ),
        2 => {
            let sql = "SELECT total(length(sql)) FROM sqlite_schema";
            let rows = connection.rows(sql, &[]).ok();
            let length = rows.and_then(|rows| Some(rows.first()?.first()?.integer()));
            (length.unwrap_or(0), 0)
        }
        3 => {
            let count = connection.statements.borrow().len();
            (bytes(count, size_of::<crate::statement::Sqlite3Stmt>()), 0)
        }
        7 => (stats().map_or(0, |stats| whole(stats.cache_hits)), 0),
        8 => (stats().map_or(0, |stats| whole(stats.cache_misses)), 0),
        0 | 4..=6 | 9 | 10 | 12..=14 => (0, 0),
        _ => return None,
    })
}

fn narrow(number: i64) -> c_int {
    c_int::try_from(number).unwrap_or(c_int::MAX)
}

const DATA_VERSION: c_int = 35;
const HAS_MOVED: c_int = 20;
const LOCK_STATE: c_int = 1;
const RESERVE_BYTES: c_int = 38;
const SIZE_LIMIT: c_int = 36;
const VFS_NAME: c_int = 12;
const FILE_POINTER: c_int = 7;
const VFS_POINTER: c_int = 27;
const PERSIST_WAL: c_int = 10;
const POWERSAFE_OVERWRITE: c_int = 13;
const MMAP_SIZE: c_int = 18;

c_api_safe! {
    /// Whether connections share named memory databases and caches without asking for it one by
    /// one; those of one program to the same file always share it.
    fn sqlite3_enable_shared_cache(on: c_int) -> c_int {
        SHARES_CACHE.store(on != 0, Relaxed);
        SQLITE_OK
    }
}

c_api! {
    /// A figure of the library's: what it is now and the most it was; `reset` starts the most
    /// again from now.
    fn sqlite3_status64(
        kind: c_int,
        now: *mut i64,
        most: *mut i64,
        reset: c_int,
    ) -> c_int {
        let Some(found) = figures(kind, reset != 0) else {
            return SQLITE_MISUSE;
        };
        put!(now, found.0);
        put!(most, found.1);
        SQLITE_OK
    }

    /// [`sqlite3_status64`] with 32-bit numbers.
    fn sqlite3_status(
        kind: c_int,
        now: *mut c_int,
        most: *mut c_int,
        reset: c_int,
    ) -> c_int {
        let Some(found) = figures(kind, reset != 0) else {
            return SQLITE_MISUSE;
        };
        put!(now, narrow(found.0));
        put!(most, narrow(found.1));
        SQLITE_OK
    }

    /// A figure of a connection's: the memory its cache, schema or statements take, or how often
    /// a page was in the cache or not.
    fn sqlite3_db_status64(
        db: *mut Sqlite3,
        kind: c_int,
        now: *mut i64,
        most: *mut i64,
        _reset: c_int,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let Some(found) = connection_figures(&connection, kind) else {
            return SQLITE_ERROR;
        };
        put!(now, found.0);
        put!(most, found.1);
        SQLITE_OK
    }

    /// [`sqlite3_db_status64`] with 32-bit numbers.
    fn sqlite3_db_status(
        db: *mut Sqlite3,
        kind: c_int,
        now: *mut c_int,
        most: *mut c_int,
        _reset: c_int,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let Some(found) = connection_figures(&connection, kind) else {
            return SQLITE_ERROR;
        };
        put!(now, narrow(found.0));
        put!(most, narrow(found.1));
        SQLITE_OK
    }

    /// Asks the file of a connection's database something; `SQLITE_NOTFOUND` for what it does
    /// not know.
    fn sqlite3_file_control(
        db: *mut Sqlite3,
        schema: *const c_char,
        request: c_int,
        argument: *mut c_void,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        if !connection.is_main(schema) {
            return SQLITE_ERROR;
        }
        let number = argument.cast::<c_int>();
        let asked = live!(number).copied().unwrap_or(-1);
        match request {
            DATA_VERSION => {
                let version = pragma_number(&connection, "data_version").unwrap_or(0);
                put!(argument.cast::<u32>(), version as u32);
            }
            LOCK_STATE => {
                let is_writing = connection.engine().has_open_write();
                put!(number, if is_writing { SQLITE_LOCK_RESERVED } else { SQLITE_LOCK_NONE });
            }
            HAS_MOVED => {
                let database = Arc::clone(&connection.engine().database);
                let is_gone = !connection.is_memory() && !database.path().exists();
                put!(number, c_int::from(is_gone));
            }
            PERSIST_WAL | POWERSAFE_OVERWRITE => {
                let mut options = connection.options.borrow_mut();
                if asked >= 0 {
                    options.insert(request, c_int::from(asked > 0));
                }
                let otherwise = c_int::from(request == POWERSAFE_OVERWRITE);
                put!(number, options.get(&request).copied().unwrap_or(otherwise));
            }
            RESERVE_BYTES => put!(number, 0),
            SIZE_LIMIT => put!(argument.cast::<i64>(), i64::MAX),
            MMAP_SIZE => put!(argument.cast::<i64>(), 0),
            VFS_NAME => {
                let name = crate::vfs::default_name();
                put!(argument.cast::<*mut c_char>(), copy_text(name.to_bytes()));
            }
            VFS_POINTER => put!(argument.cast::<*mut crate::vfs::Sqlite3Vfs>(), {
                // SAFETY: NULL asks for the default file system.
                unsafe { crate::vfs::sqlite3_vfs_find(std::ptr::null()) }
            }),
            FILE_POINTER => put!(argument.cast::<*mut c_void>(), std::ptr::null_mut()),
            5 | 6 | 8 | 11 | 34 | 42 | 44 => {}
            _ => return SQLITE_NOTFOUND,
        }
        SQLITE_OK
    }

    /// Whether the program may load extensions on the connection, with
    /// [`sqlite3_load_extension`](crate::sqlite3_load_extension); not at first.
    fn sqlite3_enable_load_extension(db: *mut Sqlite3, on: c_int) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        connection.may_load_extensions.set(on != 0);
        let mut options = connection.options.borrow_mut();
        options.insert(ENABLE_LOAD_EXTENSION, c_int::from(on != 0));
        SQLITE_OK
    }
}
