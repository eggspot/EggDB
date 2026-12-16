use crate::blocking::{BlockingCommand, WaiterRegistry};
use crate::clients::{Activity, Clients};
use crate::commands::{Client, Context};
use crate::keyspace::{EntryVisitor, KeysRead, KeysWrite, Keyspace};
use crate::notifications::{self, Notifications};
use crate::pops::OnWrongType;
use crate::protocol::{ProtocolError, ReadAhead, Reply, RequestReader};
use crate::pubsub::{Hub, Kind, Queued};
use crate::scripting::Scripts;
use crate::transactions::execute_with_transactions;
use eggdb_platform::connection_limits::{MemoryBudget, UNCOUNTED_BUFFER_BYTES};
use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ACCEPT_POLL: Duration = Duration::from_millis(100);
const READ_POLL: Duration = Duration::from_millis(200);

/// How the RESP server runs. Its `Debug` output never shows the password's hash.
#[derive(Clone)]
pub struct ServerConfig {
    /// The SHA-256 of the password clients give with `AUTH` (as `requirepass` asks), or
    /// `None` for none; the password itself is not kept.
    pub password_sha256: Option<[u8; 32]>,
    /// The most connections served at once.
    pub max_connections: usize,
    /// The memory every connection's requests and replies hold together, shared with the
    /// server's other listeners.
    pub memory_budget: Arc<MemoryBudget>,
    /// Whether the server answers as a Redis Cluster of one node that holds every slot
    /// (`CLUSTER` commands, `cluster_enabled:1`), for cluster clients.
    pub cluster: bool,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerConfig")
            .field("requires_password", &self.password_sha256.is_some())
            .field("max_connections", &self.max_connections)
            .field("memory_budget", &self.memory_budget)
            .field("cluster", &self.cluster)
            .finish()
    }
}

const OUT_OF_BUDGET: &str =
    "OOM command not allowed: the server's connections already hold their memory budget";

fn reply_room(budget: &MemoryBudget, held_bytes: usize, pending_bytes: usize) -> usize {
    budget
        .limit_bytes()
        .saturating_sub(budget.used_bytes())
        .saturating_add(held_bytes)
        .saturating_sub(pending_bytes)
        .max(UNCOUNTED_BUFFER_BYTES)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

struct StopAwareStream<'s> {
    stream: TcpStream,
    stop: &'s (dyn Fn() -> bool + Sync),
}

impl io::Read for StopAwareStream<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if (self.stop)() {
                return Ok(0);
            }
            match self.stream.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                other => return other,
            }
        }
    }
}

struct RecordingKeys<'k, 'w> {
    inner: &'k mut dyn KeysWrite,
    written: &'w mut Vec<Vec<u8>>,
    deleted: &'w mut Vec<Vec<u8>>,
}

impl KeysRead for RecordingKeys<'_, '_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.inner.get(key)
    }

    fn keys(&self) -> Result<Vec<Vec<u8>>, String> {
        self.inner.keys()
    }

    fn visit_keys(
        &self,
        visit: &mut dyn FnMut(Vec<u8>) -> Result<bool, String>,
    ) -> Result<(), String> {
        self.inner.visit_keys(visit)
    }

    fn scan(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        self.inner.scan(prefix)
    }

    fn visit_prefix(&self, prefix: &[u8], visit: &mut EntryVisitor<'_>) -> Result<(), String> {
        self.inner.visit_prefix(prefix, visit)
    }
}

impl KeysWrite for RecordingKeys<'_, '_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), String> {
        self.inner.put(key, value)?;
        self.written.push(key.to_vec());
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<bool, String> {
        let deleted = self.inner.delete(key)?;
        if deleted {
            self.deleted.push(key.to_vec());
        }
        Ok(deleted)
    }

    fn clear(&mut self) -> Result<(), String> {
        self.inner.clear()
    }
}

struct NotifyingKeyspace<'k> {
    inner: &'k dyn Keyspace,
    written: RefCell<Vec<(u32, Vec<u8>)>>,
    deleted: RefCell<Vec<(u32, Vec<u8>)>>,
}

impl NotifyingKeyspace<'_> {
    fn take_written(&self) -> Vec<(u32, Vec<u8>)> {
        self.written
            .try_borrow_mut()
            .map(|mut written| std::mem::take(&mut *written))
            .unwrap_or_default()
    }

    fn take_deleted(&self) -> Vec<(u32, Vec<u8>)> {
        self.deleted
            .try_borrow_mut()
            .map(|mut deleted| std::mem::take(&mut *deleted))
            .unwrap_or_default()
    }
}

impl Keyspace for NotifyingKeyspace<'_> {
    fn read(
        &self,
        db: u32,
        body: &mut dyn FnMut(&dyn KeysRead) -> Result<(), String>,
    ) -> Result<(), String> {
        self.inner.read(db, body)
    }

    fn write(
        &self,
        db: u32,
        body: &mut dyn FnMut(&mut dyn KeysWrite) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut written = Vec::new();
        let mut deleted = Vec::new();
        self.inner.write(db, &mut |keys| {
            written.clear();
            deleted.clear();
            body(&mut RecordingKeys {
                inner: keys,
                written: &mut written,
                deleted: &mut deleted,
            })
        })?;
        if let Ok(mut recorded) = self.written.try_borrow_mut() {
            recorded.extend(written.into_iter().map(|key| (db, key)));
        }
        if let Ok(mut recorded) = self.deleted.try_borrow_mut() {
            recorded.extend(deleted.into_iter().map(|key| (db, key)));
        }
        Ok(())
    }

    fn read_record(&self, name: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.inner.read_record(name)
    }

    fn write_record(&self, name: &[u8], value: Option<&[u8]>) -> Result<(), String> {
        self.inner.write_record(name, value)
    }
}

struct Connection<'s> {
    id: u64,
    hub: &'s Hub,
    writer: Arc<Mutex<TcpStream>>,
    outbox: Option<(Sender<Queued>, Arc<AtomicUsize>)>,
}

impl Connection<'_> {
    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.write_all(bytes)
    }

    fn read_ahead(&self, reader: &mut RequestReader<StopAwareStream<'_>>) -> ReadAhead {
        let mut stream = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stream.set_nonblocking(true).is_err() {
            return ReadAhead::Closed;
        }
        let ahead = reader.read_ahead(&mut |buffer| stream.read(buffer));
        if stream.set_nonblocking(false).is_err() {
            return ReadAhead::Closed;
        }
        ahead
    }

    fn start_outbox(&mut self, resp3: bool) {
        if self.outbox.is_some() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel::<Queued>();
        let pending = Arc::new(AtomicUsize::new(0));
        let writer = Arc::clone(&self.writer);
        let forwarded = Arc::clone(&pending);
        let started = std::thread::Builder::new()
            .name("eggdb-resp-push".to_owned())
            .spawn(move || {
                for Queued { frame, held } in receiver {
                    forwarded.fetch_sub(1, Ordering::AcqRel);
                    let mut stream = writer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let written = stream.write_all(&frame);
                    drop(held);
                    if written.is_err() {
                        return;
                    }
                }
            });
        if started.is_ok() {
            self.hub
                .attach(self.id, resp3, sender.clone(), Arc::clone(&pending));
            self.outbox = Some((sender, pending));
        }
    }

    fn pubsub(&mut self, client: &Client, name: &str, args: &[Vec<u8>]) -> Option<Vec<Reply>> {
        let kind = match name {
            "subscribe" | "unsubscribe" => Kind::Channel,
            "psubscribe" | "punsubscribe" => Kind::Pattern,
            "ssubscribe" | "sunsubscribe" => Kind::Shard,
            "publish" | "spublish" => {
                return Some(vec![match args {
                    [channel, message] if name == "spublish" => {
                        Reply::Integer(self.hub.publish_shard(channel, message) as i64)
                    }
                    [channel, message] => Reply::Integer(self.hub.publish(channel, message) as i64),
                    _ => Reply::Error(format!(
                        "ERR wrong number of arguments for '{name}' command"
                    )),
                }]);
            }
            _ => return None,
        };
        let subscribe = name.ends_with("subscribe") && !name.contains("unsub");
        if subscribe && args.is_empty() {
            return Some(vec![Reply::Error(format!(
                "ERR wrong number of arguments for '{name}' command"
            ))]);
        }
        if client.queued.is_some() {
            return None;
        }
        self.start_outbox(client.resp3);
        Some(self.hub.change(self.id, kind, subscribe, args))
    }
}

#[derive(Clone, Copy)]
struct Shared<'s> {
    hub: &'s Hub,
    waiters: &'s WaiterRegistry,
    clients: &'s Clients,
    notifications: &'s Notifications,
    scripts: &'s Scripts,
    logins: Option<&'s (dyn crate::commands::Logins + Sync)>,
    sql: Option<&'s dyn crate::sql_bridge::SqlSessions>,
}

const READ_ONLY_WRITE: &str = "NOPERM this user may only read: it has no permission to run commands that write";

fn logged_in(client: &mut Client, access: crate::commands::LoginAccess, user: &[u8]) {
    client.authenticated = true;
    client.read_only = access == crate::commands::LoginAccess::Read;
    client.user = String::from_utf8(user.to_vec()).ok();
}

/// Answers `AUTH <user> <password>` for a user `logins` knows; `None` to leave the command to
/// the default user's check.
fn role_auth(
    logins: Option<&(dyn crate::commands::Logins + Sync)>,
    name: &str,
    arguments: &[Vec<u8>],
    client: &mut Client,
) -> Option<Reply> {
    let logins = logins?;
    let [_, user, password] = arguments else {
        return None;
    };
    if name != "auth" {
        return None;
    }
    let access = logins.check(user, password)?;
    logged_in(client, access, user);
    Some(Reply::ok())
}

/// Takes `AUTH <user> <password>` out of a `HELLO` when `logins` knows the user, logging the
/// client in, so the rest of the `HELLO` runs as usual.
fn role_hello(
    logins: Option<&(dyn crate::commands::Logins + Sync)>,
    name: &str,
    arguments: Vec<Vec<u8>>,
    client: &mut Client,
) -> Vec<Vec<u8>> {
    let Some(logins) = logins else {
        return arguments;
    };
    if name != "hello" {
        return arguments;
    }
    let Some(at) = arguments
        .iter()
        .position(|argument| argument.eq_ignore_ascii_case(b"auth"))
    else {
        return arguments;
    };
    let (Some(user), Some(password)) = (arguments.get(at + 1), arguments.get(at + 2)) else {
        return arguments;
    };
    let Some(access) = logins.check(user, password) else {
        return arguments;
    };
    let user = user.clone();
    logged_in(client, access, &user);
    let mut kept = arguments;
    kept.drain(at..at + 3);
    kept
}

fn config_command(
    context: &Context<'_>,
    client: &mut Client,
    arguments: &[Vec<u8>],
    notifications: &Notifications,
) -> Reply {
    let lower = |word: &Vec<u8>| String::from_utf8_lossy(word).to_ascii_lowercase();
    match arguments.get(1).map(lower).as_deref() {
        Some("set") if arguments.len() == 4 && lower(&arguments[2]) == notifications::PARAMETER => {
            match notifications.set(&arguments[3]) {
                Ok(()) => Reply::ok(),
                Err(error) => Reply::Error(error),
            }
        }
        Some("get") => {
            let mut reply = execute_with_transactions(context, client, arguments);
            let asked = arguments[2..].iter().any(|pattern| {
                crate::commands::glob(&pattern.to_ascii_lowercase(), notifications::PARAMETER.as_bytes())
            });
            if let (Reply::Array(Some(items)), true) = (&mut reply, asked) {
                items.push(Reply::bulk(notifications::PARAMETER));
                items.push(Reply::bulk(notifications::format(notifications.flags())));
            }
            reply
        }
        _ => execute_with_transactions(context, client, arguments),
    }
}

fn activity_of(client: &Client, hub: &Hub, id: u64) -> Activity {
    let (channels, patterns, shard_channels) = hub.held_by_kind(id);
    Activity {
        name: client.name.clone(),
        db: client.db,
        resp3: client.resp3,
        channels,
        patterns,
        shard_channels,
        queued: client.queued.as_ref().map(Vec::len),
        watched: client.watched.len(),
        command: String::new(),
    }
}

fn serve_connection(
    stream: TcpStream,
    id: u64,
    shared: &Shared<'_>,
    keyspace: &dyn Keyspace,
    config: &ServerConfig,
    stop: &(dyn Fn() -> bool + Sync),
) {
    let Shared {
        hub,
        waiters,
        clients,
        notifications,
        scripts,
        logins,
        sql,
    } = *shared;
    if stream.set_read_timeout(Some(READ_POLL)).is_err() || stream.set_nodelay(true).is_err() {
        return;
    }
    let Ok(local_address) = stream.local_addr() else {
        return;
    };
    if let Ok(peer_address) = stream.peer_addr() {
        let peer_address = eggdb_platform::connection_limits::real_peer(local_address, peer_address);
        clients.register(id, peer_address, local_address, stream.try_clone().ok());
    }
    let notifying = NotifyingKeyspace {
        inner: keyspace,
        written: RefCell::default(),
        deleted: RefCell::default(),
    };
    let guarded = eggdb_keyspace::ReadOnlyKeyspace {
        inner: &notifying,
        refusal: READ_ONLY_WRITE,
    };
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let mut connection = Connection {
        id,
        hub,
        writer: Arc::new(Mutex::new(writer)),
        outbox: None,
    };
    let mut reader = RequestReader::new(StopAwareStream { stream, stop });
    let mut client = Client {
        authenticated: config.password_sha256.is_none(),
        ..Client::default()
    };
    let mut out = Vec::new();
    let mut held = config.memory_budget.empty_reservation();
    let mut sql_session: Option<Box<dyn crate::sql_bridge::SqlSession + '_>> = None;
    loop {
        let read = reader
            .next_request_within(&mut |declared| held.hold_if_large(declared.saturating_mul(2)));
        let arguments = match read {
            Ok(arguments) => arguments,
            Err(ProtocolError::Closed) => break,
            Err(ProtocolError::OverBudget(_)) => {
                Reply::Error(OUT_OF_BUDGET.to_owned()).encode(&mut out, client.resp3);
                let _ = connection.send(&out);
                break;
            }
            Err(ProtocolError::Invalid(message)) => {
                Reply::Error(format!("ERR {message}")).encode(&mut out, client.resp3);
                let _ = connection.send(&out);
                break;
            }
        };
        let name = arguments
            .first()
            .map(|first| String::from_utf8_lossy(first).to_ascii_lowercase())
            .unwrap_or_default();
        let user_before = client.user.clone();
        let arguments = role_hello(logins, &name, arguments, &mut client);
        let subscribed = hub.held(id) > 0;
        let in_sql_block = sql_session.as_ref().is_some_and(|session| session.in_block());
        let replies = if let Some(reply) = role_auth(logins, &name, &arguments, &mut client) {
            vec![reply]
        } else if !client.authenticated
            && name != "auth"
            && name != "hello"
            && name != "quit"
        {
            vec![Reply::Error("NOAUTH Authentication required.".to_owned())]
        } else if let Some(replies) =
            connection.pubsub(&client, &name, arguments.get(1..).unwrap_or_default())
        {
            replies
        } else if subscribed && !client.resp3 && !matches!(name.as_str(), "ping" | "quit" | "reset")
        {
            vec![Reply::Error(format!(
                "ERR Can't execute '{name}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context"
            ))]
        } else if name == "eggdb.sql" && client.queued.is_none() {
            vec![crate::sql_bridge::sql_command(
                &mut sql_session,
                sql,
                &client,
                arguments.get(1..).unwrap_or_default(),
            )]
        } else {
            let block_keyspace;
            let keyspace_for_client: &dyn Keyspace = match sql_session.as_deref_mut() {
                Some(session) if in_sql_block => {
                    block_keyspace = crate::sql_bridge::BlockKeyspace::new(session);
                    &block_keyspace
                }
                _ if client.read_only => &guarded,
                _ => &notifying,
            };
            let context = Context {
                keyspace: keyspace_for_client,
                password_sha256: config.password_sha256.as_ref(),
                now_ms: now_ms(),
                reply_room_bytes: reply_room(&config.memory_budget, held.bytes(), out.len()),
                blocked_clients: waiters.blocked_clients(),
                scripts: Some(scripts),
            };
            let blocking = if client.queued.is_none() && !in_sql_block {
                BlockingCommand::parse(&name, arguments.get(1..).unwrap_or_default())
            } else {
                None
            };
            match blocking {
                None if name == "cluster" && config.cluster => vec![crate::cluster::command(
                    &context,
                    &mut client,
                    arguments.get(1..).unwrap_or_default(),
                    local_address,
                )],
                None if name == "cluster" => vec![Reply::Error(
                    "ERR This instance has cluster support disabled".to_owned(),
                )],
                None if name == "config" && client.queued.is_none() => {
                    vec![config_command(&context, &mut client, &arguments, notifications)]
                }
                None if name == "client" && client.queued.is_none() => {
                    match clients.command(id, arguments.get(1..).unwrap_or_default()) {
                        Some(reply) => vec![reply],
                        None => vec![execute_with_transactions(&context, &mut client, &arguments)],
                    }
                }
                None => vec![execute_with_transactions(&context, &mut client, &arguments)],
                Some(Err(error)) => vec![Reply::Error(error)],
                Some(Ok(mut command)) => {
                    let db = client.db;
                    match command.attempt(&context, db, OnWrongType::Refuse) {
                        Some(reply) => vec![reply],
                        None => {
                            if !out.is_empty() {
                                if connection.send(&out).is_err() {
                                    break;
                                }
                                out.clear();
                                out.shrink_to(UNCOUNTED_BUFFER_BYTES);
                            }
                            let reply_room_bytes =
                                reply_room(&config.memory_budget, held.bytes(), 0);
                            let mut retry = |command: &mut BlockingCommand| {
                                let context = Context {
                                    keyspace: keyspace_for_client,
                                    password_sha256: config.password_sha256.as_ref(),
                                    now_ms: now_ms(),
                                    reply_room_bytes,
                                    blocked_clients: waiters.blocked_clients(),
                                    scripts: Some(scripts),
                                };
                                command.attempt(&context, db, OnWrongType::Wait)
                            };
                            let mut abandoned =
                                || stop() || connection.read_ahead(&mut reader) != ReadAhead::Open;
                            match waiters.wait(
                                db,
                                &mut command,
                                READ_POLL,
                                &mut retry,
                                &mut abandoned,
                            ) {
                                Some(reply) => vec![reply],
                                None => break,
                            }
                        }
                    }
                }
            }
        };
        if client.user != user_before {
            sql_session = None;
        }
        let written = notifying.take_written();
        let deleted = notifying.take_deleted();
        waiters.notify_written(&written);
        for (channel, message) in notifications.events(&arguments, &written, &deleted) {
            hub.publish(&channel, &message);
        }
        clients.seen(id, activity_of(&client, hub, id), &arguments);
        let replied_from = out.len();
        for reply in &replies {
            reply.encode(&mut out, client.resp3);
        }
        drop(arguments);
        if !held.hold_if_large(out.len()) {
            out.truncate(replied_from);
            Reply::Error(OUT_OF_BUDGET.to_owned()).encode(&mut out, client.resp3);
            out.shrink_to(UNCOUNTED_BUFFER_BYTES);
            held.hold_if_large(out.len());
        }
        let quitting = name == "quit" || clients.is_killed(id) || client.failed_logins >= crate::commands::MOST_FAILED_LOGINS;
        if quitting || !reader.has_buffered() {
            if connection.send(&out).is_err() {
                break;
            }
            out.clear();
            out.shrink_to(UNCOUNTED_BUFFER_BYTES);
            held.hold_if_large(0);
        }
        if quitting {
            break;
        }
    }
    hub.detach(id);
    clients.remove(id);
}

/// Serves RESP clients on `listener` from `keyspace`, a thread per connection, until `stop`
/// turns true; returns how many connections were open then.
pub fn serve(
    keyspace: &(dyn Keyspace + Sync),
    listener: &TcpListener,
    config: &ServerConfig,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    serve_with_logins(keyspace, listener, config, None, stop, log)
}

/// Serves as [`serve_with_logins`] does, also answering `EGGDB.SQL` with SQL sessions `sql`
/// opens, one per connection that uses it, whose open transaction blocks the connection's
/// key-value commands join (#147).
pub fn serve_with_sql(
    keyspace: &(dyn Keyspace + Sync),
    listener: &TcpListener,
    config: &ServerConfig,
    logins: Option<&(dyn crate::commands::Logins + Sync)>,
    sql: Option<&dyn crate::sql_bridge::SqlSessions>,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    serve_connections(keyspace, listener, config, logins, sql, stop, log)
}

/// Serves as [`serve`] does, also letting clients log in as the users `logins` knows with
/// `AUTH <user> <password>` (D1364); a user that may only read gets `NOPERM` for every write.
pub fn serve_with_logins(
    keyspace: &(dyn Keyspace + Sync),
    listener: &TcpListener,
    config: &ServerConfig,
    logins: Option<&(dyn crate::commands::Logins + Sync)>,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    serve_connections(keyspace, listener, config, logins, None, stop, log)
}

fn serve_connections(
    keyspace: &(dyn Keyspace + Sync),
    listener: &TcpListener,
    config: &ServerConfig,
    logins: Option<&(dyn crate::commands::Logins + Sync)>,
    sql: Option<&dyn crate::sql_bridge::SqlSessions>,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) -> io::Result<usize> {
    listener.set_nonblocking(true)?;
    let active = AtomicUsize::new(0);
    let hub = Hub::new(Arc::clone(&config.memory_budget));
    let waiters = WaiterRegistry::default();
    let clients = Clients::default();
    let notifications = Notifications::default();
    let scripts = Scripts::default();
    for message in crate::functions::restore_saved(&scripts, keyspace) {
        log(&message);
    }
    let shared = Shared {
        hub: &hub,
        waiters: &waiters,
        clients: &clients,
        notifications: &notifications,
        scripts: &scripts,
        logins,
        sql,
    };
    let next_id = AtomicU64::new(1);
    std::thread::scope(|scope| {
        while !stop() {
            let (stream, peer) = match eggdb_platform::accept_tcp(listener) {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_POLL);
                    continue;
                }
                Err(error) => {
                    log(&format!("accepting a connection failed: {error}"));
                    std::thread::sleep(ACCEPT_POLL);
                    continue;
                }
            };
            if stream.set_nonblocking(false).is_err() {
                continue;
            }
            if active.fetch_add(1, Ordering::AcqRel) >= config.max_connections {
                active.fetch_sub(1, Ordering::AcqRel);
                log(&format!(
                    "{peer}  connection refused: max number of clients reached"
                ));
                let mut stream = stream;
                let _ = stream.write_all(b"-ERR max number of clients reached\r\n");
                continue;
            }
            let active = &active;
            let shared = &shared;
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            let spawned = std::thread::Builder::new()
                .name("eggdb-resp".to_owned())
                .spawn_scoped(scope, move || {
                    serve_connection(stream, id, shared, keyspace, config, stop);
                    active.fetch_sub(1, Ordering::AcqRel);
                });
            if spawned.is_err() {
                active.fetch_sub(1, Ordering::AcqRel);
            }
        }
    });
    Ok(active.load(Ordering::Acquire))
}
