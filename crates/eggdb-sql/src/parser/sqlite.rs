use super::{Level, Parser};
use crate::ast::InsertValue;
use crate::ast::{
    AggregateFunction, BinaryOperator, ColumnDefinition, ConflictResolution, ConflictTarget, Expr,
    ExprKind, GeneratedTable, Literal, Name, OnDuplicate, Pragma, Statement, TableFunction,
    TableReference, UnaryOperator,
};
use crate::collations::TextOrder;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::children_mut;
use crate::lexer::TokenKind;
use crate::settings::Settings;
use crate::type_affinity::TypeAffinity;
use crate::types::SqlType;

/// The SQLite release whose documented behaviour EggDB's SQLite dialect follows, as
/// `sqlite_version()` reports it.
pub const SQLITE_COMPATIBLE_VERSION: &str = "3.51.0";

pub(super) fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "add"
            | "all"
            | "alter"
            | "and"
            | "as"
            | "autoincrement"
            | "between"
            | "case"
            | "check"
            | "collate"
            | "commit"
            | "constraint"
            | "create"
            | "default"
            | "deferrable"
            | "delete"
            | "distinct"
            | "drop"
            | "else"
            | "escape"
            | "except"
            | "exists"
            | "foreign"
            | "from"
            | "group"
            | "having"
            | "in"
            | "index"
            | "insert"
            | "intersect"
            | "into"
            | "is"
            | "isnull"
            | "join"
            | "limit"
            | "not"
            | "notnull"
            | "null"
            | "on"
            | "or"
            | "order"
            | "primary"
            | "references"
            | "select"
            | "set"
            | "table"
            | "then"
            | "to"
            | "transaction"
            | "union"
            | "unique"
            | "update"
            | "using"
            | "values"
            | "when"
            | "where"
    )
}

pub(super) fn is_clause_word(word: &str) -> bool {
    matches!(
        word,
        "glob" | "regexp" | "match" | "collate" | "without" | "strict" | "indexed"
    )
}

fn literal(literal: Literal, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(literal),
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

fn sqlite_function(name: &'static str, arguments: Vec<Expr>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::SqliteFunction { name, arguments },
        position,
    }
}

fn text_value(value: String, position: usize) -> Expr {
    Expr {
        kind: ExprKind::SessionValue {
            name: "value",
            value,
        },
        position,
    }
}

fn integer_value(value: i64, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Cast {
            expr: Box::new(literal(Literal::Integer(value), position)),
            sql_type: SqlType::BigInt,
        },
        position,
    }
}

pub(super) fn null_if_zero(divisor: Expr) -> Expr {
    let position = divisor.position;
    function(
        "nullif",
        vec![divisor, literal(Literal::Integer(0), position)],
        position,
    )
}

pub(super) fn without_negative_limit(limit: Expr) -> Expr {
    match limit.kind {
        ExprKind::Literal(Literal::Integer(number)) if number < 0 => {
            literal(Literal::Null, limit.position)
        }
        _ => limit,
    }
}

pub(super) fn without_negative_offset(offset: Expr) -> Expr {
    match offset.kind {
        ExprKind::Literal(Literal::Integer(number)) if number < 0 => {
            literal(Literal::Integer(0), offset.position)
        }
        _ => offset,
    }
}

pub(super) fn scalar_min_max(expr: Expr) -> Expr {
    match expr.kind {
        ExprKind::Function { name, arguments } if name == "min" || name == "max" => {
            let internal = if name == "min" {
                "sqlite_min"
            } else {
                "sqlite_max"
            };
            sqlite_function(internal, arguments, expr.position)
        }
        kind => Expr {
            kind,
            position: expr.position,
        },
    }
}

fn is_boolean_valued(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Binary(operator, _, _) => matches!(
            operator,
            BinaryOperator::Equal
                | BinaryOperator::NotEqual
                | BinaryOperator::Less
                | BinaryOperator::LessOrEqual
                | BinaryOperator::Greater
                | BinaryOperator::GreaterOrEqual
        ),
        ExprKind::Unary(UnaryOperator::Not, _)
        | ExprKind::And(_)
        | ExprKind::Or(_)
        | ExprKind::IsNull { .. }
        | ExprKind::IsTruth { .. }
        | ExprKind::IsDistinctFrom { .. }
        | ExprKind::Between { .. }
        | ExprKind::InList { .. }
        | ExprKind::Like { .. }
        | ExprKind::Literal(Literal::Null | Literal::Boolean(_)) => true,
        ExprKind::SqliteFunction { name, .. } => matches!(*name, "sqlite_truth" | "sqlite_glob"),
        _ => false,
    }
}

pub(super) fn checked_escape(escape: Expr) -> SqlResult<Expr> {
    if let ExprKind::Literal(Literal::String(text)) = &escape.kind
        && text.chars().count() != 1
    {
        return Err(SqlError::new(
            SqlState::INVALID_ESCAPE_SEQUENCE,
            "ESCAPE expression must be a single character",
        )
        .at(escape.position));
    }
    Ok(escape)
}

pub(super) fn glob(expr: Expr, pattern: Expr, negated: bool) -> SqlResult<Expr> {
    let position = expr.position;
    let converted = match &pattern.kind {
        ExprKind::Literal(Literal::String(text)) => glob_as_like(text),
        _ => None,
    };
    let Some(converted) = converted else {
        let matched = sqlite_function("sqlite_glob", vec![pattern, expr], position);
        return Ok(if negated {
            Expr {
                kind: ExprKind::Unary(UnaryOperator::Not, Box::new(matched)),
                position,
            }
        } else {
            matched
        });
    };
    Ok(Expr {
        kind: ExprKind::Like {
            expr: Box::new(expr),
            pattern: Box::new(literal(Literal::String(converted), pattern.position)),
            negated,
            case_insensitive: false,
        },
        position,
    })
}

fn glob_as_like(text: &str) -> Option<String> {
    let mut converted = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '*' => converted.push('%'),
            '?' => converted.push('_'),
            '%' | '_' | '\\' => {
                converted.push('\\');
                converted.push(character);
            }
            '[' => return None,
            other => converted.push(other),
        }
    }
    Some(converted)
}

fn point_excluded_values(expr: &mut Expr) {
    if let ExprKind::Column {
        qualifier: Some(qualifier),
        name,
    } = &expr.kind
        && qualifier == "excluded"
    {
        let column = Expr {
            kind: ExprKind::Column {
                qualifier: None,
                name: name.clone(),
            },
            position: expr.position,
        };
        expr.kind = ExprKind::Function {
            name: "values".to_owned(),
            arguments: vec![column],
        };
        return;
    }
    if let ExprKind::Subquery(subquery) = &mut expr.kind {
        crate::expression_walk::replace_in_query(&mut subquery.query, &mut |inner| {
            crate::row_versions::relabelled(inner, "excluded", crate::row_versions::EXCLUDED_LABEL)
        });
    }
    for child in children_mut(expr) {
        point_excluded_values(child);
    }
}

fn wrong_argument_count(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("wrong number of arguments to function {}()", name.text),
    )
    .with_sqlite_code(1)
    .at(name.position)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

/// The affinity SQLite gives a column declared with this type.
pub(crate) fn affinity_of(declared: &str) -> TypeAffinity {
    match affinity(&declared.to_ascii_lowercase()) {
        Affinity::Integer => TypeAffinity::Integer,
        Affinity::Text => TypeAffinity::Text,
        Affinity::Real => TypeAffinity::Real,
        Affinity::Blob => TypeAffinity::Blob,
        Affinity::Numeric => TypeAffinity::Numeric,
    }
}

fn column_type(declared: &str) -> SqlType {
    match affinity(declared) {
        Affinity::Integer => SqlType::BigInt,
        Affinity::Text => SqlType::Dynamic(TypeAffinity::Text),
        Affinity::Real => SqlType::Dynamic(TypeAffinity::Real),
        Affinity::Blob => SqlType::Dynamic(TypeAffinity::Blob),
        Affinity::Numeric => SqlType::Dynamic(TypeAffinity::Numeric),
    }
}

fn cast_type(declared: &str) -> SqlType {
    match affinity(declared) {
        Affinity::Integer => SqlType::BigInt,
        Affinity::Text => SqlType::Text,
        Affinity::Real => SqlType::Double,
        Affinity::Blob if declared.is_empty() => SqlType::Text,
        Affinity::Blob => SqlType::DYNAMIC,
        Affinity::Numeric if matches!(declared, "boolean" | "bool") => SqlType::BigInt,
        Affinity::Numeric if ["date", "time"].iter().any(|word| declared.contains(word)) => {
            SqlType::Text
        }
        Affinity::Numeric => SqlType::Double,
    }
}

fn affinity(declared: &str) -> Affinity {
    let upper = declared.to_ascii_uppercase();
    if upper.contains("INT") {
        Affinity::Integer
    } else if upper.contains("CHAR") || upper.contains("CLOB") || upper.contains("TEXT") {
        Affinity::Text
    } else if upper.contains("BLOB") || upper.is_empty() {
        Affinity::Blob
    } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

impl<'t> Parser<'t> {
    fn sqlite_settings<T>(&self, read: impl FnOnce(&Settings) -> T) -> T {
        match self.settings {
            Some(settings) => read(settings),
            None => read(&Settings::default()),
        }
    }

    pub(super) fn condition(&self, expr: Expr) -> Expr {
        if !self.sqlite() || is_boolean_valued(&expr) {
            return expr;
        }
        let position = expr.position;
        sqlite_function("sqlite_truth", vec![expr], position)
    }

    pub(super) fn sqlite_statement(&mut self) -> SqlResult<Option<Statement>> {
        let TokenKind::Word(word) = self.peek_kind() else {
            return Ok(None);
        };
        let statement = match word.as_ref() {
            "pragma" => self.pragma()?,
            "begin" => {
                self.at += 1;
                let _ = self.take_word("deferred")
                    || self.take_word("immediate")
                    || self.take_word("exclusive");
                self.take_word("transaction");
                Statement::Begin {
                    read_only: None,
                    isolation: None,
                }
            }
            "replace" if self.is_word_at(1, "into") => self.insert()?,
            "vacuum" | "reindex" => {
                let tag = if word.eq_ignore_ascii_case("vacuum") {
                    "VACUUM"
                } else {
                    "REINDEX"
                };
                let started_at = self.position();
                self.at += 1;
                if tag == "VACUUM" {
                    if matches!(
                        self.peek_kind(),
                        TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
                    ) && !self.is_word("into")
                    {
                        self.name()?;
                    }
                    if self.is_word("into") {
                        self.at += 1;
                        let position = self.position();
                        let TokenKind::String(path) = self.peek_kind() else {
                            return Err(self.not_supported("VACUUM INTO with an expression"));
                        };
                        let path = path.as_ref().to_owned();
                        self.at += 1;
                        return Ok(Some(Statement::VacuumInto(crate::ast::VacuumInto {
                            path,
                            position,
                        })));
                    }
                    return Ok(Some(self.sqlite_vacuum(started_at)));
                } else if matches!(
                    self.peek_kind(),
                    TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
                ) {
                    self.table_name()?;
                }
                Statement::Ignored { tag, notice: None }
            }
            "attach" => {
                self.at += 1;
                self.take_word("database");
                let path = match self.peek_kind() {
                    TokenKind::String(text) => text.as_ref().to_owned(),
                    TokenKind::Word(word) => word.to_string(),
                    TokenKind::QuotedIdentifier(word) => word.clone(),
                    _ => return Err(self.unexpected()),
                };
                self.at += 1;
                self.expect_word("as")?;
                Statement::Attach {
                    path,
                    alias: self.name()?,
                }
            }
            "detach" => {
                self.at += 1;
                self.take_word("database");
                Statement::Detach(self.name()?)
            }
            _ => return Ok(None),
        };
        Ok(Some(statement))
    }

    fn pragma(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let mut name = self.label()?.to_ascii_lowercase();
        if self.take(&TokenKind::Dot) {
            if !matches!(name.as_str(), "main" | "temp")
                && !self
                    .sqlite_settings(|settings| settings.sqlite.attached_paths.contains_key(&name))
            {
                return Err(SqlError::new(
                    SqlState::INVALID_CATALOG_NAME,
                    format!("unknown database {name}"),
                )
                .with_sqlite_code(1));
            }
            name = self.label()?.to_ascii_lowercase();
        }
        let (argument, assigned) = if self.take_operator("=") {
            (Some(self.pragma_value()?), true)
        } else if self.take(&TokenKind::LeftParen) {
            let value = self.pragma_value()?;
            self.expect(&TokenKind::RightParen)?;
            (Some(value), false)
        } else {
            (None, false)
        };
        Ok(Statement::Pragma(Pragma {
            name,
            argument,
            assigned,
        }))
    }

    fn pragma_value(&mut self) -> SqlResult<String> {
        let negative = self.take_operator("-");
        if !negative {
            self.take_operator("+");
        }
        let value = match self.peek_kind() {
            TokenKind::Word(word) => word.as_ref().to_owned(),
            TokenKind::QuotedIdentifier(name) => name.clone(),
            TokenKind::String(text) => text.as_ref().to_owned(),
            TokenKind::Integer(digits) | TokenKind::Decimal(digits) => (*digits).to_owned(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        Ok(if negative { format!("-{value}") } else { value })
    }

    pub(super) fn sqlite_type(&mut self) -> SqlResult<(SqlType, bool)> {
        let declared = self.sqlite_declared_type()?;
        Ok((column_type(&declared), declared == "integer"))
    }

    pub(super) fn sqlite_cast_type(&mut self) -> SqlResult<SqlType> {
        let declared = self.sqlite_declared_type()?;
        Ok(cast_type(&declared))
    }

    /// The function `CAST(x AS type)` is kept as.
    pub(super) fn sqlite_cast_function(&mut self) -> SqlResult<&'static str> {
        let declared = self.sqlite_declared_type()?;
        Ok(match affinity(&declared) {
            Affinity::Integer => "sqlite_cast_integer",
            Affinity::Text => "sqlite_cast_text",
            Affinity::Blob => "sqlite_cast_blob",
            Affinity::Real => "sqlite_cast_real",
            Affinity::Numeric => "sqlite_cast_numeric",
        })
    }

    /// `INDEXED BY name` and `NOT INDEXED` after a table: the planner chooses its index itself,
    /// so only the name is checked, before the statement runs.
    pub(super) fn sqlite_index_choice(&mut self) -> SqlResult<()> {
        if self.is_word("indexed") && self.is_word_at(1, "by") {
            self.at += 2;
            self.name()?;
        } else if self.is_word("not") && self.is_word_at(1, "indexed") {
            self.at += 2;
        }
        Ok(())
    }

    /// The aggregates SQLite 3.44 and later have: `string_agg`, `median` and the percentiles.
    pub(super) fn sqlite_newer_aggregate(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        let position = name.position;
        let (function, scale) = match name.text.as_str() {
            "string_agg" => {
                let start = self.at;
                let count = self.call_arguments_counted()?;
                if count != 2 {
                    return Err(wrong_argument_count(name));
                }
                self.at = start;
                return self.group_concat(name).map(Some);
            }
            "median" | "percentile_cont" => (AggregateFunction::PercentileCont, 1.0),
            "percentile" => (AggregateFunction::PercentileCont, 100.0),
            "percentile_disc" => (AggregateFunction::PercentileDisc, 1.0),
            _ => return Ok(None),
        };
        let mut arguments = self.call_arguments()?.into_iter();
        let wanted = if name.text == "median" { 1 } else { 2 };
        let (Some(value), true) = (arguments.next(), arguments.len() + 1 == wanted) else {
            return Err(wrong_argument_count(name));
        };
        let real = |value: f64| Expr {
            kind: ExprKind::Constant {
                value: crate::types::Value::Double(value),
                sql_type: Some(SqlType::Double),
            },
            position,
        };
        let fraction = match arguments.next() {
            None => real(0.5),
            Some(fraction) => Expr {
                kind: ExprKind::Binary(
                    BinaryOperator::Divide,
                    Box::new(sqlite_function(
                        "sqlite_cast_real",
                        vec![fraction],
                        position,
                    )),
                    Box::new(real(scale)),
                ),
                position,
            },
        };
        let ordered = Expr {
            kind: ExprKind::Function {
                name: crate::aggregate::ORDERED_SET_ARGUMENTS.to_owned(),
                arguments: vec![value.clone(), fraction],
            },
            position,
        };
        let order = vec![crate::ast::OrderItem {
            expr: value,
            descending: false,
            nulls_first: Some(false),
        }];
        Ok(Some(Expr {
            kind: ExprKind::Aggregate {
                function,
                argument: Some(Box::new(crate::aggregate::ordered_arguments(
                    ordered, order,
                ))),
                distinct: false,
            },
            position,
        }))
    }

    fn call_arguments_counted(&mut self) -> SqlResult<usize> {
        let mut depth = 0usize;
        let mut commas = 0;
        loop {
            match self.peek_kind() {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(commas + 1);
                    }
                }
                TokenKind::Comma if depth == 1 => commas += 1,
                TokenKind::Word(word) if depth == 1 && word == "order" => return Ok(commas + 1),
                TokenKind::End => return Err(self.unexpected()),
                _ => {}
            }
            self.at += 1;
        }
    }

    fn sqlite_declared_type(&mut self) -> SqlResult<String> {
        let mut words = Vec::new();
        while let TokenKind::Word(word) = self.peek_kind() {
            if matches!(
                word.as_ref(),
                "constraint"
                    | "primary"
                    | "not"
                    | "null"
                    | "unique"
                    | "check"
                    | "default"
                    | "collate"
                    | "references"
                    | "generated"
                    | "as"
            ) {
                break;
            }
            words.push(word.as_ref().to_owned());
            self.at += 1;
        }
        if !words.is_empty() && self.take(&TokenKind::LeftParen) {
            for _ in 0..2 {
                self.take_operator("-");
                self.take_operator("+");
                match self.peek_kind() {
                    TokenKind::Integer(_) | TokenKind::Decimal(_) => self.at += 1,
                    _ => return Err(self.unexpected()),
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        Ok(words.join(" "))
    }

    pub(super) fn sqlite_conflict_clause(&mut self) -> SqlResult<()> {
        if self.is_word("on") && self.is_word_at(1, "conflict") {
            self.at += 2;
            self.sqlite_conflict_resolution()?;
        }
        Ok(())
    }

    pub(super) fn sqlite_column_definition(&mut self) -> SqlResult<(ColumnDefinition, bool)> {
        let name = self.name()?;
        let (sql_type, exact_integer) = self.sqlite_type()?;
        let mut column = ColumnDefinition {
            name,
            sql_type,
            not_null: false,
            primary_key: false,
            default: None,
            default_dialect: crate::Dialect::PostgreSql,
            auto_increment: false,
            serial: false,
            identity_seed: None,
            generated_always: false,
            identity_on_null: false,
            sequence_identity: None,
            on_update_current_timestamp: false,
            unique: None,
            unique_nulls_not_distinct: false,
            constraints: Vec::new(),
            comment: None,
            generated: None,
        };
        let mut autoincrement = None;
        loop {
            let constraint = if self.take_word("constraint") {
                Some(self.name()?)
            } else {
                None
            };
            if self.column_constraint(&mut column, constraint)? {
                continue;
            }
            if self.take_word("primary") {
                self.expect_word("key")?;
                let descending = self.take_word("desc");
                if !descending {
                    self.take_word("asc");
                }
                self.sqlite_conflict_clause()?;
                column.primary_key = true;
                column.auto_increment = exact_integer && !descending;
                if self.is_word("autoincrement") {
                    autoincrement = Some(self.position());
                    self.at += 1;
                }
            } else if self.take_word("not") {
                self.expect_word("null")?;
                self.sqlite_conflict_clause()?;
                column.not_null = true;
            } else if self.take_word("null") {
                column.not_null = false;
            } else if self.is_word("default") {
                self.at += 1;
                let start = self.position();
                let expr = if self.peek_kind() == &TokenKind::LeftParen {
                    self.expression()?
                } else {
                    self.binary_operand()?
                };
                let end = self.tokens[self.at.saturating_sub(1)].end;
                let source = self.text.get(start..end).unwrap_or("").to_owned();
                let expr = match expr.kind {
                    ExprKind::Literal(Literal::Boolean(flag)) => {
                        literal(Literal::Integer(i64::from(flag)), expr.position)
                    }
                    _ => expr,
                };
                column.default = Some((expr, source));
            } else if self.take_word("unique") {
                self.sqlite_conflict_clause()?;
                column.unique = Some(None);
            } else if self.is_word("collate") {
                self.at += 1;
                let collation = self.label()?;
                column.sql_type = self.sqlite_column_order(column.sql_type, &collation)?;
            } else if self.starts_generation() {
                self.generation_clause(&mut column, true)?;
            } else if ["generated", "as"].iter().any(|word| self.is_word(word)) {
                return Err(self.unexpected());
            } else {
                break;
            }
        }
        if let Some(position) = autoincrement
            && !column.auto_increment
        {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
            )
            .with_sqlite_code(1)
            .at(position));
        }
        if column.sql_type == SqlType::BigInt && !column.auto_increment {
            column.sql_type = SqlType::Dynamic(TypeAffinity::Integer);
        }
        Ok((column, exact_integer))
    }

    pub(super) fn sqlite_table_finish(
        &mut self,
        table: &Name,
        columns: &mut [ColumnDefinition],
        primary_key: &Option<(Vec<Name>, usize)>,
        integer_columns: &[bool],
    ) -> SqlResult<()> {
        if table.text.starts_with("sqlite_") && !self.reserved_names_allowed {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("object name reserved for internal use: {}", table.text),
            )
            .with_sqlite_code(1)
            .at(table.position));
        }
        if let Some((names, _)) = primary_key
            && let [only] = names.as_slice()
            && let Some(index) = columns
                .iter()
                .position(|column| column.name.text == only.text)
            && integer_columns.get(index) == Some(&true)
        {
            columns[index].auto_increment = true;
            columns[index].sql_type = SqlType::BigInt;
        }
        let mut without_rowid = false;
        let mut strict = false;
        loop {
            if self.take_word("without") {
                let position = self.position();
                let word = self.label()?;
                if word != "rowid" {
                    return Err(SqlError::syntax(
                        format!("unknown table option: {word}"),
                        position,
                    ));
                }
                without_rowid = true;
            } else if self.take_word("strict") {
                strict = true;
            } else {
                break;
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        if without_rowid {
            let has_key = primary_key.is_some() || columns.iter().any(|column| column.primary_key);
            if !has_key {
                return Err(SqlError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    format!("PRIMARY KEY missing on table {}", table.text),
                )
                .with_sqlite_code(1)
                .at(table.position));
            }
            for column in columns.iter_mut() {
                column.auto_increment = false;
            }
        }
        if strict {
            for column in columns.iter_mut() {
                if column.sql_type == SqlType::Dynamic(TypeAffinity::Integer) {
                    column.sql_type = SqlType::BigInt;
                }
            }
        }
        Ok(())
    }

    pub(super) fn sqlite_conflict_resolution(&mut self) -> SqlResult<ConflictResolution> {
        let resolution = if self.take_word("replace") {
            ConflictResolution::Replace
        } else if self.take_word("ignore") {
            ConflictResolution::Ignore
        } else if self.take_word("rollback") {
            ConflictResolution::Rollback
        } else if self.take_word("fail") {
            ConflictResolution::Fail
        } else if self.take_word("abort") {
            ConflictResolution::Abort
        } else {
            return Err(self.unexpected());
        };
        Ok(resolution)
    }

    pub(super) fn sqlite_upsert(
        &mut self,
        table: &crate::ast::TableReference,
    ) -> SqlResult<(OnDuplicate, Option<ConflictTarget>)> {
        self.expect_word("on")?;
        self.expect_word("conflict")?;
        let target = if self.postgresql() && self.take_word("on") {
            self.expect_word("constraint")?;
            Some(ConflictTarget::Constraint(self.name()?))
        } else if self.peek_kind() == &TokenKind::LeftParen {
            Some(self.conflict_inference()?)
        } else {
            None
        };
        let targeted = target.is_some();
        self.expect_word("do")?;
        if self.take_word("nothing") {
            return Ok((OnDuplicate::Ignore, target));
        }
        let update_position = self.position();
        self.expect_word("update")?;
        if self.postgresql() && !targeted {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                "ON CONFLICT DO UPDATE requires inference specification or constraint name",
            )
            .with_hint("For example, ON CONFLICT (column_name).")
            .at(update_position));
        }
        self.expect_word("set")?;
        let mut assignments = Vec::new();
        loop {
            if self.peek_kind() == &TokenKind::LeftParen {
                assignments.extend(self.column_list_assignment()?);
            } else {
                let name = self.name()?;
                self.assignment_to(name, table, &mut assignments)?;
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        for (_, value) in &mut assignments {
            if let InsertValue::Expr(expr) = value {
                point_excluded_values(expr);
            }
        }
        let filter = if self.take_word("where") {
            let mut filter = self.expression()?;
            point_excluded_values(&mut filter);
            Some(filter)
        } else {
            None
        };
        if self.is_word("on") {
            return Err(self.not_supported("more than one ON CONFLICT clause"));
        }
        Ok((OnDuplicate::Update(assignments, filter), target))
    }

    fn conflict_inference(&mut self) -> SqlResult<ConflictTarget> {
        let opening = self.position();
        self.expect(&TokenKind::LeftParen)?;
        let mut columns = Vec::new();
        let mut expressions = Vec::new();
        loop {
            let plain_column = matches!(
                self.peek_kind(),
                TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
            ) && (matches!(
                self.peek_kind_at(1),
                TokenKind::Comma | TokenKind::RightParen
            ) || ["asc", "desc", "nulls"]
                .iter()
                .any(|word| self.is_word_at(1, word)));
            if plain_column {
                columns.push(self.name()?);
            } else {
                match self.expression()? {
                    Expr {
                        kind:
                            ExprKind::Column {
                                qualifier: None,
                                name,
                            },
                        position,
                    } => columns.push(Name {
                        text: name,
                        position,
                    }),
                    expr => expressions.push(expr),
                }
            }
            self.conflict_element_order(opening)?;
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        let predicate = if self.take_word("where") {
            Some(self.expression()?)
        } else {
            None
        };
        Ok(ConflictTarget::Inferred {
            columns,
            expressions,
            predicate,
        })
    }

    fn conflict_element_order(&mut self, opening: usize) -> SqlResult<()> {
        if self.is_word("asc") || self.is_word("desc") {
            if self.postgresql() {
                return Err(SqlError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    "ASC/DESC is not allowed in ON CONFLICT clause",
                )
                .at(opening));
            }
            self.at += 1;
        }
        if self.postgresql() && self.is_word("nulls") {
            return Err(SqlError::new(
                SqlState::INVALID_COLUMN_REFERENCE,
                "NULLS FIRST/LAST is not allowed in ON CONFLICT clause",
            )
            .at(opening));
        }
        Ok(())
    }

    pub(super) fn sqlite_infix_level(&self) -> Option<Level> {
        match self.peek_kind() {
            TokenKind::Operator("==") => Some(Level::Comparison),
            TokenKind::Word(word) if word == "glob" => Some(Level::Pattern),
            TokenKind::Word(word) if word == "not" && self.is_word_at(1, "glob") => {
                Some(Level::Pattern)
            }
            TokenKind::Word(word) if word == "regexp" || word == "match" => Some(Level::Other),
            _ => None,
        }
    }

    pub(super) fn sqlite_parameter(&mut self, number: usize, position: usize) -> SqlResult<Expr> {
        let bound = match self.parameters {
            super::Parameters::Absent | super::Parameters::Named(_) => false,
            super::Parameters::Values(values) => number <= values.len(),
            super::Parameters::Types(_) => true,
        };
        if !bound {
            self.at += 1;
            return Ok(literal(Literal::Null, position));
        }
        self.parameter(&number.to_string(), position)
    }

    pub(super) fn sqlite_primary(
        &mut self,
        word: &str,
        position: usize,
    ) -> SqlResult<Option<Expr>> {
        let expr = match word {
            "true" | "false" => {
                self.at += 1;
                literal(Literal::Integer(i64::from(word == "true")), position)
            }
            "current_user" | "session_user" | "user" | "current_role" | "current_catalog"
            | "current_schema" => return self.column_or_function().map(Some),
            "current_date" | "current_time" | "current_timestamp" => {
                self.at += 1;
                let name = match word {
                    "current_date" => "sqlite_date",
                    "current_time" => "sqlite_time",
                    _ => "sqlite_datetime",
                };
                sqlite_function(name, Vec::new(), position)
            }
            _ => return Ok(None),
        };
        Ok(Some(expr))
    }

    fn sqlite_table_function_name(&self) -> Option<String> {
        let TokenKind::Word(word) = self.peek_kind() else {
            return None;
        };
        let name = word.to_ascii_lowercase();
        if matches!(name.as_str(), "main" | "temp") && self.peek_kind_at(1) == &TokenKind::Dot {
            let TokenKind::Word(table) = self.peek_kind_at(2) else {
                return None;
            };
            let table = table.to_ascii_lowercase();
            let is_schema = matches!(table.as_str(), "sqlite_schema" | "sqlite_master");
            let found = match name.as_str() {
                "temp" if is_schema => "sqlite_temp_schema".to_owned(),
                _ => table,
            };
            return crate::sqlite_pragmas::is_catalog_table(&found).then_some(found);
        }
        crate::server_functions::sqlite_columns(&name).map(|_| name)
    }

    fn native_table_function_name(&self) -> Option<String> {
        if self.peek_kind_at(1) != &TokenKind::LeftParen {
            return None;
        }
        let name = match self.peek_kind() {
            TokenKind::Word(word) => word.to_ascii_lowercase(),
            TokenKind::QuotedIdentifier(name) => name.to_ascii_lowercase(),
            _ => return None,
        };
        crate::native_functions::module(&name).map(|_| name)
    }

    pub(super) fn at_sqlite_table_function(&self) -> bool {
        self.sqlite_table_function_name().is_some() || self.native_table_function_name().is_some()
    }

    fn native_table_function(&mut self, name: &str) -> SqlResult<TableReference> {
        let position = self.position();
        self.at += 1;
        let arguments = self.call_arguments()?;
        let alias = if self.take_word("as") || self.at_bare_alias() {
            Some(self.name()?.text)
        } else {
            None
        };
        let table = crate::native_tables::opened(None, name)?
            .ok_or_else(|| crate::native_tables::no_such_module(name).at(position))?;
        let mut reference = TableReference::named(
            Name {
                text: name.to_owned(),
                position,
            },
            None,
        );
        reference.alias = alias;
        crate::native_tables::read_through(&mut reference, name, table.as_ref(), arguments, None);
        Ok(reference)
    }

    /// A table-valued function in `FROM`, whose parentheses may be left out when it has no
    /// arguments.
    pub(super) fn sqlite_table_function(&mut self) -> SqlResult<TableReference> {
        if let Some(name) = self.native_table_function_name() {
            return self.native_table_function(&name);
        }
        if self.peek_kind_at(1) == &TokenKind::LeftParen {
            return self.table_function();
        }
        let position = self.position();
        let name = self
            .sqlite_table_function_name()
            .ok_or_else(|| self.unexpected())?;
        self.at += if self.peek_kind_at(1) == &TokenKind::Dot {
            3
        } else {
            1
        };
        let alias = if self.take_word("as") || self.at_bare_alias() {
            Some(self.name()?.text)
        } else {
            None
        };
        let mut reference = TableReference::named(
            Name {
                text: name.clone(),
                position,
            },
            None,
        );
        reference.alias = Some(alias.unwrap_or_else(|| name.clone()));
        reference.generated = Some(Box::new(GeneratedTable::Function(TableFunction {
            name,
            position,
            arguments: Vec::new(),
            ordinality: false,
            column_names: Vec::new(),
            column_types: Vec::new(),
            together: Vec::new(),
        })));
        Ok(reference)
    }

    /// The name a `COLLATE` names, kept as this dialect's.
    pub(super) fn sqlite_collation(&mut self) -> SqlResult<String> {
        let position = self.position();
        let name = self.label()?;
        crate::collations::sqlite_name(&name).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("no such collation sequence: {name}"),
            )
            .with_sqlite_code(1)
            .at(position)
        })
    }

    pub(super) fn sqlite_collate(&mut self, expr: Expr) -> SqlResult<Expr> {
        self.at += 1;
        let position = expr.position;
        let name = self.sqlite_collation()?;
        Ok(Expr {
            kind: ExprKind::Function {
                name: "collate".to_owned(),
                arguments: vec![expr, literal(Literal::String(name), position)],
            },
            position,
        })
    }

    fn sqlite_column_order(&self, sql_type: SqlType, collation: &str) -> SqlResult<SqlType> {
        let order = match collation.to_ascii_lowercase().as_str() {
            "binary" => return Ok(sql_type),
            "nocase" => TextOrder::NoCase,
            "rtrim" => TextOrder::Rtrim,
            other if crate::native_functions::collation_place(other).is_some() => {
                return Err(self.not_supported("a column kept by an application's collation"));
            }
            _ => {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("no such collation sequence: {collation}"),
                )
                .with_sqlite_code(1)
                .at(self.position()));
            }
        };
        Ok(match sql_type {
            SqlType::Dynamic(affinity) => SqlType::Dynamic(affinity.ordered_by(order)),
            other => other,
        })
    }

    fn call_arguments(&mut self) -> SqlResult<Vec<Expr>> {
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

    pub(super) fn sqlite_function(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        let position = name.position;
        let (internal, counts): (&'static str, &[usize]) = match name.text.as_str() {
            "sqlite_version" => ("sqlite_version", &[0]),
            "sqlite_source_id" => ("sqlite_source_id", &[0]),
            "sqlite_compileoption_used" => ("sqlite_compileoption_used", &[1]),
            "sqlite_compileoption_get" => ("sqlite_compileoption_get", &[1]),
            "likely" | "unlikely" => ("sqlite_planner_hint", &[1]),
            "likelihood" => ("sqlite_planner_hint", &[2]),
            "last_insert_rowid" => ("last_insert_rowid", &[0]),
            "changes" => ("changes", &[0]),
            "total_changes" => ("total_changes", &[0]),
            "random" => ("sqlite_random", &[0]),
            "ifnull" => ("sqlite_coalesce", &[2]),
            "coalesce" => ("sqlite_coalesce", &[]),
            "nullif" => ("nullif", &[2]),
            "iif" | "if" => ("iif", &[]),
            "concat" => ("sqlite_concat", &[]),
            "concat_ws" => ("sqlite_concat_ws", &[]),
            "octet_length" => ("sqlite_octet_length", &[1]),
            "subtype" => ("sqlite_subtype", &[1]),
            "unistr" => ("sqlite_unistr", &[1]),
            "unistr_quote" => ("sqlite_unistr_quote", &[1]),
            "soundex" => ("sqlite_soundex", &[1]),
            "sqlite_offset" => ("sqlite_offset", &[1]),
            "typeof" => ("sqlite_typeof", &[1]),
            "length" => ("sqlite_length", &[1]),
            "substr" | "substring" => ("sqlite_substr", &[2, 3]),
            "upper" => ("sqlite_upper", &[1]),
            "lower" => ("sqlite_lower", &[1]),
            "trim" => ("sqlite_trim", &[1, 2]),
            "ltrim" => ("sqlite_ltrim", &[1, 2]),
            "rtrim" => ("sqlite_rtrim", &[1, 2]),
            "replace" => ("sqlite_replace", &[3]),
            "instr" => ("sqlite_instr", &[2]),
            "abs" => ("abs", &[1]),
            "round" => ("sqlite_round", &[1, 2]),
            "hex" => ("sqlite_hex", &[1]),
            "quote" => ("sqlite_quote", &[1]),
            "printf" | "format" => ("sqlite_printf", &[]),
            "like" => ("like", &[2, 3]),
            "glob" => ("glob", &[2]),
            "date" => ("sqlite_date", &[]),
            "time" => ("sqlite_time", &[]),
            "datetime" => ("sqlite_datetime", &[]),
            "julianday" => ("sqlite_julianday", &[]),
            "unixepoch" => ("sqlite_unixepoch", &[]),
            "strftime" => ("sqlite_strftime", &[]),
            "timediff" => ("sqlite_timediff", &[2]),
            "unicode" => ("sqlite_unicode", &[1]),
            "char" => ("sqlite_char", &[]),
            "sign" => ("sqlite_sign", &[1]),
            "sqrt" => ("sqlite_sqrt", &[1]),
            other => match crate::sqlite_math::named(other)
                .or_else(|| crate::sqlite_json::named(other))
            {
                Some(found) => found,
                None => return Ok(None),
            },
        };
        let arguments = self.call_arguments()?;
        let count_ok = if counts.is_empty() {
            match internal {
                "sqlite_coalesce" | "sqlite_concat_ws" | "iif" => arguments.len() >= 2,
                "sqlite_date" | "sqlite_time" | "sqlite_datetime" | "sqlite_julianday"
                | "sqlite_unixepoch" | "sqlite_char" => true,
                found if crate::sqlite_json::takes_any_count(found) => true,
                _ => !arguments.is_empty(),
            }
        } else {
            counts.contains(&arguments.len())
        };
        if !count_ok {
            return Err(wrong_argument_count(name));
        }
        let expr = match internal {
            "sqlite_version" => text_value(SQLITE_COMPATIBLE_VERSION.to_owned(), position),
            "sqlite_source_id" => text_value(
                format!(
                    "EggDB {} (SQLite {SQLITE_COMPATIBLE_VERSION} compatible)",
                    env!("CARGO_PKG_VERSION")
                ),
                position,
            ),
            "sqlite_planner_hint" => {
                let mut arguments = arguments.into_iter();
                let Some(value) = arguments.next() else {
                    return Err(wrong_argument_count(name));
                };
                if let Some(probability) = arguments.next() {
                    let constant = match &probability.kind {
                        ExprKind::Literal(crate::ast::Literal::Decimal(text)) => {
                            text.parse::<f64>().ok()
                        }
                        ExprKind::Literal(crate::ast::Literal::Integer(whole)) => {
                            Some(*whole as f64)
                        }
                        _ => None,
                    };
                    if !constant.is_some_and(|probability| (0.0..=1.0).contains(&probability)) {
                        return Err(SqlError::syntax(
                            "second argument to likelihood() must be a constant between 0.0 and 1.0",
                            probability.position,
                        ));
                    }
                }
                value
            }
            "last_insert_rowid" => integer_value(
                self.sqlite_settings(|settings| settings.sqlite.last_insert_rowid),
                position,
            ),
            "changes" => integer_value(
                self.sqlite_settings(|settings| settings.sqlite.changes),
                position,
            ),
            "total_changes" => integer_value(
                self.sqlite_settings(|settings| settings.sqlite.total_changes),
                position,
            ),
            "sqlite_random" => sqlite_function("sqlite_random", arguments, position),
            "iif" => {
                let mut arguments = arguments.into_iter();
                let mut branches = Vec::new();
                let mut otherwise = None;
                while let Some(first) = arguments.next() {
                    match arguments.next() {
                        Some(then) => branches.push((self.condition(first), then)),
                        None => otherwise = Some(Box::new(first)),
                    }
                }
                Expr {
                    kind: ExprKind::Case {
                        operand: None,
                        branches,
                        otherwise,
                    },
                    position,
                }
            }
            "like" | "glob" => {
                let mut arguments = arguments.into_iter();
                let (Some(pattern), Some(subject)) = (arguments.next(), arguments.next()) else {
                    return Err(wrong_argument_count(name));
                };
                let escape = arguments.next();
                if internal == "glob" {
                    glob(subject, pattern, false)?
                } else {
                    let pattern = match escape {
                        Some(escape) => {
                            crate::parser::like_escape(pattern, checked_escape(escape)?)
                        }
                        None => pattern,
                    };
                    Expr {
                        kind: ExprKind::Like {
                            expr: Box::new(subject),
                            pattern: Box::new(pattern),
                            negated: false,
                            case_insensitive: true,
                        },
                        position,
                    }
                }
            }
            _ if internal.starts_with("sqlite_") => sqlite_function(internal, arguments, position),
            _ => function(internal, arguments, position),
        };
        Ok(Some(expr))
    }
}

impl Parser<'_> {
    fn skip_module_arguments(&mut self) -> SqlResult<()> {
        if !self.take(&TokenKind::LeftParen) {
            return Ok(());
        }
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek_kind() {
                TokenKind::LeftParen => depth += 1,
                TokenKind::RightParen => depth -= 1,
                TokenKind::End => return Err(self.unexpected()),
                _ => {}
            }
            self.at += 1;
        }
        Ok(())
    }

    /// SQLite's `CREATE VIRTUAL TABLE [IF NOT EXISTS] name USING fts5(columns and options)`:
    /// an ordinary table of text columns that `MATCH`, `bm25()`, `highlight()` and `snippet()`
    /// search (D800). Column options (`UNINDEXED`) and table options (`tokenize = ...`,
    /// `prefix = ...`, `content = ...`) are accepted and the columns all searched.
    pub(super) fn create_virtual_table(&mut self, statement_start: usize) -> SqlResult<Statement> {
        self.at += 2;
        let if_not_exists = if self.is_word("if") && self.is_word_at(1, "not") {
            self.at += 2;
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = self.table_name()?;
        self.expect_word("using")?;
        let module = self.name()?;
        if !module.text.eq_ignore_ascii_case("fts5") {
            if crate::native_functions::module(&module.text.to_ascii_lowercase()).is_some() {
                self.skip_module_arguments()?;
                let written = self.slice(statement_start, self.previous_end());
                return Ok(Statement::CreateVirtualTable {
                    name,
                    text: written.to_owned(),
                    if_not_exists,
                });
            }
            return Err(SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("no such module: {}", module.text),
            )
            .with_sqlite_code(1)
            .at(module.position));
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut columns = Vec::new();
        loop {
            let column = self.name()?;
            if self.take_operator("=") {
                match self.peek_kind() {
                    TokenKind::String(_)
                    | TokenKind::Word(_)
                    | TokenKind::QuotedIdentifier(_)
                    | TokenKind::Integer(_) => self.at += 1,
                    _ => return Err(self.unexpected()),
                }
            } else {
                self.take_word("unindexed");
                columns.push(ColumnDefinition {
                    name: column,
                    sql_type: SqlType::Text,
                    not_null: false,
                    primary_key: false,
                    default: None,
                    default_dialect: crate::dialect::Dialect::Sqlite,
                    auto_increment: false,
                    serial: false,
                    identity_seed: None,
                    generated_always: false,
                    identity_on_null: false,
                    sequence_identity: None,
                    on_update_current_timestamp: false,
                    unique: None,
                    unique_nulls_not_distinct: false,
                    constraints: Vec::new(),
                    comment: None,
                    generated: None,
                });
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        if columns.is_empty() {
            return Err(
                SqlError::new(SqlState::INVALID_TABLE_DEFINITION, "fts5: no columns")
                    .with_sqlite_code(1),
            );
        }
        let text = self.slice(statement_start, self.previous_end()).to_owned();
        Ok(Statement::CreateTable(crate::ast::CreateTable {
            name,
            temporary: None,
            if_not_exists,
            columns,
            primary_key: None,
            primary_key_name: None,
            indexes: Vec::new(),
            constraints: Vec::new(),
            comment: None,
            partition_by: None,
            inherits: Vec::new(),
            partition_of: None,
            sqlite_text: Some(text),
            system_versioning: None,
            of_type: None,
            likes: Vec::new(),
            unlogged: false,
            rowversion_column: None,
            lsm_storage: false,
        }))
    }
}
