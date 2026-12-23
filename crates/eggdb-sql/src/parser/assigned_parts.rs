use super::{Parser, joined_dml};
use crate::assigned_parts::{add_assignment, element_step, field_step, null, slice_step};
use crate::ast::{Expr, ExprKind, InsertSource, InsertValue, Name, Query, SelectItem, TableReference};
use crate::error::SqlResult;
use crate::lexer::TokenKind;

const SOURCE_LABEL: &str = "*inserted values*";

/// A column an `INSERT` lists, and the steps that lead to the part of it that gets the value.
pub(super) struct ListedColumn {
    name: Name,
    steps: Vec<Expr>,
}

fn combined(listed: &[ListedColumn], values: Vec<InsertValue>) -> SqlResult<Vec<(Name, InsertValue)>> {
    let mut row = Vec::with_capacity(values.len());
    for (column, value) in listed.iter().zip(values) {
        add_assignment(
            &mut row,
            column.name.clone(),
            column.steps.clone(),
            value,
            null(column.name.position),
        )?;
    }
    Ok(row)
}

fn combined_rows(
    listed: &[ListedColumn],
    rows: Vec<Vec<InsertValue>>,
) -> SqlResult<(Vec<Name>, Vec<Vec<InsertValue>>)> {
    let mut names = Vec::new();
    let mut combined_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let row = combined(listed, row)?;
        if names.is_empty() {
            names = row.iter().map(|(name, _)| name.clone()).collect();
        }
        combined_rows.push(row.into_iter().map(|(_, value)| value).collect());
    }
    Ok((names, combined_rows))
}

impl Parser<'_> {
    fn part_steps(&mut self) -> SqlResult<Vec<Expr>> {
        let mut steps = Vec::new();
        if !self.postgresql() {
            return Ok(steps);
        }
        loop {
            if self.take(&TokenKind::Dot) {
                steps.push(field_step(self.name()?));
                continue;
            }
            let position = self.position();
            if !self.take(&TokenKind::LeftBracket) {
                return Ok(steps);
            }
            let low = if self.peek_kind() == &TokenKind::Colon {
                None
            } else {
                Some(self.expression()?)
            };
            steps.push(match (self.take(&TokenKind::Colon), low) {
                (false, Some(subscript)) => element_step(subscript),
                (false, None) => return Err(self.unexpected()),
                (true, low) => {
                    let high = if self.peek_kind() == &TokenKind::RightBracket {
                        None
                    } else {
                        Some(self.expression()?)
                    };
                    slice_step(low, high, position)
                }
            });
            self.expect(&TokenKind::RightBracket)?;
        }
    }

    /// Parses the rest of `column = value`, or of `column[1].field = value`, in a statement that
    /// changes rows of `table`.
    pub(super) fn assignment_to(
        &mut self,
        column: Name,
        table: &TableReference,
        assignments: &mut Vec<(Name, InsertValue)>,
    ) -> SqlResult<()> {
        let steps = self.part_steps()?;
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        let value = self.insert_value()?;
        let before = Expr {
            position: column.position,
            kind: ExprKind::Column {
                qualifier: Some(joined_dml::label_of(table).to_owned()),
                name: column.text.clone(),
            },
        };
        add_assignment(assignments, column, steps, value, before)
    }

    /// Parses the column list of an `INSERT`, whose entries may name a part of a column.
    pub(super) fn listed_columns(&mut self) -> SqlResult<Vec<ListedColumn>> {
        self.expect(&TokenKind::LeftParen)?;
        let mut listed = Vec::new();
        loop {
            listed.push(ListedColumn {
                name: self.name()?,
                steps: self.part_steps()?,
            });
            if !self.take(&TokenKind::Comma) {
                self.expect(&TokenKind::RightParen)?;
                return Ok(listed);
            }
        }
    }

    /// The columns and values of an `INSERT` whose list is `listed`: values for the parts of one
    /// column become one value for the column.
    pub(super) fn inserted_columns(
        &self,
        listed: Vec<ListedColumn>,
        source: InsertSource,
    ) -> SqlResult<(Vec<Name>, InsertSource)> {
        let plain = |listed: Vec<ListedColumn>| listed.into_iter().map(|column| column.name).collect();
        if listed.iter().all(|column| column.steps.is_empty()) {
            return Ok((plain(listed), source));
        }
        match source {
            InsertSource::Values(rows) => {
                if rows.iter().any(|row| row.len() != listed.len()) {
                    return Ok((plain(listed), InsertSource::Values(rows)));
                }
                let (names, rows) = combined_rows(&listed, rows)?;
                Ok((names, InsertSource::Values(rows)))
            }
            InsertSource::Query(query) => {
                let (names, query) = self.combined_query(&listed, *query)?;
                Ok((names, InsertSource::Query(Box::new(query))))
            }
            InsertSource::DefaultValues => Ok((plain(listed), InsertSource::DefaultValues)),
        }
    }

    /// The columns and values of a `MERGE`'s `INSERT`.
    pub(super) fn merge_inserted_columns(
        listed: Vec<ListedColumn>,
        values: Vec<InsertValue>,
    ) -> SqlResult<(Vec<Name>, Vec<InsertValue>)> {
        if values.len() != listed.len() || listed.iter().all(|column| column.steps.is_empty()) {
            return Ok((listed.into_iter().map(|column| column.name).collect(), values));
        }
        Ok(combined(&listed, values)?.into_iter().unzip())
    }

    fn combined_query(&self, listed: &[ListedColumn], query: Query) -> SqlResult<(Vec<Name>, Query)> {
        let position = query.position;
        let column_names: Vec<Name> = (1..=listed.len())
            .map(|number| Name {
                text: format!("value {number}"),
                position,
            })
            .collect();
        let values = column_names
            .iter()
            .map(|column| {
                InsertValue::Expr(Expr {
                    kind: ExprKind::Column {
                        qualifier: Some(SOURCE_LABEL.to_owned()),
                        name: column.text.clone(),
                    },
                    position,
                })
            })
            .collect();
        let row = combined(listed, values)?;
        let names = row.iter().map(|(name, _)| name.clone()).collect();
        let items = row
            .into_iter()
            .filter_map(|(name, value)| match value {
                InsertValue::Expr(expr) => Some(SelectItem::Expr {
                    expr,
                    alias: Some(name.text),
                }),
                InsertValue::Default => None,
            })
            .collect();
        let source = self.derived_source(query, SOURCE_LABEL, column_names);
        let mut select = super::merge::every_column_of(source, position);
        select.items = items;
        Ok((names, Query::of_select(select, position)))
    }
}
