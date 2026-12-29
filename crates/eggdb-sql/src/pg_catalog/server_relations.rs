//! PostgreSQL's server views and catalogs that EggDB declares in one list (#360),
//! `server_relations.txt`: statistics, sessions, roles, sign-in rules, extensions and the parts
//! of operator families. A view over a function takes the function's columns and rows; every
//! other one is built here from the catalog snapshot and the figures of `usage_functions`.

use super::monitoring::MonitoringRelation;
use super::operator_families::{amop_rows, amproc_rows};
use super::relations::{
    flag, hashed_oid, int, labeled_object, list, oid, other_database_oid, regproc, regproc_none,
    relation_owner, small, text,
};
use super::snapshot::{CatalogSnapshot, RelationEntry, RelationSource, session_is_superuser};
use super::{CatalogColumn, CatalogRelation, oids, routines};
use crate::arrays::ArrayElement;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use crate::usage_functions as figures;
use std::sync::OnceLock;

const DECLARATIONS: &str = include_str!("server_relations.txt");
const FIRST_VIEW_OID: u32 = 12_600;
const PG_AUTHID: u32 = 1260;
const PG_CLASS: u32 = 1259;
const TRANSFORM_OIDS: u32 = 0x5600_0000;
const HIDDEN_PASSWORD: &str = "********";
const DEFAULT_STATISTICS_SLOTS: usize = 5;
const MOST_COMMON_VALUES: i64 = 1;
const HISTOGRAM: i64 = 2;
const CORRELATION: i64 = 3;
const MOST_COMMON_ELEMENTS: i64 = 4;
const DISTINCT_ELEMENTS: i64 = 5;
/// What only a superuser reads, because it holds passwords, sampled values or the server's
/// configuration.
const FOR_SUPERUSERS: [&str; 11] = [
    "pg_authid",
    "pg_shadow",
    "pg_statistic",
    "pg_statistic_ext_data",
    "pg_hba_file_rules",
    "pg_ident_file_mappings",
    "pg_file_settings",
    "pg_config",
    "pg_shmem_allocations",
    "pg_shmem_allocations_numa",
    "pg_backend_memory_contexts",
];
const PROGRESS_VIEWS: [(&str, &str); 6] = [
    ("pg_stat_progress_analyze", "ANALYZE"),
    ("pg_stat_progress_vacuum", "VACUUM"),
    ("pg_stat_progress_cluster", "CLUSTER"),
    ("pg_stat_progress_create_index", "CREATE INDEX"),
    ("pg_stat_progress_basebackup", "BASEBACKUP"),
    ("pg_stat_progress_copy", "COPY"),
];
/// The events a session of EggDB can wait for, as `pg_stat_activity` names them.
const WAIT_EVENTS: [(&str, &str, &str); 6] = [
    (
        "Activity",
        "WalSenderMain",
        "The session sends changes to a subscriber and has none to send.",
    ),
    (
        "Client",
        "ClientRead",
        "The session is idle: the client has not sent its next statement.",
    ),
    (
        "Lock",
        "advisory",
        "The session waits for an advisory lock that another session holds.",
    ),
    (
        "Lock",
        "applytransaction",
        "The session waits for a transaction that applies changes of a subscription.",
    ),
    (
        "Lock",
        "tuple",
        "The session waits for a row that another transaction has locked.",
    ),
    (
        "Lock",
        "userlock",
        "The session waits for an application lock that another session holds.",
    ),
];

/// One of the declared relations, by its place in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ServerRelation(u16);

struct Definition {
    name: &'static str,
    oid: u32,
    view: bool,
    columns: Vec<CatalogColumn>,
    function: Option<&'static str>,
}

fn columns_of(pairs: impl IntoIterator<Item = (&'static str, SqlType)>) -> Vec<CatalogColumn> {
    pairs
        .into_iter()
        .map(|(name, sql_type)| CatalogColumn { name, sql_type })
        .collect()
}

fn declared(
    line: &'static str,
) -> Vec<(
    &'static str,
    bool,
    u32,
    Vec<CatalogColumn>,
    Option<&'static str>,
)> {
    let Some((kind, rest)) = line.split_once(' ') else {
        return Vec::new();
    };
    if let Some((name, function)) = rest.split_once(" = ") {
        let columns = crate::server_functions::declared_columns(function);
        return vec![(name, true, 0, columns_of(columns), Some(function))];
    }
    let Some((names, columns)) = rest.split_once('(') else {
        return Vec::new();
    };
    let columns = columns.trim_end_matches(')');
    names
        .split(' ')
        .map(|name| {
            (
                name,
                kind == "view",
                kind.parse().unwrap_or(0),
                columns_of(crate::server_functions::typed_columns(columns)),
                None,
            )
        })
        .collect()
}

fn definitions() -> &'static [Definition] {
    static DEFINITIONS: OnceLock<Vec<Definition>> = OnceLock::new();
    DEFINITIONS.get_or_init(|| {
        DECLARATIONS
            .lines()
            .flat_map(declared)
            .zip(FIRST_VIEW_OID..)
            .map(
                |((name, view, own_oid, columns, function), view_oid)| Definition {
                    name,
                    oid: if view { view_oid } else { own_oid },
                    view,
                    columns,
                    function,
                },
            )
            .collect()
    })
}

impl ServerRelation {
    pub(crate) fn every() -> impl Iterator<Item = Self> {
        (0u16..).zip(definitions()).map(|(at, _)| Self(at))
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        (0u16..)
            .zip(definitions())
            .find(|(_, definition)| definition.name == name)
            .map(|(at, _)| Self(at))
    }

    fn definition(self) -> &'static Definition {
        let definitions = definitions();
        definitions
            .get(usize::from(self.0))
            .unwrap_or(&definitions[0])
    }

    pub(crate) fn name(self) -> &'static str {
        self.definition().name
    }

    pub(crate) fn oid(self) -> u32 {
        self.definition().oid
    }

    pub(crate) fn is_view(self) -> bool {
        self.definition().view
    }

    pub(crate) fn columns(self) -> &'static [CatalogColumn] {
        &self.definition().columns
    }
}

fn each<I>(
    columns: &[CatalogColumn],
    items: impl IntoIterator<Item = I>,
    value: impl Fn(&I, &'static str) -> Value,
) -> Vec<Vec<Value>> {
    items
        .into_iter()
        .map(|item| {
            columns
                .iter()
                .map(|column| value(&item, column.name))
                .collect()
        })
        .collect()
}

fn check_may_read(definition: &Definition) -> SqlResult<()> {
    if !FOR_SUPERUSERS.contains(&definition.name) || session_is_superuser() {
        return Ok(());
    }
    let kind = if definition.view { "view" } else { "table" };
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for {kind} {}", definition.name),
    ))
}

fn is_system_schema(schema: &str) -> bool {
    schema == crate::schemas::CATALOG_SCHEMA
        || schema == crate::schemas::INFORMATION_SCHEMA
        || schema == "pg_toast"
}

fn in_scope(view: &str, schema: &str) -> bool {
    if view.contains("_sys_") {
        is_system_schema(schema)
    } else if view.contains("_user_") {
        !is_system_schema(schema)
    } else {
        true
    }
}

/// The rows of the relation, built for one statement.
pub(super) fn rows(
    snapshot: &CatalogSnapshot,
    relation: ServerRelation,
) -> SqlResult<Vec<Vec<Value>>> {
    let definition = relation.definition();
    check_may_read(definition)?;
    if let Some(function) = definition.function {
        return crate::server_functions::rows_without_arguments(function);
    }
    let name = definition.name;
    let columns = definition.columns.as_slice();
    if let Some((_, command)) = PROGRESS_VIEWS.iter().find(|(view, _)| *view == name) {
        return Ok(progress_rows(snapshot, columns, command));
    }
    let relations = || {
        snapshot
            .relations
            .iter()
            .filter(|entry| in_scope(name, &entry.schema))
    };
    if name.ends_with("_tables") && name.starts_with("pg_stat") {
        let usage = figures::usage(name.contains("_xact_"));
        let tables = relations().filter(|entry| match &entry.source {
            RelationSource::Table(_) => true,
            RelationSource::Catalog(relation) => !relation.is_view(),
            _ => false,
        });
        return Ok(each(columns, tables, |entry, column| {
            figures::table_figure(snapshot, &usage, entry, column)
        }));
    }
    if name.ends_with("_indexes") && name.starts_with("pg_stat") {
        let usage = figures::usage(false);
        let indexes =
            relations().filter(|entry| matches!(entry.source, RelationSource::Index { .. }));
        return Ok(each(columns, indexes, |entry, column| {
            figures::index_figure(snapshot, &usage, entry, column)
        }));
    }
    if name.ends_with("_sequences") {
        let usage = figures::usage(false);
        let sequences =
            relations().filter(|entry| matches!(entry.source, RelationSource::Sequence(_)));
        return Ok(each(columns, sequences, |entry, column| {
            figures::table_figure(snapshot, &usage, entry, column)
        }));
    }
    Ok(match name {
        "pg_stat_user_functions" | "pg_stat_xact_user_functions" => {
            let in_transaction = name.contains("_xact_");
            let called = snapshot.routines.iter().filter(|routine| {
                figures::function_figure(routine, in_transaction, "calls").is_some()
            });
            each(columns, called, |routine, column| {
                figures::function_figure(routine, in_transaction, column).unwrap_or(Value::Null)
            })
        }
        "pg_stat_database" | "pg_stat_database_conflicts" => {
            let usage = figures::usage(false);
            each(columns, [()], |_, column| {
                figures::database_figure(snapshot, &usage, column)
            })
        }
        "pg_stat_activity" | "pg_stat_ssl" | "pg_stat_gssapi" => each(
            columns,
            figures::connected_anywhere(snapshot),
            |session, column| figures::session_figure(snapshot, session, column),
        ),
        "pg_stat_replication" => {
            let senders = figures::connected_anywhere(snapshot)
                .into_iter()
                .filter(|session| session.sender.is_some());
            each(columns, senders, |session, column| {
                figures::sender_figure(snapshot, session, column)
            })
        }
        "pg_stat_bgwriter" | "pg_stat_checkpointer" => {
            each(columns, [()], |_, column| figures::writer_figure(column))
        }
        "pg_replication_slots" => slot_rows(snapshot)?,
        "pg_stat_subscription" => each(columns, &snapshot.subscriptions, |subscription, column| {
            crate::usage_functions::subscription_figure(subscription, column)
        }),
        "pg_stat_subscription_stats" => {
            each(columns, &snapshot.subscriptions, |subscription, column| {
                crate::usage_functions::subscription_count(subscription, column)
            })
        }
        "pg_stat_replication_slots" => snapshot
            .replication_slots
            .iter()
            .filter(|slot| slot.plugin.is_some())
            .map(|slot| crate::replication_slots::decoded_row(&slot.name))
            .collect::<SqlResult<_>>()?,
        "pg_shadow" | "pg_user" | "pg_group" | "pg_authid" => role_rows(snapshot, name, columns),
        "pg_indexes" => index_rows(snapshot, columns),
        "pg_stats_ext" => extended_statistics_rows(snapshot, columns),
        "pg_statistic_ext_data" => extended_data_rows(snapshot, columns),
        "pg_statistic" => statistic_rows(snapshot, columns),
        "pg_publication_tables" => publication_table_rows(snapshot),
        "pg_available_extensions" | "pg_available_extension_versions" => {
            extension_rows(snapshot, columns)
        }
        "pg_user_mappings" => super::monitoring::user_mappings(snapshot)
            .into_iter()
            .map(|mapping| {
                columns
                    .iter()
                    .map(|column| match column.name {
                        "umid" => oid(mapping.oid),
                        "srvid" => oid(mapping.server_oid),
                        "srvname" => text(mapping.server),
                        "umuser" => oid(mapping.user_oid),
                        "usename" => text(if mapping.role.is_empty() {
                            "public"
                        } else {
                            mapping.role
                        }),
                        _ if mapping.role == snapshot.user
                            || snapshot.settings.checked_role.is_none() =>
                        {
                            super::monitoring::options_array(mapping.options)
                        }
                        _ => Value::Null,
                    })
                    .collect()
            })
            .collect(),
        "pg_amop" => amop_rows(),
        "pg_amproc" => amproc_rows(),
        "pg_replication_origin" => each(
            columns,
            &snapshot.replication_origins,
            |origin, column| match column {
                "roident" => oid(u32::from(origin.id)),
                _ => text(&origin.name),
            },
        ),
        "pg_shdepend" => shared_dependency_rows(snapshot, columns),
        "pg_shseclabel" => shared_label_rows(snapshot),
        "pg_default_acl" => default_acl_rows(snapshot, columns),
        "pg_transform" => transform_rows(snapshot, columns),
        _ => Vec::new(),
    })
}

fn progress_rows(
    snapshot: &CatalogSnapshot,
    columns: &[CatalogColumn],
    command: &str,
) -> Vec<Vec<Value>> {
    crate::progress::listed(command, figures::store())
        .iter()
        .map(|progress| {
            columns
                .iter()
                .map(|column| match column.name {
                    "pid" => Value::Integer(progress.pid),
                    "datid" => oid(oids::DATABASE),
                    "datname" => text(&snapshot.database),
                    "relid" => oid(snapshot.table_oid(&progress.table).unwrap_or(0)),
                    name => {
                        let said = progress
                            .texts
                            .iter()
                            .find(|(found, _)| *found == name)
                            .map(|(_, said)| text(said));
                        let counted = progress
                            .counts
                            .iter()
                            .find(|(found, _)| *found == name)
                            .map(|(_, count)| Value::BigInt(*count));
                        said.or(counted).unwrap_or(match column.sql_type {
                            SqlType::BigInt => Value::BigInt(0),
                            SqlType::Double => Value::Double(0.0),
                            SqlType::Text => Value::Null,
                            _ => oid(0),
                        })
                    }
                })
                .collect()
        })
        .collect()
}

fn slot_rows(snapshot: &CatalogSnapshot) -> SqlResult<Vec<Vec<Value>>> {
    const DATABASE_COLUMN: usize = 4;
    let mut rows = crate::replication_slots::listed()?;
    for row in &mut rows {
        let database = match row.get(DATABASE_COLUMN - 1) {
            Some(Value::Oid(_)) => text(&snapshot.database),
            _ => Value::Null,
        };
        row.insert(DATABASE_COLUMN.min(row.len()), database);
    }
    Ok(rows)
}

struct RoleFacts<'s> {
    name: &'s str,
    oid: u32,
    superuser: bool,
    create_database: bool,
    login: bool,
    bypasses_policies: bool,
    connections: i64,
    verifier: Option<&'s str>,
}

fn roles_of(snapshot: &CatalogSnapshot) -> Vec<RoleFacts<'_>> {
    let stored = |name: &str| snapshot.stored_roles.iter().any(|role| role.name == name);
    let unstored = |name, oid, everything| RoleFacts {
        name,
        oid,
        superuser: everything,
        create_database: everything,
        login: everything,
        bypasses_policies: everything,
        connections: -1,
        verifier: None,
    };
    let own = (!stored(&snapshot.user))
        .then(|| unstored(snapshot.user.as_str(), oids::SESSION_USER, true));
    let predefined = oids::PREDEFINED_ROLES
        .into_iter()
        .filter(|(_, name)| *name != snapshot.user && !stored(name))
        .map(|(role, name)| unstored(name, role, false));
    let kept = snapshot.stored_roles.iter().map(|role| RoleFacts {
        name: &role.name,
        oid: role_oid_of(snapshot, &role.name),
        superuser: role.superuser,
        create_database: role.superuser || role.create_database,
        login: role.login,
        bypasses_policies: role.superuser || role.bypass_row_security,
        connections: snapshot
            .role_connection_limits
            .get(&role.name)
            .map_or(-1, |limit| i64::from(*limit)),
        verifier: role.scram_verifier.as_deref(),
    });
    own.into_iter().chain(predefined).chain(kept).collect()
}

/// The OID `pg_roles` gives the role `name`.
pub(super) fn role_oid_of(snapshot: &CatalogSnapshot, name: &str) -> u32 {
    if name == snapshot.user {
        return oids::SESSION_USER;
    }
    oids::PREDEFINED_ROLES
        .iter()
        .find(|(_, predefined)| *predefined == name)
        .map_or_else(|| crate::roles::role_oid(name), |(role, _)| *role)
}

fn settings_of_role(snapshot: &CatalogSnapshot, name: &str) -> Value {
    crate::roles::every_role_setting(&snapshot.access)
        .unwrap_or_default()
        .into_iter()
        .find(|(role, database, _)| role == name && database.is_empty())
        .map_or(Value::Null, |(_, _, settings)| {
            list(
                ArrayElement::Text,
                settings
                    .into_iter()
                    .map(|(name, value)| Value::Text(format!("{name}={value}")))
                    .collect(),
            )
        })
}

fn members_of(snapshot: &CatalogSnapshot, group: &str) -> Vec<Value> {
    snapshot
        .stored_roles
        .iter()
        .filter(|role| role.member_of.iter().any(|named| named == group))
        .map(|role| oid(role_oid_of(snapshot, &role.name)))
        .collect()
}

fn role_rows(snapshot: &CatalogSnapshot, view: &str, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    let listed = roles_of(snapshot).into_iter().filter(|role| match view {
        "pg_user" | "pg_shadow" => role.login,
        "pg_group" => !role.login,
        _ => true,
    });
    let account = |name: &str| snapshot.role_accounts.get(name);
    each(columns, listed, |role, column| match column {
        "oid" | "usesysid" | "grosysid" => oid(role.oid),
        "rolname" | "usename" | "groname" => text(role.name),
        "rolsuper" | "usesuper" => flag(role.superuser),
        "rolcreaterole" => {
            flag(role.superuser || account(role.name).is_some_and(|account| account.creates_roles))
        }
        "rolinherit" => flag(account(role.name).is_none_or(|account| !account.keeps_apart)),
        "rolvaliduntil" | "valuntil" => account(role.name)
            .and_then(|account| account.valid_until)
            .map_or(Value::Null, Value::TimestampTz),
        "rolcreatedb" | "usecreatedb" => flag(role.create_database),
        "rolcanlogin" => flag(role.login),
        "rolreplication" | "userepl" => {
            flag(role.superuser || account(role.name).is_some_and(|account| account.replicates))
        }
        "rolbypassrls" | "usebypassrls" => flag(role.bypasses_policies),
        "rolconnlimit" => int(role.connections),
        "passwd" if view == "pg_user" => text(HIDDEN_PASSWORD),
        "rolpassword" | "passwd" => role.verifier.map_or(Value::Null, text),
        "useconfig" => settings_of_role(snapshot, role.name),
        "grolist" => list(ArrayElement::Oid, members_of(snapshot, role.name)),
        _ => Value::Null,
    })
}

/// The rows of `pg_auth_members`: each stored role and the roles it is a member of.
pub(super) fn membership_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    const MEMBERSHIP_OIDS: u32 = 0x5700_0000;
    let pairs = snapshot.stored_roles.iter().flat_map(|role| {
        role.member_of
            .iter()
            .map(move |group| (role.name.as_str(), group.as_str()))
    });
    each(
        CatalogRelation::AuthMembers.columns(),
        pairs,
        |(member, group), column| match column {
            "oid" => oid(hashed_oid(MEMBERSHIP_OIDS, &format!("{group}\0{member}"))),
            "roleid" => oid(role_oid_of(snapshot, group)),
            "member" => oid(role_oid_of(snapshot, member)),
            "grantor" => oid(oids::SESSION_USER),
            "admin_option" => flag(
                snapshot
                    .role_accounts
                    .get(member)
                    .is_some_and(|account| account.administers.iter().any(|held| held == group)),
            ),
            _ => flag(true),
        },
    )
}

fn index_rows(snapshot: &CatalogSnapshot, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    let indexes = snapshot
        .relations
        .iter()
        .filter_map(|entry| match &entry.source {
            RelationSource::Index { table, .. } => Some((entry, snapshot.relations.get(*table)?)),
            _ => None,
        });
    each(columns, indexes, |(entry, owner), column| match column {
        "schemaname" => text(&entry.schema),
        "tablename" => text(&owner.name),
        "indexname" => text(&entry.name),
        "indexdef" => super::functions::index_definition(snapshot, entry.oid, 0, false)
            .map_or(Value::Null, Value::Text),
        _ => Value::Null,
    })
}

struct StatisticsObject<'s> {
    object: &'s crate::extended_statistics::ExtendedObject,
    owner: &'s RelationEntry,
}

impl StatisticsObject<'_> {
    fn attribute(&self, slot: usize) -> usize {
        self.object
            .columns
            .get(slot)
            .and_then(|column| self.owner.table()?.column_index(column))
            .map_or(0, |at| at + 1)
    }

    fn distinct(&self) -> Value {
        self.object.distinct.map_or(Value::Null, |distinct| {
            let numbers: Vec<String> = (0..self.object.columns.len())
                .map(|slot| self.attribute(slot).to_string())
                .collect();
            Value::Text(format!("{{\"{}\": {distinct:.0}}}", numbers.join(", ")))
        })
    }

    fn dependencies(&self) -> Value {
        if self.object.dependencies.is_empty() {
            return Value::Null;
        }
        let shown: Vec<String> = self
            .object
            .dependencies
            .iter()
            .map(|(from, to, degree)| {
                format!(
                    "\"{} => {}\": {degree:.6}",
                    self.attribute(*from),
                    self.attribute(*to)
                )
            })
            .collect();
        Value::Text(format!("{{{}}}", shown.join(", ")))
    }

    /// How often a combination would be found if its columns had nothing to do with each other.
    fn independent_frequency(&self, snapshot: &CatalogSnapshot, values: &[String]) -> Option<f64> {
        let columns = snapshot.column_statistics.get(&self.object.table)?;
        self.object
            .columns
            .iter()
            .zip(values)
            .try_fold(1.0, |product, (column, value)| {
                let statistics = columns.iter().find(|found| found.column == *column)?;
                let at = statistics
                    .most_common_values
                    .iter()
                    .position(|common| common == value)?;
                Some(product * f64::from(*statistics.most_common_frequencies.get(at)?))
            })
    }
}

fn statistics_objects(snapshot: &CatalogSnapshot) -> Vec<StatisticsObject<'_>> {
    let mut objects: Vec<StatisticsObject<'_>> = snapshot
        .extended_statistics
        .iter()
        .filter_map(|(table, objects)| {
            let owner = snapshot
                .table_named(table)
                .and_then(|at| snapshot.relations.get(at))?;
            Some(
                objects
                    .iter()
                    .map(move |object| StatisticsObject { object, owner }),
            )
        })
        .flatten()
        .collect();
    objects.sort_by(|left, right| left.object.name.cmp(&right.object.name));
    objects
}

fn doubles(items: impl Iterator<Item = f64>) -> Value {
    list(ArrayElement::Double, items.map(Value::Double).collect())
}

fn extended_statistics_rows(
    snapshot: &CatalogSnapshot,
    columns: &[CatalogColumn],
) -> Vec<Vec<Value>> {
    let analyzed = statistics_objects(snapshot).into_iter().filter(|found| {
        found.object.distinct.is_some()
            || !found.object.dependencies.is_empty()
            || !found.object.mcv.is_empty()
    });
    each(columns, analyzed, |found, column| {
        let object = found.object;
        let common = |build: &dyn Fn() -> Value| {
            if object.mcv.is_empty() {
                Value::Null
            } else {
                build()
            }
        };
        match column {
            "schemaname" => text(&found.owner.schema),
            "tablename" => text(&found.owner.name),
            "statistics_schemaname" => text(crate::schemas::schema_of(&object.name)),
            "statistics_name" => text(crate::schemas::base_name(&object.name)),
            "statistics_owner" => snapshot
                .role_name(relation_owner(snapshot, &found.owner.internal))
                .map_or(Value::Null, Value::Text),
            "attnames" => list(
                ArrayElement::Name,
                object.columns.iter().map(|column| text(column)).collect(),
            ),
            "kinds" => super::relations::statistics_kinds(object.kinds),
            "inherited" => flag(false),
            "n_distinct" => found.distinct(),
            "dependencies" => found.dependencies(),
            "most_common_vals" => common(&|| {
                list(
                    ArrayElement::Text,
                    object
                        .mcv
                        .iter()
                        .map(|(values, _)| {
                            list(
                                ArrayElement::Text,
                                values.iter().map(|value| text(value)).collect(),
                            )
                        })
                        .collect(),
                )
            }),
            "most_common_freqs" => {
                common(&|| doubles(object.mcv.iter().map(|(_, frequency)| *frequency)))
            }
            "most_common_base_freqs" => common(&|| {
                object
                    .mcv
                    .iter()
                    .map(|(values, _)| found.independent_frequency(snapshot, values))
                    .collect::<Option<Vec<f64>>>()
                    .map_or(Value::Null, |frequencies| doubles(frequencies.into_iter()))
            }),
            _ => Value::Null,
        }
    })
}

/// The most common combinations of a statistics object as JSON, which `pg_mcv_list_items`
/// reads: the values, how often they are found, and how often they would be if the columns had
/// nothing to do with each other, `[[["a", "b"], 0.5, 0.25], ...]`.
fn combinations_text(snapshot: &CatalogSnapshot, found: &StatisticsObject<'_>) -> Value {
    let object = found.object;
    if object.mcv.is_empty() {
        return Value::Null;
    }
    let shown: Vec<String> = object
        .mcv
        .iter()
        .map(|(values, frequency)| {
            let mut shown = "[[".to_owned();
            for (at, value) in values.iter().enumerate() {
                if at > 0 {
                    shown.push_str(", ");
                }
                crate::json::write_string(value, &mut shown);
            }
            let base = found
                .independent_frequency(snapshot, values)
                .map_or_else(|| "null".to_owned(), |base| base.to_string());
            shown.push_str(&format!("], {frequency}, {base}]"));
            shown
        })
        .collect();
    Value::Text(format!("[{}]", shown.join(", ")))
}

fn extended_data_rows(snapshot: &CatalogSnapshot, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    each(
        columns,
        statistics_objects(snapshot),
        |found, column| match column {
            "stxoid" => oid(super::relations::statistics_object_oid(&found.object.name)),
            "stxdinherit" => flag(false),
            "stxdndistinct" => found.distinct(),
            "stxddependencies" => found.dependencies(),
            "stxdmcv" => combinations_text(snapshot, found),
            _ => Value::Null,
        },
    )
}

struct StatisticsSlot {
    kind: i64,
    operator: u32,
    numbers: Value,
    values: Value,
}

fn slots_of(
    column: &crate::encoding::Column,
    statistics: &crate::column_statistics::ColumnStatistics,
) -> Vec<StatisticsSlot> {
    let reals = |items: &[f32]| {
        list(
            ArrayElement::Real,
            items.iter().map(|item| Value::Real(*item)).collect(),
        )
    };
    let texts = |items: &[String]| {
        list(
            ArrayElement::Text,
            items.iter().map(|item| text(item)).collect(),
        )
    };
    let comparing = |name| super::operators::comparing(name, column.sql_type).unwrap_or(0);
    let element = match column.sql_type {
        SqlType::Array(element) => {
            super::operators::comparing("=", element.sql_type()).unwrap_or(0)
        }
        _ => 0,
    };
    let mut slots = Vec::new();
    let mut add = |kind, operator, numbers, values| {
        slots.push(StatisticsSlot {
            kind,
            operator,
            numbers,
            values,
        });
    };
    if !statistics.most_common_values.is_empty() {
        add(
            MOST_COMMON_VALUES,
            comparing("="),
            reals(&statistics.most_common_frequencies),
            texts(&statistics.most_common_values),
        );
    }
    if !statistics.histogram_bounds.is_empty() {
        add(
            HISTOGRAM,
            comparing("<"),
            Value::Null,
            texts(&statistics.histogram_bounds),
        );
    }
    if let Some(correlation) = statistics.correlation {
        add(
            CORRELATION,
            comparing("<"),
            reals(&[correlation]),
            Value::Null,
        );
    }
    if !statistics.elements.common.is_empty() {
        add(
            MOST_COMMON_ELEMENTS,
            element,
            reals(&statistics.elements.frequencies),
            texts(&statistics.elements.common),
        );
    }
    if !statistics.elements.count_histogram.is_empty() {
        add(
            DISTINCT_ELEMENTS,
            element,
            reals(&statistics.elements.count_histogram),
            Value::Null,
        );
    }
    slots.truncate(DEFAULT_STATISTICS_SLOTS);
    slots
}

fn statistic_rows(snapshot: &CatalogSnapshot, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for entry in &snapshot.relations {
        let Some(table) = entry.table() else {
            continue;
        };
        let Some(analyzed) = snapshot.column_statistics.get(&table.name) else {
            continue;
        };
        for (at, column) in table.columns.iter().enumerate() {
            let Some(statistics) = analyzed.iter().find(|found| found.column == column.name) else {
                continue;
            };
            let slots = slots_of(column, statistics);
            let collation = oids::builtin_type(oids::type_oid(column.sql_type))
                .map_or(0, |found| found.collation);
            rows.extend(each(columns, [()], |_, name| {
                let slot = name
                    .strip_prefix("sta")
                    .and_then(|rest| rest.chars().last()?.to_digit(10))
                    .and_then(|number| slots.get(number as usize - 1));
                match name {
                    "starelid" => oid(entry.oid),
                    "staattnum" => small(at as i64 + 1),
                    "stainherit" => flag(false),
                    "stanullfrac" => Value::Real(statistics.null_fraction),
                    "stawidth" => Value::Integer(statistics.average_width),
                    "stadistinct" => Value::Real(statistics.distinct),
                    _ if name.starts_with("stakind") => small(slot.map_or(0, |slot| slot.kind)),
                    _ if name.starts_with("staop") => oid(slot.map_or(0, |slot| slot.operator)),
                    _ if name.starts_with("stacoll") => oid(slot.map_or(0, |_| collation)),
                    _ if name.starts_with("stanumbers") => {
                        slot.map_or(Value::Null, |slot| slot.numbers.clone())
                    }
                    _ => slot.map_or(Value::Null, |slot| slot.values.clone()),
                }
            }));
        }
    }
    rows
}

fn publication_table_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for publication in &snapshot.publications {
        for entry in &snapshot.relations {
            let Some(table) = entry.table() else {
                continue;
            };
            let published = if publication.all_tables {
                !is_system_schema(&entry.schema) && entry.schema != "eggdb_internal"
            } else {
                publication.tables.contains(&table.name)
                    || publication.schemas.contains(&entry.schema)
            };
            if !published {
                continue;
            }
            let chosen = publication
                .column_lists
                .iter()
                .find(|(listed, _)| *listed == table.name);
            let names = table
                .columns
                .iter()
                .enumerate()
                .filter(|(at, column)| match chosen {
                    Some((_, columns)) => columns.contains(&column.name),
                    None => !table.is_generated_column(*at),
                })
                .map(|(_, column)| text(&column.name))
                .collect();
            let filter = publication
                .row_filters
                .iter()
                .find(|(filtered, _)| *filtered == table.name)
                .map_or(Value::Null, |(_, condition)| text(condition));
            rows.push(vec![
                text(&publication.name),
                text(&entry.schema),
                text(&entry.name),
                list(ArrayElement::Name, names),
                filter,
            ]);
        }
    }
    rows
}

fn extension_rows(snapshot: &CatalogSnapshot, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    each(columns, crate::extensions::every(), |extension, column| {
        let installed = || snapshot.has_extension(extension);
        match column {
            "name" => text(extension.name),
            "default_version" | "version" => text(extension.version),
            "installed_version" => {
                if installed() {
                    text(extension.version)
                } else {
                    Value::Null
                }
            }
            "installed" => flag(installed()),
            "superuser" | "relocatable" => flag(false),
            "trusted" => flag(true),
            "schema" => extension.schema.map_or(Value::Null, text),
            "comment" => text(extension.comment),
            _ => Value::Null,
        }
    })
    .into_iter()
    .chain(each(
        columns,
        snapshot.module_extensions.iter(),
        |extension, column| match column {
            "name" => text(&extension.name),
            "default_version" | "version" | "installed_version" => text(&extension.version),
            "installed" | "superuser" => flag(true),
            "relocatable" | "trusted" => flag(false),
            "schema" => text(&extension.schema),
            "comment" => text(&extension.comment),
            _ => Value::Null,
        },
    ))
    .collect()
}

fn shared_dependency_rows(
    snapshot: &CatalogSnapshot,
    columns: &[CatalogColumn],
) -> Vec<Vec<Value>> {
    let owned = snapshot.relations.iter().filter_map(|entry| {
        let owner = crate::roles::owner_of(&snapshot.access, &entry.internal).ok()??;
        (owner != snapshot.user).then(|| (entry.oid, role_oid_of(snapshot, &owner)))
    });
    each(columns, owned, |(object, owner), column| match column {
        "dbid" => oid(oids::DATABASE),
        "classid" => oid(PG_CLASS),
        "objid" => oid(*object),
        "objsubid" => int(0),
        "refclassid" => oid(PG_AUTHID),
        "refobjid" => oid(*owner),
        _ => text("o"),
    })
}

const DEFAULT_ACL_OIDS: u32 = 0x3700_0000;

fn default_acl_rows(snapshot: &CatalogSnapshot, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    let rows = super::acl::default_acl_rows(snapshot);
    each(
        columns,
        rows.iter(),
        |(creator, schema, kind, list), column| match column {
            "oid" => oid(super::hashed_oid(
                DEFAULT_ACL_OIDS,
                &format!("{creator}\0{schema}\0{kind}"),
            )),
            "defaclrole" => oid(*creator),
            "defaclnamespace" => oid(snapshot.schema_named(schema).map_or(0, |found| found.oid)),
            "defaclobjtype" => text(kind),
            "defaclacl" => list.clone(),
            _ => Value::Null,
        },
    )
}

fn shared_label_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .security_labels
        .iter()
        .filter(|label| {
            matches!(
                label.object_kind.as_str(),
                "role" | "tablespace" | "database"
            )
        })
        .map(|label| {
            let (object, class, ..) =
                labeled_object(snapshot, &label.object_kind, &label.object_name);
            vec![
                oid(object),
                oid(class),
                text(crate::pg_objects::LABEL_PROVIDER),
                text(&label.label),
            ]
        })
        .collect()
}

fn transform_rows(snapshot: &CatalogSnapshot, columns: &[CatalogColumn]) -> Vec<Vec<Value>> {
    let function = |name: Option<&String>| {
        name.map_or_else(regproc_none, |name| {
            let found = snapshot.routines.iter().find(|routine| {
                routine.name == *name || format!("{}.{}", routine.schema, routine.name) == *name
            });
            regproc(found.map_or(0, |routine| routine.oid), name)
        })
    };
    each(
        columns,
        &snapshot.transforms,
        |transform, column| match column {
            "oid" => oid(hashed_oid(
                TRANSFORM_OIDS,
                &format!("{}\0{}", transform.type_name, transform.language),
            )),
            "trftype" => oid(crate::pg_objects::type_oid_named(&transform.type_name)),
            "trflang" => oid(routines::LANGUAGES
                .iter()
                .find(|language| language.name == transform.language)
                .map_or(0, |language| language.oid)),
            "trffromsql" => function(transform.from_sql.as_ref()),
            _ => function(transform.to_sql.as_ref()),
        },
    )
}

fn rows_as(
    snapshot: &CatalogSnapshot,
    relation: CatalogRelation,
    function: &str,
) -> SqlResult<Vec<Vec<Value>>> {
    let places: Vec<(Option<usize>, Value)> = crate::server_functions::declared_columns(function)
        .into_iter()
        .map(|(name, _)| {
            let otherwise = match name {
                "dbid" => oid(oids::DATABASE),
                "ownerid" => oid(oids::SESSION_USER),
                _ => Value::Null,
            };
            (relation.column_named(name), otherwise)
        })
        .collect();
    Ok(snapshot
        .rows(relation)?
        .iter()
        .map(|row| {
            places
                .iter()
                .map(|(place, otherwise)| {
                    place
                        .and_then(|at| row.get(at))
                        .unwrap_or(otherwise)
                        .clone()
                })
                .collect()
        })
        .collect())
}

fn stored_setting_rows(snapshot: &CatalogSnapshot) -> SqlResult<Vec<Vec<Value>>> {
    Ok(crate::roles::server_settings(&snapshot.access)?
        .into_iter()
        .zip(1i64..)
        .map(|((name, value), number)| {
            vec![
                Value::Null,
                Value::Null,
                int(number),
                Value::Text(name),
                Value::Text(value),
                flag(true),
                Value::Null,
            ]
        })
        .collect())
}

fn configuration_rows() -> Vec<Vec<Value>> {
    let folder = std::env::current_exe()
        .ok()
        .and_then(|program| program.parent().map(|folder| folder.display().to_string()));
    folder
        .map(|folder| ("BINDIR", folder))
        .into_iter()
        .chain([("VERSION", format!("EggDB {}", env!("CARGO_PKG_VERSION")))])
        .map(|(name, setting)| vec![text(name), Value::Text(setting)])
        .collect()
}

fn page_cache_bytes() -> i64 {
    crate::diagnostics::cache().map_or(0, |cache| {
        i64::try_from(cache.page_bytes.saturating_mul(cache.frames as u64)).unwrap_or(i64::MAX)
    })
}

fn publication_function_rows(
    snapshot: &CatalogSnapshot,
    names: &[Value],
) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for name in names.iter().flat_map(|names| match names {
        Value::Array(array) => array.items.clone(),
        other => vec![other.clone()],
    }) {
        let name = name.to_text().unwrap_or_default();
        if !snapshot
            .publications
            .iter()
            .any(|publication| publication.name == name)
        {
            return Err(SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("publication \"{name}\" does not exist"),
            ));
        }
        for row in publication_table_rows(snapshot) {
            let [publication, schema, table, columns, filter] = row.as_slice() else {
                continue;
            };
            if publication.to_text().as_deref() != Some(name.as_str()) {
                continue;
            }
            let found = snapshot.find_relation(
                Some(&schema.to_text().unwrap_or_default()),
                &table.to_text().unwrap_or_default(),
            );
            let Some(entry) = found.and_then(|at| snapshot.relations.get(at)) else {
                continue;
            };
            let numbers = match columns {
                Value::Array(array) => array
                    .items
                    .iter()
                    .filter_map(|column| entry.table()?.column_index(&column.to_text()?))
                    .map(|at| small(at as i64 + 1))
                    .collect(),
                _ => Vec::new(),
            };
            rows.push(vec![
                oid(super::relations::publication_oid(&name)),
                oid(entry.oid),
                super::relations::vector(ArrayElement::Int2Vector, numbers),
                filter.clone(),
            ]);
        }
    }
    Ok(rows)
}

/// The rows of a function whose answer is a relation of this catalog or a fact about the
/// process.
pub(crate) fn function_rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let from_catalog = |build: &dyn Fn(&CatalogSnapshot) -> SqlResult<Vec<Vec<Value>>>| {
        Some(super::snapshot::require().and_then(|snapshot| build(&snapshot)))
    };
    if let Some(rows) = super::object_functions::rows(name, values) {
        return Some(rows);
    }
    let relation = match name {
        "pg_show_all_settings" => Some(CatalogRelation::Settings),
        "pg_lock_status" => Some(CatalogRelation::Monitoring(MonitoringRelation::Locks)),
        "pg_prepared_xact" => Some(CatalogRelation::Monitoring(
            MonitoringRelation::PreparedXacts,
        )),
        "pg_available_extensions" | "pg_available_extension_versions" => {
            ServerRelation::named(name).map(CatalogRelation::Server)
        }
        _ => None,
    };
    if let Some(relation) = relation {
        return from_catalog(&|snapshot| rows_as(snapshot, relation, name));
    }
    Some(Ok(match name {
        "pg_show_all_file_settings" => return from_catalog(&stored_setting_rows),
        "pg_get_publication_tables" => {
            return from_catalog(&|snapshot| publication_function_rows(snapshot, values));
        }
        "pg_config" => configuration_rows(),
        "pg_get_shmem_allocations" => {
            let bytes = Value::BigInt(page_cache_bytes());
            vec![vec![text("page cache"), Value::Null, bytes.clone(), bytes]]
        }
        "pg_get_backend_memory_contexts" => {
            let mut row = vec![
                text("session"),
                Value::Null,
                text("statement"),
                int(1),
                list(ArrayElement::Integer, vec![int(1)]),
            ];
            row.extend(std::iter::repeat_n(Value::Null, 5));
            vec![row]
        }
        "pg_get_wait_events" => WAIT_EVENTS
            .iter()
            .map(|(kind, name, description)| vec![text(kind), text(name), text(description)])
            .collect(),
        "pg_extension_update_paths" | "pg_get_shmem_allocations_numa" | "pg_get_aios" => Vec::new(),
        _ => return None,
    }))
}

/// The database a name in `pg_database` stands for.
fn database_oid(snapshot: &CatalogSnapshot, name: &str) -> u32 {
    if name == snapshot.database {
        oids::DATABASE
    } else {
        other_database_oid(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_declared_relation_has_columns_and_an_oid_of_its_own() {
        let mut names = HashSet::new();
        let mut numbers = HashSet::new();
        for relation in ServerRelation::every() {
            assert!(!relation.columns().is_empty(), "{}", relation.name());
            assert!(names.insert(relation.name()), "{} twice", relation.name());
            assert!(
                numbers.insert(relation.oid()),
                "{} shares its OID",
                relation.name()
            );
            assert_eq!(ServerRelation::named(relation.name()), Some(relation));
        }
        assert!(names.contains("pg_stat_sys_tables") && names.contains("pg_transform"));
    }

    #[test]
    fn every_declared_column_has_a_type_the_engine_knows() {
        for line in DECLARATIONS.lines().filter(|line| line.ends_with(')')) {
            let columns = line
                .split_once('(')
                .map_or("", |(_, columns)| columns)
                .trim_end_matches(')');
            for (name, written) in crate::server_functions::pairs(columns) {
                assert!(
                    crate::server_functions::type_called(written).is_some(),
                    "{name} {written}: {line}"
                );
            }
        }
    }
}
