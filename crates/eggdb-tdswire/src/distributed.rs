//! Distributed transactions over TDS (#145), as SQL Server runs them with MS DTC: a client's
//! transaction manager requests ([MS-TDS] 2.2.6.9) ask for the coordinator's address
//! (`TM_GET_DTC_ADDRESS`), enlist the connection in a transaction the client's coordinator
//! exported (`TM_PROPAGATE_XACT`), or turn the connection's local transaction into a
//! distributed one (`TM_PROMOTE_XACT`).
//!
//! The connection's session joins the transaction as a [`Participant`]. When the coordinator
//! asks it to prepare, the connection prepares the session's block under an identifier that
//! names the transaction (`PREPARE TRANSACTION`), so the changes outlive the connection and a
//! restart; the commit or abort that follows is applied by the server to the database, whether
//! or not the connection is still open. After a restart the server asks the coordinator how
//! each transaction it had prepared ended.
//!
//! The coordinator is a [`TransactionCoordinator`]: [`MsDtc`] is the machine's MS DTC service on
//! Windows; a server without one refuses the requests with SQL Server's error 8501.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// The prefix of the identifier a distributed transaction's changes are prepared under.
pub const PREPARED_PREFIX: &str = "msdtc:";

/// What a coordinator asks a participant to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Prepare the transaction's changes, or commit them at once when `single_phase`.
    Prepare {
        /// Whether this participant is the only one, so it commits in one phase.
        single_phase: bool,
    },
    /// Commit the prepared changes.
    Commit,
    /// Abort the changes.
    Abort,
}

/// How a participant answered a [`Request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The changes are prepared.
    Prepared,
    /// The session changed nothing; its part is over.
    ReadOnly,
    /// The changes are committed.
    Committed,
    /// The changes are rolled back.
    Aborted,
    /// The request could not be done; the coordinator asks again later.
    Failed,
}

/// Where one answer goes, called once from whichever thread answers.
pub type Reply = Box<dyn FnOnce(Answer) + Send>;

/// A coordinator a TDS server joins distributed transactions through.
pub trait TransactionCoordinator: Send + Sync + std::fmt::Debug {
    /// The coordinator's whereabouts, for `TM_GET_DTC_ADDRESS`.
    fn whereabouts(&self) -> Result<Vec<u8>, String>;
    /// Enlists `participant` in the transaction `cookie` names (`TM_PROPAGATE_XACT`).
    fn enlist(&self, cookie: &[u8], participant: Arc<Participant>) -> Result<Enlisted, String>;
    /// Begins a transaction with `participant` enlisted, for a local transaction that grows
    /// into a distributed one (`TM_PROMOTE_XACT`).
    fn promote(&self, participant: Arc<Participant>) -> Result<Promoted, String>;
    /// How a transaction prepared before a restart ended: `Some(true)` committed,
    /// `Some(false)` aborted, `None` not known yet. `recovery` is [`Enlisted::recovery`].
    fn outcome_after_restart(&self, recovery: &[u8]) -> Result<Option<bool>, String>;
    /// Every prepared transaction found after a restart was asked about.
    fn recovery_finished(&self);
}

/// A participant's place in a distributed transaction.
pub struct Enlisted {
    /// The transaction's identifier.
    pub unit_of_work: [u8; 16],
    /// What [`TransactionCoordinator::outcome_after_restart`] needs after a restart.
    pub recovery: Vec<u8>,
    /// Whether the transaction asks for serializable isolation.
    pub serializable: bool,
    /// What keeps the participant enlisted while the connection holds it.
    pub held: Box<dyn std::any::Any + Send + Sync>,
}

impl std::fmt::Debug for Enlisted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Enlisted")
            .field("unit_of_work", &self.unit_of_work)
            .field("serializable", &self.serializable)
            .finish_non_exhaustive()
    }
}

/// A transaction the server began for a local transaction that grew into a distributed one.
pub struct Promoted {
    /// The participant's place in it.
    pub enlisted: Enlisted,
    /// The propagation token the client turns into the same transaction.
    pub token: Vec<u8>,
    /// The transaction itself, which the client's commit or rollback ends through the server.
    pub root: Box<dyn RootTransaction>,
}

impl std::fmt::Debug for Promoted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Promoted")
            .field("enlisted", &self.enlisted)
            .finish_non_exhaustive()
    }
}

/// A transaction the server began and ends when the client commits or rolls back.
pub trait RootTransaction: Send {
    /// Commits (`commit`) or aborts the whole transaction and waits for the outcome: `true`
    /// when it committed. The coordinator asks this server's participant meanwhile, so the
    /// connection keeps answering while another thread waits here.
    fn end(self: Box<Self>, commit: bool) -> Result<bool, String>;
}

enum Stage {
    Active { waiting: Option<(Request, Reply)> },
    Prepared,
    Ended,
}

/// One connection's part in one distributed transaction. The coordinator asks it from its
/// own threads ([`Participant::ask`]); the connection answers a request for its session when it
/// is between client messages, and the server applies the outcome of a prepared transaction.
pub struct Participant {
    database: String,
    gid: OnceLock<String>,
    stage: Mutex<Stage>,
    wake: Arc<AtomicBool>,
    resolutions: Arc<Resolutions>,
}

impl std::fmt::Debug for Participant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Participant")
            .field("database", &self.database)
            .field("gid", &self.gid.get())
            .finish_non_exhaustive()
    }
}

enum Then {
    Nothing,
    Answer(Reply, Answer),
    Resolve(Resolution),
}

impl Participant {
    pub(crate) fn new(database: &str, wake: Arc<AtomicBool>, resolutions: Arc<Resolutions>) -> Arc<Self> {
        Arc::new(Self {
            database: database.to_owned(),
            gid: OnceLock::new(),
            stage: Mutex::new(Stage::Active { waiting: None }),
            wake,
            resolutions,
        })
    }

    /// Asks the participant to do `request`; `reply` gets the answer once it is done.
    pub fn ask(&self, request: Request, reply: Reply) {
        let then = {
            let Ok(mut stage) = self.stage.lock() else {
                reply(Answer::Failed);
                return;
            };
            match (&mut *stage, request) {
                (Stage::Active { waiting }, request) => {
                    let replaced = waiting.replace((request, reply));
                    self.wake.store(true, Ordering::Release);
                    match replaced {
                        Some((_, earlier)) => Then::Answer(earlier, Answer::Failed),
                        None => Then::Nothing,
                    }
                }
                (Stage::Prepared, Request::Prepare { .. }) => Then::Answer(reply, Answer::Prepared),
                (Stage::Prepared, request) => match self.gid.get() {
                    Some(gid) => Then::Resolve(Resolution {
                        database: self.database.clone(),
                        gid: gid.clone(),
                        commit: request == Request::Commit,
                        reply,
                    }),
                    None => Then::Answer(reply, Answer::Failed),
                },
                (Stage::Ended, Request::Commit) => Then::Answer(reply, Answer::Failed),
                (Stage::Ended, _) => Then::Answer(reply, Answer::Aborted),
            }
        };
        match then {
            Then::Nothing => {}
            Then::Answer(reply, answer) => reply(answer),
            Then::Resolve(resolution) => self.resolutions.push(resolution),
        }
    }

    /// The coordinator stopped: a transaction not prepared yet is aborted, and a prepared one
    /// waits for its outcome until the server asks after a restart.
    pub fn coordinator_lost(&self) {
        let active = self
            .stage
            .lock()
            .is_ok_and(|stage| matches!(*stage, Stage::Active { .. }));
        if active {
            self.ask(Request::Abort, Box::new(|_| {}));
        }
    }

    pub(crate) fn set_gid(&self, enlisted: &Enlisted) {
        let _ = self.gid.set(prepared_gid(enlisted));
    }

    pub(crate) fn gid(&self) -> &str {
        self.gid.get().map_or("", String::as_str)
    }

    pub(crate) fn take_waiting(&self) -> Option<(Request, Reply)> {
        self.wake.store(false, Ordering::Release);
        let mut stage = self.stage.lock().ok()?;
        match &mut *stage {
            Stage::Active { waiting } => waiting.take(),
            Stage::Prepared | Stage::Ended => None,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.stage
            .lock()
            .is_ok_and(|stage| matches!(*stage, Stage::Active { .. }))
    }

    pub(crate) fn mark_prepared(&self) {
        if let Ok(mut stage) = self.stage.lock() {
            *stage = Stage::Prepared;
        }
    }

    /// The session's part ended without a prepare (committed in one phase, rolled back, or
    /// the connection closed); a request still waiting is answered `answer`.
    pub(crate) fn mark_ended(&self, answer: Answer) {
        let waiting = match self.stage.lock() {
            Ok(mut stage) => match std::mem::replace(&mut *stage, Stage::Ended) {
                Stage::Active { waiting } => waiting,
                Stage::Prepared => {
                    *stage = Stage::Prepared;
                    None
                }
                Stage::Ended => None,
            },
            Err(_) => None,
        };
        if let Some((_, reply)) = waiting {
            reply(answer);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// The identifier a transaction's changes are prepared under: [`PREPARED_PREFIX`], its unit
/// of work, then what recovery needs, both in hexadecimal.
pub fn prepared_gid(enlisted: &Enlisted) -> String {
    format!("{PREPARED_PREFIX}{}:{}", hex(&enlisted.unit_of_work), hex(&enlisted.recovery))
}

/// What recovery needs, read back from an identifier [`prepared_gid`] made; `None` for any
/// other identifier.
pub fn recovery_of(gid: &str) -> Option<Vec<u8>> {
    let (_, recovery) = gid.strip_prefix(PREPARED_PREFIX)?.split_once(':')?;
    unhex(recovery)
}

pub(crate) struct Resolution {
    pub(crate) database: String,
    pub(crate) gid: String,
    pub(crate) commit: bool,
    pub(crate) reply: Reply,
}

/// The outcomes of prepared transactions, waiting for the server to apply them.
#[derive(Default)]
pub(crate) struct Resolutions {
    waiting: Mutex<VecDeque<Resolution>>,
    added: Condvar,
}

impl Resolutions {
    fn push(&self, resolution: Resolution) {
        match self.waiting.lock() {
            Ok(mut waiting) => {
                waiting.push_back(resolution);
                self.added.notify_one();
            }
            Err(_) => (resolution.reply)(Answer::Failed),
        }
    }

    pub(crate) fn next(&self, wait: Duration) -> Option<Resolution> {
        let waiting = self.waiting.lock().ok()?;
        let (mut waiting, _) = self
            .added
            .wait_timeout_while(waiting, wait, |waiting| waiting.is_empty())
            .ok()?;
        waiting.pop_front()
    }

    pub(crate) fn fail_all(&self) {
        let left: Vec<Resolution> = match self.waiting.lock() {
            Ok(mut waiting) => waiting.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        for resolution in left {
            (resolution.reply)(Answer::Failed);
        }
    }
}

/// The machine's MS DTC service as a [`TransactionCoordinator`] (Windows only).
#[derive(Debug)]
pub struct MsDtc {
    coordinator: eggdb_platform::dtc::Coordinator,
}

impl MsDtc {
    /// Connects to the local MS DTC service as a resource manager named `name` under `id`,
    /// which stays the same across restarts so prepared transactions are recovered. Fails
    /// where there is no MS DTC.
    pub fn connect(name: &str, id: [u8; 16]) -> std::io::Result<Self> {
        eggdb_platform::dtc::Coordinator::connect(name, id).map(|coordinator| Self { coordinator })
    }
}

struct ParticipantResource(Arc<Participant>);

impl eggdb_platform::dtc::Resource for ParticipantResource {
    fn prepare(&self, single_phase: bool, done: eggdb_platform::dtc::PrepareDone) {
        use eggdb_platform::dtc::Vote;
        self.0.ask(
            Request::Prepare { single_phase },
            Box::new(move |answer| {
                done.report(match answer {
                    Answer::Prepared => Vote::Prepared,
                    Answer::ReadOnly => Vote::ReadOnly,
                    Answer::Committed => Vote::CommittedInOnePhase,
                    Answer::Aborted | Answer::Failed => Vote::Refused,
                });
            }),
        );
    }

    fn commit(&self, done: eggdb_platform::dtc::OutcomeDone) {
        self.0.ask(
            Request::Commit,
            Box::new(move |answer| done.report(answer == Answer::Committed)),
        );
    }

    fn abort(&self, done: eggdb_platform::dtc::OutcomeDone) {
        self.0.ask(
            Request::Abort,
            Box::new(move |answer| done.report(answer != Answer::Failed)),
        );
    }

    fn coordinator_down(&self) {
        self.0.coordinator_lost();
    }
}

fn enlisted(enlistment: eggdb_platform::dtc::Enlistment) -> Enlisted {
    Enlisted {
        unit_of_work: enlistment.unit_of_work,
        recovery: enlistment.recovery.clone(),
        serializable: enlistment.serializable,
        held: Box::new(enlistment),
    }
}

struct DtcRoot(eggdb_platform::dtc::RootTransaction);

impl RootTransaction for DtcRoot {
    fn end(self: Box<Self>, commit: bool) -> Result<bool, String> {
        self.0.end(commit).map_err(|error| error.to_string())
    }
}

impl TransactionCoordinator for MsDtc {
    fn whereabouts(&self) -> Result<Vec<u8>, String> {
        self.coordinator.whereabouts().map_err(|error| error.to_string())
    }

    fn enlist(&self, cookie: &[u8], participant: Arc<Participant>) -> Result<Enlisted, String> {
        self.coordinator
            .enlist_imported(cookie, Arc::new(ParticipantResource(participant)))
            .map(enlisted)
            .map_err(|error| error.to_string())
    }

    fn promote(&self, participant: Arc<Participant>) -> Result<Promoted, String> {
        let (enlistment, token, root) = self
            .coordinator
            .begin_enlisted(Arc::new(ParticipantResource(participant)))
            .map_err(|error| error.to_string())?;
        Ok(Promoted {
            enlisted: enlisted(enlistment),
            token,
            root: Box::new(DtcRoot(root)),
        })
    }

    fn outcome_after_restart(&self, recovery: &[u8]) -> Result<Option<bool>, String> {
        self.coordinator
            .outcome_after_restart(recovery)
            .map_err(|error| error.to_string())
    }

    fn recovery_finished(&self) {
        let _ = self.coordinator.recovery_finished();
    }
}

#[cfg(test)]
mod tests {
    use super::{Enlisted, prepared_gid, recovery_of};

    #[test]
    fn a_prepared_identifier_carries_the_recovery_information_back() {
        let enlisted = Enlisted {
            unit_of_work: [7; 16],
            recovery: vec![0, 1, 0xfe, 0xff],
            serializable: true,
            held: Box::new(()),
        };
        let gid = prepared_gid(&enlisted);
        assert!(gid.starts_with("msdtc:07070707"), "{gid}");
        assert_eq!(recovery_of(&gid), Some(vec![0, 1, 0xfe, 0xff]));
        assert_eq!(recovery_of("plain"), None);
        assert_eq!(recovery_of("msdtc:00:0g"), None);
    }
}
