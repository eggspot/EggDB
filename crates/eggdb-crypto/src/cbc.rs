use crate::aes::{AES_BLOCK_BYTES, Aes};

/// Why a CBC message could not be sealed or opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CbcError {
    /// The key is not 16, 24 or 32 bytes.
    KeyLength,
    /// The data is not a whole number of blocks (or, when opening, is empty).
    NotWholeBlocks,
    /// The last block's PKCS#7 padding is wrong.
    BadPadding,
}

impl std::fmt::Display for CbcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::KeyLength => "an AES key is 16, 24 or 32 bytes",
            Self::NotWholeBlocks => "CBC data must be a whole number of 16-byte blocks",
            Self::BadPadding => "the padding is wrong",
        })
    }
}

impl std::error::Error for CbcError {}

fn whole_blocks(data: &[u8]) -> Result<(), CbcError> {
    if data.len() % AES_BLOCK_BYTES == 0 {
        Ok(())
    } else {
        Err(CbcError::NotWholeBlocks)
    }
}

fn xor_into(block: &mut [u8; AES_BLOCK_BYTES], other: &[u8; AES_BLOCK_BYTES]) {
    for (byte, mask) in block.iter_mut().zip(other) {
        *byte ^= mask;
    }
}

/// Encrypts `blocks` in place in cipher block chaining mode (NIST SP 800-38A) from `iv`.
pub fn cbc_encrypt(cipher: &Aes, iv: &[u8; AES_BLOCK_BYTES], blocks: &mut [u8]) -> Result<(), CbcError> {
    whole_blocks(blocks)?;
    let mut chained = *iv;
    for chunk in blocks.chunks_exact_mut(AES_BLOCK_BYTES) {
        let mut block = [0u8; AES_BLOCK_BYTES];
        block.copy_from_slice(chunk);
        xor_into(&mut block, &chained);
        cipher.encrypt_block(&mut block);
        chunk.copy_from_slice(&block);
        chained = block;
    }
    Ok(())
}

/// Decrypts `blocks` in place in cipher block chaining mode (NIST SP 800-38A) from `iv`.
pub fn cbc_decrypt(cipher: &Aes, iv: &[u8; AES_BLOCK_BYTES], blocks: &mut [u8]) -> Result<(), CbcError> {
    whole_blocks(blocks)?;
    let mut chained = *iv;
    for chunk in blocks.chunks_exact_mut(AES_BLOCK_BYTES) {
        let mut block = [0u8; AES_BLOCK_BYTES];
        block.copy_from_slice(chunk);
        let stored = block;
        cipher.decrypt_block(&mut block);
        xor_into(&mut block, &chained);
        chunk.copy_from_slice(&block);
        chained = stored;
    }
    Ok(())
}

/// `data` followed by PKCS#7 padding (RFC 5652, section 6.3) to a whole number of AES blocks:
/// always 1 to 16 bytes, each holding the padding's length.
pub fn pkcs7_padded(data: &[u8]) -> Vec<u8> {
    let pad = AES_BLOCK_BYTES - data.len() % AES_BLOCK_BYTES;
    let mut out = Vec::with_capacity(data.len() + pad);
    out.extend_from_slice(data);
    out.resize(data.len() + pad, pad as u8);
    out
}

/// The length of `data` without its PKCS#7 padding. The whole last block is checked the same way
/// whatever its contents, so the time taken does not tell how much of the padding was right.
pub fn pkcs7_unpadded_length(data: &[u8]) -> Result<usize, CbcError> {
    if data.is_empty() {
        return Err(CbcError::NotWholeBlocks);
    }
    whole_blocks(data)?;
    let last = &data[data.len() - AES_BLOCK_BYTES..];
    let pad = last[AES_BLOCK_BYTES - 1];
    let mut wrong = u8::from(pad == 0) | u8::from(usize::from(pad) > AES_BLOCK_BYTES);
    for (index, byte) in last.iter().enumerate() {
        let from_end = (AES_BLOCK_BYTES - index) as u8;
        wrong |= u8::from(from_end <= pad) & u8::from(*byte != pad);
    }
    if wrong == 0 {
        Ok(data.len() - usize::from(pad))
    } else {
        Err(CbcError::BadPadding)
    }
}

/// `plaintext` padded with PKCS#7 and encrypted with AES-CBC under `key` from `iv`.
pub fn aes_cbc_pkcs7_encrypt(key: &[u8], iv: &[u8; AES_BLOCK_BYTES], plaintext: &[u8]) -> Result<Vec<u8>, CbcError> {
    let cipher = Aes::new(key).map_err(|_| CbcError::KeyLength)?;
    let mut sealed = pkcs7_padded(plaintext);
    cbc_encrypt(&cipher, iv, &mut sealed)?;
    Ok(sealed)
}

/// The plaintext of `ciphertext`, decrypted with AES-CBC under `key` from `iv`, its PKCS#7
/// padding checked and removed.
pub fn aes_cbc_pkcs7_decrypt(key: &[u8], iv: &[u8; AES_BLOCK_BYTES], ciphertext: &[u8]) -> Result<Vec<u8>, CbcError> {
    let cipher = Aes::new(key).map_err(|_| CbcError::KeyLength)?;
    if ciphertext.is_empty() {
        return Err(CbcError::NotWholeBlocks);
    }
    let mut opened = ciphertext.to_vec();
    cbc_decrypt(&cipher, iv, &mut opened)?;
    let length = pkcs7_unpadded_length(&opened)?;
    opened.truncate(length);
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding_fills_to_the_next_block_and_comes_off_again() {
        for length in 0..40 {
            let data: Vec<u8> = (0..length as u8).collect();
            let padded = pkcs7_padded(&data);
            assert_eq!(padded.len() % AES_BLOCK_BYTES, 0);
            assert!(padded.len() > data.len());
            assert_eq!(pkcs7_unpadded_length(&padded), Ok(length));
        }
    }

    #[test]
    fn wrong_padding_is_refused() {
        let mut block = [3u8; AES_BLOCK_BYTES];
        assert_eq!(pkcs7_unpadded_length(&block), Ok(13));
        block[13] = 4;
        assert_eq!(pkcs7_unpadded_length(&block), Err(CbcError::BadPadding));
        assert_eq!(pkcs7_unpadded_length(&[0u8; AES_BLOCK_BYTES]), Err(CbcError::BadPadding));
        assert_eq!(pkcs7_unpadded_length(&[17u8; AES_BLOCK_BYTES]), Err(CbcError::BadPadding));
        assert_eq!(pkcs7_unpadded_length(&[]), Err(CbcError::NotWholeBlocks));
        assert_eq!(pkcs7_unpadded_length(&[1u8; 15]), Err(CbcError::NotWholeBlocks));
    }

    #[test]
    fn sp_800_38a_cbc_aes128_example_encrypts_and_decrypts() {
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv: [u8; AES_BLOCK_BYTES] = hex("000102030405060708090a0b0c0d0e0f").try_into().unwrap();
        let plain = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let expected = hex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2");
        let cipher = Aes::new(&key).unwrap();
        let mut data = plain.clone();
        cbc_encrypt(&cipher, &iv, &mut data).unwrap();
        assert_eq!(data, expected);
        cbc_decrypt(&cipher, &iv, &mut data).unwrap();
        assert_eq!(data, plain);
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect()
    }
}
