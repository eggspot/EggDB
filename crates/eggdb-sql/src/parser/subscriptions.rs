use super::Parser;
use crate::ast::{Name, Statement};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::publications::TableChange;
use crate::subscriptions::{SubscriptionCommand, WrittenOptions};

fn statement(command: SubscriptionCommand) -> Statement {
    Statement::Subscription(command)
}

impl Parser<'_> {
    fn subscription_text(&mut self) -> SqlResult<String> {
        let TokenKind::String(text) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let text = text.to_string();
        self.at += 1;
        Ok(text)
    }

    fn followed_publications(&mut self) -> SqlResult<Vec<Name>> {
        let mut publications = vec![self.name()?];
        while self.take(&TokenKind::Comma) {
            publications.push(self.name()?);
        }
        for (at, publication) in publications.iter().enumerate() {
            if publications
                .iter()
                .take(at)
                .any(|earlier| earlier.text == publication.text)
            {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!(
                        "publication name \"{}\" used more than once",
                        publication.text
                    ),
                )
                .at(publication.position));
            }
        }
        Ok(publications)
    }

    fn subscription_options(&mut self) -> SqlResult<WrittenOptions> {
        if self.take_word("with") {
            self.named_options()
        } else {
            Ok(Vec::new())
        }
    }

    pub(super) fn create_subscription(&mut self) -> SqlResult<Statement> {
        self.expect_word("subscription")?;
        let name = self.name()?;
        self.expect_word("connection")?;
        let connection = self.subscription_text()?;
        self.expect_word("publication")?;
        let publications = self.followed_publications()?;
        let options = self.subscription_options()?;
        Ok(statement(SubscriptionCommand::Create {
            name,
            connection,
            publications,
            options,
        }))
    }

    pub(super) fn alter_subscription(&mut self) -> SqlResult<Statement> {
        self.expect_word("subscription")?;
        let name = self.name()?;
        if self.take_word("connection") {
            let connection = self.subscription_text()?;
            return Ok(statement(SubscriptionCommand::Connection {
                name,
                connection,
            }));
        }
        if self.is_word("set") && self.peek_kind_at(1) == &TokenKind::LeftParen {
            self.at += 1;
            let options = self.named_options()?;
            return Ok(statement(SubscriptionCommand::SetOptions { name, options }));
        }
        let change = [
            ("set", TableChange::Set),
            ("add", TableChange::Add),
            ("drop", TableChange::Drop),
        ]
        .into_iter()
        .find(|(word, _)| self.is_word(word))
        .map(|(_, change)| change);
        if let Some(change) = change {
            self.at += 1;
            self.expect_word("publication")?;
            let publications = self.followed_publications()?;
            let options = self.subscription_options()?;
            return Ok(statement(SubscriptionCommand::Publications {
                name,
                change,
                publications,
                options,
            }));
        }
        if self.take_word("refresh") {
            self.expect_word("publication")?;
            let options = self.subscription_options()?;
            return Ok(statement(SubscriptionCommand::Refresh { name, options }));
        }
        if self.is_word("enable") || self.is_word("disable") {
            let enabled = self.is_word("enable");
            self.at += 1;
            return Ok(statement(SubscriptionCommand::Enable { name, enabled }));
        }
        if self.take_word("skip") {
            return self.skipped_transaction(name);
        }
        if self.take_word("rename") {
            self.expect_word("to")?;
            let to = self.name()?;
            return Ok(statement(SubscriptionCommand::Rename { name, to }));
        }
        if self.take_word("owner") {
            self.expect_word("to")?;
            let role = self.name()?;
            return Ok(statement(SubscriptionCommand::Owner { name, role }));
        }
        Err(self.unexpected())
    }

    fn skipped_transaction(&mut self, name: Name) -> SqlResult<Statement> {
        let options = self.named_options()?;
        let [(option, value)] = options.as_slice() else {
            return Err(self.unexpected());
        };
        let written = value.as_deref().unwrap_or_default();
        if !option.text.eq_ignore_ascii_case("lsn") {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                format!("unrecognized subscription parameter: \"{}\"", option.text),
            )
            .at(option.position));
        }
        let position = if written.eq_ignore_ascii_case("none") {
            0
        } else {
            crate::log_positions::parse(written)
                .filter(|position| *position != 0)
                .ok_or_else(|| {
                    SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid WAL location (LSN): {written}"),
                    )
                    .at(option.position)
                })?
        };
        Ok(statement(SubscriptionCommand::Skip { name, position }))
    }

    pub(super) fn drop_subscription(&mut self) -> SqlResult<Statement> {
        self.expect_word("subscription")?;
        let if_exists = self.take_word("if");
        if if_exists {
            self.expect_word("exists")?;
        }
        let name = self.name()?;
        if !self.take_word("restrict") {
            self.take_word("cascade");
        }
        Ok(statement(SubscriptionCommand::Drop { name, if_exists }))
    }
}
