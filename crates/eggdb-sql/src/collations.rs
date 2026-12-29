//! Linguistic collations (D1345): PostgreSQL's ICU-style names (`"und-x-icu"`, `"en-US-x-icu"`,
//! `"de-DE"`, `"unicode"`, `"sv-SE-x-icu"`, ...) ordered by the Unicode Collation Algorithm, for
//! the languages whose CLDR standard collation is the root one and for those with a tailoring
//! EggDB has (#360: Swedish, Finnish, Danish, Norwegian, Spanish, Turkish, Azerbaijani, Polish,
//! Czech, Slovak, Lithuanian, Hungarian, Croatian, Bosnian, Romanian, Icelandic, Estonian,
//! Latvian, German's phone book order, Chinese by pinyin, strokes or zhuyin, Japanese and
//! Korean). `x COLLATE "de-x-icu"` makes a text value that
//! compares by it; `-u-ks-level1` and `-u-ks-level2` make the ones that ignore accents and case, or case,
//! nondeterministic as PostgreSQL's are. A collation also decides how `upper` and `lower` map
//! the Turkish and Azerbaijani i.

use crate::types::{DefinedValue, Value};
use eggdb_text::{Strength, Tailoring};
use std::cmp::Ordering;

const ROOT_LANGUAGES: [&str; 11] = [
    "und", "root", "unicode", "en", "de", "fr", "it", "pt", "nl", "ru", "id",
];

/// How a collation compares texts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextOrder {
    /// By the Unicode Collation Algorithm.
    Linguistic,
    /// Byte by byte: SQLite's `BINARY`.
    Binary,
    /// With the 26 ASCII letters folded: SQLite's `NOCASE`.
    NoCase,
    /// Without the spaces at the end: SQLite's `RTRIM`.
    Rtrim,
    /// By a function the application gave, under this number.
    Application(u16),
}

const SQLITE_NAME: &str = "\u{2}sqlite:";

/// The name `COLLATE name` in SQLite's dialect is kept under; `None` when there is no such
/// collating sequence.
pub(crate) fn sqlite_name(name: &str) -> Option<String> {
    let lowered = name.to_ascii_lowercase();
    let known = matches!(lowered.as_str(), "binary" | "nocase" | "rtrim")
        || crate::native_functions::collation_place(&lowered).is_some();
    known.then(|| format!("{SQLITE_NAME}{lowered}"))
}

/// A collation's name as people write it.
pub(crate) fn shown_name(name: &str) -> String {
    name.strip_prefix(SQLITE_NAME)
        .map_or_else(|| name.to_owned(), str::to_ascii_uppercase)
}

/// Whether the keys of a column kept in this order say nothing of how its values compare: an
/// application's function orders and equates them, and may change.
pub(crate) fn is_applications(order: Option<TextOrder>) -> bool {
    matches!(order, Some(TextOrder::Application(_)))
}

fn sqlite_named(name: &str) -> Option<Collation> {
    Some(Collation::of_order(match name {
        "binary" => TextOrder::Binary,
        "nocase" => TextOrder::NoCase,
        "rtrim" => TextOrder::Rtrim,
        other => TextOrder::Application(crate::native_functions::stored_collation(other)?),
    }))
}

/// A linguistic collation: how many levels it compares, and whether only identical texts are
/// equal under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Collation {
    /// How it compares, by the Unicode Collation Algorithm for all but SQLite's own.
    pub order: TextOrder,
    /// Whether a `COLLATE` in the statement asked for it, not the column's declaration.
    pub explicit: bool,
    /// How many levels it compares.
    pub strength: Strength,
    /// Whether texts equal at its strength are still told apart by their code points.
    pub deterministic: bool,
    /// The language whose alphabet reorders it, if any.
    pub tailoring: Tailoring,
}

impl Collation {
    /// One of SQLite's collating sequences, as `COLLATE` in a statement asks for it.
    pub(crate) fn of_order(order: TextOrder) -> Self {
        Self {
            order,
            explicit: true,
            strength: Strength::Tertiary,
            deterministic: order == TextOrder::Binary,
            tailoring: Tailoring::Root,
        }
    }
}

/// `text` as a column declared with one of SQLite's collations gives it.
pub(crate) fn column_text(text: String, order: TextOrder) -> Value {
    value(
        text,
        Collation {
            explicit: false,
            ..Collation::of_order(order)
        },
    )
}

/// `value` as plain text when it is text with one of SQLite's collations, which a function's
/// result and a stored value don't keep.
pub(crate) fn without_order(value: Value) -> Value {
    match &value {
        Value::Defined(_) => match collated_of(&value) {
            Some(collated) if collated.collation.order != TextOrder::Linguistic => {
                Value::Text(collated.text.clone())
            }
            _ => value,
        },
        _ => value,
    }
}

/// A text value with a linguistic collation, as `COLLATE` makes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CollatedText {
    /// The text.
    pub text: String,
    /// Its collation.
    pub collation: Collation,
}

#[derive(Default)]
struct Extension<'n> {
    strength: Option<Strength>,
    order: Option<&'n str>,
}

fn extension_of(text: &str) -> Option<Extension<'_>> {
    let mut found = Extension::default();
    let mut parts = text.split('-');
    while let Some(key) = parts.next() {
        match (key, parts.next()?) {
            ("ks", "level1") => found.strength = Some(Strength::Primary),
            ("ks", "level2") => found.strength = Some(Strength::Secondary),
            ("ks", "level3") => {}
            ("co", order) => found.order = Some(order),
            _ => return None,
        }
    }
    Some(found)
}

fn is_region(part: &str) -> bool {
    part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn tailoring_of(language: &str, script: Option<&str>, region: Option<&str>) -> Option<Tailoring> {
    match (language, script) {
        ("zh", Some("hant")) => Some(Tailoring::ChineseStroke),
        ("zh", None) if matches!(region, Some("tw" | "hk" | "mo")) => {
            Some(Tailoring::ChineseStroke)
        }
        ("yue", Some("hans")) => Some(Tailoring::ChinesePinyin),
        ("zh", None | Some("hans"))
        | ("yue", None | Some("hant"))
        | ("az" | "bs", Some("latn"))
        | (_, None) => Tailoring::of_language(language).or_else(|| {
            ROOT_LANGUAGES
                .contains(&language)
                .then_some(Tailoring::Root)
        }),
        _ => None,
    }
}

/// The collation named `name`, or `None` when it is no linguistic collation EggDB has.
pub(crate) fn named(name: &str) -> Option<Collation> {
    if let Some(name) = name.strip_prefix(SQLITE_NAME) {
        return sqlite_named(name);
    }
    let lowered = name.to_ascii_lowercase().replace('_', "-");
    let whole = lowered.strip_suffix("-x-icu").unwrap_or(&lowered);
    let (base, extension) = match whole.split_once("-u-") {
        Some((base, extension)) => (base, extension_of(extension)?),
        None => (whole, Extension::default()),
    };
    let base = base
        .strip_suffix("-x-icu")
        .or_else(|| base.strip_suffix(".utf8"))
        .or_else(|| base.strip_suffix(".utf-8"))
        .unwrap_or(base);
    let mut parts = base.split('-').peekable();
    let language = parts.next()?;
    let script = parts.next_if(|part| part.len() == 4);
    let region = parts.next();
    if parts.next().is_some()
        || region.is_some_and(|region| !is_region(region))
        || (language, region) == ("fr", Some("ca"))
    {
        return None;
    }
    let tailoring = tailoring_of(language, script, region)?;
    let tailoring = match extension.order {
        None => tailoring,
        Some("phonebk") if language == "de" => Tailoring::GermanPhonebook,
        Some(order) => tailoring.with_order(order)?,
    };
    Some(Collation {
        order: TextOrder::Linguistic,
        explicit: true,
        strength: extension.strength.unwrap_or(Strength::Tertiary),
        deterministic: extension.strength.is_none(),
        tailoring,
    })
}

pub(crate) fn value(text: String, collation: Collation) -> Value {
    Value::Defined(Box::new(DefinedValue::Collated(CollatedText {
        text,
        collation,
    })))
}

pub(crate) fn collated_of(value: &Value) -> Option<&CollatedText> {
    match value {
        Value::Defined(defined) => match defined.as_ref() {
            DefinedValue::Collated(collated) => Some(collated),
            _ => None,
        },
        _ => None,
    }
}

/// The sort key of `text` under `collation`: bytewise order of keys is the collation's order.
pub(crate) fn sort_key(text: &str, collation: Collation) -> Vec<u8> {
    match collation.order {
        TextOrder::Linguistic => collation.tailoring.sort_key(text, collation.strength),
        TextOrder::Binary => text.as_bytes().to_vec(),
        TextOrder::NoCase => text.to_ascii_lowercase().into_bytes(),
        TextOrder::Rtrim => text.trim_end_matches(' ').as_bytes().to_vec(),
        TextOrder::Application(place) => crate::native_functions::collation_key(place, text),
    }
}

/// The key a collated index column keeps for `text`: the sort key, followed by the text itself
/// for a deterministic collation so that only identical texts share a key.
pub(crate) fn index_key(text: &str, collation: Collation) -> Vec<u8> {
    let mut key = sort_key(text, collation);
    if collation.deterministic {
        key.push(0);
        key.extend_from_slice(text.as_bytes());
    }
    key
}

/// Orders two texts under `collation`.
pub(crate) fn compare(left: &str, right: &str, collation: Collation) -> Ordering {
    match collation.order {
        TextOrder::Linguistic => {}
        TextOrder::Binary => return left.as_bytes().cmp(right.as_bytes()),
        TextOrder::NoCase => {
            return left
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
                .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()));
        }
        TextOrder::Rtrim => {
            return left
                .trim_end_matches(' ')
                .as_bytes()
                .cmp(right.trim_end_matches(' ').as_bytes());
        }
        TextOrder::Application(place) => {
            return crate::native_functions::compare_collated(place, left, right);
        }
    }
    let order = sort_key(left, collation).cmp(&sort_key(right, collation));
    if collation.deterministic {
        order.then_with(|| left.cmp(right))
    } else {
        order
    }
}

/// `upper` or `lower` of `text` as `collation`'s language writes it.
pub(crate) fn case_mapped(text: &str, collation: Collation, upper: bool) -> String {
    if upper {
        collation.tailoring.upper(text)
    } else {
        collation.tailoring.lower(text)
    }
}

/// The collation a comparison goes by: one the statement asked for before a column's, and the
/// left side's before the right's.
fn governing(left: Option<&CollatedText>, right: Option<&CollatedText>) -> Option<Collation> {
    match (left, right) {
        (Some(left), Some(right)) if right.collation.explicit && !left.collation.explicit => {
            Some(right.collation)
        }
        (Some(left), _) => Some(left.collation),
        (None, right) => right.map(|right| right.collation),
    }
}

/// Orders two collated texts.
pub(crate) fn compare_collated(left: &CollatedText, right: &CollatedText) -> Ordering {
    let collation = governing(Some(left), Some(right)).unwrap_or(left.collation);
    compare(&left.text, &right.text, collation)
}

/// Orders `left` and `right` when one of them is collated text and the other text: by the
/// collated side's collation.
pub(crate) fn compare_with_text(left: &Value, right: &Value) -> Option<Ordering> {
    let collation = governing(collated_of(left), collated_of(right))?;
    let text = |value: &Value| {
        collated_of(value)
            .map(|collated| collated.text.clone())
            .or_else(|| value.character_text().map(str::to_owned))
    };
    Some(compare(&text(left)?, &text(right)?, collation))
}

/// The bytes that equal values share: the text itself for a deterministic collation, the sort
/// key for one that treats different texts as equal.
pub(crate) fn equality_key(out: &mut Vec<u8>, collated: &CollatedText) {
    if collated.collation.deterministic {
        out.push(2);
        out.extend_from_slice(&(collated.text.len() as u64).to_le_bytes());
        out.extend_from_slice(collated.text.as_bytes());
    } else {
        let key = sort_key(&collated.text, collated.collation);
        out.push(31);
        out.extend_from_slice(&(key.len() as u64).to_le_bytes());
        out.extend_from_slice(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_collations_fold_ascii_letters_or_drop_trailing_spaces() {
        let nocase = Collation::of_order(TextOrder::NoCase);
        assert_eq!(compare("ABC", "abc", nocase), Ordering::Equal);
        assert_eq!(compare("É", "é", nocase), "É".cmp("é"));
        let rtrim = Collation::of_order(TextOrder::Rtrim);
        assert_eq!(compare("a  ", "a", rtrim), Ordering::Equal);
        assert_eq!(compare(" a", "a", rtrim), Ordering::Less);
        let column = column_text("Ab".to_owned(), TextOrder::NoCase);
        assert_eq!(
            compare_with_text(&column, &Value::Text("aB".to_owned())),
            Some(Ordering::Equal)
        );
        let binary = value("ab".to_owned(), Collation::of_order(TextOrder::Binary));
        assert_eq!(compare_with_text(&column, &binary), Some(Ordering::Less));
        assert_eq!(without_order(column), Value::Text("Ab".to_owned()));
        assert_eq!(
            sqlite_name("NoCase").and_then(|name| named(&name)),
            Some(nocase)
        );
        assert_eq!(sqlite_name("missing"), None);
        assert!(named("nocase").is_none());
    }

    #[test]
    fn names_follow_postgresql_and_refuse_tailored_languages() {
        assert!(named("und-x-icu").is_some());
        assert!(named("en-US-x-icu").is_some());
        assert!(named("de_DE.utf8").is_some());
        assert!(named("unicode").is_some());
        assert_eq!(
            named("und-u-ks-level2").map(|found| found.deterministic),
            Some(false)
        );
        assert_eq!(
            named("sv-SE-x-icu").map(|found| found.tailoring),
            Some(Tailoring::Swedish)
        );
        assert_eq!(
            named("tr-TR-x-icu").map(|found| found.tailoring),
            Some(Tailoring::Turkish)
        );
        assert_eq!(
            named("de-u-co-phonebk-x-icu").map(|found| found.tailoring),
            Some(Tailoring::GermanPhonebook)
        );
        assert_eq!(
            named("hu-HU-u-ks-level1").map(|found| (found.tailoring, found.deterministic)),
            Some((Tailoring::Hungarian, false))
        );
        assert!(named("sv-u-co-phonebk").is_none());
        assert!(named("und-u-ks-level9").is_none());
        let tailoring = |name: &str| named(name).map(|found| found.tailoring);
        assert_eq!(tailoring("ja-JP-x-icu"), Some(Tailoring::Japanese));
        assert_eq!(tailoring("ko_KR.utf8"), Some(Tailoring::Korean));
        assert_eq!(
            tailoring("zh-Hans-CN-x-icu"),
            Some(Tailoring::ChinesePinyin)
        );
        assert_eq!(
            tailoring("zh-Hant-TW-x-icu"),
            Some(Tailoring::ChineseStroke)
        );
        assert_eq!(tailoring("zh_HK.utf8"), Some(Tailoring::ChineseStroke));
        assert_eq!(
            tailoring("zh-Hant-u-co-pinyin"),
            Some(Tailoring::ChinesePinyin)
        );
        assert_eq!(
            tailoring("zh-u-co-zhuyin-x-icu"),
            Some(Tailoring::ChineseZhuyin)
        );
        assert_eq!(tailoring("az-Latn-AZ-x-icu"), Some(Tailoring::Azerbaijani));
        assert_eq!(tailoring("en-u-co-pinyin"), None);
        assert_eq!(tailoring("ja-Hira-JP"), None);
        assert!(named("fr-CA-x-icu").is_none());
        assert!(named("C").is_none());
    }

    fn answer(session: &mut crate::Session<'_>, sql: &str) -> String {
        let mut outputs = Vec::new();
        session
            .execute(sql, &mut |result| {
                outputs.push(crate::tests::render(&result))
            })
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        outputs.pop().unwrap_or_default()
    }

    #[test]
    fn collate_orders_and_groups_by_the_collation() {
        let store = crate::memory_store::MemoryStore::default();
        let mut session = crate::Session::new(&store);
        answer(
            &mut session,
            "CREATE TABLE words (w text); INSERT INTO words VALUES ('banana'), ('Apple'), ('apple'), ('Äpfel'), ('cherry'), ('APPLE')",
        );
        assert_eq!(
            answer(
                &mut session,
                "SELECT w FROM words ORDER BY w COLLATE \"en-US-x-icu\""
            ),
            "w\nÄpfel\napple\nApple\nAPPLE\nbanana\ncherry\nSELECT 6"
        );
        assert_eq!(
            answer(&mut session, "SELECT w FROM words ORDER BY w"),
            "w\nAPPLE\nApple\napple\nbanana\ncherry\nÄpfel\nSELECT 6"
        );
        assert_eq!(
            answer(
                &mut session,
                "SELECT count(DISTINCT w COLLATE \"und-u-ks-level2\") AS kinds FROM words"
            ),
            "kinds\n4\nSELECT 1"
        );
        assert_eq!(
            answer(
                &mut session,
                "SELECT w FROM (VALUES ('中国'), ('北京'), ('abc'), ('重庆')) AS t (w) ORDER BY w COLLATE \"zh-Hans-x-icu\""
            ),
            "w\n北京\n重庆\n中国\nabc\nSELECT 4"
        );
        assert_eq!(
            answer(
                &mut session,
                "SELECT 'apple' COLLATE \"de-x-icu\" < 'Banana' AS earlier"
            ),
            "earlier\nt\nSELECT 1"
        );
    }
}
