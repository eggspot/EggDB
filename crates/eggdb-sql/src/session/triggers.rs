use super::{Block, QueryResult, Session};
use crate::deferred_checks::PendingCheck;
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::store::KeyValueWrite;
use crate::triggers::{SettleUntil, StatementTriggerCall, TriggerAction};
use std::sync::Arc;

fn transaction_ended_in_trigger() -> SqlError {
    SqlError::new(
        SqlState::TRANSACTION_ROLLBACK,
        "The transaction ended in the trigger. The batch has been aborted.",
    )
    .with_sqlserver_code(3609)
}

const STATEMENT_MARK: &str = "\u{0}statement";

fn statement_level_statements() -> SqlError {
    SqlError::not_supported("statement-level triggers with a statement body")
}

impl<'s> Session<'s> {
    pub(super) fn write_firing_triggers(
        &mut self,
        command: &str,
        body: impl FnOnce(&mut dyn KeyValueWrite, &mut TableCache) -> SqlResult<QueryResult>,
    ) -> SqlResult<QueryResult> {
        let guards_statement = self.dialect == Dialect::Oracle && self.in_block();
        let mark = crate::ast::Name {
            text: STATEMENT_MARK.to_owned(),
            position: 0,
        };
        if guards_statement {
            self.set_savepoint(&mark)?;
        }
        let scope = crate::triggers::enter_statement(Arc::clone(&self.settings));
        let settings = Arc::clone(&self.settings);
        let written = self.write(command, |writer, tables| {
            let result = body(writer, tables)?;
            crate::triggers::run_queued_functions(writer, tables, &settings)?;
            Ok(result)
        });
        let pending = scope.take_pending();
        drop(scope);
        let opened = std::mem::take(&mut self.trigger_transaction);
        let fired = !pending.is_empty();
        let result = match written {
            Ok(result) if fired => self.fire_statement_triggers(pending).map(|()| result),
            other => other,
        };
        if opened {
            let finished = self.finish_trigger_transaction(result.is_ok());
            return finished.and(result);
        }
        if guards_statement && self.in_block() && self.holds_statement_mark() {
            if fired && result.is_err() && self.rollback_to_savepoint(&mark).is_ok() {
                let _ = self.release_savepoint(&mark);
                return result;
            }
            let _ = self.release_savepoint(&mark);
        }
        if fired && result.is_err() && self.in_block() {
            if self.sqlserver() {
                self.abandon_transaction()?;
            } else {
                self.rollback()?;
            }
        }
        result
    }

    fn fire_statement_triggers(&mut self, calls: Vec<StatementTriggerCall>) -> SqlResult<()> {
        let was_in_block = self.in_block();
        for call in calls {
            match &call.trigger.action {
                TriggerAction::Batch(_) => self.run_tsql_trigger(call)?,
                TriggerAction::Function { .. }
                | TriggerAction::PlSql { .. }
                | TriggerAction::Statements(_) => return Err(statement_level_statements()),
            }
            if was_in_block && !self.in_block() {
                return Err(transaction_ended_in_trigger());
            }
        }
        Ok(())
    }

    /// Does deferred work in the open transaction. An error leaves the transaction open: the
    /// caller rolls it back.
    pub(super) fn settle_deferred(
        &mut self,
        mut pending: Vec<PendingCheck>,
        until: SettleUntil,
    ) -> SqlResult<()> {
        const COMMAND: &str = "SET CONSTRAINTS";
        loop {
            let settings = Arc::clone(&self.settings);
            crate::deferred_checks::enter(&self.deferred.modes);
            let settled = self.write_firing_triggers(COMMAND, |writer, tables| {
                crate::triggers::settle_deferred(writer, tables, &settings, pending, until)?;
                Ok(QueryResult::command(COMMAND))
            });
            let left = crate::deferred_checks::leave();
            settled?;
            if let Some(modes) = left.modes {
                self.deferred.modes = modes;
            }
            let deferred_meanwhile = left.pending;
            if until == SettleUntil::TheseAreDone {
                return self.deferred.add(deferred_meanwhile);
            }
            if deferred_meanwhile.is_empty() {
                return Ok(());
            }
            pending = deferred_meanwhile;
        }
    }

    /// Does everything the transaction deferred, before it ends, when some of it is a trigger:
    /// a trigger may write, so it needs the transaction still open.
    pub(super) fn fire_deferred_triggers(&mut self) -> SqlResult<()> {
        if !matches!(self.block, Block::Writing(_)) || !self.deferred.fires_triggers() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.deferred.pending);
        self.settle_deferred(pending, SettleUntil::NothingIsPending)
    }

    /// [`Self::fire_deferred_triggers`] for a commit that no statement asked for, such as the
    /// end of a request: the triggers get the surroundings a statement gives them.
    pub(super) fn fire_deferred_triggers_between_statements(&mut self) -> SqlResult<()> {
        if !self.deferred.fires_triggers() {
            return Ok(());
        }
        let settings = Arc::clone(&self.settings);
        let _cancel = crate::cancel::enter(&self.cancel);
        let _deadline = crate::cancel::enter_deadline(self.statement_timeout(), self.statement_deadline());
        let _advisory = crate::advisory_locks::enter(&self.advisory_locks, true);
        let _clock = crate::datetime::enter_statement(settings.time_zone);
        let _regex = crate::regex::enter_statement();
        let _notify = crate::notifications::enter_statement();
        let _bytes = crate::bytea::enter_dialect(self.dialect);
        let _values = crate::memory::enter_value_limit(self.max_value_bytes);
        let _rows = crate::memory::enter_row_limit(self.max_row_bytes);
        let _path = self.enter_search_path(&settings);
        let _types = crate::user_types::enter(None);
        let _constraints = self.enter_constraints();
        let _catalog = crate::pg_catalog::enter_statement(false, &settings);
        self.enter_sequences(true);
        let fired = self.fire_deferred_triggers();
        self.leave_sequences();
        if fired.is_ok() {
            for notification in crate::notifications::take_raised() {
                self.notifications.queue(notification, true)?;
            }
        }
        fired
    }

    fn finish_trigger_transaction(&mut self, commit: bool) -> SqlResult<()> {
        let Block::Writing(writer) = std::mem::replace(&mut self.block, Block::None) else {
            return Ok(());
        };
        if !commit {
            self.temporary.rollback();
            return writer.rollback();
        }
        self.commit_statement(writer)
    }

    /// Fires the triggers a statement of its own transaction deferred, on its `writer`, which
    /// comes back unless it was rolled back.
    pub(super) fn settle_statement(
        &mut self,
        writer: Box<dyn crate::store::BoxedWrite + 's>,
        pending: Vec<PendingCheck>,
    ) -> SqlResult<Box<dyn crate::store::BoxedWrite + 's>> {
        let outer = std::mem::replace(&mut self.block, Block::Writing(writer));
        let settled = self.settle_deferred(pending, SettleUntil::NothingIsPending);
        let ended = std::mem::replace(&mut self.block, outer);
        let Block::Writing(writer) = ended else {
            return Err(settled.err().unwrap_or_else(transaction_ended_in_trigger));
        };
        match settled {
            Ok(()) => Ok(writer),
            Err(error) => {
                let _ = writer.rollback();
                self.temporary.rollback();
                crate::activity::rolled_back();
                Err(error)
            }
        }
    }

    pub(super) fn in_trigger_dialect<T>(
        &mut self,
        dialect: Dialect,
        body: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let outer = self.dialect;
        self.dialect = dialect;
        let outcome = body(self);
        self.dialect = outer;
        outcome
    }
}
