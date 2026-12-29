//! MySQL's encryption and compression functions: `AES_ENCRYPT` in every mode
//! `block_encryption_mode` names and with its key derivation functions, `RANDOM_BYTES`, `COMPRESS`,
//! and the keyring functions, whose keys are in the database's key store.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::key_ring::{self, KeyringChange};
use crate::session::server_actions::{ServerAction, queue};
use crate::types::{SqlType, Value};
use eggdb_crypto::{
    AES_BLOCK_BYTES, Aes, Sha512, cbc_decrypt, cbc_encrypt, hkdf_expand, hkdf_extract,
    pkcs7_padded, pkcs7_unpadded_length,
};

pub(crate) const ENCRYPT: &str = "mysql_aes_encrypt";
pub(crate) const DECRYPT: &str = "mysql_aes_decrypt";
pub(crate) const MODE_VARIABLE: &str = "block_encryption_mode";
pub(crate) const DEFAULT_MODE: &str = "aes-128-ecb";
const LEAST_ROUNDS: i64 = 1000;
const MOST_ROUNDS: i64 = 65_535;
const MOST_RANDOM_BYTES: i64 = 1024;
const MOST_UNCOMPRESSED_BYTES: usize = 1 << 30;
const LONGEST_KEYRING_KEY: usize = 16_384;
const KEYRING_TYPES: [&str; 4] = ["AES", "RSA", "DSA", "SECRET"];

const FUNCTIONS: [&str; 13] = [
    ENCRYPT,
    DECRYPT,
    "random_bytes",
    "compress",
    "uncompress",
    "uncompressed_length",
    "keyring_key_generate",
    "keyring_key_store",
    "keyring_key_fetch",
    "keyring_key_length_fetch",
    "keyring_key_type_fetch",
    "keyring_key_remove",
    "validate_password_strength",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockMode {
    Ecb,
    Cbc,
    Cfb1,
    Cfb8,
    Cfb128,
    Ofb,
}

/// The key length in bytes and the block mode `name` stands for, such as `aes-256-cbc`.
fn mode_named(name: &str) -> Option<(usize, BlockMode)> {
    let lowered = name.to_ascii_lowercase();
    let (bits, mode) = lowered.strip_prefix("aes-")?.split_once('-')?;
    let bytes = match bits {
        "128" => 16,
        "192" => 24,
        "256" => 32,
        _ => return None,
    };
    let mode = match mode {
        "ecb" => BlockMode::Ecb,
        "cbc" => BlockMode::Cbc,
        "cfb1" => BlockMode::Cfb1,
        "cfb8" => BlockMode::Cfb8,
        "cfb128" => BlockMode::Cfb128,
        "ofb" => BlockMode::Ofb,
        _ => return None,
    };
    Some((bytes, mode))
}

/// Whether `block_encryption_mode` may be set to `name`.
pub(crate) fn is_mode(name: &str) -> bool {
    mode_named(name).is_some()
}

fn bytes_of(value: &Value) -> Vec<u8> {
    match value {
        Value::Bytea(bytes) => bytes.clone(),
        other => other.to_text().unwrap_or_default().into_bytes(),
    }
}

/// `key` folded into `length` bytes, as MySQL does with a key given without a derivation function.
fn folded(key: &[u8], length: usize) -> Vec<u8> {
    let mut folded = vec![0u8; length];
    for (at, byte) in key.iter().enumerate() {
        folded[at % length] ^= byte;
    }
    folded
}

fn keyed_block(cipher: &Aes, block: &[u8; AES_BLOCK_BYTES]) -> [u8; AES_BLOCK_BYTES] {
    let mut out = *block;
    cipher.encrypt_block(&mut out);
    out
}

fn shifted_in(register: &mut [u8; AES_BLOCK_BYTES], byte: u8) {
    register.rotate_left(1);
    register[AES_BLOCK_BYTES - 1] = byte;
}

fn shifted_in_bit(register: &mut [u8; AES_BLOCK_BYTES], bit: u8) {
    let whole = u128::from_be_bytes(*register) << 1 | u128::from(bit);
    *register = whole.to_be_bytes();
}

/// Runs a mode that turns the cipher into a stream over `data`, in place.
fn streamed(
    cipher: &Aes,
    mode: BlockMode,
    iv: &[u8; AES_BLOCK_BYTES],
    data: &mut [u8],
    decrypts: bool,
) {
    let mut register = *iv;
    match mode {
        BlockMode::Ofb => {
            for chunk in data.chunks_mut(AES_BLOCK_BYTES) {
                register = keyed_block(cipher, &register);
                for (byte, key) in chunk.iter_mut().zip(&register) {
                    *byte ^= key;
                }
            }
        }
        BlockMode::Cfb128 => {
            for chunk in data.chunks_mut(AES_BLOCK_BYTES) {
                let stream = keyed_block(cipher, &register);
                for ((byte, key), kept) in chunk.iter_mut().zip(&stream).zip(&mut register) {
                    let before = *byte;
                    *byte ^= key;
                    *kept = if decrypts { before } else { *byte };
                }
            }
        }
        BlockMode::Cfb8 => {
            for byte in data {
                let before = *byte;
                *byte ^= keyed_block(cipher, &register)[0];
                shifted_in(&mut register, if decrypts { before } else { *byte });
            }
        }
        BlockMode::Cfb1 => {
            for byte in data {
                let mut out = 0u8;
                for place in (0..8).rev() {
                    let given = *byte >> place & 1;
                    let made = given ^ keyed_block(cipher, &register)[0] >> 7;
                    out |= made << place;
                    shifted_in_bit(&mut register, if decrypts { given } else { made });
                }
                *byte = out;
            }
        }
        BlockMode::Ecb | BlockMode::Cbc => {}
    }
}

fn wrong_iv(function: &str) -> SqlError {
    SqlError::new(
        SqlState::MYSQL_GENERAL,
        format!("The initialization vector supplied to {function} is too short. Must be at least 16 bytes long"),
    )
    .with_vendor_code(1882)
}

fn derived_key(values: &[Value], key: &[u8], length: usize) -> SqlResult<Vec<u8>> {
    let Some(function) = values.first().filter(|name| !name.is_null()) else {
        return Ok(folded(key, length));
    };
    let name = function.to_text().unwrap_or_default().to_ascii_lowercase();
    let salt = values
        .get(1)
        .filter(|salt| !salt.is_null())
        .map(bytes_of)
        .unwrap_or_default();
    let mut derived = vec![0u8; length];
    match name.as_str() {
        "hkdf" => {
            let info = values
                .get(2)
                .filter(|info| !info.is_null())
                .map(bytes_of)
                .unwrap_or_default();
            let pseudorandom = hkdf_extract::<Sha512>(&salt, key);
            hkdf_expand::<Sha512>(&pseudorandom, &info, &mut derived)
                .map_err(|_| invalid("the key derivation failed"))?;
        }
        "pbkdf2_hmac" => {
            let rounds = match values.get(2).filter(|rounds| !rounds.is_null()) {
                Some(rounds) => rounds
                    .to_text()
                    .and_then(|text| text.trim().parse::<i64>().ok())
                    .filter(|rounds| (LEAST_ROUNDS..=MOST_ROUNDS).contains(rounds))
                    .ok_or_else(|| invalid("pbkdf2_hmac takes 1000 to 65535 iterations"))?,
                None => LEAST_ROUNDS,
            };
            eggdb_crypto::pbkdf2_hmac_sha512(key, &salt, rounds as u32, &mut derived);
        }
        _ => {
            return Err(invalid(format!(
                "'{name}' is not a key derivation function: use hkdf or pbkdf2_hmac"
            )));
        }
    }
    Ok(derived)
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::MYSQL_GENERAL, message).with_vendor_code(3235)
}

fn aes(values: &[Value], decrypts: bool) -> SqlResult<Value> {
    let function = if decrypts {
        "aes_decrypt"
    } else {
        "aes_encrypt"
    };
    let [mode, data, key, rest @ ..] = values else {
        return Err(parameter_count(function));
    };
    if rest.len() > 4 {
        return Err(parameter_count(function));
    }
    if data.is_null() || key.is_null() {
        return Ok(Value::Null);
    }
    let (length, mode) = mode
        .to_text()
        .and_then(|mode| mode_named(&mode))
        .ok_or_else(|| invalid("block_encryption_mode names no mode of AES"))?;
    let key = derived_key(rest.get(1..).unwrap_or_default(), &bytes_of(key), length)?;
    let cipher = Aes::new(&key).map_err(|_| invalid("the key has a wrong length"))?;
    let mut data = bytes_of(data);
    if mode == BlockMode::Ecb {
        return Ok(ecb(&cipher, data, decrypts));
    }
    let iv = rest
        .first()
        .filter(|iv| !iv.is_null())
        .map(bytes_of)
        .unwrap_or_default();
    let iv: [u8; AES_BLOCK_BYTES] = iv
        .first_chunk()
        .copied()
        .ok_or_else(|| wrong_iv(function))?;
    if mode != BlockMode::Cbc {
        streamed(&cipher, mode, &iv, &mut data, decrypts);
        return Ok(Value::Bytea(data));
    }
    if !decrypts {
        let mut blocks = pkcs7_padded(&data);
        cbc_encrypt(&cipher, &iv, &mut blocks).map_err(|_| invalid("the data cannot be padded"))?;
        return Ok(Value::Bytea(blocks));
    }
    let opened = cbc_decrypt(&cipher, &iv, &mut data).and_then(|()| pkcs7_unpadded_length(&data));
    Ok(match opened {
        Ok(length) => {
            data.truncate(length);
            Value::Bytea(data)
        }
        Err(_) => Value::Null,
    })
}

fn ecb(cipher: &Aes, data: Vec<u8>, decrypts: bool) -> Value {
    let mut blocks = if decrypts { data } else { pkcs7_padded(&data) };
    let (whole, rest) = blocks.as_chunks_mut::<AES_BLOCK_BYTES>();
    if !rest.is_empty() || whole.is_empty() {
        return Value::Null;
    }
    for block in whole {
        match decrypts {
            true => cipher.decrypt_block(block),
            false => cipher.encrypt_block(block),
        }
    }
    if decrypts {
        let Ok(length) = pkcs7_unpadded_length(&blocks) else {
            return Value::Null;
        };
        blocks.truncate(length);
    }
    Value::Bytea(blocks)
}

fn parameter_count(function: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("Incorrect parameter count in the call to native function '{function}'"),
    )
    .with_vendor_code(1582)
}

fn random_bytes(length: &Value) -> SqlResult<Value> {
    let length = length
        .as_integer()
        .filter(|length| (1..=MOST_RANDOM_BYTES).contains(length))
        .ok_or_else(|| {
            SqlError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                "length value is out of range in 'random_bytes'",
            )
            .with_vendor_code(1690)
        })?;
    let mut bytes = vec![0u8; length as usize];
    crate::random::fill(&mut bytes)?;
    Ok(Value::Bytea(bytes))
}

/// MySQL's `COMPRESS`: the data's length in four bytes, then zlib's form of it, with a full stop
/// after one that ends in a space.
fn compressed(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut out = (data.len() as u32 & 0x3FFF_FFFF).to_le_bytes().to_vec();
    out.extend_from_slice(&eggdb_content::zlib_deflate(data));
    if out.last() == Some(&b' ') {
        out.push(b'.');
    }
    out
}

fn uncompressed(data: &[u8]) -> Value {
    if data.is_empty() {
        return Value::Bytea(Vec::new());
    }
    let Some((length, body)) = data.split_first_chunk::<4>() else {
        return Value::Null;
    };
    let length = (u32::from_le_bytes(*length) & 0x3FFF_FFFF) as usize;
    if length > MOST_UNCOMPRESSED_BYTES {
        return Value::Null;
    }
    let body = match body {
        [kept @ .., b' ', b'.'] => &body[..kept.len() + 1],
        body => body,
    };
    match eggdb_content::zlib_inflate(body, length) {
        Ok(plain) if plain.len() == length => Value::Bytea(plain),
        _ => Value::Null,
    }
}

fn keyring_id(value: &Value) -> SqlResult<String> {
    value
        .to_text()
        .filter(|id| !id.is_empty() && !id.contains('\0'))
        .ok_or_else(|| invalid("a keyring key needs a name"))
}

fn keyring_type(value: &Value) -> SqlResult<String> {
    let kind = value.to_text().unwrap_or_default().to_ascii_uppercase();
    match KEYRING_TYPES.contains(&kind.as_str()) {
        true => Ok(kind),
        false => Err(invalid("a keyring key's type is AES, RSA, DSA or SECRET")),
    }
}

fn keyring(name: &str, values: &[Value]) -> SqlResult<Value> {
    if !key_ring::may_use() {
        return Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!(
                "{name}() needs a superuser or membership in \"{}\"",
                key_ring::USERS_ROLE
            ),
        ));
    }
    let id = values
        .first()
        .map(keyring_id)
        .transpose()?
        .unwrap_or_default();
    Ok(match (name, values) {
        ("keyring_key_generate", [_, kind, length]) => {
            let kind = keyring_type(kind)?;
            let length = length
                .as_integer()
                .and_then(|length| usize::try_from(length).ok())
                .filter(|length| (1..=LONGEST_KEYRING_KEY).contains(length))
                .ok_or_else(|| invalid("a keyring key is 1 to 16384 bytes long"))?;
            let mut key = vec![0u8; length];
            crate::random::fill(&mut key)?;
            queue(ServerAction::Keyring(KeyringChange::Store {
                id,
                kind,
                key,
            }))?;
            Value::BigInt(1)
        }
        ("keyring_key_store", [_, kind, key]) => {
            let kind = keyring_type(kind)?;
            let key = bytes_of(key);
            if key.is_empty() || key.len() > LONGEST_KEYRING_KEY {
                return Err(invalid("a keyring key is 1 to 16384 bytes long"));
            }
            queue(ServerAction::Keyring(KeyringChange::Store {
                id,
                kind,
                key,
            }))?;
            Value::BigInt(1)
        }
        ("keyring_key_remove", [_]) => {
            queue(ServerAction::Keyring(KeyringChange::Remove { id }))?;
            Value::BigInt(1)
        }
        ("keyring_key_fetch", [_]) => {
            key_ring::keyring_key(&id)?.map_or(Value::Null, |(_, key)| Value::Bytea(key))
        }
        ("keyring_key_length_fetch", [_]) => key_ring::keyring_key(&id)?
            .map_or(Value::Null, |(_, key)| Value::BigInt(key.len() as i64)),
        ("keyring_key_type_fetch", [_]) => {
            key_ring::keyring_key(&id)?.map_or(Value::Null, |(kind, _)| Value::Text(kind))
        }
        _ => return Err(parameter_count(name)),
    })
}

fn password_strength(password: &str) -> i64 {
    let length = password.chars().count();
    if length < 4 {
        return 0;
    }
    if length < 8 {
        return 25;
    }
    let has = |kind: fn(char) -> bool| password.chars().any(kind);
    let mixed = has(|c| c.is_lowercase())
        && has(|c| c.is_uppercase())
        && has(|c| c.is_ascii_digit())
        && has(|c| !c.is_alphanumeric());
    if mixed { 100 } else { 50 }
}

/// The value of one of MySQL's encryption functions; `None` for another name or dialect.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if crate::constraints::current_dialect() != crate::Dialect::MySql || !FUNCTIONS.contains(&name)
    {
        return None;
    }
    if name == ENCRYPT || name == DECRYPT {
        return Some(aes(values, name == DECRYPT));
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(match (name, values) {
        ("random_bytes", [length]) => random_bytes(length),
        ("compress", [data]) => Ok(Value::Bytea(compressed(&bytes_of(data)))),
        ("uncompress", [data]) => Ok(uncompressed(&bytes_of(data))),
        ("uncompressed_length", [data]) => Ok(Value::BigInt(
            bytes_of(data).first_chunk::<4>().map_or(0, |length| {
                i64::from(u32::from_le_bytes(*length) & 0x3FFF_FFFF)
            }),
        )),
        ("validate_password_strength", [password]) => Ok(Value::BigInt(password_strength(
            &password.to_text().unwrap_or_default(),
        ))),
        _ if name.starts_with("keyring_") => keyring(name, values),
        _ => Err(parameter_count(name)),
    })
}

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    if !FUNCTIONS.contains(&name) {
        return None;
    }
    Some(match name {
        ENCRYPT | DECRYPT | "random_bytes" | "compress" | "uncompress" | "keyring_key_fetch" => {
            SqlType::Bytea
        }
        "keyring_key_type_fetch" => SqlType::Text,
        _ => SqlType::BigInt,
    })
}

#[cfg(test)]
mod tests {
    use crate::memory_store::MemoryStore;
    use crate::tests::render;
    use crate::{Dialect, Session, SqlError};

    fn answer(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
        let mut last = String::new();
        session.execute(sql, &mut |result| last = render(&result))?;
        Ok(last.lines().nth(1).unwrap_or_default().to_owned())
    }

    #[test]
    fn each_block_mode_matches_the_published_vectors() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::MySql);
        let key = "UNHEX('2b7e151628aed2a6abf7158809cf4f3c')";
        let iv = "UNHEX('000102030405060708090a0b0c0d0e0f')";
        let plain = "UNHEX('6bc1bee22e409f96e93d7e117393172a')";
        for (mode, cipher) in [
            ("aes-128-ofb", "3B3FD92EB72DAD20333449F8E83CFB4A"),
            ("aes-128-cfb128", "3B3FD92EB72DAD20333449F8E83CFB4A"),
            ("aes-128-cfb8", "3B79424C9C0DD436BACE9E0ED4586A4F"),
        ] {
            answer(
                &mut session,
                &format!("SET block_encryption_mode = '{mode}'"),
            )
            .unwrap();
            assert_eq!(
                answer(
                    &mut session,
                    &format!("SELECT HEX(AES_ENCRYPT({plain}, {key}, {iv}))")
                )
                .unwrap(),
                cipher,
                "{mode}"
            );
        }
        for mode in [
            "aes-128-ecb",
            "aes-192-cbc",
            "aes-256-cbc",
            "aes-256-cfb1",
            "aes-192-cfb8",
            "aes-256-ofb",
        ] {
            answer(
                &mut session,
                &format!("SET block_encryption_mode = '{mode}'"),
            )
            .unwrap();
            for text in ["", "a", "sixteen bytes ok", "more than one block of text"] {
                let sql = format!(
                    "SELECT CONVERT(AES_DECRYPT(AES_ENCRYPT('{text}', 'secret', {iv}), 'secret', {iv}) USING utf8mb4)"
                );
                assert_eq!(answer(&mut session, &sql).unwrap(), text, "{mode}");
            }
        }
        assert!(answer(&mut session, "SELECT AES_ENCRYPT('a', 'b')").is_err());
        assert!(answer(&mut session, "SET block_encryption_mode = 'aes-128-gcm'").is_err());
        answer(&mut session, "SET block_encryption_mode = 'aes-128-ecb'").unwrap();
        assert_eq!(
            answer(&mut session, "SELECT AES_DECRYPT('not a ciphertext', 'b')").unwrap(),
            "NULL"
        );
    }

    #[test]
    fn derived_keys_differ_from_folded_ones_and_decrypt() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::MySql);
        for derivation in [
            "'hkdf'",
            "'hkdf', 'salt', 'info'",
            "'pbkdf2_hmac', 'salt'",
            "'pbkdf2_hmac', 'salt', '2000'",
        ] {
            let sql = format!(
                "SELECT CONVERT(AES_DECRYPT(AES_ENCRYPT('text', 'secret', '', {derivation}), 'secret', '', {derivation}) USING utf8mb4)"
            );
            assert_eq!(answer(&mut session, &sql).unwrap(), "text", "{derivation}");
            let sql = format!(
                "SELECT AES_ENCRYPT('text', 'secret') = AES_ENCRYPT('text', 'secret', '', {derivation})"
            );
            assert_eq!(answer(&mut session, &sql).unwrap(), "0", "{derivation}");
        }
        assert!(
            answer(
                &mut session,
                "SELECT AES_ENCRYPT('a', 'b', '', 'pbkdf2_hmac', 's', 10)"
            )
            .is_err()
        );
        assert!(answer(&mut session, "SELECT AES_ENCRYPT('a', 'b', '', 'md5')").is_err());
    }

    #[test]
    fn compressed_data_comes_back_and_keeps_its_length() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::MySql);
        assert_eq!(answer(&mut session, "SELECT CONVERT(UNCOMPRESS(COMPRESS(REPEAT('ab', 500))) USING utf8mb4) = REPEAT('ab', 500)").unwrap(), "1");
        assert_eq!(
            answer(
                &mut session,
                "SELECT UNCOMPRESSED_LENGTH(COMPRESS(REPEAT('ab', 500)))"
            )
            .unwrap(),
            "1000"
        );
        assert_eq!(
            answer(&mut session, "SELECT LENGTH(COMPRESS(''))").unwrap(),
            "0"
        );
        assert_eq!(
            answer(&mut session, "SELECT UNCOMPRESS('any string')").unwrap(),
            "NULL"
        );
        assert_eq!(
            answer(&mut session, "SELECT LENGTH(RANDOM_BYTES(20))").unwrap(),
            "20"
        );
        assert!(answer(&mut session, "SELECT RANDOM_BYTES(0)").is_err());
    }

    #[test]
    fn keyring_keys_are_kept_fetched_and_removed() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::MySql);
        assert_eq!(
            answer(
                &mut session,
                "SELECT keyring_key_store('billing', 'SECRET', 'hunter2')"
            )
            .unwrap(),
            "1"
        );
        assert_eq!(
            answer(
                &mut session,
                "SELECT keyring_key_generate('disk', 'AES', 32)"
            )
            .unwrap(),
            "1"
        );
        let mut other = Session::with_dialect(&store, Dialect::MySql);
        assert_eq!(
            answer(
                &mut other,
                "SELECT CONVERT(keyring_key_fetch('billing') USING utf8mb4)"
            )
            .unwrap(),
            "hunter2"
        );
        assert_eq!(
            answer(&mut other, "SELECT keyring_key_length_fetch('disk')").unwrap(),
            "32"
        );
        assert_eq!(
            answer(&mut other, "SELECT keyring_key_type_fetch('disk')").unwrap(),
            "AES"
        );
        answer(&mut session, "SELECT keyring_key_remove('billing')").unwrap();
        assert_eq!(
            answer(&mut other, "SELECT keyring_key_fetch('billing')").unwrap(),
            "NULL"
        );
    }
}
