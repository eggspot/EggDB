//! EggDB's cryptography, written from the public standards and checked against their published
//! test vectors (D23, D35):
//! - [`Sha256`] and [`sha256`]: SHA-256 (FIPS 180-4);
//! - [`Sha512`], [`sha512`], [`Sha384`] and [`sha384`]: SHA-512 and SHA-384 (FIPS 180-4);
//! - [`Sha1`] and [`sha1`]: SHA-1 (FIPS 180-4), only for protocols that require it, such as
//!   MySQL's `mysql_native_password`;
//! - [`HashFunction`]: what every hash above offers, so the keyed functions are written once;
//! - [`Hmac`], [`hmac`] and [`hmac_sha256`]: HMAC over any of the hashes (RFC 2104, vectors from
//!   RFC 4231);
//! - [`hkdf_extract`] and [`hkdf_expand`]: HKDF (RFC 5869), the key derivation of TLS 1.3;
//! - [`ChaCha20`], [`Poly1305`] and the AEAD [`ChaCha20Poly1305`] (RFC 8439);
//! - [`Aes`] (FIPS 197) and the AEAD [`AesGcm`] (NIST SP 800-38D), with a computed S-box and a
//!   masked GHASH, so neither looks up memory by a secret;
//! - [`cbc_encrypt`], [`cbc_decrypt`], [`pkcs7_padded`], [`pkcs7_unpadded_length`],
//!   [`aes_cbc_pkcs7_encrypt`] and [`aes_cbc_pkcs7_decrypt`]: AES in CBC mode (NIST SP 800-38A)
//!   with PKCS#7 padding (RFC 5652), whose padding check takes the same time however wrong it is;
//! - [`x25519`], [`x25519_public_key`] and [`x25519_shared_secret`]: the X25519 key exchange
//!   (RFC 7748), by a constant-time Montgomery ladder;
//! - [`ed25519_verify`], [`ed25519_sign`] and [`ed25519_public_key`]: Ed25519 (RFC 8032) on the same
//!   field arithmetic, signing in constant time and verifying, which handles only public data, in variable time;
//! - [`P256PrivateKey`], [`P256PublicKey`], [`p256_shared_secret`], [`ecdsa_p256_sign`] and
//!   [`ecdsa_p256_verify`]: ECDH and ECDSA over the NIST P-256 curve (SEC 1, FIPS 186-5), with
//!   complete addition formulas, a constant-time fixed-window scalar multiplication and
//!   deterministic nonces (RFC 6979);
//! - [`RsaPublicKey`], [`RsaPrivateKey`], [`rsa_pkcs1v15_sign`], [`rsa_pkcs1v15_verify`],
//!   [`rsa_pss_sign`] and [`rsa_pss_verify`]: RSA signatures (RFC 8017), with a constant-time
//!   Montgomery exponentiation for the private key;
//! - [`Ff1`]: FF1 format-preserving encryption over AES (NIST SP 800-38G Rev. 1), for tokens
//!   that keep a value's length and alphabet;
//! - [`pbkdf2_hmac_sha256`]: PBKDF2 with HMAC-SHA-256 (RFC 8018, vectors from RFC 7914);
//! - [`base64_encode`] and [`base64_decode`]: Base64 with padding, the standard alphabet
//!   (RFC 4648), decoded strictly;
//! - [`sha3_224`], [`sha3_256`], [`sha3_384`], [`sha3_512`] and [`shake256`]: SHA-3 and SHAKE (FIPS 202);
//! - [`mlkem768_key_pair`], [`mlkem768_encapsulate`] and [`mlkem768_decapsulate`]: the ML-KEM-768
//!   key encapsulation mechanism (FIPS 203), for post-quantum key exchange in TLS;
//! - [`constant_time_eq`]: comparing secrets in time that depends only on their lengths.
//!
//! It has no dependencies and never panics on its input.

mod aead;
mod aes;
mod base64;
mod bignum;
mod blowfish;
mod cbc;
mod chacha20;
mod constant_time;
mod ed25519;
mod ff1;
mod gcm;
mod hash;
mod hkdf;
mod hmac;
mod md5;
mod mlkem;
mod p256;
mod pbkdf2;
mod poly1305;
mod psi;
mod rsa;
mod rsa_keys;
mod sha1;
mod sha256;
mod sha3;
mod sha512;
mod x25519;

pub use aead::{AEAD_NONCE_BYTES, AEAD_TAG_BYTES, AeadError, ChaCha20Poly1305};
pub use aes::{AES_BLOCK_BYTES, Aes, AesKeyLengthError};
pub use base64::{Base64Error, base64_decode, base64_encode};
pub use blowfish::{
    BCRYPT_COSTS, BLOWFISH_BLOCK_BYTES, Blowfish, bcrypt, bcrypt_salt, md5_crypt, md5_crypt_salt,
};
pub use cbc::{
    CbcError, aes_cbc_pkcs7_decrypt, aes_cbc_pkcs7_encrypt, cbc_decrypt, cbc_encrypt, pkcs7_padded,
    pkcs7_unpadded_length,
};
pub use chacha20::{CHACHA20_BLOCK_BYTES, CHACHA20_KEY_BYTES, CHACHA20_NONCE_BYTES, ChaCha20};
pub use constant_time::constant_time_eq;
pub use ed25519::{
    ED25519_PUBLIC_KEY_BYTES, ED25519_SEED_BYTES, ED25519_SIGNATURE_BYTES, ed25519_public_key,
    ed25519_sign, ed25519_verify,
};
pub use ff1::{Ff1, Ff1Error};
pub use gcm::AesGcm;
pub use hash::{HashFunction, MAX_HASH_BLOCK_BYTES, MAX_HASH_DIGEST_BYTES};
pub use hkdf::{HkdfError, hkdf_expand, hkdf_extract};
pub use hmac::{Hmac, HmacSha256, hmac, hmac_sha256};
pub use md5::{Md5, md5_checksum};
pub use mlkem::{
    MLKEM_KEY_GENERATION_SEED_BYTES, MLKEM_SHARED_SECRET_BYTES, MLKEM768_CIPHERTEXT_BYTES,
    MLKEM768_DECAPSULATION_KEY_BYTES, MLKEM768_ENCAPSULATION_KEY_BYTES, MlKemInvalidKey,
    mlkem768_decapsulate, mlkem768_encapsulate, mlkem768_key_pair,
};
pub use p256::{
    EcdsaP256Signature, P256_COMPRESSED_POINT_BYTES, P256_ELEMENT_BYTES,
    P256_UNCOMPRESSED_POINT_BYTES, P256Error, P256PrivateKey, P256PublicKey, ecdsa_p256_sign,
    ecdsa_p256_verify, p256_shared_secret,
};
pub use pbkdf2::{pbkdf2_hmac_sha256, pbkdf2_hmac_sha512};
pub use poly1305::{POLY1305_KEY_BYTES, POLY1305_TAG_BYTES, Poly1305, poly1305};
pub use psi::{
    PSI_ELEMENT_BYTES, PSI_MAX_KEY_BYTES, PSI_MIN_KEY_BYTES, PsiError, psi_blind, psi_reblind,
};
pub use rsa::{
    RSA_MAX_MODULUS_BITS, RSA_MAX_PUBLIC_EXPONENT_BITS, RSA_MIN_PRIVATE_MODULUS_BITS,
    RSA_MIN_PUBLIC_MODULUS_BITS, RsaError, RsaPkcs1Hash, RsaPrivateKey, RsaPublicKey,
    rsa_pkcs1v15_sign, rsa_pkcs1v15_verify, rsa_pss_sign, rsa_pss_verify,
};
pub use rsa_keys::{
    FillRandomBytes, RsaKeyGenerationError, RsaKeyPair, generate_rsa_key, rsa_oaep_decrypt,
    rsa_oaep_encrypt, rsa_pkcs1v15_decrypt, rsa_pkcs1v15_encrypt,
};
pub use sha1::{SHA1_BLOCK_BYTES, SHA1_DIGEST_BYTES, Sha1, sha1};
pub use sha3::{
    SHA3_224_DIGEST_BYTES, SHA3_256_DIGEST_BYTES, SHA3_384_DIGEST_BYTES, SHA3_512_DIGEST_BYTES,
    sha3_224, sha3_256, sha3_384, sha3_512, shake256,
};
pub use sha256::{
    SHA224_DIGEST_BYTES, SHA256_BLOCK_BYTES, SHA256_DIGEST_BYTES, Sha256, sha224, sha256,
};
pub use sha512::{
    SHA384_DIGEST_BYTES, SHA512_BLOCK_BYTES, SHA512_DIGEST_BYTES, Sha384, Sha512, sha384, sha512,
};
pub use x25519::{
    X25519_KEY_BYTES, X25519LowOrderPoint, x25519, x25519_public_key, x25519_shared_secret,
};
