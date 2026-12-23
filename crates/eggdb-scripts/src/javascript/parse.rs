//! Reads JavaScript into the machine's syntax tree.

use super::lex::{Lexed, Token, tokens};
use crate::ScriptError;
use crate::machine::tree::{
    Argument, Binary, CatchClause, ClassDef, Declared, Expr, FunctionDef, Logic, MapItem, Member, Name, Parameter, ParameterKind, Part,
    Stmt, StmtKind, Unary,
};
use std::rc::Rc;

type Result<T> = std::result::Result<T, ScriptError>;

const MOST_NESTING: usize = 150;
const NO_ASYNC: &str = "async functions are not available: a database function runs to its end in one piece";

const RESERVED: [&str; 37] = [
    "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do", "else", "enum", "export", "extends",
    "false", "finally", "for", "function", "if", "import", "in", "instanceof", "new", "null", "return", "super", "switch", "this", "throw",
    "true", "try", "typeof", "var", "void", "while", "with", "yield",
];

struct Parser {
    tokens: Vec<Lexed>,
    at: usize,
    nesting: usize,
    allows_in: bool,
}

/// The statements of a function's body.
pub(super) fn body(source: &str) -> Result<Vec<Stmt>> {
    let mut parser = Parser { tokens: tokens(source, 1)?, at: 0, nesting: 0, allows_in: true };
    let mut statements = Vec::new();
    while *parser.peek() != Token::End {
        statements.push(parser.statement()?);
    }
    Ok(statements)
}

fn binary_of(token: &Token) -> Option<(u8, Binary)> {
    Some(match token {
        Token::Mark(mark) => match *mark {
            "|" => (4, Binary::BitOr),
            "^" => (5, Binary::BitXor),
            "&" => (6, Binary::BitAnd),
            "==" => (7, Binary::Equal),
            "!=" => (7, Binary::NotEqual),
            "===" => (7, Binary::StrictEqual),
            "!==" => (7, Binary::StrictNotEqual),
            "<" => (8, Binary::Less),
            "<=" => (8, Binary::LessOrEqual),
            ">" => (8, Binary::Greater),
            ">=" => (8, Binary::GreaterOrEqual),
            "<<" => (9, Binary::ShiftLeft),
            ">>" => (9, Binary::ShiftRight),
            ">>>" => (9, Binary::ShiftRightUnsigned),
            "+" => (10, Binary::Add),
            "-" => (10, Binary::Subtract),
            "*" => (11, Binary::Multiply),
            "/" => (11, Binary::Divide),
            "%" => (11, Binary::Remainder),
            _ => return None,
        },
        Token::Name(name) => match &**name {
            "in" => (8, Binary::In),
            "instanceof" => (8, Binary::InstanceOf),
            _ => return None,
        },
        _ => return None,
    })
}

fn logic_of(token: &Token) -> Option<(u8, Logic)> {
    match token {
        Token::Mark("??") => Some((1, Logic::Default)),
        Token::Mark("||") => Some((2, Logic::Or)),
        Token::Mark("&&") => Some((3, Logic::And)),
        _ => None,
    }
}

fn shown(token: &Token) -> String {
    match token {
        Token::Name(name) => format!("Unexpected token '{name}'"),
        Token::Number(_) | Token::BigInt(_) => "Unexpected number".to_owned(),
        Token::Text(_) => "Unexpected string".to_owned(),
        Token::Template(..) => "Unexpected template string".to_owned(),
        Token::Pattern(..) => "Unexpected regular expression".to_owned(),
        Token::Mark(mark) => format!("Unexpected token '{mark}'"),
        Token::End => "Unexpected end of input".to_owned(),
    }
}

impl Parser {
    fn peek(&self) -> &Token {
        self.peek_at(0)
    }

    fn peek_at(&self, ahead: usize) -> &Token {
        self.tokens.get(self.at + ahead).map_or(&Token::End, |lexed| &lexed.token)
    }

    fn line(&self) -> u32 {
        self.tokens.get(self.at).or(self.tokens.last()).map_or(1, |lexed| lexed.line)
    }

    fn follows_newline(&self, ahead: usize) -> bool {
        self.tokens.get(self.at + ahead).is_some_and(|lexed| lexed.follows_newline)
    }

    fn next(&mut self) -> Token {
        let token = self.peek().clone();
        self.at += 1;
        token
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T> {
        Err(ScriptError::syntax(self.line(), format!("SyntaxError: {}", message.into())))
    }

    fn unexpected<T>(&self) -> Result<T> {
        self.error(shown(self.peek()))
    }

    fn is(&self, mark: &str) -> bool {
        matches!(self.peek(), Token::Mark(known) if *known == mark)
    }

    fn is_word(&self, word: &str) -> bool {
        self.is_word_at(0, word)
    }

    fn is_word_at(&self, ahead: usize, word: &str) -> bool {
        matches!(self.peek_at(ahead), Token::Name(name) if &**name == word)
    }

    fn take(&mut self, mark: &str) -> bool {
        let found = self.is(mark);
        self.at += usize::from(found);
        found
    }

    fn take_word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        self.at += usize::from(found);
        found
    }

    fn expect(&mut self, mark: &str) -> Result<()> {
        if self.take(mark) { Ok(()) } else { self.unexpected() }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.take_word(word) { Ok(()) } else { self.unexpected() }
    }

    fn semicolon(&mut self) -> Result<()> {
        if self.take(";") || self.is("}") || *self.peek() == Token::End || self.follows_newline(0) { Ok(()) } else { self.unexpected() }
    }

    fn name(&mut self) -> Result<Name> {
        match self.peek() {
            Token::Name(name) if !RESERVED.contains(&&**name) && !name.starts_with('#') => {
                let name = Rc::clone(name);
                self.at += 1;
                Ok(name)
            }
            _ => self.unexpected(),
        }
    }

    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.nesting >= MOST_NESTING {
            return self.error("the function is nested too deeply");
        }
        self.nesting += 1;
        let result = read(self);
        self.nesting -= 1;
        result
    }

    /// Reads with `in` as an operator again, inside brackets.
    fn bracketed<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = std::mem::replace(&mut self.allows_in, true);
        let result = read(self);
        self.allows_in = before;
        result
    }

    fn block(&mut self) -> Result<Vec<Stmt>> {
        self.expect("{")?;
        let mut statements = Vec::new();
        while !self.take("}") {
            if *self.peek() == Token::End {
                return self.unexpected();
            }
            statements.push(self.statement()?);
        }
        Ok(statements)
    }

    fn statement(&mut self) -> Result<Stmt> {
        self.nested(|parser| parser.labelled(None))
    }

    /// The one statement after `if`, `for` and the like, as a block.
    fn inner(&mut self) -> Result<Vec<Stmt>> {
        Ok(vec![self.statement()?])
    }

    fn labelled(&mut self, label: Option<Name>) -> Result<Stmt> {
        let line = self.line();
        let kind = self.statement_kind(label)?;
        Ok(Stmt { line, kind })
    }

    fn statement_kind(&mut self, label: Option<Name>) -> Result<StmtKind> {
        if self.is("{") {
            return Ok(StmtKind::Block(self.block()?, label));
        }
        if self.take(";") {
            return Ok(StmtKind::Pass);
        }
        let word = match self.peek() {
            Token::Name(name) => Rc::clone(name),
            _ => return self.expression_statement(),
        };
        match &*word {
            "var" | "const" | "let" => {
                let is_name = &*word == "let" && !matches!(self.peek_at(1), Token::Name(_) | Token::Mark("[" | "{"));
                if is_name {
                    return self.expression_statement();
                }
                let declaration = self.declaration()?;
                self.semicolon()?;
                Ok(declaration)
            }
            "function" => {
                self.at += 1;
                let function = self.function(None)?;
                if function.name.is_empty() {
                    return self.error("Function statements require a function name");
                }
                Ok(StmtKind::Function(Rc::new(function)))
            }
            "async" if self.is_word_at(1, "function") && !self.follows_newline(1) => self.error(NO_ASYNC),
            "class" => {
                self.at += 1;
                let class = self.class()?;
                if class.name.is_empty() { self.unexpected() } else { Ok(StmtKind::Class(Rc::new(class))) }
            }
            "if" => {
                self.at += 1;
                let test = self.condition()?;
                let then = self.inner()?;
                let otherwise = if self.take_word("else") { self.inner()? } else { Vec::new() };
                Ok(StmtKind::If(test, then, otherwise))
            }
            "while" => {
                self.at += 1;
                let test = self.condition()?;
                Ok(StmtKind::While { test, body: self.inner()?, otherwise: Vec::new(), label })
            }
            "do" => {
                self.at += 1;
                let body = self.inner()?;
                self.expect_word("while")?;
                let test = self.condition()?;
                self.take(";");
                Ok(StmtKind::DoWhile { body, test, label })
            }
            "for" => {
                self.at += 1;
                self.for_loop(label)
            }
            "switch" => {
                self.at += 1;
                self.switch()
            }
            "break" | "continue" => {
                self.at += 1;
                let has_label = !self.follows_newline(0) && matches!(self.peek(), Token::Name(_));
                let target = if has_label { Some(self.name()?) } else { None };
                self.semicolon()?;
                Ok(if &*word == "break" { StmtKind::Break(target) } else { StmtKind::Continue(target) })
            }
            "return" => {
                self.at += 1;
                let is_bare = self.is(";") || self.is("}") || *self.peek() == Token::End || self.follows_newline(0);
                let value = if is_bare { None } else { Some(self.expression()?) };
                self.semicolon()?;
                Ok(StmtKind::Return(value))
            }
            "throw" => {
                self.at += 1;
                if self.follows_newline(0) {
                    return self.error("Illegal newline after throw");
                }
                let value = self.expression()?;
                self.semicolon()?;
                Ok(StmtKind::Throw(Some(value)))
            }
            "try" => {
                self.at += 1;
                self.guarded()
            }
            "debugger" => {
                self.at += 1;
                self.semicolon()?;
                Ok(StmtKind::Pass)
            }
            "import" | "export" => self.error("a database function has no modules to import or export"),
            _ if *self.peek_at(1) == Token::Mark(":") => {
                let label = self.name()?;
                self.at += 1;
                self.nested(|parser| parser.statement_kind(Some(label)))
            }
            _ => self.expression_statement(),
        }
    }

    fn expression_statement(&mut self) -> Result<StmtKind> {
        let value = self.expression()?;
        self.semicolon()?;
        Ok(StmtKind::Expr(value))
    }

    fn condition(&mut self) -> Result<Expr> {
        self.expect("(")?;
        let test = self.bracketed(Self::expression)?;
        self.expect(")")?;
        Ok(test)
    }

    fn declared(&mut self) -> Result<Declared> {
        match self.next() {
            Token::Name(name) if &*name == "var" => Ok(Declared::Var),
            Token::Name(name) if &*name == "let" => Ok(Declared::Let),
            Token::Name(name) if &*name == "const" => Ok(Declared::Const),
            _ => self.unexpected(),
        }
    }

    fn declaration(&mut self) -> Result<StmtKind> {
        let declared = self.declared()?;
        let first = self.binding()?;
        self.declarators(declared, first)
    }

    fn declarators(&mut self, declared: Declared, first: Expr) -> Result<StmtKind> {
        let mut targets = Vec::new();
        let mut target = first;
        loop {
            let value = if self.take("=") { Some(self.assignment()?) } else { None };
            if value.is_none() && (declared == Declared::Const || !matches!(target, Expr::Name(_))) {
                return self.error("Missing initializer in declaration");
            }
            targets.push((target, value));
            if !self.take(",") {
                return Ok(StmtKind::Declare(declared, targets));
            }
            target = self.binding()?;
        }
    }

    fn for_loop(&mut self, label: Option<Name>) -> Result<StmtKind> {
        if self.is_word("await") {
            return self.error(NO_ASYNC);
        }
        self.expect("(")?;
        let line = self.line();
        let is_declaration = self.is_word("var")
            || self.is_word("const")
            || (self.is_word("let") && matches!(self.peek_at(1), Token::Name(_) | Token::Mark("[" | "{")) && !self.is_word_at(1, "of") && !self.is_word_at(1, "in"));
        let mut start = None;
        let mut each = None;
        self.allows_in = false;
        if is_declaration {
            let declared = self.declared()?;
            let target = self.binding()?;
            if self.is_word("of") || self.is_word("in") {
                each = Some((declared, target));
            } else {
                start = Some(self.declarators(declared, target)?);
            }
        } else if !self.is(";") {
            let value = self.expression()?;
            if self.is_word("of") || self.is_word("in") {
                each = Some((Declared::No, self.target(value)?));
            } else {
                start = Some(StmtKind::Expr(value));
            }
        }
        self.allows_in = true;
        if let Some((declared, target)) = each {
            let by_name = self.next() == Token::Name(Rc::from("in"));
            let iterable = if by_name { self.expression()? } else { self.assignment()? };
            self.expect(")")?;
            return Ok(StmtKind::Each { declared, target, iterable, by_name, body: self.inner()?, otherwise: Vec::new(), label });
        }
        self.expect(";")?;
        let test = if self.is(";") { None } else { Some(self.expression()?) };
        self.expect(";")?;
        let update = if self.is(")") { None } else { Some(self.expression()?) };
        self.expect(")")?;
        let start = start.map(|kind| Box::new(Stmt { line, kind }));
        Ok(StmtKind::For { start, test, update, body: self.inner()?, label })
    }

    fn switch(&mut self) -> Result<StmtKind> {
        let subject = self.condition()?;
        self.expect("{")?;
        let mut cases = Vec::new();
        while !self.take("}") {
            let test = if self.take_word("default") {
                None
            } else {
                self.expect_word("case")?;
                Some(self.expression()?)
            };
            self.expect(":")?;
            let mut body = Vec::new();
            while !(self.is("}") || self.is_word("case") || self.is_word("default")) {
                if *self.peek() == Token::End {
                    return self.unexpected();
                }
                body.push(self.statement()?);
            }
            cases.push((test, body));
        }
        Ok(StmtKind::Switch(subject, cases))
    }

    fn guarded(&mut self) -> Result<StmtKind> {
        let body = self.block()?;
        let mut catches = Vec::new();
        if self.take_word("catch") {
            let target = if self.take("(") {
                let target = self.binding()?;
                self.expect(")")?;
                Some(target)
            } else {
                None
            };
            catches.push(CatchClause { types: None, target, body: self.block()? });
        }
        let has_finally = self.take_word("finally");
        let mut finally = if has_finally { self.block()? } else { Vec::new() };
        if catches.is_empty() && !has_finally {
            return self.error("Missing catch or finally after try");
        }
        if has_finally && finally.is_empty() {
            finally.push(Stmt { line: self.line(), kind: StmtKind::Pass });
        }
        Ok(StmtKind::Try { body, catches, otherwise: Vec::new(), finally })
    }

    /// A name, or a pattern that takes a value apart.
    fn binding(&mut self) -> Result<Expr> {
        self.nested(|parser| {
            if parser.take("[") {
                let mut targets = Vec::new();
                while !parser.take("]") {
                    if parser.take(",") {
                        targets.push(Expr::Undefined);
                        continue;
                    }
                    if parser.take("...") {
                        targets.push(Expr::Spread(Box::new(parser.binding()?)));
                    } else {
                        targets.push(parser.defaulted_binding()?);
                    }
                    if !parser.is("]") {
                        parser.expect(",")?;
                    }
                }
                return Ok(Expr::List(targets));
            }
            if parser.take("{") {
                let mut items = Vec::new();
                while !parser.take("}") {
                    if parser.take("...") {
                        items.push(MapItem::Spread(parser.binding()?));
                    } else {
                        let shorthand = match parser.peek() {
                            Token::Name(name) if *parser.peek_at(1) != Token::Mark(":") => Some(Rc::clone(name)),
                            _ => None,
                        };
                        if let Some(name) = shorthand {
                            items.push(MapItem::Entry(Expr::Text(name), parser.defaulted_binding()?));
                        } else {
                            let key = parser.property_key()?;
                            parser.expect(":")?;
                            items.push(MapItem::Entry(key, parser.defaulted_binding()?));
                        }
                    }
                    if !parser.is("}") {
                        parser.expect(",")?;
                    }
                }
                return Ok(Expr::Map(items));
            }
            parser.name().map(Expr::Name)
        })
    }

    fn defaulted_binding(&mut self) -> Result<Expr> {
        let target = self.binding()?;
        if self.take("=") {
            let default = self.bracketed(Self::assignment)?;
            return Ok(Expr::Defaulted(Box::new(target), Box::new(default)));
        }
        Ok(target)
    }

    /// An expression that was read before its `=` was seen, as what it assigns to.
    fn target(&self, value: Expr) -> Result<Expr> {
        Ok(match value {
            Expr::Name(_) | Expr::Attribute(_, _, false, _) | Expr::Index(_, _, false, _) | Expr::Undefined => value,
            Expr::Defaulted(target, default) => Expr::Defaulted(Box::new(self.target(*target)?), default),
            Expr::Assign(target, default) => Expr::Defaulted(target, default),
            Expr::Spread(rest) => Expr::Spread(Box::new(self.target(*rest)?)),
            Expr::List(values) => Expr::List(values.into_iter().map(|value| self.target(value)).collect::<Result<_>>()?),
            Expr::Map(items) => Expr::Map(
                items
                    .into_iter()
                    .map(|item| match item {
                        MapItem::Entry(key, value) => Ok(MapItem::Entry(key, self.target(value)?)),
                        MapItem::Spread(value) => Ok(MapItem::Spread(self.target(value)?)),
                        MapItem::Getter(..) => self.error("Invalid destructuring assignment target"),
                    })
                    .collect::<Result<_>>()?,
            ),
            _ => return self.error("Invalid left-hand side in assignment"),
        })
    }

    fn parameters(&mut self) -> Result<Vec<Parameter>> {
        self.expect("(")?;
        let mut parameters = Vec::new();
        while !self.take(")") {
            let is_rest = self.take("...");
            let target = self.binding()?;
            let default = if !is_rest && self.take("=") { Some(self.bracketed(Self::assignment)?) } else { None };
            let kind = if is_rest { ParameterKind::Rest } else { ParameterKind::Ordinary };
            parameters.push(Parameter { target, default, kind });
            if !self.is(")") {
                if is_rest {
                    return self.error("Rest parameter must be last formal parameter");
                }
                self.expect(",")?;
            }
        }
        Ok(parameters)
    }

    /// A function after its `function`, or a method called `method`.
    fn function(&mut self, method: Option<Name>) -> Result<FunctionDef> {
        let line = self.line();
        let is_method = method.is_some();
        let is_generator = !is_method && self.take("*");
        let name = match method {
            Some(name) => name,
            None if self.is("(") => Rc::from(""),
            None => self.name()?,
        };
        let parameters = self.bracketed(Self::parameters)?;
        let body = self.bracketed(Self::block)?;
        Ok(FunctionDef { name, parameters, body, is_generator, is_arrow: false, decorators: Vec::new(), line })
    }

    fn method(&mut self, name: Name, is_generator: bool) -> Result<Rc<FunctionDef>> {
        let function = self.function(Some(name))?;
        Ok(Rc::new(FunctionDef { is_generator, ..function }))
    }

    /// Whether the arrow of an arrow function follows the parentheses that open here.
    fn is_arrow_ahead(&self) -> bool {
        let mut open = 0usize;
        for (at, lexed) in self.tokens.iter().enumerate().skip(self.at) {
            match lexed.token {
                Token::Mark("(" | "[" | "{") => open += 1,
                Token::Mark(")" | "]" | "}") => {
                    open = open.saturating_sub(1);
                    if open == 0 {
                        return matches!(self.tokens.get(at + 1), Some(Lexed { token: Token::Mark("=>"), follows_newline: false, .. }));
                    }
                }
                Token::End => return false,
                _ => {}
            }
        }
        false
    }

    fn arrow(&mut self) -> Result<Expr> {
        let line = self.line();
        let parameters = if self.is("(") {
            self.bracketed(Self::parameters)?
        } else {
            vec![Parameter { target: Expr::Name(self.name()?), default: None, kind: ParameterKind::Ordinary }]
        };
        self.expect("=>")?;
        let body = if self.is("{") {
            self.bracketed(Self::block)?
        } else {
            let line = self.line();
            vec![Stmt { line, kind: StmtKind::Return(Some(self.assignment()?)) }]
        };
        let name = Rc::from("");
        Ok(Expr::Function(Rc::new(FunctionDef { name, parameters, body, is_generator: false, is_arrow: true, decorators: Vec::new(), line })))
    }

    fn property_key(&mut self) -> Result<Expr> {
        match self.next() {
            Token::Name(name) | Token::Text(name) => Ok(Expr::Text(name)),
            Token::Number(number) => Ok(Expr::Text(Rc::from(crate::text::number_text(number, false)))),
            Token::BigInt(number) => Ok(Expr::Text(Rc::from(number.to_string()))),
            Token::Mark("[") => {
                let key = self.bracketed(Self::assignment)?;
                self.expect("]")?;
                Ok(key)
            }
            _ => {
                self.at -= 1;
                self.unexpected()
            }
        }
    }

    /// The name a class member has, which must be known when the function is read.
    fn member_name(&mut self) -> Result<Name> {
        match self.property_key()? {
            Expr::Text(name) => Ok(name),
            Expr::Attribute(object, name, ..) if matches!(&*object, Expr::Name(object) if &**object == "Symbol") => Ok(Rc::from(format!("@@{name}"))),
            _ => self.error("a class member's computed name must be a string or one of Symbol's"),
        }
    }

    fn class(&mut self) -> Result<ClassDef> {
        let line = self.line();
        let name = if self.is("{") || self.is_word("extends") { Rc::from("") } else { self.name()? };
        let parent = if self.take_word("extends") { Some(self.postfix()?) } else { None };
        self.expect("{")?;
        let mut members = Vec::new();
        while !self.take("}") {
            if self.take(";") {
                continue;
            }
            let is_named = |parser: &Self| matches!(parser.peek_at(1), Token::Mark("(" | "=" | ";" | "}"));
            let is_static = self.is_word("static") && !is_named(self);
            if is_static {
                self.at += 1;
                if self.is("{") {
                    return self.error("a class's static block is not available: assign after the class");
                }
            }
            if self.is_word("async") && !is_named(self) {
                return self.error(NO_ASYNC);
            }
            let is_getter = self.is_word("get") && !is_named(self);
            let is_setter = self.is_word("set") && !is_named(self);
            self.at += usize::from(is_getter || is_setter);
            let is_generator = self.take("*");
            let name = self.member_name()?;
            if self.is("(") {
                let function = self.method(Rc::clone(&name), is_generator)?;
                let is_static_setter = is_static && is_setter;
                let name = if is_static_setter { Rc::from(format!("*set*{name}")) } else { name };
                members.push(Member::Method { name, function, is_static, is_getter, is_setter: is_setter && !is_static });
            } else {
                let value = if self.take("=") { Some(self.bracketed(Self::assignment)?) } else { None };
                self.semicolon()?;
                members.push(Member::Field { name, value, is_static });
            }
        }
        Ok(ClassDef { name, parent, decorators: Vec::new(), members, line })
    }

    fn expression(&mut self) -> Result<Expr> {
        let first = self.assignment()?;
        if !self.is(",") {
            return Ok(first);
        }
        let mut values = vec![first];
        while self.take(",") {
            values.push(self.assignment()?);
        }
        Ok(Expr::Sequence(values))
    }

    fn assignment(&mut self) -> Result<Expr> {
        self.nested(Self::assignment_here)
    }

    fn assignment_here(&mut self) -> Result<Expr> {
        let line = self.line();
        if self.is_word("async") && !self.follows_newline(1) {
            let is_function = self.is_word_at(1, "function")
                || (matches!(self.peek_at(1), Token::Name(_)) && *self.peek_at(2) == Token::Mark("=>"));
            if is_function {
                return self.error(NO_ASYNC);
            }
        }
        if self.is_word("yield") {
            self.at += 1;
            let is_delegating = !self.follows_newline(0) && self.take("*");
            let is_bare = self.follows_newline(0) || matches!(self.peek(), Token::Mark(")" | "]" | "}" | "," | ";" | ":") | Token::End);
            let value = if is_bare { None } else { Some(Box::new(self.assignment()?)) };
            return Ok(Expr::Yield(value, is_delegating));
        }
        let is_arrow = match self.peek() {
            Token::Name(_) => matches!(self.peek_at(1), Token::Mark("=>")) && !self.follows_newline(1),
            Token::Mark("(") => self.is_arrow_ahead(),
            _ => false,
        };
        if is_arrow {
            return self.arrow();
        }
        let left = self.choice()?;
        let Token::Mark(mark) = *self.peek() else {
            return Ok(left);
        };
        if mark == "=" {
            let target = self.target(left)?;
            self.at += 1;
            let value = self.assignment()?;
            return Ok(Expr::Assign(Box::new(target), Box::new(value)));
        }
        let logic = match mark {
            "&&=" => Some(Logic::And),
            "||=" => Some(Logic::Or),
            "??=" => Some(Logic::Default),
            _ => None,
        };
        let op = match mark {
            "+=" => Binary::Add,
            "-=" => Binary::Subtract,
            "*=" => Binary::Multiply,
            "/=" => Binary::Divide,
            "%=" => Binary::Remainder,
            "**=" => Binary::Power,
            "<<=" => Binary::ShiftLeft,
            ">>=" => Binary::ShiftRight,
            ">>>=" => Binary::ShiftRightUnsigned,
            "&=" => Binary::BitAnd,
            "|=" => Binary::BitOr,
            "^=" => Binary::BitXor,
            _ if logic.is_some() => Binary::Add,
            _ => return Ok(left),
        };
        if !matches!(left, Expr::Name(_) | Expr::Attribute(_, _, false, _) | Expr::Index(_, _, false, _)) {
            return self.error("Invalid left-hand side in assignment");
        }
        self.at += 1;
        let value = Box::new(self.assignment()?);
        Ok(match logic {
            Some(logic) => Expr::UpdateLogic(logic, Box::new(left), value),
            None => Expr::Update(op, Box::new(left), value, line),
        })
    }

    fn choice(&mut self) -> Result<Expr> {
        let test = self.operators(0)?;
        if !self.take("?") {
            return Ok(test);
        }
        let then = self.bracketed(Self::assignment)?;
        self.expect(":")?;
        let otherwise = self.assignment()?;
        Ok(Expr::Choice(Box::new((test, then, otherwise))))
    }

    fn operators(&mut self, least: u8) -> Result<Expr> {
        let mut left = self.power()?;
        loop {
            let line = self.line();
            if let Some((rank, logic)) = logic_of(self.peek()).filter(|(rank, _)| *rank > least) {
                self.at += 1;
                let right = self.nested(|parser| parser.operators(rank))?;
                left = Expr::Logic(logic, Box::new(left), Box::new(right));
            } else if let Some((rank, op)) = binary_of(self.peek()).filter(|(rank, op)| *rank > least && (self.allows_in || *op != Binary::In)) {
                self.at += 1;
                let right = self.nested(|parser| parser.operators(rank))?;
                left = Expr::Binary(op, Box::new(left), Box::new(right), line);
            } else {
                return Ok(left);
            }
        }
    }

    fn power(&mut self) -> Result<Expr> {
        let line = self.line();
        let left = self.unary()?;
        if !self.is("**") {
            return Ok(left);
        }
        if matches!(left, Expr::Unary(..)) {
            return self.error("Unary operator used immediately before exponentiation expression. Parenthesis must be used to disambiguate operator precedence");
        }
        self.at += 1;
        let right = self.nested(Self::power)?;
        Ok(Expr::Binary(Binary::Power, Box::new(left), Box::new(right), line))
    }

    fn unary(&mut self) -> Result<Expr> {
        let line = self.line();
        let op = match self.peek() {
            Token::Mark("!") => Unary::Not,
            Token::Mark("-") => Unary::Negate,
            Token::Mark("+") => Unary::Plus,
            Token::Mark("~") => Unary::Invert,
            Token::Name(name) if &**name == "typeof" => Unary::TypeOf,
            Token::Name(name) if &**name == "void" => Unary::Void,
            Token::Name(name) if &**name == "delete" => {
                self.at += 1;
                let target = self.nested(Self::unary)?;
                return Ok(Expr::Delete(Box::new(target)));
            }
            Token::Mark(mark @ ("++" | "--")) => {
                let by = if *mark == "++" { 1 } else { -1 };
                self.at += 1;
                let target = self.nested(Self::unary)?;
                return self.step(by, true, target, line);
            }
            _ => {
                let value = self.postfix()?;
                let by = match self.peek() {
                    Token::Mark("++") => 1,
                    Token::Mark("--") => -1,
                    _ => return Ok(value),
                };
                if self.follows_newline(0) {
                    return Ok(value);
                }
                self.at += 1;
                return self.step(by, false, value, line);
            }
        };
        self.at += 1;
        let value = self.nested(Self::unary)?;
        Ok(match (op, value) {
            (Unary::Negate, Expr::Float(number)) => Expr::Float(-number),
            (op, value) => Expr::Unary(op, Box::new(value)),
        })
    }

    fn step(&self, by: i8, is_prefix: bool, target: Expr, line: u32) -> Result<Expr> {
        match target {
            Expr::Name(_) | Expr::Attribute(_, _, false, _) | Expr::Index(_, _, false, _) => Ok(Expr::Step(by, is_prefix, Box::new(target), line)),
            _ => self.error("Invalid left-hand side expression in update operation"),
        }
    }

    fn arguments(&mut self) -> Result<Vec<Argument>> {
        self.expect("(")?;
        self.bracketed(|parser| {
            let mut arguments = Vec::new();
            while !parser.take(")") {
                arguments.push(if parser.take("...") { Argument::Spread(parser.assignment()?) } else { Argument::Value(parser.assignment()?) });
                if !parser.is(")") {
                    parser.expect(",")?;
                }
            }
            Ok(arguments)
        })
    }

    fn postfix(&mut self) -> Result<Expr> {
        let mut value = self.primary()?;
        let mut is_chain = false;
        loop {
            let line = self.line();
            let is_link = self.take("?.");
            is_chain |= is_link;
            if self.is("(") {
                let arguments = self.arguments()?;
                value = Expr::Call(Box::new(value), arguments, is_link, line);
            } else if self.take("[") {
                let key = self.bracketed(Self::expression)?;
                self.expect("]")?;
                value = Expr::Index(Box::new(value), Box::new(key), is_link, line);
            } else if is_link || self.take(".") {
                let Token::Name(name) = self.next() else {
                    self.at -= 1;
                    return self.unexpected();
                };
                value = Expr::Attribute(Box::new(value), name, is_link, line);
            } else if let Token::Template(texts, sources) = self.peek().clone() {
                self.at += 1;
                value = self.tagged(value, &texts, &sources, line)?;
            } else {
                return Ok(if is_chain { Expr::Chain(Box::new(value)) } else { value });
            }
        }
    }

    fn embedded(&mut self, source: &str, line: u32) -> Result<Expr> {
        self.nested(|parser| {
            let mut inner = Parser { tokens: tokens(source, line)?, at: 0, nesting: parser.nesting, allows_in: true };
            let value = inner.expression()?;
            if *inner.peek() == Token::End { Ok(value) } else { inner.unexpected() }
        })
    }

    fn joined(&mut self, texts: Vec<Name>, sources: &[(String, u32)]) -> Result<Expr> {
        let mut parts = Vec::new();
        for (at, text) in texts.into_iter().enumerate() {
            if !text.is_empty() {
                parts.push(Part::Text(text));
            }
            if let Some((source, line)) = sources.get(at) {
                parts.push(Part::Value { value: self.embedded(source, *line)?, conversion: None, format: None });
            }
        }
        Ok(Expr::Joined(parts))
    }

    fn tagged(&mut self, tag: Expr, texts: &[(Name, Name)], sources: &[(String, u32)], line: u32) -> Result<Expr> {
        let is_raw = matches!(&tag, Expr::Attribute(object, name, ..) if &**name == "raw" && matches!(&**object, Expr::Name(object) if &**object == "String"));
        if is_raw {
            return self.joined(texts.iter().map(|(_, raw)| Rc::clone(raw)).collect(), sources);
        }
        let mut arguments = vec![Argument::Value(Expr::List(texts.iter().map(|(cooked, _)| Expr::Text(Rc::clone(cooked))).collect()))];
        for (source, line) in sources {
            arguments.push(Argument::Value(self.embedded(source, *line)?));
        }
        Ok(Expr::Call(Box::new(tag), arguments, false, line))
    }

    fn primary(&mut self) -> Result<Expr> {
        let line = self.line();
        Ok(match self.next() {
            Token::Number(number) => Expr::Float(number),
            Token::BigInt(number) => Expr::Integer(number),
            Token::Text(text) => Expr::Text(text),
            Token::Template(texts, sources) => self.joined(texts.into_iter().map(|(cooked, _)| cooked).collect(), &sources)?,
            Token::Pattern(source, flags) => Expr::Pattern(source, flags),
            Token::Mark("(") => {
                let value = self.bracketed(Self::expression)?;
                self.expect(")")?;
                match value {
                    Expr::Chain(_) | Expr::Assign(..) | Expr::List(_) | Expr::Map(_) | Expr::Unary(..) => Expr::Sequence(vec![value]),
                    value => value,
                }
            }
            Token::Mark("[") => self.bracketed(Self::list)?,
            Token::Mark("{") => self.bracketed(Self::map)?,
            Token::Name(name) => match &*name {
                "null" => Expr::Null,
                "true" => Expr::Boolean(true),
                "false" => Expr::Boolean(false),
                "this" => Expr::This,
                "super" => Expr::Super,
                "function" => Expr::Function(Rc::new(self.function(None)?)),
                "class" => Expr::Class(Rc::new(self.class()?)),
                "new" => {
                    if self.is(".") {
                        return self.error("new.target is not available");
                    }
                    let callee = self.nested(Self::constructor)?;
                    let arguments = if self.is("(") { self.arguments()? } else { Vec::new() };
                    Expr::New(Box::new(callee), arguments, line)
                }
                name if name.starts_with('#') && self.is_word("in") => Expr::Text(Rc::from(name)),
                name if RESERVED.contains(&name) || name.starts_with('#') => {
                    self.at -= 1;
                    return self.unexpected();
                }
                _ => Expr::Name(name),
            },
            _ => {
                self.at -= 1;
                return self.unexpected();
            }
        })
    }

    /// What `new` calls: names, attributes and indexes, up to the arguments.
    fn constructor(&mut self) -> Result<Expr> {
        let mut value = self.primary()?;
        loop {
            let line = self.line();
            if self.take(".") {
                let Token::Name(name) = self.next() else {
                    self.at -= 1;
                    return self.unexpected();
                };
                value = Expr::Attribute(Box::new(value), name, false, line);
            } else if self.take("[") {
                let key = self.bracketed(Self::expression)?;
                self.expect("]")?;
                value = Expr::Index(Box::new(value), Box::new(key), false, line);
            } else {
                return Ok(value);
            }
        }
    }

    fn list(&mut self) -> Result<Expr> {
        let mut values = Vec::new();
        while !self.take("]") {
            if self.take(",") {
                values.push(Expr::Undefined);
                continue;
            }
            values.push(if self.take("...") { Expr::Spread(Box::new(self.assignment()?)) } else { self.assignment()? });
            if !self.is("]") {
                self.expect(",")?;
            }
        }
        Ok(Expr::List(values))
    }

    fn map(&mut self) -> Result<Expr> {
        let mut items = Vec::new();
        while !self.take("}") {
            items.push(self.map_item()?);
            if !self.is("}") {
                self.expect(",")?;
            }
        }
        Ok(Expr::Map(items))
    }

    fn map_item(&mut self) -> Result<MapItem> {
        if self.take("...") {
            return Ok(MapItem::Spread(self.assignment()?));
        }
        let is_plain = matches!(self.peek_at(1), Token::Mark("," | ":" | "(" | "}" | "="));
        if self.is_word("async") && !is_plain {
            return self.error(NO_ASYNC);
        }
        let (is_getter, is_setter) = (self.is_word("get") && !is_plain, self.is_word("set") && !is_plain);
        if is_getter || is_setter {
            self.at += 1;
            let name = self.member_name()?;
            let function = self.method(Rc::from(""), false)?;
            return Ok(if is_getter {
                MapItem::Getter(name, function)
            } else {
                MapItem::Entry(Expr::Text(Rc::from(format!("*set*{name}"))), Expr::Function(function))
            });
        }
        let is_generator = self.take("*");
        if let Token::Name(name) = self.peek().clone()
            && matches!(self.peek_at(1), Token::Mark("," | "}" | "="))
        {
            let value = Expr::Name(self.name()?);
            if self.take("=") {
                let default = self.assignment()?;
                return Ok(MapItem::Entry(Expr::Text(name), Expr::Defaulted(Box::new(value), Box::new(default))));
            }
            return Ok(MapItem::Entry(Expr::Text(name), value));
        }
        let key = self.property_key()?;
        if self.is("(") {
            let function = self.method(Rc::from(""), is_generator)?;
            return Ok(MapItem::Entry(key, Expr::Function(function)));
        }
        self.expect(":")?;
        Ok(MapItem::Entry(key, self.assignment()?))
    }
}
