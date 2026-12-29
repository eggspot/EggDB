//! `dbstat` and `sqlite_dbpage`, the tables of an SQLite file's own pages, whose rows the
//! session reads before the statement, and `csv`, a table over a file or a text of
//! comma-separated values.

use super::{hidden_column, option_in, shown_column};
use crate::native_tables::{
    NativeColumn, NativeConstraint, NativeModule, NativeOperator, NativeRowSink, NativeTable,
};
use crate::types::Value;
use eggdb_sqlite_format::{SqliteDatabase, SqliteFormatError};
use std::cell::RefCell;
use std::sync::Arc;

const MOST_FILE_BYTES: usize = 1 << 30;
const BYTE_ORDER_MARK: char = '\u{feff}';

/// Which of the page tables a statement reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageTable {
    /// `dbstat`: how each page is used.
    Uses,
    /// `sqlite_dbpage`: the pages' bytes.
    Bytes,
}

#[derive(Default)]
struct Kept {
    uses: Vec<Vec<Value>>,
    bytes: Vec<Vec<Value>>,
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::default();
}

impl PageTable {
    /// The page tables `text` names.
    pub(crate) fn named_in(text: &str) -> Vec<Self> {
        let holds = |name: &str| {
            text.as_bytes()
                .windows(name.len())
                .any(|window| window.eq_ignore_ascii_case(name.as_bytes()))
        };
        let mut found = Vec::new();
        if holds("dbstat") {
            found.push(Self::Uses);
        }
        if holds("sqlite_dbpage") {
            found.push(Self::Bytes);
        }
        found
    }

    /// Reads the rows from `file`, for the statement that runs next.
    pub(crate) fn read(self, file: &mut SqliteDatabase) -> Result<(), SqliteFormatError> {
        file.begin_read()?;
        let rows = match self {
            Self::Uses => page_uses(file),
            Self::Bytes => (1..=file.page_count())
                .map(|number| {
                    Ok(vec![
                        Value::BigInt(i64::from(number)),
                        Value::Bytea(file.page(number)?.as_ref().clone()),
                        Value::Text("main".to_owned()),
                    ])
                })
                .collect(),
        };
        file.end()?;
        let rows = rows?;
        KEPT.with(|kept| {
            let mut kept = kept.borrow_mut();
            match self {
                Self::Uses => kept.uses = rows,
                Self::Bytes => kept.bytes = rows,
            }
        });
        Ok(())
    }
}

/// Forgets the pages read for the statement before.
pub(crate) fn forget() {
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.uses.clear();
        kept.bytes.clear();
    });
}

fn page_uses(file: &mut SqliteDatabase) -> Result<Vec<Vec<Value>>, SqliteFormatError> {
    let mut names = vec![(1, "sqlite_schema".to_owned())];
    names.extend(
        file.schema_rows()?
            .into_iter()
            .filter(|(_, entry)| entry.root_page > 0)
            .map(|(_, entry)| (entry.root_page, entry.name)),
    );
    let roots: Vec<u32> = names.iter().map(|(root, _)| *root).collect();
    let size = file.page_size() as i64;
    let mut rows = Vec::new();
    for used in file.page_uses(&roots)? {
        let Some((_, name)) = names
            .iter()
            .find(|(root, _)| used.root != 0 && *root == used.root)
        else {
            continue;
        };
        let count = |number: usize| Value::BigInt(number as i64);
        rows.push(vec![
            Value::Text(name.clone()),
            Value::Text(used.path),
            Value::BigInt(i64::from(used.page)),
            Value::Text(used.kind.to_owned()),
            count(used.cells),
            count(used.payload),
            count(used.unused),
            count(used.largest_payload),
            Value::BigInt((i64::from(used.page) - 1) * size),
            Value::BigInt(size),
            Value::Text("main".to_owned()),
            Value::BigInt(0),
        ]);
    }
    Ok(rows)
}

fn whole(value: &Value) -> i64 {
    value.as_integer().unwrap_or(0)
}

/// The rows of `dbstat` with one for each table and index in place of one for each page.
fn together(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut sums: Vec<Vec<Value>> = Vec::new();
    for row in rows {
        let same = sums.iter_mut().find(|sum| sum[0] == row[0]);
        let sum = match same {
            Some(sum) => sum,
            None => {
                let mut sum = vec![Value::Null; row.len()];
                sum[0] = row[0].clone();
                sum[10] = row[10].clone();
                sum[11] = Value::BigInt(1);
                sums.push(sum);
                let last = sums.len() - 1;
                &mut sums[last]
            }
        };
        sum[2] = Value::BigInt(whole(&sum[2]) + 1);
        for at in [4, 5, 6, 9] {
            sum[at] = Value::BigInt(whole(&sum[at]) + whole(&row[at]));
        }
        sum[7] = Value::BigInt(whole(&sum[7]).max(whole(&row[7])));
    }
    sums
}

/// The module `dbstat` or `sqlite_dbpage`.
pub(crate) struct PageModule(pub(crate) PageTable);

impl NativeModule for PageModule {
    fn open(&self, _: &str, _: &[String], _: bool) -> Result<Arc<dyn NativeTable>, String> {
        Ok(Arc::new(Pages(self.0)))
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn only_eponymous(&self) -> bool {
        self.0 == PageTable::Bytes
    }
}

struct Pages(PageTable);

impl NativeTable for Pages {
    fn columns(&self) -> Vec<NativeColumn> {
        if self.0 == PageTable::Bytes {
            return vec![
                shown_column("pgno", "INTEGER"),
                shown_column("data", "BLOB"),
                hidden_column("schema"),
            ];
        }
        let mut columns: Vec<NativeColumn> = [
            ("name", "TEXT"),
            ("path", "TEXT"),
            ("pageno", "INTEGER"),
            ("pagetype", "TEXT"),
            ("ncell", "INTEGER"),
            ("payload", "INTEGER"),
            ("unused", "INTEGER"),
            ("mx_payload", "INTEGER"),
            ("pgoffset", "INTEGER"),
            ("pgsize", "INTEGER"),
        ]
        .iter()
        .map(|(name, declared)| shown_column(name, declared))
        .collect();
        columns.push(hidden_column("schema"));
        columns.push(hidden_column("aggregate"));
        columns
    }

    fn rows(
        &self,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> Result<(), String> {
        let given = |column: usize| {
            constraints
                .iter()
                .find(|found| {
                    found.column == Some(column) && found.operator == NativeOperator::Equal
                })
                .map(|found| &found.value)
        };
        let rows = KEPT.with(|kept| match self.0 {
            PageTable::Uses => kept.borrow().uses.clone(),
            PageTable::Bytes => kept.borrow().bytes.clone(),
        });
        let (rows, name) = match self.0 {
            PageTable::Uses if given(11).is_some_and(|value| whole(value) != 0) => {
                (together(rows), given(0))
            }
            PageTable::Uses => (rows, given(0)),
            PageTable::Bytes => (rows, given(0)),
        };
        for (at, row) in rows.into_iter().enumerate() {
            let wanted =
                name.is_none_or(|name| *name == row[0] || name.sql_type() != row[0].sql_type());
            if wanted && !sink(at as i64 + 1, row) {
                break;
            }
        }
        Ok(())
    }
}

/// The module `csv`.
pub(crate) struct CsvModule;

struct CsvTable {
    source: Source,
    header: bool,
    columns: Vec<NativeColumn>,
}

enum Source {
    File(String),
    Text(String),
}

impl Source {
    fn text(&self) -> Result<String, String> {
        match self {
            Self::Text(text) => Ok(text.clone()),
            Self::File(path) => crate::new_files::read_file(path, MOST_FILE_BYTES)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .map_err(|error| format!("cannot open '{path}' for reading: {}", error.message())),
        }
    }
}

/// The records of `text`: fields between commas, quoted ones with their doubled quotes single.
fn records(text: &str, sink: &mut dyn FnMut(Vec<String>) -> bool) {
    let mut rest = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
    let mut fields = Vec::new();
    while !rest.is_empty() || !fields.is_empty() {
        let mut field = String::new();
        if let Some(mut quoted) = rest.strip_prefix('"') {
            loop {
                let Some(end) = quoted.find('"') else {
                    field.push_str(quoted);
                    quoted = "";
                    break;
                };
                field.push_str(&quoted[..end]);
                quoted = &quoted[end + 1..];
                match quoted.strip_prefix('"') {
                    Some(more) => {
                        field.push('"');
                        quoted = more;
                    }
                    None => break,
                }
            }
            rest = quoted;
        }
        let end = rest.find([',', '\n']).unwrap_or(rest.len());
        field.push_str(rest[..end].trim_end_matches('\r'));
        fields.push(field);
        let after = rest[end..].chars().next();
        rest = rest.get(end + 1..).unwrap_or_default();
        if after != Some(',') && !sink(std::mem::take(&mut fields)) {
            return;
        }
        if after == Some(',') && rest.is_empty() {
            fields.push(String::new());
            sink(std::mem::take(&mut fields));
            return;
        }
    }
}

fn is_on(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "" | "1" | "yes" | "true" | "on" => Some(true),
        "0" | "no" | "false" | "off" => Some(false),
        _ => None,
    }
}

fn declared_columns(schema: &str) -> Option<Vec<NativeColumn>> {
    let open = schema.find('(')?;
    let close = schema.rfind(')')?;
    let list = format!(
        "CREATE VIRTUAL TABLE x USING x({})",
        schema.get(open + 1..close)?
    );
    let (_, arguments) = crate::native_tables::module_and_arguments(&list)?;
    Some(
        arguments
            .iter()
            .map(|argument| {
                let words = super::tokenizers::option_words(argument);
                let (name, declared) = words
                    .split_first()
                    .map_or(("", &[][..]), |(name, rest)| (name.as_str(), rest));
                shown_column(name, &declared.join(" "))
            })
            .collect(),
    )
}

impl NativeModule for CsvModule {
    fn open(&self, _: &str, arguments: &[String], _: bool) -> Result<Arc<dyn NativeTable>, String> {
        let (mut source, mut header, mut count, mut schema) = (None, None, None, None);
        for argument in arguments {
            let (name, value) = match option_in(argument) {
                Some(option) => option,
                None if argument.eq_ignore_ascii_case("header") => {
                    ("header".to_owned(), String::new())
                }
                None => return Err(format!("bad parameter: '{argument}'")),
            };
            match name.as_str() {
                "filename" => source = Some(Source::File(value)),
                "data" => source = Some(Source::Text(value)),
                "header" => {
                    header =
                        Some(is_on(&value).ok_or_else(|| format!("bad parameter: '{argument}'"))?);
                }
                "columns" => {
                    let columns: usize = value
                        .parse()
                        .ok()
                        .filter(|count| *count > 0)
                        .ok_or("column= value must be positive")?;
                    count = Some(columns);
                }
                "schema" => schema = Some(value),
                _ => return Err(format!("bad parameter: '{argument}'")),
            }
        }
        let source = source.ok_or("must specify either filename= or data= but not both")?;
        let header = header.unwrap_or(false);
        let columns = match schema {
            Some(schema) => declared_columns(&schema).ok_or("bad schema")?,
            None => {
                let mut first = Vec::new();
                records(&source.text()?, &mut |record| {
                    first = record;
                    false
                });
                (0..count.unwrap_or(first.len()))
                    .map(|at| match first.get(at) {
                        Some(name) if header => shown_column(name, "TEXT"),
                        _ => shown_column(&format!("c{at}"), "TEXT"),
                    })
                    .collect()
            }
        };
        Ok(Arc::new(CsvTable {
            source,
            header,
            columns,
        }))
    }
}

impl NativeTable for CsvTable {
    fn columns(&self) -> Vec<NativeColumn> {
        self.columns.clone()
    }

    fn rows(&self, _: &[NativeConstraint], sink: &mut NativeRowSink<'_>) -> Result<(), String> {
        let mut number = -i64::from(self.header);
        records(&self.source.text()?, &mut |record| {
            number += 1;
            if number == 0 {
                return true;
            }
            let mut row: Vec<Value> = record
                .into_iter()
                .take(self.columns.len())
                .map(Value::Text)
                .collect();
            row.resize(self.columns.len(), Value::Null);
            sink(number, row)
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{PageTable, declared_columns, records};

    #[test]
    fn records_keep_quoted_commas_quotes_and_lines() {
        let mut found = Vec::new();
        records("a,\"b,\"\"c\"\"\nd\"\r\n,x\nlast,", &mut |record| {
            found.push(record);
            true
        });
        assert_eq!(
            found,
            [
                vec!["a".to_owned(), "b,\"c\"\nd".to_owned()],
                vec![String::new(), "x".to_owned()],
                vec!["last".to_owned(), String::new()],
            ]
        );
    }

    #[test]
    fn a_schema_names_the_columns_with_their_types() {
        let columns = declared_columns("CREATE TABLE x(a INT, \"b c\" DECIMAL(5, 2))").unwrap();
        let shown: Vec<(&str, &str)> = columns
            .iter()
            .map(|column| (column.name.as_str(), column.declared_type.as_str()))
            .collect();
        assert_eq!(shown, [("a", "INT"), ("b c", "DECIMAL(5, 2)")]);
    }

    #[test]
    fn a_statement_names_the_page_tables_it_reads() {
        assert_eq!(
            PageTable::named_in("SELECT * FROM DBSTAT, x"),
            [PageTable::Uses]
        );
        assert!(PageTable::named_in("SELECT 1").is_empty());
    }
}
