use crate::node::Node;
use crate::pager::{AutoVacuum, LARGEST_ROOT, OpenSettings, SqliteDatabase};
use crate::storage::{FileRole, FileSystemAccess, OperatingSystemFiles};
use crate::writer::{FileShape, empty_database};
use crate::{Result, SchemaEntry, SqliteFormatError, SqliteValue, TABLE_LEAF, TextEncoding};
use std::path::Path;
use std::sync::Arc;

/// The columns of a `sqlite_schema` row.
fn schema_values(entry: &SchemaEntry) -> Vec<SqliteValue> {
    vec![
        SqliteValue::Text(entry.kind.clone()),
        SqliteValue::Text(entry.name.clone()),
        SqliteValue::Text(entry.table.clone()),
        SqliteValue::Integer(i64::from(entry.root_page)),
        entry
            .sql
            .clone()
            .map_or(SqliteValue::Null, SqliteValue::Text),
    ]
}

pub(crate) fn schema_entry(values: &[SqliteValue]) -> SchemaEntry {
    let text = |index: usize| match values.get(index) {
        Some(SqliteValue::Text(text)) => Some(text.clone()),
        _ => None,
    };
    let root_page = match values.get(3) {
        Some(SqliteValue::Integer(page)) => u32::try_from(*page).unwrap_or(0),
        _ => 0,
    };
    SchemaEntry {
        kind: text(0).unwrap_or_default(),
        name: text(1).unwrap_or_default(),
        table: text(2).unwrap_or_default(),
        root_page,
        sql: text(4),
    }
}

impl SqliteDatabase {
    /// Creates an SQLite file without tables at `path`, which must not exist or be empty, and
    /// opens it.
    ///
    /// # Errors
    /// The file holds something, or writing fails.
    pub fn create(
        path: &Path,
        shape: FileShape,
        auto_vacuum: AutoVacuum,
        settings: OpenSettings,
    ) -> Result<Self> {
        Self::create_in(
            Arc::new(OperatingSystemFiles),
            path,
            shape,
            auto_vacuum,
            settings,
        )
    }

    /// Creates an SQLite file without tables at `path` of `system` and opens it.
    ///
    /// # Errors
    /// The file holds something, or writing fails.
    pub fn create_in(
        system: Arc<dyn FileSystemAccess>,
        path: &Path,
        shape: FileShape,
        auto_vacuum: AutoVacuum,
        settings: OpenSettings,
    ) -> Result<Self> {
        let io = |error: std::io::Error| SqliteFormatError::Io(error.to_string());
        let mut bytes = empty_database(shape)?;
        if auto_vacuum != AutoVacuum::None {
            bytes[LARGEST_ROOT..LARGEST_ROOT + 4].copy_from_slice(&1u32.to_be_bytes());
            bytes[64..68]
                .copy_from_slice(&u32::from(auto_vacuum == AutoVacuum::Incremental).to_be_bytes());
        }
        let mut file = system
            .open(path, FileRole::Main, false, true)
            .map_err(io)?
            .ok_or_else(|| SqliteFormatError::Io(format!("{} cannot be made", path.display())))?;
        if file.length().map_err(io)? > 0 {
            return Err(SqliteFormatError::Io(format!(
                "{} is not empty",
                path.display()
            )));
        }
        file.write_all_at(0, &bytes)
            .and_then(|()| file.sync())
            .map_err(io)?;
        drop(file);
        Self::open_in(system, path, settings)
    }

    /// Drops every table and page inside the open write transaction, keeping the file's page
    /// size, encoding and header values.
    ///
    /// # Errors
    /// No write transaction is open.
    pub fn empty(&mut self, auto_vacuum: AutoVacuum) -> Result<()> {
        let header = self.header()?;
        let mut page = vec![0; self.page_size()];
        page[..header.len()].copy_from_slice(&header);
        self.dirty.clear();
        self.page_count = 1;
        *self.edit_page(1)? = page;
        for (at, value) in [
            (32, 0),
            (36, 0),
            (LARGEST_ROOT, u32::from(auto_vacuum != AutoVacuum::None)),
            (64, u32::from(auto_vacuum == AutoVacuum::Incremental)),
        ] {
            self.set_header_field(at, value)?;
        }
        self.put_node(1, &Node::empty_leaf(TABLE_LEAF))
    }

    /// Chooses how the file stores text, while it has no tables; one that has some keeps its
    /// encoding.
    ///
    /// # Errors
    /// Reading or writing fails.
    pub fn choose_text_encoding(&mut self, encoding: TextEncoding) -> Result<()> {
        self.begin_write()?;
        if self.page_count == 1 && self.schema_rows()?.is_empty() {
            let code = match encoding {
                TextEncoding::Utf8 => 1,
                TextEncoding::Utf16Le => 2,
                TextEncoding::Utf16Be => 3,
            };
            self.set_header_field(56, code)?;
            self.encoding = encoding;
        }
        self.commit().map(drop)
    }

    /// The rows of `sqlite_schema` with their rowids.
    ///
    /// # Errors
    /// The schema's tree is damaged.
    pub fn schema_rows(&mut self) -> Result<Vec<(i64, SchemaEntry)>> {
        let rows = self.tree_rows(1)?;
        Ok(rows
            .into_iter()
            .map(|row| (row.rowid, schema_entry(&row.values)))
            .collect())
    }

    /// Adds a row to `sqlite_schema` and raises the schema's version; answers its rowid.
    ///
    /// # Errors
    /// The schema's tree is damaged.
    pub fn add_schema_row(&mut self, entry: &SchemaEntry) -> Result<i64> {
        let rowid = self.last_rowid(1)?.unwrap_or(0) + 1;
        self.put_schema_row(rowid, entry)?;
        Ok(rowid)
    }

    /// Writes the `sqlite_schema` row with this rowid and raises the schema's version.
    ///
    /// # Errors
    /// The schema's tree is damaged.
    pub fn put_schema_row(&mut self, rowid: i64, entry: &SchemaEntry) -> Result<()> {
        self.put_row(1, rowid, &schema_values(entry))?;
        self.raise_schema_version()
    }

    /// Removes the `sqlite_schema` row with this rowid and raises the schema's version.
    ///
    /// # Errors
    /// The schema's tree is damaged.
    pub fn remove_schema_row(&mut self, rowid: i64) -> Result<()> {
        self.delete_row(1, rowid)?;
        self.raise_schema_version()
    }

    fn raise_schema_version(&mut self) -> Result<()> {
        let version = self.schema_version()?;
        self.set_schema_version(version.wrapping_add(1))
    }

    /// Rewrites the root pages `sqlite_schema` names after roots moved in a file with
    /// auto-vacuum.
    ///
    /// # Errors
    /// The schema's tree is damaged.
    pub fn follow_moved_roots(&mut self) -> Result<()> {
        for (from, to) in self.take_moved_roots() {
            for (rowid, mut entry) in self.schema_rows()? {
                if entry.root_page == from {
                    entry.root_page = to;
                    self.put_schema_row(rowid, &entry)?;
                }
            }
        }
        Ok(())
    }
}
