use super::{QueryResult, Session};
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign_tables::{
    AlterForeignTableAction, AlterServerAction, CREATE_REGISTRY, ForeignColumn, ForeignDataCommand,
    ForeignTable, OPTIONS_TABLE, OptionPlace, Options, PUBLIC, SERVERS_TABLE, TABLES_TABLE,
    changed_options, check_options, column_object, columns_query, file_query, identity_source,
    kind, local_type, mapping_object, option, options_from, options_text, server_source,
    table_source, view_sql,
};
use crate::foreign_writes::WRITE_FUNCTION;
use crate::sqlserver_security::{literal, qualified};
use crate::types::Value;

impl Session<'_> {
    fn foreign_sql(&mut self, text: &str) -> SqlResult<Vec<QueryResult>> {
        let dialect = self.dialect;
        self.dialect = Dialect::PostgreSql;
        let outcome = self.run_quietly(text);
        self.dialect = dialect;
        outcome
    }

    fn foreign_texts(&mut self, text: &str) -> SqlResult<Vec<String>> {
        Ok(self
            .foreign_sql(text)?
            .iter()
            .filter(|result| result.columns.is_some())
            .flat_map(|result| result.rows.iter())
            .filter_map(|row| row.first().and_then(Value::to_text))
            .collect())
    }

    fn foreign_rows(&mut self, text: &str) -> SqlResult<Vec<Vec<String>>> {
        Ok(self
            .foreign_sql(text)?
            .iter()
            .filter(|result| result.columns.is_some())
            .flat_map(|result| result.rows.iter())
            .map(|row| {
                row.iter()
                    .map(|value| value.to_text().unwrap_or_default())
                    .collect()
            })
            .collect())
    }

    fn load_options(&mut self, kind: &str, object: &str) -> SqlResult<Option<Options>> {
        Ok(self
            .foreign_texts(&format!(
                "SELECT options FROM {OPTIONS_TABLE} WHERE kind = {} AND object = {}",
                literal(kind),
                literal(object)
            ))?
            .first()
            .map(|text| options_from(text)))
    }

    fn save_options(
        &mut self,
        kind: &str,
        object: &str,
        options: &[(String, String)],
    ) -> SqlResult<()> {
        self.forget_options(kind, object)?;
        self.foreign_sql(&format!(
            "INSERT INTO {OPTIONS_TABLE} VALUES ({}, {}, {})",
            literal(kind),
            literal(object),
            literal(&options_text(options))
        ))?;
        Ok(())
    }

    fn forget_options(&mut self, kind: &str, object: &str) -> SqlResult<()> {
        self.foreign_sql(&format!(
            "DELETE FROM {OPTIONS_TABLE} WHERE kind = {} AND object = {}",
            literal(kind),
            literal(object)
        ))?;
        Ok(())
    }

    fn server_facts(&mut self, name: &str) -> SqlResult<ServerFacts> {
        let rows = self.foreign_rows(&format!(
            "SELECT wrapper, source FROM {SERVERS_TABLE} WHERE name = {}",
            literal(name)
        ))?;
        let Some([wrapper, source]) = rows.first().map(Vec::as_slice) else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("server \"{name}\" does not exist"),
            ));
        };
        Ok(ServerFacts {
            wrapper: wrapper.clone(),
            source: source.clone(),
        })
    }

    /// The identity foreign tables' views know the server by, which a rename keeps.
    fn identity_of(&mut self, server: &str) -> SqlResult<String> {
        let known = self.foreign_rows(&format!(
            "SELECT object, options FROM {OPTIONS_TABLE} WHERE kind = {}",
            literal(kind::IDENTITY)
        ))?;
        let mut taken = Vec::new();
        for row in known {
            let [identity, options] = row.as_slice() else {
                continue;
            };
            if option(&options_from(options), "server") == Some(server) {
                return Ok(identity.clone());
            }
            taken.push(identity.clone());
        }
        let mut identity = server.to_owned();
        let mut number = 2;
        while taken.contains(&identity) {
            identity = format!("{server}#{number}");
            number += 1;
        }
        self.save_options(
            kind::IDENTITY,
            &identity,
            &[("server".to_owned(), server.to_owned())],
        )?;
        Ok(identity)
    }

    /// Makes the view of the foreign table `name`, or makes it again with `create` as
    /// `CREATE OR REPLACE`.
    fn define_foreign_table(
        &mut self,
        name: &str,
        table: &ForeignTable,
        create: &str,
    ) -> SqlResult<()> {
        let server = self.server_facts(&table.server)?;
        check_options(&server.wrapper, OptionPlace::Table, &table.options)?;
        for column in &table.columns {
            check_options(&server.wrapper, OptionPlace::Column, &column.options)?;
        }
        let (source, query) = table_source(
            &server.source,
            crate::schemas::base_name(name),
            &table.options,
        )?;
        let is_file = server.source == "file:";
        let (source, query) = if is_file {
            crate::delimited_files::check_options(&table.options)?;
            (source, file_query(&table.columns, &table.options))
        } else {
            (identity_source(&self.identity_of(&table.server)?), query)
        };
        self.foreign_sql(&format!(
            "{create} {}",
            view_sql(name, &table.columns, &source, &query)
        ))?;
        self.save_options(kind::TABLE, name, &table.options)?;
        let columns: Options = table
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.type_text.clone()))
            .collect();
        self.save_options(kind::COLUMNS, name, &columns)?;
        for column in &table.columns {
            self.save_options(
                kind::COLUMN,
                &column_object(name, &column.name),
                &column.options,
            )?;
            if let Some(default) = &column.default {
                self.foreign_sql(&format!(
                    "ALTER VIEW {} ALTER COLUMN {} SET DEFAULT {default}",
                    qualified(name),
                    crate::schema::quoted(&column.name)
                ))?;
            }
        }
        Ok(())
    }

    fn add_write_trigger(&mut self, name: &str, table: &ForeignTable) -> SqlResult<()> {
        let server = self.server_facts(&table.server)?;
        let takes_writes =
            server.source.starts_with("postgres") && option(&table.options, "query").is_none();
        if takes_writes {
            self.foreign_sql(&format!(
                "CREATE TRIGGER {WRITE_FUNCTION} INSTEAD OF INSERT OR UPDATE OR DELETE ON {} FOR EACH ROW EXECUTE FUNCTION {WRITE_FUNCTION}()",
                qualified(name)
            ))?;
        }
        Ok(())
    }

    fn create_foreign_table(
        &mut self,
        name: &str,
        columns: &[ForeignColumn],
        server: &str,
        options: &[(String, String)],
        if_not_exists: bool,
    ) -> SqlResult<()> {
        self.server_facts(server)?;
        let known = !self
            .foreign_texts(&format!(
                "SELECT name FROM {TABLES_TABLE} WHERE name = {}",
                literal(name)
            ))?
            .is_empty();
        if known && if_not_exists {
            return Ok(());
        }
        let table = ForeignTable {
            server: server.to_owned(),
            options: options.to_vec(),
            columns: columns.to_vec(),
        };
        self.define_foreign_table(name, &table, "CREATE")?;
        self.foreign_sql(&format!(
            "INSERT INTO {TABLES_TABLE} VALUES ({}, {})",
            literal(name),
            literal(server)
        ))?;
        self.add_write_trigger(name, &table)
    }

    fn import_foreign_schema(
        &mut self,
        remote: &str,
        limit: Option<&(bool, Vec<String>)>,
        server: &str,
        local: &str,
    ) -> SqlResult<()> {
        let source = self.server_facts(server)?.source;
        if source == "file:" {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "a file_fdw server has no schema to import",
            ));
        }
        let identity = self.identity_of(server)?;
        let rows = self.foreign_rows(&format!(
            "SELECT r.o ->> 'table_name', r.o ->> 'column_name', r.o ->> 'data_type' FROM eggdb_foreign({}, {}) AS r(o)",
            literal(&identity_source(&identity)),
            literal(&columns_query(&source, remote))
        ))?;
        let mut tables: Vec<(String, Vec<ForeignColumn>)> = Vec::new();
        for row in rows {
            let [table, column, data_type] = row.as_slice() else {
                continue;
            };
            let wanted = match limit {
                Some((false, names)) => names.iter().any(|name| name == table),
                Some((true, names)) => !names.iter().any(|name| name == table),
                None => true,
            };
            if !wanted {
                continue;
            }
            let column = ForeignColumn::plain(column, local_type(data_type));
            match tables.last_mut() {
                Some((known, columns)) if known == table => columns.push(column),
                _ => tables.push((table.clone(), vec![column])),
            }
        }
        for (table, columns) in tables {
            let options = vec![
                ("schema_name".to_owned(), remote.to_owned()),
                ("table_name".to_owned(), table.clone()),
            ];
            let name = crate::schemas::written_qualified(local, &table);
            self.create_foreign_table(&name, &columns, server, &options, false)?;
        }
        Ok(())
    }

    /// Imports, before an Oracle statement runs, each remote table it reads through a database
    /// link (`table@link`) that is not imported yet, into the link's own local schema.
    pub(super) fn prepare_database_links(&mut self, text: &str) -> SqlResult<()> {
        if self.dialect != Dialect::Oracle || !text.contains('@') {
            return Ok(());
        }
        let Ok(tokens) = crate::lexer::tokenize_in(text, Dialect::Oracle) else {
            return Ok(());
        };
        let mut wanted: Vec<(String, Option<String>, String)> = Vec::new();
        for (at, token) in tokens.iter().enumerate() {
            let crate::lexer::TokenKind::Variable(variable) = &token.kind else {
                continue;
            };
            let Some(link) = variable
                .strip_prefix('@')
                .filter(|link| !link.starts_with('@'))
            else {
                continue;
            };
            let word = |index: usize| match tokens.get(index).map(|token| &token.kind) {
                Some(crate::lexer::TokenKind::Word(word)) => Some(word.to_string()),
                Some(crate::lexer::TokenKind::QuotedIdentifier(name)) => Some(name.clone()),
                _ => None,
            };
            let Some(table) = at.checked_sub(1).and_then(word) else {
                continue;
            };
            let schema = match at.checked_sub(2).map(|index| &tokens[index].kind) {
                Some(crate::lexer::TokenKind::Dot) => at.checked_sub(3).and_then(word),
                _ => None,
            };
            let entry = (link.to_ascii_lowercase(), schema, table);
            if !wanted.contains(&entry) {
                wanted.push(entry);
            }
        }
        for (link, schema, table) in wanted {
            let local = crate::parser::database_link_schema(&link);
            let name = crate::schemas::written_qualified(&local, &table);
            let known = !self
                .foreign_texts(&format!(
                    "SELECT name FROM {TABLES_TABLE} WHERE name = {}",
                    literal(&name)
                ))
                .unwrap_or_default()
                .is_empty();
            if known {
                continue;
            }
            self.foreign_sql(CREATE_REGISTRY)?;
            let Some(source) = self.server_of(&link)? else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "ORA-02019: connection description for remote database not found: {}",
                        link.to_ascii_uppercase()
                    ),
                )
                .with_oracle_code(2019));
            };
            let remote_schema = schema.unwrap_or_else(|| default_remote_schema(&source));
            self.foreign_sql(&format!(
                "CREATE SCHEMA IF NOT EXISTS {}",
                crate::schema::quoted(&local)
            ))?;
            self.import_foreign_schema(&remote_schema, Some(&(false, vec![table])), &link, &local)?;
        }
        Ok(())
    }

    /// Rewrites, before a statement runs, each three-part name `server.schema.table` whose first
    /// part names a foreign server, as Trino names a table of another catalog (D1111): the table
    /// is imported on first use into the local schema `eggdb_federated_<server>_<schema>`, and
    /// the name is replaced by that foreign table's, so one statement joins tables of several
    /// servers, each read with its filters pushed down (D1110). Returns the rewritten text, or
    /// `None` when the statement names no such table.
    pub(super) fn prepare_federated_names(&mut self, text: &str) -> SqlResult<Option<String>> {
        if text.matches('.').count() < 2 || self.dialect == Dialect::Oracle {
            return Ok(None);
        }
        let Ok(tokens) = crate::lexer::tokenize_in(text, self.dialect) else {
            return Ok(None);
        };
        let word = |index: usize| match tokens.get(index).map(|token| &token.kind) {
            Some(crate::lexer::TokenKind::Word(word)) => Some(word.to_ascii_lowercase()),
            Some(crate::lexer::TokenKind::QuotedIdentifier(name)) => Some(name.clone()),
            _ => None,
        };
        let dot = |index: usize| {
            matches!(
                tokens.get(index).map(|token| &token.kind),
                Some(crate::lexer::TokenKind::Dot)
            )
        };
        let mut found: Vec<(usize, usize, String, String, String)> = Vec::new();
        let mut at = 0;
        while at + 4 < tokens.len() {
            if at > 0 && dot(at - 1) {
                at += 1;
                continue;
            }
            let (Some(server), Some(schema), Some(table)) = (word(at), word(at + 2), word(at + 4))
            else {
                at += 1;
                continue;
            };
            if !dot(at + 1) || !dot(at + 3) || dot(at + 5) {
                at += 1;
                continue;
            }
            found.push((tokens[at].start, tokens[at + 4].end, server, schema, table));
            at += 5;
        }
        if found.is_empty() {
            return Ok(None);
        }
        let servers: Vec<String> =
            match self.foreign_texts(&format!("SELECT name FROM {SERVERS_TABLE}")) {
                Ok(names) => names,
                Err(_) => return Ok(None),
            };
        let mut rewritten = String::with_capacity(text.len());
        let mut copied = 0;
        let mut changed = false;
        for (start, end, server, schema, table) in found {
            if !servers.contains(&server) {
                continue;
            }
            let local = federated_schema(&server, &schema);
            let name = crate::schemas::written_qualified(&local, &table);
            let known = !self
                .foreign_texts(&format!(
                    "SELECT name FROM {TABLES_TABLE} WHERE name = {}",
                    literal(&name)
                ))
                .unwrap_or_default()
                .is_empty();
            if !known {
                self.foreign_sql(CREATE_REGISTRY)?;
                self.foreign_sql(&format!(
                    "CREATE SCHEMA IF NOT EXISTS {}",
                    crate::schema::quoted(&local)
                ))?;
                self.import_foreign_schema(
                    &schema,
                    Some(&(false, vec![table.clone()])),
                    &server,
                    &local,
                )?;
            }
            rewritten.push_str(&text[copied..start]);
            rewritten.push_str(&format!(
                "{}.{}",
                crate::schema::quoted(&local),
                crate::schema::quoted(&table)
            ));
            copied = end;
            changed = true;
        }
        if !changed {
            return Ok(None);
        }
        rewritten.push_str(&text[copied..]);
        Ok(Some(rewritten))
    }

    fn server_of(&mut self, name: &str) -> SqlResult<Option<String>> {
        Ok(self
            .foreign_texts(&format!(
                "SELECT source FROM {SERVERS_TABLE} WHERE name = {}",
                literal(name)
            ))?
            .into_iter()
            .next())
    }

    fn foreign_table(&mut self, name: &str) -> SqlResult<Option<ForeignTable>> {
        let Some(server) = self
            .foreign_texts(&format!(
                "SELECT server FROM {TABLES_TABLE} WHERE name = {}",
                literal(name)
            ))?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let mut columns = Vec::new();
        for (column, type_text) in self.load_options(kind::COLUMNS, name)?.unwrap_or_default() {
            let options = self
                .load_options(kind::COLUMN, &column_object(name, &column))?
                .unwrap_or_default();
            columns.push(ForeignColumn {
                name: column,
                type_text,
                options,
                default: None,
            });
        }
        let options = self.load_options(kind::TABLE, name)?.unwrap_or_default();
        Ok(Some(ForeignTable {
            server,
            options,
            columns,
        }))
    }

    fn forget_foreign_table(&mut self, name: &str) -> SqlResult<()> {
        for (column, _) in self.load_options(kind::COLUMNS, name)?.unwrap_or_default() {
            self.forget_options(kind::COLUMN, &column_object(name, &column))?;
        }
        self.forget_options(kind::COLUMNS, name)?;
        self.forget_options(kind::TABLE, name)?;
        self.foreign_sql(&format!(
            "DELETE FROM {TABLES_TABLE} WHERE name = {}",
            literal(name)
        ))?;
        Ok(())
    }

    fn move_foreign_table(&mut self, from: &str, to: &str, table: &ForeignTable) -> SqlResult<()> {
        self.forget_foreign_table(from)?;
        self.save_options(kind::TABLE, to, &table.options)?;
        let columns: Options = table
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.type_text.clone()))
            .collect();
        self.save_options(kind::COLUMNS, to, &columns)?;
        for column in &table.columns {
            self.save_options(
                kind::COLUMN,
                &column_object(to, &column.name),
                &column.options,
            )?;
        }
        self.foreign_sql(&format!(
            "INSERT INTO {TABLES_TABLE} VALUES ({}, {})",
            literal(to),
            literal(&table.server)
        ))?;
        Ok(())
    }

    fn alter_foreign_table(
        &mut self,
        name: &str,
        actions: &[AlterForeignTableAction],
    ) -> SqlResult<()> {
        let mut name = name.to_owned();
        for action in actions {
            let Some(mut table) = self.foreign_table(&name)? else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("foreign table \"{name}\" does not exist"),
                ));
            };
            let missing = |column: &str| {
                SqlError::new(
                    SqlState::UNDEFINED_COLUMN,
                    format!(
                        "column \"{column}\" of relation \"{}\" does not exist",
                        crate::schemas::base_name(&name)
                    ),
                )
            };
            match action {
                AlterForeignTableAction::Unchecked => {}
                AlterForeignTableAction::Options(changes) => {
                    let had_query = option(&table.options, "query").is_some();
                    table.options = changed_options(&table.options, changes)?;
                    self.define_foreign_table(&name, &table, "CREATE OR REPLACE")?;
                    if had_query != option(&table.options, "query").is_some() {
                        self.foreign_sql(&format!(
                            "DROP TRIGGER IF EXISTS {WRITE_FUNCTION} ON {}",
                            qualified(&name)
                        ))?;
                        self.add_write_trigger(&name, &table)?;
                    }
                }
                AlterForeignTableAction::AddColumn(column) => {
                    if table.columns.iter().any(|known| known.name == column.name) {
                        return Err(SqlError::new(
                            SqlState::DUPLICATE_COLUMN,
                            format!(
                                "column \"{}\" of relation \"{}\" already exists",
                                column.name,
                                crate::schemas::base_name(&name)
                            ),
                        ));
                    }
                    table.columns.push(column.clone());
                    self.define_foreign_table(&name, &table, "CREATE OR REPLACE")?;
                }
                AlterForeignTableAction::DropColumn {
                    name: column,
                    if_exists,
                    cascade,
                } => {
                    let Some(at) = table.columns.iter().position(|known| known.name == *column)
                    else {
                        if *if_exists {
                            continue;
                        }
                        return Err(missing(column));
                    };
                    table.columns.remove(at);
                    self.forget_options(kind::COLUMN, &column_object(&name, column))?;
                    self.make_foreign_table_again(&name, &table, *cascade)?;
                }
                AlterForeignTableAction::ColumnType {
                    name: column,
                    type_text,
                } => {
                    let known = table
                        .columns
                        .iter_mut()
                        .find(|known| known.name == *column)
                        .ok_or_else(|| missing(column))?;
                    known.type_text.clone_from(type_text);
                    self.make_foreign_table_again(&name, &table, false)?;
                }
                AlterForeignTableAction::ColumnOptions {
                    name: column,
                    changes,
                } => {
                    let known = table
                        .columns
                        .iter_mut()
                        .find(|known| known.name == *column)
                        .ok_or_else(|| missing(column))?;
                    known.options = changed_options(&known.options, changes)?;
                    self.define_foreign_table(&name, &table, "CREATE OR REPLACE")?;
                }
                AlterForeignTableAction::RenameColumn { from, to } => {
                    let known = table
                        .columns
                        .iter_mut()
                        .find(|known| known.name == *from)
                        .ok_or_else(|| missing(from))?;
                    if option(&known.options, "column_name").is_none() {
                        known.options.push(("column_name".to_owned(), from.clone()));
                    }
                    known.name.clone_from(to);
                    self.foreign_sql(&format!(
                        "ALTER VIEW {} RENAME COLUMN {} TO {}",
                        qualified(&name),
                        crate::schema::quoted(from),
                        crate::schema::quoted(to)
                    ))?;
                    self.move_foreign_table(&name, &name, &table)?;
                }
                AlterForeignTableAction::RenameTo(to) => {
                    if option(&table.options, "table_name").is_none()
                        && option(&table.options, "query").is_none()
                    {
                        let old = crate::schemas::base_name(&name).to_owned();
                        if option(&table.options, "filename").is_none() {
                            table.options.push(("table_name".to_owned(), old));
                        }
                    }
                    self.foreign_sql(&format!(
                        "ALTER VIEW {} RENAME TO {}",
                        qualified(&name),
                        crate::schema::quoted(to)
                    ))?;
                    let renamed = crate::schemas::qualified(crate::schemas::schema_of(&name), to);
                    self.move_foreign_table(&name, &renamed, &table)?;
                    name = renamed;
                }
                AlterForeignTableAction::SetSchema(schema) => {
                    self.foreign_sql(&format!(
                        "ALTER VIEW {} SET SCHEMA {}",
                        qualified(&name),
                        crate::schema::quoted(schema)
                    ))?;
                    let moved = crate::schemas::qualified(schema, crate::schemas::base_name(&name));
                    self.move_foreign_table(&name, &moved, &table)?;
                    name = moved;
                }
                AlterForeignTableAction::Owner(role) => {
                    self.foreign_sql(&format!(
                        "ALTER VIEW {} OWNER TO {}",
                        qualified(&name),
                        crate::schema::quoted(role)
                    ))?;
                }
            }
        }
        Ok(())
    }

    fn make_foreign_table_again(
        &mut self,
        name: &str,
        table: &ForeignTable,
        cascade: bool,
    ) -> SqlResult<()> {
        self.foreign_sql(&format!(
            "DROP VIEW {}{}",
            qualified(name),
            if cascade { " CASCADE" } else { "" }
        ))?;
        self.define_foreign_table(name, table, "CREATE")?;
        self.add_write_trigger(name, table)
    }

    fn alter_server(&mut self, name: &str, action: &AlterServerAction) -> SqlResult<()> {
        let server = self.server_facts(name)?;
        match action {
            AlterServerAction::Options(changes) => {
                let options = changed_options(
                    &self.load_options(kind::SERVER, name)?.unwrap_or_default(),
                    changes,
                )?;
                let source = server_source(&server.wrapper, &options)?;
                self.save_options(kind::SERVER, name, &options)?;
                self.foreign_sql(&format!(
                    "UPDATE {SERVERS_TABLE} SET source = {} WHERE name = {}",
                    literal(&source),
                    literal(name)
                ))?;
            }
            AlterServerAction::Owner(role) => {
                self.save_options(
                    kind::OWNER,
                    &mapping_object("server", name),
                    &[("role".to_owned(), role.clone())],
                )?;
            }
            AlterServerAction::RenameTo(to) => {
                if self.server_of(to)?.is_some() {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("server \"{to}\" already exists"),
                    ));
                }
                let identity = self.identity_of(name)?;
                self.save_options(
                    kind::IDENTITY,
                    &identity,
                    &[("server".to_owned(), to.clone())],
                )?;
                let options = self.load_options(kind::SERVER, name)?.unwrap_or_default();
                self.forget_options(kind::SERVER, name)?;
                self.save_options(kind::SERVER, to, &options)?;
                if let Some(owner) =
                    self.load_options(kind::OWNER, &mapping_object("server", name))?
                {
                    self.forget_options(kind::OWNER, &mapping_object("server", name))?;
                    self.save_options(kind::OWNER, &mapping_object("server", to), &owner)?;
                }
                for role in self.mapped_roles(name)? {
                    let options = self
                        .load_options(kind::MAPPING, &mapping_object(name, &role))?
                        .unwrap_or_default();
                    self.forget_options(kind::MAPPING, &mapping_object(name, &role))?;
                    self.save_options(kind::MAPPING, &mapping_object(to, &role), &options)?;
                }
                let (from, to) = (literal(name), literal(to));
                self.foreign_sql(&format!(
                    "UPDATE {SERVERS_TABLE} SET name = {to} WHERE name = {from}; UPDATE {TABLES_TABLE} SET server = {to} WHERE server = {from}"
                ))?;
            }
        }
        Ok(())
    }

    fn mapped_roles(&mut self, server: &str) -> SqlResult<Vec<String>> {
        let objects = self.foreign_texts(&format!(
            "SELECT object FROM {OPTIONS_TABLE} WHERE kind = {}",
            literal(kind::MAPPING)
        ))?;
        Ok(objects
            .iter()
            .filter_map(|object| object.split_once('\n'))
            .filter(|(of, _)| *of == server)
            .map(|(_, role)| role.to_owned())
            .collect())
    }

    fn mapped_role(&self, role: Option<&String>) -> String {
        role.cloned().unwrap_or_else(|| {
            self.settings
                .get("session_authorization")
                .unwrap_or_default()
        })
    }

    /// Changes a user mapping: `change` gets its options, `None` when the role has none, and
    /// answers its new ones, `None` to remove it.
    fn change_mapping(
        &mut self,
        role: Option<&String>,
        server: &str,
        change: impl FnOnce(Option<Options>, &SqlError) -> SqlResult<Option<Options>>,
    ) -> SqlResult<()> {
        let facts = self.server_facts(server)?;
        let role = self.mapped_role(role);
        let object = mapping_object(server, &role);
        let shown = if role == PUBLIC { "public" } else { &role };
        let missing = SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("user mapping for \"{shown}\" does not exist for server \"{server}\""),
        );
        let stored = self.load_options(kind::MAPPING, &object)?;
        match change(stored, &missing)? {
            Some(options) => {
                check_options(&facts.wrapper, OptionPlace::Mapping, &options)?;
                self.save_options(kind::MAPPING, &object, &options)
            }
            None => self.forget_options(kind::MAPPING, &object),
        }
    }

    pub(super) fn run_foreign_data(
        &mut self,
        command: &ForeignDataCommand,
    ) -> SqlResult<QueryResult> {
        let dialect = self.dialect;
        self.dialect = Dialect::PostgreSql;
        let changed = self.atomically(|session| {
            session.run_quietly(CREATE_REGISTRY)?;
            session.apply_foreign_data(command)
        });
        self.dialect = dialect;
        changed.map(|()| QueryResult::command(command.tag()))
    }

    fn drop_servers(
        &mut self,
        names: &[crate::ast::Name],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<()> {
        for name in names {
            if self.server_of(&name.text)?.is_none() {
                if if_exists {
                    continue;
                }
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("server \"{}\" does not exist", name.text),
                ));
            }
            let tables = self.foreign_texts(&format!(
                "SELECT name FROM {TABLES_TABLE} WHERE server = {}",
                literal(&name.text)
            ))?;
            let roles = self.mapped_roles(&name.text)?;
            if !(tables.is_empty() && roles.is_empty()) && !cascade {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!(
                        "cannot drop server {} because other objects depend on it",
                        name.text
                    ),
                )
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            for table in &tables {
                self.foreign_sql(&format!("DROP VIEW IF EXISTS {}", qualified(table)))?;
                self.forget_foreign_table(table)?;
            }
            for role in roles {
                self.forget_options(kind::MAPPING, &mapping_object(&name.text, &role))?;
            }
            let identity = self.identity_of(&name.text)?;
            self.forget_options(kind::IDENTITY, &identity)?;
            self.forget_options(kind::SERVER, &name.text)?;
            self.forget_options(kind::OWNER, &mapping_object("server", &name.text))?;
            self.foreign_sql(&format!(
                "DELETE FROM {SERVERS_TABLE} WHERE name = {}",
                literal(&name.text)
            ))?;
        }
        Ok(())
    }

    fn drop_wrappers(
        &mut self,
        names: &[crate::ast::Name],
        if_exists: bool,
        cascade: bool,
    ) -> SqlResult<()> {
        for name in names {
            if self.load_options(kind::WRAPPER, &name.text)?.is_none() {
                if if_exists {
                    continue;
                }
                return Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("foreign-data wrapper \"{}\" does not exist", name.text),
                ));
            }
            let servers = self.foreign_texts(&format!(
                "SELECT name FROM {SERVERS_TABLE} WHERE wrapper = {}",
                literal(&name.text)
            ))?;
            if !servers.is_empty() && !cascade {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!(
                        "cannot drop foreign-data wrapper {} because other objects depend on it",
                        name.text
                    ),
                )
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            let servers: Vec<crate::ast::Name> = servers
                .into_iter()
                .map(|text| crate::ast::Name {
                    text,
                    position: name.position,
                })
                .collect();
            self.drop_servers(&servers, true, true)?;
            self.forget_options(kind::WRAPPER, &name.text)?;
        }
        Ok(())
    }

    fn apply_foreign_data(&mut self, command: &ForeignDataCommand) -> SqlResult<()> {
        match command {
            ForeignDataCommand::CreateWrapper { name, options } => {
                if self.load_options(kind::WRAPPER, &name.text)?.is_some() {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("foreign-data wrapper \"{}\" already exists", name.text),
                    ));
                }
                self.save_options(kind::WRAPPER, &name.text, options)
            }
            ForeignDataCommand::AlterWrapper { name, changes } => {
                let options = self
                    .load_options(kind::WRAPPER, &name.text)?
                    .ok_or_else(|| {
                        SqlError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("foreign-data wrapper \"{}\" does not exist", name.text),
                        )
                    })?;
                self.save_options(
                    kind::WRAPPER,
                    &name.text,
                    &changed_options(&options, changes)?,
                )
            }
            ForeignDataCommand::DropWrapper {
                names,
                if_exists,
                cascade,
            } => self.drop_wrappers(names, *if_exists, *cascade),
            ForeignDataCommand::CreateServer {
                name,
                wrapper,
                options,
                if_not_exists,
            } => {
                let source = server_source(wrapper, options)?;
                if self.server_of(&name.text)?.is_some() {
                    if *if_not_exists {
                        return Ok(());
                    }
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("server \"{}\" already exists", name.text),
                    ));
                }
                self.foreign_sql(&format!(
                    "INSERT INTO {SERVERS_TABLE} VALUES ({}, {}, {})",
                    literal(&name.text),
                    literal(wrapper),
                    literal(&source)
                ))?;
                self.save_options(kind::SERVER, &name.text, options)?;
                self.identity_of(&name.text).map(drop)
            }
            ForeignDataCommand::AlterServer { name, action } => {
                self.alter_server(&name.text, action)
            }
            ForeignDataCommand::DropServer {
                names,
                if_exists,
                cascade,
            } => self.drop_servers(names, *if_exists, *cascade),
            ForeignDataCommand::CreateMapping {
                role,
                server,
                options,
                if_not_exists,
            } => {
                let shown = self.mapped_role(role.as_ref());
                self.change_mapping(role.as_ref(), server, |stored, _| match stored {
                    Some(stored) if *if_not_exists => Ok(Some(stored)),
                    Some(_) => Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!(
                            "user mapping for \"{}\" already exists for server \"{server}\"",
                            if shown == PUBLIC { "public" } else { &shown }
                        ),
                    )),
                    None => Ok(Some(options.clone())),
                })
            }
            ForeignDataCommand::AlterMapping {
                role,
                server,
                changes,
            } => self.change_mapping(role.as_ref(), server, |stored, missing| {
                changed_options(&stored.ok_or_else(|| missing.clone())?, changes).map(Some)
            }),
            ForeignDataCommand::DropMapping {
                role,
                server,
                if_exists,
            } => {
                if *if_exists && self.server_of(server)?.is_none() {
                    return Ok(());
                }
                self.change_mapping(role.as_ref(), server, |stored, missing| {
                    if stored.is_none() && !*if_exists {
                        Err(missing.clone())
                    } else {
                        Ok(None)
                    }
                })
            }
            ForeignDataCommand::CreateTable {
                name,
                columns,
                server,
                options,
                if_not_exists,
            } => self.create_foreign_table(&name.text, columns, server, options, *if_not_exists),
            ForeignDataCommand::AlterTable {
                name,
                if_exists,
                actions,
            } => {
                if *if_exists && self.foreign_table(&name.text)?.is_none() {
                    return Ok(());
                }
                self.alter_foreign_table(&name.text, actions)
            }
            ForeignDataCommand::ImportSchema {
                remote,
                limit,
                server,
                local,
                ..
            } => self.import_foreign_schema(remote, limit.as_ref(), server, local),
            ForeignDataCommand::DropTable { names, if_exists } => {
                for name in names {
                    if self.foreign_table(&name.text)?.is_none() {
                        if *if_exists {
                            continue;
                        }
                        return Err(SqlError::new(
                            SqlState::UNDEFINED_TABLE,
                            format!("foreign table \"{}\" does not exist", name.text),
                        ));
                    }
                    self.foreign_sql(&format!("DROP VIEW {}", qualified(&name.text)))?;
                    self.forget_foreign_table(&name.text)?;
                }
                Ok(())
            }
        }
    }
}

struct ServerFacts {
    wrapper: String,
    source: String,
}

/// The local schema a federated server's remote schema is imported into (D1111).
pub(crate) fn federated_schema(server: &str, schema: &str) -> String {
    let clean = |part: &str| -> String {
        part.chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect()
    };
    format!("eggdb_federated_{}_{}", clean(server), clean(schema))
}

fn default_remote_schema(source: &str) -> String {
    if source.starts_with("mysql://") {
        let path = source.splitn(4, '/').nth(3).unwrap_or_default();
        path.split('?').next().unwrap_or_default().to_owned()
    } else if source.starts_with("sqlserver://") {
        "dbo".to_owned()
    } else {
        "public".to_owned()
    }
}

#[cfg(test)]
mod federated_tests {
    use super::federated_schema;
    use crate::memory_store::MemoryStore;
    use crate::{Session, SqlError};

    fn run(session: &mut Session<'_>, sql: &str) -> Result<(), SqlError> {
        session.execute(sql, &mut |_| {})
    }

    #[test]
    fn federated_schemas_are_named_for_the_server_and_schema() {
        assert_eq!(
            federated_schema("Sales-EU", "public"),
            "eggdb_federated_sales_eu_public"
        );
    }

    #[test]
    fn a_three_part_name_reads_through_the_server_it_names() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        run(&mut session, "CREATE SERVER sales FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'sales.example', dbname 'sales')").unwrap();
        let routed = run(&mut session, "SELECT o.id FROM sales.public.orders AS o JOIN sales.public.customers AS c ON c.id = o.customer").unwrap_err();
        assert!(
            routed.to_string().contains("foreign sources are off"),
            "{routed}"
        );
        run(&mut session, "CREATE SCHEMA app").unwrap();
        run(&mut session, "CREATE TABLE app.t (id integer)").unwrap();
        let local = run(&mut session, "SELECT * FROM nowhere.app.t");
        assert!(local.is_err_and(|error| !error.to_string().contains("foreign sources")));
    }
}
