use super::Parser;
use crate::ast::{
    AlterView, AlterViewAction, Comment, CommentTarget, CreateView, Name, Query, RelationKind,
    Statement, ViewOptions,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::roles::ObjectKind;
use crate::schemas::{QUALIFIER, written_qualified};

const MOST_NAMES: usize = 1024;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Nesting {
    pub(crate) depth: usize,
    pub(crate) query_depth: usize,
    pub(crate) queries: usize,
}

fn schema_element_order(element: &Statement) -> u8 {
    match element {
        Statement::CreateSequence(_) => 0,
        Statement::CreateTable(_) => 1,
        Statement::CreateView(_) => 2,
        Statement::CreateIndex(_) => 3,
        Statement::CreateTrigger(_) => 4,
        _ => 5,
    }
}

fn view_option_switch(name: &Name, value: Option<&str>) -> SqlResult<bool> {
    match value {
        None | Some("true" | "on" | "yes" | "1") => Ok(true),
        Some("false" | "off" | "no" | "0") => Ok(false),
        Some(other) => Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "invalid value for boolean option \"{}\": {other}",
                name.text
            ),
        )
        .at(name.position)),
    }
}

fn repeated_view_option(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("parameter \"{}\" specified more than once", name.text),
    )
    .at(name.position)
}

impl<'t> Parser<'t> {
    pub(crate) fn nested_at(mut self, start: Nesting) -> Self {
        self.depth = start.depth;
        self.query_depth = start.query_depth;
        self.queries = start.queries;
        self
    }

    pub(crate) fn view_query(&mut self) -> SqlResult<(Query, usize)> {
        let query = self.view_body()?;
        if !self.at_end() {
            return Err(self.unexpected());
        }
        Ok((query, self.queries.max(1)))
    }

    fn view_body(&mut self) -> SqlResult<Query> {
        if !self.sqlserver() {
            return self.query();
        }
        let outer = self.view_query_depth.replace(self.query_depth);
        let query = self.query();
        self.view_query_depth = outer;
        self.ignored_view_top = false;
        query
    }

    pub(super) fn qualified_part(&mut self, schema: &Name) -> SqlResult<Name> {
        let name = self.name()?;
        if self.postgresql()
            && self.peek_kind() == &TokenKind::Dot
            && self.check_database(schema).is_ok()
        {
            self.at += 1;
            let in_schema = self.name()?;
            return self.qualified_part_of(&name, in_schema);
        }
        self.qualified_part_of(schema, name)
    }

    fn qualified_part_of(&mut self, schema: &Name, name: Name) -> SqlResult<Name> {
        if self.peek_kind() == &TokenKind::Dot {
            return Err(
                SqlError::not_supported("cross-database references are not implemented")
                    .at(schema.position),
            );
        }
        if schema.text.contains(QUALIFIER) || name.text.contains(QUALIFIER) {
            return Err(SqlError::new(
                SqlState::INVALID_NAME,
                format!("invalid name \"{}\"", name.text.escape_default()),
            )
            .at(name.position));
        }
        Ok(Name {
            text: written_qualified(&schema.text, &name.text),
            position: schema.position,
        })
    }

    fn schema_name(&mut self) -> SqlResult<Name> {
        let name = self.name()?;
        crate::schemas::schema_named(&name.text, name.position)
    }

    pub(super) fn if_exists(&mut self) -> SqlResult<bool> {
        if self.take_word("if") {
            self.expect_word("exists")?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn if_not_exists(&mut self) -> SqlResult<bool> {
        if self.take_word("if") {
            self.expect_word("not")?;
            self.expect_word("exists")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn schema_drop_behaviour(&mut self) -> bool {
        if self.take_word("cascade") {
            return true;
        }
        self.take_word("restrict");
        false
    }

    pub(super) fn skip_statement(&mut self) {
        while !matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::End) {
            self.at += 1;
        }
    }

    pub(super) fn create_schema(&mut self) -> SqlResult<Statement> {
        self.expect_word("schema")?;
        let if_not_exists = self.if_not_exists()?;
        let (name, owner) = if self.take_word("authorization") {
            let owner = Name {
                position: self.position(),
                text: self.role_spec()?,
            };
            (owner.clone(), Some(owner.text))
        } else {
            let name = self.schema_name()?;
            let owner = match self.take_word("authorization") {
                true => Some(self.role_spec()?),
                false => None,
            };
            (name, owner)
        };
        let mut elements = Vec::new();
        let owned = owner.map(|owner| {
            Statement::Role(crate::roles::RoleStatement::OwnerTo {
                kind: ObjectKind::Schema,
                name: name.clone(),
                owner,
                if_exists: false,
                tag: "ALTER SCHEMA",
            })
        });
        while !matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::End) {
            if !self.postgresql() {
                return Err(self.not_supported("CREATE SCHEMA with schema elements"));
            }
            if if_not_exists {
                return Err(SqlError::not_supported(
                    "CREATE SCHEMA IF NOT EXISTS cannot include schema elements",
                )
                .at(self.position()));
            }
            if elements.len() >= MOST_NAMES {
                return Err(self.not_supported("CREATE SCHEMA with more than 1024 elements"));
            }
            elements.push(self.schema_element(&name)?);
        }
        elements.sort_by_key(schema_element_order);
        elements.extend(owned);
        Ok(Statement::CreateSchema {
            name,
            if_not_exists,
            elements,
        })
    }

    fn schema_element(&mut self, schema: &Name) -> SqlResult<Statement> {
        let position = self.position();
        if !self.is_word("create") && !self.is_word("grant") {
            return Err(self.unexpected());
        }
        let element = self.statement_body()?;
        let named = match &element {
            Statement::CreateTable(create) => &create.name,
            Statement::CreateView(create) => &create.name,
            Statement::CreateSequence(create) => &create.name,
            Statement::CreateIndex(create) => &create.table,
            Statement::CreateTrigger(create) => &create.table,
            Statement::Role(role) if role.tag() == "GRANT" => return Ok(element),
            _ => {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    "CREATE SCHEMA can only create tables, views, indexes, sequences and triggers, and grant privileges",
                )
                .at(position));
            }
        };
        let written = crate::schemas::schema_of(&named.text);
        if crate::schemas::is_qualified(&named.text) && written != schema.text {
            return Err(SqlError::new(
                SqlState::INVALID_SCHEMA_DEFINITION,
                format!(
                    "CREATE specifies a schema ({written}) different from the one being created ({})",
                    schema.text
                ),
            )
            .at(named.position));
        }
        Ok(element)
    }

    fn view_options(&mut self, resetting: bool) -> SqlResult<ViewOptions> {
        self.expect(&TokenKind::LeftParen)?;
        let mut options = ViewOptions::default();
        loop {
            let name = self.name()?;
            let value = if !resetting && self.take_operator("=") {
                Some(self.view_option_value()?)
            } else {
                None
            };
            let repeated = match name.text.as_str() {
                "security_barrier" => options
                    .security_barrier
                    .replace(!resetting && view_option_switch(&name, value.as_deref())?)
                    .is_some(),
                "security_invoker" => options
                    .security_invoker
                    .replace(!resetting && view_option_switch(&name, value.as_deref())?)
                    .is_some(),
                "check_option" => {
                    let chosen = match value.as_deref() {
                        _ if resetting => None,
                        Some("local") => Some(crate::encoding::CheckOption::Local),
                        Some("cascaded") => Some(crate::encoding::CheckOption::Cascaded),
                        other => {
                            return Err(SqlError::new(
                                SqlState::INVALID_PARAMETER_VALUE,
                                format!(
                                    "invalid value for enum option \"check_option\": {}",
                                    other.unwrap_or("true")
                                ),
                            )
                            .with_detail("Valid values are \"local\" and \"cascaded\".")
                            .at(name.position));
                        }
                    };
                    options.check_option.replace(chosen).is_some()
                }
                other => {
                    return Err(SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("unrecognized parameter \"{other}\""),
                    )
                    .at(name.position));
                }
            };
            if repeated {
                return Err(repeated_view_option(&name));
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(options)
    }

    fn view_option_value(&mut self) -> SqlResult<String> {
        let value = match self.peek_kind() {
            TokenKind::String(text) | TokenKind::Word(text) => text.to_ascii_lowercase(),
            TokenKind::Integer(digits) => (*digits).to_owned(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        Ok(value)
    }

    pub(super) fn drop_schema(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let if_exists = self.if_exists()?;
        let mut names = vec![self.schema_name()?];
        while self.take(&TokenKind::Comma) {
            if names.len() >= MOST_NAMES {
                return Err(self.not_supported("dropping more than 1024 schemas at once"));
            }
            names.push(self.schema_name()?);
        }
        let cascade = self.schema_drop_behaviour();
        Ok(Statement::DropSchema {
            names,
            if_exists,
            cascade,
        })
    }

    pub(super) fn alter_schema(&mut self) -> SqlResult<Statement> {
        self.expect_word("schema")?;
        let from = self.schema_name()?;
        if self.take_word("owner") {
            return self.owner_to(ObjectKind::Schema, from, false, "ALTER SCHEMA");
        }
        self.expect_word("rename")?;
        self.expect_word("to")?;
        let to = self.schema_name()?;
        Ok(Statement::RenameSchema { from, to })
    }

    pub(super) fn create_view(&mut self, or_replace: bool) -> SqlResult<Statement> {
        if self.oracle() {
            let _ = self.take_word("force")
                || (self.is_word("no") && self.is_word_at(1, "force") && {
                    self.at += 2;
                    true
                });
            let _ = self.take_word("editioning")
                || self.take_word("editionable")
                || self.take_word("noneditionable");
        }
        if self.mysql() {
            self.mysql_view_options()?;
        }
        let temporary = (self.postgresql() || self.sqlite())
            && (self.take_word("temp") || self.take_word("temporary"));
        let recursive = self.postgresql() && self.take_word("recursive");
        if self.is_word("materialized") {
            return Err(self.not_supported("CREATE MATERIALIZED VIEW"));
        }
        if or_replace
            && !self.is_word("view")
            && let TokenKind::Word(word) = self.peek_kind()
        {
            return Err(
                self.not_supported(&format!("CREATE OR REPLACE {}", word.to_ascii_uppercase()))
            );
        }
        self.expect_word("view")?;
        let if_not_exists = if self.sqlite() || self.postgresql() {
            self.if_not_exists()?
        } else {
            false
        };
        if if_not_exists && or_replace {
            return Err(self.unexpected());
        }
        let name = self.table_name()?;
        let name_start = self.previous_start();
        let columns = if self.peek_kind() == &TokenKind::LeftParen {
            self.name_list()?
        } else if recursive {
            return Err(self.unexpected());
        } else {
            Vec::new()
        };
        let options = if self.postgresql() && self.take_word("with") {
            self.view_options(false)?
        } else {
            ViewOptions::default()
        };
        if self.oracle() {
            self.oracle_view_options()?;
        }
        if self.sqlserver() && self.take_word("with") {
            self.sqlserver_view_attributes()?;
        }
        self.expect_word("as")?;
        let start = self.at;
        if !self.starts_query() && self.peek_kind() != &TokenKind::LeftParen {
            return Err(self.unexpected());
        }
        let query = self.view_body()?;
        let first = self.tokens.get(start).map_or(0, |token| token.start);
        let last = self
            .tokens
            .get(self.at.saturating_sub(1))
            .map_or(first, |token| token.end);
        let text = self.text.get(first..last).unwrap_or("").to_owned();
        let (query, text) = if recursive {
            self.recursive_view_query(&name, &columns, &text)?
        } else {
            (query, text)
        };
        let mut check_option = options.check_option.flatten();
        if self.is_word("with") {
            let position = self.position();
            self.at += 1;
            if options.check_option.is_some() {
                return Err(repeated_view_option(&Name {
                    text: "check_option".to_owned(),
                    position,
                }));
            }
            if self.oracle() && self.take_word("read") {
                self.expect_word("only")?;
            } else {
                let local = !self.sqlserver()
                    && !self.oracle()
                    && !self.take_word("cascaded")
                    && self.take_word("local");
                self.expect_word("check")?;
                self.expect_word("option")?;
                if self.sqlite() {
                    return Err(self.unexpected());
                }
                if self.oracle() && self.take_word("constraint") {
                    self.name()?;
                }
                check_option = Some(if local {
                    crate::encoding::CheckOption::Local
                } else {
                    crate::encoding::CheckOption::Cascaded
                });
            }
        }
        Ok(Statement::CreateView(Box::new(CreateView {
            name,
            or_replace,
            existing_only: false,
            if_not_exists,
            columns,
            query,
            text,
            check_option,
            options,
            sqlite_text: (self.sqlite() && !temporary).then(|| {
                format!(
                    "CREATE VIEW {}",
                    self.slice(name_start, self.previous_end())
                )
            }),
            temporary,
        })))
    }

    fn recursive_view_query(
        &self,
        name: &Name,
        columns: &[Name],
        body: &str,
    ) -> SqlResult<(Query, String)> {
        let common_table = crate::pg_keywords::quote_ident(crate::schemas::base_name(&name.text));
        let column_list = columns
            .iter()
            .map(|column| crate::pg_keywords::quote_ident(&column.text))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!(
            "WITH RECURSIVE {common_table} ({column_list}) AS ({body}) SELECT {column_list} FROM {common_table}"
        );
        let query = {
            let tokens = crate::lexer::tokenize_in(&text, self.dialect)?;
            let defaults = crate::settings::Settings::default();
            let settings = self.settings.unwrap_or(&defaults);
            let (query, _) = Parser::new(&text, &tokens)
                .with_context(super::Parameters::Absent, settings)
                .in_dialect(self.dialect)
                .view_query()
                .map_err(|error| error.at(name.position))?;
            query
        };
        Ok((query, text))
    }

    fn mysql_view_options(&mut self) -> SqlResult<()> {
        if self.take_word("algorithm") {
            self.expect_operator("=")?;
            if !(self.take_word("undefined")
                || self.take_word("merge")
                || self.take_word("temptable"))
            {
                return Err(self.unexpected());
            }
        }
        if self.take_word("definer") {
            self.expect_operator("=")?;
            while !self.is_word("sql")
                && !self.is_word("view")
                && !matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::End)
            {
                self.at += 1;
            }
        }
        if self.take_word("sql") {
            self.expect_word("security")?;
            if !(self.take_word("definer") || self.take_word("invoker")) {
                return Err(self.unexpected());
            }
        }
        Ok(())
    }

    fn expect_operator(&mut self, symbol: &str) -> SqlResult<()> {
        if self.take_operator(symbol) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    pub(super) fn drop_view(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let if_exists = self.if_exists()?;
        let mut names = vec![self.table_name()?];
        while !self.sqlite() && !self.oracle() && self.take(&TokenKind::Comma) {
            if names.len() >= MOST_NAMES {
                return Err(self.not_supported("dropping more than 1024 views at once"));
            }
            names.push(self.table_name()?);
        }
        let cascade = if self.oracle() {
            if self.take_word("cascade") {
                self.expect_word("constraints")?;
            }
            false
        } else if self.sqlite() {
            false
        } else {
            self.schema_drop_behaviour()
        };
        Ok(Statement::DropView {
            names,
            if_exists,
            cascade,
        })
    }

    pub(super) fn alter_view(&mut self) -> SqlResult<Statement> {
        self.expect_word("view")?;
        let if_exists = self.postgresql() && self.if_exists()?;
        let name = self.table_name()?;
        let action = if self.take_word("rename") {
            if self.take_word("to") {
                AlterViewAction::RenameTo(self.name()?)
            } else {
                self.take_word("column");
                let from = self.name()?;
                self.expect_word("to")?;
                AlterViewAction::RenameColumn {
                    from,
                    to: self.name()?,
                }
            }
        } else if self.postgresql()
            && (self.is_word("set") || self.is_word("reset"))
            && self.peek_kind_at(1) == &TokenKind::LeftParen
        {
            let resetting = self.is_word("reset");
            self.at += 1;
            AlterViewAction::ChangeOptions(self.view_options(resetting)?)
        } else if self.postgresql() && self.take_word("alter") {
            self.take_word("column");
            let column = self.name()?;
            let position = column.position;
            match self.alter_column_action(column)? {
                crate::ast::AlterAction::SetDefault { column, default } => {
                    AlterViewAction::SetDefault { column, default }
                }
                _ => {
                    return Err(crate::error::SqlError::new(
                        crate::error::SqlState::WRONG_OBJECT_TYPE,
                        "ALTER VIEW changes a column's default only",
                    )
                    .at(position));
                }
            }
        } else if self.is_word("set") && self.is_word_at(1, "schema") {
            self.at += 2;
            AlterViewAction::SetSchema(self.schema_name()?)
        } else if self.take_word("owner") {
            return self.owner_to(ObjectKind::Relation, name, if_exists, "ALTER VIEW");
        } else {
            return Err(self.not_supported("this ALTER VIEW action"));
        };
        Ok(Statement::AlterView(AlterView {
            name,
            if_exists,
            action,
        }))
    }

    pub(super) fn comment(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        self.expect_word("on")?;
        let position = self.position();
        let TokenKind::Word(word) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let word = word.as_ref().to_owned();
        self.at += 1;
        let target = match word.as_str() {
            "table" => CommentTarget::Relation {
                kind: RelationKind::Table,
                name: self.table_name()?,
            },
            "view" if !self.oracle() => CommentTarget::Relation {
                kind: RelationKind::View,
                name: self.table_name()?,
            },
            "sequence" if self.postgresql() => CommentTarget::Relation {
                kind: RelationKind::Sequence,
                name: self.table_name()?,
            },
            "column" => {
                let (table, column) = self.column_path()?;
                CommentTarget::Column { table, column }
            }
            "schema" if self.postgresql() => CommentTarget::Schema(self.schema_name()?),
            "index" if self.postgresql() => CommentTarget::Index(self.table_name()?),
            "constraint" if self.postgresql() => {
                let name = self.name()?;
                self.expect_word("on")?;
                self.take_word("domain");
                let table = self.table_name()?;
                CommentTarget::Constraint { table, name }
            }
            "extension" if self.postgresql() => CommentTarget::Extension(self.name()?),
            "materialized" if self.postgresql() => {
                self.expect_word("view")?;
                CommentTarget::Relation {
                    kind: RelationKind::Table,
                    name: self.table_name()?,
                }
            }
            "materialized" if self.oracle() => {
                return Err(SqlError::not_supported(
                    "COMMENT ON MATERIALIZED VIEW is not supported yet",
                )
                .at(position));
            }
            _ => {
                return Err(SqlError::not_supported(format!(
                    "COMMENT ON {} is not supported yet",
                    word.to_ascii_uppercase()
                ))
                .at(position));
            }
        };
        self.expect_word("is")?;
        let text = match self.peek_kind() {
            TokenKind::String(text) => Some(text.as_ref().to_owned()),
            TokenKind::Word(word) if word == "null" => None,
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        Ok(Statement::Comment(Comment { target, text }))
    }

    fn column_path(&mut self) -> SqlResult<(Name, Name)> {
        let first = self.name()?;
        self.expect(&TokenKind::Dot)?;
        let second = self.name()?;
        if !self.take(&TokenKind::Dot) {
            return Ok((self.plain_table(first)?, second));
        }
        let third = self.name()?;
        if self.peek_kind() == &TokenKind::Dot {
            return Err(
                SqlError::not_supported("cross-database references are not implemented")
                    .at(first.position),
            );
        }
        let table = self.schema_table(first, second)?;
        Ok((table, third))
    }

    fn plain_table(&self, name: Name) -> SqlResult<Name> {
        crate::constraints::check_identifier(&name)?;
        Ok(name)
    }

    fn schema_table(&self, schema: Name, table: Name) -> SqlResult<Name> {
        if self.oracle() {
            let own = crate::lexer::swap_uniform_case(&schema.text) == self.oracle_user();
            let schema_name = if own {
                self.oracle_user_schema()
            } else {
                schema.text.clone()
            };
            return Ok(Name {
                text: written_qualified(&schema_name, &table.text),
                position: schema.position,
            });
        }
        if self.mysql() {
            self.check_database(&schema)?;
            return Ok(table);
        }
        if self.sqlite() {
            return Err(self.unexpected());
        }
        if schema.text.contains(QUALIFIER) || table.text.contains(QUALIFIER) {
            return Err(SqlError::new(
                SqlState::INVALID_NAME,
                format!("invalid name \"{}\"", table.text.escape_default()),
            )
            .at(table.position));
        }
        Ok(Name {
            text: written_qualified(&schema.text, &table.text),
            position: schema.position,
        })
    }

    pub(super) fn create_extension(&mut self) -> SqlResult<Statement> {
        self.expect_word("extension")?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        if self.is_word("from") && self.is_word_at(1, "module") {
            self.at += 2;
            let module = self.extension_text()?;
            let mut schema = None;
            let mut objects = None;
            loop {
                if self.take_word("schema") {
                    schema = Some(self.name()?.text);
                } else if self.take_word("objects") {
                    objects = Some(self.extension_text()?);
                } else {
                    break;
                }
            }
            return Ok(Statement::ModuleExtension(
                crate::wasm_extensions::ModuleExtensionCommand::Create {
                    name,
                    module,
                    schema,
                    if_not_exists,
                    objects,
                },
            ));
        }
        if let Some(script) = crate::extensions::script_named(&name.text) {
            self.skip_statement();
            return Ok(Statement::InstallExtension {
                name: script.name,
                if_not_exists,
            });
        }
        if crate::extensions::built_in_named(&name.text).is_none() {
            return Err(crate::extensions::unknown(&name.text).at(name.position));
        }
        self.skip_statement();
        Ok(Statement::PgObject(
            crate::pg_objects::ObjectCommand::CreateExtension {
                name,
                if_not_exists,
            },
        ))
    }

    fn extension_text(&mut self) -> SqlResult<String> {
        let TokenKind::String(text) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let text = text.to_string();
        self.at += 1;
        Ok(text)
    }

    /// `DROP EXTENSION [IF EXISTS] name, ... [CASCADE | RESTRICT]`.
    pub(super) fn drop_extension(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let if_exists = self.if_exists()?;
        let mut names = vec![self.name()?];
        while self.take(&TokenKind::Comma) {
            names.push(self.name()?);
        }
        let cascade = self.take_word("cascade");
        if !cascade {
            self.take_word("restrict");
        }
        Ok(Statement::PgObject(
            crate::pg_objects::ObjectCommand::DropExtension {
                names,
                if_exists,
                cascade,
            },
        ))
    }

    /// `ALTER EXTENSION name UPDATE [TO version]`; its functions belong to the engine, so its
    /// schema and members do not change.
    pub(super) fn alter_extension(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let name = self.name()?;
        if !self.take_word("update") {
            return Err(self.not_supported("ALTER EXTENSION other than UPDATE"));
        }
        if self.take_word("from") {
            self.expect_word("module")?;
            let module = self.extension_text()?;
            return Ok(Statement::ModuleExtension(
                crate::wasm_extensions::ModuleExtensionCommand::Update { name, module },
            ));
        }
        let version = if self.take_word("to") {
            Some(self.label()?)
        } else {
            None
        };
        Ok(Statement::PgObject(
            crate::pg_objects::ObjectCommand::AlterExtension { name, version },
        ))
    }
}
