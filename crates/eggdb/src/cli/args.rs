use super::byte_argument::ByteArgument;
use super::failure::Failure;
use super::render;
use eggdb_commands::{CursorList, CursorRefusal, check_cursor, decode_cursor, shown_cursor};
use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

const SMALLEST_PAGE_SIZE: usize = 4096;
const LARGEST_PAGE_SIZE: usize = 65536;
const MOST_TIME_LIMIT_SECONDS: u64 = 300;
const MOST_CALL_GAP_MS: u64 = 10_000;
const MOST_BUSY_TIMEOUT_MS: u64 = 3_600_000;
const SMALLEST_CONNECTION_MEMORY: usize = 1 << 20;
const SMALLEST_MEMORY_LIMIT: usize = 16 << 20;
const MOST_LOCK_DAYS: u64 = 36_500;
const DEFAULT_EXTENSION_PORT: u16 = 7400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandName {
    Create,
    Put,
    Get,
    Del,
    Scan,
    Check,
    Stats,
    Backup,
    Compact,
    Ui,
    Gui,
    Export,
    Import,
    Sql,
    Serve,
    Shell,
    Restore,
    Follow,
    Mcp,
    Audit,
    Collection,
    Ttl,
    Expire,
    Persist,
    Incr,
    Decr,
    Cas,
    Explain,
    Table,
    Row,
    Memory,
    Rdf,
    Graph,
    Document,
    Search,
    Resp,
    Question,
    Sqlite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectionAction {
    List,
    Add,
    Delete,
    Move,
}

/// What `eggdb memory` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryVerb {
    Add,
    Get,
    Delete,
}

/// What `eggdb graph` does: run a Cypher query that only reads (`get`) or one that may write
/// (`run`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphVerb {
    Get,
    Run,
}

/// What `eggdb sqlite` does: compare two databases, report how a file uses its pages, bring back
/// what a damaged file still holds, or copy a file by its differing pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqliteVerb {
    Diff,
    Show,
    Restore,
    Copy,
}

/// What `eggdb rdf` does: run a SPARQL query (`get`) or a SPARQL update (`run`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RdfVerb {
    Get,
    Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableAction {
    List,
    Show,
    Sample,
}

impl TableAction {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Show => "show",
            Self::Sample => "sample",
        }
    }
}

impl CommandName {
    #[cfg(test)]
    pub(crate) const ALL: [Self; 38] = [
        Self::Create,
        Self::Put,
        Self::Get,
        Self::Del,
        Self::Scan,
        Self::Ttl,
        Self::Expire,
        Self::Persist,
        Self::Incr,
        Self::Decr,
        Self::Cas,
        Self::Check,
        Self::Stats,
        Self::Backup,
        Self::Compact,
        Self::Ui,
        Self::Gui,
        Self::Export,
        Self::Import,
        Self::Sql,
        Self::Explain,
        Self::Table,
        Self::Row,
        Self::Memory,
        Self::Rdf,
        Self::Graph,
        Self::Document,
        Self::Search,
        Self::Resp,
        Self::Question,
        Self::Sqlite,
        Self::Serve,
        Self::Shell,
        Self::Restore,
        Self::Follow,
        Self::Collection,
        Self::Mcp,
        Self::Audit,
    ];

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::from_name(name.as_bytes())
    }

    fn from_name(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"create" => Self::Create,
            b"put" => Self::Put,
            b"get" => Self::Get,
            b"del" | b"delete" => Self::Del,
            b"scan" => Self::Scan,
            b"check" => Self::Check,
            b"stats" => Self::Stats,
            b"backup" => Self::Backup,
            b"compact" => Self::Compact,
            b"ui" => Self::Ui,
            b"gui" => Self::Gui,
            b"export" => Self::Export,
            b"import" => Self::Import,
            b"sql" => Self::Sql,
            b"serve" => Self::Serve,
            b"shell" => Self::Shell,
            b"restore" => Self::Restore,
            b"follow" => Self::Follow,
            b"mcp" => Self::Mcp,
            b"audit" => Self::Audit,
            b"collection" => Self::Collection,
            b"ttl" => Self::Ttl,
            b"expire" => Self::Expire,
            b"persist" => Self::Persist,
            b"incr" => Self::Incr,
            b"decr" => Self::Decr,
            b"cas" => Self::Cas,
            b"explain" => Self::Explain,
            b"table" => Self::Table,
            b"row" => Self::Row,
            b"memory" => Self::Memory,
            b"rdf" => Self::Rdf,
            b"graph" => Self::Graph,
            b"document" => Self::Document,
            b"search" => Self::Search,
            b"resp" => Self::Resp,
            b"question" => Self::Question,
            b"sqlite" => Self::Sqlite,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Put => "put",
            Self::Get => "get",
            Self::Del => "del",
            Self::Scan => "scan",
            Self::Check => "check",
            Self::Stats => "stats",
            Self::Backup => "backup",
            Self::Compact => "compact",
            Self::Ui => "ui",
            Self::Gui => "gui",
            Self::Export => "export",
            Self::Import => "import",
            Self::Sql => "sql",
            Self::Serve => "serve",
            Self::Shell => "shell",
            Self::Restore => "restore",
            Self::Follow => "follow",
            Self::Mcp => "mcp",
            Self::Audit => "audit",
            Self::Collection => "collection",
            Self::Ttl => "ttl",
            Self::Expire => "expire",
            Self::Persist => "persist",
            Self::Incr => "incr",
            Self::Decr => "decr",
            Self::Cas => "cas",
            Self::Explain => "explain",
            Self::Table => "table",
            Self::Row => "row",
            Self::Memory => "memory",
            Self::Rdf => "rdf",
            Self::Graph => "graph",
            Self::Document => "document",
            Self::Search => "search",
            Self::Resp => "resp",
            Self::Question => "question",
            Self::Sqlite => "sqlite",
        }
    }

    pub(crate) fn is_noun(self) -> bool {
        matches!(
            self,
            Self::Collection
                | Self::Table
                | Self::Row
                | Self::Memory
                | Self::Rdf
                | Self::Graph
                | Self::Document
                | Self::Search
                | Self::Resp
                | Self::Question
                | Self::Sqlite
        )
    }

    pub(crate) fn takes_format_option(self) -> bool {
        self.takes(OptionName::Format)
    }

    fn takes(self, option: OptionName) -> bool {
        match option {
            OptionName::Cache
            | OptionName::BusyTimeout
            | OptionName::KeyFile
            | OptionName::KeySource
            | OptionName::KeyStore
            | OptionName::Help
            | OptionName::Version => true,
            OptionName::Color => true,
            OptionName::Format | OptionName::Json => {
                !matches!(self, Self::Ui | Self::Gui | Self::Shell | Self::Mcp)
            }
            OptionName::Mono | OptionName::Ascii => self == Self::Ui,
            OptionName::ReadOnly => {
                matches!(
                    self,
                    Self::Ui | Self::Gui | Self::Serve | Self::Shell | Self::Sql
                )
            }
            OptionName::Verify => self == Self::Audit,
            OptionName::Kql | OptionName::Sparql => self == Self::Sql,
            OptionName::PageSize => matches!(self, Self::Create | Self::Import),
            OptionName::LockDays => self == Self::Backup,
            OptionName::ForRelease => self == Self::Backup,
            OptionName::Differential
            | OptionName::Keep
            | OptionName::KeepDays
            | OptionName::Clone => self == Self::Backup,
            OptionName::BackupKeyFile => matches!(self, Self::Backup | Self::Restore),
            OptionName::NewKeyFile
            | OptionName::NewKeySource
            | OptionName::KeyOnly
            | OptionName::RemoveEncryption => self == Self::Compact,
            OptionName::ArchiveChanges => matches!(
                self,
                Self::Serve
                    | Self::Sql
                    | Self::Shell
                    | Self::Put
                    | Self::Del
                    | Self::Incr
                    | Self::Decr
                    | Self::Cas
                    | Self::Expire
                    | Self::Persist
                    | Self::Import
            ),
            OptionName::Compress => matches!(
                self,
                Self::Put
                    | Self::Import
                    | Self::Sql
                    | Self::Serve
                    | Self::Shell
                    | Self::Restore
                    | Self::Follow
                    | Self::Create
            ),
            OptionName::Create => {
                matches!(
                    self,
                    Self::Put
                        | Self::Import
                        | Self::Sql
                        | Self::Serve
                        | Self::Shell
                        | Self::Restore
                        | Self::Follow
                )
            }
            OptionName::Listen
            | OptionName::MysqlListen
            | OptionName::TdsListen
            | OptionName::MetricsListen
            | OptionName::MovesListen
            | OptionName::McpListen
            | OptionName::RespListen
            | OptionName::MemcachedListen
            | OptionName::ZookeeperListen
            | OptionName::EtcdListen
            | OptionName::ConnectListen
            | OptionName::EsListen
            | OptionName::EsUsers
            | OptionName::EsPermissionField
            | OptionName::MongoListen
            | OptionName::MongoReplicaSet
            | OptionName::BoltListen
            | OptionName::GremlinListen
            | OptionName::ReplicationListen
            | OptionName::ReplicaOf
            | OptionName::ReplicaOfCa
            | OptionName::SynchronousReplicas
            | OptionName::ReplicationPeers
            | OptionName::ReplicationAdvertise
            | OptionName::FailoverAfter
            | OptionName::StandbyOf
            | OptionName::ApplyDelay
            | OptionName::CdcCapture
            | OptionName::PgReplication
            | OptionName::Cluster
            | OptionName::Quorum
            | OptionName::IdleExit
            | OptionName::PageStore
            | OptionName::EdgeOf
            | OptionName::Region
            | OptionName::SyncListen
            | OptionName::CouchListen
            | OptionName::FleetListen
            | OptionName::TenantDatabases
            | OptionName::TenantApiListen
            | OptionName::FleetReport
            | OptionName::FleetCluster
            | OptionName::FleetClass
            | OptionName::EdgeCache
            | OptionName::PageStoreDisk
            | OptionName::MultiPrimary
            | OptionName::MultiPrimaryNode
            | OptionName::QuorumNode
            | OptionName::QuorumReplicas
            | OptionName::QuorumResolution
            | OptionName::ClusterNode
            | OptionName::ClusterSeed
            | OptionName::ClusterCa
            | OptionName::CdcWebhook
            | OptionName::OtlpEndpoint
            | OptionName::CdcQueue
            | OptionName::CdcTopic
            | OptionName::StompListen
            | OptionName::CqlListen
            | OptionName::S3Listen
            | OptionName::ObservabilityListen
            | OptionName::RestoreFrom
            | OptionName::RestListen
            | OptionName::Http3Listen
            | OptionName::ClickhouseListen
            | OptionName::TrinoListen
            | OptionName::FlightListen
            | OptionName::GrpcListen
            | OptionName::SparqlListen
            | OptionName::SmtpListen
            | OptionName::SmtpRelay
            | OptionName::MailDomain
            | OptionName::ImapListen
            | OptionName::JmapListen
            | OptionName::DavListen
            | OptionName::DynamodbListen
            | OptionName::KafkaListen
            | OptionName::AmqpListen
            | OptionName::MqttListen
            | OptionName::SqsListen
            | OptionName::NatsListen
            | OptionName::SyslogListen
            | OptionName::RespMaxMemory
            | OptionName::MemcachedMaxMemory
            | OptionName::NatsNkey
            | OptionName::NatsRemote
            | OptionName::ExtensionListen
            | OptionName::OpcuaSubscribe
            | OptionName::SparkplugSubscribe
            | OptionName::ModbusPoll
            | OptionName::RespEviction
            | OptionName::McpTokenFile
            | OptionName::McpTables
            | OptionName::LogBatches
            | OptionName::RespCluster
            | OptionName::User
            | OptionName::Database
            | OptionName::MaxConnections
            | OptionName::MaxConnectionMemory
            | OptionName::MemoryLimit
            | OptionName::LogSlowStatements
            | OptionName::StatementStatistics
            | OptionName::IdleTimeout
            | OptionName::RateLimit
            | OptionName::TcpKeepalive
            | OptionName::SocketDir
            | OptionName::MysqlSocket
            | OptionName::MysqlPipe
            | OptionName::TdsPipe
            | OptionName::TlsCertificate
            | OptionName::TlsClientCa
            | OptionName::AuthRules
            | OptionName::UserMaps
            | OptionName::TlsKey
            | OptionName::TlsSelfSigned
            | OptionName::TlsMinVersion
            | OptionName::Fips
            | OptionName::Numa => self == Self::Serve,
            OptionName::PasswordFile => matches!(self, Self::Serve | Self::Follow),
            OptionName::Publication
            | OptionName::Poll
            | OptionName::ReconnectFor
            | OptionName::Until
            | OptionName::Changes => self == Self::Follow,
            OptionName::Command => matches!(self, Self::Sql | Self::Shell | Self::Explain),
            OptionName::Dialect => matches!(
                self,
                Self::Sql
                    | Self::Shell
                    | Self::Restore
                    | Self::Import
                    | Self::Explain
                    | Self::Question
            ),
            OptionName::Define => matches!(self, Self::Restore | Self::Sql),
            OptionName::KeepGoing => matches!(self, Self::Shell | Self::Restore),
            OptionName::Roles => self == Self::Restore,
            OptionName::Summary => self == Self::Sqlite,
            OptionName::Report => self == Self::Restore,
            OptionName::At => matches!(self, Self::Restore | Self::Sql),
            OptionName::Mode => self == Self::Shell,
            OptionName::DryRun => matches!(self, Self::Import | Self::Restore),
            OptionName::Table
            | OptionName::Parquet
            | OptionName::Ndjson
            | OptionName::Xlsx
            | OptionName::Avro => {
                matches!(self, Self::Import | Self::Export)
                    || (self == Self::Sqlite && option == OptionName::Table)
            }
            OptionName::Arrow => matches!(self, Self::Export | Self::Import),
            OptionName::ParquetCompression => self == Self::Export,
            OptionName::Dbf | OptionName::Copybook | OptionName::Ebcdic => self == Self::Import,
            OptionName::Iceberg => matches!(self, Self::Import | Self::Export),
            OptionName::SqlDump | OptionName::WholeDump | OptionName::WithStatistics => {
                self == Self::Export
            }
            OptionName::OnConflict
            | OptionName::Csv
            | OptionName::Header
            | OptionName::Delimiter
            | OptionName::Null
            | OptionName::RowTerminator
            | OptionName::KeepNulls
            | OptionName::Unicode
            | OptionName::Native
            | OptionName::FormatFile => self == Self::Import,
            OptionName::Limit => matches!(
                self,
                Self::Scan | Self::Audit | Self::Table | Self::Row | Self::Memory
            ),
            OptionName::After => matches!(self, Self::Table | Self::Row),
            OptionName::Schema => matches!(self, Self::Table | Self::Follow),
            OptionName::Collection => matches!(
                self,
                Self::Get
                    | Self::Put
                    | Self::Del
                    | Self::Scan
                    | Self::Export
                    | Self::Import
                    | Self::Ttl
                    | Self::Expire
                    | Self::Persist
                    | Self::Incr
                    | Self::Decr
                    | Self::Cas
            ),
            OptionName::Ttl => self == Self::Put,
            OptionName::IfAbsent | OptionName::Delete => self == Self::Cas,
            OptionName::TimeLimit
            | OptionName::AllowWrite
            | OptionName::Tables
            | OptionName::Keys
            | OptionName::CallGap => self == Self::Mcp,
            OptionName::Prefix
            | OptionName::From
            | OptionName::To
            | OptionName::Reverse
            | OptionName::KeysOnly => self == Self::Scan,
            OptionName::Collections => self == Self::Stats,
        }
    }

    fn takes_format(self, format: Format) -> bool {
        match format {
            Format::Text | Format::Json => true,
            Format::Hex | Format::Raw => matches!(self, Self::Get | Self::Scan),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Text,
    Json,
    Hex,
    Raw,
}

impl Format {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
            Self::Hex => "hex",
            Self::Raw => "raw",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ConflictPolicy {
    #[default]
    Error,
    Overwrite,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExportFile {
    Standard,
    Path(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionName {
    Format,
    Json,
    Color,
    Cache,
    BusyTimeout,
    KeyFile,
    KeySource,
    KeyStore,
    Help,
    Version,
    PageSize,
    Compress,
    Create,
    Prefix,
    From,
    To,
    Reverse,
    Limit,
    KeysOnly,
    Collections,
    Mono,
    Ascii,
    ReadOnly,
    Verify,
    Kql,
    Sparql,
    OnConflict,
    DryRun,
    Command,
    Listen,
    MysqlListen,
    TdsListen,
    MetricsListen,
    MovesListen,
    McpListen,
    RespListen,
    MemcachedListen,
    ZookeeperListen,
    EtcdListen,
    ConnectListen,
    EsListen,
    EsUsers,
    EsPermissionField,
    MongoListen,
    MongoReplicaSet,
    BoltListen,
    GremlinListen,
    ReplicationListen,
    ReplicaOf,
    ReplicaOfCa,
    SynchronousReplicas,
    ReplicationPeers,
    ReplicationAdvertise,
    FailoverAfter,
    StandbyOf,
    ApplyDelay,
    CdcCapture,
    PgReplication,
    Cluster,
    Quorum,
    IdleExit,
    PageStore,
    EdgeOf,
    Region,
    SyncListen,
    CouchListen,
    FleetListen,
    TenantDatabases,
    TenantApiListen,
    FleetReport,
    FleetCluster,
    FleetClass,
    EdgeCache,
    PageStoreDisk,
    MultiPrimary,
    MultiPrimaryNode,
    QuorumNode,
    QuorumReplicas,
    QuorumResolution,
    ClusterNode,
    ClusterSeed,
    ClusterCa,
    CdcWebhook,
    OtlpEndpoint,
    CdcQueue,
    CdcTopic,
    StompListen,
    CqlListen,
    S3Listen,
    ObservabilityListen,
    RestoreFrom,
    RestListen,
    Http3Listen,
    ClickhouseListen,
    TrinoListen,
    FlightListen,
    GrpcListen,
    SparqlListen,
    SmtpListen,
    SmtpRelay,
    MailDomain,
    ImapListen,
    JmapListen,
    DavListen,
    DynamodbListen,
    KafkaListen,
    AmqpListen,
    MqttListen,
    SqsListen,
    NatsListen,
    SyslogListen,
    RespMaxMemory,
    MemcachedMaxMemory,
    NatsNkey,
    NatsRemote,
    ExtensionListen,
    OpcuaSubscribe,
    SparkplugSubscribe,
    ModbusPoll,
    RespEviction,
    McpTokenFile,
    McpTables,
    LogBatches,
    RespCluster,
    Dialect,
    User,
    PasswordFile,
    Database,
    MaxConnections,
    MaxConnectionMemory,
    MemoryLimit,
    LogSlowStatements,
    StatementStatistics,
    IdleTimeout,
    RateLimit,
    TcpKeepalive,
    SocketDir,
    MysqlSocket,
    MysqlPipe,
    TdsPipe,
    TlsCertificate,
    TlsClientCa,
    AuthRules,
    UserMaps,
    TlsKey,
    TlsSelfSigned,
    TlsMinVersion,
    Fips,
    Numa,
    Publication,
    Poll,
    ReconnectFor,
    Until,
    Changes,
    KeepGoing,
    Roles,
    Summary,
    Mode,
    Csv,
    Parquet,
    ParquetCompression,
    Ndjson,
    Xlsx,
    Dbf,
    Copybook,
    Ebcdic,
    Avro,
    Iceberg,
    Arrow,
    SqlDump,
    WholeDump,
    WithStatistics,
    LockDays,
    ForRelease,
    ArchiveChanges,
    Differential,
    Keep,
    KeepDays,
    BackupKeyFile,
    NewKeyFile,
    NewKeySource,
    KeyOnly,
    RemoveEncryption,
    Clone,
    Table,
    Header,
    Delimiter,
    Null,
    RowTerminator,
    KeepNulls,
    Unicode,
    Native,
    FormatFile,
    Report,
    At,
    TimeLimit,
    AllowWrite,
    Tables,
    Keys,
    CallGap,
    Define,
    Collection,
    Ttl,
    IfAbsent,
    Delete,
    Schema,
    After,
}

impl OptionName {
    fn from_long(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"format" => Self::Format,
            b"json" => Self::Json,
            b"color" => Self::Color,
            b"cache" => Self::Cache,
            b"busy-timeout" => Self::BusyTimeout,
            b"key-file" => Self::KeyFile,
            b"key-source" => Self::KeySource,
            b"key-store" => Self::KeyStore,
            b"help" => Self::Help,
            b"version" => Self::Version,
            b"page-size" => Self::PageSize,
            b"lock-days" => Self::LockDays,
            b"for-release" => Self::ForRelease,
            b"archive-changes" => Self::ArchiveChanges,
            b"differential" => Self::Differential,
            b"clone" => Self::Clone,
            b"keep" => Self::Keep,
            b"keep-days" => Self::KeepDays,
            b"backup-key-file" => Self::BackupKeyFile,
            b"new-key-file" => Self::NewKeyFile,
            b"new-key-source" => Self::NewKeySource,
            b"key-only" => Self::KeyOnly,
            b"remove-encryption" => Self::RemoveEncryption,
            b"compress" => Self::Compress,
            b"create" => Self::Create,
            b"prefix" => Self::Prefix,
            b"from" => Self::From,
            b"to" => Self::To,
            b"reverse" => Self::Reverse,
            b"limit" => Self::Limit,
            b"keys-only" => Self::KeysOnly,
            b"collections" => Self::Collections,
            b"mono" => Self::Mono,
            b"ascii" => Self::Ascii,
            b"read-only" => Self::ReadOnly,
            b"verify" => Self::Verify,
            b"kql" => Self::Kql,
            b"sparql" => Self::Sparql,
            b"on-conflict" => Self::OnConflict,
            b"dry-run" => Self::DryRun,
            b"command" => Self::Command,
            b"listen" => Self::Listen,
            b"mysql-listen" => Self::MysqlListen,
            b"tds-listen" => Self::TdsListen,
            b"metrics-listen" => Self::MetricsListen,
            b"moves-listen" => Self::MovesListen,
            b"mcp-listen" => Self::McpListen,
            b"resp-listen" => Self::RespListen,
            b"memcached-listen" => Self::MemcachedListen,
            b"zookeeper-listen" => Self::ZookeeperListen,
            b"etcd-listen" => Self::EtcdListen,
            b"connect-listen" => Self::ConnectListen,
            b"es-listen" => Self::EsListen,
            b"es-users" => Self::EsUsers,
            b"es-permission-field" => Self::EsPermissionField,
            b"mongo-listen" => Self::MongoListen,
            b"mongo-replica-set" => Self::MongoReplicaSet,
            b"bolt-listen" => Self::BoltListen,
            b"gremlin-listen" => Self::GremlinListen,
            b"replication-listen" => Self::ReplicationListen,
            b"replica-of" => Self::ReplicaOf,
            b"replica-of-ca" => Self::ReplicaOfCa,
            b"synchronous-replicas" => Self::SynchronousReplicas,
            b"replication-peers" => Self::ReplicationPeers,
            b"replication-advertise" => Self::ReplicationAdvertise,
            b"failover-after" => Self::FailoverAfter,
            b"standby-of" => Self::StandbyOf,
            b"apply-delay" => Self::ApplyDelay,
            b"cdc-capture" => Self::CdcCapture,
            b"pg-replication" => Self::PgReplication,
            b"cluster" => Self::Cluster,
            b"quorum" => Self::Quorum,
            b"idle-exit" => Self::IdleExit,
            b"page-store" => Self::PageStore,
            b"edge-of" => Self::EdgeOf,
            b"region" => Self::Region,
            b"sync-listen" => Self::SyncListen,
            b"couch-listen" => Self::CouchListen,
            b"fleet-listen" => Self::FleetListen,
            b"tenant-databases" => Self::TenantDatabases,
            b"tenant-api-listen" => Self::TenantApiListen,
            b"fleet-report" => Self::FleetReport,
            b"fleet-cluster" => Self::FleetCluster,
            b"fleet-class" => Self::FleetClass,
            b"edge-cache" => Self::EdgeCache,
            b"page-store-disk" => Self::PageStoreDisk,
            b"multi-primary" => Self::MultiPrimary,
            b"multi-primary-node" => Self::MultiPrimaryNode,
            b"quorum-node" => Self::QuorumNode,
            b"quorum-replicas" => Self::QuorumReplicas,
            b"quorum-resolution" => Self::QuorumResolution,
            b"cluster-node" => Self::ClusterNode,
            b"cluster-seed" => Self::ClusterSeed,
            b"cluster-ca" => Self::ClusterCa,
            b"cdc-webhook" => Self::CdcWebhook,
            b"otlp-endpoint" => Self::OtlpEndpoint,
            b"cdc-queue" => Self::CdcQueue,
            b"cdc-topic" => Self::CdcTopic,
            b"stomp-listen" => Self::StompListen,
            b"cql-listen" => Self::CqlListen,
            b"s3-listen" => Self::S3Listen,
            b"observability-listen" => Self::ObservabilityListen,
            b"restore-from" => Self::RestoreFrom,
            b"rest-listen" => Self::RestListen,
            b"http3-listen" => Self::Http3Listen,
            b"clickhouse-listen" => Self::ClickhouseListen,
            b"trino-listen" => Self::TrinoListen,
            b"flight-listen" => Self::FlightListen,
            b"grpc-listen" => Self::GrpcListen,
            b"sparql-listen" => Self::SparqlListen,
            b"smtp-listen" => Self::SmtpListen,
            b"smtp-relay" => Self::SmtpRelay,
            b"mail-domain" => Self::MailDomain,
            b"imap-listen" => Self::ImapListen,
            b"jmap-listen" => Self::JmapListen,
            b"dav-listen" => Self::DavListen,
            b"dynamodb-listen" => Self::DynamodbListen,
            b"kafka-listen" => Self::KafkaListen,
            b"amqp-listen" => Self::AmqpListen,
            b"mqtt-listen" => Self::MqttListen,
            b"sqs-listen" => Self::SqsListen,
            b"nats-listen" => Self::NatsListen,
            b"syslog-listen" => Self::SyslogListen,
            b"resp-max-memory" => Self::RespMaxMemory,
            b"memcached-max-memory" => Self::MemcachedMaxMemory,
            b"nats-nkey" => Self::NatsNkey,
            b"nats-remote" => Self::NatsRemote,
            b"extension-listen" => Self::ExtensionListen,
            b"opcua-subscribe" => Self::OpcuaSubscribe,
            b"sparkplug-subscribe" => Self::SparkplugSubscribe,
            b"modbus-poll" => Self::ModbusPoll,
            b"resp-eviction" => Self::RespEviction,
            b"mcp-token-file" => Self::McpTokenFile,
            b"mcp-tables" => Self::McpTables,
            b"log-batches" => Self::LogBatches,
            b"resp-cluster" => Self::RespCluster,
            b"dialect" => Self::Dialect,
            b"user" => Self::User,
            b"password-file" => Self::PasswordFile,
            b"database" => Self::Database,
            b"max-connections" => Self::MaxConnections,
            b"max-connection-memory" => Self::MaxConnectionMemory,
            b"memory-limit" => Self::MemoryLimit,
            b"log-slow-statements" => Self::LogSlowStatements,
            b"statement-statistics" => Self::StatementStatistics,
            b"idle-timeout" => Self::IdleTimeout,
            b"rate-limit" => Self::RateLimit,
            b"tcp-keepalive" => Self::TcpKeepalive,
            b"socket-dir" => Self::SocketDir,
            b"mysql-socket" => Self::MysqlSocket,
            b"mysql-pipe" => Self::MysqlPipe,
            b"tds-pipe" => Self::TdsPipe,
            b"tls-certificate" => Self::TlsCertificate,
            b"tls-client-ca" => Self::TlsClientCa,
            b"auth-rules" => Self::AuthRules,
            b"user-maps" => Self::UserMaps,
            b"tls-key" => Self::TlsKey,
            b"tls-self-signed" => Self::TlsSelfSigned,
            b"tls-min-version" => Self::TlsMinVersion,
            b"fips" => Self::Fips,
            b"numa" => Self::Numa,
            b"publication" => Self::Publication,
            b"poll" => Self::Poll,
            b"reconnect-for" => Self::ReconnectFor,
            b"until" => Self::Until,
            b"changes" => Self::Changes,
            b"keep-going" => Self::KeepGoing,
            b"roles" => Self::Roles,
            b"summary" => Self::Summary,
            b"mode" => Self::Mode,
            b"csv" => Self::Csv,
            b"parquet" => Self::Parquet,
            b"parquet-compression" => Self::ParquetCompression,
            b"ndjson" => Self::Ndjson,
            b"xlsx" => Self::Xlsx,
            b"dbf" => Self::Dbf,
            b"copybook" => Self::Copybook,
            b"ebcdic" => Self::Ebcdic,
            b"avro" => Self::Avro,
            b"iceberg" => Self::Iceberg,
            b"arrow" => Self::Arrow,
            b"sql" => Self::SqlDump,
            b"dump" => Self::WholeDump,
            b"with-statistics" => Self::WithStatistics,
            b"table" => Self::Table,
            b"header" => Self::Header,
            b"delimiter" => Self::Delimiter,
            b"null" => Self::Null,
            b"row-terminator" => Self::RowTerminator,
            b"keep-nulls" => Self::KeepNulls,
            b"unicode" => Self::Unicode,
            b"native" => Self::Native,
            b"format-file" => Self::FormatFile,
            b"report" => Self::Report,
            b"at" => Self::At,
            b"time-limit" => Self::TimeLimit,
            b"allow-write" => Self::AllowWrite,
            b"tables" => Self::Tables,
            b"keys" => Self::Keys,
            b"call-gap" => Self::CallGap,
            b"define" => Self::Define,
            b"collection" => Self::Collection,
            b"ttl" => Self::Ttl,
            b"if-absent" => Self::IfAbsent,
            b"delete" => Self::Delete,
            b"schema" => Self::Schema,
            b"after" => Self::After,
            _ => return None,
        })
    }

    fn from_short(letter: u8) -> Option<Self> {
        Some(match letter {
            b'F' => Self::Format,
            b'h' => Self::Help,
            b'V' => Self::Version,
            b'p' => Self::Prefix,
            b'r' => Self::Reverse,
            b'n' => Self::Limit,
            b'k' => Self::KeysOnly,
            b'c' => Self::Command,
            b'C' => Self::Collection,
            _ => return None,
        })
    }

    fn takes_value(self) -> bool {
        !matches!(
            self,
            Self::Help
                | Self::Json
                | Self::Version
                | Self::Create
                | Self::Reverse
                | Self::KeysOnly
                | Self::Collections
                | Self::Mono
                | Self::Ascii
                | Self::ReadOnly
                | Self::Verify
                | Self::Kql
                | Self::Sparql
                | Self::DryRun
                | Self::KeepGoing
                | Self::Roles
                | Self::Summary
                | Self::Header
                | Self::WholeDump
                | Self::WithStatistics
                | Self::KeepNulls
                | Self::Unicode
                | Self::Native
                | Self::AllowWrite
                | Self::LogBatches
                | Self::RespCluster
                | Self::TlsSelfSigned
                | Self::Fips
                | Self::Numa
                | Self::IfAbsent
                | Self::Delete
                | Self::Differential
                | Self::KeyOnly
                | Self::RemoveEncryption
                | Self::Clone
                | Self::PgReplication
                | Self::ClusterSeed
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Invocation {
    Help(Option<CommandName>),
    HelpJson(Option<CommandName>, Option<&'static str>),
    Version,
    VersionJson,
    Run(Box<Request>),
}

/// A database key read from `--key-file`: 64 hexadecimal digits, 32 bytes (D187).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct EncryptionKey(pub(crate) [u8; 32]);

impl std::fmt::Debug for EncryptionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EncryptionKey(..)")
    }
}

pub(crate) fn read_key_file(value: &OsStr) -> Result<EncryptionKey, String> {
    let path = std::path::Path::new(value).display();
    let text = std::fs::read_to_string(value)
        .map_err(|error| format!("cannot read --key-file {path}: {error}"))?;
    let digits = text.trim();
    let wrong = || {
        format!(
            "--key-file {path} must hold 64 hexadecimal digits (32 bytes), such as from: openssl rand -hex 32"
        )
    };
    if digits.len() != 64 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(wrong());
    }
    let mut key = [0u8; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[2 * index..2 * index + 2], 16).map_err(|_| wrong())?;
    }
    Ok(EncryptionKey(key))
}

/// Where the key of the database is kept, so that a change of the key can be written there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyPlace {
    /// `--key-file`: the file that holds the key.
    File(PathBuf),
    /// `--key-source`: what names the key.
    Source(String),
    /// `--key-store`: a file that may not exist yet, or a directory of one key file per database.
    Store(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) command: CommandName,
    pub(crate) file: PathBuf,
    pub(crate) key: Option<ByteArgument>,
    pub(crate) value: Option<ByteArgument>,
    pub(crate) format: Option<Format>,
    pub(crate) color: ColorChoice,
    pub(crate) cache_bytes: Option<usize>,
    pub(crate) busy_timeout_ms: Option<u64>,
    pub(crate) encryption_key: Option<EncryptionKey>,
    pub(crate) key_place: Option<KeyPlace>,
    pub(crate) page_size: Option<usize>,
    pub(crate) value_compression: Option<crate::ValueCompression>,
    pub(crate) create: bool,
    pub(crate) scan: ScanOptions,
    pub(crate) mono: bool,
    pub(crate) ascii: bool,
    pub(crate) read_only: bool,
    pub(crate) verify: bool,
    pub(crate) kql: bool,
    pub(crate) sparql: bool,
    pub(crate) export_file: Option<ExportFile>,
    pub(crate) on_conflict: ConflictPolicy,
    pub(crate) dry_run: bool,
    pub(crate) sql: Option<SqlSource>,
    pub(crate) dialect: eggdb_sql::Dialect,
    pub(crate) serve: ServeOptions,
    pub(crate) shell: ShellOptions,
    pub(crate) csv: CsvOptions,
    pub(crate) restore: RestoreOptions,
    pub(crate) follow: FollowOptions,
    pub(crate) time_limit: Option<u64>,
    pub(crate) allow_write: bool,
    pub(crate) tables: Vec<String>,
    pub(crate) key_prefixes: Vec<Vec<u8>>,
    pub(crate) call_gap_ms: Option<u64>,
    pub(crate) collection: Option<String>,
    pub(crate) new_collection_name: Option<String>,
    pub(crate) collection_stats: bool,
    pub(crate) collection_action: Option<CollectionAction>,
    pub(crate) table_action: Option<TableAction>,
    pub(crate) memory: Option<(MemoryVerb, String, String)>,
    pub(crate) rdf: Option<(RdfVerb, String)>,
    pub(crate) graph: Option<(GraphVerb, String)>,
    pub(crate) sqlite: Option<(SqliteVerb, Option<PathBuf>)>,
    pub(crate) sqlite_summary: bool,
    pub(crate) document: Option<(String, Option<String>)>,
    pub(crate) search: Option<(String, Option<String>)>,
    pub(crate) resp: Option<String>,
    pub(crate) question: Option<(String, String, String)>,
    pub(crate) table: Option<OsString>,
    pub(crate) schema: Option<String>,
    pub(crate) after: Option<String>,
    pub(crate) ttl: Option<Duration>,
    pub(crate) step: Option<u64>,
    pub(crate) swap: SwapOptions,
    pub(crate) copy: Option<PathBuf>,
    pub(crate) lock_days: Option<u32>,
    pub(crate) for_release: Option<(u32, u32)>,
    pub(crate) archive_changes: Option<PathBuf>,
    pub(crate) differential: bool,
    pub(crate) clone_copy: bool,
    pub(crate) keep_copies: Option<u32>,
    pub(crate) keep_days: Option<u32>,
    pub(crate) backup_key: Option<EncryptionKey>,
    pub(crate) new_key: Option<EncryptionKey>,
    pub(crate) key_only: bool,
    pub(crate) remove_encryption: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SwapOptions {
    pub(crate) expected: Option<ByteArgument>,
    pub(crate) if_absent: bool,
    pub(crate) delete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RestoreOptions {
    pub(crate) dump: Option<ExportFile>,
    pub(crate) report: Option<PathBuf>,
    pub(crate) keep_going: bool,
    pub(crate) roles: bool,
    pub(crate) defines: Vec<(String, String)>,
    pub(crate) at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FollowOptions {
    pub(crate) source: String,
    pub(crate) schemas: Vec<String>,
    pub(crate) publication: Option<String>,
    pub(crate) poll_seconds: Option<u64>,
    pub(crate) reconnect_seconds: Option<u64>,
    pub(crate) until_caught_up: bool,
    pub(crate) sql_server_changes: Option<SqlServerChanges>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqlServerChanges {
    ChangeDataCapture,
    ChangeTracking,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CsvOptions {
    pub(crate) source: Option<ExportFile>,
    pub(crate) table: Option<String>,
    pub(crate) header: bool,
    pub(crate) delimiter: Option<String>,
    pub(crate) null: Option<String>,
    pub(crate) row_terminator: Option<String>,
    pub(crate) keep_nulls: bool,
    pub(crate) unicode: bool,
    pub(crate) native: bool,
    pub(crate) format_file: Option<PathBuf>,
    pub(crate) parquet: Option<PathBuf>,
    pub(crate) parquet_compression: eggdb_parquet::Compression,
    pub(crate) ndjson: Option<PathBuf>,
    pub(crate) xlsx: Option<PathBuf>,
    pub(crate) dbf: Option<PathBuf>,
    pub(crate) copybook: Option<PathBuf>,
    pub(crate) ebcdic: Option<PathBuf>,
    pub(crate) avro: Option<PathBuf>,
    pub(crate) iceberg: Option<PathBuf>,
    pub(crate) arrow: Option<PathBuf>,
    pub(crate) sql_dump: Option<eggdb_sql::Dialect>,
    pub(crate) whole_dump: bool,
    pub(crate) with_statistics: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ShellOptions {
    pub(crate) commands: Vec<String>,
    pub(crate) keep_going: bool,
    pub(crate) mode: Option<ResultMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultMode {
    Table,
    Expanded,
    Csv,
}

impl ResultMode {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "table" => Self::Table,
            "expanded" => Self::Expanded,
            "csv" => Self::Csv,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Expanded => "expanded",
            Self::Csv => "csv",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ServeOptions {
    pub(crate) listen: Option<SocketAddr>,
    pub(crate) mysql_listen: Option<SocketAddr>,
    pub(crate) tds_listen: Option<SocketAddr>,
    pub(crate) metrics_listen: Option<SocketAddr>,
    pub(crate) mcp_listen: Option<SocketAddr>,
    pub(crate) mcp_token_file: Option<PathBuf>,
    pub(crate) mcp_tables: Vec<String>,
    pub(crate) resp_listen: Option<SocketAddr>,
    pub(crate) memcached_listen: Option<SocketAddr>,
    pub(crate) zookeeper_listen: Option<SocketAddr>,
    pub(crate) etcd_listen: Option<SocketAddr>,
    pub(crate) connect_listen: Option<SocketAddr>,
    pub(crate) es_listen: Option<SocketAddr>,
    pub(crate) es_users: Option<PathBuf>,
    pub(crate) es_permission_field: Option<String>,
    pub(crate) mongo_listen: Option<SocketAddr>,
    pub(crate) mongo_replica_set: Option<String>,
    pub(crate) bolt_listen: Option<SocketAddr>,
    pub(crate) gremlin_listen: Option<SocketAddr>,
    pub(crate) replication_listen: Option<SocketAddr>,
    pub(crate) replica_of: Option<String>,
    pub(crate) replica_of_ca: Option<PathBuf>,
    pub(crate) synchronous_replicas: Option<usize>,
    pub(crate) replication_peers: Vec<String>,
    pub(crate) replication_advertise: Option<String>,
    pub(crate) failover_after_seconds: Option<u64>,
    pub(crate) standby_of: Option<PathBuf>,
    pub(crate) apply_delay_seconds: Option<u64>,
    pub(crate) cdc_capture_engine: bool,
    pub(crate) pg_replication: bool,
    pub(crate) cluster: Option<String>,
    pub(crate) quorum: Option<String>,
    pub(crate) idle_exit_seconds: Option<u64>,
    pub(crate) page_store: Option<String>,
    pub(crate) edge_of: Option<String>,
    pub(crate) region: Option<String>,
    pub(crate) edge_cache: Option<u64>,
    pub(crate) page_store_disk: Option<u64>,
    pub(crate) multi_primary: Option<String>,
    pub(crate) multi_primary_node: Option<String>,
    pub(crate) quorum_node: Option<u64>,
    pub(crate) quorum_replicas: Option<(usize, usize, usize)>,
    pub(crate) quorum_resolution: Option<String>,
    pub(crate) moves_listen: Option<SocketAddr>,
    pub(crate) cluster_node: Option<u64>,
    pub(crate) cluster_seed: bool,
    pub(crate) cluster_ca: Option<PathBuf>,
    pub(crate) cdc_webhook: Option<String>,
    pub(crate) otlp_endpoint: Option<String>,
    pub(crate) cdc_queue: Option<String>,
    pub(crate) cdc_topic: Option<String>,
    pub(crate) stomp_listen: Option<SocketAddr>,
    pub(crate) cql_listen: Option<SocketAddr>,
    pub(crate) s3_listen: Option<SocketAddr>,
    pub(crate) observability_listen: Option<SocketAddr>,
    pub(crate) sync_listen: Option<SocketAddr>,
    pub(crate) couch_listen: Option<SocketAddr>,
    pub(crate) fleet_listen: Option<SocketAddr>,
    pub(crate) tenant_databases: Option<usize>,
    pub(crate) tenant_api_listen: Option<SocketAddr>,
    pub(crate) fleet_report: Option<String>,
    pub(crate) fleet_cluster: Option<String>,
    pub(crate) fleet_class: Option<String>,
    pub(crate) restore_from: Option<String>,
    pub(crate) rest_listen: Option<SocketAddr>,
    pub(crate) http3_listen: Option<SocketAddr>,
    pub(crate) clickhouse_listen: Option<SocketAddr>,
    pub(crate) trino_listen: Option<SocketAddr>,
    pub(crate) flight_listen: Option<SocketAddr>,
    pub(crate) grpc_listen: Option<SocketAddr>,
    pub(crate) sparql_listen: Option<SocketAddr>,
    pub(crate) smtp_listen: Option<SocketAddr>,
    pub(crate) smtp_relay: Option<String>,
    pub(crate) mail_domain: Option<String>,
    pub(crate) imap_listen: Option<SocketAddr>,
    pub(crate) jmap_listen: Option<SocketAddr>,
    pub(crate) dav_listen: Option<SocketAddr>,
    pub(crate) dynamodb_listen: Option<SocketAddr>,
    pub(crate) kafka_listen: Option<SocketAddr>,
    pub(crate) amqp_listen: Option<SocketAddr>,
    pub(crate) mqtt_listen: Option<SocketAddr>,
    pub(crate) sqs_listen: Option<SocketAddr>,
    pub(crate) nats_listen: Option<SocketAddr>,
    pub(crate) syslog_listen: Option<SocketAddr>,
    pub(crate) resp_max_memory: Option<u64>,
    pub(crate) memcached_max_memory: Option<u64>,
    pub(crate) nats_nkeys: Vec<String>,
    pub(crate) nats_remotes: Vec<(String, String)>,
    pub(crate) extension_listens: Vec<(String, SocketAddr)>,
    pub(crate) opcua_subscriptions: Vec<eggdb_opcua::Subscription>,
    pub(crate) sparkplug_sources: Vec<eggdb_iot::SparkplugSource>,
    pub(crate) modbus_devices: Vec<eggdb_iot::Device>,
    pub(crate) resp_eviction: Option<eggdb_resp::EvictionPolicy>,
    pub(crate) log_batches: bool,
    pub(crate) resp_cluster: bool,
    pub(crate) user: Option<String>,
    pub(crate) password_file: Option<ExportFile>,
    pub(crate) database: Option<String>,
    pub(crate) max_connections: Option<usize>,
    pub(crate) max_connection_memory: Option<usize>,
    pub(crate) memory_limit: Option<usize>,
    pub(crate) idle_timeout_seconds: Option<u64>,
    pub(crate) rate_limit: Option<u32>,
    pub(crate) tcp_keepalive_seconds: Option<u64>,
    pub(crate) log_slow_statements_ms: Option<u64>,
    pub(crate) statement_statistics: Option<usize>,
    pub(crate) socket_dir: Option<PathBuf>,
    pub(crate) mysql_socket: Option<PathBuf>,
    pub(crate) mysql_pipe: Option<String>,
    pub(crate) tds_pipe: Option<String>,
    pub(crate) tls_certificate: Option<PathBuf>,
    pub(crate) tls_client_ca: Option<PathBuf>,
    pub(crate) auth_rules: Option<PathBuf>,
    pub(crate) user_maps: Option<PathBuf>,
    pub(crate) tls_key: Option<PathBuf>,
    pub(crate) tls_self_signed: bool,
    pub(crate) tls_min_version: Option<eggdb_tls::MinimumVersion>,
    pub(crate) fips: bool,
    pub(crate) numa: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SqlSource {
    Command(String),
    Script(PathBuf),
    Stdin,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ScanOptions {
    pub(crate) prefix: Option<ByteArgument>,
    pub(crate) from: Option<ByteArgument>,
    pub(crate) to: Option<ByteArgument>,
    pub(crate) reverse: bool,
    pub(crate) limit: Option<u64>,
    pub(crate) keys_only: bool,
}

struct GivenOption<'a> {
    name: OptionName,
    spelled: String,
    value: Option<&'a OsStr>,
}

struct Tokens<'a> {
    positionals: Vec<&'a OsStr>,
    options: Vec<GivenOption<'a>>,
    unknown: Option<String>,
    missing_value: Option<String>,
}

pub(crate) fn color_choice_of(args: &[OsString]) -> ColorChoice {
    tokenize(args)
        .options
        .iter()
        .filter(|option| option.name == OptionName::Color)
        .filter_map(|option| parse_color(option.value?).ok())
        .next_back()
        .unwrap_or_default()
}

pub(crate) fn json_errors_requested(args: &[OsString]) -> bool {
    let tokens = tokenize(args);
    if !asks_for_json(&tokens) {
        return false;
    }
    let first = tokens
        .positionals
        .first()
        .map(|name| name.as_encoded_bytes());
    first
        .and_then(CommandName::from_name)
        .is_none_or(CommandName::takes_format_option)
}

fn asks_for_json(tokens: &Tokens<'_>) -> bool {
    tokens
        .options
        .iter()
        .rev()
        .find_map(|option| match option.name {
            OptionName::Json => Some(true),
            OptionName::Format => Some(
                option
                    .value
                    .is_some_and(|value| value.as_encoded_bytes() == b"json"),
            ),
            _ => None,
        })
        .unwrap_or(false)
}

pub(crate) fn parse(args: &[OsString]) -> Result<Invocation, Failure> {
    if args.is_empty() {
        return Ok(Invocation::Help(None));
    }
    let tokens = tokenize(args);
    let first = tokens
        .positionals
        .first()
        .map(|name| name.as_encoded_bytes());
    let command = first.and_then(CommandName::from_name);
    let has = |name| tokens.options.iter().any(|option| option.name == name);
    let json = asks_for_json(&tokens);
    let help = |command: Option<CommandName>, verb: Option<&'static str>| {
        if json {
            Invocation::HelpJson(command, verb)
        } else {
            Invocation::Help(command)
        }
    };
    if has(OptionName::Help) {
        return match (first, command) {
            (Some(b"help" | b"version") | None, _) => Ok(help(None, None)),
            (Some(name), None) => Err(unknown_command(name)),
            (_, Some(command)) => {
                let verb = tokens
                    .positionals
                    .get(1)
                    .and_then(|verb| verb_of(command, verb));
                Ok(help(Some(command), verb))
            }
        };
    }
    let version = if json {
        Invocation::VersionJson
    } else {
        Invocation::Version
    };
    if has(OptionName::Version) {
        return Ok(version);
    }
    let Some(first) = first else {
        if json {
            return Ok(help(None, None));
        }
        return Err(Failure::usage(
            "no command given. Commands: create, put, get, del, scan, ttl, expire, persist, incr, decr, cas, check, stats, backup, compact, ui, gui, export, import, sql, explain, table, row, serve, shell, restore, mcp, audit, collection, help, version.",
            None,
        ));
    };
    match first {
        b"help" => {
            return parse_help(&tokens.positionals[1..]).map(|(command, verb)| help(command, verb));
        }
        b"version" if tokens.positionals.len() == 1 => return Ok(version),
        b"version" => return Err(too_many_arguments(&tokens.positionals[1..], None)),
        _ => {}
    }
    let Some(command) = command else {
        return Err(unknown_command(first));
    };
    if let Some(spelled) = tokens.unknown {
        return Err(unknown_option(&spelled, command));
    }
    if let Some(spelled) = tokens.missing_value {
        return Err(Failure::usage(
            format!("{spelled} needs a value"),
            Some(command),
        ));
    }
    build_request(command, &tokens).map(|request| Invocation::Run(Box::new(request)))
}

fn tokenize(args: &[OsString]) -> Tokens<'_> {
    let mut tokens = Tokens {
        positionals: Vec::new(),
        options: Vec::new(),
        unknown: None,
        missing_value: None,
    };
    let mut rest = args.iter().map(OsString::as_os_str);
    let mut options_ended = false;
    while let Some(arg) = rest.next() {
        let bytes = arg.as_encoded_bytes();
        if options_ended || bytes == b"-" || !bytes.starts_with(b"-") {
            tokens.positionals.push(arg);
            continue;
        }
        if bytes == b"--" {
            options_ended = true;
            continue;
        }
        let (name, attached) = split_option(arg);
        let spelled = render::text(name.as_encoded_bytes());
        let known = match name.as_encoded_bytes() {
            [b'-', b'-', long @ ..] => OptionName::from_long(long),
            [b'-', letter] => OptionName::from_short(*letter),
            _ => None,
        };
        let Some(known) = known else {
            tokens.unknown.get_or_insert(spelled);
            continue;
        };
        let value = match (known.takes_value(), attached) {
            (true, Some(value)) => Some(value),
            (true, None) => {
                let next = rest.next();
                if next.is_none() {
                    tokens.missing_value.get_or_insert(spelled.clone());
                }
                next
            }
            (false, Some(_)) => {
                tokens.unknown.get_or_insert(format!("{spelled}=..."));
                continue;
            }
            (false, None) => None,
        };
        tokens.options.push(GivenOption {
            name: known,
            spelled,
            value,
        });
    }
    tokens
}

fn split_option(arg: &OsStr) -> (&OsStr, Option<&OsStr>) {
    let Some(text) = arg.to_str() else {
        return (arg, None);
    };
    match text.split_once('=') {
        Some((name, value)) if text.starts_with("--") => {
            (OsStr::new(name), Some(OsStr::new(value)))
        }
        _ => (arg, None),
    }
}

type HelpTopic = (Option<CommandName>, Option<&'static str>);

fn parse_help(arguments: &[&OsStr]) -> Result<HelpTopic, Failure> {
    let Some((name, rest)) = arguments.split_first() else {
        return Ok((None, None));
    };
    let name = name.as_encoded_bytes();
    let command = match CommandName::from_name(name) {
        Some(command) => command,
        None if !rest.is_empty() => return Err(too_many_arguments(rest, None)),
        None if name == b"help" || name == b"version" => return Ok((None, None)),
        None => return Err(unknown_command(name)),
    };
    match rest {
        [] => Ok((Some(command), None)),
        [verb, extra @ ..] if command.is_noun() => {
            let Some(verb) = verb_of(command, verb) else {
                return Err(noun_needs_a_verb(command));
            };
            if extra.is_empty() {
                Ok((Some(command), Some(verb)))
            } else {
                Err(too_many_arguments(extra, None))
            }
        }
        extra => Err(too_many_arguments(extra, None)),
    }
}

fn verb_of(noun: CommandName, verb: &OsStr) -> Option<&'static str> {
    let verb = verb.to_str()?;
    let definition = eggdb_commands::command(&[noun.name(), verb])?;
    definition.words.get(1).copied()
}

fn noun_needs_a_verb(noun: CommandName) -> Failure {
    let message = match noun {
        CommandName::Table => TABLE_NEEDS_A_VERB,
        CommandName::Row => ROW_NEEDS_A_VERB,
        CommandName::Memory => MEMORY_NEEDS_A_VERB,
        CommandName::Rdf => RDF_NEEDS_A_VERB,
        CommandName::Graph => GRAPH_NEEDS_A_VERB,
        CommandName::Document => DOCUMENT_NEEDS_A_VERB,
        CommandName::Search => SEARCH_NEEDS_A_VERB,
        CommandName::Resp => RESP_NEEDS_A_VERB,
        CommandName::Question => QUESTION_NEEDS_A_VERB,
        CommandName::Sqlite => SQLITE_NEEDS_A_VERB,
        _ => COLLECTION_NEEDS_A_VERB,
    };
    Failure::usage(message, Some(noun))
}

fn build_request(command: CommandName, tokens: &Tokens<'_>) -> Result<Request, Failure> {
    let usage = |message: String| Failure::usage(message, Some(command));
    let mut request = Request {
        command,
        file: PathBuf::new(),
        key: None,
        value: None,
        format: None,
        color: ColorChoice::Auto,
        cache_bytes: None,
        busy_timeout_ms: None,
        encryption_key: None,
        key_place: None,
        page_size: None,
        value_compression: None,
        create: false,
        scan: ScanOptions::default(),
        mono: false,
        ascii: false,
        read_only: false,
        verify: false,
        kql: false,
        sparql: false,
        export_file: None,
        on_conflict: ConflictPolicy::Error,
        dry_run: false,
        sql: None,
        dialect: eggdb_sql::Dialect::PostgreSql,
        serve: ServeOptions::default(),
        shell: ShellOptions::default(),
        csv: CsvOptions::default(),
        restore: RestoreOptions::default(),
        follow: FollowOptions::default(),
        time_limit: None,
        allow_write: false,
        tables: Vec::new(),
        key_prefixes: Vec::new(),
        call_gap_ms: None,
        collection: None,
        new_collection_name: None,
        collection_stats: false,
        collection_action: None,
        table_action: None,
        table: None,
        schema: None,
        after: None,
        ttl: None,
        step: None,
        swap: SwapOptions::default(),
        copy: None,
        lock_days: None,
        for_release: None,
        memory: None,
        rdf: None,
        graph: None,
        sqlite: None,
        sqlite_summary: false,
        document: None,
        search: None,
        resp: None,
        question: None,
        archive_changes: None,
        differential: false,
        clone_copy: false,
        keep_copies: None,
        keep_days: None,
        backup_key: None,
        new_key: None,
        key_only: false,
        remove_encryption: false,
    };
    for option in &tokens.options {
        if !command.takes(option.name) {
            return Err(unknown_option(&option.spelled, command));
        }
        let value = option.value.unwrap_or_default();
        let byte_argument =
            || ByteArgument::parse(value).map_err(|message| Failure::usage(message, Some(command)));
        match option.name {
            OptionName::Format => {
                let format = parse_format(value).map_err(usage)?;
                if !command.takes_format(format) {
                    return Err(usage(format!(
                        "--format {} is for get and scan; eggdb {} prints text or json",
                        format.name(),
                        command.name()
                    )));
                }
                request.format = Some(format);
            }
            OptionName::Json => request.format = Some(Format::Json),
            OptionName::Color => request.color = parse_color(value).map_err(usage)?,
            OptionName::Cache => {
                request.cache_bytes = Some(parse_size(&option.spelled, value).map_err(usage)?);
            }
            OptionName::BusyTimeout => {
                request.busy_timeout_ms = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|milliseconds| *milliseconds <= MOST_BUSY_TIMEOUT_MS)
                        .ok_or_else(|| {
                            usage(format!(
                                "{} must be a whole number of milliseconds from 0 to {MOST_BUSY_TIMEOUT_MS}, not '{}'",
                                option.spelled,
                                shown(value)
                            ))
                        })?,
                );
            }
            OptionName::KeyFile => {
                request.encryption_key = Some(read_key_file(value).map_err(usage)?);
                request
                    .key_place
                    .get_or_insert(KeyPlace::File(PathBuf::from(value)));
            }
            OptionName::KeyStore => request.key_place = Some(KeyPlace::Store(PathBuf::from(value))),
            OptionName::KeySource => {
                let spec = value
                    .to_str()
                    .ok_or_else(|| usage("--key-source must be UTF-8 text".to_owned()))?;
                let key = super::key_sources::read_key(spec).map_err(usage)?;
                request.encryption_key = Some(EncryptionKey(key));
                request
                    .key_place
                    .get_or_insert(KeyPlace::Source(spec.to_owned()));
            }
            OptionName::ArchiveChanges => request.archive_changes = Some(PathBuf::from(value)),
            OptionName::Differential => request.differential = true,
            OptionName::Clone => request.clone_copy = true,
            OptionName::Keep => {
                request.keep_copies = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|count| (1..=100_000).contains(count))
                        .and_then(|count| u32::try_from(count).ok())
                        .ok_or_else(|| {
                            usage(format!(
                                "{} takes how many full copies to keep, 1 to 100000",
                                option.spelled
                            ))
                        })?,
                );
            }
            OptionName::KeepDays => {
                request.keep_days = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|days| (1..=MOST_LOCK_DAYS).contains(days))
                        .and_then(|days| u32::try_from(days).ok())
                        .ok_or_else(|| {
                            usage(format!(
                                "{} takes how many days of copies to keep, 1 to {MOST_LOCK_DAYS}",
                                option.spelled
                            ))
                        })?,
                );
            }
            OptionName::NewKeyFile => {
                request.new_key =
                    Some(read_key_file(value).map_err(|message| {
                        usage(message.replace("--key-file", "--new-key-file"))
                    })?);
            }
            OptionName::NewKeySource => {
                let spec = value
                    .to_str()
                    .ok_or_else(|| usage("--new-key-source must be UTF-8 text".to_owned()))?;
                let key = super::key_sources::read_key(spec).map_err(|message| {
                    usage(message.replace("--key-source", "--new-key-source"))
                })?;
                request.new_key = Some(EncryptionKey(key));
            }
            OptionName::KeyOnly => request.key_only = true,
            OptionName::RemoveEncryption => request.remove_encryption = true,
            OptionName::BackupKeyFile => {
                request.backup_key = Some(read_key_file(value).map_err(|message| {
                    usage(message.replace("--key-file", "--backup-key-file"))
                })?);
            }
            OptionName::ForRelease => {
                request.for_release =
                    Some(parse_release(value.as_encoded_bytes()).ok_or_else(|| {
                        usage(format!(
                            "{} takes a release as MAJOR.MINOR, such as 0.5, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?);
            }
            OptionName::LockDays => {
                request.lock_days = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|days| (1..=MOST_LOCK_DAYS).contains(days))
                        .and_then(|days| u32::try_from(days).ok())
                        .ok_or_else(|| {
                            usage(format!(
                                "{} must be a whole number of days from 1 to {MOST_LOCK_DAYS}, not '{}'",
                                option.spelled,
                                shown(value)
                            ))
                        })?,
                );
            }
            OptionName::PageSize => {
                request.page_size = Some(parse_page_size(&option.spelled, value).map_err(usage)?);
            }
            OptionName::Compress => {
                request.value_compression =
                    Some(parse_compression(&option.spelled, value).map_err(usage)?);
            }
            OptionName::Create => request.create = true,
            OptionName::Prefix => request.scan.prefix = Some(byte_argument()?),
            OptionName::From => request.scan.from = Some(byte_argument()?),
            OptionName::To => request.scan.to = Some(byte_argument()?),
            OptionName::Reverse => request.scan.reverse = true,
            OptionName::After => {}
            OptionName::Limit if command.is_noun() => {}
            OptionName::Limit => {
                request.scan.limit = Some(parse_limit(&option.spelled, value).map_err(usage)?);
            }
            OptionName::KeysOnly => request.scan.keys_only = true,
            OptionName::Collections => request.collection_stats = true,
            OptionName::Mono => request.mono = true,
            OptionName::Ascii => request.ascii = true,
            OptionName::ReadOnly => request.read_only = true,
            OptionName::Verify => request.verify = true,
            OptionName::Kql => request.kql = true,
            OptionName::Sparql => request.sparql = true,
            OptionName::AllowWrite => request.allow_write = true,
            OptionName::LogBatches => request.serve.log_batches = true,
            OptionName::RespCluster => request.serve.resp_cluster = true,
            OptionName::TlsSelfSigned => request.serve.tls_self_signed = true,
            OptionName::Fips => request.serve.fips = true,
            OptionName::Numa => request.serve.numa = true,
            OptionName::OnConflict => {
                request.on_conflict = parse_on_conflict(value).map_err(usage)?
            }
            OptionName::DryRun => request.dry_run = true,
            OptionName::Command if command == CommandName::Shell => {
                let text = value
                    .to_str()
                    .ok_or_else(|| usage(format!("{} must be UTF-8 text", option.spelled)))?;
                request.shell.commands.push(text.to_owned());
            }
            OptionName::KeepGoing if command == CommandName::Restore => {
                request.restore.keep_going = true;
            }
            OptionName::KeepGoing => request.shell.keep_going = true,
            OptionName::Roles => request.restore.roles = true,
            OptionName::Summary => request.sqlite_summary = true,
            OptionName::Report => request.restore.report = Some(PathBuf::from(value)),
            OptionName::At => request.restore.at = Some(value.to_string_lossy().into_owned()),
            OptionName::Dialect if command == CommandName::Restore => {
                request.dialect = check_restore_dialect(value).map_err(usage)?;
            }
            OptionName::Dialect if command == CommandName::Import => {
                request.dialect = check_import_dialect(value).map_err(usage)?;
            }
            OptionName::Define => {
                let definition = parse_define(&option.spelled, value).map_err(usage)?;
                request.restore.defines.push(definition);
            }
            OptionName::Mode => {
                let name = value.to_str().unwrap_or_default();
                request.shell.mode = Some(ResultMode::parse(name).ok_or_else(|| {
                    usage(format!(
                        "{} takes table, expanded or csv, not '{}'",
                        option.spelled,
                        shown(value)
                    ))
                })?);
            }
            OptionName::Command => {
                if request.sql.is_some() {
                    return Err(usage(
                        "give -c once; put several statements in it, separated by semicolons"
                            .to_owned(),
                    ));
                }
                let text = value
                    .to_str()
                    .ok_or_else(|| usage(format!("{} must be UTF-8 text", option.spelled)))?;
                request.sql = Some(SqlSource::Command(text.to_owned()));
            }
            OptionName::Listen => {
                request.serve.listen =
                    Some(parse_listen(&option.spelled, value, 5432).map_err(usage)?);
            }
            OptionName::MysqlListen => {
                request.serve.mysql_listen =
                    Some(parse_listen(&option.spelled, value, 3306).map_err(usage)?);
            }
            OptionName::TdsListen => {
                request.serve.tds_listen =
                    Some(parse_listen(&option.spelled, value, 1433).map_err(usage)?);
            }
            OptionName::MetricsListen => {
                request.serve.metrics_listen =
                    Some(parse_listen(&option.spelled, value, 9187).map_err(usage)?);
            }
            OptionName::MovesListen => {
                request.serve.moves_listen =
                    Some(parse_listen(&option.spelled, value, 5445).map_err(usage)?);
            }
            OptionName::McpListen => {
                request.serve.mcp_listen =
                    Some(parse_listen(&option.spelled, value, 8765).map_err(usage)?);
            }
            OptionName::McpTokenFile => request.serve.mcp_token_file = Some(PathBuf::from(value)),
            OptionName::McpTables => {
                add_table_names(&mut request.serve.mcp_tables, &option.spelled, value)
                    .map_err(usage)?;
            }
            OptionName::RespMaxMemory => {
                request.serve.resp_max_memory =
                    Some(parse_size(&option.spelled, value).map_err(usage)? as u64);
            }
            OptionName::MemcachedMaxMemory => {
                request.serve.memcached_max_memory =
                    Some(parse_size(&option.spelled, value).map_err(usage)? as u64);
            }
            OptionName::NatsNkey => {
                let key = value.to_str().unwrap_or_default();
                if !key.starts_with('U') || key.len() != 56 {
                    return Err(usage(format!(
                        "{} {key}: a user NKey is 56 characters beginning with U",
                        option.spelled
                    )));
                }
                request.serve.nats_nkeys.push(key.to_owned());
            }
            OptionName::OpcuaSubscribe => {
                let text = value.to_str().unwrap_or_default();
                let subscription = eggdb_opcua::Subscription::parse(text)
                    .map_err(|error| usage(format!("{} {error}", option.spelled)))?;
                request.serve.opcua_subscriptions.push(subscription);
            }
            OptionName::SparkplugSubscribe => {
                let text = value.to_str().unwrap_or_default();
                let source = eggdb_iot::SparkplugSource::parse(text)
                    .map_err(|error| usage(format!("{} {error}", option.spelled)))?;
                request.serve.sparkplug_sources.push(source);
            }
            OptionName::ModbusPoll => {
                let text = value.to_str().unwrap_or_default();
                let device = eggdb_iot::Device::parse(text)
                    .map_err(|error| usage(format!("{} {error}", option.spelled)))?;
                request.serve.modbus_devices.push(device);
            }
            OptionName::ExtensionListen => {
                let text = value.to_str().unwrap_or_default();
                let Some((extension, address)) = text
                    .split_once('=')
                    .filter(|(extension, _)| !extension.is_empty())
                else {
                    return Err(usage(format!(
                        "{} {text}: expected <extension>=<address>",
                        option.spelled
                    )));
                };
                let address = parse_listen(
                    &option.spelled,
                    std::ffi::OsStr::new(address),
                    DEFAULT_EXTENSION_PORT,
                )
                .map_err(usage)?;
                request
                    .serve
                    .extension_listens
                    .push((extension.to_owned(), address));
            }
            OptionName::NatsRemote => {
                let text = value.to_str().unwrap_or_default();
                let Some((prefix, address)) = text.split_once('=').filter(|(prefix, address)| {
                    !prefix.is_empty() && !prefix.contains([' ', '*', '>']) && !address.is_empty()
                }) else {
                    return Err(usage(format!(
                        "{} {text}: expected <JetStream API prefix>=<[user:password@]host:port>",
                        option.spelled
                    )));
                };
                request
                    .serve
                    .nats_remotes
                    .push((prefix.to_owned(), address.to_owned()));
            }
            OptionName::RespEviction => {
                let name = value.to_str().unwrap_or_default();
                request.serve.resp_eviction = Some(eggdb_resp::EvictionPolicy::named(name).ok_or_else(|| {
                    usage(format!(
                        "{} {name}: use noeviction, allkeys-lru, allkeys-lfu, allkeys-random, volatile-lru, volatile-lfu, volatile-random or volatile-ttl",
                        option.spelled
                    ))
                })?);
            }
            OptionName::MemcachedListen => {
                request.serve.memcached_listen =
                    Some(parse_listen(&option.spelled, value, 11211).map_err(usage)?);
            }
            OptionName::ZookeeperListen => {
                request.serve.zookeeper_listen =
                    Some(parse_listen(&option.spelled, value, 2181).map_err(usage)?);
            }
            OptionName::EtcdListen => {
                request.serve.etcd_listen =
                    Some(parse_listen(&option.spelled, value, 2379).map_err(usage)?);
            }
            OptionName::ConnectListen => {
                request.serve.connect_listen =
                    Some(parse_listen(&option.spelled, value, 8083).map_err(usage)?);
            }
            OptionName::MqttListen => {
                request.serve.mqtt_listen =
                    Some(parse_listen(&option.spelled, value, 1883).map_err(usage)?);
            }
            OptionName::SqsListen => {
                request.serve.sqs_listen =
                    Some(parse_listen(&option.spelled, value, 9324).map_err(usage)?);
            }
            OptionName::NatsListen => {
                request.serve.nats_listen =
                    Some(parse_listen(&option.spelled, value, 4222).map_err(usage)?);
            }
            OptionName::SyslogListen => {
                request.serve.syslog_listen =
                    Some(parse_listen(&option.spelled, value, 514).map_err(usage)?);
            }
            OptionName::AmqpListen => {
                request.serve.amqp_listen =
                    Some(parse_listen(&option.spelled, value, 5672).map_err(usage)?);
            }
            OptionName::KafkaListen => {
                request.serve.kafka_listen =
                    Some(parse_listen(&option.spelled, value, 9092).map_err(usage)?);
            }
            OptionName::CdcWebhook => {
                let url = value.to_str().unwrap_or_default();
                match url.strip_prefix("https://") {
                    Some(rest) => {
                        let authority = rest.split('/').next().unwrap_or_default();
                        if authority.is_empty() || authority.contains('@') {
                            return Err(usage(format!("{url} is not a valid https URL")));
                        }
                    }
                    None => {
                        eggdb_http::parse_http_url(url).map_err(usage)?;
                    }
                }
                request.serve.cdc_webhook = Some(url.to_owned());
            }
            OptionName::OtlpEndpoint => {
                let url = value.to_str().unwrap_or_default();
                match url.strip_prefix("https://") {
                    Some(rest) => {
                        let authority = rest.split('/').next().unwrap_or_default();
                        if authority.is_empty() || authority.contains('@') {
                            return Err(usage(format!("{url} is not a valid https URL")));
                        }
                    }
                    None => {
                        eggdb_http::parse_http_url(url).map_err(usage)?;
                    }
                }
                request.serve.otlp_endpoint = Some(url.to_owned());
            }
            OptionName::CdcTopic => {
                let name = value.to_str().unwrap_or_default();
                if !eggdb_kafka::valid_topic_name(name) {
                    return Err(usage(format!(
                        "{}: a topic name is 1 to 249 letters, digits, '.', '_' and '-'",
                        option.spelled
                    )));
                }
                request.serve.cdc_topic = Some(name.to_owned());
            }
            OptionName::CdcQueue => {
                let name = value.to_str().unwrap_or_default();
                if name.is_empty() || name.len() > 255 || name.contains('\0') {
                    return Err(usage(format!(
                        "{}: the queue name must be 1 to 255 characters",
                        option.spelled
                    )));
                }
                request.serve.cdc_queue = Some(name.to_owned());
            }
            OptionName::DynamodbListen => {
                request.serve.dynamodb_listen =
                    Some(parse_listen(&option.spelled, value, 8000).map_err(usage)?);
            }
            OptionName::RestListen => {
                request.serve.rest_listen =
                    Some(parse_listen(&option.spelled, value, 3000).map_err(usage)?);
            }
            OptionName::Http3Listen => {
                request.serve.http3_listen =
                    Some(parse_listen(&option.spelled, value, 443).map_err(usage)?);
            }
            OptionName::ClickhouseListen => {
                request.serve.clickhouse_listen =
                    Some(parse_listen(&option.spelled, value, 8123).map_err(usage)?);
            }
            OptionName::TrinoListen => {
                request.serve.trino_listen =
                    Some(parse_listen(&option.spelled, value, 8080).map_err(usage)?);
            }
            OptionName::FlightListen => {
                request.serve.flight_listen =
                    Some(parse_listen(&option.spelled, value, 32010).map_err(usage)?);
            }
            OptionName::GrpcListen => {
                request.serve.grpc_listen =
                    Some(parse_listen(&option.spelled, value, 50051).map_err(usage)?);
            }
            OptionName::SparqlListen => {
                request.serve.sparql_listen =
                    Some(parse_listen(&option.spelled, value, 3030).map_err(usage)?);
            }
            OptionName::SmtpRelay => {
                let text = value.to_str().unwrap_or_default();
                let valid = text.rsplit_once(':').is_some_and(|(host, port)| {
                    !host.is_empty() && port.parse::<u16>().is_ok_and(|port| port > 0)
                });
                if !valid {
                    return Err(usage(format!(
                        "{} {text}: give the relay as host:port, such as smtp.example.org:25",
                        option.spelled
                    )));
                }
                request.serve.smtp_relay = Some(text.to_owned());
            }
            OptionName::MailDomain => {
                let text = value.to_str().unwrap_or_default();
                if text.is_empty() || text.contains(['@', ' ', '/']) {
                    return Err(usage(format!(
                        "{} {text}: give a domain, such as example.org",
                        option.spelled
                    )));
                }
                request.serve.mail_domain = Some(text.to_ascii_lowercase());
            }
            OptionName::SmtpListen => {
                request.serve.smtp_listen =
                    Some(parse_listen(&option.spelled, value, 2525).map_err(usage)?);
            }
            OptionName::ImapListen => {
                request.serve.imap_listen =
                    Some(parse_listen(&option.spelled, value, 1143).map_err(usage)?);
            }
            OptionName::JmapListen => {
                request.serve.jmap_listen =
                    Some(parse_listen(&option.spelled, value, 8443).map_err(usage)?);
            }
            OptionName::DavListen => {
                request.serve.dav_listen =
                    Some(parse_listen(&option.spelled, value, 5232).map_err(usage)?);
            }
            OptionName::RestoreFrom => {
                let url = value.to_str().unwrap_or_default();
                if !url.starts_with("s3://") {
                    return Err(usage(format!(
                        "{}: give the s3://bucket/prefix that eggdb backup archives into",
                        option.spelled
                    )));
                }
                request.serve.restore_from = Some(url.to_owned());
            }
            OptionName::TenantDatabases => {
                let open = parse_whole_number(value.as_encoded_bytes())
                    .filter(|open| (1..=1_000_000).contains(open))
                    .ok_or_else(|| usage(format!("{} takes how many tenant databases may be open at once, 1 to 1000000, not '{}'", option.spelled, shown(value))))?;
                request.serve.tenant_databases = Some(open as usize);
            }
            OptionName::TenantApiListen => {
                request.serve.tenant_api_listen =
                    Some(parse_listen(&option.spelled, value, 7800).map_err(usage)?);
            }
            OptionName::FleetListen => {
                request.serve.fleet_listen =
                    Some(parse_listen(&option.spelled, value, 7700).map_err(usage)?);
            }
            OptionName::FleetReport => {
                let text = value
                    .to_str()
                    .filter(|text| text.starts_with("http://") || text.starts_with("https://"))
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes the control plane's http:// or https:// URL",
                            option.spelled
                        ))
                    })?;
                request.serve.fleet_report = Some(text.to_owned());
            }
            OptionName::FleetCluster | OptionName::FleetClass => {
                let text = value
                    .to_str()
                    .filter(|text| {
                        !text.is_empty()
                            && text.len() <= 128
                            && text.chars().all(|character| {
                                character.is_ascii_alphanumeric()
                                    || matches!(character, '-' | '_' | '.')
                            })
                    })
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes a name of letters, digits, -, _ and .",
                            option.spelled
                        ))
                    })?
                    .to_owned();
                if option.name == OptionName::FleetCluster {
                    request.serve.fleet_cluster = Some(text);
                } else {
                    request.serve.fleet_class = Some(text);
                }
            }
            OptionName::CouchListen => {
                request.serve.couch_listen =
                    Some(parse_listen(&option.spelled, value, 5984).map_err(usage)?);
            }
            OptionName::SyncListen => {
                request.serve.sync_listen =
                    Some(parse_listen(&option.spelled, value, 7600).map_err(usage)?);
            }
            OptionName::ObservabilityListen => {
                request.serve.observability_listen =
                    Some(parse_listen(&option.spelled, value, 8086).map_err(usage)?);
            }
            OptionName::S3Listen => {
                request.serve.s3_listen =
                    Some(parse_listen(&option.spelled, value, 9000).map_err(usage)?);
            }
            OptionName::CqlListen => {
                request.serve.cql_listen =
                    Some(parse_listen(&option.spelled, value, 9042).map_err(usage)?);
            }
            OptionName::StompListen => {
                request.serve.stomp_listen =
                    Some(parse_listen(&option.spelled, value, 61613).map_err(usage)?);
            }
            OptionName::BoltListen => {
                request.serve.bolt_listen =
                    Some(parse_listen(&option.spelled, value, 7687).map_err(usage)?);
            }
            OptionName::GremlinListen => {
                request.serve.gremlin_listen =
                    Some(parse_listen(&option.spelled, value, 8182).map_err(usage)?);
            }
            OptionName::ReplicationListen => {
                request.serve.replication_listen =
                    Some(parse_listen(&option.spelled, value, 5444).map_err(usage)?);
            }
            OptionName::ReplicaOf => {
                let address = value
                    .to_str()
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        usage(format!("{} takes the primary's host:port", option.spelled))
                    })?;
                let address = if address.contains(':') {
                    address.to_owned()
                } else {
                    format!("{address}:5444")
                };
                request.serve.replica_of = Some(address);
            }
            OptionName::ReplicaOfCa => request.serve.replica_of_ca = Some(PathBuf::from(value)),
            OptionName::ReplicationPeers => {
                let text = value.to_str().ok_or_else(|| {
                    usage(format!(
                        "{} takes host:port addresses separated by commas",
                        option.spelled
                    ))
                })?;
                request.serve.replication_peers = text
                    .split(',')
                    .map(str::trim)
                    .filter(|address| !address.is_empty())
                    .map(|address| {
                        if address.contains(':') {
                            address.to_owned()
                        } else {
                            format!("{address}:5444")
                        }
                    })
                    .collect();
            }
            OptionName::ReplicationAdvertise => {
                let address = value.to_str().filter(|text| text.contains(':')).ok_or_else(|| usage(format!("{} takes the host:port peers reach this server's replication listener at", option.spelled)))?;
                request.serve.replication_advertise = Some(address.to_owned());
            }
            OptionName::StandbyOf => request.serve.standby_of = Some(PathBuf::from(value)),
            OptionName::PgReplication => request.serve.pg_replication = true,
            OptionName::Cluster => {
                let text = value
                    .to_str()
                    .filter(|text| text.contains('='))
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes id=host:port for every voter, separated by commas",
                            option.spelled
                        ))
                    })?;
                request.serve.cluster = Some(text.to_owned());
            }
            OptionName::ClusterNode => {
                request.serve.cluster_node = Some(
                    value
                        .to_str()
                        .and_then(|text| text.parse::<u64>().ok())
                        .filter(|id| *id != u64::MAX)
                        .ok_or_else(|| {
                            usage(format!(
                                "{} takes this server's id in --cluster",
                                option.spelled
                            ))
                        })?,
                );
            }
            OptionName::Quorum => {
                let text = value
                    .to_str()
                    .filter(|text| text.contains('='))
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes id=host:port for every node, separated by commas",
                            option.spelled
                        ))
                    })?;
                request.serve.quorum = Some(text.to_owned());
            }
            OptionName::IdleExit => {
                let seconds = parse_whole_number(value.as_encoded_bytes())
                    .filter(|seconds| *seconds > 0)
                    .ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of seconds above 0, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.serve.idle_exit_seconds = Some(seconds);
            }
            OptionName::Region => {
                let text = value
                    .to_str()
                    .filter(|text| !text.is_empty() && text.chars().all(|character| character.is_ascii_alphanumeric() || character == '-'))
                    .ok_or_else(|| usage(format!("{} takes this server's region, such as eu-west-1: letters, digits and -", option.spelled)))?;
                request.serve.region = Some(text.to_owned());
            }
            OptionName::EdgeOf => {
                let text = value
                    .to_str()
                    .filter(|text| text.starts_with("s3://"))
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes s3://bucket/prefix, where eggdb backup archives the copies",
                            option.spelled
                        ))
                    })?;
                request.serve.edge_of = Some(text.to_owned());
            }
            OptionName::EdgeCache => {
                let bytes = parse_size(&option.spelled, value).map_err(usage)?;
                request.serve.edge_cache = Some(bytes as u64);
            }
            OptionName::PageStoreDisk => {
                let bytes = parse_size(&option.spelled, value).map_err(usage)?;
                request.serve.page_store_disk = Some(bytes as u64);
            }
            OptionName::PageStore => {
                let text = value
                    .to_str()
                    .filter(|text| text.starts_with("s3://"))
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes s3://bucket/prefix, where the database's pages are kept",
                            option.spelled
                        ))
                    })?;
                request.serve.page_store = Some(text.to_owned());
            }
            OptionName::MultiPrimary => {
                let text = value.to_str().filter(|text| text.contains('=')).ok_or_else(|| usage(format!("{} takes name=postgresql://host:port/database for every other server, separated by commas", option.spelled)))?;
                request.serve.multi_primary = Some(text.to_owned());
            }
            OptionName::MultiPrimaryNode => {
                let text = value
                    .to_str()
                    .filter(|text| {
                        !text.is_empty()
                            && text.chars().all(|character| {
                                character.is_ascii_alphanumeric()
                                    || character == '-'
                                    || character == '_'
                            })
                    })
                    .ok_or_else(|| {
                        usage(format!(
                            "{} takes this server's name in its group: letters, digits, - and _",
                            option.spelled
                        ))
                    })?;
                request.serve.multi_primary_node = Some(text.to_owned());
            }
            OptionName::QuorumNode => {
                request.serve.quorum_node = Some(
                    value
                        .to_str()
                        .and_then(|text| text.parse::<u64>().ok())
                        .ok_or_else(|| {
                            usage(format!(
                                "{} takes this server's id in --quorum",
                                option.spelled
                            ))
                        })?,
                );
            }
            OptionName::QuorumReplicas => {
                let numbers: Vec<usize> = value
                    .to_str()
                    .map(|text| {
                        text.split(',')
                            .filter_map(|part| part.trim().parse().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                let [n, r, w] = numbers[..] else {
                    return Err(usage(format!(
                        "{} takes n,r,w: the replicas of each key, the answers a read needs and the acknowledgements a write needs, such as 3,2,2",
                        option.spelled
                    )));
                };
                request.serve.quorum_replicas = Some((n, r, w));
            }
            OptionName::QuorumResolution => {
                let text = value
                    .to_str()
                    .filter(|text| matches!(*text, "lww" | "siblings" | "counter" | "set"))
                    .ok_or_else(|| {
                        usage(format!(
                            "{} must be lww, siblings, counter or set, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.serve.quorum_resolution = Some(text.to_owned());
            }
            OptionName::ClusterSeed => request.serve.cluster_seed = true,
            OptionName::ClusterCa => request.serve.cluster_ca = Some(PathBuf::from(value)),
            OptionName::CdcCapture => {
                request.serve.cdc_capture_engine = match value.to_str() {
                    Some("engine") => true,
                    Some("triggers") => false,
                    _ => {
                        return Err(usage(format!(
                            "{} takes triggers (the eggdb_cdc extension's, the default) or engine (every table, no triggers)",
                            option.spelled
                        )));
                    }
                };
            }
            OptionName::ApplyDelay => {
                request.serve.apply_delay_seconds = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|seconds| *seconds <= 30 * 86_400)
                        .ok_or_else(|| usage(format!("{} takes how many seconds a standby stays behind its primary, at most 30 days", option.spelled)))?,
                );
            }
            OptionName::FailoverAfter => {
                request.serve.failover_after_seconds = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|seconds| (2..=3_600).contains(seconds))
                        .ok_or_else(|| usage(format!("{} takes the seconds without the primary before a failover, 2 to 3600", option.spelled)))?,
                );
            }
            OptionName::SynchronousReplicas => {
                request.serve.synchronous_replicas = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|count| (1..=64).contains(count))
                        .and_then(|count| usize::try_from(count).ok())
                        .ok_or_else(|| {
                            usage(format!(
                                "{} takes how many replicas acknowledge each commit, 1 to 64",
                                option.spelled
                            ))
                        })?,
                );
            }
            OptionName::MongoListen => {
                request.serve.mongo_listen =
                    Some(parse_listen(&option.spelled, value, 27017).map_err(usage)?);
            }
            OptionName::MongoReplicaSet => {
                let name = value.to_str().unwrap_or_default();
                if name.is_empty()
                    || !name.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
                    })
                {
                    return Err(usage(format!(
                        "{} takes a replica set name of letters, digits, '-', '_' and '.'",
                        option.spelled
                    )));
                }
                request.serve.mongo_replica_set = Some(name.to_owned());
            }
            OptionName::EsListen => {
                request.serve.es_listen =
                    Some(parse_listen(&option.spelled, value, 9200).map_err(usage)?);
            }
            OptionName::EsUsers => request.serve.es_users = Some(PathBuf::from(value)),
            OptionName::EsPermissionField => {
                if value.is_empty() || value.split('.').any(str::is_empty) {
                    return Err(usage(format!(
                        "{}: give a field name or a dotted path such as acl.readers",
                        option.spelled
                    )));
                }
                request.serve.es_permission_field = Some(value.to_owned());
            }
            OptionName::RespListen => {
                request.serve.resp_listen =
                    Some(parse_listen(&option.spelled, value, 6379).map_err(usage)?);
            }
            OptionName::Dialect => {
                let name = value.to_str().unwrap_or_default();
                request.dialect = eggdb_sql::Dialect::named(name).ok_or_else(|| {
                    usage(format!(
                        "{} takes postgresql, mysql, sqlite, oracle or sqlserver, not '{}'",
                        option.spelled,
                        shown(value)
                    ))
                })?;
            }
            OptionName::User => {
                request.serve.user = Some(parse_name(&option.spelled, value).map_err(usage)?);
            }
            OptionName::Database => {
                request.serve.database = Some(parse_name(&option.spelled, value).map_err(usage)?);
            }
            OptionName::PasswordFile => request.serve.password_file = Some(export_file(value)),
            OptionName::SocketDir | OptionName::MysqlSocket => {
                if !eggdb_platform::local_socket::LOCAL_SOCKETS_SUPPORTED {
                    return Err(usage(format!(
                        "{} is not available on this OS; connect over --listen instead",
                        option.spelled
                    )));
                }
                if option.name == OptionName::SocketDir {
                    request.serve.socket_dir = Some(PathBuf::from(value));
                } else {
                    request.serve.mysql_socket = Some(PathBuf::from(value));
                }
            }
            OptionName::TdsPipe => {
                if !eggdb_platform::local_socket::NAMED_PIPES_SUPPORTED {
                    return Err(usage(format!(
                        "{} is only available on Windows; connect over --tds-listen here",
                        option.spelled
                    )));
                }
                request.serve.tds_pipe = Some(parse_name(&option.spelled, value).map_err(usage)?);
            }
            OptionName::MysqlPipe => {
                if !eggdb_platform::local_socket::NAMED_PIPES_SUPPORTED {
                    return Err(usage(format!(
                        "{} is only available on Windows; use --mysql-socket here",
                        option.spelled
                    )));
                }
                let name = parse_name(&option.spelled, value).map_err(usage)?;
                if name.contains('\\') {
                    return Err(usage(format!(
                        "{} needs a pipe name without a backslash, such as {}",
                        option.spelled,
                        eggdb_platform::local_socket::MYSQL_DEFAULT_PIPE
                    )));
                }
                request.serve.mysql_pipe = Some(name);
            }
            OptionName::TlsClientCa => request.serve.tls_client_ca = Some(PathBuf::from(value)),
            OptionName::TlsCertificate => {
                request.serve.tls_certificate = Some(PathBuf::from(value))
            }
            OptionName::AuthRules => request.serve.auth_rules = Some(PathBuf::from(value)),
            OptionName::UserMaps => request.serve.user_maps = Some(PathBuf::from(value)),
            OptionName::TlsKey => request.serve.tls_key = Some(PathBuf::from(value)),
            OptionName::TlsMinVersion => {
                request.serve.tls_min_version = Some(match value.as_encoded_bytes() {
                    b"1.2" => eggdb_tls::MinimumVersion::Tls12,
                    b"1.3" => eggdb_tls::MinimumVersion::Tls13,
                    _ => {
                        return Err(usage(format!(
                            "{} needs 1.2 or 1.3, not {}",
                            option.spelled,
                            shown(value)
                        )));
                    }
                });
            }
            OptionName::MaxConnections => {
                let count = parse_whole_number(value.as_encoded_bytes())
                    .filter(|&count| count >= 1)
                    .and_then(|count| usize::try_from(count).ok())
                    .ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of at least 1, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.serve.max_connections = Some(count);
            }
            OptionName::MaxConnectionMemory => {
                let bytes = parse_size(&option.spelled, value).map_err(usage)?;
                if bytes < SMALLEST_CONNECTION_MEMORY {
                    return Err(usage(format!(
                        "{} needs at least 1m, so a client can still send its usual requests, not '{}'",
                        option.spelled,
                        shown(value)
                    )));
                }
                request.serve.max_connection_memory = Some(bytes);
            }
            OptionName::MemoryLimit => {
                let bytes = parse_size(&option.spelled, value).map_err(usage)?;
                if bytes < SMALLEST_MEMORY_LIMIT {
                    return Err(usage(format!(
                        "{} needs at least 16m, enough for the page cache, the catalog and one connection, not '{}'",
                        option.spelled,
                        shown(value)
                    )));
                }
                request.serve.memory_limit = Some(bytes);
            }
            OptionName::IdleTimeout => {
                let seconds = parse_whole_number(value.as_encoded_bytes()).ok_or_else(|| {
                    usage(format!(
                        "{} needs a whole number of seconds, 0 for none, not '{}'",
                        option.spelled,
                        shown(value)
                    ))
                })?;
                request.serve.idle_timeout_seconds = Some(seconds);
            }
            OptionName::RateLimit => {
                let requests = parse_whole_number(value.as_encoded_bytes())
                    .filter(|&requests| requests >= 1)
                    .and_then(|requests| u32::try_from(requests).ok())
                    .ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of requests a second, at least 1, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.serve.rate_limit = Some(requests);
            }
            OptionName::TcpKeepalive => {
                let seconds = parse_whole_number(value.as_encoded_bytes())
                    .filter(|&seconds| seconds <= eggdb_platform::TcpKeepAlive::MAX_SECONDS)
                    .ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of seconds up to {}, 0 for no keep-alives, not '{}'",
                            option.spelled,
                            eggdb_platform::TcpKeepAlive::MAX_SECONDS,
                            shown(value)
                        ))
                    })?;
                request.serve.tcp_keepalive_seconds = Some(seconds);
            }
            OptionName::LogSlowStatements => {
                let milliseconds =
                    parse_whole_number(value.as_encoded_bytes()).ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of milliseconds, 0 to log every statement, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.serve.log_slow_statements_ms = Some(milliseconds);
            }
            OptionName::StatementStatistics => {
                let count = parse_whole_number(value.as_encoded_bytes())
                    .and_then(|count| usize::try_from(count).ok())
                    .ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of statements, 0 to keep none, not '{}'",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.serve.statement_statistics = Some(count);
            }
            OptionName::Csv => request.csv.source = Some(export_file(value)),
            OptionName::Parquet => request.csv.parquet = Some(PathBuf::from(value)),
            OptionName::ParquetCompression => {
                request.csv.parquet_compression =
                    match value.as_encoded_bytes().to_ascii_lowercase().as_slice() {
                        b"none" | b"uncompressed" => eggdb_parquet::Compression::Uncompressed,
                        b"gzip" => eggdb_parquet::Compression::Gzip,
                        b"zstd" => eggdb_parquet::Compression::Zstd,
                        _ => {
                            return Err(format!(
                                "{} takes none, gzip or zstd, not '{}'",
                                option.spelled,
                                shown(value)
                            ));
                        }
                    };
            }
            OptionName::Ndjson => request.csv.ndjson = Some(PathBuf::from(value)),
            OptionName::Xlsx => request.csv.xlsx = Some(PathBuf::from(value)),
            OptionName::Dbf => request.csv.dbf = Some(PathBuf::from(value)),
            OptionName::Copybook => request.csv.copybook = Some(PathBuf::from(value)),
            OptionName::Ebcdic => request.csv.ebcdic = Some(PathBuf::from(value)),
            OptionName::Avro => request.csv.avro = Some(PathBuf::from(value)),
            OptionName::Iceberg => request.csv.iceberg = Some(PathBuf::from(value)),
            OptionName::Arrow => request.csv.arrow = Some(PathBuf::from(value)),
            OptionName::SqlDump => {
                request.csv.sql_dump = Some(match value.to_str().unwrap_or_default() {
                    "postgresql" | "postgres" => eggdb_sql::Dialect::PostgreSql,
                    "mysql" | "mariadb" => eggdb_sql::Dialect::MySql,
                    "sqlserver" | "mssql" | "tsql" => eggdb_sql::Dialect::SqlServer,
                    "oracle" => eggdb_sql::Dialect::Oracle,
                    "sqlite" | "sqlite3" => eggdb_sql::Dialect::Sqlite,
                    _ => {
                        return Err(usage(format!(
                            "{} takes postgresql, mysql, sqlserver, oracle or sqlite, not '{}'",
                            option.spelled,
                            shown(value)
                        )));
                    }
                });
            }
            OptionName::Header => request.csv.header = true,
            OptionName::WholeDump => request.csv.whole_dump = true,
            OptionName::WithStatistics => request.csv.with_statistics = true,
            OptionName::KeepNulls => request.csv.keep_nulls = true,
            OptionName::Unicode => request.csv.unicode = true,
            OptionName::Native => request.csv.native = true,
            OptionName::FormatFile => request.csv.format_file = Some(PathBuf::from(value)),
            OptionName::Table
            | OptionName::Delimiter
            | OptionName::Null
            | OptionName::RowTerminator => {
                let text = value
                    .to_str()
                    .ok_or_else(|| usage(format!("{} must be UTF-8 text", option.spelled)))?
                    .to_owned();
                match option.name {
                    OptionName::Table => request.csv.table = Some(text),
                    OptionName::Delimiter => request.csv.delimiter = Some(text),
                    OptionName::RowTerminator => request.csv.row_terminator = Some(text),
                    _ => request.csv.null = Some(text),
                }
            }
            OptionName::TimeLimit => {
                request.time_limit = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|seconds| (1..=MOST_TIME_LIMIT_SECONDS).contains(seconds))
                        .ok_or_else(|| {
                            usage(format!(
                                "{} must be a whole number of seconds from 1 to {MOST_TIME_LIMIT_SECONDS}, not '{}'",
                                option.spelled,
                                shown(value)
                            ))
                        })?,
                );
            }
            OptionName::Tables => {
                add_table_names(&mut request.tables, &option.spelled, value).map_err(usage)?;
            }
            OptionName::Keys => {
                add_key_prefixes(&mut request.key_prefixes, &option.spelled, value)
                    .map_err(usage)?;
            }
            OptionName::CallGap => {
                request.call_gap_ms = Some(
                    parse_whole_number(value.as_encoded_bytes())
                        .filter(|milliseconds| *milliseconds <= MOST_CALL_GAP_MS)
                        .ok_or_else(|| {
                            usage(format!(
                                "{} must be a whole number of milliseconds from 0 to {MOST_CALL_GAP_MS}, not '{}'",
                                option.spelled,
                                shown(value)
                            ))
                        })?,
                );
            }
            OptionName::Collection => {
                request.collection = Some(
                    parse_collection_name(Some(option.spelled.as_str()), value).map_err(usage)?,
                );
            }
            OptionName::Ttl => {
                request.ttl = Some(parse_ttl_option(&option.spelled, value).map_err(usage)?);
            }
            OptionName::Schema if command == CommandName::Follow => {
                for name in value.to_str().unwrap_or_default().split(',') {
                    let name = name.trim();
                    if name.is_empty() {
                        return Err(usage(format!(
                            "{} needs schema names separated by commas, not {}",
                            option.spelled,
                            shown(value)
                        )));
                    }
                    request.follow.schemas.push(name.to_owned());
                }
            }
            OptionName::Schema => {
                request.schema = Some(parse_name(&option.spelled, value).map_err(usage)?);
            }
            OptionName::Publication => {
                request.follow.publication =
                    Some(parse_name(&option.spelled, value).map_err(usage)?);
            }
            OptionName::Poll => {
                let seconds = parse_whole_number(value.as_encoded_bytes())
                    .filter(|&seconds| seconds >= 1)
                    .ok_or_else(|| {
                        usage(format!(
                            "{} needs a whole number of seconds, at least 1, not {}",
                            option.spelled,
                            shown(value)
                        ))
                    })?;
                request.follow.poll_seconds = Some(seconds);
            }
            OptionName::ReconnectFor => {
                let seconds = parse_whole_number(value.as_encoded_bytes()).ok_or_else(|| {
                    usage(format!(
                        "{} needs a whole number of seconds (0 to stop at the first lost connection), not {}",
                        option.spelled,
                        shown(value)
                    ))
                })?;
                request.follow.reconnect_seconds = Some(seconds);
            }
            OptionName::Until => {
                if value.as_encoded_bytes() != b"caught-up" {
                    return Err(usage(format!(
                        "{} takes caught-up, not {}",
                        option.spelled,
                        shown(value)
                    )));
                }
                request.follow.until_caught_up = true;
            }
            OptionName::Changes => {
                request.follow.sql_server_changes = Some(match value.as_encoded_bytes() {
                    b"cdc" => SqlServerChanges::ChangeDataCapture,
                    b"change-tracking" => SqlServerChanges::ChangeTracking,
                    _ => {
                        return Err(usage(format!(
                            "{} takes cdc or change-tracking, not {}",
                            option.spelled,
                            shown(value)
                        )));
                    }
                });
            }
            OptionName::IfAbsent => request.swap.if_absent = true,
            OptionName::Delete => request.swap.delete = true,
            OptionName::Help | OptionName::Version => {}
        }
    }
    if request.scan.prefix.is_some() && (request.scan.from.is_some() || request.scan.to.is_some()) {
        return Err(usage(
            "--prefix cannot be combined with --from or --to".to_owned(),
        ));
    }
    let arguments = &tokens.positionals[1..];
    if command == CommandName::Collection {
        return collection_request(request, arguments);
    }
    if command == CommandName::Table {
        return table_request(request, tokens, arguments);
    }
    if command == CommandName::Row {
        return row_request(request, tokens, arguments);
    }
    if command == CommandName::Memory {
        return memory_request(request, tokens, arguments);
    }
    if command == CommandName::Rdf {
        return rdf_request(request, arguments);
    }
    if command == CommandName::Graph {
        return graph_request(request, arguments);
    }
    if command == CommandName::Document {
        return document_request(request, arguments);
    }
    if command == CommandName::Search {
        return search_request(request, arguments);
    }
    if command == CommandName::Resp {
        return resp_request(request, arguments);
    }
    if command == CommandName::Question {
        return question_request(request, arguments);
    }
    if command == CommandName::Sqlite {
        return sqlite_request(request, arguments);
    }
    if request.swap.if_absent && request.swap.delete {
        return Err(usage(
            "--if-absent with --delete would change nothing: an absent key cannot be deleted"
                .to_owned(),
        ));
    }
    let swap_arguments =
        2 + usize::from(!request.swap.if_absent) + usize::from(!request.swap.delete);
    let (least, most) = match command {
        CommandName::Create
        | CommandName::Scan
        | CommandName::Check
        | CommandName::Stats
        | CommandName::Compact
        | CommandName::Ui
        | CommandName::Gui
        | CommandName::Serve
        | CommandName::Shell
        | CommandName::Mcp
        | CommandName::Audit
        | CommandName::Explain
        | CommandName::Collection
        | CommandName::Table
        | CommandName::Row
        | CommandName::Memory
        | CommandName::Rdf
        | CommandName::Graph
        | CommandName::Document
        | CommandName::Search
        | CommandName::Resp
        | CommandName::Question
        | CommandName::Sqlite => (1, 1),
        CommandName::Export | CommandName::Import | CommandName::Sql | CommandName::Restore => {
            (1, 2)
        }
        CommandName::Get | CommandName::Del | CommandName::Ttl | CommandName::Persist => (2, 2),
        CommandName::Put | CommandName::Incr | CommandName::Decr => (2, 3),
        CommandName::Expire => (3, 3),
        CommandName::Backup | CommandName::Follow => (2, 2),
        CommandName::Cas => (swap_arguments, swap_arguments),
    };
    if arguments.len() < least {
        return Err(usage(missing_arguments(command, arguments.len())));
    }
    if arguments.len() > most {
        return Err(too_many_arguments(&arguments[most..], Some(command)));
    }
    request.file = PathBuf::from(arguments[0]);
    if command == CommandName::Explain {
        let given =
            matches!(&request.sql, Some(SqlSource::Command(text)) if !text.trim().is_empty());
        if !given {
            return Err(usage(EXPLAIN_NEEDS_A_STATEMENT.to_owned()));
        }
        return Ok(request);
    }
    if command == CommandName::Sql {
        if request.read_only && request.create {
            return Err(usage(READ_ONLY_CANNOT_CREATE.to_owned()));
        }
        match (arguments.get(1), &request.sql) {
            (Some(_), Some(_)) => {
                return Err(usage(
                    "give the SQL with -c or as a script, not both".to_owned(),
                ));
            }
            (Some(script), None) => {
                request.sql = Some(match export_file(script) {
                    ExportFile::Standard => SqlSource::Stdin,
                    ExportFile::Path(path) => SqlSource::Script(path),
                });
            }
            (None, Some(_)) => {}
            (None, None) => request.sql = Some(SqlSource::Stdin),
        }
        if !request.restore.defines.is_empty() {
            if request.dialect != eggdb_sql::Dialect::Oracle {
                return Err(usage(DEFINE_NEEDS_ORACLE.to_owned()));
            }
            if matches!(request.sql, Some(SqlSource::Command(_))) {
                return Err(usage(
                    "--define goes with a script: -c runs its SQL as written, with no substitution"
                        .to_owned(),
                ));
            }
        }
        return Ok(request);
    }
    if command == CommandName::Restore {
        request.restore.dump = arguments.get(1).map(|argument| export_file(argument));
        if !request.restore.defines.is_empty() && request.dialect != eggdb_sql::Dialect::Oracle {
            return Err(usage(DEFINE_NEEDS_ORACLE.to_owned()));
        }
        return Ok(request);
    }
    if command == CommandName::Follow {
        if arguments[0].as_encoded_bytes() == b"-" {
            return Err(usage(
                "follow writes into a database file, and stdin is not one. Give a path.".to_owned(),
            ));
        }
        request.follow.source = arguments[1]
            .to_str()
            .ok_or_else(|| usage("the source URL must be UTF-8 text".to_owned()))?
            .to_owned();
        return Ok(request);
    }
    if command == CommandName::Backup {
        if arguments[1].as_encoded_bytes() == b"-" {
            return Err(usage(
                "backup writes a file it can sync and verify, and stdout is not one. Give a path."
                    .to_owned(),
            ));
        }
        request.copy = Some(PathBuf::from(arguments[1]));
        return Ok(request);
    }
    if command == CommandName::Compact {
        if request.remove_encryption && (request.new_key.is_some() || request.key_only) {
            return Err(usage(
                "--remove-encryption writes the file without a key: leave out the new key and --key-only"
                    .to_owned(),
            ));
        }
        if request.key_only && request.new_key.is_none() {
            return Err(usage(
                "--key-only changes the key of an encrypted file: name the new one with --new-key-file or --new-key-source"
                    .to_owned(),
            ));
        }
        return Ok(request);
    }
    if matches!(command, CommandName::Export | CommandName::Import) {
        request.export_file = arguments.get(1).map(|argument| export_file(argument));
        check_csv_options(&request).map_err(usage)?;
        return Ok(request);
    }
    let byte_argument = |argument: &&OsStr| {
        ByteArgument::parse(argument).map_err(|message| Failure::usage(message, Some(command)))
    };
    request.key = arguments.get(1).map(byte_argument).transpose()?;
    match command {
        CommandName::Expire => {
            let time = arguments.get(2).copied().unwrap_or_default();
            request.ttl = Some(parse_expire_time(time, arguments[1]).map_err(usage)?);
        }
        CommandName::Incr | CommandName::Decr => {
            request.step = arguments
                .get(2)
                .map(|step| parse_step(command, step))
                .transpose()
                .map_err(usage)?;
        }
        CommandName::Cas => {
            let mut rest = arguments[2..].iter();
            if !request.swap.if_absent {
                request.swap.expected = rest.next().map(byte_argument).transpose()?;
            }
            if !request.swap.delete {
                request.value = rest.next().map(byte_argument).transpose()?;
            }
        }
        _ => request.value = arguments.get(2).map(byte_argument).transpose()?,
    }
    Ok(request)
}

const TIME_EXAMPLES: &str = "30s, 5m, 1h30m, 7d or 1500ms";

fn parse_ttl_option(spelled: &str, value: &OsStr) -> Result<Duration, String> {
    match eggdb_ui::parse_time_to_live(value.to_str().unwrap_or_default()) {
        Ok(ttl) => Ok(ttl),
        Err(eggdb_ui::TimeToLiveError::Zero) => Err(format!(
            "{spelled} 0 would remove the key as soon as it is stored; leave {spelled} out, or give a time above 0"
        )),
        Err(eggdb_ui::TimeToLiveError::NotATime) => Err(format!(
            "{spelled} needs a time such as {TIME_EXAMPLES}, not '{}'",
            shown(value)
        )),
    }
}

fn parse_expire_time(value: &OsStr, key: &OsStr) -> Result<Duration, String> {
    match eggdb_ui::parse_time_to_live(value.to_str().unwrap_or_default()) {
        Ok(ttl) => Ok(ttl),
        Err(eggdb_ui::TimeToLiveError::Zero) => Err(format!(
            "a time to live of 0 would remove {} now; use eggdb del",
            shown(key)
        )),
        Err(eggdb_ui::TimeToLiveError::NotATime) => Err(format!(
            "expire needs a time such as {TIME_EXAMPLES}, not '{}'",
            shown(value)
        )),
    }
}

fn parse_step(command: CommandName, value: &OsStr) -> Result<u64, String> {
    parse_whole_number(value.as_encoded_bytes())
        .filter(|&step| i64::try_from(step).is_ok())
        .ok_or_else(|| {
            format!(
                "{} needs a whole number from 0 to {}, not '{}'",
                command.name(),
                i64::MAX,
                shown(value)
            )
        })
}

fn collection_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Collection;
    let usage = |message: String| Failure::usage(message, Some(command));
    let Some(action) = arguments.first() else {
        return Err(usage(COLLECTION_NEEDS_A_VERB.to_owned()));
    };
    let action = match action.as_encoded_bytes() {
        b"list" => CollectionAction::List,
        b"add" => CollectionAction::Add,
        b"delete" | b"del" => CollectionAction::Delete,
        b"move" | b"rename" => CollectionAction::Move,
        _ => return Err(usage(COLLECTION_NEEDS_A_VERB.to_owned())),
    };
    let (verb, needed) = match action {
        CollectionAction::List => ("list", 2),
        CollectionAction::Add => ("add", 3),
        CollectionAction::Delete => ("delete", 3),
        CollectionAction::Move => ("move", 4),
    };
    if arguments.len() < needed {
        let needs = match (action, arguments.len()) {
            (CollectionAction::List, _) => "a file",
            (CollectionAction::Move, 1) => "a file, a collection name and its new name",
            (CollectionAction::Move, 2) => "a collection name and its new name",
            (CollectionAction::Move, _) => "the collection's new name",
            (_, 1) => "a file and a collection name",
            _ => "a collection name",
        };
        return Err(usage(format!("eggdb collection {verb} needs {needs}")));
    }
    if arguments.len() > needed {
        return Err(too_many_arguments(&arguments[needed..], Some(command)));
    }
    request.collection_action = Some(action);
    request.file = PathBuf::from(arguments[1]);
    if let Some(name) = arguments.get(2) {
        request.collection = Some(parse_collection_name(None, name).map_err(usage)?);
    }
    if let Some(new_name) = arguments.get(3) {
        request.new_collection_name = Some(parse_collection_name(None, new_name).map_err(usage)?);
    }
    Ok(request)
}

fn table_request(
    mut request: Request,
    tokens: &Tokens<'_>,
    arguments: &[&OsStr],
) -> Result<Request, Failure> {
    let command = CommandName::Table;
    let usage = |message: String| Failure::usage(message, Some(command));
    let action = match arguments.first().map(|action| action.as_encoded_bytes()) {
        Some(b"list") => TableAction::List,
        Some(b"show") => TableAction::Show,
        Some(b"sample") => TableAction::Sample,
        _ => return Err(usage(TABLE_NEEDS_A_VERB.to_owned())),
    };
    let foreign = tokens.options.iter().find(|option| match option.name {
        OptionName::Limit => action == TableAction::Show,
        OptionName::Schema | OptionName::After => action != TableAction::List,
        _ => false,
    });
    if let Some(option) = foreign {
        return Err(usage(format!(
            "unknown option '{}' for eggdb table {}",
            option.spelled,
            action.name()
        )));
    }
    let needed = if action == TableAction::List { 2 } else { 3 };
    if arguments.len() < needed {
        let needs = match (action, arguments.len()) {
            (TableAction::List, _) => "a file",
            (_, 1) => "a file and a table name",
            _ => "a table name",
        };
        return Err(usage(format!(
            "eggdb table {} needs {needs}",
            action.name()
        )));
    }
    if arguments.len() > needed {
        return Err(too_many_arguments(&arguments[needed..], Some(command)));
    }
    request.scan.limit = match given_limit(tokens) {
        Some((spelled, value)) if action == TableAction::Sample => {
            Some(parse_sample_rows(spelled, value).map_err(usage)?)
        }
        Some((spelled, value)) => Some(parse_page_limit(spelled, value).map_err(usage)?),
        None => None,
    };
    request.after = given_cursor(tokens, CursorList::Tables).map_err(usage)?;
    request.table_action = Some(action);
    request.file = PathBuf::from(arguments[1]);
    request.table = arguments.get(2).map(|name| name.to_os_string());
    Ok(request)
}

fn row_request(
    mut request: Request,
    tokens: &Tokens<'_>,
    arguments: &[&OsStr],
) -> Result<Request, Failure> {
    let command = CommandName::Row;
    let usage = |message: String| Failure::usage(message, Some(command));
    if arguments.first().map(|verb| verb.as_encoded_bytes()) != Some(b"list".as_slice()) {
        return Err(usage(ROW_NEEDS_A_VERB.to_owned()));
    }
    if arguments.len() < 3 {
        let needs = if arguments.len() == 1 {
            "a file and a table name"
        } else {
            "a table name"
        };
        return Err(usage(format!("eggdb row list needs {needs}")));
    }
    if arguments.len() > 3 {
        return Err(too_many_arguments(&arguments[3..], Some(command)));
    }
    request.scan.limit = given_limit(tokens)
        .map(|(spelled, value)| parse_page_limit(spelled, value))
        .transpose()
        .map_err(usage)?;
    request.after = given_cursor(tokens, CursorList::Rows).map_err(usage)?;
    request.file = PathBuf::from(arguments[1]);
    request.table = Some(arguments[2].to_os_string());
    Ok(request)
}

fn given_limit<'t>(tokens: &'t Tokens<'_>) -> Option<(&'t str, &'t OsStr)> {
    tokens
        .options
        .iter()
        .rev()
        .find(|option| option.name == OptionName::Limit)
        .map(|option| (option.spelled.as_str(), option.value.unwrap_or_default()))
}

fn given_cursor(tokens: &Tokens<'_>, list: CursorList) -> Result<Option<String>, String> {
    let Some(option) = tokens
        .options
        .iter()
        .rev()
        .find(|option| option.name == OptionName::After)
    else {
        return Ok(None);
    };
    let value = option.value.unwrap_or_default();
    let refused = |refusal: CursorRefusal| {
        refusal.message(&option.spelled, list, "", &shown_cursor(&shown(value)))
    };
    let Some(text) = value.to_str() else {
        return Err(refused(CursorRefusal::Malformed));
    };
    let checked = match list {
        CursorList::Tables => decode_cursor(list, "", text).map(|_| ()),
        CursorList::Rows => check_cursor(list, text),
    };
    checked.map_err(refused)?;
    Ok(Some(text.to_owned()))
}

fn parse_page_limit(option: &str, value: &OsStr) -> Result<u64, String> {
    parse_whole_number(value.as_encoded_bytes())
        .filter(|&count| count >= 1)
        .ok_or_else(|| {
            format!(
                "{option} needs a whole number of at least 1, not '{}'",
                shown(value)
            )
        })
}

fn parse_sample_rows(option: &str, value: &OsStr) -> Result<u64, String> {
    parse_whole_number(value.as_encoded_bytes())
        .filter(|rows| (1..=MOST_SAMPLE_ROWS).contains(rows))
        .ok_or_else(|| {
            format!(
                "{option} needs a whole number from 1 to {MOST_SAMPLE_ROWS}, not '{}'; for more rows use eggdb sql",
                shown(value)
            )
        })
}

const EXPLAIN_NEEDS_A_STATEMENT: &str = "eggdb explain needs a statement: give it with -c";
const READ_ONLY_CANNOT_CREATE: &str =
    "--read-only cannot be combined with --create: a read-only open never creates a file";
const TABLE_NEEDS_A_VERB: &str = "table needs list, show or sample";
const ROW_NEEDS_A_VERB: &str = "row needs list";
const MEMORY_NEEDS_A_VERB: &str = "memory needs add, get or delete";
const RDF_NEEDS_A_VERB: &str = "rdf needs get or run";
const GRAPH_NEEDS_A_VERB: &str = "graph needs get or run";
const DOCUMENT_NEEDS_A_VERB: &str = "document needs get";
const SEARCH_NEEDS_A_VERB: &str = "search needs get";
const RESP_NEEDS_A_VERB: &str = "resp needs get";
const QUESTION_NEEDS_A_VERB: &str = "question needs get";
const SQLITE_NEEDS_A_VERB: &str = "sqlite needs diff, show, restore or copy";

fn sqlite_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Sqlite;
    let usage = |message: &str| Failure::usage(message, Some(command));
    let verb = match arguments.first().and_then(|verb| verb_of(command, verb)) {
        Some("diff") => SqliteVerb::Diff,
        Some("show") => SqliteVerb::Show,
        Some("restore") => SqliteVerb::Restore,
        Some("copy") => SqliteVerb::Copy,
        _ => return Err(usage(SQLITE_NEEDS_A_VERB)),
    };
    let (least, most, missing) = match verb {
        SqliteVerb::Diff => (3, 3, "eggdb sqlite diff needs two database files"),
        SqliteVerb::Show => (2, 2, "eggdb sqlite show needs an SQLite file"),
        SqliteVerb::Restore => (2, 3, "eggdb sqlite restore needs the damaged file"),
        SqliteVerb::Copy => (3, 3, "eggdb sqlite copy needs the file and its copy"),
    };
    if arguments.len() < least {
        return Err(usage(missing));
    }
    if arguments.len() > most {
        return Err(too_many_arguments(&arguments[most..], Some(command)));
    }
    if verb != SqliteVerb::Diff && (request.csv.table.is_some() || request.sqlite_summary) {
        return Err(usage("--table and --summary go with eggdb sqlite diff"));
    }
    request.file = PathBuf::from(arguments[1]);
    request.sqlite = Some((verb, arguments.get(2).map(PathBuf::from)));
    Ok(request)
}

fn question_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Question;
    let usage = |message: String| Failure::usage(message, Some(command));
    if arguments.first().map(|verb| verb.as_encoded_bytes()) != Some(b"get") {
        return Err(usage(QUESTION_NEEDS_A_VERB.to_owned()));
    }
    if arguments.len() < 5 {
        return Err(usage(
            "eggdb question get needs a file, an endpoint, a model and a question".to_owned(),
        ));
    }
    if arguments.len() > 5 {
        return Err(too_many_arguments(&arguments[5..], Some(command)));
    }
    let text = |at: usize| -> Result<String, Failure> {
        arguments[at]
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| usage("the endpoint, the model and the question are UTF-8".to_owned()))
    };
    request.file = PathBuf::from(arguments[1]);
    request.question = Some((text(2)?, text(3)?, text(4)?));
    Ok(request)
}

fn resp_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Resp;
    let usage = |message: String| Failure::usage(message, Some(command));
    if arguments.first().map(|verb| verb.as_encoded_bytes()) != Some(b"get") {
        return Err(usage(RESP_NEEDS_A_VERB.to_owned()));
    }
    if arguments.len() < 3 {
        return Err(usage(
            "eggdb resp get needs a file and a command, such as \"GET key\"".to_owned(),
        ));
    }
    if arguments.len() > 3 {
        return Err(too_many_arguments(&arguments[3..], Some(command)));
    }
    let text = arguments[2]
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| usage("the command is UTF-8".to_owned()))?;
    request.file = PathBuf::from(arguments[1]);
    request.resp = Some(text);
    Ok(request)
}

fn search_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Search;
    let usage = |message: String| Failure::usage(message, Some(command));
    if arguments.first().map(|verb| verb.as_encoded_bytes()) != Some(b"get") {
        return Err(usage(SEARCH_NEEDS_A_VERB.to_owned()));
    }
    if arguments.len() < 3 {
        return Err(usage(
            "eggdb search get needs a file and an index".to_owned(),
        ));
    }
    if arguments.len() > 4 {
        return Err(too_many_arguments(&arguments[4..], Some(command)));
    }
    let text = |argument: &OsStr| {
        argument
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| usage("the index and the body are UTF-8".to_owned()))
    };
    let index = text(arguments[2])?;
    let body = arguments.get(3).copied().map(&text).transpose()?;
    request.file = PathBuf::from(arguments[1]);
    request.search = Some((index, body));
    Ok(request)
}

fn document_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Document;
    let usage = |message: String| Failure::usage(message, Some(command));
    if arguments.first().map(|verb| verb.as_encoded_bytes()) != Some(b"get") {
        return Err(usage(DOCUMENT_NEEDS_A_VERB.to_owned()));
    }
    if arguments.len() < 3 {
        return Err(usage(
            "eggdb document get needs a file and a namespace, database.collection".to_owned(),
        ));
    }
    if arguments.len() > 4 {
        return Err(too_many_arguments(&arguments[4..], Some(command)));
    }
    let text = |argument: &OsStr| {
        argument
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| usage("the namespace and the query are UTF-8".to_owned()))
    };
    let namespace = text(arguments[2])?;
    let query = arguments.get(3).copied().map(&text).transpose()?;
    request.file = PathBuf::from(arguments[1]);
    request.document = Some((namespace, query));
    Ok(request)
}

fn graph_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Graph;
    let usage = |message: String| Failure::usage(message, Some(command));
    let verb = match arguments.first().map(|verb| verb.as_encoded_bytes()) {
        Some(b"get") => GraphVerb::Get,
        Some(b"run") => GraphVerb::Run,
        _ => return Err(usage(GRAPH_NEEDS_A_VERB.to_owned())),
    };
    if arguments.len() < 3 {
        return Err(usage(
            "eggdb graph needs a file and a Cypher query".to_owned(),
        ));
    }
    if arguments.len() > 3 {
        return Err(too_many_arguments(&arguments[3..], Some(command)));
    }
    let cypher = arguments[2]
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| usage("the Cypher text is UTF-8".to_owned()))?;
    request.file = PathBuf::from(arguments[1]);
    request.graph = Some((verb, cypher));
    Ok(request)
}

fn rdf_request(mut request: Request, arguments: &[&OsStr]) -> Result<Request, Failure> {
    let command = CommandName::Rdf;
    let usage = |message: String| Failure::usage(message, Some(command));
    let verb = match arguments.first().map(|verb| verb.as_encoded_bytes()) {
        Some(b"get") => RdfVerb::Get,
        Some(b"run") => RdfVerb::Run,
        _ => return Err(usage(RDF_NEEDS_A_VERB.to_owned())),
    };
    if arguments.len() < 3 {
        return Err(usage(
            "eggdb rdf needs a file and a SPARQL query or update".to_owned(),
        ));
    }
    if arguments.len() > 3 {
        return Err(too_many_arguments(&arguments[3..], Some(command)));
    }
    let sparql = arguments[2]
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| usage("the SPARQL text is UTF-8".to_owned()))?;
    request.file = PathBuf::from(arguments[1]);
    request.rdf = Some((verb, sparql));
    Ok(request)
}

fn memory_request(
    mut request: Request,
    tokens: &Tokens<'_>,
    arguments: &[&OsStr],
) -> Result<Request, Failure> {
    let command = CommandName::Memory;
    let usage = |message: String| Failure::usage(message, Some(command));
    let verb = match arguments.first().map(|verb| verb.as_encoded_bytes()) {
        Some(b"add") => MemoryVerb::Add,
        Some(b"get") => MemoryVerb::Get,
        Some(b"delete") => MemoryVerb::Delete,
        _ => return Err(usage(MEMORY_NEEDS_A_VERB.to_owned())),
    };
    if arguments.len() < 4 {
        return Err(usage(
            "eggdb memory needs a file, an agent and a text".to_owned(),
        ));
    }
    if arguments.len() > 4 {
        return Err(too_many_arguments(&arguments[4..], Some(command)));
    }
    if verb == MemoryVerb::Get {
        request.scan.limit = given_limit(tokens)
            .map(|(spelled, value)| parse_page_limit(spelled, value))
            .transpose()
            .map_err(usage)?;
    }
    let text = |at: usize| -> Result<String, Failure> {
        arguments[at]
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| usage("the agent and the text are UTF-8".to_owned()))
    };
    request.file = PathBuf::from(arguments[1]);
    request.memory = Some((verb, text(2)?, text(3)?));
    Ok(request)
}
const COLLECTION_NEEDS_A_VERB: &str = "collection needs list, add, delete or move";
pub(crate) const MOST_SAMPLE_ROWS: u64 = 1_000;

const MOST_COLLECTION_NAME_BYTES: usize = 128;

pub(crate) fn is_collection_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MOST_COLLECTION_NAME_BYTES
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub(crate) fn bad_collection_name(option: Option<&str>, shown_name: &str) -> String {
    match option {
        Some(option) => format!(
            "{option} needs a name of 1 to {MOST_COLLECTION_NAME_BYTES} bytes with no spaces or control characters, not '{shown_name}'"
        ),
        None => format!(
            "a collection name is 1 to {MOST_COLLECTION_NAME_BYTES} bytes with no spaces or control characters, not '{shown_name}'"
        ),
    }
}

fn parse_collection_name(option: Option<&str>, value: &OsStr) -> Result<String, String> {
    match value.to_str() {
        Some(name) if is_collection_name(name) => Ok(name.to_owned()),
        _ => Err(bad_collection_name(option, &shown(value))),
    }
}

fn check_csv_options(request: &Request) -> Result<(), String> {
    let csv = &request.csv;
    if csv.with_statistics
        && !csv.whole_dump
        && csv.sql_dump != Some(eggdb_sql::Dialect::PostgreSql)
    {
        return Err("--with-statistics goes with --sql postgresql or --dump".to_owned());
    }
    if csv.whole_dump {
        if csv.sql_dump.is_some()
            || csv.parquet.is_some()
            || csv.arrow.is_some()
            || csv.ndjson.is_some()
            || csv.xlsx.is_some()
            || csv.avro.is_some()
            || csv.table.is_some()
            || request.collection.is_some()
        {
            return Err(
                "--dump writes the whole database; it goes without --sql, the file options, --table or -C"
                    .to_owned(),
            );
        }
        return Ok(());
    }
    if csv.sql_dump.is_some() {
        if csv.parquet.is_some() || csv.table.is_some() {
            return Err(
                "--sql writes every table; it does not go with --parquet or --table".to_owned(),
            );
        }
        return Ok(());
    }
    if csv.avro.is_some() {
        if csv.copybook.is_some()
            || csv.ebcdic.is_some()
            || csv.dbf.is_some()
            || csv.xlsx.is_some()
            || csv.ndjson.is_some()
            || csv.parquet.is_some()
            || csv.arrow.is_some()
            || csv.source.is_some()
            || request.export_file.is_some()
        {
            return Err(
                "--avro <file> goes without the other file options or a second argument".to_owned(),
            );
        }
        if csv.table.is_none() {
            return Err("--avro needs --table <name>, the table to load or write".to_owned());
        }
        return Ok(());
    }
    if csv.copybook.is_some() || csv.ebcdic.is_some() {
        if csv.copybook.is_none() || csv.ebcdic.is_none() {
            return Err("--copybook <file> and --ebcdic <file> go together: the record layout and the records".to_owned());
        }
        if csv.dbf.is_some()
            || csv.xlsx.is_some()
            || csv.ndjson.is_some()
            || csv.parquet.is_some()
            || csv.source.is_some()
            || request.export_file.is_some()
        {
            return Err("--copybook and --ebcdic go without --dbf, --xlsx, --ndjson, --parquet, --csv or a second argument".to_owned());
        }
        if csv.table.is_none() {
            return Err("--ebcdic needs --table <name>, the table to load".to_owned());
        }
        return Ok(());
    }
    if csv.dbf.is_some() {
        if csv.xlsx.is_some()
            || csv.ndjson.is_some()
            || csv.parquet.is_some()
            || csv.source.is_some()
            || request.export_file.is_some()
        {
            return Err(
                "--dbf <file> goes without --xlsx, --ndjson, --parquet, --csv or a second argument"
                    .to_owned(),
            );
        }
        if csv.table.is_none() {
            return Err("--dbf needs --table <name>, the table to load".to_owned());
        }
        return Ok(());
    }
    if csv.xlsx.is_some() {
        if csv.ndjson.is_some()
            || csv.parquet.is_some()
            || csv.arrow.is_some()
            || csv.source.is_some()
            || request.export_file.is_some()
        {
            return Err("--xlsx <file> goes without --ndjson, --parquet, --arrow, --csv or a second argument".to_owned());
        }
        if csv.table.is_none() {
            return Err("--xlsx needs --table <name>, the table to load or write".to_owned());
        }
        return Ok(());
    }
    if csv.ndjson.is_some() {
        if csv.parquet.is_some()
            || csv.arrow.is_some()
            || csv.source.is_some()
            || request.export_file.is_some()
        {
            return Err(
                "--ndjson <file> goes without --parquet, --arrow, --csv or a second argument"
                    .to_owned(),
            );
        }
        if csv.table.is_none() {
            return Err("--ndjson needs --table <name>, the table to load or write".to_owned());
        }
        return Ok(());
    }
    if csv.arrow.is_some() {
        if csv.parquet.is_some() || csv.source.is_some() || request.export_file.is_some() {
            return Err("--arrow <file> reads or writes the table alone: give it without --parquet, --csv or a second argument".to_owned());
        }
        if csv.table.is_none() {
            return Err("--arrow needs --table <name>, the table to load or write".to_owned());
        }
        return Ok(());
    }
    if csv.parquet.is_some() {
        if csv.source.is_some() {
            return Err("give --csv or --parquet, not both".to_owned());
        }
        if request.export_file.is_some() {
            return Err(
                "give the Parquet file with --parquet <file>, not as a second argument".to_owned(),
            );
        }
        if csv.table.is_none() {
            return Err("--parquet needs --table <name>, the table to load or write".to_owned());
        }
        return Ok(());
    }
    if csv.source.is_none() {
        let given = [
            (csv.table.is_some(), "--table"),
            (csv.header, "--header"),
            (csv.delimiter.is_some(), "--delimiter"),
            (csv.null.is_some(), "--null"),
            (csv.row_terminator.is_some(), "--row-terminator"),
            (csv.keep_nulls, "--keep-nulls"),
            (csv.unicode, "--unicode"),
            (csv.native, "--native"),
            (csv.format_file.is_some(), "--format-file"),
        ];
        if let Some((_, option)) = given.iter().find(|(given, _)| *given) {
            return Err(format!("{option} goes with --csv <file>"));
        }
        if request.command == CommandName::Import
            && request.dialect != eggdb_sql::Dialect::PostgreSql
        {
            return Err("--dialect goes with --csv <file>".to_owned());
        }
        return Ok(());
    }
    if request.export_file.is_some() {
        return Err("give the CSV with --csv <file>, not as a second argument".to_owned());
    }
    if request.collection.is_some() {
        return Err(
            "--collection is for eggdb-jsonl imports; --csv loads rows into a SQL table".to_owned(),
        );
    }
    if csv.table.is_none() {
        return Err("--csv needs --table <name>, the table to load the rows into".to_owned());
    }
    if request.create {
        return Err(
            "--csv loads into a table that exists; a new file has none, so create it first with eggdb sql --create"
                .to_owned(),
        );
    }
    let bcp = request.dialect == eggdb_sql::Dialect::SqlServer;
    if bcp && csv.null.is_some() {
        return Err(
            "--null is not for --dialect sqlserver: bcp character files mark NULL with an empty field"
                .to_owned(),
        );
    }
    if !bcp && (csv.row_terminator.is_some() || csv.keep_nulls) {
        return Err(
            "--row-terminator and --keep-nulls are for bcp character files, with --dialect sqlserver"
                .to_owned(),
        );
    }
    let layouts = [csv.unicode, csv.native, csv.format_file.is_some()];
    if !bcp && layouts.contains(&true) {
        return Err(
            "--unicode, --native and --format-file are for bcp data files, with --dialect sqlserver"
                .to_owned(),
        );
    }
    if layouts.iter().filter(|given| **given).count() > 1 {
        return Err(
            "give one of --unicode (bcp -w), --native (bcp -n) or --format-file (bcp -f)"
                .to_owned(),
        );
    }
    if (csv.native || csv.format_file.is_some())
        && (csv.delimiter.is_some() || csv.row_terminator.is_some())
    {
        return Err(
            "--delimiter and --row-terminator are for character files; a native file has none, and a format file names its own"
                .to_owned(),
        );
    }
    if request.on_conflict != ConflictPolicy::Error || request.page_size.is_some() {
        return Err(
            "--on-conflict and --page-size are for eggdb-jsonl imports, not --csv".to_owned(),
        );
    }
    Ok(())
}

const RESTORE_DIALECTS: [(&str, eggdb_sql::Dialect); 7] = [
    ("postgresql", eggdb_sql::Dialect::PostgreSql),
    ("sqlserver", eggdb_sql::Dialect::SqlServer),
    ("mssql", eggdb_sql::Dialect::SqlServer),
    ("tsql", eggdb_sql::Dialect::SqlServer),
    ("oracle", eggdb_sql::Dialect::Oracle),
    ("mysql", eggdb_sql::Dialect::MySql),
    ("mariadb", eggdb_sql::Dialect::MySql),
];

fn check_restore_dialect(value: &OsStr) -> Result<eggdb_sql::Dialect, String> {
    let name = value.to_str().unwrap_or_default();
    if let Some((_, dialect)) = RESTORE_DIALECTS.iter().find(|(known, _)| *known == name) {
        return Ok(*dialect);
    }
    Err(format!(
        "--dialect must be postgresql, sqlserver, oracle or mysql, not '{}'",
        shown(value)
    ))
}

fn check_import_dialect(value: &OsStr) -> Result<eggdb_sql::Dialect, String> {
    match value.to_str().unwrap_or_default() {
        "postgresql" => Ok(eggdb_sql::Dialect::PostgreSql),
        "oracle" => Ok(eggdb_sql::Dialect::Oracle),
        "sqlserver" | "mssql" | "tsql" => Ok(eggdb_sql::Dialect::SqlServer),
        _ => Err(format!(
            "--dialect for import --csv must be postgresql, oracle or sqlserver, not '{}'",
            shown(value)
        )),
    }
}

const MAX_DEFINE_VALUE_BYTES: usize = 240;

const DEFINE_NEEDS_ORACLE: &str =
    "--define sets SQL*Plus substitution variables, so it goes with --dialect oracle";

fn parse_define(spelled: &str, value: &OsStr) -> Result<(String, String), String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("{spelled} must be UTF-8 text"))?;
    let Some((name, definition)) = text.split_once('=') else {
        return Err(format!(
            "{spelled} takes name=value, such as {spelled} pass=secret"
        ));
    };
    let name = name.trim();
    if name.is_empty()
        || !name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '$' | '#')
        })
    {
        return Err(format!(
            "{spelled} needs a variable name of letters, digits, _, $ and #, not '{name}'"
        ));
    }
    if definition.len() > MAX_DEFINE_VALUE_BYTES {
        return Err(format!(
            "the value of {spelled} {name} is longer than {MAX_DEFINE_VALUE_BYTES} bytes, SQL*Plus's DEFINE limit"
        ));
    }
    Ok((name.to_owned(), definition.to_owned()))
}

fn export_file(argument: &OsStr) -> ExportFile {
    if argument.as_encoded_bytes() == b"-" {
        ExportFile::Standard
    } else {
        ExportFile::Path(PathBuf::from(argument))
    }
}

fn missing_arguments(command: CommandName, given: usize) -> String {
    let needs = match (command, given) {
        (CommandName::Put, 0) => "a file and a key, and a value or stdin",
        (CommandName::Put, _) => "a key, and a value or stdin",
        (
            CommandName::Get
            | CommandName::Del
            | CommandName::Ttl
            | CommandName::Persist
            | CommandName::Incr
            | CommandName::Decr,
            0,
        ) => "a file and a key",
        (
            CommandName::Get
            | CommandName::Del
            | CommandName::Ttl
            | CommandName::Persist
            | CommandName::Incr
            | CommandName::Decr,
            _,
        ) => "a key",
        (CommandName::Follow, 0) => "a file and the source, such as postgres://user@host/database",
        (CommandName::Follow, _) => "the source, such as postgres://user@host/database",
        (CommandName::Backup, 0) => "a file and the path of the copy",
        (CommandName::Backup, _) => "the path of the copy",
        (CommandName::Expire, 0) => "a file, a key and a time such as 30s",
        (CommandName::Expire, 1) => "a key and a time such as 30s",
        (CommandName::Expire, _) => "a time such as 30s, 5m, 1h30m, 7d or 1500ms",
        (CommandName::Cas, 0) => {
            "a file, a key, the value expected (or --if-absent) and the new value (or --delete)"
        }
        (CommandName::Cas, 1) => {
            "a key, the value expected (or --if-absent) and the new value (or --delete)"
        }
        (CommandName::Cas, _) => {
            "the value expected (or --if-absent) and the new value (or --delete)"
        }
        _ => "a file",
    };
    format!("eggdb {} needs {needs}", command.name())
}

fn too_many_arguments(extra: &[&OsStr], command: Option<CommandName>) -> Failure {
    let shown = extra
        .iter()
        .map(|argument| format!("'{}'", shown(argument)))
        .collect::<Vec<_>>()
        .join(" ");
    let what = command.map_or("eggdb".to_owned(), |command| {
        format!("eggdb {}", command.name())
    });
    Failure::usage(format!("too many arguments for {what}: {shown}"), command)
}

fn shown(argument: &OsStr) -> String {
    render::text(argument.as_encoded_bytes())
}

fn unknown_command(name: &[u8]) -> Failure {
    Failure::usage(
        format!(
            "unknown command '{}'. Commands: create, put, get, del, scan, ttl, expire, persist, incr, decr, cas, check, stats, backup, compact, ui, gui, export, import, sql, explain, table, row, serve, shell, restore, mcp, audit, collection, help, version.",
            render::text(name)
        ),
        None,
    )
}

fn unknown_option(spelled: &str, command: CommandName) -> Failure {
    let negative_step = spelled
        .strip_prefix('-')
        .is_some_and(|digits| parse_whole_number(digits.as_bytes()).is_some());
    let hint = match command {
        CommandName::Incr if negative_step => "; to subtract, use eggdb decr",
        CommandName::Decr if negative_step => "; to add, use eggdb incr",
        _ => "",
    };
    Failure::usage(
        format!(
            "unknown option '{spelled}' for eggdb {}{hint}",
            command.name()
        ),
        Some(command),
    )
}

fn parse_format(value: &OsStr) -> Result<Format, String> {
    match value.as_encoded_bytes() {
        b"text" => Ok(Format::Text),
        b"json" => Ok(Format::Json),
        b"hex" => Ok(Format::Hex),
        b"raw" => Ok(Format::Raw),
        _ => Err(format!(
            "--format must be text, json, hex or raw, not '{}'",
            shown(value)
        )),
    }
}

fn parse_listen(option: &str, value: &OsStr, port: u16) -> Result<SocketAddr, String> {
    let refused = || {
        format!(
            "{option} needs an address and port such as 127.0.0.1:{port}, [::1]:{port} or {}, not '{}'",
            port + 1,
            shown(value)
        )
    };
    let text = value.to_str().ok_or_else(refused)?;
    if let Ok(port) = text.parse::<u16>() {
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    if let Some(port) = text.strip_prefix("localhost:") {
        let port = port.parse::<u16>().map_err(|_| refused())?;
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    text.parse::<SocketAddr>().map_err(|_| refused())
}

fn parse_name(option: &str, value: &OsStr) -> Result<String, String> {
    match value.to_str() {
        Some(name) if !name.is_empty() && !name.chars().any(char::is_control) => {
            Ok(name.to_owned())
        }
        _ => Err(format!(
            "{option} needs a name without control characters, not '{}'",
            shown(value)
        )),
    }
}

fn parse_on_conflict(value: &OsStr) -> Result<ConflictPolicy, String> {
    match value.as_encoded_bytes() {
        b"error" => Ok(ConflictPolicy::Error),
        b"overwrite" => Ok(ConflictPolicy::Overwrite),
        b"skip" => Ok(ConflictPolicy::Skip),
        _ => Err(format!(
            "--on-conflict must be error, overwrite or skip, not '{}'",
            shown(value)
        )),
    }
}

fn parse_color(value: &OsStr) -> Result<ColorChoice, String> {
    match value.as_encoded_bytes() {
        b"auto" => Ok(ColorChoice::Auto),
        b"always" => Ok(ColorChoice::Always),
        b"never" => Ok(ColorChoice::Never),
        _ => Err(format!(
            "--color must be auto, always or never, not '{}'",
            shown(value)
        )),
    }
}

fn parse_size(option: &str, value: &OsStr) -> Result<usize, String> {
    let refused = || {
        format!(
            "{option} needs a size such as 4096, 64k, 16m or 1g, not '{}'",
            shown(value)
        )
    };
    let bytes = value.as_encoded_bytes();
    let (digits, shift) = match bytes.split_last() {
        Some((b'k' | b'K', digits)) => (digits, 10),
        Some((b'm' | b'M', digits)) => (digits, 20),
        Some((b'g' | b'G', digits)) => (digits, 30),
        _ => (bytes, 0),
    };
    let number = parse_whole_number(digits).ok_or_else(refused)?;
    let scaled = number.checked_mul(1 << shift).ok_or_else(refused)?;
    usize::try_from(scaled).map_err(|_| refused())
}

fn parse_compression(option: &str, value: &OsStr) -> Result<crate::ValueCompression, String> {
    match value.as_encoded_bytes() {
        b"lz4" => Ok(crate::ValueCompression::Lz4),
        b"zstd" => Ok(crate::ValueCompression::Zstd),
        b"off" => Ok(crate::ValueCompression::Off),
        _ => Err(format!(
            "{option} must be lz4, zstd or off, not '{}'",
            shown(value)
        )),
    }
}

fn parse_page_size(option: &str, value: &OsStr) -> Result<usize, String> {
    let bytes = parse_size(option, value)?;
    if bytes.is_power_of_two() && (SMALLEST_PAGE_SIZE..=LARGEST_PAGE_SIZE).contains(&bytes) {
        return Ok(bytes);
    }
    Err(format!(
        "{option} must be a power of two from 4096 to 65536, not '{}'",
        shown(value)
    ))
}

fn parse_limit(option: &str, value: &OsStr) -> Result<u64, String> {
    parse_whole_number(value.as_encoded_bytes())
        .ok_or_else(|| format!("{option} needs a whole number, not '{}'", shown(value)))
}

const MOST_KEY_PREFIXES: usize = 256;

fn add_key_prefixes(listed: &mut Vec<Vec<u8>>, spelled: &str, value: &OsStr) -> Result<(), String> {
    let text = value.to_str().ok_or_else(|| {
        format!("{spelled} takes UTF-8 text: key prefixes as text, or 0x.. for hex")
    })?;
    for part in text.split(',') {
        let prefix = match part.strip_prefix("0x") {
            Some(hex) => hex_bytes(hex).ok_or_else(|| {
                format!("{spelled}: '{part}' is not hexadecimal: give pairs of digits after 0x")
            })?,
            None => part.as_bytes().to_vec(),
        };
        if prefix.is_empty() {
            return Err(format!(
                "{spelled} takes non-empty key prefixes, comma-separated, such as session:,cart:"
            ));
        }
        if !listed.contains(&prefix) {
            listed.push(prefix);
        }
    }
    if listed.len() > MOST_KEY_PREFIXES {
        return Err(format!(
            "{spelled} takes at most {MOST_KEY_PREFIXES} key prefixes"
        ));
    }
    Ok(())
}

fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|at| {
            hex.get(at..at + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
        })
        .collect()
}

fn add_table_names(listed: &mut Vec<String>, spelled: &str, value: &OsStr) -> Result<(), String> {
    for name in parse_table_names(spelled, value)? {
        if listed.contains(&name) {
            continue;
        }
        if listed
            .iter()
            .any(|given| table_part(given) == table_part(&name))
        {
            return Err(format!(
                "{spelled} names '{}' twice with different columns: give it once, with every column it needs, such as {}(a,b)",
                table_part(&name),
                table_part(&name)
            ));
        }
        listed.push(name);
    }
    Ok(())
}

fn parse_table_names(spelled: &str, value: &OsStr) -> Result<Vec<String>, String> {
    let text = value
        .to_str()
        .ok_or_else(|| format!("{spelled} must be UTF-8 text"))?;
    if text.trim().is_empty() {
        return Err(format!(
            "{spelled} needs at least one name, such as {spelled} users,orders"
        ));
    }
    let mut names = Vec::new();
    for entry in split_table_entries(spelled, text)? {
        let entry = entry.trim();
        if entry.is_empty() {
            return Err(format!("{spelled} has an empty name in '{text}'"));
        }
        let (name, columns) = match entry.split_once('(') {
            Some((name, rest)) => {
                let inside = rest.strip_suffix(')').ok_or_else(|| {
                    format!("{spelled} takes columns as name(a,b), not '{entry}'")
                })?;
                (
                    name.trim(),
                    Some(parse_column_list(spelled, entry, inside)?),
                )
            }
            None if entry.contains(')') => {
                return Err(format!(
                    "{spelled} takes columns as name(a,b), not '{entry}'"
                ));
            }
            None => (entry, None),
        };
        let parts: Vec<&str> = name.split('.').collect();
        if parts.len() > 2 || parts.iter().any(|part| part.is_empty()) {
            return Err(format!("{spelled} takes name or schema.name, not '{name}'"));
        }
        names.push(match columns {
            Some(columns) => format!("{name}({})", columns.join(",")),
            None => name.to_owned(),
        });
    }
    Ok(names)
}

fn split_table_entries<'t>(spelled: &str, text: &'t str) -> Result<Vec<&'t str>, String> {
    let mut entries = Vec::new();
    let mut start = 0;
    let mut open = false;
    for (at, character) in text.char_indices() {
        match character {
            '(' if open => {
                return Err(format!(
                    "{spelled} takes columns as name(a,b), not '{text}'"
                ));
            }
            '(' => open = true,
            ')' if !open => {
                return Err(format!(
                    "{spelled} takes columns as name(a,b), not '{text}'"
                ));
            }
            ')' => open = false,
            ',' if !open => {
                entries.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    if open {
        return Err(format!(
            "{spelled} has a column list with no ')' in '{text}'"
        ));
    }
    entries.push(&text[start..]);
    Ok(entries)
}

fn parse_column_list(spelled: &str, entry: &str, inside: &str) -> Result<Vec<String>, String> {
    let mut columns: Vec<String> = Vec::new();
    for column in inside.split(',').map(str::trim) {
        if column.is_empty() {
            return Err(format!("{spelled} has an empty column name in '{entry}'"));
        }
        if !columns.iter().any(|kept| kept == column) {
            columns.push(column.to_owned());
        }
    }
    Ok(columns)
}

fn table_part(entry: &str) -> &str {
    entry.split_once('(').map_or(entry, |(name, _)| name)
}

fn parse_whole_number(digits: &[u8]) -> Option<u64> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    digits.iter().try_fold(0u64, |number, digit| {
        number.checked_mul(10)?.checked_add(u64::from(digit - b'0'))
    })
}

fn parse_release(text: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(text).ok()?;
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    match parts.next() {
        None => Some((major, minor)),
        Some(patch) if patch.parse::<u32>().is_ok() && parts.next().is_none() => {
            Some((major, minor))
        }
        Some(_) => None,
    }
}
#[cfg(test)]
mod tests {
    use super::{
        ByteArgument, ColorChoice, CommandName, CsvOptions, ExportFile, Format, Invocation,
        Request, ScanOptions, parse,
    };
    use crate::cli::failure::Failure;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn parse_words(words: &str) -> Result<Invocation, Failure> {
        let args: Vec<OsString> = words.split_whitespace().map(OsString::from).collect();
        parse(&args)
    }

    fn request(words: &str) -> Request {
        match parse_words(words) {
            Ok(Invocation::Run(request)) => *request,
            other => panic!("{words}: {other:?}"),
        }
    }

    fn usage_message(words: &str) -> String {
        match parse_words(words) {
            Err(Failure::Usage { message, .. }) => message,
            other => panic!("{words}: {other:?}"),
        }
    }

    fn bytes(text: &str) -> Option<ByteArgument> {
        Some(ByteArgument::Bytes(text.as_bytes().to_vec()))
    }

    #[test]
    fn mcp_takes_repeated_table_lists_and_a_call_gap() {
        let limited = request(
            "mcp app.db --tables users,orders --tables archive.orders,users --call-gap 250",
        );
        assert_eq!(limited.command, CommandName::Mcp);
        assert_eq!(limited.tables, vec!["users", "orders", "archive.orders"]);
        assert_eq!(limited.call_gap_ms, Some(250));
        assert!(!limited.allow_write);
        let writing = request("mcp app.db --allow-write --tables users,orders");
        assert!(writing.allow_write);
        assert_eq!(writing.tables, vec!["users", "orders"]);
        let plain = request("mcp app.db");
        assert!(plain.tables.is_empty());
        assert_eq!(plain.call_gap_ms, None);
        assert_eq!(request("mcp app.db --call-gap 0").call_gap_ms, Some(0));
        assert_eq!(
            request("mcp app.db --call-gap 10000").call_gap_ms,
            Some(10_000)
        );
    }

    #[test]
    fn mcp_refuses_malformed_names_and_gaps() {
        assert_eq!(
            usage_message("mcp app.db --tables users,,orders"),
            "--tables has an empty name in 'users,,orders'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables a.b.c"),
            "--tables takes name or schema.name, not 'a.b.c'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables .orders"),
            "--tables takes name or schema.name, not '.orders'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables ,"),
            "--tables has an empty name in ','"
        );
        assert_eq!(
            usage_message("mcp app.db --call-gap 20s"),
            "--call-gap must be a whole number of milliseconds from 0 to 10000, not '20s'"
        );
        assert_eq!(
            usage_message("mcp app.db --call-gap 10001"),
            "--call-gap must be a whole number of milliseconds from 0 to 10000, not '10001'"
        );
        assert!(usage_message("get app.db k --tables users").contains("--tables"));
    }

    #[test]
    fn mcp_tables_take_column_lists() {
        let limited =
            request("mcp app.db --tables orders(id,total),customers --tables orders(id,total)");
        assert_eq!(limited.tables, vec!["orders(id,total)", "customers"]);
        let spaced = request("mcp app.db --tables archive.orders(id,id,total)");
        assert_eq!(spaced.tables, vec!["archive.orders(id,total)"]);
        assert_eq!(
            usage_message("mcp app.db --tables orders(id --tables x"),
            "--tables has a column list with no ')' in 'orders(id'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables orders(id,)"),
            "--tables has an empty column name in 'orders(id,)'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables orders(id)x"),
            "--tables takes columns as name(a,b), not 'orders(id)x'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables orders((id))"),
            "--tables takes columns as name(a,b), not 'orders((id))'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables id)"),
            "--tables takes columns as name(a,b), not 'id)'"
        );
        assert_eq!(
            usage_message("mcp app.db --tables orders(id) --tables orders"),
            "--tables names 'orders' twice with different columns: give it once, with every column it needs, such as orders(a,b)"
        );
    }

    #[test]
    fn import_csv_takes_a_table_and_the_csv_options() {
        let csv =
            request("import app.db --csv data.csv --table users --header --delimiter ; --null NA");
        assert_eq!(
            csv.csv,
            CsvOptions {
                source: Some(ExportFile::Path(PathBuf::from("data.csv"))),
                table: Some("users".into()),
                header: true,
                delimiter: Some(";".into()),
                null: Some("NA".into()),
                row_terminator: None,
                keep_nulls: false,
                unicode: false,
                native: false,
                format_file: None,
                parquet: None,
                arrow: None,
                sql_dump: None,
                ..CsvOptions::default()
            }
        );
        let bcp = request(
            "import --dialect sqlserver app.db --csv items.dat --table dbo.items --delimiter , --row-terminator \\r\\n --keep-nulls",
        );
        assert_eq!(bcp.dialect, eggdb_sql::Dialect::SqlServer);
        assert_eq!(bcp.csv.row_terminator.as_deref(), Some("\\r\\n"));
        assert!(bcp.csv.keep_nulls);
        assert!(
            usage_message("import --dialect sqlserver app.db --csv d.dat --table t --null NA")
                .contains("--null")
        );
        assert!(
            usage_message("import app.db --csv d.csv --table t --keep-nulls")
                .contains("--dialect sqlserver")
        );
        let native =
            request("import --dialect sqlserver app.db --csv items.bcp --table t --native");
        assert!(native.csv.native && !native.csv.unicode);
        let formatted = request(
            "import --dialect sqlserver app.db --csv items.bcp --table t --format-file items.fmt",
        );
        assert_eq!(formatted.csv.format_file, Some(PathBuf::from("items.fmt")));
        assert!(
            request(
                "import --dialect sqlserver app.db --csv w.dat --table t --unicode --delimiter ,"
            )
            .csv
            .unicode
        );
        for (line, mentions) in [
            (
                "import app.db --csv d.csv --table t --unicode",
                "--dialect sqlserver",
            ),
            (
                "import --dialect sqlserver app.db --csv d --table t --native --unicode",
                "one of",
            ),
            (
                "import --dialect sqlserver app.db --csv d --table t --native --delimiter ,",
                "--delimiter",
            ),
            ("import --dialect sqlserver app.db --native", "--csv"),
        ] {
            assert!(usage_message(line).contains(mentions), "{line}");
        }
        assert_eq!(
            request("import app.db --csv - --table t").csv.source,
            Some(ExportFile::Standard)
        );
        assert_eq!(
            usage_message("import app.db --csv data.csv"),
            "--csv needs --table <name>, the table to load the rows into"
        );
        assert_eq!(
            usage_message("import app.db --table t"),
            "--table goes with --csv <file>"
        );
        assert_eq!(
            usage_message("import app.db in.csv --csv data.csv --table t"),
            "give the CSV with --csv <file>, not as a second argument"
        );
        assert!(usage_message("import app.db --csv d.csv --table t --create").contains("--create"));
        assert!(usage_message("sql app.db --csv d.csv").contains("--csv"));
    }

    #[test]
    fn no_arguments_asks_for_the_main_help() {
        assert_eq!(parse(&[]), Ok(Invocation::Help(None)));
    }

    #[test]
    fn help_and_version_have_every_spelling() {
        for words in ["--help", "-h", "help"] {
            assert_eq!(parse_words(words), Ok(Invocation::Help(None)), "{words}");
        }
        for words in ["help scan", "scan --help", "scan app.db -h", "help delete"] {
            assert!(
                matches!(parse_words(words), Ok(Invocation::Help(Some(_)))),
                "{words}"
            );
        }
        for words in ["--version", "-V", "version", "get app.db k -V"] {
            assert_eq!(parse_words(words), Ok(Invocation::Version), "{words}");
        }
    }

    #[test]
    fn the_command_comes_first_and_options_go_anywhere_after_it() {
        let parsed = request("scan --prefix user: app.db -r -n 1 -k --format=json --color never");
        assert_eq!(parsed.command, CommandName::Scan);
        assert_eq!(parsed.file, PathBuf::from("app.db"));
        assert_eq!(parsed.format, Some(Format::Json));
        assert_eq!(parsed.color, ColorChoice::Never);
        assert_eq!(
            parsed.scan,
            ScanOptions {
                prefix: bytes("user:"),
                reverse: true,
                limit: Some(1),
                keys_only: true,
                ..ScanOptions::default()
            }
        );
    }

    #[test]
    fn put_takes_an_optional_value_and_delete_is_del() {
        let put = request("put app.db user:1 Ada --create");
        assert_eq!(
            (put.key, put.value, put.create),
            (bytes("user:1"), bytes("Ada"), true)
        );
        assert_eq!(request("put app.db photo").value, None);
        assert_eq!(request("delete app.db k").command, CommandName::Del);
    }

    #[test]
    fn a_memory_limit_is_a_size_of_at_least_sixteen_megabytes() {
        assert_eq!(
            request("serve app.db --memory-limit 256m")
                .serve
                .memory_limit,
            Some(256 << 20)
        );
        assert_eq!(request("serve app.db").serve.memory_limit, None);
        assert_eq!(
            usage_message("serve app.db --memory-limit 8m"),
            "--memory-limit needs at least 16m, enough for the page cache, the catalog and one connection, not '8m'"
        );
        assert_eq!(
            usage_message("get app.db k --memory-limit 64m"),
            "unknown option '--memory-limit' for eggdb get"
        );
    }

    #[test]
    fn a_double_dash_ends_options() {
        let parsed = request("put app.db -- -k --v");
        assert_eq!((parsed.key, parsed.value), (bytes("-k"), bytes("--v")));
        assert_eq!(request("get app.db -").key, bytes("-"));
    }

    #[test]
    fn option_values_may_start_with_a_dash() {
        assert_eq!(request("scan app.db --from -a").scan.from, bytes("-a"));
    }

    #[test]
    fn sizes_take_suffixes() {
        assert_eq!(request("get a k --cache 64m").cache_bytes, Some(64 << 20));
        assert_eq!(request("get a k --cache=4096").cache_bytes, Some(4096));
        assert_eq!(
            request("put a k v --busy-timeout 250").busy_timeout_ms,
            Some(250)
        );
        assert_eq!(request("get a k --busy-timeout=0").busy_timeout_ms, Some(0));
        assert_eq!(request("get a k").busy_timeout_ms, None);
        assert_eq!(
            usage_message("put a k v --busy-timeout soon"),
            "--busy-timeout must be a whole number of milliseconds from 0 to 3600000, not 'soon'"
        );
        assert_eq!(request("create a --page-size 16k").page_size, Some(16384));
        assert_eq!(
            usage_message("get a k --cache 12q"),
            "--cache needs a size such as 4096, 64k, 16m or 1g, not '12q'"
        );
        assert_eq!(
            usage_message("create a --page-size 5000"),
            "--page-size must be a power of two from 4096 to 65536, not '5000'"
        );
    }

    #[test]
    fn usage_errors_use_the_designed_wording() {
        assert_eq!(
            usage_message("frobnicate a"),
            "unknown command 'frobnicate'. Commands: create, put, get, del, scan, ttl, expire, persist, incr, decr, cas, check, stats, backup, compact, ui, gui, export, import, sql, explain, table, row, serve, shell, restore, mcp, audit, collection, help, version."
        );
        assert_eq!(
            usage_message("get a k --prefix x"),
            "unknown option '--prefix' for eggdb get"
        );
        assert_eq!(
            usage_message("scan a --bogus"),
            "unknown option '--bogus' for eggdb scan"
        );
        assert_eq!(
            usage_message("scan a -F yaml"),
            "--format must be text, json, hex or raw, not 'yaml'"
        );
        assert_eq!(
            usage_message("scan a -p x --to y"),
            "--prefix cannot be combined with --from or --to"
        );
        assert_eq!(usage_message("get a"), "eggdb get needs a key");
        assert_eq!(usage_message("check"), "eggdb check needs a file");
        assert_eq!(
            usage_message("get a k extra"),
            "too many arguments for eggdb get: 'extra'"
        );
        assert_eq!(usage_message("scan a -n"), "-n needs a value");
        assert_eq!(
            usage_message("scan a -n x"),
            "-n needs a whole number, not 'x'"
        );
        assert_eq!(
            usage_message("check a -F hex"),
            "--format hex is for get and scan; eggdb check prints text or json"
        );
        assert_eq!(
            usage_message("scan a --reverse=yes"),
            "unknown option '--reverse=...' for eggdb scan"
        );
    }

    #[test]
    fn help_for_an_unknown_command_is_the_unknown_command_error() {
        assert_eq!(
            usage_message("frob --help"),
            "unknown command 'frob'. Commands: create, put, get, del, scan, ttl, expire, persist, incr, decr, cas, check, stats, backup, compact, ui, gui, export, import, sql, explain, table, row, serve, shell, restore, mcp, audit, collection, help, version."
        );
        assert_eq!(
            parse_words("ui -h"),
            Ok(Invocation::Help(Some(CommandName::Ui)))
        );
        assert_eq!(parse_words("version --help"), Ok(Invocation::Help(None)));
    }

    #[test]
    fn control_characters_in_quoted_arguments_are_shown_as_hex() {
        assert_eq!(
            usage_message("fr\u{1b}[31mob"),
            "unknown command '0x66721b5b33316d6f62'. Commands: create, put, get, del, scan, ttl, expire, persist, incr, decr, cas, check, stats, backup, compact, ui, gui, export, import, sql, explain, table, row, serve, shell, restore, mcp, audit, collection, help, version."
        );
        assert_eq!(
            usage_message("scan a -F j\u{7}"),
            "--format must be text, json, hex or raw, not '0x6a07'"
        );
    }

    #[test]
    fn backup_takes_a_file_and_the_path_of_its_copy_and_compact_a_file() {
        let backup = request("backup app.db app.bak");
        assert_eq!(backup.command, CommandName::Backup);
        assert_eq!(backup.file, PathBuf::from("app.db"));
        assert_eq!(backup.copy, Some(PathBuf::from("app.bak")));
        let compact = request("compact app.db --format json");
        assert_eq!(compact.command, CommandName::Compact);
        assert_eq!(compact.file, PathBuf::from("app.db"));
        assert_eq!(compact.format, Some(Format::Json));
        assert_eq!(
            usage_message("backup app.db"),
            "eggdb backup needs the path of the copy"
        );
        assert_eq!(
            usage_message("backup app.db -"),
            "backup writes a file it can sync and verify, and stdout is not one. Give a path."
        );
        assert_eq!(
            usage_message("compact app.db extra"),
            "too many arguments for eggdb compact: 'extra'"
        );
        assert_eq!(
            usage_message("backup app.db app.bak -F hex"),
            "--format hex is for get and scan; eggdb backup prints text or json"
        );
    }

    #[test]
    fn collection_takes_a_verb_a_file_and_a_name() {
        use super::CollectionAction;
        let list = request("collection list app.db");
        assert_eq!(list.command, CommandName::Collection);
        assert_eq!(list.collection_action, Some(CollectionAction::List));
        assert_eq!(list.file, PathBuf::from("app.db"));
        assert_eq!(list.collection, None);
        let add = request("collection add app.db sessions --format json");
        assert_eq!(add.collection_action, Some(CollectionAction::Add));
        assert_eq!(add.collection.as_deref(), Some("sessions"));
        assert_eq!(add.format, Some(Format::Json));
        for verb in ["delete", "del"] {
            let deleted = request(&format!("collection {verb} app.db cache"));
            assert_eq!(deleted.collection_action, Some(CollectionAction::Delete));
        }
        assert_eq!(
            usage_message("collection"),
            "collection needs list, add, delete or move"
        );
        assert_eq!(
            usage_message("collection copy app.db a b"),
            "collection needs list, add, delete or move"
        );
        for verb in ["move", "rename"] {
            let moved = request(&format!("collection {verb} app.db cache sessions"));
            assert_eq!(moved.collection_action, Some(CollectionAction::Move));
            assert_eq!(moved.collection.as_deref(), Some("cache"));
            assert_eq!(moved.new_collection_name.as_deref(), Some("sessions"));
        }
        assert_eq!(
            usage_message("collection rename app.db a"),
            "eggdb collection move needs the collection's new name"
        );
        assert_eq!(
            usage_message("collection move app.db"),
            "eggdb collection move needs a collection name and its new name"
        );
        assert_eq!(
            usage_message("collection move"),
            "eggdb collection move needs a file, a collection name and its new name"
        );
        assert_eq!(
            usage_message("collection move app.db a b c"),
            "too many arguments for eggdb collection: 'c'"
        );
        let too_long = "x".repeat(129);
        assert!(
            usage_message(&format!("collection move app.db a {too_long}"))
                .starts_with("a collection name is 1 to 128 bytes")
        );
        assert_eq!(
            usage_message("collection list"),
            "eggdb collection list needs a file"
        );
        assert_eq!(
            usage_message("collection add"),
            "eggdb collection add needs a file and a collection name"
        );
        assert_eq!(
            usage_message("collection add app.db"),
            "eggdb collection add needs a collection name"
        );
        assert_eq!(
            usage_message("collection list app.db extra"),
            "too many arguments for eggdb collection: 'extra'"
        );
        assert!(usage_message("collection add app.db a -F hex").contains("--format hex"));
    }

    #[test]
    fn the_collection_option_goes_on_the_commands_that_read_or_write_keys() {
        for words in [
            "get app.db k -C users",
            "put app.db k v --collection users",
            "del app.db k -C users",
            "scan app.db -C users -p u:",
            "export app.db out.jsonl -C users",
            "import app.db in.jsonl --collection=users",
        ] {
            assert_eq!(
                request(words).collection.as_deref(),
                Some("users"),
                "{words}"
            );
        }
        for command in ["check", "stats", "create", "ui", "sql"] {
            assert_eq!(
                usage_message(&format!("{command} app.db -C users")),
                format!("unknown option '-C' for eggdb {command}")
            );
        }
        let long = "n".repeat(129);
        let bad = [String::from(""), long, String::from("tab\there")];
        for name in &bad {
            let args = [
                OsString::from("get"),
                OsString::from("app.db"),
                OsString::from("k"),
                OsString::from("-C"),
                OsString::from(name),
            ];
            match parse(&args) {
                Err(Failure::Usage { message, .. }) => {
                    assert!(message.starts_with("-C "), "{message}");
                }
                other => panic!("{name:?}: {other:?}"),
            }
        }
        assert!(
            usage_message("import app.db --csv d.csv --table t -C users").contains("--collection")
        );
    }

    #[test]
    fn table_takes_a_verb_a_file_and_a_table_and_explain_takes_a_statement() {
        use super::{SqlSource, TableAction};
        let list = request("table list app.db --schema sales --json");
        assert_eq!(list.command, CommandName::Table);
        assert_eq!(list.table_action, Some(TableAction::List));
        assert_eq!(list.schema.as_deref(), Some("sales"));
        assert_eq!(list.format, Some(Format::Json));
        let sample = request("table sample app.db users -n 50");
        assert_eq!(sample.table_action, Some(TableAction::Sample));
        assert_eq!(sample.table, Some(OsString::from("users")));
        assert_eq!(sample.scan.limit, Some(50));
        assert_eq!(
            request("table show app.db sales.totals").file,
            PathBuf::from("app.db")
        );
        assert_eq!(usage_message("table"), "table needs list, show or sample");
        assert_eq!(
            usage_message("table frob app.db"),
            "table needs list, show or sample"
        );
        assert_eq!(usage_message("table list"), "eggdb table list needs a file");
        assert_eq!(
            usage_message("table show"),
            "eggdb table show needs a file and a table name"
        );
        assert_eq!(
            usage_message("table sample app.db"),
            "eggdb table sample needs a table name"
        );
        assert_eq!(request("table list app.db -n 5").scan.limit, Some(5));
        assert_eq!(
            request("table list app.db --limit 5000").scan.limit,
            Some(5000)
        );
        assert_eq!(
            usage_message("table show app.db users -n 5"),
            "unknown option '-n' for eggdb table show"
        );
        assert_eq!(
            usage_message("table sample app.db users --after t1.811c9dc5"),
            "unknown option '--after' for eggdb table sample"
        );
        assert_eq!(
            request("table list app.db --after t1.811c9dc5")
                .after
                .as_deref(),
            Some("t1.811c9dc5")
        );
        assert_eq!(
            usage_message("table show app.db users --schema x"),
            "unknown option '--schema' for eggdb table show"
        );
        assert_eq!(
            usage_message("table sample app.db users --limit 5000"),
            "--limit needs a whole number from 1 to 1000, not '5000'; for more rows use eggdb sql"
        );
        assert_eq!(
            usage_message("table sample app.db users -n 0"),
            "-n needs a whole number from 1 to 1000, not '0'; for more rows use eggdb sql"
        );
        let explain = request("explain app.db --dialect sqlite -c select");
        assert_eq!(explain.command, CommandName::Explain);
        assert_eq!(explain.dialect, eggdb_sql::Dialect::Sqlite);
        assert_eq!(explain.sql, Some(SqlSource::Command("select".to_owned())));
        assert_eq!(
            usage_message("explain app.db"),
            "eggdb explain needs a statement: give it with -c"
        );
        assert!(usage_message("explain app.db -F hex -c x").contains("--format hex"));
    }

    #[test]
    fn row_list_takes_a_file_a_table_a_page_size_and_a_cursor_of_its_own_list() {
        let page = request("row list app.db orders -n 2 --after r1.818549630180000002 --json");
        assert_eq!(page.command, CommandName::Row);
        assert_eq!(page.file, PathBuf::from("app.db"));
        assert_eq!(page.table, Some(OsString::from("orders")));
        assert_eq!(page.scan.limit, Some(2));
        assert_eq!(page.after.as_deref(), Some("r1.818549630180000002"));
        assert_eq!(page.format, Some(Format::Json));
        let all = request("row list app.db sales.orders");
        assert_eq!((all.scan.limit, all.after), (None, None));
        assert_eq!(usage_message("row"), "row needs list");
        assert_eq!(usage_message("row show app.db orders"), "row needs list");
        assert_eq!(
            usage_message("row list"),
            "eggdb row list needs a file and a table name"
        );
        assert_eq!(
            usage_message("row list app.db"),
            "eggdb row list needs a table name"
        );
        assert_eq!(
            usage_message("row list app.db orders extra"),
            "too many arguments for eggdb row: 'extra'"
        );
        assert_eq!(
            usage_message("row list app.db orders --limit 0"),
            "--limit needs a whole number of at least 1, not '0'"
        );
        assert_eq!(
            usage_message("row list app.db orders -n x"),
            "-n needs a whole number of at least 1, not 'x'"
        );
        assert_eq!(
            usage_message("row list app.db orders --after 42"),
            "--after needs the cursor printed at the end of the page before, not '42'. Leave --after out for the first page."
        );
        assert_eq!(
            usage_message("row list app.db orders --after t1.811c9dc5"),
            "--after got a cursor of eggdb table list ('t1.811c9dc5'), which eggdb row list cannot use. Page each list with the cursors its own pages print."
        );
        assert_eq!(
            usage_message("table list app.db --after r1.818549630180000002"),
            "--after got a cursor of eggdb row list ('r1.818549630180000002'), which eggdb table list cannot use. Page each list with the cursors its own pages print."
        );
        assert_eq!(
            usage_message("row list app.db orders --schema x"),
            "unknown option '--schema' for eggdb row"
        );
        assert_eq!(
            parse_words("help row list --json"),
            Ok(Invocation::HelpJson(Some(CommandName::Row), Some("list")))
        );
    }

    #[test]
    fn sql_opens_read_only_with_read_only_but_never_creates_then() {
        assert!(request("sql app.db --read-only -c select").read_only);
        assert_eq!(
            usage_message("sql app.db --read-only --create -c select"),
            "--read-only cannot be combined with --create: a read-only open never creates a file"
        );
    }

    #[test]
    fn help_names_a_noun_and_one_of_its_verbs() {
        for words in [
            "help table",
            "help table list",
            "help collection del",
            "table --help",
        ] {
            assert!(
                matches!(parse_words(words), Ok(Invocation::Help(Some(_)))),
                "{words}"
            );
        }
        assert_eq!(
            parse_words("help table sample --json"),
            Ok(Invocation::HelpJson(
                Some(CommandName::Table),
                Some("sample")
            ))
        );
        assert_eq!(
            parse_words("table show --help --json"),
            Ok(Invocation::HelpJson(Some(CommandName::Table), Some("show")))
        );
        assert_eq!(
            usage_message("help table frob"),
            "table needs list, show or sample"
        );
        assert_eq!(
            usage_message("help scan extra"),
            "too many arguments for eggdb: 'extra'"
        );
        assert_eq!(parse_words("version --json"), Ok(Invocation::VersionJson));
    }

    #[test]
    fn hex_mistakes_are_usage_errors() {
        assert_eq!(
            usage_message("get a 0x4"),
            "hex needs an even number of digits: 0x4"
        );
    }
}
