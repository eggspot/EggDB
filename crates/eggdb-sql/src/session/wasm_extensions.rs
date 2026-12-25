//! Installing, updating and dropping extensions that come as a WebAssembly module (#163).

use super::Session;
use crate::ast::Name;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::session::QueryResult;
use crate::wasm_extensions::{
    self, Inventory, MODULE_IN_SCRIPT, MODULE_PREFIX, Manifest, ModuleExtensionCommand,
    StoredExtension,
};
use eggdb_wasm_vm::Module;

const OBJECT_SEPARATOR: char = '\n';

fn undefined(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("extension \"{}\" does not exist", name.text),
    )
    .at(name.position)
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

struct Loaded {
    bytes: Vec<u8>,
    manifest: Manifest,
}

fn loaded(written: &str, name: &Name) -> SqlResult<Loaded> {
    let bytes = crate::wasm_routines::module_bytes(written)?;
    let module =
        Module::parse(&bytes).map_err(|error| crate::wasm_routines::invalid(error.to_string()))?;
    let manifest = Manifest::of_module(&module)?;
    if manifest.name != name.text {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "the module is the extension \"{}\", not \"{}\"",
                manifest.name, name.text
            ),
        )
        .at(name.position));
    }
    Ok(Loaded { bytes, manifest })
}

impl Session<'_> {
    pub(super) fn run_module_extension(
        &mut self,
        command: &ModuleExtensionCommand,
    ) -> SqlResult<QueryResult> {
        self.check_may_install()?;
        match command {
            ModuleExtensionCommand::Create {
                name,
                module,
                schema,
                if_not_exists,
                objects,
            } => {
                if self.module_extension(&name.text)?.is_some() {
                    if *if_not_exists {
                        return Ok(QueryResult::command(command.tag()).with_notice(format!(
                            "NOTICE:  extension \"{}\" already exists, skipping",
                            name.text
                        )));
                    }
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("extension \"{}\" already exists", name.text),
                    )
                    .at(name.position));
                }
                let loaded = loaded(module, name)?;
                self.check_required(&loaded.manifest)?;
                let schema = schema
                    .clone()
                    .or_else(|| loaded.manifest.schema.clone())
                    .unwrap_or_else(|| name.text.clone());
                self.atomically(|session| {
                    session.create_module_extension(name, &loaded, &schema, objects.as_deref())
                })?;
            }
            ModuleExtensionCommand::Update { name, module } => {
                let known = self
                    .module_extension(&name.text)?
                    .ok_or_else(|| undefined(name))?;
                let loaded = loaded(module, name)?;
                self.check_required(&loaded.manifest)?;
                self.atomically(|session| session.update_module_extension(known, &loaded))?;
            }
        }
        Ok(QueryResult::command(command.tag()))
    }

    fn check_may_install(&mut self) -> SqlResult<()> {
        self.read(|_, _| {
            if crate::pg_catalog::session_is_superuser() {
                return Ok(());
            }
            Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "permission denied to create extension",
            )
            .with_hint(
                "Must be superuser to install or change an extension that comes as a module.",
            ))
        })
    }

    pub(super) fn module_extension(&mut self, name: &str) -> SqlResult<Option<StoredExtension>> {
        self.read(|reader, _| wasm_extensions::stored(reader, name))
    }

    fn check_required(&mut self, manifest: &Manifest) -> SqlResult<()> {
        for required in &manifest.requires {
            let is_there = self
                .run_quietly(&format!(
                    "SELECT 1 FROM pg_extension WHERE extname = {}",
                    literal(required)
                ))?
                .iter()
                .any(|result| !result.rows.is_empty());
            if !is_there {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("required extension \"{required}\" is not installed"),
                )
                .with_hint(format!(
                    "Run CREATE EXTENSION {} first.",
                    crate::pg_keywords::quote_ident(required)
                )));
            }
        }
        Ok(())
    }

    fn create_module_extension(
        &mut self,
        name: &Name,
        loaded: &Loaded,
        schema: &str,
        objects: Option<&str>,
    ) -> SqlResult<()> {
        let owner = self
            .settings
            .get("session_authorization")
            .unwrap_or_default();
        let mut extension = StoredExtension {
            name: name.text.clone(),
            version: loaded.manifest.version.clone(),
            comment: loaded.manifest.comment.clone(),
            schema: schema.to_owned(),
            owner,
            digest: wasm_extensions::digest_of(&loaded.bytes),
            objects: Vec::new(),
        };
        let had_schema = self
            .run_quietly(&format!(
                "SELECT 1 FROM pg_namespace WHERE nspname = {}",
                literal(schema)
            ))?
            .iter()
            .any(|result| !result.rows.is_empty());
        if !had_schema {
            self.run_quietly(&format!(
                "CREATE SCHEMA {}",
                crate::pg_keywords::quote_ident(schema)
            ))?;
        }
        self.store_module(&extension, Some(&loaded.bytes))?;
        extension.objects = match objects {
            Some(objects) => objects
                .split(OBJECT_SEPARATOR)
                .filter(|statement| !statement.is_empty())
                .map(str::to_owned)
                .collect(),
            None => {
                let mut made = self.objects_made_by(&loaded.manifest.script, &extension)?;
                if !had_schema {
                    made.push(format!(
                        "DROP SCHEMA IF EXISTS {} CASCADE",
                        crate::pg_keywords::quote_ident(schema)
                    ));
                }
                made
            }
        };
        self.store_module(&extension, None)
    }

    fn update_module_extension(
        &mut self,
        mut extension: StoredExtension,
        loaded: &Loaded,
    ) -> SqlResult<()> {
        let to = &loaded.manifest.version;
        let same = extension.version == *to;
        let update = loaded
            .manifest
            .updates
            .iter()
            .find(|(from, _)| *from == extension.version);
        if update.is_none() && !same {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(
                    "extension \"{}\" has no update path from version \"{}\" to version \"{to}\"",
                    extension.name, extension.version
                ),
            ));
        }
        extension.version.clone_from(to);
        extension.comment.clone_from(&loaded.manifest.comment);
        extension.digest = wasm_extensions::digest_of(&loaded.bytes);
        self.store_module(&extension, Some(&loaded.bytes))?;
        if let Some((_, script)) = update.filter(|_| !same) {
            let made = self.objects_made_by(script, &extension)?;
            extension.objects.splice(0..0, made);
            self.store_module(&extension, None)?;
        }
        Ok(())
    }

    fn store_module(
        &mut self,
        extension: &StoredExtension,
        module: Option<&[u8]>,
    ) -> SqlResult<()> {
        self.write("CREATE EXTENSION", |writer, _| {
            wasm_extensions::save(writer, extension)?;
            if let Some(module) = module {
                wasm_extensions::save_module(writer, &extension.name, module)?;
            }
            Ok(QueryResult::command("CREATE EXTENSION"))
        })
        .map(drop)
    }

    /// Runs an extension's script with its schema first on the search path, and gives the
    /// statements that drop what the script made.
    fn objects_made_by(
        &mut self,
        script: &str,
        extension: &StoredExtension,
    ) -> SqlResult<Vec<String>> {
        let script = script.replace(
            MODULE_IN_SCRIPT,
            &format!("{MODULE_PREFIX}{}", extension.name),
        );
        let path = self.settings.get("search_path").unwrap_or_default();
        let schema = crate::pg_keywords::quote_ident(&extension.schema);
        self.run_quietly(&format!("SET search_path = {schema}, public"))?;
        let before = self.read(|reader, _| Inventory::of(reader))?;
        let outcome = self.run_quietly(&script);
        let after = outcome.and_then(|_| self.read(|reader, _| Inventory::of(reader)));
        self.settings.set("search_path", Some(&path))?;
        Ok(after?.added_since(&before))
    }

    /// Drops the extensions of a `DROP EXTENSION` that came as a module; gives the names it does
    /// not know, for the rest of the statement.
    pub(super) fn drop_module_extensions(
        &mut self,
        names: &[Name],
        cascade: bool,
    ) -> SqlResult<Vec<Name>> {
        let mut others = Vec::new();
        for name in names {
            let Some(extension) = self.module_extension(&name.text)? else {
                others.push(name.clone());
                continue;
            };
            self.check_may_install()?;
            self.atomically(|session| session.drop_module_extension(&extension, cascade))?;
        }
        Ok(others)
    }

    fn drop_module_extension(
        &mut self,
        extension: &StoredExtension,
        cascade: bool,
    ) -> SqlResult<()> {
        let before = self.read(|reader, _| Inventory::of(reader))?;
        for statement in &extension.objects {
            self.run_quietly(statement)?;
        }
        if !cascade {
            let after = self.read(|reader, _| Inventory::of(reader))?;
            if let Some(lost) = before.lost_besides(&after, &extension.objects) {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!(
                        "cannot drop extension {} because other objects depend on it",
                        crate::pg_keywords::quote_ident(&extension.name)
                    ),
                )
                .with_detail(format!("{lost} depends on extension {}", extension.name))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
        }
        self.write("DROP EXTENSION", |writer, _| {
            wasm_extensions::remove(writer, &extension.name)?;
            Ok(QueryResult::command("DROP EXTENSION"))
        })
        .map(drop)
    }
}
