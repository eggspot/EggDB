use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{Value, compare_values};
use std::cmp::Ordering;
use std::hash::{BuildHasher, Hasher};

const SIGNIFICANT_DIGITS: usize = 15;

pub(crate) const MAX_TEXT_BYTES: usize = 1_000_000_000;

fn too_big() -> SqlError {
    SqlError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "string or blob too big").with_sqlite_code(18)
}

fn within_limit(bytes: usize) -> SqlResult<()> {
    if bytes > MAX_TEXT_BYTES {
        Err(too_big())
    } else {
        crate::memory::check_value_bytes(bytes)
    }
}

enum AsciiCase {
    Upper,
    Lower,
}

fn ascii_case_changed(mut text: String, case: AsciiCase) -> SqlResult<Value> {
    within_limit(text.len())?;
    match case {
        AsciiCase::Upper => text.make_ascii_uppercase(),
        AsciiCase::Lower => text.make_ascii_lowercase(),
    }
    Ok(Value::Text(text))
}

/// The functions `PRAGMA function_list` lists beside the mathematical and JSON ones: each name's
/// argument counts, `-1` for any, and whether it is scalar, an aggregate or a window function.
const LISTED: [(&str, &[i64], &str); 74] = [
    ("abs", &[1], "s"),
    ("avg", &[1], "w"),
    ("changes", &[0], "s"),
    ("char", &[-1], "s"),
    ("coalesce", &[-1], "s"),
    ("concat", &[-1], "s"),
    ("concat_ws", &[-1], "s"),
    ("count", &[0, 1], "w"),
    ("cume_dist", &[0], "w"),
    ("current_date", &[0], "s"),
    ("current_time", &[0], "s"),
    ("current_timestamp", &[0], "s"),
    ("date", &[-1], "s"),
    ("datetime", &[-1], "s"),
    ("dense_rank", &[0], "w"),
    ("first_value", &[1], "w"),
    ("format", &[-1], "s"),
    ("glob", &[2], "s"),
    ("group_concat", &[1, 2], "w"),
    ("if", &[-1], "s"),
    ("hex", &[1], "s"),
    ("ifnull", &[2], "s"),
    ("iif", &[-1], "s"),
    ("instr", &[2], "s"),
    ("julianday", &[-1], "s"),
    ("lag", &[1, 2, 3], "w"),
    ("last_insert_rowid", &[0], "s"),
    ("last_value", &[1], "w"),
    ("lead", &[1, 2, 3], "w"),
    ("length", &[1], "s"),
    ("like", &[2, 3], "s"),
    ("likelihood", &[2], "s"),
    ("likely", &[1], "s"),
    ("lower", &[1], "s"),
    ("ltrim", &[1, 2], "s"),
    ("max", &[1, -1], "w"),
    ("median", &[1], "w"),
    ("min", &[1, -1], "w"),
    ("nth_value", &[2], "w"),
    ("ntile", &[1], "w"),
    ("nullif", &[2], "s"),
    ("octet_length", &[1], "s"),
    ("percent_rank", &[0], "w"),
    ("percentile", &[2], "w"),
    ("percentile_cont", &[2], "w"),
    ("percentile_disc", &[2], "w"),
    ("printf", &[-1], "s"),
    ("matchinfo", &[1, 2], "s"),
    ("offsets", &[1], "s"),
    ("quote", &[1], "s"),
    ("random", &[0], "s"),
    ("rank", &[0], "w"),
    ("replace", &[3], "s"),
    ("round", &[1, 2], "s"),
    ("row_number", &[0], "w"),
    ("rtrim", &[1, 2], "s"),
    ("sign", &[1], "s"),
    ("soundex", &[1], "s"),
    ("sqlite_offset", &[1], "s"),
    ("sqlite_source_id", &[0], "s"),
    ("sqlite_version", &[0], "s"),
    ("strftime", &[-1], "s"),
    ("string_agg", &[2], "w"),
    ("substr", &[2, 3], "s"),
    ("substring", &[2, 3], "s"),
    ("subtype", &[1], "s"),
    ("sum", &[1], "w"),
    ("time", &[-1], "s"),
    ("total", &[1], "w"),
    ("trim", &[1, 2], "s"),
    ("total_changes", &[0], "s"),
    ("typeof", &[1], "s"),
    ("unistr", &[1], "s"),
    ("unistr_quote", &[1], "s"),
    ("unixepoch", &[-1], "s"),
    ("upper", &[1], "s"),
];

/// Every built-in function with an argument count it takes and its kind.
pub(crate) fn function_names() -> Vec<(&'static str, i64, &'static str)> {
    let mut names: Vec<(&'static str, i64, &'static str)> = LISTED
        .iter()
        .flat_map(|(name, counts, kind)| counts.iter().map(|count| (*name, *count, *kind)))
        .collect();
    let more = crate::sqlite_math::FUNCTIONS
        .iter()
        .chain(&crate::sqlite_json::FUNCTIONS)
        .map(|(name, _, counts)| (*name, *counts))
        .chain(crate::stored_modules::listed_functions());
    for (name, counts) in more {
        if counts.is_empty() {
            names.push((name, -1, "s"));
        }
        names.extend(counts.iter().map(|count| (name, *count as i64, "s")));
    }
    names.sort_unstable();
    names
}

pub(crate) fn real_text(value: f64) -> Option<String> {
    if value.is_nan() {
        return None;
    }
    if value.is_infinite() {
        return Some(if value > 0.0 { "Inf" } else { "-Inf" }.to_owned());
    }
    let (mantissa, exponent) = scientific_parts(value, SIGNIFICANT_DIGITS - 1);
    let digits = mantissa.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let negative = value.is_sign_negative() && value != 0.0;
    let sign = if negative { "-" } else { "" };
    if !(-4..15).contains(&exponent) {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() { "0" } else { rest };
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return Some(format!(
            "{sign}{first}.{rest}e{exponent_sign}{:02}",
            exponent.unsigned_abs()
        ));
    }
    let mut out = String::from(sign);
    if exponent < 0 {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(digits);
        return Some(out);
    }
    let whole = exponent as usize + 1;
    if digits.len() <= whole {
        out.push_str(digits);
        for _ in digits.len()..whole {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        out.push_str(&digits[..whole]);
        out.push('.');
        out.push_str(&digits[whole..]);
    }
    Some(out)
}

fn scientific_parts(value: f64, decimals: usize) -> (String, i32) {
    let text = format!("{:.*e}", decimals, value.abs());
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    (digits, exponent.parse().unwrap_or(0))
}

fn text_of(value: &Value) -> Option<String> {
    Dialect::Sqlite.value_text(value)
}

pub(crate) fn numeric_prefix(text: &str) -> f64 {
    let trimmed = text.trim_start();
    let mut end = 0;
    let bytes = trimmed.as_bytes();
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end = 1;
    }
    let mut seen_digit = false;
    let mut seen_point = false;
    let mut seen_exponent = false;
    let mut valid_end = 0;
    while end < bytes.len() {
        match bytes[end] {
            b'0'..=b'9' => {
                seen_digit = true;
                valid_end = end + 1;
            }
            b'.' if !seen_point && !seen_exponent => seen_point = true,
            b'e' | b'E' if seen_digit && !seen_exponent => {
                seen_exponent = true;
                if matches!(bytes.get(end + 1), Some(b'+' | b'-')) {
                    end += 1;
                }
            }
            _ => break,
        }
        end += 1;
    }
    trimmed[..valid_end].parse().unwrap_or(0.0)
}

fn number_of(value: &Value) -> Option<f64> {
    match value {
        Value::Null => None,
        Value::Boolean(flag) => Some(f64::from(u8::from(*flag))),
        Value::Text(text) => Some(numeric_prefix(text)),
        other => other.as_float(),
    }
}

fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::Boolean(flag) => Some(i64::from(*flag)),
        other => other
            .as_integer()
            .or_else(|| number_of(other).map(|number| number as i64)),
    }
}

fn wrong_type(name: &str) -> SqlError {
    SqlError::new(
        SqlState::DATATYPE_MISMATCH,
        format!("{name}() was given a value it cannot take"),
    )
}

fn class(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Text(_) => 2,
        _ => 1,
    }
}

fn sqlite_compare(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Boolean(flag), other) => sqlite_compare(&Value::BigInt(i64::from(*flag)), other),
        (other, Value::Boolean(flag)) => sqlite_compare(other, &Value::BigInt(i64::from(*flag))),
        _ if class(left) != class(right) => class(left).cmp(&class(right)),
        _ => compare_values(left, right),
    }
}

fn chars_between(text: &str, start: i64, length: Option<i64>) -> String {
    let count = text.chars().count() as i64;
    let mut first = start;
    let mut take = length.unwrap_or(i64::MAX / 4);
    if first < 0 {
        first += count;
        if first < 0 {
            take = take.saturating_add(first);
            first = 0;
        }
    } else if first > 0 {
        first -= 1;
    } else if take > 0 {
        take -= 1;
    }
    if take < 0 {
        first = first.saturating_add(take);
        take = take.saturating_neg();
        if first < 0 {
            take = take.saturating_add(first);
            first = 0;
        }
    }
    if take <= 0 || first >= count {
        return String::new();
    }
    text.chars()
        .skip(first as usize)
        .take(take.min(count) as usize)
        .collect()
}

fn trimmed(text: &str, characters: &str, left: bool, right: bool) -> String {
    let set: Vec<char> = characters.chars().collect();
    let mut out = text;
    if left {
        out = out.trim_start_matches(|c| set.contains(&c));
    }
    if right {
        out = out.trim_end_matches(|c| set.contains(&c));
    }
    out.to_owned()
}

fn rounded(value: f64, digits: i64) -> f64 {
    let digits = digits.clamp(0, 30);
    if digits > 15 || !value.is_finite() {
        return value;
    }
    let scale = 10f64.powi(digits as i32);
    let scaled = value * scale;
    if !scaled.is_finite() || scaled.abs() >= 9.0e15 {
        return value;
    }
    scaled.round() / scale
}

fn random_integer() -> i64 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(0x5eed);
    hasher.finish() as i64
}

fn quoted(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Bytea(bytes) => format!(
            "X'{}'",
            crate::bytea::format_hex(bytes)[2..].to_ascii_uppercase()
        ),
        other => text_of(other).unwrap_or_else(|| "NULL".to_owned()),
    }
}

pub(crate) fn truth(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Boolean(flag) => Value::Boolean(*flag),
        other => Value::Boolean(number_of(other).is_some_and(|number| number != 0.0)),
    }
}

const COMPILE_OPTIONS: [&str; 8] = [
    "ENABLE_FTS3",
    "ENABLE_FTS4",
    "ENABLE_FTS5",
    "ENABLE_RTREE",
    "ENABLE_JSON1",
    "ENABLE_MATH_FUNCTIONS",
    "SOUNDEX",
    "THREADSAFE=1",
];

pub(crate) fn call(name: &str, values: &[Value]) -> SqlResult<Value> {
    if let Some(function) = crate::sqlite_datetime::DateFunction::of_internal_name(name) {
        return Ok(crate::sqlite_datetime::call(function, values));
    }
    if let Some(value) = crate::sqlite_math::call(name, values) {
        return Ok(value);
    }
    if let Some(result) =
        crate::sqlite_json::call(name, values).or_else(|| crate::stored_modules::call(name, values))
    {
        return result;
    }
    let text = |index: usize| values.get(index).and_then(text_of);
    let any_null = values.iter().any(Value::is_null);
    let null = Value::Null;
    let first = values.first().unwrap_or(&null);
    let second = values.get(1).unwrap_or(&null);
    Ok(match name {
        "sqlite_compileoption_used" => match text(0) {
            Some(option) => {
                let wanted = option.trim().to_ascii_uppercase();
                let wanted = wanted.strip_prefix("SQLITE_").unwrap_or(&wanted);
                Value::Integer(i32::from(COMPILE_OPTIONS.iter().any(|known| {
                    *known == wanted || known.split('=').next() == Some(wanted)
                })))
            }
            None => Value::Null,
        },
        "sqlite_compileoption_get" => first
            .as_integer()
            .and_then(|at| usize::try_from(at).ok())
            .and_then(|at| COMPILE_OPTIONS.get(at))
            .map_or(Value::Null, |option| Value::Text((*option).to_owned())),
        "sqlite_truth" => truth(first),
        "sqlite_typeof" => Value::Text(
            match first {
                Value::Null => "null",
                Value::Text(_) | Value::Json(_) | Value::Jsonb(_) => "text",
                Value::Bytea(_) => "blob",
                Value::Real(_) | Value::Double(_) | Value::Numeric(_) => "real",
                _ => "integer",
            }
            .to_owned(),
        ),
        "sqlite_random" => Value::BigInt(random_integer()),
        "sqlite_cast_integer"
        | "sqlite_cast_real"
        | "sqlite_cast_numeric"
        | "sqlite_cast_text"
        | "sqlite_cast_blob" => crate::type_affinity::cast_to(name, first),
        "sqlite_offset" => Value::Null,
        "sqlite_subtype" => Value::BigInt(match first {
            Value::Json(_) | Value::Jsonb(_) => i64::from(b'J'),
            _ => 0,
        }),
        "sqlite_concat" => {
            let joined: String = values.iter().filter_map(text_of).collect();
            within_limit(joined.len())?;
            Value::Text(joined)
        }
        "sqlite_concat_ws" => match text(0) {
            None => Value::Null,
            Some(separator) => {
                let parts: Vec<String> = values.iter().skip(1).filter_map(text_of).collect();
                let joined = parts.join(&separator);
                within_limit(joined.len())?;
                Value::Text(joined)
            }
        },
        "sqlite_soundex" => Value::Text(soundex(&text(0).unwrap_or_default())),
        "sqlite_unistr_quote" => Value::Text(unistr_quoted(first)),
        "sqlite_coalesce" => values
            .iter()
            .find(|value| !value.is_null())
            .cloned()
            .unwrap_or(Value::Null),
        _ if any_null && name == "sqlite_hex" => Value::Text(String::new()),
        "sqlite_quote" => {
            let length = text_of(first).map_or(4, |text| text.len());
            within_limit(length.saturating_mul(2).saturating_add(2))?;
            Value::Text(quoted(first))
        }
        "sqlite_min" | "sqlite_max" => {
            if any_null {
                return Ok(Value::Null);
            }
            let mut best = first;
            for value in values.iter().skip(1) {
                let ordering = sqlite_compare(value, best);
                if (name == "sqlite_min" && ordering == Ordering::Less)
                    || (name == "sqlite_max" && ordering == Ordering::Greater)
                {
                    best = value;
                }
            }
            best.clone()
        }
        "sqlite_printf" => match text(0) {
            None => Value::Null,
            Some(format) => Value::Text(printf(&format, values.get(1..).unwrap_or(&[]))?),
        },
        _ if any_null => Value::Null,
        "sqlite_octet_length" => Value::BigInt(match first {
            Value::Bytea(bytes) => bytes.len() as i64,
            _ => text(0).unwrap_or_default().len() as i64,
        }),
        "sqlite_unistr" => Value::Text(unescaped(&text(0).unwrap_or_default())?),
        "sqlite_substr" if matches!(first, Value::Bytea(_)) => {
            let Value::Bytea(bytes) = first else {
                return Ok(Value::Null);
            };
            let as_characters: String = bytes.iter().map(|byte| char::from(*byte)).collect();
            let start = integer_of(second).unwrap_or(0);
            let length = values.get(2).and_then(integer_of);
            let part = chars_between(&as_characters, start, length);
            Value::Bytea(part.chars().map(|character| character as u8).collect())
        }
        "sqlite_instr" if matches!((first, second), (Value::Bytea(_), Value::Bytea(_))) => {
            let (Value::Bytea(all), Value::Bytea(wanted)) = (first, second) else {
                return Ok(Value::Null);
            };
            let found = match wanted.len() {
                0 => Some(0),
                length => all
                    .windows(length)
                    .position(|part| part == wanted.as_slice()),
            };
            Value::BigInt(found.map_or(0, |at| at as i64 + 1))
        }
        "sqlite_length" => match first {
            Value::Bytea(bytes) => Value::BigInt(i64::try_from(bytes.len()).unwrap_or(i64::MAX)),
            _ => Value::BigInt(text(0).unwrap_or_default().chars().count() as i64),
        },
        "sqlite_substr" => {
            let start = integer_of(second).unwrap_or(0);
            let length = values.get(2).and_then(integer_of);
            Value::Text(chars_between(&text(0).unwrap_or_default(), start, length))
        }
        "sqlite_upper" => ascii_case_changed(text(0).unwrap_or_default(), AsciiCase::Upper)?,
        "sqlite_lower" => ascii_case_changed(text(0).unwrap_or_default(), AsciiCase::Lower)?,
        "sqlite_trim" | "sqlite_ltrim" | "sqlite_rtrim" => {
            let characters = text(1).unwrap_or_else(|| " ".to_owned());
            Value::Text(trimmed(
                &text(0).unwrap_or_default(),
                &characters,
                name != "sqlite_rtrim",
                name != "sqlite_ltrim",
            ))
        }
        "sqlite_replace" => {
            let subject = text(0).unwrap_or_default();
            let pattern = text(1).unwrap_or_default();
            if pattern.is_empty() {
                Value::Text(subject)
            } else {
                let replacement = text(2).unwrap_or_default();
                if replacement.len() > pattern.len() {
                    let found = subject.matches(pattern.as_str()).count();
                    let growth = found.saturating_mul(replacement.len() - pattern.len());
                    within_limit(subject.len().saturating_add(growth))?;
                }
                Value::Text(subject.replace(&pattern, &replacement))
            }
        }
        "sqlite_glob" => Value::Boolean(glob_matches(
            &text(0).unwrap_or_default(),
            &text(1).unwrap_or_default(),
        )),
        "sqlite_instr" => {
            let haystack = text(0).unwrap_or_default();
            let needle = text(1).unwrap_or_default();
            Value::BigInt(match haystack.find(&needle) {
                Some(at) => haystack[..at].chars().count() as i64 + 1,
                None => 0,
            })
        }
        "sqlite_round" => {
            let number = number_of(first).ok_or_else(|| wrong_type("round"))?;
            let digits = values.get(1).and_then(integer_of).unwrap_or(0);
            Value::Double(rounded(number, digits))
        }
        "sqlite_strftime" => crate::sqlite_datetime::strftime(values),
        "sqlite_timediff" => crate::sqlite_datetime::timediff(values),
        "sqlite_unicode" => match text(0) {
            Some(text) if !any_null => text.chars().next().map_or(Value::Null, |first| {
                Value::BigInt(i64::from(u32::from(first)))
            }),
            _ => Value::Null,
        },
        "sqlite_char" => Value::Text(
            values
                .iter()
                .filter_map(integer_of)
                .filter_map(|code| u32::try_from(code).ok().and_then(char::from_u32))
                .collect(),
        ),
        "sqlite_sqrt" => match crate::square_root::square_root(first, Dialect::Sqlite) {
            Some(result) => result?,
            None => Value::Null,
        },
        "sqlite_sign" => match first {
            Value::Null => Value::Null,
            Value::Text(text) if text.trim().parse::<f64>().is_err() => Value::Null,
            other => match number_of(other) {
                Some(number) if number > 0.0 => Value::BigInt(1),
                Some(number) if number < 0.0 => Value::BigInt(-1),
                Some(_) => Value::BigInt(0),
                None => Value::Null,
            },
        },
        "sqlite_hex" => {
            let bytes = match first {
                Value::Bytea(bytes) => bytes.clone(),
                _ => text(0).unwrap_or_default().as_bytes().to_vec(),
            };
            within_limit(bytes.len().saturating_mul(2))?;
            Value::Text(bytes.iter().map(|byte| format!("{byte:02X}")).collect())
        }
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {name}() does not exist"),
            ));
        }
    })
}

/// SQLite's `soundex`: a letter and three digits, `?000` for text without a letter.
fn soundex(text: &str) -> String {
    let code = |letter: char| match letter.to_ascii_uppercase() {
        'B' | 'F' | 'P' | 'V' => 1,
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => 2,
        'D' | 'T' => 3,
        'L' => 4,
        'M' | 'N' => 5,
        'R' => 6,
        _ => 0u8,
    };
    let mut letters = text
        .chars()
        .skip_while(|letter| !letter.is_ascii_alphabetic());
    let Some(first) = letters.next() else {
        return "?000".to_owned();
    };
    let mut out = String::from(first.to_ascii_uppercase());
    let mut before = code(first);
    for digit in letters.map(code) {
        if digit > 0 && digit != before && out.len() < 4 {
            out.push(char::from(b'0' + digit));
        }
        before = digit;
    }
    while out.len() < 4 {
        out.push('0');
    }
    out
}

/// Text with the escapes `\XXXX`, `\+XXXXXX`, `\uXXXX`, `\UXXXXXXXX` and `\\` turned into the
/// characters they name.
fn unescaped(text: &str) -> SqlResult<String> {
    let invalid = || {
        SqlError::new(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape")
            .with_sqlite_code(1)
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('\\') {
            out.push('\\');
            rest = after;
            continue;
        }
        let (digits, skipped) = match rest.bytes().next() {
            Some(b'u') => (4, 1),
            Some(b'U') => (8, 1),
            Some(b'+') => (6, 1),
            _ => (4, 0),
        };
        let written = rest.get(skipped..skipped + digits).ok_or_else(invalid)?;
        if !written.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let code = u32::from_str_radix(written, 16).map_err(|_| invalid())?;
        out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
        rest = &rest[skipped + digits..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The value as a literal that holds no control character: a call of `unistr` where it has one.
fn unistr_quoted(value: &Value) -> String {
    let Value::Text(text) = value else {
        return quoted(value);
    };
    if !text.chars().any(|character| character < ' ') {
        return quoted(value);
    }
    let escaped: String = text
        .chars()
        .map(|character| match character {
            '\\' => "\\\\".to_owned(),
            '\'' => "''".to_owned(),
            character if character < ' ' => format!("\\u{:04x}", u32::from(character)),
            character => character.to_string(),
        })
        .collect();
    format!("unistr('{escaped}')")
}

enum GlobToken {
    Any,
    One,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl GlobToken {
    fn matches(&self, character: char) -> bool {
        match self {
            Self::Any | Self::One => true,
            Self::Literal(expected) => *expected == character,
            Self::Class { negated, ranges } => {
                ranges
                    .iter()
                    .any(|&(low, high)| low <= character && character <= high)
                    != *negated
            }
        }
    }
}

fn glob_class(characters: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<GlobToken> {
    let negated = characters.next_if_eq(&'^').is_some();
    let mut ranges = Vec::new();
    if let Some(bracket) = characters.next_if_eq(&']') {
        ranges.push((bracket, bracket));
    }
    loop {
        let low = characters.next()?;
        if low == ']' {
            return Some(GlobToken::Class { negated, ranges });
        }
        let high = if characters.peek() == Some(&'-') {
            let mut ahead = characters.clone();
            ahead.next();
            match ahead.next() {
                Some(high) if high != ']' => {
                    characters.next();
                    characters.next();
                    high
                }
                _ => low,
            }
        } else {
            low
        };
        ranges.push((low, high));
    }
}

fn glob_tokens(pattern: &str) -> Option<Vec<GlobToken>> {
    let mut tokens = Vec::new();
    let mut characters = pattern.chars().peekable();
    while let Some(character) = characters.next() {
        tokens.push(match character {
            '*' => GlobToken::Any,
            '?' => GlobToken::One,
            '[' => glob_class(&mut characters)?,
            other => GlobToken::Literal(other),
        });
    }
    Some(tokens)
}

pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let Some(tokens) = glob_tokens(pattern) else {
        return false;
    };
    let text: Vec<char> = text.chars().collect();
    let mut text_at = 0;
    let mut token_at = 0;
    let mut backtrack: Option<(usize, usize)> = None;
    while text_at < text.len() {
        match tokens.get(token_at) {
            Some(GlobToken::Any) => {
                backtrack = Some((token_at, text_at));
                token_at += 1;
                continue;
            }
            Some(token) if token.matches(text[text_at]) => {
                text_at += 1;
                token_at += 1;
                continue;
            }
            _ => {}
        }
        match backtrack {
            Some((star, matched)) => {
                token_at = star + 1;
                text_at = matched + 1;
                backtrack = Some((star, matched + 1));
            }
            None => return false,
        }
    }
    tokens[token_at..]
        .iter()
        .all(|token| matches!(token, GlobToken::Any))
}

struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

fn take_number(characters: &[char], at: &mut usize) -> Option<usize> {
    let start = *at;
    while characters.get(*at).is_some_and(char::is_ascii_digit) {
        *at += 1;
    }
    if *at == start {
        return None;
    }
    characters[start..*at]
        .iter()
        .collect::<String>()
        .parse::<usize>()
        .ok()
        .map(|number| number.min(1000))
}

fn padded(body: String, spec: &Spec, numeric: bool) -> String {
    let length = body.chars().count();
    if length >= spec.width {
        return body;
    }
    let fill = spec.width - length;
    if spec.left {
        return format!("{body}{}", " ".repeat(fill));
    }
    if spec.zero && numeric {
        let (sign, digits) = match body.chars().next() {
            Some(first @ ('-' | '+' | ' ')) => (first.to_string(), body[1..].to_owned()),
            _ => (String::new(), body),
        };
        return format!("{sign}{}{digits}", "0".repeat(fill));
    }
    format!("{}{body}", " ".repeat(fill))
}

fn signed(body: String, negative: bool, spec: &Spec) -> String {
    if negative {
        format!("-{body}")
    } else if spec.plus {
        format!("+{body}")
    } else if spec.space {
        format!(" {body}")
    } else {
        body
    }
}

fn exponent_form(value: f64, precision: usize, upper: bool) -> String {
    let (digits, exponent) = scientific_parts(value, precision);
    let (first, rest) = digits.split_at(1.min(digits.len()));
    let mut out = first.to_owned();
    if precision > 0 {
        out.push('.');
        out.push_str(rest);
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    out.push(if upper { 'E' } else { 'e' });
    out.push(sign);
    out.push_str(&format!("{:02}", exponent.unsigned_abs()));
    out
}

fn general_form(value: f64, precision: usize, upper: bool) -> String {
    let precision = precision.max(1);
    if value == 0.0 {
        return "0".to_owned();
    }
    let (_, exponent) = scientific_parts(value, precision - 1);
    if exponent < -4 || exponent >= precision as i32 {
        let text = exponent_form(value, precision - 1, upper);
        let (mantissa, tail) = text.split_at(text.find(['e', 'E']).unwrap_or(text.len()));
        let mantissa = if mantissa.contains('.') {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };
        format!("{mantissa}{tail}")
    } else {
        let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
        let text = format!("{:.*}", decimals, value.abs());
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text
        }
    }
}

fn printf(format: &str, arguments: &[Value]) -> SqlResult<String> {
    let characters: Vec<char> = format.chars().collect();
    let mut next = arguments.iter();
    let mut out = String::new();
    let mut at = 0;
    while at < characters.len() {
        let character = characters[at];
        at += 1;
        if character != '%' {
            out.push(character);
            continue;
        }
        let mut spec = Spec {
            left: false,
            plus: false,
            space: false,
            zero: false,
            width: 0,
            precision: None,
        };
        while let Some(&flag) = characters.get(at) {
            match flag {
                '-' => spec.left = true,
                '+' => spec.plus = true,
                ' ' => spec.space = true,
                '0' => spec.zero = true,
                '#' | ',' | '!' => {}
                _ => break,
            }
            at += 1;
        }
        if characters.get(at) == Some(&'*') {
            at += 1;
            let width = next.next().and_then(integer_of).unwrap_or(0);
            spec.left |= width < 0;
            spec.width = width.unsigned_abs().min(1000) as usize;
        } else {
            spec.width = take_number(&characters, &mut at).unwrap_or(0);
        }
        if characters.get(at) == Some(&'.') {
            at += 1;
            if characters.get(at) == Some(&'*') {
                at += 1;
                spec.precision =
                    Some(next.next().and_then(integer_of).unwrap_or(0).clamp(0, 1000) as usize);
            } else {
                spec.precision = Some(take_number(&characters, &mut at).unwrap_or(0));
            }
        }
        while characters.get(at).is_some_and(|&c| c == 'l' || c == 'h') {
            at += 1;
        }
        let Some(&kind) = characters.get(at) else {
            break;
        };
        at += 1;
        let null = Value::Null;
        let argument = if kind == '%' {
            &null
        } else {
            next.next().unwrap_or(&null)
        };
        let piece = match kind {
            '%' => "%".to_owned(),
            'd' | 'i' | 'u' => {
                let number = integer_of(argument).unwrap_or(0);
                let body = number.unsigned_abs().to_string();
                padded(signed(body, number < 0, &spec), &spec, true)
            }
            'x' | 'X' | 'o' => {
                let number = integer_of(argument).unwrap_or(0) as u64;
                let body = match kind {
                    'x' => format!("{number:x}"),
                    'X' => format!("{number:X}"),
                    _ => format!("{number:o}"),
                };
                padded(body, &spec, true)
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let number = number_of(argument).unwrap_or(0.0);
                let precision = spec.precision.unwrap_or(6).min(350);
                let body = match kind {
                    'f' | 'F' => format!("{:.*}", precision, number.abs()),
                    'e' | 'E' => exponent_form(number, precision, kind == 'E'),
                    _ => general_form(number, precision, kind == 'G'),
                };
                padded(signed(body, number < 0.0, &spec), &spec, true)
            }
            'c' => {
                let first: String = text_of(argument)
                    .unwrap_or_default()
                    .chars()
                    .take(1)
                    .collect();
                padded(first, &spec, false)
            }
            's' | 'z' | 'q' | 'Q' | 'w' => {
                let mut body = match (kind, argument) {
                    ('Q', Value::Null) => "NULL".to_owned(),
                    (_, value) => text_of(value).unwrap_or_default(),
                };
                if let Some(precision) = spec.precision
                    && kind != 'Q'
                {
                    body = body.chars().take(precision).collect();
                }
                body = match (kind, argument) {
                    ('q', _) => body.replace('\'', "''"),
                    ('w', _) => body.replace('"', "\"\""),
                    ('Q', Value::Null) => body,
                    ('Q', _) => format!("'{}'", body.replace('\'', "''")),
                    _ => body,
                };
                padded(body, &spec, false)
            }
            other => {
                out.push('%');
                out.push(other);
                continue;
            }
        };
        within_limit(out.len().saturating_add(piece.len()))?;
        out.push_str(&piece);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{call, chars_between, glob_matches, printf, real_text};
    use crate::types::Value;

    #[test]
    fn upper_and_lower_change_ascii_only_and_check_the_value_limit() {
        let mixed = Value::Text("a\u{390}b\u{130}".to_owned());
        assert_eq!(
            call("sqlite_upper", std::slice::from_ref(&mixed)),
            Ok(Value::Text("A\u{390}B\u{130}".to_owned()))
        );
        assert_eq!(
            call("sqlite_lower", &[Value::Text("AB\u{130}".to_owned())]),
            Ok(Value::Text("ab\u{130}".to_owned()))
        );
        let _limit = crate::memory::enter_value_limit(1000);
        let fits = Value::Text("a".repeat(1000));
        assert_eq!(
            call("sqlite_upper", &[fits]),
            Ok(Value::Text("A".repeat(1000)))
        );
        let over = Value::Text("a".repeat(1001));
        for name in ["sqlite_upper", "sqlite_lower"] {
            let error = call(name, std::slice::from_ref(&over)).expect_err(name);
            assert_eq!(error.state().code(), "54000", "{name}");
        }
    }

    #[test]
    fn reals_print_with_fifteen_digits_and_a_point() {
        let cases = [
            (1.0, "1.0"),
            (0.5, "0.5"),
            (-2.25, "-2.25"),
            (1e20, "1.0e+20"),
            (1.0 / 3.0, "0.333333333333333"),
            (0.1 + 0.2, "0.3"),
            (123456789012345.0, "123456789012345.0"),
            (1e15, "1.0e+15"),
            (0.0001, "0.0001"),
            (0.00001, "1.0e-05"),
            (0.0, "0.0"),
            (f64::INFINITY, "Inf"),
        ];
        for (value, text) in cases {
            assert_eq!(real_text(value).as_deref(), Some(text), "{value}");
        }
        assert_eq!(real_text(f64::NAN), None);
    }

    #[test]
    fn glob_matches_stars_marks_and_character_classes_case_sensitively() {
        let cases = [
            ("a*", "abc", true),
            ("A*", "abc", false),
            ("a?c", "abc", true),
            ("[abc]x", "bx", true),
            ("[abc]x", "dx", false),
            ("[a-c]*", "cat", true),
            ("[a-c]*", "dog", false),
            ("[^a-c]*", "dog", true),
            ("[^a-c]*", "cat", false),
            ("[]]", "]", true),
            ("[a-]", "-", true),
            ("[*]", "*", true),
            ("[*]", "x", false),
            ("*[0-9][0-9]", "room 42", true),
            ("*[0-9][0-9]", "room 4", false),
            ("[abc", "a", false),
            ("", "", true),
            ("*", "", true),
        ];
        for (pattern, text, expected) in cases {
            assert_eq!(
                glob_matches(pattern, text),
                expected,
                "{text} GLOB {pattern}"
            );
        }
    }

    #[test]
    fn the_functions_newer_releases_added_answer_as_sqlite_documents() {
        let text = |text: &str| Value::Text(text.to_owned());
        let answer = |name: &str, values: &[Value]| call(name, values).unwrap();
        let parts = [text("a"), Value::Null, Value::BigInt(5)];
        assert_eq!(answer("sqlite_concat", &parts), text("a5"));
        let parts = [text("-"), text("a"), Value::Null, text("b")];
        assert_eq!(answer("sqlite_concat_ws", &parts), text("a-b"));
        assert_eq!(
            answer("sqlite_octet_length", &[text("é")]),
            Value::BigInt(2)
        );
        assert_eq!(
            answer("sqlite_unistr", &[text("\\0041\\u00e9\\+01F600\\\\")]),
            text("Aé😀\\")
        );
        assert!(call("sqlite_unistr", &[text("\\00")]).is_err());
        assert_eq!(
            answer("sqlite_unistr_quote", &[text("b'\n")]),
            text("unistr('b''\\u000a')")
        );
        assert_eq!(
            answer("sqlite_unistr_quote", &[text("a'b")]),
            text("'a''b'")
        );
        assert_eq!(answer("sqlite_soundex", &[text("Robert")]), text("R163"));
        assert_eq!(answer("sqlite_soundex", &[text("12")]), text("?000"));
        let blob = Value::Bytea(vec![1, 2, 3, 4]);
        let wanted = [blob.clone(), Value::BigInt(2), Value::BigInt(2)];
        assert_eq!(answer("sqlite_substr", &wanted), Value::Bytea(vec![2, 3]));
        assert_eq!(
            answer("sqlite_instr", &[blob, Value::Bytea(vec![3])]),
            Value::BigInt(3)
        );
    }

    #[test]
    fn substr_counts_from_one_from_the_end_and_backwards() {
        assert_eq!(chars_between("hello", 2, Some(3)), "ell");
        assert_eq!(chars_between("hello", -3, None), "llo");
        assert_eq!(chars_between("hello", 0, Some(2)), "h");
        assert_eq!(chars_between("hello", 4, Some(-2)), "el");
        assert_eq!(chars_between("hello", 9, Some(2)), "");
        assert_eq!(chars_between("héllo", 2, Some(1)), "é");
    }

    #[test]
    fn printf_formats_numbers_strings_and_quotes() {
        let args = [
            Value::BigInt(42),
            Value::Double(1.23456),
            Value::Text("it's".into()),
            Value::Null,
        ];
        assert_eq!(
            printf("%d|%5.2f|%q|%Q|%-4s|%%", &args).as_deref(),
            Ok("42| 1.23|it''s|NULL|    |%")
        );
        assert_eq!(
            printf(
                "%05d %x %e %g",
                &[
                    Value::BigInt(-42),
                    Value::BigInt(255),
                    Value::Double(1234.5),
                    Value::Double(0.0001)
                ]
            )
            .as_deref(),
            Ok("-0042 ff 1.234500e+03 0.0001")
        );
        assert_eq!(call("sqlite_printf", &[Value::Null]), Ok(Value::Null));
    }

    #[test]
    fn results_past_the_length_limit_are_refused_before_they_are_built() {
        let subject = Value::Text(" ".repeat(1000));
        let replacement = Value::Text("x".repeat(2_000_000));
        let error = call(
            "sqlite_replace",
            &[subject.clone(), Value::Text(" ".into()), replacement],
        )
        .expect_err("2 GB");
        assert_eq!(error.message(), "string or blob too big");
        assert_eq!(error.vendor_code(), Some(18));
        assert_eq!(
            call(
                "sqlite_replace",
                &[subject, Value::Text(" ".into()), Value::Text("ab".into())]
            )
            .map(|value| value.to_text().map(|text| text.len())),
            Ok(Some(2000))
        );
    }
}
