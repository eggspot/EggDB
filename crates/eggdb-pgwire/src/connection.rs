use crate::backend_keys::{Registration, SECRET_KEY_BYTES};
use crate::messages::{
    ColumnDescription, Format, FrontendMessage, ReportField, StartupRequest, Target, TooLarge,
    parse_message, parse_message_in, parse_sasl_initial_response, parse_startup,
};
use crate::server::{Shared, Slot, take_slot};
use crate::types::{
    TEXT_OID, UNKNOWN_OID, decode_parameter_in, describe_columns, encode_value_in, format_at,
    oid_of, sql_type_of,
};
use crate::wire::{POLL_INTERVAL, Wire, WireError};
use eggdb_auth::scram::{ScramExchange, ScramFailure, ScramVerifier};
use eggdb_listener::parking::{PARK_AFTER, Parked};
pub(crate) use eggdb_listener::printable;
use eggdb_platform::connection_limits::LoginTicket;
use eggdb_platform::connection_limits::Reservation;
use eggdb_platform::idle_sockets::SocketHandle;
use eggdb_sql::{
    CancelSignal, CopyChannel, CopyFormat, CopyStart, DatabaseDirectory, KeyValueStore,
    OutputColumn, Parameter, QueryResult, Session, SqlError, SqlResult, SqlState, SqlType,
    TransactionStatus, Value,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

/// The largest message accepted before authentication succeeds.
pub const MAX_AUTHENTICATION_MESSAGE_BYTES: usize = 16 * 1024;
/// The largest message accepted from an authenticated client: 1 GiB, the largest value a
/// database stores, plus room for the rest of the message.
pub const REPLICATION_BATCH: usize = 64;
const REPLICATION_POLL: Duration = Duration::from_millis(200);
const KEEPALIVE_EVERY: Duration = Duration::from_secs(10);
const MAX_MESSAGE_BYTES: usize = (1 << 30) + (1 << 20);
/// The most prepared statements one connection keeps; one more is refused with `54000`.
pub const MAX_PREPARED_STATEMENTS: usize = 4096;
/// The most portals one connection keeps open; one more is refused with `54000`.
pub const MAX_PORTALS: usize = 4096;
/// The most bytes of statement text and bound parameters one connection's prepared statements
/// and portals hold together; a `Parse` or `Bind` that would hold more is refused with `54000`.
pub const MAX_HELD_BYTES: usize = MAX_MESSAGE_BYTES;
const MAX_ENCRYPTION_REQUESTS: usize = 2;
const SERVER_NONCE_BYTES: usize = 18;

enum Severity {
    Error,
    Fatal,
}

impl Severity {
    fn name(&self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn too_large(error: TooLarge) -> SqlError {
    let state = match error {
        TooLarge::Columns(_) => SqlState::TOO_MANY_COLUMNS,
        TooLarge::Parameters(_) | TooLarge::ValueBytes(_) => SqlState::PROGRAM_LIMIT_EXCEEDED,
    };
    SqlError::new(state, error.to_string())
}

fn character_position(text: &str, byte_offset: usize) -> usize {
    let end = byte_offset.min(text.len());
    let mut boundary = end;
    while !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text[..boundary].chars().count() + 1
}

fn report_error(wire: &mut Wire<'_>, severity: Severity, error: &SqlError, text: Option<&str>) {
    let position = match (error.position(), text) {
        (Some(offset), Some(text)) => Some(character_position(text, offset).to_string()),
        _ => None,
    };
    let state = error.state();
    let mut fields = vec![
        (ReportField::Severity, severity.name()),
        (ReportField::SeverityName, severity.name()),
        (ReportField::Code, state.code()),
        (ReportField::Message, error.message()),
    ];
    if let Some(detail) = error.detail() {
        fields.push((ReportField::Detail, detail));
    }
    if let Some(hint) = error.hint() {
        fields.push((ReportField::Hint, hint));
    }
    if let Some(position) = &position {
        fields.push((ReportField::Position, position));
    }
    if let Some(context) = error.context() {
        fields.push((ReportField::Where, context));
    }
    wire.outbox.report(false, &fields);
}

fn fatal(wire: &mut Wire<'_>, state: SqlState, message: &str) {
    report_error(wire, Severity::Fatal, &SqlError::new(state, message), None);
    let _ = wire.flush();
    wire.close_gracefully();
}

fn send_notice(wire: &mut Wire<'_>, notice: &str) {
    let (severity, message) = notice.split_once(":  ").unwrap_or(("NOTICE", notice));
    let code = if message.contains("there is no transaction in progress") {
        "25P01"
    } else if message.contains("there is already a transaction in progress") {
        "25001"
    } else {
        "01000"
    };
    wire.outbox.report(
        true,
        &[
            (ReportField::Severity, severity),
            (ReportField::SeverityName, severity),
            (ReportField::Code, code),
            (ReportField::Message, message),
        ],
    );
}

fn is_transaction_exit(text: &str) -> bool {
    let first_word: String = text
        .trim_start_matches(|c: char| c.is_whitespace() || c == ';' || c == '(')
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(first_word.as_str(), "commit" | "rollback" | "end" | "abort")
}

fn aborted() -> SqlError {
    SqlError::new(
        SqlState::IN_FAILED_SQL_TRANSACTION,
        "current transaction is aborted, commands ignored until end of transaction block",
    )
}

fn protocol_violation(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::PROTOCOL_VIOLATION, message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    Closed,
    Stopping,
    TooLarge(usize),
    OverBudget(usize),
}

fn over_budget(length: usize) -> SqlError {
    SqlError::new(
        SqlState::OUT_OF_MEMORY,
        format!(
            "out of memory: the server's connections already hold their memory budget, so a message of {length} bytes cannot be read now"
        ),
    )
}

struct WireCopy<'r, 'w, 'a> {
    wire: &'r RefCell<&'w mut Wire<'a>>,
    lost: Option<Lost>,
}

impl WireCopy<'_, '_, '_> {
    fn lose(&mut self, lost: Lost) -> SqlError {
        self.lost = Some(lost);
        match lost {
            Lost::Stopping => SqlError::new(
                SqlState::ADMIN_SHUTDOWN,
                "terminating connection due to administrator command",
            ),
            Lost::TooLarge(length) => {
                protocol_violation(format!("invalid message length {length}"))
            }
            Lost::OverBudget(length) => over_budget(length),
            Lost::Closed => SqlError::new(
                SqlState::CONNECTION_FAILURE,
                "unexpected EOF on client connection with an open transaction",
            ),
        }
    }

    fn sent(&mut self, written: std::io::Result<()>) -> SqlResult<()> {
        written.map_err(|_| self.lose(Lost::Closed))
    }
}

fn copy_format(start: &CopyStart) -> Format {
    match start.format {
        CopyFormat::Binary => Format::Binary,
        CopyFormat::Text | CopyFormat::Csv => Format::Text,
    }
}

impl CopyChannel for WireCopy<'_, '_, '_> {
    fn start_copy_in(&mut self, start: &CopyStart) -> SqlResult<()> {
        let flushed = {
            let mut wire = self.wire.borrow_mut();
            wire.outbox
                .copy_in_response(start.columns, copy_format(start))
                .map_err(too_large)?;
            wire.flush()
        };
        self.sent(flushed)
    }

    fn read_copy_data(&mut self, data: &mut Vec<u8>) -> SqlResult<bool> {
        loop {
            let read = self.wire.borrow_mut().read_message(MAX_MESSAGE_BYTES);
            let (tag, body) = match read {
                Ok(message) => message,
                Err(WireError::Stopping) => return Err(self.lose(Lost::Stopping)),
                Err(WireError::TooLarge(length)) => return Err(self.lose(Lost::TooLarge(length))),
                Err(WireError::OverBudget(length)) => {
                    return Err(self.lose(Lost::OverBudget(length)));
                }
                Err(WireError::Closed | WireError::TimedOut | WireError::Io) => {
                    return Err(self.lose(Lost::Closed));
                }
            };
            match tag {
                b'd' => {
                    data.extend_from_slice(&body);
                    return Ok(true);
                }
                b'c' => return Ok(false),
                b'f' => {
                    let reason = match parse_message(tag, &body) {
                        Ok(FrontendMessage::CopyFail(reason)) => reason,
                        _ => String::new(),
                    };
                    return Err(SqlError::new(
                        SqlState::QUERY_CANCELED,
                        format!("COPY from stdin failed: {reason}"),
                    ));
                }
                b'H' | b'S' => {}
                other => {
                    return Err(protocol_violation(format!(
                        "unexpected message type 0x{other:02X} during COPY from stdin"
                    )));
                }
            }
        }
    }

    fn start_copy_out(&mut self, start: &CopyStart) -> SqlResult<()> {
        self.wire
            .borrow_mut()
            .outbox
            .copy_out_response(start.columns, copy_format(start))
            .map_err(too_large)
    }

    fn write_copy_data(&mut self, data: &[u8]) -> SqlResult<()> {
        let flushed = {
            let mut wire = self.wire.borrow_mut();
            wire.outbox.copy_data(data).map_err(too_large)?;
            wire.flush_if_large()
        };
        self.sent(flushed)
    }

    fn finish_copy_out(&mut self) -> SqlResult<()> {
        self.wire.borrow_mut().outbox.copy_done();
        Ok(())
    }
}

const DIALECT_PARAMETER: &str = "eggdb.dialect";
const DISCARD_ALL_TAG: &str = "DISCARD ALL";

pub(crate) struct Startup {
    user: String,
    database: String,
    minor: u16,
    parameters: Vec<(String, String)>,
}

fn options_parameters(options: &str) -> Vec<(String, String)> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut escaped = false;
    for character in options.chars() {
        if escaped {
            word.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(character);
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut parameters = Vec::new();
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        let setting = if word == "-c" {
            words.next()
        } else if let Some(rest) = word.strip_prefix("-c") {
            Some(rest.to_owned())
        } else {
            word.strip_prefix("--").map(str::to_owned)
        };
        if let Some((name, value)) = setting
            .as_deref()
            .and_then(|setting| setting.split_once('='))
        {
            parameters.push((name.replace('-', "_"), value.to_owned()));
        }
    }
    parameters
}

fn cancel_running_statement(
    wire: &Wire<'_>,
    shared: &Shared<'_>,
    process_id: i32,
    secret_key: &[u8],
) {
    if !shared.backend_keys.cancel(process_id, secret_key) {
        (shared.log)(&format!(
            "{}  cancel request for process {process_id} ignored: no such process, or a wrong secret key",
            wire.peer()
        ));
    }
}

const LOGGED_STATEMENT_CHARS: usize = 1024;
const TLS_RECORD_HANDSHAKE: u8 = 0x16;
const POSTGRESQL_APPLICATION_PROTOCOL: &[u8] = b"postgresql";

fn start_tls(wire: &mut Wire<'_>, shared: &Shared<'_>, config: &eggdb_tls::ServerConfig) -> bool {
    match wire.start_tls(config) {
        Ok(()) => true,
        Err(error) => {
            (shared.log)(&format!("{}  TLS handshake failed: {error}", wire.peer()));
            false
        }
    }
}

fn start_direct_tls(wire: &mut Wire<'_>, shared: &Shared<'_>) -> Option<bool> {
    if wire.is_local() {
        return Some(true);
    }
    let config = shared.config.tls.as_deref()?;
    match wire.peek_byte() {
        Ok(TLS_RECORD_HANDSHAKE) => {}
        Ok(_) => return Some(true),
        Err(_) => return Some(false),
    }
    if !start_tls(wire, shared, config) {
        return Some(false);
    }
    let negotiated = wire
        .tls()
        .and_then(|info| info.application_protocol.as_deref());
    if negotiated != Some(POSTGRESQL_APPLICATION_PROTOCOL) {
        (shared.log)(&format!(
            "{}  direct TLS connection refused: the client did not ask for the postgresql protocol with ALPN",
            wire.peer()
        ));
        return Some(false);
    }
    Some(true)
}

fn read_startup(wire: &mut Wire<'_>, shared: &Shared<'_>) -> Option<Startup> {
    if start_direct_tls(wire, shared) == Some(false) {
        return None;
    }
    for _ in 0..=MAX_ENCRYPTION_REQUESTS {
        let body = match wire.read_startup_packet() {
            Ok(body) => body,
            Err(WireError::TooLarge(_)) => {
                fatal(
                    wire,
                    SqlState::PROTOCOL_VIOLATION,
                    "invalid length of startup packet",
                );
                return None;
            }
            Err(_) => return None,
        };
        match parse_startup(&body) {
            Ok(StartupRequest::Ssl) if wire.tls().is_some() => {
                fatal(
                    wire,
                    SqlState::PROTOCOL_VIOLATION,
                    "SSLRequest on a connection that already uses TLS",
                );
                return None;
            }
            Ok(StartupRequest::Ssl) if shared.config.tls.is_some() && !wire.is_local() => {
                wire.outbox.accept_encryption();
                if wire.flush().is_err() {
                    return None;
                }
                let config = shared.config.tls.as_deref()?;
                if !start_tls(wire, shared, config) {
                    return None;
                }
            }
            Ok(StartupRequest::Ssl | StartupRequest::GssEncryption) => {
                wire.outbox.refuse_encryption();
                if wire.flush().is_err() {
                    return None;
                }
            }
            Ok(StartupRequest::Cancel {
                process_id,
                secret_key,
            }) => {
                cancel_running_statement(wire, shared, process_id, &secret_key);
                return None;
            }
            Ok(StartupRequest::Startup { major, minor, .. }) if major != 3 => {
                fatal(
                    wire,
                    SqlState::FEATURE_NOT_SUPPORTED,
                    &format!(
                        "unsupported frontend protocol {major}.{minor}: server supports 3.0 to 3.0"
                    ),
                );
                return None;
            }
            Ok(StartupRequest::Startup {
                minor, parameters, ..
            }) => {
                let value_of = |name: &str| {
                    parameters
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.clone())
                };
                if wire.tls().is_none() && !wire.peer_is_loopback() {
                    fatal(
                        wire,
                        SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                        "EggDB accepts connections from other machines only over TLS: connect with sslmode=require or stronger",
                    );
                    return None;
                }
                let Some(user) = value_of("user").filter(|user| !user.is_empty()) else {
                    fatal(
                        wire,
                        SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                        "no PostgreSQL user name specified in startup packet",
                    );
                    return None;
                };
                let database = value_of("database")
                    .filter(|database| !database.is_empty())
                    .unwrap_or_else(|| user.clone());
                return Some(Startup {
                    user,
                    database,
                    minor,
                    parameters,
                });
            }
            Err(error) => {
                fatal(
                    wire,
                    SqlState::PROTOCOL_VIOLATION,
                    &format!("invalid startup packet layout: {error}"),
                );
                return None;
            }
        }
    }
    fatal(
        wire,
        SqlState::PROTOCOL_VIOLATION,
        "too many encryption requests before the startup packet",
    );
    None
}

pub(crate) fn refuse_too_many(wire: &mut Wire<'_>, shared: &Shared<'_>) {
    if read_startup(wire, shared).is_some() {
        fatal(
            wire,
            SqlState::TOO_MANY_CONNECTIONS,
            "sorry, too many clients already",
        );
    }
}

fn sleep_unless_stopped(duration: Duration, stop: &(dyn Fn() -> bool + Sync)) {
    let until = Instant::now() + duration;
    while !stop() {
        let now = Instant::now();
        if now >= until {
            return;
        }
        std::thread::sleep((until - now).min(POLL_INTERVAL));
    }
}

enum AuthenticationOutcome {
    Authenticated,
    Refused,
}

fn read_sasl_message(wire: &mut Wire<'_>) -> Option<Vec<u8>> {
    read_authentication_response(wire, crate::connection::MAX_AUTHENTICATION_MESSAGE_BYTES)
}

const MAX_GSS_TOKEN_BYTES: usize = 64 * 1024;

fn read_authentication_response(wire: &mut Wire<'_>, limit: usize) -> Option<Vec<u8>> {
    match wire.read_message(limit) {
        Ok((b'p', body)) => Some(body),
        Ok((tag, _)) => {
            fatal(
                wire,
                SqlState::PROTOCOL_VIOLATION,
                &format!(
                    "expected SASL response, got message type {}",
                    char::from(tag).escape_default()
                ),
            );
            None
        }
        Err(WireError::TooLarge(_)) => {
            fatal(wire, SqlState::PROTOCOL_VIOLATION, "invalid message length");
            None
        }
        Err(WireError::TimedOut) => {
            fatal(
                wire,
                SqlState::CONNECTION_FAILURE,
                "canceling authentication due to timeout",
            );
            None
        }
        Err(_) => None,
    }
}

fn stored_role_verifier<S: KeyValueStore>(store: &S, user: &str) -> Option<ScramVerifier> {
    let reader = store.begin_read().ok()?;
    let text = eggdb_sql::login_verifier(&reader, user).ok()??;
    ScramVerifier::from_stored(&text)
}

fn refuse_login(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    user: &str,
    why: &str,
) -> AuthenticationOutcome {
    (shared.log)(&format!(
        "{}  authentication failed for user \"{}\": {why}",
        wire.peer(),
        printable(user)
    ));
    sleep_unless_stopped(shared.throttle.delay_after_failure(), shared.stop);
    fatal(
        wire,
        SqlState::INVALID_PASSWORD,
        &format!("password authentication failed for user \"{user}\""),
    );
    AuthenticationOutcome::Refused
}

fn may_log_in<S: KeyValueStore>(store: &S, user: &str) -> bool {
    store
        .begin_read()
        .ok()
        .and_then(|reader| eggdb_sql::stored_role(&reader, user).ok().flatten())
        .is_some_and(|role| role.login)
}

/// Whether the one the outside calls `outside` may sign in as `user` under the rule `choice` is from.
fn is_allowed<S: KeyValueStore>(
    shared: &Shared<'_>,
    choice: &eggdb_sql::sign_in_rules::SignInChoice,
    store: &S,
    outside: &str,
    user: &str,
) -> bool {
    let Some(rules) = &shared.config.auth_rules else {
        return outside == user;
    };
    store
        .begin_read()
        .is_ok_and(|reader| choice.allows(rules, &reader, outside, user))
}

fn authenticate_externally<S: KeyValueStore>(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    user: &str,
    method: &eggdb_auth::AuthMethod,
    choice: &eggdb_sql::sign_in_rules::SignInChoice,
    store: &S,
) -> AuthenticationOutcome {
    if matches!(method, eggdb_auth::AuthMethod::Reject) {
        return refuse_login(wire, shared, user, "the rule file rejects the user");
    }
    if let Some(outside) = wire.outside_name(method) {
        let outside = match outside {
            Ok(name) => name,
            Err(why) => return refuse_login(wire, shared, user, &why),
        };
        if !is_allowed(shared, choice, store, &outside, user) {
            let why = format!(
                "{} says the client is \"{}\"",
                method.name(),
                printable(&outside)
            );
            return refuse_login(wire, shared, user, &why);
        }
    }
    if matches!(
        method,
        eggdb_auth::AuthMethod::Certificate
            | eggdb_auth::AuthMethod::Trust
            | eggdb_auth::AuthMethod::Peer
            | eggdb_auth::AuthMethod::Ident
    ) {
        if !may_log_in(store, user) {
            return refuse_login(
                wire,
                shared,
                user,
                "no stored role with LOGIN has this name",
            );
        }
        wire.outbox.authentication_ok();
        return AuthenticationOutcome::Authenticated;
    }
    if let eggdb_auth::AuthMethod::Gss(config) = method {
        return authenticate_gss(wire, shared, user, config, choice, store);
    }
    if method.sends_secret_in_clear() && wire.tls().is_none() && !wire.is_local() {
        fatal(
            wire,
            SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
            &format!(
                "user \"{user}\" logs in with a password checked elsewhere, which needs an encrypted connection (sslmode=require) or the server's local socket"
            ),
        );
        return AuthenticationOutcome::Refused;
    }
    if let eggdb_auth::AuthMethod::OAuthBearer {
        keys,
        policy,
        discovery,
        scope,
    } = method
    {
        return authenticate_oauth(wire, shared, user, keys, policy, discovery, scope, store);
    }
    wire.outbox.authentication_cleartext_password();
    if wire.flush().is_err() {
        return AuthenticationOutcome::Refused;
    }
    let Some(mut body) = read_sasl_message(wire) else {
        return AuthenticationOutcome::Refused;
    };
    if body.last() == Some(&0) {
        body.pop();
    }
    let Ok(secret) = String::from_utf8(body) else {
        return refuse_login(wire, shared, user, "the password is not UTF-8");
    };
    let checked = match method {
        eggdb_auth::AuthMethod::Ldap(config) => match config.authenticate(user, &secret) {
            Ok(true) => Ok(()),
            Ok(false) => Err("the LDAP server refused the password".to_owned()),
            Err(error) => Err(error.to_string()),
        },
        eggdb_auth::AuthMethod::Jwt { keys, policy } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| {
                    i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                });
            match eggdb_auth::jwt::verify(&secret, keys, policy, now) {
                Ok(named) if named == user => Ok(()),
                Ok(named) => Err(format!("the token names user \"{}\"", printable(&named))),
                Err(error) => Err(error.to_string()),
            }
        }
        eggdb_auth::AuthMethod::PasswordTotp => match secret.rsplit_once(':') {
            Some((password, code)) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| {
                        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                    });
                if !stored_role_verifier(store, user)
                    .is_some_and(|verifier| verifier.matches_password(password.as_bytes()))
                {
                    Err("the password is not the role's".to_owned())
                } else if eggdb_sql::mfa::check_totp(store, user, code, now) {
                    Ok(())
                } else {
                    Err("the one-time code is wrong, out of date or already used".to_owned())
                }
            }
            None => {
                Err("password+totp takes the password, a colon and the one-time code".to_owned())
            }
        },
        eggdb_auth::AuthMethod::ApiKey => {
            if eggdb_sql::api_keys::check_api_key(store, user, &secret) {
                Ok(())
            } else {
                Err("the API key is not a live key of this role".to_owned())
            }
        }
        eggdb_auth::AuthMethod::Password => match stored_role_verifier(store, user) {
            Some(verifier) if verifier.matches_password(secret.as_bytes()) => Ok(()),
            _ => Err("the password is not the role's".to_owned()),
        },
        eggdb_auth::AuthMethod::Radius(_) => method.check_secret(user, &secret, &|_| false),
        eggdb_auth::AuthMethod::ScramSha256
        | eggdb_auth::AuthMethod::Reject
        | eggdb_auth::AuthMethod::Certificate
        | eggdb_auth::AuthMethod::Trust
        | eggdb_auth::AuthMethod::Peer
        | eggdb_auth::AuthMethod::Ident
        | eggdb_auth::AuthMethod::Gss(_)
        | eggdb_auth::AuthMethod::OAuthBearer { .. } => Err("no external method".to_owned()),
        eggdb_auth::AuthMethod::Saml(_) => method.check_secret(user, &secret, &|_| false),
    };
    if let Err(why) = checked {
        return refuse_login(wire, shared, user, &why);
    }
    if !may_log_in(store, user) {
        return refuse_login(
            wire,
            shared,
            user,
            "no stored role with LOGIN has this name",
        );
    }
    wire.outbox.authentication_ok();
    AuthenticationOutcome::Authenticated
}

fn authenticate_gss<S: KeyValueStore>(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    user: &str,
    config: &eggdb_auth::kerberos::KerberosConfig,
    choice: &eggdb_sql::sign_in_rules::SignInChoice,
    store: &S,
) -> AuthenticationOutcome {
    wire.outbox.authentication_gss();
    if wire.flush().is_err() {
        return AuthenticationOutcome::Refused;
    }
    let Some(token) = read_authentication_response(wire, MAX_GSS_TOKEN_BYTES) else {
        return AuthenticationOutcome::Refused;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });
    let mut random_failed = false;
    let mut random = |bytes: &mut [u8]| {
        random_failed |= eggdb_platform::secure_random::fill(bytes).is_err();
    };
    let accepted = match config.accept(&token, now, &mut random) {
        Ok(accepted) if !random_failed => accepted,
        Ok(_) => return refuse_login(wire, shared, user, "the system's random source failed"),
        Err(error) => return refuse_login(wire, shared, user, &error.to_string()),
    };
    let named = config.user_of(&accepted);
    if !is_allowed(shared, choice, store, &named, user) {
        return refuse_login(
            wire,
            shared,
            user,
            &format!(
                "the Kerberos principal {} logs in as \"{}\", not as this user",
                printable(&accepted.principal()),
                printable(&named)
            ),
        );
    }
    if !may_log_in(store, user) {
        return refuse_login(
            wire,
            shared,
            user,
            "no stored role with LOGIN has this name",
        );
    }
    if let Some(reply) = &accepted.reply {
        wire.outbox.authentication_gss_continue(reply);
    }
    wire.outbox.authentication_ok();
    AuthenticationOutcome::Authenticated
}

const OAUTH_MECHANISM: &str = "OAUTHBEARER";

fn json_text(text: &str) -> String {
    let mut out = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32))
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[allow(clippy::too_many_arguments)]
fn authenticate_oauth<S: KeyValueStore>(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    user: &str,
    keys: &eggdb_auth::JwtKeys,
    policy: &eggdb_auth::JwtPolicy,
    discovery: &str,
    scope: &str,
    store: &S,
) -> AuthenticationOutcome {
    wire.outbox.authentication_sasl(&[OAUTH_MECHANISM]);
    if wire.flush().is_err() {
        return AuthenticationOutcome::Refused;
    }
    let Some(body) = read_sasl_message(wire) else {
        return AuthenticationOutcome::Refused;
    };
    let initial = match parse_sasl_initial_response(&body) {
        Ok(initial) if initial.mechanism == OAUTH_MECHANISM => initial,
        Ok(_) => {
            fatal(
                wire,
                SqlState::PROTOCOL_VIOLATION,
                "client selected an invalid SASL authentication mechanism",
            );
            return AuthenticationOutcome::Refused;
        }
        Err(error) => {
            fatal(wire, SqlState::PROTOCOL_VIOLATION, &error.0);
            return AuthenticationOutcome::Refused;
        }
    };
    let token = match eggdb_auth::oauthbearer::bearer_token(&initial.data) {
        Ok(token) => token,
        Err(why) => {
            fatal(wire, SqlState::PROTOCOL_VIOLATION, why);
            return AuthenticationOutcome::Refused;
        }
    };
    let Some(token) = token else {
        let challenge = format!(
            "{{\"status\":\"invalid_token\",\"openid-configuration\":{},\"scope\":{}}}",
            json_text(discovery),
            json_text(scope)
        );
        wire.outbox
            .authentication_sasl_continue(challenge.as_bytes());
        if wire.flush().is_err() {
            return AuthenticationOutcome::Refused;
        }
        let _ = read_sasl_message(wire);
        return refuse_login(wire, shared, user, "the client sent no bearer token");
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });
    let checked = match eggdb_auth::jwt::verify(&token, keys, policy, now) {
        Ok(named) if named == user => Ok(()),
        Ok(named) => Err(format!("the token names user \"{}\"", printable(&named))),
        Err(error) => Err(error.to_string()),
    };
    if let Err(why) = checked {
        return refuse_login(wire, shared, user, &why);
    }
    if !may_log_in(store, user) {
        return refuse_login(
            wire,
            shared,
            user,
            "no stored role with LOGIN has this name",
        );
    }
    wire.outbox.authentication_ok();
    AuthenticationOutcome::Authenticated
}

fn authenticate(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    user: &str,
    stored: Option<ScramVerifier>,
) -> AuthenticationOutcome {
    let config = shared.config;
    let verifier = if user == config.user {
        config.verifier.clone()
    } else if let Some(stored) = stored {
        stored
    } else {
        ScramVerifier::for_unknown_user(&shared.secret, user, config.verifier_iterations())
    };
    let mut nonce = [0u8; SERVER_NONCE_BYTES];
    if eggdb_platform::secure_random::fill(&mut nonce).is_err() {
        fatal(
            wire,
            SqlState::INTERNAL_ERROR,
            "could not generate a random nonce",
        );
        return AuthenticationOutcome::Refused;
    }
    let mut exchange = ScramExchange::new(verifier, &nonce);
    if let Some(binding) = wire.tls().and_then(|info| info.tls_server_end_point()) {
        exchange = exchange.with_channel_binding(binding);
    }
    wire.outbox.authentication_sasl(exchange.mechanisms());
    if wire.flush().is_err() {
        return AuthenticationOutcome::Refused;
    }
    let Some(body) = read_sasl_message(wire) else {
        return AuthenticationOutcome::Refused;
    };
    let initial = match parse_sasl_initial_response(&body) {
        Ok(initial) => initial,
        Err(error) => {
            fatal(wire, SqlState::PROTOCOL_VIOLATION, &error.0);
            return AuthenticationOutcome::Refused;
        }
    };
    if exchange.select_mechanism(&initial.mechanism).is_err() {
        fatal(
            wire,
            SqlState::PROTOCOL_VIOLATION,
            "client selected an invalid SASL authentication mechanism",
        );
        return AuthenticationOutcome::Refused;
    }
    let refuse = |wire: &mut Wire<'_>, failure: ScramFailure| {
        match failure {
            ScramFailure::Malformed(message) => {
                fatal(
                    wire,
                    SqlState::PROTOCOL_VIOLATION,
                    &format!("malformed SCRAM message: {message}"),
                );
            }
            ScramFailure::Unsupported(message) => {
                fatal(wire, SqlState::FEATURE_NOT_SUPPORTED, &message);
            }
            ScramFailure::WrongProof => {
                (shared.log)(&format!(
                    "{}  password authentication failed for user \"{}\"",
                    wire.peer(),
                    printable(user)
                ));
                sleep_unless_stopped(shared.throttle.delay_after_failure(), shared.stop);
                fatal(
                    wire,
                    SqlState::INVALID_PASSWORD,
                    &format!("password authentication failed for user \"{user}\""),
                );
            }
        }
        AuthenticationOutcome::Refused
    };
    let server_first = match exchange.client_first(&initial.data) {
        Ok(server_first) => server_first,
        Err(failure) => return refuse(wire, failure),
    };
    wire.outbox
        .authentication_sasl_continue(server_first.as_bytes());
    if wire.flush().is_err() {
        return AuthenticationOutcome::Refused;
    }
    let Some(body) = read_sasl_message(wire) else {
        return AuthenticationOutcome::Refused;
    };
    match exchange.client_final(&body) {
        Ok(server_final) => {
            wire.outbox
                .authentication_sasl_final(server_final.as_bytes());
            wire.outbox.authentication_ok();
            AuthenticationOutcome::Authenticated
        }
        Err(failure) => refuse(wire, failure),
    }
}

struct PreparedEntry {
    text: String,
    declared_oids: Vec<u32>,
    declared_types: Vec<Option<SqlType>>,
    parameter_count: usize,
    held_bytes: usize,
}

fn statement_held_bytes(name: &str, text: &str, parameter_count: usize) -> usize {
    let per_parameter = std::mem::size_of::<u32>() + std::mem::size_of::<Option<SqlType>>();
    name.len()
        .saturating_add(text.len())
        .saturating_add(parameter_count.saturating_mul(per_parameter))
}

fn too_many_held(what: &str, limit: usize) -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!(
            "cannot keep more than {limit} {what} on one connection; close or deallocate some first"
        ),
    )
}

struct Portal {
    held_bytes: usize,
    text: String,
    declared_types: Vec<Option<SqlType>>,
    parameters: Vec<Parameter>,
    result_formats: Vec<Format>,
    described: Option<Vec<ColumnDescription>>,
    pending: Option<PendingRows>,
    run: PortalRun,
}

enum PortalRun {
    NotYet,
    Failed,
    Finished(String),
}

impl Portal {
    fn total_held_bytes(&self) -> usize {
        self.held_bytes.saturating_add(
            self.pending
                .as_ref()
                .map_or(0, |pending| pending.held_bytes),
        )
    }
}

struct PendingRows {
    columns: Vec<ColumnDescription>,
    rows: std::vec::IntoIter<Vec<eggdb_sql::Value>>,
    tag: String,
    held_bytes: usize,
}

enum RowBatch {
    Sent(usize),
    ConnectionLost,
}

fn tag_with_count(tag: &str, count: usize) -> String {
    match tag.rsplit_once(' ') {
        Some((command, last)) if last.bytes().all(|byte| byte.is_ascii_digit()) => {
            format!("{command} {count}")
        }
        _ => tag.to_owned(),
    }
}

pub(crate) struct Connection<'a, 's> {
    wire: Wire<'a>,
    shared: &'a Shared<'a>,
    session: Session<'s>,
    reported: Vec<(&'static str, String)>,
    statements: HashMap<String, PreparedEntry>,
    portals: HashMap<String, Portal>,
    held: Reservation<'a>,
    skipping_to_sync: bool,
    lost: Option<Lost>,
    cancel: CancelSignal,
    idle: bool,
    idle_limit: Option<eggdb_sql::IdleLimit>,
    process_id: i32,
    listening: bool,
    activity: eggdb_sql::session_activity::ActivityHandle,
    replication: bool,
    exported_snapshot: bool,
}

/// What a connection's turn on a thread ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Turn {
    /// The client left, or the connection was ended.
    Over,
    /// The client has been quiet for a while and nothing ties the session to this thread.
    Quiet,
}

/// A logged-in connection with the database it holds.
pub(crate) struct Served<'a, A> {
    connection: ManuallyDrop<Connection<'a, 'a>>,
    store: *mut A,
    startup: Startup,
    peer: String,
    connected: Instant,
    logs_end: bool,
    _registration: Option<Registration<'a>>,
    _slot: Slot<'a>,
    _open: eggdb_platform::activity::OpenConnection,
}

/// Every part of a connection but its session can change threads; one that cannot stops this
/// from compiling.
const _: () = {
    const fn moves<T: Send>() {}
    moves::<Wire<'static>>();
    moves::<&'static Shared<'static>>();
    moves::<HashMap<String, PreparedEntry>>();
    moves::<HashMap<String, Portal>>();
    moves::<Reservation<'static>>();
    moves::<Option<Lost>>();
    moves::<CancelSignal>();
    moves::<Option<eggdb_sql::IdleLimit>>();
    moves::<eggdb_sql::session_activity::ActivityHandle>();
    moves::<Startup>();
    moves::<Option<Registration<'static>>>();
    moves::<Slot<'static>>();
};

/// A connection between two threads.
pub(crate) struct Traveling<'a, A>(Served<'a, A>);

// SAFETY: `Served::into_traveling` is the only way to make one, and it takes only a connection
// whose session says that it may change threads: no transaction is open, so nothing of the store's
// that belongs to a thread is held, and nothing of the session's is on the thread. The store and
// the directory it borrows are `Sync`, and the constant above checks every other part.
unsafe impl<A: Send + Sync> Send for Traveling<'_, A> {}

impl<'a, A: Send + Sync> Traveling<'a, A> {
    pub(crate) fn arrived(self) -> Served<'a, A> {
        self.0
    }

    /// The socket its client's next message comes on, and when it is given up.
    pub(crate) fn waits_for(&self) -> Option<(SocketHandle, Option<Instant>)> {
        let wire = &self.0.connection.wire;
        Some((wire.socket()?, wire.deadline))
    }
}

impl<A: Send + Sync> Parked for Traveling<'_, A> {
    fn asks_to_run(&self) -> bool {
        let connection = &self.0.connection;
        connection.wire.is_told_to_end()
            || (connection.listening
                && connection
                    .shared
                    .notifications
                    .has_waiting(connection.process_id))
    }
}

impl<'a, A: Send + Sync> Served<'a, A> {
    /// Answers the client until it leaves, or, when `parks`, has been quiet for a while.
    pub(crate) fn take_turn(&mut self, parks: bool) -> Turn {
        self.connection.run(parks)
    }

    pub(crate) fn into_traveling(self) -> Result<Traveling<'a, A>, Self> {
        if self.connection.session.may_change_threads() {
            Ok(Traveling(self))
        } else {
            Err(self)
        }
    }
}

impl<A> Drop for Served<'_, A> {
    fn drop(&mut self) {
        if self.logs_end {
            (self.connection.shared.log)(&format!(
                "{}  disconnection: session time {:.3} s  user={} database={}",
                self.peer,
                self.connected.elapsed().as_secs_f64(),
                printable(&self.startup.user),
                printable(&self.startup.database)
            ));
        }
        self.connection
            .shared
            .notifications
            .remove(self.connection.process_id);
        // SAFETY: the connection is taken out only here, and nothing uses it afterwards.
        let connection = unsafe { ManuallyDrop::take(&mut self.connection) };
        connection.close();
        eggdb_sql::forget_session_of_thread();
        // SAFETY: `store` came from `Box::into_raw` in `log_in` and is given back once; the session
        // that borrowed it is gone.
        drop(unsafe { Box::from_raw(self.store) });
    }
}

/// Logs a client in and gives the connection it then has; `None` when it was refused or left.
pub(crate) fn log_in<'a, D: DatabaseDirectory>(
    mut wire: Wire<'a>,
    shared: &'a Shared<'a>,
    directory: &'a D,
    process_id: i32,
    login: LoginTicket<'a>,
    open: eggdb_platform::activity::OpenConnection,
) -> Option<Served<'a, D::Attached<'a>>> {
    wire.login = Some(login);
    let startup = read_startup(&mut wire, shared)?;
    let chosen = directory.attach(&startup.database);
    let fallback = match &chosen {
        Some(_) => None,
        None => directory.attach(&shared.config.database).or_else(|| {
            directory
                .names()
                .first()
                .and_then(|name| directory.attach(name))
        }),
    };
    let roles_store = chosen.as_ref().or(fallback.as_ref())?;
    let own_user = startup.user == shared.config.user;
    let choice = match (&shared.config.auth_rules, own_user) {
        (Some(rules), false) => {
            let reader = roles_store.begin_read().ok()?;
            let choice = eggdb_sql::sign_in_rules::choice(
                rules,
                &reader,
                &startup.user,
                &startup.database,
                wire.peer_ip(),
                wire.tls().is_some(),
            );
            if let Some(why) = choice.certificate_refused(rules, &reader, wire.tls(), &startup.user)
            {
                refuse_login(&mut wire, shared, &startup.user, why);
                return None;
            }
            choice
        }
        _ => eggdb_sql::sign_in_rules::SignInChoice::stored_password(),
    };
    let method = choice.method.clone();
    let is_stored_role = !own_user;
    let method_name = method.name();
    let outcome = match method {
        eggdb_auth::AuthMethod::ScramSha256 => {
            if let Ok(reader) = roles_store.begin_read() {
                shared
                    .throttle
                    .wait_at_least(eggdb_sql::failed_sign_in_delay(&reader));
            }
            let stored_role = (!own_user)
                .then(|| stored_role_verifier(roles_store, &startup.user))
                .flatten();
            authenticate(&mut wire, shared, &startup.user, stored_role)
        }
        external => authenticate_externally(
            &mut wire,
            shared,
            &startup.user,
            &external,
            &choice,
            roles_store,
        ),
    };
    let accepted = matches!(outcome, AuthenticationOutcome::Authenticated);
    if !own_user {
        eggdb_sql::note_sign_in(roles_store, &startup.user, accepted);
    }
    eggdb_sql::audit_events::record_login(
        &startup.user,
        &startup.database,
        "postgresql",
        &wire.peer(),
        method_name,
        accepted,
    );
    if !accepted {
        return None;
    }
    let Some(slot) = take_slot(&shared.connections, shared.config.max_connections) else {
        (shared.log)(&format!(
            "{}  connection refused: {} connections are open (--max-connections)",
            wire.peer(),
            shared.config.max_connections
        ));
        fatal(
            &mut wire,
            SqlState::TOO_MANY_CONNECTIONS,
            "sorry, too many clients already",
        );
        return None;
    };
    wire.login = None;
    wire.deadline = None;
    wire.budget = Some(&*shared.config.memory_budget);
    drop(fallback);
    let Some(store) = chosen else {
        (shared.log)(&format!(
            "{}  database \"{}\" does not exist",
            wire.peer(),
            printable(&startup.database)
        ));
        let served: Vec<String> = directory
            .names()
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect();
        fatal(
            &mut wire,
            SqlState::INVALID_CATALOG_NAME,
            &format!(
                "database \"{}\" does not exist; this server serves {}",
                startup.database,
                served.join(", ")
            ),
        );
        return None;
    };
    let store = HeldStore::new(store);
    let mut session = Session::new(store.borrowed());
    session.set_served_databases(directory);
    if is_stored_role {
        if let Err(error) = session.identify_role(&startup.user, &startup.database) {
            fatal(&mut wire, error.state(), error.message());
            return None;
        }
    } else {
        session.identify(&startup.user, &startup.database);
    }
    let mut unrecognized_options = Vec::new();
    let mut settings = Vec::new();
    let mut replication = false;
    for (name, value) in &startup.parameters {
        match name.as_str() {
            "user" | "database" => {}
            "options" => settings.extend(options_parameters(value)),
            "replication" => {
                if matches!(value.as_str(), "database") && shared.config.logical_replication {
                    replication = true;
                } else if !matches!(value.as_str(), "false" | "0" | "off" | "no") {
                    fatal(
                        &mut wire,
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "only logical replication connections (replication=database) are served, and only by a server started with --pg-replication",
                    );
                    return None;
                }
            }
            protocol if protocol.starts_with("_pq_.") => {
                unrecognized_options.push(protocol.to_owned());
            }
            _ => settings.push((name.clone(), value.clone())),
        }
    }
    for (name, value) in settings {
        let applied = session.set_parameter(&name, &value);
        if let Err(error) = applied
            && name.eq_ignore_ascii_case(DIALECT_PARAMETER)
        {
            fatal(&mut wire, error.state(), error.message());
            return None;
        }
    }
    session.remember_connection_settings();
    if let Err(error) = session.fire_login_event_triggers() {
        fatal(&mut wire, error.state(), error.message());
        return None;
    }
    if startup.minor > 0 || !unrecognized_options.is_empty() {
        wire.outbox
            .negotiate_protocol_version(0, &unrecognized_options);
    }
    let reported = session.reported_parameters();
    for (name, value) in &reported {
        wire.outbox.parameter_status(name, value);
    }
    let cancel = session.cancel_signal();
    let mut secret_key = [0u8; SECRET_KEY_BYTES];
    let keyed = eggdb_platform::secure_random::fill(&mut secret_key).is_ok();
    wire.outbox
        .backend_key_data(process_id, i32::from_be_bytes(secret_key));
    let registration = keyed.then(|| {
        shared
            .backend_keys
            .register(process_id, secret_key, cancel.clone())
    });
    let application = startup
        .parameters
        .iter()
        .find(|(name, _)| name == "application_name")
        .map_or("", |(_, value)| value.as_str());
    let peer = wire.peer();
    let activity = eggdb_sql::session_activity::register(eggdb_sql::session_activity::Connected {
        pid: process_id,
        protocol: "postgresql",
        user: &startup.user,
        database: &startup.database,
        client: &peer,
        application,
        cancel: Some(&cancel),
    });
    wire.terminate = activity.termination();
    activity.secured(wire.tls());
    session.set_backend_pid(process_id);
    let mut connection = Connection {
        activity,
        wire,
        shared,
        session,
        reported,
        statements: HashMap::new(),
        portals: HashMap::new(),
        held: shared.config.memory_budget.empty_reservation(),
        skipping_to_sync: false,
        lost: None,
        cancel,
        idle: true,
        process_id,
        listening: false,
        idle_limit: None,
        replication,
        exported_snapshot: false,
    };
    if connection.session.is_turned_on("log_connections") {
        (shared.log)(&format!(
            "{peer}  connection authorized: user={} database={}",
            printable(&startup.user),
            printable(&startup.database)
        ));
    }
    let logs_end = connection.session.is_turned_on("log_disconnections");
    let connected = Instant::now();
    connection.ready_for_query();
    let is_connected = connection.wire.flush().is_ok();
    let served = Served {
        connection: ManuallyDrop::new(connection),
        store: store.into_raw(),
        startup,
        peer,
        connected,
        logs_end,
        _registration: registration,
        _slot: slot,
        _open: open,
    };
    is_connected.then_some(served)
}

/// The database of a connection while it logs in, at a place that does not change when the
/// connection moves.
struct HeldStore<A>(*mut A);

impl<A> HeldStore<A> {
    fn new(store: A) -> Self {
        Self(Box::into_raw(Box::new(store)))
    }

    /// The store for as long as the connection keeps it: `Served` closes the session before it
    /// gives the store up, and a session of a login that fails ends before this value.
    fn borrowed<'a>(&self) -> &'a A
    where
        A: 'a,
    {
        // SAFETY: the pointer came from `Box::into_raw` and stays valid until the session made
        // over it has ended, as said above; nobody changes the store through another reference.
        unsafe { &*self.0 }
    }

    fn into_raw(self) -> *mut A {
        ManuallyDrop::new(self).0
    }
}

impl<A> Drop for HeldStore<A> {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `Box::into_raw` and is given back once: `into_raw` keeps
        // this from running.
        drop(unsafe { Box::from_raw(self.0) });
    }
}

impl<'a, 's> Connection<'a, 's> {
    fn exchange_notifications(&mut self) {
        let channels = self.session.listening_channels();
        self.listening = !channels.is_empty();
        let sent = self.session.take_notifications();
        if !self.listening && sent.is_empty() {
            return;
        }
        let delivered = self
            .shared
            .notifications
            .exchange(self.process_id, channels, sent);
        self.write_notifications(delivered);
    }

    fn write_notifications(&mut self, delivered: Vec<crate::notifications::Delivered>) {
        for notification in delivered {
            self.wire.outbox.notification_response(
                notification.sender,
                &notification.channel,
                &notification.payload,
            );
        }
    }

    fn deliver_while_idle(&mut self) {
        let delivered = self.shared.notifications.waiting(self.process_id);
        if !delivered.is_empty() {
            self.write_notifications(delivered);
            let _ = self.wire.flush();
        }
    }

    fn ready_for_query(&mut self) {
        self.exchange_notifications();
        self.idle = true;
        let status = match self.session.transaction_status() {
            TransactionStatus::Idle => b'I',
            TransactionStatus::InBlock => b'T',
            TransactionStatus::Failed => b'E',
        };
        self.wire.outbox.ready_for_query(status);
    }

    fn end_idle_session(&mut self) {
        let limit = self
            .idle_limit
            .unwrap_or_else(|| eggdb_sql::IdleLimit::session(std::time::Duration::ZERO));
        (self.shared.log)(&format!("{}  {}", self.wire.peer(), limit.message));
        fatal(&mut self.wire, limit.state, limit.message);
    }

    fn close(self) {
        let _ = self.session.close();
    }

    fn run(&mut self, parks: bool) -> Turn {
        let mut quiet_since = Instant::now();
        loop {
            self.wire.release_message_reservation();
            if self.wire.deadline.is_none() {
                let own = self.idle.then(|| self.session.idle_limit()).flatten();
                let server = self
                    .shared
                    .config
                    .idle_timeout
                    .map(eggdb_sql::IdleLimit::session);
                self.idle_limit = own
                    .into_iter()
                    .chain(server)
                    .min_by_key(|limit| limit.after);
                self.wire.deadline = self
                    .idle_limit
                    .and_then(|limit| Instant::now().checked_add(limit.after));
            }
            let may_park = parks && self.idle && self.session.may_change_threads();
            if self.idle && self.listening && matches!(self.wire.wait_for_message(), Ok(false)) {
                self.deliver_while_idle();
                if may_park && quiet_since.elapsed() >= PARK_AFTER {
                    return Turn::Quiet;
                }
                continue;
            }
            let quiet_limit = may_park.then_some(PARK_AFTER);
            let (tag, body) = match self
                .wire
                .read_message_within(MAX_MESSAGE_BYTES, quiet_limit)
            {
                Ok(Some(message)) => {
                    quiet_since = Instant::now();
                    message
                }
                Ok(None) => return Turn::Quiet,
                Err(WireError::Stopping) => {
                    self.shared
                        .ended_by_stop
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    fatal(
                        &mut self.wire,
                        SqlState::ADMIN_SHUTDOWN,
                        "terminating connection due to administrator command",
                    );
                    return Turn::Over;
                }
                Err(WireError::TooLarge(length)) => {
                    fatal(
                        &mut self.wire,
                        SqlState::PROTOCOL_VIOLATION,
                        &format!("invalid message length {length}"),
                    );
                    return Turn::Over;
                }
                Err(WireError::OverBudget(length)) => {
                    let error = over_budget(length);
                    fatal(&mut self.wire, error.state(), error.message());
                    return Turn::Over;
                }
                Err(WireError::TimedOut) => {
                    self.end_idle_session();
                    return Turn::Over;
                }
                Err(WireError::Closed | WireError::Io) => return Turn::Over,
            };
            self.wire.deadline = None;
            let encoding = self.session.client_encoding();
            self.wire.outbox.set_client_encoding(encoding);
            let message = match parse_message_in(tag, &body, encoding) {
                Ok(message) => message,
                Err(error) => {
                    fatal(&mut self.wire, SqlState::PROTOCOL_VIOLATION, &error.0);
                    return Turn::Over;
                }
            };
            drop(body);
            if self.idle
                && !matches!(
                    message,
                    FrontendMessage::Sync | FrontendMessage::Flush | FrontendMessage::Terminate
                )
            {
                self.idle = false;
                self.cancel.clear();
            }
            if self.skipping_to_sync
                && !matches!(message, FrontendMessage::Sync | FrontendMessage::Terminate)
            {
                continue;
            }
            let keep_going = match message {
                FrontendMessage::Query(text) => self.simple_query(&text),
                FrontendMessage::Parse {
                    name,
                    query,
                    parameter_types,
                } => self.extended(|connection| connection.parse(name, query, parameter_types)),
                FrontendMessage::Bind {
                    portal,
                    statement,
                    parameter_formats,
                    parameters,
                    result_formats,
                } => self.extended(|connection| {
                    connection.bind(
                        portal,
                        &statement,
                        &parameter_formats,
                        parameters,
                        result_formats,
                    )
                }),
                FrontendMessage::Describe(target, name) => {
                    self.extended(|connection| connection.describe(target, &name))
                }
                FrontendMessage::Execute { portal, max_rows } => {
                    let logged = self.portals.get(&portal).and_then(|found| {
                        self.activity.started(&found.text);
                        self.logs_statements().then(|| found.text.clone())
                    });
                    if let Some(text) = &logged {
                        self.log_statement(text);
                    }
                    let started = Instant::now();
                    let keeps_going =
                        self.extended(|connection| connection.execute(&portal, max_rows));
                    if let Some(text) = &logged {
                        self.log_if_slow(started, text);
                        self.log_plan_if_slow(started, text);
                    }
                    keeps_going
                }
                FrontendMessage::Close(target, name) => {
                    match target {
                        Target::Statement => self.remove_statement(&name),
                        Target::Portal => self.remove_portal(&name),
                    }
                    self.wire.outbox.close_complete();
                    true
                }
                FrontendMessage::Sync => {
                    let failed = std::mem::take(&mut self.skipping_to_sync);
                    self.finish_implicit_transaction(!failed);
                    self.report_idle();
                    self.ready_for_query();
                    self.wire.flush().is_ok()
                }
                FrontendMessage::Flush => self.wire.flush().is_ok(),
                FrontendMessage::Terminate => false,
                FrontendMessage::CopyData
                | FrontendMessage::CopyDone
                | FrontendMessage::CopyFail(_) => true,
                FrontendMessage::FunctionCall {
                    function,
                    argument_formats,
                    arguments,
                    result_format,
                } => {
                    self.session.start_implicit_transaction();
                    let called =
                        self.function_call(function, &argument_formats, &arguments, result_format);
                    let succeeded = match called {
                        Ok(value) => {
                            match self.wire.outbox.function_call_response(value.as_deref()) {
                                Ok(()) => true,
                                Err(error) => {
                                    report_error(
                                        &mut self.wire,
                                        Severity::Error,
                                        &too_large(error),
                                        None,
                                    );
                                    false
                                }
                            }
                        }
                        Err(error) => {
                            report_error(&mut self.wire, Severity::Error, &error, None);
                            false
                        }
                    };
                    self.finish_implicit_transaction(succeeded);
                    self.ready_for_query();
                    self.wire.flush().is_ok()
                }
                FrontendMessage::AuthenticationResponse(_) | FrontendMessage::Other(_) => {
                    fatal(
                        &mut self.wire,
                        SqlState::PROTOCOL_VIOLATION,
                        &format!(
                            "invalid frontend message type {}",
                            char::from(tag).escape_default()
                        ),
                    );
                    false
                }
            };
            if !keep_going || !self.still_connected() {
                return Turn::Over;
            }
        }
    }

    fn still_connected(&mut self) -> bool {
        match self.lost.take() {
            None => true,
            Some(Lost::Closed) => false,
            Some(Lost::Stopping) => {
                self.shared
                    .ended_by_stop
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                fatal(
                    &mut self.wire,
                    SqlState::ADMIN_SHUTDOWN,
                    "terminating connection due to administrator command",
                );
                false
            }
            Some(Lost::TooLarge(length)) => {
                fatal(
                    &mut self.wire,
                    SqlState::PROTOCOL_VIOLATION,
                    &format!("invalid message length {length}"),
                );
                false
            }
            Some(Lost::OverBudget(length)) => {
                let error = over_budget(length);
                fatal(&mut self.wire, error.state(), error.message());
                false
            }
        }
    }

    fn finish_implicit_transaction(&mut self, succeeded: bool) {
        let ended = if succeeded {
            self.session.commit_implicit_transaction()
        } else {
            self.session.roll_back_implicit_transaction()
        };
        if let Err(error) = ended {
            report_error(&mut self.wire, Severity::Error, &error, None);
        }
        if self.session.transaction_status() == TransactionStatus::Idle {
            self.clear_portals();
        }
    }

    fn discard_all(&mut self) {
        self.statements.clear();
        self.portals.clear();
        self.held.resize(0);
    }

    fn hold(&mut self, replaced: usize, added: usize) -> Result<(), SqlError> {
        let total = self
            .held
            .bytes()
            .saturating_sub(replaced)
            .saturating_add(added);
        if total > MAX_HELD_BYTES {
            return Err(too_many_held(
                "bytes of prepared statements and bound parameters",
                MAX_HELD_BYTES,
            ));
        }
        if !self.held.resize(total) {
            return Err(SqlError::new(
                SqlState::OUT_OF_MEMORY,
                format!(
                    "out of memory: the server's connections already hold their memory budget, so {added} more bytes of prepared statements and bound parameters cannot be kept now"
                ),
            ));
        }
        Ok(())
    }

    fn release_held(&mut self, bytes: usize) {
        let total = self.held.bytes().saturating_sub(bytes);
        self.held.resize(total);
    }

    fn remove_statement(&mut self, name: &str) {
        if let Some(entry) = self.statements.remove(name) {
            self.release_held(entry.held_bytes);
            self.session.protocol_statement_closed(name);
        }
    }

    fn remove_portal(&mut self, name: &str) {
        if let Some(portal) = self.portals.remove(name) {
            self.release_held(portal.total_held_bytes());
        }
    }

    fn clear_portals(&mut self) {
        let released = self
            .portals
            .drain()
            .map(|(_, portal)| portal.total_held_bytes())
            .fold(0, usize::saturating_add);
        self.release_held(released);
    }

    fn forget_deallocated_statements(&mut self) {
        for deallocated in self.session.take_deallocated_statements() {
            match deallocated {
                Some(name) => self.remove_statement(&name),
                None => {
                    let mut released = 0usize;
                    self.statements.retain(|name, entry| {
                        let keep = name.is_empty();
                        if !keep {
                            released = released.saturating_add(entry.held_bytes);
                        }
                        keep
                    });
                    self.release_held(released);
                }
            }
        }
    }

    fn extended(
        &mut self,
        step: impl FnOnce(&mut Self) -> Result<(), (SqlError, Option<String>)>,
    ) -> bool {
        self.session.start_implicit_transaction();
        if let Err((error, text)) = step(self) {
            self.log_failure(&error, text.as_deref());
            if self.lost.is_none() {
                report_error(&mut self.wire, Severity::Error, &error, text.as_deref());
            }
            self.skipping_to_sync = true;
        }
        self.wire.flush_if_large().is_ok()
    }

    fn report_changed_parameters(&mut self) {
        let now = self.session.reported_parameters();
        for (name, value) in &now {
            let before = self
                .reported
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value);
            if before != Some(value) {
                self.wire.outbox.parameter_status(name, value);
            }
        }
        self.reported = now;
    }

    fn logs_statements(&self) -> bool {
        self.session.slow_statement_threshold().is_some()
            || self.session.is_turned_on("log_duration")
            || self.session.logs_plans()
            || self.session.logs_statement("")
            || self.session.logs_statement("create")
    }

    fn log_statement(&self, text: &str) {
        if self.session.logs_statement(text) {
            let shown: String = text.chars().take(LOGGED_STATEMENT_CHARS).collect();
            (self.shared.log)(&format!(
                "{}  statement: {}",
                self.wire.peer(),
                printable(&shown)
            ));
        }
    }

    fn log_failure(&self, error: &SqlError, text: Option<&str>) {
        if !self.session.logs_failed_statements() {
            return;
        }
        let shown: String = text
            .unwrap_or_default()
            .chars()
            .take(LOGGED_STATEMENT_CHARS)
            .collect();
        (self.shared.log)(&format!(
            "{}  error {}: {}  statement: {}",
            self.wire.peer(),
            error.state().code(),
            printable(error.message()),
            printable(&shown)
        ));
    }

    fn log_plan_if_slow(&mut self, started: Instant, text: &str) {
        let took = started.elapsed();
        let Some(plan) = self.session.logged_plan(text, took) else {
            return;
        };
        let shown: String = text.chars().take(LOGGED_STATEMENT_CHARS).collect();
        (self.shared.log)(&format!(
            "{}  duration: {:.3} ms  plan: Query Text: {}",
            self.wire.peer(),
            took.as_secs_f64() * 1000.0,
            printable(&shown)
        ));
        for line in plan.lines() {
            (self.shared.log)(&format!("{}    {}", self.wire.peer(), printable(line)));
        }
    }

    fn log_if_slow(&self, started: Instant, text: &str) {
        let took = started.elapsed();
        let Some(threshold) = self.session.slow_statement_threshold() else {
            if self.session.is_turned_on("log_duration") {
                (self.shared.log)(&format!(
                    "{}  duration: {:.3} ms",
                    self.wire.peer(),
                    took.as_secs_f64() * 1000.0
                ));
            }
            return;
        };
        if took < threshold {
            return;
        }
        let shown: String = text.chars().take(LOGGED_STATEMENT_CHARS).collect();
        (self.shared.log)(&format!(
            "{}  duration: {:.3} ms  statement: {}",
            self.wire.peer(),
            took.as_secs_f64() * 1000.0,
            printable(&shown)
        ));
    }

    fn function_call(
        &mut self,
        function: u32,
        argument_formats: &[Format],
        arguments: &[Option<Vec<u8>>],
        result_format: Format,
    ) -> SqlResult<Option<Vec<u8>>> {
        let lookup = format!(
            "SELECT n.nspname, p.proname, p.proargtypes, p.prorettype FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE p.oid = {function}"
        );
        let mut found = Vec::new();
        self.session.execute(&lookup, &mut |result| {
            if result.columns.is_some() {
                found.extend(result.rows);
            }
        })?;
        let Some(row) = found.into_iter().next() else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function with OID {function} does not exist"),
            ));
        };
        let text = |at: usize| row.get(at).and_then(Value::to_text).unwrap_or_default();
        let schema = text(0);
        let name = text(1);
        let argument_types: Vec<u32> = text(2)
            .split(|character: char| !character.is_ascii_digit())
            .filter(|digits| !digits.is_empty())
            .filter_map(|digits| digits.parse().ok())
            .collect();
        let result_type: u32 = text(3).parse().unwrap_or(TEXT_OID);
        if argument_types.len() != arguments.len() {
            return Err(SqlError::new(
                SqlState::PROTOCOL_VIOLATION,
                format!(
                    "function {name} takes {} arguments, the call sent {}",
                    argument_types.len(),
                    arguments.len()
                ),
            ));
        }
        let mut rendered = Vec::with_capacity(arguments.len());
        for (index, (argument, oid)) in arguments.iter().zip(&argument_types).enumerate() {
            rendered.push(match argument {
                None => "NULL".to_owned(),
                Some(bytes) => {
                    let value = decode_parameter_in(
                        bytes,
                        *oid,
                        format_at(argument_formats, index),
                        index + 1,
                        self.session.client_encoding(),
                    )?;
                    format!("'{}'", value.replace('\'', "''"))
                }
            });
        }
        let call = format!(
            "SELECT {}.{}({})",
            quote_identifier(&schema),
            quote_identifier(&name),
            rendered.join(", ")
        );
        let mut value = None;
        self.session.execute(&call, &mut |result| {
            if result.columns.is_some() {
                value = result
                    .rows
                    .into_iter()
                    .next()
                    .and_then(|row| row.into_iter().next());
            }
        })?;
        let zone = self.session.time_zone();
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(value) => encode_value_in(
                &value,
                result_type,
                result_format,
                zone,
                self.session.client_encoding(),
            ),
        }
    }

    fn report_idle(&self) {
        let status = self.session.transaction_status();
        self.activity.finished(
            !matches!(status, TransactionStatus::Idle),
            matches!(status, TransactionStatus::Failed),
        );
    }

    fn simple_query(&mut self, text: &str) -> bool {
        if self.replication
            && let Some(command) = crate::walsender::replication_command(text)
        {
            return self.replication_command(command, text);
        }
        if self.exported_snapshot {
            self.release_exported_snapshot();
        }
        let started = Instant::now();
        self.activity.started(text);
        self.log_statement(text);
        let keep_going = self.simple_query_timed(text);
        self.report_idle();
        self.log_if_slow(started, text);
        self.log_plan_if_slow(started, text);
        keep_going
    }

    fn simple_query_timed(&mut self, text: &str) -> bool {
        self.session.start_implicit_transaction();
        let mut results = 0usize;
        let mut sent = true;
        let mut unsendable = None;
        let mut discarded_all = false;
        let encoding = self.session.client_encoding();
        let wire = RefCell::new(&mut self.wire);
        let mut copy = WireCopy {
            wire: &wire,
            lost: None,
        };
        let outcome = self.session.execute_with_copy(
            text,
            &mut |result| {
                results += 1;
                discarded_all |= result.tag == DISCARD_ALL_TAG;
                let mut wire = wire.borrow_mut();
                for notice in &result.notices {
                    send_notice(&mut wire, notice);
                }
                if let Some(columns) = &result.columns {
                    let description = describe_columns(columns, &result.rows, &[]);
                    if let Err(error) = wire.outbox.row_description(&description) {
                        unsendable = Some(too_large(error));
                        return false;
                    }
                    for row in &result.rows {
                        let values: Result<Vec<Option<Vec<u8>>>, SqlError> = row
                            .iter()
                            .map(|value| match (value.to_text(), encoding) {
                                (Some(text), Some(encoding)) => encoding.encode(&text).map(Some),
                                (text, _) => Ok(text.map(String::into_bytes)),
                            })
                            .collect();
                        let values = match values {
                            Ok(values) => values,
                            Err(error) => {
                                unsendable = Some(error);
                                return false;
                            }
                        };
                        if let Err(error) = wire.outbox.data_row(&values) {
                            unsendable = Some(too_large(error));
                            return false;
                        }
                        if wire.flush_if_large().is_err() {
                            sent = false;
                            return false;
                        }
                    }
                }
                wire.outbox.command_complete(&result.tag);
                sent = wire.flush_if_large().is_ok();
                sent
            },
            &mut copy,
        );
        self.lost = copy.lost;
        if !sent || self.lost == Some(Lost::Closed) {
            return false;
        }
        let outcome = match unsendable {
            Some(error) => Err(error),
            None => outcome,
        };
        let succeeded = outcome.is_ok();
        match outcome {
            Ok(()) if results == 0 => self.wire.outbox.empty_query_response(),
            Ok(()) => {}
            Err(_) if self.lost.is_some() => return true,
            Err(error) => {
                for notice in eggdb_sql::take_notices_before_error() {
                    send_notice(&mut self.wire, &notice);
                }
                self.log_failure(&error, Some(text));
                report_error(&mut self.wire, Severity::Error, &error, Some(text))
            }
        }
        if discarded_all {
            self.discard_all();
        }
        self.forget_deallocated_statements();
        self.finish_implicit_transaction(succeeded);
        self.report_changed_parameters();
        self.ready_for_query();
        self.wire.flush().is_ok()
    }

    fn release_exported_snapshot(&mut self) {
        if self.exported_snapshot {
            self.exported_snapshot = false;
            let _ = self.session.execute("COMMIT", &mut |_| {});
        }
    }

    fn text_rows(&mut self, columns: &[&str], rows: Vec<Vec<Option<String>>>, tag: &str) {
        let description: Vec<ColumnDescription> = columns
            .iter()
            .map(|name| ColumnDescription {
                name: (*name).to_owned(),
                type_oid: crate::types::oid_of(eggdb_sql::SqlType::Text),
                type_size: -1,
                type_modifier: -1,
                format: Format::Text,
            })
            .collect();
        if self.wire.outbox.row_description(&description).is_err() {
            return;
        }
        for row in rows {
            let values: Vec<Option<Vec<u8>>> = row
                .into_iter()
                .map(|value| value.map(String::into_bytes))
                .collect();
            if self.wire.outbox.data_row(&values).is_err() {
                return;
            }
        }
        self.wire.outbox.command_complete(tag);
    }

    fn export_slot_snapshot(&mut self) -> Result<Option<String>, SqlError> {
        self.session.execute(
            "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
            &mut |_| {},
        )?;
        self.exported_snapshot = true;
        let mut name = None;
        self.session
            .execute("SELECT pg_export_snapshot()", &mut |result| {
                name = result
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .and_then(eggdb_sql::Value::to_text);
            })?;
        Ok(name)
    }

    fn replication_command(
        &mut self,
        command: crate::walsender::ReplicationCommand,
        text: &str,
    ) -> bool {
        use crate::walsender::ReplicationCommand;
        self.release_exported_snapshot();
        let outcome: Result<(), SqlError> = match command {
            ReplicationCommand::IdentifySystem => {
                let row =
                    crate::walsender::identify_row(&mut self.session, &self.shared.config.database);
                self.text_rows(
                    &["systemid", "timeline", "xlogpos", "dbname"],
                    vec![row],
                    "IDENTIFY_SYSTEM",
                );
                Ok(())
            }
            ReplicationCommand::CreateSlot {
                name,
                export_snapshot,
            } => (|| {
                let snapshot = if export_snapshot {
                    self.export_slot_snapshot()?
                } else {
                    None
                };
                let lsn = self.session.create_logical_slot(&name)?;
                let row = crate::walsender::slot_row(&name, lsn, snapshot);
                self.text_rows(
                    &[
                        "slot_name",
                        "consistent_point",
                        "snapshot_name",
                        "output_plugin",
                    ],
                    vec![row],
                    "CREATE_REPLICATION_SLOT",
                );
                Ok(())
            })(),
            ReplicationCommand::DropSlot { name } => {
                self.session.drop_logical_slot(&name).map(|()| {
                    self.wire.outbox.command_complete("DROP_REPLICATION_SLOT");
                })
            }
            ReplicationCommand::StartReplication { slot, lsn, options } => {
                match crate::walsender::output_options(&options) {
                    Ok(output) => match crate::walsender::publication_names(&options)
                        .map_err(|message| {
                            SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
                        })
                        .and_then(|names| self.session.publication_filter(&names))
                    {
                        Ok(filter) => return self.stream_changes(&slot, lsn, &filter, &output),
                        Err(error) => Err(error),
                    },
                    Err(message) => Err(SqlError::new(SqlState::FEATURE_NOT_SUPPORTED, message)),
                }
            }
        };
        if let Err(error) = outcome {
            if self.exported_snapshot {
                self.release_exported_snapshot();
            }
            report_error(&mut self.wire, Severity::Error, &error, Some(text));
        }
        self.ready_for_query();
        self.wire.flush().is_ok()
    }

    fn stream_changes(
        &mut self,
        slot: &str,
        start: u64,
        filter: &eggdb_sql::PublicationFilter,
        output: &crate::walsender::OutputOptions,
    ) -> bool {
        use crate::walsender::{
            keepalive, sequence_of, status_positions, transaction_messages, xlog_data,
        };
        let held = self.session.use_logical_slot(slot).and_then(|held| {
            self.session
                .logical_slot_position(slot)
                .map(|confirmed| (held, confirmed))
        });
        let (_held, confirmed) = match held {
            Ok(found) => found,
            Err(error) => {
                report_error(&mut self.wire, Severity::Error, &error, None);
                self.ready_for_query();
                return self.wire.flush().is_ok();
            }
        };
        let mut sent = sequence_of(start).max(confirmed);
        self.wire.outbox.copy_both_response();
        if self.wire.flush().is_err() {
            return false;
        }
        let mut described = std::collections::HashSet::new();
        let mut last_keepalive = Instant::now();
        let mut was_caught_up = false;
        loop {
            match self.session.logical_changes_after(sent, REPLICATION_BATCH) {
                Ok(transactions) => {
                    let mut bytes = 0u64;
                    for transaction in &transactions {
                        let published = crate::walsender::published(transaction, filter, output);
                        for (lsn, message) in published
                            .iter()
                            .flat_map(|kept| transaction_messages(kept, &mut described, output))
                        {
                            bytes = bytes.saturating_add(message.len() as u64);
                            if self
                                .wire
                                .outbox
                                .copy_data(&xlog_data(lsn, &message))
                                .is_err()
                            {
                                return false;
                            }
                        }
                        sent = transaction.lsn;
                    }
                    if !transactions.is_empty() && self.wire.flush().is_err() {
                        return false;
                    }
                    let caught_up = transactions.len() < REPLICATION_BATCH;
                    if !transactions.is_empty() || caught_up != was_caught_up {
                        was_caught_up = caught_up;
                        self.activity.sent(sent.saturating_mul(16), caught_up);
                        self.session
                            .count_decoded(slot, transactions.len() as u64, bytes);
                    }
                }
                Err(error) => {
                    report_error(&mut self.wire, Severity::Error, &error, None);
                    self.ready_for_query();
                    return self.wire.flush().is_ok();
                }
            }
            if last_keepalive.elapsed() >= KEEPALIVE_EVERY {
                last_keepalive = Instant::now();
                if self
                    .wire
                    .outbox
                    .copy_data(&keepalive(sent.saturating_mul(16), false))
                    .is_err()
                    || self.wire.flush().is_err()
                {
                    return false;
                }
            }
            self.wire.deadline = Some(Instant::now() + REPLICATION_POLL);
            let read = self.wire.read_message(MAX_MESSAGE_BYTES);
            self.wire.deadline = None;
            match read {
                Ok((b'd', body)) => {
                    if let Some(status) = status_positions(&body) {
                        self.activity
                            .replied(status.written, status.flushed, status.applied);
                        let _ = self
                            .session
                            .confirm_logical_slot(slot, sequence_of(status.flushed));
                    }
                }
                Ok((b'c', _)) => {
                    self.wire.outbox.copy_done();
                    self.wire.outbox.command_complete("COPY 0");
                    self.ready_for_query();
                    return self.wire.flush().is_ok();
                }
                Ok((b'X', _)) => return false,
                Ok(_) | Err(WireError::TimedOut) => {}
                Err(_) => return false,
            }
        }
    }

    fn refuse_in_failed_block(&self, text: &str) -> Result<(), (SqlError, Option<String>)> {
        if self.session.transaction_status() == TransactionStatus::Failed
            && !is_transaction_exit(text)
        {
            return Err((aborted(), None));
        }
        Ok(())
    }

    fn parse(
        &mut self,
        name: String,
        query: String,
        parameter_oids: Vec<u32>,
    ) -> Result<(), (SqlError, Option<String>)> {
        if !name.is_empty() && self.statements.contains_key(&name) {
            return Err((
                SqlError::new(
                    SqlState::DUPLICATE_PREPARED_STATEMENT,
                    format!("prepared statement \"{name}\" already exists"),
                ),
                None,
            ));
        }
        self.refuse_in_failed_block(&query)?;
        let declared_types: Vec<Option<SqlType>> =
            parameter_oids.iter().map(|&oid| sql_type_of(oid)).collect();
        let replaced = self.statements.get(&name).map(|entry| entry.held_bytes);
        if replaced.is_none() && self.statements.len() >= MAX_PREPARED_STATEMENTS {
            return Err((
                too_many_held("prepared statements", MAX_PREPARED_STATEMENTS),
                None,
            ));
        }
        let kept_bytes = statement_held_bytes(&name, &query, parameter_oids.len());
        let held_bytes = if name.is_empty() {
            kept_bytes
        } else {
            kept_bytes.saturating_mul(2)
        };
        let prepared = self
            .session
            .prepare(&query, &declared_types)
            .map_err(|error| (error, Some(query.clone())))?;
        self.hold(replaced.unwrap_or(0), held_bytes)
            .map_err(|error| (error, None))?;
        if !name.is_empty() {
            self.session
                .protocol_statement_prepared(&name, &query, &declared_types);
        }
        self.statements.insert(
            name,
            PreparedEntry {
                text: query,
                declared_oids: parameter_oids,
                declared_types,
                parameter_count: prepared.parameter_count,
                held_bytes,
            },
        );
        self.wire.outbox.parse_complete();
        Ok(())
    }

    fn bind(
        &mut self,
        portal_name: String,
        statement_name: &str,
        parameter_formats: &[Format],
        values: Vec<Option<Vec<u8>>>,
        result_formats: Vec<Format>,
    ) -> Result<(), (SqlError, Option<String>)> {
        let Some(statement) = self.statements.get(statement_name) else {
            return Err((
                SqlError::new(
                    SqlState::INVALID_SQL_STATEMENT_NAME,
                    format!("prepared statement \"{statement_name}\" does not exist"),
                ),
                None,
            ));
        };
        if !portal_name.is_empty() && self.portals.contains_key(&portal_name) {
            return Err((
                SqlError::new(
                    SqlState::DUPLICATE_CURSOR,
                    format!("portal \"{portal_name}\" already exists"),
                ),
                None,
            ));
        }
        let replaced = self.portals.get(&portal_name).map(Portal::total_held_bytes);
        if replaced.is_none() && self.portals.len() >= MAX_PORTALS {
            return Err((too_many_held("portals", MAX_PORTALS), None));
        }
        let held_bytes = values
            .iter()
            .map(|value| value.as_ref().map_or(0, Vec::len))
            .fold(
                statement_held_bytes(&portal_name, &statement.text, values.len()),
                usize::saturating_add,
            );
        if parameter_formats.len() > 1 && parameter_formats.len() != values.len() {
            return Err((
                protocol_violation(format!(
                    "bind message has {} parameter formats but {} parameters",
                    parameter_formats.len(),
                    values.len()
                )),
                None,
            ));
        }
        if values.len() != statement.parameter_count {
            return Err((
                protocol_violation(format!(
                    "bind message supplies {} parameters, but prepared statement \"{statement_name}\" requires {}",
                    values.len(),
                    statement.parameter_count
                )),
                None,
            ));
        }
        self.refuse_in_failed_block(&statement.text)?;
        let mut parameters = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let oid = statement.declared_oids.get(index).copied().unwrap_or(0);
            let encoding = self.session.client_encoding();
            let value = value
                .map(|bytes| {
                    decode_parameter_in(
                        &bytes,
                        oid,
                        format_at(parameter_formats, index),
                        index + 1,
                        encoding,
                    )
                })
                .transpose()
                .map_err(|error| (error, None))?;
            parameters.push(Parameter {
                declared_type: statement.declared_types.get(index).copied().flatten(),
                value,
            });
        }
        let portal = Portal {
            held_bytes,
            text: statement.text.clone(),
            declared_types: statement.declared_types.clone(),
            parameters,
            result_formats,
            described: None,
            pending: None,
            run: PortalRun::NotYet,
        };
        self.hold(replaced.unwrap_or(0), held_bytes)
            .map_err(|error| (error, None))?;
        self.session.protocol_statement_ran(statement_name);
        self.portals.insert(portal_name, portal);
        self.wire.outbox.bind_complete();
        Ok(())
    }

    fn describe(&mut self, target: Target, name: &str) -> Result<(), (SqlError, Option<String>)> {
        match target {
            Target::Statement => {
                let Some(statement) = self.statements.get(name) else {
                    return Err((
                        SqlError::new(
                            SqlState::INVALID_SQL_STATEMENT_NAME,
                            format!("prepared statement \"{name}\" does not exist"),
                        ),
                        None,
                    ));
                };
                let text = statement.text.clone();
                let declared_oids = statement.declared_oids.clone();
                let declared_types = statement.declared_types.clone();
                let description = self
                    .session
                    .describe(&text, &declared_types)
                    .map_err(|error| (error, Some(text.clone())))?;
                let oids: Vec<u32> = description
                    .parameter_types
                    .iter()
                    .enumerate()
                    .map(|(index, sql_type)| {
                        match declared_oids
                            .get(index)
                            .copied()
                            .filter(|&oid| oid != 0 && oid != UNKNOWN_OID)
                        {
                            Some(oid) => oid,
                            None => sql_type.map_or(TEXT_OID, oid_of),
                        }
                    })
                    .collect();
                self.wire
                    .outbox
                    .parameter_description(&oids)
                    .map_err(|error| (too_large(error), None))?;
                self.send_row_description(description.columns.as_deref(), &[])?;
            }
            Target::Portal => {
                if self.portals.get(name).is_none()
                    && let Some(columns) = self.session.declared_cursor_columns(name)
                {
                    self.send_row_description(Some(&columns), &[])?;
                    return Ok(());
                }
                let Some(portal) = self.portals.get(name) else {
                    return Err((
                        SqlError::new(
                            SqlState::INVALID_CURSOR_NAME,
                            format!("portal \"{name}\" does not exist"),
                        ),
                        None,
                    ));
                };
                if let Some(pending) = &portal.pending {
                    let columns = pending.columns.clone();
                    self.wire
                        .outbox
                        .row_description(&columns)
                        .map_err(|error| (too_large(error), None))?;
                    return Ok(());
                }
                let text = portal.text.clone();
                let declared_types = portal.declared_types.clone();
                let formats = portal.result_formats.clone();
                let description = self
                    .session
                    .describe(&text, &declared_types)
                    .map_err(|error| (error, Some(text.clone())))?;
                let described =
                    self.send_row_description(description.columns.as_deref(), &formats)?;
                if let Some(portal) = self.portals.get_mut(name) {
                    portal.described = described;
                }
            }
        }
        Ok(())
    }

    fn send_row_description(
        &mut self,
        columns: Option<&[OutputColumn]>,
        formats: &[Format],
    ) -> Result<Option<Vec<ColumnDescription>>, (SqlError, Option<String>)> {
        match columns {
            Some(columns) => {
                let description = describe_columns(columns, &[], formats);
                self.wire
                    .outbox
                    .row_description(&description)
                    .map_err(|error| (too_large(error), None))?;
                Ok(Some(description))
            }
            None => {
                self.wire.outbox.no_data();
                Ok(None)
            }
        }
    }

    fn execute(&mut self, name: &str, max_rows: i32) -> Result<(), (SqlError, Option<String>)> {
        let Some(portal) = self.portals.get_mut(name) else {
            return Err((
                SqlError::new(
                    SqlState::INVALID_CURSOR_NAME,
                    format!("portal \"{name}\" does not exist"),
                ),
                None,
            ));
        };
        let limit = usize::try_from(max_rows)
            .ok()
            .filter(|&limit| limit > 0)
            .unwrap_or(usize::MAX);
        if let Some(pending) = portal.pending.take() {
            return self.send_rows(name, pending, limit);
        }
        match &portal.run {
            PortalRun::NotYet => {}
            PortalRun::Finished(tag) => {
                let tag = tag_with_count(tag, 0);
                self.wire.outbox.command_complete(&tag);
                return Ok(());
            }
            PortalRun::Failed => {
                return Err((
                    SqlError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("portal \"{name}\" cannot be run"),
                    ),
                    None,
                ));
            }
        }
        portal.run = PortalRun::Failed;
        let text = portal.text.clone();
        let parameters = portal.parameters.clone();
        let declared_types = portal.declared_types.clone();
        let formats = portal.result_formats.clone();
        let described = portal.described.clone();
        if self.session.transaction_status() == TransactionStatus::Failed
            && !is_transaction_exit(&text)
        {
            return Err((aborted(), None));
        }
        let described = match described {
            Some(described) => Some(described),
            None => self
                .session
                .describe(&text, &declared_types)
                .map_err(|error| (error, Some(text.clone())))?
                .columns
                .map(|columns| describe_columns(&columns, &[], &formats)),
        };
        let mut results: Vec<QueryResult> = Vec::new();
        let wire = RefCell::new(&mut self.wire);
        let mut copy = WireCopy {
            wire: &wire,
            lost: None,
        };
        let outcome = self.session.execute_prepared_with_copy(
            &text,
            &parameters,
            &mut |result| {
                results.push(result);
                true
            },
            &mut copy,
        );
        self.lost = copy.lost;
        outcome.map_err(|error| (error, Some(text.clone())))?;
        self.report_changed_parameters();
        let Some(result) = results.pop() else {
            if let Some(portal) = self.portals.get_mut(name) {
                portal.run = PortalRun::NotYet;
            }
            self.wire.outbox.empty_query_response();
            return Ok(());
        };
        if result.tag == DISCARD_ALL_TAG {
            self.discard_all();
        }
        self.forget_deallocated_statements();
        if let Some(portal) = self.portals.get_mut(name) {
            portal.run = PortalRun::Finished(result.tag.clone());
        }
        for notice in &result.notices {
            send_notice(&mut self.wire, notice);
        }
        match result.columns {
            Some(columns) => {
                let description = described
                    .filter(|described| described.len() == columns.len())
                    .unwrap_or_else(|| describe_columns(&columns, &[], &formats));
                let pending = PendingRows {
                    columns: description,
                    rows: result.rows.into_iter(),
                    tag: result.tag,
                    held_bytes: 0,
                };
                self.send_rows(name, pending, limit)
            }
            None => {
                self.wire.outbox.command_complete(&result.tag);
                Ok(())
            }
        }
    }

    fn send_rows(
        &mut self,
        name: &str,
        mut pending: PendingRows,
        limit: usize,
    ) -> Result<(), (SqlError, Option<String>)> {
        let batch = self.send_row_batch(&mut pending, limit);
        let sent = match batch {
            Ok(RowBatch::Sent(sent)) => sent,
            Ok(RowBatch::ConnectionLost) => {
                self.release_held(pending.held_bytes);
                return Ok(());
            }
            Err(error) => {
                self.release_held(pending.held_bytes);
                return Err(error);
            }
        };
        if pending.rows.as_slice().is_empty() {
            self.release_held(pending.held_bytes);
            self.wire
                .outbox
                .command_complete(&tag_with_count(&pending.tag, sent));
            return Ok(());
        }
        if pending.held_bytes == 0 {
            let bytes = pending
                .rows
                .as_slice()
                .iter()
                .map(|row| eggdb_sql::held_row_bytes(row))
                .fold(0, usize::saturating_add);
            if let Err(error) = self.hold_suspended_rows(bytes) {
                if let Some(portal) = self.portals.get_mut(name) {
                    portal.run = PortalRun::Failed;
                }
                return Err((error, None));
            }
            pending.held_bytes = bytes;
        }
        match self.portals.get_mut(name) {
            Some(portal) => portal.pending = Some(pending),
            None => self.release_held(pending.held_bytes),
        }
        self.wire.outbox.portal_suspended();
        Ok(())
    }

    fn send_row_batch(
        &mut self,
        pending: &mut PendingRows,
        limit: usize,
    ) -> Result<RowBatch, (SqlError, Option<String>)> {
        let mut sent = 0usize;
        let mut released = 0usize;
        let outcome = self.send_rows_counting(pending, limit, &mut sent, &mut released);
        let released = released.min(pending.held_bytes);
        pending.held_bytes -= released;
        self.release_held(released);
        outcome.map(|lost| {
            if lost {
                RowBatch::ConnectionLost
            } else {
                RowBatch::Sent(sent)
            }
        })
    }

    fn send_rows_counting(
        &mut self,
        pending: &mut PendingRows,
        limit: usize,
        sent: &mut usize,
        released: &mut usize,
    ) -> Result<bool, (SqlError, Option<String>)> {
        let zone = self.session.time_zone();
        let encoding = self.session.client_encoding();
        let counting = pending.held_bytes > 0;
        while *sent < limit {
            let Some(row) = pending.rows.next() else {
                break;
            };
            if counting {
                *released = released.saturating_add(eggdb_sql::held_row_bytes(&row));
            }
            let mut values = Vec::with_capacity(row.len());
            for (value, column) in row.iter().zip(&pending.columns) {
                values.push(
                    encode_value_in(value, column.type_oid, column.format, zone, encoding)
                        .map_err(|error| (error, None))?,
                );
            }
            self.wire
                .outbox
                .data_row(&values)
                .map_err(|error| (too_large(error), None))?;
            *sent += 1;
            if self.wire.flush_if_large().is_err() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn hold_suspended_rows(&mut self, bytes: usize) -> Result<(), SqlError> {
        let total = self.held.bytes().saturating_add(bytes);
        if total > MAX_HELD_BYTES {
            return Err(too_many_held(
                "bytes of prepared statements, bound parameters and rows of suspended portals",
                MAX_HELD_BYTES,
            ));
        }
        if !self.held.resize(total) {
            return Err(SqlError::new(
                SqlState::OUT_OF_MEMORY,
                format!(
                    "out of memory: the server's connections already hold their memory budget, so the {bytes} bytes of rows this portal has left cannot be kept until its next Execute"
                ),
            )
            .with_hint(
                "Execute the portal with no row limit so its rows are sent at once, or retry once other sessions have closed their portals.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{character_position, is_transaction_exit, options_parameters};

    #[test]
    fn client_values_are_escaped_onto_one_line() {
        assert_eq!(super::printable("ada"), "ada");
        assert_eq!(
            super::printable("a\nb\r\"c\\\u{1b}[31m\u{85}"),
            "a\\nb\\r\\\"c\\\\\\u{1b}[31m\\u{85}"
        );
        assert_eq!(
            super::printable("x\u{2028}y\u{2029}z\u{202e}"),
            "x\\u{2028}y\\u{2029}z\\u{202e}"
        );
    }

    #[test]
    fn positions_count_characters_from_one() {
        assert_eq!(character_position("SELECT x", 7), 8);
        assert_eq!(character_position("SELECT 'é', x", 13), 13);
        assert_eq!(character_position("é", 1), 1);
        assert_eq!(character_position("abc", 99), 4);
    }

    #[test]
    fn only_commit_and_rollback_leave_a_failed_block() {
        for text in ["COMMIT", "  rollback;", "END", "abort work"] {
            assert!(is_transaction_exit(text), "{text}");
        }
        for text in ["SELECT 1", "BEGIN", "", "commitx"] {
            assert!(!is_transaction_exit(text), "{text}");
        }
    }

    #[test]
    fn suspended_portals_count_the_rows_of_their_last_execute() {
        assert_eq!(super::tag_with_count("SELECT 10", 3), "SELECT 3");
        assert_eq!(super::tag_with_count("INSERT 0 10", 3), "INSERT 0 3");
        assert_eq!(super::tag_with_count("SHOW", 1), "SHOW");
    }

    #[test]
    fn startup_options_carry_settings() {
        assert_eq!(
            options_parameters("-c search_path=app --statement-timeout=5 -cDateStyle=ISO -x y"),
            [
                ("search_path".to_owned(), "app".to_owned()),
                ("statement_timeout".to_owned(), "5".to_owned()),
                ("DateStyle".to_owned(), "ISO".to_owned()),
            ]
        );
        assert_eq!(
            options_parameters("-c application_name=a\\ b"),
            [("application_name".to_owned(), "a b".to_owned())]
        );
    }
}
