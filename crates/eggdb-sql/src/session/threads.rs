//! Sessions that go from one thread to another between statements (#171).

use super::{Block, Session};

/// Every field of a session but its open transaction and what it borrows can change threads; a
/// field that cannot stops this from compiling.
const _: () = {
    const fn moves<T: Send>() {}
    moves::<crate::execute::TableCache>();
    moves::<std::sync::Arc<crate::settings::Settings>>();
    moves::<crate::sequences::SessionSequences>();
    moves::<crate::schemas::PathCache>();
    moves::<crate::settings::TransactionSettings>();
    moves::<crate::plsql::SharedPlsqlSession>();
    moves::<crate::table_variables::TableVariables>();
    moves::<crate::cancel::CancelSignal>();
    moves::<std::sync::Arc<crate::tsql::BatchContext>>();
    moves::<Vec<crate::tsql::Cursor>>();
    moves::<super::savepoints::Savepoints>();
    moves::<std::sync::Arc<crate::advisory_locks::AdvisoryLocks>>();
    moves::<crate::notifications::Notifications>();
    moves::<super::prepared::SqlPreparedStatements>();
    moves::<crate::temporary::TemporaryObjects>();
    moves::<crate::portals::Portals>();
    moves::<crate::deferred_checks::DeferredState>();
    moves::<crate::plan_cache::PlanCache>();
    moves::<&'static dyn crate::served_databases::ServedDatabases>();
    moves::<&'static dyn crate::new_files::NewFileWriter>();
    moves::<&'static dyn crate::new_files::FileReader>();
};

impl Session<'_> {
    /// Whether the session may go on in another thread, when the store it was made over may be
    /// used from that thread too: it is between statements and outside a transaction, and has
    /// nothing of its own on this thread, such as the seed `setseed` gave. A server parks such a
    /// session while its client is quiet.
    pub fn may_change_threads(&self) -> bool {
        matches!(self.block, Block::None)
            && self.writer_snapshot.is_none()
            && !crate::math_functions::is_seeded()
            && !crate::isn::is_weak()
    }
}

/// Forgets what a session left on this thread, before the thread runs another session.
pub fn forget_session_of_thread() {
    crate::math_functions::forget_seed();
    crate::isn::forget_weakness();
}
