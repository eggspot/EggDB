//! PostgreSQL's seg extension (#360), written from its manual: intervals of floating-point
//! numbers that keep how precisely each end was written and whether it was marked as
//! approximate (`~`), less than (`<`) or greater than (`>`).

use crate::contrib_types::{ContribKind, of_kind, syntax_error, value};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::cmp::Ordering;

const MOST_DIGITS: usize = 6;

/// One end of a segment: its number, its mark, and how many significant digits it was written
/// with. An open end is infinite.
#[derive(Debug, Clone, Copy, PartialEq)]
struct End {
    number: f64,
    mark: Option<char>,
    digits: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Seg {
    lower: End,
    upper: End,
}

fn significant_digits(text: &str) -> usize {
    let mantissa = text.split(['e', 'E']).next().unwrap_or(text);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    digits.trim_start_matches('0').len().max(1)
}

fn end(text: &str) -> Option<End> {
    let text = text.trim();
    let mark = text.chars().next().filter(|first| matches!(first, '~' | '<' | '>'));
    let number = text.get(mark.map_or(0, char::len_utf8)..)?.trim();
    let is_number = number.contains(|character: char| character.is_ascii_digit())
        && number.chars().all(|character| character.is_ascii_digit() || matches!(character, '+' | '-' | '.' | 'e' | 'E'));
    let parsed = number.parse::<f32>().ok().filter(|parsed| is_number && parsed.is_finite())?;
    Some(End {
        number: f64::from(parsed),
        mark,
        digits: significant_digits(number).min(MOST_DIGITS),
    })
}

fn open_end(number: f64) -> End {
    End { number, mark: None, digits: 0 }
}

/// The segment written as `text`: `x`, `x .. y`, `x ..`, `.. y` or `x (+-) d`.
pub(crate) fn parse(text: &str) -> SqlResult<Seg> {
    let malformed = || syntax_error(ContribKind::Seg, text);
    if let Some((middle, spread)) = text.split_once("(+-)") {
        let (middle, spread) = (end(middle).ok_or_else(malformed)?, end(spread).ok_or_else(malformed)?);
        if spread.mark.is_some() || middle.mark.is_some() || spread.number < 0.0 {
            return Err(malformed());
        }
        let least = middle.digits.max(spread.digits);
        let at = |number: f64| {
            let number = number as f32;
            End {
                number: f64::from(number),
                mark: None,
                digits: significant_digits(&shortest(f64::from(number))).min(MOST_DIGITS).max(least),
            }
        };
        return Ok(Seg { lower: at(middle.number - spread.number), upper: at(middle.number + spread.number) });
    }
    let Some(at) = text.find("..") else {
        let single = end(text).ok_or_else(malformed)?;
        return Ok(Seg { lower: single, upper: single });
    };
    let (low, high) = (&text[..at], text[at + 2..].trim_start_matches('.'));
    let (lower, upper) = match (low.trim(), high.trim()) {
        ("", "") => return Err(malformed()),
        ("", high) => (open_end(f64::NEG_INFINITY), end(high).ok_or_else(malformed)?),
        (low, "") => (end(low).ok_or_else(malformed)?, open_end(f64::INFINITY)),
        (low, high) => (end(low).ok_or_else(malformed)?, end(high).ok_or_else(malformed)?),
    };
    if lower.number > upper.number {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("swapped boundaries: {} is greater than {}", shortest(lower.number), shortest(upper.number)),
        ));
    }
    Ok(Seg { lower, upper })
}

fn shortest(number: f64) -> String {
    let text = format!("{:.5e}", number);
    let digits = text.split('e').next().map_or(1, |mantissa| {
        mantissa.chars().filter(char::is_ascii_digit).collect::<String>().trim_end_matches('0').len().max(1)
    });
    with_digits(number, digits)
}

/// `number` with `digits` significant digits, in positional form when its exponent is small.
fn with_digits(number: f64, digits: usize) -> String {
    let after = digits.clamp(1, MOST_DIGITS) - 1;
    let scientific = format!("{number:.after$e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if exponent.abs() <= 4 {
        let decimals = usize::try_from(after as i32 - exponent).unwrap_or(0);
        return format!("{number:.decimals$}");
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.abs())
}

fn end_text(end: &End) -> String {
    let mark = end.mark.map_or_else(String::new, String::from);
    format!("{mark}{}", with_digits(end.number, end.digits))
}

pub(crate) fn format(seg: &Seg) -> String {
    match (seg.lower.number.is_infinite(), seg.upper.number.is_infinite()) {
        (true, _) => format!(".. {}", end_text(&seg.upper)),
        (_, true) => format!("{} ..", end_text(&seg.lower)),
        _ if seg.lower == seg.upper => end_text(&seg.lower),
        _ => format!("{} .. {}", end_text(&seg.lower), end_text(&seg.upper)),
    }
}

fn mark_order(mark: Option<char>) -> u8 {
    match mark {
        Some('<') => 0,
        Some('~') => 1,
        None => 2,
        Some(_) => 3,
    }
}

fn compare_ends(left: &End, right: &End) -> Ordering {
    left.number
        .total_cmp(&right.number)
        .then_with(|| mark_order(left.mark).cmp(&mark_order(right.mark)))
        .then_with(|| left.digits.cmp(&right.digits))
}

/// The order of two segments' texts: by the lower end, then by the upper.
pub(crate) fn compare_text(left: &str, right: &str) -> Ordering {
    match (parse(left), parse(right)) {
        (Ok(left), Ok(right)) => {
            compare_ends(&left.lower, &right.lower).then_with(|| compare_ends(&left.upper, &right.upper))
        }
        _ => left.cmp(right),
    }
}

fn is_seg(value: &Value) -> bool {
    of_kind(value, ContribKind::Seg).is_some()
}

fn seg_of(given: &Value) -> SqlResult<Seg> {
    let text = match of_kind(given, ContribKind::Seg) {
        Some(text) => text.to_owned(),
        None => given.to_text().unwrap_or_default(),
    };
    parse(&text)
}

fn seg_value(seg: &Seg) -> Value {
    value(ContribKind::Seg, format(seg))
}

fn contains(outer: &Seg, inner: &Seg) -> bool {
    outer.lower.number <= inner.lower.number && outer.upper.number >= inner.upper.number
}

fn relation(name: &str, left: &Seg, right: &Seg) -> Option<bool> {
    Some(match name {
        "&&" | "seg_overlap" => left.lower.number <= right.upper.number && right.lower.number <= left.upper.number,
        "<<" | "seg_left" => left.upper.number < right.lower.number,
        ">>" | "seg_right" => left.lower.number > right.upper.number,
        "&<" | "seg_over_left" => left.upper.number <= right.upper.number,
        "&>" | "seg_over_right" => left.lower.number >= right.lower.number,
        "seg_contains" => contains(left, right),
        "seg_contained" => contains(right, left),
        "seg_same" | "seg_different" => {
            let same = compare_ends(&left.lower, &right.lower).is_eq() && compare_ends(&left.upper, &right.upper).is_eq();
            same == (name == "seg_same")
        }
        _ => return None,
    })
}

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    match name {
        "seg" | "seg_union" | "seg_inter" => Some(SqlType::Defined(ContribKind::Seg.defined_type())),
        "seg_size" | "seg_lower" | "seg_upper" | "seg_center" => Some(SqlType::Real),
        "seg_cmp" => Some(SqlType::Integer),
        "seg_overlap" | "seg_left" | "seg_right" | "seg_over_left" | "seg_over_right" | "seg_contains" | "seg_contained"
        | "seg_same" | "seg_different" => Some(SqlType::Boolean),
        _ => None,
    }
}

/// The value of a seg function, or of `&&`, `<<`, `>>`, `&<` and `&>` on segments.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let symbol = crate::ranges::OPERATORS
        .iter()
        .find(|(_, internal)| *internal == name)
        .map(|(symbol, _)| *symbol)
        .filter(|symbol| matches!(*symbol, "&&" | "<<" | ">>" | "&<" | "&>") && values.iter().any(is_seg));
    if symbol.is_none() && result_type(name).is_none() {
        return None;
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(call(symbol.unwrap_or(name), values))
}

fn call(name: &str, values: &[Value]) -> SqlResult<Value> {
    let real = |number: f64| Ok(Value::Real(number as f32));
    match values {
        [single] => {
            let seg = seg_of(single)?;
            match name {
                "seg" => Ok(seg_value(&seg)),
                "seg_size" => real(seg.upper.number - seg.lower.number),
                "seg_lower" => real(seg.lower.number),
                "seg_upper" => real(seg.upper.number),
                "seg_center" => real(f64::midpoint(seg.lower.number, seg.upper.number)),
                _ => Err(misused(name)),
            }
        }
        [left, right] => {
            let (left, right) = (seg_of(left)?, seg_of(right)?);
            if let Some(holds) = relation(name, &left, &right) {
                return Ok(Value::Boolean(holds));
            }
            let least = |a: End, b: End| if compare_ends(&a, &b).is_le() { a } else { b };
            let most = |a: End, b: End| if compare_ends(&a, &b).is_ge() { a } else { b };
            match name {
                "seg_union" => {
                    Ok(seg_value(&Seg { lower: least(left.lower, right.lower), upper: most(left.upper, right.upper) }))
                }
                "seg_inter" => {
                    Ok(seg_value(&Seg { lower: most(left.lower, right.lower), upper: least(left.upper, right.upper) }))
                }
                "seg_cmp" => Ok(Value::Integer(
                    compare_ends(&left.lower, &right.lower).then_with(|| compare_ends(&left.upper, &right.upper)) as i32,
                )),
                _ => Err(misused(name)),
            }
        }
        _ => Err(misused(name)),
    }
}

fn misused(name: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name} does not exist with these arguments"))
}

/// `@>` and `<@` when a side is a segment.
pub(crate) fn containment(contains_operator: bool, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    if !is_seg(left) && !is_seg(right) {
        return None;
    }
    if left.is_null() || right.is_null() {
        return Some(Ok(Value::Null));
    }
    Some(seg_of(left).and_then(|left| {
        let right = seg_of(right)?;
        Ok(Value::Boolean(if contains_operator { contains(&left, &right) } else { contains(&right, &left) }))
    }))
}

#[cfg(test)]
mod tests {
    use super::{compare_text, contains, format, parse};

    fn shown(text: &str) -> String {
        format(&parse(text).unwrap())
    }

    #[test]
    fn segments_keep_their_precision_and_marks() {
        for (written, expected) in [
            ("5.0", "5.0"),
            ("~5.0", "~5.0"),
            ("<5.0", "<5.0"),
            ("5(+-)0.3", "4.7 .. 5.3"),
            ("50 .. ", "50 .."),
            (".. 0", ".. 0"),
            ("1.5e-2 .. 2E-2", "0.015 .. 0.02"),
            ("1 ... 2", "1 .. 2"),
            ("6.50", "6.50"),
            ("1e6", "1e+06"),
        ] {
            assert_eq!(shown(written), expected, "{written}");
        }
        for malformed in ["", "..", "a", "1 .. b", "2 .. 1", "1 2"] {
            assert!(parse(malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn segments_order_and_contain() {
        assert!(contains(&parse("1 .. 5").unwrap(), &parse("2 .. 3").unwrap()));
        assert!(contains(&parse(".. 5").unwrap(), &parse("2").unwrap()));
        assert!(compare_text("1 .. 2", "1 .. 3").is_lt());
        assert!(compare_text("<1", "1").is_lt());
        assert!(compare_text("5", "5.0").is_lt());
    }
}
