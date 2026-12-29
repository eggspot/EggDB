use super::Parser;
use crate::ast::{
    AlterDomain, AlterDomainAction, AlterType, AlterTypeAction, AttributeAction, AttributeChange,
    CreateDomain, CreateType, DomainConstraintSpec, Name, Statement, TypeSpec,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;

const MAX_LISTED: usize = 100_000;

impl Parser<'_> {
    fn label_literal(&mut self) -> SqlResult<String> {
        let TokenKind::String(text) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let text = text.as_ref().to_owned();
        self.at += 1;
        Ok(text)
    }

    fn too_long_list(&self) -> SqlError {
        SqlError::new(
            crate::error::SqlState::STATEMENT_TOO_COMPLEX,
            format!("a list may hold at most {MAX_LISTED} items"),
        )
        .at(self.position())
    }

    pub(super) fn create_type(&mut self) -> SqlResult<Statement> {
        self.expect_word("type")?;
        let name = self.table_name()?;
        if self.peek_kind() == &TokenKind::LeftParen {
            let body = TypeSpec::Base(self.base_type_options()?);
            return Ok(Statement::CreateType(Box::new(CreateType { name, body })));
        }
        if matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::End) {
            return Ok(Statement::CreateType(Box::new(CreateType {
                name,
                body: TypeSpec::Shell,
            })));
        }
        self.expect_word("as")?;
        let body = if self.take_word("enum") {
            self.expect(&TokenKind::LeftParen)?;
            let mut labels = Vec::new();
            if !self.take(&TokenKind::RightParen) {
                loop {
                    if labels.len() >= MAX_LISTED {
                        return Err(self.too_long_list());
                    }
                    labels.push(self.label_literal()?);
                    if !self.take(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RightParen)?;
            }
            TypeSpec::Enum(labels)
        } else if self.take_word("range") {
            self.range_options()?
        } else if self.peek_kind() == &TokenKind::LeftParen {
            self.at += 1;
            let mut attributes = Vec::new();
            if !self.take(&TokenKind::RightParen) {
                loop {
                    if attributes.len() >= MAX_LISTED {
                        return Err(self.too_long_list());
                    }
                    let attribute = self.name()?;
                    let sql_type = self.sql_type()?;
                    if self.take_word("collate") {
                        self.collation_name()?;
                    }
                    attributes.push((attribute, sql_type));
                    if !self.take(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RightParen)?;
            }
            TypeSpec::Composite(attributes)
        } else {
            return Err(self.unexpected());
        };
        Ok(Statement::CreateType(Box::new(CreateType { name, body })))
    }

    fn collation_name(&mut self) -> SqlResult<()> {
        match self.peek_kind() {
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_) => {
                self.at += 1;
                if self.take(&TokenKind::Dot) {
                    self.name()?;
                }
                Ok(())
            }
            _ => Err(self.unexpected()),
        }
    }

    fn skip_option_value(&mut self) -> SqlResult<()> {
        let mut depth = 0usize;
        loop {
            match self.peek_kind() {
                TokenKind::End => return Err(self.unexpected()),
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen if depth == 0 => return Ok(()),
                TokenKind::RightParen => depth -= 1,
                TokenKind::Comma if depth == 0 => return Ok(()),
                _ => {}
            }
            self.at += 1;
        }
    }

    fn base_type_options(&mut self) -> SqlResult<crate::ast::BaseTypeOptions> {
        self.expect(&TokenKind::LeftParen)?;
        let mut options = crate::ast::BaseTypeOptions::default();
        loop {
            let position = self.position();
            let option = self.label()?.to_lowercase();
            let has_value = self.take_operator("=");
            match option.as_str() {
                "input" if has_value => options.input = Some(self.table_name()?),
                "output" if has_value => options.output = Some(self.table_name()?),
                "category" if has_value => {
                    let written = self.label_literal()?;
                    options.category = Some(match written.as_bytes() {
                        [category] if category.is_ascii_graphic() => *category,
                        _ => {
                            return Err(SqlError::new(
                                crate::error::SqlState::INVALID_PARAMETER_VALUE,
                                format!(
                                    "invalid type category \"{written}\": must be simple ASCII"
                                ),
                            )
                            .at(position));
                        }
                    });
                }
                "preferred" => {
                    options.preferred = !has_value || self.label()?.eq_ignore_ascii_case("true")
                }
                "default" if has_value => {
                    let start = self.position();
                    self.skip_option_value()?;
                    let written = self.slice(start, self.previous_end()).trim().to_owned();
                    options.default = Some(written.trim_matches('\'').replace("''", "'"));
                }
                "receive" | "send" | "typmod_in" | "typmod_out" | "analyze" | "subscript"
                | "internallength" | "alignment" | "storage" | "like" | "element" | "delimiter"
                | "collatable"
                    if has_value =>
                {
                    self.skip_option_value()?;
                }
                "passedbyvalue" | "collatable" => {}
                _ => {
                    return Err(SqlError::syntax(
                        format!("type attribute \"{option}\" not recognized"),
                        position,
                    ));
                }
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(options)
    }

    fn range_options(&mut self) -> SqlResult<TypeSpec> {
        self.expect(&TokenKind::LeftParen)?;
        let mut subtype = None;
        loop {
            let position = self.position();
            let option = match self.peek_kind() {
                TokenKind::Word(word) => word.as_ref().to_owned(),
                _ => return Err(self.unexpected()),
            };
            self.at += 1;
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            match option.as_str() {
                "subtype" => {
                    let position = self.position();
                    subtype = Some((self.sql_type()?, position));
                }
                "subtype_diff" | "multirange_type_name" | "collation" | "subtype_opclass" => {
                    self.skip_option_value()?;
                }
                "canonical" => {
                    return Err(SqlError::not_supported(
                        "a range type with a CANONICAL function is not supported yet",
                    )
                    .at(position));
                }
                _ => {
                    return Err(SqlError::syntax(
                        format!("type attribute \"{option}\" not recognized"),
                        position,
                    ));
                }
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        let Some((subtype, position)) = subtype else {
            return Err(SqlError::syntax(
                "type attribute \"subtype\" is required",
                self.position(),
            ));
        };
        Ok(TypeSpec::Range { subtype, position })
    }

    fn domain_check(&mut self, name: Option<Name>) -> SqlResult<DomainConstraintSpec> {
        let position = self.position();
        self.expect_word("check")?;
        self.expect(&TokenKind::LeftParen)?;
        let start = self.position();
        let expr = self.expression()?;
        let end = self.tokens[self.at.saturating_sub(1)].end;
        self.expect(&TokenKind::RightParen)?;
        let text = self.text.get(start..end).unwrap_or("").to_owned();
        Ok(DomainConstraintSpec {
            name,
            expr,
            text,
            position,
        })
    }

    fn written_default(&mut self) -> SqlResult<(crate::ast::Expr, String)> {
        let start = self.position();
        let expr = self.binary_operand()?;
        let end = self.tokens[self.at.saturating_sub(1)].end;
        Ok((expr, self.text.get(start..end).unwrap_or("").to_owned()))
    }

    pub(super) fn create_domain(&mut self) -> SqlResult<Statement> {
        self.expect_word("domain")?;
        let name = self.table_name()?;
        self.take_word("as");
        let base = self.sql_type()?;
        let mut create = CreateDomain {
            name,
            base,
            default: None,
            not_null: false,
            checks: Vec::new(),
        };
        loop {
            if self.take_word("collate") {
                self.collation_name()?;
                continue;
            }
            if self.take_word("default") {
                create.default = Some(self.written_default()?);
                continue;
            }
            let constraint = if self.take_word("constraint") {
                Some(self.name()?)
            } else {
                None
            };
            if self.take_word("not") {
                self.expect_word("null")?;
                create.not_null = true;
            } else if self.take_word("null") {
                create.not_null = false;
            } else if self.is_word("check") {
                if create.checks.len() >= MAX_LISTED {
                    return Err(self.too_long_list());
                }
                let check = self.domain_check(constraint)?;
                if self.is_word("not") && self.is_word_at(1, "valid") {
                    return Err(SqlError::syntax(
                        "check constraints for domains cannot be marked NOT VALID",
                        self.position(),
                    ));
                }
                create.checks.push(check);
            } else if constraint.is_some() {
                return Err(self.unexpected());
            } else {
                break;
            }
        }
        Ok(Statement::CreateDomain(Box::new(create)))
    }

    pub(super) fn drop_type(&mut self) -> SqlResult<Statement> {
        let domain = self.take_word("domain");
        if !domain {
            self.expect_word("type")?;
        }
        let if_exists = if self.take_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let mut names = vec![self.table_name()?];
        while self.take(&TokenKind::Comma) {
            if names.len() >= MAX_LISTED {
                return Err(self.too_long_list());
            }
            names.push(self.table_name()?);
        }
        let cascade = self.take_word("cascade");
        if !cascade {
            self.take_word("restrict");
        }
        Ok(Statement::DropType {
            names,
            if_exists,
            cascade,
            domain,
        })
    }

    fn schema_or_rename(&mut self) -> SqlResult<Option<AlterTypeAction>> {
        if self.is_word("set") && self.is_word_at(1, "schema") {
            self.at += 2;
            let schema = self.name()?;
            return Ok(Some(AlterTypeAction::SetSchema(
                crate::schemas::schema_named(&schema.text, schema.position)?,
            )));
        }
        if self.is_word("rename") && self.is_word_at(1, "to") {
            self.at += 2;
            return Ok(Some(AlterTypeAction::RenameTo(self.name()?)));
        }
        Ok(None)
    }

    /// Reads the name of a composite type: its OID and its attributes.
    pub(super) fn composite_type(&mut self) -> SqlResult<(u32, Vec<crate::user_types::Attribute>)> {
        let position = self.position();
        let sql_type = self.sql_type()?;
        sql_type
            .defined()
            .filter(|defined| defined.kind == crate::types::DefinedKind::Composite)
            .and_then(|defined| {
                let attributes = crate::user_types::composite_attributes(defined.oid)?;
                Some((defined.oid, attributes))
            })
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("type {} is not a composite type", sql_type.name()),
                )
                .at(position)
            })
    }

    fn attribute_action(&mut self) -> SqlResult<AttributeAction> {
        let change = if self.take_word("add") {
            self.expect_word("attribute")?;
            AttributeChange::Add {
                name: self.name()?,
                sql_type: self.sql_type()?,
            }
        } else if self.take_word("drop") {
            self.expect_word("attribute")?;
            let if_exists = self.take_word("if");
            if if_exists {
                self.expect_word("exists")?;
            }
            AttributeChange::Drop {
                name: self.name()?,
                if_exists,
            }
        } else if self.take_word("alter") {
            self.expect_word("attribute")?;
            let name = self.name()?;
            if self.take_word("set") {
                self.expect_word("data")?;
            }
            self.expect_word("type")?;
            AttributeChange::SetType {
                name,
                sql_type: self.sql_type()?,
            }
        } else {
            self.expect_word("rename")?;
            self.expect_word("attribute")?;
            let from = self.name()?;
            self.expect_word("to")?;
            AttributeChange::Rename {
                from,
                to: self.name()?,
            }
        };
        let cascade = self.take_word("cascade");
        if !cascade {
            self.take_word("restrict");
        }
        Ok(AttributeAction { change, cascade })
    }

    pub(super) fn alter_type(&mut self) -> SqlResult<Statement> {
        self.expect_word("type")?;
        let name = self.table_name()?;
        if self.take_word("owner") {
            return self.owner_to(crate::roles::ObjectKind::Type, name, false, "ALTER TYPE");
        }
        if let Some(action) = self.schema_or_rename()? {
            return Ok(Statement::AlterType(Box::new(AlterType { name, action })));
        }
        if self.is_word_at(1, "attribute")
            && ["add", "drop", "alter", "rename"]
                .iter()
                .any(|word| self.is_word(word))
        {
            let mut changes = vec![self.attribute_action()?];
            while self.take(&TokenKind::Comma) {
                changes.push(self.attribute_action()?);
            }
            let action = AlterTypeAction::ChangeAttributes(changes);
            return Ok(Statement::AlterType(Box::new(AlterType { name, action })));
        }
        let action = if self.take_word("add") {
            self.expect_word("value")?;
            let if_not_exists = if self.take_word("if") {
                self.expect_word("not")?;
                self.expect_word("exists")?;
                true
            } else {
                false
            };
            let label = self.label_literal()?;
            let neighbor = if self.take_word("before") {
                Some((self.label_literal()?, true))
            } else if self.take_word("after") {
                Some((self.label_literal()?, false))
            } else {
                None
            };
            AlterTypeAction::AddValue {
                label,
                if_not_exists,
                neighbor,
            }
        } else if self.is_word("rename") && self.is_word_at(1, "value") {
            self.at += 2;
            let from = self.label_literal()?;
            self.expect_word("to")?;
            let to = self.label_literal()?;
            AlterTypeAction::RenameValue { from, to }
        } else if self.is_word("rename")
            || self.is_word("drop")
            || self.is_word("alter")
            || self.is_word("set")
        {
            return Err(self.not_supported(
                "ALTER TYPE other than ADD VALUE, RENAME VALUE, attribute changes, RENAME TO, OWNER TO and SET SCHEMA",
            ));
        } else {
            return Err(self.unexpected());
        };
        Ok(Statement::AlterType(Box::new(AlterType { name, action })))
    }

    pub(super) fn alter_domain(&mut self) -> SqlResult<Statement> {
        self.expect_word("domain")?;
        let name = self.table_name()?;
        if self.take_word("owner") {
            return self.owner_to(crate::roles::ObjectKind::Type, name, false, "ALTER DOMAIN");
        }
        if let Some(action) = self.schema_or_rename()? {
            let action = match action {
                AlterTypeAction::SetSchema(schema) => AlterDomainAction::SetSchema(schema),
                AlterTypeAction::RenameTo(to) => AlterDomainAction::RenameTo(to),
                _ => AlterDomainAction::Accepted,
            };
            return Ok(Statement::AlterDomain(Box::new(AlterDomain {
                name,
                action,
            })));
        }
        let action = if self.take_word("set") {
            if self.take_word("default") {
                AlterDomainAction::SetDefault(Some(self.written_default()?))
            } else {
                self.expect_word("not")?;
                self.expect_word("null")?;
                AlterDomainAction::SetNotNull(true)
            }
        } else if self.take_word("drop") {
            if self.take_word("default") {
                AlterDomainAction::SetDefault(None)
            } else if self.take_word("not") {
                self.expect_word("null")?;
                AlterDomainAction::SetNotNull(false)
            } else {
                self.expect_word("constraint")?;
                let if_exists = if self.take_word("if") {
                    self.expect_word("exists")?;
                    true
                } else {
                    false
                };
                let constraint = self.name()?;
                if !self.take_word("cascade") {
                    self.take_word("restrict");
                }
                AlterDomainAction::DropConstraint {
                    name: constraint,
                    if_exists,
                }
            }
        } else if self.take_word("add") {
            let constraint = if self.take_word("constraint") {
                Some(self.name()?)
            } else {
                None
            };
            if self.is_word("not") && self.is_word_at(1, "null") {
                self.at += 2;
                AlterDomainAction::SetNotNull(true)
            } else {
                let spec = self.domain_check(constraint)?;
                let not_valid = if self.is_word("not") && self.is_word_at(1, "valid") {
                    self.at += 2;
                    true
                } else {
                    false
                };
                AlterDomainAction::AddCheck { spec, not_valid }
            }
        } else if self.take_word("validate") {
            self.expect_word("constraint")?;
            AlterDomainAction::ValidateConstraint(self.name()?)
        } else if self.is_word("rename") && self.is_word_at(1, "constraint") {
            self.at += 2;
            let from = self.name()?;
            self.expect_word("to")?;
            let to = self.name()?;
            AlterDomainAction::RenameConstraint { from, to }
        } else {
            return Err(self.unexpected());
        };
        Ok(Statement::AlterDomain(Box::new(AlterDomain {
            name,
            action,
        })))
    }

    pub(super) fn set_constraints(&mut self) -> SqlResult<Statement> {
        self.expect_word("constraints")?;
        let names = if self.take_word("all") {
            None
        } else {
            let mut names = vec![self.table_name()?];
            while self.take(&TokenKind::Comma) {
                if names.len() >= MAX_LISTED {
                    return Err(self.too_long_list());
                }
                names.push(self.table_name()?);
            }
            Some(names)
        };
        let deferred = if self.take_word("deferred") {
            true
        } else {
            self.expect_word("immediate")?;
            false
        };
        Ok(Statement::SetConstraints { names, deferred })
    }
}
