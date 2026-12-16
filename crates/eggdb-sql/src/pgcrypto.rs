//! The functions of PostgreSQL's pgcrypto extension (#360): `digest` and `hmac`; `crypt` and
//! `gen_salt` with bcrypt (`bf`) and MD5-crypt (`md5`) hashes; `encrypt`, `decrypt`,
//! `encrypt_iv` and `decrypt_iv` with AES and Blowfish; `pgp_sym_encrypt`,
//! `pgp_sym_decrypt` and their `_bytea` forms, writing and reading OpenPGP messages (RFC 4880:
//! a symmetric-key session packet with a salted, iterated S2K, then an integrity-protected
//! encrypted packet holding a literal packet and its SHA-1 modification check); `armor`,
//! `dearmor` and `pgp_key_id`. `gen_random_bytes` and `gen_random_uuid` live with the other
//! random functions.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use eggdb_crypto::{Aes, Blowfish, Md5, Sha1, Sha256, Sha384, Sha512};

pub(crate) const FUNCTIONS: [&str; 16] = [
    "digest",
    "hmac",
    "crypt",
    "gen_salt",
    "encrypt",
    "decrypt",
    "encrypt_iv",
    "decrypt_iv",
    "pgp_sym_encrypt",
    "pgp_sym_encrypt_bytea",
    "pgp_sym_decrypt",
    "pgp_sym_decrypt_bytea",
    "armor",
    "dearmor",
    "pgp_key_id",
    "pgp_armor_headers",
];

const MOST_MESSAGE_BYTES: usize = 1 << 30;
const DEFAULT_BCRYPT_COST: u32 = 6;
const DEFAULT_S2K_COUNT_CODE: u8 = 0x60;

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    Some(match name {
        "digest" | "hmac" | "encrypt" | "decrypt" | "encrypt_iv" | "decrypt_iv" | "pgp_sym_encrypt"
        | "pgp_sym_encrypt_bytea" | "pgp_sym_decrypt_bytea" | "dearmor" => SqlType::Bytea,
        "crypt" | "gen_salt" | "pgp_sym_decrypt" | "armor" | "pgp_key_id" | "pgp_armor_headers" => SqlType::Text,
        _ => return None,
    })
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn external(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::EXTERNAL_ROUTINE_INVOCATION_EXCEPTION, message)
}

fn bytes_of(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Null => None,
        Value::Bytea(bytes) => Some(bytes.clone()),
        other => other.to_text().map(String::into_bytes),
    }
}

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bytea(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        other => other.to_text(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Digest {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

impl Digest {
    fn named(name: &str) -> SqlResult<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "md5" => Self::Md5,
            "sha1" => Self::Sha1,
            "sha224" => Self::Sha224,
            "sha256" => Self::Sha256,
            "sha384" => Self::Sha384,
            "sha512" => Self::Sha512,
            other => return Err(external(format!("Cannot use \"{other}\": No such hash algorithm"))),
        })
    }

    fn of_openpgp(id: u8) -> SqlResult<Self> {
        Ok(match id {
            1 => Self::Md5,
            2 => Self::Sha1,
            8 => Self::Sha256,
            9 => Self::Sha384,
            10 => Self::Sha512,
            11 => Self::Sha224,
            _ => return Err(external("Unsupported digest algorithm")),
        })
    }

    fn openpgp_id(self) -> u8 {
        match self {
            Self::Md5 => 1,
            Self::Sha1 => 2,
            Self::Sha256 => 8,
            Self::Sha384 => 9,
            Self::Sha512 => 10,
            Self::Sha224 => 11,
        }
    }

    fn hasher(self) -> Hasher {
        match self {
            Self::Md5 => Hasher::Md5(Md5::new()),
            Self::Sha1 => Hasher::Sha1(Sha1::new()),
            Self::Sha224 => Hasher::Sha224(Vec::new()),
            Self::Sha256 => Hasher::Sha256(Sha256::new()),
            Self::Sha384 => Hasher::Sha384(Sha384::new()),
            Self::Sha512 => Hasher::Sha512(Sha512::new()),
        }
    }

    fn hash(self, bytes: &[u8]) -> Vec<u8> {
        let mut hasher = self.hasher();
        hasher.update(bytes);
        hasher.finish()
    }

    fn block_bytes(self) -> usize {
        match self {
            Self::Sha384 | Self::Sha512 => 128,
            _ => 64,
        }
    }
}

enum Hasher {
    Md5(Md5),
    Sha1(Sha1),
    Sha224(Vec<u8>),
    Sha256(Sha256),
    Sha384(Sha384),
    Sha512(Sha512),
}

impl Hasher {
    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Md5(hasher) => hasher.update(bytes),
            Self::Sha1(hasher) => hasher.update(bytes),
            Self::Sha224(held) => held.extend_from_slice(bytes),
            Self::Sha256(hasher) => hasher.update(bytes),
            Self::Sha384(hasher) => hasher.update(bytes),
            Self::Sha512(hasher) => hasher.update(bytes),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Self::Md5(hasher) => hasher.finish().to_vec(),
            Self::Sha1(hasher) => hasher.finish().as_ref().to_vec(),
            Self::Sha224(held) => eggdb_crypto::sha224(&held).to_vec(),
            Self::Sha256(hasher) => hasher.finish().as_ref().to_vec(),
            Self::Sha384(hasher) => hasher.finish().as_ref().to_vec(),
            Self::Sha512(hasher) => hasher.finish().as_ref().to_vec(),
        }
    }
}

fn hmac(digest: Digest, key: &[u8], message: &[u8]) -> Vec<u8> {
    let block = digest.block_bytes();
    let mut key = if key.len() > block { digest.hash(key) } else { key.to_vec() };
    key.resize(block, 0);
    let inner_pad: Vec<u8> = key.iter().map(|byte| byte ^ 0x36).collect();
    let outer_pad: Vec<u8> = key.iter().map(|byte| byte ^ 0x5c).collect();
    let mut inner = digest.hasher();
    inner.update(&inner_pad);
    inner.update(message);
    let inner = inner.finish();
    let mut outer = digest.hasher();
    outer.update(&outer_pad);
    outer.update(&inner);
    outer.finish()
}

fn random_array<const N: usize>() -> SqlResult<[u8; N]> {
    let mut bytes = [0u8; N];
    crate::random::fill(&mut bytes)?;
    Ok(bytes)
}

fn gen_salt(kind: &str, rounds: Option<i64>) -> SqlResult<String> {
    match kind.to_ascii_lowercase().as_str() {
        "bf" => {
            let cost = match rounds {
                None => DEFAULT_BCRYPT_COST,
                Some(rounds) => u32::try_from(rounds)
                    .ok()
                    .filter(|cost| eggdb_crypto::BCRYPT_COSTS.contains(cost))
                    .ok_or_else(|| invalid("gen_salt: Incorrect number of rounds"))?,
            };
            Ok(eggdb_crypto::bcrypt_salt(cost, &random_array::<16>()?))
        }
        "md5" => {
            if rounds.is_some() {
                return Err(invalid("gen_salt: Incorrect number of rounds"));
            }
            Ok(eggdb_crypto::md5_crypt_salt(&random_array::<6>()?))
        }
        "des" | "xdes" => Err(SqlError::not_supported("crypt with DES salts")
            .with_hint("Use gen_salt('bf') or gen_salt('md5').")),
        _ => Err(invalid("gen_salt: Unknown salt algorithm")),
    }
}

fn crypt(password: &str, setting: &str) -> SqlResult<String> {
    eggdb_crypto::bcrypt(password.as_bytes(), setting)
        .or_else(|| eggdb_crypto::md5_crypt(password.as_bytes(), setting))
        .ok_or_else(|| invalid("invalid salt"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cipher {
    Aes,
    Blowfish,
}

#[derive(Debug, Clone, Copy)]
struct RawCipher {
    cipher: Cipher,
    chained: bool,
    padded: bool,
}

impl RawCipher {
    fn parse(text: &str) -> SqlResult<Self> {
        let mut parts = text.split('/');
        let head = parts.next().unwrap_or_default().to_ascii_lowercase();
        let (algorithm, mode) = head.split_once('-').unwrap_or((head.as_str(), "cbc"));
        let cipher = match algorithm {
            "aes" | "rijndael" => Cipher::Aes,
            "bf" => Cipher::Blowfish,
            _ => return Err(external(format!("Cannot use \"{text}\": No such cipher algorithm"))),
        };
        let chained = match mode {
            "cbc" => true,
            "ecb" => false,
            _ => return Err(external(format!("Cannot use \"{text}\": No such cipher algorithm"))),
        };
        let mut padded = true;
        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "pad:pkcs" => padded = true,
                "pad:none" => padded = false,
                _ => return Err(external(format!("Cannot use \"{text}\": Illegal argument to function"))),
            }
        }
        Ok(Self { cipher, chained, padded })
    }

    fn block_bytes(self) -> usize {
        match self.cipher {
            Cipher::Aes => 16,
            Cipher::Blowfish => 8,
        }
    }

    fn run(self, data: &[u8], key: &[u8], iv: &[u8], encrypting: bool) -> SqlResult<Vec<u8>> {
        let block = self.block_bytes();
        let mut chain = iv.to_vec();
        chain.resize(block, 0);
        let mut input = data.to_vec();
        if encrypting && self.padded {
            let pad = block - input.len() % block;
            input.extend(std::iter::repeat_n(pad as u8, pad));
        }
        if input.len() % block != 0 {
            return Err(external("Encryption failed: data is not a multiple of the block size"));
        }
        let aes = match self.cipher {
            Cipher::Aes => {
                let mut sized = key.to_vec();
                let length = match sized.len() {
                    0..=16 => 16,
                    17..=24 => 24,
                    _ => 32,
                };
                sized.resize(length, 0);
                Some(Aes::new(&sized).map_err(|_| external("Key was rejected by cipher"))?)
            }
            Cipher::Blowfish => None,
        };
        let blowfish = match self.cipher {
            Cipher::Blowfish if (1..=56).contains(&key.len()) => Some(Blowfish::new(key)),
            Cipher::Blowfish => return Err(external("Key was rejected by cipher")),
            Cipher::Aes => None,
        };
        let mut out = Vec::with_capacity(input.len());
        for piece in input.chunks(block) {
            let mut work = piece.to_vec();
            if encrypting && self.chained {
                for (byte, previous) in work.iter_mut().zip(&chain) {
                    *byte ^= previous;
                }
            }
            match (&aes, &blowfish) {
                (Some(aes), _) => {
                    let mut buffer = [0u8; 16];
                    buffer.copy_from_slice(&work);
                    if encrypting {
                        aes.encrypt_block(&mut buffer);
                    } else {
                        aes.decrypt_block(&mut buffer);
                    }
                    work.copy_from_slice(&buffer);
                }
                (None, Some(blowfish)) => {
                    let mut buffer = [0u8; 8];
                    buffer.copy_from_slice(&work);
                    if encrypting {
                        blowfish.encrypt_block(&mut buffer);
                    } else {
                        blowfish.decrypt_block(&mut buffer);
                    }
                    work.copy_from_slice(&buffer);
                }
                (None, None) => return Err(external("no cipher")),
            }
            if !encrypting && self.chained {
                for (byte, previous) in work.iter_mut().zip(&chain) {
                    *byte ^= previous;
                }
                chain = piece.to_vec();
            } else if self.chained {
                chain = work.clone();
            }
            out.extend_from_slice(&work);
        }
        if !encrypting && self.padded {
            let pad = usize::from(*out.last().ok_or_else(|| external("Decryption failed"))?);
            if pad == 0 || pad > block || pad > out.len() || out[out.len() - pad..].iter().any(|byte| usize::from(*byte) != pad) {
                return Err(external("Decryption failed"));
            }
            out.truncate(out.len() - pad);
        }
        Ok(out)
    }
}

#[derive(Debug, Clone)]
struct PgpOptions {
    key_bytes: usize,
    cipher_id: u8,
    s2k_mode: u8,
    s2k_digest: Digest,
    s2k_count_code: u8,
    unicode_text: bool,
}

impl PgpOptions {
    fn parse(text: Option<&str>) -> SqlResult<Self> {
        let mut options = Self {
            key_bytes: 16,
            cipher_id: 7,
            s2k_mode: 3,
            s2k_digest: Digest::Sha1,
            s2k_count_code: DEFAULT_S2K_COUNT_CODE,
            unicode_text: false,
        };
        for item in text.unwrap_or_default().split(',').map(str::trim).filter(|item| !item.is_empty()) {
            let (name, value) = item
                .split_once('=')
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_ascii_lowercase()))
                .ok_or_else(|| invalid("Illegal argument to function"))?;
            match name.as_str() {
                "cipher-algo" => {
                    (options.cipher_id, options.key_bytes) = match value.as_str() {
                        "aes" | "aes128" => (7, 16),
                        "aes192" => (8, 24),
                        "aes256" => (9, 32),
                        _ => return Err(SqlError::not_supported(format!("cipher-algo={value} in pgp_sym_encrypt"))),
                    }
                }
                "s2k-mode" => {
                    options.s2k_mode = match value.as_str() {
                        "0" => 0,
                        "1" => 1,
                        "3" => 3,
                        _ => return Err(invalid("Illegal argument to function")),
                    }
                }
                "s2k-digest-algo" => options.s2k_digest = Digest::named(&value)?,
                "s2k-count" => {
                    let count: u64 = value.parse().map_err(|_| invalid("Illegal argument to function"))?;
                    if !(1024..=65_011_712).contains(&count) {
                        return Err(invalid("Illegal argument to function"));
                    }
                    options.s2k_count_code = (0u8..=255)
                        .find(|code| decoded_count(*code) >= count)
                        .unwrap_or(255);
                }
                "unicode-mode" => options.unicode_text = value == "1",
                "compress-algo" if value == "0" => {}
                "compress-algo" | "compress-level" => {
                    return Err(SqlError::not_supported("compressed pgp_sym_encrypt messages")
                        .with_hint("Leave out compress-algo, or give compress-algo=0."));
                }
                "disable-mdc" if value == "0" => {}
                "disable-mdc" => return Err(SqlError::not_supported("pgp_sym_encrypt without the modification detection code")),
                "convert-crlf" | "sess-key" | "expect-cipher-algo" | "expect-s2k-mode" | "expect-s2k-digest-algo"
                | "expect-disable-mdc" | "expect-compress-algo" | "expect-s2k-count" => {}
                _ => return Err(invalid(format!("Illegal argument to function: {name}"))),
            }
        }
        Ok(options)
    }
}

fn decoded_count(code: u8) -> u64 {
    (16 + u64::from(code & 15)) << ((code >> 4) + 6)
}

fn string_to_key(digest: Digest, mode: u8, salt: &[u8], count: u64, password: &[u8], key_bytes: usize) -> Vec<u8> {
    let mut key = Vec::with_capacity(key_bytes);
    let mut preload = 0;
    while key.len() < key_bytes {
        let mut hasher = digest.hasher();
        hasher.update(&vec![0u8; preload]);
        match mode {
            0 => hasher.update(password),
            1 => {
                hasher.update(salt);
                hasher.update(password);
            }
            _ => {
                let unit: Vec<u8> = salt.iter().chain(password).copied().collect();
                let total = count.max(unit.len() as u64) as usize;
                let mut remaining = total;
                while remaining > 0 {
                    let take = remaining.min(unit.len().max(1));
                    hasher.update(unit.get(..take).unwrap_or_default());
                    remaining -= take;
                    if unit.is_empty() {
                        break;
                    }
                }
            }
        }
        key.extend(hasher.finish());
        preload += 1;
    }
    key.truncate(key_bytes);
    key
}

fn cfb(cipher: &Aes, data: &mut [u8], encrypting: bool) {
    let mut register = [0u8; 16];
    for piece in data.chunks_mut(16) {
        let mut stream = register;
        cipher.encrypt_block(&mut stream);
        let mut next = [0u8; 16];
        for (index, byte) in piece.iter_mut().enumerate() {
            let input = *byte;
            *byte ^= stream[index];
            next[index] = if encrypting { *byte } else { input };
        }
        register = next;
    }
}

fn packet(tag: u8, body: &[u8], out: &mut Vec<u8>) {
    out.push(0xC0 | tag);
    let length = body.len();
    if length < 192 {
        out.push(length as u8);
    } else if length < 8384 {
        let rest = length - 192;
        out.push(((rest >> 8) + 192) as u8);
        out.push((rest & 0xFF) as u8);
    } else {
        out.push(0xFF);
        out.extend_from_slice(&(length as u32).to_be_bytes());
    }
    out.extend_from_slice(body);
}

fn pgp_encrypt(data: &[u8], password: &[u8], options: &PgpOptions, text_mode: bool) -> SqlResult<Vec<u8>> {
    let salt: [u8; 8] = random_array()?;
    let count = decoded_count(options.s2k_count_code);
    let key = string_to_key(options.s2k_digest, options.s2k_mode, &salt, count, password, options.key_bytes);
    let mut message = Vec::new();
    let mut session = vec![4, options.cipher_id, options.s2k_mode, options.s2k_digest.openpgp_id()];
    if options.s2k_mode != 0 {
        session.extend_from_slice(&salt);
    }
    if options.s2k_mode == 3 {
        session.push(options.s2k_count_code);
    }
    packet(3, &session, &mut message);
    let mut literal = vec![if text_mode { if options.unicode_text { b'u' } else { b't' } } else { b'b' }, 0, 0, 0, 0, 0];
    literal.extend_from_slice(data);
    let mut plain = Vec::with_capacity(data.len() + 64);
    let prefix: [u8; 16] = random_array()?;
    plain.extend_from_slice(&prefix);
    plain.extend_from_slice(&prefix[14..16]);
    packet(11, &literal, &mut plain);
    plain.extend_from_slice(&[0xD3, 0x14]);
    let check = Digest::Sha1.hash(&plain);
    plain.extend_from_slice(&check);
    let cipher = Aes::new(&key).map_err(|_| external("Key was rejected by cipher"))?;
    cfb(&cipher, &mut plain, true);
    let mut protected = vec![1u8];
    protected.extend_from_slice(&plain);
    packet(18, &protected, &mut message);
    Ok(message)
}

struct Packet {
    tag: u8,
    body: Vec<u8>,
}

fn corrupt() -> SqlError {
    external("Wrong key or corrupt data")
}

fn read_packets(mut data: &[u8]) -> SqlResult<Vec<Packet>> {
    let mut packets = Vec::new();
    while let Some((&header, rest)) = data.split_first() {
        if header & 0x80 == 0 {
            return Err(corrupt());
        }
        data = rest;
        let take = |data: &mut &[u8], count: usize| -> SqlResult<Vec<u8>> {
            let (taken, rest) = data.split_at_checked(count).ok_or_else(corrupt)?;
            *data = rest;
            Ok(taken.to_vec())
        };
        let (tag, body) = if header & 0x40 != 0 {
            let tag = header & 0x3F;
            let mut body = Vec::new();
            loop {
                let first = usize::from(*data.first().ok_or_else(corrupt)?);
                data = &data[1..];
                match first {
                    0..=191 => {
                        body.extend(take(&mut data, first)?);
                        break;
                    }
                    192..=223 => {
                        let second = usize::from(*data.first().ok_or_else(corrupt)?);
                        data = &data[1..];
                        body.extend(take(&mut data, ((first - 192) << 8) + second + 192)?);
                        break;
                    }
                    224..=254 => body.extend(take(&mut data, 1 << (first & 0x1F))?),
                    _ => {
                        let length = take(&mut data, 4)?;
                        let length = u32::from_be_bytes([length[0], length[1], length[2], length[3]]) as usize;
                        body.extend(take(&mut data, length)?);
                        break;
                    }
                }
                if body.len() > MOST_MESSAGE_BYTES {
                    return Err(corrupt());
                }
            }
            (tag, body)
        } else {
            let tag = (header >> 2) & 0x0F;
            let length = match header & 3 {
                0 => usize::from(take(&mut data, 1)?[0]),
                1 => {
                    let bytes = take(&mut data, 2)?;
                    usize::from(u16::from_be_bytes([bytes[0], bytes[1]]))
                }
                2 => {
                    let bytes = take(&mut data, 4)?;
                    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize
                }
                _ => data.len(),
            };
            (tag, take(&mut data, length)?)
        };
        packets.push(Packet { tag, body });
    }
    Ok(packets)
}

fn literal_of(packets: Vec<Packet>, depth: usize) -> SqlResult<(u8, Vec<u8>)> {
    for packet in packets {
        match packet.tag {
            11 => {
                let format = *packet.body.first().ok_or_else(corrupt)?;
                let name_length = usize::from(*packet.body.get(1).ok_or_else(corrupt)?);
                let start = 2 + name_length + 4;
                let data = packet.body.get(start..).ok_or_else(corrupt)?.to_vec();
                return Ok((format, data));
            }
            8 if depth < 2 => {
                let (algorithm, compressed) = packet.body.split_first().ok_or_else(corrupt)?;
                let inflated = match algorithm {
                    0 => compressed.to_vec(),
                    1 => eggdb_content::inflate(compressed, MOST_MESSAGE_BYTES).map_err(|_| corrupt())?,
                    2 => eggdb_content::zlib_inflate(compressed, MOST_MESSAGE_BYTES).map_err(|_| corrupt())?,
                    _ => return Err(external("Unsupported compression algorithm")),
                };
                return literal_of(read_packets(&inflated)?, depth + 1);
            }
            _ => {}
        }
    }
    Err(corrupt())
}

fn pgp_decrypt(message: &[u8], password: &[u8]) -> SqlResult<(u8, Vec<u8>)> {
    let packets = read_packets(message)?;
    let mut key = None;
    let mut encrypted = None;
    for packet in packets {
        match packet.tag {
            3 if key.is_none() => {
                let body = &packet.body;
                let (&[version, cipher_id, mode, digest_id], rest) =
                    body.split_first_chunk::<4>().ok_or_else(corrupt)?;
                if version != 4 {
                    return Err(external("Unsupported packet version"));
                }
                let key_bytes = match cipher_id {
                    7 => 16,
                    8 => 24,
                    9 => 32,
                    _ => return Err(external("Unsupported cipher algorithm")),
                };
                let digest = Digest::of_openpgp(digest_id)?;
                let (salt, count) = match mode {
                    0 => (&[][..], 0),
                    1 => (rest.get(..8).ok_or_else(corrupt)?, 0),
                    3 => (rest.get(..8).ok_or_else(corrupt)?, decoded_count(*rest.get(8).ok_or_else(corrupt)?)),
                    _ => return Err(external("Unsupported S2K mode")),
                };
                if rest.len() > match mode { 0 => 0, 1 => 8, _ => 9 } {
                    return Err(SqlError::not_supported("pgp messages whose session key is encrypted under the password"));
                }
                key = Some(string_to_key(digest, mode, salt, count, password, key_bytes));
            }
            18 => encrypted = Some(packet.body),
            9 => return Err(SqlError::not_supported("pgp messages without integrity protection")),
            1 => return Err(SqlError::not_supported("pgp messages encrypted with a public key")),
            _ => {}
        }
    }
    let (Some(key), Some(encrypted)) = (key, encrypted) else {
        return Err(corrupt());
    };
    let (&version, body) = encrypted.split_first().ok_or_else(corrupt)?;
    if version != 1 || body.len() < 18 + 22 {
        return Err(corrupt());
    }
    let cipher = Aes::new(&key).map_err(|_| corrupt())?;
    let mut plain = body.to_vec();
    cfb(&cipher, &mut plain, false);
    if plain[14..16] != plain[16..18] {
        return Err(corrupt());
    }
    let check_at = plain.len() - 22;
    if plain[check_at..check_at + 2] != [0xD3, 0x14] {
        return Err(corrupt());
    }
    let expected = Digest::Sha1.hash(&plain[..check_at + 2]);
    if !eggdb_crypto::constant_time_eq(&expected, &plain[check_at + 2..]) {
        return Err(corrupt());
    }
    literal_of(read_packets(&plain[18..check_at])?, 0)
}

fn crc24(data: &[u8]) -> u32 {
    let mut crc: u32 = 0x00B7_04CE;
    for byte in data {
        crc ^= u32::from(*byte) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x0100_0000 != 0 {
                crc ^= 0x0186_4CFB;
            }
        }
    }
    crc & 0x00FF_FFFF
}

fn armor(data: &[u8], headers: &[(String, String)]) -> String {
    let mut out = String::from("-----BEGIN PGP MESSAGE-----\n");
    for (key, value) in headers {
        out.push_str(&format!("{key}: {value}\n"));
    }
    out.push('\n');
    let encoded = eggdb_crypto::base64_encode(data);
    for line in encoded.as_bytes().chunks(76) {
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    let crc = crc24(data).to_be_bytes();
    out.push('=');
    out.push_str(&eggdb_crypto::base64_encode(&crc[1..]));
    out.push_str("\n-----END PGP MESSAGE-----\n");
    out
}

fn armored_parts(text: &str) -> SqlResult<(Vec<(String, String)>, Vec<u8>)> {
    let mut lines = text.lines().map(str::trim_end).skip_while(|line| !line.starts_with("-----BEGIN PGP "));
    lines.next().ok_or_else(|| invalid("Corrupt ascii-armor"))?;
    let mut headers = Vec::new();
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(": ").ok_or_else(|| invalid("Corrupt ascii-armor"))?;
        headers.push((key.to_owned(), value.to_owned()));
    }
    let mut body = String::new();
    let mut checksum = None;
    for line in lines {
        if line.starts_with("-----END PGP ") {
            break;
        }
        match line.strip_prefix('=') {
            Some(crc) => checksum = Some(crc.to_owned()),
            None => body.push_str(line),
        }
    }
    let data = eggdb_crypto::base64_decode(body.as_bytes()).map_err(|_| invalid("Corrupt ascii-armor"))?;
    if let Some(checksum) = checksum {
        let crc = eggdb_crypto::base64_decode(checksum.as_bytes()).map_err(|_| invalid("Corrupt ascii-armor"))?;
        if crc != crc24(&data).to_be_bytes()[1..] {
            return Err(invalid("Corrupt ascii-armor"));
        }
    }
    Ok((headers, data))
}

fn text_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(array)) => array.items.iter().filter_map(Value::to_text).collect(),
        _ => Vec::new(),
    }
}

/// The value of a pgcrypto function, if `name` is one.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if !FUNCTIONS.contains(&name) {
        return None;
    }
    if values.iter().take(2).any(Value::is_null) && name != "gen_salt" {
        return Some(Ok(Value::Null));
    }
    Some(call(name, values))
}

fn call(name: &str, values: &[Value]) -> SqlResult<Value> {
    let wrong = || SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("function {name} does not take these arguments"));
    let bytes = |at: usize| values.get(at).and_then(bytes_of).ok_or_else(wrong);
    let text = |at: usize| values.get(at).and_then(text_of).ok_or_else(wrong);
    Ok(match name {
        "digest" => Value::Bytea(Digest::named(&text(1)?)?.hash(&bytes(0)?)),
        "hmac" => Value::Bytea(hmac(Digest::named(&text(2)?)?, &bytes(1)?, &bytes(0)?)),
        "crypt" => Value::Text(crypt(&text(0)?, &text(1)?)?),
        "gen_salt" => {
            let rounds = match values.get(1) {
                None | Some(Value::Null) => None,
                Some(rounds) => Some(rounds.as_integer().ok_or_else(wrong)?),
            };
            Value::Text(gen_salt(&text(0)?, rounds)?)
        }
        "encrypt" | "decrypt" => {
            let cipher = RawCipher::parse(&text(2)?)?;
            Value::Bytea(cipher.run(&bytes(0)?, &bytes(1)?, &[], name == "encrypt")?)
        }
        "encrypt_iv" | "decrypt_iv" => {
            let cipher = RawCipher::parse(&text(3)?)?;
            Value::Bytea(cipher.run(&bytes(0)?, &bytes(1)?, &bytes(2)?, name == "encrypt_iv")?)
        }
        "pgp_sym_encrypt" | "pgp_sym_encrypt_bytea" => {
            let options = PgpOptions::parse(values.get(2).and_then(text_of).as_deref())?;
            Value::Bytea(pgp_encrypt(&bytes(0)?, &bytes(1)?, &options, name == "pgp_sym_encrypt")?)
        }
        "pgp_sym_decrypt" | "pgp_sym_decrypt_bytea" => {
            let (_, data) = pgp_decrypt(&bytes(0)?, &bytes(1)?)?;
            if name == "pgp_sym_decrypt" {
                Value::Text(String::from_utf8(data).map_err(|_| {
                    SqlError::new(SqlState::CHARACTER_NOT_IN_REPERTOIRE, "invalid byte sequence for encoding \"UTF8\"")
                })?)
            } else {
                Value::Bytea(data)
            }
        }
        "armor" => {
            let keys = text_list(values.get(1));
            let entries = text_list(values.get(2));
            if keys.len() != entries.len() {
                return Err(invalid("mismatched array dimensions"));
            }
            Value::Text(armor(&bytes(0)?, &keys.into_iter().zip(entries).collect::<Vec<_>>()))
        }
        "dearmor" => Value::Bytea(armored_parts(&text(0)?)?.1),
        "pgp_armor_headers" => {
            let headers = armored_parts(&text(0)?)?.0;
            Value::Text(headers.iter().map(|(key, value)| format!("{key}: {value}")).collect::<Vec<_>>().join("\n"))
        }
        "pgp_key_id" => {
            let packets = read_packets(&bytes(0)?)?;
            match packets.first().map(|packet| packet.tag) {
                Some(3) => Value::Text("SYMKEY".to_owned()),
                Some(1) => Value::Text("ANYKEY".to_owned()),
                _ => return Err(corrupt()),
            }
        }
        _ => return Err(wrong()),
    })
}

#[cfg(test)]
mod tests {
    use super::{Digest, RawCipher, armor, armored_parts, hmac, pgp_decrypt, string_to_key};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn digests_and_hmacs_match_published_values() {
        assert_eq!(hex(&Digest::Md5.hash(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(&Digest::Sha1.hash(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hex(&hmac(Digest::Md5, b"key", b"The quick brown fox jumps over the lazy dog")),
            "80070713463e7749b90c2dc24911e275"
        );
        assert_eq!(
            hex(&hmac(Digest::Sha256, b"key", b"The quick brown fox jumps over the lazy dog")),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn raw_ciphers_round_trip_with_padding() {
        for kind in ["aes", "bf", "aes-ecb", "bf-cbc/pad:pkcs"] {
            let cipher = RawCipher::parse(kind).unwrap();
            let sealed = cipher.run(b"some secret text", b"key", &[], true).unwrap();
            assert_eq!(cipher.run(&sealed, b"key", &[], false).unwrap(), b"some secret text", "{kind}");
        }
    }

    #[test]
    fn a_pgp_message_round_trips_and_a_wrong_password_is_refused() {
        crate::set_random_source(|bytes| {
            bytes.iter_mut().enumerate().for_each(|(index, byte)| *byte = index as u8);
            Ok(())
        });
        let options = super::PgpOptions::parse(Some("cipher-algo=aes256, s2k-digest-algo=sha256")).unwrap();
        let message = super::pgp_encrypt(b"hello there", b"pw", &options, true).unwrap();
        assert_eq!(pgp_decrypt(&message, b"pw").unwrap(), (b't', b"hello there".to_vec()));
        assert!(pgp_decrypt(&message, b"other").is_err());
        let armored = armor(&message, &[("Comment".to_owned(), "x".to_owned())]);
        assert_eq!(armored_parts(&armored).unwrap().1, message);
        assert_eq!(string_to_key(Digest::Sha1, 0, &[], 0, b"pw", 16).len(), 16);
    }
}
