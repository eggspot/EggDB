//! The server's sign-in rules, for `pg_hba_file_rules` (#360). The process that loads the rule
//! file hands its rules over once; a rule's secrets, such as a directory password, never reach
//! this list. The listeners ask here which rule a sign-in follows, because a rule may name the
//! members of a role and give names by a pattern, which the database knows.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::KeyValueRead;
use crate::types::Value;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

struct Loaded {
    file: String,
    maps_file: Option<String>,
    rules: Arc<eggdb_auth::AuthRules>,
}

fn loaded() -> &'static Mutex<Option<Loaded>> {
    static LOADED: OnceLock<Mutex<Option<Loaded>>> = OnceLock::new();
    LOADED.get_or_init(Mutex::default)
}

/// Makes the rules the server read from `file`, and the maps from `maps_file`, the ones
/// `pg_hba_file_rules` and `pg_ident_file_mappings` list.
pub fn publish(file: &Path, maps_file: Option<&Path>, rules: Arc<eggdb_auth::AuthRules>) {
    *loaded().lock().unwrap_or_else(PoisonError::into_inner) = Some(Loaded {
        file: file.display().to_string(),
        maps_file: maps_file.map(|file| file.display().to_string()),
        rules,
    });
}

fn check_superuser(function: &str) -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {function}"),
    ))
}

fn number(value: usize) -> Value {
    Value::Integer(i32::try_from(value).unwrap_or(i32::MAX))
}

fn rule_rows() -> Vec<Vec<Value>> {
    let held = loaded().lock().unwrap_or_else(PoisonError::into_inner);
    let Some(loaded) = held.as_ref() else {
        return Vec::new();
    };
    let list = |names: &[String]| crate::pg_catalog::text_array(names.iter().map(String::as_str));
    loaded
        .rules
        .described()
        .iter()
        .enumerate()
        .map(|(at, rule)| {
            let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::Text);
            vec![
                number(at + 1),
                Value::Text(loaded.file.clone()),
                number(rule.line),
                Value::Text(rule.kind.to_owned()),
                list(&rule.databases),
                list(&rule.users),
                match (&rule.address, rule.kind) {
                    (Some(address), _) => Value::Text(address.clone()),
                    (None, "local") => Value::Null,
                    (None, _) => Value::Text("all".to_owned()),
                },
                text(&rule.netmask),
                Value::Text(rule.method.to_owned()),
                if rule.options.is_empty() {
                    Value::Null
                } else {
                    crate::pg_catalog::text_array(rule.options.iter().map(String::as_str))
                },
                Value::Null,
            ]
        })
        .collect()
}

fn mapping_rows() -> Vec<Vec<Value>> {
    let held = loaded().lock().unwrap_or_else(PoisonError::into_inner);
    let Some(loaded) = held.as_ref() else {
        return Vec::new();
    };
    loaded
        .rules
        .maps()
        .described()
        .into_iter()
        .enumerate()
        .map(|(at, mapping)| {
            vec![
                number(at + 1),
                loaded.maps_file.clone().map_or(Value::Null, Value::Text),
                number(mapping.line),
                Value::Text(mapping.map),
                Value::Text(mapping.system_user),
                Value::Text(mapping.database_user),
                Value::Null,
            ]
        })
        .collect()
}

/// How someone signs in, as the first rule that is for them says.
#[derive(Debug, Clone)]
pub struct SignInChoice {
    /// How they prove who they are.
    pub method: eggdb_auth::AuthMethod,
    /// The client certificate asked for as well.
    pub client_certificate: Option<eggdb_auth::ClientCertificate>,
    map: Option<String>,
}

fn is_member(reader: &dyn KeyValueRead, user: &str, role: &str) -> bool {
    crate::roles::memberships(reader, user).is_ok_and(|held| held.contains(role))
}

fn matched(pattern: &str, text: &str) -> Result<Option<Vec<String>>, String> {
    let found = crate::regex::regex_captures(text, pattern)?;
    Ok(found.map(|groups| {
        groups
            .into_iter()
            .skip(1)
            .map(Option::unwrap_or_default)
            .collect()
    }))
}

/// The rule for `user` signing in to `database` from `address` (`None` on the local socket), over TLS
/// when `encrypted`.
pub fn choice(
    rules: &eggdb_auth::AuthRules,
    reader: &dyn KeyValueRead,
    user: &str,
    database: &str,
    address: Option<std::net::IpAddr>,
    encrypted: bool,
) -> SignInChoice {
    let chosen = rules.chosen_for(&eggdb_auth::SignIn {
        user,
        database: Some(database),
        address,
        encrypted,
        is_member: &|role| is_member(reader, user, role),
        matcher: Some(matched),
    });
    SignInChoice {
        method: chosen.method.clone(),
        client_certificate: chosen.client_certificate,
        map: chosen.map.map(str::to_owned),
    }
}

/// What the outside calls the client, for the methods that ask the operating system: the user at the
/// other end of the local socket (`peer`), or whom an ident server on its machine names (`ident`), given
/// how to find the first and both ends of the connection for the second.
/// `None` for every other method.
pub fn outside_name(
    method: &eggdb_auth::AuthMethod,
    local_user: impl FnOnce() -> std::io::Result<String>,
    ends: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
) -> Option<Result<String, String>> {
    match method {
        eggdb_auth::AuthMethod::Peer => Some(
            local_user()
                .map_err(|error| format!("the operating system does not name the client: {error}")),
        ),
        eggdb_auth::AuthMethod::Ident => Some(match ends {
            Some((client, server)) => eggdb_auth::ident::ident_user(client, server),
            None => Err("ident is for clients over the network".to_owned()),
        }),
        _ => None,
    }
}

impl SignInChoice {
    /// The stored password, for a server without rules.
    pub fn stored_password() -> Self {
        Self {
            method: eggdb_auth::AuthMethod::ScramSha256,
            client_certificate: None,
            map: None,
        }
    }

    /// Whether the one the outside calls `outside` may sign in as `user`: when the names are the same,
    /// or the rule's map says so.
    pub fn allows(
        &self,
        rules: &eggdb_auth::AuthRules,
        reader: &dyn KeyValueRead,
        outside: &str,
        user: &str,
    ) -> bool {
        rules.maps().allows(
            self.map.as_deref(),
            outside,
            user,
            &|role| is_member(reader, user, role),
            Some(matched),
        )
    }

    /// Why the client's certificate is not what the rule asks for beside its method; `None` when it is.
    pub fn certificate_refused(
        &self,
        rules: &eggdb_auth::AuthRules,
        reader: &dyn KeyValueRead,
        tls: Option<&eggdb_auth::TlsSession>,
        user: &str,
    ) -> Option<&'static str> {
        let asks_for_name = matches!(self.method, eggdb_auth::AuthMethod::Certificate)
            || self.client_certificate == Some(eggdb_auth::ClientCertificate::NamesUser);
        if !asks_for_name && self.client_certificate.is_none() {
            return None;
        }
        let Some(leaf) = tls.and_then(|tls| tls.peer_certificates.first()) else {
            return Some("the client sent no TLS certificate");
        };
        let named = leaf
            .subject()
            .common_names()
            .iter()
            .any(|name| self.allows(rules, reader, name, user));
        (asks_for_name && !named)
            .then_some("the client certificate's common name is not the user name")
    }
}

/// The rows of `pg_hba_file_rules` and of `pg_ident_file_mappings`.
pub(crate) fn rows(name: &str) -> Option<SqlResult<Vec<Vec<Value>>>> {
    match name {
        "pg_hba_file_rules" => Some(check_superuser(name).map(|()| rule_rows())),
        "pg_ident_file_mappings" => Some(check_superuser(name).map(|()| mapping_rows())),
        _ => None,
    }
}
