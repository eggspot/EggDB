//! Oracle's data redaction (`DBMS_REDACT`): one policy per table with a function for each column
//! and the condition under which it applies, kept beside SQL Server's column masks and applied by
//! the same output rewrite.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::masking::COLUMN_MASK_SPACE;
use crate::numeric::Numeric;
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;

const POLICY_RECORDS: u8 = 3;
const FULL_VALUE_RECORD: u8 = 4;
const RECORD_VERSION: u8 = 1;
const FIELD_END: char = '\u{1}';
const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SECOND;

/// The type a `DBMS_REDACT` column has in the catalogs, and the constant that names it.
pub(crate) const FUNCTION_TYPES: [(&str, i64, &str); 6] = [
    ("NONE", 0, "NO REDACTION"),
    ("FULL", 1, "FULL REDACTION"),
    ("PARTIAL", 2, "PARTIAL REDACTION"),
    ("RANDOM", 4, "RANDOM REDACTION"),
    ("REGEXP", 5, "REGEXP REDACTION"),
    ("NULLIFY", 6, "NULLIFY REDACTION"),
];

/// How one column is redacted.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Redaction {
    None,
    Full(FullValues),
    /// The parameters as written, such as `VVVFVVFVVVV,VVV-VV-VVVV,X,1,5`, `9,1,5` or `m1d1Y`.
    Partial(String),
    Random,
    Regexp {
        pattern: String,
        replacement: String,
        position: i64,
        occurrence: i64,
        options: String,
    },
    Nullify,
}

/// What full redaction shows instead of a value of each kind.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FullValues {
    pub(crate) number: String,
    pub(crate) text: String,
    pub(crate) moment: i64,
}

impl Default for FullValues {
    fn default() -> Self {
        Self {
            number: "0".to_owned(),
            text: " ".to_owned(),
            moment: crate::datetime::days_from_civil(2001, 1, 1) * MICROS_PER_DAY,
        }
    }
}

fn corrupt() -> SqlError {
    crate::encoding::corrupt("redaction policy")
}

impl Redaction {
    /// The type's name in `REDACTION_COLUMNS`.
    pub(crate) fn type_name(&self) -> &'static str {
        let code = match self {
            Self::None => 0,
            Self::Full(_) => 1,
            Self::Partial(_) => 2,
            Self::Random => 4,
            Self::Regexp { .. } => 5,
            Self::Nullify => 6,
        };
        FUNCTION_TYPES
            .iter()
            .find(|(_, known, _)| *known == code)
            .map_or("", |(_, _, shown)| shown)
    }

    /// The function as one line of text that [`Self::from_text`] reads back.
    pub(crate) fn text(&self) -> String {
        let fields: Vec<String> = match self {
            Self::None => vec!["none".to_owned()],
            Self::Full(values) => vec![
                "full".to_owned(),
                values.number.clone(),
                values.text.clone(),
                values.moment.to_string(),
            ],
            Self::Partial(parameters) => vec!["partial".to_owned(), parameters.clone()],
            Self::Random => vec!["random".to_owned()],
            Self::Regexp {
                pattern,
                replacement,
                position,
                occurrence,
                options,
            } => vec![
                "regexp".to_owned(),
                pattern.clone(),
                replacement.clone(),
                position.to_string(),
                occurrence.to_string(),
                options.clone(),
            ],
            Self::Nullify => vec!["nullify".to_owned()],
        };
        fields.join(&FIELD_END.to_string())
    }

    pub(crate) fn from_text(text: &str) -> SqlResult<Self> {
        let fields: Vec<&str> = text.split(FIELD_END).collect();
        Ok(match fields.as_slice() {
            ["none"] => Self::None,
            ["full", number, shown, moment] => Self::Full(FullValues {
                number: (*number).to_owned(),
                text: (*shown).to_owned(),
                moment: moment.parse().map_err(|_| corrupt())?,
            }),
            ["partial", parameters] => Self::Partial((*parameters).to_owned()),
            ["random"] => Self::Random,
            [
                "regexp",
                pattern,
                replacement,
                position,
                occurrence,
                options,
            ] => Self::Regexp {
                pattern: (*pattern).to_owned(),
                replacement: (*replacement).to_owned(),
                position: position.parse().map_err(|_| corrupt())?,
                occurrence: occurrence.parse().map_err(|_| corrupt())?,
                options: (*options).to_owned(),
            },
            ["nullify"] => Self::Nullify,
            _ => return Err(corrupt()),
        })
    }

    /// `value` as a role the policy redacts it for sees it; NULL stays NULL. A value a partial or
    /// regular expression redaction does not fit is redacted in full, as Oracle does when a
    /// pattern does not match.
    pub(crate) fn apply(&self, value: &Value) -> Value {
        let in_full = || full(value, &FullValues::default());
        match (self, value) {
            (_, Value::Null) | (Self::Nullify, _) => Value::Null,
            (Self::None, _) => value.clone(),
            (Self::Full(values), _) => full(value, values),
            (Self::Random, _) => random(value),
            (Self::Partial(parameters), _) => partial(value, parameters).unwrap_or_else(in_full),
            (Self::Regexp { .. }, _) => self.replaced(value).unwrap_or_else(in_full),
        }
    }

    fn replaced(&self, value: &Value) -> Option<Value> {
        let Self::Regexp {
            pattern,
            replacement,
            position,
            occurrence,
            options,
        } = self
        else {
            return None;
        };
        let text = character_text(value)?;
        let arguments = [
            Value::Text(text.to_owned()),
            Value::Text(pattern.clone()),
            Value::Text(replacement.clone()),
            Value::Integer(i32::try_from(*position).ok()?),
            Value::Integer(i32::try_from(*occurrence).ok()?),
            Value::Text(options.clone()),
        ];
        let matches = crate::oracle_regexp::call("regexp_replace", &arguments).ok()?;
        let changed = matches.to_text()?;
        (changed != text).then(|| like_text(value, changed))
    }
}

fn character_text(value: &Value) -> Option<&str> {
    match value {
        Value::Text(text) | Value::Bpchar(text) => Some(text),
        _ => None,
    }
}

fn like_text(value: &Value, text: String) -> Value {
    match value {
        Value::Bpchar(_) => Value::Bpchar(text),
        _ => Value::Text(text),
    }
}

fn like_number(value: &Value, text: &str) -> Option<Value> {
    Some(match value {
        Value::SmallInt(_) => Value::SmallInt(text.parse().ok()?),
        Value::Integer(_) => Value::Integer(text.parse().ok()?),
        Value::BigInt(_) => Value::BigInt(text.parse().ok()?),
        Value::Real(_) => Value::Real(text.parse().ok()?),
        Value::Double(_) => Value::Double(text.parse().ok()?),
        Value::Numeric(_) => Value::Numeric(Numeric::parse(text).ok()?),
        _ => return None,
    })
}

fn full(value: &Value, values: &FullValues) -> Value {
    if character_text(value).is_some() {
        return like_text(value, values.text.clone());
    }
    match value {
        Value::Date(_) => {
            i32::try_from(values.moment.div_euclid(MICROS_PER_DAY)).map_or(Value::Null, Value::Date)
        }
        Value::Timestamp(_) => Value::Timestamp(values.moment),
        Value::TimestampTz(_) => Value::TimestampTz(values.moment),
        Value::Bytea(_) => Value::Bytea(Vec::new()),
        number => like_number(number, &values.number).unwrap_or(Value::Null),
    }
}

fn random_below(bound: i64) -> i64 {
    let fraction = crate::math_functions::random_double().unwrap_or(0.0);
    ((bound as f64 * fraction) as i64).clamp(0, (bound - 1).max(0))
}

fn random(value: &Value) -> Value {
    if let Some(text) = character_text(value) {
        let drawn = text
            .chars()
            .map(|_| char::from(b'!' + u8::try_from(random_below(94)).unwrap_or(0)))
            .collect();
        return like_text(value, drawn);
    }
    let moment = || {
        let first = crate::datetime::days_from_civil(1950, 1, 1);
        let last = crate::datetime::days_from_civil(2050, 1, 1);
        (first + random_below(last - first)) * MICROS_PER_DAY
    };
    match value {
        Value::Date(_) => {
            i32::try_from(moment().div_euclid(MICROS_PER_DAY)).map_or(Value::Null, Value::Date)
        }
        Value::Timestamp(_) => Value::Timestamp(moment()),
        Value::TimestampTz(_) => Value::TimestampTz(moment()),
        Value::Bytea(bytes) => Value::Bytea(
            bytes
                .iter()
                .map(|_| u8::try_from(random_below(256)).unwrap_or(0))
                .collect(),
        ),
        number => {
            let digits: String = number
                .to_text()
                .unwrap_or_default()
                .chars()
                .map(|character| match character.is_ascii_digit() {
                    true => char::from(b'0' + u8::try_from(random_below(10)).unwrap_or(0)),
                    false => character,
                })
                .collect();
            like_number(number, &digits)
                .or_else(|| like_number(number, "0"))
                .unwrap_or(Value::Null)
        }
    }
}

fn partial(value: &Value, parameters: &str) -> Option<Value> {
    match value {
        Value::Text(text) | Value::Bpchar(text) => {
            partial_text(text, parameters).map(|shown| like_text(value, shown))
        }
        Value::Date(days) => {
            let moment = partial_moment(i64::from(*days) * MICROS_PER_DAY, parameters)?;
            i32::try_from(moment.div_euclid(MICROS_PER_DAY))
                .ok()
                .map(Value::Date)
        }
        Value::Timestamp(micros) => partial_moment(*micros, parameters).map(Value::Timestamp),
        Value::TimestampTz(micros) => partial_moment(*micros, parameters).map(Value::TimestampTz),
        number => like_number(number, &partial_number(&number.to_text()?, parameters)?),
    }
}

/// `VVVFVVFVVVV,VVV-VV-VVVV,X,1,5`: which characters of the value count (`V`) and which format it
/// (`F`), how the result is written, the mask, and the first and last counted character it covers.
fn partial_text(text: &str, parameters: &str) -> Option<String> {
    let mut parts = parameters.split(',');
    let (input, output, mask) = (parts.next()?, parts.next()?, parts.next()?);
    let mask = mask.chars().next()?;
    let first: usize = parts.next()?.trim().parse().ok()?;
    let last: usize = parts.next()?.trim().parse().ok()?;
    let counted: Vec<char> = text
        .chars()
        .zip(input.chars())
        .filter(|(_, kind)| *kind == 'V')
        .map(|(character, _)| character)
        .enumerate()
        .map(|(at, character)| match (first..=last).contains(&(at + 1)) {
            true => mask,
            false => character,
        })
        .collect();
    let mut counted = counted.into_iter().peekable();
    let mut shown = String::new();
    for character in output.chars() {
        counted.peek()?;
        match character {
            'V' => shown.extend(counted.next()),
            other => shown.push(other),
        }
        if counted.peek().is_none() {
            break;
        }
    }
    Some(shown)
}

/// `9,1,5`: the digit that covers the first to the fifth digit.
fn partial_number(text: &str, parameters: &str) -> Option<String> {
    let mut parts = parameters.split(',').map(str::trim);
    let mask = parts.next()?.chars().next().filter(char::is_ascii_digit)?;
    let first: usize = parts.next()?.parse().ok()?;
    let last: usize = parts.next()?.parse().ok()?;
    let mut digit = 0;
    Some(
        text.chars()
            .map(|character| {
                if !character.is_ascii_digit() {
                    return character;
                }
                digit += 1;
                match (first..=last).contains(&digit) {
                    true => mask,
                    false => character,
                }
            })
            .collect(),
    )
}

/// `m12DY` and the like: month, day, year, hour, minute and second in this order, each kept when
/// its letter is a capital and replaced by the number after it when it is not.
fn partial_moment(micros: i64, parameters: &str) -> Option<i64> {
    let days = micros.div_euclid(MICROS_PER_DAY);
    let seconds = micros.rem_euclid(MICROS_PER_DAY) / MICROS_PER_SECOND;
    let (year, month, day) = crate::datetime::civil_from_days(days);
    let mut parts = [
        month,
        day,
        year,
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
    ];
    let letters = ['m', 'd', 'y', 'h', 'm', 's'];
    let mut at = 0;
    let mut written = parameters.trim().chars().peekable();
    while let Some(letter) = written.next() {
        let found = at
            + letters
                .get(at..)?
                .iter()
                .position(|known| *known == letter.to_ascii_lowercase())?;
        let mut digits = String::new();
        while let Some(digit) = written.next_if(char::is_ascii_digit) {
            digits.push(digit);
        }
        if letter.is_ascii_lowercase() {
            *parts.get_mut(found)? = digits.parse().ok()?;
        }
        at = found + 1;
    }
    let [month, day, year, hour, minute, second] = parts;
    let is_real = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && (1..=9999).contains(&year)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..60).contains(&second);
    if !is_real {
        return None;
    }
    let days = crate::datetime::days_from_civil(year, month, day);
    Some(days * MICROS_PER_DAY + (hour * 3600 + minute * 60 + second) * MICROS_PER_SECOND)
}

/// One redacted column of a policy.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RedactedColumn {
    pub(crate) name: String,
    pub(crate) redaction: Redaction,
    pub(crate) description: String,
}

/// The redaction policy of one table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RedactionPolicy {
    pub(crate) table: String,
    pub(crate) name: String,
    /// The condition, in Oracle's dialect, under which the columns are redacted.
    pub(crate) expression: String,
    pub(crate) enabled: bool,
    pub(crate) description: String,
    pub(crate) columns: Vec<RedactedColumn>,
}

fn space(kind: u8) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(COLUMN_MASK_SPACE);
    key.push(kind);
    key
}

fn policy_key(table: &str) -> Vec<u8> {
    let mut key = space(POLICY_RECORDS);
    key.extend_from_slice(table.as_bytes());
    key
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

struct Reading<'a>(&'a [u8]);

impl Reading<'_> {
    fn text(&mut self) -> SqlResult<String> {
        let (length, rest) = self.0.split_first_chunk::<4>().ok_or_else(corrupt)?;
        let length = u32::from_le_bytes(*length) as usize;
        let (text, rest) = rest.split_at_checked(length).ok_or_else(corrupt)?;
        self.0 = rest;
        String::from_utf8(text.to_vec()).map_err(|_| corrupt())
    }
}

pub(crate) fn save(writer: &mut dyn KeyValueWrite, policy: &RedactionPolicy) -> SqlResult<()> {
    let mut record = vec![RECORD_VERSION, u8::from(policy.enabled)];
    put_text(&mut record, &policy.name);
    put_text(&mut record, &policy.expression);
    put_text(&mut record, &policy.description);
    for column in &policy.columns {
        put_text(&mut record, &column.name);
        put_text(&mut record, &column.redaction.text());
        put_text(&mut record, &column.description);
    }
    writer.put(&policy_key(&policy.table), &record)
}

fn decode(table: &str, record: &[u8]) -> SqlResult<RedactionPolicy> {
    let [RECORD_VERSION, enabled, rest @ ..] = record else {
        return Err(corrupt());
    };
    let mut reading = Reading(rest);
    let name = reading.text()?;
    let expression = reading.text()?;
    let description = reading.text()?;
    let mut columns = Vec::new();
    while !reading.0.is_empty() {
        columns.push(RedactedColumn {
            name: reading.text()?,
            redaction: Redaction::from_text(&reading.text()?)?,
            description: reading.text()?,
        });
    }
    Ok(RedactionPolicy {
        table: table.to_owned(),
        name,
        expression,
        enabled: *enabled != 0,
        description,
        columns,
    })
}

pub(crate) fn policy_of(
    reader: &dyn KeyValueRead,
    table: &str,
) -> SqlResult<Option<RedactionPolicy>> {
    reader
        .get(&policy_key(table))?
        .map(|record| decode(table, &record))
        .transpose()
}

pub(crate) fn every_policy(reader: &dyn KeyValueRead) -> SqlResult<Vec<RedactionPolicy>> {
    let start = space(POLICY_RECORDS);
    let mut found = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            let table = String::from_utf8_lossy(key.get(start.len()..).unwrap_or_default());
            found.push(decode(&table, value)?);
            Ok(true)
        },
    )?;
    Ok(found)
}

pub(crate) fn drop_policy(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<bool> {
    writer.delete(&policy_key(table))
}

pub(crate) fn move_table(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    if let Some(record) = writer.get(&policy_key(from))? {
        writer.delete(&policy_key(from))?;
        writer.put(&policy_key(to), &record)?;
    }
    Ok(())
}

/// Renames a redacted column with its table's column, or forgets it when `to` is `None`.
pub(crate) fn change_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    from: &str,
    to: Option<&str>,
) -> SqlResult<()> {
    let Some(mut policy) = policy_of(writer, table)? else {
        return Ok(());
    };
    if !policy.columns.iter().any(|column| column.name == from) {
        return Ok(());
    }
    match to {
        Some(to) => {
            for column in policy
                .columns
                .iter_mut()
                .filter(|column| column.name == from)
            {
                to.clone_into(&mut column.name);
            }
        }
        None => policy.columns.retain(|column| column.name != from),
    }
    save(writer, &policy)
}

/// What full redaction shows, as `UPDATE_FULL_REDACTION_VALUES` last set it.
pub(crate) fn full_values(reader: &dyn KeyValueRead) -> SqlResult<FullValues> {
    match reader.get(&space(FULL_VALUE_RECORD))?.as_deref() {
        Some([RECORD_VERSION, text @ ..]) => {
            let text = std::str::from_utf8(text).map_err(|_| corrupt())?;
            match Redaction::from_text(text)? {
                Redaction::Full(values) => Ok(values),
                _ => Err(corrupt()),
            }
        }
        Some(_) => Err(corrupt()),
        None => Ok(FullValues::default()),
    }
}

pub(crate) fn set_full_values(
    writer: &mut dyn KeyValueWrite,
    values: &FullValues,
) -> SqlResult<()> {
    let mut record = vec![RECORD_VERSION];
    record.extend_from_slice(Redaction::Full(values.clone()).text().as_bytes());
    writer.put(&space(FULL_VALUE_RECORD), &record)
}

/// Whether `policy` redacts for the session: its expression holds. One that cannot be read
/// redacts.
pub(crate) fn applies(policy: &RedactionPolicy, settings: &Settings) -> SqlResult<bool> {
    let text = crate::row_security::oracle_condition(&policy.expression);
    let condition = crate::row_security::condition_expression(&text, settings).map_err(|_| {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "ORA-28094: the expression of redaction policy {} cannot be read",
                policy.name
            ),
        )
        .with_oracle_code(28094)
    })?;
    let evaluator = crate::eval::Evaluator {
        scope: crate::eval::Scope::empty(),
        row: &[],
        correlation: None,
    };
    Ok(!matches!(
        evaluator.eval(&condition, None)?,
        Value::Boolean(false) | Value::Null
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    #[test]
    fn partial_redaction_follows_oracles_formats() {
        let ssn = Redaction::Partial("VVVFVVFVVVV,VVV-VV-VVVV,*,1,5".to_owned());
        assert_eq!(ssn.apply(&text("555-12-3456")), text("***-**-3456"));
        let digits = Redaction::Partial("9,1,5".to_owned());
        assert_eq!(
            digits.apply(&Value::BigInt(987_654_321)),
            Value::BigInt(999_994_321)
        );
        let day = crate::datetime::days_from_civil(2020, 7, 17);
        let shown = crate::datetime::days_from_civil(2020, 12, 17);
        let month = Redaction::Partial("m12DY".to_owned());
        assert_eq!(
            month.apply(&Value::Timestamp(day * MICROS_PER_DAY)),
            Value::Timestamp(shown * MICROS_PER_DAY)
        );
    }

    #[test]
    fn full_and_null_redaction_hide_every_kind_of_value() {
        let full = Redaction::Full(FullValues::default());
        assert_eq!(full.apply(&text("Ada")), text(" "));
        assert_eq!(full.apply(&Value::Integer(9)), Value::Integer(0));
        assert_eq!(full.apply(&Value::Null), Value::Null);
        assert_eq!(Redaction::Nullify.apply(&Value::Integer(9)), Value::Null);
        assert_eq!(Redaction::None.apply(&Value::Integer(9)), Value::Integer(9));
    }

    #[test]
    fn a_pattern_that_does_not_match_redacts_in_full() {
        let email = Redaction::Regexp {
            pattern: "(.+)@(.+\\.[A-Za-z]{2,4})".to_owned(),
            replacement: "xxxx@\\2".to_owned(),
            position: 1,
            occurrence: 0,
            options: "i".to_owned(),
        };
        assert_eq!(
            email.apply(&text("ada@example.com")),
            text("xxxx@example.com")
        );
        assert_eq!(email.apply(&text("no address")), text(" "));
        assert_eq!(Redaction::from_text(&email.text()).unwrap(), email);
    }

    #[test]
    fn hostile_partial_formats_redact_in_full() {
        for parameters in ["", ",,,,", "VVV,VVV,X,9", "m99DY", "9,x,y", "q1"] {
            let wrong = Redaction::Partial(parameters.to_owned());
            assert_eq!(wrong.apply(&text("abc")), text(" "), "{parameters}");
            assert_eq!(
                wrong.apply(&Value::Timestamp(0)),
                full(&Value::Timestamp(0), &FullValues::default())
            );
        }
    }
}
