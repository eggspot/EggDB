//! Private set intersection blinding (D35) against an independent computation with Python's big
//! integers modulo RFC 3526's 2048-bit MODP prime, the commutativity two parties rely on, and the
//! refusal of weak keys and of values outside the prime-order subgroup, which would leak key bits.

use eggdb_crypto::{PSI_ELEMENT_BYTES, PsiError, psi_blind, psi_reblind};

const PRIME_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AACAA68FFFFFFFFFFFFFFFF";

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

fn prime_minus(amount: u8) -> Vec<u8> {
    let mut bytes = unhex(PRIME_HEX);
    let last = bytes.len() - 1;
    bytes[last] -= amount;
    bytes
}

#[test]
fn blinding_matches_the_independent_reference() {
    let mut checked = 0;
    for line in include_str!("../data/psi_reference.txt").lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<Vec<u8>> = line.split_whitespace().map(unhex).collect();
        let [element, first, second, blinded, reblinded] = &fields[..] else {
            panic!("a malformed reference line: {line}");
        };
        assert_eq!(psi_blind(element, first).unwrap().to_vec(), *blinded);
        assert_eq!(psi_reblind(blinded, second).unwrap().to_vec(), *reblinded);
        let other_way = psi_reblind(&psi_blind(element, second).unwrap(), first).unwrap();
        assert_eq!(other_way.to_vec(), *reblinded);
        checked += 1;
    }
    assert_eq!(checked, 24);
}

#[test]
fn weak_keys_are_refused() {
    assert_eq!(psi_blind(b"x", &[7u8; 31]), Err(PsiError::WeakKey));
    assert_eq!(psi_blind(b"x", &[7u8; 65]), Err(PsiError::WeakKey));
    assert_eq!(psi_blind(b"x", &[0u8; 32]), Err(PsiError::WeakKey));
    let blinded = psi_blind(b"x", &[7u8; 32]).unwrap();
    assert_eq!(psi_reblind(&blinded, &[0u8; 40]), Err(PsiError::WeakKey));
}

#[test]
fn values_outside_the_prime_order_subgroup_are_refused() {
    let key = [9u8; 32];
    let mut one = [0u8; PSI_ELEMENT_BYTES];
    one[PSI_ELEMENT_BYTES - 1] = 1;
    let refused: [&[u8]; 6] = [
        &[0u8; PSI_ELEMENT_BYTES],
        &one,
        &prime_minus(1),
        &prime_minus(0),
        &[0xffu8; PSI_ELEMENT_BYTES],
        &[3u8; PSI_ELEMENT_BYTES - 1],
    ];
    for value in refused {
        assert_eq!(psi_reblind(value, &key), Err(PsiError::NotAnElement), "{:02x?}", &value[value.len() - 4..]);
    }
}
