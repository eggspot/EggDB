use crate::ast::{
    ColumnDefinition, ConstraintKind, ConstraintSpec, CreateTable, Name, NamedPartition,
    NamedPartitionBound, PartitionBoundSpec, PartitionBoundValue, PartitionBy, PartitionKeyPart,
};
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{self, TableCache};
use crate::partitions::{KeyPart, PartitionBound, PartitionKey, PartitionStrategy};
use crate::session::QueryResult;
use crate::store::KeyValueWrite;
use std::sync::Arc;

pub(crate) const MYSQL_PARTITION_MARKER: &str = "#P#";

pub(crate) fn wants(create: &CreateTable) -> bool {
    create.partition_of.is_some() || create.partition_by.is_some()
}

fn not_partitioned(table: &str, position: usize) -> SqlError {
    SqlError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!(
            "table \"{}\" is not partitioned",
            crate::schemas::display(table)
        ),
    )
    .at(position)
}

fn unsupported(what: &str, position: usize) -> SqlError {
    SqlError::not_supported(what).at(position)
}

pub(crate) fn copied_column(
    table: &TableDefinition,
    index: usize,
    position: usize,
) -> SqlResult<ColumnDefinition> {
    let column = &table.columns[index];
    let dialect = table.default_dialect(index);
    let sql_type = match table.domain_of(index) {
        Some(oid) => crate::types::SqlType::Defined(crate::types::DefinedType {
            kind: crate::types::DefinedKind::Domain,
            oid,
        }),
        None => column.sql_type,
    };
    let generated = match table.generation_of(index) {
        Some(entry) => Some(crate::ast::GenerationSpec {
            expr: crate::generated_columns::parse(entry)?,
            text: entry.expression.clone(),
            stored: entry.stored,
            type_given: true,
            dialect: Some(entry.dialect),
            position,
        }),
        None => None,
    };
    let default = match (
        &column.default,
        execute::default_expression(column, dialect)?,
    ) {
        (Some(text), Some(expr)) => Some((expr, text.clone())),
        _ => None,
    };
    Ok(ColumnDefinition {
        name: Name {
            text: column.name.clone(),
            position,
        },
        sql_type,
        not_null: column.not_null,
        primary_key: false,
        default,
        default_dialect: dialect,
        auto_increment: false,
        serial: false,
        identity_seed: None,
        generated_always: false,
        identity_on_null: false,
        sequence_identity: None,
        on_update_current_timestamp: table.on_update_current_timestamp.contains(&index),
        unique: None,
        unique_nulls_not_distinct: false,
        constraints: crate::not_null_constraints::copied(table, index, position)
            .into_iter()
            .collect(),
        comment: None,
        generated,
        encrypted: table.encryption_asked(index),
    })
}

fn names_of(table: &TableDefinition, columns: &[usize], position: usize) -> Vec<Name> {
    columns
        .iter()
        .map(|&column| Name {
            text: table.columns[column].name.clone(),
            position,
        })
        .collect()
}

pub(crate) fn copy_of(parent: &TableDefinition, name: Name) -> SqlResult<CreateTable> {
    let position = name.position;
    let columns = (0..parent.columns.len())
        .map(|index| copied_column(parent, index, position))
        .collect::<SqlResult<Vec<_>>>()?;
    let primary_key = (!parent.primary_key.is_empty())
        .then(|| (names_of(parent, &parent.primary_key, position), position));
    let constraints = parent
        .checks
        .iter()
        .map(|check| ConstraintSpec {
            not_enforced: !parent.is_enforced(&check.name),
            ..crate::inheritance::inherited_check(check, position)
        })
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
        primary_key,
        primary_key_name: None,
        indexes: Vec::new(),
        constraints,
        comment: None,
        partition_by: None,
        inherits: Vec::new(),
        partition_of: None,
        sqlite_text: None,
    })
}

fn refuse_generated_key(
    table: &TableDefinition,
    columns: &[usize],
    position: usize,
) -> SqlResult<()> {
    let Some(&generated) = columns
        .iter()
        .find(|&&column| table.is_generated_column(column))
    else {
        return Ok(());
    };
    Err(SqlError::new(
        SqlState::INVALID_OBJECT_DEFINITION,
        "cannot use generated column in partition key",
    )
    .with_detail(format!(
        "Column \"{}\" is a generated column.",
        table.columns[generated].name
    ))
    .at(position))
}

fn validated_key(
    table: &TableDefinition,
    by: &PartitionBy,
    dialect: Dialect,
    user_function_exists: &mut dyn FnMut(&str) -> bool,
) -> SqlResult<PartitionKey> {
    let mut parts: Vec<KeyPart> = Vec::with_capacity(by.key.len());
    let mut positions = Vec::with_capacity(by.key.len());
    for part in &by.key {
        match part {
            PartitionKeyPart::Column(column) => {
                let Some(index) = table.column_index(&column.text) else {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!(
                            "column \"{}\" named in partition key does not exist",
                            column.text
                        ),
                    )
                    .at(column.position));
                };
                refuse_generated_key(table, &[index], column.position)?;
                let named = KeyPart::Column(column.text.clone());
                if parts.contains(&named) {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_COLUMN,
                        format!("column \"{}\" appears twice in partition key", column.text),
                    )
                    .at(column.position));
                }
                parts.push(named);
                positions.push(index);
            }
            PartitionKeyPart::Expression {
                expr,
                text,
                position,
            } => {
                let carried = crate::foreign_expressions::unwrapped(expr)?;
                let (expr, text, dialect) = match &carried {
                    Some((expr, text, dialect)) => (expr, text, *dialect),
                    None => (expr, text, dialect),
                };
                crate::partitions::check_key_expression(
                    table,
                    expr,
                    dialect,
                    *position,
                    user_function_exists,
                )?;
                let mut read = Vec::new();
                crate::partitions::expression_columns(expr, table, &mut read);
                refuse_generated_key(table, &read, *position)?;
                if dialect == Dialect::MySql {
                    for column in read {
                        if !positions.contains(&column) {
                            positions.push(column);
                        }
                    }
                }
                parts.push(KeyPart::Expression {
                    text: text.clone(),
                    dialect,
                });
            }
        }
    }
    if by.mysql_integer_key {
        check_mysql_integer_key(table, by)?;
    }
    if by.strategy == PartitionStrategy::List && parts.len() != 1 {
        return Err(SqlError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            "cannot use \"list\" partition strategy with more than one column",
        )
        .at(by.position));
    }
    let key = PartitionKey {
        strategy: by.strategy,
        parts,
    };
    let has_unique_index = table
        .indexes
        .iter()
        .any(|index| index.unique || index.is_exclusion());
    if key.has_expressions()
        && dialect != Dialect::MySql
        && (!table.primary_key.is_empty() || has_unique_index)
    {
        let kind = if table.primary_key.is_empty() {
            "UNIQUE"
        } else {
            "PRIMARY KEY"
        };
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported {kind} constraint with partition key definition"),
        )
        .with_detail(format!(
            "{kind} constraints cannot be used when partition keys include expressions."
        ))
        .at(by.position));
    }
    let covers = |unique: &[usize]| positions.iter().all(|key| unique.contains(key));
    let primary_covers = table.primary_key.is_empty() || covers(&table.primary_key);
    if !primary_covers
        || table
            .indexes
            .iter()
            .filter(|index| index.unique || index.is_exclusion())
            .any(|index| {
                let separating: Vec<usize> = index
                    .plain_columns()
                    .filter(|(position, _)| {
                        index
                            .computed
                            .operators
                            .get(*position)
                            .is_none_or(|operator| operator == "=")
                    })
                    .map(|(_, column)| column)
                    .collect();
                !covers(&separating)
            })
    {
        return Err(unique_lacks_key(by.position));
    }
    Ok(key)
}

const MYSQL_PARTITION_FUNCTIONS: [&str; 23] = [
    "abs",
    "ceiling",
    "datediff",
    "day",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "extract",
    "floor",
    "hour",
    "microsecond",
    "minute",
    "mod",
    "month",
    "quarter",
    "second",
    "time_to_sec",
    "to_days",
    "to_seconds",
    "unix_timestamp",
    "weekday",
    "year",
    "yearweek",
];

fn is_mysql_integer(sql_type: crate::types::SqlType) -> bool {
    use crate::types::SqlType;
    matches!(
        sql_type,
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt
    )
}

fn is_mysql_number(sql_type: crate::types::SqlType) -> bool {
    use crate::types::SqlType;
    is_mysql_integer(sql_type)
        || matches!(
            sql_type,
            SqlType::Numeric(_) | SqlType::Real | SqlType::Double
        )
}

fn check_mysql_integer_key(table: &TableDefinition, by: &PartitionBy) -> SqlResult<()> {
    for part in &by.key {
        match part {
            PartitionKeyPart::Column(column) => {
                let Some(index) = table.column_index(&column.text) else {
                    continue;
                };
                if !is_mysql_integer(table.columns[index].sql_type) {
                    return Err(SqlError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        format!(
                            "Field '{}' is of a not allowed type for this type of partitioning",
                            column.text
                        ),
                    )
                    .with_vendor_code(1659)
                    .at(column.position));
                }
            }
            PartitionKeyPart::Expression { expr, position, .. } => {
                let refused_function = crate::partitions::any_part(expr, &|part| {
                    matches!(
                        &part.kind,
                        crate::ast::ExprKind::Function { name, .. }
                            if !MYSQL_PARTITION_FUNCTIONS
                                .contains(&name.to_ascii_lowercase().as_str())
                    )
                });
                if refused_function {
                    return Err(SqlError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        "This partition function is not allowed",
                    )
                    .with_vendor_code(1564)
                    .at(*position));
                }
                let known_type =
                    crate::typing::static_type(expr, crate::partitions::table_scope(table));
                if known_type.is_some_and(|sql_type| !is_mysql_number(sql_type)) {
                    return Err(SqlError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        "The PARTITION function returns the wrong type",
                    )
                    .with_vendor_code(1491)
                    .at(*position));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn unique_lacks_key(position: usize) -> SqlError {
    if crate::constraints::current_dialect() == Dialect::MySql {
        return SqlError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            "A UNIQUE INDEX must include all columns in the table's partitioning function",
        )
        .with_vendor_code(1503)
        .at(position);
    }
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "unique constraint on partitioned table must include all partitioning columns",
    )
    .at(position)
}

/// Gives `child`, a copy of `parent`, the column options and constraints that `create` writes
/// for the partition itself.
fn add_own_elements(
    child: &mut CreateTable,
    create: &CreateTable,
    parent: &TableDefinition,
) -> SqlResult<Vec<String>> {
    let mut notices = Vec::new();
    let mut seen: Vec<&str> = Vec::with_capacity(create.columns.len());
    let mut own_key = create.primary_key.clone();
    for written in &create.columns {
        let name = &written.name;
        let fault =
            |state: SqlState, message: String| SqlError::new(state, message).at(name.position);
        if seen.contains(&name.text.as_str()) {
            return Err(fault(
                SqlState::DUPLICATE_COLUMN,
                format!("column \"{}\" specified more than once", name.text),
            ));
        }
        seen.push(&name.text);
        let Some(column) = child
            .columns
            .iter_mut()
            .find(|column| column.name.text == name.text)
        else {
            return Err(fault(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{}\" does not exist", name.text),
            ));
        };
        if written.default.is_some() {
            if column.generated.is_some() {
                return Err(fault(
                    SqlState::INVALID_COLUMN_DEFINITION,
                    format!(
                        "column \"{}\" inherits from generated column but specifies default",
                        name.text
                    ),
                ));
            }
            column.default = written.default.clone();
            column.default_dialect = written.default_dialect;
        }
        if written.generated.is_some() {
            if column.generated.is_none() {
                return Err(fault(
                    SqlState::INVALID_COLUMN_DEFINITION,
                    format!(
                        "child column \"{}\" specifies generation expression",
                        name.text
                    ),
                )
                .with_hint(
                    "A child table column cannot be generated unless its parent column is.",
                ));
            }
            column.generated = written.generated.clone();
        }
        column.not_null |= written.not_null;
        column.unique = written.unique.clone();
        column.unique_nulls_not_distinct = written.unique_nulls_not_distinct;
        for spec in &written.constraints {
            add_own_constraint(&mut column.constraints, spec)?;
        }
        if written.primary_key {
            if own_key.is_some() {
                return Err(second_primary_key(&create.name, name.position));
            }
            own_key = Some((vec![name.clone()], name.position));
        }
    }
    if let Some((columns, position)) = own_key {
        if child.primary_key.is_some() {
            return Err(second_primary_key(&create.name, position));
        }
        child.primary_key = Some((columns, position));
        child.primary_key_name = create.primary_key_name.clone();
    }
    child.indexes.extend(create.indexes.iter().cloned());
    for spec in &create.constraints {
        if let Some(on) = crate::not_null_constraints::column_of(spec)
            && let Some(column) = child
                .columns
                .iter_mut()
                .find(|column| column.name.text == on.text)
        {
            add_own_constraint(&mut column.constraints, spec)?;
            continue;
        }
        let merges = match (&spec.name, &spec.kind) {
            (Some(name), ConstraintKind::Check { text, .. }) => parent.checks.iter().any(|check| {
                check.name == name.text
                    && crate::inheritance::same_expression(&check.expression, text)
            }),
            _ => false,
        };
        if merges {
            let name = spec.name.as_ref().map_or("", |name| name.text.as_str());
            notices.push(format!(
                "NOTICE:  merging constraint \"{name}\" with inherited definition"
            ));
        } else {
            child.constraints.push(spec.clone());
        }
    }
    Ok(notices)
}

/// Adds a constraint a partition writes for a column to those the column has from the parent. A
/// `NOT NULL` with a name of its own takes the place of the parent's.
fn add_own_constraint(
    constraints: &mut Vec<ConstraintSpec>,
    spec: &ConstraintSpec,
) -> SqlResult<()> {
    let is_not_null =
        |known: &ConstraintSpec| crate::not_null_constraints::column_of(known).is_some();
    if let Some(on) = crate::not_null_constraints::column_of(spec)
        && let Some(at) = constraints.iter().position(is_not_null)
    {
        if spec.no_inherit {
            return Err(crate::inheritance::not_null_already_inherited(
                on,
                spec.position,
            ));
        }
        if spec.name.is_none() {
            return Ok(());
        }
        constraints.remove(at);
    }
    constraints.push(spec.clone());
    Ok(())
}

pub(crate) fn second_primary_key(table: &Name, position: usize) -> SqlError {
    SqlError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!(
            "multiple primary keys for table \"{}\" are not allowed",
            crate::schemas::display(&table.text)
        ),
    )
    .at(position)
}

pub(crate) fn create_table(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    create: &CreateTable,
    dialect: Dialect,
) -> SqlResult<QueryResult> {
    let position = create.name.position;
    if create.temporary.is_some() {
        return Err(unsupported("partitioned temporary tables", position));
    }
    if create.unlogged && create.partition_by.is_some() {
        return Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "partitioned tables cannot be unlogged",
        )
        .at(position));
    }
    let existed = tables.table(writer, &create.name.text)?.is_some();
    if existed && create.if_not_exists {
        let plain = CreateTable {
            partition_by: None,
            inherits: Vec::new(),
            partition_of: None,
            ..create.clone()
        };
        return execute::create_table(writer, tables, &plain, dialect);
    }
    if let Some(of) = &create.partition_of {
        let parent_name = crate::schemas::resolve_relation(writer, &of.parent.text)?;
        let parent = tables.require_target(
            writer,
            &Name {
                text: parent_name,
                position: of.parent.position,
            },
            "create a partition of",
        )?;
        let mut child = copy_of(&parent, create.name.clone())?;
        child.partition_by = create.partition_by.clone();
        child.unlogged = create.unlogged;
        child.lsm_storage = create.lsm_storage;
        let notices = add_own_elements(&mut child, create, &parent)?;
        let mut result = create_table(writer, tables, &child, dialect)?;
        attach(writer, tables, &parent, &create.name, &of.bound)?;
        for notice in notices {
            result = result.with_notice(notice);
        }
        return Ok(result);
    }
    let Some(by) = &create.partition_by else {
        return execute::create_table(writer, tables, create, dialect);
    };
    let plain = CreateTable {
        partition_by: None,
        inherits: Vec::new(),
        partition_of: None,
        ..create.clone()
    };
    let result = execute::create_table(writer, tables, &plain, dialect)?;
    let table = tables.require_target(writer, &create.name, "partition")?;
    let mut user_function_exists = |name: &str| {
        crate::routines::of_name(&*writer, tables, name)
            .ok()
            .flatten()
            .is_some()
    };
    let key = validated_key(&table, by, dialect, &mut user_function_exists)?;
    let mut record = crate::partitions::stored(writer, &table.name)?;
    record.key = Some(key.clone());
    record.row_movement_disabled = match by.row_movement {
        Some(enabled) => !enabled,
        None => dialect == Dialect::Oracle && create.partition_of.is_none(),
    };
    crate::partitions::save(writer, &table.name, &record)?;
    create_named_partitions(writer, tables, &table, &key, by, dialect)?;
    if let Some(text) = &by.interval {
        let interval =
            crate::partition_interval::validated(writer, tables, &table, &key, text, by.position)?;
        let mut record = crate::partitions::stored(writer, &table.name)?;
        record.interval = Some(interval);
        crate::partitions::save(writer, &table.name, &record)?;
    }
    Ok(result)
}

pub(crate) fn named_child(table: &TableDefinition, partition: &str, position: usize) -> Name {
    Name {
        text: format!("{}{MYSQL_PARTITION_MARKER}{partition}", table.name),
        position,
    }
}

fn create_named_partitions(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &Arc<TableDefinition>,
    key: &PartitionKey,
    by: &PartitionBy,
    dialect: Dialect,
) -> SqlResult<()> {
    let position = by.position;
    let width = key.parts.len();
    let mut previous: Vec<PartitionBoundValue> = vec![PartitionBoundValue::MinValue; width];
    let mut planned: Vec<(Name, PartitionBoundSpec, Option<PartitionBy>)> = Vec::new();
    for (number, partition) in by.partitions.iter().enumerate() {
        let name = named_child(table, &partition.name.text, partition.name.position);
        let bound = match &partition.bound {
            NamedPartitionBound::LessThan(values) => {
                let mut to = values.clone();
                if to.len() == 1 && to[0] == PartitionBoundValue::MaxValue {
                    to = vec![PartitionBoundValue::MaxValue; width];
                }
                if to.len() != width {
                    return Err(SqlError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        "VALUES LESS THAN must give one value for each partition key column",
                    )
                    .at(partition.name.position));
                }
                let from = std::mem::replace(&mut previous, to.clone());
                PartitionBoundSpec::Range { from, to }
            }
            NamedPartitionBound::In(values) if values.is_empty() => PartitionBoundSpec::Default,
            NamedPartitionBound::In(values) => PartitionBoundSpec::List(values.clone()),
            NamedPartitionBound::Hash => PartitionBoundSpec::Hash {
                modulus: u32::try_from(by.partitions.len()).unwrap_or(u32::MAX),
                remainder: u32::try_from(number).unwrap_or(u32::MAX),
            },
        };
        let subpartitioned = subpartitioning(by, &partition.name.text, &partition.subpartitions)?;
        planned.push((name, bound, subpartitioned));
    }
    if planned.is_empty()
        && let Some(count) = by.hash_partitions
    {
        for remainder in 0..count {
            let short = format!("p{remainder}");
            let subpartitioned = subpartitioning(by, &short, &[])?;
            planned.push((
                named_child(table, &short, position),
                PartitionBoundSpec::Hash {
                    modulus: count,
                    remainder,
                },
                subpartitioned,
            ));
        }
    }
    if by.subpartition_by.is_none()
        && let Some(partition) = by
            .partitions
            .iter()
            .find(|partition| !partition.subpartitions.is_empty())
    {
        return Err(SqlError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            "Subpartitions can only be defined with SUBPARTITION BY",
        )
        .with_vendor_code(1500)
        .at(partition.name.position));
    }
    for (name, bound, subpartitioned) in planned {
        let mut child = copy_of(table, name.clone())?;
        match subpartitioned {
            Some(sub) => {
                child.partition_by = Some(sub);
                create_table(writer, tables, &child, dialect)?;
            }
            None => {
                execute::create_table(writer, tables, &child, dialect)?;
            }
        }
        attach(writer, tables, table, &name, &bound)?;
    }
    Ok(())
}

fn subpartitioning(
    by: &PartitionBy,
    partition: &str,
    named: &[NamedPartition],
) -> SqlResult<Option<PartitionBy>> {
    let Some(sub) = &by.subpartition_by else {
        return Ok(None);
    };
    let partitions = if named.is_empty() && !sub.template.is_empty() {
        sub.template
            .iter()
            .map(|template| NamedPartition {
                name: Name {
                    text: format!("{partition}_{}", template.name.text),
                    position: template.name.position,
                },
                bound: template.bound.clone(),
                subpartitions: Vec::new(),
            })
            .collect()
    } else if named.is_empty() {
        if sub.strategy != PartitionStrategy::Hash {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "range and list subpartitions must be named in each partition",
            )
            .with_oracle_code(14160)
            .at(sub.position));
        }
        let count = sub.count.unwrap_or(1);
        (0..count)
            .map(|number| NamedPartition {
                name: Name {
                    text: format!("{partition}sp{number}"),
                    position: sub.position,
                },
                bound: NamedPartitionBound::Hash,
                subpartitions: Vec::new(),
            })
            .collect()
    } else {
        if let Some(count) = sub.count
            && usize::try_from(count).ok() != Some(named.len())
        {
            return Err(SqlError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "Wrong number of subpartitions defined, mismatch with previous setting",
            )
            .with_vendor_code(1485)
            .at(named
                .first()
                .map_or(sub.position, |first| first.name.position)));
        }
        named.to_vec()
    };
    Ok(Some(PartitionBy {
        strategy: sub.strategy,
        key: sub.key.clone(),
        partitions,
        hash_partitions: None,
        mysql_integer_key: sub.mysql_integer_key,
        subpartition_by: None,
        row_movement: Some(true),
        interval: None,
        position: sub.position,
        scheme: None,
    }))
}

pub(crate) fn same_columns(
    parent: &TableDefinition,
    child: &TableDefinition,
    position: usize,
) -> SqlResult<()> {
    for column in &child.columns {
        match parent.column_index(&column.name) {
            Some(index) if parent.columns[index].sql_type == column.sql_type => {}
            Some(_) => {
                return Err(SqlError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!(
                        "child table \"{}\" has different type for column \"{}\"",
                        crate::schemas::display(&child.name),
                        column.name
                    ),
                )
                .at(position));
            }
            None => {
                return Err(SqlError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!(
                        "table \"{}\" contains column \"{}\" not found in parent \"{}\"",
                        crate::schemas::display(&child.name),
                        column.name,
                        crate::schemas::display(&parent.name)
                    ),
                )
                .with_detail("The new partition may contain only the columns present in parent.")
                .at(position));
            }
        }
    }
    if let Some(missing) = parent
        .columns
        .iter()
        .find(|column| child.column_index(&column.name).is_none())
    {
        return Err(SqlError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("child table is missing column \"{}\"", missing.name),
        )
        .at(position));
    }
    Ok(())
}

pub(crate) fn attach(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &TableDefinition,
    partition: &Name,
    bound: &PartitionBoundSpec,
) -> SqlResult<()> {
    let position = partition.position;
    attach_with(writer, tables, parent, partition, &|key, types| {
        crate::partitions::bound_of(bound, key, types, position)
    })
}

pub(crate) fn attach_resolved(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &TableDefinition,
    partition: &Name,
    bound: PartitionBound,
) -> SqlResult<()> {
    attach_with(writer, tables, parent, partition, &|_, _| Ok(bound.clone()))
}

type BoundResolver<'b> =
    dyn Fn(&PartitionKey, &[crate::types::SqlType]) -> SqlResult<PartitionBound> + 'b;

fn attach_with(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &TableDefinition,
    partition: &Name,
    resolve: &BoundResolver<'_>,
) -> SqlResult<()> {
    let position = partition.position;
    let catalog = crate::partitions::catalog(writer, tables)?;
    let Some(key) = catalog.key_of(&parent.name).cloned() else {
        return Err(not_partitioned(&parent.name, position));
    };
    let child_name = crate::schemas::resolve_relation(writer, &partition.text)?;
    let child_reference = Name {
        text: child_name,
        position,
    };
    let child = tables.require_target(writer, &child_reference, "attach")?;
    if crate::inheritance::stored(writer, &child.name)?
        .of_type
        .is_some()
    {
        return Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            "cannot attach a typed table as partition",
        )
        .at(position));
    }
    if child.name == parent.name || catalog.descendants_of(&child.name).contains(&parent.name) {
        return Err(SqlError::new(
            SqlState::DUPLICATE_TABLE,
            format!(
                "cannot attach \"{}\" as a partition of itself or of one of its partitions",
                crate::schemas::display(&child.name)
            ),
        )
        .at(position));
    }
    if let Some((owner, _)) = catalog.parent_of(&child.name) {
        return Err(SqlError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!(
                "\"{}\" is already a partition of \"{}\"",
                crate::schemas::display(&child.name),
                crate::schemas::display(owner)
            ),
        )
        .at(position));
    }
    let inheritance = crate::inheritance::catalog(writer, tables)?;
    for (is_so, role) in [
        (!inheritance.parents_of(&child.name).is_empty(), "child"),
        (inheritance.has_children(&child.name), "parent"),
    ] {
        if is_so {
            return Err(SqlError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("cannot attach inheritance {role} as partition"),
            )
            .at(position));
        }
    }
    same_columns(parent, &child, position)?;
    crate::inheritance::require_matching_child(
        parent,
        &[],
        &child,
        &crate::inheritance::stored(writer, &child.name)?.checks_not_inherited,
        position,
    )?;
    let types = crate::partitions::key_types(parent, &key)?;
    let bound = resolve(&key, &types)?;
    crate::partitions::check_no_overlap(
        &catalog,
        &parent.name,
        &child.name,
        &bound,
        &types,
        position,
    )?;
    crate::alter::family::share_primary_key(
        writer,
        tables,
        parent,
        &child.name,
        position,
        crate::constraints::current_dialect(),
    )?;
    let child = tables.require_target(writer, &child_reference, "attach")?;
    let mut record = crate::partitions::stored(writer, &child.name)?;
    record.parent = Some((parent.name.clone(), bound));
    crate::partitions::save(writer, &child.name, &record)?;
    check_existing_rows(writer, tables, &child, position)?;
    for (sibling, sibling_bound) in catalog.children_of(&parent.name) {
        if matches!(sibling_bound, PartitionBound::Default) && sibling != child.name {
            let sibling = tables.require_target(
                writer,
                &Name {
                    text: sibling.to_owned(),
                    position,
                },
                "attach",
            )?;
            check_existing_rows(writer, tables, &sibling, position)?;
        }
    }
    crate::alter::family::share_foreign_keys(writer, tables, parent, &child.name)?;
    refresh_branch(writer, tables, &child.name)?;
    crate::partition_indexes::reach_partition(writer, tables, &parent.name, &child.name, position)
}

fn refresh_branch(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    partition: &str,
) -> SqlResult<()> {
    crate::constraints::refresh_flags(writer, tables, partition)?;
    for below in crate::partitions::catalog(writer, tables)?.descendants_of(partition) {
        crate::constraints::refresh_flags(writer, tables, &below)?;
    }
    Ok(())
}

pub(crate) fn check_existing_rows(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    table: &TableDefinition,
    position: usize,
) -> SqlResult<()> {
    let Some(constraint) = crate::partitions::constraint_of(writer, tables, table)? else {
        return Ok(());
    };
    for (_, row) in execute::every_row(writer, table)? {
        if !constraint.holds(&row) {
            return Err(SqlError::new(
                SqlState::CHECK_VIOLATION,
                format!(
                    "partition constraint of relation \"{}\" is violated by some row",
                    crate::schemas::display(&table.name)
                ),
            )
            .at(position));
        }
    }
    Ok(())
}

pub(crate) fn detach(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    parent: &TableDefinition,
    partition: &Name,
) -> SqlResult<()> {
    let child_name = crate::schemas::resolve_relation(writer, &partition.text)?;
    let catalog = crate::partitions::catalog(writer, tables)?;
    match catalog.parent_of(&child_name) {
        Some((owner, _)) if owner == parent.name => {}
        _ => {
            return Err(SqlError::new(
                SqlState::UNDEFINED_TABLE,
                format!(
                    "relation \"{}\" is not a partition of relation \"{}\"",
                    crate::schemas::display(&child_name),
                    crate::schemas::display(&parent.name)
                ),
            )
            .at(partition.position));
        }
    }
    crate::constraints::refuse_removing_partition(writer, tables, &child_name, &[])
        .map_err(|error| error.at_if_unplaced(partition.position))?;
    let mut record = crate::partitions::stored(writer, &child_name)?;
    record.parent = None;
    record.index_links.clear();
    crate::partitions::save(writer, &child_name, &record)?;
    refresh_branch(writer, tables, &child_name)
}
