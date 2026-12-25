//! Replication origins (#360): the names under which a session applies changes that come from
//! another server, and how far each has come. A session's progress is written with the changes
//! it applied, so after a crash both are there or neither is.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::log_positions::{of_value, value as log_value};
use crate::logical_decoding::number;
use crate::server_actions::{ServerAction, any_queued, queue};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::transaction_ids::{SessionOrigin, TransactionIdentity};
use crate::types::Value;
use std::sync::Arc;

const ORIGIN_PREFIX: &[u8] = b"\xffCOL\x00\x7forigin\x00";
const MOST_NAME_BYTES: usize = 512;
const RECORD_VERSION: u8 = 1;
const ORIGIN_MARK_SPACE: u8 = 0x2B;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) name: String,
    pub(crate) id: u16,
    /// The position on the other server up to which its changes are applied.
    pub(crate) remote: u64,
    /// The position here at which that was last recorded.
    pub(crate) local: u64,
}

/// The key a transaction writes with the changes it applies from the origin `name`, so that the
/// change stream tells them from changes made here.
fn origin_mark_key(name: &str) -> Vec<u8> {
    let mut key = crate::encoding::NAMESPACE.to_vec();
    key.push(ORIGIN_MARK_SPACE);
    key.extend_from_slice(name.as_bytes());
    key
}

/// The origin whose changes a transaction that wrote `key` applied.
pub(crate) fn marked_origin(key: &[u8]) -> Option<String> {
    let name = key
        .strip_prefix(crate::encoding::NAMESPACE)?
        .strip_prefix(&[ORIGIN_MARK_SPACE])?;
    Some(String::from_utf8_lossy(name).into_owned())
}

fn origin_key(name: &str) -> Vec<u8> {
    let mut key = ORIGIN_PREFIX.to_vec();
    key.extend_from_slice(name.as_bytes());
    key
}

impl Origin {
    fn decode(name: &str, record: &[u8]) -> SqlResult<Self> {
        let [RECORD_VERSION, low, high, positions @ ..] = record else {
            return Err(crate::encoding::corrupt("replication origin"));
        };
        Ok(Self {
            name: name.to_owned(),
            id: u16::from_le_bytes([*low, *high]),
            remote: number(positions).unwrap_or(0),
            local: positions.get(8..).and_then(number).unwrap_or(0),
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut record = vec![RECORD_VERSION];
        record.extend_from_slice(&self.id.to_le_bytes());
        record.extend_from_slice(&self.remote.to_le_bytes());
        record.extend_from_slice(&self.local.to_le_bytes());
        record
    }
}

/// Every origin, in name order.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<Origin>> {
    let mut found = Vec::new();
    reader.scan(
        ORIGIN_PREFIX,
        &crate::encoding::prefix_end(ORIGIN_PREFIX),
        ScanDirection::Forward,
        &mut |key, record| {
            let name = String::from_utf8_lossy(key.get(ORIGIN_PREFIX.len()..).unwrap_or_default());
            found.push(Origin::decode(&name, record)?);
            Ok(true)
        },
    )?;
    Ok(found)
}

fn missing(name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("replication origin \"{name}\" does not exist"),
    )
}

fn exists(name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNIQUE_VIOLATION,
        "duplicate key value violates unique constraint \"pg_replication_origin_roname_index\"",
    )
    .with_detail(format!("Key (roname)=({name}) already exists."))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OriginChange {
    Create(Origin),
    Drop(String),
    Progress {
        name: String,
        remote: u64,
        /// Whether it belongs to the transaction whose changes it accounts for.
        with_the_transaction: bool,
    },
}

impl OriginChange {
    pub(crate) fn is_transactional(&self) -> bool {
        match self {
            Self::Create(_) | Self::Drop(_) => true,
            Self::Progress {
                with_the_transaction,
                ..
            } => *with_the_transaction,
        }
    }

    pub(crate) fn apply(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        match self {
            Self::Create(origin) => {
                if every(&*writer)?
                    .iter()
                    .any(|known| known.name == origin.name || known.id == origin.id)
                {
                    return Err(exists(&origin.name));
                }
                writer.put(&origin_key(&origin.name), &origin.encode())
            }
            Self::Drop(name) => {
                if writer.delete(&origin_key(name))? {
                    Ok(())
                } else {
                    Err(missing(name))
                }
            }
            Self::Progress {
                name,
                remote,
                with_the_transaction,
            } => {
                if *with_the_transaction {
                    writer.put(&origin_mark_key(name), &remote.to_le_bytes())?;
                }
                record_progress(writer, name, *remote)
            }
        }
    }
}

/// Records that the changes of the origin `name` up to `remote` are applied.
pub(crate) fn record_progress(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    remote: u64,
) -> SqlResult<()> {
    let key = origin_key(name);
    let record = writer.get(&key)?.ok_or_else(|| missing(name))?;
    let local = crate::logical_decoding::log_sequence(&*writer)?
        .saturating_mul(crate::log_positions::POSITION_STEP);
    let origin = Origin {
        remote,
        local,
        ..Origin::decode(name, &record)?
    };
    writer.put(&key, &origin.encode())
}

/// Creates the origin `name` unless it is there.
pub(crate) fn create_if_absent(writer: &mut dyn KeyValueWrite, name: &str) -> SqlResult<()> {
    let known = every(&*writer)?;
    if known.iter().any(|origin| origin.name == name) {
        return Ok(());
    }
    writer.put(
        &origin_key(name),
        &Origin {
            name: name.to_owned(),
            id: free_id(&known)?,
            remote: 0,
            local: 0,
        }
        .encode(),
    )
}

/// Removes the origin `name` if it is there.
pub(crate) fn remove(writer: &mut dyn KeyValueWrite, name: &str) -> SqlResult<()> {
    writer.delete(&origin_mark_key(name))?;
    writer.delete(&origin_key(name)).map(drop)
}

fn free_id(known: &[Origin]) -> SqlResult<u16> {
    (1..u16::MAX)
        .find(|id| !known.iter().any(|origin| origin.id == *id))
        .ok_or_else(|| {
            SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "could not find free replication origin ID",
            )
        })
}

fn identity() -> Arc<TransactionIdentity> {
    Arc::clone(&crate::pg_catalog::statement_settings().transaction)
}

fn check_may_use() -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        "permission denied to use replication origins",
    )
    .with_detail("Only a superuser may use replication origins."))
}

fn stored(name: &str) -> SqlResult<Option<Origin>> {
    let snapshot = crate::pg_catalog::require_snapshot()?;
    Ok(snapshot
        .replication_origins
        .iter()
        .find(|origin| origin.name == name)
        .cloned())
}

fn session_origin() -> SqlResult<SessionOrigin> {
    identity().origin().ok_or_else(|| {
        SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "no replication origin is configured",
        )
    })
}

fn create(name: &str) -> SqlResult<Value> {
    if name.len() > MOST_NAME_BYTES {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "replication origin name is too long",
        )
        .with_detail(format!(
            "Replication origin names must be no longer than {MOST_NAME_BYTES} bytes."
        )));
    }
    if name.starts_with("pg_") || name == "any" || name == "none" {
        return Err(SqlError::new(
            SqlState::RESERVED_NAME,
            format!("replication origin name \"{name}\" is reserved"),
        )
        .with_detail(
            "Origin names \"any\", \"none\", and names starting with \"pg_\" are reserved.",
        ));
    }
    let snapshot = crate::pg_catalog::require_snapshot()?;
    if snapshot
        .replication_origins
        .iter()
        .any(|origin| origin.name == name)
    {
        return Err(exists(name));
    }
    let mut known = snapshot.replication_origins.clone();
    loop {
        let origin = Origin {
            name: name.to_owned(),
            id: free_id(&known)?,
            remote: 0,
            local: 0,
        };
        let queued = ServerAction::Origin(OriginChange::Create(origin.clone()));
        if any_queued(|action| *action == queued) {
            return Ok(Value::Oid(u32::from(origin.id)));
        }
        let taken = any_queued(
            |action| matches!(action, ServerAction::Origin(OriginChange::Create(other)) if other.id == origin.id),
        );
        if !taken {
            queue(queued)?;
            return Ok(Value::Oid(u32::from(origin.id)));
        }
        known.push(origin);
    }
}

fn progress_action(name: String, remote: u64, with_the_transaction: bool) -> SqlResult<Value> {
    queue(ServerAction::Origin(OriginChange::Progress {
        name,
        remote,
        with_the_transaction,
    }))?;
    Ok(Value::Null)
}

fn reached(name: &str) -> SqlResult<Value> {
    let origin = stored(name)?.ok_or_else(|| missing(name))?;
    Ok(if origin.remote == 0 {
        Value::Null
    } else {
        log_value(origin.remote)
    })
}

fn set_up(name: &str) -> SqlResult<Value> {
    if identity().origin().is_some() {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot setup replication origin when one is already setup",
        ));
    }
    stored(name)?.ok_or_else(|| missing(name))?;
    identity().set_origin(Some(SessionOrigin {
        name: name.to_owned(),
        position: None,
    }));
    Ok(Value::Null)
}

fn set_up_transaction(position: &Value, time: &Value) -> SqlResult<Value> {
    let origin = session_origin()?;
    let remote = of_value(position).unwrap_or(0);
    let at = match time {
        Value::TimestampTz(at) => *at,
        _ => 0,
    };
    let name = origin.name.clone();
    identity().set_origin(Some(SessionOrigin {
        position: Some((remote, at)),
        ..origin
    }));
    progress_action(name, remote, true)
}

/// The value of an origin function that returns one.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let first = || values.first().and_then(Value::to_text).unwrap_or_default();
    if !name.starts_with("pg_replication_origin_") {
        return None;
    }
    if let Err(error) = check_may_use() {
        return Some(Err(error));
    }
    let answer = match (name, values) {
        ("pg_replication_origin_create", [_]) => create(&first()),
        ("pg_replication_origin_drop", [_]) => {
            let name = first();
            stored(&name).and_then(|known| {
                known.ok_or_else(|| missing(&name))?;
                queue(ServerAction::Origin(OriginChange::Drop(name.clone())))?;
                Ok(Value::Null)
            })
        }
        ("pg_replication_origin_oid", [_]) => stored(&first())
            .map(|known| known.map_or(Value::Null, |origin| Value::Oid(u32::from(origin.id)))),
        ("pg_replication_origin_session_setup", [_]) => set_up(&first()),
        ("pg_replication_origin_session_reset", []) => session_origin().map(|_| {
            identity().set_origin(None);
            Value::Null
        }),
        ("pg_replication_origin_session_is_setup", []) => {
            Ok(Value::Boolean(identity().origin().is_some()))
        }
        ("pg_replication_origin_session_progress", [_]) => {
            session_origin().and_then(|origin| reached(&origin.name))
        }
        ("pg_replication_origin_xact_setup", [position, time]) => {
            set_up_transaction(position, time)
        }
        ("pg_replication_origin_xact_reset", []) => session_origin().map(|origin| {
            identity().set_origin(Some(SessionOrigin {
                position: None,
                ..origin
            }));
            Value::Null
        }),
        ("pg_replication_origin_advance", [_, position]) => {
            let name = first();
            stored(&name).and_then(|known| {
                known.ok_or_else(|| missing(&name))?;
                progress_action(name.clone(), of_value(position).unwrap_or(0), false)
            })
        }
        ("pg_replication_origin_progress", [_, _]) => reached(&first()),
        _ => return None,
    };
    Some(answer)
}

/// The rows of `pg_show_replication_origin_status`.
pub(crate) fn rows(name: &str, _values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    if name != "pg_show_replication_origin_status" {
        return None;
    }
    Some(crate::pg_catalog::require_snapshot().map(|snapshot| {
        snapshot
            .replication_origins
            .iter()
            .filter(|origin| origin.remote != 0)
            .map(|origin| {
                vec![
                    Value::Oid(u32::from(origin.id)),
                    Value::Text(origin.name.clone()),
                    log_value(origin.remote),
                    log_value(origin.local),
                ]
            })
            .collect()
    }))
}
