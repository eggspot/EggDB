use super::{Block, OutputColumn, QueryResult, Session};
use crate::ast::{Vacuum, VacuumReply};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::name_resolution::Binding;
use crate::store::StoreCompaction;
use crate::types::{SqlType, Value};

const SERVED_DATABASE_ID: i16 = 5;
const DATA_FILE_ID: i32 = 1;
const SQL_SERVER_PAGE_BYTES: u64 = 8_192;

fn column(name: &str, sql_type: SqlType) -> OutputColumn {
    OutputColumn {
        name: name.to_owned(),
        sql_type: Some(sql_type),
    }
}

fn sql_server_pages(bytes: u64) -> Value {
    Value::Integer(i32::try_from(bytes.div_ceil(SQL_SERVER_PAGE_BYTES)).unwrap_or(i32::MAX))
}

fn shrunk_files(done: StoreCompaction) -> QueryResult {
    let pages = sql_server_pages(done.bytes_after);
    QueryResult::rows(
        "DBCC".to_owned(),
        vec![
            column("DbId", SqlType::SmallInt),
            column("FileId", SqlType::Integer),
            column("CurrentSize", SqlType::Integer),
            column("MinimumSize", SqlType::Integer),
            column("UsedPages", SqlType::Integer),
            column("EstimatedPages", SqlType::Integer),
        ],
        vec![vec![
            Value::SmallInt(SERVED_DATABASE_ID),
            Value::Integer(DATA_FILE_ID),
            pages.clone(),
            pages.clone(),
            pages.clone(),
            pages,
        ]],
    )
}

impl Session<'_> {
    /// Runs `VACUUM`, MySQL's `OPTIMIZE TABLE` and SQL Server's `DBCC SHRINKDATABASE` and
    /// `SHRINKFILE` (#317). Freed pages are reused by themselves, so a plain `VACUUM` has
    /// nothing to do; the others rewrite the whole file without them while the server keeps
    /// serving, for a superuser, outside a transaction.
    pub(super) fn vacuum(
        &mut self,
        vacuum: &Vacuum,
        binding: &Binding<'_>,
    ) -> SqlResult<QueryResult> {
        if !matches!(self.block, Block::None) {
            let message = if self.sqlite() {
                "cannot VACUUM from within a transaction"
            } else {
                "VACUUM cannot run inside a transaction block"
            };
            return Err(
                SqlError::new(SqlState::ACTIVE_SQL_TRANSACTION, message).at(vacuum.position)
            );
        }
        let mut tables = vacuum.tables.clone();
        self.read(|reader, cache| {
            binding.names(reader, cache, &mut tables)?;
            for table in &tables {
                match cache.table(reader, &table.text)? {
                    Some(found) => crate::usage_counters::vacuumed(found.id),
                    None => return Err(crate::execute::undefined_table(table)),
                }
            }
            if tables.is_empty() {
                for table in crate::indexes::every_table(reader)? {
                    crate::usage_counters::vacuumed(table.id);
                }
            }
            Ok(())
        })?;
        if vacuum.analyze {
            self.write("ANALYZE", |writer, cache| {
                crate::statistics::analyze(writer, cache, &tables)
            })?;
        }
        if !matches!(self.block, Block::None) {
            self.commit()?;
        }
        if self.sqlite() && self.vacuum_sqlite_file()? {
            return Ok(QueryResult::command("VACUUM"));
        }
        let done = if vacuum.full {
            self.compact_store(vacuum.position)?
        } else {
            None
        };
        Ok(match vacuum.reply {
            VacuumReply::Command => {
                let answer = QueryResult::command("VACUUM");
                match done.filter(|_| vacuum.verbose) {
                    Some(done) => answer.with_notice(format!(
                        "compacted {} entries from {} to {} bytes",
                        done.entries, done.bytes_before, done.bytes_after
                    )),
                    None => answer,
                }
            }
            VacuumReply::ShrunkFiles => shrunk_files(done.unwrap_or_default()),
            VacuumReply::OptimizedTables => {
                let database = self.settings.database.clone();
                let rows = vacuum
                    .tables
                    .iter()
                    .map(|table| {
                        [
                            format!("{database}.{}", table.text),
                            "optimize".to_owned(),
                            "status".to_owned(),
                            "OK".to_owned(),
                        ]
                        .into_iter()
                        .map(Value::Text)
                        .collect()
                    })
                    .collect();
                let columns = ["Table", "Op", "Msg_type", "Msg_text"]
                    .iter()
                    .map(|name| column(name, SqlType::Text))
                    .collect();
                QueryResult::rows("OPTIMIZE".to_owned(), columns, rows)
            }
        })
    }

    fn compact_store(&mut self, position: usize) -> SqlResult<Option<StoreCompaction>> {
        if self.settings.checked_role.is_some() || !self.settings.is_superuser() {
            return Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "permission denied: this rewrites the whole database file, so it needs a superuser",
            )
            .at(position));
        }
        self.writer_snapshot = None;
        self.store.erased_compact()
    }
}

#[cfg(test)]
mod tests {
    use crate::dialect::Dialect;
    use crate::memory_store::MemoryStore;
    use crate::session::{QueryResult, Session};

    fn answers(session: &mut Session<'_>, text: &str) -> Vec<QueryResult> {
        let mut found = Vec::new();
        session
            .execute(text, &mut |result| found.push(result))
            .unwrap_or_else(|error| panic!("{text}: {error}"));
        found
    }

    #[test]
    fn each_dialect_answers_its_own_compaction_statement() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        answers(
            &mut session,
            "CREATE TABLE eggs (id INTEGER PRIMARY KEY, colour TEXT)",
        );
        for text in [
            "VACUUM",
            "VACUUM FULL",
            "VACUUM FULL VERBOSE eggs",
            "VACUUM (FULL, ANALYZE off) eggs",
            "VACUUM (FULL 0) eggs",
            "VACUUM ANALYZE eggs (colour)",
        ] {
            assert_eq!(answers(&mut session, text)[0].tag, "VACUUM", "{text}");
        }
        assert!(session.execute("VACUUM missing", &mut |_| {}).is_err());
        assert!(session.execute("VACUUM (SHINY) eggs", &mut |_| {}).is_err());
        assert!(session.execute("BEGIN; VACUUM", &mut |_| {}).is_err());
        let mut mysql = Session::with_dialect(&store, Dialect::MySql);
        let optimized = answers(&mut mysql, "OPTIMIZE NO_WRITE_TO_BINLOG TABLE eggs");
        assert_eq!(optimized[0].rows[0][3].to_text().as_deref(), Some("OK"));
        let mut sqlserver = Session::with_dialect(&store, Dialect::SqlServer);
        let shrunk = answers(
            &mut sqlserver,
            "DBCC SHRINKDATABASE (N'eggdb', 10) WITH NO_INFOMSGS",
        );
        assert_eq!(shrunk[0].columns.as_ref().map(Vec::len), Some(6));
        let mut sqlite = Session::with_dialect(&store, Dialect::Sqlite);
        assert_eq!(answers(&mut sqlite, "VACUUM main")[0].tag, "VACUUM");
    }
}
