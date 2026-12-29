//! Dynamic data masking (D1348, D1360): SQL Server's `MASKED WITH (FUNCTION = ...)` masks kept
//! in a catalog space of their own, `UNMASK` grants, and which columns a role sees masked, by them
//! or by Oracle's redaction policies.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::numeric::Numeric;
use crate::redaction::Redaction;
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::collections::{BTreeSet, HashMap};

pub(crate) const COLUMN_MASK_SPACE: u8 = 0x24;
const MASK_RECORDS: u8 = 1;
const UNMASK_RECORDS: u8 = 2;
const RECORD_VERSION: u8 = 1;
const DEFAULT_TEXT: &str = "xxxx";
const EMAIL_TAIL: &str = "XXX@XXXX.com";
const DEFAULT_DATE_DAYS: i32 = -36_524;
const DEFAULT_TIMESTAMP_MICROS: i64 = DEFAULT_DATE_DAYS as i64 * 86_400_000_000;

/// A mask function, as SQL Server's `MASKED WITH (FUNCTION = '...')` names it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MaskFunction {
    /// `default()`: `xxxx` (shorter for shorter text), 0, 1900-01-01, one zero byte.
    Default,
    /// `email()`: the first character, then `XXX@XXXX.com`.
    Email,
    /// `random(low, high)`: a number drawn between the bounds, for numbers only.
    Random { low: f64, high: f64 },
    /// `partial(prefix, "padding", suffix)`: the first `prefix` characters, the padding, and
    /// the last `suffix` characters.
    Partial {
        prefix: usize,
        padding: String,
        suffix: usize,
    },
    /// `datetime("Y")`: one part of a date or time (`Y`, `M`, `D`, `h`, `m` or `s`) replaced.
    Datetime(char),
    /// A column of an Oracle redaction policy.
    Redacted(Redaction),
}

const REDACTED: &str = "redact\u{1}";

impl MaskFunction {
    /// The function in `text` as [`Self::text`] wrote it, an Oracle redaction included.
    pub(crate) fn parse_stored(text: &str) -> SqlResult<Self> {
        match text.strip_prefix(REDACTED) {
            Some(redaction) => Redaction::from_text(redaction).map(Self::Redacted),
            None => Self::parse(text),
        }
    }

    /// The function in `text`, such as `partial(1, "XXX-XX-", 4)`.
    pub(crate) fn parse(text: &str) -> SqlResult<Self> {
        let invalid = || {
            SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("'{text}' is not a mask function: use default(), email(), random(low, high), partial(prefix, \"padding\", suffix) or datetime(\"part\")"),
            )
            .with_sqlserver_code(16003)
        };
        let trimmed = text.trim();
        let open = trimmed.find('(').ok_or_else(invalid)?;
        let name = trimmed[..open].trim().to_ascii_lowercase();
        let arguments = trimmed[open + 1..]
            .strip_suffix(')')
            .ok_or_else(invalid)?
            .trim();
        let parts = split_arguments(arguments).ok_or_else(invalid)?;
        match (name.as_str(), parts.as_slice()) {
            ("default", []) => Ok(Self::Default),
            ("email", []) => Ok(Self::Email),
            ("random", [low, high]) => {
                let low: f64 = low.parse().map_err(|_| invalid())?;
                let high: f64 = high.parse().map_err(|_| invalid())?;
                if !(low.is_finite() && high.is_finite()) || low > high {
                    return Err(invalid());
                }
                Ok(Self::Random { low, high })
            }
            ("partial", [prefix, padding, suffix]) => {
                let padding = padding
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                    .ok_or_else(invalid)?;
                Ok(Self::Partial {
                    prefix: prefix.parse().map_err(|_| invalid())?,
                    padding: padding.to_owned(),
                    suffix: suffix.parse().map_err(|_| invalid())?,
                })
            }
            ("datetime", [part]) => match part
                .trim_matches('"')
                .chars()
                .collect::<Vec<_>>()
                .as_slice()
            {
                [part @ ('Y' | 'M' | 'D' | 'h' | 'm' | 's')] => Ok(Self::Datetime(*part)),
                _ => Err(invalid()),
            },
            _ => Err(invalid()),
        }
    }

    /// The function as SQL Server's catalogs show it.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Default => "default()".to_owned(),
            Self::Email => "email()".to_owned(),
            Self::Random { low, high } => format!("random({low}, {high})"),
            Self::Partial {
                prefix,
                padding,
                suffix,
            } => format!("partial({prefix}, \"{padding}\", {suffix})"),
            Self::Datetime(part) => format!("datetime(\"{part}\")"),
            Self::Redacted(redaction) => format!("{REDACTED}{}", redaction.text()),
        }
    }

    /// `value` as a user without `UNMASK` sees it; NULL stays NULL.
    pub(crate) fn apply(&self, value: &Value) -> Value {
        match (self, value) {
            (Self::Redacted(redaction), value) => redaction.apply(value),
            (_, Value::Null) => Value::Null,
            (Self::Datetime(part), Value::Date(days)) => Value::Date(
                (without_part(i64::from(*days) * MICROS_PER_DAY, *part).div_euclid(MICROS_PER_DAY))
                    as i32,
            ),
            (Self::Datetime(part), Value::Timestamp(micros)) => {
                Value::Timestamp(without_part(*micros, *part))
            }
            (Self::Datetime(part), Value::TimestampTz(micros)) => {
                Value::TimestampTz(without_part(*micros, *part))
            }
            (Self::Datetime(part), Value::Time(micros)) => {
                Value::Time(without_part(*micros, *part).rem_euclid(MICROS_PER_DAY))
            }
            (Self::Email, Value::Text(text)) => Value::Text(email_mask(text)),
            (Self::Email, Value::Bpchar(text)) => Value::Bpchar(email_mask(text)),
            (
                Self::Partial {
                    prefix,
                    padding,
                    suffix,
                },
                Value::Text(text),
            ) => Value::Text(partial_mask(text, *prefix, padding, *suffix)),
            (
                Self::Partial {
                    prefix,
                    padding,
                    suffix,
                },
                Value::Bpchar(text),
            ) => Value::Bpchar(partial_mask(text, *prefix, padding, *suffix)),
            (Self::Random { low, high }, number) if is_number(number) => {
                random_number(number, *low, *high)
            }
            (_, other) => default_mask(other),
        }
    }
}

const MICROS_PER_DAY: i64 = 86_400_000_000;
const MASKED_YEAR: i64 = 2000;

/// `micros` with its year shown as 2000, its month or day as the first, or its hour, minute or
/// second as zero.
fn without_part(micros: i64, part: char) -> i64 {
    let (mut year, mut month, mut day) =
        crate::datetime::civil_from_days(micros.div_euclid(MICROS_PER_DAY));
    let time = micros.rem_euclid(MICROS_PER_DAY);
    let (mut hour, mut minute) = (time / 3_600_000_000, time / 60_000_000 % 60);
    let mut second = time % 60_000_000;
    match part {
        'Y' => year = MASKED_YEAR,
        'M' => month = 1,
        'D' => day = 1,
        'h' => hour = 0,
        'm' => minute = 0,
        _ => second = 0,
    }
    let most = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    crate::datetime::days_from_civil(year, month, day.min(most)) * MICROS_PER_DAY
        + hour * 3_600_000_000
        + minute * 60_000_000
        + second
}

fn split_arguments(text: &str) -> Option<Vec<String>> {
    if text.is_empty() {
        return Some(Vec::new());
    }
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for character in text.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                current.push(character);
            }
            ',' if !quoted => {
                parts.push(current.trim().to_owned());
                current.clear();
            }
            other => current.push(other),
        }
    }
    if quoted {
        return None;
    }
    parts.push(current.trim().to_owned());
    Some(parts)
}

fn email_mask(text: &str) -> String {
    let first: String = text.chars().take(1).collect();
    format!("{first}{EMAIL_TAIL}")
}

fn partial_mask(text: &str, prefix: usize, padding: &str, suffix: usize) -> String {
    let characters: Vec<char> = text.chars().collect();
    if prefix + suffix >= characters.len() {
        return padding.to_owned();
    }
    let head: String = characters[..prefix].iter().collect();
    let tail: String = characters[characters.len() - suffix..].iter().collect();
    format!("{head}{padding}{tail}")
}

fn is_number(value: &Value) -> bool {
    matches!(
        value,
        Value::SmallInt(_)
            | Value::Integer(_)
            | Value::BigInt(_)
            | Value::Real(_)
            | Value::Double(_)
            | Value::Numeric(_)
    )
}

fn random_number(like: &Value, low: f64, high: f64) -> Value {
    let fraction = crate::math_functions::random_double().unwrap_or(0.0);
    let drawn = low + (high - low) * fraction;
    match like {
        Value::SmallInt(_) => Value::SmallInt(
            drawn
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
        ),
        Value::Integer(_) => Value::Integer(
            drawn
                .round()
                .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32,
        ),
        Value::BigInt(_) => Value::BigInt(drawn.round() as i64),
        Value::Real(_) => Value::Real(drawn as f32),
        Value::Numeric(_) => {
            Numeric::parse(&format!("{drawn:.4}")).map_or(Value::Null, Value::Numeric)
        }
        _ => Value::Double(drawn),
    }
}

fn default_mask(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::Boolean(_) => Value::Boolean(false),
        Value::SmallInt(_) => Value::SmallInt(0),
        Value::Integer(_) => Value::Integer(0),
        Value::BigInt(_) => Value::BigInt(0),
        Value::Real(_) => Value::Real(0.0),
        Value::Double(_) => Value::Double(0.0),
        Value::Numeric(_) => Numeric::parse("0").map_or(Value::Null, Value::Numeric),
        Value::Text(text) => Value::Text(
            DEFAULT_TEXT
                .chars()
                .take(text.chars().count().min(4))
                .collect(),
        ),
        Value::Bpchar(text) => Value::Bpchar(
            DEFAULT_TEXT
                .chars()
                .take(text.chars().count().min(4))
                .collect(),
        ),
        Value::Date(_) => Value::Date(DEFAULT_DATE_DAYS),
        Value::Timestamp(_) => Value::Timestamp(DEFAULT_TIMESTAMP_MICROS),
        Value::TimestampTz(_) => Value::TimestampTz(DEFAULT_TIMESTAMP_MICROS),
        Value::Time(_) => Value::Time(0),
        Value::TimeTz { .. } => Value::TimeTz {
            micros: 0,
            offset_seconds: 0,
        },
        Value::Bytea(_) => Value::Bytea(vec![0]),
        Value::Json(_) => Value::Json(format!("\"{DEFAULT_TEXT}\"")),
        Value::Jsonb(_) => Value::Jsonb(format!("\"{DEFAULT_TEXT}\"")),
        _ => Value::Null,
    }
}

fn space(kind: u8) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(COLUMN_MASK_SPACE);
    key.push(kind);
    key
}

fn mask_key(table: &str, column: &str) -> Vec<u8> {
    let mut key = space(MASK_RECORDS);
    key.extend_from_slice(table.as_bytes());
    key.push(0);
    key.extend_from_slice(column.as_bytes());
    key
}

/// What a `GRANT UNMASK` reaches.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum UnmaskScope {
    Database,
    Schema(String),
    Table(String),
    Column(String, String),
}

impl UnmaskScope {
    fn encoded(&self) -> String {
        match self {
            Self::Database => String::new(),
            Self::Schema(schema) => format!("\0s{schema}"),
            Self::Table(table) => format!("\0t{table}"),
            Self::Column(table, column) => format!("\0c{column}\u{1}{table}"),
        }
    }

    fn decoded(text: &str) -> Option<Self> {
        let Some(text) = text.strip_prefix('\0') else {
            return Some(Self::Database);
        };
        let (kind, name) = text.split_at_checked(1)?;
        Some(match kind {
            "s" => Self::Schema(name.to_owned()),
            "t" => Self::Table(name.to_owned()),
            "c" => {
                let (column, table) = name.split_once('\u{1}')?;
                Self::Column(table.to_owned(), column.to_owned())
            }
            _ => return None,
        })
    }

    fn reaches(&self, table: &str, column: &str) -> bool {
        match self {
            Self::Database => true,
            Self::Schema(schema) => schema == crate::schemas::schema_of(table),
            Self::Table(granted) => granted == table,
            Self::Column(granted, name) => granted == table && name.eq_ignore_ascii_case(column),
        }
    }
}

fn unmask_key(role: &str, scope: &UnmaskScope) -> Vec<u8> {
    let mut key = space(UNMASK_RECORDS);
    key.extend_from_slice(role.as_bytes());
    key.extend_from_slice(scope.encoded().as_bytes());
    key
}

/// A column's mask, as stored.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ColumnMask {
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) function: MaskFunction,
}

/// Masks `table.column` with `function`, replacing its mask.
pub(crate) fn set_mask(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    column: &str,
    function: &MaskFunction,
) -> SqlResult<()> {
    let mut record = vec![RECORD_VERSION];
    record.extend_from_slice(function.text().as_bytes());
    writer.put(&mask_key(table, column), &record)
}

/// Removes the mask of `table.column`; whether there was one.
pub(crate) fn drop_mask(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    column: &str,
) -> SqlResult<bool> {
    writer.delete(&mask_key(table, column))
}

/// Every `UNMASK` granted, as the role and what it reaches.
pub(crate) fn every_unmask_grant(
    reader: &dyn KeyValueRead,
) -> SqlResult<BTreeSet<(String, UnmaskScope)>> {
    let start = space(UNMASK_RECORDS);
    let mut grants = BTreeSet::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, _| {
            let named = String::from_utf8_lossy(&key[start.len()..]);
            let at = named.find('\0').unwrap_or(named.len());
            let (role, scope) = named.split_at(at);
            let scope = UnmaskScope::decoded(scope)
                .ok_or_else(|| crate::encoding::corrupt("UNMASK grant"))?;
            grants.insert((role.to_owned(), scope));
            Ok(true)
        },
    )?;
    Ok(grants)
}

/// Every mask of every table.
pub(crate) fn every_mask(reader: &dyn KeyValueRead) -> SqlResult<Vec<ColumnMask>> {
    let start = space(MASK_RECORDS);
    let end = prefix_end(&start);
    let mut masks = Vec::new();
    let mut failure = None;
    reader.scan(&start, &end, ScanDirection::Forward, &mut |key, value| {
        let named = &key[start.len()..];
        let parsed = named.iter().rposition(|byte| *byte == 0).and_then(|at| {
            let table = std::str::from_utf8(&named[..at]).ok()?;
            let column = std::str::from_utf8(&named[at + 1..]).ok()?;
            let text = std::str::from_utf8(value.strip_prefix(&[RECORD_VERSION])?).ok()?;
            Some((table.to_owned(), column.to_owned(), text.to_owned()))
        });
        match parsed {
            Some((table, column, text)) => match MaskFunction::parse(&text) {
                Ok(function) => masks.push(ColumnMask {
                    table,
                    column,
                    function,
                }),
                Err(error) => failure = Some(error),
            },
            None => failure = Some(crate::encoding::corrupt("column mask")),
        }
        Ok(failure.is_none())
    })?;
    match failure {
        Some(error) => Err(error),
        None => Ok(masks),
    }
}

/// Removes the mask and the redaction of a column that is dropped.
pub(crate) fn forget_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    column: &str,
) -> SqlResult<()> {
    writer.delete(&mask_key(table, column))?;
    crate::redaction::change_column(writer, table, column, None)
}

/// Removes every mask of `table`, when the table goes.
pub(crate) fn forget_table(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    crate::redaction::drop_policy(writer, table)?;
    let mut start = space(MASK_RECORDS);
    start.extend_from_slice(table.as_bytes());
    start.push(0);
    let end = prefix_end(&start);
    let mut keys = Vec::new();
    writer.scan(&start, &end, ScanDirection::Forward, &mut |key, _| {
        keys.push(key.to_vec());
        Ok(true)
    })?;
    for key in keys {
        writer.delete(&key)?;
    }
    Ok(())
}

/// Moves the masks of table `from` to its new name `to`.
pub(crate) fn move_table(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    if from == to {
        return Ok(());
    }
    crate::redaction::move_table(writer, from, to)?;
    let mut start = space(MASK_RECORDS);
    start.extend_from_slice(from.as_bytes());
    start.push(0);
    let end = prefix_end(&start);
    let mut moved = Vec::new();
    writer.scan(&start, &end, ScanDirection::Forward, &mut |key, value| {
        moved.push((key.to_vec(), value.to_vec()));
        Ok(true)
    })?;
    for (key, value) in moved {
        let column = std::str::from_utf8(&key[start.len()..])
            .map_err(|_| crate::encoding::corrupt("column mask"))?;
        writer.put(&mask_key(to, column), &value)?;
        writer.delete(&key)?;
    }
    Ok(())
}

/// Moves the mask of `table.from` to the column's new name `to`.
pub(crate) fn rename_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    let old = mask_key(table, from);
    if let Some(value) = writer.get(&old)? {
        writer.put(&mask_key(table, to), &value)?;
        writer.delete(&old)?;
    }
    crate::redaction::change_column(writer, table, from, Some(to))
}

/// Lets `role` read the masked columns `scope` reaches as they are.
pub(crate) fn grant_unmask(
    writer: &mut dyn KeyValueWrite,
    role: &str,
    scope: &UnmaskScope,
) -> SqlResult<()> {
    writer.put(&unmask_key(role, scope), &[RECORD_VERSION])
}

/// Takes `UNMASK` on `scope` from `role`; whether it held it.
pub(crate) fn revoke_unmask(
    writer: &mut dyn KeyValueWrite,
    role: &str,
    scope: &UnmaskScope,
) -> SqlResult<bool> {
    writer.delete(&unmask_key(role, scope))
}

/// The columns the session's role sees masked, and how.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RoleMasks {
    columns: HashMap<String, HashMap<String, MaskFunction>>,
}

impl RoleMasks {
    /// The masks that apply to the session: none for a superuser, on a table one of its roles
    /// owns, or on a column one of them holds `UNMASK` for. An Oracle redaction policy applies
    /// when its expression holds, and wins over a mask of the same column.
    pub(crate) fn for_role(
        reader: &dyn KeyValueRead,
        settings: &Settings,
    ) -> SqlResult<Option<Self>> {
        let Some(role) = settings.checked_role.as_deref() else {
            return Ok(None);
        };
        let masks = every_mask(reader)?;
        let policies = crate::redaction::every_policy(reader)?;
        if masks.is_empty() && policies.is_empty() {
            return Ok(None);
        }
        let held = crate::roles::role_closure(reader, role)?;
        let grants: Vec<UnmaskScope> = every_unmask_grant(reader)?
            .into_iter()
            .filter(|(role, _)| held.contains(role))
            .map(|(_, scope)| scope)
            .collect();
        let owned = |table: &str| -> SqlResult<bool> {
            Ok(crate::roles::owner_of(reader, table)?.is_some_and(|owner| held.contains(&owner)))
        };
        let mut found = Self::default();
        for mask in masks {
            if !owned(&mask.table)? {
                found.add(&grants, &mask.table, &mask.column, mask.function);
            }
        }
        for policy in policies {
            if policy.enabled
                && !owned(&policy.table)?
                && crate::redaction::applies(&policy, settings)?
            {
                for column in policy.columns {
                    let function = MaskFunction::Redacted(column.redaction);
                    found.add(&grants, &policy.table, &column.name, function);
                }
            }
        }
        Ok((!found.columns.is_empty()).then_some(found))
    }

    fn add(&mut self, grants: &[UnmaskScope], table: &str, column: &str, function: MaskFunction) {
        if grants.iter().any(|scope| scope.reaches(table, column)) {
            return;
        }
        self.columns
            .entry(table.to_owned())
            .or_default()
            .insert(column.to_ascii_lowercase(), function);
    }

    /// How `table.column` is masked, when it is.
    pub(crate) fn of(&self, table: &str, column: &str) -> Option<&MaskFunction> {
        self.columns.get(table)?.get(&column.to_ascii_lowercase())
    }

    pub(crate) fn hides_some_of(&self, table: &str) -> bool {
        self.columns.contains_key(table)
    }

    /// How many columns are masked.
    pub(crate) fn len(&self) -> usize {
        self.columns.values().map(HashMap::len).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::{MaskFunction, partial_mask};
    use crate::types::Value;

    #[test]
    fn the_mask_functions_hide_values_as_sql_server_does() {
        let email = MaskFunction::parse("email()").unwrap();
        assert_eq!(
            email.apply(&Value::Text("ada@example.com".to_owned())),
            Value::Text("aXXX@XXXX.com".to_owned())
        );
        let default = MaskFunction::parse(" default() ").unwrap();
        assert_eq!(
            default.apply(&Value::Text("swordfish".to_owned())),
            Value::Text("xxxx".to_owned())
        );
        assert_eq!(
            default.apply(&Value::Text("ab".to_owned())),
            Value::Text("xx".to_owned())
        );
        assert_eq!(default.apply(&Value::Integer(42)), Value::Integer(0));
        assert_eq!(default.apply(&Value::Null), Value::Null);
        let partial = MaskFunction::parse("partial(1, \"XXX-XX-\", 4)").unwrap();
        assert_eq!(
            partial.apply(&Value::Text("555-12-3456".to_owned())),
            Value::Text("5XXX-XX-3456".to_owned())
        );
        assert_eq!(partial_mask("abc", 2, "**", 2), "**");
        let random = MaskFunction::parse("random(1, 12)").unwrap();
        let Value::Integer(drawn) = random.apply(&Value::Integer(500)) else {
            panic!("an integer");
        };
        assert!((1..=12).contains(&drawn));
        assert_eq!(random.text(), "random(1, 12)");
        let year = MaskFunction::parse("datetime(\"Y\")").unwrap();
        let day = |year, month, day| crate::datetime::days_from_civil(year, month, day) as i32;
        assert_eq!(
            year.apply(&Value::Date(day(1987, 5, 20))),
            Value::Date(day(2000, 5, 20))
        );
        assert_eq!(MaskFunction::parse(&year.text()).unwrap(), year);
        for wrong in [
            "mask()",
            "random(5, 1)",
            "partial(1, XXX, 2)",
            "email",
            "default(1)",
        ] {
            assert!(MaskFunction::parse(wrong).is_err(), "{wrong}");
        }
    }
}
