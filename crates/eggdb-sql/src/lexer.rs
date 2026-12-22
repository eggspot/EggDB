mod mysql;
mod oracle;
mod sqlite;
mod sqlserver;

pub(crate) use oracle::swap_uniform_case;

use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use std::borrow::Cow;

pub(crate) const MAX_IDENTIFIER_BYTES: usize = 63;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TokenKind<'t> {
    Word(Cow<'t, str>),
    QuotedIdentifier(String),
    Integer(&'t str),
    Decimal(&'t str),
    Binary(Cow<'t, str>),
    String(Cow<'t, str>),
    Parameter(&'t str),
    Placeholder,
    NumberedParameter(usize),
    Variable(Cow<'t, str>),
    Operator(&'t str),
    LeftParen,
    RightParen,
    LeftBracket,
    RightBracket,
    Comma,
    Semicolon,
    Dot,
    Colon,
    DoubleColon,
    End,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token<'t> {
    pub(crate) kind: TokenKind<'t>,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

pub(crate) fn tokenize(text: &str) -> SqlResult<Vec<Token<'_>>> {
    tokenize_in(text, Dialect::PostgreSql)
}

pub(crate) fn tokenize_in(text: &str, dialect: Dialect) -> SqlResult<Vec<Token<'_>>> {
    tokenize_from(text, dialect, 0)
}

pub(crate) fn tokenize_from(
    text: &str,
    dialect: Dialect,
    start: usize,
) -> SqlResult<Vec<Token<'_>>> {
    let mut lexer = Lexer {
        text,
        bytes: text.as_bytes(),
        at: start.min(text.len()),
        dialect,
        open_executable_comments: 0,
        named_parameters: Vec::new(),
        highest_parameter: 0,
    };
    let mut tokens = Vec::with_capacity(text.len() / 4 + 2);
    loop {
        lexer.skip_space_and_comments()?;
        let start = lexer.at;
        let kind = lexer.next_kind()?;
        let done = kind == TokenKind::End;
        tokens.push(Token {
            kind,
            start,
            end: lexer.at,
        });
        if done {
            return Ok(tokens);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyStop {
    pub(crate) range: usize,
    pub(crate) at: usize,
}

pub(crate) struct ScriptTokens<'t> {
    pub(crate) tokens: Vec<Token<'t>>,
    pub(crate) copy_stop: Option<CopyStop>,
}

fn copies_from_client(tokens: &[Token<'_>]) -> bool {
    if !matches!(tokens.first().map(|token| &token.kind), Some(TokenKind::Word(word)) if word == "copy")
    {
        return false;
    }
    let mut depth = 0usize;
    for pair in tokens.windows(2) {
        match &pair[0].kind {
            TokenKind::LeftParen => depth += 1,
            TokenKind::RightParen => depth = depth.saturating_sub(1),
            TokenKind::Word(word) if depth == 0 && word == "from" => {
                return matches!(&pair[1].kind, TokenKind::Word(target)
                    if target == "stdin" || target == "stdout");
            }
            _ => {}
        }
    }
    false
}

pub(crate) fn tokenize_script<'t>(
    text: &'t str,
    dialect: Dialect,
    ranges: &[std::ops::Range<usize>],
) -> SqlResult<ScriptTokens<'t>> {
    let detects = dialect == Dialect::PostgreSql;
    let mut tokens = Vec::new();
    let mut statement_start = 0;
    let mut end = 0;
    for (index, range) in ranges.iter().enumerate() {
        let Some(part) = text.get(..range.end) else {
            continue;
        };
        end = range.end;
        let mut lexer = Lexer {
            text: part,
            bytes: part.as_bytes(),
            at: range.start.min(range.end),
            dialect,
            open_executable_comments: 0,
            named_parameters: Vec::new(),
            highest_parameter: 0,
        };
        loop {
            lexer.skip_space_and_comments()?;
            let start = lexer.at;
            let kind = lexer.next_kind()?;
            if kind == TokenKind::End {
                break;
            }
            let semicolon = kind == TokenKind::Semicolon;
            tokens.push(Token {
                kind,
                start,
                end: lexer.at,
            });
            if !semicolon {
                continue;
            }
            if detects && copies_from_client(&tokens[statement_start..]) {
                let at = lexer.at;
                tokens.push(Token {
                    kind: TokenKind::End,
                    start: at,
                    end: at,
                });
                return Ok(ScriptTokens {
                    tokens,
                    copy_stop: Some(CopyStop { range: index, at }),
                });
            }
            statement_start = tokens.len();
        }
    }
    let copy_stop = (detects && copies_from_client(&tokens[statement_start..])).then(|| CopyStop {
        range: ranges.len().saturating_sub(1),
        at: end,
    });
    tokens.push(Token {
        kind: TokenKind::End,
        start: end,
        end,
    });
    Ok(ScriptTokens { tokens, copy_stop })
}

struct Lexer<'t> {
    text: &'t str,
    bytes: &'t [u8],
    at: usize,
    dialect: Dialect,
    open_executable_comments: usize,
    named_parameters: Vec<(&'t str, usize)>,
    highest_parameter: usize,
}

const MYSQL_OPERATORS: [&str; 23] = [
    "<=>", "->>", "<=", ">=", "<>", "!=", "<<", ">>", "&&", "||", ":=", "->", "=", "<", ">", "+", "-",
    "*", "/", "%", "!", "&", "|",
];

fn starts_mysql_comment_after_dashes(next: Option<u8>) -> bool {
    next.is_none_or(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
}

fn is_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn is_identifier_part(byte: u8) -> bool {
    is_identifier_start(byte) || byte.is_ascii_digit() || byte == b'$'
}

fn is_operator_char(byte: u8) -> bool {
    b"+-*/<>=~!@#%^&|`?{}".contains(&byte)
}

const COMMON_WORDS: [&str; 47] = [
    "all", "and", "as", "asc", "begin", "between", "by", "case", "commit", "create", "delete",
    "desc", "distinct", "else", "end", "exists", "from", "group", "having", "in", "inner",
    "insert", "into", "is", "join", "key", "left", "like", "limit", "not", "null", "offset", "on",
    "or", "order", "primary", "rollback", "select", "set", "table", "then", "union", "update",
    "values", "when", "where", "with",
];

fn common_word(text: &str) -> Option<&'static str> {
    COMMON_WORDS
        .iter()
        .copied()
        .find(|word| word.eq_ignore_ascii_case(text))
}

fn truncated_identifier(mut name: String) -> String {
    if name.len() > MAX_IDENTIFIER_BYTES {
        let mut cut = MAX_IDENTIFIER_BYTES;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name.truncate(cut);
    }
    name
}

impl<'t> Lexer<'t> {
    fn peek(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.at + ahead).copied()
    }

    fn skip_space_and_comments(&mut self) -> SqlResult<()> {
        if matches!(self.dialect, Dialect::Sqlite | Dialect::Oracle) {
            self.skip_sqlite_space_and_comments();
            return Ok(());
        }
        let mysql = self.dialect == Dialect::MySql;
        loop {
            match (self.peek(0), self.peek(1)) {
                (Some(byte), _) if byte.is_ascii_whitespace() => self.at += 1,
                (Some(b'*'), Some(b'/')) if self.open_executable_comments > 0 => {
                    self.open_executable_comments -= 1;
                    self.at += 2;
                }
                (Some(b'/'), Some(b'*')) if mysql && self.peek(2) == Some(b'!') => {
                    self.at += 3;
                    self.digits();
                    self.open_executable_comments += 1;
                }
                (Some(b'-'), Some(b'-'))
                    if mysql && !starts_mysql_comment_after_dashes(self.peek(2)) =>
                {
                    return Ok(());
                }
                (Some(b'#'), _) if mysql => self.skip_line(),
                (Some(b'-'), Some(b'-')) => {
                    while let Some(byte) = self.peek(0) {
                        if byte == b'\n' {
                            break;
                        }
                        self.at += 1;
                    }
                }
                (Some(b'/'), Some(b'*')) => self.skip_block_comment()?,
                _ => return Ok(()),
            }
        }
    }

    fn skip_line(&mut self) {
        while let Some(byte) = self.peek(0) {
            if byte == b'\n' {
                break;
            }
            self.at += 1;
        }
    }

    fn skip_block_comment(&mut self) -> SqlResult<()> {
        let start = self.at;
        let mut depth = 0usize;
        loop {
            match (self.peek(0), self.peek(1)) {
                (Some(b'/'), Some(b'*')) => {
                    depth += 1;
                    self.at += 2;
                }
                (Some(b'*'), Some(b'/')) => {
                    depth -= 1;
                    self.at += 2;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                (Some(_), _) => self.at += 1,
                (None, _) => {
                    return Err(SqlError::syntax(
                        "unterminated /* comment at or near \"/*\"",
                        start,
                    ));
                }
            }
        }
    }

    fn next_kind(&mut self) -> SqlResult<TokenKind<'t>> {
        let Some(byte) = self.peek(0) else {
            return Ok(TokenKind::End);
        };
        if self.dialect == Dialect::Sqlite && byte == b'[' {
            return self.bracket_identifier();
        }
        if self.dialect == Dialect::SqlServer && byte == b'[' {
            return self.next_sqlserver_kind(byte);
        }
        let single = match byte {
            b'(' => Some(TokenKind::LeftParen),
            b')' => Some(TokenKind::RightParen),
            b'[' => Some(TokenKind::LeftBracket),
            b']' => Some(TokenKind::RightBracket),
            b',' => Some(TokenKind::Comma),
            b';' => Some(TokenKind::Semicolon),
            _ => None,
        };
        if let Some(kind) = single {
            self.at += 1;
            return Ok(kind);
        }
        if self.dialect == Dialect::MySql {
            return self.next_mysql_kind(byte);
        }
        if self.dialect == Dialect::Sqlite {
            return self.next_sqlite_kind(byte);
        }
        if self.dialect == Dialect::Oracle {
            return self.next_oracle_kind(byte);
        }
        if self.dialect == Dialect::SqlServer {
            return self.next_sqlserver_kind(byte);
        }

        match byte {
            b':' if self.peek(1) == Some(b':') => {
                self.at += 2;
                Ok(TokenKind::DoubleColon)
            }
            b':' => {
                self.at += 1;
                Ok(TokenKind::Colon)
            }
            b'.' if self.peek(1).is_some_and(|next| next.is_ascii_digit()) => self.number(),
            b'.' => {
                self.at += 1;
                Ok(TokenKind::Dot)
            }
            b'0'..=b'9' => self.number(),
            b'\'' => self.string(false),
            b'"' => self.quoted_identifier(),
            b'$' => self.dollar(),
            b'e' | b'E' if self.peek(1) == Some(b'\'') => {
                self.at += 1;
                self.string(true)
            }
            b'b' | b'B' | b'x' | b'X' if self.peek(1) == Some(b'\'') => {
                self.at += 1;
                let TokenKind::String(digits) = self.string(false)? else {
                    return Err(SqlError::syntax("syntax error in bit string", self.at));
                };
                let bits = crate::bit_strings::digits(&digits, matches!(byte, b'x' | b'X'))?;
                Ok(TokenKind::Binary(bits.into()))
            }
            b'u' | b'U' if self.peek(1) == Some(b'&') && matches!(self.peek(2), Some(b'\'' | b'"')) => {
                self.unicode_constant()
            }
            _ if is_identifier_start(byte) => Ok(self.word()),
            _ if is_operator_char(byte) => Ok(self.operator()),
            _ => {
                let character = self.text[self.at..].chars().next().unwrap_or('?');
                Err(SqlError::syntax(
                    format!("syntax error at or near \"{character}\""),
                    self.at,
                ))
            }
        }
    }

    fn next_mysql_kind(&mut self, byte: u8) -> SqlResult<TokenKind<'t>> {
        match byte {
            b'.' if self.peek(1).is_some_and(|next| next.is_ascii_digit()) => self.number(),
            b'.' => {
                self.at += 1;
                Ok(TokenKind::Dot)
            }
            b'0' if matches!(self.peek(1), Some(b'x' | b'X' | b'b')) => self.mysql_prefixed_number(),
            b'0'..=b'9' => self.number(),
            b'\'' | b'"' => self.mysql_string(byte),
            b'`' => self.backtick_identifier(),
            b'x' | b'X' if self.peek(1) == Some(b'\'') => self.blob_literal(),
            b'b' | b'B' if self.peek(1) == Some(b'\'') => self.mysql_quoted_bits(),
            b'?' => {
                self.at += 1;
                Ok(TokenKind::Placeholder)
            }
            b'@' => self.variable(),
            b':' if self.peek(1) != Some(b'=') => {
                self.at += 1;
                Ok(TokenKind::Colon)
            }
            _ if is_identifier_start(byte) => Ok(self.word()),
            _ => {
                let rest = &self.text[self.at..];
                if let Some(operator) = MYSQL_OPERATORS
                    .iter()
                    .find(|operator| rest.starts_with(**operator))
                {
                    let operator = &self.text[self.at..self.at + operator.len()];
                    self.at += operator.len();
                    return Ok(TokenKind::Operator(operator));
                }
                let character = rest.chars().next().unwrap_or('?');
                Err(SqlError::syntax(
                    format!("syntax error at or near \"{character}\""),
                    self.at,
                ))
            }
        }
    }

    fn mysql_string(&mut self, quote: u8) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        self.at += 1;
        if let Some(length) = self.bytes[self.at..]
            .iter()
            .position(|&byte| byte == quote || byte == b'\\')
            && self.bytes[self.at + length] == quote
            && self.bytes.get(self.at + length + 1) != Some(&quote)
        {
            let value = &self.text[self.at..self.at + length];
            self.at += length + 1;
            return Ok(TokenKind::String(Cow::Borrowed(value)));
        }
        let mut value = String::new();
        loop {
            let Some(character) = self
                .text
                .get(self.at..)
                .and_then(|rest| rest.chars().next())
            else {
                return Err(unterminated(self.text, start, "quoted string"));
            };
            self.at += character.len_utf8();
            if character == char::from(quote) {
                if self.peek(0) == Some(quote) {
                    self.at += 1;
                    value.push(character);
                    continue;
                }
                return Ok(TokenKind::String(Cow::Owned(value)));
            }
            if character != '\\' {
                value.push(character);
                continue;
            }
            let Some(escaped) = self
                .text
                .get(self.at..)
                .and_then(|rest| rest.chars().next())
            else {
                return Err(unterminated(self.text, start, "quoted string"));
            };
            self.at += escaped.len_utf8();
            match escaped {
                '0' => value.push('\0'),
                'b' => value.push('\u{8}'),
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                'Z' => value.push('\u{1a}'),
                '%' | '_' => {
                    value.push('\\');
                    value.push(escaped);
                }
                other => value.push(other),
            }
        }
    }

    fn backtick_identifier(&mut self) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        self.at += 1;
        let mut name = String::new();
        loop {
            let Some(character) = self
                .text
                .get(self.at..)
                .and_then(|rest| rest.chars().next())
            else {
                return Err(unterminated(self.text, start, "quoted identifier"));
            };
            self.at += character.len_utf8();
            if character == '`' {
                if self.peek(0) == Some(b'`') {
                    self.at += 1;
                    name.push('`');
                } else {
                    break;
                }
            } else {
                name.push(character);
            }
        }
        if name.is_empty() {
            return Err(SqlError::syntax(
                "zero-length delimited identifier at or near \"``\"",
                start,
            ));
        }
        Ok(TokenKind::QuotedIdentifier(truncated_identifier(
            name.to_lowercase(),
        )))
    }

    fn variable(&mut self) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        self.at += 1;
        if self.peek(0) == Some(b'@') {
            self.at += 1;
        }
        if let Some(quote @ (b'`' | b'\'' | b'"')) = self.peek(0) {
            self.at += 1;
            loop {
                match self.peek(0) {
                    None => {
                        return Err(SqlError::syntax("unterminated quoted account name", start));
                    }
                    Some(found) if found == quote && self.peek(1) == Some(quote) => self.at += 2,
                    Some(found) if found == quote => {
                        self.at += 1;
                        break;
                    }
                    Some(_) => self.at += 1,
                }
            }
            return Ok(TokenKind::Variable(Cow::Owned(
                self.text[start..self.at].to_owned(),
            )));
        }
        let name_start = self.at;
        while self.peek(0).is_some_and(is_identifier_part) {
            self.at += 1;
        }
        if self.at == name_start {
            return Err(SqlError::syntax(
                format!("syntax error at or near \"{}\"", &self.text[start..self.at]),
                start,
            ));
        }
        Ok(TokenKind::Variable(Cow::Owned(
            self.text[start..self.at].to_ascii_lowercase(),
        )))
    }

    fn word(&mut self) -> TokenKind<'t> {
        let start = self.at;
        while self.peek(0).is_some_and(is_identifier_part) {
            self.at += 1;
        }
        let text = &self.text[start..self.at];
        if text.len() <= MAX_IDENTIFIER_BYTES && !text.bytes().any(|byte| byte.is_ascii_uppercase())
        {
            return TokenKind::Word(Cow::Borrowed(text));
        }
        if let Some(word) = common_word(text) {
            return TokenKind::Word(Cow::Borrowed(word));
        }
        TokenKind::Word(Cow::Owned(truncated_identifier(text.to_ascii_lowercase())))
    }

    fn number(&mut self) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        let mut decimal = false;
        self.digits();
        if self.peek(0) == Some(b'.') && self.peek(1) != Some(b'.') {
            decimal = true;
            self.at += 1;
            self.digits();
        }
        if matches!(self.peek(0), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.peek(1), Some(b'+' | b'-')));
            if self
                .peek(1 + sign)
                .is_some_and(|byte| byte.is_ascii_digit())
            {
                decimal = true;
                self.at += 1 + sign;
                self.digits();
            }
        }
        if self.peek(0).is_some_and(is_identifier_part) {
            while self.peek(0).is_some_and(is_identifier_part) {
                self.at += 1;
            }
            return Err(SqlError::syntax(
                format!(
                    "trailing junk after numeric literal at or near \"{}\"",
                    &self.text[start..self.at]
                ),
                start,
            ));
        }
        let text = &self.text[start..self.at];
        Ok(if decimal {
            TokenKind::Decimal(text)
        } else {
            TokenKind::Integer(text)
        })
    }

    fn digits(&mut self) {
        while self.peek(0).is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
    }

    fn string(&mut self, escapes: bool) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        self.at += 1;
        if let Some(length) = self.bytes[self.at..]
            .iter()
            .position(|&byte| byte == b'\'' || escapes && byte == b'\\')
            && self.bytes[self.at + length] == b'\''
            && self.bytes.get(self.at + length + 1) != Some(&b'\'')
        {
            let value = &self.text[self.at..self.at + length];
            self.at += length + 1;
            if self.continues_string() {
                return self.string_from(value.as_bytes().to_vec(), start, escapes);
            }
            return Ok(TokenKind::String(Cow::Borrowed(value)));
        }
        self.string_from(Vec::new(), start, escapes)
    }

    /// Reads a string to its end after the opening quote, `value` being what came before.
    fn string_from(&mut self, mut value: Vec<u8>, start: usize, escapes: bool) -> SqlResult<TokenKind<'t>> {
        loop {
            let Some(byte) = self.peek(0) else {
                return Err(unterminated(self.text, start, "quoted string"));
            };
            self.at += 1;
            match byte {
                b'\'' if self.peek(0) == Some(b'\'') => {
                    self.at += 1;
                    value.push(b'\'');
                }
                b'\'' => {
                    if !self.continues_string() {
                        return Ok(TokenKind::String(Cow::Owned(utf8_text(value, start)?)));
                    }
                }
                b'\\' if escapes => self.escape(&mut value, start)?,
                _ => value.push(byte),
            }
        }
    }

    /// Moves into the next part of the same string: PostgreSQL joins constants when only white
    /// space with a line break stands between them.
    fn continues_string(&mut self) -> bool {
        if self.dialect != Dialect::PostgreSql {
            return false;
        }
        let end = self.at;
        let mut breaks_line = false;
        loop {
            match self.peek(0) {
                Some(b'\n' | b'\r') => {
                    breaks_line = true;
                    self.at += 1;
                }
                Some(byte) if byte.is_ascii_whitespace() => self.at += 1,
                Some(b'-') if self.peek(1) == Some(b'-') => self.skip_line(),
                Some(b'\'') if breaks_line => {
                    self.at += 1;
                    return true;
                }
                _ => {
                    self.at = end;
                    return false;
                }
            }
        }
    }

    /// Reads up to `most` digits of `radix`, and gives their value and how many there were.
    fn escape_digits(&mut self, radix: u32, most: usize) -> (u32, usize) {
        let mut code = 0u32;
        let mut count = 0;
        while count < most
            && let Some(digit) = self.peek(0).and_then(|byte| char::from(byte).to_digit(radix))
        {
            code = code * radix + digit;
            count += 1;
            self.at += 1;
        }
        (code, count)
    }

    fn unicode_escape(&mut self, letter: u8, start: usize) -> SqlResult<u32> {
        let length = if letter == b'u' { 4 } else { 8 };
        let (code, count) = self.escape_digits(16, length);
        if count < length {
            return Err(SqlError::new(SqlState::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape")
                .with_hint("Unicode escapes must be \\uXXXX or \\UXXXXXXXX.")
                .at(start));
        }
        Ok(code)
    }

    fn escape(&mut self, value: &mut Vec<u8>, start: usize) -> SqlResult<()> {
        let Some(byte) = self.peek(0) else {
            return Err(unterminated(self.text, start, "quoted string"));
        };
        self.at += 1;
        match byte {
            b'b' => value.push(0x08),
            b'f' => value.push(0x0C),
            b'n' => value.push(b'\n'),
            b'r' => value.push(b'\r'),
            b't' => value.push(b'\t'),
            b'x' => match self.escape_digits(16, 2) {
                (_, 0) => value.push(b'x'),
                (code, _) => value.push(escaped_byte(code, start)?),
            },
            b'0'..=b'7' => {
                self.at -= 1;
                let (code, _) = self.escape_digits(8, 3);
                value.push(escaped_byte(code, start)?);
            }
            b'u' | b'U' => {
                let mut code = self.unicode_escape(byte, start)?;
                if is_high_surrogate(code) {
                    let next = self.peek(1).filter(|_| self.peek(0) == Some(b'\\'));
                    let Some(letter @ (b'u' | b'U')) = next else {
                        return Err(broken_surrogate_pair(start));
                    };
                    self.at += 2;
                    let low = self.unicode_escape(letter, start)?;
                    code = joined_surrogates(code, low).ok_or_else(|| broken_surrogate_pair(start))?;
                }
                push_character(value, escaped_character(code, start)?);
            }
            _ => value.push(byte),
        }
        Ok(())
    }

    /// `U&'...'` or `U&"..."`, with the `UESCAPE` that may follow.
    fn unicode_constant(&mut self) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        self.at += 2;
        let quoted_name = self.peek(0) == Some(b'"');
        let written = if quoted_name {
            self.delimited_name()?
        } else {
            match self.string(false)? {
                TokenKind::String(text) => text.into_owned(),
                _ => return Err(SqlError::syntax("syntax error in a Unicode string", start)),
            }
        };
        let escape = self.unicode_escape_character()?;
        let text = without_unicode_escapes(&written, escape, start)?;
        Ok(if quoted_name {
            TokenKind::QuotedIdentifier(truncated_identifier(text))
        } else {
            TokenKind::String(Cow::Owned(text))
        })
    }

    fn unicode_escape_character(&mut self) -> SqlResult<char> {
        const CLAUSE: &str = "uescape";
        let end = self.at;
        self.skip_space_and_comments()?;
        let written = self.text.get(self.at..self.at + CLAUSE.len());
        let named = written.is_some_and(|word| word.eq_ignore_ascii_case(CLAUSE))
            && !self.peek(CLAUSE.len()).is_some_and(is_identifier_part);
        if !named {
            self.at = end;
            return Ok('\\');
        }
        self.at += CLAUSE.len();
        self.skip_space_and_comments()?;
        let start = self.at;
        if self.peek(0) != Some(b'\'') {
            return Err(SqlError::syntax("UESCAPE must be followed by a simple string literal", start));
        }
        let TokenKind::String(text) = self.string(false)? else {
            return Err(SqlError::syntax("UESCAPE must be followed by a simple string literal", start));
        };
        let mut characters = text.chars();
        match (characters.next(), characters.next()) {
            (Some(escape), None)
                if !escape.is_ascii_hexdigit()
                    && !escape.is_ascii_whitespace()
                    && !matches!(escape, '+' | '\'' | '"') =>
            {
                Ok(escape)
            }
            _ => Err(SqlError::syntax("invalid Unicode escape character", start)),
        }
    }

    fn quoted_identifier(&mut self) -> SqlResult<TokenKind<'t>> {
        Ok(TokenKind::QuotedIdentifier(truncated_identifier(self.delimited_name()?)))
    }

    fn delimited_name(&mut self) -> SqlResult<String> {
        let start = self.at;
        self.at += 1;
        let mut name = String::new();
        loop {
            let Some(character) = self
                .text
                .get(self.at..)
                .and_then(|rest| rest.chars().next())
            else {
                return Err(unterminated(self.text, start, "quoted identifier"));
            };
            self.at += character.len_utf8();
            if character == '"' {
                if self.peek(0) == Some(b'"') {
                    self.at += 1;
                    name.push('"');
                } else {
                    break;
                }
            } else {
                name.push(character);
            }
        }
        if name.is_empty() {
            return Err(SqlError::syntax(
                "zero-length delimited identifier at or near \"\"\"\"",
                start,
            ));
        }
        Ok(name)
    }

    fn dollar(&mut self) -> SqlResult<TokenKind<'t>> {
        let start = self.at;
        if self.peek(1).is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
            let digits_start = self.at;
            self.digits();
            return Ok(TokenKind::Parameter(&self.text[digits_start..self.at]));
        }
        let mut end_of_tag = self.at + 1;
        while self
            .bytes
            .get(end_of_tag)
            .is_some_and(|&byte| is_identifier_part(byte) && byte != b'$')
        {
            end_of_tag += 1;
        }
        if self.bytes.get(end_of_tag) != Some(&b'$') {
            return Err(SqlError::syntax("syntax error at or near \"$\"", start));
        }
        let tag = &self.text[start..=end_of_tag];
        let body_start = end_of_tag + 1;
        let Some(length) = self.text[body_start..].find(tag) else {
            return Err(unterminated(self.text, start, "dollar-quoted string"));
        };
        let value = &self.text[body_start..body_start + length];
        self.at = body_start + length + tag.len();
        Ok(TokenKind::String(Cow::Borrowed(value)))
    }

    fn operator(&mut self) -> TokenKind<'t> {
        let start = self.at;
        let mut end = start;
        while let Some(&byte) = self.bytes.get(end) {
            if !is_operator_char(byte) {
                break;
            }
            let next = self.bytes.get(end + 1).copied();
            if end > start
                && (byte == b'-' && next == Some(b'-') || byte == b'/' && next == Some(b'*'))
            {
                break;
            }
            end += 1;
        }
        let mut text = &self.text[start..end];
        let special = text.bytes().any(|byte| b"~!@#%^&|`?".contains(&byte));
        while text.len() > 1 && !special && (text.ends_with('+') || text.ends_with('-')) {
            text = &text[..text.len() - 1];
        }
        self.at = start + text.len();
        TokenKind::Operator(text)
    }
}

fn escaped_byte(code: u32, start: usize) -> SqlResult<u8> {
    let byte = (code & 0xFF) as u8;
    if byte == 0 {
        return Err(invalid_utf8(&[0]).at(start));
    }
    Ok(byte)
}

fn invalid_utf8(bytes: &[u8]) -> SqlError {
    let shown: Vec<String> = bytes.iter().map(|byte| format!("0x{byte:02x}")).collect();
    SqlError::new(
        SqlState::CHARACTER_NOT_IN_REPERTOIRE,
        format!("invalid byte sequence for encoding \"UTF8\": {}", shown.join(" ")),
    )
}

fn utf8_text(bytes: Vec<u8>, start: usize) -> SqlResult<String> {
    String::from_utf8(bytes).map_err(|error| {
        let rest = error.as_bytes().get(error.utf8_error().valid_up_to()..).unwrap_or_default();
        let length = match rest.first() {
            Some(0xC0..=0xDF) => 2,
            Some(0xE0..=0xEF) => 3,
            Some(0xF0..=0xF7) => 4,
            _ => 1,
        };
        invalid_utf8(&rest[..length.min(rest.len())]).at(start)
    })
}

fn push_character(value: &mut Vec<u8>, character: char) {
    value.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
}

fn is_high_surrogate(code: u32) -> bool {
    (0xD800..0xDC00).contains(&code)
}

fn joined_surrogates(high: u32, low: u32) -> Option<u32> {
    (0xDC00..0xE000)
        .contains(&low)
        .then(|| 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00))
}

fn broken_surrogate_pair(start: usize) -> SqlError {
    SqlError::syntax("invalid Unicode surrogate pair", start)
}

fn escaped_character(code: u32, start: usize) -> SqlResult<char> {
    if (0xD800..0xE000).contains(&code) {
        return Err(broken_surrogate_pair(start));
    }
    char::from_u32(code)
        .filter(|&character| character != '\0')
        .ok_or_else(|| SqlError::syntax("invalid Unicode escape value", start))
}

/// `text` of a `U&` constant with `\XXXX` and `\+XXXXXX`, written with `escape`, replaced by the
/// characters they name.
fn without_unicode_escapes(text: &str, escape: char, start: usize) -> SqlResult<String> {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    let mut high = None;
    while let Some(character) = characters.next() {
        let escaped = character == escape && characters.next_if_eq(&escape).is_none();
        if !escaped {
            if high.is_some() {
                return Err(broken_surrogate_pair(start));
            }
            out.push(character);
            continue;
        }
        let length = if characters.next_if_eq(&'+').is_some() { 6 } else { 4 };
        let mut code = 0;
        for _ in 0..length {
            let digit = characters.next().and_then(|digit| digit.to_digit(16)).ok_or_else(|| {
                SqlError::syntax("invalid Unicode escape", start)
                    .with_hint("Unicode escapes must be \\XXXX or \\+XXXXXX.")
            })?;
            code = code * 16 + digit;
        }
        match high.take() {
            Some(first) => {
                let joined = joined_surrogates(first, code).ok_or_else(|| broken_surrogate_pair(start))?;
                out.push(escaped_character(joined, start)?);
            }
            None if is_high_surrogate(code) => high = Some(code),
            None => out.push(escaped_character(code, start)?),
        }
    }
    if high.is_some() {
        return Err(broken_surrogate_pair(start));
    }
    Ok(out)
}

fn unterminated(text: &str, start: usize, what: &str) -> SqlError {
    let rest: String = text[start..].chars().take(40).collect();
    SqlError::syntax(format!("unterminated {what} at or near \"{rest}\""), start)
}

#[cfg(test)]
mod tests {
    use super::{TokenKind, tokenize};

    fn kinds(text: &str) -> Vec<TokenKind<'_>> {
        tokenize(text)
            .expect("tokenizes")
            .into_iter()
            .map(|token| token.kind)
            .collect()
    }

    #[test]
    fn words_fold_to_lower_case_and_quoted_identifiers_keep_their_case() {
        assert_eq!(
            kinds("SELECT \"MiXed\"\"Q\" FROM Users"),
            vec![
                TokenKind::Word("select".into()),
                TokenKind::QuotedIdentifier("MiXed\"Q".into()),
                TokenKind::Word("from".into()),
                TokenKind::Word("users".into()),
                TokenKind::End,
            ]
        );
    }

    #[test]
    fn upper_and_mixed_case_common_key_words_fold_to_borrowed_lower_case_words() {
        for dialect in [
            crate::dialect::Dialect::PostgreSql,
            crate::dialect::Dialect::MySql,
        ] {
            let tokens =
                super::tokenize_in("SELECT Name FROM People wHeRe", dialect).expect("tokens");
            let words: Vec<(&str, bool)> = tokens
                .iter()
                .filter_map(|token| match &token.kind {
                    TokenKind::Word(word) => {
                        Some((word.as_ref(), matches!(word, std::borrow::Cow::Borrowed(_))))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                words,
                [
                    ("select", true),
                    ("name", false),
                    ("from", true),
                    ("people", false),
                    ("where", true)
                ]
            );
        }
    }

    #[test]
    fn common_words_are_lower_case_key_words() {
        assert!(super::COMMON_WORDS.iter().all(|word| {
            crate::pg_keywords::category(word).is_some()
                && !word.bytes().any(|byte| byte.is_ascii_uppercase())
        }));
    }

    #[test]
    fn a_long_mixed_case_word_is_still_cut_to_the_identifier_limit() {
        let long = format!("Select{}", "x".repeat(super::MAX_IDENTIFIER_BYTES));
        match kinds(&long).as_slice() {
            [TokenKind::Word(word), TokenKind::End] => {
                assert_eq!(word.len(), super::MAX_IDENTIFIER_BYTES);
                assert!(word.starts_with("selectx"));
            }
            other => panic!("not one word: {other:?}"),
        }
    }

    #[test]
    fn numbers_split_into_integers_and_decimals() {
        assert_eq!(
            kinds("1 1.5 .5 2e3 7."),
            vec![
                TokenKind::Integer("1"),
                TokenKind::Decimal("1.5"),
                TokenKind::Decimal(".5"),
                TokenKind::Decimal("2e3"),
                TokenKind::Decimal("7."),
                TokenKind::End,
            ]
        );
    }

    #[test]
    fn strings_double_their_quotes_and_e_strings_take_escapes() {
        assert_eq!(
            kinds("'it''s' E'a\\nb\\x41' $$x'y$$ $t$q$t$"),
            vec![
                TokenKind::String("it's".into()),
                TokenKind::String("a\nbA".into()),
                TokenKind::String("x'y".into()),
                TokenKind::String("q".into()),
                TokenKind::End,
            ]
        );
    }

    #[test]
    fn escapes_name_bytes_and_characters() {
        assert_eq!(
            kinds(
                "E'\\303\\251\\xC3\\xA9\\u00e9\\U0001F95A\\uD83E\\uDD5A\\q' U&'d\\0061t\\+000061\\\\' \
                 U&'d!0061t!!' UESCAPE '!' U&\"\\0431b\" u & 1"
            ),
            vec![
                TokenKind::String("ééé🥚🥚q".into()),
                TokenKind::String("data\\".into()),
                TokenKind::String("dat!".into()),
                TokenKind::QuotedIdentifier("бb".into()),
                TokenKind::Word("u".into()),
                TokenKind::Operator("&"),
                TokenKind::Integer("1"),
                TokenKind::End,
            ]
        );
        for (text, state) in [
            ("E'\\xC3'", "22021"),
            ("E'\\0'", "22021"),
            ("E'\\u12'", "22025"),
            ("E'\\uD83Ex'", "42601"),
            ("E'\\uDD5A'", "42601"),
            ("U&'\\00'", "42601"),
            ("U&'\\D83E'", "42601"),
            ("U&'a' UESCAPE '+'", "42601"),
            ("U&'a' UESCAPE b", "42601"),
        ] {
            assert_eq!(tokenize(text).expect_err(text).state().code(), state, "{text}");
        }
    }

    #[test]
    fn a_string_goes_on_after_a_line_break() {
        assert_eq!(
            kinds("'one'  -- note\n  ' two' E'\\n'\n'\\t' 'a' 'b'"),
            vec![
                TokenKind::String("one two".into()),
                TokenKind::String("\n\t".into()),
                TokenKind::String("a".into()),
                TokenKind::String("b".into()),
                TokenKind::End,
            ]
        );
    }

    #[test]
    fn comments_nest_and_operators_stop_before_a_trailing_minus() {
        assert_eq!(
            kinds("a /* x /* y */ z */ <>-- note\n=-1 ::"),
            vec![
                TokenKind::Word("a".into()),
                TokenKind::Operator("<>"),
                TokenKind::Operator("="),
                TokenKind::Operator("-"),
                TokenKind::Integer("1"),
                TokenKind::DoubleColon,
                TokenKind::End,
            ]
        );
    }

    #[test]
    fn unterminated_inputs_are_syntax_errors_at_their_start() {
        for (text, position) in [("x 'abc", 2), ("\"abc", 0), ("/* x", 0), ("$a$ b", 0)] {
            let error = tokenize(text).expect_err(text);
            assert_eq!(error.state().code(), "42601", "{text}");
            assert_eq!(error.position(), Some(position), "{text}");
        }
        assert_eq!(
            tokenize("12abc").expect_err("junk").message(),
            "trailing junk after numeric literal at or near \"12abc\""
        );
    }
}
