//! RSA key generation, and RSA encryption as RFC 8017 describes it.

use crate::bignum::{MontgomeryModulus, limbs_from_be_bytes, limbs_to_be_bytes, multiply_add};
use crate::hash::HashFunction;
use crate::rsa::{RsaError, RsaPrivateKey, RsaPublicKey};
use crate::{Sha256, constant_time_eq};

const PUBLIC_EXPONENT: u64 = 65_537;
const SMALL_PRIME_LIMIT: usize = 2_000;
const PRIMALITY_ROUNDS: usize = 24;
const MOST_CANDIDATES: usize = 100_000;
const MINIMUM_PADDING_BYTES: usize = 8;

/// Fills a buffer with random bytes.
pub type FillRandomBytes<'a> = &'a mut dyn FnMut(&mut [u8]) -> std::io::Result<()>;

/// An RSA private key with the numbers PKCS#1's `RSAPrivateKey` holds, each big-endian.
#[derive(Clone)]
pub struct RsaKeyPair {
    /// The key itself.
    pub key: RsaPrivateKey,
    /// The private exponent d.
    pub private_exponent: Vec<u8>,
    /// The two primes, the greater first.
    pub primes: [Vec<u8>; 2],
    /// d modulo each prime less one.
    pub prime_exponents: [Vec<u8>; 2],
    /// The inverse of the second prime modulo the first.
    pub coefficient: Vec<u8>,
}

impl std::fmt::Debug for RsaKeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RsaKeyPair")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Why no key was made.
#[derive(Debug)]
pub enum RsaKeyGenerationError {
    /// The size is not 2048, 3072 or 4096 bits.
    Size,
    /// The random source failed.
    Random(std::io::Error),
    /// The random source gave no prime in many tries, which a good one never does.
    NoPrime,
}

impl std::fmt::Display for RsaKeyGenerationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Size => f.write_str("an RSA key is made with 2048, 3072 or 4096 bits"),
            Self::Random(error) => write!(f, "the random source failed: {error}"),
            Self::NoPrime => f.write_str("the random source gave no prime"),
        }
    }
}

impl std::error::Error for RsaKeyGenerationError {}

fn remainder(value: &[u64], divisor: u64) -> u64 {
    let divisor = u128::from(divisor);
    value.iter().rev().fold(0u128, |rest, &limb| {
        ((rest << 64) | u128::from(limb)) % divisor
    }) as u64
}

fn product(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut out = vec![0u64; a.len() + b.len()];
    for (at, &a_limb) in a.iter().enumerate() {
        let mut carry = 0;
        for (place, &b_limb) in b.iter().enumerate() {
            (out[at + place], carry) = multiply_add(out[at + place], a_limb, b_limb, carry);
        }
        out[at + b.len()] = carry;
    }
    out
}

fn less_one(odd: &[u64]) -> Vec<u64> {
    let mut out = odd.to_vec();
    out[0] &= !1;
    out
}

/// The inverse of the small prime `exponent` modulo `modulus`, which `exponent` does not divide:
/// (k * modulus + 1) / exponent for the k that makes the division exact.
fn small_inverse(exponent: u64, modulus: &[u64]) -> Vec<u64> {
    let rest = remainder(modulus, exponent);
    let mut inverse = 1u64;
    let mut power = rest;
    let mut left = exponent - 2;
    while left > 0 {
        if left & 1 == 1 {
            inverse = (u128::from(inverse) * u128::from(power) % u128::from(exponent)) as u64;
        }
        power = (u128::from(power) * u128::from(power) % u128::from(exponent)) as u64;
        left >>= 1;
    }
    let factor = exponent - inverse;
    let mut scaled = product(modulus, &[factor]);
    let mut carry = 1;
    for limb in &mut scaled {
        let (sum, overflow) = limb.overflowing_add(carry);
        *limb = sum;
        carry = u64::from(overflow);
    }
    let mut rest = 0u128;
    for limb in scaled.iter_mut().rev() {
        let value = (rest << 64) | u128::from(*limb);
        *limb = (value / u128::from(exponent)) as u64;
        rest = value % u128::from(exponent);
    }
    scaled.truncate(modulus.len());
    scaled
}

fn small_primes() -> Vec<u64> {
    let mut composite = vec![false; SMALL_PRIME_LIMIT];
    let mut primes = Vec::new();
    for number in 2..SMALL_PRIME_LIMIT {
        if composite[number] {
            continue;
        }
        if number > 2 {
            primes.push(number as u64);
        }
        for multiple in (number * number..SMALL_PRIME_LIMIT).step_by(number) {
            composite[multiple] = true;
        }
    }
    primes
}

/// The Miller-Rabin test with random bases.
fn is_probably_prime(candidate: &[u64], fill_random: FillRandomBytes<'_>) -> std::io::Result<bool> {
    let bytes = limbs_to_be_bytes(candidate, candidate.len() * 8);
    let Some(modulus) = MontgomeryModulus::new(&bytes) else {
        return Ok(false);
    };
    let even = less_one(candidate);
    let twos = even
        .iter()
        .position(|&limb| limb != 0)
        .map_or(0, |at| at * 64 + even[at].trailing_zeros() as usize);
    let mut odd = even.clone();
    shift_right(&mut odd, twos);
    let mut unit = vec![0u64; candidate.len()];
    unit[0] = 1;
    let one = modulus.montgomery_form(&unit);
    let minus_one = modulus.montgomery_form(&even);
    let mut base_bytes = vec![0u8; bytes.len() - 1];
    for _ in 0..PRIMALITY_ROUNDS {
        fill_random(&mut base_bytes)?;
        let Some(base) = modulus.read_below(&base_bytes) else {
            continue;
        };
        if base.iter().skip(1).all(|&limb| limb == 0) && base[0] < 2 {
            continue;
        }
        let mut power = modulus.power_secret(&modulus.montgomery_form(&base), &odd);
        if power == one || power == minus_one {
            continue;
        }
        let mut witnessed = true;
        for _ in 1..twos {
            power = modulus.multiply(&power, &power);
            if power == minus_one {
                witnessed = false;
                break;
            }
        }
        if witnessed {
            return Ok(false);
        }
    }
    Ok(true)
}

fn shift_right(value: &mut [u64], bits: usize) {
    let (whole, part) = (bits / 64, bits % 64);
    for at in 0..value.len() {
        let low = value.get(at + whole).copied().unwrap_or(0);
        let high = value.get(at + whole + 1).copied().unwrap_or(0);
        value[at] = if part == 0 {
            low
        } else {
            low >> part | high << (64 - part)
        };
    }
}

fn random_prime(
    bits: usize,
    primes: &[u64],
    fill_random: FillRandomBytes<'_>,
) -> Result<Vec<u64>, RsaKeyGenerationError> {
    let mut bytes = vec![0u8; bits / 8];
    for _ in 0..MOST_CANDIDATES {
        fill_random(&mut bytes).map_err(RsaKeyGenerationError::Random)?;
        bytes[0] |= 0xC0;
        let last = bytes.len() - 1;
        bytes[last] |= 1;
        let Some(candidate) = limbs_from_be_bytes(&bytes, bits / 64) else {
            continue;
        };
        if primes
            .iter()
            .any(|&prime| remainder(&candidate, prime) == 0)
            || remainder(&less_one(&candidate), PUBLIC_EXPONENT) == 0
        {
            continue;
        }
        if is_probably_prime(&candidate, &mut *fill_random)
            .map_err(RsaKeyGenerationError::Random)?
        {
            return Ok(candidate);
        }
    }
    Err(RsaKeyGenerationError::NoPrime)
}

/// Makes an RSA key of `bits` (2048, 3072 or 4096) with the public exponent 65537, from two random
/// primes that pass trial division and 24 rounds of the Miller-Rabin test.
///
/// # Errors
/// See [`RsaKeyGenerationError`].
pub fn generate_rsa_key(
    bits: usize,
    fill_random: FillRandomBytes<'_>,
) -> Result<RsaKeyPair, RsaKeyGenerationError> {
    if !matches!(bits, 2048 | 3072 | 4096) {
        return Err(RsaKeyGenerationError::Size);
    }
    let primes = small_primes();
    let half = bits / 2;
    let mut first = random_prime(half, &primes, &mut *fill_random)?;
    let mut second = random_prime(half, &primes, &mut *fill_random)?;
    let mut tries = 0;
    while first[half / 128..] == second[half / 128..] {
        second = random_prime(half, &primes, &mut *fill_random)?;
        tries += 1;
        if tries > 8 {
            return Err(RsaKeyGenerationError::NoPrime);
        }
    }
    if first.iter().rev().lt(second.iter().rev()) {
        std::mem::swap(&mut first, &mut second);
    }
    let modulus = limbs_to_be_bytes(&product(&first, &second), bits / 8);
    let totient = product(&less_one(&first), &less_one(&second));
    let private_exponent = limbs_to_be_bytes(&small_inverse(PUBLIC_EXPONENT, &totient), bits / 8);
    let key = RsaPrivateKey::new(&modulus, &PUBLIC_EXPONENT.to_be_bytes(), &private_exponent)
        .map_err(|_| RsaKeyGenerationError::NoPrime)?;
    let prime_bytes = |limbs: &[u64]| limbs_to_be_bytes(limbs, half / 8);
    let exponent_of =
        |prime: &[u64]| prime_bytes(&small_inverse(PUBLIC_EXPONENT, &less_one(prime)));
    let first_modulus =
        MontgomeryModulus::new(&prime_bytes(&first)).ok_or(RsaKeyGenerationError::NoPrime)?;
    let mut exponent = first.clone();
    exponent[0] -= 2;
    let inverse = first_modulus.power_secret(&first_modulus.montgomery_form(&second), &exponent);
    Ok(RsaKeyPair {
        key,
        private_exponent,
        prime_exponents: [exponent_of(&first), exponent_of(&second)],
        coefficient: prime_bytes(&first_modulus.standard_form(&inverse)),
        primes: [prime_bytes(&first), prime_bytes(&second)],
    })
}

/// Encrypts `message` with RSAES-PKCS1-v1_5 (RFC 8017 section 7.2.1): at most eleven bytes less
/// than the modulus. Kept for formats that ask for it; new ones take [`rsa_oaep_encrypt`].
///
/// # Errors
/// [`RsaError::ModulusTooSmallForEncoding`] when the message is too long or the random source
/// fails.
pub fn rsa_pkcs1v15_encrypt(
    public_key: &RsaPublicKey,
    message: &[u8],
    fill_random: FillRandomBytes<'_>,
) -> Result<Vec<u8>, RsaError> {
    let length = public_key.signature_bytes();
    let padding = length
        .checked_sub(message.len() + 3)
        .filter(|padding| *padding >= MINIMUM_PADDING_BYTES)
        .ok_or(RsaError::ModulusTooSmallForEncoding)?;
    let mut encoded = vec![0u8; length];
    encoded[1] = 2;
    for byte in &mut encoded[2..2 + padding] {
        while *byte == 0 {
            fill_random(std::slice::from_mut(byte))
                .map_err(|_| RsaError::ModulusTooSmallForEncoding)?;
        }
    }
    encoded[3 + padding..].copy_from_slice(message);
    public_key
        .public_operation(&encoded)
        .ok_or(RsaError::ModulusTooSmallForEncoding)
}

/// Decrypts what [`rsa_pkcs1v15_encrypt`] made, or `None` when it was not made for this key.
/// A caller must not tell one failure from another to whoever sent the ciphertext.
pub fn rsa_pkcs1v15_decrypt(private_key: &RsaPrivateKey, ciphertext: &[u8]) -> Option<Vec<u8>> {
    let encoded = private_key.decrypted_message(ciphertext)?;
    let mut separator = 0usize;
    let mut looking = 1u8;
    for (at, &byte) in encoded.iter().enumerate().skip(2) {
        let is_zero = u8::from(byte == 0) & looking;
        separator |= at * usize::from(is_zero);
        looking &= !is_zero;
    }
    let fits = u8::from(encoded[0] == 0)
        & u8::from(encoded[1] == 2)
        & u8::from(looking == 0)
        & u8::from(separator >= 2 + MINIMUM_PADDING_BYTES);
    (fits == 1).then(|| encoded[separator + 1..].to_vec())
}

fn mask<H: HashFunction>(seed: &[u8], target: &mut [u8]) {
    for (counter, chunk) in (0u32..).zip(target.chunks_mut(H::DIGEST_BYTES)) {
        let mut hash = H::new();
        hash.update(seed);
        hash.update(&counter.to_be_bytes());
        for (byte, key) in chunk.iter_mut().zip(hash.finish().as_ref()) {
            *byte ^= key;
        }
    }
}

/// Encrypts `message` with RSAES-OAEP (RFC 8017 section 7.1.1), SHA-256 and an empty label.
///
/// # Errors
/// [`RsaError::ModulusTooSmallForEncoding`] when the message is too long or the random source
/// fails.
pub fn rsa_oaep_encrypt(
    public_key: &RsaPublicKey,
    message: &[u8],
    fill_random: FillRandomBytes<'_>,
) -> Result<Vec<u8>, RsaError> {
    let digest = Sha256::DIGEST_BYTES;
    let length = public_key.signature_bytes();
    if message.len() + 2 * digest + 2 > length {
        return Err(RsaError::ModulusTooSmallForEncoding);
    }
    let mut encoded = vec![0u8; length];
    let (seed, block) = encoded[1..].split_at_mut(digest);
    fill_random(seed).map_err(|_| RsaError::ModulusTooSmallForEncoding)?;
    block[..digest].copy_from_slice(&crate::sha256(b""));
    let start = block.len() - message.len();
    block[start - 1] = 1;
    block[start..].copy_from_slice(message);
    mask::<Sha256>(seed, block);
    mask::<Sha256>(block, seed);
    public_key
        .public_operation(&encoded)
        .ok_or(RsaError::ModulusTooSmallForEncoding)
}

/// Decrypts what [`rsa_oaep_encrypt`] made, or `None` when it was not made for this key.
pub fn rsa_oaep_decrypt(private_key: &RsaPrivateKey, ciphertext: &[u8]) -> Option<Vec<u8>> {
    let digest = Sha256::DIGEST_BYTES;
    let mut encoded = private_key.decrypted_message(ciphertext)?;
    if encoded.len() < 2 * digest + 2 {
        return None;
    }
    let first = encoded[0];
    let (seed, block) = encoded[1..].split_at_mut(digest);
    mask::<Sha256>(block, seed);
    mask::<Sha256>(seed, block);
    let mut separator = 0usize;
    let mut looking = 1u8;
    let mut padded = 1u8;
    for (at, &byte) in block.iter().enumerate().skip(digest) {
        let is_one = u8::from(byte == 1) & looking;
        separator |= at * usize::from(is_one);
        looking &= !is_one;
        padded &= u8::from(byte == 0) | (looking ^ 1);
    }
    let labelled = u8::from(constant_time_eq(&block[..digest], &crate::sha256(b"")));
    let fits = u8::from(first == 0) & labelled & padded & (looking ^ 1);
    (fits == 1).then(|| block[separator + 1..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rsa_pkcs1v15_sign, rsa_pkcs1v15_verify, sha256};

    fn seeded() -> impl FnMut(&mut [u8]) -> std::io::Result<()> {
        let mut state = 0u64;
        move |bytes: &mut [u8]| {
            for chunk in bytes.chunks_mut(32) {
                state += 1;
                chunk.copy_from_slice(&sha256(&state.to_be_bytes())[..chunk.len()]);
            }
            Ok(())
        }
    }

    #[test]
    fn small_inverses_multiply_back_to_one() {
        for modulus in [97u64, 1_000_003, (1 << 40) + 15] {
            for exponent in [5, 17, PUBLIC_EXPONENT] {
                let inverse = small_inverse(exponent, &[modulus])[0];
                assert_eq!(
                    u128::from(inverse) * u128::from(exponent) % u128::from(modulus),
                    1
                );
            }
        }
    }

    #[test]
    fn known_primes_and_composites_are_told_apart() {
        let mut random = seeded();
        let prime = [u64::MAX - 58];
        assert!(is_probably_prime(&prime, &mut random).unwrap());
        assert!(!is_probably_prime(&[u64::MAX - 60], &mut random).unwrap());
        assert!(!is_probably_prime(&[4_294_967_291 * 4_294_967_279], &mut random).unwrap());
        assert_eq!(small_primes()[..4], [3, 5, 7, 11]);
    }

    #[test]
    fn a_generated_key_signs_and_decrypts() {
        let mut random = seeded();
        let pair = generate_rsa_key(2048, &mut random).unwrap();
        let public = pair.key.public_key();
        assert_eq!(public.modulus_bits(), 2048);
        let signature = rsa_pkcs1v15_sign::<Sha256>(&pair.key, &sha256(b"text")).unwrap();
        assert!(rsa_pkcs1v15_verify::<Sha256>(public, &sha256(b"text"), &signature).is_ok());
        for message in [&b""[..], b"a", &[7; 190]] {
            let sealed = rsa_oaep_encrypt(public, message, &mut random).unwrap();
            assert_eq!(
                rsa_oaep_decrypt(&pair.key, &sealed).as_deref(),
                Some(message)
            );
            let sealed = rsa_pkcs1v15_encrypt(public, message, &mut random).unwrap();
            assert_eq!(
                rsa_pkcs1v15_decrypt(&pair.key, &sealed).as_deref(),
                Some(message)
            );
            let mut changed = sealed.clone();
            changed[100] ^= 1;
            assert_ne!(
                rsa_pkcs1v15_decrypt(&pair.key, &changed).as_deref(),
                Some(message)
            );
            assert_eq!(rsa_oaep_decrypt(&pair.key, &changed), None);
        }
        assert!(rsa_oaep_encrypt(public, &[0; 191], &mut random).is_err());
        assert!(rsa_pkcs1v15_encrypt(public, &[0; 246], &mut random).is_err());
        assert!(matches!(
            generate_rsa_key(1024, &mut random),
            Err(RsaKeyGenerationError::Size)
        ));
    }
}
