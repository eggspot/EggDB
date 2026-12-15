use crate::auth::TdsCredentials;
use crate::connection::{refuse_too_many, serve_connection};
use crate::distributed::{Answer, Resolution, Resolutions, TransactionCoordinator, recovery_of};
use crate::wire::{POLL_INTERVAL, Wire};
use eggdb_platform::connection_limits::{
    LoginSlots, LoginTicket, MAX_LOGINS_IN_PROGRESS, MemoryBudget,
};
use eggdb_platform::local_socket::{LocalListener, LocalStream};
use eggdb_sql::{CancelSignal, DatabaseDirectory, FixedDatabases, KeyValueStore};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
pub use eggdb_listener::{ListenError, listen, listen_on_loopback};
pub(crate) use eggdb_listener::{AuthenticationThrottle, Slot, take_slot};

/// The pipe SQL Server's clients open for a local default instance (`np:\\.\pipe\sql\query`).
pub const SQL_SERVER_DEFAULT_PIPE: &str = r"sql\query";

/// The connections a server serves at once unless told otherwise.
pub const DEFAULT_MAX_CONNECTIONS: usize = 64;
/// How long a client has from connecting to finishing its login, unless told otherwise.
pub const DEFAULT_AUTHENTICATION_TIMEOUT: Duration =
    eggdb_platform::connection_limits::DEFAULT_AUTHENTICATION_TIMEOUT;
/// How long a logged-in connection may wait for its next request before it is closed, unless
/// told otherwise.
pub const DEFAULT_IDLE_TIMEOUT: Duration = eggdb_platform::connection_limits::DEFAULT_IDLE_TIMEOUT;
/// The most connections still logging in at once. When they are all taken, a new connection
/// takes the slot of the oldest that has waited a second or more, which is dropped, so idle
/// sockets cannot lock logins out; when every one is younger, the new connection is refused
/// with SQL Server's error 17809.
pub const MAX_UNAUTHENTICATED_CONNECTIONS: usize = MAX_LOGINS_IN_PROGRESS;
const MAX_REFUSING_THREADS: usize = 8;
pub(crate) const REFUSAL_TIMEOUT: Duration = Duration::from_millis(250);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// What a server serves and to whom.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// The one SQL login that may connect.
    pub user: String,
    /// What checks that login's password.
    pub credentials: TdsCredentials,
    /// The database clients connect to; LOGIN7 and `USE` accept only this name, in any case.
    pub database: String,
    /// The most logged-in connections served at once; more are refused with error 17809.
    /// Logins still in progress do not count here: [`MAX_UNAUTHENTICATED_CONNECTIONS`] caps them.
    pub max_connections: usize,
    /// How long a client has from connecting to finishing its login.
    pub authentication_timeout: Duration,
    /// How long a logged-in connection may wait for its next request before it is closed;
    /// `None` waits for ever.
    pub idle_timeout: Option<Duration>,
    /// The bytes every connection holds together in large messages; a message that would go
    /// past it closes its connection with error 701. Share one budget between the servers of
    /// one process.
    pub memory_budget: std::sync::Arc<MemoryBudget>,
    /// Whether to log the first 200 characters of each batch, for finding out what a client
    /// sends. Off unless asked for; the login and its password are never logged.
    pub log_batches: bool,
    /// The TLS setup, when the server offers encryption (D161): PRELOGIN then negotiates it,
    /// TDS 8 strict connections are accepted, and connections from other machines must encrypt.
    pub tls: Option<std::sync::Arc<eggdb_tls::ServerConfig>>,
    /// The rule file that picks how stored roles log in (`--auth-rules`), as on the PostgreSQL
    /// listener; `oauth` is refused, TDS clients having no `OAUTHBEARER`.
    pub auth_rules: Option<std::sync::Arc<eggdb_auth::AuthRules>>,
    /// The distributed transaction coordinator connections enlist through (#145), MS DTC on
    /// Windows ([`crate::distributed::MsDtc`]); without one, the distributed transaction
    /// requests are refused with error 8501.
    pub coordinator: Option<Arc<dyn TransactionCoordinator>>,
}

pub(crate) struct Shared<'a> {
    pub(crate) config: &'a ServerConfig,
    pub(crate) stop: &'a (dyn Fn() -> bool + Sync),
    pub(crate) log: &'a (dyn Fn(&str) + Sync),
    pub(crate) throttle: AuthenticationThrottle,
    pub(crate) unknown_user: TdsCredentials,
    pub(crate) logins: LoginSlots,
    pub(crate) connections: AtomicUsize,
    pub(crate) ended_by_stop: AtomicUsize,
    pub(crate) running: Mutex<Vec<(u32, CancelSignal)>>,
    pub(crate) resolutions: Arc<Resolutions>,
}

impl Shared<'_> {
    pub(crate) fn register(&self, connection_id: u32, signal: CancelSignal) {
        if let Ok(mut running) = self.running.lock() {
            running.push((connection_id, signal));
        }
    }

    pub(crate) fn unregister(&self, connection_id: u32) {
        if let Ok(mut running) = self.running.lock() {
            running.retain(|(id, _)| *id != connection_id);
        }
    }

    fn cancel_running(&self) {
        if let Ok(running) = self.running.lock() {
            for (_, signal) in running.iter() {
                signal.cancel();
            }
        }
    }
}

/// Serves SQL Server's TDS protocol on `listener` over `store` until `stop` returns true, or
/// refuses at once with [`io::ErrorKind::InvalidInput`] when the credentials are for an empty
/// password, since there is no unauthenticated mode: one thread per connection, each with its
/// own SQL session in the SQL Server dialect, at most [`ServerConfig::max_connections`] at
/// once. Every client logs in as [`ServerConfig::user`] with a SQL login, without encryption.
/// When `stop` turns true the server accepts no more connections, lets each finish the batch
/// it is running, closes it, rolls back any open transaction, and returns once every
/// connection has ended, with the number of logged-in connections the stop ended. `log`
/// receives one line per event worth an operator's attention, such as a failed login: the
/// client's address, two spaces, and what happened.
pub fn serve<S: KeyValueStore + Sync>(
    store: &S,
    listener: &TcpListener,
    config: &ServerConfig,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    serve_directory(
        &FixedDatabases::new(&[(config.database.as_str(), store)]),
        listener,
        config,
        stop,
        log,
    )
}

/// [`serve`] for the databases of `directory`, including databases created while the server
/// runs (D270): the login's database and `USE` pick one by name (ignoring ASCII
/// case), each connection holds its database while it uses it, and its session creates and
/// drops databases through `directory`. A login without a database starts on
/// [`ServerConfig::database`].
pub fn serve_directory<D: DatabaseDirectory + Sync>(
    directory: &D,
    listener: &TcpListener,
    config: &ServerConfig,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    serve_directory_with_local(directory, listener, None, config, stop, log)
}

/// [`serve_directory`], also accepting connections on `local`, such as the Windows named pipe
/// `sql\query` that SQL Server's clients open for a local server (D942). A local connection is
/// treated as coming from this machine: it is never offered TLS, and it may log in without it
/// even when TLS is set up.
pub fn serve_directory_with_local<D: DatabaseDirectory + Sync>(
    directory: &D,
    listener: &TcpListener,
    local: Option<&LocalListener>,
    config: &ServerConfig,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    if config.credentials.is_for_empty_password() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the SQL Server server needs a password: it has no unauthenticated mode (D22)",
        ));
    }
    listener.set_nonblocking(true)?;
    if let Some(local) = local {
        local.set_nonblocking(true)?;
    }
    let mut secret = [0u8; 32];
    eggdb_platform::secure_random::fill(&mut secret)?;
    let shared = Shared {
        config,
        stop,
        log,
        throttle: AuthenticationThrottle::new(),
        unknown_user: TdsCredentials::matching_nothing(&secret, config.credentials.iterations()),
        logins: LoginSlots::default(),
        connections: AtomicUsize::new(0),
        ended_by_stop: AtomicUsize::new(0),
        running: Mutex::new(Vec::new()),
        resolutions: Arc::default(),
    };
    let refusing = AtomicUsize::new(0);
    let next_connection_id = AtomicU32::new(51);
    std::thread::scope(|scope| {
        if let Some(coordinator) = config.coordinator.as_deref() {
            let shared = &shared;
            let started = std::thread::Builder::new()
                .name("eggdb-tds-dtc".into())
                .spawn_scoped(scope, move || resolve_distributed(shared, directory, coordinator));
            if let Err(error) = started {
                log(&format!("starting the distributed transaction thread failed: {error}"));
            }
        }
        while !stop() {
            let Some(stream) = accept_next(listener, local, log) else {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
                continue;
            };
            let peer = stream.peer_text();
            let connection_id = next_connection_id.fetch_add(1, Ordering::Relaxed);
            let shared = &shared;
            let full = shared.connections.load(Ordering::Acquire) >= config.max_connections;
            let login = if full {
                None
            } else {
                shared.logins.admit(stream.peer_ip())
            };
            match login {
                Some(login) => {
                    let started = std::thread::Builder::new()
                        .name(format!("eggdb-tds-{connection_id}"))
                        .stack_size(eggdb_sql::SESSION_STACK_BYTES)
                        .spawn_scoped(scope, move || {
                            eggdb_sql::set_thread_stack_size(eggdb_sql::SESSION_STACK_BYTES);
                            eggdb_platform::prefer_performance_cores_for_current_thread();
                            run_connection(stream, shared, directory, connection_id, login);
                        });
                    if let Err(error) = started {
                        log(&format!("starting a connection thread failed: {error}"));
                    }
                }
                None => {
                    if full {
                        log(&format!(
                            "{peer}  connection refused: {} connections are open (--max-connections)",
                            config.max_connections
                        ));
                    } else {
                        log(&format!(
                            "{peer}  connection refused: {MAX_UNAUTHENTICATED_CONNECTIONS} connections are still logging in"
                        ));
                    }
                    let Some(slot) = take_slot(&refusing, MAX_REFUSING_THREADS) else {
                        continue;
                    };
                    let started = std::thread::Builder::new()
                        .name("eggdb-tds-refuse".into())
                        .spawn_scoped(scope, move || {
                            let _slot = slot;
                            refuse_connection(stream, shared);
                        });
                    if let Err(error) = started {
                        log(&format!("starting a connection thread failed: {error}"));
                    }
                }
            }
        }
        shared.cancel_running();
    });
    Ok(shared.ended_by_stop.load(Ordering::Acquire))
}

const IN_DOUBT_RETRY_INTERVAL: Duration = Duration::from_secs(30);

struct InDoubt {
    database: String,
    gid: String,
    recovery: Vec<u8>,
}

fn settle<D: DatabaseDirectory>(directory: &D, database: &str, gid: &str, commit: bool) -> Result<(), String> {
    let store = directory
        .attach(database)
        .ok_or_else(|| format!("database \"{database}\" is no longer served"))?;
    let settled = if commit {
        store.commit_prepared(gid)
    } else {
        store.rollback_prepared(gid)
    };
    settled.map(drop).map_err(|error| error.message().to_owned())
}

fn ask_after_restart<D: DatabaseDirectory>(
    shared: &Shared<'_>,
    directory: &D,
    coordinator: &dyn TransactionCoordinator,
    in_doubt: Vec<InDoubt>,
) -> Vec<InDoubt> {
    let mut still = Vec::new();
    for transaction in in_doubt {
        let settled = match coordinator.outcome_after_restart(&transaction.recovery) {
            Ok(Some(commit)) => settle(directory, &transaction.database, &transaction.gid, commit),
            Ok(None) => {
                still.push(transaction);
                continue;
            }
            Err(reason) => Err(reason),
        };
        if let Err(reason) = settled {
            (shared.log)(&format!(
                "distributed transaction {} in database \"{}\" stays prepared: {reason}",
                transaction.gid, transaction.database
            ));
            still.push(transaction);
        }
    }
    still
}

fn prepared_distributed<D: DatabaseDirectory>(shared: &Shared<'_>, directory: &D) -> Vec<InDoubt> {
    let mut found = Vec::new();
    for database in directory.names() {
        let Some(store) = directory.attach(&database) else {
            continue;
        };
        match store.prepared_transactions() {
            Ok(prepared) => found.extend(prepared.into_iter().filter_map(|transaction| {
                recovery_of(&transaction.gid).map(|recovery| InDoubt {
                    database: database.clone(),
                    gid: transaction.gid,
                    recovery,
                })
            })),
            Err(error) => (shared.log)(&format!(
                "listing the prepared transactions of database \"{database}\" failed: {}",
                error.message()
            )),
        }
    }
    found
}

fn apply_resolution<D: DatabaseDirectory>(shared: &Shared<'_>, directory: &D, resolution: Resolution) {
    let answer = match settle(directory, &resolution.database, &resolution.gid, resolution.commit) {
        Ok(()) if resolution.commit => Answer::Committed,
        Ok(()) => Answer::Aborted,
        Err(reason) => {
            (shared.log)(&format!(
                "applying the outcome of distributed transaction {} failed: {reason}",
                resolution.gid
            ));
            Answer::Failed
        }
    };
    (resolution.reply)(answer);
}

fn resolve_distributed<D: DatabaseDirectory>(
    shared: &Shared<'_>,
    directory: &D,
    coordinator: &dyn TransactionCoordinator,
) {
    let found = prepared_distributed(shared, directory);
    let mut in_doubt = ask_after_restart(shared, directory, coordinator, found);
    coordinator.recovery_finished();
    let mut asked_at = Instant::now();
    while !(shared.stop)() {
        if let Some(resolution) = shared.resolutions.next(POLL_INTERVAL) {
            apply_resolution(shared, directory, resolution);
        }
        if !in_doubt.is_empty() && asked_at.elapsed() >= IN_DOUBT_RETRY_INTERVAL {
            in_doubt = ask_after_restart(shared, directory, coordinator, in_doubt);
            asked_at = Instant::now();
        }
    }
    shared.resolutions.fail_all();
}

enum Accepted {
    Tcp(TcpStream, SocketAddr),
    Local(LocalStream),
}

impl Accepted {
    fn peer_text(&self) -> String {
        match self {
            Self::Tcp(_, peer) => peer.to_string(),
            Self::Local(_) => "a local pipe".to_owned(),
        }
    }

    fn peer_ip(&self) -> Option<std::net::IpAddr> {
        match self {
            Self::Tcp(_, peer) => Some(peer.ip()),
            Self::Local(_) => None,
        }
    }

    fn into_wire<'a>(
        self,
        stop: &'a (dyn Fn() -> bool + Sync),
        deadline: Instant,
    ) -> io::Result<Wire<'a>> {
        match self {
            Self::Tcp(stream, _) => Wire::new(stream, stop, Some(deadline)),
            Self::Local(stream) => Wire::new_local(stream, stop, Some(deadline)),
        }
    }
}

fn accept_next(
    listener: &TcpListener,
    local: Option<&LocalListener>,
    log: &(dyn Fn(&str) + Sync),
) -> Option<Accepted> {
    let report = |error: io::Error| {
        if !matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ) {
            log(&format!("accepting a connection failed: {error}"));
        }
    };
    match eggdb_platform::accept_tcp(listener) {
        Ok((stream, peer)) => return Some(Accepted::Tcp(stream, peer)),
        Err(error) => report(error),
    }
    match local?.accept() {
        Ok((stream, _)) => Some(Accepted::Local(stream)),
        Err(error) => {
            report(error);
            None
        }
    }
}

fn run_connection<'a, D: DatabaseDirectory>(
    stream: Accepted,
    shared: &'a Shared<'a>,
    directory: &D,
    connection_id: u32,
    login: LoginTicket<'a>,
) {
    let _open = eggdb_platform::activity::connection_opened();
    let deadline = Instant::now() + shared.config.authentication_timeout;
    let Ok(wire) = stream.into_wire(shared.stop, deadline) else {
        return;
    };
    serve_connection(wire, shared, directory, connection_id, login);
}

fn refuse_connection(stream: Accepted, shared: &Shared<'_>) {
    let deadline = Instant::now() + REFUSAL_TIMEOUT;
    if let Ok(mut wire) = stream.into_wire(shared.stop, deadline) {
        refuse_too_many(shared, &mut wire);
    }
}

#[cfg(test)]
mod tests {
    use super::{AuthenticationThrottle, ListenError, listen_on_loopback, take_slot};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn only_loopback_addresses_are_listened_on() {
        for address in [
            "0.0.0.0:0",
            "[::]:0",
            "192.168.1.10:0",
            "8.8.8.8:1433",
            "[::ffff:127.0.0.1]:0",
        ] {
            assert!(
                matches!(
                    listen_on_loopback(address.parse().unwrap()),
                    Err(ListenError::NotLoopback(_))
                ),
                "{address}"
            );
        }
        assert!(listen_on_loopback("127.0.0.1:0".parse().unwrap()).is_ok());
    }

    #[test]
    fn failures_delay_more_the_more_there_were_recently() {
        let throttle = AuthenticationThrottle::new();
        let delays: Vec<Duration> = (0..30).map(|_| throttle.delay_after_failure()).collect();
        assert_eq!(delays[0], Duration::from_millis(250));
        assert_eq!(delays[29], Duration::from_secs(5));
    }

    #[test]
    fn slots_stop_at_the_limit_and_come_back_when_dropped() {
        let counter = AtomicUsize::new(0);
        let first = take_slot(&counter, 1);
        assert!(first.is_some());
        assert!(take_slot(&counter, 1).is_none());
        drop(first);
        assert!(take_slot(&counter, 1).is_some());
    }
}
