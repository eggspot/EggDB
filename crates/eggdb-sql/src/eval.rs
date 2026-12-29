mod children;

use crate::arrays::ArrayElement;
use crate::ast::{BinaryOperator, Expr, ExprKind, Literal, TruthTest, UnaryOperator};
use crate::datetime::{self, DateTimeKind, LocalTime};
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::json;
use crate::numeric::Numeric;
use crate::type_affinity::TypeAffinity;
use crate::types::{
    Conversion, SqlType, Value, comparable, compare_values, convert, float_overflow, integer_value,
    out_of_range, parse_input,
};
pub(crate) use children::{children, children_mut};
use std::cmp::Ordering;

const UNKNOWN_TYPE_OID: u32 = 705;

#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    pub(crate) table: &'a TableDefinition,
    pub(crate) label: &'a str,
    pub(crate) offset: usize,
}

pub(crate) struct Sources<'a> {
    pub(crate) list: Vec<Source<'a>>,
    pub(crate) merged: Vec<usize>,
    pub(crate) out_of_reach: Vec<&'a str>,
    pub(crate) star: Vec<usize>,
    pub(crate) merged_names: Vec<MergedNames<'a>>,
    /// The columns `FULL JOIN ... USING` merges, by name, each as what it is made of.
    pub(crate) full_merged: Vec<(String, Expr)>,
}

/// The name `JOIN ... USING (columns) AS label` gives its merged columns, by their places.
#[derive(Clone)]
pub(crate) struct MergedNames<'a> {
    pub(crate) label: &'a str,
    pub(crate) offsets: Vec<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum Scope<'a> {
    Empty,
    One(Source<'a>),
    Many(&'a Sources<'a>),
}

fn missing_column(qualifier: Option<&str>, name: &str, position: usize) -> SqlError {
    let shown = match qualifier {
        Some(qualifier) => format!("{qualifier}.{name}"),
        None => name.to_owned(),
    };
    SqlError::new(
        SqlState::UNDEFINED_COLUMN,
        format!("column \"{shown}\" does not exist"),
    )
    .at(position)
}

fn missing_table(qualifier: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_TABLE,
        format!("missing FROM-clause entry for table \"{qualifier}\""),
    )
    .at(position)
}

impl<'a> Scope<'a> {
    pub(crate) fn empty() -> Scope<'static> {
        Scope::Empty
    }

    pub(crate) fn sources(&self) -> &[Source<'a>] {
        match self {
            Scope::Empty => &[],
            Scope::One(source) => std::slice::from_ref(source),
            Scope::Many(sources) => &sources.list,
        }
    }

    pub(crate) fn width(&self) -> usize {
        self.sources()
            .last()
            .map_or(0, |source| source.offset + source.table.columns.len())
    }

    pub(crate) fn star(&self) -> Vec<usize> {
        match self {
            Scope::Many(sources) => sources.star.clone(),
            _ => (0..self.width())
                .filter(|&offset| !self.is_hidden(offset))
                .collect(),
        }
    }

    fn merged_names(&self) -> &[MergedNames<'a>] {
        match self {
            Scope::Many(sources) => &sources.merged_names,
            _ => &[],
        }
    }

    fn column_name(&self, offset: usize) -> Option<&str> {
        self.source_of(offset)
            .map(|(source, index)| source.table.columns[index].name.as_str())
    }

    /// Every column `label` names, with its place and its name: those of the table with that
    /// label, of a table inside a parenthesized join, or of a `USING` list's alias. Hidden
    /// columns are among them.
    pub(crate) fn labelled_columns(&self, label: &str) -> Option<Vec<(usize, String)>> {
        if let Some(source) = self.sources().iter().find(|source| source.label == label) {
            return Some(
                source
                    .table
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(index, column)| (source.offset + index, column.name.clone()))
                    .collect(),
            );
        }
        if let Some(merged) = self
            .merged_names()
            .iter()
            .find(|merged| merged.label == label)
        {
            return Some(
                merged
                    .offsets
                    .iter()
                    .filter_map(|&offset| Some((offset, self.column_name(offset)?.to_owned())))
                    .collect(),
            );
        }
        let parts: Vec<(usize, String)> = self
            .sources()
            .iter()
            .filter(|source| crate::temp_tables::is_temp_table(&source.table.name))
            .flat_map(|source| {
                source
                    .table
                    .columns
                    .iter()
                    .enumerate()
                    .map(move |(index, column)| (source.offset + index, &column.name))
            })
            .filter_map(|(offset, name)| {
                crate::temp_tables::part_of(name)
                    .filter(|(part, _)| *part == label)
                    .map(|(_, column)| (offset, column.to_owned()))
            })
            .collect();
        (!parts.is_empty()).then_some(parts)
    }

    /// The columns `*` or `qualifier.*` stands for, with the names they give the output.
    pub(crate) fn wildcard_columns(
        &self,
        qualifier: Option<&str>,
        position: usize,
    ) -> SqlResult<Vec<(usize, String)>> {
        let Some(qualifier) = qualifier else {
            return Ok(self
                .star()
                .into_iter()
                .filter_map(|offset| Some((offset, self.column_name(offset)?.to_owned())))
                .collect());
        };
        let part = crate::temp_tables::wildcard_part(qualifier);
        let label = part.unwrap_or(qualifier);
        let columns = self
            .labelled_columns(label)
            .ok_or_else(|| missing_table(label, position))?;
        Ok(match part {
            Some(label) => columns
                .into_iter()
                .filter(|(_, name)| crate::temp_tables::part_of(name).is_none())
                .map(|(offset, name)| (offset, crate::temp_tables::part_column(label, &name)))
                .collect(),
            None => columns
                .into_iter()
                .filter(|(offset, name)| {
                    !crate::temp_tables::is_hidden_column(name)
                        && (!self.is_hidden(*offset) || self.is_part_column(*offset))
                })
                .collect(),
        })
    }

    fn is_part_column(&self, offset: usize) -> bool {
        self.column_name(offset)
            .is_some_and(|name| crate::temp_tables::part_of(name).is_some())
    }

    pub(crate) fn is_hidden(&self, offset: usize) -> bool {
        self.source_of(offset).is_some_and(|(source, index)| {
            let name = &source.table.columns[index].name;
            crate::temp_tables::is_hidden_column(name)
                || crate::invisible_columns::is_invisible(&source.table.name, name)
        })
    }

    pub(crate) fn source_of(&self, offset: usize) -> Option<(&Source<'a>, usize)> {
        self.sources().iter().find_map(|source| {
            offset
                .checked_sub(source.offset)
                .filter(|&index| index < source.table.columns.len())
                .map(|index| (source, index))
        })
    }

    pub(crate) fn column_type(&self, offset: usize) -> Option<SqlType> {
        self.source_of(offset)
            .map(|(source, index)| source.table.columns[index].sql_type)
    }

    pub(crate) fn column(
        &self,
        qualifier: Option<&str>,
        name: &str,
        position: usize,
    ) -> SqlResult<usize> {
        match self {
            Scope::Empty => match qualifier {
                Some(qualifier) => Err(missing_table(qualifier, position)),
                None => Err(missing_column(None, name, position)),
            },
            Scope::One(source) => {
                if let Some(qualifier) = qualifier
                    && qualifier != source.label
                {
                    if let Some(found) =
                        crate::temp_tables::part_index(source.table, qualifier, name, position)
                    {
                        return found.map(|index| source.offset + index);
                    }
                    return Err(missing_table(qualifier, position));
                }
                let index = source
                    .table
                    .column_index(name)
                    .ok_or_else(|| missing_column(qualifier, name, position))?;
                if crate::temp_tables::is_repeated(source.table, name) {
                    return Err(crate::temp_tables::ambiguous(name, position));
                }
                Ok(source.offset + index)
            }
            Scope::Many(sources) => sources.column(qualifier, name, position),
        }
    }
}

impl Sources<'_> {
    fn column(&self, qualifier: Option<&str>, name: &str, position: usize) -> SqlResult<usize> {
        if let Some(qualifier) = qualifier {
            let Some(source) = self.list.iter().find(|source| source.label == qualifier) else {
                if let Some(merged) = self
                    .merged_names
                    .iter()
                    .find(|merged| merged.label == qualifier)
                {
                    let scope = Scope::Many(self);
                    return merged
                        .offsets
                        .iter()
                        .copied()
                        .find(|&offset| scope.column_name(offset) == Some(name))
                        .ok_or_else(|| missing_column(Some(qualifier), name, position));
                }
                if let Some(found) = self.list.iter().find_map(|source| {
                    crate::temp_tables::part_index(source.table, qualifier, name, position)
                        .map(|found| found.map(|index| source.offset + index))
                }) {
                    return found;
                }
                if self.out_of_reach.contains(&qualifier) {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_TABLE,
                        format!("invalid reference to FROM-clause entry for table \"{qualifier}\""),
                    )
                    .with_hint(format!(
                        "There is an entry for table \"{qualifier}\", but it cannot be referenced from this part of the query."
                    ))
                    .at(position));
                }
                return Err(missing_table(qualifier, position));
            };
            let index = source
                .table
                .column_index(name)
                .ok_or_else(|| missing_column(Some(qualifier), name, position))?;
            if crate::temp_tables::is_repeated(source.table, name) {
                return Err(crate::temp_tables::ambiguous(name, position));
            }
            return Ok(source.offset + index);
        }
        let mut found = None;
        for source in &self.list {
            if crate::row_versions::needs_qualifier(source.label) {
                continue;
            }
            let Some(index) = source.table.column_index(name) else {
                continue;
            };
            if crate::temp_tables::is_repeated(source.table, name) {
                return Err(crate::temp_tables::ambiguous(name, position));
            }
            let offset = source.offset + index;
            if self.merged.contains(&offset) {
                continue;
            }
            if found.is_some() {
                return Err(SqlError::new(
                    SqlState::AMBIGUOUS_COLUMN,
                    format!("column reference \"{name}\" is ambiguous"),
                )
                .at(position));
            }
            found = Some(offset);
        }
        found.ok_or_else(|| missing_column(None, name, position))
    }
}

pub(crate) fn first_aggregate(expr: &Expr) -> Option<&Expr> {
    match &expr.kind {
        ExprKind::Aggregate { .. } => Some(expr),
        ExprKind::Literal(_)
        | ExprKind::Column { .. }
        | ExprKind::Slot { .. }
        | ExprKind::SessionValue { .. }
        | ExprKind::CurrentSetting { .. }
        | ExprKind::OuterColumn { .. }
        | ExprKind::Constant { .. } => None,
        ExprKind::Unary(_, operand)
        | ExprKind::IsNull { expr: operand, .. }
        | ExprKind::IsTruth { expr: operand, .. }
        | ExprKind::Cast { expr: operand, .. } => first_aggregate(operand),
        ExprKind::Binary(_, left, right)
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::Like {
            expr: left,
            pattern: right,
            ..
        } => first_aggregate(left).or_else(|| first_aggregate(right)),
        ExprKind::Function { name, .. } if crate::grouping_sets::is_operation(name) => Some(expr),
        _ => children(expr).into_iter().find_map(first_aggregate),
    }
}

pub(crate) fn reject_aggregates(expr: &Expr, clause: &str) -> SqlResult<()> {
    match first_aggregate(expr) {
        Some(found) => Err(SqlError::new(
            SqlState::GROUPING_ERROR,
            format!("aggregate functions are not allowed in {clause}"),
        )
        .at(found.position)),
        None => Ok(()),
    }
}

pub(crate) fn check_columns(expr: &Expr, scope: Scope<'_>) -> SqlResult<()> {
    match &expr.kind {
        ExprKind::Literal(_) => Ok(()),
        ExprKind::Column { qualifier, name } => scope
            .column(qualifier.as_deref(), name, expr.position)
            .map(|_| ()),
        ExprKind::Unary(_, operand)
        | ExprKind::IsNull { expr: operand, .. }
        | ExprKind::IsTruth { expr: operand, .. }
        | ExprKind::Cast { expr: operand, .. } => check_columns(operand, scope),
        ExprKind::Binary(_, left, right)
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::Like {
            expr: left,
            pattern: right,
            ..
        } => {
            check_columns(left, scope)?;
            check_columns(right, scope)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => {
            check_columns(expr, scope)?;
            check_columns(low, scope)?;
            check_columns(high, scope)
        }
        ExprKind::InList { expr, list, .. } => {
            check_columns(expr, scope)?;
            list.iter().try_for_each(|item| check_columns(item, scope))
        }
        ExprKind::And(operands) | ExprKind::Or(operands) => operands
            .iter()
            .try_for_each(|operand| check_columns(operand, scope)),
        ExprKind::Case {
            operand,
            branches,
            otherwise,
        } => {
            if let Some(operand) = operand {
                check_columns(operand, scope)?;
            }
            for (condition, result) in branches {
                check_columns(condition, scope)?;
                check_columns(result, scope)?;
            }
            otherwise
                .as_deref()
                .map_or(Ok(()), |otherwise| check_columns(otherwise, scope))
        }
        ExprKind::Function { name, .. } if name == crate::json_functions::WHOLE_ROW => Ok(()),
        ExprKind::Function { arguments, .. }
        | ExprKind::SqliteFunction { arguments, .. }
        | ExprKind::OracleFunction { arguments, .. }
        | ExprKind::SqlServerFunction { arguments, .. } => arguments
            .iter()
            .try_for_each(|argument| check_columns(argument, scope)),
        ExprKind::Aggregate { argument, .. } => argument
            .as_deref()
            .map_or(Ok(()), |argument| check_columns(argument, scope)),
        ExprKind::Slot { .. }
        | ExprKind::SessionValue { .. }
        | ExprKind::CurrentSetting { .. }
        | ExprKind::OuterColumn { .. }
        | ExprKind::Constant { .. } => Ok(()),
        ExprKind::Subquery(_) => children(expr)
            .into_iter()
            .try_for_each(|child| check_columns(child, scope)),
    }
}

pub(crate) fn output_name(expr: &Expr) -> String {
    let (name, _) = name_and_whether_it_names_a_value(expr);
    name
}

fn name_and_whether_it_names_a_value(expr: &Expr) -> (String, bool) {
    match &expr.kind {
        ExprKind::Function { name, arguments } if name == "regclass_cast" => {
            match arguments.first().map(name_and_whether_it_names_a_value) {
                Some((name, true)) => (name, true),
                _ => ("regclass".to_owned(), false),
            }
        }
        ExprKind::Function { name, .. } if name == "array_constructor" => ("array".into(), true),
        ExprKind::Function { name, arguments } if name == crate::bit_strings::FIT_FUNCTION => {
            match arguments.first().map(name_and_whether_it_names_a_value) {
                Some((name, true)) => (name, true),
                _ => (
                    if crate::bit_strings::fitted_type(arguments)
                        == SqlType::Defined(crate::types::DefinedType::VARBIT)
                    {
                        "varbit"
                    } else {
                        "bit"
                    }
                    .to_owned(),
                    false,
                ),
            }
        }
        ExprKind::Function { name, arguments }
            if name == "array_subscript" || name == "array_slice" || name == "collate" =>
        {
            match arguments.first().map(name_and_whether_it_names_a_value) {
                Some((name, true)) => (name, true),
                _ => ("?column?".into(), false),
            }
        }
        ExprKind::Function { name, arguments } if name == "array_element_cast" => {
            arguments.first().map_or_else(
                || ("?column?".into(), false),
                name_and_whether_it_names_a_value,
            )
        }
        ExprKind::Function { name, .. } if name == "array_any" || name == "array_all" => {
            ("?column?".into(), false)
        }
        ExprKind::Function { name, arguments } if name == crate::window::WINDOW_CALL => {
            (crate::window::function_name(arguments), true)
        }
        ExprKind::Function { name, arguments } if name == crate::records::FIELD_FUNCTION => {
            match arguments.get(1).map(|field| &field.kind) {
                Some(ExprKind::Literal(Literal::String(field))) => (field.clone(), true),
                _ => ("?column?".into(), false),
            }
        }
        ExprKind::Function { name, .. } if name == crate::records::ROW_FUNCTION => {
            ("row".into(), true)
        }
        ExprKind::Function { name, .. } if crate::row_values::is_internal_call(name) => {
            ("?column?".into(), false)
        }
        ExprKind::Function { name, arguments }
            if name == crate::pg_objects::USER_CAST
                || name == crate::user_expressions::BUILT_IN_CHOICE =>
        {
            arguments
                .iter()
                .find(|argument| !matches!(argument.kind, ExprKind::Literal(_)))
                .map_or_else(
                    || ("?column?".into(), false),
                    name_and_whether_it_names_a_value,
                )
        }
        ExprKind::Function { name, .. }
            if name == crate::user_expressions::OPERATOR_CHOICE
                || name == crate::operator_classes::ORDER_LABEL =>
        {
            ("?column?".into(), false)
        }
        ExprKind::Function { name, arguments }
            if name == crate::routines::ROUTINE_CALL
                || name == crate::routines::SET_ROUTINE_CALL
                || name == crate::user_aggregates::FOLD_FUNCTION =>
        {
            (crate::routines::called_name(arguments), true)
        }
        ExprKind::Function { name, .. } if crate::schemas::is_qualified(name) => {
            (crate::schemas::base_name(name).to_owned(), true)
        }
        ExprKind::Function { name, .. }
            if crate::ranges::is_operator_function(name)
                || crate::hstore_functions::is_operator_function(name)
                || crate::contrib_types::is_operator_function(name) =>
        {
            ("?column?".into(), false)
        }
        ExprKind::Function { name, .. } if name == crate::sql_json_constructors::IS_JSON => {
            ("?column?".into(), false)
        }
        ExprKind::Function { name, .. } => (
            crate::sql_json::column_name(name)
                .or_else(|| crate::sql_json_constructors::column_name(name))
                .map_or_else(|| name.clone(), str::to_owned),
            true,
        ),
        ExprKind::Column { name, .. } => (name.clone(), true),
        ExprKind::SessionValue { name, .. }
        | ExprKind::SqliteFunction { name, .. }
        | ExprKind::OracleFunction { name, .. } => ((*name).to_owned(), true),
        ExprKind::CurrentSetting { .. } => ("current_setting".to_owned(), true),
        ExprKind::SqlServerFunction {
            function:
                crate::sqlserver_functions::Function::Convert { .. }
                | crate::sqlserver_functions::Function::TryConvert { .. },
            arguments,
        } => match arguments.first().map(name_and_whether_it_names_a_value) {
            Some((name, true)) => (name, true),
            _ => ("convert".to_owned(), false),
        },
        ExprKind::SqlServerFunction { function, .. } => (function.name().to_owned(), true),
        ExprKind::Aggregate { function, .. } => (function.name().to_owned(), true),
        ExprKind::Cast { expr, sql_type } => match name_and_whether_it_names_a_value(expr) {
            (name, true) => (name, true),
            (_, false) => match sql_type {
                SqlType::Defined(defined) => (
                    crate::user_types::base_type_name(defined.oid)
                        .unwrap_or_else(|| sql_type.internal_name().to_owned()),
                    false,
                ),
                _ => (sql_type.internal_name().to_owned(), false),
            },
        },
        ExprKind::Case { .. } => ("case".into(), false),
        ExprKind::Subquery(subquery) => match crate::subquery::output_column(expr) {
            Some(column)
                if !matches!(
                    subquery.test,
                    crate::ast::SubqueryTest::Scalar | crate::ast::SubqueryTest::Array
                ) =>
            {
                (column.name, false)
            }
            Some(column) => (column.name, true),
            None => ("?column?".into(), false),
        },
        ExprKind::Literal(Literal::Boolean(_)) => ("bool".into(), false),
        _ => ("?column?".into(), false),
    }
}

pub(crate) fn is_unknown_literal(expr: &Expr) -> bool {
    matches!(
        expr.kind,
        ExprKind::Literal(Literal::String(_) | Literal::Decimal(_) | Literal::Null)
    )
}

fn current_setting(name: &str, missing_ok: bool, parsed: Option<&str>) -> SqlResult<Value> {
    use crate::routine_settings::JournalValue;
    match (crate::routine_settings::current_value(name), parsed) {
        (JournalValue::Set(value), _) => Ok(Value::Text(value)),
        (JournalValue::Unchanged, Some(value)) => Ok(Value::Text(value.to_owned())),
        (JournalValue::Unchanged, None) | (JournalValue::Reset, _) => {
            match crate::settings::Settings::default().get(name) {
                Ok(value) => Ok(Value::Text(value)),
                Err(_) if missing_ok => Ok(Value::Null),
                Err(error) => Err(error),
            }
        }
    }
}

pub(crate) struct Evaluator<'a> {
    pub(crate) scope: Scope<'a>,
    pub(crate) row: &'a [Value],
    pub(crate) correlation: Option<&'a crate::subquery::Correlation<'a>>,
}

impl Evaluator<'_> {
    pub(crate) fn eval(&self, expr: &Expr, hint: Option<SqlType>) -> SqlResult<Value> {
        self.eval_unplaced(expr, hint)
            .map_err(|error| error.at_if_unplaced(expr.position))
    }

    fn eval_unplaced(&self, expr: &Expr, hint: Option<SqlType>) -> SqlResult<Value> {
        match &expr.kind {
            ExprKind::Literal(literal) => literal_value(literal, hint),
            ExprKind::SessionValue { name, value }
                if value.is_empty() && *name == "current_schema" =>
            {
                Ok(Value::Null)
            }
            ExprKind::SessionValue { value, .. } => Ok(Value::Text(value.clone())),
            ExprKind::CurrentSetting {
                name,
                missing_ok,
                parsed,
            } => current_setting(name, *missing_ok, parsed.as_deref()),
            ExprKind::Column { qualifier, name } => {
                let index = self
                    .scope
                    .column(qualifier.as_deref(), name, expr.position)?;
                Ok(self.row.get(index).cloned().unwrap_or(Value::Null))
            }
            ExprKind::Unary(operator, operand) => self.unary(*operator, operand, hint),
            ExprKind::And(operands) => {
                let mut result = Some(true);
                for operand in operands {
                    result = and(result, self.boolean(operand, "AND")?);
                    if result == Some(false) {
                        break;
                    }
                }
                Ok(truth_value(result))
            }
            ExprKind::Or(operands) => {
                let mut result = Some(false);
                for operand in operands {
                    result = or(result, self.boolean(operand, "OR")?);
                    if result == Some(true) {
                        break;
                    }
                }
                Ok(truth_value(result))
            }
            ExprKind::Binary(operator, left, right) => self.binary(*operator, left, right),
            ExprKind::IsNull { expr, negated } => {
                Ok(Value::Boolean(self.eval(expr, None)?.is_null() != *negated))
            }
            ExprKind::IsTruth {
                expr,
                test,
                negated,
            } => {
                let value = self.boolean(expr, "IS")?;
                let matched = match test {
                    TruthTest::True => value == Some(true),
                    TruthTest::False => value == Some(false),
                    TruthTest::Unknown => value.is_none(),
                };
                Ok(Value::Boolean(matched != *negated))
            }
            ExprKind::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let (left, right) = self.compared_pair(left, right)?;
                let distinct = match (&left, &right) {
                    (Value::Null, Value::Null) => false,
                    (Value::Null, _) | (_, Value::Null) => true,
                    _ if crate::constraints::current_dialect() == crate::Dialect::Sqlite => {
                        compare_values(&left, &right) != Ordering::Equal
                    }
                    _ => compare_checked(&left, &right, "=")? != Ordering::Equal,
                };
                Ok(Value::Boolean(distinct != *negated))
            }
            ExprKind::Between {
                expr,
                low,
                high,
                negated,
            } => {
                if crate::constraints::current_dialect() == crate::Dialect::Sqlite {
                    let (value, low) = self.compared_pair(expr, low)?;
                    let above = compare_truth(&value, &low, ">=")?;
                    let (value, high) = self.compared_pair(expr, high)?;
                    let below = compare_truth(&value, &high, "<=")?;
                    return Ok(truth_value(not_if(and(above, below), *negated)));
                }
                let (value, low) = self.pair(expr, low)?;
                let high = self.eval(high, self.type_of(&value, expr))?;
                let above = compare_truth(&value, &low, ">=")?;
                let below = compare_truth(&value, &high, "<=")?;
                Ok(truth_value(not_if(and(above, below), *negated)))
            }
            ExprKind::InList {
                expr,
                list,
                negated,
            } => {
                let value = self.eval(expr, None)?;
                let hint = self.type_of(&value, expr);
                let affinity = (crate::constraints::current_dialect() == crate::Dialect::Sqlite)
                    .then(|| self.sqlite_affinity(expr));
                let mut result = Some(false);
                for item in list {
                    let truth = match affinity {
                        Some(affinity) => {
                            let item = (self.eval(item, None)?, None);
                            let (value, item) =
                                crate::type_affinity::compared((value.clone(), affinity), item);
                            compare_truth(&value, &item, "=")?
                        }
                        None => compare_truth(&value, &self.eval(item, hint)?, "=")?,
                    };
                    result = or(result, truth);
                    if result == Some(true) {
                        break;
                    }
                }
                Ok(truth_value(not_if(result, *negated)))
            }
            ExprKind::Like {
                expr,
                pattern,
                negated,
                case_insensitive,
            } => {
                if crate::constraints::current_dialect() == crate::Dialect::Sqlite {
                    let text = self.eval(expr, None)?.to_text();
                    let pattern = self.eval(pattern, None)?.to_text();
                    let (Some(text), Some(pattern)) = (text, pattern) else {
                        return Ok(Value::Null);
                    };
                    let matched = if crate::sqlite_pragmas::active().case_sensitive_like {
                        like(&text, &pattern)?
                    } else {
                        like(&text.to_ascii_lowercase(), &pattern.to_ascii_lowercase())?
                    };
                    return Ok(Value::Boolean(matched != *negated));
                }
                let value = as_text_if_character(self.eval(expr, Some(SqlType::Text))?);
                let pattern = as_text_if_character(self.eval(pattern, Some(SqlType::Text))?);
                let (value, pattern, folded) = crate::citext::like_operands(value, pattern);
                let operator = if *case_insensitive { "~~*" } else { "~~" };
                match (&value, &pattern) {
                    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                    (Value::Text(text), Value::Text(pattern)) => {
                        let matched = if folded {
                            like(&crate::citext::fold(text), &crate::citext::fold(pattern))?
                        } else if *case_insensitive {
                            like(&text.to_lowercase(), &pattern.to_lowercase())?
                        } else {
                            like(text, pattern)?
                        };
                        Ok(Value::Boolean(matched != *negated))
                    }
                    _ => Err(no_operator(operator, &value, &pattern)),
                }
            }
            ExprKind::Cast {
                expr: inner,
                sql_type: SqlType::Double,
            } if matches!(hint, Some(SqlType::Numeric(_)))
                && matches!(inner.kind, ExprKind::Literal(Literal::Decimal(_))) =>
            {
                let ExprKind::Literal(Literal::Decimal(text)) = &inner.kind else {
                    return self.cast(inner, SqlType::Double);
                };
                decimal_constant(text, hint)
            }
            ExprKind::Cast {
                expr: inner,
                sql_type: target @ SqlType::Array(element),
            } if matches!(&inner.kind, ExprKind::Function { name, .. } if name == "array_constructor") => {
                crate::arrays::cast_constructor(self, inner, *element)
                    .unwrap_or_else(|| self.cast(inner, *target))
            }
            ExprKind::Cast { expr, sql_type } => self.cast(expr, *sql_type),
            ExprKind::Case {
                operand,
                branches,
                otherwise,
            } => {
                let operand = match operand {
                    Some(operand) => Some(self.eval(operand, None)?),
                    None => None,
                };
                for (condition, result) in branches {
                    let matched = match &operand {
                        Some(operand) => {
                            let candidate = self.eval(condition, operand.sql_type())?;
                            compare_truth(operand, &candidate, "=")? == Some(true)
                        }
                        None => self.boolean(condition, "CASE/WHEN")? == Some(true),
                    };
                    if matched {
                        return self.eval(result, hint);
                    }
                }
                match otherwise {
                    Some(otherwise) => self.eval(otherwise, hint),
                    None => Ok(Value::Null),
                }
            }
            ExprKind::Function { name, arguments } => self.function(name, arguments),
            ExprKind::SqliteFunction { name, arguments } => {
                let mut values = self.arguments(arguments)?;
                if !COLLATION_KEEPERS.contains(name) {
                    for value in &mut values {
                        if matches!(value, Value::Defined(_)) {
                            *value = crate::collations::without_order(std::mem::replace(
                                value,
                                Value::Null,
                            ));
                        }
                    }
                }
                crate::sqlite_functions::call(name, &values)
            }
            ExprKind::OracleFunction { name, arguments } if *name == "oracle_decode" => {
                self.decode(arguments, hint)
            }
            ExprKind::OracleFunction { name, arguments }
                if *name == crate::oracle_functions::CAST_WITH_DEFAULT
                    || *name == crate::oracle_functions::VALIDATE_CONVERSION =>
            {
                let (
                    Some(value),
                    Some(Expr {
                        kind: ExprKind::Cast { sql_type, .. },
                        ..
                    }),
                ) = (arguments.first(), arguments.last())
                else {
                    return Err(SqlError::not_supported("a malformed conversion call"));
                };
                let converted = self.cast(value, *sql_type);
                if *name == crate::oracle_functions::VALIDATE_CONVERSION {
                    return match converted {
                        Ok(_) => Ok(Value::Integer(1)),
                        Err(error) if error.state().code().starts_with("22") => {
                            Ok(Value::Integer(0))
                        }
                        Err(error) => Err(error),
                    };
                }
                match (converted, arguments.get(1)) {
                    (Err(error), Some(fallback)) if error.state().code().starts_with("22") => {
                        self.cast(fallback, *sql_type)
                    }
                    (outcome, _) => outcome,
                }
            }
            ExprKind::OracleFunction { name, arguments } => {
                let values = self.arguments(arguments)?;
                let declared: Vec<Option<SqlType>> =
                    if matches!(*name, "oracle_concat" | "oracle_to_char")
                        && values.iter().any(|value| {
                            value.sql_type().is_some_and(SqlType::is_datetime)
                                || matches!(value, Value::Interval(_))
                        })
                    {
                        arguments
                            .iter()
                            .map(|argument| self.oracle_declared_type(argument))
                            .collect()
                    } else {
                        Vec::new()
                    };
                crate::oracle_functions::call(name, &values, &declared)
            }
            ExprKind::SqlServerFunction {
                function,
                arguments,
            } => self.sqlserver_function(*function, arguments, hint),
            ExprKind::Slot { index, .. } => {
                Ok(self.row.get(*index).cloned().unwrap_or(Value::Null))
            }
            ExprKind::Aggregate { .. } => Err(SqlError::new(
                SqlState::GROUPING_ERROR,
                "aggregate functions are not allowed here",
            )),
            ExprKind::Subquery(subquery) => crate::subquery::evaluate(self, subquery),
            ExprKind::Constant { value, .. } => Ok(value.clone()),
            ExprKind::OuterColumn { .. } => Err(SqlError::not_supported(
                "a subquery that refers to the outer query here is not supported yet",
            )),
        }
    }

    pub(crate) fn boolean(&self, expr: &Expr, context: &str) -> SqlResult<Option<bool>> {
        match self.eval(expr, Some(SqlType::Boolean))? {
            Value::Null => Ok(None),
            Value::Boolean(flag) => Ok(Some(flag)),
            Value::Double(number)
                if crate::constraints::current_dialect() == crate::Dialect::MySql =>
            {
                Ok(Some(number != 0.0))
            }
            Value::Real(number)
                if crate::constraints::current_dialect() == crate::Dialect::MySql =>
            {
                Ok(Some(number != 0.0))
            }
            Value::SmallInt(number)
                if crate::constraints::current_dialect() == crate::Dialect::MySql =>
            {
                Ok(Some(number != 0))
            }
            Value::Integer(number)
                if crate::constraints::current_dialect() == crate::Dialect::MySql =>
            {
                Ok(Some(number != 0))
            }
            Value::BigInt(number)
                if crate::constraints::current_dialect() == crate::Dialect::MySql =>
            {
                Ok(Some(number != 0))
            }
            other => Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "argument of {context} must be type boolean, not type {}",
                    other.type_name()
                ),
            )
            .at(expr.position)),
        }
    }

    pub(crate) fn pair(&self, left: &Expr, right: &Expr) -> SqlResult<(Value, Value)> {
        if is_unknown_literal(left) && !is_unknown_literal(right) {
            let right_value = self.eval(right, None)?;
            let left = self.eval(left, self.type_of(&right_value, right))?;
            Ok((left, right_value))
        } else {
            let left_value = self.eval(left, None)?;
            let right = self.eval(right, self.type_of(&left_value, left))?;
            Ok((left_value, right))
        }
    }

    /// The affinity SQLite gives an expression: a column's, a cast's or a scalar subquery's.
    fn sqlite_affinity(&self, expr: &Expr) -> Option<TypeAffinity> {
        match &expr.kind {
            ExprKind::Column { .. }
            | ExprKind::Slot { .. }
            | ExprKind::OuterColumn { .. }
            | ExprKind::Subquery(_) => match self.declared_type(expr)? {
                SqlType::Dynamic(affinity) => Some(affinity),
                SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => {
                    Some(TypeAffinity::Integer)
                }
                SqlType::Real | SqlType::Double => Some(TypeAffinity::Real),
                SqlType::Numeric(_) => Some(TypeAffinity::Numeric),
                SqlType::Text | SqlType::Varchar(_) | SqlType::Bpchar(_) => {
                    Some(TypeAffinity::Text)
                }
                _ => None,
            },
            ExprKind::SqliteFunction { name, .. } => crate::type_affinity::affinity_of_cast(name),
            ExprKind::Function { name, arguments } if name == "collate" => {
                self.sqlite_affinity(arguments.first()?)
            }
            _ => None,
        }
    }

    /// The values of two sides that are compared, each as its dialect compares it.
    pub(crate) fn compared_pair(&self, left: &Expr, right: &Expr) -> SqlResult<(Value, Value)> {
        if crate::constraints::current_dialect() != crate::Dialect::Sqlite {
            return self.pair(left, right);
        }
        let left_value = self.eval(left, None)?;
        let right_value = self.eval(right, None)?;
        Ok(crate::type_affinity::compared(
            (left_value, self.sqlite_affinity(left)),
            (right_value, self.sqlite_affinity(right)),
        ))
    }

    fn integer_array_typed(&self, expr: &Expr) -> bool {
        matches!(
            crate::typing::static_type(expr, self.scope),
            Some(SqlType::Array(
                crate::arrays::ArrayElement::Integer
                    | crate::arrays::ArrayElement::SmallInt
                    | crate::arrays::ArrayElement::BigInt
            ))
        )
    }

    pub(crate) fn type_of(&self, value: &Value, expr: &Expr) -> Option<SqlType> {
        if let ExprKind::Slot {
            sql_type: Some(declared),
            ..
        } = &expr.kind
            && !matches!(declared, SqlType::Dynamic(_))
        {
            return value.sql_type().or(Some(*declared));
        }
        if crate::constraints::current_dialect() == crate::Dialect::Sqlite
            && let Some(dynamic @ SqlType::Dynamic(_)) = self.declared_type(expr)
        {
            return Some(dynamic);
        }
        value.sql_type().or_else(|| self.declared_type(expr))
    }

    fn pg_typeof(&self, arguments: &[Expr]) -> SqlResult<Value> {
        let [argument] = arguments else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!(
                    "function pg_typeof({}) does not exist",
                    vec!["unknown"; arguments.len()].join(", ")
                ),
            ));
        };
        let value = self.eval(argument, None)?;
        let oid = match &argument.kind {
            ExprKind::Literal(Literal::String(_)) => UNKNOWN_TYPE_OID,
            _ => crate::typing::static_type(argument, self.scope)
                .or_else(|| self.type_of(&value, argument))
                .map_or(UNKNOWN_TYPE_OID, crate::pg_catalog::type_oid),
        };
        let name = match oid {
            UNKNOWN_TYPE_OID => "unknown".to_owned(),
            oid => crate::pg_catalog::format_type(oid, None),
        };
        Ok(Value::Reg(Box::new(crate::pg_catalog::RegValue {
            kind: crate::pg_catalog::RegKind::Type,
            oid,
            name,
        })))
    }

    pub(crate) fn declared_type(&self, expr: &Expr) -> Option<SqlType> {
        match &expr.kind {
            ExprKind::Column { qualifier, name } => {
                let index = self
                    .scope
                    .column(qualifier.as_deref(), name, expr.position)
                    .ok()?;
                self.scope.column_type(index)
            }
            ExprKind::Slot { sql_type, .. }
            | ExprKind::Constant { sql_type, .. }
            | ExprKind::OuterColumn { sql_type, .. } => *sql_type,
            ExprKind::Subquery(subquery) => crate::subquery::result_type(subquery),
            ExprKind::Cast { sql_type, .. } => Some(crate::user_types::storable_base(*sql_type)),
            ExprKind::SqlServerFunction {
                function:
                    crate::sqlserver_functions::Function::Convert { target, .. }
                    | crate::sqlserver_functions::Function::TryConvert { target, .. },
                ..
            } => Some(target.engine_type()),
            ExprKind::SessionValue { .. } | ExprKind::CurrentSetting { .. } => Some(SqlType::Text),
            ExprKind::Unary(UnaryOperator::Minus | UnaryOperator::Plus, operand) => {
                self.declared_type(operand)
            }
            _ => None,
        }
    }

    fn oracle_timestamp_operands(&self, left: &Expr, right: &Expr) -> bool {
        let fractional = |expr: &Expr| {
            matches!(
                self.oracle_declared_type(expr),
                Some(SqlType::TimestampTz(_) | SqlType::Timestamp(None))
            ) || matches!(
                self.oracle_declared_type(expr),
                Some(SqlType::Timestamp(Some(precision))) if precision > 0
            )
        };
        fractional(left) || fractional(right)
    }

    fn oracle_declared_type(&self, expr: &Expr) -> Option<SqlType> {
        match &expr.kind {
            ExprKind::Function { name, .. } => match name.as_str() {
                "mysql_now" => Some(SqlType::Timestamp(Some(0))),
                "localtimestamp" => Some(SqlType::Timestamp(Some(6))),
                "now" => Some(SqlType::TimestampTz(Some(6))),
                _ => None,
            },
            ExprKind::OracleFunction { .. } => crate::typing::static_type(expr, self.scope),
            _ => self.declared_type(expr),
        }
    }

    fn unary(
        &self,
        operator: UnaryOperator,
        operand: &Expr,
        hint: Option<SqlType>,
    ) -> SqlResult<Value> {
        if operator == UnaryOperator::Not {
            return Ok(truth_value(self.boolean(operand, "NOT")?.map(|flag| !flag)));
        }
        let value = self.eval(operand, hint)?;
        let symbol = if operator == UnaryOperator::Minus {
            "-"
        } else {
            "+"
        };
        if operator == UnaryOperator::Plus {
            return match value.sql_type() {
                None => Ok(Value::Null),
                Some(sql_type) if sql_type.is_numeric() => Ok(value),
                Some(_) => Err(no_prefix_operator(symbol, &value)),
            };
        }
        if let Some(cents) = crate::money::cents_of(&value) {
            return cents.checked_neg().map(crate::money::value).ok_or_else(|| {
                SqlError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "money out of range")
            });
        }
        match value {
            Value::Null => Ok(Value::Null),
            Value::SmallInt(number) => number
                .checked_neg()
                .map(Value::SmallInt)
                .ok_or_else(|| out_of_range(SqlType::SmallInt)),
            Value::Integer(number) => number
                .checked_neg()
                .map(Value::Integer)
                .ok_or_else(|| out_of_range(SqlType::Integer)),
            Value::BigInt(number) => number
                .checked_neg()
                .map(Value::BigInt)
                .ok_or_else(|| out_of_range(SqlType::BigInt)),
            Value::Real(number) => Ok(Value::Real(-number)),
            Value::Double(number) => Ok(Value::Double(-number)),
            Value::Numeric(number) => Ok(Value::Numeric(number.negated())),
            Value::Interval(interval) => interval.negated().map(Value::Interval),
            other => Err(no_prefix_operator(symbol, &other)),
        }
    }

    fn binary(&self, operator: BinaryOperator, left: &Expr, right: &Expr) -> SqlResult<Value> {
        match operator {
            BinaryOperator::Concat => self
                .concatenation(left, right)
                .map(|concatenated| concatenated.value),
            BinaryOperator::Subtract if !is_unknown_literal(left) => {
                let left_value = self.eval(left, None)?;
                let left_type = self.type_of(&left_value, left);
                if left_type == Some(SqlType::Jsonb) {
                    let right_value = self.eval(right, None)?;
                    return crate::json_functions::subtract(&left_value, &right_value);
                }
                if crate::hstore::hstore_of(&left_value).is_some() {
                    let right_value = self.eval(right, Some(SqlType::Text))?;
                    return crate::hstore_functions::subtract(&left_value, &right_value);
                }
                if matches!(left_value, Value::Array(_))
                    && let Some(result) =
                        crate::intarray::arithmetic(operator, &left_value, &self.eval(right, None)?)
                {
                    return result;
                }
                let right_value = self.eval(right, left_type)?;
                if crate::constraints::current_dialect() == crate::Dialect::Oracle
                    && self.oracle_timestamp_operands(left, right)
                    && let Some(difference) =
                        crate::oracle_intervals::timestamp_difference(&left_value, &right_value)
                {
                    return difference;
                }
                arithmetic(operator, &left_value, &right_value)
            }
            BinaryOperator::JsonHasKey
            | BinaryOperator::JsonHasAnyKey
            | BinaryOperator::JsonHasAllKeys => {
                let document = self.eval(left, Some(SqlType::Jsonb))?;
                let keys = self.eval(right, Some(SqlType::Text))?;
                if operator == BinaryOperator::JsonHasKey
                    && let Some(result) = crate::ltree::matches_any(&document, &keys)
                {
                    return result;
                }
                if crate::hstore::hstore_of(&document).is_some() {
                    return crate::hstore_functions::has_key(operator.symbol(), &document, &keys);
                }
                crate::json_functions::has_key(operator.symbol(), &document, &keys)
            }
            BinaryOperator::TextSearchMatch => {
                if !is_unknown_literal(left) {
                    let left_value = self.eval(left, None)?;
                    if matches!(left_value, Value::Array(_))
                        && let Some(result) = crate::intarray::matches_query(
                            &left_value,
                            &self.eval(right, Some(SqlType::Text))?,
                        )
                    {
                        return result;
                    }
                    if matches!(left_value, Value::Jsonb(_)) {
                        let path = self.eval(right, Some(SqlType::Text))?;
                        return crate::json_path::match_operator(&left_value, &path);
                    }
                    let right_value = self.eval(right, self.type_of(&left_value, left))?;
                    return crate::text_search::matches(&left_value, &right_value);
                }
                let (left, right) = self.pair(left, right)?;
                crate::text_search::matches(&left, &right)
            }
            BinaryOperator::JsonPathExists => {
                let document = self.eval(left, Some(SqlType::Jsonb))?;
                let path = self.eval(right, Some(SqlType::Text))?;
                crate::json_path::exists_operator(&document, &path)
            }
            BinaryOperator::VectorL2Distance
            | BinaryOperator::VectorCosineDistance
            | BinaryOperator::VectorNegativeInnerProduct
            | BinaryOperator::VectorL1Distance => {
                let (left, right) = self.pair(left, right)?;
                if let Some(result) = crate::cube::distance(operator, &left, &right) {
                    return result;
                }
                if operator == BinaryOperator::VectorL2Distance
                    && let Some(result) = crate::fuzzy_functions::distance_operator(&left, &right)
                {
                    return result;
                }
                if operator == BinaryOperator::VectorL2Distance
                    && let Some(result) = crate::geometric_types::distance_between(&left, &right)
                {
                    return result;
                }
                crate::vector_functions::operator(operator, &left, &right)
            }
            BinaryOperator::JsonDeletePath => {
                let document = self.eval(left, Some(SqlType::Jsonb))?;
                let path = self.eval(right, Some(SqlType::Text))?;
                crate::json_functions::delete_path(&document, &path)
            }
            BinaryOperator::Equal
            | BinaryOperator::NotEqual
            | BinaryOperator::Less
            | BinaryOperator::LessOrEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterOrEqual => {
                let (left, right) = self.compared_pair(left, right)?;
                Ok(truth_value(compare_truth(
                    &left,
                    &right,
                    operator.symbol(),
                )?))
            }
            BinaryOperator::Divide => {
                let (left_value, right_value) = self.pair(left, right)?;
                if let Some(divided) =
                    self.sqlserver_decimal_division(left, right, &left_value, &right_value)
                {
                    return divided;
                }
                arithmetic(operator, &left_value, &right_value)
            }
            BinaryOperator::Add if !is_unknown_literal(left) && self.integer_array_typed(left) => {
                let left_value = self.eval(left, None)?;
                let right_value = self.eval(right, None)?;
                match crate::intarray::arithmetic(operator, &left_value, &right_value) {
                    Some(result) => result,
                    None => arithmetic(operator, &left_value, &right_value),
                }
            }
            BinaryOperator::Add
            | BinaryOperator::Subtract
            | BinaryOperator::Multiply
            | BinaryOperator::Modulo
            | BinaryOperator::Power => {
                let (left, right) = self.pair(left, right)?;
                if operator == BinaryOperator::Modulo
                    && let Some(result) = crate::fuzzy_functions::similar_operator(&left, &right)
                {
                    return result;
                }
                if matches!(operator, BinaryOperator::Add | BinaryOperator::Subtract)
                    && let Some(result) = crate::log_positions::arithmetic(
                        operator == BinaryOperator::Subtract,
                        &left,
                        &right,
                    )
                {
                    return result;
                }
                arithmetic(operator, &left, &right)
            }
            BinaryOperator::JsonContains | BinaryOperator::JsonContainedIn => {
                let (left, right) = self.pair(left, right)?;
                let contains = operator == BinaryOperator::JsonContains;
                if matches!(left, Value::Defined(_))
                    && let Some(result) = crate::text_search::query_operator(
                        operator.symbol(),
                        &[left.clone(), right.clone()],
                    )
                {
                    return result;
                }
                if let Some(result) = crate::ltree::containment(contains, &left, &right) {
                    return result;
                }
                if let Some(result) = crate::cube::containment(contains, &left, &right) {
                    return result;
                }
                if let Some(result) = crate::seg::containment(contains, &left, &right) {
                    return result;
                }
                if let Some(result) = crate::ranges::multiranges::containment(
                    operator == BinaryOperator::JsonContains,
                    &left,
                    &right,
                ) {
                    return result;
                }
                if let Some(result) = crate::ranges::containment(
                    operator == BinaryOperator::JsonContains,
                    &left,
                    &right,
                ) {
                    return result;
                }
                if let Some(result) = crate::hstore_functions::containment(
                    operator == BinaryOperator::JsonContains,
                    &left,
                    &right,
                ) {
                    return result;
                }
                if let Some(result) = crate::geometric_types::containment(
                    operator == BinaryOperator::JsonContains,
                    &left,
                    &right,
                ) {
                    return result;
                }
                let (container, contained) = if operator == BinaryOperator::JsonContains {
                    (&left, &right)
                } else {
                    (&right, &left)
                };
                match (container, contained) {
                    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                    (Value::Array(have), Value::Array(want)) => {
                        Ok(Value::Boolean(crate::arrays::contains(have, want)))
                    }
                    (Value::Jsonb(have), Value::Jsonb(want)) => {
                        let have = json::parse(have, true)?;
                        let want = json::parse(want, true)?;
                        Ok(Value::Boolean(json::contains(&have.value, &want.value)))
                    }
                    _ => Err(no_operator(operator.symbol(), &left, &right)),
                }
            }
            BinaryOperator::RegexMatch
            | BinaryOperator::RegexMatchFolded
            | BinaryOperator::RegexNoMatch
            | BinaryOperator::RegexNoMatchFolded => {
                let text = self.eval(left, Some(SqlType::Text))?;
                let pattern = self.eval(right, Some(SqlType::Text))?;
                if operator == BinaryOperator::RegexMatch
                    && let Some(result) = crate::ltree::pattern_match(&text, &pattern)
                {
                    return result;
                }
                let (text, pattern, folded) = crate::citext::regex_operands(text, pattern);
                let operator = match operator {
                    BinaryOperator::RegexMatch if folded => BinaryOperator::RegexMatchFolded,
                    BinaryOperator::RegexNoMatch if folded => BinaryOperator::RegexNoMatchFolded,
                    other => other,
                };
                crate::regex::operator(operator, &text, &pattern)
            }
            BinaryOperator::JsonField
            | BinaryOperator::JsonFieldText
            | BinaryOperator::JsonPath
            | BinaryOperator::JsonPathText => {
                let document = self.eval(left, None)?;
                let selector = self.eval(right, Some(SqlType::Text))?;
                if operator == BinaryOperator::JsonField
                    && crate::hstore::hstore_of(&document).is_some()
                {
                    return crate::hstore_functions::fetch(&document, &selector);
                }
                if operator == BinaryOperator::JsonField
                    && crate::contrib_types::of_kind(
                        &document,
                        crate::contrib_types::ContribKind::Cube,
                    )
                    .is_some()
                {
                    let index = self.eval(right, None)?;
                    if let Some(result) = crate::cube::coordinate_operator(&document, &index) {
                        return result;
                    }
                }
                if matches!(
                    operator,
                    BinaryOperator::JsonField | BinaryOperator::JsonFieldText
                ) && let Some(result) = crate::mysql_json::arrow(
                    &document,
                    &selector,
                    operator == BinaryOperator::JsonFieldText,
                ) {
                    return result;
                }
                json_select(operator, &document, &selector)
            }
        }
    }

    fn concatenation(&self, left: &Expr, right: &Expr) -> SqlResult<Concatenated> {
        let (left_operand, right_operand) = self.concatenated(left, right)?;
        let array_operand = left_operand.is_array_typed(left, self.scope)
            || right_operand.is_array_typed(right, self.scope);
        if array_operand {
            return crate::arrays::concatenation(
                self,
                (left, left_operand),
                (right, right_operand),
            );
        }
        if let Some(joined) = crate::hstore_functions::concatenated(
            (&left_operand.value, is_unknown_literal(left)),
            (&right_operand.value, is_unknown_literal(right)),
        ) {
            return joined.map(Concatenated::scalar);
        }
        if let Some(joined) =
            crate::bit_strings::concatenated(&left_operand.value, &right_operand.value)
        {
            return joined.map(Concatenated::scalar);
        }
        if matches!(left_operand.value, Value::Defined(_))
            && let Some(joined) = crate::text_search::query_operator(
                BinaryOperator::Concat.symbol(),
                &[left_operand.value.clone(), right_operand.value.clone()],
            )
        {
            return joined.map(Concatenated::scalar);
        }
        if let Some(joined) = crate::ltree::concatenated(&left_operand.value, &right_operand.value)
        {
            return joined.map(Concatenated::scalar);
        }
        let jsonb_pair = match (&left_operand.value, &right_operand.value) {
            (Value::Jsonb(_), Value::Jsonb(_) | Value::Null) | (Value::Null, Value::Jsonb(_)) => {
                true
            }
            (Value::Jsonb(_), Value::Text(_)) => is_unknown_literal(right),
            (Value::Text(_), Value::Jsonb(_)) => is_unknown_literal(left),
            _ => false,
        };
        if jsonb_pair {
            return crate::json_functions::concatenated(&left_operand.value, &right_operand.value)
                .map(Concatenated::scalar);
        }
        let (left, right) = (left_operand.value, right_operand.value);
        if let Some(joined) = bytes_concatenated(&left, &right) {
            return joined.map(Concatenated::scalar);
        }
        let either_text = matches!(left, Value::Text(_)) || matches!(right, Value::Text(_));
        let either_null = left.is_null() || right.is_null();
        let sqlite = crate::constraints::current_dialect() == crate::Dialect::Sqlite;
        if !either_text && !either_null && !sqlite {
            return Err(no_operator("||", &left, &right));
        }
        if let (Value::Text(left), Value::Text(right)) = (&left, &right) {
            crate::memory::check_value_bytes(left.len().saturating_add(right.len()))?;
        }
        Ok(Concatenated::scalar(
            match (
                concatenation_text(&left, sqlite),
                concatenation_text(&right, sqlite),
            ) {
                (Some(mut left), Some(right)) => {
                    crate::memory::check_value_bytes(left.len().saturating_add(right.len()))?;
                    left.push_str(&right);
                    Value::Text(left)
                }
                _ => Value::Null,
            },
        ))
    }

    fn concatenation_operand(&self, expr: &Expr, hint: Option<SqlType>) -> SqlResult<Concatenated> {
        match &expr.kind {
            ExprKind::Binary(BinaryOperator::Concat, left, right) => self
                .concatenation(left, right)
                .map_err(|error| error.at_if_unplaced(expr.position)),
            _ => self.eval(expr, hint).map(Concatenated::scalar),
        }
    }

    fn concatenated(&self, left: &Expr, right: &Expr) -> SqlResult<(Concatenated, Concatenated)> {
        let bytes_hint = |operand: &Concatenated| {
            if matches!(operand.value, Value::Bytea(_)) {
                Some(SqlType::Bytea)
            } else {
                Some(SqlType::Text)
            }
        };
        let (left, right) = if is_unknown_literal(left) && !is_unknown_literal(right) {
            let right = self.concatenation_operand(right, Some(SqlType::Text))?;
            (self.concatenation_operand(left, bytes_hint(&right))?, right)
        } else {
            let left = self.concatenation_operand(left, Some(SqlType::Text))?;
            let right = self.concatenation_operand(right, bytes_hint(&left))?;
            (left, right)
        };
        Ok((
            left.with_character_as_text(),
            right.with_character_as_text(),
        ))
    }

    fn datetime_function(&self, name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
        let now = datetime::statement_now();
        Some(match (name, values) {
            ("now" | "current_timestamp" | "transaction_timestamp" | "statement_timestamp", []) => {
                Ok(Value::TimestampTz(now))
            }
            ("clock_timestamp", []) => Ok(Value::TimestampTz(now)),
            ("mysql_now", []) => datetime::utc_to_local(now).map(|local| {
                Value::Timestamp(local - local.rem_euclid(datetime::MICROS_PER_SECOND))
            }),
            ("mysql_curtime", []) => datetime::utc_to_local(now).map(|local| {
                let of_day = datetime::time_of_timestamp(local);
                Value::Time(of_day - of_day.rem_euclid(datetime::MICROS_PER_SECOND))
            }),
            ("mysql_utc_now", []) => Ok(Value::Timestamp(
                now - now.rem_euclid(datetime::MICROS_PER_SECOND),
            )),
            ("localtimestamp", []) => datetime::utc_to_local(now).map(Value::Timestamp),
            ("current_date", []) => datetime::utc_to_local(now)
                .map(|local| Value::Date(datetime::timestamp_to_date(local))),
            (
                "extract" | "date_part" | "date_trunc" | "mysql_extract",
                [_, Value::Null] | [Value::Null, _],
            ) => Ok(Value::Null),
            ("mysql_extract", [Value::Text(unit), value]) => {
                crate::mysql_date_parts::extract(unit, value)
            }
            ("mysql_week", [value, mode]) => crate::mysql_date_parts::week(value, mode),
            ("mysql_yearweek", [value, mode]) => crate::mysql_date_parts::year_week(value, mode),
            ("mysql_date_format", [value, format]) => {
                crate::mysql_date_parts::date_format(value, format)
            }
            ("extract" | "date_part", [Value::Text(field), value])
                if infinite_instant(value).is_some() =>
            {
                extract_of_infinity(name, field, value)?
            }
            ("extract" | "date_part", [Value::Text(field), value]) => {
                let (kind, local, offset) = match local_instant(value) {
                    Ok(Some(found)) => found,
                    Ok(None) => return None,
                    Err(error) => return Some(Err(error)),
                };
                let extracted = datetime::extract(field, kind, local, offset);
                if name == "extract" {
                    extracted.map(Value::Numeric)
                } else {
                    extracted.map(|number| Value::Double(number.to_f64()))
                }
            }
            ("date_trunc", [Value::Text(field), Value::Interval(interval)]) => {
                interval.truncate(field).map(Value::Interval)
            }
            ("date_trunc", [Value::Text(_), value]) if infinite_instant(value).is_some() => {
                match value {
                    Value::Date(days) => Ok(Value::TimestampTz(if *days > 0 {
                        datetime::INFINITE_TIMESTAMP
                    } else {
                        datetime::NEGATIVE_INFINITE_TIMESTAMP
                    })),
                    other => Ok(other.clone()),
                }
            }
            ("date_trunc", [Value::Text(field), value]) => {
                let (kind, local, _) = match local_instant(value) {
                    Ok(Some(found)) => found,
                    Ok(None) => return None,
                    Err(error) => return Some(Err(error)),
                };
                let kind = if kind == DateTimeKind::Date {
                    DateTimeKind::TimestampTz
                } else {
                    kind
                };
                datetime::truncate(field, kind, local).and_then(|truncated| {
                    if kind == DateTimeKind::Timestamp {
                        Ok(Value::Timestamp(truncated))
                    } else {
                        datetime::local_to_utc(truncated).map(Value::TimestampTz)
                    }
                })
            }
            _ => return None,
        })
    }

    fn cast(&self, expr: &Expr, target: SqlType) -> SqlResult<Value> {
        match &expr.kind {
            ExprKind::Literal(Literal::String(text))
                if target.is_character()
                    && target != SqlType::Catalog(crate::pg_catalog::CatalogType::NodeTree) =>
            {
                convert(Value::Text(text.clone()), target, Conversion::Explicit)
            }
            ExprKind::Literal(Literal::String(text)) => match oracle_datetime_of(text, target) {
                Some(value) => value,
                None => parse_input(text, target),
            },
            ExprKind::Literal(Literal::Decimal(text)) => decimal_literal(text, target, true),
            _ => {
                let value = self.eval(expr, None)?;
                refuse_infinite_date_without_infinities(&value)?;
                if let Value::Text(text) = &value
                    && let Some(converted) = oracle_datetime_of(text, target)
                {
                    return converted;
                }
                convert(value, target, Conversion::Explicit)
            }
        }
    }

    fn sqlserver_decimal_division(
        &self,
        left: &Expr,
        right: &Expr,
        left_value: &Value,
        right_value: &Value,
    ) -> Option<SqlResult<Value>> {
        let exact = |value: &Value| {
            matches!(
                value,
                Value::Numeric(_) | Value::SmallInt(_) | Value::Integer(_) | Value::BigInt(_)
            )
        };
        if !(matches!(left_value, Value::Numeric(_)) || matches!(right_value, Value::Numeric(_)))
            || !exact(left_value)
            || !exact(right_value)
            || crate::constraints::current_dialect() != crate::Dialect::SqlServer
        {
            return None;
        }
        let declared = |expr: &Expr, value: &Value| {
            crate::sqlserver_numbers::declared_decimal(expr, self.scope)
                .or_else(|| crate::sqlserver_numbers::value_decimal_type(value))
        };
        crate::sqlserver_numbers::divide(
            left_value,
            right_value,
            declared(left, left_value)?,
            declared(right, right_value)?,
        )
    }

    fn declared_scale(&self, expr: &Expr) -> Option<u8> {
        match crate::typing::static_type(expr, self.scope)? {
            SqlType::Timestamp(scale) | SqlType::TimestampTz(scale) | SqlType::Time(scale) => scale,
            _ => None,
        }
    }

    fn sqlserver_function(
        &self,
        function: crate::sqlserver_functions::Function,
        arguments: &[Expr],
        hint: Option<SqlType>,
    ) -> SqlResult<Value> {
        use crate::sqlserver_functions::Function;
        match (function, arguments) {
            (Function::Convert { target, style }, [argument]) => {
                let value = self.eval(argument, None)?;
                let scale = self.declared_scale(argument);
                crate::sqlserver_conversion::convert(value, target, style, scale)
            }
            (Function::TryConvert { target, style }, [argument]) => {
                let value = self.eval(argument, None)?;
                let scale = self.declared_scale(argument);
                crate::sqlserver_conversion::try_convert(value, target, style, scale)
            }
            (function, [first, ..]) if function.needs_declared_type() => {
                let declared = match &first.kind {
                    ExprKind::Literal(_) => None,
                    _ => crate::typing::static_type(first, self.scope),
                };
                let values = self.arguments(arguments)?;
                crate::sqlserver_functions::call_declared(function, &values, declared)
            }
            (Function::IsNull, [first, second]) => {
                let declared = crate::typing::static_type(first, self.scope);
                let value = self.eval(first, hint)?;
                if !value.is_null() {
                    return Ok(value);
                }
                let fallback = self.eval(second, declared.or(hint))?;
                match declared {
                    Some(sql_type) => isnull_fallback(fallback, sql_type),
                    None => Ok(fallback),
                }
            }
            _ => {
                let values = self.arguments(arguments)?;
                crate::sqlserver_functions::call(function, &values)
            }
        }
    }

    fn decode(&self, arguments: &[Expr], hint: Option<SqlType>) -> SqlResult<Value> {
        let Some((subject, rest)) = arguments.split_first() else {
            return Ok(Value::Null);
        };
        let subject = self.eval(subject, None)?;
        let (pairs, otherwise) = rest.as_chunks::<2>();
        for [search, result] in pairs {
            let candidate = self.eval(search, subject.sql_type())?;
            let matched = match (subject.is_null(), candidate.is_null()) {
                (true, true) => true,
                (false, false) => compare_truth(&subject, &candidate, "=")? == Some(true),
                _ => false,
            };
            if matched {
                return self.eval(result, hint);
            }
        }
        match otherwise.first() {
            Some(otherwise) => self.eval(otherwise, hint),
            None => Ok(Value::Null),
        }
    }

    fn oracle_extract(&self, arguments: &[Expr]) -> SqlResult<Value> {
        let [field, source] = arguments else {
            return Err(invalid_extract_field());
        };
        let ExprKind::Literal(Literal::String(field)) = &field.kind else {
            return Err(invalid_extract_field());
        };
        let declared_date = matches!(
            self.oracle_declared_type(source),
            Some(SqlType::Timestamp(Some(0)))
        ) || matches!(&source.kind, ExprKind::Function { name, .. } if name == "mysql_now");
        let value = self.eval(source, None)?;
        if let Value::Interval(interval) = &value {
            let kind = self
                .oracle_declared_type(source)
                .and_then(crate::oracle_intervals::kind_of_type);
            return crate::oracle_intervals::extract(field, *interval, kind)
                .map(Value::Numeric)
                .ok_or_else(invalid_extract_field);
        }
        if infinite_instant(&value).is_some() {
            return Err(crate::oracle_datetime::year_out_of_range());
        }
        let Some((kind, local, offset)) = local_instant(&value)? else {
            return if value.is_null() {
                Ok(Value::Null)
            } else {
                Err(invalid_extract_field())
            };
        };
        let time_of_day = matches!(field.as_str(), "hour" | "minute" | "second");
        let zone = field.starts_with("timezone_");
        if (time_of_day && (declared_date || kind == DateTimeKind::Date))
            || (zone && kind != DateTimeKind::TimestampTz)
        {
            return Err(invalid_extract_field());
        }
        datetime::oracle_extract(field, local, offset)
            .map(Value::Numeric)
            .ok_or_else(invalid_extract_field)
    }

    fn arguments(&self, arguments: &[Expr]) -> SqlResult<Vec<Value>> {
        let mut held = crate::memory::RowBytes::default();
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            let value = self.eval(argument, None)?;
            held.add(&value)?;
            values.push(value);
        }
        Ok(values)
    }

    fn field_selection(&self, arguments: &[Expr]) -> SqlResult<Value> {
        let [record, field] = arguments else {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a field selection lost its field",
            ));
        };
        let ExprKind::Literal(Literal::String(field)) = &field.kind else {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a field selection lost its field",
            ));
        };
        let value = self.eval(record, None)?;
        crate::records::field(&value, field)
    }

    fn function(&self, name: &str, arguments: &[Expr]) -> SqlResult<Value> {
        if let Some(range) = crate::ranges::builtin_named(name) {
            return crate::ranges::construct(self, range.oid, arguments);
        }
        match name {
            crate::aggregate::MYSQL_ANY_VALUE if arguments.len() == 1 => {
                return self.eval(&arguments[0], None);
            }
            crate::records::ROW_FUNCTION => {
                if let Some(error) =
                    crate::row_values::misused(crate::constraints::current_dialect(), arguments)
                {
                    return Err(error);
                }
                return crate::records::construct(self.arguments(arguments)?);
            }
            crate::merge::MERGE_ACTION => {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    "MERGE_ACTION() can only be used in the RETURNING list of a MERGE command",
                ));
            }
            crate::assigned_rows::ROW_OF_VALUES => {
                return crate::records::construct(self.arguments(arguments)?);
            }
            crate::records::FIELD_FUNCTION => return self.field_selection(arguments),
            crate::assigned_parts::ASSIGNED_PART => {
                return crate::assigned_parts::assigned(self, arguments);
            }
            name if crate::row_values::is_internal_call(name) => {
                return crate::row_values::evaluate_internal_call(self, name, arguments);
            }
            crate::triggers::RAISE_FUNCTION => return crate::triggers::raise(self, arguments),
            crate::routines::ROUTINE_CALL => return crate::routines::evaluate(self, arguments),
            "enum_first" | "enum_last" | "enum_range" => {
                return crate::enums::function(self, name, arguments);
            }
            "oracle_extract" => return self.oracle_extract(arguments),
            "array_constructor" => return crate::arrays::construct(self, arguments, None),
            "array_element_cast" => return crate::arrays::element_cast(self, arguments),
            "array_any" => return crate::arrays::quantified(self, arguments, false),
            "array_all" => return crate::arrays::quantified(self, arguments, true),
            "collate" => return crate::string_functions::collated(self, arguments),
            "pg_typeof" => return self.pg_typeof(arguments),
            name if crate::query_functions::is_function(name) => {
                return crate::query_functions::evaluate(self, name, arguments);
            }
            name if crate::sql_json::SCALAR_POPULATE.contains(&name) => {
                return crate::sql_json::populate_scalar(self, name, arguments);
            }
            name if crate::hstore_functions::is_populate(name) => {
                return crate::hstore_functions::populate_record(self, name, arguments);
            }
            crate::table_sample::FUNCTION => {
                return crate::table_sample::function(&self.arguments(arguments)?);
            }
            crate::user_aggregates::FOLD_FUNCTION => {
                return crate::user_aggregates::fold(self, &self.arguments(arguments)?);
            }
            crate::pg_objects::USER_OPERATOR | crate::pg_objects::USER_PREFIX_OPERATOR => {
                let (Some(symbol), Some(operands)) = (arguments.first(), arguments.get(1..)) else {
                    return Err(crate::pg_objects::missing_operator(arguments));
                };
                return crate::operator_functions::run_looked_up(
                    symbol,
                    self,
                    &self.arguments(operands)?,
                );
            }
            crate::pg_objects::USER_CAST => return crate::pg_objects::user_cast(self, arguments),
            crate::user_expressions::OPERATOR_CHOICE => {
                return crate::user_expressions::chosen_operator(self, arguments);
            }
            crate::operator_classes::ORDER_LABEL => {
                return crate::operator_classes::order_label(self, arguments);
            }
            crate::operator_classes::ORDER_BY_OPERATOR => {
                return Err(crate::operator_classes::unresolved_order());
            }
            crate::user_expressions::BUILT_IN_CHOICE => {
                return crate::user_expressions::built_in_or_user(self, arguments);
            }
            crate::table_sample::ORDER_FUNCTION => {
                return crate::table_sample::order(&self.arguments(arguments)?);
            }
            crate::table_sample::ROWS_FUNCTION => {
                return crate::table_sample::rows(&self.arguments(arguments)?);
            }
            crate::table_sample::TIME_FUNCTION => {
                return crate::table_sample::within_time(&self.arguments(arguments)?);
            }
            crate::parser::mysql_match::MATCH_FUNCTION => {
                return crate::mysql_fulltext::match_against(&self.arguments(arguments)?);
            }
            crate::sqlserver_fulltext::CONTAINS_FUNCTION => {
                return crate::sqlserver_fulltext::contains(&self.arguments(arguments)?);
            }
            crate::sqlserver_fulltext::CONTAINS_RANK_FUNCTION => {
                return crate::sqlserver_fulltext::contains_rank(&self.arguments(arguments)?);
            }
            crate::sqlserver_fulltext::FREETEXT_RANK_FUNCTION => {
                return crate::sqlserver_fulltext::freetext_rank(&self.arguments(arguments)?);
            }
            crate::sqlserver_fulltext::FREETEXT_FUNCTION => {
                return crate::sqlserver_fulltext::freetext(&self.arguments(arguments)?);
            }
            "to_tsvector"
            | "to_tsquery"
            | "plainto_tsquery"
            | "phraseto_tsquery"
            | "websearch_to_tsquery"
            | "ts_rank"
            | "ts_rank_cd"
            | "setweight"
            | "ts_headline" => {
                return crate::text_search::function(name, &self.arguments(arguments)?);
            }
            name if crate::text_search::VECTOR_FUNCTIONS.contains(&name) => {
                return crate::text_search::function(name, &self.arguments(arguments)?);
            }
            name if crate::geo_functions::FUNCTIONS.contains(&name) => {
                return crate::geo_functions::function(name, &self.arguments(arguments)?);
            }
            "eggdb_embed" | "rrf_score" => {
                return crate::vector_functions::ai_function(name, &self.arguments(arguments)?);
            }
            name if crate::vector_functions::FUNCTIONS.contains(&name) => {
                return crate::vector_functions::function(name, &self.arguments(arguments)?);
            }
            crate::json_functions::WHOLE_ROW => {
                return crate::json_functions::whole_row(self, arguments);
            }
            name if crate::stored_modules::is_function(name)
                && crate::constraints::current_dialect() == crate::Dialect::Sqlite =>
            {
                return crate::stored_modules::function(self, name, arguments);
            }
            crate::geo_functions::MVT_ENCODE => {
                return crate::geo_functions::mvt_encode(&self.arguments(arguments)?);
            }
            name if crate::sql_json::is_query_function(name) => {
                return crate::sql_json::query_function(self, name, arguments);
            }
            name if crate::sql_json_constructors::is_constructor(name) => {
                return crate::sql_json_constructors::function(self, name, arguments);
            }
            crate::json_functions::ROW_OBJECT => {
                return crate::json_functions::row_object(self, arguments);
            }
            "substring" => {
                if let Some(result) = crate::regexp_functions::substring(self, arguments) {
                    return result;
                }
            }
            _ => {}
        }
        if name == "pg_get_expr" {
            crate::pg_catalog::check_expression_tree_argument(name, arguments, self.scope)?;
        }
        let mut values = Vec::with_capacity(arguments.len());
        let mut hint = None;
        let declared = declared_argument_types(name)
            .or_else(|| crate::hstore_functions::argument_types(name))
            .or_else(|| crate::pg_catalog::argument_types(name))
            .or_else(|| crate::json_path::argument_types(name))
            .or_else(|| crate::advisory_locks::argument_types(name, arguments.len()));
        let mut held = crate::memory::RowBytes::default();
        for (position, argument) in arguments.iter().enumerate() {
            let argument = crate::sequences::name_argument(name, position, argument);
            let value = match declared {
                Some(types) => self.eval(argument, types.get(position).copied().flatten())?,
                None => {
                    let value = self.eval(argument, hint)?;
                    hint = hint.or_else(|| self.type_of(&value, argument));
                    value
                }
            };
            held.add(&value)?;
            values.push(if COLLATION_KEEPERS.contains(&name) {
                value
            } else {
                crate::collations::without_order(value)
            });
        }
        if let Some(result) = crate::native_functions::call(name, &values) {
            return result;
        }
        if let Some(result) = crate::bit_strings::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::geometric_types::function(name, &values) {
            return result;
        }
        let unknown = || {
            if crate::set_returning::named(name).is_some() {
                return SqlError::not_supported("set-returning functions are not allowed here")
                    .with_hint("Call it in the select list of a SELECT, or in FROM.");
            }
            let types: Vec<String> = values.iter().map(Value::type_name).collect();
            SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {name}({}) does not exist", types.join(", ")),
            )
            .with_hint(
                "No function matches the given name and argument types. You might need to add explicit type casts.",
            )
        };
        if let Some(result) = crate::sequences::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::advisory_locks::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::advisory_locks::application_function(name, &values) {
            return result;
        }
        if let Some(result) = crate::pg_catalog::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::pg_catalog::monitoring_function(name, &values) {
            return result;
        }
        if name == crate::system_columns::ROW_VERSION_FUNCTION {
            return Ok(crate::system_columns::row_version_of(&values));
        }
        if name == crate::system_columns::ROW_ADDRESS_FUNCTION {
            return Ok(crate::system_columns::row_address_of(&values));
        }
        if name == crate::system_columns::SQLITE_ROWID_FUNCTION {
            return Ok(crate::system_columns::sqlite_rowid_of(
                values.first().unwrap_or(&Value::Null),
            ));
        }
        if name == crate::system_columns::ORACLE_ROWID_FUNCTION {
            return Ok(crate::system_columns::oracle_rowid_of(&values));
        }
        if name == crate::masked_outputs::MASK_VALUE {
            return crate::masked_outputs::mask_value(&values);
        }
        if name == crate::sqlserver_security::BLOCK_VIOLATION_FUNCTION {
            return crate::sqlserver_security::block_violation(&values);
        }
        if name == crate::sqlserver_ddl_triggers::EVENT_DATA_FUNCTION {
            return Ok(crate::sqlserver_ddl_triggers::event_data());
        }
        if name == crate::oracle_system_triggers::ATTRIBUTE_FUNCTION {
            let attribute = values
                .first()
                .and_then(Value::character_text)
                .unwrap_or_default();
            return Ok(crate::oracle_system_triggers::attribute(attribute, &[]));
        }
        if name == crate::oracle_system_triggers::SERVER_ERROR
            || name == crate::oracle_system_triggers::SERVER_ERROR_MESSAGE
        {
            return Ok(crate::oracle_system_triggers::attribute(name, &values));
        }
        if let Some(result) = crate::ranges::multiranges::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::ranges::function(name, &values) {
            return result;
        }
        if let Some(symbol) = crate::ranges::symbol_of(name) {
            if name == crate::geometric_types::SAME_FUNCTION && values.iter().any(Value::is_null) {
                return Ok(Value::Null);
            }
            if let Some(result) = crate::operator_functions::of_types(symbol, &values) {
                return result;
            }
        }
        if let Some(result) = crate::bit_strings::operator(name, &values) {
            return result;
        }
        if let Some(result) = crate::contrib_types::function(name, &values) {
            return result;
        }
        if name == crate::ranges::OVERLAPS
            && let Some(result) = crate::ranges::multiranges::overlap(&values)
        {
            return result;
        }
        if let Some(result) = crate::ranges::operator(name, &values) {
            return result;
        }
        if let Some(result) = crate::network_types::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::money::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::hstore_functions::function(name, &values) {
            return result;
        }
        if name == "age"
            && let [Value::Oid(xid)] = values.as_slice()
        {
            return crate::transaction_ids::age(*xid);
        }
        if let Some(result) = crate::server_functions::scalar(name, &values) {
            return result;
        }
        if let Some(result) = crate::server_functions::scalar_from_store(
            name,
            &values,
            self.correlation.map(crate::subquery::Correlation::reader),
        ) {
            return result;
        }
        if let Some(result) = self.datetime_function(name, &values) {
            return result;
        }
        if let Some(result) = numeric_function(name, &values) {
            return result;
        }
        if let Some(result) = crate::math_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mysql_strings::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::sqlserver_keys::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mysql_encryption::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mysql_json::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::vendor_scalars::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::pg_administration::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::xml_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::xml_path::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::standards_build::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::dictionaries::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::jsonlogic::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::learning::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::fuzzy_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::pgcrypto::function(name, &values) {
            return result;
        }
        if let Some(function) = crate::large_objects::function_named(name) {
            return match self.correlation {
                Some(correlation) => {
                    crate::large_objects::read_call(correlation.reader(), function, &values)
                }
                None => Err(SqlError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{function} takes values that do not depend on the row here"),
                )),
            };
        }
        if let Some(result) = crate::uuid_ossp::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::unaccent::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mysql_set::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mysql_named_locks::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mysql_date_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::square_root::function(name, &values) {
            return result;
        }
        if let Some(result) = json_function(name, &values) {
            return result;
        }
        if let Some(result) = crate::json_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::json_path::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::citext::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::regexp_functions::function(name, &values) {
            return result;
        }
        let formatted = match name {
            "to_char" => crate::pg_format::to_char(&values),
            "to_date" => crate::pg_format::to_date(&values),
            "to_timestamp" => crate::pg_format::to_timestamp(&values),
            "to_number" => crate::pg_format::to_number(&values),
            _ => None,
        };
        if let Some(result) = formatted {
            return result;
        }
        if let Some(result) = crate::temporal::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::sqlserver_hierarchy::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::encoding_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::bytea::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::oracle_collections::predicate(name, &values) {
            return result;
        }
        if let Some(result) = crate::oracle_collections::cardinality(name, &values) {
            return result;
        }
        if let Some(result) = crate::arrays::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::string_functions::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::standards::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::mfa::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::privacy::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::app_tokens::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::webauthn::function(name, &values) {
            return result;
        }
        if let Some(result) = crate::remote_models::function(name, &values) {
            return result;
        }
        match (name, values.as_slice()) {
            ("coalesce", [_, ..]) => {
                let found = values.iter().find(|value| !value.is_null());
                found.map_or(Ok(Value::Null), |value| in_common_type(value, &values))
            }
            ("greatest" | "least" | "mysql_greatest" | "mysql_least", [_, ..]) => {
                extreme(name, &values)
            }
            ("nullif", [left, right]) => {
                if compare_truth(left, right, "=")? == Some(true) {
                    Ok(Value::Null)
                } else {
                    Ok(left.clone())
                }
            }
            (_, [Value::Null])
                if ["abs", "length", "char_length", "lower", "upper"].contains(&name) =>
            {
                Ok(Value::Null)
            }
            ("abs", [value]) => match value {
                Value::SmallInt(number) => number
                    .checked_abs()
                    .map(Value::SmallInt)
                    .ok_or_else(|| out_of_range(SqlType::SmallInt)),
                Value::Integer(number) => number
                    .checked_abs()
                    .map(Value::Integer)
                    .ok_or_else(|| out_of_range(SqlType::Integer)),
                Value::BigInt(number) => number
                    .checked_abs()
                    .map(Value::BigInt)
                    .ok_or_else(|| out_of_range(SqlType::BigInt)),
                Value::Real(number) => Ok(Value::Real(number.abs())),
                Value::Double(number) => Ok(Value::Double(number.abs())),
                Value::Numeric(number) => Ok(Value::Numeric(number.absolute())),
                _ => Err(unknown()),
            },
            ("concat_or_null", _)
                if values.iter().any(|value| matches!(value, Value::Bytea(_))) =>
            {
                mysql_binary_concat(&values)
            }
            ("concat_or_null", _) => {
                let mut joined = String::new();
                for value in &values {
                    match crate::dialect::Dialect::MySql.value_text(value) {
                        Some(text) => {
                            crate::memory::check_value_bytes(
                                joined.len().saturating_add(text.len()),
                            )?;
                            joined.push_str(&text);
                        }
                        None => return Ok(Value::Null),
                    }
                }
                Ok(Value::Text(joined))
            }
            ("octet_length", [Value::Null]) => Ok(Value::Null),
            ("octet_length", [Value::Text(text)]) => {
                integer_value(text.len() as i64, SqlType::Integer)
            }
            ("length" | "char_length" | "character_length", [Value::Text(text)]) => {
                integer_value(text.chars().count() as i64, SqlType::Integer)
            }
            ("lower", [Value::Text(text)]) => crate::string_functions::case_mapped(text, false),
            ("upper", [Value::Text(text)]) => crate::string_functions::case_mapped(text, true),
            ("lower" | "upper", [value]) if crate::collations::collated_of(value).is_some() => {
                let Some(collated) = crate::collations::collated_of(value) else {
                    return Ok(Value::Null);
                };
                Ok(crate::collations::value(
                    crate::collations::case_mapped(
                        &collated.text,
                        collated.collation,
                        name == "upper",
                    ),
                    collated.collation,
                ))
            }
            ("pg_notify", [channel, payload]) => {
                let text = |value: &Value| match value {
                    Value::Null => String::new(),
                    Value::Text(text) => text.clone(),
                    other => crate::Dialect::PostgreSql
                        .value_text(other)
                        .unwrap_or_default(),
                };
                crate::notifications::raise(&text(channel), &text(payload))
                    .map(|()| Value::Text(String::new()))
            }
            ("eggdb_cron_schedule_check", [Value::Null]) => Ok(Value::Null),
            ("eggdb_cron_schedule_check", [Value::Text(schedule)]) => {
                crate::jobs::CronSchedule::parse(schedule).map(|_| Value::Boolean(true))
            }
            ("pg_sleep", [Value::Null]) => Ok(Value::Null),
            ("pg_sleep", [seconds]) => match seconds.as_float() {
                Some(seconds) => crate::cancel::sleep(seconds).map(|()| Value::Text(String::new())),
                None => Err(unknown()),
            },
            _ => match (crate::ranges::constructor(name), self.correlation) {
                (Some(oid), _) => crate::ranges::construct_from_values(oid, &values),
                (None, _) if crate::type_functions::is_function(name) => {
                    crate::type_functions::call(self, name, &values)
                        .unwrap_or_else(|| Err(unknown()))
                }
                (None, _) if crate::operator_functions::is_function(name) => {
                    crate::operator_functions::call(self, name, &values)
                        .unwrap_or_else(|| Err(unknown()))
                }
                (None, Some(correlation)) if crate::set_returning::named(name).is_none() => {
                    correlation.call_routine(
                        name,
                        &vec![None; values.len()],
                        values.clone(),
                        &crate::routines::untyped_arguments(arguments),
                    )
                }
                (None, _) => Err(unknown()),
            },
        }
    }
}

/// Whether EggDB itself provides a function called `name` (in any case), which a user routine
/// of that name would take over for every unqualified call.
pub(crate) fn is_builtin_function(name: &str) -> bool {
    let name = name.to_lowercase();
    if crate::advisory_locks::result_type(&name).is_some()
        || crate::advisory_locks::application_function_type(&name).is_some()
        || crate::set_returning::named(&name).is_some()
        || crate::server_functions::named(&name).is_some()
        || crate::query_functions::is_function(&name)
    {
        return true;
    }
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    let undefined = format!("function {name}(");
    let samples = [Literal::Null, Literal::String(String::new())];
    (0..=3).any(|count| {
        samples.iter().any(|sample| {
            let argument = Expr {
                kind: ExprKind::Literal(sample.clone()),
                position: 0,
            };
            match evaluator.function(&name, &vec![argument; count]) {
                Ok(_) => true,
                Err(error) => {
                    error.state() != SqlState::UNDEFINED_FUNCTION
                        || !error.message().starts_with(&undefined)
                }
            }
        })
    })
}

fn declared_argument_types(name: &str) -> Option<&'static [Option<SqlType>]> {
    const TIMESTAMP: Option<SqlType> = Some(SqlType::Timestamp(None));
    const INTERVAL: Option<SqlType> = Some(SqlType::INTERVAL);
    Some(match name {
        "encode" | "convert_from" => &[Some(SqlType::Bytea), Some(SqlType::Text)],
        "convert" => &[
            Some(SqlType::Bytea),
            Some(SqlType::Text),
            Some(SqlType::Text),
        ],
        "convert_to" => &[Some(SqlType::Text), Some(SqlType::Text)],
        "pg_char_to_encoding" => &[Some(SqlType::Text)],
        "pg_encoding_max_length" => &[Some(SqlType::Integer)],
        "sha256" | "sha512" | "sha224" | "sha384" => &[None],
        "decode" => &[Some(SqlType::Text), Some(SqlType::Text)],
        "get_byte" => &[Some(SqlType::Bytea), Some(SqlType::Integer)],
        "substring" => &[None, Some(SqlType::Integer), Some(SqlType::Integer)],
        "age" => &[TIMESTAMP, TIMESTAMP],
        "justify_days" | "justify_hours" | "justify_interval" => &[INTERVAL],
        "nextval" | "currval" | "regclass_cast" | "oracle_nextval" | "oracle_currval" => {
            &[Some(SqlType::Text)]
        }
        "setval" => &[
            Some(SqlType::Text),
            Some(SqlType::BigInt),
            Some(SqlType::Boolean),
        ],
        "array_to_string" => &[None, Some(SqlType::Text), Some(SqlType::Text)],
        "array_length" | "array_upper" | "array_lower" | "array_subscript" => {
            &[None, Some(SqlType::Integer)]
        }
        "array_slice" => &[None, Some(SqlType::Integer), Some(SqlType::Integer)],
        "array_ndims" | "cardinality" => &[None],
        name if crate::pg_catalog::is_privilege_inquiry(name) => &[None, None, None, None],
        "btrim" | "ltrim" | "rtrim" => &[Some(SqlType::Text), Some(SqlType::Text)],
        "quote_ident" => &[Some(SqlType::Text)],
        "parse_ident" => &[Some(SqlType::Text), Some(SqlType::Boolean)],
        _ => return function_argument_types(name),
    })
}

fn function_argument_types(name: &str) -> Option<&'static [Option<SqlType>]> {
    const TEXT: Option<SqlType> = Some(SqlType::Text);
    const INTEGER: Option<SqlType> = Some(SqlType::Integer);
    const DOUBLE: Option<SqlType> = Some(SqlType::Double);
    const BOOLEAN: Option<SqlType> = Some(SqlType::Boolean);
    const JSONB: Option<SqlType> = Some(SqlType::Jsonb);
    const JSON: Option<SqlType> = Some(SqlType::Json);
    const INTERVAL: Option<SqlType> = Some(SqlType::INTERVAL);
    Some(match name {
        "split_part" => &[TEXT, TEXT, INTEGER],
        "scale" | "min_scale" | "trim_scale" => &[Some(SqlType::Numeric(None))],
        "replace" | "translate" => &[TEXT, TEXT, TEXT],
        "strpos" | "position" | "starts_with" => &[TEXT, TEXT],
        "left" | "right" | "repeat" => &[TEXT, INTEGER],
        "lpad" | "rpad" => &[TEXT, INTEGER, TEXT],
        "initcap" | "reverse" | "ascii" | "md5" | "quote_literal" => &[TEXT],
        "normalize" | "is_normalized" => &[TEXT, TEXT],
        "fix_parse" | "hl7_parse" | "edifact_parse" => &[TEXT],
        "fix_field" => &[TEXT, INTEGER],
        "extract_text" => &[Some(SqlType::Bytea)],
        "laplace_noise" => &[DOUBLE, DOUBLE],
        "snapping_mechanism" => &[DOUBLE, DOUBLE, DOUBLE, DOUBLE],
        "chr" => &[INTEGER],
        "pg_sleep" => &[DOUBLE],
        "eggdb_cron_schedule_check" => &[TEXT],
        "pg_notify" => &[TEXT, TEXT],
        "overlay" => &[TEXT, TEXT, INTEGER, INTEGER],
        "substr" => &[None, INTEGER, INTEGER],
        "format" => &[TEXT],
        "regexp_like"
        | "regexp_match"
        | "regexp_split_to_array"
        | "like_escape"
        | "similar_to_escape"
        | "similar_substring_pattern"
        | "eggdb_tsql_like_regex" => &[TEXT, TEXT, TEXT],
        "regexp_replace" => &[TEXT, TEXT, TEXT],
        "regexp_count" => &[TEXT, TEXT, INTEGER, TEXT],
        "regexp_instr" => &[TEXT, TEXT, INTEGER, INTEGER, INTEGER, TEXT, INTEGER],
        "regexp_substr" => &[TEXT, TEXT, INTEGER, INTEGER, TEXT, INTEGER],
        "to_char" => &[None, TEXT],
        "to_date" | "to_number" => &[TEXT, TEXT],
        "to_timestamp" => &[None, TEXT],
        "make_date" => &[INTEGER, INTEGER, INTEGER],
        "date_add" | "date_subtract" => &[Some(SqlType::TimestampTz(None)), INTERVAL, TEXT],
        "make_time" => &[INTEGER, INTEGER, DOUBLE],
        "make_timestamp" => &[INTEGER, INTEGER, INTEGER, INTEGER, INTEGER, DOUBLE],
        "make_timestamptz" => &[INTEGER, INTEGER, INTEGER, INTEGER, INTEGER, DOUBLE, TEXT],
        "make_interval" => &[INTEGER, INTEGER, INTEGER, INTEGER, INTEGER, INTEGER, DOUBLE],
        "date_bin" => &[INTERVAL, None, None],
        "timezone" => &[None, Some(SqlType::TimestampTz(None))],
        "jsonb_set" | "jsonb_insert" => &[JSONB, None, JSONB, BOOLEAN],
        "jsonb_set_lax" => &[JSONB, None, JSONB, BOOLEAN, TEXT],
        "jsonb_strip_nulls" | "jsonb_pretty" => &[JSONB],
        "json_strip_nulls" => &[JSON],
        "json_extract_path" | "json_extract_path_text" => &[JSON],
        crate::json_functions::OPENJSON_VALUE | crate::json_functions::OPENJSON_JSON => &[None],
        "jsonb_extract_path" | "jsonb_extract_path_text" => &[JSONB],
        "row_to_json" => &[None, BOOLEAN],
        "concat" | "concat_ws" | "json_build_object" | "jsonb_build_object"
        | "json_build_array" | "jsonb_build_array" | "to_json" | "to_jsonb" | "quote_nullable"
        | "isfinite" => &[],
        _ => return None,
    })
}

fn mysql_binary_concat(values: &[Value]) -> SqlResult<Value> {
    let mut joined = Vec::new();
    for value in values {
        let text;
        let bytes = match value {
            Value::Null => return Ok(Value::Null),
            Value::Bytea(bytes) => bytes.as_slice(),
            other => {
                text = crate::dialect::Dialect::MySql
                    .value_text(other)
                    .unwrap_or_default();
                text.as_bytes()
            }
        };
        crate::bytea::check_size(joined.len().saturating_add(bytes.len()))?;
        joined.extend_from_slice(bytes);
    }
    Ok(Value::Bytea(joined))
}

pub(crate) struct Concatenated {
    pub(crate) value: Value,
    pub(crate) array_element: Option<ArrayElement>,
}

impl Concatenated {
    fn scalar(value: Value) -> Self {
        Self {
            value,
            array_element: None,
        }
    }

    fn with_character_as_text(self) -> Self {
        Self {
            value: as_text_if_character(self.value),
            ..self
        }
    }

    fn is_array_typed(&self, expr: &Expr, scope: Scope<'_>) -> bool {
        match self.value {
            Value::Array(_) => true,
            Value::Null => {
                self.array_element.is_some()
                    || (!is_unknown_literal(expr)
                        && !matches!(expr.kind, ExprKind::Binary(BinaryOperator::Concat, ..))
                        && matches!(
                            crate::typing::static_type(expr, scope),
                            Some(SqlType::Array(_))
                        ))
            }
            _ => false,
        }
    }
}

fn as_text_if_character(value: Value) -> Value {
    match value {
        Value::Bpchar(mut text) => {
            text.truncate(crate::types::without_trailing_spaces(&text).len());
            Value::Text(text)
        }
        other => other,
    }
}

fn concatenation_text(value: &Value, sqlite: bool) -> Option<String> {
    match value {
        Value::Double(number) if sqlite => crate::sqlite_functions::real_text(*number),
        Value::Real(number) if sqlite => crate::sqlite_functions::real_text(f64::from(*number)),
        _ => value.to_text(),
    }
}

fn bytes_concatenated(left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    let joined = |a: &[u8], b: &[u8]| -> SqlResult<Value> {
        crate::bytea::check_size(a.len().saturating_add(b.len()))?;
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        Ok(Value::Bytea(out))
    };
    Some(match (left, right) {
        (Value::Bytea(a), Value::Bytea(b)) => joined(a, b),
        (Value::Bytea(_), Value::Null) | (Value::Null, Value::Bytea(_)) => Ok(Value::Null),
        _ => return None,
    })
}

fn extreme(name: &str, values: &[Value]) -> SqlResult<Value> {
    let mysql = name.starts_with("mysql_");
    if mysql && values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let symbol = if name.ends_with("greatest") { ">" } else { "<" };
    let mut best: Option<&Value> = None;
    for value in values.iter().filter(|value| !value.is_null()) {
        best = match best {
            Some(current) if compare_truth(value, current, symbol)? != Some(true) => Some(current),
            _ => Some(value),
        };
    }
    best.map_or(Ok(Value::Null), |value| in_common_type(value, values))
}

fn in_common_type(chosen: &Value, values: &[Value]) -> SqlResult<Value> {
    let mut common: Option<SqlType> = None;
    for sql_type in values.iter().filter_map(Value::sql_type) {
        common = match common {
            None => Some(sql_type),
            Some(known) => match crate::set_operations::common_type(known, sql_type) {
                Some(found) => Some(found),
                None => return Ok(chosen.clone()),
            },
        };
    }
    match common {
        Some(sql_type) if chosen.sql_type() != Some(sql_type) && !sql_type.is_character() => {
            convert(chosen.clone(), sql_type, Conversion::Explicit)
        }
        _ => Ok(chosen.clone()),
    }
}

pub(crate) fn literal_value(literal: &Literal, hint: Option<SqlType>) -> SqlResult<Value> {
    match literal {
        Literal::Null => Ok(Value::Null),
        Literal::Boolean(flag) => Ok(Value::Boolean(*flag)),
        Literal::Integer(number) => Ok(match i32::try_from(*number) {
            Ok(small) => Value::Integer(small),
            Err(_) => Value::BigInt(*number),
        }),
        Literal::String(text) => string_constant(text, hint),
        Literal::Decimal(text) => decimal_constant(text, hint),
    }
}

fn read_by_dialect(sql_type: SqlType) -> Option<crate::Dialect> {
    if matches!(sql_type, SqlType::Interval { .. })
        && crate::constraints::current_dialect() == crate::Dialect::Oracle
    {
        return Some(crate::Dialect::Oracle);
    }
    if !matches!(
        sql_type,
        SqlType::Date
            | SqlType::Time(_)
            | SqlType::Timestamp(_)
            | SqlType::TimestampTz(_)
            | SqlType::Boolean
            | SqlType::Uuid
    ) {
        return None;
    }
    match crate::constraints::current_dialect() {
        crate::Dialect::SqlServer => Some(crate::Dialect::SqlServer),
        crate::Dialect::Oracle if sql_type.is_datetime() => Some(crate::Dialect::Oracle),
        _ => None,
    }
}

fn refuse_infinite_date_without_infinities(value: &Value) -> SqlResult<()> {
    if crate::temporal::infinity_sign(value).is_none() {
        return Ok(());
    }
    match crate::constraints::current_dialect() {
        crate::Dialect::Oracle => Err(crate::oracle_datetime::year_out_of_range()),
        crate::Dialect::SqlServer => {
            crate::sqlserver_conversion::refuse_infinite(value, "datetime2")
        }
        _ => Ok(()),
    }
}

fn oracle_datetime_of(text: &str, target: SqlType) -> Option<SqlResult<Value>> {
    let readable = target.is_datetime() || matches!(target, SqlType::Interval { .. });
    if !readable || crate::constraints::current_dialect() != crate::Dialect::Oracle {
        return None;
    }
    crate::oracle_conversion::datetime_of(text, target)
}

pub(crate) fn string_constant(text: &str, hint: Option<SqlType>) -> SqlResult<Value> {
    if let Some(sql_type) = hint
        && let Some(dialect) = read_by_dialect(sql_type)
    {
        let read = match dialect {
            crate::Dialect::Oracle => crate::oracle_conversion::literal_of(text, sql_type),
            _ => crate::sqlserver_conversion::literal_of(text, sql_type),
        };
        if let Some(value) = read {
            return value;
        }
    }
    match hint {
        Some(sql_type) if !sql_type.is_string() => {
            let parsed = parse_input(text, sql_type.without_modifier());
            if parsed.is_err()
                && sql_type.is_numeric()
                && crate::constraints::current_dialect() == crate::Dialect::Oracle
                && let Some(number) = crate::oracle_conversion::literal_of(text, sql_type)
            {
                return number;
            }
            parsed
        }
        _ => Ok(Value::Text(text.to_owned())),
    }
}

pub(crate) fn decimal_constant(text: &str, hint: Option<SqlType>) -> SqlResult<Value> {
    match hint {
        Some(sql_type) if sql_type.is_float() => parse_input(text, SqlType::Double),
        Some(SqlType::Dynamic(_))
            if crate::constraints::current_dialect() == crate::Dialect::Sqlite =>
        {
            parse_input(text, SqlType::Double)
        }
        _ => Numeric::parse(text).map(Value::Numeric),
    }
}

fn decimal_literal(text: &str, target: SqlType, explicit: bool) -> SqlResult<Value> {
    if target.is_float() {
        return parse_input(text, target);
    }
    let conversion = if explicit {
        Conversion::Explicit
    } else {
        Conversion::Assignment
    };
    convert(Value::Numeric(Numeric::parse(text)?), target, conversion)
}

fn local_instant(value: &Value) -> SqlResult<Option<(DateTimeKind, LocalTime, i32)>> {
    Ok(Some(match value {
        Value::Date(days) => (DateTimeKind::Date, LocalTime::of_date(*days), 0),
        Value::Timestamp(micros) => (DateTimeKind::Timestamp, LocalTime::of_micros(*micros), 0),
        Value::TimestampTz(micros) => (
            DateTimeKind::TimestampTz,
            LocalTime::of_micros(datetime::utc_to_local(*micros)?),
            datetime::session_offset_at(*micros),
        ),
        _ => return Ok(None),
    }))
}

fn infinite_instant(value: &Value) -> Option<(DateTimeKind, bool)> {
    match value {
        Value::Date(days) if datetime::is_infinite_date(*days) => {
            Some((DateTimeKind::Date, *days > 0))
        }
        Value::Timestamp(micros) if datetime::is_infinite_timestamp(*micros) => {
            Some((DateTimeKind::Timestamp, *micros > 0))
        }
        Value::TimestampTz(micros) if datetime::is_infinite_timestamp(*micros) => {
            Some((DateTimeKind::TimestampTz, *micros > 0))
        }
        _ => None,
    }
}

fn extract_of_infinity(name: &str, field: &str, value: &Value) -> Option<SqlResult<Value>> {
    let (kind, positive) = infinite_instant(value)?;
    if crate::constraints::current_dialect() == crate::Dialect::Oracle {
        return Some(Err(crate::oracle_datetime::year_out_of_range()));
    }
    Some(
        match datetime::extract_of_infinity_is_infinite(field, kind) {
            Err(error) => Err(error),
            Ok(false) => Ok(Value::Null),
            Ok(true) if name == "date_part" => Ok(Value::Double(if positive {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            })),
            Ok(true) => Ok(Value::Numeric(Numeric::infinity(!positive))),
        },
    )
}

fn invalid_extract_field() -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        "invalid extract field for extract source",
    )
    .with_oracle_code(30076)
}

fn numeric_function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let places = |value: &Value| value.as_integer();
    Some(match (name, values) {
        ("round" | "trunc" | "ceil" | "ceiling" | "floor", [Value::Null, ..])
        | ("round" | "trunc", [_, Value::Null]) => Ok(Value::Null),
        ("round", [Value::Numeric(number)]) => number.rounded(0).map(Value::Numeric),
        ("trunc", [Value::Numeric(number)]) => number.truncated(0).map(Value::Numeric),
        ("round", [Value::Numeric(number), count]) => {
            number.rounded(places(count)?).map(Value::Numeric)
        }
        ("trunc", [Value::Numeric(number), count]) => {
            number.truncated(places(count)?).map(Value::Numeric)
        }
        ("round" | "trunc", [whole, count])
            if whole.as_integer().is_some() && places(count).is_some() =>
        {
            let number = Value::Numeric(Numeric::from_i64(whole.as_integer().unwrap_or(0)));
            return numeric_function(name, &[number, count.clone()]);
        }
        ("scale" | "min_scale" | "trim_scale", [Value::Null]) => Ok(Value::Null),
        ("scale" | "min_scale", [Value::Numeric(number)]) if number.is_special() => Ok(Value::Null),
        ("scale", [Value::Numeric(number)]) => Ok(Value::Integer(i32::from(number.scale()))),
        ("min_scale", [Value::Numeric(number)]) => Ok(number
            .minimum_scale()
            .map_or(Value::Null, |scale| Value::Integer(i32::from(scale)))),
        ("trim_scale", [Value::Numeric(number)]) => number.trimmed_scale().map(Value::Numeric),
        ("scale" | "min_scale" | "trim_scale", [whole]) if whole.as_integer().is_some() => {
            let number = Value::Numeric(Numeric::from_i64(whole.as_integer().unwrap_or(0)));
            return numeric_function(name, &[number]);
        }
        ("ceil" | "ceiling", [Value::Numeric(number)]) => number.ceiling().map(Value::Numeric),
        ("floor", [Value::Numeric(number)]) => number.floor().map(Value::Numeric),
        ("round" | "trunc" | "ceil" | "ceiling" | "floor", [value]) => {
            let number = value.as_float()?;
            if matches!(value, Value::Boolean(_)) {
                return None;
            }
            Ok(Value::Double(match name {
                "round" => number.round_ties_even(),
                "trunc" => number.trunc(),
                "floor" => number.floor(),
                _ => number.ceil(),
            }))
        }
        _ => return None,
    })
}

fn json_function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let (text, binary) = match values {
        [Value::Json(text)] => (text, false),
        [Value::Jsonb(text)] => (text, true),
        [Value::Text(text)] => (text, name.starts_with("jsonb")),
        [Value::Null]
            if [
                "json_typeof",
                "jsonb_typeof",
                "json_array_length",
                "jsonb_array_length",
            ]
            .contains(&name) =>
        {
            return Some(Ok(Value::Null));
        }
        _ => return None,
    };
    let wanted_binary = name.starts_with("jsonb");
    if wanted_binary != binary {
        return None;
    }
    Some(match name {
        "json_typeof" | "jsonb_typeof" => {
            json::parse(text, binary).map(|node| Value::Text(json::type_of(&node.value).to_owned()))
        }
        "json_array_length" | "jsonb_array_length" => {
            json::parse(text, binary).and_then(|node| match node.value {
                json::Json::Array(items) => integer_value(items.len() as i64, SqlType::Integer),
                _ => Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    if binary {
                        "cannot get array length of a non-array"
                    } else {
                        "cannot get array length of a scalar"
                    },
                )),
            })
        }
        _ => return None,
    })
}

fn json_select(operator: BinaryOperator, document: &Value, selector: &Value) -> SqlResult<Value> {
    let (text, binary) = match document {
        Value::Null => return Ok(Value::Null),
        Value::Json(text) => (text, false),
        Value::Jsonb(text) => (text, true),
        _ => return Err(no_operator(operator.symbol(), document, selector)),
    };
    let steps: Vec<json::Step> = match (operator, selector) {
        (_, Value::Null) => return Ok(Value::Null),
        (BinaryOperator::JsonField | BinaryOperator::JsonFieldText, Value::Text(key)) => {
            vec![json::Step::Key(key.clone())]
        }
        (BinaryOperator::JsonField | BinaryOperator::JsonFieldText, index)
            if index.as_integer().is_some() =>
        {
            vec![json::Step::Index(index.as_integer().unwrap_or(0))]
        }
        (BinaryOperator::JsonPath | BinaryOperator::JsonPathText, Value::Text(path)) => {
            json::parse_path(path)?
                .into_iter()
                .map(json::Step::Key)
                .collect()
        }
        _ => return Err(no_operator(operator.symbol(), document, selector)),
    };
    let root = json::parse(text, binary)?;
    let field_on_array = matches!(
        operator,
        BinaryOperator::JsonField | BinaryOperator::JsonFieldText
    ) && matches!(root.value, json::Json::Array(_))
        && matches!(steps.first(), Some(json::Step::Key(_)));
    if field_on_array {
        return Ok(Value::Null);
    }
    let mut node = &root;
    for step in &steps {
        match json::child(node, step, binary) {
            Some(next) => node = next,
            None => return Ok(Value::Null),
        }
    }
    let as_text = matches!(
        operator,
        BinaryOperator::JsonFieldText | BinaryOperator::JsonPathText
    );
    if as_text {
        return Ok(json::render_text(text, node, binary)?.map_or(Value::Null, Value::Text));
    }
    let rendered = json::render(text, node, binary)?;
    Ok(if binary {
        Value::Jsonb(rendered)
    } else {
        Value::Json(rendered)
    })
}

fn datetime_arithmetic(operator: BinaryOperator, left: &Value, right: &Value) -> SqlResult<Value> {
    let shifted = |days: i32, by: i64| -> SqlResult<Value> {
        let moved = i64::from(days)
            .checked_add(by)
            .ok_or_else(datetime::date_out_of_range)?;
        datetime::checked_date(moved).map(Value::Date)
    };
    match (operator, left, right) {
        (BinaryOperator::Add, Value::Date(days), other)
        | (BinaryOperator::Add, other, Value::Date(days))
            if other.as_integer().is_some() =>
        {
            shifted(*days, other.as_integer().unwrap_or(0))
        }
        (BinaryOperator::Subtract, Value::Date(days), other) if other.as_integer().is_some() => {
            shifted(
                *days,
                other
                    .as_integer()
                    .unwrap_or(0)
                    .checked_neg()
                    .unwrap_or(i64::MAX),
            )
        }
        (BinaryOperator::Subtract, Value::Date(a), Value::Date(b)) => {
            integer_value(i64::from(*a) - i64::from(*b), SqlType::Integer)
        }
        _ => Err(no_operator(operator.symbol(), left, right)),
    }
}

pub(crate) fn truth_value(truth: Option<bool>) -> Value {
    truth.map_or(Value::Null, Value::Boolean)
}

pub(crate) fn and(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

pub(crate) fn or(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

fn not_if(value: Option<bool>, negated: bool) -> Option<bool> {
    value.map(|flag| flag != negated)
}

fn no_operator(symbol: &str, left: &Value, right: &Value) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!(
            "operator does not exist: {} {symbol} {}",
            left.type_name(),
            right.type_name()
        ),
    )
    .with_hint(
        "No operator matches the given name and argument types. You might need to add explicit type casts.",
    )
}

fn no_prefix_operator(symbol: &str, value: &Value) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("operator does not exist: {symbol} {}", value.type_name()),
    )
}

fn compare_checked(left: &Value, right: &Value, symbol: &str) -> SqlResult<Ordering> {
    match (left.sql_type(), right.sql_type()) {
        (Some(a), Some(b)) if comparable(a, b) => Ok(compare_values(left, right)),
        _ => Err(no_operator(symbol, left, right)),
    }
}

pub(crate) fn compare_truth(left: &Value, right: &Value, symbol: &str) -> SqlResult<Option<bool>> {
    engine_compare_truth(left, right, symbol).or_else(|error| {
        if error.state() != SqlState::UNDEFINED_FUNCTION {
            return Err(error);
        }
        let dialect = crate::constraints::current_dialect();
        if dialect == crate::Dialect::Sqlite {
            if left.is_null() || right.is_null() {
                return Ok(None);
            }
            return Ok(Some(ordering_holds(symbol, compare_values(left, right))));
        }
        if dialect != crate::Dialect::SqlServer && dialect != crate::Dialect::Oracle {
            return Err(error);
        }
        if left.is_null() || right.is_null() {
            return Ok(None);
        }
        let converted = if dialect == crate::Dialect::Oracle {
            crate::oracle_conversion::converted_for_comparison(left, right)
        } else {
            crate::sqlserver_conversion::by_precedence(left, right)
        };
        match converted {
            Some(converted) => {
                let (left, right) = converted?;
                engine_compare_truth(&left, &right, symbol)
            }
            None => Err(error),
        }
    })
}

fn engine_compare_truth(left: &Value, right: &Value, symbol: &str) -> SqlResult<Option<bool>> {
    if left.is_null() || right.is_null() {
        if let (Some(a), Some(b)) = (left.sql_type(), right.sql_type())
            && !comparable(a, b)
        {
            return Err(no_operator(symbol, left, right));
        }
        return Ok(None);
    }
    let ordering = compare_checked(left, right, symbol)?;
    Ok(Some(ordering_holds(symbol, ordering)))
}

fn ordering_holds(symbol: &str, ordering: Ordering) -> bool {
    match symbol {
        "=" => ordering == Ordering::Equal,
        "<>" => ordering != Ordering::Equal,
        "<" => ordering == Ordering::Less,
        "<=" => ordering != Ordering::Greater,
        ">" => ordering == Ordering::Greater,
        _ => ordering != Ordering::Less,
    }
}

fn wider_integer(left: SqlType, right: SqlType) -> SqlType {
    let rank = |sql_type| match sql_type {
        SqlType::SmallInt => 0,
        SqlType::Integer => 1,
        _ => 2,
    };
    if rank(left) >= rank(right) {
        left
    } else {
        right
    }
}

fn division_by_zero() -> SqlError {
    SqlError::new(SqlState::DIVISION_BY_ZERO, "division by zero")
}

/// The number MySQL reads from text in arithmetic: its longest leading decimal number (after
/// spaces), `0` when there is none, and whether that took the whole text.
fn mysql_text_number(text: &str) -> (f64, bool) {
    let trimmed = text.trim_start();
    let bytes = trimmed.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end = 1;
    }
    let digits_start = end;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }
    let has_digits = trimmed[digits_start..end]
        .bytes()
        .any(|byte| byte.is_ascii_digit());
    if has_digits && matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut exponent = end + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        if bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            while bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
                exponent += 1;
            }
            end = exponent;
        }
    }
    if !has_digits {
        return (0.0, trimmed.is_empty());
    }
    let number = trimmed[..end].parse().unwrap_or(0.0);
    (number, trimmed[end..].trim_end().is_empty())
}

fn mysql_numeric_operand(value: &Value) -> Option<Value> {
    let Value::Text(text) = value else {
        return None;
    };
    let (number, whole) = mysql_text_number(text);
    if !whole {
        crate::mysql_errors::warn_truncated_number(text);
    }
    Some(Value::Double(number))
}

fn mysql_divides_to_null(operator: BinaryOperator, right: &Value) -> bool {
    matches!(operator, BinaryOperator::Divide | BinaryOperator::Modulo)
        && crate::constraints::current_dialect() == crate::Dialect::MySql
        && match right {
            Value::SmallInt(0) | Value::Integer(0) | Value::BigInt(0) => true,
            Value::Double(number) => *number == 0.0,
            Value::Real(number) => *number == 0.0,
            Value::Numeric(number) => number.is_zero(),
            _ => false,
        }
}

/// The functions that compare their arguments, and so go by a column's or a `COLLATE`'s order.
const COLLATION_KEEPERS: [&str; 5] = ["nullif", "greatest", "least", "sqlite_min", "sqlite_max"];

pub(crate) fn arithmetic(
    operator: BinaryOperator,
    left: &Value,
    right: &Value,
) -> SqlResult<Value> {
    if [left, right]
        .into_iter()
        .any(|value| crate::collations::collated_of(value).is_some())
    {
        let plain = |value: &Value| crate::collations::without_order(value.clone());
        let (left, right) = (plain(left), plain(right));
        if crate::collations::collated_of(&left).is_none()
            && crate::collations::collated_of(&right).is_none()
        {
            return arithmetic(operator, &left, &right);
        }
    }
    if matches!(left, Value::Defined(_))
        && let Some(result) = crate::ranges::arithmetic(operator, left, right)
    {
        return result;
    }
    if let Some(result) = crate::money::arithmetic(operator, left, right) {
        return result;
    }
    if let Some(result) = crate::geometric_types::arithmetic(operator, left, right) {
        return result;
    }
    if let Some(result) = crate::ranges::multiranges::arithmetic(operator, left, right) {
        return result;
    }
    if (matches!(left, Value::Defined(_)) || matches!(right, Value::Defined(_)))
        && let Some(result) =
            crate::network_types::by_symbol(operator.symbol(), &[left.clone(), right.clone()])
    {
        return result;
    }
    refuse_infinite_date_without_infinities(left)?;
    refuse_infinite_date_without_infinities(right)?;
    if crate::constraints::current_dialect() == crate::Dialect::MySql
        && matches!(
            operator,
            BinaryOperator::Add
                | BinaryOperator::Subtract
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Modulo
        )
        && (matches!(left, Value::Text(_)) || matches!(right, Value::Text(_)))
    {
        let left = mysql_numeric_operand(left).unwrap_or_else(|| left.clone());
        let right = mysql_numeric_operand(right).unwrap_or_else(|| right.clone());
        return arithmetic(operator, &left, &right);
    }
    if mysql_divides_to_null(operator, right)
        && !matches!(left, Value::Null)
        && !crate::mysql_errors::strict_write()
    {
        crate::mysql_errors::warn_division_by_zero();
        return Ok(Value::Null);
    }
    if crate::constraints::current_dialect() == crate::Dialect::Oracle
        && (matches!(left, Value::Interval(_)) || matches!(right, Value::Interval(_)))
        && let Some(result) = crate::oracle_intervals::arithmetic(operator, left, right)
    {
        return result;
    }
    if operator == BinaryOperator::Subtract
        && matches!(
            left,
            Value::Timestamp(_) | Value::TimestampTz(_) | Value::Date(_)
        )
        && matches!(
            right,
            Value::Timestamp(_) | Value::TimestampTz(_) | Value::Date(_)
        )
        && crate::constraints::current_dialect() == crate::Dialect::Oracle
        && let Some(days) = crate::oracle_conversion::arithmetic(operator, left, right)
    {
        return days;
    }
    engine_arithmetic(operator, left, right).or_else(|error| {
        if error.state() != SqlState::UNDEFINED_FUNCTION {
            return Err(error);
        }
        match crate::constraints::current_dialect() {
            crate::Dialect::SqlServer => sqlserver_arithmetic(operator, left, right),
            crate::Dialect::Oracle => {
                crate::oracle_conversion::arithmetic(operator, left, right).unwrap_or(Err(error))
            }
            _ => Err(error),
        }
    })
}

fn isnull_fallback(fallback: Value, sql_type: SqlType) -> SqlResult<Value> {
    let converted = crate::sqlserver_conversion::implicit(fallback, sql_type)?;
    let (Value::Text(text), SqlType::Varchar(Some(length)) | SqlType::Bpchar(Some(length))) =
        (&converted, sql_type)
    else {
        return Ok(converted);
    };
    Ok(match text.char_indices().nth(length as usize) {
        Some((cut, _)) => Value::Text(text[..cut].to_owned()),
        None => converted,
    })
}

fn operator_name(operator: BinaryOperator) -> &'static str {
    match operator {
        BinaryOperator::Add => "add",
        BinaryOperator::Subtract => "subtract",
        BinaryOperator::Multiply => "multiply",
        BinaryOperator::Divide => "divide",
        BinaryOperator::Modulo => "modulo",
        _ => operator.symbol(),
    }
}

fn sqlserver_concatenated(left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    match (left, right) {
        (Value::Text(left) | Value::Bpchar(left), Value::Text(right) | Value::Bpchar(right)) => {
            let joined = (|| {
                crate::sqlserver_functions::within_limit(left.len().saturating_add(right.len()))?;
                let mut joined = String::with_capacity(left.len() + right.len());
                joined.push_str(left);
                joined.push_str(right);
                Ok(Value::Text(joined))
            })();
            Some(joined)
        }
        (Value::Bytea(left), Value::Bytea(right)) => Some((|| {
            crate::sqlserver_functions::within_limit(left.len().saturating_add(right.len()))?;
            let mut joined = Vec::with_capacity(left.len() + right.len());
            joined.extend_from_slice(left);
            joined.extend_from_slice(right);
            Ok(Value::Bytea(joined))
        })()),
        _ => None,
    }
}

fn days_added(operator: BinaryOperator, left: &Value, right: &Value) -> Option<SqlResult<Value>> {
    let (stamp, days, sign) = match (operator, left, right) {
        (BinaryOperator::Add, Value::Timestamp(_) | Value::TimestampTz(_), number)
            if number.sql_type().is_some_and(SqlType::is_numeric) =>
        {
            (left, number, 1.0)
        }
        (BinaryOperator::Subtract, Value::Timestamp(_) | Value::TimestampTz(_), number)
            if number.sql_type().is_some_and(SqlType::is_numeric) =>
        {
            (left, number, -1.0)
        }
        (BinaryOperator::Add, number, Value::Timestamp(_) | Value::TimestampTz(_))
            if number.sql_type().is_some_and(SqlType::is_numeric) =>
        {
            (right, number, 1.0)
        }
        _ => return None,
    };
    let shift = days.as_float().unwrap_or(f64::NAN) * sign * datetime::MICROS_PER_DAY as f64;
    if !shift.is_finite() || shift.abs() > 4e17 {
        return Some(Err(crate::sqlserver_functions::date_add_overflow(
            "datetime",
        )));
    }
    let shifted = |micros: i64| {
        datetime::checked_timestamp(i128::from(micros) + shift.round() as i128)
            .map_err(|_| crate::sqlserver_functions::date_add_overflow("datetime"))
    };
    Some(match stamp {
        Value::Timestamp(micros) => shifted(*micros).map(Value::Timestamp),
        Value::TimestampTz(micros) => shifted(*micros).map(Value::TimestampTz),
        _ => return None,
    })
}

fn sqlserver_arithmetic(operator: BinaryOperator, left: &Value, right: &Value) -> SqlResult<Value> {
    if left.is_null() || right.is_null() {
        return Ok(Value::Null);
    }
    if operator == BinaryOperator::Add
        && let Some(joined) = sqlserver_concatenated(left, right)
    {
        return joined;
    }
    if let Some(shifted) = days_added(operator, left, right) {
        return shifted;
    }
    let incompatible =
        || crate::sqlserver_types::incompatible_in_operator(left, right, operator_name(operator));
    match crate::sqlserver_conversion::by_precedence(left, right) {
        Some(converted) => {
            let (left, right) = converted?;
            if operator == BinaryOperator::Add
                && let Some(joined) = sqlserver_concatenated(&left, &right)
            {
                return joined;
            }
            engine_arithmetic(operator, &left, &right).map_err(|error| {
                if error.state() == SqlState::UNDEFINED_FUNCTION {
                    incompatible()
                } else {
                    error
                }
            })
        }
        None => Err(incompatible()),
    }
}

fn engine_arithmetic(operator: BinaryOperator, left: &Value, right: &Value) -> SqlResult<Value> {
    let symbol = operator.symbol();
    let (Some(left_type), Some(right_type)) = (left.sql_type(), right.sql_type()) else {
        let other = if left.is_null() { right } else { left };
        if let Some(sql_type) = other.sql_type()
            && !sql_type.is_numeric()
            && !crate::temporal::is_time_or_interval(sql_type)
        {
            return Err(no_operator(symbol, left, right));
        }
        return Ok(Value::Null);
    };
    let temporal =
        |sql_type| crate::temporal::is_time_or_interval(sql_type) || SqlType::is_datetime(sql_type);
    if temporal(left_type) || temporal(right_type) {
        if let Some(result) = crate::temporal::arithmetic(operator, left, right) {
            return result;
        }
        if !left_type.is_datetime() && !right_type.is_datetime() {
            return Err(no_operator(symbol, left, right));
        }
        return datetime_arithmetic(operator, left, right);
    }
    if !left_type.is_numeric() || !right_type.is_numeric() {
        return Err(no_operator(symbol, left, right));
    }
    let exact = |value: &Value| matches!(value, Value::Numeric(_));
    if (exact(left) || exact(right)) && !left_type.is_float() && !right_type.is_float() {
        let nan = Numeric::nan;
        let a = left.as_numeric().unwrap_or_else(nan);
        let b = right.as_numeric().unwrap_or_else(nan);
        return match operator {
            BinaryOperator::Add => a.add(&b),
            BinaryOperator::Subtract => a.subtract(&b),
            BinaryOperator::Multiply => a.multiply(&b),
            BinaryOperator::Divide => a.divide(&b),
            BinaryOperator::Modulo => a.remainder(&b),
            _ => a.power(&b),
        }
        .map(Value::Numeric);
    }
    if operator == BinaryOperator::Power {
        return power(
            left.as_float().unwrap_or(f64::NAN),
            right.as_float().unwrap_or(f64::NAN),
        );
    }
    if let (Some(a), Some(b)) = (left.as_integer(), right.as_integer()) {
        let result_type = wider_integer(left_type, right_type);
        let result = match operator {
            BinaryOperator::Add => a.checked_add(b),
            BinaryOperator::Subtract => a.checked_sub(b),
            BinaryOperator::Multiply => a.checked_mul(b),
            BinaryOperator::Divide if b == 0 => return Err(division_by_zero()),
            BinaryOperator::Divide => a.checked_div(b),
            BinaryOperator::Modulo if b == 0 => return Err(division_by_zero()),
            _ => Some(a.checked_rem(b).unwrap_or(0)),
        };
        return integer_value(
            result.ok_or_else(|| out_of_range(result_type))?,
            result_type,
        );
    }
    if operator == BinaryOperator::Modulo {
        return Err(no_operator(symbol, left, right));
    }
    let single = left_type == SqlType::Real && right_type == SqlType::Real;
    let (a, b) = (
        left.as_float().unwrap_or(f64::NAN),
        right.as_float().unwrap_or(f64::NAN),
    );
    if operator == BinaryOperator::Divide && b == 0.0 {
        return Err(division_by_zero());
    }
    let result = if single {
        let (a, b) = (a as f32, b as f32);
        f64::from(match operator {
            BinaryOperator::Add => a + b,
            BinaryOperator::Subtract => a - b,
            BinaryOperator::Multiply => a * b,
            _ => a / b,
        })
    } else {
        match operator {
            BinaryOperator::Add => a + b,
            BinaryOperator::Subtract => a - b,
            BinaryOperator::Multiply => a * b,
            _ => a / b,
        }
    };
    if result.is_infinite() && a.is_finite() && b.is_finite() {
        return Err(float_overflow());
    }
    let underflowed = match operator {
        BinaryOperator::Multiply => a != 0.0 && b != 0.0,
        BinaryOperator::Divide => a != 0.0 && b.is_finite(),
        _ => false,
    };
    if underflowed && result == 0.0 {
        return Err(SqlError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            "value out of range: underflow",
        ));
    }
    Ok(if single {
        Value::Real(result as f32)
    } else {
        Value::Double(result)
    })
}

fn power(base: f64, exponent: f64) -> SqlResult<Value> {
    let invalid = |message: &str| SqlError::new(SqlState::INVALID_ARGUMENT_FOR_POWER, message);
    if base == 0.0 && exponent < 0.0 {
        return Err(invalid("zero raised to a negative power is undefined"));
    }
    if base < 0.0 && exponent.is_finite() && exponent.fract() != 0.0 {
        return Err(invalid(
            "a negative number raised to a non-integer power yields a complex result",
        ));
    }
    let result = base.powf(exponent);
    if result.is_infinite() && base.is_finite() && exponent.is_finite() {
        return Err(float_overflow());
    }
    Ok(Value::Double(result))
}

pub(crate) fn like(text: &str, pattern: &str) -> SqlResult<bool> {
    let text: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut chars = pattern.chars();
    while let Some(character) = chars.next() {
        tokens.push(match character {
            '%' => LikeToken::Any,
            '_' => LikeToken::One,
            '\\' => match chars.next() {
                Some(escaped) => LikeToken::Literal(escaped),
                None => {
                    return Err(SqlError::new(
                        SqlState::INVALID_ESCAPE_SEQUENCE,
                        "LIKE pattern must not end with escape character",
                    ));
                }
            },
            other => LikeToken::Literal(other),
        });
    }
    let mut text_at = 0;
    let mut token_at = 0;
    let mut backtrack: Option<(usize, usize)> = None;
    while text_at < text.len() {
        match tokens.get(token_at) {
            Some(LikeToken::Any) => {
                backtrack = Some((token_at, text_at));
                token_at += 1;
                continue;
            }
            Some(LikeToken::One) => {
                text_at += 1;
                token_at += 1;
                continue;
            }
            Some(LikeToken::Literal(expected)) if *expected == text[text_at] => {
                text_at += 1;
                token_at += 1;
                continue;
            }
            _ => {}
        }
        match backtrack {
            Some((star, matched)) => {
                token_at = star + 1;
                text_at = matched + 1;
                backtrack = Some((star, matched + 1));
            }
            None => return Ok(false),
        }
    }
    Ok(tokens[token_at..]
        .iter()
        .all(|token| matches!(token, LikeToken::Any)))
}

#[derive(Clone, Copy)]
enum LikeToken {
    Any,
    One,
    Literal(char),
}

#[cfg(test)]
mod tests {
    use super::like;

    #[test]
    fn like_matches_percent_underscore_and_escapes() {
        let cases = [
            ("abc", "abc", true),
            ("abc", "a%", true),
            ("abc", "%c", true),
            ("abc", "a_c", true),
            ("abc", "a_", false),
            ("a%c", "a\\%c", true),
            ("abbbc", "a%b%c", true),
            ("", "%", true),
            ("", "_", false),
            ("mississippi", "%iss%ppi", true),
            ("mississippi", "%iss%ppx", false),
        ];
        for (text, pattern, expected) in cases {
            assert_eq!(like(text, pattern), Ok(expected), "{text} LIKE {pattern}");
        }
        assert!(like("a", "a\\").is_err());
    }
}

#[cfg(test)]
mod mysql_number_tests {
    use super::mysql_text_number;

    #[test]
    fn text_reads_as_mysql_reads_it_in_arithmetic() {
        assert_eq!(mysql_text_number("5"), (5.0, true));
        assert_eq!(mysql_text_number("  -2.5e1 "), (-25.0, true));
        assert_eq!(mysql_text_number("12abc"), (12.0, false));
        assert_eq!(mysql_text_number("abc"), (0.0, false));
        assert_eq!(mysql_text_number(""), (0.0, true));
        assert_eq!(mysql_text_number("1e"), (1.0, false));
    }
}
