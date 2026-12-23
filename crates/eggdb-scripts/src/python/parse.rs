//! Python's tokens and grammar, read into the machine's syntax tree.

use crate::machine::tree::{
    Argument, Binary, CatchClause, ClassDef, Clause, Declared, Expr, FunctionDef, Gathered, Logic, MapItem, Member, Name,
    Parameter, ParameterKind, Part, Stmt, StmtKind, Unary,
};
use crate::ScriptError;
use std::rc::Rc;

const MOST_NESTING: usize = 80;

type Result<T, E = ScriptError> = std::result::Result<T, E>;

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Name(Name),
    Integer(i128),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    Format(String, bool),
    Op(&'static str),
    Newline,
    Indent,
    Dedent,
    End,
}

const OPERATORS: [&str; 47] = [
    "**=", "//=", ">>=", "<<=", "...", "**", "//", ">>", "<<", "<=", ">=", "==", "!=", "->", "+=", "-=", "*=", "/=", "%=", "&=", "|=",
    "^=", "@=", ":=", "+", "-", "*", "/", "%", "@", "&", "|", "^", "~", "<", ">", "(", ")", "[", "]", "{", "}", ",", ":", ".", ";",
    "=",
];

const KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else",
    "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise",
    "return", "try", "while", "with", "yield",
];

struct Lexer<'t> {
    text: &'t str,
    at: usize,
    line: u32,
    tokens: Vec<(Token, u32)>,
}

fn tokens(text: &str, line: u32, is_expression: bool) -> Result<Vec<(Token, u32)>> {
    let mut lexer = Lexer { text, at: 0, line, tokens: Vec::new() };
    lexer.run(is_expression)?;
    Ok(lexer.tokens)
}

impl Lexer<'_> {
    fn rest(&self) -> &str {
        self.text.get(self.at..).unwrap_or_default()
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T> {
        Err(ScriptError::syntax(self.line, message))
    }

    fn push(&mut self, token: Token) {
        self.tokens.push((token, self.line));
    }

    fn run(&mut self, is_expression: bool) -> Result<()> {
        let mut indents = vec![0usize];
        let mut depth = 0usize;
        let mut starts_line = !is_expression;
        loop {
            if starts_line && depth == 0 {
                let mut width = 0;
                while let Some(blank) = self.rest().bytes().next().filter(|byte| matches!(byte, b' ' | b'\t' | b'\x0c')) {
                    width = if blank == b'\t' { (width / 8 + 1) * 8 } else { width + 1 };
                    self.at += 1;
                }
                let rest = self.rest();
                if rest.starts_with(['#', '\n', '\r']) {
                    self.skip_comment();
                    if self.rest().starts_with('\r') {
                        self.at += 1;
                    }
                    if self.rest().starts_with('\n') {
                        self.at += 1;
                        self.line += 1;
                        continue;
                    }
                }
                if self.rest().is_empty() {
                    break;
                }
                starts_line = false;
                if width > indents.last().copied().unwrap_or(0) {
                    indents.push(width);
                    self.push(Token::Indent);
                }
                while width < indents.last().copied().unwrap_or(0) {
                    indents.pop();
                    self.push(Token::Dedent);
                    if width > indents.last().copied().unwrap_or(0) {
                        return self.error("unindent does not match any outer indentation level");
                    }
                }
            }
            let Some(letter) = self.rest().chars().next() else {
                break;
            };
            match letter {
                ' ' | '\t' | '\x0c' | '\r' => self.at += 1,
                '#' => self.skip_comment(),
                '\\' if self.rest().starts_with("\\\n") || self.rest().starts_with("\\\r\n") => {
                    self.at += self.rest().find('\n').unwrap_or(0) + 1;
                    self.line += 1;
                }
                '\n' => {
                    self.at += 1;
                    if depth == 0 && !is_expression {
                        self.push(Token::Newline);
                        starts_line = true;
                    }
                    self.line += 1;
                }
                '0'..='9' => self.number()?,
                '.' if self.rest().as_bytes().get(1).is_some_and(u8::is_ascii_digit) => self.number()?,
                '"' | '\'' => self.string("")?,
                letter if letter == '_' || letter.is_alphabetic() => {
                    let rest = self.rest();
                    let length = rest.find(|letter: char| letter != '_' && !letter.is_alphanumeric()).unwrap_or(rest.len());
                    let word = rest.get(..length).unwrap_or_default().to_owned();
                    self.at += length;
                    let is_prefix = length <= 2 && word.chars().all(|letter| "rRbBfFuU".contains(letter));
                    if is_prefix && self.rest().starts_with(['"', '\'']) {
                        self.string(&word.to_lowercase())?;
                    } else {
                        self.push(Token::Name(Rc::from(word)));
                    }
                }
                _ => {
                    let Some(operator) = OPERATORS.iter().find(|operator| self.rest().starts_with(**operator)) else {
                        return self.error(format!("invalid character '{letter}' (U+{:04X})", letter as u32));
                    };
                    match *operator {
                        "(" | "[" | "{" => depth += 1,
                        ")" | "]" | "}" => match depth.checked_sub(1) {
                            Some(less) => depth = less,
                            None => return self.error(format!("unmatched '{operator}'")),
                        },
                        _ => {}
                    }
                    self.push(Token::Op(operator));
                    self.at += operator.len();
                }
            }
        }
        if depth > 0 {
            return self.error("a bracket was never closed");
        }
        if !is_expression {
            self.push(Token::Newline);
            for _ in 1..indents.len() {
                self.push(Token::Dedent);
            }
        }
        self.push(Token::End);
        Ok(())
    }

    fn skip_comment(&mut self) {
        if self.rest().starts_with('#') {
            self.at += self.rest().find('\n').unwrap_or(self.rest().len());
        }
    }

    fn number(&mut self) -> Result<()> {
        let rest = self.rest().to_owned();
        for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
            if rest.get(..2).is_some_and(|start| start.eq_ignore_ascii_case(prefix)) {
                let digits: String = rest.chars().skip(2).take_while(|letter| letter.is_ascii_alphanumeric() || *letter == '_').collect();
                self.at += 2 + digits.len();
                return match i128::from_str_radix(&digits.replace('_', ""), radix) {
                    Ok(number) => {
                        self.push(Token::Integer(number));
                        Ok(())
                    }
                    Err(_) => self.error("invalid number literal"),
                };
            }
        }
        let bytes = rest.as_bytes();
        let mut end = 0;
        let mut is_float = false;
        while let Some(byte) = bytes.get(end) {
            match byte {
                b'0'..=b'9' | b'_' => {}
                b'.' if !is_float => is_float = true,
                b'e' | b'E' if bytes.get(end + 1).is_some_and(|next| next.is_ascii_digit() || matches!(next, b'+' | b'-')) => {
                    is_float = true;
                    end += 1;
                }
                _ => break,
            }
            end += 1;
            if matches!(bytes.get(end - 1), Some(b'+' | b'-')) {
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
                break;
            }
        }
        let text = rest.get(..end).unwrap_or_default().replace('_', "");
        self.at += end;
        if self.rest().starts_with(|letter: char| letter.is_alphanumeric()) {
            return self.error("invalid decimal literal");
        }
        if is_float {
            match text.parse() {
                Ok(number) => self.push(Token::Float(number)),
                Err(_) => return self.error("invalid number literal"),
            }
        } else {
            if text.len() > 1 && text.starts_with('0') && text.bytes().any(|digit| digit != b'0') {
                return self.error("leading zeros in decimal integer literals are not permitted; use an 0o prefix for octal integers");
            }
            match text.parse() {
                Ok(number) => self.push(Token::Integer(number)),
                Err(_) => return self.error("the integer has more digits than EggDB's Python keeps (38)"),
            }
        }
        Ok(())
    }

    fn string(&mut self, prefix: &str) -> Result<()> {
        let is_raw = prefix.contains('r');
        let start_line = self.line;
        let rest = self.rest();
        let quote = rest.get(..1).unwrap_or("\"").to_owned();
        let triple = quote.repeat(3);
        let (mark, is_long) = if rest.starts_with(&triple) { (triple, true) } else { (quote, false) };
        self.at += mark.len();
        let from = self.at;
        loop {
            let rest = self.rest();
            if rest.starts_with(&mark) {
                break;
            }
            let Some(letter) = rest.chars().next() else {
                return Err(ScriptError::syntax(start_line, if is_long { "unterminated triple-quoted string literal" } else { "unterminated string literal" }));
            };
            if letter == '\n' {
                if !is_long {
                    return Err(ScriptError::syntax(start_line, "unterminated string literal"));
                }
                self.line += 1;
            }
            self.at += letter.len_utf8();
            if letter == '\\'
                && let Some(escaped) = self.rest().chars().next()
            {
                self.line += u32::from(escaped == '\n');
                self.at += escaped.len_utf8();
            }
        }
        let body = self.text.get(from..self.at).unwrap_or_default();
        self.at += mark.len();
        let token = if prefix.contains('f') {
            Token::Format(body.to_owned(), is_raw)
        } else if prefix.contains('b') {
            if !body.is_ascii() {
                return self.error("bytes can only contain ASCII literal characters");
            }
            let text = if is_raw { body.to_owned() } else { unescaped(body, true).map_err(|message| ScriptError::syntax(start_line, message))? };
            Token::Bytes(text.chars().map(|letter| letter as u32 as u8).collect())
        } else {
            Token::Text(if is_raw { body.to_owned() } else { unescaped(body, false).map_err(|message| ScriptError::syntax(start_line, message))? })
        };
        self.tokens.push((token, start_line));
        Ok(())
    }
}

/// A string literal's body with its escapes read.
fn unescaped(body: &str, is_bytes: bool) -> std::result::Result<String, String> {
    if !body.contains('\\') {
        return Ok(body.replace("\r\n", "\n"));
    }
    let mut text = String::with_capacity(body.len());
    let mut letters = body.chars().peekable();
    while let Some(letter) = letters.next() {
        if letter != '\\' {
            text.push(letter);
            continue;
        }
        let Some(escape) = letters.next() else {
            break;
        };
        let digits = match escape {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'a' => '\x07',
            'b' => '\x08',
            'f' => '\x0c',
            'v' => '\x0b',
            '\\' | '\'' | '"' => escape,
            '\n' => continue,
            '0'..='7' => {
                let mut code = escape.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    if let Some(digit) = letters.peek().and_then(|letter| letter.to_digit(8)) {
                        code = code * 8 + digit;
                        letters.next();
                    }
                }
                text.push(char::from_u32(code).unwrap_or('\0'));
                continue;
            }
            'x' | 'u' | 'U' if escape == 'x' || !is_bytes => {
                let count = match escape {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let digits: String = letters.by_ref().take(count).collect();
                let code = u32::from_str_radix(&digits, 16).ok().filter(|_| digits.len() == count);
                match code.map(|code| char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)) {
                    Some(letter) => text.push(letter),
                    None => return Err(format!("truncated \\{escape} escape")),
                }
                continue;
            }
            other => {
                text.push('\\');
                other
            }
        };
        text.push(digits);
    }
    Ok(text)
}

struct Parser {
    tokens: Vec<(Token, u32)>,
    at: usize,
    nesting: usize,
    /// For every function around this place: whether it yields.
    yields: Vec<bool>,
}

/// Reads a function's body: its statements, and whether it is a generator.
pub(super) fn body(source: &str) -> Result<(Vec<Stmt>, bool)> {
    let source = source.strip_prefix('\n').map(|rest| (rest, 2)).unwrap_or((source, 1));
    let mut parser = Parser { tokens: tokens(source.0, source.1, false)?, at: 0, nesting: 0, yields: vec![false] };
    let mut body = Vec::new();
    let is_indented = parser.take(&Token::Indent);
    while *parser.peek() != Token::End {
        if is_indented && parser.take(&Token::Dedent) {
            continue;
        }
        parser.statement(&mut body)?;
    }
    Ok((body, parser.yields.pop().unwrap_or(false)))
}

/// Reads one expression.
pub(super) fn expression(text: &str) -> Result<Expr> {
    let mut parser = Parser { tokens: tokens(text, 1, true)?, at: 0, nesting: 0, yields: Vec::new() };
    let value = parser.expression_list()?;
    parser.expect_end()?;
    Ok(value)
}

fn binary_operator(symbol: &str) -> Option<(Binary, u8)> {
    Some(match symbol {
        "|" => (Binary::BitOr, 5),
        "^" => (Binary::BitXor, 6),
        "&" => (Binary::BitAnd, 7),
        "<<" => (Binary::ShiftLeft, 8),
        ">>" => (Binary::ShiftRight, 8),
        "+" => (Binary::Add, 9),
        "-" => (Binary::Subtract, 9),
        "*" => (Binary::Multiply, 10),
        "/" => (Binary::Divide, 10),
        "//" => (Binary::FloorDivide, 10),
        "%" => (Binary::Remainder, 10),
        "@" => (Binary::MatrixMultiply, 10),
        _ => return None,
    })
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens.get(self.at).map_or(&Token::End, |(token, _)| token)
    }

    fn line(&self) -> u32 {
        self.tokens.get(self.at).or(self.tokens.last()).map_or(0, |(_, line)| *line)
    }

    fn next(&mut self) -> Token {
        let token = self.peek().clone();
        self.at += 1;
        token
    }

    fn take(&mut self, token: &Token) -> bool {
        let found = self.peek() == token;
        self.at += usize::from(found);
        found
    }

    fn is_op(&self, symbol: &str) -> bool {
        matches!(self.peek(), Token::Op(found) if *found == symbol)
    }

    fn op(&mut self, symbol: &str) -> bool {
        let found = self.is_op(symbol);
        self.at += usize::from(found);
        found
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Token::Name(found) if &**found == word)
    }

    fn word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        self.at += usize::from(found);
        found
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T> {
        Err(ScriptError::syntax(self.line(), message))
    }

    fn unexpected<T>(&self) -> Result<T> {
        self.error(match self.peek() {
            Token::Indent => "unexpected indent",
            Token::Dedent => "unexpected unindent",
            _ => "invalid syntax",
        })
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.op(symbol) { Ok(()) } else { self.error(format!("expected '{symbol}'")) }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.word(word) { Ok(()) } else { self.error(format!("expected '{word}'")) }
    }

    fn expect_end(&self) -> Result<()> {
        if *self.peek() == Token::End { Ok(()) } else { self.unexpected() }
    }

    fn identifier(&mut self) -> Result<Name> {
        match self.peek().clone() {
            Token::Name(name) if !KEYWORDS.contains(&&*name) => {
                self.at += 1;
                Ok(name)
            }
            _ => self.unexpected(),
        }
    }

    fn deeper<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.nesting += 1;
        if self.nesting > MOST_NESTING {
            return self.error("too many nested parentheses or blocks");
        }
        let result = read(self);
        self.nesting -= 1;
        result
    }

    fn block(&mut self) -> Result<Vec<Stmt>> {
        self.expect(":")?;
        self.deeper(|parser| {
            let mut body = Vec::new();
            if !parser.take(&Token::Newline) {
                parser.simple_line(&mut body)?;
                return Ok(body);
            }
            if !parser.take(&Token::Indent) {
                return parser.error("expected an indented block");
            }
            while !parser.take(&Token::Dedent) {
                if *parser.peek() == Token::End {
                    break;
                }
                parser.statement(&mut body)?;
            }
            Ok(body)
        })
    }

    fn statement(&mut self, body: &mut Vec<Stmt>) -> Result<()> {
        let line = self.line();
        let word: Name = match self.peek() {
            Token::Name(word) => Rc::clone(word),
            Token::Op("@") => {
                let mut decorators = Vec::new();
                while self.op("@") {
                    decorators.push(self.expression()?);
                    if !self.take(&Token::Newline) {
                        return self.unexpected();
                    }
                }
                let kind = if self.is_word("class") { self.class(decorators)? } else { StmtKind::Function(self.function(decorators)?) };
                body.push(Stmt { line, kind });
                return Ok(());
            }
            _ => return self.simple_line(body),
        };
        let kind = match &*word {
            "if" => self.conditional()?,
            "while" => {
                self.at += 1;
                let test = self.named_expression()?;
                let block = self.block()?;
                StmtKind::While { test, body: block, otherwise: self.otherwise()?, label: None }
            }
            "for" => {
                self.at += 1;
                let target = self.targets()?;
                self.expect_word("in")?;
                let iterable = self.expression_list()?;
                let block = self.block()?;
                StmtKind::Each { declared: Declared::No, target, iterable, by_name: false, body: block, otherwise: self.otherwise()?, label: None }
            }
            "try" => self.guarded()?,
            "with" => {
                self.at += 1;
                self.managed()?
            }
            "def" => StmtKind::Function(self.function(Vec::new())?),
            "class" => self.class(Vec::new())?,
            "async" | "await" => return self.error("asynchronous functions are not available in a database function"),
            "match" if self.is_match_statement() => return self.error("match statements are not available; use if and elif"),
            _ => return self.simple_line(body),
        };
        body.push(Stmt { line, kind });
        Ok(())
    }

    fn is_match_statement(&self) -> bool {
        let next = self.tokens.get(self.at + 1).map(|(token, _)| token);
        let ends = self.tokens.iter().skip(self.at).position(|(token, _)| *token == Token::Newline);
        let has_block = ends.is_some_and(|end| matches!(self.tokens.get(self.at + end - 1), Some((Token::Op(":"), _))));
        has_block && !matches!(next, Some(Token::Op("=" | "." | ":")))
    }

    fn conditional(&mut self) -> Result<StmtKind> {
        self.at += 1;
        let test = self.named_expression()?;
        let then = self.block()?;
        let line = self.line();
        let otherwise = if self.is_word("elif") {
            let inner = self.deeper(Self::conditional)?;
            vec![Stmt { line, kind: inner }]
        } else {
            self.otherwise()?
        };
        Ok(StmtKind::If(test, then, otherwise))
    }

    fn otherwise(&mut self) -> Result<Vec<Stmt>> {
        if self.word("else") { self.block() } else { Ok(Vec::new()) }
    }

    fn guarded(&mut self) -> Result<StmtKind> {
        self.at += 1;
        let body = self.block()?;
        let mut catches = Vec::new();
        while self.word("except") {
            if self.is_op("*") {
                return self.error("exception groups are not available");
            }
            let types = if self.is_op(":") { None } else { Some(self.expression_list()?) };
            let target = if self.word("as") { Some(Expr::Name(self.identifier()?)) } else { None };
            catches.push(CatchClause { types, target, body: self.block()? });
        }
        let otherwise = if catches.is_empty() { Vec::new() } else { self.otherwise()? };
        let finally = if self.word("finally") { self.block()? } else { Vec::new() };
        if catches.is_empty() && finally.is_empty() {
            return self.error("expected 'except' or 'finally' block");
        }
        Ok(StmtKind::Try { body, catches, otherwise, finally })
    }

    fn managed(&mut self) -> Result<StmtKind> {
        let line = self.line();
        let manager = self.expression()?;
        let target = if self.word("as") { Some(self.postfix()?) } else { None };
        let body = if self.op(",") { vec![Stmt { line, kind: self.deeper(Self::managed)? }] } else { self.block()? };
        Ok(StmtKind::With { manager, target, body })
    }

    fn parameters(&mut self, end: &str, has_types: bool) -> Result<Vec<Parameter>> {
        let mut parameters: Vec<Parameter> = Vec::new();
        let mut kind = ParameterKind::Ordinary;
        while !self.op(end) {
            if self.op("/") {
                for parameter in &mut parameters {
                    parameter.kind = ParameterKind::PositionalOnly;
                }
            } else if self.op("**") {
                let target = Expr::Name(self.identifier()?);
                self.annotation(has_types)?;
                parameters.push(Parameter { target, default: None, kind: ParameterKind::NamedRest });
            } else if self.op("*") {
                if !self.is_op(",") {
                    let target = Expr::Name(self.identifier()?);
                    self.annotation(has_types)?;
                    parameters.push(Parameter { target, default: None, kind: ParameterKind::Rest });
                }
                kind = ParameterKind::NamedOnly;
            } else {
                let target = Expr::Name(self.identifier()?);
                self.annotation(has_types)?;
                let default = if self.op("=") { Some(self.expression()?) } else { None };
                let follows_default = parameters.last().is_some_and(|last| last.default.is_some() && last.kind == ParameterKind::Ordinary);
                if default.is_none() && kind == ParameterKind::Ordinary && follows_default {
                    return self.error("parameter without a default follows parameter with a default");
                }
                parameters.push(Parameter { target, default, kind });
            }
            if !self.op(",") {
                self.expect(end)?;
                break;
            }
        }
        Ok(parameters)
    }

    fn annotation(&mut self, has_types: bool) -> Result<()> {
        if has_types && self.op(":") {
            self.expression()?;
        }
        Ok(())
    }

    fn function(&mut self, decorators: Vec<Expr>) -> Result<Rc<FunctionDef>> {
        if self.is_word("async") {
            return self.error("asynchronous functions are not available in a database function");
        }
        let line = self.line();
        self.expect_word("def")?;
        let name = self.identifier()?;
        self.expect("(")?;
        let parameters = self.parameters(")", true)?;
        if self.op("->") {
            self.expression()?;
        }
        self.yields.push(false);
        let body = self.block()?;
        let is_generator = self.yields.pop().unwrap_or(false);
        Ok(Rc::new(FunctionDef { name, parameters, body, is_generator, is_arrow: false, decorators, line }))
    }

    fn class(&mut self, decorators: Vec<Expr>) -> Result<StmtKind> {
        let line = self.line();
        self.expect_word("class")?;
        let name = self.identifier()?;
        let mut parent = None;
        if self.op("(") && !self.op(")") {
            parent = Some(self.expression()?);
            if self.op(",") && !self.is_op(")") {
                return self.error("a class can extend one class only");
            }
            self.expect(")")?;
        }
        let mut members = Vec::new();
        for statement in self.block()? {
            match statement.kind {
                StmtKind::Function(function) => members.push(Member::Method {
                    name: Rc::clone(&function.name),
                    function,
                    is_static: false,
                    is_getter: false,
                    is_setter: false,
                }),
                StmtKind::Assign(targets, value) => {
                    for target in &targets {
                        let Expr::Name(name) = target else {
                            return Err(ScriptError::syntax(statement.line, "a class body can only assign to names"));
                        };
                        members.push(Member::Field { name: Rc::clone(name), value: Some(value.clone()), is_static: true });
                    }
                }
                StmtKind::Pass | StmtKind::Expr(Expr::Text(_)) => {}
                _ => return Err(ScriptError::syntax(statement.line, "a class body can hold only functions and assignments")),
            }
        }
        Ok(StmtKind::Class(Rc::new(ClassDef { name, parent, decorators, members, line })))
    }

    fn simple_line(&mut self, body: &mut Vec<Stmt>) -> Result<()> {
        loop {
            let line = self.line();
            let kind = self.simple()?;
            body.push(Stmt { line, kind });
            let ends = self.op(";");
            if self.take(&Token::Newline) || *self.peek() == Token::End {
                return Ok(());
            }
            if !ends {
                return self.unexpected();
            }
        }
    }

    fn ends_statement(&self) -> bool {
        matches!(self.peek(), Token::Newline | Token::End | Token::Op(";"))
    }

    fn names(&mut self) -> Result<Vec<Name>> {
        let mut names = vec![self.identifier()?];
        while self.op(",") {
            names.push(self.identifier()?);
        }
        Ok(names)
    }

    fn dotted(&mut self) -> Result<Name> {
        let mut name = self.identifier()?.to_string();
        while self.op(".") {
            name.push('.');
            name.push_str(&self.identifier()?);
        }
        Ok(Rc::from(name))
    }

    fn simple(&mut self) -> Result<StmtKind> {
        let word: Name = match self.peek() {
            Token::Name(word) => Rc::clone(word),
            _ => Rc::from(""),
        };
        let at = self.at;
        self.at += 1;
        Ok(match &*word {
            "pass" => StmtKind::Pass,
            "break" => StmtKind::Break(None),
            "continue" => StmtKind::Continue(None),
            "return" => StmtKind::Return(if self.ends_statement() { None } else { Some(self.expression_list()?) }),
            "raise" => {
                if self.ends_statement() {
                    return Ok(StmtKind::Throw(None));
                }
                let value = self.expression()?;
                if self.word("from") {
                    self.expression()?;
                }
                StmtKind::Throw(Some(value))
            }
            "global" => StmtKind::Global(self.names()?),
            "nonlocal" => StmtKind::Nonlocal(self.names()?),
            "del" => StmtKind::Delete(match self.targets()? {
                Expr::Tuple(targets) => targets,
                target => vec![target],
            }),
            "assert" => {
                let test = self.expression()?;
                StmtKind::Assert(test, if self.op(",") { Some(self.expression()?) } else { None })
            }
            "import" => {
                let mut imports = Vec::new();
                loop {
                    let module = self.dotted()?;
                    let target = if self.word("as") { self.identifier()? } else { Rc::from(module.split('.').next().unwrap_or_default()) };
                    imports.push(Stmt { line: self.line(), kind: StmtKind::Import { module, target } });
                    if !self.op(",") {
                        break;
                    }
                }
                StmtKind::Block(imports, None)
            }
            "from" => {
                let module = self.dotted()?;
                self.expect_word("import")?;
                if self.is_op("*") {
                    return self.error("name what to import: 'import *' is not available inside a function");
                }
                let is_grouped = self.op("(");
                let mut names = Vec::new();
                loop {
                    let name = self.identifier()?;
                    let target = if self.word("as") { self.identifier()? } else { Rc::clone(&name) };
                    names.push((name, target));
                    if !self.op(",") || is_grouped && self.is_op(")") {
                        break;
                    }
                }
                if is_grouped {
                    self.expect(")")?;
                }
                StmtKind::ImportFrom { module, names }
            }
            _ => {
                self.at = at;
                return self.assignment();
            }
        })
    }

    fn assignment(&mut self) -> Result<StmtKind> {
        let line = self.line();
        let first = self.expression_list()?;
        if self.op(":") {
            self.expression()?;
            return Ok(if self.op("=") { StmtKind::Assign(vec![first], self.expression_list()?) } else { StmtKind::Pass });
        }
        let update = match self.peek() {
            Token::Op(symbol) if symbol.len() > 1 && !matches!(*symbol, "==" | "!=" | "<=" | ">=" | ":=") => {
                symbol.strip_suffix('=').and_then(|symbol| if symbol == "**" { Some(Binary::Power) } else { binary_operator(symbol).map(|found| found.0) })
            }
            _ => None,
        };
        if let Some(update) = update {
            if !matches!(first, Expr::Name(_) | Expr::Attribute(..) | Expr::Index(..)) {
                return self.error("illegal expression for augmented assignment");
            }
            self.at += 1;
            let value = self.expression_list()?;
            return Ok(StmtKind::Expr(Expr::Update(update, Box::new(first), Box::new(value), line)));
        }
        if !self.is_op("=") {
            return Ok(StmtKind::Expr(first));
        }
        let mut targets = vec![first];
        while self.op("=") {
            targets.push(self.expression_list()?);
        }
        let value = targets.pop().unwrap_or(Expr::Null);
        if let Some(target) = targets.iter().find(|target| !is_target(target)) {
            let what = if matches!(target, Expr::Call(..)) { "function call" } else { "expression" };
            return self.error(format!("cannot assign to {what}"));
        }
        Ok(StmtKind::Assign(targets, value))
    }

    /// The targets of `for`, `del` and comprehensions.
    fn targets(&mut self) -> Result<Expr> {
        let mut targets = Vec::new();
        let mut is_tuple = false;
        loop {
            if self.is_word("in") || self.ends_statement() {
                break;
            }
            let target = if self.op("*") { Expr::Spread(Box::new(self.postfix()?)) } else { self.postfix()? };
            if !is_target(&target) {
                return self.error("cannot assign to expression");
            }
            targets.push(target);
            if !self.op(",") {
                break;
            }
            is_tuple = true;
        }
        match targets.pop() {
            Some(only) if targets.is_empty() && !is_tuple => Ok(only),
            Some(last) => {
                targets.push(last);
                Ok(Expr::Tuple(targets))
            }
            None => self.unexpected(),
        }
    }

    fn starts_expression(&self) -> bool {
        match self.peek() {
            Token::Name(word) => !KEYWORDS.contains(&&**word) || matches!(&**word, "False" | "None" | "True" | "not" | "lambda" | "yield"),
            Token::Op(symbol) => matches!(*symbol, "(" | "[" | "{" | "-" | "+" | "~" | "*" | "..."),
            Token::Newline | Token::Indent | Token::Dedent | Token::End => false,
            _ => true,
        }
    }

    /// Expressions with commas between them make a tuple.
    fn expression_list(&mut self) -> Result<Expr> {
        let first = self.starred()?;
        if !self.is_op(",") {
            return Ok(first);
        }
        let mut values = vec![first];
        while self.op(",") {
            if !self.starts_expression() {
                break;
            }
            values.push(self.starred()?);
        }
        Ok(Expr::Tuple(values))
    }

    fn starred(&mut self) -> Result<Expr> {
        if self.op("*") { Ok(Expr::Spread(Box::new(self.binary(5)?))) } else { self.named_expression() }
    }

    fn named_expression(&mut self) -> Result<Expr> {
        let value = self.expression()?;
        if matches!(value, Expr::Name(_)) && self.op(":=") {
            return Ok(Expr::Assign(Box::new(value), Box::new(self.expression()?)));
        }
        Ok(value)
    }

    fn expression(&mut self) -> Result<Expr> {
        self.deeper(|parser| {
            if parser.is_word("lambda") {
                let line = parser.line();
                parser.at += 1;
                let parameters = parser.parameters(":", false)?;
                parser.yields.push(false);
                let value = parser.expression()?;
                parser.yields.pop();
                return Ok(Expr::Function(Rc::new(FunctionDef {
                    name: Rc::from("<lambda>"),
                    parameters,
                    body: vec![Stmt { line, kind: StmtKind::Return(Some(value)) }],
                    is_generator: false,
                    is_arrow: false,
                    decorators: Vec::new(),
                    line,
                })));
            }
            if parser.word("yield") {
                let is_delegating = parser.word("from");
                match parser.yields.last_mut() {
                    Some(yields) => *yields = true,
                    None => return parser.error("'yield' outside function"),
                }
                let value = if parser.starts_expression() { Some(Box::new(parser.expression_list()?)) } else { None };
                return Ok(Expr::Yield(value, is_delegating));
            }
            if parser.is_word("await") {
                return parser.error("asynchronous functions are not available in a database function");
            }
            let value = parser.either()?;
            if !parser.word("if") {
                return Ok(value);
            }
            let test = parser.either()?;
            parser.expect_word("else")?;
            let otherwise = parser.expression()?;
            Ok(Expr::Choice(Box::new((test, value, otherwise))))
        })
    }

    fn either(&mut self) -> Result<Expr> {
        let mut left = self.both()?;
        while self.word("or") {
            left = Expr::Logic(Logic::Or, Box::new(left), Box::new(self.both()?));
        }
        Ok(left)
    }

    fn both(&mut self) -> Result<Expr> {
        let mut left = self.negated()?;
        while self.word("and") {
            left = Expr::Logic(Logic::And, Box::new(left), Box::new(self.negated()?));
        }
        Ok(left)
    }

    fn negated(&mut self) -> Result<Expr> {
        if self.word("not") {
            return Ok(Expr::Unary(Unary::Not, Box::new(self.deeper(Self::negated)?)));
        }
        let line = self.line();
        let left = self.binary(5)?;
        let mut rest = Vec::new();
        loop {
            let op = match self.peek() {
                Token::Op("==") => Binary::Equal,
                Token::Op("!=") => Binary::NotEqual,
                Token::Op("<") => Binary::Less,
                Token::Op("<=") => Binary::LessOrEqual,
                Token::Op(">") => Binary::Greater,
                Token::Op(">=") => Binary::GreaterOrEqual,
                Token::Name(word) => match &**word {
                    "in" => Binary::In,
                    "is" => Binary::Is,
                    "not" if matches!(self.tokens.get(self.at + 1), Some((Token::Name(next), _)) if &**next == "in") => {
                        self.at += 1;
                        Binary::NotIn
                    }
                    _ => break,
                },
                _ => break,
            };
            self.at += 1;
            let op = if op == Binary::Is && self.word("not") { Binary::IsNot } else { op };
            rest.push((op, self.binary(5)?));
        }
        Ok(match rest.pop() {
            None => left,
            Some((op, right)) if rest.is_empty() => Expr::Binary(op, Box::new(left), Box::new(right), line),
            Some(last) => {
                rest.push(last);
                Expr::Compare(Box::new(left), rest, line)
            }
        })
    }

    fn binary(&mut self, least: u8) -> Result<Expr> {
        let mut left = self.unary()?;
        loop {
            let found = match self.peek() {
                Token::Op(symbol) => binary_operator(symbol),
                _ => None,
            };
            let Some((op, level)) = found.filter(|(_, level)| *level >= least) else {
                return Ok(left);
            };
            let line = self.line();
            self.at += 1;
            let right = self.binary(level + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right), line);
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        let op = match self.peek() {
            Token::Op("-") => Unary::Negate,
            Token::Op("+") => Unary::Plus,
            Token::Op("~") => Unary::Invert,
            _ => {
                let base = self.postfix()?;
                let line = self.line();
                if self.op("**") {
                    let exponent = self.deeper(Self::unary)?;
                    return Ok(Expr::Binary(Binary::Power, Box::new(base), Box::new(exponent), line));
                }
                return Ok(base);
            }
        };
        self.at += 1;
        Ok(Expr::Unary(op, Box::new(self.deeper(Self::unary)?)))
    }

    fn postfix(&mut self) -> Result<Expr> {
        let mut value = self.atom()?;
        loop {
            let line = self.line();
            if self.op(".") {
                let name = match self.next() {
                    Token::Name(name) => name,
                    _ => return self.unexpected(),
                };
                value = Expr::Attribute(Box::new(value), name, false, line);
            } else if self.op("(") {
                let arguments = self.arguments()?;
                let is_super = arguments.is_empty() && matches!(&value, Expr::Name(name) if &**name == "super");
                value = if is_super { Expr::Super } else { Expr::Call(Box::new(value), arguments, false, line) };
            } else if self.op("[") {
                let key = self.subscript()?;
                self.expect("]")?;
                value = Expr::Index(Box::new(value), Box::new(key), false, line);
            } else {
                return Ok(value);
            }
        }
    }

    fn subscript(&mut self) -> Result<Expr> {
        let mut bounds = [None, None, None];
        let mut is_slice = false;
        for (at, bound) in bounds.iter_mut().enumerate() {
            if at > 0 {
                if !self.op(":") {
                    break;
                }
                is_slice = true;
            }
            if !self.is_op(":") && !self.is_op("]") {
                *bound = Some(self.expression_list()?);
            }
        }
        if is_slice {
            return Ok(Expr::Slice(Box::new(bounds)));
        }
        let [key, ..] = bounds;
        key.map_or_else(|| self.unexpected(), Ok)
    }

    fn arguments(&mut self) -> Result<Vec<Argument>> {
        let mut arguments = Vec::new();
        while !self.op(")") {
            if self.op("**") {
                arguments.push(Argument::SpreadNamed(self.expression()?));
            } else if self.op("*") {
                arguments.push(Argument::Spread(self.expression()?));
            } else {
                let is_named = matches!(self.peek(), Token::Name(_)) && matches!(self.tokens.get(self.at + 1), Some((Token::Op("="), _)));
                if is_named {
                    let name = self.identifier()?;
                    self.at += 1;
                    arguments.push(Argument::Named(name, self.expression()?));
                } else {
                    if arguments.iter().any(|known| matches!(known, Argument::Named(..))) {
                        return self.error("positional argument follows keyword argument");
                    }
                    let value = self.named_expression()?;
                    if self.is_word("for") {
                        let clauses = self.clauses()?;
                        arguments.push(Argument::Value(gathered(Gathered::Generator, value, None, clauses)));
                    } else {
                        arguments.push(Argument::Value(value));
                    }
                }
            }
            if !self.op(",") {
                self.expect(")")?;
                break;
            }
        }
        Ok(arguments)
    }

    fn clauses(&mut self) -> Result<Vec<Clause>> {
        let mut clauses = Vec::new();
        while self.word("for") {
            let target = self.targets()?;
            self.expect_word("in")?;
            let iterable = self.either()?;
            let mut conditions = Vec::new();
            while self.word("if") {
                let condition = self.either()?;
                conditions.push(if matches!(condition, Expr::Name(_)) && self.op(":=") {
                    Expr::Assign(Box::new(condition), Box::new(self.either()?))
                } else {
                    condition
                });
            }
            clauses.push(Clause { target, iterable, conditions });
        }
        Ok(clauses)
    }

    fn items(&mut self, end: &str) -> Result<Vec<Expr>> {
        let mut values = Vec::new();
        while !self.op(end) {
            values.push(self.starred()?);
            if !self.op(",") {
                self.expect(end)?;
                break;
            }
        }
        Ok(values)
    }

    fn atom(&mut self) -> Result<Expr> {
        let line = self.line();
        match self.next() {
            Token::Integer(number) => Ok(Expr::Integer(number)),
            Token::Float(number) => Ok(Expr::Float(number)),
            Token::Bytes(mut bytes) => {
                while let Token::Bytes(more) = self.peek().clone() {
                    bytes.extend(more);
                    self.at += 1;
                }
                Ok(Expr::Bytes(Rc::from(bytes)))
            }
            Token::Text(text) => self.texts(Token::Text(text), line),
            Token::Format(text, is_raw) => self.texts(Token::Format(text, is_raw), line),
            Token::Name(word) => match &*word {
                "None" => Ok(Expr::Null),
                "True" => Ok(Expr::Boolean(true)),
                "False" => Ok(Expr::Boolean(false)),
                name if KEYWORDS.contains(&name) => {
                    self.at -= 1;
                    self.unexpected()
                }
                _ => Ok(Expr::Name(word)),
            },
            Token::Op("...") => Ok(Expr::Name(Rc::from("Ellipsis"))),
            Token::Op("(") => self.deeper(|parser| {
                if parser.op(")") {
                    return Ok(Expr::Tuple(Vec::new()));
                }
                let first = parser.starred()?;
                if parser.is_word("for") {
                    let clauses = parser.clauses()?;
                    parser.expect(")")?;
                    return Ok(gathered(Gathered::Generator, first, None, clauses));
                }
                if parser.op(")") {
                    return if matches!(first, Expr::Spread(_)) { parser.error("cannot use starred expression here") } else { Ok(first) };
                }
                parser.expect(",")?;
                let mut values = vec![first];
                values.extend(parser.items(")")?);
                Ok(Expr::Tuple(values))
            }),
            Token::Op("[") => self.deeper(|parser| {
                if parser.op("]") {
                    return Ok(Expr::List(Vec::new()));
                }
                let first = parser.starred()?;
                if parser.is_word("for") {
                    let clauses = parser.clauses()?;
                    parser.expect("]")?;
                    return Ok(gathered(Gathered::List, first, None, clauses));
                }
                let mut values = vec![first];
                if parser.op(",") {
                    values.extend(parser.items("]")?);
                } else {
                    parser.expect("]")?;
                }
                Ok(Expr::List(values))
            }),
            Token::Op("{") => self.deeper(Self::braces),
            _ => {
                self.at -= 1;
                self.unexpected()
            }
        }
    }

    fn braces(&mut self) -> Result<Expr> {
        if self.op("}") {
            return Ok(Expr::Map(Vec::new()));
        }
        if !self.is_op("**") {
            let first = self.starred()?;
            if !self.op(":") {
                if self.is_word("for") {
                    let clauses = self.clauses()?;
                    self.expect("}")?;
                    return Ok(gathered(Gathered::Set, first, None, clauses));
                }
                let mut values = vec![first];
                if self.op(",") {
                    values.extend(self.items("}")?);
                } else {
                    self.expect("}")?;
                }
                return Ok(Expr::Set(values));
            }
            let value = self.expression()?;
            if self.is_word("for") {
                let clauses = self.clauses()?;
                self.expect("}")?;
                return Ok(gathered(Gathered::Map, first, Some(value), clauses));
            }
            let mut items = vec![MapItem::Entry(first, value)];
            if self.op(",") {
                self.entries(&mut items)?;
            } else {
                self.expect("}")?;
            }
            return Ok(Expr::Map(items));
        }
        let mut items = Vec::new();
        self.entries(&mut items)?;
        Ok(Expr::Map(items))
    }

    fn entries(&mut self, items: &mut Vec<MapItem>) -> Result<()> {
        while !self.op("}") {
            if self.op("**") {
                items.push(MapItem::Spread(self.binary(5)?));
            } else {
                let key = self.expression()?;
                self.expect(":")?;
                items.push(MapItem::Entry(key, self.expression()?));
            }
            if !self.op(",") {
                return self.expect("}");
            }
        }
        Ok(())
    }

    /// Adjacent string literals, joined.
    fn texts(&mut self, first: Token, line: u32) -> Result<Expr> {
        let mut parts: Vec<Part> = Vec::new();
        let mut token = first;
        loop {
            match token {
                Token::Text(text) => parts.push(Part::Text(Rc::from(text))),
                Token::Format(text, is_raw) => self.format_parts(&text, is_raw, line, 0, &mut parts)?,
                _ => {}
            }
            if !matches!(self.peek(), Token::Text(_) | Token::Format(..)) {
                break;
            }
            token = self.next();
        }
        if parts.iter().any(|part| matches!(part, Part::Value { .. })) {
            return Ok(Expr::Joined(parts));
        }
        let whole: String = parts.iter().filter_map(|part| if let Part::Text(text) = part { Some(&**text) } else { None }).collect();
        Ok(Expr::Text(Rc::from(whole)))
    }

    /// The parts of an f-string's body or of a format specification in it.
    fn format_parts(&mut self, text: &str, is_raw: bool, line: u32, depth: usize, parts: &mut Vec<Part>) -> Result<()> {
        let bad = |message: &str| ScriptError::syntax(line, format!("f-string: {message}"));
        if depth > 2 {
            return Err(bad("expressions nested too deeply"));
        }
        let literal = |text: &str| if is_raw { Ok(text.to_owned()) } else { unescaped(text, false).map_err(|message| bad(&message)) };
        let mut plain = String::new();
        let mut rest = text;
        while let Some(at) = rest.find(['{', '}']) {
            plain.push_str(rest.get(..at).unwrap_or_default());
            let brace = rest.as_bytes().get(at).copied().unwrap_or(b'{');
            rest = rest.get(at + 1..).unwrap_or_default();
            if depth == 0 && rest.as_bytes().first() == Some(&brace) {
                plain.push(char::from(brace));
                rest = rest.get(1..).unwrap_or_default();
                continue;
            }
            if brace == b'}' {
                return Err(bad("single '}' is not allowed"));
            }
            let (end, conversion_at, format_at) = replacement_ends(rest).ok_or_else(|| bad("expecting '}'"))?;
            let value_end = conversion_at.or(format_at).unwrap_or(end);
            let mut written = rest.get(..value_end).unwrap_or_default();
            let mut conversion = conversion_at.and_then(|at| rest.get(at + 1..)).and_then(|rest| rest.chars().next());
            if conversion_at.is_some() && !matches!(conversion, Some('r' | 's' | 'a')) {
                return Err(bad("invalid conversion character: expected 's', 'r', or 'a'"));
            }
            if let Some(shown) = written.trim_end().strip_suffix('=').filter(|shown| !shown.ends_with(['=', '!', '<', '>'])) {
                plain.push_str(written);
                written = shown;
                if conversion.is_none() && format_at.is_none() {
                    conversion = Some('r');
                }
            }
            if !plain.is_empty() {
                parts.push(Part::Text(Rc::from(literal(&plain)?)));
                plain.clear();
            }
            if written.trim().is_empty() {
                return Err(bad("valid expression required before '}'"));
            }
            let mut inner = Parser { tokens: tokens(written, line, true)?, at: 0, nesting: self.nesting + 1, yields: std::mem::take(&mut self.yields) };
            let value = inner.expression_list().and_then(|value| inner.expect_end().map(|()| value));
            self.yields = inner.yields;
            let format = match format_at {
                Some(at) => {
                    let mut parts = Vec::new();
                    self.format_parts(rest.get(at + 1..end).unwrap_or_default(), is_raw, line, depth + 1, &mut parts)?;
                    Some(parts)
                }
                None => None,
            };
            parts.push(Part::Value { value: value?, conversion, format });
            rest = rest.get(end + 1..).unwrap_or_default();
        }
        plain.push_str(rest);
        if !plain.is_empty() {
            parts.push(Part::Text(Rc::from(literal(&plain)?)));
        }
        Ok(())
    }
}

/// Where a replacement field ends, and where its conversion and its format start.
fn replacement_ends(text: &str) -> Option<(usize, Option<usize>, Option<usize>)> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut quote = None;
    let mut conversion = None;
    let mut format = None;
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        match (quote, byte) {
            (Some(mark), byte) if *byte == mark => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') if format.is_none() => quote = Some(*byte),
            (None, b'(' | b'[' | b'{') => depth += 1,
            (None, b'}') if depth == 0 => return Some((at, conversion, format)),
            (None, b')' | b']' | b'}') => depth = depth.saturating_sub(1),
            (None, b'!') if depth == 0 && format.is_none() && bytes.get(at + 1) != Some(&b'=') => conversion = Some(at),
            (None, b':') if depth == 0 && format.is_none() => format = Some(at),
            _ => {}
        }
        at += 1;
    }
    None
}

fn gathered(kind: Gathered, element: Expr, value: Option<Expr>, clauses: Vec<Clause>) -> Expr {
    Expr::Gather { kind, element: Box::new(element), value: value.map(Box::new), clauses }
}

fn is_target(value: &Expr) -> bool {
    match value {
        Expr::Name(_) | Expr::Attribute(..) | Expr::Index(..) => true,
        Expr::Spread(value) => is_target(value),
        Expr::Tuple(values) | Expr::List(values) => values.iter().all(is_target),
        _ => false,
    }
}
