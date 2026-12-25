//! The catalogs of extensions, locks, foreign data, casts and text search and the administration
//! functions that PostgreSQL administration tools such as pgAdmin read on every connection and
//! dashboard refresh. `pg_stat_statements` and `pg_stat_statements_info` read the process's
//! statement statistics (D286) for this database; the other statistics views are in
//! `server_relations`.

use super::snapshot::{self, CatalogSnapshot};
use super::types::{RegKind, RegValue};
use super::{CatalogColumn, CatalogRow, CatalogType, oids};
use crate::arrays::ArrayElement;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign_tables::kind;
use crate::types::{SqlType, Value};
use std::sync::OnceLock;

const OID: SqlType = SqlType::Catalog(CatalogType::Oid);
const NAME: SqlType = SqlType::Catalog(CatalogType::Name);
const CHAR: SqlType = SqlType::Catalog(CatalogType::InternalChar);
const REGPROC: SqlType = SqlType::Catalog(CatalogType::Reg(super::RegKind::Proc));
const XID: SqlType = SqlType::Catalog(CatalogType::Xid);
const TEXTS: SqlType = SqlType::Array(ArrayElement::Text);
const OIDS: SqlType = SqlType::Array(ArrayElement::Oid);
const ACL_ITEMS: SqlType = SqlType::Array(ArrayElement::AclItem);
const STAMP: SqlType = SqlType::TimestampTz(None);
const FIRST_OID: u32 = 12_500;

const fn column(name: &'static str, sql_type: SqlType) -> CatalogColumn {
    CatalogColumn { name, sql_type }
}

/// A monitoring or extension relation in `pg_catalog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MonitoringRelation {
    Locks,
    PreparedXacts,
    Extension,
    EventTrigger,
    ForeignDataWrapper,
    ForeignServer,
    ForeignTable,
    UserMapping,
    Cast,
    Aggregate,
    Operator,
    ShDescription,
    PartitionedTable,
    Subscription,
    SubscriptionRel,
    TsConfig,
    TsConfigMap,
    TsDict,
    TsParser,
    TsTemplate,
    Conversion,
    Opfamily,
    Tables,
    Views,
    Matviews,
    Sequences,
    StatStatements,
    StatStatementsInfo,
    Policies,
    Stats,
}

const POLICIES: [CatalogColumn; 8] = [
    column("schemaname", NAME),
    column("tablename", NAME),
    column("policyname", NAME),
    column("permissive", SqlType::Text),
    column("roles", SqlType::Array(ArrayElement::Name)),
    column("cmd", SqlType::Text),
    column("qual", SqlType::Text),
    column("with_check", SqlType::Text),
];

const STATS: [CatalogColumn; 14] = [
    column("schemaname", NAME),
    column("tablename", NAME),
    column("attname", NAME),
    column("inherited", SqlType::Boolean),
    column("null_frac", SqlType::Real),
    column("avg_width", SqlType::Integer),
    column("n_distinct", SqlType::Real),
    column("most_common_vals", TEXTS),
    column("most_common_freqs", SqlType::Array(ArrayElement::Real)),
    column("histogram_bounds", TEXTS),
    column("correlation", SqlType::Real),
    column("most_common_elems", TEXTS),
    column("most_common_elem_freqs", SqlType::Array(ArrayElement::Real)),
    column("elem_count_histogram", SqlType::Array(ArrayElement::Real)),
];

const STAT_STATEMENTS: [CatalogColumn; 12] = [
    column("userid", OID),
    column("dbid", OID),
    column("toplevel", SqlType::Boolean),
    column("queryid", SqlType::BigInt),
    column("query", SqlType::Text),
    column("calls", SqlType::BigInt),
    column("total_exec_time", SqlType::Double),
    column("min_exec_time", SqlType::Double),
    column("max_exec_time", SqlType::Double),
    column("mean_exec_time", SqlType::Double),
    column("stddev_exec_time", SqlType::Double),
    column("rows", SqlType::BigInt),
];

const STAT_STATEMENTS_INFO: [CatalogColumn; 2] = [
    column("dealloc", SqlType::BigInt),
    column("stats_reset", STAMP),
];

const TABLES: [CatalogColumn; 8] = [
    column("schemaname", NAME),
    column("tablename", NAME),
    column("tableowner", NAME),
    column("tablespace", NAME),
    column("hasindexes", SqlType::Boolean),
    column("hasrules", SqlType::Boolean),
    column("hastriggers", SqlType::Boolean),
    column("rowsecurity", SqlType::Boolean),
];

const VIEWS: [CatalogColumn; 4] = [
    column("schemaname", NAME),
    column("viewname", NAME),
    column("viewowner", NAME),
    column("definition", SqlType::Text),
];

const SEQUENCES: [CatalogColumn; 11] = [
    column("schemaname", NAME),
    column("sequencename", NAME),
    column("sequenceowner", NAME),
    column(
        "data_type",
        SqlType::Catalog(CatalogType::Reg(RegKind::Type)),
    ),
    column("start_value", SqlType::BigInt),
    column("min_value", SqlType::BigInt),
    column("max_value", SqlType::BigInt),
    column("increment_by", SqlType::BigInt),
    column("cycle", SqlType::Boolean),
    column("cache_size", SqlType::BigInt),
    column("last_value", SqlType::BigInt),
];

const MATVIEWS: [CatalogColumn; 7] = [
    column("schemaname", NAME),
    column("matviewname", NAME),
    column("matviewowner", NAME),
    column("tablespace", NAME),
    column("hasindexes", SqlType::Boolean),
    column("ispopulated", SqlType::Boolean),
    column("definition", SqlType::Text),
];

const LOCKS: [CatalogColumn; 16] = [
    column("locktype", SqlType::Text),
    column("database", OID),
    column("relation", OID),
    column("page", SqlType::Integer),
    column("tuple", SqlType::SmallInt),
    column("virtualxid", SqlType::Text),
    column("transactionid", XID),
    column("classid", OID),
    column("objid", OID),
    column("objsubid", SqlType::SmallInt),
    column("virtualtransaction", SqlType::Text),
    column("pid", SqlType::Integer),
    column("mode", SqlType::Text),
    column("granted", SqlType::Boolean),
    column("fastpath", SqlType::Boolean),
    column("waitstart", STAMP),
];

const PREPARED_XACTS: [CatalogColumn; 5] = [
    column("transaction", XID),
    column("gid", SqlType::Text),
    column("prepared", STAMP),
    column("owner", NAME),
    column("database", NAME),
];

const EXTENSION: [CatalogColumn; 8] = [
    column("oid", OID),
    column("extname", NAME),
    column("extowner", OID),
    column("extnamespace", OID),
    column("extrelocatable", SqlType::Boolean),
    column("extversion", SqlType::Text),
    column("extconfig", OIDS),
    column("extcondition", TEXTS),
];

const EVENT_TRIGGER: [CatalogColumn; 7] = [
    column("oid", OID),
    column("evtname", NAME),
    column("evtevent", NAME),
    column("evtowner", OID),
    column("evtfoid", OID),
    column("evtenabled", CHAR),
    column("evttags", TEXTS),
];

const FOREIGN_DATA_WRAPPER: [CatalogColumn; 7] = [
    column("oid", OID),
    column("fdwname", NAME),
    column("fdwowner", OID),
    column("fdwhandler", OID),
    column("fdwvalidator", OID),
    column("fdwacl", ACL_ITEMS),
    column("fdwoptions", TEXTS),
];

const FOREIGN_SERVER: [CatalogColumn; 8] = [
    column("oid", OID),
    column("srvname", NAME),
    column("srvowner", OID),
    column("srvfdw", OID),
    column("srvtype", SqlType::Text),
    column("srvversion", SqlType::Text),
    column("srvacl", ACL_ITEMS),
    column("srvoptions", TEXTS),
];

const FOREIGN_TABLE: [CatalogColumn; 3] = [
    column("ftrelid", OID),
    column("ftserver", OID),
    column("ftoptions", TEXTS),
];

const USER_MAPPING: [CatalogColumn; 4] = [
    column("oid", OID),
    column("umuser", OID),
    column("umserver", OID),
    column("umoptions", TEXTS),
];

const CAST: [CatalogColumn; 6] = [
    column("oid", OID),
    column("castsource", OID),
    column("casttarget", OID),
    column("castfunc", OID),
    column("castcontext", CHAR),
    column("castmethod", CHAR),
];

const AGGREGATE: [CatalogColumn; 6] = [
    column("aggfnoid", OID),
    column("aggkind", CHAR),
    column("aggnumdirectargs", SqlType::SmallInt),
    column("aggtransfn", OID),
    column("aggfinalfn", OID),
    column("aggtranstype", OID),
];

const OPERATOR: [CatalogColumn; 15] = [
    column("oid", OID),
    column("oprname", NAME),
    column("oprnamespace", OID),
    column("oprowner", OID),
    column("oprkind", CHAR),
    column("oprcanmerge", SqlType::Boolean),
    column("oprcanhash", SqlType::Boolean),
    column("oprleft", OID),
    column("oprright", OID),
    column("oprresult", OID),
    column("oprcom", OID),
    column("oprnegate", OID),
    column("oprcode", REGPROC),
    column("oprrest", REGPROC),
    column("oprjoin", REGPROC),
];

const SH_DESCRIPTION: [CatalogColumn; 3] = [
    column("objoid", OID),
    column("classoid", OID),
    column("description", SqlType::Text),
];

const PARTITIONED_TABLE: [CatalogColumn; 3] = [
    column("partrelid", OID),
    column("partstrat", CHAR),
    column("partnatts", SqlType::SmallInt),
];

const SUBSCRIPTION: [CatalogColumn; 18] = [
    column("oid", OID),
    column("subdbid", OID),
    column(
        "subskiplsn",
        SqlType::Defined(crate::types::DefinedType::PG_LSN),
    ),
    column("subname", NAME),
    column("subowner", OID),
    column("subenabled", SqlType::Boolean),
    column("subbinary", SqlType::Boolean),
    column("substream", CHAR),
    column("subtwophasestate", CHAR),
    column("subdisableonerr", SqlType::Boolean),
    column("subpasswordrequired", SqlType::Boolean),
    column("subrunasowner", SqlType::Boolean),
    column("subfailover", SqlType::Boolean),
    column("subconninfo", SqlType::Text),
    column("subslotname", NAME),
    column("subsynccommit", SqlType::Text),
    column("subpublications", TEXTS),
    column("suborigin", SqlType::Text),
];

const SUBSCRIPTION_REL: [CatalogColumn; 4] = [
    column("srsubid", OID),
    column("srrelid", OID),
    column("srsubstate", CHAR),
    column(
        "srsublsn",
        SqlType::Defined(crate::types::DefinedType::PG_LSN),
    ),
];

const CONVERSION: [CatalogColumn; 8] = [
    column("oid", OID),
    column("conname", NAME),
    column("connamespace", OID),
    column("conowner", OID),
    column("conforencoding", SqlType::Integer),
    column("contoencoding", SqlType::Integer),
    column("conproc", OID),
    column("condefault", SqlType::Boolean),
];

const TS_DEFAULT_PARSER: u32 = 3722;
const TS_TEMPLATES: [(u32, &str); 8] = [
    (3727, "simple"),
    (3730, "ispell"),
    (3733, "synonym"),
    (3740, "thesaurus"),
    (13_000, "snowball"),
    (13_001, "unaccent"),
    (13_002, "intdict_template"),
    (13_003, "xsyn_template"),
];
const TS_CONFIG_OIDS: (u32, u32) = (13_100, 0x5100_0000);
const TS_DICT_OIDS: (u32, u32) = (13_200, 0x5200_0000);
const TS_DEFINED_OID_SPAN: u32 = 0x00ff_ffff;

/// The object identifier of a text search configuration.
pub(super) fn text_search_configuration_oid(
    object: &crate::text_search_catalog::CatalogObject,
) -> u32 {
    ts_object_oid(TS_CONFIG_OIDS, object)
}

/// The object identifier of a text search dictionary.
pub(super) fn text_search_dictionary_oid(
    object: &crate::text_search_catalog::CatalogObject,
) -> u32 {
    ts_object_oid(TS_DICT_OIDS, object)
}

fn ts_object_oid(
    (built_in, defined): (u32, u32),
    object: &crate::text_search_catalog::CatalogObject,
) -> u32 {
    if object.built_in {
        let position = crate::text_search_catalog::BUILT_IN_CONFIGURATIONS
            .iter()
            .position(|name| object.name == *name || object.name == format!("{name}_stem"))
            .unwrap_or(0);
        return built_in + position as u32;
    }
    let hash = object.name.bytes().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    defined + (hash & TS_DEFINED_OID_SPAN)
}

fn ts_namespace(object: &crate::text_search_catalog::CatalogObject) -> u32 {
    match object.built_in {
        true => oids::PG_CATALOG,
        false => oids::PUBLIC,
    }
}

const TS_CONFIG: [CatalogColumn; 5] = [
    column("oid", OID),
    column("cfgname", NAME),
    column("cfgnamespace", OID),
    column("cfgowner", OID),
    column("cfgparser", OID),
];

const TS_CONFIG_MAP: [CatalogColumn; 4] = [
    column("mapcfg", OID),
    column("maptokentype", SqlType::Integer),
    column("mapseqno", SqlType::Integer),
    column("mapdict", OID),
];

const TS_DICT: [CatalogColumn; 5] = [
    column("oid", OID),
    column("dictname", NAME),
    column("dictnamespace", OID),
    column("dictowner", OID),
    column("dicttemplate", OID),
];

const TS_PARSER: [CatalogColumn; 3] = [
    column("oid", OID),
    column("prsname", NAME),
    column("prsnamespace", OID),
];

const TS_TEMPLATE: [CatalogColumn; 3] = [
    column("oid", OID),
    column("tmplname", NAME),
    column("tmplnamespace", OID),
];

const OPFAMILY: [CatalogColumn; 5] = [
    column("oid", OID),
    column("opfmethod", OID),
    column("opfname", NAME),
    column("opfnamespace", OID),
    column("opfowner", OID),
];

impl MonitoringRelation {
    pub(crate) const ALL: [Self; 29] = [
        Self::Locks,
        Self::PreparedXacts,
        Self::Extension,
        Self::EventTrigger,
        Self::ForeignDataWrapper,
        Self::ForeignServer,
        Self::ForeignTable,
        Self::UserMapping,
        Self::Cast,
        Self::Aggregate,
        Self::Operator,
        Self::ShDescription,
        Self::PartitionedTable,
        Self::Subscription,
        Self::SubscriptionRel,
        Self::TsConfig,
        Self::TsDict,
        Self::TsParser,
        Self::TsTemplate,
        Self::Conversion,
        Self::Opfamily,
        Self::Tables,
        Self::Views,
        Self::Matviews,
        Self::Sequences,
        Self::StatStatements,
        Self::StatStatementsInfo,
        Self::Policies,
        Self::Stats,
        Self::TsConfigMap,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Locks => "pg_locks",
            Self::PreparedXacts => "pg_prepared_xacts",
            Self::Extension => "pg_extension",
            Self::EventTrigger => "pg_event_trigger",
            Self::ForeignDataWrapper => "pg_foreign_data_wrapper",
            Self::ForeignServer => "pg_foreign_server",
            Self::ForeignTable => "pg_foreign_table",
            Self::UserMapping => "pg_user_mapping",
            Self::Cast => "pg_cast",
            Self::Aggregate => "pg_aggregate",
            Self::Operator => "pg_operator",
            Self::ShDescription => "pg_shdescription",
            Self::PartitionedTable => "pg_partitioned_table",
            Self::Subscription => "pg_subscription",
            Self::SubscriptionRel => "pg_subscription_rel",
            Self::TsConfig => "pg_ts_config",
            Self::TsConfigMap => "pg_ts_config_map",
            Self::TsDict => "pg_ts_dict",
            Self::TsParser => "pg_ts_parser",
            Self::TsTemplate => "pg_ts_template",
            Self::Conversion => "pg_conversion",
            Self::Opfamily => "pg_opfamily",
            Self::Tables => "pg_tables",
            Self::Views => "pg_views",
            Self::Matviews => "pg_matviews",
            Self::Sequences => "pg_sequences",
            Self::StatStatements => "pg_stat_statements",
            Self::StatStatementsInfo => "pg_stat_statements_info",
            Self::Policies => "pg_policies",
            Self::Stats => "pg_stats",
        }
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|relation| relation.name() == name)
    }

    /// The number PostgreSQL gives the catalog, or one of EggDB's own for a view.
    pub(crate) fn oid(self) -> u32 {
        match self {
            Self::Extension => 3079,
            Self::EventTrigger => 3466,
            Self::ForeignDataWrapper => 2328,
            Self::ForeignServer => 1417,
            Self::ForeignTable => 3118,
            Self::UserMapping => 1418,
            Self::Cast => 2605,
            Self::Aggregate => 2600,
            Self::Operator => 2617,
            Self::ShDescription => 2396,
            Self::PartitionedTable => 3350,
            Self::Subscription => 6100,
            Self::SubscriptionRel => 6102,
            Self::TsConfig => 3602,
            Self::TsConfigMap => 3603,
            Self::TsDict => 3600,
            Self::TsParser => 3601,
            Self::TsTemplate => 3764,
            Self::Conversion => 2607,
            Self::Opfamily => 2753,
            view => {
                FIRST_OID
                    + Self::ALL
                        .iter()
                        .position(|relation| *relation == view)
                        .unwrap_or(0) as u32
            }
        }
    }

    pub(crate) fn columns(self) -> &'static [CatalogColumn] {
        match self {
            Self::Locks => &LOCKS,
            Self::PreparedXacts => &PREPARED_XACTS,
            Self::Extension => &EXTENSION,
            Self::EventTrigger => &EVENT_TRIGGER,
            Self::ForeignDataWrapper => &FOREIGN_DATA_WRAPPER,
            Self::ForeignServer => &FOREIGN_SERVER,
            Self::ForeignTable => &FOREIGN_TABLE,
            Self::UserMapping => &USER_MAPPING,
            Self::Cast => &CAST,
            Self::Aggregate => &AGGREGATE,
            Self::Operator => &OPERATOR,
            Self::ShDescription => &SH_DESCRIPTION,
            Self::PartitionedTable => &PARTITIONED_TABLE,
            Self::Subscription => &SUBSCRIPTION,
            Self::SubscriptionRel => &SUBSCRIPTION_REL,
            Self::TsConfig => &TS_CONFIG,
            Self::TsConfigMap => &TS_CONFIG_MAP,
            Self::TsDict => &TS_DICT,
            Self::TsParser => &TS_PARSER,
            Self::TsTemplate => &TS_TEMPLATE,
            Self::Conversion => &CONVERSION,
            Self::Opfamily => &OPFAMILY,
            Self::Tables => &TABLES,
            Self::Views => &VIEWS,
            Self::Matviews => &MATVIEWS,
            Self::Sequences => &SEQUENCES,
            Self::StatStatements => &STAT_STATEMENTS,
            Self::StatStatementsInfo => &STAT_STATEMENTS_INFO,
            Self::Policies => &POLICIES,
            Self::Stats => &STATS,
        }
    }

    pub(crate) fn is_view(self) -> bool {
        matches!(
            self,
            Self::Locks
                | Self::PreparedXacts
                | Self::Tables
                | Self::Views
                | Self::Matviews
                | Self::Sequences
                | Self::StatStatements
                | Self::StatStatementsInfo
                | Self::Policies
                | Self::Stats
        )
    }
}

fn now() -> Value {
    Value::TimestampTz(crate::datetime::statement_now())
}

pub(crate) fn started_at() -> &'static Value {
    static STARTED: OnceLock<Value> = OnceLock::new();
    STARTED.get_or_init(now)
}

fn session_user_name() -> String {
    snapshot::session_user().unwrap_or_else(|| "eggdb".to_owned())
}

fn field(row: &[(String, Value)], name: &str) -> String {
    row.iter()
        .find(|(column, _)| column == name)
        .and_then(|(_, value)| value.to_text())
        .unwrap_or_default()
}

fn owner_of(snapshot: &CatalogSnapshot, entry: &super::snapshot::RelationEntry) -> Value {
    let owner = crate::roles::owner_of(&snapshot.access, &entry.internal)
        .ok()
        .flatten();
    Value::Text(owner.unwrap_or_else(|| snapshot.user.clone()))
}

fn extension_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    crate::extensions::every()
        .iter()
        .filter(|extension| snapshot.has_extension(extension))
        .map(|extension| {
            let namespace = match extension.schema {
                Some(schema) => snapshot
                    .schema_named(schema)
                    .map_or(oids::PUBLIC, |schema| schema.oid),
                None if extension.name == "plpgsql" => oids::PG_CATALOG,
                None => oids::PUBLIC,
            };
            CatalogRow::new(&EXTENSION)
                .set("oid", Value::Oid(extension.oid))
                .set("extname", Value::Text(extension.name.to_owned()))
                .set("extowner", Value::Oid(oids::SESSION_USER))
                .set("extnamespace", Value::Oid(namespace))
                .set("extrelocatable", Value::Boolean(namespace == oids::PUBLIC))
                .set("extversion", Value::Text(extension.version.to_owned()))
                .done()
        })
        .chain(snapshot.module_extensions.iter().map(|extension| {
            let namespace = snapshot
                .schema_named(&extension.schema)
                .map_or(oids::PUBLIC, |schema| schema.oid);
            CatalogRow::new(&EXTENSION)
                .set("oid", Value::Oid(extension.oid()))
                .set("extname", Value::Text(extension.name.clone()))
                .set("extowner", Value::Oid(oids::SESSION_USER))
                .set("extnamespace", Value::Oid(namespace))
                .set("extrelocatable", Value::Boolean(false))
                .set("extversion", Value::Text(extension.version.clone()))
                .done()
        }))
        .collect()
}

fn lock_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    use crate::advisory_locks::Locked;
    let holding_row = |key: &[u8]| {
        snapshot
            .relations
            .iter()
            .find(|entry| {
                entry
                    .table()
                    .is_some_and(|table| key.starts_with(&crate::encoding::rows_prefix(table.id)))
            })
            .map_or(Value::Null, |entry| Value::Oid(entry.oid))
    };
    crate::advisory_locks::listed(snapshot::statement_settings().transaction.store())
        .into_iter()
        .map(|lock| {
            let row = CatalogRow::new(&LOCKS)
                .set("database", Value::Oid(oids::DATABASE))
                .set(
                    "virtualtransaction",
                    Value::Text(format!("{}/0", lock.owner)),
                )
                .set("pid", Value::Integer(lock.pid))
                .set("mode", Value::Text(lock.mode.to_owned()))
                .set("granted", Value::Boolean(lock.granted))
                .set("fastpath", Value::Boolean(false))
                .set(
                    "waitstart",
                    lock.waits_since.map_or(Value::Null, Value::TimestampTz),
                );
            let advisory = |row: CatalogRow, class: u32, object: u32, part: i16| {
                row.set("locktype", Value::Text("advisory".to_owned()))
                    .set("classid", Value::Oid(class))
                    .set("objid", Value::Oid(object))
                    .set("objsubid", Value::SmallInt(part))
            };
            match lock.locked {
                Locked::Single(key) => {
                    let key = key.cast_unsigned();
                    advisory(row, (key >> 32) as u32, (key & 0xFFFF_FFFF) as u32, 1)
                }
                Locked::Pair(first, second) => {
                    advisory(row, first.cast_unsigned(), second.cast_unsigned(), 2)
                }
                Locked::Application => row.set("locktype", Value::Text("userlock".to_owned())),
                Locked::Row(key) => row
                    .set("locktype", Value::Text("tuple".to_owned()))
                    .set("relation", holding_row(&key)),
                Locked::Range(start) => row
                    .set("locktype", Value::Text("relation".to_owned()))
                    .set("relation", holding_row(&start)),
            }
            .done()
        })
        .collect()
}

fn subscription_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let shows_connection = super::session_is_superuser();
    snapshot
        .subscriptions
        .iter()
        .map(|subscription| {
            let code = |set: bool| Value::Text(if set { "e" } else { "d" }.to_owned());
            let publications = subscription
                .publications
                .iter()
                .cloned()
                .map(Value::Text)
                .collect();
            CatalogRow::new(&SUBSCRIPTION)
                .set("oid", Value::Oid(subscription.oid))
                .set("subdbid", Value::Oid(oids::DATABASE))
                .set(
                    "subskiplsn",
                    crate::log_positions::value(subscription.skipped),
                )
                .set("subname", Value::Text(subscription.name.clone()))
                .set(
                    "subowner",
                    Value::Oid(super::server_relations::role_oid_of(
                        snapshot,
                        &subscription.owner,
                    )),
                )
                .set("subenabled", Value::Boolean(subscription.enabled))
                .set("subbinary", Value::Boolean(subscription.binary))
                .set(
                    "substream",
                    Value::Text(subscription.streaming.code().to_owned()),
                )
                .set("subtwophasestate", code(subscription.two_phase))
                .set(
                    "subdisableonerr",
                    Value::Boolean(subscription.disables_on_error),
                )
                .set(
                    "subpasswordrequired",
                    Value::Boolean(subscription.needs_password),
                )
                .set("subrunasowner", Value::Boolean(subscription.runs_as_owner))
                .set("subfailover", Value::Boolean(subscription.failover))
                .set(
                    "subconninfo",
                    if shows_connection {
                        Value::Text(subscription.connection.clone())
                    } else {
                        Value::Null
                    },
                )
                .set(
                    "subslotname",
                    subscription.slot.clone().map_or(Value::Null, Value::Text),
                )
                .set(
                    "subsynccommit",
                    Value::Text(subscription.synchronous_commit.clone()),
                )
                .set(
                    "subpublications",
                    Value::Array(Box::new(crate::arrays::ArrayValue::new(
                        ArrayElement::Text,
                        publications,
                    ))),
                )
                .set(
                    "suborigin",
                    Value::Text(
                        if subscription.skips_foreign_changes {
                            "none"
                        } else {
                            "any"
                        }
                        .to_owned(),
                    ),
                )
                .done()
        })
        .collect()
}

fn prepared_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    const EPOCH_MICROS: i64 = 946_684_800_000_000;
    crate::diagnostics::prepared_transactions()
        .iter()
        .map(|prepared| {
            CatalogRow::new(&PREPARED_XACTS)
                .set("gid", Value::Text(prepared.gid.clone()))
                .set(
                    "prepared",
                    Value::TimestampTz(prepared.prepared_at_micros.saturating_sub(EPOCH_MICROS)),
                )
                .set("owner", Value::Text(snapshot.user.clone()))
                .set("database", Value::Text(snapshot.database.clone()))
                .done()
        })
        .collect()
}

pub(crate) fn rows(snapshot: &CatalogSnapshot, relation: MonitoringRelation) -> Vec<Vec<Value>> {
    let row = || CatalogRow::new(relation.columns());
    match relation {
        MonitoringRelation::Extension => extension_rows(snapshot),
        MonitoringRelation::Locks => lock_rows(snapshot),
        MonitoringRelation::PreparedXacts => prepared_rows(snapshot),
        MonitoringRelation::ForeignDataWrapper => {
            let mut wrappers: Vec<String> = snapshot
                .foreign_servers
                .iter()
                .map(|server| field(server, "wrapper"))
                .chain(
                    snapshot
                        .foreign_objects(kind::WRAPPER)
                        .map(|(name, _)| name.to_owned()),
                )
                .collect();
            wrappers.sort_unstable();
            wrappers.dedup();
            wrappers
                .iter()
                .map(|name| {
                    row()
                        .set(
                            "oid",
                            Value::Oid(user_object_oid(FOREIGN_WRAPPER_OIDS, name)),
                        )
                        .set("fdwname", Value::Text(name.clone()))
                        .set("fdwowner", Value::Oid(oids::SESSION_USER))
                        .set("fdwhandler", Value::Oid(0))
                        .set("fdwvalidator", Value::Oid(0))
                        .set(
                            "fdwoptions",
                            options_array(snapshot.foreign_options_of(kind::WRAPPER, name)),
                        )
                        .done()
                })
                .collect()
        }
        MonitoringRelation::ForeignServer => snapshot
            .foreign_servers
            .iter()
            .map(|server| {
                row()
                    .set(
                        "oid",
                        Value::Oid(user_object_oid(FOREIGN_SERVER_OIDS, &field(server, "name"))),
                    )
                    .set("srvname", Value::Text(field(server, "name")))
                    .set(
                        "srvowner",
                        Value::Oid(server_owner_oid(snapshot, &field(server, "name"))),
                    )
                    .set(
                        "srvoptions",
                        options_array(
                            snapshot.foreign_options_of(kind::SERVER, &field(server, "name")),
                        ),
                    )
                    .set(
                        "srvfdw",
                        Value::Oid(user_object_oid(
                            FOREIGN_WRAPPER_OIDS,
                            &field(server, "wrapper"),
                        )),
                    )
                    .done()
            })
            .collect(),
        MonitoringRelation::ForeignTable => snapshot
            .foreign_tables
            .iter()
            .filter_map(|table| {
                let entry = snapshot
                    .relations
                    .get(snapshot.find_internal(&field(table, "name"))?)?;
                Some(
                    row()
                        .set("ftrelid", Value::Oid(entry.oid))
                        .set(
                            "ftserver",
                            Value::Oid(user_object_oid(
                                FOREIGN_SERVER_OIDS,
                                &field(table, "server"),
                            )),
                        )
                        .set(
                            "ftoptions",
                            options_array(
                                snapshot.foreign_options_of(kind::TABLE, &field(table, "name")),
                            ),
                        )
                        .done(),
                )
            })
            .collect(),
        MonitoringRelation::UserMapping => user_mappings(snapshot)
            .into_iter()
            .map(|mapping| {
                row()
                    .set("oid", Value::Oid(mapping.oid))
                    .set("umuser", Value::Oid(mapping.user_oid))
                    .set("umserver", Value::Oid(mapping.server_oid))
                    .set("umoptions", options_array(mapping.options))
                    .done()
            })
            .collect(),
        MonitoringRelation::Opfamily => {
            super::operator_families::family_rows(&snapshot.operator_classes)
        }
        MonitoringRelation::Subscription => subscription_rows(snapshot),
        MonitoringRelation::SubscriptionRel => snapshot
            .subscriptions
            .iter()
            .flat_map(|subscription| {
                subscription
                    .tables
                    .iter()
                    .map(move |followed| (subscription.oid, followed))
            })
            .filter_map(|(subscription, followed)| {
                Some(
                    row()
                        .set("srsubid", Value::Oid(subscription))
                        .set("srrelid", Value::Oid(snapshot.table_oid(&followed.table)?))
                        .set("srsubstate", Value::Text(followed.state.code().to_string()))
                        .set(
                            "srsublsn",
                            if followed.position == 0 {
                                Value::Null
                            } else {
                                crate::log_positions::value(followed.position)
                            },
                        )
                        .done(),
                )
            })
            .collect(),
        MonitoringRelation::PartitionedTable => super::relations::partitioned_table_rows(snapshot)
            .into_iter()
            .map(|(relation, strategy, columns)| {
                row()
                    .set("partrelid", Value::Oid(relation))
                    .set("partstrat", Value::Text(strategy.to_owned()))
                    .set(
                        "partnatts",
                        Value::SmallInt(i16::try_from(columns).unwrap_or(i16::MAX)),
                    )
                    .done()
            })
            .collect(),
        MonitoringRelation::Tables => table_rows(snapshot),
        MonitoringRelation::EventTrigger => event_trigger_rows(snapshot),
        MonitoringRelation::Stats => statistics_rows(snapshot),
        MonitoringRelation::Views => view_rows(snapshot),
        MonitoringRelation::Matviews => materialized_view_rows(snapshot),
        MonitoringRelation::Sequences => sequence_rows(snapshot),
        MonitoringRelation::StatStatements => statement_rows(snapshot),
        MonitoringRelation::StatStatementsInfo => {
            let info = crate::statement_statistics::info();
            vec![
                row()
                    .set(
                        "dealloc",
                        Value::BigInt(i64::try_from(info.deallocations).unwrap_or(i64::MAX)),
                    )
                    .set("stats_reset", Value::TimestampTz(info.reset_at))
                    .done(),
            ]
        }
        MonitoringRelation::Cast => {
            let mut rows = cast_rows(row);
            rows.extend(snapshot.user_casts.iter().map(|cast| {
                row()
                    .set(
                        "oid",
                        Value::Oid(user_object_oid(
                            USER_CAST_OIDS,
                            &format!("{}\0{}", cast.source, cast.target),
                        )),
                    )
                    .set("castsource", Value::Oid(cast.source.parse().unwrap_or(0)))
                    .set("casttarget", Value::Oid(cast.target.parse().unwrap_or(0)))
                    .set("castfunc", Value::Oid(0))
                    .set("castcontext", Value::Text(cast.context.clone()))
                    .set("castmethod", Value::Text(cast.method.clone()))
                    .done()
            }));
            rows
        }
        MonitoringRelation::Aggregate => snapshot
            .user_aggregates
            .iter()
            .map(|definition| {
                row()
                    .set(
                        "aggfnoid",
                        Value::Oid(super::relations::user_aggregate_oid(definition)),
                    )
                    .set(
                        "aggkind",
                        Value::Text(
                            if definition.direct_arguments > 0 {
                                "o"
                            } else {
                                "n"
                            }
                            .to_owned(),
                        ),
                    )
                    .set(
                        "aggnumdirectargs",
                        Value::SmallInt(definition.direct_arguments as i16),
                    )
                    .set("aggtransfn", Value::Oid(0))
                    .set("aggfinalfn", Value::Oid(0))
                    .set(
                        "aggtranstype",
                        Value::Oid(
                            definition
                                .option("stype")
                                .map_or(0, crate::pg_objects::type_oid_named),
                        ),
                    )
                    .done()
            })
            .collect(),
        MonitoringRelation::Operator => super::operators::every()
            .iter()
            .map(|operator| {
                row()
                    .set("oid", Value::Oid(operator.oid))
                    .set("oprname", Value::Text(operator.name.to_owned()))
                    .set("oprnamespace", Value::Oid(oids::PG_CATALOG))
                    .set("oprowner", Value::Oid(oids::SESSION_USER))
                    .set(
                        "oprkind",
                        Value::Text(if operator.left == 0 { "l" } else { "b" }.to_owned()),
                    )
                    .set("oprcanmerge", Value::Boolean(operator.merges))
                    .set("oprcanhash", Value::Boolean(operator.hashes))
                    .set("oprleft", Value::Oid(operator.left))
                    .set("oprright", Value::Oid(operator.right))
                    .set("oprresult", Value::Oid(operator.result))
                    .set("oprcom", Value::Oid(operator.commutator))
                    .set("oprnegate", Value::Oid(operator.negator))
                    .set("oprcode", procedure(operator.function))
                    .set("oprrest", procedure(0))
                    .set("oprjoin", procedure(0))
                    .done()
            })
            .chain(snapshot.user_operators.iter().map(|operator| {
                row()
                    .set("oid", Value::Oid(user_operator_oid(operator)))
                    .set("oprname", Value::Text(operator.symbol.clone()))
                    .set("oprnamespace", Value::Oid(oids::PUBLIC))
                    .set("oprowner", Value::Oid(oids::SESSION_USER))
                    .set(
                        "oprkind",
                        Value::Text(if operator.left.is_some() { "b" } else { "l" }.to_owned()),
                    )
                    .set(
                        "oprleft",
                        Value::Oid(
                            operator
                                .left
                                .as_deref()
                                .map_or(0, crate::pg_objects::type_oid_named),
                        ),
                    )
                    .set(
                        "oprright",
                        Value::Oid(
                            operator
                                .right
                                .as_deref()
                                .map_or(0, crate::pg_objects::type_oid_named),
                        ),
                    )
                    .set("oprcanmerge", Value::Boolean(false))
                    .set("oprcanhash", Value::Boolean(false))
                    .set(
                        "oprresult",
                        Value::Oid(
                            user_operator_function(snapshot, operator)
                                .map_or(0, |(_, result)| result),
                        ),
                    )
                    .set(
                        "oprcom",
                        Value::Oid(related_operator(
                            snapshot,
                            operator,
                            operator.commutator.as_deref(),
                            true,
                        )),
                    )
                    .set(
                        "oprnegate",
                        Value::Oid(related_operator(
                            snapshot,
                            operator,
                            operator.negator.as_deref(),
                            false,
                        )),
                    )
                    .set(
                        "oprcode",
                        procedure(
                            user_operator_function(snapshot, operator)
                                .map_or(0, |(function, _)| function),
                        ),
                    )
                    .set("oprrest", procedure(0))
                    .set("oprjoin", procedure(0))
                    .done()
            }))
            .collect(),
        MonitoringRelation::TsParser => vec![
            row()
                .set("oid", Value::Oid(TS_DEFAULT_PARSER))
                .set("prsname", Value::Text("default".to_owned()))
                .set("prsnamespace", Value::Oid(oids::PG_CATALOG))
                .done(),
        ],
        MonitoringRelation::TsTemplate => TS_TEMPLATES
            .iter()
            .map(|(oid, name)| {
                row()
                    .set("oid", Value::Oid(*oid))
                    .set("tmplname", Value::Text((*name).to_owned()))
                    .set("tmplnamespace", Value::Oid(oids::PG_CATALOG))
                    .done()
            })
            .collect(),
        MonitoringRelation::TsConfig => snapshot
            .text_search
            .configurations
            .iter()
            .map(|configuration| {
                row()
                    .set(
                        "oid",
                        Value::Oid(ts_object_oid(TS_CONFIG_OIDS, configuration)),
                    )
                    .set("cfgname", Value::Text(configuration.name.clone()))
                    .set("cfgnamespace", Value::Oid(ts_namespace(configuration)))
                    .set("cfgowner", Value::Oid(oids::SESSION_USER))
                    .set("cfgparser", Value::Oid(TS_DEFAULT_PARSER))
                    .done()
            })
            .collect(),
        MonitoringRelation::TsDict => snapshot
            .text_search
            .dictionaries
            .iter()
            .map(|dictionary| {
                let template = TS_TEMPLATES
                    .iter()
                    .find(|(_, name)| *name == dictionary.template)
                    .map_or(0, |(oid, _)| *oid);
                row()
                    .set("oid", Value::Oid(ts_object_oid(TS_DICT_OIDS, dictionary)))
                    .set("dictname", Value::Text(dictionary.name.clone()))
                    .set("dictnamespace", Value::Oid(ts_namespace(dictionary)))
                    .set("dictowner", Value::Oid(oids::SESSION_USER))
                    .set("dicttemplate", Value::Oid(template))
                    .done()
            })
            .collect(),
        MonitoringRelation::TsConfigMap => {
            let entries = &snapshot.text_search;
            let configuration_oid = |name: &str| {
                entries
                    .configurations
                    .iter()
                    .find(|object| object.name == name)
                    .map_or(0, |object| ts_object_oid(TS_CONFIG_OIDS, object))
            };
            let dictionary_oid = |name: &str| {
                entries
                    .dictionaries
                    .iter()
                    .find(|object| object.name == name)
                    .map_or(0, |object| ts_object_oid(TS_DICT_OIDS, object))
            };
            entries
                .mappings
                .iter()
                .map(|mapping| {
                    let token_type = eggdb_search::TOKEN_TYPES
                        .iter()
                        .position(|(name, _)| *name == mapping.token_type)
                        .map_or(0, |at| at + 1);
                    row()
                        .set(
                            "mapcfg",
                            Value::Oid(configuration_oid(&mapping.configuration)),
                        )
                        .set("maptokentype", Value::Integer(token_type as i32))
                        .set("mapseqno", Value::Integer(mapping.position as i32))
                        .set("mapdict", Value::Oid(dictionary_oid(&mapping.dictionary)))
                        .done()
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

mod type_oid {
    pub(super) const BOOL: u32 = 16;
    pub(super) const BYTEA: u32 = 17;
    pub(super) const NAME: u32 = 19;
    pub(super) const INT8: u32 = 20;
    pub(super) const INT2: u32 = 21;
    pub(super) const INT4: u32 = 23;
    pub(super) const TEXT: u32 = 25;
    pub(super) const OID: u32 = 26;
    pub(super) const JSON: u32 = 114;
    pub(super) const FLOAT4: u32 = 700;
    pub(super) const FLOAT8: u32 = 701;
    pub(super) const BPCHAR: u32 = 1042;
    pub(super) const VARCHAR: u32 = 1043;
    pub(super) const DATE: u32 = 1082;
    pub(super) const TIME: u32 = 1083;
    pub(super) const TIMESTAMP: u32 = 1114;
    pub(super) const TIMESTAMPTZ: u32 = 1184;
    pub(super) const INTERVAL: u32 = 1186;
    pub(super) const TIMETZ: u32 = 1266;
    pub(super) const NUMERIC: u32 = 1700;
    pub(super) const UUID: u32 = 2950;
    pub(super) const JSONB: u32 = 3802;
}

const FIRST_CAST_OID: u32 = 11_000;

#[derive(Clone, Copy)]
enum CastContext {
    Implicit,
    Assignment,
    Explicit,
}

#[derive(Clone, Copy)]
enum CastMethod {
    Function,
    Binary,
    InputOutput,
}

const BUILT_IN_CASTS: [(u32, u32, CastContext, CastMethod); 52] = {
    use CastContext::{Assignment as A, Explicit as E, Implicit as I};
    use CastMethod::{Binary as B, Function as F, InputOutput as O};
    use type_oid::*;
    [
        (INT2, INT4, I, F),
        (INT2, INT8, I, F),
        (INT2, FLOAT4, I, F),
        (INT2, FLOAT8, I, F),
        (INT2, NUMERIC, I, F),
        (INT4, INT2, A, F),
        (INT4, INT8, I, F),
        (INT4, FLOAT4, I, F),
        (INT4, FLOAT8, I, F),
        (INT4, NUMERIC, I, F),
        (INT4, BOOL, E, F),
        (INT4, OID, I, B),
        (INT8, INT2, A, F),
        (INT8, INT4, A, F),
        (INT8, FLOAT4, I, F),
        (INT8, FLOAT8, I, F),
        (INT8, NUMERIC, I, F),
        (INT8, OID, I, F),
        (FLOAT4, INT2, A, F),
        (FLOAT4, INT4, A, F),
        (FLOAT4, INT8, A, F),
        (FLOAT4, FLOAT8, I, F),
        (FLOAT4, NUMERIC, A, F),
        (FLOAT8, INT2, A, F),
        (FLOAT8, INT4, A, F),
        (FLOAT8, INT8, A, F),
        (FLOAT8, FLOAT4, A, F),
        (FLOAT8, NUMERIC, A, F),
        (NUMERIC, INT2, A, F),
        (NUMERIC, INT4, A, F),
        (NUMERIC, INT8, A, F),
        (NUMERIC, FLOAT4, I, F),
        (NUMERIC, FLOAT8, I, F),
        (BOOL, INT4, E, F),
        (OID, INT4, A, B),
        (OID, INT8, A, F),
        (TEXT, BPCHAR, I, B),
        (TEXT, VARCHAR, I, B),
        (TEXT, NAME, I, F),
        (VARCHAR, TEXT, I, B),
        (VARCHAR, BPCHAR, I, B),
        (VARCHAR, NAME, I, F),
        (BPCHAR, TEXT, I, F),
        (BPCHAR, VARCHAR, I, F),
        (NAME, TEXT, I, F),
        (DATE, TIMESTAMP, I, F),
        (DATE, TIMESTAMPTZ, I, F),
        (TIMESTAMP, DATE, A, F),
        (TIMESTAMP, TIMESTAMPTZ, I, F),
        (TIMESTAMPTZ, TIMESTAMP, A, F),
        (TIME, TIMETZ, I, F),
        (JSON, JSONB, A, O),
    ]
};

const MORE_BUILT_IN_CASTS: [(u32, u32, CastContext, CastMethod); 6] = {
    use CastContext::{Assignment as A, Implicit as I};
    use CastMethod::{Function as F, InputOutput as O};
    use type_oid::*;
    [
        (JSONB, JSON, A, O),
        (TIMESTAMPTZ, DATE, A, F),
        (TIMESTAMP, TIME, A, F),
        (INTERVAL, TIME, A, F),
        (TIME, INTERVAL, I, F),
        (UUID, BYTEA, A, O),
    ]
};

const USER_CAST_OIDS: u32 = 0x3F00_0000;
const USER_OPERATOR_OIDS: u32 = 0x4000_0000;
const FOREIGN_WRAPPER_OIDS: u32 = 0x5A00_0000;
const USER_MAPPING_OIDS: u32 = 0x5D00_0000;
const FOREIGN_SERVER_OIDS: u32 = 0x5B00_0000;

/// The object identifier of an operator a user made.
pub(super) fn user_operator_oid(operator: &crate::pg_objects::StoredOperator) -> u32 {
    user_object_oid(
        USER_OPERATOR_OIDS,
        &format!(
            "{}\0{:?}\0{:?}",
            operator.symbol, operator.left, operator.right
        ),
    )
}

fn procedure(oid: u32) -> Value {
    Value::Reg(Box::new(super::snapshot::reg_from_oid(
        super::RegKind::Proc,
        oid,
    )))
}

/// The function behind a user's operator, with the type it answers with.
fn user_operator_function(
    snapshot: &CatalogSnapshot,
    operator: &crate::pg_objects::StoredOperator,
) -> Option<(u32, u32)> {
    let operands: Vec<u32> = [&operator.left, &operator.right]
        .into_iter()
        .flatten()
        .map(|written| crate::pg_objects::type_oid_named(written))
        .collect();
    let name = crate::schemas::base_name(&operator.function);
    let named = snapshot.routines_named(Some(crate::schemas::schema_of(&operator.function)), name);
    let found = named
        .iter()
        .find(|routine| super::snapshot::input_argument_oids(&routine.definition) == operands)
        .or(named.first());
    if let Some(routine) = found {
        return Some((
            routine.oid,
            super::routines::result_type_oid(snapshot, &routine.definition),
        ));
    }
    super::builtin_functions::named(name)
        .find(|function| function.argument_types == operands)
        .map(|function| (function.oid, function.result_type))
}

/// The commutator or negator a user's operator names: the user's own, or PostgreSQL's.
fn related_operator(
    snapshot: &CatalogSnapshot,
    operator: &crate::pg_objects::StoredOperator,
    symbol: Option<&str>,
    swapped: bool,
) -> u32 {
    let Some(symbol) = symbol else {
        return 0;
    };
    let (left, right) = match swapped {
        true => (&operator.right, &operator.left),
        false => (&operator.left, &operator.right),
    };
    snapshot
        .user_operators
        .iter()
        .find(|other| other.symbol == symbol && other.left == *left && other.right == *right)
        .map_or(0, user_operator_oid)
}

/// A foreign object's options as the catalogs show them: `{name=value, ...}`.
pub(super) fn options_array(options: &[(String, String)]) -> Value {
    if options.is_empty() {
        return Value::Null;
    }
    let shown: Vec<String> = options
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    super::text_array(shown.iter().map(String::as_str))
}

/// The role that owns the foreign server `name`, when `ALTER SERVER` named one.
pub(crate) fn server_owner<'s>(snapshot: &'s CatalogSnapshot, name: &str) -> &'s str {
    let owner = snapshot.foreign_options_of(
        kind::OWNER,
        &crate::foreign_tables::mapping_object("server", name),
    );
    crate::foreign_tables::option(owner, "role").unwrap_or(&snapshot.user)
}

fn server_owner_oid(snapshot: &CatalogSnapshot, name: &str) -> u32 {
    super::server_relations::role_oid_of(snapshot, server_owner(snapshot, name))
}

/// A user mapping, as the catalogs show it.
pub(crate) struct UserMappingRow<'s> {
    pub(crate) oid: u32,
    pub(crate) server: &'s str,
    pub(crate) server_oid: u32,
    /// The mapped role; empty for `PUBLIC`.
    pub(crate) role: &'s str,
    pub(crate) user_oid: u32,
    pub(crate) options: &'s [(String, String)],
}

pub(crate) fn user_mappings(snapshot: &CatalogSnapshot) -> Vec<UserMappingRow<'_>> {
    snapshot
        .foreign_objects(kind::MAPPING)
        .filter_map(|(object, options)| {
            let (server, role) = object.split_once('\n')?;
            Some(UserMappingRow {
                oid: user_object_oid(USER_MAPPING_OIDS, object),
                server,
                server_oid: user_object_oid(FOREIGN_SERVER_OIDS, server),
                role,
                user_oid: if role.is_empty() {
                    0
                } else {
                    super::server_relations::role_oid_of(snapshot, role)
                },
                options,
            })
        })
        .collect()
}

fn user_object_oid(base: u32, text: &str) -> u32 {
    let hash = text.bytes().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    base + (hash & 0x00ff_ffff)
}

fn cast_rows(row: impl Fn() -> CatalogRow) -> Vec<Vec<Value>> {
    BUILT_IN_CASTS
        .iter()
        .chain(MORE_BUILT_IN_CASTS.iter())
        .enumerate()
        .map(|(index, (source, target, context, method))| {
            let context = match context {
                CastContext::Implicit => "i",
                CastContext::Assignment => "a",
                CastContext::Explicit => "e",
            };
            let method = match method {
                CastMethod::Function => "f",
                CastMethod::Binary => "b",
                CastMethod::InputOutput => "i",
            };
            row()
                .set("oid", Value::Oid(FIRST_CAST_OID + index as u32))
                .set("castsource", Value::Oid(*source))
                .set("casttarget", Value::Oid(*target))
                .set("castfunc", Value::Oid(0))
                .set("castcontext", Value::Text(context.to_owned()))
                .set("castmethod", Value::Text(method.to_owned()))
                .done()
        })
        .collect()
}

const STATISTICS_READER_ROLES: [&str; 2] = ["pg_read_all_stats", "pg_monitor"];
const HIDDEN_STATEMENT: &str = "<insufficient privilege>";

fn belongs_to_any(roles: &[crate::roles::StoredRole], user: &str, wanted: &[&str]) -> bool {
    let mut held: Vec<&str> = vec![user];
    let mut at = 0;
    while let Some(&name) = held.get(at) {
        if wanted.contains(&name) {
            return true;
        }
        for role in roles.iter().filter(|role| role.name == name) {
            for parent in &role.member_of {
                if !held.contains(&parent.as_str()) {
                    held.push(parent);
                }
            }
        }
        at += 1;
    }
    false
}

/// Whether the session's role is one of `wanted` or a member of one.
pub(crate) fn session_belongs_to_any(wanted: &[&str]) -> bool {
    let Some(role) = super::statement_settings().checked_role.clone() else {
        return true;
    };
    super::current_snapshot()
        .is_some_and(|snapshot| belongs_to_any(&snapshot.stored_roles, &role, wanted))
}

/// Whether the session's role reads what every session does.
pub(crate) fn sees_every_statement(snapshot: &CatalogSnapshot) -> bool {
    snapshot
        .settings
        .checked_role
        .as_deref()
        .is_none_or(|role| belongs_to_any(&snapshot.stored_roles, role, &STATISTICS_READER_ROLES))
}

fn statement_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let count = |count: u64| Value::BigInt(i64::try_from(count).unwrap_or(i64::MAX));
    let sees_every_statement = sees_every_statement(snapshot);
    crate::statement_statistics::statistics()
        .into_iter()
        .filter(|entry| entry.database == snapshot.database)
        .map(|entry| {
            let own = entry.user == snapshot.user;
            let user = if own {
                oids::SESSION_USER
            } else {
                crate::roles::role_oid(&entry.user)
            };
            let (query_id, query) = if own || sees_every_statement {
                (Value::BigInt(entry.query_id), Value::Text(entry.query))
            } else {
                (Value::Null, Value::Text(HIDDEN_STATEMENT.to_owned()))
            };
            CatalogRow::new(&STAT_STATEMENTS)
                .set("userid", Value::Oid(user))
                .set("dbid", Value::Oid(oids::DATABASE))
                .set("toplevel", Value::Boolean(true))
                .set("queryid", query_id)
                .set("query", query)
                .set("calls", count(entry.calls))
                .set("total_exec_time", Value::Double(entry.total_ms))
                .set("min_exec_time", Value::Double(entry.min_ms))
                .set("max_exec_time", Value::Double(entry.max_ms))
                .set("mean_exec_time", Value::Double(entry.mean_ms))
                .set("stddev_exec_time", Value::Double(entry.stddev_ms))
                .set("rows", count(entry.rows))
                .done()
        })
        .collect()
}

fn reset_statement_statistics(values: &[Value]) -> SqlResult<Value> {
    if values.len() > 3 {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            "pg_stat_statements_reset takes a user OID, a database OID and a query ID, all optional",
        ));
    }
    match values.get(2).and_then(Value::as_integer) {
        Some(query_id) if query_id != 0 => crate::statement_statistics::reset_query(query_id),
        _ => crate::statement_statistics::reset(),
    }
    Ok(Value::Text(String::new()))
}

fn table_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .relations
        .iter()
        .enumerate()
        .filter_map(|(at, entry)| {
            let table = entry.table()?;
            if snapshot.materialized_query(entry).is_some() {
                return None;
            }
            let has_indexes = !table.primary_key.is_empty() || !table.indexes.is_empty();
            let has_triggers = snapshot
                .triggers
                .iter()
                .any(|trigger| trigger.relation == at);
            Some(
                CatalogRow::new(&TABLES)
                    .set("schemaname", Value::Text(entry.schema.clone()))
                    .set("tablename", Value::Text(entry.name.clone()))
                    .set("tableowner", owner_of(snapshot, entry))
                    .set("hasindexes", Value::Boolean(has_indexes))
                    .set("hasrules", Value::Boolean(false))
                    .set("hastriggers", Value::Boolean(has_triggers))
                    .set(
                        "rowsecurity",
                        Value::Boolean(
                            crate::row_security::switch_state(&snapshot.access, &entry.internal)
                                .is_ok_and(|switch| switch.enabled),
                        ),
                    )
                    .done(),
            )
        })
        .collect()
}

fn event_trigger_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    const FIRST_EVENT_TRIGGER_OID: u32 = 17_000;
    let mut rows: Vec<&Vec<(String, Value)>> = snapshot.event_triggers.iter().collect();
    rows.sort_by_key(|row| field(row, "name"));
    rows.into_iter()
        .enumerate()
        .map(|(at, row)| {
            let function = field(row, "function");
            let (schema, name) = match function.split_once('.') {
                Some((schema, name)) => (Some(schema.to_owned()), name.to_owned()),
                None => (None, function.clone()),
            };
            let function_oid = snapshot
                .routines
                .iter()
                .find(|routine| {
                    routine.name == name
                        && schema
                            .as_ref()
                            .is_none_or(|schema| *schema == routine.schema)
                        && routine.definition.returns
                            == crate::routines::RoutineReturns::One(
                                crate::routines::ReturnType::EventTrigger,
                            )
                })
                .map_or(0, |routine| routine.oid);
            let tags: Vec<Value> = field(row, "tags")
                .split(',')
                .filter(|tag| !tag.is_empty())
                .map(|tag| Value::Text(tag.to_owned()))
                .collect();
            CatalogRow::new(&EVENT_TRIGGER)
                .set(
                    "oid",
                    Value::Oid(FIRST_EVENT_TRIGGER_OID + u32::try_from(at).unwrap_or(0)),
                )
                .set("evtname", Value::Text(field(row, "name")))
                .set("evtevent", Value::Text(field(row, "event")))
                .set("evtowner", Value::Oid(oids::SESSION_USER))
                .set("evtfoid", Value::Oid(function_oid))
                .set("evtenabled", Value::Text(field(row, "enabled")))
                .set(
                    "evttags",
                    if tags.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(Box::new(crate::arrays::ArrayValue::new(
                            ArrayElement::Text,
                            tags,
                        )))
                    },
                )
                .done()
        })
        .collect()
}

fn statistics_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let texts = |items: &[String]| {
        if items.is_empty() {
            return Value::Null;
        }
        Value::Array(Box::new(crate::arrays::ArrayValue::new(
            ArrayElement::Text,
            items.iter().cloned().map(Value::Text).collect(),
        )))
    };
    let reals = |items: &[f32]| {
        if items.is_empty() {
            return Value::Null;
        }
        Value::Array(Box::new(crate::arrays::ArrayValue::new(
            ArrayElement::Real,
            items.iter().map(|item| Value::Real(*item)).collect(),
        )))
    };
    let mut rows = Vec::new();
    for entry in &snapshot.relations {
        let Some(table) = entry.table() else {
            continue;
        };
        let Some(columns) = snapshot.column_statistics.get(&table.name) else {
            continue;
        };
        for column in &table.columns {
            let Some(statistics) = columns.iter().find(|found| found.column == column.name) else {
                continue;
            };
            let frequencies = if statistics.most_common_frequencies.is_empty() {
                Value::Null
            } else {
                Value::Array(Box::new(crate::arrays::ArrayValue::new(
                    ArrayElement::Real,
                    statistics
                        .most_common_frequencies
                        .iter()
                        .map(|frequency| Value::Real(*frequency))
                        .collect(),
                )))
            };
            rows.push(
                CatalogRow::new(&STATS)
                    .set("schemaname", Value::Text(entry.schema.clone()))
                    .set("tablename", Value::Text(entry.name.clone()))
                    .set("attname", Value::Text(column.name.clone()))
                    .set("inherited", Value::Boolean(false))
                    .set("null_frac", Value::Real(statistics.null_fraction))
                    .set("avg_width", Value::Integer(statistics.average_width))
                    .set("n_distinct", Value::Real(statistics.distinct))
                    .set("most_common_vals", texts(&statistics.most_common_values))
                    .set("most_common_freqs", frequencies)
                    .set("histogram_bounds", texts(&statistics.histogram_bounds))
                    .set(
                        "correlation",
                        statistics.correlation.map_or(Value::Null, Value::Real),
                    )
                    .set("most_common_elems", texts(&statistics.elements.common))
                    .set(
                        "most_common_elem_freqs",
                        reals(&statistics.elements.frequencies),
                    )
                    .set(
                        "elem_count_histogram",
                        reals(&statistics.elements.count_histogram),
                    )
                    .done(),
            );
        }
    }
    rows
}

fn view_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .relations
        .iter()
        .filter_map(|entry| match &entry.source {
            super::snapshot::RelationSource::View(view) => Some(
                CatalogRow::new(&VIEWS)
                    .set("schemaname", Value::Text(entry.schema.clone()))
                    .set("viewname", Value::Text(entry.name.clone()))
                    .set("viewowner", owner_of(snapshot, entry))
                    .set(
                        "definition",
                        view.shown_query()
                            .map_or(Value::Null, |query| Value::Text(query.to_owned())),
                    )
                    .done(),
            ),
            _ => None,
        })
        .collect()
}

fn materialized_view_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .relations
        .iter()
        .filter_map(|entry| {
            let query = snapshot.materialized_query(entry)?;
            let table = entry.table()?;
            Some(
                CatalogRow::new(&MATVIEWS)
                    .set("schemaname", Value::Text(entry.schema.clone()))
                    .set("matviewname", Value::Text(entry.name.clone()))
                    .set("matviewowner", owner_of(snapshot, entry))
                    .set("hasindexes", Value::Boolean(!table.indexes.is_empty()))
                    .set("ispopulated", Value::Boolean(snapshot.is_populated(entry)))
                    .set("definition", Value::Text(query.to_owned()))
                    .done(),
            )
        })
        .collect()
}

fn sequence_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .relations
        .iter()
        .filter_map(|entry| match &entry.source {
            super::snapshot::RelationSource::Sequence(sequence) => {
                let type_oid = oids::type_oid(sequence.sql_type);
                Some(
                    CatalogRow::new(&SEQUENCES)
                        .set("schemaname", Value::Text(entry.schema.clone()))
                        .set("sequencename", Value::Text(entry.name.clone()))
                        .set("sequenceowner", owner_of(snapshot, entry))
                        .set(
                            "data_type",
                            Value::Reg(Box::new(RegValue {
                                kind: RegKind::Type,
                                oid: type_oid,
                                name: oids::format_type(type_oid, None),
                            })),
                        )
                        .set("start_value", Value::BigInt(sequence.start))
                        .set("min_value", Value::BigInt(sequence.min))
                        .set("max_value", Value::BigInt(sequence.max))
                        .set("increment_by", Value::BigInt(sequence.increment))
                        .set("cycle", Value::Boolean(sequence.cycle))
                        .set("cache_size", Value::BigInt(sequence.cache))
                        .set(
                            "last_value",
                            if sequence.is_called {
                                Value::BigInt(sequence.last_value)
                            } else {
                                Value::Null
                            },
                        )
                        .done(),
                )
            }
            _ => None,
        })
        .collect()
}

/// The result type of an administration function, if `name` is one.
pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    Some(match name {
        "has_database_privilege"
        | "has_schema_privilege"
        | "has_table_privilege"
        | "has_sequence_privilege"
        | "has_function_privilege"
        | "has_column_privilege"
        | "has_tablespace_privilege"
        | "has_type_privilege"
        | "has_foreign_data_wrapper_privilege"
        | "has_server_privilege"
        | "has_language_privilege"
        | "has_largeobject_privilege"
        | "has_parameter_privilege"
        | "has_any_column_privilege"
        | "pg_has_role"
        | "pg_is_in_recovery"
        | "pg_cancel_backend"
        | "pg_terminate_backend" => SqlType::Boolean,
        "pg_backend_pid" | crate::event_triggers::TABLE_REWRITE_REASON => SqlType::Integer,
        crate::event_triggers::TABLE_REWRITE_OID => SqlType::Catalog(super::CatalogType::Oid),
        "pg_stat_statements_reset" => SqlType::VOID,
        "pg_postmaster_start_time" | "pg_conf_load_time" => STAMP,
        "pg_size_pretty" | "pg_tablespace_location" | "current_query" => SqlType::Text,
        "pg_database_size"
        | "pg_total_relation_size"
        | "pg_relation_size"
        | "pg_table_size"
        | "pg_indexes_size"
        | "pg_tablespace_size" => SqlType::BigInt,
        _ => return None,
    })
}

fn half_rounded(size: i64) -> i64 {
    (size + if size < 0 { -1 } else { 1 }) / 2
}

fn size_pretty(bytes: i64) -> String {
    const LIMIT: u64 = 10 * 1024;
    const DOUBLE_LIMIT: u64 = LIMIT * 2 - 1;
    if bytes.unsigned_abs() < LIMIT {
        return format!("{bytes} bytes");
    }
    let mut size = bytes >> 9;
    for unit in ["kB", "MB", "GB", "TB"] {
        if size.unsigned_abs() < DOUBLE_LIMIT {
            return format!("{} {unit}", half_rounded(size));
        }
        size >>= 10;
    }
    format!("{} PB", half_rounded(size))
}

/// The value of an administration function, if `name` is one.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let result_type = result_type(name)?;
    if name == "pg_stat_statements_reset" {
        return Some(reset_statement_statistics(values));
    }
    if values.iter().any(Value::is_null) && name != "pg_size_pretty" {
        return Some(Ok(Value::Null));
    }
    if super::privilege_inquiry::is_inquiry(name) {
        return Some(super::privilege_inquiry::function(name, values));
    }
    Some(match name {
        "pg_cancel_backend" | "pg_terminate_backend" => {
            let Some(pid) = values.first().and_then(Value::as_integer) else {
                return Some(Err(SqlError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("{name} takes a process id"),
                )));
            };
            let pid = i32::try_from(pid).unwrap_or(i32::MAX);
            crate::session_activity::signal(
                pid,
                name == "pg_terminate_backend",
                &session_user_name(),
                snapshot::session_is_superuser(),
            )
            .map(Value::Boolean)
        }
        "pg_is_in_recovery" => Ok(Value::Boolean(false)),
        crate::event_triggers::TABLE_REWRITE_OID | crate::event_triggers::TABLE_REWRITE_REASON => {
            crate::event_triggers::table_rewrite_value(name)
        }
        "pg_backend_pid" => Ok(Value::Integer(
            snapshot::statement_settings().transaction.backend_pid(),
        )),
        "pg_postmaster_start_time" | "pg_conf_load_time" => Ok(started_at().clone()),
        "pg_tablespace_location" => Ok(Value::Text(String::new())),
        "current_query" => Ok(crate::current_query::current().map_or(Value::Null, Value::Text)),
        "pg_size_pretty" => match values {
            [Value::Null] => Ok(Value::Null),
            [value] => match value.as_integer() {
                Some(bytes) => Ok(Value::Text(size_pretty(bytes))),
                None => Err(SqlError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    "pg_size_pretty takes a bigint",
                )),
            },
            _ => Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "pg_size_pretty takes one argument",
            )),
        },
        _ if result_type == SqlType::BigInt => Ok(Value::BigInt(0)),
        _ => Ok(Value::Boolean(true)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(name: &str, member_of: &[&str]) -> crate::roles::StoredRole {
        crate::roles::StoredRole {
            name: name.to_owned(),
            login: true,
            superuser: false,
            create_database: false,
            bypass_row_security: false,
            scram_verifier: None,
            member_of: member_of
                .iter()
                .map(|parent| (*parent).to_owned())
                .collect(),
        }
    }

    #[test]
    fn statistics_readers_are_found_through_nested_and_circular_memberships() {
        let roles = [
            role("alice", &["staff"]),
            role("staff", &["pg_monitor", "alice"]),
            role("bob", &["clerks"]),
            role("clerks", &["bob"]),
        ];
        assert!(belongs_to_any(&roles, "alice", &STATISTICS_READER_ROLES));
        assert!(belongs_to_any(&roles, "staff", &STATISTICS_READER_ROLES));
        assert!(!belongs_to_any(&roles, "bob", &STATISTICS_READER_ROLES));
        assert!(!belongs_to_any(&roles, "nobody", &STATISTICS_READER_ROLES));
        assert!(belongs_to_any(
            &roles,
            "pg_read_all_stats",
            &STATISTICS_READER_ROLES
        ));
    }

    #[test]
    fn sizes_print_like_pg_size_pretty() {
        assert_eq!(size_pretty(0), "0 bytes");
        assert_eq!(size_pretty(10_239), "10239 bytes");
        assert_eq!(size_pretty(10_240), "10 kB");
        assert_eq!(size_pretty(1_048_576 * 15), "15 MB");
        assert_eq!(size_pretty(-20_480), "-20 kB");
    }

    #[test]
    fn every_relation_has_a_unique_name_and_oid() {
        let mut names: Vec<&str> = MonitoringRelation::ALL
            .iter()
            .map(|relation| relation.name())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), MonitoringRelation::ALL.len());
        let mut oids: Vec<u32> = MonitoringRelation::ALL
            .iter()
            .map(|relation| relation.oid())
            .collect();
        oids.sort_unstable();
        oids.dedup();
        assert_eq!(oids.len(), MonitoringRelation::ALL.len());
    }

    #[test]
    fn privilege_inquiries_need_the_catalog_and_unknowns_are_none() {
        assert_eq!(
            function(
                "has_tablespace_privilege",
                &[
                    Value::Text("pg_default".to_owned()),
                    Value::Text("CREATE".to_owned())
                ]
            )
            .map(|answer| answer.map_err(|error| error.state())),
            Some(Err(SqlState::FEATURE_NOT_SUPPORTED))
        );
        assert!(function("not_a_function", &[]).is_none());
        assert_eq!(
            function("pg_is_in_recovery", &[]).map(Result::ok),
            Some(Some(Value::Boolean(false)))
        );
    }
}
