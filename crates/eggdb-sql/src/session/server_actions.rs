//! What a server function asks to be done to the store (#360): functions such as
//! `pg_create_logical_replication_slot` answer from what the statement reads and queue their
//! change here, and the session makes the changes when the statement has succeeded.

use super::{Block, QueryResult, Session};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::replication_origins::OriginChange;
use crate::replication_slots::SlotChange;
use crate::store::KeyValueWrite;
use std::cell::RefCell;

const MOST_QUEUED: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ServerAction {
    Slot(SlotChange),
    Origin(OriginChange),
    /// `pg_restore_attribute_stats` and its like.
    Statistics(crate::statistics::StatisticsChange),
    /// `keyring_key_store` and its like.
    Keyring(crate::key_ring::KeyringChange),
    /// `pg_create_restore_point`: a name for the state the statement's commit leaves.
    RestorePoint(String),
    /// `pg_logical_emit_message`: a message for the consumers of logical decoding.
    Message {
        transactional: bool,
        prefix: String,
        content: Vec<u8>,
    },
}

impl ServerAction {
    /// Whether the change must be undone when the transaction that asked for it is.
    fn is_transactional(&self) -> bool {
        match self {
            Self::Slot(_) | Self::RestorePoint(_) => false,
            Self::Origin(change) => change.is_transactional(),
            Self::Statistics(_) | Self::Keyring(_) => true,
            Self::Message { transactional, .. } => *transactional,
        }
    }

    fn apply(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        match self {
            Self::Slot(change) => change.apply(writer),
            Self::Origin(change) => change.apply(writer),
            Self::Statistics(change) => change.apply(writer),
            Self::Keyring(change) => change.apply(writer),
            Self::RestorePoint(name) => {
                crate::restore_points::write(writer, name, crate::datetime::system_now())
            }
            Self::Message {
                transactional,
                prefix,
                content,
            } => crate::replication_messages::write(writer, *transactional, prefix, content),
        }
    }
}

thread_local! {
    static QUEUED: RefCell<Vec<ServerAction>> = const { RefCell::new(Vec::new()) };
}

/// Forgets what a statement that did not finish queued.
pub(crate) fn clear() {
    QUEUED.with(|queued| queued.borrow_mut().clear());
    crate::replication_slots::forget_loaded();
    crate::extension_functions::forget_loaded();
}

pub(crate) fn queue(action: ServerAction) -> SqlResult<()> {
    QUEUED.with(|queued| {
        let mut queued = queued.borrow_mut();
        if queued.len() >= MOST_QUEUED {
            return Err(SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!(
                    "one statement makes at most {MOST_QUEUED} changes through server functions"
                ),
            ));
        }
        queued.push(action);
        Ok(())
    })
}

/// Looks at what is queued so far, which the statement's own reads do not show yet.
pub(crate) fn any_queued(matches: impl Fn(&ServerAction) -> bool) -> bool {
    QUEUED.with(|queued| queued.borrow().iter().any(matches))
}

pub(crate) fn count_queued(matches: impl Fn(&ServerAction) -> bool) -> usize {
    QUEUED.with(|queued| {
        queued
            .borrow()
            .iter()
            .filter(|action| matches(action))
            .count()
    })
}

fn take() -> Vec<ServerAction> {
    QUEUED.with(|queued| std::mem::take(&mut *queued.borrow_mut()))
}

impl Session<'_> {
    pub(crate) fn with_server_actions(
        &mut self,
        result: SqlResult<QueryResult>,
    ) -> SqlResult<QueryResult> {
        let actions = take();
        let applied =
            result.and_then(|result| self.apply_server_actions(&actions).map(|()| result));
        crate::replication_slots::forget_loaded();
        crate::extension_functions::forget_loaded();
        applied
    }

    fn apply_server_actions(&mut self, actions: &[ServerAction]) -> SqlResult<()> {
        if actions.is_empty() {
            return Ok(());
        }
        let _settings = crate::pg_catalog::enter_statement(false, &self.settings);
        if matches!(self.block, Block::Writing(_)) {
            return self
                .write("SELECT", |writer, _| {
                    actions
                        .iter()
                        .try_for_each(|action| action.apply(&mut *writer))?;
                    Ok(QueryResult::command("SELECT"))
                })
                .map(drop);
        }
        if matches!(self.block, Block::Reading(_))
            && actions.iter().any(ServerAction::is_transactional)
        {
            return Err(SqlError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "cannot change statistics, replication origins or keys, or emit a transactional message, in a read-only transaction",
            ));
        }
        let mut writer = self.store.begin_boxed_write()?;
        for action in actions {
            action.apply(&mut writer)?;
        }
        writer.commit_boxed()
    }
}
