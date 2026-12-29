//! The database's key store: the keys its encrypted columns and the keys and certificates made with
//! SQL are encrypted with, each sealed under one root key. The root key is kept in the database,
//! where the encryption of the file protects it, or only encrypted with a password, so that the
//! data stays unreadable until someone opens the store.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use eggdb_crypto::{AEAD_NONCE_BYTES, AEAD_TAG_BYTES, AesGcm, Sha256, hkdf_expand, hkdf_extract};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub(crate) const KEY_VAULT_SPACE: u8 = 0x33;
const HEADER: u8 = 0;
const COLUMN_KEYS: u8 = 1;
const TENANT_KEYS: u8 = 2;
const NAMED_SECRETS: u8 = 3;
const SECRETS_CHANGE: u8 = 5;
const RECORD_VERSION: u8 = 1;
const ROOT_STORED: u8 = 1;
const ROOT_UNDER_PASSWORD: u8 = 2;
const KEY_BYTES: usize = 32;
const SALT_BYTES: usize = 16;
const PASSWORD_ROUNDS: u32 = if cfg!(test) { 1_000 } else { 600_000 };
const MOST_PASSWORD_ROUNDS: u32 = 10_000_000;
const LONGEST_TENANT_BYTES: usize = 256;

type SecretKey = [u8; KEY_BYTES];

struct PasswordSeal {
    salt: [u8; SALT_BYTES],
    rounds: u32,
    sealed_root: Vec<u8>,
}

struct Header {
    vault: u64,
    change: u64,
    stored_root: Option<SecretKey>,
    password: Option<PasswordSeal>,
}

/// What the key store of a database is like, for the catalogs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VaultStatus {
    pub(crate) open: bool,
    pub(crate) opens_by_itself: bool,
    pub(crate) has_password: bool,
}

/// The key of an encrypted column, or of one tenant's values in it.
pub(crate) struct ColumnKey {
    cipher: AesGcm,
    blinding: SecretKey,
}

impl std::fmt::Debug for ColumnKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ColumnKey(..)")
    }
}

impl ColumnKey {
    fn of(secret: &SecretKey) -> SqlResult<Self> {
        let pseudorandom = hkdf_extract::<Sha256>(b"EggDB column encryption", secret);
        let mut encryption = [0u8; KEY_BYTES];
        let mut blinding = [0u8; KEY_BYTES];
        let derived = hkdf_expand::<Sha256>(&pseudorandom, b"AES-256-GCM", &mut encryption)
            .and_then(|()| {
                hkdf_expand::<Sha256>(&pseudorandom, b"HMAC-SHA-256 index", &mut blinding)
            });
        derived.map_err(|_| damaged())?;
        Ok(Self {
            cipher: AesGcm::new(&encryption).map_err(|_| damaged())?,
            blinding,
        })
    }

    /// `plain` encrypted under a nonce of its own, with the key's number `id` bound to it.
    pub(crate) fn seal(&self, id: u64, plain: &[u8]) -> SqlResult<Vec<u8>> {
        sealed(&self.cipher, &id.to_be_bytes(), plain)
    }

    pub(crate) fn open(&self, id: u64, data: &[u8]) -> SqlResult<Vec<u8>> {
        opened(&self.cipher, &id.to_be_bytes(), data)
            .ok_or_else(|| crate::encoding::corrupt("encrypted value"))
    }

    /// What stands for `plain` in an index: equal values give equal bytes, which say nothing
    /// else about the value.
    pub(crate) fn blinded(&self, plain: &[u8]) -> Vec<u8> {
        eggdb_crypto::hmac_sha256(&self.blinding, plain)[..16].to_vec()
    }
}

/// A key as this process holds it.
#[derive(Debug, Clone)]
pub(crate) enum HeldKey {
    Usable(Arc<ColumnKey>),
    /// The key was destroyed, so what it encrypted cannot be read again.
    Destroyed,
}

struct OpenVault {
    root: SecretKey,
    change: Option<u64>,
}

#[derive(Default)]
struct Process {
    vaults: HashMap<u64, OpenVault>,
    keys: HashMap<u64, (u64, HeldKey)>,
}

static PROCESS: LazyLock<RwLock<Process>> = LazyLock::new(RwLock::default);

fn process() -> RwLockReadGuard<'static, Process> {
    PROCESS.read().unwrap_or_else(PoisonError::into_inner)
}

fn process_mut() -> RwLockWriteGuard<'static, Process> {
    PROCESS.write().unwrap_or_else(PoisonError::into_inner)
}

fn damaged() -> SqlError {
    crate::encoding::corrupt("key store")
}

pub(crate) fn closed() -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        "the database's key store is closed, so its encrypted columns and keys cannot be used",
    )
    .with_hint("Open it with ADMINISTER KEY MANAGEMENT SET KEYSTORE OPEN IDENTIFIED BY <password>.")
    .with_oracle_code(28365)
}

fn wrong_password() -> SqlError {
    SqlError::new(
        SqlState::INVALID_PASSWORD,
        "the password does not open the database's key store",
    )
    .with_oracle_code(28353)
}

fn random<const N: usize>() -> SqlResult<[u8; N]> {
    let mut bytes = [0u8; N];
    crate::random::fill(&mut bytes)?;
    Ok(bytes)
}

fn random_number() -> SqlResult<u64> {
    loop {
        let number = u64::from_be_bytes(random()?);
        if number != 0 {
            return Ok(number);
        }
    }
}

/// `plain` encrypted with `cipher`: a random nonce, the encrypted bytes and the tag.
pub(crate) fn sealed(cipher: &AesGcm, context: &[u8], plain: &[u8]) -> SqlResult<Vec<u8>> {
    let nonce: [u8; AEAD_NONCE_BYTES] = random()?;
    let mut out = Vec::with_capacity(AEAD_NONCE_BYTES + plain.len() + AEAD_TAG_BYTES);
    out.extend_from_slice(&nonce);
    let mut body = plain.to_vec();
    let tag = cipher.seal_in_place(&nonce, context, &mut body);
    out.extend_from_slice(&body);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// What [`sealed`] encrypted, or `None` when the key, the context or a byte differs.
pub(crate) fn opened(cipher: &AesGcm, context: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let (nonce, rest) = data.split_first_chunk::<AEAD_NONCE_BYTES>()?;
    let (body, tag) = rest.split_last_chunk::<AEAD_TAG_BYTES>()?;
    let mut plain = body.to_vec();
    cipher.open_in_place(nonce, context, &mut plain, tag).ok()?;
    Some(plain)
}

fn root_cipher(root: &SecretKey) -> SqlResult<AesGcm> {
    AesGcm::new(root).map_err(|_| damaged())
}

fn password_cipher(password: &str, salt: &[u8], rounds: u32) -> SqlResult<AesGcm> {
    let mut key = [0u8; KEY_BYTES];
    eggdb_crypto::pbkdf2_hmac_sha256(password.as_bytes(), salt, rounds, &mut key);
    root_cipher(&key)
}

fn space(kind: u8) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(KEY_VAULT_SPACE);
    key.push(kind);
    key
}

fn column_key_place(id: u64) -> Vec<u8> {
    let mut key = space(COLUMN_KEYS);
    key.extend_from_slice(&id.to_be_bytes());
    key
}

fn tenant_places(column_key: u64) -> Vec<u8> {
    let mut key = space(TENANT_KEYS);
    key.extend_from_slice(&column_key.to_be_bytes());
    key
}

fn tenant_place(column_key: u64, tenant: &str) -> Vec<u8> {
    let mut key = tenant_places(column_key);
    if tenant.len() <= LONGEST_TENANT_BYTES {
        key.push(0);
        key.extend_from_slice(tenant.as_bytes());
    } else {
        key.push(1);
        key.extend_from_slice(&eggdb_crypto::sha256(tenant.as_bytes()));
    }
    key
}

fn secret_place(class: u8, name: &str) -> Vec<u8> {
    let mut key = space(NAMED_SECRETS);
    key.push(class);
    key.extend_from_slice(name.as_bytes());
    key
}

impl Header {
    fn read(reader: &dyn KeyValueRead) -> SqlResult<Option<Self>> {
        match reader.get(&space(HEADER))? {
            Some(bytes) => Self::decode(&bytes).map(Some).ok_or_else(damaged),
            None => Ok(None),
        }
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (&[RECORD_VERSION], rest) = bytes.split_first_chunk::<1>()? else {
            return None;
        };
        let (vault, rest) = rest.split_first_chunk::<8>()?;
        let (change, rest) = rest.split_first_chunk::<8>()?;
        let (&[kept], mut rest) = rest.split_first_chunk::<1>()?;
        let mut stored_root = None;
        if kept & ROOT_STORED != 0 {
            let (root, after) = rest.split_first_chunk::<KEY_BYTES>()?;
            stored_root = Some(*root);
            rest = after;
        }
        let mut password = None;
        if kept & ROOT_UNDER_PASSWORD != 0 {
            let (salt, after) = rest.split_first_chunk::<SALT_BYTES>()?;
            let (rounds, after) = after.split_first_chunk::<4>()?;
            let rounds = u32::from_be_bytes(*rounds);
            if !(1..=MOST_PASSWORD_ROUNDS).contains(&rounds) {
                return None;
            }
            password = Some(PasswordSeal {
                salt: *salt,
                rounds,
                sealed_root: after.to_vec(),
            });
        }
        Some(Self {
            vault: u64::from_be_bytes(*vault),
            change: u64::from_be_bytes(*change),
            stored_root,
            password,
        })
    }

    fn write(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        let mut out = vec![RECORD_VERSION];
        out.extend_from_slice(&self.vault.to_be_bytes());
        out.extend_from_slice(&self.change.to_be_bytes());
        let mut kept = 0;
        if self.stored_root.is_some() {
            kept |= ROOT_STORED;
        }
        if self.password.is_some() {
            kept |= ROOT_UNDER_PASSWORD;
        }
        out.push(kept);
        if let Some(root) = &self.stored_root {
            out.extend_from_slice(root);
        }
        if let Some(password) = &self.password {
            out.extend_from_slice(&password.salt);
            out.extend_from_slice(&password.rounds.to_be_bytes());
            out.extend_from_slice(&password.sealed_root);
        }
        writer.put(&space(HEADER), &out)
    }

    fn known_root(&self) -> Option<SecretKey> {
        self.stored_root
            .or_else(|| process().vaults.get(&self.vault).map(|open| open.root))
    }

    fn root_under(&self, password: &str) -> SqlResult<SecretKey> {
        let seal = self.password.as_ref().ok_or_else(|| {
            SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "the database's key store has no password",
            )
        })?;
        password_cipher(password, &seal.salt, seal.rounds)
            .ok()
            .and_then(|cipher| opened(&cipher, &self.vault.to_be_bytes(), &seal.sealed_root))
            .and_then(|root| root.try_into().ok())
            .ok_or_else(wrong_password)
    }

    fn seal_under(&mut self, password: &str, root: &SecretKey) -> SqlResult<()> {
        if password.is_empty() {
            return Err(SqlError::new(
                SqlState::INVALID_PASSWORD,
                "the key store's password must not be empty",
            ));
        }
        let salt: [u8; SALT_BYTES] = random()?;
        let cipher = password_cipher(password, &salt, PASSWORD_ROUNDS)?;
        self.password = Some(PasswordSeal {
            salt,
            rounds: PASSWORD_ROUNDS,
            sealed_root: sealed(&cipher, &self.vault.to_be_bytes(), root)?,
        });
        Ok(())
    }

    /// Records that the store changed, so every process reads its keys again. A process that is
    /// up to date with the state before stays so.
    fn write_changed(&mut self, writer: &mut dyn KeyValueWrite, root: SecretKey) -> SqlResult<()> {
        let before = std::mem::replace(&mut self.change, random_number()?);
        self.write(writer)?;
        let mut process = process_mut();
        let open = process
            .vaults
            .entry(self.vault)
            .or_insert(OpenVault { root, change: None });
        open.root = root;
        if open.change == Some(before) {
            open.change = Some(self.change);
        }
        Ok(())
    }
}

fn header_of(reader: &dyn KeyValueRead) -> SqlResult<Header> {
    Header::read(reader)?.ok_or_else(|| {
        SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "the database has no key store",
        )
        .with_hint("Make one with ADMINISTER KEY MANAGEMENT CREATE KEYSTORE IDENTIFIED BY <password>, or encrypt a column, which makes one that opens by itself.")
        .with_oracle_code(28367)
    })
}

/// The store's header and its root key, made now when the database has no store yet: one that
/// opens by itself.
fn header_and_root(writer: &mut dyn KeyValueWrite) -> SqlResult<(Header, SecretKey)> {
    if let Some(header) = Header::read(&*writer)? {
        let root = header.known_root().ok_or_else(closed)?;
        return Ok((header, root));
    }
    let root: SecretKey = random()?;
    let mut header = Header {
        vault: random_number()?,
        change: 0,
        stored_root: Some(root),
        password: None,
    };
    header.write_changed(writer, root)?;
    Ok((header, root))
}

pub(crate) fn status(reader: &dyn KeyValueRead) -> SqlResult<Option<VaultStatus>> {
    Ok(Header::read(reader)?.map(|header| VaultStatus {
        open: header.known_root().is_some(),
        opens_by_itself: header.stored_root.is_some(),
        has_password: header.password.is_some(),
    }))
}

/// Brings the process's keys up to date with the store in `reader`, when the store is open.
pub(crate) fn ensure_loaded(reader: &dyn KeyValueRead) -> SqlResult<()> {
    let Some(header) = Header::read(reader)? else {
        return Ok(());
    };
    let current = process()
        .vaults
        .get(&header.vault)
        .is_some_and(|open| open.change == Some(header.change));
    if current {
        return Ok(());
    }
    let Some(root) = header.known_root() else {
        return Ok(());
    };
    load(reader, &header, root)
}

fn load(reader: &dyn KeyValueRead, header: &Header, root: SecretKey) -> SqlResult<()> {
    let cipher = root_cipher(&root)?;
    let start = space(COLUMN_KEYS);
    let mut keys = Vec::new();
    let mut fits = true;
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |place, record| {
            let id = place
                .get(start.len()..)
                .and_then(|id| id.try_into().ok())
                .map(u64::from_be_bytes)
                .ok_or_else(damaged)?;
            match record {
                [RECORD_VERSION] => keys.push((id, HeldKey::Destroyed)),
                [RECORD_VERSION, sealed @ ..] => {
                    let Some(secret) = opened(&cipher, &id.to_be_bytes(), sealed) else {
                        fits = false;
                        return Ok(false);
                    };
                    let secret: SecretKey = secret.try_into().map_err(|_| damaged())?;
                    keys.push((id, HeldKey::Usable(Arc::new(ColumnKey::of(&secret)?))));
                }
                _ => return Err(damaged()),
            }
            Ok(true)
        },
    )?;
    let mut process = process_mut();
    process.keys.retain(|_, (vault, _)| *vault != header.vault);
    if !fits {
        process.vaults.remove(&header.vault);
        return match header.stored_root {
            Some(_) => Err(damaged()),
            None => Ok(()),
        };
    }
    for (id, key) in keys {
        process.keys.insert(id, (header.vault, key));
    }
    process.vaults.insert(
        header.vault,
        OpenVault {
            root,
            change: Some(header.change),
        },
    );
    Ok(())
}

/// The key numbered `id`; an error when its store is closed.
pub(crate) fn key(id: u64) -> SqlResult<HeldKey> {
    process()
        .keys
        .get(&id)
        .map(|(_, key)| key.clone())
        .ok_or_else(closed)
}

/// Makes a key for a column, or for one tenant's values in a column, and returns its number.
pub(crate) fn new_key(writer: &mut dyn KeyValueWrite) -> SqlResult<u64> {
    let (mut header, root) = header_and_root(writer)?;
    ensure_loaded(&*writer)?;
    let id = random_number()?;
    let secret: SecretKey = random()?;
    let mut record = vec![RECORD_VERSION];
    record.extend_from_slice(&sealed(&root_cipher(&root)?, &id.to_be_bytes(), &secret)?);
    writer.put(&column_key_place(id), &record)?;
    header.write_changed(writer, root)?;
    let key = HeldKey::Usable(Arc::new(ColumnKey::of(&secret)?));
    process_mut().keys.insert(id, (header.vault, key));
    Ok(id)
}

/// The number of the key that encrypts `tenant`'s values in the column of `column_key`, made now
/// when the tenant has none yet. Refuses a tenant whose key was destroyed.
pub(crate) fn tenant_key(
    writer: &mut dyn KeyValueWrite,
    column_key: u64,
    tenant: &str,
) -> SqlResult<u64> {
    let place = tenant_place(column_key, tenant);
    if let Some(id) = writer.get(&place)? {
        let id = id
            .as_slice()
            .try_into()
            .map(u64::from_be_bytes)
            .map_err(|_| damaged())?;
        return match key(id)? {
            HeldKey::Usable(_) => Ok(id),
            HeldKey::Destroyed => Err(SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "the encryption key of \"{tenant}\" was destroyed, so nothing more can be stored for it"
                ),
            )),
        };
    }
    let id = new_key(writer)?;
    writer.put(&place, &id.to_be_bytes())?;
    Ok(id)
}

/// Destroys the key of `tenant`'s values in the column of `column_key`, which nobody can read
/// again; whether the tenant had one.
pub(crate) fn destroy_tenant_key(
    writer: &mut dyn KeyValueWrite,
    column_key: u64,
    tenant: &str,
) -> SqlResult<bool> {
    let (mut header, root) = header_and_root(writer)?;
    let Some(id) = writer.get(&tenant_place(column_key, tenant))? else {
        return Ok(false);
    };
    let id = id
        .as_slice()
        .try_into()
        .map(u64::from_be_bytes)
        .map_err(|_| damaged())?;
    writer.put(&column_key_place(id), &[RECORD_VERSION])?;
    header.write_changed(writer, root)?;
    Ok(true)
}

/// Removes a column's key and those of its tenants, once nothing is encrypted with them.
pub(crate) fn forget_key(writer: &mut dyn KeyValueWrite, column_key: u64) -> SqlResult<()> {
    let start = tenant_places(column_key);
    let mut tenants = Vec::new();
    writer.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |place, id| {
            let id = id
                .try_into()
                .map(u64::from_be_bytes)
                .map_err(|_| damaged())?;
            tenants.push((place.to_vec(), id));
            Ok(true)
        },
    )?;
    for (place, id) in tenants {
        writer.delete(&place)?;
        writer.delete(&column_key_place(id))?;
    }
    writer.delete(&column_key_place(column_key))
}

/// Makes the store's root key open only with `password`. A database whose store opened by itself
/// keeps its keys.
pub(crate) fn create(writer: &mut dyn KeyValueWrite, password: &str) -> SqlResult<()> {
    if Header::read(&*writer)?.is_some_and(|header| header.password.is_some()) {
        return Err(SqlError::new(
            SqlState::DUPLICATE_OBJECT,
            "the database already has a key store with a password",
        )
        .with_oracle_code(46630));
    }
    let (mut header, root) = header_and_root(writer)?;
    header.seal_under(password, &root)?;
    header.stored_root = None;
    header.write_changed(writer, root)
}

/// Makes the store with `password` and lets it open by itself too, as SQL Server's `CREATE MASTER
/// KEY` does.
pub(crate) fn create_open(writer: &mut dyn KeyValueWrite, password: &str) -> SqlResult<()> {
    let (mut header, root) = header_and_root(writer)?;
    if header.password.is_some() {
        return Err(SqlError::new(
            SqlState::DUPLICATE_OBJECT,
            "There is already a master key in the database. Please drop it before performing this statement.",
        )
        .with_sqlserver_code(15578));
    }
    header.seal_under(password, &root)?;
    header.stored_root = Some(root);
    header.write_changed(writer, root)
}

/// Draws a new root key, sealed under `password` from now on; the store must be open.
pub(crate) fn regenerate(writer: &mut dyn KeyValueWrite, password: &str) -> SqlResult<()> {
    let mut header = header_of(&*writer)?;
    let root = header.known_root().ok_or_else(closed)?;
    header.seal_under(password, &root)?;
    header.write_changed(writer, root)?;
    renew_root(writer, Some(password))
}

/// Takes the store's password away, so that it opens by itself only.
pub(crate) fn forget_password(writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
    let mut header = header_of(&*writer)?;
    let root = header.known_root().ok_or_else(closed)?;
    header.password = None;
    header.stored_root = Some(root);
    header.write_changed(writer, root)
}

/// Opens the store with its password for this process, until [`close`] or its end.
pub(crate) fn open(reader: &dyn KeyValueRead, password: &str) -> SqlResult<()> {
    let header = header_of(reader)?;
    let root = header.root_under(password)?;
    load(reader, &header, root)
}

/// Forgets the store's keys in this process. A store that opens by itself is refused.
pub(crate) fn close(reader: &dyn KeyValueRead, password: Option<&str>) -> SqlResult<()> {
    let header = header_of(reader)?;
    if let Some(password) = password {
        header.root_under(password)?;
    }
    if header.stored_root.is_some() {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "the database's key store opens by itself, so it cannot be closed",
        )
        .with_hint("Make it open with its password only: ADMINISTER KEY MANAGEMENT DROP AUTO_LOGIN KEYSTORE."));
    }
    let mut process = process_mut();
    process.vaults.remove(&header.vault);
    process.keys.retain(|_, (vault, _)| *vault != header.vault);
    Ok(())
}

/// Changes the store's password.
pub(crate) fn change_password(
    writer: &mut dyn KeyValueWrite,
    old: &str,
    new: &str,
) -> SqlResult<()> {
    let mut header = header_of(&*writer)?;
    let root = header.root_under(old)?;
    header.seal_under(new, &root)?;
    header.write_changed(writer, root)
}

/// Keeps the root key in the database too, so that the store opens by itself, or no longer.
pub(crate) fn set_opens_by_itself(
    writer: &mut dyn KeyValueWrite,
    password: Option<&str>,
    wanted: bool,
) -> SqlResult<()> {
    let mut header = header_of(&*writer)?;
    let root = match password {
        Some(password) => header.root_under(password)?,
        None => header.known_root().ok_or_else(closed)?,
    };
    if !wanted && header.password.is_none() {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "the database's key store has no password, so it must open by itself",
        )
        .with_hint("Give it one first: ADMINISTER KEY MANAGEMENT CREATE KEYSTORE IDENTIFIED BY <password>."));
    }
    header.stored_root = wanted.then_some(root);
    header.write_changed(writer, root)
}

/// Draws a new root key and seals every key and secret of the store under it. A store with a
/// password needs it, because the new root key is sealed under it too.
pub(crate) fn renew_root(writer: &mut dyn KeyValueWrite, password: Option<&str>) -> SqlResult<()> {
    let (mut header, old_root) = header_and_root(writer)?;
    let new_root: SecretKey = random()?;
    if header.password.is_some() {
        let password = password.ok_or_else(|| {
            SqlError::new(
                SqlState::INVALID_PASSWORD,
                "the key store's password is needed to renew its key",
            )
            .with_hint("Add IDENTIFIED BY <password>.")
            .with_oracle_code(28353)
        })?;
        header.root_under(password)?;
        header.seal_under(password, &new_root)?;
    }
    let (old_cipher, new_cipher) = (root_cipher(&old_root)?, root_cipher(&new_root)?);
    for kind in [COLUMN_KEYS, NAMED_SECRETS] {
        let start = space(kind);
        let mut records = Vec::new();
        writer.scan(
            &start,
            &prefix_end(&start),
            ScanDirection::Forward,
            &mut |place, record| {
                let context = place.get(start.len()..).unwrap_or_default();
                if let [RECORD_VERSION, held @ ..] = record
                    && !held.is_empty()
                {
                    let plain = opened(&old_cipher, context, held).ok_or_else(damaged)?;
                    records.push((place.to_vec(), context.to_vec(), plain));
                }
                Ok(true)
            },
        )?;
        for (place, context, plain) in records {
            let mut record = vec![RECORD_VERSION];
            record.extend_from_slice(&sealed(&new_cipher, &context, &plain)?);
            writer.put(&place, &record)?;
        }
    }
    if header.stored_root.is_some() {
        header.stored_root = Some(new_root);
    }
    header.write_changed(writer, new_root)
}

/// Keeps `secret` in the store as `name` of the kind `class`, in place of what was there.
pub(crate) fn put_secret(
    writer: &mut dyn KeyValueWrite,
    class: u8,
    name: &str,
    secret: &[u8],
) -> SqlResult<()> {
    let (_, root) = header_and_root(writer)?;
    let place = secret_place(class, name);
    let context = place.get(space(NAMED_SECRETS).len()..).unwrap_or_default();
    let mut record = vec![RECORD_VERSION];
    record.extend_from_slice(&sealed(&root_cipher(&root)?, context, secret)?);
    writer.put(&place, &record)
}

/// The secret [`put_secret`] kept; an error when the store is closed.
pub(crate) fn secret(
    reader: &dyn KeyValueRead,
    class: u8,
    name: &str,
) -> SqlResult<Option<Vec<u8>>> {
    let place = secret_place(class, name);
    let Some(record) = reader.get(&place)? else {
        return Ok(None);
    };
    let root = header_of(reader)?.known_root().ok_or_else(closed)?;
    let context = place.get(space(NAMED_SECRETS).len()..).unwrap_or_default();
    match record.as_slice() {
        [RECORD_VERSION, held @ ..] => opened(&root_cipher(&root)?, context, held)
            .map(Some)
            .ok_or_else(damaged),
        _ => Err(damaged()),
    }
}

/// The mark [`mark_secrets_changed`] left last; 0 when no named secret was ever kept.
pub(crate) fn secrets_change(reader: &dyn KeyValueRead) -> SqlResult<u64> {
    match reader.get(&space(SECRETS_CHANGE))? {
        Some(mark) => mark
            .as_slice()
            .try_into()
            .map(u64::from_be_bytes)
            .map_err(|_| damaged()),
        None => Ok(0),
    }
}

pub(crate) fn mark_secrets_changed(writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
    writer.put(&space(SECRETS_CHANGE), &random_number()?.to_be_bytes())
}

pub(crate) fn forget_secret(
    writer: &mut dyn KeyValueWrite,
    class: u8,
    name: &str,
) -> SqlResult<bool> {
    let place = secret_place(class, name);
    if writer.get(&place)?.is_none() {
        return Ok(false);
    }
    writer.delete(&place)?;
    Ok(true)
}

/// The names of the secrets of the kind `class`, in order.
pub(crate) fn secret_names(reader: &dyn KeyValueRead, class: u8) -> SqlResult<Vec<String>> {
    let start = secret_place(class, "");
    let mut names = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |place, _| {
            let name = place.get(start.len()..).unwrap_or_default();
            names.push(String::from_utf8(name.to_vec()).map_err(|_| damaged())?);
            Ok(true)
        },
    )?;
    Ok(names)
}
