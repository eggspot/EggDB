use super::{Block, Session};
use crate::ast::{
    CharacteristicsTarget, GeneratedTable, Query, Select, SetExpr, Statement, TableReference,
    TransactionCharacteristics,
};
use crate::dialect::Dialect;
use crate::encoding::is_temporary_key;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::{Token, TokenKind};
use crate::session::QueryResult;
use crate::settings::{SettingScope, boolean_setting};
use crate::store::{EntryVisitor, KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::sync::Arc;

const SET_TRANSACTION_OUTSIDE_TRANSACTION: &str =
    "WARNING:  SET TRANSACTION can only be used in transaction blocks";

const DEFINITION_COMMANDS: [&str; 9] = [
    "CREATE",
    "ALTER",
    "DROP",
    "COMMENT",
    "GRANT",
    "REVOKE",
    "TRUNCATE",
    "SECURITY LABEL",
    "SELECT INTO",
];

const ROW_LOCK_STRENGTHS: [(&[&str], &str); 4] = [
    (&["update"], "SELECT FOR UPDATE"),
    (&["no", "key", "update"], "SELECT FOR NO KEY UPDATE"),
    (&["share"], "SELECT FOR SHARE"),
    (&["key", "share"], "SELECT FOR KEY SHARE"),
];

#[derive(Debug, Default)]
pub(super) struct TransactionMode {
    pub(super) writing_block_read_only: bool,
    pub(super) has_read: bool,
    pub(super) isolation: Option<String>,
    pub(super) next_read_only: Option<bool>,
    pub(super) started_at: Option<eggdb_platform_core::time::Instant>,
}

impl TransactionMode {
    pub(super) fn forget_transaction(&mut self) {
        self.writing_block_read_only = false;
        self.has_read = false;
        self.isolation = None;
        self.started_at = None;
    }

    pub(super) fn started(&mut self) {
        self.forget_transaction();
        self.next_read_only = None;
        self.started_at = Some(eggdb_platform_core::time::Instant::now());
    }
}

pub(super) fn refused_in_read_only_transaction(command: &str) -> SqlError {
    SqlError::new(
        SqlState::READ_ONLY_SQL_TRANSACTION,
        format!("cannot execute {command} in a read-only transaction"),
    )
}

pub(super) fn changes_definitions(command: &str) -> bool {
    DEFINITION_COMMANDS.iter().any(|word| {
        command
            .strip_prefix(word)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

pub(super) fn refuse_permanent_target(
    refuses_writes: bool,
    command: &str,
    target: &crate::ast::TableReference,
) -> SqlResult<()> {
    if target.derived.is_some() || target.generated.is_some() {
        return Ok(());
    }
    refuse_permanent_name(refuses_writes, command, &target.name)
}

pub(super) fn refuse_permanent_statement_target(
    refuses_writes: bool,
    statement: &crate::ast::Statement,
) -> SqlResult<()> {
    use crate::ast::Statement;
    match statement {
        Statement::Insert(insert) => {
            refuse_permanent_target(refuses_writes, "INSERT", &insert.table)
        }
        Statement::Update(update) => {
            refuse_permanent_target(refuses_writes, "UPDATE", &update.table)
        }
        Statement::Delete(delete) => {
            refuse_permanent_target(refuses_writes, "DELETE", &delete.table)
        }
        Statement::Merge(merge) => refuse_permanent_target(refuses_writes, "MERGE", &merge.target),
        _ => Ok(()),
    }
}

pub(super) fn refuse_permanent_name(
    refuses_writes: bool,
    command: &str,
    target: &crate::ast::Name,
) -> SqlResult<()> {
    if refuses_writes
        && !crate::temporary::is_temporary_name(&target.text)
        && !crate::temp_tables::is_temp_table(&target.text)
    {
        return Err(refused_in_read_only_transaction(command));
    }
    Ok(())
}

pub(super) fn row_locking_command(tokens: &[Token<'_>]) -> Option<&'static str> {
    tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| is_word(token, "for"))
        .find_map(|(at, _)| {
            ROW_LOCK_STRENGTHS
                .iter()
                .find(|(words, _)| {
                    words.iter().enumerate().all(|(offset, word)| {
                        tokens
                            .get(at + 1 + offset)
                            .is_some_and(|token| is_word(token, word))
                    })
                })
                .map(|(_, command)| *command)
        })
}

fn is_word(token: &Token<'_>, word: &str) -> bool {
    matches!(&token.kind, TokenKind::Word(found) if found.eq_ignore_ascii_case(word))
}

fn is_permanent_table(name: &str) -> bool {
    !crate::temporary::is_temporary_name(name) && !crate::temp_tables::is_temp_table(name)
}

fn label_of(reference: &TableReference) -> &str {
    reference
        .alias
        .as_deref()
        .unwrap_or_else(|| crate::schemas::base_name(&reference.name.text))
}

fn references_of(select: &Select) -> impl Iterator<Item = &TableReference> {
    select.from.iter().flat_map(|from| {
        std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
    })
}

fn with_names<'q>(query: &'q Query, outer: &[&'q str]) -> Vec<&'q str> {
    let mut names = outer.to_vec();
    names.extend(query.with.iter().map(|table| table.name.text.as_str()));
    names
}

fn reads_permanent_table(reference: &TableReference, ctes: &[&str]) -> bool {
    if let Some(derived) = &reference.derived {
        return query_reads_permanent_table(&derived.query, ctes);
    }
    match reference.generated.as_deref() {
        Some(GeneratedTable::SystemColumns(name) | GeneratedTable::SystemColumnsAt(name, _)) => {
            is_permanent_table(name)
        }
        Some(_) => false,
        None => {
            !ctes.contains(&reference.name.text.as_str())
                && is_permanent_table(&reference.name.text)
        }
    }
}

fn query_reads_permanent_table(query: &Query, outer: &[&str]) -> bool {
    let ctes = with_names(query, outer);
    body_reads_permanent_table(&query.body, &ctes)
}

fn body_reads_permanent_table(body: &SetExpr, ctes: &[&str]) -> bool {
    match body {
        SetExpr::Select(select) => {
            references_of(select).any(|reference| reads_permanent_table(reference, ctes))
        }
        SetExpr::Query(inner) => query_reads_permanent_table(inner, ctes),
        SetExpr::Operation(operation) => {
            body_reads_permanent_table(&operation.left, ctes)
                || body_reads_permanent_table(&operation.right, ctes)
        }
    }
}

fn select_row_locking(select: &Select, ctes: &[&str]) -> Option<&'static str> {
    if let Some(locking) = &select.locking {
        let locks_permanent = references_of(select)
            .filter(|reference| {
                locking.of.is_empty() || locking.of.iter().any(|name| name == label_of(reference))
            })
            .any(|reference| reads_permanent_table(reference, ctes));
        if locks_permanent {
            return Some(locking.strength.command());
        }
    }
    references_of(select)
        .filter_map(|reference| reference.derived.as_deref())
        .find_map(|derived| query_row_locking(&derived.query, ctes))
}

fn query_row_locking(query: &Query, outer: &[&str]) -> Option<&'static str> {
    let ctes = with_names(query, outer);
    query
        .with
        .iter()
        .find_map(|table| query_row_locking(&table.query, &ctes))
        .or_else(|| body_row_locking(&query.body, &ctes))
}

fn body_row_locking(body: &SetExpr, ctes: &[&str]) -> Option<&'static str> {
    match body {
        SetExpr::Select(select) => select_row_locking(select, ctes),
        SetExpr::Query(inner) => query_row_locking(inner, ctes),
        SetExpr::Operation(operation) => body_row_locking(&operation.left, ctes)
            .or_else(|| body_row_locking(&operation.right, ctes)),
    }
}

/// The command a read-only transaction refuses `statement` as, when a locking clause of it
/// locks rows of a permanent table (D338, #146): the tables of its `FROM` list, or those its
/// `OF` list names, and every table of the views and subqueries among them, but not the `WITH`
/// queries the clause's query reads, which PostgreSQL does not lock, nor temporary tables.
fn permanent_row_locking(statement: &Statement) -> Option<&'static str> {
    match statement {
        Statement::Select(select) => select_row_locking(select, &[]),
        Statement::Query(query) => query_row_locking(query, &[]),
        _ => None,
    }
}

fn before_any_query(what: &str) -> SqlError {
    SqlError::new(
        SqlState::ACTIVE_SQL_TRANSACTION,
        format!("{what} must be called before any query"),
    )
}

pub(super) struct ReadOnlyTransactionWrite<'w> {
    pub(super) inner: &'w mut dyn KeyValueWrite,
    pub(super) command: &'w str,
}

impl ReadOnlyTransactionWrite<'_> {
    fn allowed(&self, key: &[u8]) -> SqlResult<()> {
        if is_temporary_key(key) {
            Ok(())
        } else {
            Err(refused_in_read_only_transaction(self.command))
        }
    }
}

impl KeyValueRead for ReadOnlyTransactionWrite<'_> {
    fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn get_with(
        &self,
        key: &[u8],
        read: &mut dyn FnMut(&[u8]) -> SqlResult<()>,
    ) -> SqlResult<bool> {
        self.inner.get_with(key, read)
    }

    fn scan(
        &self,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        self.inner.scan(start, end, direction, visit)
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
}

impl KeyValueWrite for ReadOnlyTransactionWrite<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> SqlResult<()> {
        self.allowed(key)?;
        self.inner.put(key, value)
    }

    fn put_if_absent(&mut self, key: &[u8], value: &[u8]) -> SqlResult<bool> {
        self.allowed(key)?;
        self.inner.put_if_absent(key, value)
    }

    fn delete(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.allowed(key)?;
        self.inner.delete(key)
    }

    fn delete_whole_row(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.allowed(key)?;
        self.inner.delete_whole_row(key)
    }

    fn restore(&mut self, key: &[u8], previous: Option<&[u8]>) -> SqlResult<()> {
        self.allowed(key)?;
        self.inner.restore(key, previous)
    }

    fn commit(self) -> SqlResult<()> {
        Ok(())
    }

    fn rollback(self) -> SqlResult<()> {
        Ok(())
    }
}

fn mysql_isolation(level: &str) -> String {
    level.to_ascii_uppercase().replace(' ', "-")
}

impl<'s> Session<'s> {
    pub(super) fn permanent_row_locking(
        &mut self,
        binding: &crate::name_resolution::Binding<'_>,
        statement: &Statement,
    ) -> Option<&'static str> {
        if !matches!(statement, Statement::Select(_) | Statement::Query(_)) {
            return None;
        }
        let mut bound = statement.clone();
        self.read(|reader, tables| {
            match &mut bound {
                Statement::Select(select) => binding.select(reader, tables, select)?,
                Statement::Query(query) => binding.query(reader, tables, query)?,
                _ => {}
            }
            Ok(permanent_row_locking(&bound))
        })
        .ok()
        .flatten()
    }

    pub(super) fn transaction_is_read_only(&self) -> bool {
        match self.block {
            Block::Reading(_) => true,
            Block::Writing(_) => self.transaction_mode.writing_block_read_only,
            Block::None | Block::Failed => self.new_transactions_read_only(),
        }
    }

    pub(super) fn new_transactions_read_only(&self) -> bool {
        match self.dialect {
            Dialect::PostgreSql => self.settings.is_on("default_transaction_read_only"),
            Dialect::MySql => self.transaction_mode.next_read_only.unwrap_or_else(|| {
                self.settings
                    .mysql
                    .system("transaction_read_only")
                    .and_then(|value| value.as_integer())
                    .is_some_and(|flag| flag != 0)
            }),
            Dialect::Oracle | Dialect::Sqlite | Dialect::SqlServer => false,
        }
    }

    pub(super) fn sync_transaction_read_only(&mut self) {
        if self.dialect != Dialect::PostgreSql {
            return;
        }
        let read_only = self.transaction_is_read_only();
        let shown = if read_only { "on" } else { "off" };
        if self.settings.known_value("transaction_read_only") == Some(shown) {
            return;
        }
        Arc::make_mut(&mut self.settings).show_transaction_read_only(read_only);
    }

    pub(super) fn write_in_statement_snapshot(
        &mut self,
        command: &str,
        body: impl FnOnce(
            &mut dyn KeyValueWrite,
            &mut crate::execute::TableCache,
        ) -> SqlResult<QueryResult>,
    ) -> SqlResult<QueryResult> {
        let keeps_transaction_open = self.dialect == Dialect::MySql && !self.autocommit();
        self.block = Block::Reading(self.store.begin_boxed_read()?);
        let result = self.write(command, body);
        if keeps_transaction_open {
            return result;
        }
        if matches!(self.block, Block::Reading(_)) {
            self.block = Block::None;
            if result.is_ok() {
                self.temporary.commit();
            } else {
                self.temporary.rollback();
            }
        }
        result
    }

    pub(super) fn set_transaction_statement(
        &mut self,
        characteristics: &TransactionCharacteristics,
    ) -> SqlResult<QueryResult> {
        if let Some(id) = &characteristics.snapshot {
            return self.import_snapshot(id);
        }
        match self.dialect {
            Dialect::PostgreSql => self.set_postgresql_transaction(characteristics),
            Dialect::MySql => self.set_mysql_transaction(characteristics),
            Dialect::Oracle => self.set_oracle_transaction(characteristics),
            Dialect::Sqlite | Dialect::SqlServer => Ok(QueryResult::command("SET")),
        }
    }

    pub(super) fn set_transaction_parameter(
        &mut self,
        name: &str,
        value: Option<&str>,
    ) -> SqlResult<QueryResult> {
        let mut characteristics = TransactionCharacteristics {
            target: CharacteristicsTarget::CurrentTransaction,
            read_only: None,
            isolation: None,
            snapshot: None,
        };
        if name.eq_ignore_ascii_case("transaction_read_only") {
            let read_only = match value {
                Some(value) => boolean_setting(value).ok_or_else(|| {
                    SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "parameter \"transaction_read_only\" requires a Boolean value",
                    )
                })?,
                None => self.new_transactions_read_only(),
            };
            characteristics.read_only = Some(read_only);
        } else {
            let level = value
                .map(|value| value.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "serializable".to_owned());
            if !matches!(
                level.as_str(),
                "serializable" | "repeatable read" | "read committed" | "read uncommitted"
            ) {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for parameter \"transaction_isolation\": \"{level}\""),
                ));
            }
            characteristics.isolation = Some(level);
        }
        if matches!(self.block, Block::None) && !self.in_implicit_transaction() {
            return Ok(QueryResult::command("SET"));
        }
        self.set_postgresql_transaction(&characteristics)
    }

    /// Keeps `transaction_isolation` at the level the open transaction asked for, else the
    /// session's `default_transaction_isolation`, so `SHOW` and `current_setting` give what
    /// PostgreSQL gives; every transaction still runs serializable.
    pub(super) fn show_requested_isolation(&mut self) {
        if self.dialect != Dialect::PostgreSql {
            return;
        }
        let default = self
            .settings
            .get("default_transaction_isolation")
            .unwrap_or_else(|_| "serializable".to_owned());
        let requested = match (&self.block, &self.transaction_mode.isolation) {
            (Block::None, _) | (_, None) => default,
            (_, Some(level)) => level.to_ascii_lowercase(),
        };
        if self.settings.get("transaction_isolation").ok().as_deref() != Some(requested.as_str()) {
            Arc::make_mut(&mut self.settings).remember_requested_isolation(requested);
        }
    }

    fn in_implicit_transaction(&self) -> bool {
        self.implicit_transaction && !self.statement_stands_alone
    }

    fn open_implicit_transaction(&mut self, read_only: Option<bool>) -> SqlResult<()> {
        let default_read_only = self.new_transactions_read_only();
        self.block = match read_only {
            Some(true) => Block::Reading(self.store.begin_boxed_read()?),
            Some(false) if default_read_only => Block::Writing(self.store.begin_boxed_write()?),
            Some(false) | None => return Ok(()),
        };
        self.block_is_implicit = true;
        self.transaction_mode.writing_block_read_only = false;
        Ok(())
    }

    fn set_postgresql_transaction(
        &mut self,
        characteristics: &TransactionCharacteristics,
    ) -> SqlResult<QueryResult> {
        let set = QueryResult::command("SET");
        if characteristics.target == CharacteristicsTarget::Session {
            if let Some(read_only) = characteristics.read_only {
                self.change_setting(
                    "default_transaction_read_only",
                    Some(if read_only { "on" } else { "off" }),
                    SettingScope::Session,
                )?;
            }
            if let Some(level) = &characteristics.isolation {
                self.change_setting(
                    "default_transaction_isolation",
                    Some(level),
                    SettingScope::Session,
                )?;
            }
            return Ok(set);
        }
        if matches!(self.block, Block::None) {
            if !self.in_implicit_transaction() {
                return Ok(set.with_notice(SET_TRANSACTION_OUTSIDE_TRANSACTION.into()));
            }
            self.open_implicit_transaction(characteristics.read_only)?;
            if matches!(self.block, Block::None) {
                return Ok(set);
            }
        }
        if let Some(level) = &characteristics.isolation {
            let current = self
                .transaction_mode
                .isolation
                .clone()
                .unwrap_or_else(|| "serializable".to_owned());
            if *level != current {
                if self.savepoints.is_active() {
                    return Err(SqlError::new(
                        SqlState::ACTIVE_SQL_TRANSACTION,
                        "SET TRANSACTION ISOLATION LEVEL must not be called in a subtransaction",
                    ));
                }
                if self.transaction_mode.has_read {
                    return Err(before_any_query("SET TRANSACTION ISOLATION LEVEL"));
                }
            }
        }
        if characteristics.read_only == Some(false) && self.transaction_is_read_only() {
            if self.savepoints.is_active() {
                return Err(SqlError::new(
                    SqlState::ACTIVE_SQL_TRANSACTION,
                    "cannot set transaction read-write mode inside a read-only transaction",
                ));
            }
            if self.transaction_mode.has_read {
                return Err(SqlError::new(
                    SqlState::ACTIVE_SQL_TRANSACTION,
                    "transaction read-write mode must be set before any query",
                ));
            }
        }
        if let Some(level) = &characteristics.isolation {
            self.transaction_mode.isolation = Some(level.clone());
            self.reopen_writer_for_isolation()?;
        }
        if let Some(read_only) = characteristics.read_only {
            self.change_transaction_access(read_only)?;
        }
        Ok(set)
    }

    pub(super) fn reopen_writer_for_isolation(&mut self) -> SqlResult<()> {
        let untouched = !self.transaction_mode.has_read
            && !self.savepoints.is_active()
            && !self.block_is_implicit;
        if !untouched
            || !matches!(self.block, Block::Writing(_))
            || self.concurrent_isolation().is_none()
        {
            return Ok(());
        }
        if let Block::Writing(previous) = std::mem::replace(&mut self.block, Block::None) {
            previous.rollback()?;
        }
        let writer = self.begin_block_writer()?;
        self.block = Block::Writing(writer);
        Ok(())
    }

    fn change_transaction_access(&mut self, read_only: bool) -> SqlResult<()> {
        let untouched = !self.transaction_mode.has_read
            && !self.savepoints.is_active()
            && !self.block_is_implicit;
        let writing = matches!(self.block, Block::Writing(_));
        let reading = matches!(self.block, Block::Reading(_));
        if writing && read_only && untouched {
            let reader = self.store.begin_boxed_read()?;
            if let Block::Writing(writer) =
                std::mem::replace(&mut self.block, Block::Reading(reader))
            {
                writer.rollback()?;
            }
            self.transaction_mode.writing_block_read_only = false;
        } else if writing {
            self.transaction_mode.writing_block_read_only = read_only;
        } else if reading && !read_only {
            let writer = self.store.begin_boxed_write()?;
            self.block = Block::Writing(writer);
            self.transaction_mode.writing_block_read_only = false;
        }
        Ok(())
    }

    fn set_mysql_transaction(
        &mut self,
        characteristics: &TransactionCharacteristics,
    ) -> SqlResult<QueryResult> {
        let set = QueryResult::command("SET");
        match characteristics.target {
            CharacteristicsTarget::Global => Ok(set),
            CharacteristicsTarget::Session => {
                let variables = &mut Arc::make_mut(&mut self.settings).mysql;
                if let Some(read_only) = characteristics.read_only {
                    for name in ["transaction_read_only", "tx_read_only"] {
                        let _ =
                            variables.set_system(name, Some(Value::BigInt(i64::from(read_only))));
                    }
                }
                if let Some(level) = &characteristics.isolation {
                    let _ = variables.set_system(
                        "transaction_isolation",
                        Some(Value::Text(mysql_isolation(level))),
                    );
                }
                Ok(set)
            }
            CharacteristicsTarget::CurrentTransaction | CharacteristicsTarget::NextTransaction => {
                if self.in_block() {
                    return Err(SqlError::new(
                        SqlState::ACTIVE_SQL_TRANSACTION,
                        "Transaction characteristics can't be changed while a transaction is in progress",
                    )
                    .with_vendor_code(1568));
                }
                if let Some(read_only) = characteristics.read_only {
                    self.transaction_mode.next_read_only = Some(read_only);
                }
                Ok(set)
            }
        }
    }

    fn set_oracle_transaction(
        &mut self,
        characteristics: &TransactionCharacteristics,
    ) -> SqlResult<QueryResult> {
        if !matches!(self.block, Block::None) {
            return Err(SqlError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "SET TRANSACTION must be first statement of transaction",
            )
            .with_oracle_code(1453));
        }
        if characteristics.read_only == Some(true) {
            self.begin(true)?;
        }
        Ok(QueryResult::command("SET TRANSACTION"))
    }
}

impl Session<'_> {
    fn import_snapshot(&mut self, id: &str) -> SqlResult<QueryResult> {
        if !matches!(self.block, Block::Reading(_) | Block::Writing(_)) || self.block_is_implicit {
            return Err(SqlError::new(
                SqlState::NO_ACTIVE_SQL_TRANSACTION,
                "SET TRANSACTION SNAPSHOT must be called inside a transaction",
            ));
        }
        if self.savepoints.is_active() {
            return Err(SqlError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "SET TRANSACTION SNAPSHOT must not be called in a subtransaction",
            ));
        }
        if self.transaction_mode.has_read {
            return Err(before_any_query("SET TRANSACTION SNAPSHOT"));
        }
        if self
            .transaction_mode
            .isolation
            .as_deref()
            .is_some_and(|level| level.eq_ignore_ascii_case("read committed"))
        {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ",
            ));
        }
        let handle = crate::exported_snapshots::find(self.store.erased_store_id(), id)?;
        if matches!(self.block, Block::Writing(_)) {
            let current = self.store.begin_boxed_read()?;
            let exported = self
                .store
                .begin_boxed_read_from(&handle)
                .map_err(|_| crate::exported_snapshots::invalid_identifier(id))?
                .ok_or_else(|| crate::exported_snapshots::invalid_identifier(id))?;
            let same = current.committed_version().is_some()
                && current.committed_version() == exported.committed_version();
            if !same {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "EggDB imports a snapshot into a read-write transaction only when nothing has committed since it was exported",
                )
                .with_hint("Import it in a READ ONLY transaction instead."));
            }
            return Ok(QueryResult::command("SET"));
        }
        let reader = self
            .store
            .begin_boxed_read_from(&handle)
            .map_err(|_| crate::exported_snapshots::invalid_identifier(id))?
            .ok_or_else(|| crate::exported_snapshots::invalid_identifier(id))?;
        self.block = Block::Reading(reader);
        self.tables = crate::execute::TableCache::default();
        Ok(QueryResult::command("SET"))
    }
}
