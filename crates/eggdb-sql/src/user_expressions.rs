//! User operators and casts inside expressions (#360): which overload of an operator the
//! operands' types pick, user operators on a built-in symbol such as `+`, implicit casts of the
//! operands of a function or operator that has no version for their own types, and assignment
//! casts of the values `INSERT` and `UPDATE` store. A statement reads the operators and casts
//! once, and only when an expression could use one.

use crate::ast::{Expr, ExprKind, Literal};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, children, children_mut};
use crate::execute::TableCache;
use crate::pg_objects::{StoredCast, StoredOperator, every_cast, every_operator, type_oid_named};
use crate::store::KeyValueRead;
use crate::types::{Conversion, SqlType, Value, convert};
use std::sync::Arc;

/// The internal call that picks among the operators a user made for one symbol.
pub(crate) const OPERATOR_CHOICE: &str = "*user_operator_choice*";
/// The internal call that runs a built-in function or operator, or a user operator or implicit
/// cast where the built-in one does not take the operands.
pub(crate) const BUILT_IN_CHOICE: &str = "*built_in_choice*";
/// The literal a user cast carries when it converts a value being stored.
pub(crate) const ASSIGNMENT: &str = "assignment";
const IMPLICIT: &str = "i";
const FIELD: char = '\u{2}';
const ENTRY: char = '\u{1}';
const EXACT: u32 = 8;
const PREFERRED: u32 = 5;
const WIDER: u32 = 4;
const LIKELY: u32 = 2;
const POSSIBLE: u32 = 1;
const PREFERRED_NUMBER: u32 = 701;
const PREFERRED_STRING: u32 = 25;
const NUMBERS: [u32; 6] = [21, 23, 20, 1700, 700, PREFERRED_NUMBER];
const STRINGS: [u32; 5] = [PREFERRED_STRING, 1043, 1042, 19, 9000];
const TIMES: [u32; 3] = [1082, 1114, 1184];
const ANY_ARRAYS: [u32; 2] = [2277, 5078];
const ANY_VALUES: [u32; 5] = [2276, 2283, 2776, 5077, 5079];

/// The operators and casts a statement may use.
#[derive(Debug, Default)]
pub(crate) struct ExpressionObjects {
    pub(crate) operators: Vec<StoredOperator>,
    pub(crate) casts: Vec<StoredCast>,
}

impl ExpressionObjects {
    fn implicit_casts(&self) -> impl Iterator<Item = &StoredCast> {
        self.casts.iter().filter(|cast| cast.context == IMPLICIT)
    }
}

/// The committed operators and casts, kept for the version of the store they were read at.
#[derive(Default)]
pub(crate) struct ObjectsCache(Option<(u64, Arc<ExpressionObjects>)>);

pub(crate) fn objects(reader: &dyn KeyValueRead, tables: &mut TableCache) -> SqlResult<Arc<ExpressionObjects>> {
    let version = reader.committed_version();
    let cache = &mut tables.routines.expression_objects;
    if let (Some(version), Some((known, objects))) = (version, &cache.0)
        && *known == version
    {
        return Ok(Arc::clone(objects));
    }
    let found = Arc::new(ExpressionObjects {
        operators: every_operator(reader)?,
        casts: every_cast(reader)?,
    });
    cache.0 = version.map(|version| (version, Arc::clone(&found)));
    Ok(found)
}

/// How well a value of type `actual` fits a parameter declared with the type OID `declared`;
/// `None` when it does not. An unknown type, such as a quoted literal's, fits everything a
/// little.
pub(crate) fn fit(declared: u32, actual: Option<SqlType>) -> Option<u32> {
    let Some(actual) = actual else {
        return Some(POSSIBLE);
    };
    let own = crate::pg_catalog::type_oid(actual);
    if own == declared {
        return Some(EXACT);
    }
    if ANY_VALUES.contains(&declared) || (ANY_ARRAYS.contains(&declared) && matches!(actual, SqlType::Array(_))) {
        return Some(LIKELY);
    }
    let base = crate::pg_catalog::type_oid(crate::user_types::storable_base(actual));
    if base == declared {
        return Some(PREFERRED + 1);
    }
    let place = |family: &[u32], oid: u32| family.iter().position(|known| *known == oid);
    for family in [&NUMBERS[..], &TIMES[..]] {
        if let (Some(from), Some(to)) = (place(family, base), place(family, declared)) {
            let preferred = family.last() == Some(&declared);
            return (from < to).then_some(if preferred { PREFERRED } else { WIDER });
        }
    }
    let strings = STRINGS.contains(&base) && STRINGS.contains(&declared);
    strings.then_some(if declared == PREFERRED_STRING { PREFERRED } else { WIDER })
}

/// Which of several overloads the arguments pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Overload {
    /// The one at this place, and whether an argument has exactly the type it declares.
    Chosen(usize, bool),
    /// More than one fits equally well.
    Tied,
    /// None fits.
    Missing,
}

/// The overload whose declared argument types fit `actual` best, as PostgreSQL picks one: the
/// most exact matches, then the preferred type of a family, and an unknown argument taken to be
/// of the other argument's type.
pub(crate) fn best_overload<'o>(
    overloads: impl IntoIterator<Item = &'o [u32]>,
    actual: &[Option<SqlType>],
) -> Overload {
    let known: Vec<u32> = actual.iter().flatten().map(|own| crate::pg_catalog::type_oid(*own)).collect();
    let mut best: Option<(u32, usize, bool)> = None;
    let mut tied = false;
    for (at, declared) in overloads.into_iter().enumerate() {
        if declared.len() != actual.len() {
            continue;
        }
        let mut total = 0;
        let mut exact = false;
        let fits = declared.iter().zip(actual).all(|(declared, actual)| {
            let Some(points) = fit(*declared, *actual) else {
                return false;
            };
            exact |= points == EXACT;
            total += if actual.is_none() && known.contains(declared) { LIKELY } else { points };
            true
        });
        if !fits {
            continue;
        }
        match best {
            Some((known_total, _, _)) if known_total > total => {}
            Some((known_total, _, _)) if known_total == total => tied = true,
            _ => {
                best = Some((total, at, exact));
                tied = false;
            }
        }
    }
    match best {
        None => Overload::Missing,
        Some(_) if tied => Overload::Tied,
        Some((_, at, exact)) => Overload::Chosen(at, exact),
    }
}

struct OperatorCandidate {
    types: Vec<u32>,
    function: String,
    routine: bool,
}

/// The operators of `objects` written `symbol` with `operands` operands, packed for
/// [`OPERATOR_CHOICE`]; `is_routine` says whether a function name is a user routine.
pub(crate) fn packed_operators(
    objects: &ExpressionObjects,
    symbol: &str,
    operands: usize,
    is_routine: &mut dyn FnMut(&str) -> SqlResult<bool>,
) -> SqlResult<String> {
    let mut packed = String::new();
    for operator in &objects.operators {
        let taken = usize::from(operator.left.is_some()) + usize::from(operator.right.is_some());
        if operator.symbol != symbol || taken != operands {
            continue;
        }
        let types: Vec<String> = operator
            .left
            .iter()
            .chain(&operator.right)
            .map(|written| type_oid_named(written).to_string())
            .collect();
        packed.push_str(&types.join(","));
        packed.push(FIELD);
        packed.push_str(&operator.function);
        packed.push(FIELD);
        packed.push(if is_routine(&operator.function)? { 'r' } else { 'b' });
        packed.push(ENTRY);
    }
    Ok(packed)
}

fn unpacked_operators(packed: &str) -> Vec<OperatorCandidate> {
    packed
        .split(ENTRY)
        .filter_map(|entry| {
            let mut fields = entry.split(FIELD);
            Some(OperatorCandidate {
                types: fields.next()?.split(',').filter_map(|oid| oid.parse().ok()).collect(),
                function: fields.next()?.to_owned(),
                routine: fields.next()? == "r",
            })
        })
        .collect()
}

struct ImplicitCast {
    source: u32,
    target: u32,
    function: String,
    method: String,
    routine: bool,
}

/// The implicit casts of `objects`, packed for the choice calls.
pub(crate) fn packed_implicit_casts(
    objects: &ExpressionObjects,
    is_routine: &mut dyn FnMut(&str) -> SqlResult<bool>,
) -> SqlResult<String> {
    let mut packed = String::new();
    for cast in objects.implicit_casts() {
        let routine = !cast.function.is_empty() && is_routine(&cast.function)?;
        for field in [&cast.source, &cast.target, &cast.function, &cast.method] {
            packed.push_str(field);
            packed.push(FIELD);
        }
        packed.push(if routine { 'r' } else { 'b' });
        packed.push(ENTRY);
    }
    Ok(packed)
}

fn unpacked_casts(packed: &str) -> Vec<ImplicitCast> {
    packed
        .split(ENTRY)
        .filter_map(|entry| {
            let mut fields = entry.split(FIELD);
            Some(ImplicitCast {
                source: fields.next()?.parse().ok()?,
                target: fields.next()?.parse().ok()?,
                function: fields.next()?.to_owned(),
                method: fields.next()?.to_owned(),
                routine: fields.next()? == "r",
            })
        })
        .collect()
}

fn type_of_oid(oid: u32) -> Option<SqlType> {
    let name = crate::user_types::formatted_type(oid)
        .or_else(|| crate::pg_catalog::builtin_type_name(oid).map(str::to_owned))?;
    let tokens = crate::lexer::tokenize_in(&name, crate::Dialect::PostgreSql).ok()?;
    crate::parser::Parser::new(&name, &tokens).sql_type().ok()
}

fn constant(value: Value, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Constant {
            sql_type: value.sql_type(),
            value,
        },
        position,
    }
}

fn call(function: &str, routine: bool, arguments: Vec<Expr>, position: usize) -> Expr {
    if routine {
        return crate::routines::marked_call(function.to_owned(), vec![None; arguments.len()], arguments, position);
    }
    Expr {
        kind: ExprKind::Function {
            name: function.to_owned(),
            arguments,
        },
        position,
    }
}

impl ImplicitCast {
    fn applied(&self, evaluator: &Evaluator<'_>, value: Value, position: usize) -> SqlResult<Value> {
        if self.method == "f" {
            return evaluator.eval(&call(&self.function, self.routine, vec![constant(value, position)], position), None);
        }
        converted(value, self.target, &self.method)
    }
}

fn converted(value: Value, target: u32, method: &str) -> SqlResult<Value> {
    let target = type_of_oid(target)
        .ok_or_else(|| SqlError::new(SqlState::UNDEFINED_OBJECT, format!("type with OID {target} does not exist")))?;
    let value = if method == "i" {
        convert(value, SqlType::Text, Conversion::Explicit)?
    } else {
        value
    };
    convert(value, target, Conversion::Explicit)
}

struct Operands {
    exprs: Vec<Expr>,
    types: Vec<Option<SqlType>>,
}

impl Operands {
    fn evaluated<'e>(evaluator: &Evaluator<'_>, operands: impl IntoIterator<Item = &'e Expr>) -> SqlResult<Self> {
        let mut exprs = Vec::new();
        let mut types = Vec::new();
        for operand in operands {
            if matches!(operand.kind, ExprKind::Literal(Literal::String(_) | Literal::Null)) {
                exprs.push(operand.clone());
                types.push(None);
                continue;
            }
            let value = evaluator.eval(operand, None)?;
            types.push(value.sql_type());
            exprs.push(if matches!(operand.kind, ExprKind::Literal(_)) {
                operand.clone()
            } else {
                constant(value, operand.position)
            });
        }
        Ok(Self { exprs, types })
    }

    fn with_casts(&self, evaluator: &Evaluator<'_>, casts: &[ImplicitCast]) -> SqlResult<Vec<Self>> {
        let mut converted = Vec::new();
        let mut every = self.exprs.clone();
        let mut changed = 0;
        for (at, own) in self.types.iter().enumerate() {
            let Some(own) = own.map(crate::pg_catalog::type_oid) else {
                continue;
            };
            let mut first = true;
            for cast in casts.iter().filter(|cast| cast.source == own) {
                let ExprKind::Constant { value, .. } = &self.exprs[at].kind else {
                    continue;
                };
                let value = cast.applied(evaluator, value.clone(), self.exprs[at].position)?;
                let replaced = constant(value, self.exprs[at].position);
                if first {
                    every[at] = replaced.clone();
                    changed += 1;
                    first = false;
                }
                let mut exprs = self.exprs.clone();
                exprs[at] = replaced;
                converted.push(Self::typed(exprs));
            }
        }
        if changed > 1 {
            converted.push(Self::typed(every));
        }
        Ok(converted)
    }

    fn typed(exprs: Vec<Expr>) -> Self {
        let types = exprs
            .iter()
            .map(|expr| match &expr.kind {
                ExprKind::Constant { sql_type, .. } => *sql_type,
                _ => None,
            })
            .collect();
        Self { exprs, types }
    }

    fn best(&self, candidates: &[OperatorCandidate]) -> Overload {
        best_overload(candidates.iter().map(|candidate| candidate.types.as_slice()), &self.types)
    }

    fn type_names(&self) -> Vec<String> {
        self.types
            .iter()
            .map(|own| own.map_or_else(|| "unknown".to_owned(), SqlType::name))
            .collect()
    }

    fn written(&self, symbol: &str) -> String {
        match self.type_names().as_slice() {
            [operand] => format!("{symbol} {operand}"),
            [left, right] => format!("{left} {symbol} {right}"),
            _ => symbol.to_owned(),
        }
    }
}

fn not_unique(operands: &Operands, symbol: &str) -> SqlError {
    SqlError::new(
        SqlState::AMBIGUOUS_FUNCTION,
        format!("operator is not unique: {}", operands.written(symbol)),
    )
    .with_hint("Could not choose a best candidate operator. You might need to add explicit type casts.")
}

fn literal_at(arguments: &[Expr], at: usize) -> SqlResult<&str> {
    match arguments.get(at).map(|argument| &argument.kind) {
        Some(ExprKind::Literal(Literal::String(text))) => Ok(text),
        _ => Err(SqlError::new(SqlState::INTERNAL_ERROR, "a user operator call lost its parts")),
    }
}

/// Runs [`OPERATOR_CHOICE`]: the operator whose types fit the operands best.
pub(crate) fn chosen_operator(evaluator: &Evaluator<'_>, arguments: &[Expr]) -> SqlResult<Value> {
    let symbol = literal_at(arguments, 0)?;
    let candidates = unpacked_operators(literal_at(arguments, 1)?);
    let casts = unpacked_casts(literal_at(arguments, 2)?);
    let position = arguments[0].position;
    let operands = Operands::evaluated(evaluator, arguments.iter().skip(3))?;
    let run = |operands: Operands, at: usize| {
        let candidate = &candidates[at];
        evaluator.eval(&call(&candidate.function, candidate.routine, operands.exprs, position), None)
    };
    match operands.best(&candidates) {
        Overload::Chosen(at, _) => return run(operands, at),
        Overload::Tied => return Err(not_unique(&operands, symbol)),
        Overload::Missing => {}
    }
    for cast in operands.with_casts(evaluator, &casts)? {
        if let Overload::Chosen(at, _) = cast.best(&candidates) {
            return run(cast, at);
        }
    }
    if crate::operator_functions::has_symbol(symbol, operands.exprs.len()) {
        let values: Vec<Value> =
            operands.exprs.iter().map(|operand| evaluator.eval(operand, None)).collect::<SqlResult<_>>()?;
        if let Some(answer) = crate::operator_functions::by_symbol(evaluator, symbol, &values) {
            return answer;
        }
    }
    Err(SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("operator does not exist: {}", operands.written(symbol)),
    )
    .with_hint("No operator matches the given name and argument types. You might need to add explicit type casts."))
}

fn takes_no_such_types(error: &SqlError) -> bool {
    error.state() == SqlState::UNDEFINED_FUNCTION
        || error.state() == SqlState::DATATYPE_MISMATCH
        || error.state() == SqlState::CANNOT_COERCE
}

fn with_operands(original: &Expr, operands: Vec<Expr>) -> Expr {
    let mut replaced = original.clone();
    for (child, operand) in children_mut(&mut replaced).into_iter().zip(operands) {
        *child = operand;
    }
    replaced
}

/// Runs [`BUILT_IN_CHOICE`]: a user operator made for exactly the operands' types when one of
/// them is a user or extension type, then the built-in function or operator, and where that
/// takes no such operands, a user operator or the implicit casts.
pub(crate) fn built_in_or_user(evaluator: &Evaluator<'_>, arguments: &[Expr]) -> SqlResult<Value> {
    let symbol = literal_at(arguments, 0)?;
    let candidates = unpacked_operators(literal_at(arguments, 1)?);
    let casts = unpacked_casts(literal_at(arguments, 2)?);
    let Some(original) = arguments.get(3) else {
        return Err(SqlError::new(SqlState::INTERNAL_ERROR, "a user operator call lost its parts"));
    };
    let operands = Operands::evaluated(evaluator, children(original))?;
    let run = |operands: Operands, at: usize| {
        let candidate = &candidates[at];
        evaluator.eval(
            &call(&candidate.function, candidate.routine, operands.exprs, original.position),
            None,
        )
    };
    let user_typed = operands.types.iter().any(|own| matches!(own, Some(SqlType::Defined(_))));
    let best = operands.best(&candidates);
    if let (true, Overload::Chosen(at, true)) = (user_typed, best) {
        return run(operands, at);
    }
    let failure = match evaluator.eval(&with_operands(original, operands.exprs.clone()), None) {
        Err(error) if takes_no_such_types(&error) => error,
        answered => return answered,
    };
    match best {
        Overload::Chosen(at, _) => return run(operands, at),
        Overload::Tied => return Err(not_unique(&operands, symbol)),
        Overload::Missing => {}
    }
    for cast in operands.with_casts(evaluator, &casts)? {
        if let Overload::Chosen(at, _) = cast.best(&candidates) {
            return run(cast, at);
        }
        match evaluator.eval(&with_operands(original, cast.exprs), None) {
            Err(error) if takes_no_such_types(&error) => {}
            answered => return answered,
        }
    }
    Err(failure)
}

/// `values` with implicit casts applied, in the order a call of a user routine tries them:
/// one value converted at a time, then every value that has a cast.
pub(crate) fn implicitly_cast_values(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    values: &[Value],
) -> SqlResult<Vec<Vec<Value>>> {
    let objects = objects(reader, tables)?;
    let mut tried = Vec::new();
    let mut every = values.to_vec();
    let mut changed = 0;
    for (at, value) in values.iter().enumerate() {
        let Some(own) = value.sql_type().map(|own| crate::pg_catalog::type_oid(own).to_string()) else {
            continue;
        };
        let mut first = true;
        for cast in objects.implicit_casts().filter(|cast| cast.source == own) {
            let converted = cast_value(reader, tables, cast, value.clone())?;
            if first {
                every[at] = converted.clone();
                changed += 1;
                first = false;
            }
            let mut one = values.to_vec();
            one[at] = converted;
            tried.push(one);
        }
    }
    if changed > 1 {
        tried.push(every);
    }
    Ok(tried)
}

fn cast_value(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    cast: &StoredCast,
    value: Value,
) -> SqlResult<Value> {
    if cast.method != "f" {
        return converted(value, cast.target.parse().unwrap_or(0), &cast.method);
    }
    if crate::routines::resolve(reader, tables, &cast.function)?.is_some() {
        return crate::routines::call_in_row(reader, tables, &cast.function, &[None], vec![value], &[false]);
    }
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    evaluator.eval(&call(&cast.function, false, vec![constant(value, 0)], 0), None)
}

/// `value` as a column of type `target` stores it: through the user cast from its own type
/// that assignments may use, when there is one.
pub(crate) fn assigned(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    value: Value,
    target: SqlType,
) -> SqlResult<Value> {
    let Some(own) = value.sql_type() else {
        return Ok(value);
    };
    if !matches!(own, SqlType::Defined(_)) && !matches!(target, SqlType::Defined(_)) {
        return Ok(value);
    }
    let own = crate::pg_catalog::type_oid(own).to_string();
    let target = crate::pg_catalog::type_oid(target).to_string();
    let objects = objects(reader, tables)?;
    match objects
        .casts
        .iter()
        .find(|cast| cast.source == own && cast.target == target && cast.context != "e")
    {
        Some(cast) => cast_value(reader, tables, cast, value),
        None => Ok(value),
    }
}

/// Whether the value of `expr`, stored in a column of type `target`, may need a user cast.
pub(crate) fn may_need_assignment_cast(
    expr: &Expr,
    target: SqlType,
    column_type: &dyn Fn(&str) -> Option<SqlType>,
) -> bool {
    let user_type = |sql_type: Option<SqlType>| matches!(sql_type, Some(SqlType::Defined(_)));
    match &expr.kind {
        ExprKind::Literal(Literal::String(_) | Literal::Null) => false,
        _ if user_type(Some(target)) => true,
        ExprKind::Cast { sql_type, .. } => user_type(Some(*sql_type)),
        ExprKind::Constant { value, .. } => user_type(value.sql_type()),
        ExprKind::Column { name, .. } => user_type(column_type(name)),
        ExprKind::Function { name, .. } => crate::routines::is_routine_call(name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{Overload, best_overload, fit};
    use crate::types::SqlType;

    #[test]
    fn the_exact_type_wins_then_the_preferred_type_of_its_family() {
        let pick = |overloads: &[&[u32]], actual: &[Option<SqlType>]| best_overload(overloads.iter().copied(), actual);
        assert_eq!(pick(&[&[20], &[23]], &[Some(SqlType::Integer)]), Overload::Chosen(1, true));
        assert_eq!(pick(&[&[1700], &[701]], &[Some(SqlType::Integer)]), Overload::Chosen(1, false));
        assert_eq!(pick(&[&[20], &[1700]], &[Some(SqlType::Integer)]), Overload::Tied);
        assert_eq!(pick(&[&[16], &[25]], &[Some(SqlType::Integer)]), Overload::Missing);
        assert_eq!(
            pick(&[&[23, 25], &[23, 23]], &[Some(SqlType::Integer), None]),
            Overload::Chosen(1, true)
        );
    }

    #[test]
    fn a_wider_number_does_not_fit_a_narrower_parameter() {
        assert_eq!(fit(23, Some(SqlType::BigInt)), None);
        assert!(fit(20, Some(SqlType::Integer)).is_some());
    }
}
