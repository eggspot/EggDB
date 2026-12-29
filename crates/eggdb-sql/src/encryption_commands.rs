//! The statements that encrypt a database's file and keep its keys, as each product writes them:
//! Oracle's `ADMINISTER KEY MANAGEMENT` and tablespace encryption, SQL Server's database encryption
//! key, and MySQL's `ALTER INSTANCE`. They are one file and one key store underneath.

use crate::encoding::NAMESPACE;
use crate::error::SqlResult;
use crate::store::{KeyValueRead, KeyValueWrite};
use std::cell::Cell;

const DATABASE_KEY: u8 = 4;
const RECORD_VERSION: u8 = 1;

/// What protects SQL Server's database encryption key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyProtector {
    pub(crate) asymmetric_key: bool,
    pub(crate) name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EncryptionCommand {
    CreateKeyStore {
        password: String,
    },
    OpenKeyStore {
        password: String,
    },
    CloseKeyStore {
        password: Option<String>,
    },
    SetOpensByItself {
        password: Option<String>,
        wanted: bool,
    },
    ChangeKeyStorePassword {
        old: String,
        new: String,
    },
    RenewKey {
        password: Option<String>,
    },
    PutSecret {
        client: String,
        secret: String,
        replaces: bool,
    },
    DeleteSecret {
        client: String,
    },
    EncryptFile,
    DecryptFile,
    RenewFile,
    RotateMasterKey,
    ReloadKeyring,
    CreateDatabaseKey {
        algorithm: String,
        protector: KeyProtector,
    },
    RegenerateDatabaseKey {
        algorithm: String,
    },
    ProtectDatabaseKey(KeyProtector),
    DropDatabaseKey,
    SetDatabaseEncryption(bool),
    ContinueDatabaseEncryption,
}

impl EncryptionCommand {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::EncryptFile | Self::DecryptFile | Self::RenewFile => "ALTER TABLESPACE",
            Self::RotateMasterKey | Self::ReloadKeyring => "ALTER INSTANCE",
            Self::CreateDatabaseKey { .. } => "CREATE DATABASE ENCRYPTION KEY",
            Self::RegenerateDatabaseKey { .. } | Self::ProtectDatabaseKey(_) => {
                "ALTER DATABASE ENCRYPTION KEY"
            }
            Self::DropDatabaseKey => "DROP DATABASE ENCRYPTION KEY",
            Self::SetDatabaseEncryption(_) | Self::ContinueDatabaseEncryption => "ALTER DATABASE",
            _ => "ADMINISTER KEY MANAGEMENT",
        }
    }
}

/// SQL Server's database encryption key, as its catalog shows it. The key that encrypts the file
/// is the engine's own; this records the statement that asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DatabaseKey {
    pub(crate) algorithm: String,
    pub(crate) protector: KeyProtector,
    pub(crate) created: i64,
    pub(crate) regenerated: i64,
}

fn database_key_place() -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(crate::key_vault::KEY_VAULT_SPACE);
    key.push(DATABASE_KEY);
    key
}

pub(crate) fn database_key(reader: &dyn KeyValueRead) -> SqlResult<Option<DatabaseKey>> {
    let Some(bytes) = reader.get(&database_key_place())? else {
        return Ok(None);
    };
    let decoded = || {
        let (&[RECORD_VERSION, asymmetric], rest) = bytes.split_first_chunk::<2>()? else {
            return None;
        };
        let (created, rest) = rest.split_first_chunk::<8>()?;
        let (regenerated, rest) = rest.split_first_chunk::<8>()?;
        let (algorithm, name) = std::str::from_utf8(rest).ok()?.split_once('\0')?;
        Some(DatabaseKey {
            algorithm: algorithm.to_owned(),
            protector: KeyProtector {
                asymmetric_key: asymmetric != 0,
                name: name.to_owned(),
            },
            created: i64::from_be_bytes(*created),
            regenerated: i64::from_be_bytes(*regenerated),
        })
    };
    decoded()
        .map(Some)
        .ok_or_else(|| crate::encoding::corrupt("database encryption key"))
}

pub(crate) fn put_database_key(writer: &mut dyn KeyValueWrite, key: &DatabaseKey) -> SqlResult<()> {
    let mut out = vec![RECORD_VERSION, u8::from(key.protector.asymmetric_key)];
    out.extend_from_slice(&key.created.to_be_bytes());
    out.extend_from_slice(&key.regenerated.to_be_bytes());
    out.extend_from_slice(key.algorithm.as_bytes());
    out.push(0);
    out.extend_from_slice(key.protector.name.as_bytes());
    writer.put(&database_key_place(), &out)
}

pub(crate) fn drop_database_key(writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
    writer.delete(&database_key_place())
}

/// The encryption of the session's own file, for the catalogs that show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct FileEncryption {
    pub(crate) encrypted: bool,
    pub(crate) has_key_store: bool,
}

thread_local! {
    static CURRENT: Cell<FileEncryption> = const { Cell::new(FileEncryption { encrypted: false, has_key_store: false }) };
}

pub(crate) struct EnteredFile(FileEncryption);

impl Drop for EnteredFile {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}

pub(crate) fn enter(encryption: FileEncryption) -> EnteredFile {
    EnteredFile(CURRENT.replace(encryption))
}

pub(crate) fn current() -> FileEncryption {
    CURRENT.get()
}
