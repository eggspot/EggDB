use crate::encoding::{TableDefinition, prefix_end, table_key};
use crate::error::SqlResult;
use crate::store::{KeyValueRead, ScanDirection};
use crate::types::SqlType;

/// A table as the catalog defines it.
#[derive(Debug, Clone, PartialEq)]
pub struct TableSchema {
    /// The table's name, prefixed by its schema and a dot when that is not `public`.
    pub name: String,
    /// The schema the table is in: `public` unless it was created in another one.
    pub schema: String,
    /// The table's comment, from `COMMENT ON TABLE` or MySQL's `COMMENT` table option.
    pub comment: Option<String>,
    /// Its columns, in order.
    pub columns: Vec<ColumnSchema>,
    /// The names of the primary key's columns, in key order; empty without a primary key.
    pub primary_key: Vec<String>,
    /// Its secondary indexes, in the order they were created.
    pub indexes: Vec<IndexSchema>,
}

/// A secondary index of a [`TableSchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSchema {
    /// The index's name.
    pub name: String,
    /// Whether it refuses two rows with the same non-NULL values.
    pub unique: bool,
    /// The names of its columns, in key order.
    pub columns: Vec<String>,
    /// Its access method as PostgreSQL names it: `btree`, or `hash` for `USING hash`.
    pub method: String,
    /// How each of its columns sorts, in key order.
    pub orders: Vec<IndexColumnOrder>,
    /// The linguistic collation each of its columns is kept by, in key order.
    pub collations: Vec<Option<String>>,
    /// The operator class each of its columns must name, in key order: `None` for the
    /// default one.
    pub operator_classes: Vec<Option<String>>,
    /// The expression each of its parts is, in key order, `None` for a plain column; empty when
    /// all of them are columns. `columns` then holds the name PostgreSQL gives the expression.
    pub expressions: Vec<Option<String>>,
    /// The condition a row must meet to be in it, for a partial index.
    pub predicate: Option<String>,
    /// The names of the columns `INCLUDE` adds.
    pub included: Vec<String>,
    /// The operator of each of its parts when it backs an `EXCLUDE` constraint; empty otherwise.
    pub exclusion_operators: Vec<String>,
    /// Whether two NULLs count as the same value (`NULLS NOT DISTINCT`).
    pub nulls_not_distinct: bool,
    /// Whether it backs the table's primary key: one that is deferrable or has included columns.
    pub primary: bool,
    /// Whether it backs a key whose last column is `WITHOUT OVERLAPS`.
    pub without_overlaps: bool,
    /// Whether it backs a `DEFERRABLE` constraint, checked when the statement ends.
    pub deferrable: bool,
    /// Whether that constraint is `INITIALLY DEFERRED`: checked when the transaction commits.
    pub initially_deferred: bool,
}

/// How one column of an [`IndexSchema`] sorts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IndexColumnOrder {
    /// Whether it sorts from the largest value to the smallest (`DESC`).
    pub descending: bool,
    /// Whether NULLs sort before every value (`NULLS FIRST`, the default with `DESC`).
    pub nulls_first: bool,
}

impl IndexColumnOrder {
    fn written_in(self, dialect: crate::Dialect) -> &'static str {
        let postgresql = dialect == crate::Dialect::PostgreSql;
        match (self.descending, self.nulls_first) {
            (false, true) if postgresql => " NULLS FIRST",
            (true, false) if postgresql => " DESC NULLS LAST",
            (true, _) => " DESC",
            (false, _) => "",
        }
    }
}

impl IndexSchema {
    /// What follows the name of the column at `position` in `CREATE INDEX`: its collation,
    /// operator class and order.
    pub(crate) fn column_options(&self, position: usize, dialect: crate::Dialect) -> String {
        let postgresql = dialect == crate::Dialect::PostgreSql;
        let written = |names: &[Option<String>]| {
            names
                .get(position)
                .cloned()
                .flatten()
                .filter(|_| postgresql)
        };
        let collation = match self.collations.get(position).cloned().flatten() {
            None => String::new(),
            Some(name) => {
                let shown = crate::collations::shown_name(&name);
                match (shown == name, dialect) {
                    (true, crate::Dialect::PostgreSql) => format!(" COLLATE {}", quoted(&name)),
                    (false, crate::Dialect::Sqlite) => format!(" COLLATE {shown}"),
                    _ => String::new(),
                }
            }
        };
        let class =
            written(&self.operator_classes).map_or_else(String::new, |name| format!(" {name}"));
        let order = self
            .orders
            .get(position)
            .copied()
            .unwrap_or_default()
            .written_in(dialect);
        format!("{collation}{class}{order}")
    }

    /// The `USING` clause of `CREATE INDEX`, after the table's name.
    pub(crate) fn method_clause(&self, dialect: crate::Dialect) -> String {
        if dialect == crate::Dialect::PostgreSql && self.method != "btree" {
            format!(" USING {}", self.method)
        } else {
            String::new()
        }
    }

    fn included_clause(&self, name: &dyn Fn(&str) -> String) -> String {
        if self.included.is_empty() {
            return String::new();
        }
        let names: Vec<String> = self.included.iter().map(|column| name(column)).collect();
        format!(" INCLUDE ({})", names.join(", "))
    }

    fn deferral_words(&self) -> &'static str {
        match (self.deferrable, self.initially_deferred) {
            (false, _) => "",
            (true, false) => " DEFERRABLE",
            (true, true) => " DEFERRABLE INITIALLY DEFERRED",
        }
    }

    /// The `CREATE INDEX` statement that makes this index on `table` in `dialect`, ended by `;`.
    pub fn create_statement_in(&self, table: &str, dialect: crate::Dialect) -> String {
        let name = |text: &str| match dialect {
            crate::Dialect::MySql => format!("`{}`", text.replace('`', "``")),
            crate::Dialect::Oracle => crate::lexer::swap_uniform_case(text),
            _ => quoted(text),
        };
        let on = match dialect {
            crate::Dialect::Oracle => crate::lexer::swap_uniform_case(table),
            crate::Dialect::MySql => name(table),
            _ => quoted(table),
        };
        self.statement(&on, dialect, &name, false)
    }

    /// The statement that makes this index on the table written as `on`, or the `ALTER TABLE` that
    /// adds the constraint it backs: `EXCLUDE`, a deferrable one or such a primary key. A dialect
    /// without partial indexes gets an index of every row, which can't be unique.
    pub(crate) fn statement(
        &self,
        on: &str,
        dialect: crate::Dialect,
        name: &dyn Fn(&str) -> String,
        if_not_exists: bool,
    ) -> String {
        let postgresql = dialect == crate::Dialect::PostgreSql;
        let part = |(position, column): (usize, &String)| {
            let shown = match self.expressions.get(position) {
                Some(Some(expression)) => format!("({expression})"),
                _ => name(column),
            };
            format!("{shown}{}", self.column_options(position, dialect))
        };
        let parts: Vec<String> = self.columns.iter().enumerate().map(part).collect();
        let included = if postgresql || dialect == crate::Dialect::SqlServer {
            self.included_clause(name)
        } else {
            String::new()
        };
        let deferral = self.deferral_words();
        if postgresql
            && (self.without_overlaps || (self.unique && (self.primary || self.deferrable)))
        {
            let kind = match (self.primary, self.nulls_not_distinct) {
                (true, _) => "PRIMARY KEY",
                (false, true) => "UNIQUE NULLS NOT DISTINCT",
                (false, false) => "UNIQUE",
            };
            let columns: Vec<String> = self.columns.iter().map(|column| name(column)).collect();
            return format!(
                "ALTER TABLE {on} ADD CONSTRAINT {} {kind} ({}{}){included}{deferral};",
                name(&self.name),
                columns.join(", "),
                if self.without_overlaps {
                    " WITHOUT OVERLAPS"
                } else {
                    ""
                }
            );
        }
        if postgresql && !self.exclusion_operators.is_empty() {
            let parts: Vec<String> = parts
                .iter()
                .zip(&self.exclusion_operators)
                .map(|(part, operator)| format!("{part} WITH {operator}"))
                .collect();
            let condition = self
                .predicate
                .as_ref()
                .map_or_else(String::new, |text| format!(" WHERE ({text})"));
            return format!(
                "ALTER TABLE {on} ADD CONSTRAINT {} EXCLUDE USING {} ({}){included}{condition}{deferral};",
                name(&self.name),
                self.method,
                parts.join(", ")
            );
        }
        let keeps_condition = matches!(
            dialect,
            crate::Dialect::PostgreSql | crate::Dialect::Sqlite | crate::Dialect::SqlServer
        );
        let condition = self.predicate.as_ref().filter(|_| keeps_condition);
        format!(
            "CREATE {}INDEX {}{} ON {on}{} ({}){included}{}{};",
            if self.unique && (keeps_condition || self.predicate.is_none()) {
                "UNIQUE "
            } else {
                ""
            },
            if if_not_exists { "IF NOT EXISTS " } else { "" },
            name(&self.name),
            self.method_clause(dialect),
            parts.join(", "),
            if postgresql && self.nulls_not_distinct {
                " NULLS NOT DISTINCT"
            } else {
                ""
            },
            condition.map_or_else(String::new, |text| format!(" WHERE {text}"))
        )
    }
}

/// A view as the catalog defines it.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewSchema {
    /// The view's name, prefixed by its schema and a dot when that is not `public`.
    pub name: String,
    /// The schema the view is in: `public` unless it was created in another one.
    pub schema: String,
    /// The view's comment, from `COMMENT ON VIEW`.
    pub comment: Option<String>,
    /// Its columns, in order.
    pub columns: Vec<ViewColumnSchema>,
}

/// One column of a [`ViewSchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct ViewColumnSchema {
    /// The column's name.
    pub name: String,
    /// Its type, when the view's query fixes it.
    pub sql_type: Option<SqlType>,
}

pub(crate) fn read_views(reader: &dyn KeyValueRead) -> SqlResult<Vec<ViewSchema>> {
    let mut views = Vec::new();
    for view in crate::views::every_view(reader)? {
        views.push(ViewSchema {
            name: crate::schemas::display(&view.name),
            schema: crate::schemas::schema_of(&view.name).to_owned(),
            comment: crate::comments::relation_comment(reader, &view.name)?,
            columns: view
                .columns
                .into_iter()
                .map(|column| ViewColumnSchema {
                    name: column.name,
                    sql_type: column.sql_type,
                })
                .collect(),
        });
    }
    Ok(views)
}

/// One column of a [`TableSchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSchema {
    /// The column's name.
    pub name: String,
    /// Its type.
    pub sql_type: SqlType,
    /// Whether it refuses NULL.
    pub not_null: bool,
    /// The text of its `DEFAULT` expression, when it has one, written in
    /// [`default_dialect`](Self::default_dialect).
    pub default: Option<String>,
    /// The dialect the `DEFAULT` text is written in: PostgreSQL's, or Transact-SQL's for a
    /// SQL Server default kept as written.
    pub default_dialect: crate::Dialect,
    /// Whether MySQL's `AUTO_INCREMENT` numbers its rows.
    pub auto_increment: bool,
    /// The column's comment, from `COMMENT ON COLUMN` or MySQL's `COMMENT` column option.
    pub comment: Option<String>,
    /// How the column computes its value when it is a generated (computed) column.
    pub generation: Option<ColumnGeneration>,
    /// Whether MySQL's `ON UPDATE CURRENT_TIMESTAMP` stamps it when its row changes.
    pub on_update_current_timestamp: bool,
}

/// The expression a generated column (PostgreSQL's `GENERATED ALWAYS AS`, MySQL's and SQLite's
/// generated columns, SQL Server's computed columns, Oracle's virtual columns) computes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnGeneration {
    /// The expression's text, written in [`dialect`](Self::dialect).
    pub expression: String,
    /// The dialect the expression is written in.
    pub dialect: crate::Dialect,
    /// Whether the column is `STORED` (`PERSISTED` in SQL Server) rather than `VIRTUAL`.
    pub stored: bool,
}

impl TableSchema {
    /// The `CREATE TABLE` statement that makes this table in `dialect`, ended by `;`:
    /// SQLite's type names and `INTEGER PRIMARY KEY` in SQLite's, Oracle's types and upper-case
    /// names in Oracle's, otherwise PostgreSQL's.
    pub fn create_statement_in(&self, dialect: crate::Dialect) -> String {
        match dialect {
            crate::Dialect::Sqlite => format!("{};", crate::session::sqlite_create_text(self)),
            crate::Dialect::Oracle => format!("{};", crate::session::oracle_create_text(self)),
            _ => self.create_statement(),
        }
    }

    /// The table's name as SQL spells it, schema-qualified when the schema is not `public`.
    pub fn qualified_name(&self) -> String {
        let base = self
            .name
            .strip_prefix(&format!("{}.", self.schema))
            .filter(|_| self.schema != crate::schemas::DEFAULT_SCHEMA)
            .unwrap_or(&self.name);
        if self.schema == crate::schemas::DEFAULT_SCHEMA {
            quoted(base)
        } else {
            format!("{}.{}", quoted(&self.schema), quoted(base))
        }
    }

    /// The `CREATE INDEX` statements that make this table's secondary indexes in `dialect`, each
    /// ended by `;` and a line break; empty without indexes.
    pub fn index_statements_in(&self, dialect: crate::Dialect) -> String {
        let mut out = String::new();
        for index in self.indexes.iter().filter(|index| !index.primary) {
            let statement = if dialect == crate::Dialect::PostgreSql {
                index.statement(&self.qualified_name(), dialect, &quoted, false)
            } else {
                index.create_statement_in(&self.name, dialect)
            };
            out.push_str(&statement);
            out.push('\n');
        }
        out
    }

    /// The `COMMENT ON` statements that give this table and its columns their comments, each
    /// ended by `;` and a line break; empty without comments.
    pub fn comment_statements(&self) -> String {
        let literal = |text: &str| format!("'{}'", text.replace('\'', "''"));
        let mut out = String::new();
        if let Some(comment) = &self.comment {
            out.push_str(&format!(
                "COMMENT ON TABLE {} IS {};\n",
                self.qualified_name(),
                literal(comment)
            ));
        }
        for column in &self.columns {
            if let Some(comment) = &column.comment {
                out.push_str(&format!(
                    "COMMENT ON COLUMN {}.{} IS {};\n",
                    self.qualified_name(),
                    quoted(&column.name),
                    literal(comment)
                ));
            }
        }
        out
    }

    /// The `CREATE TABLE` statement that makes this table, ended by `;`. A `DEFAULT` written in
    /// another dialect than PostgreSQL's is left out.
    pub fn create_statement(&self) -> String {
        let mut parts: Vec<String> = self
            .columns
            .iter()
            .map(|column| {
                let mut part = format!("{} {}", quoted(&column.name), column.sql_type.name());
                if let Some(default) = &column.default
                    && column.default_dialect == crate::Dialect::PostgreSql
                {
                    part.push_str(&format!(" DEFAULT {default}"));
                }
                if let Some(generation) = &column.generation
                    && generation.dialect == crate::Dialect::PostgreSql
                {
                    part.push_str(&format!(
                        " GENERATED ALWAYS AS ({}) {}",
                        generation.expression,
                        if generation.stored {
                            "STORED"
                        } else {
                            "VIRTUAL"
                        }
                    ));
                }
                if column.not_null && !self.primary_key.contains(&column.name) {
                    part.push_str(" NOT NULL");
                }
                part
            })
            .collect();
        if !self.primary_key.is_empty() {
            let key: Vec<String> = self.primary_key.iter().map(|name| quoted(name)).collect();
            let backing = self.indexes.iter().find(|index| index.primary);
            parts.push(format!(
                "PRIMARY KEY ({}){}",
                key.join(", "),
                backing.map_or_else(String::new, |index| {
                    format!(
                        "{}{}",
                        index.included_clause(&quoted),
                        index.deferral_words()
                    )
                })
            ));
        }
        format!(
            "CREATE TABLE {} ({});",
            self.qualified_name(),
            parts.join(", ")
        )
    }
}

/// `name` as SQL spells it: as it is when it is a lower-case identifier, otherwise in double
/// quotes with any `"` doubled.
pub fn quoted(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Every table the catalog holds, by internal name.
pub(crate) fn every_definition(reader: &dyn KeyValueRead) -> SqlResult<Vec<TableDefinition>> {
    let prefix = table_key("");
    let end = prefix_end(&prefix);
    let mut tables = Vec::new();
    let mut failure = None;
    reader.scan(&prefix, &end, ScanDirection::Forward, &mut |key, value| {
        if crate::encoding::is_view_record(value) {
            return Ok(true);
        }
        let name = String::from_utf8_lossy(&key[prefix.len()..]).into_owned();
        match TableDefinition::decode(&name, value) {
            Ok(definition) => tables.push(definition),
            Err(error) => {
                failure = Some(error);
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    match failure {
        Some(error) => Err(error),
        None => Ok(tables),
    }
}

pub(crate) fn read_tables(reader: &dyn KeyValueRead) -> SqlResult<Vec<TableSchema>> {
    let mut tables: Vec<TableSchema> = every_definition(reader)?.iter().map(schema_of).collect();
    for table in &mut tables {
        let internal = if table.schema == crate::schemas::DEFAULT_SCHEMA {
            table.name.clone()
        } else {
            crate::schemas::qualified(&table.schema, &table.name)
        };
        table.comment = crate::comments::relation_comment(reader, &internal)?;
        for (column, comment) in crate::comments::column_comments(reader, &internal)? {
            if let Some(found) = table.columns.iter_mut().find(|known| known.name == column) {
                found.comment = Some(comment);
            }
        }
        table.name = crate::schemas::display(&internal);
    }
    Ok(tables)
}

pub(crate) fn read_table(
    reader: &dyn KeyValueRead,
    internal: &str,
) -> SqlResult<Option<TableSchema>> {
    let Some(bytes) = reader.get(&table_key(internal))? else {
        return Ok(None);
    };
    if crate::encoding::is_view_record(&bytes) {
        return Ok(None);
    }
    let mut table = schema_of(&TableDefinition::decode(internal, &bytes)?);
    table.name = crate::schemas::display(internal);
    Ok(Some(table))
}

pub(crate) fn schema_of(definition: &TableDefinition) -> TableSchema {
    TableSchema {
        name: crate::schemas::base_name(&definition.name).to_owned(),
        schema: crate::schemas::schema_of(&definition.name).to_owned(),
        comment: None,
        columns: definition
            .columns
            .iter()
            .enumerate()
            .map(|(position, column)| ColumnSchema {
                name: column.name.clone(),
                sql_type: column.sql_type,
                not_null: column.not_null,
                default: column.default.clone(),
                default_dialect: definition.default_dialect(position),
                auto_increment: column.auto_increment,
                comment: None,
                generation: definition
                    .generation_of(position)
                    .map(|entry| ColumnGeneration {
                        expression: entry.expression.clone(),
                        dialect: entry.dialect,
                        stored: entry.stored,
                    }),
                on_update_current_timestamp: definition.stamps_on_update(position),
            })
            .collect(),
        primary_key: definition
            .primary_index()
            .map_or(definition.primary_key.as_slice(), |index| {
                index.columns.as_slice()
            })
            .iter()
            .filter_map(|&index| definition.columns.get(index))
            .map(|column| column.name.clone())
            .collect(),
        indexes: definition
            .indexes
            .iter()
            .map(|index| IndexSchema {
                name: index.name.clone(),
                unique: index.unique,
                columns: index
                    .columns
                    .iter()
                    .filter_map(|&column| definition.columns.get(column))
                    .map(|column| column.name.clone())
                    .collect(),
                method: index.method.name().to_owned(),
                orders: (0..index.columns.len())
                    .map(|position| IndexColumnOrder {
                        descending: index.sort_options.is_descending(position),
                        nulls_first: index.sort_options.has_nulls_first(position),
                    })
                    .collect(),
                collations: index.collations.clone(),
                operator_classes: index.operator_classes(),
                expressions: index
                    .computed
                    .expressions
                    .iter()
                    .map(|part| part.as_ref().map(|part| part.text.clone()))
                    .collect(),
                predicate: index
                    .computed
                    .predicate
                    .as_ref()
                    .map(|part| part.text.clone()),
                included: index
                    .computed
                    .included
                    .iter()
                    .filter_map(|&column| definition.columns.get(column))
                    .map(|column| column.name.clone())
                    .collect(),
                exclusion_operators: index.computed.operators.clone(),
                nulls_not_distinct: index.nulls_not_distinct,
                primary: index.computed.primary,
                without_overlaps: index.computed.without_overlaps,
                deferrable: index.computed.deferral.is_deferrable(),
                initially_deferred: index.computed.deferral
                    == crate::index_expressions::Deferral::InitiallyDeferred,
            })
            .collect(),
    }
}
