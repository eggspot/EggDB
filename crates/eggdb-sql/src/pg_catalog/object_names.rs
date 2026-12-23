//! Operators, collations and text search objects by the names PostgreSQL's `regoper`,
//! `regoperator`, `regcollation`, `regconfig` and `regdictionary` read and write.

use super::monitoring::{text_search_configuration_oid, text_search_dictionary_oid, user_operator_oid};
use super::operators;
use super::relations::user_collation_oid;
use super::snapshot::{CatalogSnapshot, ambiguous, argument_list, current};
use super::types::{RegKind, regtype_oid};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::pg_keywords::quote_ident;
use crate::pg_objects::{StoredOperator, type_oid_named};
use crate::schemas::{CATALOG_SCHEMA, DEFAULT_SCHEMA};

const NO_OPERAND: &str = "NONE";
/// The collations every database has.
pub(super) const BUILT_IN_COLLATIONS: [(u32, &str); 4] =
    [(100, "default"), (950, "C"), (951, "POSIX"), (962, "ucs_basic")];

struct NamedOperator {
    oid: u32,
    schema: &'static str,
    symbol: String,
    left: u32,
    right: u32,
}

fn operand_oid(written: Option<&str>) -> u32 {
    written.map_or(0, type_oid_named)
}

fn of_user(operator: &StoredOperator) -> NamedOperator {
    NamedOperator {
        oid: user_operator_oid(operator),
        schema: DEFAULT_SCHEMA,
        symbol: operator.symbol.clone(),
        left: operand_oid(operator.left.as_deref()),
        right: operand_oid(operator.right.as_deref()),
    }
}

fn written_as(schema: Option<&str>, symbol: &str) -> Vec<NamedOperator> {
    let within = |own: &str| schema.is_none_or(|schema| schema == own);
    let mut found: Vec<NamedOperator> = Vec::new();
    if within(CATALOG_SCHEMA) {
        found.extend(operators::with_symbol(symbol).map(|operator| NamedOperator {
            oid: operator.oid,
            schema: CATALOG_SCHEMA,
            symbol: operator.name.to_owned(),
            left: operator.left,
            right: operator.right,
        }));
    }
    if within(DEFAULT_SCHEMA)
        && let Some(snapshot) = current()
    {
        found.extend(snapshot.user_operators.iter().filter(|operator| operator.symbol == symbol).map(of_user));
    }
    found
}

fn split_symbol(text: &str) -> (Option<String>, &str) {
    match text.trim().split_once('.') {
        Some((schema, symbol)) => (Some(schema.trim().trim_matches('"').to_owned()), symbol.trim()),
        None => (None, text.trim()),
    }
}

fn no_such_operator(text: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("operator does not exist: {}", text.trim()))
}

/// The operator written `text`, a symbol alone.
pub(super) fn operator_oid(text: &str) -> SqlResult<u32> {
    let (schema, symbol) = split_symbol(text);
    match written_as(schema.as_deref(), symbol).as_slice() {
        [] => Err(no_such_operator(text)),
        [only] => Ok(only.oid),
        _ => Err(ambiguous("operator", text.trim())),
    }
}

/// The operator written `text`, a symbol with its operands' types: `+(integer,integer)`.
pub(super) fn operator_with_operands_oid(text: &str) -> SqlResult<u32> {
    let (name, operands) = argument_list(text)?;
    let [left, right] = operands.as_slice() else {
        let problem = if operands.len() < 2 { "missing argument" } else { "too many arguments" };
        return Err(SqlError::new(SqlState::UNDEFINED_PARAMETER, problem)
            .with_hint("Provide two argument types for the operator, with NONE for a missing one."));
    };
    let operand = |written: &str| match written.eq_ignore_ascii_case(NO_OPERAND) {
        true => Ok(0),
        false => regtype_oid(written),
    };
    let (left, right) = (operand(left)?, operand(right)?);
    let (schema, symbol) = split_symbol(&name);
    written_as(schema.as_deref(), symbol)
        .into_iter()
        .find(|operator| operator.left == left && operator.right == right)
        .map(|operator| operator.oid)
        .ok_or_else(|| no_such_operator(text))
}

fn operator_numbered(oid: u32) -> Option<NamedOperator> {
    if let Some(operator) = operators::with_oid(oid) {
        return Some(NamedOperator {
            oid,
            schema: CATALOG_SCHEMA,
            symbol: operator.name.to_owned(),
            left: operator.left,
            right: operator.right,
        });
    }
    current()?.user_operators.iter().map(of_user).find(|operator| operator.oid == oid)
}

/// How the operator `oid` is written, with its operands' types when `with_operands`.
pub(super) fn operator_name(oid: u32, with_operands: bool) -> Option<String> {
    let operator = operator_numbered(oid)?;
    if with_operands {
        let operand = |oid: u32| match oid {
            0 => NO_OPERAND.to_owned(),
            other => super::oids::format_type(other, None),
        };
        return Some(format!("{}({},{})", operator.symbol, operand(operator.left), operand(operator.right)));
    }
    Some(match written_as(None, &operator.symbol).len() {
        1 => operator.symbol,
        _ => format!("{}.{}", operator.schema, operator.symbol),
    })
}

/// The objects a kind of name covers: each with its number, its schema and its name.
fn named_objects(snapshot: &CatalogSnapshot, kind: RegKind) -> Vec<(u32, &'static str, String)> {
    let home = |built_in: bool| if built_in { CATALOG_SCHEMA } else { DEFAULT_SCHEMA };
    match kind {
        RegKind::Collation => BUILT_IN_COLLATIONS
            .iter()
            .map(|(oid, name)| (*oid, CATALOG_SCHEMA, (*name).to_owned()))
            .chain(
                snapshot
                    .user_collations
                    .iter()
                    .map(|collation| (user_collation_oid(&collation.name), DEFAULT_SCHEMA, collation.name.clone())),
            )
            .collect(),
        RegKind::Config => snapshot
            .text_search
            .configurations
            .iter()
            .map(|found| (text_search_configuration_oid(found), home(found.built_in), found.name.clone()))
            .collect(),
        RegKind::Dictionary => snapshot
            .text_search
            .dictionaries
            .iter()
            .map(|found| (text_search_dictionary_oid(found), home(found.built_in), found.name.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// The collation, text search configuration or text search dictionary called `name`.
pub(super) fn named_object_oid(
    snapshot: &CatalogSnapshot,
    kind: RegKind,
    schema: Option<&str>,
    name: &str,
) -> SqlResult<u32> {
    named_objects(snapshot, kind)
        .into_iter()
        .find(|(_, own, called)| called == name && schema.is_none_or(|schema| schema == *own))
        .map(|(oid, ..)| oid)
        .ok_or_else(|| {
            let shown = match schema {
                Some(schema) => format!("{schema}.{name}"),
                None => name.to_owned(),
            };
            let message = match kind {
                RegKind::Collation => format!("collation \"{shown}\" for encoding \"UTF8\" does not exist"),
                RegKind::Config => format!("text search configuration \"{shown}\" does not exist"),
                _ => format!("text search dictionary \"{shown}\" does not exist"),
            };
            SqlError::new(SqlState::UNDEFINED_OBJECT, message)
        })
}

/// The name of the collation or text search object `oid`.
pub(super) fn object_name(snapshot: &CatalogSnapshot, kind: RegKind, oid: u32) -> Option<String> {
    named_objects(snapshot, kind)
        .into_iter()
        .find(|(found, ..)| *found == oid)
        .map(|(_, _, name)| quote_ident(&name))
}
