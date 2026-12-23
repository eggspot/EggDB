use super::{Parser, merge};
use crate::assigned_rows::{self, ROW_OF_VALUES};
use crate::ast::{
    DerivedTable, Expr, ExprKind, InsertValue, Literal, Name, Query, Select, SelectItem, SetExpr, SubqueryTest,
    TableReference,
};
use crate::error::{SqlError, SqlResult};
use crate::lexer::TokenKind;

const SOURCE_LABEL: &str = "*assigned values*";

fn mismatched_values(position: usize) -> SqlError {
    SqlError::syntax("number of columns does not match number of values", position)
}

fn row_of(values: Vec<Expr>, position: usize) -> SelectItem {
    SelectItem::Expr {
        expr: Expr {
            kind: ExprKind::Function {
                name: ROW_OF_VALUES.to_owned(),
                arguments: values,
            },
            position,
        },
        alias: None,
    }
}

fn refers_to_an_output(expr: &Expr, items: &[SelectItem]) -> bool {
    match &expr.kind {
        ExprKind::Literal(Literal::Integer(_)) => true,
        ExprKind::Column { qualifier: None, name } => items
            .iter()
            .any(|item| matches!(item, SelectItem::Expr { alias: Some(alias), .. } if alias == name)),
        ExprKind::Function { name, .. } => name == crate::grouping_sets::EVERY_PLAIN_ITEM,
        _ => false,
    }
}

fn takes_a_row_in_place(select: &Select) -> bool {
    !select.distinct
        && select.distinct_on.is_empty()
        && !select
            .items
            .iter()
            .any(|item| matches!(item, SelectItem::Wildcard { .. }))
        && !select
            .order_by
            .iter()
            .map(|item| &item.expr)
            .chain(&select.group_by)
            .any(|expr| refers_to_an_output(expr, &select.items))
}

fn leftmost_select(body: &SetExpr) -> &Select {
    match body {
        SetExpr::Select(select) => select,
        SetExpr::Operation(operation) => leftmost_select(&operation.left),
        SetExpr::Query(query) => leftmost_select(&query.body),
    }
}

fn known_width(query: &Query) -> Option<usize> {
    let items = &leftmost_select(&query.body).items;
    let plain = items
        .iter()
        .all(|item| matches!(item, SelectItem::Expr { .. }));
    plain.then_some(items.len())
}

impl Parser<'_> {
    pub(super) fn column_list_assignment(&mut self) -> SqlResult<Vec<(Name, InsertValue)>> {
        if !self.postgresql() && !self.sqlite() && !self.oracle() {
            return Err(self.not_supported("multiple-column assignment"));
        }
        let position = self.position();
        let columns = self.name_list()?;
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        if self.at_subquery() {
            let subquery_position = self.position();
            let mut subquery = self.subquery_expression(SubqueryTest::Scalar, subquery_position)?;
            if columns.len() == 1 {
                return Ok(columns
                    .into_iter()
                    .map(|column| (column, InsertValue::Expr(subquery.clone())))
                    .collect());
            }
            if let ExprKind::Subquery(parsed) = &mut subquery.kind {
                self.select_one_row_value(&mut parsed.query, columns.len(), position)?;
            }
            return Ok(assigned_rows::fields_of(columns, subquery));
        }
        if self.oracle() {
            return Err(self.unexpected());
        }
        if self.postgresql() {
            self.take_word("row");
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut values = vec![self.insert_value()?];
        while self.take(&TokenKind::Comma) {
            values.push(self.insert_value()?);
        }
        self.expect(&TokenKind::RightParen)?;
        if columns.len() != values.len() {
            return Err(if self.sqlite() {
                SqlError::syntax(
                    format!("{} columns assigned {} values", columns.len(), values.len()),
                    position,
                )
            } else {
                mismatched_values(position)
            });
        }
        Ok(columns.into_iter().zip(values).collect())
    }

    fn select_one_row_value(&self, query: &mut Query, width: usize, position: usize) -> SqlResult<()> {
        if known_width(query).is_some_and(|known| known != width) {
            return Err(mismatched_values(position));
        }
        if query.order_by.is_empty()
            && let SetExpr::Select(select) = &mut query.body
            && takes_a_row_in_place(select)
        {
            let values = std::mem::take(&mut select.items)
                .into_iter()
                .filter_map(|item| match item {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    SelectItem::Wildcard { .. } => None,
                })
                .collect();
            select.items = vec![row_of(values, position)];
            return Ok(());
        }
        let column_names: Vec<Name> = (1..=width)
            .map(|number| Name {
                text: format!("value {number}"),
                position,
            })
            .collect();
        let values = column_names
            .iter()
            .map(|column| Expr {
                kind: ExprKind::Column {
                    qualifier: Some(SOURCE_LABEL.to_owned()),
                    name: column.text.clone(),
                },
                position,
            })
            .collect();
        let source = self.derived_source(query.clone(), SOURCE_LABEL, column_names);
        let mut select = merge::every_column_of(source, position);
        select.items = vec![row_of(values, position)];
        *query = Query::of_select(select, position);
        Ok(())
    }

    /// `query` as a table named `label` whose columns are `column_names`.
    pub(super) fn derived_source(&self, query: Query, label: &str, column_names: Vec<Name>) -> TableReference {
        let name = Name {
            text: label.to_owned(),
            position: query.position,
        };
        let mut source = TableReference::named(name, Some(label.to_owned()));
        source.derived = Some(Box::new(DerivedTable {
            query,
            column_names,
            dialect: self.dialect,
            lateral: false,
            hierarchy: None,
            barrier: false,
        }));
        source
    }
}
