use super::CatalogRelation;
use super::builtin_functions;
use super::oids::{self, OidRequest, Space};
use super::types::{RegKind, RegValue, split_object_name};
use crate::comments::StoredComment;
use crate::encoding::{
    SequenceDefinition, TableDefinition, ViewDefinition, prefix_end, schema_key,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::{Token, TokenKind};
use crate::pg_keywords::quote_ident;
use crate::routines::{NamedRoutines, ReturnType, RoutineDefinition, RoutineReturns};
use crate::settings::Settings;
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{SqlType, Value};
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

const SNAPSHOT_FUNCTIONS: [&str; 64] = [
    "has_language_privilege",
    "has_largeobject_privilege",
    "pg_get_userbyid",
    "pg_get_ruledef",
    "pg_get_statisticsobjdef_columns",
    "pg_opclass_is_visible",
    "pg_opfamily_is_visible",
    "shobj_description",
    "to_regtype",
    "to_regproc",
    "to_regprocedure",
    "to_regnamespace",
    "to_regrole",
    "format_type",
    "pg_collation_for",
    "get_ddl",
    "pg_partition_ancestors",
    "pg_partition_tree",
    "pg_partition_root",
    "has_table_privilege",
    "has_column_privilege",
    "has_any_column_privilege",
    "has_schema_privilege",
    "has_database_privilege",
    "has_sequence_privilege",
    "has_function_privilege",
    "has_type_privilege",
    "has_tablespace_privilege",
    "has_foreign_data_wrapper_privilege",
    "has_server_privilege",
    "has_parameter_privilege",
    "pg_has_role",
    "aclexplode",
    "acldefault",
    "makeaclitem",
    "aclitem",
    "pg_get_serial_sequence",
    "pg_get_functiondef",
    "pg_get_function_arguments",
    "pg_get_function_identity_arguments",
    "pg_get_function_result",
    "pg_function_is_visible",
    "to_regclass",
    "pg_table_is_visible",
    "pg_relation_is_publishable",
    "pg_type_is_visible",
    "pg_get_expr",
    "pg_get_constraintdef",
    "pg_get_indexdef",
    "pg_get_viewdef",
    "pg_get_triggerdef",
    "pg_get_partkeydef",
    "obj_description",
    "col_description",
    "regtype",
    "regnamespace",
    "regrole",
    "regproc",
    "regprocedure",
    "regoper",
    "regoperator",
    "regcollation",
    "regconfig",
    "regdictionary",
];

const SNAPSHOT_FUNCTION_INITIALS: [bool; 256] = initials(&SNAPSHOT_FUNCTIONS);

const fn initials(names: &[&str]) -> [bool; 256] {
    let mut table = [false; 256];
    let mut at = 0;
    while at < names.len() {
        let first = names[at].as_bytes()[0];
        table[first.to_ascii_lowercase() as usize] = true;
        table[first.to_ascii_uppercase() as usize] = true;
        at += 1;
    }
    table
}

fn names_snapshot_function(word: &str) -> bool {
    crate::server_functions::reads_catalog(word)
        || word
            .as_bytes()
            .first()
            .is_some_and(|first| SNAPSHOT_FUNCTION_INITIALS[usize::from(*first)])
            && SNAPSHOT_FUNCTIONS
                .iter()
                .any(|name| word.eq_ignore_ascii_case(name))
}

const SEQUENCE_FUNCTIONS: [&str; 3] = ["nextval", "currval", "setval"];

const CATALOG_TEXT_HINTS: [&str; 8] = [
    "reg",
    "pg_",
    "description",
    "privilege",
    "acl",
    "get_ddl",
    "_to_xml",
    "_and_xmlschema",
];

pub(crate) fn text_needs_catalog(text: &str) -> bool {
    CATALOG_TEXT_HINTS
        .iter()
        .any(|hint| contains_ignoring_ascii_case(text, hint))
        && crate::lexer::tokenize(text).is_ok_and(|tokens| mentions_catalog(&tokens))
}

fn contains_ignoring_ascii_case(text: &str, lowercase_part: &str) -> bool {
    text.as_bytes()
        .windows(lowercase_part.len())
        .any(|window| window.eq_ignore_ascii_case(lowercase_part.as_bytes()))
}

pub(crate) fn mentions_catalog(tokens: &[Token<'_>]) -> bool {
    let mut depth: usize = 0;
    let mut sequence_call_depths: Vec<usize> = Vec::new();
    let mut previous_sequence_function = false;
    for token in tokens {
        match &token.kind {
            TokenKind::LeftParen => {
                depth += 1;
                if previous_sequence_function {
                    sequence_call_depths.push(depth);
                }
            }
            TokenKind::RightParen => {
                if sequence_call_depths.last() == Some(&depth) {
                    sequence_call_depths.pop();
                }
                depth = depth.saturating_sub(1);
            }
            TokenKind::QuotedIdentifier(word)
                if matches!(
                    super::cast_type_named(word),
                    Some(crate::types::SqlType::Catalog(super::CatalogType::Reg(_)))
                ) && sequence_call_depths.is_empty() =>
            {
                return true;
            }
            TokenKind::Word(word) => {
                if names_snapshot_function(word) {
                    return true;
                }
                if word.eq_ignore_ascii_case("regclass") && sequence_call_depths.is_empty() {
                    return true;
                }
                previous_sequence_function = SEQUENCE_FUNCTIONS
                    .iter()
                    .any(|name| word.eq_ignore_ascii_case(name));
                continue;
            }
            _ => {}
        }
        previous_sequence_function = false;
    }
    false
}

struct Frame {
    wanted: bool,
    settings: Arc<Settings>,
    snapshot: Option<Rc<CatalogSnapshot>>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
thread_local! {
    pub(crate) static LOADS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    pub(crate) static BUILDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(crate) struct EnteredStatement {
    depth: usize,
}

impl Drop for EnteredStatement {
    fn drop(&mut self) {
        FRAMES.with(|frames| {
            if let Ok(mut frames) = frames.try_borrow_mut() {
                frames.truncate(self.depth);
            }
        });
    }
}

pub(crate) fn enter_statement(wanted: bool, settings: &Arc<Settings>) -> EnteredStatement {
    let frame = Frame {
        wanted,
        settings: Arc::clone(settings),
        snapshot: None,
    };
    let depth = FRAMES.with(|frames| match frames.try_borrow_mut() {
        Ok(mut frames) => {
            let depth = frames.len();
            frames.push(frame);
            depth
        }
        Err(_) => usize::MAX,
    });
    EnteredStatement { depth }
}

pub(crate) fn statement_settings() -> Arc<Settings> {
    FRAMES
        .with(|frames| {
            frames
                .try_borrow()
                .ok()
                .and_then(|frames| frames.last().map(|frame| Arc::clone(&frame.settings)))
        })
        .unwrap_or_default()
}

pub(crate) fn load_if_wanted(reader: &dyn KeyValueRead) -> SqlResult<()> {
    let wanted = FRAMES.with(|frames| {
        frames.try_borrow().ok().is_some_and(|frames| {
            frames
                .last()
                .is_some_and(|frame| frame.wanted && frame.snapshot.is_none())
        })
    });
    if wanted {
        snapshot_for(reader)?;
    }
    Ok(())
}

pub(crate) fn load_for_stored_expressions(reader: &dyn KeyValueRead) -> SqlResult<()> {
    if snapshot_missing() {
        snapshot_for(reader)?;
    }
    Ok(())
}

fn snapshot_missing() -> bool {
    FRAMES.with(|frames| {
        frames
            .try_borrow()
            .ok()
            .is_some_and(|frames| frames.last().is_some_and(|frame| frame.snapshot.is_none()))
    })
}

pub(crate) fn load_for_stored_text(reader: &dyn KeyValueRead, text: &str) -> SqlResult<()> {
    if snapshot_missing() && text_needs_catalog(text) {
        snapshot_for(reader)?;
    }
    Ok(())
}

pub(crate) fn load_for_tokens(reader: &dyn KeyValueRead, tokens: &[Token<'_>]) -> SqlResult<()> {
    crate::large_objects::want_pages(
        tokens.iter().any(|token| matches!(&token.kind, TokenKind::Word(word) if word.eq_ignore_ascii_case("pg_largeobject"))),
    );
    if snapshot_missing() && mentions_catalog(tokens) {
        snapshot_for(reader)?;
    }
    Ok(())
}

pub(crate) fn reload_if_loaded(reader: &dyn KeyValueRead) -> SqlResult<()> {
    let dropped = FRAMES.with(|frames| {
        frames.try_borrow_mut().ok().is_some_and(|mut frames| {
            frames
                .last_mut()
                .and_then(|frame| frame.snapshot.take())
                .is_some()
        })
    });
    if dropped {
        snapshot_for(reader)?;
    }
    Ok(())
}

pub(crate) fn snapshot_for(reader: &dyn KeyValueRead) -> SqlResult<Rc<CatalogSnapshot>> {
    if let Some(found) = current() {
        return Ok(found);
    }
    let identity = FRAMES.with(|frames| {
        frames.try_borrow().ok().and_then(|frames| {
            frames.last().map(|frame| {
                (
                    user_of(&frame.settings),
                    frame.settings.database.clone(),
                    Arc::clone(&frame.settings),
                )
            })
        })
    });
    let (user, database, settings) = identity.unwrap_or_else(|| {
        (
            "eggdb".to_owned(),
            "eggdb".to_owned(),
            Arc::new(Settings::default()),
        )
    });
    let loaded = Rc::new(CatalogSnapshot::load(reader, user, database, settings)?);
    FRAMES.with(|frames| {
        if let Ok(mut frames) = frames.try_borrow_mut()
            && let Some(frame) = frames.last_mut()
        {
            frame.snapshot = Some(Rc::clone(&loaded));
        }
    });
    Ok(loaded)
}

fn user_of(settings: &Settings) -> String {
    settings.get("session_authorization").unwrap_or_default()
}

pub(crate) fn session_is_superuser() -> bool {
    FRAMES.with(|frames| {
        frames
            .try_borrow()
            .ok()
            .and_then(|frames| {
                frames
                    .last()
                    .map(|frame| frame.settings.checked_role.is_none())
            })
            .unwrap_or(false)
    })
}

pub(crate) fn session_user() -> Option<String> {
    FRAMES.with(|frames| {
        frames
            .try_borrow()
            .ok()
            .and_then(|frames| frames.last().map(|frame| user_of(&frame.settings)))
    })
}

pub(crate) fn current() -> Option<Rc<CatalogSnapshot>> {
    FRAMES.with(|frames| {
        frames
            .try_borrow()
            .ok()
            .and_then(|frames| frames.last().and_then(|frame| frame.snapshot.clone()))
    })
}

pub(crate) fn require() -> SqlResult<Rc<CatalogSnapshot>> {
    current().ok_or_else(|| {
        SqlError::not_supported("the PostgreSQL catalog is not available in this statement")
            .with_hint("Name a catalog relation or function in the statement itself.")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelationKind {
    Table,
    View,
    Sequence,
    Index,
    Catalog,
}

impl RelationKind {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Table | Self::Catalog => "r",
            Self::View => "v",
            Self::Sequence => "S",
            Self::Index => "i",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IndexSource {
    Primary,
    Secondary(usize),
}

pub(crate) enum RelationSource {
    Table(Arc<TableDefinition>),
    View(Arc<ViewDefinition>),
    Sequence(Box<SequenceDefinition>),
    Index { table: usize, index: IndexSource },
    Catalog(CatalogRelation),
}

pub(crate) struct CompositeClass {
    pub(crate) class_oid: u32,
    pub(crate) type_oid: u32,
    pub(crate) namespace: u32,
    pub(crate) name: String,
}

pub(crate) struct RelationEntry {
    pub(crate) oid: u32,
    pub(crate) namespace: u32,
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) internal: String,
    pub(crate) kind: RelationKind,
    pub(crate) source: RelationSource,
}

impl CatalogSnapshot {
    /// Whether an index column of its type gets the class `name` without naming it.
    pub(crate) fn is_default_operator_class(&self, name: &str) -> bool {
        self.operator_classes
            .iter()
            .any(|class| class.default && class.name.rsplit('.').next() == Some(name))
    }

    /// The query of the materialized view `entry` is, if it is one.
    pub(crate) fn materialized_query(&self, entry: &RelationEntry) -> Option<&str> {
        entry.table()?;
        self.materialized_views
            .get(&crate::session::materialized_view_key_text(&entry.internal))
            .map(String::as_str)
    }

    pub(crate) fn is_populated(&self, entry: &RelationEntry) -> bool {
        self.unpopulated_views.is_empty()
            || !self
                .unpopulated_views
                .contains(&crate::session::materialized_view_key_text(&entry.internal))
    }
}

impl RelationEntry {
    pub(crate) fn table(&self) -> Option<&TableDefinition> {
        match &self.source {
            RelationSource::Table(table) => Some(table),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstraintSource {
    Primary,
    Unique(usize),
    Check(usize),
    Foreign(usize),
    /// An `EXCLUDE` constraint, by the place of its index in the table's indexes.
    Exclusion(usize),
    /// A column's `NOT NULL`, by the column's place.
    NotNull(usize),
}

impl ConstraintSource {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Primary => "p",
            Self::Unique(_) => "u",
            Self::Check(_) => "c",
            Self::Foreign(_) => "f",
            Self::Exclusion(_) => "x",
            Self::NotNull(_) => "n",
        }
    }

    /// The index of `table` that backs the constraint, when the rows aren't stored under its key.
    pub(crate) fn index_of(
        self,
        table: &TableDefinition,
    ) -> Option<&crate::encoding::IndexDefinition> {
        match self {
            Self::Unique(at) | Self::Exclusion(at) => table.indexes.get(at),
            _ => None,
        }
    }

    pub(crate) fn is_primary_key_of(self, table: &TableDefinition) -> bool {
        self == Self::Primary
            || self
                .index_of(table)
                .is_some_and(|index| index.computed.primary)
    }
}

pub(crate) struct ConstraintEntry {
    pub(crate) oid: u32,
    pub(crate) name: String,
    pub(crate) table: usize,
    pub(crate) index_relation: Option<usize>,
    pub(crate) source: ConstraintSource,
}

impl ConstraintEntry {
    pub(crate) fn is_deferrable(&self, table: &TableDefinition) -> bool {
        match self.source {
            ConstraintSource::Foreign(at) => {
                table.foreign_keys.get(at).is_some_and(|key| key.deferrable)
            }
            source => source
                .index_of(table)
                .is_some_and(|index| !index.is_immediate()),
        }
    }

    pub(crate) fn is_initially_deferred(&self, table: &TableDefinition) -> bool {
        match self.source {
            ConstraintSource::Foreign(_) => table.is_initially_deferred(&self.name),
            source => source.index_of(table).is_some_and(|index| {
                index.computed.deferral == crate::index_expressions::Deferral::InitiallyDeferred
            }),
        }
    }
}

pub(crate) struct DefaultEntry {
    pub(crate) oid: u32,
    pub(crate) table: usize,
    pub(crate) column: usize,
}

pub(crate) struct SchemaEntry {
    pub(crate) oid: u32,
    pub(crate) name: String,
    pub(crate) owner: u32,
}

pub(crate) struct TriggerEntry {
    pub(crate) oid: u32,
    pub(crate) relation: usize,
    pub(crate) table: String,
    pub(crate) definition: crate::triggers::TriggerDefinition,
}

pub(crate) struct RoutineEntry {
    pub(crate) oid: u32,
    pub(crate) namespace: u32,
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) definition: Arc<RoutineDefinition>,
}

pub(crate) struct PackageEntry {
    pub(crate) oid: u32,
    pub(crate) body_oid: u32,
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) stored: crate::plsql::StoredPackage,
}

pub(crate) struct CatalogSnapshot {
    pub(crate) user: String,
    pub(crate) database: String,
    pub(crate) settings: Arc<Settings>,
    pub(crate) path: Vec<String>,
    pub(crate) schemas: Vec<SchemaEntry>,
    pub(crate) relations: Vec<RelationEntry>,
    pub(crate) constraints: Vec<ConstraintEntry>,
    pub(crate) defaults: Vec<DefaultEntry>,
    pub(crate) comments: Vec<StoredComment>,
    pub(crate) triggers: Vec<TriggerEntry>,
    pub(crate) routines: Vec<RoutineEntry>,
    pub(crate) packages: Vec<PackageEntry>,
    relation_oids: HashMap<u32, usize>,
    relation_names: HashMap<(String, String), usize>,
    constraint_oids: HashMap<u32, usize>,
    schema_names: HashMap<String, usize>,
    tables: HashMap<String, usize>,
    index_entries: HashMap<(usize, IndexSource), usize>,
    rows: RefCell<HashMap<CatalogRelation, Rc<Vec<Vec<Value>>>>>,
    sqlserver: OnceCell<crate::sqlserver_catalog::SqlServerObjects>,
    pub(crate) user_types: Arc<crate::user_types::Registry>,
    pub(crate) partitions: crate::partitions::PartitionCatalog,
    pub(crate) inheritance: crate::inheritance::InheritanceCatalog,
    pub(crate) unlogged: std::collections::HashSet<String>,
    pub(crate) row_counts: std::collections::HashMap<String, u64>,
    pub(crate) column_statistics: crate::column_statistics::EveryColumnStatistics,
    pub(crate) extended_statistics:
        HashMap<String, Vec<crate::extended_statistics::ExtendedObject>>,
    pub(crate) materialized_views: HashMap<String, String>,
    pub(crate) unpopulated_views: std::collections::HashSet<String>,
    pub(crate) mysql_events: Vec<Vec<(String, Value)>>,
    pub(crate) event_triggers: Vec<Vec<(String, Value)>>,
    pub(crate) oracle_scheduler_jobs: Vec<Vec<(String, Value)>>,
    pub(crate) oracle_policies: Vec<Vec<(String, Value)>>,
    pub(crate) column_masks: Vec<crate::masking::ColumnMask>,
    pub(crate) redaction_policies: Vec<crate::redaction::RedactionPolicy>,
    pub(crate) key_vault: Option<crate::key_vault::VaultStatus>,
    pub(crate) database_key: Option<crate::encryption_commands::DatabaseKey>,
    pub(crate) keys: crate::sqlserver_keys::KeyCatalog,
    pub(crate) stored_roles: Vec<crate::roles::StoredRole>,
    pub(crate) role_accounts: HashMap<String, crate::roles::accounts::RoleAccount>,
    pub(crate) profiles: Vec<(String, crate::roles::accounts::PasswordPolicy)>,
    pub(crate) synonyms: Vec<crate::synonyms::StoredSynonym>,
    pub(crate) role_connection_limits: HashMap<String, u32>,
    pub(crate) publications: Vec<crate::publications::StoredPublication>,
    pub(crate) subscriptions: Vec<crate::subscriptions::StoredSubscription>,
    pub(crate) large_objects: Vec<crate::large_objects::StoredLargeObject>,
    pub(crate) large_object_pages: Vec<crate::large_objects::StoredPage>,
    pub(crate) tablespaces: Vec<crate::pg_objects::StoredTablespace>,
    pub(crate) access_methods: Vec<crate::pg_objects::StoredAccessMethod>,
    pub(crate) security_labels: Vec<crate::pg_objects::StoredLabel>,
    pub(crate) user_operators: Vec<crate::pg_objects::StoredOperator>,
    pub(crate) user_casts: Vec<crate::pg_objects::StoredCast>,
    pub(crate) user_collations: Vec<crate::pg_objects::StoredCollation>,
    pub(crate) operator_classes: Vec<crate::pg_objects::StoredOperatorClass>,
    pub(crate) rules: Vec<crate::pg_objects::StoredRule>,
    pub(crate) endpoints: Vec<crate::pg_objects::StoredEndpoint>,
    pub(crate) user_aggregates: Vec<crate::user_aggregates::AggregateDefinition>,
    pub(crate) grants: Vec<crate::roles::TableGrant>,
    pub(crate) column_grants: Vec<crate::roles::ColumnGrant>,
    pub(crate) access: crate::roles::AccessRecords,
    pub(crate) text_search: crate::text_search_catalog::CatalogEntries,
    pub(crate) composite_classes: Vec<CompositeClass>,
    pub(crate) row_types: HashMap<usize, u32>,
    pub(crate) replication_slots: Vec<crate::replication_slots::Slot>,
    pub(crate) replication_origins: Vec<crate::replication_origins::Origin>,
    pub(crate) extensions: Vec<String>,
    pub(crate) transforms: Vec<crate::pg_objects::StoredTransform>,
    pub(crate) foreign_servers: Vec<Vec<(String, Value)>>,
    pub(crate) foreign_tables: Vec<Vec<(String, Value)>>,
    foreign_options: Vec<(String, String, crate::foreign_tables::Options)>,
    /// The extensions that came as a WebAssembly module.
    pub(crate) module_extensions: Vec<crate::wasm_extensions::StoredExtension>,
    /// The newest capture sequence, which log positions count from.
    pub(crate) log_sequence: u64,
}

fn composite_class_request(type_oid: u32) -> OidRequest {
    OidRequest {
        kind: b'c',
        owner: STABLE_OWNER.to_owned(),
        name: format!("composite type {type_oid}"),
    }
}

const ROW_TYPE_SEED: u32 = 0x811c_9dc5;

fn row_type_oids(
    relations: &[RelationEntry],
    user_types: &crate::user_types::Registry,
) -> HashMap<usize, u32> {
    let first = crate::user_types::FIRST_USER_TYPE_OID;
    let span = u64::from(i32::MAX as u32 - first) + 1;
    let mut taken: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut row_types = HashMap::new();
    for (at, entry) in relations.iter().enumerate() {
        if !matches!(
            entry.source,
            RelationSource::Table(_) | RelationSource::View(_)
        ) {
            continue;
        }
        let hash = b"row type\xFF"
            .iter()
            .chain(entry.oid.to_be_bytes().iter())
            .fold(ROW_TYPE_SEED, |hash, &byte| {
                (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
            });
        let mut oid = first + (u64::from(hash) % span) as u32;
        while user_types.of_oid(oid).is_some() || !taken.insert(oid) {
            oid = if oid >= i32::MAX as u32 {
                first
            } else {
                oid + 1
            };
        }
        row_types.insert(at, oid);
    }
    row_types
}

fn user_schema_names(reader: &dyn KeyValueRead) -> SqlResult<Vec<String>> {
    let prefix = schema_key("");
    let mut names = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, _| {
            if let Some(name) = key
                .get(prefix.len()..)
                .and_then(|name| std::str::from_utf8(name).ok())
                && !name.is_empty()
            {
                names.push(name.to_owned());
            }
            Ok(true)
        },
    )?;
    Ok(names)
}

fn relation_request(entry: &PendingRelation) -> OidRequest {
    match &entry.stable_key {
        Some(key) => OidRequest {
            kind: entry.kind.code().as_bytes()[0],
            owner: STABLE_OWNER.to_owned(),
            name: key.clone(),
        },
        None => OidRequest {
            kind: entry.kind.code().as_bytes()[0],
            owner: entry.owner.clone(),
            name: entry.internal.clone(),
        },
    }
}

const STABLE_OWNER: &str = "\u{1}stable";

fn table_key(table: &TableDefinition) -> String {
    format!("table {}", table.id)
}

struct PendingRelation {
    schema: String,
    name: String,
    internal: String,
    kind: RelationKind,
    owner: String,
    source: RelationSource,
    stable_key: Option<String>,
}

fn implicit_identity_sequences(
    reader: &dyn KeyValueRead,
    pending: &[PendingRelation],
) -> Vec<PendingRelation> {
    let mut implicit: Vec<PendingRelation> = Vec::new();
    if crate::constraints::current_dialect() != crate::Dialect::PostgreSql {
        return implicit;
    }
    for entry in pending {
        let RelationSource::Table(table) = &entry.source else {
            continue;
        };
        for (index, column) in table.columns.iter().enumerate() {
            if table.identity_of(index).is_none() {
                continue;
            }
            let owned = (table.name.clone(), column.name.clone());
            let name = crate::sequences::implicit_sequence_name(&entry.name, &column.name);
            let taken = pending.iter().chain(implicit.iter()).any(|other| {
                other.schema == entry.schema && other.name == name
                    || matches!(&other.source, RelationSource::Sequence(sequence)
                        if sequence.owned_by.as_ref() == Some(&owned))
            });
            if taken {
                continue;
            }
            let sql_type = match column.sql_type {
                SqlType::SmallInt | SqlType::Integer => column.sql_type,
                _ => SqlType::BigInt,
            };
            let (low, high) =
                crate::encoding::integer_type_range(sql_type).unwrap_or((i64::MIN, i64::MAX));
            let seed = table.identity_seed();
            let furthest = crate::partition_dml::furthest_in_table(reader, table, index, seed)
                .ok()
                .flatten();
            let (min, max) = if seed.increment < 0 {
                (low, -1)
            } else {
                (1, high)
            };
            implicit.push(PendingRelation {
                schema: entry.schema.clone(),
                internal: crate::schemas::qualified(&entry.schema, &name),
                name,
                kind: RelationKind::Sequence,
                owner: String::new(),
                source: RelationSource::Sequence(Box::new(SequenceDefinition {
                    sql_type,
                    start: seed.seed,
                    increment: seed.increment,
                    min,
                    max,
                    cache: 1,
                    cycle: false,
                    last_value: furthest.unwrap_or(seed.seed),
                    is_called: furthest.is_some(),
                    owned_by: Some(owned),
                })),
                stable_key: Some(format!("identity sequence {index} of {}", table_key(table))),
            });
        }
    }
    implicit
}

impl CatalogSnapshot {
    fn load(
        reader: &dyn KeyValueRead,
        user: String,
        database: String,
        settings: Arc<Settings>,
    ) -> SqlResult<Self> {
        #[cfg(test)]
        LOADS.with(|loads| loads.set(loads.get() + 1));
        let path = crate::schemas::relation_path(reader)?;
        crate::user_types::ensure_loaded(reader)?;
        let user_types = crate::user_types::every_type(reader)?;
        let mut schema_names: Vec<String> = user_schema_names(reader)?;
        schema_names.sort();
        let schema_oids = oids::assign(
            Space::Namespace,
            &schema_names
                .iter()
                .map(|name| OidRequest {
                    kind: b'n',
                    owner: String::new(),
                    name: name.clone(),
                })
                .collect::<Vec<_>>(),
        );
        let mut schemas: Vec<SchemaEntry> = oids::SYSTEM_SCHEMAS
            .iter()
            .map(|(oid, name, owner)| SchemaEntry {
                oid: *oid,
                name: (*name).to_owned(),
                owner: *owner,
            })
            .collect();
        for (name, oid) in schema_names.into_iter().zip(schema_oids) {
            if !schemas.iter().any(|known| known.name == name) {
                schemas.push(SchemaEntry {
                    oid,
                    name,
                    owner: oids::SESSION_USER,
                });
            }
        }
        let schema_of = |internal: &str| crate::schemas::schema_of(internal).to_owned();
        let known = |schema: &str| schemas.iter().any(|known| known.name == schema);
        let mut pending: Vec<PendingRelation> = Vec::new();
        let mut tables = crate::indexes::every_table(reader)?;
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        for table in tables {
            let table = Arc::new(table);
            let schema = schema_of(&table.name);
            if !known(&schema) {
                continue;
            }
            let table_at = pending.len();
            let internal = table.name.clone();
            pending.push(PendingRelation {
                schema: schema.clone(),
                name: crate::schemas::base_name(&table.name).to_owned(),
                internal: internal.clone(),
                kind: RelationKind::Table,
                owner: String::new(),
                source: RelationSource::Table(Arc::clone(&table)),
                stable_key: Some(table_key(&table)),
            });
            if !table.primary_key.is_empty() {
                let name = table.primary_key_constraint_name();
                pending.push(PendingRelation {
                    schema: schema.clone(),
                    internal: crate::schemas::qualified(&schema, &name),
                    name,
                    kind: RelationKind::Index,
                    owner: internal.clone(),
                    source: RelationSource::Index {
                        table: table_at,
                        index: IndexSource::Primary,
                    },
                    stable_key: Some(format!("primary key of {}", table_key(&table))),
                });
            }
            for (position, index) in table.indexes.iter().enumerate() {
                pending.push(PendingRelation {
                    schema: schema.clone(),
                    internal: crate::schemas::qualified(&schema, &index.name),
                    name: index.name.clone(),
                    kind: RelationKind::Index,
                    owner: internal.clone(),
                    source: RelationSource::Index {
                        table: table_at,
                        index: IndexSource::Secondary(position),
                    },
                    stable_key: Some(format!("index {} of {}", index.id, table_key(&table))),
                });
            }
        }
        for view in crate::views::every_view(reader)? {
            if !known(crate::schemas::schema_of(&view.name)) {
                continue;
            }
            pending.push(PendingRelation {
                schema: schema_of(&view.name),
                name: crate::schemas::base_name(&view.name).to_owned(),
                internal: view.name.clone(),
                kind: RelationKind::View,
                owner: String::new(),
                source: RelationSource::View(Arc::new(view)),
                stable_key: None,
            });
        }
        for (name, sequence) in crate::sequences::every_sequence(reader)? {
            if !known(crate::schemas::schema_of(&name)) {
                continue;
            }
            pending.push(PendingRelation {
                schema: schema_of(&name),
                name: crate::schemas::base_name(&name).to_owned(),
                internal: name,
                kind: RelationKind::Sequence,
                owner: String::new(),
                source: RelationSource::Sequence(Box::new(sequence)),
                stable_key: None,
            });
        }
        let implicit = implicit_identity_sequences(reader, &pending);
        pending.extend(implicit);
        let composites: Vec<&crate::user_types::UserType> = user_types
            .types()
            .iter()
            .filter(|found| matches!(found.body, crate::user_types::TypeBody::Composite(_)))
            .collect();
        let mut requests: Vec<OidRequest> = pending.iter().map(relation_request).collect();
        requests.extend(
            composites
                .iter()
                .map(|found| composite_class_request(found.oid)),
        );
        let mut assigned = oids::assign(Space::Relation, &requests);
        let composite_oids = assigned.split_off(pending.len());
        let namespace_of = |schema: &str| {
            schemas
                .iter()
                .find(|known| known.name == schema)
                .map_or(oids::PUBLIC, |known| known.oid)
        };
        let mut relations: Vec<RelationEntry> = pending
            .into_iter()
            .zip(assigned)
            .map(|(entry, oid)| RelationEntry {
                oid,
                namespace: namespace_of(&entry.schema),
                schema: entry.schema,
                name: entry.name,
                internal: entry.internal,
                kind: entry.kind,
                source: entry.source,
            })
            .collect();
        for relation in CatalogRelation::every() {
            let schema = relation.schema();
            relations.push(RelationEntry {
                oid: relation.oid(),
                namespace: namespace_of(schema),
                schema: schema.to_owned(),
                name: relation.name().to_owned(),
                internal: crate::schemas::qualified(schema, relation.name()),
                kind: RelationKind::Catalog,
                source: RelationSource::Catalog(relation),
            });
        }
        let composite_classes: Vec<CompositeClass> = composites
            .iter()
            .zip(composite_oids)
            .map(|(found, class_oid)| CompositeClass {
                class_oid,
                type_oid: found.oid,
                namespace: namespace_of(crate::schemas::schema_of(&found.name)),
                name: crate::schemas::base_name(&found.name).to_owned(),
            })
            .collect();
        let row_types = row_type_oids(&relations, &user_types);
        let materialized_views = materialized_view_queries(reader, &relations)?;
        let unpopulated_views = unpopulated_view_keys(reader, &relations)?;
        let mysql_events = internal_rows(reader, &relations, "mysql_events")?;
        let event_triggers = internal_rows(reader, &relations, "pg_event_triggers")?;
        let foreign_servers = internal_rows(reader, &relations, "foreign_servers")?;
        let foreign_tables = internal_rows(reader, &relations, "foreign_tables")?;
        let foreign_options = internal_rows(reader, &relations, "foreign_options")?
            .into_iter()
            .filter_map(|row| {
                let mut texts = row.iter().map(|(_, value)| value.to_text());
                let (kind, object, options) = (texts.next()??, texts.next()??, texts.next()??);
                Some((kind, object, crate::foreign_tables::options_from(&options)))
            })
            .collect();
        let oracle_scheduler_jobs = internal_rows(reader, &relations, "oracle_scheduler_jobs")?;
        let oracle_policies = internal_rows(reader, &relations, "oracle_rls_policies")?;
        let mut snapshot = Self {
            user,
            database,
            settings,
            path,
            schemas,
            relations,
            constraints: Vec::new(),
            defaults: Vec::new(),
            comments: crate::comments::every_comment(reader)?,
            triggers: Vec::new(),
            routines: Vec::new(),
            packages: Vec::new(),
            relation_oids: HashMap::new(),
            relation_names: HashMap::new(),
            constraint_oids: HashMap::new(),
            schema_names: HashMap::new(),
            tables: HashMap::new(),
            index_entries: HashMap::new(),
            rows: RefCell::new(HashMap::new()),
            sqlserver: OnceCell::new(),
            user_types,
            partitions: crate::partitions::load(reader)?,
            inheritance: crate::inheritance::load(reader)?,
            unlogged: crate::table_settings::unlogged_tables(reader)?,
            row_counts: crate::statistics::every_row_count(reader)?,
            column_statistics: crate::statistics::every_column_statistics(reader)?,
            extended_statistics: crate::extended_statistics::every(reader)?,
            materialized_views,
            unpopulated_views,
            mysql_events,
            event_triggers,
            oracle_scheduler_jobs,
            oracle_policies,
            column_masks: crate::masking::every_mask(reader)?,
            redaction_policies: crate::redaction::every_policy(reader)?,
            key_vault: crate::key_vault::status(reader)?,
            database_key: crate::encryption_commands::database_key(reader)?,
            keys: crate::sqlserver_keys::KeyCatalog::load(reader)?,
            role_connection_limits: {
                let mut limits = HashMap::new();
                for role in crate::roles::stored_roles(reader)? {
                    let connections = crate::roles::role_limits(reader, &role.name)?.connections;
                    if connections > 0 {
                        limits.insert(role.name, connections);
                    }
                }
                limits
            },
            publications: crate::publications::every_publication(reader)?,
            subscriptions: crate::subscriptions::every(reader)?,
            large_objects: crate::large_objects::every_large_object(reader)?,
            large_object_pages: if crate::large_objects::pages_wanted() {
                crate::large_objects::every_page(reader)?
            } else {
                Vec::new()
            },
            tablespaces: crate::pg_objects::every_tablespace(reader)?,
            access_methods: crate::pg_objects::every_access_method(reader)?,
            security_labels: crate::pg_objects::every_label(reader)?,
            user_operators: crate::pg_objects::every_operator(reader)?,
            user_casts: crate::pg_objects::every_cast(reader)?,
            user_collations: crate::pg_objects::every_collation(reader)?,
            operator_classes: crate::pg_objects::every_operator_class(reader)?,
            rules: crate::pg_objects::every_rule(reader)?,
            endpoints: crate::pg_objects::every_endpoint(reader)?,
            user_aggregates: crate::user_aggregates::every(reader)?,
            stored_roles: crate::roles::stored_roles(reader)?,
            role_accounts: crate::roles::accounts::every(reader)?.into_iter().collect(),
            profiles: crate::roles::accounts::every_profile(reader)?,
            synonyms: crate::synonyms::every_synonym(reader)?,
            grants: crate::roles::every_grant(reader)?,
            column_grants: crate::roles::every_column_grant(reader)?,
            access: crate::roles::AccessRecords::load(reader)?,
            text_search: crate::text_search_catalog::Catalog::load(reader)?.entries(),
            composite_classes,
            row_types,
            replication_slots: crate::replication_slots::every(reader)?,
            replication_origins: crate::replication_origins::every(reader)?,
            extensions: crate::pg_objects::every_extension(reader)?,
            module_extensions: crate::wasm_extensions::every(reader)?,
            transforms: crate::pg_objects::every_transform(reader)?,
            foreign_servers,
            foreign_tables,
            foreign_options,
            log_sequence: crate::logical_decoding::log_sequence(reader)?,
        };
        snapshot.index_relations();
        snapshot.add_constraints_and_defaults();
        snapshot.add_triggers(crate::triggers::every_trigger(reader)?);
        snapshot.add_routines(crate::routines::every_routine(reader)?);
        snapshot.add_packages(crate::plsql::every_package(reader)?);
        Ok(snapshot)
    }

    fn add_packages(&mut self, stored: Vec<(String, crate::plsql::StoredPackage)>) {
        let requests: Vec<OidRequest> = stored
            .iter()
            .flat_map(|(internal, _)| {
                b"PB".map(|kind| OidRequest {
                    kind,
                    owner: String::new(),
                    name: internal.clone(),
                })
            })
            .collect();
        let mut assigned = oids::assign(Space::Package, &requests).into_iter();
        for (internal, stored) in stored {
            let oid = assigned.next().unwrap_or(0);
            let body_oid = assigned.next().unwrap_or(0);
            let schema = crate::schemas::schema_of(&internal).to_owned();
            if self.schema_named(&schema).is_none() {
                continue;
            }
            self.packages.push(PackageEntry {
                oid,
                body_oid,
                schema,
                name: crate::schemas::base_name(&internal).to_owned(),
                stored,
            });
        }
    }

    fn add_routines(&mut self, named: Vec<NamedRoutines>) {
        let mut assigned = oids::assign(Space::Routine, &routine_requests(&named)).into_iter();
        for listed in named {
            let schema = crate::schemas::schema_of(&listed.name).to_owned();
            let namespace = self.schema_named(&schema).map(|entry| entry.oid);
            for definition in listed.routines {
                let oid = assigned.next().unwrap_or(0);
                let Some(namespace) = namespace else {
                    continue;
                };
                self.routines.push(RoutineEntry {
                    oid,
                    namespace,
                    schema: schema.clone(),
                    name: crate::schemas::base_name(&listed.name).to_owned(),
                    definition,
                });
            }
        }
    }

    fn add_triggers(&mut self, stored: Vec<crate::triggers::TableTriggers>) {
        let owners: HashMap<&str, usize> = self
            .relations
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry.kind, RelationKind::Table | RelationKind::View))
            .map(|(at, entry)| (entry.internal.as_str(), at))
            .collect();
        let mut pending = Vec::new();
        for listed in stored {
            let Some(&relation) = owners.get(listed.table.as_str()) else {
                continue;
            };
            for definition in listed.triggers {
                pending.push((relation, definition));
            }
        }
        let requests: Vec<OidRequest> = pending
            .iter()
            .map(|(relation, definition)| OidRequest {
                kind: b'T',
                owner: self.relations[*relation].internal.clone(),
                name: definition.name.clone(),
            })
            .collect();
        let assigned = oids::assign(Space::Trigger, &requests);
        self.triggers = pending
            .into_iter()
            .zip(assigned)
            .map(|((relation, definition), oid)| TriggerEntry {
                oid,
                relation,
                table: self.relations[relation].internal.clone(),
                definition,
            })
            .collect();
    }

    fn index_relations(&mut self) {
        for (at, entry) in self.relations.iter().enumerate() {
            self.relation_oids.insert(entry.oid, at);
            self.relation_names
                .entry((entry.schema.clone(), entry.name.clone()))
                .or_insert(at);
            if entry.kind == RelationKind::Table {
                self.tables.insert(entry.internal.clone(), at);
            }
            if let RelationSource::Index { table, index } = entry.source {
                self.index_entries.insert((table, index), at);
            }
        }
        for (at, schema) in self.schemas.iter().enumerate() {
            self.schema_names.insert(schema.name.clone(), at);
        }
    }

    fn add_constraints_and_defaults(&mut self) {
        let mut pending: Vec<(OidRequest, String, usize, Option<usize>, ConstraintSource)> =
            Vec::new();
        let mut defaults: Vec<(OidRequest, usize, usize)> = Vec::new();
        for (at, entry) in self.relations.iter().enumerate() {
            if let RelationSource::View(view) = &entry.source {
                for (column_at, _) in &view.column_defaults {
                    if let Some(column) = view.columns.get(*column_at) {
                        defaults.push((
                            OidRequest {
                                kind: b'd',
                                owner: entry.internal.clone(),
                                name: column.name.clone(),
                            },
                            at,
                            *column_at,
                        ));
                    }
                }
            }
            let Some(table) = entry.table() else {
                continue;
            };
            let index_relation = |wanted: IndexSource| self.index_relation(at, wanted);
            let mut add = |kind: u8, name: String, index: Option<usize>, source| {
                pending.push((
                    OidRequest {
                        kind,
                        owner: entry.internal.clone(),
                        name: name.clone(),
                    },
                    name,
                    at,
                    index,
                    source,
                ));
            };
            if !table.primary_key.is_empty() {
                add(
                    b'p',
                    table.primary_key_constraint_name(),
                    index_relation(IndexSource::Primary),
                    ConstraintSource::Primary,
                );
            }
            for (position, index) in table.indexes.iter().enumerate() {
                if (index.unique || index.computed.without_overlaps)
                    && index.backs_unique_constraint
                {
                    add(
                        if index.computed.primary { b'p' } else { b'u' },
                        index.name.clone(),
                        index_relation(IndexSource::Secondary(position)),
                        ConstraintSource::Unique(position),
                    );
                } else if index.is_exclusion() {
                    add(
                        b'x',
                        index.name.clone(),
                        index_relation(IndexSource::Secondary(position)),
                        ConstraintSource::Exclusion(position),
                    );
                }
            }
            for (position, check) in table.checks.iter().enumerate() {
                add(
                    b'c',
                    check.name.clone(),
                    None,
                    ConstraintSource::Check(position),
                );
            }
            for (position, key) in table.foreign_keys.iter().enumerate() {
                add(
                    b'f',
                    key.name.clone(),
                    None,
                    ConstraintSource::Foreign(position),
                );
            }
            for (column_at, column) in table.columns.iter().enumerate() {
                if let Some(name) = table.not_null_name(column_at) {
                    add(b'n', name, None, ConstraintSource::NotNull(column_at));
                }
                if (column.default.is_some() || table.is_generated(column_at))
                    && table.identity_of(column_at).is_none()
                {
                    defaults.push((
                        OidRequest {
                            kind: b'd',
                            owner: entry.internal.clone(),
                            name: column.name.clone(),
                        },
                        at,
                        column_at,
                    ));
                }
            }
        }
        let requests: Vec<OidRequest> = pending
            .iter()
            .map(|(request, ..)| OidRequest {
                kind: request.kind,
                owner: request.owner.clone(),
                name: request.name.clone(),
            })
            .collect();
        let constraint_oids = oids::assign(Space::Constraint, &requests);
        for ((_, name, table, index_relation, source), oid) in
            pending.into_iter().zip(constraint_oids)
        {
            self.constraint_oids.insert(oid, self.constraints.len());
            self.constraints.push(ConstraintEntry {
                oid,
                name,
                table,
                index_relation,
                source,
            });
        }
        let default_requests: Vec<OidRequest> = defaults
            .iter()
            .map(|(request, ..)| OidRequest {
                kind: request.kind,
                owner: request.owner.clone(),
                name: request.name.clone(),
            })
            .collect();
        let default_oids = oids::assign(Space::AttrDef, &default_requests);
        self.defaults = defaults
            .into_iter()
            .zip(default_oids)
            .map(|((_, table, column), oid)| DefaultEntry { oid, table, column })
            .collect();
    }

    pub(crate) fn relation(&self, oid: u32) -> Option<&RelationEntry> {
        self.relation_oids
            .get(&oid)
            .and_then(|&at| self.relations.get(at))
    }

    pub(crate) fn index_relation(&self, table: usize, index: IndexSource) -> Option<usize> {
        self.index_entries.get(&(table, index)).copied()
    }

    pub(crate) fn relation_index(&self, oid: u32) -> Option<usize> {
        self.relation_oids.get(&oid).copied()
    }

    pub(crate) fn trigger(&self, oid: u32) -> Option<&TriggerEntry> {
        self.triggers.iter().find(|trigger| trigger.oid == oid)
    }

    pub(crate) fn routine(&self, oid: u32) -> Option<&RoutineEntry> {
        self.routines.iter().find(|routine| routine.oid == oid)
    }

    pub(crate) fn routine_is_visible(&self, routine: &RoutineEntry) -> bool {
        self.search_order()
            .find(|schema| {
                self.routines
                    .iter()
                    .any(|other| other.name == routine.name && other.schema == *schema)
            })
            .is_some_and(|schema| schema == routine.schema)
    }

    pub(crate) fn routines_named(&self, schema: Option<&str>, name: &str) -> Vec<&RoutineEntry> {
        match schema {
            Some(schema) => self.routines_in(schema, name),
            None => self
                .search_order()
                .map(|schema| self.routines_in(schema, name))
                .find(|found| !found.is_empty())
                .unwrap_or_default(),
        }
    }

    fn routines_in(&self, schema: &str, name: &str) -> Vec<&RoutineEntry> {
        self.routines
            .iter()
            .filter(|routine| routine.name == name && routine.schema == schema)
            .collect()
    }

    pub(crate) fn trigger_function_oid(&self, written: &str) -> u32 {
        let (schema, name) = match written.split_once('.') {
            Some((schema, name)) => (Some(schema), name),
            None => (None, written),
        };
        self.routines_named(schema, name)
            .into_iter()
            .find(|routine| {
                routine.definition.input_types().is_empty()
                    && routine.definition.returns == RoutineReturns::One(ReturnType::Trigger)
            })
            .map_or(0, |routine| routine.oid)
    }

    pub(crate) fn has_triggers(&self, relation: usize) -> bool {
        self.triggers
            .iter()
            .any(|trigger| trigger.relation == relation)
    }

    pub(crate) fn partition_key_definition(&self, oid: u32) -> Option<String> {
        let table = self.relation(oid)?.table()?;
        let key = self.partitions.key_of(&table.name)?;
        Some(crate::partitions::key_definition(key))
    }

    pub(crate) fn partition_bound_definition(&self, table: &TableDefinition) -> Option<String> {
        let (parent, bound) = self.partitions.parent_of(&table.name)?;
        let parent = self
            .table_named(parent)
            .and_then(|at| self.relations.get(at))
            .and_then(RelationEntry::table)?;
        let key = self.partitions.key_of(&parent.name)?;
        let numeric = crate::partitions::numeric_key_columns(parent, key);
        Some(crate::partitions::bound_definition(bound, &numeric))
    }

    pub(crate) fn table_named(&self, internal: &str) -> Option<usize> {
        self.tables.get(internal).copied()
    }

    pub(crate) fn table_oid(&self, internal: &str) -> Option<u32> {
        self.table_named(internal)
            .and_then(|at| self.relations.get(at))
            .map(|entry| entry.oid)
    }

    pub(crate) fn constraint(&self, oid: u32) -> Option<&ConstraintEntry> {
        self.constraint_oids
            .get(&oid)
            .and_then(|&at| self.constraints.get(at))
    }

    pub(crate) fn schema(&self, oid: u32) -> Option<&SchemaEntry> {
        self.schemas.iter().find(|schema| schema.oid == oid)
    }

    /// Whether `CREATE EXTENSION` made `extension` part of this database, or it always is.
    pub(crate) fn has_extension(&self, extension: &crate::extensions::Described) -> bool {
        crate::extensions::is_installed(extension, &self.extensions, &|schema| {
            self.schema_named(schema).is_some()
        })
    }

    /// The foreign objects of `kind` (see [`crate::foreign_tables::kind`]) with their options.
    pub(crate) fn foreign_objects<'s>(
        &'s self,
        kind: &'s str,
    ) -> impl Iterator<Item = (&'s str, &'s [(String, String)])> {
        self.foreign_options
            .iter()
            .filter(move |(known, _, _)| known == kind)
            .map(|(_, object, options)| (object.as_str(), options.as_slice()))
    }

    /// The options of the foreign object `object` of `kind`.
    pub(crate) fn foreign_options_of(&self, kind: &str, object: &str) -> &[(String, String)] {
        self.foreign_options
            .iter()
            .find(|(known, name, _)| known == kind && name == object)
            .map_or(&[], |(_, _, options)| options.as_slice())
    }

    /// The server the foreign table `internal` reads from; `None` for every other relation.
    pub(crate) fn foreign_server_of(&self, internal: &str) -> Option<String> {
        let text = |row: &[(String, Value)], name: &str| {
            row.iter()
                .find(|(column, _)| column == name)
                .and_then(|(_, value)| value.to_text())
        };
        self.foreign_tables
            .iter()
            .find(|table| text(table, "name").as_deref() == Some(internal))
            .and_then(|table| text(table, "server"))
    }

    /// The type a table's rows have, or a type a user made, called `name`.
    pub(super) fn type_named(&self, schema: Option<&str>, name: &str) -> Option<u32> {
        self.user_types
            .resolve(schema, name)
            .map(|found| found.oid)
            .or_else(|| {
                let at = self.find_relation(schema, name)?;
                self.row_types.get(&at).copied()
            })
    }

    fn row_type_name(&self, oid: u32) -> Option<String> {
        self.row_types
            .iter()
            .find(|(_, type_oid)| **type_oid == oid)
            .map(|(&at, _)| self.display_name(at))
    }

    pub(crate) fn schema_named(&self, name: &str) -> Option<&SchemaEntry> {
        self.schema_names
            .get(name)
            .and_then(|&at| self.schemas.get(at))
    }

    pub(super) fn search_order(&self) -> impl Iterator<Item = &str> {
        std::iter::once(crate::schemas::CATALOG_SCHEMA).chain(self.path.iter().map(String::as_str))
    }

    pub(crate) fn find_relation(&self, schema: Option<&str>, name: &str) -> Option<usize> {
        match schema {
            Some(schema) => self
                .relation_names
                .get(&(schema.to_owned(), name.to_owned()))
                .copied(),
            None => self.search_order().find_map(|schema| {
                self.relation_names
                    .get(&(schema.to_owned(), name.to_owned()))
                    .copied()
            }),
        }
    }

    pub(crate) fn is_visible(&self, at: usize) -> bool {
        let Some(entry) = self.relations.get(at) else {
            return false;
        };
        self.find_relation(None, &entry.name) == Some(at)
    }

    pub(crate) fn display_name(&self, at: usize) -> String {
        let Some(entry) = self.relations.get(at) else {
            return String::new();
        };
        if self.is_visible(at) {
            quote_ident(&entry.name)
        } else {
            format!(
                "{}.{}",
                quote_ident(&entry.schema),
                quote_ident(&entry.name)
            )
        }
    }

    pub(crate) fn qualified_name(&self, at: usize) -> String {
        self.relations.get(at).map_or_else(String::new, |entry| {
            format!(
                "{}.{}",
                quote_ident(&entry.schema),
                quote_ident(&entry.name)
            )
        })
    }

    pub(crate) fn display_internal(&self, internal: &str) -> String {
        match self.find_internal(internal) {
            Some(at) => self.display_name(at),
            None => crate::schemas::display(internal),
        }
    }

    pub(crate) fn find_internal(&self, internal: &str) -> Option<usize> {
        let schema = crate::schemas::schema_of(internal);
        let name = crate::schemas::base_name(internal);
        self.find_relation(Some(schema), name)
    }

    pub(crate) fn role_name(&self, oid: u32) -> Option<String> {
        if oid == oids::SESSION_USER {
            return Some(self.user.clone());
        }
        oids::PREDEFINED_ROLES
            .iter()
            .find(|(found, _)| *found == oid)
            .map(|(_, name)| (*name).to_owned())
            .or_else(|| {
                self.stored_roles
                    .iter()
                    .find(|role| super::server_relations::role_oid_of(self, &role.name) == oid)
                    .map(|role| role.name.clone())
            })
    }

    pub(crate) fn sqlserver_objects(&self) -> &crate::sqlserver_catalog::SqlServerObjects {
        self.sqlserver
            .get_or_init(|| crate::sqlserver_catalog::SqlServerObjects::build(self))
    }

    pub(crate) fn rows(&self, relation: CatalogRelation) -> SqlResult<Rc<Vec<Vec<Value>>>> {
        if let Some(found) = self
            .rows
            .try_borrow()
            .ok()
            .and_then(|rows| rows.get(&relation).cloned())
        {
            return Ok(found);
        }
        #[cfg(test)]
        BUILDS.with(|builds| builds.set(builds.get() + 1));
        let built = Rc::new(super::relations::build(self, relation)?);
        if let Ok(mut rows) = self.rows.try_borrow_mut() {
            rows.insert(relation, Rc::clone(&built));
        }
        Ok(built)
    }
}

fn routine_requests(named: &[NamedRoutines]) -> Vec<OidRequest> {
    named
        .iter()
        .flat_map(|listed| {
            listed.routines.iter().map(|routine| OidRequest {
                kind: b'P',
                owner: listed.name.clone(),
                name: routine.identity(),
            })
        })
        .collect()
}

pub(crate) fn routine_oid(
    reader: &dyn KeyValueRead,
    definition: &RoutineDefinition,
) -> SqlResult<u32> {
    let named = crate::routines::every_routine(reader)?;
    let assigned = oids::assign(Space::Routine, &routine_requests(&named));
    let identity = definition.identity();
    Ok(named
        .iter()
        .flat_map(|listed| listed.routines.iter().map(move |routine| (listed, routine)))
        .zip(assigned)
        .find(|((listed, routine), _)| {
            listed.name == definition.name && routine.identity() == identity
        })
        .map_or(0, |(_, oid)| oid))
}

fn missing(state: SqlState, what: &str, text: &str) -> SqlError {
    SqlError::new(state, format!("{what} \"{text}\" does not exist"))
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

pub(crate) fn names_non_sequence_relation(reader: &dyn KeyValueRead, name: &str) -> bool {
    let Ok(snapshot) = snapshot_for(reader) else {
        return false;
    };
    let found = if crate::schemas::is_qualified(name) {
        snapshot.find_internal(name)
    } else {
        snapshot.find_relation(None, name)
    };
    found
        .and_then(|at| snapshot.relations.get(at))
        .is_some_and(|entry| entry.kind != RelationKind::Sequence)
}

pub(crate) fn reg_from_text(kind: RegKind, text: &str) -> SqlResult<RegValue> {
    if is_number(text) {
        let oid = super::types::parse_identifier(text, "oid")?;
        return Ok(reg_from_oid(kind, oid));
    }
    if text.trim() == "-" {
        return Ok(reg_from_oid(kind, 0));
    }
    let found = |oid: u32| RegValue {
        kind,
        oid,
        name: String::new(),
    };
    let reg = match kind {
        RegKind::Type => found(super::types::regtype_oid(text)?),
        RegKind::Procedure => found(procedure_oid(text)?),
        RegKind::Proc => {
            let (schema, name) = split_object_name(text, kind)?;
            let known = schema
                .as_deref()
                .is_none_or(|schema| schema == crate::schemas::CATALOG_SCHEMA);
            let mut builtin = builtin_functions::named(&name).filter(|_| known);
            match (builtin.next(), builtin.next()) {
                (Some(_), Some(_)) => return Err(ambiguous("function", text)),
                (Some(only), None) => found(only.oid),
                (None, _) => found(user_routine_oid(schema.as_deref(), &name, text)?),
            }
        }
        RegKind::Oper => found(super::object_names::operator_oid(text)?),
        RegKind::Operator => found(super::object_names::operator_with_operands_oid(text)?),
        RegKind::Collation | RegKind::Config | RegKind::Dictionary => {
            let (schema, name) = split_object_name(text, kind)?;
            found(super::object_names::named_object_oid(
                &*require()?,
                kind,
                schema.as_deref(),
                &name,
            )?)
        }
        RegKind::Class | RegKind::Namespace | RegKind::Role => {
            let (schema, name) = split_object_name(text, kind)?;
            let snapshot = require()?;
            match kind {
                RegKind::Class => {
                    let at = snapshot
                        .find_relation(schema.as_deref(), &name)
                        .ok_or_else(|| {
                            let shown = match &schema {
                                Some(schema) => format!("{schema}.{name}"),
                                None => name.clone(),
                            };
                            missing(SqlState::UNDEFINED_TABLE, "relation", &shown)
                        })?;
                    found(snapshot.relations[at].oid)
                }
                RegKind::Namespace => {
                    let schema_entry = snapshot
                        .schema_named(&name)
                        .filter(|_| schema.is_none())
                        .ok_or_else(|| missing(SqlState::INVALID_SCHEMA_NAME, "schema", &name))?;
                    found(schema_entry.oid)
                }
                _ => {
                    let known = name == snapshot.user
                        || oids::PREDEFINED_ROLES.iter().any(|(_, role)| *role == name)
                        || snapshot.stored_roles.iter().any(|role| role.name == name);
                    if schema.is_some() || !known {
                        return Err(missing(SqlState::UNDEFINED_OBJECT, "role", &name));
                    }
                    let oid = super::server_relations::role_oid_of(&snapshot, &name);
                    found(oid)
                }
            }
        }
    };
    Ok(reg_from_oid(kind, reg.oid))
}

fn user_routine_oid(schema: Option<&str>, name: &str, text: &str) -> SqlResult<u32> {
    let snapshot = current();
    let named = snapshot
        .as_ref()
        .map(|snapshot| snapshot.routines_named(schema, name))
        .unwrap_or_default();
    match named.as_slice() {
        [only] => Ok(only.oid),
        [] => Err(missing(SqlState::UNDEFINED_FUNCTION, "function", text)),
        _ => Err(ambiguous("function", text)),
    }
}

pub(super) fn ambiguous(what: &str, text: &str) -> SqlError {
    SqlError::new(
        SqlState::AMBIGUOUS_FUNCTION,
        format!("more than one {what} named \"{text}\""),
    )
}

pub(super) fn argument_list(text: &str) -> SqlResult<(String, Vec<String>)> {
    let Some(open) = text.find('(') else {
        return Err(SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("expected a left parenthesis in \"{}\"", text.trim()),
        ));
    };
    let name = text[..open].trim().to_owned();
    let inside = text[open + 1..].trim_end();
    let Some(inside) = inside.strip_suffix(')') else {
        return Err(SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("expected a right parenthesis in \"{}\"", text.trim()),
        ));
    };
    let mut arguments = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for character in inside.chars() {
        match character {
            '(' => {
                depth += 1;
                current.push(character);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push(character);
            }
            ',' if depth == 0 => {
                arguments.push(std::mem::take(&mut current).trim().to_owned());
            }
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() || !arguments.is_empty() {
        arguments.push(current.trim().to_owned());
    }
    Ok((name, arguments))
}

pub(super) fn input_argument_oids(definition: &crate::routines::RoutineDefinition) -> Vec<u32> {
    definition
        .parameters
        .iter()
        .filter(|parameter| parameter.mode != crate::routines::ParameterMode::Out)
        .map(|parameter| oids::type_oid(parameter.sql_type))
        .collect()
}

fn procedure_oid(text: &str) -> SqlResult<u32> {
    let (name, arguments) = argument_list(text)?;
    let wanted: Vec<u32> = arguments
        .iter()
        .map(|argument| super::types::regtype_oid(argument))
        .collect::<SqlResult<_>>()?;
    let (schema, base) = split_object_name(&name, RegKind::Proc)?;
    let known = schema
        .as_deref()
        .is_none_or(|schema| schema == crate::schemas::CATALOG_SCHEMA);
    if let Some(function) =
        builtin_functions::named(&base).find(|function| known && function.argument_types == wanted)
    {
        return Ok(function.oid);
    }
    let snapshot = current();
    let found = snapshot.as_ref().and_then(|snapshot| {
        snapshot
            .routines_named(schema.as_deref(), &base)
            .into_iter()
            .find(|routine| input_argument_oids(&routine.definition) == wanted)
            .map(|routine| routine.oid)
    });
    found.ok_or_else(|| missing(SqlState::UNDEFINED_FUNCTION, "function", text.trim()))
}

fn procedure_display_name(snapshot: Option<&CatalogSnapshot>, oid: u32) -> Option<String> {
    let shown_arguments = |types: &[u32]| {
        types
            .iter()
            .map(|&type_oid| oids::format_type(type_oid, None))
            .collect::<Vec<_>>()
            .join(",")
    };
    if let Some(function) = builtin_functions::with_oid(oid) {
        return Some(format!(
            "{}({})",
            function.name,
            shown_arguments(&function.argument_types)
        ));
    }
    let snapshot = snapshot?;
    let routine = snapshot.routine(oid)?;
    let name = routine_display_name(snapshot, oid)?;
    Some(format!(
        "{name}({})",
        shown_arguments(&input_argument_oids(&routine.definition))
    ))
}

fn routine_display_name(snapshot: &CatalogSnapshot, oid: u32) -> Option<String> {
    let routine = snapshot.routine(oid)?;
    Some(if snapshot.routine_is_visible(routine) {
        quote_ident(&routine.name)
    } else {
        format!(
            "{}.{}",
            quote_ident(&routine.schema),
            quote_ident(&routine.name)
        )
    })
}

pub(crate) fn reg_from_oid(kind: RegKind, oid: u32) -> RegValue {
    if oid == 0 {
        return RegValue {
            kind,
            oid,
            name: "-".to_owned(),
        };
    }
    let snapshot = current();
    let name = match kind {
        RegKind::Class => snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .relation_index(oid)
                .map(|at| snapshot.display_name(at))
        }),
        RegKind::Type => Some(oids::format_type(oid, None))
            .filter(|name| name != "???")
            .or_else(|| {
                snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.row_type_name(oid))
            }),
        RegKind::Namespace => oids::SYSTEM_SCHEMAS
            .iter()
            .find(|(found, ..)| *found == oid)
            .map(|(_, name, _)| (*name).to_owned())
            .or_else(|| {
                snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.schema(oid).map(|schema| schema.name.clone()))
            })
            .map(|name| quote_ident(&name)),
        RegKind::Role => snapshot
            .as_ref()
            .and_then(|snapshot| {
                snapshot.role_name(oid).or_else(|| {
                    snapshot
                        .stored_roles
                        .iter()
                        .find(|role| {
                            super::server_relations::role_oid_of(snapshot, &role.name) == oid
                        })
                        .map(|role| role.name.clone())
                })
            })
            .or_else(|| (oid == oids::SESSION_USER).then(session_user).flatten())
            .or_else(|| {
                oids::PREDEFINED_ROLES
                    .iter()
                    .find(|(found, _)| *found == oid)
                    .map(|(_, name)| (*name).to_owned())
            })
            .map(|name| quote_ident(&name)),
        RegKind::Procedure => procedure_display_name(snapshot.as_deref(), oid),
        RegKind::Oper => super::object_names::operator_name(oid, false),
        RegKind::Operator => super::object_names::operator_name(oid, true),
        RegKind::Collation | RegKind::Config | RegKind::Dictionary => snapshot
            .as_ref()
            .and_then(|snapshot| super::object_names::object_name(snapshot, kind, oid)),
        RegKind::Proc => builtin_functions::with_oid(oid)
            .map(builtin_functions::shown_name)
            .or_else(|| {
                snapshot
                    .as_ref()
                    .and_then(|snapshot| routine_display_name(snapshot, oid))
            }),
    };
    RegValue {
        kind,
        oid,
        name: name.unwrap_or_else(|| oid.to_string()),
    }
}

fn internal_rows(
    reader: &dyn KeyValueRead,
    relations: &[RelationEntry],
    name: &str,
) -> SqlResult<Vec<Vec<(String, Value)>>> {
    let internal = crate::schemas::qualified("eggdb_internal", name);
    let Some(table) = relations
        .iter()
        .find(|entry| entry.internal == internal)
        .and_then(RelationEntry::table)
    else {
        return Ok(Vec::new());
    };
    Ok(crate::execute::every_row(reader, table)?
        .into_iter()
        .map(|(_, row)| {
            table
                .columns
                .iter()
                .map(|column| column.name.clone())
                .zip(row)
                .collect()
        })
        .collect())
}

fn materialized_view_queries(
    reader: &dyn KeyValueRead,
    relations: &[RelationEntry],
) -> SqlResult<HashMap<String, String>> {
    Ok(
        internal_rows(reader, relations, crate::materialized_views::REGISTRY)?
            .into_iter()
            .filter_map(|row| {
                let mut values = row.into_iter().map(|(_, value)| value);
                match (values.next(), values.next()) {
                    (Some(Value::Text(name)), Some(Value::Text(query))) => Some((name, query)),
                    _ => None,
                }
            })
            .collect(),
    )
}

fn unpopulated_view_keys(
    reader: &dyn KeyValueRead,
    relations: &[RelationEntry],
) -> SqlResult<std::collections::HashSet<String>> {
    Ok(
        internal_rows(reader, relations, crate::materialized_views::UNPOPULATED)?
            .into_iter()
            .filter_map(|row| match row.into_iter().next() {
                Some((_, Value::Text(name))) => Some(name),
                _ => None,
            })
            .collect(),
    )
}
