//! SQLite's `PRAGMA` statements, from SQLite's documentation of them: the ones that list the
//! schema, which are also table-valued functions (`pragma_table_info('t')`), and the switches a
//! connection keeps.

use crate::ast::ReferentialAction;
use crate::encoding::TableDefinition;
use crate::error::SqlResult;
use crate::execute::TableCache;
use crate::session::{DescribedKey, DescribedTable, OutputColumn, described_schema};
use crate::store::KeyValueRead;
use crate::types::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

/// The columns of the pragmas that answer rows, as the table-valued functions show them.
pub(crate) const DECLARATIONS: &str = "\
pragma_table_info(arg text?, schema text?) set record(cid int8, name text, type text, notnull int8, dflt_value text, pk int8)
pragma_table_xinfo(arg text?, schema text?) set record(cid int8, name text, type text, notnull int8, dflt_value text, pk int8, hidden int8)
pragma_table_list(arg text?, schema text?) set record(schema text, name text, type text, ncol int8, wr int8, strict int8)
pragma_index_list(arg text?, schema text?) set record(seq int8, name text, unique int8, origin text, partial int8)
pragma_index_info(arg text?, schema text?) set record(seqno int8, cid int8, name text)
pragma_index_xinfo(arg text?, schema text?) set record(seqno int8, cid int8, name text, desc int8, coll text, key int8)
pragma_foreign_key_list(arg text?, schema text?) set record(id int8, seq int8, table text, from text, to text, on_update text, on_delete text, match text)
pragma_foreign_key_check(arg text?, schema text?) set record(table text, rowid int8, parent text, fkid int8)
pragma_collation_list(arg text?, schema text?) set record(seq int8, name text)
pragma_function_list(arg text?, schema text?) set record(name text, builtin int8, type text, enc text, narg int8, flags int8)
pragma_module_list(arg text?, schema text?) set record(name text)
pragma_pragma_list(arg text?, schema text?) set record(name text)
pragma_compile_options(arg text?, schema text?) set record(compile_options text)
pragma_database_list(arg text?, schema text?) set record(seq int8, name text, file text)
pragma_integrity_check(arg text?, schema text?) set record(integrity_check text)
pragma_quick_check(arg text?, schema text?) set record(quick_check text)
pragma_user_version(arg text?, schema text?) set record(user_version int8)
pragma_application_id(arg text?, schema text?) set record(application_id int8)
pragma_schema_version(arg text?, schema text?) set record(schema_version int8)
pragma_data_version(arg text?, schema text?) set record(data_version int8)
pragma_page_count(arg text?, schema text?) set record(page_count int8)
pragma_page_size(arg text?, schema text?) set record(page_size int8)
pragma_freelist_count(arg text?, schema text?) set record(freelist_count int8)
pragma_max_page_count(arg text?, schema text?) set record(max_page_count int8)
pragma_encoding(arg text?, schema text?) set record(encoding text)
pragma_journal_mode(arg text?, schema text?) set record(journal_mode text)
pragma_foreign_keys(arg text?, schema text?) set record(foreign_keys int8)
pragma_auto_vacuum(arg text?, schema text?) set record(auto_vacuum int8)
pragma_synchronous(arg text?, schema text?) set record(synchronous int8)
pragma_cache_size(arg text?, schema text?) set record(cache_size int8)
sqlite_schema() set record(type text, name text, tbl_name text, rootpage int8, sql text)
sqlite_master() set record(type text, name text, tbl_name text, rootpage int8, sql text)
sqlite_temp_schema() set record(type text, name text, tbl_name text, rootpage int8, sql text)
sqlite_temp_master() set record(type text, name text, tbl_name text, rootpage int8, sql text)
sqlite_sequence() set record(name text, seq int8)
";

/// SQLite's own tables, read as functions without arguments.
const CATALOG_TABLES: [&str; 5] = [
    "sqlite_schema",
    "sqlite_master",
    "sqlite_temp_schema",
    "sqlite_temp_master",
    "sqlite_sequence",
];

pub(crate) fn is_catalog_table(name: &str) -> bool {
    CATALOG_TABLES.contains(&name)
}

/// The rows of `sqlite_schema`: each table with its indexes, then the views and triggers.
fn listed_objects(described: &crate::session::DescribedSchema) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let mut root = 1;
    let mut row = |kind: &str, name: &str, table: &str, has_root: bool, sql: Option<&String>| {
        root += i64::from(has_root);
        rows.push(vec![
            text(kind),
            text(name),
            text(table),
            Value::BigInt(if has_root { root } else { 0 }),
            sql.map_or(Value::Null, |sql| text(sql.clone())),
        ]);
    };
    for table in &described.tables {
        row("table", &table.name, &table.name, true, Some(&table.sql));
        for index in &table.indexes {
            row("index", &index.name, &table.name, true, index.sql.as_ref());
        }
    }
    if described.tables.iter().any(|table| table.autoincrement) {
        let name = crate::session::SEQUENCE_TABLE;
        let sql = crate::session::SEQUENCE_TABLE_SQL.to_owned();
        row("table", name, name, true, Some(&sql));
    }
    for entry in &described.others {
        row(
            &entry.kind,
            &entry.name,
            &entry.table,
            false,
            entry.sql.as_ref(),
        );
    }
    rows
}

fn catalog_rows(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Vec<Vec<Value>>> {
    let mut cache = TableCache::default();
    if name.starts_with("sqlite_temp") {
        let described = crate::session::described_temporary(reader, &mut cache)?;
        return Ok(listed_objects(&described));
    }
    let described = described_schema(reader, &mut cache)?;
    if name != "sqlite_sequence" {
        return Ok(listed_objects(&described));
    }
    let mut rows = Vec::new();
    for table in described.tables.iter().filter(|table| table.autoincrement) {
        if let Some(largest) = crate::sqlite_values::largest_rowid(reader, &table.definition)? {
            rows.push(vec![text(table.name.clone()), Value::BigInt(largest)]);
        }
    }
    Ok(rows)
}

/// The pragmas whose rows come from the schema alone, so their argument may be a column of
/// another table in the same `FROM`.
const FROM_THE_SCHEMA: [&str; 12] = [
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "collation_list",
    "module_list",
    "pragma_list",
    "compile_options",
    "user_version",
];

const MODULES: [&str; 14] = [
    "fts3",
    "fts3tokenize",
    "fts4",
    "fts4aux",
    "sqlite_dbpage",
    "sqlite_stmt",
    "fts5",
    "fts5vocab",
    "rtree",
    "rtree_i32",
    "geopoly",
    "dbstat",
    "csv",
    "generate_series",
];

pub(crate) const COMPILE_OPTIONS: [&str; 14] = [
    "ENABLE_COLUMN_METADATA",
    "ENABLE_DBPAGE_VTAB",
    "ENABLE_DBSTAT_VTAB",
    "ENABLE_FTS3",
    "ENABLE_FTS4",
    "ENABLE_FTS5",
    "ENABLE_GEOPOLY",
    "ENABLE_MATH_FUNCTIONS",
    "ENABLE_PREUPDATE_HOOK",
    "ENABLE_RTREE",
    "ENABLE_SESSION",
    "ENABLE_STMTVTAB",
    "ENABLE_UNLOCK_NOTIFY",
    "THREADSAFE=1",
];

/// How a switch reads its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchKind {
    /// On or off.
    Flag,
    /// A whole number.
    Number,
    /// A whole number, answered back when it is changed.
    AnsweredNumber,
}

/// The switches a connection keeps, with SQLite's defaults.
pub(crate) const SWITCHES: [(&str, i64, SwitchKind); 36] = [
    ("analysis_limit", 0, SwitchKind::AnsweredNumber),
    ("automatic_index", 1, SwitchKind::Flag),
    ("busy_timeout", 0, SwitchKind::AnsweredNumber),
    ("cache_size", -2000, SwitchKind::Number),
    ("cache_spill", 483, SwitchKind::Number),
    ("case_sensitive_like", 0, SwitchKind::Flag),
    ("cell_size_check", 0, SwitchKind::Flag),
    ("checkpoint_fullfsync", 0, SwitchKind::Flag),
    ("count_changes", 0, SwitchKind::Flag),
    ("default_cache_size", -2000, SwitchKind::Number),
    ("defer_foreign_keys", 0, SwitchKind::Flag),
    ("empty_result_callbacks", 0, SwitchKind::Flag),
    ("full_column_names", 0, SwitchKind::Flag),
    ("fullfsync", 0, SwitchKind::Flag),
    ("hard_heap_limit", 0, SwitchKind::AnsweredNumber),
    ("ignore_check_constraints", 0, SwitchKind::Flag),
    ("journal_size_limit", -1, SwitchKind::AnsweredNumber),
    ("legacy_alter_table", 0, SwitchKind::Flag),
    ("legacy_file_format", 0, SwitchKind::Flag),
    ("max_page_count", 4_294_967_294, SwitchKind::AnsweredNumber),
    ("mmap_size", 0, SwitchKind::AnsweredNumber),
    ("parser_trace", 0, SwitchKind::Flag),
    ("query_only", 0, SwitchKind::Flag),
    ("read_uncommitted", 0, SwitchKind::Flag),
    ("recursive_triggers", 0, SwitchKind::Flag),
    ("reverse_unordered_selects", 0, SwitchKind::Flag),
    ("secure_delete", 0, SwitchKind::AnsweredNumber),
    ("short_column_names", 1, SwitchKind::Flag),
    ("soft_heap_limit", 0, SwitchKind::AnsweredNumber),
    ("temp_store", 0, SwitchKind::Number),
    ("threads", 0, SwitchKind::AnsweredNumber),
    ("trusted_schema", 1, SwitchKind::Flag),
    ("vdbe_debug", 0, SwitchKind::Flag),
    ("vdbe_trace", 0, SwitchKind::Flag),
    ("wal_autocheckpoint", 1000, SwitchKind::AnsweredNumber),
    ("writable_schema", 0, SwitchKind::Flag),
];

const OTHER_PRAGMAS: [&str; 24] = [
    "application_id",
    "auto_vacuum",
    "data_version",
    "database_list",
    "encoding",
    "foreign_key_check",
    "foreign_keys",
    "freelist_count",
    "function_list",
    "incremental_vacuum",
    "integrity_check",
    "journal_mode",
    "locking_mode",
    "optimize",
    "page_count",
    "page_size",
    "quick_check",
    "schema_version",
    "shrink_memory",
    "synchronous",
    "temp_store_directory",
    "data_store_directory",
    "user_version",
    "wal_checkpoint",
];

/// Reads a pragma's on or off.
pub(crate) fn flag(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => Some(true),
        "off" | "false" | "no" => Some(false),
        number => number.parse::<i64>().ok().map(|number| number != 0),
    }
}

/// The value `written` gives the switch `name`; `None` when it does not read as one.
pub(crate) fn switch_value(name: &str, written: &str) -> Option<i64> {
    let (_, _, kind) = SWITCHES.iter().find(|(known, _, _)| *known == name)?;
    match (name, written.to_ascii_lowercase().as_str()) {
        ("temp_store", "default") => Some(0),
        ("temp_store", "file") => Some(1),
        ("temp_store", "memory") => Some(2),
        ("secure_delete", "fast") => Some(2),
        ("cache_spill" | "secure_delete", _) if flag(written).is_some() => written
            .parse()
            .ok()
            .or_else(|| flag(written).map(i64::from)),
        _ if *kind == SwitchKind::Flag => flag(written).map(i64::from),
        _ => written.parse().ok(),
    }
}

/// The switches the running statement goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ActiveSwitches {
    pub(crate) recursive_triggers: bool,
    pub(crate) case_sensitive_like: bool,
    pub(crate) ignore_checks: bool,
    pub(crate) defer_foreign_keys: bool,
}

thread_local! {
    static ACTIVE: Cell<ActiveSwitches> = Cell::new(ActiveSwitches::default());
    static LOADED: RefCell<HashMap<String, Vec<Vec<Value>>>> = RefCell::new(HashMap::new());
}

pub(crate) fn enter(switches: ActiveSwitches) {
    ACTIVE.with(|active| active.set(switches));
}

/// The switches in force; SQLite's defaults in another dialect.
pub(crate) fn active() -> ActiveSwitches {
    if crate::constraints::current_dialect() == crate::Dialect::Sqlite {
        ACTIVE.with(Cell::get)
    } else {
        ActiveSwitches::default()
    }
}

/// Every pragma's name, in alphabetical order.
fn pragma_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = SWITCHES
        .iter()
        .map(|(name, _, _)| *name)
        .chain(FROM_THE_SCHEMA)
        .chain(OTHER_PRAGMAS)
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The columns the pragma `name` answers with; `None` for one that answers no rows.
pub(crate) fn columns(name: &str) -> Option<Vec<OutputColumn>> {
    let declared = crate::server_functions::sqlite_columns(&format!("pragma_{name}"))?;
    Some(
        declared
            .iter()
            .map(|(column, sql_type)| OutputColumn {
                name: (*column).to_owned(),
                sql_type: Some(*sql_type),
            })
            .collect(),
    )
}

/// Whether the pragma `name` reads the schema alone.
pub(crate) fn reads_the_schema(name: &str) -> bool {
    FROM_THE_SCHEMA.contains(&name)
}

fn text(value: impl Into<String>) -> Value {
    Value::Text(value.into())
}

fn number(value: usize) -> Value {
    Value::BigInt(value as i64)
}

fn declared_name(table: &DescribedTable, declared: &[(String, String)], column: usize) -> String {
    let name = &table.definition.columns[column].name;
    declared
        .iter()
        .find(|(written, _)| written.eq_ignore_ascii_case(name))
        .map_or_else(|| name.clone(), |(written, _)| written.clone())
}

fn column_rows(table: &DescribedTable, extended: bool) -> Vec<Vec<Value>> {
    let definition: &TableDefinition = &table.definition;
    let declared = crate::sqlite_schema_text::declared_column_types(&table.sql);
    let mut rows = Vec::new();
    for (at, column) in definition.columns.iter().enumerate() {
        let generation = definition.generation_of(at);
        if generation.is_some() && !extended {
            continue;
        }
        let written = declared
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&column.name));
        let type_text = written.map_or_else(
            || crate::session::sqlite_type_name(column.sql_type).to_owned(),
            |(_, text)| text.clone(),
        );
        let key = definition
            .primary_key
            .iter()
            .position(|key| *key == at)
            .map_or(0, |key| key + 1);
        let not_null = column.not_null && (key == 0 || table.without_rowid);
        let mut row = vec![
            number(rows.len()),
            text(declared_name(table, &declared, at)),
            text(type_text),
            Value::BigInt(i64::from(not_null)),
            column.default.clone().map_or(Value::Null, Value::Text),
            number(key),
        ];
        if extended {
            row.push(Value::BigInt(match generation {
                Some(generation) if generation.stored => 3,
                Some(_) => 2,
                None => 0,
            }));
        }
        rows.push(row);
    }
    rows
}

fn virtual_table_rows(
    reader: &dyn KeyValueRead,
    name: &str,
    extended: bool,
) -> SqlResult<Vec<Vec<Value>>> {
    let Some(table) = crate::native_tables::opened(Some(reader), &name.to_lowercase())? else {
        return Ok(Vec::new());
    };
    Ok(table
        .columns()
        .into_iter()
        .filter(|column| extended || !column.hidden)
        .enumerate()
        .map(|(at, column)| {
            let mut row = vec![
                number(at),
                text(column.name),
                text(column.declared_type),
                Value::BigInt(0),
                Value::Null,
                Value::BigInt(0),
            ];
            if extended {
                row.push(Value::BigInt(i64::from(column.hidden)));
            }
            row
        })
        .collect())
}

fn view_rows(reader: &dyn KeyValueRead, name: &str, extended: bool) -> SqlResult<Vec<Vec<Value>>> {
    let views = crate::schema::read_views(reader)?;
    let Some(view) = views
        .into_iter()
        .find(|view| view.name.eq_ignore_ascii_case(name))
    else {
        return virtual_table_rows(reader, name, extended);
    };
    Ok(view
        .columns
        .into_iter()
        .enumerate()
        .map(|(at, column)| {
            let type_text = column.sql_type.map_or("", crate::session::sqlite_type_name);
            let mut row = vec![
                number(at),
                text(column.name),
                text(type_text),
                Value::BigInt(0),
                Value::Null,
                Value::BigInt(0),
            ];
            if extended {
                row.push(Value::BigInt(0));
            }
            row
        })
        .collect())
}

fn table_type(table: &DescribedTable, virtual_tables: &[(String, String)]) -> &'static str {
    let is_shadow = virtual_tables.iter().any(|(owner, _)| {
        table
            .name
            .to_lowercase()
            .strip_prefix(owner.as_str())
            .is_some_and(|rest| rest.starts_with('_'))
    });
    if is_shadow { "shadow" } else { "table" }
}

fn is_strict(sql: &str) -> bool {
    sql.rfind(')').is_some_and(|end| {
        sql[end..]
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| word.eq_ignore_ascii_case("strict"))
    })
}

fn collation_name(table: &DescribedTable, key: &DescribedKey, position: usize) -> &'static str {
    let own = match table.orders(key).get(position).map(|order| order.collation) {
        Some(eggdb_sqlite_format::KeyCollation::Own(own)) => Some(own.number),
        _ => None,
    };
    if let Some(number) = own {
        return crate::native_functions::collation_name(number);
    }
    match table.orders(key).get(position).map(|order| order.collation) {
        Some(eggdb_sqlite_format::KeyCollation::NoCase) => "NOCASE",
        Some(eggdb_sqlite_format::KeyCollation::Rtrim) => "RTRIM",
        _ => "BINARY",
    }
}

/// The key columns of an index: each one's place in the table, `-2` for an expression.
fn index_columns(table: &DescribedTable, key: &DescribedKey) -> Vec<i64> {
    match key {
        DescribedKey::PrimaryKey => table
            .definition
            .primary_key
            .iter()
            .map(|column| *column as i64)
            .collect(),
        DescribedKey::Index(at) => match table.definition.indexes.get(*at) {
            Some(index) => index
                .columns
                .iter()
                .enumerate()
                .map(|(position, column)| {
                    if index.expression_at(position).is_some() {
                        -2
                    } else {
                        *column as i64
                    }
                })
                .collect(),
            None => Vec::new(),
        },
    }
}

fn index_rows(table: &DescribedTable, name: &str, extended: bool) -> Option<Vec<Vec<Value>>> {
    let index = table
        .indexes
        .iter()
        .find(|index| index.name.eq_ignore_ascii_case(name))?;
    let declared = crate::sqlite_schema_text::declared_column_types(&table.sql);
    let orders = table.orders(&index.key);
    let own = index_columns(table, &index.key);
    let mut columns: Vec<(i64, bool)> = own.iter().map(|column| (*column, true)).collect();
    if extended {
        if table.without_rowid {
            let key = table
                .definition
                .primary_key
                .iter()
                .map(|column| *column as i64);
            columns.extend(
                key.filter(|column| !own.contains(column))
                    .map(|column| (column, false)),
            );
        } else {
            columns.push((-1, false));
        }
    }
    Some(
        columns
            .into_iter()
            .enumerate()
            .map(|(position, (column, is_key))| {
                let shown = usize::try_from(column).ok().map_or(Value::Null, |column| {
                    text(declared_name(table, &declared, column))
                });
                let mut row = vec![number(position), Value::BigInt(column), shown];
                if extended {
                    let descending = orders.get(position).is_some_and(|order| order.descending);
                    row.push(Value::BigInt(i64::from(descending)));
                    row.push(text(collation_name(table, &index.key, position)));
                    row.push(Value::BigInt(i64::from(is_key)));
                }
                row
            })
            .collect(),
    )
}

fn index_list(table: &DescribedTable) -> Vec<Vec<Value>> {
    let indexes = &table.definition.indexes;
    table
        .indexes
        .iter()
        .rev()
        .enumerate()
        .map(|(seq, index)| {
            let (unique, partial) = match index.key {
                DescribedKey::PrimaryKey => (true, false),
                DescribedKey::Index(at) => indexes.get(at).map_or((false, false), |index| {
                    (index.unique, index.computed.predicate.is_some())
                }),
            };
            let origin = match (&index.key, &index.sql) {
                (DescribedKey::PrimaryKey, _) => "pk",
                (_, None) => "u",
                (_, Some(_)) => "c",
            };
            vec![
                number(seq),
                text(index.name.clone()),
                Value::BigInt(i64::from(unique)),
                text(origin),
                Value::BigInt(i64::from(partial)),
            ]
        })
        .collect()
}

fn action_name(action: ReferentialAction) -> &'static str {
    match action {
        ReferentialAction::NoAction => "NO ACTION",
        ReferentialAction::Restrict => "RESTRICT",
        ReferentialAction::Cascade => "CASCADE",
        ReferentialAction::SetNull => "SET NULL",
        ReferentialAction::SetDefault => "SET DEFAULT",
    }
}

fn foreign_key_list(table: &DescribedTable) -> Vec<Vec<Value>> {
    let declared = crate::sqlite_schema_text::declared_column_types(&table.sql);
    let mut rows = Vec::new();
    for (id, key) in table.definition.foreign_keys.iter().rev().enumerate() {
        for (seq, column) in key.columns.iter().enumerate() {
            rows.push(vec![
                number(id),
                number(seq),
                text(crate::schemas::base_name(&key.parent)),
                text(declared_name(table, &declared, *column)),
                key.parent_columns
                    .get(seq)
                    .cloned()
                    .map_or(Value::Null, Value::Text),
                text(action_name(key.on_update)),
                text(action_name(key.on_delete)),
                text("NONE"),
            ]);
        }
    }
    rows
}

fn table_list(
    reader: &dyn KeyValueRead,
    tables: &[DescribedTable],
    only: Option<&str>,
) -> SqlResult<Vec<Vec<Value>>> {
    let row = |schema: &str, name: &str, kind: &str, columns: usize, wr: bool, strict: bool| {
        vec![
            text(schema),
            text(name),
            text(kind),
            number(columns),
            Value::BigInt(i64::from(wr)),
            Value::BigInt(i64::from(strict)),
        ]
    };
    let virtual_tables = crate::native_tables::every(reader)?;
    let mut rows: Vec<Vec<Value>> = tables
        .iter()
        .map(|table| {
            row(
                "main",
                &table.name,
                table_type(table, &virtual_tables),
                table.definition.columns.len(),
                table.without_rowid,
                is_strict(&table.sql),
            )
        })
        .collect();
    for (name, _) in &virtual_tables {
        let columns = crate::native_tables::opened(Some(reader), name)
            .ok()
            .flatten()
            .map_or(0, |table| table.columns().len());
        rows.push(row("main", name, "virtual", columns, false, false));
    }
    for view in crate::schema::read_views(reader)? {
        rows.push(row(
            "main",
            &view.name,
            "view",
            view.columns.len(),
            false,
            false,
        ));
    }
    rows.push(row("main", "sqlite_schema", "table", 5, false, false));
    rows.push(row("temp", "sqlite_temp_schema", "table", 5, false, false));
    if let Some(only) = only {
        rows.retain(|row| matches!(&row[1], Value::Text(name) if name.eq_ignore_ascii_case(only)));
    }
    Ok(rows)
}

/// The rows of a pragma that reads the schema alone.
pub(crate) fn schema_rows(
    reader: &dyn KeyValueRead,
    name: &str,
    argument: Option<&str>,
) -> SqlResult<Vec<Vec<Value>>> {
    let named = |names: &[&str]| {
        names
            .iter()
            .map(|name| vec![text(*name)])
            .collect::<Vec<_>>()
    };
    match name {
        "module_list" => return Ok(named(&MODULES)),
        "compile_options" => return Ok(named(&COMPILE_OPTIONS)),
        "pragma_list" => return Ok(named(&pragma_names())),
        "collation_list" => {
            let own = crate::native_functions::collation_names();
            let names = own
                .iter()
                .map(String::as_str)
                .chain(["RTRIM", "NOCASE", "BINARY"]);
            return Ok(names
                .enumerate()
                .map(|(seq, name)| vec![number(seq), text(name)])
                .collect());
        }
        "user_version" => {
            let version = crate::sqlite_values::header_values(reader)?.user_version;
            return Ok(vec![vec![Value::BigInt(i64::from(version))]]);
        }
        _ => {}
    }
    let described = described_schema(reader, &mut TableCache::default())?;
    if name == "table_list" {
        return table_list(reader, &described.tables, argument);
    }
    let Some(argument) = argument else {
        return Ok(Vec::new());
    };
    if matches!(name, "index_info" | "index_xinfo") {
        return Ok(described
            .tables
            .iter()
            .find_map(|table| index_rows(table, argument, name == "index_xinfo"))
            .unwrap_or_default());
    }
    let table = described
        .tables
        .iter()
        .find(|table| table.name.eq_ignore_ascii_case(argument));
    Ok(match (name, table) {
        ("table_info" | "table_xinfo", Some(table)) => column_rows(table, name == "table_xinfo"),
        ("table_info" | "table_xinfo", None) => view_rows(reader, argument, name == "table_xinfo")?,
        ("index_list", Some(table)) => index_list(table),
        ("foreign_key_list", Some(table)) => foreign_key_list(table),
        _ => Vec::new(),
    })
}

/// Keeps the rows of `pragma_name()` that the session made before the statement.
pub(crate) fn keep(function: String, rows: Vec<Vec<Value>>) {
    LOADED.with(|loaded| loaded.borrow_mut().insert(function, rows));
}

pub(crate) fn forget_kept() {
    LOADED.with(|loaded| loaded.borrow_mut().clear());
}

/// Makes the rows a call of `function` answers, when they come from the schema.
pub(crate) fn load(function: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<()> {
    if is_catalog_table(function) {
        keep(function.to_owned(), catalog_rows(reader, function)?);
        return Ok(());
    }
    let Some(name) = function
        .strip_prefix("pragma_")
        .filter(|name| reads_the_schema(name))
    else {
        return Ok(());
    };
    let argument = values.first().and_then(Value::to_text);
    keep(
        function.to_owned(),
        schema_rows(reader, name, argument.as_deref())?,
    );
    Ok(())
}

/// The rows [`load`] made, or the session before the statement.
pub(crate) fn loaded_rows(function: &str) -> Vec<Vec<Value>> {
    LOADED
        .with(|loaded| loaded.borrow().get(function).cloned())
        .unwrap_or_default()
}

/// The names of the pragmas a statement calls as tables whose rows only the session can make.
pub(crate) fn session_pragmas_in(text: &str) -> Vec<String> {
    let lowered = text.to_ascii_lowercase();
    let mut found: Vec<String> = lowered
        .match_indices("pragma_")
        .filter_map(|(at, _)| {
            let word: String = lowered[at..]
                .chars()
                .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
                .collect();
            let name = word.strip_prefix("pragma_")?;
            (!reads_the_schema(name) && columns(name).is_some()).then(|| name.to_owned())
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_read_the_words_sqlite_takes() {
        assert_eq!(switch_value("query_only", "on"), Some(1));
        assert_eq!(switch_value("query_only", "7"), Some(1));
        assert_eq!(switch_value("temp_store", "MEMORY"), Some(2));
        assert_eq!(switch_value("secure_delete", "fast"), Some(2));
        assert_eq!(switch_value("cache_size", "-4000"), Some(-4000));
        assert_eq!(switch_value("cache_size", "many"), None);
        assert_eq!(switch_value("missing", "1"), None);
    }

    #[test]
    fn a_statement_names_the_pragmas_the_session_must_answer() {
        let found = session_pragmas_in(
            "SELECT * FROM PRAGMA_page_count(), pragma_table_info('t'), pragma_page_count, pragma_nothing",
        );
        assert_eq!(found, ["page_count"]);
    }

    #[test]
    fn strict_is_read_after_the_last_parenthesis() {
        assert!(is_strict("CREATE TABLE t (a INT) STRICT, WITHOUT ROWID"));
        assert!(!is_strict("CREATE TABLE strict (a INT)"));
    }
}
