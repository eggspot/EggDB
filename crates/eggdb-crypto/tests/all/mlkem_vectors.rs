//! The published test vectors of ML-KEM-768 (D35, D804): Wycheproof's copies of FIPS 203's key
//! generation, encapsulation and decapsulation cases, with encapsulation keys whose coefficients
//! overflow the modulus, decapsulation keys with a corrupted hash or embedded key, wrong lengths,
//! and the implicit-rejection secrets of malformed ciphertexts. Long keys and ciphertexts are
//! stored as their SHA-256.

use eggdb_crypto::{
    MLKEM_KEY_GENERATION_SEED_BYTES, mlkem768_decapsulate, mlkem768_encapsulate, mlkem768_key_pair, sha256,
};

fn unhex(text: &str) -> Vec<u8> {
    if text == "-" {
        return Vec::new();
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

fn cases(data: &str) -> impl Iterator<Item = Vec<&str>> {
    data.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| line.split_whitespace().collect())
}

#[test]
fn mlkem768_key_generation_matches_fips_203() {
    let mut checked = 0;
    for fields in cases(include_str!("../data/wycheproof_mlkem768_keygen.txt")) {
        let [case, seed, encapsulation_hash, decapsulation_hash] = fields[..] else {
            panic!("a malformed vector line: {fields:?}");
        };
        let seed: [u8; MLKEM_KEY_GENERATION_SEED_BYTES] = unhex(seed).try_into().unwrap();
        let (encapsulation, decapsulation) = mlkem768_key_pair(&seed);
        assert_eq!(sha256(&encapsulation).to_vec(), unhex(encapsulation_hash), "case {case}'s encapsulation key");
        assert_eq!(sha256(&decapsulation).to_vec(), unhex(decapsulation_hash), "case {case}'s decapsulation key");
        checked += 1;
    }
    assert_eq!(checked, 100);
}

#[test]
fn mlkem768_decapsulation_matches_every_wycheproof_case() {
    let mut checked = 0;
    for fields in cases(include_str!("../data/wycheproof_mlkem768_decaps.txt")) {
        let [case, result, seed, encapsulation_hash, ciphertext, secret] = fields[..] else {
            panic!("a malformed vector line: {fields:?}");
        };
        let outcome = <[u8; MLKEM_KEY_GENERATION_SEED_BYTES]>::try_from(unhex(seed))
            .ok()
            .and_then(|seed| {
                let (encapsulation, decapsulation) = mlkem768_key_pair(&seed);
                if encapsulation_hash != "-" {
                    assert_eq!(sha256(&encapsulation).to_vec(), unhex(encapsulation_hash), "case {case}'s key");
                }
                mlkem768_decapsulate(&decapsulation, &unhex(ciphertext)).ok()
            });
        match result {
            "valid" => assert_eq!(outcome.map(|secret| secret.to_vec()), Some(unhex(secret)), "case {case}"),
            _ => assert!(outcome.is_none(), "case {case} should be refused"),
        }
        checked += 1;
    }
    assert_eq!(checked, 201);
}

#[test]
fn mlkem768_encapsulation_matches_every_wycheproof_case() {
    let mut checked = 0;
    for fields in cases(include_str!("../data/wycheproof_mlkem768_encaps.txt")) {
        let [case, result, message, encapsulation, ciphertext_hash, secret] = fields[..] else {
            panic!("a malformed vector line: {fields:?}");
        };
        let message: Option<[u8; 32]> = unhex(message).try_into().ok();
        let outcome = message.and_then(|message| mlkem768_encapsulate(&unhex(encapsulation), &message).ok());
        match result {
            "valid" => {
                let (ciphertext, shared) = outcome.unwrap_or_else(|| panic!("case {case} should encapsulate"));
                assert_eq!(sha256(&ciphertext).to_vec(), unhex(ciphertext_hash), "case {case}'s ciphertext");
                assert_eq!(shared.to_vec(), unhex(secret), "case {case}'s secret");
            }
            _ => assert!(outcome.is_none(), "case {case} should be refused"),
        }
        checked += 1;
    }
    assert_eq!(checked, 265);
}

#[test]
fn mlkem768_decapsulation_checks_the_decapsulation_key() {
    let mut checked = 0;
    for fields in cases(include_str!("../data/wycheproof_mlkem768_expanded_decaps.txt")) {
        let [case, result, decapsulation, ciphertext, secret] = fields[..] else {
            panic!("a malformed vector line: {fields:?}");
        };
        let outcome = mlkem768_decapsulate(&unhex(decapsulation), &unhex(ciphertext)).ok();
        match result {
            "valid" => assert_eq!(outcome.map(|secret| secret.to_vec()), Some(unhex(secret)), "case {case}"),
            _ => assert!(outcome.is_none(), "case {case} should be refused"),
        }
        checked += 1;
    }
    assert_eq!(checked, 9);
}
