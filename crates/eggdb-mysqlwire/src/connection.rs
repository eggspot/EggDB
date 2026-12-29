use crate::auth::{CACHING_SHA2_PASSWORD, MYSQL_NATIVE_PASSWORD, NONCE_BYTES};
use crate::packets::{
    BoundValue, CLIENT_LOCAL_FILES, CLIENT_MULTI_STATEMENTS, CLIENT_PLUGIN_AUTH, CLIENT_SSL,
    ColumnDefinition, Command, ParameterType, Payload, SERVER_CAPABILITIES, STATUS_AUTOCOMMIT,
    STATUS_IN_TRANSACTION, STATUS_MORE_RESULTS, TYPE_BLOB, TYPE_DATE, TYPE_DATETIME, TYPE_DOUBLE,
    TYPE_FLOAT, TYPE_GEOMETRY, TYPE_JSON, TYPE_LONG, TYPE_LONGLONG, TYPE_NEWDECIMAL, TYPE_SHORT,
    TYPE_TIME, TYPE_TIMESTAMP, TYPE_TINY, TYPE_TINY_BLOB, TYPE_VAR_STRING, UTF8MB4_0900_AI_CI,
    column_definition_packet, eof_packet, err_packet, is_ssl_request, ok_packet, parse_command,
    parse_execute, parse_handshake_response, text_bytes,
};
use crate::server::{Shared, take_slot};
use crate::wire::{POLL_INTERVAL, Wire, WireError};
pub(crate) use eggdb_listener::printable;
use eggdb_platform::connection_limits::LoginTicket;
use eggdb_sql::{
    ClientEncoding, DatabaseDirectory, DatabaseSwitch, Dialect, KeyValueStore,
    MYSQL_COMPATIBLE_VERSION, MySqlCharacterSet, OutputColumn, Parameter, QueryResult, Session,
    SqlError, SqlState, SqlType, TransactionStatus, Value,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The largest packet accepted before authentication succeeds.
pub const MAX_AUTHENTICATION_PACKET_BYTES: usize = 16 * 1024;
/// The largest packet accepted from an authenticated client: `@@max_allowed_packet`, 64 MiB.
pub const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
const MAX_PREPARED_STATEMENTS: usize = 4096;
const MAX_PLACEHOLDERS: usize = 65_535;
const MAX_HELD_BYTES: usize = MAX_PACKET_BYTES;

fn fresh_nonce() -> Option<[u8; NONCE_BYTES]> {
    let mut nonce = [0u8; NONCE_BYTES];
    eggdb_platform::secure_random::fill(&mut nonce).ok()?;
    for byte in &mut nonce {
        *byte = *byte % 127 + 1;
    }
    Some(nonce)
}

fn handshake_packet(connection_id: u32, nonce: &[u8; NONCE_BYTES], tls: bool) -> Vec<u8> {
    let capabilities = if tls {
        SERVER_CAPABILITIES | CLIENT_SSL
    } else {
        SERVER_CAPABILITIES
    };
    let mut payload = Payload::new();
    payload
        .u8(10)
        .null_terminated(MYSQL_COMPATIBLE_VERSION.as_bytes())
        .u32(connection_id)
        .bytes(&nonce[..8])
        .u8(0)
        .u16(capabilities as u16)
        .u8(UTF8MB4_0900_AI_CI)
        .u16(STATUS_AUTOCOMMIT)
        .u16((capabilities >> 16) as u16)
        .u8(NONCE_BYTES as u8 + 1)
        .bytes(&[0; 10])
        .null_terminated(&nonce[8..])
        .null_terminated(CACHING_SHA2_PASSWORD.as_bytes());
    payload.0
}

fn send_error(wire: &mut Wire<'_>, code: u16, state: &str, message: &str) {
    wire.send(&err_packet(code, state, message.as_bytes()));
    let _ = wire.flush();
}

fn unbounded_value_error(columns: &[OutputColumn], rows: &[Vec<Value>]) -> Option<SqlError> {
    rows.iter().enumerate().find_map(|(row_at, row)| {
        let (column_at, value) = row
            .iter()
            .enumerate()
            .find(|(_, value)| value.is_unbounded())?;
        let column = columns
            .get(column_at)
            .map_or("?", |column| column.name.as_str());
        let row_number = row_at + 1;
        Some(if value.is_date_or_timestamp() {
            SqlError::new(
                SqlState::INVALID_DATETIME_FORMAT,
                format!(
                    "Incorrect datetime value: '{}' for column '{column}' at row {row_number}",
                    Dialect::PostgreSql.value_text(value).unwrap_or_default()
                ),
            )
            .with_vendor_code(1292)
        } else {
            SqlError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("Out of range value for column '{column}' at row {row_number}"),
            )
            .with_vendor_code(1264)
        })
    })
}

fn send_sql_error(wire: &mut Wire<'_>, error: &SqlError, encoding: Option<ClientEncoding>) {
    let (code, state) = match error.vendor_code() {
        Some(code) => (code, error.state().code().to_owned()),
        None => (1105, "HY000".to_owned()),
    };
    wire.send(&err_packet(
        code,
        &state,
        &text_bytes(error.message(), encoding),
    ));
}

fn refuse(wire: &mut Wire<'_>, code: u16, state: &str, message: &str) {
    send_error(wire, code, state, message);
    wire.close_after_refusal();
}

pub(crate) fn refuse_too_many(wire: &mut Wire<'_>) {
    wire.sequence = 0;
    refuse(wire, 1040, "08004", "Too many connections");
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

fn report_wire_error(wire: &mut Wire<'_>, error: &WireError) {
    match error {
        WireError::TooLarge => refuse(
            wire,
            1153,
            "08S01",
            "Got a packet bigger than 'max_allowed_packet' bytes",
        ),
        WireError::OutOfOrder => refuse(wire, 1156, "08S01", "Got packets out of order"),
        WireError::TimedOut => refuse(wire, 1043, "08S01", "Bad handshake: timed out"),
        WireError::OverBudget => refuse(
            wire,
            1041,
            "HY000",
            "Out of memory: the server's connections already hold their memory budget",
        ),
        WireError::Closed | WireError::Stopping | WireError::Io => {}
    }
}

enum Outcome {
    Accepted,
    Refused,
}

fn switch_plugin(wire: &mut Wire<'_>, plugin: &str) -> Option<([u8; NONCE_BYTES], Vec<u8>)> {
    let Some(switch_nonce) = fresh_nonce() else {
        refuse(wire, 1105, "HY000", "could not generate a random nonce");
        return None;
    };
    let mut switch = Payload::new();
    switch
        .u8(0xFE)
        .null_terminated(plugin.as_bytes())
        .null_terminated(&switch_nonce);
    wire.send(&switch.0);
    if wire.flush().is_err() {
        return None;
    }
    let expected = wire.sequence;
    let answer = match wire.read_payload(expected, MAX_AUTHENTICATION_PACKET_BYTES) {
        Ok(answer) => answer,
        Err(error) => {
            report_wire_error(wire, &error);
            return None;
        }
    };
    Some((switch_nonce, answer))
}

fn authenticate(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    nonce: &[u8; NONCE_BYTES],
    response: &crate::packets::HandshakeResponse,
) -> Outcome {
    let config = shared.config;
    let credentials = if response.user == config.user {
        config.credentials.clone()
    } else {
        shared.unknown_user.clone()
    };
    let named_plugin = if response.capabilities & CLIENT_PLUGIN_AUTH != 0 {
        response.auth_plugin.as_deref()
    } else {
        Some(MYSQL_NATIVE_PASSWORD)
    };
    let (accepted, with_password, fast) = match named_plugin {
        Some(CACHING_SHA2_PASSWORD) => (
            credentials.check_caching_sha2(nonce, &response.auth_response),
            !response.auth_response.is_empty(),
            true,
        ),
        _ if config.fips_only => {
            if response.capabilities & CLIENT_PLUGIN_AUTH == 0 {
                refuse(
                    wire,
                    1045,
                    "28000",
                    "this server runs in FIPS mode: mysql_native_password uses SHA-1, so log in with caching_sha2_password",
                );
                return Outcome::Refused;
            }
            let Some((switch_nonce, answer)) = switch_plugin(wire, CACHING_SHA2_PASSWORD) else {
                return Outcome::Refused;
            };
            (
                credentials.check_caching_sha2(&switch_nonce, &answer),
                !answer.is_empty(),
                true,
            )
        }
        Some(MYSQL_NATIVE_PASSWORD) => (
            credentials.check_native(nonce, &response.auth_response),
            !response.auth_response.is_empty(),
            false,
        ),
        _ => {
            let Some((switch_nonce, answer)) = switch_plugin(wire, MYSQL_NATIVE_PASSWORD) else {
                return Outcome::Refused;
            };
            (
                credentials.check_native(&switch_nonce, &answer),
                !answer.is_empty(),
                false,
            )
        }
    };
    let method = if fast {
        CACHING_SHA2_PASSWORD
    } else {
        MYSQL_NATIVE_PASSWORD
    };
    eggdb_sql::audit_events::record_login(
        &response.user,
        response.database.as_deref().unwrap_or_default(),
        "mysql",
        &wire.peer(),
        method,
        accepted,
    );
    if !accepted {
        (shared.log)(&format!(
            "{}  password authentication failed for user \"{}\"",
            wire.peer(),
            printable(&response.user)
        ));
        sleep_unless_stopped(shared.throttle.delay_after_failure(), shared.stop);
        let using = if with_password { "YES" } else { "NO" };
        refuse(
            wire,
            1045,
            "28000",
            &format!(
                "Access denied for user '{}'@'localhost' (using password: {using})",
                response.user
            ),
        );
        return Outcome::Refused;
    }
    if fast {
        wire.send(&[0x01, 0x03]);
    }
    Outcome::Accepted
}

struct Prepared {
    text: String,
    parameter_count: usize,
    types: Vec<ParameterType>,
    long_data: Vec<Option<Vec<u8>>>,
    long_data_bytes: usize,
    long_data_overflowed: bool,
}

struct Connection<'a, 's, S: KeyValueStore + 's> {
    wire: Wire<'a>,
    shared: &'a Shared<'a>,
    store: &'s S,
    session: Session<'s>,
    user: String,
    database: String,
    connection_id: u32,
    capabilities: u32,
    collation: u8,
    multi_statements: bool,
    statements: HashMap<u32, Prepared>,
    next_statement: u32,
    activity: eggdb_sql::session_activity::ActivityHandle,
}

struct Carried<'a> {
    wire: Wire<'a>,
    user: String,
    capabilities: u32,
    collation: u8,
    multi_statements: bool,
    statements: HashMap<u32, Prepared>,
    next_statement: u32,
}

enum Exit {
    Closed,
    Switch { database: String, reply: bool },
}

fn new_session<'s, S: KeyValueStore + 's>(
    store: &'s S,
    user: &str,
    database: &str,
    connection_id: u32,
    stored_role: bool,
) -> Option<Session<'s>> {
    let mut session = Session::with_dialect(store, Dialect::MySql);
    if stored_role {
        session.identify_role(user, database).ok()?;
    } else {
        session.identify(user, database);
    }
    session.set_connection_id(connection_id);
    session.set_backend_pid(i32::try_from(connection_id).unwrap_or(i32::MAX));
    Some(session)
}

const MYSQL_CLEAR_PASSWORD: &str = "mysql_clear_password";
const PERFORM_FULL_AUTHENTICATION: [u8; 2] = [0x01, 0x04];

fn failed_sign_in_delay<D: DatabaseDirectory>(
    directory: &D,
    database: &str,
) -> std::time::Duration {
    directory
        .matching_name(database)
        .and_then(|name| directory.attach(&name))
        .and_then(|attached| {
            attached
                .begin_read()
                .ok()
                .map(|reader| eggdb_sql::failed_sign_in_delay(&reader))
        })
        .unwrap_or_default()
}

fn stored_role_verifier<D: DatabaseDirectory>(
    directory: &D,
    database: &str,
    user: &str,
) -> Option<eggdb_auth::scram::ScramVerifier> {
    let name = directory.matching_name(database)?;
    let attached = directory.attach(&name)?;
    let reader = attached.begin_read().ok()?;
    let text = eggdb_sql::login_verifier(&reader, user).ok()??;
    eggdb_auth::scram::ScramVerifier::from_stored(&text)
}

fn note_sign_in<D: DatabaseDirectory>(directory: &D, database: &str, user: &str, succeeded: bool) {
    let attached = directory
        .matching_name(database)
        .and_then(|name| directory.attach(&name));
    if let Some(attached) = attached {
        eggdb_sql::note_sign_in(&attached, user, succeeded);
    }
}

fn may_log_in<D: DatabaseDirectory>(directory: &D, database: &str, user: &str) -> bool {
    directory
        .matching_name(database)
        .and_then(|name| directory.attach(&name))
        .and_then(|attached| {
            let reader = attached.begin_read().ok()?;
            eggdb_sql::stored_role(&reader, user).ok().flatten()
        })
        .is_some_and(|role| role.login)
}

fn authenticate_by_rule<D: DatabaseDirectory>(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    response: &crate::packets::HandshakeResponse,
    directory: &D,
    database: &str,
) -> Outcome {
    let attached = directory
        .matching_name(database)
        .and_then(|name| directory.attach(&name));
    let reader = attached
        .as_ref()
        .and_then(|attached| attached.begin_read().ok());
    let mut refused = None;
    let mut maps_to_user = None;
    let method = match (&shared.config.auth_rules, &reader) {
        (Some(rules), Some(reader)) => {
            let choice = eggdb_sql::sign_in_rules::choice(
                rules,
                reader,
                &response.user,
                database,
                wire.peer_ip(),
                wire.tls().is_some(),
            );
            refused = choice.certificate_refused(rules, reader, wire.tls(), &response.user);
            maps_to_user = wire.outside_name(&choice.method).map(|outside| {
                outside.is_ok_and(|outside| choice.allows(rules, reader, &outside, &response.user))
            });
            choice.method
        }
        (Some(rules), None) => rules
            .method_for_connection(&response.user, Some(database), wire.peer_ip())
            .clone(),
        (None, _) => eggdb_auth::AuthMethod::ScramSha256,
    };
    drop(reader);
    let deny = |wire: &mut Wire<'_>, why: &str| {
        (shared.log)(&format!(
            "{}  login refused for user \"{}\": {why}",
            wire.peer(),
            printable(&response.user)
        ));
        eggdb_sql::audit_events::record_login(
            &response.user,
            database,
            "mysql",
            &wire.peer(),
            "rule",
            false,
        );
        refuse(
            wire,
            1045,
            "28000",
            &format!("Access denied for user '{}'@'localhost'", response.user),
        );
        Outcome::Refused
    };
    if let Some(why) = refused {
        return deny(wire, why);
    }
    if maps_to_user == Some(false) {
        return deny(
            wire,
            "the operating system names another user for the client",
        );
    }
    match &method {
        eggdb_auth::AuthMethod::ScramSha256 | eggdb_auth::AuthMethod::Password => {
            shared
                .throttle
                .wait_at_least(failed_sign_in_delay(directory, database));
            let verifier = stored_role_verifier(directory, database, &response.user);
            let outcome = authenticate_stored_role(wire, shared, response, verifier.as_ref(), None);
            note_sign_in(
                directory,
                database,
                &response.user,
                matches!(outcome, Outcome::Accepted),
            );
            outcome
        }
        eggdb_auth::AuthMethod::Reject => deny(wire, "the rule file rejects the user"),
        eggdb_auth::AuthMethod::Gss(_) => deny(
            wire,
            "Kerberos (gss) logins go through the PostgreSQL protocol",
        ),
        eggdb_auth::AuthMethod::PasswordTotp => deny(
            wire,
            "password+totp logins go through the PostgreSQL protocol",
        ),
        eggdb_auth::AuthMethod::OAuthBearer { .. } => deny(
            wire,
            "oauth needs OAUTHBEARER, which MySQL clients do not have",
        ),
        eggdb_auth::AuthMethod::Certificate
        | eggdb_auth::AuthMethod::Trust
        | eggdb_auth::AuthMethod::Peer
        | eggdb_auth::AuthMethod::Ident => {
            if !may_log_in(directory, database, &response.user) {
                return deny(wire, "no stored role with LOGIN has this name");
            }
            eggdb_sql::audit_events::record_login(
                &response.user,
                database,
                "mysql",
                &wire.peer(),
                method.name(),
                true,
            );
            Outcome::Accepted
        }
        external => {
            let api_key_ok = |key: &str| {
                directory
                    .matching_name(database)
                    .and_then(|name| directory.attach(&name))
                    .is_some_and(|attached| {
                        eggdb_sql::api_keys::check_api_key(&attached, &response.user, key)
                    })
            };
            let check = |password: &[u8]| {
                std::str::from_utf8(password).is_ok_and(|secret| {
                    external
                        .check_secret(&response.user, secret, &api_key_ok)
                        .is_ok()
                }) && may_log_in(directory, database, &response.user)
            };
            authenticate_stored_role(wire, shared, response, None, Some(&check))
        }
    }
}

fn authenticate_stored_role(
    wire: &mut Wire<'_>,
    shared: &Shared<'_>,
    response: &crate::packets::HandshakeResponse,
    verifier: Option<&eggdb_auth::scram::ScramVerifier>,
    external: Option<&dyn Fn(&[u8]) -> bool>,
) -> Outcome {
    if wire.tls().is_none() && !wire.is_local() && !wire.peer_is_loopback() {
        refuse(
            wire,
            1045,
            "28000",
            "a stored role sends its password to the server, which needs TLS (--ssl-mode=REQUIRED)",
        );
        return Outcome::Refused;
    }
    let caching = response.capabilities & CLIENT_PLUGIN_AUTH != 0
        && response.auth_plugin.as_deref() == Some(CACHING_SHA2_PASSWORD);
    if caching {
        wire.send(&PERFORM_FULL_AUTHENTICATION);
    } else {
        let mut switch = Payload::new();
        switch
            .u8(0xFE)
            .null_terminated(MYSQL_CLEAR_PASSWORD.as_bytes());
        wire.send(&switch.0);
    }
    if wire.flush().is_err() {
        return Outcome::Refused;
    }
    let expected = wire.sequence;
    let answer = match wire.read_payload(expected, MAX_AUTHENTICATION_PACKET_BYTES) {
        Ok(answer) => answer,
        Err(error) => {
            report_wire_error(wire, &error);
            return Outcome::Refused;
        }
    };
    let password = answer.strip_suffix(&[0]).unwrap_or(&answer);
    let accepted = match external {
        Some(check) => check(password),
        None => verifier.is_some_and(|verifier| verifier.matches_password(password)),
    };
    eggdb_sql::audit_events::record_login(
        &response.user,
        response.database.as_deref().unwrap_or_default(),
        "mysql",
        &wire.peer(),
        if caching {
            CACHING_SHA2_PASSWORD
        } else {
            MYSQL_CLEAR_PASSWORD
        },
        accepted,
    );
    if !accepted {
        (shared.log)(&format!(
            "{}  password authentication failed for stored role \"{}\"",
            wire.peer(),
            printable(&response.user)
        ));
        sleep_unless_stopped(shared.throttle.delay_after_failure(), shared.stop);
        refuse(
            wire,
            1045,
            "28000",
            &format!(
                "Access denied for user '{}'@'localhost' (using password: YES)",
                response.user
            ),
        );
        return Outcome::Refused;
    }
    Outcome::Accepted
}

pub(crate) fn serve_connection<'a, D: DatabaseDirectory>(
    mut wire: Wire<'a>,
    shared: &'a Shared<'a>,
    directory: &D,
    connection_id: u32,
    login: LoginTicket<'a>,
) {
    wire.login = Some(login);
    let Some(nonce) = fresh_nonce() else {
        refuse(
            &mut wire,
            1105,
            "HY000",
            "could not generate a random nonce",
        );
        return;
    };
    wire.sequence = 0;
    let tls_config = shared.config.tls.as_deref().filter(|_| !wire.is_local());
    wire.send(&handshake_packet(
        connection_id,
        &nonce,
        tls_config.is_some(),
    ));
    if wire.flush().is_err() {
        return;
    }
    let mut body = match wire.read_payload(1, MAX_AUTHENTICATION_PACKET_BYTES) {
        Ok(body) => body,
        Err(error) => {
            report_wire_error(&mut wire, &error);
            return;
        }
    };
    if is_ssl_request(&body) {
        let Some(config) = tls_config else {
            refuse(
                &mut wire,
                1043,
                "08S01",
                "Bad handshake: the client asked for TLS, which this server is not set up for",
            );
            return;
        };
        if let Err(error) = wire.start_tls(config) {
            (shared.log)(&format!("{}  TLS handshake failed: {error}", wire.peer()));
            return;
        }
        body = match wire.read_payload(2, MAX_AUTHENTICATION_PACKET_BYTES) {
            Ok(body) => body,
            Err(error) => {
                report_wire_error(&mut wire, &error);
                return;
            }
        };
    }
    if wire.tls().is_none() && !wire.peer_is_loopback() {
        refuse(
            &mut wire,
            3159,
            "HY000",
            "Connections using insecure transport are prohibited: EggDB accepts connections from other machines only over TLS (--ssl-mode=REQUIRED)",
        );
        return;
    }
    let response = match parse_handshake_response(&body) {
        Ok(response) => response,
        Err(error) => {
            refuse(&mut wire, 1043, "08S01", &format!("Bad handshake: {error}"));
            return;
        }
    };
    let outcome = if response.user == shared.config.user {
        authenticate(&mut wire, shared, &nonce, &response)
    } else {
        let wanted = response
            .database
            .as_deref()
            .filter(|database| !database.is_empty())
            .unwrap_or(&shared.config.database);
        let wanted = wanted.to_owned();
        authenticate_by_rule(&mut wire, shared, &response, directory, &wanted)
    };
    if let Outcome::Refused = outcome {
        return;
    }
    let requested = response
        .database
        .clone()
        .filter(|database| !database.is_empty())
        .unwrap_or_else(|| shared.config.database.clone());
    let attached = directory
        .matching_name(&requested)
        .and_then(|database| Some((directory.attach(&database)?, database)));
    let Some((attached, database)) = attached else {
        (shared.log)(&format!(
            "{}  unknown database \"{}\"",
            wire.peer(),
            printable(&requested)
        ));
        refuse(
            &mut wire,
            1049,
            "42000",
            &format!("Unknown database '{requested}'"),
        );
        return;
    };
    let Some(_connection) = take_slot(&shared.connections, shared.config.max_connections) else {
        (shared.log)(&format!(
            "{}  connection refused: {} connections are open (--max-connections)",
            wire.peer(),
            shared.config.max_connections
        ));
        refuse(&mut wire, 1040, "08004", "Too many connections");
        return;
    };
    wire.login = None;
    wire.deadline = None;
    wire.budget = Some(&*shared.config.memory_budget);
    let capabilities = response.capabilities & SERVER_CAPABILITIES;
    let carried = Carried {
        wire,
        user: response.user,
        capabilities,
        collation: response.collation,
        multi_statements: capabilities & CLIENT_MULTI_STATEMENTS != 0,
        statements: HashMap::new(),
        next_statement: 1,
    };
    serve_databases(
        shared,
        directory,
        connection_id,
        carried,
        attached,
        database,
    );
}

struct Switched<'a, A> {
    carried: Carried<'a>,
    attached: A,
    switch: DatabaseSwitch,
    database: String,
    reply: bool,
}

fn serve_databases<'a, 'd, D: DatabaseDirectory>(
    shared: &'a Shared<'a>,
    directory: &'d D,
    connection_id: u32,
    carried: Carried<'a>,
    attached: D::Attached<'d>,
    database: String,
) {
    let mut next = serve_database(
        shared,
        directory,
        connection_id,
        carried,
        &attached,
        database,
        None,
    );
    while let Some(switched) = next {
        let Switched {
            carried,
            attached,
            switch,
            database,
            reply,
        } = switched;
        next = serve_database(
            shared,
            directory,
            connection_id,
            carried,
            &attached,
            database,
            Some((switch, reply)),
        );
    }
}

fn serve_database<'a, 'd, D: DatabaseDirectory>(
    shared: &'a Shared<'a>,
    directory: &'d D,
    connection_id: u32,
    carried: Carried<'a>,
    attached: &D::Attached<'d>,
    database: String,
    switched: Option<(DatabaseSwitch, bool)>,
) -> Option<Switched<'a, D::Attached<'d>>> {
    let mut carried = carried;
    let (session, answer_with_ok) = match switched {
        Some((switch, reply)) => (switch.into_session(attached), reply),
        None => {
            let stored_role = carried.user != shared.config.user;
            let Some(mut session) = new_session(
                attached,
                &carried.user,
                &database,
                connection_id,
                stored_role,
            ) else {
                refuse(
                    &mut carried.wire,
                    1045,
                    "28000",
                    &format!(
                        "Access denied for user '{}': the role may not log in to this database",
                        carried.user
                    ),
                );
                return None;
            };
            session.set_mysql_character_set(MySqlCharacterSet::of_collation(carried.collation));
            (session, true)
        }
    };
    let peer = carried.wire.peer();
    let cancel = session.cancel_signal();
    let activity = eggdb_sql::session_activity::register(eggdb_sql::session_activity::Connected {
        pid: i32::try_from(connection_id).unwrap_or(i32::MAX),
        protocol: "mysql",
        user: &carried.user,
        database: &database,
        client: &peer,
        application: "",
        cancel: Some(&cancel),
    });
    activity.secured(carried.wire.tls());
    let mut connection = Connection {
        activity,
        wire: carried.wire,
        shared,
        store: attached,
        session,
        user: carried.user,
        database,
        connection_id,
        capabilities: carried.capabilities,
        collation: carried.collation,
        multi_statements: carried.multi_statements,
        statements: carried.statements,
        next_statement: carried.next_statement,
    };
    connection.session.set_served_databases(directory);
    if answer_with_ok && !connection.ok(0, 0, 0) {
        let _ = connection.session.close();
        return None;
    }
    let (target, reply, (next_attached, switch)) = loop {
        let (target, reply) = match connection.run() {
            Exit::Closed => {
                let _ = connection.session.close();
                return None;
            }
            Exit::Switch { database, reply } => (database, reply),
        };
        match switch_to(directory, &connection.session, &target) {
            Ok(switched) => break (target, reply, switched),
            Err(error) if reply => {
                if connection.sql_error(&error) {
                    continue;
                }
                let _ = connection.session.close();
                return None;
            }
            Err(error) => {
                (shared.log)(&format!(
                    "{}  switching to database \"{}\" failed: {}",
                    connection.wire.peer(),
                    printable(&target),
                    error.message()
                ));
                let _ = connection.session.close();
                return None;
            }
        }
    };
    let Connection {
        wire,
        session,
        user,
        capabilities,
        collation,
        multi_statements,
        statements,
        next_statement,
        ..
    } = connection;
    let _ = session.close();
    Some(Switched {
        carried: Carried {
            wire,
            user,
            capabilities,
            collation,
            multi_statements,
            statements,
            next_statement,
        },
        attached: next_attached,
        switch,
        database: target,
        reply,
    })
}

fn switch_to<'d, D: DatabaseDirectory>(
    directory: &'d D,
    session: &Session<'_>,
    database: &str,
) -> Result<(D::Attached<'d>, DatabaseSwitch), SqlError> {
    let Some(attached) = directory.attach(database) else {
        return Err(SqlError::new(
            SqlState::INVALID_CATALOG_NAME,
            format!("Unknown database '{database}'"),
        )
        .with_vendor_code(1049));
    };
    let switch = session.switch_to(&attached, database)?;
    Ok((attached, switch))
}

fn affected_rows(tag: &str) -> u64 {
    match tag.split_whitespace().next() {
        Some("INSERT" | "UPDATE" | "DELETE") => tag
            .rsplit(' ')
            .next()
            .and_then(|count| count.parse().ok())
            .unwrap_or(0),
        _ => 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueClass {
    Integer,
    Float,
    Decimal,
    Boolean,
    Text,
    Date,
    DateTime,
    Timestamp,
    Json,
    Time,
    Bytes,
}

fn class_of_type(sql_type: SqlType) -> ValueClass {
    match sql_type {
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => ValueClass::Integer,
        SqlType::Real | SqlType::Double => ValueClass::Float,
        SqlType::Numeric(_) => ValueClass::Decimal,
        SqlType::Boolean => ValueClass::Boolean,
        SqlType::Text
        | SqlType::Varchar(_)
        | SqlType::Bpchar(_)
        | SqlType::TimeTz(_)
        | SqlType::Interval { .. }
        | SqlType::Uuid
        | SqlType::Array(_)
        | SqlType::Catalog(_)
        | SqlType::Defined(_)
        | SqlType::Dynamic(_) => ValueClass::Text,
        SqlType::Time(_) => ValueClass::Time,
        SqlType::Bytea => ValueClass::Bytes,
        SqlType::Date => ValueClass::Date,
        SqlType::Timestamp(_) => ValueClass::DateTime,
        SqlType::TimestampTz(_) => ValueClass::Timestamp,
        SqlType::Json | SqlType::Jsonb => ValueClass::Json,
    }
}

fn temporal_length(precision: Option<u8>) -> u32 {
    match precision {
        Some(digits @ 1..=6) => 20 + u32::from(digits),
        _ => 19,
    }
}

fn wire_columns(columns: &[OutputColumn], rows: &[Vec<Value>]) -> Vec<ColumnDefinition> {
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let mut values = rows.iter().filter_map(|row| row.get(index));
            let declared = column
                .sql_type
                .or_else(|| values.clone().find_map(Value::sql_type));
            let consistent = declared.is_some_and(|declared| {
                let class = class_of_type(declared);
                values.all(|value| {
                    value
                        .sql_type()
                        .is_none_or(|found| class_of_type(found) == class)
                })
            });
            let sql_type = if consistent { declared } else { None };
            column_for(&column.name, sql_type, rows, index)
        })
        .collect()
}

fn column_for(
    name: &str,
    sql_type: Option<SqlType>,
    rows: &[Vec<Value>],
    index: usize,
) -> ColumnDefinition {
    let (kind, length, decimals) = match sql_type {
        Some(SqlType::Boolean) => (TYPE_TINY, 1, 0),
        Some(SqlType::Real) => (TYPE_FLOAT, 12, 31),
        Some(SqlType::Double) => (TYPE_DOUBLE, 22, 31),
        Some(integer @ (SqlType::SmallInt | SqlType::Integer | SqlType::BigInt)) => {
            let widest = rows
                .iter()
                .filter_map(|row| row.get(index).and_then(Value::as_integer))
                .fold(integer, |widest, value| {
                    if i32::try_from(value).is_err() {
                        SqlType::BigInt
                    } else if i16::try_from(value).is_err() && widest == SqlType::SmallInt {
                        SqlType::Integer
                    } else {
                        widest
                    }
                });
            match widest {
                SqlType::SmallInt => (TYPE_SHORT, 6, 0),
                SqlType::Integer => (TYPE_LONG, 11, 0),
                _ => (TYPE_LONGLONG, 20, 0),
            }
        }
        Some(SqlType::Varchar(Some(length))) => (TYPE_VAR_STRING, length.saturating_mul(4), 0),
        Some(SqlType::Numeric(modifier)) => {
            let (precision, scale) = modifier.map_or((65, 30), |modifier| {
                (
                    u32::from(modifier.precision),
                    u8::try_from(modifier.scale.max(0)).unwrap_or(30),
                )
            });
            (TYPE_NEWDECIMAL, precision + 2, scale)
        }
        Some(SqlType::Date) => (TYPE_DATE, 10, 0),
        Some(SqlType::Timestamp(precision)) => (
            TYPE_DATETIME,
            temporal_length(precision),
            precision.unwrap_or(0),
        ),
        Some(SqlType::TimestampTz(precision)) => (
            TYPE_TIMESTAMP,
            temporal_length(precision),
            precision.unwrap_or(0),
        ),
        Some(SqlType::Json | SqlType::Jsonb) => (TYPE_JSON, u32::MAX, 0),
        Some(SqlType::Time(precision)) => (
            TYPE_TIME,
            temporal_length(precision) - 9,
            precision.unwrap_or(0),
        ),
        Some(SqlType::Bytea) => (TYPE_BLOB, 65_535, 0),
        Some(SqlType::Defined(defined)) if defined.oid == eggdb_sql::DefinedType::GEOMETRY.oid => {
            (TYPE_GEOMETRY, u32::MAX, 0)
        }
        _ => (TYPE_VAR_STRING, 262_140, 0),
    };
    ColumnDefinition {
        name: name.to_owned(),
        kind,
        length,
        decimals,
    }
}

fn binary_row(
    columns: &[ColumnDefinition],
    row: &[Value],
    encoding: Option<ClientEncoding>,
) -> Result<Vec<u8>, SqlError> {
    let mut bitmap = vec![0u8; (columns.len() + 9) / 8];
    let mut values = Payload::new();
    for (index, column) in columns.iter().enumerate() {
        let value = row.get(index).unwrap_or(&Value::Null);
        if value.is_null() {
            let bit = index + 2;
            bitmap[bit / 8] |= 1 << (bit % 8);
            continue;
        }
        match column.kind {
            TYPE_TINY => {
                let number = match value {
                    Value::Boolean(flag) => i64::from(*flag),
                    other => other.as_integer().unwrap_or(0),
                };
                values.u8(number as u8);
            }
            TYPE_SHORT => {
                values.u16(value.as_integer().unwrap_or(0) as i16 as u16);
            }
            TYPE_LONG => {
                values.u32(value.as_integer().unwrap_or(0) as i32 as u32);
            }
            TYPE_LONGLONG => {
                values.bytes(&value.as_integer().unwrap_or(0).to_le_bytes());
            }
            TYPE_FLOAT => {
                let number = match value {
                    Value::Real(number) => *number,
                    other => other.as_float().unwrap_or(0.0) as f32,
                };
                values.bytes(&number.to_le_bytes());
            }
            TYPE_DOUBLE => {
                values.bytes(&value.as_float().unwrap_or(0.0).to_le_bytes());
            }
            TYPE_DATE | TYPE_DATETIME | TYPE_TIMESTAMP => {
                let text = Dialect::MySql.value_text(value).unwrap_or_default();
                values.bytes(&packed_temporal(&text)?);
            }
            TYPE_TIME => match value {
                Value::Time(micros) => {
                    values.bytes(&packed_time(*micros));
                }
                other => {
                    let text = Dialect::MySql.value_text(other).unwrap_or_default();
                    values.length_encoded_bytes(&text_bytes(&text, encoding));
                }
            },
            _ => match value {
                Value::Bytea(bytes) => {
                    values.length_encoded_bytes(bytes);
                }
                other if eggdb_sql::mysql_geometry_bytes(other).is_some() => {
                    values.length_encoded_bytes(
                        &eggdb_sql::mysql_geometry_bytes(other).unwrap_or_default(),
                    );
                }
                other => {
                    let text = Dialect::MySql.value_text(other).unwrap_or_default();
                    values.length_encoded_bytes(&text_bytes(&text, encoding));
                }
            },
        }
    }
    let mut payload = Payload::new();
    payload.u8(0x00).bytes(&bitmap).bytes(&values.0);
    Ok(payload.0)
}

fn packed_temporal(text: &str) -> Result<Vec<u8>, SqlError> {
    let in_mysql_range = text.len() >= 10
        && text.as_bytes()[4] == b'-'
        && !text.ends_with(" BC")
        && text
            .get(..4)
            .is_some_and(|year| year.bytes().all(|byte| byte.is_ascii_digit()));
    if !in_mysql_range {
        return Err(SqlError::new(
            eggdb_sql::SqlState::INVALID_DATETIME_FORMAT,
            format!("Incorrect datetime value: '{text}'"),
        )
        .with_vendor_code(1292));
    }
    let number = |range: std::ops::Range<usize>| -> u32 {
        text.get(range)
            .and_then(|digits| digits.parse().ok())
            .unwrap_or(0)
    };
    let year = number(0..4) as u16;
    let (month, day) = (number(5..7) as u8, number(8..10) as u8);
    let (hour, minute, second) = (
        number(11..13) as u8,
        number(14..16) as u8,
        number(17..19) as u8,
    );
    let fraction = text.get(20..).unwrap_or("");
    let micros = if fraction.is_empty() {
        0
    } else {
        let padded = format!("{fraction:0<6}");
        padded
            .get(..6)
            .and_then(|digits| digits.parse().ok())
            .unwrap_or(0u32)
    };
    let mut out = vec![0u8];
    if (year, month, day) != (0, 0, 0) || hour != 0 || minute != 0 || second != 0 || micros != 0 {
        out.extend_from_slice(&year.to_le_bytes());
        out.push(month);
        out.push(day);
    }
    if hour != 0 || minute != 0 || second != 0 || micros != 0 {
        out.extend_from_slice(&[hour, minute, second]);
    }
    if micros != 0 {
        out.extend_from_slice(&micros.to_le_bytes());
    }
    out[0] = (out.len() - 1) as u8;
    Ok(out)
}

fn packed_time(micros: i64) -> Vec<u8> {
    const MICROS_PER_SECOND: u64 = 1_000_000;
    let negative = micros < 0;
    let magnitude = micros.unsigned_abs();
    let seconds = magnitude / MICROS_PER_SECOND;
    let fraction = (magnitude % MICROS_PER_SECOND) as u32;
    let days = (seconds / 86_400) as u32;
    let (hour, minute, second) = (
        (seconds / 3600 % 24) as u8,
        (seconds / 60 % 60) as u8,
        (seconds % 60) as u8,
    );
    if micros == 0 {
        return vec![0];
    }
    let mut out = vec![0u8, u8::from(negative)];
    out.extend_from_slice(&days.to_le_bytes());
    out.extend_from_slice(&[hour, minute, second]);
    if fraction != 0 {
        out.extend_from_slice(&fraction.to_le_bytes());
    }
    out[0] = (out.len() - 1) as u8;
    out
}

fn text_row(row: &[Value], encoding: Option<ClientEncoding>) -> Vec<u8> {
    let mut payload = Payload::new();
    for value in row {
        if let Value::Bytea(bytes) = value {
            payload.length_encoded_bytes(bytes);
            continue;
        }
        if let Some(bytes) = eggdb_sql::mysql_geometry_bytes(value) {
            payload.length_encoded_bytes(&bytes);
            continue;
        }
        match Dialect::MySql.value_text(value) {
            Some(text) => {
                payload.length_encoded_bytes(&text_bytes(&text, encoding));
            }
            None => {
                payload.u8(0xFB);
            }
        }
    }
    payload.0
}

fn is_binary_type(kind: u8) -> bool {
    (TYPE_TINY_BLOB..=TYPE_BLOB).contains(&kind)
}

fn parameter_of(
    value: BoundValue,
    kind: Option<u8>,
    encoding: Option<ClientEncoding>,
) -> Result<Parameter, SqlError> {
    let binary = kind.is_some_and(is_binary_type);
    let value = match (value, encoding) {
        (BoundValue::Bytes(bytes), Some(encoding)) if !binary => match encoding.decode(&bytes) {
            Ok(text) => BoundValue::Bytes(text.into_bytes()),
            Err(_) => {
                return Ok(Parameter {
                    declared_type: Some(SqlType::Bytea),
                    value: Some(hex_text(&bytes)),
                });
            }
        },
        (value, _) => value,
    };
    let (declared_type, value) = match value {
        BoundValue::Bytes(bytes) if binary => (Some(SqlType::Bytea), Some(hex_text(&bytes))),
        BoundValue::Null => (None, None),
        BoundValue::Integer(number) => (Some(SqlType::BigInt), Some(number.to_string())),
        BoundValue::Unsigned(number) => (None, Some(number.to_string())),
        BoundValue::Float(number) => (Some(SqlType::Double), Some(float_text(number))),
        BoundValue::Bytes(bytes) if std::str::from_utf8(&bytes).is_err() => {
            (Some(SqlType::Bytea), Some(hex_text(&bytes)))
        }
        BoundValue::Bytes(bytes) => (
            None,
            Some(String::from_utf8(bytes).map_err(|_| {
                SqlError::new(
                    eggdb_sql::SqlState::MYSQL_GENERAL,
                    "Incorrect string value: a parameter is not UTF-8",
                )
                .with_vendor_code(1366)
            })?),
        ),
    };
    Ok(Parameter {
        declared_type,
        value,
    })
}

fn hex_text(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("\\x");
    for &byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0F)]));
    }
    out
}

fn float_text(number: f64) -> String {
    if number.is_nan() {
        "NaN".into()
    } else if number.is_infinite() {
        if number > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .into()
    } else {
        format!("{number:?}")
    }
}

enum Encoding {
    Text,
    Binary,
}

impl<'a, 's, S: KeyValueStore + 's> Connection<'a, 's, S> {
    fn client_encoding(&self) -> Option<ClientEncoding> {
        self.session
            .mysql_client_character_set()
            .and_then(MySqlCharacterSet::encoding)
    }

    fn results_character_set(&self) -> &'static MySqlCharacterSet {
        self.session
            .mysql_results_character_set()
            .unwrap_or_else(|| MySqlCharacterSet::of_collation(UTF8MB4_0900_AI_CI))
    }

    fn status(&self) -> u16 {
        let mut status = 0;
        if self.session.autocommit() {
            status |= STATUS_AUTOCOMMIT;
        }
        if self.session.transaction_status() != TransactionStatus::Idle {
            status |= STATUS_IN_TRANSACTION;
        }
        status
    }

    fn run(&mut self) -> Exit {
        loop {
            self.wire.release_payload_reservation();
            self.wire.deadline = self
                .shared
                .config
                .idle_timeout
                .and_then(|timeout| Instant::now().checked_add(timeout));
            let read = self.wire.read_payload(0, MAX_PACKET_BYTES);
            self.wire.deadline = None;
            let body = match read {
                Ok(body) => body,
                Err(WireError::TimedOut) => {
                    (self.shared.log)(&format!(
                        "{}  disconnected after the idle timeout",
                        self.wire.peer()
                    ));
                    self.wire.sequence = 0;
                    refuse(
                        &mut self.wire,
                        4031,
                        "HY000",
                        "The client was disconnected by the server because of inactivity.",
                    );
                    return Exit::Closed;
                }
                Err(WireError::Stopping) => {
                    self.shared
                        .ended_by_stop
                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    self.wire.sequence = 1;
                    refuse(&mut self.wire, 1053, "08S01", "Server shutdown in progress");
                    return Exit::Closed;
                }
                Err(error) => {
                    report_wire_error(&mut self.wire, &error);
                    return Exit::Closed;
                }
            };
            let command = match parse_command(&body, self.client_encoding()) {
                Ok(command) => command,
                Err(_) => {
                    send_error(
                        &mut self.wire,
                        1835,
                        "HY000",
                        "Malformed communication packet.",
                    );
                    continue;
                }
            };
            drop(body);
            let keep_going = match command {
                Command::Quit => false,
                Command::Ping => self.ok(0, 0, 0),
                Command::InitDb(database) => match self.init_db(&database) {
                    Some(exit) => return exit,
                    None => true,
                },
                Command::Query(text) => self.query(&text),
                Command::FieldList(table) => self.field_list(&table),
                Command::Prepare(text) => self.prepare(text),
                Command::Execute { statement, body } => self.execute(statement, &body),
                Command::SendLongData {
                    statement,
                    parameter,
                    data,
                } => {
                    self.long_data(statement, parameter, &data);
                    true
                }
                Command::Close(statement) => {
                    self.statements.remove(&statement);
                    true
                }
                Command::Reset(statement) => match self.statements.get_mut(&statement) {
                    Some(prepared) => {
                        prepared.long_data.iter_mut().for_each(|data| *data = None);
                        prepared.long_data_bytes = 0;
                        prepared.long_data_overflowed = false;
                        self.ok(0, 0, 0)
                    }
                    None => self.unknown_statement(statement, "mysqld_stmt_reset"),
                },
                Command::SetOption(option) => match option {
                    0 | 1 => {
                        self.multi_statements = option == 0;
                        let status = self.status();
                        self.wire.send(&eof_packet(0, status));
                        self.wire.flush().is_ok()
                    }
                    _ => self.error(1047, "08S01", "Unknown command"),
                },
                Command::ResetConnection => {
                    let stored_role = self.user != self.shared.config.user;
                    let Some(mut fresh) = new_session(
                        self.store,
                        &self.user,
                        &self.database,
                        self.connection_id,
                        stored_role,
                    ) else {
                        return self.error(1045, "28000", "the role may no longer log in");
                    };
                    fresh.set_mysql_character_set(MySqlCharacterSet::of_collation(self.collation));
                    if let Some(served) = self.session.served_databases() {
                        fresh.set_served_databases(served);
                    }
                    let old = std::mem::replace(&mut self.session, fresh);
                    let _ = old.close();
                    self.statements.clear();
                    self.multi_statements = self.capabilities & CLIENT_MULTI_STATEMENTS != 0;
                    self.ok(0, 0, 0)
                }
                Command::Other(_) => self.error(1047, "08S01", "Unknown command"),
            };
            if !keep_going {
                return Exit::Closed;
            }
            if let Some(database) = self.session.take_database_switch() {
                return Exit::Switch {
                    database,
                    reply: false,
                };
            }
        }
    }

    fn ok(&mut self, affected: u64, last_insert_id: u64, warnings: u16) -> bool {
        let status = self.status();
        self.wire
            .send(&ok_packet(affected, last_insert_id, status, warnings));
        self.wire.flush().is_ok()
    }

    fn error(&mut self, code: u16, state: &str, message: &str) -> bool {
        let message = text_bytes(message, self.results_character_set().encoding());
        self.wire.send(&err_packet(code, state, &message));
        self.wire.flush().is_ok()
    }

    fn sql_error(&mut self, error: &SqlError) -> bool {
        let encoding = self.results_character_set().encoding();
        send_sql_error(&mut self.wire, error, encoding);
        self.wire.flush().is_ok()
    }

    fn query_was_empty(&mut self) -> bool {
        self.error(1065, "42000", "Query was empty")
    }

    fn too_many_placeholders(&mut self) -> bool {
        self.error(
            1390,
            "HY000",
            "Prepared statement contains too many placeholders",
        )
    }

    fn unknown_statement(&mut self, statement: u32, command: &str) -> bool {
        self.error(
            1243,
            "HY000",
            &format!("Unknown prepared statement handler ({statement}) given to {command}"),
        )
    }

    fn init_db(&mut self, database: &str) -> Option<Exit> {
        let used = self.session.use_database(database);
        if let Some(target) = self.session.take_database_switch() {
            return Some(Exit::Switch {
                database: target,
                reply: true,
            });
        }
        let answered = match used {
            Ok(Some(_)) => self.ok(0, 0, 0),
            Ok(None) => self.error(1049, "42000", &format!("Unknown database '{database}'")),
            Err(error) => self.sql_error(&error),
        };
        (!answered).then_some(Exit::Closed)
    }

    fn field_list(&mut self, table: &str) -> bool {
        let tables = match self.session.tables() {
            Ok(tables) => tables,
            Err(error) => return self.sql_error(&error),
        };
        let wanted = table.to_lowercase();
        let Some(schema) = tables.into_iter().find(|schema| schema.name == wanted) else {
            let database = self.database.clone();
            return self.error(
                1146,
                "42S02",
                &format!("Table '{database}.{table}' doesn't exist"),
            );
        };
        let database = self.database.clone();
        let character_set = self.results_character_set();
        for column in &schema.columns {
            let definition = column_for(&column.name, Some(column.sql_type), &[], 0);
            let mut packet = column_definition_packet(&definition, &database, character_set);
            packet.push(0xFB);
            self.wire.send(&packet);
        }
        let status = self.status();
        self.wire.send(&eof_packet(0, status));
        self.wire.flush().is_ok()
    }

    fn send_result(&mut self, result: &QueryResult, more: bool, encoding: &Encoding) {
        let character_set = self.results_character_set();
        let text_encoding = character_set.encoding();
        let mut status = self.status();
        if more {
            status |= STATUS_MORE_RESULTS;
        }
        let warnings = u16::try_from(result.warnings.len()).unwrap_or(u16::MAX);
        let Some(columns) = &result.columns else {
            self.wire.send(&ok_packet(
                affected_rows(&result.tag),
                result.last_insert_id.unwrap_or(0),
                status,
                warnings,
            ));
            return;
        };
        if let Some(error) = unbounded_value_error(columns, &result.rows) {
            send_sql_error(&mut self.wire, &error, text_encoding);
            return;
        }
        let definitions = wire_columns(columns, &result.rows);
        let mut count = Payload::new();
        count.length_encoded(definitions.len() as u64);
        self.wire.send(&count.0);
        let database = self.database.clone();
        for definition in &definitions {
            self.wire.send(&column_definition_packet(
                definition,
                &database,
                character_set,
            ));
        }
        self.wire
            .send(&eof_packet(warnings, status & !STATUS_MORE_RESULTS));
        for row in &result.rows {
            match encoding {
                Encoding::Text => self.wire.send(&text_row(row, text_encoding)),
                Encoding::Binary => match binary_row(&definitions, row, text_encoding) {
                    Ok(bytes) => self.wire.send(&bytes),
                    Err(error) => {
                        send_sql_error(&mut self.wire, &error, text_encoding);
                        return;
                    }
                },
            }
            if self.wire.flush_if_large().is_err() {
                return;
            }
        }
        self.wire.send(&eof_packet(warnings, status));
    }

    fn run_statements(
        &mut self,
        text: &str,
        parameters: Option<&[Parameter]>,
        encoding: &Encoding,
    ) -> bool {
        let mut results = Vec::new();
        let outcome = match parameters {
            Some(parameters) => self
                .session
                .execute_prepared(text, parameters, &mut |result| {
                    results.push(result);
                    true
                }),
            None => {
                let allowed = self.capabilities & CLIENT_LOCAL_FILES != 0;
                let mut channel = crate::local_infile::LocalInfile::new(&mut self.wire, allowed);
                self.session.execute_with_copy(
                    text,
                    &mut |result| {
                        results.push(result);
                        true
                    },
                    &mut channel,
                )
            }
        };
        let count = results.len();
        for (index, result) in results.iter().enumerate() {
            let more = index + 1 < count || outcome.is_err();
            self.send_result(result, more, encoding);
        }
        match outcome {
            Ok(()) if count == 0 && parameters.is_none() => self.query_was_empty(),
            Ok(()) if count == 0 => self.ok(0, 0, 0),
            Ok(()) => self.wire.flush().is_ok(),
            Err(error) => self.sql_error(&error),
        }
    }

    fn query(&mut self, text: &str) -> bool {
        self.activity.started(text);
        let keep_going = if !self.multi_statements
            && let Err(error) = self.session.prepare(text, &[])
        {
            self.sql_error(&error)
        } else {
            self.run_statements(text, None, &Encoding::Text)
        };
        let status = self.session.transaction_status();
        self.activity.finished(
            !matches!(status, eggdb_sql::TransactionStatus::Idle),
            matches!(status, eggdb_sql::TransactionStatus::Failed),
        );
        keep_going
    }

    fn prepare(&mut self, text: String) -> bool {
        if self.statements.len() >= MAX_PREPARED_STATEMENTS
            || self.held_bytes().saturating_add(text.len()) > MAX_HELD_BYTES
        {
            return self.error(
                1461,
                "42000",
                "Can't create more than max_prepared_stmt_count statements",
            );
        }
        let prepared = match self.session.prepare(&text, &[]) {
            Ok(prepared) => prepared,
            Err(error) => return self.sql_error(&error),
        };
        if prepared.is_empty {
            return self.query_was_empty();
        }
        let count = prepared.parameter_count;
        if count > MAX_PLACEHOLDERS {
            return self.too_many_placeholders();
        }
        let description = match self.session.describe(&text, &vec![None; count]) {
            Ok(description) => description,
            Err(error) => return self.sql_error(&error),
        };
        let id = self.next_statement;
        self.next_statement = self.next_statement.wrapping_add(1).max(1);
        let columns = description.columns.unwrap_or_default();
        let mut ok = Payload::new();
        ok.u8(0x00)
            .u32(id)
            .u16(u16::try_from(columns.len()).unwrap_or(u16::MAX))
            .u16(u16::try_from(count).unwrap_or(u16::MAX))
            .u8(0)
            .u16(0);
        self.wire.send(&ok.0);
        let database = self.database.clone();
        let character_set = self.results_character_set();
        let status = self.status();
        if count > 0 {
            let parameter = column_for("?", None, &[], 0);
            for _ in 0..count {
                self.wire.send(&column_definition_packet(
                    &parameter,
                    &database,
                    character_set,
                ));
            }
            self.wire.send(&eof_packet(0, status));
        }
        if !columns.is_empty() {
            for definition in wire_columns(&columns, &[]) {
                self.wire.send(&column_definition_packet(
                    &definition,
                    &database,
                    character_set,
                ));
            }
            self.wire.send(&eof_packet(0, status));
        }
        self.statements.insert(
            id,
            Prepared {
                text,
                parameter_count: count,
                types: Vec::new(),
                long_data: vec![None; count],
                long_data_bytes: 0,
                long_data_overflowed: false,
            },
        );
        self.wire.flush().is_ok()
    }

    fn held_bytes(&self) -> usize {
        self.statements
            .values()
            .map(|prepared| prepared.text.len().saturating_add(prepared.long_data_bytes))
            .fold(0, usize::saturating_add)
    }

    fn long_data(&mut self, statement: u32, parameter: u16, data: &[u8]) {
        let fits = self.held_bytes().saturating_add(data.len()) <= MAX_HELD_BYTES;
        let Some(prepared) = self.statements.get_mut(&statement) else {
            return;
        };
        let Some(slot) = prepared.long_data.get_mut(usize::from(parameter)) else {
            return;
        };
        if fits {
            prepared.long_data_bytes += data.len();
            slot.get_or_insert_with(Vec::new).extend_from_slice(data);
        } else {
            prepared.long_data_overflowed = true;
        }
    }

    fn execute(&mut self, statement: u32, body: &[u8]) -> bool {
        let Some(prepared) = self.statements.get_mut(&statement) else {
            return self.unknown_statement(statement, "mysqld_stmt_execute");
        };
        let sent_long: Vec<bool> = prepared.long_data.iter().map(Option::is_some).collect();
        let parsed = parse_execute(body, prepared.parameter_count, &prepared.types, &sent_long);
        let too_long = std::mem::take(&mut prepared.long_data_overflowed);
        let long_data: Vec<Option<Vec<u8>>> =
            prepared.long_data.iter_mut().map(Option::take).collect();
        prepared.long_data_bytes = 0;
        let text = prepared.text.clone();
        let (types, values) = match parsed {
            Ok(parsed) => parsed,
            Err(_) => return self.error(1835, "HY000", "Malformed communication packet."),
        };
        if too_long {
            return self.error(
                1153,
                "08S01",
                "Got a packet bigger than 'max_allowed_packet' bytes",
            );
        }
        let kinds: Vec<u8> = types.iter().map(|(kind, _)| *kind).collect();
        if let Some(prepared) = self.statements.get_mut(&statement) {
            prepared.types = types;
        }
        let client_encoding = self.client_encoding();
        let mut parameters = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let value = match long_data.get(index).cloned().flatten() {
                Some(bytes) if value != BoundValue::Null => BoundValue::Bytes(bytes),
                _ => value,
            };
            match parameter_of(value, kinds.get(index).copied(), client_encoding) {
                Ok(parameter) => parameters.push(parameter),
                Err(error) => return self.sql_error(&error),
            }
        }
        self.run_statements(&text, Some(&parameters), &Encoding::Binary)
    }
}

#[cfg(test)]
mod tests {
    use super::{affected_rows, printable};

    #[test]
    fn log_names_escape_line_breaks_and_direction_overrides() {
        assert_eq!(printable("a\nb\"c"), "a\\nb\\\"c");
        assert_eq!(printable("x\u{2028}y\u{202e}z"), "x\\u{2028}y\\u{202e}z");
    }

    #[test]
    fn affected_rows_come_from_the_command_tag() {
        assert_eq!(affected_rows("INSERT 0 3"), 3);
        assert_eq!(affected_rows("UPDATE 2"), 2);
        assert_eq!(affected_rows("CREATE TABLE"), 0);
    }
}
