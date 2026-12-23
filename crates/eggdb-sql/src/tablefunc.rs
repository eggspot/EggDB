//! The functions of PostgreSQL's `tablefunc` extension (#360): `crosstab`, which turns the rows
//! of a query into columns, `connectby`, which walks a tree kept in a table, and
//! `normal_rand`; and `intagg`'s `int_array_enum`, which goes with them. Their behaviour is
//! the one PostgreSQL's documentation of `tablefunc` describes.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::extension_functions::{Fit, FunctionRows};
use crate::store::KeyValueRead;
use crate::string_functions::quote_literal;
use crate::types::Value;

const DEFAULT_BRANCH_DELIMITER: &str = "~";
const ROWS_BETWEEN_CHECKS: usize = 4_096;

fn invalid(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn text(value: &Value) -> String {
    value.to_text().unwrap_or_default()
}

fn source_rows(reader: &dyn KeyValueRead, sql: &Value) -> SqlResult<(usize, Vec<Vec<Value>>)> {
    let found = crate::plpgsql::read_query(reader, &text(sql))?;
    Ok((found.columns.len(), found.rows))
}

/// `crosstab(source)`: one row for each run of rows with the same first column, with their
/// third columns side by side.
fn crosstab(reader: &dyn KeyValueRead, source: &Value) -> SqlResult<FunctionRows> {
    let (columns, source) = source_rows(reader, source)?;
    if columns != 3 {
        return Err(invalid("invalid source data SQL statement")
            .with_detail("The provided SQL must return 3 columns: rowid, category, and values."));
    }
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut current: Option<Option<String>> = None;
    for row in source {
        let [name, _, value] = row.as_slice() else {
            continue;
        };
        let label = name.to_text();
        match rows.last_mut() {
            Some(last) if current.as_ref() == Some(&label) => last.push(value.clone()),
            _ => {
                rows.push(vec![name.clone(), value.clone()]);
                current = Some(label);
            }
        }
    }
    Ok(FunctionRows { rows, fit: Fit::Padded })
}

/// `crosstab(source, categories)`: a column for each category, wherever in the group its row
/// stands, after the columns before the source's last two.
fn crosstab_by_category(reader: &dyn KeyValueRead, source: &Value, categories: &Value) -> SqlResult<FunctionRows> {
    let (columns, found) = source_rows(reader, categories)?;
    if columns != 1 {
        return Err(invalid("invalid categories SQL statement")
            .with_detail("The provided SQL must return 1 column: category."));
    }
    if found.is_empty() {
        return Err(invalid("invalid categories SQL statement").with_detail("The provided SQL must return at least one row."));
    }
    let mut categories: Vec<String> = Vec::with_capacity(found.len());
    for row in &found {
        let Some(category) = row.first().and_then(Value::to_text) else {
            return Err(invalid("provided \"categories\" SQL must not return a NULL category"));
        };
        if categories.contains(&category) {
            return Err(SqlError::new(SqlState::DUPLICATE_OBJECT, "duplicate category name"));
        }
        categories.push(category);
    }
    let (columns, source) = source_rows(reader, source)?;
    if columns < 3 {
        return Err(invalid("invalid source data SQL statement")
            .with_detail("The provided SQL must return 3 columns; rowid, category, and values."));
    }
    let kept = columns - 2;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut current: Option<Option<String>> = None;
    for mut row in source {
        let (Some(value), Some(category)) = (row.pop(), row.pop()) else {
            continue;
        };
        let label = row.first().and_then(Value::to_text);
        if current.as_ref() != Some(&label) {
            row.resize(kept + categories.len(), Value::Null);
            rows.push(row);
            current = Some(label);
        }
        let place = category
            .to_text()
            .and_then(|category| categories.iter().position(|known| *known == category))
            .map(|at| kept + at);
        if let (Some(last), Some(place)) = (rows.last_mut(), place)
            && let Some(cell) = last.get_mut(place)
        {
            *cell = value;
        }
    }
    Ok(FunctionRows {
        rows,
        fit: Fit::Exact("invalid return type"),
    })
}

struct Tree<'t> {
    reader: &'t dyn KeyValueRead,
    relation: String,
    key: String,
    parent: String,
    order: Option<String>,
}

impl Tree<'_> {
    fn children(&self, of: &str) -> SqlResult<Vec<Value>> {
        let Self { relation, key, parent, .. } = self;
        let mut query = format!(
            "SELECT {key} FROM {relation} WHERE {parent} = {} AND {key} IS NOT NULL AND {key} <> {parent}",
            quote_literal(of)
        );
        if let Some(order) = &self.order {
            query.push_str(" ORDER BY ");
            query.push_str(order);
        }
        Ok(crate::plpgsql::read_query(self.reader, &query)?
            .rows
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .collect())
    }
}

struct Visited {
    waiting: std::vec::IntoIter<Value>,
    parent: String,
    branch: Vec<String>,
}

/// The arguments of `connectby` after the names of its columns.
struct Walk<'v> {
    order: Option<&'v Value>,
    start: &'v Value,
    depth: &'v Value,
    delimiter: Option<&'v Value>,
}

impl<'v> Walk<'v> {
    fn of(values: &'v [Value]) -> Option<Self> {
        let given: Vec<&Value> = values.iter().filter(|value| !value.is_null()).collect();
        let is_depth = |value: &Value| value.as_integer().is_some();
        Some(match given.as_slice() {
            [start, depth] if is_depth(depth) => Self { order: None, start, depth, delimiter: None },
            [start, depth, delimiter] if is_depth(depth) && !is_depth(delimiter) => Self {
                order: None,
                start,
                depth,
                delimiter: Some(delimiter),
            },
            [order, start, depth] if is_depth(depth) => Self { order: Some(order), start, depth, delimiter: None },
            [order, start, depth, delimiter] if is_depth(depth) => Self {
                order: Some(order),
                start,
                depth,
                delimiter: Some(delimiter),
            },
            _ => return None,
        })
    }
}

fn connect_by(reader: &dyn KeyValueRead, values: &[Value]) -> SqlResult<FunctionRows> {
    let undefined = || {
        SqlError::new(SqlState::UNDEFINED_FUNCTION, "function connectby does not take these arguments").with_hint(
            "Write connectby('table', 'key', 'parent key', ['order by',] 'start with', max depth [, 'branch delimiter']).",
        )
    };
    let [relation, key, parent, rest @ ..] = values else {
        return Err(undefined());
    };
    let walk = Walk::of(rest).ok_or_else(undefined)?;
    let tree = Tree {
        reader,
        relation: text(relation),
        key: text(key),
        parent: text(parent),
        order: walk.order.map(text),
    };
    let numbered = tree.order.is_some();
    let delimiter = walk.delimiter.map(text);
    let joined = delimiter.as_deref().unwrap_or(DEFAULT_BRANCH_DELIMITER);
    let most = walk.depth.as_integer().unwrap_or(0);
    let start = text(walk.start);
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut add = |key: Value, parent: Option<&str>, level: usize, branch: &[String]| {
        let mut row = vec![
            key,
            parent.map_or(Value::Null, |parent| Value::Text(parent.to_owned())),
            Value::Integer(i32::try_from(level).unwrap_or(i32::MAX)),
        ];
        if delimiter.is_some() {
            row.push(Value::Text(branch.join(joined)));
        }
        if numbered {
            row.push(Value::Integer(i32::try_from(rows.len() + 1).unwrap_or(i32::MAX)));
        }
        rows.push(row);
    };
    let first = vec![start.clone()];
    add(Value::Text(start.clone()), None, 0, &first);
    let goes_to = |level: usize| most <= 0 || i64::try_from(level).is_ok_and(|level| level <= most);
    let mut open = Vec::new();
    if goes_to(1) {
        open.push(Visited {
            waiting: tree.children(&start)?.into_iter(),
            parent: start,
            branch: first,
        });
    }
    while let Some(visited) = open.last_mut() {
        crate::cancel::check()?;
        let Some(child) = visited.waiting.next() else {
            open.pop();
            continue;
        };
        let name = text(&child);
        if visited.branch.contains(&name) {
            return Err(SqlError::new(SqlState::INVALID_RECURSION, "infinite recursion detected"));
        }
        let mut branch = visited.branch.clone();
        branch.push(name.clone());
        let level = branch.len() - 1;
        add(child, Some(&visited.parent), level, &branch);
        if goes_to(level + 1) {
            open.push(Visited {
                waiting: tree.children(&name)?.into_iter(),
                parent: name,
                branch,
            });
        }
    }
    Ok(FunctionRows {
        rows,
        fit: Fit::Exact("invalid connectby return type"),
    })
}

/// The rows of the functions that run a query of their own.
pub(crate) fn load(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> Option<SqlResult<FunctionRows>> {
    Some(match (name, values) {
        ("crosstab", [source, categories]) if !categories.is_null() && categories.as_integer().is_none() => {
            crosstab_by_category(reader, source, categories)
        }
        ("crosstab" | "crosstab2" | "crosstab3" | "crosstab4", [source, ..]) => crosstab(reader, source),
        ("connectby", values) => connect_by(reader, values),
        _ => return None,
    })
}

/// Numbers spread as a normal distribution with this mean and deviation, two at a time from
/// two even ones (the Box-Muller transform).
fn normal_numbers(count: i64, mean: f64, deviation: f64) -> SqlResult<Vec<Vec<Value>>> {
    let count = usize::try_from(count).map_err(|_| invalid("number of rows cannot be negative"))?;
    let mut rows = Vec::new();
    while rows.len() < count {
        if rows.len() % ROWS_BETWEEN_CHECKS == 0 {
            crate::cancel::check()?;
        }
        let radius = (-2.0 * (1.0 - crate::math_functions::random_double()?).ln()).sqrt();
        let angle = std::f64::consts::TAU * crate::math_functions::random_double()?;
        for part in [angle.cos(), angle.sin()] {
            if rows.len() < count {
                rows.push(vec![Value::Double(mean + deviation * radius * part)]);
            }
        }
    }
    Ok(rows)
}

/// The rows of the functions that need nothing but their arguments.
pub(crate) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    match (name, values) {
        ("normal_rand", [count, Value::Double(mean), Value::Double(deviation)]) => {
            Some(normal_numbers(count.as_integer()?, *mean, *deviation))
        }
        ("normal_rand", _) => Some(Ok(Vec::new())),
        ("int_array_enum", [Value::Array(array)]) => Some(Ok(crate::array_dimensions::leaves(array)
            .into_iter()
            .map(|item| vec![item.clone()])
            .collect())),
        _ => None,
    }
}
