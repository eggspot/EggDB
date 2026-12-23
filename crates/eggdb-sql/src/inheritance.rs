use crate::ast::{ColumnDefinition, ConstraintKind, ConstraintSpec, CreateTable, Name};
use crate::dialect::Dialect;
use crate::encoding::{
    CheckConstraint, IdentityGeneration, TableDefinition, decode_inheritance, encode_inheritance,
    inheritance_key, inheritance_prefix, prefix_end,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, TableCache};
use crate::index_expressions::Deferral;
use crate::session::QueryResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;

pub(crate) const MAX_PARENTS: usize = 1600;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct InheritanceRecord {
    pub(crate) parents: Vec<String>,
    pub(crate) local_columns: Vec<String>,
    pub(crate) local_checks: Vec<String>,
    pub(crate) checks_not_inherited: Vec<String>,
    pub(crate) of_type: Option<u32>,
}

impl InheritanceRecord {
    fn is_empty(&self) -> bool {
        self.parents.is_empty()
            && self.local_columns.is_empty()
            && self.local_checks.is_empty()
            && self.checks_not_inherited.is_empty()
            && self.of_type.is_none()
    }

    pub(crate) fn mark_column_local(&mut self, column: &str) {
        mark(&mut self.local_columns, column);
    }

    pub(crate) fn mark_check_local(&mut self, check: &str) {
        mark(&mut self.local_checks, check);
    }
}

fn mark(names: &mut Vec<String>, name: &str) {
    if !names.iter().any(|known| known == name) {
        names.push(name.to_owned());
    }
}

#[derive(Debug, Default)]
pub(crate) struct InheritanceCatalog {
    records: BTreeMap<String, InheritanceRecord>,
}

impl InheritanceCatalog {
    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub(crate) fn record(&self, table: &str) -> Option<&InheritanceRecord> {
        self.records.get(table)
    }

    pub(crate) fn parents_of(&self, table: &str) -> &[String] {
        self.records
            .get(table)
            .map_or(&[], |record| record.parents.as_slice())
    }

    pub(crate) fn children_of(&self, parent: &str) -> Vec<&str> {
        self.records
            .iter()
            .filter(|(_, record)| record.parents.iter().any(|name| name == parent))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// The tables made `OF` the composite type `oid`.
    pub(crate) fn tables_of_type(&self, oid: u32) -> Vec<&str> {
        self.records
            .iter()
            .filter(|(_, record)| record.of_type == Some(oid))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    pub(crate) fn has_children(&self, parent: &str) -> bool {
        self.records
            .values()
            .any(|record| record.parents.iter().any(|name| name == parent))
    }

    pub(crate) fn is_related(&self, table: &str) -> bool {
        !self.parents_of(table).is_empty() || self.has_children(table)
    }

    pub(crate) fn descendants_of(&self, parent: &str) -> Vec<String> {
        let mut seen: HashSet<&str> = HashSet::from([parent]);
        let mut found = Vec::new();
        let mut pending: VecDeque<&str> = VecDeque::from([parent]);
        while let Some(next) = pending.pop_front() {
            for (name, record) in &self.records {
                if record.parents.iter().any(|known| known == next) && seen.insert(name) {
                    found.push(name.clone());
                    pending.push_back(name);
                }
            }
        }
        found
    }

    pub(crate) fn passes_on_check(&self, parent: &str, check: &str) -> bool {
        self.records.get(parent).is_none_or(|record| {
            !record
                .checks_not_inherited
                .iter()
                .any(|name| name == check)
        })
    }

    pub(crate) fn every(&self) -> impl Iterator<Item = (&str, &InheritanceRecord)> {
        self.records
            .iter()
            .map(|(name, record)| (name.as_str(), record))
    }
}

#[derive(Debug, Default)]
pub(crate) struct InheritanceCache {
    version: Option<u64>,
    catalog: Option<Arc<InheritanceCatalog>>,
}

pub(crate) fn catalog(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
) -> SqlResult<Arc<InheritanceCatalog>> {
    let version = reader.committed_version();
    if let Some(catalog) = &tables.inheritance.catalog
        && version.is_some()
        && tables.inheritance.version == version
    {
        return Ok(Arc::clone(catalog));
    }
    let loaded = Arc::new(load(reader)?);
    tables.inheritance.version = version;
    tables.inheritance.catalog = Some(Arc::clone(&loaded));
    Ok(loaded)
}

pub(crate) fn load(reader: &dyn KeyValueRead) -> SqlResult<InheritanceCatalog> {
    let prefix = inheritance_prefix();
    let mut records = BTreeMap::new();
    let mut failure = None;
    let mut memory = crate::memory::WorkMemory::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            memory.charge(key.len() + value.len() + 64)?;
            let decoded = std::str::from_utf8(&key[prefix.len()..])
                .map_err(|_| crate::encoding::corrupt("inheritance"))
                .and_then(|table| Ok((table.to_owned(), decode_inheritance(table, value)?)));
            match decoded {
                Ok((table, record)) => {
                    records.insert(table, record);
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
        None => Ok(InheritanceCatalog { records }),
    }
}

pub(crate) fn stored(reader: &dyn KeyValueRead, table: &str) -> SqlResult<InheritanceRecord> {
    match reader.get(&inheritance_key(table))? {
        Some(bytes) => decode_inheritance(table, &bytes),
        None => Ok(InheritanceRecord::default()),
    }
}

pub(crate) fn save(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    record: &InheritanceRecord,
) -> SqlResult<()> {
    let key = inheritance_key(table);
    if record.is_empty() {
        writer.delete(&key)?;
    } else {
        writer.put(&key, &encode_inheritance(record))?;
    }
    Ok(())
}

pub(crate) fn forget(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    let catalog = load(writer)?;
    if catalog.is_empty() {
        return Ok(());
    }
    writer.delete(&inheritance_key(table))?;
    for child in catalog.children_of(table) {
        let mut record = stored(writer, child)?;
        record.parents.retain(|parent| parent != table);
        save(writer, child, &record)?;
    }
    Ok(())
}

pub(crate) fn rename(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    let catalog = load(writer)?;
    if let Some(record) = catalog.record(from) {
        writer.delete(&inheritance_key(from))?;
        save(writer, to, record)?;
    }
    for child in catalog.children_of(from) {
        let mut record = stored(writer, child)?;
        for parent in &mut record.parents {
            if parent == from {
                to.clone_into(parent);
            }
        }
        save(writer, child, &record)?;
    }
    Ok(())
}

fn change(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    change: &dyn Fn(&mut InheritanceRecord),
) -> SqlResult<()> {
    let record = stored(writer, table)?;
    let mut changed = record.clone();
    change(&mut changed);
    if changed == record {
        return Ok(());
    }
    save(writer, table, &changed)
}

fn renamed(names: &mut [String], from: &str, to: &str) {
    for name in names {
        if name == from {
            to.clone_into(name);
        }
    }
}

pub(crate) fn rename_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    change(writer, table, &|record| {
        renamed(&mut record.local_columns, from, to);
    })
}

pub(crate) fn rename_check(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    change(writer, table, &|record| {
        renamed(&mut record.local_checks, from, to);
        renamed(&mut record.checks_not_inherited, from, to);
    })
}

pub(crate) fn forget_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    column: &str,
) -> SqlResult<()> {
    change(writer, table, &|record| {
        record.local_columns.retain(|name| name != column);
    })
}

pub(crate) fn forget_check(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    check: &str,
) -> SqlResult<()> {
    change(writer, table, &|record| {
        record.local_checks.retain(|name| name != check);
        record.checks_not_inherited.retain(|name| name != check);
    })
}

/// The tables below `table` in the order PostgreSQL reads them: one level after another, the
/// oldest table of a level first, each table once.
pub(crate) fn members_below(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    table: &str,
) -> SqlResult<Vec<String>> {
    let catalog = catalog(reader, tables)?;
    if !catalog.has_children(table) {
        return Ok(Vec::new());
    }
    let mut seen: HashSet<String> = HashSet::from([table.to_owned()]);
    let mut found = Vec::new();
    let mut pending: VecDeque<String> = VecDeque::from([table.to_owned()]);
    while let Some(next) = pending.pop_front() {
        let mut children = Vec::new();
        for child in catalog.children_of(&next) {
            if let Some(definition) = tables.table(reader, child)? {
                children.push((definition.id, child.to_owned()));
            }
        }
        children.sort_unstable();
        for (_, child) in children {
            if seen.insert(child.clone()) {
                found.push(child.clone());
                pending.push_back(child);
            }
        }
    }
    Ok(found)
}

fn comparable(text: &str) -> String {
    let mut text: String = text.split_whitespace().collect();
    while let Some(inner) = without_outer_parentheses(&text) {
        text = inner.to_owned();
    }
    text
}

fn without_outer_parentheses(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0usize;
    for character in inner.chars() {
        match character {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    (depth == 0).then_some(inner)
}

pub(crate) fn same_expression(left: &str, right: &str) -> bool {
    left == right || comparable(left) == comparable(right)
}

pub(crate) fn same_check(left: &CheckConstraint, right: &CheckConstraint) -> bool {
    left.dialect == right.dialect && same_expression(&left.expression, &right.expression)
}

fn error_at(state: SqlState, message: String, position: usize) -> SqlError {
    SqlError::new(state, message).at(position)
}

pub(crate) fn inherited_twice(parent: &str, position: usize) -> SqlError {
    error_at(
        SqlState::DUPLICATE_TABLE,
        format!(
            "relation \"{}\" would be inherited from more than once",
            crate::schemas::base_name(parent)
        ),
        position,
    )
}

pub(crate) fn refuse_as_parent(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    parent: &TableDefinition,
    child: &str,
    position: usize,
) -> SqlResult<()> {
    let shown = crate::schemas::base_name(&parent.name);
    let partitions = crate::partitions::catalog(reader, tables)?;
    let refusal = if partitions.key_of(&parent.name).is_some() {
        format!("cannot inherit from partitioned table \"{shown}\"")
    } else if partitions.parent_of(&parent.name).is_some() {
        format!("cannot inherit from partition \"{shown}\"")
    } else if crate::temporary::is_temporary_name(&parent.name)
        && !crate::temporary::is_temporary_name(child)
    {
        format!("cannot inherit from temporary relation \"{shown}\"")
    } else {
        return Ok(());
    };
    Err(error_at(SqlState::WRONG_OBJECT_TYPE, refusal, position))
}

/// The tables a `DROP TABLE` of `names` drops when some have child tables that are not listed: the
/// children go first with `CASCADE`, and are an error without it. `None` when `names` is all.
pub(crate) fn with_children(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    names: &[Name],
    cascade: bool,
    notices: &mut Vec<String>,
) -> SqlResult<Option<Vec<Name>>> {
    let catalog = catalog(reader, tables)?;
    if !names.iter().any(|name| catalog.has_children(&name.text)) {
        return Ok(None);
    }
    let mut every: Vec<Name> = Vec::with_capacity(names.len());
    for name in names {
        for child in members_below(reader, tables, &name.text)?.into_iter().rev() {
            if names.iter().chain(&every).any(|known| known.text == child) {
                continue;
            }
            let (table, parent) = (
                crate::schemas::base_name(&child),
                crate::schemas::base_name(&name.text),
            );
            if !cascade {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop table {parent} because other objects depend on it"),
                )
                .with_detail(format!("table {table} depends on table {parent}"))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            notices.push(format!("NOTICE:  drop cascades to table {table}"));
            every.push(Name {
                text: child,
                position: name.position,
            });
        }
        every.push(name.clone());
    }
    Ok(Some(every))
}

/// Refuses `child` as a child table or partition of `parent` unless it has every column and
/// every inherited check of `parent`, as PostgreSQL requires. `kept_back` and `child_kept_back`
/// name each table's `NO INHERIT` checks.
pub(crate) fn require_matching_child(
    parent: &TableDefinition,
    kept_back: &[String],
    child: &TableDefinition,
    child_kept_back: &[String],
    position: usize,
) -> SqlResult<()> {
    let shown = crate::schemas::base_name(&child.name);
    let mismatch = |message: String| error_at(SqlState::DATATYPE_MISMATCH, message, position);
    let conflicts = |name: &str, kind: &str| {
        error_at(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("constraint \"{name}\" conflicts with {kind} constraint on child table \"{shown}\""),
            position,
        )
    };
    for (index, column) in parent.columns.iter().enumerate() {
        let name = &column.name;
        let Some(at) = child.column_index(name) else {
            return Err(mismatch(format!("child table is missing column \"{name}\"")));
        };
        if child.columns[at].sql_type != column.sql_type {
            return Err(mismatch(format!(
                "child table \"{shown}\" has different type for column \"{name}\""
            )));
        }
        if parent.passes_on_not_null(index) {
            if !child.columns[at].not_null {
                return Err(mismatch(format!(
                    "column \"{name}\" in child table \"{shown}\" must be marked NOT NULL"
                )));
            }
            let own = child.not_null_name(at).unwrap_or_default();
            if !child.passes_on_not_null(at) {
                return Err(conflicts(&own, "non-inherited"));
            }
            if parent.never_null(index) && !child.never_null(at) {
                return Err(conflicts(&own, "NOT VALID"));
            }
        }
        if parent.is_generated_column(index) != child.is_generated_column(at) {
            return Err(mismatch(format!(
                "column \"{name}\" in child table must {}be a generated column",
                if parent.is_generated_column(index) {
                    ""
                } else {
                    "not "
                }
            )));
        }
    }
    for check in parent
        .checks
        .iter()
        .filter(|check| !kept_back.contains(&check.name))
    {
        let name = &check.name;
        let Some(found) = child.checks.iter().find(|known| known.name == *name) else {
            return Err(mismatch(format!(
                "child table is missing constraint \"{name}\""
            )));
        };
        if !same_check(check, found) {
            return Err(mismatch(format!(
                "child table \"{shown}\" has different definition for check constraint \"{name}\""
            )));
        }
        let conflict = if child_kept_back.contains(name) {
            "non-inherited"
        } else if parent.is_enforced(name) && !child.is_enforced(name) {
            "NOT ENFORCED"
        } else if parent.is_validated(name) && !child.is_validated(name) {
            "NOT VALID"
        } else {
            continue;
        };
        return Err(conflicts(name, conflict));
    }
    Ok(())
}

/// Gives a counted column of `parent` a sequence of its own, so that the tables that inherit the
/// column draw from the same numbers.
pub(crate) fn share_counted_column(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &str,
    position: usize,
) -> SqlResult<()> {
    let Some(table) = tables.table(writer, parent)? else {
        return Ok(());
    };
    let Some(index) = table.auto_increment_column() else {
        return Ok(());
    };
    let generation = table.identity_of(index);
    if generation == Some(IdentityGeneration::Always) {
        return Ok(());
    }
    let seed = table.identity_seed();
    let partitions = crate::partitions::load(writer)?;
    let next = crate::partition_dml::next_identity_value(writer, &partitions, &table)?;
    let column = Name {
        text: table.columns[index].name.clone(),
        position,
    };
    let sequence = Name {
        text: crate::alter::serial_sequence_name(writer, parent, &column.text)?,
        position,
    };
    crate::alter::attach_owned_sequence(
        writer,
        tables,
        parent,
        crate::alter::OwnedSequence {
            column: &column,
            sequence: Some(&sequence),
            options: &crate::ast::SequenceOptions {
                start: Some(seed.seed),
                increment: Some(seed.increment),
                ..crate::ast::SequenceOptions::default()
            },
            identity: Some(IdentityGeneration::ByDefault),
        },
        Dialect::PostgreSql,
    )?;
    crate::sequences::forget_identity_mark(writer, table.id)?;
    if let Some(next) = next {
        crate::sequences::alter_sequence(
            writer,
            tables,
            &crate::ast::AlterSequence {
                name: sequence,
                if_exists: false,
                options: crate::ast::SequenceOptions {
                    restart: Some(Some(next)),
                    ..crate::ast::SequenceOptions::default()
                },
                rename: None,
            },
            Dialect::PostgreSql,
        )?;
    }
    Ok(())
}

pub(crate) fn inherited_column(
    parent: &TableDefinition,
    index: usize,
    position: usize,
) -> SqlResult<ColumnDefinition> {
    let mut column = crate::partition_ddl::copied_column(parent, index, position)?;
    if parent.identity_of(index) == Some(IdentityGeneration::Always) {
        column.default = None;
    }
    if !parent.passes_on_not_null(index) {
        column.not_null = false;
        column.constraints.clear();
    }
    Ok(column)
}

pub(crate) fn inherited_check(check: &CheckConstraint, position: usize) -> ConstraintSpec {
    ConstraintSpec {
        name: Some(Name {
            text: check.name.clone(),
            position,
        }),
        kind: ConstraintKind::Check {
            expr: crate::foreign_expressions::carrier(check.dialect, &check.expression, position),
            text: check.expression.clone(),
        },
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
    }
}

fn type_name(column: &ColumnDefinition) -> String {
    column.sql_type.name()
}

fn type_conflict(column: &ColumnDefinition, other: &ColumnDefinition, inherited: bool) -> SqlError {
    error_at(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "{}column \"{}\" has a type conflict",
            if inherited { "inherited " } else { "" },
            column.name.text
        ),
        other.name.position,
    )
    .with_detail(format!("{} versus {}", type_name(column), type_name(other)))
}

struct Merged {
    column: ColumnDefinition,
    default_conflicts: bool,
    declared: bool,
}

fn same_default(left: &ColumnDefinition, right: &ColumnDefinition) -> bool {
    match (&left.default, &right.default) {
        (Some((_, left_text)), Some((_, right_text))) => {
            left.default_dialect == right.default_dialect
                && same_expression(left_text, right_text)
        }
        (None, None) => true,
        _ => false,
    }
}

fn same_generation(left: &ColumnDefinition, right: &ColumnDefinition) -> bool {
    match (&left.generated, &right.generated) {
        (Some(left), Some(right)) => {
            left.stored == right.stored && same_expression(&left.text, &right.text)
        }
        (None, None) => true,
        _ => false,
    }
}

fn merge_parent_column(
    merged: &mut Vec<Merged>,
    column: ColumnDefinition,
    notices: &mut Vec<String>,
) -> SqlResult<()> {
    let Some(known) = merged
        .iter_mut()
        .find(|known| known.column.name.text == column.name.text)
    else {
        merged.push(Merged {
            column,
            default_conflicts: false,
            declared: false,
        });
        return Ok(());
    };
    notices.push(format!(
        "NOTICE:  merging multiple inherited definitions of column \"{}\"",
        column.name.text
    ));
    if known.column.sql_type != column.sql_type {
        return Err(type_conflict(&known.column, &column, true));
    }
    if known.column.generated.is_some() != column.generated.is_some() {
        return Err(error_at(
            SqlState::DATATYPE_MISMATCH,
            format!(
                "inherited column \"{}\" has a generation conflict",
                column.name.text
            ),
            column.name.position,
        ));
    }
    known.column.not_null |= column.not_null;
    if known.column.constraints.is_empty() {
        known.column.constraints = column.constraints;
    }
    if known.column.default.is_none() && column.default.is_some() {
        known.column.default = column.default;
        known.column.default_dialect = column.default_dialect;
    } else if (column.default.is_some() && !same_default(&known.column, &column))
        || !same_generation(&known.column, &column)
    {
        known.default_conflicts = true;
    }
    Ok(())
}

fn merge_declared_column(
    merged: &mut Vec<Merged>,
    declared: &ColumnDefinition,
    position: usize,
    notices: &mut Vec<String>,
) -> SqlResult<()> {
    let Some(at) = merged
        .iter()
        .position(|known| known.column.name.text == declared.name.text)
    else {
        merged.push(Merged {
            column: declared.clone(),
            default_conflicts: false,
            declared: false,
        });
        return Ok(());
    };
    let name = &declared.name.text;
    if merged[at].declared {
        return Err(error_at(
            SqlState::DUPLICATE_COLUMN,
            format!("column \"{name}\" specified more than once"),
            declared.name.position,
        ));
    }
    if at == position {
        notices.push(format!(
            "NOTICE:  merging column \"{name}\" with inherited definition"
        ));
    } else {
        notices.push(format!(
            "NOTICE:  moving and merging column \"{name}\" with inherited definition"
        ));
    }
    let known = &mut merged[at];
    if known.column.sql_type != declared.sql_type {
        return Err(type_conflict(&known.column, declared, false));
    }
    let numbered = declared.auto_increment || declared.sequence_identity.is_some();
    if known.column.generated.is_some() {
        if declared.default.is_some() {
            return Err(error_at(
                SqlState::INVALID_COLUMN_DEFINITION,
                format!("column \"{name}\" inherits from generated column but specifies default"),
                declared.name.position,
            ));
        }
        if numbered {
            return Err(error_at(
                SqlState::INVALID_COLUMN_DEFINITION,
                format!("column \"{name}\" inherits from generated column but specifies identity"),
                declared.name.position,
            ));
        }
    } else if declared.generated.is_some() {
        return Err(error_at(
            SqlState::INVALID_COLUMN_DEFINITION,
            format!("child column \"{name}\" specifies generation expression"),
            declared.name.position,
        )
        .with_hint("A child table column cannot be generated unless its parent column is."));
    }
    let mut column = declared.clone();
    column.not_null |= known.column.not_null;
    column.constraints.append(&mut known.column.constraints);
    if column.default.is_some() || column.generated.is_some() || numbered {
        known.default_conflicts = false;
    } else {
        column.default = known.column.default.take();
        column.default_dialect = known.column.default_dialect;
        column.generated = known.column.generated.take();
    }
    known.column = column;
    known.declared = true;
    Ok(())
}

pub(crate) fn concerns(create: &CreateTable) -> bool {
    !create.inherits.is_empty()
        || create.of_type.is_some()
        || create
            .columns
            .iter()
            .flat_map(|column| &column.constraints)
            .chain(&create.constraints)
            .any(|spec| spec.no_inherit)
}

struct Parents {
    names: Vec<String>,
    columns: Vec<Merged>,
    checks: Vec<CheckConstraint>,
    /// The checks that no parent enforces.
    unenforced: Vec<String>,
}

fn read_parents(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateTable,
    notices: &mut Vec<String>,
) -> SqlResult<Parents> {
    let mut parents = Parents {
        names: Vec::new(),
        columns: Vec::new(),
        checks: Vec::new(),
        unenforced: Vec::new(),
    };
    for written in &create.inherits {
        let position = written.position;
        let name = Name {
            text: crate::schemas::resolve_relation(writer, &written.text)?,
            position,
        };
        let parent = tables.require(writer, &name)?;
        if parents.names.contains(&parent.name) {
            return Err(inherited_twice(&parent.name, position));
        }
        refuse_as_parent(writer, tables, &parent, &create.name.text, position)?;
        share_counted_column(writer, tables, &parent.name, position)?;
        let parent = tables.require(writer, &name)?;
        for index in 0..parent.columns.len() {
            let column = inherited_column(&parent, index, position)?;
            merge_parent_column(&mut parents.columns, column, notices)?;
        }
        let kept_back = stored(writer, &parent.name)?.checks_not_inherited;
        for check in &parent.checks {
            if kept_back.contains(&check.name) {
                continue;
            }
            match parents.checks.iter().find(|known| known.name == check.name) {
                None => {
                    parents.checks.push(check.clone());
                    if !parent.is_enforced(&check.name) {
                        parents.unenforced.push(check.name.clone());
                    }
                }
                Some(known) if same_check(known, check) => {
                    if parent.is_enforced(&check.name) {
                        parents.unenforced.retain(|name| *name != check.name);
                    }
                }
                Some(_) => {
                    return Err(error_at(
                        SqlState::DUPLICATE_OBJECT,
                        format!(
                            "check constraint name \"{}\" appears multiple times but with different expressions",
                            check.name
                        ),
                        position,
                    ));
                }
            }
        }
        parents.names.push(parent.name.clone());
    }
    Ok(parents)
}

pub(crate) fn create_table(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateTable,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let mut plain = create.clone();
    plain.inherits = Vec::new();
    plain.of_type = None;
    let mut written: Vec<ConstraintSpec> = plain
        .columns
        .iter_mut()
        .flat_map(|column| std::mem::take(&mut column.constraints))
        .collect();
    written.append(&mut plain.constraints);
    let mut kept_back = Vec::new();
    for spec in &mut written {
        if !spec.no_inherit {
            continue;
        }
        let is_not_null = crate::not_null_constraints::column_of(spec).is_some();
        if create.partition_by.is_some() && is_not_null {
            return Err(not_null_of_partitions(spec.position));
        }
        if is_not_null {
            continue;
        }
        if create.partition_by.is_some() {
            return Err(error_at(
                SqlState::INVALID_TABLE_DEFINITION,
                format!(
                    "cannot add NO INHERIT constraint to partitioned table \"{}\"",
                    crate::schemas::base_name(&create.name.text)
                ),
                spec.position,
            ));
        }
        spec.no_inherit = false;
        kept_back.push(spec.clone());
    }
    if crate::sequences::relation_exists(writer, &create.name.text)? {
        plain.constraints = written;
        return execute::create_table(writer, tables, &plain, dialect);
    }
    if !create.inherits.is_empty() && create.partition_by.is_some() {
        return Err(error_at(
            SqlState::INVALID_TABLE_DEFINITION,
            "cannot create partitioned table as inheritance child".to_owned(),
            create.name.position,
        ));
    }
    let mut notices = Vec::new();
    let mut parents = read_parents(writer, tables, create, &mut notices)?;
    let mut record = InheritanceRecord {
        parents: parents.names,
        of_type: create.of_type,
        ..InheritanceRecord::default()
    };
    let columns = std::mem::take(&mut plain.columns);
    if !record.parents.is_empty() {
        for (position, declared) in columns.iter().enumerate() {
            merge_declared_column(&mut parents.columns, declared, position, &mut notices)?;
        }
        for merged in &parents.columns {
            if merged.default_conflicts {
                return Err(error_at(
                    SqlState::INVALID_COLUMN_DEFINITION,
                    format!(
                        "column \"{}\" inherits conflicting default values",
                        merged.column.name.text
                    ),
                    merged.column.name.position,
                )
                .with_hint("To resolve the conflict, specify a default explicitly."));
            }
            if merged.declared {
                record.mark_column_local(&merged.column.name.text);
            }
        }
        plain.columns = parents
            .columns
            .into_iter()
            .map(|merged| merged.column)
            .collect();
    } else {
        plain.columns = columns;
    }
    let mut constraints: Vec<ConstraintSpec> = parents
        .checks
        .iter()
        .map(|check| ConstraintSpec {
            not_enforced: parents.unenforced.contains(&check.name),
            ..inherited_check(check, create.name.position)
        })
        .collect();
    for spec in written {
        if let Some(on) = crate::not_null_constraints::column_of(&spec)
            && let Some(column) = plain.columns.iter_mut().find(|column| column.name.text == on.text)
            && !column.constraints.is_empty()
        {
            if spec.no_inherit {
                return Err(not_null_already_inherited(on, spec.position));
            }
            if spec.name.is_some() {
                column.constraints = vec![spec];
            }
            continue;
        }
        let inherited = match (&spec.name, &spec.kind) {
            (Some(name), ConstraintKind::Check { text, .. }) => parents
                .checks
                .iter()
                .find(|check| check.name == name.text)
                .map(|check| (name, same_expression(&check.expression, text))),
            _ => None,
        };
        let Some((name, same)) = inherited else {
            constraints.push(spec);
            continue;
        };
        if kept_back.contains(&spec) {
            return Err(conflicting_check(&name.text, "inherited", &create.name.text)
                .at(name.position));
        }
        if !same {
            constraints.push(spec);
            continue;
        }
        let is_unenforced = parents.unenforced.contains(&name.text);
        if spec.not_enforced && !is_unenforced {
            return Err(conflicting_check(&name.text, "NOT ENFORCED", &create.name.text)
                .at(name.position));
        }
        if let Some(inherited) = constraints
            .iter_mut()
            .find(|known| known.name.as_ref().is_some_and(|known| known.text == name.text))
        {
            inherited.not_enforced = spec.not_enforced;
        }
        notices.push(format!(
            "NOTICE:  merging constraint \"{}\" with inherited definition",
            name.text
        ));
        record.mark_check_local(&name.text);
    }
    plain.constraints = constraints;
    let mut result = execute::create_table(writer, tables, &plain, dialect)?;
    let created = tables.require(writer, &create.name)?;
    for spec in &kept_back {
        let ConstraintKind::Check { text, .. } = &spec.kind else {
            continue;
        };
        let found = created.checks.iter().find(|check| match &spec.name {
            Some(name) => check.name == name.text,
            None => {
                check.expression == *text
                    && !parents.checks.iter().any(|known| known.name == check.name)
                    && !record.checks_not_inherited.contains(&check.name)
            }
        });
        if let Some(check) = found {
            mark(&mut record.checks_not_inherited, &check.name);
        }
    }
    save(writer, &created.name, &record)?;
    for notice in notices {
        result = result.with_notice(notice);
    }
    Ok(result)
}

/// Refuses a `NOT NULL ... NO INHERIT` of a column whose parents pass one on.
pub(crate) fn not_null_already_inherited(column: &Name, position: usize) -> SqlError {
    error_at(
        SqlState::DATATYPE_MISMATCH,
        format!("cannot define not-null constraint on column \"{}\" with NO INHERIT", column.text),
        position,
    )
    .with_detail("The column has an inherited not-null constraint.")
}

pub(crate) fn not_null_of_partitions(position: usize) -> SqlError {
    error_at(
        SqlState::FEATURE_NOT_SUPPORTED,
        "not-null constraints on partitioned tables cannot be NO INHERIT".to_owned(),
        position,
    )
}

pub(crate) fn conflicting_check(check: &str, with: &str, table: &str) -> SqlError {
    SqlError::new(
        SqlState::DUPLICATE_OBJECT,
        format!(
            "constraint \"{check}\" conflicts with {with} constraint on relation \"{}\"",
            crate::schemas::base_name(table)
        ),
    )
}
