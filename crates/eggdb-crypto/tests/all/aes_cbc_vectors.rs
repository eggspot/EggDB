//! The published test vectors of AES-CBC with PKCS#7 padding (D35, D661), the mode Oracle's
//! `DBMS_CRYPTO` uses by default: every Wycheproof case, whose wrong-padding ciphertexts must all
//! be refused with the same error, so no caller can become a padding oracle.

use eggdb_crypto::{AES_BLOCK_BYTES, CbcError, aes_cbc_pkcs7_decrypt, aes_cbc_pkcs7_encrypt};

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
fn aes_cbc_pkcs7_agrees_with_every_wycheproof_case() {
    let mut checked = 0;
    for line in include_str!("../data/wycheproof_aes_cbc_pkcs5.txt").lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [case, result, key, iv, message, ciphertext] = fields[..] else {
            panic!("a malformed vector line: {line}");
        };
        let key = unhex(key);
        let iv: [u8; AES_BLOCK_BYTES] = unhex(iv).try_into().unwrap();
        let message = unhex(message);
        let ciphertext = unhex(ciphertext);
        match result {
            "valid" => {
                assert_eq!(aes_cbc_pkcs7_encrypt(&key, &iv, &message).unwrap(), ciphertext, "Wycheproof case {case} encrypts");
                assert_eq!(aes_cbc_pkcs7_decrypt(&key, &iv, &ciphertext).unwrap(), message, "Wycheproof case {case} decrypts");
            }
            _ => {
                let refused = aes_cbc_pkcs7_decrypt(&key, &iv, &ciphertext).unwrap_err();
                assert!(
                    matches!(refused, CbcError::BadPadding | CbcError::NotWholeBlocks),
                    "Wycheproof case {case} gave {refused:?}"
                );
            }
        }
        checked += 1;
    }
    assert_eq!(checked, 216);
}

#[test]
fn aes_cbc_refuses_bad_keys_and_partial_blocks() {
    let iv = [0u8; AES_BLOCK_BYTES];
    assert_eq!(aes_cbc_pkcs7_encrypt(&[0u8; 15], &iv, b"x"), Err(CbcError::KeyLength));
    assert_eq!(aes_cbc_pkcs7_decrypt(&[0u8; 16], &iv, &[]), Err(CbcError::NotWholeBlocks));
    assert_eq!(aes_cbc_pkcs7_decrypt(&[0u8; 16], &iv, &[0u8; 17]), Err(CbcError::NotWholeBlocks));
}
