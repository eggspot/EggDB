//! PostgreSQL's built-in operator families and classes (#360), from the facts in
//! `operator_families.txt`: each line is an access method, a family's OID and name, then its
//! classes as `type:class:oid:d:storage type:support functions`, where `d` marks the type's
//! default class. The operators of a B-tree or hash class are those `operators` compares its
//! type with.

use super::relations::{flag, hashed_oid, oid, regproc, small, text};
use super::{CatalogRelation, oids};
use crate::types::Value;
use std::collections::HashSet;
use std::sync::OnceLock;

const FACTS: &str = include_str!("operator_families.txt");
const HASH: u32 = 405;
const CLASS_OIDS: u32 = 0x5800_0000;
const MEMBER_OIDS: u32 = 0x5900_0000;
const BTREE_STRATEGIES: [(&str, i64); 5] = [("<", 1), ("<=", 2), ("=", 3), (">=", 4), (">", 5)];
const HASH_STRATEGIES: [(&str, i64); 1] = [("=", 1)];

pub(super) struct Family {
    pub(super) method: u32,
    pub(super) oid: u32,
    pub(super) name: &'static str,
    pub(super) classes: Vec<Class>,
}

pub(super) struct Class {
    pub(super) name: &'static str,
    pub(super) oid: u32,
    pub(super) input: u32,
    pub(super) storage: u32,
    pub(super) default: bool,
    /// Each support function's number, name and OID.
    functions: Vec<(i64, &'static str, u32)>,
}

/// The OID of the built-in access method `name`.
pub(super) fn method_oid(name: &str) -> u32 {
    match name {
        "btree" => oids::BTREE,
        "hash" => HASH,
        "gist" => 783,
        "gin" => 2742,
        "spgist" => 4000,
        "brin" => 3580,
        "bloom" => 0x5E00_0000,
        _ => 0,
    }
}

fn named_type(name: &str) -> u32 {
    match name {
        "" => 0,
        "char" => 18,
        "anyarray" => 2277,
        "anyenum" => 3500,
        "anyrange" => 3831,
        "anymultirange" => 4537,
        "record" => 2249,
        other => oids::builtin_type_named(other).map_or(0, |found| found.oid),
    }
}

fn class(method: &str, written: &'static str) -> Option<Class> {
    let mut parts = written.splitn(6, ':');
    let (input, name, number, default, storage) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let functions = parts
        .next()
        .unwrap_or_default()
        .split(',')
        .filter_map(|function| {
            let (number, rest) = function.split_once('=')?;
            let (name, oid) = rest.split_once('/')?;
            Some((number.parse().ok()?, name, oid.parse().ok()?))
        })
        .collect();
    Some(Class {
        name,
        oid: match number.parse().unwrap_or(0) {
            0 => hashed_oid(CLASS_OIDS, &format!("{method}\0{name}\0{input}")),
            oid => oid,
        },
        input: named_type(input),
        storage: named_type(storage),
        default: default == "d",
        functions,
    })
}

pub(super) fn families() -> &'static [Family] {
    static FAMILIES: OnceLock<Vec<Family>> = OnceLock::new();
    FAMILIES.get_or_init(|| {
        FACTS
            .lines()
            .filter_map(|line| {
                let mut words = line.split(' ');
                let method = words.next()?;
                Some(Family {
                    method: method_oid(method),
                    oid: words.next()?.parse().ok()?,
                    name: words.next()?,
                    classes: words.filter_map(|written| class(method, written)).collect(),
                })
            })
            .collect()
    })
}

/// The class an index of `method` gets for a key of the type `type_oid`, 0 when it has none.
pub(super) fn default_class(method: u32, type_oid: u32) -> u32 {
    let of_type = |wanted: u32| {
        families()
            .iter()
            .filter(|family| family.method == method)
            .flat_map(|family| &family.classes)
            .find(|class| class.default && class.input == wanted)
            .map(|class| class.oid)
    };
    let general = || {
        let found = oids::builtin_type(type_oid)?;
        match found.kind {
            'r' => Some(3831),
            'm' => Some(4537),
            'e' => Some(3500),
            _ if found.category == 'A' => Some(2277),
            _ => None,
        }
    };
    of_type(super::operators::plain(type_oid))
        .or_else(|| general().and_then(of_type))
        .unwrap_or(0)
}

pub(super) fn class_rows() -> Vec<Vec<Value>> {
    let columns = CatalogRelation::Opclass.columns();
    families()
        .iter()
        .flat_map(|family| family.classes.iter().map(move |class| (family, class)))
        .map(|(family, class)| {
            columns
                .iter()
                .map(|column| match column.name {
                    "oid" => oid(class.oid),
                    "opcmethod" => oid(family.method),
                    "opcname" => text(class.name),
                    "opcnamespace" => oid(oids::PG_CATALOG),
                    "opcowner" => oid(oids::SESSION_USER),
                    "opcfamily" => oid(family.oid),
                    "opcintype" => oid(class.input),
                    "opcdefault" => flag(class.default),
                    _ => oid(class.storage),
                })
                .collect()
        })
        .collect()
}

/// The rows of `pg_amop`: the comparisons of each B-tree and hash class.
pub(super) fn amop_rows() -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for family in families() {
        let strategies: &[(&str, i64)] = match family.method {
            oids::BTREE => &BTREE_STRATEGIES,
            HASH => &HASH_STRATEGIES,
            _ => continue,
        };
        for class in &family.classes {
            for (name, strategy) in strategies {
                let Some(operator) = super::operators::between(name, class.input) else {
                    continue;
                };
                rows.push(vec![
                    oid(hashed_oid(MEMBER_OIDS, &format!("{}\0{}\0{strategy}", family.oid, class.input))),
                    oid(family.oid),
                    oid(class.input),
                    oid(class.input),
                    small(*strategy),
                    text("s"),
                    oid(operator),
                    oid(family.method),
                    oid(0),
                ]);
            }
        }
    }
    each_once(rows)
}

fn each_once(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut seen = HashSet::new();
    rows.retain(|row| match row.first() {
        Some(Value::Oid(own)) => seen.insert(*own),
        _ => true,
    });
    rows
}

/// The rows of `pg_opfamily`: the built-in families, and those of the classes `defined`, each
/// with its method's name and its own.
pub(super) fn family_rows(defined: &[crate::pg_objects::StoredOperatorClass]) -> Vec<Vec<Value>> {
    let built_in = families().iter().map(|family| {
        vec![
            oid(family.oid),
            oid(family.method),
            text(family.name),
            oid(oids::PG_CATALOG),
            oid(oids::SESSION_USER),
        ]
    });
    let of_users = defined.iter().map(|class| {
        vec![
            oid(super::relations::user_family_oid(&class.method, &class.family)),
            oid(method_oid(&class.method)),
            text(&class.family),
            oid(oids::PUBLIC),
            oid(oids::SESSION_USER),
        ]
    });
    each_once(built_in.chain(of_users).collect())
}

/// The rows of `pg_amproc`: the support functions of each class.
pub(super) fn amproc_rows() -> Vec<Vec<Value>> {
    let rows = families()
        .iter()
        .flat_map(|family| family.classes.iter().map(move |class| (family, class)))
        .flat_map(|(family, class)| {
            class.functions.iter().map(move |(number, name, function)| {
                vec![
                    oid(hashed_oid(MEMBER_OIDS, &format!("f\0{}\0{}\0{number}", family.oid, class.input))),
                    oid(family.oid),
                    oid(class.input),
                    oid(class.input),
                    small(*number),
                    regproc(*function, name),
                ]
            })
        })
        .collect();
    each_once(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_reads_and_common_types_have_a_default_class() {
        assert_eq!(families().len(), FACTS.lines().count());
        for (type_oid, class) in [(23, 1978), (20, 3124), (25, 3126)] {
            assert_eq!(default_class(oids::BTREE, type_oid), class);
        }
        assert_ne!(default_class(HASH, 23), 0);
        assert_ne!(default_class(oids::BTREE, 1007), 0);
    }

    #[test]
    fn a_btree_family_orders_its_types() {
        let of_integers = amop_rows()
            .into_iter()
            .filter(|row| row.get(1) == Some(&Value::Oid(1976)) && row.get(2) == Some(&Value::Oid(23)))
            .count();
        assert_eq!(of_integers, 5);
    }
}
