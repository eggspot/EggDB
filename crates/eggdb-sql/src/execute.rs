use crate::aggregate::{self, shape_of};
use crate::assigned_rows::{AssignedRow, assigned_field};
use crate::ast::{
    BinaryOperator, ConflictResolution, ConflictTarget, ConstraintKind, CreateTable, Delete, Expr,
    ExprKind, Insert, InsertSource, InsertValue, Name, OnDuplicate, OrderItem, Overriding, Select,
    SelectItem, TableReference, Update,
};
use crate::conflict_resolution::{
    conflict_resolution_applies, settle_row_constraints, write_updated_rows_resolving_conflicts,
};
use crate::constraints::{self, PreparedChecks, RowChange};
use crate::dialect::Dialect;
use crate::encoding::{
    Column, IdentityGeneration, IdentitySeed, MAX_COLUMNS, TableDefinition, ViewDefinition,
    decode_meta, decode_row, decode_row_into, encode_column_key, encode_meta, is_view_record,
    meta_key, prefix_end, rows_prefix, table_key,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{
    Evaluator, Scope, Source, check_columns, children_mut, compare_truth, output_name,
    reject_aggregates,
};
use crate::index_expressions::without_places;
use crate::indexes;
use crate::join::{self, JoinedRows, RowCountHints};
use crate::lexer::tokenize_in;
use crate::memory::WorkMemory;
use crate::mysql_errors::Warning;
use crate::parser::{LiteralRows, LiteralToken, Parser};
use crate::plan::{self, Access, OrderRequest, Path};
use crate::row_versions::{self, RowLayout};
use crate::session::{OutputColumn, QueryResult};
use crate::statement_image::{BeforeStatement, RememberingWrite, RowsRead};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::subquery::Correlation;
use crate::triggers::{Firing, RowOutcome, TriggerEvent};
use crate::types::{Conversion, SqlType, Value, compare_values, convert, equality_key};
use crate::typing;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) type TieCheck<'a, K> = Option<&'a dyn Fn(&K, &K) -> bool>;

const DELETE_BATCH: usize = 1024;

pub(crate) fn undefined_table(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_TABLE,
        format!("relation \"{}\" does not exist", name.text),
    )
    .at(name.position)
}

const CACHED_TABLES: usize = 256;

struct CachedTable {
    bytes: Vec<u8>,
    relation: Relation,
    checked_at: Option<u64>,
    needs_catalog: bool,
    needs_user_types: bool,
    needs_text_search: bool,
}

fn stored_expressions_need_user_types(relation: &Relation) -> bool {
    match relation {
        Relation::Table(table) => crate::user_types::table_needs_registry(table),
        Relation::View(_) => true,
    }
}

pub(crate) fn column_storage(
    sql_type: SqlType,
    position: usize,
) -> SqlResult<(SqlType, Option<u32>)> {
    match sql_type {
        SqlType::Defined(defined) if defined.kind == crate::types::DefinedKind::Domain => {
            let base = crate::user_types::domain_base(defined.oid).ok_or_else(|| {
                SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("type with OID {} does not exist", defined.oid),
                )
                .at(position)
            })?;
            Ok((base, Some(defined.oid)))
        }
        SqlType::Defined(defined) if defined.oid == crate::records::RECORD_OID => {
            Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "column cannot be of type record",
            )
            .at(position))
        }
        SqlType::Array(crate::arrays::ArrayElement::RefCursor) => {
            Ok((SqlType::Array(crate::arrays::ArrayElement::Text), None))
        }
        SqlType::Array(element) if !element.is_storable() => {
            Err(crate::arrays::unsupported_element(element.sql_type()).at(position))
        }
        SqlType::Catalog(crate::pg_catalog::CatalogType::RefCursor) => {
            Ok((SqlType::Defined(crate::types::DefinedType::REFCURSOR), None))
        }
        other => Ok((other, None)),
    }
}

fn stored_expressions_need_catalog(relation: &Relation) -> bool {
    match relation {
        Relation::Table(table) => table_needs_catalog(table),
        Relation::View(view) => crate::pg_catalog::text_needs_catalog(&view.query),
    }
}

fn stored_expressions_need_text_search(relation: &Relation) -> bool {
    match relation {
        Relation::Table(table) => table
            .columns
            .iter()
            .filter_map(|column| column.default.as_deref())
            .chain(table.checks.iter().map(|check| check.expression.as_str()))
            .chain(
                table
                    .generated
                    .iter()
                    .map(|generated| generated.expression.as_str()),
            )
            .any(crate::text_search_catalog::text_mentions_text_search),
        Relation::View(view) => crate::text_search_catalog::text_mentions_text_search(&view.query),
    }
}

pub(crate) fn table_needs_catalog(table: &TableDefinition) -> bool {
    table
        .columns
        .iter()
        .filter_map(|column| column.default.as_deref())
        .chain(table.checks.iter().map(|check| check.expression.as_str()))
        .any(crate::pg_catalog::text_needs_catalog)
}

#[derive(Clone)]
pub(crate) enum Relation {
    Table(Arc<TableDefinition>),
    View(Arc<ViewDefinition>),
}

#[derive(Default)]
pub(crate) struct TableCache {
    /// The isolation of the transaction block this cache serves, while it runs beside other
    /// writers: every table it reads or writes is checked against the level the table asks for
    /// (#143).
    pub(crate) concurrent_block: Option<crate::store::ConcurrentIsolation>,
    entries: HashMap<String, CachedTable>,
    row_counts: RowCountHints,
    pub(crate) triggers: crate::triggers::TriggerCache,
    pub(crate) routines: crate::routines::RoutineCache,
    pub(crate) partitions: crate::partitions::PartitionCache,
    pub(crate) inheritance: crate::inheritance::InheritanceCache,
    pub(crate) view_registries: crate::materialized_views::RegistriesSeen,
}

impl TableCache {
    /// The definition of the table `name` as the last read of it found it.
    pub(crate) fn last_seen(&self, name: &str) -> Option<Arc<TableDefinition>> {
        match &self.entries.get(name)?.relation {
            Relation::Table(table) => Some(Arc::clone(table)),
            Relation::View(_) => None,
        }
    }

    pub(crate) fn relation(
        &mut self,
        reader: &dyn KeyValueRead,
        name: &str,
    ) -> SqlResult<Option<Relation>> {
        crate::pg_catalog::load_if_wanted(reader)?;
        crate::text_search_catalog::load_if_wanted(reader)?;
        if crate::temp_tables::is_temp_table(name) {
            let Some((definition, needs_catalog)) =
                crate::temp_tables::temp_definition_and_catalog_need(name)
            else {
                return Ok(None);
            };
            if needs_catalog {
                crate::pg_catalog::load_for_stored_expressions(reader)?;
            }
            return Ok(Some(Relation::Table(definition)));
        }
        let version = reader.committed_version();
        if let Some(cached) = self.entries.get(name)
            && version.is_some()
            && cached.checked_at == version
        {
            return Self::loaded(reader, cached);
        }
        let Some(bytes) = reader.get(&table_key(name))? else {
            return Ok(None);
        };
        if let Some(cached) = self.entries.get_mut(name)
            && cached.bytes == bytes
        {
            cached.checked_at = version;
            return Self::loaded(reader, cached);
        }
        let relation = if is_view_record(&bytes) {
            Relation::View(Arc::new(ViewDefinition::decode(name, &bytes)?))
        } else {
            Relation::Table(Arc::new(TableDefinition::decode(name, &bytes)?))
        };
        if self.entries.len() >= CACHED_TABLES {
            self.entries.clear();
        }
        let cached = CachedTable {
            bytes,
            needs_catalog: stored_expressions_need_catalog(&relation),
            needs_user_types: stored_expressions_need_user_types(&relation),
            needs_text_search: stored_expressions_need_text_search(&relation),
            relation,
            checked_at: version,
        };
        let found = Self::loaded(reader, &cached);
        self.entries.insert(name.to_owned(), cached);
        found
    }

    fn loaded(reader: &dyn KeyValueRead, cached: &CachedTable) -> SqlResult<Option<Relation>> {
        if cached.needs_catalog {
            crate::pg_catalog::load_for_stored_expressions(reader)?;
        }
        if cached.needs_user_types {
            crate::user_types::ensure_loaded(reader)?;
        }
        if cached.needs_text_search {
            crate::text_search_catalog::load_now(reader)?;
        }
        if let Relation::Table(table) = &cached.relation {
            crate::column_encryption::ensure_loaded(reader, table)?;
        }
        Ok(Some(cached.relation.clone()))
    }

    pub(crate) fn table(
        &mut self,
        reader: &dyn KeyValueRead,
        name: &str,
    ) -> SqlResult<Option<Arc<TableDefinition>>> {
        match self.relation(reader, name)? {
            Some(Relation::Table(table)) => {
                if let Some(isolation) = self.concurrent_block {
                    crate::table_settings::check_isolation(reader, &table.name, isolation)?;
                }
                Ok(Some(table))
            }
            Some(Relation::View(_)) => Err(crate::views::not_a_table(name)),
            None => Ok(None),
        }
    }

    pub(crate) fn require_target(
        &mut self,
        reader: &dyn KeyValueRead,
        name: &Name,
        verb: &str,
    ) -> SqlResult<Arc<TableDefinition>> {
        match self
            .relation(reader, &name.text)
            .map_err(|error| error.at_if_unplaced(name.position))?
        {
            Some(Relation::Table(table)) => {
                if let Some(isolation) = self.concurrent_block {
                    crate::table_settings::check_isolation(reader, &table.name, isolation)?;
                }
                crate::materialized_views::refuse_change(
                    reader,
                    &mut self.view_registries,
                    &table.name,
                    verb,
                )
                .map_err(|error| error.at_if_unplaced(name.position))?;
                Ok(table)
            }
            Some(Relation::View(_)) => {
                Err(crate::views::not_updatable(&name.text, verb).at(name.position))
            }
            None if matches!(verb, "insert into" | "update" | "delete from") => Err(
                crate::sequences::refuse_changing_sequence(reader, name, undefined_table(name)),
            ),
            None => Err(undefined_table(name)),
        }
    }

    pub(crate) fn require(
        &mut self,
        reader: &dyn KeyValueRead,
        name: &Name,
    ) -> SqlResult<Arc<TableDefinition>> {
        self.table(reader, &name.text)
            .map_err(|error| error.at_if_unplaced(name.position))?
            .ok_or_else(|| undefined_table(name))
    }
}

fn scope_of<'a>(table: &'a TableDefinition, reference: &'a TableReference) -> Scope<'a> {
    Scope::One(Source {
        table,
        label: reference.alias.as_deref().unwrap_or(&table.name),
        offset: 0,
    })
}

pub(crate) fn create_table(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateTable,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    if !create.likes.is_empty() {
        return crate::create_table_like::create_with_likes(writer, tables, create, dialect);
    }
    if crate::inheritance::concerns(create) {
        return crate::inheritance::create_table(writer, tables, create, dialect);
    }
    if crate::partition_ddl::wants(create) {
        return crate::partition_ddl::create_table(writer, tables, create, dialect);
    }
    if create.columns.len() > MAX_COLUMNS {
        return Err(SqlError::new(
            SqlState::TOO_MANY_COLUMNS,
            format!("tables can have at most {MAX_COLUMNS} columns"),
        ));
    }
    constraints::check_identifier(&create.name)?;
    let mut columns: Vec<Column> = Vec::new();
    let mut domains: Vec<crate::encoding::ColumnDomain> = Vec::new();
    let mut primary_key = Vec::new();
    let mut primary_key_position = None;
    for (index, definition) in create.columns.iter().enumerate() {
        constraints::check_identifier(&definition.name)?;
        if let Some((_, text)) = &definition.default {
            crate::sequences::check_default_sequences(writer, text)
                .map_err(|error| error.at_if_unplaced(definition.name.position))?;
        }
        if columns
            .iter()
            .any(|column| column.name == definition.name.text)
        {
            return Err(SqlError::new(
                SqlState::DUPLICATE_COLUMN,
                format!(
                    "column \"{}\" specified more than once",
                    definition.name.text
                ),
            )
            .at(definition.name.position));
        }
        if let Some((expr, _)) = &definition.default {
            check_default(expr)?;
        }
        if definition.primary_key {
            if primary_key_position.is_some() {
                return Err(multiple_primary_keys(create, definition.name.position));
            }
            primary_key_position = Some(definition.name.position);
            primary_key.push(index);
        }
        let (sql_type, domain) = column_storage(definition.sql_type, definition.name.position)?;
        if let Some(domain) = domain {
            domains.push(crate::encoding::ColumnDomain {
                column: index,
                oid: domain,
            });
        }
        columns.push(Column {
            name: definition.name.text.clone(),
            sql_type,
            not_null: definition.not_null,
            default: definition.default.as_ref().map(|(_, text)| text.clone()),
            auto_increment: definition.auto_increment,
        });
    }
    if let Some((names, position)) = &create.primary_key {
        if primary_key_position.is_some() {
            return Err(multiple_primary_keys(create, *position));
        }
        for name in names {
            let Some(index) = columns.iter().position(|column| column.name == name.text) else {
                return Err(SqlError::new(
                    SqlState::UNDEFINED_COLUMN,
                    format!("column \"{}\" named in key does not exist", name.text),
                )
                .at(name.position));
            };
            if !primary_key.contains(&index) {
                primary_key.push(index);
            }
        }
    }
    for &index in &primary_key {
        columns[index].not_null = true;
        let position = create
            .columns
            .get(index)
            .map_or(create.name.position, |column| column.name.position);
        indexes::check_orderable(columns[index].sql_type, position)?;
    }
    let owned_sequences = sequence_backed_columns(create, &mut columns, dialect)?;
    check_auto_increment(create, &columns, &primary_key)?;
    if crate::sequences::relation_exists(writer, &create.name.text)? {
        if create.if_not_exists {
            return Ok(QueryResult::command("CREATE TABLE").with_notice(format!(
                "NOTICE:  relation \"{}\" already exists, skipping",
                create.name.text
            )));
        }
        return Err(SqlError::new(
            SqlState::DUPLICATE_TABLE,
            format!("relation \"{}\" already exists", create.name.text),
        )
        .at(create.name.position));
    }
    let temporary = crate::temporary::is_temporary_name(&create.name.text);
    let (next_id, following) = if temporary {
        (crate::temporary::next_id(writer)?, None)
    } else {
        let next_id = match writer.get(&meta_key())? {
            Some(bytes) => decode_meta(&bytes)?,
            None => 1,
        };
        let following = next_id.checked_add(1).ok_or_else(|| {
            SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "the database has used every table identifier",
            )
        })?;
        (next_id, Some(following))
    };
    if crate::user_types::load(writer)?
        .named(crate::schemas::normalized(&create.name.text))
        .is_some()
    {
        return Err(SqlError::new(
            SqlState::DUPLICATE_OBJECT,
            format!(
                "type \"{}\" already exists",
                crate::schemas::base_name(&create.name.text)
            ),
        )
        .with_hint("A relation has an associated type of the same name, so you must use a name that doesn't conflict with any existing type.")
        .at(create.name.position));
    }
    let mut table = TableDefinition {
        id: next_id,
        name: create.name.text.clone(),
        columns,
        primary_key,
        domains,
        ..TableDefinition::default()
    };
    for (index, definition) in create.columns.iter().enumerate() {
        if definition.on_update_current_timestamp {
            table.set_on_update_current_timestamp(index, true);
        }
        let counted = table.columns[index].auto_increment;
        if definition.generated_always && counted {
            table.set_identity(index, Some(IdentityGeneration::Always));
        }
        if counted {
            table.identity_seed = definition.identity_seed;
        } else if definition.default.is_some() {
            table.set_default_dialect(index, definition.default_dialect);
        }
    }
    for (index, definition) in create.columns.iter().enumerate() {
        if let Some(asked) = &definition.encrypted {
            crate::column_encryption::define(writer, &mut table, index, asked)
                .map_err(|error| error.at_if_unplaced(definition.name.position))?;
        }
    }
    let generated: Vec<(usize, &crate::ast::GenerationSpec)> = create
        .columns
        .iter()
        .enumerate()
        .filter_map(|(index, definition)| definition.generated.as_ref().map(|spec| (index, spec)))
        .collect();
    if !generated.is_empty() {
        crate::generated_columns::define(&*writer, &mut table, &generated, dialect)?;
        crate::generated_columns::refuse_routine_calls(
            &*writer, tables, &table, &generated, dialect,
        )?;
        if dialect == Dialect::Sqlite {
            crate::generated_columns::sqlite_primary_key_refused(&table)?;
        }
        crate::generated_columns::virtual_index_refused(&table, &table.primary_key)?;
    }
    let specs = unique_columns(create).chain(create.indexes.iter().cloned());
    let mut others = None;
    for spec in specs {
        if others.is_none() {
            others = Some(indexes::every_table(writer)?);
        }
        let spec = crate::stored_expressions::settled_index(&*writer, &table, &spec)?;
        let orders = crate::operator_classes::orders_for(&*writer, &table, &spec, dialect)?;
        indexes::define_index(
            others.as_deref().unwrap_or(&[]),
            &mut table,
            &spec,
            dialect,
            spec.unique || spec.computed.without_overlaps,
            orders,
        )?;
    }
    if let Some(name) = &create.primary_key_name
        && !table.primary_key.is_empty()
        && *name.text != table.primary_key_constraint_name()
    {
        if table.constraint_name_taken(&name.text) {
            return Err(SqlError::new(
                SqlState::DUPLICATE_TABLE,
                format!("relation \"{}\" already exists", name.text),
            )
            .at(name.position));
        }
        table.primary_key_name = Some(name.text.clone());
    }
    let specs = create
        .columns
        .iter()
        .flat_map(|column| column.constraints.iter())
        .chain(create.constraints.iter());
    let mut foreign_keys = Vec::new();
    for spec in specs {
        match &spec.kind {
            ConstraintKind::Check { expr, text } => {
                constraints::define_check(&*writer, &mut table, spec, expr, text, dialect)?;
            }
            ConstraintKind::ForeignKey(key) => foreign_keys.push((spec, key)),
            ConstraintKind::NotNull(column) => {
                crate::not_null_constraints::define(&mut table, spec, column, dialect)?;
            }
            ConstraintKind::PrimaryKey(_)
            | ConstraintKind::Unique(_)
            | ConstraintKind::Exclude(_) => {}
        }
    }
    for (spec, key) in foreign_keys {
        if temporary != crate::temporary::is_temporary_name(&key.parent.text) {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                if temporary {
                    "constraints on temporary tables may reference only temporary tables"
                } else {
                    "constraints on permanent tables may reference only permanent tables"
                },
            )
            .at(spec.position));
        }
        constraints::define_foreign_key(writer, tables, &mut table, spec, key, dialect)?;
    }
    table.referenced = !constraints::referencing_tables(writer, &table.name)?.is_empty();
    if let Some(following) = following {
        writer.put(&meta_key(), &encode_meta(following))?;
    }
    if temporary {
        crate::temporary::record_action(
            writer,
            &table.name,
            create
                .temporary
                .unwrap_or(crate::ast::OnCommit::PreserveRows),
        )?;
    }
    crate::comments::forget_owner(writer, &table.name)?;
    crate::triggers::remove_table_triggers(writer, &table.name)?;
    crate::roles::forget_relation_access(writer, &table.name)?;
    crate::comments::store_created(writer, &table.name, create)?;
    writer.put(&table_key(&table.name), &table.encode())?;
    crate::roles::record_creator(writer, crate::roles::ObjectKind::Relation, &table.name)?;
    if create.lsm_storage {
        writer.store_prefix_in_lsm_tree(&rows_prefix(table.id))?;
    }
    crate::table_settings::set_unlogged(writer, &table.name, create.unlogged && !temporary)?;
    constraints::register_references(writer, tables, &table)?;
    for (index, options, identity) in owned_sequences {
        crate::alter::attach_owned_sequence(
            writer,
            tables,
            &table.name,
            crate::alter::OwnedSequence {
                column: &create.columns[index].name,
                sequence: None,
                options: &options,
                identity,
            },
            dialect,
        )?;
    }
    Ok(QueryResult::command("CREATE TABLE"))
}

fn sequence_backed_columns(
    create: &CreateTable,
    columns: &mut [Column],
    dialect: Dialect,
) -> SqlResult<
    Vec<(
        usize,
        crate::ast::SequenceOptions,
        Option<IdentityGeneration>,
    )>,
> {
    let generation = |definition: &crate::ast::ColumnDefinition| {
        Some(if definition.generated_always {
            IdentityGeneration::Always
        } else if definition.identity_on_null {
            IdentityGeneration::ByDefaultOnNull
        } else {
            IdentityGeneration::ByDefault
        })
    };
    let mut owned = Vec::new();
    for (index, definition) in create.columns.iter().enumerate() {
        if let Some(options) = &definition.sequence_identity {
            owned.push((index, options.clone(), generation(definition)));
        }
    }
    if dialect != Dialect::PostgreSql {
        return Ok(owned);
    }
    for (index, definition) in create.columns.iter().enumerate() {
        if !columns[index].auto_increment {
            continue;
        }
        columns[index].auto_increment = false;
        let options = crate::ast::SequenceOptions {
            start: definition.identity_seed.map(|seed| seed.seed),
            increment: definition.identity_seed.map(|seed| seed.increment),
            ..crate::ast::SequenceOptions::default()
        };
        let identity = if definition.serial {
            None
        } else {
            generation(definition)
        };
        owned.push((index, options, identity));
    }
    owned.sort_by_key(|(index, _, _)| *index);
    Ok(owned)
}

fn unique_columns(create: &CreateTable) -> impl Iterator<Item = crate::ast::IndexSpec> + '_ {
    create.columns.iter().filter_map(|column| {
        column.unique.as_ref().map(|name| crate::ast::IndexSpec {
            name: name.clone(),
            unique: true,
            nulls_not_distinct: column.unique_nulls_not_distinct,
            collations: Vec::new(),
            operator_classes: Vec::new(),
            columns: vec![column.name.clone()],
            position: column.name.position,
            method: crate::encoding::IndexMethod::BTree,
            sort_options: crate::encoding::SortOptions::default(),
            computed: crate::index_expressions::ComputedSpec::default(),
        })
    })
}

fn check_auto_increment(
    create: &CreateTable,
    columns: &[Column],
    primary_key: &[usize],
) -> SqlResult<()> {
    let auto: Vec<usize> = (0..columns.len())
        .filter(|&index| columns[index].auto_increment)
        .collect();
    let Some(&first) = auto.first() else {
        return Ok(());
    };
    let integer = matches!(
        columns[first].sql_type,
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
    );
    let leads_a_key = primary_key.first() == Some(&first)
        || create.columns[first].unique.is_some()
        || create.indexes.iter().any(|index| {
            index
                .columns
                .first()
                .is_some_and(|column| column.text.eq_ignore_ascii_case(&columns[first].name))
        });
    let placed = primary_key.contains(&first)
        && (leads_a_key || crate::constraints::current_dialect() != crate::dialect::Dialect::MySql);
    if auto.len() > 1 || !placed || !integer || columns[first].default.is_some() {
        return Err(SqlError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            "Incorrect table definition; there can be only one auto column and it must be defined as a key",
        )
        .with_hint("EggDB needs the AUTO_INCREMENT column to be an integer, without a DEFAULT, and a column of the primary key; MySQL also needs it to lead the primary key or an index.")
        .at(create.columns[first].name.position));
    }
    Ok(())
}

fn multiple_primary_keys(create: &CreateTable, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!(
            "multiple primary keys for table \"{}\" are not allowed",
            create.name.text
        ),
    )
    .at(position)
}

pub(crate) fn check_default_expr(expr: &Expr) -> SqlResult<()> {
    check_default(expr)
}

fn check_default(expr: &Expr) -> SqlResult<()> {
    reject_aggregates(expr, "DEFAULT expressions")?;
    if crate::subquery::mentions_subquery(expr) {
        return Err(
            SqlError::not_supported("cannot use subquery in DEFAULT expression").at(expr.position),
        );
    }
    check_columns(expr, Scope::empty()).map_err(|error| {
        if error.state() == SqlState::UNDEFINED_COLUMN || error.state() == SqlState::UNDEFINED_TABLE
        {
            SqlError::not_supported("cannot use column reference in DEFAULT expression")
                .at(expr.position)
        } else {
            error
        }
    })
}

pub(crate) fn drop_tables(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    names: &[Name],
    if_exists: bool,
    cascade: bool,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let mut notices = Vec::new();
    let with_children =
        crate::inheritance::with_children(writer, tables, names, cascade, &mut notices)?;
    let names = with_children.as_deref().unwrap_or(names);
    let going: Vec<String> = names.iter().map(|name| name.text.clone()).collect();
    for name in names {
        constraints::refuse_removing_partition(writer, tables, &name.text, &going)?;
    }
    let mut result = erase_tables(writer, tables, names, if_exists, cascade, dialect)?;
    for notice in notices {
        result = result.with_notice(notice);
    }
    Ok(result)
}

/// Drops `names` and their partitions without checking that the rows of a dropped partition are
/// still referenced through its partitioned table.
pub(crate) fn erase_tables(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    names: &[Name],
    if_exists: bool,
    cascade: bool,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let mut result = QueryResult::command("DROP TABLE");
    let with_partitions = crate::partitions::with_descendants(writer, tables, names)?;
    let names = with_partitions.as_deref().unwrap_or(names);
    let partitions = crate::partitions::catalog(writer, tables)?;
    crate::triggers::remove_triggers_from(writer, names)?;
    for name in names {
        let Some(dropped) = tables.table(writer, &name.text)? else {
            continue;
        };
        crate::ledger::refuse_dropping(&*writer, tables, &dropped.name)?;
        if dialect == Dialect::PostgreSql {
            crate::views::drop_dependent_views(
                writer,
                tables,
                &dropped.name,
                "table",
                cascade,
                &mut result,
            )?;
        }
        if dropped.owns_sequence {
            result = release_owned_sequences(writer, tables, &dropped, names, cascade, result)?;
        }
        let referencing = constraints::referencing_tables(writer, &name.text)?;
        for child in &referencing {
            let child = child.clone();
            let has_it_from_its_parent = partitions
                .parent_of(&child)
                .is_some_and(|(parent, _)| referencing.iter().any(|other| other == parent));
            if child == name.text || names.iter().any(|dropped| dropped.text == child) {
                continue;
            }
            let Some(definition) = tables.table(writer, &child)? else {
                continue;
            };
            let mut definition = (*definition).clone();
            let dependent: Vec<String> = definition
                .foreign_keys
                .iter()
                .filter(|key| key.parent == name.text)
                .map(|key| key.name.clone())
                .collect();
            if dependent.is_empty() || dialect == Dialect::Sqlite {
                continue;
            }
            if !cascade && has_it_from_its_parent {
                continue;
            }
            if !cascade {
                return Err(dependent_table(&name.text, &child, &dependent[0], dialect));
            }
            constraints::unregister_references(writer, tables, &definition)?;
            definition
                .foreign_keys
                .retain(|key| key.parent != name.text);
            writer.put(&table_key(&definition.name), &definition.encode())?;
            constraints::register_references(writer, tables, &definition)?;
            if has_it_from_its_parent {
                continue;
            }
            for constraint in &dependent {
                result = result.with_notice(format!(
                    "NOTICE:  drop cascades to constraint {constraint} on table {child}"
                ));
            }
        }
    }
    for name in names {
        let Some(table) = tables.table(writer, &name.text)? else {
            if if_exists {
                result = result.with_notice(format!(
                    "NOTICE:  table \"{}\" does not exist, skipping",
                    name.text
                ));
                continue;
            }
            return Err(undefined_table(name));
        };
        let prefix = rows_prefix(table.id);
        let end = prefix_end(&prefix);
        loop {
            let mut keys = Vec::new();
            writer.scan(&prefix, &end, ScanDirection::Forward, &mut |key, _| {
                keys.push(key.to_vec());
                Ok(keys.len() < DELETE_BATCH)
            })?;
            if keys.is_empty() {
                break;
            }
            for key in &keys {
                writer.delete(key)?;
            }
        }
        usage_counters::forget_table(table.id);
        crate::subscriptions::rename_table(writer, &table.name, None)?;
        indexes::delete_every_index_entry(writer, &table)?;
        if let Some(shadow) = &table.rebuild {
            let mut leftover = crate::online_rebuild::LeftoverData {
                definition: (**shadow).clone(),
                next_index: 0,
            };
            while !crate::online_rebuild::erase_step(writer, &mut leftover)? {}
        }
        constraints::unregister_references(writer, tables, &table)?;
        crate::sequences::drop_owned_by(writer, tables, &table.name, None)?;
        crate::sequences::forget_identity_mark(writer, table.id)?;
        writer.delete(&crate::cdc::truncate_mark_key(table.id))?;
        crate::comments::forget_owner(writer, &table.name)?;
        crate::triggers::remove_table_triggers(writer, &table.name)?;
        crate::partitions::forget(writer, &table.name)?;
        crate::inheritance::forget(writer, &table.name)?;
        crate::statistics::forget(writer, &table.name)?;
        crate::sqlite_schema_text::forget(writer, &table.name)?;
        crate::roles::forget_relation_access(writer, &table.name)?;
        crate::column_encryption::forget_table(writer, &table)?;
        crate::table_settings::forget(writer, &table.name)?;
        writer.delete(&table_key(&table.name))?;
    }
    Ok(result)
}

#[cold]
#[inline(never)]
fn release_owned_sequences(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    dropped: &TableDefinition,
    names: &[Name],
    cascade: bool,
    mut result: QueryResult,
) -> SqlResult<QueryResult> {
    for (sequence, definition) in crate::sequences::every_sequence(writer)? {
        if definition
            .owned_by
            .as_ref()
            .is_none_or(|(owner, _)| *owner != dropped.name)
        {
            continue;
        }
        for (table, column) in crate::sequences::every_default_referring(writer, &sequence)? {
            if names.iter().any(|name| name.text == table) {
                continue;
            }
            if !cascade {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!(
                        "cannot drop table {} because other objects depend on it",
                        dropped.name
                    ),
                )
                .with_detail(format!(
                    "default value for column {column} of table {table} depends on sequence {sequence}"
                ))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            if let Some(user) = tables.table(writer, &table)? {
                let mut user = (*user).clone();
                if let Some(index) = user.column_index(&column) {
                    user.columns[index].default = None;
                }
                writer.put(&table_key(&user.name), &user.encode())?;
                result = result.with_notice(format!(
                    "NOTICE:  drop cascades to default value for column {column} of table {table}"
                ));
            }
        }
    }
    Ok(result)
}

pub(crate) fn dependent_table(
    parent: &str,
    child: &str,
    constraint: &str,
    dialect: Dialect,
) -> SqlError {
    match dialect {
        Dialect::MySql => SqlError::new(
            SqlState::MYSQL_GENERAL,
            format!(
                "Cannot drop table '{parent}' referenced by a foreign key constraint '{constraint}' on table '{child}'."
            ),
        )
        .with_vendor_code(3730),
        Dialect::Oracle => SqlError::new(
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            "unique/primary keys in table referenced by foreign keys",
        )
        .with_oracle_code(2449),
        _ => SqlError::new(
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
            format!("cannot drop table {parent} because other objects depend on it"),
        )
        .with_detail(format!(
            "constraint {constraint} on table {child} depends on table {parent}"
        ))
        .with_hint("Use DROP ... CASCADE to drop the dependent objects too."),
    }
}

pub(crate) fn row_key(table: &TableDefinition, row: &[Value]) -> Vec<u8> {
    let mut key = rows_prefix(table.id);
    for &index in &table.primary_key {
        encode_column_key(&mut key, &row[index], table.columns[index].sql_type);
    }
    key
}

fn next_hidden_row_id(reader: &dyn KeyValueRead, table: &TableDefinition) -> SqlResult<u64> {
    let prefix = rows_prefix(table.id);
    let mut last = None;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Backward,
        &mut |key, _| {
            last = Some(key.to_vec());
            Ok(false)
        },
    )?;
    let Some(mut key) = last else {
        return Ok(1);
    };
    if key.get(prefix.len()).is_some_and(|first| first & 0x80 != 0) {
        let mut after_positive = prefix.clone();
        after_positive.extend_from_slice(&(1u64 << 63).to_be_bytes());
        let mut positive = None;
        reader.scan(
            &prefix,
            &after_positive,
            ScanDirection::Backward,
            &mut |key, _| {
                positive = Some(key.to_vec());
                Ok(false)
            },
        )?;
        match positive {
            Some(found) => key = found,
            None => return Ok(1),
        }
    }
    let suffix: [u8; 8] = key
        .get(prefix.len()..)
        .and_then(|suffix| suffix.try_into().ok())
        .ok_or_else(|| crate::encoding::corrupt("row key"))?;
    u64::from_be_bytes(suffix)
        .checked_add(1)
        .ok_or_else(|| row_identifiers_used(table))
}

fn row_identifiers_used(table: &TableDefinition) -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("table \"{}\" has used every row identifier", table.name),
    )
}

pub(crate) fn default_expression(column: &Column, dialect: Dialect) -> SqlResult<Option<Expr>> {
    let Some(text) = &column.default else {
        return Ok(None);
    };
    let tokens = if dialect == Dialect::PostgreSql {
        tokenize_in(text, dialect)?
    } else {
        tokenize_in(text, dialect).map_err(|_| crate::encoding::corrupt("column default"))?
    };
    let mut parser = Parser::new(text, &tokens).in_dialect(dialect);
    let expr = if dialect == Dialect::PostgreSql {
        parser.expression()?
    } else {
        parser
            .expression()
            .map_err(|_| crate::encoding::corrupt("column default"))?
    };
    if !parser.at_end() {
        return Err(crate::encoding::corrupt("column default"));
    }
    Ok(Some(expr))
}

fn evaluated_default(expr: Option<&Expr>, column: &Column, dialect: Dialect) -> SqlResult<Value> {
    let Some(expr) = expr else {
        return Ok(Value::Null);
    };
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    let value = evaluator
        .eval(expr, Some(column.sql_type))
        .map_err(|error| SqlError::new(error.state(), error.message().to_owned()))?;
    match dialect {
        Dialect::PostgreSql => assign(value, column),
        written_in => assignment_rule(written_in)(value, column),
    }
}

fn with_domain_default(table: &TableDefinition, index: usize, column: &Column) -> Option<Column> {
    if column.default.is_some() || column.auto_increment {
        return None;
    }
    let of_domain = table
        .domain_of(index)
        .and_then(crate::user_types::domain_default);
    let default = of_domain.or_else(|| crate::user_types::base_default(column.sql_type))?;
    Some(Column {
        default: Some(default),
        ..column.clone()
    })
}

pub(crate) fn default_value(table: &TableDefinition, index: usize) -> SqlResult<Value> {
    let Some(column) = table.columns.get(index) else {
        return Ok(Value::Null);
    };
    let dialect = table.default_dialect(index);
    let domain_default = with_domain_default(table, index, column);
    let column = domain_default.as_ref().unwrap_or(column);
    evaluated_default(
        default_expression(column, dialect)?.as_ref(),
        column,
        dialect,
    )
}

pub(crate) struct ColumnDefaults {
    expressions: Vec<Option<Expr>>,
    dialects: Vec<Dialect>,
}

impl ColumnDefaults {
    pub(crate) fn of(table: &TableDefinition) -> SqlResult<Self> {
        let dialects: Vec<Dialect> = (0..table.columns.len())
            .map(|index| table.default_dialect(index))
            .collect();
        Ok(Self {
            expressions: table
                .columns
                .iter()
                .enumerate()
                .zip(&dialects)
                .map(|((index, column), &dialect)| {
                    match with_domain_default(table, index, column) {
                        Some(defaulted) => default_expression(&defaulted, dialect),
                        None => default_expression(column, dialect),
                    }
                })
                .collect::<SqlResult<_>>()?,
            dialects,
        })
    }

    pub(crate) fn value(&self, index: usize, column: &Column) -> SqlResult<Value> {
        evaluated_default(
            self.expressions.get(index).and_then(Option::as_ref),
            column,
            self.dialects
                .get(index)
                .copied()
                .unwrap_or(Dialect::PostgreSql),
        )
    }
}

fn assign(value: Value, column: &Column) -> SqlResult<Value> {
    let source = value.sql_type();
    convert(value, column.sql_type, Conversion::Assignment).map_err(|error| {
        let source = source.map_or_else(|| "unknown".to_owned(), SqlType::name);
        if error.state() == SqlState::CANNOT_COERCE {
            SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "column \"{}\" is of type {} but expression is of type {source}",
                    column.name,
                    column.sql_type.name()
                ),
            )
            .with_hint("You will need to rewrite or cast the expression.")
        } else {
            error
        }
    })
}

type Assignment = fn(Value, &Column) -> SqlResult<Value>;

pub(crate) fn assignment_rule(dialect: Dialect) -> Assignment {
    match dialect {
        Dialect::SqlServer => crate::sqlserver_conversion::assign,
        Dialect::Oracle => crate::oracle_conversion::assign,
        _ => assign,
    }
}

pub(crate) fn assigned_value(
    evaluator: &Evaluator<'_>,
    value: &InsertValue,
    table: &TableDefinition,
    index: usize,
    rule: Assignment,
) -> SqlResult<Value> {
    let column = &table.columns[index];
    match value {
        InsertValue::Default => default_value(table, index),
        InsertValue::Expr(expr) => {
            let evaluated = evaluator.eval(expr, Some(column.sql_type))?;
            rule(evaluated, column).map_err(|error| error.at_if_unplaced(expr.position))
        }
    }
}

fn check_not_null(table: &TableDefinition, row: &[Value]) -> SqlResult<()> {
    for (column, value) in table.columns.iter().zip(row) {
        if column.not_null && value.is_null() {
            let shown: Vec<String> = row
                .iter()
                .map(|value| value.to_text().unwrap_or_else(|| "null".into()))
                .collect();
            return Err(SqlError::new(
                SqlState::NOT_NULL_VIOLATION,
                format!(
                    "null value in column \"{}\" of relation \"{}\" violates not-null constraint",
                    column.name, table.name
                ),
            )
            .with_detail(format!("Failing row contains ({}).", shown.join(", "))));
        }
    }
    Ok(())
}

pub(crate) fn duplicate_key(table: &TableDefinition, row: &[Value]) -> SqlError {
    let mut names: Vec<&str> = table
        .primary_key
        .iter()
        .map(|&index| table.columns[index].name.as_str())
        .collect();
    if names.is_empty() {
        names.push("rowid");
    }
    let values: Vec<String> = table
        .primary_key
        .iter()
        .map(|&index| row[index].to_text().unwrap_or_else(|| "null".into()))
        .collect();
    SqlError::new(
        SqlState::UNIQUE_VIOLATION,
        format!(
            "duplicate key value violates unique constraint \"{}\"",
            table.primary_key_constraint_name()
        ),
    )
    .with_detail(format!(
        "Key ({})=({}) already exists.",
        names.join(", "),
        values.join(", ")
    ))
    .with_table(&table.name)
}

pub(crate) fn target_columns(table: &TableDefinition, names: &[Name]) -> SqlResult<Vec<usize>> {
    let mut indexes = Vec::with_capacity(names.len());
    for name in names {
        let index = table.column_index(&name.text).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!(
                    "column \"{}\" of relation \"{}\" does not exist",
                    name.text, table.name
                ),
            )
            .at(name.position)
        })?;
        if indexes.contains(&index) {
            return Err(SqlError::new(
                SqlState::DUPLICATE_COLUMN,
                format!("column \"{}\" specified more than once", name.text),
            )
            .at(name.position));
        }
        indexes.push(index);
    }
    Ok(indexes)
}

fn returning_exprs(items: &mut Option<Vec<SelectItem>>) -> impl Iterator<Item = &mut Expr> {
    items.iter_mut().flatten().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        SelectItem::Wildcard { .. } => None,
    })
}

pub(crate) fn returning_mentions_subquery(items: &Option<Vec<SelectItem>>) -> bool {
    items.iter().flatten().any(|item| match item {
        SelectItem::Expr { expr, .. } => crate::subquery::mentions_subquery(expr),
        SelectItem::Wildcard { .. } => false,
    })
}

fn value_mentions_subquery(value: &InsertValue) -> bool {
    matches!(value, InsertValue::Expr(expr) if crate::subquery::mentions_subquery(expr))
}

fn values_mention_subquery(insert: &Insert) -> bool {
    match &insert.source {
        InsertSource::Values(rows) => rows.iter().flatten().any(value_mentions_subquery),
        InsertSource::Query(_) | InsertSource::DefaultValues => false,
    }
}

fn conflict_action_mentions_subquery(insert: &Insert) -> bool {
    match &insert.on_duplicate {
        OnDuplicate::Update(assignments, filter) => {
            assignments
                .iter()
                .any(|(_, value)| value_mentions_subquery(value))
                || filter.iter().any(crate::subquery::mentions_subquery)
        }
        _ => false,
    }
}

pub(crate) fn update_mentions_subquery(update: &Update) -> bool {
    update
        .assignments
        .iter()
        .any(|(_, value)| value_mentions_subquery(value))
        || update.filter.iter().any(crate::subquery::mentions_subquery)
        || returning_mentions_subquery(&update.returning)
}

pub(crate) fn delete_mentions_subquery(delete: &Delete) -> bool {
    delete.filter.iter().any(crate::subquery::mentions_subquery)
        || returning_mentions_subquery(&delete.returning)
}

fn exprs_of(value: &mut InsertValue) -> Option<&mut Expr> {
    match value {
        InsertValue::Expr(expr) => Some(expr),
        InsertValue::Default => None,
    }
}

fn exprs_in_values(source: &mut InsertSource) -> Vec<&mut Expr> {
    match source {
        InsertSource::Values(rows) => rows.iter_mut().flatten().filter_map(exprs_of).collect(),
        InsertSource::Query(_) | InsertSource::DefaultValues => Vec::new(),
    }
}

fn exprs_after_values<'i>(
    on_duplicate: &'i mut OnDuplicate,
    returning: &'i mut Option<Vec<SelectItem>>,
) -> Vec<&'i mut Expr> {
    let mut exprs: Vec<&mut Expr> = Vec::new();
    if let OnDuplicate::Update(assignments, filter) = on_duplicate {
        exprs.extend(
            assignments
                .iter_mut()
                .filter_map(|(_, value)| exprs_of(value)),
        );
        exprs.extend(filter.iter_mut());
    }
    exprs.extend(returning_exprs(returning));
    exprs
}

/// The expressions in the `VALUES` lists of `insert`, which each run once.
pub(crate) fn value_exprs(insert: &mut Insert) -> Vec<&mut Expr> {
    exprs_in_values(&mut insert.source)
}

/// The expressions of `insert` that run for each stored row: those of `DO UPDATE` and
/// `RETURNING`.
pub(crate) fn exprs_of_stored_rows(insert: &mut Insert) -> Vec<&mut Expr> {
    exprs_after_values(&mut insert.on_duplicate, &mut insert.returning)
}

pub(crate) fn insert_exprs(insert: &mut Insert) -> Vec<&mut Expr> {
    let mut exprs = exprs_in_values(&mut insert.source);
    exprs.extend(exprs_after_values(
        &mut insert.on_duplicate,
        &mut insert.returning,
    ));
    exprs
}

pub(crate) fn update_exprs(update: &mut Update) -> Vec<&mut Expr> {
    let mut exprs: Vec<&mut Expr> = Vec::new();
    for (_, value) in &mut update.assignments {
        if let InsertValue::Expr(expr) = value {
            exprs.push(expr);
        }
    }
    exprs.extend(update.filter.iter_mut());
    exprs.extend(returning_exprs(&mut update.returning));
    exprs.extend(update.from.iter_mut().flat_map(join_conditions));
    exprs
}

pub(crate) fn delete_exprs(delete: &mut Delete) -> Vec<&mut Expr> {
    let mut exprs: Vec<&mut Expr> = delete.filter.iter_mut().collect();
    exprs.extend(returning_exprs(&mut delete.returning));
    exprs.extend(delete.using.iter_mut().flat_map(join_conditions));
    exprs
}

fn join_conditions(joined: &mut crate::ast::JoinedTables) -> impl Iterator<Item = &mut Expr> {
    joined
        .tables
        .joins
        .iter_mut()
        .filter_map(|join| match &mut join.condition {
            crate::ast::JoinCondition::On(on) => Some(on),
            _ => None,
        })
}

fn with_subqueries_run<T: Clone>(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &T,
    target: &TableReference,
    returning: Option<&[SelectItem]>,
    exprs: fn(&mut T) -> Vec<&mut Expr>,
) -> SqlResult<(T, crate::subquery::RowSubqueries)> {
    let table = tables.require(reader, &target.name)?;
    let sources = RowLayout::of(&table, returning).sources(&table, label_of(&table, target));
    let mut copy = statement.clone();
    let found = exprs(&mut copy);
    let subqueries =
        crate::subquery::prepare_in_place(reader, tables, found, Scope::Many(&sources))?;
    Ok((copy, subqueries))
}

fn label_of<'a>(table: &'a TableDefinition, reference: &'a TableReference) -> &'a str {
    reference.alias.as_deref().unwrap_or(&table.name)
}

/// The subqueries that have to run again for each row.
pub(crate) fn repeated(
    subqueries: Option<&crate::subquery::RowSubqueries>,
) -> Option<&crate::subquery::RowSubqueries> {
    subqueries.filter(|found| found.is_correlated())
}

fn rows_being_changed(position: usize) -> SqlError {
    SqlError::not_supported("a subquery that refers to the rows being changed is not supported yet")
        .with_hint("Compute the values with a SELECT first, or use a subquery that stands alone.")
        .at(position)
}

fn joined_conjuncts(mut parts: Vec<Expr>, position: usize) -> Option<Expr> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(Expr {
            kind: ExprKind::And(parts),
            position,
        }),
    }
}

/// `filter` split into what the scan of `table` can test and what needs the row's subqueries or
/// its address.
fn split_row_filter(
    table: &TableDefinition,
    filter: Option<&Expr>,
) -> (Option<Expr>, Option<Expr>) {
    let Some(filter) = filter else {
        return (None, None);
    };
    let is_late = |expr: &Expr| {
        crate::subquery::mentions_correlated(expr) || row_versions::mentions_address(table, [expr])
    };
    if !is_late(filter) {
        return (Some(filter.clone()), None);
    }
    let parts = match &filter.kind {
        ExprKind::And(parts) => parts.clone(),
        _ => vec![filter.clone()],
    };
    let (late, early): (Vec<Expr>, Vec<Expr>) = parts.into_iter().partition(is_late);
    (
        joined_conjuncts(early, filter.position),
        joined_conjuncts(late, filter.position),
    )
}

fn constant_address<'e>(table: &TableDefinition, late: &'e Expr) -> Option<Cow<'e, str>> {
    match &late.kind {
        ExprKind::And(parts) => parts.iter().find_map(|part| constant_address(table, part)),
        ExprKind::Binary(BinaryOperator::Equal, left, right) => {
            let width = table.columns.len();
            if let Some(address) = crate::system_columns::address_of_rowid(left, right, width) {
                return Some(Cow::Owned(address));
            }
            let is_address = |expr: &Expr| crate::system_columns::is_address_slot(expr, width);
            let given = if is_address(left) {
                right
            } else if is_address(right) {
                left
            } else {
                return None;
            };
            match &given.kind {
                ExprKind::Literal(crate::ast::Literal::String(text))
                | ExprKind::Constant {
                    value: Value::Text(text),
                    ..
                } => Some(Cow::Borrowed(text.as_str())),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The rows of `table` that `early` matches, read at one address when `late` names it.
fn rows_to_change(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    early: Option<&Expr>,
    late: Option<&Expr>,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let Some(address) = late.and_then(|late| constant_address(table, late)) else {
        return matching_rows(reader, table, scope, early);
    };
    let Some(key) = crate::system_columns::row_key_at_address(table, &address) else {
        return Ok(Vec::new());
    };
    Ok(match stored_row(reader, table, &key)? {
        Some(row) if filter_matches(scope, early, &row)? => vec![(key, row)],
        _ => Vec::new(),
    })
}

fn cast_selected_rows(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    insert: &Insert,
    rows: &mut [Vec<Value>],
) -> SqlResult<()> {
    let dialect = crate::constraints::current_dialect();
    if dialect != Dialect::PostgreSql || rows.is_empty() {
        return Ok(());
    }
    let Ok(table) = tables.require_target(reader, &insert.table.name, "insert into") else {
        return Ok(());
    };
    let Ok(targets) = insert_targets(&table, insert, dialect) else {
        return Ok(());
    };
    for row in rows {
        for (value, &target) in row.iter_mut().zip(&targets) {
            let own = std::mem::replace(value, Value::Null);
            *value = crate::user_expressions::assigned(
                reader,
                tables,
                own,
                table.columns[target].sql_type,
            )?;
        }
    }
    Ok(())
}

/// The columns an `INSERT` in PostgreSQL's dialect gives values, when its table is known.
pub(crate) fn insert_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    insert: &Insert,
) -> Option<(Arc<TableDefinition>, Vec<usize>)> {
    let table = tables
        .require_target(reader, &insert.table.name, "insert into")
        .ok()?;
    let targets = insert_targets(&table, insert, Dialect::PostgreSql).ok()?;
    Some((table, targets))
}

/// `query` with each untyped string literal of its select list in the type of the column it goes
/// into, as PostgreSQL reads `INSERT ... SELECT`; `None` when it has none.
fn with_typed_literals(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    insert: &Insert,
    query: &crate::ast::Query,
) -> Option<crate::ast::Query> {
    if crate::constraints::current_dialect() != Dialect::PostgreSql {
        return None;
    }
    let is_untyped = |item: &SelectItem| {
        matches!(
            item,
            SelectItem::Expr {
                expr: Expr {
                    kind: ExprKind::Literal(crate::ast::Literal::String(_)),
                    ..
                },
                ..
            }
        )
    };
    let crate::ast::SetExpr::Select(select) = &query.body else {
        return None;
    };
    if select.distinct || !select.distinct_on.is_empty() || !select.items.iter().any(is_untyped) {
        return None;
    }
    let (table, targets) = insert_columns(reader, tables, insert)?;
    let mut typed = query.clone();
    let crate::ast::SetExpr::Select(select) = &mut typed.body else {
        return None;
    };
    for (item, &target) in select
        .items
        .iter_mut()
        .take_while(|item| matches!(item, SelectItem::Expr { .. }))
        .zip(&targets)
    {
        let sql_type = table.columns.get(target)?.sql_type;
        if !is_untyped(item) || sql_type.is_character() {
            continue;
        }
        if let SelectItem::Expr { expr, .. } = item {
            let position = expr.position;
            let literal = std::mem::replace(
                expr,
                Expr {
                    kind: ExprKind::Literal(crate::ast::Literal::Null),
                    position,
                },
            );
            *expr = Expr {
                kind: ExprKind::Cast {
                    expr: Box::new(literal),
                    sql_type,
                },
                position,
            };
        }
    }
    Some(typed)
}

fn with_selected_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
    query: &crate::ast::Query,
    rows_read: RowsRead,
) -> SqlResult<Insert> {
    let typed = with_typed_literals(&*writer, tables, insert, query);
    let image = BeforeStatement::of(&*writer);
    let mut selected = self::query(
        image.reader(rows_read),
        tables,
        typed.as_ref().unwrap_or(query),
        false,
    )?;
    let columns = selected.columns.take().unwrap_or_default();
    cast_selected_rows(&*writer, tables, insert, &mut selected.rows)?;
    let rows = selected
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .enumerate()
                .map(|(at, value)| {
                    let sql_type = columns
                        .get(at)
                        .and_then(|column| column.sql_type)
                        .or_else(|| value.sql_type());
                    InsertValue::Expr(Expr {
                        kind: ExprKind::Constant { value, sql_type },
                        position: query.position,
                    })
                })
                .collect()
        })
        .collect();
    Ok(Insert {
        row_security: insert.row_security.clone(),
        table: insert.table.clone(),
        columns: insert.columns.clone(),
        source: InsertSource::Values(rows),
        returning: insert.returning.clone(),
        on_duplicate: insert.on_duplicate.clone(),
        conflict_target: insert.conflict_target.clone(),
        rollback_on_conflict: insert.rollback_on_conflict,
        keeps_changes_on_conflict: insert.keeps_changes_on_conflict,
        overriding: insert.overriding,
    })
}

pub(crate) fn insert(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
) -> SqlResult<QueryResult> {
    insert_reading(writer, tables, insert, RowsRead::AsStored)
}

/// [`insert`] whose query and subqueries read the rows `rows_read` tells.
pub(crate) fn insert_reading(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let check_appended = crate::row_security::has_new_row_check(insert.returning.as_deref());
    let result = insert_rows(writer, tables, insert, rows_read)?;
    crate::row_security::checked_new_rows(result, &insert.table.name.text, check_appended)
}

/// Checks an `INSERT` against its table without writing a row: the table exists, every listed
/// column does, and each `VALUES` list fits the target columns.
pub(crate) fn check_insert(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
) -> SqlResult<()> {
    if crate::updatable_views::is_view(writer, tables, &insert.table)? {
        return Ok(());
    }
    let table = tables.require_target(writer, &insert.table.name, "insert into")?;
    insert_targets(&table, insert, crate::constraints::current_dialect()).map(drop)
}

/// Refuses an `INSERT` whose column list `table` lacks a column of, or whose rows don't fit it.
pub(crate) fn check_insert_columns(table: &TableDefinition, insert: &Insert) -> SqlResult<()> {
    insert_targets(table, insert, crate::constraints::current_dialect()).map(drop)
}

/// Refuses an `UPDATE` that sets a column `table` lacks, or whose values read one it lacks.
pub(crate) fn check_assignments(table: &TableDefinition, update: &Update) -> SqlResult<()> {
    updated_columns(table, &update.assignments)?;
    let scope = scope_of(table, &update.table);
    for (_, value) in &update.assignments {
        if let InsertValue::Expr(expr) = value
            && !crate::subquery::mentions_subquery(expr)
        {
            reject_aggregates(expr, "UPDATE")?;
            check_columns(expr, scope)?;
        }
    }
    Ok(())
}

fn insert_targets(
    table: &TableDefinition,
    insert: &Insert,
    dialect: Dialect,
) -> SqlResult<Vec<usize>> {
    let sqlserver = dialect == Dialect::SqlServer;
    let identity = sqlserver.then(|| table.auto_increment_column()).flatten();
    let identity_insert =
        identity.is_some() && constraints::identity_insert_is_on(&insert.table.name.text);
    let targets = match &insert.columns {
        Some(names) => {
            let targets = target_columns(table, names)?;
            if let Some(identity) = identity
                && targets.contains(&identity) != identity_insert
            {
                return Err(if identity_insert {
                    identity_value_missing(&insert.table.name)
                } else {
                    identity_insert_off(&insert.table.name)
                });
            }
            targets
        }
        None if identity_insert => {
            return Err(match insert.source {
                InsertSource::Values(_) | InsertSource::Query(_) => {
                    identity_needs_column_list(&insert.table.name)
                }
                InsertSource::DefaultValues => identity_value_missing(&insert.table.name),
            });
        }
        None => {
            let hides_generated = crate::generated_columns::hidden_from_column_list(dialect);
            (0..table.columns.len())
                .filter(|&index| Some(index) != identity)
                .filter(|&index| !(hides_generated && table.is_generated(index)))
                .filter(|&index| {
                    !crate::invisible_columns::is_invisible(&table.name, &table.columns[index].name)
                })
                .collect()
        }
    };
    let InsertSource::Values(rows) = &insert.source else {
        return Ok(targets);
    };
    let Some(first) = rows.first() else {
        return Ok(targets);
    };
    let position = insert.table.name.position;
    if rows.iter().any(|row| row.len() != first.len()) {
        return Err(SqlError::syntax(
            "VALUES lists must all be the same length",
            position,
        ));
    }
    let oracle = dialect == Dialect::Oracle;
    if first.len() > targets.len() {
        return Err(if oracle {
            oracle_value_count("too many values", 913, position)
        } else {
            SqlError::syntax("INSERT has more expressions than target columns", position)
        });
    }
    if (insert.columns.is_some() || sqlserver || oracle) && first.len() < targets.len() {
        return Err(if oracle {
            oracle_value_count("not enough values", 947, position)
        } else {
            SqlError::syntax("INSERT has more target columns than expressions", position)
        });
    }
    Ok(targets)
}

fn oracle_value_count(message: &str, code: u16, position: usize) -> SqlError {
    SqlError::new(SqlState::SYNTAX_ERROR, message)
        .with_oracle_code(code)
        .at(position)
}

pub(crate) fn insert_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &Insert,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    if rows_read == RowsRead::AsStored
        && (returning_mentions_subquery(&insert.returning)
            || conflict_action_mentions_subquery(insert))
    {
        let mut remembering = RememberingWrite::new(writer);
        return insert_rows(&mut remembering, tables, insert, RowsRead::BeforeStatement);
    }
    if let Some(limit) = crate::dml_row_limit::take() {
        if crate::updatable_views::is_view(writer, tables, &insert.table)? {
            return Err(SqlError::not_supported("TOP in an INSERT into a view"));
        }
        let mut limited = match &insert.source {
            InsertSource::Query(query) => {
                with_selected_rows(writer, tables, insert, query, rows_read)?
            }
            InsertSource::Values(_) | InsertSource::DefaultValues => insert.clone(),
        };
        if let InsertSource::Values(rows) = &mut limited.source {
            rows.truncate(limit.of_usize(rows.len()));
            if rows.is_empty() {
                return Ok(QueryResult::command("INSERT 0 0".to_owned()));
            }
        }
        return insert_rows(writer, tables, &limited, rows_read);
    }
    if crate::updatable_views::is_view(writer, tables, &insert.table)? {
        crate::partition_selection::refuse_on_unpartitioned(&insert.table)?;
        if let Some(result) =
            crate::triggers::insert_instead_of_view(writer, tables, insert, rows_read)?
        {
            return Ok(result);
        }
        return crate::updatable_views::insert(writer, tables, insert, rows_read);
    }
    if let InsertSource::Query(query) = &insert.source {
        let selected = with_selected_rows(writer, tables, insert, query, rows_read)?;
        return insert_rows(writer, tables, &selected, rows_read);
    }
    let prepared = if values_mention_subquery(insert) {
        let mut prepared = insert.clone();
        let image = BeforeStatement::of(&*writer);
        let subqueries = crate::subquery::prepare_in_place(
            image.reader(rows_read),
            tables,
            value_exprs(&mut prepared),
            Scope::empty(),
        )?;
        if subqueries.is_correlated() {
            return Err(rows_being_changed(insert.table.name.position));
        }
        Some(prepared)
    } else {
        None
    };
    let insert = prepared.as_ref().unwrap_or(insert);
    let table = tables.require_target(writer, &insert.table.name, "insert into")?;
    if let Some(partitioned) = crate::partitions::partitioned(writer, tables, &table)? {
        return crate::partition_dml::insert(
            writer,
            tables,
            insert,
            &table,
            &partitioned,
            rows_read,
        );
    }
    crate::partition_selection::refuse_on_unpartitioned(&insert.table)?;
    let numbered = crate::partition_dml::numbered_for_partition(writer, tables, insert, &table)?;
    let insert = numbered.as_ref().unwrap_or(insert);
    let with_rowids = crate::sqlite_rowids::split(&table, insert)?;
    let (insert, given_rowids) = match &with_rowids {
        Some((rest, rowids)) => (rest, rowids.as_slice()),
        None => (insert, &[][..]),
    };
    if crate::sequences::mentions_nextval(&table) {
        crate::sequences::load_all(writer)?;
    }
    let checks = PreparedChecks::of(&table)?.with_partitions(writer, tables, &table)?;
    let scope = scope_of(&table, &insert.table);
    let dialect = crate::constraints::current_dialect();
    let identity = (dialect == Dialect::SqlServer)
        .then(|| table.auto_increment_column())
        .flatten();
    let identity_insert =
        identity.is_some() && constraints::identity_insert_is_on(&insert.table.name.text);
    let rule = assignment_rule(dialect);
    let targets = insert_targets(&table, insert, dialect)?;
    let mut returned =
        crate::system_columns::inserted_returning(&*writer, &table, &insert.returning, false)?
            .into_owned();
    let mut returned_when_updated = match &insert.on_duplicate {
        OnDuplicate::Update(..) => {
            crate::system_columns::inserted_returning(&*writer, &table, &insert.returning, true)?
                .into_owned()
        }
        _ => None,
    };
    let layout = RowLayout::of(&table, returned.as_deref())
        .with(RowLayout::of(&table, returned_when_updated.as_deref()));
    let returning_sources = layout.sources(&table, label_of(&table, &insert.table));
    let returning_scope = Scope::Many(&returning_sources);
    let returned_subqueries =
        returning_subqueries(&*writer, tables, &mut returned, returning_scope, rows_read)?;
    let updated_subqueries = returning_subqueries(
        &*writer,
        tables,
        &mut returned_when_updated,
        returning_scope,
        rows_read,
    )?;
    let updated_returning = returning(&returned_when_updated, returning_scope)?;
    let returning = returning(&returned, returning_scope)?;
    let empty_row: Vec<Vec<InsertValue>> = vec![Vec::new()];
    let rows = match &insert.source {
        InsertSource::Values(rows) => rows,
        InsertSource::Query(_) | InsertSource::DefaultValues => &empty_row,
    };
    if let InsertSource::Values(rows) = &insert.source {
        for value in rows.iter().flatten() {
            if let InsertValue::Expr(expr) = value {
                reject_aggregates(expr, "VALUES")?;
            }
        }
    }
    check_generated_always(&table, &targets, rows, insert.overriding)?;
    let from_query = matches!(insert.source, InsertSource::Query(_));
    crate::generated_columns::check_insert(&table, &targets, |slot| {
        if from_query {
            return Some(true);
        }
        rows.iter()
            .filter_map(|values| values.get(slot))
            .map(|value| matches!(value, InsertValue::Expr(_)))
            .reduce(|any, given| any || given)
    })?;
    let given_ignored: Vec<bool> = (0..table.columns.len())
        .map(|index| {
            insert.overriding == Some(Overriding::UserValue) && table.identity_of(index).is_some()
        })
        .collect();
    let constants = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    let conflict_sources = row_versions::conflict_sources(&table, label_of(&table, &insert.table));
    let conflict_scope = Scope::Many(&conflict_sources);
    let (updates, update_filter, update_subqueries) = match &insert.on_duplicate {
        OnDuplicate::Update(assignments, filter) => {
            let mut updates = resolved_updates(&table, conflict_scope, assignments)?;
            let mut filter = filter
                .as_ref()
                .map(|filter| resolved_update_filter(&table, conflict_scope, filter))
                .transpose()?;
            let subqueries = if conflict_action_mentions_subquery(insert) {
                let exprs = updates
                    .iter_mut()
                    .filter_map(|(_, value)| match value {
                        InsertValue::Expr(expr) => Some(expr),
                        InsertValue::Default => None,
                    })
                    .chain(filter.iter_mut())
                    .collect();
                let image = BeforeStatement::of(&*writer);
                Some(crate::subquery::prepare_in_place(
                    image.reader(rows_read),
                    tables,
                    exprs,
                    conflict_scope,
                )?)
            } else {
                None
            };
            (Some(updates), filter, subqueries)
        }
        _ => (None, None, None),
    };
    let arbiter = match &insert.conflict_target {
        Some(target) => Some(ConflictArbiter::of(
            &table,
            target,
            insert.table.alias.as_deref(),
        )?),
        None => None,
    };
    if dialect == Dialect::PostgreSql && !matches!(insert.on_duplicate, OnDuplicate::Fail) {
        ConflictArbiter::refuse_deferrable(arbiter, &table)?;
    }
    if updates.is_some() && arbiter.is_some_and(|arbiter| arbiter.exclusion_of(&table).is_some()) {
        return Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            "ON CONFLICT DO UPDATE not supported with exclusion constraints",
        ));
    }
    let mut changed_once = (dialect == Dialect::PostgreSql && updates.is_some())
        .then(std::collections::HashSet::<Vec<u8>>::new);
    let mut firing = Firing::for_table(&mut *writer, tables, &table, TriggerEvent::Insert, &[])?;
    let mut update_firing = match &updates {
        Some(updates) => {
            let assigned: Vec<usize> = updates.iter().map(|(index, _)| *index).collect();
            Firing::for_table(
                &mut *writer,
                tables,
                &table,
                TriggerEvent::Update,
                &assigned,
            )?
        }
        None => None,
    };
    let own_resolution = match insert.on_duplicate {
        OnDuplicate::Ignore => Some(ConflictResolution::Ignore),
        OnDuplicate::Replace => Some(ConflictResolution::Replace),
        _ if insert.rollback_on_conflict => Some(ConflictResolution::Rollback),
        _ if insert.keeps_changes_on_conflict => Some(ConflictResolution::Fail),
        _ => None,
    };
    let clauses = match (dialect, own_resolution) {
        (Dialect::Sqlite, None) => {
            crate::sqlite_conflicts::ConflictClauses::of_table(&*writer, &table)?
        }
        _ => None,
    };
    let may_replace = matches!(insert.on_duplicate, OnDuplicate::Replace)
        || clauses.as_ref().is_some_and(|clauses| clauses.replaces());
    let mut replace_firing = match may_replace {
        true => Firing::for_replace(&mut *writer, tables, &table, dialect)?,
        false => None,
    };
    let mut stored = StoredRows::new(&table);
    stored.checks = Some(&checks);
    stored.identity_insert = identity_insert;
    stored.track = (may_replace
        || !matches!(insert.on_duplicate, OnDuplicate::Fail | OnDuplicate::Ignore))
        && constraints::is_referenced(&table);
    let mut inserted_children = ChildRows::new(&table);
    let security = {
        let image = BeforeStatement::of(&*writer);
        crate::merge::Security::prepare(
            image.reader(rows_read),
            tables,
            insert.row_security.as_deref(),
            scope,
        )?
    };
    let is_secured = insert.row_security.is_some();
    let mut result_rows = Vec::new();
    let mut affected = 0usize;
    let mut warnings = Vec::new();
    for (number, values) in rows.iter().enumerate() {
        let given_rowid = given_rowids.get(number).copied().flatten();
        let mut row = Vec::with_capacity(table.columns.len());
        for (index, ignored) in given_ignored.iter().enumerate() {
            let given = targets
                .iter()
                .position(|&target| target == index)
                .and_then(|slot| values.get(slot))
                .filter(|_| !*ignored);
            row.push(match given {
                Some(value) => {
                    let assigned = assigned_value(&constants, value, &table, index, rule)?;
                    if assigned.is_null()
                        && table.identity_of(index) == Some(IdentityGeneration::ByDefaultOnNull)
                    {
                        default_value(&table, index)?
                    } else {
                        assigned
                    }
                }
                None => default_value(&table, index)?,
            });
        }
        if let Some(firing) = firing.as_mut()
            && firing.has_before()
        {
            let outcome = firing.before_row(writer, tables, None, Some(&mut row))?;
            stored.forget_generated_ids();
            if outcome == RowOutcome::Skip {
                continue;
            }
        }
        if is_secured {
            checks.generate(&*writer, &table, &mut row)?;
            let image = BeforeStatement::of(&*writer);
            security.check(
                image.reader(rows_read),
                scope,
                &table.name,
                &row,
                crate::merge::CheckedRow::Proposed,
            )?;
        }
        if let Some(rowid) = given_rowid {
            stored.set_next_row_id(rowid);
        }
        if dialect == Dialect::Sqlite
            && !crate::sqlite_conflicts::settle_new_row(
                &*writer,
                &table,
                &checks,
                &mut row,
                own_resolution,
                clauses.as_ref(),
            )?
        {
            continue;
        }
        match stored.try_insert(writer, &mut row)? {
            None => {
                if let Some(changed) = changed_once.as_mut() {
                    changed.insert(stored.key.clone());
                }
                affected += 1;
                inserted_children.push(&row)?;
                if let Some(firing) = firing.as_mut() {
                    firing.after_row(writer, tables, None, Some(row.as_slice()))?;
                    stored.forget_generated_ids();
                }
            }
            Some(found) => {
                let conflict = stored.arbitrated(writer, arbiter, found, &row)?;
                let clause = clauses
                    .as_ref()
                    .and_then(|clauses| clauses.for_key(&table, conflict.index));
                let action = match (&insert.on_duplicate, clause) {
                    (OnDuplicate::Fail, Some(ConflictResolution::Ignore)) => &OnDuplicate::Ignore,
                    (OnDuplicate::Fail, Some(ConflictResolution::Replace)) => &OnDuplicate::Replace,
                    (written, _) => written,
                };
                match (action, &updates) {
                    (OnDuplicate::Ignore, _) => {
                        warnings.push(Warning {
                            level: "Warning",
                            code: 1062,
                            message: crate::mysql_errors::translate(
                                conflict.error(&*writer, &table, &row),
                                "",
                                "",
                            )
                            .message()
                            .to_owned(),
                        });
                        continue;
                    }
                    (OnDuplicate::Replace, _) => {
                        let mut conflict = Some(conflict);
                        let mut removals = 0usize;
                        while let Some(found) = conflict {
                            let removed = match replace_firing.as_mut() {
                                Some(deleting) => {
                                    removals += 1;
                                    if removals > table.indexes.len() + 1 {
                                        return Err(found.error(&*writer, &table, &row));
                                    }
                                    let replaced = stored_row(&*writer, &table, &found.row_key)?
                                        .ok_or_else(|| crate::encoding::corrupt("row"))?;
                                    let outcome = deleting.before_row(
                                        writer,
                                        tables,
                                        Some(replaced.as_slice()),
                                        None,
                                    )?;
                                    stored.forget_generated_ids();
                                    if outcome == RowOutcome::Skip {
                                        return Err(found.error(&*writer, &table, &row));
                                    }
                                    if writer.get(&found.row_key)?.is_some() {
                                        let removed = delete_row(writer, &table, &found.row_key)?;
                                        deleting.after_row(
                                            writer,
                                            tables,
                                            Some(removed.as_slice()),
                                            None,
                                        )?;
                                        stored.forget_generated_ids();
                                        Some(removed)
                                    } else {
                                        None
                                    }
                                }
                                None => Some(delete_row(writer, &table, &found.row_key)?),
                            };
                            if let Some(removed) = removed {
                                if dialect == Dialect::MySql {
                                    affected += 1;
                                }
                                if stored.track {
                                    let change = RowChange {
                                        table: Arc::clone(&table),
                                        old: removed,
                                        new: None,
                                    };
                                    if dialect == Dialect::MySql {
                                        constraints::propagate(writer, tables, vec![change])?;
                                    } else {
                                        stored.changes.push(change);
                                    }
                                }
                            }
                            conflict = stored.try_insert(writer, &mut row)?;
                        }
                        inserted_children.push(&row)?;
                        affected += 1;
                        if let Some(firing) = firing.as_mut() {
                            firing.after_row(writer, tables, None, Some(row.as_slice()))?;
                            stored.forget_generated_ids();
                        }
                    }
                    (OnDuplicate::Update(..), Some(updates)) => {
                        if let Some(changed) = changed_once.as_mut()
                            && !changed.insert(conflict.row_key.clone())
                        {
                            return Err(row_affected_twice());
                        }
                        let upsert = Upsert {
                            updates,
                            filter: update_filter.as_ref(),
                            inserted: &row,
                            existing_key: &conflict.row_key,
                            subqueries: repeated(update_subqueries.as_ref()),
                            rows_read,
                        };
                        let fired = update_firing.as_mut().map(|firing| (firing, &mut *tables));
                        let outcome =
                            stored.update_existing(writer, conflict_scope, upsert, fired)?;
                        stored.forget_generated_ids();
                        affected += outcome.affected_rows();
                        let Some(updated) = outcome.into_row() else {
                            continue;
                        };
                        if is_secured {
                            let image = BeforeStatement::of(&*writer);
                            for (row, checked) in [
                                (&updated.old, crate::merge::CheckedRow::InTheWay),
                                (&updated.new, crate::merge::CheckedRow::Updated),
                            ] {
                                security.check(
                                    image.reader(rows_read),
                                    scope,
                                    &table.name,
                                    row,
                                    checked,
                                )?;
                            }
                        }
                        if let Some(projection) = &updated_returning {
                            let image = BeforeStatement::of(&*writer);
                            let correlation = repeated(updated_subqueries.as_ref())
                                .map(|found| found.correlation(image.reader(rows_read)));
                            let shown = layout.row(
                                &updated.new,
                                || crate::system_columns::row_address(&table, &updated.key),
                                Some(&updated.old),
                                Some(&updated.new),
                            );
                            result_rows
                                .push(projection.project_reading(&shown, correlation.as_ref())?);
                        }
                        continue;
                    }
                    _ => {
                        crate::sqlite_conflicts::fails_by(clause);
                        return Err(conflict.error(&*writer, &table, &row));
                    }
                }
            }
        }
        if let Some(projection) = &returning {
            let image = BeforeStatement::of(&*writer);
            let correlation = repeated(returned_subqueries.as_ref())
                .map(|found| found.correlation(image.reader(rows_read)));
            let shown = layout.row(
                &row,
                || crate::system_columns::row_address(&table, &stored.key),
                None,
                Some(&row),
            );
            result_rows.push(projection.project_reading(&shown, correlation.as_ref())?);
        }
    }
    let changes = std::mem::take(&mut stored.changes);
    let first_generated = stored.first_generated;
    let last_rowid = stored.last_rowid;
    let last_identity = table.auto_increment_column().and(last_rowid);
    drop(stored);
    if let Some(firing) = firing {
        firing.finish();
    }
    if let Some(firing) = update_firing {
        firing.finish();
    }
    if let Some(firing) = replace_firing {
        firing.finish();
    }
    for change in &changes {
        if let Some(new) = &change.new {
            constraints::check_parents(writer, tables, &table, new, Some(&change.old))?;
        }
    }
    constraints::propagate(writer, tables, changes)?;
    inserted_children.check(writer, tables)?;
    let tag = format!("INSERT 0 {affected}");
    let mut result = match returning {
        Some(projection) => QueryResult::rows(tag, projection.columns, result_rows),
        None => QueryResult::command(tag),
    };
    result.warnings = warnings;
    result.last_insert_id = first_generated;
    result.last_insert_rowid = last_rowid;
    result.last_identity_value = last_identity;
    Ok(result)
}

/// Prepares the subqueries of a `RETURNING` list, which read the rows `rows_read` tells.
pub(crate) fn returning_subqueries(
    writer: &dyn KeyValueWrite,
    tables: &mut TableCache,
    returning: &mut Option<Vec<SelectItem>>,
    scope: Scope<'_>,
    rows_read: RowsRead,
) -> SqlResult<Option<crate::subquery::RowSubqueries>> {
    if !returning_mentions_subquery(returning) {
        return Ok(None);
    }
    let image = BeforeStatement::of(writer);
    let exprs = returning_exprs(returning).collect();
    crate::subquery::prepare_in_place(image.reader(rows_read), tables, exprs, scope).map(Some)
}

struct UpsertedRow {
    key: Vec<u8>,
    old: Vec<Value>,
    new: Vec<Value>,
}

enum UpsertOutcome {
    Skipped,
    Unchanged(UpsertedRow),
    Changed(UpsertedRow),
}

impl UpsertOutcome {
    fn affected_rows(&self) -> usize {
        let counts_twice = constraints::current_dialect() == Dialect::MySql;
        match self {
            Self::Skipped => 0,
            Self::Unchanged(_) if counts_twice => 0,
            Self::Changed(_) if counts_twice => 2,
            Self::Unchanged(_) | Self::Changed(_) => 1,
        }
    }

    fn into_row(self) -> Option<UpsertedRow> {
        match self {
            Self::Skipped => None,
            Self::Unchanged(row) | Self::Changed(row) => Some(row),
        }
    }
}

pub(crate) fn check_generated_always(
    table: &TableDefinition,
    targets: &[usize],
    rows: &[Vec<InsertValue>],
    overriding: Option<Overriding>,
) -> SqlResult<()> {
    if overriding.is_some() || constraints::keeps_identity_values() {
        return Ok(());
    }
    for (slot, &target) in targets.iter().enumerate() {
        let given = rows
            .iter()
            .any(|values| matches!(values.get(slot), Some(InsertValue::Expr(_))));
        if given && table.is_generated_always(target) {
            return Err(generated_always_given(table, target));
        }
    }
    Ok(())
}

fn generated_always_given(table: &TableDefinition, column: usize) -> SqlError {
    let name = &table.columns[column].name;
    SqlError::new(
        SqlState::GENERATED_ALWAYS,
        format!("cannot insert a non-DEFAULT value into column \"{name}\""),
    )
    .with_detail(generated_always_detail(name))
    .with_hint("Use OVERRIDING SYSTEM VALUE to override.")
}

fn generated_always_detail(name: &str) -> String {
    format!("Column \"{name}\" is an identity column defined as GENERATED ALWAYS.")
}

pub(crate) fn check_updated_to_default(
    table: &TableDefinition,
    targets: &[usize],
    assignments: &[(Name, InsertValue)],
) -> SqlResult<()> {
    for (&target, (_, value)) in targets.iter().zip(assignments) {
        let given = matches!(value, InsertValue::Expr(_));
        if table.is_generated(target)
            && !constraints::keeps_identity_values()
            && (given || crate::generated_columns::refuses_default())
        {
            return Err(crate::generated_columns::written(table, target, true));
        }
        if given && table.is_generated_always(target) {
            let name = &table.columns[target].name;
            return Err(SqlError::new(
                SqlState::GENERATED_ALWAYS,
                format!("column \"{name}\" can only be updated to DEFAULT"),
            )
            .with_detail(generated_always_detail(name)));
        }
    }
    Ok(())
}

fn identity_column_error(code: u16, message: String, table: &Name) -> SqlError {
    SqlError::new(SqlState::INVALID_COLUMN_REFERENCE, message)
        .with_sqlserver_code(code)
        .at(table.position)
}

fn identity_insert_off(table: &Name) -> SqlError {
    identity_column_error(
        544,
        format!(
            "Cannot insert explicit value for identity column in table '{}' when IDENTITY_INSERT is set to OFF.",
            crate::schemas::display(&table.text)
        ),
        table,
    )
}

fn identity_value_missing(table: &Name) -> SqlError {
    identity_column_error(
        545,
        format!(
            "Explicit value must be specified for identity column in table '{}' either when IDENTITY_INSERT is set to ON or when a replication user is inserting into a NOT FOR REPLICATION identity column.",
            crate::schemas::display(&table.text)
        ),
        table,
    )
}

fn identity_needs_column_list(table: &Name) -> SqlError {
    identity_column_error(
        8101,
        format!(
            "An explicit value for the identity column in table '{}' can only be specified when a column list is used and IDENTITY_INSERT is ON.",
            crate::schemas::display(&table.text)
        ),
        table,
    )
}

pub(crate) struct ChildRows<'t> {
    table: &'t TableDefinition,
    rows: Vec<Vec<Value>>,
    memory: WorkMemory,
}

impl<'t> ChildRows<'t> {
    pub(crate) fn new(table: &'t TableDefinition) -> Self {
        Self {
            table,
            rows: Vec::new(),
            memory: WorkMemory::new(),
        }
    }

    pub(crate) fn push(&mut self, row: &[Value]) -> SqlResult<()> {
        if self.table.foreign_keys.is_empty() {
            return Ok(());
        }
        self.memory.charge_row(row)?;
        self.rows.push(row.to_vec());
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn check(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
    ) -> SqlResult<()> {
        for row in &self.rows {
            constraints::check_parents(reader, tables, self.table, row, None)?;
        }
        Ok(())
    }

    pub(crate) fn check_and_forget(
        &mut self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
    ) -> SqlResult<()> {
        self.check(reader, tables)?;
        self.rows.clear();
        let used = self.memory.used();
        self.memory.release(used);
        Ok(())
    }
}

fn resolved_updates(
    table: &TableDefinition,
    scope: Scope<'_>,
    assignments: &[(Name, InsertValue)],
) -> SqlResult<Vec<(usize, InsertValue)>> {
    let targets = if constraints::current_dialect() == Dialect::PostgreSql {
        updated_columns(table, assignments)?
    } else {
        let mut targets = Vec::with_capacity(assignments.len());
        for (name, _) in assignments {
            targets.extend(target_columns(table, std::slice::from_ref(name))?);
        }
        targets
    };
    check_updated_to_default(table, &targets, assignments)?;
    let mut updates = Vec::with_capacity(assignments.len());
    for (index, (_, value)) in targets.into_iter().zip(assignments) {
        let mut value = value.clone();
        if let InsertValue::Expr(expr) = &mut value {
            point_inserted_values(expr, table)?;
            reject_aggregates(expr, "ON DUPLICATE KEY UPDATE")?;
            check_columns(expr, scope)?;
        }
        updates.push((index, value));
    }
    Ok(updates)
}

fn resolved_update_filter(
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: &Expr,
) -> SqlResult<Expr> {
    let mut filter = filter.clone();
    point_inserted_values(&mut filter, table)?;
    reject_aggregates(&filter, "ON CONFLICT DO UPDATE ... WHERE")?;
    check_columns(&filter, scope)?;
    Ok(filter)
}

fn point_inserted_values(expr: &mut Expr, table: &TableDefinition) -> SqlResult<()> {
    if let ExprKind::Function { name, arguments } = &expr.kind
        && name == "values"
        && let [argument] = arguments.as_slice()
        && let ExprKind::Column { name: column, .. } = &argument.kind
    {
        let index = table.column_index(column).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{column}\" does not exist"),
            )
            .at(argument.position)
        })?;
        expr.kind = ExprKind::Slot {
            index: table.columns.len() + index,
            sql_type: Some(table.columns[index].sql_type),
        };
        return Ok(());
    }
    for child in children_mut(expr) {
        point_inserted_values(child, table)?;
    }
    Ok(())
}

/// The index that finds the rows an `INSERT ... ON CONFLICT (target)` conflicts with.
pub(crate) fn arbiter_index_name(
    table: &TableDefinition,
    target: &ConflictTarget,
    alias: Option<&str>,
) -> SqlResult<String> {
    ConflictArbiter::of(table, target, alias).map(|arbiter| arbiter.index_name(table))
}

struct Conflict {
    index: Option<usize>,
    row_key: Vec<u8>,
}

#[derive(Clone, Copy)]
enum ConflictArbiter {
    PrimaryKey,
    UniqueIndex(usize),
}

impl ConflictArbiter {
    fn of(
        table: &TableDefinition,
        target: &ConflictTarget,
        alias: Option<&str>,
    ) -> SqlResult<Self> {
        match target {
            ConflictTarget::Constraint(name) => Self::named(table, name),
            ConflictTarget::Inferred {
                columns,
                expressions,
                predicate,
            } => {
                let label = alias.unwrap_or_else(|| crate::schemas::base_name(&table.name));
                for expr in expressions.iter().chain(predicate) {
                    check_inference_columns(table, label, expr)?;
                }
                Self::inferred(table, columns, expressions, predicate.as_ref())
            }
        }
    }

    fn named(table: &TableDefinition, name: &Name) -> SqlResult<Self> {
        if !table.primary_key.is_empty() && table.primary_key_constraint_name() == name.text {
            return Ok(Self::PrimaryKey);
        }
        if let Some(position) = table
            .indexes
            .iter()
            .position(|index| index.is_constraint() && index.name == name.text)
        {
            return Ok(Self::UniqueIndex(position));
        }
        let without_index = table.checks.iter().any(|check| check.name == name.text)
            || table.foreign_keys.iter().any(|key| key.name == name.text);
        if without_index {
            return Err(SqlError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "constraint in ON CONFLICT clause has no associated index",
            )
            .at(name.position));
        }
        Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!(
                "constraint \"{}\" for table \"{}\" does not exist",
                name.text,
                crate::schemas::base_name(&table.name)
            ),
        )
        .at(name.position))
    }

    fn inferred(
        table: &TableDefinition,
        names: &[Name],
        expressions: &[Expr],
        predicate: Option<&Expr>,
    ) -> SqlResult<Self> {
        let mut columns = target_columns(table, names)?;
        columns.sort_unstable();
        let mut primary_key = table.primary_key.clone();
        primary_key.sort_unstable();
        if expressions.is_empty() && !primary_key.is_empty() && primary_key == columns {
            return Ok(Self::PrimaryKey);
        }
        let as_stored = |mut expr: Expr| {
            crate::stored_expressions::name_calls_as_stored(&mut expr);
            crate::stored_expressions::name_unmarked_calls_as_stored(&mut expr);
            without_places(expr)
        };
        let expressions: Vec<Expr> = expressions.iter().cloned().map(as_stored).collect();
        let predicate = predicate.cloned().map(as_stored);
        let covers = |index: &crate::encoding::IndexDefinition| {
            let mut indexed: Vec<usize> = index.plain_columns().map(|(_, column)| column).collect();
            indexed.sort_unstable();
            let computed: Vec<&Expr> = index
                .computed
                .expressions
                .iter()
                .flatten()
                .filter_map(|expression| expression.parsed().ok())
                .collect();
            index.unique
                && !index.building
                && indexed == columns
                && computed.len() + indexed.len() == index.columns.len()
                && computed.iter().all(|expr| expressions.contains(expr))
                && expressions.iter().all(|expr| computed.contains(&expr))
        };
        let takes_target = |index: &crate::encoding::IndexDefinition| {
            let own = index
                .computed
                .predicate
                .as_ref()
                .and_then(|own| own.parsed().ok());
            own.is_some_and(|own| {
                predicate.as_ref().is_some_and(|given| {
                    plan::implies(given, own, table, crate::partitions::table_scope(table))
                })
            })
        };
        let matching = table
            .indexes
            .iter()
            .position(|index| index.computed.predicate.is_none() && covers(index))
            .or_else(|| {
                table
                    .indexes
                    .iter()
                    .position(|index| covers(index) && takes_target(index))
            });
        matching
            .map(Self::UniqueIndex)
            .ok_or_else(no_matching_arbiter)
    }

    fn index_name(self, table: &TableDefinition) -> String {
        match self {
            Self::PrimaryKey => table.primary_key_constraint_name(),
            Self::UniqueIndex(position) => table
                .indexes
                .get(position)
                .map_or_else(String::new, |index| index.name.clone()),
        }
    }

    fn exclusion_of(self, table: &TableDefinition) -> Option<&crate::encoding::IndexDefinition> {
        match self {
            Self::PrimaryKey => None,
            Self::UniqueIndex(position) => table
                .indexes
                .get(position)
                .filter(|index| index.is_exclusion()),
        }
    }

    /// Refuses to look for conflicts in an index whose rows may be in conflict for a while.
    fn refuse_deferrable(arbiter: Option<Self>, table: &TableDefinition) -> SqlResult<()> {
        let looked_in = match arbiter {
            Some(Self::PrimaryKey) => return Ok(()),
            Some(Self::UniqueIndex(position)) => {
                table.indexes.get(position..=position).unwrap_or_default()
            }
            None => table.indexes.as_slice(),
        };
        if looked_in
            .iter()
            .all(crate::encoding::IndexDefinition::is_immediate)
        {
            return Ok(());
        }
        Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
        ))
    }

    fn decides(self, conflict: &Conflict) -> bool {
        match self {
            Self::PrimaryKey => conflict.index.is_none(),
            Self::UniqueIndex(position) => conflict.index == Some(position),
        }
    }
}

/// The index of the exclusion constraint `target` names in the partitioned `table`: each partition
/// looks in its own one.
pub(crate) fn exclusion_arbiter(
    table: &TableDefinition,
    target: &ConflictTarget,
) -> SqlResult<Option<u32>> {
    let ConflictTarget::Constraint(name) = target else {
        return Ok(None);
    };
    Ok(ConflictArbiter::named(table, name)?
        .exclusion_of(table)
        .map(|index| index.id))
}

pub(crate) fn routed_conflict_target(
    table: &TableDefinition,
    target: &ConflictTarget,
) -> SqlResult<ConflictTarget> {
    let ConflictTarget::Constraint(name) = target else {
        return Ok(target.clone());
    };
    let arbiter = ConflictArbiter::named(table, name)?;
    let columns = match arbiter {
        ConflictArbiter::PrimaryKey => table.primary_key.clone(),
        ConflictArbiter::UniqueIndex(position) => table
            .indexes
            .get(position)
            .map(|index| index.columns.clone())
            .unwrap_or_default(),
    };
    Ok(ConflictTarget::Inferred {
        columns: columns
            .iter()
            .filter_map(|&column| table.columns.get(column))
            .map(|column| Name {
                text: column.name.clone(),
                position: name.position,
            })
            .collect(),
        expressions: Vec::new(),
        predicate: None,
    })
}

fn no_matching_arbiter() -> SqlError {
    if crate::constraints::current_dialect() == Dialect::Sqlite {
        return SqlError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint",
        )
        .with_sqlite_code(1);
    }
    SqlError::new(
        SqlState::INVALID_COLUMN_REFERENCE,
        "there is no unique or exclusion constraint matching the ON CONFLICT specification",
    )
}

fn check_inference_columns(table: &TableDefinition, label: &str, expr: &Expr) -> SqlResult<()> {
    match &expr.kind {
        ExprKind::Subquery(_) => {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot use subquery in index predicate",
            )
            .at(expr.position));
        }
        ExprKind::Column {
            qualifier: Some(qualifier),
            ..
        } if !qualifier.eq_ignore_ascii_case(label)
            && !crate::schemas::base_name(qualifier).eq_ignore_ascii_case(label) =>
        {
            return Err(SqlError::new(
                SqlState::UNDEFINED_TABLE,
                format!("missing FROM-clause entry for table \"{qualifier}\""),
            )
            .at(expr.position));
        }
        ExprKind::Column { name, .. } if table.column_index(name).is_none() => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{name}\" does not exist"),
            )
            .at(expr.position));
        }
        _ => {}
    }
    for child in crate::eval::children(expr) {
        check_inference_columns(table, label, child)?;
    }
    Ok(())
}

fn row_affected_twice() -> SqlError {
    SqlError::new(
        SqlState::CARDINALITY_VIOLATION,
        "ON CONFLICT DO UPDATE command cannot affect row a second time",
    )
    .with_hint("Ensure that no rows proposed for insertion within the same command have duplicate constrained values.")
}

impl Conflict {
    fn error(&self, reader: &dyn KeyValueRead, table: &TableDefinition, row: &[Value]) -> SqlError {
        match self.index {
            None => duplicate_key(table, row),
            Some(position) => {
                indexes::conflict_error(reader, table, &table.indexes[position], row, &self.row_key)
            }
        }
    }
}

pub(crate) fn stored_row(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    row_key: &[u8],
) -> SqlResult<Option<Vec<Value>>> {
    match reader.get(row_key)? {
        Some(bytes) => Ok(Some(decode_row(&bytes, &table.columns)?)),
        None => Ok(None),
    }
}

pub(crate) fn delete_row(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row_key: &[u8],
) -> SqlResult<Vec<Value>> {
    let bytes = writer
        .get(row_key)?
        .ok_or_else(|| crate::encoding::corrupt("row"))?;
    let row = decode_row(&bytes, &table.columns)?;
    if !table.indexes.is_empty() {
        indexes::delete_entries(writer, table, &row, row_key)?;
    }
    writer.delete(row_key)?;
    crate::sqlite_values::note_deleted(writer, table, &row)?;
    usage_counters::rows_deleted(table.id, 1);
    crate::online_rebuild::mirror_erase(writer, table, &row, row_key)?;
    Ok(row)
}

fn put_row_checked(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row: &[Value],
    row_key: &[u8],
) -> SqlResult<()> {
    if let Some((position, other)) = indexes::first_unique_conflict(writer, table, row, row_key)? {
        return Err(indexes::conflict_error(
            &*writer,
            table,
            &table.indexes[position],
            row,
            &other,
        ));
    }
    let encoded = crate::column_encryption::encode_table_row(writer, table, row)?;
    writer.put(row_key, &encoded)?;
    indexes::put_entries(writer, table, row, row_key)?;
    crate::online_rebuild::mirror_write(writer, table, row, row_key)
}

pub(crate) struct StoredRows<'a> {
    table: &'a TableDefinition,
    key: Vec<u8>,
    prefix_length: usize,
    encoded: Vec<u8>,
    next_row_id: NextRowId,
    auto_increment: Option<usize>,
    identity_seed: IdentitySeed,
    identity_insert: bool,
    next_auto_value: Option<i64>,
    first_generated: Option<u64>,
    last_rowid: Option<i64>,
    row_id_given: bool,
    checks: Option<&'a PreparedChecks>,
    track: bool,
    changes: Vec<RowChange>,
}

enum NextRowId {
    Unknown,
    Next(u64),
    Exhausted,
}

impl<'a> StoredRows<'a> {
    pub(crate) fn checked(table: &'a TableDefinition, checks: &'a PreparedChecks) -> Self {
        let mut stored = Self::new(table);
        stored.checks = Some(checks);
        stored
    }

    pub(crate) fn set_identity_insert(&mut self, on: bool) {
        self.identity_insert = on;
    }

    /// Gives the next row this rowid, in a table without a primary key.
    pub(crate) fn set_next_row_id(&mut self, rowid: i64) {
        self.next_row_id = NextRowId::Next(rowid as u64);
        self.row_id_given = true;
    }

    pub(crate) fn forget_generated_ids(&mut self) {
        self.next_row_id = NextRowId::Unknown;
        self.next_auto_value = None;
    }

    pub(crate) fn new(table: &'a TableDefinition) -> Self {
        let key = rows_prefix(table.id);
        Self {
            table,
            prefix_length: key.len(),
            key,
            encoded: Vec::new(),
            next_row_id: NextRowId::Unknown,
            auto_increment: table.auto_increment_column(),
            identity_seed: table.identity_seed(),
            identity_insert: false,
            next_auto_value: None,
            first_generated: None,
            last_rowid: None,
            row_id_given: false,
            checks: None,
            track: false,
            changes: Vec::new(),
        }
    }

    pub(crate) fn next_identity_value(
        reader: &dyn KeyValueRead,
        table: &'a TableDefinition,
    ) -> SqlResult<Option<i64>> {
        let Some(index) = table.auto_increment_column() else {
            return Ok(None);
        };
        let stored = Self::new(table);
        let furthest = stored.furthest_auto_value(reader, index)?;
        Ok(stored.identity_seed.next_after(furthest))
    }

    fn furthest_auto_value(
        &self,
        reader: &dyn KeyValueRead,
        index: usize,
    ) -> SqlResult<Option<i64>> {
        let stored = self.furthest_stored_auto_value(reader, index)?;
        crate::sequences::further_than_drawn(reader, self.table, self.identity_seed, stored)
    }

    fn furthest_stored_auto_value(
        &self,
        reader: &dyn KeyValueRead,
        index: usize,
    ) -> SqlResult<Option<i64>> {
        if self.table.primary_key.first() != Some(&index) {
            return crate::partition_dml::furthest_in_table(
                reader,
                self.table,
                index,
                self.identity_seed,
            );
        }
        let prefix = rows_prefix(self.table.id);
        let direction = if self.identity_seed.scans_backward() {
            ScanDirection::Backward
        } else {
            ScanDirection::Forward
        };
        let mut last = None;
        reader.scan(&prefix, &prefix_end(&prefix), direction, &mut |_, value| {
            last = Some(value.to_vec());
            Ok(false)
        })?;
        let Some(bytes) = last else {
            return Ok(None);
        };
        let row = decode_row(&bytes, &self.table.columns)?;
        Ok(row.get(index).and_then(Value::as_integer))
    }

    fn fill_auto_increment(
        &mut self,
        reader: &dyn KeyValueRead,
        row: &mut [Value],
    ) -> SqlResult<()> {
        let Some(index) = self.auto_increment else {
            return Ok(());
        };
        let column = &self.table.columns[index];
        let given = row[index].as_integer();
        if self.identity_insert && given.is_none() {
            return Err(SqlError::new(
                SqlState::NOT_NULL_VIOLATION,
                "DEFAULT or NULL are not allowed as explicit identity values.",
            )
            .with_sqlserver_code(339));
        }
        let seed = self.identity_seed;
        let next = match self.next_auto_value {
            Some(next) => next,
            None => seed
                .next_after(self.furthest_auto_value(reader, index)?)
                .ok_or_else(|| auto_increment_exhausted(column))?,
        };
        let kept = match given {
            Some(0) => {
                self.identity_insert
                    || crate::constraints::current_dialect() != crate::dialect::Dialect::MySql
            }
            other => other.is_some(),
        };
        match given {
            Some(value) if kept => {
                self.next_auto_value = match seed.next_after(Some(value)) {
                    Some(after) if seed.is_beyond(after, next) => Some(after),
                    Some(_) => Some(next),
                    None => None,
                };
            }
            _ => {
                row[index] = convert(Value::BigInt(next), column.sql_type, Conversion::Assignment)
                    .map_err(|_| auto_increment_exhausted(column))?;
                self.first_generated.get_or_insert(next as u64);
                self.next_auto_value = next.checked_add(seed.increment);
            }
        }
        Ok(())
    }

    fn update_existing(
        &mut self,
        writer: &mut dyn KeyValueWrite,
        scope: Scope<'_>,
        upsert: Upsert<'_>,
        mut firing: Option<(&mut Firing, &mut TableCache)>,
    ) -> SqlResult<UpsertOutcome> {
        let Upsert {
            updates,
            filter,
            inserted,
            existing_key,
            subqueries,
            rows_read,
        } = upsert;
        let table = self.table;
        let existing_bytes = writer
            .get(existing_key)?
            .ok_or_else(|| crate::encoding::corrupt("row"))?;
        let existing = decode_row(&existing_bytes, &table.columns)?;
        let mut combined = existing.clone();
        {
            let mut both = existing.clone();
            both.extend_from_slice(inserted);
            let image = BeforeStatement::of(&*writer);
            let correlation = subqueries.map(|found| found.correlation(image.reader(rows_read)));
            if let Some(filter) = filter {
                let passes = Evaluator {
                    scope,
                    row: &both,
                    correlation: correlation.as_ref(),
                }
                .eval(filter, Some(SqlType::Boolean))?;
                if passes != Value::Boolean(true) {
                    return Ok(UpsertOutcome::Skipped);
                }
            }
            let sees_earlier_assignments = constraints::current_dialect() == Dialect::MySql;
            let mut assigned_row = AssignedRow::default();
            for (index, value) in updates {
                let evaluator = Evaluator {
                    scope,
                    row: &both,
                    correlation: correlation.as_ref(),
                };
                let assigned = match assigned_field(value) {
                    Some(field) => {
                        let found = assigned_row
                            .value(&field, |subquery| evaluator.eval(subquery, None))?;
                        assign(found, &table.columns[*index])?
                    }
                    None => assigned_value(&evaluator, value, table, *index, assign)?,
                };
                if sees_earlier_assignments {
                    both[*index] = assigned.clone();
                }
                combined[*index] = assigned;
            }
        }
        let assigned: Vec<usize> = updates.iter().map(|(index, _)| *index).collect();
        crate::on_update_timestamps::stamp(table, &existing, &mut combined, &assigned)?;
        if let Some((firing, tables)) = firing.as_mut()
            && firing.has_before()
            && firing.before_row(
                writer,
                tables,
                Some(existing.as_slice()),
                Some(&mut combined),
            )? == RowOutcome::Skip
        {
            return Ok(UpsertOutcome::Skipped);
        }
        if let Some(checks) = self.checks {
            checks.generate(&*writer, table, &mut combined)?;
        }
        if combined == existing {
            if let Some((firing, tables)) = firing {
                firing.after_row(
                    writer,
                    tables,
                    Some(existing.as_slice()),
                    Some(combined.as_slice()),
                )?;
            }
            return Ok(UpsertOutcome::Unchanged(UpsertedRow {
                key: existing_key.to_vec(),
                old: existing,
                new: combined,
            }));
        }
        check_not_null(table, &combined)?;
        if let Some(checks) = self.checks {
            checks.check(&*writer, table, &combined)?;
        }
        if self.track || !table.foreign_keys.is_empty() {
            self.changes.push(RowChange {
                table: Arc::new(table.clone()),
                old: existing.clone(),
                new: Some(combined.clone()),
            });
        }
        let new_key = if table.primary_key.is_empty() {
            existing_key.to_vec()
        } else {
            row_key(table, &combined)
        };
        if !table.indexes.is_empty() {
            indexes::delete_entries(writer, table, &existing, existing_key)?;
            if new_key != existing_key {
                writer.delete(existing_key)?;
                if writer.get(&new_key)?.is_some() {
                    return Err(duplicate_key(table, &combined));
                }
            }
            put_row_checked(writer, table, &combined, &new_key)?;
        } else {
            let encoded = crate::column_encryption::encode_table_row(writer, table, &combined)?;
            if new_key == existing_key {
                writer.put(existing_key, &encoded)?;
            } else {
                writer.delete(existing_key)?;
                if !writer.put_if_absent(&new_key, &encoded)? {
                    return Err(duplicate_key(table, &combined));
                }
            }
            crate::online_rebuild::mirror_write(writer, table, &combined, &new_key)?;
        }
        usage_counters::rows_updated(table.id, 1);
        if new_key != existing_key {
            crate::online_rebuild::mirror_erase(writer, table, &existing, existing_key)?;
        }
        if let Some((firing, tables)) = firing {
            firing.after_row(
                writer,
                tables,
                Some(existing.as_slice()),
                Some(combined.as_slice()),
            )?;
        }
        Ok(UpsertOutcome::Changed(UpsertedRow {
            key: new_key,
            old: existing,
            new: combined,
        }))
    }

    pub(crate) fn insert(
        &mut self,
        writer: &mut dyn KeyValueWrite,
        row: &mut [Value],
    ) -> SqlResult<()> {
        match self.try_insert(writer, row)? {
            None => Ok(()),
            Some(conflict) => Err(conflict.error(&*writer, self.table, row)),
        }
    }

    fn try_insert(
        &mut self,
        writer: &mut dyn KeyValueWrite,
        row: &mut [Value],
    ) -> SqlResult<Option<Conflict>> {
        let table = self.table;
        if self.auto_increment.is_some() {
            self.fill_auto_increment(writer, row)?;
        }
        if let Some(checks) = self.checks {
            checks.generate(&*writer, table, row)?;
        }
        check_not_null(table, row)?;
        if let Some(checks) = self.checks {
            checks.check(&*writer, table, row)?;
        }
        self.encoded.clear();
        crate::column_encryption::encode_table_row_into(&mut self.encoded, writer, table, row)?;
        self.key.truncate(self.prefix_length);
        if table.primary_key.is_empty() {
            let id = match self.next_row_id {
                NextRowId::Unknown => next_hidden_row_id(writer, table)?,
                NextRowId::Next(id) => id,
                NextRowId::Exhausted => return Err(row_identifiers_used(table)),
            };
            self.next_row_id = id
                .checked_add(1)
                .map_or(NextRowId::Exhausted, NextRowId::Next);
            self.key.extend_from_slice(&id.to_be_bytes());
            if std::mem::take(&mut self.row_id_given) {
                self.next_row_id = NextRowId::Unknown;
                if writer.get(&self.key)?.is_some() {
                    return Ok(Some(Conflict {
                        index: None,
                        row_key: self.key.clone(),
                    }));
                }
            }
            if let Some(conflict) = self.unique_conflict(writer, row)? {
                return Ok(Some(conflict));
            }
            writer.put(&self.key, &self.encoded)?;
            indexes::put_entries(writer, table, row, &self.key)?;
            crate::online_rebuild::mirror_write(writer, table, row, &self.key)?;
            usage_counters::rows_inserted(table.id, 1);
            self.last_rowid = i64::try_from(id).ok();
            return Ok(None);
        }
        for &index in &table.primary_key {
            encode_column_key(&mut self.key, &row[index], table.columns[index].sql_type);
        }
        if let Some(row_key) =
            indexes::primary_key_conflict_by_function(writer, table, row, &self.key)?
        {
            return Ok(Some(Conflict {
                index: None,
                row_key,
            }));
        }
        let inserted = if table.indexes.is_empty() {
            writer.put_if_absent(&self.key, &self.encoded)?
        } else if writer.get(&self.key)?.is_some() {
            false
        } else if let Some(conflict) = self.unique_conflict(writer, row)? {
            return Ok(Some(conflict));
        } else {
            writer.put(&self.key, &self.encoded)?;
            indexes::put_entries(writer, table, row, &self.key)?;
            true
        };
        if inserted {
            usage_counters::rows_inserted(table.id, 1);
            crate::online_rebuild::mirror_write(writer, table, row, &self.key)?;
        }
        if !inserted {
            return Ok(Some(Conflict {
                index: None,
                row_key: self.key.clone(),
            }));
        }
        if let Some(index) = self.auto_increment {
            self.last_rowid = row[index].as_integer();
        } else if crate::constraints::current_dialect() == Dialect::Sqlite {
            self.last_rowid = Some(crate::system_columns::sqlite_rowid(table, &self.key));
        }
        Ok(None)
    }

    fn arbitrated(
        &self,
        reader: &dyn KeyValueRead,
        arbiter: Option<ConflictArbiter>,
        found: Conflict,
        row: &[Value],
    ) -> SqlResult<Conflict> {
        let Some(arbiter) = arbiter.filter(|arbiter| !arbiter.decides(&found)) else {
            return Ok(found);
        };
        let existing = match arbiter {
            ConflictArbiter::PrimaryKey => reader.get(&self.key)?.map(|_| self.key.clone()),
            ConflictArbiter::UniqueIndex(position) => indexes::unique_conflict(
                reader,
                self.table,
                &self.table.indexes[position],
                row,
                &[],
            )?,
        };
        let index = match arbiter {
            ConflictArbiter::PrimaryKey => None,
            ConflictArbiter::UniqueIndex(position) => Some(position),
        };
        match existing {
            Some(row_key) => Ok(Conflict { index, row_key }),
            None => Err(found.error(reader, self.table, row)),
        }
    }

    fn unique_conflict(
        &self,
        reader: &dyn KeyValueRead,
        row: &[Value],
    ) -> SqlResult<Option<Conflict>> {
        Ok(
            indexes::first_unique_conflict(reader, self.table, row, &self.key)?.map(
                |(position, row_key)| Conflict {
                    index: Some(position),
                    row_key,
                },
            ),
        )
    }
}

pub(crate) fn auto_increment_exhausted(column: &Column) -> SqlError {
    SqlError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!(
            "the AUTO_INCREMENT column \"{}\" has used every value of type {}",
            column.name,
            column.sql_type.name()
        ),
    )
}

fn literal_value(literal: &LiteralToken<'_>, column: &Column, position: usize) -> SqlResult<Value> {
    let hint = Some(column.sql_type);
    let value = match literal {
        LiteralToken::Null => Ok(Value::Null),
        LiteralToken::Boolean(flag) => Ok(Value::Boolean(*flag)),
        LiteralToken::Integer(number) => {
            crate::eval::literal_value(&crate::ast::Literal::Integer(*number), hint)
        }
        LiteralToken::Decimal(text) => crate::eval::decimal_constant(text, hint),
        LiteralToken::String(text) => crate::eval::string_constant(text, hint),
    }
    .map_err(|error| error.at_if_unplaced(position))?;
    assign(value, column).map_err(|error| error.at_if_unplaced(position))
}

fn view_literal(literal: &LiteralToken<'_>, position: usize) -> InsertValue {
    let literal = match literal {
        LiteralToken::Null => crate::ast::Literal::Null,
        LiteralToken::Boolean(flag) => crate::ast::Literal::Boolean(*flag),
        LiteralToken::Integer(number) => crate::ast::Literal::Integer(*number),
        LiteralToken::Decimal(text) => crate::ast::Literal::Decimal(text.to_string()),
        LiteralToken::String(text) => crate::ast::Literal::String(text.to_string()),
    };
    InsertValue::Expr(Expr {
        kind: ExprKind::Literal(literal),
        position,
    })
}

fn insert_literals_into_view(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &LiteralRows<'_>,
) -> SqlResult<QueryResult> {
    let mut rows = Vec::with_capacity(insert.rows);
    let mut literals = Vec::with_capacity(insert.width);
    let mut at = insert.first_row();
    for _ in 0..insert.rows {
        insert.next_row(&mut at, &mut literals);
        rows.push(
            literals
                .iter()
                .map(|(position, literal)| view_literal(literal, *position))
                .collect(),
        );
    }
    let statement = Insert {
        row_security: None,
        table: insert.table.clone(),
        columns: None,
        source: InsertSource::Values(rows),
        returning: None,
        on_duplicate: OnDuplicate::Fail,
        conflict_target: None,
        rollback_on_conflict: false,
        keeps_changes_on_conflict: false,
        overriding: None,
    };
    self::insert(writer, tables, &statement)
}

fn insert_literals_routed(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &LiteralRows<'_>,
    table: &TableDefinition,
) -> SqlResult<QueryResult> {
    let mut rows = Vec::with_capacity(insert.rows);
    let mut literals = Vec::with_capacity(insert.width);
    let mut at = insert.first_row();
    for _ in 0..insert.rows {
        insert.next_row(&mut at, &mut literals);
        let mut row = Vec::with_capacity(insert.width);
        for (index, (position, literal)) in literals.iter().enumerate() {
            let value = literal_value(literal, &table.columns[index], *position)?;
            row.push(InsertValue::Expr(Expr {
                kind: ExprKind::Constant {
                    sql_type: value.sql_type(),
                    value,
                },
                position: *position,
            }));
        }
        rows.push(row);
    }
    let columns = table.columns[..insert.width]
        .iter()
        .map(|column| Name {
            text: column.name.clone(),
            position: insert.table.name.position,
        })
        .collect();
    let statement = Insert {
        row_security: None,
        table: insert.table.clone(),
        columns: Some(columns),
        source: InsertSource::Values(rows),
        returning: None,
        on_duplicate: OnDuplicate::Fail,
        conflict_target: None,
        rollback_on_conflict: false,
        keeps_changes_on_conflict: false,
        overriding: None,
    };
    self::insert(writer, tables, &statement)
}

pub(crate) fn insert_literals(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    insert: &LiteralRows<'_>,
) -> SqlResult<QueryResult> {
    if crate::updatable_views::is_view(writer, tables, &insert.table)? {
        return insert_literals_into_view(writer, tables, insert);
    }
    let table = tables.require_target(writer, &insert.table.name, "insert into")?;
    if !table.generated.is_empty() {
        return insert_literals_into_view(writer, tables, insert);
    }
    if insert.width > table.columns.len() {
        return Err(SqlError::syntax(
            "INSERT has more expressions than target columns",
            insert.table.name.position,
        ));
    }
    if !constraints::keeps_identity_values()
        && let Some(column) = (0..insert.width).find(|&column| table.is_generated_always(column))
    {
        return Err(generated_always_given(&table, column));
    }
    if crate::partitions::partitioned(writer, tables, &table)?.is_some() {
        return insert_literals_routed(writer, tables, insert, &table);
    }
    if crate::sequences::mentions_nextval(&table) {
        crate::sequences::load_all(writer)?;
    }
    let checks = PreparedChecks::of(&table)?.with_partitions(writer, tables, &table)?;
    let mut firing = Firing::for_table(&mut *writer, tables, &table, TriggerEvent::Insert, &[])?;
    let mut stored = StoredRows::new(&table);
    stored.checks = Some(&checks);
    let mut children = ChildRows::new(&table);
    let mut literals = Vec::with_capacity(insert.width);
    let mut row = Vec::with_capacity(table.columns.len());
    let mut at = insert.first_row();
    let mut inserted = 0usize;
    for _ in 0..insert.rows {
        insert.next_row(&mut at, &mut literals);
        row.clear();
        for (index, column) in table.columns.iter().enumerate() {
            row.push(match literals.get(index) {
                Some((position, literal)) => literal_value(literal, column, *position)?,
                None => default_value(&table, index)?,
            });
        }
        if let Some(firing) = firing.as_mut()
            && firing.has_before()
        {
            let outcome = firing.before_row(writer, tables, None, Some(&mut row))?;
            stored.forget_generated_ids();
            if outcome == RowOutcome::Skip {
                continue;
            }
        }
        stored.insert(writer, &mut row)?;
        children.push(&row)?;
        inserted += 1;
        if let Some(firing) = firing.as_mut() {
            firing.after_row(writer, tables, None, Some(row.as_slice()))?;
            stored.forget_generated_ids();
        }
    }
    let first_generated = stored.first_generated;
    let last_rowid = stored.last_rowid;
    drop(stored);
    if let Some(firing) = firing {
        firing.finish();
    }
    children.check(writer, tables)?;
    let mut result = QueryResult::command(format!("INSERT 0 {inserted}"));
    result.last_insert_id = first_generated;
    result.last_insert_rowid = last_rowid;
    Ok(result)
}

struct Projection<'a> {
    columns: Vec<OutputColumn>,
    items: Vec<ProjectedItem<'a>>,
    scope: Scope<'a>,
    each_column_once: bool,
    correlation: Option<&'a Correlation<'a>>,
}

enum ProjectedItem<'a> {
    Column(usize),
    Expr(&'a Expr),
}

pub(crate) fn project_rows(
    items: &[SelectItem],
    scope: Scope<'_>,
    rows: &[Vec<Value>],
) -> SqlResult<(Vec<OutputColumn>, Vec<Vec<Value>>)> {
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            reject_aggregates(expr, "OUTPUT")?;
        }
    }
    let projection = Projection::new(items, scope)?;
    let mut projected = Vec::with_capacity(rows.len());
    for row in rows {
        projected.push(projection.project(row)?);
    }
    Ok((projection.columns, projected))
}

pub(crate) fn returned_rows(
    items: &Option<Vec<SelectItem>>,
    scope: Scope<'_>,
    rows: &[Vec<Value>],
    correlation: Option<&Correlation<'_>>,
) -> SqlResult<Option<ReturnedRows>> {
    let Some(projection) = returning(items, scope)? else {
        return Ok(None);
    };
    let mut projected = Vec::with_capacity(rows.len());
    for row in rows {
        projected.push(projection.project_reading(row, correlation)?);
    }
    Ok(Some((projection.columns, projected)))
}

pub(crate) fn returned_columns(
    items: &Option<Vec<SelectItem>>,
    scope: Scope<'_>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    Ok(returning(items, scope)?.map(|projection| projection.columns))
}

fn returning<'a>(
    items: &'a Option<Vec<SelectItem>>,
    scope: Scope<'a>,
) -> SqlResult<Option<Projection<'a>>> {
    let Some(items) = items else {
        return Ok(None);
    };
    for item in items {
        if let SelectItem::Expr { expr, .. } = item {
            reject_aggregates(expr, "RETURNING")?;
        }
    }
    Projection::new(items, scope).map(Some)
}

impl<'a> Projection<'a> {
    fn new(items: &'a [SelectItem], scope: Scope<'a>) -> SqlResult<Self> {
        let mut columns = Vec::with_capacity(items.len());
        let mut projected = Vec::with_capacity(items.len());
        for item in items {
            match item {
                SelectItem::Wildcard {
                    qualifier,
                    position,
                } => {
                    if matches!(scope, Scope::Empty) {
                        return Err(SqlError::syntax(
                            "SELECT * with no tables specified is not valid",
                            *position,
                        ));
                    }
                    for (offset, name) in scope.wildcard_columns(qualifier.as_deref(), *position)? {
                        columns.push(OutputColumn {
                            name: crate::temp_tables::display_name(&name).to_owned(),
                            sql_type: scope.column_type(offset),
                        });
                        projected.push(ProjectedItem::Column(offset));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    check_columns(expr, scope)?;
                    let column = match &expr.kind {
                        ExprKind::Column { qualifier, name } => scope
                            .column(qualifier.as_deref(), name, expr.position)
                            .ok()
                            .map(|offset| (offset, scope.column_type(offset))),
                        ExprKind::Slot { index, sql_type } => Some((*index, *sql_type)),
                        _ => None,
                    };
                    columns.push(OutputColumn {
                        name: alias.clone().unwrap_or_else(|| output_name(expr)),
                        sql_type: match column {
                            Some((_, sql_type)) => sql_type,
                            None => typing::static_type(expr, scope),
                        },
                    });
                    projected.push(match column {
                        Some((index, _)) => ProjectedItem::Column(index),
                        None => ProjectedItem::Expr(expr),
                    });
                }
            }
        }
        let width = projected
            .iter()
            .filter_map(|item| match item {
                ProjectedItem::Column(index) => Some(index + 1),
                ProjectedItem::Expr(_) => None,
            })
            .max()
            .unwrap_or(0);
        let mut taken = vec![false; width];
        let each_column_once = projected.iter().all(|item| match item {
            ProjectedItem::Column(index) => !std::mem::replace(&mut taken[*index], true),
            ProjectedItem::Expr(_) => false,
        });
        Ok(Self {
            columns,
            items: projected,
            scope,
            each_column_once,
            correlation: None,
        })
    }

    fn output_named(&self, name: &str, position: usize) -> SqlResult<usize> {
        let mut found: Option<(usize, Option<usize>)> = None;
        for (index, column) in self.columns.iter().enumerate() {
            if column.name != name {
                continue;
            }
            let source = self.source_column(index);
            match found {
                None => found = Some((index, source)),
                Some((_, earlier)) if earlier.is_some() && earlier == source => {}
                Some(_) => {
                    return Err(SqlError::new(
                        SqlState::AMBIGUOUS_COLUMN,
                        format!("ORDER BY \"{name}\" is ambiguous"),
                    )
                    .at(position));
                }
            }
        }
        found.map(|(index, _)| index).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{name}\" does not exist"),
            )
            .at(position)
        })
    }

    fn source_column(&self, index: usize) -> Option<usize> {
        match &self.items[index] {
            ProjectedItem::Column(column) => Some(*column),
            ProjectedItem::Expr(_) => None,
        }
    }

    fn output_of(&self, expr: &Expr) -> Option<usize> {
        let column = match &expr.kind {
            ExprKind::Column { qualifier, name } => self
                .scope
                .column(qualifier.as_deref(), name, expr.position)
                .ok(),
            ExprKind::Slot { index, .. } => Some(*index),
            _ => None,
        };
        if let Some(column) = column {
            return (0..self.items.len()).find(|&index| self.source_column(index) == Some(column));
        }
        let shape = shape_of(expr);
        self.items.iter().position(|item| match item {
            ProjectedItem::Expr(projected) => shape_of(projected) == shape,
            ProjectedItem::Column(_) => false,
        })
    }

    fn project_owned(&self, mut row: Vec<Value>) -> SqlResult<Vec<Value>> {
        if !self.each_column_once {
            return self.project(&row);
        }
        Ok(self
            .items
            .iter()
            .map(|item| match item {
                ProjectedItem::Column(index) => row
                    .get_mut(*index)
                    .map_or(Value::Null, |value| std::mem::replace(value, Value::Null)),
                ProjectedItem::Expr(_) => Value::Null,
            })
            .collect())
    }

    fn project(&self, row: &[Value]) -> SqlResult<Vec<Value>> {
        self.project_reading(row, self.correlation)
    }

    fn project_reading(
        &self,
        row: &[Value],
        correlation: Option<&Correlation<'_>>,
    ) -> SqlResult<Vec<Value>> {
        let evaluator = Evaluator {
            scope: self.scope,
            row,
            correlation,
        };
        let mut bytes = crate::memory::RowBytes::default();
        let mut output = Vec::with_capacity(self.items.len());
        for item in &self.items {
            let value = match item {
                ProjectedItem::Column(index) => {
                    let value = row.get(*index).unwrap_or(&Value::Null);
                    bytes.add(value)?;
                    value.clone()
                }
                ProjectedItem::Expr(expr) => {
                    let value = evaluator.eval(expr, None)?;
                    bytes.add(&value)?;
                    value
                }
            };
            output.push(value);
        }
        Ok(output)
    }
}

fn filter_matches(scope: Scope<'_>, filter: Option<&Expr>, row: &[Value]) -> SqlResult<bool> {
    let Some(filter) = filter else {
        return Ok(true);
    };
    let evaluator = Evaluator {
        scope,
        row,
        correlation: None,
    };
    Ok(evaluator.boolean(filter, "WHERE")? == Some(true))
}

fn is_constant(expr: &Expr) -> bool {
    check_columns(expr, Scope::empty()).is_ok()
}

fn key_equality<'e>(expr: &'e Expr, scope: Scope<'_>, index: usize) -> Option<&'e Expr> {
    match &expr.kind {
        ExprKind::And(operands) => operands
            .iter()
            .find_map(|operand| key_equality(operand, scope, index)),
        ExprKind::Binary(BinaryOperator::Equal, left, right) => {
            let names_column = |expr: &Expr| {
                matches!(&expr.kind, ExprKind::Column { qualifier, name }
                    if scope.column(qualifier.as_deref(), name, 0).ok() == Some(index))
            };
            if names_column(left) && is_constant(right) {
                Some(right)
            } else if names_column(right) && is_constant(left) {
                Some(left)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn point_key(table: &TableDefinition, scope: Scope<'_>, filter: &Expr) -> Option<Vec<u8>> {
    if table.primary_key.is_empty() {
        return None;
    }
    let constants = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    let mut key = rows_prefix(table.id);
    for &index in &table.primary_key {
        let column = &table.columns[index];
        if !crate::plan::key_lookup_matches_comparison(column.sql_type) {
            return None;
        }
        let found = key_equality(filter, scope, index)?;
        let original = constants.eval(found, Some(column.sql_type)).ok()?;
        let converted = convert(original.clone(), column.sql_type, Conversion::Assignment).ok()?;
        if converted.is_null() || compare_values(&converted, &original) != Ordering::Equal {
            return None;
        }
        encode_column_key(&mut key, &converted, column.sql_type);
    }
    Some(key)
}

type RowVisitor<'v> = dyn FnMut(&[u8], Vec<Value>) -> SqlResult<bool> + 'v;
pub(crate) fn for_each_row_with(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    pairs: &[(usize, Value)],
    visit: &mut RowVisitor<'_>,
) -> SqlResult<()> {
    let equalities: Vec<Expr> = pairs
        .iter()
        .filter_map(|(index, value)| {
            let column = table.columns.get(*index)?;
            Some(Expr {
                kind: ExprKind::Binary(
                    BinaryOperator::Equal,
                    Box::new(Expr {
                        kind: ExprKind::Column {
                            qualifier: None,
                            name: column.name.clone(),
                        },
                        position: 0,
                    }),
                    Box::new(Expr {
                        kind: ExprKind::Constant {
                            sql_type: value.sql_type(),
                            value: value.clone(),
                        },
                        position: 0,
                    }),
                ),
                position: 0,
            })
        })
        .collect();
    let filter = Expr {
        kind: ExprKind::And(equalities),
        position: 0,
    };
    let scope = Scope::One(Source {
        table,
        label: &table.name,
        offset: 0,
    });
    let access = planned_access(reader, table, scope, Some(&filter), None)?;
    for_each_matching_row(reader, table, scope, Some(&filter), &access, visit)
}

pub(crate) fn delete_stored_row(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    row_key: &[u8],
    row: &[Value],
) -> SqlResult<()> {
    if !table.indexes.is_empty() {
        indexes::delete_entries(writer, table, row, row_key)?;
    }
    writer.delete(row_key)?;
    crate::online_rebuild::mirror_erase(writer, table, row, row_key)
}

pub(crate) fn replace_stored_row(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    old_key: &[u8],
    old_row: &[Value],
    new_row: &[Value],
) -> SqlResult<()> {
    let new_key = if table.primary_key.is_empty() {
        old_key.to_vec()
    } else {
        row_key(table, new_row)
    };
    if !table.indexes.is_empty() {
        indexes::delete_entries(writer, table, old_row, old_key)?;
    }
    if new_key != old_key {
        writer.delete(old_key)?;
        if writer.get(&new_key)?.is_some() {
            return Err(duplicate_key(table, new_row));
        }
    }
    if new_key != old_key {
        crate::online_rebuild::mirror_erase(writer, table, old_row, old_key)?;
    }
    usage_counters::rows_updated(table.id, 1);
    if table.indexes.is_empty() {
        let encoded = crate::column_encryption::encode_table_row(writer, table, new_row)?;
        writer.put(&new_key, &encoded)?;
        crate::online_rebuild::mirror_write(writer, table, new_row, &new_key)
    } else {
        put_row_checked(writer, table, new_row, &new_key)
    }
}

pub(crate) fn assign_to(value: Value, column: &Column) -> SqlResult<Value> {
    assign(value, column)
}

pub(crate) fn default_of(table: &TableDefinition, index: usize) -> SqlResult<Value> {
    default_value(table, index)
}

pub(crate) fn check_not_null_of(table: &TableDefinition, row: &[Value]) -> SqlResult<()> {
    check_not_null(table, row)
}

fn for_each_matching_row(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    access: &Access,
    visit: &mut RowVisitor<'_>,
) -> SqlResult<()> {
    if let Path::Point(key) = &access.path {
        let mut found = None;
        reader.get_with(key, &mut |bytes| {
            found = Some(decode_row(bytes, &table.columns)?);
            Ok(())
        })?;
        usage_counters::index_scanned(
            table.id,
            usage_counters::PRIMARY_KEY,
            u64::from(found.is_some()),
        );
        if let Some(row) = found {
            let filter_is_the_key = table.primary_key.len() == 1
                && filter.is_some_and(|filter| {
                    matches!(filter.kind, ExprKind::Binary(BinaryOperator::Equal, ..))
                });
            if filter_is_the_key || filter_matches(scope, filter, &row)? {
                visit(key, row)?;
            }
        }
        return Ok(());
    }
    if let Path::Ranges {
        key,
        ranges,
        backward,
    } = &access.path
    {
        return plan::read_ranges(reader, table, *key, ranges, *backward, &mut |key, row| {
            crate::cancel::check()?;
            if filter_matches(scope, filter, &row)? {
                visit(key, row)
            } else {
                Ok(true)
            }
        });
    }
    if let Path::Inverted { index, query } = &access.path {
        let answered =
            crate::inverted_index::read(reader, table, *index, query, &mut |key, row| {
                crate::cancel::check()?;
                if filter_matches(scope, filter, &row)? {
                    visit(key, row)
                } else {
                    Ok(true)
                }
            })?;
        if answered {
            return Ok(());
        }
    }
    let prefix = rows_prefix(table.id);
    let mut read = 0u64;
    let scanned = reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, bytes| {
            crate::cancel::check()?;
            read += 1;
            let row = decode_row(bytes, &table.columns)?;
            if filter_matches(scope, filter, &row)? {
                return visit(key, row);
            }
            Ok(true)
        },
    );
    usage_counters::table_scanned(table.id, read);
    scanned
}

fn planned_access(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    order: Option<&OrderRequest>,
) -> SqlResult<Access> {
    if let Some(key) = filter.and_then(|filter| point_key(table, scope, filter)) {
        return Ok(Access::point(key));
    }
    match (filter, order) {
        (None, None) => Ok(Access::scan()),
        _ => searched_access(reader, table, scope, filter, order),
    }
}

fn searched_access(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    order: Option<&OrderRequest>,
) -> SqlResult<Access> {
    let access = plan::plan(table, scope, filter, order);
    crate::operator_classes::refined(reader, table, scope, filter, access)
}

fn matching_rows(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let access = planned_access(reader, table, scope, filter, None)?;
    let mut memory = WorkMemory::new();
    let mut rows = Vec::new();
    for_each_matching_row(reader, table, scope, filter, &access, &mut |key, row| {
        memory.charge(WorkMemory::row_bytes(&row) + key.len())?;
        rows.push((key.to_vec(), row));
        Ok(true)
    })?;
    Ok(rows)
}

pub(crate) fn row_count(expr: Option<&Expr>, clause: &str) -> SqlResult<Option<u64>> {
    let Some(expr) = expr else {
        return Ok(None);
    };
    let constants = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    reject_aggregates(expr, clause)?;
    check_columns(expr, Scope::empty()).map_err(|_| {
        SqlError::syntax(
            format!("argument of {clause} must not contain variables"),
            expr.position,
        )
    })?;
    let value = convert(
        constants.eval(expr, Some(SqlType::BigInt))?,
        SqlType::BigInt,
        Conversion::Assignment,
    )
    .map_err(|error| error.at_if_unplaced(expr.position))?;
    match value {
        Value::Null => Ok(None),
        Value::BigInt(count) if count < 0 => Err(if clause == "LIMIT" {
            SqlError::new(
                SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
                "LIMIT must not be negative",
            )
        } else {
            SqlError::new(
                SqlState::INVALID_ROW_COUNT_IN_RESULT_OFFSET_CLAUSE,
                "OFFSET must not be negative",
            )
        }),
        Value::BigInt(count) => Ok(Some(count as u64)),
        _ => Ok(None),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RowLimit {
    pub(crate) count: Option<u64>,
    pub(crate) percent: Option<f64>,
    pub(crate) with_ties: bool,
}

impl RowLimit {
    pub(crate) fn is_limited(self) -> bool {
        self.count.is_some() || self.percent.is_some()
    }

    pub(crate) fn rows_to_take(self, total: usize) -> usize {
        match (self.percent, self.count) {
            (Some(percent), _) => percent_of(total, percent),
            (None, Some(count)) => usize::try_from(count).unwrap_or(usize::MAX),
            (None, None) => usize::MAX,
        }
    }
}

fn percent_of(total: usize, percent: f64) -> usize {
    if percent.is_nan() || percent <= 0.0 {
        return 0;
    }
    let wanted = (total as f64 * percent.min(100.0) / 100.0).ceil();
    if wanted >= total as f64 {
        total
    } else {
        wanted as usize
    }
}

fn percent_value(expr: &Expr) -> SqlResult<Option<f64>> {
    let constants = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    reject_aggregates(expr, "FETCH")?;
    let value = constants.eval(expr, None)?;
    Ok(crate::oracle_functions::decimal_of(&value)?.map(|percent| percent.to_f64()))
}

fn fetch_percent(expr: &Expr) -> SqlResult<f64> {
    Ok(percent_value(expr)?.unwrap_or(0.0))
}

fn top_percent(expr: &Expr) -> SqlResult<f64> {
    let Some(percent) = percent_value(expr)? else {
        return Err(SqlError::new(
            SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
            "TOP clause contains an invalid value.",
        )
        .with_sqlserver_code(1006)
        .at(expr.position));
    };
    if (0.0..=100.0).contains(&percent) {
        return Ok(percent);
    }
    Err(SqlError::new(
        SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
        "Percent values must be between 0 and 100.",
    )
    .with_sqlserver_code(1031)
    .at(expr.position))
}

pub(crate) fn row_limit(expr: Option<&Expr>) -> SqlResult<RowLimit> {
    let unlimited = RowLimit {
        count: None,
        percent: None,
        with_ties: false,
    };
    let Some(expr) = expr else {
        return Ok(unlimited);
    };
    if let ExprKind::OracleFunction { name, arguments } = &expr.kind
        && let [count] = arguments.as_slice()
    {
        match *name {
            "oracle_fetch_with_ties" => {
                return Ok(RowLimit {
                    count: row_count(Some(count), "LIMIT")?,
                    with_ties: true,
                    ..unlimited
                });
            }
            "postgresql_fetch_with_ties" => {
                let Some(count) = row_count(Some(count), "LIMIT")? else {
                    return Err(SqlError::new(
                        SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE,
                        "row count cannot be null in FETCH FIRST ... WITH TIES clause",
                    )
                    .at(count.position));
                };
                return Ok(RowLimit {
                    count: Some(count),
                    with_ties: true,
                    ..unlimited
                });
            }
            "oracle_fetch_percent" | "oracle_fetch_percent_with_ties" => {
                return Ok(RowLimit {
                    count: None,
                    percent: Some(fetch_percent(count)?),
                    with_ties: *name == "oracle_fetch_percent_with_ties",
                });
            }
            "sqlserver_top_percent" | "sqlserver_top_percent_with_ties" => {
                return Ok(RowLimit {
                    count: None,
                    percent: Some(top_percent(count)?),
                    with_ties: *name == "sqlserver_top_percent_with_ties",
                });
            }
            _ => {}
        }
    }
    Ok(RowLimit {
        count: row_count(Some(expr), "LIMIT")?,
        ..unlimited
    })
}

pub(crate) fn rows_within_limit<K>(
    rows: impl Iterator<Item = (K, Vec<Value>)>,
    skip: usize,
    take: usize,
    ties: TieCheck<'_, K>,
) -> Vec<Vec<Value>> {
    let mut output = Vec::new();
    let mut last: Option<K> = None;
    for (keys, row) in rows.skip(skip) {
        if output.len() < take {
            output.push(row);
            if ties.is_some() {
                last = Some(keys);
            }
            continue;
        }
        let tied = match (ties, &last) {
            (Some(tied), Some(last)) => tied(last, &keys),
            _ => false,
        };
        if !tied {
            break;
        }
        output.push(row);
    }
    output
}

enum SortKey<'a> {
    Output(usize),
    Expr(&'a Expr),
}

fn sort_keys<'e>(
    order_by: &[OrderItem],
    expressions: &[&'e Expr],
    projection: &Projection<'_>,
    scope: Scope<'_>,
    distinct: bool,
) -> SqlResult<Vec<SortKey<'e>>> {
    let mut keys = Vec::with_capacity(order_by.len());
    for (item, &expr) in order_by.iter().zip(expressions) {
        let key = match &item.expr.kind {
            ExprKind::Literal(crate::ast::Literal::Integer(position)) => {
                let index = usize::try_from(*position)
                    .ok()
                    .filter(|&index| index >= 1 && index <= projection.columns.len())
                    .ok_or_else(|| {
                        SqlError::new(
                            SqlState::INVALID_COLUMN_REFERENCE,
                            format!("ORDER BY position {position} is not in select list"),
                        )
                        .at(item.expr.position)
                    })?;
                SortKey::Output(index - 1)
            }
            ExprKind::Column {
                qualifier: None,
                name,
            } if projection.columns.iter().any(|column| &column.name == name) => {
                SortKey::Output(projection.output_named(name, item.expr.position)?)
            }
            _ => {
                check_columns(expr, scope)?;
                if distinct {
                    let index = projection.output_of(expr).ok_or_else(|| {
                        SqlError::new(
                            SqlState::INVALID_COLUMN_REFERENCE,
                            "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                        )
                        .at(item.expr.position)
                    })?;
                    SortKey::Output(index)
                } else {
                    SortKey::Expr(expr)
                }
            }
        };
        keys.push(key);
    }
    Ok(keys)
}

fn distinct_on_keys<'e>(
    select: &'e Select,
    sort_keys: &[SortKey<'_>],
    projection: &Projection<'_>,
    scope: Scope<'_>,
    grouped: Option<&'e [Option<Expr>]>,
) -> SqlResult<Vec<SortKey<'e>>> {
    let keys = select
        .distinct_on
        .iter()
        .enumerate()
        .map(|(index, expr)| {
            let rewritten = grouped.map(|rewritten| rewritten.get(index).and_then(Option::as_ref));
            distinct_on_key(expr, projection, scope, rewritten)
        })
        .collect::<SqlResult<Vec<_>>>()?;
    let leading = sort_keys.len().min(keys.len());
    let matches_order = sort_keys[..leading].iter().all(|ordered| {
        keys.iter()
            .any(|key| same_sort_key(key, ordered, projection, scope))
    });
    if !matches_order {
        return Err(SqlError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            "SELECT DISTINCT ON expressions must match initial ORDER BY expressions",
        )
        .at(select.distinct_on.first().map_or(0, |expr| expr.position)));
    }
    Ok(keys)
}

fn distinct_on_key<'e>(
    expr: &'e Expr,
    projection: &Projection<'_>,
    scope: Scope<'_>,
    grouped: Option<Option<&'e Expr>>,
) -> SqlResult<SortKey<'e>> {
    match &expr.kind {
        ExprKind::Literal(crate::ast::Literal::Integer(position))
            if i32::try_from(*position).is_err() =>
        {
            Err(non_integer_distinct_on_constant(expr.position))
        }
        ExprKind::Literal(
            crate::ast::Literal::String(_)
            | crate::ast::Literal::Decimal(_)
            | crate::ast::Literal::Boolean(_),
        ) => Err(non_integer_distinct_on_constant(expr.position)),
        ExprKind::Literal(crate::ast::Literal::Integer(position)) => usize::try_from(*position)
            .ok()
            .filter(|&index| index >= 1 && index <= projection.columns.len())
            .map(|index| SortKey::Output(index - 1))
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    format!("DISTINCT ON position {position} is not in select list"),
                )
                .at(expr.position)
            }),
        ExprKind::Column {
            qualifier: None,
            name,
        } if projection.columns.iter().any(|column| &column.name == name) => Ok(SortKey::Output(
            projection.output_named(name, expr.position)?,
        )),
        _ => match grouped {
            Some(rewritten) => {
                let key = rewritten.unwrap_or(expr);
                Ok(projection
                    .output_of(key)
                    .map_or(SortKey::Expr(key), SortKey::Output))
            }
            None => {
                check_columns(expr, scope)?;
                Ok(SortKey::Expr(expr))
            }
        },
    }
}

fn non_integer_distinct_on_constant(position: usize) -> SqlError {
    SqlError::syntax("non-integer constant in DISTINCT ON", position)
}

fn source_column(expr: &Expr, scope: Scope<'_>) -> Option<usize> {
    match &expr.kind {
        ExprKind::Column { qualifier, name } => {
            scope.column(qualifier.as_deref(), name, expr.position).ok()
        }
        _ => None,
    }
}

fn same_sort_key(
    left: &SortKey<'_>,
    right: &SortKey<'_>,
    projection: &Projection<'_>,
    scope: Scope<'_>,
) -> bool {
    let output = |key: &SortKey<'_>| match key {
        SortKey::Output(index) => Some(*index),
        SortKey::Expr(expr) => projection.output_of(expr),
    };
    match (output(left), output(right), left, right) {
        (Some(left), Some(right), _, _) => left == right,
        (None, None, SortKey::Expr(left), SortKey::Expr(right)) => {
            match (source_column(left, scope), source_column(right, scope)) {
                (Some(left), Some(right)) => left == right,
                _ => shape_of(left) == shape_of(right),
            }
        }
        _ => false,
    }
}

fn distinct_on_values(
    keys: &[SortKey<'_>],
    evaluator: &Evaluator<'_>,
    output: &[Value],
) -> SqlResult<Vec<Value>> {
    keys.iter()
        .map(|key| match key {
            SortKey::Output(index) => Ok(output.get(*index).cloned().unwrap_or(Value::Null)),
            SortKey::Expr(expr) => evaluator.eval(expr, None),
        })
        .collect()
}

pub(crate) fn returning_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    table: &TableReference,
    items: &Option<Vec<SelectItem>>,
) -> SqlResult<Option<Vec<OutputColumn>>> {
    if crate::updatable_views::is_view(reader, tables, table)? {
        return crate::updatable_views::returning_columns(reader, tables, table, items);
    }
    let definition = tables.require(reader, &table.name)?;
    let items = crate::system_columns::inserted_returning(reader, &definition, items, false)?;
    let sources = RowLayout::of(&definition, items.as_deref())
        .sources(&definition, label_of(&definition, table));
    Ok(returning(&items, Scope::Many(&sources))?.map(|projection| projection.columns))
}

pub(crate) fn select(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
    columns_only: bool,
) -> SqlResult<QueryResult> {
    if crate::subquery::needs_preparation(select) {
        return crate::subquery::run_select(reader, tables, select, columns_only);
    }
    select_or_explain(reader, tables, select, columns_only, None, None)
}

pub(crate) fn query(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    query: &crate::ast::Query,
    columns_only: bool,
) -> SqlResult<QueryResult> {
    crate::subquery::run_statement(reader, tables, query, columns_only)
}

pub(crate) fn select_prepared(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
    columns_only: bool,
    correlation: Option<&Correlation<'_>>,
) -> SqlResult<QueryResult> {
    select_or_explain(reader, tables, select, columns_only, None, correlation)
}

fn split_correlated(select: &Select) -> Option<(Select, Expr)> {
    let correlated = crate::subquery::mentions_correlated;
    let filter = select.filter.as_ref()?;
    if !correlated(filter) {
        return None;
    }
    let position = filter.position;
    let parts = match &filter.kind {
        ExprKind::And(parts) => parts.clone(),
        _ => vec![filter.clone()],
    };
    let (late, early): (Vec<Expr>, Vec<Expr>) = parts.into_iter().partition(correlated);
    let joined = |mut parts: Vec<Expr>| match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(Expr {
            kind: ExprKind::And(parts),
            position,
        }),
    };
    let mut early_select = select.clone();
    early_select.filter = joined(early);
    joined(late).map(|late| (early_select, late))
}

pub(crate) struct ExplainedSource {
    pub(crate) table: Arc<TableDefinition>,
    pub(crate) label: String,
    pub(crate) access: Access,
    pub(crate) join: Option<join::JoinMethod>,
}

#[derive(Default)]
pub(crate) struct ExplainedQuery {
    pub(crate) sources: Vec<ExplainedSource>,
    pub(crate) sorted: bool,
    pub(crate) limited: bool,
    pub(crate) filtered: bool,
    pub(crate) appended: bool,
    pub(crate) filter: Option<Expr>,
    pub(crate) join_conditions: Vec<Option<Expr>>,
    pub(crate) order_by: Vec<crate::ast::OrderItem>,
    pub(crate) row_limit: Option<u64>,
    pub(crate) row_offset: u64,
    pub(crate) subplans: Vec<crate::explain::Subplan>,
    pub(crate) grouping: Option<crate::explain::ExplainedGrouping>,
    pub(crate) set_operation: Option<Box<crate::explain::SetOperationPlan>>,
    pub(crate) derived_plans: Vec<(String, ExplainedQuery)>,
    pub(crate) cte_scans: Vec<(String, String)>,
    pub(crate) worktable_scans: Vec<(String, String)>,
    pub(crate) ctes: Vec<(String, ExplainedQuery)>,
    pub(crate) recursive_union: Option<Box<(ExplainedQuery, ExplainedQuery)>>,
    pub(crate) generated_scans: Vec<(String, String)>,
    pub(crate) value_rows: usize,
    pub(crate) modification: Option<Box<crate::explain::Modification>>,
}

impl ExplainedQuery {
    /// Whether the plan holds plans of its own: the rows a statement changes, a set operation,
    /// derived tables or WITH tables.
    pub(crate) fn has_nested(&self) -> bool {
        self.modification.is_some()
            || self.set_operation.is_some()
            || self.recursive_union.is_some()
            || !self.derived_plans.is_empty()
            || !self.ctes.is_empty()
    }
}

pub(crate) fn explain_select(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
) -> SqlResult<ExplainedQuery> {
    let mut out = ExplainedQuery::default();
    select_or_explain(reader, tables, select, false, Some(&mut out), None)?;
    Ok(out)
}

pub(crate) fn explain_with_subplans(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &crate::ast::Statement,
) -> SqlResult<ExplainedQuery> {
    match statement {
        crate::ast::Statement::Select(query)
            if crate::subquery::needs_preparation(query) && union_branches(query).is_none() =>
        {
            crate::explain::explain_subplans(reader, tables, query)
        }
        crate::ast::Statement::Update(update) if update.from.is_none() => {
            let assigned = update
                .assignments
                .iter()
                .filter_map(|(_, value)| match value {
                    crate::ast::InsertValue::Expr(expr) => Some(expr.clone()),
                    crate::ast::InsertValue::Default => None,
                });
            match write_with_subqueries(&update.table, assigned.collect(), update.filter.as_ref()) {
                Some(select) => crate::explain::explain_subplans(reader, tables, &select),
                None => explain(reader, tables, statement),
            }
        }
        crate::ast::Statement::Delete(delete) if delete.using.is_none() => {
            match write_with_subqueries(&delete.table, Vec::new(), delete.filter.as_ref()) {
                Some(select) => crate::explain::explain_subplans(reader, tables, &select),
                None => explain(reader, tables, statement),
            }
        }
        _ => explain(reader, tables, statement),
    }
}

fn write_with_subqueries(
    table: &crate::ast::TableReference,
    assigned: Vec<Expr>,
    filter: Option<&Expr>,
) -> Option<Select> {
    let mut items: Vec<SelectItem> = assigned
        .into_iter()
        .map(|expr| SelectItem::Expr { expr, alias: None })
        .collect();
    if items.is_empty() {
        items.push(SelectItem::Wildcard {
            qualifier: None,
            position: table.name.position,
        });
    }
    let select = crate::joined_dml::every_column_select(
        crate::ast::FromClause {
            first: table.clone(),
            joins: Vec::new(),
        },
        items,
        filter.cloned(),
    );
    crate::subquery::needs_preparation(&select).then_some(select)
}

pub(crate) fn union_branches(query: &Select) -> Option<Vec<&Select>> {
    let from = query.from.as_ref()?;
    if !from.joins.is_empty() {
        return None;
    }
    let derived = from.first.derived.as_ref()?;
    fn leaves<'q>(body: &'q crate::ast::SetExpr, out: &mut Vec<&'q Select>) -> Option<()> {
        match body {
            crate::ast::SetExpr::Select(select) => {
                out.push(select);
                Some(())
            }
            crate::ast::SetExpr::Operation(operation) if operation.all => {
                leaves(&operation.left, out)?;
                leaves(&operation.right, out)
            }
            _ => None,
        }
    }
    let mut out = Vec::new();
    leaves(&derived.query.body, &mut out)?;
    (out.len() > 1
        && !out
            .iter()
            .any(|leaf| crate::subquery::needs_preparation(leaf)))
    .then_some(out)
}

pub(crate) fn explain(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    statement: &crate::ast::Statement,
) -> SqlResult<ExplainedQuery> {
    let mut out = ExplainedQuery::default();
    let (reference, filter) = match statement {
        crate::ast::Statement::Select(query) if crate::subquery::needs_preparation(query) => {
            let Some(branches) = union_branches(query) else {
                return Err(SqlError::not_supported(
                    "EXPLAIN of a query with subqueries or derived tables",
                ));
            };
            for branch in branches {
                let mut explained = ExplainedQuery::default();
                select_or_explain(reader, tables, branch, false, Some(&mut explained), None)?;
                out.sources.extend(explained.sources);
            }
            out.filtered |= query.filter.is_some();
            out.appended = true;
            return Ok(out);
        }
        crate::ast::Statement::Select(query) => {
            select_or_explain(reader, tables, query, false, Some(&mut out), None)?;
            return Ok(out);
        }
        crate::ast::Statement::Update(update) if update.from.is_some() => {
            return Err(SqlError::not_supported("EXPLAIN of UPDATE ... FROM"));
        }
        crate::ast::Statement::Delete(delete) if delete.using.is_some() => {
            return Err(SqlError::not_supported(
                "EXPLAIN of DELETE that joins other tables",
            ));
        }
        crate::ast::Statement::Update(update) => (&update.table, update.filter.as_ref()),
        crate::ast::Statement::Delete(delete) => (&delete.table, delete.filter.as_ref()),
        _ => {
            return Err(SqlError::not_supported(
                "EXPLAIN of a statement other than SELECT, UPDATE or DELETE",
            ));
        }
    };
    let table = tables.require(reader, &reference.name)?;
    let scope = scope_of(&table, reference);
    if let Some(filter) = filter {
        reject_aggregates(filter, "WHERE")?;
        check_columns(filter, scope)?;
    }
    let access = searched_access(reader, &table, scope, filter, None)?;
    out.filtered = filter.is_some();
    out.filter = filter.cloned();
    out.sources.push(ExplainedSource {
        label: reference
            .alias
            .clone()
            .unwrap_or_else(|| table.name.clone()),
        table: Arc::clone(&table),
        access,
        join: None,
    });
    Ok(out)
}

fn select_or_explain(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
    columns_only: bool,
    explain: Option<&mut ExplainedQuery>,
    correlation: Option<&Correlation<'_>>,
) -> SqlResult<QueryResult> {
    let written = select;
    let split = correlation.and_then(|_| split_correlated(select));
    let (select, late) = match &split {
        Some((early, late)) => (early, Some(late)),
        None => (select, None),
    };
    if let Some(late) = late {
        reject_aggregates(late, "WHERE")?;
    }
    let first = match &select.from {
        Some(from) => Some(tables.require(reader, &from.first.name)?),
        None => None,
    };
    let mut definitions: Vec<Arc<TableDefinition>> = Vec::new();
    if let (Some(from), Some(first)) = (&select.from, &first)
        && !from.joins.is_empty()
    {
        definitions.push(Arc::clone(first));
        for join in &from.joins {
            definitions.push(tables.require(reader, &join.table.name)?);
        }
    }
    let joined = match &select.from {
        Some(from) if !from.joins.is_empty() => {
            Some(join::resolve(from, &definitions, select.filter.as_ref())?)
        }
        _ => None,
    };
    let scope = match (&select.from, &joined, &first) {
        (_, Some(joined), _) => Scope::Many(&joined.sources),
        (Some(from), None, Some(table)) => scope_of(table, &from.first),
        _ => Scope::empty(),
    };
    if let Some(filter) = &select.filter {
        reject_aggregates(filter, "WHERE")?;
        check_columns(filter, scope)?;
    }
    let grouping = if aggregate::is_aggregate_query(select) {
        Some(aggregate::analyze(select, scope)?)
    } else {
        None
    };
    let (items, post_scope) = match &grouping {
        Some(grouping) => (grouping.items.as_slice(), Scope::empty()),
        None => (select.items.as_slice(), scope),
    };
    let mut projection = Projection::new(items, post_scope)?;
    projection.correlation = correlation;
    if let Some(late) = late {
        check_columns(late, scope)?;
    }
    let order_expressions: Vec<&Expr> = select
        .order_by
        .iter()
        .enumerate()
        .map(|(index, item)| {
            grouping
                .as_ref()
                .and_then(|grouping| grouping.order[index].as_ref())
                .unwrap_or(&item.expr)
        })
        .collect();
    let sort_keys = sort_keys(
        &select.order_by,
        &order_expressions,
        &projection,
        post_scope,
        select.distinct,
    )?;
    let distinct_on = distinct_on_keys(
        select,
        &sort_keys,
        &projection,
        post_scope,
        grouping
            .as_ref()
            .map(|grouping| grouping.distinct_on.as_slice()),
    )?;
    if columns_only {
        return Ok(QueryResult::rows(
            "SELECT 0".to_owned(),
            projection.columns,
            Vec::new(),
        ));
    }
    let limit = row_limit(select.limit.as_ref())?;
    let offset = row_count(select.offset.as_ref(), "OFFSET")?.unwrap_or(0);
    if let Some(out) = explain {
        out.limited = limit.is_limited();
        out.filtered = select.filter.is_some();
        out.sorted = !sort_keys.is_empty();
        out.filter = select.filter.clone();
        out.order_by = select.order_by.clone();
        out.row_limit = limit.count;
        out.row_offset = offset;
        out.grouping = grouping
            .as_ref()
            .map(|_| crate::explain::ExplainedGrouping::of(select));
        if let Some(from) = &select.from
            && joined.is_some()
        {
            out.join_conditions = std::iter::once(None)
                .chain(from.joins.iter().map(|join| match &join.condition {
                    crate::ast::JoinCondition::On(condition) => Some(condition.clone()),
                    _ => None,
                }))
                .collect();
        }
        if let Some(joined) = &joined {
            let methods = joined.methods();
            for (position, source) in joined.sources.list.iter().enumerate() {
                let access = match (position, &select.filter) {
                    (0, Some(filter))
                        if point_key(source.table, Scope::One(*source), filter).is_some() =>
                    {
                        plan::plan(source.table, Scope::One(*source), Some(filter), None)
                    }
                    _ => Access::scan(),
                };
                out.sources.push(ExplainedSource {
                    table: Arc::clone(&definitions[position]),
                    label: source.label.to_owned(),
                    access,
                    join: position
                        .checked_sub(1)
                        .and_then(|step| methods.get(step).copied()),
                });
            }
        } else if let (Some(from), Some(table)) = (&select.from, &first) {
            let order = if grouping.is_none() && select.source_row_limit.is_none() {
                order_request(select, &sort_keys, &projection, scope, table)
            } else {
                None
            };
            let access =
                searched_access(reader, table, scope, select.filter.as_ref(), order.as_ref())?;
            out.sorted &= !(access.ordered && order.is_some());
            out.sources.push(ExplainedSource {
                table: Arc::clone(table),
                label: from
                    .first
                    .alias
                    .clone()
                    .unwrap_or_else(|| table.name.clone()),
                access,
                join: None,
            });
        }
        return Ok(QueryResult::command("EXPLAIN"));
    }
    let window = Window {
        skip: usize::try_from(offset).unwrap_or(usize::MAX),
        limit,
        distinct: select.distinct,
    };
    let meter = crate::step_times::claim();
    let mut memory = WorkMemory::new();
    let bound_filter = match (&joined, &select.filter) {
        (Some(_), Some(filter)) => Some(aggregate::bind(filter, scope)?),
        _ => None,
    };
    let mut ordered = false;
    let mut ordered_prefix: Vec<usize> = Vec::new();
    let rows = match (&joined, first.as_deref()) {
        (Some(joined), _) => {
            let first = joined.sources.list[0];
            let first_key = select
                .filter
                .as_ref()
                .filter(|_| !joined.preserves_right())
                .and_then(|filter| point_key(first.table, Scope::One(first), filter));
            RowSource::Joined(JoinedRows::new(
                reader,
                joined,
                first_key,
                joined.needed_columns(select, late),
                joined.filters_by_level(bound_filter.as_ref()),
                correlation,
                &mut tables.row_counts,
                &mut memory,
            )?)
        }
        (None, Some(table)) => {
            let order = if grouping.is_none() && select.source_row_limit.is_none() {
                order_request(select, &sort_keys, &projection, scope, table)
            } else {
                None
            };
            let access =
                planned_access(reader, table, scope, select.filter.as_ref(), order.as_ref())?;
            ordered = access.ordered && order.is_some();
            if !ordered && access.ordered_prefix > 0 {
                ordered_prefix = order
                    .as_ref()
                    .and_then(|order| order.columns.get(..access.ordered_prefix))
                    .filter(|leading| {
                        leading
                            .iter()
                            .all(|(column, _)| *column < table.columns.len())
                    })
                    .map(|leading| leading.iter().map(|(column, _)| *column).collect())
                    .unwrap_or_default();
            }
            RowSource::Table(table, access)
        }
        (None, None) => RowSource::Nothing,
    };
    let mut source = SourceRows {
        reader,
        rows,
        scope,
        filter: if joined.is_some() {
            None
        } else {
            select.filter.as_ref()
        },
        late,
        correlation,
        meter: meter.as_ref(),
    };
    if let Some(count) = select.source_row_limit {
        let wanted = usize::try_from(count).unwrap_or(usize::MAX);
        let kept = first_rows(|visit| source.for_each(visit), wanted, &mut memory)?;
        source = SourceRows {
            reader,
            rows: RowSource::Rows(kept),
            scope,
            filter: None,
            late: None,
            correlation,
            meter: None,
        };
    }
    if let Some(grouping) = &grouping {
        let groups = grouping.run(
            scope,
            &mut |visit| source.for_each_borrowed(visit),
            &mut memory,
            correlation,
        )?;
        source = SourceRows {
            reader,
            rows: RowSource::Rows(groups),
            scope: post_scope,
            filter: None,
            late: None,
            correlation,
            meter: None,
        };
    }
    if let Some(count) = limit.count.filter(|_| {
        !ordered_prefix.is_empty()
            && !limit.with_ties
            && limit.percent.is_none()
            && grouping.is_none()
            && distinct_on.is_empty()
            && !select.distinct
    }) {
        let wanted = window
            .skip
            .saturating_add(usize::try_from(count).unwrap_or(usize::MAX));
        let kept = rows_through_last_group(
            |visit| source.for_each(visit),
            &ordered_prefix,
            wanted,
            &mut memory,
        )?;
        source = SourceRows {
            reader,
            rows: RowSource::Rows(kept),
            scope,
            filter: None,
            late: None,
            correlation,
            meter: None,
        };
    }
    let output = if sort_keys.is_empty() || (ordered && !limit.with_ties) {
        unsorted_rows(&mut source, &projection, window, &distinct_on, &mut memory)?
    } else {
        sorted_rows(
            &mut source,
            &select.order_by,
            &projection,
            SortedKeys {
                sort: &sort_keys,
                distinct_on: &distinct_on,
            },
            window,
            &mut memory,
        )?
    };
    if let Some(meter) = &meter {
        meter.finish(output.len(), window.skip);
    }
    let checks_types = output.is_empty() || grouping.is_some();
    if checks_types && !correlation.is_some_and(Correlation::runs_for_outer_rows) {
        crate::type_check::check_select(written, scope)?;
    }
    let tag = format!("SELECT {}", output.len());
    Ok(QueryResult::rows(tag, projection.columns, output))
}

fn order_request(
    select: &Select,
    sort_keys: &[SortKey<'_>],
    projection: &Projection<'_>,
    scope: Scope<'_>,
    table: &TableDefinition,
) -> Option<OrderRequest> {
    if sort_keys.is_empty() {
        return None;
    }
    let mut columns = Vec::with_capacity(sort_keys.len());
    let mut nulls_at_other_end = Vec::new();
    for (item, key) in select.order_by.iter().zip(sort_keys) {
        let column = match key {
            SortKey::Output(index) => match projection.items.get(*index)? {
                ProjectedItem::Column(column) => *column,
                ProjectedItem::Expr(expr) => {
                    crate::index_projection::column_for(table, scope, expr)?
                }
            },
            SortKey::Expr(expr) => match &expr.kind {
                ExprKind::Column { qualifier, name } => scope
                    .column(qualifier.as_deref(), name, expr.position)
                    .ok()?,
                _ => crate::index_projection::column_for(table, scope, expr)?,
            },
        };
        let nulls_first = item.nulls_first.unwrap_or(item.descending);
        if nulls_first != item.descending
            && !table.never_null(column)
            && !plan::rejects_null(select.filter.as_ref(), scope, column)
        {
            nulls_at_other_end.push(column);
        }
        columns.push((column, item.descending));
    }
    Some(OrderRequest {
        columns,
        limited: select.limit.is_some(),
        nulls_at_other_end,
    })
}

/// The rows read in the order of their `columns`, through the run of equal `columns` values
/// that holds the `wanted`-th row: every row that can be among the first `wanted` once the
/// rest of the `ORDER BY` sorts them (#157).
fn rows_through_last_group(
    for_each: impl FnOnce(&mut dyn FnMut(Vec<Value>) -> SqlResult<bool>) -> SqlResult<()>,
    columns: &[usize],
    wanted: usize,
    memory: &mut WorkMemory,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut kept: Vec<Vec<Value>> = Vec::new();
    let mut last_group: Option<Vec<u8>> = None;
    for_each(&mut |row| {
        let mut group = Vec::new();
        for &column in columns {
            if let Some(value) = row.get(column) {
                crate::types::equality_key(&mut group, value);
            }
            group.push(0xFF);
        }
        if kept.len() >= wanted && last_group.as_ref() != Some(&group) {
            return Ok(false);
        }
        memory.charge_row(&row)?;
        last_group = Some(group);
        kept.push(row);
        Ok(true)
    })?;
    Ok(kept)
}

pub(crate) fn first_rows(
    for_each: impl FnOnce(&mut dyn FnMut(Vec<Value>) -> SqlResult<bool>) -> SqlResult<()>,
    wanted: usize,
    memory: &mut WorkMemory,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut kept = Vec::new();
    if wanted > 0 {
        for_each(&mut |row| {
            memory.charge_row(&row)?;
            kept.push(row);
            Ok(kept.len() < wanted)
        })?;
    }
    Ok(kept)
}

#[derive(Clone, Copy)]
struct Window {
    skip: usize,
    limit: RowLimit,
    distinct: bool,
}

fn distinct_top_n_wanted(window: Window, distinct_on: &[SortKey<'_>]) -> Option<usize> {
    if distinct_on.is_empty() || window.limit.percent.is_some() || window.limit.with_ties {
        return None;
    }
    let count = usize::try_from(window.limit.count?).ok()?;
    count.checked_add(window.skip)
}

fn top_n_wanted(window: Window, distinct_on: &[SortKey<'_>]) -> Option<usize> {
    if window.limit.percent.is_some() || !distinct_on.is_empty() {
        return None;
    }
    let count = usize::try_from(window.limit.count?).ok()?;
    count.checked_add(window.skip)
}

impl Window {
    fn streamed_take(self) -> usize {
        if self.limit.percent.is_some() {
            usize::MAX
        } else {
            self.limit.rows_to_take(0)
        }
    }
}

enum RowSource<'a> {
    Nothing,
    Table(&'a TableDefinition, Access),
    Joined(JoinedRows<'a>),
    Rows(Vec<Vec<Value>>),
}

struct SourceRows<'a> {
    reader: &'a dyn KeyValueRead,
    rows: RowSource<'a>,
    scope: Scope<'a>,
    filter: Option<&'a Expr>,
    late: Option<&'a Expr>,
    correlation: Option<&'a Correlation<'a>>,
    meter: Option<&'a crate::step_times::SelectMeter>,
}

impl SourceRows<'_> {
    fn has_rows_to_read(&self) -> bool {
        !matches!(self.rows, RowSource::Nothing)
    }

    fn for_each(&mut self, visit: &mut dyn FnMut(Vec<Value>) -> SqlResult<bool>) -> SqlResult<()> {
        if let Some(meter) = self.meter.take() {
            let read = self.for_each(&mut |row| {
                meter.source_row();
                visit(row)
            });
            meter.source_read();
            return read;
        }
        let Some(late) = self.late else {
            return self.for_each_early(visit);
        };
        let (scope, correlation) = (self.scope, self.correlation);
        self.for_each_early(&mut |row| {
            let evaluator = Evaluator {
                scope,
                row: &row,
                correlation,
            };
            if evaluator.boolean(late, "WHERE")? == Some(true) {
                visit(row)
            } else {
                Ok(true)
            }
        })
    }

    fn for_each_early(
        &mut self,
        visit: &mut dyn FnMut(Vec<Value>) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        let (reader, scope, filter) = (self.reader, self.scope, self.filter);
        match &mut self.rows {
            RowSource::Table(table, access) => {
                for_each_matching_row(reader, table, scope, filter, access, &mut |_, row| {
                    visit(row)
                })
            }
            RowSource::Joined(joined) => joined.for_each(&mut |row| {
                if filter_matches(scope, filter, row)? {
                    visit(row.to_vec())
                } else {
                    Ok(true)
                }
            }),
            RowSource::Rows(rows) => {
                for row in std::mem::take(rows) {
                    if !visit(row)? {
                        break;
                    }
                }
                Ok(())
            }
            RowSource::Nothing => {
                if filter_matches(scope, filter, &[])? {
                    visit(Vec::new())?;
                }
                Ok(())
            }
        }
    }
}

fn late_matches(
    scope: Scope<'_>,
    correlation: Option<&Correlation<'_>>,
    late: Option<&Expr>,
    row: &[Value],
) -> SqlResult<bool> {
    let Some(late) = late else {
        return Ok(true);
    };
    let evaluator = Evaluator {
        scope,
        row,
        correlation,
    };
    Ok(evaluator.boolean(late, "WHERE")? == Some(true))
}

impl SourceRows<'_> {
    fn yields_borrowed_rows(&self) -> bool {
        matches!(self.rows, RowSource::Joined(_))
    }

    fn for_each_row(
        &mut self,
        visit: &mut dyn FnMut(Cow<'_, [Value]>) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        if self.yields_borrowed_rows() {
            self.for_each_borrowed(&mut |row| visit(Cow::Borrowed(row)))
        } else {
            self.for_each(&mut |row| visit(Cow::Owned(row)))
        }
    }

    fn for_each_borrowed(
        &mut self,
        visit: &mut dyn FnMut(&[Value]) -> SqlResult<bool>,
    ) -> SqlResult<()> {
        if let Some(meter) = self.meter.take() {
            let read = self.for_each_borrowed(&mut |row: &[Value]| {
                meter.source_row();
                visit(row)
            });
            meter.source_read();
            return read;
        }
        if self.late.is_some() && !self.yields_borrowed_rows() {
            return self.for_each(&mut |row| visit(&row));
        }
        let (reader, scope, filter) = (self.reader, self.scope, self.filter);
        let (late, correlation) = (self.late, self.correlation);
        let program = filter.and_then(|filter| crate::compiled_filter::compile(scope, filter));
        let passes = |row: &[Value]| -> SqlResult<bool> {
            match program.as_ref().and_then(|program| program.passes(row)) {
                Some(decided) => Ok(decided),
                None => filter_matches(scope, filter, row),
            }
        };
        match &mut self.rows {
            RowSource::Joined(joined) => joined.for_each(&mut |row| {
                if passes(row)? && late_matches(scope, correlation, late, row)? {
                    visit(row)
                } else {
                    Ok(true)
                }
            }),
            RowSource::Table(table, access) if access.path == Path::Scan => {
                let prefix = rows_prefix(table.id);
                let mut row = Vec::with_capacity(table.columns.len());
                let mut read = 0u64;
                let scanned = reader.scan(
                    &prefix,
                    &prefix_end(&prefix),
                    ScanDirection::Forward,
                    &mut |_, bytes| {
                        read += 1;
                        row.clear();
                        decode_row_into(bytes, &table.columns, None, &mut row)?;
                        if passes(&row)? { visit(&row) } else { Ok(true) }
                    },
                );
                usage_counters::table_scanned(table.id, read);
                scanned
            }
            _ => self.for_each(&mut |row| visit(&row)),
        }
    }
}

fn first_time_seen(
    seen: &mut HashSet<Vec<u8>>,
    row: &[Value],
    memory: &mut WorkMemory,
) -> SqlResult<bool> {
    let mut key = Vec::new();
    for value in row {
        equality_key(&mut key, value);
    }
    if seen.contains(&key) {
        return Ok(false);
    }
    memory.charge(key.len() + 32)?;
    seen.insert(key);
    Ok(true)
}

fn unsorted_rows(
    source: &mut SourceRows<'_>,
    projection: &Projection<'_>,
    window: Window,
    distinct_on: &[SortKey<'_>],
    memory: &mut WorkMemory,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut output = Vec::new();
    let take = window.streamed_take();
    if take == 0 && source.has_rows_to_read() {
        return Ok(output);
    }
    let mut claim = match &source.rows {
        RowSource::Table(table, _)
            if distinct_on.is_empty() && !window.distinct && window.limit.percent.is_none() =>
        {
            crate::row_stream::claim(&table.name)
        }
        _ => None,
    };
    let mut sent = 0usize;
    let scope = source.scope;
    let correlation = source.correlation;
    let mut skipped = 0;
    let mut seen = window.distinct.then(HashSet::new);
    let mut seen_on = HashSet::new();
    source.for_each_row(&mut |row| {
        let projected = if distinct_on.is_empty() {
            match row {
                Cow::Owned(row) => projection.project_owned(row)?,
                Cow::Borrowed(row) => projection.project(row)?,
            }
        } else {
            let projected = projection.project(&row)?;
            let evaluator = Evaluator {
                scope,
                row: &row,
                correlation,
            };
            let key = distinct_on_values(distinct_on, &evaluator, &projected)?;
            if !first_time_seen(&mut seen_on, &key, memory)? {
                return Ok(true);
            }
            projected
        };
        if let Some(seen) = &mut seen
            && !first_time_seen(seen, &projected, memory)?
        {
            return Ok(true);
        }
        if skipped < window.skip {
            skipped += 1;
            return Ok(true);
        }
        if let Some(claim) = &mut claim {
            sent += 1;
            return Ok(claim.send(&projected)? && sent < take);
        }
        if output.len() < take {
            memory.charge_row(&projected)?;
            output.push(projected);
        }
        Ok(output.len() < take)
    })?;
    if window.limit.percent.is_some() {
        output.truncate(window.limit.rows_to_take(skipped + output.len()));
    }
    Ok(output)
}

#[derive(Clone, Copy)]
struct SortedKeys<'k, 'e> {
    sort: &'k [SortKey<'e>],
    distinct_on: &'k [SortKey<'e>],
}

fn first_of_each_distinct_on(
    rows: Vec<(Vec<Value>, Vec<Value>)>,
    sort_key_count: usize,
    memory: &mut WorkMemory,
) -> SqlResult<Vec<(Vec<Value>, Vec<Value>)>> {
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for (mut keys, output) in rows {
        let distinct_on = keys.split_off(sort_key_count.min(keys.len()));
        if first_time_seen(&mut seen, &distinct_on, memory)? {
            kept.push((keys, output));
        }
    }
    Ok(kept)
}

fn sorted_rows(
    source: &mut SourceRows<'_>,
    order_by: &[OrderItem],
    projection: &Projection<'_>,
    keys_of: SortedKeys<'_, '_>,
    window: Window,
    memory: &mut WorkMemory,
) -> SqlResult<Vec<Vec<Value>>> {
    let sort_keys = keys_of.sort;
    let scope = source.scope;
    let correlation = source.correlation;
    let mut rows = Vec::new();
    let mut seen = window.distinct.then(HashSet::new);
    let mut top = top_n_wanted(window, keys_of.distinct_on).map(|wanted| {
        if window.limit.with_ties {
            crate::top_n::TopRows::with_ties(order_by, wanted)
        } else {
            crate::top_n::TopRows::new(order_by, wanted)
        }
    });
    let mut distinct_top = distinct_top_n_wanted(window, keys_of.distinct_on)
        .map(|wanted| crate::top_n::DistinctTopRows::new(order_by, wanted, sort_keys.len()));
    let mut sortable = crate::top_n::SortabilityCheck::new(order_by.len());
    source.for_each_row(&mut |row| {
        let output = projection.project(&row)?;
        if let Some(seen) = &mut seen
            && !first_time_seen(seen, &output, memory)?
        {
            return Ok(true);
        }
        let evaluator = Evaluator {
            scope,
            row: &row,
            correlation,
        };
        let mut keys = Vec::with_capacity(sort_keys.len());
        let mut bytes = crate::memory::RowBytes::default();
        for value in &output {
            bytes.add(value)?;
        }
        for key in sort_keys {
            let value = match key {
                SortKey::Output(index) => output[*index].clone(),
                SortKey::Expr(expr) => evaluator.eval(expr, None)?,
            };
            bytes.add(&value)?;
            keys.push(value);
        }
        for value in distinct_on_values(keys_of.distinct_on, &evaluator, &output)? {
            bytes.add(&value)?;
            keys.push(value);
        }
        if let Some(top) = &mut top {
            sortable.check(order_by, &keys);
            top.offer(keys, output, memory)?;
            return Ok(true);
        }
        if let Some(top) = &mut distinct_top {
            sortable.check(order_by, &keys);
            top.offer(keys, output, memory)?;
            return Ok(true);
        }
        memory.charge_row(&output)?;
        memory.charge_row(&keys)?;
        rows.push((keys, output));
        Ok(true)
    })?;
    if let Some(top) = top {
        sortable.finish()?;
        let kept = top.into_sorted();
        let take = window.limit.rows_to_take(kept.len());
        let tied = |left: &Vec<Value>, right: &Vec<Value>| {
            compare_sort_keys(order_by, left, right) == Ordering::Equal
        };
        let ties: TieCheck<'_, Vec<Value>> = if window.limit.with_ties {
            Some(&tied)
        } else {
            None
        };
        return Ok(rows_within_limit(kept.into_iter(), window.skip, take, ties));
    }
    if let Some(top) = distinct_top {
        sortable.finish()?;
        let kept = top.into_sorted();
        let take = window.limit.rows_to_take(kept.len());
        return Ok(rows_within_limit(kept.into_iter(), window.skip, take, None));
    }
    check_sortable(order_by, &rows)?;
    rows.sort_by(|(left, _), (right, _)| compare_sort_keys(order_by, left, right));
    if !keys_of.distinct_on.is_empty() {
        rows = first_of_each_distinct_on(rows, sort_keys.len(), memory)?;
    }
    let take = window.limit.rows_to_take(rows.len());
    let tied = |left: &Vec<Value>, right: &Vec<Value>| {
        compare_sort_keys(order_by, left, right) == Ordering::Equal
    };
    let ties: TieCheck<'_, Vec<Value>> = if window.limit.with_ties {
        Some(&tied)
    } else {
        None
    };
    Ok(rows_within_limit(rows.into_iter(), window.skip, take, ties))
}

pub(crate) fn order_rows(rows: &mut Vec<Vec<Value>>, order_by: &[OrderItem], keys: &[usize]) {
    let mut keyed: Vec<(Vec<Value>, Vec<Value>)> = std::mem::take(rows)
        .into_iter()
        .map(|row| {
            let picked = keys
                .iter()
                .map(|&index| row.get(index).cloned().unwrap_or(Value::Null))
                .collect();
            (picked, row)
        })
        .collect();
    keyed.sort_by(|(left, _), (right, _)| compare_sort_keys(order_by, left, right));
    *rows = keyed.into_iter().map(|(_, row)| row).collect();
}

pub(crate) fn compare_sort_keys(
    order_by: &[OrderItem],
    left: &[Value],
    right: &[Value],
) -> Ordering {
    for (index, item) in order_by.iter().enumerate() {
        let nulls_first = item.nulls_first.unwrap_or(item.descending);
        let ordering = match (&left[index], &right[index]) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => {
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Value::Null) => {
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (a, b) => {
                let ordering = compare_values(a, b);
                if item.descending {
                    ordering.reverse()
                } else {
                    ordering
                }
            }
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn check_sortable(order_by: &[OrderItem], rows: &[(Vec<Value>, Vec<Value>)]) -> SqlResult<()> {
    for (index, item) in order_by.iter().enumerate() {
        let mut seen: Option<&Value> = None;
        for (keys, _) in rows {
            let value = &keys[index];
            if value.is_null() {
                continue;
            }
            if let Some(previous) = seen {
                compare_truth(previous, value, "<")
                    .map_err(|error| error.at(item.expr.position))?;
            } else {
                seen = Some(value);
            }
        }
    }
    Ok(())
}

pub(crate) fn update(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
) -> SqlResult<QueryResult> {
    update_reading(writer, tables, update, RowsRead::AsStored)
}

/// [`update`] that looks for its rows and runs its subqueries on the rows `rows_read` tells.
pub(crate) fn update_reading(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    update_with_row_movement(writer, tables, update, None, rows_read)
}

pub(crate) fn update_with_row_movement(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    moved: Option<&mut Vec<crate::partition_dml::MovedRow>>,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let check_appended = crate::row_security::has_new_row_check(update.returning.as_deref());
    let result = update_rows(writer, tables, update, moved, rows_read)?;
    crate::row_security::checked_new_rows(result, &update.table.name.text, check_appended)
}

pub(crate) fn updated_columns(
    table: &TableDefinition,
    assignments: &[(Name, InsertValue)],
) -> SqlResult<Vec<usize>> {
    let names: Vec<Name> = assignments.iter().map(|(name, _)| name.clone()).collect();
    target_columns(table, &names).map_err(|error| {
        if error.state() == SqlState::DUPLICATE_COLUMN {
            SqlError::syntax(
                format!(
                    "multiple assignments to same column \"{}\"",
                    error
                        .message()
                        .trim_start_matches("column \"")
                        .split('"')
                        .next()
                        .unwrap_or("")
                ),
                error.position().unwrap_or(0),
            )
        } else {
            error
        }
    })
}

/// The default of `table`'s column `index` as the expression `DEFAULT` stands for, `NULL`
/// without one.
pub(crate) fn written_default(
    table: &TableDefinition,
    index: usize,
    position: usize,
) -> SqlResult<Expr> {
    let null = || Expr {
        kind: ExprKind::Literal(crate::ast::Literal::Null),
        position,
    };
    let Some(column) = table.columns.get(index) else {
        return Ok(null());
    };
    let dialect = table.default_dialect(index);
    if dialect != constraints::current_dialect() {
        let value = default_value(table, index)?;
        return Ok(Expr {
            kind: ExprKind::Constant {
                sql_type: value.sql_type(),
                value,
            },
            position,
        });
    }
    let domain_default = with_domain_default(table, index, column);
    let column = domain_default.as_ref().unwrap_or(column);
    Ok(default_expression(column, dialect)?.unwrap_or_else(null))
}

pub(crate) fn update_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    update: &Update,
    moved: Option<&mut Vec<crate::partition_dml::MovedRow>>,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    if rows_read == RowsRead::AsStored && returning_mentions_subquery(&update.returning) {
        let mut remembering = RememberingWrite::new(writer);
        return update_rows(
            &mut remembering,
            tables,
            update,
            moved,
            RowsRead::BeforeStatement,
        );
    }
    let row_limit = crate::dml_row_limit::take();
    if row_limit.is_some()
        && (update.from.is_some()
            || crate::updatable_views::is_view(writer, tables, &update.table)?
            || crate::partition_dml::has_members(
                writer,
                tables,
                &update.table.name.text,
                update.table.only,
            )?)
    {
        return Err(SqlError::not_supported(
            "TOP in an UPDATE with FROM, of a view or of a partitioned or inherited table",
        ));
    }
    if let Some(joined) = &update.from {
        return crate::joined_dml::update(writer, tables, update, joined, moved, rows_read);
    }
    if crate::updatable_views::is_view(writer, tables, &update.table)? {
        crate::partition_selection::refuse_on_unpartitioned(&update.table)?;
        if let Some(result) =
            crate::triggers::update_instead_of_view(writer, tables, update, rows_read)?
        {
            return Ok(result);
        }
        if update.conflict_resolution.resolves_row_by_row() {
            return Err(SqlError::not_supported(
                "UPDATE OR FAIL, OR IGNORE or OR REPLACE of a view without an INSTEAD OF trigger",
            ));
        }
        return crate::updatable_views::update(writer, tables, update, rows_read);
    }
    let written = update;
    let (prepared, subqueries) = if update_mentions_subquery(update) {
        let image = BeforeStatement::of(&*writer);
        let (prepared, subqueries) = with_subqueries_run(
            image.reader(rows_read),
            tables,
            update,
            &update.table,
            update.returning.as_deref(),
            update_exprs,
        )?;
        (Some(prepared), Some(subqueries))
    } else {
        (None, None)
    };
    let update = prepared.as_ref().unwrap_or(update);
    let table = tables.require_target(writer, &update.table.name, "update")?;
    let members = crate::partition_dml::members_of(
        writer,
        tables,
        &table,
        &update.table,
        update.filter.as_ref(),
    )?;
    if let Some(members) = members {
        if table.auto_increment_column().is_some() {
            let targets = updated_columns(&table, &update.assignments)?;
            check_updated_to_default(&table, &targets, &update.assignments)?;
        }
        let update = match &subqueries {
            Some(subqueries) if subqueries.is_correlated() => written,
            _ => update,
        };
        return crate::partition_dml::update(
            writer, tables, update, &table, &members, moved, rows_read,
        );
    }
    crate::partition_selection::refuse_on_unpartitioned(&update.table)?;
    if crate::sequences::mentions_nextval(&table) {
        crate::sequences::load_all(writer)?;
    }
    let checks = PreparedChecks::of(&table)?.with_partitions(writer, tables, &table)?;
    let may_move = moved.is_some();
    let resolution = match update.conflict_resolution {
        ConflictResolution::Abort if constraints::current_dialect() == Dialect::Sqlite => {
            let targets = updated_columns(&table, &update.assignments)?;
            let clause = crate::sqlite_conflicts::ConflictClauses::of_table(&*writer, &table)?
                .and_then(|clauses| clauses.for_update(&table, &targets));
            crate::sqlite_conflicts::fails_by(clause);
            clause.unwrap_or(ConflictResolution::Abort)
        }
        written => written,
    };
    let mut stopped = None;
    let rule = assignment_rule(constraints::current_dialect());
    let referenced = constraints::is_referenced(&table);
    let keep_old = !table.indexes.is_empty() || referenced || !table.foreign_keys.is_empty();
    let scope = scope_of(&table, &update.table);
    let layout = RowLayout::of(&table, update.returning.as_deref());
    let returning_sources = layout.sources(&table, label_of(&table, &update.table));
    let returning = returning(&update.returning, Scope::Many(&returning_sources))?;
    let targets = updated_columns(&table, &update.assignments)?;
    for (_, value) in &update.assignments {
        if let InsertValue::Expr(expr) = value {
            reject_aggregates(expr, "UPDATE")?;
            check_columns(expr, scope)?;
        }
    }
    check_updated_to_default(&table, &targets, &update.assignments)?;
    let mut firing =
        Firing::for_table(&mut *writer, tables, &table, TriggerEvent::Update, &targets)?;
    let keep_old = keep_old || firing.is_some() || layout.has_versions();
    if let Some(filter) = &update.filter {
        reject_aggregates(filter, "WHERE")?;
        check_columns(filter, scope)?;
    }
    let (early, late) = split_row_filter(&table, update.filter.as_ref());
    let reads_address = row_versions::mentions_address(
        &table,
        late.iter().chain(
            update
                .assignments
                .iter()
                .filter_map(|(_, value)| match value {
                    InsertValue::Expr(expr) => Some(expr),
                    InsertValue::Default => None,
                }),
        ),
    );
    let mut changes: Vec<(Vec<u8>, Vec<u8>, Vec<Value>)> = Vec::new();
    let mut old_rows = Vec::new();
    {
        let image = BeforeStatement::of(&*writer);
        let reader = image.reader(rows_read);
        let mut matched = rows_to_change(reader, &table, scope, early.as_ref(), late.as_ref())?;
        if rows_read == RowsRead::BeforeStatement {
            matched.retain(|(key, _)| !image.has_changed(key));
        }
        let correlation = repeated(subqueries.as_ref()).map(|found| found.correlation(reader));
        let mut taken = 0u64;
        let most = match row_limit {
            Some(crate::dml_row_limit::DmlRowLimit::Rows(rows)) => Some(rows),
            Some(percent) => {
                let passing = match &late {
                    None => matched.len(),
                    Some(late) => {
                        let mut passing = 0;
                        for (key, row) in &matched {
                            let shown = row_versions::with_address(&table, key, row, reads_address);
                            let evaluator = Evaluator {
                                scope,
                                row: &shown,
                                correlation: correlation.as_ref(),
                            };
                            if evaluator.boolean(late, "WHERE")? == Some(true) {
                                passing += 1;
                            }
                        }
                        passing
                    }
                };
                Some(percent.of(passing))
            }
            None => None,
        };
        for (old_key, old_row) in matched {
            let shown = row_versions::with_address(&table, &old_key, &old_row, reads_address);
            let evaluator = Evaluator {
                scope,
                row: &shown,
                correlation: correlation.as_ref(),
            };
            if let Some(late) = &late
                && evaluator.boolean(late, "WHERE")? != Some(true)
            {
                continue;
            }
            if most.is_some_and(|most| taken >= most) {
                break;
            }
            taken += 1;
            let mut new_row = old_row.clone();
            let mut assigned_row = AssignedRow::default();
            for ((_, value), &index) in update.assignments.iter().zip(&targets) {
                new_row[index] = match assigned_field(value) {
                    Some(field) => {
                        let found = assigned_row
                            .value(&field, |subquery| evaluator.eval(subquery, None))?;
                        rule(found, &table.columns[index])?
                    }
                    None => assigned_value(&evaluator, value, &table, index, rule)?,
                };
            }
            crate::on_update_timestamps::stamp(&table, &old_row, &mut new_row, &targets)?;
            checks.generate(&*writer, &table, &mut new_row)?;
            match settle_row_constraints(
                &*writer,
                &table,
                &checks,
                &mut new_row,
                resolution,
                may_move,
            ) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) if stops_keeping_changes(resolution, &error) => {
                    stopped = Some(error);
                    break;
                }
                Err(error) => return Err(error),
            }
            let new_key = if table.primary_key.is_empty() {
                old_key.clone()
            } else {
                row_key(&table, &new_row)
            };
            drop(shown);
            if keep_old {
                old_rows.push(old_row);
            }
            changes.push((old_key, new_key, new_row));
        }
    }
    if changes.is_empty() {
        crate::type_check::check_condition(update.filter.as_ref(), scope)?;
        crate::type_check::check_assignments(&update.assignments, &targets, &table, scope)?;
    }
    if let Some(firing) = firing.as_mut()
        && firing.has_before()
    {
        let mut kept_changes = Vec::with_capacity(changes.len());
        let mut kept_old = Vec::with_capacity(old_rows.len());
        for ((old_key, _, mut new_row), old_row) in changes.into_iter().zip(old_rows) {
            if firing.before_row(writer, tables, Some(old_row.as_slice()), Some(&mut new_row))?
                == RowOutcome::Skip
            {
                continue;
            }
            checks.generate(&*writer, &table, &mut new_row)?;
            match settle_row_constraints(
                &*writer,
                &table,
                &checks,
                &mut new_row,
                resolution,
                may_move,
            ) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) if stops_keeping_changes(resolution, &error) => {
                    stopped = Some(error);
                    break;
                }
                Err(error) => return Err(error),
            }
            let new_key = if table.primary_key.is_empty() {
                old_key.clone()
            } else {
                row_key(&table, &new_row)
            };
            kept_changes.push((old_key, new_key, new_row));
            kept_old.push(old_row);
        }
        changes = kept_changes;
        old_rows = kept_old;
    }
    let mut result_rows = Vec::new();
    if let Some(projection) = &returning {
        let image = BeforeStatement::of(&*writer);
        let correlation =
            repeated(subqueries.as_ref()).map(|found| found.correlation(image.reader(rows_read)));
        for (at, (_, new_key, new_row)) in changes.iter().enumerate() {
            let shown = layout.row(
                new_row,
                || crate::system_columns::row_address(&table, new_key),
                old_rows.get(at).map(Vec::as_slice),
                Some(new_row),
            );
            result_rows.push(projection.project_reading(&shown, correlation.as_ref())?);
        }
    }
    let columns = returning.map(|projection| projection.columns);
    let moved_count = match moved {
        Some(moved) => crate::partition_dml::move_out(
            writer,
            tables,
            &table,
            &checks,
            &mut changes,
            &mut old_rows,
            moved,
        )?,
        None => 0,
    };
    let written = if resolution.resolves_row_by_row() {
        let resolved = write_updated_rows_resolving_conflicts(
            writer, tables, &table, &changes, &old_rows, resolution,
        )?;
        if resolved.stopped.is_some() {
            stopped = resolved.stopped;
        }
        Some(resolved.written)
    } else {
        write_updated_rows(writer, tables, &table, &changes, &old_rows, &mut |_| Ok(()))?;
        None
    };
    let was_written = |position: usize| {
        written
            .as_ref()
            .is_none_or(|written| written.get(position) == Some(&true))
    };
    if let Some(mut firing) = firing {
        for (position, ((_, _, new_row), old_row)) in changes.iter().zip(&old_rows).enumerate() {
            if !was_written(position) {
                continue;
            }
            firing.after_row(
                writer,
                tables,
                Some(old_row.as_slice()),
                Some(new_row.as_slice()),
            )?;
        }
        firing.finish();
    }
    if let Some(error) = stopped {
        return Err(error);
    }
    let updated = written.as_ref().map_or(changes.len(), |written| {
        written.iter().filter(|written| **written).count()
    });
    let tag = format!("UPDATE {}", updated + moved_count);
    Ok(match columns {
        Some(columns) => {
            let result_rows = match &written {
                Some(_) => result_rows
                    .into_iter()
                    .enumerate()
                    .filter(|(position, _)| was_written(*position))
                    .map(|(_, row)| row)
                    .collect(),
                None => result_rows,
            };
            QueryResult::rows(tag, columns, result_rows)
        }
        None => QueryResult::command(tag),
    })
}

fn stops_keeping_changes(resolution: ConflictResolution, error: &SqlError) -> bool {
    resolution == ConflictResolution::Fail && conflict_resolution_applies(error)
}

pub(crate) type RowUpdate = (Vec<u8>, Vec<u8>, Vec<Value>);
pub(crate) type ReturnedRows = (Vec<OutputColumn>, Vec<Vec<Value>>);

struct Upsert<'u> {
    updates: &'u [(usize, InsertValue)],
    filter: Option<&'u Expr>,
    inserted: &'u [Value],
    existing_key: &'u [u8],
    subqueries: Option<&'u crate::subquery::RowSubqueries>,
    rows_read: RowsRead,
}

pub(crate) fn write_updated_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    changes: &[RowUpdate],
    old_rows: &[Vec<Value>],
    on_written: &mut dyn FnMut(&[Value]) -> SqlResult<()>,
) -> SqlResult<()> {
    for (position, (old_key, new_key, _)) in changes.iter().enumerate() {
        if !table.indexes.is_empty()
            && let Some(old_row) = old_rows.get(position)
        {
            indexes::delete_entries(writer, table, old_row, old_key)?;
        }
        if old_key != new_key {
            writer.delete(old_key)?;
            if let Some(old_row) = old_rows.get(position) {
                crate::online_rebuild::mirror_erase(writer, table, old_row, old_key)?;
            }
        }
    }
    for (old_key, new_key, new_row) in changes {
        if old_key != new_key && writer.get(new_key)?.is_some() {
            return Err(duplicate_key(table, new_row));
        }
        if table.indexes.is_empty() {
            let encoded = crate::column_encryption::encode_table_row(writer, table, new_row)?;
            writer.put(new_key, &encoded)?;
            crate::online_rebuild::mirror_write(writer, table, new_row, new_key)?;
        } else {
            put_row_checked(writer, table, new_row, new_key)?;
        }
        on_written(new_row)?;
    }
    usage_counters::rows_updated(table.id, changes.len() as u64);
    if constraints::is_referenced(table) {
        let propagated: Vec<RowChange> = changes
            .iter()
            .zip(old_rows)
            .map(|((_, _, new_row), old_row)| RowChange {
                table: Arc::clone(table),
                old: old_row.clone(),
                new: Some(new_row.clone()),
            })
            .collect();
        constraints::propagate(writer, tables, propagated)?;
    }
    if !table.foreign_keys.is_empty() {
        for ((_, _, new_row), old_row) in changes.iter().zip(old_rows) {
            constraints::check_parents(writer, tables, table, new_row, Some(old_row))?;
        }
    }
    Ok(())
}

pub(crate) fn delete_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    rows: Vec<(Vec<u8>, Vec<Value>)>,
    on_deleted: &mut dyn FnMut(&[Value]) -> SqlResult<()>,
) -> SqlResult<usize> {
    for (key, row) in &rows {
        if !table.indexes.is_empty() {
            indexes::delete_entries(writer, table, row, key)?;
        }
        writer.delete_whole_row(key)?;
        crate::sqlite_values::note_deleted(writer, table, row)?;
        crate::online_rebuild::mirror_erase(writer, table, row, key)?;
        on_deleted(row)?;
    }
    let count = rows.len();
    usage_counters::rows_deleted(table.id, count as u64);
    if constraints::is_referenced(table) {
        let changes: Vec<RowChange> = rows
            .into_iter()
            .map(|(_, row)| RowChange {
                table: Arc::clone(table),
                old: row,
                new: None,
            })
            .collect();
        constraints::propagate(writer, tables, changes)?;
    }
    Ok(count)
}

pub(crate) fn every_row(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
) -> SqlResult<Vec<(Vec<u8>, Vec<Value>)>> {
    let reference = TableReference::named(
        Name {
            text: table.name.clone(),
            position: 0,
        },
        None,
    );
    matching_rows(reader, table, scope_of(table, &reference), None)
}

/// Deletes every row of `table` and its index entries, leaving alone the tables whose foreign
/// keys refer to it.
pub(crate) fn erase_every_row(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
) -> SqlResult<()> {
    let prefix = rows_prefix(table.id);
    let end = prefix_end(&prefix);
    loop {
        crate::cancel::check()?;
        let mut rows: Vec<(Vec<u8>, Vec<Value>)> = Vec::new();
        writer.scan(&prefix, &end, ScanDirection::Forward, &mut |key, bytes| {
            rows.push((key.to_vec(), decode_row(bytes, &table.columns)?));
            Ok(rows.len() < DELETE_BATCH)
        })?;
        if rows.is_empty() {
            return Ok(());
        }
        for (key, row) in &rows {
            if !table.indexes.is_empty() {
                indexes::delete_entries(writer, table, row, key)?;
            }
            writer.delete_whole_row(key)?;
            crate::online_rebuild::mirror_erase(writer, table, row, key)?;
        }
        usage_counters::rows_deleted(table.id, rows.len() as u64);
    }
}

pub(crate) fn delete(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
) -> SqlResult<QueryResult> {
    delete_reading(writer, tables, delete, RowsRead::AsStored)
}

/// [`delete`] that looks for its rows and runs its subqueries on the rows `rows_read` tells.
pub(crate) fn delete_reading(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    let row_limit = crate::dml_row_limit::take();
    if let Some(joined) = &delete.using {
        if row_limit.is_some() {
            return Err(SqlError::not_supported("TOP in a DELETE with FROM"));
        }
        return crate::joined_dml::delete(writer, tables, delete, joined, rows_read);
    }
    delete_matching(writer, tables, delete, true, row_limit, rows_read)
}

pub(crate) fn delete_matching(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    delete: &Delete,
    fires_triggers: bool,
    row_limit: Option<crate::dml_row_limit::DmlRowLimit>,
    rows_read: RowsRead,
) -> SqlResult<QueryResult> {
    if rows_read == RowsRead::AsStored && returning_mentions_subquery(&delete.returning) {
        let mut remembering = RememberingWrite::new(writer);
        return delete_matching(
            &mut remembering,
            tables,
            delete,
            fires_triggers,
            row_limit,
            RowsRead::BeforeStatement,
        );
    }
    if row_limit.is_some() && crate::updatable_views::is_view(writer, tables, &delete.table)? {
        return Err(SqlError::not_supported("TOP in a DELETE of a view"));
    }
    if crate::updatable_views::is_view(writer, tables, &delete.table)? {
        crate::partition_selection::refuse_on_unpartitioned(&delete.table)?;
        if fires_triggers
            && let Some(result) =
                crate::triggers::delete_instead_of_view(writer, tables, delete, rows_read)?
        {
            return Ok(result);
        }
        return crate::updatable_views::delete(writer, tables, delete, rows_read);
    }
    let written = delete;
    let (prepared, subqueries) = if delete_mentions_subquery(delete) {
        let image = BeforeStatement::of(&*writer);
        let (prepared, subqueries) = with_subqueries_run(
            image.reader(rows_read),
            tables,
            delete,
            &delete.table,
            delete.returning.as_deref(),
            delete_exprs,
        )?;
        (Some(prepared), Some(subqueries))
    } else {
        (None, None)
    };
    let delete = prepared.as_ref().unwrap_or(delete);
    let table = tables.require_target(writer, &delete.table.name, "delete from")?;
    let members = crate::partition_dml::members_of(
        writer,
        tables,
        &table,
        &delete.table,
        delete.filter.as_ref(),
    )?;
    if let Some(members) = members {
        if row_limit.is_some() {
            return Err(SqlError::not_supported(
                "TOP in a DELETE of a partitioned or inherited table",
            ));
        }
        let delete = match &subqueries {
            Some(subqueries) if subqueries.is_correlated() => written,
            _ => delete,
        };
        return crate::partition_dml::delete(
            writer,
            tables,
            delete,
            &table,
            &members,
            fires_triggers,
            rows_read,
        );
    }
    crate::partition_selection::refuse_on_unpartitioned(&delete.table)?;
    let scope = scope_of(&table, &delete.table);
    if let Some(filter) = &delete.filter {
        reject_aggregates(filter, "WHERE")?;
        check_columns(filter, scope)?;
    }
    let layout = RowLayout::of(&table, delete.returning.as_deref());
    let returning_sources = layout.sources(&table, label_of(&table, &delete.table));
    let returning = returning(&delete.returning, Scope::Many(&returning_sources))?;
    let (early, late) = split_row_filter(&table, delete.filter.as_ref());
    let reads_address = row_versions::mentions_address(&table, &late);
    let mut matched = {
        let image = BeforeStatement::of(&*writer);
        let reader = image.reader(rows_read);
        let mut matched = rows_to_change(reader, &table, scope, early.as_ref(), late.as_ref())?;
        if rows_read == RowsRead::BeforeStatement {
            matched.retain(|(key, _)| !image.has_changed(key));
        }
        if let Some(late) = &late {
            let correlation = repeated(subqueries.as_ref()).map(|found| found.correlation(reader));
            let mut kept = Vec::with_capacity(matched.len());
            for (key, row) in matched {
                let shown = row_versions::with_address(&table, &key, &row, reads_address);
                let evaluator = Evaluator {
                    scope,
                    row: &shown,
                    correlation: correlation.as_ref(),
                };
                let passes = evaluator.boolean(late, "WHERE")? == Some(true);
                drop(shown);
                if passes {
                    kept.push((key, row));
                }
            }
            matched = kept;
        }
        if let Some(limit) = row_limit {
            matched.truncate(limit.of_usize(matched.len()));
        }
        matched
    };
    if matched.is_empty() {
        crate::type_check::check_condition(delete.filter.as_ref(), scope)?;
    }
    let mut firing = if fires_triggers {
        Firing::for_table(&mut *writer, tables, &table, TriggerEvent::Delete, &[])?
    } else {
        None
    };
    if let Some(firing) = firing.as_mut()
        && firing.has_before()
    {
        let mut kept = Vec::with_capacity(matched.len());
        for (key, row) in matched {
            if firing.before_row(writer, tables, Some(row.as_slice()), None)? == RowOutcome::Skip {
                continue;
            }
            kept.push((key, row));
        }
        matched = kept;
    }
    let mut result_rows = Vec::new();
    if let Some(projection) = &returning {
        let image = BeforeStatement::of(&*writer);
        let correlation =
            repeated(subqueries.as_ref()).map(|found| found.correlation(image.reader(rows_read)));
        for (key, row) in &matched {
            let shown = layout.row(
                row,
                || crate::system_columns::row_address(&table, key),
                Some(row),
                None,
            );
            result_rows.push(projection.project_reading(&shown, correlation.as_ref())?);
        }
    }
    let columns = returning.map(|projection| projection.columns);
    let deleted: Vec<Vec<Value>> = match &firing {
        Some(_) => matched.iter().map(|(_, row)| row.clone()).collect(),
        None => Vec::new(),
    };
    let count = delete_rows(writer, tables, &table, matched, &mut |_| Ok(()))?;
    if let Some(mut firing) = firing {
        for row in &deleted {
            firing.after_row(writer, tables, Some(row.as_slice()), None)?;
        }
        firing.finish();
    }
    let tag = format!("DELETE {count}");
    Ok(match columns {
        Some(columns) => QueryResult::rows(tag, columns, result_rows),
        None => QueryResult::command(tag),
    })
}
