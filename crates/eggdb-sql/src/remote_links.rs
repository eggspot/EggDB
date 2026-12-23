//! The connections a session holds to other servers: dblink's, by name, and those its foreign
//! tables write through (#360). A foreign table's writes run in one transaction on its server,
//! which commits just before the local one and rolls back with it, savepoints included.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign::{self, RemoteConnection, RemoteFailure, RemoteResult};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(50);
const CANCEL_WAIT: Duration = Duration::from_secs(10);
const SHOWN_COMMAND_CHARACTERS: usize = 500;

type Outcome = Result<Vec<RemoteResult>, RemoteFailure>;
type Canceller = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

pub(crate) fn state(code: &str) -> SqlState {
    SqlState::from_text(code).unwrap_or(SqlState::FDW_ERROR)
}

pub(crate) fn sql_error(failure: RemoteFailure, sql: &str) -> SqlError {
    match failure {
        RemoteFailure::Denied(message) => {
            SqlError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to connect to {message}"))
        }
        RemoteFailure::Server { code, message } => {
            let shown: String = sql.chars().take(SHOWN_COMMAND_CHARACTERS).collect();
            SqlError::new(state(&code), message).with_context(format!("remote SQL command: {shown}"))
        }
        RemoteFailure::Lost(message) => {
            SqlError::new(SqlState::CONNECTION_FAILURE, "the connection to the remote server was lost").with_detail(message)
        }
    }
}

/// One connection, and the query that runs on it.
pub(crate) struct Link {
    connection: Option<Box<dyn RemoteConnection>>,
    canceller: Option<Canceller>,
    running: Option<Receiver<(Box<dyn RemoteConnection>, Outcome)>>,
    backend_pid: Option<i32>,
    /// The results of a query sent with `dblink_send_query` that were not asked for yet.
    pub(crate) results: VecDeque<RemoteResult>,
    /// The last error of this connection, for `dblink_error_message`.
    pub(crate) last_error: Option<String>,
    /// How many cursors are open in the transaction `dblink_open` began; `None` when it began
    /// none.
    pub(crate) cursors_in_own_transaction: Option<usize>,
}

impl Link {
    pub(crate) fn connect(source: &str, password: Option<&str>) -> SqlResult<Self> {
        let role = crate::constraints::checked_role();
        let connection = foreign::connect(source, password, role.as_deref())?;
        Ok(Self {
            canceller: connection.canceller().map(Arc::from),
            backend_pid: connection.backend_pid(),
            connection: Some(connection),
            running: None,
            results: VecDeque::new(),
            last_error: None,
            cursors_in_own_transaction: None,
        })
    }

    /// Starts `sql`, which goes on by itself until [`Self::finish`].
    pub(crate) fn start(&mut self, sql: String) -> SqlResult<()> {
        if self.running.is_some() {
            return Err(SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "another command is already in progress on this connection",
            ));
        }
        let Some(mut connection) = self.connection.take() else {
            return Err(sql_error(RemoteFailure::Lost("It broke while an earlier command ran.".to_owned()), &sql));
        };
        let (sender, receiver) = channel();
        std::thread::Builder::new()
            .name("eggdb-remote-query".to_owned())
            .spawn(move || {
                let outcome = connection.run(&sql);
                let _ = sender.send((connection, outcome));
            })
            .map_err(|error| SqlError::new(SqlState::FDW_ERROR, format!("cannot start a remote query: {error}")))?;
        self.running = Some(receiver);
        Ok(())
    }

    fn take_back(&mut self, connection: Box<dyn RemoteConnection>, outcome: &Outcome) {
        if !matches!(outcome, Err(RemoteFailure::Lost(_))) {
            self.connection = Some(connection);
        }
    }

    /// Waits for the command [`Self::start`] sent; a cancelled statement cancels it too.
    pub(crate) fn finish(&mut self) -> SqlResult<Outcome> {
        let Some(receiver) = self.running.take() else {
            return Ok(Ok(Vec::new()));
        };
        loop {
            match receiver.recv_timeout(POLL) {
                Ok((connection, outcome)) => {
                    self.take_back(connection, &outcome);
                    return Ok(outcome);
                }
                Err(RecvTimeoutError::Timeout) => {
                    let Err(error) = crate::cancel::check() else {
                        continue;
                    };
                    if let Some(cancel) = &self.canceller {
                        let _ = cancel();
                    }
                    if let Ok((connection, outcome)) = receiver.recv_timeout(CANCEL_WAIT) {
                        self.take_back(connection, &outcome);
                    }
                    return Err(error);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Ok(Err(RemoteFailure::Lost("The remote query stopped.".to_owned())));
                }
            }
        }
    }

    pub(crate) fn run(&mut self, sql: &str) -> SqlResult<Outcome> {
        self.start(sql.to_owned())?;
        self.finish()
    }

    /// Whether the command that was sent is still running.
    pub(crate) fn is_busy(&mut self) -> bool {
        let Some(receiver) = &self.running else {
            return false;
        };
        match receiver.try_recv() {
            Ok((connection, outcome)) => {
                let (sender, finished) = channel();
                let _ = sender.send((connection, outcome));
                self.running = Some(finished);
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
        }
    }

    pub(crate) fn has_sent_query(&self) -> bool {
        self.running.is_some()
    }

    pub(crate) fn cancel(&self) -> Result<(), String> {
        match &self.canceller {
            Some(cancel) => cancel(),
            None => Err("the remote server gave no cancel key".to_owned()),
        }
    }

    pub(crate) fn in_transaction(&self) -> bool {
        self.connection.as_ref().is_some_and(|connection| connection.in_transaction())
    }

    pub(crate) fn notifications(&mut self) -> Vec<foreign::RemoteNotification> {
        self.connection.as_mut().map(|connection| connection.notifications()).unwrap_or_default()
    }

    fn is_usable(&self) -> bool {
        self.connection.is_some()
    }
}

/// Where a foreign table's server is, and as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForeignTarget {
    pub(crate) server: String,
    pub(crate) user: String,
    pub(crate) source: String,
    pub(crate) keeps_connection: bool,
}

struct ForeignLink {
    link: Link,
    target: ForeignTarget,
    in_transaction: bool,
    savepoints: Vec<u64>,
    is_broken: bool,
}

impl ForeignLink {
    fn failed(&mut self) {
        self.is_broken = true;
    }

    fn command(&mut self, sql: &str) -> SqlResult<Vec<RemoteResult>> {
        match self.link.run(sql) {
            Ok(Ok(results)) => Ok(results),
            Ok(Err(failure)) => {
                if matches!(failure, RemoteFailure::Lost(_)) {
                    self.failed();
                }
                Err(sql_error(failure, sql))
            }
            Err(error) => {
                if !self.link.is_usable() {
                    self.failed();
                }
                Err(error)
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Links {
    pub(crate) unnamed: Option<Link>,
    pub(crate) named: BTreeMap<String, Link>,
    foreign: Vec<ForeignLink>,
}

/// One row of `postgres_fdw_get_connections`.
pub(crate) struct ForeignConnection {
    pub(crate) target: ForeignTarget,
    pub(crate) in_transaction: bool,
    pub(crate) is_usable: bool,
    pub(crate) backend_pid: Option<i32>,
}

/// Every connection of a session to other servers.
#[derive(Default)]
pub(crate) struct RemoteLinks {
    marks: AtomicU64,
    links: Mutex<Links>,
}

impl std::fmt::Debug for RemoteLinks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RemoteLinks").finish_non_exhaustive()
    }
}

impl RemoteLinks {
    pub(crate) fn links(&self) -> MutexGuard<'_, Links> {
        self.links.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A point of the local transaction that [`Self::undo_to`] can return to.
    pub(crate) fn mark(&self) -> u64 {
        self.marks.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Undoes what foreign tables were given since `mark`. A server that can't undo it makes
    /// the local transaction fail to commit.
    pub(crate) fn undo_to(&self, mark: u64) {
        let mut links = self.links();
        for link in links.foreign.iter_mut().filter(|link| link.in_transaction && !link.is_broken) {
            let Some(at) = link.savepoints.iter().position(|savepoint| *savepoint >= mark) else {
                continue;
            };
            let Some(first) = link.savepoints.get(at).copied() else {
                continue;
            };
            link.savepoints.truncate(at + 1);
            if link.command(&format!("ROLLBACK TO SAVEPOINT eggdb_{first}")).is_err() {
                link.failed();
            }
        }
    }

    /// Whether a transaction is open on a foreign table's server.
    pub(crate) fn holds_transaction(&self) -> bool {
        self.links().foreign.iter().any(|link| link.in_transaction)
    }

    /// Commits what foreign tables were given, on every server at once, just before the local
    /// transaction commits.
    pub(crate) fn commit(&self) -> SqlResult<()> {
        let mut links = self.links();
        if !links.foreign.iter().any(|link| link.in_transaction) {
            return Ok(());
        }
        if let Some(broken) = links.foreign.iter().find(|link| link.in_transaction && link.is_broken) {
            return Err(SqlError::new(
                SqlState::CONNECTION_FAILURE,
                format!("the transaction on the server \"{}\" was lost", broken.target.server),
            ));
        }
        let mut failure = None;
        for link in links.foreign.iter_mut().filter(|link| link.in_transaction) {
            if let Err(error) = link.link.start("COMMIT TRANSACTION".to_owned()) {
                failure.get_or_insert(error);
            }
        }
        for link in links.foreign.iter_mut().filter(|link| link.in_transaction) {
            match link.link.finish() {
                Ok(Ok(results)) if results.iter().any(|result| result.tag == "COMMIT") => {
                    link.in_transaction = false;
                    link.savepoints.clear();
                }
                Ok(Ok(_)) => {
                    link.in_transaction = false;
                    link.savepoints.clear();
                    failure.get_or_insert(SqlError::new(
                        SqlState::FDW_ERROR,
                        format!("the server \"{}\" rolled the transaction back", link.target.server),
                    ));
                }
                Ok(Err(refused)) => {
                    link.failed();
                    failure.get_or_insert(sql_error(refused, "COMMIT TRANSACTION"));
                }
                Err(error) => {
                    link.failed();
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Settles the connections once the local transaction ended: whatever foreign tables were
    /// given and did not commit rolls back.
    pub(crate) fn transaction_ended(&self) {
        let mut links = self.links();
        for link in links.foreign.iter_mut().filter(|link| link.in_transaction) {
            if !link.is_broken && link.command("ABORT TRANSACTION").is_err() {
                link.failed();
            }
            link.in_transaction = false;
            link.savepoints.clear();
        }
        links.foreign.retain(|link| !link.is_broken && link.target.keeps_connection && link.link.is_usable());
    }

    /// Runs `sql` in the transaction this session has on `target`, which its first write
    /// begins.
    pub(crate) fn run_in_transaction(&self, target: &ForeignTarget, serializable: bool, sql: &str) -> SqlResult<Vec<RemoteResult>> {
        let mark = self.marks.load(Ordering::Relaxed);
        let mut links = self.links();
        let at = match links.foreign.iter().position(|link| link.target.source == target.source) {
            Some(at) => at,
            None => {
                let link = Link::connect(&target.source, None)?;
                links.foreign.push(ForeignLink {
                    link,
                    target: target.clone(),
                    in_transaction: false,
                    savepoints: Vec::new(),
                    is_broken: false,
                });
                links.foreign.len() - 1
            }
        };
        let Some(link) = links.foreign.get_mut(at) else {
            return Err(SqlError::new(SqlState::INTERNAL_ERROR, "a foreign connection is missing"));
        };
        if link.in_transaction && link.is_broken {
            return Err(SqlError::new(
                SqlState::CONNECTION_FAILURE,
                format!("the transaction on the server \"{}\" was lost", link.target.server),
            ));
        }
        if !link.in_transaction {
            let begin = if serializable {
                "START TRANSACTION ISOLATION LEVEL SERIALIZABLE"
            } else {
                "START TRANSACTION ISOLATION LEVEL REPEATABLE READ"
            };
            link.target = target.clone();
            if link.command(begin).is_err() {
                link.link = Link::connect(&target.source, None)?;
                link.is_broken = false;
                link.command(begin)?;
            }
            link.in_transaction = true;
        }
        if link.savepoints.last().is_none_or(|last| *last < mark) {
            link.command(&format!("SAVEPOINT eggdb_{mark}"))?;
            link.savepoints.push(mark);
        }
        link.command(sql)
    }

    /// The rows `sql` returns inside the transaction this session has at `source`; `None` when
    /// it has none there, so any connection sees the same.
    pub(crate) fn read_in_transaction(&self, source: &str, sql: &str) -> Option<SqlResult<Vec<RemoteResult>>> {
        let mut links = self.links();
        let link = links.foreign.iter_mut().find(|link| link.in_transaction && link.target.source == source)?;
        Some(if link.is_broken {
            Err(sql_error(RemoteFailure::Lost("Its transaction ended.".to_owned()), sql))
        } else {
            link.command(sql)
        })
    }

    pub(crate) fn foreign_connections(&self) -> Vec<ForeignConnection> {
        self.links()
            .foreign
            .iter()
            .map(|link| ForeignConnection {
                target: link.target.clone(),
                in_transaction: link.in_transaction,
                is_usable: link.link.is_usable() && !link.is_broken,
                backend_pid: link.link.backend_pid,
            })
            .collect()
    }

    /// Closes the idle connections to `server`, or to every server; answers whether any closed
    /// and which are still in use.
    pub(crate) fn disconnect(&self, server: Option<&str>) -> (bool, Vec<String>) {
        let mut links = self.links();
        let before = links.foreign.len();
        let concerns = |link: &ForeignLink| server.is_none_or(|server| link.target.server == server);
        links.foreign.retain(|link| !concerns(link) || link.in_transaction);
        let busy = links.foreign.iter().filter(|link| concerns(link)).map(|link| link.target.server.clone()).collect();
        (links.foreign.len() < before, busy)
    }
}

/// The connections of the session whose statement runs on this thread.
pub(crate) fn of_session() -> Arc<crate::transaction_ids::TransactionIdentity> {
    Arc::clone(&crate::pg_catalog::statement_settings().transaction)
}
