//! PostgreSQL's hash functions (`hashtext`, `hashint8extended`, …) with its exact answers:
//! Bob Jenkins' public-domain lookup3 hash, as his 2006 paper and code publish it, with the
//! starting value and the way each type is fed in that PostgreSQL uses.

use crate::error::SqlResult;
use crate::ranges::RangeBound;
use crate::types::{DefinedValue, Value};

const START: u32 = 0x9e37_79b9;
const SEEDED: u32 = 3_923_095;
const LOWER_INFINITE: u8 = 0x08;
const UPPER_INFINITE: u8 = 0x10;
const LOWER_INCLUSIVE: u8 = 0x02;
const UPPER_INCLUSIVE: u8 = 0x04;
const EMPTY: u8 = 0x01;
const DAYS_PER_MONTH: i128 = 30;
const MICROS_PER_DAY: i128 = 86_400_000_000;

struct State {
    a: u32,
    b: u32,
    c: u32,
}

impl State {
    fn new(length: usize, seed: u64) -> Self {
        let start = START.wrapping_add(length as u32).wrapping_add(SEEDED);
        let mut state = Self {
            a: start,
            b: start,
            c: start,
        };
        if seed != 0 {
            state.a = state.a.wrapping_add((seed >> 32) as u32);
            state.b = state.b.wrapping_add(seed as u32);
            state.mix();
        }
        state
    }

    fn mix(&mut self) {
        let Self { a, b, c } = self;
        *a = a.wrapping_sub(*c) ^ c.rotate_left(4);
        *c = c.wrapping_add(*b);
        *b = b.wrapping_sub(*a) ^ a.rotate_left(6);
        *a = a.wrapping_add(*c);
        *c = c.wrapping_sub(*b) ^ b.rotate_left(8);
        *b = b.wrapping_add(*a);
        *a = a.wrapping_sub(*c) ^ c.rotate_left(16);
        *c = c.wrapping_add(*b);
        *b = b.wrapping_sub(*a) ^ a.rotate_left(19);
        *a = a.wrapping_add(*c);
        *c = c.wrapping_sub(*b) ^ b.rotate_left(4);
        *b = b.wrapping_add(*a);
    }

    fn finished(mut self) -> u64 {
        let Self { a, b, c } = &mut self;
        *c = (*c ^ *b).wrapping_sub(b.rotate_left(14));
        *a = (*a ^ *c).wrapping_sub(c.rotate_left(11));
        *b = (*b ^ *a).wrapping_sub(a.rotate_left(25));
        *c = (*c ^ *b).wrapping_sub(b.rotate_left(16));
        *a = (*a ^ *c).wrapping_sub(c.rotate_left(4));
        *b = (*b ^ *a).wrapping_sub(a.rotate_left(14));
        *c = (*c ^ *b).wrapping_sub(b.rotate_left(24));
        u64::from(*b) << 32 | u64::from(*c)
    }
}

fn word(bytes: &[u8]) -> u32 {
    let mut whole = [0u8; 4];
    for (to, from) in whole.iter_mut().zip(bytes) {
        *to = *from;
    }
    u32::from_le_bytes(whole)
}

fn part(bytes: &[u8], from: usize, to: usize) -> u32 {
    word(bytes.get(from.min(bytes.len())..to.min(bytes.len())).unwrap_or_default())
}

/// The 64-bit hash of `bytes`; its lower half is the 32-bit one when `seed` is 0.
pub(crate) fn of_bytes(bytes: &[u8], seed: u64) -> u64 {
    let mut state = State::new(bytes.len(), seed);
    let mut chunks = bytes.chunks_exact(12);
    for chunk in &mut chunks {
        state.a = state.a.wrapping_add(part(chunk, 0, 4));
        state.b = state.b.wrapping_add(part(chunk, 4, 8));
        state.c = state.c.wrapping_add(part(chunk, 8, 12));
        state.mix();
    }
    let rest = chunks.remainder();
    state.a = state.a.wrapping_add(part(rest, 0, 4));
    state.b = state.b.wrapping_add(part(rest, 4, 8));
    state.c = state.c.wrapping_add(part(rest, 8, 11) << 8);
    state.finished()
}

pub(crate) fn of_word(word: u32, seed: u64) -> u64 {
    let mut state = State::new(4, seed);
    state.a = state.a.wrapping_add(word);
    state.finished()
}

fn of_long(value: i64, seed: u64) -> u64 {
    let high = (value >> 32) as u32;
    of_word(value as u32 ^ if value >= 0 { high } else { !high }, seed)
}

fn of_double(value: f64, seed: u64) -> u64 {
    if value == 0.0 {
        return seed;
    }
    let value = if value.is_nan() { f64::NAN } else { value };
    of_bytes(&value.to_le_bytes(), seed)
}

/// A number's digits in base 10,000 without the zeros at either end, and the weight of the
/// first one.
fn of_numeric(binary: &[u8], seed: u64) -> u64 {
    let field = |at: usize| match binary.get(at..at + 2) {
        Some(&[high, low]) => u16::from_be_bytes([high, low]),
        _ => 0,
    };
    let (weight, sign) = (field(2) as i16, field(4));
    if sign & 0xC000 == 0xC000 {
        return seed;
    }
    let digits: Vec<u16> = (0..usize::from(field(0))).map(|at| field(8 + at * 2)).collect();
    let leading = digits.iter().take_while(|digit| **digit == 0).count();
    let trailing = digits.iter().rev().take_while(|digit| **digit == 0).count();
    if leading == digits.len() {
        return if seed == 0 { u64::from(u32::MAX) } else { seed.wrapping_sub(1) };
    }
    let bytes: Vec<u8> = digits[leading..digits.len() - trailing].iter().flat_map(|digit| digit.to_le_bytes()).collect();
    let weight = i64::from(weight) - leading as i64;
    of_bytes(&bytes, seed) ^ weight as u64
}

fn joined<'v>(values: impl Iterator<Item = &'v Value>, start: u64, seed: Option<u64>) -> SqlResult<u64> {
    let mut values = values;
    values.try_fold(start, |whole, value| {
        let own = if value.is_null() { 0 } else { of_value(value, seed)? };
        Ok(whole.wrapping_mul(31).wrapping_add(own))
    })
}

fn of_range(range: &crate::ranges::RangeValue, seed: Option<u64>) -> SqlResult<u64> {
    let mut flags = 0;
    let mut ends = [0; 2];
    match &range.bounds {
        None => flags = EMPTY,
        Some(bounds) => {
            let sides = [
                (&bounds.lower, LOWER_INFINITE, LOWER_INCLUSIVE),
                (&bounds.upper, UPPER_INFINITE, UPPER_INCLUSIVE),
            ];
            for (end, (bound, infinite, included)) in ends.iter_mut().zip(sides) {
                flags |= match bound {
                    RangeBound::Unbounded => infinite,
                    RangeBound::Inclusive(value) | RangeBound::Exclusive(value) => {
                        *end = of_value(value, seed)?;
                        if matches!(bound, RangeBound::Inclusive(_)) { included } else { 0 }
                    }
                };
            }
        }
    }
    let whole = of_word(u32::from(flags), seed.unwrap_or(0)) ^ ends[0];
    let turned = match seed {
        Some(_) => whole.rotate_left(1),
        None => u64::from((whole as u32).rotate_left(1)),
    };
    Ok(turned ^ ends[1])
}

/// The hash of a value as its type's hash function gives it: the seeded 64-bit one with a
/// seed, and one whose lower half is the 32-bit hash without.
pub(crate) fn of_value(value: &Value, given: Option<u64>) -> SqlResult<u64> {
    let seed = given.unwrap_or(0);
    let binary = |value: &Value| {
        let oid = value.sql_type().map_or(0, crate::pg_catalog::type_oid);
        crate::pg_binary::encode_pg_binary(value, oid, crate::time_zones::TimeZone::UTC).map(Option::unwrap_or_default)
    };
    Ok(match value {
        Value::Null => 0,
        Value::Boolean(flag) => of_word(u32::from(*flag), seed),
        Value::SmallInt(number) => of_word(i32::from(*number) as u32, seed),
        Value::Integer(number) | Value::Date(number) => of_word(*number as u32, seed),
        Value::Oid(number) => of_word(*number, seed),
        Value::Reg(reg) => of_word(reg.oid, seed),
        Value::BigInt(number) | Value::Timestamp(number) | Value::TimestampTz(number) | Value::Time(number) => {
            of_long(*number, seed)
        }
        Value::Real(number) => of_double(f64::from(*number), seed),
        Value::Double(number) => of_double(*number, seed),
        Value::Text(text) => of_bytes(text.as_bytes(), seed),
        Value::Bpchar(text) => of_bytes(text.trim_end_matches(' ').as_bytes(), seed),
        Value::Bytea(bytes) => of_bytes(bytes, seed),
        Value::Uuid(bytes) => of_bytes(bytes, seed),
        Value::Numeric(_) => of_numeric(&binary(value)?, seed),
        Value::Interval(interval) => {
            let days = i128::from(interval.months) * DAYS_PER_MONTH + i128::from(interval.days);
            of_long((days * MICROS_PER_DAY + i128::from(interval.micros)) as i64, seed)
        }
        Value::TimeTz { micros, offset_seconds } => {
            of_long(*micros, seed) ^ of_word(offset_seconds.wrapping_neg() as u32, seed)
        }
        Value::Array(array) => joined(crate::array_dimensions::leaves(array).into_iter(), 1, given)?,
        Value::Defined(defined) => match defined.as_ref() {
            DefinedValue::Record(record) => joined(record.fields.iter(), 0, given)?,
            DefinedValue::Range(range) => of_range(range, given)?,
            DefinedValue::Multirange(multirange) => {
                multirange.ranges.iter().try_fold(1u64, |whole, range| {
                    of_range(range, given).map(|own| whole.wrapping_mul(31).wrapping_add(own))
                })?
            }
            DefinedValue::Money(cents) => of_long(*cents, seed),
            DefinedValue::Network(_) => match binary(value)?.as_slice() {
                [family, bits, _, _, address @ ..] if matches!(address.len(), 4 | 16) => {
                    of_bytes(&[&[*family, *bits][..], address].concat(), seed)
                }
                hardware => of_bytes(hardware, seed),
            },
            DefinedValue::Contrib(_) if value.to_text().is_some_and(|text| crate::log_positions::parse(&text).is_some()) => {
                let position = value.to_text().and_then(|text| crate::log_positions::parse(&text)).unwrap_or(0);
                of_long(position as i64, seed)
            }
            _ => of_bytes(&binary(value)?, seed),
        },
        other => of_bytes(&binary(other)?, seed),
    })
}

#[cfg(test)]
mod tests {
    use super::{of_bytes, of_value};
    use crate::types::Value;

    fn short(value: Value) -> i32 {
        of_value(&value, None).unwrap_or_default() as u32 as i32
    }

    #[test]
    fn integers_hash_as_in_postgresql() {
        assert_eq!(short(Value::Integer(0)), -272_711_505);
        assert_eq!(short(Value::Integer(1)), -1_905_060_026);
        assert_eq!(short(Value::BigInt(1)), short(Value::Integer(1)));
        assert_eq!(short(Value::SmallInt(-5)), short(Value::BigInt(-5)));
    }

    #[test]
    fn equal_values_of_one_type_hash_alike() {
        let numeric = |text: &str| Value::Numeric(crate::numeric::Numeric::parse(text).expect("a number"));
        assert_eq!(short(numeric("1.50")), short(numeric("1.5")));
        assert_eq!(short(Value::Double(0.0)), short(Value::Double(-0.0)));
        assert_eq!(short(Value::Bpchar("egg  ".into())), short(Value::Text("egg".into())));
        assert_ne!(of_bytes(b"egg", 0), of_bytes(b"egg", 1));
    }
}
