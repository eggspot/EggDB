use super::Parser;
use crate::ast::{
    AggregateFunction, Expr, ExprKind, Literal, Name, Subquery, SubqueryState, SubqueryTest,
};
use crate::error::SqlResult;
use crate::lexer::TokenKind;
use crate::type_functions::{JSON_PRESENT_ARRAY, JSON_PRESENT_OBJECT};
use crate::types::SqlType;

/// PostgreSQL's names for the JSON aggregates that leave NULLs out or refuse a name twice.
const VARIANTS: [(&str, &str, bool, bool); 8] = [
    ("json_agg_strict", "json_agg", true, false),
    ("jsonb_agg_strict", "jsonb_agg", true, false),
    ("json_object_agg_strict", "json_object_agg", true, false),
    ("jsonb_object_agg_strict", "jsonb_object_agg", true, false),
    ("json_object_agg_unique", "json_object_agg", false, true),
    ("jsonb_object_agg_unique", "jsonb_object_agg", false, true),
    (
        "json_object_agg_unique_strict",
        "json_object_agg",
        true,
        true,
    ),
    (
        "jsonb_object_agg_unique_strict",
        "jsonb_object_agg",
        true,
        true,
    ),
];

fn call(name: &str, arguments: Vec<Expr>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: name.to_owned(),
            arguments,
        },
        position,
    }
}

fn cast(expr: Expr, sql_type: Option<SqlType>) -> Expr {
    match sql_type {
        Some(sql_type) if sql_type != SqlType::Json => Expr {
            position: expr.position,
            kind: ExprKind::Cast {
                expr: Box::new(expr),
                sql_type,
            },
        },
        _ => expr,
    }
}

fn refusing_repeated_names(object: Expr, unique: bool) -> Expr {
    let position = object.position;
    match unique {
        true => crate::sql_json_constructors::json_call(object, true, position),
        false => object,
    }
}

struct Clauses {
    absent: bool,
    unique: bool,
    returning: Option<SqlType>,
}

impl Parser<'_> {
    /// The calls that build JSON with clauses of their own: `JSON_OBJECT`, `JSON_ARRAY`,
    /// `JSON_OBJECTAGG`, `JSON_ARRAYAGG` and the strict and unique aggregates.
    pub(super) fn json_building_call(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        if self.peek_kind() != &TokenKind::LeftParen {
            return Ok(None);
        }
        let position = name.position;
        if let Some((_, plain, strict, unique)) =
            VARIANTS.iter().find(|(written, ..)| *written == name.text)
        {
            let binary = plain.starts_with("jsonb");
            let built = match *unique {
                true => plain.replace("jsonb", "json"),
                false => (*plain).to_owned(),
            };
            let aggregate = self.json_aggregate(&built, position)?;
            let object = self.json_aggregate_clauses(aggregate, *strict)?;
            let object = refusing_repeated_names(object, *unique);
            return Ok(Some(if binary && *unique {
                cast(object, Some(SqlType::Jsonb))
            } else {
                object
            }));
        }
        match name.text.as_str() {
            "json_object" => self.json_object(position).map(Some),
            "json_array" => self.json_array(position).map(Some),
            "json_objectagg" => {
                self.at += 1;
                let (key, value) = self.json_member()?;
                let clauses = self.json_clauses(false, true)?;
                self.expect(&TokenKind::RightParen)?;
                let aggregate = Expr {
                    kind: ExprKind::Aggregate {
                        function: AggregateFunction::JsonObjectAgg,
                        argument: Some(Box::new(call(
                            "object_agg_arguments",
                            vec![key, value],
                            position,
                        ))),
                        distinct: false,
                    },
                    position,
                };
                let object = self.json_aggregate_clauses(aggregate, clauses.absent)?;
                Ok(Some(cast(
                    refusing_repeated_names(object, clauses.unique),
                    clauses.returning,
                )))
            }
            "json_arrayagg" => {
                self.at += 1;
                let value = self.expression()?;
                self.json_format()?;
                let argument = self.aggregate_order(value)?;
                let clauses = self.json_clauses(true, false)?;
                self.expect(&TokenKind::RightParen)?;
                let aggregate = Expr {
                    kind: ExprKind::Aggregate {
                        function: AggregateFunction::JsonAgg,
                        argument: Some(Box::new(argument)),
                        distinct: false,
                    },
                    position,
                };
                let array = self.json_aggregate_clauses(aggregate, clauses.absent)?;
                Ok(Some(cast(array, clauses.returning)))
            }
            _ => Ok(None),
        }
    }

    fn json_aggregate(&mut self, plain: &str, position: usize) -> SqlResult<Expr> {
        let name = Name {
            text: plain.to_owned(),
            position,
        };
        match self.postgresql_function(&name)? {
            Some(expr) => Ok(expr),
            None => Err(self.unexpected()),
        }
    }

    /// The `FILTER` and `OVER` after a JSON aggregate, with NULLs left out when `strict`.
    fn json_aggregate_clauses(&mut self, aggregate: Expr, strict: bool) -> SqlResult<Expr> {
        let position = aggregate.position;
        let present = match &aggregate.kind {
            ExprKind::Aggregate {
                argument: Some(argument),
                ..
            } if strict => {
                let value = crate::aggregate::member_value(argument);
                Some(Expr {
                    kind: ExprKind::IsNull {
                        expr: Box::new(value.clone()),
                        negated: true,
                    },
                    position,
                })
            }
            _ => None,
        };
        self.filtered_clauses(aggregate, present)
    }

    fn json_format(&mut self) -> SqlResult<()> {
        if self.is_word("format") && self.is_word_at(1, "json") {
            self.at += 2;
            if self.take_word("encoding") {
                self.expect_word("utf8")?;
            }
        }
        Ok(())
    }

    /// `[KEY] name VALUE value` or `name : value`.
    fn json_member(&mut self) -> SqlResult<(Expr, Expr)> {
        if self.is_word("key")
            && !matches!(self.peek_kind_at(1), TokenKind::Colon | TokenKind::Dot)
            && !self.is_word_at(1, "value")
        {
            self.at += 1;
        }
        let key = self.expression()?;
        if !self.take(&TokenKind::Colon) {
            self.expect_word("value")?;
        }
        let value = self.expression()?;
        self.json_format()?;
        Ok((key, value))
    }

    fn json_clauses(&mut self, absent: bool, object: bool) -> SqlResult<Clauses> {
        let mut clauses = Clauses {
            absent,
            unique: false,
            returning: None,
        };
        for (word, absent) in [("absent", true), ("null", false)] {
            if self.is_word(word) && self.is_word_at(1, "on") && self.is_word_at(2, "null") {
                self.at += 3;
                clauses.absent = absent;
            }
        }
        if object {
            for (word, unique) in [("with", true), ("without", false)] {
                if self.is_word(word) && self.is_word_at(1, "unique") {
                    self.at += 2;
                    self.take_word("keys");
                    clauses.unique = unique;
                }
            }
        }
        if self.take_word("returning") {
            clauses.returning = Some(self.cast_type()?);
            self.json_format()?;
        }
        Ok(clauses)
    }

    fn at_json_clauses(&self) -> bool {
        self.peek_kind() == &TokenKind::RightParen
            || self.is_word("returning")
            || (self.is_word("null") || self.is_word("absent")) && self.is_word_at(1, "on")
    }

    fn json_object(&mut self, position: usize) -> SqlResult<Expr> {
        self.at += 1;
        let mut members = Vec::new();
        if !self.at_json_clauses() {
            let start = self.at;
            let first = self.expression()?;
            if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RightParen) {
                let mut arguments = vec![first];
                while self.take(&TokenKind::Comma) {
                    arguments.push(self.expression()?);
                }
                self.expect(&TokenKind::RightParen)?;
                return Ok(call("json_object", arguments, position));
            }
            self.at = start;
            loop {
                let (key, value) = self.json_member()?;
                members.extend([key, value]);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let clauses = self.json_clauses(false, true)?;
        self.expect(&TokenKind::RightParen)?;
        let name = if clauses.absent {
            JSON_PRESENT_OBJECT
        } else {
            "json_build_object"
        };
        let object = refusing_repeated_names(call(name, members, position), clauses.unique);
        Ok(cast(object, clauses.returning))
    }

    fn json_array(&mut self, position: usize) -> SqlResult<Expr> {
        self.at += 1;
        if self.starts_query() {
            return self.json_array_of_query(position);
        }
        let mut values = Vec::new();
        if !self.at_json_clauses() {
            loop {
                values.push(self.expression()?);
                self.json_format()?;
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let clauses = self.json_clauses(true, false)?;
        self.expect(&TokenKind::RightParen)?;
        let name = if clauses.absent {
            JSON_PRESENT_ARRAY
        } else {
            "json_build_array"
        };
        Ok(cast(call(name, values, position), clauses.returning))
    }

    /// `JSON_ARRAY(query)`: the values of the query's one column.
    fn json_array_of_query(&mut self, position: usize) -> SqlResult<Expr> {
        self.count_query()?;
        let query = self.nested_query()?;
        self.json_format()?;
        let clauses = self.json_clauses(true, false)?;
        self.expect(&TokenKind::RightParen)?;
        let array = Expr {
            kind: ExprKind::Subquery(Box::new(Subquery {
                test: SubqueryTest::Array,
                query,
                outer_aggregates: Vec::new(),
                state: SubqueryState::Unprepared,
                dialect: self.dialect,
            })),
            position,
        };
        let present = match clauses.absent {
            true => call("array_remove", vec![array, null(position)], position),
            false => array,
        };
        Ok(cast(
            call("to_json", vec![present], position),
            clauses.returning,
        ))
    }
}

fn null(position: usize) -> Expr {
    Expr {
        kind: ExprKind::Literal(Literal::Null),
        position,
    }
}
