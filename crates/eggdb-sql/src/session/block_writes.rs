//! Writes another protocol's commands make inside a session's open transaction block (#147),
//! such as a RESP connection's key-value commands while its SQL session holds a block.

use super::{QueryResult, Session};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::KeyValueWrite;

impl Session<'_> {
    /// Runs `body` on the open transaction block's writes as one statement of the block named
    /// `command`, so what it writes joins the block: `ROLLBACK TO SAVEPOINT` undoes it,
    /// `ROLLBACK` drops it and `COMMIT` keeps it with the block's SQL changes, and a read-only
    /// block refuses it. A failed `body` fails the block as a failed statement does in the
    /// session's dialect. Refused with `25P01` when no block is open.
    pub fn write_in_block<T>(
        &mut self,
        command: &str,
        body: impl FnOnce(&mut dyn KeyValueWrite) -> SqlResult<T>,
    ) -> SqlResult<T> {
        if !self.in_block() {
            return Err(SqlError::new(
                SqlState::NO_ACTIVE_SQL_TRANSACTION,
                "no transaction block is open",
            ));
        }
        let mut answer = None;
        let written = self.write(command, |writer, _tables| {
            answer = Some(body(writer)?);
            Ok(QueryResult::command(command))
        });
        if let Err(error) = written {
            self.fail_block_in_postgresql();
            return Err(error);
        }
        answer.ok_or_else(|| SqlError::new(SqlState::INTERNAL_ERROR, "the block's write gave no answer"))
    }
}
