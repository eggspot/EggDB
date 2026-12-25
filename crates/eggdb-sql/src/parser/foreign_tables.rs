use super::Parser;
use crate::ast::Statement;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign_tables::{
    AlterForeignTableAction, AlterServerAction, ForeignColumn, ForeignDataCommand, OptionChange,
    Options, PUBLIC,
};
use crate::lexer::TokenKind;

fn foreign(command: ForeignDataCommand) -> Statement {
    Statement::ForeignData(Box::new(command))
}

impl Parser<'_> {
    fn at_foreign_data_wrapper(&self, at: usize) -> bool {
        self.is_word_at(at, "foreign")
            && self.is_word_at(at + 1, "data")
            && self.is_word_at(at + 2, "wrapper")
    }

    pub(super) fn at_foreign_data_definition(&self) -> bool {
        self.is_word("server")
            || (self.is_word("user") && self.is_word_at(1, "mapping"))
            || (self.is_word("foreign") && self.is_word_at(1, "table"))
            || self.at_foreign_data_wrapper(0)
    }

    /// Whether the statement is an `ALTER` of a foreign object, from its first word on.
    pub(super) fn at_alter_foreign_data(&self) -> bool {
        self.is_word_at(1, "server")
            || (self.is_word_at(1, "user") && self.is_word_at(2, "mapping"))
            || (self.is_word_at(1, "foreign") && self.is_word_at(2, "table"))
            || self.at_foreign_data_wrapper(1)
    }

    fn foreign_text(&mut self) -> SqlResult<String> {
        let TokenKind::String(text) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let text = text.as_ref().to_owned();
        self.at += 1;
        Ok(text)
    }

    fn option_changes(&mut self) -> SqlResult<Vec<OptionChange>> {
        self.expect_word("options")?;
        self.expect(&TokenKind::LeftParen)?;
        let mut changes = Vec::new();
        loop {
            let named_next = !matches!(self.peek_kind_at(1), TokenKind::String(_));
            let sets = named_next && self.take_word("set");
            let drops = named_next && !sets && self.take_word("drop");
            if named_next && !sets && !drops {
                self.expect_word("add")?;
            }
            let name = self.name()?.text.to_ascii_lowercase();
            changes.push(if drops {
                OptionChange::Drop(name)
            } else {
                let value = self.foreign_text()?;
                if sets {
                    OptionChange::Set(name, value)
                } else {
                    OptionChange::Add(name, value)
                }
            });
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(changes)
    }

    fn foreign_options(&mut self) -> SqlResult<Options> {
        if !self.is_word("options") {
            return Ok(Vec::new());
        }
        let changes = self.option_changes()?;
        crate::foreign_tables::changed_options(&[], &changes)
    }

    fn mapped_role(&mut self) -> SqlResult<Option<String>> {
        self.expect_word("for")?;
        if self.take_word("current_user")
            || self.take_word("current_role")
            || self.take_word("session_user")
            || self.take_word("user")
        {
            return Ok(None);
        }
        if self.take_word("public") {
            return Ok(Some(PUBLIC.to_owned()));
        }
        Ok(Some(self.name()?.text))
    }

    fn mapping_server(&mut self) -> SqlResult<String> {
        self.expect_word("server")?;
        Ok(self.name()?.text)
    }

    fn wrapper_functions(&mut self) -> SqlResult<()> {
        loop {
            if self.take_word("handler") || self.take_word("validator") {
                self.name()?;
                while self.take(&TokenKind::Dot) {
                    self.name()?;
                }
            } else if self.is_word("no")
                && (self.is_word_at(1, "handler") || self.is_word_at(1, "validator"))
            {
                self.at += 2;
            } else {
                return Ok(());
            }
        }
    }

    /// A column's options and default, past its constraints, which no foreign table checks.
    fn column_extras(&mut self) -> SqlResult<(Options, Option<String>)> {
        let mut depth = 0usize;
        let mut options = Vec::new();
        let mut default = None;
        loop {
            if depth == 0 && self.is_word("options") {
                options = self.foreign_options()?;
                continue;
            }
            if depth == 0 && self.take_word("default") {
                let start = self.peek().start;
                self.binary_operand()?;
                default = Some(self.slice(start, self.previous_end()));
                continue;
            }
            match self.peek_kind() {
                TokenKind::End | TokenKind::Semicolon if depth == 0 => {
                    return Ok((options, default));
                }
                TokenKind::End | TokenKind::Semicolon => return Err(self.unexpected()),
                TokenKind::Comma | TokenKind::RightParen if depth == 0 => {
                    return Ok((options, default));
                }
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
    }

    fn foreign_type(&mut self) -> SqlResult<String> {
        let start = self.peek().start;
        self.sql_type()?;
        Ok(self.slice(start, self.previous_end()))
    }

    fn foreign_column(&mut self) -> SqlResult<ForeignColumn> {
        let name = self.name()?.text;
        let type_text = self.foreign_type()?;
        let (options, default) = self.column_extras()?;
        Ok(ForeignColumn {
            name,
            type_text,
            options,
            default,
        })
    }

    pub(super) fn create_foreign_data(&mut self) -> SqlResult<Statement> {
        if self.take_word("server") {
            let if_not_exists = self.if_not_exists()?;
            let name = self.name()?;
            if self.take_word("type") {
                self.foreign_text()?;
            }
            if self.take_word("version") {
                self.foreign_text()?;
            }
            self.expect_word("foreign")?;
            self.expect_word("data")?;
            self.expect_word("wrapper")?;
            let wrapper = self.name()?.text.to_ascii_lowercase();
            let options = self.foreign_options()?;
            return Ok(foreign(ForeignDataCommand::CreateServer {
                name,
                wrapper,
                options,
                if_not_exists,
            }));
        }
        if self.take_word("user") {
            self.expect_word("mapping")?;
            let if_not_exists = self.if_not_exists()?;
            let role = self.mapped_role()?;
            let server = self.mapping_server()?;
            let options = self.foreign_options()?;
            return Ok(foreign(ForeignDataCommand::CreateMapping {
                role,
                server,
                options,
                if_not_exists,
            }));
        }
        if self.at_foreign_data_wrapper(0) {
            self.at += 3;
            let name = self.name()?;
            self.wrapper_functions()?;
            let options = self.foreign_options()?;
            return Ok(foreign(ForeignDataCommand::CreateWrapper { name, options }));
        }
        self.expect_word("foreign")?;
        self.expect_word("table")?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.table_name()?;
        self.expect(&TokenKind::LeftParen)?;
        let mut columns: Vec<ForeignColumn> = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RightParen) {
            if !columns.is_empty() {
                self.expect(&TokenKind::Comma)?;
            }
            if self.is_word("constraint")
                || (self.is_word("check") && matches!(self.peek_kind_at(1), TokenKind::LeftParen))
            {
                self.column_extras()?;
                continue;
            }
            let position = self.position();
            let column = self.foreign_column()?;
            if columns.iter().any(|known| known.name == column.name) {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_COLUMN,
                    format!("column \"{}\" specified more than once", column.name),
                )
                .at(position));
            }
            columns.push(column);
        }
        self.expect(&TokenKind::RightParen)?;
        let server = self.mapping_server()?;
        let options = self.foreign_options()?;
        Ok(foreign(ForeignDataCommand::CreateTable {
            name,
            columns,
            server,
            options,
            if_not_exists,
        }))
    }

    pub(super) fn alter_foreign_data(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        if self.take_word("server") {
            let name = self.name()?;
            let action = if self.take_word("rename") {
                self.expect_word("to")?;
                AlterServerAction::RenameTo(self.name()?.text)
            } else if self.take_word("owner") {
                self.expect_word("to")?;
                AlterServerAction::Owner(self.name()?.text)
            } else {
                if self.take_word("version") {
                    self.foreign_text()?;
                }
                AlterServerAction::Options(if self.is_word("options") {
                    self.option_changes()?
                } else {
                    Vec::new()
                })
            };
            return Ok(foreign(ForeignDataCommand::AlterServer { name, action }));
        }
        if self.take_word("user") {
            self.expect_word("mapping")?;
            let role = self.mapped_role()?;
            let server = self.mapping_server()?;
            let changes = self.option_changes()?;
            return Ok(foreign(ForeignDataCommand::AlterMapping {
                role,
                server,
                changes,
            }));
        }
        if self.at_foreign_data_wrapper(0) {
            self.at += 3;
            let name = self.name()?;
            self.wrapper_functions()?;
            let changes = if self.is_word("options") {
                self.option_changes()?
            } else {
                Vec::new()
            };
            return Ok(foreign(ForeignDataCommand::AlterWrapper { name, changes }));
        }
        self.expect_word("foreign")?;
        self.expect_word("table")?;
        let if_exists = self.if_exists()?;
        let _ = self.take_word("only");
        let name = self.table_name()?;
        let mut actions = vec![self.alter_foreign_table_action()?];
        while self.take(&TokenKind::Comma) {
            actions.push(self.alter_foreign_table_action()?);
        }
        Ok(foreign(ForeignDataCommand::AlterTable {
            name,
            if_exists,
            actions,
        }))
    }

    fn alter_foreign_table_action(&mut self) -> SqlResult<AlterForeignTableAction> {
        if self.is_word("options") {
            return Ok(AlterForeignTableAction::Options(self.option_changes()?));
        }
        if self.take_word("rename") {
            if self.take_word("to") {
                return Ok(AlterForeignTableAction::RenameTo(self.name()?.text));
            }
            let _ = self.take_word("column");
            let from = self.name()?.text;
            self.expect_word("to")?;
            return Ok(AlterForeignTableAction::RenameColumn {
                from,
                to: self.name()?.text,
            });
        }
        if self.take_word("owner") {
            self.expect_word("to")?;
            return Ok(AlterForeignTableAction::Owner(self.name()?.text));
        }
        if self.take_word("set") {
            self.expect_word("schema")?;
            return Ok(AlterForeignTableAction::SetSchema(self.name()?.text));
        }
        if self.take_word("add") {
            if self.is_word("constraint") || self.is_word("check") {
                self.column_extras()?;
                return Ok(AlterForeignTableAction::Unchecked);
            }
            let _ = self.take_word("column");
            return Ok(AlterForeignTableAction::AddColumn(self.foreign_column()?));
        }
        if self.take_word("drop") {
            if self.is_word("constraint") {
                self.column_extras()?;
                return Ok(AlterForeignTableAction::Unchecked);
            }
            let _ = self.take_word("column");
            let if_exists = self.if_exists()?;
            let name = self.name()?.text;
            let cascade = self.take_word("cascade");
            if !cascade {
                let _ = self.take_word("restrict");
            }
            return Ok(AlterForeignTableAction::DropColumn {
                name,
                if_exists,
                cascade,
            });
        }
        self.expect_word("alter")?;
        let _ = self.take_word("column");
        let name = self.name()?.text;
        if self.is_word("options") {
            let changes = self.option_changes()?;
            return Ok(AlterForeignTableAction::ColumnOptions { name, changes });
        }
        if self.is_word("set") && self.is_word_at(1, "data") {
            self.at += 2;
        }
        if self.take_word("type") {
            let type_text = self.foreign_type()?;
            self.column_extras()?;
            return Ok(AlterForeignTableAction::ColumnType { name, type_text });
        }
        if (self.is_word("set") || self.is_word("drop"))
            && self.is_word_at(1, "not")
            && self.is_word_at(2, "null")
        {
            self.at += 3;
            return Ok(AlterForeignTableAction::Unchecked);
        }
        Err(self.not_supported("this change of a foreign table's column"))
    }

    pub(super) fn import_foreign_schema(&mut self) -> SqlResult<Statement> {
        self.at += 3;
        let remote = self.name()?.text;
        let limit = if self.take_word("limit") {
            self.expect_word("to")?;
            Some((false, self.column_texts()?))
        } else if self.take_word("except") {
            Some((true, self.column_texts()?))
        } else {
            None
        };
        self.expect_word("from")?;
        let server = self.mapping_server()?;
        self.expect_word("into")?;
        let local = self.name()?.text;
        let options = self.foreign_options()?;
        Ok(foreign(ForeignDataCommand::ImportSchema {
            remote,
            limit,
            server,
            local,
            options,
        }))
    }

    fn column_texts(&mut self) -> SqlResult<Vec<String>> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names = vec![self.name()?.text];
        while self.take(&TokenKind::Comma) {
            names.push(self.name()?.text);
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(names)
    }

    pub(super) fn drop_foreign_data(&mut self) -> SqlResult<Statement> {
        if self.take_word("user") {
            self.expect_word("mapping")?;
            let if_exists = self.if_exists()?;
            let role = self.mapped_role()?;
            let server = self.mapping_server()?;
            return Ok(foreign(ForeignDataCommand::DropMapping {
                role,
                server,
                if_exists,
            }));
        }
        let server = self.take_word("server");
        let wrapper = !server && self.at_foreign_data_wrapper(0);
        if wrapper {
            self.at += 3;
        } else if !server {
            self.expect_word("foreign")?;
            self.expect_word("table")?;
        }
        let if_exists = self.if_exists()?;
        let is_table = !server && !wrapper;
        let mut names = vec![if is_table {
            self.table_name()?
        } else {
            self.name()?
        }];
        while self.take(&TokenKind::Comma) {
            names.push(if is_table {
                self.table_name()?
            } else {
                self.name()?
            });
        }
        let cascade = self.take_word("cascade");
        if !cascade {
            self.take_word("restrict");
        }
        Ok(foreign(if server {
            ForeignDataCommand::DropServer {
                names,
                if_exists,
                cascade,
            }
        } else if wrapper {
            ForeignDataCommand::DropWrapper {
                names,
                if_exists,
                cascade,
            }
        } else {
            ForeignDataCommand::DropTable { names, if_exists }
        }))
    }
}
