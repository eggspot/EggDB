//! pageinspect's functions over EggDB's own pages (#360): `get_raw_page`, `page_header`,
//! `bt_metap`, `bt_page_stats` and `bt_page_items`, and amcheck's `verify_heapam`, which reads
//! every row of a table and reports the ones that do not decode, break NOT NULL or lie under a
//! key that is not theirs. EggDB keeps all its tables in one B-tree, so a block number is a page
//! number of the whole database file, whatever relation the call names.

use crate::encoding::{TableDefinition, decode_row, prefix_end, rows_prefix};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::settings::Settings;
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{SqlType, Value};
use eggdb_storage::{PageInspection, PageItemContent, TreePageInspection};

pub(crate) struct InspectedRows {
    pub(crate) columns: &'static [(&'static str, SqlType)],
    pub(crate) rows: Vec<Vec<Value>>,
}

const PAGE_HEADER: &[(&str, SqlType)] = &[
    ("lsn", SqlType::Text),
    ("checksum", SqlType::Integer),
    ("flags", SqlType::Integer),
    ("lower", SqlType::Integer),
    ("upper", SqlType::Integer),
    ("special", SqlType::Integer),
    ("pagesize", SqlType::Integer),
    ("version", SqlType::Integer),
    ("prune_xid", SqlType::Text),
];

const TREE_META: &[(&str, SqlType)] = &[
    ("magic", SqlType::Integer),
    ("version", SqlType::Integer),
    ("root", SqlType::BigInt),
    ("level", SqlType::BigInt),
    ("fastroot", SqlType::BigInt),
    ("fastlevel", SqlType::BigInt),
    ("last_cleanup_num_delpages", SqlType::BigInt),
    ("last_cleanup_num_tuples", SqlType::Double),
    ("allequalimage", SqlType::Boolean),
];

const TREE_PAGE_STATS: &[(&str, SqlType)] = &[
    ("blkno", SqlType::BigInt),
    ("type", SqlType::Text),
    ("live_items", SqlType::Integer),
    ("dead_items", SqlType::Integer),
    ("avg_item_size", SqlType::Integer),
    ("page_size", SqlType::Integer),
    ("free_size", SqlType::Integer),
    ("btpo_prev", SqlType::BigInt),
    ("btpo_next", SqlType::BigInt),
    ("btpo_level", SqlType::BigInt),
    ("btpo_flags", SqlType::Integer),
];

const TREE_PAGE_ITEMS: &[(&str, SqlType)] = &[
    ("itemoffset", SqlType::SmallInt),
    ("ctid", SqlType::Text),
    ("itemlen", SqlType::SmallInt),
    ("nulls", SqlType::Boolean),
    ("vars", SqlType::Boolean),
    ("data", SqlType::Text),
    ("dead", SqlType::Boolean),
    ("htid", SqlType::Text),
    ("tids", SqlType::Text),
];

const DAMAGED_ROWS: &[(&str, SqlType)] = &[
    ("blkno", SqlType::BigInt),
    ("offnum", SqlType::Integer),
    ("attnum", SqlType::Integer),
    ("msg", SqlType::Text),
];

const TREE_MAGIC: i32 = 0x0005_3162;
const TREE_VERSION: i32 = 4;
const LEAF_FLAG: i32 = 1;
const ROOT_FLAG: i32 = 2;

fn base(name: &str) -> &str {
    name.strip_prefix("pg_catalog.")
        .or_else(|| name.strip_prefix("public."))
        .unwrap_or(name)
}

pub(crate) fn is_table_function(name: &str) -> bool {
    matches!(
        base(name),
        "page_header" | "bt_metap" | "bt_page_stats" | "bt_page_items" | "verify_heapam"
    )
}

pub(crate) fn check_superuser(settings: &Settings, name: &str) -> SqlResult<()> {
    if settings.checked_role.is_none() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {}", base(name)),
    )
    .with_hint("Only a superuser may look inside the database's pages."))
}

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn read_page(reader: &dyn KeyValueRead, page: Option<u64>) -> SqlResult<PageInspection> {
    reader.inspect_page(page)?.ok_or_else(|| {
        SqlError::not_supported("this statement's snapshot does not give access to the database's pages")
            .with_hint("Run it on a database file, outside a transaction that has changed data.")
    })
}

fn block_number(value: &Value) -> SqlResult<u64> {
    let number = match value {
        Value::SmallInt(number) => i64::from(*number),
        Value::Integer(number) => i64::from(*number),
        Value::BigInt(number) => *number,
        _ => return Err(invalid("a block number is an integer")),
    };
    u64::try_from(number).map_err(|_| invalid("invalid block number"))
}

fn check_relation(reader: &dyn KeyValueRead, value: &Value) -> SqlResult<()> {
    let wanted = match value {
        Value::Reg(reg) => reg.name.clone(),
        Value::Text(text) => text.clone(),
        _ => return Err(invalid("a relation is given by its name")),
    };
    let base = crate::schemas::base_name(&wanted);
    let known = crate::indexes::every_table(reader)?.iter().any(|table| {
        crate::schemas::base_name(&table.name) == base
            || table
                .indexes
                .iter()
                .any(|index| crate::schemas::base_name(&index.name) == base)
            || base.strip_suffix("_pkey") == Some(crate::schemas::base_name(&table.name))
    });
    if known {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::UNDEFINED_TABLE,
        format!("relation \"{wanted}\" does not exist"),
    ))
}

pub(crate) fn raw_page(reader: &dyn KeyValueRead, values: &[Value]) -> SqlResult<Value> {
    if values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let (relation, block) = match values {
        [relation, block] | [relation, Value::Text(_), block] => (relation, block),
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "function get_raw_page does not take these arguments",
            )
            .with_hint("Write get_raw_page('relation', block number)."));
        }
    };
    check_relation(reader, relation)?;
    Ok(Value::Bytea(read_page(reader, Some(block_number(block)?))?.bytes))
}

fn page_of(reader: &dyn KeyValueRead, values: &[Value]) -> SqlResult<PageInspection> {
    match values {
        [Value::Bytea(bytes)] => PageInspection::from_bytes(0, bytes)
            .map_err(|error| invalid(format!("invalid page: {error}"))),
        [relation, block] => {
            check_relation(reader, relation)?;
            read_page(reader, Some(block_number(block)?))
        }
        _ => Err(invalid(
            "give the function a page from get_raw_page, or a relation and a block number",
        )),
    }
}

fn integer(number: usize) -> Value {
    Value::Integer(i32::try_from(number).unwrap_or(i32::MAX))
}

fn big(number: u64) -> Value {
    Value::BigInt(i64::try_from(number).unwrap_or(i64::MAX))
}

fn small(number: usize) -> Value {
    Value::SmallInt(i16::try_from(number).unwrap_or(i16::MAX))
}

fn header_row(page: &PageInspection) -> Vec<Value> {
    let size = page.bytes.len();
    let (lower, upper) = page
        .tree
        .as_ref()
        .map_or((size, size), |tree| (tree.free_start, tree.free_end));
    vec![
        Value::Text(format!("{:X}/{:X}", page.header.lsn >> 32, page.header.lsn & 0xffff_ffff)),
        Value::Integer(0),
        Value::Integer(i32::from(page.header.flags)),
        integer(lower),
        integer(upper),
        integer(size),
        integer(size),
        Value::Integer(i32::from(page.header.layout)),
        Value::Null,
    ]
}

fn tree_of(page: &PageInspection) -> SqlResult<&TreePageInspection> {
    page.tree.as_ref().ok_or_else(|| {
        invalid(format!("block {} is not a B-tree page", page.page))
            .with_hint("bt_metap() names the root page, and bt_page_items() lists a page's children.")
    })
}

fn stats_row(page: &PageInspection, root: u64) -> SqlResult<Vec<Value>> {
    let tree = tree_of(page)?;
    let is_root = page.page == root;
    let item_bytes: usize = tree.items.iter().map(|item| item.bytes).sum();
    let kind = match (is_root, tree.level) {
        (true, _) => "r",
        (false, 0) => "l",
        (false, _) => "i",
    };
    let flags = if tree.level == 0 { LEAF_FLAG } else { 0 } | if is_root { ROOT_FLAG } else { 0 };
    Ok(vec![
        big(page.page),
        Value::Text(kind.to_owned()),
        integer(tree.items.len()),
        Value::Integer(0),
        integer(item_bytes.checked_div(tree.items.len()).unwrap_or(0)),
        integer(page.bytes.len()),
        integer(tree.free_end - tree.free_start + tree.unused_bytes),
        Value::Null,
        Value::Null,
        Value::BigInt(i64::from(tree.level)),
        Value::Integer(flags),
    ])
}

fn hex_pairs(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 3);
    for (at, byte) in bytes.iter().enumerate() {
        if at > 0 {
            text.push(' ');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn item_row(number: usize, page: u64, target: String, bytes: usize, key: Option<&[u8]>) -> Vec<Value> {
    let own = Value::Text(format!("({page},{number})"));
    vec![
        small(number),
        Value::Text(target),
        small(bytes),
        Value::Boolean(false),
        Value::Boolean(key.is_some()),
        key.map_or(Value::Null, |key| Value::Text(hex_pairs(key))),
        Value::Boolean(false),
        own,
        Value::Null,
    ]
}

fn item_rows(page: &PageInspection) -> SqlResult<Vec<Vec<Value>>> {
    let tree = tree_of(page)?;
    let mut rows: Vec<Vec<Value>> = tree
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let number = index + 1;
            let target = match item.content {
                PageItemContent::Child(child) => format!("({child},0)"),
                PageItemContent::Value(_) => format!("({},{number})", page.page),
                PageItemContent::Overflow { first_page, .. } => format!("({first_page},1)"),
            };
            item_row(number, page.page, target, item.bytes, Some(&item.key))
        })
        .collect();
    if let Some(child) = tree.rightmost_child {
        rows.push(item_row(rows.len() + 1, page.page, format!("({child},0)"), 0, None));
    }
    Ok(rows)
}

fn table_named(reader: &dyn KeyValueRead, wanted: &str) -> SqlResult<TableDefinition> {
    let base = crate::schemas::base_name(wanted);
    let mut tables = crate::indexes::every_table(reader)?;
    let at = tables
        .iter()
        .position(|table| table.name == wanted)
        .or_else(|| tables.iter().position(|table| crate::schemas::base_name(&table.name) == base));
    at.map(|at| tables.swap_remove(at)).ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!("relation \"{wanted}\" does not exist"),
        )
    })
}

fn damaged_rows(reader: &dyn KeyValueRead, relation: &Value) -> SqlResult<Vec<Vec<Value>>> {
    let wanted = match relation {
        Value::Reg(reg) => reg.name.clone(),
        Value::Text(text) => text.clone(),
        _ => return Err(invalid("a relation is given by its name")),
    };
    let table = table_named(reader, &wanted)?;
    let prefix = rows_prefix(table.id);
    let mut number = 0usize;
    let mut found = Vec::new();
    reader.scan(&prefix, &prefix_end(&prefix), ScanDirection::Forward, &mut |key, bytes| {
        number += 1;
        let mut report = |attribute: Option<usize>, message: String| {
            found.push(vec![
                Value::BigInt(0),
                integer(number),
                attribute.map_or(Value::Null, |at| integer(at + 1)),
                Value::Text(message),
            ]);
        };
        let row = match decode_row(bytes, &table.columns) {
            Ok(row) => row,
            Err(error) => {
                report(None, format!("the row does not decode: {}", error.message()));
                return Ok(true);
            }
        };
        for (at, (value, column)) in row.iter().zip(&table.columns).enumerate() {
            if value.is_null() && column.not_null {
                report(Some(at), format!("column \"{}\" is NULL though it is NOT NULL", column.name));
            }
        }
        if !table.primary_key.is_empty() && crate::execute::row_key(&table, &row) != key {
            report(None, "the row lies under a key that is not its primary key".to_owned());
        }
        Ok(true)
    })?;
    Ok(found)
}

pub(crate) fn table_rows(
    reader: &dyn KeyValueRead,
    name: &str,
    values: &[Value],
) -> SqlResult<InspectedRows> {
    let name = base(name);
    let columns = match name {
        "page_header" => PAGE_HEADER,
        "bt_metap" => TREE_META,
        "bt_page_stats" => TREE_PAGE_STATS,
        "bt_page_items" => TREE_PAGE_ITEMS,
        _ => DAMAGED_ROWS,
    };
    if values.is_empty() {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {name}() does not exist"),
        ));
    }
    if values.iter().any(Value::is_null) {
        return Ok(InspectedRows {
            columns,
            rows: Vec::new(),
        });
    }
    let rows = match (name, values) {
        ("page_header", _) => vec![header_row(&page_of(reader, values)?)],
        ("bt_metap", [relation]) => {
            check_relation(reader, relation)?;
            let root = read_page(reader, None)?;
            let level = Value::BigInt(i64::from(tree_of(&root)?.level));
            vec![vec![
                Value::Integer(TREE_MAGIC),
                Value::Integer(TREE_VERSION),
                big(root.page),
                level.clone(),
                big(root.page),
                level,
                Value::BigInt(0),
                Value::Double(-1.0),
                Value::Boolean(false),
            ]]
        }
        ("bt_page_stats", [_, _]) => {
            let page = page_of(reader, values)?;
            vec![stats_row(&page, read_page(reader, None)?.page)?]
        }
        ("bt_page_items", _) => item_rows(&page_of(reader, values)?)?,
        ("verify_heapam", [relation, ..]) => damaged_rows(reader, relation)?,
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {name} does not take these arguments"),
            ));
        }
    };
    Ok(InspectedRows { columns, rows })
}
