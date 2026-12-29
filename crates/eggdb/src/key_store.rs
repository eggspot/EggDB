//! Where a database's key is kept outside its file, and how the key is changed there without a
//! moment in which a crash leaves the file and its key apart.

use crate::error::{Error, ErrorKind, Result};
use crate::options::{EncryptionKey, Options};
use eggdb_platform::DatabaseFile;
use eggdb_storage::PageFile;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const NEXT_SUFFIX: &str = ".next";

/// The place a database's key is kept in: a [`KeyFile`], or a program's own.
///
/// A key is changed in three steps: the new key is staged beside the one in use, the database's
/// file is changed to open with it, and the staged key is adopted. A crash between any two of them
/// leaves one of the two keys opening the file, and the next open finds which.
pub trait KeyStore: Send + Sync {
    /// The key in use, or `None` when none was kept yet.
    ///
    /// # Errors
    /// When the place cannot be read or holds no key.
    fn key(&self) -> io::Result<Option<[u8; 32]>>;

    /// The key staged and not adopted, if there is one.
    ///
    /// # Errors
    /// When the place cannot be read or holds no key.
    fn staged_key(&self) -> io::Result<Option<[u8; 32]>>;

    /// Keeps `key` beside the one in use, durably.
    ///
    /// # Errors
    /// When the place cannot be written.
    fn stage(&self, key: &[u8; 32]) -> io::Result<()>;

    /// Makes the staged key the one in use.
    ///
    /// # Errors
    /// When the place cannot be written.
    fn adopt(&self) -> io::Result<()>;
}

/// A key kept in a file of 64 hexadecimal digits that only its owner may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFile {
    path: PathBuf,
}

impl KeyFile {
    /// The key file at `path`, which need not exist until a key is kept in it.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn next(&self) -> PathBuf {
        let mut path = self.path.clone().into_os_string();
        path.push(NEXT_SUFFIX);
        PathBuf::from(path)
    }
}

fn failed(what: &str, path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot {what} the key file {}: {error}", path.display()),
    )
}

pub(crate) fn store_failure(error: io::Error) -> Error {
    let kind = match error.kind() {
        io::ErrorKind::InvalidData => ErrorKind::InvalidOption,
        io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
        _ => ErrorKind::Io,
    };
    Error::new(kind, error.to_string())
}

fn key_in(path: &Path) -> io::Result<Option<[u8; 32]>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed("read", path, &error)),
    };
    let digits = text.trim().as_bytes();
    let mut key = [0u8; 32];
    let nibble = |digit: u8| char::from(digit).to_digit(16).map(|value| value as u8);
    let (pairs, odd) = digits.as_chunks::<2>();
    let whole = pairs.len() == key.len()
        && odd.is_empty()
        && pairs.iter().zip(&mut key).all(|(&[high, low], byte)| {
            match (nibble(high), nibble(low)) {
                (Some(high), Some(low)) => {
                    *byte = high << 4 | low;
                    true
                }
                _ => false,
            }
        });
    whole.then_some(Some(key)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the key file {} must hold 64 hexadecimal digits (32 bytes)",
                path.display()
            ),
        )
    })
}

/// Writes `text` to the new file `path` that only its owner may read, and syncs it.
///
/// # Errors
/// What the system says.
pub fn write_private_file(path: &Path, text: &str) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Renames `from` to `to` and syncs their directory.
///
/// # Errors
/// What the system says.
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)?;
    #[cfg(unix)]
    {
        let directory = to
            .parent()
            .filter(|directory| !directory.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

impl KeyStore for KeyFile {
    fn key(&self) -> io::Result<Option<[u8; 32]>> {
        key_in(&self.path)
    }

    fn staged_key(&self) -> io::Result<Option<[u8; 32]>> {
        key_in(&self.next())
    }

    fn stage(&self, key: &[u8; 32]) -> io::Result<()> {
        let mut text = String::with_capacity(65);
        for byte in key {
            text.push_str(&format!("{byte:02x}"));
        }
        text.push('\n');
        let next = self.next();
        write_private_file(&next, &text).map_err(|error| failed("write", &next, &error))
    }

    fn adopt(&self) -> io::Result<()> {
        replace_file(&self.next(), &self.path)
            .map_err(|error| failed("replace", &self.path, &error))
    }
}

#[derive(Clone, Default)]
pub(crate) struct KeyStoreChoice(Option<Arc<dyn KeyStore>>);

impl KeyStoreChoice {
    pub(crate) fn of(store: Arc<dyn KeyStore>) -> Self {
        Self(Some(store))
    }

    pub(crate) fn store(&self) -> Option<&Arc<dyn KeyStore>> {
        self.0.as_ref()
    }
}

impl PartialEq for KeyStoreChoice {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(mine), Some(theirs)) => Arc::ptr_eq(mine, theirs),
            _ => false,
        }
    }
}

impl Eq for KeyStoreChoice {}

impl std::fmt::Debug for KeyStoreChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "KeyStore" } else { "None" })
    }
}

/// `options` with the key that opens `file`, found in its key store when it has one: the staged key
/// when a change of the key was cut short after the file took it, and else the key in use.
pub(crate) fn with_stored_key(options: &Options, file: &PageFile<DatabaseFile>) -> Result<Options> {
    let mut found = options.clone();
    let Some(store) = options.key_store.store() else {
        return Ok(found);
    };
    if file.is_encrypted() {
        let opens = |key: &[u8; 32]| file.opens_with(key);
        if options
            .encryption_key
            .as_ref()
            .is_some_and(|key| opens(&key.0))
        {
            return Ok(found);
        }
        if let Some(staged) = store.staged_key().map_err(store_failure)?.filter(opens) {
            if !options.read_only {
                store.adopt().map_err(store_failure)?;
            }
            found.encryption_key = Some(EncryptionKey(staged));
        } else if found.encryption_key.is_none() {
            found.encryption_key = store.key().map_err(store_failure)?.map(EncryptionKey);
        }
    } else if file.superblock().catalog_root == 0 && found.encryption_key.is_none() {
        found.encryption_key = store.key().map_err(store_failure)?.map(EncryptionKey);
    }
    Ok(found)
}

pub(crate) fn random_key() -> Result<[u8; 32]> {
    let mut key = [0u8; 32];
    eggdb_platform::secure_random::fill(&mut key).map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!("the system gives no random bytes for a key: {error}"),
        )
    })?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    fn fresh(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("eggdb-key-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn options(directory: &Path) -> Options {
        Options::new().key_store(Arc::new(KeyFile::new(directory.join("db.key"))))
    }

    #[test]
    fn a_database_turns_its_encryption_on_and_changes_its_key_in_the_key_file() {
        let directory = fresh("turns-on");
        let path = directory.join("shop.eggdb");
        let db = Database::open_with(&path, options(&directory)).unwrap();
        db.put("card", "4111").unwrap();
        assert!(!db.is_encrypted());
        db.turn_encryption_on().unwrap();
        let first = std::fs::read_to_string(directory.join("db.key")).unwrap();
        db.rotate_key().unwrap();
        let second = std::fs::read_to_string(directory.join("db.key")).unwrap();
        assert_ne!(first, second);
        assert!(!directory.join("db.key.next").exists());
        drop(db);
        assert!(Database::open(&path).is_err());
        let db = Database::open_with(&path, options(&directory)).unwrap();
        assert_eq!(db.get("card").unwrap(), Some(b"4111".to_vec()));
        drop(db);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_key_change_cut_short_leaves_a_key_that_opens_the_file() {
        let directory = fresh("cut-short");
        let path = directory.join("shop.eggdb");
        let store = KeyFile::new(directory.join("db.key"));
        let db = Database::open_with(&path, options(&directory)).unwrap();
        db.put("card", "4111").unwrap();
        db.turn_encryption_on().unwrap();
        store.stage(&[5; 32]).unwrap();
        drop(db);
        let db = Database::open_with(&path, options(&directory)).unwrap();
        assert!(directory.join("db.key.next").exists());
        db.change_key([5; 32]).unwrap();
        drop(db);
        let db = Database::open_with(&path, options(&directory)).unwrap();
        assert_eq!(db.get("card").unwrap(), Some(b"4111".to_vec()));
        assert_eq!(store.key().unwrap(), Some([5; 32]));
        assert!(!directory.join("db.key.next").exists());
        drop(db);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_damaged_key_file_is_an_error_and_a_missing_one_is_none() {
        let directory = fresh("damaged");
        let store = KeyFile::new(directory.join("db.key"));
        assert_eq!(store.key().unwrap(), None);
        std::fs::write(directory.join("db.key"), "not a key").unwrap();
        assert_eq!(store.key().unwrap_err().kind(), io::ErrorKind::InvalidData);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
