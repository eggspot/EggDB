//! EggDB's SQL core: the PostgreSQL, MySQL, SQLite, Oracle and SQL Server (Transact-SQL)
//! dialects on any ordered key-value store.
//!
//! [`Session`] runs SQL text, statement by statement, over a [`KeyValueStore`]: one writer
//! and snapshot readers over byte-string keys in order, which `eggdb::Database` provides. The
//! catalog and every table live in that store's key space under a reserved prefix, rows keyed
//! by an order-preserving encoding of their primary key, so the engine's transactions, crash
//! safety and backups cover SQL data as they cover every other key.
//!
//! These are the first parts of the SQL core: tables with primary keys, `INSERT`, `SELECT`
//! with `WHERE`, inner, left, right, full and cross joins, subqueries, `WITH` queries and set
//! operations, `GROUP BY` with `count`, `sum`, `avg`, `min` and
//! `max`, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`, `UPDATE`, `DELETE`,
//! transaction blocks, `COPY ... FROM STDIN` and `COPY ... TO STDOUT` in the text, CSV and
//! binary formats, and the integer, floating-point, exact `numeric`, boolean, text,
//! `character(n)`, `bytea`, `uuid`, `date`, `time`, `timetz`, `timestamp`, `timestamptz`,
//! `interval`, `json` and `jsonb` types. Everything
//! else answers SQLSTATE `0A000` (feature not supported). The guide is `docs/sql.md` in the
//! repository.

pub mod activity;
pub mod api_keys;
pub mod audit_events;
mod admission;
mod advisory_locks;
mod attached;
mod aggregate;
mod alter;
mod array_dimensions;
mod arrays;
mod ast;
mod bivariate_aggregates;
mod bulk_load;
mod bytea;
mod cancel;
mod capture_history;
mod catalog;
pub mod cdc;
pub mod mfa;
mod commit_signal;
pub mod multi_primary;
pub mod placement;
pub mod sync_tables;
mod citext;
mod assigned_parts;
mod assigned_rows;
mod column_privileges;
mod comments;
mod conflict_resolution;
mod console;
mod constraints;
mod coordination;
mod copy;
mod create_table_as;
mod create_table_like;
mod datetime;
mod deferred_checks;
mod destructive;
mod calendar_cards;
mod dicom;
mod distributed;
mod workload_queues;
mod geotiff;
mod dml_row_limit;
mod dialect;
mod dump;
mod foreign_expressions;
mod encoding;
mod encoding_functions;
mod enums;
mod error;
mod event_triggers;
mod eval;
mod expression_walk;
mod execute;
mod explain;
mod foreign;
mod delimited_files;
mod foreign_tables;
mod foreign_writes;
mod remote_links;
mod foreign_pushdown;
mod collations;
mod column_lineage;
mod compiled_filter;
mod fuzzy_functions;
mod diagnostics;
mod page_inspection;
mod pg_objects;
mod user_aggregates;
mod user_expressions;
mod large_objects;
mod contrib_types;
mod cube;
mod intarray;
mod isn;
mod ltree;
mod double_metaphone;
mod pgcrypto;
mod unaccent;
mod uuid_ossp;
mod generated_columns;
#[cfg(test)]
mod generated_columns_tests;
#[cfg(test)]
mod conformance_tests;
mod geo_functions;
mod grouping_sets;
mod hash_index;
mod hierarchy;
mod hstore;
mod log_functions;
mod log_positions;
pub mod logical_decoding;
mod test_decoding;
mod transaction_ids;
mod vector_type;
mod sqlserver_hierarchy;
mod sqlserver_spatial;
mod sqlite_fts;
mod hstore_functions;
mod hyperloglog;
mod hypothetical_set;
mod exclusion;
mod index_expressions;
mod index_projection;
mod indexes;
mod inverted_index;
mod online_rebuild;
mod operator_classes;
mod operator_functions;
mod hash_functions;
mod type_functions;
mod ordered_labels;
mod table_settings;
#[cfg(test)]
mod index_methods_tests;
mod information_schema;
mod inheritance;
mod interval;
mod interval_style;
mod date_style;
pub mod jobs;
mod join;
mod join_groups;
mod joined_dml;
pub mod json;
mod json_functions;
mod json_path;
mod json_to_record;
mod jsonlogic;
mod learning;
mod ledger;
mod lexer;
mod md5;
mod memory;
mod merge;
mod migration;
mod multitable_insert;
mod mysql_catalog;
mod mysql_date_functions;
mod mysql_date_parts;
mod mysql_errors;
mod mysql_named_locks;
mod mysql_set;
mod mysql_spatial;
mod mysql_variables;
mod name_resolution;
mod wasm_routines;
mod script_routines;
#[cfg(test)]
mod script_routines_tests;
mod current_query;
mod current_row;
mod native_functions;
mod image_metadata;
mod netcdf;
mod orc;
mod timescale;
mod ai_memory;
mod features;
mod pipelines;
mod secrets;
mod temporal_tables;
mod finance;
mod cleanroom;
mod metering;
mod compliance;
mod marketplace;
mod spreadsheet;
mod sheets;
mod streams;
mod row_pattern;
mod etl;
mod app_tokens;
mod app_auth;
mod webauthn;
mod shredding;
mod iot;
mod modbus;
mod remote_models;
mod advisor;
mod routing;
mod pgrouting;
mod report_pdf;
mod zarr;
mod geometry_type;
mod sqlserver_security;
mod sqlserver_ddl_triggers;
mod sqlserver_partitions;
mod oracle_system_triggers;
mod blosc;
mod new_files;
mod file_readers;
mod not_null_constraints;
mod notifications;
mod numeric;
mod on_update_timestamps;
mod oracle_collections;
mod oracle_conversion;
mod oracle_date_functions;
mod oracle_date_language;
mod oracle_datetime;
mod oracle_dictionary;
mod oracle_errors;
mod oracle_functions;
mod oracle_intervals;
mod oracle_keep;
mod oracle_listagg;
mod oracle_nls;
mod oracle_number_model;
mod oracle_numerals;
mod oracle_more_packages;
mod oracle_packages;
mod oracle_regexp;
mod output_into;
mod parser;
mod partition_alter;
mod partition_interval;
mod partition_ddl;
mod partition_dml;
mod partition_indexes;
mod partition_selection;
mod partitions;
mod pg_binary;
mod pg_catalog;
mod pg_format;
mod pg_keywords;
mod plan;
mod plan_cache;
mod plpgsql;
mod plsql;
mod portals;
mod incremental_joins;
mod incremental_views;
mod invisible_columns;
mod privacy;
mod property_graphs;
mod pushdown;
mod query_functions;
mod random;
mod ranges;
mod records;
mod replication_messages;
mod replication_origins;
mod replication_slots;
mod regex;
mod regexp_functions;
mod relations;
pub mod reports;
mod restore;
mod restore_points;
mod result_row_cap;
mod retention;
mod extended_statistics;
mod join_order;
mod roles;
mod row_locks;
mod routine_settings;
mod routines;
mod row_security;
mod row_stream;
mod row_values;
mod row_versions;
mod schema;
mod schemas;
mod search_cycle;
mod sequences;
mod server_files;
mod server_functions;
mod served_databases;
mod session;
pub mod session_activity;
mod progress;
pub mod session_views;
pub mod sign_in_rules;
mod set_operations;
mod set_returning;
mod renamed_objects;
mod set_constraints;
mod settings;
mod sparkplug;
mod opcua;
mod fhir;
mod sql_json;
mod sql_json_constructors;
mod sqlite_datetime;
mod sqlite_errors;
mod sqlite_functions;
mod sqlite_schema_text;
mod sqlserver_catalog;
mod sqlserver_conversion;
mod sqlserver_errors;
mod sqlserver_format;
mod sqlserver_functions;
mod sqlserver_numbers;
mod sqlserver_strings;
mod sqlserver_types;
mod square_root;
mod masking;
mod materialized_views;
mod math_functions;
mod mysql_strings;
mod mysql_json;
mod vendor_scalars;
mod pg_administration;
mod stack_depth;
mod dictionaries;
mod xsd;
mod standards;
pub mod statement_statistics;
mod standards_build;
mod statement_image;
mod statistical_aggregates;
mod column_statistics;
mod statistics;
mod statistics_functions;
mod step_times;
mod store;
mod stored_expressions;
mod exported_snapshots;
mod extension_functions;
mod extensions;
mod remote_queries;
mod ssl_information;
mod storage_statistics;
mod tablefunc;
mod wal_inspection;
mod seg;
mod xml2;
mod synonyms;
mod undo_marks;
mod sqlite_math;
mod sqlite_json;
mod string_functions;
mod subquery;
mod table_variables;
mod system_columns;
mod temp_tables;
mod temporal;
mod tdigest;
mod temporary;
mod tenancy;
mod mysql_fulltext;
mod sqlserver_fulltext;
mod table_sample;
mod text_search;
mod bit_strings;
mod geometric_operators;
mod geometric_types;
mod money;
mod network_types;
mod text_types;
mod postgresql_settings;
mod publications;
mod text_search_catalog;
mod time_zones;
mod top_n;
mod triggers;
mod tsql;
mod truncate;
mod type_affinity;
mod types;
mod typing;
mod updatable_views;
mod usage_counters;
mod usage_functions;
mod user_types;
mod vector;
mod vector_functions;
mod views;
mod visible_tables;
mod window;
mod with_statement;

#[cfg(test)]
mod arrays_tests;
#[cfg(test)]
mod contrib_extension_tests;
#[cfg(test)]
mod extension_tests;
#[cfg(test)]
mod large_object_tests;
#[cfg(test)]
mod pg_object_tests;
#[cfg(test)]
mod user_aggregates_tests;
#[cfg(test)]
mod batch_logic_tests;
#[cfg(test)]
mod bulk_load_tests;
#[cfg(test)]
mod citext_tests;
#[cfg(test)]
mod multi_primary_tests;
#[cfg(test)]
mod placement_tests;
#[cfg(test)]
mod constraint_tests;
#[cfg(test)]
mod copy_tests;
#[cfg(test)]
mod correctness;
#[cfg(test)]
mod create_table_as_tests;
#[cfg(test)]
mod create_table_options_tests;
#[cfg(test)]
mod destructive_tests;
#[cfg(test)]
mod dialect_plan_tests;
#[cfg(test)]
mod distinct_on_and_natural_join_tests;
#[cfg(test)]
mod engine_limits_tests;
#[cfg(test)]
mod geo_tests;
#[cfg(test)]
mod grouping_sets_tests;
#[cfg(test)]
mod hierarchy_tests;
#[cfg(test)]
mod implicit_transaction_tests;
#[cfg(test)]
mod index_tests;
#[cfg(test)]
mod index_expression_tests;
#[cfg(test)]
mod deferrable_key_tests;
#[cfg(test)]
mod postgresql_18_constraint_tests;
#[cfg(test)]
mod postgresql_settings_tests;
#[cfg(test)]
mod stored_expression_tests;
#[cfg(test)]
mod server_view_tests;
#[cfg(test)]
mod view_option_tests;
#[cfg(test)]
mod changed_rows_tests;
#[cfg(test)]
mod current_row_tests;
#[cfg(test)]
mod column_list_tests;
#[cfg(test)]
mod join_group_tests;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod insert_select_tests;
#[cfg(test)]
mod joined_dml_tests;
#[cfg(test)]
mod json_path_tests;
#[cfg(test)]
mod lateral_tests;
#[cfg(test)]
mod masking_tests;
#[cfg(test)]
mod materialized_view_tests;
#[cfg(test)]
mod memory_store;
#[cfg(test)]
mod migration_tool_tests;
#[cfg(test)]
mod multitable_insert_tests;
#[cfg(test)]
mod one_statement_tests;
#[cfg(test)]
mod oracle_analytic_tests;
#[cfg(test)]
mod oracle_tests;
#[cfg(test)]
mod output_into_tests;
#[cfg(test)]
mod asof_tests;
#[cfg(test)]
mod inheritance_tests;
#[cfg(test)]
mod partition_alter_tests;
#[cfg(test)]
mod partition_selection_tests;
#[cfg(test)]
mod partition_tests;
#[cfg(test)]
mod read_only_transaction_tests;
#[cfg(test)]
mod regex_tests;
#[cfg(test)]
mod savepoint_tests;
#[cfg(test)]
mod schema_tests;
#[cfg(test)]
mod search_cycle_tests;
#[cfg(test)]
mod select_into_tests;
#[cfg(test)]
mod set_returning_tests;
#[cfg(test)]
mod sql_json_tests;
#[cfg(test)]
mod sql_speed_tests;
#[cfg(test)]
mod sqlserver_tests;
#[cfg(test)]
mod statement_rollback_tests;
#[cfg(test)]
mod subquery_tests;
#[cfg(test)]
mod table_ddl_tests;
#[cfg(test)]
mod xml_table_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod time_series_tests;
#[cfg(test)]
mod top_n_tests;
#[cfg(test)]
mod transaction_settings_tests;
#[cfg(test)]
mod type_affinity_tests;
#[cfg(test)]
mod upsert_tests;
#[cfg(test)]
mod user_type_tests;
#[cfg(test)]
mod vector_tests;
#[cfg(test)]
mod view_change_tests;
#[cfg(test)]
mod visible_tables_tests;
#[cfg(test)]
mod visible_writes_tests;
#[cfg(test)]
mod window_tests;
#[cfg(test)]
mod with_statement_tests;
mod xml_functions;
mod xml_mapping;
mod xml_path;

pub use mysql_spatial::mysql_geometry_bytes;
pub use opcua::opcua_data_value_prefix;
pub use arrays::{ArrayElement, ArrayValue};
pub use bulk_load::{
    BcpCharacterReader, BcpFileFormat, BcpFileReader, BcpFileWriter, BcpFormat, BcpTableWritten,
    BcpTerminators, BcpUnicodeInput, BulkColumn, BulkRows, write_bcp_table,
};
pub use cancel::CancelSignal;
pub use publications::PublicationFilter;
pub use log_functions::SYSTEM_IDENTIFIER;
pub use replication_slots::SlotUse;
pub use restore_points::restore_point_key;
use session::server_actions;
pub use copy::{CopyChannel, CopyFormat, CopyStart};
pub use destructive::{
    DestructiveKind, DestructivePart, DestructiveStatement, destructive_statement,
};
pub use dialect::Dialect;
pub use dump::{DumpReport, dump_sql, dump_sql_with_statistics, is_sql_key};
pub use eggdb_auth::scram::{ScramParts, parse_scram_verifier};
pub use enums::EnumValue;
pub use error::{SqlError, SqlResult, SqlState};
pub use commit_signal::{commit_generation, wait_for_commit};
pub use delimited_files::read_delimited_rows;
pub use foreign::{
    ForeignFailure, ForeignRequest, ForeignSource, RemoteCanceller, RemoteConnection, RemoteConnector, RemoteFailure,
    RemoteNotification, RemoteRequest, RemoteResult, rows_as_objects, set_foreign_source, set_remote_connector,
};
pub use remote_models::{ModelProvider, ModelRequest, set_model_provider};
pub use hstore::HstoreValue;
pub use indexes::IndexCheck;
pub use interval::{Interval, IntervalFields};
pub use memory::{MAX_ROW_BYTES, MAX_VALUE_BYTES, held_row_bytes};
pub use mysql_errors::Warning;
pub use native_functions::{
    NativeAggregate, NativeAggregateState, NativeFunction, NativeFunctions, with_native_functions,
};
pub use new_files::{FileFacts, FileReader, NewFileWriter};
pub use mysql_variables::MYSQL_COMPATIBLE_VERSION;
pub use notifications::Notification;
pub use numeric::Numeric;
pub use parser::{
    ORACLE_COMPATIBLE_VERSION, SQLITE_COMPATIBLE_VERSION, SQLSERVER_COMPATIBLE_VERSION,
};
pub use copy::{ClientEncoding, MySqlCharacterSet};
pub use pg_binary::{decode_pg_binary_text, encode_pg_binary};
pub use pg_objects::{TsqlEndpoint, started_tsql_endpoints};
pub use pg_catalog::{CatalogType, RegKind, RegValue, type_oid};
pub use plsql::ServerOutputReader;
pub use random::{RandomSource, set_random_source};
pub use ranges::{RangeBound, RangeBounds, RangeValue};
pub use records::RecordValue;
pub use regex::{regex_captures, regex_matches_with_flags};
pub use relations::{EXACT_ROW_COUNT_UP_TO, Relation, RelationKind, find_relation};
pub use restore::{
    Consequence, IgnoredMetaCommand, IgnoredStatements, IncludeBase, IncludeOpener, IncludeRequest,
    KnownDifference, MAX_LISTED, RestoreError, RestoreOptions, RestoreProgress, RestoreReport,
    ServerOutputSetting, SkippedObject, SqlPlusCommand, SqlPlusScript, SqlPlusStep, SqlServerBatch,
    TableRows, restore_dump, sqlserver_batches, starts_plsql_unit,
};
pub use roles::{ProtocolAccess, StoredRole, failed_sign_in_delay, login_verifier, protocol_access, stored_role, stored_roles};
pub use schema::{
    ColumnGeneration, ColumnSchema, IndexColumnOrder, IndexSchema, TableSchema, ViewColumnSchema,
    ViewSchema, quoted,
};
pub use served_databases::{
    DatabaseDirectory, FixedDatabases, ServedDatabaseError, ServedDatabases, is_valid_database_name,
};
pub use session::database_switch::DatabaseSwitch;
pub use session::{
    IdleLimit,
    BatchStep, InfoMessage, NamedParameter, OneStatementError, OneStatementRefusal, OutputColumn,
    Parameter, ParameterDeclaration, PlsqlParameter, PlsqlProcedure, PreparedStatement,
    QueryResult, Session, StatementDescription, StoredProcedure, TransactionStatus,
    take_notices_before_error,
};
pub use settings::POSTGRESQL_COMPATIBLE_VERSION;
pub use sqlite_errors::sqlite_result_code_name;
pub use sqlserver_catalog::is_catalog_procedure;
pub use stack_depth::{SESSION_STACK_BYTES, set_thread_stack_size};
pub use session::freshness::{Freshness, set_replication_hooks};
pub use session::switchover::set_switchover_hook;
pub use session::shard_move::{set_database_move_hook, set_shard_move_hook, set_tenant_move_hook};
pub use attached::{AttachReader, set_attach_reader};
pub use store::{
    ChangedKeys, ConcurrentIsolation, ConcurrentWrite, PreparedTransactionInfo, EntryVisitor, KeyValueRead, KeyValueStore, KeyValueWrite, PageLookups, CacheSummary, ScanDirection,
    SnapshotHandle, StoreBackup, StoreCompaction, StoreFailure,
};
pub use time_zones::TimeZone;
pub use type_affinity::TypeAffinity;
pub use types::{DefinedKind, DefinedType, DefinedValue, NumericModifier, SqlType, Value};
pub use visible_tables::{
    OutsideLink, OutsideLinkKind, UnknownTableName, UnservableColumnList, VisibleRead,
    VisibleTables, VisibleWrite,
};

/// The first bytes of every key that SQL keeps in a database: the catalog and every table's
/// rows. Other keys of the same database never start with them unless written there on
/// purpose.
pub const RESERVED_KEY_PREFIX: &[u8] = encoding::NAMESPACE;
