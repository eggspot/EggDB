//! `EXCLUDE` constraints: an index that refuses a row when, for some other row, every operator of
//! the constraint is true.
//!
//! An entry keeps the values compared with `=`, then the lower bound of the first range compared
//! with `&&`, then the row's key. Ranges a constraint keeps apart don't overlap, so when these are
//! all its parts, the last range that starts before the new one ends decides alone.

use crate::ast::Expr;
use crate::dialect::Dialect;
use crate::encoding::{
    Column, IndexDefinition, IndexMethod, NULL_IN_KEY, TableDefinition, corrupt, decode_row, encode_column_key,
    index_prefix, prefix_end,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::index_expressions::KeyValues;
use crate::indexes::row_key_of_entry;
use crate::ranges::{RangeBound, RangeBounds, range_of, subtype_of};
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::{DefinedKind, SqlType, Value};

const EQUAL: &str = "=";
const OVERLAPS: &str = "&&";
const COMMUTATIVE: [&str; 6] = [EQUAL, OVERLAPS, "<>", "!=", "-|-", "~="];
const HAS_BOUND: u8 = 1;
const STARTS_AT: u8 = 0;
const STARTS_AFTER: u8 = 1;

/// Refuses an operator that could answer differently when its sides change places.
pub(crate) fn check_operator(operator: &str, position: usize) -> SqlResult<()> {
    if COMMUTATIVE.contains(&operator) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("operator {operator} is not commutative"),
    )
    .with_detail("Only commutative operators can be used in exclusion constraints.")
    .at(position))
}

/// Refuses an operator the index method cannot answer for `sql_type`.
pub(crate) fn check_part(operator: &str, method: IndexMethod, sql_type: SqlType, position: usize) -> SqlResult<()> {
    if matches!(method, IndexMethod::BTree | IndexMethod::Hash) && operator != EQUAL {
        return Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("operator {operator} is not a member of the \"{}\" operator family of type {}", method.name(), sql_type.name()),
        )
        .with_detail("The exclusion operator must be related to the index operator class for the constraint.")
        .at(position));
    }
    if matches!(method, IndexMethod::Gin | IndexMethod::Brin | IndexMethod::Bloom) {
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("access method \"{}\" does not support exclusion constraints", method.name()),
        )
        .at(position));
    }
    evaluated(operator, sql_type, &Value::Null, &Value::Null)
        .map(|_| ())
        .map_err(|error| error.at(position))
}

fn is_range(sql_type: SqlType) -> bool {
    matches!(sql_type, SqlType::Defined(defined) if defined.kind == DefinedKind::Range)
        && matches!(sql_type, SqlType::Defined(defined) if subtype_of(defined.oid).is_ok())
}

fn part_type(table: &TableDefinition, index: &IndexDefinition, position: usize) -> SqlType {
    index.key_column(table, position).map_or(SqlType::Text, |column| column.sql_type)
}

fn is_kept_equal(table: &TableDefinition, index: &IndexDefinition, position: usize) -> bool {
    index.computed.operators.get(position).is_some_and(|operator| operator == EQUAL)
        && crate::indexes::check_orderable(part_type(table, index, position), 0).is_ok()
}

fn range_part(table: &TableDefinition, index: &IndexDefinition) -> Option<usize> {
    (0..index.columns.len()).find(|&position| {
        index.computed.operators.get(position).is_some_and(|operator| operator == OVERLAPS)
            && is_range(part_type(table, index, position))
    })
}

/// The types of the values an entry of the constraint's index keeps before the row's key.
pub(crate) fn kept_types(table: &TableDefinition, index: &IndexDefinition) -> Vec<SqlType> {
    let mut types: Vec<SqlType> = (0..index.columns.len())
        .filter(|&position| is_kept_equal(table, index, position))
        .map(|position| part_type(table, index, position))
        .collect();
    if range_part(table, index).is_some() {
        types.push(SqlType::Bytea);
    }
    types
}

fn push_equal_parts(key: &mut Vec<u8>, table: &TableDefinition, index: &IndexDefinition, values: &KeyValues<'_>) {
    for position in 0..index.columns.len() {
        if is_kept_equal(table, index, position) {
            encode_column_key(key, values.at(position), part_type(table, index, position));
        }
    }
}

fn start_of(value: &Value, subtype: SqlType, side: u8) -> Vec<u8> {
    let mut place = vec![HAS_BOUND];
    encode_column_key(&mut place, value, subtype);
    place.push(side);
    place
}

fn bounds_of(value: &Value) -> Option<(&RangeBounds, SqlType)> {
    let range = range_of(value)?;
    Some((range.bounds.as_ref()?, subtype_of(range.type_oid).ok()?))
}

/// Adds the values an entry keeps before the row's key.
pub(crate) fn push_values(key: &mut Vec<u8>, table: &TableDefinition, index: &IndexDefinition, values: &KeyValues<'_>) {
    push_equal_parts(key, table, index, values);
    let Some(position) = range_part(table, index) else {
        return;
    };
    let place = match bounds_of(values.at(position)) {
        None => Value::Null,
        Some((bounds, subtype)) => Value::Bytea(match &bounds.lower {
            RangeBound::Unbounded => Vec::new(),
            RangeBound::Inclusive(value) => start_of(value, subtype, STARTS_AT),
            RangeBound::Exclusive(value) => start_of(value, subtype, STARTS_AFTER),
        }),
    };
    encode_column_key(key, &place, SqlType::Bytea);
}

/// Where the entries of ranges that start before one with `bounds` ends stop.
fn end_of_starts(prefix: &[u8], bounds: &RangeBounds, subtype: SqlType) -> Vec<u8> {
    let mut end = prefix.to_vec();
    match &bounds.upper {
        RangeBound::Unbounded => end.push(NULL_IN_KEY),
        RangeBound::Inclusive(value) => {
            encode_column_key(&mut end, &Value::Bytea(start_of(value, subtype, STARTS_AT)), SqlType::Bytea);
            return prefix_end(&end);
        }
        RangeBound::Exclusive(value) => {
            encode_column_key(&mut end, &Value::Bytea(start_of(value, subtype, STARTS_AT)), SqlType::Bytea);
        }
    }
    end
}

fn sides(sql_type: SqlType) -> TableDefinition {
    let column = |name: &str| Column {
        name: name.to_owned(),
        sql_type,
        not_null: false,
        default: None,
        auto_increment: false,
    };
    TableDefinition {
        columns: vec![column("l"), column("r")],
        ..TableDefinition::default()
    }
}

fn operator_test(operator: &str) -> SqlResult<Expr> {
    let text = format!("l {operator} r");
    let tokens = crate::lexer::tokenize_in(&text, Dialect::PostgreSql)?;
    crate::parser::Parser::new(&text, &tokens)
        .in_dialect(Dialect::PostgreSql)
        .expression()
}

fn evaluated(operator: &str, sql_type: SqlType, left: &Value, right: &Value) -> SqlResult<bool> {
    let table = sides(sql_type);
    let test = operator_test(operator)?;
    let row = [left.clone(), right.clone()];
    let evaluator = Evaluator {
        scope: crate::partitions::table_scope(&table),
        row: &row,
        correlation: None,
    };
    Ok(evaluator.boolean(&test, "EXCLUDE")? == Some(true))
}

fn excludes(
    table: &TableDefinition,
    index: &IndexDefinition,
    new: &KeyValues<'_>,
    other: &KeyValues<'_>,
) -> SqlResult<bool> {
    for (position, operator) in index.computed.operators.iter().enumerate() {
        if other.at(position).is_null()
            || !evaluated(operator, part_type(table, index, position), new.at(position), other.at(position))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The key of a stored row that the constraint of `index` keeps from standing beside `row`.
pub(crate) fn conflict(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row: &[Value],
    own_row_key: &[u8],
) -> SqlResult<Option<Vec<u8>>> {
    let Some(new) = index.key_values(reader, table, row)? else {
        return Ok(None);
    };
    if new.has_null() {
        return Ok(None);
    }
    let mut start = index_prefix(table.id, index.id);
    push_equal_parts(&mut start, table, index, &new);
    let mut end = prefix_end(&start);
    let ranged = range_part(table, index);
    if let Some(position) = ranged {
        let Some((bounds, subtype)) = bounds_of(new.at(position)) else {
            return Ok(None);
        };
        end = end_of_starts(&start, bounds, subtype);
    }
    let last_decides = ranged.is_some()
        && (0..index.columns.len()).all(|position| Some(position) == ranged || is_kept_equal(table, index, position));
    let mut found = None;
    reader.scan(&start, &end, ScanDirection::Backward, &mut |entry, _| {
        let key = row_key_of_entry(table, index, entry)?;
        if key == own_row_key {
            return Ok(true);
        }
        let bytes = reader.get(&key)?.ok_or_else(|| corrupt("index entry"))?;
        let other = decode_row(&bytes, &table.columns)?;
        let values = index.key_values(reader, table, &other)?.ok_or_else(|| corrupt("index entry"))?;
        if excludes(table, index, &new, &values)? {
            found = Some(key);
            return Ok(false);
        }
        Ok(!last_decides)
    })?;
    Ok(found)
}
