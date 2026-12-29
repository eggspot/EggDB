use super::sqlite::{column, rows_result, single};
use super::{OutputColumn, QueryResult, Session};
use crate::ast::Pragma;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::sqlite_files::sqlite_file_error;
use crate::sqlite_pragmas::{self as pragmas, SWITCHES, SwitchKind};
use crate::types::{SqlType, Value};
use eggdb_sqlite_format::{
    AutoVacuum, CheckedTree, CheckpointMode, JournalMode, SqliteDatabase, SqliteFormatError,
    TextEncoding,
};
use std::sync::Arc;

const JOURNAL_MODES: [&str; 6] = ["delete", "truncate", "persist", "memory", "wal", "off"];
const MOST_PROBLEMS: usize = 100;
const EGGDB_PAGE_BYTES: i64 = 4096;

fn synchronous_level(value: &str) -> Option<i64> {
    match value.to_ascii_lowercase().as_str() {
        "0" | "off" => Some(0),
        "1" | "normal" => Some(1),
        "2" | "full" => Some(2),
        "3" | "extra" => Some(3),
        _ => None,
    }
}

fn journal_mode_named(name: &str) -> Option<JournalMode> {
    Some(match name {
        "delete" => JournalMode::Delete,
        "truncate" => JournalMode::Truncate,
        "persist" => JournalMode::Persist,
        "wal" => JournalMode::Wal,
        _ => return None,
    })
}

fn journal_mode_name(mode: JournalMode) -> &'static str {
    match mode {
        JournalMode::Delete => "delete",
        JournalMode::Truncate => "truncate",
        JournalMode::Persist => "persist",
        JournalMode::Wal => "wal",
    }
}

fn auto_vacuum_named(value: &str) -> Option<AutoVacuum> {
    Some(match value.to_ascii_lowercase().as_str() {
        "0" | "none" => AutoVacuum::None,
        "1" | "full" => AutoVacuum::Full,
        "2" | "incremental" => AutoVacuum::Incremental,
        _ => return None,
    })
}

fn auto_vacuum_code(mode: AutoVacuum) -> i64 {
    match mode {
        AutoVacuum::None => 0,
        AutoVacuum::Full => 1,
        AutoVacuum::Incremental => 2,
    }
}

fn encoding_name(encoding: TextEncoding) -> &'static str {
    match encoding {
        TextEncoding::Utf8 => "UTF-8",
        TextEncoding::Utf16Le => "UTF-16le",
        TextEncoding::Utf16Be => "UTF-16be",
    }
}

fn encoding_named(name: &str) -> Option<TextEncoding> {
    Some(match name.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" => TextEncoding::Utf8,
        "utf-16le" | "utf16le" => TextEncoding::Utf16Le,
        "utf-16be" | "utf16be" => TextEncoding::Utf16Be,
        "utf-16" | "utf16" if cfg!(target_endian = "big") => TextEncoding::Utf16Be,
        "utf-16" | "utf16" => TextEncoding::Utf16Le,
        _ => return None,
    })
}

fn done() -> QueryResult {
    QueryResult::command("PRAGMA")
}

fn whole(name: &str, value: i64) -> QueryResult {
    single(name, SqlType::BigInt, Value::BigInt(value))
}

fn words(name: &str, value: &str) -> QueryResult {
    single(name, SqlType::Text, Value::Text(value.to_owned()))
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn reading<T>(
    file: &mut SqliteDatabase,
    read: impl FnOnce(&mut SqliteDatabase) -> Result<T, SqliteFormatError>,
) -> SqlResult<T> {
    file.begin_read().map_err(sqlite_file_error)?;
    let answer = read(file);
    file.end().map_err(sqlite_file_error)?;
    answer.map_err(sqlite_file_error)
}

impl Session<'_> {
    pub(super) fn pragma_columns(&self, pragma: &Pragma) -> Option<Vec<OutputColumn>> {
        let name = pragma.name.as_str();
        let is_switch = SWITCHES.iter().find(|(known, _, _)| *known == name);
        match name {
            "journal_mode" | "locking_mode" => Some(vec![column(name, Some(SqlType::Text))]),
            "wal_checkpoint" => Some(
                ["busy", "log", "checkpointed"]
                    .iter()
                    .map(|name| column(name, Some(SqlType::BigInt)))
                    .collect(),
            ),
            _ if pragma.assigned => is_switch
                .filter(|(_, _, kind)| *kind == SwitchKind::AnsweredNumber)
                .map(|(name, _, _)| vec![column(name, Some(SqlType::BigInt))]),
            _ => pragmas::columns(name).or_else(|| {
                is_switch.map(|(name, _, _)| vec![column(name, Some(SqlType::BigInt))])
            }),
        }
    }

    /// Runs `work` on the SQLite file the tables live in; `None` when they live in EggDB's own.
    fn in_sqlite_file<T>(
        &self,
        work: impl FnOnce(&mut SqliteDatabase) -> SqlResult<T>,
    ) -> SqlResult<Option<T>> {
        let Some(control) = self.store.erased_sqlite_file() else {
            return Ok(None);
        };
        let mut work = Some(work);
        let mut answer = None;
        control.with_file(&mut |file| {
            if let Some(work) = work.take() {
                answer = Some(work(file)?);
            }
            Ok(())
        })?;
        Ok(answer)
    }

    fn switch(&self, name: &str) -> i64 {
        let default = SWITCHES
            .iter()
            .find(|(known, _, _)| *known == name)
            .map_or(0, |entry| entry.1);
        self.settings
            .sqlite
            .switches
            .get(name)
            .copied()
            .unwrap_or(default)
    }

    /// The switches the next statement goes by.
    pub(super) fn active_switches(&self) -> pragmas::ActiveSwitches {
        let on = |name: &str| self.switch(name) != 0;
        pragmas::ActiveSwitches {
            recursive_triggers: on("recursive_triggers"),
            case_sensitive_like: on("case_sensitive_like"),
            ignore_checks: on("ignore_check_constraints"),
            defer_foreign_keys: on("defer_foreign_keys"),
        }
    }

    pub(super) fn is_query_only(&self) -> bool {
        self.sqlite() && self.switch("query_only") != 0
    }

    /// `PRAGMA defer_foreign_keys` lasts until the transaction ends.
    pub(super) fn end_deferred_foreign_keys(&mut self) {
        if self
            .settings
            .sqlite
            .switches
            .contains_key("defer_foreign_keys")
        {
            Arc::make_mut(&mut self.settings)
                .sqlite
                .switches
                .remove("defer_foreign_keys");
        }
    }

    fn set_switch(
        &mut self,
        name: &'static str,
        kind: SwitchKind,
        written: &str,
    ) -> SqlResult<QueryResult> {
        if let Some(value) = pragmas::switch_value(name, written) {
            let value = match name {
                "busy_timeout" | "soft_heap_limit" | "hard_heap_limit" | "threads" => value.max(0),
                _ => value,
            };
            Arc::make_mut(&mut self.settings)
                .sqlite
                .switches
                .insert(name, value);
            if name == "busy_timeout" {
                self.internal_sql(&format!(
                    "SET lock_timeout = {}",
                    value.clamp(1, i64::from(i32::MAX))
                ))?;
            }
        }
        Ok(if kind == SwitchKind::AnsweredNumber {
            whole(name, self.switch(name))
        } else {
            done()
        })
    }

    /// Makes the rows of the pragmas `text` calls as tables, for those only a session can answer.
    pub(super) fn prepare_pragma_tables(&mut self, text: &str) -> SqlResult<()> {
        if !self.sqlite() {
            return Ok(());
        }
        pragmas::forget_kept();
        crate::native_functions::forget_missing_collation();
        self.prepare_page_tables(text)?;
        for name in pragmas::session_pragmas_in(text) {
            let function = format!("pragma_{name}");
            let answered = self.run_pragma(&Pragma {
                name,
                argument: None,
                assigned: false,
            })?;
            pragmas::keep(function, answered.rows);
        }
        Ok(())
    }

    /// Reads the pages of the SQLite file, or of one made of these tables, for a statement that
    /// names `dbstat` or `sqlite_dbpage`.
    fn prepare_page_tables(&mut self, text: &str) -> SqlResult<()> {
        crate::stored_modules::forget_pages();
        for table in crate::stored_modules::PageTable::named_in(text) {
            if let Some(control) = self.store.erased_sqlite_file() {
                control.with_file(&mut |file| table.read(file).map_err(sqlite_file_error))?;
                continue;
            }
            let path = std::path::Path::new(":memory:");
            let files =
                eggdb_sqlite_format::MemoryFiles::with_file(path, self.sqlite_file_bytes()?);
            let settings = eggdb_sqlite_format::OpenSettings {
                read_only: true,
                durable: false,
            };
            SqliteDatabase::open_in(Arc::new(files), path, settings)
                .and_then(|mut file| table.read(&mut file))
                .map_err(sqlite_file_error)?;
        }
        Ok(())
    }

    pub(super) fn run_pragma(&mut self, pragma: &Pragma) -> SqlResult<QueryResult> {
        let argument = pragma.argument.as_deref();
        let name = pragma.name.as_str();
        if let Some((name, _, kind)) = SWITCHES.iter().find(|(known, _, _)| *known == name) {
            return match argument {
                Some(written) => self.set_switch(name, *kind, written),
                None => Ok(whole(name, self.switch(name))),
            };
        }
        if name != "user_version" && pragmas::reads_the_schema(name) {
            let rows = self.read(|reader, _| pragmas::schema_rows(reader, name, argument))?;
            return Ok(rows_result(
                pragmas::columns(name).unwrap_or_default(),
                rows,
            ));
        }
        match (name, argument) {
            ("user_version" | "application_id", None) => {
                let values = self.read(|reader, _| crate::sqlite_values::header_values(reader))?;
                let value = if name == "user_version" {
                    values.user_version
                } else {
                    values.application_id
                };
                Ok(whole(name, i64::from(value)))
            }
            ("user_version" | "application_id", Some(written)) => {
                let value = written.parse::<i64>().map_or(0, |number| number as i32);
                let is_version = name == "user_version";
                self.write("PRAGMA", |writer, _| {
                    if is_version {
                        crate::sqlite_values::set_user_version(writer, value)?;
                    } else {
                        crate::sqlite_values::set_application_id(writer, value)?;
                    }
                    Ok(done())
                })
            }
            ("foreign_keys", None) => Ok(whole(name, i64::from(self.settings.sqlite.foreign_keys))),
            ("foreign_keys", Some(written)) => {
                if let Some(enabled) = pragmas::flag(written).filter(|_| !self.in_block()) {
                    Arc::make_mut(&mut self.settings).sqlite.foreign_keys = enabled;
                }
                Ok(done())
            }
            ("synchronous", None) => Ok(whole(name, self.settings.sqlite.synchronous)),
            ("synchronous", Some(written)) => {
                if let Some(level) = synchronous_level(written) {
                    Arc::make_mut(&mut self.settings).sqlite.synchronous = level;
                    self.in_sqlite_file(|file| {
                        file.set_durable(level > 0);
                        Ok(())
                    })?;
                }
                Ok(done())
            }
            ("journal_mode", written) => self.journal_mode(written),
            ("locking_mode", written) => {
                if let Some(mode) = written.map(str::to_ascii_lowercase)
                    && matches!(mode.as_str(), "normal" | "exclusive")
                {
                    Arc::make_mut(&mut self.settings).sqlite.exclusive_locking =
                        mode == "exclusive";
                }
                let exclusive = self.settings.sqlite.exclusive_locking;
                Ok(words(name, if exclusive { "exclusive" } else { "normal" }))
            }
            ("encoding", None) => {
                let encoding = self
                    .in_sqlite_file(|file| reading(file, |file| Ok(file.text_encoding())))?
                    .unwrap_or(TextEncoding::Utf8);
                Ok(words(name, encoding_name(encoding)))
            }
            ("encoding", Some(written)) => {
                if let Some(encoding) = encoding_named(written) {
                    self.in_sqlite_file(|file| {
                        file.choose_text_encoding(encoding)
                            .map_err(sqlite_file_error)
                    })?;
                }
                Ok(done())
            }
            ("page_size", None) => {
                let size = self.in_sqlite_file(|file| Ok(file.page_size() as i64))?;
                let own = self
                    .store
                    .erased_cache_summary()
                    .map(|cache| cache.page_bytes as i64);
                Ok(whole(name, size.or(own).unwrap_or(EGGDB_PAGE_BYTES)))
            }
            ("page_count", None) => {
                let count = self.in_sqlite_file(|file| {
                    reading(file, |file| Ok(i64::from(file.page_count())))
                })?;
                let own = self
                    .store
                    .erased_cache_summary()
                    .map(|cache| cache.file_pages as i64);
                Ok(whole(name, count.or(own).unwrap_or(0)))
            }
            ("freelist_count", None) => {
                let count = self.in_sqlite_file(|file| {
                    reading(file, |file| file.free_page_count().map(i64::from))
                })?;
                Ok(whole(name, count.unwrap_or(0)))
            }
            ("auto_vacuum", None) => {
                let mode = self
                    .in_sqlite_file(|file| reading(file, SqliteDatabase::auto_vacuum))?
                    .unwrap_or_default();
                Ok(whole(name, auto_vacuum_code(mode)))
            }
            ("auto_vacuum", Some(written)) => {
                if let Some(mode) = auto_vacuum_named(written) {
                    let changed = self.in_sqlite_file(|file| {
                        file.begin_write().map_err(sqlite_file_error)?;
                        let changed = file.set_auto_vacuum(mode).map_err(sqlite_file_error)?;
                        file.commit().map_err(sqlite_file_error)?;
                        Ok(changed)
                    })?;
                    let waiting = (changed == Some(false)).then_some(mode);
                    Arc::make_mut(&mut self.settings)
                        .sqlite
                        .auto_vacuum_at_vacuum = waiting;
                }
                Ok(done())
            }
            ("incremental_vacuum", most) => {
                let most = most
                    .and_then(|most| most.parse::<u32>().ok())
                    .filter(|most| *most > 0);
                self.in_sqlite_file(|file| {
                    file.begin_write().map_err(sqlite_file_error)?;
                    file.give_back_free_pages(most)
                        .and_then(|_| file.follow_moved_roots())
                        .and_then(|()| file.commit())
                        .map(drop)
                        .map_err(sqlite_file_error)
                })?;
                Ok(done())
            }
            ("wal_checkpoint", mode) => self.wal_checkpoint(mode),
            ("schema_version", None) => {
                let in_file = self.in_sqlite_file(|file| {
                    reading(file, |file| file.schema_version().map(i64::from))
                })?;
                let version = match in_file {
                    Some(version) => version,
                    None => self.read(|reader, cache| schema_fingerprint(reader, cache))?,
                };
                Ok(whole(name, version))
            }
            ("schema_version", Some(written)) => {
                if let Ok(version) = written.parse::<i64>() {
                    self.in_sqlite_file(|file| {
                        file.begin_write()
                            .and_then(|_| file.set_schema_version(version as u32))
                            .and_then(|()| file.commit())
                            .map(drop)
                            .map_err(sqlite_file_error)
                    })?;
                }
                Ok(done())
            }
            ("data_version", _) => self.data_version(),
            ("database_list", _) => self.database_list(),
            ("function_list", _) => Ok(self.function_list()),
            ("foreign_key_check", table) => self.foreign_key_check(table),
            ("integrity_check" | "quick_check", limit) => {
                self.integrity_check(name, limit, name == "integrity_check")
            }
            _ => Ok(done()),
        }
    }

    fn journal_mode(&mut self, written: Option<&str>) -> SqlResult<QueryResult> {
        let wanted = written.and_then(|written| {
            JOURNAL_MODES
                .iter()
                .copied()
                .find(|mode| mode.eq_ignore_ascii_case(written))
        });
        let in_block = self.in_block();
        let in_file = self.in_sqlite_file(|file| {
            if let Some(mode) = wanted.and_then(journal_mode_named).filter(|_| !in_block) {
                file.set_journal_mode(mode).map_err(sqlite_file_error)?;
            }
            reading(file, |file| Ok(journal_mode_name(file.journal_mode())))
        });
        let shown = match in_file {
            Ok(Some(mode)) => mode,
            Ok(None) => wanted.unwrap_or(self.settings.sqlite.journal_mode),
            Err(error) if in_block && error.state() == SqlState::LOCK_NOT_AVAILABLE => {
                self.settings.sqlite.journal_mode
            }
            Err(error) => return Err(error),
        };
        Arc::make_mut(&mut self.settings).sqlite.journal_mode = shown;
        Ok(words("journal_mode", shown))
    }

    fn wal_checkpoint(&mut self, mode: Option<&str>) -> SqlResult<QueryResult> {
        let mode = match mode.map(str::to_ascii_lowercase).as_deref() {
            Some("noop") => CheckpointMode::Noop,
            Some("full") => CheckpointMode::Full,
            Some("restart") => CheckpointMode::Restart,
            Some("truncate") => CheckpointMode::Truncate,
            _ => CheckpointMode::Passive,
        };
        if self.in_block() {
            return Err(
                SqlError::new(SqlState::OBJECT_IN_USE, "database table is locked")
                    .with_sqlite_code(6),
            );
        }
        let made = self.in_sqlite_file(|file| file.checkpoint(mode).map_err(sqlite_file_error))?;
        let row = match made {
            Some(Some(made)) => [
                i64::from(made.busy),
                i64::from(made.frames),
                i64::from(made.copied),
            ],
            Some(None) => [0, -1, -1],
            None => [0, 0, 0],
        };
        let columns = ["busy", "log", "checkpointed"]
            .iter()
            .map(|name| column(name, Some(SqlType::BigInt)));
        Ok(rows_result(
            columns.collect(),
            vec![row.map(Value::BigInt).to_vec()],
        ))
    }

    fn data_version(&mut self) -> SqlResult<QueryResult> {
        let seen = self.read(|reader, _| Ok(reader.committed_version()))?;
        let state = &mut Arc::make_mut(&mut self.settings).sqlite;
        if seen.is_some() && state.version_seen != seen {
            if state.version_seen.is_some() {
                state.data_version += 1;
            }
            state.version_seen = seen;
        }
        Ok(whole("data_version", state.data_version))
    }

    /// Notes that what was committed until now is this connection's own work, so
    /// `PRAGMA data_version` counts only other connections' commits.
    pub(super) fn note_own_commit(&mut self) {
        if self.settings.sqlite.version_seen.is_none() || self.in_block() {
            return;
        }
        if let Ok(seen) = self.read(|reader, _| Ok(reader.committed_version())) {
            Arc::make_mut(&mut self.settings).sqlite.version_seen = seen;
        }
    }

    fn database_list(&mut self) -> SqlResult<QueryResult> {
        let path = self.in_sqlite_file(|file| Ok(file.path().display().to_string()))?;
        let row = |seq: i64, name: String, file: String| {
            vec![Value::BigInt(seq), Value::Text(name), Value::Text(file)]
        };
        let main = path.unwrap_or_else(|| self.settings.sqlite.main_path.clone());
        let mut rows = vec![row(0, "main".to_owned(), main)];
        for (seq, (name, file)) in (2..).zip(&self.settings.sqlite.attached_paths) {
            rows.push(row(seq, name.clone(), file.clone()));
        }
        Ok(rows_result(
            pragmas::columns("database_list").unwrap_or_default(),
            rows,
        ))
    }

    fn function_list(&self) -> QueryResult {
        let built_in =
            crate::sqlite_functions::function_names()
                .into_iter()
                .map(|(name, count, kind)| {
                    vec![
                        Value::Text(name.to_owned()),
                        Value::BigInt(1),
                        Value::Text(kind.to_owned()),
                        Value::Text("utf8".to_owned()),
                        Value::BigInt(count),
                        Value::BigInt(2_099_200),
                    ]
                });
        let own = crate::native_functions::function_names()
            .into_iter()
            .map(|(name, count)| {
                vec![
                    Value::Text(name),
                    Value::BigInt(0),
                    Value::Text("s".to_owned()),
                    Value::Text("utf8".to_owned()),
                    Value::BigInt(count.map_or(-1, |count| count as i64)),
                    Value::BigInt(0),
                ]
            });
        let rows = built_in.chain(own).collect();
        rows_result(pragmas::columns("function_list").unwrap_or_default(), rows)
    }

    fn foreign_key_check(&mut self, only: Option<&str>) -> SqlResult<QueryResult> {
        let described = self.read(|reader, cache| super::described_schema(reader, cache))?;
        let mut rows = Vec::new();
        for table in &described.tables {
            if only.is_some_and(|only| !table.name.eq_ignore_ascii_case(only)) {
                continue;
            }
            for (id, key) in table.definition.foreign_keys.iter().rev().enumerate() {
                let parent = crate::schemas::base_name(&key.parent).to_owned();
                let names: Vec<&str> = key
                    .columns
                    .iter()
                    .filter_map(|column| table.definition.columns.get(*column))
                    .map(|column| column.name.as_str())
                    .collect();
                let given: Vec<String> = names
                    .iter()
                    .map(|name| format!("c.{} IS NOT NULL", quoted(name)))
                    .collect();
                let equal: Vec<String> = names
                    .iter()
                    .zip(&key.parent_columns)
                    .map(|(child, parent)| format!("p.{} = c.{}", quoted(parent), quoted(child)))
                    .collect();
                let rowid = if table.without_rowid {
                    "NULL"
                } else {
                    "c.rowid"
                };
                let found = self.run_quietly(&format!(
                    "SELECT {rowid} FROM {} AS c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} AS p WHERE {})",
                    quoted(&table.name),
                    given.join(" AND "),
                    quoted(&parent),
                    equal.join(" AND ")
                ))?;
                for row in found.into_iter().flat_map(|result| result.rows) {
                    rows.push(vec![
                        Value::Text(table.name.clone()),
                        row.into_iter().next().unwrap_or(Value::Null),
                        Value::Text(parent.clone()),
                        Value::BigInt(id as i64),
                    ]);
                }
            }
        }
        Ok(rows_result(
            pragmas::columns("foreign_key_check").unwrap_or_default(),
            rows,
        ))
    }

    fn integrity_check(
        &mut self,
        name: &str,
        argument: Option<&str>,
        whole_check: bool,
    ) -> SqlResult<QueryResult> {
        let most = argument
            .and_then(|written| written.parse::<usize>().ok())
            .filter(|most| *most > 0)
            .unwrap_or(MOST_PROBLEMS);
        let only = argument.filter(|written| written.parse::<i64>().is_err());
        let mut problems = self
            .in_sqlite_file(|file| {
                reading(file, |file| {
                    let trees: Vec<CheckedTree> = file
                        .schema_rows()?
                        .into_iter()
                        .filter(|(_, entry)| entry.root_page > 1)
                        .map(|(_, entry)| CheckedTree {
                            root: entry.root_page,
                            orders: None,
                        })
                        .collect();
                    Ok(file.check_structure(&trees, most))
                })
            })?
            .unwrap_or_default();
        if !problems.is_empty() {
            problems.insert(0, "*** in database main ***".to_owned());
            problems = vec![problems.join("\n")];
        }
        if whole_check && let Err(error) = self.check_indexes() {
            problems.push(error.message().to_owned());
        }
        problems.extend(self.broken_not_null(only)?);
        problems.truncate(most);
        if problems.is_empty() {
            problems.push("ok".to_owned());
        }
        let rows = problems
            .into_iter()
            .map(|problem| vec![Value::Text(problem)])
            .collect();
        Ok(rows_result(vec![column(name, Some(SqlType::Text))], rows))
    }

    fn broken_not_null(&mut self, only: Option<&str>) -> SqlResult<Vec<String>> {
        let described = self.read(|reader, cache| super::described_schema(reader, cache))?;
        let mut problems = Vec::new();
        for table in &described.tables {
            if only.is_some_and(|only| !table.name.eq_ignore_ascii_case(only)) {
                continue;
            }
            for column in table
                .definition
                .columns
                .iter()
                .filter(|column| column.not_null)
            {
                let found = self.run_quietly(&format!(
                    "SELECT count(*) FROM {} WHERE {} IS NULL",
                    quoted(&table.name),
                    quoted(&column.name)
                ))?;
                let count = found
                    .first()
                    .and_then(|result| result.rows.first())
                    .and_then(|row| row.first())
                    .and_then(Value::as_integer)
                    .unwrap_or(0);
                if count > 0 {
                    problems.push(format!("NULL value in {}.{}", table.name, column.name));
                }
            }
        }
        Ok(problems)
    }

    /// `VACUUM` of an SQLite file: the file is written anew without its free pages, with the
    /// auto-vacuum mode `PRAGMA auto_vacuum` chose; `false` when the tables live elsewhere.
    pub(super) fn vacuum_sqlite_file(&mut self) -> SqlResult<bool> {
        let Some(control) = self.store.erased_sqlite_file() else {
            return Ok(false);
        };
        let wanted = self.settings.sqlite.auto_vacuum_at_vacuum;
        let reader = self.store.begin_boxed_read()?;
        control.with_file(&mut |file| {
            file.begin_write().map_err(sqlite_file_error)?;
            let mode = match wanted {
                Some(mode) => mode,
                None => file.auto_vacuum().map_err(sqlite_file_error)?,
            };
            crate::sqlite_files::rewrite_sqlite_file(reader.as_ref(), file, mode)?;
            file.commit().map(drop).map_err(sqlite_file_error)
        })?;
        Arc::make_mut(&mut self.settings)
            .sqlite
            .auto_vacuum_at_vacuum = None;
        Ok(true)
    }
}

/// A number that changes with the schema, for a database that keeps no counter of its changes.
fn schema_fingerprint(
    reader: &dyn crate::store::KeyValueRead,
    cache: &mut crate::execute::TableCache,
) -> SqlResult<i64> {
    let described = super::described_schema(reader, cache)?;
    let mut hash: u32 = 0x811c_9dc5;
    let texts = described
        .tables
        .iter()
        .flat_map(|table| {
            std::iter::once(table.sql.as_str()).chain(
                table
                    .indexes
                    .iter()
                    .filter_map(|index| index.sql.as_deref()),
            )
        })
        .chain(
            described
                .others
                .iter()
                .filter_map(|entry| entry.sql.as_deref()),
        );
    for byte in texts.flat_map(str::bytes) {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    Ok(i64::from(hash & 0x7fff_ffff))
}
