use super::oids::{self, BuiltinType};
use super::snapshot::{
    CatalogSnapshot, CompositeClass, ConstraintEntry, ConstraintSource, IndexSource, RelationEntry,
    RelationKind, RelationSource, RoutineEntry,
};
use super::{CatalogRelation, deparse, routines};
use crate::arrays::{ArrayElement, ArrayValue};
use crate::ast::ReferentialAction;
use crate::encoding::{
    Column, CommentKind, IdentityGeneration, IndexDefinition, IndexMethod, SortOptions,
    TableDefinition,
};
use crate::error::SqlResult;
use crate::memory::WorkMemory;
use crate::session::OutputColumn;
use crate::set_returning::GeneratedRows;
use crate::store::KeyValueRead;
use crate::triggers::{
    TriggerAction, TriggerDefinition, TriggerEvent, TriggerLevel, TriggerTiming,
};
use crate::types::{SqlType, Value};
use std::collections::HashSet;

const PG_CLASS: u32 = 1259;
const PG_CONSTRAINT: u32 = 2606;
const PG_NAMESPACE: u32 = 2615;
const HASH: u32 = 405;
const GIST: u32 = 783;
const GIN: u32 = 2742;
const SPGIST: u32 = 4000;
const BRIN: u32 = 3580;
const BLOOM: u32 = 0x5E00_0000;
const INDOPTION_DESC: i64 = 1;
const INDOPTION_NULLS_FIRST: i64 = 2;

pub(crate) fn generated_rows(
    reader: &dyn KeyValueRead,
    relation: CatalogRelation,
    columns_only: bool,
) -> SqlResult<GeneratedRows> {
    let mut columns: Vec<OutputColumn> = relation
        .columns()
        .iter()
        .map(|column| OutputColumn {
            name: column.name.to_owned(),
            sql_type: Some(column.sql_type),
        })
        .collect();
    let table_oid = has_table_oid(relation).then(|| relation.oid());
    if table_oid.is_some() {
        columns.push(OutputColumn {
            name: crate::temp_tables::TABLE_OID_COLUMN.to_owned(),
            sql_type: Some(SqlType::Catalog(super::CatalogType::Oid)),
        });
    }
    if columns_only {
        return Ok(GeneratedRows::empty(columns));
    }
    let snapshot = super::snapshot::snapshot_for(reader)?;
    let built = snapshot.rows(relation)?;
    let mut charge = WorkMemory::new();
    let mut rows = Vec::with_capacity(built.len());
    for row in built.iter() {
        let mut row = row.clone();
        if let Some(table_oid) = table_oid {
            row.push(Value::Oid(table_oid));
        }
        charge.charge_row(&row)?;
        rows.push(row);
    }
    Ok(GeneratedRows {
        columns,
        rows,
        charge,
    })
}

fn has_table_oid(relation: CatalogRelation) -> bool {
    !relation.is_view()
        && (matches!(
            relation,
            CatalogRelation::Monitoring(_) | CatalogRelation::Server(_)
        ) || CatalogRelation::IN_PG_CATALOG.contains(&relation))
}

struct Row {
    relation: CatalogRelation,
    values: Vec<Value>,
}

impl Row {
    fn new(relation: CatalogRelation) -> Self {
        Self {
            relation,
            values: vec![Value::Null; relation.columns().len()],
        }
    }

    fn set(mut self, name: &str, value: Value) -> Self {
        if let Some(at) = self.relation.column_named(name)
            && let Some(slot) = self.values.get_mut(at)
        {
            *slot = value;
        }
        self
    }

    fn done(self) -> Vec<Value> {
        self.values
    }
}

pub(super) fn oid(value: u32) -> Value {
    Value::Oid(value)
}

pub(super) fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

pub(super) fn flag(value: bool) -> Value {
    Value::Boolean(value)
}

pub(super) fn small(value: i64) -> Value {
    Value::SmallInt(i16::try_from(value).unwrap_or(i16::MAX))
}

pub(super) fn int(value: i64) -> Value {
    Value::Integer(i32::try_from(value).unwrap_or(i32::MAX))
}

pub(super) fn vector(element: ArrayElement, items: Vec<Value>) -> Value {
    Value::Array(Box::new(ArrayValue {
        element,
        lower_bound: 0,
        items,
    }))
}

fn smallints(items: &[usize]) -> Value {
    Value::Array(Box::new(ArrayValue::new(
        ArrayElement::SmallInt,
        items.iter().map(|at| small(*at as i64 + 1)).collect(),
    )))
}

pub(super) fn regproc_none() -> Value {
    regproc(0, "-")
}

pub(super) fn regproc(function: u32, name: &str) -> Value {
    Value::Reg(Box::new(super::RegValue {
        kind: super::RegKind::Proc,
        oid: function,
        name: name.to_owned(),
    }))
}

struct TypeFacts {
    oid: u32,
    modifier: i32,
    length: i16,
    by_value: bool,
    align: char,
    storage: char,
    collation: u32,
}

fn facts(sql_type: SqlType) -> TypeFacts {
    let type_oid = oids::type_oid(sql_type);
    let builtin: Option<&BuiltinType> = oids::builtin_type(type_oid);
    TypeFacts {
        oid: type_oid,
        modifier: oids::type_modifier(sql_type),
        length: builtin.map_or(-1, |found| found.length),
        by_value: builtin.is_some_and(|found| found.by_value),
        align: builtin.map_or('i', |found| found.align),
        storage: builtin.map_or('x', |found| found.storage),
        collation: builtin.map_or(0, |found| found.collation),
    }
}

pub(crate) fn build(
    snapshot: &CatalogSnapshot,
    relation: CatalogRelation,
) -> SqlResult<Vec<Vec<Value>>> {
    Ok(match relation {
        CatalogRelation::Class => class_rows(snapshot),
        CatalogRelation::Attribute => attribute_rows(snapshot),
        CatalogRelation::Type => type_rows(snapshot),
        CatalogRelation::Namespace => namespace_rows(snapshot),
        CatalogRelation::Index => index_rows(snapshot),
        CatalogRelation::Constraint => {
            let mut rows = constraint_rows(snapshot);
            rows.extend(domain_constraint_rows(snapshot));
            rows.extend(trigger_constraint_rows(snapshot));
            rows
        }
        CatalogRelation::AttrDef => attrdef_rows(snapshot),
        CatalogRelation::Description => description_rows(snapshot),
        CatalogRelation::Database => database_rows(snapshot),
        CatalogRelation::Roles => role_rows(snapshot),
        CatalogRelation::Am => am_rows(snapshot),
        CatalogRelation::Collation => collation_rows(snapshot),
        CatalogRelation::Sequence => sequence_rows(snapshot),
        CatalogRelation::Depend => depend_rows(snapshot),
        CatalogRelation::Tablespace => tablespace_rows(snapshot),
        CatalogRelation::SecLabel => seclabel_rows(snapshot, false),
        CatalogRelation::SecLabels => seclabel_rows(snapshot, true),
        CatalogRelation::Trigger => trigger_rows(snapshot),
        CatalogRelation::Inherits => inherits_rows(snapshot),
        CatalogRelation::Policy => super::policies::policy_rows(snapshot)?,
        CatalogRelation::Publication => publication_rows(snapshot),
        CatalogRelation::LargeObject => large_object_rows(snapshot),
        CatalogRelation::LargeObjectMetadata => large_object_metadata_rows(snapshot),
        CatalogRelation::PublicationRel => publication_rel_rows(snapshot),
        CatalogRelation::StatisticExt => statistic_ext_rows(snapshot),
        CatalogRelation::PublicationNamespace => Vec::new(),
        CatalogRelation::Rewrite => rewrite_rows(snapshot),
        CatalogRelation::AuthMembers => super::server_relations::membership_rows(snapshot),
        CatalogRelation::Opclass => {
            let mut rows = super::operator_families::class_rows();
            rows.extend(operator_class_rows(snapshot));
            rows
        }
        CatalogRelation::Rules => rule_rows(snapshot),
        CatalogRelation::BufferCache => buffer_cache_rows(),
        CatalogRelation::Enum => enum_rows(snapshot),
        CatalogRelation::Range => range_rows(snapshot),
        CatalogRelation::Proc => proc_rows(snapshot),
        CatalogRelation::Language => language_rows(),
        CatalogRelation::Settings => setting_rows(snapshot),
        CatalogRelation::DbRoleSetting => db_role_setting_rows(snapshot),
        CatalogRelation::TimezoneNames => time_zone_name_rows(),
        CatalogRelation::TimezoneAbbrevs => time_zone_abbreviation_rows(),
        CatalogRelation::Information(relation) => {
            crate::information_schema::rows(snapshot, relation)
        }
        CatalogRelation::SqlServer(relation) => crate::sqlserver_catalog::rows(snapshot, relation),
        CatalogRelation::Oracle(relation) => crate::oracle_dictionary::rows(snapshot, relation),
        CatalogRelation::Monitoring(super::monitoring::MonitoringRelation::Policies) => {
            super::policies::policies_view_rows(snapshot)?
        }
        CatalogRelation::Monitoring(relation) => super::monitoring::rows(snapshot, relation),
        CatalogRelation::MySql(relation) => crate::mysql_catalog::rows(snapshot, relation),
        CatalogRelation::Server(relation) => super::server_relations::rows(snapshot, relation)?,
    })
}

fn referenced_tables(snapshot: &CatalogSnapshot) -> HashSet<String> {
    snapshot
        .relations
        .iter()
        .filter_map(|entry| entry.table())
        .flat_map(|table| table.foreign_keys.iter().map(|key| key.parent.clone()))
        .collect()
}

pub(crate) fn index_columns(table: &TableDefinition, index: IndexSource) -> &[usize] {
    match index {
        IndexSource::Primary => &table.primary_key,
        IndexSource::Secondary(at) => table
            .indexes
            .get(at)
            .map_or(&[][..], |found| found.columns.as_slice()),
    }
}

/// The index's own columns, in order: its keys, expressions included, then the columns `INCLUDE`
/// names.
pub(crate) fn index_parts(table: &TableDefinition, index: IndexSource) -> Vec<&Column> {
    let found = match index {
        IndexSource::Primary => None,
        IndexSource::Secondary(at) => table.indexes.get(at),
    };
    match found {
        Some(found) => (0..found.columns.len())
            .filter_map(|position| found.key_column(table, position))
            .chain(
                found
                    .computed
                    .included
                    .iter()
                    .filter_map(|&column| table.columns.get(column)),
            )
            .collect(),
        None => index_columns(table, index)
            .iter()
            .filter_map(|&column| table.columns.get(column))
            .collect(),
    }
}

/// The columns an index is on, as the catalogs number them: from one, and zero for an
/// expression.
fn key_numbers(index: &IndexDefinition) -> Vec<Value> {
    index
        .columns
        .iter()
        .enumerate()
        .map(|(position, &column)| {
            small(if index.expression_at(position).is_some() {
                0
            } else {
                column as i64 + 1
            })
        })
        .collect()
}

pub(crate) fn index_nulls_not_distinct(table: &TableDefinition, index: IndexSource) -> bool {
    match index {
        IndexSource::Primary => false,
        IndexSource::Secondary(at) => table
            .indexes
            .get(at)
            .is_some_and(|found| found.nulls_not_distinct),
    }
}

pub(crate) fn index_is_unique(table: &TableDefinition, index: IndexSource) -> bool {
    match index {
        IndexSource::Primary => true,
        IndexSource::Secondary(at) => table
            .indexes
            .get(at)
            .is_some_and(|found| found.unique || found.computed.without_overlaps),
    }
}

pub(crate) fn index_method(table: &TableDefinition, index: IndexSource) -> IndexMethod {
    match index {
        IndexSource::Primary => IndexMethod::BTree,
        IndexSource::Secondary(at) => table
            .indexes
            .get(at)
            .map_or(IndexMethod::BTree, |found| found.method),
    }
}

pub(crate) fn index_sort_options(table: &TableDefinition, index: IndexSource) -> SortOptions {
    match index {
        IndexSource::Primary => SortOptions::default(),
        IndexSource::Secondary(at) => table
            .indexes
            .get(at)
            .map_or(SortOptions::default(), |found| found.sort_options),
    }
}

fn access_method_oid(method: IndexMethod) -> u32 {
    match method {
        IndexMethod::BTree => oids::BTREE,
        IndexMethod::Hash => HASH,
        IndexMethod::Gist => GIST,
        IndexMethod::Gin => GIN,
        IndexMethod::SpGist => SPGIST,
        IndexMethod::Brin => BRIN,
        IndexMethod::Bloom => BLOOM,
    }
}

fn identity_code(generation: Option<IdentityGeneration>) -> &'static str {
    match generation {
        Some(IdentityGeneration::Always) => "a",
        Some(IdentityGeneration::ByDefault | IdentityGeneration::ByDefaultOnNull) => "d",
        None => "",
    }
}

fn table_oid(snapshot: &CatalogSnapshot, internal: &str) -> Option<u32> {
    snapshot
        .table_named(internal)
        .and_then(|at| snapshot.relations.get(at))
        .map(|entry| entry.oid)
}

fn index_attached_to_parent(
    snapshot: &CatalogSnapshot,
    owner: &TableDefinition,
    index: IndexSource,
) -> bool {
    let id = match index {
        IndexSource::Primary => crate::partitions::PRIMARY_KEY_LINK,
        IndexSource::Secondary(at) => match owner.indexes.get(at) {
            Some(definition) => definition.id,
            None => return false,
        },
    };
    snapshot
        .partitions
        .record(&owner.name)
        .is_some_and(|record| {
            record.parent.is_some() && record.index_links.iter().any(|link| link.index == id)
        })
}

fn index_oids(snapshot: &CatalogSnapshot) -> std::collections::HashMap<(&str, u32), u32> {
    let mut found = std::collections::HashMap::new();
    for entry in &snapshot.relations {
        let RelationSource::Index { table, index } = &entry.source else {
            continue;
        };
        let Some(owner) = snapshot
            .relations
            .get(*table)
            .and_then(|owner| owner.table())
        else {
            continue;
        };
        let id = match index {
            IndexSource::Primary => Some(crate::partitions::PRIMARY_KEY_LINK),
            IndexSource::Secondary(at) => owner.indexes.get(*at).map(|definition| definition.id),
        };
        if let Some(id) = id {
            found.insert((owner.name.as_str(), id), entry.oid);
        }
    }
    found
}

fn inherits_row(child: u32, parent: u32, position: usize) -> Vec<Value> {
    Row::new(CatalogRelation::Inherits)
        .set("inhrelid", oid(child))
        .set("inhparent", oid(parent))
        .set("inhseqno", int(position as i64))
        .set("inhdetachpending", flag(false))
        .done()
}

fn inherits_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows: Vec<Vec<Value>> = inheritance_pairs(snapshot)
        .into_iter()
        .map(|(child, parent)| inherits_row(child, parent, 1))
        .collect();
    for (child, record) in snapshot.inheritance.every() {
        let Some(child) = table_oid(snapshot, child) else {
            continue;
        };
        for (at, parent) in record.parents.iter().enumerate() {
            if let Some(parent) = table_oid(snapshot, parent) {
                rows.push(inherits_row(child, parent, at + 1));
            }
        }
    }
    rows
}

#[derive(Clone, Copy)]
struct Ancestry {
    parents: usize,
    local: bool,
}

impl Ancestry {
    const NONE: Self = Self {
        parents: 0,
        local: true,
    };
}

fn parent_tables<'s>(snapshot: &'s CatalogSnapshot, table: &str) -> Vec<&'s TableDefinition> {
    let partitioned = snapshot
        .partitions
        .parent_of(table)
        .map(|(parent, _)| parent);
    let inherited = snapshot
        .inheritance
        .parents_of(table)
        .iter()
        .map(String::as_str);
    partitioned
        .into_iter()
        .chain(inherited)
        .filter_map(|parent| snapshot.table_named(parent))
        .filter_map(|at| snapshot.relations.get(at))
        .filter_map(|entry| entry.table())
        .collect()
}

fn column_ancestry(
    snapshot: &CatalogSnapshot,
    parents: &[&TableDefinition],
    table: &str,
    column: &str,
) -> Ancestry {
    let holding = parents
        .iter()
        .filter(|parent| parent.column_index(column).is_some())
        .count();
    Ancestry {
        parents: holding,
        local: holding == 0
            || snapshot
                .inheritance
                .record(table)
                .is_some_and(|record| record.local_columns.iter().any(|name| name == column)),
    }
}

fn check_ancestry(
    snapshot: &CatalogSnapshot,
    table: &TableDefinition,
    check: &crate::encoding::CheckConstraint,
) -> Ancestry {
    let holding = parent_tables(snapshot, &table.name)
        .into_iter()
        .filter(|parent| {
            snapshot
                .inheritance
                .passes_on_check(&parent.name, &check.name)
                && parent.checks.iter().any(|known| {
                    known.name == check.name && crate::inheritance::same_check(known, check)
                })
        })
        .count();
    Ancestry {
        parents: holding,
        local: holding == 0
            || snapshot
                .inheritance
                .record(&table.name)
                .is_some_and(|record| record.local_checks.contains(&check.name)),
    }
}

fn not_null_ancestry(
    snapshot: &CatalogSnapshot,
    table: &TableDefinition,
    column: &str,
) -> Ancestry {
    let holding = parent_tables(snapshot, &table.name)
        .into_iter()
        .filter(|parent| {
            parent
                .column_index(column)
                .is_some_and(|at| parent.passes_on_not_null(at))
        })
        .count();
    Ancestry {
        parents: holding,
        local: holding == 0
            || snapshot
                .inheritance
                .record(&table.name)
                .is_some_and(|record| record.local_columns.iter().any(|name| name == column)),
    }
}

fn index_source(table: &TableDefinition, id: u32) -> Option<ConstraintSource> {
    if id == crate::partitions::PRIMARY_KEY_LINK {
        return Some(ConstraintSource::Primary);
    }
    table
        .indexes
        .iter()
        .enumerate()
        .find(|(_, index)| index.id == id)
        .map(|(at, index)| {
            if index.is_exclusion() && !index.computed.without_overlaps {
                ConstraintSource::Exclusion(at)
            } else {
                ConstraintSource::Unique(at)
            }
        })
}

/// The constraint of the partitioned table that `source` of its partition `table` came from.
fn parent_constraint(
    snapshot: &CatalogSnapshot,
    of_tables: &std::collections::HashMap<usize, Vec<&ConstraintEntry>>,
    table: &TableDefinition,
    source: ConstraintSource,
) -> Option<u32> {
    let (parent, _) = snapshot.partitions.parent_of(&table.name)?;
    let at = snapshot.table_named(parent)?;
    let definition = snapshot.relations.get(at)?.table()?;
    let wanted = match source {
        ConstraintSource::Check(_) | ConstraintSource::NotNull(_) => return None,
        ConstraintSource::Foreign(position) => {
            let key = table.foreign_keys.get(position)?;
            ConstraintSource::Foreign(definition.foreign_keys.iter().position(|known| {
                crate::alter::family::same_foreign_key(definition, known, table, key)
            })?)
        }
        ConstraintSource::Primary
        | ConstraintSource::Unique(_)
        | ConstraintSource::Exclusion(_) => {
            let id = match source {
                ConstraintSource::Unique(position) | ConstraintSource::Exclusion(position) => {
                    table.indexes.get(position)?.id
                }
                _ => crate::partitions::PRIMARY_KEY_LINK,
            };
            let (_, parent_index) = snapshot.partitions.parent_index_of(&table.name, id)?;
            index_source(definition, parent_index)?
        }
    };
    of_tables
        .get(&at)?
        .iter()
        .find(|entry| entry.source == wanted)
        .map(|entry| entry.oid)
}

pub(crate) fn inheritance_pairs(snapshot: &CatalogSnapshot) -> Vec<(u32, u32)> {
    let mut rows = Vec::new();
    let indexes = index_oids(snapshot);
    for (child, record) in snapshot.partitions.every() {
        let Some((parent, _)) = &record.parent else {
            continue;
        };
        for link in &record.index_links {
            if let (Some(child_index), Some(parent_index)) = (
                indexes.get(&(child, link.index)),
                indexes.get(&(parent.as_str(), link.parent_index)),
            ) {
                rows.push((*child_index, *parent_index));
            }
        }
        let (Some(child), Some(parent)) = (table_oid(snapshot, child), table_oid(snapshot, parent))
        else {
            continue;
        };
        rows.push((child, parent));
    }
    rows
}

pub(crate) fn is_partitioned_relation(snapshot: &CatalogSnapshot, oid: u32) -> bool {
    let Some(entry) = snapshot.relation(oid) else {
        return false;
    };
    match &entry.source {
        RelationSource::Table(table) => snapshot.partitions.key_of(&table.name).is_some(),
        RelationSource::Index { table, .. } => snapshot
            .relations
            .get(*table)
            .and_then(|owner| owner.table())
            .is_some_and(|owner| snapshot.partitions.key_of(&owner.name).is_some()),
        _ => false,
    }
}

pub(crate) fn partitioned_table_rows(snapshot: &CatalogSnapshot) -> Vec<(u32, &'static str, i64)> {
    snapshot
        .partitions
        .every()
        .filter_map(|(table, record)| {
            let key = record.key.as_ref()?;
            let strategy = match key.strategy {
                crate::partitions::PartitionStrategy::Range => "r",
                crate::partitions::PartitionStrategy::List => "l",
                crate::partitions::PartitionStrategy::Hash => "h",
            };
            Some((
                table_oid(snapshot, table)?,
                strategy,
                key.parts.len() as i64,
            ))
        })
        .collect()
}

pub(super) fn relation_owner(snapshot: &CatalogSnapshot, internal: &str) -> u32 {
    match crate::roles::owner_of(&snapshot.access, internal) {
        Ok(Some(owner)) => crate::roles::role_oid(&owner),
        _ => oids::SESSION_USER,
    }
}

/// The OID of the role that owns an object: the session's own user for one the server's owns.
pub(super) fn object_owner(
    snapshot: &CatalogSnapshot,
    kind: crate::roles::ObjectKind,
    internal: &str,
) -> u32 {
    match crate::roles::object_owner(&snapshot.access, kind, internal) {
        Ok(Some(owner)) => crate::roles::role_oid(&owner),
        _ => oids::SESSION_USER,
    }
}

fn view_options(view: &crate::encoding::ViewDefinition) -> Value {
    let shown = view.written_options();
    if shown.is_empty() {
        return Value::Null;
    }
    Value::Array(Box::new(ArrayValue::new(
        ArrayElement::Text,
        shown.into_iter().map(Value::Text).collect(),
    )))
}

fn class_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let referenced = referenced_tables(snapshot);
    let mut rows = Vec::with_capacity(snapshot.relations.len());
    for (at, entry) in snapshot.relations.iter().enumerate() {
        let mut kind = entry.kind.code();
        let natts;
        let mut has_index = false;
        let mut checks = 0;
        let mut has_triggers = false;
        let mut options = Value::Null;
        let mut has_rules = false;
        let mut am = 0;
        let mut replident = "n";
        let mut tuples: f32 = -1.0;
        let mut pages = 0;
        let mut file_node = entry.oid;
        let mut partition_bound = None;
        let mut index_is_partition = false;
        let mut has_subclass = entry
            .table()
            .is_some_and(|table| snapshot.inheritance.has_children(&table.name));
        let mut row_security = crate::row_security::RowSecuritySwitch::default();
        match &entry.source {
            RelationSource::Table(table) => {
                row_security = crate::row_security::switch_state(&snapshot.access, &entry.internal)
                    .unwrap_or_default();
                if snapshot.partitions.key_of(&table.name).is_some() {
                    kind = "p";
                    file_node = 0;
                    has_subclass = !snapshot.partitions.children_of(&table.name).is_empty();
                }
                if snapshot.materialized_query(entry).is_some() {
                    kind = "m";
                }
                partition_bound = snapshot.partition_bound_definition(table);
                if let Some(&rows) = snapshot.row_counts.get(&table.name) {
                    tuples = rows as f32;
                }
                natts = table.columns.len();
                has_index = !table.primary_key.is_empty() || !table.indexes.is_empty();
                checks = table.checks.len();
                has_triggers = !table.foreign_keys.is_empty()
                    || table.referenced
                    || referenced.contains(&table.name)
                    || snapshot.has_triggers(at);
                am = oids::HEAP;
                replident = "d";
            }
            RelationSource::View(view) => {
                natts = view.columns.len();
                options = view_options(view);
                file_node = 0;
                if snapshot.foreign_server_of(&entry.internal).is_some() {
                    kind = "f";
                } else {
                    has_rules = true;
                }
            }
            RelationSource::Sequence(_) => {
                natts = 3;
                tuples = 1.0;
                pages = 1;
            }
            RelationSource::Index { table, index } => {
                let owner = snapshot
                    .relations
                    .get(*table)
                    .and_then(|owner| owner.table());
                if owner.is_some_and(|owner| snapshot.partitions.key_of(&owner.name).is_some()) {
                    kind = "I";
                    file_node = 0;
                }
                index_is_partition =
                    owner.is_some_and(|owner| index_attached_to_parent(snapshot, owner, *index));
                natts = owner.map_or(0, |owner| index_parts(owner, *index).len());
                am = access_method_oid(
                    owner.map_or(IndexMethod::BTree, |owner| index_method(owner, *index)),
                );
                tuples = 0.0;
                pages = 1;
            }
            RelationSource::Catalog(relation) => {
                natts = relation.columns().len();
                if relation.is_view() {
                    kind = "v";
                    file_node = 0;
                } else {
                    am = oids::HEAP;
                    replident = "d";
                }
            }
        }
        rows.push(
            Row::new(CatalogRelation::Class)
                .set("oid", oid(entry.oid))
                .set("relname", text(&entry.name))
                .set("relnamespace", oid(entry.namespace))
                .set(
                    "reltype",
                    oid(snapshot.row_types.get(&at).copied().unwrap_or(0)),
                )
                .set(
                    "reloftype",
                    oid(snapshot
                        .inheritance
                        .record(&entry.internal)
                        .and_then(|record| record.of_type)
                        .unwrap_or(0)),
                )
                .set("relowner", oid(relation_owner(snapshot, &entry.internal)))
                .set("relam", oid(am))
                .set("relfilenode", oid(file_node))
                .set("reltablespace", oid(0))
                .set("relpages", int(pages))
                .set("reltuples", Value::Real(tuples))
                .set("relallvisible", int(0))
                .set("reltoastrelid", oid(0))
                .set("relhasindex", flag(has_index))
                .set("relisshared", flag(false))
                .set(
                    "relpersistence",
                    text(persistence(snapshot, &entry.internal)),
                )
                .set("relkind", text(kind))
                .set("relnatts", small(natts as i64))
                .set("relchecks", small(checks as i64))
                .set("relhasrules", flag(has_rules))
                .set("relhastriggers", flag(has_triggers))
                .set("relhassubclass", flag(has_subclass))
                .set("relrowsecurity", flag(row_security.enabled))
                .set("relforcerowsecurity", flag(row_security.forced))
                .set("relispopulated", flag(snapshot.is_populated(entry)))
                .set("relreplident", text(replident))
                .set(
                    "relispartition",
                    flag(partition_bound.is_some() || index_is_partition),
                )
                .set(
                    "relpartbound",
                    partition_bound.map_or(Value::Null, Value::Text),
                )
                .set("reloptions", options)
                .set("relrewrite", oid(0))
                .set("relfrozenxid", oid(crate::transaction_ids::frozen_id()))
                .set("relminmxid", oid(1))
                .set("relacl", table_acl(snapshot, &entry.internal))
                .done(),
        );
    }
    rows.extend(
        snapshot
            .composite_classes
            .iter()
            .map(|class| composite_class_row(snapshot, class)),
    );
    rows
}

fn persistence(snapshot: &CatalogSnapshot, relation: &str) -> &'static str {
    if crate::temporary::is_temporary_name(relation) {
        "t"
    } else if snapshot.unlogged.contains(relation) {
        "u"
    } else {
        "p"
    }
}

fn composite_attributes<'s>(
    snapshot: &'s CatalogSnapshot,
    type_oid: u32,
) -> &'s [crate::user_types::Attribute] {
    match snapshot
        .user_types
        .of_oid(type_oid)
        .map(|found| &found.body)
    {
        Some(crate::user_types::TypeBody::Composite(attributes)) => attributes,
        _ => &[],
    }
}

fn composite_class_row(snapshot: &CatalogSnapshot, class: &CompositeClass) -> Vec<Value> {
    let natts = composite_attributes(snapshot, class.type_oid).len();
    Row::new(CatalogRelation::Class)
        .set("oid", oid(class.class_oid))
        .set("relname", text(&class.name))
        .set("relnamespace", oid(class.namespace))
        .set("reltype", oid(class.type_oid))
        .set("reloftype", oid(0))
        .set("relowner", oid(oids::SESSION_USER))
        .set("relam", oid(0))
        .set("relfilenode", oid(0))
        .set("reltablespace", oid(0))
        .set("relpages", int(0))
        .set("reltuples", Value::Real(-1.0))
        .set("relallvisible", int(0))
        .set("reltoastrelid", oid(0))
        .set("relhasindex", flag(false))
        .set("relisshared", flag(false))
        .set("relpersistence", text("p"))
        .set("relkind", text("c"))
        .set("relnatts", small(natts as i64))
        .set("relchecks", small(0))
        .set("relhasrules", flag(false))
        .set("relhastriggers", flag(false))
        .set("relhassubclass", flag(false))
        .set("relrowsecurity", flag(false))
        .set("relforcerowsecurity", flag(false))
        .set("relispopulated", flag(true))
        .set("relreplident", text("n"))
        .set("relispartition", flag(false))
        .set("relpartbound", Value::Null)
        .set("relrewrite", oid(0))
        .set("relfrozenxid", oid(crate::transaction_ids::frozen_id()))
        .set("relminmxid", oid(1))
        .set("relacl", Value::Null)
        .done()
}

fn table_acl(snapshot: &CatalogSnapshot, internal: &str) -> Value {
    let owner = crate::roles::owner_of(&snapshot.access, internal)
        .ok()
        .flatten()
        .unwrap_or_else(|| snapshot.user.clone());
    let mut items: Vec<Value> = snapshot
        .grants
        .iter()
        .filter(|grant| grant.table == internal)
        .map(|grant| Value::Text(grant.acl_item(&owner)))
        .collect();
    if items.is_empty() {
        return Value::Null;
    }
    items.insert(0, Value::Text(crate::roles::owner_acl_item(&owner)));
    Value::Array(Box::new(ArrayValue::new(ArrayElement::AclItem, items)))
}

struct AttributeRow<'a> {
    relation: u32,
    name: &'a str,
    number: usize,
    sql_type: SqlType,
    not_null: bool,
    has_default: bool,
    identity: &'a str,
    generated: &'a str,
    ancestry: Ancestry,
    acl: Value,
}

fn attribute_row(attribute: AttributeRow<'_>) -> Vec<Value> {
    let facts = facts(attribute.sql_type);
    Row::new(CatalogRelation::Attribute)
        .set("attrelid", oid(attribute.relation))
        .set("attname", text(attribute.name))
        .set("atttypid", oid(facts.oid))
        .set("attlen", small(i64::from(facts.length)))
        .set("attnum", small(attribute.number as i64))
        .set("attcacheoff", int(-1))
        .set("atttypmod", int(i64::from(facts.modifier)))
        .set("attndims", small(0))
        .set("attbyval", flag(facts.by_value))
        .set("attalign", Value::Text(facts.align.to_string()))
        .set("attstorage", Value::Text(facts.storage.to_string()))
        .set("attcompression", text(""))
        .set("attnotnull", flag(attribute.not_null))
        .set("atthasdef", flag(attribute.has_default))
        .set("atthasmissing", flag(false))
        .set("attidentity", text(attribute.identity))
        .set("attgenerated", text(attribute.generated))
        .set("attisdropped", flag(false))
        .set("attislocal", flag(attribute.ancestry.local))
        .set("attinhcount", small(attribute.ancestry.parents as i64))
        .set("attstattarget", small(-1))
        .set("attcollation", oid(facts.collation))
        .set("attacl", attribute.acl)
        .done()
}

fn column_acl(snapshot: &CatalogSnapshot, internal: &str, column: &str) -> Value {
    let owner = crate::roles::owner_of(&snapshot.access, internal)
        .ok()
        .flatten()
        .unwrap_or_else(|| snapshot.user.clone());
    let items: Vec<Value> = snapshot
        .column_grants
        .iter()
        .filter(|grant| grant.table == internal && grant.column == column)
        .map(|grant| Value::Text(grant.acl_item(&owner)))
        .collect();
    if items.is_empty() {
        return Value::Null;
    }
    Value::Array(Box::new(ArrayValue::new(ArrayElement::AclItem, items)))
}

fn attribute_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for entry in &snapshot.relations {
        let relation = entry.oid;
        match &entry.source {
            RelationSource::Table(table) => {
                let parents = parent_tables(snapshot, &table.name);
                for (at, column) in table.columns.iter().enumerate() {
                    rows.push(attribute_row(AttributeRow {
                        relation,
                        name: &column.name,
                        number: at + 1,
                        sql_type: table.domain_of(at).map_or(column.sql_type, |domain| {
                            SqlType::Defined(crate::types::DefinedType {
                                kind: crate::types::DefinedKind::Domain,
                                oid: domain,
                            })
                        }),
                        not_null: column.not_null || table.primary_key.contains(&at),
                        has_default: (column.default.is_some() || table.is_generated(at))
                            && table.identity_of(at).is_none(),
                        identity: identity_code(table.identity_of(at)),
                        generated: match table.generation_of(at) {
                            Some(entry) if entry.stored => "s",
                            Some(_) => "v",
                            None => "",
                        },
                        ancestry: column_ancestry(snapshot, &parents, &table.name, &column.name),
                        acl: column_acl(snapshot, &entry.internal, &column.name),
                    }));
                }
            }
            RelationSource::View(view) => {
                for (at, column) in view.columns.iter().enumerate() {
                    rows.push(attribute_row(AttributeRow {
                        relation,
                        name: &column.name,
                        number: at + 1,
                        sql_type: column.sql_type.unwrap_or(SqlType::Text),
                        not_null: false,
                        has_default: view.column_defaults.iter().any(|(known, _)| *known == at),
                        identity: "",
                        generated: "",
                        ancestry: Ancestry::NONE,
                        acl: column_acl(snapshot, &entry.internal, &column.name),
                    }));
                }
            }
            RelationSource::Sequence(_) => {
                for (at, (name, sql_type)) in [
                    ("last_value", SqlType::BigInt),
                    ("log_cnt", SqlType::BigInt),
                    ("is_called", SqlType::Boolean),
                ]
                .into_iter()
                .enumerate()
                {
                    rows.push(attribute_row(AttributeRow {
                        relation,
                        name,
                        number: at + 1,
                        sql_type,
                        not_null: true,
                        has_default: false,
                        identity: "",
                        generated: "",
                        ancestry: Ancestry::NONE,
                        acl: Value::Null,
                    }));
                }
            }
            RelationSource::Index { table, index } => {
                let Some(owner) = snapshot
                    .relations
                    .get(*table)
                    .and_then(|owner| owner.table())
                else {
                    continue;
                };
                let hashed = index_method(owner, *index) == IndexMethod::Hash;
                for (at, column) in index_parts(owner, *index).into_iter().enumerate() {
                    rows.push(attribute_row(AttributeRow {
                        relation,
                        name: &column.name,
                        number: at + 1,
                        sql_type: if hashed {
                            SqlType::Integer
                        } else {
                            column.sql_type
                        },
                        not_null: false,
                        has_default: false,
                        identity: "",
                        generated: "",
                        ancestry: Ancestry::NONE,
                        acl: Value::Null,
                    }));
                }
            }
            RelationSource::Catalog(catalog) => {
                for (at, column) in catalog.columns().iter().enumerate() {
                    rows.push(attribute_row(AttributeRow {
                        relation,
                        name: column.name,
                        number: at + 1,
                        sql_type: column.sql_type,
                        not_null: false,
                        has_default: false,
                        identity: "",
                        generated: "",
                        ancestry: Ancestry::NONE,
                        acl: Value::Null,
                    }));
                }
            }
        }
    }
    for class in &snapshot.composite_classes {
        for (at, attribute) in composite_attributes(snapshot, class.type_oid)
            .iter()
            .enumerate()
        {
            rows.push(attribute_row(AttributeRow {
                relation: class.class_oid,
                name: &attribute.name,
                number: at + 1,
                sql_type: attribute.sql_type,
                not_null: false,
                has_default: false,
                identity: "",
                generated: "",
                ancestry: Ancestry::NONE,
                acl: Value::Null,
            }));
        }
    }
    rows
}

fn user_type_row(snapshot: &CatalogSnapshot, found: &crate::user_types::UserType) -> Vec<Value> {
    use crate::user_types::TypeBody;
    let namespace = snapshot
        .schema_named(crate::schemas::schema_of(&found.name))
        .map_or(oids::PUBLIC, |schema| schema.oid);
    let base = match &found.body {
        TypeBody::Domain(domain) => Some(domain.base),
        _ => None,
    };
    let base_facts = base.map(facts);
    let (kind, category, length, by_value, align, storage) = match &found.body {
        TypeBody::Enum(_) => ('e', 'E', 4, true, 'i', 'p'),
        TypeBody::Composite(_) => ('c', 'C', -1, false, 'd', 'x'),
        TypeBody::Range { .. } => ('r', 'R', -1, false, 'd', 'x'),
        TypeBody::Base(base) => ('b', char::from(base.category), -1, false, 'i', 'x'),
        TypeBody::Domain(_) => {
            let builtin = base_facts
                .as_ref()
                .and_then(|facts| oids::builtin_type(facts.oid));
            (
                'd',
                builtin.map_or('U', |builtin| builtin.category),
                base_facts.as_ref().map_or(-1, |facts| facts.length),
                base_facts.as_ref().is_some_and(|facts| facts.by_value),
                base_facts.as_ref().map_or('i', |facts| facts.align),
                base_facts.as_ref().map_or('x', |facts| facts.storage),
            )
        }
    };
    let mut row = Row::new(CatalogRelation::Type)
        .set("oid", oid(found.oid))
        .set("typname", text(crate::schemas::base_name(&found.name)))
        .set("typnamespace", oid(namespace))
        .set(
            "typowner",
            oid(object_owner(
                snapshot,
                crate::roles::ObjectKind::Type,
                &found.name,
            )),
        )
        .set(
            "typacl",
            super::acl::object_acl(snapshot, crate::roles::ObjectKind::Type, &found.name),
        )
        .set("typlen", small(i64::from(length)))
        .set("typbyval", flag(by_value))
        .set("typtype", Value::Text(kind.to_string()))
        .set("typcategory", Value::Text(category.to_string()))
        .set(
            "typispreferred",
            flag(matches!(&found.body, TypeBody::Base(base) if base.preferred)),
        )
        .set("typisdefined", flag(!found.is_shell()))
        .set("typdelim", text(","))
        .set(
            "typrelid",
            oid(snapshot
                .composite_classes
                .iter()
                .find(|class| class.type_oid == found.oid)
                .map_or(0, |class| class.class_oid)),
        )
        .set("typelem", oid(0))
        .set("typarray", oid(0))
        .set("typalign", Value::Text(align.to_string()))
        .set("typstorage", Value::Text(storage.to_string()))
        .set(
            "typnotnull",
            flag(found.domain().is_some_and(|domain| domain.not_null)),
        )
        .set(
            "typbasetype",
            oid(base_facts.as_ref().map_or(0, |facts| facts.oid)),
        )
        .set(
            "typtypmod",
            int(i64::from(
                base_facts.as_ref().map_or(-1, |facts| facts.modifier),
            )),
        )
        .set("typndims", int(0))
        .set(
            "typcollation",
            oid(base_facts.as_ref().map_or(0, |facts| facts.collation)),
        );
    if let Some(default) = found.domain().and_then(|domain| domain.default.as_deref()) {
        row = row.set("typdefault", text(default));
    }
    for name in [
        "typsubscript",
        "typinput",
        "typoutput",
        "typreceive",
        "typsend",
        "typmodin",
        "typmodout",
        "typanalyze",
    ] {
        row = row.set(name, regproc_none());
    }
    row.done()
}

fn enum_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut requests = Vec::new();
    let mut labels = Vec::new();
    for found in snapshot.user_types.types() {
        for label in found.labels() {
            requests.push(oids::OidRequest {
                kind: b'e',
                owner: found.name.clone(),
                name: label.label.clone(),
            });
            labels.push((found.oid, label));
        }
    }
    let label_oids = oids::assign(oids::Space::Constraint, &requests);
    labels
        .into_iter()
        .zip(label_oids)
        .map(|((type_oid, label), label_oid)| {
            Row::new(CatalogRelation::Enum)
                .set("oid", oid(label_oid))
                .set("enumtypid", oid(type_oid))
                .set("enumsortorder", Value::Real(label.sort_order as f32))
                .set("enumlabel", text(&label.label))
                .done()
        })
        .collect()
}

/// Each built-in range type with its subtype, its multirange, the operator class it is ordered
/// by, and the functions that normalise a range and measure its width.
const BUILT_IN_RANGES: [(u32, u32, u32, u32, &str, &str); 6] = [
    (
        3904,
        23,
        4451,
        1978,
        "int4range_canonical",
        "int4range_subdiff",
    ),
    (3906, 1700, 4532, 3125, "", "numrange_subdiff"),
    (3908, 1114, 4533, 3128, "", "tsrange_subdiff"),
    (3910, 1184, 4534, 3127, "", "tstzrange_subdiff"),
    (
        3912,
        1082,
        4535,
        3122,
        "daterange_canonical",
        "daterange_subdiff",
    ),
    (
        3926,
        20,
        4536,
        3124,
        "int8range_canonical",
        "int8range_subdiff",
    ),
];

fn function_called(name: &str) -> Value {
    super::builtin_functions::named(name)
        .next()
        .map_or_else(regproc_none, |function| {
            regproc(function.oid, function.name)
        })
}

fn range_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let built_in =
        BUILT_IN_RANGES
            .iter()
            .map(|&(range, subtype, multirange, class, canonical, width)| {
                Row::new(CatalogRelation::Range)
                    .set("rngtypid", oid(range))
                    .set("rngsubtype", oid(subtype))
                    .set("rngmultitypid", oid(multirange))
                    .set("rngcollation", oid(0))
                    .set("rngsubopc", oid(class))
                    .set("rngcanonical", function_called(canonical))
                    .set("rngsubdiff", function_called(width))
                    .done()
            });
    let of_users = snapshot
        .user_types
        .types()
        .iter()
        .filter_map(|found| match &found.body {
            crate::user_types::TypeBody::Range { subtype } => Some(
                Row::new(CatalogRelation::Range)
                    .set("rngtypid", oid(found.oid))
                    .set("rngsubtype", oid(oids::type_oid(*subtype)))
                    .set("rngmultitypid", oid(0))
                    .set("rngcollation", oid(0))
                    .set("rngsubopc", oid(0))
                    .set("rngcanonical", regproc_none())
                    .set("rngsubdiff", regproc_none())
                    .done(),
            ),
            _ => None,
        });
    built_in.chain(of_users).collect()
}

fn type_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = builtin_type_rows();
    rows.extend(
        snapshot
            .user_types
            .types()
            .iter()
            .map(|found| user_type_row(snapshot, found)),
    );
    let mut row_types: Vec<(usize, u32)> = snapshot
        .row_types
        .iter()
        .map(|(&at, &type_oid)| (at, type_oid))
        .collect();
    row_types.sort_unstable_by_key(|&(_, type_oid)| type_oid);
    rows.extend(row_types.into_iter().filter_map(|(at, type_oid)| {
        snapshot
            .relations
            .get(at)
            .map(|entry| row_type_row(entry, type_oid))
    }));
    rows
}

fn row_type_row(entry: &RelationEntry, type_oid: u32) -> Vec<Value> {
    let mut row = Row::new(CatalogRelation::Type)
        .set("oid", oid(type_oid))
        .set("typname", text(&entry.name))
        .set("typnamespace", oid(entry.namespace))
        .set("typowner", oid(oids::SESSION_USER))
        .set("typlen", small(-1))
        .set("typbyval", flag(false))
        .set("typtype", text("c"))
        .set("typcategory", text("C"))
        .set("typispreferred", flag(false))
        .set("typisdefined", flag(true))
        .set("typdelim", text(","))
        .set("typrelid", oid(entry.oid))
        .set("typelem", oid(0))
        .set("typarray", oid(0))
        .set("typalign", text("d"))
        .set("typstorage", text("x"))
        .set("typnotnull", flag(false))
        .set("typbasetype", oid(0))
        .set("typtypmod", int(-1))
        .set("typndims", int(0))
        .set("typcollation", oid(0));
    for name in [
        "typsubscript",
        "typinput",
        "typoutput",
        "typreceive",
        "typsend",
        "typmodin",
        "typmodout",
        "typanalyze",
    ] {
        row = row.set(name, regproc_none());
    }
    row.done()
}

fn builtin_type_rows() -> Vec<Vec<Value>> {
    oids::BUILTIN_TYPES
        .iter()
        .map(|found| {
            let mut row = Row::new(CatalogRelation::Type)
                .set("oid", oid(found.oid))
                .set("typname", text(found.typname))
                .set("typnamespace", oid(oids::PG_CATALOG))
                .set("typowner", oid(oids::SESSION_USER))
                .set("typlen", small(i64::from(found.length)))
                .set("typbyval", flag(found.by_value))
                .set("typtype", Value::Text(found.kind.to_string()))
                .set("typcategory", Value::Text(found.category.to_string()))
                .set("typispreferred", flag(found.preferred))
                .set("typisdefined", flag(true))
                .set("typdelim", text(","))
                .set("typrelid", oid(0))
                .set("typelem", oid(found.element))
                .set("typarray", oid(found.array))
                .set("typalign", Value::Text(found.align.to_string()))
                .set("typstorage", Value::Text(found.storage.to_string()))
                .set("typnotnull", flag(false))
                .set("typbasetype", oid(0))
                .set("typtypmod", int(-1))
                .set("typndims", int(0))
                .set("typcollation", oid(found.collation));
            for name in [
                "typsubscript",
                "typinput",
                "typoutput",
                "typreceive",
                "typsend",
                "typmodin",
                "typmodout",
                "typanalyze",
            ] {
                row = row.set(name, regproc_none());
            }
            let is_array =
                found.category == 'A' && found.element != 0 && !matches!(found.oid, 22 | 30);
            for (column, function) in type_functions(found.typname, is_array) {
                row = row.set(column, function);
            }
            row.done()
        })
        .chain(oids::LISTED_TYPES.iter().flat_map(listed_type_rows))
        .collect()
}

/// The functions that read and write a type's values: `int4in`, or `array_in` for an array.
fn type_functions(typname: &str, is_array: bool) -> Vec<(&'static str, Value)> {
    [
        ("typinput", oids::ARRAY_IN, "in"),
        ("typoutput", oids::ARRAY_OUT, "out"),
        ("typreceive", oids::ARRAY_RECV, "recv"),
        ("typsend", oids::ARRAY_SEND, "send"),
        ("typmodin", 0, "typmodin"),
        ("typmodout", 0, "typmodout"),
    ]
    .into_iter()
    .filter_map(|(column, of_arrays, suffix)| {
        let function = match is_array {
            true => super::builtin_functions::with_oid(of_arrays),
            false => super::builtin_functions::named(&format!("{typname}{suffix}"))
                .next()
                .or_else(|| super::builtin_functions::named(&format!("{typname}_{suffix}")).next()),
        }?;
        Some((column, regproc(function.oid, function.name)))
    })
    .collect()
}

/// The rows of a listed type and of the arrays of it.
fn listed_type_rows(listed: &oids::ListedType) -> Vec<Vec<Value>> {
    let row = |id: u32, typname: &str, is_array: bool| {
        let mut row = Row::new(CatalogRelation::Type)
            .set("oid", oid(id))
            .set("typname", text(typname))
            .set("typnamespace", oid(oids::PG_CATALOG))
            .set("typowner", oid(oids::SESSION_USER))
            .set(
                "typlen",
                small(if is_array {
                    -1
                } else {
                    i64::from(listed.length)
                }),
            )
            .set("typbyval", flag(!is_array && listed.by_value))
            .set(
                "typtype",
                Value::Text(if is_array { 'b' } else { listed.kind }.to_string()),
            )
            .set(
                "typcategory",
                Value::Text(if is_array { 'A' } else { listed.category }.to_string()),
            )
            .set("typispreferred", flag(false))
            .set("typisdefined", flag(true))
            .set("typdelim", text(","))
            .set("typrelid", oid(0))
            .set("typelem", oid(if is_array { listed.oid } else { 0 }))
            .set("typarray", oid(if is_array { 0 } else { listed.array }))
            .set(
                "typalign",
                Value::Text(
                    if is_array && listed.align != 'd' {
                        'i'
                    } else {
                        listed.align
                    }
                    .to_string(),
                ),
            )
            .set(
                "typstorage",
                Value::Text(if is_array { 'x' } else { listed.storage }.to_string()),
            )
            .set("typnotnull", flag(false))
            .set("typbasetype", oid(0))
            .set("typtypmod", int(-1))
            .set("typndims", int(0))
            .set("typcollation", oid(0));
        for name in [
            "typsubscript",
            "typinput",
            "typoutput",
            "typreceive",
            "typsend",
            "typmodin",
            "typmodout",
            "typanalyze",
        ] {
            row = row.set(name, regproc_none());
        }
        for (column, function) in type_functions(typname, is_array) {
            row = row.set(column, function);
        }
        row.done()
    };
    let mut rows = vec![row(listed.oid, listed.typname, false)];
    if listed.array != 0 {
        rows.push(row(listed.array, &format!("_{}", listed.typname), true));
    }
    rows
}

pub(crate) fn user_aggregate_oid(definition: &crate::user_aggregates::AggregateDefinition) -> u32 {
    hashed_oid(
        USER_AGGREGATE_OIDS,
        &format!(
            "{}\0{:?}",
            definition.name,
            crate::user_aggregates::signature(&definition.argument_types)
        ),
    )
}

fn user_aggregate_proc_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .user_aggregates
        .iter()
        .map(|definition| {
            let arguments: Vec<Value> =
                crate::user_aggregates::signature(&definition.argument_types)
                    .into_iter()
                    .map(oid)
                    .collect();
            let result = definition
                .option("stype")
                .map_or(0, crate::pg_objects::type_oid_named);
            Row::new(CatalogRelation::Proc)
                .set("oid", oid(user_aggregate_oid(definition)))
                .set("proname", text(crate::schemas::base_name(&definition.name)))
                .set("pronamespace", oid(oids::PUBLIC))
                .set("proowner", oid(oids::SESSION_USER))
                .set("prolang", oid(routines::INTERNAL_LANGUAGE))
                .set("procost", Value::Real(1.0))
                .set("prorows", Value::Real(0.0))
                .set("provariadic", oid(0))
                .set("prosupport", regproc_none())
                .set("prokind", text("a"))
                .set("prosecdef", flag(false))
                .set("proleakproof", flag(false))
                .set("proisstrict", flag(false))
                .set("proretset", flag(false))
                .set("provolatile", text("i"))
                .set("proparallel", text("u"))
                .set("pronargs", small(arguments.len() as i64))
                .set("pronargdefaults", small(0))
                .set("prorettype", oid(result))
                .set("proargtypes", vector(ArrayElement::OidVector, arguments))
                .set("prosrc", text("aggregate_dummy"))
                .done()
        })
        .collect()
}

fn proc_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = builtin_proc_rows();
    rows.extend(user_aggregate_proc_rows(snapshot));
    rows.extend(
        snapshot
            .routines
            .iter()
            .map(|routine| routine_proc_row(snapshot, routine)),
    );
    rows
}

fn routine_proc_row(snapshot: &CatalogSnapshot, routine: &RoutineEntry) -> Vec<Value> {
    let definition = &routine.definition;
    let inputs: Vec<Value> = definition
        .input_types()
        .into_iter()
        .map(|sql_type| oid(oids::type_oid(sql_type)))
        .collect();
    let mut row = Row::new(CatalogRelation::Proc)
        .set("oid", oid(routine.oid))
        .set("proname", text(&routine.name))
        .set("pronamespace", oid(routine.namespace))
        .set(
            "proowner",
            oid(object_owner(
                snapshot,
                crate::roles::ObjectKind::Routine,
                &definition.name,
            )),
        )
        .set("prolang", oid(routines::language_oid(definition.language)))
        .set("procost", Value::Real(routines::ROUTINE_COST))
        .set("prorows", Value::Real(routines::estimated_rows(definition)))
        .set(
            "provariadic",
            oid(routines::variadic_element_oid(definition)),
        )
        .set("prosupport", regproc_none())
        .set("prokind", text(routines::kind_code(definition.kind)))
        .set("prosecdef", flag(definition.security_definer))
        .set("proleakproof", flag(false))
        .set("proisstrict", flag(definition.strict))
        .set("proretset", flag(definition.returns.is_set()))
        .set("provolatile", text(definition.volatility.code()))
        .set("proparallel", text("u"))
        .set(
            "pronargs",
            small(routines::argument_count(definition) as i64),
        )
        .set(
            "pronargdefaults",
            small(routines::default_count(definition) as i64),
        )
        .set(
            "prorettype",
            oid(routines::result_type_oid(snapshot, definition)),
        )
        .set("proargtypes", vector(ArrayElement::OidVector, inputs))
        .set("prosrc", text(&definition.body))
        .set(
            "proacl",
            super::acl::object_acl(
                snapshot,
                crate::roles::ObjectKind::Routine,
                &definition.name,
            ),
        )
        .set(
            "prosqlbody",
            definition.sql_body().map_or(Value::Null, Value::Text),
        );
    let listed = routines::every_parameter(definition);
    if routines::lists_every_parameter(definition) {
        row = row
            .set(
                "proallargtypes",
                list(
                    ArrayElement::Oid,
                    listed
                        .iter()
                        .map(|parameter| oid(oids::type_oid(parameter.sql_type)))
                        .collect(),
                ),
            )
            .set(
                "proargmodes",
                list(
                    ArrayElement::InternalChar,
                    listed
                        .iter()
                        .map(|parameter| text(parameter.mode))
                        .collect(),
                ),
            );
    }
    if listed.iter().any(|parameter| !parameter.name.is_empty()) {
        row = row.set(
            "proargnames",
            list(
                ArrayElement::Text,
                listed
                    .iter()
                    .map(|parameter| text(&parameter.name))
                    .collect(),
            ),
        );
    }
    if let Some(defaults) = routines::defaults_text(definition) {
        row = row.set("proargdefaults", Value::Text(defaults));
    }
    if !definition.settings.is_empty() {
        row = row.set(
            "proconfig",
            list(
                ArrayElement::Text,
                definition
                    .settings
                    .iter()
                    .map(|(name, value)| Value::Text(format!("{name}={value}")))
                    .collect(),
            ),
        );
    }
    row.done()
}

pub(super) fn list(element: ArrayElement, items: Vec<Value>) -> Value {
    Value::Array(Box::new(ArrayValue::new(element, items)))
}

fn language_rows() -> Vec<Vec<Value>> {
    routines::LANGUAGES
        .iter()
        .map(|language| {
            Row::new(CatalogRelation::Language)
                .set("oid", oid(language.oid))
                .set("lanname", text(language.name))
                .set("lanowner", oid(oids::SESSION_USER))
                .set("lanispl", flag(language.procedural))
                .set("lanpltrusted", flag(language.trusted))
                .set("lanplcallfoid", oid(0))
                .set("laninline", oid(0))
                .set("lanvalidator", oid(0))
                .done()
        })
        .collect()
}

const ANY: u32 = 2276;
const ANY_ARRAY: u32 = 2277;
const ANY_ELEMENT: u32 = 2283;
const ANY_COMPATIBLE: u32 = 5077;
const ANY_COMPATIBLE_ARRAY: u32 = 5078;

fn builtin_proc_rows() -> Vec<Vec<Value>> {
    super::builtin_functions::every()
        .iter()
        .map(|function| {
            let arguments = function.argument_types.len() as i64;
            let last = function
                .argument_types
                .last()
                .copied()
                .filter(|_| function.variadic)
                .unwrap_or(0);
            let variadic = match last {
                ANY | 0 => last,
                ANY_ARRAY => ANY_ELEMENT,
                ANY_COMPATIBLE_ARRAY => ANY_COMPATIBLE,
                array => oids::element_of(array),
            };
            Row::new(CatalogRelation::Proc)
                .set("oid", oid(function.oid))
                .set("proname", text(function.name))
                .set("pronamespace", oid(oids::PG_CATALOG))
                .set("proowner", oid(oids::SESSION_USER))
                .set("prolang", oid(routines::INTERNAL_LANGUAGE))
                .set("procost", Value::Real(1.0))
                .set(
                    "prorows",
                    Value::Real(if function.returns_set { 1000.0 } else { 0.0 }),
                )
                .set("provariadic", oid(variadic))
                .set("prosupport", regproc_none())
                .set("prokind", Value::Text(function.kind.to_string()))
                .set("prosecdef", flag(false))
                .set("proleakproof", flag(false))
                .set("proisstrict", flag(function.strict))
                .set("proretset", flag(function.returns_set))
                .set("provolatile", Value::Text(function.volatility.to_string()))
                .set("proparallel", text("s"))
                .set("pronargs", small(arguments))
                .set("pronargdefaults", small(0))
                .set("prorettype", oid(function.result_type))
                .set(
                    "proargtypes",
                    vector(
                        ArrayElement::OidVector,
                        function
                            .argument_types
                            .iter()
                            .map(|&found| oid(found))
                            .collect(),
                    ),
                )
                .set("prosrc", text(function.name))
                .done()
        })
        .collect()
}

fn namespace_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .schemas
        .iter()
        .map(|schema| {
            Row::new(CatalogRelation::Namespace)
                .set("oid", oid(schema.oid))
                .set("nspname", text(&schema.name))
                .set(
                    "nspowner",
                    oid(object_owner(
                        snapshot,
                        crate::roles::ObjectKind::Schema,
                        &schema.name,
                    )),
                )
                .set("nspacl", super::acl::schema_acl(snapshot, schema))
                .done()
        })
        .collect()
}

fn trigger_function_oid(snapshot: &CatalogSnapshot, definition: &TriggerDefinition) -> u32 {
    match &definition.action {
        TriggerAction::Function { name, .. } => snapshot.trigger_function_oid(name),
        TriggerAction::Statements(_) | TriggerAction::Batch(_) | TriggerAction::PlSql { .. } => 0,
    }
}

fn trigger_type(definition: &TriggerDefinition) -> i64 {
    let mut bits = 0;
    if definition.level == TriggerLevel::Row {
        bits |= 1;
    }
    match definition.timing {
        TriggerTiming::Before => bits |= 2,
        TriggerTiming::InsteadOf => bits |= 64,
        TriggerTiming::After => {}
    }
    for (event, bit) in [
        (TriggerEvent::Insert, 4),
        (TriggerEvent::Delete, 8),
        (TriggerEvent::Update, 16),
        (TriggerEvent::Truncate, 32),
    ] {
        if definition.events.contains(event) {
            bits |= bit;
        }
    }
    bits
}

fn trigger_arguments(definition: &TriggerDefinition) -> Vec<String> {
    match &definition.action {
        TriggerAction::Function { arguments, .. } => arguments.clone(),
        TriggerAction::Statements(_) | TriggerAction::Batch(_) | TriggerAction::PlSql { .. } => {
            Vec::new()
        }
    }
}

fn trigger_constraints(snapshot: &CatalogSnapshot) -> Vec<(u32, &super::snapshot::TriggerEntry)> {
    let triggers: Vec<&super::snapshot::TriggerEntry> = snapshot
        .triggers
        .iter()
        .filter(|trigger| trigger.definition.constraint.is_some())
        .collect();
    let requests: Vec<oids::OidRequest> = triggers
        .iter()
        .map(|trigger| oids::OidRequest {
            kind: b't',
            owner: trigger.table.clone(),
            name: trigger.definition.name.clone(),
        })
        .collect();
    oids::assign(oids::Space::Constraint, &requests)
        .into_iter()
        .zip(triggers)
        .collect()
}

pub(crate) fn is_trigger_constraint(snapshot: &CatalogSnapshot, oid: u32) -> bool {
    trigger_constraints(snapshot)
        .iter()
        .any(|(constraint, _)| *constraint == oid)
}

fn trigger_constraint_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for (constraint_oid, trigger) in trigger_constraints(snapshot) {
        let (Some(owner), Some(constraint)) = (
            snapshot.relations.get(trigger.relation),
            &trigger.definition.constraint,
        ) else {
            continue;
        };
        rows.push(
            Row::new(CatalogRelation::Constraint)
                .set("oid", oid(constraint_oid))
                .set("conname", text(&trigger.definition.name))
                .set("connamespace", oid(owner.namespace))
                .set("contype", text("t"))
                .set("condeferrable", flag(constraint.deferrable))
                .set("condeferred", flag(constraint.initially_deferred))
                .set("conenforced", flag(true))
                .set("conperiod", flag(false))
                .set("convalidated", flag(true))
                .set("conrelid", oid(owner.oid))
                .set("contypid", oid(0))
                .set("conindid", oid(0))
                .set("conparentid", oid(0))
                .set("confrelid", oid(0))
                .set("confupdtype", text(" "))
                .set("confdeltype", text(" "))
                .set("confmatchtype", text(" "))
                .set("conislocal", flag(true))
                .set("coninhcount", small(0))
                .set("connoinherit", flag(true))
                .done(),
        );
    }
    rows
}

fn trigger_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let constraints = trigger_constraints(snapshot);
    for trigger in &snapshot.triggers {
        let Some(owner) = snapshot.relations.get(trigger.relation) else {
            continue;
        };
        let definition = &trigger.definition;
        let constraint = definition.constraint.as_ref();
        let constraint_oid = constraints
            .iter()
            .find(|(_, constrained)| constrained.oid == trigger.oid)
            .map_or(0, |(constraint, _)| *constraint);
        let referenced = constraint
            .and_then(|constraint| constraint.referenced.as_deref())
            .and_then(|table| {
                snapshot.find_relation(
                    Some(crate::schemas::schema_of(table)),
                    crate::schemas::base_name(table),
                )
            })
            .and_then(|at| snapshot.relations.get(at))
            .map_or(0, |entry| entry.oid);
        let column_numbers: Vec<Value> = owner
            .table()
            .map(|table| {
                definition
                    .columns
                    .iter()
                    .filter_map(|name| {
                        table
                            .columns
                            .iter()
                            .position(|column| column.name.eq_ignore_ascii_case(name))
                    })
                    .map(|at| small(at as i64 + 1))
                    .collect()
            })
            .unwrap_or_default();
        let arguments = trigger_arguments(definition);
        let mut packed = Vec::new();
        for argument in &arguments {
            packed.extend_from_slice(argument.as_bytes());
            packed.push(0);
        }
        rows.push(
            Row::new(CatalogRelation::Trigger)
                .set("oid", oid(trigger.oid))
                .set("tgrelid", oid(owner.oid))
                .set("tgparentid", oid(0))
                .set("tgname", text(&definition.name))
                .set("tgfoid", oid(trigger_function_oid(snapshot, definition)))
                .set("tgtype", small(trigger_type(definition)))
                .set(
                    "tgenabled",
                    text(if definition.enabled { "O" } else { "D" }),
                )
                .set("tgisinternal", flag(false))
                .set("tgconstrrelid", oid(referenced))
                .set("tgconstrindid", oid(0))
                .set("tgconstraint", oid(constraint_oid))
                .set(
                    "tgdeferrable",
                    flag(constraint.is_some_and(|constraint| constraint.deferrable)),
                )
                .set(
                    "tginitdeferred",
                    flag(constraint.is_some_and(|constraint| constraint.initially_deferred)),
                )
                .set("tgnargs", small(arguments.len() as i64))
                .set("tgattr", vector(ArrayElement::Int2Vector, column_numbers))
                .set("tgargs", Value::Bytea(packed))
                .set(
                    "tgoldtable",
                    definition.old_table.as_deref().map_or(Value::Null, text),
                )
                .set(
                    "tgnewtable",
                    definition.new_table.as_deref().map_or(Value::Null, text),
                )
                .done(),
        );
    }
    rows
}

fn index_is_valid(snapshot: &CatalogSnapshot, owner: &TableDefinition, index: IndexSource) -> bool {
    match index {
        IndexSource::Secondary(at) if owner.indexes.get(at).is_some_and(|index| index.building) => {
            false
        }
        IndexSource::Secondary(at) if snapshot.partitions.key_of(&owner.name).is_some() => {
            owner.indexes.get(at).is_none_or(|index| {
                snapshot
                    .partitions
                    .index_reaches_every_partition(&owner.name, index.id)
            })
        }
        _ => true,
    }
}

fn index_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for entry in &snapshot.relations {
        let RelationSource::Index { table, index } = &entry.source else {
            continue;
        };
        let Some(owner_entry) = snapshot.relations.get(*table) else {
            continue;
        };
        let Some(owner) = owner_entry.table() else {
            continue;
        };
        let columns = index_columns(owner, *index);
        let count = columns.len() as i64;
        let sort_options = index_sort_options(owner, *index);
        let secondary = match index {
            IndexSource::Primary => None,
            IndexSource::Secondary(at) => owner.indexes.get(*at),
        };
        let included = secondary.map_or(&[][..], |found| found.computed.included.as_slice());
        let mut numbers = secondary.map_or_else(
            || columns.iter().map(|at| small(*at as i64 + 1)).collect(),
            key_numbers,
        );
        numbers.extend(included.iter().map(|at| small(*at as i64 + 1)));
        let expressions: Vec<String> = secondary
            .into_iter()
            .flat_map(|found| found.computed.expressions.iter().flatten())
            .map(|part| deparse::index_expression_text(snapshot, *table, part))
            .collect();
        let predicate = secondary
            .and_then(|found| found.computed.predicate.as_ref())
            .map(|part| deparse::policy_condition_text(snapshot, *table, &part.text));
        rows.push(
            Row::new(CatalogRelation::Index)
                .set("indexrelid", oid(entry.oid))
                .set("indrelid", oid(owner_entry.oid))
                .set("indnatts", small(count + included.len() as i64))
                .set("indnkeyatts", small(count))
                .set("indisunique", flag(index_is_unique(owner, *index)))
                .set(
                    "indnullsnotdistinct",
                    flag(index_nulls_not_distinct(owner, *index)),
                )
                .set(
                    "indisprimary",
                    flag(
                        *index == IndexSource::Primary
                            || secondary.is_some_and(|found| found.computed.primary),
                    ),
                )
                .set(
                    "indisexclusion",
                    flag(secondary.is_some_and(IndexDefinition::is_exclusion)),
                )
                .set(
                    "indimmediate",
                    flag(secondary.is_none_or(IndexDefinition::is_immediate)),
                )
                .set("indisclustered", flag(false))
                .set("indisvalid", flag(index_is_valid(snapshot, owner, *index)))
                .set("indcheckxmin", flag(false))
                .set("indisready", flag(true))
                .set("indislive", flag(true))
                .set("indisreplident", flag(false))
                .set("indkey", vector(ArrayElement::Int2Vector, numbers))
                .set(
                    "indexprs",
                    if expressions.is_empty() {
                        Value::Null
                    } else {
                        Value::Text(expressions.join(", "))
                    },
                )
                .set("indpred", predicate.map_or(Value::Null, Value::Text))
                .set(
                    "indcollation",
                    vector(
                        ArrayElement::OidVector,
                        index_parts(owner, *index)
                            .into_iter()
                            .take(columns.len())
                            .map(|part| oid(facts(part.sql_type).collation))
                            .collect(),
                    ),
                )
                .set(
                    "indclass",
                    vector(
                        ArrayElement::OidVector,
                        index_parts(owner, *index)
                            .into_iter()
                            .take(columns.len())
                            .map(|part| {
                                let method = access_method_oid(index_method(owner, *index));
                                oid(super::operator_families::default_class(
                                    method,
                                    facts(part.sql_type).oid,
                                ))
                            })
                            .collect(),
                    ),
                )
                .set(
                    "indoption",
                    vector(
                        ArrayElement::Int2Vector,
                        (0..columns.len())
                            .map(|position| {
                                let mut option = 0;
                                if sort_options.is_descending(position) {
                                    option |= INDOPTION_DESC;
                                }
                                if sort_options.has_nulls_first(position) {
                                    option |= INDOPTION_NULLS_FIRST;
                                }
                                small(option)
                            })
                            .collect(),
                    ),
                )
                .done(),
        );
    }
    rows
}

fn action_code(action: ReferentialAction) -> &'static str {
    match action {
        ReferentialAction::NoAction => "a",
        ReferentialAction::Restrict => "r",
        ReferentialAction::Cascade => "c",
        ReferentialAction::SetNull => "n",
        ReferentialAction::SetDefault => "d",
    }
}

pub(crate) fn referenced_index(
    snapshot: &CatalogSnapshot,
    parent: usize,
    columns: &[String],
) -> Option<usize> {
    let table = snapshot.relations.get(parent)?.table()?;
    let positions: Vec<usize> = columns
        .iter()
        .map(|name| table.column_index(name))
        .collect::<Option<_>>()?;
    let wanted = if table.primary_key == positions {
        IndexSource::Primary
    } else {
        IndexSource::Secondary(
            table
                .indexes
                .iter()
                .position(|index| index.unique && index.columns == positions)?,
        )
    };
    snapshot.index_relation(parent, wanted)
}

/// The number of the operator each part of an exclusion constraint is compared with.
fn exclusion_operators(table: &TableDefinition, index: &IndexDefinition) -> Vec<Value> {
    index
        .computed
        .operators
        .iter()
        .enumerate()
        .map(|(position, operator)| {
            let found = index
                .key_column(table, position)
                .and_then(|part| super::operators::comparing(operator, part.sql_type));
            oid(found.unwrap_or(0))
        })
        .collect()
}

fn constraint_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::with_capacity(snapshot.constraints.len());
    let mut of_tables: std::collections::HashMap<usize, Vec<&ConstraintEntry>> =
        std::collections::HashMap::new();
    for constraint in &snapshot.constraints {
        of_tables
            .entry(constraint.table)
            .or_default()
            .push(constraint);
    }
    for constraint in &snapshot.constraints {
        let Some(entry) = snapshot.relations.get(constraint.table) else {
            continue;
        };
        let Some(table) = entry.table() else {
            continue;
        };
        let mut row = Row::new(CatalogRelation::Constraint)
            .set("oid", oid(constraint.oid))
            .set("conname", text(&constraint.name))
            .set("connamespace", oid(entry.namespace))
            .set(
                "contype",
                text(if constraint.source.is_primary_key_of(table) {
                    "p"
                } else {
                    constraint.source.code()
                }),
            )
            .set("condeferrable", flag(constraint.is_deferrable(table)))
            .set("condeferred", flag(constraint.is_initially_deferred(table)))
            .set("conenforced", flag(table.is_enforced(&constraint.name)))
            .set("conperiod", flag(table.has_period(&constraint.name)))
            .set("convalidated", flag(true))
            .set("conrelid", oid(entry.oid))
            .set("contypid", oid(0))
            .set(
                "conindid",
                oid(constraint
                    .index_relation
                    .and_then(|at| snapshot.relations.get(at))
                    .map_or(0, |index| index.oid)),
            )
            .set("conparentid", oid(0))
            .set("confrelid", oid(0))
            .set("confupdtype", text(" "))
            .set("confdeltype", text(" "))
            .set("confmatchtype", text(" "))
            .set("conislocal", flag(true))
            .set("coninhcount", small(0))
            .set("connoinherit", flag(true));
        row = row.set("convalidated", flag(table.is_validated(&constraint.name)));
        if let Some(parent) = parent_constraint(snapshot, &of_tables, table, constraint.source) {
            row = row
                .set("conparentid", oid(parent))
                .set("conislocal", flag(false))
                .set("coninhcount", small(1))
                .set("connoinherit", flag(false));
        } else if matches!(constraint.source, ConstraintSource::Foreign(_))
            && snapshot.partitions.key_of(&table.name).is_some()
        {
            row = row.set("connoinherit", flag(false));
        }
        match constraint.source {
            ConstraintSource::Primary => {
                row = row.set("conkey", smallints(&table.primary_key));
            }
            ConstraintSource::Unique(at) => {
                if let Some(index) = table.indexes.get(at) {
                    row = row.set("conkey", smallints(&index.columns));
                    if index.computed.without_overlaps {
                        let operators =
                            ArrayValue::new(ArrayElement::Oid, exclusion_operators(table, index));
                        row = row
                            .set("conperiod", flag(true))
                            .set("conexclop", Value::Array(Box::new(operators)));
                    }
                }
            }
            ConstraintSource::Exclusion(at) => {
                if let Some(index) = table.indexes.get(at) {
                    let numbers = ArrayValue::new(ArrayElement::SmallInt, key_numbers(index));
                    let operators =
                        ArrayValue::new(ArrayElement::Oid, exclusion_operators(table, index));
                    row = row
                        .set("conkey", Value::Array(Box::new(numbers)))
                        .set("conexclop", Value::Array(Box::new(operators)));
                }
            }
            ConstraintSource::NotNull(at) => {
                let ancestry = table.columns.get(at).map_or(Ancestry::NONE, |column| {
                    not_null_ancestry(snapshot, table, &column.name)
                });
                row = row
                    .set("conkey", smallints(&[at]))
                    .set("connoinherit", flag(!table.passes_on_not_null(at)))
                    .set("conislocal", flag(ancestry.local))
                    .set("coninhcount", small(ancestry.parents as i64));
            }
            ConstraintSource::Check(at) => {
                let ancestry = table.checks.get(at).map_or(Ancestry::NONE, |check| {
                    check_ancestry(snapshot, table, check)
                });
                row = row
                    .set(
                        "connoinherit",
                        flag(
                            !snapshot
                                .inheritance
                                .passes_on_check(&table.name, &constraint.name),
                        ),
                    )
                    .set("conislocal", flag(ancestry.local))
                    .set("coninhcount", small(ancestry.parents as i64))
                    .set(
                        "conbin",
                        Value::Text(deparse::check_text(snapshot, constraint.table, at, true)),
                    );
            }
            ConstraintSource::Foreign(at) => {
                if let Some(key) = table.foreign_keys.get(at) {
                    let parent = snapshot.table_named(&key.parent);
                    let parent_positions: Vec<usize> = parent
                        .and_then(|parent| snapshot.relations.get(parent))
                        .and_then(|parent| parent.table())
                        .map(|parent| {
                            key.parent_columns
                                .iter()
                                .filter_map(|name| parent.column_index(name))
                                .collect()
                        })
                        .unwrap_or_default();
                    let index = parent
                        .and_then(|parent| referenced_index(snapshot, parent, &key.parent_columns));
                    row = row
                        .set("condeferrable", flag(key.deferrable))
                        .set(
                            "conindid",
                            oid(index
                                .and_then(|at| snapshot.relations.get(at))
                                .map_or(0, |index| index.oid)),
                        )
                        .set(
                            "confrelid",
                            oid(parent
                                .and_then(|at| snapshot.relations.get(at))
                                .map_or(0, |parent| parent.oid)),
                        )
                        .set("confupdtype", text(action_code(key.on_update)))
                        .set("confdeltype", text(action_code(key.on_delete)))
                        .set(
                            "confmatchtype",
                            text(if table.is_match_full(&key.name) {
                                "f"
                            } else {
                                "s"
                            }),
                        )
                        .set(
                            "confdelsetcols",
                            match table.delete_columns(key) {
                                columns if columns.is_empty() => Value::Null,
                                columns => smallints(&columns),
                            },
                        )
                        .set("conkey", smallints(&key.columns))
                        .set("confkey", smallints(&parent_positions));
                }
            }
        }
        rows.push(row.done());
    }
    rows
}

fn domain_constraint_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    domain_constraints(snapshot)
        .into_iter()
        .map(|constraint| {
            Row::new(CatalogRelation::Constraint)
                .set("oid", oid(constraint.oid))
                .set("conname", text(&constraint.check.name))
                .set("connamespace", oid(constraint.namespace))
                .set("contype", text("c"))
                .set("condeferrable", flag(false))
                .set("condeferred", flag(false))
                .set("conenforced", flag(true))
                .set("conperiod", flag(false))
                .set("convalidated", flag(constraint.check.validated))
                .set("conrelid", oid(0))
                .set("contypid", oid(constraint.domain))
                .set("conindid", oid(0))
                .set("conparentid", oid(0))
                .set("confrelid", oid(0))
                .set("confupdtype", text(" "))
                .set("confdeltype", text(" "))
                .set("confmatchtype", text(" "))
                .set("conislocal", flag(true))
                .set("coninhcount", small(0))
                .set("connoinherit", flag(false))
                .set("conbin", text(&constraint.check.expression))
                .done()
        })
        .collect()
}

pub(crate) struct DomainConstraint<'a> {
    pub(crate) oid: u32,
    pub(crate) domain: u32,
    pub(crate) namespace: u32,
    pub(crate) check: &'a crate::user_types::DomainCheck,
}

impl DomainConstraint<'_> {
    pub(crate) fn definition(&self) -> String {
        let mut shown = format!("CHECK ({})", self.check.expression);
        if !self.check.validated {
            shown.push_str(" NOT VALID");
        }
        shown
    }
}

pub(crate) fn domain_constraints(snapshot: &CatalogSnapshot) -> Vec<DomainConstraint<'_>> {
    let mut requests = Vec::new();
    let mut checks = Vec::new();
    for found in snapshot.user_types.types() {
        let Some(domain) = found.domain() else {
            continue;
        };
        let namespace = snapshot
            .schema_named(crate::schemas::schema_of(&found.name))
            .map_or(oids::PUBLIC, |schema| schema.oid);
        for check in &domain.checks {
            requests.push(oids::OidRequest {
                kind: b'd',
                owner: found.name.clone(),
                name: check.name.clone(),
            });
            checks.push((found.oid, namespace, check));
        }
    }
    let assigned = oids::assign(oids::Space::Constraint, &requests);
    checks
        .into_iter()
        .zip(assigned)
        .map(|((domain, namespace, check), oid)| DomainConstraint {
            oid,
            domain,
            namespace,
            check,
        })
        .collect()
}

fn attrdef_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .defaults
        .iter()
        .filter_map(|default| {
            let entry = snapshot.relations.get(default.table)?;
            Some(
                Row::new(CatalogRelation::AttrDef)
                    .set("oid", oid(default.oid))
                    .set("adrelid", oid(entry.oid))
                    .set("adnum", small(default.column as i64 + 1))
                    .set(
                        "adbin",
                        Value::Text(deparse::default_text(
                            snapshot,
                            default.table,
                            default.column,
                        )),
                    )
                    .done(),
            )
        })
        .collect()
}

fn description(object: u32, class: u32, sub: i64, comment: &str) -> Vec<Value> {
    Row::new(CatalogRelation::Description)
        .set("objoid", oid(object))
        .set("classoid", oid(class))
        .set("objsubid", int(sub))
        .set("description", text(comment))
        .done()
}

fn column_number(snapshot: &CatalogSnapshot, at: usize, column: &str) -> Option<usize> {
    let entry = snapshot.relations.get(at)?;
    match &entry.source {
        RelationSource::Table(table) => table.column_index(column),
        RelationSource::View(view) => view.columns.iter().position(|found| found.name == column),
        _ => None,
    }
    .map(|position| position + 1)
}

fn description_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for comment in &snapshot.comments {
        let row = match comment.kind {
            CommentKind::Schema => snapshot
                .schema_named(&comment.part)
                .map(|schema| description(schema.oid, PG_NAMESPACE, 0, &comment.text)),
            CommentKind::Relation => snapshot
                .find_internal(&comment.owner)
                .and_then(|at| snapshot.relations.get(at))
                .map(|entry| description(entry.oid, PG_CLASS, 0, &comment.text)),
            CommentKind::Column => snapshot.find_internal(&comment.owner).and_then(|at| {
                let number = column_number(snapshot, at, &comment.part)?;
                let entry = snapshot.relations.get(at)?;
                Some(description(
                    entry.oid,
                    PG_CLASS,
                    number as i64,
                    &comment.text,
                ))
            }),
            CommentKind::Index => {
                let schema = crate::schemas::schema_of(&comment.owner);
                snapshot
                    .find_relation(Some(schema), &comment.part)
                    .and_then(|at| snapshot.relations.get(at))
                    .filter(|entry| entry.kind == RelationKind::Index)
                    .map(|entry| description(entry.oid, PG_CLASS, 0, &comment.text))
            }
            CommentKind::Constraint => snapshot.find_internal(&comment.owner).and_then(|at| {
                snapshot
                    .constraints
                    .iter()
                    .find(|constraint| constraint.table == at && constraint.name == comment.part)
                    .map(|constraint| description(constraint.oid, PG_CONSTRAINT, 0, &comment.text))
            }),
        };
        rows.extend(row);
    }
    let extension_class =
        CatalogRelation::Monitoring(super::monitoring::MonitoringRelation::Extension).oid();
    for extension in crate::extensions::every() {
        if snapshot.has_extension(&extension) {
            rows.push(description(
                extension.oid,
                extension_class,
                0,
                extension.comment,
            ));
        }
    }
    rows
}

pub(crate) fn other_database_oid(name: &str) -> u32 {
    let hash = name.bytes().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    0x3000_0000 + hash % 0x1000_0000
}

fn database_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = vec![database_row(&snapshot.database, oids::DATABASE)];
    for name in &snapshot.settings.database_names {
        if name != &snapshot.database {
            rows.push(database_row(name, other_database_oid(name)));
        }
    }
    rows
}

fn database_row(name: &str, database: u32) -> Vec<Value> {
    Row::new(CatalogRelation::Database)
        .set("oid", oid(database))
        .set("datname", text(name))
        .set("datdba", oid(oids::SESSION_USER))
        .set("encoding", int(i64::from(oids::UTF8_ENCODING)))
        .set("datlocprovider", text("c"))
        .set("datistemplate", flag(false))
        .set("datallowconn", flag(true))
        .set("datconnlimit", int(-1))
        .set("datfrozenxid", oid(crate::transaction_ids::frozen_id()))
        .set("datminmxid", oid(1))
        .set("dattablespace", oid(oids::DEFAULT_TABLESPACE))
        .set("datcollate", text("C"))
        .set("datctype", text("C"))
        .done()
}

const STATISTIC_EXT_OIDS: u32 = 0x5500_0000;

fn statistic_ext_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut described: Vec<(&String, &Vec<crate::extended_statistics::ExtendedObject>)> =
        snapshot.extended_statistics.iter().collect();
    described.sort_by(|left, right| left.0.cmp(right.0));
    let mut rows = Vec::new();
    for (table, objects) in described {
        let Some(entry) = snapshot
            .table_named(table)
            .and_then(|at| snapshot.relations.get(at))
        else {
            continue;
        };
        let Some(definition) = entry.table() else {
            continue;
        };
        for object in objects {
            let keys = object
                .columns
                .iter()
                .filter_map(|column| definition.column_index(column))
                .map(|at| small(at as i64 + 1))
                .collect();
            rows.push(
                Row::new(CatalogRelation::StatisticExt)
                    .set("oid", oid(statistics_object_oid(&object.name)))
                    .set("stxrelid", oid(entry.oid))
                    .set("stxname", text(crate::schemas::base_name(&object.name)))
                    .set("stxnamespace", oid(entry.namespace))
                    .set("stxowner", oid(relation_owner(snapshot, &entry.internal)))
                    .set("stxkeys", vector(ArrayElement::Int2Vector, keys))
                    .set("stxkind", statistics_kinds(object.kinds))
                    .done(),
            );
        }
    }
    rows
}

/// The columns of the `CREATE STATISTICS` object whose OID is `object`, as
/// `pg_get_statisticsobjdef_columns` shows them: `a, b`.
pub(super) fn statistics_object_columns(snapshot: &CatalogSnapshot, object: u32) -> Option<String> {
    snapshot
        .extended_statistics
        .values()
        .flatten()
        .find(|found| hashed_oid(STATISTIC_EXT_OIDS, &found.name) == object)
        .map(|found| found.columns.join(", "))
}

/// The OID of the statistics object `name`.
pub(super) fn statistics_object_oid(name: &str) -> u32 {
    hashed_oid(STATISTIC_EXT_OIDS, name)
}

/// What a statistics object gathers, as the letters `stxkind` holds.
pub(super) fn statistics_kinds(kinds: u8) -> Value {
    let letters = [
        (crate::extended_statistics::KIND_NDISTINCT, "d"),
        (crate::extended_statistics::KIND_DEPENDENCIES, "f"),
        (crate::extended_statistics::KIND_MCV, "m"),
    ];
    list(
        ArrayElement::InternalChar,
        letters
            .iter()
            .filter(|(kind, _)| kinds & kind != 0)
            .map(|(_, letter)| text(letter))
            .collect(),
    )
}

/// The OID of the publication `name`.
pub(super) fn publication_oid(name: &str) -> u32 {
    hashed_oid(PUBLICATION_OIDS, name)
}

/// The OID of the operator family `family` a user made for the access method `method`.
pub(super) fn user_family_oid(method: &str, family: &str) -> u32 {
    hashed_oid(OPERATOR_CLASS_OIDS, &format!("family\0{method}\0{family}"))
}

const PUBLICATION_OIDS: u32 = 0x5300_0000;
const PUBLICATION_REL_OIDS: u32 = 0x5400_0000;

const TABLESPACE_OIDS: u32 = 0x3D00_0000;
const USER_AGGREGATE_OIDS: u32 = 0x4300_0000;
const COLLATION_OIDS: u32 = 0x4100_0000;
const OPERATOR_CLASS_OIDS: u32 = 0x4200_0000;
const ACCESS_METHOD_OIDS: u32 = 0x3E00_0000;
const PG_CLASS_OID: u32 = 1259;
const PG_NAMESPACE_OID: u32 = 2615;
const PG_AUTHID_OID: u32 = 1260;
const PG_PROC_OID: u32 = 1255;

/// The object identifier of a collation a user made.
pub(super) fn user_collation_oid(name: &str) -> u32 {
    hashed_oid(COLLATION_OIDS, name)
}

pub(crate) fn hashed_oid(base: u32, text: &str) -> u32 {
    let hash = text.bytes().fold(0x811c_9dc5u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    base + (hash & 0x00ff_ffff)
}

fn large_object_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .large_object_pages
        .iter()
        .map(|page| {
            Row::new(CatalogRelation::LargeObject)
                .set("loid", oid(page.oid))
                .set(
                    "pageno",
                    Value::Integer(i32::try_from(page.page).unwrap_or(i32::MAX)),
                )
                .set("data", Value::Bytea(page.bytes.clone()))
                .done()
        })
        .collect()
}

fn large_object_metadata_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .large_objects
        .iter()
        .map(|object| {
            Row::new(CatalogRelation::LargeObjectMetadata)
                .set("oid", oid(object.oid))
                .set(
                    "lomowner",
                    oid(super::policies::role_oid(snapshot, &object.owner)),
                )
                .set("lomacl", Value::Null)
                .done()
        })
        .collect()
}

fn publication_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .publications
        .iter()
        .map(|publication| {
            Row::new(CatalogRelation::Publication)
                .set("oid", oid(publication_oid(&publication.name)))
                .set("pubname", text(&publication.name))
                .set("pubowner", oid(oids::SESSION_USER))
                .set("puballtables", flag(publication.all_tables))
                .set("pubinsert", flag(publication.publishes_insert()))
                .set("pubupdate", flag(publication.publishes_update()))
                .set("pubdelete", flag(publication.publishes_delete()))
                .set("pubtruncate", flag(publication.publishes_truncate()))
                .set(
                    "pubviaroot",
                    flag(publication.publishes_via_partition_root()),
                )
                .set(
                    "pubgencols",
                    Value::Text(
                        if publication.publishes_generated_columns() {
                            "s"
                        } else {
                            "n"
                        }
                        .to_owned(),
                    ),
                )
                .done()
        })
        .collect()
}

fn publication_rel_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for publication in &snapshot.publications {
        for table in &publication.tables {
            let Some(relation) = snapshot.table_oid(table) else {
                continue;
            };
            let definition = snapshot
                .table_named(table)
                .and_then(|at| snapshot.relations.get(at))
                .and_then(|entry| entry.table());
            let attributes = publication
                .column_lists
                .iter()
                .find(|(listed, _)| listed == table)
                .zip(definition)
                .map(|((_, columns), definition)| {
                    vector(
                        ArrayElement::Int2Vector,
                        columns
                            .iter()
                            .filter_map(|column| {
                                definition
                                    .columns
                                    .iter()
                                    .position(|own| own.name == *column)
                            })
                            .map(|at| small(at as i64 + 1))
                            .collect(),
                    )
                })
                .unwrap_or(Value::Null);
            let qualifier = publication
                .row_filters
                .iter()
                .find(|(filtered, _)| filtered == table)
                .map_or(Value::Null, |(_, expression)| text(expression));
            rows.push(
                Row::new(CatalogRelation::PublicationRel)
                    .set(
                        "oid",
                        oid(hashed_oid(
                            PUBLICATION_REL_OIDS,
                            &format!("{}\0{table}", publication.name),
                        )),
                    )
                    .set(
                        "prpubid",
                        oid(hashed_oid(PUBLICATION_OIDS, &publication.name)),
                    )
                    .set("prrelid", oid(relation))
                    .set("prqual", qualifier)
                    .set("prattrs", attributes)
                    .done(),
            );
        }
    }
    rows
}

fn role_row(name: &str, role: u32, everything: bool) -> Vec<Value> {
    Row::new(CatalogRelation::Roles)
        .set("rolname", text(name))
        .set("rolsuper", flag(everything))
        .set("rolinherit", flag(true))
        .set("rolcreaterole", flag(everything))
        .set("rolcreatedb", flag(everything))
        .set("rolcanlogin", flag(everything))
        .set("rolreplication", flag(everything))
        .set("rolconnlimit", int(-1))
        .set("rolpassword", text("********"))
        .set("rolbypassrls", flag(everything))
        .set("oid", oid(role))
        .done()
}

fn role_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let stored = |name: &str| snapshot.stored_roles.iter().any(|role| role.name == name);
    let mut rows = Vec::new();
    if !stored(&snapshot.user) {
        rows.push(role_row(&snapshot.user, oids::SESSION_USER, true));
    }
    for (role, name) in oids::PREDEFINED_ROLES {
        if name != snapshot.user && !stored(name) {
            rows.push(role_row(name, role, false));
        }
    }
    for role in &snapshot.stored_roles {
        let oid_of_role = if role.name == snapshot.user {
            oids::SESSION_USER
        } else {
            crate::roles::role_oid(&role.name)
        };
        let account = snapshot.role_accounts.get(&role.name);
        rows.push(
            Row::new(CatalogRelation::Roles)
                .set("rolname", text(&role.name))
                .set("rolsuper", flag(role.superuser))
                .set(
                    "rolinherit",
                    flag(account.is_none_or(|account| !account.keeps_apart)),
                )
                .set(
                    "rolcreaterole",
                    flag(role.superuser || account.is_some_and(|account| account.creates_roles)),
                )
                .set("rolcreatedb", flag(role.superuser || role.create_database))
                .set("rolcanlogin", flag(role.login))
                .set(
                    "rolreplication",
                    flag(role.superuser || account.is_some_and(|account| account.replicates)),
                )
                .set(
                    "rolvaliduntil",
                    account
                        .and_then(|account| account.valid_until)
                        .map_or(Value::Null, Value::TimestampTz),
                )
                .set(
                    "rolconnlimit",
                    snapshot
                        .role_connection_limits
                        .get(&role.name)
                        .map_or(int(-1), |limit| int(i64::from(*limit))),
                )
                .set("rolpassword", text("********"))
                .set(
                    "rolbypassrls",
                    flag(role.superuser || role.bypass_row_security),
                )
                .set("oid", oid(oid_of_role))
                .done(),
        );
    }
    rows
}

fn am_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let added: Vec<(u32, String, &str)> = snapshot
        .access_methods
        .iter()
        .map(|method| {
            (
                hashed_oid(ACCESS_METHOD_OIDS, &method.name),
                method.name.clone(),
                method.kind.code(),
            )
        })
        .collect();
    [
        (oids::HEAP, "heap", "t"),
        (oids::BTREE, "btree", "i"),
        (HASH, "hash", "i"),
        (GIST, "gist", "i"),
        (GIN, "gin", "i"),
        (SPGIST, "spgist", "i"),
        (BRIN, "brin", "i"),
        (BLOOM, "bloom", "i"),
    ]
    .into_iter()
    .map(|(id, name, kind)| (id, name.to_owned(), kind))
    .chain(added)
    .map(|(id, name, kind)| {
        Row::new(CatalogRelation::Am)
            .set("oid", oid(id))
            .set("amname", text(&name))
            .set("amhandler", regproc_none())
            .set("amtype", text(kind))
            .done()
    })
    .collect()
}

fn unquoted_parts(written: &str) -> Vec<String> {
    let base = written.split('(').next().unwrap_or_default();
    base.split('.')
        .map(|part| {
            let part = part.trim();
            match part
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
            {
                Some(quoted) => quoted.replace("\"\"", "\""),
                None => part.to_lowercase(),
            }
        })
        .collect()
}

pub(super) fn labeled_object(
    snapshot: &CatalogSnapshot,
    kind: &str,
    written: &str,
) -> (u32, u32, i32, u32, String) {
    let parts = unquoted_parts(written);
    let relation = |schema: Option<&str>, name: &str| {
        snapshot
            .find_relation(schema, name)
            .and_then(|at| snapshot.relations.get(at))
    };
    match kind {
        "table" | "view" | "materialized view" | "sequence" | "foreign table" => {
            let found = match parts.as_slice() {
                [schema, name] => relation(Some(schema), name),
                [name] => relation(None, name),
                _ => None,
            };
            found.map_or((0, PG_CLASS_OID, 0, 0, written.to_owned()), |entry| {
                (
                    entry.oid,
                    PG_CLASS_OID,
                    0,
                    entry.namespace,
                    format!("{}.{}", entry.schema, entry.name),
                )
            })
        }
        "column" => {
            let (table, column) = match parts.as_slice() {
                [schema, table, column] => (relation(Some(schema), table), column.as_str()),
                [table, column] => (relation(None, table), column.as_str()),
                _ => (None, ""),
            };
            table
                .and_then(|entry| {
                    let position = entry
                        .table()?
                        .columns
                        .iter()
                        .position(|found| found.name == column)?;
                    Some((
                        entry.oid,
                        PG_CLASS_OID,
                        position as i32 + 1,
                        entry.namespace,
                        format!("{}.{}.{column}", entry.schema, entry.name),
                    ))
                })
                .unwrap_or((0, PG_CLASS_OID, 0, 0, written.to_owned()))
        }
        "schema" => snapshot
            .schema_named(parts.first().map_or("", String::as_str))
            .map_or((0, PG_NAMESPACE_OID, 0, 0, written.to_owned()), |schema| {
                (schema.oid, PG_NAMESPACE_OID, 0, 0, schema.name.clone())
            }),
        "role" => {
            let name = parts.first().cloned().unwrap_or_default();
            (crate::roles::role_oid(&name), PG_AUTHID_OID, 0, 0, name)
        }
        "function" | "procedure" | "aggregate" | "routine" => {
            let (schema, name) = match parts.as_slice() {
                [schema, name] => (Some(schema.as_str()), name.as_str()),
                [name] => (None, name.as_str()),
                _ => (None, ""),
            };
            snapshot.routines_named(schema, name).first().map_or(
                (0, PG_PROC_OID, 0, 0, written.to_owned()),
                |routine| {
                    (
                        routine.oid,
                        PG_PROC_OID,
                        0,
                        routine.namespace,
                        written.to_owned(),
                    )
                },
            )
        }
        _ => (0, 0, 0, 0, written.to_owned()),
    }
}

fn seclabel_rows(snapshot: &CatalogSnapshot, view: bool) -> Vec<Vec<Value>> {
    snapshot
        .security_labels
        .iter()
        .map(|label| {
            let (object, class, sub, namespace, shown) =
                labeled_object(snapshot, &label.object_kind, &label.object_name);
            if view {
                Row::new(CatalogRelation::SecLabels)
                    .set("objoid", oid(object))
                    .set("classoid", oid(class))
                    .set("objsubid", Value::Integer(sub))
                    .set("objtype", text(&label.object_kind))
                    .set("objnamespace", oid(namespace))
                    .set("objname", text(&shown))
                    .set("provider", text(crate::pg_objects::LABEL_PROVIDER))
                    .set("label", text(&label.label))
                    .done()
            } else {
                Row::new(CatalogRelation::SecLabel)
                    .set("objoid", oid(object))
                    .set("classoid", oid(class))
                    .set("objsubid", Value::Integer(sub))
                    .set("provider", text(crate::pg_objects::LABEL_PROVIDER))
                    .set("label", text(&label.label))
                    .done()
            }
        })
        .collect()
}

fn collation_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows: Vec<Vec<Value>> = [
        (oids::DEFAULT_COLLATION, "default", "d", -1, None),
        (oids::C_COLLATION, "C", "c", -1, Some("C")),
        (951, "POSIX", "c", -1, Some("POSIX")),
        (962, "ucs_basic", "c", 6, Some("C")),
    ]
    .into_iter()
    .map(|(id, name, provider, encoding, locale)| {
        let locale = locale.map_or(Value::Null, text);
        Row::new(CatalogRelation::Collation)
            .set("oid", oid(id))
            .set("collname", text(name))
            .set("collnamespace", oid(oids::PG_CATALOG))
            .set("collowner", oid(oids::SESSION_USER))
            .set("collprovider", text(provider))
            .set("collisdeterministic", flag(true))
            .set("collencoding", int(encoding))
            .set("collcollate", locale.clone())
            .set("collctype", locale)
            .done()
    })
    .collect();
    rows.extend(snapshot.user_collations.iter().map(|collation| {
        let icu = collation.provider == "icu";
        Row::new(CatalogRelation::Collation)
            .set("oid", oid(user_collation_oid(&collation.name)))
            .set("collname", text(&collation.name))
            .set("collnamespace", oid(oids::PUBLIC))
            .set("collowner", oid(oids::SESSION_USER))
            .set("collprovider", text(if icu { "i" } else { "c" }))
            .set("collisdeterministic", flag(collation.deterministic))
            .set("collencoding", int(-1))
            .set(
                "collcollate",
                if icu {
                    Value::Null
                } else {
                    text(&collation.target)
                },
            )
            .set(
                "collctype",
                if icu {
                    Value::Null
                } else {
                    text(&collation.target)
                },
            )
            .set(
                "colliculocale",
                if icu {
                    text(&collation.target)
                } else {
                    Value::Null
                },
            )
            .done()
    }));
    rows
}

fn operator_class_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .operator_classes
        .iter()
        .map(|class| {
            let method = match class.method.as_str() {
                "btree" => oids::BTREE,
                "hash" => HASH,
                "gist" => GIST,
                "gin" => GIN,
                "spgist" => SPGIST,
                "brin" => BRIN,
                "bloom" => BLOOM,
                _ => 0,
            };
            Row::new(CatalogRelation::Opclass)
                .set(
                    "oid",
                    oid(hashed_oid(
                        OPERATOR_CLASS_OIDS,
                        &format!("{}\0{}", class.method, class.name),
                    )),
                )
                .set("opcmethod", oid(method))
                .set("opcname", text(&class.name))
                .set("opcnamespace", oid(oids::PUBLIC))
                .set("opcowner", oid(oids::SESSION_USER))
                .set(
                    "opcfamily",
                    oid(user_family_oid(&class.method, &class.family)),
                )
                .set(
                    "opcintype",
                    oid(crate::pg_objects::type_oid_named(&class.type_name)),
                )
                .set("opcdefault", flag(class.default))
                .set("opckeytype", oid(0))
                .done()
        })
        .collect()
}

fn buffer_cache_rows() -> Vec<Vec<Value>> {
    let Some(summary) = crate::diagnostics::cache() else {
        return Vec::new();
    };
    (0..summary.frames)
        .map(|frame| {
            let used = frame < summary.cached_pages;
            Row::new(CatalogRelation::BufferCache)
                .set(
                    "bufferid",
                    Value::Integer(i32::try_from(frame + 1).unwrap_or(i32::MAX)),
                )
                .set(
                    "isdirty",
                    if used {
                        flag(frame < summary.dirty_pages)
                    } else {
                        Value::Null
                    },
                )
                .set("pinning_backends", Value::Integer(0))
                .done()
        })
        .collect()
}

const RULE_OIDS: u32 = 0x5C00_0000;
const VIEW_RULE: &str = "_RETURN";

/// A rule as `pg_rewrite` holds it: one that `CREATE RULE` made, or the one every view has.
pub(super) struct RuleWithOid {
    pub(super) oid: u32,
    pub(super) table: u32,
    pub(super) name: String,
    pub(super) event: &'static str,
    pub(super) instead: bool,
    pub(super) conditional: bool,
    pub(super) definition: String,
}

/// The event of a written rule, whether it runs instead, and whether it has a condition.
fn rule_parts(definition: &str) -> (&'static str, bool, bool) {
    let tokens = crate::lexer::tokenize(definition).unwrap_or_default();
    let words: Vec<String> = tokens
        .iter()
        .map(|token| match &token.kind {
            crate::lexer::TokenKind::Word(word) => word.to_ascii_lowercase(),
            _ => String::new(),
        })
        .collect();
    let after = |wanted: &str, from: usize| {
        words
            .iter()
            .enumerate()
            .skip(from)
            .find(|(_, word)| *word == wanted)
            .map(|(at, _)| at + 1)
    };
    let on = after("on", 0).unwrap_or(0);
    let event = match words.get(on).map(String::as_str) {
        Some("update") => "UPDATE",
        Some("delete") => "DELETE",
        Some("select") => "SELECT",
        _ => "INSERT",
    };
    let action = after("do", on).unwrap_or(words.len());
    let instead = words.get(action).is_some_and(|word| word == "instead");
    let conditional = words
        .get(on..action)
        .is_some_and(|between| between.iter().any(|word| word == "where"));
    (event, instead, conditional)
}

/// Every rule, those of the views first.
pub(super) fn rules_with_oids(snapshot: &CatalogSnapshot) -> Vec<RuleWithOid> {
    let of_views = snapshot
        .relations
        .iter()
        .filter_map(|entry| match &entry.source {
            RelationSource::View(view) => Some(RuleWithOid {
                oid: hashed_oid(RULE_OIDS, &format!("{}\0{VIEW_RULE}", entry.internal)),
                table: entry.oid,
                name: VIEW_RULE.to_owned(),
                event: "SELECT",
                instead: true,
                conditional: false,
                definition: format!(
                    "CREATE RULE \"{VIEW_RULE}\" AS\n    ON SELECT TO {} DO INSTEAD {};",
                    snapshot.qualified_name(snapshot.find_internal(&entry.internal)?),
                    view.shown_query()?.trim_end_matches(';')
                ),
            }),
            _ => None,
        });
    let written = snapshot.rules.iter().filter_map(|rule| {
        let (event, instead, conditional) = rule_parts(&rule.definition);
        Some(RuleWithOid {
            oid: hashed_oid(RULE_OIDS, &format!("{}\0{}", rule.table, rule.name)),
            table: snapshot
                .relations
                .get(snapshot.find_internal(&rule.table)?)?
                .oid,
            name: rule.name.clone(),
            event,
            instead,
            conditional,
            definition: format!("CREATE {};", rule.definition),
        })
    });
    of_views.chain(written).collect()
}

fn rewrite_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    rules_with_oids(snapshot)
        .iter()
        .map(|rule| {
            let event = match rule.event {
                "SELECT" => "1",
                "UPDATE" => "2",
                "INSERT" => "3",
                _ => "4",
            };
            Row::new(CatalogRelation::Rewrite)
                .set("oid", oid(rule.oid))
                .set("rulename", text(&rule.name))
                .set("ev_class", oid(rule.table))
                .set("ev_type", text(event))
                .set("ev_enabled", text("O"))
                .set("is_instead", flag(rule.instead))
                .done()
        })
        .collect()
}

fn rule_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .rules
        .iter()
        .map(|rule| {
            Row::new(CatalogRelation::Rules)
                .set("schemaname", text(crate::schemas::schema_of(&rule.table)))
                .set("tablename", text(crate::schemas::base_name(&rule.table)))
                .set("rulename", text(&rule.name))
                .set("definition", text(&format!("CREATE {};", rule.definition)))
                .done()
        })
        .collect()
}

fn sequence_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .relations
        .iter()
        .filter_map(|entry| {
            let RelationSource::Sequence(sequence) = &entry.source else {
                return None;
            };
            Some(
                Row::new(CatalogRelation::Sequence)
                    .set("seqrelid", oid(entry.oid))
                    .set("seqtypid", oid(oids::type_oid(sequence.sql_type)))
                    .set("seqstart", Value::BigInt(sequence.start))
                    .set("seqincrement", Value::BigInt(sequence.increment))
                    .set("seqmax", Value::BigInt(sequence.max))
                    .set("seqmin", Value::BigInt(sequence.min))
                    .set("seqcache", Value::BigInt(sequence.cache))
                    .set("seqcycle", flag(sequence.cycle))
                    .done(),
            )
        })
        .collect()
}

fn depend_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .relations
        .iter()
        .filter_map(|entry| {
            let RelationSource::Sequence(sequence) = &entry.source else {
                return None;
            };
            let (table, column) = sequence.owned_by.as_ref()?;
            let owner_at = snapshot.table_named(table)?;
            let owner = snapshot.relations.get(owner_at)?;
            let owner_table = owner.table()?;
            let position = owner_table.column_index(column)?;
            let number = position + 1;
            let dependency = if owner_table.identity_of(position).is_some() {
                "i"
            } else {
                "a"
            };
            Some(
                Row::new(CatalogRelation::Depend)
                    .set("classid", oid(PG_CLASS))
                    .set("objid", oid(entry.oid))
                    .set("objsubid", int(0))
                    .set("refclassid", oid(PG_CLASS))
                    .set("refobjid", oid(owner.oid))
                    .set("refobjsubid", int(number as i64))
                    .set("deptype", text(dependency))
                    .done(),
            )
        })
        .collect()
}

fn db_role_setting_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let Ok(pairs) = crate::roles::every_role_setting(&snapshot.access) else {
        return Vec::new();
    };
    pairs
        .into_iter()
        .map(|(role, database, settings)| {
            let database_oid = match database.as_str() {
                "" => 0,
                name if name == snapshot.database => oids::DATABASE,
                name => other_database_oid(name),
            };
            let role_oid = if role.is_empty() {
                0
            } else {
                crate::roles::role_oid(&role)
            };
            let config = settings
                .into_iter()
                .map(|(name, value)| Value::Text(format!("{name}={value}")))
                .collect();
            Row::new(CatalogRelation::DbRoleSetting)
                .set("setdatabase", oid(database_oid))
                .set("setrole", oid(role_oid))
                .set(
                    "setconfig",
                    Value::Array(Box::new(ArrayValue::new(ArrayElement::Text, config))),
                )
                .done()
        })
        .collect()
}

fn tablespace_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    [
        (
            oids::DEFAULT_TABLESPACE,
            "pg_default".to_owned(),
            oids::SESSION_USER,
        ),
        (1664, "pg_global".to_owned(), oids::SESSION_USER),
    ]
    .into_iter()
    .chain(snapshot.tablespaces.iter().map(|tablespace| {
        (
            hashed_oid(TABLESPACE_OIDS, &tablespace.name),
            tablespace.name.clone(),
            super::policies::role_oid(snapshot, &tablespace.owner),
        )
    }))
    .map(|(id, name, owner)| {
        Row::new(CatalogRelation::Tablespace)
            .set("oid", oid(id))
            .set("spcname", text(&name))
            .set("spcowner", oid(owner))
            .done()
    })
    .collect()
}

fn time_zone_name_rows() -> Vec<Vec<Value>> {
    let now = crate::datetime::statement_now();
    crate::time_zones::region_names()
        .into_iter()
        .filter_map(|name| {
            let zone = crate::time_zones::TimeZone::region(name)?;
            let offset = zone.offset_at(now);
            Some(
                Row::new(CatalogRelation::TimezoneNames)
                    .set("name", text(name))
                    .set(
                        "abbrev",
                        text(&zone.abbreviation_at(now).unwrap_or_default()),
                    )
                    .set("utc_offset", offset_interval(offset))
                    .set("is_dst", flag(zone.is_dst_at(now)))
                    .done(),
            )
        })
        .collect()
}

fn offset_interval(offset: i32) -> Value {
    Value::Interval(crate::interval::Interval {
        months: 0,
        days: 0,
        micros: i64::from(offset) * crate::datetime::MICROS_PER_SECOND,
    })
}

fn time_zone_abbreviation_rows() -> Vec<Vec<Value>> {
    crate::time_zones::abbreviation_rows(crate::datetime::statement_now())
        .into_iter()
        .map(|row| {
            Row::new(CatalogRelation::TimezoneAbbrevs)
                .set("abbrev", text(row.abbreviation))
                .set("utc_offset", offset_interval(row.offset))
                .set("is_dst", flag(row.is_dst))
                .done()
        })
        .collect()
}

fn setting_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .settings
        .all()
        .into_iter()
        .map(|(name, setting, description)| {
            let row = Row::new(CatalogRelation::Settings)
                .set("name", text(&name))
                .set("short_desc", text(&description))
                .set("pending_restart", flag(false));
            let Some(parameter) = crate::postgresql_settings::named(&name) else {
                let context = if crate::settings::Settings::changeable(&name) {
                    "user"
                } else {
                    "internal"
                };
                return row
                    .set("setting", text(&setting))
                    .set("category", text("Customized Options"))
                    .set("context", text(context))
                    .set("vartype", text("string"))
                    .set("source", text("session"))
                    .set("reset_val", text(&setting))
                    .done();
            };
            let optional = |value: &str| {
                if value.is_empty() {
                    Value::Null
                } else {
                    text(value)
                }
            };
            let setting = parameter.in_base_unit(&setting);
            let default = snapshot.settings.default_of(&name).map_or_else(
                || parameter.default_in_base_unit().to_owned(),
                |default| parameter.in_base_unit(&default),
            );
            let choices = parameter.choices();
            let source = if setting == default {
                "default"
            } else {
                "session"
            };
            let context = if crate::settings::Settings::changeable(&name) {
                parameter.context.name()
            } else {
                "internal"
            };
            row.set("setting", text(&setting))
                .set("unit", optional(parameter.unit))
                .set("category", text(parameter.category))
                .set("context", text(context))
                .set("vartype", text(parameter.type_name()))
                .set("source", text(source))
                .set("min_val", optional(parameter.least))
                .set("max_val", optional(parameter.most))
                .set(
                    "enumvals",
                    if choices.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(Box::new(ArrayValue::new(
                            ArrayElement::Text,
                            choices.into_iter().map(text).collect(),
                        )))
                    },
                )
                .set("boot_val", text(&default))
                .set("reset_val", text(&default))
                .done()
        })
        .collect()
}
