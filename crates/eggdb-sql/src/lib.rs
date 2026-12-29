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
mod admission;
mod advisor;
mod advisory_locks;
mod aggregate;
mod ai_memory;
mod alter;
pub mod api_keys;
mod app_auth;
mod app_tokens;
mod array_dimensions;
mod arrays;
mod assigned_parts;
mod assigned_rows;
mod ast;
mod attached;
pub mod audit_events;
mod bit_strings;
mod bivariate_aggregates;
mod blosc;
mod bulk_load;
mod bytea;
mod calendar_cards;
mod cancel;
mod capture_history;
mod catalog;
pub mod cdc;
mod citext;
mod cleanroom;
mod collations;
mod column_encryption;
#[cfg(test)]
mod column_encryption_tests;
mod column_lineage;
mod column_privileges;
mod column_statistics;
mod comments;
mod commit_signal;
mod compiled_filter;
mod compliance;
mod conflict_resolution;
#[cfg(test)]
mod conformance_tests;
mod console;
mod constraints;
mod contrib_types;
mod coordination;
mod copy;
mod create_table_as;
mod create_table_like;
mod cube;
mod current_query;
mod current_row;
mod date_style;
mod datetime;
mod deferred_checks;
mod delimited_files;
mod destructive;
mod diagnostics;
mod dialect;
mod dicom;
mod dictionaries;
mod distributed;
mod dml_row_limit;
mod double_metaphone;
mod dump;
mod encoding;
mod encoding_functions;
mod encryption_commands;
mod enums;
mod error;
mod etl;
mod eval;
mod event_triggers;
mod exclusion;
mod execute;
mod explain;
mod exported_snapshots;
mod expression_walk;
mod extended_statistics;
mod extension_functions;
mod extension_indexes;
mod extension_protocols;
mod extensions;
mod features;
mod fhir;
mod file_readers;
mod finance;
mod foreign;
mod foreign_expressions;
mod foreign_pushdown;
mod foreign_tables;
mod foreign_writes;
mod fuzzy_functions;
mod generated_columns;
#[cfg(test)]
mod generated_columns_tests;
mod geo_functions;
mod geometric_operators;
mod geometric_types;
mod geometry_type;
mod geotiff;
mod grouping_sets;
mod hash_functions;
mod hash_index;
mod hierarchy;
mod hstore;
mod hstore_functions;
mod hyperloglog;
mod hypothetical_set;
mod image_metadata;
mod incremental_joins;
mod incremental_views;
mod index_expressions;
#[cfg(test)]
mod index_methods_tests;
mod index_projection;
mod indexes;
mod information_schema;
mod inheritance;
mod intarray;
mod interval;
mod interval_style;
mod inverted_index;
mod invisible_columns;
mod iot;
mod isn;
pub mod jobs;
mod join;
mod join_groups;
mod join_order;
mod joined_dml;
pub mod json;
mod json_functions;
mod json_path;
mod json_to_record;
mod jsonlogic;
mod key_ring;
mod key_vault;
mod large_objects;
mod learning;
mod ledger;
mod lexer;
mod log_functions;
mod log_positions;
pub mod logical_decoding;
mod ltree;
mod marketplace;
mod masked_outputs;
mod masking;
mod materialized_views;
mod math_functions;
mod md5;
mod memory;
mod merge;
mod metering;
pub mod mfa;
mod migration;
mod modbus;
mod money;
pub mod multi_primary;
mod multitable_insert;
mod mysql_catalog;
mod mysql_date_functions;
mod mysql_date_parts;
mod mysql_encryption;
mod mysql_errors;
mod mysql_fulltext;
mod mysql_json;
mod mysql_named_locks;
mod mysql_set;
mod mysql_spatial;
mod mysql_strings;
mod mysql_variables;
mod name_resolution;
mod native_functions;
mod native_tables;
mod netcdf;
mod network_types;
mod new_files;
mod not_null_constraints;
mod notifications;
mod numeric;
mod on_update_timestamps;
mod online_rebuild;
mod opcua;
mod operator_classes;
mod operator_functions;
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
mod oracle_more_packages;
mod oracle_nls;
mod oracle_number_model;
mod oracle_numerals;
mod oracle_packages;
mod oracle_regexp;
mod oracle_system_triggers;
mod orc;
mod ordered_labels;
mod output_into;
mod page_inspection;
mod parser;
mod partition_alter;
mod partition_ddl;
mod partition_dml;
mod partition_indexes;
mod partition_interval;
mod partition_selection;
mod partitions;
mod pg_administration;
mod pg_binary;
mod pg_catalog;
mod pg_format;
mod pg_keywords;
mod pg_objects;
mod pgcrypto;
mod pgrouting;
mod pipelines;
pub mod placement;
mod plan;
mod plan_cache;
mod plpgsql;
mod plsql;
mod portals;
mod postgresql_settings;
mod privacy;
mod progress;
mod property_graphs;
mod publications;
mod pushdown;
mod query_functions;
mod random;
mod ranges;
mod records;
mod redaction;
mod regex;
mod regexp_functions;
mod relations;
mod remote_links;
mod remote_models;
mod remote_queries;
mod renamed_objects;
mod replication_messages;
mod replication_origins;
mod replication_slots;
mod report_pdf;
pub mod reports;
mod restore;
mod restore_points;
mod result_row_cap;
mod retention;
mod roles;
mod routine_settings;
mod routines;
mod routing;
mod row_locks;
mod row_pattern;
mod row_security;
mod row_stream;
mod row_values;
mod row_versions;
mod schema;
mod schemas;
mod script_routines;
#[cfg(test)]
mod script_routines_tests;
mod search_cycle;
mod secrets;
mod seg;
mod sequences;
mod served_databases;
mod server_files;
mod server_functions;
mod session;
pub mod session_activity;
mod session_observer;
pub mod session_views;
mod set_constraints;
mod set_operations;
mod set_returning;
mod settings;
mod sheets;
mod shredding;
pub mod sign_in_rules;
mod sparkplug;
mod spreadsheet;
mod sql_json;
mod sql_json_constructors;
mod sqlite_conflicts;
mod sqlite_datetime;
mod sqlite_errors;
mod sqlite_files;
mod sqlite_functions;
mod sqlite_json;
mod sqlite_jsonb;
mod sqlite_math;
mod sqlite_names;
mod sqlite_pragmas;
mod sqlite_rowids;
mod sqlite_schema_text;
mod sqlite_values;
mod sqlserver_catalog;
mod sqlserver_conversion;
mod sqlserver_ddl_triggers;
mod sqlserver_errors;
mod sqlserver_format;
mod sqlserver_fulltext;
mod sqlserver_functions;
mod sqlserver_hierarchy;
mod sqlserver_keys;
#[cfg(test)]
mod sqlserver_keys_tests;
mod sqlserver_numbers;
mod sqlserver_partitions;
mod sqlserver_security;
mod sqlserver_spatial;
mod sqlserver_strings;
mod sqlserver_types;
mod square_root;
mod ssl_information;
mod stack_depth;
mod standards;
mod standards_build;
mod statement_facts;
mod statement_image;
pub mod statement_statistics;
mod statistical_aggregates;
mod statistics;
mod statistics_functions;
mod step_times;
mod storage_statistics;
mod store;
mod stored_expressions;
mod stored_modules;
mod streams;
mod string_functions;
mod subquery;
#[cfg(test)]
mod subscription_tests;
mod subscriptions;
pub mod sync_tables;
mod synonyms;
mod system_columns;
mod table_sample;
mod table_settings;
mod table_variables;
mod tablefunc;
mod tdigest;
mod temp_tables;
mod temporal;
mod temporal_tables;
mod temporary;
mod tenancy;
mod test_decoding;
mod text_search;
mod text_search_catalog;
mod text_types;
mod time_zones;
mod timescale;
mod top_n;
mod transaction_ids;
mod triggers;
mod truncate;
mod tsql;
mod type_affinity;
mod type_check;
#[cfg(test)]
mod type_check_tests;
mod type_functions;
mod types;
mod typing;
mod unaccent;
mod undo_marks;
mod updatable_views;
mod usage_counters;
mod usage_functions;
mod user_aggregates;
mod user_expressions;
mod user_types;
mod uuid_ossp;
mod vector;
mod vector_functions;
mod vector_type;
mod vendor_scalars;
mod views;
mod visible_tables;
mod wal_inspection;
#[cfg(test)]
mod wasm_extension_tests;
mod wasm_extensions;
mod wasm_routines;
mod webauthn;
mod window;
mod with_statement;
mod workload_queues;
mod xml2;
mod xsd;
mod zarr;

#[cfg(test)]
mod arrays_tests;
#[cfg(test)]
mod asof_tests;
#[cfg(test)]
mod batch_logic_tests;
#[cfg(test)]
mod bulk_load_tests;
#[cfg(test)]
mod changed_rows_tests;
#[cfg(test)]
mod citext_tests;
#[cfg(test)]
mod column_list_tests;
#[cfg(test)]
mod constraint_tests;
#[cfg(test)]
mod contrib_extension_tests;
#[cfg(test)]
mod copy_tests;
#[cfg(test)]
mod correctness;
#[cfg(test)]
mod create_table_as_tests;
#[cfg(test)]
mod create_table_options_tests;
#[cfg(test)]
mod current_row_tests;
#[cfg(test)]
mod deferrable_key_tests;
#[cfg(test)]
mod destructive_tests;
#[cfg(test)]
mod dialect_plan_tests;
#[cfg(test)]
mod distinct_on_and_natural_join_tests;
#[cfg(test)]
mod engine_limits_tests;
#[cfg(test)]
mod extension_tests;
#[cfg(test)]
mod geo_tests;
#[cfg(test)]
mod grouping_sets_tests;
#[cfg(test)]
mod hierarchy_tests;
#[cfg(test)]
mod implicit_transaction_tests;
#[cfg(test)]
mod index_expression_tests;
#[cfg(test)]
mod index_tests;
#[cfg(test)]
mod inheritance_tests;
#[cfg(test)]
mod insert_select_tests;
#[cfg(test)]
mod join_group_tests;
#[cfg(test)]
mod joined_dml_tests;
#[cfg(test)]
mod json_path_tests;
#[cfg(test)]
mod large_object_tests;
#[cfg(test)]
mod lateral_tests;
#[cfg(test)]
mod masking_tests;
#[cfg(test)]
mod materialized_view_tests;
#[cfg(test)]
mod memory_store;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod migration_tool_tests;
#[cfg(test)]
mod multi_primary_tests;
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
mod partition_alter_tests;
#[cfg(test)]
mod partition_selection_tests;
#[cfg(test)]
mod partition_tests;
#[cfg(test)]
mod pg_object_tests;
#[cfg(test)]
mod placement_tests;
#[cfg(test)]
mod postgresql_18_constraint_tests;
#[cfg(test)]
mod postgresql_settings_tests;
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
mod server_view_tests;
#[cfg(test)]
mod set_returning_tests;
#[cfg(test)]
mod sql_json_tests;
#[cfg(test)]
mod sql_speed_tests;
#[cfg(test)]
mod sqlite_sql_tests;
#[cfg(test)]
mod sqlserver_tests;
#[cfg(test)]
mod statement_rollback_tests;
#[cfg(test)]
mod stored_expression_tests;
#[cfg(test)]
mod subquery_tests;
#[cfg(test)]
mod table_ddl_tests;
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
mod user_aggregates_tests;
#[cfg(test)]
mod user_type_tests;
#[cfg(test)]
mod vector_tests;
#[cfg(test)]
mod view_change_tests;
#[cfg(test)]
mod view_option_tests;
#[cfg(test)]
mod view_write_tests;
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
#[cfg(test)]
mod xml_table_tests;

pub use arrays::{ArrayElement, ArrayValue};
pub use attached::{AttachReader, Attached, AttachedDatabase, AttachedTable, set_attach_reader};
pub use bulk_load::{
    BcpCharacterReader, BcpFileFormat, BcpFileReader, BcpFileWriter, BcpFormat, BcpTableWritten,
    BcpTerminators, BcpUnicodeInput, BulkColumn, BulkRows, write_bcp_table,
};
pub use cancel::{CancelSignal, with_progress_check};
pub use commit_signal::{commit_generation, wait_for_commit};
pub use copy::{ClientEncoding, MySqlCharacterSet};
pub use copy::{CopyChannel, CopyFormat, CopyStart};
pub use delimited_files::read_delimited_rows;
pub use destructive::{
    DestructiveKind, DestructivePart, DestructiveStatement, destructive_statement,
};
pub use dialect::Dialect;
pub use dump::{DumpReport, dump_sql, dump_sql_with_statistics, is_sql_key};
pub use eggdb_auth::scram::{ScramParts, parse_scram_verifier};
pub use eggdb_wasm_vm::{ExecutableCode, compile_with as compile_wasm_with};
pub use enums::EnumValue;
pub use error::{SqlError, SqlResult, SqlState};
pub use extension_protocols::{ExtensionProtocol, ProtocolConnection, ProtocolHost};
pub use foreign::{
    ForeignFailure, ForeignRequest, ForeignSource, RemoteCanceller, RemoteConnection,
    RemoteConnector, RemoteFailure, RemoteNotification, RemoteRequest, RemoteResult,
    rows_as_objects, set_foreign_source, set_remote_connector,
};
pub use hstore::HstoreValue;
pub use indexes::IndexCheck;
pub use interval::{Interval, IntervalFields};
pub use log_functions::SYSTEM_IDENTIFIER;
pub use memory::{MAX_ROW_BYTES, MAX_VALUE_BYTES, held_row_bytes};
pub use mysql_errors::Warning;
pub use mysql_spatial::mysql_geometry_bytes;
pub use mysql_variables::MYSQL_COMPATIBLE_VERSION;
pub use native_functions::{
    NativeAggregate, NativeAggregateState, NativeCollation, NativeFunction, NativeFunctions,
    with_native_functions,
};
pub use native_tables::{
    NativeChange, NativeColumn, NativeConflict, NativeConstraint, NativeModule, NativeOperator,
    NativeRowSink, NativeTable, NativeTransactionStep,
};
pub use new_files::{FileFacts, FileReader, NewFileWriter};
pub use notifications::Notification;
pub use numeric::Numeric;
pub use opcua::opcua_data_value_prefix;
pub use parser::{
    ORACLE_COMPATIBLE_VERSION, SQLITE_COMPATIBLE_VERSION, SQLSERVER_COMPATIBLE_VERSION,
};
pub use pg_binary::{decode_pg_binary_text, encode_pg_binary};
pub use pg_catalog::{CatalogType, RegKind, RegValue, type_oid};
pub use pg_objects::{TsqlEndpoint, started_tsql_endpoints};
pub use plsql::ServerOutputReader;
pub use publications::PublicationFilter;
pub use random::{RandomSource, set_random_source};
pub use ranges::{RangeBound, RangeBounds, RangeValue};
pub use records::RecordValue;
pub use regex::{regex_captures, regex_matches_with_flags};
pub use relations::{EXACT_ROW_COUNT_UP_TO, Relation, RelationKind, find_relation};
pub use remote_models::{ModelProvider, ModelRequest, set_model_provider};
pub use replication_slots::SlotUse;
pub use restore::{
    Consequence, IgnoredMetaCommand, IgnoredStatements, IncludeBase, IncludeOpener, IncludeRequest,
    KnownDifference, MAX_LISTED, RestoreError, RestoreOptions, RestoreProgress, RestoreReport,
    ServerOutputSetting, SkippedObject, SqlPlusCommand, SqlPlusScript, SqlPlusStep, SqlServerBatch,
    TableRows, restore_dump, sqlserver_batches, starts_plsql_unit,
};
pub use restore_points::restore_point_key;
pub use roles::{
    ProtocolAccess, StoredRole, accounts::note_sign_in, failed_sign_in_delay, login_verifier,
    protocol_access, stored_role, stored_roles,
};
pub use schema::{
    ColumnGeneration, ColumnSchema, IndexColumnOrder, IndexSchema, TableSchema, ViewColumnSchema,
    ViewSchema, quoted,
};
pub use served_databases::{
    DatabaseDirectory, FixedDatabases, ServedDatabaseError, ServedDatabases, is_valid_database_name,
};
pub use session::database_switch::DatabaseSwitch;
pub use session::freshness::{Freshness, set_replication_hooks};
use session::server_actions;
pub use session::shard_move::{set_database_move_hook, set_shard_move_hook, set_tenant_move_hook};
pub use session::subscriptions::{SubscribedTable, Subscription};
pub use session::switchover::set_switchover_hook;
pub use session::threads::forget_session_of_thread;
pub use session::{
    BatchStep, IdleLimit, InfoMessage, NamedParameter, OneStatementError, OneStatementRefusal,
    OutputColumn, Parameter, ParameterDeclaration, PlsqlParameter, PlsqlProcedure,
    PreparedStatement, QueryResult, Session, StatementDescription, StoredProcedure,
    TransactionStatus, take_notices_before_error,
};
pub use session_observer::{ObservedChange, SessionObserver};
pub use settings::POSTGRESQL_COMPATIBLE_VERSION;
pub use sqlite_errors::sqlite_result_code_name;
pub use sqlite_files::{
    ChangedEntries, SqliteFileControl, read_sqlite_file, sqlite_file_error, write_sqlite_file,
};
pub use sqlserver_catalog::is_catalog_procedure;
pub use stack_depth::{SESSION_STACK_BYTES, set_thread_stack_size};
pub use statement_facts::{AuthorizedAction, ColumnOrigin, StatementFacts};
pub use store::{
    CacheSummary, ChangedKeys, ConcurrentIsolation, ConcurrentWrite, EntryVisitor, KeyValueRead,
    KeyValueStore, KeyValueWrite, PageLookups, PreparedTransactionInfo, ScanDirection,
    SnapshotHandle, StoreBackup, StoreCompaction, StoreEncryption, StoreFailure,
};
pub use subscriptions::{ConflictCounts, TableState, WorkerActivity};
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
