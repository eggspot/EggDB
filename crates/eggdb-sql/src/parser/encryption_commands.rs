use super::Parser;
use crate::encryption_commands::{EncryptionCommand, KeyProtector};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;

const DATABASE_KEY_ALGORITHMS: [&str; 4] = ["aes_128", "aes_192", "aes_256", "triple_des_3key"];

impl Parser<'_> {
    /// One of the statements that encrypt the database's file or keep its keys, when the parser is
    /// at one.
    pub(super) fn encryption_command(&mut self) -> SqlResult<Option<EncryptionCommand>> {
        if self.is_word("administer")
            && self.is_word_at(1, "key")
            && self.is_word_at(2, "management")
        {
            self.at += 3;
            return self.key_management().map(Some);
        }
        if self.oracle()
            && self.is_word("alter")
            && self.is_word_at(1, "tablespace")
            && self.is_word_at(3, "encryption")
        {
            self.at += 4;
            return self.tablespace_encryption().map(Some);
        }
        if self.mysql() && self.is_word("alter") && self.is_word_at(1, "instance") {
            return self.instance_keys();
        }
        if !self.sqlserver() {
            return Ok(None);
        }
        let database_key = self.is_word_at(1, "database")
            && self.is_word_at(2, "encryption")
            && self.is_word_at(3, "key");
        if database_key
            && ["create", "alter", "drop"]
                .iter()
                .any(|verb| self.is_word(verb))
        {
            return self.database_encryption_key().map(Some);
        }
        if self.is_word("alter")
            && self.is_word_at(1, "database")
            && self.is_word_at(3, "set")
            && self.is_word_at(4, "encryption")
        {
            self.at += 5;
            return Ok(Some(if self.take_word("on") {
                EncryptionCommand::SetDatabaseEncryption(true)
            } else if self.take_word("off") {
                EncryptionCommand::SetDatabaseEncryption(false)
            } else if self.take_word("suspend") || self.take_word("resume") {
                EncryptionCommand::ContinueDatabaseEncryption
            } else {
                return Err(self.unexpected());
            }));
        }
        Ok(None)
    }

    fn key_store_password(&mut self) -> SqlResult<String> {
        let password = match self.peek_kind() {
            TokenKind::Word(word) => {
                let token = self.peek();
                self.text
                    .get(token.start..token.end)
                    .unwrap_or(word.as_ref())
                    .to_owned()
            }
            TokenKind::QuotedIdentifier(name) => name.clone(),
            TokenKind::String(text) => text.to_string(),
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        Ok(password)
    }

    fn identified_by(&mut self) -> SqlResult<Option<String>> {
        self.take_words(&["force", "keystore"]);
        if !self.take_word("identified") {
            return Ok(None);
        }
        self.expect_word("by")?;
        if self.is_word("external") && self.is_word_at(1, "store") {
            return Err(self.not_supported("IDENTIFIED BY EXTERNAL STORE"));
        }
        self.key_store_password().map(Some)
    }

    fn required_password(&mut self) -> SqlResult<String> {
        match self.identified_by()? {
            Some(password) => Ok(password),
            None => Err(self.unexpected()),
        }
    }

    pub(super) fn take_words(&mut self, words: &[&str]) -> bool {
        let found = words
            .iter()
            .enumerate()
            .all(|(ahead, word)| self.is_word_at(ahead, word));
        if found {
            self.at += words.len();
        }
        found
    }

    pub(super) fn take_text(&mut self) -> Option<String> {
        let TokenKind::String(text) = self.peek_kind() else {
            return None;
        };
        self.at += 1;
        Some(text.to_string())
    }

    fn key_management_tail(&mut self) -> SqlResult<()> {
        if self.take_word("with") {
            self.expect_word("backup")?;
            if self.take_word("using") && self.take_text().is_none() {
                return Err(self.unexpected());
            }
        }
        if self.take_word("container") {
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            if !self.take_word("all") {
                self.expect_word("current")?;
            }
        }
        Ok(())
    }

    fn key_management(&mut self) -> SqlResult<EncryptionCommand> {
        let command = if self.take_word("create") {
            self.take_word("local");
            let by_itself = self.take_word("auto_login");
            self.expect_word("keystore")?;
            if by_itself {
                self.expect_word("from")?;
                self.expect_word("keystore")?;
            }
            self.take_text();
            let password = self.required_password()?;
            if by_itself {
                EncryptionCommand::SetOpensByItself {
                    password: Some(password),
                    wanted: true,
                }
            } else {
                EncryptionCommand::CreateKeyStore { password }
            }
        } else if self.take_words(&["drop", "auto_login", "keystore"]) {
            EncryptionCommand::SetOpensByItself {
                password: self.identified_by()?,
                wanted: false,
            }
        } else if self.take_words(&["set", "keystore"]) {
            if self.take_word("open") {
                EncryptionCommand::OpenKeyStore {
                    password: self.required_password()?,
                }
            } else {
                self.expect_word("close")?;
                EncryptionCommand::CloseKeyStore {
                    password: self.identified_by()?,
                }
            }
        } else if self.take_words(&["alter", "keystore", "password"]) {
            let old = self.required_password()?;
            self.expect_word("set")?;
            EncryptionCommand::ChangeKeyStorePassword {
                old,
                new: self.key_store_password()?,
            }
        } else if self.is_word("add") || self.is_word("update") {
            let replaces = self.is_word("update");
            self.at += 1;
            self.expect_word("secret")?;
            let secret = self.key_store_password()?;
            let client = self.secret_client()?;
            self.identified_by()?;
            EncryptionCommand::PutSecret {
                client,
                secret,
                replaces,
            }
        } else if self.take_words(&["delete", "secret"]) {
            let client = self.secret_client()?;
            self.identified_by()?;
            EncryptionCommand::DeleteSecret { client }
        } else if self.is_word("backup") {
            return Err(self
                .not_supported("ADMINISTER KEY MANAGEMENT BACKUP KEYSTORE")
                .with_hint("The key store is part of the database: BACKUP TO '<file>' copies it with the data."));
        } else if self.take_word("set") {
            self.take_word("encryption");
            self.expect_word("key")?;
            if self.take_words(&["using", "tag"]) && self.take_text().is_none() {
                return Err(self.unexpected());
            }
            EncryptionCommand::RenewKey {
                password: self.identified_by()?,
            }
        } else {
            return Err(self.unexpected());
        };
        self.key_management_tail()?;
        Ok(command)
    }

    fn secret_client(&mut self) -> SqlResult<String> {
        self.expect_word("for")?;
        self.expect_word("client")?;
        let client = self.key_store_password()?;
        if self.take_words(&["using", "tag"]) && self.take_text().is_none() {
            return Err(self.unexpected());
        }
        Ok(client)
    }

    fn tablespace_encryption(&mut self) -> SqlResult<EncryptionCommand> {
        if !self.take_word("online") {
            self.take_word("offline");
        }
        if self.take_word("using") {
            self.oracle_encryption_algorithm()?;
        }
        let command = if self.take_word("encrypt") {
            EncryptionCommand::EncryptFile
        } else if self.take_word("decrypt") {
            EncryptionCommand::DecryptFile
        } else if self.take_word("rekey") {
            EncryptionCommand::RenewFile
        } else if self.take_word("finish") {
            if !self.take_word("encrypt") && !self.take_word("decrypt") {
                self.expect_word("rekey")?;
            }
            EncryptionCommand::ContinueDatabaseEncryption
        } else {
            return Err(self.unexpected());
        };
        if self.take_word("file_name_convert") {
            if !self.take_operator("=") {
                return Err(self.unexpected());
            }
            self.skip_parenthesized_options()?;
            self.take_word("keep");
        }
        Ok(command)
    }

    fn instance_keys(&mut self) -> SqlResult<Option<EncryptionCommand>> {
        let start = self.at;
        self.at += 2;
        let command = if self.take_words(&["rotate", "innodb", "master", "key"])
            || self.take_words(&["rotate", "binlog", "master", "key"])
        {
            EncryptionCommand::RotateMasterKey
        } else if self.take_words(&["reload", "keyring"]) {
            EncryptionCommand::ReloadKeyring
        } else {
            self.at = start;
            return Ok(None);
        };
        Ok(Some(command))
    }

    fn database_encryption_key(&mut self) -> SqlResult<EncryptionCommand> {
        let creates = self.is_word("create");
        let drops = self.is_word("drop");
        self.at += 4;
        if drops {
            return Ok(EncryptionCommand::DropDatabaseKey);
        }
        if creates {
            self.expect_word("with")?;
            let algorithm = self.database_key_algorithm()?;
            return Ok(EncryptionCommand::CreateDatabaseKey {
                algorithm,
                protector: self.key_protector()?,
            });
        }
        if self.take_word("regenerate") {
            self.expect_word("with")?;
            return Ok(EncryptionCommand::RegenerateDatabaseKey {
                algorithm: self.database_key_algorithm()?,
            });
        }
        self.key_protector()
            .map(EncryptionCommand::ProtectDatabaseKey)
    }

    fn database_key_algorithm(&mut self) -> SqlResult<String> {
        self.expect_word("algorithm")?;
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        let position = self.position();
        let TokenKind::Word(word) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let name = word.to_ascii_lowercase();
        if !DATABASE_KEY_ALGORITHMS.contains(&name.as_str()) {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("\"{word}\" is not an algorithm for a database encryption key: use AES_256, AES_192 or AES_128"),
            )
            .at(position));
        }
        self.at += 1;
        Ok(name)
    }

    fn key_protector(&mut self) -> SqlResult<KeyProtector> {
        self.expect_word("encryption")?;
        self.expect_word("by")?;
        self.expect_word("server")?;
        let asymmetric_key = self.take_words(&["asymmetric", "key"]);
        if !asymmetric_key {
            self.expect_word("certificate")?;
        }
        Ok(KeyProtector {
            asymmetric_key,
            name: self.name()?.text,
        })
    }
}
