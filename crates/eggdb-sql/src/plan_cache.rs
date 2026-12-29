use crate::ast::{Expr, ExprKind, Literal, Select, SelectItem, Statement};
use crate::dialect::Dialect;
use crate::eval::children_mut;
use crate::lexer::{Token, TokenKind};
use crate::parser::parameter_number;
use crate::session::{Parameter, StatementFlags};
use crate::settings::Settings;
use crate::types::SqlType;
use std::sync::Arc;

const MOST_ENTRIES: usize = 64;
const LONGEST_STATEMENT: usize = 4096;
const NOT_A_LITERAL: u8 = 0;
const PARAMETER: u8 = 4;
const NULL_PARAMETER: u8 = 5;

#[derive(Default)]
pub(crate) struct PlanCache {
    entries: Vec<CachedPlan>,
    next_replaced: usize,
    key: Vec<u8>,
}

struct CachedPlan {
    hash: u64,
    key: Vec<u8>,
    dialect: Dialect,
    settings: Arc<Settings>,
    parameter_types: Vec<Option<SqlType>>,
    template: Option<Select>,
    flags: StatementFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatementShape {
    first: usize,
    stop: usize,
    hash: u64,
    placeholders: usize,
}

/// The values a statement's parameters stand for: those the client bound, and how many `?` the
/// statements before it in the same text used.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Bound<'p> {
    pub(crate) values: &'p [Parameter],
    pub(crate) placeholders_before: usize,
}

impl Bound<'_> {
    fn value_of(&self, token: &Token<'_>, placeholders: usize) -> Option<&Parameter> {
        let number = match &token.kind {
            TokenKind::Parameter(digits) => parameter_number(digits)?,
            TokenKind::NumberedParameter(number) => *number,
            TokenKind::Placeholder => self.placeholders_before + placeholders + 1,
            _ => return None,
        };
        self.values.get(number.checked_sub(1)?)
    }

    fn has_types(&self, types: &[Option<SqlType>]) -> bool {
        self.values.len() == types.len()
            && self
                .values
                .iter()
                .zip(types)
                .all(|(value, known)| value.declared_type == *known)
    }
}

fn is_parameter(kind: &TokenKind<'_>) -> bool {
    matches!(
        kind,
        TokenKind::Parameter(_) | TokenKind::Placeholder | TokenKind::NumberedParameter(_)
    )
}

fn placeholders_in(tokens: &[Token<'_>]) -> usize {
    tokens
        .iter()
        .filter(|token| matches!(token.kind, TokenKind::Placeholder))
        .count()
}

impl StatementShape {
    pub(crate) fn stop(self) -> usize {
        self.stop
    }

    /// How many `?` the statement uses.
    pub(crate) fn placeholders(self) -> usize {
        self.placeholders
    }
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum CachedStatement {
    Parsed {
        statement: Statement,
        flags: StatementFlags,
    },
    NeverCached,
    Unknown,
}

fn caches_dialect(dialect: Dialect) -> bool {
    matches!(
        dialect,
        Dialect::PostgreSql | Dialect::MySql | Dialect::Sqlite
    )
}

fn literal_class(kind: &TokenKind<'_>) -> u8 {
    match kind {
        TokenKind::Integer(_) => 1,
        TokenKind::Decimal(_) => 2,
        TokenKind::String(_) => 3,
        _ => NOT_A_LITERAL,
    }
}

fn depends_on_values_outside_the_text(kind: &TokenKind<'_>) -> bool {
    matches!(kind, TokenKind::Variable(_) | TokenKind::Binary(_))
}

fn starts_a_select(token: Option<&Token<'_>>) -> bool {
    matches!(token.map(|token| &token.kind), Some(TokenKind::Word(word)) if word.eq_ignore_ascii_case("select"))
}

fn names_columns_by_text(select: &Select, dialect: Dialect) -> bool {
    matches!(dialect, Dialect::MySql | Dialect::Sqlite | Dialect::Oracle)
        && select.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expr, alias: Some(_) } if !matches!(expr.kind, ExprKind::Column { .. }))
        })
}

fn hash_of(key: &[u8]) -> u64 {
    let mut hash = 0x9E37_79B9_7F4A_7C15_u64 ^ key.len() as u64;
    let (chunks, rest) = key.as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        hash = (hash ^ word)
            .wrapping_mul(0x0000_0100_0000_01B3)
            .rotate_left(29);
    }
    for &byte in rest {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

fn literal_of(kind: &TokenKind<'_>) -> Option<Literal> {
    Some(match kind {
        TokenKind::Integer(digits) => match digits.parse::<i64>() {
            Ok(value) => Literal::Integer(value),
            Err(_) => Literal::Decimal((*digits).to_owned()),
        },
        TokenKind::Decimal(text) => Literal::Decimal((*text).to_owned()),
        TokenKind::String(text) => Literal::String(text.as_ref().to_owned()),
        _ => return None,
    })
}

fn each_literal(expr: &mut Expr, visit: &mut impl FnMut(&mut Expr) -> bool) -> bool {
    if matches!(expr.kind, ExprKind::Literal(_)) {
        return visit(expr);
    }
    children_mut(expr)
        .into_iter()
        .all(|child| each_literal(child, visit))
}

fn every_literal_of(select: &mut Select, mut visit: impl FnMut(&mut Expr) -> bool) -> bool {
    crate::subquery::select_expressions_mut(select).all(|expr| each_literal(expr, &mut visit))
}

fn literal_tokens<'k, 't>(
    tokens: &'k [Token<'t>],
    shape: StatementShape,
) -> impl Iterator<Item = &'k Token<'t>> {
    tokens
        .get(shape.first..shape.stop)
        .unwrap_or(&[])
        .iter()
        .filter(|token| literal_class(&token.kind) != NOT_A_LITERAL || is_parameter(&token.kind))
}

/// The constant the token at `index` of a statement stands for.
fn constant_at(statement: &[Token<'_>], index: usize, bound: Bound<'_>) -> Option<Literal> {
    let token = statement.get(index)?;
    if !is_parameter(&token.kind) {
        return literal_of(&token.kind);
    }
    let value = bound.value_of(token, placeholders_in(statement.get(..index)?))?;
    Some(match &value.value {
        Some(text) => Literal::String(text.clone()),
        None => Literal::Null,
    })
}

fn token_at(literals: &[&Token<'_>], position: usize) -> Option<usize> {
    literals
        .binary_search_by_key(&position, |token| token.start)
        .ok()
}

fn literals_come_from_tokens(
    template: &mut Select,
    tokens: &[Token<'_>],
    shape: StatementShape,
    bound: Bound<'_>,
) -> bool {
    let statement = tokens.get(shape.first..shape.stop).unwrap_or(&[]);
    let literals: Vec<&Token<'_>> = literal_tokens(tokens, shape).collect();
    let mut used = vec![false; literals.len()];
    let matched = every_literal_of(template, |slot| {
        let ExprKind::Literal(found) = &slot.kind else {
            return false;
        };
        let Some(index) = token_at(&literals, slot.position) else {
            return false;
        };
        let written = token_index(statement, slot.position)
            .and_then(|index| constant_at(statement, index, bound));
        if written.as_ref() != Some(found) {
            return false;
        }
        if let Some(seen) = used.get_mut(index) {
            *seen = true;
        }
        true
    });
    matched && used.iter().all(|&seen| seen)
}

fn token_index(statement: &[Token<'_>], position: usize) -> Option<usize> {
    statement
        .binary_search_by_key(&position, |token| token.start)
        .ok()
}

fn with_literals_of(
    template: &Select,
    tokens: &[Token<'_>],
    shape: StatementShape,
    bound: Bound<'_>,
) -> Option<Select> {
    let statement = tokens.get(shape.first..shape.stop).unwrap_or(&[]);
    let mut select = template.clone();
    every_literal_of(&mut select, |slot| {
        let Some(literal) = token_index(statement, slot.position)
            .and_then(|index| constant_at(statement, index, bound))
        else {
            return false;
        };
        slot.kind = ExprKind::Literal(literal);
        true
    })
    .then_some(select)
}

impl PlanCache {
    /// Describes the statement that starts at token `first`, when it is a `SELECT` this cache
    /// may hold: a dialect whose parser turns every constant into a literal of its token
    /// alone, no variables, and at most 4 KiB of text; a parameter stands for a constant. Its key is every token
    /// with each constant's text left out, so statements that differ only in the values of
    /// their constants, written at the same byte offsets, share one entry.
    pub(crate) fn shape(
        &mut self,
        text: &str,
        tokens: &[Token<'_>],
        first: usize,
        dialect: Dialect,
        bound: Bound<'_>,
    ) -> Option<StatementShape> {
        if !caches_dialect(dialect) || !starts_a_select(tokens.get(first)) {
            return None;
        }
        let rest = tokens.get(first..)?;
        let stop = first
            + rest
                .iter()
                .position(|token| matches!(token.kind, TokenKind::Semicolon | TokenKind::End))
                .unwrap_or(rest.len());
        let start = tokens.get(first)?.start;
        let end = tokens.get(stop).map_or(text.len(), |token| token.start);
        if end.saturating_sub(start) > LONGEST_STATEMENT || u32::try_from(end).is_err() {
            return None;
        }
        self.key.clear();
        let mut placeholders = 0;
        for token in tokens.get(first..stop)? {
            if depends_on_values_outside_the_text(&token.kind) {
                return None;
            }
            let class = if is_parameter(&token.kind) {
                let value = bound.value_of(token, placeholders)?;
                placeholders += usize::from(matches!(token.kind, TokenKind::Placeholder));
                if value.value.is_some() {
                    PARAMETER
                } else {
                    NULL_PARAMETER
                }
            } else {
                literal_class(&token.kind)
            };
            self.key
                .extend_from_slice(&u32::try_from(token.start).ok()?.to_le_bytes());
            self.key
                .extend_from_slice(&u32::try_from(token.end).ok()?.to_le_bytes());
            self.key.push(class);
            if matches!(class, NOT_A_LITERAL | PARAMETER | NULL_PARAMETER) {
                self.key
                    .extend_from_slice(text.as_bytes().get(token.start..token.end)?);
            }
        }
        Some(StatementShape {
            first,
            stop,
            hash: hash_of(&self.key),
            placeholders,
        })
    }

    fn entry(
        &self,
        shape: StatementShape,
        dialect: Dialect,
        settings: &Arc<Settings>,
        bound: Bound<'_>,
    ) -> Option<usize> {
        self.entries.iter().position(|entry| {
            entry.hash == shape.hash
                && entry.dialect == dialect
                && Arc::ptr_eq(&entry.settings, settings)
                && bound.has_types(&entry.parameter_types)
                && entry.key == self.key
        })
    }

    /// The parsed statement for `shape`, the statement [`PlanCache::shape`] described last,
    /// with the constants of `tokens` in place of the cached ones.
    pub(crate) fn find(
        &self,
        shape: StatementShape,
        tokens: &[Token<'_>],
        dialect: Dialect,
        settings: &Arc<Settings>,
        bound: Bound<'_>,
    ) -> CachedStatement {
        let Some(index) = self.entry(shape, dialect, settings, bound) else {
            return CachedStatement::Unknown;
        };
        let Some(entry) = self.entries.get(index) else {
            return CachedStatement::Unknown;
        };
        match &entry.template {
            None => CachedStatement::NeverCached,
            Some(template) => match with_literals_of(template, tokens, shape, bound) {
                Some(select) => CachedStatement::Parsed {
                    statement: Statement::Select(select),
                    flags: entry.flags,
                },
                None => CachedStatement::Unknown,
            },
        }
    }

    /// Keeps `parsed`, the statement of `shape` that the parser ended at token `end`, and the
    /// [`StatementFlags`] of its tokens, for the statements of the same shape that follow. A statement that is not a plain `SELECT`, or
    /// one with a literal the parser did not take from exactly one of its constants, is
    /// remembered as never cached, so its shape is not examined again.
    pub(crate) fn remember(
        &mut self,
        shape: StatementShape,
        tokens: &[Token<'_>],
        dialect: Dialect,
        settings: &Arc<Settings>,
        bound: Bound<'_>,
        parsed: &Statement,
        end: usize,
    ) {
        if self.entry(shape, dialect, settings, bound).is_some() {
            return;
        }
        let template = match parsed {
            Statement::Select(select)
                if end == shape.stop && !names_columns_by_text(select, dialect) =>
            {
                let mut template = select.clone();
                literals_come_from_tokens(&mut template, tokens, shape, bound).then_some(template)
            }
            _ => None,
        };
        let plan = CachedPlan {
            hash: shape.hash,
            key: self.key.clone(),
            dialect,
            settings: Arc::clone(settings),
            parameter_types: bound
                .values
                .iter()
                .map(|value| value.declared_type)
                .collect(),
            template,
            flags: StatementFlags::from_tokens(
                tokens.get(shape.first..end.min(tokens.len())),
                dialect,
            ),
        };
        if self.entries.len() < MOST_ENTRIES {
            self.entries.push(plan);
            return;
        }
        if let Some(replaced) = self.entries.get_mut(self.next_replaced) {
            *replaced = plan;
        }
        self.next_replaced = (self.next_replaced + 1) % MOST_ENTRIES;
    }
}

#[cfg(test)]
mod tests {
    use super::{Bound, CachedStatement, PlanCache};
    use crate::ast::{ExprKind, Literal, Statement};
    use crate::dialect::Dialect;
    use crate::lexer::tokenize_in;
    use crate::parser::{Parameters, Parser};
    use crate::session::StatementFlags;
    use crate::settings::Settings;
    use std::sync::Arc;

    fn parsed(text: &str, dialect: Dialect, settings: &Settings) -> (Statement, usize) {
        let tokens = tokenize_in(text, dialect).expect("tokens");
        let mut parser = Parser::new(text, &tokens)
            .with_context(Parameters::Absent, settings)
            .in_dialect(dialect);
        let statement = parser.statement().expect("statement");
        (statement, parser.resume_point().0)
    }

    fn cached(
        cache: &mut PlanCache,
        text: &str,
        dialect: Dialect,
        settings: &Arc<Settings>,
    ) -> CachedStatement {
        let tokens = tokenize_in(text, dialect).expect("tokens");
        let shape = cache
            .shape(text, &tokens, 0, dialect, Bound::default())
            .expect("shape");
        let found = cache.find(shape, &tokens, dialect, settings, Bound::default());
        if matches!(found, CachedStatement::Unknown) {
            let (statement, end) = parsed(text, dialect, settings);
            cache.remember(
                shape,
                &tokens,
                dialect,
                settings,
                Bound::default(),
                &statement,
                end,
            );
        }
        found
    }

    fn literals(statement: &Statement) -> Vec<Literal> {
        let Statement::Select(select) = statement else {
            panic!("not a select");
        };
        let mut select = select.clone();
        let mut found = Vec::new();
        super::every_literal_of(&mut select, |expr| {
            if let ExprKind::Literal(literal) = &expr.kind {
                found.push(literal.clone());
            }
            true
        });
        found
    }

    #[test]
    fn a_statement_with_other_constants_of_the_same_length_is_the_parsed_one() {
        let settings = Arc::new(Settings::default());
        let mut cache = PlanCache::default();
        let first = "SELECT name, score FROM people WHERE id = 41 AND name <> 'ab'";
        let second = "SELECT name, score FROM people WHERE id = 97 AND name <> 'cd'";
        assert!(matches!(
            cached(&mut cache, first, Dialect::PostgreSql, &settings),
            CachedStatement::Unknown
        ));
        let CachedStatement::Parsed { statement, .. } =
            cached(&mut cache, second, Dialect::PostgreSql, &settings)
        else {
            panic!("the second statement was not cached");
        };
        assert_eq!(statement, parsed(second, Dialect::PostgreSql, &settings).0);
        assert_eq!(
            literals(&statement),
            vec![Literal::Integer(97), Literal::String("cd".to_owned())]
        );
    }

    #[test]
    fn every_dialect_it_caches_gives_the_parsed_statement() {
        let settings = Arc::new(Settings::default());
        for dialect in [Dialect::PostgreSql, Dialect::MySql, Dialect::Sqlite] {
            let mut cache = PlanCache::default();
            let texts = [
                "SELECT a + 1.5, 'x' FROM t WHERE b BETWEEN 10 AND 20 ORDER BY 1 LIMIT 5",
                "SELECT a + 2.5, 'y' FROM t WHERE b BETWEEN 30 AND 40 ORDER BY 2 LIMIT 7",
                "SELECT a + 9.5, 'z' FROM t WHERE b BETWEEN 99999999999999999999 AND 20 ORDER BY 1 LIMIT 5",
            ];
            for text in texts {
                if let CachedStatement::Parsed { statement, .. } =
                    cached(&mut cache, text, dialect, &settings)
                {
                    assert_eq!(statement, parsed(text, dialect, &settings).0, "{text}");
                }
            }
        }
    }

    #[test]
    fn a_cached_statement_carries_the_flags_of_its_own_tokens() {
        let settings = Arc::new(Settings::default());
        let mut parsed_from_cache = 0;
        for (first, second) in [
            (
                "SELECT a FROM t WHERE id = 1 FOR UPDATE",
                "SELECT a FROM t WHERE id = 2 FOR UPDATE",
            ),
            (
                "SELECT current_schema, 5 FROM t",
                "SELECT current_schema, 6 FROM t",
            ),
            (
                "SELECT nextval('s'), 7 FROM t",
                "SELECT nextval('r'), 8 FROM t",
            ),
            (
                "SELECT relname FROM pg_class WHERE oid = 1",
                "SELECT relname FROM pg_class WHERE oid = 2",
            ),
            (
                "SELECT a FROM t WHERE b IN (SELECT c FROM u WHERE d = 1)",
                "SELECT a FROM t WHERE b IN (SELECT c FROM u WHERE d = 2)",
            ),
        ] {
            let mut cache = PlanCache::default();
            cached(&mut cache, first, Dialect::PostgreSql, &settings);
            let tokens = tokenize_in(second, Dialect::PostgreSql).expect("tokens");
            let shape = cache
                .shape(second, &tokens, 0, Dialect::PostgreSql, Bound::default())
                .expect("shape");
            if let CachedStatement::Parsed { flags, .. } = cache.find(
                shape,
                &tokens,
                Dialect::PostgreSql,
                &settings,
                Bound::default(),
            ) {
                parsed_from_cache += 1;
                let own =
                    StatementFlags::from_tokens(tokens.get(..shape.stop()), Dialect::PostgreSql);
                assert_eq!(format!("{flags:?}"), format!("{own:?}"), "{second}");
            }
        }
        assert!(parsed_from_cache >= 3);
    }

    #[test]
    fn constants_of_another_length_or_kind_make_another_shape() {
        let settings = Arc::new(Settings::default());
        let mut cache = PlanCache::default();
        cached(
            &mut cache,
            "SELECT * FROM t WHERE id = 5",
            Dialect::PostgreSql,
            &settings,
        );
        for text in [
            "SELECT * FROM t WHERE id = 55",
            "SELECT * FROM t WHERE id = 'a'",
            "SELECT * FROM t WHERE id > 5",
        ] {
            assert!(
                matches!(
                    cached(&mut cache, text, Dialect::PostgreSql, &settings),
                    CachedStatement::Unknown
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn folded_and_unwalked_constants_are_never_cached() {
        let settings = Arc::new(Settings::default());
        for text in [
            "SELECT * FROM t WHERE id = -5",
            "SELECT * FROM t WHERE id IN (SELECT 1)",
        ] {
            let mut cache = PlanCache::default();
            cached(&mut cache, text, Dialect::PostgreSql, &settings);
            assert!(
                matches!(
                    cached(&mut cache, text, Dialect::PostgreSql, &settings),
                    CachedStatement::NeverCached
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn other_settings_dialects_and_statements_are_not_shared() {
        let settings = Arc::new(Settings::default());
        let mut cache = PlanCache::default();
        let text = "SELECT a FROM t WHERE b = 1";
        cached(&mut cache, text, Dialect::PostgreSql, &settings);
        let other = Arc::new(Settings::default());
        assert!(matches!(
            cached(&mut cache, text, Dialect::PostgreSql, &other),
            CachedStatement::Unknown
        ));
        assert!(matches!(
            cached(&mut cache, text, Dialect::Sqlite, &settings),
            CachedStatement::Unknown
        ));
        let tokens = tokenize_in("INSERT INTO t VALUES (1)", Dialect::PostgreSql).expect("tokens");
        assert!(
            cache
                .shape(
                    "INSERT INTO t VALUES (1)",
                    &tokens,
                    0,
                    Dialect::PostgreSql,
                    Bound::default()
                )
                .is_none()
        );
        let tokens = tokenize_in("SELECT $1", Dialect::PostgreSql).expect("tokens");
        assert!(
            cache
                .shape(
                    "SELECT $1",
                    &tokens,
                    0,
                    Dialect::PostgreSql,
                    Bound::default()
                )
                .is_none()
        );
        let tokens = tokenize_in("SELECT 1", Dialect::Oracle).expect("tokens");
        assert!(
            cache
                .shape("SELECT 1", &tokens, 0, Dialect::Oracle, Bound::default())
                .is_none()
        );
    }

    #[test]
    fn the_cache_holds_at_most_its_entries() {
        let settings = Arc::new(Settings::default());
        let mut cache = PlanCache::default();
        for width in 1..200 {
            let text = format!("SELECT {}", "9".repeat(width));
            cached(&mut cache, &text, Dialect::PostgreSql, &settings);
        }
        assert_eq!(cache.entries.len(), super::MOST_ENTRIES);
    }

    #[test]
    fn a_statement_with_parameters_is_parsed_once_and_takes_each_run_s_values() {
        let settings = Arc::new(Settings::default());
        for (text, dialect) in [
            (
                "SELECT name FROM people WHERE id = $1 AND name <> $2",
                Dialect::PostgreSql,
            ),
            (
                "SELECT name FROM people WHERE id = ?1 AND name <> ?2",
                Dialect::Sqlite,
            ),
            (
                "SELECT name FROM people WHERE id = ? AND name <> ?",
                Dialect::MySql,
            ),
        ] {
            let mut cache = PlanCache::default();
            let tokens = tokenize_in(text, dialect).expect("tokens");
            let mut run = |values: [&str; 2]| {
                let values = values.map(|value| crate::Parameter {
                    declared_type: None,
                    value: Some(value.to_owned()),
                });
                let bound = Bound {
                    values: &values,
                    placeholders_before: 0,
                };
                let shape = cache
                    .shape(text, &tokens, 0, dialect, bound)
                    .expect("shape");
                let found = cache.find(shape, &tokens, dialect, &settings, bound);
                let mut parser = Parser::new(text, &tokens)
                    .with_context(Parameters::Values(&values), &settings)
                    .in_dialect(dialect);
                let statement = parser.statement().expect("statement");
                match found {
                    CachedStatement::Parsed {
                        statement: kept, ..
                    } => {
                        assert_eq!(kept, statement, "{text}");
                        true
                    }
                    CachedStatement::NeverCached => panic!("{text} is never cached"),
                    CachedStatement::Unknown => {
                        let end = parser.resume_point().0;
                        cache.remember(shape, &tokens, dialect, &settings, bound, &statement, end);
                        false
                    }
                }
            };
            assert!(!run(["41", "ab"]), "{text}");
            assert!(run(["7", "a longer name"]), "{text}");
        }
    }
}
