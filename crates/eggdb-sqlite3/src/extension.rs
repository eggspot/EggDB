//! Extensions: code of another library that defines functions, tables and the rest on a
//! connection, through a table of this library's functions, `sqlite3_api_routines`.

use crate::abi::{c_api, call, live, put, text_in};
use crate::codes::*;
use crate::connection::{Held, Sqlite3, enter};
use crate::memory::{copy_text, free};
use crate::*;
use eggdb_platform::dynamic_library::DynamicLibrary;
use std::ffi::{CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

const ENTRY: &str = "sqlite3_extension_init";
const LOAD_PERMANENTLY: c_int = 256;

#[cfg(windows)]
const ENDING: &str = "dll";
#[cfg(target_vendor = "apple")]
const ENDING: &str = "dylib";
#[cfg(not(any(windows, target_vendor = "apple")))]
const ENDING: &str = "so";

/// An extension's start: it defines what it has on the connection.
pub type ExtensionEntry =
    unsafe extern "C" fn(*mut Sqlite3, *mut *mut c_char, *const c_void) -> c_int;

const ROUTINES: usize = 279;

/// This library's functions in the order an extension expects them.
fn routines() -> *const c_void {
    static ROUTINE_TABLE: OnceLock<[usize; ROUTINES]> = OnceLock::new();
    let table = ROUTINE_TABLE.get_or_init(|| {
        [
            sqlite3_aggregate_context as *const () as usize,
            sqlite3_aggregate_count as *const () as usize,
            sqlite3_bind_blob as *const () as usize,
            sqlite3_bind_double as *const () as usize,
            sqlite3_bind_int as *const () as usize,
            sqlite3_bind_int64 as *const () as usize,
            sqlite3_bind_null as *const () as usize,
            sqlite3_bind_parameter_count as *const () as usize,
            sqlite3_bind_parameter_index as *const () as usize,
            sqlite3_bind_parameter_name as *const () as usize,
            sqlite3_bind_text as *const () as usize,
            sqlite3_bind_text16 as *const () as usize,
            sqlite3_bind_value as *const () as usize,
            sqlite3_busy_handler as *const () as usize,
            sqlite3_busy_timeout as *const () as usize,
            sqlite3_changes as *const () as usize,
            sqlite3_close as *const () as usize,
            sqlite3_collation_needed as *const () as usize,
            sqlite3_collation_needed16 as *const () as usize,
            sqlite3_column_blob as *const () as usize,
            sqlite3_column_bytes as *const () as usize,
            sqlite3_column_bytes16 as *const () as usize,
            sqlite3_column_count as *const () as usize,
            sqlite3_column_database_name as *const () as usize,
            sqlite3_column_database_name16 as *const () as usize,
            sqlite3_column_decltype as *const () as usize,
            sqlite3_column_decltype16 as *const () as usize,
            sqlite3_column_double as *const () as usize,
            sqlite3_column_int as *const () as usize,
            sqlite3_column_int64 as *const () as usize,
            sqlite3_column_name as *const () as usize,
            sqlite3_column_name16 as *const () as usize,
            sqlite3_column_origin_name as *const () as usize,
            sqlite3_column_origin_name16 as *const () as usize,
            sqlite3_column_table_name as *const () as usize,
            sqlite3_column_table_name16 as *const () as usize,
            sqlite3_column_text as *const () as usize,
            sqlite3_column_text16 as *const () as usize,
            sqlite3_column_type as *const () as usize,
            sqlite3_column_value as *const () as usize,
            sqlite3_commit_hook as *const () as usize,
            sqlite3_complete as *const () as usize,
            sqlite3_complete16 as *const () as usize,
            sqlite3_create_collation as *const () as usize,
            sqlite3_create_collation16 as *const () as usize,
            sqlite3_create_function as *const () as usize,
            sqlite3_create_function16 as *const () as usize,
            sqlite3_create_module as *const () as usize,
            sqlite3_data_count as *const () as usize,
            sqlite3_db_handle as *const () as usize,
            sqlite3_declare_vtab as *const () as usize,
            sqlite3_enable_shared_cache as *const () as usize,
            sqlite3_errcode as *const () as usize,
            sqlite3_errmsg as *const () as usize,
            sqlite3_errmsg16 as *const () as usize,
            sqlite3_exec as *const () as usize,
            sqlite3_expired as *const () as usize,
            sqlite3_finalize as *const () as usize,
            sqlite3_free as *const () as usize,
            sqlite3_free_table as *const () as usize,
            sqlite3_get_autocommit as *const () as usize,
            sqlite3_get_auxdata as *const () as usize,
            sqlite3_get_table as *const () as usize,
            sqlite3_global_recover as *const () as usize,
            sqlite3_interrupt as *const () as usize,
            sqlite3_last_insert_rowid as *const () as usize,
            sqlite3_libversion as *const () as usize,
            sqlite3_libversion_number as *const () as usize,
            sqlite3_malloc as *const () as usize,
            sqlite3_mprintf as *const () as usize,
            sqlite3_open as *const () as usize,
            sqlite3_open16 as *const () as usize,
            sqlite3_prepare as *const () as usize,
            sqlite3_prepare16 as *const () as usize,
            sqlite3_profile as *const () as usize,
            sqlite3_progress_handler as *const () as usize,
            sqlite3_realloc as *const () as usize,
            sqlite3_reset as *const () as usize,
            sqlite3_result_blob as *const () as usize,
            sqlite3_result_double as *const () as usize,
            sqlite3_result_error as *const () as usize,
            sqlite3_result_error16 as *const () as usize,
            sqlite3_result_int as *const () as usize,
            sqlite3_result_int64 as *const () as usize,
            sqlite3_result_null as *const () as usize,
            sqlite3_result_text as *const () as usize,
            sqlite3_result_text16 as *const () as usize,
            sqlite3_result_text16be as *const () as usize,
            sqlite3_result_text16le as *const () as usize,
            sqlite3_result_value as *const () as usize,
            sqlite3_rollback_hook as *const () as usize,
            sqlite3_set_authorizer as *const () as usize,
            sqlite3_set_auxdata as *const () as usize,
            sqlite3_snprintf as *const () as usize,
            sqlite3_step as *const () as usize,
            sqlite3_table_column_metadata as *const () as usize,
            sqlite3_thread_cleanup as *const () as usize,
            sqlite3_total_changes as *const () as usize,
            sqlite3_trace as *const () as usize,
            sqlite3_transfer_bindings as *const () as usize,
            sqlite3_update_hook as *const () as usize,
            sqlite3_user_data as *const () as usize,
            sqlite3_value_blob as *const () as usize,
            sqlite3_value_bytes as *const () as usize,
            sqlite3_value_bytes16 as *const () as usize,
            sqlite3_value_double as *const () as usize,
            sqlite3_value_int as *const () as usize,
            sqlite3_value_int64 as *const () as usize,
            sqlite3_value_numeric_type as *const () as usize,
            sqlite3_value_text as *const () as usize,
            sqlite3_value_text16 as *const () as usize,
            sqlite3_value_text16be as *const () as usize,
            sqlite3_value_text16le as *const () as usize,
            sqlite3_value_type as *const () as usize,
            sqlite3_vmprintf as *const () as usize,
            sqlite3_overload_function as *const () as usize,
            sqlite3_prepare_v2 as *const () as usize,
            sqlite3_prepare16_v2 as *const () as usize,
            sqlite3_clear_bindings as *const () as usize,
            sqlite3_create_module_v2 as *const () as usize,
            sqlite3_bind_zeroblob as *const () as usize,
            sqlite3_blob_bytes as *const () as usize,
            sqlite3_blob_close as *const () as usize,
            sqlite3_blob_open as *const () as usize,
            sqlite3_blob_read as *const () as usize,
            sqlite3_blob_write as *const () as usize,
            sqlite3_create_collation_v2 as *const () as usize,
            sqlite3_file_control as *const () as usize,
            sqlite3_memory_highwater as *const () as usize,
            sqlite3_memory_used as *const () as usize,
            sqlite3_mutex_alloc as *const () as usize,
            sqlite3_mutex_enter as *const () as usize,
            sqlite3_mutex_free as *const () as usize,
            sqlite3_mutex_leave as *const () as usize,
            sqlite3_mutex_try as *const () as usize,
            sqlite3_open_v2 as *const () as usize,
            sqlite3_release_memory as *const () as usize,
            sqlite3_result_error_nomem as *const () as usize,
            sqlite3_result_error_toobig as *const () as usize,
            sqlite3_sleep as *const () as usize,
            sqlite3_soft_heap_limit as *const () as usize,
            sqlite3_vfs_find as *const () as usize,
            sqlite3_vfs_register as *const () as usize,
            sqlite3_vfs_unregister as *const () as usize,
            sqlite3_threadsafe as *const () as usize,
            sqlite3_result_zeroblob as *const () as usize,
            sqlite3_result_error_code as *const () as usize,
            sqlite3_test_control as *const () as usize,
            sqlite3_randomness as *const () as usize,
            sqlite3_context_db_handle as *const () as usize,
            sqlite3_extended_result_codes as *const () as usize,
            sqlite3_limit as *const () as usize,
            sqlite3_next_stmt as *const () as usize,
            sqlite3_sql as *const () as usize,
            sqlite3_status as *const () as usize,
            sqlite3_backup_finish as *const () as usize,
            sqlite3_backup_init as *const () as usize,
            sqlite3_backup_pagecount as *const () as usize,
            sqlite3_backup_remaining as *const () as usize,
            sqlite3_backup_step as *const () as usize,
            sqlite3_compileoption_get as *const () as usize,
            sqlite3_compileoption_used as *const () as usize,
            sqlite3_create_function_v2 as *const () as usize,
            sqlite3_db_config as *const () as usize,
            sqlite3_db_mutex as *const () as usize,
            sqlite3_db_status as *const () as usize,
            sqlite3_extended_errcode as *const () as usize,
            sqlite3_log as *const () as usize,
            sqlite3_soft_heap_limit64 as *const () as usize,
            sqlite3_sourceid as *const () as usize,
            sqlite3_stmt_status as *const () as usize,
            sqlite3_strnicmp as *const () as usize,
            sqlite3_unlock_notify as *const () as usize,
            sqlite3_wal_autocheckpoint as *const () as usize,
            sqlite3_wal_checkpoint as *const () as usize,
            sqlite3_wal_hook as *const () as usize,
            sqlite3_blob_reopen as *const () as usize,
            sqlite3_vtab_config as *const () as usize,
            sqlite3_vtab_on_conflict as *const () as usize,
            sqlite3_close_v2 as *const () as usize,
            sqlite3_db_filename as *const () as usize,
            sqlite3_db_readonly as *const () as usize,
            sqlite3_db_release_memory as *const () as usize,
            sqlite3_errstr as *const () as usize,
            sqlite3_stmt_busy as *const () as usize,
            sqlite3_stmt_readonly as *const () as usize,
            sqlite3_stricmp as *const () as usize,
            sqlite3_uri_boolean as *const () as usize,
            sqlite3_uri_int64 as *const () as usize,
            sqlite3_uri_parameter as *const () as usize,
            sqlite3_vsnprintf as *const () as usize,
            sqlite3_wal_checkpoint_v2 as *const () as usize,
            sqlite3_auto_extension as *const () as usize,
            sqlite3_bind_blob64 as *const () as usize,
            sqlite3_bind_text64 as *const () as usize,
            sqlite3_cancel_auto_extension as *const () as usize,
            sqlite3_load_extension as *const () as usize,
            sqlite3_malloc64 as *const () as usize,
            sqlite3_msize as *const () as usize,
            sqlite3_realloc64 as *const () as usize,
            sqlite3_reset_auto_extension as *const () as usize,
            sqlite3_result_blob64 as *const () as usize,
            sqlite3_result_text64 as *const () as usize,
            sqlite3_strglob as *const () as usize,
            sqlite3_value_dup as *const () as usize,
            sqlite3_value_free as *const () as usize,
            sqlite3_result_zeroblob64 as *const () as usize,
            sqlite3_bind_zeroblob64 as *const () as usize,
            sqlite3_value_subtype as *const () as usize,
            sqlite3_result_subtype as *const () as usize,
            sqlite3_status64 as *const () as usize,
            sqlite3_strlike as *const () as usize,
            sqlite3_db_cacheflush as *const () as usize,
            sqlite3_system_errno as *const () as usize,
            sqlite3_trace_v2 as *const () as usize,
            sqlite3_expanded_sql as *const () as usize,
            sqlite3_set_last_insert_rowid as *const () as usize,
            sqlite3_prepare_v3 as *const () as usize,
            sqlite3_prepare16_v3 as *const () as usize,
            sqlite3_bind_pointer as *const () as usize,
            sqlite3_result_pointer as *const () as usize,
            sqlite3_value_pointer as *const () as usize,
            sqlite3_vtab_nochange as *const () as usize,
            sqlite3_value_nochange as *const () as usize,
            sqlite3_vtab_collation as *const () as usize,
            sqlite3_keyword_count as *const () as usize,
            sqlite3_keyword_name as *const () as usize,
            sqlite3_keyword_check as *const () as usize,
            sqlite3_str_new as *const () as usize,
            sqlite3_str_finish as *const () as usize,
            sqlite3_str_appendf as *const () as usize,
            sqlite3_str_vappendf as *const () as usize,
            sqlite3_str_append as *const () as usize,
            sqlite3_str_appendall as *const () as usize,
            sqlite3_str_appendchar as *const () as usize,
            sqlite3_str_reset as *const () as usize,
            sqlite3_str_errcode as *const () as usize,
            sqlite3_str_length as *const () as usize,
            sqlite3_str_value as *const () as usize,
            sqlite3_create_window_function as *const () as usize,
            sqlite3_normalized_sql as *const () as usize,
            sqlite3_stmt_isexplain as *const () as usize,
            sqlite3_value_frombind as *const () as usize,
            sqlite3_drop_modules as *const () as usize,
            sqlite3_hard_heap_limit64 as *const () as usize,
            sqlite3_uri_key as *const () as usize,
            sqlite3_filename_database as *const () as usize,
            sqlite3_filename_journal as *const () as usize,
            sqlite3_filename_wal as *const () as usize,
            sqlite3_create_filename as *const () as usize,
            sqlite3_free_filename as *const () as usize,
            sqlite3_database_file_object as *const () as usize,
            sqlite3_txn_state as *const () as usize,
            sqlite3_changes64 as *const () as usize,
            sqlite3_total_changes64 as *const () as usize,
            sqlite3_autovacuum_pages as *const () as usize,
            sqlite3_error_offset as *const () as usize,
            sqlite3_vtab_rhs_value as *const () as usize,
            sqlite3_vtab_distinct as *const () as usize,
            sqlite3_vtab_in as *const () as usize,
            sqlite3_vtab_in_first as *const () as usize,
            sqlite3_vtab_in_next as *const () as usize,
            sqlite3_deserialize as *const () as usize,
            sqlite3_serialize as *const () as usize,
            sqlite3_db_name as *const () as usize,
            sqlite3_value_encoding as *const () as usize,
            sqlite3_is_interrupted as *const () as usize,
            sqlite3_stmt_explain as *const () as usize,
            sqlite3_get_clientdata as *const () as usize,
            sqlite3_set_clientdata as *const () as usize,
            sqlite3_setlk_timeout as *const () as usize,
            sqlite3_set_errmsg as *const () as usize,
            sqlite3_db_status64 as *const () as usize,
            sqlite3_str_truncate as *const () as usize,
            sqlite3_str_free as *const () as usize,
            sqlite3_carray_bind as *const () as usize,
            sqlite3_carray_bind_v2 as *const () as usize,
            sqlite3_incomplete as *const () as usize,
            sqlite3_result_str as *const () as usize,
        ]
    });
    table.as_ptr().cast()
}

fn automatic() -> MutexGuard<'static, Vec<usize>> {
    static AUTOMATIC: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    AUTOMATIC.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs an extension's start on a connection; answers its code and message.
fn start(connection: &Sqlite3, entry: ExtensionEntry) -> (c_int, Option<String>) {
    let mut message: *mut c_char = std::ptr::null_mut();
    let db = connection.as_pointer();
    let code = call!(entry, db, &raw mut message, routines());
    let text = text_in!(message).map(str::to_owned);
    // SAFETY: SQLite's contract has an extension allocate its message with this library.
    unsafe { free(message.cast()) };
    (code, text)
}

/// Starts the extensions every new connection is to have.
pub(crate) fn start_automatic(connection: &Held<'_>) -> c_int {
    let entries = automatic().clone();
    for entry in entries {
        // SAFETY: only functions of this type are registered.
        let entry = unsafe { std::mem::transmute::<usize, ExtensionEntry>(entry) };
        let (code, message) = start(connection, entry);
        if code != SQLITE_OK {
            let message = message.unwrap_or_default();
            let message = format!("automatic extension loading failed: {message}");
            return connection.record(code, &message);
        }
    }
    SQLITE_OK
}

/// The name of the start that the library at `path` has when it is not called as usual: the
/// file's letters up to its first dot, without `lib`.
fn entry_of_file(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let name = name.strip_prefix("lib").unwrap_or(&name);
    let letters: String = name
        .chars()
        .take_while(|character| *character != '.')
        .filter(char::is_ascii_alphabetic)
        .collect();
    format!("sqlite3_{letters}_init")
}

fn library_at(path: &str) -> Result<(DynamicLibrary, PathBuf), String> {
    let mut first = String::new();
    for path in [
        PathBuf::from(path),
        PathBuf::from(format!("{path}.{ENDING}")),
    ] {
        // SAFETY: loading was turned on for the connection by the program, which vouches for
        // the extensions it names.
        match unsafe { DynamicLibrary::open(&path) } {
            Ok(library) => return Ok((library, path)),
            Err(message) if first.is_empty() => first = message,
            Err(_) => {}
        }
    }
    Err(first)
}

fn load(connection: &Sqlite3, path: &str, entry: Option<&str>) -> Result<(), String> {
    let (library, path) = library_at(path)?;
    let names = match entry {
        Some(entry) => vec![entry.to_owned()],
        None => vec![ENTRY.to_owned(), entry_of_file(&path)],
    };
    let found = names.iter().find_map(|name| {
        let name = CString::new(name.as_str()).ok()?;
        library.symbol(&name)
    });
    let Some(address) = found else {
        let name = names.last().cloned().unwrap_or_default();
        return Err(format!(
            "no entry point [{name}] in shared library [{}]",
            path.display()
        ));
    };
    // SAFETY: a library's start of this name is a function of this type.
    let entry = unsafe { std::mem::transmute::<*mut c_void, ExtensionEntry>(address) };
    let (code, message) = start(connection, entry);
    if code != SQLITE_OK && code != LOAD_PERMANENTLY {
        let message = message.unwrap_or_default();
        return Err(format!("error during initialization: {message}"));
    }
    library.keep();
    Ok(())
}

c_api! {
    /// Loads an extension's shared library and has it define what it has on the connection,
    /// which must allow it (see [`sqlite3_enable_load_extension`]). The library stays loaded.
    fn sqlite3_load_extension(
        db: *mut Sqlite3,
        path: *const c_char,
        entry: *const c_char,
        errmsg: *mut *mut c_char,
    ) -> c_int {
        put!(errmsg, std::ptr::null_mut());
        let connection = enter!(db, SQLITE_MISUSE);
        let loaded = if connection.may_load_extensions.get() {
            load(&connection, text_in!(path).unwrap_or_default(), text_in!(entry))
        } else {
            Err("not authorized".to_owned())
        };
        match loaded {
            Ok(()) => connection.succeeded(),
            Err(message) => {
                put!(errmsg, copy_text(message.as_bytes()));
                connection.record(SQLITE_ERROR, &message)
            }
        }
    }

    /// Has an extension started on every connection opened from now on.
    fn sqlite3_auto_extension(entry: Option<ExtensionEntry>) -> c_int {
        let Some(entry) = entry else {
            return SQLITE_MISUSE;
        };
        let mut entries = automatic();
        if !entries.contains(&(entry as usize)) {
            entries.push(entry as usize);
        }
        SQLITE_OK
    }

    /// Takes back what [`sqlite3_auto_extension`] did; 1 when it had.
    fn sqlite3_cancel_auto_extension(entry: Option<ExtensionEntry>) -> c_int {
        let mut entries = automatic();
        let before = entries.len();
        entries.retain(|known| Some(*known) != entry.map(|entry| entry as usize));
        c_int::from(entries.len() < before)
    }

    /// Takes back every [`sqlite3_auto_extension`].
    fn sqlite3_reset_auto_extension() {
        automatic().clear();
    }
}

/// The first of this library's functions in the table an extension gets, for tests.
#[cfg(test)]
fn routine(at: usize) -> usize {
    // SAFETY: the table has as many entries as the tests ask for.
    let place = unsafe { routines().cast::<usize>().add(at) };
    live!(place).copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_its_functions_where_extensions_look_for_them() {
        assert_eq!(routine(0), sqlite3_aggregate_context as *const () as usize);
        assert_eq!(
            routine(ROUTINES - 1),
            sqlite3_result_str as *const () as usize
        );
        assert!((0..ROUTINES).all(|at| routine(at) != 0));
    }

    #[test]
    fn a_library_names_its_start_after_its_file() {
        assert_eq!(
            entry_of_file(Path::new("/x/libMy_Ext2.1.so")),
            "sqlite3_myext_init"
        );
        assert_eq!(entry_of_file(Path::new("csv")), "sqlite3_csv_init");
    }
}
