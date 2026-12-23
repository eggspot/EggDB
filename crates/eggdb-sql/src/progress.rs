//! How far the long-running commands of this process are (#360), for PostgreSQL's
//! `pg_stat_progress_*` views: `COPY`, `ANALYZE` and index builds report here as they go.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// How many rows pass between two reports, so that reporting costs nothing per row.
pub(crate) const REPORT_EVERY: u64 = 1024;

/// One command that is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Progress {
    /// `COPY`, `ANALYZE` or `CREATE INDEX`, as `pg_stat_get_progress_info` takes it.
    pub(crate) command: &'static str,
    pub(crate) pid: i32,
    pub(crate) store: usize,
    /// The table's internal name.
    pub(crate) table: String,
    pub(crate) texts: Vec<(&'static str, &'static str)>,
    pub(crate) counts: Vec<(&'static str, i64)>,
}

fn running() -> MutexGuard<'static, BTreeMap<u64, Progress>> {
    static RUNNING: OnceLock<Mutex<BTreeMap<u64, Progress>>> = OnceLock::new();
    RUNNING.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// A command's place among the running ones, which ends when this is dropped.
#[derive(Debug)]
pub(crate) struct Reporter {
    id: u64,
    rows: Cell<u64>,
}

impl Reporter {
    /// The command `command` on `table` starts; `texts` are the columns that say what it does.
    pub(crate) fn start(command: &'static str, table: &str, texts: &[(&'static str, &'static str)]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let identity = std::sync::Arc::clone(&crate::pg_catalog::statement_settings().transaction);
        running().insert(
            id,
            Progress {
                command,
                pid: identity.backend_pid(),
                store: identity.store(),
                table: table.to_owned(),
                texts: texts.to_vec(),
                counts: Vec::new(),
            },
        );
        Self { id, rows: Cell::new(0) }
    }

    /// The column `name` now stands at `count`.
    pub(crate) fn set(&self, name: &'static str, count: u64) {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        if let Some(progress) = running().get_mut(&self.id) {
            match progress.counts.iter_mut().find(|(found, _)| *found == name) {
                Some((_, held)) => *held = count,
                None => progress.counts.push((name, count)),
            }
        }
    }

    /// One more row for the column `name`.
    pub(crate) fn row(&self, name: &'static str) {
        let rows = self.rows.get() + 1;
        self.rows.set(rows);
        if rows.is_multiple_of(REPORT_EVERY) {
            self.set(name, rows);
        }
    }

    /// The column `phase` now says `phase`.
    pub(crate) fn phase(&self, phase: &'static str) {
        if let Some(progress) = running().get_mut(&self.id) {
            match progress.texts.iter_mut().find(|(found, _)| *found == "phase") {
                Some((_, held)) => *held = phase,
                None => progress.texts.push(("phase", phase)),
            }
        }
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        running().remove(&self.id);
    }
}

/// The running commands `command` on the store `store`, in the order they started.
pub(crate) fn listed(command: &str, store: usize) -> Vec<Progress> {
    running()
        .values()
        .filter(|progress| progress.command == command && progress.store == store)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_listed_until_its_reporter_goes() {
        let store = crate::pg_catalog::statement_settings().transaction.store();
        let reporter = Reporter::start("CREATE INDEX", "progress_test", &[("phase", "initializing")]);
        reporter.phase("building index");
        for _ in 0..REPORT_EVERY {
            reporter.row("tuples_done");
        }
        let mine = |found: &Progress| found.table == "progress_test";
        let shown = listed("CREATE INDEX", store).into_iter().find(mine).unwrap();
        assert_eq!(shown.texts, [("phase", "building index")]);
        assert_eq!(shown.counts, [("tuples_done", 1024)]);
        drop(reporter);
        assert!(!listed("CREATE INDEX", store).iter().any(mine));
    }
}
