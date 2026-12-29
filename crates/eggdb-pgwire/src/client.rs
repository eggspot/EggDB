//! A client for PostgreSQL's wire protocol v3, so EggDB can read a running PostgreSQL database:
//! TCP with TLS as libpq's `sslmode` asks, SCRAM-SHA-256 (with `-PLUS` channel binding over TLS)
//! or a cleartext password over TLS, the simple query protocol, the extended one with named
//! prepared statements and answers read a row at a time, `COPY ... TO STDOUT` and `COPY ... FROM
//! STDIN`, cancel requests, and the copy-both stream of logical replication.

use eggdb_crypto::{
    SHA256_DIGEST_BYTES, base64_decode, base64_encode, constant_time_eq, hmac_sha256,
    pbkdf2_hmac_sha256, sha256,
};
use eggdb_tls::verify::TrustStore;
use eggdb_tls::{ClientConfig, ServerVerification, TlsError, TlsStream};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

const PROTOCOL_3_0: u32 = 196_608;
const SSL_REQUEST_CODE: u32 = 80_877_103;
const CANCEL_REQUEST_CODE: u32 = 80_877_102;
const NOT_A_COPY_SQLSTATE: &str = "0A000";
const DEFAULT_PORT: u16 = 5432;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_MESSAGE_BYTES: usize = 1 << 30;
const CLIENT_NONCE_BYTES: usize = 18;

/// How the client uses TLS, as libpq's `sslmode` names it, ordered from the least protection to
/// the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SslMode {
    /// Never TLS.
    Disable,
    /// TLS when the server offers it, without checking the certificate (libpq's default).
    Prefer,
    /// TLS always, without checking the certificate.
    Require,
    /// TLS always, with a certificate chain to `sslrootcert`.
    VerifyCa,
    /// TLS always, with a certificate chain to `sslrootcert` that names the host.
    VerifyFull,
}

impl SslMode {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "disable" => Self::Disable,
            "allow" | "prefer" => Self::Prefer,
            "require" => Self::Require,
            "verify-ca" => Self::VerifyCa,
            "verify-full" => Self::VerifyFull,
            _ => return None,
        })
    }

    /// The name libpq uses.
    pub fn name(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }
}

/// Where and how to connect, read from a `postgres://` URL. Its `Debug` output shows whether a
/// password is set, never the password.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectOptions {
    /// The host name or address.
    pub host: String,
    /// The port.
    pub port: u16,
    /// The user to log in as.
    pub user: String,
    /// The database.
    pub database: String,
    /// The password, from outside the URL.
    pub password: Option<String>,
    /// The TLS mode.
    pub ssl_mode: SslMode,
    /// The trusted roots for `verify-ca` and `verify-full`.
    pub ssl_root_cert: Option<PathBuf>,
    /// Whether to open a logical replication connection (`replication=database`).
    pub replication: bool,
}

impl std::fmt::Debug for ConnectOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectOptions")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("password", &self.password.as_ref().map(|_| HIDDEN_SECRET))
            .field("ssl_mode", &self.ssl_mode)
            .field("ssl_root_cert", &self.ssl_root_cert)
            .field("replication", &self.replication)
            .finish()
    }
}

const HIDDEN_SECRET: &str = "***";

impl ConnectOptions {
    /// The URL without a password, for messages.
    pub fn shown(&self) -> String {
        format!(
            "postgres://{}@{}:{}/{}",
            self.user, self.host, self.port, self.database
        )
    }
}

fn percent_decoded(part: &str, text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text
                .get(index + 1..index + 3)
                .filter(|pair| pair.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| format!("the URL's {part} has a broken %-escape"))?;
            decoded.push(hex);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| format!("the URL's {part} is not UTF-8 once decoded"))
}

/// Reads `postgres://user@host[:port]/database[?sslmode=...&sslrootcert=...]`. A password in the
/// URL is refused: process listings show it.
pub fn parse_postgres_url(url: &str) -> Result<ConnectOptions, String> {
    parse_url(url, UrlPassword::Refused)
}

/// Reads the same URLs as [`parse_postgres_url`], and also takes a password from
/// `user:password@` or `?password=`: for callers inside a process, such as the C API, whose URL
/// no process listing shows.
pub fn parse_postgres_url_with_password(url: &str) -> Result<ConnectOptions, String> {
    parse_url(url, UrlPassword::Taken)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UrlPassword {
    Refused,
    Taken,
}

const MOST_SCRAM_ITERATIONS: u32 = 1_000_000;

const PASSWORD_IN_URL: &str = "the password is in the URL, where every user's ps shows it; set PGPASSWORD or pass --password-file";

fn parse_url(url: &str, passwords: UrlPassword) -> Result<ConnectOptions, String> {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .ok_or_else(|| "the source must start with postgres:// or postgresql://".to_owned())?;
    let (main, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = main.split_once('/').unwrap_or((main, ""));
    let (user_part, host_part) = authority
        .rsplit_once('@')
        .ok_or_else(|| "the URL names no user: write postgres://user@host/database".to_owned())?;
    let (user_part, password) = match user_part.split_once(':') {
        None => (user_part, None),
        Some(_) if passwords == UrlPassword::Refused => return Err(PASSWORD_IN_URL.to_owned()),
        Some((user_part, password)) => (user_part, Some(percent_decoded("password", password)?)),
    };
    let user = percent_decoded("user", user_part)?;
    if user.is_empty() {
        return Err("the URL names no user: write postgres://user@host/database".to_owned());
    }
    let (host, port) = if let Some(bracketed) = host_part.strip_prefix('[') {
        let (address, after) = bracketed
            .split_once(']')
            .ok_or_else(|| "the URL's IPv6 address has no closing ]".to_owned())?;
        let port = after.strip_prefix(':').unwrap_or("");
        (address.to_owned(), port)
    } else {
        match host_part.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), port),
            None => (host_part.to_owned(), ""),
        }
    };
    if host.is_empty() {
        return Err("the URL names no host".to_owned());
    }
    let port = if port.is_empty() {
        DEFAULT_PORT
    } else {
        port.parse()
            .map_err(|_| format!("'{port}' is not a port number"))?
    };
    let database = if database.is_empty() {
        user.clone()
    } else {
        percent_decoded("database", database)?
    };
    let mut options = ConnectOptions {
        host,
        port,
        user,
        database,
        password,
        ssl_mode: SslMode::Prefer,
        ssl_root_cert: None,
        replication: false,
    };
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decoded("parameter", value)?;
        match name {
            "sslmode" => {
                options.ssl_mode = SslMode::named(&value).ok_or_else(|| {
                    format!("sslmode must be disable, prefer, require, verify-ca or verify-full, not '{value}'")
                })?;
            }
            "sslrootcert" => options.ssl_root_cert = Some(PathBuf::from(value)),
            "password" if passwords == UrlPassword::Taken => options.password = Some(value),
            "password" => return Err(PASSWORD_IN_URL.to_owned()),
            "application_name" | "connect_timeout" | "sslnegotiation" => {}
            _ => return Err(format!("the URL parameter '{name}' is not supported")),
        }
    }
    if matches!(options.ssl_mode, SslMode::VerifyCa | SslMode::VerifyFull)
        && options.ssl_root_cert.is_none()
    {
        return Err(format!(
            "sslmode={} needs sslrootcert, the certificate of the authority to trust",
            options.ssl_mode.name()
        ));
    }
    Ok(options)
}

/// Why talking to PostgreSQL failed.
#[derive(Debug)]
pub enum ClientError {
    /// The connection could not be made or broke.
    Io(io::Error),
    /// A read timed out; nothing was lost and the read may be repeated.
    TimedOut,
    /// TLS failed, or the server refused it where the mode requires it.
    Tls(String),
    /// Logging in failed on this side: an authentication method the client cannot use or a
    /// malformed exchange. A login the server refuses arrives as [`ClientError::Server`] with its
    /// `28` SQLSTATE.
    Authentication(String),
    /// The server reported an error.
    Server {
        /// The SQLSTATE.
        code: String,
        /// The message.
        message: String,
    },
    /// The server sent something this client does not understand.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::TimedOut => formatter.write_str("the server did not answer in time"),
            Self::Tls(message) | Self::Authentication(message) | Self::Protocol(message) => {
                formatter.write_str(message)
            }
            Self::Server { code, message } => write!(formatter, "{message} (SQLSTATE {code})"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        if matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            Self::TimedOut
        } else {
            Self::Io(error)
        }
    }
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl Transport {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Tls(stream) => stream.get_ref(),
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// The rows of one statement of a simple query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryRows {
    /// The column names.
    pub columns: Vec<String>,
    /// The columns' type OIDs, in the same order.
    pub column_types: Vec<u32>,
    /// Each row's values as text, `None` for null.
    pub rows: Vec<Vec<Option<String>>>,
    /// The command tag.
    pub tag: String,
}

/// A connection to a PostgreSQL server.
pub struct PgClient {
    transport: Transport,
    incoming: Vec<u8>,
    server_version: String,
    tls_version: Option<u16>,
    options: ConnectOptions,
    backend_key: Option<(i32, Vec<u8>)>,
    ready_status: u8,
    notifications: Vec<Notification>,
    binary_rows: bool,
}

/// A `NOTIFY` the server sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// The channel.
    pub channel: String,
    /// The process id of the backend that sent it.
    pub process_id: i32,
    /// Its payload.
    pub payload: String,
}

const MOST_KEPT_NOTIFICATIONS: usize = 10_000;

fn notification(body: &[u8]) -> Option<Notification> {
    let (process_id, rest) = body.split_first_chunk::<4>()?;
    let mut texts = rest
        .split(|byte| *byte == 0)
        .map(|text| String::from_utf8_lossy(text).into_owned());
    Some(Notification {
        process_id: i32::from_be_bytes(*process_id),
        channel: texts.next()?,
        payload: texts.next()?,
    })
}

impl std::fmt::Debug for PgClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PgClient")
            .field("server_version", &self.server_version)
            .finish_non_exhaustive()
    }
}

fn frontend_message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut message = vec![tag];
    message.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    message.extend_from_slice(body);
    message
}

fn cstring(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn error_fields(body: &[u8]) -> (String, String) {
    let mut code = String::new();
    let mut message = String::new();
    for field in body.split(|byte| *byte == 0) {
        if let Some((&kind, value)) = field.split_first() {
            let value = String::from_utf8_lossy(value).into_owned();
            match kind {
                b'C' => code = value,
                b'M' => message = value,
                _ => {}
            }
        }
    }
    (code, message)
}

fn tls_config(options: &ConnectOptions) -> Result<ClientConfig, ClientError> {
    let trust = || -> Result<TrustStore, ClientError> {
        let path = options.ssl_root_cert.as_ref().ok_or_else(|| {
            ClientError::Tls("sslrootcert is needed to check the certificate".to_owned())
        })?;
        let text = std::fs::read_to_string(path).map_err(|error| {
            ClientError::Tls(format!(
                "cannot read sslrootcert {}: {error}",
                path.display()
            ))
        })?;
        TrustStore::from_pem(&text)
            .map_err(|error| ClientError::Tls(format!("sslrootcert {}: {error}", path.display())))
    };
    let verification = match options.ssl_mode {
        SslMode::VerifyFull => ServerVerification::Full {
            trust: trust()?,
            server_name: eggdb_tls::verify::ServerName::parse(&options.host)
                .map_err(|error| ClientError::Tls(error.to_string()))?,
        },
        SslMode::VerifyCa => ServerVerification::CertificateAuthority { trust: trust()? },
        _ => ServerVerification::EncryptionOnly,
    };
    Ok(ClientConfig::new(verification, &options.host))
}

impl PgClient {
    /// Connects, starts TLS as `options.ssl_mode` asks, and logs in.
    pub fn connect(options: &ConnectOptions) -> Result<Self, ClientError> {
        let transport = Self::open_transport(options)?;
        let mut client = Self {
            transport,
            incoming: Vec::new(),
            server_version: String::new(),
            tls_version: None,
            options: ConnectOptions {
                password: None,
                ..options.clone()
            },
            backend_key: None,
            notifications: Vec::new(),
            binary_rows: false,
            ready_status: b'I',
        };
        if let Transport::Tls(stream) = &client.transport {
            client.tls_version = Some(stream.info().version);
        }
        client.start_up(options)?;
        client.transport.tcp().set_read_timeout(None)?;
        Ok(client)
    }

    fn open_transport(options: &ConnectOptions) -> Result<Transport, ClientError> {
        let address = (options.host.as_str(), options.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| {
                ClientError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    "the host has no address",
                ))
            })?;
        let tcp = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(CONNECT_TIMEOUT))?;
        Self::start_tls(tcp, options)
    }

    fn start_tls(mut tcp: TcpStream, options: &ConnectOptions) -> Result<Transport, ClientError> {
        if options.ssl_mode == SslMode::Disable {
            return Ok(Transport::Plain(tcp));
        }
        let mut request = 8u32.to_be_bytes().to_vec();
        request.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
        tcp.write_all(&request)?;
        let mut answer = [0u8; 1];
        tcp.read_exact(&mut answer)?;
        match answer[0] {
            b'S' => {
                let config = tls_config(options)?;
                let stream = TlsStream::connect(tcp, &config).map_err(|error| match error {
                    TlsError::Certificate(reason) => ClientError::Tls(format!(
                        "the server's certificate was refused: {reason} (sslmode={})",
                        options.ssl_mode.name()
                    )),
                    other => ClientError::Tls(other.to_string()),
                })?;
                Ok(Transport::Tls(Box::new(stream)))
            }
            b'N' if options.ssl_mode == SslMode::Prefer => Ok(Transport::Plain(tcp)),
            b'N' => Err(ClientError::Tls(format!(
                "the server does not support TLS and the URL says sslmode={}",
                options.ssl_mode.name()
            ))),
            other => Err(ClientError::Protocol(format!(
                "the server answered the SSL request with byte {other}"
            ))),
        }
    }

    /// The server's `server_version`.
    pub fn server_version(&self) -> &str {
        &self.server_version
    }

    /// The TLS version in use, if any.
    pub fn tls_version(&self) -> Option<u16> {
        self.tls_version
    }

    /// Sets how long a read waits before [`ClientError::TimedOut`].
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<(), ClientError> {
        self.transport.tcp().set_read_timeout(timeout)?;
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        self.transport.write_all(bytes)?;
        self.transport.flush()?;
        Ok(())
    }

    fn fill(&mut self, wanted: usize) -> Result<(), ClientError> {
        let mut chunk = [0u8; 16 * 1024];
        while self.incoming.len() < wanted {
            match self.transport.read(&mut chunk) {
                Ok(0) => {
                    return Err(ClientError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the server closed the connection",
                    )));
                }
                Ok(read) => self.incoming.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// The next backend message's tag and body. A timeout keeps what was read so far.
    pub fn read_message(&mut self) -> Result<(u8, Vec<u8>), ClientError> {
        loop {
            let (tag, body) = self.next_message()?;
            if tag != b'A' {
                return Ok((tag, body));
            }
            if self.notifications.len() < MOST_KEPT_NOTIFICATIONS {
                self.notifications.extend(notification(&body));
            }
        }
    }

    /// Takes the notifications the server has sent among its answers so far.
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        std::mem::take(&mut self.notifications)
    }

    /// The process id of the server's backend, when it told one.
    pub fn backend_process_id(&self) -> Option<i32> {
        self.backend_key.as_ref().map(|(process_id, _)| *process_id)
    }

    fn next_message(&mut self) -> Result<(u8, Vec<u8>), ClientError> {
        self.fill(5)?;
        let length = u32::from_be_bytes([
            self.incoming[1],
            self.incoming[2],
            self.incoming[3],
            self.incoming[4],
        ]) as usize;
        if !(4..=MAX_MESSAGE_BYTES).contains(&length) {
            return Err(ClientError::Protocol(format!(
                "a message claims {length} bytes"
            )));
        }
        self.fill(1 + length)?;
        let message: Vec<u8> = self.incoming.drain(..1 + length).collect();
        if message[0] == b'Z'
            && let Some(&status) = message.get(5)
        {
            self.ready_status = status;
        }
        Ok((message[0], message[5..].to_vec()))
    }

    /// The transaction status the server gave in its last `ReadyForQuery`: `b'I'` idle,
    /// `b'T'` inside a transaction block, `b'E'` inside a failed one.
    pub fn ready_status(&self) -> u8 {
        self.ready_status
    }

    fn start_up(&mut self, options: &ConnectOptions) -> Result<(), ClientError> {
        let mut body = PROTOCOL_3_0.to_be_bytes().to_vec();
        let mut parameters = vec![
            ("user", options.user.as_str()),
            ("database", options.database.as_str()),
            ("application_name", "eggdb follow"),
            ("client_encoding", "UTF8"),
        ];
        if options.replication {
            parameters.push(("replication", "database"));
        }
        for (name, value) in parameters {
            body.extend_from_slice(&cstring(name));
            body.extend_from_slice(&cstring(value));
        }
        body.push(0);
        let mut packet = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(&body);
        self.send(&packet)?;
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'R' => self.authenticate(&body, options)?,
                b'S' => {
                    let mut parts = body.split(|byte| *byte == 0);
                    if parts.next() == Some(b"server_version")
                        && let Some(value) = parts.next()
                    {
                        self.server_version = String::from_utf8_lossy(value).into_owned();
                    }
                }
                b'K' => {
                    if let Some((process_id, secret_key)) = body.split_first_chunk::<4>() {
                        self.backend_key =
                            Some((i32::from_be_bytes(*process_id), secret_key.to_vec()));
                    }
                }
                b'N' => {}
                b'Z' => return Ok(()),
                b'E' => {
                    let (code, message) = error_fields(&body);
                    return Err(ClientError::Server { code, message });
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} while logging in",
                        char::from(other)
                    )));
                }
            }
        }
    }

    fn password(options: &ConnectOptions) -> Result<&str, ClientError> {
        options.password.as_deref().ok_or_else(|| {
            ClientError::Authentication(
                "a password is needed and none was given (PGPASSWORD is unset)".to_owned(),
            )
        })
    }

    fn authenticate(&mut self, body: &[u8], options: &ConnectOptions) -> Result<(), ClientError> {
        let kind = body
            .first_chunk::<4>()
            .map(|bytes| i32::from_be_bytes(*bytes))
            .ok_or_else(|| ClientError::Protocol("a short authentication message".to_owned()))?;
        match kind {
            0 => Ok(()),
            3 => {
                if !matches!(self.transport, Transport::Tls(_)) {
                    return Err(ClientError::Authentication(
                        "the server asks for the password in cleartext over an unencrypted connection; use sslmode=require or stronger".to_owned(),
                    ));
                }
                let password = cstring(Self::password(options)?);
                self.send(&frontend_message(b'p', &password))
            }
            10 => self.scram(&body[4..], options),
            5 => Err(ClientError::Authentication(
                "the server asks for MD5 password authentication, which EggDB does not use; set password_encryption to scram-sha-256 for this user".to_owned(),
            )),
            other => Err(ClientError::Authentication(format!(
                "the server asks for authentication method {other}, which EggDB does not support"
            ))),
        }
    }

    fn scram(&mut self, mechanisms: &[u8], options: &ConnectOptions) -> Result<(), ClientError> {
        let offered: Vec<&[u8]> = mechanisms
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .collect();
        let binding = match &self.transport {
            Transport::Tls(stream) => stream.info().tls_server_end_point(),
            Transport::Plain(_) => None,
        };
        let plus = binding.is_some() && offered.contains(&&b"SCRAM-SHA-256-PLUS"[..]);
        if !plus && !offered.contains(&&b"SCRAM-SHA-256"[..]) {
            return Err(ClientError::Authentication(
                "the server offers no SCRAM mechanism EggDB supports".to_owned(),
            ));
        }
        let (mechanism, gs2_header) = if plus {
            ("SCRAM-SHA-256-PLUS", "p=tls-server-end-point,,")
        } else if binding.is_some() {
            ("SCRAM-SHA-256", "y,,")
        } else {
            ("SCRAM-SHA-256", "n,,")
        };
        let mut nonce_bytes = [0u8; CLIENT_NONCE_BYTES];
        eggdb_platform::secure_random::fill(&mut nonce_bytes)?;
        let client_nonce = base64_encode(&nonce_bytes);
        let client_first_bare = format!("n=,r={client_nonce}");
        let client_first = format!("{gs2_header}{client_first_bare}");
        let mut initial = cstring(mechanism);
        initial.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
        initial.extend_from_slice(client_first.as_bytes());
        self.send(&frontend_message(b'p', &initial))?;

        let server_first = self.sasl_message(11)?;
        let mut nonce = "";
        let mut salt = Vec::new();
        let mut iterations = 0u32;
        for attribute in server_first.split(',') {
            if let Some(value) = attribute.strip_prefix("r=") {
                nonce = value;
            } else if let Some(value) = attribute.strip_prefix("s=") {
                salt = base64_decode(value.as_bytes()).map_err(|_| {
                    ClientError::Authentication("the server's salt is not base64".to_owned())
                })?;
            } else if let Some(value) = attribute.strip_prefix("i=") {
                iterations = value.parse().map_err(|_| {
                    ClientError::Authentication(
                        "the server's iteration count is not a number".to_owned(),
                    )
                })?;
            }
        }
        if !nonce.starts_with(&client_nonce)
            || iterations == 0
            || iterations > MOST_SCRAM_ITERATIONS
            || salt.is_empty()
        {
            return Err(ClientError::Authentication(
                "the server's SCRAM message is malformed".to_owned(),
            ));
        }
        let mut salted = [0u8; SHA256_DIGEST_BYTES];
        pbkdf2_hmac_sha256(
            eggdb_auth::scram::prepared_password(Self::password(options)?).as_bytes(),
            &salt,
            iterations,
            &mut salted,
        );
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256(&client_key);
        let mut channel = gs2_header.as_bytes().to_vec();
        if plus && let Some(binding) = &binding {
            channel.extend_from_slice(binding);
        }
        let without_proof = format!("c={},r={nonce}", base64_encode(&channel));
        let auth_message = format!("{client_first_bare},{server_first},{without_proof}");
        let signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let proof: Vec<u8> = client_key
            .iter()
            .zip(signature)
            .map(|(key, signed)| key ^ signed)
            .collect();
        let client_final = format!("{without_proof},p={}", base64_encode(&proof));
        self.send(&frontend_message(b'p', client_final.as_bytes()))?;

        let server_final = self.sasl_message(12)?;
        let server_key = hmac_sha256(&salted, b"Server Key");
        let expected = format!(
            "v={}",
            base64_encode(&hmac_sha256(&server_key, auth_message.as_bytes()))
        );
        if !constant_time_eq(server_final.as_bytes(), expected.as_bytes()) {
            return Err(ClientError::Authentication(
                "the server could not prove it knows the password".to_owned(),
            ));
        }
        Ok(())
    }

    fn sasl_message(&mut self, expected_kind: i32) -> Result<String, ClientError> {
        let (tag, body) = self.read_message()?;
        if tag == b'E' {
            let (code, message) = error_fields(&body);
            return Err(ClientError::Server { code, message });
        }
        let kind = body
            .first_chunk::<4>()
            .map(|bytes| i32::from_be_bytes(*bytes));
        if tag != b'R' || kind != Some(expected_kind) {
            return Err(ClientError::Protocol(
                "unexpected message during SCRAM".to_owned(),
            ));
        }
        String::from_utf8(body[4..].to_vec())
            .map_err(|_| ClientError::Protocol("a SCRAM message is not UTF-8".to_owned()))
    }

    /// Runs `sql` with the simple query protocol and returns each statement's rows.
    pub fn simple_query(&mut self, sql: &str) -> Result<Vec<QueryRows>, ClientError> {
        self.send(&frontend_message(b'Q', &cstring(sql)))?;
        let mut results = Vec::new();
        let mut current = QueryRows::default();
        let mut failure = None;
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'T' => (current.columns, current.column_types, _) = row_description(&body)?,
                b'D' => current.rows.push(data_row(&body)?),
                b'C' => {
                    current.tag = String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(&body))
                        .into_owned();
                    results.push(std::mem::take(&mut current));
                }
                b'E' => {
                    let (code, message) = error_fields(&body);
                    failure = Some(ClientError::Server { code, message });
                }
                b'I' | b'N' | b'S' => {}
                b'Z' => {
                    return match failure {
                        Some(error) => Err(error),
                        None => Ok(results),
                    };
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in a query's answer",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// Runs `sql`, one statement with `$1`, `$2`, ... placeholders, with the extended query
    /// protocol: `parameters` bound in text form (`None` for null) and the rows returned as
    /// text, so a value never becomes part of the statement's text.
    pub fn execute_with_parameters(
        &mut self,
        sql: &str,
        parameters: &[Option<&[u8]>],
    ) -> Result<Vec<QueryRows>, ClientError> {
        let mut parse = cstring("");
        parse.extend_from_slice(&cstring(sql));
        parse.extend_from_slice(&0u16.to_be_bytes());
        let mut messages = frontend_message(b'P', &parse);
        messages.extend_from_slice(&bind_message("", parameters)?);
        messages.extend_from_slice(&run_portal_messages());
        self.send(&messages)?;
        self.collect_answers()
    }

    /// Starts `sql`, a `COPY ... TO STDOUT`; read its data with [`PgClient::read_copy_out`]
    /// or [`PgClient::next_copy_out_piece`]. A statement that is not one runs, leaves the
    /// connection ready for the next query and fails with [`ClientError::Server`] and SQLSTATE
    /// `0A000`.
    pub fn start_copy_out(&mut self, sql: &str) -> Result<(), ClientError> {
        self.start_copy(sql, b'H', "COPY ... TO STDOUT")
    }

    /// Starts `sql`, a `COPY ... FROM STDIN`: send its data with [`PgClient::send_copy_data`],
    /// then end it with [`PgClient::finish_copy_in`] or [`PgClient::fail_copy_in`]. A
    /// statement that is not one runs, leaves the connection ready for the next query and
    /// fails with [`ClientError::Server`] and SQLSTATE `0A000`.
    pub fn start_copy_in(&mut self, sql: &str) -> Result<(), ClientError> {
        self.start_copy(sql, b'G', "COPY ... FROM STDIN")
    }

    fn start_copy(&mut self, sql: &str, expected: u8, wanted: &str) -> Result<(), ClientError> {
        self.send(&frontend_message(b'Q', &cstring(sql)))?;
        let not_a_copy = || ClientError::Server {
            code: NOT_A_COPY_SQLSTATE.to_owned(),
            message: format!("the statement is not a {wanted}; run it as a query instead"),
        };
        let mut failure = None;
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                found if found == expected && failure.is_none() => return Ok(()),
                b'G' => {
                    self.send(&frontend_message(
                        b'f',
                        &cstring("the client expected a COPY ... TO STDOUT"),
                    ))?;
                    if failure.is_none() {
                        failure = Some(not_a_copy());
                    }
                }
                b'H' => {
                    if failure.is_none() {
                        failure = Some(not_a_copy());
                    }
                }
                b'N' | b'S' | b'T' | b'D' | b'C' | b'I' | b'd' | b'c' => {}
                b'E' => {
                    if failure.is_none() {
                        let (code, message) = error_fields(&body);
                        failure = Some(ClientError::Server { code, message });
                    }
                }
                b'Z' => return Err(failure.unwrap_or_else(not_a_copy)),
                other => {
                    return Err(ClientError::Protocol(format!(
                        "expected a copy response, got {}",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// The next piece of a `COPY ... TO STDOUT`, or `None` once it has ended.
    pub fn read_copy_out(&mut self) -> Result<Option<Vec<u8>>, ClientError> {
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'd' => return Ok(Some(body)),
                b'c' | b'C' | b'N' => {}
                b'Z' => return Ok(None),
                b'E' => {
                    let (code, message) = error_fields(&body);
                    self.wait_ready()?;
                    return Err(ClientError::Server { code, message });
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in a copy",
                        char::from(other)
                    )));
                }
            }
        }
    }

    fn wait_ready(&mut self) -> Result<(), ClientError> {
        loop {
            let (tag, _) = self.read_message()?;
            if tag == b'Z' {
                return Ok(());
            }
        }
    }

    /// Starts a replication command that answers with a copy-both stream, such as
    /// `START_REPLICATION`.
    pub fn start_copy_both(&mut self, sql: &str) -> Result<(), ClientError> {
        self.send(&frontend_message(b'Q', &cstring(sql)))?;
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'W' => return Ok(()),
                b'N' => {}
                b'E' => {
                    let (code, message) = error_fields(&body);
                    return Err(ClientError::Server { code, message });
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "expected a copy-both response, got {}",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// The next message of a copy-both stream, or `None` when the server ended it.
    pub fn read_copy_both(&mut self) -> Result<Option<Vec<u8>>, ClientError> {
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'd' => return Ok(Some(body)),
                b'c' => return Ok(None),
                b'N' => {}
                b'E' => {
                    let (code, message) = error_fields(&body);
                    return Err(ClientError::Server { code, message });
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in a replication stream",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// Sends one copy-data message on a copy-both stream.
    pub fn send_copy_data(&mut self, data: &[u8]) -> Result<(), ClientError> {
        self.send(&frontend_message(b'd', data))
    }

    /// Ends the session politely.
    pub fn terminate(mut self) {
        let _ = self.send(&frontend_message(b'X', &[]));
    }
}

/// What a server answers to a statement run with [`PgClient::start_prepared`], one message at a
/// time from [`PgClient::next_answer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The columns of the rows that follow.
    Columns {
        /// The column names.
        names: Vec<String>,
        /// The columns' type OIDs, in the same order.
        types: Vec<u32>,
        /// Whether each column's values come in the type's binary form.
        binary: Vec<bool>,
    },
    /// One row's values as text, `None` for null.
    Row(Vec<Option<String>>),
    /// One row's values as the server sent them, `None` for null, of a statement some of whose
    /// columns come in binary.
    BinaryRow(Vec<Option<Vec<u8>>>),
    /// The statement ended with this command tag.
    Complete(String),
    /// The answer has ended and the connection is ready for the next query.
    Ready,
}

/// A piece of a `COPY ... TO STDOUT`, from [`PgClient::next_copy_out_piece`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyOutPiece {
    /// The next bytes of the data (one row in the text and CSV formats).
    Data(Vec<u8>),
    /// The copy has ended with this command tag, such as `COPY 3`, and the connection is ready
    /// for the next query.
    Done(String),
}

/// A statement the server prepared with [`PgClient::prepare_named`]: what its Describe step
/// told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedOutline {
    /// The type OIDs of its parameters, `$1` first.
    pub parameter_types: Vec<u32>,
    /// The names of the columns of the rows it returns; empty when it returns none.
    pub columns: Vec<String>,
    /// The columns' type OIDs, in the same order.
    pub column_types: Vec<u32>,
}

/// What a cancel request for one connection needs: where its server is, and the process ID and
/// secret key the server gave the connection in its `BackendKeyData`. It may be sent from any
/// thread while the connection runs a statement. Its `Debug` output never shows the secret key.
#[derive(Clone)]
pub struct CancelRequest {
    options: ConnectOptions,
    process_id: i32,
    secret_key: Vec<u8>,
}

impl std::fmt::Debug for CancelRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CancelRequest")
            .field("options", &self.options)
            .field("process_id", &self.process_id)
            .field("secret_key", &HIDDEN_SECRET)
            .finish()
    }
}

impl CancelRequest {
    /// Asks the server, over a new connection with the same TLS mode, to stop the statement
    /// the connection is running, and waits until the server has read the request. The server
    /// answers nothing: a statement it stops fails with SQLSTATE `57014`, and a request that
    /// comes while nothing runs does nothing.
    pub fn send(&self) -> Result<(), ClientError> {
        let mut transport = PgClient::open_transport(&self.options)?;
        let length = u32::try_from(12 + self.secret_key.len())
            .map_err(|_| ClientError::Protocol("a cancel key too long to send".to_owned()))?;
        let mut packet = length.to_be_bytes().to_vec();
        packet.extend_from_slice(&CANCEL_REQUEST_CODE.to_be_bytes());
        packet.extend_from_slice(&self.process_id.to_be_bytes());
        packet.extend_from_slice(&self.secret_key);
        transport.write_all(&packet)?;
        transport.flush()?;
        let mut rest = [0u8; 64];
        let _ = transport.read(&mut rest);
        Ok(())
    }
}

fn statement_target(kind: u8, name: &str) -> Vec<u8> {
    let mut body = vec![kind];
    body.extend_from_slice(&cstring(name));
    body
}

fn described_parameter_types(body: &[u8]) -> Result<Vec<u32>, ClientError> {
    let malformed = || ClientError::Protocol("a malformed parameter description".to_owned());
    let count = usize::from(u16::from_be_bytes(
        *body.first_chunk::<2>().ok_or_else(malformed)?,
    ));
    let types = body.get(2..).ok_or_else(malformed)?;
    if types.len() != count * 4 {
        return Err(malformed());
    }
    Ok(types
        .as_chunks::<4>()
        .0
        .iter()
        .map(|oid| u32::from_be_bytes(*oid))
        .collect())
}

fn command_tag(body: &[u8]) -> String {
    String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(body)).into_owned()
}

fn bind_message(
    statement: &str,
    parameters: &[Option<&[u8]>],
    binary: &[bool],
) -> Result<Vec<u8>, ClientError> {
    let count = u16::try_from(parameters.len())
        .map_err(|_| ClientError::Protocol("more than 65,535 parameters".to_owned()))?;
    let mut bind = cstring("");
    bind.extend_from_slice(&cstring(statement));
    bind.extend_from_slice(&0u16.to_be_bytes());
    bind.extend_from_slice(&count.to_be_bytes());
    for parameter in parameters {
        match parameter {
            None => bind.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(bytes) => {
                let length = i32::try_from(bytes.len()).map_err(|_| {
                    ClientError::Protocol("a parameter of 2 GiB or more".to_owned())
                })?;
                bind.extend_from_slice(&length.to_be_bytes());
                bind.extend_from_slice(bytes);
            }
        }
    }
    let formats = if binary.contains(&true) { binary } else { &[] };
    let count = u16::try_from(formats.len())
        .map_err(|_| ClientError::Protocol("more than 65,535 columns".to_owned()))?;
    bind.extend_from_slice(&count.to_be_bytes());
    for is_binary in formats {
        bind.extend_from_slice(&u16::from(*is_binary).to_be_bytes());
    }
    Ok(frontend_message(b'B', &bind))
}

fn run_portal_messages() -> Vec<u8> {
    let mut messages = frontend_message(b'D', &statement_target(b'P', ""));
    let mut execute = cstring("");
    execute.extend_from_slice(&0u32.to_be_bytes());
    messages.extend_from_slice(&frontend_message(b'E', &execute));
    messages.extend_from_slice(&frontend_message(b'S', &[]));
    messages
}

impl PgClient {
    /// What a cancel request for this connection needs, when the server sent its
    /// `BackendKeyData` while logging in.
    pub fn cancel_request(&self) -> Option<CancelRequest> {
        let (process_id, secret_key) = self.backend_key.as_ref()?;
        Some(CancelRequest {
            options: self.options.clone(),
            process_id: *process_id,
            secret_key: secret_key.clone(),
        })
    }

    /// Prepares `sql`, one statement with `$1`, `$2`, ... placeholders, on the server as the
    /// statement `name` (Parse, Describe, Sync), with the parameters' types left to the
    /// server, and returns what its Describe step told. The statement lives until
    /// [`PgClient::close_statement`] or the end of the connection.
    pub fn prepare_named(&mut self, name: &str, sql: &str) -> Result<PreparedOutline, ClientError> {
        self.prepare_typed(name, sql, &[])
    }

    /// Prepares `sql` as [`PgClient::prepare_named`] does, telling the server the type OIDs of its
    /// first parameters; 0 leaves one to the server.
    pub fn prepare_typed(
        &mut self,
        name: &str,
        sql: &str,
        parameter_types: &[u32],
    ) -> Result<PreparedOutline, ClientError> {
        let count = u16::try_from(parameter_types.len())
            .map_err(|_| ClientError::Protocol("more than 65,535 parameters".to_owned()))?;
        let mut parse = cstring(name);
        parse.extend_from_slice(&cstring(sql));
        parse.extend_from_slice(&count.to_be_bytes());
        for oid in parameter_types {
            parse.extend_from_slice(&oid.to_be_bytes());
        }
        let mut messages = frontend_message(b'P', &parse);
        messages.extend_from_slice(&frontend_message(b'D', &statement_target(b'S', name)));
        messages.extend_from_slice(&frontend_message(b'S', &[]));
        self.send(&messages)?;
        let mut outline = PreparedOutline::default();
        let mut failure = None;
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'1' | b'n' | b'N' | b'S' => {}
                b't' => outline.parameter_types = described_parameter_types(&body)?,
                b'T' => (outline.columns, outline.column_types, _) = row_description(&body)?,
                b'E' => {
                    let (code, message) = error_fields(&body);
                    failure = Some(ClientError::Server { code, message });
                }
                b'Z' => {
                    return match failure {
                        Some(error) => Err(error),
                        None => Ok(outline),
                    };
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in a Describe's answer",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// Closes the prepared statement `name` on the server (Close, Sync).
    pub fn close_statement(&mut self, name: &str) -> Result<(), ClientError> {
        let mut messages = frontend_message(b'C', &statement_target(b'S', name));
        messages.extend_from_slice(&frontend_message(b'S', &[]));
        self.send(&messages)?;
        let mut failure = None;
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'3' | b'N' | b'S' => {}
                b'E' => {
                    let (code, message) = error_fields(&body);
                    failure = Some(ClientError::Server { code, message });
                }
                b'Z' => {
                    return match failure {
                        Some(error) => Err(error),
                        None => Ok(()),
                    };
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in a Close's answer",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// Runs the prepared statement `name` with `parameters` bound in text form (`None` for
    /// null) and its rows asked for as text (Bind, Describe, Execute, Sync). Nothing is read:
    /// read the answer with [`PgClient::next_answer`] until [`Answer::Ready`] or an error, as
    /// fast as it is wanted, before anything else is sent.
    pub fn start_prepared(
        &mut self,
        name: &str,
        parameters: &[Option<&[u8]>],
    ) -> Result<(), ClientError> {
        self.start_prepared_in_formats(name, parameters, &[])
    }

    /// Runs the prepared statement `name` as [`PgClient::start_prepared`] does, asking for the
    /// values of the columns that are `true` in `binary` in their types' binary form.
    pub fn start_prepared_in_formats(
        &mut self,
        name: &str,
        parameters: &[Option<&[u8]>],
        binary: &[bool],
    ) -> Result<(), ClientError> {
        let mut messages = bind_message(name, parameters, binary)?;
        messages.extend_from_slice(&run_portal_messages());
        self.binary_rows = false;
        self.send(&messages)
    }

    /// The next part of the answer to [`PgClient::start_prepared`] or
    /// [`PgClient::finish_copy_in`]. A [`ClientError::Server`] ends the answer, with the
    /// connection ready for the next query; any other error leaves the connection unusable.
    pub fn next_answer(&mut self) -> Result<Answer, ClientError> {
        loop {
            let (tag, body) = self.read_message()?;
            match tag {
                b'1' | b'2' | b'3' | b'n' | b'I' | b'N' | b'S' | b's' | b't' => {}
                b'T' => {
                    let (names, types, binary) = row_description(&body)?;
                    self.binary_rows = binary.contains(&true);
                    return Ok(Answer::Columns {
                        names,
                        types,
                        binary,
                    });
                }
                b'D' if self.binary_rows => return Ok(Answer::BinaryRow(data_fields(&body)?)),
                b'D' => return Ok(Answer::Row(data_row(&body)?)),
                b'C' => return Ok(Answer::Complete(command_tag(&body))),
                b'Z' => {
                    self.binary_rows = false;
                    return Ok(Answer::Ready);
                }
                b'E' => {
                    let (code, message) = error_fields(&body);
                    self.wait_ready()?;
                    return Err(ClientError::Server { code, message });
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in an extended query's answer",
                        char::from(other)
                    )));
                }
            }
        }
    }

    /// Reads the rest of an answer with [`PgClient::next_answer`] and returns each
    /// statement's rows.
    pub fn collect_answers(&mut self) -> Result<Vec<QueryRows>, ClientError> {
        let mut current = QueryRows::default();
        let mut results = Vec::new();
        loop {
            match self.next_answer()? {
                Answer::Columns { names, types, .. } => {
                    current.columns = names;
                    current.column_types = types;
                }
                Answer::Row(row) => current.rows.push(row),
                Answer::BinaryRow(_) => {
                    return Err(ClientError::Protocol(
                        "a row in binary where text was asked for".to_owned(),
                    ));
                }
                Answer::Complete(tag) => {
                    current.tag = tag;
                    results.push(std::mem::take(&mut current));
                }
                Answer::Ready => return Ok(results),
            }
        }
    }

    /// Ends a [`PgClient::start_copy_in`] (CopyDone) and returns the statement's result, whose
    /// tag is `COPY <rows>`.
    pub fn finish_copy_in(&mut self) -> Result<Vec<QueryRows>, ClientError> {
        self.send(&frontend_message(b'c', &[]))?;
        self.collect_answers()
    }

    /// Abandons a [`PgClient::start_copy_in`] (CopyFail with `reason`): the `COPY` loads
    /// nothing, and the connection is ready for the next query.
    pub fn fail_copy_in(&mut self, reason: &str) -> Result<(), ClientError> {
        self.send(&frontend_message(b'f', &cstring(reason)))?;
        self.wait_ready()
    }

    /// The next piece of a [`PgClient::start_copy_out`], or its end with the command tag.
    pub fn next_copy_out_piece(&mut self) -> Result<CopyOutPiece, ClientError> {
        let mut tag = String::new();
        loop {
            let (kind, body) = self.read_message()?;
            match kind {
                b'd' => return Ok(CopyOutPiece::Data(body)),
                b'c' | b'N' | b'S' => {}
                b'C' => tag = command_tag(&body),
                b'Z' => return Ok(CopyOutPiece::Done(tag)),
                b'E' => {
                    let (code, message) = error_fields(&body);
                    self.wait_ready()?;
                    return Err(ClientError::Server { code, message });
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message {} in a copy",
                        char::from(other)
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
fn row_description_names(body: &[u8]) -> Result<Vec<String>, ClientError> {
    row_description(body).map(|(names, _, _)| names)
}

type RowColumns = (Vec<String>, Vec<u32>, Vec<bool>);

fn row_description(body: &[u8]) -> Result<RowColumns, ClientError> {
    let malformed = || ClientError::Protocol("a malformed row description".to_owned());
    let count = usize::from(u16::from_be_bytes(
        *body.first_chunk::<2>().ok_or_else(malformed)?,
    ));
    let mut names = Vec::with_capacity(count.min(body.len()));
    let mut types = Vec::with_capacity(count.min(body.len()));
    let mut binary = Vec::with_capacity(count.min(body.len()));
    let mut at = 2;
    for _ in 0..count {
        let end = body
            .get(at..)
            .and_then(|rest| rest.iter().position(|byte| *byte == 0))
            .ok_or_else(malformed)?;
        names.push(String::from_utf8_lossy(&body[at..at + end]).into_owned());
        at += end + 1;
        let oid = body.get(at + 6..at + 10).ok_or_else(malformed)?;
        types.push(u32::from_be_bytes([oid[0], oid[1], oid[2], oid[3]]));
        let format = body.get(at + 16..at + 18).ok_or_else(malformed)?;
        binary.push(format == [0, 1]);
        at += 18;
    }
    Ok((names, types, binary))
}

fn data_row(body: &[u8]) -> Result<Vec<Option<String>>, ClientError> {
    Ok(data_fields(body)?
        .into_iter()
        .map(|field| field.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
        .collect())
}

fn data_fields(body: &[u8]) -> Result<Vec<Option<Vec<u8>>>, ClientError> {
    let malformed = || ClientError::Protocol("a malformed data row".to_owned());
    let count = usize::from(u16::from_be_bytes(
        *body.first_chunk::<2>().ok_or_else(malformed)?,
    ));
    let mut values = Vec::with_capacity(count);
    let mut at = 2;
    for _ in 0..count {
        let length = i32::from_be_bytes(
            *body
                .get(at..)
                .and_then(|rest| rest.first_chunk::<4>())
                .ok_or_else(malformed)?,
        );
        at += 4;
        if length < 0 {
            values.push(None);
            continue;
        }
        let length = length as usize;
        let value = body.get(at..at + length).ok_or_else(malformed)?;
        values.push(Some(value.to_vec()));
        at += length;
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_shows_neither_the_password_nor_the_cancel_key() {
        let mut options = parse_postgres_url("postgres://ada@db.example.com/app").unwrap();
        options.password = Some("hunter2-secret".to_owned());
        let shown = format!("{options:?}");
        assert!(!shown.contains("hunter2-secret"), "{shown}");
        assert!(shown.contains("password: Some(\"***\")"), "{shown}");
        assert!(shown.contains("db.example.com"), "{shown}");
        let cancel = CancelRequest {
            options,
            process_id: 7,
            secret_key: b"cancel-key-bytes".to_vec(),
        };
        let shown = format!("{cancel:?}");
        assert!(!shown.contains("hunter2-secret"), "{shown}");
        assert!(!shown.contains("99, 97, 110"), "{shown}");
        assert!(shown.contains("process_id: 7"), "{shown}");
    }

    #[test]
    fn urls_read_like_libpq_and_refuse_passwords() {
        let options = parse_postgres_url(
            "postgres://ada@db.example.com/app?sslmode=verify-full&sslrootcert=ca.pem",
        )
        .unwrap();
        assert_eq!(options.host, "db.example.com");
        assert_eq!(options.port, 5432);
        assert_eq!(options.user, "ada");
        assert_eq!(options.database, "app");
        assert_eq!(options.ssl_mode, SslMode::VerifyFull);
        assert_eq!(options.ssl_root_cert, Some(PathBuf::from("ca.pem")));
        let ipv6 = parse_postgres_url("postgresql://b%40x@[::1]:6543").unwrap();
        assert_eq!(
            (
                ipv6.host.as_str(),
                ipv6.port,
                ipv6.user.as_str(),
                ipv6.database.as_str()
            ),
            ("::1", 6543, "b@x", "b@x")
        );
        assert!(
            parse_postgres_url("postgres://ada:secret@host/db")
                .unwrap_err()
                .contains("PGPASSWORD")
        );
        assert!(parse_postgres_url("postgres://ada@host/db?password=x").is_err());
        assert!(parse_postgres_url("mysql://ada@host/db").is_err());
        assert!(
            parse_postgres_url("postgres://ada@host/db?sslmode=verify-ca")
                .unwrap_err()
                .contains("sslrootcert")
        );
        assert!(parse_postgres_url("postgres://ada@host:port/db").is_err());
    }

    #[test]
    fn in_process_urls_may_carry_the_password() {
        let options = parse_postgres_url_with_password("postgres://ada:s%3Acret@host/db").unwrap();
        assert_eq!(
            (options.user.as_str(), options.password.as_deref()),
            ("ada", Some("s:cret"))
        );
        let options =
            parse_postgres_url_with_password("postgres://ada@host/db?password=x").unwrap();
        assert_eq!(options.password.as_deref(), Some("x"));
        let options = parse_postgres_url_with_password("postgres://ada@host/db").unwrap();
        assert_eq!(options.password, None);
    }

    #[test]
    fn a_broken_password_is_never_shown_in_the_error() {
        for url in [
            "postgres://ada:50%off@host/db",
            "postgres://ada:s%ffcret@host/db",
            "postgres://ada:s%+1cret@host/db",
            "postgres://ada@host/db?password=50%off",
        ] {
            for parsed in [
                parse_postgres_url(url),
                parse_postgres_url_with_password(url),
            ] {
                let error = parsed.err().unwrap_or_default();
                assert!(!error.is_empty(), "{url}");
                assert!(!error.contains("off") && !error.contains("cret"), "{error}");
            }
        }
    }

    #[test]
    fn rows_and_descriptions_decode_and_refuse_truncation() {
        let mut row = 2u16.to_be_bytes().to_vec();
        row.extend_from_slice(&2i32.to_be_bytes());
        row.extend_from_slice(b"42");
        row.extend_from_slice(&(-1i32).to_be_bytes());
        assert_eq!(data_row(&row).unwrap(), vec![Some("42".to_owned()), None]);
        for cut in 0..row.len() {
            assert!(data_row(&row[..cut]).is_err() || cut == row.len());
        }
        let mut description = 1u16.to_be_bytes().to_vec();
        description.extend_from_slice(b"answer\0");
        description.extend_from_slice(&[0; 18]);
        assert_eq!(
            row_description_names(&description).unwrap(),
            vec!["answer".to_owned()]
        );
        assert!(row_description_names(&description[..5]).is_err());
    }

    #[test]
    fn parameter_descriptions_decode_and_refuse_truncation() {
        let mut description = 2u16.to_be_bytes().to_vec();
        description.extend_from_slice(&20u32.to_be_bytes());
        description.extend_from_slice(&25u32.to_be_bytes());
        assert_eq!(
            described_parameter_types(&description).unwrap(),
            vec![20, 25]
        );
        for cut in 0..description.len() {
            assert!(described_parameter_types(&description[..cut]).is_err());
        }
        let mut longer = description.clone();
        longer.push(0);
        assert!(described_parameter_types(&longer).is_err());
        assert_eq!(
            described_parameter_types(&0u16.to_be_bytes()).unwrap(),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn binds_carry_text_values_and_nulls_for_a_named_statement() {
        let message = bind_message("s1", &[Some(&b"42"[..]), None]).unwrap();
        assert_eq!(message[0], b'B');
        let length = u32::from_be_bytes([message[1], message[2], message[3], message[4]]);
        assert_eq!(length as usize, message.len() - 1);
        let body = &message[5..];
        let mut expected = b"\0s1\0".to_vec();
        expected.extend_from_slice(&0u16.to_be_bytes());
        expected.extend_from_slice(&2u16.to_be_bytes());
        expected.extend_from_slice(&2i32.to_be_bytes());
        expected.extend_from_slice(b"42");
        expected.extend_from_slice(&(-1i32).to_be_bytes());
        expected.extend_from_slice(&0u16.to_be_bytes());
        assert_eq!(body, expected.as_slice());
        let too_many: Vec<Option<&[u8]>> = vec![None; 65_536];
        assert!(bind_message("", &too_many).is_err());
        assert_eq!(command_tag(b"COPY 3\0"), "COPY 3");
    }
}
