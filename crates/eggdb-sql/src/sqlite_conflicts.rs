//! `ON CONFLICT` clauses of a table's constraints in SQLite's dialect: what becomes of a row
//! that breaks one, when the statement itself does not say.

use crate::ast::ConflictResolution;
use crate::constraints::PreparedChecks;
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::SqlResult;
use crate::execute::default_value;
use crate::lexer::{Token, TokenKind, tokenize_in};
use crate::store::KeyValueRead;
use crate::types::Value;
use std::cell::Cell;

thread_local! {
    static SETTLED: Cell<Option<ConflictResolution>> = const { Cell::new(None) };
}

/// Notes that the error about to be answered comes from a constraint with this clause.
fn settle_as(resolution: ConflictResolution) {
    SETTLED.with(|settled| settled.set(Some(resolution)));
}

/// Whether the last failure came from a constraint whose clause is `resolution`.
pub(crate) fn is_settled_as(resolution: ConflictResolution) -> bool {
    SETTLED.with(Cell::get) == Some(resolution)
}

pub(crate) fn forget_settled() {
    SETTLED.with(|settled| settled.set(None));
}

/// The clauses of one table's constraints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ConflictClauses {
    primary_key: Option<ConflictResolution>,
    unique: Vec<(Vec<String>, ConflictResolution)>,
    not_null: Vec<(String, ConflictResolution)>,
}

fn is_word(token: &Token<'_>, word: &str) -> bool {
    matches!(&token.kind, TokenKind::Word(text) if text.eq_ignore_ascii_case(word))
}

fn name_of(token: &Token<'_>) -> Option<String> {
    match &token.kind {
        TokenKind::Word(word) | TokenKind::String(word) => Some(word.to_lowercase()),
        TokenKind::QuotedIdentifier(name) => Some(name.to_lowercase()),
        _ => None,
    }
}

fn resolution_of(token: &Token<'_>) -> Option<ConflictResolution> {
    [
        ("rollback", ConflictResolution::Rollback),
        ("abort", ConflictResolution::Abort),
        ("fail", ConflictResolution::Fail),
        ("ignore", ConflictResolution::Ignore),
        ("replace", ConflictResolution::Replace),
    ]
    .into_iter()
    .find(|(word, _)| is_word(token, word))
    .map(|(_, resolution)| resolution)
}

/// The names in the parentheses that open at `open`, and the place after them.
fn listed(tokens: &[Token<'_>], open: usize) -> (Vec<String>, usize) {
    let mut names = Vec::new();
    let mut depth = 0usize;
    let mut starts = false;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::LeftParen => {
                depth += 1;
                starts = depth == 1;
            }
            TokenKind::RightParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return (names, at + 1);
                }
            }
            TokenKind::Comma => starts = depth == 1,
            _ if starts => {
                names.extend(name_of(token));
                starts = false;
            }
            _ => {}
        }
    }
    (names, tokens.len())
}

fn clause(tokens: &[Token<'_>], at: usize) -> Option<ConflictResolution> {
    let is_clause = tokens.get(at).is_some_and(|token| is_word(token, "on"))
        && tokens
            .get(at + 1)
            .is_some_and(|token| is_word(token, "conflict"));
    is_clause.then(|| tokens.get(at + 2).and_then(resolution_of))?
}

impl ConflictClauses {
    /// The clauses a `CREATE TABLE` text writes.
    pub(crate) fn of_text(text: &str) -> Self {
        let mut found = Self::default();
        let Ok(tokens) = tokenize_in(text, Dialect::Sqlite) else {
            return found;
        };
        let Some(open) = tokens
            .iter()
            .position(|token| token.kind == TokenKind::LeftParen)
        else {
            return found;
        };
        let mut depth = 1usize;
        let mut column: Option<String> = None;
        let mut starts = true;
        let mut at = open + 1;
        while let Some(token) = tokens.get(at) {
            match token.kind {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                TokenKind::Comma if depth == 1 => {
                    starts = true;
                    at += 1;
                    continue;
                }
                _ => {}
            }
            if depth > 1 {
                at += 1;
                continue;
            }
            let constrains = ["constraint", "primary", "unique", "check", "foreign"];
            if std::mem::take(&mut starts) {
                let is_constraint = constrains.iter().any(|word| is_word(token, word));
                column = if is_constraint { None } else { name_of(token) };
                if !is_constraint {
                    at += 1;
                    continue;
                }
            }
            let next = tokens.get(at + 1);
            if is_word(token, "primary") {
                let mut after = at + 2;
                if tokens
                    .get(after)
                    .is_some_and(|token| token.kind == TokenKind::LeftParen)
                {
                    after = listed(&tokens, after).1;
                } else {
                    while tokens
                        .get(after)
                        .is_some_and(|token| is_word(token, "asc") || is_word(token, "desc"))
                    {
                        after += 1;
                    }
                }
                found.primary_key = clause(&tokens, after).or(found.primary_key);
                at = after;
                continue;
            }
            if is_word(token, "unique") {
                let (names, after) = match next {
                    Some(next) if next.kind == TokenKind::LeftParen => listed(&tokens, at + 1),
                    _ => (column.iter().cloned().collect(), at + 1),
                };
                if let Some(resolution) = clause(&tokens, after) {
                    found.unique.push((names, resolution));
                }
                at = after;
                continue;
            }
            if is_word(token, "not") && next.is_some_and(|next| is_word(next, "null")) {
                if let (Some(column), Some(resolution)) = (&column, clause(&tokens, at + 2)) {
                    found.not_null.push((column.clone(), resolution));
                }
                at += 2;
                continue;
            }
            at += 1;
        }
        found
    }

    /// The clauses of `table`, `None` when its constraints have none.
    pub(crate) fn of_table(
        reader: &dyn KeyValueRead,
        table: &TableDefinition,
    ) -> SqlResult<Option<Self>> {
        let has_constraints = !table.primary_key.is_empty()
            || !table.indexes.is_empty()
            || table.columns.iter().any(|column| column.not_null);
        if !has_constraints {
            return Ok(None);
        }
        let Some(text) = crate::sqlite_schema_text::written_text(reader, &table.name)? else {
            return Ok(None);
        };
        if !text.to_ascii_lowercase().contains("conflict") {
            return Ok(None);
        }
        let found = Self::of_text(&text);
        Ok((found != Self::default()).then_some(found))
    }

    /// The clause of the key a row is in the way of: the primary key, or a unique index.
    pub(crate) fn for_key(
        &self,
        table: &TableDefinition,
        index: Option<usize>,
    ) -> Option<ConflictResolution> {
        let Some(index) = index else {
            return self.primary_key;
        };
        let columns: Vec<String> = table
            .indexes
            .get(index)?
            .columns
            .iter()
            .filter_map(|column| table.columns.get(*column))
            .map(|column| column.name.to_lowercase())
            .collect();
        self.unique
            .iter()
            .find(|(names, _)| *names == columns)
            .map(|(_, resolution)| *resolution)
    }

    /// Whether a row in the way of a new one may have to go.
    pub(crate) fn replaces(&self) -> bool {
        let replaces = |resolution: &ConflictResolution| *resolution == ConflictResolution::Replace;
        self.primary_key.iter().any(replaces)
            || self
                .unique
                .iter()
                .any(|(_, resolution)| replaces(resolution))
    }

    /// The one clause of the keys that an update of `columns` can break, when they agree.
    pub(crate) fn for_update(
        &self,
        table: &TableDefinition,
        columns: &[usize],
    ) -> Option<ConflictResolution> {
        let touched = |key: &[usize]| key.iter().any(|column| columns.contains(column));
        let mut found = Vec::new();
        if touched(&table.primary_key) {
            found.push(self.primary_key);
        }
        for (at, index) in table.indexes.iter().enumerate() {
            if index.unique && touched(&index.columns) {
                found.push(self.for_key(table, Some(at)));
            }
        }
        for column in columns {
            let name = table
                .columns
                .get(*column)
                .map(|column| column.name.to_lowercase());
            let clause = self
                .not_null
                .iter()
                .find(|(known, _)| Some(known) == name.as_ref());
            if let Some((_, resolution)) = clause {
                found.push(Some(*resolution));
            }
        }
        let first = found.first().copied().flatten()?;
        found
            .iter()
            .all(|other| *other == Some(first))
            .then_some(first)
    }

    fn for_null(&self, column: &str) -> Option<ConflictResolution> {
        self.not_null
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(column))
            .map(|(_, resolution)| *resolution)
    }
}

/// Notes the clause under which a conflict fails the statement.
pub(crate) fn fails_by(resolution: Option<ConflictResolution>) {
    if let Some(resolution @ (ConflictResolution::Fail | ConflictResolution::Rollback)) = resolution
    {
        settle_as(resolution);
    }
}

/// Settles what a new row's NULLs and checks break, by the statement's `OR` or the constraints'
/// clauses; `false` leaves the row out.
pub(crate) fn settle_new_row(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    checks: &PreparedChecks,
    row: &mut [Value],
    statement: Option<ConflictResolution>,
    clauses: Option<&ConflictClauses>,
) -> SqlResult<bool> {
    let numbered = table.auto_increment_column();
    for (at, column) in table.columns.iter().enumerate() {
        if !column.not_null || Some(at) == numbered || !row.get(at).is_some_and(Value::is_null) {
            continue;
        }
        let clause = clauses.and_then(|clauses| clauses.for_null(&column.name));
        match statement.or(clause) {
            Some(ConflictResolution::Ignore) => return Ok(false),
            Some(ConflictResolution::Replace) => row[at] = default_value(table, at)?,
            other => {
                fails_by(other.filter(|_| statement.is_none()));
                return Ok(true);
            }
        }
    }
    if statement != Some(ConflictResolution::Ignore) || checks.is_empty() {
        return Ok(true);
    }
    checks.generate(reader, table, row)?;
    match checks.check(reader, table, row) {
        Err(error) if crate::conflict_resolution::conflict_resolution_applies(&error) => Ok(false),
        other => other.map(|()| true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConflictResolution::{Fail, Ignore, Replace, Rollback};

    #[test]
    fn clauses_are_read_from_columns_and_table_constraints() {
        let found = ConflictClauses::of_text(
            "CREATE TABLE t (id INTEGER PRIMARY KEY ON CONFLICT REPLACE, \"A b\" TEXT NOT NULL ON \
             CONFLICT IGNORE UNIQUE, c INT DEFAULT (1) UNIQUE ON CONFLICT FAIL, d, \
             UNIQUE (c, d COLLATE NOCASE DESC) ON CONFLICT ROLLBACK, CHECK (c > 1))",
        );
        assert_eq!(found.primary_key, Some(Replace));
        assert_eq!(found.not_null, [("a b".to_owned(), Ignore)]);
        assert_eq!(
            found.unique,
            [
                (vec!["c".to_owned()], Fail),
                (vec!["c".to_owned(), "d".to_owned()], Rollback)
            ]
        );
        let none =
            ConflictClauses::of_text("CREATE TABLE t (conflict UNIQUE, PRIMARY KEY (conflict))");
        assert_eq!(none, ConflictClauses::default());
    }
}
