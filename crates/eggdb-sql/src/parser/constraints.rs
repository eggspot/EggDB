use super::Parser;
use crate::ast::{
    AlterAction, AlterSequence, AlterTable, ColumnDefinition, ColumnPlacement, ConstraintChange,
    ConstraintKind, ConstraintSpec, CreateSequence, EngineColumnOption, ForeignKeySpec, Name,
    ReferentialAction, SequenceOptions, Statement,
};
use crate::encoding::{IdentityGeneration, IdentitySeed, IndexMethod, integer_type_range};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::index_expressions::Deferral;
use crate::lexer::TokenKind;
use crate::types::SqlType;

#[derive(Default)]
pub(super) struct ConstraintTail {
    pub(super) using_index: Option<Name>,
    pub(super) not_valid: bool,
    pub(super) no_inherit: bool,
    pub(super) deferrable: Option<bool>,
    pub(super) initially_deferred: bool,
    /// Whether any word about when the constraint is checked is written.
    pub(super) states_deferral: bool,
    pub(super) enforced: Option<bool>,
}

impl ConstraintTail {
    fn apply_to(&self, kind: &mut ConstraintKind) {
        if let ConstraintKind::ForeignKey(key) = kind {
            if let Some(deferrable) = self.deferrable {
                key.deferrable = deferrable;
            }
            if self.initially_deferred {
                key.initially_deferred = true;
                key.deferrable = true;
            }
        }
    }

    pub(super) fn deferral(&self) -> Deferral {
        match self.deferrable {
            _ if self.initially_deferred => Deferral::InitiallyDeferred,
            Some(true) => Deferral::InitiallyImmediate,
            _ => Deferral::NotDeferrable,
        }
    }
}

/// Refuses `[NOT] ENFORCED` on a constraint that is always enforced.
pub(super) fn never_unenforced(
    constraint: &str,
    enforced: Option<bool>,
    position: usize,
) -> SqlError {
    let words = if enforced == Some(true) {
        "ENFORCED"
    } else {
        "NOT ENFORCED"
    };
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("{constraint} constraints cannot be marked {words}"),
    )
    .at(position)
}

pub(super) enum PostgresqlIdentity {
    Counted(Option<IdentitySeed>),
    OwnedSequence,
}

fn encryption_option(asked: &str, given: &str) -> Option<EngineColumnOption> {
    use crate::column_encryption::ColumnEncryption;
    Some(EngineColumnOption::Encrypted(match asked {
        "on" | "true" | "randomized" => Some(ColumnEncryption::Randomized),
        "deterministic" => Some(ColumnEncryption::Deterministic),
        "off" | "false" => None,
        _ if asked.starts_with("per ") => {
            let column = given.get("per ".len()..)?.trim();
            if column.is_empty() {
                return None;
            }
            Some(ColumnEncryption::PerTenant(column.to_owned()))
        }
        _ => return None,
    }))
}

fn auto_increment_option(value: &str) -> Option<EngineColumnOption> {
    let mut words = value.splitn(3, ' ');
    let seed = words.next()?.parse().ok()?;
    let increment = words
        .next()?
        .parse()
        .ok()
        .filter(|increment| *increment != 0)?;
    let generation = match words.next() {
        None => None,
        Some("always") => Some(IdentityGeneration::Always),
        Some("by default") => Some(IdentityGeneration::ByDefault),
        Some("by default on null") => Some(IdentityGeneration::ByDefaultOnNull),
        Some(_) => return None,
    };
    Some(EngineColumnOption::AutoIncrement {
        seed: crate::encoding::IdentitySeed { seed, increment },
        generation,
    })
}

pub(super) fn postgresql_identity(
    options: &SequenceOptions,
    sql_type: SqlType,
) -> SqlResult<PostgresqlIdentity> {
    let invalid = |message: String| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message);
    let (low, high) = integer_type_range(sql_type).unwrap_or((i64::MIN, i64::MAX));
    let increment = options.increment.unwrap_or(1);
    if increment == 0 {
        return Err(invalid("INCREMENT must not be zero".to_owned()));
    }
    if let Some(cache) = options.cache
        && cache <= 0
    {
        return Err(invalid(format!(
            "CACHE ({cache}) must be greater than zero"
        )));
    }
    let ascending = increment > 0;
    let min = options.min.flatten();
    let max = options.max.flatten();
    for (bound, name) in [(min, "MINVALUE"), (max, "MAXVALUE")] {
        if let Some(bound) = bound
            && (bound < low || bound > high)
        {
            return Err(invalid(format!(
                "{name} ({bound}) is out of range for sequence data type {}",
                sql_type.name()
            )));
        }
    }
    if let (Some(min), Some(max)) = (min, max)
        && min >= max
    {
        return Err(invalid(format!(
            "MINVALUE ({min}) must be less than MAXVALUE ({max})"
        )));
    }
    let start = options.start.unwrap_or(if ascending {
        min.unwrap_or(1)
    } else {
        max.unwrap_or(-1)
    });
    let floor = min.unwrap_or(if ascending { 1 } else { low });
    let ceiling = max.unwrap_or(if ascending { high } else { -1 });
    if start < floor {
        return Err(invalid(format!(
            "START value ({start}) cannot be less than MINVALUE ({floor})"
        )));
    }
    if start > ceiling {
        return Err(invalid(format!(
            "START value ({start}) cannot be greater than MAXVALUE ({ceiling})"
        )));
    }
    let limited = if ascending {
        max.is_some_and(|max| max < high)
    } else {
        min.is_some_and(|min| min > low)
    };
    if limited || options.cycle == Some(true) || options.restart.is_some() {
        return Ok(PostgresqlIdentity::OwnedSequence);
    }
    let seed = IdentitySeed {
        seed: start,
        increment,
    };
    Ok(PostgresqlIdentity::Counted(
        (seed != IdentitySeed::ONE_BY_ONE).then_some(seed),
    ))
}

const MAX_ALTER_ACTIONS: usize = 1024;

impl Parser<'_> {
    pub(super) fn at_table_constraint(&self) -> bool {
        self.is_word("check")
            || self.is_word("foreign")
            || (self.postgresql() && self.is_word("not") && self.is_word_at(1, "null"))
    }

    /// The columns of a key written `(a, b WITHOUT OVERLAPS)`; `None` when the list ahead has no
    /// such last column.
    pub(super) fn columns_without_overlaps(&mut self) -> SqlResult<Option<Vec<Name>>> {
        if !self.postgresql() || self.peek_kind() != &TokenKind::LeftParen {
            return Ok(None);
        }
        let list = self.tokens.get(self.at..).unwrap_or_default();
        let end = list
            .iter()
            .position(|token| token.kind == TokenKind::RightParen)
            .unwrap_or_default();
        if end < 3 || !self.is_word_at(end - 2, "without") || !self.is_word_at(end - 1, "overlaps")
        {
            return Ok(None);
        }
        let position = self.position();
        self.expect(&TokenKind::LeftParen)?;
        let mut names = vec![self.name()?];
        while self.take(&TokenKind::Comma) {
            names.push(self.name()?);
        }
        self.expect_word("without")?;
        self.expect_word("overlaps")?;
        self.expect(&TokenKind::RightParen)?;
        if names.len() < 2 {
            return Err(SqlError::syntax(
                "constraint using WITHOUT OVERLAPS needs at least two columns",
                position,
            ));
        }
        Ok(Some(names))
    }

    /// The columns of a foreign key or of the key it references, and whether the last is `PERIOD`.
    fn columns_with_period(&mut self) -> SqlResult<(Vec<Name>, bool)> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names = vec![self.name()?];
        let mut period = false;
        while !period && self.take(&TokenKind::Comma) {
            period = self.postgresql()
                && self.is_word("period")
                && !matches!(
                    self.peek_kind_at(1),
                    TokenKind::Comma | TokenKind::RightParen
                );
            if period {
                self.at += 1;
            }
            names.push(self.name()?);
        }
        self.expect(&TokenKind::RightParen)?;
        Ok((names, period))
    }

    /// Refuses a key that is disabled, and forgets that a key's rows aren't checked again: the
    /// index that holds a key always covers every row.
    fn settle_key_tail(&self, tail: &mut ConstraintTail) -> SqlResult<()> {
        if tail.enforced == Some(false) {
            return Err(self.not_supported("disabled constraints"));
        }
        if self.oracle() {
            tail.not_valid = false;
        }
        Ok(())
    }

    pub(super) fn table_constraint_body(
        &mut self,
        name: Option<Name>,
        position: usize,
    ) -> SqlResult<ConstraintSpec> {
        let mut included = Vec::new();
        let mut deferral = Deferral::default();
        let mut without_overlaps = false;
        if self.at_constraint_using_index() {
            return self.constraint_using_index(name, position);
        }
        let kind = if self.take_word("check") {
            self.check_body()?
        } else if self.take_word("foreign") {
            self.expect_word("key")?;
            if self.mysql() && self.peek_kind() != &TokenKind::LeftParen {
                self.name()?;
            }
            let (columns, period) = self.columns_with_period()?;
            self.expect_word("references")?;
            let mut key = self.references_body(columns)?;
            key.period = period;
            ConstraintKind::ForeignKey(key)
        } else if self.postgresql() && self.take_word("not") {
            self.expect_word("null")?;
            ConstraintKind::NotNull(self.name()?)
        } else if self.take_word("primary") {
            self.expect_word("key")?;
            if self.mysql() && self.take_word("using") {
                self.label()?;
            }
            let periods_apart = self.columns_without_overlaps()?;
            without_overlaps = periods_apart.is_some();
            let columns = if let Some(columns) = periods_apart {
                columns
            } else if self.sqlserver() {
                self.sqlserver_key_columns()?
            } else {
                self.index_column_list(true)?
            };
            included = self.included_columns(IndexMethod::BTree)?;
            deferral = self.key_deferral("PRIMARY KEY")?;
            ConstraintKind::PrimaryKey(columns)
        } else if self.is_word("unique") {
            let spec = self.unique_constraint(None, position)?;
            let mut tail = if self.oracle() {
                self.constraint_tail()?
            } else {
                ConstraintTail::default()
            };
            self.settle_key_tail(&mut tail)?;
            return Ok(ConstraintSpec {
                name: name.or(spec.name),
                kind: ConstraintKind::Unique(spec.columns),
                position,
                column: None,
                using_index: tail.using_index,
                not_valid: tail.not_valid,
                no_inherit: tail.no_inherit,
                not_enforced: false,
                without_overlaps: spec.computed.without_overlaps,
                nulls_not_distinct: spec.nulls_not_distinct,
                deferral: spec.computed.deferral,
                included: spec.computed.included,
            });
        } else if self.at_exclusion_constraint() {
            self.exclusion_kind(position)?
        } else {
            return Err(self.unexpected());
        };
        let tail_position = self.position();
        let mut tail = self.constraint_tail()?;
        let mut kind = kind;
        tail.apply_to(&mut kind);
        match &kind {
            ConstraintKind::NotNull(_) if tail.enforced.is_some() => {
                return Err(never_unenforced("NOT NULL", tail.enforced, tail_position));
            }
            ConstraintKind::NotNull(_) if tail.states_deferral => {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "NOT NULL constraints cannot be marked DEFERRABLE",
                )
                .at(tail_position));
            }
            ConstraintKind::ForeignKey(_) if self.mysql() && tail.enforced.is_some() => {
                return Err(SqlError::syntax(
                    "syntax error at or near \"ENFORCED\"",
                    tail_position,
                ));
            }
            ConstraintKind::PrimaryKey(_) | ConstraintKind::Exclude(_) => {
                self.settle_key_tail(&mut tail)?
            }
            _ => {}
        }
        Ok(ConstraintSpec {
            name,
            kind,
            position,
            column: None,
            using_index: tail.using_index,
            not_valid: tail.not_valid,
            no_inherit: tail.no_inherit,
            not_enforced: tail.enforced == Some(false),
            without_overlaps,
            nulls_not_distinct: false,
            included,
            deferral,
        })
    }

    /// When a key constraint is checked, from the words after it.
    pub(super) fn key_deferral(&mut self, constraint: &str) -> SqlResult<Deferral> {
        if !self.postgresql() {
            return Ok(Deferral::default());
        }
        let position = self.position();
        let tail = self.constraint_tail()?;
        for (written, words) in [
            (tail.not_valid, "NOT VALID"),
            (tail.no_inherit, "NO INHERIT"),
        ] {
            if written {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{constraint} constraints cannot be marked {words}"),
                )
                .at(position));
            }
        }
        if tail.enforced.is_some() {
            return Err(never_unenforced(constraint, tail.enforced, position));
        }
        Ok(tail.deferral())
    }

    fn at_constraint_using_index(&self) -> bool {
        let words = match () {
            () if self.is_word("unique") => 1,
            () if self.is_word("primary") && self.is_word_at(1, "key") => 2,
            () => return false,
        };
        self.postgresql() && self.is_word_at(words, "using") && self.is_word_at(words + 1, "index")
    }

    /// `{UNIQUE | PRIMARY KEY} USING INDEX name`, which makes an index the table has its key.
    fn constraint_using_index(
        &mut self,
        name: Option<Name>,
        position: usize,
    ) -> SqlResult<ConstraintSpec> {
        let (kind, shown) = if self.take_word("unique") {
            (ConstraintKind::Unique(Vec::new()), "UNIQUE")
        } else {
            self.at += 2;
            (ConstraintKind::PrimaryKey(Vec::new()), "PRIMARY KEY")
        };
        self.at += 2;
        let index = self.name()?;
        Ok(ConstraintSpec {
            name,
            kind,
            position,
            column: None,
            using_index: Some(index),
            not_valid: false,
            no_inherit: false,
            not_enforced: false,
            without_overlaps: false,
            nulls_not_distinct: false,
            included: Vec::new(),
            deferral: self.key_deferral(shown)?,
        })
    }

    pub(super) fn constraint_tail(&mut self) -> SqlResult<ConstraintTail> {
        let mut tail = ConstraintTail::default();
        loop {
            if self.is_word("not") && self.is_word_at(1, "deferrable") {
                self.at += 2;
                tail.deferrable = Some(false);
                tail.states_deferral = true;
            } else if self.take_word("deferrable") {
                tail.deferrable = Some(true);
                tail.states_deferral = true;
            } else if self.take_word("initially") {
                tail.states_deferral = true;
                if self.take_word("deferred") {
                    tail.initially_deferred = true;
                } else {
                    self.expect_word("immediate")?;
                }
            } else if self.postgresql() && self.is_word("not") && self.is_word_at(1, "valid") {
                self.at += 2;
                tail.not_valid = true;
            } else if self.is_word("not") && self.is_word_at(1, "valid") {
                return Err(self.not_supported("NOT VALID constraints"));
            } else if self.is_word("no") && self.is_word_at(1, "inherit") {
                self.at += 2;
                tail.no_inherit = true;
            } else if (self.postgresql() || self.mysql())
                && (self.is_word("enforced")
                    || (self.is_word("not") && self.is_word_at(1, "enforced")))
            {
                if tail.enforced.is_some() {
                    return Err(SqlError::syntax(
                        "multiple ENFORCED/NOT ENFORCED clauses not allowed",
                        self.position(),
                    ));
                }
                tail.enforced = Some(!self.take_word("not"));
                self.expect_word("enforced")?;
            } else if self.oracle()
                && (self.is_word("enable")
                    || self.is_word("disable")
                    || self.is_word("validate")
                    || self.is_word("novalidate")
                    || self.is_word("rely")
                    || self.is_word("norely")
                    || (self.is_word("using") && self.is_word_at(1, "index")))
            {
                let states = self.oracle_constraint_state_list()?;
                if !states.enabled {
                    tail.enforced = Some(false);
                }
                tail.not_valid |= !states.validated;
                tail.using_index = states.using_index.or(tail.using_index);
            } else if self.sqlite() && self.is_word("on") && self.is_word_at(1, "conflict") {
                self.sqlite_conflict_clause()?;
            } else if self.skip_not_for_replication() {
            } else {
                if tail.initially_deferred && tail.deferrable == Some(false) {
                    return Err(SqlError::syntax(
                        "constraint declared INITIALLY DEFERRED must be DEFERRABLE",
                        self.position(),
                    ));
                }
                return Ok(tail);
            }
        }
    }

    pub(super) fn identity_options(&mut self) -> SqlResult<SequenceOptions> {
        let mut options = SequenceOptions::default();
        if !self.take(&TokenKind::LeftParen) {
            return Ok(options);
        }
        while !self.take(&TokenKind::RightParen) {
            if self.is_word("sequence") && self.is_word_at(1, "name") {
                self.at += 2;
                self.table_name()?;
                continue;
            }
            let more = self.sequence_options(false)?;
            if more == SequenceOptions::default() || more.owned_by.is_some() {
                return Err(self.unexpected());
            }
            options = merged_options(options, more);
        }
        Ok(options)
    }

    fn check_body(&mut self) -> SqlResult<ConstraintKind> {
        self.skip_not_for_replication();
        self.expect(&TokenKind::LeftParen)?;
        let start = self.position();
        let expr = self.expression()?;
        let end = self.tokens[self.at.saturating_sub(1)].end;
        self.expect(&TokenKind::RightParen)?;
        let text = self.text.get(start..end).unwrap_or("").to_owned();
        Ok(ConstraintKind::Check { expr, text })
    }

    pub(super) fn references_body(&mut self, columns: Vec<Name>) -> SqlResult<ForeignKeySpec> {
        let parent = self.table_name()?;
        let (parent_columns, parent_period) = if self.peek_kind() == &TokenKind::LeftParen {
            let (columns, period) = self.columns_with_period()?;
            (Some(columns), period)
        } else {
            (None, false)
        };
        let mut spec = ForeignKeySpec {
            columns,
            parent,
            parent_columns,
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
            deferrable: false,
            initially_deferred: false,
            match_full: false,
            delete_columns: Vec::new(),
            period: false,
            parent_period,
        };
        loop {
            if self.take_word("match") {
                if self.is_word("partial") || (self.is_word("full") && !self.postgresql()) {
                    return Err(self.not_supported("this MATCH type"));
                }
                spec.match_full = self.take_word("full");
                if !spec.match_full {
                    self.expect_word("simple")?;
                }
            } else if self.is_word("on")
                && (self.is_word_at(1, "delete") || self.is_word_at(1, "update"))
            {
                self.at += 1;
                let delete = self.take_word("delete");
                if !delete {
                    self.expect_word("update")?;
                }
                let action = self.referential_action()?;
                if delete {
                    if self.postgresql()
                        && matches!(
                            action,
                            ReferentialAction::SetNull | ReferentialAction::SetDefault
                        )
                        && self.peek_kind() == &TokenKind::LeftParen
                    {
                        spec.delete_columns = self.name_list()?;
                    }
                    spec.on_delete = action;
                } else {
                    spec.on_update = action;
                }
            } else if self.is_word("not") && self.is_word_at(1, "deferrable") {
                self.at += 2;
                spec.deferrable = false;
            } else if self.take_word("deferrable") {
                spec.deferrable = true;
            } else if self.take_word("initially") {
                if self.take_word("deferred") {
                    spec.initially_deferred = true;
                    spec.deferrable = true;
                } else {
                    self.expect_word("immediate")?;
                }
            } else {
                return Ok(spec);
            }
        }
    }

    fn referential_action(&mut self) -> SqlResult<ReferentialAction> {
        if self.take_word("cascade") {
            Ok(ReferentialAction::Cascade)
        } else if self.take_word("restrict") {
            Ok(ReferentialAction::Restrict)
        } else if self.take_word("no") {
            self.expect_word("action")?;
            Ok(ReferentialAction::NoAction)
        } else if self.take_word("set") {
            if self.take_word("null") {
                Ok(ReferentialAction::SetNull)
            } else {
                self.expect_word("default")?;
                Ok(ReferentialAction::SetDefault)
            }
        } else {
            Err(self.unexpected())
        }
    }

    pub(super) fn column_constraint(
        &mut self,
        column: &mut ColumnDefinition,
        name: Option<Name>,
    ) -> SqlResult<bool> {
        let position = self.position();
        let kind = if self.take_word("check") {
            self.check_body()?
        } else if self.take_word("references") {
            let key = self.references_body(vec![column.name.clone()])?;
            if self.mysql() {
                return Ok(true);
            }
            ConstraintKind::ForeignKey(key)
        } else {
            return Ok(false);
        };
        let tail = self.constraint_tail()?;
        let mut kind = kind;
        tail.apply_to(&mut kind);
        column.constraints.push(ConstraintSpec {
            name,
            kind,
            position,
            column: Some(column.name.clone()),
            using_index: None,
            not_valid: tail.not_valid,
            no_inherit: tail.no_inherit,
            not_enforced: tail.enforced == Some(false),
            without_overlaps: false,
            nulls_not_distinct: false,
            included: Vec::new(),
            deferral: Deferral::default(),
        });
        Ok(true)
    }

    fn signed_integer(&mut self) -> SqlResult<i64> {
        let position = self.position();
        let negative = self.take_operator("-");
        if !negative {
            self.take_operator("+");
        }
        let TokenKind::Integer(digits) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        self.at += 1;
        let text = if negative {
            format!("-{digits}")
        } else {
            (*digits).to_owned()
        };
        text.parse::<i64>().map_err(|_| {
            SqlError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("value \"{text}\" is out of range for type bigint"),
            )
            .at(position)
        })
    }

    fn oracle_bound(&mut self) -> SqlResult<Option<i64>> {
        match self.signed_integer() {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.state() == SqlState::NUMERIC_VALUE_OUT_OF_RANGE => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn sequence_options(&mut self, alter: bool) -> SqlResult<SequenceOptions> {
        let mut options = SequenceOptions::default();
        loop {
            if !self.oracle() && self.take_word("as") {
                let position = self.position();
                let sql_type = self.sql_type()?;
                options.sql_type = Some((sql_type, position));
            } else if self.take_word("increment") {
                self.take_word("by");
                self.mysql_option_equals();
                options.increment = Some(self.signed_integer()?);
            } else if self.take_word("minvalue") {
                self.mysql_option_equals();
                options.min = Some(if self.oracle() {
                    self.oracle_bound()?
                } else {
                    Some(self.signed_integer()?)
                });
            } else if self.take_word("maxvalue") {
                self.mysql_option_equals();
                options.max = Some(if self.oracle() {
                    self.oracle_bound()?
                } else {
                    Some(self.signed_integer()?)
                });
            } else if (self.oracle() || self.mysql()) && self.take_word("nominvalue") {
                options.min = Some(None);
            } else if (self.oracle() || self.mysql()) && self.take_word("nomaxvalue") {
                options.max = Some(None);
            } else if !self.oracle() && self.is_word("no") && self.is_word_at(1, "minvalue") {
                self.at += 2;
                options.min = Some(None);
            } else if !self.oracle() && self.is_word("no") && self.is_word_at(1, "maxvalue") {
                self.at += 2;
                options.max = Some(None);
            } else if !self.oracle() && self.is_word("no") && self.is_word_at(1, "cycle") {
                self.at += 2;
                options.cycle = Some(false);
            } else if self.take_word("start") {
                self.take_word("with");
                self.mysql_option_equals();
                if self.oracle() && self.is_word("limit") {
                    return Err(self.not_supported("START WITH LIMIT VALUE"));
                }
                options.start = Some(self.signed_integer()?);
            } else if alter && self.take_word("restart") {
                let with = self.take_word("with") || (self.mysql() && self.take_operator("="));
                options.restart = Some(
                    if with
                        || matches!(self.peek_kind(), TokenKind::Integer(_))
                        || self.is_operator("-")
                    {
                        Some(self.signed_integer()?)
                    } else {
                        None
                    },
                );
            } else if self.take_word("cache") {
                self.mysql_option_equals();
                options.cache = Some(self.signed_integer()?);
            } else if (self.oracle() || self.mysql()) && self.take_word("nocache") {
                options.cache = Some(1);
            } else if self.take_word("cycle") {
                options.cycle = Some(true);
            } else if (self.oracle() || self.mysql()) && self.take_word("nocycle") {
                options.cycle = Some(false);
            } else if self.oracle()
                && (self.take_word("order")
                    || self.take_word("noorder")
                    || self.take_word("keep")
                    || self.take_word("nokeep")
                    || self.take_word("noscale")
                    || self.take_word("scale")
                    || self.take_word("extend")
                    || self.take_word("noextend")
                    || self.take_word("noshard")
                    || self.take_word("global")
                    || self.take_word("session"))
            {
            } else if self.oracle() && self.is_word("shard") {
                return Err(self.not_supported("sharded sequences (SHARD)"));
            } else if !self.oracle() && self.take_word("owned") {
                self.expect_word("by")?;
                if self.take_word("none") {
                    options.owned_by = Some(None);
                } else {
                    let mut parts = vec![self.name()?];
                    while parts.len() < 3 && self.take(&TokenKind::Dot) {
                        parts.push(self.name()?);
                    }
                    let column = parts.pop().ok_or_else(|| self.unexpected())?;
                    let mut table = parts.pop().ok_or_else(|| self.unexpected())?;
                    if let Some(schema) = parts.pop() {
                        table = Name {
                            text: crate::schemas::written_qualified(&schema.text, &table.text),
                            position: schema.position,
                        };
                    }
                    options.owned_by = Some(Some((table, column)));
                }
            } else if self.mysql() && (self.is_word("engine") || self.is_word("comment")) {
                self.at += 1;
                self.mysql_option_equals();
                self.at += 1;
            } else {
                return Ok(options);
            }
        }
    }

    fn mysql_option_equals(&mut self) {
        if self.mysql() {
            let _ = self.take_operator("=");
        }
    }

    pub(super) fn create_sequence(&mut self) -> SqlResult<Statement> {
        self.expect_word("sequence")?;
        let if_not_exists = if !self.oracle() && self.take_word("if") {
            self.expect_word("not")?;
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = self.table_name()?;
        let options = self.sequence_options(false)?;
        Ok(Statement::CreateSequence(CreateSequence {
            name,
            if_not_exists,
            or_replace: false,
            options,
        }))
    }

    pub(super) fn alter_sequence(&mut self) -> SqlResult<Statement> {
        self.expect_word("sequence")?;
        let if_exists = if !self.oracle() && self.take_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = self.table_name()?;
        if !self.oracle() && self.take_word("owner") {
            return self.owner_to(
                crate::roles::ObjectKind::Sequence,
                name,
                if_exists,
                "ALTER SEQUENCE",
            );
        }
        if !self.oracle() && self.take_word("rename") {
            self.expect_word("to")?;
            let to = self.name()?;
            return Ok(Statement::AlterSequence(AlterSequence {
                name,
                if_exists,
                options: SequenceOptions::default(),
                rename: Some(to),
            }));
        }
        let options = self.sequence_options(true)?;
        Ok(Statement::AlterSequence(AlterSequence {
            name,
            if_exists,
            options,
            rename: None,
        }))
    }

    pub(super) fn drop_sequence(&mut self) -> SqlResult<Statement> {
        self.expect_word("sequence")?;
        let if_exists = if !self.oracle() && self.take_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let mut names = vec![self.table_name()?];
        while !self.oracle() && self.take(&TokenKind::Comma) {
            names.push(self.table_name()?);
        }
        let cascade = !self.oracle() && self.take_word("cascade");
        if !cascade && !self.oracle() {
            self.take_word("restrict");
        }
        Ok(Statement::DropSequence {
            names,
            if_exists,
            cascade,
        })
    }

    fn add_column_definition(&mut self) -> SqlResult<ColumnDefinition> {
        if self.sqlite() {
            let (column, _) = self.sqlite_column_definition()?;
            Ok(column)
        } else {
            self.column_definition()
        }
    }

    fn drop_behaviour(&mut self) -> bool {
        if self.take_word("cascade") {
            return true;
        }
        self.take_word("restrict");
        false
    }

    pub(super) fn alter_table(&mut self) -> SqlResult<Statement> {
        self.expect_word("table")?;
        let postgresql = self.postgresql();
        let if_exists = if postgresql && self.is_word("if") && self.is_word_at(1, "exists") {
            self.at += 2;
            true
        } else {
            false
        };
        let (name, only) = self.only_table_name()?;
        let mut actions = Vec::new();
        if self.sqlserver() && self.sqlserver_alter_system_versioning(&mut actions)? {
        } else if self.sqlserver() {
            self.sqlserver_alter_actions(&mut actions)?;
        } else if self.mysql() && self.alter_system_versioning(&mut actions) {
        } else {
            let mut algorithm = None;
            let mut lock = None;
            loop {
                check_action_count(&actions)?;
                if !self.mysql_online_option(&mut algorithm, &mut lock)? {
                    self.alter_action(&mut actions)?;
                }
                if self.sqlite() || !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            if super::indexes::mysql_online(algorithm.as_deref(), lock.as_deref())
                && let [AlterAction::AddIndex(index)] = actions.as_slice()
            {
                self.rowversion_column = None;
                return Ok(Statement::CreateIndex(crate::ast::CreateIndex {
                    index: index.clone(),
                    table: name,
                    only: false,
                    if_not_exists: false,
                    online: true,
                    sqlite_text: None,
                }));
            }
        }
        self.rowversion_column = None;
        Ok(Statement::AlterTable(AlterTable {
            name,
            only,
            if_exists,
            actions,
        }))
    }

    pub(super) fn alter_materialized_view(&mut self) -> SqlResult<Statement> {
        self.at += 3;
        let if_exists = self.is_word("if") && self.is_word_at(1, "exists");
        if if_exists {
            self.at += 2;
        }
        let name = self.table_name()?;
        let mut actions = Vec::new();
        loop {
            check_action_count(&actions)?;
            let depends =
                self.is_word("depends") || (self.is_word("no") && self.is_word_at(1, "depends"));
            if depends {
                self.take_word("no");
                self.expect_word("depends")?;
                self.expect_word("on")?;
                self.expect_word("extension")?;
                self.name()?;
                actions.push(AlterAction::Accepted);
            } else {
                self.alter_action(&mut actions)?;
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Statement::MaterializedView(
            crate::ast::MaterializedViewCommand::Alter(AlterTable {
                name,
                only: false,
                if_exists,
                actions,
            }),
        ))
    }

    fn sqlserver_alter_actions(&mut self, actions: &mut Vec<AlterAction>) -> SqlResult<()> {
        let checking = self.take_word("with");
        let checks_rows = checking && self.take_word("check");
        if checking && !checks_rows {
            self.expect_word("nocheck")?;
        }
        if self.is_word("check") || self.is_word("nocheck") {
            let change = ConstraintChange {
                enforced: Some(self.is_word("check")),
                validates: checks_rows,
                ..ConstraintChange::default()
            };
            self.at += 1;
            self.expect_word("constraint")?;
            if self.take_word("all") {
                actions.push(AlterAction::AlterConstraint { name: None, change });
                return Ok(());
            }
            loop {
                check_action_count(actions)?;
                actions.push(AlterAction::AlterConstraint {
                    name: Some(self.name()?),
                    change,
                });
                if !self.take(&TokenKind::Comma) {
                    return Ok(());
                }
            }
        }
        if checking || self.is_word("add") {
            self.expect_word("add")?;
            let first = actions.len();
            loop {
                check_action_count(actions)?;
                self.sqlserver_add_item(actions)?;
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            for action in actions.iter_mut().skip(first) {
                if let AlterAction::AddConstraint(spec) = action
                    && matches!(
                        spec.kind,
                        ConstraintKind::Check { .. } | ConstraintKind::ForeignKey(_)
                    )
                {
                    spec.not_valid = checking && !checks_rows;
                }
            }
            return Ok(());
        }
        if self.take_word("drop") {
            return self.sqlserver_drop_items(actions);
        }
        if self.take_word("alter") {
            self.expect_word("column")?;
            let column = self.name()?;
            let sql_type = self.sql_type()?;
            if self.take_word("collate") {
                self.label()?;
            }
            let not_null = if self.take_word("not") {
                self.expect_word("null")?;
                true
            } else {
                self.take_word("null");
                false
            };
            actions.push(AlterAction::SetType {
                column: column.clone(),
                sql_type,
                using: None,
            });
            actions.push(AlterAction::SetNotNull { column, not_null });
            return Ok(());
        }
        if self.is_word("set") && self.peek_kind_at(1) == &TokenKind::LeftParen {
            self.at += 2;
            self.expect_word("lock_escalation")?;
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            self.label()?;
            self.expect(&TokenKind::RightParen)?;
            actions.push(AlterAction::Accepted);
            return Ok(());
        }
        Err(self.unexpected())
    }

    fn sqlserver_add_item(&mut self, actions: &mut Vec<AlterAction>) -> SqlResult<()> {
        if self.sqlserver_add_system_period(actions)? {
            return Ok(());
        }
        let position = self.position();
        let named_default = self.is_word("constraint") && self.is_word_at(2, "default");
        if !named_default && !self.is_word("default") {
            return self.add_action(actions, position);
        }
        if named_default {
            self.at += 1;
            self.name()?;
        }
        self.expect_word("default")?;
        let start = self.position();
        let default = self.binary_operand()?;
        let end = self.tokens[self.at.saturating_sub(1)].end;
        let source = self.text.get(start..end).unwrap_or("").to_owned();
        self.expect_word("for")?;
        let column = self.name()?;
        actions.push(AlterAction::AddDefault {
            column,
            default,
            source,
            position: start,
        });
        Ok(())
    }

    fn sqlserver_drop_items(&mut self, actions: &mut Vec<AlterAction>) -> SqlResult<()> {
        let mut columns = false;
        loop {
            check_action_count(actions)?;
            if self.take_word("column") {
                columns = true;
            } else if self.take_word("constraint") {
                columns = false;
            }
            let if_exists = self.is_word("if") && self.is_word_at(1, "exists");
            if if_exists {
                self.at += 2;
            }
            let name = self.name()?;
            actions.push(if columns {
                AlterAction::DropColumn {
                    name,
                    if_exists,
                    cascade: false,
                }
            } else {
                AlterAction::DropConstraint {
                    name,
                    if_exists,
                    cascade: false,
                }
            });
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.skip_index_options()
    }

    fn alter_action(&mut self, actions: &mut Vec<AlterAction>) -> SqlResult<()> {
        let position = self.position();
        if self.partition_alter_action(actions)? {
            return Ok(());
        }
        if self.take_word("rename") {
            return self.rename_action(actions);
        }
        if self.sqlite() && !(self.is_word("add") || self.is_word("drop")) {
            return Err(self.unexpected());
        }
        if self.take_word("add") {
            return self.add_action(actions, position);
        }
        if self.take_word("drop") {
            return self.drop_action(actions, position);
        }
        if self.at_constraint_change() {
            actions.push(self.constraint_change()?);
            return Ok(());
        }
        if (self.postgresql() || self.mysql()) && self.take_word("alter") {
            self.take_word("column");
            let column = self.name()?;
            actions.push(self.alter_column_action(column)?);
            return Ok(());
        }
        if self.postgresql() && self.take_word("owner") {
            self.expect_word("to")?;
            let owner = self.role_spec()?;
            actions.push(AlterAction::OwnerTo(owner));
            return Ok(());
        }
        if self.postgresql() && self.is_word("set") && self.is_word_at(1, "tablespace") {
            self.at += 2;
            let space = self.name()?;
            self.check_tablespace(&space)?;
            self.take_word("nowait");
            actions.push(AlterAction::Accepted);
            return Ok(());
        }
        if self.postgresql() && self.take_word("inherit") {
            actions.push(AlterAction::Inherit(self.table_name()?));
            return Ok(());
        }
        if self.postgresql() && self.is_word("no") && self.is_word_at(1, "inherit") {
            self.at += 2;
            actions.push(AlterAction::NoInherit(self.table_name()?));
            return Ok(());
        }
        if self.postgresql() && self.take_word("of") {
            let (type_oid, _) = self.composite_type()?;
            actions.push(AlterAction::OfType { type_oid, position });
            return Ok(());
        }
        if self.postgresql() && self.is_word("not") && self.is_word_at(1, "of") {
            self.at += 2;
            actions.push(AlterAction::NotOfType(position));
            return Ok(());
        }
        if self.postgresql()
            && self.is_word("set")
            && (self.is_word_at(1, "logged") || self.is_word_at(1, "unlogged"))
        {
            self.at += 1;
            let unlogged = self.take_word("unlogged");
            if !unlogged {
                self.expect_word("logged")?;
            }
            actions.push(AlterAction::SetUnlogged(unlogged));
            return Ok(());
        }
        if self.postgresql() && self.is_word("attach") && self.is_word_at(1, "partition") {
            self.at += 2;
            let partition = self.table_name()?;
            let bound = self.partition_bound()?;
            actions.push(AlterAction::AttachPartition { partition, bound });
            return Ok(());
        }
        if self.postgresql() && self.is_word("detach") && self.is_word_at(1, "partition") {
            self.at += 2;
            let partition = self.table_name()?;
            if !self.take_word("concurrently") {
                self.take_word("finalize");
            }
            actions.push(AlterAction::DetachPartition(partition));
            return Ok(());
        }
        if self.postgresql() && self.take_word("validate") {
            self.expect_word("constraint")?;
            actions.push(AlterAction::ValidateConstraint(self.name()?));
            return Ok(());
        }
        if self.postgresql()
            && (self.is_word("set") || self.is_word("reset"))
            && self.peek_kind_at(1) == &TokenKind::LeftParen
        {
            let setting = self.take_word("set");
            if !setting {
                self.expect_word("reset")?;
            }
            self.expect(&TokenKind::LeftParen)?;
            let mut changes = Vec::new();
            loop {
                let mut name = self.label()?.to_ascii_lowercase();
                if self.take(&TokenKind::Dot) {
                    name = format!("{name}.{}", self.label()?.to_ascii_lowercase());
                }
                let value = if setting {
                    if !self.take_operator("=") {
                        return Err(self.unexpected());
                    }
                    let value = match self.peek_kind() {
                        TokenKind::String(text) | TokenKind::Word(text) => text.to_string(),
                        TokenKind::Integer(digits) => (*digits).to_owned(),
                        _ => return Err(self.unexpected()),
                    };
                    self.at += 1;
                    Some(value)
                } else {
                    None
                };
                changes.push((name, value));
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
            actions.push(AlterAction::TableSettings(changes));
            return Ok(());
        }
        if self.postgresql() && self.is_word("set") && self.is_word_at(1, "schema") {
            self.at += 2;
            let schema = self.name()?;
            actions.push(AlterAction::SetSchema(crate::schemas::schema_named(
                &schema.text,
                schema.position,
            )?));
            return Ok(());
        }
        if self.mysql() && (self.is_word("modify") || self.is_word("change")) {
            let change = self.take_word("change");
            if !change {
                self.at += 1;
            }
            self.take_word("column");
            let old_name = if change { Some(self.name()?) } else { None };
            let column = self.column_definition()?;
            let moved = column.name.clone();
            let placement = self.column_placement()?;
            actions.push(AlterAction::Redefine {
                old_name: old_name.unwrap_or_else(|| column.name.clone()),
                column,
            });
            if let Some(placement) = placement {
                actions.push(AlterAction::MoveColumn {
                    column: moved,
                    placement,
                });
            }
            return Ok(());
        }
        if self.mysql() && self.take_word("auto_increment") {
            self.take_operator("=");
            self.signed_integer()?;
            actions.push(AlterAction::Accepted);
            return Ok(());
        }
        if self.oracle()
            && (self.is_word("enable") || self.is_word("disable") || self.is_word("modify"))
            && let Some(change) = self.oracle_constraint_change()?
        {
            actions.push(change);
            return Ok(());
        }
        if self.oracle() && self.take_word("rekey") {
            if self.take_word("using") {
                self.oracle_encryption_algorithm()?;
            }
            self.take_encryption_integrity()?;
            actions.push(AlterAction::RekeyColumns);
            return Ok(());
        }
        if self.oracle() && self.take_word("modify") {
            let parenthesized = self.take(&TokenKind::LeftParen);
            loop {
                let column = self.name()?;
                self.oracle_modify(column, actions)?;
                if !parenthesized || !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            if parenthesized {
                self.expect(&TokenKind::RightParen)?;
            }
            return Ok(());
        }
        Err(self.unexpected())
    }

    fn at_constraint_change(&self) -> bool {
        self.is_word("alter")
            && ((self.postgresql() && self.is_word_at(1, "constraint"))
                || (self.mysql()
                    && (self.is_word_at(1, "constraint") || self.is_word_at(1, "check"))))
    }

    /// `ALTER CONSTRAINT name ...`, or MySQL's `ALTER {CONSTRAINT | CHECK} name [NOT] ENFORCED`.
    fn constraint_change(&mut self) -> SqlResult<AlterAction> {
        self.at += 2;
        let name = Some(self.name()?);
        if self.mysql() {
            let enforced = Some(!self.take_word("not"));
            self.expect_word("enforced")?;
            return Ok(AlterAction::AlterConstraint {
                name,
                change: ConstraintChange {
                    enforced,
                    validates: true,
                    ..ConstraintChange::default()
                },
            });
        }
        let position = self.position();
        let tail = self.constraint_tail()?;
        if tail.not_valid {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "constraints cannot be altered to be NOT VALID",
            )
            .at(position));
        }
        let inherited = (tail.no_inherit || self.take_word("inherit")).then_some(!tail.no_inherit);
        Ok(AlterAction::AlterConstraint {
            name,
            change: ConstraintChange {
                deferral: tail.states_deferral.then(|| tail.deferral()),
                enforced: tail.enforced,
                validates: true,
                inherited,
            },
        })
    }

    /// `{ENABLE | DISABLE} [VALIDATE | NOVALIDATE] CONSTRAINT name`, or `MODIFY CONSTRAINT name`
    /// with the same words after it. `None` when the statement changes something else.
    fn oracle_constraint_change(&mut self) -> SqlResult<Option<AlterAction>> {
        let modifies = self.is_word("modify");
        let state = usize::from(
            !modifies && (self.is_word_at(1, "validate") || self.is_word_at(1, "novalidate")),
        );
        if !self.is_word_at(1 + state, "constraint") {
            return Ok(None);
        }
        let before = if modifies {
            self.at += 1;
            None
        } else {
            Some(self.oracle_constraint_state_list()?)
        };
        self.expect_word("constraint")?;
        let name = Some(self.name()?);
        let after = self.oracle_constraint_state_list()?;
        self.take_word("cascade");
        let states = before.unwrap_or(after);
        Ok(Some(AlterAction::AlterConstraint {
            name,
            change: ConstraintChange {
                enforced: Some(states.enabled),
                validates: states.validated,
                ..ConstraintChange::default()
            },
        }))
    }

    /// What follows `ENCRYPT` on a column: `[USING 'algorithm'] [IDENTIFIED BY password]
    /// ['integrity algorithm'] [[NO] SALT]`. The engine encrypts with AES-256-GCM whichever AES key
    /// length is named.
    pub(super) fn oracle_column_encryption(
        &mut self,
    ) -> SqlResult<crate::column_encryption::ColumnEncryption> {
        use crate::column_encryption::ColumnEncryption;
        if self.take_word("using") {
            self.oracle_encryption_algorithm()?;
        }
        if self.is_word("identified") {
            return Err(SqlError::not_supported("a column key made from a password")
                .with_hint("Leave out IDENTIFIED BY: each encrypted column gets a random key, kept in the database's key store.")
                .at(self.position()));
        }
        self.take_encryption_integrity()?;
        if self.take_word("salt") {
            return Ok(ColumnEncryption::Randomized);
        }
        if self.is_word("no") && self.is_word_at(1, "salt") {
            self.at += 2;
            return Ok(ColumnEncryption::Deterministic);
        }
        Ok(ColumnEncryption::Randomized)
    }

    pub(super) fn oracle_encryption_algorithm(&mut self) -> SqlResult<()> {
        let position = self.position();
        let TokenKind::String(name) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let known = ["aes128", "aes192", "aes256"].contains(&name.to_ascii_lowercase().as_str());
        let name = name.to_string();
        self.at += 1;
        match known {
            true => Ok(()),
            false => Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("\"{name}\" is not an encryption algorithm EggDB uses"),
            )
            .with_hint("Use AES256, AES192 or AES128; each is stored with AES-256.")
            .with_oracle_code(28330)
            .at(position)),
        }
    }

    fn take_encryption_integrity(&mut self) -> SqlResult<()> {
        let TokenKind::String(name) = self.peek_kind() else {
            return Ok(());
        };
        if !["sha-1", "sha-256", "nomac"].contains(&name.to_ascii_lowercase().as_str()) {
            return Err(self.unexpected());
        }
        self.at += 1;
        Ok(())
    }

    fn oracle_modify(&mut self, column: Name, actions: &mut Vec<AlterAction>) -> SqlResult<()> {
        let mut changed = false;
        let mut given = None;
        if !self.is_word("default")
            && !self.is_word("not")
            && !self.is_word("null")
            && !self.is_word("constraint")
            && !self.is_word("encrypt")
            && !self.is_word("decrypt")
            && matches!(self.peek_kind(), TokenKind::Word(_))
        {
            let sql_type = self.sql_type()?;
            actions.push(AlterAction::SetType {
                column: column.clone(),
                sql_type,
                using: None,
            });
            changed = true;
        }
        loop {
            if self.take_word("default") {
                let start = self.position();
                let expr = self.binary_operand()?;
                let end = self.tokens[self.at.saturating_sub(1)].end;
                let source = self.text.get(start..end).unwrap_or("").to_owned();
                actions.push(AlterAction::SetDefault {
                    column: column.clone(),
                    default: Some((expr, source)),
                });
            } else if self.take_word("encrypt") {
                let asked = self.oracle_column_encryption()?;
                actions.push(AlterAction::EngineColumnOption {
                    column: column.clone(),
                    option: EngineColumnOption::Encrypted(Some(asked)),
                });
            } else if self.take_word("decrypt") {
                actions.push(AlterAction::EngineColumnOption {
                    column: column.clone(),
                    option: EngineColumnOption::Encrypted(None),
                });
            } else if self.take_word("constraint") {
                given = Some(self.name()?);
                continue;
            } else if self.take_word("not") {
                self.expect_word("null")?;
                let states = self.oracle_constraint_state_list()?;
                let named = given.take();
                actions.push(
                    if states.enabled && (named.is_some() || !states.validated) {
                        AlterAction::AddConstraint(ConstraintSpec {
                            name: named,
                            not_valid: !states.validated,
                            ..crate::not_null_constraints::named("", column.clone(), false)
                        })
                    } else {
                        AlterAction::SetNotNull {
                            column: column.clone(),
                            not_null: states.enabled,
                        }
                    },
                );
            } else if self.take_word("null") {
                self.oracle_constraint_states()?;
                actions.push(AlterAction::SetNotNull {
                    column: column.clone(),
                    not_null: false,
                });
            } else if changed {
                return Ok(());
            } else {
                return Err(self.unexpected());
            }
            changed = true;
        }
    }

    fn rename_action(&mut self, actions: &mut Vec<AlterAction>) -> SqlResult<()> {
        if self.take_word("to") || (self.mysql() && self.take_word("as")) {
            actions.push(AlterAction::RenameTable(self.table_name()?));
            return Ok(());
        }
        if self.postgresql() && self.take_word("constraint") {
            let from = self.name()?;
            self.expect_word("to")?;
            let to = self.name()?;
            actions.push(AlterAction::RenameConstraint { from, to });
            return Ok(());
        }
        if self.mysql() && (self.take_word("index") || self.take_word("key")) {
            let from = self.name()?;
            self.expect_word("to")?;
            let to = self.name()?;
            actions.push(AlterAction::RenameIndex { from, to });
            return Ok(());
        }
        if self.is_word("constraint") {
            return Err(self.not_supported("RENAME CONSTRAINT"));
        }
        let column_word = self.take_word("column");
        if !column_word && (self.mysql() || self.oracle()) {
            if self.mysql() && !self.is_word("to") {
                actions.push(AlterAction::RenameTable(self.table_name()?));
                return Ok(());
            }
            return Err(self.unexpected());
        }
        let from = self.name()?;
        self.expect_word("to")?;
        let to = self.name()?;
        actions.push(AlterAction::RenameColumn { from, to });
        Ok(())
    }

    fn add_action(&mut self, actions: &mut Vec<AlterAction>, position: usize) -> SqlResult<()> {
        if self.sqlite() {
            self.take_word("column");
            let start = self.tokens.get(self.at).map_or(0, |token| token.start);
            let column = self.add_column_definition()?;
            actions.push(AlterAction::AddColumn {
                column,
                if_not_exists: false,
                sqlite_text: Some(self.slice(start, self.previous_end())),
            });
            return Ok(());
        }
        let constraint_name = if self.take_word("constraint") {
            if self.mysql()
                && (self.is_word("primary")
                    || self.is_word("unique")
                    || self.is_word("foreign")
                    || self.is_word("check"))
            {
                None
            } else {
                Some(self.name()?)
            }
        } else {
            None
        };
        if constraint_name.is_some()
            || self.is_word("primary")
            || self.is_word("unique")
            || self.at_table_constraint()
            || self.at_exclusion_constraint()
        {
            let spec = self.table_constraint_body(constraint_name, position)?;
            actions.push(AlterAction::AddConstraint(spec));
            return Ok(());
        }
        if self.mysql()
            && let Some(index) = self.mysql_index_entry()?
        {
            actions.push(AlterAction::AddIndex(index));
            return Ok(());
        }
        if self.oracle() && self.take(&TokenKind::LeftParen) {
            loop {
                check_action_count(actions)?;
                let element = self.position();
                if self.is_word("constraint")
                    || self.is_word("primary")
                    || self.is_word("unique")
                    || self.is_word("foreign")
                    || self.is_word("check")
                {
                    let name = if self.take_word("constraint") {
                        Some(self.name()?)
                    } else {
                        None
                    };
                    let spec = self.table_constraint_body(name, element)?;
                    actions.push(AlterAction::AddConstraint(spec));
                } else {
                    let column = self.column_definition()?;
                    actions.push(AlterAction::AddColumn {
                        column,
                        if_not_exists: false,
                        sqlite_text: None,
                    });
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
            return Ok(());
        }
        if !self.oracle() {
            self.take_word("column");
        }
        let if_not_exists = if self.postgresql() && self.is_word("if") && self.is_word_at(1, "not")
        {
            self.at += 2;
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let column = self.add_column_definition()?;
        let moved = column.name.clone();
        let placement = self.column_placement()?;
        actions.push(AlterAction::AddColumn {
            column,
            if_not_exists,
            sqlite_text: None,
        });
        if let Some(placement) = placement {
            actions.push(AlterAction::MoveColumn {
                column: moved,
                placement,
            });
        }
        Ok(())
    }

    fn column_placement(&mut self) -> SqlResult<Option<ColumnPlacement>> {
        if !self.mysql() {
            return Ok(None);
        }
        if self.take_word("first") {
            return Ok(Some(ColumnPlacement::First));
        }
        if self.take_word("after") {
            return Ok(Some(ColumnPlacement::After(self.name()?)));
        }
        Ok(None)
    }

    fn drop_action(&mut self, actions: &mut Vec<AlterAction>, position: usize) -> SqlResult<()> {
        if self.sqlite() {
            self.take_word("column");
            let name = self.name()?;
            actions.push(AlterAction::DropColumn {
                name,
                if_exists: false,
                cascade: false,
            });
            return Ok(());
        }
        if (self.mysql() || self.oracle()) && self.is_word("primary") {
            self.at += 1;
            self.expect_word("key")?;
            if self.oracle() {
                self.take_word("cascade");
            }
            actions.push(AlterAction::DropPrimaryKey(position));
            return Ok(());
        }
        let mysql_kind = self.mysql()
            && if self.take_word("foreign") {
                self.expect_word("key")?;
                true
            } else {
                self.take_word("check") || self.take_word("index") || self.take_word("key")
            };
        if mysql_kind || self.take_word("constraint") {
            let if_exists =
                if self.postgresql() && self.is_word("if") && self.is_word_at(1, "exists") {
                    self.at += 2;
                    true
                } else {
                    false
                };
            let name = self.name()?;
            let cascade = self.drop_behaviour();
            actions.push(AlterAction::DropConstraint {
                name,
                if_exists,
                cascade,
            });
            return Ok(());
        }
        if self.oracle() && self.take(&TokenKind::LeftParen) {
            loop {
                let name = self.name()?;
                actions.push(AlterAction::DropColumn {
                    name,
                    if_exists: false,
                    cascade: false,
                });
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
            if self.take_word("cascade") {
                self.expect_word("constraints")?;
            }
            return Ok(());
        }
        if self.oracle() {
            self.expect_word("column")?;
        } else {
            self.take_word("column");
        }
        let if_exists = if self.postgresql() && self.is_word("if") && self.is_word_at(1, "exists") {
            self.at += 2;
            true
        } else {
            false
        };
        let name = self.name()?;
        let cascade = if self.oracle() {
            self.take_word("cascade") && self.expect_word("constraints").is_ok()
        } else {
            self.drop_behaviour()
        };
        actions.push(AlterAction::DropColumn {
            name,
            if_exists,
            cascade,
        });
        Ok(())
    }

    pub(super) fn alter_column_action(&mut self, column: Name) -> SqlResult<AlterAction> {
        if self.take_word("set") {
            if self.take_word("default") {
                let start = self.position();
                let expr = self.binary_operand()?;
                let end = self.tokens[self.at.saturating_sub(1)].end;
                let source = if self.mysql() {
                    super::mysql::postgresql_source(&expr).ok_or_else(|| {
                        SqlError::not_supported("a DEFAULT other than a constant").at(start)
                    })?
                } else {
                    self.text.get(start..end).unwrap_or("").to_owned()
                };
                return Ok(AlterAction::SetDefault {
                    column,
                    default: Some((expr, source)),
                });
            }
            if self.postgresql() && self.take_word("not") {
                self.expect_word("null")?;
                return Ok(AlterAction::SetNotNull {
                    column,
                    not_null: true,
                });
            }
            if self.postgresql() && self.take_word("data") {
                self.expect_word("type")?;
                return self.set_type_action(column);
            }
            if self.postgresql() && self.at_identity_option() {
                return self.alter_identity_action(column, true);
            }
            if self.postgresql()
                && self.peek_kind() == &TokenKind::LeftParen
                && self.is_word_at(1, "eggdb")
            {
                return self.engine_column_option(column);
            }
            if self.postgresql() && self.take_word("expression") {
                self.expect_word("as")?;
                let position = self.position();
                self.expect(&TokenKind::LeftParen)?;
                let start = self.position();
                let expr = self.expression()?;
                let end = self.previous_end();
                let text = self
                    .text_without_column_qualifiers(&expr, start, end)
                    .trim()
                    .to_owned();
                self.expect(&TokenKind::RightParen)?;
                return Ok(AlterAction::SetExpression {
                    column,
                    generation: crate::ast::GenerationSpec {
                        expr,
                        text,
                        stored: true,
                        type_given: true,
                        dialect: None,
                        position,
                    },
                });
            }
            return Err(self.unexpected());
        }
        if self.take_word("drop") {
            if self.postgresql() && self.take_word("expression") {
                let if_exists = if self.take_word("if") {
                    self.expect_word("exists")?;
                    true
                } else {
                    false
                };
                return Ok(AlterAction::DropExpression { column, if_exists });
            }
            if self.take_word("default") {
                return Ok(AlterAction::SetDefault {
                    column,
                    default: None,
                });
            }
            if self.postgresql() && self.take_word("not") {
                self.expect_word("null")?;
                return Ok(AlterAction::SetNotNull {
                    column,
                    not_null: false,
                });
            }
            if self.postgresql() && self.take_word("identity") {
                let if_exists = if self.take_word("if") {
                    self.expect_word("exists")?;
                    true
                } else {
                    false
                };
                return Ok(AlterAction::DropIdentity { column, if_exists });
            }
            return Err(self.unexpected());
        }
        if self.postgresql() && self.is_word("restart") {
            return self.alter_identity_action(column, false);
        }
        if self.postgresql() && self.take_word("type") {
            return self.set_type_action(column);
        }
        if self.postgresql() && self.is_word("add") && self.is_word_at(1, "generated") {
            self.at += 2;
            return self.add_identity_action(column);
        }
        Err(self.unexpected())
    }

    fn engine_column_option(&mut self, column: Name) -> SqlResult<AlterAction> {
        self.expect(&TokenKind::LeftParen)?;
        self.expect_word("eggdb")?;
        self.expect(&TokenKind::Dot)?;
        let position = self.position();
        let name = self.label()?.to_ascii_lowercase();
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        let value = match self.peek_kind() {
            TokenKind::String(text) | TokenKind::Word(text) => text.to_string(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        self.expect(&TokenKind::RightParen)?;
        let option = match (name.as_str(), value.to_ascii_lowercase().as_str()) {
            ("auto_increment", value) => auto_increment_option(value),
            ("on_update_current_timestamp", "true" | "on") => {
                Some(EngineColumnOption::StampOnUpdate(true))
            }
            ("on_update_current_timestamp", "false" | "off") => {
                Some(EngineColumnOption::StampOnUpdate(false))
            }
            ("encrypted", asked) => encryption_option(asked, &value),
            ("destroy_key_of", _) => Some(EngineColumnOption::DestroyTenantKey(value.clone())),
            _ => None,
        };
        let option = option.ok_or_else(|| {
            SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("\"{value}\" is not a value of the column option eggdb.{name}"),
            )
            .with_hint("EggDB has eggdb.auto_increment = '<seed> <increment> [always | by default | by default on null]', eggdb.on_update_current_timestamp = true or false, eggdb.encrypted = 'on', 'deterministic', 'per <column>' or 'off', and eggdb.destroy_key_of = '<tenant>'.")
            .at(position)
        })?;
        Ok(AlterAction::EngineColumnOption { column, option })
    }

    fn add_identity_action(&mut self, column: Name) -> SqlResult<AlterAction> {
        let generation = if self.take_word("always") {
            IdentityGeneration::Always
        } else {
            self.expect_word("by")?;
            self.expect_word("default")?;
            IdentityGeneration::ByDefault
        };
        self.expect_word("as")?;
        if self.peek_kind() == &TokenKind::LeftParen {
            return Err(self.not_supported("generated columns"));
        }
        self.expect_word("identity")?;
        let mut sequence = None;
        let mut options = SequenceOptions::default();
        if self.take(&TokenKind::LeftParen) {
            while !self.take(&TokenKind::RightParen) {
                if sequence.is_none() && self.is_word("sequence") && self.is_word_at(1, "name") {
                    self.at += 2;
                    sequence = Some(self.table_name()?);
                    continue;
                }
                let more = self.sequence_options(false)?;
                if more == SequenceOptions::default() || more.owned_by.is_some() {
                    return Err(self.unexpected());
                }
                options = merged_options(options, more);
            }
        }
        Ok(AlterAction::AddIdentity {
            column,
            generation,
            sequence,
            options,
        })
    }

    fn at_identity_option(&self) -> bool {
        [
            "generated",
            "increment",
            "start",
            "minvalue",
            "maxvalue",
            "cache",
            "cycle",
        ]
        .iter()
        .any(|word| self.is_word(word))
            || (self.is_word("no")
                && ["minvalue", "maxvalue", "cycle"]
                    .iter()
                    .any(|word| self.is_word_at(1, word)))
    }

    fn at_set_identity_option(&mut self) -> bool {
        if !self.is_word("set") {
            return false;
        }
        let at = self.at;
        self.at += 1;
        let option = self.at_identity_option();
        self.at = at;
        option
    }

    fn alter_identity_action(&mut self, column: Name, after_set: bool) -> SqlResult<AlterAction> {
        let mut generation = None;
        let mut options = SequenceOptions::default();
        let mut pending_set = after_set;
        loop {
            let set_option = !pending_set && self.at_set_identity_option();
            if pending_set || set_option {
                if set_option {
                    self.at += 1;
                }
                pending_set = false;
                if self.take_word("generated") {
                    generation = Some(if self.take_word("always") {
                        IdentityGeneration::Always
                    } else {
                        self.expect_word("by")?;
                        self.expect_word("default")?;
                        IdentityGeneration::ByDefault
                    });
                } else {
                    let more = self.sequence_options(false)?;
                    if more == SequenceOptions::default() {
                        return Err(self.unexpected());
                    }
                    options = merged_options(options, more);
                }
            } else if self.take_word("restart") {
                let with = self.take_word("with");
                options.restart = Some(
                    if with
                        || matches!(self.peek_kind(), TokenKind::Integer(_))
                        || self.is_operator("-")
                    {
                        Some(self.signed_integer()?)
                    } else {
                        None
                    },
                );
            } else {
                break;
            }
        }
        if generation.is_none() && options == SequenceOptions::default() {
            return Err(self.unexpected());
        }
        Ok(AlterAction::AlterIdentity {
            column,
            generation,
            options,
        })
    }

    fn set_type_action(&mut self, column: Name) -> SqlResult<AlterAction> {
        let sql_type = self.sql_type()?;
        if self.is_word("collate") {
            return Err(self.not_supported("ALTER COLUMN TYPE with COLLATE"));
        }
        let using = if self.take_word("using") {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(AlterAction::SetType {
            column,
            sql_type,
            using,
        })
    }
}

fn check_action_count(actions: &[AlterAction]) -> SqlResult<()> {
    if actions.len() >= MAX_ALTER_ACTIONS {
        return Err(SqlError::new(
            SqlState::STATEMENT_TOO_COMPLEX,
            format!("ALTER TABLE takes at most {MAX_ALTER_ACTIONS} actions"),
        ));
    }
    Ok(())
}

fn merged_options(earlier: SequenceOptions, later: SequenceOptions) -> SequenceOptions {
    SequenceOptions {
        sql_type: later.sql_type.or(earlier.sql_type),
        increment: later.increment.or(earlier.increment),
        min: later.min.or(earlier.min),
        max: later.max.or(earlier.max),
        start: later.start.or(earlier.start),
        restart: later.restart.or(earlier.restart),
        cache: later.cache.or(earlier.cache),
        cycle: later.cycle.or(earlier.cycle),
        owned_by: later.owned_by.or(earlier.owned_by),
    }
}
