//! SHA-3 and SHAKE256 (D35, D804) against FIPS 202's published examples, and differentially
//! against Python's hashlib for messages of every length up to 300 bytes, across the 136-byte and
//! 72-byte rate boundaries.

use eggdb_crypto::{sha3_256, sha3_512, shake256};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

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
fn sha3_matches_the_fips_202_examples() {
    assert_eq!(hex(&sha3_256(&[b""])), "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a");
    assert_eq!(hex(&sha3_256(&[b"abc"])), "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532");
    assert_eq!(
        hex(&sha3_512(&[b"abc"])),
        "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"
    );
    assert_eq!(
        hex(&shake256(&[b""], 32)),
        "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f"
    );
}

#[test]
fn sha3_gives_the_same_digest_however_the_message_is_split() {
    let message: Vec<u8> = (0..300u32).map(|index| (index * 11 + 5) as u8).collect();
    for split in [1, 71, 72, 73, 135, 136, 137] {
        let parts: Vec<&[u8]> = message.chunks(split).collect();
        assert_eq!(sha3_256(&parts), sha3_256(&[&message]), "pieces of {split}");
        assert_eq!(sha3_512(&parts), sha3_512(&[&message]), "pieces of {split}");
        assert_eq!(shake256(&parts, 200), shake256(&[&message], 200), "pieces of {split}");
    }
}

#[test]
fn sha3_and_shake256_agree_with_the_reference_digests() {
    let mut checked = 0;
    for line in include_str!("../data/sha3_reference.txt").lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [function, message, digest] = fields[..] else {
            panic!("a malformed reference line: {line}");
        };
        let message = unhex(message);
        let ours = match function {
            "sha3-256" => sha3_256(&[&message]).to_vec(),
            "sha3-512" => sha3_512(&[&message]).to_vec(),
            other => {
                let length: usize = other.strip_prefix("shake256-").unwrap().parse().unwrap();
                shake256(&[&message], length)
            }
        };
        assert_eq!(hex(&ours), digest, "{function} of {} bytes", message.len());
        checked += 1;
    }
    assert_eq!(checked, 906);
}
