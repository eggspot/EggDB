use crate::ast::{CreateIndex, DropIndex, IndexSpec, Name, Reindex, ReindexTarget};
use crate::dialect::Dialect;
use crate::encoding::{
    IndexDefinition, IndexMethod, MAX_INDEXES, NAMESPACE, NULL_IN_KEY, TableDefinition, corrupt,
    decode_key_values, decode_row, encode_column_key, index_prefix, prefix_end, push_index_prefix,
    push_rows_prefix, rows_prefix, skip_key_values, table_indexes_prefix, table_key,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::index_expressions::KeyValues;
use crate::memory::WorkMemory;
use crate::operator_classes::{OrderedColumn, OwnOrder, orders_for, push_label};
use crate::session::QueryResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};

pub(crate) const ROW_KEY_PREFIX_LENGTH: usize = NAMESPACE.len() + 1 + 4;
const ENTRY_KEY_PREFIX_LENGTH: usize = ROW_KEY_PREFIX_LENGTH + 4;
const BACKFILL_BATCH: usize = 1024;
const DELETE_BATCH: usize = 1024;

pub(crate) fn column_types<'a>(
    table: &'a TableDefinition,
    index: &'a IndexDefinition,
) -> impl Iterator<Item = SqlType> + Clone + 'a {
    let inverted = !index.inverted.is_empty();
    let exclusion = if index.is_exclusion() {
        crate::exclusion::kept_types(table, index)
    } else {
        Vec::new()
    };
    let kept = match () {
        () if index.is_exclusion() => 0,
        () if inverted => 1,
        () => index.columns.len(),
    };
    (0..kept)
        .map(move |position| {
            if index.encrypted_part(table, position).is_some() {
                return SqlType::Bytea;
            }
            let labelled = index.own_orders.get(position).is_some_and(Option::is_some);
            if let Some(sql_type) = index.collation_at(position).and_then(sqlite_order_type) {
                return sql_type;
            }
            if inverted || labelled || index.collations.get(position).is_some_and(Option::is_some) {
                SqlType::Bytea
            } else {
                part_type(table, index, position)
            }
        })
        .chain(exclusion)
}

/// The type an index part kept by one of SQLite's collations is encoded as: any storage class,
/// with its text in the collation's order. `None` for a linguistic collation.
pub(crate) fn sqlite_order_type(collation: crate::collations::Collation) -> Option<SqlType> {
    (collation.order != crate::collations::TextOrder::Linguistic).then(|| {
        SqlType::Dynamic(crate::type_affinity::TypeAffinity::Blob.ordered_by(collation.order))
    })
}

fn part_type(table: &TableDefinition, index: &IndexDefinition, position: usize) -> SqlType {
    index
        .key_column(table, position)
        .map_or(SqlType::Bytea, |column| column.sql_type)
}

fn push_column_key(
    key: &mut Vec<u8>,
    table: &TableDefinition,
    index: &IndexDefinition,
    position: usize,
    value: &Value,
) {
    if let Some(encryption) = index.encrypted_part(table, position) {
        let mut plain = Vec::new();
        encode_column_key(&mut plain, value, part_type(table, index, position));
        let blinded = crate::column_encryption::blinded_part(encryption, &plain);
        return key.extend(blinded.unwrap_or_else(|| vec![NULL_IN_KEY]));
    }
    if let Some(sql_type) = index.collation_at(position).and_then(sqlite_order_type) {
        return encode_column_key(key, value, sql_type);
    }
    match (index.collation_at(position), value) {
        (Some(_), Value::Null) => encode_column_key(key, value, SqlType::Bytea),
        (Some(collation), value) => {
            let text = crate::collations::collated_of(value)
                .map(|collated| collated.text.clone())
                .or_else(|| value.character_text().map(str::to_owned))
                .unwrap_or_default();
            encode_column_key(
                key,
                &Value::Bytea(crate::collations::index_key(&text, collation)),
                SqlType::Bytea,
            );
        }
        (None, value) => encode_column_key(key, value, part_type(table, index, position)),
    }
}

/// The key every entry with `values` in `index` starts with, given the label of each value in a user's
/// order; `None` when `label` finds none for one of them.
fn labelled_prefix(
    table: &TableDefinition,
    index: &IndexDefinition,
    values: &KeyValues<'_>,
    label: &mut dyn FnMut(&OrderedColumn<'_>, &Value) -> SqlResult<Option<Vec<u8>>>,
) -> SqlResult<Option<Vec<u8>>> {
    let mut key = index_prefix(table.id, index.id);
    for position in 0..index.columns.len() {
        let value = values.at(position);
        let Some(ordered) = OrderedColumn::of(table, index, position) else {
            push_column_key(&mut key, table, index, position, value);
            continue;
        };
        if value.is_null() {
            encode_column_key(&mut key, value, SqlType::Bytea);
            continue;
        }
        let Some(found) = label(&ordered, value)? else {
            return Ok(None);
        };
        push_label(&mut key, found);
    }
    Ok(Some(key))
}

fn labelled_entry(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    values: &KeyValues<'_>,
    row_key: &[u8],
) -> SqlResult<Option<Vec<u8>>> {
    let prefix = labelled_prefix(table, index, values, &mut |ordered, value| {
        ordered.known(reader, value)
    })?;
    Ok(prefix.map(|mut key| {
        key.extend_from_slice(row_key.get(ROW_KEY_PREFIX_LENGTH..).unwrap_or(&[]));
        key
    }))
}

/// Whether `entry` is the one `index`, which keeps one entry per row, has for `row`.
pub(crate) fn is_entry_of(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    row_key: &[u8],
    entry: &[u8],
) -> SqlResult<bool> {
    let Some(values) = index.key_values(reader, table, row)? else {
        return Ok(false);
    };
    if index.has_own_order() {
        return Ok(
            labelled_entry(reader, table, index, &values, row_key)?.as_deref() == Some(entry),
        );
    }
    Ok(entry_key(table, index, &values, row_key) == entry)
}

fn entry_key(
    table: &TableDefinition,
    index: &IndexDefinition,
    values: &KeyValues<'_>,
    row_key: &[u8],
) -> Vec<u8> {
    let mut key = Vec::with_capacity(ENTRY_KEY_PREFIX_LENGTH + row_key.len() + 16);
    write_entry_key(&mut key, table, index, values, row_key);
    key
}

/// Every entry `index` keeps for `row`: one, or one for each part of its values when the index
/// is an inverted one. A row that a partial index leaves out, or that an index in a user's order
/// has not taken in yet, has none.
pub(crate) fn entry_keys(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    row_key: &[u8],
) -> SqlResult<Vec<Vec<u8>>> {
    let Some(values) = index.key_values(reader, table, row)? else {
        return Ok(Vec::new());
    };
    if index.has_own_order() {
        Ok(labelled_entry(reader, table, index, &values, row_key)?
            .into_iter()
            .collect())
    } else if index.inverted.is_empty() {
        Ok(vec![entry_key(table, index, &values, row_key)])
    } else {
        crate::inverted_index::entry_keys(reader, table, index, &values, row_key)
    }
}

fn put_index_entries(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    row_key: &[u8],
) -> SqlResult<()> {
    let Some(values) = index.key_values(&*writer, table, row)? else {
        return Ok(());
    };
    if index.inverted.is_empty() && !index.has_own_order() {
        writer.put(&entry_key(table, index, &values, row_key), &[])?;
        return Ok(());
    }
    crate::operator_classes::record_labels(writer, table, index, &values)?;
    for entry in entry_keys(&*writer, table, index, row, row_key)? {
        writer.put(&entry, &[])?;
    }
    Ok(())
}

pub(crate) fn write_entry_key(
    key: &mut Vec<u8>,
    table: &TableDefinition,
    index: &IndexDefinition,
    values: &KeyValues<'_>,
    row_key: &[u8],
) {
    key.clear();
    push_index_prefix(key, table.id, index.id);
    if index.is_exclusion() {
        crate::exclusion::push_values(key, table, index, values);
    } else {
        for position in 0..index.columns.len() {
            push_column_key(key, table, index, position, values.at(position));
        }
    }
    key.extend_from_slice(row_key.get(ROW_KEY_PREFIX_LENGTH..).unwrap_or(&[]));
}

pub(crate) fn row_key_of_entry(
    table: &TableDefinition,
    index: &IndexDefinition,
    entry: &[u8],
) -> SqlResult<Vec<u8>> {
    let mut key = Vec::with_capacity(entry.len());
    write_row_key_of_entry(&mut key, table, index, entry)?;
    Ok(key)
}

pub(crate) fn write_row_key_of_entry(
    key: &mut Vec<u8>,
    table: &TableDefinition,
    index: &IndexDefinition,
    entry: &[u8],
) -> SqlResult<()> {
    let body = entry
        .get(ENTRY_KEY_PREFIX_LENGTH..)
        .ok_or_else(|| corrupt("index entry"))?;
    let used = skip_key_values(body, column_types(table, index))?;
    let suffix = &body[used..];
    if suffix.is_empty() {
        return Err(corrupt("index entry"));
    }
    key.clear();
    push_rows_prefix(key, table.id);
    key.extend_from_slice(suffix);
    Ok(())
}

/// The key of a stored row that `index`, unique or an exclusion constraint's, keeps from standing
/// beside `row`.
type OwnOrderPart = (usize, Option<crate::collations::TextOrder>);

fn index_order(
    table: &TableDefinition,
    index: &IndexDefinition,
    position: usize,
) -> Option<crate::collations::TextOrder> {
    match index.collation_at(position) {
        Some(collation) => Some(collation.order),
        None => part_type(table, index, position).text_order(),
    }
}

/// The other row a primary key kept by an application's collating sequence is equal to.
pub(crate) fn primary_key_conflict_by_function(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    row: &[Value],
    own_row_key: &[u8],
) -> SqlResult<Option<Vec<u8>>> {
    let parts: Vec<OwnOrderPart> = table
        .primary_key
        .iter()
        .map(|column| (*column, table.columns[*column].sql_type.text_order()))
        .collect();
    if !parts
        .iter()
        .any(|(_, order)| crate::collations::is_applications(*order))
    {
        return Ok(None);
    }
    row_equal_by_function(reader, table, &parts, row, own_row_key)
}

/// The first row but its own that is equal to `row` in these columns, each compared in its
/// order. Every row is read: only the application's function knows which texts are equal.
fn row_equal_by_function(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    parts: &[OwnOrderPart],
    row: &[Value],
    own_row_key: &[u8],
) -> SqlResult<Option<Vec<u8>>> {
    if crate::native_functions::reads_a_schema() {
        return Ok(None);
    }
    let equal = |column: usize, order: Option<crate::collations::TextOrder>, other: &Value| {
        let own = &row[column];
        match (order, own.character_text(), other.character_text()) {
            (Some(order), Some(left), Some(right)) => {
                let collation = crate::collations::Collation::of_order(order);
                crate::collations::compare(left, right, collation).is_eq()
            }
            _ => {
                let key = |value: &Value| {
                    let mut key = Vec::new();
                    encode_column_key(&mut key, value, SqlType::DYNAMIC);
                    key
                };
                key(own) == key(other)
            }
        }
    };
    let prefix = crate::encoding::rows_prefix(table.id);
    let mut found = None;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, bytes| {
            if key == own_row_key {
                return Ok(true);
            }
            let other = decode_row(bytes, &table.columns)?;
            if parts
                .iter()
                .all(|(column, order)| equal(*column, *order, &other[*column]))
            {
                found = Some(key.to_vec());
            }
            Ok(found.is_none())
        },
    )?;
    Ok(found)
}

pub(crate) fn unique_conflict(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    own_row_key: &[u8],
) -> SqlResult<Option<Vec<u8>>> {
    if index.is_exclusion() {
        return crate::exclusion::conflict(reader, table, index, row, own_row_key);
    }
    if !index.unique {
        return Ok(None);
    }
    let Some(values) = index.key_values(reader, table, row)? else {
        return Ok(None);
    };
    if !index.nulls_not_distinct && values.has_null() {
        return Ok(None);
    }
    let parts: Vec<OwnOrderPart> = index
        .columns
        .iter()
        .enumerate()
        .map(|(position, column)| (*column, index_order(table, index, position)))
        .collect();
    if parts
        .iter()
        .any(|(_, order)| crate::collations::is_applications(*order))
    {
        return row_equal_by_function(reader, table, &parts, row, own_row_key);
    }
    let Some(start) = labelled_prefix(table, index, &values, &mut |ordered, value| {
        ordered.equal(reader, value)
    })?
    else {
        return Ok(None);
    };
    let end = prefix_end(&start);
    let mut found = None;
    let mut failure = None;
    reader.scan(
        &start,
        &end,
        ScanDirection::Forward,
        &mut |entry, _| match row_key_of_entry(table, index, entry) {
            Ok(key) if key == own_row_key => Ok(true),
            Ok(key) => {
                found = Some((entry.to_vec(), key));
                Ok(false)
            }
            Err(error) => {
                failure = Some(error);
                Ok(false)
            }
        },
    )?;
    if let Some(error) = failure {
        return Err(error);
    }
    let Some((entry, key)) = found else {
        return Ok(None);
    };
    let bytes = reader.get(&key)?.ok_or_else(|| corrupt("index entry"))?;
    let other = decode_row(&bytes, &table.columns)?;
    if !is_entry_of(reader, table, index, &other, &key, &entry)? {
        return Err(corrupt("index entry"));
    }
    Ok(Some(key))
}

/// The first stored row an index keeps `row` apart from. A deferrable constraint's conflict is left
/// for the end of the statement or of the transaction instead.
pub(crate) fn first_unique_conflict(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    row: &[Value],
    own_row_key: &[u8],
) -> SqlResult<Option<(usize, Vec<u8>)>> {
    for (position, index) in table.indexes.iter().enumerate() {
        if let Some(key) = unique_conflict(reader, table, index, row, own_row_key)?
            && !crate::deferred_checks::postponed(reader, table, index, own_row_key)?
        {
            return Ok(Some((position, key)));
        }
    }
    Ok(None)
}

pub(crate) fn put_entries(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
    row_key: &[u8],
) -> SqlResult<()> {
    for index in &table.indexes {
        put_index_entries(writer, table, index, row, row_key)?;
    }
    Ok(())
}

pub(crate) fn delete_entries(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
    row_key: &[u8],
) -> SqlResult<()> {
    for index in &table.indexes {
        for entry in entry_keys(&*writer, table, index, row, row_key)? {
            writer.delete(&entry)?;
        }
    }
    Ok(())
}

fn key_text(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
) -> (String, String) {
    let names: Vec<&str> = (0..index.columns.len())
        .filter_map(|position| match index.expression_at(position) {
            Some(expression) => Some(expression.text.as_str()),
            None => index
                .key_column(table, position)
                .map(|column| column.name.as_str()),
        })
        .collect();
    let values = match index.key_values(reader, table, row) {
        Ok(Some(values)) => values,
        _ => KeyValues::of_columns(index, row),
    };
    let values: Vec<String> = (0..values.len())
        .map(|position| {
            values
                .at(position)
                .to_text()
                .unwrap_or_else(|| "null".into())
        })
        .collect();
    (names.join(", "), values.join(", "))
}

/// The error of writing `row` beside the stored row under `other_key`, which `index` keeps apart.
pub(crate) fn conflict_error(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    other_key: &[u8],
) -> SqlError {
    if index.is_exclusion() {
        return exclusion_error(
            reader,
            table,
            index,
            (row, other_key),
            format!(
                "conflicting key value violates exclusion constraint \"{}\"",
                index.name
            ),
            "conflicts with existing key",
        );
    }
    unique_violation(reader, table, index, row)
}

fn exclusion_error(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    (row, other_key): (&[Value], &[u8]),
    message: String,
    relation: &str,
) -> SqlError {
    let (names, values) = key_text(reader, table, index, row);
    let error = SqlError::new(SqlState::EXCLUSION_VIOLATION, message).with_table(&table.name);
    let other = reader
        .get(other_key)
        .ok()
        .flatten()
        .and_then(|bytes| decode_row(&bytes, &table.columns).ok());
    match other {
        Some(other) => {
            let (_, existing) = key_text(reader, table, index, &other);
            error.with_detail(format!(
                "Key ({names})=({values}) {relation} ({names})=({existing})."
            ))
        }
        None => error,
    }
}

fn unique_violation(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
) -> SqlError {
    let (names, values) = key_text(reader, table, index, row);
    SqlError::new(
        SqlState::UNIQUE_VIOLATION,
        format!(
            "duplicate key value violates unique constraint \"{}\"",
            index.name
        ),
    )
    .with_detail(format!("Key ({names})=({values}) already exists."))
    .with_table(&table.name)
}

fn duplicate_in_backfill(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    other_key: &[u8],
) -> SqlError {
    if index.is_exclusion() {
        return exclusion_error(
            reader,
            table,
            index,
            (row, other_key),
            format!("could not create exclusion constraint \"{}\"", index.name),
            "conflicts with key",
        );
    }
    let (names, values) = key_text(reader, table, index, row);
    SqlError::new(
        SqlState::UNIQUE_VIOLATION,
        format!("could not create unique index \"{}\"", index.name),
    )
    .with_detail(format!("Key ({names})=({values}) is duplicated."))
    .with_table(&table.name)
}

pub(crate) fn every_table(reader: &dyn KeyValueRead) -> SqlResult<Vec<TableDefinition>> {
    let prefix = table_key("");
    let end = prefix_end(&prefix);
    let mut tables: Vec<TableDefinition> = Vec::new();
    let mut numbers = std::collections::HashSet::new();
    let mut failure = None;
    reader.scan(&prefix, &end, ScanDirection::Forward, &mut |key, value| {
        if crate::encoding::is_view_record(value) {
            return Ok(true);
        }
        let Some(name) = key
            .get(prefix.len()..)
            .and_then(|name| std::str::from_utf8(name).ok())
        else {
            failure = Some(corrupt("table definition"));
            return Ok(false);
        };
        match TableDefinition::decode(name, value) {
            Ok(table) if !numbers.insert(table.id) => {
                failure = Some(corrupt("table definition"));
                Ok(false)
            }
            Ok(table) => {
                tables.push(table);
                Ok(true)
            }
            Err(error) => {
                failure = Some(error);
                Ok(false)
            }
        }
    })?;
    match failure {
        Some(error) => Err(error),
        None => Ok(tables),
    }
}

fn name_taken(
    tables: &[TableDefinition],
    table: &TableDefinition,
    name: &str,
    dialect: Dialect,
) -> bool {
    if dialect == Dialect::MySql {
        return table.index_named(name).is_some();
    }
    let relation = matches!(dialect, Dialect::PostgreSql | Dialect::Sqlite);
    let schema = crate::schemas::schema_of(&table.name);
    table.index_named(name).is_some()
        || tables
            .iter()
            .filter(|other| crate::schemas::schema_of(&other.name) == schema)
            .any(|other| {
                other.index_named(name).is_some()
                    || relation && crate::schemas::base_name(&other.name) == name
            })
}

fn generated_name(
    tables: &[TableDefinition],
    table: &TableDefinition,
    spec: &IndexSpec,
    dialect: Dialect,
    constraint: bool,
) -> String {
    let columns: Vec<&str> = spec
        .columns
        .iter()
        .chain(&spec.computed.included)
        .map(|name| name.text.as_str())
        .collect();
    let stem = match dialect {
        Dialect::MySql => columns.first().copied().unwrap_or("key").to_owned(),
        Dialect::Sqlite => format!(
            "sqlite_autoindex_{}",
            crate::schemas::base_name(&table.name)
        ),
        Dialect::Oracle => "sys_c".to_owned(),
        _ if spec.computed.primary => format!("{}_pkey", crate::schemas::base_name(&table.name)),
        Dialect::PostgreSql | Dialect::SqlServer => format!(
            "{}_{}_{}",
            crate::schemas::base_name(&table.name),
            columns.join("_"),
            match () {
                () if spec.computed.without_overlaps => "key",
                () if !spec.computed.operators.is_empty() => "excl",
                () if constraint => "key",
                () => "idx",
            }
        ),
    };
    let candidate = |number: usize| match dialect {
        Dialect::MySql if number == 1 => stem.clone(),
        Dialect::MySql => format!("{stem}_{number}"),
        Dialect::Sqlite => format!("{stem}_{number}"),
        Dialect::Oracle => format!("{stem}{number:07}"),
        Dialect::PostgreSql if number == 1 => stem.clone(),
        Dialect::PostgreSql | Dialect::SqlServer => format!("{stem}{}", number - 1),
    };
    let mut number = match dialect {
        Dialect::Oracle => {
            1 + table.indexes.len()
                + tables
                    .iter()
                    .map(|other| other.indexes.len())
                    .sum::<usize>()
        }
        Dialect::Sqlite => 1 + table.indexes.len(),
        Dialect::MySql | Dialect::PostgreSql | Dialect::SqlServer => 1,
    };
    loop {
        let name = candidate(number);
        if !name_taken(tables, table, &name, dialect) {
            return name;
        }
        number += 1;
    }
}

fn duplicate_name(name: &str, dialect: Dialect) -> SqlError {
    match dialect {
        Dialect::MySql => SqlError::new(
            SqlState::MYSQL_SYNTAX_OR_ACCESS,
            format!("Duplicate key name '{name}'"),
        )
        .with_vendor_code(1061),
        Dialect::Sqlite => SqlError::new(
            SqlState::DUPLICATE_TABLE,
            format!("index {name} already exists"),
        )
        .with_sqlite_code(1),
        Dialect::PostgreSql | Dialect::Oracle | Dialect::SqlServer => SqlError::new(
            SqlState::DUPLICATE_TABLE,
            format!("relation \"{name}\" already exists"),
        ),
    }
}

fn missing_column(name: &Name, dialect: Dialect) -> SqlError {
    let error = match dialect {
        Dialect::MySql => SqlError::new(
            SqlState::MYSQL_SYNTAX_OR_ACCESS,
            format!("Key column '{}' doesn't exist in table", name.text),
        )
        .with_vendor_code(1072),
        _ => SqlError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{}\" does not exist", name.text),
        ),
    };
    error.at(name.position)
}

fn too_many_indexes(table: &TableDefinition) -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!(
            "table \"{}\" can have at most {MAX_INDEXES} indexes",
            table.name
        ),
    )
}

fn next_index_id(table: &TableDefinition) -> SqlResult<u32> {
    table
        .indexes
        .iter()
        .map(|index| index.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .filter(|&id| crate::operator_classes::is_index_id(id))
        .ok_or_else(|| too_many_indexes(table))
}

pub(crate) fn check_orderable(sql_type: SqlType, position: usize) -> SqlResult<()> {
    let unordered = match sql_type {
        SqlType::Array(_) => true,
        SqlType::Defined(defined) => {
            defined.kind != crate::types::DefinedKind::Enum && !crate::citext::is_citext(defined)
        }
        _ => false,
    };
    if unordered {
        return Err(SqlError::not_supported(format!(
            "a key or an index on a column of type {} is not supported yet",
            sql_type.name()
        ))
        .at(position));
    }
    if sql_type == SqlType::Json {
        return Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            "data type json has no default operator class for access method \"btree\"",
        )
        .with_hint("Use jsonb, whose values can be compared and indexed.")
        .at(position));
    }
    Ok(())
}

fn check_trigram_class(
    spec: &IndexSpec,
    at: usize,
    sql_type: SqlType,
    position: usize,
) -> SqlResult<()> {
    match spec.operator_classes.get(at).and_then(Option::as_deref) {
        Some(class)
            if matches!(class, "gin_trgm_ops" | "gist_trgm_ops")
                && !sql_type.is_character()
                && !crate::citext::is_citext_type(sql_type) =>
        {
            Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "operator class \"{class}\" does not accept data type {}",
                    sql_type.name()
                ),
            )
            .at(position))
        }
        _ => Ok(()),
    }
}

pub(crate) fn define_index(
    tables: &[TableDefinition],
    table: &mut TableDefinition,
    spec: &IndexSpec,
    dialect: Dialect,
    constraint: bool,
    own_orders: Vec<Option<OwnOrder>>,
) -> SqlResult<usize> {
    if table.indexes.len() >= MAX_INDEXES {
        return Err(too_many_indexes(table));
    }
    if spec.computed.primary && table.has_primary_key() {
        let name = Name {
            text: table.name.clone(),
            position: spec.position,
        };
        return Err(crate::partition_ddl::second_primary_key(
            &name,
            spec.position,
        ));
    }
    let computed = crate::index_expressions::computed_of(table, spec, dialect)
        .map_err(|error| error.at_if_unplaced(spec.position))?;
    let exclusion = !spec.computed.operators.is_empty();
    let mut columns: Vec<usize> = Vec::with_capacity(spec.columns.len());
    let mut types = Vec::with_capacity(spec.columns.len());
    for (position, name) in spec.columns.iter().enumerate() {
        let written = spec.computed.expression_at(position);
        let column = match written {
            Some(expression) => crate::index_expressions::placeholder_column(table, expression),
            None => table
                .column_index(&name.text)
                .ok_or_else(|| missing_column(name, dialect))?,
        };
        let repeated = written.is_none()
            && !exclusion
            && columns.iter().enumerate().any(|(earlier, &known)| {
                known == column && spec.computed.expression_at(earlier).is_none()
            });
        if repeated {
            return Err(SqlError::new(
                SqlState::DUPLICATE_COLUMN,
                format!("column \"{}\" appears twice in index definition", name.text),
            )
            .at(name.position));
        }
        let expression = computed.expressions.get(position).and_then(Option::as_ref);
        let sql_type = expression.map_or(table.columns[column].sql_type, |expression| {
            expression.column.sql_type
        });
        if spec.method.is_searched() && own_orders.get(position).is_none_or(Option::is_none) {
            check_orderable(sql_type, name.position)?;
        }
        check_trigram_class(spec, position, sql_type, name.position)?;
        if let Some(operator) = spec.computed.operators.get(position) {
            crate::exclusion::check_part(operator, spec.method, sql_type, name.position)?;
        }
        columns.push(column);
        types.push(sql_type);
    }
    if spec.computed.without_overlaps
        && let (Some(name), Some(&sql_type)) = (spec.columns.last(), types.last())
    {
        let is_range = matches!(sql_type, SqlType::Defined(defined) if defined.kind == crate::types::DefinedKind::Range)
            || crate::ranges::multiranges::is_multirange_type(sql_type);
        if !is_range {
            return Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "column \"{}\" in WITHOUT OVERLAPS is not a range or multirange type",
                    name.text
                ),
            )
            .at(name.position));
        }
    }
    let inverted = if exclusion {
        Vec::new()
    } else {
        types
            .iter()
            .enumerate()
            .map(|(position, &sql_type)| {
                let own = own_orders.get(position).and_then(Option::as_ref);
                if own.is_some_and(|own| own.wanted.is_some()) {
                    return Some(crate::inverted_index::InvertedKind::Own);
                }
                let class = spec
                    .operator_classes
                    .get(position)
                    .and_then(Option::as_deref);
                crate::inverted_index::InvertedKind::of(spec.method, class, sql_type)
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    };
    crate::generated_columns::virtual_index_refused(table, &columns)
        .map_err(|error| error.at(spec.position))?;
    if spec.computed.primary {
        for &column in &columns {
            crate::not_null_constraints::refuse_in_primary_key(table, column)?;
            table.columns[column].not_null = true;
        }
    }
    let given = match (&spec.name, dialect) {
        (Some(_), Dialect::Sqlite) if constraint => None,
        (Some(name), _) => Some(name.text.clone()),
        (None, _) => None,
    };
    let name = match given {
        Some(name) => {
            if name_taken(tables, table, &name, dialect) {
                return Err(duplicate_name(&name, dialect).at(spec
                    .name
                    .as_ref()
                    .map_or(spec.position, |name| name.position)));
            }
            name
        }
        None => generated_name(tables, table, spec, dialect, constraint),
    };
    let id = next_index_id(table)?;
    table.indexes.push(IndexDefinition {
        id,
        name,
        unique: spec.unique,
        columns,
        method: spec.method,
        sort_options: spec.sort_options,
        backs_unique_constraint: spec.unique && (constraint || dialect == Dialect::MySql),
        building: false,
        nulls_not_distinct: spec.unique && spec.nulls_not_distinct,
        collations: if !exclusion
            && spec.method == IndexMethod::BTree
            && spec.collations.iter().any(Option::is_some)
        {
            spec.collations
                .iter()
                .cloned()
                .chain(std::iter::repeat(None))
                .take(spec.columns.len())
                .collect()
        } else {
            Vec::new()
        },
        inverted,
        own_orders: if exclusion { Vec::new() } else { own_orders },
        computed,
    });
    let defined = table.indexes.len() - 1;
    crate::column_encryption::check_index(table, &table.indexes[defined])
        .map_err(|error| error.at_if_unplaced(spec.position))?;
    Ok(defined)
}

fn backfill(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    index: &IndexDefinition,
    memory: &mut WorkMemory,
) -> SqlResult<()> {
    let prefix = rows_prefix(table.id);
    let end = prefix_end(&prefix);
    let mut start = prefix;
    let progress = crate::progress::Reporter::start(
        "CREATE INDEX",
        &table.name,
        &[("command", "CREATE INDEX"), ("phase", "building index")],
    );
    loop {
        let mut batch: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
        let mut charged = 0;
        writer.scan(&start, &end, ScanDirection::Forward, &mut |key, bytes| {
            let row = decode_row(bytes, &table.columns)?;
            let size = WorkMemory::row_bytes(&row) + key.len();
            memory.charge(size)?;
            charged += size;
            batch.push((key.to_vec(), row));
            Ok(batch.len() < BACKFILL_BATCH)
        })?;
        let Some((last, _)) = batch.last() else {
            return Ok(());
        };
        start = last.clone();
        start.push(0);
        let full = batch.len() == BACKFILL_BATCH;
        for (key, row) in &batch {
            if let Some(other) = unique_conflict(writer, table, index, row, key)? {
                return Err(duplicate_in_backfill(&*writer, table, index, row, &other));
            }
            put_index_entries(writer, table, index, row, key)?;
            progress.row("tuples_done");
        }
        memory.release(charged);
        if !full {
            return Ok(());
        }
    }
}

pub(crate) fn create_index(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateIndex,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    create_index_as(writer, tables, create, dialect, false)
}

/// The rows each commit of an online index build backfills (D1122).
pub(crate) const ONLINE_BACKFILL_ROWS: usize = 4096;

/// Where an online index build (D1122) stands between its commits.
#[derive(Debug, Clone)]
pub(crate) struct OnlineBuild {
    pub(crate) table: Name,
    pub(crate) index_id: u32,
    pub(crate) next_row: Vec<u8>,
    pub(crate) rows_done: u64,
}

/// The first commit of `CREATE INDEX CONCURRENTLY` (D1122): defines the index as building, so
/// every write from now on maintains it while no query reads it, and backfills nothing.
/// `None` when the index was made at once instead: an `IF NOT EXISTS` that found it, or a
/// partitioned table, whose partitions' indexes are built in this one commit.
pub(crate) fn begin_online_index(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateIndex,
    dialect: Dialect,
) -> SqlResult<(QueryResult, Option<OnlineBuild>)> {
    let table = tables.require(writer, &create.table)?;
    crate::online_rebuild::refuse_while_rebuilding(&table)?;
    let partitioned = crate::partitions::catalog(writer, tables)?
        .key_of(&table.name)
        .is_some();
    let exists = match (&create.index.name, create.if_not_exists) {
        (Some(name), true) => {
            name_taken(&other_tables(writer, &table)?, &table, &name.text, dialect)
        }
        _ => false,
    };
    if partitioned || exists {
        return create_index_as(writer, tables, create, dialect, false)
            .map(|result| (result, None));
    }
    let mut definition = (*table).clone();
    let others = other_tables(writer, &table)?;
    let spec = crate::stored_expressions::settled_index(&*writer, &definition, &create.index)?;
    let orders = orders_for(&*writer, &definition, &spec, dialect)?;
    let position = define_index(&others, &mut definition, &spec, dialect, false, orders)?;
    past_linked_ids(&*writer, &mut definition, position)?;
    erase_index(writer, definition.id, definition.indexes[position].id)?;
    definition.indexes[position].building = true;
    writer.put(&table_key(&definition.name), &definition.encode())?;
    let build = OnlineBuild {
        table: create.table.clone(),
        index_id: definition.indexes[position].id,
        next_row: rows_prefix(definition.id),
        rows_done: 0,
    };
    Ok((QueryResult::command("CREATE INDEX"), Some(build)))
}

/// One later commit of an online index build: adds the entries of up to
/// [`ONLINE_BACKFILL_ROWS`] rows from `build.next_row` on, and says whether every row is done.
/// Rows written by others since the index was defined already have their entries, which this
/// puts again unchanged.
pub(crate) fn backfill_online_step(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    build: &mut OnlineBuild,
) -> SqlResult<bool> {
    let table = tables.require(writer, &build.table)?;
    let Some(index) = table
        .indexes
        .iter()
        .find(|index| index.id == build.index_id && index.building)
        .cloned()
    else {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "the index being built concurrently was dropped or changed by another session",
        ));
    };
    let progress = crate::progress::Reporter::start(
        "CREATE INDEX",
        &table.name,
        &[
            ("command", "CREATE INDEX CONCURRENTLY"),
            ("phase", "building index"),
        ],
    );
    progress.set("tuples_done", build.rows_done);
    let end = prefix_end(&rows_prefix(table.id));
    let mut batch: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
    writer.scan(
        &build.next_row,
        &end,
        ScanDirection::Forward,
        &mut |key, bytes| {
            batch.push((key.to_vec(), decode_row(bytes, &table.columns)?));
            Ok(batch.len() < ONLINE_BACKFILL_ROWS)
        },
    )?;
    let done = batch.len() < ONLINE_BACKFILL_ROWS;
    for (key, row) in &batch {
        if let Some(other) = unique_conflict(writer, &table, &index, row, key)? {
            return Err(duplicate_in_backfill(&*writer, &table, &index, row, &other));
        }
        put_index_entries(writer, &table, &index, row, key)?;
    }
    build.rows_done = build.rows_done.saturating_add(batch.len() as u64);
    if let Some((last, _)) = batch.last() {
        build.next_row = last.clone();
        build.next_row.push(0);
    }
    Ok(done)
}

/// The last commit of an online index build: the index becomes one that queries use.
pub(crate) fn finish_online_index(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    build: &OnlineBuild,
) -> SqlResult<()> {
    let table = tables.require(writer, &build.table)?;
    let mut definition = (*table).clone();
    let Some(index) = definition
        .indexes
        .iter_mut()
        .find(|index| index.id == build.index_id)
    else {
        return Ok(());
    };
    index.building = false;
    writer.put(&table_key(&definition.name), &definition.encode())
}

/// Drops the index of an online build that failed, with every entry it had, as PostgreSQL
/// leaves an invalid index for the user to drop; EggDB drops it itself.
pub(crate) fn abandon_online_index(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    build: &OnlineBuild,
) -> SqlResult<()> {
    let table = tables.require(writer, &build.table)?;
    let mut definition = (*table).clone();
    let Some(position) = definition
        .indexes
        .iter()
        .position(|index| index.id == build.index_id && index.building)
    else {
        return Ok(());
    };
    remove_index(writer, &mut definition, position)
}

/// One index `REINDEX` rebuilds: the table that holds it and the index's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReindexTargetIndex {
    pub(crate) table: Name,
    pub(crate) index: String,
}

fn targets_of(table: &TableDefinition) -> impl Iterator<Item = ReindexTargetIndex> + '_ {
    table
        .indexes
        .iter()
        .filter(|index| !index.building)
        .map(|index| ReindexTargetIndex {
            table: Name {
                text: table.name.clone(),
                position: 0,
            },
            index: index.name.clone(),
        })
}

/// The indexes a `REINDEX` names: one index, a table's, a schema's or every one of the
/// database; none for `SYSTEM`, whose catalogs EggDB keeps inside its own catalog. Indexes still
/// being built online are left out.
pub(crate) fn reindex_targets(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    reindex: &Reindex,
) -> SqlResult<Vec<ReindexTargetIndex>> {
    let every = every_table(reader)?;
    Ok(match (reindex.target, &reindex.name) {
        (ReindexTarget::System, _) => Vec::new(),
        (ReindexTarget::Database, _) => every.iter().flat_map(targets_of).collect(),
        (ReindexTarget::Schema, Some(schema)) => {
            let found: Vec<ReindexTargetIndex> = every
                .iter()
                .filter(|table| crate::schemas::schema_of(&table.name) == schema.text)
                .flat_map(targets_of)
                .collect();
            if found.is_empty()
                && !crate::schemas::relation_path(reader)?.contains(&schema.text)
                && schema.text != "public"
            {
                return Err(SqlError::new(
                    SqlState::INVALID_SCHEMA_NAME,
                    format!("schema \"{}\" does not exist", schema.text),
                )
                .at(schema.position));
            }
            found
        }
        (ReindexTarget::Table, Some(name)) => {
            let table = tables.require(reader, name)?;
            targets_of(&table).collect()
        }
        (ReindexTarget::Index, Some(name)) => {
            let wanted = crate::schemas::base_name(&name.text);
            let schemas_to_search = match name.text.split_once(crate::schemas::QUALIFIER) {
                Some((schema, _)) => vec![schema.to_owned()],
                None => crate::schemas::relation_path(reader)?,
            };
            let holder = schemas_to_search.iter().find_map(|schema| {
                every.iter().find(|table| {
                    crate::schemas::schema_of(&table.name) == schema
                        && has_index_named(table, wanted, Dialect::PostgreSql)
                })
            });
            let Some(table) = holder else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation \"{}\" does not exist", name.text),
                )
                .at(name.position));
            };
            vec![ReindexTargetIndex {
                table: Name {
                    text: table.name.clone(),
                    position: name.position,
                },
                index: wanted.to_owned(),
            }]
        }
        (_, None) => Vec::new(),
    })
}

/// Rebuilds index `target` in this one commit: its entries are dropped and made again from every
/// row, which repairs an index whose entries were damaged.
pub(crate) fn rebuild_index_now(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    target: &ReindexTargetIndex,
) -> SqlResult<()> {
    let table = tables.require(writer, &target.table)?;
    let Some(index) = table
        .indexes
        .iter()
        .find(|index| index.name == target.index)
        .cloned()
    else {
        return Ok(());
    };
    erase_index(writer, table.id, index.id)?;
    let mut memory = WorkMemory::new();
    backfill(writer, &table, &index, &mut memory)
}

/// An index `REINDEX ... CONCURRENTLY` is rebuilding: the copy built online beside it, and the id
/// of the index the copy replaces.
#[derive(Debug, Clone)]
pub(crate) struct OnlineRebuild {
    pub(crate) build: OnlineBuild,
    pub(crate) replaced: u32,
}

fn copy_name(table: &TableDefinition, others: &[TableDefinition], name: &str) -> String {
    let base = format!("{name}_ccnew");
    let mut candidate = base.clone();
    let mut suffix = 1;
    while name_taken(others, table, &candidate, Dialect::PostgreSql) {
        candidate = format!("{base}{suffix}");
        suffix += 1;
    }
    candidate
}

/// The first commit of `REINDEX ... CONCURRENTLY` for `target`: a copy of the index's definition
/// under a new id and a temporary name, marked as building, so every write maintains it while
/// the old index keeps serving queries and checking uniqueness. `None` when the index is gone,
/// or belongs to a partitioned table, which is rebuilt in one commit instead.
pub(crate) fn begin_index_rebuild(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    target: &ReindexTargetIndex,
) -> SqlResult<Option<OnlineRebuild>> {
    let table = tables.require(writer, &target.table)?;
    crate::online_rebuild::refuse_while_rebuilding(&table)?;
    let Some(index) = table
        .indexes
        .iter()
        .find(|index| index.name == target.index && !index.building)
        .cloned()
    else {
        return Ok(None);
    };
    if crate::partitions::catalog(writer, tables)?
        .key_of(&table.name)
        .is_some()
    {
        rebuild_index_now(writer, tables, target)?;
        return Ok(None);
    }
    if table.indexes.len() >= MAX_INDEXES {
        return Err(too_many_indexes(&table));
    }
    let mut definition = (*table).clone();
    let others = other_tables(writer, &table)?;
    let copy = IndexDefinition {
        id: next_index_id(&definition)?,
        name: copy_name(&definition, &others, &index.name),
        building: true,
        ..index.clone()
    };
    definition.indexes.push(copy);
    let position = definition.indexes.len() - 1;
    past_linked_ids(&*writer, &mut definition, position)?;
    erase_index(writer, definition.id, definition.indexes[position].id)?;
    writer.put(&table_key(&definition.name), &definition.encode())?;
    Ok(Some(OnlineRebuild {
        build: OnlineBuild {
            table: target.table.clone(),
            index_id: definition.indexes[position].id,
            next_row: rows_prefix(definition.id),
        },
        replaced: index.id,
    }))
}

/// The last commit of `REINDEX ... CONCURRENTLY`: the finished copy takes the old index's name
/// and place, so constraints, comments and the stored schema text that name it keep it, and the
/// old index and its entries go.
pub(crate) fn swap_rebuilt_index(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    rebuild: &OnlineRebuild,
) -> SqlResult<()> {
    let table = tables.require(writer, &rebuild.build.table)?;
    let mut definition = (*table).clone();
    let (Some(old), Some(copy)) = (
        definition
            .indexes
            .iter()
            .position(|index| index.id == rebuild.replaced),
        definition
            .indexes
            .iter()
            .position(|index| index.id == rebuild.build.index_id && !index.building),
    ) else {
        return Ok(());
    };
    let name = definition.indexes[old].name.clone();
    definition.indexes[copy].name = name;
    let replaced = definition.indexes[old].clone();
    definition.indexes[old] = definition.indexes[copy].clone();
    definition.indexes.remove(copy);
    crate::partitions::forget_index_links(writer, &definition.name, &[replaced.id])?;
    erase_index(writer, definition.id, replaced.id)?;
    writer.put(&table_key(&definition.name), &definition.encode())
}

pub(crate) fn create_index_as(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateIndex,
    dialect: Dialect,
    constraint: bool,
) -> SqlResult<QueryResult> {
    let table = tables.require(writer, &create.table)?;
    crate::online_rebuild::refuse_while_rebuilding(&table)?;
    if create.if_not_exists
        && let Some(name) = &create.index.name
        && name_taken(&other_tables(writer, &table)?, &table, &name.text, dialect)
    {
        let notice = match dialect {
            Dialect::PostgreSql => vec![format!(
                "NOTICE:  relation \"{}\" already exists, skipping",
                name.text
            )],
            _ => Vec::new(),
        };
        let mut result = QueryResult::command("CREATE INDEX");
        result.notices = notice;
        return Ok(result);
    }
    if crate::partitions::catalog(writer, tables)?
        .key_of(&table.name)
        .is_some()
    {
        return crate::partition_indexes::create_on_partitioned(
            writer, tables, &table, create, dialect, constraint,
        );
    }
    add_index(writer, &table, &create.index, dialect, constraint)?;
    Ok(QueryResult::command("CREATE INDEX"))
}

fn other_tables(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
) -> SqlResult<Vec<TableDefinition>> {
    Ok(every_table(reader)?
        .into_iter()
        .filter(|other| other.name != table.name)
        .collect())
}

fn past_linked_ids(
    reader: &dyn KeyValueRead,
    definition: &mut TableDefinition,
    position: usize,
) -> SqlResult<()> {
    let linked = crate::partitions::linked_index_ids(reader, &definition.name)?;
    let Some(&highest) = linked.iter().max() else {
        return Ok(());
    };
    let unused = highest
        .checked_add(1)
        .ok_or_else(|| too_many_indexes(definition))?;
    if let Some(index) = definition.indexes.get_mut(position)
        && index.id < unused
    {
        index.id = unused;
    }
    Ok(())
}

pub(crate) fn add_index(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    spec: &IndexSpec,
    dialect: Dialect,
    constraint: bool,
) -> SqlResult<(TableDefinition, usize)> {
    let mut definition = table.clone();
    let others = other_tables(writer, table)?;
    let spec = crate::stored_expressions::settled_index(&*writer, &definition, spec)?;
    let orders = orders_for(&*writer, &definition, &spec, dialect)?;
    let position = define_index(&others, &mut definition, &spec, dialect, constraint, orders)?;
    past_linked_ids(&*writer, &mut definition, position)?;
    erase_index(writer, definition.id, definition.indexes[position].id)?;
    let mut memory = WorkMemory::new();
    backfill(
        writer,
        &definition,
        &definition.indexes[position],
        &mut memory,
    )?;
    writer.put(&table_key(&definition.name), &definition.encode())?;
    Ok((definition, position))
}

pub(crate) fn remove_index(
    writer: &mut dyn KeyValueWrite,
    definition: &mut TableDefinition,
    position: usize,
) -> SqlResult<()> {
    if position >= definition.indexes.len() {
        return Ok(());
    }
    let index = definition.indexes.remove(position);
    crate::partitions::forget_index_links(writer, &definition.name, &[index.id])?;
    crate::sqlite_schema_text::forget_index(writer, &definition.name, &index.name)?;
    crate::comments::forget_part(
        writer,
        &definition.name,
        crate::encoding::CommentKind::Index,
        &index.name,
    )?;
    erase_index(writer, definition.id, index.id)?;
    writer.put(&table_key(&definition.name), &definition.encode())
}

/// Whether an index stored as `stored` is the one a statement names `given`: MySQL index names
/// match in any letter case, every other dialect's exactly.
pub(crate) fn same_index_name(stored: &str, given: &str, dialect: Dialect) -> bool {
    stored == given || (dialect == Dialect::MySql && stored.eq_ignore_ascii_case(given))
}

fn has_index_named(table: &TableDefinition, given: &str, dialect: Dialect) -> bool {
    table
        .indexes
        .iter()
        .any(|index| same_index_name(&index.name, given, dialect))
}

fn index_missing(name: &Name, dialect: Dialect) -> SqlError {
    match dialect {
        Dialect::MySql => SqlError::new(
            SqlState::MYSQL_SYNTAX_OR_ACCESS,
            format!("Can't DROP '{}'; check that column/key exists", name.text),
        )
        .with_vendor_code(1091),
        Dialect::Sqlite => SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("no such index: {}", name.text),
        )
        .with_sqlite_code(1),
        Dialect::Oracle => SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            "specified index does not exist".to_owned(),
        )
        .with_oracle_code(1418),
        Dialect::SqlServer => SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!(
                "Cannot drop the index '{}', because it does not exist or you do not have permission.",
                name.text
            ),
        )
        .with_sqlserver_code(3701),
        Dialect::PostgreSql => SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("index \"{}\" does not exist", name.text),
        ),
    }
    .at(name.position)
}

/// Deletes every entry of an index, with the labels of the columns it keeps in a user's order.
fn erase_index(writer: &mut dyn KeyValueWrite, table_id: u32, index_id: u32) -> SqlResult<()> {
    for id in [index_id, crate::operator_classes::labels_id(index_id)] {
        let prefix = index_prefix(table_id, id);
        delete_index_entries(writer, &prefix, &prefix_end(&prefix))?;
    }
    Ok(())
}

pub(crate) fn delete_index_entries(
    writer: &mut dyn KeyValueWrite,
    start: &[u8],
    end: &[u8],
) -> SqlResult<()> {
    let mut start = start.to_vec();
    loop {
        let mut keys = Vec::new();
        writer.scan(&start, end, ScanDirection::Forward, &mut |key, _| {
            keys.push(key.to_vec());
            Ok(keys.len() < DELETE_BATCH)
        })?;
        let Some(last) = keys.last() else {
            return Ok(());
        };
        start = last.clone();
        start.push(0);
        for key in &keys {
            writer.delete(key)?;
        }
    }
}

pub(crate) fn delete_every_index_entry(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
) -> SqlResult<()> {
    let prefix = table_indexes_prefix(table.id);
    delete_index_entries(writer, &prefix, &prefix_end(&prefix))
}

fn needed_by_constraint(table: &TableDefinition, index: &str) -> SqlError {
    let shown = crate::schemas::base_name(&table.name);
    SqlError::new(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!(
            "cannot drop index {index} because constraint {index} on table {shown} requires it"
        ),
    )
    .with_hint(format!(
        "You can drop constraint {index} on table {shown} instead."
    ))
}

pub(crate) fn drop_index(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    drop: &DropIndex,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let mut result = QueryResult::command("DROP INDEX");
    for name in &drop.names {
        let holder = match &drop.table {
            Some(table) => {
                let definition = tables.require(writer, table)?;
                has_index_named(&definition, crate::schemas::base_name(&name.text), dialect)
                    .then(|| (*definition).clone())
            }
            None => {
                let index = crate::schemas::base_name(&name.text);
                let schemas_to_search = match name.text.split_once(crate::schemas::QUALIFIER) {
                    Some((schema, _)) => vec![schema.to_owned()],
                    None => crate::schemas::relation_path(writer)?,
                };
                let every = every_table(writer)?;
                let mut holders: Vec<TableDefinition> = Vec::new();
                for schema in &schemas_to_search {
                    holders = every
                        .iter()
                        .filter(|table| {
                            crate::schemas::schema_of(&table.name) == schema
                                && has_index_named(table, index, dialect)
                        })
                        .cloned()
                        .collect();
                    if !holders.is_empty() {
                        break;
                    }
                }
                if holders.len() > 1 {
                    return Err(SqlError::not_supported(format!(
                        "index name \"{}\" is used by more than one table: drop it with MySQL's DROP INDEX {} ON table",
                        name.text, name.text
                    ))
                    .at(name.position));
                }
                holders.pop()
            }
        };
        let Some(mut definition) = holder else {
            if drop.if_exists {
                if dialect == Dialect::PostgreSql {
                    result = result.with_notice(format!(
                        "NOTICE:  index \"{}\" does not exist, skipping",
                        name.text
                    ));
                }
                continue;
            }
            return Err(index_missing(name, dialect));
        };
        crate::online_rebuild::refuse_while_rebuilding(&definition)?;
        let index_name = crate::schemas::base_name(&name.text);
        let Some(position) = definition
            .indexes
            .iter()
            .position(|index| same_index_name(&index.name, index_name, dialect))
        else {
            return Err(index_missing(name, dialect));
        };
        let index_id = definition.indexes[position].id;
        if dialect == Dialect::PostgreSql && !drop.with_constraint {
            if definition.indexes[position].is_constraint() {
                return Err(
                    needed_by_constraint(&definition, &definition.indexes[position].name)
                        .at(name.position),
                );
            }
            let (notices, current) = crate::alter::release_index_dependents(
                writer,
                tables,
                &definition,
                position,
                drop.cascade,
            )?;
            result.notices.extend(notices);
            definition = current;
        }
        let Some(position) = definition
            .indexes
            .iter()
            .position(|index| index.id == index_id)
        else {
            return Err(index_missing(name, dialect));
        };
        crate::partition_indexes::before_drop(
            writer,
            tables,
            &definition,
            index_id,
            name.position,
        )?;
        remove_index(writer, &mut definition, position)?;
    }
    Ok(result)
}

/// What [`Session::check_indexes`](crate::Session::check_indexes) found: every table and index it read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexCheck {
    /// The SQL tables read.
    pub tables: u64,
    /// The secondary indexes checked against their tables' rows.
    pub indexes: u64,
    /// The index entries read.
    pub entries: u64,
}

fn index_damaged(table: &TableDefinition, index: &IndexDefinition, what: &str) -> SqlError {
    SqlError::new(
        SqlState::DATA_CORRUPTED,
        format!(
            "index \"{}\" of table \"{}\" {what}",
            index.name, table.name
        ),
    )
    .with_hint(
        "Drop the index and create it again: CREATE INDEX rebuilds it from the table's rows.",
    )
}

pub(crate) fn check_indexes(reader: &dyn KeyValueRead) -> SqlResult<IndexCheck> {
    let mut report = IndexCheck::default();
    for table in every_table(reader)? {
        report.tables += 1;
        if table.indexes.is_empty() {
            continue;
        }
        let prefix = rows_prefix(table.id);
        let mut expected = vec![0u64; table.indexes.len()];
        let mut failure = None;
        reader.scan(
            &prefix,
            &prefix_end(&prefix),
            ScanDirection::Forward,
            &mut |key, bytes| {
                let row = decode_row(bytes, &table.columns)?;
                for (index, expected) in table.indexes.iter().zip(&mut expected) {
                    let entries = entry_keys(reader, &table, index, &row, key)?;
                    if entries.is_empty()
                        && index.has_own_order()
                        && index.takes(reader, &table, &row)?
                    {
                        failure = Some(index_damaged(
                            &table,
                            index,
                            "has no place for a value of a row",
                        ));
                        return Ok(false);
                    }
                    for entry in entries {
                        *expected += 1;
                        if reader.get(&entry)?.is_none() {
                            failure = Some(index_damaged(
                                &table,
                                index,
                                "is missing the entry of a row",
                            ));
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            },
        )?;
        if let Some(error) = failure {
            return Err(error);
        }
        for (index, &expected) in table.indexes.iter().zip(&expected) {
            report.indexes += 1;
            let prefix = index_prefix(table.id, index.id);
            let mut entries = 0u64;
            let mut previous: Option<Vec<u8>> = None;
            let mut failure = None;
            reader.scan(
                &prefix,
                &prefix_end(&prefix),
                ScanDirection::Forward,
                &mut |entry, value| {
                    entries += 1;
                    let mut values = Vec::with_capacity(index.columns.len());
                    let body = entry.get(prefix.len()..).unwrap_or(&[]);
                    let used = decode_key_values(body, column_types(&table, index), &mut values)?;
                    if !value.is_empty() || used == body.len() {
                        failure = Some(index_damaged(&table, index, "has a damaged entry"));
                        return Ok(false);
                    }
                    let encoded = &body[..used];
                    let duplicate = index.unique
                        && (index.nulls_not_distinct
                            || values.iter().all(|value| !value.is_null()))
                        && previous.as_deref() == Some(encoded);
                    if duplicate {
                        failure = Some(index_damaged(&table, index, "holds a value twice"));
                        return Ok(false);
                    }
                    previous = Some(encoded.to_vec());
                    Ok(true)
                },
            )?;
            if let Some(error) = failure {
                return Err(error);
            }
            if entries != expected {
                return Err(index_damaged(
                    &table,
                    index,
                    "has entries for rows that do not exist",
                ));
            }
            report.entries += entries;
        }
    }
    Ok(report)
}
