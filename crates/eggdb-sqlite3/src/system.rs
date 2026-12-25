//! What SQLite's interface offers besides databases: comparing texts, random bytes, SQL's
//! keywords, and what the library is.

use crate::abi::{as_int, bytes_in, c_api, c_api_safe, call, put, text_in, units_of};
use crate::codes::*;
use crate::printf::formatted;
use crate::scan;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::sync::atomic::AtomicPtr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// The version of SQLite whose interface this is, as text that ends in NUL.
#[expect(
    non_upper_case_globals,
    reason = "programs link to the name SQLite gives it"
)]
#[unsafe(no_mangle)]
pub static sqlite3_version: [u8; 13] = *b"3.51.0-eggdb\0";

/// Where a program wants temporary files, for it to set and read back.
#[expect(
    non_upper_case_globals,
    reason = "programs link to the name SQLite gives it"
)]
#[unsafe(no_mangle)]
pub static sqlite3_temp_directory: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

/// Where a program wants databases without a directory, for it to set and read back.
#[expect(
    non_upper_case_globals,
    reason = "programs link to the name SQLite gives it"
)]
#[unsafe(no_mangle)]
pub static sqlite3_data_directory: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

const SOURCE_ID: &CStr = c"eggdb sqlite3 interface";

const COMPILE_OPTIONS: [&CStr; 14] = [
    c"ENABLE_CARRAY",
    c"ENABLE_COLUMN_METADATA",
    c"ENABLE_FTS5",
    c"ENABLE_MATH_FUNCTIONS",
    c"ENABLE_NORMALIZE",
    c"ENABLE_PREUPDATE_HOOK",
    c"ENABLE_SESSION",
    c"ENABLE_SNAPSHOT",
    c"ENABLE_UNLOCK_NOTIFY",
    c"MAX_ATTACHED=10",
    c"MAX_VARIABLE_NUMBER=32766",
    c"SOUNDEX",
    c"TEMP_STORE=2",
    c"THREADSAFE=1",
];

const KEYWORDS: &str = "ABORT ACTION ADD AFTER ALL ALTER ALWAYS ANALYZE AND AS ASC ATTACH \
AUTOINCREMENT BEFORE BEGIN BETWEEN BY CASCADE CASE CAST CHECK COLLATE COLUMN COMMIT CONFLICT \
CONSTRAINT CREATE CROSS CURRENT CURRENT_DATE CURRENT_TIME CURRENT_TIMESTAMP DATABASE DEFAULT \
DEFERRABLE DEFERRED DELETE DESC DETACH DISTINCT DO DROP EACH ELSE END ESCAPE EXCEPT EXCLUDE \
EXCLUSIVE EXISTS EXPLAIN FAIL FILTER FIRST FOLLOWING FOR FOREIGN FROM FULL GENERATED GLOB GROUP \
GROUPS HAVING IF IGNORE IMMEDIATE IN INDEX INDEXED INITIALLY INNER INSERT INSTEAD INTERSECT INTO \
IS ISNULL JOIN KEY LAST LEFT LIKE LIMIT MATCH MATERIALIZED NATURAL NO NOT NOTHING NOTNULL NULL \
NULLS OF OFFSET ON OR ORDER OTHERS OUTER OVER PARTITION PLAN PRAGMA PRECEDING PRIMARY QUERY RAISE \
RANGE RECURSIVE REFERENCES REGEXP REINDEX RELEASE RENAME REPLACE RESTRICT RETURNING RIGHT \
ROLLBACK ROW ROWS SAVEPOINT SELECT SET TABLE TEMP TEMPORARY THEN TIES TO TRANSACTION TRIGGER \
UNBOUNDED UNION UNIQUE UPDATE USING VACUUM VALUES VIEW VIRTUAL WHEN WHERE WINDOW WITH WITHOUT";

fn keywords() -> impl Iterator<Item = &'static str> {
    KEYWORDS.split_ascii_whitespace()
}

/// Fills `bytes` with bytes nobody can foresee, as far as the system gives them.
pub(crate) fn fill_random(bytes: &mut [u8]) {
    if eggdb_platform::secure_random::fill(bytes).is_ok() {
        return;
    }
    use std::hash::{BuildHasher, Hasher};
    let state = std::collections::hash_map::RandomState::new();
    for (at, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut hasher = state.build_hasher();
        hasher.write_usize(at);
        let random = hasher.finish().to_ne_bytes();
        chunk.copy_from_slice(&random[..chunk.len()]);
    }
}

/// The program's function for errors and what it is called with.
#[derive(Clone, Copy)]
struct LogFunction {
    function: unsafe extern "C" fn(*mut c_void, c_int, *const c_char),
    argument: *mut c_void,
}

// SAFETY: SQLite's contract asks that the function may be called from any thread.
unsafe impl Send for LogFunction {}

static LOG: Mutex<Option<LogFunction>> = Mutex::new(None);

/// Has `function` told of what [`sqlite3_log`] is called with.
pub(crate) fn set_log(
    function: Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_char)>,
    argument: *mut c_void,
) {
    let log = function.map(|function| LogFunction { function, argument });
    *LOG.lock().unwrap_or_else(PoisonError::into_inner) = log;
}

/// Tells the program's function for errors of one.
///
/// # Safety
/// The arguments are those `format`, text that ends in NUL, asks for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_log(code: c_int, format: *const c_char, mut arguments: ...) {
    let log = *LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(log) = log else {
        return;
    };
    // SAFETY: the caller passes what the format asks for.
    let text = unsafe { formatted(format, &mut arguments) };
    let text = CString::new(text).unwrap_or_default();
    call!(log.function, log.argument, code, text.as_ptr());
}

fn compared(first: &[u8], second: &[u8], most: usize) -> c_int {
    let folded = |text: &[u8], at: usize| {
        c_int::from(text.get(at).copied().unwrap_or(0).to_ascii_lowercase())
    };
    for at in 0..most.min(first.len().max(second.len())) {
        let difference = folded(first, at) - folded(second, at);
        if difference != 0 {
            return difference;
        }
    }
    0
}

fn compared_pointers(first: *const c_char, second: *const c_char, most: usize) -> c_int {
    match (bytes_in!(first, -1), bytes_in!(second, -1)) {
        (None, None) => 0,
        (None, _) => -1,
        (_, None) => 1,
        (Some(first), Some(second)) => compared(first, second, most),
    }
}

/// Whether `text` matches a `GLOB` pattern.
fn globs(pattern: &[char], text: &[char]) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return text.is_empty();
    };
    match first {
        '*' => (0..=text.len()).any(|skipped| globs(rest, &text[skipped..])),
        '?' => !text.is_empty() && globs(rest, &text[1..]),
        '[' => {
            let Some((&character, others)) = text.split_first() else {
                return false;
            };
            let negated = rest.first() == Some(&'^');
            let mut at = usize::from(negated);
            let mut found = false;
            let start = at;
            loop {
                match rest.get(at) {
                    None => return false,
                    Some(']') if at > start => break,
                    Some(&low) => match (rest.get(at + 1), rest.get(at + 2)) {
                        (Some('-'), Some(&high)) if high != ']' => {
                            found |= (low..=high).contains(&character);
                            at += 3;
                        }
                        _ => {
                            found |= low == character;
                            at += 1;
                        }
                    },
                }
            }
            found != negated && globs(&rest[at + 1..], others)
        }
        _ => text.first() == Some(&first) && globs(rest, &text[1..]),
    }
}

/// Whether `text` matches a `LIKE` pattern, letters of ASCII in either case.
fn likes(pattern: &[char], text: &[char], escape: Option<char>) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return text.is_empty();
    };
    if Some(first) == escape {
        return match (rest.split_first(), text.split_first()) {
            (Some((wanted, rest)), Some((found, text))) => {
                wanted.eq_ignore_ascii_case(found) && likes(rest, text, escape)
            }
            _ => false,
        };
    }
    match first {
        '%' => (0..=text.len()).any(|skipped| likes(rest, &text[skipped..], escape)),
        '_' => !text.is_empty() && likes(rest, &text[1..], escape),
        _ => {
            text.first()
                .is_some_and(|found| found.eq_ignore_ascii_case(&first))
                && likes(rest, &text[1..], escape)
        }
    }
}

fn characters(text: *const c_char) -> Option<Vec<char>> {
    let bytes = bytes_in!(text, -1)?;
    Some(String::from_utf8_lossy(bytes).chars().collect())
}

c_api_safe! {
    /// The version of SQLite whose interface this is, as text.
    fn sqlite3_libversion() -> *const c_char {
        VERSION.as_ptr()
    }

    /// The version of SQLite whose interface this is, as a number.
    fn sqlite3_libversion_number() -> c_int {
        VERSION_NUMBER
    }

    /// The library's source identifier.
    fn sqlite3_sourceid() -> *const c_char {
        SOURCE_ID.as_ptr()
    }

    /// 1: a connection may be used from several threads, one at a time.
    fn sqlite3_threadsafe() -> c_int {
        1
    }

    /// The English text SQLite gives a result code, valid for the life of the program.
    fn sqlite3_errstr(code: c_int) -> *const c_char {
        error_text(code).as_ptr()
    }

    /// Starts the library; there is nothing to set up.
    fn sqlite3_initialize() -> c_int {
        SQLITE_OK
    }

    /// Stops the library; there is nothing to tear down.
    fn sqlite3_shutdown() -> c_int {
        SQLITE_OK
    }

    /// Starts what the library needs of the system; nothing.
    fn sqlite3_os_init() -> c_int {
        SQLITE_OK
    }

    /// Ends what [`sqlite3_os_init`] started.
    fn sqlite3_os_end() -> c_int {
        SQLITE_OK
    }

    /// Waits for a number of milliseconds and answers it.
    fn sqlite3_sleep(milliseconds: c_int) -> c_int {
        let milliseconds = milliseconds.max(0);
        std::thread::sleep(Duration::from_millis(milliseconds as u64));
        milliseconds
    }

    /// The option the library was built with at a place from 0, NULL past the last.
    fn sqlite3_compileoption_get(place: c_int) -> *const c_char {
        usize::try_from(place)
            .ok()
            .and_then(|place| COMPILE_OPTIONS.get(place))
            .map_or(std::ptr::null(), |option| option.as_ptr())
    }

    /// How many keywords SQL has.
    fn sqlite3_keyword_count() -> c_int {
        as_int(keywords().count())
    }

    /// Did what [`sqlite3_shutdown`] does in SQLite 2.
    fn sqlite3_global_recover() -> c_int {
        SQLITE_OK
    }

    /// Freed a thread's memory in SQLite 2.
    fn sqlite3_thread_cleanup() {}
}

c_api! {
    /// Compares two texts, letters of ASCII in either case; NULL comes first.
    fn sqlite3_stricmp(first: *const c_char, second: *const c_char) -> c_int {
        compared_pointers(first, second, usize::MAX)
    }

    /// [`sqlite3_stricmp`] for the first `length` bytes.
    fn sqlite3_strnicmp(first: *const c_char, second: *const c_char, length: c_int) -> c_int {
        compared_pointers(first, second, usize::try_from(length).unwrap_or(0))
    }

    /// 0 when a text matches a `GLOB` pattern.
    fn sqlite3_strglob(pattern: *const c_char, text: *const c_char) -> c_int {
        match (characters(pattern), characters(text)) {
            (Some(pattern), Some(text)) => c_int::from(!globs(&pattern, &text)),
            (pattern, text) => c_int::from(pattern.is_some() || text.is_some()),
        }
    }

    /// 0 when a text matches a `LIKE` pattern with an escape character, 0 for none.
    fn sqlite3_strlike(pattern: *const c_char, text: *const c_char, escape: c_uint) -> c_int {
        let escape = char::from_u32(escape).filter(|escape| *escape != '\0');
        match (characters(pattern), characters(text)) {
            (Some(pattern), Some(text)) => c_int::from(!likes(&pattern, &text, escape)),
            (pattern, text) => c_int::from(pattern.is_some() || text.is_some()),
        }
    }

    /// Fills `buffer` with `length` random bytes.
    fn sqlite3_randomness(length: c_int, buffer: *mut c_void) {
        let mut bytes = vec![0; usize::try_from(length).unwrap_or(0)];
        if bytes.is_empty() || buffer.is_null() {
            return;
        }
        fill_random(&mut bytes);
        // SAFETY: the caller passes `length` writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.cast(), bytes.len()) };
    }

    /// 1 when the library was built with an option, named with or without `SQLITE_`.
    fn sqlite3_compileoption_used(name: *const c_char) -> c_int {
        let Some(name) = text_in!(name) else {
            return 0;
        };
        let name = name.get(..7).filter(|start| start.eq_ignore_ascii_case("sqlite_"))
            .map_or(name, |_| &name[7..]);
        let is_used = COMPILE_OPTIONS.iter().any(|option| {
            let option = option.to_str().unwrap_or_default();
            let short = option.split('=').next().unwrap_or_default();
            option.eq_ignore_ascii_case(name) || short.eq_ignore_ascii_case(name)
        });
        c_int::from(is_used)
    }

    /// The keyword of SQL at a place from 0, with its length; it does not end in NUL.
    fn sqlite3_keyword_name(
        place: c_int,
        name: *mut *const c_char,
        length: *mut c_int,
    ) -> c_int {
        match usize::try_from(place).ok().and_then(|place| keywords().nth(place)) {
            Some(keyword) => {
                put!(name, keyword.as_ptr().cast());
                put!(length, as_int(keyword.len()));
                SQLITE_OK
            }
            None => SQLITE_ERROR,
        }
    }

    /// 1 when `length` bytes are a keyword of SQL.
    fn sqlite3_keyword_check(name: *const c_char, length: c_int) -> c_int {
        let name = bytes_in!(name, length).unwrap_or_default();
        c_int::from(keywords().any(|keyword| keyword.as_bytes().eq_ignore_ascii_case(name)))
    }

    /// 1 when a text ends with a whole statement: a `;` outside quotes and comments, and outside
    /// a trigger's `BEGIN ... END`.
    fn sqlite3_complete(sql: *const c_char) -> c_int {
        c_int::from(text_in!(sql).is_some_and(scan::is_complete))
    }

    /// [`sqlite3_complete`] for UTF-16 text.
    fn sqlite3_complete16(sql: *const c_void) -> c_int {
        // SAFETY: the caller passes NULL or text that ends in a zero unit.
        let units = unsafe { units_of(sql, -1) };
        let is_complete = |units: Vec<u16>| scan::is_complete(&String::from_utf16_lossy(&units));
        c_int::from(units.is_some_and(is_complete))
    }

    /// 0 when a text ends with a whole statement, else what it still lacks: the character that
    /// closes a quote, 1 for the end of a comment, or a semicolon.
    fn sqlite3_incomplete(sql: *const c_char) -> i64 {
        text_in!(sql).map_or(i64::from(b';'), scan::incomplete)
    }

    /// Would unlock an extension SQLite's authors sell; this library has none.
    fn sqlite3_activate_cerod(_passphrase: *const c_char) {}
}

/// Where Windows programs may have the library keep its files, kept for them to read back.
#[cfg(windows)]
fn directories() -> &'static Mutex<[Option<CString>; 2]> {
    static DIRECTORIES: std::sync::OnceLock<Mutex<[Option<CString>; 2]>> =
        std::sync::OnceLock::new();
    DIRECTORIES.get_or_init(Mutex::default)
}

#[cfg(windows)]
fn set_directory(kind: std::ffi::c_ulong, path: Option<String>) -> c_int {
    let Some(at) = (kind as usize).checked_sub(1).filter(|at| *at < 2) else {
        return SQLITE_ERROR;
    };
    if at == 1
        && let Some(path) = &path
        && !std::path::Path::new(path).is_dir()
    {
        return SQLITE_ERROR;
    }
    let mut directories = directories().lock().unwrap_or_else(PoisonError::into_inner);
    directories[at] = path.and_then(|path| CString::new(path).ok());
    SQLITE_OK
}

#[cfg(windows)]
c_api! {
    /// Names the directory for data (1) or temporary files (2), as UTF-8 text.
    fn sqlite3_win32_set_directory8(kind: std::ffi::c_ulong, path: *const c_char) -> c_int {
        set_directory(kind, text_in!(path).map(str::to_owned))
    }

    /// [`sqlite3_win32_set_directory8`] with UTF-16 text.
    fn sqlite3_win32_set_directory16(kind: std::ffi::c_ulong, path: *const c_void) -> c_int {
        // SAFETY: the caller passes NULL or text that ends in a zero unit.
        let units = unsafe { units_of(path, -1) };
        set_directory(kind, units.map(|units| String::from_utf16_lossy(&units)))
    }

    /// [`sqlite3_win32_set_directory16`].
    fn sqlite3_win32_set_directory(kind: std::ffi::c_ulong, path: *mut c_void) -> c_int {
        // SAFETY: the same contract.
        unsafe { sqlite3_win32_set_directory16(kind, path) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_as_glob_and_like_do() {
        let globs = |pattern: &str, text: &str| {
            globs(
                &pattern.chars().collect::<Vec<_>>(),
                &text.chars().collect::<Vec<_>>(),
            )
        };
        assert!(globs("a*[b-d]?", "axxcz"));
        assert!(globs("[^a]b", "xb"));
        assert!(globs("[]]", "]"));
        assert!(!globs("a", "A"));
        assert!(!globs("[ab", "a"));
        let likes = |pattern: &str, text: &str| {
            let escape = Some('\\');
            let characters = |text: &str| text.chars().collect::<Vec<_>>();
            super::likes(&characters(pattern), &characters(text), escape)
        };
        assert!(likes("a%_B", "Axxb"));
        assert!(likes("10\\%", "10%"));
        assert!(!likes("10\\%", "10x"));
    }

    #[test]
    fn texts_compare_without_regard_to_ascii_case() {
        assert_eq!(compared(b"Egg", b"eGG", 99), 0);
        assert!(compared(b"egg", b"eggs", 99) < 0);
        assert_eq!(compared(b"eggs", b"eggo", 3), 0);
        assert_eq!(keywords().count(), 147);
    }
}
