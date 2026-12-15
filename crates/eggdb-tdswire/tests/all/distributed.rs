use crate::common::{Client, Limits, TestServer, Token, errors, rows};
use eggdb_tdswire::distributed::{
    Answer, Enlisted, Participant, Promoted, Request, RootTransaction, TransactionCoordinator,
};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TM_GET_DTC_ADDRESS: u16 = 0;
const TM_PROPAGATE_XACT: u16 = 1;
const TM_BEGIN_XACT: u16 = 5;
const TM_PROMOTE_XACT: u16 = 6;
const TM_COMMIT_XACT: u16 = 7;

fn ask(participant: &Participant, request: Request) -> Answer {
    let (sender, receiver) = channel();
    participant.ask(
        request,
        Box::new(move |answer| {
            let _ = sender.send(answer);
        }),
    );
    receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the participant answers")
}

fn enlisted(first: u8) -> Enlisted {
    Enlisted {
        unit_of_work: [first; 16],
        recovery: vec![1, 2, 3],
        serializable: true,
        held: Box::new(()),
    }
}

#[derive(Debug, Default)]
struct FakeCoordinator {
    participants: Mutex<Vec<Arc<Participant>>>,
}

impl FakeCoordinator {
    fn last(&self) -> Arc<Participant> {
        Arc::clone(self.participants.lock().unwrap().last().expect("a participant"))
    }
}

struct FakeRoot(Arc<Participant>);

impl RootTransaction for FakeRoot {
    fn end(self: Box<Self>, commit: bool) -> Result<bool, String> {
        if commit {
            Ok(ask(&self.0, Request::Prepare { single_phase: true }) == Answer::Committed)
        } else {
            ask(&self.0, Request::Abort);
            Ok(false)
        }
    }
}

impl TransactionCoordinator for FakeCoordinator {
    fn whereabouts(&self) -> Result<Vec<u8>, String> {
        Ok(vec![0xAB, 0xCD])
    }

    fn enlist(&self, cookie: &[u8], participant: Arc<Participant>) -> Result<Enlisted, String> {
        if cookie == b"refuse" {
            return Err("the transaction is gone".to_owned());
        }
        self.participants.lock().unwrap().push(participant);
        Ok(enlisted(cookie[0]))
    }

    fn promote(&self, participant: Arc<Participant>) -> Result<Promoted, String> {
        self.participants.lock().unwrap().push(Arc::clone(&participant));
        Ok(Promoted {
            enlisted: enlisted(0x42),
            token: vec![9, 9],
            root: Box::new(FakeRoot(participant)),
        })
    }

    fn outcome_after_restart(&self, _recovery: &[u8]) -> Result<Option<bool>, String> {
        Ok(None)
    }

    fn recovery_finished(&self) {}
}

fn server_with_coordinator() -> (TestServer, Arc<FakeCoordinator>) {
    let coordinator = Arc::new(FakeCoordinator::default());
    let shared: Arc<dyn TransactionCoordinator> = coordinator.clone();
    let server = TestServer::start_limited(
        8,
        Limits {
            idle_timeout: None,
            memory_budget: Arc::default(),
            coordinator: Some(shared),
        },
    );
    (server, coordinator)
}

fn environment_changes(tokens: &[Token]) -> Vec<(u8, Vec<u8>)> {
    tokens
        .iter()
        .filter_map(|token| match token {
            Token::EnvChange { kind, new, .. } => Some((*kind, new.clone())),
            _ => None,
        })
        .collect()
}

fn propagate(client: &mut Client, cookie: &[u8]) -> Vec<Token> {
    let mut payload = (cookie.len() as u16).to_le_bytes().to_vec();
    payload.extend_from_slice(cookie);
    client.transaction(TM_PROPAGATE_XACT, &payload)
}

fn with_table(server: &TestServer) -> Client {
    let mut client = Client::login(server.address);
    let created = client.batch("CREATE TABLE ledger (id INT PRIMARY KEY, amount INT)");
    assert!(errors(&created).is_empty(), "{created:?}");
    client
}

fn count(server: &TestServer) -> Vec<Vec<Option<String>>> {
    let mut other = Client::login(server.address);
    rows(&other.batch("SELECT COUNT(*) AS n FROM ledger"))
}

#[test]
fn without_a_coordinator_the_distributed_requests_answer_error_8501() {
    let server = TestServer::start(8);
    let mut client = Client::login(server.address);
    let answer = client.transaction(TM_GET_DTC_ADDRESS, &[0, 0]);
    assert_eq!(errors(&answer)[0].0, 8501, "{answer:?}");
    let enlisting = propagate(&mut client, &[1, 2, 3]);
    assert_eq!(errors(&enlisting)[0].0, 8501, "{enlisting:?}");
    assert_eq!(rows(&client.batch("SELECT 1 AS one")), vec![vec![Some("1".to_owned())]]);
}

#[test]
fn the_coordinator_address_comes_back_as_one_binary_value() {
    let (server, _) = server_with_coordinator();
    let mut client = Client::login(server.address);
    let answer = client.transaction(TM_GET_DTC_ADDRESS, &[0, 0]);
    assert_eq!(rows(&answer), vec![vec![Some("abcd".to_owned())]], "{answer:?}");
}

#[test]
fn an_enlisted_session_commits_in_one_phase_when_the_coordinator_asks() {
    let (server, coordinator) = server_with_coordinator();
    let mut client = with_table(&server);
    let enlisting = propagate(&mut client, &[5, 6, 7]);
    assert!(errors(&enlisting).is_empty(), "{enlisting:?}");
    assert_eq!(environment_changes(&enlisting)[0].0, 11);
    let inserted = client.batch("INSERT INTO ledger VALUES (1, 10)");
    assert!(errors(&inserted).is_empty(), "{inserted:?}");
    let participant = coordinator.last();
    assert_eq!(ask(&participant, Request::Prepare { single_phase: true }), Answer::Committed);
    assert_eq!(count(&server), vec![vec![Some("1".to_owned())]]);
    let next = client.batch("SELECT amount FROM ledger");
    assert_eq!(environment_changes(&next).first().map(|change| change.0), Some(17), "{next:?}");
    assert_eq!(rows(&next), vec![vec![Some("10".to_owned())]]);
}

#[test]
fn an_abort_from_the_coordinator_rolls_the_session_back() {
    let (server, coordinator) = server_with_coordinator();
    let mut client = with_table(&server);
    propagate(&mut client, &[8]);
    client.batch("INSERT INTO ledger VALUES (2, 20)");
    assert_eq!(ask(&coordinator.last(), Request::Abort), Answer::Aborted);
    assert_eq!(count(&server), vec![vec![Some("0".to_owned())]]);
}

#[test]
fn a_store_that_cannot_prepare_votes_no_and_keeps_nothing() {
    let (server, coordinator) = server_with_coordinator();
    let mut client = with_table(&server);
    propagate(&mut client, &[9]);
    client.batch("INSERT INTO ledger VALUES (3, 30)");
    assert_eq!(ask(&coordinator.last(), Request::Prepare { single_phase: false }), Answer::Aborted);
    assert_eq!(count(&server), vec![vec![Some("0".to_owned())]]);
}

#[test]
fn a_refused_import_answers_error_8509_and_leaves_the_session_free() {
    let (server, _) = server_with_coordinator();
    let mut client = with_table(&server);
    let refused = propagate(&mut client, b"refuse");
    assert_eq!(errors(&refused)[0].0, 8509, "{refused:?}");
    let inserted = client.batch("INSERT INTO ledger VALUES (4, 40)");
    assert!(errors(&inserted).is_empty(), "{inserted:?}");
    assert_eq!(count(&server), vec![vec![Some("1".to_owned())]]);
}

#[test]
fn leaving_the_transaction_with_an_empty_cookie_rolls_back_and_defects() {
    let (server, coordinator) = server_with_coordinator();
    let mut client = with_table(&server);
    propagate(&mut client, &[3]);
    client.batch("INSERT INTO ledger VALUES (5, 50)");
    let left = propagate(&mut client, &[]);
    assert_eq!(environment_changes(&left)[0].0, 12, "{left:?}");
    assert_eq!(count(&server), vec![vec![Some("0".to_owned())]]);
    assert_eq!(ask(&coordinator.last(), Request::Prepare { single_phase: false }), Answer::Aborted);
}

#[test]
fn a_closed_connection_votes_no() {
    let (server, coordinator) = server_with_coordinator();
    let mut client = with_table(&server);
    propagate(&mut client, &[4]);
    client.batch("INSERT INTO ledger VALUES (6, 60)");
    drop(client);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(ask(&coordinator.last(), Request::Prepare { single_phase: true }), Answer::Aborted);
    assert_eq!(count(&server), vec![vec![Some("0".to_owned())]]);
}

#[test]
fn a_promoted_local_transaction_commits_through_the_coordinator() {
    let (server, _) = server_with_coordinator();
    let mut client = with_table(&server);
    let begun = client.transaction(TM_BEGIN_XACT, &[4, 0]);
    assert!(errors(&begun).is_empty(), "{begun:?}");
    client.batch("INSERT INTO ledger VALUES (7, 70)");
    let promoted = client.transaction(TM_PROMOTE_XACT, &[]);
    assert!(errors(&promoted).is_empty(), "{promoted:?}");
    assert_eq!(environment_changes(&promoted), vec![(15, vec![9, 9])]);
    let committed = client.transaction(TM_COMMIT_XACT, &[0, 0]);
    assert!(errors(&committed).is_empty(), "{committed:?}");
    assert_eq!(environment_changes(&committed)[0].0, 9, "{committed:?}");
    assert_eq!(count(&server), vec![vec![Some("1".to_owned())]]);
}
