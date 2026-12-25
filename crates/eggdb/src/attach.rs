use crate::sql::{Dialect, SqlError, SqlResult, SqlState, SqlType, Store, Value};
use crate::{Database, Options, WriteTransaction};
use eggdb_sql::{Attached, AttachedDatabase, AttachedTable};
use eggdb_sqlite_format::{SqliteFile, SqliteValue};
use std::io::Read;
use std::path::{Path, PathBuf};

const ROWS_PER_INSERT: usize = 500;

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qualified(alias: &str, table: &str) -> String {
    format!("{}.{}", quoted(alias), quoted(table))
}

fn sqlite_literal(value: &SqliteValue) -> String {
    match value {
        SqliteValue::Null => "NULL".to_owned(),
        SqliteValue::Integer(number) => number.to_string(),
        SqliteValue::Real(number) if number.is_finite() => format!("{number:?}"),
        SqliteValue::Real(number) if *number > 0.0 => "9e999".to_owned(),
        SqliteValue::Real(number) if *number < 0.0 => "-9e999".to_owned(),
        SqliteValue::Real(_) => "NULL".to_owned(),
        SqliteValue::Text(text) => format!("'{}'", text.replace('\'', "''")),
        SqliteValue::Blob(bytes) => blob(bytes),
    }
}

fn blob(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2 + 3);
    text.push_str("X'");
    for byte in bytes {
        text.push_str(&format!("{byte:02X}"));
    }
    text.push('\'');
    text
}

fn value_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Boolean(flag) => if *flag { "1" } else { "0" }.to_owned(),
        Value::SmallInt(number) => number.to_string(),
        Value::Integer(number) => number.to_string(),
        Value::BigInt(number) => number.to_string(),
        Value::Real(number) if number.is_finite() => format!("{number:?}"),
        Value::Double(number) if number.is_finite() => format!("{number:?}"),
        Value::Bytea(bytes) => blob(bytes),
        other => format!(
            "'{}'",
            other.to_text().unwrap_or_default().replace('\'', "''")
        ),
    }
}

fn affinity(sql_type: SqlType) -> &'static str {
    match sql_type {
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt | SqlType::Boolean => "INTEGER",
        SqlType::Real | SqlType::Double => "REAL",
        SqlType::Numeric(_) => "NUMERIC",
        SqlType::Bytea => "BLOB",
        _ => "TEXT",
    }
}

fn top_level_parts(definitions: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (at, character) in definitions.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&definitions[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&definitions[start..]);
    parts
}

fn rowid_alias(definitions: &str) -> Option<usize> {
    top_level_parts(definitions).iter().position(|part| {
        let words: Vec<String> = part
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        words.get(1).is_some_and(|kind| kind == "integer")
            && words
                .windows(2)
                .any(|pair| pair[0] == "primary" && pair[1] == "key")
    })
}

fn sqlite_statements(path: &Path, alias: &str) -> Result<Vec<String>, String> {
    let file = SqliteFile::open(path).map_err(|error| error.to_string())?;
    let schema = file.schema().map_err(|error| error.to_string())?;
    let mut statements = Vec::new();
    for entry in schema
        .iter()
        .filter(|entry| entry.kind == "table" && !entry.name.starts_with("sqlite_"))
    {
        let Some(sql) = &entry.sql else {
            continue;
        };
        if eggdb_sqlite_format::creates_without_rowid(sql) {
            continue;
        }
        let (Some(open), Some(close)) = (sql.find('('), sql.rfind(')')) else {
            continue;
        };
        let definitions = &sql[open + 1..close];
        statements.push(format!(
            "CREATE TABLE {} ({definitions})",
            qualified(alias, &entry.name)
        ));
        let alias_column = rowid_alias(definitions);
        let rows = file
            .rows(entry.root_page)
            .map_err(|error| error.to_string())?;
        for chunk in rows.chunks(ROWS_PER_INSERT) {
            let tuples: Vec<String> = chunk
                .iter()
                .map(|row| {
                    let values: Vec<String> = row
                        .values
                        .iter()
                        .enumerate()
                        .map(|(index, value)| match (alias_column, value) {
                            (Some(at), SqliteValue::Null) if at == index => row.rowid.to_string(),
                            _ => sqlite_literal(value),
                        })
                        .collect();
                    format!("({})", values.join(", "))
                })
                .collect();
            statements.push(format!(
                "INSERT INTO {} VALUES {}",
                qualified(alias, &entry.name),
                tuples.join(", ")
            ));
        }
    }
    Ok(statements)
}

fn eggdb_statements(path: &Path, alias: &str) -> Result<Vec<String>, String> {
    let database = Database::open_with(path, Options::new().read_only(true))
        .map_err(|error| error.to_string())?;
    let store = Store(&database);
    let mut session = store.session(Dialect::Sqlite);
    let tables = session.tables().map_err(|error| error.to_string())?;
    let mut statements = Vec::new();
    for table in tables.iter().filter(|table| table.schema == "public") {
        let mut definitions: Vec<String> = table
            .columns
            .iter()
            .map(|column| {
                let mut definition =
                    format!("{} {}", quoted(&column.name), affinity(column.sql_type));
                if column.not_null {
                    definition.push_str(" NOT NULL");
                }
                definition
            })
            .collect();
        if !table.primary_key.is_empty() {
            let key: Vec<String> = table.primary_key.iter().map(|name| quoted(name)).collect();
            definitions.push(format!("PRIMARY KEY ({})", key.join(", ")));
        }
        statements.push(format!(
            "CREATE TABLE {} ({})",
            qualified(alias, &table.name),
            definitions.join(", ")
        ));
        let mut rows = Vec::new();
        session
            .execute(
                &format!("SELECT * FROM {}", quoted(&table.name)),
                &mut |result| rows.extend(result.rows),
            )
            .map_err(|error| error.to_string())?;
        for chunk in rows.chunks(ROWS_PER_INSERT) {
            let tuples: Vec<String> = chunk
                .iter()
                .map(|row| {
                    format!(
                        "({})",
                        row.iter().map(value_literal).collect::<Vec<_>>().join(", ")
                    )
                })
                .collect();
            statements.push(format!(
                "INSERT INTO {} VALUES {}",
                qualified(alias, &table.name),
                tuples.join(", ")
            ));
        }
    }
    Ok(statements)
}

fn is_sqlite(path: &Path) -> bool {
    let mut start = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok_and(|()| eggdb_sqlite_format::is_sqlite(&start))
}

/// An attached database file, opened again for each commit that changes it.
#[derive(Debug)]
struct AttachedPath {
    path: PathBuf,
}

fn sql_error(error: &crate::Error) -> SqlError {
    let code = match error.kind() {
        crate::ErrorKind::Locked | crate::ErrorKind::WriterActive => 5,
        crate::ErrorKind::ReadOnly => 8,
        _ => 10,
    };
    SqlError::new(SqlState::IO_ERROR, error.to_string()).with_sqlite_code(code)
}

fn rows_of(transaction: &mut WriteTransaction<'_>, sql: &str) -> SqlResult<Vec<Vec<Value>>> {
    let results = transaction.sql(Dialect::Sqlite, sql)?;
    Ok(results.into_iter().flat_map(|result| result.rows).collect())
}

fn names_of(rows: Vec<Vec<Value>>) -> Vec<String> {
    rows.into_iter()
        .filter_map(|row| row.first().and_then(Value::to_text))
        .collect()
}

fn text_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Makes the table in the file what `table` is, when it is not that already.
fn write_table(transaction: &mut WriteTransaction<'_>, table: &AttachedTable) -> SqlResult<()> {
    let name = quoted(&table.name);
    let listing = format!(
        "SELECT name FROM pragma_table_info({})",
        text_literal(&table.name)
    );
    let columns = names_of(rows_of(transaction, &listing)?);
    let is_same = columns.len() == table.columns.len()
        && columns
            .iter()
            .zip(&table.columns)
            .all(|(ours, theirs)| ours.eq_ignore_ascii_case(theirs));
    if is_same {
        let mut before: Vec<String> = Vec::new();
        for row in rows_of(transaction, &format!("SELECT * FROM {name}"))? {
            before.push(row.iter().map(value_literal).collect::<Vec<_>>().join(","));
        }
        let mut after: Vec<String> = Vec::new();
        for row in &table.rows {
            after.push(row.iter().map(value_literal).collect::<Vec<_>>().join(","));
        }
        before.sort_unstable();
        after.sort_unstable();
        if before == after {
            return Ok(());
        }
        rows_of(transaction, &format!("DELETE FROM {name}"))?;
    } else {
        if !columns.is_empty() {
            rows_of(transaction, &format!("DROP TABLE {name}"))?;
        }
        rows_of(transaction, &table.create)?;
    }
    for rows in table.rows.chunks(ROWS_PER_INSERT) {
        let tuples: Vec<String> = rows
            .iter()
            .map(|row| {
                let values: Vec<String> = row.iter().map(value_literal).collect();
                format!("({})", values.join(", "))
            })
            .collect();
        rows_of(
            transaction,
            &format!("INSERT INTO {name} VALUES {}", tuples.join(", ")),
        )?;
    }
    Ok(())
}

impl AttachedDatabase for AttachedPath {
    fn write_around(
        &self,
        tables: &[AttachedTable],
        commit: &mut dyn FnMut() -> SqlResult<()>,
    ) -> SqlResult<()> {
        let options = Options::new().sqlite_file(true);
        let database =
            Database::open_with(&self.path, options).map_err(|error| sql_error(&error))?;
        let mut transaction = database.begin_write().map_err(|error| sql_error(&error))?;
        let listing = "SELECT name FROM sqlite_schema WHERE type = 'table' \
                       AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'";
        for name in names_of(rows_of(&mut transaction, listing)?) {
            if !tables
                .iter()
                .any(|table| table.name.eq_ignore_ascii_case(&name))
            {
                rows_of(&mut transaction, &format!("DROP TABLE {}", quoted(&name)))?;
            }
        }
        for table in tables {
            write_table(&mut transaction, table)?;
        }
        if let Err(error) = commit() {
            let _ = transaction.rollback();
            return Err(error);
        }
        transaction
            .commit()
            .map(drop)
            .map_err(|error| sql_error(&error))
    }
}

fn read_attached(path: &str, alias: &str) -> Result<Attached, String> {
    let path = Path::new(path.strip_prefix("file:").unwrap_or(path));
    let statements = if !path.exists() {
        Vec::new()
    } else if is_sqlite(path) {
        sqlite_statements(path, alias)?
    } else {
        eggdb_statements(path, alias)?
    };
    let database = Box::new(AttachedPath {
        path: path.to_owned(),
    });
    Ok(Attached {
        statements,
        database,
    })
}

pub(crate) fn install() {
    eggdb_sql::set_attach_reader(Box::new(read_attached));
}
