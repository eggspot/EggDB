//! Settings kept per table (#143): `ALTER TABLE t SET (eggdb.isolation = '...')` names the
//! weakest isolation a transaction block may run at while it reads or writes the table, and
//! `RESET (eggdb.isolation)` drops it. PostgreSQL's own storage parameters (`fillfactor`,
//! `autovacuum_enabled` and the rest) are accepted and have nothing to tune in EggDB's storage.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{ConcurrentIsolation, KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::HashSet;

pub(crate) const TABLE_SETTING_SPACE: u8 = 0x25;
const RECORD_VERSION: u8 = 1;
const ISOLATION: &str = "eggdb.isolation";
const UNLOGGED: &str = "eggdb.unlogged";

/// How strong an isolation level is, weakest first: snapshot, serializable beside other writers,
/// then strict serializable on the one writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum IsolationStrength {
    Snapshot,
    Serializable,
    StrictSerializable,
}

impl IsolationStrength {
    fn named(text: &str) -> Option<Self> {
        match text.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase().as_str() {
            "snapshot" | "repeatable read" => Some(Self::Snapshot),
            "serializable" => Some(Self::Serializable),
            "strict serializable" => Some(Self::StrictSerializable),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Serializable => "serializable",
            Self::StrictSerializable => "strict serializable",
        }
    }

    /// The strength of a block running beside other writers at `isolation`.
    pub(crate) fn of_concurrent(isolation: ConcurrentIsolation) -> Self {
        match isolation {
            ConcurrentIsolation::Snapshot => Self::Snapshot,
            ConcurrentIsolation::Serializable => Self::Serializable,
        }
    }
}

fn table_prefix(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(TABLE_SETTING_SPACE);
    key.extend_from_slice(table.as_bytes());
    key.push(0);
    key
}

fn setting_key(table: &str, name: &str) -> Vec<u8> {
    let mut key = table_prefix(table);
    key.extend_from_slice(name.as_bytes());
    key
}

fn stored(reader: &dyn KeyValueRead, table: &str, name: &str) -> SqlResult<Option<String>> {
    let Some(value) = reader.get(&setting_key(table, name))? else {
        return Ok(None);
    };
    let [RECORD_VERSION, text @ ..] = value.as_slice() else {
        return Err(crate::encoding::corrupt("table setting"));
    };
    String::from_utf8(text.to_vec())
        .map(Some)
        .map_err(|_| crate::encoding::corrupt("table setting"))
}

/// Applies `SET (name = value, ...)` (a value) or `RESET (name, ...)` (no value) to `table`.
/// Names in the `eggdb.` namespace must be EggDB's own; others are PostgreSQL storage
/// parameters, accepted without effect.
pub(crate) fn change(writer: &mut dyn KeyValueWrite, table: &str, changes: &[(String, Option<String>)]) -> SqlResult<()> {
    for (name, value) in changes {
        let name = name.to_ascii_lowercase();
        if !name.starts_with("eggdb.") {
            continue;
        }
        if name != ISOLATION {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized parameter \"{name}\""),
            ));
        }
        match value {
            Some(value) => {
                let Some(strength) = IsolationStrength::named(value) else {
                    return Err(SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid value for parameter \"{ISOLATION}\": \"{value}\""),
                    )
                    .with_hint("Use strict serializable, serializable or snapshot."));
                };
                let mut record = vec![RECORD_VERSION];
                record.extend_from_slice(strength.name().as_bytes());
                writer.put(&setting_key(table, &name), &record)?;
            }
            None => {
                writer.delete(&setting_key(table, &name))?;
            }
        }
    }
    Ok(())
}

/// Records whether `table` was declared `UNLOGGED`. EggDB keeps such a table as safely as any
/// other, so the word only shows in the catalogs and in dumps.
pub(crate) fn set_unlogged(writer: &mut dyn KeyValueWrite, table: &str, unlogged: bool) -> SqlResult<()> {
    let key = setting_key(table, UNLOGGED);
    if unlogged {
        writer.put(&key, &[RECORD_VERSION])
    } else {
        writer.delete(&key).map(|_| ())
    }
}

/// The internal names of every table declared `UNLOGGED`.
pub(crate) fn unlogged_tables(reader: &dyn KeyValueRead) -> SqlResult<HashSet<String>> {
    let mut prefix = NAMESPACE.to_vec();
    prefix.push(TABLE_SETTING_SPACE);
    let mut suffix = vec![0];
    suffix.extend_from_slice(UNLOGGED.as_bytes());
    let mut found = HashSet::new();
    reader.scan(&prefix, &prefix_end(&prefix), ScanDirection::Forward, &mut |key, _| {
        if let Some(table) = key[prefix.len()..].strip_suffix(suffix.as_slice()) {
            let table = std::str::from_utf8(table).map_err(|_| crate::encoding::corrupt("table setting"))?;
            found.insert(table.to_owned());
        }
        Ok(true)
    })?;
    Ok(found)
}

/// The settings `ALTER TABLE ... SET` gave `table`, in name order.
pub(crate) fn settings_of(reader: &dyn KeyValueRead, table: &str) -> SqlResult<Vec<(String, String)>> {
    let mut settings = every_setting_of(reader, table)?;
    settings.retain(|(name, _)| name != UNLOGGED);
    Ok(settings)
}

fn every_setting_of(reader: &dyn KeyValueRead, table: &str) -> SqlResult<Vec<(String, String)>> {
    let prefix = table_prefix(table);
    let mut found = Vec::new();
    reader.scan(&prefix, &prefix_end(&prefix), ScanDirection::Forward, &mut |key, value| {
        let name = std::str::from_utf8(&key[prefix.len()..]).map_err(|_| crate::encoding::corrupt("table setting"))?;
        let [RECORD_VERSION, text @ ..] = value else {
            return Err(crate::encoding::corrupt("table setting"));
        };
        let text = std::str::from_utf8(text).map_err(|_| crate::encoding::corrupt("table setting"))?;
        found.push((name.to_owned(), text.to_owned()));
        Ok(true)
    })?;
    Ok(found)
}

/// Refuses reading or writing `table` from a block running beside other writers at `isolation`
/// when the table asks for a stronger level.
pub(crate) fn check_isolation(reader: &dyn KeyValueRead, table: &str, isolation: ConcurrentIsolation) -> SqlResult<()> {
    let Some(wanted) = stored(reader, table, ISOLATION)?.as_deref().and_then(IsolationStrength::named) else {
        return Ok(());
    };
    let running = IsolationStrength::of_concurrent(isolation);
    if running >= wanted {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::ACTIVE_SQL_TRANSACTION,
        format!(
            "table \"{table}\" asks for {} transactions, and this one runs at {}",
            wanted.name(),
            running.name()
        ),
    )
    .with_hint(match wanted {
        IsolationStrength::StrictSerializable => "Begin the transaction without an isolation level, or with READ COMMITTED.",
        _ => "Begin the transaction with ISOLATION LEVEL SERIALIZABLE.",
    }))
}

/// Moves `from`'s settings to `to`, when the table is renamed.
pub(crate) fn rename(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    for (name, value) in every_setting_of(writer, from)? {
        writer.delete(&setting_key(from, &name))?;
        let mut record = vec![RECORD_VERSION];
        record.extend_from_slice(value.as_bytes());
        writer.put(&setting_key(to, &name), &record)?;
    }
    Ok(())
}

/// Forgets `table`'s settings, when it is dropped.
pub(crate) fn forget(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    for (name, _) in every_setting_of(writer, table)? {
        writer.delete(&setting_key(table, &name))?;
    }
    Ok(())
}
