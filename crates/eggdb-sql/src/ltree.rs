//! PostgreSQL's ltree extension (#360), written from its manual: `ltree` paths of labels,
//! `lquery` patterns (`*{n,m}`, alternatives with `|`, the modifiers `@` for case-insensitive,
//! `*` for prefix and `%` for underscore-separated words, `!` for negation, and quantifiers on
//! any level), `ltxtquery` word queries with `&`, `|` and `!`, their operators and the
//! functions `subltree`, `subpath`, `nlevel`, `index`, `text2ltree`, `ltree2text` and `lca`.

use crate::arrays::ArrayElement;
use crate::contrib_types::{ContribKind, contrib_of, of_kind};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::cmp::Ordering;

const MOST_LEVELS: usize = 65_535;
const LONGEST_LABEL: usize = 1_000;

fn syntax_error(what: &str, at: usize) -> SqlError {
    SqlError::new(SqlState::SYNTAX_ERROR, format!("{what} syntax error at character {}", at + 1))
}

fn is_label_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '-'
}

/// The labels of the path written as `text`; none for the empty path.
pub(crate) fn parse_path(text: &str) -> SqlResult<Vec<String>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut labels = Vec::new();
    let mut at = text.len() - text.trim_start().len();
    for label in trimmed.split('.') {
        let length = label.chars().count();
        if length == 0 || !label.chars().all(is_label_character) {
            let offset = label.chars().position(|character| !is_label_character(character)).unwrap_or(0);
            return Err(syntax_error("ltree", at + offset));
        }
        if length > LONGEST_LABEL {
            return Err(SqlError::new(
                SqlState::NAME_TOO_LONG,
                format!("label string is too long: the most is {LONGEST_LABEL} characters"),
            ));
        }
        labels.push(label.to_owned());
        at += label.len() + 1;
    }
    if labels.len() > MOST_LEVELS {
        return Err(SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("number of ltree labels ({}) exceeds the maximum allowed ({MOST_LEVELS})", labels.len()),
        ));
    }
    Ok(labels)
}

fn labels(text: &str) -> Vec<&str> {
    if text.is_empty() { Vec::new() } else { text.split('.').collect() }
}

/// Paths compare label by label, a shorter label first when one is the start of the other,
/// and a path before the paths it is the start of.
pub(crate) fn compare_paths(left: &str, right: &str) -> Ordering {
    let (left, right) = (labels(left), labels(right));
    for (a, b) in left.iter().zip(&right) {
        let order = a.as_bytes().cmp(b.as_bytes());
        if order != Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Variant {
    word: String,
    prefix: bool,
    folded: bool,
    by_words: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Level {
    any: bool,
    negated: bool,
    variants: Vec<Variant>,
    low: usize,
    high: usize,
}

fn variant(text: &str, what: &str, at: usize) -> SqlResult<Variant> {
    let word: String = text.chars().take_while(|character| is_label_character(*character)).collect();
    if word.is_empty() {
        return Err(syntax_error(what, at));
    }
    let mut found = Variant {
        word,
        prefix: false,
        folded: false,
        by_words: false,
    };
    for modifier in text[found.word.len()..].chars() {
        match modifier {
            '@' => found.folded = true,
            '*' => found.prefix = true,
            '%' => found.by_words = true,
            _ => return Err(syntax_error(what, at + found.word.len())),
        }
    }
    Ok(found)
}

fn quantifier(text: &str, at: usize) -> SqlResult<(usize, usize)> {
    let inner = text
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .ok_or_else(|| syntax_error("lquery", at))?;
    let number = |part: &str, empty: usize| -> SqlResult<usize> {
        let part = part.trim();
        if part.is_empty() {
            return Ok(empty);
        }
        part.parse::<usize>()
            .ok()
            .filter(|count| *count <= MOST_LEVELS)
            .ok_or_else(|| syntax_error("lquery", at))
    };
    let (low, high) = match inner.split_once(',') {
        Some((low, high)) => (number(low, 0)?, number(high, MOST_LEVELS)?),
        None => {
            let count = number(inner, usize::MAX)?;
            if count == usize::MAX {
                return Err(syntax_error("lquery", at));
            }
            (count, count)
        }
    };
    if low > high {
        return Err(SqlError::new(
            SqlState::SYNTAX_ERROR,
            "lquery syntax error: low boundary is greater than high boundary",
        ));
    }
    Ok((low, high))
}

/// The levels of the `lquery` written as `text`.
pub(crate) fn parse_lquery(text: &str) -> SqlResult<Vec<Level>> {
    let trimmed = text.trim();
    let mut levels = Vec::new();
    let mut at = text.len() - text.trim_start().len();
    for part in trimmed.split('.') {
        let (body, bounds) = match part.find('{') {
            Some(open) => (&part[..open], Some(quantifier(&part[open..], at + open)?)),
            None => (part, None),
        };
        let level = if body == "*" {
            let (low, high) = bounds.unwrap_or((0, MOST_LEVELS));
            Level {
                any: true,
                negated: false,
                variants: Vec::new(),
                low,
                high,
            }
        } else {
            let (negated, alternatives) = match body.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, body),
            };
            let mut variants = Vec::new();
            let mut offset = at + usize::from(negated);
            for alternative in alternatives.split('|') {
                variants.push(variant(alternative, "lquery", offset)?);
                offset += alternative.len() + 1;
            }
            let (low, high) = bounds.unwrap_or((1, 1));
            Level {
                any: false,
                negated,
                variants,
                low,
                high,
            }
        };
        levels.push(level);
        at += part.len() + 1;
    }
    if levels.len() > MOST_LEVELS {
        return Err(SqlError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "lquery has too many levels"));
    }
    Ok(levels)
}

fn word_matches(pattern: &str, word: &str, prefix: bool, folded: bool) -> bool {
    let (pattern, word) = if folded {
        (pattern.to_lowercase(), word.to_lowercase())
    } else {
        (pattern.to_owned(), word.to_owned())
    };
    if prefix { word.starts_with(&pattern) } else { word == pattern }
}

fn variant_matches(variant: &Variant, label: &str) -> bool {
    if !variant.by_words {
        return word_matches(&variant.word, label, variant.prefix, variant.folded);
    }
    let mut words = label.split('_');
    variant
        .word
        .split('_')
        .all(|wanted| words.any(|word| word_matches(wanted, word, variant.prefix, variant.folded)))
}

fn level_matches(level: &Level, label: &str) -> bool {
    level.any || level.variants.iter().any(|variant| variant_matches(variant, label)) != level.negated
}

/// Whether the path `labels` matches the `lquery` levels.
pub(crate) fn lquery_matches(levels: &[Level], labels: &[&str]) -> bool {
    let (level_count, label_count) = (levels.len(), labels.len());
    let mut matches_from = vec![vec![false; label_count + 1]; level_count + 1];
    matches_from[level_count][label_count] = true;
    for level_at in (0..level_count).rev() {
        let level = &levels[level_at];
        for label_at in (0..=label_count).rev() {
            let most = level.high.min(label_count - label_at);
            let mut found = level.low == 0 && matches_from[level_at + 1][label_at];
            let mut count = 0;
            while !found && count < most {
                if !level_matches(level, labels[label_at + count]) {
                    break;
                }
                count += 1;
                found = count >= level.low && matches_from[level_at + 1][label_at + count];
            }
            matches_from[level_at][label_at] = found;
        }
    }
    matches_from[0][0]
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TextQuery {
    Word(Variant),
    Not(Box<TextQuery>),
    And(Box<TextQuery>, Box<TextQuery>),
    Or(Box<TextQuery>, Box<TextQuery>),
}

struct TextQueryReader<'t> {
    text: &'t str,
    at: usize,
}

impl TextQueryReader<'_> {
    fn skip_spaces(&mut self) {
        while self.text[self.at..].starts_with(char::is_whitespace) {
            self.at += self.text[self.at..].chars().next().map_or(1, char::len_utf8);
        }
    }

    fn peek(&mut self) -> Option<char> {
        self.skip_spaces();
        self.text[self.at..].chars().next()
    }

    fn either(&mut self) -> SqlResult<TextQuery> {
        let mut left = self.both()?;
        while self.peek() == Some('|') {
            self.at += 1;
            left = TextQuery::Or(Box::new(left), Box::new(self.both()?));
        }
        Ok(left)
    }

    fn both(&mut self) -> SqlResult<TextQuery> {
        let mut left = self.unary()?;
        while self.peek() == Some('&') {
            self.at += 1;
            left = TextQuery::And(Box::new(left), Box::new(self.unary()?));
        }
        Ok(left)
    }

    fn unary(&mut self) -> SqlResult<TextQuery> {
        match self.peek() {
            Some('!') => {
                self.at += 1;
                Ok(TextQuery::Not(Box::new(self.unary()?)))
            }
            Some('(') => {
                self.at += 1;
                let inner = self.either()?;
                if self.peek() != Some(')') {
                    return Err(syntax_error("ltxtquery", self.at));
                }
                self.at += 1;
                Ok(inner)
            }
            Some(_) => {
                let start = self.at;
                let rest = &self.text[start..];
                let length = rest
                    .char_indices()
                    .find(|(_, character)| !(is_label_character(*character) || matches!(character, '@' | '*' | '%')))
                    .map_or(rest.len(), |(at, _)| at);
                self.at += length;
                variant(&rest[..length], "ltxtquery", start).map(TextQuery::Word)
            }
            None => Err(syntax_error("ltxtquery", self.at)),
        }
    }
}

/// The `ltxtquery` written as `text`.
pub(crate) fn parse_ltxtquery(text: &str) -> SqlResult<TextQuery> {
    let mut reader = TextQueryReader { text, at: 0 };
    let query = reader.either()?;
    if reader.peek().is_some() {
        return Err(syntax_error("ltxtquery", reader.at));
    }
    Ok(query)
}

fn text_query_matches(query: &TextQuery, labels: &[&str]) -> bool {
    match query {
        TextQuery::Word(word) => labels.iter().any(|label| variant_matches(word, label)),
        TextQuery::Not(inner) => !text_query_matches(inner, labels),
        TextQuery::And(left, right) => text_query_matches(left, labels) && text_query_matches(right, labels),
        TextQuery::Or(left, right) => text_query_matches(left, labels) || text_query_matches(right, labels),
    }
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Text(text) | Value::Bpchar(text) => Some(text.clone()),
        other => contrib_of(other).map(|contrib| contrib.text.clone()),
    }
}

fn path_of(value: &Value) -> SqlResult<String> {
    if let Some(path) = of_kind(value, ContribKind::Ltree) {
        return Ok(path.to_owned());
    }
    let text = text_of(value).ok_or_else(|| wrong_arguments("ltree"))?;
    parse_path(&text).map(|labels| labels.join("."))
}

fn lquery_of(value: &Value) -> SqlResult<Vec<Level>> {
    parse_lquery(&text_of(value).ok_or_else(|| wrong_arguments("lquery"))?)
}

fn ltxtquery_of(value: &Value) -> SqlResult<TextQuery> {
    parse_ltxtquery(&text_of(value).ok_or_else(|| wrong_arguments("ltxtquery"))?)
}

fn wrong_arguments(what: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("operator does not exist for these {what} arguments"))
}

fn path_value(labels: &[&str]) -> Value {
    crate::contrib_types::value(ContribKind::Ltree, labels.join("."))
}

fn is_ltree(value: &Value) -> bool {
    of_kind(value, ContribKind::Ltree).is_some()
}

fn items_of(value: &Value) -> SqlResult<Vec<Value>> {
    match value {
        Value::Array(array) => Ok(crate::array_dimensions::leaves(array).into_iter().cloned().collect()),
        Value::Text(text) => Ok(crate::arrays::parse_text(text, ArrayElement::Text)?.items),
        _ => Err(wrong_arguments("ltree array")),
    }
}

fn invalid_positions() -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid positions")
}

fn sub_path(path: &str, start: i64, end: i64) -> SqlResult<Value> {
    let all = labels(path);
    let count = all.len() as i64;
    if start < 0 || end < 0 || start >= count || start > end {
        return Err(invalid_positions());
    }
    let end = end.min(count);
    Ok(path_value(&all[start as usize..end as usize]))
}

fn integer(value: &Value) -> SqlResult<i64> {
    value.as_integer().ok_or_else(|| wrong_arguments("integer"))
}

fn common_ancestor(paths: &[String]) -> Value {
    let all: Vec<Vec<&str>> = paths.iter().map(|path| labels(path)).collect();
    let Some(shortest) = all.iter().map(Vec::len).min() else {
        return Value::Null;
    };
    if shortest == 0 {
        return Value::Null;
    }
    let first = &all[0];
    let shared = (0..shortest)
        .take_while(|at| all.iter().all(|path| path[*at] == first[*at]))
        .count();
    path_value(&first[..shared.min(shortest - 1)])
}

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    let ltree = SqlType::Defined(ContribKind::Ltree.defined_type());
    match crate::contrib_types::operator_symbol(name) {
        Some("@") => return Some(SqlType::Boolean),
        Some("?@>" | "?<@" | "?~" | "?@") => return Some(ltree),
        _ => {}
    }
    match name {
        "subltree" | "subpath" | "text2ltree" | "lca" => Some(ltree),
        "nlevel" => Some(SqlType::Integer),
        "ltree2text" => Some(SqlType::Text),
        _ => None,
    }
}

/// The value of an ltree function or of an operator only ltree has.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let symbol = crate::contrib_types::operator_symbol(name);
    let known = matches!(symbol, Some("@" | "?@>" | "?<@" | "?~" | "?@"))
        || matches!(name, "subltree" | "subpath" | "nlevel" | "text2ltree" | "ltree2text" | "lca")
        || (name == "index" && values.first().is_some_and(is_ltree));
    if !known {
        return None;
    }
    if name != "lca" && values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(call(name, symbol, values))
}

fn call(name: &str, symbol: Option<&str>, values: &[Value]) -> SqlResult<Value> {
    match (symbol, values) {
        (Some("@"), [left, right]) => {
            let (path, query) = if of_kind(left, ContribKind::Ltxtquery).is_some() {
                (path_of(right)?, ltxtquery_of(left)?)
            } else {
                (path_of(left)?, ltxtquery_of(right)?)
            };
            return Ok(Value::Boolean(text_query_matches(&query, &labels(&path))));
        }
        (Some(found @ ("?@>" | "?<@" | "?~" | "?@")), [array, right]) => {
            let items = items_of(array)?;
            for item in items.iter().filter(|item| !item.is_null()) {
                let path = path_of(item)?;
                let hit = match found {
                    "?@>" => is_ancestor(&path, &path_of(right)?),
                    "?<@" => is_ancestor(&path_of(right)?, &path),
                    "?~" => lquery_matches(&lquery_of(right)?, &labels(&path)),
                    _ => text_query_matches(&ltxtquery_of(right)?, &labels(&path)),
                };
                if hit {
                    return Ok(crate::contrib_types::value(ContribKind::Ltree, path));
                }
            }
            return Ok(Value::Null);
        }
        _ => {}
    }
    match (name, values) {
        ("subltree", [path, start, end]) => sub_path(&path_of(path)?, integer(start)?, integer(end)?),
        ("subpath", [path, offset, rest @ ..]) if rest.len() <= 1 => {
            let path = path_of(path)?;
            let count = labels(&path).len() as i64;
            let mut start = integer(offset)?;
            if start < 0 {
                start += count;
            }
            let end = match rest.first() {
                Some(length) => {
                    let length = integer(length)?;
                    if length < 0 { count + length } else { start + length }
                }
                None => count,
            };
            sub_path(&path, start, end)
        }
        ("nlevel", [path]) => Ok(Value::Integer(labels(&path_of(path)?).len() as i32)),
        ("text2ltree", [text]) => Ok(crate::contrib_types::value(ContribKind::Ltree, path_of(text)?)),
        ("ltree2text", [path]) => Ok(Value::Text(path_of(path)?)),
        ("index", [path, wanted, rest @ ..]) if rest.len() <= 1 => {
            let (path, wanted) = (path_of(path)?, path_of(wanted)?);
            let (all, sought) = (labels(&path), labels(&wanted));
            let mut start = match rest.first() {
                Some(offset) => integer(offset)?,
                None => 0,
            };
            if start < 0 {
                start = (all.len() as i64 + start).max(0);
            }
            let start = start as usize;
            let found = (start..=all.len().saturating_sub(sought.len()))
                .find(|at| all.get(*at..*at + sought.len()) == Some(sought.as_slice()));
            Ok(Value::Integer(found.map_or(-1, |at| at as i32)))
        }
        ("lca", [array]) if !is_ltree(array) && !matches!(array, Value::Text(_)) => {
            if array.is_null() {
                return Ok(Value::Null);
            }
            let paths = items_of(array)?
                .iter()
                .filter(|item| !item.is_null())
                .map(path_of)
                .collect::<SqlResult<Vec<String>>>()?;
            Ok(common_ancestor(&paths))
        }
        ("lca", paths) if !paths.is_empty() && paths.len() <= 8 => {
            let paths = paths
                .iter()
                .filter(|path| !path.is_null())
                .map(path_of)
                .collect::<SqlResult<Vec<String>>>()?;
            Ok(common_ancestor(&paths))
        }
        _ => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {name} does not take these arguments"),
        )),
    }
}

fn is_ancestor(ancestor: &str, path: &str) -> bool {
    let (ancestor, path) = (labels(ancestor), labels(path));
    path.len() >= ancestor.len() && path[..ancestor.len()] == ancestor[..]
}

/// `@>` and `<@` when a side is an `ltree`, or an array of paths against one.
pub(crate) fn containment(contains: bool, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    if !is_ltree(left) && !is_ltree(right) {
        return None;
    }
    if left.is_null() || right.is_null() {
        return Some(Ok(Value::Null));
    }
    let (outer, inner) = if contains { (left, right) } else { (right, left) };
    Some((|| {
        if let Value::Array(array) = outer {
            let inner = path_of(inner)?;
            let any = crate::array_dimensions::leaves(array)
                .into_iter()
                .filter(|item| !item.is_null())
                .map(path_of)
                .collect::<SqlResult<Vec<String>>>()?
                .iter()
                .any(|path| is_ancestor(path, &inner));
            return Ok(Value::Boolean(any));
        }
        if let Value::Array(array) = inner {
            let outer = path_of(outer)?;
            let any = crate::array_dimensions::leaves(array)
                .into_iter()
                .filter(|item| !item.is_null())
                .map(path_of)
                .collect::<SqlResult<Vec<String>>>()?
                .iter()
                .any(|path| is_ancestor(&outer, path));
            return Ok(Value::Boolean(any));
        }
        Ok(Value::Boolean(is_ancestor(&path_of(outer)?, &path_of(inner)?)))
    })())
}

/// `ltree ~ lquery` and `lquery ~ ltree`.
pub(crate) fn pattern_match(left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    let lquery_left = of_kind(left, ContribKind::Lquery).is_some();
    if !is_ltree(left) && !is_ltree(right) && !lquery_left && of_kind(right, ContribKind::Lquery).is_none() {
        return None;
    }
    if left.is_null() || right.is_null() {
        return Some(Ok(Value::Null));
    }
    let (path, query) = if lquery_left || is_ltree(right) { (right, left) } else { (left, right) };
    Some(path_of(path).and_then(|path| {
        let levels = lquery_of(query)?;
        Ok(Value::Boolean(lquery_matches(&levels, &labels(&path))))
    }))
}

/// `ltree ? lquery[]`: whether the path matches any of the patterns.
pub(crate) fn matches_any(path: &Value, patterns: &Value) -> Option<SqlResult<Value>> {
    if !is_ltree(path) {
        return None;
    }
    if patterns.is_null() {
        return Some(Ok(Value::Null));
    }
    Some(path_of(path).and_then(|path| {
        let all = labels(&path);
        for pattern in items_of(patterns)?.iter().filter(|pattern| !pattern.is_null()) {
            if lquery_matches(&lquery_of(pattern)?, &all) {
                return Ok(Value::Boolean(true));
            }
        }
        Ok(Value::Boolean(false))
    }))
}

/// `ltree || ltree`, `ltree || text` and `text || ltree`.
pub(crate) fn concatenated(left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    if !is_ltree(left) && !is_ltree(right) {
        return None;
    }
    if left.is_null() || right.is_null() {
        return Some(Ok(Value::Null));
    }
    Some((|| {
        let (left, right) = (path_of(left)?, path_of(right)?);
        let joined: Vec<&str> = labels(&left).into_iter().chain(labels(&right)).collect();
        if joined.len() > MOST_LEVELS {
            return Err(SqlError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "number of ltree levels exceeds the maximum allowed"));
        }
        Ok(path_value(&joined))
    })())
}

#[cfg(test)]
mod tests {
    use super::{compare_paths, labels, lquery_matches, parse_lquery, parse_ltxtquery, parse_path, text_query_matches};
    use std::cmp::Ordering;

    fn matches(query: &str, path: &str) -> bool {
        lquery_matches(&parse_lquery(query).unwrap(), &labels(path))
    }

    #[test]
    fn lqueries_match_the_manual_examples() {
        assert!(matches("*.Astronomy.*", "Top.Science.Astronomy.Cosmology"));
        assert!(matches("*.!pictures@.*.Astronomy.*", "Top.Science.Astronomy"));
        assert!(!matches("*.!pictures@.*.Astronomy.*", "Top.Pictures.Astronomy"));
        assert!(matches("Top.*{0,2}.sport*@.!football|tennis{1,}.Russ*|Spain", "Top.Sport.Hockey.Russia"));
        assert!(matches("foo_bar%", "foo_bar_baz"));
        assert!(!matches("foo_bar%", "foo_barbaz"));
        assert!(matches("foo_bar%*", "foo1_bar2_baz"));
        assert!(matches("a.*{2}.d", "a.b.c.d"));
        assert!(!matches("a.*{2}.d", "a.b.d"));
        assert!(parse_lquery("a.*{3,1}").is_err());
    }

    #[test]
    fn paths_parse_compare_and_answer_word_queries() {
        assert_eq!(parse_path("Top.Science").unwrap(), vec!["Top", "Science"]);
        assert!(parse_path("Top..Science").is_err());
        assert!(parse_path("a.b c").is_err());
        assert_eq!(compare_paths("a.b", "a.b.c"), Ordering::Less);
        assert_eq!(compare_paths("a.bc", "a.b"), Ordering::Greater);
        let query = parse_ltxtquery("Europe & Russia*@ & !Transportation").unwrap();
        assert!(text_query_matches(&query, &labels("Top.Countries.Europe.Russia")));
        assert!(!text_query_matches(&query, &labels("Top.Europe.Russia.Transportation")));
    }
}
