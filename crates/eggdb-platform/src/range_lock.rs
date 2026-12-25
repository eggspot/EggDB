//! Locks on a range of a file's bytes, shared between programs: POSIX advisory record locks on
//! Unix systems and `LockFileEx` ranges on Windows. File formats that several programs open at
//! once, such as SQLite's, coordinate through them.
//!
//! On Unix the locks belong to the process: two handles of one process never conflict, and
//! closing any handle on a file drops every lock the process holds on that file. A program that
//! uses these locks therefore keeps one handle per file for as long as it needs the locks.

use std::fs::File;
use std::io;

/// What [`lock_range`] does to a range of bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeLock {
    /// Shared with other shared locks; the file must be open for reading.
    Shared,
    /// Held alone; the file must be open for writing.
    Exclusive,
    /// Not locked.
    Unlocked,
}

/// Changes this program's lock on the `length` bytes of `file` from `start`, without waiting.
/// Answers `false` when another program's lock is in the way. On Unix a range already locked
/// changes from one kind to the other; on Windows it must be unlocked first.
///
/// # Errors
/// The system refused for another reason, or has no such locks.
pub fn lock_range(file: &File, start: u64, length: u64, lock: RangeLock) -> io::Result<bool> {
    imp::lock_range(file, start, length, lock)
}

/// Whether another program holds a lock on the range that an exclusive lock would conflict
/// with. A lock of this program's own does not count on Unix.
///
/// # Errors
/// As for [`lock_range`].
pub fn is_range_locked(file: &File, start: u64, length: u64) -> io::Result<bool> {
    imp::is_range_locked(file, start, length)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod imp {
    use super::RangeLock;
    use std::ffi::c_int;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    const SEEK_SET: i16 = 0;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod values {
        use std::ffi::c_int;

        #[cfg(target_pointer_width = "64")]
        pub(super) const GET_LOCK: c_int = 5;
        #[cfg(target_pointer_width = "64")]
        pub(super) const SET_LOCK: c_int = 6;
        #[cfg(not(target_pointer_width = "64"))]
        pub(super) const GET_LOCK: c_int = 12;
        #[cfg(not(target_pointer_width = "64"))]
        pub(super) const SET_LOCK: c_int = 13;
        pub(super) const READ_LOCK: i16 = 0;
        pub(super) const WRITE_LOCK: i16 = 1;
        pub(super) const UNLOCK: i16 = 2;

        #[repr(C)]
        #[derive(Default)]
        pub(super) struct RecordLock {
            pub(super) kind: i16,
            pub(super) whence: i16,
            pub(super) start: i64,
            pub(super) length: i64,
            pub(super) process: c_int,
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    mod values {
        use std::ffi::c_int;

        #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
        pub(super) const GET_LOCK: c_int = 11;
        #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
        pub(super) const SET_LOCK: c_int = 12;
        #[cfg(not(any(target_os = "freebsd", target_os = "dragonfly")))]
        pub(super) const GET_LOCK: c_int = 7;
        #[cfg(not(any(target_os = "freebsd", target_os = "dragonfly")))]
        pub(super) const SET_LOCK: c_int = 8;
        pub(super) const READ_LOCK: i16 = 1;
        pub(super) const UNLOCK: i16 = 2;
        pub(super) const WRITE_LOCK: i16 = 3;

        #[repr(C)]
        #[derive(Default)]
        pub(super) struct RecordLock {
            pub(super) start: i64,
            pub(super) length: i64,
            pub(super) process: c_int,
            pub(super) kind: i16,
            pub(super) whence: i16,
            pub(super) system: c_int,
        }
    }

    use values::{GET_LOCK, READ_LOCK, RecordLock, SET_LOCK, UNLOCK, WRITE_LOCK};

    unsafe extern "C" {
        fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
    }

    fn record(start: u64, length: u64, kind: i16) -> io::Result<RecordLock> {
        let offset = |value: u64| {
            i64::try_from(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        };
        Ok(RecordLock {
            kind,
            whence: SEEK_SET,
            start: offset(start)?,
            length: offset(length)?,
            ..RecordLock::default()
        })
    }

    pub(super) fn lock_range(
        file: &File,
        start: u64,
        length: u64,
        lock: RangeLock,
    ) -> io::Result<bool> {
        let kind = match lock {
            RangeLock::Shared => READ_LOCK,
            RangeLock::Exclusive => WRITE_LOCK,
            RangeLock::Unlocked => UNLOCK,
        };
        let mut wanted = record(start, length, kind)?;
        loop {
            // SAFETY: `file` keeps the descriptor open for the call, and the command takes a
            // pointer to a `struct flock`, which `wanted` lays out as this system does.
            let answer = unsafe { fcntl(file.as_raw_fd(), SET_LOCK, &raw mut wanted) };
            if answer != -1 {
                return Ok(true);
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock | io::ErrorKind::PermissionDenied => return Ok(false),
                _ => return Err(error),
            }
        }
    }

    pub(super) fn is_range_locked(file: &File, start: u64, length: u64) -> io::Result<bool> {
        let mut asked = record(start, length, WRITE_LOCK)?;
        // SAFETY: as in `lock_range`; the call fills `asked` with the lock in the way.
        let answer = unsafe { fcntl(file.as_raw_fd(), GET_LOCK, &raw mut asked) };
        if answer == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(asked.kind != UNLOCK)
    }
}

#[cfg(windows)]
mod imp {
    use super::RangeLock;
    use crate::os_fs::windows_lock::{
        ERROR_LOCK_VIOLATION, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        Overlapped, UnlockFileEx,
    };
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    const ERROR_NOT_LOCKED: i32 = 158;

    fn halves(value: u64) -> (u32, u32) {
        (value as u32, (value >> 32) as u32)
    }

    pub(super) fn lock_range(
        file: &File,
        start: u64,
        length: u64,
        lock: RangeLock,
    ) -> io::Result<bool> {
        let (low, high) = halves(length);
        let mut overlapped = Overlapped::at(start);
        let flags = match lock {
            RangeLock::Shared => LOCKFILE_FAIL_IMMEDIATELY,
            RangeLock::Exclusive => LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK,
            RangeLock::Unlocked => {
                // SAFETY: the handle is open for the call, and `overlapped` lives until the
                // synchronous call returns.
                let unlocked =
                    unsafe { UnlockFileEx(file.as_raw_handle(), 0, low, high, &mut overlapped) };
                let error = io::Error::last_os_error();
                return if unlocked != 0 || error.raw_os_error() == Some(ERROR_NOT_LOCKED) {
                    Ok(true)
                } else {
                    Err(error)
                };
            }
        };
        // SAFETY: as above.
        let locked =
            unsafe { LockFileEx(file.as_raw_handle(), flags, 0, low, high, &mut overlapped) };
        if locked != 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    pub(super) fn is_range_locked(file: &File, start: u64, length: u64) -> io::Result<bool> {
        if !lock_range(file, start, length, RangeLock::Shared)? {
            return Ok(true);
        }
        lock_range(file, start, length, RangeLock::Unlocked)?;
        Ok(false)
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
)))]
mod imp {
    use super::RangeLock;
    use std::fs::File;
    use std::io;

    pub(super) fn lock_range(_: &File, _: u64, _: u64, _: RangeLock) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn is_range_locked(_: &File, _: u64, _: u64) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{RangeLock, is_range_locked, lock_range};
    use std::process::Command;

    #[test]
    fn a_range_this_program_locks_can_change_kind_and_be_released() {
        let path = std::env::temp_dir().join(format!("eggdb-range-lock-{}", std::process::id()));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        for lock in [
            RangeLock::Shared,
            RangeLock::Exclusive,
            RangeLock::Shared,
            RangeLock::Unlocked,
        ] {
            assert!(lock_range(&file, 1 << 30, 510, lock).unwrap());
        }
        assert!(!is_range_locked(&file, 1 << 30, 510).unwrap());
        assert!(lock_range(&file, u64::MAX, 1, RangeLock::Shared).is_err());
        assert!(Command::new("rm").arg(&path).status().unwrap().success());
    }
}
