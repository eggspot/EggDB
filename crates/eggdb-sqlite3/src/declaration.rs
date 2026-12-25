//! The columns a `CREATE TABLE` text declares, for virtual tables and for what
//! `sqlite3_table_column_metadata` tells.

use crate::scan::{Kind, Token, tokens, unquoted};

const AFTER_TYPE: [&str; 11] = [
    "constraint",
    "primary",
    "not",
    "null",
    "unique",
    "check",
    "default",
    "collate",
    "references",
    "generated",
    "as",
];
const TABLE_CONSTRAINTS: [&str; 5] = ["constraint", "primary", "unique", "check", "foreign"];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct DeclaredColumn {
    pub(crate) name: String,
    pub(crate) declared_type: String,
    pub(crate) hidden: bool,
    pub(crate) collation: Option<String>,
    pub(crate) auto_increment: bool,
}

fn column(text: &str, tokens: &[Token]) -> Option<DeclaredColumn> {
    let (name, rest) = tokens.split_first()?;
    let is_word = |token: &Token, word: &str| {
        token.kind == Kind::Word && text[token.place.clone()].eq_ignore_ascii_case(word)
    };
    if name.kind == Kind::Word && TABLE_CONSTRAINTS.iter().any(|word| is_word(name, word)) {
        return None;
    }
    let mut column = DeclaredColumn {
        name: unquoted(&text[name.place.clone()]),
        ..DeclaredColumn::default()
    };
    let type_end = rest
        .iter()
        .position(|token| AFTER_TYPE.iter().any(|word| is_word(token, word)))
        .unwrap_or(rest.len());
    let mut depth = 0usize;
    for token in &rest[..type_end] {
        if is_word(token, "hidden") {
            column.hidden = true;
            continue;
        }
        let written = &text[token.place.clone()];
        depth = depth.saturating_sub(usize::from(written == ")"));
        if token.kind == Kind::Word && depth == 0 && !column.declared_type.is_empty() {
            column.declared_type.push(' ');
        }
        column.declared_type.push_str(written);
        depth += usize::from(written == "(");
    }
    for (at, token) in rest.iter().enumerate().skip(type_end) {
        if is_word(token, "collate") {
            column.collation = rest
                .get(at + 1)
                .map(|name| unquoted(&text[name.place.clone()]));
        }
        column.auto_increment |= is_word(token, "autoincrement");
    }
    Some(column)
}

/// The columns `text`, a `CREATE TABLE`, declares, in order; empty when it is none.
pub(crate) fn declared_columns(text: &str) -> Vec<DeclaredColumn> {
    let tokens: Vec<Token> = tokens(text)
        .into_iter()
        .filter(|token| !matches!(token.kind, Kind::Space | Kind::Comment))
        .collect();
    let mut columns = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (at, token) in tokens.iter().enumerate() {
        match &text[token.place.clone()] {
            "(" => {
                depth += 1;
                if depth == 1 {
                    start = at + 1;
                }
            }
            "," if depth == 1 => {
                columns.extend(column(text, &tokens[start..at]));
                start = at + 1;
            }
            ")" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    columns.extend(column(text, &tokens[start..at]));
                    break;
                }
            }
            _ => {}
        }
    }
    columns
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_are_read_with_their_types_and_marks() {
        let columns = declared_columns(
            "CREATE TABLE x(id INTEGER PRIMARY KEY AUTOINCREMENT, \"a b\" VARCHAR(10, 2) COLLATE \
             NOCASE NOT NULL, limit_ HIDDEN, c INT HIDDEN, PRIMARY KEY (id), CHECK (c > 1))",
        );
        let shown: Vec<(&str, &str, bool)> = columns
            .iter()
            .map(|column| (&*column.name, &*column.declared_type, column.hidden))
            .collect();
        assert_eq!(
            shown,
            [
                ("id", "INTEGER", false),
                ("a b", "VARCHAR(10,2)", false),
                ("limit_", "", true),
                ("c", "INT", true)
            ]
        );
        assert!(columns[0].auto_increment);
        assert_eq!(columns[1].collation.as_deref(), Some("NOCASE"));
    }
}
