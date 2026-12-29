use crate::ast::Name;
use crate::column_statistics::{ColumnStatistics, EveryColumnStatistics, RowSample};
use crate::encoding::{NAMESPACE, TableDefinition, decode_row, prefix_end, rows_prefix};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::session::QueryResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::collections::HashMap;

pub(crate) const STATISTICS_SPACE: u8 = 0x10;
const RECORD_VERSION: u8 = 1;
const RECORD_WITH_COLUMNS: u8 = 2;
const RECORD_WITH_ELEMENTS: u8 = 3;

/// The row count of a table that has figures for its columns only.
const UNKNOWN_ROWS: u64 = u64::MAX;

/// A change to a table's statistics that a function asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StatisticsChange {
    /// `None` forgets the count.
    Rows {
        table: String,
        rows: Option<u64>,
    },
    Column {
        table: String,
        statistics: Box<ColumnStatistics>,
    },
    Forget {
        table: String,
        column: String,
    },
}

impl StatisticsChange {
    pub(crate) fn apply(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        let (Self::Rows { table, .. } | Self::Column { table, .. } | Self::Forget { table, .. }) =
            self;
        let key = statistics_key(table);
        let (mut rows, mut columns) = match writer.get(&key)? {
            Some(bytes) => (decode(&bytes)?, decode_columns(&bytes)?),
            None => (UNKNOWN_ROWS, Vec::new()),
        };
        match self {
            Self::Rows { rows: given, .. } => rows = given.unwrap_or(UNKNOWN_ROWS),
            Self::Column { statistics, .. } => {
                match columns
                    .iter_mut()
                    .find(|known| known.column == statistics.column)
                {
                    Some(known) => known.clone_from(statistics),
                    None => columns.push((**statistics).clone()),
                }
            }
            Self::Forget { column, .. } => columns.retain(|known| known.column != *column),
        }
        if rows == UNKNOWN_ROWS && columns.is_empty() {
            return writer.delete(&key).map(drop);
        }
        writer.put(&key, &encode(rows, &columns))
    }
}

fn statistics_key(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(STATISTICS_SPACE);
    key.extend_from_slice(table.as_bytes());
    key
}

fn encode(rows: u64, columns: &[ColumnStatistics]) -> Vec<u8> {
    let mut out = vec![RECORD_WITH_ELEMENTS];
    out.extend_from_slice(&rows.to_le_bytes());
    crate::column_statistics::encode_into(&mut out, columns);
    out
}

fn split(bytes: &[u8]) -> SqlResult<(u8, u64, &[u8])> {
    let (version, rest) = match bytes {
        [
            version @ (RECORD_VERSION | RECORD_WITH_COLUMNS | RECORD_WITH_ELEMENTS),
            rest @ ..,
        ] if rest.len() >= 8 => (*version, rest),
        _ => return Err(crate::encoding::corrupt("table statistics")),
    };
    let (count, columns) = rest.split_at(8);
    if version == RECORD_VERSION && !columns.is_empty() {
        return Err(crate::encoding::corrupt("table statistics"));
    }
    let mut word = [0u8; 8];
    word.copy_from_slice(count);
    Ok((version, u64::from_le_bytes(word), columns))
}

fn decode(bytes: &[u8]) -> SqlResult<u64> {
    split(bytes).map(|(_, rows, _)| rows)
}

fn decode_columns(bytes: &[u8]) -> SqlResult<Vec<ColumnStatistics>> {
    let (version, _, columns) = split(bytes)?;
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    if version == RECORD_WITH_COLUMNS {
        return crate::column_statistics::decode_without_elements(columns);
    }
    crate::column_statistics::decode(columns)
}

fn sampled_rows(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    progress: &crate::progress::Reporter,
) -> SqlResult<RowSample> {
    let prefix = rows_prefix(table.id);
    let mut sample = RowSample::new(u64::from(table.id).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut failure = None;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |_, value| match decode_row(value, &table.columns) {
            Ok(row) => {
                sample.offer(row);
                progress.row("sample_blks_scanned");
                Ok(true)
            }
            Err(error) => {
                failure = Some(error);
                Ok(false)
            }
        },
    )?;
    match failure {
        Some(error) => Err(error),
        None => Ok(sample),
    }
}

pub(crate) fn analyze(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    names: &[Name],
) -> SqlResult<QueryResult> {
    let chosen: Vec<TableDefinition> = if names.is_empty() {
        crate::indexes::every_table(writer)?
    } else {
        let mut chosen = Vec::with_capacity(names.len());
        for name in names {
            let Some(table) = tables.table(writer, &name.text)? else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("relation \"{}\" does not exist", name.text),
                )
                .at(name.position));
            };
            chosen.push((*table).clone());
        }
        chosen
    };
    let mut analyzed = Vec::with_capacity(chosen.len());
    for table in chosen {
        if crate::temp_tables::is_temp_table(&table.name) {
            continue;
        }
        let started = eggdb_platform_core::time::Instant::now();
        let progress = crate::progress::Reporter::start(
            "ANALYZE",
            &table.name,
            &[("phase", "acquiring sample rows")],
        );
        let sample = sampled_rows(writer, &table, &progress)?;
        progress.phase("computing statistics");
        let mut columns = sample.statistics(&table.columns);
        for (position, column) in columns.iter_mut().enumerate() {
            if !crate::column_encryption::shows_values(&table, position) {
                column.hide_values();
            }
        }
        writer.put(
            &statistics_key(&table.name),
            &encode(sample.total_rows(), &columns),
        )?;
        crate::extended_statistics::analyze_table(writer, &table, &sample.row_values())?;
        crate::usage_counters::analyzed(table.id, started.elapsed().as_secs_f64() * 1000.0);
        analyzed.push(table.name);
    }
    if crate::constraints::current_dialect() == crate::Dialect::MySql {
        let columns = ["Table", "Op", "Msg_type", "Msg_text"]
            .iter()
            .map(|name| crate::OutputColumn {
                name: (*name).to_owned(),
                sql_type: Some(crate::types::SqlType::Text),
            })
            .collect();
        let rows = analyzed
            .into_iter()
            .map(|table| {
                vec![
                    Value::Text(table),
                    Value::Text("analyze".to_owned()),
                    Value::Text("status".to_owned()),
                    Value::Text("OK".to_owned()),
                ]
            })
            .collect();
        return Ok(QueryResult::rows("ANALYZE".to_owned(), columns, rows));
    }
    Ok(QueryResult::command("ANALYZE"))
}

pub(crate) fn every_row_count(reader: &dyn KeyValueRead) -> SqlResult<HashMap<String, u64>> {
    let prefix = statistics_key("");
    let mut counts = HashMap::new();
    let mut failure = None;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let decoded = std::str::from_utf8(&key[prefix.len()..])
                .map_err(|_| crate::encoding::corrupt("table statistics"))
                .and_then(|table| Ok((table.to_owned(), decode(value)?)));
            match decoded {
                Ok((table, rows)) => {
                    if rows != UNKNOWN_ROWS {
                        counts.insert(table, rows);
                    }
                    Ok(true)
                }
                Err(error) => {
                    failure = Some(error);
                    Ok(false)
                }
            }
        },
    )?;
    match failure {
        Some(error) => Err(error),
        None => Ok(counts),
    }
}

pub(crate) fn every_column_statistics(
    reader: &dyn KeyValueRead,
) -> SqlResult<EveryColumnStatistics> {
    let prefix = statistics_key("");
    let mut every = HashMap::new();
    let mut failure = None;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let decoded = std::str::from_utf8(&key[prefix.len()..])
                .map_err(|_| crate::encoding::corrupt("table statistics"))
                .and_then(|table| Ok((table.to_owned(), decode_columns(value)?)));
            match decoded {
                Ok((table, columns)) => {
                    if !columns.is_empty() {
                        every.insert(table, columns);
                    }
                    Ok(true)
                }
                Err(error) => {
                    failure = Some(error);
                    Ok(false)
                }
            }
        },
    )?;
    match failure {
        Some(error) => Err(error),
        None => Ok(every),
    }
}

pub(crate) fn forget(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    writer.delete(&statistics_key(table))?;
    crate::extended_statistics::forget_table(writer, table)
}

pub(crate) fn rename(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    if let Some(bytes) = writer.get(&statistics_key(from))? {
        forget(writer, from)?;
        writer.put(&statistics_key(to), &bytes)?;
    }
    Ok(())
}
