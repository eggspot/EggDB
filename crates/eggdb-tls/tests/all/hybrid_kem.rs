//! The `X25519MLKEM768` key exchange (draft-ietf-tls-ecdhe-mlkem) against a vector composed from
//! OpenSSL 4.1's ML-KEM-768 and RFC 7748's X25519 keys (D35, D805): both shares and the shared
//! secret, from the client's and the server's side, and the refusal of malformed shares.

use eggdb_tls::handshake::named_group;
use eggdb_tls::negotiation::{EphemeralKey, server_key_exchange};

struct Vector {
    client_random: Vec<u8>,
    server_random: Vec<u8>,
    client_share: Vec<u8>,
    server_share: Vec<u8>,
    shared_secret: Vec<u8>,
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

fn vector() -> Vector {
    let line = include_str!("../data/x25519mlkem768.txt")
        .lines()
        .find(|line| !line.starts_with('#') && !line.trim().is_empty())
        .unwrap();
    let fields: Vec<Vec<u8>> = line.split_whitespace().map(unhex).collect();
    let [client_random, server_random, client_share, server_share, shared_secret] =
        <[Vec<u8>; 5]>::try_from(fields).unwrap();
    Vector {
        client_random,
        server_random,
        client_share,
        server_share,
        shared_secret,
    }
}

fn replaying(bytes: &[u8]) -> impl FnMut(&mut [u8]) -> std::io::Result<()> + '_ {
    let mut at = 0;
    move |out: &mut [u8]| {
        out.copy_from_slice(&bytes[at..at + out.len()]);
        at += out.len();
        Ok(())
    }
}

#[test]
fn the_client_share_and_secret_match_the_composed_vector() {
    let vector = vector();
    let mut random = replaying(&vector.client_random);
    let key = EphemeralKey::generate(named_group::X25519_MLKEM768, &mut random)
        .unwrap()
        .unwrap();
    assert_eq!(key.group(), named_group::X25519_MLKEM768);
    assert_eq!(key.public_key(), vector.client_share);
    assert_eq!(
        key.shared_secret(&vector.server_share),
        Some(vector.shared_secret)
    );
}

#[test]
fn the_server_share_and_secret_match_the_composed_vector() {
    let vector = vector();
    let mut random = replaying(&vector.server_random);
    let exchange = server_key_exchange(
        named_group::X25519_MLKEM768,
        &vector.client_share,
        &mut random,
    )
    .unwrap()
    .unwrap();
    assert_eq!(exchange.share, vector.server_share);
    assert_eq!(exchange.shared_secret, vector.shared_secret);
}

#[test]
fn malformed_hybrid_shares_are_refused() {
    let vector = vector();
    let mut random = replaying(&vector.server_random);
    let short = &vector.client_share[..vector.client_share.len() - 1];
    assert!(
        server_key_exchange(named_group::X25519_MLKEM768, short, &mut random)
            .unwrap()
            .is_none()
    );
    let mut overflowing = vector.client_share.clone();
    overflowing[0] = 0xff;
    overflowing[1] = 0xff;
    let mut random = replaying(&vector.server_random);
    assert!(
        server_key_exchange(named_group::X25519_MLKEM768, &overflowing, &mut random)
            .unwrap()
            .is_none()
    );
    let mut low_order = vector.client_share.clone();
    let x25519_start = low_order.len() - 32;
    low_order[x25519_start..].fill(0);
    let mut random = replaying(&vector.server_random);
    assert!(
        server_key_exchange(named_group::X25519_MLKEM768, &low_order, &mut random)
            .unwrap()
            .is_none()
    );
    let mut random = replaying(&vector.client_random);
    let key = EphemeralKey::generate(named_group::X25519_MLKEM768, &mut random)
        .unwrap()
        .unwrap();
    assert!(
        key.shared_secret(&vector.server_share[1..])
            .is_none()
    );
}

#[test]
fn a_tampered_ciphertext_gives_a_different_secret_not_an_error() {
    let vector = vector();
    let mut random = replaying(&vector.client_random);
    let key = EphemeralKey::generate(named_group::X25519_MLKEM768, &mut random)
        .unwrap()
        .unwrap();
    let mut tampered = vector.server_share.clone();
    tampered[10] ^= 1;
    let secret = key.shared_secret(&tampered).unwrap();
    assert_eq!(secret.len(), 64);
    assert_ne!(secret[..32], vector.shared_secret[..32]);
    assert_eq!(secret[32..], vector.shared_secret[32..]);
}
