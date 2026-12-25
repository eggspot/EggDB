//! What an embedding program may watch and refuse in a session: the rows its statements change,
//! its commits and its rollbacks, as SQLite's hooks give them.

use crate::encoding::{TableDefinition, decode_row, table_key};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{
    BoxedWrite, EntryVisitor, KeyValueRead, KeyValueWrite, ScanDirection, SnapshotHandle,
};
use crate::types::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// One row a statement changed.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservedChange {
    /// The schema of the table: `main`, or the name of an attached database.
    pub schema: String,
    /// The table.
    pub table: String,
    /// The table's column names.
    pub columns: Vec<String>,
    /// The places of its primary key's columns, in key order; empty when it declares none.
    pub primary_key: Vec<usize>,
    /// The row's rowid; `None` in a `WITHOUT ROWID` table.
    pub rowid: Option<i64>,
    /// The row before, for an update or a delete.
    pub before: Option<Vec<Value>>,
    /// The row after, for an insert or an update.
    pub after: Option<Vec<Value>>,
    /// How many triggers and foreign key actions the change was made inside.
    pub depth: usize,
}

/// A program that watches a session. Its methods run on the session's thread, inside the call
/// that runs the statement, and must not use the session.
pub trait SessionObserver: Send + Sync {
    /// Whether [`SessionObserver::row_changed`] is to be called; reading the rows costs time.
    fn watches_rows(&self) -> bool {
        false
    }

    /// A statement changed a row. Called in the order of the changes, before the commit that
    /// keeps them.
    fn row_changed(&self, _change: &ObservedChange) {}

    /// A transaction that wrote is about to commit; `false` rolls it back instead.
    fn before_commit(&self) -> bool {
        true
    }

    /// A transaction that wrote has committed.
    fn committed(&self) {}

    /// A transaction that wrote was rolled back.
    fn rolled_back(&self) {}
}

struct RawChange {
    key: Vec<u8>,
    before: Option<Vec<u8>>,
    after: Option<Vec<u8>>,
    depth: usize,
}

#[derive(Default)]
struct Watched {
    pending: Vec<RawChange>,
    names: HashMap<u32, (String, bool)>,
}

/// A session's observer and the changes it has not been told of yet.
#[derive(Clone)]
pub(crate) struct Observation {
    observer: Arc<dyn SessionObserver>,
    watched: Arc<Mutex<Watched>>,
}

fn load_names(reader: &dyn KeyValueRead) -> SqlResult<HashMap<u32, (String, bool)>> {
    let mut names = HashMap::new();
    for definition in crate::indexes::every_table(reader)? {
        let without_rowid = crate::schema::read_table(reader, &definition.name)?
            .map(|table| crate::session::kept_create_text(reader, &table))
            .transpose()?
            .is_some_and(|sql| eggdb_sqlite_format::creates_without_rowid(&sql));
        names.insert(definition.id, (definition.name, without_rowid));
    }
    Ok(names)
}

fn rowid_of(definition: &TableDefinition, key: &[u8], row: &[Value]) -> Option<i64> {
    match definition.auto_increment_column() {
        Some(alias) if definition.primary_key == [alias] => row.get(alias)?.as_integer(),
        _ => Some(crate::system_columns::sqlite_rowid(definition, key)),
    }
}

impl Observation {
    pub(crate) fn of(observer: Arc<dyn SessionObserver>) -> Self {
        Self {
            observer,
            watched: Arc::default(),
        }
    }

    fn watched(&self) -> std::sync::MutexGuard<'_, Watched> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets the changes of a statement that failed and was undone.
    pub(crate) fn forget(&self) {
        self.watched().pending.clear();
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.watched().pending.is_empty()
    }

    /// Tells the observer the changes made since the last call, reading their tables from
    /// `reader`.
    pub(crate) fn report(&self, reader: &dyn KeyValueRead) -> SqlResult<()> {
        let pending = std::mem::take(&mut self.watched().pending);
        let mut definitions: HashMap<u32, Option<Arc<TableDefinition>>> = HashMap::new();
        for change in pending {
            let Some(id) = crate::capture_history::row_table(&change.key) else {
                continue;
            };
            let known = self.watched().names.get(&id).cloned();
            let (name, without_rowid) = match known {
                Some(known) => known,
                None => {
                    let names = load_names(reader)?;
                    let found = names.get(&id).cloned();
                    self.watched().names = names;
                    match found {
                        Some(found) => found,
                        None => continue,
                    }
                }
            };
            let definition = match definitions.get(&id) {
                Some(found) => found.clone(),
                None => {
                    let found = match reader.get(&table_key(&name))? {
                        Some(bytes) => Some(Arc::new(TableDefinition::decode(&name, &bytes)?)),
                        None => None,
                    };
                    definitions.insert(id, found.clone());
                    found
                }
            };
            let Some(definition) = definition else {
                continue;
            };
            let decoded = |bytes: Option<&Vec<u8>>| {
                bytes
                    .map(|bytes| decode_row(bytes, &definition.columns))
                    .transpose()
            };
            let before = decoded(change.before.as_ref())?;
            let after = decoded(change.after.as_ref())?;
            let Some(row) = after.as_ref().or(before.as_ref()) else {
                continue;
            };
            let rowid = if without_rowid {
                None
            } else {
                rowid_of(&definition, &change.key, row)
            };
            let schema = crate::schemas::schema_of(&definition.name);
            self.observer.row_changed(&ObservedChange {
                schema: match schema {
                    "" | crate::schemas::DEFAULT_SCHEMA => "main".to_owned(),
                    other => other.to_owned(),
                },
                table: crate::schemas::base_name(&definition.name).to_owned(),
                columns: definition
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect(),
                primary_key: definition.primary_key.clone(),
                rowid,
                before,
                after,
                depth: change.depth,
            });
        }
        Ok(())
    }
}

/// A write transaction that notes the rows it changes and asks the observer before it commits.
pub(crate) struct ObservedWrite<'s> {
    inner: Box<dyn BoxedWrite + 's>,
    observation: Observation,
    watches_rows: bool,
    wrote: RefCell<bool>,
}

pub(crate) fn observed<'s>(
    inner: Box<dyn BoxedWrite + 's>,
    observation: Option<&Observation>,
) -> Box<dyn BoxedWrite + 's> {
    match observation {
        None => inner,
        Some(observation) => Box::new(ObservedWrite {
            inner,
            watches_rows: observation.observer.watches_rows(),
            observation: observation.clone(),
            wrote: RefCell::new(false),
        }),
    }
}

impl ObservedWrite<'_> {
    fn note(&mut self, key: &[u8], after: Option<&[u8]>) -> SqlResult<()> {
        self.wrote.replace(true);
        if !self.watches_rows {
            return Ok(());
        }
        if crate::encoding::is_table_key(key) {
            self.observation.watched().names.clear();
        }
        if !crate::encoding::is_row_key(key) {
            return Ok(());
        }
        let before = self.inner.get(key)?;
        if before.as_deref() == after {
            return Ok(());
        }
        self.observation.watched().pending.push(RawChange {
            key: key.to_vec(),
            before,
            after: after.map(<[u8]>::to_vec),
            depth: crate::triggers::trigger_depth(),
        });
        Ok(())
    }
}

impl KeyValueRead for ObservedWrite<'_> {
    fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn get_with(
        &self,
        key: &[u8],
        read: &mut dyn FnMut(&[u8]) -> SqlResult<()>,
    ) -> SqlResult<bool> {
        self.inner.get_with(key, read)
    }

    fn scan(
        &self,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        self.inner.scan(start, end, direction, visit)
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }

    fn snapshot_handle(&self) -> Option<SnapshotHandle> {
        self.inner.snapshot_handle()
    }

    fn collection_names(&self) -> SqlResult<Vec<String>> {
        self.inner.collection_names()
    }

    fn has_collection(&self, name: &str) -> SqlResult<bool> {
        self.inner.has_collection(name)
    }

    fn collection_get(&self, name: &str, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.inner.collection_get(name, key)
    }

    fn collection_scan(
        &self,
        name: &str,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        self.inner
            .collection_scan(name, start, end, direction, visit)
    }
}

impl KeyValueWrite for ObservedWrite<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> SqlResult<()> {
        self.note(key, Some(value))?;
        self.inner.put(key, value)
    }

    fn put_if_absent(&mut self, key: &[u8], value: &[u8]) -> SqlResult<bool> {
        if self.inner.get(key)?.is_some() {
            return Ok(false);
        }
        self.put(key, value)?;
        Ok(true)
    }

    fn delete(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.note(key, None)?;
        self.inner.delete(key)
    }

    fn delete_whole_row(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.note(key, None)?;
        self.inner.delete_whole_row(key)
    }

    fn store_prefix_in_lsm_tree(&mut self, prefix: &[u8]) -> SqlResult<bool> {
        self.inner.store_prefix_in_lsm_tree(prefix)
    }

    fn put_with_expiry(&mut self, key: &[u8], value: &[u8], ttl: Duration) -> SqlResult<()> {
        self.inner.put_with_expiry(key, value, ttl)
    }

    fn collection_put(
        &mut self,
        name: &str,
        key: &[u8],
        value: &[u8],
        ttl: Option<Duration>,
    ) -> SqlResult<bool> {
        self.inner.collection_put(name, key, value, ttl)
    }

    fn collection_delete(&mut self, name: &str, key: &[u8]) -> SqlResult<Option<bool>> {
        self.inner.collection_delete(name, key)
    }

    fn create_collection(&mut self, name: &str) -> SqlResult<bool> {
        self.inner.create_collection(name)
    }

    fn start_change_journal(&mut self) -> bool {
        self.inner.start_change_journal()
    }

    fn take_change_journal(&mut self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        self.inner.take_change_journal()
    }

    fn restore(&mut self, key: &[u8], previous: Option<&[u8]>) -> SqlResult<()> {
        self.note(key, previous)?;
        self.inner.restore(key, previous)
    }

    fn commit(self) -> SqlResult<()> {
        if !*self.wrote.borrow() {
            return self.inner.commit_boxed();
        }
        self.observation.report(self.inner.as_ref())?;
        if !self.observation.observer.before_commit() {
            self.inner.rollback_boxed()?;
            self.observation.observer.rolled_back();
            return Err(
                SqlError::new(SqlState::CHECK_VIOLATION, "constraint failed").with_sqlite_code(531),
            );
        }
        self.inner.commit_boxed()?;
        self.observation.observer.committed();
        Ok(())
    }

    fn rollback(self) -> SqlResult<()> {
        self.observation.forget();
        let wrote = *self.wrote.borrow();
        self.inner.rollback_boxed()?;
        if wrote {
            self.observation.observer.rolled_back();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_store::MemoryStore;
    use crate::{Dialect, Session};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Log {
        changes: Mutex<Vec<String>>,
        refuses: AtomicBool,
        commits: AtomicUsize,
        rollbacks: AtomicUsize,
    }

    impl SessionObserver for Log {
        fn watches_rows(&self) -> bool {
            true
        }

        fn row_changed(&self, change: &ObservedChange) {
            let kind = match (&change.before, &change.after) {
                (None, _) => "insert",
                (_, None) => "delete",
                _ => "update",
            };
            let line = format!(
                "{kind} {} {:?} at {}",
                change.table, change.rowid, change.depth
            );
            self.changes.lock().unwrap().push(line);
        }

        fn before_commit(&self) -> bool {
            !self.refuses.load(Ordering::Relaxed)
        }

        fn committed(&self) {
            self.commits.fetch_add(1, Ordering::Relaxed);
        }

        fn rolled_back(&self) {
            self.rollbacks.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn an_observer_sees_each_row_and_can_refuse_a_commit() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::Sqlite);
        session
            .execute(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
                 CREATE TABLE log (v TEXT);
                 CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (new.v); END",
                &mut |_| {},
            )
            .unwrap();
        let log = Arc::new(Log::default());
        session.set_observer(Some(Arc::clone(&log) as Arc<dyn SessionObserver>));
        session
            .execute(
                "INSERT INTO t VALUES (7, 'a'); UPDATE t SET v = 'b'; DELETE FROM t",
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            *log.changes.lock().unwrap(),
            [
                "insert t Some(7) at 0",
                "insert log Some(1) at 1",
                "update t Some(7) at 0",
                "delete t Some(7) at 0",
            ]
        );
        assert_eq!(log.commits.load(Ordering::Relaxed), 3);
        log.refuses.store(true, Ordering::Relaxed);
        let refused = session
            .execute("INSERT INTO t VALUES (8, 'c')", &mut |_| {})
            .unwrap_err();
        assert_eq!(refused.vendor_code(), Some(531));
        assert_eq!(log.rollbacks.load(Ordering::Relaxed), 1);
        session.set_observer(None);
        let mut count = Vec::new();
        session
            .execute("SELECT count(*) FROM t", &mut |result| {
                count.extend(result.rows)
            })
            .unwrap();
        assert_eq!(count, [[Value::BigInt(0)]]);
    }
}
