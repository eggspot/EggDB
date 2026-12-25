//! `CREATE SUBSCRIPTION` between two running servers: the publisher's rows are copied, its
//! changes follow, an error is counted, and dropping the subscription drops the publisher's slot.

use eggdb_pgwire::client::{PgClient, parse_postgres_url_with_password};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "s3cret";
const PATIENCE: Duration = Duration::from_secs(60);

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn serve(label: &str, options: &[&str], sources: &str) -> Server {
    let directory = std::env::temp_dir().join(format!(
        "eggdb-subscriptions-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    eggdb::Database::open_with(
        directory.join("main.eggdb"),
        eggdb::Options::new().create_if_missing(true),
    )
    .unwrap()
    .close()
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_eggdb"))
        .arg("serve")
        .arg(&directory)
        .args(["--listen", "0"])
        .args(options)
        .env("EGGDB_PASSWORD", PASSWORD)
        .env("EGGDB_FOREIGN_SOURCES", sources)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first = String::new();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    output.read_line(&mut first).unwrap();
    std::thread::spawn(move || std::io::copy(&mut output, &mut std::io::sink()));
    let port = first
        .split("\"port\":")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("no port in {first}"));
    Server {
        child,
        port,
        directory,
    }
}

impl Server {
    fn client(&self) -> PgClient {
        let options = parse_postgres_url_with_password(&format!(
            "postgres://eggdb:{PASSWORD}@127.0.0.1:{}/main?sslmode=disable",
            self.port
        ))
        .unwrap();
        PgClient::connect(&options).unwrap()
    }
}

fn answer(client: &mut PgClient, sql: &str) -> Vec<String> {
    client
        .simple_query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .into_iter()
        .flat_map(|result| result.rows)
        .map(|row| {
            let cells: Vec<String> = row.into_iter().map(Option::unwrap_or_default).collect();
            cells.join("|")
        })
        .collect()
}

fn eventually(client: &mut PgClient, sql: &str, expected: &[&str]) {
    let started = Instant::now();
    loop {
        let found = answer(client, sql);
        if found == expected {
            return;
        }
        assert!(
            started.elapsed() < PATIENCE,
            "{sql}: {found:?}, not {expected:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_subscription_copies_then_follows_and_drops_its_slot() {
    let publisher = serve("publisher", &["--pg-replication"], "");
    let source = format!("postgresql://eggdb@127.0.0.1:{}/main", publisher.port);
    let subscriber = serve("subscriber", &[], &source);
    let (mut there, mut here) = (publisher.client(), subscriber.client());
    answer(
        &mut there,
        "CREATE TABLE orders (id integer PRIMARY KEY, state text, total numeric(8,2));
         INSERT INTO orders VALUES (1, 'new', 10.50), (2, NULL, 0);
         CREATE PUBLICATION sales FOR TABLE orders",
    );
    answer(
        &mut here,
        "CREATE TABLE orders (id integer PRIMARY KEY, state text, total numeric(8,2), seen boolean DEFAULT true)",
    );
    answer(
        &mut here,
        &format!(
            "CREATE SUBSCRIPTION feed CONNECTION 'host=127.0.0.1 port={} dbname=main user=eggdb password={PASSWORD} sslmode=disable' PUBLICATION sales",
            publisher.port
        ),
    );
    let all = "SELECT id, state, total, seen FROM orders ORDER BY id";
    eventually(&mut here, all, &["1|new|10.50|t", "2||0.00|t"]);
    answer(
        &mut there,
        "BEGIN; UPDATE orders SET state = 'sent' WHERE id = 1; INSERT INTO orders VALUES (3, 'it''s', 7); COMMIT;
         DELETE FROM orders WHERE id = 2",
    );
    eventually(&mut here, all, &["1|sent|10.50|t", "3|it's|7.00|t"]);
    eventually(
        &mut here,
        "SELECT srsubstate FROM pg_subscription_rel",
        &["r"],
    );
    assert_eq!(
        answer(
            &mut here,
            "SELECT subname, pid IS NOT NULL FROM pg_stat_subscription"
        ),
        ["feed|t"]
    );

    answer(&mut here, "INSERT INTO orders VALUES (4, 'mine', 1)");
    answer(&mut there, "INSERT INTO orders VALUES (4, 'theirs', 2)");
    eventually(
        &mut here,
        "SELECT confl_insert_exists > 0 FROM pg_stat_subscription_stats",
        &["t"],
    );
    assert_eq!(
        answer(&mut here, "SELECT state FROM orders WHERE id = 4"),
        ["mine"]
    );
    answer(&mut here, "DELETE FROM orders WHERE id = 4");
    eventually(
        &mut here,
        "SELECT state FROM orders WHERE id = 4",
        &["theirs"],
    );

    let slots = "SELECT slot_name FROM pg_replication_slots";
    assert_eq!(answer(&mut there, slots), ["feed"]);
    answer(&mut here, "DROP SUBSCRIPTION feed");
    assert!(answer(&mut there, slots).is_empty());
    assert!(answer(&mut here, "SELECT subname FROM pg_subscription").is_empty());
}
