use super::{Level, Parser};
use crate::ast::{
    AggregateFunction, BinaryOperator, Expr, ExprKind, FromClause, GeneratedTable, InsertSource,
    InsertValue, Literal, Name, Query, Select, SelectItem, SetExpr, SubqueryTest, TableFunction,
    TableReference, ValuesList,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::types::SqlType;

const ACCEPTED_COLLATIONS: [&str; 4] = ["default", "C", "POSIX", "ucs_basic"];

fn function(name: &str, arguments: Vec<Expr>, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Function {
            name: name.to_owned(),
            arguments,
        },
        position,
    }
}

fn ordered(argument: Expr, order: Vec<crate::ast::OrderItem>) -> Expr {
    if order.is_empty() {
        argument
    } else {
        crate::aggregate::ordered_arguments(argument, order)
    }
}

fn ts_stat_weights(text: &str) -> SqlResult<Option<String>> {
    let mut letters: Vec<char> = Vec::new();
    for letter in text.chars() {
        let upper = letter.to_ascii_uppercase();
        if !matches!(upper, 'A'..='D') {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                format!("unrecognized weight: \"{letter}\""),
            ));
        }
        if !letters.contains(&upper) {
            letters.push(upper);
        }
    }
    if letters.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        letters
            .iter()
            .map(|letter| format!("'{letter}'"))
            .collect::<Vec<_>>()
            .join(", "),
    ))
}

enum EarlierSubscripts {
    None,
    Elements(Vec<Expr>),
    Ranges(Vec<Expr>),
}

impl Parser<'_> {
    /// PostgreSQL's `ts_stat('query'[, 'weights'])` in `FROM` (D1259's follow-up, D1268,
    /// D1308): each lexeme of the `tsvector` the query's first column holds, with `ndoc` the
    /// rows holding it and `nentry` its occurrences, as a derived table over
    /// `unnest(tsvector)`; with weights, only positions of those weights count.
    pub(super) fn ts_stat(&mut self) -> SqlResult<TableReference> {
        let position = self.position();
        self.at += 1;
        self.expect(&TokenKind::LeftParen)?;
        let query = match self.peek_kind() {
            TokenKind::String(text) => text.trim().trim_end_matches(';').to_owned(),
            _ => {
                return Err(SqlError::syntax(
                    "ts_stat takes its query as a string literal",
                    position,
                ));
            }
        };
        self.at += 1;
        let weights = if self.take(&TokenKind::Comma) {
            let weights_position = self.position();
            let TokenKind::String(text) = self.peek_kind() else {
                return Err(SqlError::syntax(
                    "ts_stat takes its weights as a string literal",
                    weights_position,
                ));
            };
            let weights = ts_stat_weights(text).map_err(|error| error.at(weights_position))?;
            self.at += 1;
            weights
        } else {
            None
        };
        self.expect(&TokenKind::RightParen)?;
        let alias = if self.take_word("as") || self.at_bare_alias() {
            self.name()?.text
        } else {
            "ts_stat".to_owned()
        };
        let alias = alias.replace('"', "\"\"");
        let text = match weights {
            None => format!(
                "(SELECT ts_stat_u.lexeme AS word, CAST(count(*) AS integer) AS ndoc, \
                 CAST(sum(coalesce(cardinality(ts_stat_u.positions), 1)) AS integer) AS nentry \
                 FROM ({query}) AS ts_stat_q(ts_stat_v) CROSS JOIN LATERAL unnest(ts_stat_q.ts_stat_v) AS ts_stat_u \
                 GROUP BY ts_stat_u.lexeme) AS \"{alias}\""
            ),
            Some(weights) => format!(
                "(SELECT ts_stat_m.lexeme AS word, CAST(count(*) AS integer) AS ndoc, \
                 CAST(sum(ts_stat_m.matched) AS integer) AS nentry \
                 FROM (SELECT ts_stat_u.lexeme, \
                 (SELECT count(*) FROM unnest(ts_stat_u.weights) AS ts_stat_w(letter) WHERE ts_stat_w.letter IN ({weights})) AS matched \
                 FROM ({query}) AS ts_stat_q(ts_stat_v) CROSS JOIN LATERAL unnest(ts_stat_q.ts_stat_v) AS ts_stat_u) AS ts_stat_m \
                 WHERE ts_stat_m.matched > 0 GROUP BY ts_stat_m.lexeme) AS \"{alias}\""
            ),
        };
        let tokens = crate::lexer::tokenize_in(&text, self.dialect)?;
        let mut parser = Parser::new(&text, &tokens).in_dialect(self.dialect);
        parser.derived_table()
    }

    pub(super) fn prefix_operator_function(&self) -> Option<&'static str> {
        let TokenKind::Operator(symbol) = self.peek_kind() else {
            return None;
        };
        Some(match *symbol {
            "~" => crate::ranges::INTEGER_NOT,
            "%%" => crate::hstore_functions::TO_ARRAY_OPERATOR,
            "%#" => crate::hstore_functions::TO_MATRIX_OPERATOR,
            "#" => crate::intarray::COUNT_OPERATOR,
            _ => return None,
        })
    }

    pub(super) fn regex_operator(&self) -> Option<BinaryOperator> {
        let TokenKind::Operator(symbol) = self.peek_kind() else {
            return None;
        };
        Some(match *symbol {
            "~" => BinaryOperator::RegexMatch,
            "~*" => BinaryOperator::RegexMatchFolded,
            "!~" => BinaryOperator::RegexNoMatch,
            "!~*" => BinaryOperator::RegexNoMatchFolded,
            _ => return None,
        })
    }

    fn identifier_at(&self, ahead: usize) -> Option<&str> {
        match self.peek_kind_at(ahead) {
            TokenKind::Word(word) => Some(word.as_ref()),
            TokenKind::QuotedIdentifier(name) => Some(name.as_str()),
            _ => None,
        }
    }

    pub(super) fn explicit_operator(&mut self, left: Expr) -> SqlResult<Expr> {
        self.at += 1;
        self.expect(&TokenKind::LeftParen)?;
        let schema = match self.identifier_at(0) {
            Some(schema) if self.peek_kind_at(1) == &TokenKind::Dot => {
                let schema = schema.to_owned();
                self.at += 2;
                Some(schema)
            }
            _ => None,
        };
        let TokenKind::Operator(symbol) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let symbol: &str = symbol;
        self.at += 1;
        self.expect(&TokenKind::RightParen)?;
        let comparison = match symbol {
            "=" => Some(BinaryOperator::Equal),
            "<>" | "!=" => Some(BinaryOperator::NotEqual),
            "<" => Some(BinaryOperator::Less),
            "<=" => Some(BinaryOperator::LessOrEqual),
            ">" => Some(BinaryOperator::Greater),
            ">=" => Some(BinaryOperator::GreaterOrEqual),
            _ => None,
        };
        let symbol = symbol.to_owned();
        let elsewhere = schema.is_some_and(|schema| schema != crate::schemas::CATALOG_SCHEMA);
        if let Some(operator) = comparison.filter(|_| !elsewhere)
            && self.at_quantified()
        {
            return self.quantified_comparison(left, operator);
        }
        let right = self.expression_above(Level::Additive)?;
        if elsewhere {
            let position = left.position;
            return Ok(Expr {
                kind: crate::operator_functions::looked_up(&symbol, left, right),
                position,
            });
        }
        Ok(crate::operator_functions::infix(&symbol, left, right))
    }

    /// `OPERATOR(schema.symbol)` where an operand is due: its schema and its symbol.
    pub(super) fn explicit_prefix_operator(&mut self) -> Option<(Option<String>, String)> {
        if !self.is_word("operator") || self.peek_kind_at(1) != &TokenKind::LeftParen {
            return None;
        }
        let (schema, at) = match self.identifier_at(2) {
            Some(schema) if self.peek_kind_at(3) == &TokenKind::Dot => (Some(schema.to_owned()), 4),
            _ => (None, 2),
        };
        let TokenKind::Operator(symbol) = self.peek_kind_at(at) else {
            return None;
        };
        let symbol = (*symbol).to_owned();
        if self.peek_kind_at(at + 1) != &TokenKind::RightParen {
            return None;
        }
        self.at += at + 2;
        Some((schema, symbol))
    }

    pub(super) fn collate(&mut self, expr: Expr) -> SqlResult<Expr> {
        self.at += 1;
        let position = self.position();
        let qualified = self.identifier_at(0).is_some() && self.peek_kind_at(1) == &TokenKind::Dot;
        let schema = if qualified {
            let schema = self.identifier_at(0).unwrap_or_default().to_owned();
            self.at += 2;
            Some(schema)
        } else {
            None
        };
        let Some(name) = self.identifier_at(0).map(str::to_owned) else {
            return Err(self.unexpected());
        };
        self.at += 1;
        let shown = match &schema {
            Some(schema) => format!("{schema}.{name}"),
            None => name.clone(),
        };
        let in_catalog = schema
            .as_deref()
            .is_none_or(|schema| schema == "pg_catalog");
        if in_catalog
            && !ACCEPTED_COLLATIONS.contains(&name.as_str())
            && crate::collations::named(&name).is_some()
        {
            let at = expr.position;
            let literal = Expr {
                kind: ExprKind::Literal(Literal::String(name)),
                position,
            };
            return Ok(function("collate", vec![expr, literal], at));
        }
        let mut known = in_catalog && ACCEPTED_COLLATIONS.contains(&name.as_str());
        if !known
            && schema.as_deref().is_none_or(|schema| schema == "public")
            && let Some(Some(target)) = crate::user_types::user_collation(&name)
        {
            if target != "C" {
                let at = expr.position;
                let literal = Expr {
                    kind: ExprKind::Literal(Literal::String(target)),
                    position,
                };
                return Ok(function("collate", vec![expr, literal], at));
            }
            known = true;
        }
        if !known {
            return Err(SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("collation \"{shown}\" for encoding \"UTF8\" does not exist"),
            )
            .at(position));
        }
        if matches!(expr.kind, ExprKind::Literal(Literal::String(_))) {
            return Ok(expr);
        }
        let at = expr.position;
        Ok(function("collate", vec![expr], at))
    }

    pub(super) fn subscript(&mut self, array: Expr) -> SqlResult<Expr> {
        let position = array.position;
        let (array, earlier) = match array.kind {
            ExprKind::Function { name, arguments }
                if name == "array_subscript" && arguments.len() >= 2 =>
            {
                let mut arguments = arguments.into_iter();
                let base = arguments.next().unwrap_or(Expr {
                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                    position,
                });
                (base, EarlierSubscripts::Elements(arguments.collect()))
            }
            ExprKind::Function { name, arguments }
                if name == "array_slice" && arguments.len() >= 3 =>
            {
                let mut arguments = arguments.into_iter();
                let base = arguments.next().unwrap_or(Expr {
                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                    position,
                });
                (base, EarlierSubscripts::Ranges(arguments.collect()))
            }
            kind => (Expr { kind, position }, EarlierSubscripts::None),
        };
        let one = || Expr {
            kind: ExprKind::Literal(crate::ast::Literal::Integer(1)),
            position,
        };
        let as_ranges = |indexes: Vec<Expr>| -> Vec<Expr> {
            indexes
                .into_iter()
                .flat_map(|index| [one(), index])
                .collect()
        };
        let dimension = 1 + match &earlier {
            EarlierSubscripts::None => 0,
            EarlierSubscripts::Elements(indexes) => indexes.len(),
            EarlierSubscripts::Ranges(bounds) => bounds.len() / 2,
        };
        self.expect(&TokenKind::LeftBracket)?;
        let low = if self.peek_kind() == &TokenKind::Colon {
            None
        } else {
            Some(self.expression()?)
        };
        if !self.take(&TokenKind::Colon) {
            let Some(index) = low else {
                return Err(self.unexpected());
            };
            self.expect(&TokenKind::RightBracket)?;
            return Ok(match earlier {
                EarlierSubscripts::Ranges(mut bounds) => {
                    bounds.extend([one(), index]);
                    function(
                        "array_slice",
                        std::iter::once(array).chain(bounds).collect(),
                        position,
                    )
                }
                EarlierSubscripts::Elements(mut indexes) => {
                    indexes.push(index);
                    function(
                        "array_subscript",
                        std::iter::once(array).chain(indexes).collect(),
                        position,
                    )
                }
                EarlierSubscripts::None => {
                    function("array_subscript", vec![array, index], position)
                }
            });
        }
        let high = if self.peek_kind() == &TokenKind::RightBracket {
            None
        } else {
            Some(self.expression()?)
        };
        self.expect(&TokenKind::RightBracket)?;
        let this_dimension = || Expr {
            kind: ExprKind::Literal(crate::ast::Literal::Integer(dimension as i64)),
            position,
        };
        let low = low.unwrap_or_else(|| {
            function(
                "array_lower",
                vec![array.clone(), this_dimension()],
                position,
            )
        });
        let high = high.unwrap_or_else(|| {
            function(
                "array_upper",
                vec![array.clone(), this_dimension()],
                position,
            )
        });
        let mut bounds = match earlier {
            EarlierSubscripts::None => Vec::new(),
            EarlierSubscripts::Elements(indexes) => as_ranges(indexes),
            EarlierSubscripts::Ranges(bounds) => bounds,
        };
        bounds.extend([low, high]);
        Ok(function(
            "array_slice",
            std::iter::once(array).chain(bounds).collect(),
            position,
        ))
    }

    pub(super) fn array_constructor(&mut self) -> SqlResult<Expr> {
        let position = self.position();
        if self.peek_kind_at(1) == &TokenKind::LeftParen {
            self.at += 1;
            return self.subquery_expression(SubqueryTest::Array, position);
        }
        self.at += 2;
        let mut elements = Vec::new();
        if !self.take(&TokenKind::RightBracket) {
            loop {
                if self.peek_kind() == &TokenKind::LeftBracket {
                    elements.push(self.bracketed_array()?);
                } else {
                    elements.push(self.expression()?);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightBracket)?;
        }
        Ok(function("array_constructor", elements, position))
    }

    fn bracketed_array(&mut self) -> SqlResult<Expr> {
        let position = self.position();
        self.depth += 1;
        if self.depth > super::MAX_NESTING {
            return Err(super::too_deep(position));
        }
        self.expect(&TokenKind::LeftBracket)?;
        let mut elements = Vec::new();
        if !self.take(&TokenKind::RightBracket) {
            loop {
                if self.peek_kind() == &TokenKind::LeftBracket {
                    elements.push(self.bracketed_array()?);
                } else {
                    elements.push(self.expression()?);
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightBracket)?;
        }
        self.depth -= 1;
        Ok(function("array_constructor", elements, position))
    }

    pub(super) fn quantified_expression(
        &mut self,
        left: Expr,
        operator: BinaryOperator,
        all: bool,
    ) -> SqlResult<Expr> {
        let position = left.position;
        let left_is_parameter = self.starts_with_parameter(&left);
        self.expect(&TokenKind::LeftParen)?;
        let array = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        let (left, array) = if left_is_parameter {
            (left, array)
        } else {
            match Self::quantified_list(left, operator, all, array) {
                Ok(listed) => return Ok(listed),
                Err(operands) => *operands,
            }
        };
        let symbol = Expr {
            kind: ExprKind::Literal(Literal::String(operator.symbol().to_owned())),
            position,
        };
        let name = if all { "array_all" } else { "array_any" };
        Ok(function(name, vec![left, array, symbol], position))
    }

    fn starts_with_parameter(&self, expr: &Expr) -> bool {
        let parameter_shaped = matches!(
            expr.kind,
            ExprKind::Literal(_) | ExprKind::Constant { .. } | ExprKind::Cast { .. }
        );
        parameter_shaped
            && self
                .tokens
                .binary_search_by_key(&expr.position, |token| token.start)
                .ok()
                .and_then(|index| self.tokens.get(index))
                .is_some_and(|token| {
                    matches!(
                        token.kind,
                        TokenKind::Parameter(_)
                            | TokenKind::Placeholder
                            | TokenKind::NumberedParameter(_)
                    )
                })
    }

    pub(super) fn at_table_function(&self) -> bool {
        let callable = |ahead: usize| match self.peek_kind_at(ahead) {
            TokenKind::Word(word) => !self.reserved(word),
            TokenKind::QuotedIdentifier(_) => true,
            _ => false,
        };
        (callable(0) && self.peek_kind_at(1) == &TokenKind::LeftParen)
            || (callable(0)
                && self.peek_kind_at(1) == &TokenKind::Dot
                && callable(2)
                && self.peek_kind_at(3) == &TokenKind::LeftParen)
    }

    fn table_function_arguments(
        &self,
        name: &Name,
        positional: Vec<Expr>,
        named: Vec<(Name, Expr)>,
    ) -> SqlResult<Vec<Expr>> {
        match crate::server_functions::parameter_names(&name.text) {
            Some(parameters) => super::placed_arguments(name, &parameters, positional, named),
            None => super::named_arguments(name, positional, named),
        }
    }

    pub(super) fn at_rows_from(&self) -> bool {
        self.is_word("rows")
            && self.is_word_at(1, "from")
            && self.peek_kind_at(2) == &TokenKind::LeftParen
    }

    /// `ROWS FROM (function(...) [AS (column type, ...)], ...) [WITH ORDINALITY] [alias]`.
    pub(super) fn rows_from(&mut self) -> SqlResult<TableReference> {
        let position = self.position();
        self.at += 2;
        self.expect(&TokenKind::LeftParen)?;
        let mut together = Vec::new();
        loop {
            let start = self.position();
            if !self.at_table_function() {
                return Err(self.unexpected());
            }
            let reference = self.table_function()?;
            match reference.generated.map(|generated| *generated) {
                Some(GeneratedTable::Function(function))
                    if reference.alias.is_none() && !function.ordinality =>
                {
                    if function.together.is_empty() {
                        together.push(function);
                    } else {
                        together.extend(function.together);
                    }
                }
                _ => {
                    return Err(SqlError::syntax(
                        "a function of ROWS FROM takes no alias or WITH ORDINALITY of its own",
                        start,
                    ));
                }
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        self.functions_together(together, position)
    }

    /// The table of functions that run in lock-step, with what follows them: `WITH ORDINALITY`,
    /// an alias and the names of its columns.
    fn functions_together(
        &mut self,
        together: Vec<TableFunction>,
        position: usize,
    ) -> SqlResult<TableReference> {
        let ordinality = self.is_word("with") && self.is_word_at(1, "ordinality");
        if ordinality {
            self.at += 2;
        }
        let alias = if self.take_word("as") || self.at_bare_alias() {
            Some(self.name()?.text)
        } else {
            None
        };
        let column_names = if alias.is_some() && self.peek_kind() == &TokenKind::LeftParen {
            self.name_list()?
        } else {
            Vec::new()
        };
        let first = together
            .first()
            .map(|function| crate::schemas::base_name(&function.name).to_owned())
            .unwrap_or_default();
        Ok(TableReference {
            name: Name {
                text: alias.clone().unwrap_or(first),
                position,
            },
            alias,
            derived: None,
            generated: Some(Box::new(GeneratedTable::Function(TableFunction {
                name: crate::set_returning::ROWS_FROM.to_owned(),
                arguments: Vec::new(),
                ordinality,
                column_names,
                column_types: Vec::new(),
                together,
                position,
            }))),
            only: false,
            partition_selection: None,
            system_time: None,
        })
    }

    /// The rows of `VALUES` in an `INSERT`. A single row that calls a set-returning function
    /// gives as many rows as the function does, so it becomes a `SELECT`.
    pub(super) fn inserted_rows(&self, rows: Vec<Vec<InsertValue>>) -> InsertSource {
        if self.postgresql() {
            crate::set_returning::inserted_rows(rows)
        } else {
            InsertSource::Values(rows)
        }
    }

    pub(super) fn table_function(&mut self) -> SqlResult<TableReference> {
        let position = self.position();
        let schema = if self.peek_kind_at(1) == &TokenKind::Dot {
            let schema = self.name()?;
            self.at += 1;
            Some(schema.text)
        } else {
            None
        };
        let mut name = self.name()?;
        match schema.as_deref() {
            None | Some(crate::schemas::CATALOG_SCHEMA) => {}
            Some(schema) => {
                name.text = crate::schemas::written_qualified(schema, &name.text);
            }
        }
        self.expect(&TokenKind::LeftParen)?;
        let mut arguments = Vec::new();
        let mut named = Vec::new();
        let populates = crate::sql_json::POPULATE.contains(&name.text.as_str());
        if !self.take(&TokenKind::RightParen) {
            loop {
                if let Some(parameter) = self.named_argument_name()? {
                    named.push((parameter, self.expression()?));
                } else {
                    arguments.push(if populates && arguments.is_empty() {
                        self.populate_base()?
                    } else {
                        self.expression()?
                    });
                }
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        if !named.is_empty() {
            arguments = self.table_function_arguments(&name, arguments, named)?;
        }
        if name.text == "unnest" && arguments.len() > 1 {
            let together = arguments
                .into_iter()
                .map(|argument| TableFunction {
                    name: name.text.clone(),
                    position: argument.position,
                    arguments: vec![argument],
                    ordinality: false,
                    column_names: Vec::new(),
                    column_types: Vec::new(),
                    together: Vec::new(),
                })
                .collect();
            return self.functions_together(together, position);
        }
        let ordinality = self.is_word("with") && self.is_word_at(1, "ordinality");
        if ordinality {
            self.at += 2;
        }
        if let Some(overload) = crate::server_functions::overload(&name.text, arguments.len()) {
            name.text = overload.to_owned();
        }
        let to_record = crate::json_to_record::is_to_record(&name.text);
        let mut column_types = Vec::new();
        let alias = if self.take_word("as") || self.at_bare_alias() {
            if self.peek_kind() == &TokenKind::LeftParen {
                None
            } else {
                Some(self.name()?.text)
            }
        } else {
            None
        };
        let literal_path = match arguments.first().map(|argument| &argument.kind) {
            Some(ExprKind::Literal(Literal::String(path))) => Some(path.clone()),
            _ => None,
        };
        let column_names = if to_record && self.peek_kind() == &TokenKind::LeftParen {
            let (names, placeholders) = self.column_definition_list()?;
            arguments.extend(placeholders);
            names
        } else if let Some(path) =
            literal_path.filter(|_| crate::file_readers::reads_files(&name.text))
        {
            let discovered = crate::file_readers::discovered_columns(&name.text, &path)?;
            let mut names = Vec::with_capacity(discovered.len());
            for (column, sql_type) in discovered {
                arguments.push(Expr {
                    kind: ExprKind::Cast {
                        expr: Box::new(Expr {
                            kind: ExprKind::Literal(Literal::Null),
                            position,
                        }),
                        sql_type,
                    },
                    position,
                });
                names.push(Name {
                    text: column,
                    position,
                });
            }
            names
        } else if self.at_column_definition_list() {
            let (names, types) = self.column_definitions()?;
            column_types = types;
            names
        } else if alias.is_some() && self.peek_kind() == &TokenKind::LeftParen {
            self.name_list()?
        } else {
            Vec::new()
        };
        if column_types.is_empty() && crate::server_functions::takes_columns(&name.text) {
            return Err(crate::json_to_record::definition_list_required().at(position));
        }
        Ok(TableReference {
            name: Name {
                text: alias
                    .clone()
                    .unwrap_or_else(|| crate::schemas::base_name(&name.text).to_owned()),
                position,
            },
            alias,
            derived: None,
            generated: Some(Box::new(GeneratedTable::Function(TableFunction {
                name: name.text,
                arguments,
                ordinality,
                column_names,
                column_types,
                together: Vec::new(),
                position,
            }))),
            only: false,
            partition_selection: None,
            system_time: None,
        })
    }

    /// Whether a parenthesis with a name and its type comes next, not only names.
    fn at_column_definition_list(&self) -> bool {
        self.peek_kind() == &TokenKind::LeftParen
            && !matches!(
                self.peek_kind_at(2),
                TokenKind::Comma | TokenKind::RightParen
            )
    }

    fn column_definitions(&mut self) -> SqlResult<(Vec<Name>, Vec<SqlType>)> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names = Vec::new();
        let mut types = Vec::new();
        loop {
            names.push(self.name()?);
            types.push(self.cast_type()?);
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok((names, types))
    }

    fn column_definition_list(&mut self) -> SqlResult<(Vec<Name>, Vec<Expr>)> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names = Vec::new();
        let mut placeholders = Vec::new();
        loop {
            let name = self.name()?;
            let position = name.position;
            let sql_type = self.cast_type()?;
            names.push(name);
            placeholders.push(Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(Expr {
                        kind: ExprKind::Literal(Literal::Null),
                        position,
                    }),
                    sql_type,
                },
                position,
            });
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok((names, placeholders))
    }

    pub(super) fn values_list(&mut self) -> SqlResult<Select> {
        let position = self.position();
        self.at += 1;
        let mut rows: Vec<Vec<Expr>> = Vec::new();
        loop {
            let row_position = self.position();
            if self.mysql() {
                self.expect_word("row")?;
            }
            self.expect(&TokenKind::LeftParen)?;
            if self.is_word("default") {
                return Err(self.not_supported("DEFAULT in a VALUES list outside INSERT"));
            }
            let mut row = vec![self.expression()?];
            while self.take(&TokenKind::Comma) {
                row.push(self.expression()?);
            }
            self.expect(&TokenKind::RightParen)?;
            if rows.first().is_some_and(|first| first.len() != row.len()) {
                return Err(SqlError::syntax(
                    "VALUES lists must all be the same length",
                    row_position,
                ));
            }
            rows.push(row);
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        let label = crate::set_returning::VALUES_LABEL;
        let width = rows.first().map_or(0, Vec::len);
        let column_names = if self.mysql() {
            (0..width)
                .map(|index| Name {
                    text: format!("column_{index}"),
                    position,
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Select {
            distinct: false,
            items: vec![SelectItem::Wildcard {
                qualifier: None,
                position,
            }],
            from: Some(FromClause {
                first: TableReference {
                    name: Name {
                        text: label.to_owned(),
                        position,
                    },
                    alias: Some(label.to_owned()),
                    derived: None,
                    generated: Some(Box::new(GeneratedTable::Values(ValuesList {
                        rows,
                        column_names,
                        position,
                    }))),
                    only: false,
                    partition_selection: None,
                    system_time: None,
                },
                joins: Vec::new(),
            }),
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            source_row_limit: None,
            locking: None,
            grouping_sets: None,
            distinct_on: Vec::new(),
        })
    }

    pub(super) fn values_table(query: &mut Query) -> Option<ValuesList> {
        let bare = query.with.is_empty()
            && query.order_by.is_empty()
            && query.limit.is_none()
            && query.offset.is_none();
        let SetExpr::Select(select) = &mut query.body else {
            return None;
        };
        if !bare || !is_values_select(select) {
            return None;
        }
        let generated = select.from.as_mut()?.first.generated.take()?;
        let GeneratedTable::Values(list) = *generated else {
            return None;
        };
        Some(list)
    }

    /// `COLLATION FOR (value)`: the collation's name, written as an identifier.
    pub(super) fn collation_for(&mut self) -> SqlResult<Expr> {
        let position = self.peek().start;
        self.at += 2;
        self.expect(&TokenKind::LeftParen)?;
        let argument = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        let named = match &argument.kind {
            ExprKind::Function { name, arguments } if name == "collate" => arguments
                .get(1)
                .and_then(|collation| match &collation.kind {
                    ExprKind::Literal(crate::ast::Literal::String(collation)) => {
                        Some(collation.clone())
                    }
                    _ => None,
                }),
            _ => None,
        };
        let kind = match named {
            Some(collation) => ExprKind::Literal(crate::ast::Literal::String(
                crate::pg_keywords::quote_ident(&collation),
            )),
            None => ExprKind::Function {
                name: "pg_collation_for".to_owned(),
                arguments: vec![argument],
            },
        };
        Ok(Expr { kind, position })
    }

    pub(super) fn postgresql_trim(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let internal = if self.take_word("leading") {
            "ltrim"
        } else if self.take_word("trailing") {
            "rtrim"
        } else {
            self.take_word("both");
            "btrim"
        };
        let mut arguments = Vec::with_capacity(2);
        if self.take_word("from") {
            arguments.push(self.expression()?);
            if self.take(&TokenKind::Comma) {
                arguments.push(self.expression()?);
            }
        } else {
            let first = self.expression()?;
            if self.take_word("from") {
                arguments.push(self.expression()?);
                arguments.push(first);
            } else {
                arguments.push(first);
                if self.take(&TokenKind::Comma) {
                    arguments.push(self.expression()?);
                }
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(function(internal, arguments, name.position))
    }

    pub(super) fn postgresql_function(&mut self, name: &Name) -> SqlResult<Option<Expr>> {
        if let Some(built) = self.json_building_call(name)? {
            return Ok(Some(built));
        }
        match name.text.as_str() {
            "position" => self.position_call(name).map(Some),
            "overlay" => self.overlay_call(name).map(Some),
            "row_to_json"
                if self.is_word_at(1, "row") && self.peek_kind_at(2) == &TokenKind::LeftParen =>
            {
                self.row_to_json_call(name).map(Some)
            }
            "json_object_agg" | "jsonb_object_agg" => self.object_agg(name).map(Some),
            text => match AggregateFunction::postgresql_named(text) {
                Some(function) => self.aggregate(name.clone(), function).map(Some),
                None => Ok(None),
            },
        }
    }

    fn position_call(&mut self, name: &Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let wanted = self.expression_above(Level::Other)?;
        self.expect_word("in")?;
        let text = self.expression()?;
        self.expect(&TokenKind::RightParen)?;
        Ok(function("position", vec![text, wanted], name.position))
    }

    fn overlay_call(&mut self, name: &Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let text = self.expression()?;
        let mut arguments = vec![text];
        if self.take_word("placing") {
            arguments.push(self.expression()?);
            self.expect_word("from")?;
            arguments.push(self.expression()?);
            if self.take_word("for") {
                arguments.push(self.expression()?);
            }
        } else {
            while self.take(&TokenKind::Comma) {
                arguments.push(self.expression()?);
            }
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(function("overlay", arguments, name.position))
    }

    fn row_to_json_call(&mut self, name: &Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let row_position = self.position();
        self.at += 1;
        self.expect(&TokenKind::LeftParen)?;
        let mut fields = Vec::new();
        if !self.take(&TokenKind::RightParen) {
            loop {
                fields.push(self.expression()?);
                if !self.take(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RightParen)?;
        }
        let mut arguments = vec![function(
            crate::json_functions::ROW_OBJECT,
            fields,
            row_position,
        )];
        if self.take(&TokenKind::Comma) {
            arguments.push(self.expression()?);
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(function("row_to_json", arguments, name.position))
    }

    fn object_agg(&mut self, name: &Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let distinct = self.take_word("distinct");
        if !distinct {
            self.take_word("all");
        }
        let mut arguments = vec![self.expression()?];
        while self.take(&TokenKind::Comma) {
            arguments.push(self.expression()?);
        }
        let order = if self.take_word("order") {
            self.expect_word("by")?;
            self.order_items()?
        } else {
            Vec::new()
        };
        self.expect(&TokenKind::RightParen)?;
        let Some(aggregate) = AggregateFunction::postgresql_named(&name.text) else {
            return Err(self.unexpected());
        };
        if arguments.len() != 2 {
            let unknown = vec!["unknown"; arguments.len()].join(", ");
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {}({unknown}) does not exist", name.text),
            )
            .with_hint(
                "No function matches the given name and argument types. You might need to add explicit type casts.",
            )
            .at(name.position));
        }
        Ok(Expr {
            kind: ExprKind::Aggregate {
                function: aggregate,
                argument: Some(Box::new(ordered(
                    function("object_agg_arguments", arguments, name.position),
                    order,
                ))),
                distinct,
            },
            position: name.position,
        })
    }

    pub(super) fn string_agg(&mut self, name: Name) -> SqlResult<Expr> {
        self.expect(&TokenKind::LeftParen)?;
        let distinct = self.take_word("distinct");
        if !distinct {
            self.take_word("all");
        }
        let mut arguments = vec![self.expression()?];
        while self.take(&TokenKind::Comma) {
            arguments.push(self.expression()?);
        }
        let order = if self.take_word("order") {
            self.expect_word("by")?;
            self.order_items()?
        } else {
            Vec::new()
        };
        self.expect(&TokenKind::RightParen)?;
        if arguments.len() != 2 {
            let unknown = vec!["unknown"; arguments.len()].join(", ");
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function string_agg({unknown}) does not exist"),
            )
            .with_hint(
                "No function matches the given name and argument types. You might need to add explicit type casts.",
            )
            .at(name.position));
        }
        Ok(Expr {
            kind: ExprKind::Aggregate {
                function: AggregateFunction::StringAgg,
                argument: Some(Box::new(ordered(
                    function("string_agg_arguments", arguments, name.position),
                    order,
                ))),
                distinct,
            },
            position: name.position,
        })
    }

    pub(super) fn postgresql_fetch(&mut self, ordered: bool) -> SqlResult<Expr> {
        let position = self.position();
        self.at += 1;
        if !self.take_word("first") {
            self.expect_word("next")?;
        }
        let count = if self.is_word("row") || self.is_word("rows") {
            Expr {
                kind: ExprKind::Literal(Literal::Integer(1)),
                position,
            }
        } else {
            self.expression()?
        };
        if !self.take_word("rows") {
            self.expect_word("row")?;
        }
        if self.take_word("only") {
            return Ok(count);
        }
        let ties_at = self.position();
        self.expect_word("with")?;
        self.expect_word("ties")?;
        if !ordered {
            return Err(SqlError::syntax(
                "WITH TIES cannot be specified without ORDER BY clause",
                ties_at,
            ));
        }
        Ok(Expr {
            kind: ExprKind::OracleFunction {
                name: "postgresql_fetch_with_ties",
                arguments: vec![count],
            },
            position,
        })
    }
}

fn is_values_select(select: &Select) -> bool {
    let Some(from) = &select.from else {
        return false;
    };
    !select.removes_duplicates()
        && matches!(
            select.items.as_slice(),
            [SelectItem::Wildcard {
                qualifier: None,
                ..
            }]
        )
        && from.joins.is_empty()
        && from.first.name.text == crate::set_returning::VALUES_LABEL
        && matches!(
            from.first.generated.as_deref(),
            Some(GeneratedTable::Values(_))
        )
        && select.filter.is_none()
        && select.group_by.is_empty()
        && select.grouping_sets.is_none()
        && select.having.is_none()
        && select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none()
}
