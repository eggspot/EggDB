//! Connections that wait in the event loop while their clients are quiet (#171): they keep what
//! their sessions had, and answer, hear and end as if they had kept their threads.

use crate::common::{Client, Message, TestServer, tags};
use std::time::Duration;

const LONGER_THAN_PARKING: Duration = Duration::from_millis(1_600);

fn first_value(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .find(|message| message.tag == b'D')
        .and_then(|message| message.row().into_iter().next().flatten())
}

fn value(client: &mut Client, sql: &str) -> String {
    let replies = client.query(sql);
    first_value(&replies).unwrap_or_else(|| panic!("{sql}: {}", tags(&replies)))
}

#[test]
fn a_quiet_session_keeps_everything_it_had() {
    let mut server = TestServer::start(8);
    let (mut client, _) = Client::login(server.address);
    for sql in [
        "SET application_name = 'henhouse'",
        "CREATE TEMP TABLE eggs (id integer)",
        "INSERT INTO eggs VALUES (1), (2)",
        "PREPARE counted AS SELECT count(*) FROM eggs",
        "SELECT pg_advisory_lock(42)",
    ] {
        client.query(sql);
    }
    let pid = value(&mut client, "SELECT pg_backend_pid()");
    for _ in 0..2 {
        std::thread::sleep(LONGER_THAN_PARKING);
        assert_eq!(value(&mut client, "SHOW application_name"), "henhouse");
        assert_eq!(value(&mut client, "EXECUTE counted"), "2");
        assert_eq!(value(&mut client, "SELECT pg_backend_pid()"), pid);
    }
    let (mut other, _) = Client::login(server.address);
    assert_eq!(value(&mut other, "SELECT pg_try_advisory_lock(42)"), "f");
    drop(client);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(value(&mut other, "SELECT pg_try_advisory_lock(42)"), "t");
    server.stop();
}

#[test]
fn an_open_transaction_and_a_seed_survive_the_quiet() {
    let mut server = TestServer::start(8);
    let (mut client, _) = Client::login(server.address);
    client.query("CREATE TABLE eggs (id integer)");
    client.query("BEGIN");
    client.query("INSERT INTO eggs VALUES (1)");
    std::thread::sleep(LONGER_THAN_PARKING);
    client.query("INSERT INTO eggs VALUES (2)");
    client.query("COMMIT");
    assert_eq!(value(&mut client, "SELECT count(*) FROM eggs"), "2");
    let drawn = |client: &mut Client, pause: Duration| {
        client.query("SELECT setseed(0.5)");
        std::thread::sleep(pause);
        value(client, "SELECT random()")
    };
    let at_once = drawn(&mut client, Duration::ZERO);
    assert_eq!(drawn(&mut client, LONGER_THAN_PARKING), at_once);
    let (mut other, _) = Client::login(server.address);
    assert_ne!(
        value(&mut other, "SELECT random()"),
        value(&mut other, "SELECT random()")
    );
    server.stop();
}

#[test]
fn a_parked_listener_hears_and_a_parked_session_is_terminated() {
    let mut server = TestServer::start(8);
    let (mut listener, _) = Client::login(server.address);
    let (mut sender, _) = Client::login(server.address);
    listener.query("LISTEN eggs");
    let pid = value(&mut listener, "SELECT pg_backend_pid()");
    std::thread::sleep(LONGER_THAN_PARKING);
    sender.query("NOTIFY eggs, 'laid'");
    let heard = listener.read().expect("a notification while parked");
    assert_eq!(heard.tag, b'A');
    std::thread::sleep(LONGER_THAN_PARKING);
    assert_eq!(
        value(&mut sender, &format!("SELECT pg_terminate_backend({pid})")),
        "t"
    );
    let ended = listener.read().expect("the reason");
    assert_eq!((ended.tag, ended.code()), (b'E', "57P01".to_owned()));
    assert!(listener.read().is_none());
    server.stop();
}

#[test]
fn parked_sessions_time_out_and_end_with_the_server() {
    let mut server = TestServer::start(8);
    let (mut client, _) = Client::login(server.address);
    client.query("SET idle_session_timeout = '2500ms'");
    let ended = client.read().expect("the reason");
    assert_eq!((ended.tag, ended.code()), (b'E', "57P05".to_owned()));
    let mut quiet: Vec<Client> = (0..6).map(|_| Client::login(server.address).0).collect();
    std::thread::sleep(LONGER_THAN_PARKING);
    assert_eq!(server.stop(), quiet.len());
    for client in &mut quiet {
        assert_eq!(client.read().expect("the reason").code(), "57P01");
    }
}
