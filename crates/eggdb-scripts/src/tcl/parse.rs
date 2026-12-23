//! Reads Tcl's scripts and expressions.

use super::value::{Value, number_of};
use crate::counted::Text;
use std::rc::Rc;

const MOST_NESTING: usize = 100;
const MOST_CHAIN: usize = 500;

#[derive(Debug)]
pub(super) struct Script {
    pub(super) commands: Vec<Command>,
}

#[derive(Debug)]
pub(super) struct Command {
    pub(super) words: Vec<Word>,
    pub(super) line: u32,
}

#[derive(Debug)]
pub(super) enum Word {
    /// A word that is the same each time.
    Fixed(Value),
    Parts(Vec<Part>),
    /// `{*}…`: each element is a word.
    Spread(Box<Word>),
}

#[derive(Debug)]
pub(super) enum Part {
    Text(Text),
    /// `$name`, or `$name(index)`.
    Variable(Text, Option<Vec<Part>>),
    Command(Rc<Script>),
}

/// Which substitutions a text gets.
#[derive(Debug, Clone, Copy)]
pub(super) struct Substitutes {
    pub(super) escapes: bool,
    pub(super) variables: bool,
    pub(super) commands: bool,
}

const ALL: Substitutes = Substitutes { escapes: true, variables: true, commands: true };

struct Reader<'s> {
    text: &'s str,
    at: usize,
    depth: usize,
}

/// What went wrong and the line it is on.
pub(super) type Read<T> = Result<T, (String, u32)>;

pub(super) fn script(text: &str) -> Read<Script> {
    let mut reader = Reader { text, at: 0, depth: 0 };
    reader.script(false)
}

/// Reads a text for `subst`.
pub(super) fn substituted(text: &str, with: Substitutes) -> Read<Vec<Part>> {
    let mut reader = Reader { text, at: 0, depth: 0 };
    reader.parts(with, |_| false)
}

pub(super) fn expression(text: &str) -> Read<Node> {
    let mut reader = Reader { text, at: 0, depth: 0 };
    let node = reader.choice()?;
    reader.space();
    if reader.peek().is_some() {
        return reader.bad_expression();
    }
    Ok(node)
}

/// Whether every brace, bracket and quote of `text` is closed, for `info complete`.
pub(super) fn is_complete(text: &str) -> bool {
    match script(text) {
        Ok(_) => true,
        Err((message, _)) => !message.starts_with("missing"),
    }
}

/// Reads the escape after a backslash into `out`; answers the rest.
pub(super) fn escape<'t>(rest: &'t str, out: &mut String) -> &'t str {
    let Some(letter) = rest.chars().next() else {
        out.push('\\');
        return rest;
    };
    let after = rest.get(letter.len_utf8()..).unwrap_or_default();
    let mut code = |text: &'t str, radix: u32, most: usize, otherwise: char| {
        let length = text.chars().take(most).take_while(|digit| digit.is_digit(radix)).count();
        let digits = text.get(..length).unwrap_or_default();
        out.push(u32::from_str_radix(digits, radix).ok().and_then(char::from_u32).unwrap_or(otherwise));
        text.get(length..).unwrap_or_default()
    };
    match letter {
        'x' => return code(after, 16, 2, 'x'),
        'u' => return code(after, 16, 4, 'u'),
        'U' => return code(after, 16, 8, 'U'),
        '0'..='7' => return code(rest, 8, 3, letter),
        '\n' => {
            out.push(' ');
            return after.trim_start_matches([' ', '\t']);
        }
        _ => {}
    }
    out.push(match letter {
        'a' => '\u{7}',
        'b' => '\u{8}',
        'f' => '\u{c}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\u{b}',
        other => other,
    });
    after
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        self.text.get(self.at..).unwrap_or_default()
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn take(&mut self) -> Option<char> {
        let letter = self.peek()?;
        self.at += letter.len_utf8();
        Some(letter)
    }

    fn fail<T>(&self, message: impl Into<String>) -> Read<T> {
        let line = self.text.get(..self.at).unwrap_or_default().bytes().filter(|byte| *byte == b'\n').count() as u32 + 1;
        Err((message.into(), line))
    }

    fn enter(&mut self) -> Read<()> {
        self.depth += 1;
        if self.depth > MOST_NESTING { self.fail("the code is nested too deeply") } else { Ok(()) }
    }

    /// Skips spaces and continued lines inside a command.
    fn blanks(&mut self) {
        loop {
            match self.peek() {
                Some('\\') if self.rest().starts_with("\\\n") => self.at += 2,
                Some(space) if space.is_whitespace() && space != '\n' => self.at += space.len_utf8(),
                _ => return,
            }
        }
    }

    fn script(&mut self, is_inside: bool) -> Read<Script> {
        self.enter()?;
        let mut commands = Vec::new();
        let (mut line, mut counted_to) = (1, 0);
        loop {
            while self.peek().is_some_and(|letter| letter.is_whitespace() || letter == ';') || self.rest().starts_with("\\\n") {
                self.at += if self.rest().starts_with("\\\n") { 2 } else { self.peek().map_or(1, char::len_utf8) };
            }
            match self.peek() {
                None if is_inside => return self.fail("missing close-bracket"),
                None => break,
                Some(']') if is_inside => {
                    self.at += 1;
                    break;
                }
                Some('#') => {
                    while let Some(letter) = self.take() {
                        if letter == '\\' {
                            self.take();
                        } else if letter == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                _ => {}
            }
            line += self.text.get(counted_to..self.at).unwrap_or_default().bytes().filter(|byte| *byte == b'\n').count() as u32;
            counted_to = self.at;
            let words = self.words(is_inside)?;
            commands.push(Command { words, line });
        }
        self.depth -= 1;
        Ok(Script { commands })
    }

    fn ends_command(&self, is_inside: bool) -> bool {
        match self.peek() {
            None | Some('\n' | ';') => true,
            Some(']') => is_inside,
            _ => false,
        }
    }

    fn words(&mut self, is_inside: bool) -> Read<Vec<Word>> {
        let mut words = Vec::new();
        loop {
            self.blanks();
            if self.ends_command(is_inside) {
                return Ok(words);
            }
            let after_mark = self.rest().strip_prefix("{*}").and_then(|rest| rest.chars().next());
            if after_mark.is_some_and(|next| !next.is_whitespace() && next != ';') {
                self.at += 3;
                words.push(Word::Spread(Box::new(self.word(is_inside)?)));
            } else {
                words.push(self.word(is_inside)?);
            }
        }
    }

    fn word(&mut self, is_inside: bool) -> Read<Word> {
        match self.peek() {
            Some('{') => {
                let text = self.braced()?;
                if !(self.peek().is_none_or(char::is_whitespace) || self.ends_command(is_inside) || self.rest().starts_with("\\\n")) {
                    return self.fail("extra characters after close-brace");
                }
                Ok(Word::Fixed(Value::text(text)))
            }
            Some('"') => {
                self.at += 1;
                let parts = self.parts(ALL, |reader| reader.peek() == Some('"'))?;
                if self.take() != Some('"') {
                    return self.fail("missing \"");
                }
                if !(self.peek().is_none_or(char::is_whitespace) || self.ends_command(is_inside) || self.rest().starts_with("\\\n")) {
                    return self.fail("extra characters after close-quote");
                }
                Ok(word_of(parts))
            }
            _ => {
                let parts = self.parts(ALL, |reader| {
                    reader.peek().is_none_or(char::is_whitespace) || reader.ends_command(is_inside) || reader.rest().starts_with("\\\n")
                })?;
                Ok(word_of(parts))
            }
        }
    }

    /// `{…}`, as it is written but for continued lines.
    fn braced(&mut self) -> Read<String> {
        let start = self.at;
        let mut depth = 0usize;
        let mut text = String::new();
        while let Some(letter) = self.take() {
            match letter {
                '\\' => {
                    if self.rest().starts_with('\n') {
                        self.at += 1;
                        let blanks = self.rest().len() - self.rest().trim_start_matches([' ', '\t']).len();
                        self.at += blanks;
                        text.push(' ');
                        continue;
                    }
                    text.push(letter);
                    text.extend(self.take());
                    continue;
                }
                '{' => {
                    depth += 1;
                    if depth == 1 {
                        continue;
                    }
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(text);
                    }
                }
                _ => {}
            }
            text.push(letter);
        }
        self.at = start;
        self.fail("missing close-brace")
    }

    fn parts(&mut self, with: Substitutes, ends: impl Fn(&Self) -> bool) -> Read<Vec<Part>> {
        let mut parts = Vec::new();
        let mut text = String::new();
        while let Some(letter) = self.peek() {
            if ends(self) {
                break;
            }
            match letter {
                '\\' if with.escapes => {
                    self.at += 1;
                    let before = self.rest().len();
                    let left = escape(self.rest(), &mut text).len();
                    self.at += before - left;
                }
                '$' if with.variables => match self.variable()? {
                    Some(part) => {
                        flush(&mut text, &mut parts);
                        parts.push(part);
                    }
                    None => {
                        self.at += 1;
                        text.push('$');
                    }
                },
                '[' if with.commands => {
                    self.at += 1;
                    flush(&mut text, &mut parts);
                    parts.push(Part::Command(Rc::new(self.script(true)?)));
                }
                _ => {
                    self.at += letter.len_utf8();
                    text.push(letter);
                }
            }
        }
        flush(&mut text, &mut parts);
        Ok(parts)
    }

    /// `$name`, `${name}` or `$name(index)`; `None` when the dollar sign is only itself.
    fn variable(&mut self) -> Read<Option<Part>> {
        let after = self.rest().get(1..).unwrap_or_default();
        if after.starts_with('{') {
            let Some(end) = after.find('}') else { return self.fail("missing close-brace for variable name") };
            let name = after.get(1..end).unwrap_or_default().to_owned();
            self.at += end + 2;
            if let Some((array, index)) = name.strip_suffix(')').and_then(|name| name.split_once('(')) {
                return Ok(Some(Part::Variable(Text::from(array), Some(vec![Part::Text(Text::from(index))]))));
            }
            return Ok(Some(Part::Variable(Text::from(name), None)));
        }
        let mut length = 0;
        loop {
            let rest = after.get(length..).unwrap_or_default();
            if rest.starts_with("::") {
                length += 2;
            } else if let Some(letter) = rest.chars().next().filter(|letter| letter.is_alphanumeric() || *letter == '_') {
                length += letter.len_utf8();
            } else {
                break;
            }
        }
        let is_array = after.get(length..).is_some_and(|rest| rest.starts_with('('));
        if length == 0 && !is_array {
            return Ok(None);
        }
        let name = Text::from(after.get(..length).unwrap_or_default());
        self.at += 1 + length;
        if !is_array {
            return Ok(Some(Part::Variable(name, None)));
        }
        self.at += 1;
        self.enter()?;
        let index = self.parts(ALL, |reader| reader.peek() == Some(')'))?;
        self.depth -= 1;
        if self.take() != Some(')') {
            return self.fail("missing )");
        }
        Ok(Some(Part::Variable(name, Some(index))))
    }
}

fn flush(text: &mut String, parts: &mut Vec<Part>) {
    if !text.is_empty() {
        parts.push(Part::Text(Text::from(std::mem::take(text))));
    }
}

fn word_of(mut parts: Vec<Part>) -> Word {
    if parts.is_empty() {
        return Word::Fixed(Value::default());
    }
    if let [Part::Text(_)] = parts.as_slice() {
        if let Some(Part::Text(text)) = parts.pop() {
            return Word::Fixed(Value::Text(text));
        }
    }
    Word::Parts(parts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operator {
    Power,
    Multiply,
    Divide,
    Remainder,
    Add,
    Subtract,
    ShiftLeft,
    ShiftRight,
    Less,
    Greater,
    LessOrEqual,
    GreaterOrEqual,
    TextLess,
    TextGreater,
    TextLessOrEqual,
    TextGreaterOrEqual,
    Equal,
    NotEqual,
    TextEqual,
    TextNotEqual,
    In,
    NotIn,
    BitAnd,
    BitXor,
    BitOr,
}

/// A part of an expression.
#[derive(Debug)]
pub(super) enum Node {
    Fixed(Value),
    Parts(Vec<Part>),
    Not(Box<Node>),
    Negate(Box<Node>),
    Plus(Box<Node>),
    Invert(Box<Node>),
    Binary(Operator, Box<Node>, Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Choice(Box<(Node, Node, Node)>),
    Call(Text, Vec<Node>),
}

/// The operators from the loosest level to the tightest; `**` is read on its own.
const LEVELS: [&[(&str, Operator)]; 10] = [
    &[("|", Operator::BitOr)],
    &[("^", Operator::BitXor)],
    &[("&", Operator::BitAnd)],
    &[("in", Operator::In), ("ni", Operator::NotIn)],
    &[("eq", Operator::TextEqual), ("ne", Operator::TextNotEqual)],
    &[("==", Operator::Equal), ("!=", Operator::NotEqual)],
    &[
        ("<=", Operator::LessOrEqual),
        (">=", Operator::GreaterOrEqual),
        ("<", Operator::Less),
        (">", Operator::Greater),
        ("lt", Operator::TextLess),
        ("gt", Operator::TextGreater),
        ("le", Operator::TextLessOrEqual),
        ("ge", Operator::TextGreaterOrEqual),
    ],
    &[("<<", Operator::ShiftLeft), (">>", Operator::ShiftRight)],
    &[("+", Operator::Add), ("-", Operator::Subtract)],
    &[("*", Operator::Multiply), ("/", Operator::Divide), ("%", Operator::Remainder)],
];

impl Reader<'_> {
    fn space(&mut self) {
        loop {
            match self.peek() {
                Some('\\') if self.rest().starts_with("\\\n") => self.at += 2,
                Some(space) if space.is_whitespace() => self.at += space.len_utf8(),
                _ => return,
            }
        }
    }

    fn bad_expression<T>(&self) -> Read<T> {
        let near: String = self.rest().chars().take(20).collect();
        if near.is_empty() {
            return self.fail(format!("missing operand at end of expression \"{}\"", self.text));
        }
        self.fail(format!("syntax error in expression \"{}\" at \"{near}\"", self.text))
    }

    fn mark(&mut self, mark: &str) -> bool {
        self.space();
        let is_here = self.rest().starts_with(mark);
        if is_here {
            self.at += mark.len();
        }
        is_here
    }

    fn choice(&mut self) -> Read<Node> {
        self.enter()?;
        let test = self.or()?;
        let node = if self.mark("?") {
            let yes = self.choice()?;
            if !self.mark(":") {
                return self.bad_expression();
            }
            Node::Choice(Box::new((test, yes, self.choice()?)))
        } else {
            test
        };
        self.depth -= 1;
        Ok(node)
    }

    fn chained(&self, length: &mut usize) -> Read<()> {
        *length += 1;
        if *length > MOST_CHAIN { self.fail("an expression has too many operators in a row") } else { Ok(()) }
    }

    fn or(&mut self) -> Read<Node> {
        let mut left = self.and()?;
        let mut length = 0;
        while self.mark("||") {
            left = Node::Or(Box::new(left), Box::new(self.and()?));
            self.chained(&mut length)?;
        }
        Ok(left)
    }

    fn and(&mut self) -> Read<Node> {
        let mut left = self.binary(0)?;
        let mut length = 0;
        while self.mark("&&") {
            left = Node::And(Box::new(left), Box::new(self.binary(0)?));
            self.chained(&mut length)?;
        }
        Ok(left)
    }

    fn operator(&mut self, level: usize) -> Option<Operator> {
        self.space();
        let rest = self.rest();
        let known = LEVELS.get(level)?;
        let found = known.iter().find(|(mark, _)| {
            let Some(after) = rest.strip_prefix(mark) else { return false };
            if mark.starts_with(char::is_alphabetic) {
                return !after.starts_with(|next: char| next.is_alphanumeric() || next == '_' || next == '(');
            }
            match *mark {
                "|" => !after.starts_with('|'),
                "&" => !after.starts_with('&'),
                "<" => !after.starts_with('<'),
                ">" => !after.starts_with('>'),
                "*" => !after.starts_with('*'),
                _ => true,
            }
        });
        let (mark, operator) = found?;
        self.at += mark.len();
        Some(*operator)
    }

    fn binary(&mut self, level: usize) -> Read<Node> {
        if level >= LEVELS.len() {
            return self.power();
        }
        let mut left = self.binary(level + 1)?;
        let mut length = 0;
        while let Some(operator) = self.operator(level) {
            left = Node::Binary(operator, Box::new(left), Box::new(self.binary(level + 1)?));
            self.chained(&mut length)?;
        }
        Ok(left)
    }

    fn power(&mut self) -> Read<Node> {
        let base = self.unary()?;
        if self.mark("**") {
            self.enter()?;
            let exponent = self.power()?;
            self.depth -= 1;
            return Ok(Node::Binary(Operator::Power, Box::new(base), Box::new(exponent)));
        }
        Ok(base)
    }

    fn unary(&mut self) -> Read<Node> {
        self.space();
        let make: fn(Box<Node>) -> Node = match self.peek() {
            Some('!') => Node::Not,
            Some('-') => Node::Negate,
            Some('+') => Node::Plus,
            Some('~') => Node::Invert,
            _ => return self.operand(),
        };
        self.at += 1;
        self.enter()?;
        let node = make(Box::new(self.unary()?));
        self.depth -= 1;
        Ok(node)
    }

    fn operand(&mut self) -> Read<Node> {
        let Some(first) = self.peek() else { return self.bad_expression() };
        match first {
            '(' => {
                self.at += 1;
                let node = self.choice()?;
                if !self.mark(")") {
                    return self.fail("unbalanced open paren");
                }
                Ok(node)
            }
            '$' => match self.variable()? {
                Some(part) => Ok(Node::Parts(vec![part])),
                None => self.bad_expression(),
            },
            '[' => {
                self.at += 1;
                Ok(Node::Parts(vec![Part::Command(Rc::new(self.script(true)?))]))
            }
            '"' => match self.quoted()? {
                Word::Fixed(value) => Ok(Node::Fixed(value)),
                Word::Parts(parts) => Ok(Node::Parts(parts)),
                Word::Spread(_) => self.bad_expression(),
            },
            '{' => Ok(Node::Fixed(Value::text(self.braced()?))),
            _ if first.is_ascii_digit() || first == '.' => self.number(),
            _ if first.is_alphabetic() || first == '_' => {
                let rest = self.rest();
                let length = rest.find(|letter: char| !(letter.is_alphanumeric() || letter == '_' || letter == ':')).unwrap_or(rest.len());
                let word = rest.get(..length).unwrap_or_default().to_owned();
                self.at += length;
                if self.mark("(") {
                    let mut arguments = Vec::new();
                    while !self.mark(")") {
                        arguments.push(self.choice()?);
                        if !self.mark(",") && !self.rest().starts_with(')') {
                            return self.bad_expression();
                        }
                    }
                    return Ok(Node::Call(Text::from(word), arguments));
                }
                if super::value::truth_word(&word).is_some() || number_of(&word).is_some() {
                    return Ok(Node::Fixed(Value::text(word)));
                }
                self.fail(format!("invalid bareword \"{word}\" in expression \"{}\"", self.text))
            }
            _ => self.bad_expression(),
        }
    }

    fn quoted(&mut self) -> Read<Word> {
        self.at += 1;
        let parts = self.parts(ALL, |reader| reader.peek() == Some('"'))?;
        if self.take() != Some('"') {
            return self.fail("missing \"");
        }
        Ok(word_of(parts))
    }

    fn number(&mut self) -> Read<Node> {
        let bytes = self.rest().as_bytes();
        let has_prefix = bytes.first() == Some(&b'0') && matches!(bytes.get(1), Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B'));
        let mut end = 0;
        while let Some(byte) = bytes.get(end) {
            let is_part = byte.is_ascii_alphanumeric() || *byte == b'.';
            let is_sign = !has_prefix && matches!(byte, b'+' | b'-') && end > 0 && matches!(bytes.get(end - 1), Some(b'e' | b'E'));
            if !is_part && !is_sign {
                break;
            }
            end += 1;
        }
        let mut text = self.rest().get(..end).unwrap_or_default();
        while number_of(text).is_none() && text.ends_with(|last: char| last.is_ascii_alphabetic()) {
            text = text.get(..text.len() - 1).unwrap_or_default();
        }
        let length = text.len();
        match number_of(text) {
            Some(number) => {
                self.at += length;
                Ok(Node::Fixed(number))
            }
            None => self.bad_expression(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Word, expression, is_complete, script};

    #[test]
    fn a_script_is_commands_and_words() {
        let read = script("set a 1; # not a comment\n# a comment \\\n still one\nputs \"b $a [list 2]\"").unwrap();
        assert_eq!(read.commands.len(), 3);
        assert_eq!(read.commands.last().unwrap().line, 4);
        assert!(matches!(read.commands[0].words[1], Word::Fixed(_)));
        assert_eq!(script("puts {").unwrap_err().0, "missing close-brace");
        assert!(!is_complete("if {1} {"));
        assert!(is_complete("set a {b}"));
    }

    #[test]
    fn a_nesting_without_end_is_an_error() {
        assert!(script(&"[".repeat(100_000)).is_err());
        assert!(expression(&"(".repeat(100_000)).is_err());
        assert!(expression(&"-".repeat(100_000)).is_err());
    }
}
