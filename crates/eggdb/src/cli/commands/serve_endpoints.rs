use eggdb::sql::Store;
use eggdb_sql::{DatabaseDirectory, KeyValueRead, KeyValueStore, TsqlEndpoint, started_tsql_endpoints};
use eggdb_tdswire::{ListenError, ServerConfig};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Where `eggdb serve` opens a listener for each started T-SQL endpoint.
pub(super) struct EndpointListeners<'a, D> {
    pub(super) store: &'a Store<'a>,
    pub(super) directory: &'a D,
    pub(super) config: &'a ServerConfig,
    pub(super) stop: &'a (dyn Fn() -> bool + Sync),
    pub(super) log: &'a (dyn Fn(&str) + Sync),
}

struct OpenEndpoint<'scope> {
    endpoint: TsqlEndpoint,
    closing: Arc<AtomicBool>,
    server: ScopedJoinHandle<'scope, ()>,
}

fn address_of(endpoint: &TsqlEndpoint, with_tls: bool) -> Option<SocketAddr> {
    let ip = match &endpoint.address {
        Some(written) => written.parse().ok()?,
        None if with_tls => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    Some(SocketAddr::new(ip, endpoint.port))
}

impl<'a, D: DatabaseDirectory + Sync> EndpointListeners<'a, D> {
    /// Opens and closes listeners as endpoints are started, changed, stopped and dropped,
    /// until the server stops.
    pub(super) fn run(&self) {
        std::thread::scope(|scope| {
            let mut open: Vec<OpenEndpoint<'_>> = Vec::new();
            let mut refused: HashSet<(String, u16, Option<String>)> = HashSet::new();
            let mut seen = None;
            while !(self.stop)() {
                if let Some((version, wanted)) = self.started_since(seen) {
                    seen = version;
                    self.close_unwanted(&mut open, &wanted);
                    refused.retain(|(name, port, address)| {
                        wanted.iter().any(|endpoint| {
                            endpoint.name == *name && endpoint.port == *port && endpoint.address == *address
                        })
                    });
                    for endpoint in wanted {
                        let key = (endpoint.name.clone(), endpoint.port, endpoint.address.clone());
                        if refused.contains(&key) || open.iter().any(|running| running.endpoint == endpoint) {
                            continue;
                        }
                        match self.open(scope, endpoint) {
                            Ok(running) => open.push(running),
                            Err(message) => {
                                (self.log)(&message);
                                refused.insert(key);
                            }
                        }
                    }
                }
                self.pause();
            }
            for running in &open {
                running.closing.store(true, Ordering::Release);
            }
        });
    }

    fn pause(&self) {
        let mut waited = Duration::ZERO;
        while waited < CHECK_INTERVAL && !(self.stop)() {
            std::thread::sleep(STOP_POLL_INTERVAL);
            waited += STOP_POLL_INTERVAL;
        }
    }

    fn started_since(&self, seen: Option<u64>) -> Option<(Option<u64>, Vec<TsqlEndpoint>)> {
        let snapshot = self.store.begin_read().ok()?;
        let version = snapshot.committed_version();
        if version.is_some() && version == seen {
            return None;
        }
        match started_tsql_endpoints(&snapshot) {
            Ok(endpoints) => Some((version, endpoints)),
            Err(error) => {
                (self.log)(&format!("cannot read the endpoints: {error}"));
                None
            }
        }
    }

    fn close_unwanted(&self, open: &mut Vec<OpenEndpoint<'_>>, wanted: &[TsqlEndpoint]) {
        let (kept, closing): (Vec<_>, Vec<_>) = open
            .drain(..)
            .partition(|running| wanted.contains(&running.endpoint) && !running.server.is_finished());
        *open = kept;
        for running in &closing {
            running.closing.store(true, Ordering::Release);
        }
        for running in closing {
            let _ = running.server.join();
            (self.log)(&format!("endpoint {} closed port {}", running.endpoint.name, running.endpoint.port));
        }
    }

    fn open<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        endpoint: TsqlEndpoint,
    ) -> Result<OpenEndpoint<'scope>, String> {
        let with_tls = self.config.tls.is_some();
        let address = address_of(&endpoint, with_tls)
            .ok_or_else(|| format!("endpoint {} has no usable address", endpoint.name))?;
        let listener = eggdb_tdswire::listen(address, with_tls).map_err(|error| match error {
            ListenError::NotLoopback(_) => format!(
                "endpoint {} cannot listen on {address}: other machines need TLS (--tls-cert and --tls-key)",
                endpoint.name
            ),
            ListenError::Io(error) => {
                format!("endpoint {} cannot listen on {address}: {error}", endpoint.name)
            }
        })?;
        (self.log)(&format!("endpoint {} listens on {address}", endpoint.name));
        let closing = Arc::new(AtomicBool::new(false));
        let asked_to_close = Arc::clone(&closing);
        let name = endpoint.name.clone();
        let server = scope.spawn(move || {
            let stop = || asked_to_close.load(Ordering::Acquire) || (self.stop)();
            let served = eggdb_tdswire::serve_directory_with_local(
                self.directory,
                &listener,
                None,
                self.config,
                &stop,
                self.log,
            );
            if let Err(error) = served {
                (self.log)(&format!("endpoint {name} stopped: {error}"));
            }
        });
        Ok(OpenEndpoint {
            endpoint,
            closing,
            server,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::address_of;
    use eggdb_sql::TsqlEndpoint;

    fn endpoint(address: Option<&str>) -> TsqlEndpoint {
        TsqlEndpoint {
            name: "sales".to_owned(),
            port: 1500,
            address: address.map(str::to_owned),
        }
    }

    #[test]
    fn an_endpoint_on_every_address_stays_on_this_machine_without_tls() {
        let shown = |address, with_tls| address_of(&endpoint(address), with_tls).map(|found| found.to_string());
        assert_eq!(shown(None, false).as_deref(), Some("127.0.0.1:1500"));
        assert_eq!(shown(None, true).as_deref(), Some("0.0.0.0:1500"));
        assert_eq!(shown(Some("::1"), false).as_deref(), Some("[::1]:1500"));
        assert_eq!(shown(Some("nowhere"), false), None);
    }
}
