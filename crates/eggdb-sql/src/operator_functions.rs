//! PostgreSQL's operators as values see them: the expression each symbol stands for, the
//! operators its catalog lists beside the ones the grammar knows, and the function behind each
//! one called by its own name, such as `int4eq(1, 1)` or `box_overlap(a, b)`.

use crate::ast::{BinaryOperator, Expr, ExprKind, Literal, UnaryOperator};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::Evaluator;
use crate::pg_catalog::{
    BuiltinOperator, builtin_function, builtin_operators, builtin_operators_written, operand_type_oid, type_oid,
};
use crate::types::{Conversion, SqlType, Value, compare_values, convert};
use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;
use std::sync::OnceLock;

/// The pseudo-types an operator takes values of many types under.
const POLYMORPHIC: [u32; 13] = [2249, 2276, 2277, 2283, 2776, 3500, 3831, 4537, 4538, 5077, 5078, 5079, 5080];
const EXACT: u8 = 3;
const ANY_OF_KIND: u8 = 2;
const UNTYPED: u8 = 1;

pub(crate) fn is_polymorphic(oid: u32) -> bool {
    POLYMORPHIC.contains(&oid)
}

enum Infix {
    Binary(BinaryOperator),
    Like { negated: bool, case_insensitive: bool },
    Function(&'static str),
}

fn infix_form(symbol: &str) -> Option<Infix> {
    let like = |negated, case_insensitive| Infix::Like {
        negated,
        case_insensitive,
    };
    Some(match symbol {
        "~~" => like(false, false),
        "!~~" => like(true, false),
        "~~*" => like(false, true),
        "!~~*" => like(true, true),
        "=" => Infix::Binary(BinaryOperator::Equal),
        "<>" | "!=" => Infix::Binary(BinaryOperator::NotEqual),
        "<" => Infix::Binary(BinaryOperator::Less),
        "<=" => Infix::Binary(BinaryOperator::LessOrEqual),
        ">" => Infix::Binary(BinaryOperator::Greater),
        ">=" => Infix::Binary(BinaryOperator::GreaterOrEqual),
        "+" => Infix::Binary(BinaryOperator::Add),
        "-" => Infix::Binary(BinaryOperator::Subtract),
        "*" => Infix::Binary(BinaryOperator::Multiply),
        "/" => Infix::Binary(BinaryOperator::Divide),
        "%" => Infix::Binary(BinaryOperator::Modulo),
        "^" => Infix::Binary(BinaryOperator::Power),
        "||" => Infix::Binary(BinaryOperator::Concat),
        "~" => Infix::Binary(BinaryOperator::RegexMatch),
        "~*" => Infix::Binary(BinaryOperator::RegexMatchFolded),
        "!~" => Infix::Binary(BinaryOperator::RegexNoMatch),
        "!~*" => Infix::Binary(BinaryOperator::RegexNoMatchFolded),
        "->" => Infix::Binary(BinaryOperator::JsonField),
        "->>" => Infix::Binary(BinaryOperator::JsonFieldText),
        "#>" => Infix::Binary(BinaryOperator::JsonPath),
        "#>>" => Infix::Binary(BinaryOperator::JsonPathText),
        "@>" => Infix::Binary(BinaryOperator::JsonContains),
        "<@" => Infix::Binary(BinaryOperator::JsonContainedIn),
        "?" => Infix::Binary(BinaryOperator::JsonHasKey),
        "?|" => Infix::Binary(BinaryOperator::JsonHasAnyKey),
        "?&" => Infix::Binary(BinaryOperator::JsonHasAllKeys),
        "#-" => Infix::Binary(BinaryOperator::JsonDeletePath),
        "@?" => Infix::Binary(BinaryOperator::JsonPathExists),
        "@@" => Infix::Binary(BinaryOperator::TextSearchMatch),
        "<->" => Infix::Binary(BinaryOperator::VectorL2Distance),
        "<=>" => Infix::Binary(BinaryOperator::VectorCosineDistance),
        "<#>" => Infix::Binary(BinaryOperator::VectorNegativeInnerProduct),
        "<+>" => Infix::Binary(BinaryOperator::VectorL1Distance),
        other => Infix::Function(function_written(other)?),
    })
}

fn function_written(symbol: &str) -> Option<&'static str> {
    crate::ranges::OPERATORS
        .iter()
        .chain(crate::network_types::OPERATORS.iter())
        .chain(crate::geometric_types::OPERATORS.iter())
        .chain(crate::contrib_types::OPERATORS.iter())
        .find(|(written, _)| *written == symbol)
        .map(|(_, function)| *function)
}

fn call_of(name: &str, arguments: Vec<Expr>) -> ExprKind {
    ExprKind::Function {
        name: name.to_owned(),
        arguments,
    }
}

fn symbol_literal(symbol: &str, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::String(symbol.to_owned())),
        position,
    }
}

/// `left symbol right`: the expression the grammar makes of the symbol, or a call that looks
/// the operator up among the users' operators and the rest of PostgreSQL's.
pub(crate) fn infix(symbol: &str, left: Expr, right: Expr) -> Expr {
    let position = left.position;
    let kind = match infix_form(symbol) {
        Some(Infix::Binary(operator)) => ExprKind::Binary(operator, Box::new(left), Box::new(right)),
        Some(Infix::Like {
            negated,
            case_insensitive,
        }) => ExprKind::Like {
            expr: Box::new(left),
            pattern: Box::new(right),
            negated,
            case_insensitive,
        },
        Some(Infix::Function(name)) => call_of(name, vec![left, right]),
        None => looked_up(symbol, left, right),
    };
    Expr { kind, position }
}

/// `left symbol right` as an operator only the catalogs know.
pub(crate) fn looked_up(symbol: &str, left: Expr, right: Expr) -> ExprKind {
    let position = left.position;
    call_of(crate::pg_objects::USER_OPERATOR, vec![symbol_literal(symbol, position), left, right])
}

fn prefix_form(symbol: &str) -> Option<&'static str> {
    Some(match symbol {
        "@" => "abs",
        "|/" => "sqrt",
        "||/" => "cbrt",
        "~" => crate::ranges::INTEGER_NOT,
        "#" => crate::intarray::COUNT_OPERATOR,
        "%%" => crate::hstore_functions::TO_ARRAY_OPERATOR,
        "%#" => crate::hstore_functions::TO_MATRIX_OPERATOR,
        _ => return None,
    })
}

/// `symbol operand`, in the same way as [`infix`].
pub(crate) fn prefix(symbol: &str, operand: Expr, position: usize) -> Expr {
    let kind = match symbol {
        "-" => ExprKind::Unary(UnaryOperator::Minus, Box::new(operand)),
        "+" => ExprKind::Unary(UnaryOperator::Plus, Box::new(operand)),
        other => match prefix_form(other) {
            Some(function) => call_of(function, vec![operand]),
            None => call_of(
                crate::pg_objects::USER_PREFIX_OPERATOR,
                vec![symbol_literal(symbol, position), operand],
            ),
        },
    };
    Expr { kind, position }
}

fn operand_types(operator: &BuiltinOperator) -> Vec<u32> {
    match operator.left {
        0 => vec![operator.right],
        left => vec![left, operator.right],
    }
}

fn fit(operator: &BuiltinOperator, operands: &[Option<SqlType>]) -> Option<u8> {
    fit_types(&operand_types(operator), operands)
}

/// How well arguments of the types `operands` fit the types `wanted`: 0 when only a
/// conversion makes them fit, `None` when there are more or fewer of them.
pub(crate) fn fit_types(wanted: &[u32], operands: &[Option<SqlType>]) -> Option<u8> {
    if wanted.len() != operands.len() {
        return None;
    }
    let of_one = |wanted: u32, own: Option<SqlType>| {
        let Some(own) = own else {
            return UNTYPED;
        };
        let oid = operand_type_oid(type_oid(own));
        match () {
            () if wanted == oid => EXACT,
            () if is_polymorphic(wanted) => ANY_OF_KIND,
            () if matches!(own, SqlType::Text) => UNTYPED,
            () => 0,
        }
    };
    let each: Vec<u8> = wanted.iter().zip(operands).map(|(&wanted, &own)| of_one(wanted, own)).collect();
    let exact = each.contains(&EXACT);
    if !exact && each.contains(&0) {
        return Some(0);
    }
    Some(each.iter().fold(0, |whole: u8, own| whole.saturating_add(*own)))
}

/// The operator of PostgreSQL's own that takes `operands` best.
fn chosen(
    operators: impl Iterator<Item = &'static BuiltinOperator>,
    operands: &[Option<SqlType>],
) -> Option<(&'static BuiltinOperator, u8)> {
    operators
        .filter_map(|operator| fit(operator, operands).map(|fit| (operator, fit)))
        .min_by_key(|&(operator, fit)| (Reverse(fit), Reverse(operator.left == operator.right)))
}

/// Whether PostgreSQL has an operator `symbol` for so many operands.
pub(crate) fn has_symbol(symbol: &str, operands: usize) -> bool {
    builtin_operators_written(symbol).any(|operator| operand_types(operator).len() == operands)
}

fn result_of(operator: &BuiltinOperator, operands: &[Option<SqlType>]) -> Option<SqlType> {
    match is_polymorphic(operator.result) {
        true => operands.iter().flatten().next().copied(),
        false => crate::server_functions::type_numbered(operator.result),
    }
}

/// The type `symbol` answers with for operands of these types.
pub(crate) fn symbol_type(symbol: &str, operands: &[Option<SqlType>]) -> Option<SqlType> {
    let (operator, fit) = chosen(builtin_operators_written(symbol), operands)?;
    if fit == 0 {
        return None;
    }
    result_of(operator, operands)
}

fn by_function() -> &'static HashMap<&'static str, Vec<&'static BuiltinOperator>> {
    static BY_FUNCTION: OnceLock<HashMap<&'static str, Vec<&'static BuiltinOperator>>> = OnceLock::new();
    BY_FUNCTION.get_or_init(|| {
        let mut functions: HashMap<&'static str, Vec<&'static BuiltinOperator>> = HashMap::new();
        for operator in builtin_operators() {
            if let Some(function) = builtin_function(operator.function) {
                functions.entry(function.name).or_default().push(operator);
            }
        }
        functions
    })
}

/// Whether an operator of PostgreSQL's own is answered by a function called `name`.
pub(crate) fn is_function(name: &str) -> bool {
    crate::constraints::current_dialect() == crate::Dialect::PostgreSql && by_function().contains_key(name)
}

/// The type the function behind an operator answers with.
pub(crate) fn result_type(name: &str, operands: &[Option<SqlType>]) -> Option<SqlType> {
    let operators = by_function().get(name)?;
    let (operator, _) = chosen(operators.iter().copied(), operands)?;
    result_of(operator, operands)
}

/// The value as the type `oid`; as it is for a type that takes many.
pub(crate) fn converted(value: &Value, oid: u32) -> SqlResult<Value> {
    match crate::server_functions::type_numbered(oid) {
        Some(sql_type) if !is_polymorphic(oid) => convert(value.clone(), sql_type, Conversion::Explicit),
        _ => Ok(value.clone()),
    }
}

/// Calls the function behind an operator; `None` when `name` is no such function.
pub(crate) fn call(evaluator: &Evaluator<'_>, name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let operators = by_function().get(name)?;
    let types: Vec<Option<SqlType>> = values.iter().map(Value::sql_type).collect();
    let (operator, _) = chosen(operators.iter().copied(), &types)?;
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    let operands: SqlResult<Vec<Value>> =
        operand_types(operator).into_iter().zip(values).map(|(oid, value)| converted(value, oid)).collect();
    Some(operands.and_then(|operands| {
        by_symbol(evaluator, operator.name, &operands).unwrap_or_else(|| Err(missing(operator.name, &operands)))
    }))
}

/// The error for an operator no one defined for these operands.
pub(crate) fn missing(symbol: &str, operands: &[Value]) -> SqlError {
    let written = match operands {
        [only] => format!("{symbol} {}", only.type_name()),
        [left, right] => format!("{} {symbol} {}", left.type_name(), right.type_name()),
        _ => symbol.to_owned(),
    };
    SqlError::new(SqlState::UNDEFINED_FUNCTION, format!("operator does not exist: {written}"))
        .with_hint("No operator matches the given name and argument types. You might need to add explicit type casts.")
}

/// Reads a text beside a value of another type as the type the operator takes there.
fn read_beside(symbol: &str, values: &[Value]) -> SqlResult<Vec<Value>> {
    let [left, right] = values else {
        return Ok(values.to_vec());
    };
    let written = |value: &Value| matches!(value, Value::Text(_));
    let known = |value: &Value| matches!(value, Value::Defined(_) | Value::Array(_));
    if !(written(left) && known(right) || written(right) && known(left)) {
        return Ok(values.to_vec());
    }
    let types = [
        left.sql_type().filter(|_| !written(left)),
        right.sql_type().filter(|_| !written(right)),
    ];
    match chosen(builtin_operators_written(symbol), &types) {
        Some((operator, fit)) if fit >= EXACT => {
            Ok(vec![converted(left, operator.left)?, converted(right, operator.right)?])
        }
        _ => Ok(values.to_vec()),
    }
}

/// The answer of the operators on geometric values, network addresses and text search
/// queries; `None` for operands of other types.
pub(crate) fn of_types(symbol: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if !values.iter().any(|value| matches!(value, Value::Defined(_))) {
        return None;
    }
    crate::geometric_operators::by_symbol(symbol, values)
        .or_else(|| crate::network_types::by_symbol(symbol, values))
        .or_else(|| crate::text_search::query_operator(symbol, values))
}

fn image_order(left: &Value, right: &Value) -> Ordering {
    match left.to_text() == right.to_text() {
        true => Ordering::Equal,
        false => compare_values(left, right).then_with(|| left.to_text().cmp(&right.to_text())),
    }
}

fn ordering_test(symbol: &str) -> Option<(bool, fn(Ordering) -> bool)> {
    Some(match symbol {
        "~<~" => (true, Ordering::is_lt),
        "~<=~" => (true, Ordering::is_le),
        "~>=~" => (true, Ordering::is_ge),
        "~>~" => (true, Ordering::is_gt),
        "*=" => (false, Ordering::is_eq),
        "*<>" => (false, Ordering::is_ne),
        "*<" => (false, Ordering::is_lt),
        "*<=" => (false, Ordering::is_le),
        "*>" => (false, Ordering::is_gt),
        "*>=" => (false, Ordering::is_ge),
        _ => return None,
    })
}

/// An expression that holds a value.
pub(crate) fn constant(value: &Value) -> Expr {
    Expr {
        kind: ExprKind::Constant {
            sql_type: value.sql_type(),
            value: value.clone(),
        },
        position: 0,
    }
}

/// The answer of any of PostgreSQL's operators, by its symbol; `None` when it has none that
/// takes these operands.
pub(crate) fn by_symbol(evaluator: &Evaluator<'_>, symbol: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if values.iter().any(Value::is_null) {
        return has_symbol(symbol, values.len()).then_some(Ok(Value::Null));
    }
    let values = match read_beside(symbol, values) {
        Ok(values) => values,
        Err(error) => return Some(Err(error)),
    };
    if let Some(answer) = of_types(symbol, &values) {
        return Some(answer);
    }
    if let [left, right] = values.as_slice()
        && let Some((bytewise, holds)) = ordering_test(symbol)
    {
        let order = match bytewise {
            true => left.to_text().cmp(&right.to_text()),
            false => image_order(left, right),
        };
        return Some(Ok(Value::Boolean(holds(order))));
    }
    let expr = match (symbol, values.as_slice()) {
        ("^@", [text, start]) => {
            let (text, start) = (text.to_text()?, start.to_text()?);
            return Some(Ok(Value::Boolean(text.starts_with(&start))));
        }
        ("@@@", [left, right]) => infix("@@", constant(left), constant(right)),
        ("@>", [Value::Array(items), item]) if !matches!(item, Value::Array(_)) => {
            let wanted = item.to_text();
            let held = crate::array_dimensions::leaves(items).into_iter().any(|own| own.to_text() == wanted);
            return Some(Ok(Value::Boolean(held)));
        }
        (_, [left, right]) if infix_form(symbol).is_some() => infix(symbol, constant(left), constant(right)),
        (_, [only]) if matches!(symbol, "-" | "+") || prefix_form(symbol).is_some() => prefix(symbol, constant(only), 0),
        _ => return None,
    };
    Some(evaluator.eval(&expr, None))
}

/// Runs an operator only the catalogs know, given as its symbol and its operands.
pub(crate) fn run_looked_up(symbol: &Expr, evaluator: &Evaluator<'_>, operands: &[Value]) -> SqlResult<Value> {
    let ExprKind::Literal(Literal::String(symbol)) = &symbol.kind else {
        return Err(missing("?", operands));
    };
    by_symbol(evaluator, symbol, operands).unwrap_or_else(|| Err(missing(symbol, operands)))
}

#[cfg(test)]
mod tests {
    use super::{by_function, has_symbol, symbol_type};
    use crate::memory_store::MemoryStore;
    use crate::server_view_tests::{one, state};
    use crate::session::Session;
    use crate::types::{DefinedType, SqlType};

    #[test]
    fn a_function_behind_an_operator_is_called_by_its_name() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        for (call, answer) in [
            ("int4eq(1, 1)", "true"),
            ("int4pl(2, 3)", "5"),
            ("int84lt(5, 7)", "true"),
            ("float8mul(1.5, 2)", "3"),
            ("numeric_sub(1.5, 0.25)", "1.25"),
            ("textcat('egg', 'db')", "eggdb"),
            ("textlike('eggdb', 'egg%')", "true"),
            ("texteq('a', 'b')", "false"),
            ("text_pattern_lt('B', 'a')", "true"),
            ("int4um(7)", "-7"),
            ("inetpl('10.0.0.1', 5)", "10.0.0.6"),
            ("box_overlap('(2,2),(0,0)', '(3,3),(1,1)')", "true"),
        ] {
            assert_eq!(one(&mut session, &format!("SELECT ({call})::text")), answer, "{call}");
        }
        assert_eq!(one(&mut session, "SELECT int4pl(1, NULL) IS NULL"), "t");
        assert_eq!(state(&mut session, "SELECT int4pl(2147483647, 1)"), "22003");
        assert_eq!(state(&mut session, "SELECT int4div(1, 0)"), "22012");
    }

    #[test]
    fn operators_outside_the_grammar_answer() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        for (test, answer) in [
            ("'eggdb' ^@ 'egg'", "t"),
            ("'a' ~<~ 'b'", "t"),
            ("'eggdb' ~~ 'egg%'", "t"),
            ("'EGG' !~~* 'egg'", "f"),
            ("ROW(1, 2) *= ROW(1, 2)", "t"),
            ("'cat & dog'::tsquery @> 'cat'::tsquery", "t"),
            ("inet '10.0.0.0/8' >> '10.1.2.3'", "t"),
            ("5 OPERATOR(pg_catalog.&) 4 = 4", "t"),
            ("OPERATOR(pg_catalog.-) 4 = -4", "t"),
            ("point '(0,1)' ?- point '(5,1)'", "t"),
        ] {
            assert_eq!(one(&mut session, &format!("SELECT {test}")), answer, "{test}");
        }
        assert_eq!(one(&mut session, "SELECT ('cat'::tsquery && 'dog'::tsquery)::text"), "'cat' & 'dog'");
        assert_eq!(one(&mut session, "SELECT (!! 'cat'::tsquery)::text"), "!'cat'");
        assert_eq!(one(&mut session, "SELECT (inet '10.0.0.9' - inet '10.0.0.4')::text"), "5");
        assert_eq!(one(&mut session, "SELECT ('a:1'::tsvector || 'b:1'::tsvector)::text"), "'a':1 'b':2");
        assert_eq!(state(&mut session, "SELECT 1 ?# 2"), "42883");
    }

    #[test]
    fn an_operator_has_the_type_the_catalog_gives_it() {
        let tsquery = Some(SqlType::Defined(DefinedType::TSQUERY));
        assert_eq!(symbol_type("&&", &[tsquery, tsquery]), tsquery);
        assert_eq!(symbol_type("+", &[Some(SqlType::Integer), Some(SqlType::BigInt)]), Some(SqlType::BigInt));
        assert!(has_symbol("!!", 1) && !has_symbol("!!", 2));
        assert!(by_function().contains_key("int4eq"));
    }
}
