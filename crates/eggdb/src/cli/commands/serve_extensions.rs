//! `--extension-listen <extension>=<address>` (#163): serves the protocol of an installed
//! extension, whose WebAssembly module speaks to every client from its sandbox.

use eggdb::sql::Store;
use eggdb_auth::scram::ScramVerifier;
use eggdb_pgwire::ServerConfig;
use eggdb_platform::connection_limits::MemoryBudget;
use eggdb_sql::{KeyValueStore, ProtocolConnection, ProtocolHost, Session};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const ACCEPT_POLL: Duration = Duration::from_millis(100);
const READ_POLL: Duration = Duration::from_millis(200);
const WRITE_LIMIT: Duration = Duration::from_secs(5);
const READ_CHUNK_BYTES: usize = 16 << 10;
const MOST_MODULE_MEMORY: usize = 16 << 20;

/// The listener of one extension's protocol, and what its connections share.
pub(super) struct ExtensionServer<'a> {
    pub(super) extension: &'a str,
    pub(super) listener: &'a TcpListener,
    pub(super) store: &'a Store<'a>,
    pub(super) config: &'a ServerConfig,
    pub(super) memory: &'a MemoryBudget,
    pub(super) stop: &'a (dyn Fn() -> bool + Sync),
    pub(super) log: &'a (dyn Fn(&str) + Sync),
}

fn knows(store: &Store<'_>, config: &ServerConfig, user: &str, password: &str) -> bool {
    if user == config.user {
        return config.verifier.matches_password(password.as_bytes());
    }
    let stored = store
        .begin_read()
        .and_then(|reader| eggdb_sql::login_verifier(&reader, user))
        .ok()
        .flatten();
    stored
        .and_then(|text| ScramVerifier::from_stored(&text))
        .is_some_and(|verifier| verifier.matches_password(password.as_bytes()))
}

impl ExtensionServer<'_> {
    /// Serves clients until the server stops.
    pub(super) fn run(&self) {
        if let Err(error) = self.listener.set_nonblocking(true) {
            (self.log)(&format!(
                "extension {} cannot listen: {error}",
                self.extension
            ));
            return;
        }
        let active = AtomicUsize::new(0);
        let active = &active;
        std::thread::scope(|scope| {
            while !(self.stop)() {
                let Ok((stream, peer)) = eggdb_platform::accept_tcp(self.listener) else {
                    std::thread::sleep(ACCEPT_POLL);
                    continue;
                };
                let is_ready = stream.set_nonblocking(false).is_ok()
                    && stream.set_read_timeout(Some(READ_POLL)).is_ok()
                    && stream.set_write_timeout(Some(WRITE_LIMIT)).is_ok()
                    && stream.set_nodelay(true).is_ok();
                if !is_ready {
                    continue;
                }
                if active.fetch_add(1, Ordering::AcqRel) >= self.config.max_connections {
                    active.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let spawned = std::thread::Builder::new()
                    .name("eggdb-extension".to_owned())
                    .spawn_scoped(scope, move || {
                        if let Err(message) = self.converse(&stream) {
                            (self.log)(&format!("extension {}: {peer}: {message}", self.extension));
                        }
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
                if spawned.is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            }
        });
    }

    fn converse(&self, stream: &TcpStream) -> Result<(), String> {
        let _held = self
            .memory
            .reserve(MOST_MODULE_MEMORY)
            .ok_or_else(|| "the connections' memory limit is reached".to_owned())?;
        let shown = |error: eggdb_sql::SqlError| error.to_string();
        let mut session = Session::new(self.store);
        let protocol = session
            .extension_protocol(self.extension, &self.config.database)
            .map_err(shown)?;
        let session = RefCell::new(session);
        let host = ProtocolHost {
            send: Box::new(|bytes| {
                let mut client = stream;
                client.write_all(bytes).is_ok()
            }),
            knows: Box::new(|user, password| knows(self.store, self.config, user, password)),
            is_owner: Box::new(|user| user == self.config.user),
        };
        let mut connection = ProtocolConnection::open(&protocol, &session, host).map_err(shown)?;
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        let mut client = stream;
        while !(self.stop)() {
            let read = match client.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            };
            if !connection
                .receive(chunk.get(..read).unwrap_or_default())
                .map_err(shown)?
            {
                return Ok(());
            }
        }
        Ok(())
    }
}
