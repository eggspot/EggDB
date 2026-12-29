use super::{QueryResult, Session};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::key_vault;
use crate::sqlserver_keys::{self as keys, Caller, CertificateSource, KeyCommand};
use std::collections::BTreeSet;
use std::sync::Arc;

const MOST_FILE_BYTES: usize = 1 << 20;
const MOST_OPEN_KEYS: usize = 1024;

fn file_failed(message: String) -> SqlError {
    SqlError::new(SqlState::IO_ERROR, message).with_sqlserver_code(15240)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Session<'_> {
    fn read_key_file(&self, path: &str) -> SqlResult<Vec<u8>> {
        let reader = self.file_reader.ok_or_else(|| {
            SqlError::not_supported("reading a certificate's file on this server").with_hint(
                "Give the certificate itself: CREATE CERTIFICATE ... FROM BINARY = 0x...",
            )
        })?;
        reader.read_file(path, MOST_FILE_BYTES).map_err(file_failed)
    }

    fn held_roles(&mut self) -> SqlResult<Option<BTreeSet<String>>> {
        match self.settings.checked_role.clone() {
            None => Ok(None),
            Some(role) => self
                .with_block_reader(|reader| crate::roles::role_closure(reader, &role))
                .map(Some),
        }
    }

    pub(super) fn run_key_command(&mut self, command: &KeyCommand) -> SqlResult<QueryResult> {
        match command {
            KeyCommand::CreateMasterKey { .. }
            | KeyCommand::OpenMasterKey { .. }
            | KeyCommand::CloseMasterKey
            | KeyCommand::DropMasterKey
            | KeyCommand::RegenerateMasterKey { .. }
            | KeyCommand::ProtectMasterKeyByService(_) => self.run_master_key_command(command)?,
            KeyCommand::CloseSymmetricKey(name) => self.close_symmetric_key(name.as_deref())?,
            KeyCommand::BackupCertificate {
                name,
                path,
                private_key,
            } => {
                self.superuser_only("write a certificate to a file on the server")?;
                let caller = Caller {
                    held: None,
                    role: None,
                    open_keys: &[],
                };
                let (certificate, private) = self.with_block_reader(|reader| {
                    keys::exported(reader, &caller, name, private_key.as_ref())
                })?;
                let files = self.new_file_writer.ok_or_else(|| {
                    SqlError::not_supported("writing a certificate's file on this server")
                        .with_hint("SELECT CERTENCODED(CERT_ID('name')) and CERTPRIVATEKEY(CERT_ID('name'), 'password') give the same bytes.")
                })?;
                files
                    .write_new_file(path, &certificate)
                    .map_err(file_failed)?;
                if let (Some(file), Some(private)) = (private_key, private) {
                    files
                        .write_new_file(&file.path, &private)
                        .map_err(file_failed)?;
                }
            }
            KeyCommand::Sign { .. } | KeyCommand::Unsign { .. } => {
                self.run_signature_command(command)?
            }
            KeyCommand::CreateUser { user, .. } => {
                self.superuser_only("create a user from a certificate")?;
                self.run_quietly_in_postgresql(&format!("CREATE ROLE {}", quoted(user)))?;
                self.run_stored_key_command(command)?;
            }
            KeyCommand::CreateCertificate {
                name,
                owner,
                source:
                    CertificateSource::File {
                        certificate,
                        private_key,
                        password: opened_by,
                    },
                password,
            } => {
                self.superuser_only("read a certificate from a file on the server")?;
                let source = CertificateSource::Binary {
                    certificate: self.read_key_file(certificate)?,
                    private_key: private_key
                        .as_ref()
                        .map(|path| self.read_key_file(path))
                        .transpose()?,
                    password: opened_by.clone(),
                };
                self.run_stored_key_command(&KeyCommand::CreateCertificate {
                    name: name.clone(),
                    owner: owner.clone(),
                    source,
                    password: password.clone(),
                })?;
            }
            KeyCommand::CreateSymmetricKey { .. }
            | KeyCommand::CreateAsymmetricKey { .. }
            | KeyCommand::CreateCertificate { .. } => {
                self.superuser_only("create a key or certificate")?;
                self.run_stored_key_command(command)?;
            }
            _ => self.run_stored_key_command(command)?,
        }
        Ok(QueryResult::command(command.tag()))
    }

    fn run_quietly_in_postgresql(&mut self, text: &str) -> SqlResult<()> {
        let dialect = std::mem::replace(&mut self.dialect, crate::Dialect::PostgreSql);
        let outcome = self.run_quietly(text);
        self.dialect = dialect;
        outcome.map(drop)
    }

    fn run_stored_key_command(&mut self, command: &KeyCommand) -> SqlResult<()> {
        let held = self.held_roles()?;
        let role = self.settings.checked_role.clone();
        let open_keys = Arc::clone(&self.open_keys);
        let mut opened = None;
        let caller = Caller {
            held: held.as_ref(),
            role: role.as_deref(),
            open_keys: &open_keys,
        };
        if matches!(command, KeyCommand::OpenSymmetricKey { .. })
            && matches!(self.block, super::Block::Reading(_))
        {
            return Err(SqlError::new(
                SqlState::READ_ONLY_SQL_TRANSACTION,
                "a symmetric key cannot be opened in a read-only transaction",
            ));
        }
        self.with_block_writer(|writer| {
            opened = keys::run(writer, command, &caller)?;
            Ok(())
        })?;
        if let Some(key) = opened {
            let open = Arc::make_mut(&mut self.open_keys);
            open.retain(|known| known.guid != key.guid);
            if open.len() >= MOST_OPEN_KEYS {
                return Err(SqlError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    format!("a session has at most {MOST_OPEN_KEYS} symmetric keys open"),
                ));
            }
            open.push(key);
        }
        self.reload_key_ring()
    }

    /// Lets the rest of the batch see the keys as this statement left them.
    fn reload_key_ring(&mut self) -> SqlResult<()> {
        if let Some(entered) = self.usable_keys()? {
            crate::key_ring::change(entered);
        }
        Ok(())
    }

    fn close_symmetric_key(&mut self, name: Option<&str>) -> SqlResult<()> {
        let open = Arc::make_mut(&mut self.open_keys);
        match name {
            None => open.clear(),
            Some(name) => {
                let before = open.len();
                open.retain(|key| key.name != name);
                if open.len() == before {
                    return Err(SqlError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!(
                            "The key '{name}' is not open. Please open the key before using it."
                        ),
                    )
                    .with_sqlserver_code(15315));
                }
            }
        }
        self.reload_key_ring()
    }

    fn run_master_key_command(&mut self, command: &KeyCommand) -> SqlResult<()> {
        self.superuser_only("change the database's master key")?;
        match command {
            KeyCommand::CreateMasterKey { password } => {
                self.with_block_writer(|writer| key_vault::create_open(writer, password))?;
            }
            KeyCommand::OpenMasterKey { password } => {
                self.with_block_reader(|reader| key_vault::open(reader, password))?;
            }
            KeyCommand::CloseMasterKey => {
                self.with_block_reader(|reader| match key_vault::status(reader)? {
                    Some(status) if status.opens_by_itself => Ok(()),
                    _ => key_vault::close(reader, None),
                })?
            }
            KeyCommand::RegenerateMasterKey { password } => {
                self.with_block_writer(|writer| key_vault::regenerate(writer, password))?;
            }
            KeyCommand::ProtectMasterKeyByService(wanted) => {
                self.with_block_writer(|writer| {
                    key_vault::set_opens_by_itself(writer, None, *wanted)
                })?;
            }
            _ => {
                let used = self.with_block_reader(|reader| {
                    Ok(keys::every(reader)?.iter().find_map(|object| {
                        object
                            .protections
                            .contains(&keys::Protection::MasterKey)
                            .then(|| (object.kind, object.name.clone()))
                    }))
                })?;
                if let Some((kind, name)) = used {
                    return Err(SqlError::new(
                        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                        format!(
                            "Cannot drop master key because {} '{name}' is encrypted by it.",
                            kind.words().to_lowercase()
                        ),
                    )
                    .with_sqlserver_code(15580));
                }
                self.with_block_writer(key_vault::forget_password)?;
            }
        }
        self.reload_key_ring()
    }

    fn run_signature_command(&mut self, command: &KeyCommand) -> SqlResult<()> {
        let (KeyCommand::Sign { module, .. } | KeyCommand::Unsign { module, .. }) = command else {
            return Ok(());
        };
        let found = self.with_block_reader(|reader| {
            let named = crate::routines::every_routine(reader)?
                .into_iter()
                .find(|routines| routines.name == *module);
            Ok(named.and_then(|routines| {
                let definition = routines.routines.first()?;
                Some((definition.name.clone(), definition.text.clone()))
            }))
        })?;
        let Some((name, text)) = found else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!(
                    "Cannot find the object '{}', because it does not exist or you do not have permission.",
                    crate::schemas::base_name(module)
                ),
            )
            .with_sqlserver_code(15151));
        };
        self.superuser_only("sign a module")?;
        let caller = Caller {
            held: None,
            role: None,
            open_keys: &[],
        };
        self.with_block_writer(|writer| {
            match command {
                KeyCommand::Sign { signers, .. } => {
                    for (kind, signer, password) in signers {
                        keys::sign_module(
                            writer,
                            &caller,
                            &name,
                            &text,
                            (*kind, signer, password.as_deref()),
                        )?;
                    }
                }
                KeyCommand::Unsign { signers, .. } => {
                    for (kind, signer) in signers {
                        keys::unsign_module(writer, &name, *kind, signer)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        self.reload_key_ring()
    }
}
