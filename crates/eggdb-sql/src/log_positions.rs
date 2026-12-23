//! PostgreSQL's log sequence numbers (#360): `pg_lsn` as text and number, its arithmetic, and
//! the names of the 16 MB log segments a position falls in. EggDB's positions are those its
//! walsender sends: 16 for each captured commit.

use crate::contrib_types::ContribKind;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::numeric::Numeric;
use crate::types::{SqlType, Value};

/// The bytes PostgreSQL's log would move for each captured commit, as the walsender counts them.
pub(crate) const POSITION_STEP: u64 = 16;
const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
const SEGMENTS_PER_LOG_ID: u64 = 0x1_0000_0000 / SEGMENT_BYTES;
const TIMELINE: u32 = 1;

pub(crate) fn text_of(position: u64) -> String {
    format!("{:X}/{:X}", position >> 32, position & 0xFFFF_FFFF)
}

pub(crate) fn value(position: u64) -> Value {
    crate::contrib_types::value(ContribKind::PgLsn, text_of(position))
}

pub(crate) fn sql_type() -> SqlType {
    SqlType::Defined(ContribKind::PgLsn.defined_type())
}

/// The position written `X/Y`, each part one to eight hexadecimal digits.
pub(crate) fn parse(text: &str) -> Option<u64> {
    let (high, low) = text.split_once('/')?;
    let half = |part: &str| {
        ((1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| u64::from_str_radix(part, 16).ok())
            .flatten()
    };
    Some((half(high)? << 32) | half(low)?)
}

pub(crate) fn of_value(value: &Value) -> Option<u64> {
    parse(crate::contrib_types::of_kind(value, ContribKind::PgLsn)?)
}

fn out_of_range() -> SqlError {
    SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "pg_lsn out of range")
}

/// `left` minus `right` in bytes.
pub(crate) fn difference(left: u64, right: u64) -> Value {
    Value::Numeric(Numeric::from_i128(i128::from(left) - i128::from(right)))
}

/// `left + right` or, when `subtract`, `left - right`, when either side is a `pg_lsn`.
pub(crate) fn arithmetic(subtract: bool, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    let moved = |position: u64, by: &Value, back: bool| {
        if by.is_null() {
            return Ok(Value::Null);
        }
        let by = by
            .as_numeric()
            .ok_or_else(|| SqlError::new(SqlState::UNDEFINED_FUNCTION, "a pg_lsn moves by a number of bytes"))?
            .to_i128_rounded()
            .ok_or_else(out_of_range)?;
        let by = if back { -by } else { by };
        u64::try_from(i128::from(position) + by).map(value).map_err(|_| out_of_range())
    };
    match (of_value(left), of_value(right)) {
        (Some(a), Some(b)) if subtract => Some(Ok(difference(a, b))),
        (Some(a), None) => Some(moved(a, right, subtract)),
        (None, Some(b)) if !subtract => Some(moved(b, left, false)),
        _ => None,
    }
}

/// The type `arithmetic` answers for operands of these types.
pub(crate) fn arithmetic_type(subtract: bool, left: Option<SqlType>, right: Option<SqlType>) -> Option<SqlType> {
    let is_position = |side| crate::contrib_types::kind_of_type(side) == Some(ContribKind::PgLsn);
    match (is_position(left), is_position(right)) {
        (true, true) if subtract => Some(SqlType::Numeric(None)),
        (true, false) => Some(sql_type()),
        (false, true) if !subtract => Some(sql_type()),
        _ => None,
    }
}

/// The name of the segment file `position` lies in, and its offset there.
pub(crate) fn segment_of(position: u64) -> (String, u32) {
    let segment = position / SEGMENT_BYTES;
    let name = format!("{TIMELINE:08X}{:08X}{:08X}", segment / SEGMENTS_PER_LOG_ID, segment % SEGMENTS_PER_LOG_ID);
    (name, (position % SEGMENT_BYTES) as u32)
}

/// The segment number and timeline a segment file's name holds.
pub(crate) fn split_segment_name(name: &str) -> SqlResult<(u64, u32)> {
    let invalid = || {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid WAL file name \"{name}\""),
        )
    };
    if name.len() != 24 || !name.bytes().all(|byte| byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte)) {
        return Err(invalid());
    }
    let part = |range: std::ops::Range<usize>| {
        name.get(range).and_then(|digits| u64::from_str_radix(digits, 16).ok()).ok_or_else(invalid)
    };
    let (timeline, log_id, segment) = (part(0..8)?, part(8..16)?, part(16..24)?);
    if timeline == 0 || segment >= SEGMENTS_PER_LOG_ID {
        return Err(invalid());
    }
    Ok((log_id * SEGMENTS_PER_LOG_ID + segment, timeline as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_read_and_print_in_two_hexadecimal_halves() {
        assert_eq!(parse("16/B374D848"), Some(0x16_B374_D848));
        assert_eq!(text_of(0x16_B374_D848), "16/B374D848");
        assert_eq!(parse("0/0"), Some(0));
        for wrong in ["", "/", "0", "G/0", "0/123456789", "0/ 1", "-1/0"] {
            assert_eq!(parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn segment_names_split_back_into_their_number_and_timeline() {
        assert_eq!(segment_of(0x1600_0010), ("000000010000000000000016".to_owned(), 16));
        assert_eq!(split_segment_name("000000010000000100000002").unwrap(), (258, 1));
        assert!(split_segment_name("000000010000000100000100").is_err());
        assert!(split_segment_name("short").is_err());
    }
}
