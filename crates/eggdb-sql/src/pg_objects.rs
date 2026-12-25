//! PostgreSQL's catalog objects that have no storage of their own in EggDB (#360):
//! `CREATE AGGREGATE` (kept by [`crate::user_aggregates`]), operators with their classes and
//! families, casts, conversions, collations, rules, tablespaces, procedural languages,
//! transforms, access methods and security labels.
//!
//! A user operator is parsed into an internal call that the statement's preparation turns
//! into a call of its function; a user cast is checked against the value's own type when the
//! cast runs; a user collation stands for one of EggDB's linguistic collations; a rule becomes
//! a row trigger that runs its commands, before the row change for `DO INSTEAD` (or instead
//! of it on a view) and after it for `DO ALSO`.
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
const OPERATOR: u8 = 5;
const OPERATOR_CLASS: u8 = 6;
const OPERATOR_FAMILY: u8 = 7;
const CAST: u8 = 8;
const CONVERSION: u8 = 9;
const COLLATION: u8 = 10;
const RULE: u8 = 11;
const ENDPOINT: u8 = 12;
const EXTENSION: u8 = 13;
/// The internal call a binary operator nobody built in becomes.
pub(crate) const USER_OPERATOR: &str = "*user_operator*";
/// The internal call a prefix operator nobody built in becomes.
pub(crate) const USER_PREFIX_OPERATOR: &str = "*user_prefix_operator*";
/// The internal call a cast to a type with user casts becomes.
pub(crate) const USER_CAST: &str = "*user_cast*";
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
    ("blhandler", "bloom"),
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
        aggregates: Vec<(Name, Option<Vec<String>>)>,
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
    CreateOperator {
        symbol: String,
        left: Option<String>,
        right: Option<String>,
        function: String,
        commutator: Option<String>,
        negator: Option<String>,
    },
    DropOperator {
        operators: Vec<(String, Option<String>, Option<String>)>,
        if_exists: bool,
    },
    CreateOperatorClass {
        name: Name,
        method: String,
        type_name: String,
        default: bool,
        family: Option<String>,
        items: String,
        operators: Vec<(u16, String)>,
        functions: Vec<(u16, String)>,
    },
    CreateOperatorFamily {
        name: Name,
        method: String,
    },
    AlterOperatorFamily {
        name: Name,
        method: String,
    },
    DropOperatorClass {
        name: Name,
        method: String,
        family: bool,
        if_exists: bool,
        cascade: bool,
    },
    CreateCast {
        source: String,
        target: String,
        function: Option<String>,
        method: CastMethod,
        context: CastContext,
    },
    DropCast {
        source: String,
        target: String,
        if_exists: bool,
    },
    CreateConversion {
        name: Name,
        source_encoding: String,
        target_encoding: String,
        function: String,
        default: bool,
    },
    DropConversion {
        name: Name,
        if_exists: bool,
    },
    CreateCollation {
        name: Name,
        if_not_exists: bool,
        from: Option<String>,
        locale: Option<String>,
        provider: Option<String>,
        deterministic: bool,
    },
    AlterCollation {
        name: Name,
        rename_to: Option<String>,
    },
    DropCollation {
        name: Name,
        if_exists: bool,
    },
    CreateRule {
        name: Name,
        or_replace: bool,
        event: RuleEvent,
        table: Name,
        condition: Option<String>,
        instead: bool,
        commands: Vec<String>,
        text: String,
    },
    DropRule {
        name: Name,
        table: Name,
        if_exists: bool,
    },
    CreateEndpoint {
        name: Name,
        state: String,
        protocol: String,
        port: Option<u16>,
        payload: String,
        owner: Option<String>,
        address: Option<String>,
    },
    AlterEndpoint {
        name: Name,
        state: Option<String>,
        port: Option<u16>,
        address: Option<String>,
    },
    CreateExtension {
        name: Name,
        if_not_exists: bool,
    },
    DropExtension {
        names: Vec<Name>,
        if_exists: bool,
        cascade: bool,
    },
    AlterExtension {
        name: Name,
        version: Option<String>,
    },
    DropEndpoint {
        name: Name,
    },
}

/// How a user cast converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CastMethod {
    Function,
    Binary,
    InOut,
}

impl CastMethod {
    fn code(self) -> &'static str {
        match self {
            Self::Function => "f",
            Self::Binary => "b",
            Self::InOut => "i",
        }
    }
}

/// Where a user cast applies, as `pg_cast.castcontext` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CastContext {
    Explicit,
    Assignment,
    Implicit,
}

impl CastContext {
    fn code(self) -> &'static str {
        match self {
            Self::Explicit => "e",
            Self::Assignment => "a",
            Self::Implicit => "i",
        }
    }
}

/// The row change a rule answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleEvent {
    Select,
    Insert,
    Update,
    Delete,
}

impl RuleEvent {
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }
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
            Self::CreateOperator { .. } => "CREATE OPERATOR",
            Self::DropOperator { .. } => "DROP OPERATOR",
            Self::CreateOperatorClass { .. } => "CREATE OPERATOR CLASS",
            Self::CreateOperatorFamily { .. } => "CREATE OPERATOR FAMILY",
            Self::AlterOperatorFamily { .. } => "ALTER OPERATOR FAMILY",
            Self::DropOperatorClass { family: false, .. } => "DROP OPERATOR CLASS",
            Self::DropOperatorClass { family: true, .. } => "DROP OPERATOR FAMILY",
            Self::CreateCast { .. } => "CREATE CAST",
            Self::DropCast { .. } => "DROP CAST",
            Self::CreateConversion { .. } => "CREATE CONVERSION",
            Self::DropConversion { .. } => "DROP CONVERSION",
            Self::CreateCollation { .. } => "CREATE COLLATION",
            Self::AlterCollation { .. } => "ALTER COLLATION",
            Self::DropCollation { .. } => "DROP COLLATION",
            Self::CreateRule { .. } => "CREATE RULE",
            Self::DropRule { .. } => "DROP RULE",
            Self::CreateEndpoint { .. } => "CREATE ENDPOINT",
            Self::AlterEndpoint { .. } => "ALTER ENDPOINT",
            Self::DropEndpoint { .. } => "DROP ENDPOINT",
            Self::CreateExtension { .. } => "CREATE EXTENSION",
            Self::DropExtension { .. } => "DROP EXTENSION",
            Self::AlterExtension { .. } => "ALTER EXTENSION",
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
            .ok_or_else(|| crate::encoding::corrupt("catalog object"))?
            as usize;
        at += 4;
        let part = bytes
            .get(at..at + length)
            .ok_or_else(|| crate::encoding::corrupt("catalog object"))?;
        parts.push(
            String::from_utf8(part.to_vec())
                .map_err(|_| crate::encoding::corrupt("catalog object"))?,
        );
        at += length;
    }
    Ok(parts)
}

fn entries(reader: &dyn KeyValueRead, kind: u8) -> SqlResult<Vec<(String, Vec<String>)>> {
    let start = kind_prefix(kind);
    let mut found = Vec::new();
    let mut failure = None;
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            let name =
                String::from_utf8_lossy(key.get(start.len()..).unwrap_or_default()).into_owned();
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
        },
    )?;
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

/// The index methods users made, each with the built-in one its handler stands for.
pub(crate) fn every_index_method(
    reader: &dyn KeyValueRead,
) -> SqlResult<Vec<(String, crate::encoding::IndexMethod)>> {
    Ok(every_access_method(reader)?
        .into_iter()
        .filter_map(|method| {
            let (_, built_in) = INDEX_HANDLERS
                .iter()
                .find(|(handler, _)| *handler == method.handler)?;
            Some((method.name, crate::encoding::IndexMethod::named(built_in)?))
        })
        .collect())
}

pub(crate) fn every_access_method(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredAccessMethod>> {
    Ok(entries(reader, ACCESS_METHOD)?
        .into_iter()
        .map(|(name, parts)| StoredAccessMethod {
            name,
            kind: if parts.first().map(String::as_str) == Some("t") {
                AccessMethodKind::Table
            } else {
                AccessMethodKind::Index
            },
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
    crate::pg_catalog::statement_settings()
        .get("session_authorization")
        .unwrap_or_default()
}

fn undefined(what: &str, name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("{what} \"{name}\" does not exist"),
    )
}

fn duplicate(what: &str, name: &str) -> SqlError {
    SqlError::new(
        SqlState::DUPLICATE_OBJECT,
        format!("{what} \"{name}\" already exists"),
    )
}

fn reserved_tablespace(name: &str) -> bool {
    name.starts_with("pg_")
}

fn language_exists(name: &str) -> bool {
    LANGUAGES.contains(&name) || crate::script_routines::ScriptLanguage::named(name).is_some()
}

pub(crate) fn run(
    writer: &mut dyn KeyValueWrite,
    command: &ObjectCommand,
) -> SqlResult<crate::session::QueryResult> {
    let mut done = crate::session::QueryResult::command(command.tag());
    match command {
        ObjectCommand::CreateAggregate {
            definition,
            or_replace,
        } => {
            crate::user_aggregates::create(writer, definition, *or_replace)?;
        }
        ObjectCommand::DropAggregate {
            aggregates,
            if_exists,
        } => {
            for (name, arguments) in aggregates {
                crate::user_aggregates::drop(writer, &name.text, arguments.as_deref(), *if_exists)?;
            }
        }
        ObjectCommand::CreateTablespace {
            name,
            owner,
            location,
        } => {
            if reserved_tablespace(&name.text) {
                return Err(SqlError::new(
                    SqlState::RESERVED_NAME,
                    format!("unacceptable tablespace name \"{}\"", name.text),
                )
                .with_detail("The prefix \"pg_\" is reserved for system tablespaces.")
                .at(name.position));
            }
            if !location.is_empty()
                && !location.starts_with('/')
                && !location.chars().nth(1).is_some_and(|second| second == ':')
            {
                return Err(SqlError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "tablespace location must be an absolute path",
                ));
            }
            let stored_key = key(TABLESPACE, &name.text);
            if writer.get(&stored_key)?.is_some() {
                return Err(duplicate("tablespace", &name.text).at(name.position));
            }
            let owner = owner.clone().unwrap_or_else(current_user);
            writer.put(&stored_key, &joined(&[&owner, location]))?;
        }
        ObjectCommand::AlterTablespace {
            name,
            rename_to,
            owner,
        } => {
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
                        return Err(SqlError::new(
                            SqlState::RESERVED_NAME,
                            format!("unacceptable tablespace name \"{new_name}\""),
                        ));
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
                return Ok(done.with_notice(format!(
                    "NOTICE:  tablespace \"{}\" does not exist, skipping",
                    name.text
                )));
            }
        }
        ObjectCommand::CreateLanguage { name, or_replace } => {
            if !language_exists(&name.text) {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("language \"{}\" is not available", name.text),
                )
                .with_hint("EggDB runs routines written in SQL, PL/pgSQL, PL/Python, PL/Perl, PL/Tcl, PL/v8 and PL/Lua, and WebAssembly functions.")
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
                    format!(
                        "transform for type {type_name} language \"{language}\" already exists"
                    ),
                ));
            }
            writer.put(
                &stored_key,
                &joined(&[
                    from_sql.as_deref().unwrap_or_default(),
                    to_sql.as_deref().unwrap_or_default(),
                ]),
            )?;
        }
        ObjectCommand::DropTransform {
            type_name,
            language,
            if_exists,
        } => {
            if !writer.delete(&key(TRANSFORM, &format!("{type_name}\0{language}")))? && !*if_exists
            {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "transform for type {type_name} language \"{language}\" does not exist"
                    ),
                ));
            }
        }
        ObjectCommand::CreateAccessMethod {
            name,
            kind,
            handler,
        } => {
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
            let builtin = [
                "heap", "btree", "hash", "gist", "gin", "spgist", "brin", "bloom",
            ];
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
        ObjectCommand::CreateOperator {
            symbol,
            left,
            right,
            function,
            commutator,
            negator,
        } => {
            if right.is_none() {
                return Err(SqlError::new(
                    SqlState::INVALID_FUNCTION_DEFINITION,
                    "operator right argument type must be specified",
                ));
            }
            let stored_key = key(
                OPERATOR,
                &operator_key(symbol, left.as_deref(), right.as_deref()),
            );
            if writer.get(&stored_key)?.is_some() {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_FUNCTION,
                    format!("operator {symbol} already exists"),
                ));
            }
            writer.put(
                &stored_key,
                &joined(&[
                    function,
                    commutator.as_deref().unwrap_or_default(),
                    negator.as_deref().unwrap_or_default(),
                ]),
            )?;
        }
        ObjectCommand::DropOperator {
            operators,
            if_exists,
        } => {
            for (symbol, left, right) in operators {
                let user = crate::operator_classes::class_with_operator(
                    &*writer,
                    symbol,
                    left.as_deref(),
                    right.as_deref(),
                )?;
                if let Some(class) = user {
                    return Err(SqlError::new(
                        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                        format!("cannot drop operator {symbol} because other objects depend on it"),
                    )
                    .with_detail(format!(
                        "operator class {} for access method {} depends on operator {symbol}",
                        class.name, class.method
                    ))
                    .with_hint("Drop the operator class first."));
                }
                if !writer.delete(&key(
                    OPERATOR,
                    &operator_key(symbol, left.as_deref(), right.as_deref()),
                ))? && !*if_exists
                {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_FUNCTION,
                        format!(
                            "operator does not exist: {} {symbol} {}",
                            left.as_deref().unwrap_or("NONE"),
                            right.as_deref().unwrap_or("NONE")
                        ),
                    ));
                }
            }
        }
        ObjectCommand::CreateOperatorClass {
            name,
            method,
            type_name,
            default,
            family,
            items,
            operators,
            functions,
        } => {
            let stored_key = key(OPERATOR_CLASS, &format!("{method}\0{}", name.text));
            if writer.get(&stored_key)?.is_some() {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!(
                        "operator class \"{}\" for access method \"{method}\" already exists",
                        name.text
                    ),
                ));
            }
            let class = crate::operator_classes::NewClass {
                name: &name.text,
                method,
                type_name,
                default: *default,
                operators,
                functions,
            };
            let comparison = crate::operator_classes::comparison_of(&*writer, &class)?;
            writer.put(
                &stored_key,
                &joined_class(&StoredOperatorClass {
                    name: name.text.clone(),
                    method: method.clone(),
                    type_name: type_name.clone(),
                    default: *default,
                    family: family.clone().unwrap_or_else(|| name.text.clone()),
                    items: items.clone(),
                    comparison,
                    operators: operators.clone(),
                    parts: crate::extension_indexes::functions_of(&*writer, &class)?,
                }),
            )?;
        }
        ObjectCommand::CreateOperatorFamily { name, method } => {
            let stored_key = key(OPERATOR_FAMILY, &format!("{method}\0{}", name.text));
            if writer.get(&stored_key)?.is_some() {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!(
                        "operator family \"{}\" for access method \"{method}\" already exists",
                        name.text
                    ),
                ));
            }
            writer.put(&stored_key, &joined(&[]))?;
        }
        ObjectCommand::AlterOperatorFamily { name, method } => {
            if writer
                .get(&key(OPERATOR_FAMILY, &format!("{method}\0{}", name.text)))?
                .is_none()
            {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "operator family \"{}\" does not exist for access method \"{method}\"",
                        name.text
                    ),
                ));
            }
        }
        ObjectCommand::DropOperatorClass {
            name,
            method,
            family,
            if_exists,
            cascade,
        } => {
            if !*family {
                for notice in
                    crate::operator_classes::release_class(writer, method, &name.text, *cascade)?
                {
                    done = done.with_notice(notice);
                }
            }
            let kind = if *family {
                OPERATOR_FAMILY
            } else {
                OPERATOR_CLASS
            };
            if !writer.delete(&key(kind, &format!("{method}\0{}", name.text)))? && !*if_exists {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "operator {} \"{}\" does not exist for access method \"{method}\"",
                        if *family { "family" } else { "class" },
                        name.text
                    ),
                ));
            }
        }
        ObjectCommand::CreateCast {
            source,
            target,
            function,
            method,
            context,
        } => {
            let stored_key = key(CAST, &format!("{target}\0{source}"));
            if writer.get(&stored_key)?.is_some() {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("cast from type {source} to type {target} already exists"),
                ));
            }
            writer.put(
                &stored_key,
                &joined(&[
                    function.as_deref().unwrap_or_default(),
                    method.code(),
                    context.code(),
                ]),
            )?;
        }
        ObjectCommand::DropCast {
            source,
            target,
            if_exists,
        } => {
            if !writer.delete(&key(CAST, &format!("{target}\0{source}")))? && !*if_exists {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("cast from type {source} to type {target} does not exist"),
                ));
            }
        }
        ObjectCommand::CreateConversion {
            name,
            source_encoding,
            target_encoding,
            function,
            default,
        } => {
            let stored_key = key(CONVERSION, &name.text);
            if writer.get(&stored_key)?.is_some() {
                return Err(duplicate("conversion", &name.text).at(name.position));
            }
            writer.put(
                &stored_key,
                &joined(&[
                    source_encoding,
                    target_encoding,
                    function,
                    if *default { "t" } else { "f" },
                ]),
            )?;
        }
        ObjectCommand::DropConversion { name, if_exists } => {
            if !writer.delete(&key(CONVERSION, &name.text))? && !*if_exists {
                return Err(undefined("conversion", &name.text).at(name.position));
            }
        }
        ObjectCommand::CreateCollation {
            name,
            if_not_exists,
            from,
            locale,
            provider,
            deterministic,
        } => {
            let stored_key = key(COLLATION, &name.text);
            if writer.get(&stored_key)?.is_some() || crate::collations::named(&name.text).is_some()
            {
                if *if_not_exists {
                    return Ok(done.with_notice(format!(
                        "NOTICE:  collation \"{}\" already exists, skipping",
                        name.text
                    )));
                }
                return Err(duplicate("collation", &name.text).at(name.position));
            }
            let (target, provider, deterministic) = match from {
                Some(from) => match collation_target(&*writer, from)? {
                    Some(found) => found,
                    None => return Err(undefined("collation", from)),
                },
                None => {
                    let locale = locale.clone().ok_or_else(|| {
                        SqlError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            "parameter \"locale\" must be specified",
                        )
                    })?;
                    let target = if matches!(
                        locale.as_str(),
                        "C" | "POSIX" | "c" | "posix" | "C.UTF-8" | "C.utf8"
                    ) {
                        "C".to_owned()
                    } else if crate::collations::named(&locale).is_some() {
                        locale
                    } else {
                        return Err(SqlError::new(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            format!("collation locale \"{locale}\" is not available"),
                        )
                        .with_hint("EggDB orders text by the Unicode root collation and the languages that use it (und, en, de, fr, it, pt, nl, ru, id), and by bytes for C and POSIX."));
                    };
                    (
                        target,
                        provider.clone().unwrap_or_else(|| "libc".to_owned()),
                        *deterministic,
                    )
                }
            };
            writer.put(
                &stored_key,
                &joined(&[&target, &provider, if deterministic { "t" } else { "f" }]),
            )?;
        }
        ObjectCommand::AlterCollation { name, rename_to } => {
            let stored_key = key(COLLATION, &name.text);
            let Some(stored) = writer.get(&stored_key)? else {
                return Err(undefined("collation", &name.text).at(name.position));
            };
            if let Some(new_name) = rename_to {
                let new_key = key(COLLATION, new_name);
                if writer.get(&new_key)?.is_some() {
                    return Err(duplicate("collation", new_name));
                }
                writer.delete(&stored_key)?;
                writer.put(&new_key, &stored)?;
            }
        }
        ObjectCommand::DropCollation { name, if_exists } => {
            if !writer.delete(&key(COLLATION, &name.text))? && !*if_exists {
                return Err(undefined("collation", &name.text).at(name.position));
            }
        }
        ObjectCommand::CreateRule {
            name,
            or_replace,
            event,
            table,
            text,
            ..
        } => {
            let stored_key = key(RULE, &format!("{}\0{}", table.text, name.text));
            if writer.get(&stored_key)?.is_some() && !*or_replace {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!(
                        "rule \"{}\" for relation \"{}\" already exists",
                        name.text, table.text
                    ),
                ));
            }
            writer.put(&stored_key, &joined(&[event.keyword(), text]))?;
        }
        ObjectCommand::DropRule {
            name,
            table,
            if_exists,
        } => {
            if !writer.delete(&key(RULE, &format!("{}\0{}", table.text, name.text)))? && !*if_exists
            {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "rule \"{}\" for relation \"{}\" does not exist",
                        name.text, table.text
                    ),
                ));
            }
        }
        ObjectCommand::CreateEndpoint {
            name,
            state,
            protocol,
            port,
            payload,
            owner,
            address,
        } => {
            let stored_key = key(ENDPOINT, &name.text.to_lowercase());
            if writer.get(&stored_key)?.is_some() {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("An endpoint named '{}' already exists.", name.text),
                )
                .with_vendor_code(7862));
            }
            let port = port.map_or_else(String::new, |port| port.to_string());
            let owner = owner.clone().unwrap_or_else(current_user);
            writer.put(
                &stored_key,
                &joined(&[
                    &name.text,
                    state,
                    protocol,
                    &port,
                    payload,
                    &owner,
                    address.as_deref().unwrap_or_default(),
                ]),
            )?;
        }
        ObjectCommand::AlterEndpoint {
            name,
            state,
            port,
            address,
        } => {
            let stored_key = key(ENDPOINT, &name.text.to_lowercase());
            let Some(stored) = writer.get(&stored_key)? else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("The endpoint '{}' does not exist.", name.text),
                )
                .with_vendor_code(7607));
            };
            let mut parts = split(&stored)?;
            parts.resize(7, String::new());
            if let Some(address) = address {
                parts[6] = address.clone();
            }
            if let Some(port) = port {
                parts[3] = port.to_string();
            }
            if let Some(state) = state {
                parts[1] = state.clone();
            }
            let borrowed: Vec<&str> = parts.iter().map(String::as_str).collect();
            writer.put(&stored_key, &joined(&borrowed))?;
        }
        ObjectCommand::CreateExtension {
            name,
            if_not_exists,
        } => {
            let stored_key = key(EXTENSION, &name.text);
            if writer.get(&stored_key)?.is_some() {
                if *if_not_exists {
                    return Ok(done.with_notice(format!(
                        "NOTICE:  extension \"{}\" already exists, skipping",
                        name.text
                    )));
                }
                return Err(duplicate("extension", &name.text).at(name.position));
            }
            writer.put(&stored_key, &joined(&[]))?;
        }
        ObjectCommand::DropExtension {
            names, if_exists, ..
        } => {
            let mut done = done;
            for name in names {
                if let Some(script) = crate::extensions::script_named(&name.text) {
                    return Err(crate::extensions::cannot_drop_script(script).at(name.position));
                }
                if writer.delete(&key(EXTENSION, &name.text))?
                    || crate::extensions::is_always_listed(&name.text)
                {
                    continue;
                }
                if !*if_exists {
                    return Err(undefined("extension", &name.text).at(name.position));
                }
                done = done.with_notice(format!(
                    "NOTICE:  extension \"{}\" does not exist, skipping",
                    name.text
                ));
            }
            return Ok(done);
        }
        ObjectCommand::AlterExtension { name, version } => {
            crate::extensions::check_update(&name.text, version.as_deref())
                .map_err(|error| error.at(name.position))?;
        }
        ObjectCommand::DropEndpoint { name } => {
            if !writer.delete(&key(ENDPOINT, &name.text.to_lowercase()))? {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("The endpoint '{}' does not exist.", name.text),
                )
                .with_vendor_code(7607));
            }
        }
    }
    Ok(done)
}

fn operator_key(symbol: &str, left: Option<&str>, right: Option<&str>) -> String {
    format!(
        "{symbol}\0{}\0{}",
        left.unwrap_or_default(),
        right.unwrap_or_default()
    )
}

/// A user operator: its argument types (`None` for a prefix operator's left) and function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredOperator {
    pub(crate) symbol: String,
    pub(crate) left: Option<String>,
    pub(crate) right: Option<String>,
    pub(crate) function: String,
    pub(crate) commutator: Option<String>,
    pub(crate) negator: Option<String>,
}

pub(crate) fn every_operator(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredOperator>> {
    Ok(entries(reader, OPERATOR)?
        .into_iter()
        .filter_map(|(name, parts)| {
            let mut pieces = name.split('\0');
            let symbol = pieces.next()?.to_owned();
            let left = pieces
                .next()
                .filter(|left| !left.is_empty())
                .map(str::to_owned);
            let right = pieces
                .next()
                .filter(|right| !right.is_empty())
                .map(str::to_owned);
            Some(StoredOperator {
                symbol,
                left,
                right,
                function: parts.first().cloned().unwrap_or_default(),
                commutator: parts.get(1).filter(|symbol| !symbol.is_empty()).cloned(),
                negator: parts.get(2).filter(|symbol| !symbol.is_empty()).cloned(),
            })
        })
        .collect())
}

/// The operator families made by a statement of their own, as `(name, access method)`.
pub(crate) fn every_operator_family(reader: &dyn KeyValueRead) -> SqlResult<Vec<(String, String)>> {
    Ok(entries(reader, OPERATOR_FAMILY)?
        .into_iter()
        .filter_map(|(key, _)| {
            let (method, name) = key.split_once('\0')?;
            Some((name.to_owned(), method.to_owned()))
        })
        .collect())
}

/// A user conversion between two encodings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredConversion {
    pub(crate) name: String,
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) function: String,
    pub(crate) default: bool,
}

pub(crate) fn every_conversion(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredConversion>> {
    Ok(entries(reader, CONVERSION)?
        .into_iter()
        .map(|(name, parts)| StoredConversion {
            name,
            source: parts.first().cloned().unwrap_or_default(),
            target: parts.get(1).cloned().unwrap_or_default(),
            function: parts.get(2).cloned().unwrap_or_default(),
            default: parts.get(3).map(String::as_str) == Some("t"),
        })
        .collect())
}

/// The names of the extensions `CREATE EXTENSION` recorded.
pub(crate) fn every_extension(reader: &dyn KeyValueRead) -> SqlResult<Vec<String>> {
    Ok(entries(reader, EXTENSION)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

/// A user transform; its functions are kept as `CREATE TRANSFORM` named them, with their
/// argument types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredTransform {
    pub(crate) type_name: String,
    pub(crate) language: String,
    pub(crate) from_sql: Option<String>,
    pub(crate) to_sql: Option<String>,
}

pub(crate) fn every_transform(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredTransform>> {
    let given = |parts: &[String], at: usize| {
        parts
            .get(at)
            .filter(|function| !function.is_empty())
            .cloned()
    };
    Ok(entries(reader, TRANSFORM)?
        .into_iter()
        .filter_map(|(key, parts)| {
            let (type_name, language) = key.split_once('\0')?;
            Some(StoredTransform {
                type_name: type_name.to_owned(),
                language: language.to_owned(),
                from_sql: given(&parts, 0),
                to_sql: given(&parts, 1),
            })
        })
        .collect())
}

/// An operator class or family, as `pg_opclass` and `pg_opfamily` list them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredOperatorClass {
    pub(crate) name: String,
    pub(crate) method: String,
    pub(crate) type_name: String,
    pub(crate) default: bool,
    pub(crate) family: String,
    pub(crate) items: String,
    /// The user's function its B-tree indexes are ordered by.
    pub(crate) comparison: Option<String>,
    /// Its operators, each with its strategy number.
    pub(crate) operators: Vec<(u16, String)>,
    /// The user's functions its inverted indexes are made with: the parts of a value, and the
    /// parts a condition asks for.
    pub(crate) parts: Option<(String, String)>,
}

fn joined_class(class: &StoredOperatorClass) -> Vec<u8> {
    let operators: Vec<String> = class
        .operators
        .iter()
        .map(|(strategy, symbol)| format!("{strategy} {symbol}"))
        .collect();
    joined(&[
        &class.type_name,
        if class.default { "t" } else { "f" },
        &class.family,
        &class.items,
        class.comparison.as_deref().unwrap_or_default(),
        &operators.join(","),
        class.parts.as_ref().map_or("", |(of_value, _)| of_value),
        class.parts.as_ref().map_or("", |(_, of_query)| of_query),
    ])
}

/// Puts `renamed` in place of the functions of a stored class that `is_renamed` picks.
pub(crate) fn rename_class_function(
    writer: &mut dyn KeyValueWrite,
    class: &StoredOperatorClass,
    is_renamed: &dyn Fn(&str) -> bool,
    renamed: &str,
) -> SqlResult<()> {
    let after = |function: &String| {
        if is_renamed(function) {
            renamed.to_owned()
        } else {
            function.clone()
        }
    };
    let changed = StoredOperatorClass {
        comparison: class.comparison.as_ref().map(after),
        parts: class
            .parts
            .as_ref()
            .map(|(of_value, of_query)| (after(of_value), after(of_query))),
        ..class.clone()
    };
    writer.put(
        &key(OPERATOR_CLASS, &format!("{}\0{}", class.method, class.name)),
        &joined_class(&changed),
    )
}

pub(crate) fn every_operator_class(
    reader: &dyn KeyValueRead,
) -> SqlResult<Vec<StoredOperatorClass>> {
    Ok(entries(reader, OPERATOR_CLASS)?
        .into_iter()
        .filter_map(|(name, parts)| {
            let (method, name) = name.split_once('\0')?;
            Some(StoredOperatorClass {
                name: name.to_owned(),
                method: method.to_owned(),
                type_name: parts.first().cloned().unwrap_or_default(),
                default: parts.get(1).map(String::as_str) == Some("t"),
                family: parts.get(2).cloned().unwrap_or_default(),
                items: parts.get(3).cloned().unwrap_or_default(),
                comparison: parts
                    .get(4)
                    .filter(|function| !function.is_empty())
                    .cloned(),
                operators: parts
                    .get(5)
                    .into_iter()
                    .flat_map(|operators| operators.split(','))
                    .filter_map(|operator| {
                        let (strategy, symbol) = operator.split_once(' ')?;
                        Some((strategy.parse().ok()?, symbol.to_owned()))
                    })
                    .collect(),
                parts: match (parts.get(6), parts.get(7)) {
                    (Some(of_value), Some(of_query))
                        if !of_value.is_empty() && !of_query.is_empty() =>
                    {
                        Some((of_value.clone(), of_query.clone()))
                    }
                    _ => None,
                },
            })
        })
        .collect())
}

/// A user cast, its types by OID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredCast {
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) function: String,
    pub(crate) method: String,
    pub(crate) context: String,
}

pub(crate) fn every_cast(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredCast>> {
    Ok(entries(reader, CAST)?
        .into_iter()
        .filter_map(|(name, parts)| {
            let (target, source) = name.split_once('\0')?;
            Some(StoredCast {
                source: source.to_owned(),
                target: target.to_owned(),
                function: parts.first().cloned().unwrap_or_default(),
                method: parts.get(1).cloned().unwrap_or_default(),
                context: parts.get(2).cloned().unwrap_or_default(),
            })
        })
        .collect())
}

/// A user collation and the linguistic collation it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredCollation {
    pub(crate) name: String,
    pub(crate) target: String,
    pub(crate) provider: String,
    pub(crate) deterministic: bool,
}

pub(crate) fn every_collation(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredCollation>> {
    Ok(entries(reader, COLLATION)?
        .into_iter()
        .map(|(name, parts)| StoredCollation {
            name,
            target: parts.first().cloned().unwrap_or_default(),
            provider: parts.get(1).cloned().unwrap_or_default(),
            deterministic: parts.get(2).map(String::as_str) != Some("f"),
        })
        .collect())
}

fn collation_target(
    reader: &dyn KeyValueRead,
    name: &str,
) -> SqlResult<Option<(String, String, bool)>> {
    if let Some(found) = every_collation(reader)?
        .into_iter()
        .find(|found| found.name == name)
    {
        return Ok(Some((found.target, found.provider, found.deterministic)));
    }
    if matches!(name, "C" | "POSIX" | "default" | "ucs_basic") {
        return Ok(Some(("C".to_owned(), "libc".to_owned(), true)));
    }
    Ok(crate::collations::named(name)
        .map(|collation| (name.to_owned(), "icu".to_owned(), collation.deterministic)))
}

/// A rule, as `pg_rules` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredRule {
    pub(crate) table: String,
    pub(crate) name: String,
    pub(crate) definition: String,
}

pub(crate) fn every_rule(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredRule>> {
    Ok(entries(reader, RULE)?
        .into_iter()
        .filter_map(|(name, parts)| {
            let (table, rule) = name.rsplit_once('\0')?;
            Some(StoredRule {
                table: table.to_owned(),
                name: rule.to_owned(),
                definition: parts.get(1).cloned().unwrap_or_default(),
            })
        })
        .collect())
}

pub(crate) fn rule_exists(reader: &dyn KeyValueRead, table: &str, name: &str) -> SqlResult<bool> {
    Ok(reader
        .get(&key(RULE, &format!("{table}\0{name}")))?
        .is_some())
}

/// The internal name of the trigger and trigger function a rule runs through.
pub(crate) fn rule_routine_name(table: &str, rule: &str) -> String {
    format!("eggdb_rule_{}_{}", crate::schemas::base_name(table), rule)
}

/// The statements that make `command`'s rule a row trigger, for a table or, with
/// `on_view`, a view; or that remove it.
pub(crate) fn rule_script(command: &ObjectCommand, on_view: bool) -> SqlResult<String> {
    let quote = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    match command {
        ObjectCommand::CreateRule {
            name,
            event,
            table,
            condition,
            instead,
            commands,
            ..
        } => {
            if *event == RuleEvent::Select {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "rules on SELECT are not supported",
                )
                .with_hint("Use a view, which is what a rule on SELECT makes."));
            }
            if on_view && !*instead {
                return Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "rules on a view must be DO INSTEAD rules",
                ));
            }
            let routine = rule_routine_name(&table.text, &name.text);
            let row = if *event == RuleEvent::Delete {
                "OLD"
            } else {
                "NEW"
            };
            let body: String = commands
                .iter()
                .map(|command| format!("    {command};\n"))
                .collect();
            let finish = if *instead && !on_view { "NULL" } else { row };
            let timing = if on_view {
                "INSTEAD OF"
            } else if *instead {
                "BEFORE"
            } else {
                "AFTER"
            };
            Ok(format!(
                "CREATE OR REPLACE FUNCTION {routine_name}() RETURNS trigger LANGUAGE plpgsql AS $eggdb_rule$\nBEGIN\n  IF {condition} THEN\n{body}    RETURN {finish};\n  END IF;\n  RETURN {row};\nEND\n$eggdb_rule$;\nDROP TRIGGER IF EXISTS {trigger} ON {table_name};\nCREATE TRIGGER {trigger} {timing} {event_name} ON {table_name} FOR EACH ROW EXECUTE FUNCTION {routine_name}()",
                routine_name = quote(&routine),
                condition = condition.as_deref().unwrap_or("TRUE"),
                trigger = quote(&routine),
                table_name = table.text,
                event_name = event.keyword(),
            ))
        }
        ObjectCommand::DropRule {
            name,
            table,
            if_exists,
        } => {
            let routine = rule_routine_name(&table.text, &name.text);
            let maybe = if *if_exists { " IF EXISTS" } else { "" };
            Ok(format!(
                "DROP TRIGGER{maybe} {trigger} ON {table_name};\nDROP FUNCTION{maybe} {trigger}()",
                trigger = quote(&routine),
                table_name = table.text,
            ))
        }
        _ => Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "not a rule command",
        )),
    }
}

/// The error for a user operator call nothing defines.
pub(crate) fn missing_operator(arguments: &[crate::ast::Expr]) -> SqlError {
    let symbol = match arguments.first().map(|first| &first.kind) {
        Some(crate::ast::ExprKind::Literal(crate::ast::Literal::String(symbol))) => symbol.as_str(),
        _ => "?",
    };
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("operator does not exist: {symbol}"))
        .with_hint("No operator matches the given name and argument types. You might need to add explicit type casts.")
}

/// Runs a cast to a type that has user casts: the user cast from the value's own type when
/// there is one, the built-in conversion otherwise.
pub(crate) fn user_cast(
    evaluator: &crate::eval::Evaluator<'_>,
    arguments: &[crate::ast::Expr],
) -> SqlResult<crate::types::Value> {
    use crate::ast::{Expr, ExprKind, Literal};
    let (Some(packed), Some(original)) = (arguments.get(1), arguments.get(2)) else {
        return Err(SqlError::new(
            SqlState::INTERNAL_ERROR,
            "a user cast lost its parts",
        ));
    };
    let ExprKind::Cast { expr, sql_type } = &original.kind else {
        return evaluator.eval(original, None);
    };
    let ExprKind::Literal(Literal::String(packed)) = &packed.kind else {
        return evaluator.eval(original, None);
    };
    let value = evaluator.eval(expr, None)?;
    let assignment = arguments.len() > 3;
    let constant = |value: crate::types::Value| Expr {
        kind: ExprKind::Constant {
            sql_type: value.sql_type(),
            value,
        },
        position: original.position,
    };
    let cast_to = |inner: Expr, target: crate::types::SqlType| Expr {
        kind: ExprKind::Cast {
            expr: Box::new(inner),
            sql_type: target,
        },
        position: original.position,
    };
    let own_type = value
        .sql_type()
        .map(|own| crate::pg_catalog::type_oid(own).to_string());
    for entry in packed.split('\u{1}').filter(|entry| !entry.is_empty()) {
        let mut fields = entry.split('\u{2}');
        let (Some(source), Some(function), Some(method), Some(routine)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if own_type.as_deref() != Some(source) {
            continue;
        }
        return match method {
            "f" if routine == "r" => evaluator.eval(
                &crate::routines::marked_call(
                    function.to_owned(),
                    vec![None],
                    vec![constant(value)],
                    original.position,
                ),
                None,
            ),
            "f" => evaluator.eval(
                &Expr {
                    kind: ExprKind::Function {
                        name: function.to_owned(),
                        arguments: vec![constant(value)],
                    },
                    position: original.position,
                },
                None,
            ),
            "i" => evaluator.eval(
                &cast_to(
                    cast_to(constant(value), crate::types::SqlType::Text),
                    *sql_type,
                ),
                None,
            ),
            _ => evaluator.eval(&cast_to(constant(value), *sql_type), None),
        };
    }
    if assignment {
        return Ok(value);
    }
    evaluator.eval(&cast_to(constant(value), *sql_type), None)
}

/// The packed list of `casts` a user cast call carries: source, function, method and whether
/// the function is a routine, per cast.
pub(crate) fn packed_casts(casts: &[(StoredCast, bool)]) -> String {
    casts
        .iter()
        .map(|(cast, routine)| {
            format!(
                "{}\u{2}{}\u{2}{}\u{2}{}\u{1}",
                cast.source,
                cast.function,
                cast.method,
                if *routine { "r" } else { "b" }
            )
        })
        .collect()
}

/// The type OID of the type named `name` as a catalog writes it; 0 when it names none.
pub(crate) fn type_oid_named(name: &str) -> u32 {
    type_named(name).map_or(0, crate::pg_catalog::type_oid)
}

/// The type `name` stands for in PostgreSQL's dialect, if there is one.
pub(crate) fn type_named(name: &str) -> Option<crate::types::SqlType> {
    let tokens = crate::lexer::tokenize_in(name, crate::Dialect::PostgreSql).ok()?;
    crate::parser::Parser::new(name, &tokens).sql_type().ok()
}

/// A SQL Server endpoint, as `sys.endpoints` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredEndpoint {
    pub(crate) name: String,
    pub(crate) state: String,
    pub(crate) protocol: String,
    pub(crate) port: Option<u16>,
    pub(crate) payload: String,
    pub(crate) owner: String,
    pub(crate) address: Option<String>,
}

const FIRST_USER_ENDPOINT_ID: u32 = 65_536;

impl StoredEndpoint {
    pub(crate) fn endpoint_id(&self) -> i64 {
        i64::from(crate::pg_catalog::hashed_oid(
            FIRST_USER_ENDPOINT_ID,
            &self.name.to_lowercase(),
        ))
    }
}

/// A SQL Server endpoint that clients connect to with T-SQL, started with `CREATE ENDPOINT`
/// or `ALTER ENDPOINT ... STATE = STARTED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsqlEndpoint {
    /// Its name.
    pub name: String,
    /// The TCP port it listens on.
    pub port: u16,
    /// The IP address its `LISTENER_IP` names, or `None` for `ALL`.
    pub address: Option<String>,
}

/// The started TCP endpoints for T-SQL that `reader` sees, by name.
///
/// # Errors
///
/// When the store cannot be read or an endpoint's record is damaged.
pub fn started_tsql_endpoints(reader: &dyn KeyValueRead) -> SqlResult<Vec<TsqlEndpoint>> {
    Ok(every_endpoint(reader)?
        .into_iter()
        .filter(|endpoint| {
            endpoint.state == "STARTED" && endpoint.protocol == "TCP" && endpoint.payload == "TSQL"
        })
        .filter_map(|endpoint| {
            Some(TsqlEndpoint {
                port: endpoint.port?,
                name: endpoint.name,
                address: endpoint.address,
            })
        })
        .collect())
}

pub(crate) fn every_endpoint(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredEndpoint>> {
    Ok(entries(reader, ENDPOINT)?
        .into_iter()
        .map(|(_, parts)| StoredEndpoint {
            name: parts.first().cloned().unwrap_or_default(),
            state: parts.get(1).cloned().unwrap_or_default(),
            protocol: parts.get(2).cloned().unwrap_or_default(),
            port: parts.get(3).and_then(|port| port.parse().ok()),
            payload: parts.get(4).cloned().unwrap_or_default(),
            owner: parts.get(5).cloned().unwrap_or_default(),
            address: parts.get(6).filter(|address| !address.is_empty()).cloned(),
        })
        .collect())
}
