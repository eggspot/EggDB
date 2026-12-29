//! Full-text queries over an inverted index: FTS5's and FTS4's query syntax, which rows a query
//! finds with where its phrases stand, and the functions that work on a found row: `bm25()`,
//! `highlight()`, `snippet()`, `offsets()` and `matchinfo()`.

use super::fts5_index::Place;
use super::tokenizers::{Token, Tokenizer};
use super::wrong;
use crate::ast::{Expr, ExprKind};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::types::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

pub(crate) const MATCH_FUNCTION: &str = "fts5_match";
const FUNCTIONS: [&str; 6] = [
    MATCH_FUNCTION,
    "bm25",
    "highlight",
    "snippet",
    "offsets",
    "matchinfo",
];
const DEFAULT_NEAR: usize = 10;
const MOST_QUERY_NODES: usize = 10_000;
const MARK: &str = "\u{2}fts:";
const MOST_KEPT_QUERIES: usize = 64;
const SATURATION: f64 = 1.2;
const LENGTH_SHARE: f64 = 0.75;
const LEAST_RARITY: f64 = 1e-6;
const MOST_SNIPPET_TOKENS: usize = 64;

pub(crate) fn is_function(name: &str) -> bool {
    FUNCTIONS.contains(&name)
}

/// Which full-text module a table is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Version {
    Fts4,
    Fts5,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Query {
    /// Finds nothing: a phrase without a token.
    Nothing,
    Phrase {
        columns: Option<Vec<String>>,
        excluded: bool,
        tokens: Vec<(String, bool)>,
        initial: bool,
    },
    Near(Vec<Query>, usize),
    And(Box<Query>, Box<Query>),
    Or(Box<Query>, Box<Query>),
    Not(Box<Query>, Box<Query>),
}

fn syntax(near: &str) -> SqlError {
    SqlError::new(
        SqlState::SYNTAX_ERROR,
        format!("fts5: syntax error near \"{near}\""),
    )
    .with_sqlite_code(1)
}

#[derive(Debug, Clone, PartialEq)]
enum Lexeme {
    Word(String),
    Quoted(String),
    Star,
    Caret,
    Colon,
    Minus,
    Open,
    Close,
    OpenBrace,
    CloseBrace,
    Comma,
    Plus,
}

fn lexemes(text: &str) -> SqlResult<Vec<Lexeme>> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&character) = chars.peek() {
        match character {
            ' ' | '\t' | '\n' | '\r' => {
                chars.next();
            }
            '"' => {
                chars.next();
                let mut quoted = String::new();
                loop {
                    match chars.next() {
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                            quoted.push('"');
                        }
                        Some('"') => break,
                        Some(other) => quoted.push(other),
                        None => return Err(syntax(text)),
                    }
                }
                out.push(Lexeme::Quoted(quoted));
            }
            '*' | '^' | ':' | '-' | '(' | ')' | '{' | '}' | ',' | '+' => {
                chars.next();
                out.push(match character {
                    '*' => Lexeme::Star,
                    '^' => Lexeme::Caret,
                    ':' => Lexeme::Colon,
                    '-' => Lexeme::Minus,
                    '(' => Lexeme::Open,
                    ')' => Lexeme::Close,
                    '{' => Lexeme::OpenBrace,
                    '}' => Lexeme::CloseBrace,
                    ',' => Lexeme::Comma,
                    _ => Lexeme::Plus,
                });
            }
            _ if character.is_alphanumeric() || character == '_' || !character.is_ascii() => {
                let mut word = String::new();
                while let Some(&next) = chars.peek() {
                    if next.is_alphanumeric() || next == '_' || !next.is_ascii() {
                        word.push(next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(Lexeme::Word(word));
            }
            other => return Err(syntax(&other.to_string())),
        }
    }
    Ok(out)
}

struct QueryParser<'t> {
    tokenizer: &'t Tokenizer,
    lexemes: Vec<Lexeme>,
    at: usize,
    nodes: usize,
}

impl QueryParser<'_> {
    fn peek(&self) -> Option<&Lexeme> {
        self.lexemes.get(self.at)
    }

    fn keyword(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Lexeme::Word(found)) if found == word)
    }

    fn counted(&mut self) -> SqlResult<()> {
        self.nodes += 1;
        if self.nodes > MOST_QUERY_NODES {
            return Err(syntax("a query with too many terms"));
        }
        Ok(())
    }

    fn or(&mut self) -> SqlResult<Query> {
        let mut left = self.and()?;
        while self.keyword("OR") {
            self.at += 1;
            let right = self.and()?;
            left = Query::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and(&mut self) -> SqlResult<Query> {
        let mut left = self.not()?;
        loop {
            if self.keyword("AND") {
                self.at += 1;
            } else if !self.starts_item() {
                return Ok(left);
            }
            let right = self.not()?;
            left = Query::And(Box::new(left), Box::new(right));
        }
    }

    fn not(&mut self) -> SqlResult<Query> {
        let mut left = self.item()?;
        while self.keyword("NOT") {
            self.at += 1;
            let right = self.item()?;
            left = Query::Not(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn starts_item(&self) -> bool {
        match self.peek() {
            Some(Lexeme::Word(word)) => !matches!(word.as_str(), "AND" | "OR" | "NOT"),
            Some(
                Lexeme::Quoted(_)
                | Lexeme::Open
                | Lexeme::Caret
                | Lexeme::Minus
                | Lexeme::OpenBrace,
            ) => true,
            _ => false,
        }
    }

    fn column_filter(&mut self) -> SqlResult<Option<(Vec<String>, bool)>> {
        let start = self.at;
        let excluded = matches!(self.peek(), Some(Lexeme::Minus));
        if excluded {
            self.at += 1;
        }
        let columns = match self.peek() {
            Some(Lexeme::OpenBrace) => {
                self.at += 1;
                let mut names = Vec::new();
                while let Some(Lexeme::Word(name) | Lexeme::Quoted(name)) = self.peek().cloned() {
                    names.push(name.to_lowercase());
                    self.at += 1;
                }
                if self.peek() != Some(&Lexeme::CloseBrace) {
                    return Err(syntax("{"));
                }
                self.at += 1;
                names
            }
            Some(Lexeme::Word(name) | Lexeme::Quoted(name))
                if self.lexemes.get(self.at + 1) == Some(&Lexeme::Colon) =>
            {
                let name = name.to_lowercase();
                self.at += 1;
                vec![name]
            }
            _ => {
                self.at = start;
                return Ok(None);
            }
        };
        if self.peek() != Some(&Lexeme::Colon) {
            self.at = start;
            return Ok(None);
        }
        self.at += 1;
        Ok(Some((columns, excluded)))
    }

    fn item(&mut self) -> SqlResult<Query> {
        self.counted()?;
        let filter = self.column_filter()?;
        if self.keyword("NEAR") && self.lexemes.get(self.at + 1) == Some(&Lexeme::Open) {
            self.at += 2;
            let mut phrases = Vec::new();
            let mut distance = DEFAULT_NEAR;
            loop {
                match self.peek().cloned() {
                    Some(Lexeme::Close) => {
                        self.at += 1;
                        break;
                    }
                    Some(Lexeme::Comma) => {
                        self.at += 1;
                        let Some(Lexeme::Word(number)) = self.peek().cloned() else {
                            return Err(syntax(","));
                        };
                        distance = number.parse().map_err(|_| syntax(&number))?;
                        self.at += 1;
                    }
                    Some(_) => phrases.push(self.phrase(None)?),
                    None => return Err(syntax("NEAR")),
                }
            }
            if phrases.is_empty() {
                return Err(syntax("NEAR"));
            }
            return Ok(Query::Near(phrases, distance));
        }
        if self.peek() == Some(&Lexeme::Open) {
            self.at += 1;
            let inner = self.or()?;
            if self.peek() != Some(&Lexeme::Close) {
                return Err(syntax("("));
            }
            self.at += 1;
            return Ok(match filter {
                Some((columns, excluded)) => with_columns(inner, &columns, excluded),
                None => inner,
            });
        }
        self.phrase(filter)
    }

    fn phrase(&mut self, filter: Option<(Vec<String>, bool)>) -> SqlResult<Query> {
        let initial = matches!(self.peek(), Some(Lexeme::Caret));
        if initial {
            self.at += 1;
        }
        let mut words = Vec::new();
        let start = self.at;
        loop {
            let text = match self.peek().cloned() {
                Some(Lexeme::Word(word)) if !matches!(word.as_str(), "AND" | "OR" | "NOT") => word,
                Some(Lexeme::Quoted(text)) => text,
                Some(other) if words.is_empty() => return Err(syntax(&format!("{other:?}"))),
                _ => break,
            };
            self.at += 1;
            let prefix = matches!(self.peek(), Some(Lexeme::Star));
            if prefix {
                self.at += 1;
            }
            let found = self.tokenizer.tokens(&text);
            let count = found.len();
            for (index, token) in found.into_iter().enumerate() {
                words.push((token.text, prefix && index + 1 == count));
            }
            if self.peek() == Some(&Lexeme::Plus) {
                self.at += 1;
                continue;
            }
            break;
        }
        if self.at == start {
            return Err(syntax(""));
        }
        if words.is_empty() {
            return Ok(Query::Nothing);
        }
        let (columns, excluded) = match filter {
            Some((columns, excluded)) => (Some(columns), excluded),
            None => (None, false),
        };
        Ok(Query::Phrase {
            columns,
            excluded,
            tokens: words,
            initial,
        })
    }
}

fn with_columns(query: Query, columns: &[String], excluded: bool) -> Query {
    match query {
        Query::Phrase {
            columns: None,
            tokens,
            initial,
            ..
        } => Query::Phrase {
            columns: Some(columns.to_vec()),
            excluded,
            tokens,
            initial,
        },
        Query::And(left, right) => Query::And(
            Box::new(with_columns(*left, columns, excluded)),
            Box::new(with_columns(*right, columns, excluded)),
        ),
        Query::Or(left, right) => Query::Or(
            Box::new(with_columns(*left, columns, excluded)),
            Box::new(with_columns(*right, columns, excluded)),
        ),
        Query::Not(left, right) => Query::Not(
            Box::new(with_columns(*left, columns, excluded)),
            Box::new(with_columns(*right, columns, excluded)),
        ),
        other => other,
    }
}

/// The query FTS5's `MATCH` text asks.
pub(crate) fn parse_fts5(text: &str, tokenizer: &Tokenizer) -> SqlResult<Query> {
    let mut parser = QueryParser {
        tokenizer,
        lexemes: lexemes(text)?,
        at: 0,
        nodes: 0,
    };
    if parser.lexemes.is_empty() {
        return Err(syntax(""));
    }
    let query = parser.or()?;
    if parser.at != parser.lexemes.len() {
        return Err(syntax(text));
    }
    Ok(query)
}

fn near_within(spans: &[Vec<(usize, usize)>], distance: usize) -> bool {
    let mut chosen = Vec::with_capacity(spans.len());
    near_choose(spans, distance, &mut chosen)
}

fn near_choose(
    spans: &[Vec<(usize, usize)>],
    distance: usize,
    chosen: &mut Vec<(usize, usize)>,
) -> bool {
    let Some(options) = spans.get(chosen.len()) else {
        let start = chosen.iter().map(|span| span.0).min().unwrap_or(0);
        let end = chosen.iter().map(|span| span.1).max().unwrap_or(0);
        let covered: usize = chosen.iter().map(|span| span.1 - span.0).sum();
        return end - start <= covered + distance;
    };
    for span in options.iter().take(64) {
        chosen.push(*span);
        if near_choose(spans, distance, chosen) {
            return true;
        }
        chosen.pop();
    }
    false
}

/// The query FTS3's and FTS4's `MATCH` text asks, in the enhanced syntax: `AND`, `OR`, `NOT`,
/// `NEAR/n`, parentheses, `column:term`, `term*` and `"a phrase"`.
pub(crate) fn parse_fts4(
    text: &str,
    columns: &[String],
    tokenizer: &Tokenizer,
) -> SqlResult<Query> {
    let mut parser = Fts4Parser {
        text,
        at: 0,
        columns,
        tokenizer,
        nodes: 0,
    };
    let query = parser.or()?;
    parser.skip_blank();
    if parser.at < text.len() {
        return Err(malformed_match(text));
    }
    Ok(query)
}

fn malformed_match(text: &str) -> SqlError {
    wrong(format!("malformed MATCH expression: [{text}]"))
}

struct Fts4Parser<'t> {
    text: &'t str,
    at: usize,
    columns: &'t [String],
    tokenizer: &'t Tokenizer,
    nodes: usize,
}

impl Fts4Parser<'_> {
    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn skip_blank(&mut self) {
        self.at = self.text.len() - self.rest().trim_start().len();
    }

    fn keyword(&mut self, word: &str) -> bool {
        self.skip_blank();
        let found = self.rest().strip_prefix(word).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|next| next.is_whitespace() || matches!(next, '"' | '(' | ')'))
        });
        if found {
            self.at += word.len();
        }
        found
    }

    fn near(&mut self) -> Option<usize> {
        self.skip_blank();
        let rest = self.rest().strip_prefix("NEAR")?;
        let (distance, length) = match rest.strip_prefix('/') {
            Some(after) => {
                let digits = after
                    .find(|character: char| !character.is_ascii_digit())
                    .unwrap_or(after.len());
                (after[..digits].parse().ok()?, 5 + digits)
            }
            None => (DEFAULT_NEAR, 4),
        };
        let ends = self.rest()[length..]
            .chars()
            .next()
            .is_none_or(|next| next.is_whitespace() || matches!(next, '"' | '('));
        ends.then(|| {
            self.at += length;
            distance
        })
    }

    fn counted(&mut self) -> SqlResult<()> {
        self.nodes += 1;
        if self.nodes > MOST_QUERY_NODES {
            return Err(wrong("the full-text query is too deep"));
        }
        Ok(())
    }

    fn or(&mut self) -> SqlResult<Query> {
        let mut left = self.and()?;
        while self.keyword("OR") {
            left = Query::Or(Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> SqlResult<Query> {
        let mut left = self.not()?;
        loop {
            self.skip_blank();
            let explicit = self.keyword("AND");
            let start = self.at;
            let ended = self.rest().is_empty() || self.rest().starts_with(')');
            if !explicit && (ended || self.keyword("OR")) {
                self.at = start;
                return Ok(left);
            }
            left = Query::And(Box::new(left), Box::new(self.not()?));
        }
    }

    fn not(&mut self) -> SqlResult<Query> {
        let mut left = self.nearby()?;
        while self.keyword("NOT") {
            left = Query::Not(Box::new(left), Box::new(self.nearby()?));
        }
        Ok(left)
    }

    fn nearby(&mut self) -> SqlResult<Query> {
        let mut last = self.item()?;
        let mut pairs: Option<Query> = None;
        while let Some(distance) = self.near() {
            let next = self.item()?;
            let pair = Query::Near(vec![last, next.clone()], distance);
            pairs = Some(match pairs {
                Some(before) => Query::And(Box::new(before), Box::new(pair)),
                None => pair,
            });
            last = next;
        }
        Ok(pairs.unwrap_or(last))
    }

    fn item(&mut self) -> SqlResult<Query> {
        self.counted()?;
        self.skip_blank();
        if self.rest().starts_with('(') {
            self.at += 1;
            let inner = self.or()?;
            self.skip_blank();
            if !self.rest().starts_with(')') {
                return Err(malformed_match(self.text));
            }
            self.at += 1;
            return Ok(inner);
        }
        let column = self
            .columns
            .iter()
            .find(|column| {
                self.rest()
                    .get(..column.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(column))
                    && self.rest()[column.len()..].starts_with(':')
            })
            .cloned();
        if let Some(column) = &column {
            self.at += column.len() + 1;
        }
        let quoted = self.rest().starts_with('"');
        let (text, next) = if quoted {
            let inner = &self.rest()[1..];
            let length = inner.find('"').ok_or_else(|| malformed_match(self.text))?;
            (inner[..length].to_owned(), self.at + length + 2)
        } else {
            let length = self
                .rest()
                .find(|character: char| {
                    character.is_whitespace() || matches!(character, '"' | '(' | ')')
                })
                .unwrap_or(self.rest().len());
            (self.rest()[..length].to_owned(), self.at + length)
        };
        if next == self.at {
            return Err(malformed_match(self.text));
        }
        self.at = next;
        let found: Vec<Token> = self.tokenizer.tokens(&text);
        let initial = found
            .first()
            .is_some_and(|first| text[..first.start].ends_with('^'));
        let tokens: Vec<(String, bool)> = found
            .iter()
            .map(|token| (token.text.clone(), text[token.end..].starts_with('*')))
            .collect();
        Ok(if tokens.is_empty() {
            Query::Nothing
        } else {
            Query::Phrase {
                columns: column.map(|column| vec![column.to_lowercase()]),
                excluded: false,
                tokens,
                initial,
            }
        })
    }
}

/// Where the rows of a token are read from.
pub(crate) trait TermSource {
    /// The rows that hold `token`, or a token it starts when `prefix`, with its places in order.
    fn rows_of(&self, token: &str, prefix: bool) -> SqlResult<BTreeMap<i64, Vec<Place>>>;

    /// Whether the places number the tokens of a column.
    fn numbers_tokens(&self) -> bool {
        true
    }
}

/// A phrase of a query: how many tokens it has and where it starts in each row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct PhraseRows {
    pub(crate) tokens: usize,
    pub(crate) rows: BTreeMap<i64, Vec<Place>>,
}

/// What a query found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Found {
    pub(crate) rows: BTreeSet<i64>,
    pub(crate) phrases: Vec<PhraseRows>,
}

struct Search<'s> {
    source: &'s dyn TermSource,
    columns: &'s [String],
    phrases: Vec<PhraseRows>,
}

/// Finds the rows of `query` among `columns`.
pub(crate) fn search(
    query: &Query,
    columns: &[String],
    source: &dyn TermSource,
) -> SqlResult<Found> {
    let mut search = Search {
        source,
        columns,
        phrases: Vec::new(),
    };
    let rows = search.rows(query)?;
    Ok(Found {
        rows,
        phrases: search.phrases,
    })
}

impl Search<'_> {
    fn phrase(&mut self, query: &Query) -> SqlResult<PhraseRows> {
        let Query::Phrase {
            columns,
            excluded,
            tokens,
            initial,
        } = query
        else {
            return Ok(PhraseRows::default());
        };
        let mut allowed = BTreeSet::new();
        if let Some(names) = columns {
            for name in names {
                if !self
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
                {
                    return Err(wrong(format!("no such column: {name}")));
                }
            }
        }
        for (at, column) in self.columns.iter().enumerate() {
            let named = columns
                .as_ref()
                .is_none_or(|names| names.iter().any(|name| name.eq_ignore_ascii_case(column)));
            if named != (*excluded && columns.is_some()) {
                allowed.insert(at as u32);
            }
        }
        if !self.source.numbers_tokens() && (tokens.len() > 1 || *initial) {
            return Err(wrong(
                "fts5: phrase queries are not supported (detail!=full)",
            ));
        }
        let mut found: Option<BTreeMap<i64, Vec<Place>>> = None;
        for (offset, (token, prefix)) in tokens.iter().enumerate() {
            let rows = self.source.rows_of(token, *prefix)?;
            found = Some(match found {
                None => rows,
                Some(before) => before
                    .into_iter()
                    .filter_map(|(rowid, places)| {
                        let next = rows.get(&rowid)?;
                        let kept: Vec<Place> = places
                            .into_iter()
                            .filter(|(column, position)| {
                                next.binary_search(&(*column, position + offset as u32))
                                    .is_ok()
                            })
                            .collect();
                        (!kept.is_empty()).then_some((rowid, kept))
                    })
                    .collect(),
            });
        }
        let keeps_places = !allowed.is_empty();
        let rows = found
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(rowid, mut places)| {
                let had_places = !places.is_empty();
                places.retain(|(column, position)| {
                    allowed.contains(column) && (!*initial || *position == 0)
                });
                (keeps_places && (!places.is_empty() || !had_places)).then_some((rowid, places))
            })
            .collect();
        Ok(PhraseRows {
            tokens: tokens.len(),
            rows,
        })
    }

    fn rows(&mut self, query: &Query) -> SqlResult<BTreeSet<i64>> {
        crate::cancel::check()?;
        Ok(match query {
            Query::Nothing => BTreeSet::new(),
            Query::Phrase { .. } => {
                let phrase = self.phrase(query)?;
                let rows = phrase.rows.keys().copied().collect();
                self.phrases.push(phrase);
                rows
            }
            Query::Near(phrases, distance) => self.near(phrases, *distance)?,
            Query::And(left, right) => {
                let left = self.rows(left)?;
                let right = self.rows(right)?;
                left.intersection(&right).copied().collect()
            }
            Query::Or(left, right) => {
                let left = self.rows(left)?;
                let right = self.rows(right)?;
                left.union(&right).copied().collect()
            }
            Query::Not(left, right) => {
                let left = self.rows(left)?;
                let known = self.phrases.len();
                let right = self.rows(right)?;
                self.phrases.truncate(known);
                left.difference(&right).copied().collect()
            }
        })
    }

    fn near(&mut self, phrases: &[Query], distance: usize) -> SqlResult<BTreeSet<i64>> {
        let mut found = Vec::with_capacity(phrases.len());
        for phrase in phrases {
            found.push(self.phrase(phrase)?);
        }
        let mut rows = BTreeSet::new();
        let first = found.first().cloned().unwrap_or_default();
        for rowid in first.rows.keys() {
            let near_in = |column: u32| {
                let spans: Option<Vec<Vec<(usize, usize)>>> = found
                    .iter()
                    .map(|phrase| {
                        let spans: Vec<(usize, usize)> = phrase
                            .rows
                            .get(rowid)?
                            .iter()
                            .filter(|(at, _)| *at == column)
                            .map(|(_, start)| (*start as usize, *start as usize + phrase.tokens))
                            .collect();
                        (!spans.is_empty()).then_some(spans)
                    })
                    .collect();
                spans.is_some_and(|spans| near_within(&spans, distance))
            };
            if (0..self.columns.len() as u32).any(near_in) {
                rows.insert(*rowid);
            }
        }
        for mut phrase in found {
            phrase.rows.retain(|rowid, _| rows.contains(rowid));
            self.phrases.push(phrase);
        }
        Ok(rows)
    }
}

/// A full-text table as the functions on its rows need it.
#[derive(Debug, Clone)]
pub(crate) struct SearchedTable {
    pub(crate) name: String,
    pub(crate) version: Version,
    pub(crate) columns: Vec<String>,
    pub(crate) tokenizer: Tokenizer,
}

impl SearchedTable {
    /// The query `text` asks of this table, within one column when `column` names it.
    pub(crate) fn query(&self, text: &str, column: Option<&str>) -> SqlResult<Query> {
        let query = match self.version {
            Version::Fts5 => parse_fts5(text, &self.tokenizer)?,
            Version::Fts4 => parse_fts4(text, &self.columns, &self.tokenizer)?,
        };
        Ok(match column {
            Some(column) => with_columns(query, &[column.to_lowercase()], false),
            None => query,
        })
    }
}

/// A query of the running statement with what it found.
#[derive(Debug, Clone)]
pub(crate) struct Answered {
    pub(crate) table: Rc<SearchedTable>,
    pub(crate) column: Option<String>,
    pub(crate) text: String,
    pub(crate) found: Found,
    pub(crate) rows: u64,
    pub(crate) tokens: Vec<u64>,
    pub(crate) sizes: HashMap<i64, Vec<u64>>,
}

impl Answered {
    /// How well a row answers the query, the smaller the better, by the BM25 formula of FTS5's
    /// documentation with a weight for each column.
    pub(crate) fn score(&self, rowid: i64, weights: &[f64]) -> f64 {
        let total: u64 = self.tokens.iter().sum();
        let average = (total as f64 / self.rows.max(1) as f64).max(f64::MIN_POSITIVE);
        let size = self
            .sizes
            .get(&rowid)
            .map_or(average, |sizes| sizes.iter().sum::<u64>() as f64);
        let score: f64 = self
            .found
            .phrases
            .iter()
            .map(|phrase| {
                let holding = phrase.rows.len() as f64;
                let rarity = ((self.rows as f64 - holding + 0.5) / (holding + 0.5)).ln();
                let frequency: f64 = phrase.rows.get(&rowid).map_or(0.0, |places| {
                    places
                        .iter()
                        .map(|(column, _)| weights.get(*column as usize).copied().unwrap_or(1.0))
                        .sum()
                });
                let room = SATURATION * (1.0 - LENGTH_SHARE + LENGTH_SHARE * size / average);
                let rarity = if rarity > 0.0 { rarity } else { LEAST_RARITY };
                rarity * (frequency * (SATURATION + 1.0)) / (frequency + room)
            })
            .sum();
        -score
    }

    fn spans(&self, rowid: i64, column: u32) -> Vec<(usize, usize)> {
        let mut spans: Vec<(usize, usize)> = self
            .found
            .phrases
            .iter()
            .flat_map(|phrase| {
                phrase
                    .rows
                    .get(&rowid)
                    .into_iter()
                    .flatten()
                    .filter(|(at, _)| *at == column)
                    .map(|(_, start)| (*start as usize, *start as usize + phrase.tokens))
            })
            .collect();
        spans.sort_unstable();
        spans
    }
}

#[derive(Default)]
struct Running {
    tables: HashMap<String, Rc<SearchedTable>>,
    answers: Vec<Rc<Answered>>,
}

thread_local! {
    static RUNNING: RefCell<Running> = RefCell::default();
}

/// Starts a read of `table` in the running statement: what it found before is forgotten.
pub(crate) fn begin(table: &Rc<SearchedTable>) {
    RUNNING.with(|running| {
        let mut running = running.borrow_mut();
        running
            .answers
            .retain(|answer| answer.table.name != table.name);
        running.tables.insert(table.name.clone(), Rc::clone(table));
    });
}

/// Keeps an answer for the functions of the running statement.
pub(crate) fn keep(answer: Rc<Answered>) {
    RUNNING.with(|running| {
        let mut running = running.borrow_mut();
        if running.answers.len() >= MOST_KEPT_QUERIES {
            running.answers.remove(0);
        }
        running.answers.push(answer);
    });
}

/// The value of the hidden column with the table's own name: which row of which table it is.
pub(crate) fn row_mark(table: &str, rowid: i64) -> Value {
    Value::Text(format!("{MARK}{rowid}:{table}"))
}

struct RowMark {
    table: String,
    rowid: i64,
    offset: Option<usize>,
    column: Option<String>,
}

fn read_mark(value: &Value) -> Option<(i64, String)> {
    let Value::Text(text) = value else {
        return None;
    };
    let (rowid, table) = text.strip_prefix(MARK)?.split_once(':')?;
    Some((rowid.parse().ok()?, table.to_owned()))
}

/// The row an argument means: the table by its name, or one of its columns.
fn marked_row(evaluator: &Evaluator<'_>, argument: &Expr) -> SqlResult<RowMark> {
    let unusable = || wrong("unable to use function in the requested context");
    if let Ok(value) = evaluator.eval(argument, None)
        && let Some((rowid, table)) = read_mark(&value)
    {
        let offset = evaluator.scope.sources().iter().find_map(|source| {
            let columns = source.offset..source.offset + source.table.columns.len();
            evaluator
                .row
                .get(columns)?
                .contains(&value)
                .then_some(source.offset)
        });
        return Ok(RowMark {
            table,
            rowid,
            offset,
            column: None,
        });
    }
    let ExprKind::Column { qualifier, name } = &argument.kind else {
        return Err(unusable());
    };
    evaluator
        .scope
        .sources()
        .iter()
        .filter(|source| {
            qualifier
                .as_deref()
                .is_none_or(|qualifier| qualifier == source.label)
        })
        .find_map(|source| {
            let count = source.table.columns.len();
            let is_label = qualifier.is_none() && source.label == name.as_str();
            let holds = source
                .table
                .columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case(name));
            if !holds && !is_label {
                return None;
            }
            let (rowid, table) = evaluator
                .row
                .get(source.offset..source.offset + count)?
                .iter()
                .find_map(read_mark)?;
            Some(RowMark {
                table,
                rowid,
                offset: Some(source.offset),
                column: (!is_label).then(|| name.clone()),
            })
        })
        .ok_or_else(unusable)
}

struct OneRow {
    tokens: BTreeMap<String, Vec<Place>>,
}

impl TermSource for OneRow {
    fn rows_of(&self, token: &str, prefix: bool) -> SqlResult<BTreeMap<i64, Vec<Place>>> {
        let mut places: Vec<Place> = if prefix {
            self.tokens
                .range(token.to_owned()..)
                .take_while(|(found, _)| found.starts_with(token))
                .flat_map(|(_, places)| places.iter().copied())
                .collect()
        } else {
            self.tokens.get(token).cloned().unwrap_or_default()
        };
        places.sort_unstable();
        Ok(if places.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([(0, places)])
        })
    }
}

fn row_texts(evaluator: &Evaluator<'_>, mark: &RowMark, columns: usize) -> Vec<Option<String>> {
    (0..columns)
        .map(|at| {
            let value = evaluator.row.get(mark.offset? + at)?;
            (!value.is_null()).then(|| super::text_in(value))
        })
        .collect()
}

fn matches_by_text(
    evaluator: &Evaluator<'_>,
    mark: &RowMark,
    table: &SearchedTable,
    query: &Query,
) -> SqlResult<bool> {
    let mut tokens: BTreeMap<String, Vec<Place>> = BTreeMap::new();
    for (column, text) in row_texts(evaluator, mark, table.columns.len())
        .into_iter()
        .enumerate()
    {
        let found = table.tokenizer.tokens(&text.unwrap_or_default());
        for (position, token) in found.into_iter().enumerate() {
            tokens
                .entry(token.text)
                .or_default()
                .push((column as u32, position as u32));
        }
    }
    let found = search(query, &table.columns, &OneRow { tokens })?;
    Ok(!found.rows.is_empty())
}

fn answer_of(mark: &RowMark) -> SqlResult<Rc<Answered>> {
    RUNNING
        .with(|running| {
            running
                .borrow()
                .answers
                .iter()
                .rev()
                .find(|answer| {
                    answer.table.name == mark.table && answer.found.rows.contains(&mark.rowid)
                })
                .cloned()
        })
        .ok_or_else(|| wrong("unable to use function in the requested context"))
}

fn matches(evaluator: &Evaluator<'_>, mark: &RowMark, text: &str) -> SqlResult<Value> {
    if mark.column.as_deref() == Some("rank") {
        return Ok(Value::Integer(1));
    }
    let known = RUNNING.with(|running| {
        let running = running.borrow();
        let answer = running.answers.iter().find(|answer| {
            answer.table.name == mark.table && answer.text == text && answer.column == mark.column
        });
        match answer {
            Some(answer) => Ok(answer.found.rows.contains(&mark.rowid)),
            None => Err(running.tables.get(&mark.table).cloned()),
        }
    });
    let found = match known {
        Ok(found) => found,
        Err(None) => {
            return Err(wrong(
                "unable to use function MATCH in the requested context",
            ));
        }
        Err(Some(table)) => {
            let query = table.query(text, mark.column.as_deref())?;
            matches_by_text(evaluator, mark, &table, &query)?
        }
    };
    Ok(Value::Integer(i32::from(found)))
}

fn highlighted(
    text: &str,
    tokens: &[Token],
    spans: &[(usize, usize)],
    window: std::ops::Range<usize>,
    (open, close): (&str, &str),
) -> String {
    let start = tokens
        .get(window.start)
        .filter(|_| window.start > 0)
        .map_or(0, |token| token.start);
    let end = tokens
        .get(window.end.wrapping_sub(1))
        .filter(|_| window.end < tokens.len())
        .map_or(text.len(), |token| token.end);
    let mut out = String::new();
    let mut at = start;
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (first, after) in spans {
        let (first, after) = (*first.max(&window.start), *after.min(&window.end));
        if first >= after {
            continue;
        }
        match merged.last_mut() {
            Some(last) if first < last.1 => last.1 = last.1.max(after),
            _ => merged.push((first, after)),
        }
    }
    for (first, after) in merged {
        let (Some(from), Some(to)) = (tokens.get(first), tokens.get(after - 1)) else {
            continue;
        };
        out.push_str(&text[at..from.start]);
        out.push_str(open);
        out.push_str(&text[from.start..to.end]);
        out.push_str(close);
        at = to.end;
    }
    out.push_str(&text[at..end.max(at)]);
    out
}

fn starts_sentence(text: &str, token: &Token) -> bool {
    text[..token.start]
        .trim_end_matches(|character: char| character.is_whitespace())
        .ends_with(['.', ':'])
}

struct SnippetWindow {
    score: usize,
    column: usize,
    start: usize,
}

fn best_window(
    answer: &Answered,
    rowid: i64,
    texts: &[(usize, String, Vec<Token>)],
    length: usize,
) -> SnippetWindow {
    let mut best = SnippetWindow {
        score: 0,
        column: texts.first().map_or(0, |(column, ..)| *column),
        start: 0,
    };
    for (column, text, tokens) in texts {
        let mut places: Vec<(usize, usize, usize)> = answer
            .found
            .phrases
            .iter()
            .enumerate()
            .flat_map(|(phrase, found)| {
                found
                    .rows
                    .get(&rowid)
                    .into_iter()
                    .flatten()
                    .filter(|(at, _)| *at as usize == *column)
                    .map(move |(_, start)| (*start as usize, phrase, found.tokens))
            })
            .collect();
        places.sort_unstable();
        let scored = |start: usize| {
            let mut seen = BTreeSet::new();
            let (mut score, mut first, mut last) = (0, None, start);
            for (at, phrase, tokens) in &places {
                if *at >= start && *at < start + length {
                    score += if seen.insert(*phrase) { 1000 } else { 1 };
                    first.get_or_insert(*at);
                    last = at + tokens;
                }
            }
            (score, first.unwrap_or(start), last)
        };
        for (at, _, _) in &places {
            let (score, first, last) = scored(*at);
            let slack = length.saturating_sub(last - first) / 2;
            let start = first
                .saturating_sub(slack)
                .min(tokens.len().saturating_sub(length));
            if score > best.score {
                best = SnippetWindow {
                    score,
                    column: *column,
                    start,
                };
            }
            let sentence = tokens[..tokens.len().min(at + 1)]
                .iter()
                .enumerate()
                .rev()
                .find(|(place, token)| *place == 0 || starts_sentence(text, token))
                .map_or(0, |(place, _)| place);
            if tokens.len() > length && sentence + length > *at {
                let bonus = if sentence == 0 { 120 } else { 100 };
                let score = scored(sentence).0 + bonus;
                if score > best.score {
                    best = SnippetWindow {
                        score,
                        column: *column,
                        start: sentence,
                    };
                }
            }
        }
    }
    best
}

fn snippet(
    answer: &Answered,
    rowid: i64,
    texts: Vec<Option<String>>,
    column: Option<usize>,
    (open, close, ellipsis): (&str, &str, &str),
    length: usize,
) -> String {
    let texts: Vec<(usize, String, Vec<Token>)> = texts
        .into_iter()
        .enumerate()
        .filter(|(at, _)| column.is_none_or(|column| column == *at))
        .filter_map(|(at, text)| {
            let text = text?;
            let tokens = answer.table.tokenizer.tokens(&text);
            Some((at, text, tokens))
        })
        .collect();
    let length = length.clamp(1, MOST_SNIPPET_TOKENS);
    let window = best_window(answer, rowid, &texts, length);
    let Some((_, text, tokens)) = texts.iter().find(|(at, ..)| *at == window.column) else {
        return String::new();
    };
    let end = (window.start + length).min(tokens.len());
    let spans = answer.spans(rowid, window.column as u32);
    let shown = highlighted(text, tokens, &spans, window.start..end, (open, close));
    format!(
        "{}{shown}{}",
        if window.start > 0 { ellipsis } else { "" },
        if end < tokens.len() { ellipsis } else { "" }
    )
}

fn offsets(answer: &Answered, rowid: i64, texts: &[Option<String>]) -> String {
    let mut found: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (column, text) in texts.iter().enumerate() {
        let tokens = answer
            .table
            .tokenizer
            .tokens(text.as_deref().unwrap_or_default());
        let mut term = 0;
        for phrase in &answer.found.phrases {
            for (_, start) in phrase
                .rows
                .get(&rowid)
                .into_iter()
                .flatten()
                .filter(|(at, _)| *at as usize == column)
            {
                for place in 0..phrase.tokens {
                    if let Some(token) = tokens.get(*start as usize + place) {
                        found.push((column, token.start, term + place, token.end - token.start));
                    }
                }
            }
            term += phrase.tokens;
        }
    }
    found.sort_unstable();
    let shown: Vec<String> = found
        .iter()
        .map(|(column, start, term, length)| format!("{column} {term} {start} {length}"))
        .collect();
    shown.join(" ")
}

fn longest_run(answer: &Answered, rowid: i64, column: u32) -> u32 {
    let mut runs: HashMap<u32, u32> = HashMap::new();
    let mut longest = 0;
    for phrase in &answer.found.phrases {
        let mut next = HashMap::new();
        for (_, start) in phrase
            .rows
            .get(&rowid)
            .into_iter()
            .flatten()
            .filter(|(at, _)| *at == column)
        {
            let run = runs.get(start).copied().unwrap_or(0) + 1;
            longest = longest.max(run);
            next.insert(start + phrase.tokens as u32, run);
        }
        runs = next;
    }
    longest
}

fn match_info(answer: &Answered, rowid: i64, format: &str) -> SqlResult<Vec<u8>> {
    let columns = answer.table.columns.len() as u32;
    let phrases = &answer.found.phrases;
    let mut numbers: Vec<u32> = Vec::new();
    let small = |value: u64| u32::try_from(value).unwrap_or(u32::MAX);
    let hits = |phrase: &PhraseRows, rowid: i64, column: u32| {
        phrase.rows.get(&rowid).map_or(0, |places| {
            places.iter().filter(|(at, _)| *at == column).count() as u32
        })
    };
    for part in format.chars() {
        match part {
            'p' => numbers.push(phrases.len() as u32),
            'c' => numbers.push(columns),
            'n' => numbers.push(small(answer.rows)),
            'a' => numbers.extend((0..columns as usize).map(|column| {
                let tokens = answer.tokens.get(column).copied().unwrap_or(0);
                small((tokens + answer.rows / 2) / answer.rows.max(1))
            })),
            'l' => numbers.extend((0..columns as usize).map(|column| {
                let sizes = answer.sizes.get(&rowid);
                small(
                    sizes
                        .and_then(|sizes| sizes.get(column))
                        .copied()
                        .unwrap_or(0),
                )
            })),
            's' => numbers.extend((0..columns).map(|column| longest_run(answer, rowid, column))),
            'x' => {
                for phrase in phrases {
                    for column in 0..columns {
                        let everywhere: Vec<u32> = phrase
                            .rows
                            .keys()
                            .map(|rowid| hits(phrase, *rowid, column))
                            .collect();
                        numbers.push(hits(phrase, rowid, column));
                        numbers.push(everywhere.iter().sum());
                        numbers.push(everywhere.iter().filter(|count| **count > 0).count() as u32);
                    }
                }
            }
            'y' => {
                for phrase in phrases {
                    numbers.extend((0..columns).map(|column| hits(phrase, rowid, column)));
                }
            }
            'b' => {
                for phrase in phrases {
                    let mut words = vec![0u32; columns.div_ceil(32) as usize];
                    for column in 0..columns {
                        if hits(phrase, rowid, column) > 0 {
                            words[(column / 32) as usize] |= 1 << (column % 32);
                        }
                    }
                    numbers.extend(words);
                }
            }
            other => return Err(wrong(format!("unrecognized matchinfo request: {other}"))),
        }
    }
    Ok(numbers
        .iter()
        .flat_map(|number| number.to_ne_bytes())
        .collect())
}

fn text_argument(
    evaluator: &Evaluator<'_>,
    argument: Option<&Expr>,
    default: &str,
) -> SqlResult<String> {
    Ok(match argument {
        Some(argument) => super::text_in(&evaluator.eval(argument, None)?),
        None => default.to_owned(),
    })
}

fn whole_argument(
    evaluator: &Evaluator<'_>,
    argument: Option<&Expr>,
    default: i64,
) -> SqlResult<i64> {
    Ok(match argument {
        Some(argument) => evaluator
            .eval(argument, None)?
            .as_integer()
            .unwrap_or(default),
        None => default,
    })
}

/// Runs `MATCH` (as [`MATCH_FUNCTION`]) and the functions on a found row.
pub(crate) fn function(
    evaluator: &Evaluator<'_>,
    name: &str,
    arguments: &[Expr],
) -> SqlResult<Value> {
    let Some(table) = arguments.first() else {
        return Err(wrong(format!(
            "wrong number of arguments to function {name}()"
        )));
    };
    let mark = marked_row(evaluator, table)?;
    if name == MATCH_FUNCTION {
        let text = match arguments.get(1) {
            Some(text) => evaluator.eval(text, None)?,
            None => return Err(syntax("")),
        };
        return match text {
            Value::Null => Ok(Value::Null),
            text => matches(evaluator, &mark, &super::text_in(&text)),
        };
    }
    let answer = answer_of(&mark)?;
    let texts = || row_texts(evaluator, &mark, answer.table.columns.len());
    match name {
        "bm25" => {
            let mut weights = Vec::new();
            for argument in &arguments[1..] {
                let weight = evaluator.eval(argument, None)?;
                weights.push(
                    weight
                        .to_text()
                        .and_then(|text| text.parse().ok())
                        .unwrap_or(0.0),
                );
            }
            Ok(Value::Double(answer.score(mark.rowid, &weights)))
        }
        "highlight" => {
            let column = usize::try_from(whole_argument(evaluator, arguments.get(1), -1)?);
            let open = text_argument(evaluator, arguments.get(2), "")?;
            let close = text_argument(evaluator, arguments.get(3), "")?;
            let text = column
                .ok()
                .and_then(|column| texts().get(column).cloned().flatten());
            let (Ok(column), Some(text)) = (column, text) else {
                return Ok(Value::Null);
            };
            let tokens = answer.table.tokenizer.tokens(&text);
            let spans = answer.spans(mark.rowid, column as u32);
            let window = 0..tokens.len();
            Ok(Value::Text(highlighted(
                &text,
                &tokens,
                &spans,
                window,
                (&open, &close),
            )))
        }
        "snippet" => {
            let (first, places) = match answer.table.version {
                Version::Fts5 => (1, [2, 3, 4, 1, 5]),
                Version::Fts4 => (0, [1, 2, 3, 4, 5]),
            };
            let at = |place: usize| arguments.get(places[place]);
            let open = text_argument(evaluator, at(0), "<b>")?;
            let close = text_argument(evaluator, at(1), "</b>")?;
            let ellipsis = text_argument(evaluator, at(2), "<b>...</b>")?;
            let column = whole_argument(evaluator, at(3), -1)?;
            let length = whole_argument(evaluator, at(4), 15)?.unsigned_abs();
            if first == 1 && arguments.len() != 6 {
                return Err(wrong("wrong number of arguments to function snippet()"));
            }
            Ok(Value::Text(snippet(
                &answer,
                mark.rowid,
                texts(),
                usize::try_from(column).ok(),
                (&open, &close, &ellipsis),
                usize::try_from(length).unwrap_or(MOST_SNIPPET_TOKENS),
            )))
        }
        "offsets" => Ok(Value::Text(offsets(&answer, mark.rowid, &texts()))),
        "matchinfo" => {
            let format = text_argument(evaluator, arguments.get(1), "pcx")?;
            match_info(&answer, mark.rowid, &format).map(Value::Bytea)
        }
        _ => Err(wrong(format!("no such function: {name}"))),
    }
}
