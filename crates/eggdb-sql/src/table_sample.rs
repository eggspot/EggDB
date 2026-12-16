use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;
use std::cell::RefCell;

pub(crate) const FUNCTION: &str = "eggdb_tablesample";
/// `eggdb_tablesample_order(seed)`: a random sort key, by which `TABLESAMPLE system_rows(n)`
/// takes its rows.
pub(crate) const ORDER_FUNCTION: &str = "eggdb_tablesample_order";
/// `eggdb_tablesample_rows(n)`: the checked row count of `TABLESAMPLE system_rows(n)`.
pub(crate) const ROWS_FUNCTION: &str = "eggdb_tablesample_rows";
/// `eggdb_tablesample_time(milliseconds)`: 1 while `TABLESAMPLE system_time` is within its
/// time.
pub(crate) const TIME_FUNCTION: &str = "eggdb_tablesample_time";
const NO_SEED: i64 = i64::MIN;

thread_local! {
    static COUNTERS: RefCell<Vec<(i64, u64)>> = const { RefCell::new(Vec::new()) };
    static UNSEEDED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TIMED_FROM: std::cell::Cell<Option<eggdb_platform_core::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Forgets the row counters of `REPEATABLE` samples and the start of a timed sample, as a
/// statement starts.
pub(crate) fn reset() {
    COUNTERS.with(|counters| counters.borrow_mut().clear());
    TIMED_FROM.with(|started| started.set(None));
}

fn seed_of(value: Option<&Value>) -> SqlResult<i64> {
    match value {
        None | Some(Value::Null) => Ok(NO_SEED),
        Some(value) => value
            .as_float()
            .map(|seed| seed as i64)
            .ok_or_else(|| SqlError::new(SqlState::INVALID_TABLESAMPLE_ARGUMENT, "TABLESAMPLE REPEATABLE needs a number")),
    }
}

fn non_negative(value: Option<&Value>, what: &str) -> SqlResult<f64> {
    let number = value
        .and_then(Value::as_float)
        .ok_or_else(|| SqlError::new(SqlState::INVALID_TABLESAMPLE_ARGUMENT, format!("{what} must be a number")))?;
    if number.is_nan() || number < 0.0 {
        return Err(SqlError::new(SqlState::INVALID_TABLESAMPLE_ARGUMENT, format!("{what} must not be negative")));
    }
    Ok(number)
}

/// `eggdb_tablesample_order(seed)`: a number in [0, 1), drawn anew for each row, or the same
/// for the n-th row of every run with a seed.
pub(crate) fn order(values: &[Value]) -> SqlResult<Value> {
    let seed = seed_of(values.first())?;
    Ok(Value::Double(next_draw(seed) as f64 / u64::MAX as f64))
}

/// `eggdb_tablesample_rows(n)`: `n` as a row limit; `2202H` when it is negative.
pub(crate) fn rows(values: &[Value]) -> SqlResult<Value> {
    let count = non_negative(values.first(), "sample size")?;
    Ok(Value::BigInt(count.min(i64::MAX as f64) as i64))
}

/// `eggdb_tablesample_time(milliseconds)`: 1 for each row read before `milliseconds` have
/// passed since the sample read its first row, 0 after.
pub(crate) fn within_time(values: &[Value]) -> SqlResult<Value> {
    let budget = non_negative(values.first(), "sample collection time")?;
    let now = eggdb_platform_core::time::Instant::now();
    let started = TIMED_FROM.with(|started| match started.get() {
        Some(at) => at,
        None => {
            started.set(Some(now));
            now
        }
    });
    let elapsed = now.saturating_duration_since(started).as_secs_f64() * 1000.0;
    Ok(Value::Integer(i32::from(elapsed < budget)))
}

fn mixed(mut value: u64) -> u64 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    value ^ (value >> 33)
}

fn next_draw(seed: i64) -> u64 {
    if seed == NO_SEED {
        let nanos = eggdb_platform_core::time::SystemTime::now()
            .duration_since(eggdb_platform_core::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        let counter = UNSEEDED.with(|held| {
            held.set(held.get().wrapping_add(1));
            held.get()
        });
        return mixed(nanos ^ counter.rotate_left(32));
    }
    let counter = COUNTERS.with(|counters| {
        let mut counters = counters.borrow_mut();
        match counters.iter_mut().find(|(known, _)| *known == seed) {
            Some(entry) => {
                entry.1 += 1;
                entry.1
            }
            None => {
                counters.push((seed, 1));
                1
            }
        }
    });
    mixed((seed as u64).rotate_left(17) ^ mixed(counter))
}

/// `eggdb_tablesample(percent, seed)`: 1 when the row being read belongs to a `TABLESAMPLE`
/// of `percent` percent; with a seed (`REPEATABLE`) the n-th row of a scan gets the same answer
/// in every run over the same rows, without one each run draws anew.
pub(crate) fn function(values: &[Value]) -> SqlResult<Value> {
    let percent = values.first().and_then(Value::as_float).ok_or_else(|| {
        SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "TABLESAMPLE needs a percentage")
    })?;
    if !(0.0..=100.0).contains(&percent) {
        return Err(SqlError::new(
            SqlState::INVALID_TABLESAMPLE_ARGUMENT,
            "sample percentage must be between 0 and 100",
        ));
    }
    let seed = seed_of(values.get(1))?;
    let draw = next_draw(seed) as f64 / u64::MAX as f64;
    Ok(Value::Integer(i32::from(draw * 100.0 < percent)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeatable_samples_repeat_and_bounds_hold() {
        let run = || -> Vec<Value> {
            reset();
            (0..20).map(|_| function(&[Value::Double(50.0), Value::Integer(7)]).unwrap()).collect()
        };
        assert_eq!(run(), run());
        reset();
        assert_eq!(function(&[Value::Double(0.0), Value::Integer(1)]).unwrap(), Value::Integer(0));
        assert_eq!(function(&[Value::Double(100.0), Value::Integer(1)]).unwrap(), Value::Integer(1));
        assert!(function(&[Value::Double(101.0)]).is_err());
    }

    #[test]
    fn row_counts_and_time_budgets_are_checked() {
        assert_eq!(rows(&[Value::Integer(3)]).unwrap(), Value::BigInt(3));
        assert!(rows(&[Value::Integer(-1)]).is_err());
        reset();
        assert_eq!(within_time(&[Value::Double(60_000.0)]).unwrap(), Value::Integer(1));
        assert_eq!(within_time(&[Value::Double(0.0)]).unwrap(), Value::Integer(0));
        assert!(within_time(&[Value::Integer(-5)]).is_err());
        reset();
        let first = order(&[Value::Integer(9)]).unwrap();
        reset();
        assert_eq!(order(&[Value::Integer(9)]).unwrap(), first);
    }
}
