//! Operators built into PostgreSQL, under the object identifiers its catalog gives them:
//! `operators.txt` holds one line each. `pg_operator` lists them, and
//! `pg_constraint.conexclop` names them.

use super::oids::type_oid;
use crate::types::{DefinedKind, SqlType};
use std::sync::OnceLock;

const TEXT: u32 = 25;
const INET: u32 = 869;
const RECORD: u32 = 2249;
const ANYARRAY: u32 = 2277;
const ANYENUM: u32 = 3500;
const ANYRANGE: u32 = 3831;
const ANYMULTIRANGE: u32 = 4537;
const VARCHAR: u32 = 1043;
const CIDR: u32 = 650;
const MULTIRANGES: [u32; 6] = [4451, 4532, 4533, 4534, 4535, 4536];

const LISTED: &str = include_str!("operators.txt");

/// An operator of PostgreSQL's own: what its catalog says of it.
pub(crate) struct BuiltinOperator {
    pub(crate) oid: u32,
    pub(crate) name: &'static str,
    /// The type before the symbol; 0 for a prefix operator.
    pub(crate) left: u32,
    pub(crate) right: u32,
    pub(crate) result: u32,
    pub(crate) function: u32,
    pub(crate) commutator: u32,
    pub(crate) negator: u32,
    pub(crate) merges: bool,
    pub(crate) hashes: bool,
}

fn listed(line: &'static str) -> Option<BuiltinOperator> {
    let mut parts = line.split(' ');
    let oid = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    let mut number = || parts.next()?.parse::<u32>().ok();
    let (left, right, result) = (number()?, number()?, number()?);
    let (function, commutator, negator) = (number()?, number()?, number()?);
    let flags = parts.next()?;
    Some(BuiltinOperator {
        oid,
        name,
        left,
        right,
        result,
        function,
        commutator,
        negator,
        merges: flags.contains('m'),
        hashes: flags.contains('h'),
    })
}

/// Every built-in operator, ordered by object identifier.
pub(crate) fn every() -> &'static [BuiltinOperator] {
    static OPERATORS: OnceLock<Vec<BuiltinOperator>> = OnceLock::new();
    OPERATORS.get_or_init(|| LISTED.lines().filter_map(listed).collect())
}

pub(crate) fn with_oid(oid: u32) -> Option<&'static BuiltinOperator> {
    every()
        .binary_search_by_key(&oid, |operator| operator.oid)
        .ok()
        .and_then(|at| every().get(at))
}

/// The built-in operators written `symbol`.
pub(crate) fn with_symbol(symbol: &str) -> impl Iterator<Item = &'static BuiltinOperator> {
    let symbol = if symbol == "!=" { "<>" } else { symbol };
    every().iter().filter(move |operator| operator.name == symbol)
}

/// The operator `name` between two values of `sql_type`.
pub(super) fn comparing(name: &str, sql_type: SqlType) -> Option<u32> {
    let compared = compared_as(sql_type);
    with_symbol(name)
        .find(|operator| operator.left == compared && operator.right == compared)
        .map(|operator| operator.oid)
}

fn compared_as(sql_type: SqlType) -> u32 {
    match sql_type {
        SqlType::Array(_) => ANYARRAY,
        SqlType::Defined(defined) => match defined.kind {
            DefinedKind::Enum => ANYENUM,
            DefinedKind::Composite => RECORD,
            DefinedKind::Range if MULTIRANGES.contains(&type_oid(sql_type)) => ANYMULTIRANGE,
            DefinedKind::Range => ANYRANGE,
            DefinedKind::Domain | DefinedKind::Base => plain(type_oid(sql_type)),
        },
        _ => plain(type_oid(sql_type)),
    }
}

/// The operator `name` between two values of the type `type_oid` itself.
pub(super) fn between(name: &str, type_oid: u32) -> Option<u32> {
    with_symbol(name)
        .find(|operator| operator.left == type_oid && operator.right == type_oid)
        .map(|operator| operator.oid)
}

/// The type whose operators values of the type `oid` use.
pub(crate) fn plain(oid: u32) -> u32 {
    match oid {
        VARCHAR => TEXT,
        CIDR => INET,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{LISTED, comparing, every, with_oid};
    use crate::pg_catalog::builtin_functions;
    use crate::types::SqlType;
    use std::collections::HashSet;

    #[test]
    fn every_operator_has_a_number_operands_and_a_function_of_its_own() {
        assert_eq!(every().len(), LISTED.lines().count());
        assert!(every().is_sorted_by(|left, right| left.oid < right.oid));
        let operands: HashSet<(&str, u32, u32)> =
            every().iter().map(|operator| (operator.name, operator.left, operator.right)).collect();
        assert_eq!(operands.len(), every().len());
        for operator in every() {
            let function = builtin_functions::with_oid(operator.function);
            assert!(function.is_some_and(|function| function.result_type == operator.result), "{}", operator.oid);
        }
    }

    #[test]
    fn commutators_and_negators_point_back() {
        for operator in every() {
            for (other, back) in [
                (operator.commutator, with_oid(operator.commutator).map(|found| found.commutator)),
                (operator.negator, with_oid(operator.negator).map(|found| found.negator)),
            ] {
                assert!(other == 0 || back == Some(operator.oid), "{} and {other}", operator.oid);
            }
        }
    }

    #[test]
    fn a_varchar_is_compared_as_text() {
        assert_eq!(comparing("=", SqlType::Integer), Some(96));
        assert_eq!(comparing("=", SqlType::Varchar(Some(10))), Some(98));
        assert_eq!(comparing("!=", SqlType::Text), Some(531));
        assert_eq!(comparing("&&", SqlType::Integer), None);
    }
}
