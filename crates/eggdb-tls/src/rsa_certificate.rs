//! Self-signed certificates of RSA keys, and RSA private keys as PKCS#8 files, plain or encrypted
//! with a password (RFC 5958 and PBES2 of RFC 8018).

use crate::der::{DerError, DerReader, DerWriter, tag};
use crate::oid;
use crate::private_key::{FillRandom, PrivateKey};
use crate::x509::Certificate;
use crate::x509_time::encode_certificate_time;
use eggdb_crypto::{RsaKeyPair, RsaPrivateKey, RsaPublicKey, Sha256, rsa_pkcs1v15_sign, sha256};

const VERSION_3: u64 = 2;
const PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const HMAC_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x09];
const AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];
const PASSWORD_ROUNDS: u32 = 600_000;
const MOST_PASSWORD_ROUNDS: u64 = 10_000_000;

fn written(build: impl FnOnce(&mut DerWriter)) -> Vec<u8> {
    let mut writer = DerWriter::new();
    build(&mut writer);
    writer.into_bytes()
}

fn write_algorithm(writer: &mut DerWriter, algorithm: &[u8]) {
    writer.write_sequence(|sequence| {
        sequence.write_object_identifier(algorithm);
        sequence.write_null();
    });
}

fn write_name(writer: &mut DerWriter, common_name: &str) {
    writer.write_sequence(|name| {
        name.write_constructed(tag::SET, |relative| {
            relative.write_sequence(|attribute| {
                attribute.write_object_identifier(oid::COMMON_NAME);
                attribute.write(tag::UTF8_STRING, common_name.as_bytes());
            });
        });
    });
}

/// `key` as PKCS#1's `RSAPublicKey`.
pub fn rsa_public_key_der(key: &RsaPublicKey) -> Vec<u8> {
    written(|writer| {
        writer.write_sequence(|sequence| {
            sequence.write_unsigned_integer(&key.modulus());
            sequence.write_unsigned_integer(&key.public_exponent());
        });
    })
}

/// The key in PKCS#1's `RSAPublicKey`.
///
/// # Errors
/// When the bytes are not one, or its numbers make no RSA key.
pub fn rsa_public_key_from_der(der: &[u8]) -> Result<RsaPublicKey, DerError> {
    let mut reader = DerReader::new(der);
    let mut sequence = reader.read_sequence()?;
    let modulus = sequence.read_unsigned_integer()?;
    let exponent = sequence.read_unsigned_integer()?;
    sequence.finish()?;
    reader.finish()?;
    RsaPublicKey::new(modulus, exponent).map_err(|_| DerError::IntegerEncoding)
}

/// A self-signed certificate of `key` for `common_name`, valid between the two times (seconds since
/// 1970), signed with SHA-256. `None` when a time is outside the years 0 to 9999 or they are the
/// wrong way round.
pub fn self_signed_rsa_certificate(
    common_name: &str,
    not_before: i64,
    not_after: i64,
    key: &RsaPrivateKey,
    serial_number: &[u8],
) -> Option<Certificate> {
    if not_after < not_before {
        return None;
    }
    let start = encode_certificate_time(not_before)?;
    let end = encode_certificate_time(not_after)?;
    let public = rsa_public_key_der(key.public_key());
    let body = written(|writer| {
        writer.write_sequence(|body| {
            body.write_constructed(tag::context_constructed(0), |version| {
                version.write_small_unsigned_integer(VERSION_3);
            });
            body.write_unsigned_integer(serial_number);
            write_algorithm(body, oid::SHA256_WITH_RSA_ENCRYPTION);
            write_name(body, common_name);
            body.write_sequence(|validity| {
                validity.write(start.0, start.1.as_bytes());
                validity.write(end.0, end.1.as_bytes());
            });
            write_name(body, common_name);
            body.write_sequence(|info| {
                write_algorithm(info, oid::RSA_ENCRYPTION);
                info.write_bit_string(&public);
            });
        });
    });
    let signature = rsa_pkcs1v15_sign::<Sha256>(key, &sha256(&body)).ok()?;
    let certificate = written(|writer| {
        writer.write_sequence(|sequence| {
            sequence.write_encoded(&body);
            write_algorithm(sequence, oid::SHA256_WITH_RSA_ENCRYPTION);
            sequence.write_bit_string(&signature);
        });
    });
    Certificate::from_der(&certificate).ok()
}

/// `pair` as a PKCS#8 `PrivateKeyInfo`.
pub fn rsa_private_key_info(pair: &RsaKeyPair) -> Vec<u8> {
    let public = pair.key.public_key();
    let numbers = written(|writer| {
        writer.write_sequence(|sequence| {
            sequence.write_small_unsigned_integer(0);
            sequence.write_unsigned_integer(&public.modulus());
            sequence.write_unsigned_integer(&public.public_exponent());
            sequence.write_unsigned_integer(&pair.private_exponent);
            for number in pair.primes.iter().chain(&pair.prime_exponents) {
                sequence.write_unsigned_integer(number);
            }
            sequence.write_unsigned_integer(&pair.coefficient);
        });
    });
    written(|writer| {
        writer.write_sequence(|sequence| {
            sequence.write_small_unsigned_integer(0);
            write_algorithm(sequence, oid::RSA_ENCRYPTION);
            sequence.write_octet_string(&numbers);
        });
    })
}

/// `private_key_info` encrypted under `password` as a PKCS#8 `EncryptedPrivateKeyInfo`: AES-256-CBC
/// under a key of PBKDF2 with HMAC-SHA-256, which OpenSSL reads too.
///
/// # Errors
/// When the random source fails.
pub fn encrypted_private_key_info(
    private_key_info: &[u8],
    password: &str,
    fill_random: FillRandom<'_>,
) -> std::io::Result<Vec<u8>> {
    let mut salt = [0u8; 16];
    let mut iv = [0u8; 16];
    fill_random(&mut salt)?;
    fill_random(&mut iv)?;
    let mut key = [0u8; 32];
    eggdb_crypto::pbkdf2_hmac_sha256(password.as_bytes(), &salt, PASSWORD_ROUNDS, &mut key);
    let sealed = eggdb_crypto::aes_cbc_pkcs7_encrypt(&key, &iv, private_key_info)
        .map_err(|_| std::io::Error::other("the key cannot be encrypted"))?;
    Ok(written(|writer| {
        writer.write_sequence(|sequence| {
            sequence.write_sequence(|algorithm| {
                algorithm.write_object_identifier(PBES2);
                algorithm.write_sequence(|parameters| {
                    parameters.write_sequence(|derivation| {
                        derivation.write_object_identifier(PBKDF2);
                        derivation.write_sequence(|parameters| {
                            parameters.write_octet_string(&salt);
                            parameters.write_small_unsigned_integer(u64::from(PASSWORD_ROUNDS));
                            write_algorithm(parameters, HMAC_WITH_SHA256);
                        });
                    });
                    parameters.write_sequence(|cipher| {
                        cipher.write_object_identifier(AES256_CBC);
                        cipher.write_octet_string(&iv);
                    });
                });
            });
            sequence.write_octet_string(&sealed);
        });
    }))
}

/// The `PrivateKeyInfo` in `der`, which holds it plain or encrypted under `password`. `None` when it
/// is neither, or the password is another.
pub fn opened_private_key_info(der: &[u8], password: Option<&str>) -> Option<Vec<u8>> {
    if PrivateKey::from_pkcs8_der(der).is_ok() {
        return Some(der.to_vec());
    }
    let password = password?;
    let read = || -> Result<Option<Vec<u8>>, DerError> {
        let mut reader = DerReader::new(der);
        let mut sequence = reader.read_sequence()?;
        let mut algorithm = sequence.read_sequence()?;
        if algorithm.read_object_identifier()? != PBES2 {
            return Ok(None);
        }
        let mut parameters = algorithm.read_sequence()?;
        let mut derivation = parameters.read_sequence()?;
        if derivation.read_object_identifier()? != PBKDF2 {
            return Ok(None);
        }
        let mut derivation = derivation.read_sequence()?;
        let salt = derivation.read_octet_string()?;
        let rounds = derivation.read_small_unsigned_integer()?;
        if derivation.peek_tag() == Some(tag::INTEGER) {
            derivation.read_small_unsigned_integer()?;
        }
        let mut hash = derivation.read_sequence()?;
        let mut cipher = parameters.read_sequence()?;
        let known = hash.read_object_identifier()? == HMAC_WITH_SHA256
            && cipher.read_object_identifier()? == AES256_CBC;
        let iv = cipher.read_octet_string()?;
        let sealed = sequence.read_octet_string()?;
        let (Ok(iv), Ok(rounds)) = (
            <[u8; 16]>::try_from(iv),
            u32::try_from(rounds.min(MOST_PASSWORD_ROUNDS + 1)),
        ) else {
            return Ok(None);
        };
        if !known || rounds == 0 || u64::from(rounds) > MOST_PASSWORD_ROUNDS {
            return Ok(None);
        }
        let mut key = [0u8; 32];
        eggdb_crypto::pbkdf2_hmac_sha256(password.as_bytes(), salt, rounds, &mut key);
        Ok(eggdb_crypto::aes_cbc_pkcs7_decrypt(&key, &iv, sealed).ok())
    };
    read()
        .ok()
        .flatten()
        .filter(|plain| PrivateKey::from_pkcs8_der(plain).is_ok())
}

/// The RSA key in the PKCS#8 `private_key_info`.
pub fn rsa_key_of(private_key_info: &[u8]) -> Option<RsaPrivateKey> {
    match PrivateKey::from_pkcs8_der(private_key_info).ok()? {
        PrivateKey::Rsa(key) => Some(key),
        PrivateKey::P256(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_key_makes_a_certificate_and_travels_encrypted() {
        let mut state = 0u64;
        let mut random = |bytes: &mut [u8]| {
            for chunk in bytes.chunks_mut(32) {
                state += 1;
                chunk.copy_from_slice(&sha256(&state.to_be_bytes())[..chunk.len()]);
            }
            Ok(())
        };
        let pair = eggdb_crypto::generate_rsa_key(2048, &mut random).unwrap();
        let certificate =
            self_signed_rsa_certificate("Shipping", 0, 86_400, &pair.key, &[1, 2, 3]).unwrap();
        assert_eq!(certificate.subject().common_names(), ["Shipping"]);
        assert!(
            certificate
                .verify_signed_by(certificate.public_key())
                .is_ok()
        );
        assert!(self_signed_rsa_certificate("Shipping", 5, 4, &pair.key, &[1]).is_none());
        let public = pair.key.public_key();
        assert!(rsa_public_key_from_der(&rsa_public_key_der(public)).unwrap() == *public);
        let plain = rsa_private_key_info(&pair);
        assert!(rsa_key_of(&plain).unwrap().public_key() == public);
        let sealed = encrypted_private_key_info(&plain, "travel", &mut random).unwrap();
        assert_eq!(
            opened_private_key_info(&sealed, Some("travel")).as_deref(),
            Some(&plain[..])
        );
        assert_eq!(opened_private_key_info(&sealed, Some("other")), None);
        assert_eq!(opened_private_key_info(&sealed, None), None);
        assert_eq!(
            opened_private_key_info(&plain, None).as_deref(),
            Some(&plain[..])
        );
    }
}
