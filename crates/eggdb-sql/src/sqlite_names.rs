//! The names of a query's result columns as SQLite gives them: the alias as it is written, the
//! column as its table declares it, or the text of the expression.

use crate::dialect::Dialect;
use crate::lexer::{Token, TokenKind, tokenize_in};

const AFTER_ITEMS: [&str; 12] = [
    "from",
    "where",
    "group",
    "having",
    "window",
    "order",
    "limit",
    "union",
    "intersect",
    "except",
    "values",
    "returning",
];

/// What the text says of one result column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Item {
    /// `*` or `t.*`.
    Every,
    /// A column of a table, by its name.
    Column(String),
    /// A name the text gives, or an expression's own text.
    Named(String),
}

fn word<'t>(token: &'t Token<'_>) -> Option<&'t str> {
    match &token.kind {
        TokenKind::Word(word) => Some(word.as_ref()),
        _ => None,
    }
}

fn is_word(token: &Token<'_>, wanted: &str) -> bool {
    word(token).is_some_and(|word| word.eq_ignore_ascii_case(wanted))
}

/// A name as the text writes it, without its quotes.
fn written(text: &str, token: &Token<'_>) -> Option<String> {
    match &token.kind {
        TokenKind::Word(_) => text.get(token.start..token.end).map(str::to_owned),
        TokenKind::QuotedIdentifier(name) => {
            let inside = text.get(token.start + 1..token.end - 1)?;
            Some(if inside.eq_ignore_ascii_case(name) {
                inside.to_owned()
            } else {
                name.clone()
            })
        }
        TokenKind::String(name) => Some(name.to_string()),
        _ => None,
    }
}

fn ends_an_expression(token: &Token<'_>) -> bool {
    match &token.kind {
        TokenKind::Word(word) => !matches!(
            word.to_ascii_lowercase().as_str(),
            "not"
                | "and"
                | "or"
                | "is"
                | "in"
                | "like"
                | "glob"
                | "between"
                | "collate"
                | "case"
                | "when"
                | "then"
                | "else"
                | "distinct"
                | "all"
                | "escape"
                | "match"
                | "regexp"
        ),
        TokenKind::Operator(_) | TokenKind::Dot | TokenKind::Comma | TokenKind::LeftParen => false,
        _ => true,
    }
}

fn item(text: &str, tokens: &[Token<'_>]) -> Option<Item> {
    let (first, last) = (tokens.first()?, tokens.last()?);
    if matches!(last.kind, TokenKind::Operator("*")) || text.get(last.start..last.end) == Some("*")
    {
        let is_every = tokens.len() == 1
            || tokens
                .get(tokens.len() - 2)
                .is_some_and(|before| before.kind == TokenKind::Dot);
        if is_every {
            return Some(Item::Every);
        }
    }
    let before_last = tokens.len().checked_sub(2).and_then(|at| tokens.get(at));
    let is_path = tokens.iter().enumerate().all(|(at, token)| match at % 2 {
        0 => matches!(
            token.kind,
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
        ),
        _ => token.kind == TokenKind::Dot,
    });
    if is_path && tokens.len() % 2 == 1 {
        return written(text, last).map(Item::Column);
    }
    if let Some(before) = before_last {
        let is_name = matches!(
            last.kind,
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_) | TokenKind::String(_)
        );
        let is_end = is_word(last, "end")
            || is_word(last, "null")
            || is_word(last, "isnull")
            || is_word(last, "notnull");
        let is_alias = is_word(before, "as") || (ends_an_expression(before) && !is_end);
        if is_name && is_alias {
            return written(text, last).map(Item::Named);
        }
    }
    text.get(first.start..last.end)
        .map(|text| Item::Named(text.to_owned()))
}

/// What a statement's text says of its result columns, and the names of the tables it reads.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) items: Vec<Item>,
    pub(crate) tables: Vec<String>,
}

/// Reads the result columns of the first `SELECT` of `text`, or its `RETURNING`.
pub(crate) fn written_items(text: &str) -> Written {
    let mut found = Written::default();
    let Ok(tokens) = tokenize_in(text, Dialect::Sqlite) else {
        return found;
    };
    let mut depth = 0usize;
    let mut start = None;
    for (at, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LeftParen => depth += 1,
            TokenKind::RightParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        let next = || tokens.get(at + 1);
        if ["from", "join", "into", "update"]
            .iter()
            .any(|word| is_word(token, word))
            && let Some(name) = next().and_then(|name| written(text, name))
        {
            found.tables.push(name);
        }
        if token.kind == TokenKind::Comma
            && let Some(name) = next().and_then(|name| written(text, name))
        {
            found.tables.push(name);
        }
        let writes = tokens.first().is_some_and(|first| {
            ["insert", "update", "delete", "replace"]
                .iter()
                .any(|word| is_word(first, word))
        });
        let opens = is_word(token, "returning") || (is_word(token, "select") && !writes);
        if depth == 0 && start.is_none() && opens {
            start = Some(at + 1);
        }
    }
    let Some(mut from) = start else {
        return found;
    };
    while tokens
        .get(from)
        .is_some_and(|token| is_word(token, "distinct") || is_word(token, "all"))
    {
        from += 1;
    }
    let mut depth = 0usize;
    let mut first = from;
    for (at, token) in tokens.iter().enumerate().skip(from) {
        let ends = depth == 0
            && (matches!(token.kind, TokenKind::End | TokenKind::Semicolon)
                || AFTER_ITEMS.iter().any(|word| is_word(token, word)));
        if ends || (depth == 0 && token.kind == TokenKind::Comma) {
            match item(text, &tokens[first..at]) {
                Some(item) => found.items.push(item),
                None => return Written::default(),
            }
            first = at + 1;
        }
        if ends {
            break;
        }
        match token.kind {
            TokenKind::LeftParen => depth += 1,
            TokenKind::RightParen => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    found
}

/// The names for `width` result columns, `None` where the engine's own name stays; `declared`
/// answers how a table declares a column.
pub(crate) fn result_names(
    written: &Written,
    names: &[&str],
    declared: impl Fn(&str) -> Option<String>,
) -> Vec<Option<String>> {
    let wildcards = written
        .items
        .iter()
        .filter(|item| **item == Item::Every)
        .count();
    let others = written.items.len() - wildcards;
    let expands = match names.len().checked_sub(others) {
        Some(every) if wildcards > 0 => every,
        Some(0) => 0,
        _ => return names.iter().map(|name| declared(name)).collect(),
    };
    if wildcards > 1 {
        return names.iter().map(|name| declared(name)).collect();
    }
    let mut found = Vec::with_capacity(names.len());
    for item in &written.items {
        match item {
            Item::Every => {
                for _ in 0..expands {
                    let name = names.get(found.len()).copied().unwrap_or_default();
                    found.push(declared(name));
                }
            }
            Item::Column(name) => found.push(Some(declared(name).unwrap_or_else(|| name.clone()))),
            Item::Named(name) => found.push(Some(name.clone())),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str, engine: &[&str]) -> Vec<String> {
        let written = written_items(text);
        let declared = |name: &str| {
            ["Id", "Name"]
                .iter()
                .find(|known| known.eq_ignore_ascii_case(name))
                .map(|known| (*known).to_owned())
        };
        result_names(&written, engine, declared)
            .into_iter()
            .zip(engine)
            .map(|(name, own)| name.unwrap_or_else(|| (*own).to_owned()))
            .collect()
    }

    #[test]
    fn columns_are_named_as_written_and_as_declared() {
        assert_eq!(
            names(
                "SELECT id, t.NAME AS Label, count(*) , 1 + 2, upper(name) Up, CASE WHEN 1 THEN 2 END FROM People t",
                &["id", "label", "count", "?column?", "up", "case"]
            ),
            [
                "Id",
                "Label",
                "count(*)",
                "1 + 2",
                "Up",
                "CASE WHEN 1 THEN 2 END"
            ]
        );
        assert_eq!(
            names("select *, 'x' from t", &["id", "name", "?"]),
            ["Id", "Name", "'x'"]
        );
        assert_eq!(
            names(
                "WITH c AS (SELECT 5) SELECT DISTINCT x \"The X\" FROM c",
                &["the x"]
            ),
            ["The X"]
        );
        assert_eq!(
            names("INSERT INTO t VALUES (1) RETURNING ID", &["id"]),
            ["Id"]
        );
    }

    #[test]
    fn the_tables_a_statement_reads_are_listed() {
        let found = written_items("SELECT 1 FROM People p JOIN main.Eggs e, \"Other\"");
        assert!(found.tables.contains(&"People".to_owned()));
        assert!(found.tables.contains(&"Other".to_owned()));
    }
}
