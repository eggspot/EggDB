//! The table definitions captured changes are decoded with (#319): a capture record holds rows
//! as their table stored them when it was written, so each commit that changes a table's
//! columns, key, name or id keeps the definition it replaced, numbered with the commit's capture
//! sequence, until every consumer has passed it.

use crate::cdc::CapturedKey;
use crate::encoding::{TableDefinition, decode_row, prefix_end, table_key};
use crate::error::SqlResult;
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::Value;
use std::collections::HashMap;

const HISTORY_PREFIX: &[u8] = b"\xffCOL\x00\x7fcapture-definition\x00";
const REPLACED: u8 = 1;
const COPIED: u8 = 2;

/// Whether `key` holds a table's definition.
pub fn is_definition_key(key: &[u8]) -> bool {
    crate::encoding::is_table_key(key)
}

/// Whether capture without triggers follows `key`: a table's row, its truncate mark, a message
/// for logical decoding, the mark of a transaction that applies another server's changes, or a
/// table's definition, which decoding needs once the table changes (#319).
pub fn is_captured_key(key: &[u8]) -> bool {
    crate::cdc::is_row_key(key)
        || is_definition_key(key)
        || crate::replication_messages::is_message_key(key)
        || crate::replication_origins::marked_origin(key).is_some()
}

fn history_key(table_id: u32, sequence: u64) -> Vec<u8> {
    let mut key = HISTORY_PREFIX.to_vec();
    key.extend_from_slice(&table_id.to_be_bytes());
    key.extend_from_slice(&sequence.to_be_bytes());
    key
}

fn history_position(key: &[u8]) -> Option<(u32, u64)> {
    let rest = key.strip_prefix(HISTORY_PREFIX)?;
    let id = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
    Some((id, u64::from_be_bytes(rest.get(4..)?.try_into().ok()?)))
}

fn replaced_entry(name: &str, stored: &[u8]) -> Vec<u8> {
    let mut entry = vec![REPLACED];
    entry.extend_from_slice(&(name.len() as u64).to_le_bytes());
    entry.extend_from_slice(name.as_bytes());
    entry.extend_from_slice(stored);
    entry
}

fn read_entry(entry: &[u8]) -> SqlResult<Option<TableDefinition>> {
    let damaged = || crate::encoding::corrupt("captured table definition");
    match entry.split_first() {
        Some((&COPIED, [])) => Ok(None),
        Some((&REPLACED, rest)) => {
            let length = rest
                .get(..8)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u64::from_le_bytes)
                .and_then(|length| usize::try_from(length).ok())
                .ok_or_else(damaged)?;
            let end = length.checked_add(8).ok_or_else(damaged)?;
            let name = rest
                .get(8..end)
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .ok_or_else(damaged)?;
            TableDefinition::decode(name, rest.get(end..).ok_or_else(damaged)?).map(Some)
        }
        _ => Err(damaged()),
    }
}

fn described(key: &[u8], stored: Option<&Vec<u8>>) -> Option<TableDefinition> {
    let stored = stored.filter(|stored| !crate::encoding::is_view_record(stored))?;
    let name = std::str::from_utf8(key.get(table_key("").len()..)?).ok()?;
    TableDefinition::decode(name, stored).ok()
}

/// What the commit captured as `sequence` keeps about the table definitions it changed, as keys
/// and values to store: the definition each table had before when its rows are described
/// differently afterwards, and a mark for the table id an `ALTER TABLE` that ran in steps copied
/// the rows into, whose earlier rows are copies and no changes.
pub fn definition_history(sequence: u64, changed: &[CapturedKey]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let after: HashMap<u32, TableDefinition> = changed
        .iter()
        .filter_map(|(key, _, after)| described(key, after.as_ref()))
        .map(|definition| (definition.id, definition))
        .collect();
    let mut entries = Vec::new();
    for (key, before, _) in changed {
        let (Some(old), Some(stored)) = (described(key, before.as_ref()), before) else {
            continue;
        };
        let described_the_same = after.get(&old.id).is_some_and(|new| {
            new.name == old.name && new.columns == old.columns && new.primary_key == old.primary_key
        });
        if !described_the_same {
            entries.push((
                history_key(old.id, sequence),
                replaced_entry(&old.name, stored),
            ));
        }
        if let Some(copy) = old
            .rebuild
            .as_deref()
            .filter(|copy| after.contains_key(&copy.id))
        {
            entries.push((history_key(copy.id, sequence), vec![COPIED]));
        }
    }
    entries
}

/// Removes the kept definitions no capture record after `through` needs.
pub(crate) fn prune(write: &mut dyn crate::store::KeyValueWrite, through: u64) -> SqlResult<()> {
    let read: &dyn KeyValueRead = &*write;
    let mut stale = Vec::new();
    read.scan(
        HISTORY_PREFIX,
        &prefix_end(HISTORY_PREFIX),
        ScanDirection::Forward,
        &mut |key, _| {
            if history_position(key).is_none_or(|(_, sequence)| sequence <= through) {
                stale.push(key.to_vec());
            }
            Ok(true)
        },
    )?;
    for key in &stale {
        write.delete(key)?;
    }
    Ok(())
}

/// One captured row, decoded with the definition its table had at that commit.
pub(crate) struct CapturedRow<'t> {
    pub(crate) definition: &'t TableDefinition,
    pub(crate) before: Option<Vec<Value>>,
    pub(crate) after: Option<Vec<Value>>,
}

/// Every table's definition at every capture record still kept.
pub(crate) struct CapturedTables {
    current: HashMap<u32, TableDefinition>,
    history: HashMap<u32, Vec<(u64, Option<TableDefinition>)>>,
}

impl CapturedTables {
    pub(crate) fn load(reader: &dyn KeyValueRead) -> SqlResult<Self> {
        let current = crate::cdc::table_definitions(reader)?;
        let mut history: HashMap<u32, Vec<(u64, Option<TableDefinition>)>> = HashMap::new();
        reader.scan(
            HISTORY_PREFIX,
            &prefix_end(HISTORY_PREFIX),
            ScanDirection::Forward,
            &mut |key, entry| {
                if let Some((id, sequence)) = history_position(key) {
                    history
                        .entry(id)
                        .or_default()
                        .push((sequence, read_entry(entry)?));
                }
                Ok(true)
            },
        )?;
        Ok(Self { current, history })
    }

    fn before(&self, table_id: u32, sequence: u64) -> Option<&TableDefinition> {
        let kept = self.history.get(&table_id).and_then(|entries| {
            entries
                .iter()
                .find(|(replaced_at, _)| *replaced_at >= sequence)
        });
        match kept {
            Some((_, definition)) => definition.as_ref(),
            None => self.current.get(&table_id),
        }
    }

    /// The definition the table `table_id` has after the commit captured as `sequence`, `None`
    /// once it is dropped and while its rows are only copies an `ALTER TABLE` makes.
    pub(crate) fn after(&self, table_id: u32, sequence: u64) -> Option<&TableDefinition> {
        let copied_here = self.history.get(&table_id).is_some_and(|entries| {
            entries
                .iter()
                .any(|(at, definition)| *at == sequence && definition.is_none())
        });
        if copied_here {
            return None;
        }
        self.before(table_id, sequence.saturating_add(1))
    }

    /// The row change `captured` as commit `sequence` stored it. `None` for a key that is no
    /// row, a row of a table the commit dropped, and a row only a table rewrite touched.
    pub(crate) fn row(
        &self,
        sequence: u64,
        captured: &CapturedKey,
    ) -> SqlResult<Option<CapturedRow<'_>>> {
        let (key, before, after) = captured;
        let Some(table_id) = row_table(key) else {
            return Ok(None);
        };
        let (Some(known), Some(left)) = (
            self.before(table_id, sequence),
            self.after(table_id, sequence),
        ) else {
            return Ok(None);
        };
        let old = before
            .as_deref()
            .map(|stored| decode_row(stored, &known.columns))
            .transpose()?;
        let Some(new) = after
            .as_deref()
            .map(|stored| decode_row(stored, &left.columns))
            .transpose()?
        else {
            return Ok(old.map(|old| CapturedRow {
                definition: known,
                before: Some(old),
                after: None,
            }));
        };
        let Some(old) = old else {
            return Ok(Some(CapturedRow {
                definition: left,
                before: None,
                after: Some(new),
            }));
        };
        if known.columns == left.columns {
            return Ok(Some(CapturedRow {
                definition: left,
                before: Some(old),
                after: Some(new),
            }));
        }
        if only_rewritten(known, &old, left, &new) {
            return Ok(None);
        }
        Ok(Some(CapturedRow {
            definition: left,
            before: Some(moved_to(known, old, left)),
            after: Some(new),
        }))
    }
}

/// The table the row key `key` belongs to.
pub(crate) fn row_table(key: &[u8]) -> Option<u32> {
    if !crate::encoding::is_row_key(key) {
        return None;
    }
    let id_at = crate::encoding::NAMESPACE.len() + 1;
    Some(u32::from_be_bytes(
        key.get(id_at..id_at + 4)?.try_into().ok()?,
    ))
}

fn position_before(known: &TableDefinition, left: &TableDefinition, index: usize) -> Option<usize> {
    let name = &left.columns.get(index)?.name;
    known
        .columns
        .iter()
        .position(|column| column.name == *name)
        .or_else(|| (known.columns.len() == left.columns.len()).then_some(index))
}

fn only_rewritten(
    known: &TableDefinition,
    old: &[Value],
    left: &TableDefinition,
    new: &[Value],
) -> bool {
    left.columns.iter().enumerate().all(|(index, column)| {
        match position_before(known, left, index) {
            Some(at) if known.columns[at].sql_type == column.sql_type => {
                old.get(at) == new.get(index)
            }
            _ => true,
        }
    })
}

fn moved_to(known: &TableDefinition, old: Vec<Value>, left: &TableDefinition) -> Vec<Value> {
    (0..left.columns.len())
        .map(|index| {
            position_before(known, left, index)
                .and_then(|at| old.get(at).cloned())
                .unwrap_or(Value::Null)
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cdc::{CAPTURE_PREFIX, encode_capture, table_definitions};
    use crate::memory_store::MemoryStore;
    use crate::store::{KeyValueStore, KeyValueWrite};

    type Stored = std::collections::BTreeMap<Vec<u8>, Vec<u8>>;

    fn captured_keys(store: &MemoryStore) -> Stored {
        let read = store.begin_read().unwrap();
        let mut found = Stored::new();
        read.scan(
            crate::encoding::NAMESPACE,
            &prefix_end(crate::encoding::NAMESPACE),
            ScanDirection::Forward,
            &mut |key, value| {
                if is_captured_key(key) {
                    found.insert(key.to_vec(), value.to_vec());
                }
                Ok(true)
            },
        )
        .unwrap();
        found
    }

    pub(crate) fn run_captured(store: &MemoryStore, sequence: u64, statements: &str) {
        let before = captured_keys(store);
        crate::Session::new(store)
            .execute(statements, &mut |_| {})
            .unwrap();
        let after = captured_keys(store);
        let changed: Vec<CapturedKey> = before
            .keys()
            .chain(after.keys().filter(|key| !before.contains_key(*key)))
            .filter(|key| before.get(*key) != after.get(*key))
            .map(|key| {
                (
                    key.clone(),
                    before.get(key).cloned(),
                    after.get(key).cloned(),
                )
            })
            .collect();
        let (definitions, rows): (Vec<_>, Vec<_>) = changed
            .into_iter()
            .partition(|(key, _, _)| is_definition_key(key));
        let mut writer = store.begin_write().unwrap();
        for (key, value) in definition_history(sequence, &definitions) {
            writer.put(&key, &value).unwrap();
        }
        let mut key = CAPTURE_PREFIX.to_vec();
        key.extend_from_slice(&sequence.to_be_bytes());
        writer.put(&key, &encode_capture(&rows)).unwrap();
        writer.commit().unwrap();
    }

    fn shown(store: &MemoryStore) -> Vec<String> {
        let read = store.begin_read().unwrap();
        crate::logical_decoding::decode_after(&read, 0, 100)
            .unwrap()
            .iter()
            .flat_map(|transaction| {
                transaction
                    .changes
                    .iter()
                    .map(move |change| (transaction.lsn, change))
            })
            .map(|(lsn, change)| {
                let row = change.after.as_ref().or(change.before.as_ref()).unwrap();
                let pairs: Vec<String> = change
                    .columns
                    .iter()
                    .zip(row)
                    .map(|((name, _), value)| {
                        format!(
                            "{name}={}",
                            value.to_text().unwrap_or_else(|| "null".to_owned())
                        )
                    })
                    .collect();
                format!(
                    "{lsn} {:?} {} {}",
                    change.operation,
                    change.table,
                    pairs.join(" ")
                )
            })
            .collect()
    }

    #[test]
    fn changes_decode_with_the_definition_their_table_had() {
        let store = MemoryStore::default();
        run_captured(
            &store,
            1,
            "CREATE TABLE eggs (id INTEGER PRIMARY KEY, colour TEXT, size INTEGER)",
        );
        run_captured(&store, 2, "INSERT INTO eggs VALUES (1, 'brown', 5)");
        run_captured(&store, 3, "ALTER TABLE eggs DROP COLUMN colour");
        run_captured(&store, 4, "INSERT INTO eggs VALUES (2, 6)");
        run_captured(&store, 5, "ALTER TABLE eggs RENAME TO nest");
        run_captured(&store, 6, "UPDATE nest SET size = 7 WHERE id = 1");
        run_captured(&store, 7, "DROP TABLE nest");
        assert_eq!(
            shown(&store),
            [
                "2 Insert eggs id=1 colour=brown size=5",
                "4 Insert eggs id=2 size=6",
                "6 Update nest id=1 size=7",
            ]
        );
        assert!(
            table_definitions(&store.begin_read().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pruning_keeps_the_newest_record_and_the_definitions_later_ones_need() {
        let store = MemoryStore::default();
        run_captured(
            &store,
            1,
            "CREATE TABLE eggs (id INTEGER PRIMARY KEY, colour TEXT)",
        );
        run_captured(&store, 2, "INSERT INTO eggs VALUES (1, 'brown')");
        run_captured(&store, 3, "ALTER TABLE eggs DROP COLUMN colour");
        let mut write: Box<dyn crate::store::BoxedWrite + '_> =
            Box::new(store.begin_write().unwrap());
        crate::logical_decoding::set_cdc_position(write.as_mut(), 1).unwrap();
        assert_eq!(crate::logical_decoding::prune(&mut write, 100).unwrap(), 1);
        write.commit_boxed().unwrap();
        assert_eq!(shown(&store), ["2 Insert eggs id=1 colour=brown"]);
        let mut write: Box<dyn crate::store::BoxedWrite + '_> =
            Box::new(store.begin_write().unwrap());
        crate::logical_decoding::set_cdc_position(write.as_mut(), 3).unwrap();
        assert_eq!(crate::logical_decoding::prune(&mut write, 100).unwrap(), 1);
        write.commit_boxed().unwrap();
        assert_eq!(
            crate::logical_decoding::capture_lsn(&store.begin_read().unwrap()).unwrap(),
            3
        );
    }
}
