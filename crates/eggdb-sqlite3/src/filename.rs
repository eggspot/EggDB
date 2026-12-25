//! File names as programs pass them to `sqlite3_open_v2`: paths, or `file:` URIs with
//! parameters. A name is kept as SQLite lays it out, so that the functions that read its parts
//! work on any pointer to one: four zero bytes, the path, each parameter's name and value, an
//! empty name, the journal's path and the log's, each ending in NUL.

use crate::abi::{c_api, text_in};
use crate::memory::{allocate, free};
use std::ffi::{CStr, c_char, c_int};

const LEAD: usize = 4;

/// The number a parameter of a URI is written as.
fn number_in(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let hexadecimal = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"));
    let number = match hexadecimal {
        Some(digits) => u64::from_str_radix(digits, 16).ok()? as i64,
        None => digits.parse().ok()?,
    };
    Some(if negative {
        number.wrapping_neg()
    } else {
        number
    })
}

/// Whether a parameter's value means yes, `None` when it means neither.
fn truth_in(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Some(true),
        "no" | "false" | "off" => Some(false),
        text => number_in(text).map(|number| number != 0),
    }
}

/// A path and its URI parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FileName {
    pub(crate) path: String,
    pub(crate) parameters: Vec<(String, String)>,
}

fn decoded(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    let end = out.iter().position(|&byte| byte == 0).unwrap_or(out.len());
    out.truncate(end);
    out
}

fn decoded_text(text: &str) -> String {
    String::from_utf8_lossy(&decoded(text)).into_owned()
}

impl FileName {
    /// Reads `name` as a path or, when `uris` are allowed and it starts with `file:`, a URI.
    pub(crate) fn parse(name: &str, uris: bool) -> Result<Self, String> {
        let Some(uri) = name.strip_prefix("file:").filter(|_| uris) else {
            return Ok(Self {
                path: name.to_owned(),
                parameters: Vec::new(),
            });
        };
        let uri = uri.split('#').next().unwrap_or_default();
        let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
        let path = match path.strip_prefix("//") {
            Some(rest) => {
                let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
                if !authority.is_empty() && authority != "localhost" {
                    return Err(format!("invalid uri authority: {authority}"));
                }
                &rest[authority.len()..]
            }
            None => path,
        };
        let path = decoded_text(path);
        let path = match path.as_bytes() {
            [b'/', drive, b':', ..] if cfg!(windows) && drive.is_ascii_alphabetic() => {
                path[1..].to_owned()
            }
            _ => path,
        };
        let parameters = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decoded_text(key), decoded_text(value))
            })
            .filter(|(key, _)| !key.is_empty())
            .collect();
        Ok(Self { path, parameters })
    }

    pub(crate) fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The name as C programs get it; its path starts at [`KeptName::pointer`].
    pub(crate) fn kept(&self) -> KeptName {
        let journal = format!("{}-journal", self.path);
        let log = format!("{}-wal", self.path);
        let (journal, log) = if self.path.is_empty() {
            (String::new(), String::new())
        } else {
            (journal, log)
        };
        let pairs: Vec<&str> = self
            .parameters
            .iter()
            .flat_map(|(key, value)| [key.as_str(), value.as_str()])
            .collect();
        KeptName(laid_out(&self.path, &pairs, &journal, &log))
    }
}

fn laid_out(path: &str, pairs: &[&str], journal: &str, log: &str) -> Vec<u8> {
    let mut bytes = vec![0; LEAD];
    let mut put = |text: &str| {
        bytes.extend(text.bytes().filter(|byte| *byte != 0));
        bytes.push(0);
    };
    put(path);
    pairs.iter().for_each(|text| put(text));
    put("");
    put(journal);
    put(log);
    bytes.extend([0; LEAD]);
    bytes
}

/// A file name in the form C programs read.
#[derive(Debug)]
pub(crate) struct KeptName(Vec<u8>);

impl KeptName {
    pub(crate) fn pointer(&self) -> *const c_char {
        self.0[LEAD..].as_ptr().cast()
    }
}

/// # Safety
/// `text` points at a part of a file name laid out as this module does.
unsafe fn after(text: *const c_char) -> *const c_char {
    // SAFETY: every part ends in NUL.
    let length = unsafe { CStr::from_ptr(text) }.count_bytes();
    // SAFETY: another part, or the zeros at the name's end, follows.
    unsafe { text.add(length + 1) }
}

/// # Safety
/// `text` points into a file name laid out as this module does.
unsafe fn is_end(text: *const c_char) -> bool {
    // SAFETY: the pointer lies within the name.
    unsafe { text.read() == 0 }
}

/// The start of the path of the name `text` points into.
///
/// # Safety
/// As for [`is_end`].
unsafe fn path_start(text: *const c_char) -> *const c_char {
    let mut at = text;
    loop {
        let is_lead = (1..=LEAD).all(|back| {
            // SAFETY: four zero bytes lie before the path, so the walk back ends inside the name.
            let before = unsafe { at.sub(back) };
            // SAFETY: as above.
            unsafe { is_end(before) }
        });
        if is_lead {
            return at;
        }
        // SAFETY: the path starts further back in the same name.
        at = unsafe { at.sub(1) };
    }
}

/// The parameter names and values of a name, as pointers.
///
/// # Safety
/// `name` is the path of a file name laid out as this module does.
unsafe fn pairs(name: *const c_char) -> (Vec<(*const c_char, *const c_char)>, *const c_char) {
    let mut found = Vec::new();
    // SAFETY: the parameters follow the path.
    let mut at = unsafe { after(name) };
    loop {
        // SAFETY: the walk stops at the empty name after the last parameter.
        if unsafe { is_end(at) } {
            // SAFETY: the journal's path follows the empty name.
            return (found, unsafe { at.add(1) });
        }
        // SAFETY: a value follows each name.
        let value = unsafe { after(at) };
        found.push((at, value));
        // SAFETY: the next name, or the empty one, follows the value.
        at = unsafe { after(value) };
    }
}

fn value_of(name: *const c_char, wanted: *const c_char) -> *const c_char {
    let Some(wanted) = text_in!(wanted).filter(|_| !name.is_null()) else {
        return std::ptr::null();
    };
    // SAFETY: the caller passes a file name of this library.
    let (pairs, _) = unsafe { pairs(name) };
    pairs
        .into_iter()
        .find(|(key, _)| text_in!(*key) == Some(wanted))
        .map_or(std::ptr::null(), |(_, value)| value)
}

c_api! {
    /// The value of a URI parameter of a file name this library gave, NULL when it has none.
    fn sqlite3_uri_parameter(name: *const c_char, parameter: *const c_char) -> *const c_char {
        value_of(name, parameter)
    }

    /// Whether a URI parameter means yes; `otherwise` when it is not there or means neither.
    fn sqlite3_uri_boolean(
        name: *const c_char,
        parameter: *const c_char,
        otherwise: c_int,
    ) -> c_int {
        text_in!(value_of(name, parameter))
            .and_then(truth_in)
            .map_or_else(|| c_int::from(otherwise != 0), c_int::from)
    }

    /// A URI parameter as a number; `otherwise` when it is not there or is none.
    fn sqlite3_uri_int64(
        name: *const c_char,
        parameter: *const c_char,
        otherwise: i64,
    ) -> i64 {
        text_in!(value_of(name, parameter))
            .and_then(number_in)
            .unwrap_or(otherwise)
    }

    /// The name of a URI parameter by its place from 0, NULL past the last.
    fn sqlite3_uri_key(name: *const c_char, place: c_int) -> *const c_char {
        if name.is_null() {
            return std::ptr::null();
        }
        // SAFETY: the caller passes a file name of this library.
        let (pairs, _) = unsafe { pairs(name) };
        usize::try_from(place)
            .ok()
            .and_then(|place| pairs.get(place).copied())
            .map_or(std::ptr::null(), |(key, _)| key)
    }

    /// The database's path, from any part of a file name.
    fn sqlite3_filename_database(name: *const c_char) -> *const c_char {
        if name.is_null() {
            return name;
        }
        // SAFETY: the caller passes a file name of this library.
        unsafe { path_start(name) }
    }

    /// The path of the database's rollback journal, from any part of a file name.
    fn sqlite3_filename_journal(name: *const c_char) -> *const c_char {
        if name.is_null() {
            return name;
        }
        // SAFETY: the caller passes a file name of this library.
        let start = unsafe { path_start(name) };
        // SAFETY: as above.
        unsafe { pairs(start) }.1
    }

    /// The path of the database's write-ahead log, from any part of a file name.
    fn sqlite3_filename_wal(name: *const c_char) -> *const c_char {
        if name.is_null() {
            return name;
        }
        // SAFETY: the same contract.
        let journal = unsafe { sqlite3_filename_journal(name) };
        // SAFETY: the log's path follows the journal's.
        unsafe { after(journal) }
    }

    /// Makes a file name out of its parts, for file systems that open others by one; `pairs`
    /// holds `count` parameters, each a name and a value.
    fn sqlite3_create_filename(
        path: *const c_char,
        journal: *const c_char,
        log: *const c_char,
        count: c_int,
        pairs: *mut *const c_char,
    ) -> *const c_char {
        let texts: Vec<&str> = (0..usize::try_from(count).unwrap_or(0) * 2)
            .filter_map(|at| {
                // SAFETY: the caller passes two pointers for each parameter.
                let place = unsafe { pairs.add(at) };
                // SAFETY: as above.
                text_in!(unsafe { place.read() })
            })
            .collect();
        let bytes = laid_out(
            text_in!(path).unwrap_or_default(),
            &texts,
            text_in!(journal).unwrap_or_default(),
            text_in!(log).unwrap_or_default(),
        );
        let memory = allocate(bytes.len() as u64).cast::<u8>();
        if memory.is_null() {
            return std::ptr::null();
        }
        // SAFETY: the new memory is as long as the bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), memory, bytes.len()) };
        // SAFETY: the path follows the leading zeros.
        unsafe { memory.add(LEAD) }.cast()
    }

    /// Frees a file name [`sqlite3_create_filename`] made.
    fn sqlite3_free_filename(name: *const c_char) {
        if name.is_null() {
            return;
        }
        // SAFETY: the caller passes a file name of this library.
        let start = unsafe { path_start(name) };
        // SAFETY: the memory starts with the zeros before the path.
        let memory = unsafe { start.sub(LEAD) };
        // SAFETY: sqlite3_create_filename allocated it, and it is used no more.
        unsafe { free(memory.cast_mut().cast()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_gives_its_path_and_parameters() {
        let name = "file:///tmp/a%20b.db?mode=ro&cache=shared&x#part";
        let parsed = FileName::parse(name, true).unwrap();
        assert_eq!(parsed.path, "/tmp/a b.db");
        assert_eq!(parsed.parameter("mode"), Some("ro"));
        assert_eq!(parsed.parameter("x"), Some(""));
        assert_eq!(FileName::parse(name, false).unwrap().path, name);
        assert!(FileName::parse("file://elsewhere/a.db", true).is_err());
        assert_eq!(FileName::parse("file:a.db", true).unwrap().path, "a.db");
    }

    #[test]
    fn a_kept_name_gives_its_parts_again() {
        let kept = FileName::parse("file:a.db?one=1&two=no", true)
            .unwrap()
            .kept();
        let name = kept.pointer();
        let text = |pointer: *const c_char| text_in!(pointer).unwrap_or("NULL").to_owned();
        // SAFETY: a file name of this library.
        let journal = unsafe { sqlite3_filename_journal(name) };
        assert_eq!(text(journal), "a.db-journal");
        // SAFETY: as above.
        let log = unsafe { sqlite3_filename_wal(journal) };
        assert_eq!(text(log), "a.db-wal");
        // SAFETY: as above.
        assert_eq!(text(unsafe { sqlite3_filename_database(log) }), "a.db");
        // SAFETY: as above.
        assert_eq!(text(unsafe { sqlite3_uri_key(name, 1) }), "two");
        // SAFETY: as above.
        assert!(unsafe { sqlite3_uri_key(name, 2) }.is_null());
        // SAFETY: as above.
        assert_eq!(unsafe { sqlite3_uri_boolean(name, c"two".as_ptr(), 1) }, 0);
        // SAFETY: as above.
        assert_eq!(unsafe { sqlite3_uri_int64(name, c"one".as_ptr(), 9) }, 1);
        // SAFETY: as above.
        assert_eq!(unsafe { sqlite3_uri_int64(name, c"six".as_ptr(), 9) }, 9);
    }
}
