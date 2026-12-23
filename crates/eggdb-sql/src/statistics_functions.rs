//! Statistics set by hand: PostgreSQL's `pg_restore_*_stats` and `pg_clear_*_stats`, which a dump
//! uses to give a restored database the planner's figures without an `ANALYZE`, and
//! `pg_mcv_list_items`, which reads the combinations of an extended statistics object.

use crate::arrays::{ArrayElement, ArrayValue};
use crate::column_statistics::{ColumnStatistics, ElementStatistics};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::json::{Json, Node};
use crate::plpgsql::RaiseLevel;
use crate::server_actions::ServerAction;
use crate::statistics::StatisticsChange;
use crate::string_functions::quote_literal;
use crate::types::{SqlType, Value};
use std::fmt::Write as _;

const TABLE_FIGURES: [&str; 4] = ["relpages", "reltuples", "relallvisible", "relallfrozen"];
const TABLE_ARGUMENTS: [&str; 3] = ["schemaname", "relname", "version"];
const COLUMN_ARGUMENTS: [&str; 6] = ["schemaname", "relname", "attname", "attnum", "inherited", "version"];

fn warn(message: &str) {
    crate::plpgsql::push_notice(RaiseLevel::Warning, message, &crate::pg_catalog::statement_settings());
}

/// The name and value pairs of a call.
struct Pairs<'v> {
    found: Vec<(String, &'v Value)>,
}

impl<'v> Pairs<'v> {
    fn new(values: &'v [Value]) -> SqlResult<Self> {
        let (pairs, []) = values.as_chunks::<2>() else {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "variadic arguments must be name/value pairs",
            )
            .with_hint("Provide an even number of variadic arguments that can be divided into pairs."));
        };
        let found = pairs
            .iter()
            .map(|[name, value]| match name.to_text() {
                Some(name) => Ok((name, value)),
                None => Err(SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "argument name cannot be null")),
            })
            .collect::<SqlResult<_>>()?;
        Ok(Self { found })
    }

    fn get(&self, name: &str) -> Option<&'v Value> {
        self.found
            .iter()
            .find(|(found, _)| found == name)
            .map(|(_, value)| *value)
            .filter(|value| !value.is_null())
    }

    fn required(&self, name: &str) -> SqlResult<String> {
        self.get(name).and_then(Value::to_text).ok_or_else(|| {
            SqlError::new(SqlState::INVALID_PARAMETER_VALUE, format!("argument \"{name}\" must not be null"))
        })
    }

    /// Whether every name is known; the unknown ones are only warned about.
    fn all_known(&self, known: &[&[&str]]) -> bool {
        let mut all = true;
        for (name, _) in &self.found {
            if !known.iter().any(|names| names.contains(&name.as_str())) {
                warn(&format!("unrecognized argument name: \"{name}\""));
                all = false;
            }
        }
        all
    }
}

/// The internal name of a table whose statistics the session may change.
fn changeable_table(schema: &str, name: &str) -> SqlResult<String> {
    let snapshot = crate::pg_catalog::require_snapshot()?;
    let entry = snapshot
        .find_relation(Some(schema), name)
        .and_then(|at| snapshot.relations.get(at))
        .ok_or_else(|| {
            SqlError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{schema}.{name}\" does not exist"))
        })?;
    if entry.table().is_none() {
        return Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("cannot modify statistics for relation \"{name}\""),
        ));
    }
    let owner = crate::roles::owner_of(&snapshot.access, &entry.internal)?;
    let is_owner = owner.is_some_and(|owner| crate::pg_catalog::session_belongs_to_any(&[owner.as_str()]));
    if !is_owner && !crate::pg_catalog::session_is_superuser() {
        return Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied for table {name}"),
        ));
    }
    Ok(entry.internal.clone())
}

/// The column's name, given as itself or by its number.
fn column_of(table: &str, pairs: &Pairs<'_>) -> SqlResult<String> {
    let snapshot = crate::pg_catalog::require_snapshot()?;
    let definition = snapshot
        .table_named(table)
        .and_then(|at| snapshot.relations.get(at))
        .and_then(|entry| entry.table());
    let columns = definition.map(|definition| definition.columns.as_slice()).unwrap_or_default();
    let found = match (pairs.get("attname"), pairs.get("attnum")) {
        (Some(_), Some(_)) => {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "cannot specify both \"attname\" and \"attnum\"",
            ));
        }
        (Some(name), None) => {
            let name = name.to_text().unwrap_or_default();
            columns.iter().find(|column| column.name == name).ok_or(name)
        }
        (None, Some(number)) => {
            let at = number.as_integer().and_then(|number| usize::try_from(number - 1).ok());
            at.and_then(|at| columns.get(at)).ok_or_else(|| number.to_text().unwrap_or_default())
        }
        (None, None) => {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "must specify either \"attname\" or \"attnum\"",
            ));
        }
    };
    found.map(|column| column.name.clone()).map_err(|name| {
        SqlError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{name}\" of relation \"{}\" does not exist", crate::schemas::base_name(table)),
        )
    })
}

/// One figure as a number; a value of another kind is warned about and left out.
fn number(name: &str, value: &Value, usable: &mut bool) -> Option<f64> {
    let found = value.as_float().filter(|number| number.is_finite());
    if found.is_none() {
        warn(&format!("argument \"{name}\" is not a number"));
        *usable = false;
    }
    found
}

fn array_of(name: &str, value: &Value, element: ArrayElement, usable: &mut bool) -> Option<Vec<Value>> {
    let array = match value {
        Value::Array(array) => Some((**array).clone()),
        other => match crate::types::parse_input(&other.to_text().unwrap_or_default(), SqlType::Array(element)) {
            Ok(Value::Array(array)) => Some(*array),
            _ => None,
        },
    };
    let items = array.map(|array| array.items).filter(|items| !items.iter().any(Value::is_null));
    if items.is_none() {
        warn(&format!("argument \"{name}\" is not an array of values without NULLs"));
        *usable = false;
    }
    items
}

fn texts(name: &str, value: &Value, usable: &mut bool) -> Option<Vec<String>> {
    let items = array_of(name, value, ArrayElement::Text, usable)?;
    Some(items.iter().filter_map(Value::to_text).collect())
}

fn shares(name: &str, value: &Value, usable: &mut bool) -> Option<Vec<f32>> {
    let items = array_of(name, value, ArrayElement::Real, usable)?;
    items.iter().map(|item| number(name, item, usable).map(|share| share as f32)).collect()
}

/// Two arrays that only mean something together; `None` when one is missing or they differ in
/// length.
fn paired(
    pairs: &Pairs<'_>,
    [values, frequencies]: [&str; 2],
    usable: &mut bool,
) -> Option<(Vec<String>, Vec<f32>)> {
    let (common, common_shares) = match (pairs.get(values), pairs.get(frequencies)) {
        (Some(common), Some(common_shares)) => (common, common_shares),
        (None, None) => return None,
        (Some(_), None) | (None, Some(_)) => {
            warn(&format!("\"{values}\" and \"{frequencies}\" must be specified together"));
            *usable = false;
            return None;
        }
    };
    let common = texts(values, common, usable)?;
    let common_shares = shares(frequencies, common_shares, usable)?;
    (common.len() <= common_shares.len()).then_some((common, common_shares))
}

fn restored_table(values: &[Value]) -> SqlResult<Value> {
    let pairs = Pairs::new(values)?;
    let table = changeable_table(&pairs.required("schemaname")?, &pairs.required("relname")?)?;
    let mut usable = pairs.all_known(&[&TABLE_ARGUMENTS, &TABLE_FIGURES]);
    for figure in TABLE_FIGURES {
        let Some(count) = pairs.get(figure).and_then(|value| number(figure, value, &mut usable)) else {
            continue;
        };
        if count < -1.0 {
            warn(&format!("argument \"{figure}\" must not be less than -1"));
            usable = false;
        } else if figure == "reltuples" {
            let rows = if count < 0.0 { None } else { Some(count as u64) };
            crate::server_actions::queue(ServerAction::Statistics(StatisticsChange::Rows {
                table: table.clone(),
                rows,
            }))?;
        }
    }
    Ok(Value::Boolean(usable))
}

fn restored_column(values: &[Value]) -> SqlResult<Value> {
    const FIGURES: [&str; 11] = [
        "null_frac",
        "avg_width",
        "n_distinct",
        "most_common_vals",
        "most_common_freqs",
        "histogram_bounds",
        "correlation",
        "most_common_elems",
        "most_common_elem_freqs",
        "elem_count_histogram",
        "range_length_histogram",
    ];
    let pairs = Pairs::new(values)?;
    let table = changeable_table(&pairs.required("schemaname")?, &pairs.required("relname")?)?;
    let column = column_of(&table, &pairs)?;
    let mut usable = pairs.all_known(&[&COLUMN_ARGUMENTS, &FIGURES, &["range_empty_frac", "range_bounds_histogram"]]);
    let mut figure = |name: &str, unknown: f64| {
        pairs.get(name).and_then(|value| number(name, value, &mut usable)).unwrap_or(unknown)
    };
    let null_fraction = figure("null_frac", 0.0).clamp(0.0, 1.0) as f32;
    let average_width = figure("avg_width", 0.0).clamp(0.0, f64::from(i32::MAX)) as i32;
    let distinct = figure("n_distinct", 0.0).max(-1.0) as f32;
    let correlation = pairs
        .get("correlation")
        .and_then(|value| number("correlation", value, &mut usable))
        .map(|correlation| correlation.clamp(-1.0, 1.0) as f32);
    let (most_common_values, most_common_frequencies) =
        paired(&pairs, ["most_common_vals", "most_common_freqs"], &mut usable).unwrap_or_default();
    let (common, frequencies) =
        paired(&pairs, ["most_common_elems", "most_common_elem_freqs"], &mut usable).unwrap_or_default();
    let histogram_bounds = pairs
        .get("histogram_bounds")
        .and_then(|value| texts("histogram_bounds", value, &mut usable))
        .filter(|bounds| bounds.len() != 1)
        .unwrap_or_default();
    let count_histogram = pairs
        .get("elem_count_histogram")
        .and_then(|value| shares("elem_count_histogram", value, &mut usable))
        .unwrap_or_default();
    crate::server_actions::queue(ServerAction::Statistics(StatisticsChange::Column {
        table,
        statistics: Box::new(ColumnStatistics {
            column,
            null_fraction,
            average_width,
            distinct,
            most_common_values,
            most_common_frequencies,
            histogram_bounds,
            correlation,
            elements: ElementStatistics {
                common,
                frequencies,
                count_histogram,
            },
        }),
    }))?;
    Ok(Value::Boolean(usable))
}

/// The value of one of these functions.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let named = |at: usize| values.get(at).and_then(Value::to_text).unwrap_or_default();
    let queued = |change: StatisticsChange| {
        crate::server_actions::queue(ServerAction::Statistics(change)).map(|()| Value::Text(String::new()))
    };
    Some(match name {
        "pg_restore_relation_stats" => restored_table(values),
        "pg_restore_attribute_stats" => restored_column(values),
        "pg_clear_relation_stats" => changeable_table(&named(0), &named(1))
            .and_then(|table| queued(StatisticsChange::Rows { table, rows: None })),
        "pg_clear_attribute_stats" => changeable_table(&named(0), &named(1)).and_then(|table| {
            let attribute = Value::Text(named(2));
            let pairs = Pairs {
                found: vec![("attname".to_owned(), &attribute)],
            };
            let column = column_of(&table, &pairs)?;
            queued(StatisticsChange::Forget { table, column })
        }),
        _ => return None,
    })
}

fn combination_row(at: usize, combination: &Node) -> Option<Vec<Value>> {
    let Json::Array(parts) = &combination.value else {
        return None;
    };
    let [Node { value: Json::Array(values), .. }, frequencies @ ..] = parts.as_slice() else {
        return None;
    };
    let share = |at: usize| match &frequencies.get(at)?.value {
        Json::Number(share) => share.parse().ok().map(Value::Double),
        _ => None,
    };
    let shown: Vec<Value> = values
        .iter()
        .map(|value| match &value.value {
            Json::String(text) => Value::Text(text.clone()),
            _ => Value::Null,
        })
        .collect();
    let nulls = shown.iter().map(|value| Value::Boolean(value.is_null())).collect();
    Some(vec![
        Value::Integer(i32::try_from(at).ok()?),
        Value::Array(Box::new(ArrayValue::new(ArrayElement::Text, shown))),
        Value::Array(Box::new(ArrayValue::new(ArrayElement::Boolean, nulls))),
        share(0)?,
        share(1).unwrap_or(Value::Null),
    ])
}

/// The rows of `pg_mcv_list_items`, from what `pg_statistic_ext_data.stxdmcv` holds.
pub(crate) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    let ("pg_mcv_list_items", [list]) = (name, values) else {
        return None;
    };
    let document = crate::json::parse_document(&list.to_text().unwrap_or_default());
    let found = document.ok().and_then(|document| match document.value {
        Json::Array(combinations) => {
            combinations.iter().enumerate().map(|(at, found)| combination_row(at, found)).collect()
        }
        _ => None,
    });
    Some(found.ok_or_else(|| {
        SqlError::new(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input for type pg_mcv_list")
    }))
}

fn array_literal(items: &[String]) -> String {
    let items = items.iter().map(|item| Value::Text(item.clone())).collect();
    let array = Value::Array(Box::new(ArrayValue::new(ArrayElement::Text, items)));
    quote_literal(&array.to_text().unwrap_or_default())
}

fn share_literal(shares: &[f32]) -> String {
    let shown: Vec<String> = shares.iter().map(f32::to_string).collect();
    format!("'{{{}}}'::real[]", shown.join(","))
}

fn statement(function: &str, table: &str, arguments: &str) -> String {
    format!(
        "SELECT * FROM pg_catalog.{function}('schemaname', {}, 'relname', {}{arguments});",
        quote_literal(crate::schemas::schema_of(table)),
        quote_literal(crate::schemas::base_name(table)),
    )
}

/// The statements that give a restored table the figures it has here.
pub(crate) fn restoring_statements(table: &str, rows: Option<u64>, columns: &[ColumnStatistics]) -> Vec<String> {
    let mut statements = Vec::with_capacity(columns.len() + 1);
    if let Some(rows) = rows {
        let arguments = format!(", 'reltuples', '{rows}'::real");
        statements.push(statement("pg_restore_relation_stats", table, &arguments));
    }
    for column in columns {
        let mut arguments = format!(
            ", 'attname', {}, 'inherited', false, 'null_frac', '{}'::real, 'avg_width', {}, 'n_distinct', '{}'::real",
            quote_literal(&column.column),
            column.null_fraction,
            column.average_width,
            column.distinct
        );
        let mut add = |name: &str, value: String| {
            let _ = write!(arguments, ", '{name}', {value}");
        };
        if !column.most_common_values.is_empty() {
            add("most_common_vals", array_literal(&column.most_common_values));
            add("most_common_freqs", share_literal(&column.most_common_frequencies));
        }
        if !column.histogram_bounds.is_empty() {
            add("histogram_bounds", array_literal(&column.histogram_bounds));
        }
        if let Some(correlation) = column.correlation {
            add("correlation", format!("'{correlation}'::real"));
        }
        if !column.elements.common.is_empty() {
            add("most_common_elems", array_literal(&column.elements.common));
            add("most_common_elem_freqs", share_literal(&column.elements.frequencies));
        }
        if !column.elements.count_histogram.is_empty() {
            add("elem_count_histogram", share_literal(&column.elements.count_histogram));
        }
        statements.push(statement("pg_restore_attribute_stats", table, &arguments));
    }
    statements
}

#[cfg(test)]
mod tests {
    use crate::memory_store::MemoryStore;
    use crate::server_view_tests::{farm, one, rows, run, state};
    use crate::{Dialect, Session};

    const COMMON: &str = "SELECT null_frac, n_distinct, most_common_vals, most_common_freqs FROM pg_stats \
                          WHERE tablename = 'hens' AND attname = 'name'";

    #[test]
    fn figures_given_by_hand_are_the_ones_the_planner_and_pg_stats_read() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        assert_eq!(
            one(
                &mut session,
                "SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 'hens', 'reltuples', 5000::real), \
                 pg_restore_attribute_stats('schemaname', 'public', 'relname', 'hens', 'attname', 'name', \
                 'inherited', false, 'null_frac', 0.5::real, 'avg_width', 4, 'n_distinct', 2::real, \
                 'most_common_vals', '{ada,\"b,c\"}'::text, 'most_common_freqs', '{0.25,0.125}'::real[])"
            ),
            "t|t"
        );
        assert_eq!(one(&mut session, "SELECT reltuples FROM pg_class WHERE relname = 'hens'"), "5000");
        assert_eq!(one(&mut session, COMMON), "0.5|2|{ada,\"b,c\"}|{0.25,0.125}");
        run(&mut session, &["SELECT pg_clear_attribute_stats('public', 'hens', 'name', false)"]);
        assert!(rows(&mut session, COMMON).is_empty());
        run(&mut session, &["BEGIN", "SELECT pg_clear_relation_stats('public', 'hens')", "ROLLBACK"]);
        assert_eq!(one(&mut session, "SELECT reltuples FROM pg_class WHERE relname = 'hens'"), "5000");
    }

    #[test]
    fn a_wrong_figure_is_left_out_and_a_wrong_table_refused() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        assert_eq!(
            one(
                &mut session,
                "SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 'hens', 'feathers', 1)"
            ),
            "f"
        );
        for (sql, code) in [
            ("SELECT pg_restore_relation_stats('schemaname', 'public', 'relname')", "22023"),
            ("SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 'geese')", "42P01"),
            ("SELECT pg_clear_attribute_stats('public', 'hens', 'beak', false)", "42703"),
        ] {
            assert_eq!(state(&mut session, sql), code, "{sql}");
        }
        crate::memory_store::use_seeded_random_bytes();
        run(&mut session, &["CREATE USER clerk WITH PASSWORD 'secret'"]);
        let mut clerk = Session::new(&store);
        clerk.identify_role("clerk", "eggdb").unwrap();
        assert_eq!(state(&mut clerk, "SELECT pg_clear_relation_stats('public', 'hens')"), "42501");
    }

    #[test]
    fn a_dump_with_statistics_restores_them() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        run(&mut session, &["UPDATE hens SET name = 'ada' WHERE id = 2", "ANALYZE hens"]);
        let shown = one(&mut session, COMMON);
        let mut plain = Vec::new();
        crate::dump::dump_sql(&mut session, Dialect::PostgreSql, &mut plain).unwrap();
        assert!(!String::from_utf8(plain).unwrap().contains("_stats("));
        let mut script = Vec::new();
        crate::dump::dump_sql_with_statistics(&mut session, &mut script).unwrap();
        let copy = MemoryStore::default();
        let mut restored = Session::new(&copy);
        restored.execute(&String::from_utf8(script).unwrap(), &mut |_| {}).unwrap();
        assert_eq!(one(&mut restored, COMMON), shown);
        assert_eq!(one(&mut restored, "SELECT reltuples FROM pg_class WHERE relname = 'hens'"), "3");
    }

    #[test]
    fn the_combinations_of_a_statistics_object_are_rows() {
        let store = MemoryStore::default();
        let mut session = farm(&store);
        run(
            &mut session,
            &[
                "CREATE TABLE towns (town text, land text)",
                "INSERT INTO towns VALUES ('paris', 'fr'), ('paris', 'fr'), ('rome', 'it'), ('rome', 'it')",
                "CREATE STATISTICS town_land (mcv) ON town, land FROM towns",
                "ANALYZE towns",
            ],
        );
        let shown = rows(
            &mut session,
            "SELECT m.values, m.nulls, m.frequency, m.base_frequency FROM pg_statistic_ext_data, \
             pg_mcv_list_items(stxdmcv) m ORDER BY m.values",
        );
        assert_eq!(shown, ["{paris,fr}|{f,f}|0.5|0.25", "{rome,it}|{f,f}|0.5|0.25"]);
    }
}
