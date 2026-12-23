//! PostgreSQL's functions over the files of the server's machine. A session reads files only
//! through the reader its program gave it, and then only for a superuser or a member of
//! `pg_read_server_files`. EggDB keeps its log, its write-ahead log and its replication state in
//! the database file, so the functions that list PostgreSQL's directories have nothing to list.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::new_files::FileFacts;
use crate::types::Value;

const MOST_BYTES: usize = 1 << 30;
const FILE_READERS: [&str; 1] = ["pg_read_server_files"];
const MONITORS: [&str; 1] = ["pg_monitor"];

fn check_role(function: &str, roles: &[&str]) -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() || crate::pg_catalog::session_belongs_to_any(roles) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {function}"),
    ))
}

fn missing(action: &str, path: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FILE,
        format!("could not {action} \"{path}\": No such file or directory"),
    )
}

fn is_true(value: &Value) -> bool {
    matches!(value, Value::Boolean(true))
}

/// The bytes from `offset` (from the end when negative), `length` of them when it is given.
fn part(bytes: Vec<u8>, offset: Option<i64>, length: Option<i64>) -> SqlResult<Vec<u8>> {
    let wanted = match length {
        Some(length) => usize::try_from(length).map_err(|_| {
            SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "requested length cannot be negative")
        })?,
        None => usize::MAX,
    };
    let offset = offset.unwrap_or(0);
    let distance = usize::try_from(offset.unsigned_abs()).unwrap_or(usize::MAX).min(bytes.len());
    let start = if offset < 0 { bytes.len() - distance } else { distance };
    let end = start.saturating_add(wanted).min(bytes.len());
    Ok(bytes.get(start..end).unwrap_or_default().to_vec())
}

fn contents(name: &str, values: &[Value]) -> SqlResult<Option<Vec<u8>>> {
    check_role(name, &FILE_READERS)?;
    let path = values.first().and_then(Value::to_text).unwrap_or_default();
    let (offset, length, missing_ok) = match values {
        [_, flag @ Value::Boolean(_), ..] => (None, None, is_true(flag)),
        [_, offset, length, flag] => (offset.as_integer(), length.as_integer(), is_true(flag)),
        _ => (None, None, false),
    };
    if crate::new_files::file_facts(&path)?.is_none() {
        return if missing_ok { Ok(None) } else { Err(missing("open file", &path)) };
    }
    part(crate::new_files::read_file(&path, MOST_BYTES)?, offset, length).map(Some)
}

/// The value of one of these functions.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    Some(match name {
        "pg_read_binary_file" => contents(name, values).map(|bytes| bytes.map_or(Value::Null, Value::Bytea)),
        "pg_read_file" => contents(name, values).and_then(|bytes| match bytes.map(String::from_utf8) {
            None => Ok(Value::Null),
            Some(Ok(text)) if !text.contains('\0') => Ok(Value::Text(text)),
            Some(_) => Err(SqlError::new(
                SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                "invalid byte sequence for encoding \"UTF8\"",
            )),
        }),
        "pg_rotate_logfile" => check_role(name, &[]).map(|()| {
            crate::plpgsql::push_notice(
                crate::plpgsql::RaiseLevel::Warning,
                "rotation not possible because log collection not active",
                &crate::pg_catalog::statement_settings(),
            );
            Value::Boolean(false)
        }),
        _ => return None,
    })
}

fn stamp(at: Option<i64>) -> Value {
    at.map_or(Value::Null, Value::TimestampTz)
}

fn facts_row(facts: &FileFacts) -> Vec<Value> {
    vec![
        Value::BigInt(i64::try_from(facts.bytes).unwrap_or(i64::MAX)),
        stamp(facts.read_at),
        stamp(facts.changed_at),
        stamp(facts.status_changed_at),
        stamp(facts.created_at),
        Value::Boolean(facts.is_directory),
    ]
}

fn directory_rows(values: &[Value]) -> SqlResult<Vec<Vec<Value>>> {
    check_role("pg_ls_dir", &FILE_READERS)?;
    let path = values.first().and_then(Value::to_text).unwrap_or_default();
    let flag = |at: usize| values.get(at).is_some_and(is_true);
    let Some(mut names) = crate::new_files::list_directory(&path)? else {
        return if flag(1) { Ok(Vec::new()) } else { Err(missing("open directory", &path)) };
    };
    if flag(2) {
        names.extend([".".to_owned(), "..".to_owned()]);
    }
    names.sort();
    Ok(names.into_iter().map(|name| vec![Value::Text(name)]).collect())
}

fn slot_directory_rows(slot: &Value) -> SqlResult<Vec<Vec<Value>>> {
    check_role("pg_ls_replslotdir", &MONITORS)?;
    let wanted = slot.to_text().unwrap_or_default();
    let slots = crate::replication_slots::rows("pg_get_replication_slots", &[]).unwrap_or_else(|| Ok(Vec::new()))?;
    let known = slots.iter().any(|row| row.first().and_then(Value::to_text).as_deref() == Some(wanted.as_str()));
    match known {
        true => Ok(Vec::new()),
        false => Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("replication slot \"{wanted}\" does not exist"),
        )),
    }
}

/// The rows of one of these functions.
pub(crate) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    Some(match (name, values) {
        ("pg_ls_dir", _) => directory_rows(values),
        ("pg_ls_replslotdir", [slot]) => slot_directory_rows(slot),
        (
            "pg_ls_logdir" | "pg_ls_waldir" | "pg_ls_summariesdir" | "pg_ls_archive_statusdir" | "pg_ls_tmpdir"
            | "pg_ls_logicalsnapdir" | "pg_ls_logicalmapdir",
            _,
        ) => check_role(name, &MONITORS).map(|()| Vec::new()),
        ("pg_stat_file", [path, rest @ ..]) => check_role(name, &FILE_READERS).and_then(|()| {
            let path = path.to_text().unwrap_or_default();
            match crate::new_files::file_facts(&path)? {
                Some(facts) => Ok(vec![facts_row(&facts)]),
                None if rest.first().is_some_and(is_true) => Ok(vec![vec![Value::Null; 6]]),
                None => Err(missing("stat file", &path)),
            }
        }),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_store::MemoryStore;
    use crate::new_files::FileReader;
    use crate::server_view_tests::{one, rows as shown, run, state};
    use crate::session::Session;

    struct OneDirectory;

    static FILES: OneDirectory = OneDirectory;

    impl FileReader for OneDirectory {
        fn read_file(&self, _: &str, _: usize) -> Result<Vec<u8>, String> {
            Ok(b"egg box".to_vec())
        }

        fn file_facts(&self, path: &str) -> Result<Option<FileFacts>, String> {
            Ok((path == "barn/box.txt").then(|| FileFacts {
                bytes: 7,
                changed_at: Some(0),
                ..FileFacts::default()
            }))
        }

        fn list_directory(&self, path: &str) -> Result<Option<Vec<String>>, String> {
            Ok((path == "barn").then(|| vec!["box.txt".to_owned()]))
        }
    }

    #[test]
    fn files_are_read_listed_and_described() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        session.set_file_reader(&FILES);
        assert_eq!(one(&mut session, "SELECT pg_read_file('barn/box.txt')"), "egg box");
        assert_eq!(one(&mut session, "SELECT pg_read_file('barn/box.txt', 4, 2)"), "bo");
        assert_eq!(one(&mut session, "SELECT pg_read_file('barn/box.txt', -3, 10)"), "box");
        assert_eq!(one(&mut session, "SELECT pg_read_file('barn/none.txt', true) IS NULL"), "t");
        assert_eq!(one(&mut session, "SELECT encode(pg_read_binary_file('barn/box.txt', 0, 1), 'hex')"), "65");
        assert_eq!(shown(&mut session, "SELECT * FROM pg_ls_dir('barn', false, true)"), [".", "..", "box.txt"]);
        assert_eq!(one(&mut session, "SELECT size, isdir FROM pg_stat_file('barn/box.txt')"), "7|f");
        assert_eq!(state(&mut session, "SELECT pg_read_file('barn/none.txt')"), "58P01");
        assert_eq!(state(&mut session, "SELECT pg_read_file('barn/box.txt', 0, -1)"), "22023");
    }

    #[test]
    fn a_server_and_an_ordinary_user_read_no_files() {
        let store = MemoryStore::default();
        crate::memory_store::use_seeded_random_bytes();
        let mut admin = Session::new(&store);
        run(&mut admin, &["CREATE USER clerk WITH PASSWORD 'secret'"]);
        assert_eq!(state(&mut admin, "SELECT pg_read_file('barn/box.txt')"), "0A000");
        let mut clerk = Session::new(&store);
        clerk.set_file_reader(&FILES);
        clerk.identify_role("clerk", "eggdb").unwrap();
        assert_eq!(state(&mut clerk, "SELECT pg_read_file('barn/box.txt')"), "42501");
        assert_eq!(state(&mut clerk, "SELECT * FROM pg_ls_waldir()"), "42501");
    }
}
