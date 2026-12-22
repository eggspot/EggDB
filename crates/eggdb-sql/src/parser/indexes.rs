use super::Parser;
use crate::ast::{
    Reindex, ReindexTarget,
    CreateIndex, DropIndex, Explain, ExplainStyle, IndexSpec, Name, PlanTableTarget, Statement,
};
use crate::encoding::{IndexMethod, SortOptions};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;

pub(super) struct IndexColumns {
    pub(super) names: Vec<Name>,
    pub(super) sort_options: SortOptions,
    pub(super) collations: Vec<Option<String>>,
    pub(super) operator_classes: Vec<Option<String>>,
    order_written: bool,
    nulls_order_written: bool,
}

impl IndexColumns {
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

const BTREE_STORAGE_PARAMETERS: [&str; 7] = [
    "fillfactor",
    "deduplicate_items",
    "fastupdate",
    "gin_pending_list_limit",
    "buffering",
    "pages_per_range",
    "autosummarize",
];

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
        let columns = self.ordered_index_column_list(unique)?;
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
                format!("access method \"{}\" does not support {refused}", method.name()),
            ));
        }
        let nulls_not_distinct = self.nulls_distinctness()?;
        let tail_start = self.at;
        if self.sqlserver() {
            self.sqlserver_index_tail(unique, &columns.names)?;
            online |= self.words_since(tail_start).windows(2).any(|pair| pair[0] == "online" && pair[1] == "on");
        } else if self.oracle() {
            self.skip_physical_properties()?;
            online |= self.words_since(tail_start).iter().any(|word| word == "online");
        } else {
            online |= self.index_tail()?;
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

    pub(super) fn reindex(&mut self) -> SqlResult<Statement> {
        self.expect_word("reindex")?;
        let mut concurrently = false;
        if self.take(&TokenKind::LeftParen) {
            loop {
                let option = self.label()?.to_ascii_lowercase();
                let value = if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RightParen) {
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
        Ok(Statement::Reindex(Reindex { target, name, concurrently }))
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
        match IndexMethod::named(&method) {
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

    pub(super) fn mysql_online_option(&mut self, algorithm: &mut Option<String>, lock: &mut Option<String>) -> SqlResult<bool> {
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

    fn index_tail(&mut self) -> SqlResult<bool> {
        let mut algorithm = None;
        let mut lock = None;
        loop {
            if self.mysql() && (self.is_word("using") || self.is_word("comment")) {
                self.index_options_mysql()?;
            } else if self.mysql_online_option(&mut algorithm, &mut lock)? {
                continue;
            } else if self.is_word("where") && !self.mysql() && !self.oracle() {
                return Err(self.not_supported("partial indexes (CREATE INDEX ... WHERE)"));
            } else if self.postgresql() && self.is_word("with") && self.peek_kind_at(1) == &TokenKind::LeftParen {
                self.at += 2;
                loop {
                    let parameter = self.label()?.to_ascii_lowercase();
                    if !BTREE_STORAGE_PARAMETERS.contains(&parameter.as_str()) {
                        return Err(self.not_supported(&format!("the index storage parameter {parameter}")));
                    }
                    if self.take_operator("=") {
                        self.expression()?;
                    }
                    if !self.take(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RightParen)?;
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
                return Ok(mysql_online(algorithm.as_deref(), lock.as_deref()));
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

    pub(super) fn ordered_index_column_list(&mut self, unique: bool) -> SqlResult<IndexColumns> {
        self.expect(&TokenKind::LeftParen)?;
        let mut columns = Vec::new();
        let mut collations: Vec<Option<String>> = Vec::new();
        let mut operator_classes: Vec<Option<String>> = Vec::new();
        let mut sort_options = SortOptions::default();
        let mut order_written = false;
        let mut nulls_order_written = false;
        loop {
            if self.peek_kind() == &TokenKind::LeftParen {
                return Err(self.not_supported("indexes on expressions"));
            }
            let column = self.name()?;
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
            let mut collation_of_column = None;
            if (postgresql || self.sqlite()) && self.take_word("collate") {
                let collation = self.label()?;
                if self.sqlite() {
                    if !collation.eq_ignore_ascii_case("binary") {
                        return Err(self.not_supported("index columns with a collation"));
                    }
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
                                format!("collation \"{collation}\" for encoding \"UTF8\" does not exist"),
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
                    || (self.postgresql() && !matches!(word.as_ref(), "asc" | "desc" | "nulls" | "collate")))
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
            if columns.iter().any(|known: &Name| known.text == column.text) {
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
        Ok(IndexColumns {
            names: columns,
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
        if self.is_word("concurrently") {
            if !self.postgresql() {
                return Err(self.not_supported("DROP INDEX CONCURRENTLY"));
            }
            self.at += 1;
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
        if !self.mysql() && !self.sqlite() && !self.oracle() {
            if self.is_word("cascade") {
                return Err(self.not_supported("DROP INDEX ... CASCADE"));
            }
            self.take_word("restrict");
        }
        Ok(Statement::DropIndex(DropIndex {
            names,
            table,
            if_exists,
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
                    return Err(self.not_supported("EXPLAIN formats other than TEXT, JSON, YAML and XML"));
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
            || (self.postgresql() && (self.is_word("with") || self.peek_kind() == &TokenKind::LeftParen))
            || self.at_table_query_at(0))
        {
            return Err(
                self.not_supported("EXPLAIN of a statement other than SELECT, UPDATE or DELETE")
            );
        }
        let statement = self.statement_body()?;
        Ok(Statement::Explain(Explain {
            style,
            analyze,
            buffers,
            costs,
            statement: Box::new(statement),
            plan_table: None,
        }))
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
    lock == Some("none") || (algorithm == Some("inplace") && !matches!(lock, Some("shared" | "exclusive")))
}
