//! The values of SQL as C programs see them, `sqlite3_value`: one kept value, and its text in
//! UTF-8 and UTF-16 once a program asked for it.

use crate::abi::{Destructor, as_int, c_api, live, release, text_in};
use crate::codes::{
    SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_TEXT, SQLITE_UTF8,
};
use crate::printf::real_text;
use eggdb::sql::{Parameter, SqlType, Value};
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::{c_char, c_double, c_int, c_uint, c_void};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// A value in one of SQLite's storage classes, or a pointer one part of a program passes another.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum Datum {
    #[default]
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    Pointer(u64),
}

#[derive(Debug)]
struct PassedPointer {
    address: usize,
    kind: String,
}

fn pointers() -> MutexGuard<'static, HashMap<u64, PassedPointer>> {
    static POINTERS: OnceLock<Mutex<HashMap<u64, PassedPointer>>> = OnceLock::new();
    POINTERS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// What the text that stands for a pointer inside the engine starts with. No SQL can guess it,
/// so none can make a pointer.
fn pointer_mark() -> &'static str {
    static MARK: OnceLock<String> = OnceLock::new();
    MARK.get_or_init(|| {
        let mut secret = [0u8; 16];
        crate::system::fill_random(&mut secret);
        let secret: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("\u{1}pointer {secret} ")
    })
}

/// A pointer the program handed over with its kind; its destructor runs when this goes.
#[derive(Debug)]
pub(crate) struct HeldPointer {
    id: u64,
    address: *mut c_void,
    destroy: Destructor,
}

impl HeldPointer {
    pub(crate) fn new(address: *mut c_void, kind: &str, destroy: Destructor) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let passed = PassedPointer {
            address: address as usize,
            kind: kind.to_owned(),
        };
        pointers().insert(id, passed);
        Self {
            id,
            address,
            destroy,
        }
    }

    pub(crate) fn datum(&self) -> Datum {
        Datum::Pointer(self.id)
    }
}

impl Drop for HeldPointer {
    fn drop(&mut self) {
        pointers().remove(&self.id);
        release(self.destroy, self.address);
    }
}

fn leading(text: &str, reals: bool) -> &str {
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        bytes
            .iter()
            .skip(from)
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let whole = digits(sign);
    let mut end = sign + whole;
    if !reals {
        return &text[..end];
    }
    let mut any = whole > 0;
    if bytes.get(end) == Some(&b'.') {
        let decimals = digits(end + 1);
        any |= decimals > 0;
        end += 1 + decimals;
    }
    if !any {
        return "";
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    &text[..end]
}

fn integer_in(text: &str) -> i64 {
    let digits = leading(text.trim_start(), false);
    digits.parse().unwrap_or_else(|_| {
        if !digits.contains(|digit: char| digit.is_ascii_digit()) {
            0
        } else if digits.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

fn real_in(text: &str) -> f64 {
    leading(text.trim_start(), true).parse().unwrap_or(0.0)
}

impl Datum {
    pub(crate) fn of(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Boolean(flag) => Self::Integer(i64::from(*flag)),
            Value::SmallInt(number) => Self::Integer(i64::from(*number)),
            Value::Integer(number) => Self::Integer(i64::from(*number)),
            Value::BigInt(number) => Self::Integer(*number),
            Value::Real(number) => Self::Real(f64::from(*number)),
            Value::Double(number) => Self::Real(*number),
            Value::Bytea(bytes) => Self::Blob(bytes.clone()),
            Value::Text(text) => {
                let id = text
                    .strip_prefix('\u{1}')
                    .and_then(|_| text.strip_prefix(pointer_mark()))
                    .and_then(|id| id.parse().ok());
                id.map_or_else(|| Self::Text(text.clone()), Self::Pointer)
            }
            other => other.to_text().map_or(Self::Null, Self::Text),
        }
    }

    pub(crate) fn to_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Integer(number) => Value::BigInt(*number),
            Self::Real(number) if number.is_nan() => Value::Null,
            Self::Real(number) => Value::Double(*number),
            Self::Text(text) => Value::Text(text.clone()),
            Self::Blob(bytes) => Value::Bytea(bytes.clone()),
            Self::Pointer(id) => Value::Text(format!("{}{id}", pointer_mark())),
        }
    }

    pub(crate) fn to_parameter(&self) -> Parameter {
        let typed = |declared, value| Parameter {
            declared_type: Some(declared),
            value: Some(value),
        };
        match self.to_value() {
            Value::BigInt(number) => typed(SqlType::BigInt, number.to_string()),
            Value::Double(number) => typed(SqlType::Double, format!("{number:?}")),
            Value::Text(text) => typed(SqlType::Text, text),
            Value::Bytea(bytes) => {
                let mut text = String::with_capacity(2 + bytes.len() * 2);
                text.push_str("\\x");
                for byte in bytes {
                    text.extend(
                        [byte >> 4, byte & 15]
                            .map(|digit| char::from_digit(u32::from(digit), 16).unwrap_or('0')),
                    );
                }
                typed(SqlType::Bytea, text)
            }
            _ => Parameter {
                declared_type: None,
                value: None,
            },
        }
    }

    pub(crate) fn storage_class(&self) -> c_int {
        match self {
            Self::Null | Self::Pointer(_) => SQLITE_NULL,
            Self::Integer(_) => SQLITE_INTEGER,
            Self::Real(_) => SQLITE_FLOAT,
            Self::Text(_) => SQLITE_TEXT,
            Self::Blob(_) => SQLITE_BLOB,
        }
    }

    pub(crate) fn integer(&self) -> i64 {
        match self {
            Self::Null | Self::Pointer(_) => 0,
            Self::Integer(number) => *number,
            Self::Real(number) => *number as i64,
            Self::Text(text) => integer_in(text),
            Self::Blob(bytes) => integer_in(&String::from_utf8_lossy(bytes)),
        }
    }

    pub(crate) fn real(&self) -> f64 {
        match self {
            Self::Null | Self::Pointer(_) => 0.0,
            Self::Integer(number) => *number as f64,
            Self::Real(number) => *number,
            Self::Text(text) => real_in(text),
            Self::Blob(bytes) => real_in(&String::from_utf8_lossy(bytes)),
        }
    }

    /// The value's text, or a blob's bytes; `None` for NULL.
    pub(crate) fn bytes(&self) -> Option<Cow<'_, [u8]>> {
        Some(match self {
            Self::Null | Self::Pointer(_) => return None,
            Self::Integer(number) => Cow::Owned(number.to_string().into_bytes()),
            Self::Real(number) => Cow::Owned(real_text(*number).into_bytes()),
            Self::Text(text) => Cow::Borrowed(text.as_bytes()),
            Self::Blob(bytes) => Cow::Borrowed(bytes),
        })
    }

    /// The value as a literal SQL reads back.
    pub(crate) fn literal(&self) -> String {
        match self {
            Self::Null | Self::Pointer(_) => "NULL".to_owned(),
            Self::Integer(number) => number.to_string(),
            Self::Real(number) => real_text(*number),
            Self::Text(text) => format!("'{}'", text.replace('\'', "''")),
            Self::Blob(bytes) => {
                let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("x'{digits}'")
            }
        }
    }

    /// The value with text that is a number, spaces around it aside, turned into that number.
    pub(crate) fn numeric(&self) -> Self {
        let Self::Text(text) = self else {
            return self.clone();
        };
        let trimmed = text.trim();
        if trimmed.is_empty() || leading(trimmed, true) != trimmed {
            return self.clone();
        }
        match trimmed.parse() {
            Ok(number) => Self::Integer(number),
            Err(_) => Self::Real(real_in(trimmed)),
        }
    }

    /// Text of a C program in one of SQLite's encodings.
    pub(crate) fn text_of(bytes: &[u8]) -> Self {
        Self::Text(String::from_utf8_lossy(bytes).into_owned())
    }

    pub(crate) fn text_of_units(units: &[u16]) -> Self {
        Self::Text(String::from_utf16_lossy(units))
    }
}

/// UTF-16 text as `bytes` holds it, in little-endian or big-endian order; a mark at its start
/// that tells otherwise wins.
pub(crate) fn units_in(bytes: &[u8], big_endian: bool) -> Vec<u16> {
    let units = |big_endian: bool| -> Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|pair| match big_endian {
                true => u16::from_be_bytes([pair[0], pair[1]]),
                false => u16::from_le_bytes([pair[0], pair[1]]),
            })
            .collect()
    };
    let mut found = units(big_endian);
    if found.first() == Some(&0xfffe) {
        found = units(!big_endian);
    }
    if found.first() == Some(&0xfeff) {
        found.remove(0);
    }
    found
}

/// UTF-16 text of this machine's byte order as a C program gets it, ending in a zero unit.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// A value, `sqlite3_value`.
#[derive(Debug, Default)]
pub struct Sqlite3Value {
    datum: RefCell<Datum>,
    subtype: Cell<u32>,
    bound: Cell<bool>,
    narrow: OnceCell<Vec<u8>>,
    wide: OnceCell<Vec<u16>>,
    swapped: OnceCell<Vec<u16>>,
}

impl Sqlite3Value {
    pub(crate) fn new(datum: Datum) -> Self {
        Self {
            datum: RefCell::new(datum),
            ..Self::default()
        }
    }

    pub(crate) fn with_subtype(datum: Datum, subtype: u32) -> Self {
        let value = Self::new(datum);
        value.subtype.set(subtype);
        value
    }

    pub(crate) fn datum(&self) -> Datum {
        self.datum.borrow().clone()
    }

    pub(crate) fn subtype(&self) -> u32 {
        self.subtype.get()
    }

    pub(crate) fn storage_class(&self) -> c_int {
        self.datum.borrow().storage_class()
    }

    pub(crate) fn integer(&self) -> i64 {
        self.datum.borrow().integer()
    }

    pub(crate) fn real(&self) -> f64 {
        self.datum.borrow().real()
    }

    fn narrow(&self) -> Option<&Vec<u8>> {
        if self.storage_class() == SQLITE_NULL {
            return None;
        }
        Some(self.narrow.get_or_init(|| {
            let datum = self.datum.borrow();
            let mut bytes = datum.bytes().unwrap_or_default().into_owned();
            bytes.push(0);
            bytes
        }))
    }

    fn wide(&self) -> Option<&Vec<u16>> {
        let narrow = self.narrow()?;
        Some(
            self.wide
                .get_or_init(|| wide(&String::from_utf8_lossy(&narrow[..narrow.len() - 1]))),
        )
    }

    pub(crate) fn text(&self) -> *const u8 {
        self.narrow().map_or(std::ptr::null(), |text| text.as_ptr())
    }

    pub(crate) fn text16(&self) -> *const c_void {
        self.wide()
            .map_or(std::ptr::null(), |text| text.as_ptr().cast())
    }

    fn text16_in(&self, big_endian: bool) -> *const c_void {
        if big_endian == cfg!(target_endian = "big") {
            return self.text16();
        }
        let Some(wide) = self.wide() else {
            return std::ptr::null();
        };
        self.swapped
            .get_or_init(|| wide.iter().map(|unit| unit.swap_bytes()).collect())
            .as_ptr()
            .cast()
    }

    /// A blob's bytes; NULL for an empty one, as SQLite answers.
    pub(crate) fn blob(&self) -> *const c_void {
        match self.length() {
            0 => std::ptr::null(),
            _ => self.text().cast(),
        }
    }

    pub(crate) fn length(&self) -> usize {
        self.narrow().map_or(0, |text| text.len() - 1)
    }

    pub(crate) fn length16(&self) -> usize {
        self.wide().map_or(0, |text| (text.len() - 1) * 2)
    }

    /// The pointer passed as `kind`, NULL for any other value.
    pub(crate) fn pointer_of(&self, kind: &std::ffi::CStr) -> *mut c_void {
        self.pointer(kind.to_str().unwrap_or_default())
    }

    fn pointer(&self, kind: &str) -> *mut c_void {
        let Datum::Pointer(id) = *self.datum.borrow() else {
            return std::ptr::null_mut();
        };
        pointers()
            .get(&id)
            .filter(|passed| passed.kind == kind)
            .map_or(std::ptr::null_mut(), |passed| passed.address as *mut c_void)
    }
}

/// The datum behind a value a C caller passed, NULL's for none.
pub(crate) fn datum_of(value: Option<&Sqlite3Value>) -> Datum {
    value.map_or(Datum::Null, Sqlite3Value::datum)
}

c_api! {
    /// The value's storage class: `SQLITE_INTEGER`, `SQLITE_FLOAT`, `SQLITE_TEXT`,
    /// `SQLITE_BLOB` or `SQLITE_NULL`.
    fn sqlite3_value_type(value: *mut Sqlite3Value) -> c_int {
        live!(value).map_or(SQLITE_NULL, Sqlite3Value::storage_class)
    }

    /// The value's storage class once text that is a number has been turned into that number.
    fn sqlite3_value_numeric_type(value: *mut Sqlite3Value) -> c_int {
        let Some(value) = live!(value) else {
            return SQLITE_NULL;
        };
        let numeric = value.datum.borrow().numeric();
        value.datum.replace(numeric);
        value.storage_class()
    }

    /// The value as a 64-bit integer.
    fn sqlite3_value_int64(value: *mut Sqlite3Value) -> i64 {
        live!(value).map_or(0, Sqlite3Value::integer)
    }

    /// The low 32 bits of the value as an integer.
    fn sqlite3_value_int(value: *mut Sqlite3Value) -> c_int {
        live!(value).map_or(0, |value| value.integer() as c_int)
    }

    /// The value as a floating-point number.
    fn sqlite3_value_double(value: *mut Sqlite3Value) -> c_double {
        live!(value).map_or(0.0, Sqlite3Value::real)
    }

    /// The value as UTF-8 text that ends in NUL and lives as long as the value; NULL for SQL's
    /// NULL.
    fn sqlite3_value_text(value: *mut Sqlite3Value) -> *const u8 {
        live!(value).map_or(std::ptr::null(), Sqlite3Value::text)
    }

    /// The value as UTF-16 text in this machine's byte order.
    fn sqlite3_value_text16(value: *mut Sqlite3Value) -> *const c_void {
        live!(value).map_or(std::ptr::null(), Sqlite3Value::text16)
    }

    /// The value as little-endian UTF-16 text.
    fn sqlite3_value_text16le(value: *mut Sqlite3Value) -> *const c_void {
        live!(value).map_or(std::ptr::null(), |value| value.text16_in(false))
    }

    /// The value as big-endian UTF-16 text.
    fn sqlite3_value_text16be(value: *mut Sqlite3Value) -> *const c_void {
        live!(value).map_or(std::ptr::null(), |value| value.text16_in(true))
    }

    /// The value's bytes; NULL when there are none.
    fn sqlite3_value_blob(value: *mut Sqlite3Value) -> *const c_void {
        live!(value).map_or(std::ptr::null(), Sqlite3Value::blob)
    }

    /// How many bytes the blob or the UTF-8 text has, the NUL at its end not counted.
    fn sqlite3_value_bytes(value: *mut Sqlite3Value) -> c_int {
        live!(value).map_or(0, |value| as_int(value.length()))
    }

    /// How many bytes the UTF-16 text has, the zero unit at its end not counted.
    fn sqlite3_value_bytes16(value: *mut Sqlite3Value) -> c_int {
        live!(value).map_or(0, |value| as_int(value.length16()))
    }

    /// The pointer passed with the same `kind`, NULL for any other value.
    fn sqlite3_value_pointer(value: *mut Sqlite3Value, kind: *const c_char) -> *mut c_void {
        match (live!(value), text_in!(kind)) {
            (Some(value), Some(kind)) => value.pointer(kind),
            _ => std::ptr::null_mut(),
        }
    }

    /// The subtype the function that made the value gave it, or 0.
    fn sqlite3_value_subtype(value: *mut Sqlite3Value) -> c_uint {
        live!(value).map_or(0, Sqlite3Value::subtype)
    }

    /// 1 in an update of a virtual table for a column the update leaves as it is; EggDB hands
    /// such a column's value over instead, so 0.
    fn sqlite3_value_nochange(_value: *mut Sqlite3Value) -> c_int {
        0
    }

    /// 1 when the value is known to come from `sqlite3_bind_*`.
    fn sqlite3_value_frombind(value: *mut Sqlite3Value) -> c_int {
        live!(value).map_or(0, |value| c_int::from(value.bound.get()))
    }

    /// The encoding text is kept in: `SQLITE_UTF8`.
    fn sqlite3_value_encoding(_value: *mut Sqlite3Value) -> c_int {
        SQLITE_UTF8
    }

    /// A copy of the value that lives until [`sqlite3_value_free`].
    fn sqlite3_value_dup(value: *const Sqlite3Value) -> *mut Sqlite3Value {
        let Some(value) = live!(value) else {
            return std::ptr::null_mut();
        };
        let copy = match value.datum() {
            Datum::Pointer(_) => Datum::Null,
            datum => datum,
        };
        Box::into_raw(Box::new(Sqlite3Value::with_subtype(copy, value.subtype())))
    }

    /// Frees a copy [`sqlite3_value_dup`] made.
    fn sqlite3_value_free(value: *mut Sqlite3Value) {
        if !value.is_null() {
            // SAFETY: the caller hands back a copy sqlite3_value_dup made, used no more.
            drop(unsafe { Box::from_raw(value) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_becomes_the_number_it_starts_with() {
        let text = |text: &str| Datum::Text(text.to_owned());
        assert_eq!(text(" 12abc").integer(), 12);
        assert_eq!(text("-1.5e1x").real(), -15.0);
        assert_eq!(text("99999999999999999999").integer(), i64::MAX);
        assert_eq!(text("e5").real(), 0.0);
        assert_eq!(text(" 7 ").numeric(), Datum::Integer(7));
        assert_eq!(text("7.50").numeric(), Datum::Real(7.5));
        assert_eq!(text("7a").numeric(), text("7a"));
        assert_eq!(Datum::Real(1e300).integer(), i64::MAX);
    }

    #[test]
    fn a_pointer_reads_as_null_and_only_its_kind_gets_it() {
        let mut target = 5;
        let address = (&raw mut target).cast();
        let held = HeldPointer::new(address, "egg", None);
        let through_the_engine = Datum::of(&held.datum().to_value());
        let value = Sqlite3Value::new(through_the_engine.clone());
        assert_eq!(value.storage_class(), SQLITE_NULL);
        assert_eq!(value.pointer("egg"), address);
        assert!(value.pointer("other").is_null());
        assert_eq!(through_the_engine.literal(), "NULL");
        drop(held);
        assert!(value.pointer("egg").is_null());
    }

    #[test]
    fn utf16_text_is_read_in_the_order_its_mark_tells() {
        assert_eq!(units_in(&[0, 0x61], true), [0x61]);
        assert_eq!(units_in(&[0xfe, 0xff, 0, 0x61], false), [0x61]);
        assert_eq!(units_in(&[0xff, 0xfe, 0x61, 0], false), [0x61]);
        let value = Sqlite3Value::new(Datum::Text("é𝄞".to_owned()));
        assert_eq!((value.length(), value.length16()), (6, 6));
    }
}
