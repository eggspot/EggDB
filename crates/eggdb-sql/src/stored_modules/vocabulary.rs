//! The tables over a full-text index's own terms: `fts5vocab` and `fts4aux`.

use super::fts4::Fts4Table;
use super::fts5::every_fts5_term;
use super::fts5_index::{Detail, MAIN_INDEX, decode_places};
use super::{StoredTable, dequoted, malformed, shown_column, wrong};
use crate::error::SqlResult;
use crate::native_tables::{
    NativeChange, NativeColumn, NativeConstraint, NativeOperator, NativeRowSink,
    module_and_arguments, text_of,
};
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::types::Value;
use std::collections::BTreeMap;

fn unchanged() -> SqlResult<(usize, Option<i64>)> {
    Err(wrong("table may not be modified"))
}

fn indexed_table(arguments: &[String]) -> Option<(String, Option<&String>)> {
    let (table, rest) = match arguments {
        [table] => (table, None),
        [table, last] => (table, Some(last)),
        [_, table, last] => (table, Some(last)),
        _ => return None,
    };
    Some((dequoted(table).to_lowercase(), rest))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Row,
    Column,
    Instance,
}

/// `fts5vocab(table, row | col | instance)`.
pub(crate) struct Fts5Vocabulary {
    table: String,
    shape: Shape,
}

impl Fts5Vocabulary {
    pub(crate) fn new(arguments: &[String]) -> SqlResult<Self> {
        let (table, shape) = indexed_table(arguments)
            .and_then(|(table, shape)| Some((table, dequoted(shape?).to_ascii_lowercase())))
            .ok_or_else(|| wrong("wrong number of vtable arguments"))?;
        Ok(Self {
            table,
            shape: match shape.as_str() {
                "row" => Shape::Row,
                "col" => Shape::Column,
                "instance" => Shape::Instance,
                other => return Err(wrong(format!("fts5vocab: unknown table type: '{other}'"))),
            },
        })
    }
}

impl StoredTable for Fts5Vocabulary {
    fn columns(&self) -> Vec<NativeColumn> {
        let names: &[&str] = match self.shape {
            Shape::Row => &["term", "doc", "cnt"],
            Shape::Column => &["term", "col", "doc", "cnt"],
            Shape::Instance => &["term", "doc", "col", "offset"],
        };
        names.iter().map(|name| shown_column(name, "")).collect()
    }

    fn shadows(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        _: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()> {
        let (table, terms) = every_fts5_term(reader, &self.table)?;
        let mut number = 0;
        let mut send = |row: Vec<Value>| {
            number += 1;
            sink(number, row)
        };
        let columns = table.column_names();
        let column_name = |column: u32| {
            columns
                .get(column as usize)
                .map_or(Value::Null, |name| Value::Text(name.clone()))
        };
        for (term, postings) in terms {
            if term.first() != Some(&MAIN_INDEX) {
                continue;
            }
            let shown = Value::Text(String::from_utf8_lossy(&term[1..]).into_owned());
            let mut by_column: BTreeMap<u32, (i64, i64)> = BTreeMap::new();
            let mut total = 0;
            for (rowid, posting) in &postings {
                let places = decode_places(&posting.places, table.detail())?;
                total += places.len() as i64;
                let mut last = None;
                for (column, offset) in places {
                    if self.shape == Shape::Instance {
                        let offset = if table.detail() == Detail::Full {
                            Value::BigInt(i64::from(offset))
                        } else {
                            Value::Null
                        };
                        let row = vec![
                            shown.clone(),
                            Value::BigInt(*rowid),
                            column_name(column),
                            offset,
                        ];
                        if !send(row) {
                            return Ok(());
                        }
                    }
                    let counts = by_column.entry(column).or_default();
                    counts.0 += i64::from(last != Some(column));
                    counts.1 += 1;
                    last = Some(column);
                }
            }
            let rows: Vec<Vec<Value>> = match self.shape {
                Shape::Instance => Vec::new(),
                Shape::Row => vec![vec![
                    shown,
                    Value::BigInt(postings.len() as i64),
                    Value::BigInt(total),
                ]],
                Shape::Column => by_column
                    .into_iter()
                    .map(|(column, (documents, places))| {
                        vec![
                            shown.clone(),
                            column_name(column),
                            Value::BigInt(documents),
                            Value::BigInt(places),
                        ]
                    })
                    .collect(),
            };
            for row in rows {
                if !send(row) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn change(
        &self,
        _: &mut dyn KeyValueWrite,
        _: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        unchanged()
    }
}

/// `fts4aux(table)`: each term of an FTS3 or FTS4 table with how often it stands in each
/// column, `*` for all of them.
pub(crate) struct Fts4Terms {
    table: String,
}

impl Fts4Terms {
    pub(crate) fn new(arguments: &[String]) -> SqlResult<Self> {
        let table = match arguments {
            [table] | [_, table] => dequoted(table).to_lowercase(),
            _ => return Err(wrong("invalid arguments to fts4aux constructor")),
        };
        Ok(Self { table })
    }
}

impl StoredTable for Fts4Terms {
    fn columns(&self) -> Vec<NativeColumn> {
        let mut columns: Vec<NativeColumn> = ["term", "col", "documents", "occurrences"]
            .iter()
            .map(|name| shown_column(name, ""))
            .collect();
        columns.push(super::hidden_column("languageid"));
        columns
    }

    fn shadows(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    fn rows(
        &self,
        reader: &dyn KeyValueRead,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> SqlResult<()> {
        let missing = || wrong(format!("no such table: main.{}", self.table));
        let text = text_of(reader, &self.table)?.ok_or_else(missing)?;
        let (module, arguments) = module_and_arguments(&text).ok_or_else(malformed)?;
        if !matches!(module.as_str(), "fts3" | "fts4") {
            return Err(missing());
        }
        let exact = constraints
            .iter()
            .find(|found| found.column == Some(0) && found.operator == NativeOperator::Equal)
            .map(|found| super::text_in(&found.value));
        let table = Fts4Table::new(&self.table, &arguments, module == "fts4")?;
        let (_, terms) = table.vocabulary(reader)?;
        let mut number = 0;
        for (term, documents) in terms {
            let term = String::from_utf8_lossy(&term).into_owned();
            if exact.as_ref().is_some_and(|exact| *exact != term) {
                continue;
            }
            let mut by_column: BTreeMap<u32, (i64, i64)> = BTreeMap::new();
            let mut total = 0;
            for places in documents.values() {
                let mut last = None;
                for (column, _) in places {
                    let counts = by_column.entry(*column).or_default();
                    counts.0 += i64::from(last != Some(*column));
                    counts.1 += 1;
                    last = Some(*column);
                    total += 1;
                }
            }
            let every = (Value::Text("*".to_owned()), documents.len() as i64, total);
            let rows = std::iter::once(every).chain(by_column.into_iter().map(
                |(column, (documents, places))| {
                    (Value::BigInt(i64::from(column)), documents, places)
                },
            ));
            for (column, documents, places) in rows {
                number += 1;
                let row = vec![
                    Value::Text(term.clone()),
                    column,
                    Value::BigInt(documents),
                    Value::BigInt(places),
                    Value::BigInt(0),
                ];
                if !sink(number, row) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn change(
        &self,
        _: &mut dyn KeyValueWrite,
        _: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        unchanged()
    }
}
