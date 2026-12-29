use super::{
    apply as apply_to_one, column_change, constraint_changes, current, save, set_not_null,
};
use crate::ast::{
    AlterAction, ColumnDefinition, ConstraintChange, ConstraintKind, ConstraintSpec, CreateIndex,
    Expr, IndexSpec, Name,
};
use crate::constraints;
use crate::dialect::Dialect;
use crate::encoding::{CommentKind, ForeignKey, TableDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::index_expressions::Deferral;
use crate::inheritance::{self, InheritanceCatalog};
use crate::partitions::{self, PRIMARY_KEY_LINK, PartitionCatalog};
use crate::store::{KeyValueRead, KeyValueWrite};
use std::collections::HashSet;
use std::sync::Arc;

const NO_ONLY: &str = "Do not specify the ONLY keyword.";

struct Family {
    partitions: Arc<PartitionCatalog>,
    inheritance: Arc<InheritanceCatalog>,
}

impl Family {
    fn of(reader: &dyn KeyValueRead, tables: &mut TableCache) -> SqlResult<Self> {
        Ok(Self {
            partitions: partitions::catalog(reader, tables)?,
            inheritance: inheritance::catalog(reader, tables)?,
        })
    }

    fn is_empty(&self) -> bool {
        self.partitions.is_empty() && self.inheritance.is_empty()
    }

    fn partitions_of(&self, table: &str) -> Vec<String> {
        self.partitions
            .children_of(table)
            .into_iter()
            .map(|(child, _)| child.to_owned())
            .collect()
    }

    fn children(&self, table: &str) -> Vec<String> {
        let mut children = self.partitions_of(table);
        children.extend(
            self.inheritance
                .children_of(table)
                .into_iter()
                .map(str::to_owned),
        );
        children
    }

    fn below(&self, table: &str) -> Vec<String> {
        let mut found = self.partitions.descendants_of(table);
        found.extend(self.inheritance.descendants_of(table));
        found
    }

    fn parents(&self, table: &str) -> Vec<String> {
        self.partitions
            .parent_of(table)
            .map(|(parent, _)| parent.to_owned())
            .into_iter()
            .chain(self.inheritance.parents_of(table).iter().cloned())
            .collect()
    }

    fn is_partitioned(&self, table: &str) -> bool {
        self.partitions.key_of(table).is_some()
    }

    fn is_partition(&self, table: &str) -> bool {
        self.partitions.parent_of(table).is_some()
    }
}

fn invalid(message: impl Into<String>, position: usize) -> SqlError {
    SqlError::new(SqlState::INVALID_TABLE_DEFINITION, message.into()).at(position)
}

fn wrong_kind(message: impl Into<String>, position: usize) -> SqlError {
    SqlError::new(SqlState::WRONG_OBJECT_TYPE, message.into()).at(position)
}

fn shown(table: &str) -> &str {
    crate::schemas::base_name(table)
}

fn inherited_constraint(table: &str, constraint: &str, position: usize) -> SqlError {
    invalid(
        format!(
            "cannot drop inherited constraint \"{constraint}\" of relation \"{}\"",
            shown(table)
        ),
        position,
    )
}

fn constraint_of_partitions(position: usize) -> SqlError {
    invalid(
        "cannot remove constraint from only the partitioned table when partitions exist",
        position,
    )
    .with_hint(NO_ONLY)
}

fn unplaced(text: &str) -> Name {
    Name {
        text: text.to_owned(),
        position: 0,
    }
}

fn changes_inheritance(action: &AlterAction) -> bool {
    match action {
        AlterAction::AddConstraint(spec) => spec.no_inherit,
        AlterAction::AddColumn { column, .. } => {
            column.constraints.iter().any(|spec| spec.no_inherit)
        }
        _ => false,
    }
}

/// Runs one action of an `ALTER TABLE` on `name` and, unless the statement says `ONLY`, on the
/// partitions and child tables that take part in it. Returns the notices to send.
pub(super) fn apply(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &mut String,
    action: &AlterAction,
    only: bool,
    dialect: Dialect,
) -> SqlResult<Vec<String>> {
    let family = Family::of(&*writer, tables)?;
    let mut read = Vec::new();
    if dialect == Dialect::PostgreSql && column_change(action, name).is_some() {
        let mut reached = vec![name.clone()];
        reached.extend(family.below(name));
        for table in reached {
            let views = crate::materialized_views::readers_of(&*writer, tables, &table)?;
            read.push((table, views));
        }
    }
    let reaches_others = !family.is_empty() || changes_inheritance(action);
    let mut reach = Reach {
        writer: &mut *writer,
        tables: &mut *tables,
        family,
        dialect,
        notices: Vec::new(),
    };
    if !reaches_others || !reach.run(name, action, only)? {
        let notice = change(reach.writer, reach.tables, name, action, dialect)?;
        reach.notices.extend(notice);
    }
    let notices = reach.notices;
    for (table, views) in read {
        let Some(change) = column_change(action, &table) else {
            continue;
        };
        crate::views::check_dependents(writer, tables, &table, &change, None)?;
        crate::views::check_materialized_readers(&*writer, tables, &views, &change)?;
    }
    Ok(notices)
}

fn change(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &mut String,
    action: &AlterAction,
    dialect: Dialect,
) -> SqlResult<Option<String>> {
    let notice = apply_to_one(writer, tables, name, action, dialect)?;
    if let AlterAction::DropColumn { name: column, .. } = action {
        crate::comments::forget_part(writer, name, CommentKind::Column, &column.text)?;
        crate::roles::forget_column(writer, name, &column.text)?;
        crate::masking::forget_column(writer, name, &column.text)?;
        inheritance::forget_column(writer, name, &column.text)?;
    }
    Ok(notice)
}

fn without_constraints(
    column: &ColumnDefinition,
    keeps_key: bool,
) -> (ColumnDefinition, Vec<ConstraintSpec>) {
    let mut plain = column.clone();
    let mut specs = Vec::new();
    let mut add = |kind, name, nulls_not_distinct| {
        specs.push(ConstraintSpec {
            name,
            kind,
            position: column.name.position,
            column: Some(column.name.clone()),
            using_index: None,
            not_valid: false,
            no_inherit: false,
            not_enforced: false,
            without_overlaps: false,
            nulls_not_distinct,
            included: Vec::new(),
            deferral: Deferral::default(),
        });
    };
    if let Some(name) = plain.unique.take() {
        add(
            ConstraintKind::Unique(vec![column.name.clone()]),
            name,
            column.unique_nulls_not_distinct,
        );
    }
    if plain.primary_key && !keeps_key {
        plain.primary_key = false;
        add(
            ConstraintKind::PrimaryKey(vec![column.name.clone()]),
            None,
            false,
        );
    }
    let (own, others): (Vec<ConstraintSpec>, Vec<ConstraintSpec>) =
        std::mem::take(&mut plain.constraints)
            .into_iter()
            .partition(|spec| crate::not_null_constraints::column_of(spec).is_some());
    plain.constraints = own;
    specs.extend(others);
    (plain, specs)
}

struct Reach<'a> {
    writer: &'a mut dyn KeyValueWrite,
    tables: &'a mut TableCache,
    family: Family,
    dialect: Dialect,
    notices: Vec<String>,
}

impl Reach<'_> {
    fn run(&mut self, name: &str, action: &AlterAction, only: bool) -> SqlResult<bool> {
        match action {
            AlterAction::AddColumn {
                column,
                if_not_exists,
                ..
            } => self.add_column(name, action, column, *if_not_exists, only)?,
            AlterAction::DropColumn {
                name: column,
                cascade,
                ..
            } => self.drop_column(name, action, column, *cascade, only)?,
            AlterAction::RenameColumn { from, .. } => {
                self.rename_column(name, action, from, only)?;
            }
            AlterAction::SetType { column, .. } => self.change_type(name, action, column, only)?,
            AlterAction::Redefine { old_name, column } => {
                self.redefine(name, old_name, column)?;
            }
            AlterAction::SetDefault { column, .. }
            | AlterAction::AddDefault { column, .. }
            | AlterAction::SetExpression { column, .. }
            | AlterAction::MoveColumn { column, .. } => {
                self.change_everywhere(name, action, column, only)?;
            }
            AlterAction::SetNotNull { column, not_null } => {
                self.set_not_null(name, column, *not_null, only)?;
            }
            AlterAction::DropExpression { column, .. } => {
                self.drop_expression(name, action, column, only)?;
            }
            AlterAction::AddIdentity { column, .. } => {
                self.refuse_partial_identity(name, column, only, "add identity to a")?;
                self.pass_on_not_null(name, column, true, false)?;
                self.change(name, action)?;
            }
            AlterAction::AlterIdentity { column, .. } => {
                self.refuse_partial_identity(name, column, only, "change identity")?;
                self.change(name, action)?;
            }
            AlterAction::DropIdentity { column, .. } => {
                self.refuse_partial_identity(name, column, only, "drop identity from a")?;
                self.change(name, action)?;
            }
            AlterAction::AddConstraint(spec) => self.add_constraint(name, spec, only)?,
            AlterAction::DropConstraint {
                name: constraint,
                cascade,
                ..
            } => self.drop_constraint(name, action, constraint, *cascade, only)?,
            AlterAction::DropPrimaryKey(_) => self.drop_primary_key(name, action, false, only)?,
            AlterAction::RenameConstraint { from, .. } => {
                self.rename_constraint(name, action, from, only)?;
            }
            AlterAction::AlterConstraint {
                name: constraint,
                change,
            } => match constraint {
                Some(constraint) => self.alter_constraint(name, constraint, *change, only)?,
                None => {
                    for constraint in
                        constraint_changes::checks_and_foreign_keys(&self.table(name)?)
                    {
                        self.alter_constraint(name, &constraint, *change, only)?;
                    }
                }
            },
            AlterAction::ValidateConstraint(constraint) => {
                self.validate_constraint(name, action, constraint, only)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn table(&mut self, name: &str) -> SqlResult<TableDefinition> {
        current(self.writer, self.tables, name)
    }

    fn change(&mut self, table: &str, action: &AlterAction) -> SqlResult<()> {
        let mut name = table.to_owned();
        let notice = change(self.writer, self.tables, &mut name, action, self.dialect)?;
        self.notices.extend(notice);
        Ok(())
    }

    fn has_column(&mut self, table: &str, column: &str) -> SqlResult<bool> {
        Ok(self.table(table)?.column_index(column).is_some())
    }

    fn holding(&mut self, name: &str, column: &str) -> SqlResult<Vec<String>> {
        let mut found = Vec::new();
        for table in self.family.below(name) {
            if self.has_column(&table, column)? {
                found.push(table);
            }
        }
        Ok(found)
    }

    fn inherits_column(&mut self, table: &str, column: &str) -> SqlResult<bool> {
        self.inherits_column_outside(table, column, &[])
    }

    fn inherits_column_outside(
        &mut self,
        table: &str,
        column: &str,
        inside: &[String],
    ) -> SqlResult<bool> {
        for parent in self.family.parents(table) {
            if !inside.contains(&parent) && self.has_column(&parent, column)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn refuse_partial_identity(
        &self,
        name: &str,
        column: &Name,
        only: bool,
        refusal: &str,
    ) -> SqlResult<()> {
        if self.family.is_partition(name) {
            return Err(invalid(
                format!("cannot {refusal} column of a partition"),
                column.position,
            ));
        }
        if only && self.family.is_partitioned(name) && !self.family.children(name).is_empty() {
            return Err(invalid(
                format!("cannot {refusal} column of only the partitioned table"),
                column.position,
            )
            .with_hint(NO_ONLY));
        }
        Ok(())
    }

    fn add_column(
        &mut self,
        name: &str,
        action: &AlterAction,
        column: &ColumnDefinition,
        if_not_exists: bool,
        only: bool,
    ) -> SqlResult<()> {
        let position = column.name.position;
        if self.family.is_partition(name) {
            return Err(wrong_kind("cannot add column to a partition", position));
        }
        if self.has_column(name, &column.name.text)? {
            return self.change(name, action);
        }
        let children = self.family.children(name);
        if children.is_empty() && !changes_inheritance(action) {
            return self.change(name, action);
        }
        if only && !children.is_empty() {
            return Err(invalid(
                "column must be added to child tables too",
                position,
            ));
        }
        let (plain, specs) = without_constraints(column, false);
        self.change(
            name,
            &AlterAction::AddColumn {
                column: plain,
                if_not_exists,
                sqlite_text: None,
            },
        )?;
        let mut added = HashSet::new();
        for child in &children {
            self.add_inherited_column(name, child, &column.name, &mut added)?;
        }
        for spec in &specs {
            self.add_constraint(name, spec, false)?;
        }
        Ok(())
    }

    fn add_inherited_column(
        &mut self,
        parent: &str,
        child: &str,
        column: &Name,
        added: &mut HashSet<String>,
    ) -> SqlResult<()> {
        let owner = self.table(parent)?;
        let Some(index) = owner.column_index(&column.text) else {
            return Err(crate::encoding::corrupt("inherited column"));
        };
        let target = self.table(child)?;
        if let Some(found) = target.column_index(&column.text) {
            if target.columns[found].sql_type != owner.columns[index].sql_type {
                return Err(SqlError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!(
                        "child table \"{}\" has different type for column \"{}\"",
                        shown(child),
                        column.text
                    ),
                )
                .at(column.position));
            }
            if owner.passes_on_not_null(index) {
                let given = owner.next_not_null_name(index);
                constraint_changes::take_inherited_not_null(
                    self.writer,
                    self.tables,
                    child,
                    column,
                    &given,
                    true,
                    self.dialect,
                )?;
            }
            if !added.contains(child) {
                self.notices.push(format!(
                    "NOTICE:  merging definition of column \"{}\" for child \"{}\"",
                    column.text,
                    shown(child)
                ));
                let mut record = inheritance::stored(self.writer, child)?;
                record.mark_column_local(&column.text);
                inheritance::save(self.writer, child, &record)?;
            }
            return Ok(());
        }
        let definition = inheritance::inherited_column(&owner, index, column.position)?;
        self.change(
            child,
            &AlterAction::AddColumn {
                column: definition,
                if_not_exists: false,
                sqlite_text: None,
            },
        )?;
        added.insert(child.to_owned());
        for grandchild in self.family.children(child) {
            self.add_inherited_column(child, &grandchild, column, added)?;
        }
        Ok(())
    }

    fn drop_column(
        &mut self,
        name: &str,
        action: &AlterAction,
        column: &Name,
        cascade: bool,
        only: bool,
    ) -> SqlResult<()> {
        if !self.has_column(name, &column.text)? {
            return self.change(name, action);
        }
        if self.inherits_column(name, &column.text)? {
            return Err(invalid(
                format!("cannot drop inherited column \"{}\"", column.text),
                column.position,
            ));
        }
        let children = self.family.children(name);
        if only && self.family.is_partitioned(name) && !children.is_empty() {
            return Err(invalid(
                "cannot drop column from only the partitioned table when partitions exist",
                column.position,
            )
            .with_hint(NO_ONLY));
        }
        self.change(name, action)?;
        if only {
            return Ok(());
        }
        for child in &children {
            self.drop_inherited_column(child, column, cascade)?;
        }
        Ok(())
    }

    fn drop_inherited_column(
        &mut self,
        table: &str,
        column: &Name,
        cascade: bool,
    ) -> SqlResult<()> {
        if !self.has_column(table, &column.text)?
            || self.inherits_column(table, &column.text)?
            || inheritance::stored(self.writer, table)?
                .local_columns
                .contains(&column.text)
        {
            return Ok(());
        }
        self.change(
            table,
            &AlterAction::DropColumn {
                name: column.clone(),
                if_exists: false,
                cascade,
            },
        )?;
        for child in self.family.children(table) {
            self.drop_inherited_column(&child, column, cascade)?;
        }
        Ok(())
    }

    fn refuse_split(
        &mut self,
        name: &str,
        column: &Name,
        holding: &[String],
        refusal: &str,
    ) -> SqlResult<()> {
        let mut inside = holding.to_vec();
        inside.push(name.to_owned());
        for table in std::iter::once(name).chain(holding.iter().map(String::as_str)) {
            if self.inherits_column_outside(table, &column.text, &inside)? {
                return Err(invalid(
                    format!("cannot {refusal} inherited column \"{}\"", column.text),
                    column.position,
                ));
            }
        }
        Ok(())
    }

    fn rename_column(
        &mut self,
        name: &str,
        action: &AlterAction,
        from: &Name,
        only: bool,
    ) -> SqlResult<()> {
        if !self.has_column(name, &from.text)? {
            return self.change(name, action);
        }
        let holding = self.holding(name, &from.text)?;
        self.refuse_split(name, from, &holding, "rename")?;
        if only && !holding.is_empty() {
            return Err(invalid(
                format!(
                    "inherited column \"{}\" must be renamed in child tables too",
                    from.text
                ),
                from.position,
            ));
        }
        self.change(name, action)?;
        for table in &holding {
            self.change(table, action)?;
        }
        Ok(())
    }

    fn change_type(
        &mut self,
        name: &str,
        action: &AlterAction,
        column: &Name,
        only: bool,
    ) -> SqlResult<()> {
        if !self.has_column(name, &column.text)? {
            return self.change(name, action);
        }
        let holding = self.holding(name, &column.text)?;
        self.refuse_split(name, column, &holding, "alter")?;
        if only && !holding.is_empty() {
            return Err(invalid(
                format!(
                    "type of inherited column \"{}\" must be changed in child tables too",
                    column.text
                ),
                column.position,
            ));
        }
        let keyed = self.keyed_by(name, &holding, &column.text)?;
        if let Some(table) = keyed.first()
            && self.dialect == Dialect::PostgreSql
        {
            return Err(invalid(
                format!(
                    "cannot alter column \"{}\" because it is part of the partition key of relation \"{}\"",
                    column.text,
                    shown(table)
                ),
                column.position,
            ));
        }
        self.change(name, action)?;
        for table in &holding {
            self.change(table, action)?;
        }
        self.check_placement(&keyed, column.position)
    }

    fn keyed_by(&mut self, name: &str, holding: &[String], column: &str) -> SqlResult<Vec<String>> {
        let mut keyed = Vec::new();
        for table in std::iter::once(name).chain(holding.iter().map(String::as_str)) {
            let Some(key) = self.family.partitions.key_of(table).cloned() else {
                continue;
            };
            let definition = self.table(table)?;
            if partitions::key_reads_column(&definition, &key, column)? {
                keyed.push(table.to_owned());
            }
        }
        Ok(keyed)
    }

    fn check_placement(&mut self, keyed: &[String], position: usize) -> SqlResult<()> {
        for table in keyed {
            for below in self.family.partitions.descendants_of(table) {
                if self.family.is_partitioned(&below) {
                    continue;
                }
                let definition = self.table(&below)?;
                crate::partition_ddl::check_existing_rows(
                    self.writer,
                    self.tables,
                    &definition,
                    position,
                )?;
            }
        }
        Ok(())
    }

    fn redefine(
        &mut self,
        name: &str,
        old_name: &Name,
        column: &ColumnDefinition,
    ) -> SqlResult<()> {
        let action = |column: ColumnDefinition| AlterAction::Redefine {
            old_name: old_name.clone(),
            column,
        };
        let table = self.table(name)?;
        let holding = self.holding(name, &old_name.text)?;
        let Some(index) = table
            .column_index(&old_name.text)
            .filter(|_| !holding.is_empty())
        else {
            return self.change(name, &action(column.clone()));
        };
        let keyed = self.keyed_by(name, &holding, &old_name.text)?;
        let (plain, specs) = without_constraints(column, table.primary_key.contains(&index));
        self.change(name, &action(plain.clone()))?;
        for member in &holding {
            let mut column = plain.clone();
            column.auto_increment = false;
            self.change(member, &action(column))?;
        }
        for spec in &specs {
            self.add_constraint(name, spec, false)?;
        }
        self.check_placement(&keyed, old_name.position)
    }

    fn change_everywhere(
        &mut self,
        name: &str,
        action: &AlterAction,
        column: &Name,
        only: bool,
    ) -> SqlResult<()> {
        self.change(name, action)?;
        if only {
            return Ok(());
        }
        for table in self.holding(name, &column.text)? {
            self.change(&table, action)?;
        }
        Ok(())
    }

    fn drop_expression(
        &mut self,
        name: &str,
        action: &AlterAction,
        column: &Name,
        only: bool,
    ) -> SqlResult<()> {
        if self.inherits_column(name, &column.text)? {
            return Err(invalid(
                "cannot drop generation expression from inherited column",
                column.position,
            ));
        }
        let holding = self.holding(name, &column.text)?;
        if only && !holding.is_empty() {
            return Err(invalid(
                "ALTER TABLE / DROP EXPRESSION must be applied to child tables too",
                column.position,
            ));
        }
        self.change(name, action)?;
        for table in &holding {
            let definition = self.table(table)?;
            let generated = definition
                .column_index(&column.text)
                .is_some_and(|index| definition.is_generated_column(index));
            if generated {
                self.change(table, action)?;
            }
        }
        Ok(())
    }

    fn mark_not_null(&mut self, table: &str, column: &Name) -> SqlResult<()> {
        set_not_null(self.writer, self.tables, table, column, true, self.dialect)
    }

    /// Gives the tables below `name` the `NOT NULL` constraint `column` has there, or is about to
    /// get, under the same name where that is free.
    fn pass_on_not_null(
        &mut self,
        name: &str,
        column: &Name,
        validated: bool,
        for_primary_key: bool,
    ) -> SqlResult<()> {
        let table = self.table(name)?;
        let Some(at) = table.column_index(&column.text) else {
            return Ok(());
        };
        let given = table.next_not_null_name(at);
        for member in self.holding(name, &column.text)? {
            if for_primary_key {
                let definition = self.table(&member)?;
                if let Some(at) = definition.column_index(&column.text) {
                    crate::not_null_constraints::refuse_in_primary_key(&definition, at)?;
                }
            }
            constraint_changes::take_inherited_not_null(
                self.writer,
                self.tables,
                &member,
                column,
                &given,
                validated,
                self.dialect,
            )?;
        }
        Ok(())
    }

    fn add_not_null(
        &mut self,
        name: &str,
        spec: &ConstraintSpec,
        column: &Name,
        only: bool,
    ) -> SqlResult<()> {
        if spec.no_inherit && self.family.is_partitioned(name) {
            return Err(inheritance::not_null_of_partitions(spec.position));
        }
        let holding = if spec.no_inherit {
            Vec::new()
        } else {
            self.holding(name, &column.text)?
        };
        if only && !holding.is_empty() {
            return Err(invalid(
                "constraint must be added to child tables too",
                spec.position,
            )
            .with_hint(NO_ONLY));
        }
        self.change(name, &AlterAction::AddConstraint(spec.clone()))?;
        if holding.is_empty() {
            return Ok(());
        }
        self.pass_on_not_null(name, column, !spec.not_valid, false)
    }

    /// The `NOT NULL` constraint called `constraint` that `name` has, by its column.
    fn not_null_column(&mut self, name: &str, constraint: &Name) -> SqlResult<Option<Name>> {
        let table = self.table(name)?;
        Ok(table
            .not_null_column_of(&constraint.text, self.dialect)
            .and_then(|at| table.columns.get(at))
            .map(|column| Name {
                text: column.name.clone(),
                position: constraint.position,
            }))
    }

    fn set_not_null(
        &mut self,
        name: &str,
        column: &Name,
        not_null: bool,
        only: bool,
    ) -> SqlResult<()> {
        let action = AlterAction::SetNotNull {
            column: column.clone(),
            not_null,
        };
        if !self.has_column(name, &column.text)? {
            return self.change(name, &action);
        }
        let holding = self.holding(name, &column.text)?;
        if not_null {
            if only && !holding.is_empty() {
                return Err(invalid(
                    "constraint must be added to child tables too",
                    column.position,
                )
                .with_hint(NO_ONLY));
            }
            let table = self.table(name)?;
            if let Some(at) = table.column_index(&column.text)
                && table.not_null_name(at).is_some()
                && !table.passes_on_not_null(at)
                && !holding.is_empty()
            {
                return Err(
                    constraint_changes::cannot_change_inheritance(&table, at).at(column.position)
                );
            }
            self.change(name, &action)?;
            return self.pass_on_not_null(name, column, true, false);
        }
        if self.not_null_from_parents(name, &column.text)? {
            return Err(invalid(
                format!(
                    "column \"{}\" is marked NOT NULL in parent table",
                    column.text
                ),
                column.position,
            ));
        }
        if only && self.family.is_partitioned(name) && !holding.is_empty() {
            return Err(constraint_of_partitions(column.position));
        }
        let table = self.table(name)?;
        let passed_on = table
            .column_index(&column.text)
            .is_some_and(|at| table.passes_on_not_null(at));
        self.change(name, &action)?;
        if only || !passed_on {
            return Ok(());
        }
        for table in &holding {
            let definition = self.table(table)?;
            let in_key = definition.column_index(&column.text).is_some_and(|index| {
                definition.primary_key.contains(&index)
                    || definition
                        .primary_index()
                        .is_some_and(|key| key.columns.contains(&index))
            });
            if !in_key && !self.not_null_from_parents(table, &column.text)? {
                self.change(table, &action)?;
            }
        }
        Ok(())
    }

    fn not_null_from_parents(&mut self, table: &str, column: &str) -> SqlResult<bool> {
        for parent in self.family.parents(table) {
            let definition = self.table(&parent)?;
            if definition
                .column_index(column)
                .is_some_and(|index| definition.passes_on_not_null(index))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn add_constraint(&mut self, name: &str, spec: &ConstraintSpec, only: bool) -> SqlResult<()> {
        let action = AlterAction::AddConstraint(spec.clone());
        if spec.using_index.is_some() && self.dialect == Dialect::PostgreSql {
            return self.change(name, &action);
        }
        match &spec.kind {
            ConstraintKind::Check { expr, text } => self.add_check(name, spec, (expr, text), only),
            ConstraintKind::NotNull(column) => self.add_not_null(name, spec, column, only),
            ConstraintKind::ForeignKey(key) => {
                if !self.family.is_partitioned(name) {
                    return self.change(name, &action);
                }
                if only {
                    return Err(wrong_kind(
                        format!(
                            "cannot use ONLY for foreign key on partitioned table \"{}\" referencing relation \"{}\"",
                            shown(name),
                            shown(&key.parent.text)
                        ),
                        spec.position,
                    ));
                }
                self.change(name, &action)?;
                let table = self.table(name)?;
                let Some(added) = table.foreign_keys.last() else {
                    return Err(crate::encoding::corrupt("foreign key"));
                };
                for partition in self.family.partitions_of(name) {
                    share_foreign_key(self.writer, self.tables, &table, added, &partition)?;
                }
                Ok(())
            }
            ConstraintKind::Unique(_) => {
                if !only || !self.family.is_partitioned(name) {
                    return self.change(name, &action);
                }
                super::add_key_index(self.writer, self.tables, name, spec, true, self.dialect)
            }
            ConstraintKind::Exclude(index) => {
                if !only || !self.family.is_partitioned(name) {
                    return self.change(name, &action);
                }
                let create = CreateIndex {
                    index: IndexSpec {
                        name: spec.name.clone(),
                        ..(**index).clone()
                    },
                    table: Name {
                        text: name.to_owned(),
                        position: spec.position,
                    },
                    only: true,
                    if_not_exists: false,
                    online: false,
                    sqlite_text: None,
                };
                crate::indexes::create_index_as(
                    self.writer,
                    self.tables,
                    &create,
                    self.dialect,
                    true,
                )
                .map(|_| ())
            }
            ConstraintKind::PrimaryKey(columns) if spec.is_indexed_primary_key() => {
                for column in columns {
                    if !only {
                        self.pass_on_not_null(name, column, true, true)?;
                    } else if self.has_column(name, &column.text)? {
                        self.mark_not_null(name, column)?;
                    }
                }
                if !only || !self.family.is_partitioned(name) {
                    return self.change(name, &action);
                }
                super::add_key_index(self.writer, self.tables, name, spec, true, self.dialect)
            }
            ConstraintKind::PrimaryKey(columns) => {
                self.add_primary_key(name, spec, columns, &action, only)
            }
        }
    }

    fn add_check(
        &mut self,
        name: &str,
        spec: &ConstraintSpec,
        (expr, text): (&Expr, &str),
        only: bool,
    ) -> SqlResult<()> {
        let partitioned = self.family.is_partitioned(name);
        if spec.no_inherit && partitioned {
            return Err(invalid(
                format!(
                    "cannot add NO INHERIT constraint to partitioned table \"{}\"",
                    shown(name)
                ),
                spec.position,
            ));
        }
        let table = self.table(name)?;
        if let Some(given) = &spec.name
            && let Some(known) = table.checks.iter().find(|check| check.name == given.text)
            && self.inherits_check(name, &given.text)?
            && inheritance::same_expression(&known.expression, text)
        {
            if spec.no_inherit {
                return Err(
                    inheritance::conflicting_check(&given.text, "inherited", name)
                        .at(given.position),
                );
            }
            return self.merge_check(name, &given.text);
        }
        let children = if spec.no_inherit {
            Vec::new()
        } else {
            self.family.children(name)
        };
        if only && !children.is_empty() {
            return Err(invalid(
                "constraint must be added to child tables too",
                spec.position,
            ));
        }
        let mut plain = spec.clone();
        plain.no_inherit = false;
        plain.kind = ConstraintKind::Check {
            expr: expr.clone(),
            text: text.to_owned(),
        };
        self.change(name, &AlterAction::AddConstraint(plain))?;
        let changed = self.table(name)?;
        let Some(added) = changed
            .checks
            .iter()
            .find(|check| !table.checks.iter().any(|known| known.name == check.name))
            .cloned()
        else {
            return Err(crate::encoding::corrupt("check constraint"));
        };
        if spec.no_inherit {
            let mut record = inheritance::stored(self.writer, name)?;
            record.checks_not_inherited.push(added.name);
            return inheritance::save(self.writer, name, &record);
        }
        let mut reached = HashSet::new();
        let mut inherited = inheritance::inherited_check(&added, spec.position);
        inherited.not_valid = spec.not_valid;
        inherited.not_enforced = spec.not_enforced;
        for child in &children {
            self.add_inherited_check(child, &added, &inherited, &mut reached)?;
        }
        Ok(())
    }

    fn merge_check(&mut self, table: &str, check: &str) -> SqlResult<()> {
        self.notices.push(format!(
            "NOTICE:  merging constraint \"{check}\" with inherited definition"
        ));
        let mut record = inheritance::stored(self.writer, table)?;
        record.mark_check_local(check);
        inheritance::save(self.writer, table, &record)
    }

    fn add_inherited_check(
        &mut self,
        table: &str,
        check: &crate::encoding::CheckConstraint,
        spec: &ConstraintSpec,
        reached: &mut HashSet<String>,
    ) -> SqlResult<()> {
        if reached.contains(table) {
            return Ok(());
        }
        let definition = self.table(table)?;
        if let Some(known) = definition
            .checks
            .iter()
            .find(|known| known.name == check.name)
        {
            if !inheritance::same_check(known, check) {
                return Err(SqlError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!(
                        "constraint \"{}\" for relation \"{}\" already exists",
                        check.name,
                        shown(table)
                    ),
                )
                .at(spec.position));
            }
            if !self.family.inheritance.passes_on_check(table, &check.name) {
                return Err(
                    inheritance::conflicting_check(&check.name, "non-inherited", table)
                        .at(spec.position),
                );
            }
            if !spec.not_enforced && !definition.is_enforced(&check.name) {
                return Err(
                    inheritance::conflicting_check(&check.name, "NOT ENFORCED", table)
                        .at(spec.position),
                );
            }
            if !spec.not_valid && !spec.not_enforced && !definition.is_validated(&check.name) {
                return Err(
                    inheritance::conflicting_check(&check.name, "NOT VALID", table)
                        .at(spec.position),
                );
            }
            return self.merge_check(table, &check.name);
        }
        self.change(table, &AlterAction::AddConstraint(spec.clone()))?;
        reached.insert(table.to_owned());
        for child in self.family.children(table) {
            self.add_inherited_check(&child, check, spec, reached)?;
        }
        Ok(())
    }

    fn inherits_check(&mut self, table: &str, check: &str) -> SqlResult<bool> {
        for parent in self.family.parents(table) {
            if self.family.inheritance.passes_on_check(&parent, check)
                && self
                    .table(&parent)?
                    .checks
                    .iter()
                    .any(|known| known.name == check)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn add_primary_key(
        &mut self,
        name: &str,
        spec: &ConstraintSpec,
        columns: &[Name],
        action: &AlterAction,
        only: bool,
    ) -> SqlResult<()> {
        let table = self.table(name)?;
        if let Some(key) = self.family.partitions.key_of(name) {
            let written: Vec<&str> = columns.iter().map(|column| column.text.as_str()).collect();
            crate::partition_indexes::check_unique_covers_key(
                &table,
                key,
                &written,
                spec.position,
            )?;
        }
        if !only {
            for column in columns {
                self.pass_on_not_null(name, column, true, true)?;
            }
        }
        self.change(name, action)?;
        if only || !self.family.is_partitioned(name) {
            return Ok(());
        }
        let unnamed = ConstraintSpec {
            name: None,
            using_index: None,
            ..spec.clone()
        };
        let parent = self.table(name)?;
        for partition in self.family.partitions_of(name) {
            let definition = self.table(&partition)?;
            if !crate::partition_indexes::primary_keys_match(&parent, &definition) {
                self.add_primary_key(
                    &partition,
                    &unnamed,
                    columns,
                    &AlterAction::AddConstraint(unnamed.clone()),
                    false,
                )?;
            }
            crate::partition_indexes::reach_partition(
                self.writer,
                self.tables,
                name,
                &partition,
                spec.position,
            )?;
        }
        Ok(())
    }

    fn drop_primary_key(
        &mut self,
        name: &str,
        action: &AlterAction,
        from_parent: bool,
        only: bool,
    ) -> SqlResult<()> {
        let table = self.table(name)?;
        let position = match action {
            AlterAction::DropConstraint { name, .. } => name.position,
            AlterAction::DropPrimaryKey(position) => *position,
            _ => 0,
        };
        if !from_parent
            && self
                .family
                .partitions
                .parent_index_of(name, PRIMARY_KEY_LINK)
                .is_some()
        {
            return Err(inherited_constraint(
                name,
                &table.primary_key_constraint_name(),
                position,
            ));
        }
        let linked: Vec<String> = self
            .family
            .partitions_of(name)
            .into_iter()
            .filter(|partition| {
                self.family
                    .partitions
                    .child_index_of(partition, PRIMARY_KEY_LINK)
                    .is_some()
            })
            .collect();
        if only && !linked.is_empty() {
            return Err(constraint_of_partitions(position));
        }
        partitions::forget_index_links(self.writer, name, &[PRIMARY_KEY_LINK])?;
        self.change(name, action)?;
        for partition in linked {
            let key = self.table(&partition)?.primary_key_constraint_name();
            let drop = AlterAction::DropConstraint {
                name: unplaced(&key),
                if_exists: false,
                cascade: matches!(action, AlterAction::DropConstraint { cascade: true, .. }),
            };
            self.drop_primary_key(&partition, &drop, true, false)?;
        }
        Ok(())
    }

    fn drop_constraint(
        &mut self,
        name: &str,
        action: &AlterAction,
        constraint: &Name,
        cascade: bool,
        only: bool,
    ) -> SqlResult<()> {
        if let Some(column) = self.not_null_column(name, constraint)? {
            if self.not_null_from_parents(name, &column.text)? {
                return Err(inherited_constraint(
                    name,
                    &constraint.text,
                    constraint.position,
                ));
            }
            return self.set_not_null(name, &column, false, only);
        }
        let table = self.table(name)?;
        let partitions = self.family.partitions_of(name);
        if table
            .checks
            .iter()
            .any(|check| check.name == constraint.text)
        {
            if self.inherits_check(name, &constraint.text)? {
                return Err(inherited_constraint(
                    name,
                    &constraint.text,
                    constraint.position,
                ));
            }
            if only && !partitions.is_empty() {
                return Err(constraint_of_partitions(constraint.position));
            }
            let passed_on = self
                .family
                .inheritance
                .passes_on_check(name, &constraint.text);
            self.change(name, action)?;
            inheritance::forget_check(self.writer, name, &constraint.text)?;
            if passed_on && !only {
                for child in self.family.children(name) {
                    self.drop_inherited_check(&child, constraint)?;
                }
            }
            return Ok(());
        }
        if let Some(key) = table
            .foreign_keys
            .iter()
            .find(|key| key.name == constraint.text)
        {
            if let Some((parent, _)) = self.family.partitions.parent_of(name) {
                let parent = parent.to_owned();
                let parent = self.table(&parent)?;
                if parent
                    .foreign_keys
                    .iter()
                    .any(|known| same_foreign_key(&parent, known, &table, key))
                {
                    return Err(inherited_constraint(
                        name,
                        &constraint.text,
                        constraint.position,
                    ));
                }
            }
            if only && !partitions.is_empty() {
                return Err(constraint_of_partitions(constraint.position));
            }
            self.change(name, action)?;
            for partition in partitions {
                self.drop_shared_foreign_key(&table, key, &partition, cascade)?;
            }
            return Ok(());
        }
        if !table.primary_key.is_empty()
            && (table.primary_key_constraint_name() == constraint.text
                || (self.dialect == Dialect::MySql
                    && constraint.text.eq_ignore_ascii_case("primary")))
        {
            return self.drop_primary_key(name, action, false, only);
        }
        if let Some(index) = table.indexes.iter().find(|index| {
            crate::indexes::same_index_name(&index.name, &constraint.text, self.dialect)
        }) {
            if index.is_constraint()
                && self
                    .family
                    .partitions
                    .parent_index_of(name, index.id)
                    .is_some()
            {
                return Err(inherited_constraint(
                    name,
                    &constraint.text,
                    constraint.position,
                ));
            }
            if only && index.is_constraint() && !partitions.is_empty() {
                return Err(constraint_of_partitions(constraint.position));
            }
        }
        self.change(name, action)
    }

    fn drop_inherited_check(&mut self, table: &str, check: &Name) -> SqlResult<()> {
        if !self
            .table(table)?
            .checks
            .iter()
            .any(|known| known.name == check.text)
            || self.inherits_check(table, &check.text)?
            || inheritance::stored(self.writer, table)?
                .local_checks
                .contains(&check.text)
        {
            return Ok(());
        }
        self.change(
            table,
            &AlterAction::DropConstraint {
                name: check.clone(),
                if_exists: false,
                cascade: false,
            },
        )?;
        inheritance::forget_check(self.writer, table, &check.text)?;
        for child in self.family.children(table) {
            self.drop_inherited_check(&child, check)?;
        }
        Ok(())
    }

    fn drop_shared_foreign_key(
        &mut self,
        owner: &TableDefinition,
        key: &ForeignKey,
        partition: &str,
        cascade: bool,
    ) -> SqlResult<()> {
        let table = self.table(partition)?;
        let Some(shared) = table
            .foreign_keys
            .iter()
            .find(|known| same_foreign_key(owner, key, &table, known))
        else {
            return Ok(());
        };
        self.change(
            partition,
            &AlterAction::DropConstraint {
                name: unplaced(&shared.name),
                if_exists: false,
                cascade,
            },
        )?;
        for below in self.family.partitions_of(partition) {
            self.drop_shared_foreign_key(&table, shared, &below, cascade)?;
        }
        Ok(())
    }

    /// The foreign keys partitions below `name` have from `key` of it, each with its table.
    fn shared_foreign_keys(
        &mut self,
        name: &str,
        key: &ForeignKey,
    ) -> SqlResult<Vec<(String, String)>> {
        let mut found = Vec::new();
        let mut waiting = vec![(name.to_owned(), key.clone())];
        while let Some((owner, key)) = waiting.pop() {
            let table = self.table(&owner)?;
            for partition in self.family.partitions_of(&owner) {
                let definition = self.table(&partition)?;
                if let Some(shared) = definition
                    .foreign_keys
                    .iter()
                    .find(|known| same_foreign_key(&table, &key, &definition, known))
                {
                    found.push((partition, shared.name.clone()));
                    let below = (definition.name.clone(), shared.clone());
                    waiting.push(below);
                }
            }
        }
        Ok(found)
    }

    /// The parent's foreign key that `key` of the partition `name` comes from.
    fn foreign_key_above(
        &mut self,
        name: &str,
        key: &ForeignKey,
    ) -> SqlResult<Option<(String, String)>> {
        let Some((parent, _)) = self.family.partitions.parent_of(name) else {
            return Ok(None);
        };
        let parent = parent.to_owned();
        let (above, table) = (self.table(&parent)?, self.table(name)?);
        Ok(above
            .foreign_keys
            .iter()
            .find(|known| same_foreign_key(&above, known, &table, key))
            .map(|known| (known.name.clone(), parent)))
    }

    fn alter_constraint(
        &mut self,
        name: &str,
        constraint: &Name,
        change: ConstraintChange,
        only: bool,
    ) -> SqlResult<()> {
        let alter = |constraint: Name| AlterAction::AlterConstraint {
            name: Some(constraint),
            change,
        };
        let action = alter(constraint.clone());
        let table = self.table(name)?;
        if let Some(key) = table
            .foreign_keys
            .iter()
            .find(|key| key.name == constraint.text)
        {
            if let Some((above, parent)) = self.foreign_key_above(name, key)? {
                return Err(SqlError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!(
                        "cannot alter constraint \"{}\" on relation \"{}\"",
                        constraint.text,
                        shown(name)
                    ),
                )
                .with_detail(format!(
                    "Constraint \"{}\" is derived from constraint \"{above}\" of relation \"{}\".",
                    constraint.text,
                    shown(&parent)
                ))
                .with_hint("You may alter the constraint it derives from instead.")
                .at(constraint.position));
            }
            let shared = self.shared_foreign_keys(name, key)?;
            self.change(name, &action)?;
            for (partition, key) in shared {
                self.change(&partition, &alter(unplaced(&key)))?;
            }
            return Ok(());
        }
        if table
            .checks
            .iter()
            .any(|check| check.name == constraint.text)
        {
            self.change(name, &action)?;
            if only
                || !self
                    .family
                    .inheritance
                    .passes_on_check(name, &constraint.text)
            {
                return Ok(());
            }
            for member in self.family.below(name) {
                let definition = self.table(&member)?;
                if definition
                    .checks
                    .iter()
                    .any(|check| check.name == constraint.text)
                {
                    self.change(&member, &action)?;
                }
            }
            return Ok(());
        }
        let Some(column) = self
            .not_null_column(name, constraint)?
            .filter(|_| change.inherited.is_some())
        else {
            return self.change(name, &action);
        };
        if self.not_null_from_parents(name, &column.text)? {
            return Err(SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "cannot alter inherited constraint \"{}\" on relation \"{}\"",
                    constraint.text,
                    shown(name)
                ),
            )
            .at(constraint.position));
        }
        if change.inherited == Some(false) {
            if self.family.is_partitioned(name) {
                return Err(inheritance::not_null_of_partitions(constraint.position));
            }
            return self.change(name, &action);
        }
        if only && !self.holding(name, &column.text)?.is_empty() {
            return Err(invalid(
                "constraint must be added to child tables too",
                constraint.position,
            )
            .with_hint(NO_ONLY));
        }
        self.change(name, &action)?;
        let table = self.table(name)?;
        let validated = table
            .column_index(&column.text)
            .is_some_and(|at| table.never_null(at));
        self.pass_on_not_null(name, &column, validated, false)
    }

    /// Renames the `NOT NULL` constraint of `column`, and the ones of the same name that the tables
    /// below have from it.
    fn rename_not_null(
        &mut self,
        name: &str,
        action: &AlterAction,
        from: &Name,
        column: &Name,
        only: bool,
    ) -> SqlResult<()> {
        if self.not_null_from_parents(name, &column.text)? {
            return Err(invalid(
                format!("cannot rename inherited constraint \"{}\"", from.text),
                from.position,
            ));
        }
        let table = self.table(name)?;
        let passed_on = table
            .column_index(&column.text)
            .is_some_and(|at| table.passes_on_not_null(at));
        let mut renamed = Vec::new();
        if passed_on {
            for member in self.holding(name, &column.text)? {
                if self
                    .not_null_column(&member, from)?
                    .is_some_and(|found| found.text == column.text)
                {
                    renamed.push(member);
                }
            }
        }
        if only && !renamed.is_empty() {
            return Err(invalid(
                format!(
                    "inherited constraint \"{}\" must be renamed in child tables too",
                    from.text
                ),
                from.position,
            ));
        }
        self.change(name, action)?;
        for member in &renamed {
            self.change(member, action)?;
        }
        Ok(())
    }

    fn validate_not_null(
        &mut self,
        name: &str,
        action: &AlterAction,
        column: &Name,
        only: bool,
    ) -> SqlResult<()> {
        let table = self.table(name)?;
        let passed_on = table
            .column_index(&column.text)
            .is_some_and(|at| table.passes_on_not_null(at));
        let mut waiting = Vec::new();
        if passed_on {
            for member in self.holding(name, &column.text)? {
                let definition = self.table(&member)?;
                let own = definition
                    .column_index(&column.text)
                    .filter(|&at| !definition.never_null(at))
                    .and_then(|at| definition.not_null_name(at));
                waiting.extend(own.map(|own| (member, own)));
            }
        }
        if only && !waiting.is_empty() {
            return Err(invalid(
                "constraint must be validated on child tables too",
                column.position,
            ));
        }
        for (member, own) in &waiting {
            self.change(member, &AlterAction::ValidateConstraint(unplaced(own)))?;
        }
        self.change(name, action)
    }

    fn rename_constraint(
        &mut self,
        name: &str,
        action: &AlterAction,
        from: &Name,
        only: bool,
    ) -> SqlResult<()> {
        let AlterAction::RenameConstraint { to, .. } = action else {
            return self.change(name, action);
        };
        if let Some(column) = self.not_null_column(name, from)? {
            return self.rename_not_null(name, action, from, &column, only);
        }
        let is_check = self
            .table(name)?
            .checks
            .iter()
            .any(|check| check.name == from.text);
        if !is_check {
            return self.change(name, action);
        }
        let mut renamed = vec![name.to_owned()];
        let mut at = 0;
        while let Some(table) = renamed.get(at).cloned() {
            at += 1;
            if !self.family.inheritance.passes_on_check(&table, &from.text) {
                continue;
            }
            for child in self.family.children(&table) {
                let has = self
                    .table(&child)?
                    .checks
                    .iter()
                    .any(|check| check.name == from.text);
                if has && !renamed.contains(&child) {
                    renamed.push(child);
                }
            }
        }
        for table in &renamed {
            for parent in self.family.parents(table) {
                if !renamed.contains(&parent)
                    && self.family.inheritance.passes_on_check(&parent, &from.text)
                    && self
                        .table(&parent)?
                        .checks
                        .iter()
                        .any(|check| check.name == from.text)
                {
                    return Err(invalid(
                        format!("cannot rename inherited constraint \"{}\"", from.text),
                        from.position,
                    ));
                }
            }
        }
        if only && renamed.len() > 1 {
            return Err(invalid(
                format!(
                    "inherited constraint \"{}\" must be renamed in child tables too",
                    from.text
                ),
                from.position,
            ));
        }
        for table in &renamed {
            self.change(table, action)?;
            inheritance::rename_check(self.writer, table, &from.text, &to.text)?;
        }
        Ok(())
    }

    fn validate_constraint(
        &mut self,
        name: &str,
        action: &AlterAction,
        constraint: &Name,
        only: bool,
    ) -> SqlResult<()> {
        if let Some(column) = self.not_null_column(name, constraint)? {
            return self.validate_not_null(name, action, &column, only);
        }
        let table = self.table(name)?;
        if table.is_validated(&constraint.text) || !table.is_enforced(&constraint.text) {
            return self.change(name, action);
        }
        if let Some(key) = table
            .foreign_keys
            .iter()
            .find(|key| key.name == constraint.text)
        {
            self.change(name, action)?;
            for partition in self.family.partitions_of(name) {
                let definition = self.table(&partition)?;
                if let Some(shared) = definition
                    .foreign_keys
                    .iter()
                    .find(|known| same_foreign_key(&table, key, &definition, known))
                {
                    let shared = unplaced(&shared.name);
                    let validate = AlterAction::ValidateConstraint(shared.clone());
                    self.validate_constraint(&partition, &validate, &shared, false)?;
                }
            }
            return Ok(());
        }
        let mut waiting = Vec::new();
        if self
            .family
            .inheritance
            .passes_on_check(name, &constraint.text)
        {
            for child in self.family.below(name) {
                let definition = self.table(&child)?;
                let has = definition
                    .checks
                    .iter()
                    .any(|check| check.name == constraint.text);
                if has && !definition.is_validated(&constraint.text) {
                    waiting.push(child);
                }
            }
        }
        if only && !waiting.is_empty() {
            return Err(invalid(
                "constraint must be validated on child tables too",
                constraint.position,
            ));
        }
        for child in &waiting {
            self.change(child, action)?;
        }
        self.change(name, action)
    }
}

fn names_at<'t>(table: &'t TableDefinition, columns: &[usize]) -> Vec<&'t str> {
    columns
        .iter()
        .filter_map(|&column| table.columns.get(column))
        .map(|column| column.name.as_str())
        .collect()
}

/// Whether `right_key` of the table `right` is the same foreign key as `left_key` of `left`, as
/// a partition has it from its parent: the same columns by name, the same referenced key and the
/// same actions, whatever the constraint is called.
pub(crate) fn same_foreign_key(
    left: &TableDefinition,
    left_key: &ForeignKey,
    right: &TableDefinition,
    right_key: &ForeignKey,
) -> bool {
    left_key.parent == right_key.parent
        && left_key.parent_columns == right_key.parent_columns
        && left_key.on_delete == right_key.on_delete
        && left_key.on_update == right_key.on_update
        && left_key.deferrable == right_key.deferrable
        && left.is_enforced(&left_key.name) == right.is_enforced(&right_key.name)
        && left.has_period(&left_key.name) == right.has_period(&right_key.name)
        && left.is_match_full(&left_key.name) == right.is_match_full(&right_key.name)
        && left.delete_places(&left_key.name) == right.delete_places(&right_key.name)
        && names_at(left, &left_key.columns) == names_at(right, &right_key.columns)
}

/// Gives `partition`, and the partitions below it, every foreign key of `parent` that it does
/// not have yet, checking the rows it already holds.
pub(crate) fn share_foreign_keys(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &TableDefinition,
    partition: &str,
) -> SqlResult<()> {
    for key in &parent.foreign_keys {
        share_foreign_key(writer, tables, parent, key, partition)?;
    }
    Ok(())
}

fn share_foreign_key(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    owner: &TableDefinition,
    key: &ForeignKey,
    partition: &str,
) -> SqlResult<()> {
    let mut table = current(writer, tables, partition)?;
    let validated = owner.is_validated(&key.name);
    let known = table
        .foreign_keys
        .iter()
        .position(|known| same_foreign_key(owner, key, &table, known));
    let position = match known {
        Some(position) if !validated || table.is_validated(&table.foreign_keys[position].name) => {
            position
        }
        Some(position) => {
            constraints::validate_existing(writer, tables, &table, None, Some(position))?;
            let name = table.foreign_keys[position].name.clone();
            let deferred = table.is_initially_deferred(&name);
            table.set_status(&name, true, deferred);
            save(writer, &table)?;
            position
        }
        None => {
            let columns = names_at(owner, &key.columns)
                .into_iter()
                .map(|column| table.column_index(column))
                .collect::<Option<Vec<usize>>>()
                .ok_or_else(|| crate::encoding::corrupt("partition"))?;
            let name = constraints::generated_name(&table, key.name.clone());
            table.foreign_keys.push(ForeignKey {
                name: name.clone(),
                columns,
                ..key.clone()
            });
            table.set_status(&name, validated, owner.is_initially_deferred(&key.name));
            if owner.is_match_full(&key.name) {
                table.set_match_full(&name);
            }
            if owner.has_period(&key.name) {
                table.set_period(&name);
            }
            if !owner.is_enforced(&key.name) {
                table.set_enforced(&name, false);
            }
            let places = owner.delete_places(&key.name);
            if !places.is_empty() {
                table.set_delete_places(&name, places.to_vec());
            }
            let position = table.foreign_keys.len() - 1;
            if validated {
                constraints::validate_existing(writer, tables, &table, None, Some(position))?;
            }
            save(writer, &table)?;
            constraints::register_references(writer, tables, &table)?;
            position
        }
    };
    let table = current(writer, tables, partition)?;
    let shared = table.foreign_keys[position].clone();
    let below: Vec<String> = partitions::catalog(&*writer, tables)?
        .children_of(partition)
        .into_iter()
        .map(|(child, _)| child.to_owned())
        .collect();
    for child in below {
        share_foreign_key(writer, tables, &table, &shared, &child)?;
    }
    Ok(())
}

/// Whether `column` of `table` also belongs to a table it inherits from or is a partition of.
pub(crate) fn is_inherited_column(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    table: &str,
    column: &str,
) -> SqlResult<bool> {
    let family = Family::of(reader, tables)?;
    for parent in family.parents(table) {
        if tables
            .table(reader, &parent)?
            .is_some_and(|definition| definition.column_index(column).is_some())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Gives `partition` the primary key of `parent` when it has none.
pub(crate) fn share_primary_key(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &TableDefinition,
    partition: &str,
    position: usize,
    dialect: Dialect,
) -> SqlResult<()> {
    let table = current(writer, tables, partition)?;
    if parent.primary_key.is_empty() || crate::partition_indexes::primary_keys_match(parent, &table)
    {
        return Ok(());
    }
    let columns = names_at(parent, &parent.primary_key)
        .into_iter()
        .map(|column| Name {
            text: column.to_owned(),
            position,
        })
        .collect();
    let add = AlterAction::AddConstraint(ConstraintSpec {
        name: None,
        kind: ConstraintKind::PrimaryKey(columns),
        position,
        column: None,
        using_index: None,
        not_valid: false,
        no_inherit: false,
        not_enforced: false,
        without_overlaps: false,
        nulls_not_distinct: false,
        included: Vec::new(),
        deferral: Deferral::default(),
    });
    apply(
        writer,
        tables,
        &mut partition.to_owned(),
        &add,
        false,
        dialect,
    )
    .map(|_| ())
}

pub(super) fn inherit(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    written: &Name,
) -> SqlResult<()> {
    let position = written.position;
    let child = current(writer, tables, name)?;
    let parent = tables.require_target(&*writer, written, "inherit from")?;
    let family = Family::of(&*writer, tables)?;
    refuse_fixed_parents(&family, name, position)?;
    inheritance::refuse_as_parent(&*writer, tables, &parent, name, position)?;
    let mut record = inheritance::stored(&*writer, name)?;
    if record.of_type.is_some() {
        return Err(wrong_kind(
            "cannot change inheritance of typed table",
            position,
        ));
    }
    if record.parents.contains(&parent.name) {
        return Err(inheritance::inherited_twice(&parent.name, position));
    }
    if parent.name == child.name
        || family
            .inheritance
            .descendants_of(&child.name)
            .contains(&parent.name)
    {
        return Err(SqlError::new(
            SqlState::DUPLICATE_TABLE,
            "circular inheritance not allowed",
        )
        .with_detail(format!(
            "\"{}\" is already a child of \"{}\".",
            shown(&parent.name),
            shown(&child.name)
        ))
        .at(position));
    }
    if record.parents.len() >= inheritance::MAX_PARENTS {
        return Err(SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!(
                "a table can inherit from at most {} tables",
                inheritance::MAX_PARENTS
            ),
        )
        .at(position));
    }
    let kept_back = inheritance::stored(&*writer, &parent.name)?.checks_not_inherited;
    inheritance::require_matching_child(
        &parent,
        &kept_back,
        &child,
        &record.checks_not_inherited,
        position,
    )?;
    let mut known_columns: HashSet<String> = HashSet::new();
    let mut known_checks: HashSet<String> = HashSet::new();
    for other in &record.parents {
        let definition = current(writer, tables, other)?;
        known_columns.extend(definition.columns.iter().map(|column| column.name.clone()));
        known_checks.extend(
            definition
                .checks
                .iter()
                .filter(|check| family.inheritance.passes_on_check(other, &check.name))
                .map(|check| check.name.clone()),
        );
    }
    for column in &parent.columns {
        if !known_columns.contains(&column.name) {
            record.mark_column_local(&column.name);
        }
    }
    for check in &parent.checks {
        if !kept_back.contains(&check.name) && !known_checks.contains(&check.name) {
            record.mark_check_local(&check.name);
        }
    }
    record.parents.push(parent.name.clone());
    inheritance::save(writer, name, &record)
}

/// Refuses a change of the columns of a table made `OF` a type, which only the type can change.
pub(super) fn refuse_change_of_typed(
    writer: &dyn KeyValueRead,
    name: &str,
    action: &AlterAction,
) -> SqlResult<()> {
    let (what, position) = match action {
        AlterAction::AddColumn { column, .. } => ("add column to", column.name.position),
        AlterAction::DropColumn { name, .. } => ("drop column from", name.position),
        AlterAction::RenameColumn { from, .. } => ("rename column of", from.position),
        AlterAction::SetType { column, .. } => ("alter column type of", column.position),
        AlterAction::AddIdentity { column, .. } => ("add identity to a column of", column.position),
        _ => return Ok(()),
    };
    if inheritance::stored(writer, name)?.of_type.is_none() {
        return Ok(());
    }
    Err(wrong_kind(format!("cannot {what} typed table"), position))
}

/// `ALTER TABLE name OF type`: the table's columns must be the type's attributes, in order.
pub(super) fn follow_type(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    type_oid: u32,
    position: usize,
) -> SqlResult<()> {
    let table = current(writer, tables, name)?;
    let mut record = inheritance::stored(&*writer, name)?;
    if !record.parents.is_empty() {
        return Err(wrong_kind("typed tables cannot inherit", position));
    }
    if partitions::catalog(&*writer, tables)?
        .parent_of(name)
        .is_some()
    {
        return Err(wrong_kind("a partition cannot be a typed table", position));
    }
    let attributes = crate::user_types::composite_attributes(type_oid)
        .ok_or_else(|| crate::encoding::corrupt("composite type"))?;
    let mismatch =
        |message: String| SqlError::new(SqlState::DATATYPE_MISMATCH, message).at(position);
    for (at, attribute) in attributes.iter().enumerate() {
        let Some(column) = table.columns.get(at) else {
            return Err(mismatch(format!(
                "table is missing column \"{}\"",
                attribute.name
            )));
        };
        if column.name != attribute.name {
            return Err(mismatch(format!(
                "table has column \"{}\" where type requires \"{}\"",
                column.name, attribute.name
            )));
        }
        if column.sql_type != attribute.sql_type || table.domain_of(at).is_some() {
            return Err(mismatch(format!(
                "table \"{}\" has different type for column \"{}\"",
                shown(name),
                column.name
            )));
        }
    }
    if let Some(extra) = table.columns.get(attributes.len()) {
        return Err(mismatch(format!(
            "table has extra column \"{}\"",
            extra.name
        )));
    }
    record.of_type = Some(type_oid);
    inheritance::save(writer, name, &record)
}

pub(super) fn stop_following_type(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    position: usize,
) -> SqlResult<()> {
    let mut record = inheritance::stored(&*writer, name)?;
    if record.of_type.take().is_none() {
        return Err(wrong_kind(
            format!("\"{}\" is not a typed table", shown(name)),
            position,
        ));
    }
    inheritance::save(writer, name, &record)
}

pub(super) fn stop_inheriting(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    written: &Name,
) -> SqlResult<()> {
    let family = Family::of(&*writer, tables)?;
    refuse_fixed_parents(&family, name, written.position)?;
    let parent = tables.require(&*writer, written)?;
    let mut record = inheritance::stored(&*writer, name)?;
    let Some(at) = record
        .parents
        .iter()
        .position(|known| *known == parent.name)
    else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!(
                "relation \"{}\" is not a parent of relation \"{}\"",
                shown(&parent.name),
                shown(name)
            ),
        )
        .at(written.position));
    };
    record.parents.remove(at);
    inheritance::save(writer, name, &record)
}

fn refuse_fixed_parents(family: &Family, name: &str, position: usize) -> SqlResult<()> {
    if family.is_partition(name) {
        return Err(wrong_kind(
            "cannot change inheritance of a partition",
            position,
        ));
    }
    if family.is_partitioned(name) {
        return Err(wrong_kind(
            "cannot change inheritance of partitioned table",
            position,
        ));
    }
    Ok(())
}
