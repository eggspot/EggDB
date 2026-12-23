use crate::ast::{Expr, ExprKind, Literal};
use crate::contrib_types::ContribKind;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Concatenated, Evaluator, Scope, and, compare_truth, or, truth_value};
use crate::pg_catalog::CatalogType;
use crate::types::{
    Conversion, DefinedType, SqlType, Value, compare_values, convert, equality_key,
};
use std::cmp::Ordering;

const MAX_ITEMS: usize = 1 << 27;
const ITEM_OVERHEAD: usize = std::mem::size_of::<Value>();

/// The element type of a one-dimensional array value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayElement {
    /// `smallint[]`.
    SmallInt,
    /// `integer[]`.
    Integer,
    /// `bigint[]`.
    BigInt,
    /// `real[]`.
    Real,
    /// `double precision[]`.
    Double,
    /// `numeric[]`.
    Numeric,
    /// `boolean[]`.
    Boolean,
    /// `text[]`.
    Text,
    /// `character varying[]`.
    Varchar,
    /// `character[]` (`bpchar[]`).
    Bpchar,
    /// `oid[]`.
    Oid,
    /// `name[]`.
    Name,
    /// `"char"[]`.
    InternalChar,
    /// `aclitem[]`: always NULL in EggDB's catalog.
    AclItem,
    /// `int2vector`: `smallint` elements numbered from 0 and written separated by spaces.
    Int2Vector,
    /// `oidvector`: `oid` elements numbered from 0 and written separated by spaces.
    OidVector,
    /// `date[]`.
    Date,
    /// `timestamp[]`.
    Timestamp,
    /// `timestamptz[]`.
    TimestampTz,
    /// `time[]`.
    Time,
    /// `timetz[]`.
    TimeTz,
    /// `interval[]`.
    Interval,
    /// `uuid[]`.
    Uuid,
    /// `json[]`.
    Json,
    /// `jsonb[]`.
    Jsonb,
    /// `bytea[]`.
    Bytea,
    /// `citext[]`.
    Citext,
    /// `hstore[]`.
    Hstore,
    /// `refcursor[]`: cursor names, held as text; a table column declared `refcursor[]` holds
    /// `text[]`.
    RefCursor,
    /// `record[]`: rows of any fields, as a recursive query's `SEARCH DEPTH FIRST` and `CYCLE`
    /// columns hold them; no table column holds one.
    Record,
    /// An array of a contrib type, such as `ltree[]`, `lquery[]`, `cube[]` or `isbn[]`.
    Contrib(ContribKind),
}

const FIRST_CONTRIB_CODE: u8 = 31;

const ELEMENT_CODES: [(ArrayElement, u8); 30] = [
    (ArrayElement::SmallInt, 1),
    (ArrayElement::Integer, 2),
    (ArrayElement::BigInt, 3),
    (ArrayElement::Real, 4),
    (ArrayElement::Double, 5),
    (ArrayElement::Numeric, 6),
    (ArrayElement::Boolean, 7),
    (ArrayElement::Text, 8),
    (ArrayElement::Varchar, 9),
    (ArrayElement::Bpchar, 10),
    (ArrayElement::Oid, 11),
    (ArrayElement::Name, 12),
    (ArrayElement::InternalChar, 13),
    (ArrayElement::AclItem, 14),
    (ArrayElement::Int2Vector, 15),
    (ArrayElement::OidVector, 16),
    (ArrayElement::Date, 17),
    (ArrayElement::Timestamp, 18),
    (ArrayElement::TimestampTz, 19),
    (ArrayElement::Time, 20),
    (ArrayElement::TimeTz, 21),
    (ArrayElement::Interval, 22),
    (ArrayElement::Uuid, 23),
    (ArrayElement::Json, 24),
    (ArrayElement::Jsonb, 25),
    (ArrayElement::Bytea, 26),
    (ArrayElement::Citext, 27),
    (ArrayElement::Hstore, 28),
    (ArrayElement::RefCursor, 29),
    (ArrayElement::Record, 30),
];

impl ArrayElement {
    /// The SQL type of one element.
    pub fn sql_type(self) -> SqlType {
        match self {
            Self::SmallInt => SqlType::SmallInt,
            Self::Integer => SqlType::Integer,
            Self::BigInt => SqlType::BigInt,
            Self::Real => SqlType::Real,
            Self::Double => SqlType::Double,
            Self::Numeric => SqlType::Numeric(None),
            Self::Boolean => SqlType::Boolean,
            Self::Text => SqlType::Text,
            Self::Varchar => SqlType::Varchar(None),
            Self::Bpchar => SqlType::Bpchar(None),
            Self::Oid | Self::OidVector => SqlType::Catalog(CatalogType::Oid),
            Self::Name => SqlType::Catalog(CatalogType::Name),
            Self::InternalChar => SqlType::Catalog(CatalogType::InternalChar),
            Self::AclItem => SqlType::Catalog(CatalogType::AclItem),
            Self::Int2Vector => SqlType::SmallInt,
            Self::Date => SqlType::Date,
            Self::Timestamp => SqlType::Timestamp(None),
            Self::TimestampTz => SqlType::TimestampTz(None),
            Self::Time => SqlType::Time(None),
            Self::TimeTz => SqlType::TimeTz(None),
            Self::Interval => SqlType::INTERVAL,
            Self::Contrib(kind) => SqlType::Defined(kind.defined_type()),
            Self::Uuid => SqlType::Uuid,
            Self::Json => SqlType::Json,
            Self::Jsonb => SqlType::Jsonb,
            Self::Bytea => SqlType::Bytea,
            Self::Citext => SqlType::Defined(DefinedType::CITEXT),
            Self::Hstore => SqlType::Defined(DefinedType::HSTORE),
            Self::RefCursor => SqlType::Catalog(CatalogType::RefCursor),
            Self::Record => SqlType::Defined(DefinedType::RECORD),
        }
    }

    pub(crate) fn code(self) -> u8 {
        if let Self::Contrib(kind) = self {
            return FIRST_CONTRIB_CODE + kind as u8;
        }
        ELEMENT_CODES
            .iter()
            .find(|(element, _)| *element == self)
            .map_or(0, |(_, code)| *code)
    }

    pub(crate) fn of_code(code: u8) -> Option<Self> {
        ELEMENT_CODES
            .iter()
            .find(|(_, known)| *known == code)
            .map(|(element, _)| *element)
            .or_else(|| {
                let index = usize::from(code.checked_sub(FIRST_CONTRIB_CODE)?);
                ContribKind::ALL.get(index).map(|kind| Self::Contrib(*kind))
            })
    }

    /// The element type of the array type PostgreSQL numbers `oid`, such as `Integer` for
    /// 1007 (`int4[]`), for the arrays a table column can hold; `None` for any other OID.
    pub fn of_array_oid(oid: u32) -> Option<Self> {
        ELEMENT_CODES
            .iter()
            .map(|(element, _)| *element)
            .chain(ContribKind::ALL.into_iter().map(Self::Contrib))
            .filter(|element| element.is_storable())
            .find(|element| crate::pg_catalog::type_oid(SqlType::Array(*element)) == oid)
    }

    pub(crate) fn is_storable(self) -> bool {
        !matches!(
            self,
            Self::Oid
                | Self::Name
                | Self::InternalChar
                | Self::AclItem
                | Self::Int2Vector
                | Self::OidVector
                | Self::RefCursor
                | Self::Record
        )
    }

    pub(crate) fn of(sql_type: SqlType) -> Option<Self> {
        Some(match sql_type {
            SqlType::SmallInt => Self::SmallInt,
            SqlType::Integer => Self::Integer,
            SqlType::BigInt => Self::BigInt,
            SqlType::Real => Self::Real,
            SqlType::Double => Self::Double,
            SqlType::Numeric(_) => Self::Numeric,
            SqlType::Boolean => Self::Boolean,
            SqlType::Text => Self::Text,
            SqlType::Varchar(_) => Self::Varchar,
            SqlType::Bpchar(_) => Self::Bpchar,
            SqlType::Catalog(CatalogType::Oid) => Self::Oid,
            SqlType::Catalog(CatalogType::Name) => Self::Name,
            SqlType::Catalog(CatalogType::InternalChar) => Self::InternalChar,
            SqlType::Catalog(CatalogType::AclItem) => Self::AclItem,
            SqlType::Catalog(CatalogType::RefCursor) => Self::RefCursor,
            SqlType::Date => Self::Date,
            SqlType::Timestamp(_) => Self::Timestamp,
            SqlType::TimestampTz(_) => Self::TimestampTz,
            SqlType::Time(_) => Self::Time,
            SqlType::TimeTz(_) => Self::TimeTz,
            SqlType::Interval { .. } => Self::Interval,
            SqlType::Defined(defined) if crate::contrib_types::kind_of(defined).is_some() => {
                Self::Contrib(crate::contrib_types::kind_of(defined)?)
            }
            SqlType::Uuid => Self::Uuid,
            SqlType::Json => Self::Json,
            SqlType::Jsonb => Self::Jsonb,
            SqlType::Bytea => Self::Bytea,
            SqlType::Defined(defined) if defined == DefinedType::CITEXT => Self::Citext,
            SqlType::Defined(defined) if defined == DefinedType::HSTORE => Self::Hstore,
            _ => return None,
        })
    }

    pub(crate) fn required(sql_type: SqlType) -> SqlResult<Self> {
        Self::of(sql_type).ok_or_else(|| unsupported_element(sql_type))
    }

    pub(crate) fn type_name(self) -> String {
        match self {
            Self::Bpchar => "character[]".to_owned(),
            Self::Int2Vector => "int2vector".to_owned(),
            Self::OidVector => "oidvector".to_owned(),
            other => format!("{}[]", other.sql_type().name()),
        }
    }

    pub(crate) fn internal_name(self) -> &'static str {
        match self {
            Self::Int2Vector => "int2vector",
            Self::OidVector => "oidvector",
            other => other.sql_type().internal_name(),
        }
    }

    pub(crate) fn is_vector(self) -> bool {
        matches!(self, Self::Int2Vector | Self::OidVector)
    }

    fn is_string(self) -> bool {
        matches!(
            self,
            Self::Text | Self::Varchar | Self::Name | Self::InternalChar | Self::RefCursor
        )
    }

    pub(crate) fn comparable(self, other: Self) -> bool {
        self == other || (self.is_string() && other.is_string())
    }
}

/// An array: its element type, the subscript of its first element (1 unless written otherwise)
/// and its items, each NULL or a value of the element type; an array of more than one dimension
/// holds arrays of one shape as its items, one per row (`array_dimensions`).
#[derive(Debug, Clone, PartialEq)]
pub struct ArrayValue {
    /// The type of every element.
    pub element: ArrayElement,
    /// The subscript of the first element.
    pub lower_bound: i32,
    /// The elements in order.
    pub items: Vec<Value>,
}

impl ArrayValue {
    pub(crate) fn new(element: ArrayElement, items: Vec<Value>) -> Self {
        Self {
            element,
            lower_bound: 1,
            items,
        }
    }
}

pub(crate) fn item_bytes(item: &Value) -> usize {
    ITEM_OVERHEAD.saturating_add(crate::memory::held_bytes(item))
}

pub(crate) fn held_bytes(array: &ArrayValue) -> usize {
    array
        .items
        .iter()
        .map(|item| ITEM_OVERHEAD.saturating_add(crate::memory::held_bytes(item)))
        .fold(ITEM_OVERHEAD, usize::saturating_add)
}

pub(crate) fn unsupported_element(sql_type: SqlType) -> SqlError {
    SqlError::not_supported(format!(
        "arrays of type {} are not supported yet",
        sql_type.name()
    ))
}

fn too_many_items() -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("an array may hold at most {MAX_ITEMS} elements"),
    )
}

/// Refuses an array starting at `lower_bound` with `length` elements when its upper bound would
/// pass `i32::MAX`, with PostgreSQL's `54000`.
/// How many elements one assignment to an array may add.
pub(crate) const MAX_ARRAY_GROWTH: i64 = 1 << 20;

pub(crate) fn check_upper_bound(lower_bound: i32, length: usize) -> SqlResult<()> {
    let length = i64::try_from(length).unwrap_or(i64::MAX);
    if i64::from(lower_bound)
        .saturating_add(length)
        .saturating_sub(1)
        > i64::from(i32::MAX)
    {
        return Err(SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "array size exceeds the maximum allowed",
        ));
    }
    Ok(())
}

fn nested_in_one_dimension() -> SqlError {
    SqlError::new(
        SqlState::DATATYPE_MISMATCH,
        "an array cannot be an element of a one-dimensional array; build a multidimensional array with ARRAY[ARRAY[...], ...]",
    )
}

struct ArrayBuilder {
    element: ArrayElement,
    items: Vec<Value>,
    bytes: usize,
}

impl ArrayBuilder {
    fn new(element: ArrayElement) -> Self {
        Self {
            element,
            items: Vec::new(),
            bytes: ITEM_OVERHEAD,
        }
    }

    fn push(&mut self, value: Value) -> SqlResult<()> {
        if matches!(value, Value::Array(_)) {
            return Err(nested_in_one_dimension());
        }
        if self.items.len() >= MAX_ITEMS {
            return Err(too_many_items());
        }
        let value = element_value(value, self.element, Conversion::Assignment)?;
        let bytes = self
            .bytes
            .saturating_add(ITEM_OVERHEAD)
            .saturating_add(crate::memory::held_bytes(&value));
        crate::memory::check_value_bytes(bytes)?;
        self.bytes = bytes;
        self.items.push(value);
        Ok(())
    }

    fn finish(self) -> ArrayValue {
        ArrayValue::new(self.element, self.items)
    }
}

fn element_value(value: Value, element: ArrayElement, conversion: Conversion) -> SqlResult<Value> {
    match (value, element) {
        (Value::Null, _) => Ok(Value::Null),
        (
            Value::Text(text),
            ArrayElement::Text
            | ArrayElement::Varchar
            | ArrayElement::Name
            | ArrayElement::InternalChar
            | ArrayElement::AclItem
            | ArrayElement::RefCursor,
        ) => Ok(Value::Text(text)),
        (value, element) => convert(value, element.sql_type(), conversion),
    }
}

fn needs_quotes(text: &str) -> bool {
    text.is_empty()
        || text.eq_ignore_ascii_case("null")
        || text.bytes().any(|byte| {
            matches!(
                byte,
                b'"' | b'\\' | b'{' | b'}' | b',' | b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C
            )
        })
}

fn format_items(items: &[Value]) -> String {
    let mut out = String::from("{");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        if let Value::Array(inner) = item {
            out.push_str(&format_items(&inner.items));
            continue;
        }
        let Some(text) = item.to_text() else {
            out.push_str("NULL");
            continue;
        };
        if !needs_quotes(&text) {
            out.push_str(&text);
            continue;
        }
        out.push('"');
        for character in text.chars() {
            if character == '"' || character == '\\' {
                out.push('\\');
            }
            out.push(character);
        }
        out.push('"');
    }
    out.push('}');
    out
}

pub(crate) fn format_text(array: &ArrayValue) -> String {
    if array.element.is_vector() {
        return array
            .items
            .iter()
            .map(|item| item.to_text().unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" ");
    }
    let items = format_items(&array.items);
    let shape = crate::array_dimensions::dimensions(array);
    if shape.iter().all(|(lower, _)| *lower == 1) {
        return items;
    }
    format!("{}={items}", crate::array_dimensions::dimensions_text(array).unwrap_or_default())
}

fn is_array_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}')
}

fn malformed(text: &str, detail: &str) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("malformed array literal: \"{text}\""),
    )
    .with_detail(detail)
}

pub(crate) fn parse_array_text(text: &str, element: ArrayElement) -> SqlResult<ArrayValue> {
    if !element.is_vector() {
        return parse_text(text, element);
    }
    let mut builder = ArrayBuilder::new(element);
    for item in text.split(is_array_space).filter(|item| !item.is_empty()) {
        builder.push(element_from_text(item, element)?)?;
    }
    let mut vector = builder.finish();
    vector.lower_bound = 0;
    Ok(vector)
}

fn element_from_text(text: &str, element: ArrayElement) -> SqlResult<Value> {
    match element {
        ArrayElement::Text
        | ArrayElement::Varchar
        | ArrayElement::Name
        | ArrayElement::InternalChar
        | ArrayElement::AclItem
        | ArrayElement::RefCursor => Ok(Value::Text(text.to_owned())),
        ArrayElement::Bpchar => Ok(Value::Bpchar(text.to_owned())),
        other => crate::types::parse_input(text, other.sql_type()),
    }
}

struct ArrayText<'t> {
    text: &'t str,
    characters: Vec<char>,
    at: usize,
    element: ArrayElement,
}

impl ArrayText<'_> {
    fn skip_spaces(&mut self) {
        while self.characters.get(self.at).copied().is_some_and(is_array_space) {
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.characters.get(self.at).copied()
    }

    fn malformed(&self, detail: &str) -> SqlError {
        malformed(self.text, detail)
    }

    fn quoted_item(&mut self) -> SqlResult<String> {
        self.at += 1;
        let mut item = String::new();
        loop {
            match self.peek() {
                None => return Err(self.malformed("Unexpected end of input.")),
                Some('\\') => {
                    self.at += 1;
                    let Some(escaped) = self.peek() else {
                        return Err(self.malformed("Unexpected end of input."));
                    };
                    item.push(escaped);
                    self.at += 1;
                }
                Some('"') => {
                    self.at += 1;
                    return Ok(item);
                }
                Some(other) => {
                    item.push(other);
                    self.at += 1;
                }
            }
        }
    }

    fn plain_item(&mut self) -> SqlResult<(String, bool)> {
        let mut item = String::new();
        let mut kept = 0;
        let mut escaped_any = false;
        loop {
            match self.peek() {
                None => return Err(self.malformed("Unexpected end of input.")),
                Some(',' | '}') => break,
                Some('"') => return Err(self.malformed("Unexpected array element.")),
                Some('{') => return Err(self.malformed("Unexpected \"{\" character.")),
                Some('\\') => {
                    self.at += 1;
                    let Some(escaped) = self.peek() else {
                        return Err(self.malformed("Unexpected end of input."));
                    };
                    item.push(escaped);
                    kept = item.len();
                    escaped_any = true;
                    self.at += 1;
                }
                Some(other) => {
                    item.push(other);
                    if !is_array_space(other) {
                        kept = item.len();
                    }
                    self.at += 1;
                }
            }
        }
        item.truncate(kept);
        Ok((item, escaped_any))
    }

    fn level(&mut self, depth: usize) -> SqlResult<ArrayValue> {
        if depth > crate::array_dimensions::MOST_DIMENSIONS {
            return Err(SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!(
                    "number of array dimensions exceeds the maximum allowed ({})",
                    crate::array_dimensions::MOST_DIMENSIONS
                ),
            ));
        }
        self.at += 1;
        let mut builder = ArrayBuilder::new(self.element);
        let mut rows: Vec<ArrayValue> = Vec::new();
        self.skip_spaces();
        if self.peek() == Some('}') {
            self.at += 1;
            return Ok(builder.finish());
        }
        loop {
            self.skip_spaces();
            match self.peek() {
                None => return Err(self.malformed("Unexpected end of input.")),
                Some('{') if builder.items.is_empty() => {
                    rows.push(self.level(depth + 1)?);
                    self.skip_spaces();
                }
                Some('{') => return Err(self.malformed("Unexpected \"{\" character.")),
                Some(',') => return Err(self.malformed("Unexpected \",\" character.")),
                Some('}') => return Err(self.malformed("Unexpected \"}\" character.")),
                Some(_) if !rows.is_empty() => return Err(self.malformed("Unexpected array element.")),
                Some('"') => {
                    let item = self.quoted_item()?;
                    self.skip_spaces();
                    builder.push(element_from_text(&item, self.element)?)?;
                }
                Some(_) => {
                    let (item, quoted) = self.plain_item()?;
                    let value = if !quoted
                        && item.eq_ignore_ascii_case("null")
                        && crate::postgresql_settings::arrays_have_nulls()
                    {
                        Value::Null
                    } else {
                        element_from_text(&item, self.element)?
                    };
                    builder.push(value)?;
                }
            }
            match self.peek() {
                Some(',') => self.at += 1,
                Some('}') => {
                    self.at += 1;
                    break;
                }
                None => return Err(self.malformed("Unexpected end of input.")),
                Some(_) => return Err(self.malformed("Unexpected array element.")),
            }
        }
        if rows.is_empty() {
            return Ok(builder.finish());
        }
        crate::array_dimensions::stacked(self.element, rows).map_err(|_| {
            self.malformed("Multidimensional arrays must have sub-arrays with matching dimensions.")
        })
    }
}

pub(crate) fn parse_text(text: &str, element: ArrayElement) -> SqlResult<ArrayValue> {
    let mut reader = ArrayText {
        text,
        characters: text.chars().collect(),
        at: 0,
        element,
    };
    reader.skip_spaces();
    let bounds = if reader.peek() == Some('[') {
        let (bounds, next) = dimension_bounds(text, &reader.characters, reader.at)?;
        reader.at = next;
        reader.skip_spaces();
        Some(bounds)
    } else {
        None
    };
    if reader.peek() != Some('{') {
        return Err(malformed(
            text,
            "Array value must start with \"{\" or dimension information.",
        ));
    }
    let mut array = reader.level(1)?;
    reader.skip_spaces();
    if reader.at < reader.characters.len() {
        return Err(malformed(text, "Junk after closing right brace."));
    }
    if let Some(bounds) = bounds {
        let shape = crate::array_dimensions::dimensions(&array);
        let declared: Vec<usize> = bounds
            .iter()
            .map(|(lower, upper)| usize::try_from(i64::from(*upper) - i64::from(*lower) + 1).unwrap_or(0))
            .collect();
        let found: Vec<usize> = shape.iter().map(|(_, length)| *length).collect();
        if declared != found {
            return Err(malformed(
                text,
                "Specified array dimensions do not match array contents.",
            ));
        }
        let lowers: Vec<i32> = bounds.iter().map(|(lower, _)| *lower).collect();
        crate::array_dimensions::set_lower_bounds(&mut array, &lowers);
    }
    Ok(array)
}

fn dimension_number(text: &str, characters: &[char], at: &mut usize) -> SqlResult<i32> {
    while characters.get(*at).copied().is_some_and(is_array_space) {
        *at += 1;
    }
    let start = *at;
    if matches!(characters.get(*at), Some('+' | '-')) {
        *at += 1;
    }
    let digits_start = *at;
    while characters.get(*at).is_some_and(char::is_ascii_digit) {
        *at += 1;
    }
    if *at == digits_start {
        return Err(malformed(
            text,
            "\"[\" must introduce explicitly-specified array dimensions.",
        ));
    }
    let number: String = characters
        .get(start..*at)
        .unwrap_or_default()
        .iter()
        .collect();
    let parsed = number.parse::<i32>().map_err(|_| {
        SqlError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            "array bound is out of integer range",
        )
    })?;
    while characters.get(*at).copied().is_some_and(is_array_space) {
        *at += 1;
    }
    Ok(parsed)
}

fn dimension_bounds(
    text: &str,
    characters: &[char],
    start: usize,
) -> SqlResult<(Vec<(i32, i32)>, usize)> {
    let mut at = start;
    let mut bounds = Vec::new();
    loop {
        at += 1;
        let first = dimension_number(text, characters, &mut at)?;
        let (lower, upper) = if characters.get(at) == Some(&':') {
            at += 1;
            (first, dimension_number(text, characters, &mut at)?)
        } else {
            (1, first)
        };
        if characters.get(at) != Some(&']') {
            return Err(malformed(text, "Missing \"]\" after array dimensions."));
        }
        at += 1;
        if upper < lower {
            return Err(SqlError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                "upper bound cannot be less than lower bound",
            ));
        }
        bounds.push((lower, upper));
        if bounds.len() > crate::array_dimensions::MOST_DIMENSIONS {
            return Err(SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!(
                    "number of array dimensions exceeds the maximum allowed ({})",
                    crate::array_dimensions::MOST_DIMENSIONS
                ),
            ));
        }
        while characters.get(at).copied().is_some_and(is_array_space) {
            at += 1;
        }
        match characters.get(at) {
            Some('[') => {}
            Some('=') => return Ok((bounds, at + 1)),
            _ => return Err(malformed(text, "Missing \"=\" after array dimensions.")),
        }
    }
}

pub(crate) fn convert_to(
    value: Value,
    element: ArrayElement,
    conversion: Conversion,
) -> SqlResult<Value> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Array(array) if crate::array_dimensions::is_nested(&array) => {
            let lower_bound = array.lower_bound;
            let rows = array
                .items
                .into_iter()
                .map(|item| match convert_to(item, element, conversion)? {
                    Value::Array(row) => Ok(*row),
                    _ => Err(nested_in_one_dimension()),
                })
                .collect::<SqlResult<Vec<ArrayValue>>>()?;
            let mut converted = crate::array_dimensions::stacked(element, rows)?;
            converted.lower_bound = lower_bound;
            Ok(Value::Array(Box::new(converted)))
        }
        Value::Array(array) => {
            let mut builder = ArrayBuilder::new(element);
            for item in array.items {
                let converted = element_value(item, element, conversion)?;
                builder.push(converted)?;
            }
            let mut converted = builder.finish();
            converted.lower_bound = array.lower_bound;
            Ok(Value::Array(Box::new(converted)))
        }
        Value::Text(text) if conversion == Conversion::Explicit => {
            parse_array_text(&text, element).map(|array| Value::Array(Box::new(array)))
        }
        Value::Bpchar(text) if conversion == Conversion::Explicit => {
            parse_array_text(crate::types::without_trailing_spaces(&text), element)
                .map(|array| Value::Array(Box::new(array)))
        }
        other => Err(SqlError::new(
            SqlState::CANNOT_COERCE,
            format!(
                "cannot cast type {} to {}",
                other.type_name(),
                element.type_name()
            ),
        )),
    }
}

pub(crate) fn compare(left: &ArrayValue, right: &ArrayValue) -> Ordering {
    for (a, b) in left.items.iter().zip(&right.items) {
        let ordering = match (a.is_null(), b.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => compare_values(a, b),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.items
        .len()
        .cmp(&right.items.len())
        .then(left.lower_bound.cmp(&right.lower_bound))
}

pub(crate) fn equality_key_of(out: &mut Vec<u8>, array: &ArrayValue) {
    out.push(15);
    out.extend_from_slice(&(array.items.len() as u64).to_le_bytes());
    out.extend_from_slice(&array.lower_bound.to_le_bytes());
    for item in &array.items {
        equality_key(out, item);
    }
}

pub(crate) fn encode_stored(array: &ArrayValue) -> Vec<u8> {
    if array.element == ArrayElement::Record {
        return encode_stored_records(array);
    }
    let text = if crate::array_dimensions::is_nested(array) {
        format_text(array)
    } else {
        format_items(&array.items)
    };
    let mut out = Vec::with_capacity(4 + text.len());
    out.extend_from_slice(&array.lower_bound.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

pub(crate) fn decode_stored(bytes: &[u8], element: ArrayElement) -> Option<ArrayValue> {
    if element == ArrayElement::Record {
        return decode_stored_records(bytes);
    }
    let (bound, text) = bytes.split_first_chunk::<4>()?;
    let text = std::str::from_utf8(text).ok()?;
    let mut array = parse_text(text, element).ok()?;
    array.lower_bound = i32::from_le_bytes(*bound);
    Some(array)
}

fn encode_stored_records(array: &ArrayValue) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&array.lower_bound.to_le_bytes());
    out.extend_from_slice(&(array.items.len() as u64).to_le_bytes());
    crate::encoding::encode_row_into(&mut out, &array.items);
    out
}

fn decode_stored_records(bytes: &[u8]) -> Option<ArrayValue> {
    let (bound, rest) = bytes.split_first_chunk::<4>()?;
    let (count, row) = rest.split_first_chunk::<8>()?;
    let count = usize::try_from(u64::from_le_bytes(*count)).ok()?;
    if count > row.len() {
        return None;
    }
    let column = crate::encoding::Column {
        name: String::new(),
        sql_type: SqlType::Defined(DefinedType::RECORD),
        not_null: false,
        default: None,
        auto_increment: false,
    };
    let columns = vec![column; count];
    let items = crate::encoding::decode_row(row, &columns).ok()?;
    if items.len() != count {
        return None;
    }
    let mut array = ArrayValue::new(ArrayElement::Record, items);
    array.lower_bound = i32::from_le_bytes(*bound);
    Some(array)
}

fn array_of(value: &Value) -> Option<&ArrayValue> {
    match value {
        Value::Array(array) => Some(array),
        _ => None,
    }
}

fn integer(value: i64) -> SqlResult<Value> {
    crate::types::integer_value(value, SqlType::Integer)
}

fn joined(array: &ArrayValue, separator: &str, null_text: Option<&str>) -> SqlResult<Value> {
    let mut out = String::new();
    let mut first = true;
    for item in crate::array_dimensions::leaves(array) {
        let text = match item.to_text() {
            Some(text) => text,
            None => match null_text {
                Some(shown) => shown.to_owned(),
                None => continue,
            },
        };
        let separator_bytes = if first { 0 } else { separator.len() };
        crate::memory::check_value_bytes(
            out.len()
                .saturating_add(separator_bytes)
                .saturating_add(text.len()),
        )?;
        if !first {
            out.push_str(separator);
        }
        out.push_str(&text);
        first = false;
    }
    Ok(Value::Text(out))
}

fn same_item(left: &Value, right: &Value) -> SqlResult<bool> {
    match (left.is_null(), right.is_null()) {
        (true, true) => Ok(true),
        (true, false) | (false, true) => Ok(false),
        (false, false) => Ok(compare_truth(left, right, "=")?.unwrap_or(false)),
    }
}

/// `outer @> inner` of two arrays: whether every element of `inner` is one of `outer`'s. A
/// NULL element is in no array.
pub(crate) fn contains(outer: &ArrayValue, inner: &ArrayValue) -> bool {
    let have = crate::array_dimensions::leaves(outer);
    crate::array_dimensions::leaves(inner).into_iter().all(|wanted| {
        !wanted.is_null()
            && have
                .iter()
                .any(|item| !item.is_null() && crate::types::compare_values(item, wanted) == Ordering::Equal)
    })
}

fn array_value(element: ArrayElement, items: Vec<Value>) -> SqlResult<Value> {
    crate::memory::check_value_bytes(items.len().saturating_mul(8))?;
    Ok(Value::Array(Box::new(ArrayValue::new(element, items))))
}

fn sorted(array: &ArrayValue, descending: bool, nulls_first: bool) -> SqlResult<Value> {
    let mut items = array.items.clone();
    items.sort_by(|left, right| match (left.is_null(), right.is_null()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) if nulls_first => std::cmp::Ordering::Less,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) if nulls_first => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        _ if descending => crate::types::compare_values(right, left),
        _ => crate::types::compare_values(left, right),
    });
    let mut arranged = ArrayValue::new(array.element, items);
    arranged.lower_bound = array.lower_bound;
    Ok(Value::Array(Box::new(arranged)))
}

fn shuffled(array: &ArrayValue, count: usize) -> SqlResult<Value> {
    let mut items = array.items.clone();
    for at in 0..count.min(items.len()) {
        let remaining = items.len() - at;
        let pick = (crate::math_functions::random_double()? * remaining as f64) as usize;
        items.swap(at, at + pick.min(remaining - 1));
    }
    items.truncate(count);
    array_value(array.element, items)
}

fn element_of_value(value: &Value) -> ArrayElement {
    value.sql_type().and_then(ArrayElement::of).unwrap_or(ArrayElement::Text)
}

pub(crate) fn split_text(text: &str, delimiter: Option<&str>, null_text: Option<&str>) -> Vec<Value> {
    let pieces: Vec<String> = match delimiter {
        _ if text.is_empty() => Vec::new(),
        None => text.chars().map(String::from).collect(),
        Some("") => vec![text.to_owned()],
        Some(delimiter) => text.split(delimiter).map(str::to_owned).collect(),
    };
    pieces
        .into_iter()
        .map(|piece| if null_text == Some(piece.as_str()) { Value::Null } else { Value::Text(piece) })
        .collect()
}

fn editing_function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let result = match (name, values) {
        ("array_append", [Value::Null, Value::Null]) | ("array_prepend", [Value::Null, Value::Null]) => Ok(Value::Null),
        ("array_append", [Value::Null, item]) | ("array_prepend", [item, Value::Null]) => {
            array_value(element_of_value(item), vec![item.clone()])
        }
        ("array_append", [Value::Array(array), _]) | ("array_prepend", [_, Value::Array(array)])
            if crate::array_dimensions::is_nested(array) =>
        {
            Err(SqlError::new(SqlState::DATA_EXCEPTION, "argument must be empty or one-dimensional array"))
        }
        ("array_append", [Value::Array(array), item]) => {
            let mut items = array.items.clone();
            items.push(item.clone());
            array_value(array.element, items)
        }
        ("array_prepend", [item, Value::Array(array)]) => {
            let mut items = Vec::with_capacity(array.items.len() + 1);
            items.push(item.clone());
            items.extend(array.items.iter().cloned());
            array_value(array.element, items)
        }
        ("array_cat", [Value::Null, other]) | ("array_cat", [other, Value::Null]) => Ok(other.clone()),
        ("array_cat", [Value::Array(left), Value::Array(right)])
            if crate::array_dimensions::is_nested(left) || crate::array_dimensions::is_nested(right) =>
        {
            crate::array_dimensions::concatenated(left.element, left, right).map(|joined| Value::Array(Box::new(joined)))
        }
        ("array_cat", [Value::Array(left), Value::Array(right)]) => {
            array_value(left.element, left.items.iter().chain(&right.items).cloned().collect())
        }
        ("array_remove" | "array_replace" | "array_position" | "array_positions" | "trim_array" | "array_reverse" | "array_dims", [Value::Null, ..]) => {
            Ok(Value::Null)
        }
        ("array_remove", [Value::Array(array), removed]) => {
            let mut kept = Vec::with_capacity(array.items.len());
            for item in &array.items {
                match same_item(item, removed) {
                    Ok(true) => {}
                    Ok(false) => kept.push(item.clone()),
                    Err(error) => return Some(Err(error)),
                }
            }
            array_value(array.element, kept)
        }
        ("array_replace", [Value::Array(array), from, to]) => {
            let mut replaced = Vec::with_capacity(array.items.len());
            for item in &array.items {
                match same_item(item, from) {
                    Ok(true) => replaced.push(to.clone()),
                    Ok(false) => replaced.push(item.clone()),
                    Err(error) => return Some(Err(error)),
                }
            }
            array_value(array.element, replaced)
        }
        ("array_position", [Value::Array(array), wanted, rest @ ..]) => {
            let start = match rest.first() {
                None => array.lower_bound,
                Some(Value::Null) => return Some(Ok(Value::Null)),
                Some(start) => match start.as_integer().and_then(|start| i32::try_from(start).ok()) {
                    Some(start) => start,
                    None => return Some(Err(SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "initial position must not be null"))),
                },
            };
            let mut found = Value::Null;
            for (at, item) in array.items.iter().enumerate() {
                let subscript = array.lower_bound.saturating_add(i32::try_from(at).unwrap_or(i32::MAX));
                if subscript < start {
                    continue;
                }
                match same_item(item, wanted) {
                    Ok(true) => {
                        found = Value::Integer(subscript);
                        break;
                    }
                    Ok(false) => {}
                    Err(error) => return Some(Err(error)),
                }
            }
            Ok(found)
        }
        ("array_positions", [Value::Array(array), wanted]) => {
            let mut found = Vec::new();
            for (at, item) in array.items.iter().enumerate() {
                match same_item(item, wanted) {
                    Ok(true) => found.push(Value::Integer(array.lower_bound.saturating_add(i32::try_from(at).unwrap_or(i32::MAX)))),
                    Ok(false) => {}
                    Err(error) => return Some(Err(error)),
                }
            }
            array_value(ArrayElement::Integer, found)
        }
        ("trim_array", [Value::Array(array), count]) => {
            let length = array.items.len();
            match count.as_integer().and_then(|count| usize::try_from(count).ok()).filter(|count| *count <= length) {
                Some(count) => array_value(array.element, array.items[..length - count].to_vec()),
                None if count.is_null() => Ok(Value::Null),
                None => Err(SqlError::new(
                    SqlState::ARRAY_SUBSCRIPT_ERROR,
                    format!("number of elements to trim must be between 0 and {length}"),
                )),
            }
        }
        ("array_reverse", [Value::Array(array)]) => array_value(array.element, array.items.iter().rev().cloned().collect()),
        ("array_sort", [array, flags @ ..]) if flags.len() <= 2 => {
            if array.is_null() || flags.iter().any(Value::is_null) {
                return Some(Ok(Value::Null));
            }
            let flag = |at: usize| flags.get(at).map(|flag| matches!(flag, Value::Boolean(true)));
            let Value::Array(array) = array else {
                return None;
            };
            let descending = flag(0).unwrap_or(false);
            sorted(array, descending, flag(1).unwrap_or(descending))
        }
        ("array_fill", [_, Value::Null, ..]) => Err(SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "dimension array or low bound array cannot be null")),
        ("array_fill", [item, Value::Array(dimensions), rest @ ..]) if rest.len() <= 1 => {
            let lengths: Vec<Option<i64>> = dimensions.items.iter().map(Value::as_integer).collect();
            let bounds: Vec<Option<i64>> = match rest.first() {
                Some(Value::Array(bounds)) => bounds.items.iter().map(Value::as_integer).collect(),
                Some(Value::Null) => return Some(Err(SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "dimension array or low bound array cannot be null"))),
                _ => vec![Some(1)],
            };
            if lengths.len() > 1 {
                if lengths.len() != bounds.len() && bounds.len() != 1 {
                    return Some(Err(SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "wrong number of array subscripts")));
                }
                let mut shape = Vec::with_capacity(lengths.len());
                for (at, length) in lengths.iter().enumerate() {
                    let lower = if bounds.len() == 1 { Some(1) } else { bounds.get(at).copied().flatten() };
                    match (length.and_then(|length| usize::try_from(length).ok()), lower.and_then(|lower| i32::try_from(lower).ok())) {
                        (Some(length), Some(lower)) => shape.push((lower, length)),
                        _ => return Some(Err(SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "array size must be a non-negative number"))),
                    }
                }
                let count = shape.iter().map(|(_, length)| *length).fold(1usize, usize::saturating_mul);
                if let Err(error) = crate::memory::check_value_bytes(count.saturating_mul(8)) {
                    return Some(Err(error));
                }
                let element = if item.is_null() { ArrayElement::Text } else { element_of_value(item) };
                return Some(
                    crate::array_dimensions::from_leaves(element, &shape, vec![item.clone(); count])
                        .map(|filled| Value::Array(Box::new(filled))),
                );
            }
            match (lengths.as_slice(), bounds.as_slice()) {
                ([Some(length)], [Some(lower)]) if *length >= 0 => match i32::try_from(*lower) {
                    Ok(lower) => {
                        let count = usize::try_from(*length).unwrap_or(0);
                        if let Err(error) = crate::memory::check_value_bytes(count.saturating_mul(8)) {
                            return Some(Err(error));
                        }
                        let element = if item.is_null() { ArrayElement::Text } else { element_of_value(item) };
                        let mut filled = ArrayValue::new(element, vec![item.clone(); count]);
                        filled.lower_bound = lower;
                        Ok(Value::Array(Box::new(filled)))
                    }
                    Err(_) => Err(SqlError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "array lower bound is too large")),
                },
                ([_], [_]) => Err(SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "array size must be a non-negative number")),
                _ => Err(SqlError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "wrong number of array subscripts")),
            }
        }
        ("array_shuffle" | "array_sample", [Value::Null, ..]) => Ok(Value::Null),
        ("array_shuffle", [Value::Array(array)]) => shuffled(array, array.items.len()),
        ("array_sample", [Value::Array(array), count]) => match count.as_integer().and_then(|count| usize::try_from(count).ok()) {
            Some(count) if count <= array.items.len() => shuffled(array, count),
            _ => Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("sample size must be between 0 and {}", array.items.len()),
            )),
        },
        ("array_dims", [Value::Array(array)]) => Ok(crate::array_dimensions::dimensions_text(array).map_or(Value::Null, Value::Text)),
        ("string_to_array", [Value::Null, ..]) => Ok(Value::Null),
        ("string_to_array", [text, delimiter, rest @ ..]) if rest.len() <= 1 => {
            let Some(text) = text.to_text() else {
                return Some(Ok(Value::Null));
            };
            let delimiter = delimiter.to_text();
            let null_text = rest.first().and_then(Value::to_text);
            array_value(ArrayElement::Text, split_text(&text, delimiter.as_deref(), null_text.as_deref()))
        }
        _ => return None,
    };
    Some(result)
}

pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if let Some(result) = editing_function(name, values) {
        return Some(result);
    }
    let known = matches!(
        name,
        "array_to_string"
            | "array_length"
            | "array_upper"
            | "array_lower"
            | "array_ndims"
            | "cardinality"
            | "array_subscript"
            | "array_slice"
    );
    if !known {
        return None;
    }
    if values.first().is_some_and(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    let array = array_of(values.first()?)?;
    Some(match (name, &values[1..]) {
        ("array_to_string", [Value::Null] | [Value::Null, _]) => Ok(Value::Null),
        ("array_to_string", [separator]) => joined(array, separator.character_text()?, None),
        ("array_to_string", [separator, null_text]) => joined(
            array,
            separator.character_text()?,
            null_text.character_text(),
        ),
        ("array_length" | "array_upper" | "array_lower", [dimension]) => {
            let Some(dimension) = dimension.as_integer() else {
                return if dimension.is_null() { Some(Ok(Value::Null)) } else { None };
            };
            let shape = crate::array_dimensions::dimensions(array);
            match usize::try_from(dimension).ok().and_then(|dimension| dimension.checked_sub(1)).and_then(|at| shape.get(at)) {
                Some((lower, length)) => match name {
                    "array_length" => integer(*length as i64),
                    "array_upper" => integer(i64::from(*lower) + *length as i64 - 1),
                    _ => integer(i64::from(*lower)),
                },
                None => Ok(Value::Null),
            }
        }
        ("array_ndims", []) if array.items.is_empty() => Ok(Value::Null),
        ("array_ndims", []) => integer(crate::array_dimensions::dimensions(array).len() as i64),
        ("cardinality", []) => integer(crate::array_dimensions::leaf_count(array) as i64),
        ("array_subscript", subscripts) if subscripts.iter().any(Value::is_null) => Ok(Value::Null),
        ("array_subscript", [subscript]) if !crate::array_dimensions::is_nested(array) => subscripted(array, subscript),
        ("array_subscript", subscripts) if !subscripts.is_empty() => subscripts
            .iter()
            .map(|subscript| subscript_number(subscript).map(i64::from))
            .collect::<SqlResult<Vec<i64>>>()
            .map(|subscripts| crate::array_dimensions::element_at(array, &subscripts)),
        ("array_slice", bounds) if bounds.iter().any(Value::is_null) => Ok(Value::Null),
        ("array_slice", [low, high]) if !crate::array_dimensions::is_nested(array) => sliced(array, low, high),
        ("array_slice", bounds) if !bounds.is_empty() && bounds.len().is_multiple_of(2) => bounds
            .chunks(2)
            .map(|pair| Ok((slice_bound(&pair[0])?, slice_bound(&pair[1])?)))
            .collect::<SqlResult<Vec<(i64, i64)>>>()
            .map(|ranges| Value::Array(Box::new(crate::array_dimensions::sliced(array, &ranges)))),
        _ => return None,
    })
}

fn slice_bound(value: &Value) -> SqlResult<i64> {
    let whole = match value {
        Value::Numeric(number) => number.to_i128_rounded(),
        other => other.as_integer().map(i128::from),
    };
    whole
        .and_then(|whole| i64::try_from(whole).ok())
        .ok_or_else(|| SqlError::new(SqlState::DATATYPE_MISMATCH, "array subscript must have type integer"))
}

fn sliced(array: &ArrayValue, low: &Value, high: &Value) -> SqlResult<Value> {
    let (low, high) = (slice_bound(low)?, slice_bound(high)?);
    let first = i64::from(array.lower_bound);
    let last = first + array.items.len() as i64 - 1;
    let (from, to) = (low.max(first), high.min(last));
    let items = if from > to {
        Vec::new()
    } else {
        let start = usize::try_from(from - first).unwrap_or(0);
        let end = usize::try_from(to - first).unwrap_or(0);
        array.items[start..=end].to_vec()
    };
    Ok(Value::Array(Box::new(ArrayValue::new(array.element, items))))
}

fn subscripted(array: &ArrayValue, subscript: &Value) -> SqlResult<Value> {
    let subscript = subscript_number(subscript)?;
    let index = i64::from(subscript) - i64::from(array.lower_bound);
    Ok(usize::try_from(index)
        .ok()
        .and_then(|index| array.items.get(index))
        .cloned()
        .unwrap_or(Value::Null))
}

fn subscript_number(subscript: &Value) -> SqlResult<i32> {
    let whole = match subscript {
        Value::Numeric(number) => number.to_i128_rounded(),
        other => match other.as_integer() {
            Some(whole) => Some(i128::from(whole)),
            None => {
                return Err(SqlError::new(
                    SqlState::DATATYPE_MISMATCH,
                    "array subscript must have type integer",
                ));
            }
        },
    };
    whole
        .and_then(|whole| i32::try_from(whole).ok())
        .ok_or_else(|| crate::types::out_of_range(SqlType::Integer))
}

fn is_unknown(expr: &Expr) -> bool {
    matches!(
        expr.kind,
        ExprKind::Literal(Literal::String(_) | Literal::Null)
    )
}

fn common_element_type(arguments: &[Expr], scope: Scope<'_>) -> Option<Option<SqlType>> {
    let mut common: Option<SqlType> = None;
    for argument in arguments {
        if is_unknown(argument) {
            continue;
        }
        let found = crate::typing::static_type(argument, scope)?;
        common = Some(match common {
            None => found,
            Some(known) => crate::set_operations::common_type(known, found)?,
        });
    }
    Some(common)
}

pub(crate) fn construct(
    evaluator: &Evaluator<'_>,
    arguments: &[Expr],
    target: Option<ArrayElement>,
) -> SqlResult<Value> {
    let element = match target {
        Some(element) => element,
        None => {
            let sql_type = match common_element_type(arguments, evaluator.scope) {
                Some(Some(sql_type)) => sql_type,
                Some(None) if !arguments.is_empty() => SqlType::Text,
                Some(None) => {
                    return Err(SqlError::new(
                        SqlState::INDETERMINATE_DATATYPE,
                        "cannot determine type of empty array",
                    )
                    .with_hint(
                        "Explicitly cast to the desired type, for example ARRAY[]::integer[].",
                    ));
                }
                None => {
                    return construct_from_values(evaluator, arguments);
                }
            };
            if let SqlType::Array(element) = sql_type {
                return construct_rows(evaluator, arguments, element);
            }
            ArrayElement::required(sql_type)?
        }
    };
    let mut builder = ArrayBuilder::new(element);
    for argument in arguments {
        let value = evaluator.eval(argument, Some(element.sql_type()))?;
        builder.push(value)?;
    }
    Ok(Value::Array(Box::new(builder.finish())))
}

pub(crate) fn cast_constructor(
    evaluator: &Evaluator<'_>,
    constructor: &Expr,
    element: ArrayElement,
) -> Option<SqlResult<Value>> {
    let ExprKind::Function { arguments, .. } = &constructor.kind else {
        return None;
    };
    if arguments.iter().all(is_unknown) {
        return Some(construct(evaluator, arguments, Some(element)));
    }
    Some(
        construct(evaluator, arguments, None)
            .and_then(|built| convert(built, SqlType::Array(element), Conversion::Explicit)),
    )
}

fn rows_of(values: Vec<Value>, element: ArrayElement) -> SqlResult<Value> {
    let rows = values
        .into_iter()
        .filter(|value| !value.is_null())
        .map(|value| match convert_to(value, element, Conversion::Assignment)? {
            Value::Array(row) => Ok(*row),
            _ => Err(nested_in_one_dimension()),
        })
        .collect::<SqlResult<Vec<ArrayValue>>>()?;
    Ok(Value::Array(Box::new(crate::array_dimensions::stacked(element, rows)?)))
}

fn construct_rows(evaluator: &Evaluator<'_>, arguments: &[Expr], element: ArrayElement) -> SqlResult<Value> {
    let values = arguments
        .iter()
        .map(|argument| evaluator.eval(argument, Some(SqlType::Array(element))))
        .collect::<SqlResult<Vec<Value>>>()?;
    rows_of(values, element)
}

fn construct_from_values(evaluator: &Evaluator<'_>, arguments: &[Expr]) -> SqlResult<Value> {
    let mut values = Vec::with_capacity(arguments.len());
    let mut common: Option<SqlType> = None;
    let mut held = crate::memory::RowBytes::default();
    for argument in arguments {
        let value = evaluator.eval(argument, common)?;
        held.add(&value)?;
        if let Some(found) = value.sql_type() {
            common = Some(match common {
                None => found,
                Some(known) => {
                    crate::set_operations::common_type(known, found).ok_or_else(|| {
                        SqlError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!(
                                "ARRAY types {} and {} cannot be matched",
                                known.name(),
                                found.name()
                            ),
                        )
                    })?
                }
            });
        }
        values.push(value);
    }
    let sql_type = common.unwrap_or(SqlType::Text);
    if let SqlType::Array(element) = sql_type {
        return rows_of(values, element);
    }
    let mut builder = ArrayBuilder::new(ArrayElement::required(sql_type)?);
    for value in values {
        builder.push(value)?;
    }
    Ok(Value::Array(Box::new(builder.finish())))
}

pub(crate) fn from_rows(values: Vec<Value>, sql_type: Option<SqlType>) -> SqlResult<Value> {
    let sql_type = sql_type
        .or_else(|| values.iter().find_map(Value::sql_type))
        .unwrap_or(SqlType::Text);
    if let SqlType::Array(element) = sql_type {
        return rows_of(values, element);
    }
    let mut builder = ArrayBuilder::new(ArrayElement::required(sql_type)?);
    for value in values {
        builder.push(value)?;
    }
    Ok(Value::Array(Box::new(builder.finish())))
}

fn requires_array(position: usize) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        "op ANY/ALL (array) requires array on right side",
    )
    .at(position)
}

pub(crate) fn quantified(
    evaluator: &Evaluator<'_>,
    arguments: &[Expr],
    all: bool,
) -> SqlResult<Value> {
    let [left, array, operator] = arguments else {
        return Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "a quantified comparison is missing an operand",
        ));
    };
    let ExprKind::Literal(Literal::String(symbol)) = &operator.kind else {
        return Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "a quantified comparison is missing its operator",
        ));
    };
    let (left_value, array_value) = if is_unknown(left) && !is_unknown(array) {
        let array_value = evaluator.eval(array, None)?;
        let hint = array_of(&array_value).map(|found| found.element.sql_type());
        (evaluator.eval(left, hint)?, array_value)
    } else {
        let left_value = evaluator.eval(left, None)?;
        let hint = left_value
            .sql_type()
            .or_else(|| evaluator.declared_type(left))
            .and_then(ArrayElement::of)
            .map(SqlType::Array);
        (left_value, evaluator.eval(array, hint)?)
    };
    let items = match &array_value {
        Value::Null => return Ok(Value::Null),
        Value::Array(found) => &found.items,
        _ => return Err(requires_array(array.position)),
    };
    let mut result = Some(all);
    for item in items {
        let truth = compare_truth(&left_value, item, symbol)?;
        result = if all {
            and(result, truth)
        } else {
            or(result, truth)
        };
        if result == Some(!all) {
            break;
        }
    }
    Ok(truth_value(result))
}

fn no_concatenation(left: &str, right: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("operator does not exist: {left} || {right}"),
    )
    .with_hint(
        "No operator matches the given name and argument types. You might need to add explicit type casts.",
    )
}

#[derive(Clone, Copy)]
enum Operand {
    Array(ArrayElement),
    Element(SqlType),
    Unknown,
}

impl Operand {
    fn of(value: &Value, declared: impl FnOnce() -> Option<SqlType>) -> Self {
        match value {
            Value::Array(array) => Self::Array(array.element),
            Value::Null => match declared() {
                Some(SqlType::Array(element)) => Self::Array(element),
                Some(sql_type) => Self::Element(sql_type),
                None => Self::Unknown,
            },
            value => value
                .sql_type()
                .or_else(declared)
                .map_or(Self::Unknown, Self::Element),
        }
    }

    fn of_type(sql_type: Option<SqlType>) -> Self {
        match sql_type {
            Some(SqlType::Array(element)) => Self::Array(element),
            Some(sql_type) => Self::Element(sql_type),
            None => Self::Unknown,
        }
    }

    fn shown(self) -> String {
        match self {
            Self::Array(element) => element.type_name(),
            Self::Element(sql_type) => sql_type.name(),
            Self::Unknown => "unknown".to_owned(),
        }
    }
}

fn joined_element(first: ArrayElement, second: ArrayElement) -> Option<ArrayElement> {
    let (first_type, second_type) = (first.sql_type(), second.sql_type());
    if first == second || (first_type.is_character() && second_type.is_character()) {
        return Some(first);
    }
    if first_type.is_numeric() && second_type.is_numeric() {
        return crate::set_operations::common_type(first_type, second_type)
            .and_then(ArrayElement::of);
    }
    None
}

fn concatenated_element(left: Operand, right: Operand) -> Option<Option<ArrayElement>> {
    let element_of = |sql_type: SqlType| ArrayElement::of(sql_type);
    Some(match (left, right) {
        (Operand::Array(left), Operand::Array(right)) => joined_element(left, right),
        (Operand::Array(array), Operand::Element(element)) => {
            element_of(element).and_then(|element| joined_element(array, element))
        }
        (Operand::Element(element), Operand::Array(array)) => {
            element_of(element).and_then(|element| joined_element(element, array))
        }
        (Operand::Array(array), Operand::Unknown) | (Operand::Unknown, Operand::Array(array)) => {
            Some(array)
        }
        _ => return None,
    })
}

pub(crate) fn concatenation(
    evaluator: &Evaluator<'_>,
    (left, left_concatenated): (&Expr, Concatenated),
    (right, right_concatenated): (&Expr, Concatenated),
) -> SqlResult<Concatenated> {
    let operand = |expr: &Expr, concatenated: &Concatenated| {
        if is_unknown(expr) {
            return Operand::Unknown;
        }
        Operand::of(&concatenated.value, || match concatenated.array_element {
            Some(element) => Some(SqlType::Array(element)),
            None => evaluator
                .declared_type(expr)
                .or_else(|| crate::typing::static_type(expr, evaluator.scope)),
        })
    };
    let left_operand = operand(left, &left_concatenated);
    let right_operand = operand(right, &right_concatenated);
    let (left_value, right_value) = (left_concatenated.value, right_concatenated.value);
    let array_type = match (left_operand, right_operand) {
        (Operand::Array(element), _) | (_, Operand::Array(element)) => SqlType::Array(element),
        _ => {
            return Err(no_concatenation(
                &left_operand.shown(),
                &right_operand.shown(),
            ));
        }
    };
    let reread = |expr: &Expr, value: Value| {
        if is_unknown(expr) && !value.is_null() {
            evaluator.eval(expr, Some(array_type))
        } else {
            Ok(value)
        }
    };
    let left_value = reread(left, left_value)?;
    let right_value = reread(right, right_value)?;
    let left_operand = match left_operand {
        Operand::Unknown => Operand::of(&left_value, || None),
        known => known,
    };
    let right_operand = match right_operand {
        Operand::Unknown => Operand::of(&right_value, || None),
        known => known,
    };
    let Some(Some(element)) = concatenated_element(left_operand, right_operand) else {
        return Err(no_concatenation(
            &left_operand.shown(),
            &right_operand.shown(),
        ));
    };
    concatenate(
        element,
        (left_operand, left_value),
        (right_operand, right_value),
    )
    .map(|value| Concatenated {
        value,
        array_element: Some(element),
    })
}

fn concatenate(
    element: ArrayElement,
    left: (Operand, Value),
    right: (Operand, Value),
) -> SqlResult<Value> {
    let is_array = |operand: Operand| matches!(operand, Operand::Array(_) | Operand::Unknown);
    if left.1.is_null() && right.1.is_null() && is_array(left.0) && is_array(right.0) {
        return Ok(Value::Null);
    }
    let lower_bound = match (&left.1, &right.1) {
        (Value::Array(array), _) if !array.items.is_empty() => array.lower_bound,
        (_, Value::Array(array)) => array.lower_bound,
        _ => 1,
    };
    let mut builder = ArrayBuilder::new(element);
    for (operand, value) in [left, right] {
        match value {
            Value::Array(array) if array.element == element && builder.items.is_empty() => {
                builder.bytes = held_bytes(&array);
                builder.items = array.items;
            }
            Value::Array(array) => {
                for item in array.items {
                    builder.push(item)?;
                }
            }
            Value::Null if is_array(operand) => {}
            value => builder.push(value)?,
        }
    }
    let mut joined = builder.finish();
    check_upper_bound(lower_bound, joined.items.len())?;
    joined.lower_bound = lower_bound;
    Ok(Value::Array(Box::new(joined)))
}

pub(crate) fn function_type(
    name: &str,
    arguments: &[Expr],
    scope: Scope<'_>,
) -> Option<Option<SqlType>> {
    Some(match name {
        "array_constructor" => match common_element_type(arguments, scope) {
            Some(Some(SqlType::Array(element))) => Some(SqlType::Array(element)),
            Some(Some(sql_type)) => ArrayElement::of(sql_type).map(SqlType::Array),
            Some(None) if !arguments.is_empty() => Some(SqlType::Array(ArrayElement::Text)),
            _ => None,
        },
        "array_element_cast" => arguments
            .first()
            .and_then(|array| crate::typing::static_type(array, scope)),
        "array_subscript" => match arguments
            .first()
            .and_then(|array| crate::typing::static_type(array, scope))
        {
            Some(SqlType::Array(element)) => Some(element.sql_type()),
            _ => None,
        },
        "array_slice" => match arguments
            .first()
            .and_then(|array| crate::typing::static_type(array, scope))
        {
            Some(SqlType::Array(element)) => Some(SqlType::Array(element)),
            _ => None,
        },
        "array_any" | "array_all" => Some(SqlType::Boolean),
        "array_append" | "array_cat" | "array_remove" | "array_replace" | "trim_array" | "array_reverse" | "array_shuffle" | "array_sort"
        | "array_sample" => {
            match arguments.first().and_then(|array| crate::typing::static_type(array, scope)) {
                Some(SqlType::Array(element)) => Some(SqlType::Array(element)),
                _ => match arguments.get(1).and_then(|other| crate::typing::static_type(other, scope)) {
                    Some(SqlType::Array(element)) => Some(SqlType::Array(element)),
                    Some(item) if name == "array_append" => ArrayElement::of(item).map(SqlType::Array),
                    _ => None,
                },
            }
        }
        "array_fill" => arguments
            .first()
            .and_then(|item| crate::typing::static_type(item, scope))
            .and_then(ArrayElement::of)
            .map(SqlType::Array),
        "array_prepend" => match arguments.get(1).and_then(|array| crate::typing::static_type(array, scope)) {
            Some(SqlType::Array(element)) => Some(SqlType::Array(element)),
            _ => arguments
                .first()
                .and_then(|item| crate::typing::static_type(item, scope))
                .and_then(ArrayElement::of)
                .map(SqlType::Array),
        },
        "array_position" => Some(SqlType::Integer),
        "array_positions" => Some(SqlType::Array(ArrayElement::Integer)),
        "array_dims" => Some(SqlType::Text),
        "string_to_array" => Some(SqlType::Array(ArrayElement::Text)),
        "array_to_string" => Some(SqlType::Text),
        "array_length" | "array_upper" | "array_lower" | "array_ndims" | "cardinality" => {
            Some(SqlType::Integer)
        }
        _ => return None,
    })
}

pub(crate) fn element_cast(evaluator: &Evaluator<'_>, arguments: &[Expr]) -> SqlResult<Value> {
    let [array, element_target] = arguments else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            "function array_element_cast() does not exist",
        ));
    };
    let ExprKind::Cast {
        sql_type: element_type,
        ..
    } = element_target.kind
    else {
        return evaluator.eval(array, None);
    };
    match evaluator.eval(array, None)? {
        Value::Array(mut array) => {
            for item in &mut array.items {
                if !item.is_null() {
                    *item = convert(
                        std::mem::replace(item, Value::Null),
                        element_type,
                        Conversion::Explicit,
                    )?;
                }
            }
            Ok(Value::Array(array))
        }
        other => Ok(other),
    }
}

pub(crate) fn concat_type(left: Option<SqlType>, right: Option<SqlType>) -> Option<SqlType> {
    let (left, right) = (Operand::of_type(left), Operand::of_type(right));
    let first_array = match (left, right) {
        (Operand::Array(element), _) | (_, Operand::Array(element)) => element,
        _ => return None,
    };
    let element = concatenated_element(left, right)
        .flatten()
        .unwrap_or(first_array);
    Some(SqlType::Array(element))
}
