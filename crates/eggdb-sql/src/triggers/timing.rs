use super::transition::PreparedTransitionTables;
use super::{StatementTriggerCall, enter_statement, functions, queue_statement_calls};
use crate::deferred_checks::{PendingCheck, take_statement_pending};
use crate::error::SqlResult;
use crate::execute::TableCache;
use crate::settings::Settings;
use crate::store::KeyValueWrite;
use std::collections::VecDeque;
use std::sync::Arc;

pub(super) fn run_functions(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    calls: Vec<StatementTriggerCall>,
) -> SqlResult<()> {
    let mut transitions = PreparedTransitionTables::default();
    for call in calls {
        functions::run_statement_function(writer, tables, settings, &call, &mut transitions)?;
    }
    Ok(())
}

/// Checks the rows the statement left in conflict on a deferrable constraint, now that it has moved
/// every row.
pub(super) fn run_queued_checks(writer: &mut dyn KeyValueWrite, tables: &mut TableCache) -> SqlResult<()> {
    let checks = super::take_queued_checks();
    if checks.is_empty() {
        return Ok(());
    }
    crate::constraints::check_pending(&*writer, tables, &checks)
}

/// Fires the function triggers the statement queued, inside the statement's own write, so a
/// trigger that fails undoes exactly what the statement did. Transact-SQL triggers stay queued:
/// their batches run through the session.
pub(crate) fn run_queued_functions(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
) -> SqlResult<()> {
    run_queued_checks(writer, tables)?;
    let (calls, batches): (Vec<_>, Vec<_>) = super::take_queued_calls()
        .into_iter()
        .partition(|call| call.trigger.action.uses_routine_interpreter());
    queue_statement_calls(batches);
    run_functions(writer, tables, settings, calls)?;
    run_queued_checks(writer, tables)
}

/// When to stop settling deferred work: once the listed work is done (`SET CONSTRAINTS`), or
/// only when what it deferred in turn is done too (a commit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettleUntil {
    TheseAreDone,
    NothingIsPending,
}

/// Runs deferred constraint triggers and constraint checks in the order they were deferred.
pub(crate) fn settle_deferred(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Arc<Settings>,
    pending: Vec<PendingCheck>,
    until: SettleUntil,
) -> SqlResult<()> {
    let scope = enter_statement(Arc::clone(settings));
    let mut transitions = PreparedTransitionTables::default();
    let mut waiting = VecDeque::from(pending);
    while let Some(check) = waiting.pop_front() {
        match check {
            PendingCheck::Trigger(call) => {
                functions::run_statement_function(
                    writer,
                    tables,
                    settings,
                    &call,
                    &mut transitions,
                )?;
            }
            check => {
                crate::constraints::check_pending(&*writer, tables, std::slice::from_ref(&check))?;
            }
        }
        if until == SettleUntil::NothingIsPending {
            waiting.extend(take_statement_pending());
        }
    }
    run_queued_checks(writer, tables)?;
    let batches = scope.take_pending();
    drop(scope);
    queue_statement_calls(batches);
    Ok(())
}
