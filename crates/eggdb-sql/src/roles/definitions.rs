use super::object_grants::{ObjectKind, ObjectPrivilege, holds as holds_object_grant};
use super::owners::{must_be_owner, owns_object};
use super::{Privilege, holds_table_privilege, permission_denied, role_closure};
use crate::ast::{
    AlterAction, AlterTable, AlterTypeAction, CommentTarget, ConstraintKind, ConstraintSpec,
    CreateTable, DropTrigger, ExtendedStatistics, MaterializedViewCommand, Name, ReindexTarget,
    Statement, SynonymCommand,
};
use crate::encoding::table_key;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::schemas::{base_name, is_qualified, qualified, schema_of};
use crate::settings::Settings;
use crate::store::KeyValueRead;
use std::collections::BTreeSet;

fn superusers_only(what: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied: only a superuser may {what}"),
    )
}

fn denied_schema(schema: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for schema {schema}"),
    )
}

/// Checks that `role` may create an object in `schema`: it, or a role it belongs to, owns the
/// schema or holds `CREATE` on it.
pub(super) fn check_creation(reader: &dyn KeyValueRead, role: &str, schema: &str) -> SqlResult<()> {
    let held = role_closure(reader, role)?;
    if schema == crate::temporary::SCHEMA
        || owns_object(reader, &held, ObjectKind::Schema, schema)?
        || holds_object_grant(
            reader,
            role,
            ObjectKind::Schema,
            schema,
            ObjectPrivilege::Create,
            false,
        )?
    {
        return Ok(());
    }
    Err(denied_schema(schema))
}

/// Checks that `role` holds `privilege` on `database`.
pub(crate) fn check_database(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    database: &str,
    privilege: ObjectPrivilege,
) -> SqlResult<()> {
    let Some(role) = checked_role else {
        return Ok(());
    };
    let held = role_closure(reader, role)?;
    if owns_object(reader, &held, ObjectKind::Database, database)?
        || holds_object_grant(
            reader,
            role,
            ObjectKind::Database,
            database,
            privilege,
            false,
        )?
    {
        return Ok(());
    }
    Err(match privilege {
        ObjectPrivilege::Temporary => SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to create temporary tables in database \"{database}\""),
        ),
        _ => SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied for database {database}"),
        ),
    })
}

struct Definer<'a> {
    reader: &'a dyn KeyValueRead,
    role: &'a str,
    database: &'a str,
    held: BTreeSet<String>,
}

impl Definer<'_> {
    fn creates(&self, name: &Name) -> SqlResult<()> {
        let internal = crate::schemas::creation_name(self.reader, name)?;
        if crate::temporary::is_temporary_name(&internal) {
            return self.creates_temporary();
        }
        check_creation(self.reader, self.role, schema_of(&internal))
    }

    fn creates_temporary(&self) -> SqlResult<()> {
        check_database(
            self.reader,
            Some(self.role),
            self.database,
            ObjectPrivilege::Temporary,
        )
    }

    fn relation(&self, name: &str) -> SqlResult<String> {
        if !is_qualified(name) && crate::temporary::active() {
            let temporary = crate::temporary::internal_name(name);
            if self.reader.get(&table_key(&temporary))?.is_some()
                || self
                    .reader
                    .get(&crate::encoding::sequence_key(&temporary))?
                    .is_some()
            {
                return Ok(temporary);
            }
        }
        crate::schemas::resolve_relation(self.reader, name)
    }

    fn owns(&self, kind: ObjectKind, internal: &str) -> SqlResult<bool> {
        owns_object(self.reader, &self.held, kind, internal)
    }

    fn exists(&self, internal: &str) -> SqlResult<bool> {
        Ok(self.reader.get(&table_key(internal))?.is_some()
            || self
                .reader
                .get(&crate::encoding::sequence_key(internal))?
                .is_some())
    }

    /// Passes a relation the role owns and one that does not exist, whose statement then says so.
    fn owns_relation(&self, name: &Name) -> SqlResult<()> {
        let internal = self.relation(&name.text)?;
        if crate::temporary::is_temporary_name(&internal)
            || crate::temp_tables::is_temp_table(&internal)
            || self.owns(ObjectKind::Relation, &internal)?
            || !self.exists(&internal)?
        {
            return Ok(());
        }
        if let Some(sequence) = crate::sequences::read(self.reader, &internal)?
            && let Some((table, _)) = sequence.owned_by
            && self.owns(ObjectKind::Relation, &table)?
        {
            return Ok(());
        }
        Err(must_be_owner(ObjectKind::Relation, &internal).at(name.position))
    }

    fn owns_dropped(&self, name: &Name) -> SqlResult<()> {
        let internal = self.relation(&name.text)?;
        if self.owns(ObjectKind::Schema, schema_of(&internal))? {
            return Ok(());
        }
        self.owns_relation(name)
    }

    fn owns_every(&self, names: &[Name]) -> SqlResult<()> {
        names.iter().try_for_each(|name| self.owns_relation(name))
    }

    fn owns_schema(&self, name: &Name) -> SqlResult<()> {
        if self.owns(ObjectKind::Schema, &name.text)?
            || !crate::schemas::schema_exists(self.reader, &name.text)?
        {
            return Ok(());
        }
        Err(must_be_owner(ObjectKind::Schema, &name.text).at(name.position))
    }

    fn owns_type(&self, name: &Name) -> SqlResult<()> {
        let registry = crate::user_types::every_type(self.reader)?;
        let Some(found) = registry.resolve_written(&name.text) else {
            return Ok(());
        };
        if self.owns(ObjectKind::Type, &found.name)? {
            return Ok(());
        }
        Err(must_be_owner(ObjectKind::Type, &found.name).at(name.position))
    }

    fn owns_routine(&self, name: &Name) -> SqlResult<()> {
        let Some(internal) = routine_on_path(self.reader, &name.text)? else {
            return Ok(());
        };
        if self.owns(ObjectKind::Routine, &internal)? {
            return Ok(());
        }
        Err(must_be_owner(ObjectKind::Routine, &internal).at(name.position))
    }

    fn replaces_routine(&self, name: &Name, replaces: bool) -> SqlResult<()> {
        let internal = crate::schemas::creation_name(self.reader, name)?;
        check_creation(self.reader, self.role, schema_of(&internal))?;
        if replaces && routine_exists(self.reader, &internal)? {
            return self.owns_routine(&Name {
                text: internal,
                position: name.position,
            });
        }
        Ok(())
    }

    fn owns_index(&self, name: &Name) -> SqlResult<()> {
        let schema = is_qualified(&name.text).then(|| schema_of(&name.text));
        let given = base_name(&name.text);
        for table in crate::indexes::every_table(self.reader)? {
            if schema.is_none_or(|schema| schema == schema_of(&table.name))
                && table.index_named(given).is_some()
                && !self.owns(ObjectKind::Relation, &table.name)?
            {
                return Err(must_be_owner(ObjectKind::Relation, &table.name).at(name.position));
            }
        }
        Ok(())
    }

    fn references(&self, constraint: &ConstraintSpec) -> SqlResult<()> {
        let ConstraintKind::ForeignKey(key) = &constraint.kind else {
            return Ok(());
        };
        let parent = self.relation(&key.parent.text)?;
        if !self.exists(&parent)? || crate::temporary::is_temporary_name(&parent) {
            return Ok(());
        }
        let columns: Vec<&str> = key
            .parent_columns
            .iter()
            .flatten()
            .map(|column| column.text.as_str())
            .collect();
        let reach = super::column_privilege_reach(
            self.reader,
            Some(self.role),
            &parent,
            Privilege::References,
        )?;
        let allowed = reach.is_some_and(|reach| match columns.is_empty() {
            true => reach == super::ColumnReach::Every,
            false => columns.iter().all(|column| reach.allows(column)),
        });
        match allowed {
            true => Ok(()),
            false => Err(permission_denied(&parent).at(key.parent.position)),
        }
    }

    fn creates_table(&self, create: &CreateTable) -> SqlResult<()> {
        match create.temporary {
            Some(_) => self.creates_temporary()?,
            None => self.creates(&create.name)?,
        }
        if let Some(partition) = &create.partition_of {
            self.owns_relation(&partition.parent)?;
        }
        self.owns_every(&create.inherits)?;
        let inline = create.columns.iter().flat_map(|column| &column.constraints);
        create
            .constraints
            .iter()
            .chain(inline)
            .try_for_each(|constraint| self.references(constraint))
    }

    fn alters_table(&self, alter: &AlterTable) -> SqlResult<()> {
        self.owns_relation(&alter.name)?;
        for action in &alter.actions {
            match action {
                AlterAction::SetSchema(schema) => {
                    check_creation(self.reader, self.role, &schema.text)?;
                }
                AlterAction::AddConstraint(constraint) => self.references(constraint)?,
                AlterAction::AddColumn { column, .. } => {
                    for constraint in &column.constraints {
                        self.references(constraint)?;
                    }
                }
                AlterAction::Inherit(parent) => self.owns_relation(parent)?,
                AlterAction::AttachPartition { partition, .. } => self.owns_relation(partition)?,
                AlterAction::ExchangePartition { table, .. } => self.owns_relation(table)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn drops_triggers(&self, drop: &DropTrigger) -> SqlResult<()> {
        if let Some(table) = &drop.table {
            return self.owns_relation(table);
        }
        for found in crate::triggers::every_trigger(self.reader)? {
            let dropped = drop.names.iter().find(|dropped| {
                found
                    .triggers
                    .iter()
                    .any(|known| known.name == dropped.name.text)
            });
            if let Some(dropped) = dropped
                && !self.owns(ObjectKind::Relation, &found.table)?
            {
                return Err(
                    must_be_owner(ObjectKind::Relation, &found.table).at(dropped.name.position)
                );
            }
        }
        Ok(())
    }

    fn check(&self, statement: &Statement) -> SqlResult<()> {
        match statement {
            Statement::CreateTable(create) => self.creates_table(create),
            Statement::CreateTableAs(create) if create.temporary => self.creates_temporary(),
            Statement::CreateTableAs(create) => self.creates(&create.name),
            Statement::CreateTableLike(create) => {
                match create.temporary {
                    true => self.creates_temporary()?,
                    false => self.creates(&create.name)?,
                }
                let source = self.relation(&create.source.text)?;
                match holds_table_privilege(
                    self.reader,
                    Some(self.role),
                    &source,
                    Privilege::Select,
                )? {
                    true => Ok(()),
                    false => Err(permission_denied(&source).at(create.source.position)),
                }
            }
            Statement::AlterTable(alter) => self.alters_table(alter),
            Statement::DropTable { names, .. }
            | Statement::DropView { names, .. }
            | Statement::DropSequence { names, .. }
            | Statement::MaterializedView(MaterializedViewCommand::Drop { names, .. }) => {
                names.iter().try_for_each(|name| self.owns_dropped(name))
            }
            Statement::CreateIndex(create) => self.owns_relation(&create.table),
            Statement::DropIndex(drop) => match &drop.table {
                Some(table) => self.owns_relation(table),
                None => drop.names.iter().try_for_each(|name| self.owns_index(name)),
            },
            Statement::Reindex(reindex) => match (&reindex.target, &reindex.name) {
                (ReindexTarget::Index, Some(name)) => self.owns_index(name),
                (ReindexTarget::Table, Some(name)) => self.owns_relation(name),
                (ReindexTarget::Schema, Some(name)) => self.owns_schema(name),
                _ => Err(superusers_only("reindex a whole database")),
            },
            Statement::CreateView(create) => {
                if create.temporary {
                    return self.creates_temporary();
                }
                self.creates(&create.name)?;
                let internal = crate::schemas::creation_name(self.reader, &create.name)?;
                match self.exists(&internal)? {
                    true => self.owns_relation(&create.name),
                    false => Ok(()),
                }
            }
            Statement::AlterView(alter) => self.owns_relation(&alter.name),
            Statement::MaterializedView(MaterializedViewCommand::Create { name, .. }) => {
                self.creates(name)
            }
            Statement::MaterializedView(MaterializedViewCommand::Alter(alter)) => {
                self.alters_table(alter)
            }
            Statement::MaterializedView(MaterializedViewCommand::Refresh { name, .. }) => {
                self.owns_relation(name)
            }
            Statement::CreateSequence(create) => {
                self.creates(&create.name)?;
                match &create.options.owned_by {
                    Some(Some((table, _))) => self.owns_relation(table),
                    _ => Ok(()),
                }
            }
            Statement::AlterSequence(alter) => {
                self.owns_relation(&alter.name)?;
                match &alter.options.owned_by {
                    Some(Some((table, _))) => self.owns_relation(table),
                    _ => Ok(()),
                }
            }
            Statement::CreateSchema { .. } => check_database(
                self.reader,
                Some(self.role),
                self.database,
                ObjectPrivilege::Create,
            ),
            Statement::DropSchema { names, .. } => {
                names.iter().try_for_each(|name| self.owns_schema(name))
            }
            Statement::RenameSchema { from, .. } => {
                self.owns_schema(from)?;
                check_database(
                    self.reader,
                    Some(self.role),
                    self.database,
                    ObjectPrivilege::Create,
                )
            }
            Statement::CreateType(create) => self.creates(&create.name),
            Statement::CreateDomain(create) => self.creates(&create.name),
            Statement::DropType { names, .. } => {
                names.iter().try_for_each(|name| self.owns_type(name))
            }
            Statement::AlterType(alter) => {
                self.owns_type(&alter.name)?;
                match &alter.action {
                    AlterTypeAction::SetSchema(schema) => {
                        check_creation(self.reader, self.role, &schema.text)
                    }
                    _ => Ok(()),
                }
            }
            Statement::AlterDomain(alter) => self.owns_type(&alter.name),
            Statement::Comment(comment) => match &comment.target {
                CommentTarget::Relation { name, .. } => self.owns_relation(name),
                CommentTarget::Column { table, .. } | CommentTarget::Constraint { table, .. } => {
                    self.owns_relation(table)
                }
                CommentTarget::Index(name) => self.owns_index(name),
                CommentTarget::Schema(name) => self.owns_schema(name),
                CommentTarget::Extension(_) => Err(superusers_only("comment on an extension")),
            },
            Statement::CreateTrigger(create) => {
                let table = self.relation(&create.table.text)?;
                match holds_table_privilege(
                    self.reader,
                    Some(self.role),
                    &table,
                    Privilege::Trigger,
                )? {
                    true => Ok(()),
                    false => Err(permission_denied(&table).at(create.table.position)),
                }
            }
            Statement::AlterTrigger(alter) => self.drops_triggers(&DropTrigger {
                names: vec![alter.name.clone()],
                table: None,
                if_exists: false,
            }),
            Statement::DropTrigger(drop) => self.drops_triggers(drop),
            Statement::EnableTrigger(enable) => self.owns_relation(&enable.table),
            Statement::CreateRoutine(create) => {
                self.replaces_routine(&create.name, create.replace || create.must_exist)
            }
            Statement::AlterRoutine(alter) => {
                self.owns_routine(&alter.target.name)?;
                match &alter.action {
                    crate::ast::AlterRoutineAction::SetSchema(schema) => {
                        check_creation(self.reader, self.role, &schema.text)
                    }
                    _ => Ok(()),
                }
            }
            Statement::DropRoutine(drop) => drop
                .targets
                .iter()
                .try_for_each(|target| self.owns_routine(&target.name)),
            Statement::CreatePackage(create) => {
                self.replaces_routine(&create.package.name, create.replace || create.package.body)
            }
            Statement::AlterPackage(alter) => self.owns_routine(&alter.name),
            Statement::DropPackage(drop) => self.owns_routine(&drop.name),
            Statement::Analyze(names) if !names.is_empty() => self.owns_every(names),
            Statement::ExtendedStatistics(ExtendedStatistics::Create { table, .. }) => {
                self.owns_relation(table)
            }
            Statement::Synonym(
                SynonymCommand::Create {
                    name,
                    public: false,
                    ..
                }
                | SynonymCommand::Drop {
                    name,
                    public: false,
                    ..
                },
            ) => check_creation(self.reader, self.role, schema_of(&name.text)),
            _ => Err(superusers_only("run this statement")),
        }
    }
}

/// Whether a routine or an Oracle package is stored as `internal`.
pub(super) fn routine_exists(reader: &dyn KeyValueRead, internal: &str) -> SqlResult<bool> {
    Ok(crate::routines::has_routines(reader, internal)?
        || reader
            .get(&crate::encoding::package_key(internal))?
            .is_some())
}

/// The routine or package `written` names along the search path, when there is one.
pub(super) fn routine_on_path(
    reader: &dyn KeyValueRead,
    written: &str,
) -> SqlResult<Option<String>> {
    let plain = crate::schemas::normalized(written);
    if is_qualified(plain) || plain.len() != written.len() {
        return Ok(routine_exists(reader, plain)?.then(|| plain.to_owned()));
    }
    for schema in crate::schemas::relation_path(reader)? {
        let internal = qualified(&schema, written);
        if routine_exists(reader, &internal)? {
            return Ok(Some(internal));
        }
    }
    Ok(None)
}

/// Whether `statement` creates, changes or drops an object, which only a superuser, the object's
/// owner, or a role allowed to create objects where it goes may do.
pub(crate) fn defines_objects(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::CreateTable(_)
            | Statement::CreateTableAs(_)
            | Statement::CreateTableLike(_)
            | Statement::CreateVirtualTable { .. }
            | Statement::AlterTable(_)
            | Statement::CreateIndex(_)
            | Statement::Reindex(_)
            | Statement::CreateView(_)
            | Statement::AlterView(_)
            | Statement::MaterializedView(_)
            | Statement::CreateSequence(_)
            | Statement::AlterSequence(_)
            | Statement::CreateSchema { .. }
            | Statement::RenameSchema { .. }
            | Statement::CreateType(_)
            | Statement::CreateDomain(_)
            | Statement::AlterType(_)
            | Statement::AlterDomain(_)
            | Statement::DropTable { .. }
            | Statement::DropIndex(_)
            | Statement::DropView { .. }
            | Statement::DropSequence { .. }
            | Statement::DropSchema { .. }
            | Statement::DropType { .. }
            | Statement::Comment(_)
            | Statement::CreateTrigger(_)
            | Statement::AlterTrigger(_)
            | Statement::DropTrigger(_)
            | Statement::EnableTrigger(_)
            | Statement::CreateRoutine(_)
            | Statement::AlterRoutine(_)
            | Statement::DropRoutine(_)
            | Statement::CreatePackage(_)
            | Statement::AlterPackage(_)
            | Statement::DropPackage(_)
            | Statement::EventTrigger(_)
            | Statement::OracleSystemTrigger(_)
            | Statement::Analyze(_)
            | Statement::ExtendedStatistics(_)
            | Statement::Synonym(_)
            | Statement::OracleContext(_)
            | Statement::TextSearch(_)
            | Statement::PgObject(_)
            | Statement::Publication(_)
            | Statement::ForeignData(_)
            | Statement::InstallExtension { .. }
            | Statement::Attach { .. }
            | Statement::VacuumInto(_)
            | Statement::Encryption(_)
    )
}

/// Refuses a statement that defines objects to a role that may not run it.
pub(crate) fn check_statement(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    statement: &Statement,
) -> SqlResult<()> {
    let Some(role) = settings.checked_role.as_deref() else {
        return Ok(());
    };
    if !defines_objects(statement) {
        return Ok(());
    }
    Definer {
        reader,
        role,
        database: &settings.database,
        held: role_closure(reader, role)?,
    }
    .check(statement)
}
