//! The sessions the protocol servers of one process serve, for `pg_stat_activity`, MySQL's
//! process list and SQL Server's `sys.dm_exec_sessions`: each connection registers once it
//! has logged in and reports when each statement starts and ends.

use crate::cancel::CancelSignal;
use crate::error::{SqlError, SqlResult, SqlState};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use eggdb_platform_core::time::SystemTime;

const MAX_QUERY_CHARS: usize = 1024;
const MAX_SESSIONS: usize = 65_536;
const POSTGRESQL_EPOCH_UNIX_SECONDS: i64 = 946_684_800;

/// How a session's connection is encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TlsFacts {
    pub(crate) version: String,
    pub(crate) cipher: String,
    pub(crate) bits: i32,
    pub(crate) client_subject: Option<String>,
    pub(crate) client_issuer: Option<String>,
    pub(crate) client_serial: Option<String>,
    pub(crate) client_extensions: Vec<CertificateExtension>,
}

/// One extension of a client's certificate, as `ssl_extension_info()` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CertificateExtension {
    pub(crate) name: String,
    pub(crate) value: String,
    pub(crate) critical: bool,
}

/// How far a session that sends the database's changes is, in log positions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Sender {
    pub(crate) sent: u64,
    pub(crate) written: Option<u64>,
    pub(crate) flushed: Option<u64>,
    pub(crate) applied: Option<u64>,
    /// How long, in microseconds, the last answered position took to be answered.
    pub(crate) lag: Option<i64>,
    pub(crate) replied_at: Option<i64>,
    pub(crate) caught_up: bool,
    /// When the oldest position that has no answer yet was sent, and that position.
    unanswered: Option<(u64, i64)>,
}

/// What the sessions of one database came to, those that ended included.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SessionTotals {
    /// Microseconds connected.
    pub(crate) connected: i64,
    /// Microseconds running statements.
    pub(crate) active: i64,
    /// Microseconds idle inside a transaction.
    pub(crate) idle_in_transaction: i64,
    pub(crate) sessions: u64,
    /// Those `pg_terminate_backend` ended.
    pub(crate) killed: u64,
}

impl SessionTotals {
    fn add(&mut self, session: &SessionActivity, now: i64) {
        let (active, idle) = session.times_until(now);
        self.connected = self.connected.saturating_add(now.saturating_sub(session.backend_start).max(0));
        self.active = self.active.saturating_add(active);
        self.idle_in_transaction = self.idle_in_transaction.saturating_add(idle);
        self.sessions = self.sessions.saturating_add(1);
    }
}

/// What one session is doing.
#[derive(Debug, Clone)]
pub(crate) struct SessionActivity {
    pub(crate) cancel: Option<CancelSignal>,
    pub(crate) terminate: Arc<AtomicBool>,
    pub(crate) pid: i32,
    pub(crate) protocol: &'static str,
    pub(crate) user: String,
    pub(crate) database: String,
    pub(crate) client: String,
    pub(crate) application: String,
    pub(crate) backend_start: i64,
    pub(crate) query_start: Option<i64>,
    pub(crate) state_change: i64,
    pub(crate) state: &'static str,
    pub(crate) query: String,
    pub(crate) transaction_start: Option<i64>,
    pub(crate) tls: Option<TlsFacts>,
    pub(crate) sender: Option<Sender>,
    active: i64,
    idle_in_transaction: i64,
}

impl SessionActivity {
    fn new(connected: &Connected<'_>, terminate: Arc<AtomicBool>, now: i64) -> Self {
        Self {
            cancel: connected.cancel.cloned(),
            terminate,
            pid: connected.pid,
            protocol: connected.protocol,
            user: connected.user.to_owned(),
            database: connected.database.to_owned(),
            client: connected.client.to_owned(),
            application: shortened(connected.application),
            backend_start: now,
            query_start: None,
            state_change: now,
            state: "idle",
            query: String::new(),
            transaction_start: None,
            tls: None,
            sender: None,
            active: 0,
            idle_in_transaction: 0,
        }
    }

    /// The session of a program that has the database in its own process, which runs `query`.
    pub(crate) fn of_embedded(pid: i32, user: &str, database: &str, query: String) -> Self {
        let connected = Connected {
            pid,
            protocol: "postgresql",
            user,
            database,
            client: "",
            application: "",
            cancel: None,
        };
        let started = match crate::pg_catalog::started_at() {
            crate::types::Value::TimestampTz(at) => *at,
            _ => now_micros(),
        };
        let now = crate::datetime::statement_now();
        Self {
            query_start: Some(now),
            state_change: now,
            state: "active",
            query,
            ..Self::new(&connected, Arc::new(AtomicBool::new(false)), started)
        }
    }

    /// The microseconds spent running statements and idle inside transactions, up to `now`.
    fn times_until(&self, now: i64) -> (i64, i64) {
        let since = now.saturating_sub(self.state_change).max(0);
        if self.state == "active" {
            (self.active.saturating_add(since), self.idle_in_transaction)
        } else if self.state == "idle" {
            (self.active, self.idle_in_transaction)
        } else {
            (self.active, self.idle_in_transaction.saturating_add(since))
        }
    }

    fn change_state(&mut self, state: &'static str, now: i64) {
        (self.active, self.idle_in_transaction) = self.times_until(now);
        self.state = state;
        self.state_change = now;
    }
}

#[derive(Default)]
struct Registry {
    sessions: BTreeMap<u64, SessionActivity>,
    ended: HashMap<String, SessionTotals>,
}

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the sessions of `database` came to since the process started.
pub(crate) fn sessions_of(database: &str) -> SessionTotals {
    let now = now_micros();
    let registry = registry();
    let mut totals = registry.ended.get(database).copied().unwrap_or_default();
    for session in registry.sessions.values().filter(|session| session.database == database) {
        totals.add(session, now);
    }
    totals
}

/// `bytes`, a big-endian number, in decimal digits.
fn decimal(bytes: &[u8]) -> String {
    let mut digits = vec![0u32];
    for byte in bytes {
        let mut carry = u32::from(*byte);
        for digit in &mut digits {
            let value = *digit * 256 + carry;
            *digit = value % 10;
            carry = value / 10;
        }
        while carry > 0 {
            digits.push(carry % 10);
            carry /= 10;
        }
    }
    digits.iter().rev().filter_map(|digit| char::from_digit(*digit, 10)).collect()
}

fn tls_facts(session: &eggdb_auth::TlsSession) -> TlsFacts {
    let named = |name: &str| (!name.is_empty()).then(|| name.to_owned());
    let client = session.peer_certificates.first();
    TlsFacts {
        version: if session.cipher_suite.is_tls13() { "TLSv1.3" } else { "TLSv1.2" }.to_owned(),
        cipher: session.cipher_suite.name().to_owned(),
        bits: session.cipher_suite.key_bits(),
        client_subject: client.and_then(|client| named(&client.subject().one_line())),
        client_issuer: client.and_then(|client| named(&client.issuer().one_line())),
        client_serial: client.map(|client| decimal(client.serial_number())),
        client_extensions: client.map_or_else(Vec::new, |client| {
            client
                .described_extensions()
                .into_iter()
                .map(|extension| CertificateExtension {
                    name: extension.name,
                    value: extension.value,
                    critical: extension.critical,
                })
                .collect()
        }),
    }
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Microseconds since 2000-01-01 UTC, as `timestamp with time zone` values hold them.
fn now_micros() -> i64 {
    let since = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_micros())
        .unwrap_or(i64::MAX)
        .saturating_sub(POSTGRESQL_EPOCH_UNIX_SECONDS * 1_000_000)
}

fn shortened(text: &str) -> String {
    text.chars().take(MAX_QUERY_CHARS).collect()
}

/// One registered session; dropping it removes the session from every activity view.
#[derive(Debug)]
pub struct ActivityHandle {
    id: Option<u64>,
    terminate: Option<Arc<AtomicBool>>,
}

/// Who a connection is, as its protocol server knows it after login.
#[derive(Debug, Clone, Copy)]
pub struct Connected<'c> {
    /// The connection's process or session id as its protocol shows it.
    pub pid: i32,
    /// `postgresql`, `mysql` or `tds`.
    pub protocol: &'static str,
    /// The user it logged in as.
    pub user: &'c str,
    /// The database it is attached to.
    pub database: &'c str,
    /// The client's address.
    pub client: &'c str,
    /// The client's application name, if it gave one.
    pub application: &'c str,
    /// What cancels the session's running statement.
    pub cancel: Option<&'c CancelSignal>,
}

/// Registers a session that has just logged in, idle.
pub fn register(connected: Connected<'_>) -> ActivityHandle {
    let mut registry = registry();
    let sessions = &mut registry.sessions;
    if sessions.len() >= MAX_SESSIONS {
        return ActivityHandle {
            id: None,
            terminate: None,
        };
    }
    let id = next_id();
    let now = now_micros();
    let terminate = Arc::new(AtomicBool::new(false));
    sessions.insert(
        id,
        SessionActivity::new(&connected, Arc::clone(&terminate), now),
    );
    ActivityHandle {
        id: Some(id),
        terminate: Some(terminate),
    }
}

/// Cancels the running statement of the sessions with `pid`, or ends them when `terminate`,
/// as `pg_cancel_backend` and `pg_terminate_backend` do: `caller` may signal its own sessions,
/// and a superuser any. Answers whether a session had that pid.
pub(crate) fn signal(pid: i32, terminate: bool, caller: &str, superuser: bool) -> SqlResult<bool> {
    let registry = registry();
    let mut found = false;
    for session in registry.sessions.values().filter(|session| session.pid == pid) {
        if !superuser && session.user != caller {
            return Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                if terminate {
                    "permission denied to terminate process"
                } else {
                    "permission denied to cancel query"
                },
            )
            .with_detail(format!(
                "Only roles with the SUPERUSER attribute may signal sessions of role \"{}\".",
                session.user
            )));
        }
        found = true;
        if terminate {
            session.terminate.store(true, Ordering::Release);
        }
        if let Some(cancel) = &session.cancel {
            cancel.cancel();
        }
    }
    Ok(found)
}

impl ActivityHandle {
    /// The flag `pg_terminate_backend` sets; the connection ends when it sees it.
    pub fn termination(&self) -> Option<Arc<AtomicBool>> {
        self.terminate.clone()
    }

    fn update(&self, change: impl FnOnce(&mut SessionActivity)) {
        let Some(id) = self.id else {
            return;
        };
        if let Some(session) = registry().sessions.get_mut(&id) {
            change(session);
        }
    }

    /// The session starts running `text`.
    pub fn started(&self, text: &str) {
        let now = now_micros();
        self.update(|session| {
            session.change_state("active", now);
            session.query = shortened(text);
            session.query_start = Some(now);
            session.transaction_start.get_or_insert(now);
        });
    }

    /// The session's statement ended; `in_transaction` says whether a transaction is open, and
    /// `failed` whether it has failed and waits for a rollback.
    pub fn finished(&self, in_transaction: bool, failed: bool) {
        let now = now_micros();
        self.update(|session| {
            let state = match (in_transaction, failed) {
                (_, true) => "idle in transaction (aborted)",
                (true, false) => "idle in transaction",
                (false, false) => "idle",
            };
            session.change_state(state, now);
            if !in_transaction && !failed {
                session.transaction_start = None;
            }
        });
    }

    /// The session's connection is encrypted as `session` says, or not at all.
    pub fn secured(&self, session: Option<&eggdb_auth::TlsSession>) {
        let facts = session.map(tls_facts);
        self.update(|session| session.tls = facts);
    }

    /// The session sends the database's changes and has sent them up to the log position
    /// `position`; `caught_up` says whether that is everything there is.
    pub fn sent(&self, position: u64, caught_up: bool) {
        let now = now_micros();
        self.update(|session| {
            let sender = session.sender.get_or_insert_default();
            sender.sent = sender.sent.max(position);
            sender.caught_up = caught_up;
            if sender.applied.unwrap_or(0) < position {
                sender.unanswered.get_or_insert((position, now));
            }
        });
    }

    /// The receiver of the changes says how far it has written, flushed and applied them.
    pub fn replied(&self, written: u64, flushed: u64, applied: u64) {
        let now = now_micros();
        self.update(|session| {
            let sender = session.sender.get_or_insert_default();
            sender.written = Some(written);
            sender.flushed = Some(flushed);
            sender.applied = Some(applied);
            sender.replied_at = Some(now);
            if let Some((position, sent_at)) = sender.unanswered
                && applied >= position
            {
                sender.lag = Some(now.saturating_sub(sent_at).max(0));
                sender.unanswered = (sender.sent > applied).then_some((sender.sent, now));
            }
        });
    }

    /// The session's application name changed.
    pub fn set_application(&self, name: &str) {
        let name = shortened(name);
        self.update(|session| session.application = name);
    }
}

impl Drop for ActivityHandle {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let mut registry = registry();
            if let Some(session) = registry.sessions.remove(&id) {
                let totals = registry.ended.entry(session.database.clone()).or_default();
                totals.add(&session, now_micros());
                totals.killed += u64::from(session.terminate.load(Ordering::Acquire));
            }
        }
    }
}

/// Every registered session, in the order they logged in.
pub(crate) fn sessions() -> Vec<SessionActivity> {
    registry().sessions.values().cloned().collect()
}

/// Seconds since `micros` (as [`SessionActivity`] holds times).
pub(crate) fn seconds_since(micros: i64) -> i64 {
    now_micros().saturating_sub(micros) / 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect(database: &str) -> ActivityHandle {
        register(Connected {
            pid: 71,
            protocol: "postgresql",
            user: "ada",
            database,
            client: "127.0.0.1:5000",
            application: "",
            cancel: None,
        })
    }

    #[test]
    fn an_ended_session_stays_in_its_database_s_totals() {
        let session = connect("activity_totals");
        session.started("SELECT 1");
        session.finished(false, false);
        assert_eq!(sessions_of("activity_totals").sessions, 1);
        session.termination().unwrap().store(true, Ordering::Release);
        drop(session);
        let totals = sessions_of("activity_totals");
        assert_eq!((totals.sessions, totals.killed), (1, 1));
        assert!(totals.connected >= totals.active);
        assert_eq!(sessions_of("no_such_database"), SessionTotals::default());
    }

    #[test]
    fn a_transaction_starts_with_its_first_statement() {
        let session = connect("activity_transaction");
        let shown = || {
            sessions().into_iter().find(|session| session.database == "activity_transaction").unwrap()
        };
        session.started("BEGIN");
        session.finished(true, false);
        let began = shown().transaction_start;
        assert!(began.is_some());
        session.started("SELECT 1");
        session.finished(true, false);
        assert_eq!(shown().transaction_start, began);
        session.finished(false, false);
        assert_eq!(shown().transaction_start, None);
    }

    #[test]
    fn a_sender_shows_how_far_its_receiver_is() {
        let session = connect("activity_sender");
        session.sent(160, false);
        session.sent(320, true);
        session.replied(320, 320, 160);
        let shown = sessions().into_iter().find(|session| session.database == "activity_sender").unwrap();
        let sender = shown.sender.unwrap();
        assert_eq!((sender.sent, sender.applied, sender.caught_up), (320, Some(160), true));
        assert!(sender.lag.is_some_and(|lag| lag >= 0));
    }

    #[test]
    fn a_serial_number_reads_as_decimal_digits() {
        assert_eq!(decimal(&[]), "0");
        assert_eq!(decimal(&[1, 0]), "256");
        assert_eq!(decimal(&[0xFF; 9]), "4722366482869645213695");
    }
}
