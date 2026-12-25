//! File systems, `sqlite3_vfs`: the operating system's, for programs that put their own in front
//! of it, and those a program registers, whose files EggDB then keeps SQLite databases in.

use crate::abi::{c_api, call, live, put, text_in};
use crate::codes::*;
use crate::filename::{FileName, KeptName, sqlite3_filename_journal};
use eggdb::sqlite_files::{FileAccess, FileHold, FileRole, FileSystemAccess, OperatingSystemFiles};
use eggdb_platform::dynamic_library::DynamicLibrary;
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PATH_BYTES: c_int = 4096;
const SECTOR_BYTES: c_int = 4096;
const UNIX_EPOCH_AS_JULIAN_MILLISECONDS: i64 = 210_866_760_000_000;
const DAY_MILLISECONDS: f64 = 86_400_000.0;
#[cfg(windows)]
const DEFAULT_NAME: &CStr = c"win32";
#[cfg(not(windows))]
const DEFAULT_NAME: &CStr = c"unix";

/// An open file of a file system, `sqlite3_file`: its methods, then what the file system keeps.
#[repr(C)]
#[derive(Debug)]
pub struct Sqlite3File {
    /// The file's methods, NULL when opening it failed.
    pub methods: *const Sqlite3IoMethods,
}

type FileOnly = Option<unsafe extern "C" fn(*mut Sqlite3File) -> c_int>;
type FileAndNumber = Option<unsafe extern "C" fn(*mut Sqlite3File, c_int) -> c_int>;

/// What can be done with an open file, `sqlite3_io_methods`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct Sqlite3IoMethods {
    pub version: c_int,
    pub close: FileOnly,
    pub read: Option<unsafe extern "C" fn(*mut Sqlite3File, *mut c_void, c_int, i64) -> c_int>,
    pub write: Option<unsafe extern "C" fn(*mut Sqlite3File, *const c_void, c_int, i64) -> c_int>,
    pub truncate: Option<unsafe extern "C" fn(*mut Sqlite3File, i64) -> c_int>,
    pub sync: FileAndNumber,
    pub file_size: Option<unsafe extern "C" fn(*mut Sqlite3File, *mut i64) -> c_int>,
    pub lock: FileAndNumber,
    pub unlock: FileAndNumber,
    pub check_reserved_lock: Option<unsafe extern "C" fn(*mut Sqlite3File, *mut c_int) -> c_int>,
    pub file_control: Option<unsafe extern "C" fn(*mut Sqlite3File, c_int, *mut c_void) -> c_int>,
    pub sector_size: FileOnly,
    pub device_characteristics: FileOnly,
    pub shm_map: Option<
        unsafe extern "C" fn(*mut Sqlite3File, c_int, c_int, c_int, *mut *mut c_void) -> c_int,
    >,
    pub shm_lock: Option<unsafe extern "C" fn(*mut Sqlite3File, c_int, c_int, c_int) -> c_int>,
    pub shm_barrier: Option<unsafe extern "C" fn(*mut Sqlite3File)>,
    pub shm_unmap: FileAndNumber,
    pub fetch:
        Option<unsafe extern "C" fn(*mut Sqlite3File, i64, c_int, *mut *mut c_void) -> c_int>,
    pub unfetch: Option<unsafe extern "C" fn(*mut Sqlite3File, i64, *mut c_void) -> c_int>,
}

type SystemCall = Option<unsafe extern "C" fn()>;

/// A file system, `sqlite3_vfs`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct Sqlite3Vfs {
    pub version: c_int,
    pub file_bytes: c_int,
    pub path_bytes: c_int,
    pub next: *mut Sqlite3Vfs,
    pub name: *const c_char,
    pub data: *mut c_void,
    pub open: Option<
        unsafe extern "C" fn(
            *mut Sqlite3Vfs,
            *const c_char,
            *mut Sqlite3File,
            c_int,
            *mut c_int,
        ) -> c_int,
    >,
    pub delete: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char, c_int) -> c_int>,
    pub access:
        Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char, c_int, *mut c_int) -> c_int>,
    pub full_pathname:
        Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char, c_int, *mut c_char) -> c_int>,
    pub dl_open: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char) -> *mut c_void>,
    pub dl_error: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, c_int, *mut c_char)>,
    pub dl_sym:
        Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *mut c_void, *const c_char) -> *mut c_void>,
    pub dl_close: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *mut c_void)>,
    pub randomness: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, c_int, *mut c_char) -> c_int>,
    pub sleep: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, c_int) -> c_int>,
    pub current_time: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *mut c_double) -> c_int>,
    pub get_last_error: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, c_int, *mut c_char) -> c_int>,
    pub current_time_int64: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *mut i64) -> c_int>,
    pub set_system_call:
        Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char, SystemCall) -> c_int>,
    pub get_system_call: Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char) -> SystemCall>,
    pub next_system_call:
        Option<unsafe extern "C" fn(*mut Sqlite3Vfs, *const c_char) -> *const c_char>,
}

/// The name of the operating system's file system.
pub(crate) fn default_name() -> &'static CStr {
    DEFAULT_NAME
}

#[repr(C)]
struct SystemFile {
    base: Sqlite3File,
    open: *mut Box<dyn FileAccess>,
}

/// # Safety
/// `file` is an open file of the operating system's file system.
unsafe fn system_file<'a>(file: *mut Sqlite3File) -> Option<&'a mut Box<dyn FileAccess>> {
    // SAFETY: the caller passes a file this file system opened.
    let file = unsafe { file.cast::<SystemFile>().as_ref() }?;
    // SAFETY: the open file is this library's until it is closed, and used by one call at a time.
    unsafe { file.open.as_mut() }
}

macro_rules! file {
    ($file:expr) => {{
        // SAFETY: SQLite's contract has these methods called with a file they belong to.
        match unsafe { system_file($file) } {
            Some(file) => file,
            None => return SQLITE_MISUSE,
        }
    }};
}

fn told(outcome: io::Result<()>, code: c_int) -> c_int {
    if outcome.is_ok() { SQLITE_OK } else { code }
}

unsafe extern "C" fn close_file(file: *mut Sqlite3File) -> c_int {
    let Some(system) = live!(file.cast::<SystemFile>()) else {
        return SQLITE_OK;
    };
    if !system.open.is_null() {
        // SAFETY: the open file was made by `open_file` and is closed once.
        drop(unsafe { Box::from_raw(system.open) });
    }
    put!(
        file.cast::<SystemFile>(),
        SystemFile {
            base: Sqlite3File {
                methods: std::ptr::null()
            },
            open: std::ptr::null_mut(),
        }
    );
    SQLITE_OK
}

unsafe extern "C" fn read_file(
    file: *mut Sqlite3File,
    buffer: *mut c_void,
    length: c_int,
    at: i64,
) -> c_int {
    let file = file!(file);
    let (Ok(length), Ok(at)) = (usize::try_from(length), u64::try_from(at)) else {
        return SQLITE_IOERR_READ;
    };
    let Ok(size) = file.length() else {
        return SQLITE_IOERR_READ;
    };
    let there = usize::try_from(size.saturating_sub(at)).map_or(length, |there| there.min(length));
    let mut bytes = vec![0; length];
    if file.read_exact_at(at, &mut bytes[..there]).is_err() {
        return SQLITE_IOERR_READ;
    }
    if length > 0 {
        // SAFETY: the caller passes `length` writable bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.cast(), length) };
    }
    if there < length {
        SQLITE_IOERR_SHORT_READ
    } else {
        SQLITE_OK
    }
}

unsafe extern "C" fn write_file(
    file: *mut Sqlite3File,
    bytes: *const c_void,
    length: c_int,
    at: i64,
) -> c_int {
    let file = file!(file);
    let bytes = crate::abi::bytes_in!(bytes, length.max(0)).unwrap_or_default();
    let at = u64::try_from(at).unwrap_or(0);
    told(file.write_all_at(at, bytes), SQLITE_IOERR_WRITE)
}

unsafe extern "C" fn truncate_file(file: *mut Sqlite3File, length: i64) -> c_int {
    let length = u64::try_from(length).unwrap_or(0);
    told(file!(file).set_length(length), SQLITE_IOERR_WRITE)
}

unsafe extern "C" fn sync_file(file: *mut Sqlite3File, _flags: c_int) -> c_int {
    told(file!(file).sync(), SQLITE_IOERR)
}

unsafe extern "C" fn size_of_file(file: *mut Sqlite3File, answer: *mut i64) -> c_int {
    match file!(file).length() {
        Ok(length) => {
            put!(answer, i64::try_from(length).unwrap_or(i64::MAX));
            SQLITE_OK
        }
        Err(_) => SQLITE_IOERR,
    }
}

fn hold_of(level: c_int) -> FileHold {
    match level {
        SQLITE_LOCK_NONE => FileHold::None,
        SQLITE_LOCK_SHARED => FileHold::Shared,
        SQLITE_LOCK_RESERVED => FileHold::Reserved,
        _ => FileHold::Exclusive,
    }
}

unsafe extern "C" fn lock_file(file: *mut Sqlite3File, level: c_int) -> c_int {
    match file!(file).raise_hold(hold_of(level)) {
        Ok(true) => SQLITE_OK,
        Ok(false) => SQLITE_BUSY,
        Err(_) => SQLITE_IOERR,
    }
}

unsafe extern "C" fn unlock_file(file: *mut Sqlite3File, level: c_int) -> c_int {
    told(file!(file).lower_hold(hold_of(level)), SQLITE_IOERR)
}

unsafe extern "C" fn is_file_reserved(file: *mut Sqlite3File, answer: *mut c_int) -> c_int {
    match file!(file).is_reserved() {
        Ok(is_reserved) => {
            put!(answer, c_int::from(is_reserved));
            SQLITE_OK
        }
        Err(_) => SQLITE_IOERR,
    }
}

unsafe extern "C" fn control_file(
    _file: *mut Sqlite3File,
    _request: c_int,
    _argument: *mut c_void,
) -> c_int {
    SQLITE_NOTFOUND
}

unsafe extern "C" fn sector_size(_file: *mut Sqlite3File) -> c_int {
    SECTOR_BYTES
}

unsafe extern "C" fn device_characteristics(_file: *mut Sqlite3File) -> c_int {
    0
}

static SYSTEM_METHODS: Sqlite3IoMethods = Sqlite3IoMethods {
    version: 1,
    close: Some(close_file),
    read: Some(read_file),
    write: Some(write_file),
    truncate: Some(truncate_file),
    sync: Some(sync_file),
    file_size: Some(size_of_file),
    lock: Some(lock_file),
    unlock: Some(unlock_file),
    check_reserved_lock: Some(is_file_reserved),
    file_control: Some(control_file),
    sector_size: Some(sector_size),
    device_characteristics: Some(device_characteristics),
    shm_map: None,
    shm_lock: None,
    shm_barrier: None,
    shm_unmap: None,
    fetch: None,
    unfetch: None,
};

fn temporary_path() -> String {
    let mut random = [0u8; 8];
    crate::system::fill_random(&mut random);
    let name = format!("eggdb-{:016x}", u64::from_ne_bytes(random));
    std::env::temp_dir()
        .join(name)
        .to_string_lossy()
        .into_owned()
}

unsafe extern "C" fn open_file(
    _vfs: *mut Sqlite3Vfs,
    name: *const c_char,
    file: *mut Sqlite3File,
    flags: c_int,
    answer: *mut c_int,
) -> c_int {
    let nothing = SystemFile {
        base: Sqlite3File {
            methods: std::ptr::null(),
        },
        open: std::ptr::null_mut(),
    };
    put!(file.cast::<SystemFile>(), nothing);
    let is_temporary = name.is_null();
    let path = text_in!(name).map_or_else(temporary_path, str::to_owned);
    let read_only = flags & SQLITE_OPEN_READONLY != 0;
    let role = match flags & SQLITE_OPEN_MAIN_JOURNAL {
        0 => FileRole::Main,
        _ => FileRole::Journal,
    };
    let creates = flags & SQLITE_OPEN_CREATE != 0;
    let path = Path::new(&path);
    if flags & SQLITE_OPEN_EXCLUSIVE != 0 && path.exists() {
        return SQLITE_CANTOPEN;
    }
    let Ok(Some(open)) = OperatingSystemFiles.open(path, role, read_only, creates) else {
        return SQLITE_CANTOPEN;
    };
    if is_temporary || flags & SQLITE_OPEN_DELETEONCLOSE != 0 {
        let _ = std::fs::remove_file(path);
    }
    put!(
        file.cast::<SystemFile>(),
        SystemFile {
            base: Sqlite3File {
                methods: &raw const SYSTEM_METHODS
            },
            open: Box::into_raw(Box::new(open)),
        }
    );
    put!(answer, flags);
    SQLITE_OK
}

unsafe extern "C" fn delete_file(
    _vfs: *mut Sqlite3Vfs,
    name: *const c_char,
    sync_directory: c_int,
) -> c_int {
    let path = text_in!(name).unwrap_or_default();
    told(
        OperatingSystemFiles.remove(Path::new(path), sync_directory != 0),
        SQLITE_IOERR,
    )
}

unsafe extern "C" fn can_access(
    _vfs: *mut Sqlite3Vfs,
    name: *const c_char,
    kind: c_int,
    answer: *mut c_int,
) -> c_int {
    let path = Path::new(text_in!(name).unwrap_or_default());
    let can = match std::fs::metadata(path) {
        Ok(_) if kind == SQLITE_ACCESS_EXISTS => true,
        Ok(metadata) => kind != SQLITE_ACCESS_READWRITE || !metadata.permissions().readonly(),
        Err(_) => false,
    };
    put!(answer, c_int::from(can));
    SQLITE_OK
}

/// Copies `text` and a NUL into a buffer of `room` bytes; `false` when it does not fit.
fn fill(buffer: *mut c_char, room: c_int, text: &str) -> bool {
    let room = usize::try_from(room).unwrap_or(0);
    let text = CString::new(text).unwrap_or_default();
    let bytes = text.to_bytes_with_nul();
    if buffer.is_null() || bytes.len() > room {
        return false;
    }
    // SAFETY: the buffer has room for the text and its NUL.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), buffer, bytes.len()) };
    true
}

unsafe extern "C" fn full_pathname(
    _vfs: *mut Sqlite3Vfs,
    name: *const c_char,
    room: c_int,
    answer: *mut c_char,
) -> c_int {
    let path = Path::new(text_in!(name).unwrap_or_default());
    let whole = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    match fill(answer, room, &whole.to_string_lossy()) {
        true => SQLITE_OK,
        false => SQLITE_CANTOPEN,
    }
}

static LAST_LIBRARY_ERROR: Mutex<String> = Mutex::new(String::new());

unsafe extern "C" fn open_library(_vfs: *mut Sqlite3Vfs, path: *const c_char) -> *mut c_void {
    let path = Path::new(text_in!(path).unwrap_or_default());
    // SAFETY: the program that asks for a library vouches for its code.
    match unsafe { DynamicLibrary::open(path) } {
        Ok(library) => Box::into_raw(Box::new(library)).cast(),
        Err(message) => {
            *LAST_LIBRARY_ERROR
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = message;
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn library_error(_vfs: *mut Sqlite3Vfs, room: c_int, answer: *mut c_char) {
    let message = LAST_LIBRARY_ERROR
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut end = usize::try_from(room)
        .unwrap_or(0)
        .saturating_sub(1)
        .min(message.len());
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    fill(answer, room, &message[..end]);
}

unsafe extern "C" fn library_symbol(
    _vfs: *mut Sqlite3Vfs,
    library: *mut c_void,
    name: *const c_char,
) -> *mut c_void {
    let name = CString::new(text_in!(name).unwrap_or_default()).unwrap_or_default();
    live!(library.cast::<DynamicLibrary>())
        .and_then(|library| library.symbol(&name))
        .unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn close_library(_vfs: *mut Sqlite3Vfs, library: *mut c_void) {
    if !library.is_null() {
        // SAFETY: the library came from `open_library` and is closed once.
        drop(unsafe { Box::from_raw(library.cast::<DynamicLibrary>()) });
    }
}

unsafe extern "C" fn randomness(
    _vfs: *mut Sqlite3Vfs,
    length: c_int,
    buffer: *mut c_char,
) -> c_int {
    // SAFETY: the caller passes `length` writable bytes.
    unsafe { crate::system::sqlite3_randomness(length, buffer.cast()) };
    length
}

unsafe extern "C" fn sleep(_vfs: *mut Sqlite3Vfs, microseconds: c_int) -> c_int {
    let time = Duration::from_micros(u64::try_from(microseconds).unwrap_or(0));
    std::thread::sleep(time);
    microseconds
}

fn julian_milliseconds() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |passed| i64::try_from(passed.as_millis()).unwrap_or(0));
    UNIX_EPOCH_AS_JULIAN_MILLISECONDS + now
}

unsafe extern "C" fn current_time(_vfs: *mut Sqlite3Vfs, answer: *mut c_double) -> c_int {
    put!(answer, julian_milliseconds() as f64 / DAY_MILLISECONDS);
    SQLITE_OK
}

unsafe extern "C" fn current_time_int64(_vfs: *mut Sqlite3Vfs, answer: *mut i64) -> c_int {
    put!(answer, julian_milliseconds());
    SQLITE_OK
}

unsafe extern "C" fn last_error(_vfs: *mut Sqlite3Vfs, room: c_int, answer: *mut c_char) -> c_int {
    let error = io::Error::last_os_error();
    fill(answer, room, &error.to_string());
    error.raw_os_error().unwrap_or(0)
}

/// The registered file systems, the default first. Only their addresses are kept: a program's
/// is the program's own memory.
fn registered() -> MutexGuard<'static, Vec<usize>> {
    static REGISTERED: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| Mutex::new(vec![system_vfs() as usize]))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn system_vfs() -> *mut Sqlite3Vfs {
    static SYSTEM: OnceLock<usize> = OnceLock::new();
    let address = *SYSTEM.get_or_init(|| {
        let vfs = Sqlite3Vfs {
            version: 2,
            file_bytes: size_of::<SystemFile>() as c_int,
            path_bytes: PATH_BYTES,
            next: std::ptr::null_mut(),
            name: DEFAULT_NAME.as_ptr(),
            data: std::ptr::null_mut(),
            open: Some(open_file),
            delete: Some(delete_file),
            access: Some(can_access),
            full_pathname: Some(full_pathname),
            dl_open: Some(open_library),
            dl_error: Some(library_error),
            dl_sym: Some(library_symbol),
            dl_close: Some(close_library),
            randomness: Some(randomness),
            sleep: Some(sleep),
            current_time: Some(current_time),
            get_last_error: Some(last_error),
            current_time_int64: Some(current_time_int64),
            set_system_call: None,
            get_system_call: None,
            next_system_call: None,
        };
        Box::into_raw(Box::new(vfs)) as usize
    });
    address as *mut Sqlite3Vfs
}

/// Links the registered file systems to one another in their order, as programs may walk them.
fn link(all: &[usize]) {
    for (at, &address) in all.iter().enumerate() {
        let next = all.get(at + 1).copied().unwrap_or(0) as *mut Sqlite3Vfs;
        let vfs = address as *mut Sqlite3Vfs;
        // SAFETY: a registered file system lives until it is unregistered, and only this field is
        // written, under the lock.
        let field = unsafe { &raw mut (*vfs).next };
        put!(field, next);
    }
}

fn found(name: Option<&str>) -> Option<*mut Sqlite3Vfs> {
    let all = registered();
    all.iter()
        .map(|&address| address as *mut Sqlite3Vfs)
        .find(|vfs| {
            name.is_none_or(|name| live!(*vfs).and_then(|vfs| text_in!(vfs.name)) == Some(name))
        })
}

c_api! {
    /// The file system of a name, the default for NULL; NULL when there is none.
    fn sqlite3_vfs_find(name: *const c_char) -> *mut Sqlite3Vfs {
        found(text_in!(name)).unwrap_or(std::ptr::null_mut())
    }

    /// Registers a file system, or registers it again, as the default with `is_default`. It
    /// stays the program's memory and must live until it is unregistered. A database in it is an
    /// SQLite file with a rollback journal.
    fn sqlite3_vfs_register(vfs: *mut Sqlite3Vfs, is_default: c_int) -> c_int {
        if vfs.is_null() {
            return SQLITE_MISUSE;
        }
        let mut all = registered();
        let address = vfs as usize;
        all.retain(|known| *known != address);
        let at = usize::from(is_default == 0 && !all.is_empty());
        all.insert(at, address);
        link(&all);
        SQLITE_OK
    }

    /// Takes a file system out again.
    fn sqlite3_vfs_unregister(vfs: *mut Sqlite3Vfs) -> c_int {
        let mut all = registered();
        all.retain(|known| *known != vfs as usize);
        link(&all);
        SQLITE_OK
    }

    /// The open file behind a file name; EggDB does not hand out its files, so NULL.
    fn sqlite3_database_file_object(_name: *const c_char) -> *mut Sqlite3File {
        std::ptr::null_mut()
    }
}

/// A file system of the program as the place of SQLite files.
#[derive(Debug)]
pub(crate) struct ProgramFiles {
    vfs: *mut Sqlite3Vfs,
    name: String,
}

// SAFETY: SQLite's contract has a file system's methods callable from any thread.
unsafe impl Send for ProgramFiles {}
// SAFETY: as above.
unsafe impl Sync for ProgramFiles {}

/// The program's file system of a name, or the default one; `None` when that is the operating
/// system's own, which EggDB uses without going through SQLite's methods.
pub(crate) fn files_of(name: Option<&str>) -> Result<Option<Arc<ProgramFiles>>, String> {
    let Some(vfs) = found(name) else {
        return Err(format!("no such vfs: {}", name.unwrap_or_default()));
    };
    if std::ptr::eq(vfs, system_vfs()) {
        return Ok(None);
    }
    let name = live!(vfs)
        .and_then(|vfs| text_in!(vfs.name))
        .unwrap_or_default();
    Ok(Some(Arc::new(ProgramFiles {
        vfs,
        name: name.to_owned(),
    })))
}

fn failed(what: &str, code: c_int) -> io::Error {
    let text = error_text(code).to_string_lossy();
    io::Error::other(format!("{what}: {text} ({code})"))
}

fn checked(what: &str, code: c_int) -> io::Result<()> {
    match code {
        SQLITE_OK => Ok(()),
        code => Err(failed(what, code)),
    }
}

fn missing(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("the file system has no {what}"),
    )
}

/// The name of a file as the program's file system gets it, from which the database's own can be
/// read, and its place in it.
fn passed_name(path: &Path, role: FileRole) -> (KeptName, bool) {
    let path = path.to_string_lossy();
    let database = match role {
        FileRole::Main => None,
        FileRole::Journal => path.strip_suffix("-journal"),
    };
    let name = FileName {
        path: database.unwrap_or(&path).to_owned(),
        parameters: Vec::new(),
    };
    (name.kept(), database.is_some())
}

impl ProgramFiles {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    fn methods(&self) -> &Sqlite3Vfs {
        // SAFETY: a registered file system lives while a database is open in it.
        unsafe { &*self.vfs }
    }

    /// The whole path of a file, as the file system writes it.
    pub(crate) fn whole_path(&self, path: &str) -> String {
        let vfs = self.methods();
        let (Some(full_pathname), Ok(written)) = (vfs.full_pathname, CString::new(path)) else {
            return path.to_owned();
        };
        let room = vfs.path_bytes.max(PATH_BYTES);
        let mut buffer = vec![0u8; room as usize + 1];
        let answer = buffer.as_mut_ptr().cast();
        let code = call!(full_pathname, self.vfs, written.as_ptr(), room, answer);
        let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(0);
        match code {
            SQLITE_OK => String::from_utf8_lossy(&buffer[..end]).into_owned(),
            _ => path.to_owned(),
        }
    }
}

impl FileSystemAccess for ProgramFiles {
    fn open(
        &self,
        path: &Path,
        role: FileRole,
        read_only: bool,
        create: bool,
    ) -> io::Result<Option<Box<dyn FileAccess>>> {
        if !create && !self.exists(path) {
            return Ok(None);
        }
        let vfs = self.methods();
        let open = vfs.open.ok_or_else(|| missing("xOpen"))?;
        let (name, is_journal) = passed_name(path, role);
        let pointer = match is_journal {
            // SAFETY: the name is laid out as this library does.
            true => unsafe { sqlite3_filename_journal(name.pointer()) },
            false => name.pointer(),
        };
        let bytes = usize::try_from(vfs.file_bytes)
            .unwrap_or(0)
            .max(size_of::<Sqlite3File>());
        let mut memory = vec![0u64; bytes.div_ceil(8)];
        let file = memory.as_mut_ptr().cast::<Sqlite3File>();
        let access = match (read_only, create) {
            (true, _) => SQLITE_OPEN_READONLY,
            (false, true) => SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
            (false, false) => SQLITE_OPEN_READWRITE,
        };
        let kind = match role {
            FileRole::Main => SQLITE_OPEN_MAIN_DB,
            FileRole::Journal => SQLITE_OPEN_MAIN_JOURNAL,
        };
        let mut opened_as = 0;
        let code = call!(
            open,
            self.vfs,
            pointer,
            file,
            access | kind,
            &raw mut opened_as
        );
        let open = ProgramFile {
            memory,
            _name: name,
            hold: FileHold::None,
        };
        checked("opening a file", code)?;
        Ok(Some(Box::new(open)))
    }

    fn remove(&self, path: &Path, sync_directory: bool) -> io::Result<()> {
        if !self.exists(path) {
            return Ok(());
        }
        let delete = self.methods().delete.ok_or_else(|| missing("xDelete"))?;
        let name = CString::new(path.to_string_lossy().as_bytes()).map_err(io::Error::other)?;
        let code = call!(delete, self.vfs, name.as_ptr(), c_int::from(sync_directory));
        checked("removing a file", code)
    }

    fn exists(&self, path: &Path) -> bool {
        let (Some(access), Ok(name)) = (
            self.methods().access,
            CString::new(path.to_string_lossy().as_bytes()),
        ) else {
            return false;
        };
        let mut is_there = 0;
        let answer = &raw mut is_there;
        let code = call!(
            access,
            self.vfs,
            name.as_ptr(),
            SQLITE_ACCESS_EXISTS,
            answer
        );
        code == SQLITE_OK && is_there != 0
    }
}

/// An open file of the program's file system.
#[derive(Debug)]
struct ProgramFile {
    memory: Vec<u64>,
    _name: KeptName,
    hold: FileHold,
}

// SAFETY: a file is used by one thread at a time, and SQLite's contract lets it move.
unsafe impl Send for ProgramFile {}

impl ProgramFile {
    fn file(&mut self) -> *mut Sqlite3File {
        self.memory.as_mut_ptr().cast()
    }

    fn methods(&mut self) -> Option<Sqlite3IoMethods> {
        live!(self.file()).and_then(|file| live!(file.methods).copied())
    }

    fn lock(&mut self, level: c_int) -> io::Result<bool> {
        let lock = self
            .methods()
            .and_then(|methods| methods.lock)
            .ok_or_else(|| missing("xLock"))?;
        match call!(lock, self.file(), level) {
            SQLITE_OK => Ok(true),
            code if code & 0xff == SQLITE_BUSY => Ok(false),
            code => Err(failed("locking a file", code)),
        }
    }
}

macro_rules! method {
    ($file:expr, $method:ident) => {
        $file
            .methods()
            .and_then(|methods| methods.$method)
            .ok_or_else(|| missing(stringify!($method)))?
    };
}

fn place(at: u64, length: usize) -> io::Result<(i64, c_int)> {
    let at = i64::try_from(at).map_err(io::Error::other)?;
    Ok((at, c_int::try_from(length).map_err(io::Error::other)?))
}

impl FileAccess for ProgramFile {
    fn read_exact_at(&mut self, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        let read = method!(self, read);
        let (at, length) = place(at, bytes.len())?;
        match call!(read, self.file(), bytes.as_mut_ptr().cast(), length, at) {
            SQLITE_IOERR_SHORT_READ => Err(io::ErrorKind::UnexpectedEof.into()),
            code => checked("reading a file", code),
        }
    }

    fn write_all_at(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        let write = method!(self, write);
        let (at, length) = place(at, bytes.len())?;
        let code = call!(write, self.file(), bytes.as_ptr().cast(), length, at);
        checked("writing a file", code)
    }

    fn length(&mut self) -> io::Result<u64> {
        let file_size = method!(self, file_size);
        let mut length = 0;
        let code = call!(file_size, self.file(), &raw mut length);
        checked("sizing a file", code)?;
        u64::try_from(length).map_err(io::Error::other)
    }

    fn set_length(&mut self, length: u64) -> io::Result<()> {
        if self.length()? < length {
            return self.write_all_at(length - 1, &[0]);
        }
        let truncate = method!(self, truncate);
        let length = i64::try_from(length).map_err(io::Error::other)?;
        checked("cutting a file", call!(truncate, self.file(), length))
    }

    fn sync(&mut self) -> io::Result<()> {
        let sync = method!(self, sync);
        checked("syncing a file", call!(sync, self.file(), SQLITE_SYNC_FULL))
    }

    fn raise_hold(&mut self, hold: FileHold) -> io::Result<bool> {
        let steps = [
            (FileHold::Shared, SQLITE_LOCK_SHARED),
            (FileHold::Reserved, SQLITE_LOCK_RESERVED),
            (FileHold::Exclusive, SQLITE_LOCK_EXCLUSIVE),
        ];
        for (step, level) in steps {
            if step <= self.hold || step > hold {
                continue;
            }
            if !self.lock(level)? {
                return Ok(false);
            }
            self.hold = step;
        }
        Ok(true)
    }

    fn lower_hold(&mut self, hold: FileHold) -> io::Result<()> {
        if self.hold <= hold {
            return Ok(());
        }
        let unlock = method!(self, unlock);
        let level = match hold {
            FileHold::None => SQLITE_LOCK_NONE,
            _ => SQLITE_LOCK_SHARED,
        };
        checked("unlocking a file", call!(unlock, self.file(), level))?;
        self.hold = hold;
        Ok(())
    }

    fn is_reserved(&mut self) -> io::Result<bool> {
        let check = method!(self, check_reserved_lock);
        let mut answer = 0;
        let code = call!(check, self.file(), &raw mut answer);
        checked("asking for a file's locks", code)?;
        Ok(answer != 0)
    }
}

impl Drop for ProgramFile {
    fn drop(&mut self) {
        let _ = self.lower_hold(FileHold::None);
        if let Some(close) = self.methods().and_then(|methods| methods.close) {
            call!(close, self.file());
        }
    }
}
