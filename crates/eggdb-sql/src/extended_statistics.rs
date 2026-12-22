use crate::ast::{ExtendedStatistics, Name};
use crate::encoding::{NAMESPACE, TableDefinition, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::session::QueryResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{Value, equality_key};
use std::collections::HashMap;

const EXTENDED_STATISTICS_SPACE: u8 = 0x1A;
const RECORD_VERSION: u8 = 1;
const RECORD_WITH_MCV: u8 = 2;
pub(crate) const KIND_NDISTINCT: u8 = 1;
pub(crate) const KIND_DEPENDENCIES: u8 = 2;
pub(crate) const KIND_MCV: u8 = 4;
pub(crate) const EVERY_KIND: u8 = KIND_NDISTINCT | KIND_DEPENDENCIES | KIND_MCV;
const MOST_COLUMNS: usize = 8;
const MOST_MCV_ITEMS: usize = 100;

/// One `CREATE STATISTICS` object (D1137): its table, columns and kinds, and what the last
/// `ANALYZE` of the table found.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExtendedObject {
    pub(crate) name: String,
    pub(crate) table: String,
    pub(crate) columns: Vec<String>,
    pub(crate) kinds: u8,
    pub(crate) distinct: Option<f64>,
    pub(crate) dependencies: Vec<(usize, usize, f64)>,
    /// The most common combinations of the columns' values, as text in column order, each with
    /// the share of rows holding it, most common first (the `mcv` kind).
    pub(crate) mcv: Vec<(Vec<String>, f64)>,
}

fn key(name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(EXTENDED_STATISTICS_SPACE);
    key.extend_from_slice(name.as_bytes());
    key
}

fn push_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&u32::try_from(text.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn encode(object: &ExtendedObject) -> Vec<u8> {
    let mut out = vec![RECORD_WITH_MCV, object.kinds];
    push_text(&mut out, &object.table);
    out.push(u8::try_from(object.columns.len()).unwrap_or(u8::MAX));
    for column in &object.columns {
        push_text(&mut out, column);
    }
    out.extend_from_slice(&object.distinct.unwrap_or(-1.0).to_le_bytes());
    out.push(u8::try_from(object.dependencies.len()).unwrap_or(u8::MAX));
    for (from, to, degree) in &object.dependencies {
        out.push(u8::try_from(*from).unwrap_or(u8::MAX));
        out.push(u8::try_from(*to).unwrap_or(u8::MAX));
        out.extend_from_slice(&degree.to_le_bytes());
    }
    out.push(u8::try_from(object.mcv.len()).unwrap_or(u8::MAX));
    for (values, frequency) in object.mcv.iter().take(usize::from(u8::MAX)) {
        for value in values.iter().take(object.columns.len()) {
            push_text(&mut out, value);
        }
        out.extend_from_slice(&frequency.to_le_bytes());
    }
    out
}

struct Reader<'b> {
    bytes: &'b [u8],
}

impl<'b> Reader<'b> {
    fn take(&mut self, count: usize) -> SqlResult<&'b [u8]> {
        if self.bytes.len() < count {
            return Err(crate::encoding::corrupt("extended statistics"));
        }
        let (taken, rest) = self.bytes.split_at(count);
        self.bytes = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> SqlResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn text(&mut self) -> SqlResult<String> {
        let mut word = [0u8; 4];
        word.copy_from_slice(self.take(4)?);
        let length = usize::try_from(u32::from_le_bytes(word)).unwrap_or(usize::MAX);
        String::from_utf8(self.take(length)?.to_vec()).map_err(|_| crate::encoding::corrupt("extended statistics"))
    }

    fn number(&mut self) -> SqlResult<f64> {
        let mut word = [0u8; 8];
        word.copy_from_slice(self.take(8)?);
        Ok(f64::from_le_bytes(word))
    }
}

fn decode(name: &str, bytes: &[u8]) -> SqlResult<ExtendedObject> {
    let mut reader = Reader { bytes };
    let version = reader.byte()?;
    if version != RECORD_VERSION && version != RECORD_WITH_MCV {
        return Err(crate::encoding::corrupt("extended statistics"));
    }
    let kinds = reader.byte()?;
    let table = reader.text()?;
    let count = usize::from(reader.byte()?);
    let mut columns = Vec::with_capacity(count);
    for _ in 0..count {
        columns.push(reader.text()?);
    }
    let distinct = Some(reader.number()?).filter(|value| *value >= 0.0);
    let pairs = usize::from(reader.byte()?);
    let mut dependencies = Vec::with_capacity(pairs);
    for _ in 0..pairs {
        let from = usize::from(reader.byte()?);
        let to = usize::from(reader.byte()?);
        dependencies.push((from, to, reader.number()?));
    }
    let mut mcv = Vec::new();
    if version == RECORD_WITH_MCV {
        let items = usize::from(reader.byte()?);
        for _ in 0..items {
            let mut values = Vec::with_capacity(columns.len());
            for _ in 0..columns.len() {
                values.push(reader.text()?);
            }
            mcv.push((values, reader.number()?));
        }
    }
    if !reader.bytes.is_empty() {
        return Err(crate::encoding::corrupt("extended statistics"));
    }
    Ok(ExtendedObject {
        name: name.to_owned(),
        table,
        columns,
        kinds,
        distinct,
        dependencies,
        mcv,
    })
}

/// Every extended statistics object, by the table it describes.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<HashMap<String, Vec<ExtendedObject>>> {
    let prefix = key("");
    let mut every: HashMap<String, Vec<ExtendedObject>> = HashMap::new();
    let mut failure = None;
    reader.scan(&prefix, &prefix_end(&prefix), ScanDirection::Forward, &mut |stored, value| {
        let name = String::from_utf8_lossy(&stored[prefix.len()..]).into_owned();
        match decode(&name, value) {
            Ok(object) => {
                every.entry(object.table.clone()).or_default().push(object);
                Ok(true)
            }
            Err(error) => {
                failure = Some(error);
                Ok(false)
            }
        }
    })?;
    match failure {
        Some(error) => Err(error),
        None => Ok(every),
    }
}

fn duplicate(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::DUPLICATE_OBJECT,
        format!("statistics object \"{}\" already exists", name.text),
    )
    .at(name.position)
}

/// Runs `CREATE STATISTICS` and `DROP STATISTICS` (D1137).
pub(crate) fn run(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    command: &ExtendedStatistics,
) -> SqlResult<QueryResult> {
    match command {
        ExtendedStatistics::Create {
            name,
            if_not_exists,
            kinds,
            columns,
            table,
        } => {
            if writer.get(&key(&name.text))?.is_some() {
                if *if_not_exists {
                    return Ok(QueryResult::command("CREATE STATISTICS").with_notice(format!(
                        "NOTICE:  statistics object \"{}\" already exists, skipping",
                        name.text
                    )));
                }
                return Err(duplicate(name));
            }
            let definition = tables.require(writer, table)?;
            if columns.len() < 2 {
                return Err(SqlError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "extended statistics require at least 2 columns",
                )
                .at(name.position));
            }
            if columns.len() > MOST_COLUMNS {
                return Err(SqlError::new(
                    SqlState::TOO_MANY_COLUMNS,
                    format!("cannot have more than {MOST_COLUMNS} columns in statistics"),
                )
                .at(name.position));
            }
            for column in columns {
                if definition.column_index(&column.text).is_none() {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!("column \"{}\" does not exist", column.text),
                    )
                    .at(column.position));
                }
            }
            let object = ExtendedObject {
                name: name.text.clone(),
                table: definition.name.clone(),
                columns: columns.iter().map(|column| column.text.clone()).collect(),
                kinds: if *kinds == 0 { EVERY_KIND } else { *kinds },
                distinct: None,
                dependencies: Vec::new(),
                mcv: Vec::new(),
            };
            writer.put(&key(&name.text), &encode(&object))?;
            Ok(QueryResult::command("CREATE STATISTICS"))
        }
        ExtendedStatistics::Drop { names, if_exists } => {
            let mut result = QueryResult::command("DROP STATISTICS");
            for name in names {
                if !writer.delete(&key(&name.text))? {
                    if *if_exists {
                        result = result.with_notice(format!(
                            "NOTICE:  statistics object \"{}\" does not exist, skipping",
                            name.text
                        ));
                        continue;
                    }
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("statistics object \"{}\" does not exist", name.text),
                    )
                    .at(name.position));
                }
            }
            Ok(result)
        }
    }
}

/// Gives the table `target` a statistics object like each one `source` has, under a name of its
/// own.
pub(crate) fn copy_objects(
    writer: &mut dyn KeyValueWrite,
    source: &str,
    target: &str,
) -> SqlResult<()> {
    let Some(objects) = every(writer)?.remove(source) else {
        return Ok(());
    };
    for object in objects {
        let base = format!(
            "{}_{}_stat",
            crate::schemas::base_name(target),
            object.columns.join("_")
        );
        let schema = crate::schemas::schema_of(target);
        let mut name = crate::schemas::qualified(schema, &base);
        let mut suffix = 0u32;
        while writer.get(&key(&name))?.is_some() {
            suffix += 1;
            name = crate::schemas::qualified(schema, &format!("{base}{suffix}"));
        }
        let copy = ExtendedObject {
            name: name.clone(),
            table: target.to_owned(),
            distinct: None,
            dependencies: Vec::new(),
            mcv: Vec::new(),
            ..object
        };
        writer.put(&key(&name), &encode(&copy))?;
    }
    Ok(())
}

fn tuple_key(row: &[Value], positions: &[usize]) -> Vec<u8> {
    let mut key = Vec::new();
    for &at in positions {
        if let Some(value) = row.get(at) {
            equality_key(&mut key, value);
            key.push(0xFF);
        }
    }
    key
}

/// The share of rows in which column `from` decides column `to`: the rows of every group of
/// equal `from` values that all hold one `to` value, over all rows, as PostgreSQL measures a
/// functional dependency.
pub(crate) fn dependency_degree(rows: &[&[Value]], from: usize, to: usize) -> f64 {
    if rows.is_empty() {
        return 0.0;
    }
    let mut groups: HashMap<Vec<u8>, (Vec<u8>, usize, bool)> = HashMap::new();
    for row in rows {
        let group = tuple_key(row, &[from]);
        let value = tuple_key(row, &[to]);
        let entry = groups.entry(group).or_insert_with(|| (value.clone(), 0, true));
        entry.1 += 1;
        if entry.0 != value {
            entry.2 = false;
        }
    }
    let decided: usize = groups.values().filter(|(_, _, single)| *single).map(|(_, count, _)| *count).sum();
    decided as f64 / rows.len() as f64
}

/// Recomputes the extended statistics of `table` from `rows`, a sample of its rows in column
/// order, as part of `ANALYZE`.
pub(crate) fn analyze_table(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    rows: &[&[Value]],
) -> SqlResult<()> {
    let objects = every(writer)?.remove(&table.name).unwrap_or_default();
    for mut object in objects {
        let positions: Vec<usize> = object
            .columns
            .iter()
            .filter_map(|column| table.column_index(column))
            .collect();
        if positions.len() != object.columns.len() {
            continue;
        }
        if object.kinds & KIND_NDISTINCT != 0 {
            let mut seen = std::collections::HashSet::new();
            for row in rows {
                seen.insert(tuple_key(row, &positions));
            }
            object.distinct = Some(seen.len() as f64);
        }
        object.dependencies.clear();
        if object.kinds & KIND_DEPENDENCIES != 0 {
            for (from_slot, &from) in positions.iter().enumerate() {
                for (to_slot, &to) in positions.iter().enumerate() {
                    if from_slot != to_slot {
                        object
                            .dependencies
                            .push((from_slot, to_slot, dependency_degree(rows, from, to)));
                    }
                }
            }
        }
        object.mcv = if object.kinds & KIND_MCV != 0 {
            most_common_combinations(rows, &positions)
        } else {
            Vec::new()
        };
        writer.put(&key(&object.name), &encode(&object))?;
    }
    Ok(())
}

/// The most common combinations of the values at `positions` in `rows`, as text, with the share
/// of rows holding each, most common first; combinations seen once are left out, as PostgreSQL
/// leaves them out of an `mcv` list built from a sample.
fn most_common_combinations(rows: &[&[Value]], positions: &[usize]) -> Vec<(Vec<String>, f64)> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut counted: HashMap<Vec<u8>, (Vec<String>, usize)> = HashMap::new();
    for row in rows {
        let entry = counted.entry(tuple_key(row, positions)).or_insert_with(|| {
            let texts = positions
                .iter()
                .map(|&at| row.get(at).and_then(Value::to_text).unwrap_or_default())
                .collect();
            (texts, 0)
        });
        entry.1 += 1;
    }
    let mut common: Vec<(Vec<String>, usize)> = counted.into_values().filter(|(_, count)| *count > 1).collect();
    common.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    common.truncate(MOST_MCV_ITEMS);
    let total = rows.len() as f64;
    common
        .into_iter()
        .map(|(values, count)| (values, count as f64 / total))
        .collect()
}

/// The share of rows matching equalities `column = value` on columns of one table, from the
/// `mcv` list of an object that covers every one of the columns: the shares of the common
/// combinations that hold all the values. `None` when no object covers them, or when none of
/// its common combinations matches, which leaves the estimate to the other statistics.
pub(crate) fn mcv_selectivity(objects: &[ExtendedObject], values: &[(String, String)]) -> Option<f64> {
    let mut best: Option<f64> = None;
    for object in objects.iter().filter(|object| !object.mcv.is_empty()) {
        let slots: Option<Vec<(usize, &str)>> = values
            .iter()
            .map(|(column, value)| {
                object
                    .columns
                    .iter()
                    .position(|name| name == column)
                    .map(|slot| (slot, value.as_str()))
            })
            .collect();
        let Some(slots) = slots else {
            continue;
        };
        let share: f64 = object
            .mcv
            .iter()
            .filter(|(texts, _)| slots.iter().all(|&(slot, value)| texts.get(slot).is_some_and(|text| text == value)))
            .map(|(_, frequency)| frequency)
            .sum();
        if share > 0.0 {
            best = Some(best.map_or(share, |known| known.min(share)));
        }
    }
    best
}

/// Forgets the extended statistics of a dropped table.
pub(crate) fn forget_table(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    for object in every(writer)?.remove(table).unwrap_or_default() {
        writer.delete(&key(&object.name))?;
    }
    Ok(())
}

/// The combined selectivity of equalities on several columns of one table, given each
/// column's own selectivity: PostgreSQL's dependency formula
/// `P(a, b) = P(a) * (f + (1 - f) * P(b))` for the strongest dependency `a -> b` an object
/// records between two of the columns, the rest multiplied in as independent.
pub(crate) fn combined_selectivity(objects: &[ExtendedObject], equalities: &[(String, f64)]) -> f64 {
    let independent: f64 = equalities.iter().map(|(_, share)| share).product();
    let mut best = independent;
    for object in objects {
        for (from, to, degree) in &object.dependencies {
            let (Some(from_name), Some(to_name)) = (object.columns.get(*from), object.columns.get(*to)) else {
                continue;
            };
            let share_of = |name: &str| equalities.iter().find(|(column, _)| column == name).map(|(_, share)| *share);
            let (Some(from_share), Some(to_share)) = (share_of(from_name), share_of(to_name)) else {
                continue;
            };
            let rest: f64 = equalities
                .iter()
                .filter(|(column, _)| column != from_name && column != to_name)
                .map(|(_, share)| share)
                .product();
            let combined = from_share * (degree + (1.0 - degree) * to_share) * rest;
            if combined > best {
                best = combined;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::{ExtendedObject, combined_selectivity, decode, dependency_degree, encode, mcv_selectivity, most_common_combinations};
    use crate::types::Value;

    #[test]
    fn a_city_decides_its_country_but_not_the_other_way() {
        let rows: Vec<Vec<Value>> = vec![
            vec![Value::Text("paris".into()), Value::Text("fr".into())],
            vec![Value::Text("paris".into()), Value::Text("fr".into())],
            vec![Value::Text("lyon".into()), Value::Text("fr".into())],
            vec![Value::Text("rome".into()), Value::Text("it".into())],
        ];
        let rows: Vec<&[Value]> = rows.iter().map(Vec::as_slice).collect();
        assert!((dependency_degree(&rows, 0, 1) - 1.0).abs() < 1e-9);
        assert!((dependency_degree(&rows, 1, 0) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn a_full_dependency_keeps_the_stronger_selectivity_and_records_round_trip() {
        let object = ExtendedObject {
            name: "s".into(),
            table: "t".into(),
            columns: vec!["city".into(), "country".into()],
            kinds: 3,
            distinct: Some(3.0),
            dependencies: vec![(0, 1, 1.0), (1, 0, 0.25)],
            mcv: vec![(vec!["paris".into(), "fr".into()], 0.5)],
        };
        let combined = combined_selectivity(
            std::slice::from_ref(&object),
            &[("city".into(), 0.01), ("country".into(), 0.2)],
        );
        assert!((combined - 0.01).abs() < 1e-12);
        assert_eq!(decode("s", &encode(&object)).unwrap(), object);
    }

    #[test]
    fn common_combinations_answer_equalities_on_the_columns_they_cover() {
        let rows: Vec<Vec<Value>> = vec![
            vec![Value::Text("paris".into()), Value::Text("fr".into())],
            vec![Value::Text("paris".into()), Value::Text("fr".into())],
            vec![Value::Text("paris".into()), Value::Text("fr".into())],
            vec![Value::Text("rome".into()), Value::Text("it".into())],
            vec![Value::Text("rome".into()), Value::Text("it".into())],
            vec![Value::Text("oslo".into()), Value::Text("no".into())],
        ];
        let rows: Vec<&[Value]> = rows.iter().map(Vec::as_slice).collect();
        let mcv = most_common_combinations(&rows, &[0, 1]);
        assert_eq!(mcv.len(), 2);
        assert_eq!(mcv[0].0, vec!["paris".to_owned(), "fr".to_owned()]);
        assert!((mcv[0].1 - 0.5).abs() < 1e-12);
        let object = ExtendedObject {
            name: "s".into(),
            table: "t".into(),
            columns: vec!["city".into(), "country".into()],
            kinds: 4,
            distinct: None,
            dependencies: Vec::new(),
            mcv,
        };
        let both = [("city".to_owned(), "rome".to_owned()), ("country".to_owned(), "it".to_owned())];
        let share = mcv_selectivity(std::slice::from_ref(&object), &both).unwrap();
        assert!((share - 2.0 / 6.0).abs() < 1e-12);
        let unmatched = [("city".to_owned(), "rome".to_owned()), ("country".to_owned(), "fr".to_owned())];
        assert_eq!(mcv_selectivity(std::slice::from_ref(&object), &unmatched), None);
        let uncovered = [("city".to_owned(), "rome".to_owned()), ("zip".to_owned(), "1".to_owned())];
        assert_eq!(mcv_selectivity(std::slice::from_ref(&object), &uncovered), None);
    }
}
