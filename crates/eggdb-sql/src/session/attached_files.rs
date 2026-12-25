//! Changes of databases a session attached from files: each commit writes them back into their
//! files, in one step with the session's own database.

use super::{Session, Statement};
use crate::attached::{AttachedDatabase, AttachedTable};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::{TokenKind, tokenize_in};
use crate::store::{BoxedWrite, KeyValueRead, KeyValueWrite};
use std::sync::Arc;

/// A file attached under an alias, and whether the open transaction changed it.
pub(super) struct AttachedFile {
    pub(super) alias: String,
    pub(super) database: Arc<dyn AttachedDatabase>,
    pub(super) is_changed: bool,
}

/// The tables of the attached database `alias` as `reader` sees them.
fn tables_of(reader: &dyn KeyValueRead, alias: &str) -> SqlResult<Vec<AttachedTable>> {
    let mut cache = crate::execute::TableCache::default();
    let mut found = Vec::new();
    for mut table in crate::schema::read_tables(reader)? {
        if !table.schema.eq_ignore_ascii_case(alias) {
            continue;
        }
        let Some(definition) = cache.table(reader, &table.name)? else {
            continue;
        };
        let name = crate::schemas::base_name(&table.name).to_owned();
        table.name.clone_from(&name);
        found.push(AttachedTable {
            create: super::sqlite::create_text(&table),
            columns: table
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            rows: crate::execute::every_row(reader, &definition)?
                .into_iter()
                .map(|(_, row)| row)
                .collect(),
            name,
        });
    }
    Ok(found)
}

impl<'s> Session<'s> {
    pub(super) fn keep_attached_file(&mut self, alias: &str, database: Box<dyn AttachedDatabase>) {
        self.attached_files.push(AttachedFile {
            alias: alias.to_owned(),
            database: Arc::from(database),
            is_changed: false,
        });
    }

    /// Notes which attached files a statement is about to change.
    pub(super) fn note_attached_change(&mut self, statement: &Statement) {
        if self.attached_files.is_empty() {
            return;
        }
        let target = match statement {
            Statement::Insert(insert) => Some(insert.table.name.text.clone()),
            Statement::Update(update) => Some(update.table.name.text.clone()),
            Statement::Delete(delete) => Some(delete.table.name.text.clone()),
            Statement::Select(_)
            | Statement::Query(_)
            | Statement::Begin { .. }
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::Explain(_)
            | Statement::Pragma(_) => return,
            _ => None,
        };
        for file in &mut self.attached_files {
            file.is_changed |= match &target {
                Some(name) => crate::schemas::schema_of(name).eq_ignore_ascii_case(&file.alias),
                None => true,
            };
        }
    }

    /// Commits `writer`, with the attached files its transaction changed.
    pub(super) fn commit_with_attached(
        &mut self,
        writer: Box<dyn BoxedWrite + 's>,
    ) -> SqlResult<()> {
        let mut changed = Vec::new();
        for file in &mut self.attached_files {
            if std::mem::take(&mut file.is_changed) {
                changed.push((file.alias.clone(), Arc::clone(&file.database)));
            }
        }
        if changed.is_empty() {
            return writer.commit();
        }
        let mut files = Vec::with_capacity(changed.len());
        for (alias, database) in changed {
            match tables_of(&writer, &alias) {
                Ok(tables) => files.push((database, tables)),
                Err(error) => {
                    let _ = writer.rollback();
                    return Err(error);
                }
            }
        }
        let mut writer = Some(writer);
        let done = write_all(&files, &mut || match writer.take() {
            Some(writer) => writer.commit(),
            None => Ok(()),
        });
        if let Some(writer) = writer {
            let _ = writer.rollback();
        }
        done
    }

    /// Refuses `INDEXED BY` an index there is not.
    pub(super) fn check_index_choice(&mut self) -> SqlResult<()> {
        let Some(text) = &self.written_statement else {
            return Ok(());
        };
        if !text.to_ascii_lowercase().contains("indexed") {
            return Ok(());
        }
        let tokens = tokenize_in(text, crate::Dialect::Sqlite)?;
        let is = |at: usize, wanted: &str| {
            matches!(tokens.get(at).map(|token| &token.kind),
                Some(TokenKind::Word(word)) if word.eq_ignore_ascii_case(wanted))
        };
        let wanted: Vec<String> = (0..tokens.len())
            .filter(|at| is(*at, "indexed") && is(at + 1, "by"))
            .filter_map(|at| match tokens.get(at + 2).map(|token| &token.kind) {
                Some(TokenKind::Word(name)) => Some(name.to_string()),
                Some(TokenKind::QuotedIdentifier(name)) => Some(name.clone()),
                _ => None,
            })
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let known = self.read(|reader, _| crate::schema::read_tables(reader))?;
        for name in wanted {
            let is_known = known
                .iter()
                .flat_map(|table| &table.indexes)
                .any(|index| index.name.eq_ignore_ascii_case(&name));
            if !is_known {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("no such index: {name}"),
                )
                .with_sqlite_code(1));
            }
        }
        Ok(())
    }
}

/// Writes every file, each around the ones after it, with the session's own commit innermost.
fn write_all(
    files: &[(Arc<dyn AttachedDatabase>, Vec<AttachedTable>)],
    commit: &mut dyn FnMut() -> SqlResult<()>,
) -> SqlResult<()> {
    match files.split_first() {
        Some(((database, tables), rest)) => {
            database.write_around(tables, &mut || write_all(rest, commit))
        }
        None => commit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Noted {
        name: &'static str,
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl AttachedDatabase for Noted {
        fn write_around(
            &self,
            tables: &[AttachedTable],
            commit: &mut dyn FnMut() -> SqlResult<()>,
        ) -> SqlResult<()> {
            let note = |line: &str| {
                let line = format!("{} {line} {}", self.name, tables.len());
                self.lines.lock().unwrap().push(line);
            };
            note("ready");
            let done = commit();
            note(if done.is_ok() { "kept" } else { "dropped" });
            done
        }
    }

    #[test]
    fn files_are_ready_before_the_commit_and_end_as_it_does() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let file = |name| {
            let noted = Noted {
                name,
                lines: Arc::clone(&lines),
            };
            (Arc::new(noted) as Arc<dyn AttachedDatabase>, Vec::new())
        };
        let files = [file("a"), file("b")];
        write_all(&files, &mut || Ok(())).unwrap();
        let failed = SqlError::new(SqlState::IO_ERROR, "full");
        assert!(write_all(&files[..1], &mut || Err(failed.clone())).is_err());
        assert_eq!(
            *lines.lock().unwrap(),
            [
                "a ready 0",
                "b ready 0",
                "b kept 0",
                "a kept 0",
                "a ready 0",
                "a dropped 0"
            ]
        );
    }
}
