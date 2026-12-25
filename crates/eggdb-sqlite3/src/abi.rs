//! Helpers for functions that C programs call.

use std::ffi::{CStr, c_char, c_int, c_void};

/// Defines functions of SQLite's C interface, each exported under its own name.
macro_rules! c_api {
    ($($(#[$meta:meta])* fn $name:ident($($argument:ident: $kind:ty),* $(,)?) $(-> $answer:ty)? $body:block)*) => {$(
        $(#[$meta])*
        ///
        /// # Safety
        /// Every pointer is NULL where SQLite's interface allows it, or what that interface asks
        /// for: a live object of this library, readable text that ends in NUL or has the length
        /// given, a function that keeps SQLite's contract, or writable memory for the answer.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($argument: $kind),*) $(-> $answer)? $body
    )*};
}

/// Defines functions of SQLite's C interface that take no pointer.
macro_rules! c_api_safe {
    ($($(#[$meta:meta])* fn $name:ident($($argument:ident: $kind:ty),* $(,)?) $(-> $answer:ty)? $body:block)*) => {$(
        $(#[$meta])*
        #[unsafe(no_mangle)]
        pub extern "C" fn $name($($argument: $kind),*) $(-> $answer)? $body
    )*};
}

/// The object behind a pointer a C caller passed, `None` for NULL.
macro_rules! live {
    ($pointer:expr) => {{
        // SAFETY: the caller passes NULL or a live object of this library, as the interface asks.
        unsafe { $pointer.as_ref() }
    }};
}

/// The text behind a pointer a C caller passed, `None` for NULL and for text not in UTF-8.
macro_rules! text_in {
    ($pointer:expr) => {{
        // SAFETY: the caller passes NULL or text that ends in NUL and lives during the call.
        unsafe { $crate::abi::text_of($pointer) }
    }};
}

/// Bytes a C caller passed with a length, or up to their NUL when it is negative.
macro_rules! bytes_in {
    ($pointer:expr, $length:expr) => {{
        // SAFETY: the caller passes NULL, that many readable bytes, or text that ends in NUL.
        unsafe { $crate::abi::bytes_of($pointer.cast(), i64::from($length)) }
    }};
}

/// Writes an answer where a C caller asked for it, or nowhere when it passed NULL.
macro_rules! put {
    ($pointer:expr, $value:expr) => {{
        let pointer = $pointer;
        let value = $value;
        if !pointer.is_null() {
            // SAFETY: the caller passes writable memory for one answer of this type.
            unsafe { pointer.write(value) };
        }
    }};
}

/// Calls a function the C program gave.
macro_rules! call {
    ($function:expr, $($argument:expr),* $(,)?) => {{
        // SAFETY: the program's function keeps SQLite's contract, and what it is passed lives
        // until it returns.
        unsafe { $function($($argument),*) }
    }};
}

pub(crate) use {bytes_in, c_api, c_api_safe, call, live, put, text_in};

/// A function that frees memory the program handed over.
pub type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;

/// # Safety
/// `text` is NULL or readable text that ends in NUL and lives as long as `'a`.
pub(crate) unsafe fn text_of<'a>(text: *const c_char) -> Option<&'a str> {
    if text.is_null() {
        return None;
    }
    // SAFETY: the caller passes text that ends in NUL.
    unsafe { CStr::from_ptr(text) }.to_str().ok()
}

/// # Safety
/// `bytes` is NULL, or points to `length` readable bytes, or to bytes that end in NUL when
/// `length` is negative; they live as long as `'a`.
pub(crate) unsafe fn bytes_of<'a>(bytes: *const u8, length: i64) -> Option<&'a [u8]> {
    if bytes.is_null() {
        return None;
    }
    Some(match usize::try_from(length) {
        // SAFETY: the caller passes `length` readable bytes.
        Ok(length) => unsafe { std::slice::from_raw_parts(bytes, length) },
        // SAFETY: a negative length means bytes that end in NUL.
        Err(_) => unsafe { CStr::from_ptr(bytes.cast()) }.to_bytes(),
    })
}

/// The 16-bit units of UTF-16 text in this machine's byte order: `length` bytes of it, or up to
/// its first zero unit when `length` is negative.
///
/// # Safety
/// `text` is NULL or points to that much readable text.
pub(crate) unsafe fn units_of(text: *const c_void, length: i64) -> Option<Vec<u16>> {
    if text.is_null() {
        return None;
    }
    let text = text.cast::<u16>();
    let mut units = Vec::new();
    let most = usize::try_from(length).map_or(usize::MAX, |bytes| bytes / 2);
    while units.len() < most {
        // SAFETY: the unit lies within the text, whose end has not been reached yet.
        let place = unsafe { text.add(units.len()) };
        // SAFETY: as above; the text need not be aligned.
        let unit = unsafe { place.read_unaligned() };
        if length < 0 && unit == 0 {
            break;
        }
        units.push(unit);
    }
    Some(units)
}

/// Frees memory the program handed over, unless it asked for a copy or keeps it itself.
pub(crate) fn release(destructor: Destructor, pointer: *mut c_void) {
    let Some(destroy) = destructor else {
        return;
    };
    if destroy as usize == usize::MAX || pointer.is_null() {
        return;
    }
    call!(destroy, pointer);
}

/// A length as SQLite's interface answers it.
pub(crate) fn as_int(length: usize) -> c_int {
    c_int::try_from(length).unwrap_or(c_int::MAX)
}
