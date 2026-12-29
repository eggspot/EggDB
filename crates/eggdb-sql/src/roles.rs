use crate::ast::{Name, Statement};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::session::QueryResult;
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use eggdb_auth::scram::parse_scram_verifier;
use eggdb_crypto::{base64_encode, hmac_sha256, pbkdf2_hmac_sha256, sha256};
use std::collections::BTreeSet;

pub(crate) const ROLE_SPACE: u8 = 0x11;
pub(crate) const GRANT_SPACE: u8 = 0x12;
pub(crate) const DENY_SPACE: u8 = 0x18;
pub(crate) const GRANT_OPTION_SPACE: u8 = 0x1C;
pub(crate) const OWNER_SPACE: u8 = 0x1E;
pub(crate) const ROLE_LIMIT_SPACE: u8 = 0x20;
const RECORD_VERSION: u8 = 1;
const LOGIN: u8 = 1;
const SUPERUSER: u8 = 2;
const CREATE_DATABASE: u8 = 4;
const BYPASS_ROW_SECURITY: u8 = 8;
pub(crate) const SCRAM_ITERATIONS: u32 = 4096;
const SCRAM_SALT_BYTES: usize = 16;
const MAX_MEMBERSHIP_DEPTH: usize = 32;
const MAX_NAME_BYTES: usize = 63;

pub(crate) const PUBLIC: &str = "public";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Privilege {
    Select,
    Insert,
    Update,
    Delete,
    Truncate,
    References,
    Trigger,
}

impl Privilege {
    pub(crate) const ALL: [Self; 7] = [
        Self::Select,
        Self::Insert,
        Self::Update,
        Self::Delete,
        Self::Truncate,
        Self::References,
        Self::Trigger,
    ];

    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Truncate => "truncate",
            Self::References => "references",
            Self::Trigger => "trigger",
        }
    }

    pub(crate) fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct RoleOptions {
    pub(crate) login: Option<bool>,
    pub(crate) superuser: Option<bool>,
    pub(crate) create_database: Option<bool>,
    pub(crate) bypass_row_security: Option<bool>,
    pub(crate) password: Option<Option<String>>,
    pub(crate) member_of: Vec<String>,
    pub(crate) limits: RoleLimitChanges,
    pub(crate) account: accounts::AccountChanges,
}

/// The resource limits an account's `CREATE USER` or `ALTER USER ... WITH` names (MySQL's
/// `MAX_QUERIES_PER_HOUR` and `MAX_UPDATES_PER_HOUR`, D1204): `Some(0)` removes a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RoleLimitChanges {
    pub(crate) queries_per_hour: Option<u32>,
    pub(crate) updates_per_hour: Option<u32>,
    pub(crate) connections: Option<u32>,
    pub(crate) connections_per_hour: Option<u32>,
}

/// A role's resource limits; 0 means none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RoleLimits {
    pub(crate) queries_per_hour: u32,
    pub(crate) updates_per_hour: u32,
    pub(crate) connections: u32,
    pub(crate) connections_per_hour: u32,
}

const HIDDEN_SECRET: &str = "***";

impl std::fmt::Debug for RoleOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RoleOptions")
            .field("login", &self.login)
            .field("superuser", &self.superuser)
            .field("create_database", &self.create_database)
            .field(
                "password",
                &self
                    .password
                    .as_ref()
                    .map(|password| password.as_ref().map(|_| HIDDEN_SECRET)),
            )
            .field("member_of", &self.member_of)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RoleStatement {
    Create {
        name: Name,
        options: RoleOptions,
        if_not_exists: bool,
    },
    Alter {
        name: Name,
        options: RoleOptions,
    },
    Drop {
        names: Vec<Name>,
        if_exists: bool,
    },
    Privileges {
        granting: bool,
        privileges: Vec<Privilege>,
        columns: Vec<(Privilege, Vec<Name>)>,
        tables: Vec<Name>,
        reach: SchemaReach,
        grantees: Vec<String>,
        grant_option: bool,
        terms: GrantTerms,
    },
    Deny {
        privileges: Vec<Privilege>,
        columns: Vec<(Privilege, Vec<Name>)>,
        tables: Vec<Name>,
        reach: SchemaReach,
        grantees: Vec<String>,
    },
    ObjectPrivileges {
        granting: bool,
        grant_option: bool,
        kind: ObjectKind,
        privileges: Vec<ObjectPrivilege>,
        objects: Vec<String>,
        reach: SchemaReach,
        grantees: Vec<String>,
        terms: GrantTerms,
    },
    DefaultPrivileges(DefaultPrivilegeChange),
    OwnerTo {
        kind: ObjectKind,
        name: Name,
        owner: String,
        if_exists: bool,
        tag: &'static str,
    },
    ReassignOwned {
        from: Vec<String>,
        to: String,
    },
    DropOwned {
        roles: Vec<String>,
    },
    Membership {
        granting: bool,
        roles: Vec<String>,
        members: Vec<String>,
        /// Whether the right to grant the roles is given or taken too.
        admin_option: bool,
    },
    SetRole {
        role: Option<String>,
        reset: bool,
    },
    /// MySQL's `SET ROLE`: which of the session's roles are active.
    ActivateRoles(ActivatedRoles),
    /// MySQL's `SET DEFAULT ROLE`.
    DefaultRoles {
        users: Vec<String>,
        roles: accounts::DefaultRoles,
    },
    /// Oracle's `CREATE PROFILE` and `ALTER PROFILE`.
    ChangeProfile {
        name: String,
        creating: bool,
        policy: accounts::PasswordPolicy,
    },
    DropProfile {
        name: String,
        cascade: bool,
    },
    Settings(RoleSettingStatement),
}

/// The roles `SET ROLE` makes active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActivatedRoles {
    Default,
    None,
    AllBut(Vec<String>),
    Named(Vec<String>),
}

/// The objects a `GRANT` reaches without naming them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SchemaReach {
    /// `ON ALL TABLES IN SCHEMA`: those the schemas hold now.
    pub(crate) existing_in: Vec<String>,
    /// `ON EVERY TABLE IN {SCHEMA s | DATABASE}`, MySQL's `ON shop.*` and `*.*` and SQL Server's
    /// `ON SCHEMA::shop`: every one of the schema, now and later; an empty name is every schema.
    pub(crate) whole: Vec<String>,
    /// Whether the privileges on whole schemas include creating objects there.
    pub(crate) creates: bool,
    /// Whether they include running the routines there.
    pub(crate) executes: bool,
}

impl RoleStatement {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::Create { .. } => "CREATE ROLE",
            Self::Settings(statement) if statement.for_the_server => "ALTER SYSTEM",
            Self::Settings(statement) if statement.written_as_alter_database => "ALTER DATABASE",
            Self::Alter { .. } | Self::Settings(_) => "ALTER ROLE",
            Self::Drop { .. } => "DROP ROLE",
            Self::Privileges { granting: true, .. }
            | Self::Membership { granting: true, .. }
            | Self::ObjectPrivileges { granting: true, .. } => "GRANT",
            Self::Privileges { .. } | Self::Membership { .. } | Self::ObjectPrivileges { .. } => {
                "REVOKE"
            }
            Self::Deny { .. } => "DENY",
            Self::DefaultPrivileges(_) => "ALTER DEFAULT PRIVILEGES",
            Self::OwnerTo { tag, .. } => *tag,
            Self::ReassignOwned { .. } => "REASSIGN OWNED",
            Self::DropOwned { .. } => "DROP OWNED",
            Self::SetRole { reset: true, .. } => "RESET",
            Self::SetRole { .. } | Self::ActivateRoles(_) => "SET",
            Self::DefaultRoles { .. } => "SET DEFAULT ROLE",
            Self::ChangeProfile { creating: true, .. } => "CREATE PROFILE",
            Self::ChangeProfile { .. } => "ALTER PROFILE",
            Self::DropProfile { .. } => "DROP PROFILE",
        }
    }

    pub(crate) fn tables_mut(&mut self) -> &mut [Name] {
        match self {
            Self::Privileges { tables, .. } | Self::Deny { tables, .. } => tables,
            _ => &mut [],
        }
    }
}

/// A role as the catalog keeps it. Its `Debug` output shows whether the role has a password,
/// never its verifier.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredRole {
    /// The role's name.
    pub name: String,
    /// Whether the role may log in.
    pub login: bool,
    /// Whether the role bypasses every privilege check.
    pub superuser: bool,
    /// Whether the role may create databases (`CREATEDB`).
    pub create_database: bool,
    /// Whether row security policies leave the role's reads and writes alone (`BYPASSRLS`).
    pub bypass_row_security: bool,
    /// The SCRAM-SHA-256 verifier in PostgreSQL's `pg_authid.rolpassword` form
    /// (`SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`), when the role has a password.
    pub scram_verifier: Option<String>,
    /// The roles this role is a member of.
    pub member_of: Vec<String>,
}

impl std::fmt::Debug for StoredRole {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredRole")
            .field("name", &self.name)
            .field("login", &self.login)
            .field("superuser", &self.superuser)
            .field("create_database", &self.create_database)
            .field("bypass_row_security", &self.bypass_row_security)
            .field(
                "scram_verifier",
                &self.scram_verifier.as_ref().map(|_| HIDDEN_SECRET),
            )
            .field("member_of", &self.member_of)
            .finish()
    }
}

fn role_key(name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(ROLE_SPACE);
    key.extend_from_slice(name.as_bytes());
    key
}

fn grant_prefix(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(GRANT_SPACE);
    key.extend_from_slice(table.as_bytes());
    key.push(0);
    key
}

fn grant_key(table: &str, grantee: &str) -> Vec<u8> {
    let mut key = grant_prefix(table);
    key.extend_from_slice(grantee.as_bytes());
    key
}

fn grant_option_key(table: &str, grantee: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(GRANT_OPTION_SPACE);
    key.extend_from_slice(table.as_bytes());
    key.push(0);
    key.extend_from_slice(grantee.as_bytes());
    key
}

fn role_limit_key(role: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(ROLE_LIMIT_SPACE);
    key.extend_from_slice(role.as_bytes());
    key
}

/// The resource limits stored for `role` (D1204).
pub(crate) fn role_limits(reader: &dyn KeyValueRead, role: &str) -> SqlResult<RoleLimits> {
    let count = |rest: &[u8], at: usize| {
        rest.get(at..at + 4)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .map_or(0, u32::from_be_bytes)
    };
    match reader.get(&role_limit_key(role))?.as_deref() {
        Some([RECORD_VERSION, rest @ ..]) if rest.len() == 8 || rest.len() == 16 => {
            Ok(RoleLimits {
                queries_per_hour: count(rest, 0),
                updates_per_hour: count(rest, 4),
                connections: count(rest, 8),
                connections_per_hour: count(rest, 12),
            })
        }
        Some(_) => Err(crate::encoding::corrupt("role limits")),
        None => Ok(RoleLimits::default()),
    }
}

fn change_role_limits(
    writer: &mut dyn KeyValueWrite,
    role: &str,
    changes: RoleLimitChanges,
) -> SqlResult<()> {
    if changes == RoleLimitChanges::default() {
        return Ok(());
    }
    let mut limits = role_limits(writer, role)?;
    if let Some(queries) = changes.queries_per_hour {
        limits.queries_per_hour = queries;
    }
    if let Some(updates) = changes.updates_per_hour {
        limits.updates_per_hour = updates;
    }
    if let Some(connections) = changes.connections {
        limits.connections = connections;
    }
    if let Some(connections) = changes.connections_per_hour {
        limits.connections_per_hour = connections;
    }
    if limits == RoleLimits::default() {
        return writer.delete(&role_limit_key(role)).map(|_| ());
    }
    let mut value = vec![RECORD_VERSION];
    value.extend_from_slice(&limits.queries_per_hour.to_be_bytes());
    value.extend_from_slice(&limits.updates_per_hour.to_be_bytes());
    value.extend_from_slice(&limits.connections.to_be_bytes());
    value.extend_from_slice(&limits.connections_per_hour.to_be_bytes());
    writer.put(&role_limit_key(role), &value)
}

fn owner_key(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(OWNER_SPACE);
    key.extend_from_slice(table.as_bytes());
    key
}

/// The name grants on every table of `schema`, or of every schema when it is empty, are stored
/// under. No table can have it: an identifier never holds the character it begins with.
pub(crate) fn wide_name(schema: &str) -> String {
    format!("{WIDE_MARK}{schema}")
}

/// The schema a grant stored under `name` reaches as a whole; empty for every schema.
pub(crate) fn wide_schema(name: &str) -> Option<&str> {
    name.strip_prefix(WIDE_MARK)
}

const WIDE_MARK: char = '\u{1}';

/// The stored role that owns `table` (`ALTER TABLE ... OWNER TO`, D1192); None while the
/// session's user, a superuser, owns it.
pub(crate) fn owner_of(reader: &dyn KeyValueRead, table: &str) -> SqlResult<Option<String>> {
    match reader.get(&owner_key(table))?.as_deref() {
        Some([RECORD_VERSION, name @ ..]) => std::str::from_utf8(name)
            .map(|name| Some(name.to_owned()))
            .map_err(|_| crate::encoding::corrupt("owner")),
        Some(_) => Err(crate::encoding::corrupt("owner")),
        None => Ok(None),
    }
}

/// Moves `from`'s owner, grant options and denials to `to`, when a table is renamed.
pub(super) fn move_table_records(
    writer: &mut dyn KeyValueWrite,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    if let Some(value) = writer.get(&owner_key(from))? {
        writer.delete(&owner_key(from))?;
        writer.put(&owner_key(to), &value)?;
    }
    for space in [DENY_SPACE, GRANT_OPTION_SPACE] {
        let mut prefix = NAMESPACE.to_vec();
        prefix.push(space);
        prefix.extend_from_slice(from.as_bytes());
        prefix.push(0);
        let mut moved = Vec::new();
        writer.scan(
            &prefix,
            &prefix_end(&prefix),
            ScanDirection::Forward,
            &mut |key, value| {
                moved.push((key.to_vec(), value.to_vec()));
                Ok(true)
            },
        )?;
        for (key, value) in moved {
            let grantee = &key[prefix.len()..];
            let mut target = NAMESPACE.to_vec();
            target.push(space);
            target.extend_from_slice(to.as_bytes());
            target.push(0);
            target.extend_from_slice(grantee);
            writer.delete(&key)?;
            writer.put(&target, &value)?;
        }
    }
    Ok(())
}

fn owned_by(reader: &dyn KeyValueRead, held: &BTreeSet<String>, table: &str) -> SqlResult<bool> {
    Ok(owner_of(reader, table)?.is_some_and(|owner| held.contains(&owner)))
}

/// The privileges `grantee` may grant on to others on `table` (`WITH GRANT OPTION`).
pub(crate) fn grant_option_bits(
    reader: &dyn KeyValueRead,
    table: &str,
    grantee: &str,
) -> SqlResult<u8> {
    privilege_bits(reader, &grant_option_key(table, grantee), "grant option")
}

fn deny_key(table: &str, grantee: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(DENY_SPACE);
    key.extend_from_slice(table.as_bytes());
    key.push(0);
    key.extend_from_slice(grantee.as_bytes());
    key
}

fn privilege_bits(reader: &dyn KeyValueRead, key: &[u8], what: &str) -> SqlResult<u8> {
    match reader.get(key)?.as_deref() {
        Some([RECORD_VERSION, held]) => Ok(*held),
        Some(_) => Err(crate::encoding::corrupt(what)),
        None => Ok(0),
    }
}

fn store_bits(writer: &mut dyn KeyValueWrite, key: &[u8], bits: u8) -> SqlResult<()> {
    if bits == 0 {
        writer.delete(key)?;
    } else {
        writer.put(key, &[RECORD_VERSION, bits])?;
    }
    Ok(())
}

/// Whether one of the `held` roles is denied `privilege` on `table` (SQL Server's `DENY`),
/// which wins over every grant.
pub(crate) fn denied(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    table: &str,
    privilege: Privilege,
) -> SqlResult<bool> {
    let wide = [wide_name(crate::schemas::schema_of(table)), wide_name("")];
    for role in held {
        for name in std::iter::once(table).chain(wide.iter().map(String::as_str)) {
            if privilege_bits(reader, &deny_key(name, role), "deny")? & privilege.bit() != 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn encode_role(role: &StoredRole) -> Vec<u8> {
    let mut out = vec![RECORD_VERSION];
    out.push(
        if role.login { LOGIN } else { 0 }
            | if role.superuser { SUPERUSER } else { 0 }
            | if role.create_database {
                CREATE_DATABASE
            } else {
                0
            }
            | if role.bypass_row_security {
                BYPASS_ROW_SECURITY
            } else {
                0
            },
    );
    put_text(&mut out, role.scram_verifier.as_deref().unwrap_or(""));
    out.extend_from_slice(&(role.member_of.len() as u32).to_le_bytes());
    for parent in &role.member_of {
        put_text(&mut out, parent);
    }
    out
}

fn corrupt_role() -> SqlError {
    crate::encoding::corrupt("role")
}

fn read_u32(bytes: &[u8], at: &mut usize) -> SqlResult<u32> {
    let word = bytes.get(*at..*at + 4).ok_or_else(corrupt_role)?;
    *at += 4;
    Ok(u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
}

fn read_text(bytes: &[u8], at: &mut usize) -> SqlResult<String> {
    let length = read_u32(bytes, at)? as usize;
    let text = bytes
        .get(*at..at.checked_add(length).ok_or_else(corrupt_role)?)
        .ok_or_else(corrupt_role)?;
    *at += length;
    String::from_utf8(text.to_vec()).map_err(|_| corrupt_role())
}

fn decode_role(name: &str, bytes: &[u8]) -> SqlResult<StoredRole> {
    let [RECORD_VERSION, flags, ..] = bytes else {
        return Err(corrupt_role());
    };
    let mut at = 2;
    let verifier = read_text(bytes, &mut at)?;
    let count = read_u32(bytes, &mut at)? as usize;
    if count > bytes.len() {
        return Err(corrupt_role());
    }
    let mut member_of = Vec::with_capacity(count);
    for _ in 0..count {
        member_of.push(read_text(bytes, &mut at)?);
    }
    if at != bytes.len() {
        return Err(corrupt_role());
    }
    Ok(StoredRole {
        name: name.to_owned(),
        login: flags & LOGIN != 0,
        superuser: flags & SUPERUSER != 0,
        create_database: flags & CREATE_DATABASE != 0,
        bypass_row_security: flags & BYPASS_ROW_SECURITY != 0,
        scram_verifier: (!verifier.is_empty()).then_some(verifier),
        member_of,
    })
}

/// The stored role named `name`, if there is one.
pub fn stored_role(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<StoredRole>> {
    reader
        .get(&role_key(name))?
        .map(|bytes| decode_role(name, &bytes))
        .transpose()
}

/// Every stored role, in name order.
pub fn stored_roles(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredRole>> {
    let prefix = role_key("");
    let mut roles = Vec::new();
    let mut failure = None;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let decoded = std::str::from_utf8(&key[prefix.len()..])
                .map_err(|_| corrupt_role())
                .and_then(|name| decode_role(name, value));
            match decoded {
                Ok(role) => {
                    roles.push(role);
                    Ok(true)
                }
                Err(error) => {
                    failure = Some(error);
                    Ok(false)
                }
            }
        },
    )?;
    failure.map_or(Ok(roles), Err)
}

/// Derives the SCRAM-SHA-256 verifier of `password` in `pg_authid.rolpassword`'s form, with a
/// fresh random salt.
pub(crate) fn scram_verifier_text(password: &str) -> SqlResult<String> {
    if password.starts_with("SCRAM-SHA-256$") {
        parse_scram_verifier(password).ok_or_else(|| {
            SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "the password looks like a SCRAM-SHA-256 verifier but is not a valid one",
            )
        })?;
        return Ok(password.to_owned());
    }
    let mut salt = [0u8; SCRAM_SALT_BYTES];
    crate::random::fill(&mut salt)?;
    let mut salted = [0u8; 32];
    let password = eggdb_text::saslprep(password);
    pbkdf2_hmac_sha256(password.as_bytes(), &salt, SCRAM_ITERATIONS, &mut salted);
    let stored_key = sha256(&hmac_sha256(&salted, b"Client Key"));
    let server_key = hmac_sha256(&salted, b"Server Key");
    Ok(format!(
        "SCRAM-SHA-256${SCRAM_ITERATIONS}:{}${}:{}",
        base64_encode(&salt),
        base64_encode(&stored_key),
        base64_encode(&server_key)
    ))
}

fn checked_name(name: &Name) -> SqlResult<()> {
    if name.text.is_empty() || name.text.len() > MAX_NAME_BYTES || name.text.contains('\0') {
        return Err(SqlError::new(
            SqlState::INVALID_NAME,
            format!("invalid role name \"{}\"", name.text.escape_default()),
        )
        .at(name.position));
    }
    if name.text == PUBLIC {
        return Err(
            SqlError::new(SqlState::RESERVED_NAME, "role name \"public\" is reserved")
                .at(name.position),
        );
    }
    Ok(())
}

fn missing_role(name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("role \"{name}\" does not exist"),
    )
}

/// What passwordcheck asks of a new password, when a preload library setting names it.
fn check_password(settings: &Settings, role: &str, password: &str) -> SqlResult<()> {
    let is_loaded = [
        "shared_preload_libraries",
        "session_preload_libraries",
        "local_preload_libraries",
    ]
    .iter()
    .any(|list| {
        settings.replaced_value(list).is_some_and(|names| {
            names.split(',').any(|name| {
                name.trim().trim_matches('"').rsplit('/').next() == Some("passwordcheck")
            })
        })
    });
    if !is_loaded {
        return Ok(());
    }
    let refused = |message: &str| Err(SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message));
    if password.starts_with("SCRAM-SHA-256$") {
        let is_role_name = eggdb_auth::scram::ScramVerifier::from_stored(password)
            .is_some_and(|verifier| verifier.matches_password(role.as_bytes()));
        return if is_role_name {
            refused("password must not equal user name")
        } else {
            Ok(())
        };
    }
    let least = settings
        .replaced_value("passwordcheck.min_password_length")
        .and_then(|text| text.parse().ok())
        .unwrap_or(LEAST_CHECKED_PASSWORD);
    if password.chars().count() < least {
        return refused("password is too short");
    }
    if password.contains(role) {
        return refused("password must not contain user name");
    }
    let has_letter = password.chars().any(char::is_alphabetic);
    let has_other = password.chars().any(|character| !character.is_alphabetic());
    if !has_letter || !has_other {
        return refused("password must contain both letters and nonletters");
    }
    Ok(())
}

/// The least time a failed sign-in waits before it is answered: `auth_delay.milliseconds`, as
/// `ALTER SYSTEM` set it.
pub fn failed_sign_in_delay(reader: &dyn KeyValueRead) -> std::time::Duration {
    let millis = role_settings::server_settings(reader)
        .ok()
        .and_then(|settings| {
            settings
                .into_iter()
                .find(|(name, _)| name == "auth_delay.milliseconds")
        })
        .and_then(|(_, value)| crate::session::milliseconds_setting(&value))
        .unwrap_or(0);
    std::time::Duration::from_millis(millis.unsigned_abs())
}

const LEAST_CHECKED_PASSWORD: usize = 8;

fn apply_options(
    settings: &Settings,
    role: &mut StoredRole,
    options: &RoleOptions,
) -> SqlResult<()> {
    if let Some(login) = options.login {
        role.login = login;
    }
    if let Some(superuser) = options.superuser {
        role.superuser = superuser;
    }
    if let Some(create_database) = options.create_database {
        role.create_database = create_database;
    }
    if let Some(bypass) = options.bypass_row_security {
        role.bypass_row_security = bypass;
    }
    if let Some(password) = &options.password {
        if let Some(password) = password {
            check_password(settings, &role.name, password)?;
        }
        role.scram_verifier = password.as_deref().map(scram_verifier_text).transpose()?;
    }
    Ok(())
}

fn require_superuser(settings: &Settings, what: &str) -> SqlResult<()> {
    if settings.checked_role.is_some() {
        return Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to {what}"),
        )
        .with_hint("Only a superuser may manage roles and privileges."));
    }
    Ok(())
}

/// Who the session grants `bits` on `place` as: the owner for a superuser, else itself or a role
/// it belongs to that may. `GRANTED BY` names one of those roles.
fn session_grantor(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    owner: Option<&str>,
    place: Place<'_>,
    bits: u8,
    terms: &GrantTerms,
) -> SqlResult<String> {
    let grantor = match (settings.checked_role.as_deref(), &terms.granted_by) {
        (None, None) => Some(grantors::OWNER_GRANTS.to_owned()),
        (None, Some(by)) => {
            let is_superuser = stored_role(reader, by)?.is_none_or(|role| role.superuser);
            match is_superuser {
                true => Some(grantors::OWNER_GRANTS.to_owned()),
                false => grantors::grantor_of(reader, by, owner, place, bits)?,
            }
        }
        (Some(role), Some(by)) if !role_closure(reader, role)?.contains(by) => None,
        (Some(_), Some(by)) => grantors::grantor_of(reader, by, owner, place, bits)?,
        (Some(role), None) => grantors::grantor_of(reader, role, owner, place, bits)?,
    };
    grantor.ok_or_else(|| match place {
        Place::Relation(name) | Place::Column(name, _) => permission_denied(name),
        Place::Object(kind, name) => SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!(
                "permission denied for {} {}",
                kind.keyword(),
                crate::schemas::display(name)
            ),
        ),
    })
}

/// The tables and views `schemas` hold now.
fn relations_in(reader: &dyn KeyValueRead, schemas: &[String]) -> SqlResult<Vec<Name>> {
    let mut found = Vec::new();
    for schema in schemas {
        if !crate::schemas::schema_exists(reader, schema)? {
            return Err(crate::schemas::missing_schema(
                schema,
                crate::dialect::Dialect::PostgreSql,
            ));
        }
        found.extend(
            crate::schemas::contents(reader, schema, usize::MAX)?
                .relations
                .into_iter()
                .map(|text| Name { text, position: 0 }),
        );
    }
    Ok(found)
}

/// Checks what a schema-wide `GRANT` or `REVOKE` asks: only a superuser, or the owner of the
/// schema, may reach tables that do not exist yet.
fn check_whole_schemas(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    schemas: &[String],
) -> SqlResult<()> {
    let Some(role) = settings.checked_role.as_deref() else {
        return Ok(());
    };
    let held = role_closure(reader, role)?;
    for schema in schemas {
        if schema.is_empty() || !owns_object(reader, &held, ObjectKind::Schema, schema)? {
            return Err(must_be_owner(ObjectKind::Schema, schema));
        }
    }
    Ok(())
}

pub(crate) fn run(
    writer: &mut dyn KeyValueWrite,
    tables: &mut crate::execute::TableCache,
    settings: &Settings,
    statement: &RoleStatement,
) -> SqlResult<QueryResult> {
    let tag = statement.tag();
    let decides_itself = match (statement, settings.checked_role.as_deref()) {
        (
            RoleStatement::Privileges { .. }
            | RoleStatement::ObjectPrivileges { .. }
            | RoleStatement::DefaultPrivileges(_)
            | RoleStatement::OwnerTo { .. }
            | RoleStatement::ReassignOwned { .. }
            | RoleStatement::DropOwned { .. },
            _,
        ) => true,
        (statement, Some(role)) if may_manage(writer, statement, role)? => true,
        (RoleStatement::Settings(statement), Some(role)) => {
            role_settings::may_change(writer, statement, role)?
        }
        _ => false,
    };
    if !decides_itself {
        require_superuser(settings, &tag.to_ascii_lowercase())?;
    }
    match statement {
        RoleStatement::Create {
            name,
            options,
            if_not_exists,
        } => {
            checked_name(name)?;
            if stored_role(writer, &name.text)?.is_some() {
                if *if_not_exists {
                    return Ok(QueryResult::command(tag));
                }
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("role \"{}\" already exists", name.text),
                )
                .at(name.position));
            }
            let mut role = StoredRole {
                name: name.text.clone(),
                login: false,
                superuser: false,
                create_database: false,
                bypass_row_security: false,
                scram_verifier: None,
                member_of: Vec::new(),
            };
            check_new_attributes(writer, settings, options)?;
            apply_options(settings, &mut role, options)?;
            accounts::apply(writer, &mut role, options, None, true)?;
            for parent in &options.member_of {
                if stored_role(writer, parent)?.is_none() {
                    return Err(missing_role(parent));
                }
                if !role.member_of.contains(parent) {
                    role.member_of.push(parent.clone());
                }
            }
            writer.put(&role_key(&role.name), &encode_role(&role))?;
            change_role_limits(writer, &role.name, options.limits)?;
            let created = std::slice::from_ref(&role.name);
            change_membership(writer, true, created, &options.account.members, false)?;
            change_membership(writer, true, created, &options.account.administrators, true)?;
        }
        RoleStatement::Alter { name, options } => {
            let mut role = stored_role(writer, &name.text)?
                .ok_or_else(|| missing_role(&name.text).at(name.position))?;
            check_new_attributes(writer, settings, options)?;
            check_old_password(settings, &role, options)?;
            let present = role.scram_verifier.clone();
            apply_options(settings, &mut role, options)?;
            accounts::apply(writer, &mut role, options, present, false)?;
            writer.put(&role_key(&role.name), &encode_role(&role))?;
            change_role_limits(writer, &role.name, options.limits)?;
        }
        RoleStatement::Drop { names, if_exists } => drop_roles(writer, names, *if_exists)?,
        RoleStatement::DefaultPrivileges(change) => {
            default_privileges::change(writer, settings.checked_role.as_deref(), change)?;
        }
        RoleStatement::OwnerTo {
            kind,
            name,
            owner,
            if_exists,
            ..
        } => {
            let Some(internal) = resolved_object(writer, *kind, &name.text)? else {
                let missing = missing_object(*kind, &name.text);
                if *if_exists {
                    return Ok(QueryResult::command(tag)
                        .with_notice(format!("NOTICE:  {}, skipping", missing.message())));
                }
                return Err(missing.at(name.position));
            };
            owners::change_owner(
                writer,
                settings.checked_role.as_deref(),
                *kind,
                &internal,
                owner,
            )
            .map_err(|error| error.at_if_unplaced(name.position))?;
        }
        RoleStatement::ReassignOwned { from, to } => {
            owners::reassign_owned(writer, settings.checked_role.as_deref(), from, to)?;
        }
        RoleStatement::DropOwned { roles } => {
            owners::require_membership(
                writer,
                settings.checked_role.as_deref(),
                roles,
                "drop objects",
            )?;
            return drop_owned::run(writer, tables, settings, roles);
        }
        RoleStatement::Settings(statement) => role_settings::change(writer, statement)?,
        RoleStatement::Deny {
            privileges,
            columns: denied_columns,
            tables,
            reach,
            grantees,
        } => {
            columns::deny_columns(writer, denied_columns, tables, grantees)?;
            let bits = privileges
                .iter()
                .fold(0u8, |bits, privilege| bits | privilege.bit());
            let whole: Vec<Name> = reach
                .whole
                .iter()
                .map(|schema| Name {
                    text: wide_name(schema),
                    position: 0,
                })
                .collect();
            for table in tables.iter().chain(&whole) {
                if wide_schema(&table.text).is_none()
                    && writer
                        .get(&crate::encoding::table_key(&table.text))?
                        .is_none()
                {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_TABLE,
                        format!("relation \"{}\" does not exist", table.text),
                    )
                    .at(table.position));
                }
                for grantee in grantees {
                    if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
                        return Err(missing_role(grantee));
                    }
                    let key = deny_key(&table.text, grantee);
                    let current = privilege_bits(writer, &key, "deny")?;
                    store_bits(writer, &key, current | bits)?;
                    let terms = GrantTerms {
                        cascade: true,
                        every_grantor: true,
                        ..GrantTerms::default()
                    };
                    grantors::apply(
                        writer,
                        GrantChange {
                            place: Place::Relation(&table.text),
                            bits,
                            granting: false,
                            grant_option: false,
                            grantor: grantors::OWNER_GRANTS,
                            terms: &terms,
                        },
                        grantee,
                    )?;
                }
            }
        }
        RoleStatement::Privileges {
            granting,
            privileges,
            columns: column_privileges,
            tables: named,
            reach,
            grantees,
            grant_option,
            terms,
        } => {
            check_whole_schemas(writer, settings, &reach.whole)?;
            let mut targets = named.clone();
            targets.extend(relations_in(writer, &reach.existing_in)?);
            targets.extend(reach.whole.iter().map(|schema| Name {
                text: wide_name(schema),
                position: 0,
            }));
            let change = PrivilegeChange {
                granting: *granting,
                grant_option: *grant_option,
                terms,
            };
            for table in &targets {
                change_privileges(writer, settings, change, privileges, table, grantees)?;
                change_named_columns(writer, settings, change, column_privileges, table, grantees)?;
            }
            change_whole_schemas(writer, change, reach, grantees)?;
        }
        RoleStatement::Membership {
            granting,
            roles,
            members,
            admin_option,
        } => change_membership(writer, *granting, roles, members, *admin_option)?,
        RoleStatement::DefaultRoles { users, roles } => {
            accounts::change_default_roles(writer, users, roles)?
        }
        RoleStatement::ChangeProfile {
            name,
            creating,
            policy,
        } => accounts::change_profile(writer, name, policy, *creating)?,
        RoleStatement::DropProfile { name, cascade } => {
            accounts::drop_profile(writer, name, *cascade)?
        }
        RoleStatement::ObjectPrivileges {
            granting,
            grant_option,
            kind,
            privileges,
            objects,
            reach,
            grantees,
            terms,
        } => {
            check_whole_schemas(writer, settings, &reach.whole)?;
            let mut stored: Vec<(String, Option<String>)> = Vec::with_capacity(objects.len());
            for object in objects {
                let internal = resolved_object(writer, *kind, object)?
                    .ok_or_else(|| missing_object(*kind, object))?;
                let owner = object_owner(writer, *kind, &internal)?;
                stored.push((object_grants::stored_name(*kind, &internal), owner));
            }
            for internal in objects_in(writer, *kind, &reach.existing_in)? {
                let owner = object_owner(writer, *kind, &internal)?;
                stored.push((object_grants::stored_name(*kind, &internal), owner));
            }
            stored.extend(reach.whole.iter().map(|schema| (wide_name(schema), None)));
            let bits = privileges
                .iter()
                .fold(0, |bits, privilege| bits | privilege.bit());
            for (object, owner) in stored {
                let grantor = match wide_schema(&object) {
                    Some(_) => grantors::OWNER_GRANTS.to_owned(),
                    None => session_grantor(
                        writer,
                        settings,
                        owner.as_deref(),
                        Place::Object(*kind, &object),
                        bits,
                        terms,
                    )?,
                };
                object_grants::change(
                    writer,
                    &ObjectChange {
                        granting: *granting,
                        grant_option: *grant_option,
                        terms,
                        grantor: &grantor,
                        kind: *kind,
                        privileges,
                        objects: std::slice::from_ref(&object),
                        grantees,
                    },
                )?;
            }
        }
        RoleStatement::SetRole { .. } | RoleStatement::ActivateRoles(_) => {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "SET ROLE reached the catalog writer",
            ));
        }
    }
    Ok(QueryResult::command(tag))
}

/// The internal name of the object `written` names, as `GRANT` and `OWNER TO` find it: along the
/// search path when it has no schema. `None` when there is none.
fn resolved_object(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    written: &str,
) -> SqlResult<Option<String>> {
    Ok(match kind {
        ObjectKind::Relation | ObjectKind::Sequence => {
            let internal = crate::schemas::resolve_relation(reader, written)?;
            let is_sequence = crate::sequences::read(reader, &internal)?.is_some();
            let is_table = kind == ObjectKind::Relation
                && reader
                    .get(&crate::encoding::table_key(&internal))?
                    .is_some();
            (is_sequence || is_table).then_some(internal)
        }
        ObjectKind::Routine => definitions::routine_on_path(reader, written)?,
        ObjectKind::Type => Some(
            crate::user_types::every_type(reader)?
                .resolve_written(written)
                .map_or_else(|| written.to_owned(), |found| found.name.clone()),
        ),
        ObjectKind::Schema => {
            crate::schemas::schema_exists(reader, written)?.then(|| written.to_owned())
        }
        ObjectKind::Database | ObjectKind::Parameter | ObjectKind::Tablespace => {
            Some(written.to_owned())
        }
    })
}

fn missing_object(kind: ObjectKind, written: &str) -> SqlError {
    let shown = crate::schemas::display(written);
    let (state, message) = match kind {
        ObjectKind::Relation | ObjectKind::Sequence => (
            SqlState::UNDEFINED_TABLE,
            format!("relation \"{shown}\" does not exist"),
        ),
        ObjectKind::Routine => (
            SqlState::UNDEFINED_FUNCTION,
            format!("function {shown} does not exist"),
        ),
        ObjectKind::Schema => (
            SqlState::INVALID_SCHEMA_NAME,
            format!("schema \"{shown}\" does not exist"),
        ),
        _ => (
            SqlState::UNDEFINED_OBJECT,
            format!("{} \"{shown}\" does not exist", kind.keyword()),
        ),
    };
    SqlError::new(state, message)
}

/// The routines or sequences `schemas` hold now (`ON ALL ROUTINES IN SCHEMA`).
fn objects_in(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    schemas: &[String],
) -> SqlResult<Vec<String>> {
    let mut found = Vec::new();
    for schema in schemas {
        if !crate::schemas::schema_exists(reader, schema)? {
            return Err(missing_object(ObjectKind::Schema, schema));
        }
        match kind {
            ObjectKind::Sequence => {
                found.extend(crate::schemas::contents(reader, schema, usize::MAX)?.sequences)
            }
            _ => found.extend(
                crate::routines::every_routine(reader)?
                    .into_iter()
                    .map(|named| named.name)
                    .filter(|name| crate::schemas::schema_of(name) == schema),
            ),
        }
    }
    Ok(found)
}

/// What `SET ROLE` changes: the role checked from now on, and whether it is a superuser.
pub(crate) struct ChosenRole {
    pub(crate) checked_role: Option<String>,
    pub(crate) superuser: bool,
}

/// Checks `SET ROLE wanted` for a session whose login is `login` (a superuser when
/// `login_superuser`): the role must exist, and the login must be a superuser or a member of
/// it, directly or through other roles.
pub(crate) fn choose_role(
    reader: &dyn KeyValueRead,
    login: &str,
    login_superuser: bool,
    wanted: &str,
) -> SqlResult<ChosenRole> {
    let Some(role) = stored_role(reader, wanted)? else {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("role \"{wanted}\" does not exist"),
        ));
    };
    if !login_superuser && !memberships(reader, login)?.contains(wanted) {
        return Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to set role \"{wanted}\""),
        ));
    }
    Ok(ChosenRole {
        checked_role: (!role.superuser).then(|| role.name.clone()),
        superuser: role.superuser,
    })
}

/// Every role `user` is a member of, directly or through others, whether or not it has their rights
/// before `SET ROLE`.
pub(crate) fn memberships(reader: &dyn KeyValueRead, user: &str) -> SqlResult<BTreeSet<String>> {
    let mut held = BTreeSet::from([user.to_owned()]);
    let mut frontier = vec![user.to_owned()];
    while let Some(name) = frontier.pop() {
        for parent in stored_role(reader, &name)?
            .map(|role| role.member_of)
            .unwrap_or_default()
        {
            if held.insert(parent.clone()) {
                frontier.push(parent);
            }
        }
    }
    Ok(held)
}

/// Whether `role`, which is no superuser, may run a statement about roles: anyone changes their own
/// password, a role with `CREATEROLE` makes and changes roles that are no superusers, and one with
/// the admin option on a role grants it.
fn may_manage(reader: &dyn KeyValueRead, statement: &RoleStatement, role: &str) -> SqlResult<bool> {
    let creates = || Ok::<bool, SqlError>(accounts::of(reader, role)?.creates_roles);
    let is_superuser = |name: &str| {
        Ok::<bool, SqlError>(stored_role(reader, name)?.is_some_and(|role| role.superuser))
    };
    Ok(match statement {
        RoleStatement::Alter { name, options } => {
            let only_password = RoleOptions {
                password: options.password.clone(),
                account: accounts::AccountChanges {
                    keeps_password: options.account.keeps_password,
                    drops_second: options.account.drops_second,
                    old_password: options.account.old_password.clone(),
                    ..accounts::AccountChanges::default()
                },
                ..RoleOptions::default()
            };
            (name.text == role && *options == only_password)
                || (creates()? && !is_superuser(&name.text)?)
        }
        RoleStatement::Create { .. } => creates()?,
        RoleStatement::Drop { names, .. } => {
            if !creates()? {
                return Ok(false);
            }
            for name in names {
                if is_superuser(&name.text)? {
                    return Ok(false);
                }
            }
            true
        }
        RoleStatement::Membership { roles, .. } => {
            let administers = accounts::of(reader, role)?.administers;
            for wanted in roles {
                let may = administers.contains(wanted)
                    || (creates()?
                        && !is_superuser(wanted)?
                        && !crate::pg_catalog::is_predefined_role(wanted));
                if !may {
                    return Ok(false);
                }
            }
            true
        }
        RoleStatement::DefaultRoles { users, .. } => users.iter().all(|user| user == role),
        _ => false,
    })
}

/// Refuses attributes that the session's role may not give away.
fn check_new_attributes(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    options: &RoleOptions,
) -> SqlResult<()> {
    let Some(role) = &settings.checked_role else {
        return Ok(());
    };
    let own = accounts::of(reader, role)?;
    let creates_databases = stored_role(reader, role)?.is_some_and(|role| role.create_database);
    let refused = [
        (options.superuser == Some(true), "SUPERUSER"),
        (options.bypass_row_security == Some(true), "BYPASSRLS"),
        (
            options.account.replicates == Some(true) && !own.replicates,
            "REPLICATION",
        ),
        (
            options.create_database == Some(true) && !creates_databases,
            "CREATEDB",
        ),
    ];
    if let Some((_, attribute)) = refused.iter().find(|(refused, _)| *refused) {
        return Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to give a role an attribute",
        )
        .with_detail(format!(
            "Only a role with the {attribute} attribute may give it."
        )));
    }
    for parent in &options.member_of {
        if !own.administers.contains(parent) {
            return Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to grant role \"{parent}\""),
            ));
        }
    }
    Ok(())
}

/// Checks the present password a statement gives with the new one.
fn check_old_password(
    settings: &Settings,
    role: &StoredRole,
    options: &RoleOptions,
) -> SqlResult<()> {
    let Some(given) = &options.account.old_password else {
        return Ok(());
    };
    let matches = role
        .scram_verifier
        .as_deref()
        .and_then(eggdb_auth::scram::ScramVerifier::from_stored)
        .is_some_and(|verifier| verifier.matches_password(eggdb_text::saslprep(given).as_bytes()));
    if matches || settings.checked_role.is_none() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INVALID_PASSWORD,
        format!(
            "Cannot alter the login '{}': the old password is not its own.",
            role.name
        ),
    )
    .with_sqlserver_code(15151))
}

fn role_still_used(name: &Name, detail: String) -> SqlError {
    SqlError::new(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!(
            "role \"{}\" cannot be dropped because some objects depend on it",
            name.text
        ),
    )
    .with_detail(detail)
    .at(name.position)
}

fn drop_roles(writer: &mut dyn KeyValueWrite, names: &[Name], if_exists: bool) -> SqlResult<()> {
    for name in names {
        if stored_role(writer, &name.text)?.is_none() {
            if if_exists {
                continue;
            }
            return Err(missing_role(&name.text).at(name.position));
        }
        if let Some((kind, object)) = owners::owned_objects(writer, &name.text)?.first() {
            return Err(role_still_used(
                name,
                format!(
                    "owner of {} {}",
                    kind.keyword(),
                    crate::schemas::display(object)
                ),
            ));
        }
        let on_objects = every_object_grant(writer)?
            .into_iter()
            .find(|(_, _, grant)| grant.grantee == name.text || grant.grantor == name.text);
        if let Some((kind, object, _)) = on_objects {
            return Err(role_still_used(
                name,
                format!(
                    "privileges for {} {}",
                    kind.keyword(),
                    crate::schemas::display(&object)
                ),
            ));
        }
        if grantors::names_role(writer, &name.text)? {
            return Err(role_still_used(
                name,
                "grantor of privileges other roles hold".to_owned(),
            ));
        }
        let granted = granted_tables(writer, &name.text)?;
        if let Some(table) = granted.first() {
            let detail = match wide_schema(table) {
                Some("") => "privileges for every table".to_owned(),
                Some(schema) => format!("privileges for every table of schema {schema}"),
                None => format!("privileges for table {}", crate::schemas::display(table)),
            };
            return Err(role_still_used(name, detail));
        }
        default_privileges::forget_role(writer, &name.text)?;
        writer.delete(&role_key(&name.text))?;
        writer.delete(&role_limit_key(&name.text))?;
        accounts::forget(writer, &name.text)?;
        role_settings::forget_role(writer, &name.text)?;
        for mut role in stored_roles(writer)? {
            let before = role.member_of.len();
            role.member_of.retain(|parent| parent != &name.text);
            if role.member_of.len() != before {
                writer.put(&role_key(&role.name), &encode_role(&role))?;
            }
        }
    }
    Ok(())
}

pub(crate) fn forget_table(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    for (grantee, _) in table_grant_records(writer, table)? {
        writer.delete(&grant_key(table, &grantee))?;
    }
    writer.delete(&owner_key(table))?;
    for space in [DENY_SPACE, GRANT_OPTION_SPACE] {
        let mut prefix = NAMESPACE.to_vec();
        prefix.push(space);
        prefix.extend_from_slice(table.as_bytes());
        prefix.push(0);
        let mut keys = Vec::new();
        writer.scan(
            &prefix,
            &prefix_end(&prefix),
            ScanDirection::Forward,
            &mut |key, _| {
                keys.push(key.to_vec());
                Ok(true)
            },
        )?;
        for key in keys {
            writer.delete(&key)?;
        }
    }
    crate::masking::forget_table(writer, table)?;
    columns::forget_table_columns(writer, table)
}

/// Removes every grant, column grant and row-security policy stored under `relation`: when a
/// relation is dropped, and before a name comes into existence, so a new table or view never
/// inherits what a dropped one left behind (an older release that dropped it may not have known
/// every key space).
pub(crate) fn forget_relation_access(
    writer: &mut dyn KeyValueWrite,
    relation: &str,
) -> SqlResult<()> {
    forget_table(writer, relation)?;
    crate::row_security::forget_table(writer, relation)
}

fn table_grant_records(
    reader: &dyn KeyValueRead,
    table: &str,
) -> SqlResult<Vec<(String, Vec<u8>)>> {
    let prefix = grant_prefix(table);
    let mut records = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let grantee = key.get(prefix.len()..).unwrap_or_default();
            if !grantee.contains(&0)
                && let Ok(grantee) = std::str::from_utf8(grantee)
            {
                records.push((grantee.to_owned(), value.to_vec()));
            }
            Ok(true)
        },
    )?;
    Ok(records)
}

fn granted_tables(reader: &dyn KeyValueRead, grantee: &str) -> SqlResult<Vec<String>> {
    let mut tables: Vec<String> = every_grant(reader)?
        .into_iter()
        .filter(|grant| grant.grantee == grantee)
        .map(|grant| grant.table)
        .collect();
    tables.extend(
        every_column_grant(reader)?
            .into_iter()
            .filter(|grant| grant.grantee == grantee)
            .map(|grant| grant.table),
    );
    Ok(tables)
}

const ACL_LETTERS: [(Privilege, char); 7] = [
    (Privilege::Insert, 'a'),
    (Privilege::Select, 'r'),
    (Privilege::Update, 'w'),
    (Privilege::Delete, 'd'),
    (Privilege::Truncate, 'D'),
    (Privilege::References, 'x'),
    (Privilege::Trigger, 't'),
];

/// The privileges one grantee holds on one table, as `GRANT` stored them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TableGrant {
    pub(crate) table: String,
    pub(crate) grantee: String,
    pub(crate) privileges: u8,
    pub(crate) grantable: u8,
    /// Who granted it; empty for the table's owner.
    pub(crate) grantor: String,
}

impl TableGrant {
    /// The grant in PostgreSQL's `aclitem` text form, `grantee=privileges/grantor`, with an
    /// empty grantee for `PUBLIC`.
    pub(crate) fn acl_item(&self, owner: &str) -> String {
        let grantor = match self.grantor.is_empty() {
            true => owner,
            false => &self.grantor,
        };
        acl_text(&self.grantee, self.privileges, self.grantable, grantor)
    }
}

fn acl_text(grantee: &str, privileges: u8, grantable: u8, grantor: &str) -> String {
    let mut letters = String::new();
    for (privilege, letter) in ACL_LETTERS {
        if privileges & privilege.bit() != 0 {
            letters.push(letter);
            if grantable & privilege.bit() != 0 {
                letters.push('*');
            }
        }
    }
    let grantee = if grantee == PUBLIC {
        String::new()
    } else {
        acl_role_name(grantee)
    };
    format!("{grantee}={letters}/{}", acl_role_name(grantor))
}

/// The owner's implicit entry that PostgreSQL lists first once a table has any grant.
pub(crate) fn owner_acl_item(owner: &str) -> String {
    let letters: String = ACL_LETTERS.iter().map(|(_, letter)| *letter).collect();
    let name = acl_role_name(owner);
    format!("{name}={letters}/{name}")
}

/// A role's name as PostgreSQL writes it in an `aclitem`: as it is when it holds only ASCII
/// letters, digits and underscores, and otherwise in double quotes with `"` doubled.
pub(crate) fn acl_role_name(name: &str) -> String {
    if !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Every stored table grant, in table, grantee and then grantor order.
pub(crate) fn every_grant(reader: &dyn KeyValueRead) -> SqlResult<Vec<TableGrant>> {
    let mut prefix = NAMESPACE.to_vec();
    prefix.push(GRANT_SPACE);
    let mut grants = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(prefix.len()..).unwrap_or_default();
            if let Some(split) = rest.iter().rposition(|byte| *byte == 0)
                && let (Some(table), Some(grantee)) = (rest.get(..split), rest.get(split + 1..))
                && let [RECORD_VERSION, held] = value
            {
                grants.push(TableGrant {
                    table: String::from_utf8_lossy(table).into_owned(),
                    grantee: String::from_utf8_lossy(grantee).into_owned(),
                    privileges: *held,
                    grantable: 0,
                    grantor: String::new(),
                });
            }
            Ok(true)
        },
    )?;
    let mut listed = Vec::with_capacity(grants.len());
    for grant in grants {
        for source in grantors::sources(reader, Place::Relation(&grant.table), &grant.grantee)? {
            listed.push(TableGrant {
                privileges: source.held,
                grantable: source.grantable & source.held,
                grantor: source.grantor,
                ..grant.clone()
            });
        }
    }
    Ok(listed)
}

/// Every table denial (SQL Server's `DENY`), its `privileges` the denied ones.
pub(crate) fn every_denial(reader: &dyn KeyValueRead) -> SqlResult<Vec<TableGrant>> {
    let mut prefix = NAMESPACE.to_vec();
    prefix.push(DENY_SPACE);
    let mut denials = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(prefix.len()..).unwrap_or_default();
            let Some(split) = rest.iter().rposition(|byte| *byte == 0) else {
                return Err(crate::encoding::corrupt("denied privileges"));
            };
            let [RECORD_VERSION, denied] = value else {
                return Err(crate::encoding::corrupt("denied privileges"));
            };
            denials.push(TableGrant {
                table: String::from_utf8_lossy(&rest[..split]).into_owned(),
                grantee: String::from_utf8_lossy(&rest[split + 1..]).into_owned(),
                privileges: *denied,
                grantable: 0,
                grantor: String::new(),
            });
            Ok(true)
        },
    )?;
    Ok(denials)
}

/// What a `GRANT` or `REVOKE` of table privileges does: grants them (with the right to grant
/// them on when `grant_option`), revokes them, or (`REVOKE GRANT OPTION FOR`) revokes only the
/// right to grant them on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrivilegeChange<'a> {
    granting: bool,
    grant_option: bool,
    terms: &'a GrantTerms,
}

fn change_privileges(
    writer: &mut dyn KeyValueWrite,
    settings: &Settings,
    change: PrivilegeChange<'_>,
    privileges: &[Privilege],
    table: &Name,
    grantees: &[String],
) -> SqlResult<()> {
    let bits = privileges
        .iter()
        .fold(0u8, |bits, privilege| bits | privilege.bit());
    if bits == 0 {
        return Ok(());
    }
    let is_wide = wide_schema(&table.text).is_some();
    if !is_wide
        && writer
            .get(&crate::encoding::table_key(&table.text))?
            .is_none()
    {
        return Err(SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!("relation \"{}\" does not exist", table.text),
        )
        .at(table.position));
    }
    let owner = owner_of(writer, &table.text)?;
    if let Some(role) = settings.checked_role.as_deref()
        && change.granting
    {
        let held = role_closure(writer, role)?;
        for privilege in privileges {
            if !owned_by(writer, &held, &table.text)?
                && denied(writer, &held, &table.text, *privilege)?
            {
                return Err(permission_denied(&table.text).at(table.position));
            }
        }
    }
    let grantor = match is_wide {
        true => grantors::OWNER_GRANTS.to_owned(),
        false => session_grantor(
            writer,
            settings,
            owner.as_deref(),
            Place::Relation(&table.text),
            bits,
            change.terms,
        )
        .map_err(|error| error.at_if_unplaced(table.position))?,
    };
    for grantee in grantees {
        if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
            return Err(missing_role(grantee));
        }
        grantors::apply(
            writer,
            GrantChange {
                place: Place::Relation(&table.text),
                bits,
                granting: change.granting,
                grant_option: change.grant_option,
                grantor: &grantor,
                terms: change.terms,
            },
            grantee,
        )?;
        if !change.granting && change.grant_option {
            continue;
        }
        let denial = deny_key(&table.text, grantee);
        let denied_bits = privilege_bits(writer, &denial, "deny")?;
        store_bits(writer, &denial, denied_bits & !bits)?;
        if !change.granting {
            columns::revoke_from_every_column(
                writer,
                ColumnChange {
                    granting: false,
                    grant_option: false,
                    terms: change.terms,
                    grantor: &grantor,
                },
                &table.text,
                grantee,
                bits,
            )?;
        }
    }
    Ok(())
}

/// The privileges beside those on tables that a `GRANT` on whole schemas carries: creating objects
/// in them and running their routines.
fn change_whole_schemas(
    writer: &mut dyn KeyValueWrite,
    change: PrivilegeChange<'_>,
    reach: &SchemaReach,
    grantees: &[String],
) -> SqlResult<()> {
    let creates = ObjectPrivilege::Usage.bit() | ObjectPrivilege::Create.bit();
    let executes = ObjectPrivilege::Execute.bit();
    for schema in &reach.whole {
        let home = match schema.is_empty() {
            true => crate::schemas::DEFAULT_SCHEMA,
            false => schema,
        };
        let routines = wide_name(schema);
        let changed = [
            (reach.creates, ObjectKind::Schema, home, creates),
            (
                reach.executes,
                ObjectKind::Routine,
                routines.as_str(),
                executes,
            ),
        ];
        for (_, kind, object, bits) in changed.into_iter().filter(|(applies, ..)| *applies) {
            for grantee in grantees {
                if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
                    return Err(missing_role(grantee));
                }
                grantors::apply(
                    writer,
                    GrantChange {
                        place: Place::Object(kind, object),
                        bits,
                        granting: change.granting,
                        grant_option: change.grant_option,
                        grantor: grantors::OWNER_GRANTS,
                        terms: change.terms,
                    },
                    grantee,
                )?;
            }
        }
    }
    Ok(())
}

/// `GRANT` or `REVOKE` of privileges on single columns of `table`.
fn change_named_columns(
    writer: &mut dyn KeyValueWrite,
    settings: &Settings,
    change: PrivilegeChange<'_>,
    columns: &[(Privilege, Vec<Name>)],
    table: &Name,
    grantees: &[String],
) -> SqlResult<()> {
    if columns.is_empty() {
        return Ok(());
    }
    let owner = owner_of(writer, &table.text)?;
    for (privilege, names) in columns {
        for name in names {
            let grantor = session_grantor(
                writer,
                settings,
                owner.as_deref(),
                Place::Column(&table.text, &name.text),
                privilege.bit(),
                change.terms,
            )
            .map_err(|error| error.at_if_unplaced(table.position))?;
            columns::change_column_privileges(
                writer,
                ColumnChange {
                    granting: change.granting,
                    grant_option: change.grant_option,
                    terms: change.terms,
                    grantor: &grantor,
                },
                &[(*privilege, vec![name.clone()])],
                table,
                grantees,
            )?;
        }
    }
    Ok(())
}

/// Whether `name` is a stored role or one of PostgreSQL's predefined ones, which a role may be
/// made a member of without creating it.
fn is_known_role(reader: &dyn KeyValueRead, name: &str) -> SqlResult<bool> {
    Ok(crate::pg_catalog::is_predefined_role(name) || stored_role(reader, name)?.is_some())
}

fn change_membership(
    writer: &mut dyn KeyValueWrite,
    granting: bool,
    roles: &[String],
    members: &[String],
    admin_option: bool,
) -> SqlResult<()> {
    for parent in roles {
        if !is_known_role(writer, parent)? {
            return Err(missing_role(parent));
        }
        for member in members {
            let mut role = stored_role(writer, member)?.ok_or_else(|| missing_role(member))?;
            if admin_option || !granting {
                accounts::set_administers(writer, member, parent, granting)?;
            }
            if admin_option && !granting {
                continue;
            }
            if granting {
                if member == parent || memberships(writer, parent)?.contains(member.as_str()) {
                    return Err(SqlError::new(
                        SqlState::INVALID_GRANT_OPERATION,
                        format!("role \"{parent}\" is a member of role \"{member}\""),
                    ));
                }
                if !role.member_of.contains(parent) {
                    role.member_of.push(parent.clone());
                }
            } else {
                role.member_of.retain(|held| held != parent);
            }
            writer.put(&role_key(member), &encode_role(&role))?;
        }
    }
    Ok(())
}

thread_local! {
    static SIGNED_RIGHTS: std::cell::RefCell<Vec<(String, Vec<String>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The rights of a signed module's users, held while it runs.
pub(crate) struct SignedRights(bool);

impl Drop for SignedRights {
    fn drop(&mut self) {
        if self.0 {
            SIGNED_RIGHTS.with_borrow_mut(|signed| signed.pop());
        }
    }
}

/// Gives `role` the rights of the users created from the certificates that `definition` is signed
/// with, until what this returns is dropped.
pub(crate) fn enter_signed_rights(
    role: Option<&str>,
    definition: &crate::routines::RoutineDefinition,
) -> SignedRights {
    let Some(role) = role else {
        return SignedRights(false);
    };
    let users = crate::key_ring::users_of_signed(&definition.name, &definition.text);
    if users.is_empty() {
        return SignedRights(false);
    }
    SIGNED_RIGHTS.with_borrow_mut(|signed| signed.push((role.to_owned(), users)));
    SignedRights(true)
}

pub(crate) fn role_closure(reader: &dyn KeyValueRead, user: &str) -> SqlResult<BTreeSet<String>> {
    let mut held = BTreeSet::from([user.to_owned(), PUBLIC.to_owned()]);
    let mut frontier = vec![user.to_owned()];
    SIGNED_RIGHTS.with_borrow(|signed| {
        for (_, users) in signed.iter().filter(|(role, _)| role == user) {
            frontier.extend(
                users
                    .iter()
                    .filter(|user| held.insert((*user).clone()))
                    .cloned(),
            );
        }
    });
    for _ in 0..MAX_MEMBERSHIP_DEPTH {
        let mut next = Vec::new();
        for name in frontier {
            if let Some(role) = stored_role(reader, &name)? {
                for parent in role.member_of {
                    if accounts::inherits(reader, &name, &parent)? && held.insert(parent.clone()) {
                        next.push(parent);
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok(held)
}

/// Checks that the session may use `privilege` on `table`: always for a superuser session
/// (embedded use and the server's own user), and otherwise when the role, a role it belongs to
/// or `PUBLIC` holds the privilege.
pub(crate) fn check_table(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    table: &str,
    privilege: Privilege,
) -> SqlResult<()> {
    check_schema_usage(reader, settings.checked_role.as_deref(), table)?;
    if holds_table_privilege(reader, settings.checked_role.as_deref(), table, privilege)? {
        Ok(())
    } else {
        Err(permission_denied(table))
    }
}

/// Checks that `checked_role` may use the schema `table` lives in (D1311): always for a
/// superuser session and a temporary table, for `public` and the system schemas, and otherwise
/// when the role, a role it belongs to or `PUBLIC` holds `USAGE` on the schema.
pub(crate) fn check_schema_usage(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    table: &str,
) -> SqlResult<()> {
    let Some(role) = checked_role else {
        return Ok(());
    };
    let schema = crate::schemas::schema_of(table);
    if crate::temporary::is_temporary_name(table) || crate::schemas::used_by_every_role(schema) {
        return Ok(());
    }
    let held = role_closure(reader, role)?;
    let reads_everything = held.contains(READ_ALL_DATA) || held.contains(WRITE_ALL_DATA);
    if reads_everything
        || owns_object(reader, &held, ObjectKind::Schema, schema)?
        || definer::is_in_ownership_chain(reader, table)?
        || holds_whole_schema(reader, &held, schema)?
        || holds_object_grant(
            reader,
            role,
            ObjectKind::Schema,
            schema,
            ObjectPrivilege::Usage,
            false,
        )?
    {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for schema {schema}"),
    ))
}

/// Whether one of the `held` roles was granted anything on every table of `schema`, or of every
/// schema: MySQL's `GRANT ... ON shop.*` asks for no privilege on the schema itself.
fn holds_whole_schema(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    schema: &str,
) -> SqlResult<bool> {
    for role in held {
        for name in [wide_name(schema), wide_name("")] {
            if privilege_bits(reader, &grant_key(&name, role), "grant")? != 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether `checked_role` may grant `privilege` on `table` on to others: always for a
/// superuser session (None), else when it or a role it belongs to holds it `WITH GRANT
/// OPTION` and none of them is denied it.
pub(crate) fn holds_grant_option(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    table: &str,
    privilege: Privilege,
) -> SqlResult<bool> {
    let Some(role) = checked_role else {
        return Ok(true);
    };
    let held = role_closure(reader, role)?;
    if owned_by(reader, &held, table)? {
        return Ok(true);
    }
    if denied(reader, &held, table, privilege)? {
        return Ok(false);
    }
    for member in &held {
        if grant_option_bits(reader, table, member)? & privilege.bit() != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `checked_role` holds `privilege` on the whole of `table`, by the rule every statement
/// is checked with: always when it is `None` (a superuser session), on temporary tables, and
/// otherwise when the role, a role it belongs to or `PUBLIC` holds it.
pub(crate) fn holds_table_privilege(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    table: &str,
    privilege: Privilege,
) -> SqlResult<bool> {
    let Some(role) = checked_role else {
        return Ok(true);
    };
    if crate::temporary::is_temporary_name(table) {
        return Ok(true);
    }
    table_level_held(reader, &role_closure(reader, role)?, table, privilege)
}

fn table_level_held(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    table: &str,
    privilege: Privilege,
) -> SqlResult<bool> {
    if owned_by(reader, held, table)? || definer::is_in_ownership_chain(reader, table)? {
        return Ok(true);
    }
    if denied(reader, held, table, privilege)? {
        return Ok(false);
    }
    let predefined = match privilege {
        Privilege::Select => READ_ALL_DATA,
        Privilege::Insert | Privilege::Update | Privilege::Delete => WRITE_ALL_DATA,
        _ => "",
    };
    if held.contains(predefined) {
        return Ok(true);
    }
    let wide = [wide_name(crate::schemas::schema_of(table)), wide_name("")];
    for role in held {
        for name in std::iter::once(table).chain(wide.iter().map(String::as_str)) {
            if privilege_bits(reader, &grant_key(name, role), "grant")? & privilege.bit() != 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The error PostgreSQL reports when a role lacks a privilege on a table or on the columns a
/// statement uses: `42501 permission denied for table <name>`.
pub(crate) fn permission_denied(table: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!(
            "permission denied for table {}",
            crate::schemas::display(table)
        ),
    )
}

pub(crate) fn target_privilege(statement: &Statement) -> Privilege {
    match statement {
        Statement::Insert(_) | Statement::Copy(_) => Privilege::Insert,
        Statement::Update(_) | Statement::Merge(_) => Privilege::Update,
        Statement::Delete(_) => Privilege::Delete,
        Statement::Truncate(_) => Privilege::Truncate,
        _ => Privilege::Select,
    }
}

const STORED_ROLE_OIDS: std::ops::Range<u32> = 0x4000_0000..0x7fff_ffff;

pub(crate) fn role_oid(name: &str) -> u32 {
    let hash = name.bytes().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    STORED_ROLE_OIDS.start + hash % (STORED_ROLE_OIDS.end - STORED_ROLE_OIDS.start)
}

/// How far a stored role reaches through the protocols that have no SQL privileges of their
/// own: RESP keys, documents, search indices and wide-column tables (D1364).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolAccess {
    /// Reads only: a member of `pg_read_all_data`.
    Read,
    /// Reads and writes: a superuser, or a member of `pg_write_all_data`.
    ReadWrite,
}

const READ_ALL_DATA: &str = "pg_read_all_data";
const WRITE_ALL_DATA: &str = "pg_write_all_data";

/// What a stored role that may log in reaches through those protocols, as PostgreSQL's
/// predefined roles `pg_read_all_data` and `pg_write_all_data` grant it, held directly or
/// through other roles; `None` for a role that may not log in, does not exist, or holds
/// neither.
pub fn protocol_access(reader: &dyn KeyValueRead, user: &str) -> SqlResult<Option<ProtocolAccess>> {
    let Some(role) = stored_role(reader, user)?.filter(|role| role.login) else {
        return Ok(None);
    };
    if role.superuser {
        return Ok(Some(ProtocolAccess::ReadWrite));
    }
    let held = role_closure(reader, user)?;
    Ok(if held.contains(WRITE_ALL_DATA) {
        Some(ProtocolAccess::ReadWrite)
    } else if held.contains(READ_ALL_DATA) {
        Some(ProtocolAccess::Read)
    } else {
        None
    })
}

/// Logs in a stored role: its SCRAM verifier when it may log in and has a password.
pub fn login_verifier(reader: &dyn KeyValueRead, user: &str) -> SqlResult<Option<String>> {
    match stored_role(reader, user)?.filter(|role| role.login) {
        Some(role) => accounts::sign_in_verifier(reader, &role),
        None => Ok(None),
    }
}

mod access_records;
pub(crate) mod accounts;
mod columns;
mod default_privileges;
mod definer;
mod definitions;
mod drop_owned;
mod grantors;
mod object_grants;
mod owners;
mod role_settings;

use columns::ColumnChange;
use grantors::{GrantChange, Place};

pub(crate) use default_privileges::{
    DEFAULT_PRIVILEGE_SPACE, DefaultPrivilegeChange, every as every_default_privilege,
    forget_schema as forget_schema_defaults,
};
pub(crate) use definer::{
    DefinerRights, IMPERSONATED, OwnershipChain, break_ownership_chain, definer_settings,
    enter_ownership_chain, settings_of_owner,
};
pub(crate) use definitions::{check_database, check_statement, defines_objects};
pub(crate) use grantors::{GRANTOR_SPACE, GrantTerms};
pub(crate) use owners::{
    ActingRole, OBJECT_OWNER_SPACE, change_owner, every_object_owner, forget_object, move_object,
    must_be_owner, object_owner, owns_object, record_creator,
};

pub(crate) use access_records::AccessRecords;
pub(crate) use columns::{
    COLUMN_DENY_SPACE, COLUMN_GRANT_SPACE, COLUMN_PRIVILEGES, ColumnGrant, ColumnReach,
    check_columns, column_grant_target, column_privilege_reach, column_reach, every_column_denial,
    every_column_grant, forget_column, move_column, move_table, relation_columns,
};
pub(crate) use object_grants::{
    OBJECT_GRANT_SPACE, ObjectChange, ObjectKind, ObjectPrivilege, check_execute,
    every_object_grant, grants_on as object_grants_on, holds as holds_object_grant,
    sequence_privileges, stored_name as stored_object_name,
};
pub(crate) use role_settings::{
    ROLE_SETTING_SPACE, RoleSettingStatement, SettingChange, database_settings,
    every_setting as every_role_setting, login_settings, server_settings,
};

#[cfg(test)]
mod tests;
