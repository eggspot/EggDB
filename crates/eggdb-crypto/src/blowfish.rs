//! Blowfish (Schneier, 1993) and the password hashes built on it and on MD5: bcrypt (Provos
//! and Mazières, 1999, `$2a$`/`$2b$`/`$2y$`) and MD5-crypt (Kamp, 1994, `$1$`), as pgcrypto's
//! `crypt` and `gen_salt` use them.
//!
//! Blowfish's initial P-array and S-boxes are the hexadecimal digits of π's fractional part.
//! They are computed here, once, with exact fixed-point arithmetic (Machin's formula
//! `π = 16·atan(1/5) − 4·atan(1/239)`), instead of being written out as 1,042 constants.

use std::sync::OnceLock;

/// The bytes in a Blowfish block.
pub const BLOWFISH_BLOCK_BYTES: usize = 8;
const ROUNDS: usize = 16;
const INITIAL_WORDS: usize = 18 + 4 * 256;
const GUARD_WORDS: usize = 4;

struct Fixed(Vec<u32>);

impl Fixed {
    fn zero(words: usize) -> Self {
        Self(vec![0; words])
    }

    fn one_over(divisor: u32, words: usize) -> Self {
        let mut value = Self::zero(words);
        value.0[0] = 1;
        value.divide(divisor);
        value
    }

    fn is_zero(&self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }

    fn divide(&mut self, divisor: u32) {
        let mut remainder: u64 = 0;
        for word in &mut self.0 {
            let current = (remainder << 32) | u64::from(*word);
            *word = (current / u64::from(divisor)) as u32;
            remainder = current % u64::from(divisor);
        }
    }

    fn add(&mut self, other: &Self) {
        let mut carry = 0u64;
        for (word, addend) in self.0.iter_mut().zip(&other.0).rev() {
            let sum = u64::from(*word) + u64::from(*addend) + carry;
            *word = sum as u32;
            carry = sum >> 32;
        }
    }

    fn subtract(&mut self, other: &Self) {
        let mut borrow = 0i64;
        for (word, subtrahend) in self.0.iter_mut().zip(&other.0).rev() {
            let difference = i64::from(*word) - i64::from(*subtrahend) - borrow;
            borrow = i64::from(difference < 0);
            *word = difference.rem_euclid(1 << 32) as u32;
        }
    }

    fn multiply(&mut self, factor: u32) {
        let mut carry = 0u64;
        for word in self.0.iter_mut().rev() {
            let product = u64::from(*word) * u64::from(factor) + carry;
            *word = product as u32;
            carry = product >> 32;
        }
    }

    fn arctangent_of_inverse(of: u32, words: usize) -> Self {
        let mut sum = Self::zero(words);
        let mut power = Self::one_over(of, words);
        let square = of * of;
        let mut index: u32 = 0;
        loop {
            let mut term = Self(power.0.clone());
            term.divide(2 * index + 1);
            if term.is_zero() {
                break;
            }
            if index % 2 == 0 {
                sum.add(&term);
            } else {
                sum.subtract(&term);
            }
            power.divide(square);
            index += 1;
        }
        sum
    }
}

fn pi_fraction_words() -> &'static [u32] {
    static WORDS: OnceLock<Vec<u32>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let words = 1 + INITIAL_WORDS + GUARD_WORDS;
        let mut pi = Fixed::arctangent_of_inverse(5, words);
        pi.multiply(16);
        let mut correction = Fixed::arctangent_of_inverse(239, words);
        correction.multiply(4);
        pi.subtract(&correction);
        pi.0[1..=INITIAL_WORDS].to_vec()
    })
}

/// A Blowfish key schedule.
#[derive(Clone)]
pub struct Blowfish {
    p: [u32; 18],
    s: [[u32; 256]; 4],
}

impl std::fmt::Debug for Blowfish {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Blowfish")
    }
}

fn stream_word(data: &[u8], at: &mut usize) -> u32 {
    let mut word = 0u32;
    for _ in 0..4 {
        word = (word << 8) | u32::from(data.get(*at % data.len().max(1)).copied().unwrap_or(0));
        *at += 1;
    }
    word
}

impl Blowfish {
    fn initial() -> Self {
        let digits = pi_fraction_words();
        let mut p = [0u32; 18];
        p.copy_from_slice(&digits[..18]);
        let mut s = [[0u32; 256]; 4];
        for (box_index, sbox) in s.iter_mut().enumerate() {
            let start = 18 + box_index * 256;
            sbox.copy_from_slice(&digits[start..start + 256]);
        }
        Self { p, s }
    }

    fn round(&self, x: u32) -> u32 {
        let [a, b, c, d] = x.to_be_bytes();
        (self.s[0][usize::from(a)].wrapping_add(self.s[1][usize::from(b)]) ^ self.s[2][usize::from(c)])
            .wrapping_add(self.s[3][usize::from(d)])
    }

    fn encrypt_words(&self, mut left: u32, mut right: u32) -> (u32, u32) {
        for index in 0..ROUNDS {
            left ^= self.p[index];
            right ^= self.round(left);
            std::mem::swap(&mut left, &mut right);
        }
        std::mem::swap(&mut left, &mut right);
        right ^= self.p[16];
        left ^= self.p[17];
        (left, right)
    }

    fn decrypt_words(&self, mut left: u32, mut right: u32) -> (u32, u32) {
        for index in (2..ROUNDS + 2).rev() {
            left ^= self.p[index];
            right ^= self.round(left);
            std::mem::swap(&mut left, &mut right);
        }
        std::mem::swap(&mut left, &mut right);
        right ^= self.p[1];
        left ^= self.p[0];
        (left, right)
    }

    fn expand(&mut self, salt: &[u8], key: &[u8]) {
        let mut at = 0;
        for word in &mut self.p {
            *word ^= stream_word(key, &mut at);
        }
        let mut salt_at = 0;
        let (mut left, mut right) = (0u32, 0u32);
        let mut next = |left: &mut u32, right: &mut u32| {
            if !salt.is_empty() {
                *left ^= stream_word(salt, &mut salt_at);
                *right ^= stream_word(salt, &mut salt_at);
            }
        };
        for index in (0..18).step_by(2) {
            next(&mut left, &mut right);
            (left, right) = self.encrypt_words(left, right);
            self.p[index] = left;
            self.p[index + 1] = right;
        }
        for box_index in 0..4 {
            for index in (0..256).step_by(2) {
                next(&mut left, &mut right);
                (left, right) = self.encrypt_words(left, right);
                self.s[box_index][index] = left;
                self.s[box_index][index + 1] = right;
            }
        }
    }

    /// The key schedule of `key` (1 to 56 bytes, longer keys use their first 72 bytes as
    /// Blowfish's key schedule allows).
    pub fn new(key: &[u8]) -> Self {
        let mut cipher = Self::initial();
        cipher.expand(&[], key);
        cipher
    }

    /// Encrypts one 8-byte block in place.
    pub fn encrypt_block(&self, block: &mut [u8; BLOWFISH_BLOCK_BYTES]) {
        let left = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
        let right = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
        let (left, right) = self.encrypt_words(left, right);
        block[..4].copy_from_slice(&left.to_be_bytes());
        block[4..].copy_from_slice(&right.to_be_bytes());
    }

    /// Decrypts one 8-byte block in place.
    pub fn decrypt_block(&self, block: &mut [u8; BLOWFISH_BLOCK_BYTES]) {
        let left = u32::from_be_bytes([block[0], block[1], block[2], block[3]]);
        let right = u32::from_be_bytes([block[4], block[5], block[6], block[7]]);
        let (left, right) = self.decrypt_words(left, right);
        block[..4].copy_from_slice(&left.to_be_bytes());
        block[4..].copy_from_slice(&right.to_be_bytes());
    }
}

const BCRYPT_ALPHABET: &[u8; 64] = b"./ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const CRYPT_ALPHABET: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// The fewest and most bcrypt cost rounds `bcrypt` accepts.
pub const BCRYPT_COSTS: std::ops::RangeInclusive<u32> = 4..=31;

fn bcrypt_base64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = u32::from(chunk[0]);
        let b = chunk.get(1).map_or(0, |byte| u32::from(*byte));
        let c = chunk.get(2).map_or(0, |byte| u32::from(*byte));
        let word = (a << 16) | (b << 8) | c;
        let shown = chunk.len() + 1;
        for index in 0..shown {
            out.push(char::from(BCRYPT_ALPHABET[((word >> (18 - 6 * index)) & 63) as usize]));
        }
    }
    out
}

fn bcrypt_unbase64(text: &str, length: usize) -> Option<Vec<u8>> {
    let mut bits: u32 = 0;
    let mut held = 0;
    let mut out = Vec::with_capacity(length);
    for character in text.bytes() {
        let value = BCRYPT_ALPHABET.iter().position(|known| *known == character)? as u32;
        bits = (bits << 6) | value;
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
            if out.len() == length {
                return Some(out);
            }
        }
    }
    (out.len() == length).then_some(out)
}

/// A bcrypt salt string for `cost` from 16 random bytes: `$2a$<cost>$<22 characters>`.
pub fn bcrypt_salt(cost: u32, random: &[u8; 16]) -> String {
    format!("$2a${cost:02}${}", bcrypt_base64(random))
}

/// The bcrypt hash of `password` under `setting` (a salt string or an earlier hash, whose
/// first 29 characters are used), or `None` when `setting` is not a bcrypt setting.
pub fn bcrypt(password: &[u8], setting: &str) -> Option<String> {
    let variant = setting.get(..4)?;
    if !matches!(variant, "$2a$" | "$2b$" | "$2y$") {
        return None;
    }
    let cost: u32 = setting.get(4..6)?.parse().ok()?;
    if !BCRYPT_COSTS.contains(&cost) || setting.as_bytes().get(6) != Some(&b'$') {
        return None;
    }
    let salt = bcrypt_unbase64(setting.get(7..29)?, 16)?;
    let mut key: Vec<u8> = password.iter().copied().take(72).collect();
    if key.len() < 72 {
        key.push(0);
    }
    let mut cipher = Blowfish::initial();
    cipher.expand(&salt, &key);
    for _ in 0..(1u64 << cost) {
        cipher.expand(&[], &key);
        cipher.expand(&[], &salt);
    }
    let mut text: Vec<u32> = b"OrpheanBeholderScryDoubt"
        .chunks(4)
        .map(|chunk| u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    for _ in 0..64 {
        for pair in text.chunks_mut(2) {
            let (left, right) = cipher.encrypt_words(pair[0], pair[1]);
            pair[0] = left;
            pair[1] = right;
        }
    }
    let bytes: Vec<u8> = text.iter().flat_map(|word| word.to_be_bytes()).collect();
    Some(format!(
        "{variant}{cost:02}${}{}",
        setting.get(7..29)?,
        bcrypt_base64(&bytes[..23])
    ))
}

fn crypt_base64(mut value: u32, count: usize, out: &mut String) {
    for _ in 0..count {
        out.push(char::from(CRYPT_ALPHABET[(value & 63) as usize]));
        value >>= 6;
    }
}

/// The MD5-crypt hash of `password` under `setting` (`$1$` and up to 8 salt characters, or an
/// earlier hash), or `None` when `setting` is not an MD5-crypt setting.
pub fn md5_crypt(password: &[u8], setting: &str) -> Option<String> {
    let rest = setting.strip_prefix("$1$")?;
    let salt: &str = rest.split('$').next().unwrap_or(rest);
    let salt = salt.get(..salt.len().min(8))?;
    let salt_bytes = salt.as_bytes();
    let mut alternate = crate::Md5::new();
    alternate.update(password);
    alternate.update(salt_bytes);
    alternate.update(password);
    let alternate = alternate.finish();
    let mut context = crate::Md5::new();
    context.update(password);
    context.update(b"$1$");
    context.update(salt_bytes);
    let mut remaining = password.len();
    while remaining > 0 {
        let take = remaining.min(16);
        context.update(&alternate[..take]);
        remaining -= take;
    }
    let mut length = password.len();
    while length > 0 {
        if length & 1 == 1 {
            context.update(&[0]);
        } else {
            context.update(&password[..1]);
        }
        length >>= 1;
    }
    let mut digest = context.finish();
    for round in 0..1000 {
        let mut next = crate::Md5::new();
        if round & 1 == 1 {
            next.update(password);
        } else {
            next.update(&digest);
        }
        if round % 3 != 0 {
            next.update(salt_bytes);
        }
        if round % 7 != 0 {
            next.update(password);
        }
        if round & 1 == 1 {
            next.update(&digest);
        } else {
            next.update(password);
        }
        digest = next.finish();
    }
    let mut out = format!("$1${salt}$");
    for (a, b, c) in [(0, 6, 12), (1, 7, 13), (2, 8, 14), (3, 9, 15), (4, 10, 5)] {
        let value = (u32::from(digest[a]) << 16) | (u32::from(digest[b]) << 8) | u32::from(digest[c]);
        crypt_base64(value, 4, &mut out);
    }
    crypt_base64(u32::from(digest[11]), 2, &mut out);
    Some(out)
}

/// An MD5-crypt salt string from random bytes: `$1$` and 8 salt characters.
pub fn md5_crypt_salt(random: &[u8; 6]) -> String {
    let mut out = String::from("$1$");
    for chunk in random.chunks(3) {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        crypt_base64(value, 4, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Blowfish, bcrypt, md5_crypt, pi_fraction_words};

    #[test]
    fn the_initial_state_is_the_digits_of_pi() {
        let digits = pi_fraction_words();
        assert_eq!(digits[0], 0x243F_6A88);
        assert_eq!(digits[17], 0x8979_FB1B);
        assert_eq!(digits[18], 0xD131_0BA6);
        assert_eq!(digits[18 + 1023], 0x3AC3_72E6);
    }

    #[test]
    fn blowfish_matches_the_published_test_vector() {
        let cipher = Blowfish::new(&[0; 8]);
        let mut block = [0u8; 8];
        cipher.encrypt_block(&mut block);
        assert_eq!(block, [0x4E, 0xF9, 0x97, 0x45, 0x61, 0x98, 0xDD, 0x78]);
        cipher.decrypt_block(&mut block);
        assert_eq!(block, [0; 8]);
    }

    #[test]
    fn bcrypt_and_md5_crypt_match_known_hashes() {
        assert_eq!(
            bcrypt(b"U*U", "$2a$05$CCCCCCCCCCCCCCCCCCCCC.").as_deref(),
            Some("$2a$05$CCCCCCCCCCCCCCCCCCCCC.E5YPO9kmyuRGyh0XouQYb4YMJKvyOeW")
        );
        assert_eq!(
            md5_crypt(b"password", "$1$saltstri").as_deref(),
            Some("$1$saltstri$YMyguxXMBpd2TEZ.vS/3q1")
        );
        assert_eq!(bcrypt(b"x", "$3$05$CCCCCCCCCCCCCCCCCCCCC."), None);
    }
}
