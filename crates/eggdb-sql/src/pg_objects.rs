//! PostgreSQL's catalog objects that have no storage of their own in EggDB (#360):
//! `CREATE AGGREGATE` (kept by [`crate::user_aggregates`]), tablespaces, procedural languages,
//! transforms, access methods and security labels.
//!
//! EggDB keeps every database in one data directory (D3), so a tablespace is a name with an
//! owner and a recorded location that `pg_tablespace` lists; tables and indexes placed in it
//! live with the rest of the data. Routines run as SQL and PL/pgSQL, so `CREATE LANGUAGE`
//! accepts those two. Access methods may be new names for the built-in ones, through their
//! PostgreSQL handler functions. Security labels come from EggDB's own provider, `eggdb`,
//! which keeps them for tools and policies to read.

use crate::ast::Name;
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::user_aggregates::AggregateDefinition;

pub(crate) const OBJECT_SPACE: u8 = 0x28;
const TABLESPACE: u8 = 1;
const TRANSFORM: u8 = 2;
const ACCESS_METHOD: u8 = 3;
const SECURITY_LABEL: u8 = 4;
/// The one security label provider EggDB has.
pub(crate) const LABEL_PROVIDER: &str = "eggdb";
const LANGUAGES: [&str; 2] = ["plpgsql", "sql"];
const TABLE_HANDLERS: [&str; 1] = ["heap_tableam_handler"];
const INDEX_HANDLERS: [(&str, &str); 6] = [
    ("bthandler", "btree"),
    ("hashhandler", "hash"),
    ("gisthandler", "gist"),
    ("ginhandler", "gin"),
    ("spghandler", "spgist"),
    ("brinhandler", "brin"),
];

/// What an access method serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessMethodKind {
    Table,
    Index,
}

impl AccessMethodKind {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Table => "t",
            Self::Index => "i",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ObjectCommand {
    CreateAggregate {
        definition: AggregateDefinition,
        or_replace: bool,
    },
    DropAggregate {
        aggregates: Vec<(Name, Option<usize>)>,
        if_exists: bool,
    },
    CreateTablespace {
        name: Name,
        owner: Option<String>,
        location: String,
    },
    AlterTablespace {
        name: Name,
        rename_to: Option<String>,
        owner: Option<String>,
    },
    DropTablespace {
        name: Name,
        if_exists: bool,
    },
    CreateLanguage {
        name: Name,
        or_replace: bool,
    },
    DropLanguage {
        name: Name,
        if_exists: bool,
    },
    CreateTransform {
        type_name: String,
        language: String,
        from_sql: Option<String>,
        to_sql: Option<String>,
        or_replace: bool,
    },
    DropTransform {
        type_name: String,
        language: String,
        if_exists: bool,
    },
    CreateAccessMethod {
        name: Name,
        kind: AccessMethodKind,
        handler: String,
    },
    DropAccessMethod {
        name: Name,
        if_exists: bool,
    },
    SecurityLabel {
        provider: Option<String>,
        object_kind: String,
        object_name: String,
        label: Option<String>,
    },
}

impl ObjectCommand {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::CreateAggregate { .. } => "CREATE AGGREGATE",
            Self::DropAggregate { .. } => "DROP AGGREGATE",
            Self::CreateTablespace { .. } => "CREATE TABLESPACE",
            Self::AlterTablespace { .. } => "ALTER TABLESPACE",
            Self::DropTablespace { .. } => "DROP TABLESPACE",
            Self::CreateLanguage { .. } => "CREATE LANGUAGE",
            Self::DropLanguage { .. } => "DROP LANGUAGE",
            Self::CreateTransform { .. } => "CREATE TRANSFORM",
            Self::DropTransform { .. } => "DROP TRANSFORM",
            Self::CreateAccessMethod { .. } => "CREATE ACCESS METHOD",
            Self::DropAccessMethod { .. } => "DROP ACCESS METHOD",
            Self::SecurityLabel { .. } => "SECURITY LABEL",
        }
    }
}

/// A tablespace as `pg_tablespace` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredTablespace {
    pub(crate) name: String,
    pub(crate) owner: String,
    pub(crate) location: String,
}

/// An access method `CREATE ACCESS METHOD` added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredAccessMethod {
    pub(crate) name: String,
    pub(crate) kind: AccessMethodKind,
    pub(crate) handler: String,
}

/// A security label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredLabel {
    pub(crate) object_kind: String,
    pub(crate) object_name: String,
    pub(crate) label: String,
}

fn key(kind: u8, name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(OBJECT_SPACE);
    key.push(kind);
    key.extend_from_slice(name.as_bytes());
    key
}

fn kind_prefix(kind: u8) -> Vec<u8> {
    key(kind, "")
}

fn joined(parts: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(&u32::try_from(part.len()).unwrap_or(u32::MAX).to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    out
}

fn split(bytes: &[u8]) -> SqlResult<Vec<String>> {
    let mut parts = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let length = bytes
            .get(at..at + 4)
            .and_then(|four| <[u8; 4]>::try_from(four).ok())
            .map(u32::from_be_bytes)
            .ok_or_else(|| crate::encoding::corrupt("catalog object"))? as usize;
        at += 4;
        let part = bytes.get(at..at + length).ok_or_else(|| crate::encoding::corrupt("catalog object"))?;
        parts.push(String::from_utf8(part.to_vec()).map_err(|_| crate::encoding::corrupt("catalog object"))?);
        at += length;
    }
    Ok(parts)
}

fn entries(reader: &dyn KeyValueRead, kind: u8) -> SqlResult<Vec<(String, Vec<String>)>> {
    let start = kind_prefix(kind);
    let mut found = Vec::new();
    let mut failure = None;
    reader.scan(&start, &prefix_end(&start), ScanDirection::Forward, &mut |key, value| {
        let name = String::from_utf8_lossy(key.get(start.len()..).unwrap_or_default()).into_owned();
        match split(value) {
            Ok(parts) => {
                found.push((name, parts));
                Ok(true)
            }
            Err(error) => {
                failure = Some(error);
                Ok(false)
            }
        }
    })?;
    match failure {
        Some(error) => Err(error),
        None => Ok(found),
    }
}

pub(crate) fn every_tablespace(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredTablespace>> {
    Ok(entries(reader, TABLESPACE)?
        .into_iter()
        .map(|(name, parts)| StoredTablespace {
            name,
            owner: parts.first().cloned().unwrap_or_default(),
            location: parts.get(1).cloned().unwrap_or_default(),
        })
        .collect())
}

pub(crate) fn every_access_method(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredAccessMethod>> {
    Ok(entries(reader, ACCESS_METHOD)?
        .into_iter()
        .map(|(name, parts)| StoredAccessMethod {
            name,
            kind: if parts.first().map(String::as_str) == Some("t") { AccessMethodKind::Table } else { AccessMethodKind::Index },
            handler: parts.get(1).cloned().unwrap_or_default(),
        })
        .collect())
}

pub(crate) fn every_label(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredLabel>> {
    Ok(entries(reader, SECURITY_LABEL)?
        .into_iter()
        .filter_map(|(name, parts)| {
            let (object_kind, object_name) = name.split_once('\0')?;
            Some(StoredLabel {
                object_kind: object_kind.to_owned(),
                object_name: object_name.to_owned(),
                label: parts.first().cloned().unwrap_or_default(),
            })
        })
        .collect())
}

fn current_user() -> String {
    crate::pg_catalog::statement_settings().get("session_authorization").unwrap_or_default()
}

fn undefined(what: &str, name: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_OBJECT, format!("{what} \"{name}\" does not exist"))
}

fn duplicate(what: &str, name: &str) -> SqlError {
    SqlError::new(SqlState::DUPLICATE_OBJECT, format!("{what} \"{name}\" already exists"))
}

fn reserved_tablespace(name: &str) -> bool {
    name.starts_with("pg_")
}

fn language_exists(name: &str) -> bool {
    LANGUAGES.contains(&name)
}

pub(crate) fn run(writer: &mut dyn KeyValueWrite, command: &ObjectCommand) -> SqlResult<crate::session::QueryResult> {
    let done = crate::session::QueryResult::command(command.tag());
    match command {
        ObjectCommand::CreateAggregate { definition, or_replace } => {
            crate::user_aggregates::create(writer, definition, *or_replace)?;
        }
        ObjectCommand::DropAggregate { aggregates, if_exists } => {
            for (name, arguments) in aggregates {
                crate::user_aggregates::drop(writer, &name.text, *arguments, *if_exists)?;
            }
        }
        ObjectCommand::CreateTablespace { name, owner, location } => {
            if reserved_tablespace(&name.text) {
                return Err(SqlError::new(
                    SqlState::RESERVED_NAME,
                    format!("unacceptable tablespace name \"{}\"", name.text),
                )
                .with_detail("The prefix \"pg_\" is reserved for system tablespaces.")
                .at(name.position));
            }
            if !location.is_empty() && !location.starts_with('/') && !location.chars().nth(1).is_some_and(|second| second == ':') {
                return Err(SqlError::new(SqlState::INVALID_OBJECT_DEFINITION, "tablespace location must be an absolute path"));
            }
            let stored_key = key(TABLESPACE, &name.text);
            if writer.get(&stored_key)?.is_some() {
                return Err(duplicate("tablespace", &name.text).at(name.position));
            }
            let owner = owner.clone().unwrap_or_else(current_user);
            writer.put(&stored_key, &joined(&[&owner, location]))?;
        }
        ObjectCommand::AlterTablespace { name, rename_to, owner } => {
            let stored_key = key(TABLESPACE, &name.text);
            let Some(stored) = writer.get(&stored_key)? else {
                return Err(undefined("tablespace", &name.text).at(name.position));
            };
            let mut parts = split(&stored)?;
            parts.resize(2, String::new());
            if let Some(owner) = owner {
                parts[0] = owner.clone();
            }
            let record = joined(&[&parts[0], &parts[1]]);
            match rename_to {
                Some(new_name) => {
                    if reserved_tablespace(new_name) {
                        return Err(SqlError::new(SqlState::RESERVED_NAME, format!("unacceptable tablespace name \"{new_name}\"")));
                    }
                    let new_key = key(TABLESPACE, new_name);
                    if writer.get(&new_key)?.is_some() {
                        return Err(duplicate("tablespace", new_name));
                    }
                    writer.delete(&stored_key)?;
                    writer.put(&new_key, &record)?;
                }
                None => writer.put(&stored_key, &record)?,
            }
        }
        ObjectCommand::DropTablespace { name, if_exists } => {
            if !writer.delete(&key(TABLESPACE, &name.text))? {
                if !*if_exists {
                    return Err(undefined("tablespace", &name.text).at(name.position));
                }
                return Ok(done.with_notice(format!("NOTICE:  tablespace \"{}\" does not exist, skipping", name.text)));
            }
        }
        ObjectCommand::CreateLanguage { name, or_replace } => {
            if !language_exists(&name.text) {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("language \"{}\" is not available", name.text),
                )
                .with_hint("EggDB runs routines written in SQL and PL/pgSQL, and WebAssembly functions.")
                .at(name.position));
            }
            if !*or_replace {
                return Err(duplicate("language", &name.text).at(name.position));
            }
        }
        ObjectCommand::DropLanguage { name, if_exists } => {
            if language_exists(&name.text) {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop language {} because it is built in", name.text),
                ));
            }
            if !*if_exists {
                return Err(undefined("language", &name.text).at(name.position));
            }
        }
        ObjectCommand::CreateTransform {
            type_name,
            language,
            from_sql,
            to_sql,
            or_replace,
        } => {
            if !language_exists(language) {
                return Err(undefined("language", language));
            }
            let stored_key = key(TRANSFORM, &format!("{type_name}\0{language}"));
            if writer.get(&stored_key)?.is_some() && !*or_replace {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("transform for type {type_name} language \"{language}\" already exists"),
                ));
            }
            writer.put(
                &stored_key,
                &joined(&[from_sql.as_deref().unwrap_or_default(), to_sql.as_deref().unwrap_or_default()]),
            )?;
        }
        ObjectCommand::DropTransform { type_name, language, if_exists } => {
            if !writer.delete(&key(TRANSFORM, &format!("{type_name}\0{language}")))? && !*if_exists {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("transform for type {type_name} language \"{language}\" does not exist"),
                ));
            }
        }
        ObjectCommand::CreateAccessMethod { name, kind, handler } => {
            let known = match kind {
                AccessMethodKind::Table => TABLE_HANDLERS.contains(&handler.as_str()),
                AccessMethodKind::Index => INDEX_HANDLERS.iter().any(|(known, _)| known == handler),
            };
            if !known {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("function {handler}(internal) does not exist"),
                )
                .with_hint("An access method's handler is one of the built-in ones: heap_tableam_handler, bthandler, hashhandler, gisthandler, ginhandler, spghandler or brinhandler."));
            }
            let builtin = ["heap", "btree", "hash", "gist", "gin", "spgist", "brin"];
            let stored_key = key(ACCESS_METHOD, &name.text);
            if builtin.contains(&name.text.as_str()) || writer.get(&stored_key)?.is_some() {
                return Err(duplicate("access method", &name.text).at(name.position));
            }
            writer.put(&stored_key, &joined(&[kind.code(), handler]))?;
        }
        ObjectCommand::DropAccessMethod { name, if_exists } => {
            if !writer.delete(&key(ACCESS_METHOD, &name.text))? && !*if_exists {
                return Err(undefined("access method", &name.text).at(name.position));
            }
        }
        ObjectCommand::SecurityLabel {
            provider,
            object_kind,
            object_name,
            label,
        } => {
            if let Some(provider) = provider
                && provider != LABEL_PROVIDER
            {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("security label provider \"{provider}\" is not loaded"),
                ));
            }
            let stored_key = key(SECURITY_LABEL, &format!("{object_kind}\0{object_name}"));
            match label {
                Some(label) => writer.put(&stored_key, &joined(&[label]))?,
                None => {
                    writer.delete(&stored_key)?;
                }
            }
        }
    }
    Ok(done)
}
