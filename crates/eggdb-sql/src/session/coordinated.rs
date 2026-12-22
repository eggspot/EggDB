//! Transaction blocks a distributed transaction coordinator ends (#145), such as the ones MS DTC
//! runs for SQL Server's clients: the coordinator, not a statement, prepares, commits or rolls
//! the block back.

use super::{Block, Session, aborted_block};
use crate::error::SqlResult;

impl Session<'_> {
    /// Makes the open transaction block, or a new one, the session's part of a distributed
    /// transaction. A block a coordinator can prepare runs beside other writers, at
    /// `SERIALIZABLE` when `serializable` asks for it and at snapshot isolation otherwise, so an
    /// untouched block on the one writer is reopened that way; a block that already read or
    /// wrote on the one writer, or a store that runs no writers beside the one, keeps it, and
    /// such a block can then end only in one phase.
    pub fn join_coordinated_transaction(&mut self, serializable: bool) -> SqlResult<()> {
        if !self.in_block() {
            self.begin(false)?;
        }
        if self.tables.concurrent_block.is_some() {
            return Ok(());
        }
        if self.concurrent_isolation().is_none() {
            let level = if serializable { "serializable" } else { "repeatable read" };
            self.transaction_mode.isolation = Some(level.to_owned());
        }
        self.reopen_writer_for_isolation()
    }

    /// Whether the open transaction block can be prepared for a two-phase commit: it runs
    /// beside other writers.
    pub fn can_prepare_block(&self) -> bool {
        matches!(self.block, Block::Writing(_)) && self.tables.concurrent_block.is_some()
    }

    /// The first phase of a coordinator's two-phase commit: prepares the open transaction block
    /// under `gid`, as `PREPARE TRANSACTION` does, and answers `true`. A session with no block
    /// open, or one whose block only read, ends it and answers `false`, having nothing to
    /// commit; a failed block is rolled back and refused.
    pub fn prepare_coordinated_transaction(&mut self, gid: &str) -> SqlResult<bool> {
        match self.block {
            Block::None => Ok(false),
            Block::Failed => {
                self.rollback()?;
                Err(aborted_block())
            }
            Block::Writing(_) if !self.block_is_implicit => {
                self.settle_before_coordinated_end()?;
                self.prepare_transaction(gid).map(|_| true)
            }
            _ => self.commit().map(|_| false),
        }
    }

    fn settle_before_coordinated_end(&mut self) -> SqlResult<()> {
        if let Err(error) = self.fire_deferred_triggers_between_statements() {
            self.rollback()?;
            return Err(error);
        }
        Ok(())
    }

    /// Ends the open transaction block as a coordinator decided in one phase: commits it when
    /// `commit`, rolls it back otherwise. Nothing when no block is open.
    pub fn end_coordinated_transaction(&mut self, commit: bool) -> SqlResult<()> {
        match self.block {
            Block::None => return Ok(()),
            Block::Failed if commit => {
                self.rollback()?;
                return Err(aborted_block());
            }
            _ => {}
        }
        if commit {
            self.settle_before_coordinated_end()?;
            self.commit().map(drop)
        } else {
            self.rollback().map(drop)
        }
    }
}
