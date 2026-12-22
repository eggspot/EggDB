//! Expressions kept in the dialect they were written in, carried through a PostgreSQL statement as
//! `eggdb_expression('<dialect>', '<text>')`: a dump writes the default of a SQL Server column or
//! the check of a MySQL table this way, and `CREATE TABLE` stores the expression it stands for.

use crate::ast::{Expr, ExprKind, Literal};
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};

const CARRIER: &str = "eggdb_expression";

/// The PostgreSQL expression that carries `text`, an expression of `dialect`.
pub(crate) fn carried(dialect: Dialect, text: &str) -> String {
    if dialect == Dialect::PostgreSql {
        return text.to_owned();
    }
    format!(
        "{CARRIER}({}, {})",
        crate::dump::sql_string(dialect.name()),
        crate::dump::sql_string(text)
    )
}

/// The expression that carries `text`, an expression of `dialect`, inside any other statement.
pub(crate) fn carrier(dialect: Dialect, text: &str, position: usize) -> Expr {
    let literal = |text: &str| Expr {
        kind: ExprKind::Literal(Literal::String(text.into())),
        position,
    };
    Expr {
        kind: ExprKind::Function {
            name: CARRIER.to_owned(),
            arguments: vec![literal(dialect.name()), literal(text)],
        },
        position,
    }
}

fn literal_text(argument: &Expr) -> Option<&str> {
    match &argument.kind {
        ExprKind::Literal(Literal::String(text)) => Some(text.as_ref()),
        _ => None,
    }
}

fn parse(text: &str, dialect: Dialect) -> SqlResult<Expr> {
    let tokens = crate::lexer::tokenize_in(text, dialect)?;
    let mut parser = crate::parser::Parser::new(text, &tokens).in_dialect(dialect);
    let expr = parser.expression()?;
    if !parser.at_end() {
        return Err(SqlError::syntax("the expression does not end where its text does", 0));
    }
    Ok(expr)
}

/// The expression, text and dialect `expr` carries, when it is a carrier.
pub(crate) fn unwrapped(expr: &Expr) -> SqlResult<Option<(Expr, String, Dialect)>> {
    let ExprKind::Function { name, arguments } = &expr.kind else {
        return Ok(None);
    };
    if name != CARRIER {
        return Ok(None);
    }
    let [dialect, text] = arguments.as_slice() else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("{CARRIER} takes a dialect and the text of an expression"),
        )
        .at(expr.position));
    };
    let (Some(dialect), Some(text)) = (literal_text(dialect).and_then(Dialect::named), literal_text(text)) else {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{CARRIER} takes the name of a dialect and the text of an expression, both as literals"),
        )
        .at(expr.position));
    };
    let carried = parse(text, dialect).map_err(|error| error.at(expr.position))?;
    Ok(Some((carried, text.to_owned(), dialect)))
}
