//! A database whose tables live in an SQLite file: [`read_sqlite_file`] reads the file's
//! tables, indexes, views and triggers into a store, and [`write_sqlite_file`] turns one
//! transaction's changes into edits of the file's b-trees, so the file stays an SQLite file that
//! SQLite's own programs read and write.

use crate::encoding::{NAMESPACE, TableDefinition, decode_row};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{StoredRows, TableCache};
use crate::generated_columns::Generator;
use crate::session::{
    DescribedIndex, DescribedKey, DescribedTable, SEQUENCE_TABLE, SEQUENCE_TABLE_SQL,
    described_schema, sequence_rows, sqlite_value,
};
use crate::store::{KeyValueRead, KeyValueStore, KeyValueWrite, StoreFailure};
use crate::types::{SqlType, Value};
use crate::{Dialect, Session};
use eggdb_sqlite_format::{
    SchemaEntry, SqliteDatabase, SqliteFormatError, SqliteRow, SqliteValue, TreeKind,
    creates_without_rowid,
};
use std::collections::{BTreeMap, HashMap};

/// The file a store's tables live in, when they live in an SQLite file.
pub trait SqliteFileControl {
    /// Runs `work` on the open file while no transaction of this program uses it.
    ///
    /// # Errors
    /// A transaction holds the file, or `work` fails.
    fn with_file(
        &self,
        work: &mut dyn FnMut(&mut SqliteDatabase) -> SqlResult<()>,
    ) -> SqlResult<()>;
}

/// What each key a transaction changed held before it, `None` for a new one.
pub type ChangedEntries = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// A failure of the SQLite file as a SQL error.
pub fn sqlite_file_error(error: SqliteFormatError) -> SqlError {
    let message = error.to_string();
    let (failure, code) = match &error {
        SqliteFormatError::Busy => (StoreFailure::Busy, 5),
        SqliteFormatError::ReadOnly => (StoreFailure::ReadOnly, 8),
        SqliteFormatError::Damaged(_) => (StoreFailure::Corrupt, 11),
        SqliteFormatError::NotSqlite => (StoreFailure::Corrupt, 26),
        SqliteFormatError::Io(_) => (StoreFailure::Io, 10),
        SqliteFormatError::Unsupported(_) => (StoreFailure::Other, 1),
    };
    SqlError::store(failure, message).with_sqlite_code(code)
}

fn in_file<T>(result: Result<T, SqliteFormatError>) -> SqlResult<T> {
    result.map_err(sqlite_file_error)
}

fn is_internal(name: &str) -> bool {
    name.starts_with("sqlite_")
}

fn stored_value(value: SqliteValue, sql_type: SqlType) -> SqlResult<Value> {
    let value = match value {
        SqliteValue::Null => return Ok(Value::Null),
        SqliteValue::Integer(number) => Value::BigInt(number),
        SqliteValue::Real(number) => Value::Double(number),
        SqliteValue::Text(text) => Value::Text(text),
        SqliteValue::Blob(bytes) => Value::Bytea(bytes),
    };
    if sql_type.is_dynamic() {
        let real = matches!(sql_type, SqlType::Dynamic(affinity) if affinity.type_name() == "real");
        return Ok(match value {
            Value::BigInt(number) if real => Value::Double(number as f64),
            value => value,
        });
    }
    crate::types::convert(value, sql_type, crate::types::Conversion::Explicit)
}

struct RowReader<'t> {
    table: &'t TableDefinition,
    generator: Option<Generator>,
    alias: Option<usize>,
}

impl RowReader<'_> {
    /// A record of the file as a row of the table: values the record lacks, because their
    /// columns were added later, take their defaults, and virtual columns are computed.
    fn row(&self, reader: &dyn KeyValueRead, found: SqliteRow) -> SqlResult<Vec<Value>> {
        let mut values = found.values.into_iter();
        let mut row = Vec::with_capacity(self.table.columns.len());
        for (at, column) in self.table.columns.iter().enumerate() {
            let is_virtual = self
                .table
                .generation_of(at)
                .is_some_and(|generation| !generation.stored);
            row.push(if is_virtual {
                Value::Null
            } else {
                match values.next() {
                    Some(SqliteValue::Null) if Some(at) == self.alias => Value::BigInt(found.rowid),
                    Some(value) => stored_value(value, column.sql_type)?,
                    None if Some(at) == self.alias => Value::BigInt(found.rowid),
                    None => crate::execute::default_value(self.table, at)?,
                }
            });
        }
        if let Some(generator) = &self.generator {
            generator.fill(reader, self.table, &mut row)?;
        }
        Ok(row)
    }
}

fn alias_of(table: &TableDefinition, without_rowid: bool) -> Option<usize> {
    match table.primary_key.as_slice() {
        [only] if !without_rowid && table.columns.get(*only)?.auto_increment => Some(*only),
        _ => None,
    }
}

fn read_rows<S: KeyValueStore>(
    store: &S,
    file: &mut SqliteDatabase,
    name: &str,
    entry: &SchemaEntry,
    warnings: &mut Vec<String>,
) -> SqlResult<()> {
    let without_rowid = entry.sql.as_deref().is_some_and(creates_without_rowid);
    let mut writer = store.begin_write()?;
    let mut cache = TableCache::default();
    let Some(table) = cache.table(&writer, name)? else {
        return writer.rollback();
    };
    let rows = if without_rowid {
        let key = &table.primary_key;
        let rest: Vec<usize> = (0..table.columns.len())
            .filter(|at| !key.contains(at))
            .collect();
        in_file(file.tree_entries(entry.root_page))?
            .into_iter()
            .map(|record| {
                let mut values = vec![SqliteValue::Null; table.columns.len()];
                for (at, value) in key.iter().chain(&rest).zip(record) {
                    values[*at] = value;
                }
                SqliteRow { rowid: 0, values }
            })
            .collect()
    } else {
        in_file(file.tree_rows(entry.root_page))?
    };
    let reader = RowReader {
        table: &table,
        generator: Generator::of(&table)?,
        alias: alias_of(&table, without_rowid),
    };
    let mut stored = StoredRows::new(&table);
    let mut skipped = 0usize;
    for found in rows {
        let rowid = found.rowid;
        let row = reader.row(&writer, found).and_then(|mut row| {
            stored.set_next_row_id(rowid);
            stored.insert(&mut writer, &mut row)
        });
        if let Err(error) = row {
            if skipped == 0 {
                warnings.push(format!("skipped a row of {name}: {error}"));
            }
            skipped += 1;
        }
    }
    if skipped > 1 {
        warnings.push(format!("skipped {skipped} rows of {name}"));
    }
    writer.commit()
}

fn read_sequences<S: KeyValueStore>(
    store: &S,
    file: &mut SqliteDatabase,
    root: u32,
) -> SqlResult<()> {
    let mut writer = store.begin_write()?;
    let mut cache = TableCache::default();
    for row in in_file(file.tree_rows(root))? {
        if let [SqliteValue::Text(name), SqliteValue::Integer(largest)] = row.values.as_slice()
            && let Some(table) = cache.table(&writer, &name.to_lowercase())?
        {
            crate::sequences::keep_identity(&mut writer, table.id, *largest)?;
        }
    }
    writer.commit()
}

/// Reads every table of the open SQLite file with its rows, then its indexes, views and
/// triggers, into `store`, whose SQL tables must be empty. Answers what was left out, a line
/// for each.
///
/// # Errors
/// The file is damaged, or the store fails.
pub fn read_sqlite_file<S: KeyValueStore>(
    store: &S,
    file: &mut SqliteDatabase,
) -> SqlResult<Vec<String>> {
    let schema: Vec<SchemaEntry> = in_file(file.schema_rows())?
        .into_iter()
        .map(|(_, entry)| entry)
        .collect();
    let mut warnings = Vec::new();
    let mut session = Session::with_dialect(store, Dialect::Sqlite);
    let mut run = |sql: &str, warnings: &mut Vec<String>| {
        let failed = session.execute(sql, &mut |_| {}).err();
        if let Some(error) = &failed {
            let shown = sql.lines().next().unwrap_or(sql);
            warnings.push(format!("skipped `{shown}`: {error}"));
        }
        failed.is_none()
    };
    let is_shadow = |entry: &SchemaEntry| {
        schema.iter().any(|owner| {
            crate::sqlite_virtual_tables::module_of(owner).is_some_and(|module| {
                crate::sqlite_virtual_tables::is_shadow(module, &owner.name, &entry.name)
            })
        })
    };
    let mut tables = Vec::new();
    for entry in &schema {
        if entry.kind == "table"
            && !is_internal(&entry.name)
            && !is_shadow(entry)
            && let Some(sql) = &entry.sql
            && run(sql, &mut warnings)
        {
            tables.push(entry);
        }
    }
    tables.sort_by_key(|entry| entry.root_page == 0);
    for entry in tables {
        let name = entry.name.to_lowercase();
        if entry.root_page == 0 {
            crate::sqlite_virtual_tables::read_table(store, file, entry, &schema, &mut warnings)?;
        } else {
            read_rows(store, file, &name, entry, &mut warnings)?;
        }
    }
    for kind in ["index", "view", "trigger"] {
        for entry in schema
            .iter()
            .filter(|entry| entry.kind == kind && !is_internal(&entry.name))
        {
            if let Some(sql) = &entry.sql
                && !is_shadow(&SchemaEntry {
                    name: entry.table.clone(),
                    ..entry.clone()
                })
            {
                run(sql, &mut warnings);
            }
        }
    }
    drop(run);
    drop(session);
    if let Some(entry) = schema.iter().find(|entry| entry.name == SEQUENCE_TABLE) {
        read_sequences(store, file, entry.root_page)?;
    }
    let mut writer = store.begin_write()?;
    let user_version = in_file(file.user_version())?;
    let application_id = in_file(file.application_id())?;
    if user_version != 0 {
        crate::sqlite_values::set_user_version(&mut writer, user_version)?;
    }
    if application_id != 0 {
        crate::sqlite_values::set_application_id(&mut writer, application_id)?;
    }
    writer.commit()?;
    Ok(warnings)
}

struct FileObject {
    schema_rowid: i64,
    entry: SchemaEntry,
}

struct Mirror<'f> {
    file: &'f mut SqliteDatabase,
    objects: HashMap<(String, String), FileObject>,
}

fn object_key(entry: &SchemaEntry) -> (String, String) {
    (entry.kind.clone(), entry.name.to_lowercase())
}

fn changes_the_schema(key: &[u8]) -> bool {
    let space = key
        .strip_prefix(NAMESPACE)
        .and_then(|rest| rest.first().copied());
    space.is_some_and(|space| crate::encoding::is_schema_space(space))
}

impl Mirror<'_> {
    fn open(file: &mut SqliteDatabase) -> SqlResult<Mirror<'_>> {
        let objects = in_file(file.schema_rows())?
            .into_iter()
            .map(|(schema_rowid, entry)| {
                (
                    object_key(&entry),
                    FileObject {
                        schema_rowid,
                        entry,
                    },
                )
            })
            .collect();
        Ok(Mirror { file, objects })
    }

    fn root(&self, kind: &str, name: &str) -> Option<u32> {
        self.objects
            .get(&(kind.to_owned(), name.to_lowercase()))
            .map(|object| object.entry.root_page)
    }

    fn follow_moved_roots(&mut self) -> SqlResult<()> {
        for (from, to) in self.file.take_moved_roots() {
            let moved = self
                .objects
                .values_mut()
                .find(|object| object.entry.root_page == from);
            if let Some(object) = moved {
                object.entry.root_page = to;
                in_file(self.file.put_schema_row(object.schema_rowid, &object.entry))?;
            }
        }
        Ok(())
    }

    fn drop_object(&mut self, key: &(String, String)) -> SqlResult<()> {
        let Some(object) = self.objects.remove(key) else {
            return Ok(());
        };
        if object.entry.root_page > 1 {
            in_file(self.file.drop_tree(object.entry.root_page))?;
            self.follow_moved_roots()?;
        }
        in_file(self.file.remove_schema_row(object.schema_rowid))
    }

    fn add_object(&mut self, mut entry: SchemaEntry, tree: Option<TreeKind>) -> SqlResult<u32> {
        if let Some(kind) = tree {
            entry.root_page = in_file(self.file.create_tree(kind))?;
            self.follow_moved_roots()?;
        }
        let root = entry.root_page;
        let schema_rowid = in_file(self.file.add_schema_row(&entry))?;
        self.objects.insert(
            object_key(&entry),
            FileObject {
                schema_rowid,
                entry,
            },
        );
        Ok(root)
    }

    fn fill_table(
        &mut self,
        reader: &dyn KeyValueRead,
        table: &DescribedTable,
        root: u32,
    ) -> SqlResult<Vec<(i64, Vec<Value>)>> {
        let mut rows = Vec::new();
        let orders = table.orders(&DescribedKey::PrimaryKey);
        for (at, (key, row)) in crate::execute::every_row(reader, &table.definition)?
            .into_iter()
            .enumerate()
        {
            let rowid = table.rowid(&key, &row).unwrap_or(at as i64 + 1);
            self.put(table, root, rowid, &row, &orders)?;
            rows.push((rowid, row));
        }
        Ok(rows)
    }

    fn put(
        &mut self,
        table: &DescribedTable,
        root: u32,
        rowid: i64,
        row: &[Value],
        orders: &[eggdb_sqlite_format::KeyOrder],
    ) -> SqlResult<()> {
        let record = table.record(row);
        in_file(if table.without_rowid {
            let width = table.definition.primary_key.len();
            self.file.put_entry(root, &record, width, orders)
        } else {
            self.file.put_row(root, rowid, &record)
        })
    }

    fn fill_index(
        &mut self,
        reader: &dyn KeyValueRead,
        table: &DescribedTable,
        index: &DescribedIndex,
        root: u32,
        rows: &[(i64, Vec<Value>)],
    ) -> SqlResult<()> {
        let orders = table.orders(&index.key);
        for (rowid, row) in rows {
            if let Some(entry) = table.entry(reader, &index.key, row, *rowid)? {
                in_file(self.file.put_entry(root, &entry, entry.len(), &orders))?;
            }
        }
        Ok(())
    }

    fn file_rows(
        &mut self,
        reader: &dyn KeyValueRead,
        table: &DescribedTable,
    ) -> SqlResult<Vec<(i64, Vec<Value>)>> {
        let stored = crate::execute::every_row(reader, &table.definition)?;
        let mut rows = Vec::with_capacity(stored.len());
        for (key, row) in stored {
            let rowid = match table.rowid(&key, &row) {
                Some(rowid) => rowid,
                None => self.rowid_by_key(table, &row)?.unwrap_or(0),
            };
            rows.push((rowid, row));
        }
        Ok(rows)
    }

    /// The rowid the file gave the row with this primary key, found through the index SQLite
    /// keeps for it.
    fn rowid_by_key(&mut self, table: &DescribedTable, row: &[Value]) -> SqlResult<Option<i64>> {
        let Some(index) = table
            .indexes
            .iter()
            .find(|index| index.key == DescribedKey::PrimaryKey)
        else {
            return Ok(None);
        };
        let Some(root) = self.root("index", &index.name) else {
            return Ok(None);
        };
        let key: Vec<SqliteValue> = table
            .definition
            .primary_key
            .iter()
            .map(|column| row.get(*column).map_or(SqliteValue::Null, sqlite_value))
            .collect();
        let entry = in_file(self.file.entry(root, &key, &table.orders(&index.key)))?;
        Ok(match entry.as_deref().and_then(<[SqliteValue]>::last) {
            Some(SqliteValue::Integer(rowid)) => Some(*rowid),
            _ => None,
        })
    }

    fn follow_schema(
        &mut self,
        reader: &dyn KeyValueRead,
        tables: &[DescribedTable],
        others: &[SchemaEntry],
    ) -> SqlResult<Vec<String>> {
        let mut wanted: HashMap<(String, String), &str> = HashMap::new();
        for table in tables {
            wanted.insert(("table".to_owned(), table.name.to_lowercase()), &table.sql);
            for index in &table.indexes {
                let sql = index.sql.as_deref().unwrap_or_default();
                wanted.insert(("index".to_owned(), index.name.to_lowercase()), sql);
            }
        }
        for entry in others {
            wanted.insert(object_key(entry), entry.sql.as_deref().unwrap_or_default());
        }
        let shadowed: Vec<String> = tables
            .iter()
            .filter(|table| crate::sqlite_virtual_tables::is_virtual(&table.sql))
            .map(|table| table.name.clone())
            .collect();
        let mut gone: Vec<(String, String)> = self
            .objects
            .iter()
            .filter(|(key, object)| {
                let sql = object.entry.sql.as_deref().unwrap_or_default();
                let belongs_to_a_kept_table = shadowed.iter().any(|table| {
                    key.1
                        .strip_prefix(table.as_str())
                        .is_some_and(|rest| rest.starts_with('_'))
                });
                !belongs_to_a_kept_table
                    && key.1 != SEQUENCE_TABLE
                    && !(key.0 == "table" && key.1.starts_with("sqlite_stat"))
                    && wanted.get(*key).is_none_or(|wanted| *wanted != sql)
            })
            .map(|(key, _)| key.clone())
            .collect();
        gone.sort();
        let changed_tables: Vec<String> = gone
            .iter()
            .filter(|key| key.0 == "table")
            .map(|key| key.1.clone())
            .collect();
        let orphans: Vec<(String, String)> = self
            .objects
            .iter()
            .filter(|(key, object)| {
                key.0 == "index" && changed_tables.contains(&object.entry.table.to_lowercase())
            })
            .map(|(key, _)| key.clone())
            .collect();
        gone.extend(orphans);
        for key in &gone {
            self.drop_object(key)?;
        }
        let mut written = Vec::new();
        for table in tables {
            if crate::sqlite_virtual_tables::is_virtual(&table.sql) {
                continue;
            }
            let mut rows = None;
            if self.root("table", &table.name).is_none() {
                let kind = if table.without_rowid {
                    TreeKind::Index
                } else {
                    TreeKind::Table
                };
                let root = self.add_object(
                    entry_of("table", &table.name, &table.name, Some(table.sql.clone())),
                    Some(kind),
                )?;
                rows = Some(self.fill_table(reader, table, root)?);
                written.push(table.name.clone());
            }
            for index in &table.indexes {
                if self.root("index", &index.name).is_some() {
                    continue;
                }
                let rows = match &rows {
                    Some(rows) => rows,
                    None => rows.insert(self.file_rows(reader, table)?),
                };
                let root = self.add_object(
                    entry_of("index", &index.name, &table.name, index.sql.clone()),
                    Some(TreeKind::Index),
                )?;
                self.fill_index(reader, table, index, root, rows)?;
            }
        }
        for entry in others {
            if !self.objects.contains_key(&object_key(entry)) {
                self.add_object(entry.clone(), None)?;
            }
        }
        Ok(written)
    }

    fn follow_row(
        &mut self,
        reader: &dyn KeyValueRead,
        table: &DescribedTable,
        change: &RowChange,
        next_rowid: &mut Option<i64>,
    ) -> SqlResult<()> {
        let Some(root) = self.root("table", &table.name) else {
            return Err(SqlError::new(
                SqlState::DATA_CORRUPTED,
                format!("the SQLite file has no table {}", table.name),
            ));
        };
        let told = change
            .new
            .as_ref()
            .or(change.old.as_ref())
            .and_then(|row| table.rowid(&change.key, row));
        let known = match (&change.old, told) {
            (_, Some(rowid)) => Some(rowid),
            (Some(old), None) if !table.without_rowid => self.rowid_by_key(table, old)?,
            _ => None,
        };
        let rowid = match known {
            Some(rowid) => rowid,
            None if table.without_rowid => 0,
            None => {
                let next = match *next_rowid {
                    Some(next) => next,
                    None => in_file(self.file.last_rowid(root))?
                        .unwrap_or(0)
                        .saturating_add(1),
                };
                *next_rowid = Some(next.saturating_add(1));
                next
            }
        };
        if let Some(old) = &change.old {
            for index in &table.indexes {
                if let Some(index_root) = self.root("index", &index.name)
                    && let Some(entry) = table.entry(reader, &index.key, old, rowid)?
                {
                    in_file(
                        self.file
                            .delete_entry(index_root, &entry, &table.orders(&index.key)),
                    )?;
                }
            }
        }
        let orders = table.orders(&DescribedKey::PrimaryKey);
        match &change.new {
            None if table.without_rowid => {
                let width = table.definition.primary_key.len();
                let old = change.old.as_deref().unwrap_or_default();
                let record = table.record(old);
                let key = record.get(..width).unwrap_or(&record);
                in_file(self.file.delete_entry(root, key, &orders))?;
            }
            None => {
                in_file(self.file.delete_row(root, rowid))?;
            }
            Some(new) => {
                self.put(table, root, rowid, new, &orders)?;
                for index in &table.indexes {
                    if let Some(index_root) = self.root("index", &index.name)
                        && let Some(entry) = table.entry(reader, &index.key, new, rowid)?
                    {
                        let orders = table.orders(&index.key);
                        in_file(
                            self.file
                                .put_entry(index_root, &entry, entry.len(), &orders),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn follow_sequences(
        &mut self,
        reader: &dyn KeyValueRead,
        tables: &[DescribedTable],
    ) -> SqlResult<()> {
        if !tables.iter().any(|table| table.autoincrement) {
            return Ok(());
        }
        let root = match self.root("table", SEQUENCE_TABLE) {
            Some(root) => root,
            None => self.add_object(
                entry_of(
                    "table",
                    SEQUENCE_TABLE,
                    SEQUENCE_TABLE,
                    Some(SEQUENCE_TABLE_SQL.to_owned()),
                ),
                Some(TreeKind::Table),
            )?,
        };
        let mut kept = in_file(self.file.tree_rows(root))?;
        let mut last = kept.iter().map(|row| row.rowid).max().unwrap_or(0);
        for wanted in sequence_rows(reader, tables)? {
            let same_name = |row: &SqliteRow| match (row.values.first(), wanted.values.first()) {
                (Some(SqliteValue::Text(left)), Some(SqliteValue::Text(right))) => {
                    left.eq_ignore_ascii_case(right)
                }
                _ => false,
            };
            match kept.iter().position(|row| same_name(row)) {
                Some(at) => {
                    let row = kept.swap_remove(at);
                    if row.values.get(1) != wanted.values.get(1) {
                        in_file(self.file.put_row(root, row.rowid, &wanted.values))?;
                    }
                }
                None => {
                    last += 1;
                    in_file(self.file.put_row(root, last, &wanted.values))?;
                }
            }
        }
        for row in kept {
            in_file(self.file.delete_row(root, row.rowid))?;
        }
        Ok(())
    }
}

fn entry_of(kind: &str, name: &str, table: &str, sql: Option<String>) -> SchemaEntry {
    SchemaEntry {
        kind: kind.to_owned(),
        name: name.to_owned(),
        table: table.to_owned(),
        root_page: 0,
        sql,
    }
}

struct RowChange {
    key: Vec<u8>,
    old: Option<Vec<Value>>,
    new: Option<Vec<Value>>,
}

/// Writes one transaction's changes into the SQLite file, inside the file's open write
/// transaction: `reader` sees the store after them, and `changed` tells what each key held
/// before.
///
/// # Errors
/// The store holds what an SQLite file cannot, or the file is damaged.
pub fn write_sqlite_file(
    reader: &dyn KeyValueRead,
    changed: &ChangedEntries,
    file: &mut SqliteDatabase,
) -> SqlResult<()> {
    if let Some(key) = changed.keys().find(|key| !key.starts_with(NAMESPACE)) {
        let shown = String::from_utf8_lossy(key).into_owned();
        return Err(crate::sqlite_values::not_in_a_file(&format!(
            "the key {shown:?} outside its tables"
        )));
    }
    let mut cache = TableCache::default();
    let described = described_schema(reader, &mut cache)?;
    let mut mirror = Mirror::open(file)?;
    let mut written = Vec::new();
    if changed.keys().any(|key| changes_the_schema(key)) {
        refuse_what_no_file_holds(reader)?;
        written = mirror.follow_schema(reader, &described.tables, &described.others)?;
    }
    let mut rows: BTreeMap<u32, Vec<RowChange>> = BTreeMap::new();
    let by_id: HashMap<u32, &DescribedTable> = described
        .tables
        .iter()
        .map(|table| (table.definition.id, table))
        .collect();
    for (key, before) in changed {
        let Some(table) = crate::capture_history::row_table(key).and_then(|id| by_id.get(&id))
        else {
            continue;
        };
        if written.contains(&table.name) || crate::sqlite_virtual_tables::is_virtual(&table.sql) {
            continue;
        }
        let after = reader.get(key)?;
        if *before == after {
            continue;
        }
        let decoded = |bytes: Option<&Vec<u8>>| {
            bytes
                .map(|bytes| decode_row(bytes, &table.definition.columns))
                .transpose()
        };
        let change = RowChange {
            key: key.clone(),
            old: decoded(before.as_ref())?,
            new: decoded(after.as_ref())?,
        };
        rows.entry(table.definition.id).or_default().push(change);
    }
    for (id, mut changes) in rows {
        let Some(table) = by_id.get(&id) else {
            continue;
        };
        changes.sort_by_key(|change| change.new.is_some());
        let mut next_rowid = None;
        for change in &changes {
            mirror.follow_row(reader, table, change, &mut next_rowid)?;
        }
    }
    crate::sqlite_virtual_tables::write_tables(changed, &described.tables, mirror.file)?;
    mirror.follow_sequences(reader, &described.tables)?;
    let header = crate::sqlite_values::header_values(reader)?;
    if in_file(file.user_version())? != header.user_version {
        in_file(file.set_user_version(header.user_version))?;
    }
    if in_file(file.application_id())? != header.application_id {
        in_file(file.set_application_id(header.application_id))?;
    }
    Ok(())
}

/// Writes the file anew inside its open write transaction, from what `reader` sees, without the
/// free pages it had and with `auto_vacuum`'s pointers when it asks for them.
pub(crate) fn rewrite_sqlite_file(
    reader: &dyn KeyValueRead,
    file: &mut SqliteDatabase,
    auto_vacuum: eggdb_sqlite_format::AutoVacuum,
) -> SqlResult<()> {
    let described = described_schema(reader, &mut TableCache::default())?;
    if described
        .tables
        .iter()
        .any(|table| crate::sqlite_virtual_tables::is_virtual(&table.sql))
    {
        return Ok(());
    }
    in_file(file.empty(auto_vacuum))?;
    let mut mirror = Mirror::open(file)?;
    mirror.follow_schema(reader, &described.tables, &described.others)?;
    mirror.follow_sequences(reader, &described.tables)
}

fn refuse_what_no_file_holds(reader: &dyn KeyValueRead) -> SqlResult<()> {
    for table in crate::schema::read_tables(reader)? {
        if table.schema != crate::schemas::DEFAULT_SCHEMA
            && !crate::temporary::is_temporary_name(&table.name)
        {
            let name = format!(
                "the table {}.{}, whose schema is not main",
                table.schema, table.name
            );
            return Err(crate::sqlite_values::not_in_a_file(&name));
        }
    }
    Ok(())
}
