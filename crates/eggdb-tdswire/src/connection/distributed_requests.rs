use super::Connection;
use crate::distributed::{Answer, Enlisted, Participant, Promoted, Request, RootTransaction};
use crate::messages::TransactionRequest;
use crate::tokens::{
    self, DONE, DONE_ERROR, ENV_COMMIT_TRANSACTION, ENV_DEFECT_TRANSACTION, ENV_ROLLBACK_TRANSACTION,
    ServerMessage,
};
use crate::wire::POLL_INTERVAL;
use eggdb_sql::Session;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{RecvTimeoutError, channel};

const MSDTC_UNAVAILABLE: u32 = 8501;
const IMPORT_FAILED: u32 = 8509;
const ENLIST_FAILED: u32 = 8510;
const STOPPED_BY_COORDINATOR: u32 = 8522;
const NOT_A_FREE_TRANSACTION: u32 = 8525;

/// The connection's part in a distributed transaction: its participant, the transaction
/// descriptor the client knows it by, and, for a promoted transaction, the transaction itself.
pub(super) struct DistributedPart {
    pub(super) participant: Arc<Participant>,
    pub(super) descriptor: u64,
    pub(super) root: Option<Box<dyn RootTransaction>>,
    pub(super) _enlisted: Enlisted,
}

impl Connection<'_> {
    fn send_unavailable(&mut self, reason: Option<&str>) -> bool {
        let text = match reason {
            Some(reason) => format!("MSDTC on server 'EggDB' is unavailable: {reason}"),
            None => "MSDTC on server 'EggDB' is unavailable.".to_owned(),
        };
        self.send_error(MSDTC_UNAVAILABLE, 16, &text)
    }

    fn send_with_error(&mut self, mut body: Vec<u8>, number: u32, text: &str) -> bool {
        body.extend(tokens::error(&ServerMessage {
            number,
            severity: 16,
            text,
            line: 1,
            procedure: "",
        }));
        body.extend(tokens::done(DONE, DONE_ERROR, 0, 0));
        self.send_response(&body)
    }

    pub(super) fn send_coordinator_address(&mut self, session: &mut Session<'_>) -> bool {
        let Some(coordinator) = self.shared.config.coordinator.clone() else {
            return self.send_unavailable(None);
        };
        match coordinator.whereabouts() {
            Ok(address) if !address.is_empty() => {
                let digits: String = address.iter().map(|byte| format!("{byte:02X}")).collect();
                let text = format!("SELECT 0x{digits} AS address");
                session.in_connection_dialect(|session| self.run_batch_text(session, &text))
            }
            Ok(_) => self.send_unavailable(Some("it gave no address")),
            Err(reason) => self.send_unavailable(Some(&reason)),
        }
    }

    fn new_participant(&mut self, session: &Session<'_>) -> Arc<Participant> {
        let wake = Arc::new(AtomicBool::new(false));
        self.wire.interrupt = Some(Arc::clone(&wake));
        Participant::new(session.database(), wake, Arc::clone(&self.shared.resolutions))
    }

    fn drop_participant(&mut self, participant: &Participant) {
        participant.mark_ended(Answer::Aborted);
        self.wire.interrupt = None;
    }

    pub(super) fn propagate(&mut self, session: &mut Session<'_>, cookie: &[u8]) -> bool {
        if cookie.is_empty() {
            return self.leave_distributed(session);
        }
        let Some(coordinator) = self.shared.config.coordinator.clone() else {
            return self.send_unavailable(None);
        };
        if self.distributed.is_some() || session.in_block() {
            return self.send_error(
                NOT_A_FREE_TRANSACTION,
                16,
                "The session is already in a transaction; end it before enlisting in a distributed transaction.",
            );
        }
        let participant = self.new_participant(session);
        let enlisted = match coordinator.enlist(cookie, Arc::clone(&participant)) {
            Ok(enlisted) => enlisted,
            Err(reason) => {
                self.drop_participant(&participant);
                let text = format!(
                    "Import of Microsoft Distributed Transaction Coordinator (MS DTC) transaction failed: {reason}."
                );
                return self.send_error(IMPORT_FAILED, 16, &text);
            }
        };
        participant.set_gid(&enlisted);
        let serializable = enlisted.serializable;
        if let Err(error) =
            session.in_connection_dialect(|session| session.join_coordinated_transaction(serializable))
        {
            self.drop_participant(&participant);
            let text = format!("Enlist operation failed: {}.", error.message());
            return self.send_error(ENLIST_FAILED, 16, &text);
        }
        let descriptor = self.next_transaction;
        self.next_transaction += 1;
        self.transaction = Some(descriptor);
        self.distributed = Some(DistributedPart {
            participant,
            descriptor,
            root: None,
            _enlisted: enlisted,
        });
        let mut body = tokens::env_change_enlisted(descriptor);
        body.extend(tokens::done(DONE, 0, 0, 0));
        self.send_response(&body)
    }

    fn leave_distributed(&mut self, session: &mut Session<'_>) -> bool {
        let Some(part) = self.distributed.take() else {
            return self.send_done(0);
        };
        self.wire.interrupt = None;
        if part.participant.is_active() {
            let _ = session.in_connection_dialect(|session| session.end_coordinated_transaction(false));
            part.participant.mark_ended(Answer::Aborted);
        }
        if let Some(root) = part.root {
            let _ = root.end(false);
        }
        if self.transaction == Some(part.descriptor) {
            self.transaction = None;
        }
        let mut body = tokens::env_change_end(ENV_DEFECT_TRANSACTION, part.descriptor);
        body.extend(tokens::done(DONE, 0, 0, 0));
        self.send_response(&body)
    }

    pub(super) fn promote(&mut self, session: &mut Session<'_>) -> bool {
        let Some(coordinator) = self.shared.config.coordinator.clone() else {
            return self.send_unavailable(None);
        };
        let open = self.distributed.is_none() && session.in_block();
        let Some(descriptor) = self.transaction.filter(|_| open) else {
            return self.send_error(
                NOT_A_FREE_TRANSACTION,
                16,
                "Only an open local transaction can be promoted to a distributed transaction.",
            );
        };
        let participant = self.new_participant(session);
        let Promoted {
            enlisted,
            token,
            root,
        } = match coordinator.promote(Arc::clone(&participant)) {
            Ok(promoted) => promoted,
            Err(reason) => {
                self.drop_participant(&participant);
                let text = format!("Enlist operation failed: {reason}.");
                return self.send_error(ENLIST_FAILED, 16, &text);
            }
        };
        participant.set_gid(&enlisted);
        let serializable = enlisted.serializable;
        if let Err(error) =
            session.in_connection_dialect(|session| session.join_coordinated_transaction(serializable))
        {
            self.drop_participant(&participant);
            let _ = root.end(false);
            let text = format!("Enlist operation failed: {}.", error.message());
            return self.send_error(ENLIST_FAILED, 16, &text);
        }
        self.distributed = Some(DistributedPart {
            participant,
            descriptor,
            root: Some(root),
            _enlisted: enlisted,
        });
        let mut body = tokens::env_change_promoted(&token);
        body.extend(tokens::done(DONE, 0, 0, 0));
        self.send_response(&body)
    }

    /// Answers the request the coordinator is waiting on, if any, for the session's block:
    /// prepares it (or commits it in one phase), or rolls it back. A block the session no
    /// longer has (rolled back, reset) votes no, so the transaction aborts everywhere.
    pub(super) fn answer_coordinator(&mut self, session: &mut Session<'_>) -> bool {
        let Some(participant) = self.distributed.as_ref().map(|part| Arc::clone(&part.participant)) else {
            self.wire.interrupt = None;
            return true;
        };
        let Some((request, reply)) = participant.take_waiting() else {
            return true;
        };
        let in_block = session.in_block();
        let answer = match request {
            Request::Prepare { .. } if !in_block => Answer::Aborted,
            Request::Prepare { single_phase: true } => {
                match session.in_connection_dialect(|session| session.end_coordinated_transaction(true)) {
                    Ok(()) => Answer::Committed,
                    Err(_) => Answer::Aborted,
                }
            }
            Request::Prepare { single_phase: false } => {
                let gid = participant.gid().to_owned();
                match session.in_connection_dialect(|session| session.prepare_coordinated_transaction(&gid)) {
                    Ok(true) => Answer::Prepared,
                    Ok(false) => Answer::ReadOnly,
                    Err(_) => Answer::Aborted,
                }
            }
            Request::Abort => {
                let _ = session.in_connection_dialect(|session| session.end_coordinated_transaction(false));
                Answer::Aborted
            }
            Request::Commit => Answer::Failed,
        };
        match answer {
            Answer::Prepared => participant.mark_prepared(),
            Answer::Failed => {}
            Answer::ReadOnly | Answer::Committed | Answer::Aborted => participant.mark_ended(answer),
        }
        reply(answer);
        if !participant.is_active() {
            self.finish_distributed();
        }
        true
    }

    fn finish_distributed(&mut self) {
        if self.distributed.as_ref().is_some_and(|part| part.root.is_some()) {
            return;
        }
        let Some(part) = self.distributed.take() else {
            return;
        };
        self.wire.interrupt = None;
        if self.transaction == Some(part.descriptor) {
            self.transaction = None;
        }
        self.ended_distributed = Some(part.descriptor);
    }

    /// A commit or rollback request while the session is in a distributed transaction: the
    /// client ends a promoted transaction through the server, and may roll back one it
    /// enlisted in; `None` for any other request.
    pub(super) fn end_distributed(
        &mut self,
        session: &mut Session<'_>,
        request: &TransactionRequest,
    ) -> Option<bool> {
        let commit = match request {
            TransactionRequest::Commit { .. } => true,
            TransactionRequest::Rollback { name, .. } if name.is_empty() => false,
            _ => return None,
        };
        let mut part = self.distributed.take()?;
        Some(match part.root.take() {
            Some(root) => self.end_root(session, part, root, commit),
            None if commit => {
                self.distributed = Some(part);
                self.send_error(
                    NOT_A_FREE_TRANSACTION,
                    16,
                    "The transaction is a distributed transaction; its coordinator commits it.",
                )
            }
            None => {
                self.wire.interrupt = None;
                let _ = session.in_connection_dialect(|session| session.end_coordinated_transaction(false));
                part.participant.mark_ended(Answer::Aborted);
                self.transaction = None;
                let mut body = tokens::env_change_end(ENV_ROLLBACK_TRANSACTION, part.descriptor);
                body.extend(tokens::done(DONE, 0, 0, 0));
                self.send_response(&body)
            }
        })
    }

    fn end_root(
        &mut self,
        session: &mut Session<'_>,
        part: DistributedPart,
        root: Box<dyn RootTransaction>,
        commit: bool,
    ) -> bool {
        let descriptor = part.descriptor;
        let participant = Arc::clone(&part.participant);
        self.distributed = Some(part);
        let (sender, receiver) = channel();
        let started = std::thread::Builder::new()
            .name("eggdb-tds-dtc-end".into())
            .spawn(move || {
                let _ = sender.send(root.end(commit));
            });
        let outcome = match started {
            Ok(_) => loop {
                match receiver.recv_timeout(POLL_INTERVAL) {
                    Ok(outcome) => break outcome,
                    Err(RecvTimeoutError::Timeout) => {
                        self.answer_coordinator(session);
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        break Err("the coordinator stopped answering".to_owned());
                    }
                }
            },
            Err(error) => Err(error.to_string()),
        };
        self.answer_coordinator(session);
        if participant.is_active() {
            let _ = session.in_connection_dialect(|session| session.end_coordinated_transaction(false));
            participant.mark_ended(Answer::Aborted);
        }
        self.distributed = None;
        self.wire.interrupt = None;
        self.transaction = None;
        self.ended_distributed = None;
        match outcome {
            Ok(true) => {
                let mut body = tokens::env_change_end(ENV_COMMIT_TRANSACTION, descriptor);
                body.extend(tokens::done(DONE, 0, 0, 0));
                self.send_response(&body)
            }
            Ok(false) if !commit => {
                let mut body = tokens::env_change_end(ENV_ROLLBACK_TRANSACTION, descriptor);
                body.extend(tokens::done(DONE, 0, 0, 0));
                self.send_response(&body)
            }
            Ok(false) => self.send_with_error(
                tokens::env_change_end(ENV_ROLLBACK_TRANSACTION, descriptor),
                STOPPED_BY_COORDINATOR,
                "Microsoft Distributed Transaction Coordinator (MS DTC) has stopped this transaction.",
            ),
            Err(reason) => {
                let text = format!(
                    "Microsoft Distributed Transaction Coordinator (MS DTC) has stopped this transaction: {reason}."
                );
                self.send_with_error(
                    tokens::env_change_end(ENV_ROLLBACK_TRANSACTION, descriptor),
                    STOPPED_BY_COORDINATOR,
                    &text,
                )
            }
        }
    }

    /// The connection is reset without keeping its transaction, or closes: its part in a
    /// distributed transaction ends, and a promoted transaction is aborted.
    pub(super) fn abandon_distributed(&mut self) {
        let Some(part) = self.distributed.take() else {
            return;
        };
        self.wire.interrupt = None;
        part.participant.mark_ended(Answer::Aborted);
        if let Some(root) = part.root {
            let _ = root.end(false);
        }
    }
}
