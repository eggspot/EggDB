//! PostgreSQL's statistics functions and the figures behind its statistics views (#360). A view
//! and its `pg_stat_get_*` functions read one figure under the view's column name, so they can
//! never disagree. EggDB keeps every relation in one page store, so the page counts of a single
//! table are NULL and the database's are the page cache's.

use crate::diagnostics::cache;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::log_positions::value as position;
use crate::pg_catalog::{
    CatalogSnapshot, IndexSource, RelationEntry, RelationSource, RoutineEntry,
};
use crate::session_activity::SessionActivity;
use crate::subscriptions::StoredSubscription;
use crate::types::{Conversion, SqlType, Value, convert};
use crate::usage_counters::{Maintenance, PRIMARY_KEY, Usage, UsageOfStore};

/// Microseconds from the Unix epoch to PostgreSQL's epoch, 2000-01-01.
const POSTGRES_EPOCH_MICROS: i64 = 946_684_800_000_000;

/// What the view column `column` of `pg_stat_subscription` shows for `subscription`.
pub(crate) fn subscription_figure(subscription: &StoredSubscription, column: &str) -> Value {
    let activity = crate::subscriptions::activity(identity().store(), subscription.oid);
    let stamp = |micros: i64| {
        if micros == 0 {
            Value::Null
        } else {
            Value::TimestampTz(micros.saturating_sub(POSTGRES_EPOCH_MICROS))
        }
    };
    let place = |at: u64| if at == 0 { Value::Null } else { position(at) };
    match column {
        "subid" => return Value::Oid(subscription.oid),
        "subname" => return Value::Text(subscription.name.clone()),
        _ if !activity.runs => return Value::Null,
        _ => {}
    }
    match column {
        "worker_type" => Value::Text("apply".to_owned()),
        "pid" => i32::try_from(std::process::id()).map_or(Value::Null, Value::Integer),
        "received_lsn" => place(activity.received),
        "last_msg_send_time" => stamp(activity.sent_at),
        "last_msg_receipt_time" => stamp(activity.received_at),
        "latest_end_lsn" => place(activity.reported),
        "latest_end_time" => stamp(activity.reported_at),
        _ => Value::Null,
    }
}

/// What the view column `column` of `pg_stat_subscription_stats` shows for `subscription`.
pub(crate) fn subscription_count(subscription: &StoredSubscription, column: &str) -> Value {
    let counts = crate::subscriptions::activity(identity().store(), subscription.oid).counts;
    let count = match column {
        "subid" => return Value::Oid(subscription.oid),
        "subname" => return Value::Text(subscription.name.clone()),
        "stats_reset" => return Value::Null,
        "apply_error_count" => counts.apply_errors,
        "sync_error_count" => counts.copy_errors,
        "confl_insert_exists" => counts.insert_exists,
        "confl_update_missing" => counts.update_missing,
        "confl_delete_missing" => counts.delete_missing,
        _ => 0,
    };
    Value::BigInt(i64::try_from(count).unwrap_or(i64::MAX))
}

const SUBSCRIPTION_FIGURES: [&str; 10] = [
    "subid",
    "relid",
    "pid",
    "leader_pid",
    "received_lsn",
    "last_msg_send_time",
    "last_msg_receipt_time",
    "latest_end_lsn",
    "latest_end_time",
    "worker_type",
];
const SUBSCRIPTION_COUNTS: [&str; 11] = [
    "subid",
    "apply_error_count",
    "sync_error_count",
    "confl_insert_exists",
    "confl_update_origin_differs",
    "confl_update_exists",
    "confl_update_missing",
    "confl_delete_origin_differs",
    "confl_delete_missing",
    "confl_multiple_unique_conflicts",
    "stats_reset",
];

/// The rows of the functions behind the subscription views: for one subscription, or for each
/// when the argument is NULL.
fn subscription_rows(
    snapshot: &CatalogSnapshot,
    name: &str,
    wanted: Option<&Value>,
) -> Vec<Vec<Value>> {
    snapshot
        .subscriptions
        .iter()
        .filter(|subscription| !matches!(wanted, Some(Value::Oid(oid)) if *oid != subscription.oid))
        .map(|subscription| {
            if name == "pg_stat_get_subscription" {
                SUBSCRIPTION_FIGURES
                    .iter()
                    .map(|column| subscription_figure(subscription, column))
                    .collect()
            } else {
                SUBSCRIPTION_COUNTS
                    .iter()
                    .map(|column| subscription_count(subscription, column))
                    .collect()
            }
        })
        .collect()
}

const HIDDEN_QUERY: &str = "<insufficient privilege>";
const SHARED_TARGETS: [&str; 7] = [
    "archiver",
    "bgwriter",
    "checkpointer",
    "io",
    "recovery_prefetch",
    "slru",
    "wal",
];
const PROGRESS_COLUMNS: [(&str, &[&str]); 3] = [
    (
        "COPY",
        &[
            "bytes_processed",
            "bytes_total",
            "tuples_processed",
            "tuples_excluded",
            "tuples_skipped",
        ],
    ),
    (
        "ANALYZE",
        &[
            "sample_blks_total",
            "sample_blks_scanned",
            "ext_stats_total",
            "ext_stats_computed",
        ],
    ),
    (
        "CREATE INDEX",
        &["blocks_total", "blocks_done", "tuples_total", "tuples_done"],
    ),
];
const PROGRESS_COMMANDS: [&str; 6] = [
    "VACUUM",
    "ANALYZE",
    "CLUSTER",
    "CREATE INDEX",
    "BASEBACKUP",
    "COPY",
];

/// The columns of the table and index views that a function over a relation's OID reads.
const RELATION_FIGURES: [(&str, &str, &str); 27] = [
    ("numscans", "seq_scan", "idx_scan"),
    ("lastscan", "last_seq_scan", "last_idx_scan"),
    ("tuples_returned", "seq_tup_read", "idx_tup_read"),
    ("tuples_fetched", "idx_tup_fetch", "idx_tup_fetch"),
    ("tuples_inserted", "n_tup_ins", ""),
    ("tuples_updated", "n_tup_upd", ""),
    ("tuples_deleted", "n_tup_del", ""),
    ("tuples_hot_updated", "n_tup_hot_upd", ""),
    ("tuples_newpage_updated", "n_tup_newpage_upd", ""),
    ("live_tuples", "n_live_tup", ""),
    ("dead_tuples", "n_dead_tup", ""),
    ("mod_since_analyze", "n_mod_since_analyze", ""),
    ("ins_since_vacuum", "n_ins_since_vacuum", ""),
    ("blocks_fetched", "heap_blks_read", "idx_blks_read"),
    ("blocks_hit", "heap_blks_hit", "idx_blks_hit"),
    ("last_vacuum_time", "last_vacuum", ""),
    ("last_autovacuum_time", "last_autovacuum", ""),
    ("last_analyze_time", "last_analyze", ""),
    ("last_autoanalyze_time", "last_autoanalyze", ""),
    ("vacuum_count", "vacuum_count", ""),
    ("autovacuum_count", "autovacuum_count", ""),
    ("analyze_count", "analyze_count", ""),
    ("autoanalyze_count", "autoanalyze_count", ""),
    ("total_vacuum_time", "total_vacuum_time", ""),
    ("total_autovacuum_time", "total_autovacuum_time", ""),
    ("total_analyze_time", "total_analyze_time", ""),
    ("total_autoanalyze_time", "total_autoanalyze_time", ""),
];

/// The columns of `pg_stat_database` and `pg_stat_database_conflicts` that a function over a
/// database's OID reads under another name.
const DATABASE_FIGURES: [(&str, &str); 13] = [
    ("blocks_hit", "blks_hit"),
    ("tuples_returned", "tup_returned"),
    ("tuples_fetched", "tup_fetched"),
    ("tuples_inserted", "tup_inserted"),
    ("tuples_updated", "tup_updated"),
    ("tuples_deleted", "tup_deleted"),
    ("conflict_tablespace", "confl_tablespace"),
    ("conflict_lock", "confl_lock"),
    ("conflict_snapshot", "confl_snapshot"),
    ("conflict_bufferpin", "confl_bufferpin"),
    ("conflict_startup_deadlock", "confl_deadlock"),
    ("conflict_logicalslot", "confl_active_logicalslot"),
    ("conflict_all", "conflicts"),
];

fn count(count: u64) -> Value {
    Value::BigInt(i64::try_from(count).unwrap_or(i64::MAX))
}

fn stamp(at: Option<i64>) -> Value {
    at.filter(|at| *at != 0)
        .map_or(Value::Null, Value::TimestampTz)
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn optional(value: Option<&String>) -> Value {
    value.map_or(Value::Null, |value| text(value))
}

fn milliseconds(micros: i64) -> Value {
    Value::Double(micros as f64 / 1000.0)
}

fn identity() -> std::sync::Arc<crate::transaction_ids::TransactionIdentity> {
    std::sync::Arc::clone(&crate::pg_catalog::statement_settings().transaction)
}

/// The store the statement reads, as the usage counters and progress reports know it.
pub(crate) fn store() -> usize {
    identity().store()
}

/// What the store the statement reads has been used for, or only the running transaction's
/// part of it.
pub(crate) fn usage(in_transaction: bool) -> UsageOfStore {
    let store = identity().store();
    if in_transaction {
        crate::usage_counters::of_transaction(store)
    } else {
        crate::usage_counters::of_store(store)
    }
}

/// The table an index entry is on, and the number its scans are counted under.
fn counted_index<'s>(
    snapshot: &'s CatalogSnapshot,
    entry: &RelationEntry,
) -> Option<(&'s RelationEntry, u32)> {
    let RelationSource::Index { table, index } = &entry.source else {
        return None;
    };
    let owner = snapshot.relations.get(*table)?;
    let number = match index {
        IndexSource::Primary => PRIMARY_KEY,
        IndexSource::Secondary(at) => owner.table()?.indexes.get(*at)?.id,
    };
    Some((owner, number))
}

/// The figure `name` of a table, by its column in `pg_stat_all_tables` or
/// `pg_statio_all_tables`; every figure of a catalog is zero.
pub(crate) fn table_figure(
    snapshot: &CatalogSnapshot,
    usage: &UsageOfStore,
    entry: &RelationEntry,
    name: &str,
) -> Value {
    let table = entry.table();
    let id = table.map(|table| table.id);
    let own = id.map_or(Usage::default(), |id| usage.table(id));
    let indexes = id.map_or(Usage::default(), |id| usage.indexes(id));
    let kept = id.map_or(Maintenance::default(), |id| usage.maintenance(id));
    let is_indexed =
        table.is_some_and(|table| !table.primary_key.is_empty() || !table.indexes.is_empty());
    let of_index = |value: Value| if is_indexed { value } else { Value::Null };
    match name {
        "relid" => Value::Oid(entry.oid),
        "schemaname" => text(&entry.schema),
        "relname" => text(&entry.name),
        "seq_scan" => count(own.scans),
        "last_seq_scan" => stamp(Some(own.last_scan)),
        "seq_tup_read" => count(own.read),
        "idx_scan" => of_index(count(indexes.scans)),
        "last_idx_scan" => stamp(Some(indexes.last_scan)),
        "idx_tup_fetch" => of_index(count(indexes.fetched)),
        "n_tup_ins" => count(own.inserted),
        "n_tup_upd" => count(own.updated),
        "n_tup_del" => count(own.deleted),
        "n_live_tup" => {
            let analyzed = snapshot
                .row_counts
                .get(&entry.internal)
                .copied()
                .unwrap_or(0);
            let analyzed = i64::try_from(analyzed).unwrap_or(i64::MAX);
            Value::BigInt(analyzed.saturating_add(own.grown).max(0))
        }
        "n_mod_since_analyze" => count(own.changed),
        "n_ins_since_vacuum" => count(own.inserted_since_vacuum),
        "last_vacuum" => stamp(kept.vacuumed_at),
        "last_analyze" => stamp(kept.analyzed_at),
        "vacuum_count" => count(kept.vacuums),
        "analyze_count" => count(kept.analyzes),
        "total_vacuum_time" | "total_autovacuum_time" | "total_autoanalyze_time" => {
            Value::Double(0.0)
        }
        "total_analyze_time" => Value::Double(kept.analyze_ms),
        "n_tup_hot_upd" | "n_tup_newpage_upd" | "n_dead_tup" | "autovacuum_count"
        | "autoanalyze_count" => Value::BigInt(0),
        _ => Value::Null,
    }
}

/// The figure `name` of an index, by its column in `pg_stat_all_indexes`.
pub(crate) fn index_figure(
    snapshot: &CatalogSnapshot,
    usage: &UsageOfStore,
    entry: &RelationEntry,
    name: &str,
) -> Value {
    let Some((owner, number)) = counted_index(snapshot, entry) else {
        return Value::Null;
    };
    let own = owner
        .table()
        .map_or(Usage::default(), |table| usage.index(table.id, number));
    match name {
        "relid" => Value::Oid(owner.oid),
        "indexrelid" => Value::Oid(entry.oid),
        "schemaname" => text(&entry.schema),
        "relname" => text(&owner.name),
        "indexrelname" => text(&entry.name),
        "idx_scan" => count(own.scans),
        "last_idx_scan" => stamp(Some(own.last_scan)),
        "idx_tup_read" => count(own.read),
        "idx_tup_fetch" => count(own.fetched),
        _ => Value::Null,
    }
}

/// The figure `name` of the database, by its column in `pg_stat_database` or
/// `pg_stat_database_conflicts`.
pub(crate) fn database_figure(
    snapshot: &CatalogSnapshot,
    usage: &UsageOfStore,
    name: &str,
) -> Value {
    let total = usage.total();
    let sessions = crate::session_activity::sessions_of(&snapshot.database);
    match name {
        "datid" => Value::Oid(crate::pg_catalog::DATABASE_OID),
        "datname" => text(&snapshot.database),
        "numbackends" => {
            Value::Integer(i32::try_from(connected(snapshot).len()).unwrap_or(i32::MAX))
        }
        "xact_commit" => count(usage.transactions.committed),
        "xact_rollback" => count(usage.transactions.rolled_back),
        "blks_read" => count(cache().map_or(0, |summary| summary.misses)),
        "blks_hit" => count(cache().map_or(0, |summary| summary.hits)),
        "tup_returned" => count(total.read),
        "tup_fetched" => count(total.fetched),
        "tup_inserted" => count(total.inserted),
        "tup_updated" => count(total.updated),
        "tup_deleted" => count(total.deleted),
        "deadlocks" => count(crate::advisory_locks::deadlocks()),
        "blk_read_time" | "blk_write_time" => Value::Double(0.0),
        "session_time" => milliseconds(sessions.connected),
        "active_time" => milliseconds(sessions.active),
        "idle_in_transaction_time" => milliseconds(sessions.idle_in_transaction),
        "sessions" => count(sessions.sessions),
        "sessions_killed" => count(sessions.killed),
        "stats_reset" => stamp(usage.reset_at),
        "checksum_last_failure" => Value::Null,
        _ => Value::BigInt(0),
    }
}

/// The figure `name` of a function, by its column in `pg_stat_user_functions`; `None` when no
/// call of it was counted.
pub(crate) fn function_figure(
    entry: &RoutineEntry,
    in_transaction: bool,
    name: &str,
) -> Option<Value> {
    let calls = crate::usage_counters::calls_of(
        identity().store(),
        &crate::plpgsql::usage_name(&entry.definition),
        in_transaction,
    )?;
    Some(match name {
        "funcid" => Value::Oid(entry.oid),
        "schemaname" => text(&entry.schema),
        "funcname" => text(&entry.name),
        "calls" => count(calls.calls),
        "total_time" => Value::Double(calls.total_ms),
        "self_time" => Value::Double(calls.own_ms),
        _ => Value::Null,
    })
}

/// The process's sessions; this one alone when no server registered any.
pub(crate) fn connected_anywhere(snapshot: &CatalogSnapshot) -> Vec<SessionActivity> {
    let sessions = crate::session_activity::sessions();
    if sessions.is_empty() {
        vec![SessionActivity::of_embedded(
            identity().backend_pid(),
            &snapshot.user,
            &snapshot.database,
            crate::current_query::current().unwrap_or_default(),
        )]
    } else {
        sessions
    }
}

fn connected(snapshot: &CatalogSnapshot) -> Vec<SessionActivity> {
    let mut sessions = connected_anywhere(snapshot);
    sessions.retain(|session| session.database == snapshot.database);
    sessions
}

/// An address and a port, `None` for a local socket.
fn address_of(session: &SessionActivity) -> Option<(Value, i32)> {
    let (address, port) = session.client.rsplit_once(':')?;
    let inet = crate::server_functions::type_called("inet")?;
    let address = Value::Text(address.trim_matches(['[', ']']).to_owned());
    Some((
        convert(address, inet, Conversion::Explicit).ok()?,
        port.parse().ok()?,
    ))
}

/// Whether the session's user sees what `session` does: its own sessions, and all of them for a
/// superuser and the roles that read statistics.
fn sees(snapshot: &CatalogSnapshot, session: &SessionActivity) -> bool {
    session.user == snapshot.user || crate::pg_catalog::sees_every_statement(snapshot)
}

fn lag(micros: Option<i64>) -> Value {
    let Some(micros) = micros else {
        return Value::Null;
    };
    let seconds = micros as f64 / 1_000_000.0;
    convert(
        Value::Text(format!("{seconds:.6} seconds")),
        SqlType::INTERVAL,
        Conversion::Explicit,
    )
    .unwrap_or(Value::Null)
}

/// What a session's row says under `name`, a column of `pg_stat_activity`, `pg_stat_ssl`,
/// `pg_stat_gssapi`, `pg_stat_replication` or the functions behind them.
pub(crate) fn session_figure(
    snapshot: &CatalogSnapshot,
    session: &SessionActivity,
    name: &str,
) -> Value {
    let idle = session.state.starts_with("idle");
    let waits_for = || crate::advisory_locks::wait_of(session.pid);
    let figure = match name {
        "datid" => {
            return Value::Oid(if session.database == snapshot.database {
                crate::pg_catalog::DATABASE_OID
            } else {
                crate::pg_catalog::other_database_oid(&session.database)
            });
        }
        "datname" => return text(&session.database),
        "pid" => return Value::Integer(session.pid),
        "usesysid" => {
            return Value::Oid(if session.user == snapshot.user {
                crate::pg_catalog::SESSION_USER_OID
            } else {
                crate::roles::role_oid(&session.user)
            });
        }
        "usename" => return text(&session.user),
        "application_name" => return text(&session.application),
        "backend_type" => {
            return text(if session.sender.is_some() {
                "walsender"
            } else {
                "client backend"
            });
        }
        "client_addr" => address_of(session).map_or(Value::Null, |(address, _)| address),
        "client_port" => Value::Integer(address_of(session).map_or(-1, |(_, port)| port)),
        "backend_start" => stamp(Some(session.backend_start)),
        "xact_start" => stamp(session.transaction_start),
        "query_start" => stamp(session.query_start),
        "state_change" => stamp(Some(session.state_change)),
        "wait_event_type" if session.sender.is_some() => text("Activity"),
        "wait_event" if session.sender.is_some() => text("WalSenderMain"),
        "wait_event_type" if idle => text("Client"),
        "wait_event" if idle => text("ClientRead"),
        "wait_event_type" => waits_for().map_or(Value::Null, |_| text("Lock")),
        "wait_event" => waits_for().map_or(Value::Null, text),
        "state" => text(session.state),
        "query" => text(&session.query),
        "ssl" => Value::Boolean(session.tls.is_some()),
        "version" | "sslversion" => optional(session.tls.as_ref().map(|tls| &tls.version)),
        "cipher" | "sslcipher" => optional(session.tls.as_ref().map(|tls| &tls.cipher)),
        "bits" | "sslbits" => session
            .tls
            .as_ref()
            .map_or(Value::Null, |tls| Value::Integer(tls.bits)),
        "client_dn" | "ssl_client_dn" => optional(
            session
                .tls
                .as_ref()
                .and_then(|tls| tls.client_subject.as_ref()),
        ),
        "issuer_dn" | "ssl_issuer_dn" => optional(
            session
                .tls
                .as_ref()
                .and_then(|tls| tls.client_issuer.as_ref()),
        ),
        "client_serial" | "ssl_client_serial" => {
            let serial = optional(
                session
                    .tls
                    .as_ref()
                    .and_then(|tls| tls.client_serial.as_ref()),
            );
            convert(serial, SqlType::Numeric(None), Conversion::Explicit).unwrap_or(Value::Null)
        }
        "gss_authenticated"
        | "gss_auth"
        | "encrypted"
        | "gss_enc"
        | "credentials_delegated"
        | "gss_delegation" => Value::Boolean(false),
        _ => session
            .sender
            .as_ref()
            .map_or(Value::Null, |sender| match name {
                "sent_lsn" => position(sender.sent),
                "write_lsn" => sender.written.map_or(Value::Null, position),
                "flush_lsn" => sender.flushed.map_or(Value::Null, position),
                "replay_lsn" => sender.applied.map_or(Value::Null, position),
                "write_lag" | "flush_lag" | "replay_lag" => lag(sender.lag),
                "sync_priority" => Value::Integer(0),
                "sync_state" => text("async"),
                "reply_time" => stamp(sender.replied_at),
                _ => Value::Null,
            }),
    };
    if sees(snapshot, session) {
        figure
    } else if name == "query" {
        text(HIDDEN_QUERY)
    } else {
        Value::Null
    }
}

/// The figure `name` of a session that sends its database's changes; its state is how far the
/// receiver is.
pub(crate) fn sender_figure(
    snapshot: &CatalogSnapshot,
    session: &SessionActivity,
    name: &str,
) -> Value {
    match (&session.sender, name) {
        (Some(sender), "state") => text(if sender.caught_up {
            "streaming"
        } else {
            "catchup"
        }),
        _ => session_figure(snapshot, session, name),
    }
}

/// The figure `name` of the process's log and checkpoints, by its column in
/// `pg_stat_checkpointer` or `pg_stat_bgwriter`.
pub(crate) fn writer_figure(name: &str) -> Value {
    let summary = cache().unwrap_or_default();
    match name {
        "num_done" | "num_requested" => count(summary.checkpoints),
        "buffers_written" => count(summary.pages_written),
        "buffers_alloc" => count(summary.misses),
        "write_time" | "sync_time" => Value::Double(0.0),
        "stats_reset" => crate::pg_catalog::started_at().clone(),
        _ => Value::BigInt(0),
    }
}

fn page_io() -> Vec<Value> {
    let summary = cache().unwrap_or_default();
    let bytes = |pages: u64| {
        Value::Numeric(crate::numeric::Numeric::from_i64(
            i64::try_from(pages.saturating_mul(summary.page_bytes)).unwrap_or(i64::MAX),
        ))
    };
    vec![
        text("client backend"),
        text("relation"),
        text("normal"),
        count(summary.misses),
        bytes(summary.misses),
        Value::Double(0.0),
        count(summary.pages_written),
        bytes(summary.pages_written),
        Value::Double(0.0),
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        count(summary.hits),
        count(summary.evictions),
        Value::Null,
        Value::Null,
        Value::Null,
        crate::pg_catalog::started_at().clone(),
    ]
}

fn log_writes() -> Vec<Value> {
    let summary = cache().unwrap_or_default();
    vec![
        Value::Null,
        count(summary.pages_written),
        Value::Null,
        Value::BigInt(0),
        crate::pg_catalog::started_at().clone(),
    ]
}

/// The columns after the relation of a progress view's row, for `pg_stat_get_progress_info`.
fn progress_rows(snapshot: &CatalogSnapshot, command: &str) -> SqlResult<Vec<Vec<Value>>> {
    let command = command.to_ascii_uppercase();
    if !PROGRESS_COMMANDS.contains(&command.as_str()) {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid command name: \"{}\"", command.to_ascii_lowercase()),
        ));
    }
    let columns = PROGRESS_COLUMNS
        .iter()
        .find(|(named, _)| *named == command)
        .map_or(&[][..], |(_, columns)| columns);
    Ok(crate::progress::listed(&command, identity().store())
        .into_iter()
        .map(|progress| {
            let mut row = vec![
                Value::Integer(progress.pid),
                Value::Oid(crate::pg_catalog::DATABASE_OID),
                Value::Oid(snapshot.table_oid(&progress.table).unwrap_or(0)),
            ];
            row.extend((0..20).map(|at| {
                let known = columns
                    .get(at)
                    .and_then(|column| progress.counts.iter().find(|(name, _)| name == column));
                Value::BigInt(known.map_or(0, |(_, count)| *count))
            }));
            row
        })
        .collect())
}

fn check_superuser(function: &str) -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {function}"),
    ))
}

fn oid_of(value: &Value) -> u32 {
    value
        .as_integer()
        .and_then(|oid| u32::try_from(oid).ok())
        .unwrap_or(0)
}

fn relation_value(
    snapshot: &CatalogSnapshot,
    oid: u32,
    figure: &str,
    in_transaction: bool,
) -> Option<Value> {
    let (_, of_table, of_index) = RELATION_FIGURES.iter().find(|(name, ..)| *name == figure)?;
    let Some(entry) = snapshot.relation(oid) else {
        return Some(if figure.contains("last") {
            Value::Null
        } else {
            Value::BigInt(0)
        });
    };
    let usage = usage(in_transaction);
    Some(match &entry.source {
        RelationSource::Index { .. } => index_figure(snapshot, &usage, entry, of_index),
        _ => table_figure(snapshot, &usage, entry, of_table),
    })
}

fn database_value(snapshot: &CatalogSnapshot, oid: u32, figure: &str) -> Value {
    if oid != crate::pg_catalog::DATABASE_OID {
        return if figure == "numbackends" {
            Value::Integer(0)
        } else {
            Value::Null
        };
    }
    let usage = usage(false);
    match figure {
        "blocks_fetched" => {
            count(cache().map_or(0, |summary| summary.hits.saturating_add(summary.misses)))
        }
        "stat_reset_time" => database_figure(snapshot, &usage, "stats_reset"),
        _ => {
            let column = DATABASE_FIGURES
                .iter()
                .find(|(name, _)| *name == figure)
                .map_or(figure, |(_, column)| *column);
            database_figure(snapshot, &usage, column)
        }
    }
}

fn backend_value(snapshot: &CatalogSnapshot, number: i64, figure: &str) -> Value {
    let sessions = connected_anywhere(snapshot);
    let Some(session) = usize::try_from(number - 1)
        .ok()
        .and_then(|at| sessions.get(at))
    else {
        return Value::Null;
    };
    let column = match figure {
        "dbid" => "datid",
        "userid" => "usesysid",
        "activity" => "query",
        "activity_start" => "query_start",
        "start" => "backend_start",
        other => other,
    };
    session_figure(snapshot, session, column)
}

fn has_stats(snapshot: &CatalogSnapshot, kind: &str, object: &Value) -> SqlResult<bool> {
    let oid = oid_of(object);
    match kind {
        "database" => Ok(true),
        "relation" => Ok(snapshot.relation(oid).is_some_and(|entry| {
            let usage = usage(false);
            match &entry.source {
                RelationSource::Index { .. } => counted_index(snapshot, entry)
                    .and_then(|(owner, number)| Some(usage.index(owner.table()?.id, number)))
                    .is_some_and(|own| own != Usage::default()),
                _ => entry
                    .table()
                    .is_some_and(|table| usage.table(table.id) != Usage::default()),
            }
        })),
        "function" => Ok(snapshot
            .routine(oid)
            .is_some_and(|routine| function_figure(routine, false, "calls").is_some())),
        "replslot" | "subscription" | "backend" => Ok(false),
        "archiver" | "bgwriter" | "checkpointer" | "io" | "slru" | "wal" => Ok(true),
        other => Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid statistics kind: \"{other}\""),
        )),
    }
}

fn reset(name: &str, values: &[Value]) -> SqlResult<Value> {
    check_superuser(name)?;
    let snapshot = crate::pg_catalog::require_snapshot()?;
    let store = identity().store();
    match (name, values) {
        ("pg_stat_reset", _) => crate::usage_counters::reset(store, None),
        ("pg_stat_reset_shared", [target]) => {
            if let Some(target) = target.to_text()
                && !SHARED_TARGETS.contains(&target.as_str())
            {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized reset target: \"{target}\""),
                )
                .with_hint("Target must be \"archiver\", \"bgwriter\", \"checkpointer\", \"io\", \"recovery_prefetch\", \"slru\", or \"wal\"."));
            }
            return Err(SqlError::not_supported(
                "the counters of the page cache and the log start again only when the database is opened",
            ));
        }
        ("pg_stat_reset_single_table_counters", [relation]) => {
            if let Some(entry) = snapshot.relation(oid_of(relation)) {
                match counted_index(&snapshot, entry) {
                    Some((owner, number)) => {
                        if let Some(table) = owner.table() {
                            crate::usage_counters::reset(store, Some((table.id, Some(number))));
                        }
                    }
                    None => {
                        if let Some(table) = entry.table() {
                            crate::usage_counters::reset(store, Some((table.id, None)));
                        }
                    }
                }
            }
        }
        ("pg_stat_reset_single_function_counters", [function]) => {
            if let Some(routine) = snapshot.routine(oid_of(function)) {
                crate::usage_counters::reset_calls(
                    store,
                    &crate::plpgsql::usage_name(&routine.definition),
                );
            }
        }
        ("pg_stat_reset_subscription_stats", [subscription]) => {
            let oid = match subscription {
                Value::Oid(oid) => Some(*oid),
                _ => None,
            };
            crate::subscriptions::forget_counts(store, oid);
        }
        ("pg_stat_reset_replication_slot", [slot]) => {
            crate::replication_slots::reset_decoded(slot.to_text().as_deref())?;
        }
        _ => {}
    }
    Ok(Value::Text(String::new()))
}

/// The value of a statistics function, whose arguments already have the types it declares.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if name.starts_with("pg_stat_reset") {
        return Some(reset(name, values));
    }
    match name {
        "pg_stat_clear_snapshot" | "pg_stat_force_next_flush" => {
            return Some(Ok(Value::Text(String::new())));
        }
        "pg_stat_have_stats" => {
            let [kind, _, object] = values else {
                return None;
            };
            return Some(crate::pg_catalog::require_snapshot().and_then(|snapshot| {
                has_stats(&snapshot, &kind.to_text().unwrap_or_default(), object)
                    .map(Value::Boolean)
            }));
        }
        _ => {}
    }
    let figure = name.strip_prefix("pg_stat_get_")?;
    let writer = match figure {
        "checkpointer_num_performed" => Some("num_done"),
        "checkpointer_restartpoints_requested" => Some("restartpoints_req"),
        "checkpointer_restartpoints_performed" => Some("restartpoints_done"),
        "checkpointer_stat_reset_time" | "bgwriter_stat_reset_time" => Some("stats_reset"),
        "bgwriter_buf_written_clean" => Some("buffers_clean"),
        "bgwriter_maxwritten_clean" => Some("maxwritten_clean"),
        "buf_alloc" => Some("buffers_alloc"),
        _ => figure.strip_prefix("checkpointer_"),
    };
    if let Some(column) = writer {
        return Some(Ok(writer_figure(column)));
    }
    if figure == "snapshot_timestamp" {
        return Some(Ok(Value::TimestampTz(crate::datetime::statement_now())));
    }
    let [argument] = values else {
        return None;
    };
    let snapshot = match crate::pg_catalog::require_snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return Some(Err(error)),
    };
    if let Some(figure) = figure.strip_prefix("db_") {
        return Some(Ok(database_value(&snapshot, oid_of(argument), figure)));
    }
    if let Some(figure) = figure.strip_prefix("backend_") {
        return Some(Ok(backend_value(
            &snapshot,
            argument.as_integer().unwrap_or(0),
            figure,
        )));
    }
    let (in_transaction, figure) = match figure.strip_prefix("xact_") {
        Some(rest) => (true, rest),
        None => (false, figure),
    };
    if let Some(figure) = figure.strip_prefix("function_") {
        let counted = snapshot
            .routine(oid_of(argument))
            .and_then(|routine| function_figure(routine, in_transaction, figure));
        return Some(Ok(counted.unwrap_or(Value::Null)));
    }
    relation_value(&snapshot, oid_of(argument), figure, in_transaction).map(Ok)
}

fn session_rows(snapshot: &CatalogSnapshot, name: &str, values: &[Value]) -> Vec<Vec<Value>> {
    let columns =
        crate::server_functions::named(name).map_or(&[][..], |function| function.columns());
    let wanted = values.first().and_then(Value::as_integer);
    connected_anywhere(snapshot)
        .iter()
        .filter(|session| wanted.is_none_or(|pid| i64::from(session.pid) == pid))
        .filter(|session| name != "pg_stat_get_wal_senders" || session.sender.is_some())
        .map(|session| {
            columns
                .iter()
                .map(|(column, _)| {
                    if name == "pg_stat_get_wal_senders" {
                        sender_figure(snapshot, session, column)
                    } else {
                        session_figure(snapshot, session, column)
                    }
                })
                .collect()
        })
        .collect()
}

/// The rows of a statistics function that returns records.
pub(crate) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let with_catalog = |build: &dyn Fn(&CatalogSnapshot) -> SqlResult<Vec<Vec<Value>>>| {
        Some(crate::pg_catalog::require_snapshot().and_then(|snapshot| build(&snapshot)))
    };
    Some(Ok(match name {
        "pg_stat_get_backend_idset" => {
            return with_catalog(&|snapshot| {
                let sessions =
                    i32::try_from(connected_anywhere(snapshot).len()).unwrap_or(i32::MAX);
                Ok((1..=sessions)
                    .map(|number| vec![Value::Integer(number)])
                    .collect())
            });
        }
        "pg_stat_get_activity" | "pg_stat_get_wal_senders" => {
            return with_catalog(&|snapshot| Ok(session_rows(snapshot, name, values)));
        }
        "pg_stat_get_progress_info" => {
            let command = values.first().and_then(Value::to_text).unwrap_or_default();
            return with_catalog(&|snapshot| progress_rows(snapshot, &command));
        }
        "pg_stat_get_replication_slot" => {
            let slot = values.first().and_then(Value::to_text).unwrap_or_default();
            return Some(crate::replication_slots::decoded_row(&slot).map(|row| vec![row]));
        }
        "pg_stat_get_backend_subxact" => vec![vec![Value::Integer(0), Value::Boolean(false)]],
        "pg_stat_get_io" => vec![page_io()],
        "pg_stat_get_wal" => vec![log_writes()],
        "pg_stat_get_backend_wal" => vec![vec![Value::Null; 5]],
        "pg_stat_get_wal_receiver" => vec![vec![Value::Null; 15]],
        "pg_stat_get_recovery_prefetch" => {
            let mut row = vec![Value::Null];
            row.extend(std::iter::repeat_n(Value::BigInt(0), 6));
            row.extend(std::iter::repeat_n(Value::Integer(0), 3));
            vec![row]
        }
        "pg_stat_get_archiver" => vec![vec![
            Value::BigInt(0),
            Value::Null,
            Value::Null,
            Value::BigInt(0),
            Value::Null,
            Value::Null,
            crate::pg_catalog::started_at().clone(),
        ]],
        "pg_stat_get_subscription_stats" | "pg_stat_get_subscription" => {
            return with_catalog(&|snapshot| Ok(subscription_rows(snapshot, name, values.first())));
        }
        "pg_stat_get_backend_io" | "pg_stat_get_slru" => Vec::new(),
        _ => return None,
    }))
}
