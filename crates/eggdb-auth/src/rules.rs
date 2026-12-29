//! The rule file that picks how each user authenticates, read top to bottom; the first line
//! whose user matches wins, and users no line matches use SCRAM-SHA-256 with their stored
//! password. Each line is `<user|all> <method> [name=value ...]`; `#` starts a remark.
//!
//! - `scram-sha-256`: the password stored in the database (the default).
//! - `ldap server=[ldap://|ldaps://]host:port prefix=uid= suffix=,ou=people,dc=example,dc=org
//!   [timeout=5] [starttls=1] [ca=ca.pem]`: a simple bind against a directory, over TLS with
//!   `ldaps://` or `starttls=1` (both need `ca=`); with `basedn=dc=example,dc=org
//!   [search_attribute=uid] [bind_dn=...] [bind_password=...]` it searches for the user's entry
//!   first and binds as it.
//! - `jwt jwks=keys.json issuer=https://login.example audience=eggdb [user_claim=sub]
//!   [leeway=60]`: an OpenID Connect token sent as the password, its signature checked with the
//!   key set file (relative to the rule file).
//! - `oauth jwks=keys.json issuer=... audience=... discovery=https://login.example/.well-known/openid-configuration
//!   [scope=openid] [user_claim=sub] [leeway=60]`: the same token sent through SASL's `OAUTHBEARER`, as
//!   PostgreSQL 18's clients send it; a client without a token is pointed at `discovery` to get one.
//! - `cert`: a TLS client certificate whose common name is the user name; the server must ask
//!   clients for certificates (`EGGDB_TLS_CLIENT_CA`).
//! - `apikey`: an API key of the role (`CREATE EXTENSION eggdb_api_keys`) sent as the password.
//! - `reject`: the user may not log in.
//!
//! Any line may also name `database=<name>` and `address=<ip>[/<prefix>]`; it then applies only
//! to logins to that database, or from that address range (never on the local socket).

use crate::jwt::{JwtKeys, JwtPolicy};
use crate::ldap::{LdapConfig, LdapSearch, LdapSecurity};
use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

const MAX_RULES: usize = 1024;

/// How one user authenticates.
#[derive(Debug, Clone)]
pub enum AuthMethod {
    /// SCRAM-SHA-256 against the stored password.
    ScramSha256,
    /// A password checked by an LDAP simple bind.
    Ldap(LdapConfig),
    /// An OpenID Connect token checked against a key set.
    Jwt {
        /// The keys tokens may be signed with.
        keys: JwtKeys,
        /// What tokens must say.
        policy: JwtPolicy,
    },
    /// An OpenID Connect token sent through SASL's `OAUTHBEARER` mechanism (RFC 7628).
    OAuthBearer {
        /// The keys tokens may be signed with.
        keys: JwtKeys,
        /// What tokens must say.
        policy: JwtPolicy,
        /// The issuer's OpenID discovery document, which a client without a token is sent to.
        discovery: String,
        /// The scope a client asks the issuer for.
        scope: String,
    },
    /// A TLS client certificate, checked by the TLS layer, whose common name is the user.
    Certificate,
    /// A Kerberos ticket sent through GSS-API, checked against the service's keytab (D1184).
    Gss(crate::kerberos::KerberosConfig),
    /// The stored password and a one-time code from the role's authenticator app, sent in clear
    /// text as `password:code` (D1187).
    PasswordTotp,
    /// A one-time ticket from a SAML sign-in through the REST listener (D1188).
    Saml(crate::saml::SamlConfig),
    /// An API key of the role, sent as the password and checked against the hashes
    /// `CREATE EXTENSION eggdb_api_keys` keeps.
    ApiKey,
    /// The stored password sent in clear text, which PostgreSQL's rule files call `password`.
    Password,
    /// A password that a RADIUS server checks.
    Radius(crate::radius::RadiusConfig),
    /// The operating system's name for the client at the other end of the local socket.
    Peer,
    /// The name an ident server on the client's machine gives (RFC 1413).
    Ident,
    /// Anyone who can connect.
    Trust,
    /// No login.
    Reject,
}

impl AuthMethod {
    /// The method's name as a rule file writes it: `scram-sha-256`, `ldap`, `jwt`, `oauth`,
    /// `cert`, `gss`, `password+totp`, `saml`, `apikey` or `reject`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::ScramSha256 => "scram-sha-256",
            Self::Ldap(_) => "ldap",
            Self::Jwt { .. } => "jwt",
            Self::OAuthBearer { .. } => "oauth",
            Self::Certificate => "cert",
            Self::Gss(_) => "gss",
            Self::PasswordTotp => "password+totp",
            Self::Saml(_) => "saml",
            Self::ApiKey => "apikey",
            Self::Password => "password",
            Self::Radius(_) => "radius",
            Self::Peer => "peer",
            Self::Ident => "ident",
            Self::Trust => "trust",
            Self::Reject => "reject",
        }
    }

    /// Checks a password, token or key that `user` sent in clear text against this method:
    /// `ldap` binds to the directory, `jwt` verifies the token (which must name `user`), and
    /// `apikey` asks `api_key_ok`, which looks the key up in the database. Other methods take no
    /// such secret and fail.
    pub fn check_secret(
        &self,
        user: &str,
        secret: &str,
        api_key_ok: &dyn Fn(&str) -> bool,
    ) -> Result<(), String> {
        match self {
            Self::Ldap(config) => match config.authenticate(user, secret) {
                Ok(true) => Ok(()),
                Ok(false) => Err("the LDAP server refused the password".to_owned()),
                Err(error) => Err(error.to_string()),
            },
            Self::Jwt { keys, policy } => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| {
                        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                    });
                match crate::jwt::verify(secret, keys, policy, now) {
                    Ok(named) if named == user => Ok(()),
                    Ok(_) => Err("the token names another user".to_owned()),
                    Err(error) => Err(error.to_string()),
                }
            }
            Self::Saml(config) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| {
                        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
                    });
                if config.redeem_ticket(user, secret, now) {
                    Ok(())
                } else {
                    Err("the SAML ticket is not a live ticket of this user".to_owned())
                }
            }
            Self::Radius(config) => match config.authenticate(user, secret)? {
                true => Ok(()),
                false => Err("the RADIUS server refused the password".to_owned()),
            },
            Self::Trust => Ok(()),
            Self::ApiKey if api_key_ok(secret) => Ok(()),
            Self::ApiKey => Err("the API key is not a live key of this role".to_owned()),
            _ => Err(format!("{} takes no password", self.name())),
        }
    }

    /// Whether the method has the client send its password or token in clear text, so it is
    /// allowed only over TLS or a local socket.
    pub fn sends_secret_in_clear(&self) -> bool {
        matches!(
            self,
            Self::Ldap(_)
                | Self::Jwt { .. }
                | Self::OAuthBearer { .. }
                | Self::ApiKey
                | Self::PasswordTotp
                | Self::Saml(_)
                | Self::Password
                | Self::Radius(_)
        )
    }
}

/// Which connections a line of a PostgreSQL rule file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionKind {
    Any,
    Local,
    Host,
    HostEncrypted,
    HostPlain,
    HostGssEncrypted,
}

impl ConnectionKind {
    fn named(word: &str) -> Option<Self> {
        Some(match word {
            "local" => Self::Local,
            "host" | "hostnogssenc" => Self::Host,
            "hostssl" => Self::HostEncrypted,
            "hostnossl" => Self::HostPlain,
            "hostgssenc" => Self::HostGssEncrypted,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Any | Self::Host => "host",
            Self::HostEncrypted => "hostssl",
            Self::HostPlain => "hostnossl",
            Self::HostGssEncrypted => "hostgssenc",
        }
    }

    fn holds(self, sign_in: &SignIn<'_>) -> bool {
        match self {
            Self::Any => true,
            Self::Local => sign_in.address.is_none(),
            Self::Host => sign_in.address.is_some(),
            Self::HostEncrypted => sign_in.address.is_some() && sign_in.encrypted,
            Self::HostPlain => sign_in.address.is_some() && !sign_in.encrypted,
            Self::HostGssEncrypted => false,
        }
    }
}

/// Whom, or which databases, a rule is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NameMatch {
    All,
    Name(String),
    MemberOf(String),
    Pattern(String),
    SameUser,
    SameRole,
    Replication,
}

impl NameMatch {
    fn shown(&self) -> String {
        match self {
            Self::All => "all".to_owned(),
            Self::Name(name) => name.clone(),
            Self::MemberOf(role) => format!("+{role}"),
            Self::Pattern(pattern) => format!("/{pattern}"),
            Self::SameUser => "sameuser".to_owned(),
            Self::SameRole => "samerole".to_owned(),
            Self::Replication => "replication".to_owned(),
        }
    }

    fn fits(&self, name: &str, sign_in: &SignIn<'_>) -> bool {
        match self {
            Self::All => true,
            Self::Name(named) => named == name,
            Self::MemberOf(role) => role == sign_in.user || (sign_in.is_member)(role),
            Self::Pattern(pattern) => sign_in
                .matcher
                .is_some_and(|matcher| matches!(matcher(pattern, name), Ok(Some(_)))),
            Self::SameUser => name == sign_in.user,
            Self::SameRole => name == sign_in.user || (sign_in.is_member)(name),
            Self::Replication => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AddressMatch {
    Any,
    Range(AddressRange),
    Host(String),
    ThisMachine,
}

impl AddressMatch {
    fn holds(&self, address: Option<IpAddr>) -> bool {
        match (self, address) {
            (Self::Any, _) => true,
            (Self::Range(range), Some(address)) => range.contains(address),
            (Self::ThisMachine, Some(address)) => {
                address.is_loopback() || std::net::UdpSocket::bind((address, 0)).is_ok()
            }
            (Self::Host(name), Some(address)) => {
                use std::net::ToSocketAddrs;
                (name.as_str(), 0)
                    .to_socket_addrs()
                    .is_ok_and(|mut found| found.any(|found| found.ip() == address.to_canonical()))
            }
            (_, None) => false,
        }
    }
}

/// Someone signing in, as the rules look at them.
pub struct SignIn<'a> {
    /// The database user the client names.
    pub user: &'a str,
    /// The database it asks for, when that is known.
    pub database: Option<&'a str>,
    /// Its address; `None` on the local socket.
    pub address: Option<IpAddr>,
    /// Whether TLS protects the connection.
    pub encrypted: bool,
    /// Whether the user is a member of a role.
    pub is_member: &'a dyn Fn(&str) -> bool,
    /// Matches the patterns in the rules; without one no pattern fits.
    pub matcher: Option<crate::ident::PatternMatcher>,
}

/// What a client certificate must show beside the rule's method (`clientcert=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientCertificate {
    /// One that a trusted authority signed.
    Trusted,
    /// One whose common name is the user, or maps to it.
    NamesUser,
}

/// The rule a sign-in follows.
#[derive(Debug, Clone, Copy)]
pub struct ChosenRule<'r> {
    /// How the user proves who they are.
    pub method: &'r AuthMethod,
    /// The map that gives the name from outside its database users (`map=`).
    pub map: Option<&'r str>,
    /// The client certificate asked for as well.
    pub client_certificate: Option<ClientCertificate>,
}

#[derive(Debug, Clone)]
struct Rule {
    kind: ConnectionKind,
    users: Vec<NameMatch>,
    databases: Vec<NameMatch>,
    address: AddressMatch,
    method: AuthMethod,
    map: Option<String>,
    client_certificate: Option<ClientCertificate>,
    line: usize,
    options: Vec<String>,
}

/// A rule as an administrator reads it back, without the secrets it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedRule {
    /// The line of the rule file it was read from, from 1.
    pub line: usize,
    /// Which connections it is for: `local`, `host`, `hostssl`, `hostnossl` or `hostgssenc`.
    pub kind: &'static str,
    /// The databases it is for, as written; `all` for every one.
    pub databases: Vec<String>,
    /// The users it is for, as written; `all` for every one.
    pub users: Vec<String>,
    /// The first address of the clients it is for, or the name of their machine; `None` for every
    /// one.
    pub address: Option<String>,
    /// Which bits of a client's address must match, written as an address.
    pub netmask: Option<String>,
    /// The method's name, as [`AuthMethod::name`] gives it.
    pub method: &'static str,
    /// The method's other settings as `name=value`.
    pub options: Vec<String>,
}

/// One word of a rule file. A quoted word keeps its spaces and is never a keyword.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuleWord {
    pub(crate) text: String,
    pub(crate) quoted: bool,
}

/// The fields of a line, each split at its commas when `lists`; none for an empty line or a comment.
fn fields_of(line: &str, lists: bool) -> Result<Vec<Vec<RuleWord>>, String> {
    let mut fields: Vec<Vec<RuleWord>> = Vec::new();
    let mut characters = line.chars().peekable();
    let mut continues = false;
    loop {
        while characters.next_if(|c| c.is_whitespace()).is_some() {}
        match characters.peek() {
            None | Some('#') => return Ok(fields),
            _ => {}
        }
        let mut word = RuleWord {
            text: String::new(),
            quoted: false,
        };
        let mut inside = false;
        while let Some(&c) = characters.peek() {
            if !inside && (c.is_whitespace() || c == '#' || (lists && c == ',')) {
                break;
            }
            characters.next();
            if c == '"' {
                inside = !inside;
                word.quoted = true;
            } else {
                word.text.push(c);
            }
        }
        if inside {
            return Err("a quoted word has no end".to_owned());
        }
        let list_goes_on = lists && characters.next_if_eq(&',').is_some();
        match fields.last_mut().filter(|_| continues) {
            Some(field) => field.push(word),
            None => fields.push(vec![word]),
        }
        continues = list_goes_on;
    }
}

/// The words of a line without lists.
pub(crate) fn words_of(line: &str) -> Result<Vec<RuleWord>, String> {
    Ok(fields_of(line, false)?.into_iter().flatten().collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AddressRange {
    network: IpAddr,
    prefix: u8,
}

impl AddressRange {
    fn parse(text: &str) -> Option<Self> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix.parse::<u8>().ok()?)),
            None => (text, None),
        };
        let network: IpAddr = address.parse().ok()?;
        let most = if network.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(most);
        (prefix <= most).then_some(Self { network, prefix })
    }

    fn netmask(self) -> IpAddr {
        let prefix = u32::from(self.prefix);
        match self.network {
            IpAddr::V4(_) => IpAddr::V4(u32::MAX.checked_shl(32 - prefix).unwrap_or(0).into()),
            IpAddr::V6(_) => IpAddr::V6(u128::MAX.checked_shl(128 - prefix).unwrap_or(0).into()),
        }
    }

    fn contains(self, address: IpAddr) -> bool {
        let address = match (self.network, address) {
            (IpAddr::V4(_), IpAddr::V6(v6)) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
            _ => address,
        };
        let (network, candidate, bits) = match (self.network, address) {
            (IpAddr::V4(network), IpAddr::V4(candidate)) => (
                u128::from(u32::from(network)),
                u128::from(u32::from(candidate)),
                32u32,
            ),
            (IpAddr::V6(network), IpAddr::V6(candidate)) => {
                (u128::from(network), u128::from(candidate), 128u32)
            }
            _ => return false,
        };
        let host_bits = bits - u32::from(self.prefix);
        if host_bits >= 128 {
            return true;
        }
        (network >> host_bits) == (candidate >> host_bits)
    }
}

impl Rule {
    fn applies(&self, sign_in: &SignIn<'_>) -> bool {
        self.kind.holds(sign_in)
            && self
                .users
                .iter()
                .any(|user| user.fits(sign_in.user, sign_in))
            && self
                .databases
                .iter()
                .any(|named| match (named, sign_in.database) {
                    (NameMatch::All, _) => true,
                    (named, Some(database)) => named.fits(database, sign_in),
                    (_, None) => false,
                })
            && self.address.holds(sign_in.address)
    }
}

/// The rules of a rule file, in order.
#[derive(Debug, Clone, Default)]
pub struct AuthRules {
    rules: Vec<Rule>,
    /// Whether the file is written as PostgreSQL's `pg_hba.conf`, where a client no line is for is
    /// refused.
    refuses_others: bool,
    maps: crate::ident::UserMaps,
}

/// A line of the rule file that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesError {
    /// The line's number, from 1.
    pub line: usize,
    /// What is wrong with it.
    pub message: String,
}

impl fmt::Display for RulesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for RulesError {}

fn settings<'a>(
    words: impl Iterator<Item = &'a str>,
    line: usize,
) -> Result<BTreeMap<&'a str, &'a str>, RulesError> {
    let mut found = BTreeMap::new();
    for word in words {
        let Some((name, value)) = word.split_once('=') else {
            return Err(RulesError {
                line,
                message: format!("{word} is not name=value"),
            });
        };
        found.insert(name, value);
    }
    Ok(found)
}

fn required<'a>(
    found: &BTreeMap<&str, &'a str>,
    name: &str,
    line: usize,
) -> Result<&'a str, RulesError> {
    found.get(name).copied().ok_or_else(|| RulesError {
        line,
        message: format!("the method needs {name}="),
    })
}

fn seconds(
    found: &BTreeMap<&str, &str>,
    name: &str,
    default: u64,
    line: usize,
) -> Result<u64, RulesError> {
    found.get(name).map_or(Ok(default), |value| {
        value.parse().map_err(|_| RulesError {
            line,
            message: format!("{name}= takes a number of seconds"),
        })
    })
}

/// The method `method` with the settings `found` on its line.
fn method_of(
    method: &str,
    found: &BTreeMap<&str, &str>,
    line: usize,
    read_key_set: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Result<AuthMethod, RulesError> {
    Ok(match method {
        "scram-sha-256" | "md5" => AuthMethod::ScramSha256,
        "reject" => AuthMethod::Reject,
        "trust" => AuthMethod::Trust,
        "password" => AuthMethod::Password,
        "peer" => AuthMethod::Peer,
        "ident" => AuthMethod::Ident,
        "radius" => AuthMethod::Radius(radius_config(found, line)?),
        "apikey" => AuthMethod::ApiKey,
        "password+totp" => AuthMethod::PasswordTotp,
        "saml" => {
            let path = required(found, "idp_certificate", line)?;
            let pem = read_key_set(Path::new(path)).map_err(|error| RulesError {
                line,
                message: format!("cannot read {path}: {error}"),
            })?;
            let certificate = eggdb_tls::pem::pem_decode_all(&pem)
                .ok()
                .and_then(|blocks| {
                    blocks
                        .into_iter()
                        .find(|block| block.label == "CERTIFICATE")
                })
                .and_then(|block| eggdb_tls::x509::Certificate::from_der(&block.contents).ok())
                .ok_or_else(|| RulesError {
                    line,
                    message: format!("{path} holds no certificate"),
                })?;
            AuthMethod::Saml(crate::saml::SamlConfig::new(
                required(found, "idp_entity", line)?.to_owned(),
                required(found, "idp_sso", line)?.to_owned(),
                certificate,
                required(found, "sp_entity", line)?.to_owned(),
                required(found, "acs", line)?.to_owned(),
                found.get("name_attribute").map(|name| (*name).to_owned()),
            ))
        }
        "ldap" => {
            let written = required(found, "server", line)?;
            let (server, mut security) = if let Some(rest) = written.strip_prefix("ldaps://") {
                (rest.to_owned(), LdapSecurity::Ldaps)
            } else {
                (
                    written
                        .strip_prefix("ldap://")
                        .unwrap_or(written)
                        .to_owned(),
                    LdapSecurity::Plain,
                )
            };
            if found.get("starttls").copied() == Some("1") {
                if security == LdapSecurity::Ldaps {
                    return Err(RulesError {
                        line,
                        message: "starttls=1 does not go with an ldaps:// server".to_owned(),
                    });
                }
                security = LdapSecurity::StartTls;
            }
            let trusted_pem = match found.get("ca") {
                Some(path) => Some(read_key_set(Path::new(path)).map_err(|error| RulesError {
                    line,
                    message: format!("cannot read {path}: {error}"),
                })?),
                None if security != LdapSecurity::Plain => {
                    return Err(RulesError {
                        line,
                        message: "TLS to the directory needs ca=<certificate authority file>"
                            .to_owned(),
                    });
                }
                None => None,
            };
            let search = found.get("basedn").map(|base_dn| LdapSearch {
                base_dn: (*base_dn).to_owned(),
                attribute: found
                    .get("search_attribute")
                    .copied()
                    .unwrap_or("uid")
                    .to_owned(),
                bind_dn: found.get("bind_dn").map(|dn| (*dn).to_owned()),
                bind_password: found
                    .get("bind_password")
                    .map(|secret| (*secret).to_owned()),
            });
            AuthMethod::Ldap(LdapConfig {
                server,
                prefix: found.get("prefix").copied().unwrap_or_default().to_owned(),
                suffix: found.get("suffix").copied().unwrap_or_default().to_owned(),
                timeout: Duration::from_secs(seconds(found, "timeout", 5, line)?),
                security,
                trusted_pem,
                search,
            })
        }
        "cert" => AuthMethod::Certificate,
        "gss" => {
            let path = required(found, "keytab", line)?;
            let bytes = std::fs::read(path).map_err(|error| RulesError {
                line,
                message: format!("cannot read {path}: {error}"),
            })?;
            let keys = crate::kerberos::parse_keytab(&bytes).map_err(|error| RulesError {
                line,
                message: format!("{path}: {error}"),
            })?;
            if keys.is_empty() {
                return Err(RulesError {
                    line,
                    message: format!(
                        "{path} holds no aes256-cts-hmac-sha1-96 or aes128-cts-hmac-sha1-96 key"
                    ),
                });
            }
            AuthMethod::Gss(crate::kerberos::KerberosConfig::new(
                keys,
                found.get("krb_realm").map(|realm| (*realm).to_owned()),
                found.get("include_realm").copied() == Some("1"),
            ))
        }
        "jwt" | "oauth" => {
            let path = required(found, "jwks", line)?;
            let document = read_key_set(Path::new(path)).map_err(|error| RulesError {
                line,
                message: format!("cannot read {path}: {error}"),
            })?;
            let keys = JwtKeys::from_jwks(&document).map_err(|error| RulesError {
                line,
                message: error.to_string(),
            })?;
            let policy = JwtPolicy {
                issuer: required(found, "issuer", line)?.to_owned(),
                audience: required(found, "audience", line)?.to_owned(),
                user_claim: found.get("user_claim").copied().unwrap_or("sub").to_owned(),
                leeway_seconds: seconds(found, "leeway", 60, line)?.min(3600) as i64,
            };
            if method == "oauth" {
                AuthMethod::OAuthBearer {
                    keys,
                    policy,
                    discovery: required(found, "discovery", line)?.to_owned(),
                    scope: found.get("scope").copied().unwrap_or("openid").to_owned(),
                }
            } else {
                AuthMethod::Jwt { keys, policy }
            }
        }
        other => {
            return Err(RulesError {
                line,
                message: format!(
                    "unknown method {other}; use scram-sha-256, password+totp, ldap, jwt, oauth, saml, cert, gss, radius, peer, ident, password, trust, apikey or reject"
                ),
            });
        }
    })
}

fn listed(found: &BTreeMap<&str, &str>, name: &str) -> Vec<String> {
    let written = found.get(name).copied().unwrap_or_default();
    written
        .split(',')
        .map(|item| item.trim().trim_matches('"').to_owned())
        .filter(|item| !item.is_empty())
        .collect()
}

fn radius_config(
    found: &BTreeMap<&str, &str>,
    line: usize,
) -> Result<crate::radius::RadiusConfig, RulesError> {
    required(found, "radiusservers", line)?;
    required(found, "radiussecrets", line)?;
    let servers = listed(found, "radiusservers");
    let one_for_each = |name: &str| {
        let values = listed(found, name);
        match values.len() <= 1 || values.len() == servers.len() {
            true => Ok(values),
            false => Err(RulesError {
                line,
                message: format!("{name}= needs one value, or one for each server"),
            }),
        }
    };
    let secrets = one_for_each("radiussecrets")?;
    let ports = one_for_each("radiusports")?;
    let identifiers = one_for_each("radiusidentifiers")?;
    let at = |values: &[String], place: usize| values.get(place).or(values.first()).cloned();
    Ok(crate::radius::RadiusConfig {
        servers: servers
            .iter()
            .enumerate()
            .map(|(place, server)| crate::radius::RadiusServer {
                address: at(&ports, place)
                    .map_or_else(|| server.clone(), |port| format!("{server}:{port}")),
                secret: at(&secrets, place).unwrap_or_default(),
                identifier: at(&identifiers, place).unwrap_or_else(|| "eggdb".to_owned()),
            })
            .collect(),
    })
}

/// The settings of a `pg_hba.conf` line under the names this server's own rule files use.
fn own_settings(method: &str, found: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut own = found.clone();
    if method == "ldap" {
        let first = |name: &str| {
            found
                .get(name)
                .and_then(|value| value.split_whitespace().next())
                .map(str::to_owned)
        };
        if let Some(server) = first("ldapserver") {
            let port = first("ldapport").map_or(String::new(), |port| format!(":{port}"));
            let scheme = if found
                .get("ldapscheme")
                .is_some_and(|scheme| scheme == "ldaps")
            {
                "ldaps://"
            } else {
                ""
            };
            own.insert("server".to_owned(), format!("{scheme}{server}{port}"));
        }
        for (theirs, ours) in [
            ("ldaptls", "starttls"),
            ("ldapprefix", "prefix"),
            ("ldapsuffix", "suffix"),
            ("ldapbasedn", "basedn"),
            ("ldapbinddn", "bind_dn"),
            ("ldapbindpasswd", "bind_password"),
            ("ldapsearchattribute", "search_attribute"),
        ] {
            if let Some(value) = found.get(theirs) {
                own.insert(ours.to_owned(), value.clone());
            }
        }
    }
    if method == "gss" {
        own.entry("include_realm".to_owned())
            .or_insert_with(|| "1".to_owned());
    }
    own
}

fn name_match(word: &RuleWord, is_database: bool) -> NameMatch {
    if word.quoted {
        return NameMatch::Name(word.text.clone());
    }
    match word.text.as_str() {
        "all" => NameMatch::All,
        "sameuser" if is_database => NameMatch::SameUser,
        "samerole" | "samegroup" if is_database => NameMatch::SameRole,
        "replication" if is_database => NameMatch::Replication,
        text => match (text.strip_prefix('/'), text.strip_prefix('+')) {
            (Some(pattern), _) => NameMatch::Pattern(pattern.to_owned()),
            (_, Some(role)) if !is_database => NameMatch::MemberOf(role.to_owned()),
            _ => NameMatch::Name(text.to_owned()),
        },
    }
}

/// Every line of `pg_hba.conf`'s form in `fields`: `type database user [address [mask]] method
/// [name=value ...]`.
fn hba_rule(
    kind: ConnectionKind,
    fields: &[Vec<RuleWord>],
    line: usize,
    read: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Result<Rule, RulesError> {
    let wrong = |message: String| RulesError { line, message };
    let mut fields = fields.iter().skip(1);
    let mut names = |what: &str, is_database: bool| -> Result<Vec<NameMatch>, RulesError> {
        let field = fields
            .next()
            .ok_or_else(|| wrong(format!("the line names no {what}")))?;
        let mut found = Vec::new();
        for word in field {
            let Some(path) = word.text.strip_prefix('@').filter(|_| !word.quoted) else {
                found.push(name_match(word, is_database));
                continue;
            };
            let text = read(Path::new(path))
                .map_err(|error| wrong(format!("cannot read {path}: {error}")))?;
            for listed in text.lines() {
                for field in fields_of(listed, true).map_err(&wrong)? {
                    found.extend(field.iter().map(|word| name_match(word, is_database)));
                }
            }
        }
        Ok(found)
    };
    let databases = names("database", true)?;
    let users = names("user", false)?;
    let mut rest = fields.map(|field| {
        let texts: Vec<&str> = field.iter().map(|word| word.text.as_str()).collect();
        texts.join(",")
    });
    let mut next = |what: &str| {
        rest.next()
            .ok_or_else(|| wrong(format!("the line names no {what}")))
    };
    let mut address = AddressMatch::Any;
    let mut method = None;
    if kind != ConnectionKind::Local {
        let written = next("address")?;
        address = match written.as_str() {
            "all" => AddressMatch::Any,
            "samehost" => AddressMatch::ThisMachine,
            "samenet" => {
                return Err(wrong(
                    "samenet is not supported: name the network, such as 10.0.0.0/8".to_owned(),
                ));
            }
            text if text.contains('/') => AddressMatch::Range(
                AddressRange::parse(text)
                    .ok_or_else(|| wrong(format!("{text} is not an address range")))?,
            ),
            text => match text.parse::<IpAddr>() {
                Ok(network) => {
                    let mask = next("method")?;
                    let prefix = match mask.parse::<IpAddr>() {
                        Ok(mask) => prefix_of(mask)
                            .ok_or_else(|| wrong(format!("{mask} is not a network mask")))?,
                        Err(_) => {
                            return Err(wrong(format!(
                                "the address {text} needs a mask, as {text}/32"
                            )));
                        }
                    };
                    AddressMatch::Range(AddressRange { network, prefix })
                }
                Err(_) if text.starts_with('.') => {
                    return Err(wrong(format!(
                        "{text}: names of whole domains are not supported; name the network"
                    )));
                }
                Err(_) => AddressMatch::Host(text.to_owned()),
            },
        };
    } else {
        method = Some(next("method")?);
    }
    let method = match method {
        Some(method) => method,
        None => next("method")?,
    };
    let mut found = BTreeMap::new();
    for word in rest {
        let (name, value) = word
            .split_once('=')
            .ok_or_else(|| wrong(format!("{word} is not name=value")))?;
        found.insert(name.to_owned(), value.to_owned());
    }
    if matches!(method.as_str(), "sspi" | "pam" | "bsd") {
        return Err(wrong(format!(
            "the method {method} is not supported on this server; use gss, ldap or radius"
        )));
    }
    if method == "peer" && kind != ConnectionKind::Local {
        return Err(wrong("peer is for local lines only".to_owned()));
    }
    if method == "ident" && kind == ConnectionKind::Local {
        return hba_method(kind, users, databases, address, "peer", &found, line, read);
    }
    hba_method(kind, users, databases, address, &method, &found, line, read)
}

#[allow(clippy::too_many_arguments)]
fn hba_method(
    kind: ConnectionKind,
    users: Vec<NameMatch>,
    databases: Vec<NameMatch>,
    address: AddressMatch,
    method: &str,
    found: &BTreeMap<String, String>,
    line: usize,
    read: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Result<Rule, RulesError> {
    let own = own_settings(method, found);
    let settings: BTreeMap<&str, &str> = own
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let options = found
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "ldapbindpasswd" | "radiussecrets" | "bind_password"
            )
        })
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    Ok(Rule {
        kind,
        users,
        databases,
        address,
        method: method_of(method, &settings, line, read)?,
        map: found.get("map").cloned(),
        client_certificate: client_certificate(settings.get("clientcert").copied(), line)?,
        line,
        options,
    })
}

fn client_certificate(
    written: Option<&str>,
    line: usize,
) -> Result<Option<ClientCertificate>, RulesError> {
    match written {
        None | Some("no-verify") => Ok(None),
        Some("verify-ca") => Ok(Some(ClientCertificate::Trusted)),
        Some("verify-full") => Ok(Some(ClientCertificate::NamesUser)),
        Some(other) => Err(RulesError {
            line,
            message: format!("clientcert={other}: use verify-ca or verify-full"),
        }),
    }
}

/// How many leading bits of `mask` are set, when it is a mask.
fn prefix_of(mask: IpAddr) -> Option<u8> {
    let (bits, width) = match mask {
        IpAddr::V4(mask) => (u128::from(u32::from(mask)) << 96, 32),
        IpAddr::V6(mask) => (u128::from(mask), 128),
    };
    let ones = bits.leading_ones();
    let rest = bits.checked_shl(ones).unwrap_or(0);
    (rest == 0 && ones <= width).then_some(ones as u8)
}

impl AuthRules {
    /// Reads rules from `text`; `read_key_set` reads a `jwks=` file named on a line.
    pub fn parse(
        text: &str,
        read_key_set: &dyn Fn(&Path) -> std::io::Result<String>,
    ) -> Result<Self, RulesError> {
        let mut rules = Vec::new();
        let mut refuses_others = false;
        let mut joined = String::new();
        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            if let Some(start) = raw.strip_suffix('\\') {
                joined.push_str(start);
                continue;
            }
            let whole = std::mem::take(&mut joined) + raw;
            let raw = whole.as_str();
            let content = raw.split('#').next().unwrap_or_default().trim();
            if content.is_empty() {
                continue;
            }
            if let Some(kind) = content
                .split_whitespace()
                .next()
                .and_then(ConnectionKind::named)
            {
                if rules.len() >= MAX_RULES {
                    return Err(RulesError {
                        line,
                        message: format!("more than {MAX_RULES} rules"),
                    });
                }
                let fields =
                    fields_of(raw, true).map_err(|message| RulesError { line, message })?;
                rules.push(hba_rule(kind, &fields, line, read_key_set)?);
                refuses_others = true;
                continue;
            }
            if rules.len() >= MAX_RULES {
                return Err(RulesError {
                    line,
                    message: format!("more than {MAX_RULES} rules"),
                });
            }
            let mut words = content.split_whitespace();
            let user = words.next().unwrap_or_default();
            let Some(method) = words.next() else {
                return Err(RulesError {
                    line,
                    message: "a rule needs a user and a method".to_owned(),
                });
            };
            let found = settings(words, line)?;
            let method = method_of(method, &found, line, read_key_set)?;
            let database = found
                .get("database")
                .map(|name| (*name).to_owned())
                .filter(|name| name != "all");
            let address = match found.get("address") {
                None => None,
                Some(written) => Some(AddressRange::parse(written).ok_or_else(|| RulesError {
                    line,
                    message: format!("address={written} is not an IP address or address/prefix"),
                })?),
            };
            let options = found
                .iter()
                .filter(|(name, _)| {
                    !matches!(
                        **name,
                        "bind_password" | "radiussecrets" | "database" | "address"
                    )
                })
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            let one = |name: Option<String>| vec![name.map_or(NameMatch::All, NameMatch::Name)];
            rules.push(Rule {
                kind: ConnectionKind::Any,
                users: one((user != "all").then(|| user.to_owned())),
                databases: one(database),
                address: address.map_or(AddressMatch::Any, AddressMatch::Range),
                method,
                map: found.get("map").map(|map| (*map).to_owned()),
                client_certificate: client_certificate(found.get("clientcert").copied(), line)?,
                line,
                options,
            });
        }
        Ok(Self {
            rules,
            refuses_others,
            maps: crate::ident::UserMaps::default(),
        })
    }

    /// Every rule in the order they are tried, without passwords.
    pub fn described(&self) -> Vec<DescribedRule> {
        self.rules
            .iter()
            .map(|rule| DescribedRule {
                line: rule.line,
                kind: rule.kind.name(),
                databases: rule.databases.iter().map(NameMatch::shown).collect(),
                users: rule.users.iter().map(NameMatch::shown).collect(),
                address: match &rule.address {
                    AddressMatch::Any => None,
                    AddressMatch::Range(range) => Some(range.network.to_string()),
                    AddressMatch::Host(name) => Some(name.clone()),
                    AddressMatch::ThisMachine => Some("samehost".to_owned()),
                },
                netmask: match &rule.address {
                    AddressMatch::Range(range) => Some(range.netmask().to_string()),
                    _ => None,
                },
                method: rule.method.name(),
                options: rule.options.clone(),
            })
            .collect()
    }

    /// Reads the rule file at `path`, with `jwks=` files relative to its folder.
    pub fn load(path: &Path) -> Result<Self, RulesError> {
        let text = included(path, 0).map_err(|message| RulesError { line: 0, message })?;
        let folder = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, &|key_set| {
            std::fs::read_to_string(folder.join(key_set))
        })
    }

    /// Gives the rules the maps that their `map=` settings name.
    #[must_use]
    pub fn with_maps(mut self, maps: crate::ident::UserMaps) -> Self {
        self.maps = maps;
        self
    }

    /// The maps of [`AuthRules::with_maps`].
    pub fn maps(&self) -> &crate::ident::UserMaps {
        &self.maps
    }

    /// The SAML identity provider the first `saml` rule names, which the REST listener's sign-in
    /// pages use.
    pub fn saml(&self) -> Option<&crate::saml::SamlConfig> {
        self.rules.iter().find_map(|rule| match &rule.method {
            AuthMethod::Saml(config) => Some(config),
            _ => None,
        })
    }

    /// The key sets and policies of the `jwt` rules, in order, for clients that send a bearer
    /// token without naming a user first.
    pub fn bearer_methods(&self) -> impl Iterator<Item = (&JwtKeys, &JwtPolicy)> {
        self.rules.iter().filter_map(|rule| match &rule.method {
            AuthMethod::Jwt { keys, policy } | AuthMethod::OAuthBearer { keys, policy, .. } => {
                Some((keys, policy))
            }
            _ => None,
        })
    }

    /// The method for `user` when neither the database nor the client's address is known: the
    /// first rule for the user that names neither `database=` nor `address=`.
    pub fn method_for(&self, user: &str) -> &AuthMethod {
        self.method_for_connection(user, None, None)
    }

    /// The method for `user` logging in to `database` from `address` (`None` on the local
    /// socket), when nothing is known of the roles the user is a member of.
    pub fn method_for_connection(
        &self,
        user: &str,
        database: Option<&str>,
        address: Option<IpAddr>,
    ) -> &AuthMethod {
        self.chosen_for(&SignIn {
            user,
            database,
            address,
            encrypted: false,
            is_member: &|_| false,
            matcher: None,
        })
        .method
    }

    /// The first rule that is for `sign_in`. Without one, the stored password is asked for, or, in a
    /// file written as `pg_hba.conf`, nobody gets in.
    pub fn chosen_for(&self, sign_in: &SignIn<'_>) -> ChosenRule<'_> {
        let otherwise = match self.refuses_others {
            true => &AuthMethod::Reject,
            false => &AuthMethod::ScramSha256,
        };
        match self.rules.iter().find(|rule| rule.applies(sign_in)) {
            Some(rule) => ChosenRule {
                method: &rule.method,
                map: rule.map.as_deref(),
                client_certificate: rule.client_certificate,
            },
            None => ChosenRule {
                method: otherwise,
                map: None,
                client_certificate: None,
            },
        }
    }
}

/// The text of the rule file at `path` with the files its `include`, `include_if_exists` and
/// `include_dir` lines name in their place.
fn included(path: &Path, depth: usize) -> Result<String, String> {
    const DEEPEST: usize = 10;
    if depth > DEEPEST {
        return Err(format!(
            "{} is included more than {DEEPEST} files deep",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let folder = path.parent().unwrap_or(Path::new("."));
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let words = words_of(line)?;
        let (directive, target) = match words.as_slice() {
            [directive, target] if !directive.quoted => {
                (directive.text.as_str(), folder.join(&target.text))
            }
            _ => ("", std::path::PathBuf::new()),
        };
        match directive {
            "include" => out.push_str(&included(&target, depth + 1)?),
            "include_if_exists" => {
                if target.exists() {
                    out.push_str(&included(&target, depth + 1)?);
                }
            }
            "include_dir" => {
                let entries = std::fs::read_dir(&target)
                    .map_err(|error| format!("cannot read {}: {error}", target.display()))?;
                let mut files: Vec<_> = entries
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .filter(|file| {
                        file.extension()
                            .is_some_and(|extension| extension == "conf")
                            && !file
                                .file_name()
                                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
                    })
                    .collect();
                files.sort();
                for file in files {
                    out.push_str(&included(&file, depth + 1)?);
                }
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_files(_: &Path) -> std::io::Result<String> {
        Err(std::io::Error::other("no files in this test"))
    }

    #[test]
    fn the_first_matching_rule_wins_and_others_use_scram() {
        let rules = AuthRules::parse(
            "# directory users\nada ldap server=ldap:389 prefix=uid= suffix=,dc=x\nmallory reject\n",
            &no_files,
        )
        .unwrap();
        assert!(
            matches!(rules.method_for("ada"), AuthMethod::Ldap(config) if config.prefix == "uid=")
        );
        assert!(matches!(rules.method_for("mallory"), AuthMethod::Reject));
        assert!(matches!(rules.method_for("grace"), AuthMethod::ScramSha256));
        let everyone = AuthRules::parse("all reject\nada scram-sha-256", &no_files).unwrap();
        assert!(matches!(everyone.method_for("ada"), AuthMethod::Reject));
    }

    #[test]
    fn rules_can_name_a_database_and_an_address_range() {
        let rules = AuthRules::parse(
            "all reject address=203.0.113.0/24\nada apikey database=reports\nada ldap server=ldap:389 prefix=uid= suffix=,dc=x address=10.0.0.0/8\n",
            &no_files,
        )
        .unwrap();
        let office: IpAddr = "10.1.2.3".parse().unwrap();
        let outside: IpAddr = "203.0.113.7".parse().unwrap();
        let mapped: IpAddr = "::ffff:203.0.113.9".parse().unwrap();
        assert!(matches!(
            rules.method_for_connection("ada", Some("reports"), Some(office)),
            AuthMethod::ApiKey
        ));
        assert!(matches!(
            rules.method_for_connection("ada", Some("shop"), Some(office)),
            AuthMethod::Ldap(_)
        ));
        assert!(matches!(
            rules.method_for_connection("ada", Some("shop"), None),
            AuthMethod::ScramSha256
        ));
        assert!(matches!(
            rules.method_for_connection("ada", Some("reports"), Some(outside)),
            AuthMethod::Reject
        ));
        assert!(matches!(
            rules.method_for_connection("grace", None, Some(mapped)),
            AuthMethod::Reject
        ));
        assert!(matches!(rules.method_for("ada"), AuthMethod::ScramSha256));
        assert!(AuthRules::parse("ada reject address=10.0.0.0/33", &no_files).is_err());
        assert!(AuthRules::parse("ada reject address=nowhere", &no_files).is_err());
    }

    fn chosen<'r>(
        rules: &'r AuthRules,
        user: &str,
        database: &str,
        address: Option<&str>,
        encrypted: bool,
    ) -> ChosenRule<'r> {
        rules.chosen_for(&SignIn {
            user,
            database: Some(database),
            address: address.map(|address| address.parse().unwrap()),
            encrypted,
            is_member: &|role| role == "staff" && user == "grace",
            matcher: Some(|pattern, text| {
                Ok((pattern == "^app_" && text.starts_with("app_")).then(Vec::new))
            }),
        })
    }

    #[test]
    fn a_pg_hba_file_is_read_as_postgresql_reads_it() {
        let rules = AuthRules::parse(
            "# TYPE  DATABASE        USER            ADDRESS                 METHOD\n\
             local   all             postgres                                peer map=admins\n\
             local   sameuser        all                                     md5\n\
             hostssl all             +staff          0.0.0.0/0               cert clientcert=verify-full\n\
             host    shop,\"my db\"  /^app_          10.0.0.0  255.0.0.0     scram-sha-256\n\
             host    all             all             127.0.0.1/32            trust\n\
             host    all             ada             all \\\n    radius radiusservers=\"one,two\" radiussecrets=s3cret\n\
             hostnossl all           all             all                     reject\n",
            &no_files,
        )
        .unwrap();
        let peer = chosen(&rules, "postgres", "x", None, false);
        assert!(matches!(peer.method, AuthMethod::Peer) && peer.map == Some("admins"));
        assert!(matches!(
            chosen(&rules, "ada", "ada", None, false).method,
            AuthMethod::ScramSha256
        ));
        assert!(matches!(
            chosen(&rules, "ada", "shop", None, false).method,
            AuthMethod::Reject
        ));
        let cert = chosen(&rules, "grace", "x", Some("192.0.2.1"), true);
        assert!(matches!(cert.method, AuthMethod::Certificate));
        assert_eq!(cert.client_certificate, Some(ClientCertificate::NamesUser));
        assert!(matches!(
            chosen(&rules, "app_web", "my db", Some("10.9.8.7"), false).method,
            AuthMethod::ScramSha256
        ));
        assert!(matches!(
            chosen(&rules, "app_web", "other", Some("10.9.8.7"), false).method,
            AuthMethod::Reject
        ));
        assert!(matches!(
            chosen(&rules, "eve", "x", Some("127.0.0.1"), false).method,
            AuthMethod::Trust
        ));
        let AuthMethod::Radius(config) =
            chosen(&rules, "ada", "x", Some("192.0.2.1"), false).method
        else {
            panic!("ada signs in by RADIUS");
        };
        assert_eq!(config.servers.len(), 2);
        assert_eq!(config.servers[1].secret, "s3cret");
        assert!(matches!(
            chosen(&rules, "eve", "x", Some("192.0.2.1"), true).method,
            AuthMethod::Reject
        ));
        let described = rules.described();
        assert_eq!(described[3].databases, ["shop", "my db"]);
        assert_eq!(described[3].netmask.as_deref(), Some("255.0.0.0"));
        assert!(
            described
                .iter()
                .all(|rule| rule.options.iter().all(|option| !option.contains("s3cret")))
        );
    }

    #[test]
    fn lines_a_pg_hba_file_may_not_have_are_errors() {
        for text in [
            "local all all",
            "host all all 10.0.0.1 trust",
            "host all all 10.0.0.1 255.0.255.0 trust",
            "host all all 10.0.0.0/40 trust",
            "host all all all peer",
            "host all all all pam",
            "host all \"ada all trust",
            "host all all all radius radiusservers=a,b radiussecrets=x,y,z",
        ] {
            assert_eq!(
                AuthRules::parse(text, &no_files).unwrap_err().line,
                1,
                "{text}"
            );
        }
    }

    #[test]
    fn bad_lines_name_their_number() {
        for (text, line) in [
            ("ada", 1),
            ("\nada kerberos", 2),
            ("ada ldap", 1),
            ("ada ldap server", 1),
            ("ada jwt jwks=k.json issuer=i audience=a", 1),
            ("ada ldap server=x timeout=soon", 1),
        ] {
            assert_eq!(
                AuthRules::parse(text, &no_files).unwrap_err().line,
                line,
                "{text}"
            );
        }
    }
}
