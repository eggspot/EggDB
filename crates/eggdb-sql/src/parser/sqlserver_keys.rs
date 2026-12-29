use super::Parser;
use crate::ast::{SqlServerStatement, Statement};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::sqlserver_keys::{
    CertificateSource, KeyCommand, KeyKind, Opener, PrivateKeyFile, Protector,
};

const KEY_RIGHTS: [&str; 6] = ["control", "references", "alter", "take", "view", "all"];

impl Parser<'_> {
    fn key_kind_at(&self, ahead: usize) -> Option<(KeyKind, usize)> {
        if self.is_word_at(ahead, "certificate") {
            Some((KeyKind::Certificate, 1))
        } else if self.is_word_at(ahead, "symmetric") && self.is_word_at(ahead + 1, "key") {
            Some((KeyKind::SymmetricKey, 2))
        } else if self.is_word_at(ahead, "asymmetric") && self.is_word_at(ahead + 1, "key") {
            Some((KeyKind::AsymmetricKey, 2))
        } else {
            None
        }
    }

    fn take_key_kind(&mut self) -> SqlResult<KeyKind> {
        let (kind, words) = self.key_kind_at(0).ok_or_else(|| self.unexpected())?;
        self.at += words;
        Ok(kind)
    }

    fn master_key_at(&self, ahead: usize) -> bool {
        self.is_word_at(ahead, "master") && self.is_word_at(ahead + 1, "key")
    }

    /// One of Transact-SQL's statements about keys and certificates, when the parser is at one.
    pub(super) fn sqlserver_key_statement(&mut self) -> SqlResult<Option<Statement>> {
        let TokenKind::Word(verb) = self.peek_kind() else {
            return Ok(None);
        };
        let command = match verb.as_ref() {
            "create" if self.master_key_at(1) => {
                self.at += 3;
                KeyCommand::CreateMasterKey {
                    password: self.encryption_password()?,
                }
            }
            "open" if self.master_key_at(1) => {
                self.at += 3;
                self.expect_word("decryption")?;
                self.expect_word("by")?;
                KeyCommand::OpenMasterKey {
                    password: self.password_given()?,
                }
            }
            "close" if self.master_key_at(1) => {
                self.at += 3;
                KeyCommand::CloseMasterKey
            }
            "drop" if self.master_key_at(1) => {
                self.at += 3;
                KeyCommand::DropMasterKey
            }
            "alter" if self.master_key_at(1) => {
                self.at += 3;
                self.alter_master_key()?
            }
            "create" if self.key_kind_at(1).is_some() => {
                self.at += 1;
                match self.take_key_kind()? {
                    KeyKind::SymmetricKey => self.create_symmetric_key()?,
                    KeyKind::AsymmetricKey => self.create_asymmetric_key()?,
                    KeyKind::Certificate => self.create_certificate()?,
                }
            }
            "drop" if self.key_kind_at(1).is_some() => {
                self.at += 1;
                let kind = self.take_key_kind()?;
                let if_exists = self.take_words(&["if", "exists"]);
                let name = self.name()?.text;
                self.take_words(&["remove", "provider", "key"]);
                KeyCommand::Drop {
                    kind,
                    name,
                    if_exists,
                }
            }
            "alter" if self.key_kind_at(1).is_some() => {
                self.at += 1;
                self.alter_key()?
            }
            "open" if self.is_word_at(1, "symmetric") => {
                self.at += 1;
                self.take_key_kind()?;
                let name = self.name()?.text;
                self.expect_word("decryption")?;
                self.expect_word("by")?;
                KeyCommand::OpenSymmetricKey {
                    name,
                    opener: self.key_opener()?,
                }
            }
            "close" if self.is_word_at(1, "all") && self.is_word_at(2, "symmetric") => {
                self.at += 3;
                self.expect_word("keys")?;
                KeyCommand::CloseSymmetricKey(None)
            }
            "close" if self.is_word_at(1, "symmetric") => {
                self.at += 1;
                self.take_key_kind()?;
                KeyCommand::CloseSymmetricKey(Some(self.name()?.text))
            }
            "backup" if self.is_word_at(1, "certificate") => {
                self.at += 2;
                self.backup_certificate()?
            }
            "create"
                if (self.is_word_at(1, "user") || self.is_word_at(1, "login"))
                    && self.names_key_source() =>
            {
                self.at += 2;
                let user = self.name()?.text;
                self.at += 1;
                KeyCommand::CreateUser {
                    user,
                    kind: self.take_key_kind()?,
                    name: self.name()?.text,
                }
            }
            "add" | "drop" if self.is_word_at(1, "signature") || self.is_word_at(1, "counter") => {
                self.module_signature()?
            }
            "grant" | "revoke" if self.grants_on_a_key() => self.key_grant()?,
            _ => return Ok(None),
        };
        Ok(Some(Statement::SqlServer(SqlServerStatement::Keys(
            Box::new(command),
        ))))
    }

    fn names_key_source(&self) -> bool {
        (self.is_word_at(3, "from") || self.is_word_at(3, "for")) && self.key_kind_at(4).is_some()
    }

    fn encryption_password(&mut self) -> SqlResult<String> {
        self.expect_word("encryption")?;
        self.expect_word("by")?;
        self.password_given()
    }

    fn password_given(&mut self) -> SqlResult<String> {
        self.expect_word("password")?;
        self.expect_equals()?;
        self.literal_text()
    }

    fn expect_equals(&mut self) -> SqlResult<()> {
        match self.take_operator("=") {
            true => Ok(()),
            false => Err(self.unexpected()),
        }
    }

    fn literal_text(&mut self) -> SqlResult<String> {
        if self.is_word("n") && matches!(self.peek_kind_at(1), TokenKind::String(_)) {
            self.at += 1;
        }
        self.take_text().ok_or_else(|| self.unexpected())
    }

    fn literal_bytes(&mut self) -> SqlResult<Vec<u8>> {
        let expression = self.expression()?;
        match expression.kind {
            crate::ast::ExprKind::Constant {
                value: crate::types::Value::Bytea(bytes),
                ..
            } => Ok(bytes),
            _ => Err(SqlError::syntax(
                "Incorrect syntax: a binary constant such as 0x3082 is expected.",
                expression.position,
            )),
        }
    }

    fn alter_master_key(&mut self) -> SqlResult<KeyCommand> {
        self.take_word("force");
        if self.take_word("regenerate") {
            self.expect_word("with")?;
            return Ok(KeyCommand::RegenerateMasterKey {
                password: self.encryption_password()?,
            });
        }
        let adds = self.take_word("add");
        if !adds {
            self.expect_word("drop")?;
        }
        self.expect_word("encryption")?;
        self.expect_word("by")?;
        if self.take_words(&["service", "master", "key"]) {
            return Ok(KeyCommand::ProtectMasterKeyByService(adds));
        }
        Err(self
            .not_supported("ALTER MASTER KEY with a second password")
            .with_hint("The master key has one password. ALTER MASTER KEY REGENERATE WITH ENCRYPTION BY PASSWORD gives it another."))
    }

    fn key_owner(&mut self) -> SqlResult<Option<String>> {
        if !self.take_word("authorization") {
            return Ok(None);
        }
        self.name().map(|owner| Some(owner.text))
    }

    fn key_protector_given(&mut self) -> SqlResult<Protector> {
        if self.is_word("password") {
            return self.password_given().map(Protector::Password);
        }
        let kind = self.take_key_kind()?;
        Ok(Protector::Key(kind, self.name()?.text))
    }

    fn key_protectors(&mut self) -> SqlResult<Vec<Protector>> {
        self.expect_word("encryption")?;
        self.expect_word("by")?;
        let mut protectors = vec![self.key_protector_given()?];
        while self.take(&TokenKind::Comma) {
            protectors.push(self.key_protector_given()?);
        }
        Ok(protectors)
    }

    fn key_opener(&mut self) -> SqlResult<Opener> {
        let protector = self.key_protector_given()?;
        let password = if matches!(protector, Protector::Key(..))
            && self.is_word("with")
            && self.is_word_at(1, "password")
        {
            self.at += 1;
            Some(self.password_given()?)
        } else {
            None
        };
        Ok(Opener {
            protector,
            password,
        })
    }

    fn create_symmetric_key(&mut self) -> SqlResult<KeyCommand> {
        let name = self.name()?.text;
        let owner = self.key_owner()?;
        let (mut algorithm, mut source, mut identity) = (None, None, None);
        self.expect_word("with")?;
        loop {
            if self.take_word("algorithm") {
                self.expect_equals()?;
                algorithm = Some(self.name()?.text.to_ascii_uppercase());
            } else if self.take_word("key_source") {
                self.expect_equals()?;
                source = Some(self.literal_text()?);
            } else if self.take_word("identity_value") {
                self.expect_equals()?;
                identity = Some(self.literal_text()?);
            } else {
                return Err(self.unexpected());
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        Ok(KeyCommand::CreateSymmetricKey {
            name,
            owner,
            algorithm: algorithm.ok_or_else(|| self.unexpected())?,
            source,
            identity,
            protectors: self.key_protectors()?,
        })
    }

    fn create_asymmetric_key(&mut self) -> SqlResult<KeyCommand> {
        let name = self.name()?.text;
        let owner = self.key_owner()?;
        if self.is_word("from") {
            return Err(self.not_supported("CREATE ASYMMETRIC KEY ... FROM a file or an assembly"));
        }
        self.expect_word("with")?;
        self.expect_word("algorithm")?;
        self.expect_equals()?;
        let position = self.position();
        let algorithm = self.name()?.text.to_ascii_lowercase();
        let bits = match algorithm.as_str() {
            "rsa_2048" => 2048,
            "rsa_3072" => 3072,
            "rsa_4096" => 4096,
            _ => {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("The algorithm {algorithm} is not one for new asymmetric keys: use RSA_2048, RSA_3072 or RSA_4096."),
                )
                .at(position));
            }
        };
        let password = match self.is_word("encryption") {
            true => Some(self.encryption_password()?),
            false => None,
        };
        Ok(KeyCommand::CreateAsymmetricKey {
            name,
            owner,
            bits,
            password,
        })
    }

    fn create_certificate(&mut self) -> SqlResult<KeyCommand> {
        let name = self.name()?.text;
        let owner = self.key_owner()?;
        if self.take_word("from") {
            return self.certificate_from(name, owner);
        }
        let password = match self.is_word("encryption") {
            true => Some(self.encryption_password()?),
            false => None,
        };
        self.expect_word("with")?;
        let (mut subject, mut start, mut expiry) = (None, None, None);
        loop {
            let slot = if self.take_word("subject") {
                &mut subject
            } else if self.take_word("start_date") {
                &mut start
            } else if self.take_word("expiry_date") {
                &mut expiry
            } else {
                return Err(self.unexpected());
            };
            self.expect_equals()?;
            *slot = Some(self.literal_text()?);
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.active_for_dialog()?;
        Ok(KeyCommand::CreateCertificate {
            name,
            owner,
            source: CertificateSource::New {
                subject: subject.ok_or_else(|| self.unexpected())?,
                start,
                expiry,
            },
            password,
        })
    }

    fn active_for_dialog(&mut self) -> SqlResult<()> {
        if self.take_word("active") {
            self.expect_word("for")?;
            self.expect_word("begin_dialog")?;
            self.expect_equals()?;
            if !self.take_word("on") {
                self.expect_word("off")?;
            }
        }
        Ok(())
    }

    fn certificate_from(&mut self, name: String, owner: Option<String>) -> SqlResult<KeyCommand> {
        let binary = self.take_word("binary");
        if !binary {
            self.expect_word("file")?;
        }
        self.expect_equals()?;
        let (mut bytes, mut path) = (Vec::new(), String::new());
        match binary {
            true => bytes = self.literal_bytes()?,
            false => path = self.literal_text()?,
        }
        let (mut private_bytes, mut private_path, mut opened_by, mut password) =
            (None, None, None, None);
        if self.take_words(&["with", "private", "key"]) {
            self.expect(&TokenKind::LeftParen)?;
            loop {
                if self.is_word("decryption") {
                    self.at += 1;
                    self.expect_word("by")?;
                    opened_by = Some(self.password_given()?);
                } else if self.is_word("encryption") {
                    password = Some(self.encryption_password()?);
                } else if self.take_word("binary") {
                    self.expect_equals()?;
                    private_bytes = Some(self.literal_bytes()?);
                } else {
                    self.expect_word("file")?;
                    self.expect_equals()?;
                    private_path = Some(self.literal_text()?);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        self.active_for_dialog()?;
        let source = match binary {
            true => CertificateSource::Binary {
                certificate: bytes,
                private_key: private_bytes,
                password: opened_by,
            },
            false => CertificateSource::File {
                certificate: path,
                private_key: private_path,
                password: opened_by,
            },
        };
        Ok(KeyCommand::CreateCertificate {
            name,
            owner,
            source,
            password,
        })
    }

    fn alter_key(&mut self) -> SqlResult<KeyCommand> {
        let kind = self.take_key_kind()?;
        let name = self.name()?.text;
        if kind == KeyKind::SymmetricKey {
            let adding = self.take_word("add");
            if !adding {
                self.expect_word("drop")?;
            }
            return Ok(KeyCommand::AlterSymmetricKey {
                name,
                adding,
                protectors: self.key_protectors()?,
            });
        }
        if self.take_words(&["remove", "private", "key"]) {
            return Ok(KeyCommand::RemovePrivateKey { kind, name });
        }
        Err(self.not_supported(
            "ALTER of a certificate or asymmetric key other than REMOVE PRIVATE KEY",
        ))
    }

    fn backup_certificate(&mut self) -> SqlResult<KeyCommand> {
        let name = self.name()?.text;
        self.expect_word("to")?;
        self.expect_word("file")?;
        self.expect_equals()?;
        let path = self.literal_text()?;
        let mut private_key = None;
        if self.take_words(&["with", "private", "key"]) {
            self.expect(&TokenKind::LeftParen)?;
            let (mut file, mut encrypted_by, mut opened_by) = (None, None, None);
            loop {
                if self.is_word("decryption") {
                    self.at += 1;
                    self.expect_word("by")?;
                    opened_by = Some(self.password_given()?);
                } else if self.is_word("encryption") {
                    encrypted_by = Some(self.encryption_password()?);
                } else {
                    self.expect_word("file")?;
                    self.expect_equals()?;
                    file = Some(self.literal_text()?);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            let (Some(path), Some(encrypted_by)) = (file, encrypted_by) else {
                return Err(self.unexpected());
            };
            self.expect(&TokenKind::RightParen)?;
            private_key = Some(PrivateKeyFile {
                path,
                encrypted_by,
                opened_by,
            });
        }
        Ok(KeyCommand::BackupCertificate {
            name,
            path,
            private_key,
        })
    }

    fn module_signature(&mut self) -> SqlResult<KeyCommand> {
        let adds = self.is_word("add");
        self.at += 1;
        if self.is_word("counter") {
            return Err(self.not_supported("a counter signature"));
        }
        self.at += 1;
        self.expect_word(if adds { "to" } else { "from" })?;
        if self.is_word("object") && self.peek_kind_at(1) == &TokenKind::DoubleColon {
            self.at += 2;
        }
        let module = self.table_name()?.text;
        self.expect_word("by")?;
        let mut signers = Vec::new();
        loop {
            let kind = self.take_key_kind()?;
            let name = self.name()?.text;
            let mut password = None;
            if self.take_word("with") {
                if self.is_word("signature") {
                    return Err(self.not_supported("ADD SIGNATURE with a signature made elsewhere"));
                }
                password = Some(self.password_given()?);
            }
            signers.push((kind, name, password));
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        Ok(match adds {
            true => KeyCommand::Sign { module, signers },
            false => KeyCommand::Unsign {
                module,
                signers: signers
                    .into_iter()
                    .map(|(kind, name, _)| (kind, name))
                    .collect(),
            },
        })
    }

    fn grants_on_a_key(&self) -> bool {
        if !KEY_RIGHTS.iter().any(|right| self.is_word_at(1, right)) {
            return false;
        }
        (2..8).any(|ahead| {
            self.is_word_at(ahead, "on")
                && self.key_kind_at(ahead + 1).is_some_and(|(_, words)| {
                    self.peek_kind_at(ahead + 1 + words) == &TokenKind::DoubleColon
                })
        })
    }

    fn key_grant(&mut self) -> SqlResult<KeyCommand> {
        let granting = self.is_word("grant");
        self.at += 1;
        while !self.is_word("on") {
            self.at += 1;
        }
        self.at += 1;
        let kind = self.take_key_kind()?;
        self.expect(&TokenKind::DoubleColon)?;
        let name = self.name()?.text;
        self.expect_word(if granting { "to" } else { "from" })?;
        let mut roles = vec![self.name()?.text];
        while self.take(&TokenKind::Comma) {
            roles.push(self.name()?.text);
        }
        Ok(KeyCommand::Grant {
            granting,
            kind,
            name,
            roles,
        })
    }
}
