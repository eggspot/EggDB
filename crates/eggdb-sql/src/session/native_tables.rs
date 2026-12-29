use super::{Binding, QueryResult, Session};
use crate::ast::{
    Delete, Expr, ExprKind, Insert, InsertSource, InsertValue, Literal, Name, OnDuplicate, Query,
    Select, SelectItem, Statement, TableReference, Update,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::native_tables::{
    NativeChange, NativeConflict, NativeTable, NativeTransactionStep, failed, key_of, literal,
    module_and_arguments, no_such_module, opened, record, text_of,
};
use crate::types::Value;
use std::sync::Arc;

fn conflict_of(insert: &Insert) -> NativeConflict {
    match (
        &insert.on_duplicate,
        insert.rollback_on_conflict,
        insert.keeps_changes_on_conflict,
    ) {
        (OnDuplicate::Ignore, _, _) => NativeConflict::Ignore,
        (OnDuplicate::Replace, _, _) => NativeConflict::Replace,
        (_, true, _) => NativeConflict::Rollback,
        (_, _, true) => NativeConflict::Fail,
        _ => NativeConflict::Abort,
    }
}

fn column_expr(name: &str, position: usize) -> Expr {
    Expr {
        kind: ExprKind::Column {
            qualifier: None,
            name: name.to_owned(),
        },
        position,
    }
}

fn plain_select(items: Vec<Expr>, table: TableReference, filter: Option<Expr>) -> Select {
    Select {
        distinct: false,
        items: items
            .into_iter()
            .enumerate()
            .map(|(at, expr)| SelectItem::Expr {
                expr,
                alias: Some(format!("c{at}")),
            })
            .collect(),
        from: Some(crate::ast::FromClause {
            first: table,
            joins: Vec::new(),
        }),
        filter,
        group_by: Vec::new(),
        grouping_sets: None,
        distinct_on: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: None,
        locking: None,
    }
}

impl Session<'_> {
    /// The program's table a statement changes, when it changes one.
    pub(super) fn native_target(&mut self, name: &str) -> SqlResult<Option<Arc<dyn NativeTable>>> {
        if !self.sqlite() {
            return Ok(None);
        }
        let is_stored = self.read(|reader, cache| Ok(cache.relation(reader, name)?.is_some()))?;
        if is_stored {
            return Ok(None);
        }
        self.read(|reader, _| opened(Some(reader), name))
    }

    /// Changes a table whose content the database keeps, in the statement's own transaction.
    fn change_stored(
        &mut self,
        name: &str,
        changes: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        let mut outcome = (0, None);
        self.write("INSERT", |writer, _| {
            let table =
                crate::stored_modules::opened(writer, name)?.ok_or_else(|| no_such_module(name))?;
            outcome = table.change(writer, changes)?;
            Ok(QueryResult::command("INSERT"))
        })?;
        Ok(outcome)
    }

    fn change_native(
        &mut self,
        name: &str,
        table: &Arc<dyn NativeTable>,
        changes: Vec<NativeChange>,
    ) -> SqlResult<(usize, Option<i64>)> {
        if self.is_stored_module(name)? {
            return self.change_stored(name, changes);
        }
        let outside = !self.in_block();
        if outside || self.note_native_table(table) {
            table
                .transaction(NativeTransactionStep::Begin)
                .map_err(failed)?;
        }
        let mut last = None;
        let mut count = 0;
        for change in &changes {
            match table.change(change) {
                Ok(rowid) => {
                    count += 1;
                    if matches!(change, NativeChange::Insert { .. }) {
                        last = Some(rowid);
                    }
                }
                Err(message) => {
                    if outside {
                        let _ = table.transaction(NativeTransactionStep::Rollback);
                    }
                    return Err(failed(message));
                }
            }
        }
        if outside {
            table
                .transaction(NativeTransactionStep::Sync)
                .map_err(failed)?;
            table
                .transaction(NativeTransactionStep::Commit)
                .map_err(failed)?;
        }
        Ok((count, last))
    }

    pub(super) fn insert_native(
        &mut self,
        table: &Arc<dyn NativeTable>,
        insert: &Insert,
    ) -> SqlResult<QueryResult> {
        let columns = table.columns();
        let places: Vec<Option<usize>> = match &insert.columns {
            None => (0..columns.len())
                .filter(|at| !columns[*at].hidden)
                .map(Some)
                .collect(),
            Some(names) => names
                .iter()
                .map(|name| {
                    let place = columns
                        .iter()
                        .position(|column| column.name.eq_ignore_ascii_case(&name.text));
                    let is_rowid =
                        crate::system_columns::SQLITE_ROWIDS.contains(&name.text.as_str());
                    if place.is_none() && !is_rowid {
                        return Err(SqlError::new(
                            SqlState::UNDEFINED_COLUMN,
                            format!(
                                "table {} has no column named {}",
                                insert.table.name.text, name.text
                            ),
                        )
                        .with_sqlite_code(1));
                    }
                    Ok(place)
                })
                .collect::<SqlResult<_>>()?,
        };
        let rows: Vec<Vec<Value>> = match &insert.source {
            InsertSource::DefaultValues => vec![Vec::new()],
            InsertSource::Query(query) => self.native_query(query.as_ref().clone())?,
            InsertSource::Values(rows) => {
                let mut evaluated = Vec::with_capacity(rows.len());
                for row in rows {
                    let values = row
                        .iter()
                        .map(|value| match value {
                            InsertValue::Expr(expr) => expr.clone(),
                            InsertValue::Default => literal(Literal::Null),
                        })
                        .collect();
                    let mut select = plain_select(values, insert.table.clone(), None);
                    select.from = None;
                    evaluated.extend(self.native_query(Query::of_select(select, 0))?);
                }
                evaluated
            }
        };
        let on_conflict = conflict_of(insert);
        let mut changes = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != places.len() && !row.is_empty() {
                return Err(SqlError::syntax(
                    format!("{} values for {} columns", row.len(), places.len()),
                    insert.table.name.position,
                ));
            }
            let mut values = vec![Value::Null; columns.len()];
            let mut rowid = None;
            for (place, value) in places.iter().zip(row) {
                match place {
                    Some(place) => values[*place] = value,
                    None => rowid = value.as_integer(),
                }
            }
            changes.push(NativeChange::Insert {
                rowid,
                values,
                on_conflict,
            });
        }
        let (count, last) = self.change_native(&insert.table.name.text, table, changes)?;
        let mut result = QueryResult::command(format!("INSERT 0 {count}"));
        result.last_insert_rowid = last;
        Ok(result)
    }

    fn native_query(&mut self, mut query: Query) -> SqlResult<Vec<Vec<Value>>> {
        let settings = Arc::clone(&self.settings);
        let binding = Binding {
            settings: &settings,
            walk_expressions: true,
            target_privilege: None,
        };
        self.read(|reader, tables| {
            binding.query(reader, tables, &mut query)?;
            crate::execute::query(reader, tables, &query, false)
        })
        .map(|result| result.rows)
    }

    pub(super) fn delete_native(
        &mut self,
        table: &Arc<dyn NativeTable>,
        delete: &Delete,
    ) -> SqlResult<QueryResult> {
        let select = plain_select(
            vec![column_expr("rowid", delete.table.name.position)],
            delete.table.clone(),
            delete.filter.clone(),
        );
        let changes: Vec<NativeChange> = self
            .native_query(Query::of_select(select, 0))?
            .iter()
            .filter_map(|row| row.first()?.as_integer().map(NativeChange::Delete))
            .collect();
        let (count, _) = self.change_native(&delete.table.name.text, table, changes)?;
        Ok(QueryResult::command(format!("DELETE {count}")))
    }

    pub(super) fn update_native(
        &mut self,
        table: &Arc<dyn NativeTable>,
        update: &Update,
    ) -> SqlResult<QueryResult> {
        let columns = table.columns();
        let position = update.table.name.position;
        let assigned = |name: &str| {
            update
                .assignments
                .iter()
                .find_map(|(column, value)| match value {
                    InsertValue::Expr(expr) if column.text.eq_ignore_ascii_case(name) => {
                        Some(expr.clone())
                    }
                    _ => None,
                })
        };
        let mut items = vec![column_expr("rowid", position)];
        items.push(assigned("rowid").unwrap_or_else(|| column_expr("rowid", position)));
        items.extend(columns.iter().map(|column| {
            assigned(&column.name).unwrap_or_else(|| column_expr(&column.name, position))
        }));
        let select = plain_select(items, update.table.clone(), update.filter.clone());
        let on_conflict = match update.conflict_resolution {
            crate::ast::ConflictResolution::Rollback => NativeConflict::Rollback,
            crate::ast::ConflictResolution::Fail => NativeConflict::Fail,
            crate::ast::ConflictResolution::Ignore => NativeConflict::Ignore,
            crate::ast::ConflictResolution::Replace => NativeConflict::Replace,
            _ => NativeConflict::Abort,
        };
        let mut changes = Vec::new();
        for row in self.native_query(Query::of_select(select, 0))? {
            let mut row = row.into_iter();
            let rowid = row.next().and_then(|value| value.as_integer());
            let new_rowid = row.next().and_then(|value| value.as_integer());
            if let (Some(rowid), Some(new_rowid)) = (rowid, new_rowid) {
                changes.push(NativeChange::Update {
                    rowid,
                    new_rowid,
                    values: row.collect(),
                    on_conflict,
                });
            }
        }
        let (count, _) = self.change_native(&update.table.name.text, table, changes)?;
        Ok(QueryResult::command(format!("UPDATE {count}")))
    }

    /// `CREATE VIRTUAL TABLE` with a module of the program's.
    pub(super) fn create_native(
        &mut self,
        name: &Name,
        text: &str,
        if_not_exists: bool,
    ) -> SqlResult<QueryResult> {
        let taken = self.read(|reader, cache| {
            Ok(cache.relation(reader, &name.text)?.is_some()
                || text_of(reader, &name.text)?.is_some())
        })?;
        if taken {
            if if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE"));
            }
            return Err(SqlError::new(
                SqlState::DUPLICATE_TABLE,
                format!("table {} already exists", name.text),
            )
            .with_sqlite_code(1)
            .at(name.position));
        }
        let (module_name, arguments) = module_and_arguments(text)
            .ok_or_else(|| SqlError::syntax("a malformed CREATE VIRTUAL TABLE", name.position))?;
        let module = crate::native_functions::module(&module_name)
            .filter(|module| !module.only_eponymous())
            .ok_or_else(|| no_such_module(&module_name))?;
        let table = module.open(&name.text, &arguments, true).map_err(failed)?;
        if crate::stored_modules::is_stored(&module_name) {
            return self.create_stored(&name.text, text);
        }
        self.write("CREATE TABLE", |writer, _| {
            record(writer, &name.text, text)?;
            Ok(QueryResult::command("CREATE TABLE"))
        })?;
        crate::native_functions::keep_table(&name.text, &table);
        Ok(QueryResult::command("CREATE TABLE"))
    }

    fn is_stored_module(&mut self, name: &str) -> SqlResult<bool> {
        self.read(|reader, _| Ok(crate::stored_modules::opened(reader, name)?.is_some()))
    }

    /// Makes a table of SQLite's own modules with the shadow tables it keeps its content in.
    fn create_stored(&mut self, name: &str, text: &str) -> SqlResult<QueryResult> {
        self.write("CREATE TABLE", |writer, tables| {
            record(writer, name, text)?;
            let table =
                crate::stored_modules::opened(writer, name)?.ok_or_else(|| no_such_module(name))?;
            for (end, sql) in table.shadows() {
                let shadow = format!("{name}_{end}");
                if tables.relation(writer, &shadow)?.is_some() {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_TABLE,
                        format!("table {shadow} already exists"),
                    )
                    .with_sqlite_code(1));
                }
                let create = crate::stored_modules::shadow_statement(&sql)?;
                crate::sqlite_schema_text::create_table(
                    writer,
                    tables,
                    &create,
                    crate::Dialect::Sqlite,
                )?;
            }
            table.created(writer)?;
            Ok(QueryResult::command("CREATE TABLE"))
        })
    }

    /// `ALTER TABLE name RENAME TO to` of a virtual table; `false` when `name` is none.
    fn rename_native(&mut self, name: &str, to: &Name) -> SqlResult<bool> {
        let Some(text) = self.read(|reader, _| text_of(reader, name))? else {
            return Ok(false);
        };
        let is_stored = self.is_stored_module(name)?;
        if !is_stored && let Some(table) = self.read(|reader, _| opened(Some(reader), name))? {
            table.renamed(&to.text).map_err(failed)?;
        }
        let renamed = crate::native_tables::renamed_text(&text, &to.text)
            .ok_or_else(|| SqlError::syntax("a malformed CREATE VIRTUAL TABLE", to.position))?;
        self.write("ALTER TABLE", |writer, tables| {
            if tables.relation(writer, &to.text)?.is_some() || text_of(writer, &to.text)?.is_some()
            {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_TABLE,
                    format!(
                        "there is already another table or index with this name: {}",
                        to.text
                    ),
                )
                .with_sqlite_code(1));
            }
            let shadows = crate::stored_modules::opened(writer, name)?
                .map(|table| table.shadows())
                .unwrap_or_default();
            for (end, _) in shadows {
                let place = |text: String| Name {
                    text,
                    position: to.position,
                };
                let alter = crate::ast::AlterTable {
                    name: place(format!("{name}_{end}")),
                    only: false,
                    if_exists: false,
                    actions: vec![crate::ast::AlterAction::RenameTable(place(format!(
                        "{}_{end}",
                        to.text
                    )))],
                };
                crate::alter::alter_table(writer, tables, &alter, crate::Dialect::Sqlite)?;
            }
            writer.delete(&key_of(name))?;
            record(writer, &to.text, &renamed)?;
            Ok(QueryResult::command("ALTER TABLE"))
        })?;
        crate::native_functions::forget_table(name);
        Ok(true)
    }

    /// Runs `statement` when it changes, makes or drops a table the program supplies.
    pub(super) fn run_on_native_table(
        &mut self,
        statement: &mut Statement,
    ) -> SqlResult<Option<QueryResult>> {
        let target = match statement {
            Statement::Insert(insert) => &insert.table.name.text,
            Statement::Update(update) => &update.table.name.text,
            Statement::Delete(delete) => &delete.table.name.text,
            Statement::CreateVirtualTable {
                name,
                text,
                if_not_exists,
            } => {
                return self.create_native(name, text, *if_not_exists).map(Some);
            }
            Statement::AlterTable(alter) => {
                let [crate::ast::AlterAction::RenameTable(to)] = alter.actions.as_slice() else {
                    return Ok(None);
                };
                return Ok(self
                    .rename_native(&alter.name.text, to)?
                    .then(|| QueryResult::command("ALTER TABLE")));
            }
            Statement::DropTable { names, .. } => {
                let mut left = Vec::new();
                for name in names.iter() {
                    if !self.drop_native(&name.text)? {
                        left.push(name.clone());
                    }
                }
                if left.is_empty() && !names.is_empty() {
                    return Ok(Some(QueryResult::command("DROP TABLE")));
                }
                *names = left;
                return Ok(None);
            }
            _ => return Ok(None),
        };
        let Some(table) = self.native_target(&target.clone())? else {
            return Ok(None);
        };
        match statement {
            Statement::Insert(insert) => self.insert_native(&table, insert),
            Statement::Update(update) => self.update_native(&table, update),
            Statement::Delete(delete) => self.delete_native(&table, delete),
            _ => return Ok(None),
        }
        .map(Some)
    }

    fn note_native_table(&mut self, table: &Arc<dyn NativeTable>) -> bool {
        if self
            .native_tables
            .iter()
            .any(|known| Arc::ptr_eq(known, table))
        {
            return false;
        }
        self.native_tables.push(Arc::clone(table));
        true
    }

    /// Tells the program's tables a block changed that it is about to commit.
    pub(super) fn sync_native_tables(&mut self) -> SqlResult<()> {
        for table in &self.native_tables {
            table
                .transaction(NativeTransactionStep::Sync)
                .map_err(failed)?;
        }
        Ok(())
    }

    /// Tells them how the block ended.
    pub(super) fn end_native_tables(&mut self, committed: bool) {
        let step = if committed {
            NativeTransactionStep::Commit
        } else {
            NativeTransactionStep::Rollback
        };
        for table in std::mem::take(&mut self.native_tables) {
            let _ = table.transaction(step);
        }
    }

    /// `DROP TABLE` of a program's table; `false` when `name` is none.
    pub(super) fn drop_native(&mut self, name: &str) -> SqlResult<bool> {
        if self.read(|reader, _| text_of(reader, name))?.is_none() {
            return Ok(false);
        }
        if !self.is_stored_module(name)?
            && let Some(table) = self.read(|reader, _| opened(Some(reader), name))?
        {
            table.dropped().map_err(failed)?;
        }
        self.write("DROP TABLE", |writer, tables| {
            if let Some(table) = crate::stored_modules::opened(writer, name)? {
                let shadows: Vec<Name> = table
                    .shadows()
                    .into_iter()
                    .map(|(end, _)| Name {
                        text: format!("{name}_{end}"),
                        position: 0,
                    })
                    .collect();
                crate::execute::drop_tables(
                    writer,
                    tables,
                    &shadows,
                    true,
                    false,
                    crate::Dialect::Sqlite,
                )?;
            }
            writer.delete(&key_of(name))?;
            Ok(QueryResult::command("DROP TABLE"))
        })?;
        crate::native_functions::forget_table(name);
        Ok(true)
    }
}
