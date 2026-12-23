use crate::error::SqlResult;
use crate::memory::WorkMemory;
use crate::store::{ChangedKeys, EntryVisitor, KeyValueRead, KeyValueWrite, ScanDirection};
use std::ops::Bound;

/// Which rows a statement's subqueries read while it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowsRead {
    /// The rows as they are when the subquery runs: the statement reads everything it needs
    /// before it writes.
    AsStored,
    /// The rows as they were before the statement, which its writer remembers: the statement
    /// writes in several steps.
    BeforeStatement,
}

/// A writer that remembers what each key held before its first change, so a statement that
/// writes in several steps can still read the data as it was when it began.
pub(crate) struct RememberingWrite<'w> {
    inner: &'w mut dyn KeyValueWrite,
    changed: ChangedKeys,
    memory: WorkMemory,
}

impl<'w> RememberingWrite<'w> {
    pub(crate) fn new(inner: &'w mut dyn KeyValueWrite) -> Self {
        Self {
            inner,
            changed: ChangedKeys::new(),
            memory: WorkMemory::new(),
        }
    }

    fn remember(&mut self, key: &[u8]) -> SqlResult<()> {
        if self.changed.contains_key(key) {
            return Ok(());
        }
        let held = self.inner.get(key)?;
        self.memory
            .charge(key.len() + held.as_ref().map_or(0, Vec::len))?;
        self.changed.insert(key.to_vec(), held);
        Ok(())
    }
}

impl KeyValueRead for RememberingWrite<'_> {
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

    fn changed_by_statement(&self) -> Option<&ChangedKeys> {
        Some(&self.changed)
    }
}

impl KeyValueWrite for RememberingWrite<'_> {
    fn put(&mut self, key: &[u8], value: &[u8]) -> SqlResult<()> {
        self.remember(key)?;
        self.inner.put(key, value)
    }

    fn put_if_absent(&mut self, key: &[u8], value: &[u8]) -> SqlResult<bool> {
        self.remember(key)?;
        self.inner.put_if_absent(key, value)
    }

    fn delete(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.remember(key)?;
        self.inner.delete(key)
    }

    fn delete_whole_row(&mut self, key: &[u8]) -> SqlResult<bool> {
        self.remember(key)?;
        self.inner.delete_whole_row(key)
    }

    fn store_prefix_in_lsm_tree(&mut self, prefix: &[u8]) -> SqlResult<bool> {
        self.inner.store_prefix_in_lsm_tree(prefix)
    }

    fn commit(self) -> SqlResult<()> {
        Ok(())
    }

    fn rollback(self) -> SqlResult<()> {
        Ok(())
    }
}

/// The data as it was before the running statement, read through the [`RememberingWrite`] the
/// statement writes with. A writer that remembers nothing shows its rows as they are.
pub(crate) struct BeforeStatement<'r> {
    now: &'r dyn KeyValueRead,
    changed: Option<&'r ChangedKeys>,
}

impl<'r> BeforeStatement<'r> {
    pub(crate) fn of(now: &'r dyn KeyValueRead) -> Self {
        Self {
            now,
            changed: now.changed_by_statement(),
        }
    }

    /// The rows `rows_read` tells: these, or the ones the writer has now.
    pub(crate) fn reader(&self, rows_read: RowsRead) -> &dyn KeyValueRead {
        match rows_read {
            RowsRead::AsStored => self.now,
            RowsRead::BeforeStatement => self,
        }
    }

    pub(crate) fn has_changed(&self, key: &[u8]) -> bool {
        self.changed.is_some_and(|changed| changed.contains_key(key))
    }
}

fn comes_first(left: &[u8], right: &[u8], direction: ScanDirection) -> bool {
    match direction {
        ScanDirection::Forward => left < right,
        ScanDirection::Backward => left > right,
    }
}

type Held<'c> = (&'c Vec<u8>, &'c Option<Vec<u8>>);

impl KeyValueRead for BeforeStatement<'_> {
    fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        match self.changed.and_then(|changed| changed.get(key)) {
            Some(held) => Ok(held.clone()),
            None => self.now.get(key),
        }
    }

    fn get_with(
        &self,
        key: &[u8],
        read: &mut dyn FnMut(&[u8]) -> SqlResult<()>,
    ) -> SqlResult<bool> {
        match self.changed.and_then(|changed| changed.get(key)) {
            Some(Some(held)) => read(held).map(|()| true),
            Some(None) => Ok(false),
            None => self.now.get_with(key, read),
        }
    }

    fn scan(
        &self,
        start: &[u8],
        end: &[u8],
        direction: ScanDirection,
        visit: &mut EntryVisitor<'_>,
    ) -> SqlResult<()> {
        let Some(changed) = self.changed.filter(|changed| !changed.is_empty() && start < end) else {
            return self.now.scan(start, end, direction, visit);
        };
        let range = changed.range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)));
        let mut remembered: Box<dyn Iterator<Item = Held<'_>>> = match direction {
            ScanDirection::Forward => Box::new(range),
            ScanDirection::Backward => Box::new(range.rev()),
        };
        let mut next = remembered.next();
        let mut wants_more = true;
        self.now.scan(start, end, direction, &mut |key, value| {
            while let Some((earlier, held)) = next {
                if !comes_first(earlier, key, direction) {
                    break;
                }
                next = remembered.next();
                if let Some(held) = held {
                    wants_more = visit(earlier, held)?;
                    if !wants_more {
                        return Ok(false);
                    }
                }
            }
            let held = match next {
                Some((changed_key, held)) if changed_key.as_slice() == key => {
                    next = remembered.next();
                    held.as_deref()
                }
                _ => Some(value),
            };
            if let Some(held) = held {
                wants_more = visit(key, held)?;
            }
            Ok(wants_more)
        })?;
        while wants_more {
            let Some((key, held)) = next else {
                break;
            };
            next = remembered.next();
            if let Some(held) = held {
                wants_more = visit(key, held)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Entries(BTreeMap<Vec<u8>, Vec<u8>>);

    impl KeyValueRead for Entries {
        fn get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
            Ok(self.0.get(key).cloned())
        }

        fn scan(
            &self,
            start: &[u8],
            end: &[u8],
            direction: ScanDirection,
            visit: &mut EntryVisitor<'_>,
        ) -> SqlResult<()> {
            let mut found: Vec<(&Vec<u8>, &Vec<u8>)> = self
                .0
                .iter()
                .filter(|(key, _)| key.as_slice() >= start && key.as_slice() < end)
                .collect();
            if direction == ScanDirection::Backward {
                found.reverse();
            }
            for (key, value) in found {
                if !visit(key, value)? {
                    break;
                }
            }
            Ok(())
        }
    }

    impl KeyValueWrite for Entries {
        fn put(&mut self, key: &[u8], value: &[u8]) -> SqlResult<()> {
            self.0.insert(key.to_vec(), value.to_vec());
            Ok(())
        }

        fn delete(&mut self, key: &[u8]) -> SqlResult<bool> {
            Ok(self.0.remove(key).is_some())
        }

        fn commit(self) -> SqlResult<()> {
            Ok(())
        }

        fn rollback(self) -> SqlResult<()> {
            Ok(())
        }
    }

    fn scanned(reader: &dyn KeyValueRead, direction: ScanDirection, most: usize) -> Vec<String> {
        let mut found = Vec::new();
        reader
            .scan(b"a", b"z", direction, &mut |key, value| {
                found.push(format!(
                    "{}={}",
                    String::from_utf8_lossy(key),
                    String::from_utf8_lossy(value)
                ));
                Ok(found.len() < most)
            })
            .unwrap();
        found
    }

    #[test]
    fn a_statement_reads_what_every_key_held_before_it_wrote() {
        let mut entries = Entries::default();
        for key in ["b", "d", "f"] {
            entries.put(key.as_bytes(), b"old").unwrap();
        }
        let mut writer = RememberingWrite::new(&mut entries);
        writer.put(b"a", b"new").unwrap();
        writer.put(b"d", b"new").unwrap();
        writer.put(b"d", b"newer").unwrap();
        writer.delete(b"f").unwrap();
        writer.put(b"g", b"new").unwrap();
        assert_eq!(
            scanned(&writer, ScanDirection::Forward, 9),
            ["a=new", "b=old", "d=newer", "g=new"]
        );
        let before = BeforeStatement::of(&writer);
        assert_eq!(
            scanned(&before, ScanDirection::Forward, 9),
            ["b=old", "d=old", "f=old"]
        );
        assert_eq!(
            scanned(&before, ScanDirection::Backward, 9),
            ["f=old", "d=old", "b=old"]
        );
        assert_eq!(scanned(&before, ScanDirection::Backward, 1), ["f=old"]);
        assert_eq!(scanned(&before, ScanDirection::Forward, 2), ["b=old", "d=old"]);
        assert_eq!(before.get(b"a").unwrap(), None);
        assert_eq!(before.get(b"d").unwrap(), Some(b"old".to_vec()));
        assert!(!before.get_with(b"g", &mut |_| Ok(())).unwrap());
        assert!(before.has_changed(b"f") && !before.has_changed(b"b"));
    }
}
