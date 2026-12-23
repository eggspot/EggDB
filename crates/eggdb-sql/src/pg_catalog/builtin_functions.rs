//! PostgreSQL's built-in functions as `pg_proc` lists them: `builtin_functions.txt` holds one
//! line each, ordered by object identifier.

use std::collections::HashMap;
use std::sync::OnceLock;

const LISTED: &str = include_str!("builtin_functions.txt");

/// A function of PostgreSQL's own: what its catalog says of it.
pub(crate) struct BuiltinFunction {
    pub(crate) oid: u32,
    pub(crate) name: &'static str,
    /// `f` a function, `a` an aggregate, `w` a window function, `p` a procedure.
    pub(crate) kind: char,
    /// `i` immutable, `s` stable, `v` volatile.
    pub(crate) volatility: char,
    pub(crate) strict: bool,
    pub(crate) returns_set: bool,
    pub(crate) variadic: bool,
    pub(crate) result_type: u32,
    pub(crate) argument_types: Vec<u32>,
}

struct Listing {
    functions: Vec<BuiltinFunction>,
    by_name: HashMap<&'static str, Vec<usize>>,
}

fn listed(line: &'static str) -> Option<BuiltinFunction> {
    let mut parts = line.split(' ');
    let oid = parts.next()?.parse().ok()?;
    let name = parts.next()?;
    let mut flags = parts.next()?.chars();
    let mut flag = || flags.next();
    let (kind, volatility) = (flag()?, flag()?);
    let (strict, returns_set, variadic) = (flag()? == 's', flag()? == 'r', flag()? == 'v');
    let result_type = parts.next()?.parse().ok()?;
    let argument_types = match parts.next() {
        Some(list) => list.split(',').map(str::parse).collect::<Result<_, _>>().ok()?,
        None => Vec::new(),
    };
    Some(BuiltinFunction {
        oid,
        name,
        kind,
        volatility,
        strict,
        returns_set,
        variadic,
        result_type,
        argument_types,
    })
}

fn listing() -> &'static Listing {
    static LISTING: OnceLock<Listing> = OnceLock::new();
    LISTING.get_or_init(|| {
        let functions: Vec<BuiltinFunction> = LISTED.lines().filter_map(listed).collect();
        let mut by_name: HashMap<&'static str, Vec<usize>> = HashMap::new();
        for (at, function) in functions.iter().enumerate() {
            by_name.entry(function.name).or_default().push(at);
        }
        Listing { functions, by_name }
    })
}

/// Every built-in function, ordered by object identifier.
pub(crate) fn every() -> &'static [BuiltinFunction] {
    &listing().functions
}

pub(crate) fn with_oid(oid: u32) -> Option<&'static BuiltinFunction> {
    let functions = every();
    functions
        .binary_search_by_key(&oid, |function| function.oid)
        .ok()
        .and_then(|at| functions.get(at))
}

/// The built-in functions called `name`, one for each list of argument types.
pub(crate) fn named(name: &str) -> impl Iterator<Item = &'static BuiltinFunction> + use<> {
    let listing = listing();
    listing
        .by_name
        .get(name)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|&at| listing.functions.get(at))
}

/// The name to show for a built-in function: with its schema when several share it.
pub(crate) fn shown_name(function: &BuiltinFunction) -> String {
    match named(function.name).count() {
        1 => function.name.to_owned(),
        _ => format!("{}.{}", crate::schemas::CATALOG_SCHEMA, function.name),
    }
}

#[cfg(test)]
mod tests {
    use super::{LISTED, every, named, with_oid};

    #[test]
    fn every_line_reads_and_the_identifiers_rise() {
        assert_eq!(every().len(), LISTED.lines().count());
        assert!(every().is_sorted_by(|left, right| left.oid < right.oid));
    }

    #[test]
    fn a_function_is_found_by_its_number_and_by_its_name() {
        assert_eq!(with_oid(750).map(|function| function.name), Some("array_in"));
        assert_eq!(with_oid(1).map(|function| function.name), None);
        let mut arities: Vec<usize> = named("lo_get").map(|function| function.argument_types.len()).collect();
        arities.sort_unstable();
        assert_eq!(arities, [1, 3]);
        assert_eq!(named("no_such_function").count(), 0);
    }
}
