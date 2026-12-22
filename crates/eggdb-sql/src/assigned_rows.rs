use crate::ast::{Expr, ExprKind, InsertValue, Literal, Name};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;

pub(crate) const ASSIGNED_FIELD: &str = "*assigned field*";
pub(crate) const ROW_OF_VALUES: &str = "*row of values*";

/// One column of `SET (a, b) = (SELECT ...)`: the position of its value in the row the subquery
/// returns, and the subquery itself for the first column of the list.
pub(crate) struct AssignedField<'e> {
    field: usize,
    pub(crate) row: Option<&'e Expr>,
}

/// The row the latest subquery of a column list returned for the row being updated.
#[derive(Default)]
pub(crate) struct AssignedRow(Option<Value>);

pub(crate) fn fields_of(columns: Vec<Name>, subquery: Expr) -> Vec<(Name, InsertValue)> {
    let position = subquery.position;
    let mut row = Some(subquery);
    columns
        .into_iter()
        .zip(0i64..)
        .map(|(column, field)| {
            let mut arguments = vec![Expr {
                kind: ExprKind::Literal(Literal::Integer(field)),
                position,
            }];
            arguments.extend(row.take());
            let value = InsertValue::Expr(Expr {
                kind: ExprKind::Function {
                    name: ASSIGNED_FIELD.to_owned(),
                    arguments,
                },
                position,
            });
            (column, value)
        })
        .collect()
}

pub(crate) fn assigned_field(value: &InsertValue) -> Option<AssignedField<'_>> {
    let InsertValue::Expr(Expr {
        kind: ExprKind::Function { name, arguments },
        ..
    }) = value
    else {
        return None;
    };
    if name != ASSIGNED_FIELD {
        return None;
    }
    let ExprKind::Literal(Literal::Integer(field)) = &arguments.first()?.kind else {
        return None;
    };
    Some(AssignedField {
        field: usize::try_from(*field).ok()?,
        row: arguments.get(1),
    })
}

impl AssignedRow {
    pub(crate) fn value(
        &mut self,
        assigned: &AssignedField<'_>,
        returned_row: impl FnOnce(&Expr) -> SqlResult<Value>,
    ) -> SqlResult<Value> {
        if let Some(subquery) = assigned.row {
            self.0 = Some(returned_row(subquery)?);
        }
        let found = match &self.0 {
            Some(Value::Null) => Some(Value::Null),
            Some(row) => crate::records::fields_of(row).and_then(|fields| fields.get(assigned.field).cloned()),
            None => None,
        };
        found.ok_or_else(|| {
            SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a column list lost the row its subquery returned",
            )
        })
    }
}
