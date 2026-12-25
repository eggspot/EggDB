//! SQLite's `printf`: C's conversions with `%q`, `%Q`, `%w` and `%z` for SQL text, and the
//! growing texts of `sqlite3_str`.

use crate::abi::{as_int, bytes_in, c_api, live};
use crate::codes::{SQLITE_NOMEM, SQLITE_OK, SQLITE_TOOBIG};
use crate::connection::Sqlite3;
use crate::memory::{copy_text, free};
use std::cell::{Cell, RefCell};
use std::ffi::{VaList, c_char, c_int, c_void};

const SHORT_DIGITS: usize = 16;
const LONG_DIGITS: usize = 26;
const MOST_TEXT_BYTES: usize = 1_000_000_000;
const MOST_WIDTH: usize = 100_000_000;
const MOST_PRECISION: usize = 100_000_000;

/// What a conversion is to be filled with, in the order the format asks for it.
pub(crate) trait Arguments {
    fn integer(&mut self, long: bool) -> i64;
    fn unsigned(&mut self, long: bool) -> u64;
    fn real(&mut self) -> f64;
    fn pointer(&mut self) -> *mut c_void;
}

pub(crate) struct Passed<'l, 'f>(&'l mut VaList<'f>);

impl<'l, 'f> Passed<'l, 'f> {
    /// # Safety
    /// The arguments are those the format this is used with asks for.
    pub(crate) unsafe fn new(list: &'l mut VaList<'f>) -> Self {
        Self(list)
    }
}

impl Arguments for Passed<'_, '_> {
    fn integer(&mut self, long: bool) -> i64 {
        if long {
            // SAFETY: the format says a 64-bit integer is next.
            unsafe { self.0.next_arg::<i64>() }
        } else {
            // SAFETY: the format says an int is next.
            i64::from(unsafe { self.0.next_arg::<c_int>() })
        }
    }

    fn unsigned(&mut self, long: bool) -> u64 {
        if long {
            // SAFETY: the format says a 64-bit integer is next.
            unsafe { self.0.next_arg::<u64>() }
        } else {
            // SAFETY: the format says an unsigned int is next.
            u64::from(unsafe { self.0.next_arg::<std::ffi::c_uint>() })
        }
    }

    fn real(&mut self) -> f64 {
        // SAFETY: the format says a double is next.
        unsafe { self.0.next_arg::<f64>() }
    }

    fn pointer(&mut self) -> *mut c_void {
        // SAFETY: the format says a pointer is next.
        unsafe { self.0.next_arg::<*mut c_void>() }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Shape {
    left: bool,
    plus: bool,
    space: bool,
    alternate: bool,
    zeros: bool,
    commas: bool,
    more: bool,
    long: bool,
    width: usize,
    precision: Option<usize>,
}

/// The first `wanted` digits of `value`, rounded half away from zero, and the power of ten of
/// the first.
fn rounded(value: f64, wanted: usize) -> (Vec<u8>, i32) {
    let written = format!("{:.*e}", wanted.max(1) + 40, value.abs());
    let (digits, exponent) = written.split_once('e').unwrap_or((&written, "0"));
    let mut digits: Vec<u8> = digits.bytes().filter(u8::is_ascii_digit).collect();
    let mut exponent: i32 = exponent.parse().unwrap_or(0);
    let round_up = digits.get(wanted).is_some_and(|&digit| digit >= b'5');
    digits.truncate(wanted);
    if round_up {
        match digits.iter().rposition(|&digit| digit != b'9') {
            Some(at) => {
                digits[at] += 1;
                digits[at + 1..].fill(b'0');
            }
            None => {
                digits.insert(0, b'1');
                exponent += 1;
                digits.truncate(wanted.max(1));
                digits[1..].fill(b'0');
            }
        }
    }
    (digits, exponent)
}

fn power_of_ten(value: f64) -> i32 {
    rounded(value, LONG_DIGITS + 10).1
}

fn digit_at(digits: &[u8], at: i64) -> char {
    usize::try_from(at)
        .ok()
        .and_then(|at| digits.get(at))
        .map_or('0', |&digit| char::from(digit))
}

fn fixed(value: f64, decimals: usize, most: usize) -> String {
    let wanted = i64::from(power_of_ten(value)) + 1 + decimals as i64;
    let (digits, exponent) = match usize::try_from(wanted) {
        Ok(wanted) => rounded(value, wanted.min(most)),
        Err(_) => (Vec::new(), 0),
    };
    let mut out = String::new();
    if exponent < 0 || digits.is_empty() {
        out.push('0');
    }
    let empty = digits.is_empty();
    for at in 0..=i64::from(exponent) {
        if !empty {
            out.push(digit_at(&digits, at));
        }
    }
    if decimals > 0 {
        out.push('.');
        for at in 1..=decimals as i64 {
            out.push(digit_at(&digits, i64::from(exponent) + at));
        }
    }
    out
}

fn scientific(value: f64, decimals: usize, most: usize, letter: char) -> String {
    let (digits, exponent) = rounded(value, (decimals + 1).min(most));
    let exponent = if value == 0.0 { 0 } else { exponent };
    let mut out = String::new();
    out.push(digit_at(&digits, 0));
    if decimals > 0 {
        out.push('.');
        out.extend((1..=decimals as i64).map(|at| digit_at(&digits, at)));
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{out}{letter}{sign}{:02}", exponent.abs())
}

fn without_ending_zeros(number: &str, keeps_one: bool) -> String {
    let (digits, ending) = match number.find(['e', 'E']) {
        Some(at) => number.split_at(at),
        None => (number, ""),
    };
    let Some((whole, decimals)) = digits.split_once('.') else {
        return if keeps_one {
            format!("{digits}.0{ending}")
        } else {
            number.to_owned()
        };
    };
    let decimals = decimals.trim_end_matches('0');
    match (decimals.is_empty(), keeps_one) {
        (true, false) => format!("{whole}{ending}"),
        (true, true) => format!("{whole}.0{ending}"),
        _ => format!("{whole}.{decimals}{ending}"),
    }
}

fn general(value: f64, shape: Shape, letter: char) -> String {
    let most = if shape.more {
        LONG_DIGITS
    } else {
        SHORT_DIGITS
    };
    let precision = shape.precision.unwrap_or(6).max(1);
    let (_, exponent) = rounded(value, precision.min(most));
    let exponent = if value == 0.0 { 0 } else { exponent };
    let number = if exponent < -4 || i64::from(exponent) >= precision as i64 {
        scientific(value, precision - 1, most, letter)
    } else {
        let decimals = precision as i64 - 1 - i64::from(exponent);
        fixed(value, usize::try_from(decimals).unwrap_or(0), most)
    };
    if shape.alternate {
        number
    } else {
        without_ending_zeros(&number, shape.more)
    }
}

/// A floating-point number as SQLite turns it into text.
pub(crate) fn real_text(value: f64) -> String {
    if value.is_nan() {
        return String::new();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Inf" } else { "-Inf" }.to_owned();
    }
    let shape = |digits| Shape {
        more: true,
        precision: Some(digits),
        ..Shape::default()
    };
    let number = general(value, shape(15), 'e');
    if value.is_sign_negative() && value != 0.0 {
        format!("-{number}")
    } else {
        number
    }
}

fn with_commas(digits: &str) -> String {
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn pad(out: &mut Vec<u8>, sign: &str, body: &[u8], shape: Shape, zeros: bool) {
    let length = if shape.more {
        String::from_utf8_lossy(body).chars().count()
    } else {
        body.len()
    };
    let missing = shape.width.saturating_sub(sign.len() + length);
    if !shape.left && !zeros {
        out.resize(out.len() + missing, b' ');
    }
    out.extend_from_slice(sign.as_bytes());
    if !shape.left && zeros {
        out.resize(out.len() + missing, b'0');
    }
    out.extend_from_slice(body);
    if shape.left {
        out.resize(out.len() + missing, b' ');
    }
}

fn sign_of(negative: bool, shape: Shape) -> &'static str {
    match (negative, shape.plus, shape.space) {
        (true, ..) => "-",
        (_, true, _) => "+",
        (_, _, true) => " ",
        _ => "",
    }
}

fn put_integer(out: &mut Vec<u8>, sign: &str, digits: String, shape: Shape) {
    let mut digits = digits;
    let least = shape.precision.unwrap_or(0);
    if digits.len() < least {
        digits.insert_str(0, &"0".repeat(least - digits.len()));
    }
    if shape.commas {
        if shape.zeros && !shape.left {
            while digits.len() + (digits.len() - 1) / 3 + sign.len() < shape.width {
                digits.insert(0, '0');
            }
        }
        digits = with_commas(&digits);
    }
    let zeros = shape.zeros && shape.precision.is_none();
    pad(out, sign, digits.as_bytes(), shape, zeros);
}

fn put_real(out: &mut Vec<u8>, value: f64, shape: Shape, conversion: u8) {
    let sign = sign_of(value.is_sign_negative() && value != 0.0, shape);
    if value.is_nan() {
        pad(out, "", b"NaN", shape, false);
        return;
    }
    if value.is_infinite() {
        let body: &[u8] = if shape.zeros { b"9.0e+999" } else { b"Inf" };
        pad(out, sign, body, shape, false);
        return;
    }
    let most = if shape.more {
        LONG_DIGITS
    } else {
        SHORT_DIGITS
    };
    let decimals = shape.precision.unwrap_or(6);
    let number = match conversion {
        b'f' => fixed(value, decimals, most),
        b'e' | b'E' => scientific(value, decimals, most, char::from(conversion)),
        b'G' => general(value, shape, 'E'),
        _ => general(value, shape, 'e'),
    };
    let number = if decimals == 0 && conversion == b'f' && (shape.alternate || shape.more) {
        format!("{number}.{}", if shape.more { "0" } else { "" })
    } else {
        number
    };
    let number = match (shape.commas, number.split_once('.')) {
        (true, Some((whole, decimals))) if conversion == b'f' => {
            format!("{}.{decimals}", with_commas(whole))
        }
        (true, None) if conversion == b'f' => with_commas(&number),
        _ => number,
    };
    pad(out, sign, number.as_bytes(), shape, shape.zeros);
}

fn cut(text: &[u8], shape: Shape) -> &[u8] {
    let Some(most) = shape.precision else {
        return text;
    };
    if !shape.more {
        return &text[..most.min(text.len())];
    }
    let end = text
        .iter()
        .enumerate()
        .filter(|(_, byte)| *byte & 0xc0 != 0x80)
        .map(|(at, _)| at)
        .nth(most)
        .unwrap_or(text.len());
    &text[..end]
}

fn doubled(text: &[u8], quote: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 2);
    for &byte in text {
        out.push(byte);
        if byte == quote {
            out.push(quote);
        }
    }
    out
}

fn put_text(out: &mut Vec<u8>, text: Option<&[u8]>, shape: Shape, conversion: u8) {
    let body = match (conversion, text) {
        (b'q' | b'w', None) => b"(NULL)".to_vec(),
        (b'Q', None) => b"NULL".to_vec(),
        (_, None) => Vec::new(),
        (b'q', Some(text)) => doubled(cut(text, shape), b'\''),
        (b'w', Some(text)) => doubled(cut(text, shape), b'"'),
        (b'Q', Some(text)) => {
            let mut quoted = vec![b'\''];
            quoted.extend(doubled(cut(text, shape), b'\''));
            quoted.push(b'\'');
            quoted
        }
        (_, Some(text)) => cut(text, shape).to_vec(),
    };
    pad(out, "", &body, shape, false);
}

fn ordinal(number: i64) -> &'static str {
    match (number.unsigned_abs() % 100, number.unsigned_abs() % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    }
}

fn counted(
    format: &[u8],
    at: &mut usize,
    arguments: &mut dyn Arguments,
) -> Option<Result<usize, usize>> {
    if format.get(*at) == Some(&b'*') {
        *at += 1;
        let given = arguments.integer(false);
        let size = usize::try_from(given.unsigned_abs()).unwrap_or(usize::MAX);
        return Some(if given < 0 { Err(size) } else { Ok(size) });
    }
    let mut number = None;
    while let Some(digit) = format.get(*at).filter(|byte| byte.is_ascii_digit()) {
        number = Some(
            number
                .unwrap_or(0usize)
                .saturating_mul(10)
                .saturating_add(usize::from(digit - b'0')),
        );
        *at += 1;
    }
    number.map(Ok)
}

/// Appends `format`, filled with `arguments`, to `out`.
pub(crate) fn format_into(out: &mut Vec<u8>, format: &[u8], arguments: &mut dyn Arguments) {
    let mut at = 0;
    while let Some(&byte) = format.get(at) {
        at += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let mut shape = Shape::default();
        while let Some(&flag) = format.get(at) {
            match flag {
                b'-' => shape.left = true,
                b'+' => shape.plus = true,
                b' ' => shape.space = true,
                b'#' => shape.alternate = true,
                b'0' => shape.zeros = true,
                b',' => shape.commas = true,
                b'!' => shape.more = true,
                _ => break,
            }
            at += 1;
        }
        shape.width = match counted(format, &mut at, arguments) {
            Some(Ok(width)) => width,
            Some(Err(width)) => {
                shape.left = true;
                width
            }
            None => 0,
        }
        .min(MOST_WIDTH);
        if format.get(at) == Some(&b'.') {
            at += 1;
            shape.precision = match counted(format, &mut at, arguments) {
                Some(Ok(precision) | Err(precision)) => Some(precision.min(MOST_PRECISION)),
                None => Some(0),
            };
        }
        while format.get(at) == Some(&b'l') {
            shape.long |= format.get(at + 1) == Some(&b'l') || size_of::<std::ffi::c_long>() == 8;
            at += 1;
        }
        let Some(&conversion) = format.get(at) else {
            out.push(b'%');
            return;
        };
        at += 1;
        convert(out, conversion, shape, arguments);
        if out.len() > MOST_TEXT_BYTES {
            return;
        }
    }
}

fn convert(out: &mut Vec<u8>, conversion: u8, shape: Shape, arguments: &mut dyn Arguments) {
    match conversion {
        b'%' => out.push(b'%'),
        b'n' => {
            arguments.pointer();
        }
        b'd' | b'i' => {
            let value = arguments.integer(shape.long);
            let digits = value.unsigned_abs().to_string();
            put_integer(out, sign_of(value < 0, shape), digits, shape);
        }
        b'r' => {
            let value = arguments.integer(shape.long);
            let digits = format!("{}{}", value.unsigned_abs(), ordinal(value));
            put_integer(out, sign_of(value < 0, shape), digits, shape);
        }
        b'u' => {
            let digits = arguments.unsigned(shape.long).to_string();
            put_integer(out, "", digits, shape);
        }
        b'x' | b'X' | b'o' | b'p' => {
            let value = if conversion == b'p' {
                arguments.pointer() as usize as u64
            } else {
                arguments.unsigned(shape.long)
            };
            let (digits, start) = match conversion {
                b'x' | b'p' => (format!("{value:x}"), "0x"),
                b'X' => (format!("{value:X}"), "0X"),
                _ => (format!("{value:o}"), "0"),
            };
            let start = if shape.alternate && value != 0 {
                start
            } else {
                ""
            };
            put_integer(out, start, digits, shape);
        }
        b'f' | b'e' | b'E' | b'g' | b'G' => {
            put_real(out, arguments.real(), shape, conversion);
        }
        b'c' => {
            let code = arguments.integer(false) as u32;
            let character = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
            let times = shape.precision.unwrap_or(1).max(1);
            let body = character.to_string().repeat(times);
            pad(out, "", body.as_bytes(), shape, false);
        }
        b's' | b'z' | b'q' | b'Q' | b'w' => {
            let pointer = arguments.pointer();
            put_text(out, bytes_in!(pointer, -1), shape, conversion);
            if conversion == b'z' {
                // SAFETY: %z takes memory of this library, which it frees.
                unsafe { free(pointer) };
            }
        }
        other => {
            out.push(b'%');
            out.push(other);
        }
    }
}

/// # Safety
/// `arguments` are those `format`, text that ends in NUL, asks for.
pub(crate) unsafe fn formatted(format: *const c_char, arguments: &mut VaList<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(format) = bytes_in!(format, -1) {
        // SAFETY: the caller passes what the format asks for.
        let mut passed = unsafe { Passed::new(arguments) };
        format_into(&mut out, format, &mut passed);
    }
    out
}

/// # Safety
/// `buffer` has `size` writable bytes, and the arguments are those `format` asks for.
unsafe fn put_formatted(
    size: c_int,
    buffer: *mut c_char,
    format: *const c_char,
    arguments: &mut VaList<'_>,
) -> *mut c_char {
    let Some(room) = usize::try_from(size)
        .ok()
        .and_then(|size| size.checked_sub(1))
    else {
        return buffer;
    };
    if buffer.is_null() {
        return buffer;
    }
    // SAFETY: the caller passes what the format asks for.
    let text = unsafe { formatted(format, arguments) };
    let length = text.len().min(room);
    // SAFETY: the buffer has room for `length` bytes and a NUL.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr().cast(), buffer, length) };
    // SAFETY: as above.
    let end = unsafe { buffer.add(length) };
    // SAFETY: as above.
    unsafe { end.write(0) };
    buffer
}

/// A text that grows, `sqlite3_str`.
#[derive(Debug, Default)]
pub struct Sqlite3Str {
    text: RefCell<Vec<u8>>,
    error: Cell<c_int>,
}

impl Sqlite3Str {
    fn change(&self, change: impl FnOnce(&mut Vec<u8>)) {
        if self.error.get() != SQLITE_OK {
            return;
        }
        let mut text = self.text.borrow_mut();
        change(&mut text);
        if text.len() > MOST_TEXT_BYTES {
            *text = Vec::new();
            self.error.set(SQLITE_TOOBIG);
        }
    }

    pub(crate) fn take(&self) -> Vec<u8> {
        self.text.take()
    }
}

/// Appends to a text as `printf` does.
///
/// # Safety
/// `text` is NULL or a live text of [`sqlite3_str_new`], and the arguments are those `format`
/// asks for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendf(
    text: *mut Sqlite3Str,
    format: *const c_char,
    mut arguments: ...
) {
    // SAFETY: the caller passes what the format asks for.
    let more = unsafe { formatted(format, &mut arguments) };
    if let Some(text) = live!(text) {
        text.change(|bytes| bytes.extend_from_slice(&more));
    }
}

/// Appends to a text as `vprintf` does.
///
/// # Safety
/// As for [`sqlite3_str_appendf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_vappendf(
    text: *mut Sqlite3Str,
    format: *const c_char,
    mut arguments: VaList<'_>,
) {
    // SAFETY: the caller passes what the format asks for.
    let more = unsafe { formatted(format, &mut arguments) };
    if let Some(text) = live!(text) {
        text.change(|bytes| bytes.extend_from_slice(&more));
    }
}

/// A new text written as `printf` writes it, to free with [`sqlite3_free`](crate::sqlite3_free).
///
/// # Safety
/// The arguments are those `format` asks for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mprintf(format: *const c_char, mut arguments: ...) -> *mut c_char {
    // SAFETY: the caller passes what the format asks for.
    copy_text(&unsafe { formatted(format, &mut arguments) })
}

/// [`sqlite3_mprintf`] with a `va_list`.
///
/// # Safety
/// As for [`sqlite3_mprintf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vmprintf(
    format: *const c_char,
    mut arguments: VaList<'_>,
) -> *mut c_char {
    // SAFETY: the caller passes what the format asks for.
    copy_text(&unsafe { formatted(format, &mut arguments) })
}

/// Writes into `buffer`, `size` bytes with the NUL at its end, as `printf` does, and answers it.
///
/// # Safety
/// `buffer` has `size` writable bytes, and the arguments are those `format` asks for.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snprintf(
    size: c_int,
    buffer: *mut c_char,
    format: *const c_char,
    mut arguments: ...
) -> *mut c_char {
    // SAFETY: the same contract.
    unsafe { put_formatted(size, buffer, format, &mut arguments) }
}

/// [`sqlite3_snprintf`] with a `va_list`.
///
/// # Safety
/// As for [`sqlite3_snprintf`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vsnprintf(
    size: c_int,
    buffer: *mut c_char,
    format: *const c_char,
    mut arguments: VaList<'_>,
) -> *mut c_char {
    // SAFETY: the same contract.
    unsafe { put_formatted(size, buffer, format, &mut arguments) }
}

c_api! {
    /// A new, empty text that grows.
    fn sqlite3_str_new(_db: *mut Sqlite3) -> *mut Sqlite3Str {
        Box::into_raw(Box::default())
    }

    /// Ends the text and answers it, to free with `sqlite3_free`; NULL when it is empty or
    /// failed.
    fn sqlite3_str_finish(text: *mut Sqlite3Str) -> *mut c_char {
        if text.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: the caller hands back a text of sqlite3_str_new, used no more.
        let text = unsafe { Box::from_raw(text) };
        let bytes = text.take();
        if bytes.is_empty() {
            std::ptr::null_mut()
        } else {
            copy_text(&bytes)
        }
    }

    /// Ends the text and drops it.
    fn sqlite3_str_free(text: *mut Sqlite3Str) {
        if !text.is_null() {
            // SAFETY: the caller hands back a text of sqlite3_str_new, used no more.
            drop(unsafe { Box::from_raw(text) });
        }
    }

    /// Appends `length` bytes, or all up to the NUL when it is negative.
    fn sqlite3_str_append(text: *mut Sqlite3Str, more: *const c_char, length: c_int) {
        if let (Some(text), Some(more)) = (live!(text), bytes_in!(more, length)) {
            text.change(|bytes| bytes.extend_from_slice(more));
        }
    }

    /// Appends a text that ends in NUL.
    fn sqlite3_str_appendall(text: *mut Sqlite3Str, more: *const c_char) {
        // SAFETY: the same contract.
        unsafe { sqlite3_str_append(text, more, -1) };
    }

    /// Appends `byte` `times` times.
    fn sqlite3_str_appendchar(text: *mut Sqlite3Str, times: c_int, byte: c_char) {
        let times = usize::try_from(times).unwrap_or(0).min(MOST_TEXT_BYTES + 1);
        if let Some(text) = live!(text) {
            text.change(|bytes| bytes.resize(bytes.len() + times, byte as u8));
        }
    }

    /// Makes the text empty again.
    fn sqlite3_str_reset(text: *mut Sqlite3Str) {
        if let Some(text) = live!(text) {
            text.take();
        }
    }

    /// Cuts the text to its first `length` bytes.
    fn sqlite3_str_truncate(text: *mut Sqlite3Str, length: c_int) {
        if let (Some(text), Ok(length)) = (live!(text), usize::try_from(length)) {
            text.text.borrow_mut().truncate(length);
        }
    }

    /// The error the text ran into, or `SQLITE_OK`.
    fn sqlite3_str_errcode(text: *mut Sqlite3Str) -> c_int {
        live!(text).map_or(SQLITE_NOMEM, |text| text.error.get())
    }

    /// How many bytes the text has.
    fn sqlite3_str_length(text: *mut Sqlite3Str) -> c_int {
        live!(text).map_or(0, |text| as_int(text.text.borrow().len()))
    }

    /// The text so far, ending in NUL, until it is changed next; NULL when it is empty.
    fn sqlite3_str_value(text: *mut Sqlite3Str) -> *mut c_char {
        let Some(text) = live!(text) else {
            return std::ptr::null_mut();
        };
        let mut bytes = text.text.borrow_mut();
        if bytes.is_empty() {
            return std::ptr::null_mut();
        }
        bytes.push(0);
        bytes.pop();
        bytes.as_mut_ptr().cast()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Given(Vec<f64>, Vec<i64>);

    impl Arguments for Given {
        fn integer(&mut self, _long: bool) -> i64 {
            self.1.remove(0)
        }

        fn unsigned(&mut self, _long: bool) -> u64 {
            self.1.remove(0) as u64
        }

        fn real(&mut self) -> f64 {
            self.0.remove(0)
        }

        fn pointer(&mut self) -> *mut c_void {
            std::ptr::null_mut()
        }
    }

    fn filled(format: &str, reals: &[f64], integers: &[i64]) -> String {
        let mut out = Vec::new();
        let mut given = Given(reals.to_vec(), integers.to_vec());
        format_into(&mut out, format.as_bytes(), &mut given);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn numbers_are_written_as_sqlite_writes_them() {
        assert_eq!(
            filled("%05d|%-5d|%+d", &[], &[42, 42, 42]),
            "00042|42   |+42"
        );
        assert_eq!(filled("%,d", &[], &[-1_234_567]), "-1,234,567");
        assert_eq!(filled("%#x %X %o", &[], &[255, 255, 8]), "0xff FF 10");
        assert_eq!(filled("%.2f %.0f", &[2.675, 0.5], &[]), "2.67 1");
        assert_eq!(filled("%e", &[12345.678], &[]), "1.234568e+04");
        assert_eq!(filled("%g %g", &[0.0001, 1e-5], &[]), "0.0001 1e-05");
        assert_eq!(filled("%*.*f|", &[1.5], &[8, 3]), "   1.500|");
        assert_eq!(filled("%.3c%%", &[], &[65]), "AAA%");
        assert_eq!(filled("%r %r %r", &[], &[1, 12, 23]), "1st 12th 23rd");
        assert_eq!(filled("%.20f", &[0.1], &[]), "0.10000000000000000000");
        assert_eq!(
            filled("%f %f", &[0.0, 99.999_999_9], &[]),
            "0.000000 100.000000"
        );
        assert_eq!(filled("%Q %q", &[], &[]), "NULL (NULL)");
    }

    #[test]
    fn a_real_keeps_a_decimal_point_as_text() {
        assert_eq!(real_text(1.0), "1.0");
        assert_eq!(real_text(-0.5), "-0.5");
        assert_eq!(real_text(1e100), "1.0e+100");
        assert_eq!(real_text(0.1 + 0.2), "0.3");
        assert_eq!(real_text(123_456_789.125), "123456789.125");
        assert_eq!(real_text(f64::INFINITY), "Inf");
        assert_eq!(real_text(0.0), "0.0");
    }

    #[test]
    fn quotes_in_sql_text_are_doubled() {
        let mut out = Vec::new();
        put_text(&mut out, Some(b"it's"), Shape::default(), b'Q');
        put_text(&mut out, Some(b"a\"b"), Shape::default(), b'w');
        assert_eq!(out, b"'it''s'a\"\"b");
    }
}
