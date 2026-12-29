use crate::messages::{MAX_STARTUP_PACKET_BYTES, Outbox};
use eggdb_platform::connection_limits::{LoginTicket, MemoryBudget, Reservation};
use eggdb_platform::idle_sockets::SocketHandle;
use eggdb_tls::{ServerConnection, SessionInfo};
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(200);
const SHORTEST_WAIT: Duration = Duration::from_millis(1);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const READ_CHUNK_BYTES: usize = 64 * 1024;
const CLOSE_LINGER: Duration = Duration::from_millis(200);
const CLOSE_LINGER_BYTES: usize = 256 * 1024;
const FLUSH_ABOVE_BYTES: usize = 256 * 1024;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const UNBUDGETED_MESSAGE_BYTES: usize = READ_CHUNK_BYTES;

#[derive(Debug)]
pub(crate) enum WireError {
    Closed,
    Stopping,
    TimedOut,
    TooLarge(usize),
    OverBudget(usize),
    Io,
}

pub(crate) struct Wire<'a> {
    stream: ServerConnection,
    peeked: Option<u8>,
    stop: &'a (dyn Fn() -> bool + Sync),
    pub(crate) deadline: Option<Instant>,
    pub(crate) outbox: Outbox,
    pub(crate) login: Option<LoginTicket<'a>>,
    pub(crate) budget: Option<&'a MemoryBudget>,
    message_reservation: Option<Reservation<'a>>,
    read_timeout: Duration,
    closed: bool,
    pub(crate) terminate: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Drop for Wire<'_> {
    fn drop(&mut self) {
        self.close_gracefully();
    }
}

impl<'a> Wire<'a> {
    pub(crate) fn new(
        stream: ServerConnection,
        stop: &'a (dyn Fn() -> bool + Sync),
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        stream.set_blocking()?;
        stream.set_nodelay()?;
        stream.set_read_timeout(Some(POLL_INTERVAL))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        Ok(Self {
            stream,
            peeked: None,
            stop,
            deadline,
            outbox: Outbox::new(),
            login: None,
            budget: None,
            message_reservation: None,
            read_timeout: POLL_INTERVAL,
            closed: false,
            terminate: None,
        })
    }

    fn next_wait(&self) -> Result<Duration, WireError> {
        if (self.stop)() || self.is_told_to_end() {
            return Err(WireError::Stopping);
        }
        if self.login.as_ref().is_some_and(LoginTicket::is_evicted) {
            return Err(WireError::TimedOut);
        }
        match self.deadline {
            None => Ok(POLL_INTERVAL),
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(WireError::TimedOut);
                }
                Ok(left.clamp(SHORTEST_WAIT, POLL_INTERVAL))
            }
        }
    }

    fn set_read_timeout(&mut self, wait: Duration) -> Result<(), WireError> {
        self.stream
            .set_read_timeout(Some(wait))
            .map_err(|_| WireError::Io)?;
        self.read_timeout = wait;
        Ok(())
    }

    fn read_exact(&mut self, buffer: &mut [u8]) -> Result<(), WireError> {
        let mut filled = 0;
        if let (Some(byte), Some(first)) = (self.peeked, buffer.first_mut()) {
            *first = byte;
            self.peeked = None;
            filled = 1;
        }
        while filled < buffer.len() {
            filled += self.read_some(&mut buffer[filled..])?;
        }
        Ok(())
    }

    /// Reads what there is, or nothing after a short wait.
    fn read_some(&mut self, buffer: &mut [u8]) -> Result<usize, WireError> {
        let wait = self.next_wait()?;
        if wait != self.read_timeout {
            self.set_read_timeout(wait)?;
        }
        match self.stream.read(buffer) {
            Ok(0) => Err(WireError::Closed),
            Ok(count) => Ok(count),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(0)
            }
            Err(_) => Err(WireError::Io),
        }
    }

    /// Whether an administrator told the connection to end.
    pub(crate) fn is_told_to_end(&self) -> bool {
        self.terminate
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }

    /// The socket the client's bytes come on, when an event loop can wait for it.
    pub(crate) fn socket(&self) -> Option<SocketHandle> {
        match &self.stream {
            ServerConnection::Local(stream) => SocketHandle::of_local(stream),
            stream => stream.tcp().map(SocketHandle::of_tcp),
        }
    }

    fn read_body(&mut self, length: usize) -> Result<Vec<u8>, WireError> {
        let mut body = Vec::new();
        while body.len() < length {
            let start = body.len();
            let chunk = (length - start).min(READ_CHUNK_BYTES);
            body.resize(start + chunk, 0);
            self.read_exact(&mut body[start..])?;
        }
        Ok(body)
    }

    pub(crate) fn read_startup_packet(&mut self) -> Result<Vec<u8>, WireError> {
        let mut length = [0u8; 4];
        self.read_exact(&mut length)?;
        let length = u32::from_be_bytes(length) as usize;
        if !(8..=MAX_STARTUP_PACKET_BYTES).contains(&length) {
            return Err(WireError::TooLarge(length));
        }
        self.read_body(length - 4)
    }

    pub(crate) fn read_message(&mut self, limit: usize) -> Result<(u8, Vec<u8>), WireError> {
        let mut header = [0u8; 5];
        self.read_exact(&mut header)?;
        self.read_after_header(header, limit)
    }

    /// The next message; `None` when none has begun for `quiet`.
    pub(crate) fn read_message_within(
        &mut self,
        limit: usize,
        quiet: Option<Duration>,
    ) -> Result<Option<(u8, Vec<u8>)>, WireError> {
        let Some(quiet) = quiet else {
            return self.read_message(limit).map(Some);
        };
        let mut header = [0u8; 5];
        let mut filled = 0;
        if let Some(byte) = self.peeked.take() {
            header[0] = byte;
            filled = 1;
        }
        let since = Instant::now();
        while filled < header.len() {
            if filled == 0 && since.elapsed() >= quiet {
                return Ok(None);
            }
            filled += self.read_some(&mut header[filled..])?;
        }
        self.read_after_header(header, limit).map(Some)
    }

    fn read_after_header(
        &mut self,
        header: [u8; 5],
        limit: usize,
    ) -> Result<(u8, Vec<u8>), WireError> {
        let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if length < 4 || length - 4 > limit {
            return Err(WireError::TooLarge(length));
        }
        self.reserve_message(length)?;
        let body = self.read_body(length - 4)?;
        Ok((header[0], body))
    }

    /// Gives back the memory budget a large message held, once the message is handled.
    pub(crate) fn release_message_reservation(&mut self) {
        self.message_reservation = None;
    }

    fn reserve_message(&mut self, length: usize) -> Result<(), WireError> {
        let Some(budget) = self.budget else {
            return Ok(());
        };
        if length <= UNBUDGETED_MESSAGE_BYTES {
            self.message_reservation = None;
            return Ok(());
        }
        let reserved = match &mut self.message_reservation {
            Some(reservation) => reservation.resize(length),
            None => {
                self.message_reservation = budget.reserve(length);
                self.message_reservation.is_some()
            }
        };
        if reserved {
            Ok(())
        } else {
            Err(WireError::OverBudget(length))
        }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        if !self.outbox.is_empty() {
            let result = self.stream.write_all(self.outbox.bytes());
            self.outbox.clear();
            result?;
        }
        self.stream.flush()
    }

    pub(crate) fn flush_if_large(&mut self) -> io::Result<()> {
        if self.outbox.bytes().len() >= FLUSH_ABOVE_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    pub(crate) fn close_gracefully(&mut self) {
        if std::mem::replace(&mut self.closed, true) {
            return;
        }
        let _ = self.stream.set_write_timeout(Some(CLOSE_LINGER));
        self.stream.close_tls();
        self.stream.shutdown_write();
        let deadline = Instant::now() + CLOSE_LINGER;
        let mut buffer = [0u8; 8 * 1024];
        let mut discarded = 0;
        while discarded < CLOSE_LINGER_BYTES {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            match self.stream.drain(&mut buffer, left) {
                Ok(0) => return,
                Ok(count) => discarded += count,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return,
            }
        }
    }

    pub(crate) fn peer(&self) -> String {
        self.stream.peer_text()
    }

    /// What the outside calls the client, for `peer` and `ident` rules.
    pub(crate) fn outside_name(
        &self,
        method: &eggdb_auth::AuthMethod,
    ) -> Option<Result<String, String>> {
        eggdb_sql::sign_in_rules::outside_name(
            method,
            || self.stream.local_user(),
            self.stream.ends(),
        )
    }

    pub(crate) fn peer_ip(&self) -> Option<std::net::IpAddr> {
        self.stream.peer_ip()
    }

    pub(crate) fn is_local(&self) -> bool {
        self.stream.is_local()
    }

    pub(crate) fn peer_is_loopback(&self) -> bool {
        self.stream.peer_is_loopback()
    }

    pub(crate) fn wait_for_message(&mut self) -> Result<bool, WireError> {
        if self.peeked.is_some() {
            return Ok(true);
        }
        let wait = self.next_wait()?;
        if wait != self.read_timeout {
            self.set_read_timeout(wait)?;
        }
        let mut byte = [0u8; 1];
        match self.stream.read(&mut byte) {
            Ok(0) => Err(WireError::Closed),
            Ok(_) => {
                self.peeked = Some(byte[0]);
                Ok(true)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(_) => Err(WireError::Io),
        }
    }

    pub(crate) fn peek_byte(&mut self) -> Result<u8, WireError> {
        if let Some(byte) = self.peeked {
            return Ok(byte);
        }
        let mut byte = [0u8; 1];
        self.read_exact(&mut byte)?;
        self.peeked = Some(byte[0]);
        Ok(byte[0])
    }

    pub(crate) fn start_tls(&mut self, config: &eggdb_tls::ServerConfig) -> Result<(), String> {
        let prefix: Vec<u8> = self.peeked.take().into_iter().collect();
        let timeout = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
            .unwrap_or(TLS_HANDSHAKE_TIMEOUT);
        self.stream
            .upgrade(config, prefix, timeout, Some(POLL_INTERVAL))
            .map_err(|error| error.to_string())?;
        self.read_timeout = POLL_INTERVAL;
        Ok(())
    }

    pub(crate) fn tls(&self) -> Option<&SessionInfo> {
        self.stream.tls()
    }
}
