use super::Parser;
use crate::ast::{
    ConstraintKind, CreateIndex, DropIndex, Explain, ExplainStyle, ExprKind, IndexSpec, Literal,
    Name, PlanTableTarget, Reindex, ReindexTarget, Statement,
};
use crate::encoding::{IndexMethod, SortOptions};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::index_expressions::{ComputedSpec, ExpressionSpec};
use crate::lexer::TokenKind;

pub(super) struct IndexColumns {
    pub(super) names: Vec<Name>,
    pub(super) sort_options: SortOptions,
    pub(super) collations: Vec<Option<String>>,
    pub(super) operator_classes: Vec<Option<String>>,
    expressions: Vec<Option<ExpressionSpec>>,
    operators: Vec<String>,
    order_written: bool,
    nulls_order_written: bool,
}

/// One element of an index's list of columns, before its collation and order.
struct IndexElement {
    name: Name,
    expression: Option<ExpressionSpec>,
    collation: Option<String>,
}

impl IndexColumns {
    /// Refuses expressions, which the key of a constraint cannot have.
    fn check_plain(&self) -> SqlResult<()> {
        match self.expressions.iter().flatten().next() {
            Some(expression) => Err(SqlError::syntax(
                "a PRIMARY KEY or UNIQUE constraint can only name columns",
                expression.position,
            )
            .with_hint("Use CREATE UNIQUE INDEX for an expression.")),
            None => Ok(()),
        }
    }

    fn refusal_for(&self, method: IndexMethod, unique: bool) -> Option<&'static str> {
        if unique {
            Some("unique indexes")
        } else if method == IndexMethod::SpGist && self.names.len() > 1 {
            Some("multicolumn indexes")
        } else if self.order_written {
            Some("ASC/DESC options")
        } else if self.nulls_order_written {
            Some("NULLS FIRST/LAST options")
        } else {
            None
        }
    }

    fn hash_refusal(&self, unique: bool) -> Option<&'static str> {
        if unique {
            Some("unique indexes")
        } else if self.names.len() > 1 {
            Some("multicolumn indexes")
        } else if self.order_written {
            Some("ASC/DESC options")
        } else if self.nulls_order_written {
            Some("NULLS FIRST/LAST options")
        } else {
            None
        }
    }
}

const BTREE_STORAGE_PARAMETERS: [&str; 8] = [
    "fillfactor",
    "deduplicate_items",
    "fastupdate",
    "gin_pending_list_limit",
    "buffering",
    "pages_per_range",
    "autosummarize",
    "length",
];

/// The expression in `text`, which stops before the name of its collation.
fn before_collate(text: &str) -> &str {
    const COLLATE: &str = "collate";
    let text = text.trim_end();
    let split = text.len().saturating_sub(COLLATE.len());
    match text.get(split..) {
        Some(word) if word.eq_ignore_ascii_case(COLLATE) => {
            text.get(..split).unwrap_or(text).trim()
        }
        _ => text.trim(),
    }
}

impl Parser<'_> {
    pub(super) fn at_index_definition(&self) -> bool {
        if self.sqlserver() {
            let mut ahead = usize::from(self.is_word("unique"));
            if self.is_word_at(ahead, "clustered") || self.is_word_at(ahead, "nonclustered") {
                ahead += 1;
            }
            return self.is_word_at(ahead, "index");
        }
        self.is_word("index") || self.is_word("unique") && self.is_word_at(1, "index")
    }

    pub(super) fn create_index(&mut self) -> SqlResult<Statement> {
        let position = self.position();
        let unique = self.take_word("unique");
        if self.sqlserver() {
            self.skip_clustering();
        }
        self.expect_word("index")?;
        let mut online = false;
        if self.is_word("concurrently") {
            if !self.postgresql() {
                return Err(self.not_supported("CREATE INDEX CONCURRENTLY"));
            }
            self.at += 1;
            online = true;
        }
        let if_not_exists = if self.is_word("if") && self.is_word_at(1, "not") {
            self.at += 1;
            self.expect_word("not")?;
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = if self.is_word("on") && !self.mysql() && !self.sqlite() && !self.oracle() {
            None
        } else {
            Some(self.table_name()?)
        };
        let name_start = self.previous_start();
        if self.mysql() {
            self.index_method()?;
        }
        self.expect_word("on")?;
        let postgresql = !self.mysql() && !self.sqlite() && !self.oracle();
        let only = postgresql && self.take_word("only");
        let table = self.table_name()?;
        let method = if postgresql {
            self.index_method()?
        } else {
            IndexMethod::BTree
        };
        let columns = self.index_elements(unique, false)?;
        let included = self.included_columns(method)?;
        if method == IndexMethod::Hash
            && let Some(refused) = columns.hash_refusal(unique)
        {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("access method \"hash\" does not support {refused}"),
            ));
        }
        if !method.is_searched()
            && let Some(refused) = columns.refusal_for(method, unique)
        {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(
                    "access method \"{}\" does not support {refused}",
                    method.name()
                ),
            ));
        }
        let nulls_not_distinct = self.nulls_distinctness()?;
        let tail_start = self.at;
        let mut predicate = None;
        if self.sqlserver() {
            self.sqlserver_index_tail(unique, &columns.names)?;
            online |= self
                .words_since(tail_start)
                .windows(2)
                .any(|pair| pair[0] == "online" && pair[1] == "on");
        } else if self.oracle() {
            self.skip_physical_properties()?;
            online |= self
                .words_since(tail_start)
                .iter()
                .any(|word| word == "online");
        } else {
            let (online_build, condition) = self.index_tail()?;
            online |= online_build;
            predicate = condition;
        }
        let name = match name {
            Some(name) if self.oracle() => Some(self.oracle_index_name(name, &table)?),
            name => name,
        };
        Ok(Statement::CreateIndex(CreateIndex {
            index: IndexSpec {
                name,
                unique,
                nulls_not_distinct,
                collations: columns.collations,
                operator_classes: columns.operator_classes,
                columns: columns.names,
                position,
                method,
                sort_options: columns.sort_options,
                computed: ComputedSpec {
                    expressions: columns.expressions,
                    predicate,
                    included,
                    ..ComputedSpec::default()
                },
            },
            table,
            only,
            if_not_exists,
            online,
            sqlite_text: self.sqlite().then(|| {
                let kind = if unique { "UNIQUE INDEX" } else { "INDEX" };
                format!(
                    "CREATE {kind} {}",
                    self.slice(name_start, self.previous_end())
                )
            }),
        }))
    }

    /// `INCLUDE (column, ...)` after the columns of an index or a unique constraint.
    pub(super) fn included_columns(&mut self, method: IndexMethod) -> SqlResult<Vec<Name>> {
        if !self.postgresql() || !self.is_word("include") {
            return Ok(Vec::new());
        }
        self.at += 1;
        if matches!(
            method,
            IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Brin | IndexMethod::Bloom
        ) {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(
                    "access method \"{}\" does not support included columns",
                    method.name()
                ),
            ));
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut names = Vec::new();
        loop {
            if self.peek_kind() == &TokenKind::LeftParen
                || self.peek_kind_at(1) == &TokenKind::LeftParen
            {
                return Err(
                    self.not_supported("expressions are not supported in included columns, which")
                );
            }
            names.push(self.name()?);
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(names)
    }

    fn index_predicate(&mut self) -> SqlResult<ExpressionSpec> {
        let position = self.position();
        let expr = self.expression()?;
        Ok(ExpressionSpec {
            text: self.slice(position, self.previous_end()),
            expr,
            position,
        })
    }

    /// The body of an `EXCLUDE` constraint, from `EXCLUDE` to its `WHERE`.
    pub(super) fn exclusion_constraint(
        &mut self,
        name: Option<Name>,
        position: usize,
    ) -> SqlResult<IndexSpec> {
        self.expect_word("exclude")?;
        let method = if self.is_word("using") {
            self.index_method()?
        } else {
            IndexMethod::Gist
        };
        let columns = self.index_elements(false, true)?;
        let included = self.included_columns(method)?;
        if method == IndexMethod::Hash
            && let Some(refused) = columns.hash_refusal(false)
        {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("access method \"hash\" does not support {refused}"),
            ));
        }
        if self.is_word("with") {
            self.storage_parameters()?;
        }
        if self.is_word("using") && self.is_word_at(1, "index") && self.is_word_at(2, "tablespace")
        {
            self.at += 3;
            let space = self.name()?;
            self.check_tablespace(&space)?;
        }
        let predicate = if self.take_word("where") {
            self.expect(&TokenKind::LeftParen)?;
            let predicate = self.index_predicate()?;
            self.expect(&TokenKind::RightParen)?;
            Some(predicate)
        } else {
            None
        };
        let tail = self.constraint_tail()?;
        if tail.enforced.is_some() {
            return Err(super::constraints::never_unenforced(
                "EXCLUDE",
                tail.enforced,
                position,
            ));
        }
        if tail.not_valid {
            return Err(SqlError::syntax(
                "EXCLUDE constraints cannot be marked NOT VALID",
                position,
            ));
        }
        Ok(IndexSpec {
            name,
            unique: false,
            nulls_not_distinct: false,
            collations: columns.collations,
            operator_classes: columns.operator_classes,
            columns: columns.names,
            position,
            method,
            sort_options: SortOptions::default(),
            computed: ComputedSpec {
                expressions: columns.expressions,
                predicate,
                included,
                operators: columns.operators,
                deferral: tail.deferral(),
                primary: false,
                without_overlaps: false,
            },
        })
    }

    pub(super) fn exclusion_kind(&mut self, position: usize) -> SqlResult<ConstraintKind> {
        Ok(ConstraintKind::Exclude(Box::new(
            self.exclusion_constraint(None, position)?,
        )))
    }

    fn exclusion_operator(&mut self) -> SqlResult<String> {
        self.expect_word("with")?;
        let position = self.position();
        let symbol = self.operator_symbol()?;
        crate::exclusion::check_operator(&symbol, position)?;
        Ok(symbol)
    }

    pub(super) fn reindex(&mut self) -> SqlResult<Statement> {
        self.expect_word("reindex")?;
        let mut concurrently = false;
        if self.take(&TokenKind::LeftParen) {
            loop {
                let option = self.label()?.to_ascii_lowercase();
                let value = if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RightParen)
                {
                    true
                } else {
                    let word = self.label()?.to_ascii_lowercase();
                    !matches!(word.as_str(), "false" | "off" | "0")
                };
                match option.as_str() {
                    "concurrently" => concurrently = value,
                    "verbose" => {}
                    "tablespace" => return Err(self.not_supported("REINDEX (TABLESPACE ...)")),
                    other => return Err(self.not_supported(&format!("the REINDEX option {other}"))),
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        let target = if self.take_word("index") {
            ReindexTarget::Index
        } else if self.take_word("table") {
            ReindexTarget::Table
        } else if self.take_word("schema") {
            ReindexTarget::Schema
        } else if self.take_word("database") {
            ReindexTarget::Database
        } else if self.take_word("system") {
            ReindexTarget::System
        } else {
            return Err(self.unexpected());
        };
        concurrently |= self.take_word("concurrently");
        let name = if matches!(target, ReindexTarget::Database | ReindexTarget::System)
            && matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::End)
        {
            None
        } else {
            Some(self.table_name()?)
        };
        if concurrently && target == ReindexTarget::System {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot reindex system catalogs concurrently",
            ));
        }
        Ok(Statement::Reindex(Reindex {
            target,
            name,
            concurrently,
        }))
    }

    fn oracle_index_name(&self, name: Name, table: &Name) -> SqlResult<Name> {
        if !crate::schemas::is_qualified(&name.text) {
            return Ok(name);
        }
        let schema = crate::schemas::schema_of(&name.text);
        let table_schema = if crate::schemas::is_qualified(&table.text) {
            Some(crate::schemas::schema_of(&table.text))
        } else {
            None
        };
        if table_schema.is_some_and(|table_schema| table_schema != schema) {
            return Err(self
                .not_supported("an index in another schema than its table's")
                .at(name.position));
        }
        Ok(Name {
            text: crate::schemas::base_name(&name.text).to_owned(),
            position: name.position,
        })
    }

    fn index_method(&mut self) -> SqlResult<IndexMethod> {
        if !self.take_word("using") {
            return Ok(IndexMethod::BTree);
        }
        let method = self.label()?.to_ascii_lowercase();
        let known = IndexMethod::named(&method)
            .or_else(|| crate::user_types::index_method_named(&method).flatten());
        match known {
            Some(known) => Ok(known),
            None => Err(self.not_supported(&format!("index method {method}"))),
        }
    }

    pub(super) fn words_since(&self, start: usize) -> Vec<String> {
        self.tokens
            .get(start.min(self.at)..self.at)
            .unwrap_or_default()
            .iter()
            .filter_map(|token| match &token.kind {
                TokenKind::Word(word) => Some(word.to_ascii_lowercase()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn mysql_online_option(
        &mut self,
        algorithm: &mut Option<String>,
        lock: &mut Option<String>,
    ) -> SqlResult<bool> {
        if !(self.mysql() && (self.is_word("algorithm") || self.is_word("lock"))) {
            return Ok(false);
        }
        let locking = self.is_word("lock");
        self.at += 1;
        self.take_operator("=");
        let value = self.label()?.to_ascii_lowercase();
        if locking {
            *lock = Some(value);
        } else {
            *algorithm = Some(value);
        }
        Ok(true)
    }

    fn storage_parameters(&mut self) -> SqlResult<()> {
        self.expect_word("with")?;
        self.expect(&TokenKind::LeftParen)?;
        loop {
            let parameter = self.label()?.to_ascii_lowercase();
            let is_bloom_column = parameter
                .strip_prefix("col")
                .and_then(|number| number.parse::<u8>().ok())
                .is_some_and(|number| (1..=32).contains(&number));
            if !is_bloom_column && !BTREE_STORAGE_PARAMETERS.contains(&parameter.as_str()) {
                return Err(self.not_supported(&format!("the index storage parameter {parameter}")));
            }
            if self.take_operator("=") {
                self.expression()?;
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)
    }

    /// What follows an index's columns: whether to build it online, and a partial index's predicate.
    fn index_tail(&mut self) -> SqlResult<(bool, Option<ExpressionSpec>)> {
        let mut algorithm = None;
        let mut lock = None;
        loop {
            if self.mysql() && (self.is_word("using") || self.is_word("comment")) {
                self.index_options_mysql()?;
            } else if self.mysql_online_option(&mut algorithm, &mut lock)? {
                continue;
            } else if self.postgresql() && self.take_word("where") {
                let predicate = self.index_predicate()?;
                return Ok((false, Some(predicate)));
            } else if self.is_word("where") && !self.mysql() && !self.oracle() {
                return Err(self.not_supported("partial indexes (CREATE INDEX ... WHERE)"));
            } else if self.postgresql()
                && self.is_word("with")
                && self.peek_kind_at(1) == &TokenKind::LeftParen
            {
                self.storage_parameters()?;
            } else if self.postgresql() && self.is_word("tablespace") {
                self.at += 1;
                let space = self.name()?;
                self.check_tablespace(&space)?;
            } else if !self.mysql()
                && !self.sqlite()
                && !self.oracle()
                && (self.is_word("include") || self.is_word("with") || self.is_word("tablespace"))
            {
                return Err(self.not_supported("index options"));
            } else {
                return Ok((mysql_online(algorithm.as_deref(), lock.as_deref()), None));
            }
        }
    }

    fn index_options_mysql(&mut self) -> SqlResult<()> {
        if self.take_word("using") {
            let method = self.label()?.to_ascii_lowercase();
            if method != "btree" && method != "hash" {
                return Err(self.not_supported(&format!("index method {method}")));
            }
        } else if self.take_word("comment") {
            let TokenKind::String(_) = self.peek_kind() else {
                return Err(self.unexpected());
            };
            self.at += 1;
        }
        Ok(())
    }

    pub(super) fn index_column_list(&mut self, unique: bool) -> SqlResult<Vec<Name>> {
        Ok(self.ordered_index_column_list(unique)?.names)
    }

    /// The columns of a key or a constraint, which can't be expressions.
    pub(super) fn ordered_index_column_list(&mut self, unique: bool) -> SqlResult<IndexColumns> {
        let columns = self.index_elements(unique, false)?;
        columns.check_plain()?;
        Ok(columns)
    }

    fn is_index_function(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_)
        ) && matches!(self.peek_kind_at(1), TokenKind::LeftParen | TokenKind::Dot)
    }

    /// An element of a PostgreSQL index: a column, a function call, or any expression in
    /// parentheses.
    fn postgresql_index_element(&mut self) -> SqlResult<IndexElement> {
        let position = self.position();
        let parenthesized = self.peek_kind() == &TokenKind::LeftParen;
        if !parenthesized && !self.is_index_function() {
            return Ok(IndexElement {
                name: self.name()?,
                expression: None,
                collation: None,
            });
        }
        let expr = self.primary()?;
        let end = self.previous_end();
        let (start, end) = if parenthesized {
            (position + 1, end.saturating_sub(1))
        } else {
            (position, end)
        };
        if let ExprKind::Column {
            qualifier: None,
            name,
        } = &expr.kind
        {
            return Ok(IndexElement {
                name: Name {
                    text: name.clone(),
                    position,
                },
                expression: None,
                collation: None,
            });
        }
        if let ExprKind::Function { name, arguments } = &expr.kind
            && name == "collate"
            && let [collated, named] = arguments.as_slice()
        {
            return match (&collated.kind, &named.kind) {
                (
                    ExprKind::Column {
                        qualifier: None,
                        name,
                    },
                    ExprKind::Literal(Literal::String(collation)),
                ) => Ok(IndexElement {
                    name: Name {
                        text: name.clone(),
                        position,
                    },
                    expression: None,
                    collation: Some(collation.clone()),
                }),
                (_, ExprKind::Literal(Literal::String(collation))) => Ok(IndexElement {
                    name: Name {
                        text: crate::index_expressions::part_name(collated),
                        position,
                    },
                    expression: Some(ExpressionSpec {
                        text: before_collate(&self.slice(start, named.position)).to_owned(),
                        expr: collated.clone(),
                        position,
                    }),
                    collation: Some(collation.clone()),
                }),
                _ => Err(self
                    .not_supported("this COLLATE in an index expression")
                    .at(position)),
            };
        }
        Ok(IndexElement {
            name: Name {
                text: crate::index_expressions::part_name(&expr),
                position,
            },
            expression: Some(ExpressionSpec {
                text: self.slice(start, end).trim().to_owned(),
                expr,
                position,
            }),
            collation: None,
        })
    }

    fn index_elements(&mut self, unique: bool, exclusion: bool) -> SqlResult<IndexColumns> {
        self.expect(&TokenKind::LeftParen)?;
        let mut columns = Vec::new();
        let mut collations: Vec<Option<String>> = Vec::new();
        let mut operator_classes: Vec<Option<String>> = Vec::new();
        let mut sort_options = SortOptions::default();
        let mut order_written = false;
        let mut nulls_order_written = false;
        let mut expressions: Vec<Option<ExpressionSpec>> = Vec::new();
        let mut operators = Vec::new();
        loop {
            if !self.postgresql() && self.peek_kind() == &TokenKind::LeftParen {
                return Err(self.not_supported("indexes on expressions"));
            }
            let IndexElement {
                name: mut column,
                expression,
                collation: written_collation,
            } = if self.postgresql() {
                self.postgresql_index_element()?
            } else {
                IndexElement {
                    name: self.name()?,
                    expression: None,
                    collation: None,
                }
            };
            if expression.is_some() {
                let stem = column.text.clone();
                let mut suffix = 0;
                while columns.iter().any(|known: &Name| known.text == column.text) {
                    suffix += 1;
                    column.text = format!("{stem}{suffix}");
                }
            }
            if self.mysql() && self.peek_kind() == &TokenKind::LeftParen {
                if unique {
                    return Err(self.not_supported("UNIQUE indexes on a column prefix"));
                }
                self.at += 1;
                let TokenKind::Integer(_) = self.peek_kind() else {
                    return Err(self.unexpected());
                };
                self.at += 1;
                self.expect(&TokenKind::RightParen)?;
            }
            if self.peek_kind() == &TokenKind::LeftParen {
                return Err(self.not_supported("indexes on expressions"));
            }
            let postgresql = !self.mysql() && !self.sqlite() && !self.oracle();
            let mut collation_of_column = written_collation;
            if (postgresql || self.sqlite()) && self.take_word("collate") {
                let collation = if self.sqlite() {
                    self.sqlite_collation()?
                } else {
                    self.label()?
                };
                if self.sqlite() {
                    collation_of_column = Some(collation);
                } else if !matches!(collation.as_str(), "C" | "POSIX" | "default" | "ucs_basic") {
                    let target = if crate::collations::named(&collation).is_some() {
                        Some(collation.clone())
                    } else {
                        crate::user_types::user_collation(&collation).flatten()
                    };
                    match target {
                        Some(target) if target != "C" => collation_of_column = Some(target),
                        Some(_) => {}
                        None => {
                            return Err(SqlError::new(
                                SqlState::UNDEFINED_OBJECT,
                                format!(
                                    "collation \"{collation}\" for encoding \"UTF8\" does not exist"
                                ),
                            ));
                        }
                    }
                }
            }
            collations.push(collation_of_column);
            let mut operator_class = None;
            if postgresql
                && let TokenKind::Word(word) = self.peek_kind()
                && (word.to_ascii_lowercase().ends_with("_ops")
                    || (self.postgresql()
                        && !matches!(word.as_ref(), "asc" | "desc" | "nulls" | "collate")))
            {
                let mut class = self.label()?;
                while self.take(&TokenKind::Dot) {
                    class = self.label()?;
                }
                operator_class = Some(class.to_ascii_lowercase());
                if self.postgresql() && self.peek_kind() == &TokenKind::LeftParen {
                    self.skip_parenthesized()?;
                }
            }
            operator_classes.push(operator_class);
            let descending = self.take_word("desc");
            if descending || self.take_word("asc") {
                order_written = true;
            }
            let mut nulls_first = descending;
            if postgresql && self.take_word("nulls") {
                nulls_order_written = true;
                nulls_first = self.take_word("first");
                if !nulls_first {
                    self.expect_word("last")?;
                }
            }
            sort_options = sort_options.with_column(columns.len(), descending, nulls_first);
            if exclusion {
                operators.push(self.exclusion_operator()?);
            }
            let repeated = columns
                .iter()
                .zip(&expressions)
                .any(|(known, computed)| computed.is_none() && known.text == column.text);
            if repeated && expression.is_none() && !exclusion {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_COLUMN,
                    format!(
                        "column \"{}\" appears twice in index definition",
                        column.text
                    ),
                )
                .at(column.position));
            }
            columns.push(column);
            expressions.push(expression);
            if columns.len() > crate::encoding::MAX_INDEX_COLUMNS {
                return Err(SqlError::new(
                    SqlState::TOO_MANY_COLUMNS,
                    format!(
                        "cannot use more than {} columns in an index",
                        crate::encoding::MAX_INDEX_COLUMNS
                    ),
                ));
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        if expressions.iter().all(Option::is_none) {
            expressions.clear();
        }
        Ok(IndexColumns {
            names: columns,
            expressions,
            operators,
            sort_options,
            collations,
            operator_classes,
            order_written,
            nulls_order_written,
        })
    }

    pub(super) fn drop_index(&mut self) -> SqlResult<Statement> {
        self.expect_word("index")?;
        if self.sqlserver() {
            return self.sqlserver_drop_index();
        }
        let mut concurrently = false;
        if self.is_word("concurrently") {
            if !self.postgresql() {
                return Err(self.not_supported("DROP INDEX CONCURRENTLY"));
            }
            self.at += 1;
            concurrently = true;
        }
        let if_exists = if self.is_word("if") && self.is_word_at(1, "exists") {
            self.at += 2;
            true
        } else {
            false
        };
        let mut names = vec![self.table_name()?];
        while !self.mysql() && !self.sqlite() && !self.oracle() && self.take(&TokenKind::Comma) {
            names.push(self.table_name()?);
        }
        let table = if self.mysql() {
            self.expect_word("on")?;
            let table = self.table_name()?;
            while self.is_word("algorithm") || self.is_word("lock") {
                self.at += 1;
                self.take_operator("=");
                self.label()?;
            }
            Some(table)
        } else {
            None
        };
        if self.oracle() {
            let _ = self.take_word("online") || self.take_word("force");
        }
        let mut cascade = false;
        if !self.mysql() && !self.sqlite() && !self.oracle() {
            cascade = self.take_word("cascade");
            if !cascade {
                self.take_word("restrict");
            }
        }
        if concurrently && (cascade || names.len() > 1) {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                if cascade {
                    "DROP INDEX CONCURRENTLY does not support CASCADE"
                } else {
                    "DROP INDEX CONCURRENTLY does not support dropping multiple objects"
                },
            ));
        }
        Ok(Statement::DropIndex(DropIndex {
            names,
            table,
            if_exists,
            cascade,
            concurrently,
            with_constraint: false,
        }))
    }

    fn sqlserver_drop_index(&mut self) -> SqlResult<Statement> {
        let if_exists = self.is_word("if") && self.is_word_at(1, "exists");
        if if_exists {
            self.at += 2;
        }
        let first = self.name()?;
        let (index, table) = if self.take(&TokenKind::Dot) {
            (self.name()?, Some(first))
        } else if self.take_word("on") {
            (first, Some(self.table_name()?))
        } else {
            (first, None)
        };
        self.skip_index_options()?;
        Ok(Statement::DropIndex(DropIndex {
            names: vec![index],
            table,
            if_exists,
            cascade: false,
            concurrently: false,
            with_constraint: false,
        }))
    }

    fn explain_switch(&mut self) -> bool {
        let off = self.take_word("false") || self.take_word("off");
        let _ = off || self.take_word("true") || self.take_word("on");
        !off
    }

    fn explain_options(&mut self) -> SqlResult<(bool, bool, ExplainStyle, bool)> {
        let mut analyze = false;
        let mut buffers = false;
        let mut costs = false;
        let mut style = ExplainStyle::Plan;
        loop {
            if self.take_word("analyze") || self.take_word("analyse") {
                analyze = self.explain_switch();
            } else if self.take_word("buffers") {
                buffers = self.explain_switch();
            } else if self.take_word("costs") {
                costs = self.explain_switch();
            } else if self.take_word("format") {
                style = if self.take_word("text") {
                    ExplainStyle::Plan
                } else if self.take_word("json") {
                    ExplainStyle::PostgresJson
                } else if self.take_word("yaml") {
                    ExplainStyle::PostgresYaml
                } else if self.take_word("xml") {
                    ExplainStyle::PostgresXml
                } else {
                    return Err(
                        self.not_supported("EXPLAIN formats other than TEXT, JSON, YAML and XML")
                    );
                };
            } else if ["verbose", "timing", "summary", "settings", "wal"]
                .iter()
                .any(|word| self.is_word(word))
            {
                self.at += 1;
                let _ = self.take_word("true")
                    || self.take_word("false")
                    || self.take_word("on")
                    || self.take_word("off");
            } else {
                return Err(self.unexpected());
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok((analyze, buffers, style, costs))
    }

    pub(super) fn explain(&mut self) -> SqlResult<Statement> {
        self.expect_word("explain")?;
        let mut analyze = false;
        let mut buffers = false;
        let mut costs = false;
        let mut chosen = ExplainStyle::Plan;
        let style = if self.sqlite() {
            if !(self.is_word("query") && self.is_word_at(1, "plan")) {
                return Err(self.not_supported("EXPLAIN without QUERY PLAN (bytecode listings)"));
            }
            self.at += 2;
            ExplainStyle::QueryPlan
        } else {
            if self.oracle() {
                return self.oracle_explain_plan();
            }
            if self.mysql() {
                return self.mysql_explain();
            }
            if self.postgresql() && (self.take_word("analyze") || self.take_word("analyse")) {
                analyze = true;
            } else if self.postgresql() && self.take(&TokenKind::LeftParen) {
                (analyze, buffers, chosen, costs) = self.explain_options()?;
            } else if self.peek_kind() == &TokenKind::LeftParen
                || self.is_word("analyze")
                || self.is_word("verbose")
                || self.is_word("format")
                || self.is_word("analyse")
            {
                return Err(self.not_supported("EXPLAIN options"));
            }
            chosen
        };
        if !(self.is_word("select")
            || self.is_word("update")
            || self.is_word("delete")
            || (self.postgresql() && self.at_statement_only_postgresql_explains())
            || self.at_table_query_at(0))
        {
            return Err(self.not_supported(
                "EXPLAIN of a statement other than SELECT, INSERT, UPDATE, DELETE or MERGE",
            ));
        }
        let position = self.position();
        let creates = self.is_word("create");
        let statement = self.statement_body()?;
        if creates && !matches!(statement, Statement::CreateTableAs(_)) {
            return Err(SqlError::not_supported(
                "EXPLAIN of a CREATE statement other than CREATE TABLE AS",
            )
            .at(position));
        }
        Ok(Statement::Explain(Explain {
            style,
            analyze,
            buffers,
            costs,
            statement: Box::new(statement),
            plan_table: None,
        }))
    }

    fn at_statement_only_postgresql_explains(&self) -> bool {
        self.peek_kind() == &TokenKind::LeftParen
            || [
                "with", "insert", "merge", "values", "execute", "declare", "create",
            ]
            .iter()
            .any(|word| self.is_word(word))
    }

    fn mysql_not_supported(&self, what: &str) -> SqlError {
        SqlError::not_supported(what).at(self.position())
    }

    fn mysql_explain(&mut self) -> SqlResult<Statement> {
        let analyze = self.take_word("analyze");
        let mut style = if analyze {
            ExplainStyle::Tree
        } else {
            ExplainStyle::Plan
        };
        if self.take_word("format") {
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            style = if self.take_word("tree") {
                ExplainStyle::Tree
            } else if self.is_word("traditional") && analyze {
                return Err(self.mysql_not_supported("EXPLAIN ANALYZE with TRADITIONAL format"));
            } else if self.take_word("traditional") {
                ExplainStyle::Plan
            } else if self.is_word("json") && analyze {
                return Err(self.mysql_not_supported("EXPLAIN ANALYZE with JSON format"));
            } else if self.take_word("json") {
                ExplainStyle::Json
            } else {
                return Err(self
                    .mysql_not_supported("EXPLAIN formats other than TREE, JSON and TRADITIONAL"));
            };
        }
        if !(self.is_word("select")
            || self.is_word("update")
            || self.is_word("delete")
            || self.at_table_query_at(0))
        {
            return Err(self.mysql_not_supported(
                "EXPLAIN of a statement other than SELECT, TABLE, UPDATE or DELETE",
            ));
        }
        let position = self.position();
        let statement = self.statement_body()?;
        let single_table_write = match &statement {
            Statement::Update(update) => update.from.is_none(),
            Statement::Delete(delete) => delete.using.is_none(),
            _ => false,
        };
        if analyze && single_table_write {
            return Err(SqlError::not_supported("EXPLAIN ANALYZE for this statement").at(position));
        }
        Ok(Statement::Explain(Explain {
            style,
            analyze,
            buffers: false,
            costs: false,
            statement: Box::new(statement),
            plan_table: None,
        }))
    }

    fn oracle_explain_plan(&mut self) -> SqlResult<Statement> {
        self.expect_word("plan")?;
        let mut target = PlanTableTarget {
            statement_id: None,
            table: None,
        };
        if self.take_word("set") {
            self.expect_word("statement_id")?;
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            let TokenKind::String(text) = self.peek_kind() else {
                return Err(self.unexpected());
            };
            target.statement_id = Some(text.as_ref().to_owned());
            self.at += 1;
        }
        if self.take_word("into") {
            target.table = Some(self.table_name()?);
        }
        self.expect_word("for")?;
        if !(self.is_word("select") || self.is_word("update") || self.is_word("delete")) {
            return Err(self
                .not_supported("EXPLAIN PLAN of a statement other than SELECT, UPDATE or DELETE"));
        }
        let statement = self.statement_body()?;
        Ok(Statement::Explain(Explain {
            style: ExplainStyle::Plan,
            analyze: false,
            buffers: false,
            costs: false,
            statement: Box::new(statement),
            plan_table: Some(target),
        }))
    }
}

/// Whether MySQL's `ALGORITHM` and `LOCK` options ask for an index build that lets writes go on:
/// `LOCK=NONE`, or `ALGORITHM=INPLACE` without a lock that stops writes, which for an index is
/// MySQL's own default lock.
pub(super) fn mysql_online(algorithm: Option<&str>, lock: Option<&str>) -> bool {
    lock == Some("none")
        || (algorithm == Some("inplace") && !matches!(lock, Some("shared" | "exclusive")))
}
