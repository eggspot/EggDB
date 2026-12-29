use crate::collations::TextOrder;
use crate::types::Value;

/// The type affinity of a column whose rows may hold values of different storage classes, as
/// SQLite's datatype documentation defines it: what a value is turned into when it is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypeAffinity {
    /// `TEXT`: a number is stored as its text; text and blobs are kept.
    Text,
    /// `NUMERIC`: text that is a well-formed number is stored as an integer or a real, and a
    /// real that is a whole number as an integer; other text and blobs are kept.
    Numeric,
    /// `REAL`: as `NUMERIC`, except that every number is stored as a real.
    Real,
    /// `BLOB` (and a column without a declared type): every value is kept in its class.
    Blob,
    /// `INTEGER` (any declared type naming `INT`, but an `INTEGER PRIMARY KEY`, which is the row
    /// id): stores as `NUMERIC` does (D1346).
    Integer,
    /// `TEXT` declared `COLLATE NOCASE`.
    TextNoCase,
    /// `TEXT` declared `COLLATE RTRIM`.
    TextRtrim,
    /// `BLOB`, or no declared type, declared `COLLATE NOCASE`.
    BlobNoCase,
    /// `BLOB`, or no declared type, declared `COLLATE RTRIM`.
    BlobRtrim,
    /// `TEXT` declared with a collating sequence of the application's.
    TextOwn(u16),
    /// `BLOB`, or no declared type, declared with a collating sequence of the application's.
    BlobOwn(u16),
}

const LARGEST_WHOLE_REAL: f64 = 9_223_372_036_854_775_808.0;

impl TypeAffinity {
    pub(crate) const ALL: [Self; 9] = [
        Self::Text,
        Self::Numeric,
        Self::Real,
        Self::Blob,
        Self::Integer,
        Self::TextNoCase,
        Self::TextRtrim,
        Self::BlobNoCase,
        Self::BlobRtrim,
    ];

    pub(crate) const TEXT_OWN_CODE: u8 = 10;
    pub(crate) const BLOB_OWN_CODE: u8 = 11;

    /// The affinity with this code and the application's collating sequence of this number.
    pub(crate) fn own(code: u8, number: u16) -> Option<Self> {
        match code {
            Self::TEXT_OWN_CODE => Some(Self::TextOwn(number)),
            Self::BLOB_OWN_CODE => Some(Self::BlobOwn(number)),
            _ => None,
        }
    }

    /// The affinity without its collation.
    pub(crate) fn plain(self) -> Self {
        match self {
            Self::TextNoCase | Self::TextRtrim | Self::TextOwn(_) => Self::Text,
            Self::BlobNoCase | Self::BlobRtrim | Self::BlobOwn(_) => Self::Blob,
            other => other,
        }
    }

    /// How the column's text compares, when it was declared with a collation.
    pub(crate) fn text_order(self) -> Option<TextOrder> {
        match self {
            Self::TextNoCase | Self::BlobNoCase => Some(TextOrder::NoCase),
            Self::TextRtrim | Self::BlobRtrim => Some(TextOrder::Rtrim),
            Self::TextOwn(number) | Self::BlobOwn(number) => Some(TextOrder::Application(number)),
            _ => None,
        }
    }

    /// The affinity with a collation; a numeric one, whose text is what is not a number, keeps
    /// comparing it byte by byte.
    pub(crate) fn ordered_by(self, order: TextOrder) -> Self {
        match (self.plain(), order) {
            (Self::Text, TextOrder::NoCase) => Self::TextNoCase,
            (Self::Text, TextOrder::Rtrim) => Self::TextRtrim,
            (Self::Blob, TextOrder::NoCase) => Self::BlobNoCase,
            (Self::Blob, TextOrder::Rtrim) => Self::BlobRtrim,
            (Self::Text, TextOrder::Application(number)) => Self::TextOwn(number),
            (Self::Blob, TextOrder::Application(number)) => Self::BlobOwn(number),
            (plain, _) => plain,
        }
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Text => 1,
            Self::Numeric => 2,
            Self::Real => 3,
            Self::Blob => 4,
            Self::Integer => 5,
            Self::TextNoCase => 6,
            Self::TextRtrim => 7,
            Self::BlobNoCase => 8,
            Self::BlobRtrim => 9,
            Self::TextOwn(_) => Self::TEXT_OWN_CODE,
            Self::BlobOwn(_) => Self::BLOB_OWN_CODE,
        }
    }

    pub(crate) fn of_code(code: u8) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|affinity| affinity.code() == code)
    }

    pub(crate) fn sqlite_name(self) -> &'static str {
        match self.plain() {
            Self::Text => "TEXT",
            Self::Numeric => "NUMERIC",
            Self::Real => "REAL",
            Self::Integer => "INTEGER",
            _ => "BLOB",
        }
    }

    pub(crate) fn type_name(self) -> &'static str {
        match self.plain() {
            Self::Text => "text",
            Self::Numeric => "numeric",
            Self::Real => "real",
            Self::Integer => "integer",
            _ => "blob",
        }
    }

    pub(crate) fn stored(self, value: Value) -> Value {
        let value = crate::collations::without_order(value);
        match self.plain() {
            Self::Text => as_text(value),
            Self::Numeric | Self::Integer => as_number(value),
            Self::Real => match as_number(value) {
                Value::BigInt(number) => Value::Double(number as f64),
                other => other,
            },
            _ => value,
        }
    }
}

fn as_text(value: Value) -> Value {
    match value {
        Value::BigInt(number) => Value::Text(number.to_string()),
        Value::Double(number) => {
            crate::sqlite_functions::real_text(number).map_or(Value::Null, Value::Text)
        }
        other => other,
    }
}

fn as_number(value: Value) -> Value {
    match value {
        Value::Text(text) => match number_of_text(&text) {
            Some(number) => whole_when_exact(number),
            None => Value::Text(text),
        },
        Value::Double(number) => whole_when_exact(Value::Double(number)),
        other => other,
    }
}

fn whole_when_exact(value: Value) -> Value {
    match value {
        Value::Double(number)
            if number.fract() == 0.0
                && (-LARGEST_WHOLE_REAL..LARGEST_WHOLE_REAL).contains(&number) =>
        {
            Value::BigInt(number as i64)
        }
        other => other,
    }
}

pub(crate) fn number_of_text(text: &str) -> Option<Value> {
    let literal = text.trim_matches(|character: char| character.is_ascii_whitespace());
    let unsigned = literal
        .strip_prefix(['+', '-'])
        .unwrap_or(literal)
        .as_bytes();
    let digits_before = unsigned
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let mut at = digits_before;
    let mut digits_after = 0;
    if unsigned.get(at) == Some(&b'.') {
        at += 1;
        digits_after = unsigned
            .get(at..)
            .unwrap_or(&[])
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        at += digits_after;
    }
    if digits_before + digits_after == 0 {
        return None;
    }
    let mut has_exponent = false;
    if matches!(unsigned.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(unsigned.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent_digits = unsigned
            .get(at..)
            .unwrap_or(&[])
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if exponent_digits == 0 {
            return None;
        }
        at += exponent_digits;
        has_exponent = true;
    }
    if at != unsigned.len() {
        return None;
    }
    let is_integer = !has_exponent && digits_before == at;
    if is_integer && let Ok(number) = literal.parse::<i64>() {
        return Some(Value::BigInt(number));
    }
    literal
        .parse::<f64>()
        .ok()
        .filter(|number| !number.is_nan())
        .map(Value::Double)
}

/// The part of a text that starts it and is a number, `0` when it starts with none.
fn leading_number(text: &str, whole_only: bool) -> Value {
    let text = text.trim_start();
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
    if !whole_only {
        let mut decimals = 0;
        if bytes.get(end) == Some(&b'.') {
            decimals = digits(end + 1);
            if whole + decimals > 0 {
                end += 1 + decimals;
            }
        }
        if whole + decimals > 0 && matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent = digits(end + 1 + sign);
            if exponent > 0 {
                end += 1 + sign + exponent;
            }
        }
    }
    let written = &text[..end];
    if whole_only && whole > 0 {
        let beyond = if written.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        };
        return Value::BigInt(written.parse().unwrap_or(beyond));
    }
    number_of_text(written).unwrap_or(Value::BigInt(0))
}

fn bytes_as_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `CAST` as SQLite does it: any value becomes one of the class asked for, text by the number
/// it starts with. `name` is the function a cast is written as inside the engine.
pub(crate) fn cast_to(name: &str, value: &Value) -> Value {
    let value = crate::types::storage_class_value(crate::collations::without_order(value.clone()));
    if value.is_null() {
        return Value::Null;
    }
    let text = |value: &Value| match value {
        Value::Bytea(bytes) => bytes_as_text(bytes),
        Value::Double(number) => crate::sqlite_functions::real_text(*number).unwrap_or_default(),
        other => other.to_text().unwrap_or_default(),
    };
    match (name, value) {
        ("sqlite_cast_text", value) => Value::Text(text(&value)),
        ("sqlite_cast_blob", Value::Bytea(bytes)) => Value::Bytea(bytes),
        ("sqlite_cast_blob", value) => Value::Bytea(text(&value).into_bytes()),
        ("sqlite_cast_integer", Value::Double(number)) => Value::BigInt(number as i64),
        ("sqlite_cast_integer", Value::BigInt(number)) => Value::BigInt(number),
        ("sqlite_cast_integer", value) => leading_number(&text(&value), true),
        ("sqlite_cast_real", Value::BigInt(number)) => Value::Double(number as f64),
        ("sqlite_cast_real", Value::Double(number)) => Value::Double(number),
        ("sqlite_cast_real", value) => match leading_number(&text(&value), false) {
            Value::BigInt(number) => Value::Double(number as f64),
            other => other,
        },
        (_, value @ (Value::BigInt(_) | Value::Double(_))) => value,
        (_, value) => whole_when_exact(leading_number(&text(&value), false)),
    }
}

/// The affinity a cast gives, by the function it is written as.
pub(crate) fn affinity_of_cast(name: &str) -> Option<TypeAffinity> {
    Some(match name {
        "sqlite_cast_integer" => TypeAffinity::Integer,
        "sqlite_cast_real" => TypeAffinity::Real,
        "sqlite_cast_numeric" => TypeAffinity::Numeric,
        "sqlite_cast_text" => TypeAffinity::Text,
        "sqlite_cast_blob" => TypeAffinity::Blob,
        _ => return None,
    })
}

fn is_number(affinity: Option<TypeAffinity>) -> bool {
    matches!(
        affinity,
        Some(TypeAffinity::Integer | TypeAffinity::Real | TypeAffinity::Numeric)
    )
}

/// The two sides of a comparison as SQLite compares them: beside a side with a number's
/// affinity, text that is a number counts as that number, and beside a side with `TEXT`
/// affinity a value of no affinity counts as its text.
pub(crate) fn compared(
    left: (Value, Option<TypeAffinity>),
    right: (Value, Option<TypeAffinity>),
) -> (Value, Value) {
    let plain = |affinity: Option<TypeAffinity>| {
        affinity
            .map(TypeAffinity::plain)
            .filter(|affinity| *affinity != TypeAffinity::Blob)
    };
    let (left, left_affinity) = (left.0, plain(left.1));
    let (right, right_affinity) = (right.0, plain(right.1));
    let numbered = |value: Value| match crate::collations::collated_of(&value) {
        Some(collated) => number_of_text(&collated.text).unwrap_or(value),
        None => match &value {
            Value::Text(text) => number_of_text(text).unwrap_or(value),
            _ => value,
        },
    };
    let (left_text, right_text) = (
        left_affinity == Some(TypeAffinity::Text),
        right_affinity == Some(TypeAffinity::Text),
    );
    if is_number(left_affinity) && !is_number(right_affinity) {
        return (left, numbered(right));
    }
    if is_number(right_affinity) && !is_number(left_affinity) {
        return (numbered(left), right);
    }
    if left_text && right_affinity.is_none() {
        return (left, as_text(crate::types::storage_class_value(right)));
    }
    if right_text && left_affinity.is_none() {
        return (as_text(crate::types::storage_class_value(left)), right);
    }
    (left, right)
}

#[cfg(test)]
mod tests {
    use super::{TypeAffinity, cast_to, compared, number_of_text};
    use crate::collations::TextOrder;
    use crate::types::Value;

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    #[test]
    fn codes_name_every_affinity_once() {
        for affinity in TypeAffinity::ALL {
            assert_eq!(TypeAffinity::of_code(affinity.code()), Some(affinity));
        }
        assert_eq!(TypeAffinity::of_code(0), None);
        assert_eq!(TypeAffinity::of_code(10), None);
        assert_eq!(TypeAffinity::of_code(0xFF), None);
    }

    #[test]
    fn a_collation_changes_how_text_compares_and_nothing_else() {
        let folded = TypeAffinity::Text.ordered_by(TextOrder::NoCase);
        assert_eq!(folded, TypeAffinity::TextNoCase);
        assert_eq!(folded.plain(), TypeAffinity::Text);
        assert_eq!(folded.sqlite_name(), "TEXT");
        assert_eq!(folded.stored(Value::BigInt(7)), text("7"));
        assert_eq!(folded.text_order(), Some(TextOrder::NoCase));
        assert_eq!(
            TypeAffinity::Integer.ordered_by(TextOrder::Rtrim),
            TypeAffinity::Integer
        );
        assert_eq!(
            TypeAffinity::Blob.ordered_by(TextOrder::Rtrim).type_name(),
            "blob"
        );
    }

    #[test]
    fn well_formed_numbers_are_read_and_the_rest_is_not() {
        assert_eq!(number_of_text("42"), Some(Value::BigInt(42)));
        assert_eq!(number_of_text(" -7 "), Some(Value::BigInt(-7)));
        assert_eq!(number_of_text("+3"), Some(Value::BigInt(3)));
        assert_eq!(number_of_text("2.5"), Some(Value::Double(2.5)));
        assert_eq!(number_of_text(".5"), Some(Value::Double(0.5)));
        assert_eq!(number_of_text("5."), Some(Value::Double(5.0)));
        assert_eq!(number_of_text("3.0e+5"), Some(Value::Double(300_000.0)));
        assert_eq!(
            number_of_text("9223372036854775808"),
            Some(Value::Double(9_223_372_036_854_775_808.0))
        );
        for refused in [
            "", " ", "abc", "0x10", "1e", "1e+", ".", "-", "1.2.3", "12abc", "inf", "NaN", "1_000",
            "--1", "e5",
        ] {
            assert_eq!(number_of_text(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn numeric_affinity_stores_whole_numbers_as_integers() {
        let numeric = TypeAffinity::Numeric;
        assert_eq!(numeric.stored(text("3.0e+5")), Value::BigInt(300_000));
        assert_eq!(numeric.stored(text("7")), Value::BigInt(7));
        assert_eq!(numeric.stored(text("2.5")), Value::Double(2.5));
        assert_eq!(numeric.stored(Value::Double(4.0)), Value::BigInt(4));
        assert_eq!(numeric.stored(Value::Double(-0.0)), Value::BigInt(0));
        assert_eq!(numeric.stored(text("2024-02-29")), text("2024-02-29"));
        assert_eq!(numeric.stored(text("0x10")), text("0x10"));
        assert_eq!(numeric.stored(Value::Bytea(vec![1])), Value::Bytea(vec![1]));
        assert_eq!(numeric.stored(Value::Null), Value::Null);
        assert_eq!(
            numeric.stored(Value::Double(1e300)),
            Value::Double(1e300),
            "a real too large for an integer stays a real"
        );
    }

    #[test]
    fn real_affinity_stores_every_number_as_a_real() {
        let real = TypeAffinity::Real;
        assert_eq!(real.stored(Value::BigInt(7)), Value::Double(7.0));
        assert_eq!(real.stored(text("7")), Value::Double(7.0));
        assert_eq!(real.stored(Value::Double(2.5)), Value::Double(2.5));
        assert_eq!(real.stored(text("seven")), text("seven"));
    }

    #[test]
    fn text_affinity_stores_numbers_as_their_text() {
        let affinity = TypeAffinity::Text;
        assert_eq!(affinity.stored(Value::BigInt(42)), text("42"));
        assert_eq!(affinity.stored(Value::Double(2.0)), text("2.0"));
        assert_eq!(affinity.stored(Value::Double(f64::NAN)), Value::Null);
        assert_eq!(affinity.stored(text("x")), text("x"));
        assert_eq!(
            affinity.stored(Value::Bytea(vec![0])),
            Value::Bytea(vec![0])
        );
    }

    #[test]
    fn a_cast_never_fails_and_reads_the_number_a_text_starts_with() {
        assert_eq!(
            cast_to("sqlite_cast_integer", &text("12.9abc")),
            Value::BigInt(12)
        );
        assert_eq!(
            cast_to("sqlite_cast_integer", &text("abc")),
            Value::BigInt(0)
        );
        assert_eq!(
            cast_to("sqlite_cast_integer", &Value::Double(-1.9)),
            Value::BigInt(-1)
        );
        let large = cast_to("sqlite_cast_integer", &text("99999999999999999999"));
        assert_eq!(large, Value::BigInt(i64::MAX));
        assert_eq!(
            cast_to("sqlite_cast_real", &text(" 1.5e2x")),
            Value::Double(150.0)
        );
        assert_eq!(
            cast_to("sqlite_cast_numeric", &text("3.0")),
            Value::BigInt(3)
        );
        assert_eq!(
            cast_to("sqlite_cast_numeric", &Value::Double(3.0)),
            Value::Double(3.0)
        );
        assert_eq!(
            cast_to("sqlite_cast_text", &Value::Double(1.0)),
            text("1.0")
        );
        assert_eq!(
            cast_to("sqlite_cast_blob", &Value::BigInt(7)),
            Value::Bytea(vec![b'7'])
        );
        assert_eq!(cast_to("sqlite_cast_text", &Value::Null), Value::Null);
    }

    #[test]
    fn sides_of_a_comparison_take_each_others_affinity() {
        let whole = Some(TypeAffinity::Integer);
        let letters = Some(TypeAffinity::Text);
        let five = || (Value::BigInt(5), None);
        assert_eq!(
            compared((text("5"), letters), five()),
            (text("5"), text("5"))
        );
        assert_eq!(
            compared((Value::BigInt(5), whole), (text("5"), None)).1,
            Value::BigInt(5)
        );
        assert_eq!(
            compared((Value::BigInt(5), whole), (text("x"), None)).1,
            text("x")
        );
        assert_eq!(
            compared((text("7"), letters), (Value::BigInt(7), whole)).0,
            Value::BigInt(7)
        );
        assert_eq!(
            compared((text("5"), None), five()),
            (text("5"), Value::BigInt(5))
        );
        let blob = Some(TypeAffinity::Blob);
        assert_eq!(
            compared((text("5"), blob), five()),
            (text("5"), Value::BigInt(5))
        );
    }

    #[test]
    fn blob_affinity_keeps_every_value() {
        for value in [
            Value::BigInt(1),
            Value::Double(1.0),
            text("1"),
            Value::Bytea(vec![]),
        ] {
            assert_eq!(TypeAffinity::Blob.stored(value.clone()), value);
        }
    }
}
