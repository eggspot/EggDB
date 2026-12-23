use crate::foreign::{
    RemoteCanceller, RemoteConnection, RemoteFailure, RemoteNotification, RemoteRequest, RemoteResult, set_remote_connector,
};
use crate::memory_store::MemoryStore;
use crate::server_view_tests::{one, rows, run, state};
use crate::{Session, TransactionStatus};
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, PoisonError};

type Answer = (Result<Vec<RemoteResult>, RemoteFailure>, bool);

static HOSTS: Mutex<BTreeMap<String, &'static MemoryStore>> = Mutex::new(BTreeMap::new());

fn store_at(host: &str) -> &'static MemoryStore {
    let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    hosts.entry(host.to_owned()).or_insert_with(|| Box::leak(Box::new(MemoryStore::default())))
}

fn answer(session: &mut Session<'_>, sql: &str) -> Result<Vec<RemoteResult>, RemoteFailure> {
    let mut results = Vec::new();
    session
        .execute(sql, &mut |result| {
            let columns = result.columns.as_deref().unwrap_or_default();
            results.push(RemoteResult {
                columns: columns.iter().map(|column| column.name.clone()).collect(),
                column_types: columns
                    .iter()
                    .map(|column| column.sql_type.map_or(25, crate::pg_catalog::type_oid))
                    .collect(),
                rows: result.rows.iter().map(|row| row.iter().map(crate::types::Value::to_text).collect()).collect(),
                tag: result.tag.clone(),
            });
        })
        .map_err(|error| RemoteFailure::Server {
            code: error.state().code().to_owned(),
            message: error.message().to_owned(),
        })?;
    Ok(results)
}

struct Neighbour {
    asks: Sender<String>,
    answers: Receiver<Answer>,
    in_transaction: bool,
}

impl RemoteConnection for Neighbour {
    fn run(&mut self, sql: &str) -> Result<Vec<RemoteResult>, RemoteFailure> {
        let lost = || RemoteFailure::Lost("the neighbour is gone".to_owned());
        self.asks.send(sql.to_owned()).map_err(|_| lost())?;
        let (outcome, in_transaction) = self.answers.recv().map_err(|_| lost())?;
        self.in_transaction = in_transaction;
        outcome
    }

    fn canceller(&self) -> Option<RemoteCanceller> {
        Some(Box::new(|| Ok(())))
    }

    fn notifications(&mut self) -> Vec<RemoteNotification> {
        Vec::new()
    }

    fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    fn backend_pid(&self) -> Option<i32> {
        Some(7)
    }
}

/// Connects to a session over the store that stands for the host the source names.
fn connect(request: &RemoteRequest<'_>) -> Result<Box<dyn RemoteConnection>, RemoteFailure> {
    let host = request
        .source
        .split_once('@')
        .and_then(|(_, rest)| rest.split([':', '/']).next())
        .unwrap_or_default()
        .to_owned();
    if host == "nowhere" {
        return Err(RemoteFailure::Lost("no route to nowhere".to_owned()));
    }
    let (asks, asked) = channel::<String>();
    let (answering, answers) = channel::<Answer>();
    std::thread::spawn(move || {
        let mut session = Session::new(store_at(&host));
        while let Ok(sql) = asked.recv() {
            let outcome = answer(&mut session, &sql);
            let in_transaction = !matches!(session.transaction_status(), TransactionStatus::Idle);
            if answering.send((outcome, in_transaction)).is_err() {
                return;
            }
        }
    });
    Ok(Box::new(Neighbour { asks, answers, in_transaction: false }))
}

fn neighbour(host: &str, statements: &[&str]) -> Session<'static> {
    set_remote_connector(Box::new(connect));
    let mut session = Session::new(store_at(host));
    run(&mut session, statements);
    session
}

const BARN: [&str; 2] = [
    "CREATE TABLE eggs (id integer PRIMARY KEY, hen text)",
    "INSERT INTO eggs VALUES (1, 'ada'), (2, 'bea')",
];

#[test]
fn dblink_reads_and_writes_another_server() {
    let mut remote = neighbour("links", &BARN);
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    let at = "host=links user=ada dbname=farm";
    assert_eq!(
        rows(&mut session, &format!("SELECT hen, id + 1 FROM dblink('{at}', 'SELECT id, hen FROM eggs ORDER BY id') AS e(id integer, hen text)")),
        ["ada|2", "bea|3"]
    );
    assert_eq!(state(&mut session, "SELECT * FROM dblink('SELECT 1') AS e(id integer)"), "08003");
    assert_eq!(one(&mut session, &format!("SELECT dblink_connect('barn', '{at}')")), "OK");
    assert_eq!(state(&mut session, &format!("SELECT dblink_connect('barn', '{at}')")), "42710");
    assert_eq!(one(&mut session, "SELECT dblink_get_connections()"), "{barn}");
    assert_eq!(one(&mut session, "SELECT dblink_exec('barn', 'INSERT INTO eggs VALUES (3, ''cleo'')')"), "INSERT 0 1");
    assert_eq!(one(&mut remote, "SELECT count(*) FROM eggs"), "3");
    assert_eq!(one(&mut session, "SELECT dblink_open('barn', 'lay', 'SELECT id FROM eggs ORDER BY id')"), "OK");
    assert_eq!(rows(&mut session, "SELECT * FROM dblink_fetch('barn', 'lay', 2) AS e(id integer)"), ["1", "2"]);
    assert_eq!(rows(&mut session, "SELECT * FROM dblink_fetch('barn', 'lay', 2) AS e(id integer)"), ["3"]);
    assert_eq!(one(&mut session, "SELECT dblink_close('barn', 'lay')"), "OK");
    assert_eq!(state(&mut session, "SELECT dblink_exec('barn', 'SELECT nothing FROM nowhere')"), "42P01");
    assert_eq!(one(&mut session, "SELECT dblink_exec('barn', 'SELECT nothing FROM nowhere', false)"), "ERROR");
    assert_eq!(one(&mut session, "SELECT dblink_disconnect('barn')"), "OK");
    assert_eq!(state(&mut session, "SELECT dblink_disconnect('barn')"), "08003");
    assert_eq!(state(&mut session, "SELECT dblink_connect('host=nowhere')"), "08001");
}

#[test]
fn dblink_builds_statements_from_a_local_row() {
    let store = MemoryStore::default();
    let mut session = Session::new(&store);
    run(&mut session, &BARN);
    assert_eq!(rows(&mut session, "SELECT * FROM dblink_get_pkey('eggs')"), ["1|id"]);
    assert_eq!(
        one(&mut session, "SELECT dblink_build_sql_insert('eggs', '1', 1, '{1}', '{9}')"),
        "INSERT INTO eggs(id,hen) VALUES('9','ada')"
    );
    assert_eq!(one(&mut session, "SELECT dblink_build_sql_delete('eggs', '1', 1, '{9}')"), "DELETE FROM eggs WHERE id = '9'");
    assert_eq!(state(&mut session, "SELECT dblink_build_sql_delete('eggs', '7', 1, '{9}')"), "22023");
}

fn foreign_eggs<'s>(store: &'s MemoryStore, host: &str) -> Session<'s> {
    let mut session = Session::new(store);
    run(
        &mut session,
        &[
            &format!("CREATE SERVER barn FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host '{host}', dbname 'farm')"),
            "CREATE USER MAPPING FOR PUBLIC SERVER barn OPTIONS (user 'ada')",
            "CREATE FOREIGN TABLE laid (number integer OPTIONS (column_name 'id', key 'true'), hen text) SERVER barn OPTIONS (table_name 'eggs')",
        ],
    );
    session
}

#[test]
fn writes_to_a_foreign_table_end_with_the_local_transaction() {
    let mut remote = neighbour("writes", &BARN);
    let store = MemoryStore::default();
    let mut session = foreign_eggs(&store, "writes");
    run(&mut session, &["BEGIN", "INSERT INTO laid VALUES (3, 'cleo')"]);
    assert_eq!(one(&mut remote, "SELECT count(*) FROM eggs"), "2");
    assert_eq!(rows(&mut session, "SELECT number, hen FROM laid ORDER BY number"), ["1|ada", "2|bea", "3|cleo"]);
    run(
        &mut session,
        &["UPDATE laid SET hen = 'dot' WHERE number = 2", "DELETE FROM laid WHERE number = 1", "COMMIT"],
    );
    assert_eq!(rows(&mut remote, "SELECT id, hen FROM eggs ORDER BY id"), ["2|dot", "3|cleo"]);
    run(&mut session, &["BEGIN", "INSERT INTO laid VALUES (4, 'eve')", "ROLLBACK"]);
    assert_eq!(one(&mut remote, "SELECT count(*) FROM eggs"), "2");
    run(&mut session, &["BEGIN", "INSERT INTO laid VALUES (5, 'fay')", "SAVEPOINT s", "INSERT INTO laid VALUES (6, 'gus')"]);
    run(&mut session, &["ROLLBACK TO SAVEPOINT s", "COMMIT"]);
    assert_eq!(rows(&mut remote, "SELECT id FROM eggs ORDER BY id"), ["2", "3", "5"]);
    assert_eq!(state(&mut session, "INSERT INTO laid VALUES (5, 'again')"), "23505");
    assert_eq!(rows(&mut session, "SELECT server_name, valid FROM postgres_fdw_get_connections()"), ["barn|t"]);
    assert_eq!(one(&mut session, "SELECT postgres_fdw_disconnect('barn')"), "t");
    run(&mut session, &["TRUNCATE laid"]);
    assert_eq!(one(&mut remote, "SELECT count(*) FROM eggs"), "0");
}

#[test]
fn a_foreign_table_that_is_not_updatable_refuses_writes() {
    neighbour("fixed", &BARN);
    let store = MemoryStore::default();
    let mut session = foreign_eggs(&store, "fixed");
    run(&mut session, &["ALTER FOREIGN TABLE laid OPTIONS (ADD updatable 'false')"]);
    assert_eq!(state(&mut session, "INSERT INTO laid VALUES (3, 'cleo')"), "55000");
    run(&mut session, &["ALTER FOREIGN TABLE laid OPTIONS (DROP updatable)", "INSERT INTO laid VALUES (3, 'cleo')"]);
}

#[test]
fn foreign_objects_show_their_options_in_the_catalogs() {
    let store = MemoryStore::default();
    let mut session = foreign_eggs(&store, "shown");
    assert_eq!(
        one(&mut session, "SELECT s.srvname, w.fdwname, s.srvoptions FROM pg_foreign_server s JOIN pg_foreign_data_wrapper w ON w.oid = s.srvfdw"),
        "barn|postgres_fdw|{host=shown,dbname=farm}"
    );
    assert_eq!(one(&mut session, "SELECT ftrelid::regclass, ftoptions FROM pg_foreign_table"), "laid|{table_name=eggs}");
    assert_eq!(one(&mut session, "SELECT srvname, usename, umoptions FROM pg_user_mappings"), "barn|public|{user=ada}");
    assert_eq!(
        rows(&mut session, "SELECT option_name, option_value FROM information_schema.foreign_server_options ORDER BY option_name"),
        ["dbname|farm", "host|shown"]
    );
    run(
        &mut session,
        &[
            "ALTER SERVER barn OPTIONS (SET host 'moved', DROP dbname)",
            "ALTER SERVER barn RENAME TO shed",
            "ALTER FOREIGN TABLE laid RENAME COLUMN hen TO layer",
            "ALTER FOREIGN TABLE laid RENAME TO clutch",
        ],
    );
    assert_eq!(one(&mut session, "SELECT srvname, srvoptions FROM pg_foreign_server"), "shed|{host=moved}");
    assert_eq!(
        rows(&mut session, "SELECT column_name FROM information_schema.columns WHERE table_name = 'clutch' ORDER BY ordinal_position"),
        ["number", "layer"]
    );
    assert_eq!(state(&mut session, "CREATE SERVER bad FOREIGN DATA WRAPPER postgres_fdw OPTIONS (colour 'red')"), "HV00D");
    assert_eq!(state(&mut session, "DROP SERVER shed"), "2BP01");
    run(&mut session, &["DROP SERVER shed CASCADE"]);
    assert_eq!(rows(&mut session, "SELECT relname FROM pg_class WHERE relname = 'clutch'"), Vec::<String>::new());
}
