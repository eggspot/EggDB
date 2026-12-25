use crate::OutputColumn;
use crate::ast::{Delete, Expr, ExprKind, InsertValue, OrderItem, Select, SelectItem, Update};
use crate::encoding::{TableDefinition, decode_row, encode_row, prefix_end, rows_prefix};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{Relation, TableCache};
use crate::memory::WorkMemory;
use crate::pg_catalog::CatalogType;
use crate::set_returning::GeneratedRows;
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{SqlType, Value};
use std::borrow::Cow;

const OID: SqlType = SqlType::Catalog(CatalogType::Oid);
const TID: SqlType = SqlType::Catalog(CatalogType::Tid);
const XID: SqlType = SqlType::Catalog(CatalogType::Xid);
const CID: SqlType = SqlType::Catalog(CatalogType::Cid);

const COLUMNS: [(&str, &str, SqlType); 6] = [
    ("tableoid", crate::temp_tables::TABLE_OID_COLUMN, OID),
    ("ctid", ROW_ADDRESS_COLUMN, TID),
    ("xmin", ROW_VERSION_COLUMN, XID),
    ("cmin", "\u{2}cmin", CID),
    ("xmax", "\u{2}xmax", XID),
    ("cmax", "\u{2}cmax", CID),
];

/// The hidden column a table's system-column relation shows each row's address in, `ctid`.
pub(crate) const ROW_ADDRESS_COLUMN: &str = "\u{2}ctid";
/// The type of [`ROW_ADDRESS_COLUMN`].
pub(crate) const ROW_ADDRESS_TYPE: SqlType = TID;

const ROW_VERSION_COLUMN: &str = "\u{2}xmin";
const ORACLE_ROWID: (&str, &str) = ("rowid", "\u{2}rowid");
/// What SQLite calls a row's number, whatever the table's own columns are.
pub(crate) const SQLITE_ROWIDS: [&str; 3] = ["rowid", "oid", "_rowid_"];
/// The rowid of the row at the address its argument gives, in SQLite's dialect.
pub(crate) const SQLITE_ROWID_FUNCTION: &str = "\u{2}sqlite_rowid";
const ROWID_DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) const ROW_VERSION_FUNCTION: &str = "\u{2}row_version";
pub(crate) const ORACLE_ROWID_FUNCTION: &str = "\u{2}oracle_rowid";
/// The address, as `ctid` shows it, of the row whose primary key its arguments give.
pub(crate) const ROW_ADDRESS_FUNCTION: &str = "\u{2}row_address";
pub(crate) const ROW_VERSION_TYPE: SqlType = XID;

const MAX_HEAP_TUPLES_PER_PAGE: u64 = 291;
const FIRST_NORMAL_TRANSACTION_ID: u32 = 3;

fn is_sqlite() -> bool {
    crate::constraints::current_dialect() == crate::Dialect::Sqlite
}

pub(crate) fn hidden_name(name: &str) -> Option<&'static str> {
    if is_sqlite() {
        return SQLITE_ROWIDS.contains(&name).then_some(ORACLE_ROWID.1);
    }
    if crate::constraints::current_dialect() == crate::Dialect::Oracle {
        return (name == ORACLE_ROWID.0).then_some(ORACLE_ROWID.1);
    }
    COLUMNS
        .iter()
        .find(|(written, _, _)| *written == name)
        .map(|(_, hidden, _)| *hidden)
}

pub(crate) fn written_and_hidden() -> Vec<(&'static str, &'static str)> {
    if is_sqlite() {
        return vec![ORACLE_ROWID];
    }
    if crate::constraints::current_dialect() == crate::Dialect::Oracle {
        return vec![ORACLE_ROWID];
    }
    COLUMNS
        .iter()
        .map(|(written, hidden, _)| (*written, *hidden))
        .collect()
}

fn hidden_columns() -> impl Iterator<Item = OutputColumn> {
    let postgresql = COLUMNS
        .iter()
        .map(|(_, hidden, sql_type)| (*hidden, *sql_type));
    let rowid_type = if is_sqlite() {
        SqlType::BigInt
    } else {
        SqlType::Text
    };
    postgresql
        .chain(std::iter::once((ORACLE_ROWID.1, rowid_type)))
        .map(|(name, sql_type)| OutputColumn {
            name: name.to_owned(),
            sql_type: Some(sql_type),
        })
}

/// `table` with its system columns after its own, as the relation that shows them lists them.
pub(crate) fn with_system_columns(table: &TableDefinition) -> TableDefinition {
    let hidden: Vec<OutputColumn> = hidden_columns().collect();
    let mut shown = table.clone();
    shown
        .columns
        .extend(crate::merge::source_definition(&hidden, &table.name).columns);
    shown
}

/// Whether one of `exprs`, or a subquery of one, names a system column.
pub(crate) fn named_among<'e>(exprs: impl IntoIterator<Item = &'e Expr>) -> bool {
    let mut named = false;
    for expr in exprs {
        crate::expression_walk::visit(expr, &mut |part| {
            named |=
                matches!(&part.kind, ExprKind::Column { name, .. } if hidden_name(name).is_some());
        });
    }
    named
}

/// Gives the system columns in `shown`, a row of [`with_system_columns`] of `table`, what they
/// are after the row changed to `changed`.
pub(crate) fn renew(shown: &mut [Value], table: &TableDefinition, changed: &[Value]) {
    let Some([table_oid, address, version, _, _, _, rowid]) = shown.get_mut(table.columns.len()..)
    else {
        return;
    };
    *version = row_version_of(changed);
    if table.primary_key.is_empty() {
        return;
    }
    *address = row_address(table, &crate::execute::row_key(table, changed));
    if is_sqlite() {
        *rowid = sqlite_rowid_of(address);
        return;
    }
    let key = table
        .primary_key
        .iter()
        .filter_map(|&at| changed.get(at).cloned());
    let identified: Vec<Value> = std::iter::once(table_oid.clone()).chain(key).collect();
    *rowid = oracle_rowid_of(&identified);
}

pub(crate) fn named_in(select: &Select, query_order: &[OrderItem]) -> bool {
    crate::subquery::select_expressions(select)
        .chain(query_order.iter().map(|item| &item.expr))
        .any(names_a_system_column)
}

fn names_a_system_column(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Column { name, .. } => hidden_name(name).is_some(),
        _ => crate::eval::children(expr)
            .into_iter()
            .any(names_a_system_column),
    }
}

pub(crate) fn wanted_for(table: &TableDefinition) -> bool {
    if is_sqlite() {
        return !crate::temp_tables::is_temp_table(&table.name)
            && table.sqlite_rowid_column().is_none();
    }
    !crate::temp_tables::is_temp_table(&table.name)
        && COLUMNS
            .iter()
            .map(|(written, hidden, _)| (written, hidden))
            .chain(std::iter::once((&ORACLE_ROWID.0, &ORACLE_ROWID.1)))
            .all(|(written, hidden)| {
                table
                    .columns
                    .iter()
                    .all(|column| column.name != *written && column.name != *hidden)
            })
}

pub(crate) fn generated_rows(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    name: &str,
    columns_only: bool,
    only_rowid: Option<i64>,
) -> SqlResult<GeneratedRows> {
    let Some(Relation::Table(table)) = tables.relation(reader, name)? else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!(
                "relation \"{}\" does not exist",
                crate::schemas::display(name)
            ),
        ));
    };
    let mut columns: Vec<OutputColumn> = table
        .columns
        .iter()
        .map(|column| OutputColumn {
            name: column.name.clone(),
            sql_type: Some(column.sql_type),
        })
        .collect();
    columns.extend(hidden_columns());
    if columns_only {
        return Ok(GeneratedRows::empty(columns));
    }
    let table_oid = crate::pg_catalog::snapshot_for(reader)?
        .table_oid(&table.name)
        .unwrap_or(0);
    let mut charge = WorkMemory::new();
    let mut rows = Vec::new();
    let prefix = rows_prefix(table.id);
    let sqlite = is_sqlite();
    let one = only_rowid
        .filter(|_| table.primary_key.is_empty())
        .map(|rowid| {
            let mut key = prefix.clone();
            key.extend_from_slice(&(rowid as u64).to_be_bytes());
            key
        });
    let (start, end) = match &one {
        Some(key) => (key.as_slice(), prefix_end(key)),
        None => (prefix.as_slice(), prefix_end(&prefix)),
    };
    reader.scan(start, &end, ScanDirection::Forward, &mut |key, bytes| {
        crate::cancel::check()?;
        let mut row = decode_row(bytes, &table.columns)?;
        let version = row_version(&row);
        let (block, offset) = tuple_place(&table, &prefix, key);
        row.extend([
            Value::Oid(table_oid),
            Value::Text(format!("({block},{offset})")),
            Value::Oid(version),
            Value::Oid(0),
            Value::Oid(0),
            Value::Oid(0),
            if sqlite {
                Value::BigInt(rowid_at((block, offset)))
            } else {
                Value::Text(oracle_rowid(table_oid, block, offset))
            },
        ]);
        charge.charge_row(&row)?;
        rows.push(row);
        Ok(true)
    })?;
    Ok(GeneratedRows {
        columns,
        rows,
        charge,
    })
}

fn base64_digits(value: u64, digits: usize, out: &mut String) {
    for at in (0..digits).rev() {
        let digit = (value >> (6 * at)) & 63;
        out.push(char::from(ROWID_DIGITS[digit as usize]));
    }
}

fn oracle_rowid(object: u32, block: u64, row: u64) -> String {
    let mut out = String::with_capacity(18);
    base64_digits(u64::from(object), 6, &mut out);
    base64_digits(1, 3, &mut out);
    base64_digits(block, 6, &mut out);
    base64_digits(row, 3, &mut out);
    out
}

fn tuple_place(table: &TableDefinition, prefix: &[u8], key: &[u8]) -> (u64, u64) {
    let suffix = key.get(prefix.len()..).unwrap_or_default();
    let hidden_row_id = <[u8; 8]>::try_from(suffix)
        .ok()
        .filter(|_| table.primary_key.is_empty())
        .map(u64::from_be_bytes);
    match hidden_row_id {
        Some(row_id) => place_of(row_id.saturating_sub(1)),
        None => keyed_place(suffix),
    }
}

fn keyed_place(suffix: &[u8]) -> (u64, u64) {
    place_of(fnv64(suffix) % (u64::from(u32::MAX) * MAX_HEAP_TUPLES_PER_PAGE))
}

fn place_of(number: u64) -> (u64, u64) {
    (
        number / MAX_HEAP_TUPLES_PER_PAGE,
        number % MAX_HEAP_TUPLES_PER_PAGE + 1,
    )
}

fn rowid_at((block, offset): (u64, u64)) -> i64 {
    block
        .wrapping_mul(MAX_HEAP_TUPLES_PER_PAGE)
        .wrapping_add(offset) as i64
}

/// SQLite's rowid of the row of `table` stored at `key`.
pub(crate) fn sqlite_rowid(table: &TableDefinition, key: &[u8]) -> i64 {
    rowid_at(tuple_place(table, &rows_prefix(table.id), key))
}

fn place_at(address: &str) -> Option<(u64, u64)> {
    let (block, offset) = address
        .trim()
        .strip_prefix('(')?
        .strip_suffix(')')?
        .split_once(',')?;
    Some((block.trim().parse().ok()?, offset.trim().parse().ok()?))
}

/// SQLite's rowid of the row whose address is `address`; `NULL` for no row.
pub(crate) fn sqlite_rowid_of(address: &Value) -> Value {
    match address {
        Value::Text(text) => {
            place_at(text).map_or(Value::Null, |place| Value::BigInt(rowid_at(place)))
        }
        _ => Value::Null,
    }
}

fn whole_number(expr: &Expr) -> Option<i64> {
    match &expr.kind {
        ExprKind::Literal(crate::ast::Literal::Integer(number)) => Some(*number),
        ExprKind::Constant { value, .. } => value.as_integer(),
        ExprKind::Unary(crate::ast::UnaryOperator::Minus, operand) => {
            whole_number(operand)?.checked_neg()
        }
        _ => None,
    }
}

/// The rowid that `filter` asks for of the table called `label`, in SQLite's dialect.
pub(crate) fn wanted_rowid(filter: &Expr, label: &str) -> Option<i64> {
    if !is_sqlite() {
        return None;
    }
    let is_rowid = |expr: &Expr| {
        matches!(&expr.kind, ExprKind::Column { qualifier, name }
            if SQLITE_ROWIDS.contains(&name.as_str()) && qualifier.as_deref().is_none_or(|named| named == label))
    };
    match &filter.kind {
        ExprKind::And(parts) => parts.iter().find_map(|part| wanted_rowid(part, label)),
        ExprKind::Binary(crate::ast::BinaryOperator::Equal, left, right) => {
            if is_rowid(left) {
                whole_number(right)
            } else if is_rowid(right) {
                whole_number(left)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The address a comparison of a row's rowid with a whole number asks for.
pub(crate) fn address_of_rowid(left: &Expr, right: &Expr, width: usize) -> Option<String> {
    let reads_rowid = |expr: &Expr| {
        matches!(&expr.kind, ExprKind::Function { name, arguments }
            if name == SQLITE_ROWID_FUNCTION
                && matches!(arguments.as_slice(), [slot] if is_address_slot(slot, width)))
    };
    let rowid = if reads_rowid(left) {
        whole_number(right)?
    } else if reads_rowid(right) {
        whole_number(left)?
    } else {
        return None;
    };
    let (block, offset) = place_of((rowid as u64).wrapping_sub(1));
    Some(format!("({block},{offset})"))
}

fn shown_address((block, offset): (u64, u64)) -> Value {
    Value::Text(format!("({block},{offset})"))
}

/// What `ctid` shows for the row of `table` stored at `key`.
pub(crate) fn row_address(table: &TableDefinition, key: &[u8]) -> Value {
    shown_address(tuple_place(table, &rows_prefix(table.id), key))
}

/// What `ctid` shows for the row whose primary key holds `values`; `NULL` for no row.
pub(crate) fn row_address_of(values: &[Value]) -> Value {
    if values.iter().any(Value::is_null) {
        return Value::Null;
    }
    let mut suffix = Vec::new();
    for value in values {
        crate::encoding::encode_key_value(&mut suffix, value);
    }
    shown_address(keyed_place(&suffix))
}

/// Whether `expr` reads the address that stands after the `width` columns of a row.
pub(crate) fn is_address_slot(expr: &Expr, width: usize) -> bool {
    matches!(&expr.kind, ExprKind::Slot { index, sql_type: Some(TID) } if *index == width)
}

/// The stored key of the row of `table`, a table without a primary key, whose address
/// [`ROW_ADDRESS_COLUMN`] shows as `address`; `None` for an address no row of it can have.
pub(crate) fn row_key_at_address(table: &TableDefinition, address: &str) -> Option<Vec<u8>> {
    let (block, offset) = address
        .trim()
        .strip_prefix('(')?
        .strip_suffix(')')?
        .split_once(',')?;
    let block: u64 = block.trim().parse().ok()?;
    let offset: u64 = offset.trim().parse().ok()?;
    if !(1..=MAX_HEAP_TUPLES_PER_PAGE).contains(&offset) || !table.primary_key.is_empty() {
        return None;
    }
    let row_id = block
        .checked_mul(MAX_HEAP_TUPLES_PER_PAGE)?
        .checked_add(offset)?;
    let mut key = rows_prefix(table.id);
    key.extend_from_slice(&row_id.to_be_bytes());
    Some(key)
}

/// The Oracle `ROWID` of the row whose primary key holds `values[1..]` in the table whose OID
/// is `values[0]`: the address a query of the table shows for it (D1251).
pub(crate) fn oracle_rowid_of(values: &[Value]) -> Value {
    let Some((Value::Oid(table_oid), key)) = values
        .split_first()
        .map(|(first, rest)| (first.clone(), rest))
    else {
        return Value::Null;
    };
    if key.iter().any(Value::is_null) {
        return Value::Null;
    }
    let mut suffix = Vec::new();
    for value in key {
        crate::encoding::encode_key_value(&mut suffix, value);
    }
    let (block, offset) = keyed_place(&suffix);
    Value::Text(oracle_rowid(table_oid, block, offset))
}

fn row_version(row: &[Value]) -> u32 {
    let folded = fnv64(&encode_row(row));
    let version = (folded ^ (folded >> 32)) as u32;
    version.max(FIRST_NORMAL_TRANSACTION_ID)
}

pub(crate) fn row_version_of(values: &[Value]) -> Value {
    Value::Oid(row_version(values))
}

fn assigned_exprs(update: &Update) -> impl Iterator<Item = &Expr> {
    update
        .assignments
        .iter()
        .filter_map(|(_, value)| match value {
            InsertValue::Expr(expr) => Some(expr),
            InsertValue::Default => None,
        })
}

pub(crate) fn rewrite_update(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    update: &mut Update,
) -> SqlResult<()> {
    let Some(table) = plain_table(reader, tables, &update.table)? else {
        return Ok(());
    };
    if !dml_names_them(
        &table,
        update.filter.as_ref(),
        &update.returning,
        assigned_exprs(update),
    ) {
        return Ok(());
    }
    let named: Vec<&Expr> = assigned_exprs(update)
        .chain(update.filter.as_ref())
        .chain(returned(&update.returning))
        .collect();
    let replacements = Replacements::of(reader, &table, named)?;
    keep_output_names(&mut update.returning);
    for expr in crate::execute::update_exprs(update) {
        replacements.apply(expr);
    }
    Ok(())
}

pub(crate) fn rewrite_delete(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    delete: &mut Delete,
) -> SqlResult<()> {
    let Some(table) = plain_table(reader, tables, &delete.table)? else {
        return Ok(());
    };
    if !dml_names_them(
        &table,
        delete.filter.as_ref(),
        &delete.returning,
        std::iter::empty(),
    ) {
        return Ok(());
    }
    let named: Vec<&Expr> = delete
        .filter
        .iter()
        .chain(returned(&delete.returning))
        .collect();
    let replacements = Replacements {
        missing: Some(crate::row_versions::NEW_LABEL),
        ..Replacements::of(reader, &table, named)?
    };
    keep_output_names(&mut delete.returning);
    for expr in crate::execute::delete_exprs(delete) {
        replacements.apply(expr);
    }
    Ok(())
}

fn keep_output_names(returning: &mut Option<Vec<SelectItem>>) {
    for item in returning.iter_mut().flatten() {
        if let SelectItem::Expr { expr, alias } = item
            && alias.is_none()
            && names_a_system_column(expr)
        {
            *alias = Some(crate::eval::output_name(expr));
        }
    }
}

/// The items `RETURNING` lists when the rows come from the partitions or children of `target`,
/// which each show system columns of their own, with those columns as `target`'s would be: the
/// names and types of the result.
pub(crate) fn described_returning(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    target: &crate::ast::TableReference,
    returning: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<SelectItem>>> {
    let mut described = returning.clone();
    if !returned(returning).any(names_a_system_column)
        || !crate::partition_dml::has_members(reader, tables, &target.name.text, target.only)?
    {
        return Ok(described);
    }
    let Some(table) = table_with_system_columns(reader, tables, &target.name.text)? else {
        return Ok(described);
    };
    if !wanted_for(&table) {
        return Ok(described);
    }
    let replacements = Replacements::of(reader, &table, returned(returning))?;
    keep_output_names(&mut described);
    for item in described.iter_mut().flatten() {
        if let SelectItem::Expr { expr, .. } = item {
            replacements.apply(expr);
        }
    }
    Ok(described)
}

/// The items an `INSERT` into `table` returns, with system columns replaced by what the new row
/// has: its own table, and no `xmax`, or the row's version when `ON CONFLICT DO UPDATE` changed a
/// row that was there, so `xmax = 0` tells an inserted row from an updated one.
pub(crate) fn inserted_returning<'r>(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    returning: &'r Option<Vec<SelectItem>>,
    updated: bool,
) -> SqlResult<Cow<'r, Option<Vec<SelectItem>>>> {
    if !has_system_columns(table)
        || !wanted_for(table)
        || !returned(returning).any(names_a_system_column)
    {
        return Ok(Cow::Borrowed(returning));
    }
    let replacements = Replacements {
        replaces_a_row: updated,
        missing: (!updated).then_some(crate::row_versions::OLD_LABEL),
        ..Replacements::of(reader, table, returned(returning))?
    };
    let mut shown = returning.clone();
    keep_output_names(&mut shown);
    for item in shown.iter_mut().flatten() {
        if let SelectItem::Expr { expr, .. } = item {
            replacements.apply(expr);
        }
    }
    Ok(Cow::Owned(shown))
}

fn has_system_columns(table: &TableDefinition) -> bool {
    match crate::constraints::current_dialect() {
        crate::Dialect::PostgreSql => true,
        crate::Dialect::Oracle => !table.primary_key.is_empty(),
        crate::Dialect::Sqlite => table.sqlite_rowid_column().is_none(),
        _ => false,
    }
}

fn plain_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    reference: &crate::ast::TableReference,
) -> SqlResult<Option<std::sync::Arc<TableDefinition>>> {
    let name = &reference.name.text;
    if crate::partition_dml::has_members(reader, tables, name, reference.only)? {
        return Ok(None);
    }
    table_with_system_columns(reader, tables, name)
}

fn table_with_system_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    name: &str,
) -> SqlResult<Option<std::sync::Arc<TableDefinition>>> {
    let dialect = crate::constraints::current_dialect();
    if dialect == crate::Dialect::Sqlite {
        return Ok(match tables.relation(reader, name)? {
            Some(Relation::Table(table)) if table.sqlite_rowid_column().is_none() => Some(table),
            _ => None,
        });
    }
    if dialect != crate::Dialect::PostgreSql && dialect != crate::Dialect::Oracle {
        return Ok(None);
    }
    Ok(match tables.relation(reader, name)? {
        Some(Relation::Table(table))
            if dialect == crate::Dialect::PostgreSql || !table.primary_key.is_empty() =>
        {
            Some(table)
        }
        _ => None,
    })
}

fn dml_names_them<'e>(
    table: &TableDefinition,
    filter: Option<&'e Expr>,
    returning: &'e Option<Vec<SelectItem>>,
    others: impl Iterator<Item = &'e Expr>,
) -> bool {
    wanted_for(table)
        && filter
            .into_iter()
            .chain(returned(returning))
            .chain(others)
            .any(names_a_system_column)
}

fn returned(returning: &Option<Vec<SelectItem>>) -> impl Iterator<Item = &Expr> {
    returning.iter().flatten().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    })
}

struct Replacements {
    table_oid: u32,
    columns: Vec<String>,
    key: Vec<String>,
    oracle: bool,
    replaces_a_row: bool,
    missing: Option<&'static str>,
}

impl Replacements {
    fn of<'e>(
        reader: &dyn KeyValueRead,
        table: &TableDefinition,
        exprs: impl IntoIterator<Item = &'e Expr>,
    ) -> SqlResult<Self> {
        let oracle = crate::constraints::current_dialect() == crate::Dialect::Oracle;
        let names_table_oid = exprs.into_iter().any(|expr| names_column(expr, "tableoid"));
        let table_oid = if names_table_oid || oracle {
            crate::pg_catalog::snapshot_for(reader)?
                .table_oid(&table.name)
                .unwrap_or(0)
        } else {
            0
        };
        Ok(Self {
            table_oid,
            columns: table
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            key: table
                .primary_key
                .iter()
                .map(|at| table.columns[*at].name.clone())
                .collect(),
            oracle,
            replaces_a_row: false,
            missing: None,
        })
    }

    fn apply(&self, expr: &mut Expr) {
        if let ExprKind::Column { qualifier, name } = &expr.kind
            && let Some(replacement) = self.replacement(qualifier.as_deref(), name, expr.position)
        {
            *expr = replacement;
            return;
        }
        for child in crate::eval::children_mut(expr) {
            self.apply(child);
        }
    }

    fn replacement(&self, qualifier: Option<&str>, name: &str, position: usize) -> Option<Expr> {
        let constant = |sql_type: SqlType, value: u32| Expr {
            kind: ExprKind::Constant {
                sql_type: Some(sql_type),
                value: Value::Oid(value),
            },
            position,
        };
        let column = |name: &String| Expr {
            kind: ExprKind::Column {
                qualifier: qualifier.map(str::to_owned),
                name: name.clone(),
            },
            position,
        };
        let call = |function: &str, arguments: Vec<Expr>| Expr {
            kind: ExprKind::Function {
                name: function.to_owned(),
                arguments,
            },
            position,
        };
        if self.missing.is_some()
            && self.missing == qualifier
            && let Some((_, _, sql_type)) = COLUMNS.iter().find(|(written, _, _)| *written == name)
        {
            return Some(Expr {
                kind: ExprKind::Constant {
                    sql_type: Some(*sql_type),
                    value: Value::Null,
                },
                position,
            });
        }
        if self.oracle {
            return (name == ORACLE_ROWID.0).then(|| {
                let arguments = std::iter::once(constant(OID, self.table_oid))
                    .chain(self.key.iter().map(column));
                call(ORACLE_ROWID_FUNCTION, arguments.collect())
            });
        }
        let address = || {
            if self.key.is_empty() {
                Expr {
                    kind: ExprKind::Slot {
                        index: self.columns.len(),
                        sql_type: Some(TID),
                    },
                    position,
                }
            } else {
                call(ROW_ADDRESS_FUNCTION, self.key.iter().map(column).collect())
            }
        };
        if is_sqlite() {
            return SQLITE_ROWIDS
                .contains(&name)
                .then(|| call(SQLITE_ROWID_FUNCTION, vec![address()]));
        }
        Some(match name {
            "tableoid" => constant(OID, self.table_oid),
            "xmax" if !self.replaces_a_row => constant(XID, 0),
            "cmin" | "cmax" => constant(CID, 0),
            "xmin" | "xmax" => call(
                ROW_VERSION_FUNCTION,
                self.columns.iter().map(column).collect(),
            ),
            "ctid" => address(),
            _ => return None,
        })
    }
}

fn names_column(expr: &Expr, wanted: &str) -> bool {
    match &expr.kind {
        ExprKind::Column { name, .. } => name == wanted,
        _ => crate::eval::children(expr)
            .into_iter()
            .any(|child| names_column(child, wanted)),
    }
}

fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

pub(crate) fn parse_tid(text: &str) -> SqlResult<Value> {
    let invalid = || {
        SqlError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type tid: \"{text}\""),
        )
    };
    let inner = text
        .trim()
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .ok_or_else(invalid)?;
    let (block, offset) = inner.split_once(',').ok_or_else(invalid)?;
    let block: u32 = block.trim().parse().map_err(|_| invalid())?;
    let offset: u16 = offset.trim().parse().map_err(|_| invalid())?;
    Ok(Value::Text(format!("({block},{offset})")))
}
