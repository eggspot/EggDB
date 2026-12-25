//! Extensions that come as one WebAssembly module (#163): `CREATE EXTENSION name FROM MODULE
//! '\\x...'`. The module's custom section `eggdb.extension` says what the extension is and holds the
//! SQL script that makes its types, functions, operators and index methods; the module's exports
//! are their code, which only ever runs in the sandbox of [`crate::wasm_routines`].
//!
//! The section is text: lines of `name = value`, a line `---`, and the script, in which
//! `MODULE_PATHNAME` stands for the module. A line `--- update <version>` starts the script that
//! brings that older version up to this one.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::pg_keywords::quote_ident;
use crate::publications::{push_texts, read_texts};
use crate::schemas::sql_name;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use eggdb_wasm_vm::Module;
use std::collections::BTreeSet;

/// What a `LANGUAGE wasm` body names an extension's module by.
pub(crate) const MODULE_PREFIX: &str = "extension:";
/// What an extension's script calls its module.
pub(crate) const MODULE_IN_SCRIPT: &str = "MODULE_PATHNAME";
const MANIFEST_SECTION: &str = "eggdb.extension";
const EXTENSION_SPACE: u8 = 0x2D;
const HEADER: u8 = b'h';
const MODULE: u8 = b'm';
const RECORD_VERSION: u8 = 1;
const FIRST_OID: u32 = 0x5600_0000;
const OID_RANGE: u32 = 0x00FF_FFFF;

/// The statements about extensions that come as a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModuleExtensionCommand {
    Create {
        name: crate::ast::Name,
        /// The module's bytes in hex, as `bytea` is written.
        module: String,
        schema: Option<String>,
        if_not_exists: bool,
        /// The statements that drop what the extension made, when its objects are there already:
        /// a dump writes them, and the script does not run.
        objects: Option<String>,
    },
    Update {
        name: crate::ast::Name,
        module: String,
    },
}

impl ModuleExtensionCommand {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::Create { .. } => "CREATE EXTENSION",
            Self::Update { .. } => "ALTER EXTENSION",
        }
    }
}

/// What a module says about the extension it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Manifest {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) comment: String,
    pub(crate) schema: Option<String>,
    pub(crate) requires: Vec<String>,
    pub(crate) script: String,
    /// The scripts that bring an older version up to this one, each with that version.
    pub(crate) updates: Vec<(String, String)>,
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_OBJECT_DEFINITION, message)
}

impl Manifest {
    pub(crate) fn of_module(module: &Module) -> SqlResult<Self> {
        let section = module.custom_section(MANIFEST_SECTION).ok_or_else(|| {
            invalid(format!(
                "the WebAssembly module has no custom section \"{MANIFEST_SECTION}\", so it is not an extension"
            ))
        })?;
        let text = std::str::from_utf8(section).map_err(|_| {
            invalid(format!(
                "the custom section \"{MANIFEST_SECTION}\" is not UTF-8"
            ))
        })?;
        Self::parse(text)
    }

    pub(crate) fn parse(text: &str) -> SqlResult<Self> {
        let mut manifest = Self::default();
        let mut lines = text.lines();
        let mut has_script = false;
        for line in lines.by_ref() {
            let line = line.trim();
            if line == "---" {
                has_script = true;
                break;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, value) = line.split_once('=').ok_or_else(|| {
                invalid(format!(
                    "the extension's line \"{line}\" is not \"name = value\""
                ))
            })?;
            let value = value.trim().to_owned();
            match name.trim() {
                "name" => manifest.name = value,
                "version" => manifest.version = value,
                "comment" => manifest.comment = value,
                "schema" => manifest.schema = Some(value),
                "requires" => {
                    manifest.requires = value
                        .split(',')
                        .map(|required| required.trim().to_owned())
                        .filter(|required| !required.is_empty())
                        .collect();
                }
                other => {
                    return Err(invalid(format!(
                        "an extension has no parameter \"{other}\""
                    )));
                }
            }
        }
        if manifest.name.is_empty() || manifest.version.is_empty() || !has_script {
            return Err(invalid(
                "an extension's module gives its name and its version, a line --- and its script",
            ));
        }
        let mut update: Option<(String, String)> = None;
        for line in lines {
            if let Some(from) = line.trim().strip_prefix("--- update ") {
                manifest
                    .updates
                    .extend(update.replace((from.trim().to_owned(), String::new())));
                continue;
            }
            let script = match &mut update {
                Some((_, script)) => script,
                None => &mut manifest.script,
            };
            script.push_str(line);
            script.push('\n');
        }
        manifest.updates.extend(update);
        Ok(manifest)
    }
}

/// An installed extension that came as a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredExtension {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) comment: String,
    pub(crate) schema: String,
    pub(crate) owner: String,
    /// The SHA-256 of its module, in hex.
    pub(crate) digest: String,
    /// The statements that drop what its script made, in the order to run them.
    pub(crate) objects: Vec<String>,
}

fn key(kind: u8, name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.extend_from_slice(&[EXTENSION_SPACE, kind]);
    key.extend_from_slice(name.as_bytes());
    key
}

impl StoredExtension {
    /// A name for the module's contents, under which a parsed module is kept.
    pub(crate) fn fingerprint(&self) -> String {
        format!("{MODULE_PREFIX}{}:{}", self.name, self.digest)
    }

    pub(crate) fn oid(&self) -> u32 {
        let hash = self.name.bytes().fold(0x811C_9DC5u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        FIRST_OID + (hash & OID_RANGE)
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![RECORD_VERSION];
        push_texts(
            &mut out,
            &[
                self.version.clone(),
                self.comment.clone(),
                self.schema.clone(),
                self.owner.clone(),
                self.digest.clone(),
            ],
        );
        push_texts(&mut out, &self.objects);
        out
    }

    pub(crate) fn decode(name: &str, bytes: &[u8]) -> SqlResult<Self> {
        let damaged = || crate::encoding::corrupt("extension");
        let [RECORD_VERSION, rest @ ..] = bytes else {
            return Err(damaged());
        };
        let mut at = 0;
        let facts = read_texts(rest, &mut at)?;
        let [version, comment, schema, owner, digest] = facts.as_slice() else {
            return Err(damaged());
        };
        Ok(Self {
            name: name.to_owned(),
            version: version.clone(),
            comment: comment.clone(),
            schema: schema.clone(),
            owner: owner.clone(),
            digest: digest.clone(),
            objects: read_texts(rest, &mut at)?,
        })
    }
}

pub(crate) fn stored(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<StoredExtension>> {
    reader
        .get(&key(HEADER, name))?
        .map(|bytes| StoredExtension::decode(name, &bytes))
        .transpose()
}

pub(crate) fn stored_named(reader: &dyn KeyValueRead, name: &str) -> SqlResult<StoredExtension> {
    stored(reader, name)?.ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("extension \"{name}\" does not exist"),
        )
    })
}

/// Every installed extension that came as a module, by name.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredExtension>> {
    let prefix = key(HEADER, "");
    let mut found = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let name =
                String::from_utf8_lossy(key.get(prefix.len()..).unwrap_or_default()).into_owned();
            found.push(StoredExtension::decode(&name, value)?);
            Ok(true)
        },
    )?;
    Ok(found)
}

pub(crate) fn module_bytes(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Vec<u8>> {
    reader
        .get(&key(MODULE, name))?
        .ok_or_else(|| crate::encoding::corrupt("extension"))
}

/// The digest an extension records of its module's bytes.
pub(crate) fn digest_of(module: &[u8]) -> String {
    eggdb_crypto::sha256(module)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn save(writer: &mut dyn KeyValueWrite, extension: &StoredExtension) -> SqlResult<()> {
    writer.put(&key(HEADER, &extension.name), &extension.encode())
}

pub(crate) fn save_module(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    module: &[u8],
) -> SqlResult<()> {
    writer.put(&key(MODULE, name), module)
}

pub(crate) fn remove(writer: &mut dyn KeyValueWrite, name: &str) -> SqlResult<()> {
    writer.delete(&key(HEADER, name))?;
    writer.delete(&key(MODULE, name)).map(drop)
}

/// Every object a script could make, as the statements that drop them in the order to run them,
/// and every column of every table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Inventory {
    objects: BTreeSet<(u8, String)>,
    columns: BTreeSet<(String, String, String)>,
}

impl Inventory {
    pub(crate) fn of(reader: &dyn KeyValueRead) -> SqlResult<Self> {
        let mut found = Self::default();
        let mut add = |rank: u8, statement: String| {
            found.objects.insert((rank, statement));
        };
        for class in crate::pg_objects::every_operator_class(reader)? {
            add(
                0,
                format!(
                    "DROP OPERATOR CLASS IF EXISTS {} USING {} CASCADE",
                    dotted(&class.name),
                    quote_ident(&class.method)
                ),
            );
        }
        for (name, method) in crate::pg_objects::every_operator_family(reader)? {
            add(
                1,
                format!(
                    "DROP OPERATOR FAMILY IF EXISTS {} USING {}",
                    dotted(&name),
                    quote_ident(&method)
                ),
            );
        }
        for operator in crate::pg_objects::every_operator(reader)? {
            add(
                2,
                format!(
                    "DROP OPERATOR IF EXISTS {} ({}, {}) CASCADE",
                    operator.symbol,
                    operator.left.as_deref().unwrap_or("NONE"),
                    operator.right.as_deref().unwrap_or("NONE")
                ),
            );
        }
        for cast in crate::pg_objects::every_cast(reader)? {
            let shown = |oid: &str| {
                oid.parse().map_or_else(
                    |_| oid.to_owned(),
                    |oid| crate::pg_catalog::format_type(oid, None),
                )
            };
            add(
                3,
                format!(
                    "DROP CAST IF EXISTS ({} AS {})",
                    shown(&cast.source),
                    shown(&cast.target)
                ),
            );
        }
        for method in crate::pg_objects::every_access_method(reader)? {
            add(
                4,
                format!("DROP ACCESS METHOD IF EXISTS {}", quote_ident(&method.name)),
            );
        }
        for view in crate::views::every_view(reader)? {
            add(
                5,
                format!("DROP VIEW IF EXISTS {} CASCADE", sql_name(&view.name)),
            );
        }
        for table in crate::schema::every_definition(reader)? {
            for column in &table.columns {
                found.columns.insert((
                    table.name.clone(),
                    column.name.clone(),
                    column.sql_type.name(),
                ));
            }
            found.objects.insert((
                6,
                format!("DROP TABLE IF EXISTS {} CASCADE", sql_name(&table.name)),
            ));
        }
        let mut add = |rank: u8, statement: String| {
            found.objects.insert((rank, statement));
        };
        for named in crate::routines::every_routine(reader)? {
            for routine in &named.routines {
                add(
                    7,
                    format!(
                        "DROP {} IF EXISTS {}({}) CASCADE",
                        routine.kind.keyword(),
                        sql_name(&named.name),
                        routine.identity()
                    ),
                );
            }
        }
        for (name, _) in crate::sequences::every_sequence(reader)? {
            add(
                8,
                format!("DROP SEQUENCE IF EXISTS {} CASCADE", sql_name(&name)),
            );
        }
        for user_type in crate::user_types::load(reader)?.types() {
            let what = if user_type.domain().is_some() {
                "DOMAIN"
            } else {
                "TYPE"
            };
            add(
                9,
                format!(
                    "DROP {what} IF EXISTS {} CASCADE",
                    sql_name(&user_type.name)
                ),
            );
        }
        Ok(found)
    }

    /// The statements that drop what is here and was not in `before`.
    pub(crate) fn added_since(&self, before: &Self) -> Vec<String> {
        self.objects
            .difference(&before.objects)
            .map(|(_, statement)| statement.clone())
            .collect()
    }

    /// What `after` has lost of this besides the objects that `dropping` drops: an object's drop
    /// statement or a table's column.
    pub(crate) fn lost_besides(&self, after: &Self, dropping: &[String]) -> Option<String> {
        let table_is_dropped = |table: &str| {
            let statement = format!("DROP TABLE IF EXISTS {} CASCADE", sql_name(table));
            dropping.contains(&statement)
        };
        let object = self
            .objects
            .difference(&after.objects)
            .map(|(_, statement)| statement)
            .find(|statement| !dropping.contains(statement))
            .map(|statement| {
                let shown = statement.strip_prefix("DROP ").unwrap_or(statement);
                shown
                    .replacen("IF EXISTS ", "", 1)
                    .trim_end_matches(" CASCADE")
                    .to_lowercase()
            });
        object.or_else(|| {
            self.columns
                .difference(&after.columns)
                .find(|(table, _, _)| !table_is_dropped(table))
                .map(|(table, column, _)| {
                    format!(
                        "column {column} of table {}",
                        crate::schemas::display(table)
                    )
                })
        })
    }
}

fn dotted(name: &str) -> String {
    name.split('.')
        .map(quote_ident)
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_gives_its_facts_its_script_and_its_updates() {
        let manifest = Manifest::parse(
            "name = chess\nversion = 1.1\ncomment = boards\nrequires = citext, hstore\n---\nSELECT 1;\n--- update 1.0\nSELECT 2;\n",
        )
        .unwrap();
        assert_eq!(
            (manifest.name.as_str(), manifest.version.as_str()),
            ("chess", "1.1")
        );
        assert_eq!(manifest.requires, ["citext", "hstore"]);
        assert_eq!(manifest.script, "SELECT 1;\n");
        assert_eq!(
            manifest.updates,
            [("1.0".to_owned(), "SELECT 2;\n".to_owned())]
        );
        for refused in [
            "name = a\nversion = 1",
            "name = a\n---\n",
            "colour = red\n---\n",
            "words\n---\n",
        ] {
            assert!(Manifest::parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_stored_extension_reads_back_and_a_cut_one_is_refused() {
        let extension = StoredExtension {
            name: "chess".to_owned(),
            version: "1.0".to_owned(),
            comment: String::new(),
            schema: "chess".to_owned(),
            owner: "ada".to_owned(),
            digest: digest_of(b"module"),
            objects: vec!["DROP TYPE IF EXISTS chess.board CASCADE".to_owned()],
        };
        let bytes = extension.encode();
        assert_eq!(StoredExtension::decode("chess", &bytes).unwrap(), extension);
        for cut in 0..bytes.len() {
            assert!(
                StoredExtension::decode("chess", &bytes[..cut]).is_err(),
                "{cut}"
            );
        }
    }
}
