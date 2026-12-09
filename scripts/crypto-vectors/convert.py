#!/usr/bin/env python3
import hashlib
import json
import os
import sys

SOURCE = "https://github.com/C2SP/wycheproof, Apache-2.0"
USAGE = """Converts Wycheproof JSON test vectors into the plain text files eggdb-crypto's tests read.

usage: scripts/crypto-vectors/convert.py <folder of Wycheproof JSON files> <output folder>

The folder holds these files from https://github.com/C2SP/wycheproof/tree/main/testvectors_v1
(Apache-2.0): ed25519_test.json, aes_cbc_pkcs5_test.json, mlkem_768_keygen_seed_test.json,
mlkem_768_test.json, mlkem_768_encaps_test.json and mlkem_768_semi_expanded_decaps_test.json.
Each output line is one case, its fields separated by spaces, '-' standing for an empty value.
Long ML-KEM keys and ciphertexts that a case only compares are stored as their SHA-256, which
the tests check with eggdb-crypto's own SHA-256 (itself checked against FIPS 180-4's examples).

It also writes sha3_reference.txt: SHA3-256, SHA3-512 and SHAKE256 of messages of every length
up to 300 bytes and of FIPS 202's 1600-bit 0xa3 message, from Python's hashlib (OpenSSL's or
its own Keccak), as a differential reference; hash_reference.txt, the same for MD5, SHA-1,
SHA-224, SHA-256, SHA-384 and SHA-512; and psi_reference.txt: elements blinded and
reblinded as eggdb-crypto's private set intersection does, H(x)^(2a) then ^b modulo RFC 3526's
2048-bit MODP prime, by Python's own big integers.
"""
MODP_2048 = int(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DD"
    "EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED"
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F"
    "83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B"
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA0510"
    "15728E5A8AACAA68FFFFFFFFFFFFFFFF",
    16,
)
PSI_DOMAIN = b"eggdb-psi-v1"


def text(value):
    return value if value else "-"


def sha256_hex(hex_text):
    return hashlib.sha256(bytes.fromhex(hex_text)).hexdigest() if hex_text else "-"


def cases(document):
    for group in document["testGroups"]:
        for case in group["tests"]:
            yield group, case


def load(folder, name):
    with open(os.path.join(folder, name), encoding="utf-8") as file:
        return json.load(file)


def write(folder, name, header, lines):
    with open(os.path.join(folder, name), "w", encoding="utf-8", newline="\n") as file:
        for line in header:
            file.write(f"# {line}\n")
        for line in lines:
            file.write(line + "\n")


def ed25519(source, out):
    lines = []
    for group, case in cases(load(source, "ed25519_test.json")):
        lines.append(" ".join([str(case["tcId"]), case["result"], group["publicKey"]["pk"], text(case["msg"]), text(case["sig"])]))
    write(out, "wycheproof_ed25519.txt", [f"Wycheproof Ed25519 verification vectors ({SOURCE}).", "tcId result public_key message signature; '-' stands for empty."], lines)


def aes_cbc(source, out):
    lines = []
    for _, case in cases(load(source, "aes_cbc_pkcs5_test.json")):
        lines.append(" ".join([str(case["tcId"]), case["result"], case["key"], case["iv"], text(case["msg"]), text(case["ct"])]))
    write(out, "wycheproof_aes_cbc_pkcs5.txt", [f"Wycheproof AES-CBC with PKCS#5 padding vectors ({SOURCE}).", "tcId result key iv message ciphertext; '-' stands for empty."], lines)


def mlkem(source, out):
    keygen = []
    for _, case in cases(load(source, "mlkem_768_keygen_seed_test.json")):
        keygen.append(" ".join([str(case["tcId"]), case["seed"], sha256_hex(case["ek"]), sha256_hex(case["dk"])]))
    write(out, "wycheproof_mlkem768_keygen.txt", [f"Wycheproof ML-KEM-768 key generation from a seed, FIPS 203's own cases ({SOURCE}).", "tcId seed sha256(encapsulation_key) sha256(decapsulation_key)."], keygen)

    decaps = []
    for _, case in cases(load(source, "mlkem_768_test.json")):
        decaps.append(" ".join([str(case["tcId"]), case["result"], text(case["seed"]), sha256_hex(case.get("ek", "")), text(case["c"]), text(case["K"])]))
    write(out, "wycheproof_mlkem768_decaps.txt", [f"Wycheproof ML-KEM-768 key generation then decapsulation ({SOURCE}).", "tcId result seed sha256(encapsulation_key) ciphertext shared_secret; '-' stands for empty."], decaps)

    encaps = []
    for _, case in cases(load(source, "mlkem_768_encaps_test.json")):
        encaps.append(" ".join([str(case["tcId"]), case["result"], case["m"], case["ek"], sha256_hex(case["c"]), text(case["K"])]))
    write(out, "wycheproof_mlkem768_encaps.txt", [f"Wycheproof ML-KEM-768 encapsulation, with keys whose coefficients overflow the modulus ({SOURCE}).", "tcId result message encapsulation_key sha256(ciphertext) shared_secret; '-' stands for empty."], encaps)

    expanded = []
    for _, case in cases(load(source, "mlkem_768_semi_expanded_decaps_test.json")):
        expanded.append(" ".join([str(case["tcId"]), case["result"], case["dk"], case["c"], text(case.get("K", ""))]))
    write(out, "wycheproof_mlkem768_expanded_decaps.txt", [f"Wycheproof ML-KEM-768 decapsulation with a given decapsulation key ({SOURCE}).", "tcId result decapsulation_key ciphertext shared_secret; '-' stands for empty."], expanded)


def message(length):
    return bytes((index * 31 + length * 7 + 1) % 256 for index in range(length))


def sha3(out):
    lines = []
    messages = [message(length) for length in range(301)] + [bytes([0xA3]) * 200]
    for data in messages:
        hex_data = text(data.hex())
        lines.append(f"sha3-256 {hex_data} {hashlib.sha3_256(data).hexdigest()}")
        lines.append(f"sha3-512 {hex_data} {hashlib.sha3_512(data).hexdigest()}")
        length = 1 + (len(data) * 13) % 300
        lines.append(f"shake256-{length} {hex_data} {hashlib.shake_256(data).hexdigest(length)}")
    write(out, "sha3_reference.txt", ["SHA3-256, SHA3-512 and SHAKE256 (FIPS 202) from Python's hashlib, written by scripts/crypto-vectors/convert.py.", "function message digest; message byte i of a length-n message is (31i + 7n + 1) mod 256, then FIPS 202's 200 bytes of 0xa3; '-' stands for empty."], lines)


def hashes(out):
    lines = []
    for length in range(301):
        data = message(length)
        hex_data = text(data.hex())
        for name in ["md5", "sha1", "sha224", "sha256", "sha384", "sha512"]:
            lines.append(f"{name} {hex_data} {hashlib.new(name, data).hexdigest()}")
    write(out, "hash_reference.txt", ["MD5, SHA-1 and SHA-2 from Python's hashlib, written by scripts/crypto-vectors/convert.py.", "function message digest; message byte i of a length-n message is (31i + 7n + 1) mod 256; '-' stands for empty."], lines)


def psi_hashed(element):
    out = b"".join(hashlib.sha256(PSI_DOMAIN + counter.to_bytes(4, "big") + element).digest() for counter in range(8))
    return int.from_bytes(b"\x00" + out[1:], "big")


def psi(out):
    lines = []
    for index in range(24):
        element = f"element-{index}".encode() * (index % 3 + 1)
        first = bytes((index * 17 + at * 3 + 1) % 256 for at in range(32 + index))
        second = bytes((index * 5 + at * 11 + 7) % 256 for at in range(64 - index))
        blinded = pow(psi_hashed(element) % MODP_2048, 2 * int.from_bytes(first, "big"), MODP_2048)
        reblinded = pow(blinded, int.from_bytes(second, "big"), MODP_2048)
        lines.append(" ".join([element.hex(), first.hex(), second.hex(), blinded.to_bytes(256, "big").hex(), reblinded.to_bytes(256, "big").hex()]))
    write(out, "psi_reference.txt", ["Private set intersection blinding from Python's big integers, written by scripts/crypto-vectors/convert.py.", "element first_key second_key psi_blind(element, first_key) psi_reblind(that, second_key)."], lines)


def main():
    if len(sys.argv) != 3:
        sys.exit(USAGE)
    source, out = sys.argv[1], sys.argv[2]
    ed25519(source, out)
    aes_cbc(source, out)
    mlkem(source, out)
    sha3(out)
    hashes(out)
    psi(out)


if __name__ == "__main__":
    main()
