use super::{QueryResult, Session};
use crate::ast::CursorCommand;
use crate::copy::CopyIo;
use crate::current_row::{NamedRows, ask_for_rows, split_off};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::portals::Portal;

impl Session<'_> {
    /// The columns of the cursor `name` a `DECLARE` opened in this session, which a protocol
    /// `Describe` of the portal of that name answers with (psycopg's server-side cursors).
    pub fn declared_cursor_columns(&self, name: &str) -> Option<Vec<crate::OutputColumn>> {
        self.portals.columns_of(name)
    }

    pub(super) fn cursor_command(
        &mut self,
        command: &mut CursorCommand,
        io: &mut CopyIo<'_, '_>,
    ) -> SqlResult<QueryResult> {
        match command {
            CursorCommand::Declare {
                name,
                scroll,
                hold,
                query,
            } => {
                if !*hold && !self.in_block() {
                    return Err(SqlError::new(
                        SqlState::NO_ACTIVE_SQL_TRANSACTION,
                        "DECLARE CURSOR can only be used in transaction blocks",
                    ));
                }
                if crate::portals::is_open(name) {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_CURSOR,
                        format!("cursor \"{name}\" already exists"),
                    ));
                }
                ask_for_rows(query, NamedRows::ByKeyOrAddress);
                let mut result = self.run(query, io)?;
                let identities = split_off(&mut result);
                crate::portals::declare(Portal {
                    name: name.clone(),
                    columns: result.columns.unwrap_or_default(),
                    rows: result.rows,
                    position: 0,
                    scroll: *scroll,
                    holdable: *hold,
                    held: false,
                    identities,
                    statement: crate::current_query::current().unwrap_or_default(),
                    opened_at: crate::datetime::statement_now(),
                })?;
                Ok(QueryResult::command("DECLARE CURSOR"))
            }
            CursorCommand::Fetch {
                name,
                direction,
                only_move,
            } => crate::portals::fetch(name, *direction, *only_move),
            CursorCommand::Close(name) => crate::portals::close(name.as_deref()),
        }
    }
}
