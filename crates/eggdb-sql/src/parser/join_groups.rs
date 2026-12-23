use super::{MAX_JOINED_TABLES, MAX_NESTING, Parser};
use crate::ast::{FromClause, JoinKind, TableReference};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::join_groups;
use crate::lexer::TokenKind;

const QUERY_TAIL_WORDS: [&str; 9] = ["union", "intersect", "except", "minus", "order", "limit", "offset", "fetch", "for"];
const JOIN_WORDS: [&str; 8] = ["join", "inner", "cross", "left", "right", "full", "natural", "outer"];

pub(super) enum FromItem {
    Table(TableReference),
    Group { tables: FromClause, position: usize },
}

impl Parser<'_> {
    fn is_join_word_at(&self, ahead: usize) -> bool {
        JOIN_WORDS.iter().any(|word| self.is_word_at(ahead, word))
    }

    fn follows_from_item(&self, ahead: usize) -> bool {
        match self.peek_kind_at(ahead) {
            TokenKind::Comma | TokenKind::QuotedIdentifier(_) => true,
            TokenKind::Word(word) if QUERY_TAIL_WORDS.contains(&word.as_ref()) => false,
            TokenKind::Word(word) => {
                word.as_ref() == "as" || self.is_join_word_at(ahead) || (!self.reserved(word) && !self.clause_word(word))
            }
            _ => false,
        }
    }

    fn at_join_group(&self) -> bool {
        if self.peek_kind() != &TokenKind::LeftParen {
            return false;
        }
        if !self.at_derived_table() {
            return true;
        }
        let mut unclosed = 0usize;
        while self.peek_kind_at(unclosed) == &TokenKind::LeftParen {
            unclosed += 1;
        }
        let mut depth = unclosed;
        let mut ahead = unclosed;
        while unclosed > 1 {
            match self.peek_kind_at(ahead) {
                TokenKind::End => return false,
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => {
                    depth -= 1;
                    if depth < unclosed {
                        unclosed = depth;
                        if unclosed > 0 && self.follows_from_item(ahead + 1) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
            ahead += 1;
        }
        false
    }

    /// Reads one item of a `FROM` list: a table, a subquery or function, or a join in parentheses
    /// (`(b JOIN c ON ...)`, with an alias and column names in PostgreSQL and an alias in SQLite).
    pub(super) fn from_item(&mut self) -> SqlResult<FromItem> {
        if !self.at_join_group() {
            return Ok(FromItem::Table(self.table_or_function()?));
        }
        let position = self.position();
        self.expect(&TokenKind::LeftParen)?;
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return Err(SqlError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").at(position));
        }
        let tables = self.joined_tables();
        self.depth -= 1;
        let tables = tables?;
        let is_list = tables.joins.iter().any(|join| join.kind == JoinKind::Comma);
        if (tables.joins.is_empty() && (self.postgresql() || self.sqlserver()))
            || (is_list && !self.mysql() && !self.sqlite())
        {
            return Err(self.unexpected());
        }
        self.expect(&TokenKind::RightParen)?;
        if (self.postgresql() || self.sqlite()) && (self.take_word("as") || self.at_bare_alias()) {
            let alias = self.name()?.text;
            let column_names = if self.postgresql() && self.peek_kind() == &TokenKind::LeftParen {
                self.name_list()?
            } else {
                Vec::new()
            };
            self.count_query()?;
            return Ok(FromItem::Table(join_groups::reference(tables, Some(alias), column_names, position)));
        }
        if tables.joins.is_empty() {
            return Ok(FromItem::Table(tables.first));
        }
        self.count_query()?;
        Ok(FromItem::Group { tables, position })
    }

    /// The tables a `FROM` list starts with: a leading join in parentheses is the same join
    /// without them, unless commas inside it would take a different place in what follows.
    pub(super) fn leading_from_item(&mut self) -> SqlResult<FromClause> {
        let (tables, position) = match self.from_item()? {
            FromItem::Table(first) => {
                return Ok(FromClause {
                    first,
                    joins: Vec::new(),
                });
            }
            FromItem::Group { tables, position } => (tables, position),
        };
        let is_list = tables.joins.iter().any(|join| join.kind == JoinKind::Comma);
        if is_list && self.is_join_word_at(0) {
            return Ok(FromClause {
                first: join_groups::reference(tables, None, Vec::new(), position),
                joins: Vec::new(),
            });
        }
        Ok(tables)
    }

    pub(super) fn check_joined_table_count(&self, joined: usize) -> SqlResult<()> {
        if joined < MAX_JOINED_TABLES {
            return Ok(());
        }
        Err(SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("a FROM clause can join at most {MAX_JOINED_TABLES} tables"),
        )
        .at(self.position()))
    }
}
