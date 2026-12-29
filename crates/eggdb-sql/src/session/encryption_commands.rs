use super::{QueryResult, Session};
use crate::encryption_commands::{
    self, DatabaseKey, EncryptionCommand, EnteredFile, FileEncryption,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::key_ring::KeyRing;
use crate::key_vault;
use crate::lexer::{TokenKind, tokenize_in};
use crate::store::StoreEncryption;
use std::collections::BTreeSet;

pub(crate) const CLIENT_SECRETS: u8 = 1;

fn mentions_encryption(text: &str) -> bool {
    const WORD: &[u8] = b"encrypt";
    text.as_bytes()
        .windows(WORD.len())
        .any(|window| window.eq_ignore_ascii_case(WORD))
}

fn no_file() -> SqlError {
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "this database has no file of its own that can be encrypted",
    )
}

fn without_master_key() -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        "Can't find master key from keyring, please check in the server log if a keyring is loaded and initialized successfully.",
    )
    .with_hint("Start the server with --key-store <file>, where it keeps the key of the encrypted file.")
    .with_vendor_code(3185)
}

fn without_database_key() -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        "Cannot find the database encryption key for the current database.",
    )
    .with_hint("Make one with CREATE DATABASE ENCRYPTION KEY.")
    .with_sqlserver_code(33107)
}

impl Session<'_> {
    fn file_encryption(&self) -> FileEncryption {
        self.store
            .erased_encryption()
            .map_or(FileEncryption::default(), |encryption| FileEncryption {
                encrypted: encryption.is_encrypted(),
                has_key_store: encryption.has_key_store(),
            })
    }

    /// Lets the statement `text` see how its file is encrypted, when it speaks of encryption, and
    /// encrypts the file first when a MySQL statement asks for `ENCRYPTION='Y'`.
    pub(super) fn enter_file_encryption(&mut self, text: &str) -> SqlResult<Option<EnteredFile>> {
        if !mentions_encryption(text) {
            return Ok(None);
        }
        if self.mysql() && self.asks_for_encryption(text) && !self.file_encryption().encrypted {
            if !self.file_encryption().has_key_store {
                return Err(without_master_key());
            }
            self.superuser_only("encrypt the database's file")?;
            self.on_file(|encryption| encryption.encrypt())?;
        }
        Ok(Some(encryption_commands::enter(self.file_encryption())))
    }

    /// Lets the functions of the next statement use the database's named keys, read again when they
    /// changed. A process in which no database has any looks once per session.
    pub(super) fn enter_key_ring(&mut self) -> SqlResult<Option<crate::key_ring::EnteredRing>> {
        Ok(self.usable_keys()?.map(crate::key_ring::enter))
    }

    pub(super) fn usable_keys(&mut self) -> SqlResult<Option<crate::key_ring::Entered>> {
        if self.key_ring.is_none() || crate::key_ring::is_used() {
            let known = self.key_ring.take();
            let ring = self.with_block_reader(|reader| KeyRing::current(reader, known.as_ref()))?;
            self.key_ring = Some(ring);
        }
        let Some(ring) = self.key_ring.as_ref().map(std::sync::Arc::clone) else {
            return Ok(None);
        };
        let held = match self.settings.checked_role.clone() {
            None => None,
            Some(role) if ring.change == 0 => Some(BTreeSet::from([role])),
            Some(role) => {
                Some(self.with_block_reader(|reader| crate::roles::role_closure(reader, &role))?)
            }
        };
        Ok(Some(crate::key_ring::Entered {
            ring,
            held: held.map(std::sync::Arc::new),
            open_keys: std::sync::Arc::clone(&self.open_keys),
        }))
    }

    fn asks_for_encryption(&self, text: &str) -> bool {
        let Ok(tokens) = tokenize_in(text, self.dialect) else {
            return false;
        };
        let defines = tokens.first().is_some_and(|token| {
            matches!(&token.kind, TokenKind::Word(word) if word.eq_ignore_ascii_case("create") || word.eq_ignore_ascii_case("alter"))
        });
        defines
            && tokens.iter().enumerate().any(|(at, token)| {
                let names_it = matches!(&token.kind, TokenKind::Word(word) if word.eq_ignore_ascii_case("encryption"));
                let after = match tokens.get(at + 1).map(|token| &token.kind) {
                    Some(TokenKind::Operator("=")) => tokens.get(at + 2),
                    _ => tokens.get(at + 1),
                };
                names_it
                    && after.is_some_and(|token| {
                        matches!(&token.kind, TokenKind::String(value) if value.eq_ignore_ascii_case("y"))
                    })
            })
    }

    pub(super) fn superuser_only(&self, what: &str) -> SqlResult<()> {
        if self.settings.checked_role.is_some() || !self.settings.is_superuser() {
            return Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied: only a superuser may {what}"),
            )
            .with_sqlserver_code(15247));
        }
        Ok(())
    }

    fn on_file(
        &mut self,
        run: impl FnOnce(&dyn StoreEncryption) -> SqlResult<()>,
    ) -> SqlResult<()> {
        if self.in_block() {
            return Err(SqlError::new(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "the encryption of the database's file cannot change inside a transaction block",
            ));
        }
        self.writer_snapshot = None;
        run(self.store.erased_encryption().ok_or_else(no_file)?)
    }

    pub(super) fn run_encryption_command(
        &mut self,
        command: &EncryptionCommand,
    ) -> SqlResult<QueryResult> {
        self.superuser_only("change the database's keys and encryption")?;
        match command {
            EncryptionCommand::CreateKeyStore { password } => {
                self.with_block_writer(|writer| key_vault::create(writer, password))?;
            }
            EncryptionCommand::OpenKeyStore { password } => {
                self.with_block_reader(|reader| key_vault::open(reader, password))?;
            }
            EncryptionCommand::CloseKeyStore { password } => {
                self.with_block_reader(|reader| key_vault::close(reader, password.as_deref()))?;
            }
            EncryptionCommand::SetOpensByItself { password, wanted } => {
                self.with_block_writer(|writer| {
                    key_vault::set_opens_by_itself(writer, password.as_deref(), *wanted)
                })?;
            }
            EncryptionCommand::ChangeKeyStorePassword { old, new } => {
                self.with_block_writer(|writer| key_vault::change_password(writer, old, new))?;
            }
            EncryptionCommand::RenewKey { password } => {
                self.with_block_writer(|writer| {
                    key_vault::renew_root(writer, password.as_deref())
                })?;
                let file = self.file_encryption();
                if file.encrypted && file.has_key_store && !self.in_block() {
                    self.on_file(|encryption| encryption.rotate_key())?;
                }
            }
            EncryptionCommand::PutSecret {
                client,
                secret,
                replaces,
            } => {
                self.with_block_writer(|writer| {
                    let known = key_vault::secret(&*writer, CLIENT_SECRETS, client)?.is_some();
                    if known != *replaces {
                        let (state, words) = match known {
                            true => (
                                SqlState::DUPLICATE_OBJECT,
                                "already has a secret in the key store",
                            ),
                            false => (SqlState::UNDEFINED_OBJECT, "has no secret in the key store"),
                        };
                        return Err(SqlError::new(state, format!("client \"{client}\" {words}")));
                    }
                    key_vault::put_secret(writer, CLIENT_SECRETS, client, secret.as_bytes())
                })?;
            }
            EncryptionCommand::DeleteSecret { client } => {
                let mut known = false;
                self.with_block_writer(|writer| {
                    known = key_vault::forget_secret(writer, CLIENT_SECRETS, client)?;
                    Ok(())
                })?;
                if !known {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("client \"{client}\" has no secret in the key store"),
                    ));
                }
            }
            EncryptionCommand::EncryptFile => self.on_file(|encryption| encryption.encrypt())?,
            EncryptionCommand::DecryptFile => self.on_file(|encryption| encryption.decrypt())?,
            EncryptionCommand::RenewFile => {
                self.on_file(|encryption| match encryption.is_encrypted() {
                    true => encryption.renew_pages(),
                    false => Err(SqlError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "the database's file is not encrypted",
                    )
                    .with_oracle_code(28435)),
                })?
            }
            EncryptionCommand::RotateMasterKey => {
                if !self.file_encryption().encrypted {
                    return Err(without_master_key());
                }
                self.on_file(|encryption| encryption.rotate_key())?;
            }
            EncryptionCommand::ReloadKeyring | EncryptionCommand::ContinueDatabaseEncryption => {}
            EncryptionCommand::CreateDatabaseKey {
                algorithm,
                protector,
            } => {
                let now = crate::datetime::system_now();
                self.with_block_writer(|writer| {
                    if encryption_commands::database_key(&*writer)?.is_some() {
                        return Err(SqlError::new(
                            SqlState::DUPLICATE_OBJECT,
                            "A database encryption key already exists for this database.",
                        )
                        .with_sqlserver_code(33103));
                    }
                    let key = DatabaseKey {
                        algorithm: algorithm.clone(),
                        protector: protector.clone(),
                        created: now,
                        regenerated: now,
                    };
                    encryption_commands::put_database_key(writer, &key)
                })?;
            }
            EncryptionCommand::RegenerateDatabaseKey { algorithm } => {
                let now = crate::datetime::system_now();
                self.change_database_key(|key| {
                    key.algorithm.clone_from(algorithm);
                    key.regenerated = now;
                })?;
                if self.file_encryption().encrypted {
                    self.on_file(|encryption| encryption.renew_pages())?;
                }
            }
            EncryptionCommand::ProtectDatabaseKey(protector) => {
                self.change_database_key(|key| key.protector.clone_from(protector))?;
                if self.file_encryption().encrypted {
                    self.on_file(|encryption| encryption.rotate_key())?;
                }
            }
            EncryptionCommand::DropDatabaseKey => {
                if self.file_encryption().encrypted {
                    return Err(SqlError::new(
                        SqlState::OBJECT_IN_USE,
                        "The database encryption key cannot be dropped because it is currently in use. Database encryption needs to be turned off to be able to drop the database encryption key.",
                    )
                    .with_sqlserver_code(33105));
                }
                self.change_database_key(|_| ())?;
                self.with_block_writer(|writer| encryption_commands::drop_database_key(writer))?;
            }
            EncryptionCommand::SetDatabaseEncryption(true) => {
                self.change_database_key(|_| ())?;
                self.on_file(|encryption| encryption.encrypt())?;
            }
            EncryptionCommand::SetDatabaseEncryption(false) => {
                if self.file_encryption().encrypted {
                    self.on_file(|encryption| encryption.decrypt())?;
                }
            }
        }
        Ok(QueryResult::command(command.tag()))
    }

    fn change_database_key(&mut self, change: impl FnOnce(&mut DatabaseKey)) -> SqlResult<()> {
        self.with_block_writer(|writer| {
            let mut key =
                encryption_commands::database_key(&*writer)?.ok_or_else(without_database_key)?;
            change(&mut key);
            encryption_commands::put_database_key(writer, &key)
        })
    }
}
