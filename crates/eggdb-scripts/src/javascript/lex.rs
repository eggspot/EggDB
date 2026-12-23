//! Splits JavaScript into tokens.

use crate::ScriptError;
use std::rc::Rc;

type Result<T> = std::result::Result<T, ScriptError>;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Token {
    Name(Rc<str>),
    Number(f64),
    BigInt(i128),
    Text(Rc<str>),
    /// The texts of a template, each cooked and raw, and the source between them with its line.
    Template(Vec<(Rc<str>, Rc<str>)>, Vec<(String, u32)>),
    Pattern(Rc<str>, Rc<str>),
    Mark(&'static str),
    End,
}

#[derive(Debug, Clone)]
pub(super) struct Lexed {
    pub(super) token: Token,
    pub(super) line: u32,
    pub(super) follows_newline: bool,
}

const MARKS: [&str; 56] = [
    ">>>=", "...", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=", "=>", "==", "!=", "<=", ">=", "&&", "||", "??", "?.",
    "++", "--", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<", ">>", "**", "{", "}", "(", ")", "[", "]", ";", ",", "<", ">", "+",
    "-", "*", "/", "%", "&", "|", "^", "!", "~", "?", ":", "=",
];

const BEFORE_A_PATTERN: [&str; 14] =
    ["return", "typeof", "case", "in", "of", "delete", "void", "throw", "new", "instanceof", "else", "do", "yield", "await"];

struct Reader<'s> {
    source: &'s str,
    at: usize,
    line: u32,
}

pub(super) fn is_name_start(letter: char) -> bool {
    letter.is_alphabetic() || matches!(letter, '_' | '$' | '#')
}

fn is_name_part(letter: char) -> bool {
    letter.is_alphanumeric() || matches!(letter, '_' | '$' | '\u{200c}' | '\u{200d}')
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        self.source.get(self.at..).unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let letter = self.peek()?;
        self.at += letter.len_utf8();
        if letter == '\n' {
            self.line += 1;
        }
        Some(letter)
    }

    fn take_while(&mut self, keeps: impl Fn(char) -> bool) -> String {
        let mut taken = String::new();
        while let Some(letter) = self.peek().filter(|letter| keeps(*letter)) {
            taken.push(letter);
            self.next();
        }
        taken
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T> {
        Err(ScriptError::syntax(self.line, message))
    }

    /// Skips blanks and comments; answers whether a line ended.
    fn skip_blank(&mut self) -> Result<bool> {
        let before = self.line;
        loop {
            if self.peek().is_some_and(|letter| letter.is_whitespace() || letter == '\u{feff}') {
                self.next();
            } else if self.rest().starts_with("//") {
                self.take_while(|letter| letter != '\n');
            } else if self.rest().starts_with("/*") {
                let Some(length) = self.rest().find("*/") else {
                    return self.error("Unterminated comment");
                };
                let end = self.at + length + 2;
                while self.at < end {
                    self.next();
                }
            } else {
                return Ok(self.line != before);
            }
        }
    }

    fn code_unit(&mut self, digits: usize) -> Result<u32> {
        let mut unit = 0;
        for _ in 0..digits {
            match self.next().and_then(|letter| letter.to_digit(16)) {
                Some(digit) => unit = unit * 16 + digit,
                None => return self.error("Invalid Unicode escape sequence"),
            }
        }
        Ok(unit)
    }

    /// The letter an escape stands for, after its backslash.
    fn escape(&mut self) -> Result<Option<char>> {
        let Some(letter) = self.next() else {
            return self.error("Invalid or unexpected token");
        };
        Ok(Some(match letter {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'v' => '\u{b}',
            '0' if !self.peek().is_some_and(|next| next.is_ascii_digit()) => '\0',
            'x' => char::from_u32(self.code_unit(2)?).unwrap_or_default(),
            'u' if self.peek() == Some('{') => {
                self.next();
                let digits = self.take_while(|letter| letter != '}');
                self.next();
                match u32::from_str_radix(&digits, 16).ok().filter(|code| *code <= 0x10_ffff) {
                    Some(code) => char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER),
                    None => return self.error("Undefined Unicode code-point"),
                }
            }
            'u' => {
                let first = self.code_unit(4)?;
                if (0xd800..0xdc00).contains(&first) && self.rest().starts_with("\\u") {
                    let before = self.at;
                    self.at += 2;
                    let second = self.code_unit(4)?;
                    if (0xdc00..0xe000).contains(&second) {
                        return Ok(char::from_u32(0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)));
                    }
                    self.at = before;
                }
                char::from_u32(first).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            '\r' => {
                if self.peek() == Some('\n') {
                    self.next();
                }
                return Ok(None);
            }
            '\n' | '\u{2028}' | '\u{2029}' => return Ok(None),
            other => other,
        }))
    }

    fn text(&mut self, quote: char) -> Result<Token> {
        let mut text = String::new();
        loop {
            match self.next() {
                Some(letter) if letter == quote => return Ok(Token::Text(Rc::from(text))),
                Some('\\') => text.extend(self.escape()?),
                None | Some('\n') => return self.error("Invalid or unexpected token"),
                Some(letter) => text.push(letter),
            }
        }
    }

    /// Skips the source of one `${…}`, whose opening was read.
    fn skip_embedded(&mut self) -> Result<()> {
        let mut open = vec!['}'];
        while let Some(wanted) = open.last().copied() {
            let Some(letter) = self.next() else {
                return self.error("Unterminated template literal");
            };
            match (wanted, letter) {
                ('`' | '\'' | '"', '\\') => drop(self.next()),
                (_, letter) if letter == wanted => drop(open.pop()),
                ('`', '$') if self.peek() == Some('{') => {
                    self.next();
                    open.push('}');
                }
                ('`' | '\'' | '"', _) => {}
                (_, '{') => open.push('}'),
                (_, '\'' | '"' | '`') => open.push(letter),
                _ => {}
            }
        }
        Ok(())
    }

    fn template(&mut self) -> Result<Token> {
        let (mut texts, mut sources) = (Vec::new(), Vec::new());
        let (mut cooked, mut from) = (String::new(), self.at);
        loop {
            let at = self.at;
            let raw = |reader: &Self| Rc::from(reader.source.get(from..at).unwrap_or_default());
            match self.next() {
                Some('`') => {
                    texts.push((Rc::from(cooked), raw(self)));
                    return Ok(Token::Template(texts, sources));
                }
                Some('$') if self.peek() == Some('{') => {
                    texts.push((Rc::from(std::mem::take(&mut cooked)), raw(self)));
                    self.next();
                    let (start, line) = (self.at, self.line);
                    self.skip_embedded()?;
                    sources.push((self.source.get(start..self.at - 1).unwrap_or_default().to_owned(), line));
                    from = self.at;
                }
                Some('\\') => cooked.extend(self.escape()?),
                Some('\r') if self.peek() == Some('\n') => {}
                Some(letter) => cooked.push(letter),
                None => return self.error("Unterminated template literal"),
            }
        }
    }

    fn pattern(&mut self) -> Result<Token> {
        let mut source = String::new();
        let mut is_class = false;
        loop {
            match self.next() {
                None | Some('\n') => return self.error("Invalid regular expression: missing /"),
                Some('/') if !is_class => break,
                Some('\\') => {
                    source.push('\\');
                    source.extend(self.next());
                    continue;
                }
                Some(letter) => {
                    is_class = if letter == '[' { true } else { is_class && letter != ']' };
                    source.push(letter);
                }
            }
        }
        let flags = self.take_while(is_name_part);
        Ok(Token::Pattern(Rc::from(source), Rc::from(flags)))
    }

    fn number(&mut self) -> Result<Token> {
        let radix = match self.rest().get(..2) {
            Some("0x" | "0X") => 16,
            Some("0o" | "0O") => 8,
            Some("0b" | "0B") => 2,
            _ => 10,
        };
        let is_digit = |letter: char| letter.is_digit(radix) || letter == '_';
        let digits = if radix == 10 {
            let mut digits = self.take_while(is_digit);
            if self.peek() == Some('.') {
                self.next();
                digits.push('.');
                digits.push_str(&self.take_while(is_digit));
            }
            let exponent = self.rest().strip_prefix(['e', 'E']).map(|rest| rest.strip_prefix(['+', '-']).unwrap_or(rest));
            if exponent.is_some_and(|rest| rest.starts_with(|digit: char| digit.is_ascii_digit())) {
                digits.push('e');
                self.next();
                digits.push_str(&self.take_while(|letter| matches!(letter, '+' | '-')));
                digits.push_str(&self.take_while(is_digit));
            }
            digits
        } else {
            self.at += 2;
            self.take_while(is_digit)
        };
        let digits = digits.replace('_', "");
        let is_big = self.peek() == Some('n');
        if is_big {
            self.next();
        }
        if self.peek().is_some_and(is_name_part) {
            return self.error("Invalid or unexpected token");
        }
        if is_big {
            return match i128::from_str_radix(&digits, radix) {
                Ok(number) => Ok(Token::BigInt(number)),
                Err(_) => self.error("a BigInt has more digits than EggDB's JavaScript keeps (38)"),
            };
        }
        let number = if radix == 10 {
            digits.parse().ok()
        } else {
            (!digits.is_empty()).then(|| digits.chars().filter_map(|digit| digit.to_digit(radix)).fold(0.0, |number, digit| number * f64::from(radix) + f64::from(digit)))
        };
        match number {
            Some(number) => Ok(Token::Number(number)),
            None => self.error("Invalid or unexpected token"),
        }
    }
}

/// The tokens of `source`, whose first line is `line`.
pub(super) fn tokens(source: &str, line: u32) -> Result<Vec<Lexed>> {
    let mut reader = Reader { source, at: 0, line };
    let mut tokens: Vec<Lexed> = Vec::new();
    loop {
        let follows_newline = reader.skip_blank()?;
        let line = reader.line;
        let takes_pattern = match tokens.last().map(|last| &last.token) {
            None => true,
            Some(Token::Mark(mark)) => !matches!(*mark, ")" | "]" | "}" | "++" | "--"),
            Some(Token::Name(name)) => BEFORE_A_PATTERN.contains(&&**name),
            Some(_) => false,
        };
        let token = match reader.peek() {
            None => Token::End,
            Some(quote @ ('"' | '\'')) => {
                reader.next();
                reader.text(quote)?
            }
            Some('`') => {
                reader.next();
                reader.template()?
            }
            Some('/') if takes_pattern => {
                reader.next();
                reader.pattern()?
            }
            Some(digit) if digit.is_ascii_digit() => reader.number()?,
            Some('.') if !reader.rest().starts_with("...") => {
                if reader.rest().get(1..2).is_some_and(|next| next.starts_with(|digit: char| digit.is_ascii_digit())) {
                    reader.number()?
                } else {
                    reader.next();
                    Token::Mark(".")
                }
            }
            Some(letter) if is_name_start(letter) => {
                reader.next();
                let mut name = String::from(letter);
                name.push_str(&reader.take_while(is_name_part));
                Token::Name(Rc::from(name))
            }
            Some(letter) => {
                let rest = reader.rest();
                let is_choice = rest.starts_with("?.") && rest[2..].starts_with(|digit: char| digit.is_ascii_digit());
                match MARKS.iter().find(|mark| rest.starts_with(**mark) && !(is_choice && **mark == "?.")) {
                    Some(mark) => {
                        reader.at += mark.len();
                        Token::Mark(mark)
                    }
                    None => return reader.error(format!("Invalid or unexpected token {letter}")),
                }
            }
        };
        let is_end = token == Token::End;
        tokens.push(Lexed { token, line, follows_newline });
        if is_end {
            return Ok(tokens);
        }
    }
}
