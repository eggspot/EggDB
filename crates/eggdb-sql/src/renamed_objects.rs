use crate::ast::ExprKind;
use crate::dialect::Dialect;
use crate::encoding::{TableDefinition, table_key};
use crate::error::SqlResult;
use crate::eval::{Scope, Source};
use crate::lexer::{Token, TokenKind, tokenize};
use crate::partitions::KeyPart;
use crate::pg_keywords::quote_ident;
use crate::schemas::{base_name, schema_of};
use crate::store::KeyValueWrite;
use crate::types::SqlType;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

const SEQUENCE_FUNCTIONS: [&str; 3] = ["nextval", "currval", "setval"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenamedKind {
    Sequence,
    Routine,
    /// A routine whose every use is written with its schema.
    RoutineWithItsSchema,
    Type,
}

/// A sequence, routine or type that `ALTER ... RENAME TO` or `SET SCHEMA` gives another name.
/// Defaults, checks, generated columns, index expressions, partition keys, policies, trigger
/// conditions and views are kept as text, so each one that names it is written again.
pub(crate) struct RenamedObject<'n> {
    pub(crate) kind: RenamedKind,
    pub(crate) from: &'n str,
    pub(crate) to: &'n str,
    /// Which of the routines called `from` is renamed, when others keep the name.
    pub(crate) overload: Option<&'n OverloadChoice>,
}

/// The parameters a call of a routine fills: their types, and how many have no default.
pub(crate) struct Signature {
    pub(crate) types: Vec<SqlType>,
    pub(crate) required: usize,
}

impl Signature {
    fn takes(&self, arguments: usize) -> bool {
        (self.required..=self.types.len()).contains(&arguments)
    }

    fn matches(&self, given: &[Option<SqlType>]) -> bool {
        given.iter().zip(&self.types).all(|(given, wanted)| {
            given.map(SqlType::without_modifier) == Some(wanted.without_modifier())
        })
    }
}

/// Tells the calls of the renamed routine from those of the others with its name: by how many
/// arguments they have, then by the arguments' types.
pub(crate) struct OverloadChoice {
    renamed: Signature,
    others: Vec<Signature>,
    types_at: RefCell<HashMap<usize, Vec<Option<SqlType>>>>,
    undecided: Cell<bool>,
}

impl OverloadChoice {
    pub(crate) fn new(renamed: Signature, others: Vec<Signature>) -> Self {
        Self {
            renamed,
            others,
            types_at: RefCell::default(),
            undecided: Cell::new(false),
        }
    }

    /// Whether a call was met that more than one of the routines could answer.
    pub(crate) fn is_undecided(&self) -> bool {
        self.undecided.get()
    }

    /// Notes the argument types of the calls in `text`, an expression over the columns of `table`.
    fn read_calls(&self, text: &str, table: Option<&TableDefinition>) {
        let mut types_at = self.types_at.borrow_mut();
        types_at.clear();
        let settings = crate::pg_catalog::statement_settings();
        let Ok(expr) = crate::row_security::condition_expression(text, &settings) else {
            return;
        };
        let scope = match table {
            Some(table) => Scope::One(Source {
                table,
                label: base_name(&table.name),
                offset: 0,
            }),
            None => Scope::empty(),
        };
        crate::expression_walk::visit(&expr, &mut |part| {
            if let ExprKind::Function { name, arguments } = &part.kind {
                let written = if name == crate::routines::ROUTINE_CALL {
                    arguments.get(2..).unwrap_or(&[])
                } else {
                    arguments.as_slice()
                };
                let types = written
                    .iter()
                    .map(|argument| match argument.kind {
                        ExprKind::Literal(
                            crate::ast::Literal::String(_) | crate::ast::Literal::Null,
                        ) => None,
                        _ => crate::typing::static_type(argument, scope),
                    })
                    .collect();
                types_at.insert(part.position, types);
            }
        });
    }

    fn forget_calls(&self) {
        self.types_at.borrow_mut().clear();
    }

    /// Whether the call whose name is the tokens from `first` to `last` is of the renamed routine.
    fn is_called(&self, tokens: &[Token<'_>], first: usize, last: usize) -> bool {
        let count = argument_count(tokens, last + 1);
        if !self.renamed.takes(count) {
            return false;
        }
        if !self.others.iter().any(|other| other.takes(count)) {
            return true;
        }
        let types_at = self.types_at.borrow();
        let given = [first, last]
            .into_iter()
            .filter_map(|at| tokens.get(at))
            .find_map(|token| types_at.get(&token.start));
        if let Some(given) = given {
            if self.renamed.matches(given) {
                return true;
            }
            if self
                .others
                .iter()
                .any(|other| other.takes(count) && other.matches(given))
            {
                return false;
            }
        }
        self.undecided.set(true);
        false
    }
}

/// How many arguments stand in the parentheses that open at `open`.
fn argument_count(tokens: &[Token<'_>], open: usize) -> usize {
    let mut depth = 0usize;
    let mut commas = 0;
    let mut is_empty = true;
    for token in tokens.iter().skip(open + 1) {
        match &token.kind {
            TokenKind::RightParen if depth == 0 => break,
            TokenKind::LeftParen | TokenKind::LeftBracket => depth += 1,
            TokenKind::RightParen | TokenKind::RightBracket => depth = depth.saturating_sub(1),
            TokenKind::Comma if depth == 0 => commas += 1,
            _ => {}
        }
        is_empty = false;
    }
    if is_empty { 0 } else { commas + 1 }
}

impl RenamedObject<'_> {
    fn is_named_by(&self, parts: &[&str], path: &[String]) -> bool {
        match parts {
            [name] => {
                *name == base_name(self.from)
                    && path.iter().any(|schema| schema == schema_of(self.from))
            }
            [.., schema, name] => *name == base_name(self.from) && *schema == schema_of(self.from),
            [] => false,
        }
    }

    fn new_name(&self, was_qualified: bool) -> String {
        let base = quote_ident(base_name(self.to));
        if was_qualified
            || self.kind == RenamedKind::RoutineWithItsSchema
            || schema_of(self.from) != schema_of(self.to)
        {
            format!("{}.{base}", quote_ident(schema_of(self.to)))
        } else {
            base
        }
    }

    /// `text` with every use of the object under its new name, or `None` when it has none.
    pub(crate) fn rewritten(&self, text: &str, path: &[String]) -> Option<String> {
        let tokens = tokenize(text).ok()?;
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut casts = Vec::new();
        let mut at = 0;
        while let Some(token) = tokens.get(at) {
            match &token.kind {
                TokenKind::LeftParen => casts.push(is_word(before(&tokens, at, 1), "cast")),
                TokenKind::RightParen => {
                    casts.pop();
                }
                _ => {}
            }
            let in_cast = casts.last().copied().unwrap_or(false);
            let Some((end, name)) = self.use_at(&tokens, at, in_cast, path) else {
                at += 1;
                continue;
            };
            let last = tokens.get(end)?;
            out.push_str(text.get(copied..token.start)?);
            out.push_str(&name);
            copied = last.end;
            at = end + 1;
        }
        if copied == 0 {
            return None;
        }
        out.push_str(text.get(copied..)?);
        Some(out)
    }

    fn use_at(
        &self,
        tokens: &[Token<'_>],
        at: usize,
        in_cast: bool,
        path: &[String],
    ) -> Option<(usize, String)> {
        if let TokenKind::String(text) = &tokens.get(at)?.kind {
            return (self.kind == RenamedKind::Sequence && names_a_sequence(tokens, at))
                .then(|| self.sequence_constant(text, path))
                .flatten()
                .map(|name| (at, name));
        }
        let previous = before(tokens, at, 1);
        if previous == Some(&TokenKind::Dot) {
            return None;
        }
        let mut parts = vec![identifier(&tokens.get(at)?.kind)?];
        let mut end = at;
        while tokens.get(end + 1).map(|token| &token.kind) == Some(&TokenKind::Dot)
            && let Some(part) = tokens
                .get(end + 2)
                .and_then(|token| identifier(&token.kind))
        {
            parts.push(part);
            end += 2;
        }
        let next = tokens.get(end + 1).map(|token| &token.kind);
        let used = match self.kind {
            RenamedKind::Routine | RenamedKind::RoutineWithItsSchema => {
                next == Some(&TokenKind::LeftParen)
            }
            RenamedKind::Type => {
                previous == Some(&TokenKind::DoubleColon)
                    || in_cast && is_word(previous, "as")
                    || matches!(next, Some(TokenKind::String(_)))
            }
            RenamedKind::Sequence => is_word(previous, "from") || is_word(previous, "join"),
        };
        let is_chosen = || {
            self.overload
                .is_none_or(|choice| choice.is_called(tokens, at, end))
        };
        (used && self.is_named_by(&parts, path) && is_chosen())
            .then(|| (end, self.new_name(parts.len() > 1)))
    }

    fn sequence_constant(&self, written: &str, path: &[String]) -> Option<String> {
        let found = crate::sequences::regclass_name(written).ok()?;
        let has_schema = written.contains('.');
        let named = if has_schema || crate::schemas::is_qualified(&found) {
            found == self.from
        } else {
            self.is_named_by(&[found.as_str()], path)
        };
        named.then(|| format!("'{}'", self.new_name(has_schema).replace('\'', "''")))
    }
}

fn before<'t, 's>(tokens: &'t [Token<'s>], at: usize, by: usize) -> Option<&'t TokenKind<'s>> {
    tokens.get(at.checked_sub(by)?).map(|token| &token.kind)
}

fn is_word(kind: Option<&TokenKind<'_>>, word: &str) -> bool {
    matches!(kind, Some(TokenKind::Word(found)) if found == word)
}

fn identifier<'t>(kind: &'t TokenKind<'_>) -> Option<&'t str> {
    match kind {
        TokenKind::Word(word) => Some(word.as_ref()),
        TokenKind::QuotedIdentifier(name) => Some(name.as_str()),
        _ => None,
    }
}

fn names_a_sequence(tokens: &[Token<'_>], at: usize) -> bool {
    let argument = before(tokens, at, 1) == Some(&TokenKind::LeftParen)
        && SEQUENCE_FUNCTIONS
            .iter()
            .any(|function| is_word(before(tokens, at, 2), function));
    let cast = tokens.get(at + 1).map(|token| &token.kind) == Some(&TokenKind::DoubleColon)
        && is_word(tokens.get(at + 2).map(|token| &token.kind), "regclass");
    argument || cast
}

/// Writes every stored text that uses the object again, under its new name; `true` when one did.
pub(crate) fn rewrite_uses(
    writer: &mut dyn KeyValueWrite,
    renamed: &RenamedObject<'_>,
) -> SqlResult<bool> {
    let session_path = crate::schemas::relation_path(&*writer)?;
    let mut any = false;
    for mut table in crate::indexes::every_table(&*writer)? {
        let mut path = session_path.clone();
        path.push(schema_of(&table.name).to_owned());
        let mut changed = false;
        let shape = renamed.overload.map(|_| table.clone());
        let read_calls = |text: &str| {
            if let Some(choice) = renamed.overload {
                choice.read_calls(text, shape.as_ref());
            }
        };
        let mut rewrite = |text: &mut String| {
            read_calls(text);
            if let Some(new) = renamed.rewritten(text, &path) {
                *text = new;
                changed = true;
            }
        };
        let elsewhere: Vec<usize> = table
            .default_dialects
            .iter()
            .filter(|entry| entry.dialect != Dialect::PostgreSql)
            .map(|entry| entry.column)
            .collect();
        for (at, column) in table.columns.iter_mut().enumerate() {
            if let Some(default) = &mut column.default
                && !elsewhere.contains(&at)
            {
                rewrite(default);
            }
        }
        for check in &mut table.checks {
            if check.dialect == Dialect::PostgreSql {
                rewrite(&mut check.expression);
            }
        }
        for generated in &mut table.generated {
            if generated.dialect == Dialect::PostgreSql {
                rewrite(&mut generated.expression);
            }
        }
        for index in &mut table.indexes {
            let computed = &mut index.computed;
            for expression in computed
                .expressions
                .iter_mut()
                .flatten()
                .chain(computed.predicate.iter_mut())
                .filter(|expression| expression.dialect == Dialect::PostgreSql)
            {
                let mut text = expression.text.clone();
                rewrite(&mut text);
                if text != expression.text {
                    *expression = expression.with_text(text);
                }
            }
        }
        if changed {
            crate::alter::save(writer, &table)?;
        }
        any |= changed;
        any |= rewrite_partition_key(writer, &table.name, renamed, &path, &read_calls)?;
        any |= crate::row_security::rewrite_conditions(writer, &table.name, &|text| {
            read_calls(text);
            renamed.rewritten(text, &path)
        })?;
    }
    if let Some(choice) = renamed.overload {
        choice.forget_calls();
    }
    for mut view in crate::views::every_view(&*writer)? {
        if view.dialect != Dialect::PostgreSql {
            continue;
        }
        if let Some(query) = renamed.rewritten(&view.query, &view.search_path) {
            view.query = query;
            writer.put(&table_key(&view.name), &view.encode())?;
            any = true;
        }
    }
    any |= crate::materialized_views::rewrite_queries(writer, &|text, path| {
        renamed.rewritten(text, path)
    })?;
    any |= crate::triggers::rewrite_conditions(writer, &|text| {
        renamed.rewritten(text, &session_path)
    })?;
    any |= crate::user_types::rewrite_domain_texts(writer, &|text| {
        renamed.rewritten(text, &session_path)
    })?;
    Ok(any)
}

fn rewrite_partition_key(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    renamed: &RenamedObject<'_>,
    path: &[String],
    read_calls: &dyn Fn(&str),
) -> SqlResult<bool> {
    let mut record = crate::partitions::stored(&*writer, table)?;
    let Some(key) = &mut record.key else {
        return Ok(false);
    };
    let mut changed = false;
    for part in &mut key.parts {
        if let KeyPart::Expression {
            text,
            dialect: Dialect::PostgreSql,
        } = part
            && let Some(new) = {
                read_calls(text);
                renamed.rewritten(text, path)
            }
        {
            *text = new;
            changed = true;
        }
    }
    if changed {
        crate::partitions::save(writer, table, &record)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::{OverloadChoice, RenamedKind, RenamedObject, Signature};
    use crate::schemas::qualified;
    use crate::types::SqlType;

    fn rewritten(kind: RenamedKind, from: &str, to: &str, text: &str) -> Option<String> {
        let path = ["public".to_owned(), "app".to_owned()];
        RenamedObject {
            kind,
            from,
            to,
            overload: None,
        }
        .rewritten(text, &path)
    }

    #[test]
    fn a_sequence_is_found_in_the_constants_that_name_it() {
        let app = qualified("app", "s");
        let moved = qualified("app", "Orders");
        let sequence = |text: &str| rewritten(RenamedKind::Sequence, &app, &moved, text);
        assert_eq!(
            sequence("nextval('s')").as_deref(),
            Some("nextval('\"Orders\"')")
        );
        assert_eq!(
            sequence("nextval('app.s'::regclass) + 1").as_deref(),
            Some("nextval('app.\"Orders\"'::regclass) + 1")
        );
        assert_eq!(sequence("nextval('public.s')"), None);
        assert_eq!(sequence("'s' || currval('t')"), None);
    }

    #[test]
    fn a_function_is_found_where_it_is_called() {
        let routine = |text: &str| rewritten(RenamedKind::Routine, "f", "g", text);
        assert_eq!(
            routine("f(f) > public.f (2)").as_deref(),
            Some("g(f) > public.g (2)")
        );
        assert_eq!(routine("app.f(1) + f + 'f(1)'"), None);
        assert_eq!(
            rewritten(
                RenamedKind::RoutineWithItsSchema,
                "f",
                "f",
                "f(g(a)) + public.f(1)"
            )
            .as_deref(),
            Some("public.f(g(a)) + public.f(1)")
        );
    }

    #[test]
    fn one_overload_is_told_from_the_others_by_its_arguments() {
        let signature = |types: &[SqlType]| Signature {
            types: types.to_vec(),
            required: types.len(),
        };
        let choice = OverloadChoice::new(
            signature(&[SqlType::Integer]),
            vec![
                signature(&[SqlType::Text]),
                signature(&[SqlType::Integer, SqlType::Integer]),
            ],
        );
        let renamed = RenamedObject {
            kind: RenamedKind::Routine,
            from: "f",
            to: "g",
            overload: Some(&choice),
        };
        let path = ["public".to_owned()];
        let mut rewritten = |text: &str| {
            choice.read_calls(text, None);
            renamed.rewritten(text, &path)
        };
        assert_eq!(
            rewritten("f(1) + f(1, 2) + length(f('a'::text))").as_deref(),
            Some("g(1) + f(1, 2) + length(f('a'::text))")
        );
        assert!(!choice.is_undecided());
        assert_eq!(rewritten("f(unknown_column)"), None);
        assert!(choice.is_undecided());
    }

    #[test]
    fn a_type_is_found_in_casts_and_typed_constants() {
        let to = qualified("app", "mood");
        let kind = |text: &str| rewritten(RenamedKind::Type, "mood", &to, text);
        assert_eq!(
            kind("mood = 'ok'::mood OR CAST(x AS mood) = mood 'sad'").as_deref(),
            Some("mood = 'ok'::app.mood OR CAST(x AS app.mood) = app.mood 'sad'")
        );
        assert_eq!(kind("SELECT a AS mood FROM t"), None);
    }
}
