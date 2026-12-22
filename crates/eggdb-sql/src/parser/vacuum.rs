use super::Parser;
use crate::ast::{Statement, Vacuum, VacuumReply};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;

const IGNORED_OPTIONS: [&str; 11] = [
    "freeze",
    "disable_page_skipping",
    "skip_locked",
    "index_cleanup",
    "process_main",
    "process_toast",
    "truncate",
    "parallel",
    "skip_database_stats",
    "only_database_stats",
    "buffer_usage_limit",
];

fn vacuum_replying(reply: VacuumReply, position: usize) -> Vacuum {
    Vacuum { full: true, analyze: false, verbose: false, tables: Vec::new(), reply, position }
}

impl Parser<'_> {
    pub(super) fn sqlite_vacuum(&self, position: usize) -> Statement {
        Statement::Vacuum(vacuum_replying(VacuumReply::Command, position))
    }

    pub(super) fn postgresql_vacuum(&mut self) -> SqlResult<Statement> {
        let mut vacuum = vacuum_replying(VacuumReply::Command, self.position());
        self.at += 1;
        if self.take(&TokenKind::LeftParen) {
            vacuum.full = false;
            loop {
                self.vacuum_option(&mut vacuum)?;
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        } else {
            vacuum.full = self.take_word("full");
            self.take_word("freeze");
            vacuum.verbose = self.take_word("verbose");
            vacuum.analyze = self.take_word("analyze") || self.take_word("analyse");
        }
        while matches!(self.peek_kind(), TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)) {
            vacuum.tables.push(self.table_name()?);
            if self.peek_kind() == &TokenKind::LeftParen {
                self.skip_parenthesized_options()?;
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Statement::Vacuum(vacuum))
    }

    fn vacuum_option(&mut self, vacuum: &mut Vacuum) -> SqlResult<()> {
        let position = self.position();
        let TokenKind::Word(word) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let option = word.to_ascii_lowercase();
        self.at += 1;
        let mut on = true;
        while !matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RightParen | TokenKind::Semicolon | TokenKind::End) {
            on = match self.peek_kind() {
                TokenKind::Word(value) => !["false", "off"].iter().any(|off| value.eq_ignore_ascii_case(off)),
                TokenKind::Integer(value) => *value != "0",
                _ => true,
            };
            self.at += 1;
        }
        match option.as_str() {
            "full" => vacuum.full = on,
            "verbose" => vacuum.verbose = on,
            "analyze" | "analyse" => vacuum.analyze = on,
            other if IGNORED_OPTIONS.contains(&other) => {}
            other => {
                return Err(SqlError::new(SqlState::SYNTAX_ERROR, format!("unrecognized VACUUM option \"{other}\"")).at(position));
            }
        }
        Ok(())
    }

    pub(super) fn at_mysql_optimize(&self) -> bool {
        self.is_word("optimize")
            && ["table", "tables", "no_write_to_binlog", "local"]
                .iter()
                .any(|word| self.is_word_at(1, word))
    }

    pub(super) fn mysql_optimize(&mut self) -> SqlResult<Statement> {
        let mut vacuum = vacuum_replying(VacuumReply::OptimizedTables, self.position());
        self.at += 1;
        let _ = self.take_word("no_write_to_binlog") || self.take_word("local");
        if !self.take_word("table") {
            self.expect_word("tables")?;
        }
        vacuum.tables.push(self.table_name()?);
        while self.take(&TokenKind::Comma) {
            vacuum.tables.push(self.table_name()?);
        }
        Ok(Statement::Vacuum(vacuum))
    }

    pub(super) fn at_sqlserver_shrink(&self) -> bool {
        self.is_word("dbcc") && (self.is_word_at(1, "shrinkdatabase") || self.is_word_at(1, "shrinkfile"))
    }

    pub(super) fn sqlserver_shrink(&mut self) -> SqlResult<Statement> {
        let vacuum = vacuum_replying(VacuumReply::ShrunkFiles, self.position());
        self.at += 2;
        self.skip_parenthesized_options()?;
        if self.take_word("with") {
            loop {
                if !matches!(self.peek_kind(), TokenKind::Word(_)) {
                    return Err(self.unexpected());
                }
                self.at += 1;
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
        }
        Ok(Statement::Vacuum(vacuum))
    }
}
