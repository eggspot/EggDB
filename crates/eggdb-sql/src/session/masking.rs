use super::{Block, QueryResult, Session};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::{Token, TokenKind, tokenize_in};
use crate::masking::{self, MaskFunction, UnmaskScope};
use crate::store::{KeyValueRead, KeyValueWrite};

const DEFAULT_SCHEMAS: [&str; 2] = ["dbo", "public"];

/// A `CREATE TABLE` whose columns carry `MASKED WITH (FUNCTION = '...')`: the table, its masks,
/// and the statement's text without them, which the engine runs.
pub(super) struct MaskedCreate {
    pub(super) table: String,
    pub(super) masks: Vec<(String, MaskFunction)>,
    pub(super) text: String,
}

enum MaskCommand {
    Add {
        table: String,
        column: String,
        function: MaskFunction,
    },
    Drop {
        table: String,
        column: String,
    },
    Unmask {
        granting: bool,
        scope: UnmaskScope,
        roles: Vec<String>,
    },
}

fn identifier(token: &Token<'_>) -> Option<String> {
    match &token.kind {
        TokenKind::Word(word) => Some(word.to_ascii_lowercase()),
        TokenKind::QuotedIdentifier(name) => Some(name.clone()),
        _ => None,
    }
}

fn is_word(token: Option<&Token<'_>>, word: &str) -> bool {
    matches!(token.map(|token| &token.kind), Some(TokenKind::Word(found)) if found.eq_ignore_ascii_case(word))
}

fn significant<'t>(tokens: &'t [Token<'t>]) -> &'t [Token<'t>] {
    let mut end = tokens.len();
    while end > 0 && matches!(tokens[end - 1].kind, TokenKind::End | TokenKind::Semicolon) {
        end -= 1;
    }
    &tokens[..end]
}

fn table_name(tokens: &[Token<'_>], at: usize) -> Option<(String, usize)> {
    let first = identifier(tokens.get(at)?)?;
    if matches!(
        tokens.get(at + 1).map(|token| &token.kind),
        Some(TokenKind::Dot)
    ) {
        let second = identifier(tokens.get(at + 2)?)?;
        let name = if DEFAULT_SCHEMAS.contains(&first.as_str()) {
            second
        } else {
            crate::schemas::qualified(&first, &second)
        };
        return Some((name, at + 3));
    }
    Some((first, at + 1))
}

fn masked_with(tokens: &[Token<'_>], at: usize) -> Option<(MaskFunctionText, usize)> {
    if !(is_word(tokens.get(at), "masked") && is_word(tokens.get(at + 1), "with")) {
        return None;
    }
    if !matches!(
        tokens.get(at + 2).map(|token| &token.kind),
        Some(TokenKind::LeftParen)
    ) || !is_word(tokens.get(at + 3), "function")
    {
        return None;
    }
    if !matches!(
        tokens.get(at + 4).map(|token| &token.kind),
        Some(TokenKind::Operator("="))
    ) {
        return None;
    }
    let Some(TokenKind::String(text)) = tokens.get(at + 5).map(|token| &token.kind) else {
        return None;
    };
    if !matches!(
        tokens.get(at + 6).map(|token| &token.kind),
        Some(TokenKind::RightParen)
    ) {
        return None;
    }
    Some((MaskFunctionText(text.to_string()), at + 7))
}

struct MaskFunctionText(String);

/// What `GRANT UNMASK` names from `at` on: `ON SCHEMA::s`, `ON [OBJECT::]t`, `ON t(c)`, or nothing
/// for the whole database.
fn unmask_scope(tokens: &[Token<'_>], at: usize) -> Option<(UnmaskScope, usize)> {
    if !is_word(tokens.get(at), "on") {
        return Some((UnmaskScope::Database, at));
    }
    let class = |word: &str| {
        is_word(tokens.get(at + 1), word)
            && matches!(
                tokens.get(at + 2).map(|token| &token.kind),
                Some(TokenKind::DoubleColon)
            )
    };
    if class("schema") {
        let schema = identifier(tokens.get(at + 3)?)?;
        let schema = match DEFAULT_SCHEMAS.contains(&schema.as_str()) {
            true => crate::schemas::DEFAULT_SCHEMA.to_owned(),
            false => schema,
        };
        return Some((UnmaskScope::Schema(schema), at + 4));
    }
    let start = if class("object") { at + 3 } else { at + 1 };
    let (table, next) = table_name(tokens, start)?;
    if !matches!(
        tokens.get(next).map(|token| &token.kind),
        Some(TokenKind::LeftParen)
    ) {
        return Some((UnmaskScope::Table(table), next));
    }
    let column = identifier(tokens.get(next + 1)?)?;
    let closes = matches!(
        tokens.get(next + 2).map(|token| &token.kind),
        Some(TokenKind::RightParen)
    );
    closes.then_some((UnmaskScope::Column(table, column), next + 3))
}

fn command_of(tokens: &[Token<'_>]) -> SqlResult<Option<MaskCommand>> {
    let tokens = significant(tokens);
    if is_word(tokens.first(), "grant") || is_word(tokens.first(), "revoke") {
        let granting = is_word(tokens.first(), "grant");
        let preposition = if granting { "to" } else { "from" };
        if !is_word(tokens.get(1), "unmask") {
            return Ok(None);
        }
        let Some((scope, at)) = unmask_scope(tokens, 2) else {
            return Ok(None);
        };
        if !is_word(tokens.get(at), preposition) {
            return Ok(None);
        }
        let mut roles = Vec::new();
        for pair in tokens[at + 1..].chunks(2) {
            let Some(role) = pair.first().and_then(identifier) else {
                return Ok(None);
            };
            if pair
                .get(1)
                .is_some_and(|token| !matches!(token.kind, TokenKind::Comma))
            {
                return Ok(None);
            }
            roles.push(role);
        }
        return Ok((!roles.is_empty()).then_some(MaskCommand::Unmask {
            granting,
            scope,
            roles,
        }));
    }
    if !(is_word(tokens.first(), "alter") && is_word(tokens.get(1), "table")) {
        return Ok(None);
    }
    let Some((table, at)) = table_name(tokens, 2) else {
        return Ok(None);
    };
    if !(is_word(tokens.get(at), "alter") && is_word(tokens.get(at + 1), "column")) {
        return Ok(None);
    }
    let Some(column) = tokens.get(at + 2).and_then(identifier) else {
        return Ok(None);
    };
    let rest = at + 3;
    if is_word(tokens.get(rest), "drop")
        && is_word(tokens.get(rest + 1), "masked")
        && tokens.len() == rest + 2
    {
        return Ok(Some(MaskCommand::Drop { table, column }));
    }
    if is_word(tokens.get(rest), "add")
        && let Some((text, end)) = masked_with(tokens, rest + 1)
        && end == tokens.len()
    {
        let function = MaskFunction::parse(&text.0)?;
        return Ok(Some(MaskCommand::Add {
            table,
            column,
            function,
        }));
    }
    Ok(None)
}

fn undefined_table(table: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_TABLE,
        format!("relation \"{table}\" does not exist"),
    )
    .with_sqlserver_code(4902)
}

fn column_of(reader: &dyn KeyValueRead, table: &str, column: &str) -> SqlResult<String> {
    let bytes = reader
        .get(&crate::encoding::table_key(table))?
        .ok_or_else(|| undefined_table(table))?;
    let definition = crate::encoding::TableDefinition::decode(table, &bytes)?;
    definition
        .columns
        .iter()
        .find(|known| known.name.eq_ignore_ascii_case(column))
        .map(|known| known.name.clone())
        .ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{column}\" of relation \"{table}\" does not exist"),
            )
            .with_sqlserver_code(4924)
        })
}

fn not_allowed(what: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied: only a superuser{what} may do this"),
    )
    .with_sqlserver_code(15247)
}

impl Session<'_> {
    pub(super) fn with_block_writer(
        &mut self,
        write: impl FnOnce(&mut dyn KeyValueWrite) -> SqlResult<()>,
    ) -> SqlResult<()> {
        if let Block::Writing(writer) = &mut self.block {
            return write(writer);
        }
        let mut writer = self.store.begin_boxed_write()?;
        write(&mut writer)?;
        writer.commit_boxed()
    }

    fn owns_or_superuser(&mut self, table: &str) -> SqlResult<bool> {
        let Some(role) = self.settings.checked_role.clone() else {
            return Ok(true);
        };
        self.with_block_reader(|reader| {
            let owner = crate::roles::owner_of(reader, table)?;
            Ok(owner.is_some_and(|owner| {
                crate::roles::role_closure(reader, &role).is_ok_and(|held| held.contains(&owner))
            }))
        })
    }

    /// Runs `text` when it is one of the masking commands: `ALTER TABLE t ALTER COLUMN c ADD
    /// MASKED WITH (FUNCTION = '...')`, `... DROP MASKED`, `GRANT UNMASK [ON ...] TO r` or `REVOKE
    /// UNMASK [ON ...] FROM r` (D1362); whether it was.
    pub(super) fn prepare_masking_commands(
        &mut self,
        text: &str,
        on_result: &mut dyn FnMut(QueryResult) -> bool,
    ) -> SqlResult<bool> {
        let lowered = text.to_ascii_lowercase();
        if !(lowered.contains("masked") || lowered.contains("unmask")) {
            return Ok(false);
        }
        let Ok(tokens) = tokenize_in(text, self.dialect) else {
            return Ok(false);
        };
        let Some(command) = command_of(&tokens)? else {
            return Ok(false);
        };
        let tag = match command {
            MaskCommand::Add {
                table,
                column,
                function,
            } => {
                if !self.owns_or_superuser(&table)? {
                    return Err(not_allowed(" or the table's owner"));
                }
                let column = self.with_block_reader(|reader| column_of(reader, &table, &column))?;
                self.with_block_writer(|writer| {
                    masking::set_mask(writer, &table, &column, &function)
                })?;
                "ALTER TABLE"
            }
            MaskCommand::Drop { table, column } => {
                if !self.owns_or_superuser(&table)? {
                    return Err(not_allowed(" or the table's owner"));
                }
                let column = self.with_block_reader(|reader| column_of(reader, &table, &column))?;
                self.with_block_writer(|writer| {
                    masking::drop_mask(writer, &table, &column).map(|_| ())
                })?;
                "ALTER TABLE"
            }
            MaskCommand::Unmask {
                granting,
                scope,
                roles,
            } => {
                if self.settings.checked_role.is_some() {
                    return Err(not_allowed(""));
                }
                let scope = match scope {
                    UnmaskScope::Column(table, column) => {
                        let column =
                            self.with_block_reader(|reader| column_of(reader, &table, &column))?;
                        UnmaskScope::Column(table, column)
                    }
                    UnmaskScope::Table(table) => {
                        self.with_block_reader(|reader| {
                            match reader.get(&crate::encoding::table_key(&table))? {
                                Some(_) => Ok(()),
                                None => Err(undefined_table(&table)),
                            }
                        })?;
                        UnmaskScope::Table(table)
                    }
                    other => other,
                };
                self.with_block_writer(|writer| {
                    for role in &roles {
                        if granting {
                            masking::grant_unmask(writer, role, &scope)?;
                        } else {
                            masking::revoke_unmask(writer, role, &scope)?;
                        }
                    }
                    Ok(())
                })?;
                if granting { "GRANT" } else { "REVOKE" }
            }
        };
        on_result(QueryResult::command(tag));
        Ok(true)
    }

    /// The masks a `CREATE TABLE` declares on its columns with `MASKED WITH (FUNCTION =
    /// '...')`, and its text without them.
    pub(super) fn masked_columns_declared(&self, text: &str) -> SqlResult<Option<MaskedCreate>> {
        if !text.to_ascii_lowercase().contains("masked") {
            return Ok(None);
        }
        let Ok(tokens) = tokenize_in(text, self.dialect) else {
            return Ok(None);
        };
        if !(is_word(tokens.first(), "create") && is_word(tokens.get(1), "table")) {
            return Ok(None);
        }
        let mut at = 2;
        if is_word(tokens.get(at), "if")
            && is_word(tokens.get(at + 1), "not")
            && is_word(tokens.get(at + 2), "exists")
        {
            at += 3;
        }
        let Some((table, after_name)) = table_name(&tokens, at) else {
            return Ok(None);
        };
        if !matches!(
            tokens.get(after_name).map(|token| &token.kind),
            Some(TokenKind::LeftParen)
        ) {
            return Ok(None);
        }
        let mut masks = Vec::new();
        let mut removed: Vec<(usize, usize)> = Vec::new();
        let mut depth = 0usize;
        let mut column: Option<String> = None;
        let mut expecting_name = false;
        let mut index = after_name;
        while let Some(token) = tokens.get(index) {
            match token.kind {
                TokenKind::LeftParen => {
                    depth += 1;
                    if depth == 1 {
                        expecting_name = true;
                    }
                }
                TokenKind::RightParen => depth = depth.saturating_sub(1),
                TokenKind::Comma if depth == 1 => expecting_name = true,
                _ if depth == 1 && expecting_name => {
                    column = identifier(token);
                    expecting_name = false;
                }
                _ => {}
            }
            if depth == 1
                && let Some((function, end)) = masked_with(&tokens, index)
            {
                let Some(name) = column.clone() else {
                    return Ok(None);
                };
                masks.push((name, MaskFunction::parse(&function.0)?));
                removed.push((token.start, tokens[end - 1].end));
                index = end;
                continue;
            }
            index += 1;
        }
        if masks.is_empty() {
            return Ok(None);
        }
        let mut stripped = String::with_capacity(text.len());
        let mut kept_from = 0;
        for (start, end) in removed {
            stripped.push_str(&text[kept_from..start]);
            kept_from = end;
        }
        stripped.push_str(&text[kept_from..]);
        Ok(Some(MaskedCreate {
            table,
            masks,
            text: stripped,
        }))
    }

    /// Stores the masks a `CREATE TABLE` that ran declared.
    pub(super) fn record_masks(&mut self, create: &MaskedCreate) -> SqlResult<()> {
        let mut resolved = Vec::new();
        for (column, function) in &create.masks {
            let column =
                self.with_block_reader(|reader| column_of(reader, &create.table, column))?;
            resolved.push((column, function.clone()));
        }
        self.with_block_writer(|writer| {
            for (column, function) in &resolved {
                masking::set_mask(writer, &create.table, column, function)?;
            }
            Ok(())
        })
    }
}
