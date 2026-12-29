use crate::error::StorageError;
use crate::format::{FileId, PAGE_TAG_BYTES, PageHeader, WRAPPED_PAGE_KEY_BYTES};
use eggdb_crypto::{
    Aes, AesGcm, Hmac, Sha256, constant_time_eq, hkdf_expand, hkdf_extract, hmac_sha256,
};
use std::fmt;

/// The length of the key a database is encrypted with.
pub const PAGE_KEY_BYTES: usize = 32;
/// The length of the value that tells a file's key from others, kept in the superblock.
pub const PAGE_KEY_CHECK_BYTES: usize = 16;
const BLOCK: usize = 16;
const NONCE_BYTES: usize = 12;
const WRAPPED_END: usize = NONCE_BYTES + PAGE_KEY_BYTES + PAGE_TAG_BYTES;

/// The key a user opens an encrypted file with. A file with sealed pages is encrypted with a key
/// of its own, drawn when the file is made and kept in it encrypted with this one, so changing
/// the user's key rewrites the header only, and no two files share a page key.
#[derive(Clone, PartialEq, Eq)]
pub struct PageKey([u8; PAGE_KEY_BYTES]);

impl fmt::Debug for PageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PageKey(..)")
    }
}

impl PageKey {
    /// The key in `bytes`, which must be [`PAGE_KEY_BYTES`] long.
    pub fn new(bytes: &[u8]) -> Result<Self, StorageError> {
        bytes
            .try_into()
            .map(Self)
            .map_err(|_| StorageError::WrongKey)
    }

    /// A new key from the operating system's randomness.
    pub fn random() -> Result<Self, StorageError> {
        let mut bytes = [0u8; PAGE_KEY_BYTES];
        fill_random(&mut bytes)?;
        Ok(Self(bytes))
    }

    /// The cipher of pages encrypted with this key itself.
    pub fn cipher(&self) -> Result<PageCipher, StorageError> {
        PageCipher::new(&self.0)
    }

    fn wrapping_cipher(&self) -> Result<AesGcm, StorageError> {
        let pseudorandom = hkdf_extract::<Sha256>(b"EggDB page encryption", &self.0);
        let mut wrapping = [0u8; PAGE_KEY_BYTES];
        hkdf_expand::<Sha256>(
            &pseudorandom,
            b"AES-256-GCM page key wrapping",
            &mut wrapping,
        )
        .map_err(|_| StorageError::WrongKey)?;
        AesGcm::new(&wrapping).map_err(|_| StorageError::WrongKey)
    }

    /// `page_key` encrypted with this key for the file `file_id`, as its superblock keeps it.
    pub fn wrap(
        &self,
        page_key: &Self,
        file_id: FileId,
    ) -> Result<[u8; WRAPPED_PAGE_KEY_BYTES], StorageError> {
        let mut nonce = [0u8; NONCE_BYTES];
        fill_random(&mut nonce)?;
        let mut sealed = page_key.0;
        let tag = self
            .wrapping_cipher()?
            .seal_in_place(&nonce, &file_id.0, &mut sealed);
        let mut wrapped = [0u8; WRAPPED_PAGE_KEY_BYTES];
        wrapped[..NONCE_BYTES].copy_from_slice(&nonce);
        wrapped[NONCE_BYTES..NONCE_BYTES + PAGE_KEY_BYTES].copy_from_slice(&sealed);
        wrapped[NONCE_BYTES + PAGE_KEY_BYTES..WRAPPED_END].copy_from_slice(&tag);
        Ok(wrapped)
    }

    /// The page key [`PageKey::wrap`] wrapped for the file `file_id`; fails with
    /// [`StorageError::WrongKey`] when this is not the key it was wrapped with.
    pub fn unwrap(
        &self,
        wrapped: &[u8; WRAPPED_PAGE_KEY_BYTES],
        file_id: FileId,
    ) -> Result<Self, StorageError> {
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&wrapped[..NONCE_BYTES]);
        let mut key = [0u8; PAGE_KEY_BYTES];
        key.copy_from_slice(&wrapped[NONCE_BYTES..NONCE_BYTES + PAGE_KEY_BYTES]);
        let mut tag = [0u8; PAGE_TAG_BYTES];
        tag.copy_from_slice(&wrapped[NONCE_BYTES + PAGE_KEY_BYTES..WRAPPED_END]);
        self.wrapping_cipher()?
            .open_in_place(&nonce, &file_id.0, &mut key, &tag)
            .map_err(|_| StorageError::WrongKey)?;
        Ok(Self(key))
    }
}

fn fill_random(bytes: &mut [u8]) -> Result<(), StorageError> {
    eggdb_platform::secure_random::fill(bytes)
        .map_err(|_| StorageError::Io(eggdb_platform::Error::new(eggdb_platform::ErrorKind::Other)))
}

/// Encrypts and decrypts page bodies with AES-256 in counter mode (NIST SP 800-38A), keyed by
/// HKDF-SHA256 (RFC 5869) from the database key. Each counter block is the page's LSN and its
/// page number with the block index, so no two committed page images share a keystream.
#[derive(Clone)]
pub struct PageCipher {
    aes: Aes,
    tag_key: [u8; 32],
    key_check: [u8; PAGE_KEY_CHECK_BYTES],
}

impl fmt::Debug for PageCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageCipher").finish_non_exhaustive()
    }
}

impl PageCipher {
    /// The cipher of the database key `key`, [`PAGE_KEY_BYTES`] long.
    pub fn new(key: &[u8]) -> Result<Self, StorageError> {
        if key.len() != PAGE_KEY_BYTES {
            return Err(StorageError::WrongKey);
        }
        let pseudorandom = hkdf_extract::<Sha256>(b"EggDB page encryption", key);
        let mut page_key = [0u8; 32];
        hkdf_expand::<Sha256>(&pseudorandom, b"AES-256-CTR page key", &mut page_key)
            .map_err(|_| StorageError::WrongKey)?;
        let aes = Aes::new(&page_key).map_err(|_| StorageError::WrongKey)?;
        let mut tag_key = [0u8; 32];
        hkdf_expand::<Sha256>(&pseudorandom, b"HMAC-SHA-256 page tag key", &mut tag_key)
            .map_err(|_| StorageError::WrongKey)?;
        let mut key_check = [0u8; PAGE_KEY_CHECK_BYTES];
        key_check.copy_from_slice(
            &hmac_sha256(&pseudorandom, b"EggDB page key check")[..PAGE_KEY_CHECK_BYTES],
        );
        Ok(Self {
            aes,
            tag_key,
            key_check,
        })
    }

    /// The tag of an encrypted page: HMAC-SHA-256, cut to [`PAGE_TAG_BYTES`], over the page's
    /// number, its header and its encrypted contents. It ties the contents to their place in the
    /// file and to the commit that wrote them, so a changed, moved or forged page is found
    /// before it is decrypted.
    pub fn tag(&self, page_id: u64, header: &PageHeader, contents: &[u8]) -> [u8; PAGE_TAG_BYTES] {
        let mut mac = Hmac::<Sha256>::new(&self.tag_key);
        mac.update(&page_id.to_le_bytes());
        mac.update(&[header.page_type.to_byte(), header.layout]);
        mac.update(&header.flags.to_le_bytes());
        mac.update(&header.lsn.to_le_bytes());
        mac.update(contents);
        let mut tag = [0u8; PAGE_TAG_BYTES];
        tag.copy_from_slice(&mac.finish()[..PAGE_TAG_BYTES]);
        tag
    }

    /// Whether `tag` is the page's, compared in constant time.
    pub fn is_authentic(
        &self,
        page_id: u64,
        header: &PageHeader,
        contents: &[u8],
        tag: &[u8],
    ) -> bool {
        constant_time_eq(&self.tag(page_id, header, contents), tag)
    }

    /// The value the superblock keeps to tell this key from others.
    pub fn key_check(&self) -> [u8; PAGE_KEY_CHECK_BYTES] {
        self.key_check
    }

    /// Whether this is the key whose check value is `stored`.
    pub fn matches(&self, stored: &[u8; PAGE_KEY_CHECK_BYTES]) -> bool {
        constant_time_eq(&self.key_check, stored)
    }

    /// XORs `body` with the keystream of page `page_id` at `lsn`; the same call decrypts.
    pub fn apply(&self, body: &mut [u8], page_id: u64, lsn: u64) {
        let mut counter = [[0u8; BLOCK]; 64];
        let mut index = 0u64;
        for chunk in body.chunks_mut(BLOCK * counter.len()) {
            let blocks = chunk.len().div_ceil(BLOCK);
            for block in counter.iter_mut().take(blocks) {
                block[..8].copy_from_slice(&lsn.to_be_bytes());
                block[8..].copy_from_slice(&((page_id << 16) | (index & 0xffff)).to_be_bytes());
                index += 1;
            }
            self.aes.encrypt_blocks(&mut counter[..blocks]);
            for (byte, key) in chunk.iter_mut().zip(counter.as_flattened()) {
                *byte ^= key;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::PageType;

    #[test]
    fn a_page_key_opens_only_with_the_key_and_the_file_it_was_wrapped_for() {
        let (user, other) = (PageKey([5; 32]), PageKey([6; 32]));
        let page_key = PageKey::random().unwrap();
        let file = FileId([1; 16]);
        let wrapped = user.wrap(&page_key, file).unwrap();
        assert!(user.unwrap(&wrapped, file).unwrap() == page_key);
        assert!(other.unwrap(&wrapped, file).is_err());
        assert!(user.unwrap(&wrapped, FileId([2; 16])).is_err());
        assert_ne!(wrapped, user.wrap(&page_key, file).unwrap());
        assert_eq!(format!("{user:?}"), "PageKey(..)");
    }

    #[test]
    fn a_tag_covers_the_contents_the_header_and_the_place() {
        let cipher = PageCipher::new(&[7; 32]).unwrap();
        let header = PageHeader {
            page_type: PageType::BTreeLeaf,
            layout: 1,
            flags: crate::format::PAGE_ENCRYPTED,
            lsn: 4096,
        };
        let contents = [3u8; 100];
        let tag = cipher.tag(9, &header, &contents);
        assert!(cipher.is_authentic(9, &header, &contents, &tag));
        assert!(!cipher.is_authentic(10, &header, &contents, &tag));
        let later = PageHeader {
            lsn: 8192,
            ..header
        };
        assert!(!cipher.is_authentic(9, &later, &contents, &tag));
        let mut changed = contents;
        changed[99] ^= 1;
        assert!(!cipher.is_authentic(9, &header, &changed, &tag));
        assert!(!cipher.is_authentic(9, &header, &contents, &tag[..15]));
    }

    #[test]
    fn a_body_round_trips_and_every_input_changes_the_keystream() {
        let cipher = PageCipher::new(&[7; 32]).unwrap();
        let plain: Vec<u8> = (0..4080u32).map(|value| value as u8).collect();
        let mut body = plain.clone();
        cipher.apply(&mut body, 5, 4096);
        assert_ne!(body, plain);
        let mut other_page = plain.clone();
        cipher.apply(&mut other_page, 6, 4096);
        let mut other_lsn = plain.clone();
        cipher.apply(&mut other_lsn, 5, 8192);
        assert_ne!(body, other_page);
        assert_ne!(body, other_lsn);
        let blocks: Vec<&[u8]> = body.chunks(16).collect();
        let distinct: std::collections::HashSet<Vec<u8>> = body
            .chunks(16)
            .zip(plain.chunks(16))
            .map(|(cipher, plain)| cipher.iter().zip(plain).map(|(a, b)| a ^ b).collect())
            .collect();
        assert_eq!(distinct.len(), blocks.len());
        cipher.apply(&mut body, 5, 4096);
        assert_eq!(body, plain);
    }

    #[test]
    fn keys_are_told_apart_by_their_check_values() {
        let first = PageCipher::new(&[1; 32]).unwrap();
        let second = PageCipher::new(&[2; 32]).unwrap();
        assert!(first.matches(&first.key_check()));
        assert!(!first.matches(&second.key_check()));
        assert!(PageCipher::new(&[1; 16]).is_err());
    }

    #[test]
    fn the_keystream_is_aes_256_ctr_under_the_derived_key() {
        let key = [9u8; 32];
        let cipher = PageCipher::new(&key).unwrap();
        let pseudorandom = hkdf_extract::<Sha256>(b"EggDB page encryption", &key);
        let mut page_key = [0u8; 32];
        hkdf_expand::<Sha256>(&pseudorandom, b"AES-256-CTR page key", &mut page_key).unwrap();
        let mut expected = [0u8; 16];
        expected[..8].copy_from_slice(&77u64.to_be_bytes());
        expected[8..].copy_from_slice(&((3u64 << 16) | 1).to_be_bytes());
        Aes::new(&page_key).unwrap().encrypt_block(&mut expected);
        let mut body = [0u8; 32];
        cipher.apply(&mut body, 3, 77);
        assert_eq!(&body[16..], &expected);
    }
}
