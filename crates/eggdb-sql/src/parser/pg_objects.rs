use super::Parser;
use crate::ast::{Name, Statement};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::pg_objects::{AccessMethodKind, CastContext, CastMethod, ObjectCommand, RuleEvent};
use crate::user_aggregates::AggregateDefinition;

type OperatorClassItems = (Vec<(u16, String)>, Vec<(u16, String)>);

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
        if self.is_word_at(at, "default") && self.is_word_at(at + 1, "conversion") {
            at += 1;
        }
        [
            "aggregate",
            "tablespace",
            "language",
            "transform",
            "operator",
            "cast",
            "conversion",
            "collation",
            "rule",
        ]
        .into_iter()
        .find(|word| self.is_word_at(at, word))
        .or_else(|| {
            (self.is_word_at(at, "access") && self.is_word_at(at + 1, "method")).then_some("access")
        })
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

    fn function_name(&mut self) -> SqlResult<String> {
        let mut schema: Option<String> = None;
        let mut name = self.name()?.text;
        while self.take(&TokenKind::Dot) {
            schema = Some(std::mem::replace(&mut name, self.name()?.text));
        }
        Ok(match schema.filter(|schema| schema != "pg_catalog") {
            Some(schema) => crate::schemas::written_qualified(&schema, &name),
            None => name,
        })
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
                    TokenKind::Word(word)
                        if depth == 0 && word.as_ref() == "order" && self.is_word_at(1, "by") =>
                    {
                        break;
                    }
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
            let value = if self.take_operator("=") {
                self.option_value()?
            } else {
                String::new()
            };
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
        if self.take_word("operator") {
            return self.create_operator();
        }
        if self.take_word("cast") {
            return self.create_cast();
        }
        let default_conversion = self.take_word("default");
        if self.take_word("conversion") {
            let name = self.object_name()?;
            self.expect_word("for")?;
            let source_encoding = self.quoted_text()?;
            self.expect_word("to")?;
            let target_encoding = self.quoted_text()?;
            self.expect_word("from")?;
            let function = self.object_name()?.text;
            return Ok(Statement::PgObject(ObjectCommand::CreateConversion {
                name,
                source_encoding,
                target_encoding,
                function,
                default: default_conversion,
            }));
        }
        if self.take_word("collation") {
            return self.create_collation();
        }
        if self.take_word("rule") {
            return self.create_rule(or_replace);
        }
        if self.take_word("tablespace") {
            let name = self.name()?;
            let owner = if self.take_word("owner") {
                Some(self.label()?)
            } else {
                None
            };
            self.expect_word("location")?;
            let location = self.quoted_text()?;
            if self.take_word("with") {
                self.skip_parenthesized()?;
            }
            return Ok(Statement::PgObject(ObjectCommand::CreateTablespace {
                name,
                owner,
                location,
            }));
        }
        if self.take_word("language") {
            let name = self.name()?;
            while !self.at_end() && !matches!(self.peek_kind(), TokenKind::Semicolon) {
                self.at += 1;
            }
            return Ok(Statement::PgObject(ObjectCommand::CreateLanguage {
                name,
                or_replace,
            }));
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
        Ok(Statement::PgObject(ObjectCommand::CreateAccessMethod {
            name,
            kind,
            handler,
        }))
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
        if self.take_word("operator") {
            return self.drop_operator();
        }
        if self.take_word("cast") {
            let if_exists = self.if_exists()?;
            let (source, target) = self.cast_types()?;
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropCast {
                source,
                target,
                if_exists,
            }));
        }
        if self.take_word("conversion") {
            let if_exists = self.if_exists()?;
            let name = self.object_name()?;
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropConversion {
                name,
                if_exists,
            }));
        }
        if self.take_word("collation") {
            let if_exists = self.if_exists()?;
            let name = self.object_name()?;
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropCollation {
                name,
                if_exists,
            }));
        }
        if self.take_word("rule") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            self.expect_word("on")?;
            let table = self.table_name()?;
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropRule {
                name,
                table,
                if_exists,
            }));
        }
        if self.take_word("aggregate") {
            let if_exists = self.if_exists()?;
            let mut aggregates = Vec::new();
            loop {
                let name = self.object_name()?;
                let arguments = if self.peek_kind() == &TokenKind::LeftParen {
                    Some(self.aggregate_arguments()?.0)
                } else {
                    None
                };
                aggregates.push((name, arguments));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropAggregate {
                aggregates,
                if_exists,
            }));
        }
        if self.take_word("tablespace") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            return Ok(Statement::PgObject(ObjectCommand::DropTablespace {
                name,
                if_exists,
            }));
        }
        if self.take_word("language") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            let _ = self.take_word("cascade") || self.take_word("restrict");
            return Ok(Statement::PgObject(ObjectCommand::DropLanguage {
                name,
                if_exists,
            }));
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
        Ok(Statement::PgObject(ObjectCommand::DropAccessMethod {
            name,
            if_exists,
        }))
    }

    pub(super) fn alter_tablespace(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let name = self.name()?;
        if self.take_word("rename") {
            self.expect_word("to")?;
            let rename_to = Some(self.name()?.text);
            return Ok(Statement::PgObject(ObjectCommand::AlterTablespace {
                name,
                rename_to,
                owner: None,
            }));
        }
        if self.take_word("owner") {
            self.expect_word("to")?;
            let owner = Some(self.label()?);
            return Ok(Statement::PgObject(ObjectCommand::AlterTablespace {
                name,
                rename_to: None,
                owner,
            }));
        }
        if self.take_word("set") || self.take_word("reset") {
            self.skip_parenthesized()?;
            return Ok(Statement::PgObject(ObjectCommand::AlterTablespace {
                name,
                rename_to: None,
                owner: None,
            }));
        }
        Err(self.unexpected())
    }

    pub(super) fn security_label(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let provider = if self.take_word("for") {
            Some(self.label()?.to_lowercase())
        } else {
            None
        };
        self.expect_word("on")?;
        let mut object_kind = self.label()?.to_lowercase();
        for second in [
            "view",
            "table",
            "wrapper",
            "method",
            "object",
            "trigger",
            "subscription",
        ] {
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
        let label = if self.take_word("null") {
            None
        } else {
            Some(self.quoted_text()?)
        };
        Ok(Statement::PgObject(ObjectCommand::SecurityLabel {
            provider,
            object_kind,
            object_name,
            label,
        }))
    }

    pub(super) fn operator_symbol(&mut self) -> SqlResult<String> {
        if self.take_word("operator") {
            self.expect(&TokenKind::LeftParen)?;
            let start = self.peek().start;
            while !self.at_end() && self.peek_kind() != &TokenKind::RightParen {
                self.at += 1;
            }
            let written = self.slice(start, self.previous_end()).trim().to_owned();
            self.expect(&TokenKind::RightParen)?;
            return Ok(written.rsplit('.').next().unwrap_or_default().to_owned());
        }
        if matches!(self.peek_kind(), TokenKind::Word(_)) && self.peek_kind_at(1) == &TokenKind::Dot
        {
            self.at += 2;
        }
        match self.peek_kind() {
            TokenKind::Operator(symbol) => {
                let symbol = (*symbol).to_owned();
                self.at += 1;
                Ok(symbol)
            }
            _ => Err(self.unexpected()),
        }
    }

    fn type_name_or_none(&mut self) -> SqlResult<Option<String>> {
        if self.take_word("none") {
            return Ok(None);
        }
        Ok(Some(crate::user_types::lasting_name(self.sql_type()?)))
    }

    fn support_number(&mut self) -> SqlResult<u16> {
        let TokenKind::Integer(text) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let number = text.parse().map_err(|_| self.unexpected())?;
        self.at += 1;
        Ok(number)
    }

    /// The access method an operator class is for; one a user made stands for its built-in one.
    fn operator_class_method(&mut self) -> SqlResult<String> {
        let position = self.peek().start;
        let method = self.label()?.to_lowercase();
        if crate::encoding::IndexMethod::named(&method).is_some() {
            return Ok(method);
        }
        match crate::user_types::index_method_named(&method) {
            Some(Some(built_in)) => Ok(built_in.name().to_owned()),
            Some(None) => Ok(method),
            None => Err(SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("access method \"{method}\" does not exist"),
            )
            .at(position)),
        }
    }

    fn operator_class_items(&mut self) -> SqlResult<OperatorClassItems> {
        let mut operators = Vec::new();
        let mut functions = Vec::new();
        loop {
            if self.take_word("operator") {
                let number = self.support_number()?;
                operators.push((number, self.operator_symbol()?));
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_parenthesized()?;
                }
                if self.take_word("for") {
                    if self.take_word("order") {
                        self.expect_word("by")?;
                        self.object_name()?;
                    } else {
                        self.expect_word("search")?;
                    }
                }
            } else if self.take_word("function") {
                let number = self.support_number()?;
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_parenthesized()?;
                }
                functions.push((number, self.function_name()?));
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_parenthesized()?;
                }
            } else {
                self.expect_word("storage")?;
                self.sql_type()?;
            }
            if !self.take(&TokenKind::Comma) {
                return Ok((operators, functions));
            }
        }
    }

    fn create_operator(&mut self) -> SqlResult<Statement> {
        if self.take_word("class") {
            let name = self.object_name()?;
            let default = self.take_word("default");
            self.expect_word("for")?;
            self.expect_word("type")?;
            let type_name = crate::user_types::lasting_name(self.sql_type()?);
            self.expect_word("using")?;
            let method = self.operator_class_method()?;
            let family = if self.take_word("family") {
                Some(self.object_name()?.text)
            } else {
                None
            };
            self.expect_word("as")?;
            let start = self.peek().start;
            let (operators, functions) = self.operator_class_items()?;
            let items = self.slice(start, self.previous_end()).trim().to_owned();
            return Ok(Statement::PgObject(ObjectCommand::CreateOperatorClass {
                name,
                method,
                type_name,
                default,
                family,
                items,
                operators,
                functions,
            }));
        }
        if self.take_word("family") {
            let name = self.object_name()?;
            self.expect_word("using")?;
            let method = self.operator_class_method()?;
            return Ok(Statement::PgObject(ObjectCommand::CreateOperatorFamily {
                name,
                method,
            }));
        }
        let symbol = self.operator_symbol()?;
        self.expect(&TokenKind::LeftParen)?;
        let mut left = None;
        let mut right = None;
        let mut function = None;
        let mut commutator = None;
        let mut negator = None;
        loop {
            let option = self.label()?.to_lowercase();
            let has_value = self.take_operator("=");
            match option.as_str() {
                "function" | "procedure" if has_value => function = Some(self.function_name()?),
                "leftarg" if has_value => {
                    left = Some(crate::user_types::lasting_name(self.sql_type()?))
                }
                "rightarg" if has_value => {
                    right = Some(crate::user_types::lasting_name(self.sql_type()?))
                }
                "commutator" if has_value => commutator = Some(self.operator_symbol()?),
                "negator" if has_value => negator = Some(self.operator_symbol()?),
                "restrict" | "join" if has_value => {
                    self.object_name()?;
                }
                "hashes" | "merges" => {}
                _ => {
                    return Err(SqlError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("operator attribute \"{option}\" not recognized"),
                    )
                    .at(self.previous_start()));
                }
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        let function = function.ok_or_else(|| {
            SqlError::new(
                SqlState::INVALID_FUNCTION_DEFINITION,
                "operator function must be specified",
            )
        })?;
        Ok(Statement::PgObject(ObjectCommand::CreateOperator {
            symbol,
            left,
            right,
            function,
            commutator,
            negator,
        }))
    }

    fn drop_operator(&mut self) -> SqlResult<Statement> {
        let family = self.take_word("family");
        if family || self.take_word("class") {
            let if_exists = self.if_exists()?;
            let name = self.object_name()?;
            self.expect_word("using")?;
            let method = self.operator_class_method()?;
            let cascade = self.take_word("cascade");
            if !cascade {
                self.take_word("restrict");
            }
            return Ok(Statement::PgObject(ObjectCommand::DropOperatorClass {
                name,
                method,
                family,
                if_exists,
                cascade,
            }));
        }
        let if_exists = self.if_exists()?;
        let mut operators = Vec::new();
        loop {
            let symbol = self.operator_symbol()?;
            self.expect(&TokenKind::LeftParen)?;
            let left = self.type_name_or_none()?;
            self.expect(&TokenKind::Comma)?;
            let right = self.type_name_or_none()?;
            self.expect(&TokenKind::RightParen)?;
            operators.push((symbol, left, right));
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        let _ = self.take_word("cascade") || self.take_word("restrict");
        Ok(Statement::PgObject(ObjectCommand::DropOperator {
            operators,
            if_exists,
        }))
    }

    pub(super) fn alter_operator_family(&mut self) -> SqlResult<Statement> {
        self.at += 3;
        let name = self.object_name()?;
        self.expect_word("using")?;
        let method = self.operator_class_method()?;
        while !self.at_end() && !matches!(self.peek_kind(), TokenKind::Semicolon) {
            self.at += 1;
        }
        Ok(Statement::PgObject(ObjectCommand::AlterOperatorFamily {
            name,
            method,
        }))
    }

    fn cast_types(&mut self) -> SqlResult<(String, String)> {
        self.expect(&TokenKind::LeftParen)?;
        let source = crate::pg_catalog::type_oid(self.sql_type()?).to_string();
        self.expect_word("as")?;
        let target = crate::pg_catalog::type_oid(self.sql_type()?).to_string();
        self.expect(&TokenKind::RightParen)?;
        Ok((source, target))
    }

    fn create_cast(&mut self) -> SqlResult<Statement> {
        let (source, target) = self.cast_types()?;
        let (function, method) = if self.take_word("without") {
            self.expect_word("function")?;
            (None, CastMethod::Binary)
        } else {
            self.expect_word("with")?;
            if self.take_word("inout") {
                (None, CastMethod::InOut)
            } else {
                self.expect_word("function")?;
                let function = self.function_name()?;
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_parenthesized()?;
                }
                (Some(function), CastMethod::Function)
            }
        };
        let context = if self.take_word("as") {
            if self.take_word("implicit") {
                CastContext::Implicit
            } else {
                self.expect_word("assignment")?;
                CastContext::Assignment
            }
        } else {
            CastContext::Explicit
        };
        Ok(Statement::PgObject(ObjectCommand::CreateCast {
            source,
            target,
            function,
            method,
            context,
        }))
    }

    fn create_collation(&mut self) -> SqlResult<Statement> {
        let if_not_exists = self.take_word("if");
        if if_not_exists {
            self.expect_word("not")?;
            self.expect_word("exists")?;
        }
        let name = self.object_name()?;
        if self.take_word("from") {
            let from = self.object_name()?.text;
            return Ok(Statement::PgObject(ObjectCommand::CreateCollation {
                name,
                if_not_exists,
                from: Some(from),
                locale: None,
                provider: None,
                deterministic: true,
            }));
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut locale = None;
        let mut provider = None;
        let mut deterministic = true;
        loop {
            let option = self.label()?.to_lowercase();
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            let value = self.option_value()?;
            match option.as_str() {
                "locale" | "lc_collate" => locale = Some(value),
                "lc_ctype" | "rules" | "version" => {}
                "provider" => provider = Some(value.to_lowercase()),
                "deterministic" => {
                    deterministic =
                        !matches!(value.to_lowercase().as_str(), "false" | "off" | "no" | "0")
                }
                _ => {
                    return Err(SqlError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("collation attribute \"{option}\" not recognized"),
                    ));
                }
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(Statement::PgObject(ObjectCommand::CreateCollation {
            name,
            if_not_exists,
            from: None,
            locale,
            provider,
            deterministic,
        }))
    }

    pub(super) fn alter_collation(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let name = self.object_name()?;
        if self.take_word("rename") {
            self.expect_word("to")?;
            let rename_to = Some(self.name()?.text);
            return Ok(Statement::PgObject(ObjectCommand::AlterCollation {
                name,
                rename_to,
            }));
        }
        while !self.at_end() && !matches!(self.peek_kind(), TokenKind::Semicolon) {
            self.at += 1;
        }
        Ok(Statement::PgObject(ObjectCommand::AlterCollation {
            name,
            rename_to: None,
        }))
    }

    fn rule_command(&mut self) -> SqlResult<String> {
        let start = self.peek().start;
        let mut depth = 0usize;
        while !self.at_end() {
            match self.peek_kind() {
                TokenKind::Semicolon if depth == 0 => break,
                TokenKind::RightParen if depth == 0 => break,
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Ok(self.slice(start, self.previous_end()).trim().to_owned())
    }

    fn create_rule(&mut self, or_replace: bool) -> SqlResult<Statement> {
        let statement_start = self.previous_start();
        let name = self.name()?;
        self.expect_word("as")?;
        self.expect_word("on")?;
        let event = if self.take_word("select") {
            RuleEvent::Select
        } else if self.take_word("insert") {
            RuleEvent::Insert
        } else if self.take_word("update") {
            RuleEvent::Update
        } else {
            self.expect_word("delete")?;
            RuleEvent::Delete
        };
        self.expect_word("to")?;
        let table = self.table_name()?;
        let condition = if self.take_word("where") {
            let start = self.peek().start;
            let mut depth = 0usize;
            while !self.at_end() && !(depth == 0 && self.is_word("do")) {
                match self.peek_kind() {
                    TokenKind::LeftParen => depth += 1,
                    TokenKind::RightParen => depth = depth.saturating_sub(1),
                    _ => {}
                }
                self.at += 1;
            }
            Some(self.slice(start, self.previous_end()).trim().to_owned())
        } else {
            None
        };
        self.expect_word("do")?;
        let instead = if self.take_word("instead") {
            true
        } else {
            let _ = self.take_word("also");
            false
        };
        let mut commands = Vec::new();
        if !self.take_word("nothing") {
            if self.take(&TokenKind::LeftParen) {
                loop {
                    let command = self.rule_command()?;
                    if !command.is_empty() {
                        commands.push(command);
                    }
                    if !self.take(&TokenKind::Semicolon) {
                        break;
                    }
                }
                self.expect(&TokenKind::RightParen)?;
            } else {
                commands.push(self.rule_command()?);
            }
        }
        let text = self
            .slice(statement_start, self.previous_end())
            .trim()
            .to_owned();
        Ok(Statement::PgObject(ObjectCommand::CreateRule {
            name,
            or_replace,
            event,
            table,
            condition,
            instead,
            commands,
            text,
        }))
    }
}
