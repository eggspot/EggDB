use crate::ast::{
    ColumnDefinition, ConstraintSpec, CreateIndex, CreateTable, CreateTableLike, Name, OnCommit,
    SequenceOptions, TableLike,
};
use crate::dialect::Dialect;
use crate::encoding::{CommentKind, IdentityGeneration, TableDefinition, table_key};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, Relation, TableCache};
use crate::name_resolution::Binding;
use crate::partitions::PartitionBound;
use crate::session::QueryResult;
use crate::store::{KeyValueRead, KeyValueWrite};
use std::sync::Arc;

const MYSQL_PARTITION_MARKER: &str = "#P#";
const MAX_PARTITION_DEPTH: usize = 32;

pub(crate) fn run(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    binding: &Binding<'_>,
    dialect: Dialect,
    like: &mut CreateTableLike,
) -> SqlResult<QueryResult> {
    binding.names(&*writer, tables, std::slice::from_mut(&mut like.source))?;
    let source = source_table(&*writer, tables, binding, &like.source)?;
    let partitioning = crate::partitions::stored(&*writer, &source.name)?;
    let partitioned = partitioning.key.is_some();
    if partitioned && like.temporary {
        return Err(SqlError::new(
            SqlState::MYSQL_GENERAL,
            "Cannot create temporary table with partitions",
        )
        .with_vendor_code(1562)
        .at(like.name.position));
    }
    let mut shell = shell_table(&*writer, &source, like.name.clone())?;
    shell.temporary = like.temporary.then_some(OnCommit::PreserveRows);
    shell.if_not_exists = like.if_not_exists;
    binding.create_table(&*writer, tables, &mut shell)?;
    let existed = crate::sequences::relation_exists(&*writer, &shell.name.text)?;
    let created = execute::create_table(writer, tables, &shell, dialect)?;
    if existed {
        return Ok(created);
    }
    let target = tables.require(&*writer, &shell.name)?;
    let copy = copied_definition(&source, &target);
    writer.put(&table_key(&copy.name), &copy.encode())?;
    if partitioned {
        let mut parent = partitioning;
        parent.parent = None;
        parent.index_links = Vec::new();
        crate::partitions::save(writer, &copy.name, &parent)?;
        copy_partitions(
            writer,
            tables,
            dialect,
            &source.name,
            &copy.name,
            like.name.position,
            0,
        )?;
    }
    Ok(created)
}

/// What PostgreSQL's `LIKE` in a column list copies from.
enum LikeSource {
    Table(Arc<TableDefinition>),
    Columns(Vec<ColumnDefinition>),
}

/// Runs a PostgreSQL `CREATE TABLE` whose column list has `LIKE` clauses.
pub(crate) fn create_with_likes(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateTable,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let mut plain = create.clone();
    let likes = std::mem::take(&mut plain.likes);
    if crate::sequences::relation_exists(&*writer, &create.name.text)? {
        return execute::create_table(writer, tables, &plain, dialect);
    }
    let mut copied: Vec<(&TableLike, Arc<TableDefinition>)> = Vec::new();
    let mut inserted = 0;
    for like in &likes {
        let columns = match like_source(&*writer, tables, &like.source)? {
            LikeSource::Columns(columns) => columns,
            LikeSource::Table(source) => {
                let columns = like_columns(&*writer, &source, like)?;
                plain
                    .constraints
                    .extend(like_checks(&*writer, &source, like)?);
                if like.included.indexes && !source.primary_key.is_empty() {
                    take_primary_key(&mut plain, &source, like.source.position)?;
                }
                copied.push((like, source));
                columns
            }
        };
        let at = (like.at + inserted).min(plain.columns.len());
        inserted += columns.len();
        plain.columns.splice(at..at, columns);
    }
    let created = execute::create_table(writer, tables, &plain, dialect)?;
    for (like, source) in copied {
        copy_parts(writer, tables, like, &source, &plain.name, dialect)?;
    }
    Ok(created)
}

fn like_source(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    name: &Name,
) -> SqlResult<LikeSource> {
    let named = |text: &str| Name {
        text: text.to_owned(),
        position: name.position,
    };
    match tables.relation(reader, &name.text)? {
        Some(Relation::Table(table)) => return Ok(LikeSource::Table(table)),
        Some(Relation::View(view)) => {
            return Ok(LikeSource::Columns(
                view.columns
                    .iter()
                    .map(|column| {
                        let sql_type = column.sql_type.unwrap_or(crate::types::SqlType::Text);
                        ColumnDefinition::plain(named(&column.name), sql_type)
                    })
                    .collect(),
            ));
        }
        None => {}
    }
    let registry = crate::user_types::load(reader)?;
    if let Some(found) = registry.resolve_written(&name.text)
        && matches!(found.body, crate::user_types::TypeBody::Composite(_))
    {
        return Ok(LikeSource::Columns(
            found
                .attributes()
                .iter()
                .map(|attribute| {
                    ColumnDefinition::plain(named(&attribute.name), attribute.sql_type)
                })
                .collect(),
        ));
    }
    Err(SqlError::new(
        SqlState::UNDEFINED_TABLE,
        format!(
            "relation \"{}\" does not exist",
            crate::schemas::display(&name.text)
        ),
    )
    .at(name.position))
}

fn like_columns(
    reader: &dyn KeyValueRead,
    source: &TableDefinition,
    like: &TableLike,
) -> SqlResult<Vec<ColumnDefinition>> {
    let included = like.included;
    let comments = if included.comments {
        crate::comments::column_comments(reader, &source.name)?
    } else {
        Vec::new()
    };
    let mut columns = Vec::with_capacity(source.columns.len());
    for (index, stored) in source.columns.iter().enumerate() {
        let mut column = crate::partition_ddl::copied_column(source, index, like.source.position)?;
        let identity = source.identity_of(index);
        if identity.is_some() || !included.defaults {
            column.default = None;
        }
        if !included.generated {
            column.generated = None;
        }
        column.on_update_current_timestamp &= included.defaults;
        if stored.auto_increment && (included.identity || included.defaults) {
            column.auto_increment = true;
            column.identity_seed = Some(source.identity_seed());
            column.generated_always = identity == Some(IdentityGeneration::Always);
        } else if included.identity
            && let Some(generation) = identity
            && let Some(options) = owned_sequence_options(reader, source, index, like)?
        {
            column.sequence_identity = Some(options);
            column.generated_always = generation == IdentityGeneration::Always;
            column.identity_on_null = generation == IdentityGeneration::ByDefaultOnNull;
        }
        column.comment = comments
            .iter()
            .find(|(name, _)| *name == stored.name)
            .map(|(_, text)| text.clone());
        columns.push(column);
    }
    Ok(columns)
}

/// The options of the sequence that numbers the identity column at `index`.
fn owned_sequence_options(
    reader: &dyn KeyValueRead,
    source: &TableDefinition,
    index: usize,
    like: &TableLike,
) -> SqlResult<Option<SequenceOptions>> {
    let column = &source.columns[index];
    Ok(crate::sequences::every_sequence(reader)?
        .into_iter()
        .map(|(_, sequence)| sequence)
        .find(|sequence| {
            sequence
                .owned_by
                .as_ref()
                .is_some_and(|(table, owner)| *table == source.name && *owner == column.name)
        })
        .map(|sequence| SequenceOptions {
            sql_type: Some((sequence.sql_type, like.source.position)),
            increment: Some(sequence.increment),
            min: Some(Some(sequence.min)),
            max: Some(Some(sequence.max)),
            start: Some(sequence.start),
            cache: Some(sequence.cache),
            cycle: Some(sequence.cycle),
            ..SequenceOptions::default()
        }))
}

fn like_checks(
    reader: &dyn KeyValueRead,
    source: &TableDefinition,
    like: &TableLike,
) -> SqlResult<Vec<ConstraintSpec>> {
    if !like.included.constraints {
        return Ok(Vec::new());
    }
    let kept_back = crate::inheritance::stored(reader, &source.name)?.checks_not_inherited;
    Ok(source
        .checks
        .iter()
        .map(|check| ConstraintSpec {
            no_inherit: kept_back.contains(&check.name),
            not_enforced: !source.is_enforced(&check.name),
            ..crate::inheritance::inherited_check(check, like.source.position)
        })
        .collect())
}

fn take_primary_key(
    plain: &mut CreateTable,
    source: &TableDefinition,
    position: usize,
) -> SqlResult<()> {
    if plain.primary_key.is_some() || plain.columns.iter().any(|column| column.primary_key) {
        return Err(crate::partition_ddl::second_primary_key(
            &plain.name,
            position,
        ));
    }
    let columns = source
        .primary_key
        .iter()
        .map(|&index| Name {
            text: source.columns[index].name.clone(),
            position,
        })
        .collect();
    plain.primary_key = Some((columns, position));
    Ok(())
}

/// Copies what a `LIKE` takes besides columns and checks: the indexes and unique constraints of
/// `source`, its statistics objects, and the comments on the copied parts.
fn copy_parts(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    like: &TableLike,
    source: &TableDefinition,
    name: &Name,
    dialect: Dialect,
) -> SqlResult<()> {
    let included = like.included;
    let target = tables.require(&*writer, name)?;
    if included.comments && included.constraints {
        for check in &source.checks {
            crate::comments::copy_part(
                writer,
                CommentKind::Constraint,
                (&source.name, &check.name),
                (&target.name, &check.name),
            )?;
        }
    }
    if included.indexes {
        for index in source.indexes.iter().filter(|index| !index.building) {
            let known: Vec<u32> = tables
                .require(&*writer, name)?
                .indexes
                .iter()
                .map(|index| index.id)
                .collect();
            let create = CreateIndex {
                index: crate::partition_indexes::spec_for(source, index, Dialect::PostgreSql),
                table: name.clone(),
                only: false,
                if_not_exists: false,
                online: false,
                sqlite_text: None,
            };
            crate::indexes::create_index_as(
                writer,
                tables,
                &create,
                dialect,
                index.backs_unique_constraint,
            )?;
            if !included.comments {
                continue;
            }
            let changed = tables.require(&*writer, name)?;
            let Some(added) = changed
                .indexes
                .iter()
                .find(|index| !known.contains(&index.id))
            else {
                continue;
            };
            for kind in [CommentKind::Index, CommentKind::Constraint] {
                crate::comments::copy_part(
                    writer,
                    kind,
                    (&source.name, &index.name),
                    (&target.name, &added.name),
                )?;
            }
        }
        if included.comments && !source.primary_key.is_empty() {
            crate::comments::copy_part(
                writer,
                CommentKind::Constraint,
                (&source.name, &source.primary_key_constraint_name()),
                (&target.name, &target.primary_key_constraint_name()),
            )?;
        }
    }
    if included.statistics {
        crate::extended_statistics::copy_objects(writer, &source.name, &target.name)?;
    }
    Ok(())
}

fn source_table(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    binding: &Binding<'_>,
    name: &Name,
) -> SqlResult<Arc<TableDefinition>> {
    match tables.relation(reader, &name.text)? {
        Some(Relation::Table(table)) => Ok(table),
        Some(Relation::View(_)) => Err(SqlError::new(
            SqlState::MYSQL_GENERAL,
            format!(
                "'{}.{}' is not BASE TABLE",
                binding.settings.database,
                crate::schemas::base_name(&name.text)
            ),
        )
        .with_vendor_code(1347)
        .at(name.position)),
        None => Err(SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!(
                "relation \"{}\" does not exist",
                crate::schemas::base_name(&name.text)
            ),
        )
        .at(name.position)),
    }
}

fn shell_table(
    reader: &dyn KeyValueRead,
    source: &TableDefinition,
    name: Name,
) -> SqlResult<CreateTable> {
    let position = name.position;
    let columns = crate::comments::column_comments(reader, &source.name)?
        .into_iter()
        .filter(|(column, _)| source.column_index(column).is_some())
        .map(|(column, comment)| commented_column(source, column, comment, position))
        .collect();
    Ok(CreateTable {
        system_versioning: None,
        of_type: None,
        likes: Vec::new(),
        unlogged: false,
        rowversion_column: None,
        lsm_storage: false,
        name,
        temporary: None,
        if_not_exists: false,
        columns,
        primary_key: None,
        primary_key_name: None,
        indexes: Vec::new(),
        constraints: Vec::new(),
        comment: crate::comments::relation_comment(reader, &source.name)?,
        partition_by: None,
        inherits: Vec::new(),
        partition_of: None,
        sqlite_text: None,
    })
}

fn commented_column(
    source: &TableDefinition,
    column: String,
    comment: String,
    position: usize,
) -> ColumnDefinition {
    let sql_type = source
        .column_index(&column)
        .and_then(|index| source.columns.get(index))
        .map_or(crate::types::SqlType::Text, |found| found.sql_type);
    ColumnDefinition {
        name: Name {
            text: column,
            position,
        },
        sql_type,
        not_null: false,
        primary_key: false,
        default: None,
        default_dialect: Dialect::MySql,
        auto_increment: false,
        serial: false,
        identity_seed: None,
        generated_always: false,
        identity_on_null: false,
        sequence_identity: None,
        on_update_current_timestamp: false,
        unique: None,
        unique_nulls_not_distinct: false,
        constraints: Vec::new(),
        comment: Some(comment),
        generated: None,
        encrypted: None,
    }
}

fn renamed(name: &str, from: &str, to: &str) -> String {
    match name.strip_prefix(from) {
        Some(rest) if rest.starts_with('_') => format!("{to}{rest}"),
        _ => name.to_owned(),
    }
}

fn copied_definition(source: &TableDefinition, target: &TableDefinition) -> TableDefinition {
    let from = crate::schemas::base_name(&source.name);
    let to = crate::schemas::base_name(&target.name);
    let foreign: Vec<&str> = source
        .foreign_keys
        .iter()
        .map(|key| key.name.as_str())
        .collect();
    let mut copy = source.clone();
    copy.id = target.id;
    copy.name = target.name.clone();
    copy.foreign_keys.clear();
    copy.referenced = target.referenced;
    copy.owns_sequence = false;
    copy.constraint_statuses
        .retain(|status| !foreign.contains(&status.name.as_str()));
    for status in &mut copy.constraint_statuses {
        status.name = renamed(&status.name, from, to);
    }
    for check in &mut copy.checks {
        check.name = renamed(&check.name, from, to);
    }
    copy.primary_key_name = copy
        .primary_key_name
        .as_deref()
        .map(|name| renamed(name, from, to));
    copy
}

fn children(reader: &dyn KeyValueRead, parent: &str) -> SqlResult<Vec<(String, PartitionBound)>> {
    let catalog = crate::partitions::load(reader)?;
    Ok(catalog
        .children_of(parent)
        .into_iter()
        .map(|(child, bound)| (child.to_owned(), bound.clone()))
        .collect())
}

fn partition_name(source: &str, child: &str, target: &str) -> String {
    let marked = format!("{source}{MYSQL_PARTITION_MARKER}");
    let suffix = child
        .strip_prefix(marked.as_str())
        .unwrap_or_else(|| crate::schemas::base_name(child));
    format!("{target}{MYSQL_PARTITION_MARKER}{suffix}")
}

fn copy_partitions(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    dialect: Dialect,
    source: &str,
    target: &str,
    position: usize,
    depth: usize,
) -> SqlResult<()> {
    if depth > MAX_PARTITION_DEPTH {
        return Err(SqlError::new(
            SqlState::STATEMENT_TOO_COMPLEX,
            "partitions nest too deep to copy",
        )
        .at(position));
    }
    for (child, bound) in children(&*writer, source)? {
        let Some(partition) = tables.table(&*writer, &child)? else {
            continue;
        };
        let name = Name {
            text: partition_name(source, &child, target),
            position,
        };
        let shell = shell_table(&*writer, &partition, name.clone())?;
        execute::create_table(writer, tables, &shell, dialect)?;
        let created = tables.require(&*writer, &name)?;
        let copy = copied_definition(&partition, &created);
        writer.put(&table_key(&copy.name), &copy.encode())?;
        let mut record = crate::partitions::stored(&*writer, &child)?;
        record.parent = Some((target.to_owned(), bound));
        crate::partitions::save(writer, &copy.name, &record)?;
        if record.key.is_some() {
            copy_partitions(
                writer,
                tables,
                dialect,
                &child,
                &copy.name,
                position,
                depth + 1,
            )?;
        }
    }
    Ok(())
}
