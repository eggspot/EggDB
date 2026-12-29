//! The server-level `sys` views SQL Server Management Studio reads when it connects and fills
//! Object Explorer: configuration, sessions, principals, files and file groups, partitions and
//! statistics, and the catalogs of features EggDB does not have (answered empty), so its queries
//! run unchanged.

use super::{CatalogRow, bit, int, text};
use crate::pg_catalog::{CatalogColumn, CatalogSnapshot};
use crate::types::{SqlType, Value};

const SYSNAME: SqlType = SqlType::Varchar(Some(128));
const DESCRIPTION: SqlType = SqlType::Varchar(Some(255));
const BIT: SqlType = SqlType::Boolean;
const INT: SqlType = SqlType::Integer;
const BIGINT: SqlType = SqlType::BigInt;
const STAMP: SqlType = SqlType::Timestamp(None);
const DATABASE_ID: i64 = 5;
const SESSION_ID: i64 = 51;
const PRIMARY_FILEGROUP: i64 = 1;

const fn column(name: &'static str, sql_type: SqlType) -> CatalogColumn {
    CatalogColumn { name, sql_type }
}

/// A server-level `sys` view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ServerView {
    Configurations,
    ExecSessions,
    DatabaseEncryptionKeys,
    SymmetricKeys,
    AsymmetricKeys,
    Certificates,
    KeyEncryptions,
    OpenKeys,
    CryptProperties,
    ExecRequests,
    ExecQueryStats,
    ServerPrincipals,
    DatabasePrincipals,
    Filegroups,
    DataSpaces,
    DatabaseFiles,
    MasterFiles,
    Partitions,
    Stats,
    ComputedColumns,
    XmlIndexes,
    FulltextIndexes,
    ChangeTrackingTables,
    ChangeTrackingDatabases,
    Periods,
    Synonyms,
    AssemblyTypes,
    TableTypes,
    TimeZoneInfo,
    Endpoints,
    TcpEndpoints,
}

const CONFIGURATIONS: &[CatalogColumn] = &[
    column("configuration_id", INT),
    column("name", SYSNAME),
    column("value", INT),
    column("minimum", INT),
    column("maximum", INT),
    column("value_in_use", INT),
    column("description", DESCRIPTION),
    column("is_dynamic", BIT),
    column("is_advanced", BIT),
];

const EXEC_SESSIONS: &[CatalogColumn] = &[
    column("session_id", INT),
    column("login_time", STAMP),
    column("host_name", SYSNAME),
    column("program_name", SYSNAME),
    column("login_name", SYSNAME),
    column("status", SYSNAME),
    column("database_id", INT),
    column("is_user_process", BIT),
];

const EXEC_REQUESTS: &[CatalogColumn] = &[
    column("session_id", INT),
    column("request_id", INT),
    column("start_time", STAMP),
    column("status", SYSNAME),
    column("command", SYSNAME),
    column("database_id", INT),
    column("wait_type", SYSNAME),
    column("total_elapsed_time", INT),
    column("statement_text", SqlType::Text),
];

const EXEC_QUERY_STATS: &[CatalogColumn] = &[
    column("query_hash", SqlType::Bytea),
    column("execution_count", BIGINT),
    column("total_worker_time", BIGINT),
    column("total_elapsed_time", BIGINT),
    column("min_elapsed_time", BIGINT),
    column("max_elapsed_time", BIGINT),
    column("total_rows", BIGINT),
    column("statement_text", SqlType::Text),
];

const PRINCIPALS: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("principal_id", INT),
    column("sid", SqlType::Bytea),
    column("type", SqlType::Varchar(Some(1))),
    column("type_desc", SYSNAME),
    column("is_disabled", BIT),
    column("create_date", STAMP),
    column("modify_date", STAMP),
    column("default_database_name", SYSNAME),
    column("default_schema_name", SYSNAME),
    column("is_fixed_role", BIT),
];

const DATA_SPACES: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("data_space_id", INT),
    column("type", SqlType::Varchar(Some(2))),
    column("type_desc", SYSNAME),
    column("is_default", BIT),
    column("is_system", BIT),
    column("is_read_only", BIT),
];

const FILES: &[CatalogColumn] = &[
    column("database_id", INT),
    column("file_id", INT),
    column("type", SqlType::SmallInt),
    column("type_desc", SYSNAME),
    column("data_space_id", INT),
    column("name", SYSNAME),
    column("physical_name", SqlType::Varchar(Some(260))),
    column("state", SqlType::SmallInt),
    column("state_desc", SYSNAME),
    column("size", INT),
    column("max_size", INT),
    column("growth", INT),
    column("is_percent_growth", BIT),
    column("is_read_only", BIT),
];

const PARTITIONS: &[CatalogColumn] = &[
    column("partition_id", BIGINT),
    column("object_id", INT),
    column("index_id", INT),
    column("partition_number", INT),
    column("rows", BIGINT),
    column("data_compression", SqlType::SmallInt),
    column("data_compression_desc", SYSNAME),
];

const STATS: &[CatalogColumn] = &[
    column("object_id", INT),
    column("name", SYSNAME),
    column("stats_id", INT),
    column("auto_created", BIT),
    column("user_created", BIT),
    column("no_recompute", BIT),
];

const NAMED_OBJECT_COLUMNS: &[CatalogColumn] = &[
    column("object_id", INT),
    column("name", SYSNAME),
    column("column_id", INT),
    column("definition", SqlType::Text),
];

const CHANGE_TRACKING_TABLES: &[CatalogColumn] = &[
    column("object_id", INT),
    column("is_track_columns_updated_on", BIT),
    column("min_valid_version", BIGINT),
];

const CHANGE_TRACKING_DATABASES: &[CatalogColumn] = &[
    column("database_id", INT),
    column("is_auto_cleanup_on", BIT),
    column("retention_period", INT),
    column("retention_period_units_desc", SYSNAME),
];

const TIME_ZONE_INFO: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("current_utc_offset", SqlType::Varchar(Some(12))),
    column("is_currently_dst", BIT),
];

const ENDPOINTS: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("endpoint_id", INT),
    column("principal_id", INT),
    column("protocol", SqlType::SmallInt),
    column("protocol_desc", SqlType::Varchar(Some(60))),
    column("type", SqlType::SmallInt),
    column("type_desc", SqlType::Varchar(Some(60))),
    column("state", SqlType::SmallInt),
    column("state_desc", SqlType::Varchar(Some(60))),
    column("is_admin_endpoint", BIT),
];

const TCP_ENDPOINTS: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("endpoint_id", INT),
    column("principal_id", INT),
    column("protocol", SqlType::SmallInt),
    column("protocol_desc", SqlType::Varchar(Some(60))),
    column("type", SqlType::SmallInt),
    column("type_desc", SqlType::Varchar(Some(60))),
    column("state", SqlType::SmallInt),
    column("state_desc", SqlType::Varchar(Some(60))),
    column("is_admin_endpoint", BIT),
    column("port", INT),
    column("is_dynamic_port", BIT),
    column("ip_address", SqlType::Varchar(Some(45))),
];

const TYPE_COLUMNS: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("user_type_id", INT),
    column("schema_id", INT),
    column("is_table_type", BIT),
];

const DATABASE_ENCRYPTION_KEYS: &[CatalogColumn] = &[
    column("database_id", INT),
    column("encryption_state", INT),
    column("create_date", SqlType::Timestamp(Some(3))),
    column("regenerate_date", SqlType::Timestamp(Some(3))),
    column("key_algorithm", SqlType::Varchar(Some(32))),
    column("key_length", INT),
    column("encryptor_type", SqlType::Varchar(Some(32))),
    column("encryptor_name", SYSNAME),
    column("percent_complete", SqlType::Real),
    column("encryption_state_desc", SqlType::Varchar(Some(32))),
    column("encryption_scan_state", INT),
    column("encryption_scan_state_desc", SqlType::Varchar(Some(32))),
];

fn database_encryption_key_rows(
    columns: &'static [CatalogColumn],
    snapshot: &CatalogSnapshot,
) -> Vec<Vec<Value>> {
    let Some(key) = &snapshot.database_key else {
        return Vec::new();
    };
    let encrypted = crate::encryption_commands::current().encrypted;
    let (algorithm, bits) = key
        .algorithm
        .split_once('_')
        .unwrap_or((&key.algorithm, "256"));
    let (state, words) = if encrypted {
        (3, "ENCRYPTED")
    } else {
        (1, "UNENCRYPTED")
    };
    let kind = if key.protector.asymmetric_key {
        "ASYMMETRIC KEY"
    } else {
        "CERTIFICATE"
    };
    vec![
        CatalogRow::new(columns)
            .set("database_id", int(DATABASE_ID))
            .set("encryption_state", int(state))
            .set("create_date", Value::Timestamp(key.created))
            .set("regenerate_date", Value::Timestamp(key.regenerated))
            .set("key_algorithm", text(&algorithm.to_ascii_uppercase()))
            .set("key_length", int(bits.parse().unwrap_or(192)))
            .set("encryptor_type", text(kind))
            .set("encryptor_name", text(&key.protector.name))
            .set("percent_complete", Value::Real(0.0))
            .set("encryption_state_desc", text(words))
            .set("encryption_scan_state", int(if encrypted { 4 } else { 0 }))
            .set(
                "encryption_scan_state_desc",
                text(if encrypted { "COMPLETE" } else { "NONE" }),
            )
            .done(),
    ]
}

impl ServerView {
    pub(crate) const ALL: [Self; 31] = [
        Self::Configurations,
        Self::ExecSessions,
        Self::DatabaseEncryptionKeys,
        Self::SymmetricKeys,
        Self::AsymmetricKeys,
        Self::Certificates,
        Self::KeyEncryptions,
        Self::OpenKeys,
        Self::CryptProperties,
        Self::ExecRequests,
        Self::ExecQueryStats,
        Self::ServerPrincipals,
        Self::DatabasePrincipals,
        Self::Filegroups,
        Self::DataSpaces,
        Self::DatabaseFiles,
        Self::MasterFiles,
        Self::Partitions,
        Self::Stats,
        Self::ComputedColumns,
        Self::XmlIndexes,
        Self::FulltextIndexes,
        Self::ChangeTrackingTables,
        Self::ChangeTrackingDatabases,
        Self::Periods,
        Self::Synonyms,
        Self::AssemblyTypes,
        Self::TableTypes,
        Self::TimeZoneInfo,
        Self::Endpoints,
        Self::TcpEndpoints,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Configurations => "configurations",
            Self::ExecSessions => "dm_exec_sessions",
            Self::DatabaseEncryptionKeys => "dm_database_encryption_keys",
            Self::SymmetricKeys => "symmetric_keys",
            Self::AsymmetricKeys => "asymmetric_keys",
            Self::Certificates => "certificates",
            Self::KeyEncryptions => "key_encryptions",
            Self::OpenKeys => "openkeys",
            Self::CryptProperties => "crypt_properties",
            Self::ExecRequests => "dm_exec_requests",
            Self::ExecQueryStats => "dm_exec_query_stats",
            Self::ServerPrincipals => "server_principals",
            Self::DatabasePrincipals => "database_principals",
            Self::Filegroups => "filegroups",
            Self::DataSpaces => "data_spaces",
            Self::DatabaseFiles => "database_files",
            Self::MasterFiles => "master_files",
            Self::Partitions => "partitions",
            Self::Stats => "stats",
            Self::ComputedColumns => "computed_columns",
            Self::XmlIndexes => "xml_indexes",
            Self::FulltextIndexes => "fulltext_indexes",
            Self::ChangeTrackingTables => "change_tracking_tables",
            Self::ChangeTrackingDatabases => "change_tracking_databases",
            Self::Periods => "periods",
            Self::Synonyms => "synonyms",
            Self::AssemblyTypes => "assembly_types",
            Self::TableTypes => "table_types",
            Self::TimeZoneInfo => "time_zone_info",
            Self::Endpoints => "endpoints",
            Self::TcpEndpoints => "tcp_endpoints",
        }
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|view| view.name().eq_ignore_ascii_case(name))
    }

    pub(crate) fn columns(self) -> &'static [CatalogColumn] {
        match self {
            Self::Configurations => CONFIGURATIONS,
            Self::ExecSessions => EXEC_SESSIONS,
            Self::DatabaseEncryptionKeys => DATABASE_ENCRYPTION_KEYS,
            Self::SymmetricKeys => super::keys::SYMMETRIC_KEYS,
            Self::AsymmetricKeys => super::keys::ASYMMETRIC_KEYS,
            Self::Certificates => super::keys::CERTIFICATES,
            Self::KeyEncryptions => super::keys::KEY_ENCRYPTIONS,
            Self::OpenKeys => super::keys::OPENKEYS,
            Self::CryptProperties => super::keys::CRYPT_PROPERTIES,
            Self::ExecRequests => EXEC_REQUESTS,
            Self::ExecQueryStats => EXEC_QUERY_STATS,
            Self::ServerPrincipals | Self::DatabasePrincipals => PRINCIPALS,
            Self::Filegroups | Self::DataSpaces => DATA_SPACES,
            Self::DatabaseFiles | Self::MasterFiles => FILES,
            Self::Partitions => PARTITIONS,
            Self::Stats => STATS,
            Self::ComputedColumns
            | Self::XmlIndexes
            | Self::FulltextIndexes
            | Self::Periods
            | Self::Synonyms => NAMED_OBJECT_COLUMNS,
            Self::ChangeTrackingTables => CHANGE_TRACKING_TABLES,
            Self::ChangeTrackingDatabases => CHANGE_TRACKING_DATABASES,
            Self::AssemblyTypes | Self::TableTypes => TYPE_COLUMNS,
            Self::TimeZoneInfo => TIME_ZONE_INFO,
            Self::Endpoints => ENDPOINTS,
            Self::TcpEndpoints => TCP_ENDPOINTS,
        }
    }
}

fn principal(
    columns: &'static [CatalogColumn],
    name: &str,
    id: i64,
    kind: &str,
    kind_desc: &str,
    fixed_role: bool,
    database: &str,
) -> Vec<Value> {
    CatalogRow::new(columns)
        .set("name", text(name))
        .set("principal_id", int(id))
        .set("type", text(kind))
        .set("type_desc", text(kind_desc))
        .set("is_disabled", bit(false))
        .set("default_database_name", text(database))
        .set("default_schema_name", text("dbo"))
        .set("is_fixed_role", bit(fixed_role))
        .done()
}

fn file(
    columns: &'static [CatalogColumn],
    snapshot: &CatalogSnapshot,
    file_id: i64,
    log: bool,
) -> Vec<Value> {
    CatalogRow::new(columns)
        .set("database_id", int(DATABASE_ID))
        .set("file_id", int(file_id))
        .set("type", Value::SmallInt(i16::from(log)))
        .set("type_desc", text(if log { "LOG" } else { "ROWS" }))
        .set(
            "data_space_id",
            int(if log { 0 } else { PRIMARY_FILEGROUP }),
        )
        .set(
            "name",
            text(&format!(
                "{}{}",
                snapshot.database,
                if log { "_log" } else { "" }
            )),
        )
        .set("physical_name", text(&format!("{}.egg", snapshot.database)))
        .set("state", Value::SmallInt(0))
        .set("state_desc", text("ONLINE"))
        .set("size", int(128))
        .set("max_size", int(-1))
        .set("growth", int(8192))
        .set("is_percent_growth", bit(false))
        .set("is_read_only", bit(false))
        .done()
}

fn utc_offset_text(offset_seconds: i32) -> String {
    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let minutes = offset_seconds.unsigned_abs() / 60;
    format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

fn time_zone_rows(columns: &'static [CatalogColumn]) -> Vec<Vec<Value>> {
    let now = crate::datetime::statement_now();
    crate::time_zones::windows_zone_names()
        .filter_map(crate::time_zones::TimeZone::windows)
        .map(|(name, zone)| {
            CatalogRow::new(columns)
                .set("name", text(name))
                .set(
                    "current_utc_offset",
                    text(&utc_offset_text(zone.offset_at(now))),
                )
                .set("is_currently_dst", bit(zone.is_dst_at(now)))
                .done()
        })
        .collect()
}

struct EndpointRow<'e> {
    name: &'e str,
    id: i64,
    protocol: &'e str,
    kind: &'e str,
    state: &'e str,
    admin: bool,
    port: i64,
    address: Option<&'e str>,
}

fn built_in_endpoint<'e>(name: &'e str, id: i64, protocol: &'e str) -> EndpointRow<'e> {
    EndpointRow {
        name,
        id,
        protocol,
        kind: "TSQL",
        state: "STARTED",
        admin: id == 1,
        port: 0,
        address: None,
    }
}

fn endpoint_rows(
    columns: &'static [CatalogColumn],
    snapshot: &CatalogSnapshot,
    view: ServerView,
) -> Vec<Vec<Value>> {
    let tcp_only = view == ServerView::TcpEndpoints;
    let built_in = [
        built_in_endpoint("Dedicated Admin Connection", 1, "TCP"),
        built_in_endpoint("TSQL Local Machine", 2, "SHARED_MEMORY"),
        built_in_endpoint("TSQL Named Pipes", 3, "NAMED_PIPES"),
        built_in_endpoint("TSQL Default TCP", 4, "TCP"),
    ];
    let created = snapshot.endpoints.iter().map(|endpoint| EndpointRow {
        name: &endpoint.name,
        id: endpoint.endpoint_id(),
        protocol: &endpoint.protocol,
        kind: &endpoint.payload,
        state: &endpoint.state,
        admin: false,
        port: endpoint.port.map_or(0, i64::from),
        address: endpoint.address.as_deref(),
    });
    built_in
        .into_iter()
        .chain(created)
        .filter(|endpoint| !tcp_only || endpoint.protocol == "TCP")
        .map(|endpoint| {
            let protocol = match endpoint.protocol {
                "HTTP" => 1,
                "TCP" => 2,
                "NAMED_PIPES" => 3,
                "SHARED_MEMORY" => 4,
                _ => 5,
            };
            let kind = match endpoint.kind {
                "SOAP" => 1,
                "TSQL" => 2,
                "SERVICE_BROKER" => 3,
                _ => 4,
            };
            let state = match endpoint.state {
                "STARTED" => 0,
                "STOPPED" => 1,
                _ => 2,
            };
            let row = CatalogRow::new(columns)
                .set("name", text(endpoint.name))
                .set("endpoint_id", int(endpoint.id))
                .set("principal_id", int(1))
                .set("protocol", Value::SmallInt(protocol))
                .set("protocol_desc", text(endpoint.protocol))
                .set("type", Value::SmallInt(kind))
                .set("type_desc", text(endpoint.kind))
                .set("state", Value::SmallInt(state))
                .set("state_desc", text(endpoint.state))
                .set("is_admin_endpoint", bit(endpoint.admin));
            if !tcp_only {
                return row.done();
            }
            row.set("port", int(endpoint.port))
                .set("is_dynamic_port", bit(endpoint.id == 1))
                .set("ip_address", endpoint.address.map_or(Value::Null, text))
                .done()
        })
        .collect()
}

pub(crate) fn rows(snapshot: &CatalogSnapshot, view: ServerView) -> Vec<Vec<Value>> {
    let columns = view.columns();
    let user = crate::pg_catalog::session_user().unwrap_or_else(|| "eggdb".to_owned());
    match view {
        ServerView::Configurations => [
            (
                1544,
                "max server memory (MB)",
                2_147_483_647,
                "Maximum size of server memory (MB)",
                true,
                true,
            ),
            (
                1543,
                "min server memory (MB)",
                0,
                "Minimum size of server memory (MB)",
                true,
                true,
            ),
            (
                518,
                "show advanced options",
                0,
                "show advanced options",
                true,
                false,
            ),
            (
                1539,
                "max degree of parallelism",
                0,
                "maximum degree of parallelism",
                true,
                true,
            ),
            (
                16_387,
                "xp_cmdshell",
                0,
                "Enable or disable command shell",
                true,
                true,
            ),
            (
                1568,
                "default trace enabled",
                0,
                "Enable or disable the default trace",
                true,
                true,
            ),
        ]
        .into_iter()
        .map(|(id, name, value, description, dynamic, advanced)| {
            CatalogRow::new(columns)
                .set("configuration_id", int(id))
                .set("name", text(name))
                .set("value", int(value))
                .set("minimum", int(0))
                .set("maximum", int(2_147_483_647))
                .set("value_in_use", int(value))
                .set("description", text(description))
                .set("is_dynamic", bit(dynamic))
                .set("is_advanced", bit(advanced))
                .done()
        })
        .collect(),
        ServerView::ExecSessions if !crate::session_activity::sessions().is_empty() => {
            crate::session_activity::sessions()
                .into_iter()
                .map(|session| {
                    CatalogRow::new(columns)
                        .set("session_id", int(i64::from(session.pid)))
                        .set("login_time", Value::Timestamp(session.backend_start))
                        .set("host_name", text(&session.client))
                        .set("program_name", text(&session.application))
                        .set("login_name", text(&session.user))
                        .set(
                            "status",
                            text(if session.state == "active" {
                                "running"
                            } else {
                                "sleeping"
                            }),
                        )
                        .set("database_id", int(DATABASE_ID))
                        .set("is_user_process", bit(true))
                        .done()
                })
                .collect()
        }
        ServerView::ExecRequests => {
            let sessions = crate::session_activity::sessions();
            if sessions.is_empty() {
                vec![
                    CatalogRow::new(columns)
                        .set("session_id", int(SESSION_ID))
                        .set("request_id", int(0))
                        .set("status", text("running"))
                        .set("command", text("SELECT"))
                        .set("database_id", int(DATABASE_ID))
                        .set("total_elapsed_time", int(0))
                        .done(),
                ]
            } else {
                sessions
                    .into_iter()
                    .filter(|session| session.state == "active")
                    .map(|session| {
                        let started = session.query_start.unwrap_or(session.state_change);
                        let command = session
                            .query
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_ascii_uppercase();
                        CatalogRow::new(columns)
                            .set("session_id", int(i64::from(session.pid)))
                            .set("request_id", int(0))
                            .set("start_time", Value::Timestamp(started))
                            .set("status", text("running"))
                            .set("command", text(&command))
                            .set("database_id", int(DATABASE_ID))
                            .set(
                                "total_elapsed_time",
                                int(crate::session_activity::seconds_since(started)
                                    .saturating_mul(1000)),
                            )
                            .set("statement_text", text(&session.query))
                            .done()
                    })
                    .collect()
            }
        }
        ServerView::ExecQueryStats => crate::statement_statistics::statistics()
            .into_iter()
            .map(|statistics| {
                let micros = |ms: f64| Value::BigInt((ms * 1000.0).round() as i64);
                CatalogRow::new(columns)
                    .set(
                        "query_hash",
                        Value::Bytea(statistics.query_id.to_be_bytes().to_vec()),
                    )
                    .set(
                        "execution_count",
                        Value::BigInt(i64::try_from(statistics.calls).unwrap_or(i64::MAX)),
                    )
                    .set("total_worker_time", micros(statistics.total_ms))
                    .set("total_elapsed_time", micros(statistics.total_ms))
                    .set("min_elapsed_time", micros(statistics.min_ms))
                    .set("max_elapsed_time", micros(statistics.max_ms))
                    .set(
                        "total_rows",
                        Value::BigInt(i64::try_from(statistics.rows).unwrap_or(i64::MAX)),
                    )
                    .set("statement_text", text(&statistics.query))
                    .done()
            })
            .collect(),
        ServerView::DatabaseEncryptionKeys => database_encryption_key_rows(columns, snapshot),
        ServerView::SymmetricKeys => super::keys::symmetric_key_rows(snapshot),
        ServerView::AsymmetricKeys => super::keys::asymmetric_key_rows(snapshot),
        ServerView::Certificates => super::keys::certificate_rows(snapshot),
        ServerView::KeyEncryptions => super::keys::key_encryption_rows(snapshot),
        ServerView::OpenKeys => super::keys::open_key_rows(snapshot),
        ServerView::CryptProperties => super::keys::crypt_property_rows(snapshot),
        ServerView::ExecSessions => vec![
            CatalogRow::new(columns)
                .set("session_id", int(SESSION_ID))
                .set("host_name", text("localhost"))
                .set("program_name", text(""))
                .set("login_name", text(&user))
                .set("status", text("running"))
                .set("database_id", int(DATABASE_ID))
                .set("is_user_process", bit(true))
                .done(),
        ],
        ServerView::ServerPrincipals => vec![
            principal(
                columns,
                &user,
                1,
                "S",
                "SQL_LOGIN",
                false,
                &snapshot.database,
            ),
            principal(columns, "sysadmin", 3, "R", "SERVER_ROLE", true, "master"),
            principal(columns, "public", 2, "R", "SERVER_ROLE", true, "master"),
        ],
        ServerView::DatabasePrincipals => vec![
            principal(
                columns,
                "dbo",
                1,
                "S",
                "SQL_USER",
                false,
                &snapshot.database,
            ),
            principal(
                columns,
                "public",
                0,
                "R",
                "DATABASE_ROLE",
                false,
                &snapshot.database,
            ),
            principal(
                columns,
                "db_owner",
                16_384,
                "R",
                "DATABASE_ROLE",
                true,
                &snapshot.database,
            ),
        ],
        ServerView::Filegroups | ServerView::DataSpaces => vec![
            CatalogRow::new(columns)
                .set("name", text("PRIMARY"))
                .set("data_space_id", int(PRIMARY_FILEGROUP))
                .set("type", text("FG"))
                .set("type_desc", text("ROWS_FILEGROUP"))
                .set("is_default", bit(true))
                .set("is_system", bit(false))
                .set("is_read_only", bit(false))
                .done(),
        ],
        ServerView::DatabaseFiles | ServerView::MasterFiles => {
            vec![
                file(columns, snapshot, 1, false),
                file(columns, snapshot, 2, true),
            ]
        }
        ServerView::ChangeTrackingDatabases
        | ServerView::ChangeTrackingTables
        | ServerView::Partitions
        | ServerView::Stats
        | ServerView::ComputedColumns
        | ServerView::XmlIndexes
        | ServerView::FulltextIndexes
        | ServerView::Periods
        | ServerView::Synonyms
        | ServerView::AssemblyTypes
        | ServerView::TableTypes => Vec::new(),
        ServerView::TimeZoneInfo => time_zone_rows(columns),
        ServerView::Endpoints | ServerView::TcpEndpoints => endpoint_rows(columns, snapshot, view),
    }
}
