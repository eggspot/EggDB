use super::{Block, Session};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::logical_decoding::{DecodedTransaction, decode_after, log_sequence, number, prune, slot_key, valid_slot_name};
use crate::replication_slots::{PGOUTPUT, Slot, SlotUse, advanced};
use crate::store::KeyValueRead;

impl Session<'_> {
    pub(super) fn with_block_reader<T>(&mut self, read: impl FnOnce(&dyn KeyValueRead) -> SqlResult<T>) -> SqlResult<T> {
        match &self.block {
            Block::Reading(reader) => read(reader.as_ref()),
            Block::Writing(writer) => read(&**writer),
            _ => {
                let reader = self.store.begin_boxed_read()?;
                read(reader.as_ref())
            }
        }
    }

    /// The capture position this session sees: inside a transaction block, the one its
    /// snapshot holds, which is the consistent point of a slot created with that snapshot.
    pub fn current_capture_lsn(&mut self) -> SqlResult<u64> {
        self.with_block_reader(log_sequence)
    }

    /// Creates the logical replication slot `name` at the capture position the session sees,
    /// and returns that position (D1031).
    pub fn create_logical_slot(&mut self, name: &str) -> SqlResult<u64> {
        valid_slot_name(name)?;
        let lsn = self.current_capture_lsn()?;
        let mut write = self.store.begin_boxed_write()?;
        if write
            .get(&slot_key(name))?
            .is_some_and(|record| !Slot::decode(name, &record).is_abandoned())
        {
            return Err(SqlError::new(SqlState::DUPLICATE_OBJECT, format!("replication slot \"{name}\" already exists")));
        }
        let slot = Slot {
            name: name.to_owned(),
            sequence: lsn,
            plugin: Some(PGOUTPUT.to_owned()),
            two_phase: false,
            failover: false,
            reserved: true,
            owner: None,
            created_at: lsn,
        };
        write.put(&slot_key(name), &slot.encode())?;
        write.commit_boxed()?;
        Ok(lsn)
    }

    /// Takes the slot `name` for this session until the answer is dropped.
    ///
    /// # Errors
    ///
    /// Another session reads from the slot.
    pub fn use_logical_slot(&mut self, name: &str) -> SqlResult<SlotUse> {
        if matches!(self.block, Block::None) {
            self.settings.transaction.takes_snapshot(self.store.erased_store_id());
        }
        let transaction = &self.settings.transaction;
        SlotUse::take(transaction.store_key(), name, transaction.session_number(), transaction.backend_pid())
    }

    /// Counts what was sent from the slot `name`, for `pg_stat_replication_slots`.
    pub fn count_decoded(&self, name: &str, transactions: u64, bytes: u64) {
        crate::replication_slots::note_decoded(self.settings.transaction.store_key(), name, transactions, bytes);
    }

    /// Drops the slot `name`, letting the capture records it held go.
    pub fn drop_logical_slot(&mut self, name: &str) -> SqlResult<()> {
        let _held = self.use_logical_slot(name)?;
        let mut write = self.store.begin_boxed_write()?;
        if !write.delete(&slot_key(name))? {
            return Err(SqlError::new(SqlState::UNDEFINED_OBJECT, format!("replication slot \"{name}\" does not exist")));
        }
        prune(&mut write, usize::MAX)?;
        write.commit_boxed()
    }

    /// The slot's confirmed position.
    pub fn logical_slot_position(&mut self, name: &str) -> SqlResult<u64> {
        let reader = self.store.begin_boxed_read()?;
        reader
            .get(&slot_key(name))?
            .as_deref()
            .and_then(number)
            .ok_or_else(|| SqlError::new(SqlState::UNDEFINED_OBJECT, format!("replication slot \"{name}\" does not exist")))
    }

    /// Records that the slot's subscriber applied everything up to `lsn`, and removes the
    /// capture records nobody needs any more.
    pub fn confirm_logical_slot(&mut self, name: &str, lsn: u64) -> SqlResult<()> {
        let mut write = self.store.begin_boxed_write()?;
        let Some(record) = write.get(&slot_key(name))? else {
            return Err(SqlError::new(SqlState::UNDEFINED_OBJECT, format!("replication slot \"{name}\" does not exist")));
        };
        if lsn > number(&record).unwrap_or(0) {
            write.put(&slot_key(name), &advanced(&record, lsn))?;
            prune(&mut write, 10_000)?;
        }
        write.commit_boxed()
    }

    /// Which changes the publications `names` send (D1245).
    ///
    /// # Errors
    ///
    /// A publication that does not exist.
    pub fn publication_filter(&mut self, names: &[String]) -> SqlResult<crate::publications::PublicationFilter> {
        let reader = self.store.begin_boxed_read()?;
        crate::publications::filter(reader.as_ref(), names)
    }

    /// The captured transactions after `lsn`, at most `limit`, decoded (D1031).
    pub fn logical_changes_after(&mut self, lsn: u64, limit: usize) -> SqlResult<Vec<DecodedTransaction>> {
        let reader = self.store.begin_boxed_read()?;
        decode_after(reader.as_ref(), lsn, limit)
    }
}
