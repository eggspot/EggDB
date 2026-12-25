//! Shared libraries a program loads while it runs.

use std::ffi::{CStr, c_void};
use std::path::Path;

/// A shared library, loaded until it is dropped.
#[derive(Debug)]
pub struct DynamicLibrary {
    handle: *mut c_void,
}

// SAFETY: the handle only names the library, and the loader's functions may be called with it
// from any thread.
unsafe impl Send for DynamicLibrary {}
// SAFETY: as above.
unsafe impl Sync for DynamicLibrary {}

impl DynamicLibrary {
    /// Loads the library at `path`, whose start-up code runs.
    ///
    /// # Safety
    /// The library's start-up and shut-down code must be sound to run in this program.
    ///
    /// # Errors
    /// What the system's loader says.
    pub unsafe fn open(path: &Path) -> Result<Self, String> {
        // SAFETY: the caller vouches for the library's own code.
        let handle = unsafe { os::open(path) }?;
        Ok(Self { handle })
    }

    /// The address of what the library exports as `name`, which stays good while it is loaded.
    #[must_use]
    pub fn symbol(&self, name: &CStr) -> Option<*mut c_void> {
        let address = os::symbol(self.handle, name);
        (!address.is_null()).then_some(address)
    }

    /// Keeps the library loaded until the program ends.
    pub fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for DynamicLibrary {
    fn drop(&mut self) {
        os::close(self.handle);
    }
}

#[cfg(unix)]
mod os {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const RTLD_NOW: c_int = 2;

    #[cfg_attr(any(target_os = "linux", target_os = "android"), link(name = "dl"))]
    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }

    fn last_error() -> String {
        // SAFETY: `dlerror` answers NULL or text that lives until the next loader call here.
        let message = unsafe { dlerror() };
        if message.is_null() {
            return "the library cannot be loaded".to_owned();
        }
        // SAFETY: as above.
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    }

    pub(super) unsafe fn open(path: &Path) -> Result<*mut c_void, String> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "the library's path holds a NUL".to_owned())?;
        // SAFETY: the path ends in NUL; the caller vouches for the library's own code.
        let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
        if handle.is_null() {
            return Err(last_error());
        }
        Ok(handle)
    }

    pub(super) fn symbol(handle: *mut c_void, name: &CStr) -> *mut c_void {
        // SAFETY: the handle is of a loaded library and the name ends in NUL.
        unsafe { dlsym(handle, name.as_ptr()) }
    }

    pub(super) fn close(handle: *mut c_void) {
        // SAFETY: the handle came from `dlopen` and is closed once.
        unsafe { dlclose(handle) };
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(path: *const u16) -> *mut c_void;
        fn GetProcAddress(library: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(library: *mut c_void) -> c_int;
    }

    pub(super) unsafe fn open(path: &Path) -> Result<*mut c_void, String> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: the path ends in a zero unit; the caller vouches for the library's own code.
        let handle = unsafe { LoadLibraryW(path.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(handle)
    }

    pub(super) fn symbol(handle: *mut c_void, name: &CStr) -> *mut c_void {
        // SAFETY: the handle is of a loaded library and the name ends in NUL.
        unsafe { GetProcAddress(handle, name.as_ptr()) }
    }

    pub(super) fn close(handle: *mut c_void) {
        // SAFETY: the handle came from `LoadLibraryW` and is freed once.
        unsafe { FreeLibrary(handle) };
    }
}

#[cfg(not(any(unix, windows)))]
mod os {
    use std::ffi::{CStr, c_void};
    use std::path::Path;

    pub(super) unsafe fn open(_path: &Path) -> Result<*mut c_void, String> {
        Err("this system loads no shared libraries".to_owned())
    }

    pub(super) fn symbol(_handle: *mut c_void, _name: &CStr) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn close(_handle: *mut c_void) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_that_is_not_there_says_so() {
        let missing = Path::new("/no/such/library.so");
        // SAFETY: there is no library, so none of its code runs.
        let error = unsafe { DynamicLibrary::open(missing) }.unwrap_err();
        assert!(!error.is_empty());
    }
}
