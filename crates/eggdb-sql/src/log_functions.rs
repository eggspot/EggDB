//! PostgreSQL's write-ahead log, control file and configuration functions (#360). EggDB's log
//! position counts the changes captured for logical decoding, so positions move only on a
//! server that captures changes; it never replays a log, so the functions about recovery say
//! that there is none.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::log_positions::{POSITION_STEP, difference, of_value, segment_of, split_segment_name, value as log_value};
use crate::server_actions::{ServerAction, any_queued, queue};
use crate::types::Value;

/// The number that tells this kind of server's clusters apart in PostgreSQL's replication.
pub const SYSTEM_IDENTIFIER: i64 = 7_340_012_345_678_901_234;
const CONTROL_VERSION: i32 = 1800;
const CATALOG_VERSION: i32 = 202_506_291;
const FIRST_TIMELINE: i32 = 1;

fn current_position() -> SqlResult<u64> {
    Ok(crate::pg_catalog::require_snapshot()?.log_sequence.saturating_mul(POSITION_STEP))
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

fn not_recovering() -> SqlError {
    SqlError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "recovery is not in progress")
        .with_hint("Recovery control functions can only be executed during recovery.")
}

fn no_backup_mode() -> SqlError {
    SqlError::not_supported("a file system backup of a running EggDB needs no backup mode")
        .with_hint("Use BACKUP or eggdb backup, which copy a consistent state while the database is used.")
}

fn create_restore_point(name: &str) -> SqlResult<Value> {
    check_superuser("pg_create_restore_point")?;
    if name.len() > crate::restore_points::MOST_NAME_BYTES {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "value too long for restore point (maximum {} characters)",
                crate::restore_points::MOST_NAME_BYTES
            ),
        ));
    }
    let position = current_position()?;
    let action = ServerAction::RestorePoint(name.to_owned());
    if !any_queued(|queued| *queued == action) {
        queue(action)?;
    }
    Ok(log_value(position))
}

fn emit_message(transactional: &Value, prefix: &Value, content: &Value) -> SqlResult<Value> {
    let content = match content {
        Value::Bytea(bytes) => bytes.clone(),
        other => other.to_text().unwrap_or_default().into_bytes(),
    };
    queue(ServerAction::Message {
        transactional: matches!(transactional, Value::Boolean(true)),
        prefix: prefix.to_text().unwrap_or_default(),
        content,
    })?;
    current_position().map(log_value)
}

/// The value of one of these functions, whose arguments already have the types it declares.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let position = |value: &Value| of_value(value).unwrap_or(0);
    Some(match (name, values) {
        ("pg_current_wal_lsn" | "pg_current_wal_insert_lsn" | "pg_current_wal_flush_lsn", []) => {
            current_position().map(log_value)
        }
        ("pg_switch_wal" | "pg_log_standby_snapshot", []) => {
            check_superuser(name).and_then(|()| current_position()).map(log_value)
        }
        ("pg_create_restore_point", [name]) => create_restore_point(&name.to_text().unwrap_or_default()),
        ("pg_backup_start", _) => Err(no_backup_mode()),
        ("pg_wal_lsn_diff", [left, right]) => Ok(difference(position(left), position(right))),
        ("pg_walfile_name", [at]) => Ok(Value::Text(segment_of(position(at)).0)),
        ("pg_last_wal_receive_lsn" | "pg_last_wal_replay_lsn" | "pg_last_xact_replay_timestamp", []) => Ok(Value::Null),
        ("pg_promote" | "pg_wal_replay_pause" | "pg_wal_replay_resume" | "pg_is_wal_replay_paused", _)
        | ("pg_get_wal_replay_pause_state", []) => Err(not_recovering()),
        ("pg_logical_emit_message", [transactional, prefix, content, _]) => emit_message(transactional, prefix, content),
        ("pg_settings_get_flags", [name]) => Ok(crate::postgresql_settings::named(&name.to_text().unwrap_or_default())
            .map_or(Value::Null, |parameter| {
                Value::Array(Box::new(crate::arrays::ArrayValue::new(
                    crate::arrays::ArrayElement::Text,
                    parameter.flag_names().into_iter().map(|flag| Value::Text(flag.to_owned())).collect(),
                )))
            })),
        _ => return None,
    })
}

fn checkpoint() -> SqlResult<Vec<Value>> {
    let position = current_position()?;
    let frozen = Value::Oid(crate::transaction_ids::frozen_id());
    let database = Value::Oid(crate::pg_catalog::DATABASE_OID);
    Ok(vec![
        log_value(position),
        log_value(position),
        Value::Text(segment_of(position).0),
        Value::Integer(FIRST_TIMELINE),
        Value::Integer(FIRST_TIMELINE),
        Value::Boolean(true),
        Value::Text(crate::transaction_ids::next_id_text()),
        Value::Oid(crate::user_types::FIRST_USER_TYPE_OID),
        Value::Oid(1),
        Value::Oid(0),
        frozen.clone(),
        database.clone(),
        frozen.clone(),
        Value::Oid(1),
        database,
        frozen.clone(),
        frozen,
        crate::pg_catalog::started_at().clone(),
    ])
}

/// The rows of one of these functions that returns records.
pub(crate) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let one = |row: Vec<Value>| Ok(vec![row]);
    Some(match (name, values) {
        ("pg_xact_commit_timestamp_origin", [Value::Oid(xid)]) => {
            crate::transaction_ids::committed_at(*xid).map(|at| {
                vec![match at {
                    Some(at) => vec![Value::TimestampTz(at), Value::Oid(0)],
                    None => vec![Value::Null, Value::Null],
                }]
            })
        }
        ("pg_last_committed_xact", []) => crate::transaction_ids::last_committed().map(|last| {
            vec![match last {
                Some((xid, at)) => vec![Value::Oid(xid), Value::TimestampTz(at), Value::Oid(0)],
                None => vec![Value::Null, Value::Null, Value::Null],
            }]
        }),
        ("pg_get_multixact_members", [_]) => Ok(Vec::new()),
        ("pg_snapshot_xip" | "txid_snapshot_xip", [of]) => crate::transaction_ids::running_ids(name, of)
            .map(|ids| ids.into_iter().map(|id| vec![id]).collect()),
        ("pg_backup_stop", _) => Err(no_backup_mode()),
        ("pg_walfile_name_offset", [at]) => {
            let (file, offset) = segment_of(of_value(at).unwrap_or(0));
            one(vec![Value::Text(file), Value::Integer(i32::try_from(offset).unwrap_or(i32::MAX))])
        }
        ("pg_split_walfile_name", [file]) => {
            split_segment_name(&file.to_text().unwrap_or_default()).map(|(segment, timeline)| {
                vec![vec![
                    Value::Numeric(crate::numeric::Numeric::from_i128(i128::from(segment))),
                    Value::BigInt(i64::from(timeline)),
                ]]
            })
        }
        ("pg_available_wal_summaries" | "pg_wal_summary_contents", _) => Ok(Vec::new()),
        ("pg_get_wal_summarizer_state", []) => {
            one(vec![Value::BigInt(0), log_value(0), log_value(0), Value::Null])
        }
        ("pg_control_checkpoint", []) => checkpoint().map(|row| vec![row]),
        ("pg_control_init", []) => one(
            [8, 8192, 131_072, 8192, 16_777_216, 64, 32, 1996, 2048]
                .into_iter()
                .map(Value::Integer)
                .chain([Value::Boolean(true), Value::Integer(1), Value::Boolean(true)])
                .collect(),
        ),
        ("pg_control_recovery", []) => one(vec![
            log_value(0),
            Value::Integer(0),
            log_value(0),
            log_value(0),
            Value::Boolean(false),
        ]),
        ("pg_control_system", []) => one(vec![
            Value::Integer(CONTROL_VERSION),
            Value::Integer(CATALOG_VERSION),
            Value::BigInt(SYSTEM_IDENTIFIER),
            crate::pg_catalog::started_at().clone(),
        ]),
        ("pg_config", []) => check_superuser(name).map(|()| configuration()),
        ("pg_show_all_file_settings", []) => check_superuser(name).and_then(|()| stored_server_settings()),
        _ => return None,
    })
}

fn configuration() -> Vec<Vec<Value>> {
    crate::postgresql_settings::build_configuration()
        .into_iter()
        .map(|(name, setting)| vec![Value::Text(name.to_owned()), Value::Text(setting)])
        .collect()
}

/// What `ALTER SYSTEM` stored, as the lines of the file PostgreSQL would keep it in.
pub(crate) fn stored_server_settings() -> SqlResult<Vec<Vec<Value>>> {
    let snapshot = crate::pg_catalog::require_snapshot()?;
    let stored = crate::roles::server_settings(&snapshot.access)?;
    Ok(stored
        .into_iter()
        .zip(1i32..)
        .map(|((name, setting), line)| {
            let waits_for_restart = crate::postgresql_settings::named(&name)
                .is_some_and(|parameter| parameter.context == crate::postgresql_settings::Context::Restart);
            vec![
                Value::Text("postgresql.auto.conf".to_owned()),
                Value::Integer(line),
                Value::Integer(line),
                Value::Text(name),
                Value::Text(setting),
                Value::Boolean(!waits_for_restart),
                if waits_for_restart {
                    Value::Text("setting could not be applied".to_owned())
                } else {
                    Value::Null
                },
            ]
        })
        .collect())
}
