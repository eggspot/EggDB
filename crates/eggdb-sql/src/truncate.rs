use crate::ast::{Name, TableReference, Truncate};
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, TableCache};
use crate::roles::Privilege;
use crate::session::QueryResult;
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::triggers::{Firing, TriggerEvent};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Default)]
struct Emptied {
    tables: Vec<Arc<TableDefinition>>,
    names: HashSet<String>,
}

impl Emptied {
    fn holds(&self, table: &str) -> bool {
        self.names.contains(table)
    }

    fn add(&mut self, table: Arc<TableDefinition>) {
        if self.names.insert(table.name.clone()) {
            self.tables.push(table);
        }
    }

    fn add_with_members(
        &mut self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        reference: &TableReference,
    ) -> SqlResult<()> {
        let table = tables.require_target(reader, &reference.name, "truncate")?;
        let partitions = crate::partitions::catalog(reader, tables)?;
        let is_partitioned = partitions.key_of(&table.name).is_some();
        if is_partitioned && reference.only {
            return Err(SqlError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "cannot truncate only a partitioned table",
            )
            .with_hint(
                "Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly.",
            )
            .at(reference.name.position));
        }
        let below = if is_partitioned {
            partitions.descendants_of(&table.name)
        } else if reference.only {
            Vec::new()
        } else {
            crate::inheritance::members_below(reader, tables, &table.name)?
        };
        self.add(table);
        for member in below {
            let name = Name {
                text: member,
                position: reference.name.position,
            };
            self.add(tables.require_target(reader, &name, "truncate")?);
        }
        Ok(())
    }
}

fn referencing_outside(
    reader: &dyn KeyValueRead,
    emptied: &Emptied,
    table: &str,
) -> SqlResult<Vec<(String, String)>> {
    let mut found = Vec::new();
    for referenced in crate::constraints::names_referenced_as(reader, table)? {
        for child in crate::constraints::referencing_tables(reader, &referenced)? {
            if !emptied.holds(&child) {
                found.push((child, referenced.clone()));
            }
        }
    }
    Ok(found)
}

fn reach_referencing_tables(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    emptied: &mut Emptied,
    mut result: QueryResult,
) -> SqlResult<QueryResult> {
    let role = crate::constraints::checked_role();
    let mut at = 0;
    while let Some(table) = emptied.tables.get(at).cloned() {
        at += 1;
        for (child, _) in referencing_outside(reader, emptied, &table.name)? {
            if emptied.holds(&child) {
                continue;
            }
            if !crate::roles::holds_table_privilege(
                reader,
                role.as_deref(),
                &child,
                Privilege::Truncate,
            )? {
                return Err(crate::roles::permission_denied(&child));
            }
            result = result.with_notice(format!(
                "NOTICE:  truncate cascades to table \"{}\"",
                crate::schemas::base_name(&child)
            ));
            let reference = TableReference::named(
                Name {
                    text: child,
                    position: 0,
                },
                None,
            );
            emptied.add_with_members(reader, tables, &reference)?;
        }
    }
    Ok(result)
}

fn refuse_referenced(reader: &dyn KeyValueRead, emptied: &Emptied) -> SqlResult<()> {
    if !crate::constraints::foreign_keys_enforced()
        && crate::constraints::current_dialect() == crate::dialect::Dialect::MySql
    {
        return Ok(());
    }
    for table in &emptied.tables {
        if let Some((child, referenced)) =
            referencing_outside(reader, emptied, &table.name)?.first()
        {
            let child = crate::schemas::base_name(child);
            return Err(SqlError::not_supported(
                "cannot truncate a table referenced in a foreign key constraint",
            )
            .with_detail(format!(
                "Table \"{child}\" references \"{}\".",
                crate::schemas::base_name(referenced)
            ))
            .with_hint(format!(
                "Truncate table \"{child}\" at the same time, or use TRUNCATE ... CASCADE."
            )));
        }
    }
    Ok(())
}

fn identities_to_keep(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    emptied: &Emptied,
    restart: bool,
) -> SqlResult<Vec<(u32, i64)>> {
    let partitions = crate::partitions::catalog(reader, tables)?;
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    for table in &emptied.tables {
        let mut at = Arc::clone(table);
        loop {
            if seen.insert(at.name.clone())
                && !(restart && emptied.holds(&at.name))
                && let Some(furthest) =
                    crate::partition_dml::furthest_identity(reader, &partitions, &at)?
            {
                kept.push((at.id, furthest));
            }
            let Some((parent, _)) = partitions.parent_of(&at.name) else {
                break;
            };
            let Some(parent) = tables.table(reader, parent)? else {
                break;
            };
            at = parent;
        }
    }
    Ok(kept)
}

/// Runs `TRUNCATE`: empties the named tables, their partitions and the tables that inherit from
/// them, and with `CASCADE` every table whose foreign keys refer to one of them.
pub(crate) fn truncate(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    truncate: &Truncate,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let mut result = QueryResult::command("TRUNCATE TABLE");
    let mut emptied = Emptied::default();
    for reference in &truncate.tables {
        let name = &reference.name.text;
        if crate::foreign_writes::truncate(&*writer, name, truncate.restart_identity, truncate.cascade)
            .map_err(|error| error.at_if_unplaced(reference.name.position))?
        {
            continue;
        }
        emptied.add_with_members(&*writer, tables, reference)?;
    }
    if truncate.cascade && dialect == Dialect::PostgreSql {
        result = reach_referencing_tables(&*writer, tables, &mut emptied, result)?;
    } else {
        refuse_referenced(&*writer, &emptied)?;
    }
    let mut firings = Vec::new();
    for table in &emptied.tables {
        firings.extend(Firing::for_table(
            &mut *writer,
            tables,
            table,
            TriggerEvent::Truncate,
            &[],
        )?);
    }
    let kept = identities_to_keep(&*writer, tables, &emptied, truncate.restart_identity)?;
    for table in &emptied.tables {
        execute::erase_every_row(writer, table)?;
        crate::cdc::mark_truncated(writer, table.id)?;
        if truncate.restart_identity {
            crate::sequences::forget_identity_mark(writer, table.id)?;
            crate::sequences::restart_owned_by(writer, &table.name)?;
        }
    }
    for (table_id, furthest) in kept {
        crate::sequences::keep_identity(writer, table_id, furthest)?;
    }
    for firing in firings {
        firing.finish();
    }
    Ok(result)
}
