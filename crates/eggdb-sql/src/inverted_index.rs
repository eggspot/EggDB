//! Inverted indexes (#360): the GIN and GiST indexes a query searches through the parts of a
//! value. A row has one entry for each distinct part of its indexed values: a trigram of a
//! text (`gin_trgm_ops`, `gist_trgm_ops`), an element of an array, a lexeme of a `tsvector`,
//! a key or a scalar of a `jsonb` document, or a scalar with the path of keys that leads to it
//! (`jsonb_path_ops`). A condition becomes the parts a matching row must have. The rows that
//! have them hold every match and maybe others, so the condition is checked again on each.

use crate::ast::{BinaryOperator, Expr, ExprKind};
use crate::encoding::{
    IndexDefinition, IndexMethod, TableDefinition, corrupt, decode_row, encode_column_key,
    index_prefix, prefix_end, push_index_prefix,
};
use crate::error::SqlResult;
use crate::eval::{Evaluator, Scope, check_columns};
use crate::index_expressions::KeyValues;
use crate::indexes::{ROW_KEY_PREFIX_LENGTH, row_key_of_entry};
use crate::json::{Json, Node};
use crate::numeric::Numeric;
use crate::plan::{KeyedRowVisitor, column_of};
use crate::regex::{CaseSensitivity, Outline};
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{DefinedType, SqlType, Value};
use eggdb_search::TsQuery;
use std::collections::{BTreeMap, BTreeSet};

const LONGEST_WHOLE_PART: usize = 64;
const KEPT_OF_LONG_PART: usize = 48;
const LONG_PART_MARK: u8 = 0xFF;
const MOST_REQUIRED_PARTS: usize = 32;
const MOST_COUNTED_PARTS: usize = 256;
const MOST_LISTED_ROWS: usize = 1 << 20;
const FIRST_LIST_LIMIT: usize = 1 << 10;
const LIST_LIMIT_GROWTH: usize = 32;
const MOST_ROWS_PROBED: usize = 1 << 13;
const FEW_ROWS: usize = 16;
const COMBINING_DOT_ABOVE: char = '\u{0307}';

const PART: u8 = b'p';
const JSON_KEY: u8 = b'k';
const JSON_VALUE: u8 = b'v';

/// What the entries of an inverted index's column are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvertedKind {
    /// The trigrams of a text.
    Trigram,
    /// The elements of an array.
    Array,
    /// The lexemes of a `tsvector`.
    TextSearch,
    /// The keys and the scalars of a `jsonb` document.
    Jsonb,
    /// The scalars of a `jsonb` document with the paths that lead to them.
    JsonbPath,
    /// The parts the functions of a user's operator class give.
    Own,
}

fn is_text_search_vector(sql_type: SqlType) -> bool {
    sql_type == SqlType::Defined(DefinedType::TSVECTOR)
}

impl InvertedKind {
    const ALL: [Self; 6] = [
        Self::Trigram,
        Self::Array,
        Self::TextSearch,
        Self::Jsonb,
        Self::JsonbPath,
        Self::Own,
    ];

    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Trigram => 1,
            Self::Array => 2,
            Self::TextSearch => 3,
            Self::Jsonb => 4,
            Self::JsonbPath => 5,
            Self::Own => 6,
        }
    }

    pub(crate) fn of_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }

    /// The kind of entries an index by `method` with `operator_class` keeps for a column of
    /// `sql_type`, or `None` when such an index is not searched.
    pub(crate) fn of(
        method: IndexMethod,
        operator_class: Option<&str>,
        sql_type: SqlType,
    ) -> Option<Self> {
        let class = operator_class.map(str::to_ascii_lowercase);
        let kind = match (method, class.as_deref()) {
            (IndexMethod::Gin, Some("gin_trgm_ops"))
            | (IndexMethod::Gist, Some("gist_trgm_ops")) => Self::Trigram,
            (IndexMethod::Gin, Some("jsonb_path_ops")) => Self::JsonbPath,
            (IndexMethod::Gin, None | Some("jsonb_ops")) if sql_type == SqlType::Jsonb => {
                Self::Jsonb
            }
            (IndexMethod::Gin, None | Some("array_ops" | "gin__int_ops")) => Self::Array,
            (IndexMethod::Gin | IndexMethod::Gist, None | Some("tsvector_ops")) => Self::TextSearch,
            _ => return None,
        };
        if kind.fits(sql_type) {
            return Some(kind);
        }
        (kind == Self::Array && class.is_none() && is_text_search_vector(sql_type))
            .then_some(Self::TextSearch)
    }

    /// Whether a column of `sql_type` has parts of this kind.
    pub(crate) fn fits(self, sql_type: SqlType) -> bool {
        match self {
            Self::Trigram => sql_type.is_string(),
            Self::Array => matches!(sql_type, SqlType::Array(_)),
            Self::TextSearch => is_text_search_vector(sql_type),
            Self::Jsonb | Self::JsonbPath => sql_type == SqlType::Jsonb,
            Self::Own => true,
        }
    }

    /// The operator class `CREATE INDEX` must name to get this kind, when it is not the
    /// method's default for the column's type.
    pub(crate) fn operator_class(self, method: IndexMethod) -> Option<&'static str> {
        match self {
            Self::Trigram if method == IndexMethod::Gist => Some("gist_trgm_ops"),
            Self::Trigram => Some("gin_trgm_ops"),
            Self::JsonbPath => Some("jsonb_path_ops"),
            Self::Array | Self::TextSearch | Self::Jsonb | Self::Own => None,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Self::Trigram => "~~",
            Self::Array | Self::Jsonb | Self::JsonbPath => "@>",
            Self::TextSearch => "@@",
            Self::Own => "operator",
        }
    }
}

fn hash_of(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xCBF2_9CE4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3)
    })
}

fn part_key(position: usize, tag: u8, part: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(part.len().min(LONGEST_WHOLE_PART) + 2);
    key.push(position as u8);
    key.push(tag);
    if part.len() <= LONGEST_WHOLE_PART {
        key.extend_from_slice(part);
    } else {
        key.extend_from_slice(&part[..KEPT_OF_LONG_PART]);
        key.push(LONG_PART_MARK);
        key.extend_from_slice(&hash_of(part).to_be_bytes());
    }
    key
}

/// The key of a part a user's operator class gives for the column at `position`.
pub(crate) fn own_part_key(position: usize, part: &[u8]) -> Vec<u8> {
    part_key(position, PART, part)
}

fn scalar_part(value: &Json) -> Option<Vec<u8>> {
    Some(match value {
        Json::Null => vec![b'n'],
        Json::Boolean(flag) => vec![if *flag { b't' } else { b'f' }],
        Json::Number(text) => {
            let mut part = vec![b'#'];
            Numeric::parse(text).ok()?.encode_key(&mut part);
            part
        }
        Json::String(text) => string_part(text),
        Json::Array(_) | Json::Object(_) => return None,
    })
}

fn string_part(text: &str) -> Vec<u8> {
    let mut part = Vec::with_capacity(text.len() + 1);
    part.push(b's');
    part.extend_from_slice(text.as_bytes());
    part
}

fn document_keys(position: usize, value: &Json, out: &mut BTreeSet<Vec<u8>>) {
    match value {
        Json::Object(members) => {
            for (name, member) in crate::json::normalized_members(members) {
                out.insert(part_key(position, JSON_KEY, name.as_bytes()));
                document_keys(position, member, out);
            }
        }
        Json::Array(items) => items
            .iter()
            .for_each(|item| document_keys(position, &item.value, out)),
        scalar => {
            if let Some(part) = scalar_part(scalar) {
                out.insert(part_key(position, JSON_VALUE, &part));
            }
        }
    }
}

fn path_keys(position: usize, value: &Json, path: &mut Vec<u8>, out: &mut BTreeSet<Vec<u8>>) {
    match value {
        Json::Object(members) => {
            for (name, member) in crate::json::normalized_members(members) {
                let length = path.len();
                path.extend_from_slice(&(name.len() as u32).to_be_bytes());
                path.extend_from_slice(name.as_bytes());
                path_keys(position, member, path, out);
                path.truncate(length);
            }
        }
        Json::Array(items) => {
            for item in items {
                path_keys(position, &item.value, path, out);
            }
        }
        scalar => {
            if let Some(part) = scalar_part(scalar) {
                let mut whole = hash_of(path).to_be_bytes().to_vec();
                whole.extend_from_slice(&part);
                out.insert(part_key(position, JSON_VALUE, &whole));
            }
        }
    }
}

fn json_keys(kind: InvertedKind, position: usize, document: &Node, out: &mut BTreeSet<Vec<u8>>) {
    if kind == InvertedKind::JsonbPath {
        path_keys(position, &document.value, &mut Vec::new(), out);
    } else {
        document_keys(position, &document.value, out);
    }
}

fn element_key(position: usize, element: &Value) -> Vec<u8> {
    let mut part = Vec::new();
    crate::types::equality_key(&mut part, element);
    part_key(position, PART, &part)
}

fn value_keys(
    kind: InvertedKind,
    position: usize,
    value: &Value,
    out: &mut BTreeSet<Vec<u8>>,
) -> SqlResult<()> {
    match (kind, value) {
        (InvertedKind::Trigram, Value::Text(text)) => out.extend(
            crate::fuzzy_functions::trigrams(text)
                .iter()
                .map(|trigram| part_key(position, PART, trigram.as_bytes())),
        ),
        (InvertedKind::Array, Value::Array(array)) => out.extend(
            crate::array_dimensions::leaves(array)
                .into_iter()
                .filter(|element| !element.is_null())
                .map(|element| element_key(position, element)),
        ),
        (InvertedKind::TextSearch, value) => out.extend(
            crate::text_search::lexemes_of(value)
                .iter()
                .map(|lexeme| part_key(position, PART, lexeme.as_bytes())),
        ),
        (InvertedKind::Jsonb | InvertedKind::JsonbPath, Value::Jsonb(text)) => {
            json_keys(kind, position, &crate::json::parse(text, true)?, out);
        }
        _ => {}
    }
    Ok(())
}

fn push_part(key: &mut Vec<u8>, part: &[u8]) {
    encode_column_key(key, &Value::Bytea(part.to_vec()), SqlType::Bytea);
}

/// The entries of the inverted `index` for a row with `values`: one for each distinct part of them.
pub(crate) fn entry_keys(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    values: &KeyValues<'_>,
    row_key: &[u8],
) -> SqlResult<Vec<Vec<u8>>> {
    let mut parts = BTreeSet::new();
    for (position, &kind) in index.inverted.iter().enumerate() {
        if kind == InvertedKind::Own {
            let found = crate::extension_indexes::parts_of_value(
                reader,
                index,
                position,
                values.at(position),
            )?;
            parts.extend(found.iter().map(|part| own_part_key(position, part)));
        } else {
            value_keys(kind, position, values.at(position), &mut parts)?;
        }
    }
    let suffix = row_key.get(ROW_KEY_PREFIX_LENGTH..).unwrap_or(&[]);
    Ok(parts
        .iter()
        .map(|part| {
            let mut key = Vec::new();
            push_index_prefix(&mut key, table.id, index.id);
            push_part(&mut key, part);
            key.extend_from_slice(suffix);
            key
        })
        .collect())
}

/// The parts a row must have to match a condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvertedQuery {
    /// Any row may match.
    Anything,
    /// At least `least` of these parts.
    AtLeast {
        /// The parts, each once.
        parts: Vec<Vec<u8>>,
        /// How many of them the row has at the least.
        least: usize,
    },
    /// A part that starts with this.
    StartsWith(Vec<u8>),
    /// What every one of these asks for.
    All(Vec<InvertedQuery>),
    /// What one of these asks for.
    Either(Vec<InvertedQuery>),
}

impl InvertedQuery {
    pub(crate) fn every(parts: BTreeSet<Vec<u8>>) -> Self {
        let parts: Vec<Vec<u8>> = parts.into_iter().take(MOST_REQUIRED_PARTS).collect();
        if parts.is_empty() {
            return Self::Anything;
        }
        Self::AtLeast {
            least: parts.len(),
            parts,
        }
    }

    fn some_of(parts: BTreeSet<Vec<u8>>, least: usize) -> Self {
        if least == parts.len() {
            return Self::every(parts);
        }
        let least = least.saturating_sub(parts.len().saturating_sub(MOST_COUNTED_PARTS));
        if least == 0 {
            return Self::Anything;
        }
        Self::AtLeast {
            parts: parts.into_iter().take(MOST_COUNTED_PARTS).collect(),
            least,
        }
    }

    pub(crate) fn all(queries: impl IntoIterator<Item = Self>) -> Self {
        let mut wanted: Vec<Self> = queries
            .into_iter()
            .filter(|query| *query != Self::Anything)
            .collect();
        match wanted.len() {
            0 => Self::Anything,
            1 => wanted.remove(0),
            _ => Self::All(wanted),
        }
    }

    pub(crate) fn either(queries: impl IntoIterator<Item = Self>) -> Self {
        let mut wanted: Vec<Self> = queries.into_iter().collect();
        if wanted.is_empty() || wanted.contains(&Self::Anything) {
            return Self::Anything;
        }
        if wanted.len() == 1 {
            wanted.remove(0)
        } else {
            Self::Either(wanted)
        }
    }
}

struct TrigramRun {
    characters: Vec<char>,
    starts_a_word: bool,
    found: BTreeSet<Vec<u8>>,
    position: usize,
}

impl TrigramRun {
    fn end(&mut self, ends_the_word: bool) {
        if !self.characters.is_empty() {
            let mut padded = if self.starts_a_word {
                vec![' ', ' ']
            } else {
                Vec::new()
            };
            padded.append(&mut self.characters);
            if ends_the_word {
                padded.push(' ');
            }
            for window in padded.windows(3) {
                if !window
                    .iter()
                    .any(|character| matches!(character, 'σ' | 'ς'))
                {
                    let trigram: String = window.iter().collect();
                    self.found
                        .insert(part_key(self.position, PART, trigram.as_bytes()));
                }
            }
        }
        self.starts_a_word = ends_the_word;
    }

    fn take(&mut self, character: char) {
        if !character.is_alphanumeric() {
            self.end(character != COMBINING_DOT_ABOVE);
            return;
        }
        for lowered in character.to_lowercase() {
            if lowered == COMBINING_DOT_ABOVE {
                self.end(false);
            } else {
                self.characters.push(lowered);
            }
        }
    }
}

/// The trigrams every text has that holds what `outline` describes. A word's first and last
/// trigrams count only where the outline fixes the word's edge.
fn trigrams_of_outline(position: usize, outline: &[Outline]) -> InvertedQuery {
    let mut run = TrigramRun {
        characters: Vec::new(),
        starts_a_word: false,
        found: BTreeSet::new(),
        position,
    };
    let mut choices = Vec::new();
    for part in outline {
        match part {
            Outline::Character(character) => run.take(*character),
            Outline::TextEdge => run.end(true),
            Outline::Unknown => run.end(false),
            Outline::OneOf(branches) => {
                run.end(false);
                choices.push(InvertedQuery::either(
                    branches
                        .iter()
                        .map(|branch| trigrams_of_outline(position, branch)),
                ));
            }
        }
    }
    run.end(false);
    choices.push(InvertedQuery::every(run.found));
    InvertedQuery::all(choices)
}

fn like_outline(pattern: &str) -> Option<Vec<Outline>> {
    let mut outline = vec![Outline::TextEdge];
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        outline.push(match character {
            '%' | '_' => Outline::Unknown,
            '\\' => Outline::Character(characters.next()?),
            other => Outline::Character(other),
        });
    }
    outline.push(Outline::TextEdge);
    Some(outline)
}

fn least_shared(count: usize, threshold: f64) -> usize {
    if threshold <= 0.0 {
        return 0;
    }
    (1..=count)
        .find(|shared| *shared as f64 / count as f64 >= threshold)
        .unwrap_or(count)
}

fn text_search_query(position: usize, query: &TsQuery) -> InvertedQuery {
    match query {
        TsQuery::Term { lexeme, prefix } if !lexeme.is_empty() => {
            if !*prefix {
                return InvertedQuery::every(BTreeSet::from([part_key(
                    position,
                    PART,
                    lexeme.as_bytes(),
                )]));
            }
            let kept = lexeme
                .as_bytes()
                .get(..KEPT_OF_LONG_PART)
                .unwrap_or(lexeme.as_bytes());
            let mut start = vec![position as u8, PART];
            start.extend_from_slice(kept);
            InvertedQuery::StartsWith(start)
        }
        TsQuery::And(left, right) | TsQuery::Phrase(left, right, _) => InvertedQuery::all([
            text_search_query(position, left),
            text_search_query(position, right),
        ]),
        TsQuery::Or(left, right) => InvertedQuery::either([
            text_search_query(position, left),
            text_search_query(position, right),
        ]),
        TsQuery::Term { .. } | TsQuery::Not(_) | TsQuery::Empty => InvertedQuery::Anything,
    }
}

fn same_elements(left: &SqlType, right: &SqlType) -> bool {
    let whole = |sql_type: &SqlType| {
        matches!(
            sql_type,
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
        )
    };
    left == right || (left.is_string() && right.is_string()) || (whole(left) && whole(right))
}

struct Conditions<'c> {
    table: &'c TableDefinition,
    index: &'c IndexDefinition,
    scope: Scope<'c>,
    used: Vec<(usize, &'static str)>,
}

impl Conditions<'_> {
    fn column(&self, expr: &Expr) -> Option<(usize, InvertedKind)> {
        let column = column_of(expr, self.scope)?;
        let position = self
            .index
            .columns
            .iter()
            .position(|&indexed| indexed == column)?;
        let kind = *self.index.inverted.get(position)?;
        kind.fits(self.table.columns.get(column)?.sql_type)
            .then_some((position, kind))
    }

    fn column_type(&self, position: usize) -> Option<SqlType> {
        let column = *self.index.columns.get(position)?;
        self.table.columns.get(column).map(|column| column.sql_type)
    }

    fn constant(&self, expr: &Expr, hint: Option<SqlType>) -> Option<Value> {
        check_columns(expr, Scope::empty()).ok()?;
        let evaluator = Evaluator {
            scope: Scope::empty(),
            row: &[],
            correlation: None,
        };
        evaluator
            .eval(expr, hint)
            .ok()
            .filter(|value| !value.is_null())
    }

    fn query(&mut self, expr: &Expr) -> InvertedQuery {
        match &expr.kind {
            ExprKind::And(operands) => InvertedQuery::all(
                operands
                    .iter()
                    .map(|operand| self.query(operand))
                    .collect::<Vec<_>>(),
            ),
            ExprKind::Or(operands) => {
                let known = self.used.len();
                let query = InvertedQuery::either(
                    operands
                        .iter()
                        .map(|operand| self.query(operand))
                        .collect::<Vec<_>>(),
                );
                if query == InvertedQuery::Anything {
                    self.used.truncate(known);
                }
                query
            }
            _ => {
                let Some((position, kind, query)) = self.single(expr) else {
                    return InvertedQuery::Anything;
                };
                if query != InvertedQuery::Anything
                    && let Some(&column) = self.index.columns.get(position)
                    && !self.used.contains(&(column, kind.symbol()))
                {
                    self.used.push((column, kind.symbol()));
                }
                query
            }
        }
    }

    fn single(&self, expr: &Expr) -> Option<(usize, InvertedKind, InvertedQuery)> {
        let (position, kind, query) = match &expr.kind {
            ExprKind::Like {
                expr,
                pattern,
                negated: false,
                ..
            } => {
                let (position, kind) = self.column(expr)?;
                let Value::Text(pattern) = self.constant(pattern, Some(SqlType::Text))? else {
                    return None;
                };
                let query = (kind == InvertedKind::Trigram)
                    .then(|| like_outline(&pattern))
                    .flatten()
                    .map(|outline| trigrams_of_outline(position, &outline))?;
                (position, kind, query)
            }
            ExprKind::Binary(operator, left, right) => {
                let (position, kind, query) = match self.column(left) {
                    Some((position, kind)) => (
                        position,
                        kind,
                        self.with_operator(position, kind, *operator, right)?,
                    ),
                    None => {
                        let (position, kind) = self.column(right)?;
                        let mirrored = match operator {
                            BinaryOperator::JsonContainedIn => BinaryOperator::JsonContains,
                            BinaryOperator::Equal | BinaryOperator::Modulo => *operator,
                            _ => return None,
                        };
                        (
                            position,
                            kind,
                            self.with_operator(position, kind, mirrored, left)?,
                        )
                    }
                };
                (position, kind, query)
            }
            ExprKind::Function { name, arguments } => {
                let [left, right] = arguments.as_slice() else {
                    return None;
                };
                if name == crate::ranges::OVERLAPS {
                    let (found, other) = match self.column(left) {
                        Some(found) => (found, right),
                        None => (self.column(right)?, left),
                    };
                    let (position, kind) = found;
                    return Some((
                        position,
                        kind,
                        self.shares_an_element(position, kind, other)?,
                    ));
                }
                let (haystack, needle, strict) = match crate::contrib_types::operator_symbol(name)?
                {
                    "<%" => (right, left, false),
                    "%>" => (left, right, false),
                    "<<%" => (right, left, true),
                    "%>>" => (left, right, true),
                    _ => return None,
                };
                let (position, kind) = self.column(haystack)?;
                let Value::Text(needle) = self.constant(needle, None)? else {
                    return None;
                };
                if kind != InvertedKind::Trigram {
                    return None;
                }
                let threshold = crate::fuzzy_functions::word_similarity_threshold(strict);
                (position, kind, similar_to(position, &needle, threshold))
            }
            _ => return None,
        };
        Some((position, kind, query))
    }

    fn array_keys(&self, position: usize, value: &Value) -> Option<(BTreeSet<Vec<u8>>, bool)> {
        let (Value::Array(array), SqlType::Array(element)) = (value, self.column_type(position)?)
        else {
            return None;
        };
        if !same_elements(&array.element.sql_type(), &element.sql_type()) {
            return None;
        }
        let leaves = crate::array_dimensions::leaves(array);
        let holds_null = leaves.iter().any(|leaf| leaf.is_null());
        let keys = leaves
            .into_iter()
            .filter(|leaf| !leaf.is_null())
            .map(|leaf| element_key(position, leaf))
            .collect();
        Some((keys, holds_null))
    }

    fn shares_an_element(
        &self,
        position: usize,
        kind: InvertedKind,
        other: &Expr,
    ) -> Option<InvertedQuery> {
        if kind != InvertedKind::Array {
            return None;
        }
        let other = self.constant(other, self.column_type(position))?;
        let (keys, _) = self.array_keys(position, &other)?;
        Some(InvertedQuery::some_of(keys, 1))
    }

    fn with_operator(
        &self,
        position: usize,
        kind: InvertedKind,
        operator: BinaryOperator,
        other: &Expr,
    ) -> Option<InvertedQuery> {
        let hint = self.column_type(position);
        match (kind, operator) {
            (
                InvertedKind::Trigram,
                BinaryOperator::RegexMatch | BinaryOperator::RegexMatchFolded,
            ) => {
                let Value::Text(pattern) = self.constant(other, Some(SqlType::Text))? else {
                    return None;
                };
                let case = if operator == BinaryOperator::RegexMatch {
                    CaseSensitivity::Sensitive
                } else {
                    CaseSensitivity::Insensitive
                };
                let outline = crate::regex::outline_of(&pattern, case).ok()?;
                Some(trigrams_of_outline(position, &outline))
            }
            (InvertedKind::Trigram, BinaryOperator::Equal) => {
                let Value::Text(text) = self.constant(other, hint)? else {
                    return None;
                };
                Some(similar_to(position, &text, 1.0))
            }
            (InvertedKind::Trigram, BinaryOperator::Modulo) => {
                let Value::Text(text) = self.constant(other, hint)? else {
                    return None;
                };
                Some(similar_to(
                    position,
                    &text,
                    crate::fuzzy_functions::similarity_threshold(),
                ))
            }
            (InvertedKind::Array, BinaryOperator::JsonContains | BinaryOperator::Equal) => {
                let (keys, holds_null) = self.array_keys(position, &self.constant(other, hint)?)?;
                let matches_nothing = holds_null && operator == BinaryOperator::JsonContains;
                (!matches_nothing).then(|| InvertedQuery::every(keys))
            }
            (InvertedKind::TextSearch, BinaryOperator::TextSearchMatch) => {
                let query = crate::text_search::query_in(&self.constant(other, hint)?)?;
                Some(text_search_query(position, &query))
            }
            (InvertedKind::Jsonb | InvertedKind::JsonbPath, BinaryOperator::JsonContains) => {
                let Value::Jsonb(document) = self.constant(other, hint)? else {
                    return None;
                };
                let mut keys = BTreeSet::new();
                json_keys(
                    kind,
                    position,
                    &crate::json::parse(&document, true).ok()?,
                    &mut keys,
                );
                Some(InvertedQuery::every(keys))
            }
            (InvertedKind::Jsonb, BinaryOperator::JsonHasKey) => {
                let key = self.constant(other, Some(SqlType::Text))?;
                Some(has_name(position, key.character_text()?))
            }
            (
                InvertedKind::Jsonb,
                BinaryOperator::JsonHasAnyKey | BinaryOperator::JsonHasAllKeys,
            ) => {
                let names =
                    crate::json_functions::keys_of(&self.constant(other, Some(SqlType::Text))?)
                        .ok()?;
                let named = names.iter().map(|name| has_name(position, name));
                Some(if operator == BinaryOperator::JsonHasAnyKey {
                    InvertedQuery::either(named)
                } else {
                    InvertedQuery::all(named)
                })
            }
            _ => None,
        }
    }
}

fn has_name(position: usize, name: &str) -> InvertedQuery {
    InvertedQuery::some_of(
        BTreeSet::from([
            part_key(position, JSON_KEY, name.as_bytes()),
            part_key(position, JSON_VALUE, &string_part(name)),
        ]),
        1,
    )
}

fn similar_to(position: usize, text: &str, threshold: f64) -> InvertedQuery {
    let parts: BTreeSet<Vec<u8>> = crate::fuzzy_functions::trigrams(text)
        .iter()
        .map(|trigram| part_key(position, PART, trigram.as_bytes()))
        .collect();
    let least = least_shared(parts.len(), threshold);
    InvertedQuery::some_of(parts, least)
}

/// What the parts in `index` can tell about the rows `filter` matches, with the columns and
/// operators it used; `None` when they tell nothing.
pub(crate) fn planned(
    table: &TableDefinition,
    index: &IndexDefinition,
    scope: Scope<'_>,
    filter: &Expr,
) -> Option<(InvertedQuery, Vec<(usize, &'static str)>)> {
    if index.building
        || index.inverted.is_empty()
        || crate::constraints::current_dialect() != crate::Dialect::PostgreSql
    {
        return None;
    }
    let mut conditions = Conditions {
        table,
        index,
        scope,
        used: Vec::new(),
    };
    let query = conditions.query(filter);
    (query != InvertedQuery::Anything).then_some((query, conditions.used))
}

struct Lookup<'l> {
    reader: &'l dyn KeyValueRead,
    table: &'l TableDefinition,
    index: &'l IndexDefinition,
}

impl Lookup<'_> {
    fn entries_of(&self, part: &[u8]) -> Vec<u8> {
        let mut key = index_prefix(self.table.id, self.index.id);
        push_part(&mut key, part);
        key
    }

    fn listed(&self, start: &[u8], most: usize) -> SqlResult<Option<Vec<Vec<u8>>>> {
        let mut rows = Vec::new();
        let mut complete = true;
        self.reader.scan(
            start,
            &prefix_end(start),
            ScanDirection::Forward,
            &mut |entry, _| {
                crate::cancel::check()?;
                if rows.len() >= most {
                    complete = false;
                    return Ok(false);
                }
                rows.push(row_key_of_entry(self.table, self.index, entry)?);
                Ok(true)
            },
        )?;
        Ok(complete.then_some(rows))
    }

    fn with_every_part(&self, parts: &[Vec<u8>]) -> SqlResult<Option<Vec<Vec<u8>>>> {
        let mut limit = FIRST_LIST_LIMIT;
        loop {
            for (at, part) in parts.iter().enumerate() {
                if let Some(rows) = self.listed(&self.entries_of(part), limit)? {
                    return self.having_the_others(rows, parts, at).map(Some);
                }
            }
            if limit >= MOST_LISTED_ROWS {
                return Ok(None);
            }
            limit = limit
                .saturating_mul(LIST_LIMIT_GROWTH)
                .min(MOST_LISTED_ROWS);
        }
    }

    fn having_the_others(
        &self,
        mut rows: Vec<Vec<u8>>,
        parts: &[Vec<u8>],
        listed: usize,
    ) -> SqlResult<Vec<Vec<u8>>> {
        for (at, part) in parts.iter().enumerate() {
            if at == listed {
                continue;
            }
            if rows.len() <= FEW_ROWS {
                break;
            }
            crate::cancel::check()?;
            let mut entry = self.entries_of(part);
            if rows.len() > MOST_ROWS_PROBED {
                if let Some(others) = self.listed(&entry, rows.len())? {
                    rows = shared(&rows, &others);
                }
                continue;
            }
            let length = entry.len();
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                entry.truncate(length);
                entry.extend_from_slice(row.get(ROW_KEY_PREFIX_LENGTH..).unwrap_or(&[]));
                if self.reader.get_with(&entry, &mut |_| Ok(()))? {
                    kept.push(row);
                }
            }
            rows = kept;
        }
        Ok(rows)
    }

    fn with_some_parts(&self, parts: &[Vec<u8>], least: usize) -> SqlResult<Option<Vec<Vec<u8>>>> {
        let mut counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        let mut left = MOST_LISTED_ROWS;
        for part in parts {
            let Some(rows) = self.listed(&self.entries_of(part), left)? else {
                return Ok(None);
            };
            left -= rows.len();
            for row in rows {
                *counts.entry(row).or_default() += 1;
            }
        }
        Ok(Some(
            counts
                .into_iter()
                .filter(|(_, count)| *count >= least)
                .map(|(row, _)| row)
                .collect(),
        ))
    }

    fn rows(&self, query: &InvertedQuery) -> SqlResult<Option<Vec<Vec<u8>>>> {
        match query {
            InvertedQuery::Anything => Ok(None),
            InvertedQuery::AtLeast { parts, least } if *least >= parts.len() => {
                self.with_every_part(parts)
            }
            InvertedQuery::AtLeast { parts, least } => self.with_some_parts(parts, *least),
            InvertedQuery::StartsWith(start) => {
                let mut key = self.entries_of(start);
                key.truncate(key.len().saturating_sub(crate::encoding::ESCAPED_END.len()));
                Ok(self.listed(&key, MOST_LISTED_ROWS)?.map(|mut rows| {
                    rows.sort_unstable();
                    rows.dedup();
                    rows
                }))
            }
            InvertedQuery::All(queries) => {
                let mut found: Option<Vec<Vec<u8>>> = None;
                for query in queries {
                    if found.as_ref().is_some_and(|rows| rows.len() <= FEW_ROWS) {
                        break;
                    }
                    if let Some(rows) = self.rows(query)? {
                        found = Some(match found {
                            Some(known) => shared(&known, &rows),
                            None => rows,
                        });
                    }
                }
                Ok(found)
            }
            InvertedQuery::Either(queries) => {
                let mut found = BTreeSet::new();
                for query in queries {
                    let Some(rows) = self.rows(query)? else {
                        return Ok(None);
                    };
                    found.extend(rows);
                    if found.len() > MOST_LISTED_ROWS {
                        return Ok(None);
                    }
                }
                Ok(Some(found.into_iter().collect()))
            }
        }
    }
}

fn shared(left: &[Vec<u8>], right: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut others = right.iter().peekable();
    left.iter()
        .filter(|row| {
            while others.next_if(|other| other < row).is_some() {}
            others.peek() == Some(row)
        })
        .cloned()
        .collect()
}

/// Visits every row that has the parts `query` asks for, in primary key order, and maybe rows
/// that don't match the condition it came from. `false`, with nothing visited, when so many
/// rows have them that reading the table is the better way.
pub(crate) fn read(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: usize,
    query: &InvertedQuery,
    visit: &mut KeyedRowVisitor<'_>,
) -> SqlResult<bool> {
    let index = table
        .indexes
        .get(index)
        .ok_or_else(|| corrupt("table definition"))?;
    let Some(rows) = (Lookup {
        reader,
        table,
        index,
    })
    .rows(query)?
    else {
        return Ok(false);
    };
    for row_key in rows {
        let mut row = None;
        reader.get_with(&row_key, &mut |bytes| {
            row = Some(decode_row(bytes, &table.columns)?);
            Ok(())
        })?;
        let row = row.ok_or_else(|| corrupt("index entry"))?;
        if !visit(&row_key, row)? {
            break;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigrams_required(pattern: &str) -> Vec<String> {
        parts_of(trigrams_of_outline(0, &like_outline(pattern).unwrap()))
    }

    fn parts_of(query: InvertedQuery) -> Vec<String> {
        match query {
            InvertedQuery::AtLeast { parts, .. } => parts
                .iter()
                .map(|part| String::from_utf8(part[2..].to_vec()).unwrap())
                .collect(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn like_patterns_require_the_trigrams_whose_places_are_fixed() {
        assert_eq!(trigrams_required("%Cat%"), ["cat"]);
        assert_eq!(trigrams_required("cat%"), ["  c", " ca", "cat"]);
        assert_eq!(trigrams_required("%cat"), ["at ", "cat"]);
        assert_eq!(trigrams_required("%a cat_%"), ["  c", " ca", "cat"]);
        assert_eq!(trigrams_required(r"%100\%%"), ["00 ", "100"]);
        assert_eq!(
            trigrams_of_outline(0, &like_outline("%ab%").unwrap()),
            InvertedQuery::Anything
        );
        assert_eq!(
            trigrams_of_outline(0, &like_outline("%\u{0130}s%").unwrap()),
            InvertedQuery::Anything
        );
        assert!(like_outline("cat\\").is_none());
    }

    #[test]
    fn regular_expressions_require_one_branch_of_each_choice() {
        let outline = |pattern: &str| {
            trigrams_of_outline(
                0,
                &crate::regex::outline_of(pattern, CaseSensitivity::Sensitive).unwrap(),
            )
        };
        assert_eq!(
            parts_of(outline("^foo.*bar$")),
            ["  f", " fo", "ar ", "bar", "foo"]
        );
        assert_eq!(parts_of(outline("(abc){2}")), ["abc", "bca", "cab"]);
        assert_eq!(outline("abc|d"), InvertedQuery::Anything);
        assert!(
            matches!(outline("abc|def"), InvertedQuery::Either(branches) if branches.len() == 2)
        );
        assert_eq!(parts_of(outline("abcd?e")), ["abc"]);
        assert_eq!(parts_of(outline("(?!xyz)abc")), ["abc"]);
    }

    #[test]
    fn similarity_needs_the_smallest_share_that_reaches_the_threshold() {
        assert_eq!(least_shared(10, 0.3), 3);
        assert_eq!(least_shared(7, 0.5), 4);
        assert_eq!(least_shared(4, 1.0), 4);
        assert_eq!(least_shared(4, 0.0), 0);
    }

    #[test]
    fn long_parts_keep_their_start_and_stay_apart() {
        let long = "x".repeat(200);
        let longer = "x".repeat(201);
        let (one, other) = (
            part_key(0, PART, long.as_bytes()),
            part_key(0, PART, longer.as_bytes()),
        );
        assert_ne!(one, other);
        assert!(
            one.len() < 64
                && one.starts_with(&part_key(0, PART, &long.as_bytes()[..KEPT_OF_LONG_PART]))
        );
    }
}
