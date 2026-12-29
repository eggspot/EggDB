use super::{Level, Parser};
use crate::ast::{
    AggregateFunction, BinaryOperator, ColumnDefinition, Expr, ExprKind, GeneratedTable, Literal,
    Name, ORACLE_COLLECTION_TABLE, OrderItem, SelectItem, SequenceOptions, Statement,
    TableFunction, TableReference, UnaryOperator,
};
use crate::encoding::{IdentitySeed, integer_type_range};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::children;
use crate::lexer::{TokenKind, swap_uniform_case};
use crate::oracle_collections;
use crate::oracle_intervals::{DEFAULT_LEADING_PRECISION, IntervalField, MAX_PRECISION, Qualifier};
use crate::settings::Settings;
use crate::types::{SqlType, Value};
use crate::window::{
    ValueTreatment, WindowCall, WindowDefinition, WindowFunction, WindowReference,
};

/// The Oracle Database release whose documented behaviour EggDB's Oracle dialect follows.
pub const ORACLE_COMPATIBLE_VERSION: &str = "23ai";

const MAX_DECODE_ARGUMENTS: usize = 255;

pub(crate) fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "access"
            | "add"
            | "all"
            | "alter"
            | "and"
            | "any"
            | "as"
            | "asc"
            | "audit"
            | "between"
            | "by"
            | "char"
            | "check"
            | "cluster"
            | "column"
            | "comment"
            | "compress"
            | "connect"
            | "create"
            | "current"
            | "date"
            | "decimal"
            | "default"
            | "delete"
            | "desc"
            | "distinct"
            | "drop"
            | "else"
            | "exclusive"
            | "exists"
            | "file"
            | "float"
            | "for"
            | "from"
            | "grant"
            | "group"
            | "having"
            | "identified"
            | "immediate"
            | "in"
            | "increment"
            | "index"
            | "initial"
            | "insert"
            | "integer"
            | "intersect"
            | "into"
            | "is"
            | "level"
            | "like"
            | "lock"
            | "long"
            | "maxextents"
            | "minus"
            | "mlslabel"
            | "mode"
            | "modify"
            | "noaudit"
            | "nocompress"
            | "not"
            | "nowait"
            | "null"
            | "number"
            | "of"
            | "offline"
            | "on"
            | "online"
            | "option"
            | "or"
            | "order"
            | "pctfree"
            | "prior"
            | "public"
            | "raw"
            | "rename"
            | "resource"
            | "revoke"
            | "row"
            | "rowid"
            | "rownum"
            | "rows"
            | "select"
            | "session"
            | "set"
            | "share"
            | "size"
            | "smallint"
            | "start"
            | "successful"
            | "synonym"
            | "sysdate"
            | "table"
            | "then"
            | "to"
            | "trigger"
            | "uid"
            | "union"
            | "unique"
            | "update"
            | "user"
            | "validate"
            | "values"
            | "varchar"
            | "varchar2"
            | "view"
            | "whenever"
            | "where"
            | "with"
    )
}

pub(super) fn is_clause_word(word: &str) -> bool {
    matches!(word, "minus" | "connect" | "start" | "model" | "pivot")
}

pub(super) fn is_dictionary_name(name: &str) -> bool {
    crate::oracle_dictionary::OracleRelation::named(name).is_some()
}

fn literal(literal: Literal, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(literal),
        position,
    }
}

const CONVERSIONS_WITH_DEFAULT: [&str; 6] = [
    "oracle_to_date",
    "oracle_to_number",
    "oracle_to_timestamp",
    "oracle_to_timestamp_tz",
    "oracle_to_dsinterval",
    "oracle_to_yminterval",
];

fn oracle_function(name: &'static str, arguments: Vec<Expr>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::OracleFunction { name, arguments },
        position,
    }
}

fn function(name: &str, arguments: Vec<Expr>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: name.to_owned(),
            arguments,
        },
        position,
    }
}

pub(super) fn concatenation(left: Expr, right: Expr) -> Expr {
    let position = left.position;
    oracle_function("oracle_concat", vec![left, right], position)
}

pub(super) fn division(left: Expr, right: Expr) -> Expr {
    let position = left.position;
    oracle_function("oracle_divide", vec![left, right], position)
}

pub(super) fn ansi_literal(date: bool, text: Expr, position: usize) -> Expr {
    let name = if date {
        "oracle_date_literal"
    } else {
        "oracle_timestamp_literal"
    };
    oracle_function(name, vec![text], position)
}

pub(super) fn not_below_zero(count: Expr) -> Expr {
    let position = count.position;
    oracle_function("oracle_row_count", vec![count], position)
}

fn wrong_argument_count(name: &Name, too_few: bool) -> SqlError {
    SqlError::new(
        SqlState::SYNTAX_ERROR,
        if too_few {
            "not enough arguments for function"
        } else {
            "too many arguments for function"
        },
    )
    .at(name.position)
}

fn is_rownum(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Column { qualifier: None, name } if name == "rownum")
}

fn mentions_rownum(expr: &Expr) -> bool {
    is_rownum(expr) || children(expr).into_iter().any(mentions_rownum)
}

fn integer_of(expr: &Expr) -> Option<i64> {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(number)) => Some(*number),
        ExprKind::Literal(Literal::String(text)) => text.trim().parse().ok(),
        ExprKind::Cast { expr, .. } => integer_of(expr),
        ExprKind::Unary(UnaryOperator::Minus, operand) => match &operand.kind {
            ExprKind::Literal(Literal::Integer(number)) => number.checked_neg(),
            _ => None,
        },
        _ => None,
    }
}

fn mirrored(operator: BinaryOperator) -> BinaryOperator {
    match operator {
        BinaryOperator::Less => BinaryOperator::Greater,
        BinaryOperator::LessOrEqual => BinaryOperator::GreaterOrEqual,
        BinaryOperator::Greater => BinaryOperator::Less,
        BinaryOperator::GreaterOrEqual => BinaryOperator::LessOrEqual,
        other => other,
    }
}

enum RownumBound {
    NoLimit,
    Limit(u64),
}

fn rownum_bound(expr: &Expr) -> Option<RownumBound> {
    let ExprKind::Binary(operator, left, right) = &expr.kind else {
        return None;
    };
    let (operator, bound) = if is_rownum(left) {
        (*operator, integer_of(right)?)
    } else if is_rownum(right) {
        (mirrored(*operator), integer_of(left)?)
    } else {
        return None;
    };
    let below = |count: i64| RownumBound::Limit(u64::try_from(count.max(0)).unwrap_or(0));
    Some(match operator {
        BinaryOperator::LessOrEqual => below(bound),
        BinaryOperator::Less => below(bound.saturating_sub(1)),
        BinaryOperator::Equal if bound == 1 => RownumBound::Limit(1),
        BinaryOperator::Equal => RownumBound::Limit(0),
        BinaryOperator::Greater if bound < 1 => RownumBound::NoLimit,
        BinaryOperator::GreaterOrEqual if bound <= 1 => RownumBound::NoLimit,
        BinaryOperator::Greater | BinaryOperator::GreaterOrEqual => RownumBound::Limit(0),
        _ => return None,
    })
}

fn rownum_not_supported(position: usize) -> SqlError {
    SqlError::not_supported(
        "ROWNUM is supported only in WHERE conditions such as ROWNUM <= n, joined by AND",
    )
    .at(position)
}

pub(super) fn split_rownum(filter: Option<Expr>) -> SqlResult<(Option<Expr>, Option<u64>)> {
    let Some(filter) = filter else {
        return Ok((None, None));
    };
    if !mentions_rownum(&filter) {
        return Ok((Some(filter), None));
    }
    let position = filter.position;
    let conjuncts = match filter.kind {
        ExprKind::And(parts) => parts,
        other => vec![Expr {
            kind: other,
            position,
        }],
    };
    let mut limit: Option<u64> = None;
    let mut kept = Vec::new();
    for conjunct in conjuncts {
        if !mentions_rownum(&conjunct) {
            kept.push(conjunct);
            continue;
        }
        match rownum_bound(&conjunct) {
            Some(RownumBound::Limit(count)) => {
                limit = Some(limit.map_or(count, |known| known.min(count)));
            }
            Some(RownumBound::NoLimit) => {}
            None => return Err(rownum_not_supported(conjunct.position)),
        }
    }
    let filter = match kept.len() {
        0 => None,
        1 => kept.pop(),
        _ => Some(Expr {
            kind: ExprKind::And(kept),
            position,
        }),
    };
    Ok((filter, limit))
}

pub(super) fn reject_rownum_outside_where(
    items: &[SelectItem],
    group_by: &[Expr],
    having: Option<&Expr>,
    order_by: &[OrderItem],
) -> SqlResult<()> {
    let item_exprs = items.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    });
    let found = item_exprs
        .chain(group_by.iter())
        .chain(having)
        .chain(order_by.iter().map(|item| &item.expr))
        .find(|expr| mentions_rownum(expr));
    match found {
        Some(expr) => Err(rownum_not_supported(expr.position)),
        None => Ok(()),
    }
}

pub(super) fn label(source: &str) -> String {
    let mut shown = String::with_capacity(source.len());
    let mut quote = None;
    for character in source.chars() {
        match quote {
            Some('"') => {
                shown.push(character);
                if character == '"' {
                    quote = None;
                }
            }
            Some(_) => {
                shown.push(character.to_ascii_uppercase());
                if character == '\'' {
                    quote = None;
                }
            }
            None if character == '\'' || character == '"' => {
                quote = Some(character);
                shown.push(character);
            }
            None if character.is_whitespace() => {}
            None => shown.push(character.to_ascii_uppercase()),
        }
    }
    swap_uniform_case(&shown)
}

impl<'t> Parser<'t> {
    fn oracle_settings<T>(&self, read: impl FnOnce(&Settings) -> T) -> T {
        match self.settings {
            Some(settings) => read(settings),
            None => read(&Settings::default()),
        }
    }

    pub(super) fn oracle_user(&self) -> String {
        self.oracle_settings(|settings| {
            settings
                .get("session_authorization")
                .unwrap_or_default()
                .to_uppercase()
        })
    }

    pub(super) fn oracle_user_schema(&self) -> String {
        self.oracle_settings(|settings| {
            settings
                .oracle_user_schema
                .clone()
                .unwrap_or_else(|| crate::schemas::DEFAULT_SCHEMA.to_owned())
        })
    }

    fn oracle_current_schema(&self) -> String {
        let user_schema = self.oracle_user_schema();
        let first = self.oracle_settings(|settings| {
            crate::schemas::path_entries(&settings.get("search_path").unwrap_or_default())
                .into_iter()
                .next()
        });
        let schema = match first {
            Some(entry) if entry != "$user" => entry,
            _ => user_schema.clone(),
        };
        crate::oracle_dictionary::owner_name(&schema, &self.oracle_user(), &user_schema)
    }

    fn sys_context(&mut self, name: &Name) -> SqlResult<Expr> {
        let position = name.position;
        let arguments = self.oracle_arguments()?;
        if arguments.len() < 2 {
            return Err(wrong_argument_count(name, true));
        }
        if arguments.len() > 3 {
            return Err(wrong_argument_count(name, false));
        }
        let constant = |expr: &Expr| match &expr.kind {
            ExprKind::Literal(Literal::String(text)) => Some(text.clone()),
            _ => None,
        };
        let (Some(namespace), Some(parameter)) = (
            arguments.first().and_then(constant),
            arguments.get(1).and_then(constant),
        ) else {
            return Err(self.not_supported("SYS_CONTEXT with arguments other than text constants"));
        };
        if !namespace.trim().eq_ignore_ascii_case("userenv") {
            let value =
                crate::plsql::with_session(|session| session.context_value(&namespace, &parameter))
                    .flatten();
            return Ok(match value {
                Some(value) => Expr {
                    kind: ExprKind::SessionValue {
                        name: "sys_context",
                        value,
                    },
                    position,
                },
                None => literal(Literal::Null, position),
            });
        }
        let user = self.oracle_user();
        let current_schema = self.oracle_current_schema();
        let (database, session_id, application) = self.oracle_settings(|settings| {
            (
                settings.database.clone(),
                settings.sqlserver.connection_id,
                crate::oracle_dictionary::ApplicationInfo::of(settings),
            )
        });
        let facts = crate::oracle_dictionary::SessionFacts {
            user: &user,
            current_schema: &current_schema,
            database: &database,
            session_id,
            application: &application,
        };
        let value = crate::oracle_dictionary::userenv(&parameter, &facts)
            .map_err(|error| error.at(position))?;
        Ok(match value {
            Some(value) => Expr {
                kind: ExprKind::SessionValue {
                    name: "sys_context",
                    value,
                },
                position,
            },
            None => literal(Literal::Null, position),
        })
    }

    pub(super) fn oracle_statement(&mut self) -> SqlResult<Option<Statement>> {
        let TokenKind::Word(word) = self.peek_kind() else {
            return self.plsql_statement();
        };
        let statement = match word.as_ref() {
            "drop" if self.is_word_at(1, "table") => self.oracle_drop_table()?,
            "create" | "alter" | "drop" if self.is_word_at(1, "profile") => {
                self.oracle_profile()?
            }
            "create" | "drop" if self.at_database_link() => self.database_link_statement()?,
            "create"
                if self.is_word_at(1, "context")
                    || (self.is_word_at(1, "or")
                        && self.is_word_at(2, "replace")
                        && self.is_word_at(3, "context")) =>
            {
                self.at += 1;
                let replace = self.take_word("or");
                if replace {
                    self.expect_word("replace")?;
                }
                self.expect_word("context")?;
                let namespace = swap_uniform_case(&self.name()?.text);
                self.expect_word("using")?;
                let package = self.table_name()?.text;
                if self.is_word("initialized") || self.is_word("accessed") {
                    return Err(self.not_supported(
                        "contexts initialized externally or globally, or accessed globally",
                    ));
                }
                Statement::OracleContext(crate::ast::OracleContextCommand::Create {
                    namespace,
                    package,
                    replace,
                })
            }
            "drop" if self.is_word_at(1, "context") => {
                self.at += 2;
                let namespace = swap_uniform_case(&self.name()?.text);
                Statement::OracleContext(crate::ast::OracleContextCommand::Drop { namespace })
            }
            "create"
                if self.is_word_at(1, "synonym")
                    || (self.is_word_at(1, "public") && self.is_word_at(2, "synonym"))
                    || (self.is_word_at(1, "or")
                        && self.is_word_at(2, "replace")
                        && (self.is_word_at(3, "synonym")
                            || (self.is_word_at(3, "public")
                                && self.is_word_at(4, "synonym")))) =>
            {
                self.at += 1;
                let replace = self.is_word("or");
                if replace {
                    self.at += 2;
                }
                let public = self.take_word("public");
                self.expect_word("synonym")?;
                let name = self.table_name()?;
                self.expect_word("for")?;
                let target = self.table_name()?;
                if self.is_operator("@") {
                    return Err(self.not_supported("synonyms for objects over database links"));
                }
                Statement::Synonym(crate::ast::SynonymCommand::Create {
                    name,
                    public,
                    replace,
                    target,
                })
            }
            "drop"
                if self.is_word_at(1, "synonym")
                    || (self.is_word_at(1, "public") && self.is_word_at(2, "synonym")) =>
            {
                self.at += 1;
                let public = self.take_word("public");
                self.expect_word("synonym")?;
                let name = self.table_name()?;
                let force = self.take_word("force");
                Statement::Synonym(crate::ast::SynonymCommand::Drop {
                    name,
                    public,
                    force,
                })
            }
            "truncate" => {
                self.at += 1;
                self.expect_word("table")?;
                let name = self.table_name()?;
                Statement::Truncate(crate::ast::Truncate {
                    tables: vec![TableReference::named(name, None)],
                    restart_identity: false,
                    cascade: false,
                })
            }
            "create" if self.is_word_at(1, "sequence") => {
                self.at += 1;
                self.create_sequence()?
            }
            "alter" if self.is_word_at(1, "sequence") => {
                self.at += 1;
                self.alter_sequence()?
            }
            "drop" if self.is_word_at(1, "sequence") => {
                self.at += 1;
                self.drop_sequence()?
            }
            "merge" => self.merge(&super::merge::MergeRules::oracle())?,
            "alter" if self.is_word_at(1, "session") => self.alter_session()?,
            "begin" if matches!(self.peek_kind_at(1), TokenKind::End | TokenKind::Semicolon) => {
                return Ok(None);
            }
            "start" | "end" | "abort" | "show" | "reset" | "values" | "table" | "listen"
            | "notify" | "unlisten" | "vacuum" | "discard" => {
                return Err(self.unexpected());
            }
            "insert" if self.is_word_at(1, "all") || self.is_word_at(1, "first") => {
                self.multitable_insert()?
            }
            _ => return self.plsql_statement(),
        };
        Ok(Some(statement))
    }

    fn alter_session(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        if !self.take_word("set") {
            return Err(self.not_supported("ALTER SESSION other than SET"));
        }
        let mut settings = Vec::new();
        loop {
            let name = match self.peek_kind() {
                TokenKind::Word(word) => word.to_ascii_lowercase(),
                TokenKind::QuotedIdentifier(name) => name.to_ascii_lowercase(),
                _ => break,
            };
            self.at += 1;
            let _ = self.take_operator("=");
            let value = match self.peek_kind() {
                TokenKind::Word(word) => word.to_ascii_lowercase(),
                TokenKind::QuotedIdentifier(name) => name.clone(),
                TokenKind::String(text) => format!("'{text}'"),
                TokenKind::Integer(digits) | TokenKind::Decimal(digits) => (*digits).to_owned(),
                _ => return Err(self.unexpected()),
            };
            self.at += 1;
            settings.push((name, value));
        }
        if settings.is_empty() {
            return Err(
                SqlError::new(SqlState::SYNTAX_ERROR, "invalid option for ALTER SESSION")
                    .with_oracle_code(2248)
                    .at(self.position()),
            );
        }
        Ok(Statement::AlterSession(settings))
    }

    fn oracle_drop_table(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let if_exists = if self.take_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = self.table_name()?;
        let cascade = self.take_word("cascade");
        if cascade {
            self.expect_word("constraints")?;
        }
        self.take_word("purge");
        Ok(Statement::DropTable {
            names: vec![name],
            if_exists,
            cascade,
        })
    }

    pub(super) fn oracle_dual(&mut self) -> bool {
        let named_dual = match self.peek_kind() {
            TokenKind::Word(word) => word == "dual",
            TokenKind::QuotedIdentifier(name) => name == "dual",
            _ => false,
        };
        if !named_dual || self.peek_kind_at(1) == &TokenKind::Dot {
            return false;
        }
        self.at += 1;
        if self.at_bare_alias() {
            self.at += 1;
        }
        true
    }

    pub(super) fn dual_items(items: Vec<SelectItem>) -> Vec<SelectItem> {
        items
            .into_iter()
            .map(|item| match item {
                SelectItem::Wildcard { position, .. } => SelectItem::Expr {
                    expr: literal(Literal::String("X".to_owned()), position),
                    alias: Some("dummy".to_owned()),
                },
                other => other,
            })
            .collect()
    }

    pub(super) fn oracle_from_expected(&self) -> SqlError {
        SqlError::new(
            SqlState::SYNTAX_ERROR,
            "FROM keyword not found where expected",
        )
        .at(self.position())
    }

    pub(super) fn oracle_fetch(&mut self) -> SqlResult<Expr> {
        let position = self.position();
        self.at += 1;
        if !self.take_word("first") {
            self.expect_word("next")?;
        }
        let count = if self.is_word("row") || self.is_word("rows") {
            literal(Literal::Integer(1), position)
        } else {
            self.expression()?
        };
        let percent = self.take_word("percent");
        if !self.take_word("rows") {
            self.expect_word("row")?;
        }
        let with_ties = if self.take_word("with") {
            self.expect_word("ties")?;
            true
        } else {
            self.expect_word("only")?;
            false
        };
        Ok(match (percent, with_ties) {
            (false, false) => not_below_zero(count),
            (false, true) => oracle_function(
                "oracle_fetch_with_ties",
                vec![not_below_zero(count)],
                position,
            ),
            (true, false) => oracle_function("oracle_fetch_percent", vec![count], position),
            (true, true) => {
                oracle_function("oracle_fetch_percent_with_ties", vec![count], position)
            }
        })
    }

    pub(super) fn oracle_type(&mut self) -> SqlResult<SqlType> {
        let token = self.peek();
        let word: &str = match &token.kind {
            TokenKind::Word(word) => word,
            _ => return Err(self.unexpected()),
        };
        let start = token.start;
        self.at += 1;
        let sql_type = match word {
            "varchar2" | "varchar" | "nvarchar2" => {
                let length = self.oracle_length(true)?;
                SqlType::Varchar(length)
            }
            "char" | "nchar" | "character" => {
                if word == "character" && self.take_word("varying") {
                    return Ok(SqlType::Varchar(self.oracle_length(true)?));
                }
                SqlType::Bpchar(Some(self.oracle_length(false)?.unwrap_or(1)))
            }
            "raw" => {
                self.oracle_length(true)?;
                SqlType::Bytea
            }
            "long" if self.take_word("raw") => SqlType::Bytea,
            "blob" => SqlType::Bytea,
            "number" | "numeric" | "decimal" | "dec" => self.oracle_number()?,
            "integer" | "int" | "smallint" => SqlType::BigInt,
            "float" => {
                if self.take(&TokenKind::LeftParen) {
                    self.oracle_type_argument()?;
                    self.expect(&TokenKind::RightParen)?;
                }
                SqlType::Double
            }
            "real" => SqlType::Double,
            "double" => {
                self.expect_word("precision")?;
                SqlType::Double
            }
            "binary_float" => SqlType::Real,
            "binary_double" => SqlType::Double,
            "clob" | "nclob" => SqlType::Text,
            "long" if !self.is_word("raw") => SqlType::Text,
            "boolean" | "bool" => SqlType::Boolean,
            "date" => SqlType::Timestamp(Some(0)),
            "timestamp" => self.oracle_timestamp(start)?,
            "json" => SqlType::Jsonb,
            "interval" => self.oracle_interval_type(start)?,
            "long" => {
                self.expect_word("raw")?;
                SqlType::Bytea
            }
            "rowid" => SqlType::Text,
            "urowid" | "xmltype" => {
                self.skip_type_arguments()?;
                SqlType::Text
            }
            "vector" => {
                self.skip_type_arguments()?;
                SqlType::Defined(crate::types::DefinedType::VECTOR)
            }
            "sdo_geometry" => SqlType::Defined(crate::types::DefinedType::GEOMETRY),
            "bfile" => {
                return Err(SqlError::not_supported(format!(
                    "type {} is not supported yet",
                    word.to_ascii_uppercase()
                ))
                .at(start));
            }
            _ => {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("type \"{word}\" does not exist"),
                )
                .at(start));
            }
        };
        Ok(sql_type)
    }

    fn skip_type_arguments(&mut self) -> SqlResult<()> {
        if !self.take(&TokenKind::LeftParen) {
            return Ok(());
        }
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek_kind() {
                TokenKind::End | TokenKind::Semicolon => return Err(self.unexpected()),
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    fn oracle_type_argument(&mut self) -> SqlResult<i64> {
        let position = self.position();
        match self.peek_kind() {
            TokenKind::Integer(digits) => {
                let value = digits.parse::<i64>().map_err(|_| self.unexpected())?;
                self.at += 1;
                Ok(value)
            }
            TokenKind::Operator("-") => {
                self.at += 1;
                match self.peek_kind() {
                    TokenKind::Integer(digits) => {
                        let value = digits.parse::<i64>().map_err(|_| self.unexpected())?;
                        self.at += 1;
                        Ok(-value)
                    }
                    _ => Err(self.unexpected()),
                }
            }
            _ => Err(SqlError::syntax("invalid number", position)),
        }
    }

    fn oracle_length(&mut self, required: bool) -> SqlResult<Option<u32>> {
        if !self.take(&TokenKind::LeftParen) {
            if required {
                return Err(SqlError::syntax(
                    "missing left parenthesis",
                    self.position(),
                ));
            }
            return Ok(None);
        }
        let position = self.position();
        let length = self.oracle_type_argument()?;
        let _ = self.take_word("byte") || self.take_word("char");
        self.expect(&TokenKind::RightParen)?;
        let length = u32::try_from(length)
            .ok()
            .filter(|length| (1..=32767).contains(length))
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "illegal zero-length or too long column length",
                )
                .at(position)
            })?;
        Ok(Some(length))
    }

    fn oracle_timestamp(&mut self, position: usize) -> SqlResult<SqlType> {
        let mut precision = 6;
        if self.take(&TokenKind::LeftParen) {
            let digits = self.oracle_type_argument()?;
            self.expect(&TokenKind::RightParen)?;
            if !(0..=9).contains(&digits) {
                return Err(SqlError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "datetime/interval precision is out of range",
                )
                .at(position));
            }
            precision = digits.min(6) as u8;
        }
        if self.take_word("with") {
            self.take_word("local");
            self.expect_word("time")?;
            self.expect_word("zone")?;
            return Ok(SqlType::TimestampTz(Some(precision)));
        }
        Ok(SqlType::Timestamp(Some(precision)))
    }

    fn oracle_interval_precision(&mut self, position: usize) -> SqlResult<u8> {
        let digits = self.oracle_type_argument()?;
        u8::try_from(digits)
            .ok()
            .filter(|digits| *digits <= MAX_PRECISION)
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "datetime/interval precision is out of range",
                )
                .with_oracle_code(30088)
                .at(position)
            })
    }

    fn oracle_interval_field(&mut self) -> SqlResult<IntervalField> {
        let TokenKind::Word(word) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let Some(field) = IntervalField::named(word.as_ref()) else {
            return Err(self.unexpected());
        };
        self.at += 1;
        Ok(field)
    }

    pub(super) fn oracle_interval_qualifier(&mut self, position: usize) -> SqlResult<Qualifier> {
        let leading = self.oracle_interval_field()?;
        let mut qualifier = Qualifier {
            leading,
            trailing: leading,
            leading_precision: DEFAULT_LEADING_PRECISION,
            fraction_digits: crate::oracle_intervals::DEFAULT_FRACTION_DIGITS,
        };
        if self.take(&TokenKind::LeftParen) {
            qualifier.leading_precision = self.oracle_interval_precision(position)?;
            if leading == IntervalField::Second && self.take(&TokenKind::Comma) {
                qualifier.fraction_digits = self.oracle_interval_precision(position)?;
            }
            self.expect(&TokenKind::RightParen)?;
        }
        if self.take_word("to") {
            qualifier.trailing = self.oracle_interval_field()?;
            if qualifier.trailing == IntervalField::Second && self.take(&TokenKind::LeftParen) {
                qualifier.fraction_digits = self.oracle_interval_precision(position)?;
                self.expect(&TokenKind::RightParen)?;
            }
        }
        if !qualifier.is_valid() {
            return Err(SqlError::syntax("missing keyword", self.position()).with_oracle_code(905));
        }
        if qualifier.trailing != IntervalField::Second {
            qualifier.fraction_digits = 0;
        }
        Ok(qualifier)
    }

    fn oracle_interval_type(&mut self, position: usize) -> SqlResult<SqlType> {
        let qualifier = self.oracle_interval_qualifier(position)?;
        match (qualifier.leading, qualifier.trailing) {
            (IntervalField::Year, IntervalField::Month)
            | (IntervalField::Day, IntervalField::Second) => Ok(qualifier.sql_type()),
            _ => Err(SqlError::syntax("missing keyword", position).with_oracle_code(905)),
        }
    }

    fn oracle_interval_literal(&mut self, position: usize) -> SqlResult<Option<Expr>> {
        let text = match self.peek_kind_at(1) {
            TokenKind::String(text) => text.as_ref().to_owned(),
            _ => return Ok(None),
        };
        self.at += 2;
        let qualifier = self.oracle_interval_qualifier(position)?;
        let value = crate::oracle_intervals::parse_literal(&text, qualifier)
            .map_err(|error| error.at(position))?;
        Ok(Some(Expr {
            kind: ExprKind::Constant {
                value: Value::Interval(value),
                sql_type: Some(qualifier.sql_type()),
            },
            position,
        }))
    }

    fn oracle_listagg(&mut self, name: &Name) -> SqlResult<Expr> {
        let position = name.position;
        self.expect(&TokenKind::LeftParen)?;
        let distinct = self.take_word("distinct");
        if !distinct {
            self.take_word("all");
        }
        let measure = self.expression()?;
        let delimiter = if self.take(&TokenKind::Comma) {
            self.expression()?
        } else {
            literal(Literal::Null, position)
        };
        let mut truncate = false;
        let mut indicator = crate::oracle_listagg::DEFAULT_TRUNCATION_INDICATOR.to_owned();
        let mut with_count = true;
        if self.take_word("on") {
            self.expect_word("overflow")?;
            if self.take_word("truncate") {
                truncate = true;
                if let TokenKind::String(text) = self.peek_kind() {
                    indicator = text.as_ref().to_owned();
                    self.at += 1;
                }
                if self.take_word("with") {
                    self.expect_word("count")?;
                } else if self.take_word("without") {
                    self.expect_word("count")?;
                    with_count = false;
                }
            } else {
                self.expect_word("error")?;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        let mut order = Vec::new();
        if self.take_word("within") {
            self.expect_word("group")?;
            self.expect(&TokenKind::LeftParen)?;
            self.expect_word("order")?;
            self.expect_word("by")?;
            order = self.order_items()?;
            self.expect(&TokenKind::RightParen)?;
        }
        let text = oracle_function("oracle_concat", vec![measure], position);
        let parts = if self.is_word("over") {
            let partition = self.partition_only_window()?;
            super::windows::whole_partition_call_treated(
                AggregateFunction::ArrayAgg,
                vec![text],
                partition,
                order,
                ValueTreatment {
                    distinct,
                    ..ValueTreatment::default()
                },
                position,
            )
        } else {
            let argument = if order.is_empty() {
                text
            } else {
                crate::aggregate::ordered_arguments(text, order)
            };
            Expr {
                kind: ExprKind::Aggregate {
                    function: AggregateFunction::ArrayAgg,
                    argument: Some(Box::new(argument)),
                    distinct,
                },
                position,
            }
        };
        Ok(oracle_function(
            "oracle_listagg",
            vec![
                parts,
                delimiter,
                literal(Literal::Boolean(truncate), position),
                literal(Literal::String(indicator), position),
                literal(Literal::Boolean(with_count), position),
            ],
            position,
        ))
    }

    pub(super) fn null_treatment(&mut self, treatment: &mut ValueTreatment) {
        if self.is_word_at(1, "nulls") {
            if self.is_word("ignore") {
                self.at += 2;
                treatment.ignore_nulls = true;
            } else if self.is_word("respect") {
                self.at += 2;
                treatment.ignore_nulls = false;
            }
        }
    }

    fn oracle_analytic_function(
        &mut self,
        name: &Name,
        function: WindowFunction,
    ) -> SqlResult<Expr> {
        let treated = function.takes_value_treatment();
        let mut treatment = ValueTreatment::default();
        self.expect(&TokenKind::LeftParen)?;
        let mut arguments = Vec::new();
        if !self.take(&TokenKind::RightParen) {
            loop {
                arguments.push(self.expression()?);
                if treated && arguments.len() == 1 {
                    self.null_treatment(&mut treatment);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        if function == WindowFunction::NthValue
            && self.is_word("from")
            && (self.is_word_at(1, "first") || self.is_word_at(1, "last"))
        {
            self.at += 1;
            treatment.from_last = self.take_word("last");
            if !treatment.from_last {
                self.expect_word("first")?;
            }
        }
        if treated {
            self.null_treatment(&mut treatment);
        }
        self.oracle_window_call(function, arguments, treatment, name)
    }

    pub(super) fn missing_window(position: usize) -> SqlError {
        SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            "missing window specification for this function",
        )
        .with_oracle_code(30484)
        .at(position)
    }

    fn ratio_to_report(&mut self, name: &Name) -> SqlResult<Expr> {
        let position = name.position;
        let mut arguments = self.oracle_arguments()?;
        if arguments.len() != 1 {
            return Err(wrong_argument_count(name, arguments.is_empty()));
        }
        let Some(value) = arguments.pop() else {
            return Err(wrong_argument_count(name, true));
        };
        if !self.is_word("over") {
            return Err(Self::missing_window(position));
        }
        let partition = self.partition_only_window()?;
        let total = super::windows::whole_partition_call(
            AggregateFunction::Sum,
            vec![value.clone()],
            partition,
            Vec::new(),
            position,
        );
        let total = function(
            "nullif",
            vec![total, literal(Literal::Integer(0), position)],
            position,
        );
        Ok(oracle_function(
            "oracle_divide",
            vec![value, total],
            position,
        ))
    }

    pub(super) fn keep_follows(&self) -> bool {
        self.oracle() && self.is_word("keep") && self.peek_kind_at(1) == &TokenKind::LeftParen
    }

    pub(super) fn oracle_keep(&mut self, aggregate: Expr) -> SqlResult<Expr> {
        let position = aggregate.position;
        let ExprKind::Aggregate {
            function,
            argument,
            distinct,
        } = aggregate.kind
        else {
            return Err(self.unexpected());
        };
        if !crate::oracle_keep::KEPT_AGGREGATES.contains(&function) {
            return Err(self.unexpected());
        }
        if distinct {
            return Err(self.not_supported("DISTINCT with KEEP (DENSE_RANK ...)"));
        }
        self.expect_word("keep")?;
        self.expect(&TokenKind::LeftParen)?;
        self.expect_word("dense_rank")?;
        let last = self.take_word("last");
        if !last {
            self.expect_word("first")?;
        }
        self.expect_word("order")?;
        self.expect_word("by")?;
        let order = self.order_items()?;
        self.expect(&TokenKind::RightParen)?;
        if self.is_word("over") {
            let partition = self.partition_only_window()?;
            return Ok(crate::window::call(WindowCall {
                function: WindowFunction::Kept { function, last },
                treatment: ValueTreatment::default(),
                arguments: argument.map(|argument| vec![*argument]).unwrap_or_default(),
                filter: None,
                window: WindowReference::Inline(WindowDefinition {
                    base: None,
                    partition,
                    order,
                    frame: None,
                }),
                position,
            }));
        }
        let measure = argument.map_or_else(
            || literal(Literal::Integer(1), position),
            |argument| *argument,
        );
        let mut columns = vec![measure];
        columns.extend(order.iter().map(|item| item.expr.clone()));
        let arrays = columns.into_iter().map(|column| Expr {
            kind: ExprKind::Aggregate {
                function: AggregateFunction::ArrayAgg,
                argument: Some(Box::new(crate::aggregate::ordered_arguments(
                    column,
                    order.clone(),
                ))),
                distinct: false,
            },
            position,
        });
        let mut arguments = vec![
            literal(Literal::String(function.name().to_owned()), position),
            literal(Literal::Boolean(last), position),
        ];
        arguments.extend(arrays);
        Ok(oracle_function("oracle_keep", arguments, position))
    }

    fn oracle_number(&mut self) -> SqlResult<SqlType> {
        if !self.take(&TokenKind::LeftParen) {
            return Ok(SqlType::Numeric(None));
        }
        let position = self.position();
        let precision = if self.take_operator("*") {
            38
        } else {
            self.oracle_type_argument()?
        };
        let scale = if self.take(&TokenKind::Comma) {
            self.oracle_type_argument()?
        } else {
            0
        };
        self.expect(&TokenKind::RightParen)?;
        if !(1..=38).contains(&precision) || !(-84..=127).contains(&scale) {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "numeric precision specifier is out of range (1 to 38)",
            )
            .at(position));
        }
        let exact = SqlType::Numeric(Some(crate::types::NumericModifier {
            precision: precision as u16,
            scale: scale as i16,
        }));
        Ok(match (precision, scale) {
            (_, scale) if scale != 0 => exact,
            (1..=4, _) => SqlType::SmallInt,
            (5..=9, _) => SqlType::Integer,
            (10..=18, _) => SqlType::BigInt,
            _ => exact,
        })
    }

    pub(super) fn oracle_identity(&mut self, column: &mut ColumnDefinition) -> SqlResult<()> {
        self.at += 1;
        let by_default = !self.take_word("always") && self.take_word("by");
        if by_default {
            self.expect_word("default")?;
            if self.take_word("on") {
                self.expect_word("null")?;
                column.identity_on_null = true;
                if self.take_word("for") {
                    self.expect_word("insert")?;
                    if !self.take_word("only") {
                        self.expect_word("and")?;
                        self.expect_word("update")?;
                    }
                }
            }
        }
        self.expect_word("as")?;
        self.expect_word("identity")?;
        let position = self.position();
        let options = if self.take(&TokenKind::LeftParen) {
            let options = self.sequence_options(false)?;
            self.expect(&TokenKind::RightParen)?;
            options
        } else {
            self.sequence_options(false)?
        };
        if !matches!(
            column.sql_type,
            SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
        ) {
            column.sql_type = SqlType::BigInt;
        }
        column.identity_seed =
            oracle_identity_seed(&options, column.sql_type).map_err(|error| error.at(position))?;
        column.auto_increment = true;
        column.generated_always = !by_default;
        Ok(())
    }

    pub(super) fn oracle_primary(
        &mut self,
        kind: &TokenKind<'_>,
        position: usize,
    ) -> SqlResult<Option<Expr>> {
        let expr = match kind {
            TokenKind::String(text) if text.is_empty() => {
                self.at += 1;
                literal(Literal::Null, position)
            }
            TokenKind::NumberedParameter(number) => {
                return self.parameter(&number.to_string(), position).map(Some);
            }
            TokenKind::Variable(name) => {
                let name = name.to_string();
                self.at += 1;
                return self.bound_parameter(&name, position).map(Some);
            }
            TokenKind::Word(word) => match word.as_ref() {
                "interval" => return self.oracle_interval_literal(position),
                "sessiontimezone" | "dbtimezone" => {
                    self.at += 1;
                    let (name, value) = if word.as_ref() == "sessiontimezone" {
                        let zone = self.oracle_settings(|settings| settings.time_zone);
                        let shown = match zone.region_name() {
                            Some(region) => region.to_owned(),
                            None => {
                                crate::oracle_datetime::zone_text(zone.fixed_offset().unwrap_or(0))
                            }
                        };
                        ("sessiontimezone", shown)
                    } else {
                        ("dbtimezone", crate::oracle_datetime::zone_text(0))
                    };
                    Expr {
                        kind: ExprKind::SessionValue { name, value },
                        position,
                    }
                }
                "rownum" => {
                    self.at += 1;
                    Expr {
                        kind: ExprKind::Column {
                            qualifier: None,
                            name: "rownum".to_owned(),
                        },
                        position,
                    }
                }
                "user" => {
                    self.at += 1;
                    Expr {
                        kind: ExprKind::SessionValue {
                            name: "user",
                            value: self.oracle_user(),
                        },
                        position,
                    }
                }
                "sysdate" | "systimestamp" | "current_date" | "current_timestamp"
                | "localtimestamp" => {
                    self.at += 1;
                    let clock = match word.as_ref() {
                        "sysdate" | "current_date" => "mysql_now",
                        "localtimestamp" => "localtimestamp",
                        _ => "now",
                    };
                    Expr {
                        kind: ExprKind::Function {
                            name: clock.to_owned(),
                            arguments: Vec::new(),
                        },
                        position,
                    }
                }
                "level" | "prior" | "connect_by_root" | "connect_by_isleaf"
                | "connect_by_iscycle" => return self.hierarchical_primary(word, position),
                "rowid" | "uid" => {
                    return Err(self.not_supported(&word.to_ascii_uppercase()));
                }
                attribute if crate::oracle_system_triggers::ATTRIBUTES.contains(&attribute) => {
                    self.at += 1;
                    Expr {
                        kind: ExprKind::Function {
                            name: crate::oracle_system_triggers::ATTRIBUTE_FUNCTION.to_owned(),
                            arguments: vec![Expr {
                                kind: ExprKind::Literal(Literal::String(attribute.to_owned())),
                                position,
                            }],
                        },
                        position,
                    }
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        Ok(Some(expr))
    }

    fn default_on_conversion_error_ahead(&self) -> bool {
        if self.peek_kind() != &TokenKind::LeftParen {
            return false;
        }
        let mut depth = 0usize;
        let mut ahead = 0;
        loop {
            match self.peek_kind_at(ahead) {
                TokenKind::End | TokenKind::Semicolon => return false,
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return false;
                    }
                }
                TokenKind::Comma if depth == 1 => return false,
                TokenKind::Word(word) if depth == 1 && word == "default" => return true,
                _ => {}
            }
            ahead += 1;
        }
    }

    fn oracle_conversion_with_default(
        &mut self,
        internal: &'static str,
        most: usize,
        name: &Name,
    ) -> SqlResult<Option<Expr>> {
        if !self.default_on_conversion_error_ahead() {
            return Ok(None);
        }
        self.expect(&TokenKind::LeftParen)?;
        let value = self.expression()?;
        self.expect_word("default")?;
        let default = self.expression()?;
        self.expect_word("on")?;
        self.expect_word("conversion")?;
        self.expect_word("error")?;
        let mut rest = Vec::new();
        while self.take(&TokenKind::Comma) {
            rest.push(self.expression()?);
        }
        self.expect(&TokenKind::RightParen)?;
        if rest.len() + 1 > most {
            return Err(wrong_argument_count(name, false));
        }
        let mut arguments = vec![
            Expr {
                kind: ExprKind::Literal(Literal::String(internal.to_owned())),
                position: name.position,
            },
            value,
            default,
        ];
        arguments.extend(rest);
        Ok(Some(oracle_function(
            crate::oracle_functions::WITH_DEFAULT,
            arguments,
            name.position,
        )))
    }

    pub(super) fn oracle_package_call(
        &mut self,
        internal: &'static str,
        least: usize,
        most: usize,
        name: &Name,
    ) -> SqlResult<Expr> {
        let arguments = self.oracle_arguments()?;
        if arguments.len() < least {
            return Err(wrong_argument_count(name, true));
        }
        if arguments.len() > most {
            return Err(wrong_argument_count(name, false));
        }
        Ok(oracle_function(internal, arguments, name.position))
    }

    fn oracle_arguments(&mut self) -> SqlResult<Vec<Expr>> {
        self.expect(&TokenKind::LeftParen)?;
        let mut arguments = Vec::new();
        if !self.take(&TokenKind::RightParen) {
            loop {
                arguments.push(self.expression()?);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        Ok(arguments)
    }

    fn oracle_routine_call(&mut self, name: &Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names: Vec<Option<String>> = Vec::new();
        let mut arguments = Vec::new();
        if !self.take(&TokenKind::RightParen) {
            loop {
                let parameter = self.named_argument_name()?;
                if parameter.is_none() && names.iter().any(Option::is_some) {
                    return Err(SqlError::syntax(
                        "positional argument cannot follow named argument",
                        self.position(),
                    ));
                }
                names.push(parameter.map(|parameter| parameter.text));
                arguments.push(self.expression()?);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        Ok(crate::routines::marked_call(
            name.text.clone(),
            names,
            arguments,
            name.position,
        ))
    }

    fn oracle_trim(&mut self, name: &Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let (left, right) = if self.take_word("leading") {
            (true, false)
        } else if self.take_word("trailing") {
            (false, true)
        } else {
            self.take_word("both");
            (true, true)
        };
        let first = if self.is_word("from") {
            None
        } else {
            Some(self.expression()?)
        };
        let (set, subject) = if self.take_word("from") {
            (first, self.expression()?)
        } else {
            match first {
                Some(subject) => (None, subject),
                None => return Err(self.unexpected()),
            }
        };
        self.expect(&TokenKind::RightParen)?;
        let internal = match (left, right) {
            (true, false) => "oracle_trim_leading",
            (false, true) => "oracle_trim_trailing",
            _ => "oracle_trim_both",
        };
        let set = set.unwrap_or_else(|| literal(Literal::String(" ".to_owned()), name.position));
        Ok(oracle_function(internal, vec![subject, set], name.position))
    }

    pub(super) fn stored_oracle_dynamic_predicate(&mut self, position: usize) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let mut parts = Vec::with_capacity(3);
        loop {
            match self.peek_kind() {
                TokenKind::String(text) => parts.push(text.to_string()),
                _ => return Err(self.unexpected()),
            }
            self.at += 1;
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        let [schema, object, policy] = parts.as_slice() else {
            return Err(self.unexpected());
        };
        let constant = |flag: bool| Expr {
            kind: ExprKind::Literal(crate::ast::Literal::Boolean(flag)),
            position,
        };
        match crate::row_security::dynamic_predicate(schema, object, policy) {
            crate::row_security::DynamicPredicate::Predicate(predicate) => {
                self.oracle_predicate_expression(&predicate)
            }
            crate::row_security::DynamicPredicate::Unrestricted => Ok(constant(true)),
            crate::row_security::DynamicPredicate::Unknown => Ok(constant(false)),
        }
    }

    pub(super) fn stored_oracle_predicate(&mut self) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let predicate = match self.peek_kind() {
            TokenKind::String(text) => text.to_string(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        self.expect(&TokenKind::RightParen)?;
        self.oracle_predicate_expression(&predicate)
    }

    fn oracle_predicate_expression(&self, predicate: &str) -> SqlResult<Expr> {
        let predicate = predicate.to_owned();
        let tokens = crate::lexer::tokenize_in(&predicate, crate::Dialect::Oracle)?;
        let mut parser = Parser::new(&predicate, &tokens).in_dialect(crate::Dialect::Oracle);
        if let Some(settings) = self.settings {
            parser = parser.with_context(super::Parameters::Absent, settings);
        }
        let expr = parser.expression()?;
        if !parser.at_end() {
            return Err(parser.unexpected());
        }
        Ok(expr)
    }

    pub(super) fn oracle_function(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        let position = name.position;
        if name.text == "trim" {
            return self.oracle_trim(name).map(Some);
        }
        if name.text == "sys_context" {
            return self.sys_context(name).map(Some);
        }
        if name.text == "validate_conversion" {
            self.expect(&TokenKind::LeftParen)?;
            let value = self.expression()?;
            self.expect_word("as")?;
            let sql_type = self.cast_type()?;
            if self.peek_kind() == &TokenKind::Comma {
                return Err(
                    SqlError::not_supported("VALIDATE_CONVERSION with a format model").at(position),
                );
            }
            self.expect(&TokenKind::RightParen)?;
            return Ok(Some(crate::oracle_functions::type_carrying_call(
                crate::oracle_functions::VALIDATE_CONVERSION,
                vec![value],
                sql_type,
                position,
            )));
        }
        if name.text == "listagg" {
            return self.oracle_listagg(name).map(Some);
        }
        if name.text == "ratio_to_report" {
            return self.ratio_to_report(name).map(Some);
        }
        if let Some(function) = crate::window::WindowFunction::named(&name.text) {
            return self.oracle_analytic_function(name, function).map(Some);
        }
        if name.text == "sys_connect_by_path" {
            let arguments = self.oracle_arguments()?;
            return Ok(Some(function("sys_connect_by_path", arguments, position)));
        }
        if crate::ast::AggregateFunction::named(&name.text).is_some() {
            return Ok(None);
        }
        let (internal, least, most): (&'static str, usize, usize) = match name.text.as_str() {
            "nvl" => ("nvl", 2, 2),
            "nvl2" => ("nvl2", 3, 3),
            "coalesce" => ("coalesce", 2, usize::MAX),
            "nullif" => ("nullif", 2, 2),
            "cardinality" => ("cardinality", 1, 1),
            "decode" => ("oracle_decode", 3, MAX_DECODE_ARGUMENTS),
            "concat" => ("oracle_concat", 2, 2),
            "length" => ("oracle_length", 1, 1),
            "substr" => ("oracle_substr", 2, 3),
            "instr" => ("oracle_instr", 2, 4),
            "upper" => ("oracle_upper", 1, 1),
            "lower" => ("oracle_lower", 1, 1),
            "initcap" => ("oracle_initcap", 1, 1),
            "ltrim" => ("oracle_ltrim", 1, 2),
            "rtrim" => ("oracle_rtrim", 1, 2),
            "lpad" => ("oracle_lpad", 2, 3),
            "rpad" => ("oracle_rpad", 2, 3),
            "replace" => ("oracle_replace", 2, 3),
            "chr" => ("oracle_chr", 1, 1),
            "hextoraw" => ("oracle_hextoraw", 1, 1),
            "rawtohex" => ("oracle_rawtohex", 1, 1),
            "ascii" => ("oracle_ascii", 1, 1),
            "abs" => ("oracle_abs", 1, 1),
            "round" => ("oracle_round", 1, 2),
            "trunc" => ("oracle_trunc", 1, 2),
            "mod" => ("oracle_mod", 2, 2),
            "ceil" => ("oracle_ceil", 1, 1),
            "floor" => ("oracle_floor", 1, 1),
            "power" => ("oracle_power", 2, 2),
            "sqrt" => ("oracle_sqrt", 1, 1),
            "sign" => ("oracle_sign", 1, 1),
            "greatest" => ("oracle_greatest", 1, usize::MAX),
            "least" => ("oracle_least", 1, usize::MAX),
            "to_char" => ("oracle_to_char", 1, 3),
            "to_number" => ("oracle_to_number", 1, 3),
            "to_date" => ("oracle_to_date", 1, 3),
            "to_timestamp" => ("oracle_to_timestamp", 1, 3),
            "add_months" => ("oracle_add_months", 2, 2),
            "last_day" => ("oracle_last_day", 1, 1),
            "months_between" => ("oracle_months_between", 2, 2),
            "next_day" => ("oracle_next_day", 2, 2),
            "to_timestamp_tz" => ("oracle_to_timestamp_tz", 1, 3),
            "from_tz" => ("oracle_from_tz", 2, 2),
            "sys_extract_utc" => ("oracle_sys_extract_utc", 1, 1),
            "tz_offset" => ("oracle_tz_offset", 1, 1),
            "numtodsinterval" => ("oracle_numtodsinterval", 2, 2),
            "numtoyminterval" => ("oracle_numtoyminterval", 2, 2),
            "to_dsinterval" => ("oracle_to_dsinterval", 1, 1),
            "to_yminterval" => ("oracle_to_yminterval", 1, 1),
            "regexp_like" => ("oracle_regexp_like", 2, 3),
            "regexp_count" => ("oracle_regexp_count", 2, 4),
            "regexp_substr" => ("oracle_regexp_substr", 2, 6),
            "regexp_instr" => ("oracle_regexp_instr", 2, 7),
            "regexp_replace" => ("oracle_regexp_replace", 2, 6),
            _ => return self.oracle_routine_call(name).map(Some),
        };
        if CONVERSIONS_WITH_DEFAULT.contains(&internal)
            && let Some(expr) = self.oracle_conversion_with_default(internal, most, name)?
        {
            return Ok(Some(expr));
        }
        let arguments = self.oracle_arguments()?;
        if arguments.len() < least {
            return Err(wrong_argument_count(name, true));
        }
        if arguments.len() > most {
            return Err(wrong_argument_count(name, false));
        }
        let expr = match internal {
            "nvl" | "coalesce" => function("coalesce", arguments, position),
            "nullif" | "cardinality" => function(internal, arguments, position),
            "nvl2" => {
                let mut arguments = arguments.into_iter();
                let (Some(tested), Some(present), Some(absent)) =
                    (arguments.next(), arguments.next(), arguments.next())
                else {
                    return Err(wrong_argument_count(name, true));
                };
                Expr {
                    kind: ExprKind::Case {
                        operand: None,
                        branches: vec![(
                            Expr {
                                kind: ExprKind::IsNull {
                                    expr: Box::new(tested),
                                    negated: true,
                                },
                                position,
                            },
                            present,
                        )],
                        otherwise: Some(Box::new(absent)),
                    },
                    position,
                }
            }
            _ => oracle_function(internal, arguments, position),
        };
        Ok(Some(expr))
    }
}

pub(crate) fn dialect_table_name(
    text: &str,
    settings: &Settings,
    dialect: crate::dialect::Dialect,
) -> SqlResult<Name> {
    let tokens = crate::lexer::tokenize_in(text, dialect)?;
    let mut parser = Parser::new(text, &tokens)
        .with_context(super::Parameters::Absent, settings)
        .in_dialect(dialect);
    let name = parser.table_name()?;
    if !matches!(parser.peek_kind(), TokenKind::End | TokenKind::Semicolon) {
        return Err(parser.unexpected());
    }
    Ok(name)
}

pub(crate) fn oracle_table_name(text: &str, settings: &Settings) -> SqlResult<Name> {
    let tokens = crate::lexer::tokenize_in(text, crate::dialect::Dialect::Oracle)?;
    let mut parser = Parser::new(text, &tokens)
        .with_context(super::Parameters::Absent, settings)
        .in_dialect(crate::dialect::Dialect::Oracle);
    let name = parser.table_name()?;
    if !matches!(parser.peek_kind(), TokenKind::End | TokenKind::Semicolon) {
        return Err(parser.unexpected());
    }
    Ok(name)
}

const BINARY_COLLATIONS: [&str; 3] = ["using_nls_comp", "binary", "using_nls_sort"];

impl Parser<'_> {
    pub(super) fn oracle_collation(&mut self) -> SqlResult<()> {
        let position = self.position();
        let name = self.label()?.to_ascii_lowercase();
        if BINARY_COLLATIONS.contains(&name.as_str()) {
            return Ok(());
        }
        Err(self
            .not_supported(&format!("the collation {}", name.to_ascii_uppercase()))
            .at(position))
    }

    pub(super) fn oracle_view_options(&mut self) -> SqlResult<()> {
        loop {
            if self.is_word("default") && self.is_word_at(1, "collation") {
                self.at += 2;
                self.oracle_collation()?;
            } else if self.take_word("bequeath") {
                if !self.take_word("current_user") {
                    self.expect_word("definer")?;
                }
            } else {
                return Ok(());
            }
        }
    }

    fn skip_balanced(&mut self) -> SqlResult<()> {
        self.expect(&TokenKind::LeftParen)?;
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek_kind() {
                TokenKind::End => return Err(self.unexpected()),
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    fn take_integer(&mut self) -> bool {
        if matches!(self.peek_kind(), TokenKind::Integer(_)) {
            self.at += 1;
            return true;
        }
        false
    }

    fn skip_compression(&mut self) {
        if self.take_integer() {
            return;
        }
        let _ = self.take_word("basic") || self.take_word("advanced");
        if self.take_word("for") {
            while [
                "oltp",
                "query",
                "archive",
                "all",
                "direct_load",
                "operations",
                "low",
                "high",
            ]
            .iter()
            .any(|word| self.is_word(word))
            {
                self.at += 1;
            }
        }
    }

    fn skip_partitioning(&mut self) -> SqlResult<()> {
        loop {
            match self.peek_kind() {
                TokenKind::LeftParen => self.skip_balanced()?,
                TokenKind::Integer(_) => self.at += 1,
                TokenKind::Word(word)
                    if [
                        "partition",
                        "subpartition",
                        "by",
                        "range",
                        "list",
                        "hash",
                        "reference",
                        "system",
                        "interval",
                        "template",
                        "partitions",
                        "subpartitions",
                        "store",
                        "in",
                        "automatic",
                        "consistent",
                        "columns",
                    ]
                    .contains(&word.as_ref()) =>
                {
                    self.at += 1;
                }
                _ => return Ok(()),
            }
        }
    }

    pub(super) fn skip_physical_properties(&mut self) -> SqlResult<()> {
        self.skip_physical_properties_of(PartitioningClause::Skipped)
    }

    pub(super) fn skip_table_physical_properties(&mut self) -> SqlResult<()> {
        self.skip_physical_properties_of(PartitioningClause::KeptWhenSupported)
    }

    fn skip_physical_properties_of(&mut self, partitioning: PartitioningClause) -> SqlResult<()> {
        loop {
            if self.is_word("segment") && self.is_word_at(1, "creation") {
                self.at += 2;
                if !self.take_word("immediate") {
                    self.expect_word("deferred")?;
                }
            } else if ["pctfree", "pctused", "initrans", "maxtrans", "pctthreshold"]
                .iter()
                .any(|word| self.is_word(word))
            {
                self.at += 1;
                if !self.take_integer() {
                    return Err(self.unexpected());
                }
            } else if (self.is_word("storage") || self.is_word("result_cache"))
                && self.peek_kind_at(1) == &TokenKind::LeftParen
            {
                self.at += 1;
                self.skip_balanced()?;
            } else if self.take_word("tablespace") {
                self.take_word("set");
                self.name()?;
            } else if [
                "logging",
                "nologging",
                "filesystem_like_logging",
                "nocompress",
                "cache",
                "nocache",
                "monitoring",
                "nomonitoring",
                "rowdependencies",
                "norowdependencies",
                "noparallel",
                "reverse",
                "visible",
                "invisible",
                "online",
                "overflow",
                "noinmemory",
            ]
            .iter()
            .any(|word| self.is_word(word))
            {
                self.at += 1;
            } else if self.take_word("compress") {
                self.skip_compression();
            } else if (self.is_word("row") || self.is_word("column"))
                && self.is_word_at(1, "store")
                && self.is_word_at(2, "compress")
            {
                self.at += 3;
                self.skip_compression();
            } else if self.take_word("parallel") {
                self.take_integer();
            } else if (self.is_word("enable") || self.is_word("disable"))
                && self.is_word_at(1, "row")
                && self.is_word_at(2, "movement")
            {
                self.at += 3;
            } else if self.is_word("no") && self.is_word_at(1, "inmemory") {
                self.at += 2;
            } else if self.take_word("inmemory") {
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_balanced()?;
                }
            } else if self.is_word("organization") {
                if self.is_word_at(1, "heap") || self.is_word_at(1, "index") {
                    self.at += 2;
                } else {
                    return Err(self.not_supported("ORGANIZATION EXTERNAL tables"));
                }
            } else if self.take_word("including") {
                self.name()?;
            } else if self.is_word("lob") && self.peek_kind_at(1) == &TokenKind::LeftParen {
                self.at += 1;
                self.skip_balanced()?;
                self.expect_word("store")?;
                self.expect_word("as")?;
                let _ = self.take_word("securefile") || self.take_word("basicfile");
                if !matches!(self.peek_kind(), TokenKind::LeftParen) && !self.at_physical_end() {
                    self.name()?;
                }
                if self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_balanced()?;
                }
            } else if self.is_word("compute") && self.is_word_at(1, "statistics") {
                self.at += 2;
            } else if self.is_word("default") && self.is_word_at(1, "collation") {
                self.at += 2;
                self.oracle_collation()?;
            } else if self.is_word("partition") && self.is_word_at(1, "by") {
                if partitioning == PartitioningClause::KeptWhenSupported
                    && self.partitioning_ends_statement()
                {
                    return Ok(());
                }
                self.skip_partitioning()?;
            } else if self.is_word("cluster") {
                return Err(self.not_supported("tables in a CLUSTER"));
            } else if self.is_word("nested") || self.is_word("xmltype") {
                return Err(self.not_supported("NESTED TABLE and XMLTYPE storage clauses"));
            } else {
                return Ok(());
            }
        }
    }

    fn partitioning_ends_statement(&mut self) -> bool {
        let start = self.at;
        let depth = self.depth;
        let placeholders_seen = self.placeholders_seen;
        let query_depth = self.query_depth;
        let queries = self.queries;
        let ends = self.partition_by().is_ok()
            && matches!(self.peek_kind(), TokenKind::End | TokenKind::Semicolon);
        self.at = start;
        self.depth = depth;
        self.placeholders_seen = placeholders_seen;
        self.query_depth = query_depth;
        self.queries = queries;
        ends
    }

    fn at_physical_end(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::End | TokenKind::Semicolon)
            || [
                "tablespace",
                "storage",
                "logging",
                "nologging",
                "enable",
                "disable",
            ]
            .iter()
            .any(|word| self.is_word(word))
    }

    pub(super) fn oracle_using_index(&mut self) -> SqlResult<Option<Name>> {
        if self.peek_kind() == &TokenKind::LeftParen {
            self.skip_balanced()?;
            return Ok(None);
        }
        let mut named = None;
        if matches!(
            self.peek_kind(),
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
        ) && !self.at_physical_end()
            && ![
                "pctfree",
                "initrans",
                "maxtrans",
                "compute",
                "compress",
                "nocompress",
                "pctused",
                "reverse",
                "local",
                "global",
                "online",
                "visible",
                "invisible",
                "noparallel",
                "parallel",
                "nosort",
                "sort",
                "validate",
                "novalidate",
                "rely",
                "norely",
                "segment",
                "indexing",
            ]
            .iter()
            .any(|word| self.is_word(word))
        {
            named = Some(self.table_name()?);
        }
        while self.take_word("local") || self.take_word("global") {
            if self.is_word("partition") && self.is_word_at(1, "by") {
                self.skip_partitioning()?;
            } else if self.peek_kind() == &TokenKind::LeftParen {
                self.skip_balanced()?;
            }
        }
        loop {
            if self.take_word("indexing") {
                if !self.take_word("partial") {
                    self.expect_word("full")?;
                }
            } else if !(self.take_word("nosort") || self.take_word("sort")) {
                break;
            }
        }
        self.skip_physical_properties()?;
        Ok(named)
    }

    pub(super) fn oracle_constraint_states(&mut self) -> SqlResult<bool> {
        Ok(self.oracle_constraint_state_list()?.enabled)
    }

    pub(super) fn oracle_constraint_state_list(&mut self) -> SqlResult<ConstraintStates> {
        let mut states = ConstraintStates {
            enabled: true,
            validated: true,
            using_index: None,
        };
        loop {
            if self.take_word("enable") {
                states.enabled = true;
            } else if self.take_word("disable") {
                states.enabled = false;
            } else if self.take_word("validate") {
                states.validated = true;
            } else if self.take_word("novalidate") {
                states.validated = false;
            } else if self.take_word("rely") || self.take_word("norely") {
            } else if self.is_word("using") && self.is_word_at(1, "index") {
                self.at += 2;
                if let Some(index) = self.oracle_using_index()? {
                    states.using_index = Some(index);
                }
            } else {
                return Ok(states);
            }
        }
    }

    pub(super) fn oracle_infix_level(&self) -> Option<Level> {
        let membership = |at: usize| {
            (self.is_word_at(at, "member") || self.is_word_at(at, "submultiset"))
                && self.is_word_at(at + 1, "of")
        };
        if membership(0) || (self.is_word("not") && membership(1)) {
            return Some(Level::Pattern);
        }
        let set_word = ["union", "intersect", "except"]
            .iter()
            .any(|word| self.is_word_at(1, word));
        (self.is_word("multiset") && set_word).then_some(Level::Additive)
    }

    pub(super) fn oracle_collection_infix(&mut self, left: Expr) -> SqlResult<Expr> {
        let position = left.position;
        if self.take_word("multiset") {
            let all = |parser: &mut Self| {
                if parser.take_word("distinct") {
                    false
                } else {
                    parser.take_word("all");
                    true
                }
            };
            let name = if self.take_word("union") {
                if all(self) {
                    oracle_collections::MULTISET_UNION_ALL
                } else {
                    oracle_collections::MULTISET_UNION_DISTINCT
                }
            } else if self.take_word("intersect") {
                if all(self) {
                    oracle_collections::MULTISET_INTERSECT_ALL
                } else {
                    oracle_collections::MULTISET_INTERSECT_DISTINCT
                }
            } else {
                self.expect_word("except")?;
                if all(self) {
                    oracle_collections::MULTISET_EXCEPT_ALL
                } else {
                    oracle_collections::MULTISET_EXCEPT_DISTINCT
                }
            };
            let right = self.expression_above(Level::Additive)?;
            return Ok(oracle_function(name, vec![left, right], position));
        }
        let negated = self.take_word("not");
        let name = if self.take_word("member") {
            oracle_collections::MEMBER_OF
        } else {
            self.expect_word("submultiset")?;
            oracle_collections::SUBMULTISET_OF
        };
        self.expect_word("of")?;
        let right = self.expression_above(Level::Pattern)?;
        let test = oracle_function(name, vec![left, right], position);
        Ok(if negated {
            Expr {
                kind: ExprKind::Unary(UnaryOperator::Not, Box::new(test)),
                position,
            }
        } else {
            test
        })
    }

    pub(super) fn oracle_collection_table(&mut self) -> SqlResult<TableReference> {
        let position = self.position();
        self.at += 2;
        let mut reference = if self.is_word("dbms_xplan")
            && self.peek_kind_at(1) == &TokenKind::Dot
            && self.is_word_at(2, "display")
        {
            self.plan_display(position)?
        } else if self.at_table_function() {
            self.table_function()?
        } else {
            let collection = self.expression()?;
            TableReference {
                name: Name {
                    text: ORACLE_COLLECTION_TABLE.to_owned(),
                    position,
                },
                alias: None,
                derived: None,
                generated: Some(Box::new(GeneratedTable::Function(TableFunction {
                    name: ORACLE_COLLECTION_TABLE.to_owned(),
                    arguments: vec![collection],
                    ordinality: false,
                    column_names: Vec::new(),
                    column_types: Vec::new(),
                    together: Vec::new(),
                    position,
                }))),
                only: false,
                partition_selection: None,
                system_time: None,
            }
        };
        self.expect(&TokenKind::RightParen)?;
        if self.take_word("as") || self.at_bare_alias() {
            let alias = self.name()?.text;
            reference.name.text.clone_from(&alias);
            reference.alias = Some(alias);
        }
        Ok(reference)
    }
}

impl Parser<'_> {
    fn plan_display(&mut self, position: usize) -> SqlResult<TableReference> {
        self.at += 3;
        let mut arguments = Vec::new();
        if self.take(&TokenKind::LeftParen) && !self.take(&TokenKind::RightParen) {
            loop {
                arguments.push(self.expression()?);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        Ok(TableReference {
            name: Name {
                text: ORACLE_COLLECTION_TABLE.to_owned(),
                position,
            },
            alias: None,
            derived: None,
            generated: Some(Box::new(GeneratedTable::Function(TableFunction {
                name: crate::explain::PLAN_DISPLAY_FUNCTION.to_owned(),
                arguments,
                ordinality: false,
                column_names: Vec::new(),
                column_types: Vec::new(),
                together: Vec::new(),
                position,
            }))),
            only: false,
            partition_selection: None,
            system_time: None,
        })
    }
}

fn oracle_identity_seed(
    options: &SequenceOptions,
    sql_type: SqlType,
) -> SqlResult<Option<IdentitySeed>> {
    let invalid = |code: u16, message: &str| {
        SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message).with_oracle_code(code)
    };
    let (low, high) = integer_type_range(sql_type).unwrap_or((i64::MIN, i64::MAX));
    let increment = options.increment.unwrap_or(1);
    if increment == 0 {
        return Err(invalid(4002, "INCREMENT must be a nonzero integer"));
    }
    let ascending = increment > 0;
    let min = options.min.flatten();
    let max = options.max.flatten();
    if let (Some(min), Some(max)) = (min, max)
        && min >= max
    {
        return Err(invalid(4004, "MINVALUE must be less than MAXVALUE"));
    }
    let start = options.start.unwrap_or(if ascending {
        min.unwrap_or(1)
    } else {
        max.unwrap_or(-1)
    });
    if start < min.unwrap_or(low) {
        return Err(invalid(4006, "START WITH cannot be less than MINVALUE"));
    }
    if start > max.unwrap_or(high) {
        return Err(invalid(4008, "START WITH cannot be more than MAXVALUE"));
    }
    let limited = if ascending {
        max.is_some_and(|max| max < high)
    } else {
        min.is_some_and(|min| min > low)
    };
    if limited || options.cycle == Some(true) {
        return Err(SqlError::not_supported(
            "identity options that end or cycle the identity before its type's range (MAXVALUE, MINVALUE, CYCLE) are not supported yet",
        ));
    }
    let seed = IdentitySeed {
        seed: start,
        increment,
    };
    Ok((seed != IdentitySeed::ONE_BY_ONE).then_some(seed))
}

pub(super) struct ConstraintStates {
    pub(super) enabled: bool,
    pub(super) validated: bool,
    pub(super) using_index: Option<Name>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartitioningClause {
    Skipped,
    KeptWhenSupported,
}

const DATABASE_LINK_SCHEMA_PREFIX: &str = "eggdb_dblink_";

/// The local schema a database link's remote tables are imported into.
pub(crate) fn database_link_schema(link: &str) -> String {
    format!(
        "{DATABASE_LINK_SCHEMA_PREFIX}{}",
        link.to_ascii_lowercase().replace('.', "_")
    )
}

/// The source URL a database link's `USING` string names; Oracle connect strings are refused,
/// since EggDB does not speak Oracle's wire protocol (D10).
pub(crate) fn database_link_source(using: &str, user: Option<&str>) -> SqlResult<String> {
    let trimmed = using.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "a database link to an Oracle database needs Oracle's wire protocol, which EggDB does not speak; give USING a postgresql://, mysql:// or sqlserver:// URL",
        )
        .with_oracle_code(2019));
    };
    if !matches!(scheme, "postgres" | "postgresql" | "mysql" | "sqlserver") {
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("a database link cannot reach {scheme}:// sources; give USING a postgresql://, mysql:// or sqlserver:// URL"),
        )
        .with_oracle_code(2019));
    }
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.contains('@') {
        if authority
            .split('@')
            .next()
            .is_some_and(|account| account.contains(':'))
        {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "keep the password out of the link's URL: the eggdb program reads it from EGGDB_FOREIGN_PASSFILE",
            ));
        }
        return Ok(trimmed.to_owned());
    }
    match user {
        Some(user) => Ok(format!("{scheme}://{user}@{rest}")),
        None => Ok(trimmed.to_owned()),
    }
}

impl Parser<'_> {
    fn at_database_link(&self) -> bool {
        let mut ahead = 1;
        for optional in ["shared", "public"] {
            if self.is_word_at(ahead, optional) {
                ahead += 1;
            }
        }
        self.is_word_at(ahead, "database") && self.is_word_at(ahead + 1, "link")
    }

    fn database_link_statement(&mut self) -> SqlResult<Statement> {
        let creating = self.take_word("create");
        if !creating {
            self.expect_word("drop")?;
        }
        self.take_word("shared");
        self.take_word("public");
        self.expect_word("database")?;
        self.expect_word("link")?;
        let mut name = self.name()?;
        while self.take(&TokenKind::Dot) {
            let part = self.name()?;
            name.text = format!("{}.{}", name.text, part.text);
        }
        name.text = name.text.to_ascii_lowercase();
        if !creating {
            return Ok(Statement::ForeignData(Box::new(
                crate::foreign_tables::ForeignDataCommand::DropServer {
                    names: vec![name],
                    if_exists: false,
                    cascade: true,
                },
            )));
        }
        let mut user = None;
        if self.take_word("connect") {
            self.expect_word("to")?;
            if !self.take_word("current_user") {
                user = Some(self.name()?.text);
                self.expect_word("identified")?;
                self.expect_word("by")?;
                self.at += 1;
            }
        }
        self.expect_word("using")?;
        let TokenKind::String(using) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let source = database_link_source(using, user.as_deref())?;
        self.at += 1;
        Ok(Statement::ForeignData(Box::new(
            crate::foreign_tables::ForeignDataCommand::CreateServer {
                name,
                wrapper: "oracle_dblink".to_owned(),
                options: vec![("source".to_owned(), source)],
                if_not_exists: false,
            },
        )))
    }

    pub(super) fn database_link_table(&mut self, table: Name) -> SqlResult<Name> {
        let TokenKind::Variable(link) = self.peek_kind() else {
            return Ok(table);
        };
        let Some(link) = link.strip_prefix('@').filter(|link| !link.starts_with('@')) else {
            return Ok(table);
        };
        let schema = database_link_schema(link);
        self.at += 1;
        Ok(Name {
            text: crate::schemas::written_qualified(
                &schema,
                crate::schemas::base_name(&table.text),
            ),
            position: table.position,
        })
    }
}
