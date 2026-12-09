//! The published test vectors of Ed25519 (D35, D617): RFC 8032 section 7.1's tests 1 to 3, signed
//! and verified, and every Wycheproof verification case. Wycheproof's "acceptable" cases (small-
//! and mixed-order public keys) may go either way; every "invalid" one, including malleable
//! signatures whose scalar is not below the group order, must be refused.

use eggdb_crypto::{ED25519_PUBLIC_KEY_BYTES, ED25519_SIGNATURE_BYTES, ed25519_public_key, ed25519_sign, ed25519_verify};

fn unhex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

#[test]
fn ed25519_signs_and_verifies_rfc_8032_tests_1_to_3() {
    let cases = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "-",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ];
    for (seed, public, message, signature) in cases {
        let seed: [u8; 32] = unhex(seed).try_into().unwrap();
        let public: [u8; ED25519_PUBLIC_KEY_BYTES] = unhex(public).try_into().unwrap();
        let signature: [u8; ED25519_SIGNATURE_BYTES] = unhex(signature).try_into().unwrap();
        let message = unhex(message);
        assert_eq!(ed25519_public_key(&seed), public);
        assert_eq!(ed25519_sign(&seed, &message), signature);
        assert!(ed25519_verify(&public, &message, &signature));
        let mut other = message.clone();
        other.push(0);
        assert!(!ed25519_verify(&public, &other, &signature));
    }
}

#[test]
fn ed25519_verify_agrees_with_every_wycheproof_case() {
    let mut checked = 0;
    for line in include_str!("../data/wycheproof_ed25519.txt").lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [case, result, public, message, signature] = fields[..] else {
            panic!("a malformed vector line: {line}");
        };
        let public: [u8; ED25519_PUBLIC_KEY_BYTES] = unhex(public).try_into().unwrap();
        let message = unhex(message);
        let verified = match <[u8; ED25519_SIGNATURE_BYTES]>::try_from(unhex(signature)) {
            Ok(signature) => ed25519_verify(&public, &message, &signature),
            Err(_) => false,
        };
        match result {
            "valid" => assert!(verified, "Wycheproof case {case} should verify"),
            "invalid" => assert!(!verified, "Wycheproof case {case} should be refused"),
            _ => {}
        }
        checked += 1;
    }
    assert_eq!(checked, 210);
}
