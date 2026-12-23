//! How much the tables, indexes and functions of a database are used (#360), for PostgreSQL's
//! `pg_stat_*` views. Each thread counts for itself, so counting never makes two sessions wait
//! for each other: what a statement does to one table after another is gathered without a
//! lock, and added to the thread's own shard, which only a reader of the views asks for from
//! another thread. The counts live as long as the process does.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// The index a table's primary key counts as.
pub(crate) const PRIMARY_KEY: u32 = u32::MAX;
const THE_TABLE: u32 = u32::MAX - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Counted {
    store: usize,
    table: u32,
    index: u32,
}

/// What was done with a table or an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Usage {
    /// Scans of the whole table, or of the index.
    pub(crate) scans: u64,
    /// The rows those scans read.
    pub(crate) read: u64,
    /// The rows read by a key of the table.
    pub(crate) fetched: u64,
    pub(crate) inserted: u64,
    pub(crate) updated: u64,
    pub(crate) deleted: u64,
    /// The rows committed transactions added, less those they deleted, since the last `ANALYZE`.
    pub(crate) grown: i64,
    /// The rows changed since the last `ANALYZE`.
    pub(crate) changed: u64,
    /// The rows inserted since the last `VACUUM`.
    pub(crate) inserted_since_vacuum: u64,
    /// When it was last scanned.
    pub(crate) last_scan: i64,
}

impl Usage {
    fn add(&mut self, other: &Self) {
        self.scans = self.scans.saturating_add(other.scans);
        self.read = self.read.saturating_add(other.read);
        self.fetched = self.fetched.saturating_add(other.fetched);
        self.inserted = self.inserted.saturating_add(other.inserted);
        self.updated = self.updated.saturating_add(other.updated);
        self.deleted = self.deleted.saturating_add(other.deleted);
        self.grown = self.grown.saturating_add(other.grown);
        self.changed = self.changed.saturating_add(other.changed);
        self.inserted_since_vacuum = self.inserted_since_vacuum.saturating_add(other.inserted_since_vacuum);
        self.last_scan = self.last_scan.max(other.last_scan);
    }

    fn since(&self, earlier: &Self) -> Self {
        Self {
            scans: self.scans.saturating_sub(earlier.scans),
            read: self.read.saturating_sub(earlier.read),
            fetched: self.fetched.saturating_sub(earlier.fetched),
            inserted: self.inserted.saturating_sub(earlier.inserted),
            updated: self.updated.saturating_sub(earlier.updated),
            deleted: self.deleted.saturating_sub(earlier.deleted),
            grown: self.grown.saturating_sub(earlier.grown),
            changed: self.changed.saturating_sub(earlier.changed),
            inserted_since_vacuum: self.inserted_since_vacuum.saturating_sub(earlier.inserted_since_vacuum),
            last_scan: self.last_scan,
        }
    }
}

/// When and how often a table was analyzed and vacuumed by hand.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Maintenance {
    pub(crate) analyzed_at: Option<i64>,
    pub(crate) analyzes: u64,
    pub(crate) analyze_ms: f64,
    pub(crate) vacuumed_at: Option<i64>,
    pub(crate) vacuums: u64,
}

/// The calls of a function that `track_functions` counts.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Calls {
    pub(crate) calls: u64,
    pub(crate) total_ms: f64,
    pub(crate) own_ms: f64,
}

/// The transactions of a database that ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Transactions {
    pub(crate) committed: u64,
    pub(crate) rolled_back: u64,
}

#[derive(Debug, Default)]
struct Entry {
    usage: Usage,
    /// The transaction in which `at_start` was noted.
    noted_in: u64,
    at_start: Usage,
}

#[derive(Debug, Default)]
struct Shard {
    entries: HashMap<Counted, Entry>,
    transactions: HashMap<usize, Transactions>,
    /// The number of the thread's running transaction, from 1.
    transaction: u64,
    /// What the running transaction used.
    touched: Vec<Counted>,
}

impl Shard {
    fn add(&mut self, counted: Counted, usage: &Usage) {
        let transaction = self.transaction + 1;
        let entry = self.entries.entry(counted).or_default();
        if entry.noted_in != transaction {
            entry.noted_in = transaction;
            entry.at_start = entry.usage;
            self.touched.push(counted);
        }
        entry.usage.add(usage);
    }

    fn end_transaction(&mut self, store: usize, committed: bool) {
        for counted in std::mem::take(&mut self.touched) {
            if let Some(entry) = self.entries.get_mut(&counted) {
                let done = entry.usage.since(&entry.at_start);
                if committed {
                    let signed = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
                    entry.usage.grown = entry
                        .usage
                        .grown
                        .saturating_add(signed(done.inserted))
                        .saturating_sub(signed(done.deleted));
                }
            }
        }
        self.transaction += 1;
        let ended = self.transactions.entry(store).or_default();
        if committed {
            ended.committed += 1;
        } else {
            ended.rolled_back += 1;
        }
    }

    fn merge(&mut self, other: &Self) {
        for (counted, entry) in &other.entries {
            self.entries.entry(*counted).or_default().usage.add(&entry.usage);
        }
        for (store, ended) in &other.transactions {
            let all = self.transactions.entry(*store).or_default();
            all.committed += ended.committed;
            all.rolled_back += ended.rolled_back;
        }
    }
}

/// What is counted for the whole process: every thread's shard, what threads that ended left,
/// and the rare events.
#[derive(Debug, Default)]
struct Everything {
    shards: Vec<Arc<Mutex<Shard>>>,
    ended: Shard,
    maintenance: HashMap<(usize, u32), Maintenance>,
    functions: HashMap<(usize, String), Calls>,
    reset_at: HashMap<usize, i64>,
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn everything() -> MutexGuard<'static, Everything> {
    static EVERYTHING: OnceLock<Mutex<Everything>> = OnceLock::new();
    held(EVERYTHING.get_or_init(Mutex::default))
}

struct Local {
    shard: Arc<Mutex<Shard>>,
    /// The store the running statement reads, 0 when nothing is counted.
    store: Cell<usize>,
    /// What was used last and is not in the shard yet.
    gathered: Cell<Option<(Counted, Usage)>>,
    functions: RefCell<HashMap<(usize, String), Calls>>,
    nested_ms: Cell<f64>,
}

impl Local {
    fn new() -> Self {
        let shard = Arc::new(Mutex::new(Shard::default()));
        everything().shards.push(Arc::clone(&shard));
        Self {
            shard,
            store: Cell::new(0),
            gathered: Cell::new(None),
            functions: RefCell::default(),
            nested_ms: Cell::new(0.0),
        }
    }

    fn settle(&self) {
        if let Some((counted, usage)) = self.gathered.take() {
            held(&self.shard).add(counted, &usage);
        }
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        self.settle();
        let mut everything = everything();
        everything.shards.retain(|shard| !Arc::ptr_eq(shard, &self.shard));
        everything.ended.merge(&held(&self.shard));
    }
}

thread_local! {
    static LOCAL: Local = Local::new();
}

fn count(table: u32, index: u32, change: impl FnOnce(&mut Usage)) {
    let _ = LOCAL.try_with(|local| {
        let store = local.store.get();
        if store == 0 {
            return;
        }
        let counted = Counted { store, table, index };
        let mut usage = match local.gathered.get() {
            Some((gathered, usage)) if gathered == counted => usage,
            _ => {
                local.settle();
                Usage::default()
            }
        };
        change(&mut usage);
        local.gathered.set(Some((counted, usage)));
    });
}

/// The statement about to run reads `store`; `counts` is what `track_counts` says.
pub(crate) fn enter(store: usize, counts: bool) {
    let _ = LOCAL.try_with(|local| local.store.set(if counts { store } else { 0 }));
}

/// A scan of the whole table `table` read `rows` rows.
pub(crate) fn table_scanned(table: u32, rows: u64) {
    let now = crate::datetime::statement_now();
    count(table, THE_TABLE, |usage| {
        usage.scans += 1;
        usage.read += rows;
        usage.last_scan = now;
    });
}

/// A lookup or a range of the index `index` (or [`PRIMARY_KEY`]) of `table` gave `rows` rows.
pub(crate) fn index_scanned(table: u32, index: u32, rows: u64) {
    let now = crate::datetime::statement_now();
    count(table, index, |usage| {
        usage.scans += 1;
        usage.read += rows;
        usage.fetched += rows;
        usage.last_scan = now;
    });
}

pub(crate) fn rows_inserted(table: u32, rows: u64) {
    count(table, THE_TABLE, |usage| {
        usage.inserted += rows;
        usage.changed += rows;
        usage.inserted_since_vacuum += rows;
    });
}

pub(crate) fn rows_updated(table: u32, rows: u64) {
    count(table, THE_TABLE, |usage| {
        usage.updated += rows;
        usage.changed += rows;
    });
}

pub(crate) fn rows_deleted(table: u32, rows: u64) {
    count(table, THE_TABLE, |usage| {
        usage.deleted += rows;
        usage.changed += rows;
    });
}

/// The thread's transaction over `store` ended.
pub(crate) fn transaction_ended(store: usize, committed: bool) {
    let _ = LOCAL.try_with(|local| {
        local.settle();
        held(&local.shard).end_transaction(store, committed);
    });
}

fn settle() {
    let _ = LOCAL.try_with(Local::settle);
}

/// Changes what every shard holds of `store`'s table `table`.
fn change_everywhere(store: usize, table: u32, change: impl Fn(&mut Usage)) {
    settle();
    let mut everything = everything();
    let one = |shard: &mut Shard| {
        for (counted, entry) in &mut shard.entries {
            if counted.store == store && counted.table == table {
                change(&mut entry.usage);
                change(&mut entry.at_start);
            }
        }
    };
    one(&mut everything.ended);
    for shard in &everything.shards {
        one(&mut held(shard));
    }
}

fn current_store() -> usize {
    LOCAL.try_with(|local| local.store.get()).unwrap_or(0)
}

/// `ANALYZE` counted the table's rows, which took `milliseconds`.
pub(crate) fn analyzed(table: u32, milliseconds: f64) {
    let store = current_store();
    if store == 0 {
        return;
    }
    change_everywhere(store, table, |usage| {
        usage.grown = 0;
        usage.changed = 0;
    });
    let mut everything = everything();
    let kept = everything.maintenance.entry((store, table)).or_default();
    kept.analyzed_at = Some(crate::datetime::system_now());
    kept.analyzes += 1;
    kept.analyze_ms += milliseconds;
}

pub(crate) fn vacuumed(table: u32) {
    let store = current_store();
    if store == 0 {
        return;
    }
    change_everywhere(store, table, |usage| usage.inserted_since_vacuum = 0);
    let mut everything = everything();
    let kept = everything.maintenance.entry((store, table)).or_default();
    kept.vacuumed_at = Some(crate::datetime::system_now());
    kept.vacuums += 1;
}

/// Forgets a table that was dropped, whose number another table may get.
pub(crate) fn forget_table(table: u32) {
    let store = current_store();
    change_everywhere(store, table, |usage| *usage = Usage::default());
    everything().maintenance.remove(&(store, table));
}

/// Starts counting `store` from nothing, or only one table or index of it.
pub(crate) fn reset(store: usize, only: Option<(u32, Option<u32>)>) {
    settle();
    let mut everything = everything();
    let belongs = |counted: &Counted| {
        counted.store == store
            && only.is_none_or(|(table, index)| {
                counted.table == table && index.is_none_or(|index| counted.index == index)
            })
    };
    let one = |shard: &mut Shard| {
        for (counted, entry) in &mut shard.entries {
            if belongs(counted) {
                entry.usage = Usage::default();
                entry.at_start = Usage::default();
            }
        }
        if only.is_none() {
            shard.transactions.remove(&store);
        }
    };
    one(&mut everything.ended);
    for shard in &everything.shards {
        one(&mut held(shard));
    }
    match only {
        None => {
            everything.maintenance.retain(|(of, _), _| *of != store);
            everything.functions.retain(|(of, _), _| *of != store);
            everything.reset_at.insert(store, crate::datetime::system_now());
        }
        Some((table, None)) => {
            everything.maintenance.remove(&(store, table));
        }
        Some(_) => {}
    }
}

/// The usage of every table and index of one store.
#[derive(Debug, Default)]
pub(crate) struct UsageOfStore {
    entries: HashMap<(u32, u32), Usage>,
    maintenance: HashMap<u32, Maintenance>,
    pub(crate) transactions: Transactions,
    pub(crate) reset_at: Option<i64>,
}

impl UsageOfStore {
    pub(crate) fn table(&self, table: u32) -> Usage {
        self.index(table, THE_TABLE)
    }

    pub(crate) fn index(&self, table: u32, index: u32) -> Usage {
        self.entries.get(&(table, index)).copied().unwrap_or_default()
    }

    /// The usage of all of `table`'s indexes together, its primary key among them.
    pub(crate) fn indexes(&self, table: u32) -> Usage {
        let mut all = Usage::default();
        for ((of, index), usage) in &self.entries {
            if *of == table && *index != THE_TABLE {
                all.add(usage);
            }
        }
        all
    }

    pub(crate) fn maintenance(&self, table: u32) -> Maintenance {
        self.maintenance.get(&table).copied().unwrap_or_default()
    }

    pub(crate) fn total(&self) -> Usage {
        let mut all = Usage::default();
        self.entries.values().for_each(|usage| all.add(usage));
        all
    }
}

/// Everything counted for `store`.
pub(crate) fn of_store(store: usize) -> UsageOfStore {
    settle();
    let everything = everything();
    let mut sum = Shard::default();
    sum.merge(&everything.ended);
    for shard in &everything.shards {
        sum.merge(&held(shard));
    }
    UsageOfStore {
        entries: sum
            .entries
            .into_iter()
            .filter(|(counted, _)| counted.store == store)
            .map(|(counted, entry)| ((counted.table, counted.index), entry.usage))
            .collect(),
        maintenance: everything
            .maintenance
            .iter()
            .filter(|((of, _), _)| *of == store)
            .map(|((_, table), kept)| (*table, *kept))
            .collect(),
        transactions: sum.transactions.get(&store).copied().unwrap_or_default(),
        reset_at: everything.reset_at.get(&store).copied(),
    }
}

/// What the running transaction of this thread did so far.
pub(crate) fn of_transaction(store: usize) -> UsageOfStore {
    settle();
    LOCAL
        .try_with(|local| {
            let shard = held(&local.shard);
            let entries = shard
                .touched
                .iter()
                .filter(|counted| counted.store == store)
                .filter_map(|counted| {
                    let entry = shard.entries.get(counted)?;
                    Some(((counted.table, counted.index), entry.usage.since(&entry.at_start)))
                })
                .collect();
            UsageOfStore {
                entries,
                ..UsageOfStore::default()
            }
        })
        .unwrap_or_default()
}

/// Times one call of a function; what it takes is counted when this is dropped.
#[derive(Debug)]
pub(crate) struct TimedCall {
    name: String,
    began: std::time::Instant,
    outer_nested_ms: f64,
}

/// Starts timing a call of the function `name`.
pub(crate) fn function_called(name: String) -> TimedCall {
    TimedCall {
        name,
        began: std::time::Instant::now(),
        outer_nested_ms: LOCAL.try_with(|local| local.nested_ms.replace(0.0)).unwrap_or(0.0),
    }
}

impl Drop for TimedCall {
    fn drop(&mut self) {
        let total_ms = self.began.elapsed().as_secs_f64() * 1000.0;
        let _ = LOCAL.try_with(|local| {
            let nested_ms = local.nested_ms.replace(self.outer_nested_ms + total_ms);
            let key = (local.store.get(), std::mem::take(&mut self.name));
            let add = |calls: &mut Calls| {
                calls.calls += 1;
                calls.total_ms += total_ms;
                calls.own_ms += (total_ms - nested_ms).max(0.0);
            };
            add(local.functions.borrow_mut().entry(key.clone()).or_default());
            add(everything().functions.entry(key).or_default());
        });
    }
}

/// Forgets the function calls of a transaction that ended.
pub(crate) fn forget_transaction_calls() {
    let _ = LOCAL.try_with(|local| {
        let mut functions = local.functions.borrow_mut();
        if !functions.is_empty() {
            functions.clear();
        }
    });
}

/// The calls of the function `name`; only the running transaction's when `in_transaction`.
pub(crate) fn calls_of(store: usize, name: &str, in_transaction: bool) -> Option<Calls> {
    let key = (store, name.to_owned());
    if in_transaction {
        return LOCAL.try_with(|local| local.functions.borrow().get(&key).copied()).ok().flatten();
    }
    everything().functions.get(&key).copied()
}

/// Forgets the calls of the function `name`.
pub(crate) fn reset_calls(store: usize, name: &str) {
    everything().functions.remove(&(store, name.to_owned()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transactions_own_usage_ends_with_it_and_growth_waits_for_its_commit() {
        let store = 0xE661;
        enter(store, true);
        table_scanned(7, 10);
        rows_inserted(7, 3);
        rows_deleted(7, 1);
        index_scanned(7, PRIMARY_KEY, 1);
        let own = of_transaction(store);
        assert_eq!((own.table(7).scans, own.table(7).read, own.table(7).inserted), (1, 10, 3));
        assert_eq!(own.indexes(7).fetched, 1);
        assert_eq!(of_store(store).table(7).grown, 0);
        transaction_ended(store, true);
        assert_eq!(of_transaction(store).table(7), Usage::default());
        assert_eq!(of_store(store).table(7).grown, 2);
        rows_inserted(7, 5);
        transaction_ended(store, false);
        let all = of_store(store);
        assert_eq!((all.table(7).inserted, all.table(7).grown), (8, 2));
        assert_eq!(all.transactions, Transactions { committed: 1, rolled_back: 1 });
        analyzed(7, 1.5);
        assert_eq!(of_store(store).maintenance(7).analyze_ms, 1.5);
        assert_eq!((of_store(store).table(7).grown, of_store(store).table(7).changed), (0, 0));
        reset(store, None);
        assert_eq!(of_store(store).total(), Usage::default());
    }

    #[test]
    fn what_a_thread_counted_outlives_it() {
        let store = 0xE662;
        std::thread::spawn(move || {
            enter(store, true);
            rows_updated(3, 4);
        })
        .join()
        .unwrap();
        assert_eq!(of_store(store).table(3).updated, 4);
    }

    #[test]
    fn a_function_that_calls_another_owns_only_its_own_time() {
        let store = 0xE663;
        enter(store, true);
        {
            let _outer = function_called("outer()".to_owned());
            let _inner = function_called("inner()".to_owned());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let outer = calls_of(store, "outer()", false).unwrap();
        assert_eq!(outer.calls, 1);
        assert!(outer.own_ms < outer.total_ms && outer.total_ms >= 5.0);
        forget_transaction_calls();
        assert!(calls_of(store, "outer()", true).is_none());
    }
}
