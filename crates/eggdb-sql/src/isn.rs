//! PostgreSQL's isn extension (#360): EAN13, ISBN, ISMN, ISSN and UPC numbers, each checked
//! by its check digit and kept as the EAN13 number it is part of, shown in its own form.
//! ISBNs of the English-language groups 0 and 1 and every ISMN are hyphenated by the public
//! range tables of the ISBN and ISMN agencies; other ISBN groups are shown without inner
//! hyphens. `isn_weak(true)` accepts a wrong check digit and marks the number with `!`.

use crate::contrib_types::{ContribKind, ContribValue};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::cell::Cell;
use std::cmp::Ordering;

thread_local! {
    static WEAK: Cell<bool> = const { Cell::new(false) };
}

/// Whether the session of this thread accepts numbers with a wrong check digit.
pub(crate) fn is_weak() -> bool {
    WEAK.with(Cell::get)
}

pub(crate) fn forget_weakness() {
    WEAK.with(|weak| weak.set(false));
}

const ISBN_GROUP_0: [(u32, usize); 6] = [
    (1_999_999, 2),
    (6_999_999, 3),
    (8_499_999, 4),
    (8_999_999, 5),
    (9_499_999, 6),
    (9_999_999, 7),
];

const ISBN_GROUP_1: [(u32, usize); 6] = [
    (999_999, 2),
    (3_999_999, 3),
    (5_499_999, 4),
    (8_697_999, 5),
    (9_989_999, 6),
    (9_999_999, 7),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Number {
    ean: [u8; 13],
    valid: bool,
}

fn family(kind: ContribKind) -> &'static str {
    match kind {
        ContribKind::Isbn | ContribKind::Isbn13 => "ISBN",
        ContribKind::Ismn | ContribKind::Ismn13 => "ISMN",
        ContribKind::Issn | ContribKind::Issn13 => "ISSN",
        ContribKind::Upc => "UPC",
        _ => "EAN13",
    }
}

fn ean_check(digits: &[u8]) -> u8 {
    let sum: u32 = digits
        .iter()
        .take(12)
        .enumerate()
        .map(|(at, digit)| u32::from(*digit) * if at % 2 == 0 { 1 } else { 3 })
        .sum();
    ((10 - sum % 10) % 10) as u8
}

fn mod_11_check(digits: &[u8], first_weight: u32) -> u8 {
    let sum: u32 = digits
        .iter()
        .enumerate()
        .map(|(at, digit)| u32::from(*digit) * (first_weight - at as u32))
        .sum();
    ((11 - sum % 11) % 11) as u8
}

fn check_character(check: u8) -> char {
    if check == 10 {
        'X'
    } else {
        char::from(b'0' + check)
    }
}

fn digit_values(text: &str) -> Option<Vec<u8>> {
    text.bytes()
        .map(|byte| byte.is_ascii_digit().then(|| byte - b'0'))
        .collect()
}

fn check_value(character: u8) -> Option<u8> {
    match character {
        b'X' => Some(10),
        digit if digit.is_ascii_digit() => Some(digit - b'0'),
        _ => None,
    }
}

fn ean_of(prefix: &[u8], body: &[u8]) -> [u8; 13] {
    let mut ean = [0u8; 13];
    ean[..prefix.len()].copy_from_slice(prefix);
    ean[prefix.len()..prefix.len() + body.len()].copy_from_slice(body);
    ean[12] = ean_check(&ean);
    ean
}

fn decode(text: &str) -> Option<(Number, Option<char>)> {
    let cleaned: String = text
        .chars()
        .filter(|character| !matches!(character, '-' | ' ' | '!'))
        .map(|character| character.to_ascii_uppercase())
        .collect();
    let bytes = cleaned.as_bytes();
    match bytes.len() {
        13 => {
            let digits = digit_values(&cleaned)?;
            let mut ean = [0u8; 13];
            ean.copy_from_slice(&digits);
            let expected = ean_check(&digits);
            Some((
                Number {
                    ean,
                    valid: expected == digits[12],
                },
                Some(check_character(expected)),
            ))
        }
        12 => {
            let digits = digit_values(&cleaned)?;
            let mut ean = [0u8; 13];
            ean[1..].copy_from_slice(&digits);
            let expected = ean_check(&ean);
            Some((
                Number {
                    ean,
                    valid: expected == digits[11],
                },
                Some(check_character(expected)),
            ))
        }
        10 if bytes[0] != b'M' => {
            let body = digit_values(&cleaned[..9])?;
            let given = check_value(bytes[9])?;
            let expected = mod_11_check(&body, 10);
            Some((
                Number {
                    ean: ean_of(&[9, 7, 8], &body),
                    valid: expected == given,
                },
                Some(check_character(expected)),
            ))
        }
        10 => {
            let body = digit_values(&cleaned[1..9])?;
            let given = check_value(bytes[9])?;
            let ean = ean_of(&[9, 7, 9, 0], &body);
            Some((
                Number {
                    ean,
                    valid: ean[12] == given,
                },
                Some(check_character(ean[12])),
            ))
        }
        8 => {
            let body = digit_values(&cleaned[..7])?;
            let given = check_value(bytes[7])?;
            let expected = mod_11_check(&body, 8);
            let mut padded = body.clone();
            padded.extend([0, 0]);
            Some((
                Number {
                    ean: ean_of(&[9, 7, 7], &padded),
                    valid: expected == given,
                },
                Some(check_character(expected)),
            ))
        }
        _ => None,
    }
}

fn accepts(kind: ContribKind, ean: &[u8; 13]) -> bool {
    let ismn = ean[..4] == [9, 7, 9, 0];
    match kind {
        ContribKind::Isbn | ContribKind::Isbn13 => {
            (ean[..3] == [9, 7, 8] || ean[..3] == [9, 7, 9]) && !ismn
        }
        ContribKind::Ismn | ContribKind::Ismn13 => ismn,
        ContribKind::Issn | ContribKind::Issn13 => ean[..3] == [9, 7, 7],
        ContribKind::Upc => ean[0] == 0,
        _ => true,
    }
}

fn digits_text(digits: &[u8]) -> String {
    digits
        .iter()
        .map(|digit| char::from(b'0' + digit))
        .collect()
}

fn hyphenated_isbn_body(body: &[u8]) -> Option<String> {
    let table = match body.first() {
        Some(0) => &ISBN_GROUP_0,
        Some(1) => &ISBN_GROUP_1,
        _ => return None,
    };
    let window: u32 = body[1..8]
        .iter()
        .fold(0, |total, digit| total * 10 + u32::from(*digit));
    let publisher = table.iter().find(|(highest, _)| window <= *highest)?.1;
    Some(format!(
        "{}-{}-{}",
        digits_text(&body[..1]),
        digits_text(&body[1..1 + publisher]),
        digits_text(&body[1 + publisher..9])
    ))
}

fn hyphenated_ismn_body(body: &[u8]) -> String {
    let publisher = match body.first() {
        Some(0) => 3,
        Some(1..=3) => 4,
        Some(4..=6) => 5,
        Some(7 | 8) => 6,
        _ => 7,
    };
    format!(
        "{}-{}",
        digits_text(&body[..publisher]),
        digits_text(&body[publisher..8])
    )
}

fn as_ean13(ean: &[u8; 13]) -> String {
    let check = ean[12];
    if ean[..4] == [9, 7, 9, 0] {
        return format!("979-0-{}-{check}", hyphenated_ismn_body(&ean[4..12]));
    }
    if ean[..3] == [9, 7, 7] {
        return format!(
            "977-{}-{}-{}-{check}",
            digits_text(&ean[3..7]),
            digits_text(&ean[7..10]),
            digits_text(&ean[10..12])
        );
    }
    if ean[..3] == [9, 7, 8] || ean[..3] == [9, 7, 9] {
        let body = hyphenated_isbn_body(&ean[3..12]).unwrap_or_else(|| digits_text(&ean[3..12]));
        return format!("{}-{body}-{check}", digits_text(&ean[..3]));
    }
    format!(
        "{}-{}-{check}",
        digits_text(&ean[..3]),
        digits_text(&ean[3..12])
    )
}

fn formatted(number: Number, kind: ContribKind) -> String {
    let ean = &number.ean;
    let shown = match kind {
        ContribKind::Isbn if ean[..3] == [9, 7, 8] => {
            let check = check_character(mod_11_check(&ean[3..12], 10));
            match hyphenated_isbn_body(&ean[3..12]) {
                Some(body) => format!("{body}-{check}"),
                None => format!("{}{check}", digits_text(&ean[3..12])),
            }
        }
        ContribKind::Ismn => format!("M-{}-{}", hyphenated_ismn_body(&ean[4..12]), ean[12]),
        ContribKind::Issn => format!(
            "{}-{}{}",
            digits_text(&ean[3..7]),
            digits_text(&ean[7..10]),
            check_character(mod_11_check(&ean[3..10], 8))
        ),
        ContribKind::Upc => digits_text(&ean[1..]),
        _ => as_ean13(ean),
    };
    if number.valid {
        shown
    } else {
        format!("{shown}!")
    }
}

fn invalid_input(kind: ContribKind, text: &str) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!(
            "invalid input syntax for {} number: \"{text}\"",
            family(kind)
        ),
    )
}

fn number_of(text: &str, kind: ContribKind) -> SqlResult<Number> {
    let (number, expected) = decode(text).ok_or_else(|| invalid_input(kind, text))?;
    if !accepts(kind, &number.ean) {
        return Err(SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(
                "cannot cast {} to {} for number: \"{text}\"",
                family(ContribKind::Ean13),
                family(kind)
            ),
        ));
    }
    let marked_weak = text.trim_end().ends_with('!');
    if !number.valid && !marked_weak && !WEAK.with(Cell::get) {
        return Err(SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(
                "invalid check digit for {} number: \"{text}\", should be {}",
                family(kind),
                expected.unwrap_or('0')
            ),
        ));
    }
    Ok(number)
}

/// The canonical text of a `kind` number written as `text`.
pub(crate) fn canonical(text: &str, kind: ContribKind) -> SqlResult<String> {
    number_of(text, kind).map(|number| formatted(number, kind))
}

/// The text of the `from` number `text` shown as a `to` number.
pub(crate) fn convert(text: &str, from: ContribKind, to: ContribKind) -> SqlResult<String> {
    let (number, _) = decode(text).ok_or_else(|| invalid_input(from, text))?;
    if !accepts(to, &number.ean) {
        return Err(SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(
                "cannot cast {} to {} for number: \"{text}\"",
                family(from),
                family(to)
            ),
        ));
    }
    Ok(formatted(number, to))
}

/// The 13 digits a number is kept as, which is what numbers compare by.
pub(crate) fn digits_key(value: &ContribValue) -> String {
    decode(&value.text).map_or_else(
        || value.text.clone(),
        |(number, _)| digits_text(&number.ean),
    )
}

pub(crate) fn compare(left: &ContribValue, right: &ContribValue) -> Ordering {
    digits_key(left).cmp(&digits_key(right))
}

pub(crate) fn result_type(name: &str, first: Option<SqlType>) -> Option<SqlType> {
    match name {
        "isn_weak" | "is_valid" => Some(SqlType::Boolean),
        "make_valid" => first,
        _ => None,
    }
}

/// `isn_weak()`, `isn_weak(bool)`, `make_valid(number)` and `is_valid(number)`.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let number = values
        .first()
        .and_then(crate::contrib_types::contrib_of)
        .filter(|contrib| contrib.kind.is_isn());
    match (name, values) {
        ("isn_weak", []) => Some(Ok(Value::Boolean(WEAK.with(Cell::get)))),
        ("isn_weak", [Value::Null]) => Some(Ok(Value::Null)),
        ("isn_weak", [Value::Boolean(weak)]) => {
            WEAK.with(|held| held.set(*weak));
            Some(Ok(Value::Boolean(*weak)))
        }
        ("is_valid", [_]) => number.map(|number| Ok(Value::Boolean(!number.text.ends_with('!')))),
        ("make_valid", [_]) => number.map(|number| {
            let (mut decoded, _) =
                decode(&number.text).ok_or_else(|| invalid_input(number.kind, &number.text))?;
            decoded.ean[12] = ean_check(&decoded.ean);
            decoded.valid = true;
            Ok(crate::contrib_types::value(
                number.kind,
                formatted(decoded, number.kind),
            ))
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::canonical;
    use crate::contrib_types::ContribKind;

    #[test]
    fn numbers_take_their_forms_and_check_digits() {
        assert_eq!(
            canonical("9780393040029", ContribKind::Isbn).unwrap(),
            "0-393-04002-X"
        );
        assert_eq!(
            canonical("0-393-04002-X", ContribKind::Isbn13).unwrap(),
            "978-0-393-04002-9"
        );
        assert_eq!(
            canonical("1436-4522", ContribKind::Issn).unwrap(),
            "1436-4522"
        );
        assert_eq!(
            canonical("14364522", ContribKind::Issn13).unwrap(),
            "977-1436-452-00-8"
        );
        assert!(canonical("0-393-04002-1", ContribKind::Isbn).is_err());
        assert!(canonical("1436-4522", ContribKind::Isbn).is_err());
        assert_eq!(
            canonical("036000291452", ContribKind::Upc).unwrap(),
            "036000291452"
        );
    }
}
