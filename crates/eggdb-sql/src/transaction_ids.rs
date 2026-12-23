//! PostgreSQL's transaction ids and snapshots (#360): `xid8`, `pg_snapshot` and
//! `txid_snapshot` values, and the ids this process has given out. A transaction gets an id
//! the first time it asks for one. Ids grow with the clock, so they stay in order across
//! restarts, and which of the last ones committed is remembered in memory.

use crate::contrib_types::{ContribKind, value};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const MOST_REMEMBERED: usize = 65_536;
const FIRST_NORMAL_ID: u32 = 3;

/// A set of transactions: every one below `xmin` has ended, none from `xmax` on has begun,
/// and those in `running` had not ended yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) xmin: u64,
    pub(crate) xmax: u64,
    pub(crate) running: Vec<u64>,
}

impl Snapshot {
    /// Reads `xmin:xmax:id,id,…`; `largest` is the greatest id the type holds.
    pub(crate) fn parse(text: &str, largest: u64) -> Option<Self> {
        let mut parts = text.trim().splitn(3, ':');
        let number = |part: &str| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse::<u64>().ok())
                .flatten()
                .filter(|id| *id <= largest)
        };
        let xmin = number(parts.next()?)?;
        let xmax = number(parts.next()?)?;
        let list = parts.next()?;
        if xmin == 0 || xmax == 0 || xmin > xmax {
            return None;
        }
        let mut running = Vec::new();
        if !list.is_empty() {
            for part in list.split(',') {
                let id = number(part)?;
                if id < xmin || id >= xmax || running.last().is_some_and(|last| *last > id) {
                    return None;
                }
                if running.last() != Some(&id) {
                    running.push(id);
                }
            }
        }
        Some(Self { xmin, xmax, running })
    }

    pub(crate) fn text(&self) -> String {
        let running: Vec<String> = self.running.iter().map(u64::to_string).collect();
        format!("{}:{}:{}", self.xmin, self.xmax, running.join(","))
    }

    pub(crate) fn sees(&self, id: u64) -> bool {
        id < self.xmin || (id < self.xmax && self.running.binary_search(&id).is_err())
    }
}

/// How a remembered transaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ended {
    number: u64,
    committed: bool,
    at: i64,
}

#[derive(Debug, Default)]
struct Known {
    running: BTreeSet<u64>,
    ended: BTreeMap<u64, Ended>,
    order: VecDeque<u64>,
    forgotten_through: u64,
    last_committed: Option<(u64, i64)>,
}

/// The transaction ids given out over one store.
#[derive(Debug)]
struct Registry {
    last: AtomicU64,
    ends: AtomicU64,
    known: Mutex<Known>,
}

fn registry_of(store: usize) -> Arc<Registry> {
    static REGISTRIES: OnceLock<Mutex<BTreeMap<usize, Arc<Registry>>>> = OnceLock::new();
    let mut registries = REGISTRIES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(registries.entry(store).or_insert_with(|| {
        Arc::new(Registry {
            last: AtomicU64::new(clock()),
            ends: AtomicU64::new(0),
            known: Mutex::new(Known::default()),
        })
    }))
}

fn clock() -> u64 {
    u64::try_from(crate::datetime::system_now()).unwrap_or(0).max(u64::from(FIRST_NORMAL_ID))
}

/// The low half of `id`, as the 32-bit `xid` type shows it.
pub(crate) fn short(id: u64) -> u32 {
    (id & 0xFFFF_FFFF) as u32
}

impl Registry {
    fn begin(&self) -> u64 {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let mut id = clock().max(self.last.load(Ordering::Acquire).saturating_add(1));
        while short(id) < FIRST_NORMAL_ID {
            id = id.saturating_add(1);
        }
        known.running.insert(id);
        self.last.store(id, Ordering::Release);
        id
    }

    fn end(&self, id: u64, committed: bool) {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if !known.running.remove(&id) {
            return;
        }
        let number = self.ends.load(Ordering::Acquire).saturating_add(1);
        let at = crate::datetime::system_now();
        if committed {
            known.last_committed = Some((id, at));
        }
        known.ended.insert(id, Ended { number, committed, at });
        known.order.push_back(id);
        while known.order.len() > MOST_REMEMBERED {
            let Some(oldest) = known.order.pop_front() else {
                break;
            };
            if let Some(forgotten) = known.ended.remove(&oldest) {
                known.forgotten_through = known.forgotten_through.max(forgotten.number);
            }
        }
        self.ends.store(number, Ordering::Release);
    }

    fn status(&self, id: u64) -> Status {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.running.contains(&id) {
            return Status::Running;
        }
        match known.ended.get(&id) {
            Some(ended) => Status::Ended(*ended),
            None if id > self.last.load(Ordering::Acquire) => Status::Future,
            None => Status::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Ended(Ended),
    Future,
    Unknown,
}

/// Where a snapshot was taken: how many transactions had ended, and the last id given out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    ends: u64,
    last: u64,
}

#[derive(Debug, Default)]
struct Current {
    registry: Option<Arc<Registry>>,
    store: Option<usize>,
    id: Option<u64>,
    mark: Option<Mark>,
    origin: Option<SessionOrigin>,
    number: Option<u64>,
    backend_pid: Option<i32>,
}

/// The replication origin a session replays under, and the position of the transaction it is
/// replaying.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SessionOrigin {
    pub(crate) name: String,
    pub(crate) position: Option<(u64, i64)>,
}

/// A session's place among the running transactions, shared by every copy of its settings.
#[derive(Debug, Default)]
pub(crate) struct TransactionIdentity(
    Mutex<Current>,
    crate::remote_links::RemoteLinks,
    crate::script_routines::ScriptStates,
);

impl TransactionIdentity {
    fn current(&self) -> std::sync::MutexGuard<'_, Current> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session's connections to other servers.
    pub(crate) fn remotes(&self) -> &crate::remote_links::RemoteLinks {
        &self.1
    }

    /// What the session's scripts keep between calls.
    pub(crate) fn scripts(&self) -> &crate::script_routines::ScriptStates {
        &self.2
    }

    /// Notes that what the next statement reads is fixed from here on.
    pub(crate) fn takes_snapshot(&self, store: usize) {
        let mut current = self.current();
        current.store = Some(store);
        let registry = current.registry.get_or_insert_with(|| registry_of(store));
        let ends = registry.ends.load(Ordering::Acquire);
        let last = registry.last.load(Ordering::Acquire);
        current.mark = Some(Mark { ends, last });
    }

    /// The transaction ended: its id, if it has one, and what it used are settled.
    pub(crate) fn ended(&self, committed: bool) {
        self.1.transaction_ended();
        let store = self.current().store;
        if let Some(store) = store {
            crate::usage_counters::transaction_ended(store, committed);
        }
        crate::usage_counters::forget_transaction_calls();
        self.end(committed);
    }

    fn end(&self, committed: bool) {
        let mut current = self.current();
        if let Some(id) = current.id.take()
            && let Some(registry) = &current.registry
        {
            registry.end(id, committed);
        }
        if let Some(origin) = &mut current.origin {
            origin.position = None;
        }
    }

    fn registry(&self) -> SqlResult<Arc<Registry>> {
        self.current().registry.clone().ok_or_else(|| {
            SqlError::new(SqlState::INTERNAL_ERROR, "no transaction is running on this thread")
        })
    }

    pub(crate) fn id(&self) -> SqlResult<u64> {
        let registry = self.registry()?;
        let mut current = self.current();
        Ok(*current.id.get_or_insert_with(|| registry.begin()))
    }

    /// A number that is the same for every session of one store and differs between stores.
    pub(crate) fn store_key(&self) -> usize {
        self.current().registry.as_ref().map_or(0, |registry| Arc::as_ptr(registry) as usize)
    }

    /// The store the session's statements run over, as the usage counters know it.
    pub(crate) fn store(&self) -> usize {
        self.current().store.unwrap_or(0)
    }

    /// The process id clients know the session by: the one its server gave it, or the
    /// process's own.
    pub(crate) fn backend_pid(&self) -> i32 {
        let given = self.current().backend_pid;
        given.unwrap_or_else(|| i32::try_from(std::process::id()).unwrap_or(i32::MAX))
    }

    pub(crate) fn set_backend_pid(&self, pid: i32) {
        self.current().backend_pid = Some(pid);
    }

    fn assigned(&self) -> Option<u64> {
        self.current().id
    }

    fn snapshot(&self) -> SqlResult<Snapshot> {
        let registry = self.registry()?;
        let (mark, own) = {
            let current = self.current();
            (current.mark, current.id)
        };
        let mark = mark.unwrap_or(Mark {
            ends: registry.ends.load(Ordering::Acquire),
            last: registry.last.load(Ordering::Acquire),
        });
        let known = registry.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.forgotten_through > mark.ends {
            return Err(SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "this transaction is too old to say which other transactions it sees",
            )
            .with_detail(format!("More than {MOST_REMEMBERED} transactions ended since it began.")));
        }
        let running: Vec<u64> = known
            .running
            .iter()
            .copied()
            .chain(known.ended.iter().filter(|(_, ended)| ended.number > mark.ends).map(|(id, _)| *id))
            .filter(|id| *id <= mark.last && Some(*id) != own)
            .collect::<BTreeSet<u64>>()
            .into_iter()
            .collect();
        let xmax = mark.last.saturating_add(1);
        let xmin = running
            .first()
            .copied()
            .into_iter()
            .chain(own)
            .min()
            .map_or(xmax, |least| least.min(xmax));
        let mut running = running;
        if let Some(own) = own.filter(|own| *own <= mark.last) {
            let at = running.partition_point(|id| *id < own);
            running.insert(at, own);
        }
        Ok(Snapshot { xmin, xmax, running })
    }

    /// A number no other session of this process has, for what belongs to one session.
    pub(crate) fn session_number(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = self.current();
        *current.number.get_or_insert_with(|| {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            live_sessions().lock().unwrap_or_else(PoisonError::into_inner).insert(number);
            number
        })
    }

    pub(crate) fn origin(&self) -> Option<SessionOrigin> {
        self.current().origin.clone()
    }

    pub(crate) fn set_origin(&self, origin: Option<SessionOrigin>) {
        self.current().origin = origin;
    }
}

impl Drop for TransactionIdentity {
    fn drop(&mut self) {
        self.end(false);
        if let Some(number) = self.current().number {
            live_sessions().lock().unwrap_or_else(PoisonError::into_inner).remove(&number);
        }
    }
}

fn live_sessions() -> &'static Mutex<BTreeSet<u64>> {
    static LIVE: OnceLock<Mutex<BTreeSet<u64>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Whether the session `number` of this process is still open.
pub(crate) fn is_live_session(number: u64) -> bool {
    live_sessions().lock().unwrap_or_else(PoisonError::into_inner).contains(&number)
}

fn identity() -> Arc<TransactionIdentity> {
    Arc::clone(&crate::pg_catalog::statement_settings().transaction)
}

/// The running transaction ended, from code that has no session at hand.
pub(crate) fn ended(committed: bool) {
    identity().ended(committed);
}

/// The oldest `xid` anything may still need: the newest one given out, because no row keeps one.
pub(crate) fn frozen_id() -> u32 {
    identity().registry().map_or(FIRST_NORMAL_ID, |registry| short(registry.last.load(Ordering::Acquire)))
}

/// The next transaction id as `epoch:xid`, the way the control file functions show it.
pub(crate) fn next_id_text() -> String {
    let next = identity().registry().map_or(u64::from(FIRST_NORMAL_ID), |registry| registry.last.load(Ordering::Acquire).saturating_add(1));
    format!("{}:{}", next >> 32, short(next))
}

pub(crate) fn assigned() -> Option<u64> {
    identity().assigned()
}

fn xid8(id: u64) -> Value {
    value(ContribKind::Xid8, id.to_string())
}

fn bigint(id: u64) -> Value {
    Value::BigInt(i64::try_from(id).unwrap_or(i64::MAX))
}

fn id_of(value: &Value) -> SqlResult<u64> {
    match crate::contrib_types::of_kind(value, ContribKind::Xid8) {
        Some(text) => text.parse().ok(),
        None => value.as_integer().and_then(|id| u64::try_from(id).ok()),
    }
    .ok_or_else(|| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "a transaction id cannot be negative"))
}

fn snapshot_of(value: &Value) -> SqlResult<Snapshot> {
    crate::contrib_types::of_kind(value, ContribKind::PgSnapshot)
        .or_else(|| crate::contrib_types::of_kind(value, ContribKind::TxidSnapshot))
        .and_then(|text| Snapshot::parse(text, u64::MAX))
        .ok_or_else(|| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "a snapshot was expected"))
}

fn status_text(id: u64) -> SqlResult<Value> {
    if id < u64::from(FIRST_NORMAL_ID) {
        return Ok(match id {
            0 => Value::Null,
            _ => Value::Text("committed".to_owned()),
        });
    }
    Ok(match identity().registry()?.status(id) {
        Status::Running => Value::Text("in progress".to_owned()),
        Status::Ended(ended) if ended.committed => Value::Text("committed".to_owned()),
        Status::Ended(_) => Value::Text("aborted".to_owned()),
        Status::Unknown => Value::Null,
        Status::Future => {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("transaction ID {id} is in the future"),
            ));
        }
    })
}

fn check_commit_times_are_kept() -> SqlResult<()> {
    if crate::pg_catalog::statement_settings().is_on("track_commit_timestamp") {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        "could not get commit timestamp data",
    )
    .with_hint("Make sure the configuration parameter \"track_commit_timestamp\" is set."))
}

/// When the transaction whose id ends in `xid` committed, if it is remembered.
pub(crate) fn committed_at(xid: u32) -> SqlResult<Option<i64>> {
    check_commit_times_are_kept()?;
    if xid < FIRST_NORMAL_ID {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("cannot retrieve commit timestamp for transaction {xid}"),
        ));
    }
    let registry = identity().registry()?;
    let known = registry.known.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(known
        .ended
        .iter()
        .rev()
        .find(|(id, ended)| short(**id) == xid && ended.committed)
        .map(|(_, ended)| ended.at))
}

/// The last transaction with an id that committed, and when.
pub(crate) fn last_committed() -> SqlResult<Option<(u32, i64)>> {
    check_commit_times_are_kept()?;
    let registry = identity().registry()?;
    let known = registry.known.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(known.last_committed.map(|(id, at)| (short(id), at)))
}

/// `age(xid)`: how many ids were given out since `xid`.
pub(crate) fn age(xid: u32) -> SqlResult<Value> {
    if xid < FIRST_NORMAL_ID {
        return Ok(Value::Integer(i32::MAX));
    }
    let newest = identity().assigned().map_or_else(frozen_id, short);
    Ok(Value::Integer(newest.wrapping_sub(xid) as i32))
}

/// The value of one of the transaction id functions, whose arguments already have the types it
/// declares.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let snapshot = |kind: ContribKind| identity().snapshot().map(|snapshot| value(kind, snapshot.text()));
    Some(match (name, values) {
        ("pg_current_xact_id", []) => identity().id().map(xid8),
        ("txid_current", []) => identity().id().map(bigint),
        ("pg_current_xact_id_if_assigned", []) => Ok(identity().assigned().map_or(Value::Null, xid8)),
        ("txid_current_if_assigned", []) => Ok(identity().assigned().map_or(Value::Null, bigint)),
        ("pg_current_snapshot", []) => snapshot(ContribKind::PgSnapshot),
        ("txid_current_snapshot", []) => snapshot(ContribKind::TxidSnapshot),
        ("pg_snapshot_xmin", [of]) => snapshot_of(of).map(|found| xid8(found.xmin)),
        ("pg_snapshot_xmax", [of]) => snapshot_of(of).map(|found| xid8(found.xmax)),
        ("txid_snapshot_xmin", [of]) => snapshot_of(of).map(|found| bigint(found.xmin)),
        ("txid_snapshot_xmax", [of]) => snapshot_of(of).map(|found| bigint(found.xmax)),
        ("pg_visible_in_snapshot" | "txid_visible_in_snapshot", [id, of]) => {
            id_of(id).and_then(|id| snapshot_of(of).map(|found| Value::Boolean(found.sees(id))))
        }
        ("pg_xact_status" | "txid_status", [id]) => id_of(id).and_then(status_text),
        ("mxid_age", [Value::Oid(id)]) => Ok(Value::Integer(if *id == 0 { i32::MAX } else { 1u32.wrapping_sub(*id) as i32 })),
        ("pg_xact_commit_timestamp", [Value::Oid(id)]) => {
            committed_at(*id).map(|at| at.map_or(Value::Null, Value::TimestampTz))
        }
        _ => return None,
    })
}

/// The ids still running in a snapshot value, for the functions that list them.
pub(crate) fn running_ids(name: &str, of: &Value) -> SqlResult<Vec<Value>> {
    let snapshot = snapshot_of(of)?;
    let shown = if name.starts_with("txid") { bigint } else { xid8 };
    Ok(snapshot.running.into_iter().map(shown).collect())
}

#[cfg(test)]
#[path = "transaction_ids_tests.rs"]
mod tests;
