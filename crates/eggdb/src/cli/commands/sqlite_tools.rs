//! `eggdb sqlite`: the work of SQLite's own tools on SQLite files, and on EggDB's where it
//! applies. `diff` writes the SQL that turns one database into another, as `sqldiff` does;
//! `show` reports how a file uses its pages, as `sqlite3_analyzer` does; `restore` reads what a
//! damaged file still holds, as `.recover` does; `copy` makes a copy of a live file and sends
//! only the pages that differ, as `sqlite3_rsync` does.

use super::Session;
use crate::cli::args::{CommandName, Format, SqliteVerb};
use crate::cli::failure::{Exit, Failure};
use crate::cli::render::json_string;
use eggdb::{Database, Options};
use eggdb_sql::{Dialect, QueryResult, SqlError, SqlResult, Value};
use eggdb_sqlite_format::{
    OpenSettings, PageCopy, PageUse, SqliteDatabase, SqliteFormatError, SqliteRow, SqliteValue,
    guess_page_size, recover_rows, serve_page_copy, take_page_copy,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HEADER_BYTES: usize = 100;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const SSH_VARIABLE: &str = "EGGDB_SSH";
const REMOTE_PROGRAM_VARIABLE: &str = "EGGDB_REMOTE_PROGRAM";
const STANDARD_STREAM: &str = "-";
const REPORT_LABEL_WIDTH: usize = 50;
const REPORT_NUMBER_WIDTH: usize = 10;

const KEYWORDS: [&str; 147] = [
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ALWAYS",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FAIL",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

/// `name` as an identifier of SQLite's dialect: between double quotes unless it is a plain word
/// that is no keyword.
pub(super) fn sqlite_name(name: &str) -> String {
    let plain = name
        .chars()
        .enumerate()
        .all(|(at, c)| c == '_' || c.is_ascii_alphabetic() || (at > 0 && c.is_ascii_digit()));
    let upper = name.to_ascii_uppercase();
    if plain && !name.is_empty() && !KEYWORDS.contains(&upper.as_str()) {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

pub(super) fn sqlite_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The rows `sql` answers, all its statements' together.
pub(super) fn rows_of(
    session: &mut eggdb_sql::Session<'_>,
    sql: &str,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    session.execute(sql, &mut |result: QueryResult| rows.extend(result.rows))?;
    Ok(rows)
}

/// The rows `sql` answers as text, NULL as an empty one.
pub(super) fn texts_of(
    session: &mut eggdb_sql::Session<'_>,
    sql: &str,
) -> SqlResult<Vec<Vec<String>>> {
    Ok(rows_of(session, sql)?
        .into_iter()
        .map(|row| {
            row.iter()
                .map(|value| Dialect::Sqlite.value_text(value).unwrap_or_default())
                .collect()
        })
        .collect())
}

/// An object of a database, as `sqlite_schema` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SchemaObject {
    pub(super) kind: String,
    pub(super) name: String,
    pub(super) table: String,
    pub(super) sql: String,
}

/// The objects of the main database with a `CREATE` statement, in the order they were made.
pub(super) fn schema_objects(session: &mut eggdb_sql::Session<'_>) -> SqlResult<Vec<SchemaObject>> {
    Ok(texts_of(
        session,
        "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid",
    )?
    .into_iter()
    .filter_map(|row| match <[String; 4]>::try_from(row) {
        Ok([kind, name, table, sql]) => Some(SchemaObject {
            kind,
            name,
            table,
            sql,
        }),
        Err(_) => None,
    })
    .collect())
}

/// A column of a table as `PRAGMA table_xinfo` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TableColumn {
    pub(super) name: String,
    pub(super) declared: String,
    pub(super) key_place: usize,
    pub(super) hidden: u8,
}

impl TableColumn {
    fn is_written(&self) -> bool {
        self.hidden == 0
    }
}

pub(super) fn table_columns(
    session: &mut eggdb_sql::Session<'_>,
    table: &str,
) -> SqlResult<Vec<TableColumn>> {
    Ok(texts_of(
        session,
        &format!("PRAGMA table_xinfo({})", sqlite_text(table)),
    )?
    .into_iter()
    .map(|row| {
        let at = |place: usize| row.get(place).cloned().unwrap_or_default();
        TableColumn {
            name: at(1),
            declared: at(2),
            key_place: at(5).parse().unwrap_or(0),
            hidden: at(6).parse().unwrap_or(0),
        }
    })
    .collect())
}

fn is_own(name: &str) -> bool {
    name.get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case("sqlite_"))
}

/// Which parts of a comparison `eggdb sqlite diff` writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DifferenceOptions {
    pub(super) table: Option<String>,
    pub(super) summary: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TableDifference {
    changes: u64,
    inserts: u64,
    deletes: u64,
    unchanged: u64,
}

struct ComparedTable {
    key: Vec<String>,
    others: Vec<String>,
    added: Vec<String>,
}

fn quoted_row(row: Vec<Value>) -> Vec<String> {
    row.into_iter()
        .map(|value| match value {
            Value::Text(text) => text,
            other => Dialect::Sqlite.value_text(&other).unwrap_or_default(),
        })
        .collect()
}

fn quoted_rows(
    session: &mut eggdb_sql::Session<'_>,
    table: &str,
    columns: &[String],
    key_columns: usize,
) -> SqlResult<Vec<Vec<String>>> {
    let shown: Vec<String> = columns
        .iter()
        .map(|column| format!("quote({column})"))
        .collect();
    let order: Vec<&str> = columns
        .iter()
        .take(key_columns)
        .map(String::as_str)
        .collect();
    let sql = format!(
        "SELECT {} FROM {} ORDER BY {}",
        shown.join(", "),
        sqlite_name(table),
        order.join(", ")
    );
    Ok(rows_of(session, &sql)?
        .into_iter()
        .map(quoted_row)
        .collect())
}

fn insert_all(
    session: &mut eggdb_sql::Session<'_>,
    table: &str,
    out: &mut String,
) -> SqlResult<u64> {
    let columns: Vec<String> = table_columns(session, table)?
        .iter()
        .filter(|column| column.is_written())
        .map(|column| sqlite_name(&column.name))
        .collect();
    if columns.is_empty() {
        return Ok(0);
    }
    let shown: Vec<String> = columns
        .iter()
        .map(|column| format!("quote({column})"))
        .collect();
    let sql = format!("SELECT {} FROM {}", shown.join(", "), sqlite_name(table));
    let rows = rows_of(session, &sql)?;
    let count = rows.len() as u64;
    for row in rows {
        let _ = writeln!(
            out,
            "INSERT INTO {}({}) VALUES({});",
            sqlite_name(table),
            columns.join(","),
            quoted_row(row).join(",")
        );
    }
    Ok(count)
}

fn comparable(before: &[TableColumn], after: &[TableColumn]) -> Option<ComparedTable> {
    let same = before.len() <= after.len()
        && before.iter().zip(after).all(|(old, new)| {
            old.name.eq_ignore_ascii_case(&new.name)
                && old.key_place == new.key_place
                && old.hidden == new.hidden
        });
    let added = after.get(before.len()..).unwrap_or_default();
    if !same
        || added
            .iter()
            .any(|column| column.key_place > 0 || !column.is_written())
    {
        return None;
    }
    let mut key: Vec<&TableColumn> = after.iter().filter(|column| column.key_place > 0).collect();
    key.sort_by_key(|column| column.key_place);
    let others = after
        .iter()
        .filter(|column| column.key_place == 0 && column.is_written())
        .map(|column| sqlite_name(&column.name))
        .collect();
    Some(ComparedTable {
        key: if key.is_empty() {
            vec!["rowid".to_owned()]
        } else {
            key.iter().map(|column| sqlite_name(&column.name)).collect()
        },
        others,
        added: added.iter().map(|column| column.name.clone()).collect(),
    })
}

fn compare_rows(
    table: &str,
    compared: &ComparedTable,
    before: &mut eggdb_sql::Session<'_>,
    after: &mut eggdb_sql::Session<'_>,
    out: &mut String,
) -> SqlResult<TableDifference> {
    let keys = compared.key.len();
    let old_others = compared.others.len() - compared.added.len();
    let columns = |others: usize| -> Vec<String> {
        compared
            .key
            .iter()
            .chain(compared.others.iter().take(others))
            .cloned()
            .collect()
    };
    let old_rows = quoted_rows(before, table, &columns(old_others), keys)?;
    let new_rows = quoted_rows(after, table, &columns(compared.others.len()), keys)?;
    let by_key: HashMap<&[String], usize> = new_rows
        .iter()
        .enumerate()
        .map(|(at, row)| (&row[..keys], at))
        .collect();
    let mut kept = vec![false; new_rows.len()];
    let mut difference = TableDifference::default();
    let name = sqlite_name(table);
    let matches_key = |row: &[String]| -> String {
        compared
            .key
            .iter()
            .zip(row)
            .map(|(column, value)| {
                if value == "NULL" {
                    format!("{column} IS NULL")
                } else {
                    format!("{column}={value}")
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    for row in &old_rows {
        let Some(at) = by_key.get(&row[..keys]) else {
            difference.deletes += 1;
            let _ = writeln!(out, "DELETE FROM {name} WHERE {};", matches_key(row));
            continue;
        };
        kept[*at] = true;
        let changed: Vec<String> = compared
            .others
            .iter()
            .zip(&new_rows[*at][keys..])
            .enumerate()
            .filter(|(place, (_, value))| {
                row.get(keys + place)
                    .map_or(value.as_str() != "NULL", |old| old != *value)
            })
            .map(|(_, (column, value))| format!("{column}={value}"))
            .collect();
        if changed.is_empty() {
            difference.unchanged += 1;
        } else {
            difference.changes += 1;
            let _ = writeln!(
                out,
                "UPDATE {name} SET {} WHERE {};",
                changed.join(", "),
                matches_key(row)
            );
        }
    }
    for (row, _) in new_rows.iter().zip(&kept).filter(|(_, kept)| !**kept) {
        difference.inserts += 1;
        let _ = writeln!(
            out,
            "INSERT INTO {name}({}) VALUES({});",
            columns(compared.others.len()).join(","),
            row.join(",")
        );
    }
    Ok(difference)
}

/// The SQL that turns the database of `before` into that of `after`, or with
/// [`DifferenceOptions::summary`] a line of counts for each table.
pub(super) fn difference_script(
    before: &mut eggdb_sql::Session<'_>,
    after: &mut eggdb_sql::Session<'_>,
    options: &DifferenceOptions,
) -> SqlResult<String> {
    let old = schema_objects(before)?;
    let new = schema_objects(after)?;
    let asked = |name: &str| {
        options
            .table
            .as_ref()
            .is_none_or(|table| table.eq_ignore_ascii_case(name))
    };
    let of_kind = |objects: &[SchemaObject], kind: &str| -> BTreeMap<String, SchemaObject> {
        objects
            .iter()
            .filter(|object| object.kind == kind && asked(&object.table) && !is_own(&object.name))
            .map(|object| (object.name.to_ascii_lowercase(), object.clone()))
            .collect()
    };
    let mut out = String::new();
    let mut summary = String::new();
    let mut made_again = BTreeSet::new();
    for kind in ["trigger", "view"] {
        let later = of_kind(&new, kind);
        for (key, object) in of_kind(&old, kind) {
            if later.get(&key).is_none_or(|kept| kept.sql != object.sql) {
                let _ = writeln!(
                    out,
                    "DROP {} {};",
                    kind.to_ascii_uppercase(),
                    sqlite_name(&object.name)
                );
            }
        }
    }
    let old_tables = of_kind(&old, "table");
    let new_tables = of_kind(&new, "table");
    let names: BTreeSet<&String> = old_tables.keys().chain(new_tables.keys()).collect();
    for key in names {
        let mut count = TableDifference::default();
        match (old_tables.get(key), new_tables.get(key)) {
            (Some(gone), None) => {
                count.deletes = row_count(before, &gone.name)?;
                let _ = writeln!(out, "DROP TABLE {};", sqlite_name(&gone.name));
            }
            (None, Some(added)) => {
                let _ = writeln!(out, "{};", added.sql);
                count.inserts = insert_all(after, &added.name, &mut out)?;
            }
            (Some(was), Some(is)) => {
                let old_columns = table_columns(before, &was.name)?;
                let new_columns = table_columns(after, &is.name)?;
                match comparable(&old_columns, &new_columns) {
                    Some(compared) => {
                        for name in &compared.added {
                            let declared = new_columns
                                .iter()
                                .find(|column| &column.name == name)
                                .map_or("", |column| column.declared.as_str());
                            let column = format!("{} {declared}", sqlite_name(name));
                            let _ = writeln!(
                                out,
                                "ALTER TABLE {} ADD COLUMN {};",
                                sqlite_name(&is.name),
                                column.trim_end()
                            );
                        }
                        count = compare_rows(&is.name, &compared, before, after, &mut out)?;
                    }
                    None => {
                        made_again.insert(key.clone());
                        count.deletes = row_count(before, &was.name)?;
                        let _ = writeln!(
                            out,
                            "DROP TABLE {}; -- its columns differ\n{};",
                            sqlite_name(&was.name),
                            is.sql
                        );
                        count.inserts = insert_all(after, &is.name, &mut out)?;
                    }
                }
            }
            (None, None) => {}
        }
        let shown = new_tables
            .get(key)
            .or_else(|| old_tables.get(key))
            .map_or(key.as_str(), |table| table.name.as_str());
        let _ = writeln!(
            summary,
            "{shown}: {} changes, {} inserts, {} deletes, {} unchanged",
            count.changes, count.inserts, count.deletes, count.unchanged
        );
    }
    let new_indexes = of_kind(&new, "index");
    let old_indexes = of_kind(&old, "index");
    let gone_with_its_table = |object: &SchemaObject| {
        let table = object.table.to_ascii_lowercase();
        made_again.contains(&table) || !new_tables.contains_key(&table)
    };
    for (key, index) in &old_indexes {
        if new_indexes
            .get(key)
            .is_none_or(|kept| kept.sql != index.sql)
            && !gone_with_its_table(index)
        {
            let _ = writeln!(out, "DROP INDEX {};", sqlite_name(&index.name));
        }
    }
    for (key, index) in &new_indexes {
        if old_indexes
            .get(key)
            .is_none_or(|kept| kept.sql != index.sql)
            || made_again.contains(&index.table.to_ascii_lowercase())
        {
            let _ = writeln!(out, "{};", index.sql);
        }
    }
    for kind in ["view", "trigger"] {
        let earlier = of_kind(&old, kind);
        for (key, object) in of_kind(&new, kind) {
            if earlier.get(&key).is_none_or(|kept| kept.sql != object.sql)
                || (kind == "trigger" && made_again.contains(&object.table.to_ascii_lowercase()))
            {
                let _ = writeln!(out, "{};", object.sql);
            }
        }
    }
    Ok(if options.summary { summary } else { out })
}

fn row_count(session: &mut eggdb_sql::Session<'_>, table: &str) -> SqlResult<u64> {
    let rows = texts_of(
        session,
        &format!("SELECT count(*) FROM {}", sqlite_name(table)),
    )?;
    Ok(rows
        .first()
        .and_then(|row| row.first())
        .and_then(|count| count.parse().ok())
        .unwrap_or(0))
}

/// How the pages of one table or index are used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SpaceUse {
    name: String,
    table: String,
    is_index: bool,
    entries: u64,
    leaf_entries: u64,
    payload: u64,
    overflow_payload_entries: u64,
    largest_payload: u64,
    interior_pages: u64,
    leaf_pages: u64,
    overflow_pages: u64,
    interior_unused: u64,
    leaf_unused: u64,
    overflow_unused: u64,
    interior_cells: u64,
    depth: usize,
    gaps: u64,
}

impl SpaceUse {
    fn pages(&self) -> u64 {
        self.interior_pages + self.leaf_pages + self.overflow_pages
    }

    fn unused(&self) -> u64 {
        self.interior_unused + self.leaf_unused + self.overflow_unused
    }

    fn of(name: &str, table: &str, is_index: bool, pages: &[&PageUse]) -> Self {
        let mut used = Self {
            name: name.to_owned(),
            table: table.to_owned(),
            is_index,
            ..Self::default()
        };
        let mut previous = None;
        for page in pages {
            let (cells, unused) = (page.cells as u64, page.unused as u64);
            match page.kind {
                "internal" => {
                    used.interior_pages += 1;
                    used.interior_unused += unused;
                    used.interior_cells += cells + 1;
                    if is_index {
                        used.entries += cells;
                    }
                }
                "leaf" => {
                    used.leaf_pages += 1;
                    used.leaf_unused += unused;
                    used.entries += cells;
                    used.leaf_entries += cells;
                }
                _ => {
                    used.overflow_pages += 1;
                    used.overflow_unused += unused;
                    if page.path.ends_with("+000000") {
                        used.overflow_payload_entries += 1;
                    }
                }
            }
            used.payload += page.payload as u64;
            used.largest_payload = used.largest_payload.max(page.largest_payload as u64);
            used.depth = used.depth.max(page.path.matches('/').count());
            if previous.is_some_and(|before: u32| before + 1 != page.page) {
                used.gaps += 1;
            }
            previous = Some(page.page);
        }
        used
    }

    fn together<'u>(name: &str, parts: impl Iterator<Item = &'u Self>) -> Self {
        let mut all = Self {
            name: name.to_owned(),
            ..Self::default()
        };
        for part in parts {
            all.entries += part.entries;
            all.leaf_entries += part.leaf_entries;
            all.payload += part.payload;
            all.overflow_payload_entries += part.overflow_payload_entries;
            all.largest_payload = all.largest_payload.max(part.largest_payload);
            all.interior_pages += part.interior_pages;
            all.leaf_pages += part.leaf_pages;
            all.overflow_pages += part.overflow_pages;
            all.interior_unused += part.interior_unused;
            all.leaf_unused += part.leaf_unused;
            all.overflow_unused += part.overflow_unused;
            all.interior_cells += part.interior_cells;
            all.depth = all.depth.max(part.depth);
            all.gaps += part.gaps;
        }
        all
    }
}

struct SpaceReport {
    file: String,
    page_size: u64,
    pages: u64,
    free_pages: u64,
    pointer_pages: u64,
    unused_pages: u64,
    auto_vacuum: bool,
    trees: Vec<SpaceUse>,
}

fn share(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

fn report_line(out: &mut String, label: &str, number: &str, percent: Option<f64>) {
    let dots = ".".repeat(REPORT_LABEL_WIDTH.saturating_sub(label.chars().count()));
    let percent = percent.map_or_else(String::new, |percent| format!(" {percent:>5.1}%"));
    let line = format!("{label}{dots} {number:<REPORT_NUMBER_WIDTH$}{percent}");
    out.push_str(line.trim_end());
    out.push('\n');
}

fn report_heading(out: &mut String, title: &str) {
    let stars = "*".repeat(75usize.saturating_sub(title.chars().count()));
    let _ = writeln!(out, "\n*** {title} {stars}\n");
}

impl SpaceReport {
    fn read(path: &Path) -> Result<Self, SqliteFormatError> {
        let mut file = SqliteDatabase::open(
            path,
            OpenSettings {
                read_only: true,
                durable: true,
            },
        )?;
        file.begin_read()?;
        let schema = file.snapshot()?.schema()?;
        let mut roots = vec![1];
        roots.extend(
            schema
                .iter()
                .map(|entry| entry.root_page)
                .filter(|root| *root > 0),
        );
        let uses = file.page_uses(&roots)?;
        let mut trees = Vec::new();
        let pages_of =
            |root: u32| -> Vec<&PageUse> { uses.iter().filter(|used| used.root == root).collect() };
        trees.push(SpaceUse::of(
            "sqlite_schema",
            "sqlite_schema",
            false,
            &pages_of(1),
        ));
        for entry in schema.iter().filter(|entry| entry.root_page > 0) {
            trees.push(SpaceUse::of(
                &entry.name,
                &entry.table,
                entry.kind == "index",
                &pages_of(entry.root_page),
            ));
        }
        let counted = |kind: &str| {
            uses.iter()
                .filter(|used| used.root == 0 && used.kind == kind)
                .count() as u64
        };
        let report = Self {
            file: path.display().to_string(),
            page_size: file.page_size() as u64,
            pages: u64::from(file.page_count()),
            free_pages: counted("free"),
            pointer_pages: counted("pointers"),
            unused_pages: counted("unused"),
            auto_vacuum: counted("pointers") > 0,
            trees,
        };
        file.end()?;
        Ok(report)
    }

    fn section(&self, out: &mut String, title: &str, used: &SpaceUse) {
        report_heading(out, title);
        let storage = used.pages() * self.page_size;
        let mut line = |label: &str, number: String, percent: Option<f64>| {
            report_line(out, label, &number, percent);
        };
        line(
            "Percentage of total database",
            format!("{:.1}%", share(used.pages(), self.pages)),
            None,
        );
        line("Number of entries", used.entries.to_string(), None);
        line("Bytes of storage consumed", storage.to_string(), None);
        line(
            "Bytes of payload",
            used.payload.to_string(),
            Some(share(used.payload, storage)),
        );
        if used.depth > 0 {
            line("B-tree depth", used.depth.to_string(), None);
        }
        if used.entries > 0 {
            line(
                "Average payload per entry",
                format!("{:.2}", used.payload as f64 / used.entries as f64),
                None,
            );
            line(
                "Average unused bytes per entry",
                format!("{:.2}", used.unused() as f64 / used.entries as f64),
                None,
            );
        }
        if used.interior_pages > 0 {
            line(
                "Average fanout",
                format!(
                    "{:.2}",
                    used.interior_cells as f64 / used.interior_pages as f64
                ),
                None,
            );
        }
        if used.pages() > 1 {
            line(
                "Non-sequential pages",
                used.gaps.to_string(),
                Some(share(used.gaps, used.pages() - 1)),
            );
        }
        line(
            "Maximum payload per entry",
            used.largest_payload.to_string(),
            None,
        );
        line(
            "Entries that use overflow",
            used.overflow_payload_entries.to_string(),
            Some(share(used.overflow_payload_entries, used.entries)),
        );
        if used.interior_pages > 0 {
            line("Index pages used", used.interior_pages.to_string(), None);
        }
        line("Primary pages used", used.leaf_pages.to_string(), None);
        line("Overflow pages used", used.overflow_pages.to_string(), None);
        line("Total pages used", used.pages().to_string(), None);
        for (label, unused, pages) in [
            (
                "Unused bytes on index pages",
                used.interior_unused,
                used.interior_pages,
            ),
            (
                "Unused bytes on primary pages",
                used.leaf_unused,
                used.leaf_pages,
            ),
            (
                "Unused bytes on overflow pages",
                used.overflow_unused,
                used.overflow_pages,
            ),
            ("Unused bytes on all pages", used.unused(), used.pages()),
        ] {
            if pages > 0 {
                line(
                    label,
                    unused.to_string(),
                    Some(share(unused, pages * self.page_size)),
                );
            }
        }
    }

    fn text(&self) -> String {
        let mut out = format!("/** Disk-Space Utilization Report For {}\n\n", self.file);
        let stored: u64 = self.trees.iter().map(SpaceUse::pages).sum();
        let bytes = self.pages * self.page_size;
        let payload: u64 = self
            .trees
            .iter()
            .filter(|tree| !tree.is_index && tree.name != "sqlite_schema")
            .map(|tree| tree.payload)
            .sum();
        let indexes = self.trees.iter().filter(|tree| tree.is_index).count();
        for (label, number, percent) in [
            ("Page size in bytes", self.page_size, None),
            ("Pages in the whole file", self.pages, None),
            (
                "Pages that store data",
                stored,
                Some(share(stored, self.pages)),
            ),
            (
                "Pages on the freelist",
                self.free_pages,
                Some(share(self.free_pages, self.pages)),
            ),
            (
                "Pages of auto-vacuum overhead",
                self.pointer_pages,
                Some(share(self.pointer_pages, self.pages)),
            ),
            (
                "Pages nothing uses",
                self.unused_pages,
                Some(share(self.unused_pages, self.pages)),
            ),
            (
                "Number of tables in the database",
                (self.trees.len() - indexes) as u64,
                None,
            ),
            ("Number of indices", indexes as u64, None),
            ("Size of the file in bytes", bytes, None),
            (
                "Bytes of user payload stored",
                payload,
                Some(share(payload, bytes)),
            ),
        ] {
            report_line(&mut out, label, &number.to_string(), percent);
        }
        report_heading(&mut out, "Page counts for all tables with their indices");
        let mut by_table: BTreeMap<String, u64> = BTreeMap::new();
        for tree in &self.trees {
            *by_table.entry(tree.table.to_ascii_uppercase()).or_default() += tree.pages();
        }
        let mut tables: Vec<(&String, &u64)> = by_table.iter().collect();
        tables.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (table, pages) in tables {
            report_line(
                &mut out,
                table,
                &pages.to_string(),
                Some(share(*pages, self.pages)),
            );
        }
        self.section(
            &mut out,
            "All tables and indices",
            &SpaceUse::together("all", self.trees.iter()),
        );
        if indexes > 0 {
            self.section(
                &mut out,
                "All tables",
                &SpaceUse::together("tables", self.trees.iter().filter(|tree| !tree.is_index)),
            );
            self.section(
                &mut out,
                "All indices",
                &SpaceUse::together("indices", self.trees.iter().filter(|tree| tree.is_index)),
            );
        }
        for table in self.trees.iter().filter(|tree| !tree.is_index) {
            let name = table.name.to_ascii_uppercase();
            let own: Vec<&SpaceUse> = self
                .trees
                .iter()
                .filter(|tree| tree.is_index && tree.table.eq_ignore_ascii_case(&table.name))
                .collect();
            if own.is_empty() {
                self.section(&mut out, &format!("Table {name}"), table);
                continue;
            }
            self.section(
                &mut out,
                &format!("Table {name} and all its indices"),
                &SpaceUse::together(
                    &table.name,
                    own.iter().copied().chain(std::iter::once(table)),
                ),
            );
            self.section(&mut out, &format!("Table {name} w/o any indices"), table);
            for index in own {
                self.section(
                    &mut out,
                    &format!("Index {} of table {name}", index.name.to_ascii_uppercase()),
                    index,
                );
            }
        }
        out.push_str(
            "\n*******************************************************************************\nThe figures again as SQL, which this whole report can be run as:\n*/\nBEGIN;\nCREATE TABLE space_used(name TEXT, tblname TEXT, is_index BOOLEAN, nentry INT, leaf_entries INT, depth INT, payload INT, mx_payload INT, ovfl_cnt INT, int_pages INT, leaf_pages INT, ovfl_pages INT, int_unused INT, leaf_unused INT, ovfl_unused INT, gap_cnt INT);\n",
        );
        for tree in &self.trees {
            let _ = writeln!(
                out,
                "INSERT INTO space_used VALUES({},{},{},{});",
                sqlite_text(&tree.name),
                sqlite_text(&tree.table),
                i32::from(tree.is_index),
                [
                    tree.entries,
                    tree.leaf_entries,
                    tree.depth as u64,
                    tree.payload,
                    tree.largest_payload,
                    tree.overflow_payload_entries,
                    tree.interior_pages,
                    tree.leaf_pages,
                    tree.overflow_pages,
                    tree.interior_unused,
                    tree.leaf_unused,
                    tree.overflow_unused,
                    tree.gaps,
                ]
                .map(|number| number.to_string())
                .join(",")
            );
        }
        out.push_str("COMMIT;\n");
        out
    }

    fn json(&self) -> String {
        let trees: Vec<String> = self
            .trees
            .iter()
            .map(|tree| {
                format!(
                    "{{\"name\":{},\"table\":{},\"is_index\":{},\"entries\":{},\"depth\":{},\"payload_bytes\":{},\"largest_payload\":{},\"overflow_entries\":{},\"interior_pages\":{},\"leaf_pages\":{},\"overflow_pages\":{},\"unused_bytes\":{}}}",
                    json_string(&tree.name),
                    json_string(&tree.table),
                    tree.is_index,
                    tree.entries,
                    tree.depth,
                    tree.payload,
                    tree.largest_payload,
                    tree.overflow_payload_entries,
                    tree.interior_pages,
                    tree.leaf_pages,
                    tree.overflow_pages,
                    tree.unused()
                )
            })
            .collect();
        format!(
            "{{\"file\":{},\"page_size\":{},\"pages\":{},\"free_pages\":{},\"auto_vacuum\":{},\"trees\":[{}]}}\n",
            json_string(&self.file),
            self.page_size,
            self.pages,
            self.free_pages,
            self.auto_vacuum,
            trees.join(",")
        )
    }
}

/// What a damaged file gave back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Recovered {
    pub(super) script: String,
    pub(super) tables: u64,
    pub(super) rows: u64,
    pub(super) lost_rows: u64,
}

fn stored_literal(value: &SqliteValue) -> String {
    match value {
        SqliteValue::Null => "NULL".to_owned(),
        SqliteValue::Integer(number) => number.to_string(),
        SqliteValue::Real(number) => {
            super::shell_modes::literal(&Value::Double(*number), Dialect::Sqlite)
        }
        SqliteValue::Text(text) => sqlite_text(text),
        SqliteValue::Blob(bytes) => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("X'{digits}'")
        }
    }
}

fn with_header(bytes: &[u8]) -> Result<Vec<u8>, SqliteFormatError> {
    let mut whole = bytes.to_vec();
    let page_size = guess_page_size(bytes).ok_or_else(|| {
        SqliteFormatError::Damaged("no page of it looks like one of an SQLite file".to_owned())
    })?;
    if whole.len() < HEADER_BYTES {
        return Err(SqliteFormatError::Damaged("it is too short".to_owned()));
    }
    let size = if page_size == 65_536 {
        1
    } else {
        page_size as u16
    };
    let mut header = [0u8; HEADER_BYTES];
    header[..16].copy_from_slice(SQLITE_MAGIC);
    header[16..18].copy_from_slice(&size.to_be_bytes());
    header[18] = 1;
    header[19] = 1;
    header[21] = 64;
    header[22] = 32;
    header[23] = 32;
    header[47] = 4;
    header[59] = 1;
    whole[..HEADER_BYTES].copy_from_slice(&header);
    Ok(whole)
}

struct SalvagedObject {
    kind: String,
    name: String,
    root: u32,
    sql: String,
}

fn salvaged_schema(rows: &[SqliteRow]) -> Vec<SalvagedObject> {
    rows.iter()
        .filter_map(|row| match row.values.as_slice() {
            [
                SqliteValue::Text(kind),
                SqliteValue::Text(name),
                _,
                root,
                SqliteValue::Text(sql),
            ] => Some(SalvagedObject {
                kind: kind.clone(),
                name: name.clone(),
                root: match root {
                    SqliteValue::Integer(root) => u32::try_from(*root).unwrap_or(0),
                    _ => 0,
                },
                sql: sql.clone(),
            }),
            _ => None,
        })
        .collect()
}

struct RecordShape {
    names: Vec<String>,
    rowid_alias: Option<usize>,
    written: Vec<bool>,
}

fn record_shape(session: &mut eggdb_sql::Session<'_>, table: &str) -> SqlResult<RecordShape> {
    let columns = table_columns(session, table)?;
    let keys = columns.iter().filter(|column| column.key_place > 0).count();
    let stored: Vec<&TableColumn> = columns.iter().filter(|column| column.hidden != 2).collect();
    Ok(RecordShape {
        rowid_alias: stored.iter().position(|column| {
            keys == 1 && column.key_place > 0 && column.declared.eq_ignore_ascii_case("INTEGER")
        }),
        names: stored
            .iter()
            .map(|column| sqlite_name(&column.name))
            .collect(),
        written: stored.iter().map(|column| column.is_written()).collect(),
    })
}

fn recovered_inserts(table: &str, shape: &RecordShape, rows: &[SqliteRow], out: &mut String) {
    let target = sqlite_name(table);
    let hidden_rowid = shape.rowid_alias.is_none()
        && !shape
            .names
            .iter()
            .any(|name| name.eq_ignore_ascii_case("rowid"));
    for row in rows {
        let mut names: Vec<&str> = Vec::new();
        let mut values = Vec::new();
        if hidden_rowid {
            names.push("rowid");
            values.push(row.rowid.to_string());
        }
        for (place, value) in row.values.iter().enumerate() {
            let (Some(name), Some(true)) = (shape.names.get(place), shape.written.get(place))
            else {
                continue;
            };
            names.push(name);
            values.push(match value {
                SqliteValue::Null if shape.rowid_alias == Some(place) => row.rowid.to_string(),
                value => stored_literal(value),
            });
        }
        let _ = writeln!(
            out,
            "INSERT OR IGNORE INTO {target}({}) VALUES({});",
            names.join(", "),
            values.join(", ")
        );
    }
}

/// The SQL that makes again what the SQLite file of `bytes` still holds: its tables with every
/// row a readable page gives, its indexes, views and triggers, and in `lost_and_found` the rows
/// whose table is not known any more.
pub(super) fn recovered_script(bytes: &[u8]) -> Result<Recovered, SqliteFormatError> {
    let repaired;
    let bytes = if recover_rows(bytes, &[]).is_ok() {
        bytes
    } else {
        repaired = with_header(bytes)?;
        &repaired
    };
    let schema_rows = recover_rows(bytes, &[])?
        .tables
        .remove(&1)
        .unwrap_or_default();
    let objects = salvaged_schema(&schema_rows);
    let table_roots: Vec<u32> = objects
        .iter()
        .filter(|object| object.kind == "table" && object.root > 1)
        .map(|object| object.root)
        .collect();
    let mut found = recover_rows(bytes, &table_roots)?;
    let model = Database::in_memory().map_err(|error| SqliteFormatError::Io(error.to_string()))?;
    let store = model.sql_store();
    let mut session = store.session(Dialect::Sqlite);
    let mut recovered = Recovered {
        script: "BEGIN;\n".to_owned(),
        ..Recovered::default()
    };
    let mut later = String::new();
    for object in &objects {
        if object.kind != "table" {
            let _ = writeln!(later, "{};", object.sql);
            continue;
        }
        let rows = found.tables.remove(&object.root).unwrap_or_default();
        if is_own(&object.name) {
            if object.name == "sqlite_sequence" {
                for row in &rows {
                    if let [SqliteValue::Text(name), SqliteValue::Integer(last)] =
                        row.values.as_slice()
                    {
                        let _ = writeln!(
                            later,
                            "DELETE FROM sqlite_sequence WHERE name = {0};\nINSERT INTO sqlite_sequence VALUES({0}, {last});",
                            sqlite_text(name)
                        );
                    }
                }
            }
            continue;
        }
        let shape = session
            .execute(&object.sql, &mut |_| {})
            .and_then(|()| record_shape(&mut session, &object.name));
        match shape {
            Ok(shape) => {
                recovered.tables += 1;
                recovered.rows += rows.len() as u64;
                let _ = writeln!(recovered.script, "{};", object.sql);
                recovered_inserts(&object.name, &shape, &rows, &mut recovered.script);
            }
            Err(_) => found
                .lost
                .extend(rows.into_iter().map(|row| eggdb_sqlite_format::LostRow {
                    page: object.root,
                    root: object.root,
                    row,
                })),
        }
    }
    recovered.lost_rows = found.lost.len() as u64;
    if let Some(fields) = found.lost.iter().map(|lost| lost.row.values.len()).max() {
        let taken: BTreeSet<String> = objects
            .iter()
            .map(|object| object.name.to_ascii_lowercase())
            .collect();
        let name = std::iter::once("lost_and_found".to_owned())
            .chain((0..).map(|number| format!("lost_and_found_{number}")))
            .find(|name| !taken.contains(name))
            .unwrap_or_default();
        let columns: String = (0..fields).map(|field| format!(", c{field}")).collect();
        let _ = writeln!(
            recovered.script,
            "CREATE TABLE {name}(rootpgno INTEGER, pgno INTEGER, nfield INTEGER, id INTEGER{columns});"
        );
        for lost in &found.lost {
            let mut values: Vec<String> = lost.row.values.iter().map(stored_literal).collect();
            values.resize(fields, "NULL".to_owned());
            values.insert(0, lost.row.rowid.to_string());
            let _ = writeln!(
                recovered.script,
                "INSERT INTO {name} VALUES({}, {}, {}, {});",
                lost.root,
                lost.page,
                lost.row.values.len(),
                values.join(", ")
            );
        }
    }
    recovered.script.push_str(&later);
    recovered.script.push_str("COMMIT;\n");
    Ok(recovered)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CopyEnd {
    Stream,
    Local(PathBuf),
    Remote { host: String, path: String },
}

impl CopyEnd {
    fn parse(text: &str) -> Result<Self, String> {
        if text == STANDARD_STREAM {
            return Ok(Self::Stream);
        }
        let Some((host, path)) = text.split_once(':') else {
            return Ok(Self::Local(PathBuf::from(text)));
        };
        if host.contains(['/', '\\']) || host.chars().count() < 2 {
            return Ok(Self::Local(PathBuf::from(text)));
        }
        if host.starts_with('-') || path.is_empty() {
            return Err(format!("'{text}' is no user@host:path"));
        }
        Ok(Self::Remote {
            host: host.to_owned(),
            path: path.to_owned(),
        })
    }
}

fn for_a_shell(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn remote_command(host: &str, arguments: &[&str]) -> Command {
    let ssh = std::env::var_os(SSH_VARIABLE).unwrap_or_else(|| "ssh".into());
    let program = std::env::var(REMOTE_PROGRAM_VARIABLE).unwrap_or_else(|_| "eggdb".to_owned());
    let mut line = for_a_shell(&program);
    for argument in ["sqlite", "copy"].iter().chain(arguments) {
        line.push(' ');
        line.push_str(&for_a_shell(argument));
    }
    let mut command = Command::new(ssh);
    command
        .arg("-e")
        .arg("none")
        .arg("--")
        .arg(host)
        .arg(line)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    command
}

fn with_remote(
    mut command: Command,
    host: &str,
    body: impl FnOnce(&mut dyn Read, &mut dyn Write) -> Result<PageCopy, SqliteFormatError>,
) -> Result<PageCopy, SqliteFormatError> {
    let failed =
        |error: std::io::Error| SqliteFormatError::Io(format!("cannot reach {host}: {error}"));
    let mut child = command.spawn().map_err(failed)?;
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(SqliteFormatError::Io(format!("cannot talk to {host}")));
    };
    let mut reader = BufReader::new(output);
    let mut writer = BufWriter::new(input);
    let copied = body(&mut reader, &mut writer);
    drop(writer);
    drop(reader);
    let ended = child.wait().map_err(failed)?;
    let copied = copied?;
    if ended.success() {
        Ok(copied)
    } else {
        Err(SqliteFormatError::Io(format!(
            "eggdb on {host} failed ({ended}); the copy may be the old one"
        )))
    }
}

fn copy_here(origin: &Path, replica: &Path) -> Result<PageCopy, SqliteFormatError> {
    let failed = |error: std::io::Error| SqliteFormatError::Io(error.to_string());
    let (from_origin, to_replica) = std::io::pipe().map_err(failed)?;
    let (from_replica, to_origin) = std::io::pipe().map_err(failed)?;
    std::thread::scope(|scope| {
        let serving = scope.spawn(move || {
            serve_page_copy(
                origin,
                BufReader::new(from_replica),
                BufWriter::new(to_replica),
            )
        });
        let taken = take_page_copy(
            replica,
            BufReader::new(from_origin),
            BufWriter::new(to_origin),
        );
        let served = serving
            .join()
            .unwrap_or_else(|_| Err(SqliteFormatError::Io("the copy stopped".to_owned())));
        match (served, taken) {
            (Ok(_), taken) => taken,
            (Err(error), Ok(_)) => Err(error),
            (Err(origin_error), Err(replica_error)) => Err(match origin_error {
                SqliteFormatError::Io(_) => replica_error,
                other => other,
            }),
        }
    })
}

fn failure_of(file: &str, error: &SqliteFormatError) -> Failure {
    let exit = match error {
        SqliteFormatError::Damaged(_) => Exit::Damaged,
        SqliteFormatError::Busy => Exit::Busy,
        _ => Exit::DatabaseError,
    };
    Failure::database(format!("{file}: {error}"), exit)
}

impl Session<'_> {
    pub(super) fn sqlite_command(&mut self) -> Result<Exit, Failure> {
        let Some((verb, other)) = self.request.sqlite.clone() else {
            return Err(Failure::usage(
                "sqlite needs diff, show, restore or copy",
                Some(CommandName::Sqlite),
            ));
        };
        match verb {
            SqliteVerb::Diff => self.sqlite_diff(&other.unwrap_or_default()),
            SqliteVerb::Show => self.sqlite_show(),
            SqliteVerb::Restore => self.sqlite_restore(other.as_deref()),
            SqliteVerb::Copy => self.sqlite_copy(&other.unwrap_or_default()),
        }
    }

    fn open_to_read(&self, path: &Path) -> Result<Database, Failure> {
        let file = path.display().to_string();
        Database::open_with(path, Options::new().read_only(true))
            .map_err(|error| super::open_failure(&file, &file, &error, super::Access::ReadOnly))
    }

    fn sqlite_diff(&mut self, other: &Path) -> Result<Exit, Failure> {
        let before = self.open_to_read(&self.request.file)?;
        let after = self.open_to_read(other)?;
        let options = DifferenceOptions {
            table: self.request.csv.table.clone(),
            summary: self.request.sqlite_summary,
        };
        let (old_store, new_store) = (before.sql_store(), after.sql_store());
        let script = difference_script(
            &mut old_store.session(Dialect::Sqlite),
            &mut new_store.session(Dialect::Sqlite),
            &options,
        )
        .map_err(|error: SqlError| {
            Failure::coded("sql_error", error.message().to_owned(), Exit::DatabaseError)
        })?;
        if self.format == Format::Json {
            self.out.text(&format!(
                "{{\"file\":{},\"other\":{},\"same\":{},\"script\":{}}}\n",
                json_string(&self.file_display),
                json_string(&other.display().to_string()),
                script.is_empty(),
                json_string(&script)
            ));
        } else {
            self.out.text(&script);
        }
        Ok(Exit::Done)
    }

    fn sqlite_show(&mut self) -> Result<Exit, Failure> {
        let report = SpaceReport::read(&self.request.file)
            .map_err(|error| failure_of(&self.file, &error))?;
        let text = if self.format == Format::Json {
            report.json()
        } else {
            report.text()
        };
        self.out.text(&text);
        Ok(Exit::Done)
    }

    fn sqlite_restore(&mut self, new_file: Option<&Path>) -> Result<Exit, Failure> {
        let bytes = std::fs::read(&self.request.file).map_err(|error| {
            Failure::database(
                format!("cannot read {}: {error}", self.file),
                Exit::DatabaseError,
            )
        })?;
        let recovered = recovered_script(&bytes).map_err(|error| failure_of(&self.file, &error))?;
        let Some(path) = new_file else {
            self.out.text(&recovered.script);
            return Ok(Exit::Done);
        };
        let shown = path.display().to_string();
        if std::fs::symlink_metadata(path).is_ok() {
            return Err(Failure::coded(
                "already_exists",
                format!("{shown} already exists; the recovered database goes into a new file"),
                Exit::DatabaseError,
            ));
        }
        let db = Database::open_with(path, Options::new().sqlite_file(true)).map_err(|error| {
            super::open_failure(
                &shown,
                &shown,
                &error,
                super::Access::Write { create: true },
            )
        })?;
        db.sql_store()
            .session(Dialect::Sqlite)
            .execute(&recovered.script, &mut |_| {})
            .map_err(|error| {
                Failure::coded(
                    "sql_error",
                    format!(
                        "cannot write {shown}: {}; without a second file the statements are printed",
                        error.message()
                    ),
                    Exit::DatabaseError,
                )
            })?;
        db.close()
            .map_err(|error| Failure::database(error.to_string(), Exit::for_error(error.kind())))?;
        let text = if self.format == Format::Json {
            format!(
                "{{\"ok\":true,\"file\":{},\"copy\":{},\"tables\":{},\"rows\":{},\"lost_rows\":{}}}\n",
                json_string(&self.file_display),
                json_string(&shown),
                recovered.tables,
                recovered.rows,
                recovered.lost_rows
            )
        } else {
            format!(
                "{shown}: {} tables with {} rows, and {} rows in lost_and_found\n",
                recovered.tables, recovered.rows, recovered.lost_rows
            )
        };
        self.out.text(&text);
        Ok(Exit::Done)
    }

    fn sqlite_copy(&mut self, replica: &Path) -> Result<Exit, Failure> {
        let usage = |message: String| Failure::usage(message, Some(CommandName::Sqlite));
        let end = |path: &Path| CopyEnd::parse(&path.to_string_lossy()).map_err(usage);
        let origin = end(&self.request.file)?;
        let replica = end(replica)?;
        let quiet = origin == CopyEnd::Stream || replica == CopyEnd::Stream;
        let copied = match (&origin, &replica) {
            (CopyEnd::Local(origin), CopyEnd::Stream) => {
                let input = BufReader::new(&mut *self.stdin);
                serve_page_copy(origin, input, BufWriter::new(self.out.sink()?))
            }
            (CopyEnd::Stream, CopyEnd::Local(replica)) => {
                let input = BufReader::new(&mut *self.stdin);
                take_page_copy(replica, input, BufWriter::new(self.out.sink()?))
            }
            (CopyEnd::Local(origin), CopyEnd::Local(replica)) => copy_here(origin, replica),
            (CopyEnd::Local(origin), CopyEnd::Remote { host, path }) => with_remote(
                remote_command(host, &[STANDARD_STREAM, path]),
                host,
                |input, out| serve_page_copy(origin, input, out),
            ),
            (CopyEnd::Remote { host, path }, CopyEnd::Local(replica)) => with_remote(
                remote_command(host, &[path, STANDARD_STREAM]),
                host,
                |input, out| take_page_copy(replica, input, out),
            ),
            _ => {
                return Err(usage(
                    "one side of the copy is a file on this machine".to_owned(),
                ));
            }
        };
        let copied = copied.map_err(|error| failure_of(&self.file, &error))?;
        if !quiet {
            let text = if self.format == Format::Json {
                format!(
                    "{{\"ok\":true,\"file\":{},\"pages\":{},\"sent\":{}}}\n",
                    json_string(&self.file_display),
                    copied.pages,
                    copied.sent
                )
            } else {
                format!("{} of {} pages sent\n", copied.sent, copied.pages)
            };
            self.out.text(&text);
        }
        Ok(Exit::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CopyEnd, DifferenceOptions, difference_script, for_a_shell, recovered_script, sqlite_name,
    };
    use eggdb::Database;
    use eggdb_sql::{Dialect, QueryResult};
    use std::path::PathBuf;

    fn database(sql: &str) -> Database {
        let db = Database::in_memory().unwrap();
        run(&db, sql);
        db
    }

    fn run(db: &Database, sql: &str) -> Vec<String> {
        let mut rows = Vec::new();
        db.sql_store()
            .session(Dialect::Sqlite)
            .execute(sql, &mut |result: QueryResult| {
                rows.extend(result.rows.iter().map(|row| {
                    row.iter()
                        .map(|value| {
                            Dialect::Sqlite
                                .value_text(value)
                                .unwrap_or("NULL".to_owned())
                        })
                        .collect::<Vec<_>>()
                        .join("|")
                }));
            })
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        rows
    }

    fn difference(before: &Database, after: &Database, options: &DifferenceOptions) -> String {
        let (old, new) = (before.sql_store(), after.sql_store());
        difference_script(
            &mut old.session(Dialect::Sqlite),
            &mut new.session(Dialect::Sqlite),
            options,
        )
        .unwrap()
    }

    const BEFORE: &str = "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);
        INSERT INTO people VALUES (1, 'Ada'), (2, 'Grace'), (3, 'Edsger');
        CREATE TABLE gone(a); INSERT INTO gone VALUES (1);
        CREATE INDEX by_name ON people(name);";
    const AFTER: &str = "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT, born INTEGER);
        INSERT INTO people VALUES (1, 'Ada', 1815), (2, 'Grace', NULL), (4, 'Alan', 1912);
        CREATE TABLE fresh(a, b); INSERT INTO fresh VALUES ('x', 2.5);
        CREATE INDEX by_born ON people(born);";

    #[test]
    fn the_difference_turns_the_first_database_into_the_second() {
        let (before, after) = (database(BEFORE), database(AFTER));
        let script = difference(&before, &after, &DifferenceOptions::default());
        assert!(
            script.contains("ALTER TABLE people ADD COLUMN born INTEGER;\n"),
            "{script}"
        );
        assert!(
            script.contains("UPDATE people SET born=1815 WHERE id=1;\n"),
            "{script}"
        );
        assert!(
            script.contains("DELETE FROM people WHERE id=3;\n"),
            "{script}"
        );
        assert!(script.contains("DROP INDEX by_name;\n"), "{script}");
        run(&before, &script);
        for query in [
            "SELECT * FROM people ORDER BY id",
            "SELECT * FROM fresh",
            "SELECT name FROM sqlite_schema ORDER BY name",
        ] {
            assert_eq!(run(&before, query), run(&after, query), "{query}");
        }
        assert_eq!(
            difference(&before, &after, &DifferenceOptions::default()),
            ""
        );
    }

    #[test]
    fn the_summary_counts_the_rows_of_each_table() {
        let options = DifferenceOptions {
            table: Some("people".to_owned()),
            summary: true,
        };
        assert_eq!(
            difference(&database(BEFORE), &database(AFTER), &options),
            "people: 1 changes, 1 inserts, 1 deletes, 1 unchanged\n"
        );
    }

    #[test]
    fn a_file_without_its_header_and_schema_page_still_gives_its_rows() {
        let db = database(
            "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT);
            INSERT INTO people VALUES (7, 'Ada'), (9, 'Grace');",
        );
        let image = db.sqlite_image().unwrap();
        let whole = recovered_script(&image).unwrap();
        assert_eq!((whole.tables, whole.rows, whole.lost_rows), (1, 2, 0));
        let copy = database(&whole.script);
        assert_eq!(run(&copy, "SELECT * FROM people"), vec!["7|Ada", "9|Grace"]);

        let mut damaged = image;
        damaged[..4096].fill(0);
        let lost = recovered_script(&damaged).unwrap();
        assert_eq!((lost.tables, lost.rows, lost.lost_rows), (0, 0, 2));
        let copy = database(&lost.script);
        assert_eq!(
            run(&copy, "SELECT nfield, id, c1 FROM lost_and_found"),
            vec!["2|7|Ada", "2|9|Grace"]
        );
    }

    #[test]
    fn names_are_quoted_when_they_must_be() {
        assert_eq!(sqlite_name("People"), "People");
        assert_eq!(sqlite_name("order"), "\"order\"");
        assert_eq!(sqlite_name("a\"b"), "\"a\"\"b\"");
        assert_eq!(for_a_shell("it's"), "'it'\\''s'");
    }

    #[test]
    fn a_side_of_a_copy_is_a_path_a_stream_or_a_host_with_a_path() {
        assert_eq!(CopyEnd::parse("-"), Ok(CopyEnd::Stream));
        assert_eq!(
            CopyEnd::parse("C:\\data\\a.db"),
            Ok(CopyEnd::Local(PathBuf::from("C:\\data\\a.db")))
        );
        assert_eq!(
            CopyEnd::parse("./a:b"),
            Ok(CopyEnd::Local(PathBuf::from("./a:b")))
        );
        assert_eq!(
            CopyEnd::parse("ada@host:/data/a.db"),
            Ok(CopyEnd::Remote {
                host: "ada@host".to_owned(),
                path: "/data/a.db".to_owned()
            })
        );
        assert!(CopyEnd::parse("-oProxyCommand=x:/a").is_err());
    }
}
