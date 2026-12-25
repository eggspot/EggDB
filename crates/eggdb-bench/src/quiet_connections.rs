use crate::allocations::CountingAllocator;
use crate::baseline::Metric;
use crate::bench_file::BenchFile;
use crate::database::failed;
use crate::measure;
use eggdb::{Database, Durability, Options};
use eggdb_auth::scram::ScramVerifier;
use eggdb_pgwire::client::{PgClient, parse_postgres_url_with_password};
use eggdb_pgwire::{ServerConfig, listen_on_loopback};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(crate) const QUERY: &str = "pg.query_beside_quiet_connections";

const QUIET_CONNECTIONS: usize = 500;
const PASSWORD: &str = "bench";
const UNTIL_PARKED: Duration = Duration::from_millis(1_500);

fn config() -> ServerConfig {
    ServerConfig {
        user: "bench".to_owned(),
        verifier: ScramVerifier::of_password(PASSWORD, b"0123456789abcdef", 4096),
        database: "main".to_owned(),
        max_connections: QUIET_CONNECTIONS + 8,
        authentication_timeout: Duration::from_secs(30),
        idle_timeout: None,
        memory_budget: Arc::default(),
        auth_rules: None,
        tls: None,
        logical_replication: false,
    }
}

fn connected(port: u16) -> Result<PgClient, String> {
    let url = format!("postgres://bench:{PASSWORD}@127.0.0.1:{port}/main?sslmode=disable");
    PgClient::connect(&parse_postgres_url_with_password(&url)?).map_err(|error| error.to_string())
}

fn repeated(client: &mut PgClient, iterations: u64) -> Result<(), String> {
    for _ in 0..iterations {
        client
            .simple_query("SELECT 1")
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(crate) fn query(_allocator: &CountingAllocator) -> Result<Vec<Metric>, String> {
    let file = BenchFile::new("quiet-connections")?;
    let db = Database::open_with(&file.path, Options::new().durability(Durability::Off))
        .map_err(failed("open"))?;
    let store = db.sql_store();
    let stopping = AtomicBool::new(false);
    let config = config();
    let crowded = listen_on_loopback("127.0.0.1:0".parse().map_err(failed("address"))?)
        .map_err(|error| error.to_string())?;
    let empty = listen_on_loopback("127.0.0.1:0".parse().map_err(failed("address"))?)
        .map_err(|error| error.to_string())?;
    let port = |listener: &std::net::TcpListener| {
        listener
            .local_addr()
            .map(|address| address.port())
            .map_err(failed("port"))
    };
    let (crowded_port, empty_port) = (port(&crowded)?, port(&empty)?);
    std::thread::scope(|scope| {
        for listener in [&crowded, &empty] {
            let (store, config, stopping) = (&store, &config, &stopping);
            scope.spawn(move || {
                let _ = eggdb_pgwire::serve(
                    store,
                    listener,
                    config,
                    &|| stopping.load(Ordering::Acquire),
                    &|_| {},
                );
            });
        }
        let measured = (|| {
            let mut quiet = Vec::with_capacity(QUIET_CONNECTIONS);
            for _ in 0..QUIET_CONNECTIONS {
                let mut client = connected(crowded_port)?;
                repeated(&mut client, 1)?;
                quiet.push(client);
            }
            std::thread::sleep(UNTIL_PARKED);
            let (mut beside, mut alone) = (connected(crowded_port)?, connected(empty_port)?);
            let measured = measure::paired(
                &mut |iterations| repeated(&mut beside, iterations),
                &mut |iterations| repeated(&mut alone, iterations),
            )?;
            let woken = measure::median(
                &mut quiet
                    .iter_mut()
                    .map(|client| {
                        let started = std::time::Instant::now();
                        repeated(client, 1).map(|()| started.elapsed().as_nanos() as f64)
                    })
                    .collect::<Result<Vec<f64>, String>>()?,
            );
            Ok(vec![
                Metric::ratio(QUERY, "ratio_to_no_other_connection", measured.ratio),
                Metric::reported(QUERY, "ns_per_query", measured.subject_ns),
                Metric::reported(QUERY, "ns_to_wake_a_quiet_connection", woken),
            ])
        })();
        stopping.store(true, Ordering::Release);
        measured
    })
}
