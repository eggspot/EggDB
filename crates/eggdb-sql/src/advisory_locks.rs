use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use eggdb_platform_core::time::Instant;
use std::time::Duration;

const WAIT_SLICE: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Single(i64),
    Pair(i32, i32),
    Application(String),
    Row(Vec<u8>),
    Range(Vec<u8>, Vec<u8>),
}

impl Key {
    fn shown(&self) -> String {
        match self {
            Self::Single(key) => format!("advisory lock {key}"),
            Self::Pair(first, second) => format!("advisory lock ({first}, {second})"),
            Self::Application(resource) => {
                format!("application lock '{}'", resource.replace('\'', "''"))
            }
            Self::Row(_) => "row lock".to_owned(),
            Self::Range(..) => "predicate lock".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LockName {
    database: usize,
    key: Key,
}

/// A lock mode: PostgreSQL's advisory locks are `Exclusive` or `Shared`, and SQL Server's
/// application locks (`sp_getapplock`'s `@LockMode`) may also be `Update`, `IntentShared` or
/// `IntentExclusive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Exclusive,
    Shared,
    Update,
    IntentShared,
    IntentExclusive,
}

impl Mode {
    /// The mode `sp_getapplock` and `APPLOCK_TEST` name, without regard to case.
    pub(crate) fn named(text: &str) -> Option<Self> {
        [
            ("Exclusive", Self::Exclusive),
            ("Shared", Self::Shared),
            ("Update", Self::Update),
            ("IntentShared", Self::IntentShared),
            ("IntentExclusive", Self::IntentExclusive),
        ]
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(text.trim()))
        .map(|(_, mode)| mode)
    }

    fn admits(self, other: Self) -> bool {
        use Mode::{Exclusive, IntentExclusive, IntentShared, Shared, Update};
        match (self, other) {
            (Exclusive, _) | (_, Exclusive) => false,
            (IntentShared, _) | (_, IntentShared) => true,
            (Shared, Shared) | (Shared, Update) | (Update, Shared) => true,
            (IntentExclusive, IntentExclusive) => true,
            _ => false,
        }
    }
}

/// How long a lock is held: until the session releases it or ends, or until its transaction
/// ends (`sp_getapplock`'s `@LockOwner` of `Session` or `Transaction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lasts {
    Session,
    Transaction,
}

impl Lasts {
    /// The owner `sp_getapplock`, `APPLOCK_MODE` and `APPLOCK_TEST` name, without regard to
    /// case: `Session` or `Transaction`.
    pub(crate) fn named(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("Transaction") {
            Some(Self::Transaction)
        } else if text.eq_ignore_ascii_case("Session") {
            Some(Self::Session)
        } else {
            None
        }
    }
}

const MAX_RESOURCE_CHARACTERS: usize = 255;

/// The name an application lock is known by: the first 255 characters of the resource a
/// caller gives, compared byte for byte.
pub(crate) fn application_resource(text: &str) -> String {
    text.chars().take(MAX_RESOURCE_CHARACTERS).collect()
}

/// An error of an application lock procedure or function, numbered as SQL Server numbers it
/// (1223 to 1228): severity 16, ending the statement and not the batch.
pub(crate) fn application_lock_error(code: u16, message: String) -> SqlError {
    SqlError::raised_in_sqlserver(u32::from(code), 16, 1, message, false)
}

fn application_text(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(value) => crate::sqlserver_conversion::text_of(value, None, None).ok(),
    }
}

/// The type SQL Server's `APPLOCK_MODE` (`nvarchar(32)`) or `APPLOCK_TEST` (`int`) returns.
pub(crate) fn application_function_type(name: &str) -> Option<SqlType> {
    match name {
        "applock_mode" => Some(SqlType::Varchar(Some(32))),
        "applock_test" => Some(SqlType::Integer),
        _ => None,
    }
}

/// Runs SQL Server's `APPLOCK_MODE(principal, resource, owner)` or `APPLOCK_TEST(principal,
/// resource, mode, owner)`, or `None` for another function.
pub(crate) fn application_function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let (resource, mode, owner) = match (name, values) {
        ("applock_mode", [_, resource, owner]) => (resource, None, owner),
        ("applock_test", [_, resource, mode, owner]) => (resource, Some(mode), owner),
        ("applock_mode" | "applock_test", _) => {
            return Some(Err(application_lock_error(
                1228,
                format!(
                    "An invalid parameter \"{name}\" was passed to the application lock function or procedure."
                ),
            )));
        }
        _ => return None,
    };
    let shown = name.to_ascii_uppercase();
    let Some(resource) = application_text(Some(resource)).filter(|text| !text.is_empty()) else {
        return Some(Err(application_lock_error(
            1224,
            format!("An invalid application lock resource was passed to {shown}."),
        )));
    };
    let Some(lasts) = application_text(Some(owner)).and_then(|text| Lasts::named(&text)) else {
        return Some(Err(application_lock_error(
            1226,
            format!("An invalid application lock owner was passed to {shown}."),
        )));
    };
    let resource = application_resource(&resource);
    Some(match mode {
        None => application_lock_mode(&resource, lasts).map(|mode| Value::Text(mode.to_owned())),
        Some(mode) => match application_text(Some(mode)).and_then(|text| Mode::named(&text)) {
            None => Err(application_lock_error(
                1225,
                format!("An invalid application lock mode was passed to {shown}."),
            )),
            Some(mode) => {
                application_lock_free(&resource, mode).map(|free| Value::Integer(i32::from(free)))
            }
        },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Wait,
    Try,
    Unlock,
}

#[derive(Debug)]
struct Hold {
    owner: u64,
    mode: Mode,
    session_count: u32,
    transaction_count: u32,
}

impl Hold {
    fn is_empty(&self) -> bool {
        self.session_count == 0 && self.transaction_count == 0
    }
}

#[derive(Default)]
struct Registry {
    held: Mutex<HashMap<LockName, Vec<Hold>>>,
    application_waits: Mutex<HashMap<u64, (LockName, Mode, u64)>>,
    waiting_since: Mutex<HashMap<u64, i64>>,
    pids: Mutex<HashMap<u64, i32>>,
    deadlocks: AtomicU64,
    released: Condvar,
}

/// What a lock is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Locked {
    Single(i64),
    Pair(i32, i32),
    Application,
    /// The row stored under this key.
    Row(Vec<u8>),
    /// The rows from this key on that a serializable transaction read.
    Range(Vec<u8>),
}

/// One lock a session holds or waits for, as `pg_locks` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListedLock {
    pub(crate) locked: Locked,
    pub(crate) owner: u64,
    pub(crate) pid: i32,
    pub(crate) mode: &'static str,
    pub(crate) granted: bool,
    pub(crate) waits_since: Option<i64>,
}

fn own_process() -> i32 {
    i32::try_from(std::process::id()).unwrap_or(i32::MAX)
}

fn pids() -> MutexGuard<'static, HashMap<u64, i32>> {
    registry().pids.lock().unwrap_or_else(PoisonError::into_inner)
}

fn waiting_since() -> MutexGuard<'static, HashMap<u64, i64>> {
    registry().waiting_since.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every lock held or waited for over the store `database`, in the order of their owners.
pub(crate) fn listed(database: usize) -> Vec<ListedLock> {
    let shown = |name: &LockName, owner: u64, mode: Mode, waits: bool| ListedLock {
        locked: match &name.key {
            Key::Single(key) => Locked::Single(*key),
            Key::Pair(first, second) => Locked::Pair(*first, *second),
            Key::Application(_) => Locked::Application,
            Key::Row(key) => Locked::Row(key.clone()),
            Key::Range(start, _) => Locked::Range(start.clone()),
        },
        owner,
        pid: own_process(),
        mode: match (&name.key, mode) {
            (Key::Range(..), _) => "SIReadLock",
            (_, Mode::Exclusive) => "ExclusiveLock",
            (_, Mode::Shared) => "ShareLock",
            (_, Mode::Update) => "ShareUpdateExclusiveLock",
            (_, Mode::IntentShared) => "RowShareLock",
            (_, Mode::IntentExclusive) => "RowExclusiveLock",
        },
        granted: !waits,
        waits_since: None,
    };
    let mut found: Vec<ListedLock> = held()
        .iter()
        .filter(|(name, _)| name.database == database)
        .flat_map(|(name, holds)| holds.iter().map(move |hold| shown(name, hold.owner, hold.mode, false)))
        .collect();
    found.extend(
        application_waits()
            .iter()
            .filter(|(_, (name, ..))| name.database == database)
            .map(|(owner, (name, mode, _))| shown(name, *owner, *mode, true)),
    );
    let pids = pids().clone();
    let since = waiting_since().clone();
    for lock in &mut found {
        if let Some(pid) = pids.get(&lock.owner) {
            lock.pid = *pid;
        }
        if !lock.granted {
            lock.waits_since = since.get(&lock.owner).copied();
        }
    }
    found.sort_by_key(|lock| (lock.owner, !lock.granted));
    found
}

/// What the session known as `pid` waits for, as `pg_stat_activity.wait_event` names it;
/// `None` when it waits for no lock.
pub(crate) fn wait_of(pid: i32) -> Option<&'static str> {
    let owners: Vec<u64> = pids().iter().filter(|(_, own)| **own == pid).map(|(owner, _)| *owner).collect();
    let waits = application_waits();
    owners.iter().find_map(|owner| waits.get(owner)).map(|(name, ..)| match &name.key {
        Key::Single(_) | Key::Pair(..) => "advisory",
        Key::Application(_) => "userlock",
        Key::Row(_) | Key::Range(..) => "tuple",
    })
}

/// How many waits ended because they could never have been granted.
pub(crate) fn deadlocks() -> u64 {
    registry().deadlocks.load(Ordering::Relaxed)
}

fn application_waits() -> MutexGuard<'static, HashMap<u64, (LockName, Mode, u64)>> {
    registry()
        .application_waits
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn blockers(
    held: &HashMap<LockName, Vec<Hold>>,
    name: &LockName,
    owner: u64,
    mode: Mode,
) -> Vec<u64> {
    let mut found: Vec<u64> = held.get(name).map_or_else(Vec::new, |holds| {
        holds
            .iter()
            .filter(|hold| hold.owner != owner && !hold.mode.admits(mode))
            .map(|hold| hold.owner)
            .collect()
    });
    found.extend(range_holders(held, name, owner, mode));
    found
}

fn range_holders(
    held: &HashMap<LockName, Vec<Hold>>,
    name: &LockName,
    owner: u64,
    mode: Mode,
) -> Vec<u64> {
    let Key::Row(row) = &name.key else {
        return Vec::new();
    };
    if mode != Mode::Exclusive {
        return Vec::new();
    }
    held.iter()
        .filter(|(other, _)| other.database == name.database)
        .filter(|(other, _)| match &other.key {
            Key::Range(start, end) => {
                row.as_slice() >= start.as_slice() && (end.is_empty() || row.as_slice() < end.as_slice())
            }
            _ => false,
        })
        .flat_map(|(_, holds)| holds.iter().map(|hold| hold.owner))
        .filter(|holder| *holder != owner)
        .collect()
}

fn cycle_through(
    held: &HashMap<LockName, Vec<Hold>>,
    waits: &HashMap<u64, (LockName, Mode, u64)>,
    owner: u64,
) -> Option<Vec<u64>> {
    let (name, mode, _) = waits.get(&owner)?;
    let mut path = vec![owner];
    let mut pending = vec![blockers(held, name, owner, *mode)];
    let mut visited = vec![owner];
    while let Some(choices) = pending.last_mut() {
        let Some(next) = choices.pop() else {
            pending.pop();
            path.pop();
            continue;
        };
        if next == owner {
            return Some(path);
        }
        if visited.contains(&next) {
            continue;
        }
        visited.push(next);
        let further = waits
            .get(&next)
            .map_or_else(Vec::new, |(name, mode, _)| blockers(held, name, next, *mode));
        path.push(next);
        pending.push(further);
    }
    None
}

fn is_the_victim(
    held: &HashMap<LockName, Vec<Hold>>,
    waits: &HashMap<u64, (LockName, Mode, u64)>,
    owner: u64,
) -> bool {
    let ticket = |member: &u64| waits.get(member).map_or(0, |(_, _, ticket)| *ticket);
    cycle_through(held, waits, owner).is_some_and(|members| {
        members.iter().max_by_key(|member| ticket(member)) == Some(&owner)
    })
}

struct ApplicationWait {
    owner: u64,
}

impl ApplicationWait {
    fn start(owner: u64, name: LockName, mode: Mode) -> Self {
        static TICKETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let ticket = TICKETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        application_waits().insert(owner, (name, mode, ticket));
        waiting_since().insert(owner, crate::datetime::system_now());
        Self { owner }
    }

    fn is_deadlocked(&self, held: &HashMap<LockName, Vec<Hold>>) -> bool {
        let deadlocked = is_the_victim(held, &application_waits(), self.owner);
        if deadlocked {
            registry().deadlocks.fetch_add(1, Ordering::Relaxed);
        }
        deadlocked
    }
}

impl Drop for ApplicationWait {
    fn drop(&mut self) {
        application_waits().remove(&self.owner);
        waiting_since().remove(&self.owner);
    }
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

fn held() -> MutexGuard<'static, HashMap<LockName, Vec<Hold>>> {
    registry()
        .held
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The advisory locks of one session, as PostgreSQL's `pg_advisory_lock` family takes them:
/// held in a table shared by every session over the same store, released when the session
/// ends (session-level locks), when its transaction ends (transaction-level locks), or on
/// request.
#[derive(Debug)]
pub(crate) struct AdvisoryLocks {
    database: usize,
    owner: u64,
}

impl AdvisoryLocks {
    pub(crate) fn new(database: usize) -> Self {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        Self {
            database,
            owner: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub(crate) fn database(&self) -> usize {
        self.database
    }

    /// The process id clients know the session by, which `pg_locks` shows.
    pub(crate) fn set_pid(&self, pid: i32) {
        pids().insert(self.owner, pid);
    }

    pub(crate) fn holds_session_locks(&self) -> bool {
        !self.session_lock_names().is_empty()
    }

    pub(crate) fn release_transaction_locks(&self) {
        release(self.database, self.owner, |hold| hold.transaction_count = 0);
    }

    pub(crate) fn session_lock_names(&self) -> Vec<String> {
        let mut names: Vec<String> = held()
            .iter()
            .filter(|(name, holds)| {
                name.database == self.database
                    && holds
                        .iter()
                        .any(|hold| hold.owner == self.owner && hold.session_count > 0)
            })
            .map(|(name, _)| name.key.shown())
            .collect();
        names.sort();
        names
    }

    fn release_everything(&self) {
        release(self.database, self.owner, |hold| {
            hold.session_count = 0;
            hold.transaction_count = 0;
        });
    }
}

impl Drop for AdvisoryLocks {
    fn drop(&mut self) {
        self.release_everything();
        pids().remove(&self.owner);
    }
}

fn release(database: usize, owner: u64, forget: impl Fn(&mut Hold)) {
    let mut held = held();
    let mut changed = false;
    held.retain(|name, holds| {
        if name.database != database {
            return true;
        }
        for hold in holds.iter_mut().filter(|hold| hold.owner == owner) {
            forget(hold);
            changed = true;
        }
        holds.retain(|hold| !hold.is_empty());
        !holds.is_empty()
    });
    drop(held);
    if changed {
        registry().released.notify_all();
    }
}

#[derive(Debug, Clone, Copy)]
struct ActiveOwner {
    database: usize,
    owner: u64,
    statement_scoped: bool,
}

thread_local! {
    static ACTIVE: RefCell<Option<ActiveOwner>> = const { RefCell::new(None) };
}

pub(crate) struct EnteredLocks {
    entered: ActiveOwner,
    previous: Option<ActiveOwner>,
}

impl Drop for EnteredLocks {
    fn drop(&mut self) {
        if self.entered.statement_scoped {
            release(self.entered.database, self.entered.owner, |hold| {
                hold.transaction_count = 0;
            });
        }
        let previous = self.previous.take();
        ACTIVE.with(|active| *active.borrow_mut() = previous);
    }
}

/// Makes `locks` the owner of the advisory locks the statement about to run takes. Outside a
/// transaction, the transaction-level locks it takes are released when the returned guard
/// drops, at the statement's end, as PostgreSQL releases them when its implicit transaction
/// commits.
pub(crate) fn enter(locks: &AdvisoryLocks, in_transaction: bool) -> EnteredLocks {
    let entered = ActiveOwner {
        database: locks.database,
        owner: locks.owner,
        statement_scoped: !in_transaction,
    };
    let previous = ACTIVE.with(|active| active.borrow_mut().replace(entered));
    EnteredLocks { entered, previous }
}

pub(crate) fn release_active_transaction_locks() {
    if let Some(active) = ACTIVE.with(|active| *active.borrow()) {
        release(active.database, active.owner, |hold| {
            hold.transaction_count = 0;
        });
    }
}

fn active() -> SqlResult<ActiveOwner> {
    ACTIVE.with(|active| *active.borrow()).ok_or_else(|| {
        SqlError::new(
            SqlState::INTERNAL_ERROR,
            "advisory locks are taken only by a session's statements",
        )
    })
}

fn key_of(values: &[Value]) -> Option<Option<Key>> {
    match values {
        [single] if single.is_null() => Some(None),
        [single] => Some(Some(Key::Single(single.as_integer()?))),
        [first, second] if first.is_null() || second.is_null() => Some(None),
        [first, second] => Some(Some(Key::Pair(
            i32::try_from(first.as_integer()?).ok()?,
            i32::try_from(second.as_integer()?).ok()?,
        ))),
        _ => None,
    }
}

fn request_of(name: &str) -> Option<(Request, Mode, Lasts)> {
    Some(match name {
        "pg_advisory_lock" => (Request::Wait, Mode::Exclusive, Lasts::Session),
        "pg_advisory_lock_shared" => (Request::Wait, Mode::Shared, Lasts::Session),
        "pg_try_advisory_lock" => (Request::Try, Mode::Exclusive, Lasts::Session),
        "pg_try_advisory_lock_shared" => (Request::Try, Mode::Shared, Lasts::Session),
        "pg_advisory_xact_lock" => (Request::Wait, Mode::Exclusive, Lasts::Transaction),
        "pg_advisory_xact_lock_shared" => (Request::Wait, Mode::Shared, Lasts::Transaction),
        "pg_try_advisory_xact_lock" => (Request::Try, Mode::Exclusive, Lasts::Transaction),
        "pg_try_advisory_xact_lock_shared" => (Request::Try, Mode::Shared, Lasts::Transaction),
        "pg_advisory_unlock" => (Request::Unlock, Mode::Exclusive, Lasts::Session),
        "pg_advisory_unlock_shared" => (Request::Unlock, Mode::Shared, Lasts::Session),
        _ => return None,
    })
}

/// The type a function of the `pg_advisory_lock` family returns: `boolean` for the `try` and
/// `unlock` forms, and `void` (an empty value) for the ones that wait and for
/// `pg_advisory_unlock_all`.
pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    if name == "pg_advisory_unlock_all" {
        return Some(SqlType::VOID);
    }
    let (request, _, _) = request_of(name)?;
    Some(match request {
        Request::Wait => SqlType::VOID,
        Request::Try | Request::Unlock => SqlType::Boolean,
    })
}

/// The argument types of a function of the `pg_advisory_lock` family with `count` arguments:
/// one `bigint`, or two `integer`s.
pub(crate) fn argument_types(name: &str, count: usize) -> Option<&'static [Option<SqlType>]> {
    const SINGLE: [Option<SqlType>; 1] = [Some(SqlType::BigInt)];
    const PAIR: [Option<SqlType>; 2] = [Some(SqlType::Integer), Some(SqlType::Integer)];
    request_of(name)?;
    match count {
        1 => Some(&SINGLE),
        2 => Some(&PAIR),
        _ => None,
    }
}

/// Runs `name` when it is one of PostgreSQL's advisory lock functions, or `None`.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if name == "pg_advisory_unlock_all" {
        if !values.is_empty() {
            return None;
        }
        return Some(active().map(|owner| {
            release(owner.database, owner.owner, |hold| hold.session_count = 0);
            Value::Text(String::new())
        }));
    }
    let (request, mode, lasts) = request_of(name)?;
    let key = key_of(values)?;
    let Some(key) = key else {
        return Some(Ok(Value::Null));
    };
    Some(active().and_then(|owner| {
        let name = LockName {
            database: owner.database,
            key,
        };
        match request {
            Request::Wait => {
                wait(name, owner.owner, mode, lasts).map(|()| Value::Text(String::new()))
            }
            Request::Try => Ok(Value::Boolean(take(
                &mut held(),
                name,
                owner.owner,
                mode,
                lasts,
            ))),
            Request::Unlock => Ok(Value::Boolean(unlock(name, owner.owner, mode))),
        }
    }))
}

fn conflicts(holds: &[Hold], owner: u64, mode: Mode) -> bool {
    holds
        .iter()
        .any(|hold| hold.owner != owner && !hold.mode.admits(mode))
}

fn take(
    held: &mut HashMap<LockName, Vec<Hold>>,
    name: LockName,
    owner: u64,
    mode: Mode,
    lasts: Lasts,
) -> bool {
    if !range_holders(held, &name, owner, mode).is_empty() {
        return false;
    }
    let holds = held.entry(name.clone()).or_default();
    if conflicts(holds, owner, mode) {
        if holds.is_empty() {
            held.remove(&name);
        }
        return false;
    }
    let position = match holds
        .iter()
        .position(|hold| hold.owner == owner && hold.mode == mode)
    {
        Some(position) => position,
        None => {
            holds.push(Hold {
                owner,
                mode,
                session_count: 0,
                transaction_count: 0,
            });
            holds.len() - 1
        }
    };
    let hold = &mut holds[position];
    match lasts {
        Lasts::Session => hold.session_count = hold.session_count.saturating_add(1),
        Lasts::Transaction => hold.transaction_count = hold.transaction_count.saturating_add(1),
    }
    true
}

fn wait(name: LockName, owner: u64, mode: Mode, lasts: Lasts) -> SqlResult<()> {
    let mut held = held();
    if take(&mut held, name.clone(), owner, mode, lasts) {
        return Ok(());
    }
    let waiting = ApplicationWait::start(owner, name.clone(), mode);
    loop {
        if waiting.is_deadlocked(&held) {
            return Err(deadlock(&name));
        }
        held = registry()
            .released
            .wait_timeout(held, WAIT_SLICE)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        crate::cancel::check()?;
        if take(&mut held, name.clone(), owner, mode, lasts) {
            return Ok(());
        }
    }
}

fn deadlock(name: &LockName) -> SqlError {
    SqlError::new(SqlState::DEADLOCK_DETECTED, "deadlock detected")
        .with_detail(format!(
            "This transaction waited for a {} held by a transaction that waits, directly or through others, for a lock this one holds.",
            name.key.shown()
        ))
        .with_hint("See server log for query details.")
        .with_vendor_code(1213)
}

/// Marks the keys from `start` (inclusive) to `end` (exclusive; empty for no end) as read by
/// the active session's serializable transaction until it ends (D1128): a transaction beside it
/// that writes a row there waits for it to end, as a predicate lock makes it wait, instead of
/// one of them failing at commit. Taking it never waits.
pub(crate) fn lock_range(start: &[u8], end: &[u8]) {
    let Ok(owner) = active() else {
        return;
    };
    let name = LockName {
        database: owner.database,
        key: Key::Range(start.to_vec(), end.to_vec()),
    };
    take(&mut held(), name, owner.owner, Mode::Shared, Lasts::Transaction);
}

/// What a row lock request does when another transaction holds the row (D1126).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowWait {
    Wait,
    NoWait,
    SkipLocked,
}

/// Locks the row stored under `key` for the active session's transaction until it ends, for
/// `FOR UPDATE` (`exclusive`), `FOR SHARE` and writes in transactions that run beside others
/// (D1126). Waiting detects deadlocks with every other wait, advisory and application locks
/// included, and fails the waiter that closed the cycle with `40P01`. `NoWait` fails with
/// `55P03` at once, and `SkipLocked` answers `false` instead of waiting. Outside a statement
/// of a session, which has no transaction to hold the lock, it locks nothing and answers `true`.
pub(crate) fn lock_row(key: &[u8], exclusive: bool, wait_for: RowWait) -> SqlResult<bool> {
    let Ok(owner) = active() else {
        return Ok(true);
    };
    let name = LockName {
        database: owner.database,
        key: Key::Row(key.to_vec()),
    };
    let mode = if exclusive { Mode::Exclusive } else { Mode::Shared };
    match wait_for {
        RowWait::Wait => wait(name, owner.owner, mode, Lasts::Transaction).map(|()| true),
        RowWait::SkipLocked => Ok(take(&mut held(), name, owner.owner, mode, Lasts::Transaction)),
        RowWait::NoWait => {
            if take(&mut held(), name, owner.owner, mode, Lasts::Transaction) {
                Ok(true)
            } else {
                Err(SqlError::new(
                    SqlState::LOCK_NOT_AVAILABLE,
                    "could not obtain lock on row in relation",
                )
                .with_vendor_code(3572)
                .with_oracle_code(54))
            }
        }
    }
}

fn unlock(name: LockName, owner: u64, mode: Mode) -> bool {
    let mut held = held();
    let Some(holds) = held.get_mut(&name) else {
        return false;
    };
    let Some(hold) = holds
        .iter_mut()
        .find(|hold| hold.owner == owner && hold.mode == mode && hold.session_count > 0)
    else {
        return false;
    };
    hold.session_count -= 1;
    holds.retain(|hold| !hold.is_empty());
    if holds.is_empty() {
        held.remove(&name);
    }
    drop(held);
    registry().released.notify_all();
    true
}

/// What asking for an application lock came to, as `sp_getapplock` returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplicationLockGrant {
    /// Granted at once (status 0).
    AtOnce,
    /// Granted after waiting for other sessions to release it (status 1).
    AfterWaiting,
    /// Not granted before the time-out (status -1).
    TimedOut,
    /// Not granted because waiting for it would never end: a session this one waits for
    /// waits, directly or through others, for an application lock this one holds (status -3).
    DeadlockVictim,
}

impl ApplicationLockGrant {
    /// The status `sp_getapplock` returns for it.
    pub(crate) fn status(self) -> i32 {
        match self {
            Self::AtOnce => 0,
            Self::AfterWaiting => 1,
            Self::TimedOut => -1,
            Self::DeadlockVictim => -3,
        }
    }
}

fn application_name(database: usize, resource: &str) -> LockName {
    LockName {
        database,
        key: Key::Application(resource.to_owned()),
    }
}

/// Takes the application lock `resource` of the active session in `mode`, as SQL Server's
/// `sp_getapplock` does: waiting for other sessions to release it for at most `timeout`, or
/// for as long as it takes when `timeout` is `None` or too long to have a deadline. Resource
/// names compare byte for byte.
pub(crate) fn take_application_lock(
    resource: &str,
    mode: Mode,
    lasts: Lasts,
    timeout: Option<Duration>,
) -> SqlResult<ApplicationLockGrant> {
    let owner = active()?;
    let name = application_name(owner.database, resource);
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let mut held = held();
    if take(&mut held, name.clone(), owner.owner, mode, lasts) {
        return Ok(ApplicationLockGrant::AtOnce);
    }
    if timeout.is_some_and(|timeout| timeout.is_zero()) {
        return Ok(ApplicationLockGrant::TimedOut);
    }
    let waiting = ApplicationWait::start(owner.owner, name.clone(), mode);
    loop {
        if waiting.is_deadlocked(&held) {
            return Ok(ApplicationLockGrant::DeadlockVictim);
        }
        let slice = match deadline {
            None => WAIT_SLICE,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(ApplicationLockGrant::TimedOut);
                }
                left.min(WAIT_SLICE)
            }
        };
        held = registry()
            .released
            .wait_timeout(held, slice)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        crate::cancel::check()?;
        if take(&mut held, name.clone(), owner.owner, mode, lasts) {
            return Ok(ApplicationLockGrant::AfterWaiting);
        }
    }
}

/// Releases one hold of the application lock `resource` the active session took for
/// `lasts`, as `sp_releaseapplock` does; `false` when it holds none.
pub(crate) fn release_application_lock(resource: &str, lasts: Lasts) -> SqlResult<bool> {
    let owner = active()?;
    let name = application_name(owner.database, resource);
    let mut held = held();
    let Some(holds) = held.get_mut(&name) else {
        return Ok(false);
    };
    let Some(hold) = holds.iter_mut().find(|hold| {
        hold.owner == owner.owner
            && match lasts {
                Lasts::Session => hold.session_count > 0,
                Lasts::Transaction => hold.transaction_count > 0,
            }
    }) else {
        return Ok(false);
    };
    match lasts {
        Lasts::Session => hold.session_count -= 1,
        Lasts::Transaction => hold.transaction_count -= 1,
    }
    holds.retain(|hold| !hold.is_empty());
    if holds.is_empty() {
        held.remove(&name);
    }
    drop(held);
    registry().released.notify_all();
    Ok(true)
}

/// The session holding the application lock `resource`, `None` when no session holds it.
pub(crate) fn application_lock_holder(resource: &str) -> SqlResult<Option<u64>> {
    let owner = active()?;
    let held = held();
    Ok(held
        .get(&application_name(owner.database, resource))
        .and_then(|holds| holds.iter().find(|hold| !hold.is_empty()))
        .map(|hold| hold.owner))
}

/// The active session's number, as the application locks know it.
pub(crate) fn active_owner() -> SqlResult<u64> {
    active().map(|owner| owner.owner)
}

/// Releases every session-long hold the active session has on an application lock whose
/// resource starts with `prefix`; the number of holds released.
pub(crate) fn release_application_locks_starting(prefix: &str) -> SqlResult<i64> {
    let owner = active()?;
    let mut held = held();
    let mut released: i64 = 0;
    for (name, holds) in held.iter_mut() {
        let matches = name.database == owner.database
            && matches!(&name.key, Key::Application(resource) if resource.starts_with(prefix));
        if !matches {
            continue;
        }
        for hold in holds.iter_mut().filter(|hold| hold.owner == owner.owner) {
            released += i64::from(hold.session_count);
            hold.session_count = 0;
        }
        holds.retain(|hold| !hold.is_empty());
    }
    held.retain(|_, holds| !holds.is_empty());
    drop(held);
    registry().released.notify_all();
    Ok(released)
}

/// The mode in which the active session holds the application lock `resource` for `lasts`,
/// as SQL Server's `APPLOCK_MODE` names it: `NoLock` when it holds none.
pub(crate) fn application_lock_mode(resource: &str, lasts: Lasts) -> SqlResult<&'static str> {
    let owner = active()?;
    let held = held();
    let modes: Vec<Mode> = held
        .get(&application_name(owner.database, resource))
        .map(|holds| {
            holds
                .iter()
                .filter(|hold| {
                    hold.owner == owner.owner
                        && match lasts {
                            Lasts::Session => hold.session_count > 0,
                            Lasts::Transaction => hold.transaction_count > 0,
                        }
                })
                .map(|hold| hold.mode)
                .collect()
        })
        .unwrap_or_default();
    let has = |mode: Mode| modes.contains(&mode);
    Ok(if has(Mode::Exclusive) {
        "Exclusive"
    } else if has(Mode::Update) && has(Mode::IntentExclusive) {
        "UpdateIntentExclusive"
    } else if has(Mode::Shared) && has(Mode::IntentExclusive) {
        "SharedIntentExclusive"
    } else if has(Mode::Update) {
        "Update"
    } else if has(Mode::IntentExclusive) {
        "IntentExclusive"
    } else if has(Mode::Shared) {
        "Shared"
    } else if has(Mode::IntentShared) {
        "IntentShared"
    } else {
        "NoLock"
    })
}

/// Whether the active session could take the application lock `resource` in `mode` now
/// without waiting, as SQL Server's `APPLOCK_TEST` answers it.
pub(crate) fn application_lock_free(resource: &str, mode: Mode) -> SqlResult<bool> {
    let owner = active()?;
    let held = held();
    Ok(held
        .get(&application_name(owner.database, resource))
        .is_none_or(|holds| !conflicts(holds, owner.owner, mode)))
}

#[cfg(test)]
mod tests {
    use super::{AdvisoryLocks, enter, function, release_active_transaction_locks};
    use crate::types::Value;
    use std::time::Duration;

    fn call(name: &str, values: &[Value]) -> Value {
        function(name, values).unwrap().unwrap()
    }

    #[test]
    fn a_session_lock_excludes_other_sessions_until_it_is_unlocked() {
        let first = AdvisoryLocks::new(1);
        let second = AdvisoryLocks::new(1);
        let key = [Value::BigInt(77_433_833_903_597)];
        {
            let _entered = enter(&first, false);
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
        }
        {
            let _entered = enter(&second, false);
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(false));
            assert_eq!(
                call("pg_try_advisory_lock_shared", &key),
                Value::Boolean(false)
            );
            assert_eq!(call("pg_advisory_unlock", &key), Value::Boolean(false));
        }
        {
            let _entered = enter(&first, false);
            assert_eq!(call("pg_advisory_unlock", &key), Value::Boolean(true));
        }
        {
            let _entered = enter(&second, false);
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(false));
        }
        {
            let _entered = enter(&first, false);
            assert_eq!(call("pg_advisory_unlock", &key), Value::Boolean(true));
            assert_eq!(call("pg_advisory_unlock", &key), Value::Boolean(false));
        }
        let _entered = enter(&second, false);
        assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
    }

    #[test]
    fn a_procedures_commit_releases_the_transaction_locks_and_keeps_the_session_locks() {
        let first = AdvisoryLocks::new(3);
        let second = AdvisoryLocks::new(3);
        let transaction_key = [Value::Integer(31)];
        let session_key = [Value::Integer(32)];
        {
            let _entered = enter(&first, true);
            assert_eq!(
                call("pg_try_advisory_xact_lock", &transaction_key),
                Value::Boolean(true)
            );
            assert_eq!(
                call("pg_try_advisory_lock", &session_key),
                Value::Boolean(true)
            );
            release_active_transaction_locks();
        }
        {
            let _entered = enter(&second, true);
            assert_eq!(
                call("pg_try_advisory_xact_lock", &transaction_key),
                Value::Boolean(true)
            );
            assert_eq!(
                call("pg_try_advisory_lock", &session_key),
                Value::Boolean(false)
            );
        }
        second.release_transaction_locks();
        let _entered = enter(&first, false);
        assert_eq!(
            call("pg_advisory_unlock", &session_key),
            Value::Boolean(true)
        );
    }

    #[test]
    fn a_session_names_only_its_own_session_locks() {
        let first = AdvisoryLocks::new(41);
        let second = AdvisoryLocks::new(41);
        {
            let _entered = enter(&first, true);
            call("pg_advisory_lock", &[Value::Integer(9)]);
            call("pg_advisory_lock", &[Value::Integer(1), Value::Integer(2)]);
            call("pg_try_advisory_xact_lock", &[Value::Integer(5)]);
        }
        {
            let _entered = enter(&second, false);
            call("pg_advisory_lock", &[Value::Integer(7)]);
        }
        assert_eq!(
            first.session_lock_names(),
            ["advisory lock (1, 2)", "advisory lock 9"]
        );
        assert_eq!(second.session_lock_names(), ["advisory lock 7"]);
        first.release_transaction_locks();
        drop(first);
        assert_eq!(second.session_lock_names(), ["advisory lock 7"]);
    }

    #[test]
    fn shared_locks_admit_each_other_and_exclude_an_exclusive_one() {
        let first = AdvisoryLocks::new(2);
        let second = AdvisoryLocks::new(2);
        let key = [Value::Integer(1), Value::Integer(2)];
        {
            let _entered = enter(&first, false);
            assert_eq!(
                call("pg_try_advisory_lock_shared", &key),
                Value::Boolean(true)
            );
        }
        {
            let _entered = enter(&second, false);
            assert_eq!(
                call("pg_try_advisory_lock_shared", &key),
                Value::Boolean(true)
            );
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(false));
            assert_eq!(
                call("pg_advisory_unlock_all", &[]),
                Value::Text(String::new())
            );
        }
        let _entered = enter(&first, false);
        assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
    }

    #[test]
    fn transaction_locks_end_with_the_statement_outside_a_transaction() {
        let first = AdvisoryLocks::new(3);
        let second = AdvisoryLocks::new(3);
        let key = [Value::BigInt(5)];
        {
            let _entered = enter(&first, false);
            assert_eq!(
                call("pg_try_advisory_xact_lock", &key),
                Value::Boolean(true)
            );
        }
        {
            let _entered = enter(&second, true);
            assert_eq!(
                call("pg_try_advisory_xact_lock", &key),
                Value::Boolean(true)
            );
        }
        {
            let _entered = enter(&first, false);
            assert_eq!(
                call("pg_try_advisory_xact_lock", &key),
                Value::Boolean(false)
            );
        }
        second.release_transaction_locks();
        let _entered = enter(&first, false);
        assert_eq!(
            call("pg_try_advisory_xact_lock", &key),
            Value::Boolean(true)
        );
    }

    #[test]
    fn locks_of_other_databases_and_ended_sessions_do_not_conflict() {
        let key = [Value::BigInt(9)];
        let elsewhere = AdvisoryLocks::new(4);
        let here = AdvisoryLocks::new(5);
        {
            let _entered = enter(&elsewhere, false);
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
        }
        {
            let _entered = enter(&here, false);
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
        }
        drop(here);
        let later = AdvisoryLocks::new(5);
        let _entered = enter(&later, false);
        assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
        assert_eq!(call("pg_try_advisory_lock", &[Value::Null]), Value::Null);
        assert!(function("pg_try_advisory_lock", &[]).is_none());
    }

    #[test]
    fn a_waiting_lock_is_granted_when_the_holder_releases_it() {
        let holder = AdvisoryLocks::new(6);
        let key = [Value::BigInt(1)];
        {
            let _entered = enter(&holder, false);
            assert_eq!(call("pg_try_advisory_lock", &key), Value::Boolean(true));
        }
        let waiter = std::thread::spawn(move || {
            let waiting = AdvisoryLocks::new(6);
            let _entered = enter(&waiting, false);
            call("pg_advisory_lock", &[Value::BigInt(1)])
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        drop(holder);
        assert_eq!(waiter.join().unwrap(), Value::Text(String::new()));
    }

    #[test]
    fn a_write_into_a_range_another_transaction_read_waits_for_it() {
        use super::{RowWait, lock_range, lock_row};
        let reader = AdvisoryLocks::new(9_293);
        {
            let _entered = enter(&reader, true);
            lock_range(b"r1", b"r9");
        }
        let writer = AdvisoryLocks::new(9_293);
        let entered = enter(&writer, true);
        assert_eq!(
            lock_row(b"r5", true, RowWait::NoWait).unwrap_err().state().code(),
            "55P03"
        );
        assert!(!lock_row(b"r5", true, RowWait::SkipLocked).unwrap());
        assert!(lock_row(b"r9", true, RowWait::NoWait).unwrap());
        assert!(lock_row(b"r5", false, RowWait::NoWait).unwrap());
        reader.release_transaction_locks();
        assert!(lock_row(b"r6", true, RowWait::NoWait).unwrap());
        writer.release_transaction_locks();
        drop(entered);
    }

    #[test]
    fn a_row_lock_wait_closing_a_cycle_with_an_advisory_lock_fails_with_40p01() {
        use super::{RowWait, application_waits, lock_row};
        let mine = AdvisoryLocks::new(9_292);
        let entered = enter(&mine, true);
        assert_eq!(call("pg_advisory_xact_lock", &[Value::BigInt(7)]), Value::Text(String::new()));
        let (holding, held) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let locks = AdvisoryLocks::new(9_292);
            let _entered = enter(&locks, true);
            assert!(lock_row(b"row-1", true, RowWait::Wait).unwrap());
            holding.send(locks.owner).unwrap();
            function("pg_advisory_xact_lock", &[Value::BigInt(7)]).unwrap().is_ok()
        });
        let other_owner = held.recv().unwrap();
        let deadline = eggdb_platform_core::time::Instant::now() + Duration::from_secs(10);
        while !application_waits().contains_key(&other_owner) {
            assert!(eggdb_platform_core::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let error = lock_row(b"row-1", false, RowWait::Wait).unwrap_err();
        assert_eq!(error.state().code(), "40P01");
        assert_eq!(
            lock_row(b"row-1", true, RowWait::NoWait).unwrap_err().state().code(),
            "55P03"
        );
        assert!(!lock_row(b"row-1", true, RowWait::SkipLocked).unwrap());
        mine.release_transaction_locks();
        assert!(other.join().unwrap());
        drop(entered);
    }

    #[test]
    fn an_application_lock_wait_that_closes_a_cycle_is_the_deadlock_victim() {
        use super::{
            ApplicationLockGrant, Lasts, Mode, application_waits, release_application_lock,
            take_application_lock,
        };
        let second = AdvisoryLocks::new(9_291);
        let entered = enter(&second, false);
        assert_eq!(
            take_application_lock("b", Mode::Exclusive, Lasts::Session, None).unwrap(),
            ApplicationLockGrant::AtOnce
        );
        let (holding, held) = std::sync::mpsc::channel();
        let first = std::thread::spawn(move || {
            let locks = AdvisoryLocks::new(9_291);
            let _entered = enter(&locks, false);
            let taken = take_application_lock("a", Mode::Exclusive, Lasts::Session, None).unwrap();
            holding.send(locks.owner).unwrap();
            let waited = take_application_lock(
                "b",
                Mode::Exclusive,
                Lasts::Session,
                Some(Duration::from_secs(30)),
            )
            .unwrap();
            (taken, waited)
        });
        let first_owner = held.recv().unwrap();
        let deadline = eggdb_platform_core::time::Instant::now() + Duration::from_secs(10);
        while !application_waits().contains_key(&first_owner) {
            assert!(eggdb_platform_core::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            take_application_lock(
                "a",
                Mode::Shared,
                Lasts::Session,
                Some(Duration::from_secs(30))
            )
            .unwrap(),
            ApplicationLockGrant::DeadlockVictim
        );
        assert_eq!(ApplicationLockGrant::DeadlockVictim.status(), -3);
        assert!(release_application_lock("b", Lasts::Session).unwrap());
        assert_eq!(
            first.join().unwrap(),
            (
                ApplicationLockGrant::AtOnce,
                ApplicationLockGrant::AfterWaiting
            )
        );
        assert!(!application_waits().contains_key(&first_owner));
        drop(entered);
    }

    #[test]
    fn a_zero_lock_timeout_times_out_at_once_before_any_deadlock_check() {
        use super::{
            ApplicationLockGrant, Lasts, Mode, application_waits, release_application_lock,
            take_application_lock,
        };
        let second = AdvisoryLocks::new(9_292);
        let entered = enter(&second, false);
        assert_eq!(
            take_application_lock("b", Mode::Exclusive, Lasts::Session, None).unwrap(),
            ApplicationLockGrant::AtOnce
        );
        let (holding, held) = std::sync::mpsc::channel();
        let first = std::thread::spawn(move || {
            let locks = AdvisoryLocks::new(9_292);
            let _entered = enter(&locks, false);
            let taken = take_application_lock("a", Mode::Exclusive, Lasts::Session, None).unwrap();
            holding.send(locks.owner).unwrap();
            let waited = take_application_lock(
                "b",
                Mode::Exclusive,
                Lasts::Session,
                Some(Duration::from_secs(30)),
            )
            .unwrap();
            (taken, waited)
        });
        let first_owner = held.recv().unwrap();
        let deadline = eggdb_platform_core::time::Instant::now() + Duration::from_secs(10);
        while !application_waits().contains_key(&first_owner) {
            assert!(eggdb_platform_core::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let refused =
            take_application_lock("a", Mode::Shared, Lasts::Session, Some(Duration::ZERO)).unwrap();
        assert_eq!(refused, ApplicationLockGrant::TimedOut);
        assert_eq!(refused.status(), -1);
        assert!(!application_waits().contains_key(&second.owner));
        assert!(release_application_lock("b", Lasts::Session).unwrap());
        assert_eq!(
            first.join().unwrap(),
            (
                ApplicationLockGrant::AtOnce,
                ApplicationLockGrant::AfterWaiting
            )
        );
        drop(entered);
    }
}
