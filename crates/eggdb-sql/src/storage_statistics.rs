//! What PostgreSQL's storage extensions say of a relation (#360), over EggDB's own storage:
//! `pgstattuple`, `pg_freespacemap`, `pg_visibility` and `pgrowlocks`. EggDB keeps every
//! relation in one B-tree, so a relation's pages are the leaves of that tree that hold its
//! keys, numbered as in the database file, and a page at the edge of a relation holds its
//! neighbours' keys too. A row that is replaced or deleted leaves its page at once, so no page
//! has dead rows and every page is visible to everyone.

use crate::advisory_locks::Locked;
use crate::encoding::{IndexMethod, TableDefinition, index_prefix, prefix_end, rows_prefix};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::pg_catalog::{IndexSource, RelationSource};
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{Conversion, Value, convert};
use eggdb_storage::PageItemContent;

const ASSUMED_PAGE_BYTES: u64 = 8_192;
const TREE_VERSION: i32 = 4;
const INVERTED_VERSION: i32 = 2;
const HASH_VERSION: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Table,
    Index(IndexMethod),
}

struct Relation {
    name: String,
    table: std::sync::Arc<TableDefinition>,
    kind: Kind,
    prefix: Vec<u8>,
}

fn relation_of(value: &Value) -> SqlResult<Relation> {
    let Value::Reg(reg) = value else {
        return Err(SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "a relation is given by its name or its OID"));
    };
    let snapshot = crate::pg_catalog::require_snapshot()?;
    let entry = snapshot
        .relation_index(reg.oid)
        .and_then(|at| snapshot.relations.get(at))
        .ok_or_else(|| {
            SqlError::new(SqlState::UNDEFINED_TABLE, format!("could not open relation with OID {}", reg.oid))
        })?;
    let name = entry.name.clone();
    let refused = || {
        SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("cannot read the storage of relation \"{}\"", entry.name),
        )
        .with_detail("Only tables, materialized views and their indexes have pages of their own.")
    };
    match &entry.source {
        RelationSource::Table(table) => Ok(Relation {
            name,
            prefix: rows_prefix(table.id),
            table: std::sync::Arc::clone(table),
            kind: Kind::Table,
        }),
        RelationSource::Index { table, index } => {
            let Some(RelationSource::Table(table)) = snapshot.relations.get(*table).map(|entry| &entry.source) else {
                return Err(refused());
            };
            let (prefix, method) = match index {
                IndexSource::Primary => (rows_prefix(table.id), IndexMethod::BTree),
                IndexSource::Secondary(at) => {
                    let index = table.indexes.get(*at).ok_or_else(refused)?;
                    (index_prefix(table.id, index.id), index.method)
                }
            };
            Ok(Relation {
                name,
                table: std::sync::Arc::clone(table),
                kind: Kind::Index(method),
                prefix,
            })
        }
        RelationSource::View(_) | RelationSource::Sequence(_) | RelationSource::Catalog(_) => Err(refused()),
    }
}

fn check_role(function: &str) -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() || crate::pg_catalog::session_belongs_to_any(&["pg_stat_scan_tables", "pg_monitor"]) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {function}"),
    ))
}

struct LeafPage {
    number: u64,
    size: usize,
    free: usize,
}

struct RelationPages {
    root: u64,
    level: u8,
    leaves: Vec<LeafPage>,
    inner: usize,
    page_bytes: usize,
}

impl RelationPages {
    fn free(&self) -> u64 {
        self.leaves.iter().map(|leaf| leaf.free as u64).sum()
    }

    fn bytes(&self) -> u64 {
        self.leaves.iter().map(|leaf| leaf.size as u64).sum()
    }
}

/// The pages that hold the keys under `prefix`, in key order; `None` when the statement's
/// snapshot has no pages to show, as inside a transaction that has changed data.
fn pages_of(reader: &dyn KeyValueRead, prefix: &[u8]) -> SqlResult<Option<RelationPages>> {
    let Some(root) = reader.inspect_page(None)? else {
        return Ok(None);
    };
    let end = prefix_end(prefix);
    let mut found = RelationPages {
        root: root.page,
        level: root.tree.as_ref().map_or(0, |tree| tree.level),
        leaves: Vec::new(),
        inner: 0,
        page_bytes: root.bytes.len(),
    };
    let mut waiting = vec![root];
    while let Some(page) = waiting.pop() {
        crate::cancel::check()?;
        let Some(tree) = &page.tree else {
            continue;
        };
        if tree.level == 0 {
            if tree.items.iter().any(|item| item.key.starts_with(prefix)) {
                found.leaves.push(LeafPage {
                    number: page.page,
                    size: page.bytes.len(),
                    free: tree.free_end.saturating_sub(tree.free_start) + tree.unused_bytes,
                });
            }
            continue;
        }
        found.inner += 1;
        let mut low: &[u8] = &[];
        let mut children = Vec::new();
        for item in &tree.items {
            if let PageItemContent::Child(child) = item.content
                && low < end.as_slice()
                && item.key.as_slice() > prefix
            {
                children.push(child);
            }
            low = &item.key;
        }
        children.extend(tree.rightmost_child.filter(|_| low < end.as_slice()));
        for child in children.into_iter().rev() {
            waiting.extend(reader.inspect_page(Some(child))?);
        }
    }
    Ok(Some(found))
}

fn required_pages(reader: &dyn KeyValueRead, relation: &Relation) -> SqlResult<RelationPages> {
    pages_of(reader, &relation.prefix)?.ok_or_else(|| {
        SqlError::not_supported("this statement's snapshot does not give access to the database's pages")
            .with_hint("Run it on a database file, outside a transaction that has changed data.")
    })
}

#[derive(Debug, Clone, Copy, Default)]
struct Entries {
    count: u64,
    bytes: u64,
}

fn entries_of(reader: &dyn KeyValueRead, prefix: &[u8]) -> SqlResult<Entries> {
    let mut found = Entries::default();
    reader.scan(prefix, &prefix_end(prefix), ScanDirection::Forward, &mut |key, value| {
        found.count += 1;
        found.bytes += (key.len() + value.len()) as u64;
        Ok(true)
    })?;
    Ok(found)
}

fn big(number: u64) -> Value {
    Value::BigInt(i64::try_from(number).unwrap_or(i64::MAX))
}

fn int(number: usize) -> Value {
    Value::Integer(i32::try_from(number).unwrap_or(i32::MAX))
}

fn percent(part: u64, whole: u64) -> Value {
    Value::Double(if whole == 0 {
        0.0
    } else {
        (part as f64 * 10_000.0 / whole as f64).round() / 100.0
    })
}

fn tuple_statistics(reader: &dyn KeyValueRead, relation: &Relation, approximate: bool) -> SqlResult<Vec<Value>> {
    let entries = entries_of(reader, &relation.prefix)?;
    let pages = pages_of(reader, &relation.prefix)?;
    let (length, free) = pages.map_or((entries.bytes, 0), |pages| (pages.bytes(), pages.free()));
    let dead = [big(0), big(0), Value::Double(0.0)];
    let mut row = vec![big(length)];
    if approximate {
        row.push(Value::Double(100.0));
    }
    row.extend([big(entries.count), big(entries.bytes), percent(entries.bytes, length)]);
    row.extend(dead);
    row.extend([big(free), percent(free, length)]);
    Ok(row)
}

fn index_of(relation: &Relation, wanted: IndexMethod, noun: &str) -> SqlResult<()> {
    if relation.kind == Kind::Index(wanted) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("relation \"{}\" is not a {noun} index", relation.name),
    ))
}

fn tree_statistics(reader: &dyn KeyValueRead, relation: &Relation) -> SqlResult<Vec<Value>> {
    index_of(relation, IndexMethod::BTree, "btree")?;
    let pages = required_pages(reader, relation)?;
    let used: f64 = pages
        .leaves
        .iter()
        .map(|leaf| 100.0 * leaf.size.saturating_sub(leaf.free) as f64 / leaf.size.max(1) as f64)
        .sum();
    let out_of_order = pages.leaves.windows(2).filter(|pair| pair[1].number < pair[0].number).count();
    let of_leaves = |sum: f64| {
        Value::Double(if pages.leaves.is_empty() {
            f64::NAN
        } else {
            (100.0 * sum / pages.leaves.len() as f64).round() / 100.0
        })
    };
    Ok(vec![
        Value::Integer(TREE_VERSION),
        Value::Integer(i32::from(pages.level)),
        big((pages.leaves.len() + pages.inner) as u64 * pages.page_bytes as u64),
        big(pages.root),
        big(pages.inner as u64),
        big(pages.leaves.len() as u64),
        big(0),
        big(0),
        of_leaves(used),
        of_leaves(100.0 * out_of_order as f64),
    ])
}

fn hash_statistics(reader: &dyn KeyValueRead, relation: &Relation) -> SqlResult<Vec<Value>> {
    index_of(relation, IndexMethod::Hash, "hash")?;
    let pages = required_pages(reader, relation)?;
    let entries = entries_of(reader, &relation.prefix)?;
    Ok(vec![
        Value::Integer(HASH_VERSION),
        big(pages.leaves.len() as u64),
        big(0),
        big(0),
        big(0),
        big(entries.count),
        big(0),
        percent(pages.free(), pages.bytes()),
    ])
}

fn page_count(reader: &dyn KeyValueRead, relation: &Relation) -> SqlResult<u64> {
    Ok(match pages_of(reader, &relation.prefix)? {
        Some(pages) => pages.leaves.len() as u64,
        None => entries_of(reader, &relation.prefix)?.bytes.div_ceil(ASSUMED_PAGE_BYTES),
    })
}

fn free_on(leaf: &LeafPage) -> Value {
    Value::SmallInt(i16::try_from(leaf.free).unwrap_or(i16::MAX))
}

/// The rows of `relation` that a session holds a lock on, with who holds it and how.
fn locked_rows(relation: &Relation) -> SqlResult<Vec<Vec<Value>>> {
    let database = crate::pg_catalog::statement_settings().transaction.store();
    let mut rows: Vec<(Vec<u8>, Vec<(u64, i32, &'static str)>)> = Vec::new();
    for lock in crate::advisory_locks::listed(database) {
        let Locked::Row(key) = lock.locked else {
            continue;
        };
        if !lock.granted || !key.starts_with(&relation.prefix) {
            continue;
        }
        let mode = if lock.mode == "ShareLock" { "For Share" } else { "For Update" };
        let holder = (lock.owner, lock.pid, mode);
        match rows.iter_mut().find(|(known, _)| *known == key) {
            Some((_, holders)) => holders.push(holder),
            None => rows.push((key, vec![holder])),
        }
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    let array = |items: Vec<String>, element: &str| {
        let texts = crate::pg_catalog::text_array(items.iter().map(String::as_str));
        match crate::server_functions::type_called(element) {
            Some(sql_type) => convert(texts, sql_type, Conversion::Explicit),
            None => Ok(texts),
        }
    };
    rows.into_iter()
        .map(|(key, holders)| {
            let ids: Vec<u32> = holders.iter().map(|(owner, ..)| (*owner & u64::from(u32::MAX)) as u32).collect();
            Ok(vec![
                crate::system_columns::row_address(&relation.table, &key),
                Value::Oid(ids.first().copied().unwrap_or(0)),
                Value::Boolean(holders.len() > 1),
                array(ids.iter().map(u32::to_string).collect(), "_xid")?,
                array(holders.iter().map(|(_, _, mode)| (*mode).to_owned()).collect(), "_text")?,
                array(holders.iter().map(|(_, pid, _)| pid.to_string()).collect(), "_int4")?,
            ])
        })
        .collect()
}

fn block_of<'p>(pages: &'p RelationPages, block: &Value) -> SqlResult<Option<&'p LeafPage>> {
    let wanted = block
        .as_integer()
        .and_then(|block| u64::try_from(block).ok())
        .ok_or_else(|| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid block number"))?;
    Ok(pages.leaves.iter().find(|leaf| leaf.number == wanted))
}

/// The rows of the functions that return some.
pub(crate) fn rows(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let known = matches!(
        name,
        "pgstattuple"
            | "pgstattuple_approx"
            | "pgstatindex"
            | "pgstatginindex"
            | "pgstathashindex"
            | "pgrowlocks"
            | "pg_freespace"
            | "pg_visibility"
            | "pg_visibility_of_block"
            | "pg_visibility_map"
            | "pg_visibility_map_of_block"
            | "pg_visibility_map_summary"
            | "pg_check_frozen"
            | "pg_check_visible"
    );
    known.then(|| found_rows(name, values, reader))
}

fn found_rows(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<Vec<Vec<Value>>> {
    let Some((relation, rest)) = values.split_first() else {
        return Ok(Vec::new());
    };
    let relation = relation_of(relation)?;
    if name != "pgrowlocks" || !can_read(reader, &relation)? {
        check_role(name)?;
    }
    let yes = Value::Boolean(true);
    match name {
        "pgstattuple" => Ok(vec![tuple_statistics(reader, &relation, false)?]),
        "pgstattuple_approx" => {
            if relation.kind != Kind::Table {
                return Err(SqlError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("\"{}\" is not a table or materialized view", relation.name),
                ));
            }
            Ok(vec![tuple_statistics(reader, &relation, true)?])
        }
        "pgstatindex" => Ok(vec![tree_statistics(reader, &relation)?]),
        "pgstatginindex" => {
            index_of(&relation, IndexMethod::Gin, "GIN")?;
            Ok(vec![vec![Value::Integer(INVERTED_VERSION), Value::Integer(0), big(0)]])
        }
        "pgstathashindex" => Ok(vec![hash_statistics(reader, &relation)?]),
        "pgrowlocks" => locked_rows(&relation),
        "pg_check_frozen" | "pg_check_visible" => Ok(Vec::new()),
        _ => {
            let pages = required_pages(reader, &relation)?;
            Ok(match (name, rest) {
                ("pg_freespace", _) => {
                    pages.leaves.iter().map(|leaf| vec![big(leaf.number), free_on(leaf)]).collect()
                }
                ("pg_visibility_map_summary", _) => {
                    let count = big(pages.leaves.len() as u64);
                    vec![vec![count.clone(), count]]
                }
                ("pg_visibility_of_block" | "pg_visibility_map_of_block", [block]) => {
                    let visible = Value::Boolean(block_of(&pages, block)?.is_some());
                    vec![vec![visible.clone(), visible.clone(), visible]]
                }
                _ => pages
                    .leaves
                    .iter()
                    .map(|leaf| vec![big(leaf.number), yes.clone(), yes.clone(), yes.clone()])
                    .collect(),
            })
        }
    }
}

/// Whether the session may read the relation's rows, which is all `pgrowlocks` asks.
fn can_read(reader: &dyn KeyValueRead, relation: &Relation) -> SqlResult<bool> {
    if crate::pg_catalog::session_belongs_to_any(&["pg_stat_scan_tables"]) {
        return Ok(true);
    }
    let answer = crate::plpgsql::read_query(
        reader,
        &format!(
            "SELECT has_table_privilege({}, 'SELECT')",
            crate::string_functions::quote_literal(&crate::sqlserver_security::qualified(&relation.table.name))
        ),
    )?;
    Ok(matches!(answer.rows.first().and_then(|row| row.first()), Some(Value::Boolean(true))))
}

/// The value of the functions that return one.
pub(crate) fn value(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> Option<SqlResult<Value>> {
    let answer = || -> SqlResult<Value> {
        let Some(relation) = values.first() else {
            return Ok(Value::Null);
        };
        let relation = relation_of(relation)?;
        check_role(name)?;
        match (name, values) {
            ("pg_relpages", _) => page_count(reader, &relation).map(big),
            ("pg_freespace_of_block", [_, block]) => {
                let pages = required_pages(reader, &relation)?;
                Ok(block_of(&pages, block)?.map_or(Value::SmallInt(0), free_on))
            }
            _ => Ok(Value::Text(String::new())),
        }
    };
    matches!(name, "pg_relpages" | "pg_freespace_of_block" | "pg_truncate_visibility_map").then(answer)
}
