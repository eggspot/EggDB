//! The operating system's name for the user at the other end of a local socket.

use crate::local_socket::LocalStream;
use std::io;

/// The name of the user whose program is connected to `stream`.
///
/// # Errors
/// [`io::ErrorKind::Unsupported`] where the system does not say, and the system's error when the
/// user has no name.
pub fn peer_user(stream: &LocalStream) -> io::Result<String> {
    imp::peer_user(stream)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
mod imp {
    use super::LocalStream;
    use std::ffi::{CStr, c_char, c_int};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::ptr;

    const LARGEST_NAME_BUFFER: usize = 1 << 20;

    /// The system's `struct passwd`, whose first field is the name everywhere; the rest is only room.
    #[repr(C, align(8))]
    struct PasswordEntry {
        name: *const c_char,
        rest: [u8; 248],
    }

    unsafe extern "C" {
        fn getpwuid_r(
            user: u32,
            entry: *mut PasswordEntry,
            buffer: *mut c_char,
            length: usize,
            found: *mut *mut PasswordEntry,
        ) -> c_int;
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn peer_number(descriptor: c_int) -> io::Result<u32> {
        const SOL_SOCKET: c_int = 1;
        const SO_PEERCRED: c_int = 17;

        #[repr(C)]
        struct Credentials {
            process: c_int,
            user: u32,
            group: u32,
        }

        unsafe extern "C" {
            fn getsockopt(
                socket: c_int,
                level: c_int,
                name: c_int,
                value: *mut Credentials,
                length: *mut u32,
            ) -> c_int;
        }

        let mut credentials = Credentials {
            process: 0,
            user: u32::MAX,
            group: 0,
        };
        let mut length = size_of::<Credentials>() as u32;
        // SAFETY: the descriptor is open, and the value's place and length are those of `credentials`.
        let status = unsafe {
            getsockopt(
                descriptor,
                SOL_SOCKET,
                SO_PEERCRED,
                &raw mut credentials,
                &raw mut length,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(credentials.user)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn peer_number(descriptor: c_int) -> io::Result<u32> {
        unsafe extern "C" {
            fn getpeereid(socket: c_int, user: *mut u32, group: *mut u32) -> c_int;
        }

        let (mut user, mut group) = (u32::MAX, 0u32);
        // SAFETY: the descriptor is open, and both places are valid for a number.
        let status = unsafe { getpeereid(descriptor, &raw mut user, &raw mut group) };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(user)
    }

    pub(super) fn peer_user(stream: &LocalStream) -> io::Result<String> {
        let user = peer_number(stream.as_raw_fd())?;
        let mut buffer = vec![0u8; 1024];
        loop {
            let mut entry = PasswordEntry {
                name: ptr::null(),
                rest: [0; 248],
            };
            let mut found: *mut PasswordEntry = ptr::null_mut();
            // SAFETY: `entry` is at least as large as the system's structure, and the buffer's length
            // is its own.
            let status = unsafe {
                getpwuid_r(
                    user,
                    &raw mut entry,
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &raw mut found,
                )
            };
            if status == 34 && buffer.len() < LARGEST_NAME_BUFFER {
                let larger = buffer.len() * 4;
                buffer.resize(larger, 0);
                continue;
            }
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status));
            }
            if found.is_null() || entry.name.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the user numbered {user} has no name"),
                ));
            }
            // SAFETY: the system put a NUL-terminated name in `buffer`, which is still there.
            let name = unsafe { CStr::from_ptr(entry.name) };
            return Ok(name.to_string_lossy().into_owned());
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
mod imp {
    use super::LocalStream;
    use std::io;

    pub(super) fn peer_user(_: &LocalStream) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this system does not say whose program is at the other end of a local socket",
        ))
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos", target_os = "freebsd")
))]
mod tests {
    use super::*;

    #[test]
    fn a_program_s_own_socket_belongs_to_its_user() {
        let (here, _there) = LocalStream::pair().unwrap();
        let id = std::process::Command::new("id")
            .arg("-un")
            .output()
            .unwrap();
        let name = String::from_utf8_lossy(&id.stdout).trim().to_owned();
        assert_eq!(peer_user(&here).unwrap(), name);
    }
}
