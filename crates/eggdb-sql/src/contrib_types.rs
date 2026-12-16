//! The types PostgreSQL's contrib extensions add (#360): ltree's `ltree`, `lquery` and
//! `ltxtquery`, intarray's `query_int`, isn's `ean13`, `isbn13`, `ismn13`, `issn13`, `isbn`,
//! `ismn`, `issn` and `upc`, and cube's `cube`. Each value is checked when it is made and kept
//! in its canonical text form, so it prints, stores and travels as PostgreSQL's would; each
//! kind compares in its own order. The operators they share with other types are dispatched
//! here by the operands' kinds.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{DefinedKind, DefinedType, DefinedValue, SqlType, Value};
use std::cmp::Ordering;

/// Which contrib type a [`ContribValue`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContribKind {
    /// `ltree`: a path of labels.
    Ltree,
    /// `lquery`: a pattern over `ltree` paths.
    Lquery,
    /// `ltxtquery`: a full-text-like query over the labels of a path.
    Ltxtquery,
    /// `query_int`: a boolean query over the elements of an integer array.
    QueryInt,
    /// `ean13`: a European Article Number.
    Ean13,
    /// `isbn13`: an ISBN in its 13-digit form.
    Isbn13,
    /// `ismn13`: an ISMN in its 13-digit form.
    Ismn13,
    /// `issn13`: an ISSN in its 13-digit form.
    Issn13,
    /// `isbn`: an ISBN, shown in its 10-digit form when it has one.
    Isbn,
    /// `ismn`: an ISMN, shown in its old `M` form.
    Ismn,
    /// `issn`: an ISSN, shown in its 8-character form.
    Issn,
    /// `upc`: a Universal Product Code.
    Upc,
    /// `cube`: a point or box of up to 100 dimensions.
    Cube,
}

impl ContribKind {
    /// Every kind.
    pub const ALL: [Self; 13] = [
        Self::Ltree,
        Self::Lquery,
        Self::Ltxtquery,
        Self::QueryInt,
        Self::Ean13,
        Self::Isbn13,
        Self::Ismn13,
        Self::Issn13,
        Self::Isbn,
        Self::Ismn,
        Self::Issn,
        Self::Upc,
        Self::Cube,
    ];

    /// Its SQL name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ltree => "ltree",
            Self::Lquery => "lquery",
            Self::Ltxtquery => "ltxtquery",
            Self::QueryInt => "query_int",
            Self::Ean13 => "ean13",
            Self::Isbn13 => "isbn13",
            Self::Ismn13 => "ismn13",
            Self::Issn13 => "issn13",
            Self::Isbn => "isbn",
            Self::Ismn => "ismn",
            Self::Issn => "issn",
            Self::Upc => "upc",
            Self::Cube => "cube",
        }
    }

    /// Its type OID, from EggDB's range for built-in extension types.
    pub fn oid(self) -> u32 {
        9010 + 2 * self as u32
    }

    /// Its [`DefinedType`].
    pub fn defined_type(self) -> DefinedType {
        DefinedType {
            kind: DefinedKind::Base,
            oid: self.oid(),
        }
    }

    pub(crate) fn is_isn(self) -> bool {
        matches!(
            self,
            Self::Ean13 | Self::Isbn13 | Self::Ismn13 | Self::Issn13 | Self::Isbn | Self::Ismn | Self::Issn | Self::Upc
        )
    }
}

/// A value of a contrib type, in its canonical text form.
#[derive(Debug, Clone, PartialEq)]
pub struct ContribValue {
    /// Its type.
    pub kind: ContribKind,
    /// Its canonical text.
    pub text: String,
}

pub(crate) fn kind_named(name: &str) -> Option<ContribKind> {
    ContribKind::ALL.into_iter().find(|kind| kind.name() == name)
}

pub(crate) fn kind_of_oid(oid: u32) -> Option<ContribKind> {
    ContribKind::ALL.into_iter().find(|kind| kind.oid() == oid)
}

pub(crate) fn kind_of(defined: DefinedType) -> Option<ContribKind> {
    (defined.kind == DefinedKind::Base).then(|| kind_of_oid(defined.oid)).flatten()
}

pub(crate) fn kind_of_type(sql_type: Option<SqlType>) -> Option<ContribKind> {
    match sql_type {
        Some(SqlType::Defined(defined)) => kind_of(defined),
        _ => None,
    }
}

pub(crate) fn value(kind: ContribKind, text: String) -> Value {
    Value::Defined(Box::new(DefinedValue::Contrib(ContribValue { kind, text })))
}

pub(crate) fn contrib_of(value: &Value) -> Option<&ContribValue> {
    match value {
        Value::Defined(defined) => match defined.as_ref() {
            DefinedValue::Contrib(contrib) => Some(contrib),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn of_kind(value: &Value, kind: ContribKind) -> Option<&str> {
    contrib_of(value).filter(|contrib| contrib.kind == kind).map(|contrib| contrib.text.as_str())
}

pub(crate) fn syntax_error(kind: ContribKind, text: &str) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("invalid input syntax for type {}: \"{text}\"", kind.name()),
    )
}

/// The canonical text of a `kind` value written as `text`.
pub(crate) fn canonical(text: &str, kind: ContribKind) -> SqlResult<String> {
    match kind {
        ContribKind::Ltree => crate::ltree::parse_path(text).map(|labels| labels.join(".")),
        ContribKind::Lquery => crate::ltree::parse_lquery(text).map(|_| text.trim().to_owned()),
        ContribKind::Ltxtquery => crate::ltree::parse_ltxtquery(text).map(|_| text.trim().to_owned()),
        ContribKind::QueryInt => crate::intarray::parse_query(text).map(|_| text.trim().to_owned()),
        ContribKind::Cube => crate::cube::parse(text).map(|cube| crate::cube::format(&cube)),
        isn => crate::isn::canonical(text, isn),
    }
}

/// The `kind` value written as `text`.
pub(crate) fn parse(text: &str, kind: ContribKind) -> SqlResult<Value> {
    canonical(text, kind).map(|text| value(kind, text))
}

/// `value` as a `kind` value: its text read again, so an `isbn` becomes an `ean13` and back.
pub(crate) fn convert(value: &Value, kind: ContribKind) -> Option<SqlResult<Value>> {
    let text = match value {
        Value::Text(text) | Value::Bpchar(text) => text.clone(),
        other => match contrib_of(other) {
            Some(contrib) if contrib.kind == kind => return Some(Ok(other.clone())),
            Some(contrib) if contrib.kind.is_isn() && kind.is_isn() => {
                return Some(crate::isn::convert(&contrib.text, contrib.kind, kind).map(|text| crate::contrib_types::value(kind, text)));
            }
            Some(contrib) => contrib.text.clone(),
            None => crate::citext::text_of(other).map(str::to_owned)?,
        },
    };
    Some(parse(&text, kind))
}

pub(crate) fn compare(left: &ContribValue, right: &ContribValue) -> Ordering {
    match (left.kind, right.kind) {
        (ContribKind::Ltree, ContribKind::Ltree) => crate::ltree::compare_paths(&left.text, &right.text),
        (ContribKind::Cube, ContribKind::Cube) => crate::cube::compare_text(&left.text, &right.text),
        (a, b) if a.is_isn() && b.is_isn() => crate::isn::compare(left, right),
        (a, b) if a == b => left.text.cmp(&right.text),
        (a, b) => a.cmp(&b),
    }
}

pub(crate) fn equality_key(out: &mut Vec<u8>, value: &ContribValue) {
    out.push(31);
    out.push(value.kind as u8);
    let key = if value.kind.is_isn() {
        crate::isn::digits_key(value)
    } else {
        value.text.clone()
    };
    out.extend_from_slice(&(key.len() as u64).to_le_bytes());
    out.extend_from_slice(key.as_bytes());
}

/// The internal functions the contrib operators that no other type uses are parsed into,
/// by their symbol.
pub(crate) const OPERATORS: [(&str, &str); 15] = [
    ("<%", "*trgm_word_similar*"),
    ("%>", "*trgm_word_similar_commuted*"),
    ("<<%", "*trgm_strict_word_similar*"),
    ("%>>", "*trgm_strict_word_similar_commuted*"),
    ("<<->", "*trgm_word_distance*"),
    ("<->>", "*trgm_word_distance_commuted*"),
    ("<<<->", "*trgm_strict_word_distance*"),
    ("<->>>", "*trgm_strict_word_distance_commuted*"),
    ("@", "*ltree_text_match*"),
    ("?@>", "*ltree_first_ancestor*"),
    ("?<@", "*ltree_first_descendant*"),
    ("?~", "*ltree_first_match*"),
    ("?@", "*ltree_first_text_match*"),
    ("~>", "*cube_ordering_coordinate*"),
    ("<@>", "*earth_point_distance*"),
];

pub(crate) fn is_operator_function(name: &str) -> bool {
    operator_symbol(name).is_some()
}

/// The symbol of the contrib operator parsed into the internal function `name`.
pub(crate) fn operator_symbol(name: &str) -> Option<&'static str> {
    OPERATORS.iter().find(|(_, internal)| *internal == name).map(|(symbol, _)| *symbol)
}

/// The type a contrib function or operator returns, when `name` is one.
pub(crate) fn result_type(name: &str, first: Option<SqlType>, second: Option<SqlType>) -> Option<SqlType> {
    if let Some(sql_type) = crate::fuzzy_functions::trigram_operator_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::ltree::result_type(name) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::intarray::result_type(name, first, second) {
        return Some(sql_type);
    }
    if let Some(sql_type) = crate::isn::result_type(name, first) {
        return Some(sql_type);
    }
    crate::cube::result_type(name)
}

/// The value of a contrib function or operator, if `name` is one and the arguments are of
/// the kinds it takes.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if let Some(result) = crate::fuzzy_functions::trigram_operator(name, values) {
        return Some(result);
    }
    if let Some(result) = crate::ltree::function(name, values) {
        return Some(result);
    }
    if let Some(result) = crate::intarray::function(name, values) {
        return Some(result);
    }
    if let Some(result) = crate::isn::function(name, values) {
        return Some(result);
    }
    crate::cube::function(name, values)
}
