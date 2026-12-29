//! SQL Server's keys and certificates: the objects `CREATE SYMMETRIC KEY`, `CREATE ASYMMETRIC KEY`
//! and `CREATE CERTIFICATE` make, what protects each one's secret, the functions that encrypt and
//! sign with them, and the signatures that give a module the rights of a certificate's user.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::key_vault;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};
use eggdb_auth::tls::rsa_certificate::{
    encrypted_private_key_info, opened_private_key_info, rsa_key_of, rsa_private_key_info,
    rsa_public_key_der, rsa_public_key_from_der, self_signed_rsa_certificate,
};
use eggdb_auth::tls::signature::SubjectPublicKey;
use eggdb_auth::tls::x509::Certificate;
use eggdb_crypto::{AesGcm, RsaPrivateKey, RsaPublicKey, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;

const OBJECTS: u8 = 6;
const SIGNATURES: u8 = 7;
const RECORD_VERSION: u8 = 1;
const MASTER_KEY_SECRETS: u8 = 3;
const PASSWORD_ROUNDS: u32 = if cfg!(test) { 1_000 } else { 600_000 };
const FIRST_KEY_ID: i32 = 256;
const MESSAGE_MARK: [u8; 4] = [0x0D, 0xF0, 0xAD, 0xBA];
const CIPHER_VERSION: [u8; 4] = [2, 0, 0, 0];
const GUID_BYTES: usize = 16;
const IV_BYTES: usize = 16;
const LONGEST_MESSAGE: usize = 65_535;
const DAY_MICROS: i64 = 86_400_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum KeyKind {
    SymmetricKey,
    AsymmetricKey,
    Certificate,
}

impl KeyKind {
    const ALL: [Self; 3] = [Self::SymmetricKey, Self::AsymmetricKey, Self::Certificate];

    fn code(self) -> u8 {
        match self {
            Self::SymmetricKey => 1,
            Self::AsymmetricKey => 2,
            Self::Certificate => 3,
        }
    }

    pub(crate) fn words(self) -> &'static str {
        match self {
            Self::SymmetricKey => "SYMMETRIC KEY",
            Self::AsymmetricKey => "ASYMMETRIC KEY",
            Self::Certificate => "CERTIFICATE",
        }
    }

    fn shown(self) -> &'static str {
        match self {
            Self::SymmetricKey => "symmetric key",
            Self::AsymmetricKey => "asymmetric key",
            Self::Certificate => "certificate",
        }
    }
}

/// What a statement says protects a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Protector {
    MasterKey,
    Password(String),
    Key(KeyKind, String),
}

/// What a statement opens a secret with: its protector, and the password of the protector's own
/// private key when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Opener {
    pub(crate) protector: Protector,
    pub(crate) password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CertificateSource {
    New {
        subject: String,
        start: Option<String>,
        expiry: Option<String>,
    },
    Binary {
        certificate: Vec<u8>,
        private_key: Option<Vec<u8>>,
        password: Option<String>,
    },
    File {
        certificate: String,
        private_key: Option<String>,
        password: Option<String>,
    },
}

/// The file a certificate's private key is written to, and the passwords on both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrivateKeyFile {
    pub(crate) path: String,
    pub(crate) encrypted_by: String,
    pub(crate) opened_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyCommand {
    CreateMasterKey {
        password: String,
    },
    OpenMasterKey {
        password: String,
    },
    CloseMasterKey,
    DropMasterKey,
    RegenerateMasterKey {
        password: String,
    },
    ProtectMasterKeyByService(bool),
    CreateSymmetricKey {
        name: String,
        owner: Option<String>,
        algorithm: String,
        source: Option<String>,
        identity: Option<String>,
        protectors: Vec<Protector>,
    },
    AlterSymmetricKey {
        name: String,
        adding: bool,
        protectors: Vec<Protector>,
    },
    OpenSymmetricKey {
        name: String,
        opener: Opener,
    },
    CloseSymmetricKey(Option<String>),
    CreateAsymmetricKey {
        name: String,
        owner: Option<String>,
        bits: usize,
        password: Option<String>,
    },
    CreateCertificate {
        name: String,
        owner: Option<String>,
        source: CertificateSource,
        password: Option<String>,
    },
    BackupCertificate {
        name: String,
        path: String,
        private_key: Option<PrivateKeyFile>,
    },
    RemovePrivateKey {
        kind: KeyKind,
        name: String,
    },
    Drop {
        kind: KeyKind,
        name: String,
        if_exists: bool,
    },
    Grant {
        granting: bool,
        kind: KeyKind,
        name: String,
        roles: Vec<String>,
    },
    CreateUser {
        user: String,
        kind: KeyKind,
        name: String,
    },
    Sign {
        module: String,
        signers: Vec<(KeyKind, String, Option<String>)>,
    },
    Unsign {
        module: String,
        signers: Vec<(KeyKind, String)>,
    },
}

impl KeyCommand {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::CreateMasterKey { .. } => "CREATE MASTER KEY",
            Self::OpenMasterKey { .. } => "OPEN MASTER KEY",
            Self::CloseMasterKey => "CLOSE MASTER KEY",
            Self::DropMasterKey => "DROP MASTER KEY",
            Self::RegenerateMasterKey { .. } | Self::ProtectMasterKeyByService(_) => {
                "ALTER MASTER KEY"
            }
            Self::CreateSymmetricKey { .. } => "CREATE SYMMETRIC KEY",
            Self::AlterSymmetricKey { .. } => "ALTER SYMMETRIC KEY",
            Self::OpenSymmetricKey { .. } => "OPEN SYMMETRIC KEY",
            Self::CloseSymmetricKey(_) => "CLOSE SYMMETRIC KEY",
            Self::CreateAsymmetricKey { .. } => "CREATE ASYMMETRIC KEY",
            Self::CreateCertificate { .. } => "CREATE CERTIFICATE",
            Self::BackupCertificate { .. } => "BACKUP CERTIFICATE",
            Self::RemovePrivateKey { .. } => "ALTER CERTIFICATE",
            Self::Drop {
                kind: KeyKind::SymmetricKey,
                ..
            } => "DROP SYMMETRIC KEY",
            Self::Drop {
                kind: KeyKind::AsymmetricKey,
                ..
            } => "DROP ASYMMETRIC KEY",
            Self::Drop { .. } => "DROP CERTIFICATE",
            Self::Grant { granting: true, .. } => "GRANT",
            Self::Grant { .. } => "REVOKE",
            Self::CreateUser { .. } => "CREATE USER",
            Self::Sign { .. } => "ADD SIGNATURE",
            Self::Unsign { .. } => "DROP SIGNATURE",
        }
    }
}

/// How one copy of an object's secret is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Protection {
    /// In the database's key store.
    MasterKey,
    /// Encrypted under a password: the salt, then what [`key_vault::sealed`] makes.
    Password(Vec<u8>),
    /// Encrypted for the certificate or key with this mark.
    Key {
        kind: KeyKind,
        mark: Vec<u8>,
        sealed: Vec<u8>,
    },
}

/// A symmetric key, an asymmetric key or a certificate, without its secret in the clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyObject {
    pub(crate) kind: KeyKind,
    pub(crate) name: String,
    pub(crate) id: i32,
    /// The role that owns it, or empty for the database's owner.
    pub(crate) owner: String,
    pub(crate) created: i64,
    pub(crate) modified: i64,
    pub(crate) guid: [u8; GUID_BYTES],
    /// `AES_256` and the like, or the size of an RSA key in bits.
    pub(crate) algorithm: String,
    /// The certificate, or the RSA public key as PKCS#1 writes it; empty for a symmetric key.
    pub(crate) public: Vec<u8>,
    pub(crate) protections: Vec<Protection>,
    /// The roles that may use it beside its owner.
    pub(crate) granted: Vec<String>,
    /// The users created from it, whose rights a module signed with it gets.
    pub(crate) users: Vec<String>,
}

/// A module's signature with a certificate or an asymmetric key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModuleSignature {
    pub(crate) module: String,
    pub(crate) kind: KeyKind,
    pub(crate) mark: Vec<u8>,
    pub(crate) signature: Vec<u8>,
}

/// A symmetric key a session has open.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct OpenKey {
    pub(crate) id: i32,
    pub(crate) name: String,
    pub(crate) guid: [u8; GUID_BYTES],
    pub(crate) opened: i64,
    pub(crate) secret: Vec<u8>,
}

impl std::fmt::Debug for OpenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenKey")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

fn damaged() -> SqlError {
    crate::encoding::corrupt("keys and certificates")
}

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

struct Fields<'b>(&'b [u8]);

impl<'b> Fields<'b> {
    fn array<const N: usize>(&mut self) -> SqlResult<[u8; N]> {
        let (found, rest) = self.0.split_first_chunk::<N>().ok_or_else(damaged)?;
        self.0 = rest;
        Ok(*found)
    }

    fn bytes(&mut self) -> SqlResult<&'b [u8]> {
        let length = u32::from_be_bytes(self.array()?) as usize;
        let (found, rest) = self.0.split_at_checked(length).ok_or_else(damaged)?;
        self.0 = rest;
        Ok(found)
    }

    fn text(&mut self) -> SqlResult<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| damaged())
    }

    fn list(&mut self) -> SqlResult<Vec<String>> {
        let count = u32::from_be_bytes(self.array()?);
        (0..count).map(|_| self.text()).collect()
    }
}

fn put_list(out: &mut Vec<u8>, texts: &[String]) {
    out.extend_from_slice(&(texts.len() as u32).to_be_bytes());
    for text in texts {
        put(out, text.as_bytes());
    }
}

fn space(kind: u8) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(key_vault::KEY_VAULT_SPACE);
    key.push(kind);
    key
}

impl KeyObject {
    fn place(kind: KeyKind, name: &str) -> Vec<u8> {
        let mut key = space(OBJECTS);
        key.push(kind.code());
        key.extend_from_slice(name.as_bytes());
        key
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = vec![RECORD_VERSION, self.kind.code()];
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.created.to_be_bytes());
        out.extend_from_slice(&self.modified.to_be_bytes());
        out.extend_from_slice(&self.guid);
        for text in [&self.name, &self.owner, &self.algorithm] {
            put(&mut out, text.as_bytes());
        }
        put(&mut out, &self.public);
        put_list(&mut out, &self.granted);
        put_list(&mut out, &self.users);
        out.extend_from_slice(&(self.protections.len() as u32).to_be_bytes());
        for protection in &self.protections {
            match protection {
                Protection::MasterKey => out.push(1),
                Protection::Password(sealed) => {
                    out.push(2);
                    put(&mut out, sealed);
                }
                Protection::Key { kind, mark, sealed } => {
                    out.push(3);
                    out.push(kind.code());
                    put(&mut out, mark);
                    put(&mut out, sealed);
                }
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> SqlResult<Self> {
        let mut fields = Fields(bytes);
        let [version, kind] = fields.array()?;
        if version != RECORD_VERSION {
            return Err(damaged());
        }
        let kind_of = |code: u8| {
            KeyKind::ALL
                .into_iter()
                .find(|kind| kind.code() == code)
                .ok_or_else(damaged)
        };
        let kind = kind_of(kind)?;
        let id = i32::from_be_bytes(fields.array()?);
        let created = i64::from_be_bytes(fields.array()?);
        let modified = i64::from_be_bytes(fields.array()?);
        let guid = fields.array()?;
        let (name, owner, algorithm) = (fields.text()?, fields.text()?, fields.text()?);
        let public = fields.bytes()?.to_vec();
        let granted = fields.list()?;
        let users = fields.list()?;
        let count = u32::from_be_bytes(fields.array()?);
        let mut protections = Vec::new();
        for _ in 0..count {
            protections.push(match fields.array::<1>()? {
                [1] => Protection::MasterKey,
                [2] => Protection::Password(fields.bytes()?.to_vec()),
                [3] => {
                    let [code] = fields.array()?;
                    Protection::Key {
                        kind: kind_of(code)?,
                        mark: fields.bytes()?.to_vec(),
                        sealed: fields.bytes()?.to_vec(),
                    }
                }
                _ => return Err(damaged()),
            });
        }
        Ok(Self {
            kind,
            name,
            id,
            owner,
            created,
            modified,
            guid,
            algorithm,
            public,
            protections,
            granted,
            users,
        })
    }

    fn write(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        writer.put(&Self::place(self.kind, &self.name), &self.encode())?;
        crate::key_ring::mark_changed(writer)
    }

    /// What tells this key from others wherever it protects or signs something: a certificate's
    /// thumbprint, the digest of a public key, or a symmetric key's GUID.
    pub(crate) fn mark(&self) -> Vec<u8> {
        match self.kind {
            KeyKind::SymmetricKey => self.guid.to_vec(),
            _ => eggdb_crypto::sha1(&self.public).to_vec(),
        }
    }

    pub(crate) fn certificate(&self) -> Option<Certificate> {
        (self.kind == KeyKind::Certificate)
            .then(|| Certificate::from_der(&self.public).ok())
            .flatten()
    }

    fn public_key(&self) -> Option<RsaPublicKey> {
        match self.kind {
            KeyKind::SymmetricKey => None,
            KeyKind::AsymmetricKey => rsa_public_key_from_der(&self.public).ok(),
            KeyKind::Certificate => match self.certificate()?.public_key() {
                SubjectPublicKey::Rsa(key) => Some(key.clone()),
                _ => None,
            },
        }
    }

    pub(crate) fn has_private_key(&self) -> bool {
        !self.protections.is_empty()
    }

    fn secret_name(&self) -> String {
        format!("{}:{}", self.kind.code(), self.name)
    }

    fn usable_by(&self, held: Option<&BTreeSet<String>>) -> bool {
        held.is_none_or(|held| {
            (!self.owner.is_empty() && held.contains(&self.owner))
                || self.granted.iter().any(|role| held.contains(role))
        })
    }
}

/// Every key and certificate, by kind and name.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<KeyObject>> {
    let start = space(OBJECTS);
    let mut found = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |_, record| {
            found.push(KeyObject::decode(record)?);
            Ok(true)
        },
    )?;
    Ok(found)
}

fn missing(kind: KeyKind, name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!(
            "Cannot find the {} '{name}', because it does not exist or you do not have permission.",
            kind.shown()
        ),
    )
    .with_sqlserver_code(15151)
}

fn stored(reader: &dyn KeyValueRead, kind: KeyKind, name: &str) -> SqlResult<KeyObject> {
    match reader.get(&KeyObject::place(kind, name))? {
        Some(record) => KeyObject::decode(&record),
        None => Err(missing(kind, name)),
    }
}

fn signature_place(module: &str, mark: &[u8]) -> Vec<u8> {
    let mut key = space(SIGNATURES);
    key.extend_from_slice(module.as_bytes());
    key.push(0xFF);
    key.extend_from_slice(mark);
    key
}

pub(crate) fn every_signature(reader: &dyn KeyValueRead) -> SqlResult<Vec<ModuleSignature>> {
    let start = space(SIGNATURES);
    let mut found = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |_, record| {
            let mut fields = Fields(record);
            let [version, code] = fields.array()?;
            let kind = KeyKind::ALL.into_iter().find(|kind| kind.code() == code);
            let (RECORD_VERSION, Some(kind)) = (version, kind) else {
                return Err(damaged());
            };
            found.push(ModuleSignature {
                module: fields.text()?,
                kind,
                mark: fields.bytes()?.to_vec(),
                signature: fields.bytes()?.to_vec(),
            });
            Ok(true)
        },
    )?;
    Ok(found)
}

fn random<const N: usize>() -> SqlResult<[u8; N]> {
    let mut bytes = [0u8; N];
    crate::random::fill(&mut bytes)?;
    Ok(bytes)
}

fn fill(bytes: &mut [u8]) -> std::io::Result<()> {
    crate::random::fill(bytes).map_err(|error| std::io::Error::other(error.to_string()))
}

fn under_password(password: &str, salt: &[u8]) -> SqlResult<AesGcm> {
    let mut key = [0u8; 32];
    eggdb_crypto::pbkdf2_hmac_sha256(password.as_bytes(), salt, PASSWORD_ROUNDS, &mut key);
    AesGcm::new(&key).map_err(|_| damaged())
}

fn protected(
    writer: &mut dyn KeyValueWrite,
    object: &KeyObject,
    secret: &[u8],
    protector: &Protector,
    open_keys: &[OpenKey],
) -> SqlResult<Protection> {
    Ok(match protector {
        Protector::MasterKey => {
            if key_vault::status(&*writer)?.is_none_or(|status| !status.open) {
                return Err(SqlError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "Please create a master key in the database or open the master key in the session before performing this operation.",
                )
                .with_sqlserver_code(15581));
            }
            key_vault::put_secret(writer, MASTER_KEY_SECRETS, &object.secret_name(), secret)?;
            Protection::MasterKey
        }
        Protector::Password(password) => {
            let salt: [u8; 16] = random()?;
            let mut sealed = salt.to_vec();
            sealed.extend_from_slice(&key_vault::sealed(
                &under_password(password, &salt)?,
                &object.guid,
                secret,
            )?);
            Protection::Password(sealed)
        }
        Protector::Key(KeyKind::SymmetricKey, name) => {
            let other = stored(&*writer, KeyKind::SymmetricKey, name)?;
            let open = open_keys
                .iter()
                .find(|key| key.guid == other.guid)
                .ok_or_else(|| not_open(name))?;
            let cipher = AesGcm::new(&eggdb_crypto::sha256(&open.secret)).map_err(|_| damaged())?;
            Protection::Key {
                kind: KeyKind::SymmetricKey,
                mark: other.mark(),
                sealed: key_vault::sealed(&cipher, &object.guid, secret)?,
            }
        }
        Protector::Key(kind, name) => {
            let other = stored(&*writer, *kind, name)?;
            let public = other.public_key().ok_or_else(damaged)?;
            Protection::Key {
                kind: *kind,
                mark: other.mark(),
                sealed: eggdb_crypto::rsa_oaep_encrypt(&public, secret, &mut fill)
                    .map_err(|_| damaged())?,
            }
        }
    })
}

fn not_open(name: &str) -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("The key '{name}' is not open. Please open the key before using it."),
    )
    .with_sqlserver_code(15315)
}

fn cannot_open() -> SqlError {
    SqlError::new(
        SqlState::INVALID_PASSWORD,
        "The key is not encrypted using the specified decryptor.",
    )
    .with_sqlserver_code(15466)
}

fn password_secret(object: &KeyObject, password: &str) -> Option<Vec<u8>> {
    object
        .protections
        .iter()
        .find_map(|protection| match protection {
            Protection::Password(sealed) => {
                let (salt, sealed) = sealed.split_first_chunk::<16>()?;
                key_vault::opened(&under_password(password, salt).ok()?, &object.guid, sealed)
            }
            _ => None,
        })
}

/// The secret of `object`, opened with its password or by the database's master key.
fn private_secret(
    reader: &dyn KeyValueRead,
    object: &KeyObject,
    password: Option<&str>,
) -> SqlResult<Vec<u8>> {
    if let Some(password) = password {
        return password_secret(object, password).ok_or_else(cannot_open);
    }
    if !object.protections.contains(&Protection::MasterKey) {
        return Err(cannot_open());
    }
    key_vault::secret(reader, MASTER_KEY_SECRETS, &object.secret_name())?.ok_or_else(damaged)
}

fn symmetric_secret(
    reader: &dyn KeyValueRead,
    object: &KeyObject,
    opener: &Opener,
    open_keys: &[OpenKey],
) -> SqlResult<Vec<u8>> {
    let (kind, name) = match &opener.protector {
        Protector::MasterKey => return private_secret(reader, object, None),
        Protector::Password(password) => return private_secret(reader, object, Some(password)),
        Protector::Key(kind, name) => (*kind, name),
    };
    let other = stored(reader, kind, name)?;
    let mark = other.mark();
    let sealed = object
        .protections
        .iter()
        .find_map(|protection| match protection {
            Protection::Key {
                kind: by,
                mark: of,
                sealed,
            } if *by == kind && *of == mark => Some(sealed),
            _ => None,
        })
        .ok_or_else(cannot_open)?;
    if kind == KeyKind::SymmetricKey {
        let open = open_keys
            .iter()
            .find(|key| key.guid == other.guid)
            .ok_or_else(|| not_open(name))?;
        let cipher = AesGcm::new(&eggdb_crypto::sha256(&open.secret)).map_err(|_| damaged())?;
        return key_vault::opened(&cipher, &object.guid, sealed).ok_or_else(damaged);
    }
    let secret = private_secret(reader, &other, opener.password.as_deref())?;
    let key = rsa_key_of(&secret).ok_or_else(damaged)?;
    eggdb_crypto::rsa_oaep_decrypt(&key, sealed).ok_or_else(damaged)
}

fn key_bytes(algorithm: &str) -> Option<usize> {
    Some(match algorithm {
        "AES_128" => 16,
        "AES_192" => 24,
        "AES_256" => 32,
        _ => return None,
    })
}

fn check_new(reader: &dyn KeyValueRead, kind: KeyKind, name: &str) -> SqlResult<i32> {
    let known = every(reader)?;
    if known
        .iter()
        .any(|object| object.kind == kind && object.name == name)
    {
        return Err(SqlError::new(
            SqlState::DUPLICATE_OBJECT,
            format!("The {} with name '{name}' already exists.", kind.shown()),
        )
        .with_sqlserver_code(15232));
    }
    Ok(known
        .iter()
        .map(|object| object.id)
        .max()
        .unwrap_or(FIRST_KEY_ID - 1)
        + 1)
}

fn time_given(text: Option<&str>, otherwise: i64) -> SqlResult<i64> {
    text.map_or(Ok(otherwise), |text| {
        crate::datetime::parse_timestamp(text, false)
    })
}

/// Who runs a statement about keys.
pub(crate) struct Caller<'c> {
    /// The roles the session has the rights of, or `None` for one that may do anything.
    pub(crate) held: Option<&'c BTreeSet<String>>,
    pub(crate) role: Option<&'c str>,
    pub(crate) open_keys: &'c [OpenKey],
}

impl Caller<'_> {
    fn owned(&self, reader: &dyn KeyValueRead, kind: KeyKind, name: &str) -> SqlResult<KeyObject> {
        let object = stored(reader, kind, name)?;
        let owns = self
            .held
            .is_none_or(|held| !object.owner.is_empty() && held.contains(&object.owner));
        owns.then_some(object).ok_or_else(|| missing(kind, name))
    }

    fn usable(&self, reader: &dyn KeyValueRead, kind: KeyKind, name: &str) -> SqlResult<KeyObject> {
        let object = stored(reader, kind, name)?;
        object
            .usable_by(self.held)
            .then_some(object)
            .ok_or_else(|| missing(kind, name))
    }

    fn owner_of_new(&self, given: Option<&String>) -> SqlResult<String> {
        match (given, self.held) {
            (Some(owner), Some(held)) if !held.contains(owner) => Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("Cannot find the user '{owner}', because it does not exist or you do not have permission."),
            )
            .with_sqlserver_code(15151)),
            (Some(owner), _) => Ok(if owner == "dbo" { String::new() } else { owner.clone() }),
            (None, _) => Ok(self.role.unwrap_or_default().to_owned()),
        }
    }
}

fn new_object(
    reader: &dyn KeyValueRead,
    kind: KeyKind,
    name: &str,
    owner: String,
    algorithm: String,
    public: Vec<u8>,
) -> SqlResult<KeyObject> {
    let now = crate::datetime::system_now();
    Ok(KeyObject {
        kind,
        name: name.to_owned(),
        id: check_new(reader, kind, name)?,
        owner,
        created: now,
        modified: now,
        guid: random()?,
        algorithm,
        public,
        protections: Vec::new(),
        granted: Vec::new(),
        users: Vec::new(),
    })
}

/// What a statement about keys changes in the session: the symmetric key it opens.
pub(crate) type Opened = Option<OpenKey>;

/// Runs a statement that reads and writes keys only. The ones that touch the server's files, the
/// roles or the master key are the session's.
pub(crate) fn run(
    writer: &mut dyn KeyValueWrite,
    command: &KeyCommand,
    caller: &Caller<'_>,
) -> SqlResult<Opened> {
    match command {
        KeyCommand::CreateSymmetricKey {
            name,
            owner,
            algorithm,
            source,
            identity,
            protectors,
        } => {
            let Some(length) = key_bytes(algorithm) else {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("The algorithm {algorithm} is not one for new symmetric keys."),
                )
                .with_hint("Use AES_256, AES_192 or AES_128."));
            };
            let owner = caller.owner_of_new(owner.as_ref())?;
            let mut object = new_object(
                &*writer,
                KeyKind::SymmetricKey,
                name,
                owner,
                algorithm.clone(),
                Vec::new(),
            )?;
            if let Some(identity) = identity {
                object
                    .guid
                    .copy_from_slice(&eggdb_crypto::sha256(identity.as_bytes())[..GUID_BYTES]);
                let taken = every(&*writer)?
                    .iter()
                    .any(|known| known.guid == object.guid);
                if taken {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        "A key with this identity value already exists.",
                    )
                    .with_sqlserver_code(15297));
                }
            }
            let secret = match source {
                Some(source) => eggdb_crypto::sha256(source.as_bytes())[..length].to_vec(),
                None => random::<32>()?[..length].to_vec(),
            };
            for protector in protectors {
                let protection = protected(writer, &object, &secret, protector, caller.open_keys)?;
                object.protections.push(protection);
            }
            object.write(writer)?;
        }
        KeyCommand::AlterSymmetricKey {
            name,
            adding,
            protectors,
        } => {
            let mut object = caller.owned(&*writer, KeyKind::SymmetricKey, name)?;
            let open = caller
                .open_keys
                .iter()
                .find(|key| key.guid == object.guid)
                .ok_or_else(|| not_open(name))?;
            for protector in protectors {
                if *adding {
                    let protection =
                        protected(writer, &object, &open.secret, protector, caller.open_keys)?;
                    object.protections.push(protection);
                    continue;
                }
                let before = object.protections.len();
                match protector {
                    Protector::MasterKey => object
                        .protections
                        .retain(|kept| *kept != Protection::MasterKey),
                    Protector::Password(password) => {
                        password_secret(&object, password).ok_or_else(cannot_open)?;
                        let guid = object.guid;
                        object.protections.retain(|kept| match kept {
                            Protection::Password(sealed) => sealed
                                .split_first_chunk::<16>()
                                .and_then(|(salt, sealed)| {
                                    key_vault::opened(
                                        &under_password(password, salt).ok()?,
                                        &guid,
                                        sealed,
                                    )
                                })
                                .is_none(),
                            _ => true,
                        });
                    }
                    Protector::Key(kind, other) => {
                        let mark = stored(&*writer, *kind, other)?.mark();
                        object.protections.retain(|kept| {
                            !matches!(kept, Protection::Key { kind: by, mark: of, .. } if by == kind && *of == mark)
                        });
                    }
                }
                if object.protections.len() == before {
                    return Err(cannot_open());
                }
                if object.protections.is_empty() {
                    return Err(SqlError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "Cannot drop this encryption because the key has no other.",
                    )
                    .with_sqlserver_code(15558));
                }
            }
            object.modified = crate::datetime::system_now();
            object.write(writer)?;
        }
        KeyCommand::OpenSymmetricKey { name, opener } => {
            let object = caller.usable(&*writer, KeyKind::SymmetricKey, name)?;
            if let Protector::Key(kind, by) = &opener.protector
                && *kind != KeyKind::SymmetricKey
            {
                caller.usable(&*writer, *kind, by)?;
            }
            let secret = symmetric_secret(&*writer, &object, opener, caller.open_keys)?;
            return Ok(Some(OpenKey {
                id: object.id,
                name: object.name,
                guid: object.guid,
                opened: crate::datetime::system_now(),
                secret,
            }));
        }
        KeyCommand::CreateAsymmetricKey {
            name,
            owner,
            bits,
            password,
        } => {
            let owner = caller.owner_of_new(owner.as_ref())?;
            check_new(&*writer, KeyKind::AsymmetricKey, name)?;
            let pair = eggdb_crypto::generate_rsa_key(*bits, &mut fill).map_err(|error| {
                SqlError::new(SqlState::INVALID_PARAMETER_VALUE, error.to_string())
            })?;
            let public = rsa_public_key_der(pair.key.public_key());
            let mut object = new_object(
                &*writer,
                KeyKind::AsymmetricKey,
                name,
                owner,
                bits.to_string(),
                public,
            )?;
            protect_private(
                writer,
                &mut object,
                &rsa_private_key_info(&pair),
                password.as_deref(),
            )?;
            object.write(writer)?;
        }
        KeyCommand::CreateCertificate {
            name,
            owner,
            source,
            password,
        } => {
            let owner = caller.owner_of_new(owner.as_ref())?;
            check_new(&*writer, KeyKind::Certificate, name)?;
            let (certificate, private) = certificate_of(source)?;
            let SubjectPublicKey::Rsa(public) = certificate.public_key() else {
                return Err(SqlError::not_supported(
                    "a certificate whose key is not an RSA key",
                ));
            };
            let bits = public.modulus_bits().to_string();
            if private.as_ref().is_some_and(|private| {
                rsa_key_of(private).is_none_or(|key| key.public_key() != public)
            }) {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "The private key does not belong to the certificate.",
                )
                .with_sqlserver_code(15297));
            }
            let der = certificate.der().to_vec();
            let mut object = new_object(&*writer, KeyKind::Certificate, name, owner, bits, der)?;
            if let Some(private) = private {
                protect_private(writer, &mut object, &private, password.as_deref())?;
            }
            object.write(writer)?;
        }
        KeyCommand::RemovePrivateKey { kind, name } => {
            let mut object = caller.owned(&*writer, *kind, name)?;
            object.protections.clear();
            key_vault::forget_secret(writer, MASTER_KEY_SECRETS, &object.secret_name())?;
            object.write(writer)?;
        }
        KeyCommand::Drop {
            kind,
            name,
            if_exists,
        } => {
            if *if_exists && writer.get(&KeyObject::place(*kind, name))?.is_none() {
                return Ok(None);
            }
            let object = caller.owned(&*writer, *kind, name)?;
            check_unused(&*writer, &object)?;
            key_vault::forget_secret(writer, MASTER_KEY_SECRETS, &object.secret_name())?;
            writer.delete(&KeyObject::place(*kind, name))?;
            crate::key_ring::mark_changed(writer)?;
        }
        KeyCommand::Grant {
            granting,
            kind,
            name,
            roles,
        } => {
            let mut object = caller.owned(&*writer, *kind, name)?;
            object.granted.retain(|role| !roles.contains(role));
            if *granting {
                object.granted.extend(roles.iter().cloned());
            }
            object.write(writer)?;
        }
        KeyCommand::CreateUser { user, kind, name } => {
            let mut object = caller.owned(&*writer, *kind, name)?;
            object.users.push(user.clone());
            object.write(writer)?;
        }
        _ => {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a statement about keys reached the catalog writer",
            ));
        }
    }
    Ok(None)
}

fn protect_private(
    writer: &mut dyn KeyValueWrite,
    object: &mut KeyObject,
    private: &[u8],
    password: Option<&str>,
) -> SqlResult<()> {
    let protector = password.map_or(Protector::MasterKey, |password| {
        Protector::Password(password.to_owned())
    });
    let protection = protected(writer, object, private, &protector, &[])?;
    object.protections.push(protection);
    Ok(())
}

fn check_unused(reader: &dyn KeyValueRead, object: &KeyObject) -> SqlResult<()> {
    let mark = object.mark();
    let in_use = |what: &str, name: &str| {
        SqlError::new(
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            format!(
                "The {} cannot be dropped because {what} '{name}' depends on it.",
                object.kind.shown()
            ),
        )
        .with_sqlserver_code(15352)
    };
    for other in every(reader)? {
        let protected = other.protections.iter().any(|protection| {
            matches!(protection, Protection::Key { kind, mark: of, .. } if *kind == object.kind && *of == mark)
        });
        if protected {
            return Err(in_use("the key", &other.name));
        }
    }
    if let Some(signed) = every_signature(reader)?
        .iter()
        .find(|signature| signature.mark == mark)
    {
        return Err(in_use(
            "the signature of",
            crate::schemas::base_name(&signed.module),
        ));
    }
    match object.users.first() {
        Some(user) => Err(in_use("the user", user)),
        None => Ok(()),
    }
}

fn certificate_of(source: &CertificateSource) -> SqlResult<(Certificate, Option<Vec<u8>>)> {
    match source {
        CertificateSource::New {
            subject,
            start,
            expiry,
        } => {
            let now = crate::datetime::system_now();
            let start = time_given(start.as_deref(), now)?;
            let expiry = time_given(expiry.as_deref(), start.saturating_add(365 * DAY_MICROS))?;
            let pair = eggdb_crypto::generate_rsa_key(2048, &mut fill)
                .map_err(|error| SqlError::new(SqlState::INTERNAL_ERROR, error.to_string()))?;
            let mut serial: [u8; 16] = random()?;
            serial[0] = serial[0] & 0x7F | 0x40;
            let subject = subject.strip_prefix("CN=").unwrap_or(subject);
            let certificate = self_signed_rsa_certificate(
                subject,
                start.div_euclid(1_000_000),
                expiry.div_euclid(1_000_000),
                &pair.key,
                &serial,
            )
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "The start date of the certificate must be before its expiry date.",
                )
                .with_sqlserver_code(15297)
            })?;
            Ok((certificate, Some(rsa_private_key_info(&pair))))
        }
        CertificateSource::Binary {
            certificate,
            private_key,
            password,
        } => {
            let unreadable = |what: &str| {
                SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("The {what} is not valid, or its password is another."),
                )
                .with_sqlserver_code(15468)
            };
            let read = Certificate::from_der(certificate).map_err(|_| unreadable("certificate"))?;
            let private = match private_key {
                Some(private) => Some(
                    opened_private_key_info(private, password.as_deref()).ok_or_else(|| {
                        unreadable("private key").with_hint(
                            "Give it as PKCS#8, plain or encrypted with a password, in DER form.",
                        )
                    })?,
                ),
                None => None,
            };
            Ok((read, private))
        }
        CertificateSource::File { .. } => Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "a certificate's file was not read",
        )),
    }
}

/// The certificate and, when asked for, its private key encrypted under `password`, for `BACKUP
/// CERTIFICATE`.
pub(crate) fn exported(
    reader: &dyn KeyValueRead,
    caller: &Caller<'_>,
    name: &str,
    private: Option<&PrivateKeyFile>,
) -> SqlResult<(Vec<u8>, Option<Vec<u8>>)> {
    let object = caller.owned(reader, KeyKind::Certificate, name)?;
    let private = match private {
        Some(file) => {
            let secret = private_secret(reader, &object, file.opened_by.as_deref())?;
            Some(
                encrypted_private_key_info(&secret, &file.encrypted_by, &mut fill)
                    .map_err(|error| SqlError::new(SqlState::IO_ERROR, error.to_string()))?,
            )
        }
        None => None,
    };
    Ok((object.public, private))
}

/// Signs the module `module`, whose text is `definition`, with a certificate or asymmetric key.
pub(crate) fn sign_module(
    writer: &mut dyn KeyValueWrite,
    caller: &Caller<'_>,
    module: &str,
    definition: &str,
    signer: (KeyKind, &str, Option<&str>),
) -> SqlResult<()> {
    let (kind, name, password) = signer;
    let object = caller.usable(&*writer, kind, name)?;
    let key = rsa_key_of(&private_secret(&*writer, &object, password)?).ok_or_else(damaged)?;
    let signature = signature_with(&key, definition.as_bytes()).ok_or_else(damaged)?;
    let mark = object.mark();
    let mut record = vec![RECORD_VERSION, kind.code()];
    put(&mut record, module.as_bytes());
    put(&mut record, &mark);
    put(&mut record, &signature);
    writer.put(&signature_place(module, &mark), &record)?;
    crate::key_ring::mark_changed(writer)
}

pub(crate) fn unsign_module(
    writer: &mut dyn KeyValueWrite,
    module: &str,
    kind: KeyKind,
    name: &str,
) -> SqlResult<()> {
    let place = signature_place(module, &stored(&*writer, kind, name)?.mark());
    if writer.get(&place)?.is_none() {
        return Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!(
                "The module '{}' is not signed with '{name}'.",
                crate::schemas::base_name(module)
            ),
        )
        .with_sqlserver_code(15556));
    }
    writer.delete(&place)?;
    crate::key_ring::mark_changed(writer)
}

fn signature_with(key: &RsaPrivateKey, data: &[u8]) -> Option<Vec<u8>> {
    eggdb_crypto::rsa_pkcs1v15_sign::<Sha256>(key, &eggdb_crypto::sha256(data)).ok()
}

fn is_signed_with(object: &KeyObject, data: &[u8], signature: &[u8]) -> bool {
    object.public_key().is_some_and(|key| {
        eggdb_crypto::rsa_pkcs1v15_verify::<Sha256>(&key, &eggdb_crypto::sha256(data), signature)
            .is_ok()
    })
}

/// The keys the functions of a statement use, as [`crate::key_ring::KeyRing`] holds them.
#[derive(Debug, Default)]
pub(crate) struct Keys {
    objects: Vec<KeyObject>,
    /// The secrets the master key protects, by the places of their objects.
    secrets: Vec<Option<Vec<u8>>>,
    signatures: Vec<ModuleSignature>,
}

impl Keys {
    pub(crate) fn read(reader: &dyn KeyValueRead, open: bool) -> SqlResult<Self> {
        let objects = every(reader)?;
        let mut secrets = Vec::with_capacity(objects.len());
        for object in &objects {
            let held = open && object.protections.contains(&Protection::MasterKey);
            secrets.push(match held {
                true => key_vault::secret(reader, MASTER_KEY_SECRETS, &object.secret_name())?,
                false => None,
            });
        }
        Ok(Self {
            objects,
            secrets,
            signatures: every_signature(reader)?,
        })
    }

    fn numbered(
        &self,
        kind: KeyKind,
        id: &Value,
        held: Option<&BTreeSet<String>>,
    ) -> Option<(usize, &KeyObject)> {
        let id = id.as_integer()?;
        self.objects.iter().enumerate().find(|(_, object)| {
            object.kind == kind && i64::from(object.id) == id && object.usable_by(held)
        })
    }

    fn private_key(&self, place: usize, password: Option<&Value>) -> Option<RsaPrivateKey> {
        let object = self.objects.get(place)?;
        let secret = match password.filter(|password| !password.is_null()) {
            Some(password) => password_secret(object, &password.to_text()?)?,
            None => self.secrets.get(place)?.clone()?,
        };
        rsa_key_of(&secret)
    }

    /// The users whose rights the module `name` with the text `definition` has by its signatures.
    pub(crate) fn users_of_signed(&self, name: &str, definition: &str) -> Vec<String> {
        self.signatures
            .iter()
            .filter(|signature| signature.module == name)
            .filter_map(|signature| {
                let object = self.objects.iter().find(|object| {
                    object.kind == signature.kind && object.mark() == signature.mark
                })?;
                is_signed_with(object, definition.as_bytes(), &signature.signature)
                    .then_some(object)
            })
            .flat_map(|object| object.users.iter().cloned())
            .collect()
    }

    pub(crate) fn has_signatures(&self) -> bool {
        !self.signatures.is_empty()
    }
}

/// `guid` with its first three parts in the order SQL Server writes a uniqueidentifier's bytes in.
fn swapped(mut guid: [u8; GUID_BYTES]) -> [u8; GUID_BYTES] {
    guid[..4].reverse();
    guid[4..6].reverse();
    guid[6..8].reverse();
    guid
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn bytes_of(value: &Value) -> Vec<u8> {
    match value {
        Value::Bytea(bytes) => bytes.clone(),
        other => other.to_text().unwrap_or_default().into_bytes(),
    }
}

/// The authenticator a call gives after its text: a flag, then what is bound to the text.
fn authenticator(values: &[Value]) -> Option<Vec<u8>> {
    match values {
        [flag, bound, ..] if flag.as_integer() == Some(1) || *flag == Value::Boolean(true) => {
            Some(eggdb_crypto::sha256(&bytes_of(bound)).to_vec())
        }
        _ => None,
    }
}

fn encrypted(key: &[u8], plain: &[u8], bound: Option<Vec<u8>>) -> SqlResult<Option<Vec<u8>>> {
    if plain.len() > LONGEST_MESSAGE {
        return Ok(None);
    }
    let bound = bound.unwrap_or_default();
    let mut message = MESSAGE_MARK.to_vec();
    message.extend_from_slice(&(bound.len() as u16).to_le_bytes());
    message.extend_from_slice(&(plain.len() as u16).to_le_bytes());
    message.extend_from_slice(&bound);
    message.extend_from_slice(plain);
    let iv: [u8; IV_BYTES] = random()?;
    let mut out = CIPHER_VERSION.to_vec();
    out.extend_from_slice(&iv);
    out.extend_from_slice(
        &eggdb_crypto::aes_cbc_pkcs7_encrypt(key, &iv, &message).map_err(|_| damaged())?,
    );
    Ok(Some(out))
}

fn decrypted(key: &[u8], data: &[u8], bound: Option<Vec<u8>>) -> Option<Vec<u8>> {
    let (version, rest) = data.split_first_chunk::<4>()?;
    let (iv, body) = rest.split_first_chunk::<IV_BYTES>()?;
    if *version != CIPHER_VERSION {
        return None;
    }
    let message = eggdb_crypto::aes_cbc_pkcs7_decrypt(key, iv, body).ok()?;
    let (mark, rest) = message.split_first_chunk::<4>()?;
    let (bound_length, rest) = rest.split_first_chunk::<2>()?;
    let (length, rest) = rest.split_first_chunk::<2>()?;
    let (given, plain) = rest.split_at_checked(usize::from(u16::from_le_bytes(*bound_length)))?;
    let fits = *mark == MESSAGE_MARK
        && plain.len() == usize::from(u16::from_le_bytes(*length))
        && eggdb_crypto::constant_time_eq(given, &bound.unwrap_or_default());
    fits.then(|| plain.to_vec())
}

const FUNCTIONS: [&str; 26] = [
    "encryptbykey",
    "decryptbykey",
    "encryptbypassphrase",
    "decryptbypassphrase",
    "encryptbycert",
    "decryptbycert",
    "encryptbyasymkey",
    "decryptbyasymkey",
    "decryptbykeyautocert",
    "decryptbykeyautoasymkey",
    "signbycert",
    "verifysignedbycert",
    "signbyasymkey",
    "verifysignedbyasymkey",
    "key_guid",
    "key_id",
    "key_name",
    "cert_id",
    "asymkey_id",
    "certencoded",
    "certprivatekey",
    "certproperty",
    "asymkeyproperty",
    "symkeyproperty",
    "cert_name",
    "crypt_gen_random",
];

/// What a call needs of the statement it is in.
pub(crate) struct KeyUse<'k> {
    pub(crate) keys: &'k Keys,
    pub(crate) open_keys: &'k [OpenKey],
    pub(crate) held: Option<&'k BTreeSet<String>>,
}

impl KeyUse<'_> {
    fn open_key(&self, guid: &[u8; GUID_BYTES]) -> Option<&OpenKey> {
        self.open_keys.iter().find(|key| key.guid == *guid)
    }

    fn named(&self, kind: KeyKind, name: &Value) -> Option<&KeyObject> {
        let name = name.to_text()?;
        let name = name.trim_matches(|c| c == '[' || c == ']');
        self.keys
            .objects
            .iter()
            .find(|object| object.kind == kind && object.name.eq_ignore_ascii_case(name))
    }

    /// Decrypts with the symmetric key named in the data, opened by a certificate or an
    /// asymmetric key for this call only.
    fn decrypted_by(
        &self,
        kind: KeyKind,
        id: &Value,
        password: &Value,
        data: &Value,
        bound: &[Value],
    ) -> Option<Vec<u8>> {
        let data = bytes_of(data);
        let (guid, body) = data.split_first_chunk::<GUID_BYTES>()?;
        let guid = swapped(*guid);
        let symmetric = self.keys.objects.iter().find(|object| {
            object.kind == KeyKind::SymmetricKey
                && object.guid == guid
                && object.usable_by(self.held)
        })?;
        let (place, opener) = self.keys.numbered(kind, id, self.held)?;
        let mark = opener.mark();
        let sealed = symmetric
            .protections
            .iter()
            .find_map(|protection| match protection {
                Protection::Key {
                    kind: by,
                    mark: of,
                    sealed,
                } if *by == kind && *of == mark => Some(sealed),
                _ => None,
            })?;
        let private = self.keys.private_key(place, Some(password))?;
        let secret = eggdb_crypto::rsa_oaep_decrypt(&private, sealed)?;
        decrypted(&secret, body, authenticator(bound))
    }

    fn call(&self, name: &str, values: &[Value]) -> SqlResult<Value> {
        let bytes = |found: Option<Vec<u8>>| found.map_or(Value::Null, Value::Bytea);
        let kind = match name.contains("asymkey") {
            true => KeyKind::AsymmetricKey,
            false => KeyKind::Certificate,
        };
        Ok(match (name, values) {
            ("encryptbykey", [guid, plain, rest @ ..]) => match guid {
                Value::Uuid(guid) => match self.open_key(guid) {
                    Some(key) => {
                        match encrypted(&key.secret, &bytes_of(plain), authenticator(rest))? {
                            Some(body) => Value::Bytea([&swapped(*guid)[..], &body].concat()),
                            None => Value::Null,
                        }
                    }
                    None => Value::Null,
                },
                _ => Value::Null,
            },
            ("decryptbykey", [data, rest @ ..]) => {
                let data = bytes_of(data);
                bytes(
                    data.split_first_chunk::<GUID_BYTES>()
                        .and_then(|(guid, body)| {
                            decrypted(
                                &self.open_key(&swapped(*guid))?.secret,
                                body,
                                authenticator(rest),
                            )
                        }),
                )
            }
            ("encryptbypassphrase", [password, plain, rest @ ..]) => {
                let key = eggdb_crypto::sha256(&utf16(&password.to_text().unwrap_or_default()));
                bytes(encrypted(&key, &bytes_of(plain), authenticator(rest))?)
            }
            ("decryptbypassphrase", [password, data, rest @ ..]) => {
                let key = eggdb_crypto::sha256(&utf16(&password.to_text().unwrap_or_default()));
                bytes(decrypted(&key, &bytes_of(data), authenticator(rest)))
            }
            ("encryptbycert" | "encryptbyasymkey", [id, plain]) => {
                let public = self
                    .keys
                    .numbered(kind, id, None)
                    .and_then(|(_, object)| object.public_key());
                bytes(public.and_then(|key| {
                    eggdb_crypto::rsa_pkcs1v15_encrypt(&key, &bytes_of(plain), &mut fill).ok()
                }))
            }
            ("decryptbycert" | "decryptbyasymkey", [id, data, rest @ ..]) => bytes(
                self.keys
                    .numbered(kind, id, self.held)
                    .and_then(|(place, _)| self.keys.private_key(place, rest.first()))
                    .and_then(|key| eggdb_crypto::rsa_pkcs1v15_decrypt(&key, &bytes_of(data))),
            ),
            (
                "decryptbykeyautocert" | "decryptbykeyautoasymkey",
                [id, password, data, rest @ ..],
            ) => bytes(self.decrypted_by(kind, id, password, data, rest)),
            ("signbycert" | "signbyasymkey", [id, data, rest @ ..]) => bytes(
                self.keys
                    .numbered(kind, id, self.held)
                    .and_then(|(place, _)| self.keys.private_key(place, rest.first()))
                    .and_then(|key| signature_with(&key, &bytes_of(data))),
            ),
            ("verifysignedbycert" | "verifysignedbyasymkey", [id, data, signature]) => {
                match self.keys.numbered(kind, id, None) {
                    Some((_, object)) => Value::Integer(i32::from(is_signed_with(
                        object,
                        &bytes_of(data),
                        &bytes_of(signature),
                    ))),
                    None => Value::Null,
                }
            }
            ("key_guid", [name]) => self
                .named(KeyKind::SymmetricKey, name)
                .map_or(Value::Null, |object| Value::Uuid(object.guid)),
            ("key_id", [name]) => self
                .named(KeyKind::SymmetricKey, name)
                .map_or(Value::Null, |object| Value::Integer(object.id)),
            ("cert_id", [name]) => self
                .named(KeyKind::Certificate, name)
                .map_or(Value::Null, |object| Value::Integer(object.id)),
            ("asymkey_id", [name]) => self
                .named(KeyKind::AsymmetricKey, name)
                .map_or(Value::Null, |object| Value::Integer(object.id)),
            ("cert_name", [id]) => self
                .keys
                .numbered(KeyKind::Certificate, id, None)
                .map_or(Value::Null, |(_, object)| Value::Text(object.name.clone())),
            ("key_name", [given]) => {
                let guid = match given {
                    Value::Uuid(guid) => Some(*guid),
                    other => bytes_of(other)
                        .first_chunk::<GUID_BYTES>()
                        .map(|guid| swapped(*guid)),
                };
                self.keys
                    .objects
                    .iter()
                    .find(|object| {
                        object.kind == KeyKind::SymmetricKey && Some(object.guid) == guid
                    })
                    .map_or(Value::Null, |object| Value::Text(object.name.clone()))
            }
            ("certencoded", [id]) => bytes(
                self.keys
                    .numbered(KeyKind::Certificate, id, None)
                    .map(|(_, object)| object.public.clone()),
            ),
            ("certprivatekey", [id, password, rest @ ..]) => {
                let Some((place, object)) = self.keys.numbered(KeyKind::Certificate, id, self.held)
                else {
                    return Ok(Value::Null);
                };
                let secret = match rest.first().filter(|password| !password.is_null()) {
                    Some(password) => password
                        .to_text()
                        .and_then(|password| password_secret(object, &password)),
                    None => self.keys.secrets.get(place).cloned().flatten(),
                };
                match secret {
                    Some(secret) => Value::Bytea(
                        encrypted_private_key_info(
                            &secret,
                            &password.to_text().unwrap_or_default(),
                            &mut fill,
                        )
                        .map_err(|error| SqlError::new(SqlState::IO_ERROR, error.to_string()))?,
                    ),
                    None => Value::Null,
                }
            }
            ("certproperty", [id, property]) => self
                .keys
                .numbered(KeyKind::Certificate, id, None)
                .and_then(|(_, object)| certificate_property(object, &property.to_text()?))
                .unwrap_or(Value::Null),
            ("asymkeyproperty" | "symkeyproperty", [id, property]) => {
                let kind = if name == "symkeyproperty" {
                    KeyKind::SymmetricKey
                } else {
                    kind
                };
                let property = property.to_text().unwrap_or_default().to_ascii_lowercase();
                match (self.keys.numbered(kind, id, None), property.as_str()) {
                    (Some((_, object)), "algorithm_desc") => Value::Text(match kind {
                        KeyKind::SymmetricKey => object.algorithm.clone(),
                        _ => format!("RSA_{}", object.algorithm),
                    }),
                    _ => Value::Null,
                }
            }
            _ => {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("The {name} function was given a wrong number of arguments."),
                )
                .with_sqlserver_code(174));
            }
        })
    }
}

fn certificate_property(object: &KeyObject, property: &str) -> Option<Value> {
    let certificate = object.certificate()?;
    let time = |seconds: i64| Value::Timestamp(seconds.saturating_mul(1_000_000));
    Some(match property.to_ascii_lowercase().as_str() {
        "expiry_date" => time(certificate.not_after_unix_seconds()),
        "start_date" => time(certificate.not_before_unix_seconds()),
        "issuer_name" => Value::Text(shown_name(certificate.issuer())),
        "subject" => Value::Text(shown_name(certificate.subject())),
        "cert_serial_number" => Value::Text(serial_text(&certificate)),
        _ => return None,
    })
}

/// A certificate's name as SQL Server shows it: the common name alone when that is all it has.
pub(crate) fn shown_name(name: &eggdb_auth::tls::x509::DistinguishedName) -> String {
    match name.common_names() {
        [only] => only.clone(),
        _ => name.one_line(),
    }
}

pub(crate) fn serial_text(certificate: &Certificate) -> String {
    let bytes: Vec<String> = certificate
        .serial_number()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    bytes.join(" ")
}

pub(crate) fn is_function(name: &str) -> bool {
    crate::constraints::current_dialect() == crate::Dialect::SqlServer && FUNCTIONS.contains(&name)
}

/// The value of one of SQL Server's functions over keys; `None` for another name or dialect.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if !is_function(name) {
        return None;
    }
    if name == "crypt_gen_random" {
        let length = values
            .first()
            .and_then(Value::as_integer)
            .filter(|length| (1..=8000).contains(length));
        return Some(match length {
            Some(length) => {
                let mut bytes = vec![0u8; length as usize];
                crate::random::fill(&mut bytes).map(|()| Value::Bytea(bytes))
            }
            None => Ok(Value::Null),
        });
    }
    let needed = match name {
        "decryptbykeyautocert" | "decryptbykeyautoasymkey" => values
            .first()
            .into_iter()
            .chain(values.get(2))
            .any(Value::is_null),
        _ => values.iter().take(2).any(Value::is_null),
    };
    if needed {
        return Some(Ok(Value::Null));
    }
    Some(crate::key_ring::with_keys(|keys| keys.call(name, values)))
}

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    if !is_function(name) {
        return None;
    }
    Some(match name {
        "key_guid" => SqlType::Uuid,
        "key_id" | "cert_id" | "asymkey_id" | "verifysignedbycert" | "verifysignedbyasymkey" => {
            SqlType::Integer
        }
        "key_name" | "cert_name" | "certproperty" | "asymkeyproperty" | "symkeyproperty" => {
            SqlType::Text
        }
        _ => SqlType::Bytea,
    })
}

/// The keys and signatures as the catalogs list them.
#[derive(Debug, Clone, Default)]
pub(crate) struct KeyCatalog {
    pub(crate) objects: Vec<Arc<KeyObject>>,
    pub(crate) signatures: Vec<ModuleSignature>,
}

impl KeyCatalog {
    pub(crate) fn load(reader: &dyn KeyValueRead) -> SqlResult<Self> {
        Ok(Self {
            objects: every(reader)?.into_iter().map(Arc::new).collect(),
            signatures: every_signature(reader)?,
        })
    }

    pub(crate) fn of_kind(&self, kind: KeyKind) -> impl Iterator<Item = &KeyObject> {
        self.objects
            .iter()
            .map(Arc::as_ref)
            .filter(move |object| object.kind == kind)
    }
}
