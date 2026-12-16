use super::Parser;
use crate::ast::{Name, Statement};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::pg_objects::{AccessMethodKind, ObjectCommand};
use crate::user_aggregates::AggregateDefinition;

const AGGREGATE_OPTIONS: [&str; 22] = [
    "sfunc",
    "stype",
    "sspace",
    "finalfunc",
    "finalfunc_extra",
    "finalfunc_modify",
    "combinefunc",
    "serialfunc",
    "deserialfunc",
    "initcond",
    "msfunc",
    "minvfunc",
    "mstype",
    "msspace",
    "mfinalfunc",
    "mfinalfunc_extra",
    "mfinalfunc_modify",
    "minitcond",
    "sortop",
    "parallel",
    "hypothetical",
    "basetype",
];

impl Parser<'_> {
    fn object_word_at(&self, mut at: usize) -> Option<&'static str> {
        if self.is_word_at(at, "or") && self.is_word_at(at + 1, "replace") {
            at += 2;
        }
        if self.is_word_at(at, "trusted") {
            at += 1;
        }
        if self.is_word_at(at, "procedural") {
            at += 1;
        }
        ["aggregate", "tablespace", "language", "transform"]
            .into_iter()
            .find(|word| self.is_word_at(at, word))
            .or_else(|| (self.is_word_at(at, "access") && self.is_word_at(at + 1, "method")).then_some("access"))
    }

    pub(super) fn at_pg_object(&self) -> bool {
        self.postgresql() && self.object_word_at(1).is_some()
    }

    fn object_name(&mut self) -> SqlResult<Name> {
        let mut name = self.name()?;
        while self.take(&TokenKind::Dot) {
            let part = self.name()?;
            name.text = format!("{}.{}", name.text, part.text);
        }
        Ok(name)
    }

    fn quoted_text(&mut self) -> SqlResult<String> {
        match self.peek_kind() {
            TokenKind::String(text) => {
                let text = text.as_ref().to_owned();
                self.at += 1;
                Ok(text)
            }
            _ => Err(self.unexpected()),
        }
    }

    fn option_value(&mut self) -> SqlResult<String> {
        let start = self.peek().start;
        match self.peek_kind() {
            TokenKind::String(text) => {
                let text = text.as_ref().to_owned();
                self.at += 1;
                return Ok(text);
            }
            TokenKind::Integer(text) | TokenKind::Decimal(text) => {
                let text = (*text).to_owned();
                self.at += 1;
                return Ok(text);
            }
            _ => {}
        }
        if matches!(self.peek_kind(), TokenKind::Operator(_)) {
            let TokenKind::Operator(symbol) = self.peek_kind() else {
                return Err(self.unexpected());
            };
            let symbol = (*symbol).to_owned();
            self.at += 1;
            return Ok(symbol);
        }
        let mut depth = 0usize;
        while !self.at_end() {
            match self.peek_kind() {
                TokenKind::Comma | TokenKind::RightParen if depth == 0 => break,
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Ok(self.slice(start, self.previous_end()).trim().to_lowercase())
    }

    fn aggregate_arguments(&mut self) -> SqlResult<(Vec<String>, usize)> {
        self.expect(&TokenKind::LeftParen)?;
        if self.take_operator("*") {
            self.expect(&TokenKind::RightParen)?;
            return Ok((Vec::new(), 0));
        }
        let mut arguments = Vec::new();
        let mut direct = 0;
        if self.take(&TokenKind::RightParen) {
            return Ok((arguments, direct));
        }
        loop {
            if self.is_word("order") && self.is_word_at(1, "by") {
                self.at += 2;
                direct = arguments.len();
            }
            let _ = self.take_word("in") || self.take_word("variadic");
            let start = self.peek().start;
            let mut depth = 0usize;
            while !self.at_end() {
                match self.peek_kind() {
                    TokenKind::Comma | TokenKind::RightParen if depth == 0 => break,
                    TokenKind::Word(word) if depth == 0 && word.as_ref() == "order" && self.is_word_at(1, "by") => break,
                    TokenKind::LeftParen => depth += 1,
                    TokenKind::RightParen => depth -= 1,
                    _ => {}
                }
                self.at += 1;
            }
            arguments.push(self.slice(start, self.previous_end()).trim().to_lowercase());
            if self.take(&TokenKind::Comma) {
                continue;
            }
            if self.is_word("order") {
                continue;
            }
            break;
        }
        self.expect(&TokenKind::RightParen)?;
        Ok((arguments, direct))
    }

    fn create_aggregate(&mut self, or_replace: bool) -> SqlResult<Statement> {
        self.expect_word("aggregate")?;
        let name = self.object_name()?;
        let old_style = self.peek_kind() == &TokenKind::LeftParen
            && matches!(self.peek_kind_at(1), TokenKind::Word(word) if AGGREGATE_OPTIONS.contains(&word.as_ref()))
            && matches!(self.peek_kind_at(2), TokenKind::Operator("="));
        let (mut argument_types, direct_arguments) = if old_style {
            (Vec::new(), 0)
        } else {
            self.aggregate_arguments()?
        };
        self.expect(&TokenKind::LeftParen)?;
        let mut options = Vec::new();
        loop {
            let option = self.label()?.to_lowercase();
            if !AGGREGATE_OPTIONS.contains(&option.as_str()) {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("aggregate attribute \"{option}\" not recognized"),
                )
                .at(self.previous_start()));
            }
            let value = if self.take_operator("=") { self.option_value()? } else { String::new() };
            if option == "basetype" {
                if value != "\"any\"" && value != "any" {
                    argument_types = vec![value];
                }
            } else {
                options.push((option, value));
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(Statement::PgObject(ObjectCommand::CreateAggregate {
            definition: AggregateDefinition {
                name: name.text,
                argument_types,
                direct_arguments,
                options,
            },
            or_replace,
        }))
    }

    pub(super) fn create_pg_object(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let or_replace = self.take_word("or");
        if or_replace {
            self.expect_word("replace")?;
        }
        let _ = self.take_word("trusted");
        let _ = self.take_word("procedural");
        if self.is_word("aggregate") {
            return self.create_aggregate(or_replace);
        }
        if self.take_word("tablespace") {
            let name = self.name()?;
            let owner = if self.take_word("owner") { Some(self.label()?) } else { None };
            self.expect_word("location")?;
            let location = self.quoted_text()?;
            if self.take_word("with") {
                self.skip_parenthesized()?;
            }
            return Ok(Statement::PgObject(ObjectCommand::CreateTablespace { name, owner, location }));
        }
        if self.take_word("language") {
            let name = self.name()?;
            while !self.at_end() && !matches!(self.peek_kind(), TokenKind::Semicolon) {
                self.at += 1;
            }
            return Ok(Statement::PgObject(ObjectCommand::CreateLanguage { name, or_replace }));
        }
        if self.take_word("transform") {
            self.expect_word("for")?;
            let type_name = self.transform_type()?;
            self.expect_word("language")?;
            let language = self.label()?.to_lowercase();
            self.expect(&TokenKind::LeftParen)?;
            let mut from_sql = None;
            let mut to_sql = None;
            loop {
                let from = if self.take_word("from") {
                    true
                } else {
                    self.expect_word("to")?;
                    false
                };
                self.expect_word("sql")?;
                self.expect_word("with")?;
                self.expect_word("function")?;
                let start = self.peek().start;
                self.object_name()?;
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_parenthesized()?;
                }
                let function = self.slice(start, self.previous_end()).trim().to_owned();
                if from {
                    from_sql = Some(function);
                } else {
                    to_sql = Some(function);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
            return Ok(Statement::PgObject(ObjectCommand::CreateTransform {
                type_name,
                language,
                from_sql,
                to_sql,
                or_replace,
            }));
        }
        self.expect_word("access")?;
        self.expect_word("method")?;
        let name = self.name()?;
        self.expect_word("type")?;
        let kind = if self.take_word("table") {
            AccessMethodKind::Table
        } else {
            self.expect_word("index")?;
            AccessMethodKind::Index
        };
        self.expect_word("handler")?;
        let handler = self.object_name()?.text;
        Ok(Statement::PgObject(ObjectCommand::CreateAccessMethod { name, kind, handler }))
    }

    fn transform_type(&mut self) -> SqlResult<String> {
        let start = self.peek().start;
        while !self.at_end() && !self.is_word("language") {
            self.at += 1;
        }
        Ok(self.slice(start, self.previous_end()).trim().to_lowercase())
    }

    fn skip_parenthesized(&mut self) -> SqlResult<()> {
        self.expect(&TokenKind::LeftParen)?;
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek_kind() {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                _ if self.at_end() => return Err(self.unexpected()),
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    pub(super) fn drop_pg_object(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let _ = self.take_word("procedural");
        if self.take_word("aggregate") {
            let if_exists = self.if_exists()?;
            let mut aggregates = Vec::new();
            loop {
                let name = self.object_name()?;
                let arguments = if self.peek_kind() == &TokenKind::LeftParen {
                    Some(self.aggregate_arguments()?.0.len())
                } else {
                    None
                };
                aggregates.push((name, arguments));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropAggregate { aggregates, if_exists }));
        }
        if self.take_word("tablespace") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            return Ok(Statement::PgObject(ObjectCommand::DropTablespace { name, if_exists }));
        }
        if self.take_word("language") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropLanguage { name, if_exists }));
        }
        if self.take_word("transform") {
            let if_exists = self.if_exists()?;
            self.expect_word("for")?;
            let type_name = self.transform_type()?;
            self.expect_word("language")?;
            let language = self.label()?.to_lowercase();
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropTransform {
                type_name,
                language,
                if_exists,
            }));
        }
        self.expect_word("access")?;
        self.expect_word("method")?;
        let if_exists = self.if_exists()?;
        let name = self.name()?;
        let _ = self.take_word("cascade") || self.take_word("restrict");
        Ok(Statement::PgObject(ObjectCommand::DropAccessMethod { name, if_exists }))
    }

    pub(super) fn alter_tablespace(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let name = self.name()?;
        if self.take_word("rename") {
            self.expect_word("to")?;
            let rename_to = Some(self.name()?.text);
            return Ok(Statement::PgObject(ObjectCommand::AlterTablespace { name, rename_to, owner: None }));
        }
        if self.take_word("owner") {
            self.expect_word("to")?;
            let owner = Some(self.label()?);
            return Ok(Statement::PgObject(ObjectCommand::AlterTablespace { name, rename_to: None, owner }));
        }
        if self.take_word("set") || self.take_word("reset") {
            self.skip_parenthesized()?;
            return Ok(Statement::PgObject(ObjectCommand::AlterTablespace { name, rename_to: None, owner: None }));
        }
        Err(self.unexpected())
    }

    pub(super) fn security_label(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let provider = if self.take_word("for") { Some(self.label()?.to_lowercase()) } else { None };
        self.expect_word("on")?;
        let mut object_kind = self.label()?.to_lowercase();
        for second in ["view", "table", "wrapper", "method", "object", "trigger", "subscription"] {
            if self.take_word(second) {
                object_kind = format!("{object_kind} {second}");
            }
        }
        let start = self.peek().start;
        while !self.at_end() && !self.is_word("is") {
            self.at += 1;
        }
        let object_name = self.slice(start, self.previous_end()).trim().to_owned();
        self.expect_word("is")?;
        let label = if self.take_word("null") { None } else { Some(self.quoted_text()?) };
        Ok(Statement::PgObject(ObjectCommand::SecurityLabel {
            provider,
            object_kind,
            object_name,
            label,
        }))
    }
}
