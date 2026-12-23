//! `ALTER TABLE` for what a table's constraints promise: adding `NOT NULL` constraints, and
//! changing whether a constraint is enforced, deferrable or inherited.

use super::{column_index, current, missing_constraint, refuse_nulls, save};
use crate::ast::{ConstraintChange, ConstraintSpec, Name};
use crate::constraints;
use crate::dialect::Dialect;
use crate::encoding::TableDefinition;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::index_expressions::Deferral;
use crate::store::KeyValueWrite;

fn shown(table: &TableDefinition) -> &str {
    crate::schemas::base_name(&table.name)
}

fn prerequisite(message: String) -> SqlError {
    SqlError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, message)
}

pub(super) fn cannot_change_inheritance(table: &TableDefinition, column: usize) -> SqlError {
    prerequisite(format!(
        "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
        table.not_null_name(column).unwrap_or_default(),
        shown(table)
    ))
    .with_hint("You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.")
}

/// `ALTER TABLE name ADD [CONSTRAINT name] NOT NULL column [NO INHERIT] [NOT VALID]`.
pub(super) fn add_not_null(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    spec: &ConstraintSpec,
    column: &Name,
    dialect: Dialect,
) -> SqlResult<()> {
    let mut table = current(writer, tables, name)?;
    let at = column_index(&table, column, dialect)?;
    if let Some(known) = table.not_null_name(at) {
        if let Some(given) = spec.name.as_ref().filter(|given| given.text != known) {
            return Err(prerequisite(format!(
                "cannot create not-null constraint \"{}\" on column \"{}\" of table \"{}\"",
                given.text,
                column.text,
                shown(&table)
            ))
            .with_detail(format!(
                "A not-null constraint named \"{known}\" already exists for this column."
            ))
            .at(given.position));
        }
        if table.passes_on_not_null(at) == spec.no_inherit {
            return Err(cannot_change_inheritance(&table, at).at(spec.position));
        }
        if !table.never_null(at) && !spec.not_valid {
            return Err(prerequisite(format!(
                "incompatible NOT VALID constraint \"{known}\" on relation \"{}\"",
                shown(&table)
            ))
            .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.")
            .at(spec.position));
        }
        return Ok(());
    }
    if let Some(given) = &spec.name {
        constraints::check_identifier(given)?;
        if table.takes_constraint_name(&given.text, dialect) {
            return Err(constraints::duplicate_constraint(&table, &given.text, dialect).at(given.position));
        }
    }
    if !spec.not_valid {
        refuse_nulls(&*writer, &table, at, dialect)?;
    }
    let given = spec.name.as_ref().map(|given| given.text.as_str());
    table.mark_not_null(at, given, !spec.not_valid, spec.no_inherit);
    save(writer, &table)
}

/// Changes the constraint `constraint` of the table `name`, or every check and foreign key it has.
pub(super) fn alter_constraint(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    constraint: Option<&Name>,
    change: ConstraintChange,
    dialect: Dialect,
) -> SqlResult<()> {
    if let Some(constraint) = constraint {
        return alter_one(writer, tables, name, constraint, change, dialect);
    }
    for constraint in checks_and_foreign_keys(&current(writer, tables, name)?) {
        alter_one(writer, tables, name, &constraint, change, dialect)?;
    }
    Ok(())
}

pub(super) fn checks_and_foreign_keys(table: &TableDefinition) -> Vec<Name> {
    table
        .checks
        .iter()
        .map(|check| &check.name)
        .chain(table.foreign_keys.iter().map(|key| &key.name))
        .map(|name| Name {
            text: name.clone(),
            position: 0,
        })
        .collect()
}

fn unknown(table: &TableDefinition, constraint: &Name, change: ConstraintChange, dialect: Dialect) -> SqlError {
    let name = &constraint.text;
    match dialect {
        Dialect::SqlServer => SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("Constraint '{name}' does not exist."),
        )
        .with_sqlserver_code(4917),
        Dialect::MySql => SqlError::new(
            SqlState::MYSQL_GENERAL,
            format!("Check constraint '{name}' is not found in the table."),
        )
        .with_vendor_code(3821),
        Dialect::Oracle => {
            let (verb, code) = if change.enforced == Some(false) {
                ("disable", 2431)
            } else {
                ("enable", 2430)
            };
            SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!(
                    "cannot {verb} constraint ({}) - no such constraint",
                    crate::lexer::swap_uniform_case(name)
                ),
            )
            .with_oracle_code(code)
        }
        Dialect::PostgreSql | Dialect::Sqlite => return missing_constraint(table, constraint),
    }
    .at(constraint.position)
}

struct Found {
    check: Option<usize>,
    key: Option<usize>,
    not_null: Option<usize>,
}

fn refuse_on_other_kinds(
    table: &TableDefinition,
    constraint: &Name,
    change: ConstraintChange,
    found: &Found,
    dialect: Dialect,
) -> SqlResult<()> {
    let name = &constraint.text;
    let wrong = |message: String| Err(SqlError::new(SqlState::WRONG_OBJECT_TYPE, message).at(constraint.position));
    if dialect == Dialect::PostgreSql {
        let relation = shown(table);
        if change.deferral.is_some() && found.key.is_none() {
            return wrong(format!("constraint \"{name}\" of relation \"{relation}\" is not a foreign key constraint"));
        }
        if change.enforced.is_some() && found.key.is_none() {
            return wrong(format!("cannot alter enforceability of constraint \"{name}\" of relation \"{relation}\""));
        }
        if change.inherited.is_some() && found.not_null.is_none() {
            return wrong(format!("constraint \"{name}\" of relation \"{relation}\" is not a not-null constraint"));
        }
        return Ok(());
    }
    if found.check.is_some() || (found.key.is_some() && dialect != Dialect::MySql) {
        return Ok(());
    }
    match dialect {
        Dialect::SqlServer => Err(SqlError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!(
                "Object '{name}' cannot be disabled or enabled. This action applies only to foreign key and check constraints."
            ),
        )
        .with_sqlserver_code(11415)
        .at(constraint.position)),
        Dialect::Oracle if change.enforced == Some(false) => {
            Err(SqlError::not_supported("disabling a primary key, unique or NOT NULL constraint is not supported yet")
                .at(constraint.position))
        }
        Dialect::Oracle => Ok(()),
        _ => Err(unknown(table, constraint, change, dialect)),
    }
}

fn alter_one(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    constraint: &Name,
    change: ConstraintChange,
    dialect: Dialect,
) -> SqlResult<()> {
    let mut table = current(writer, tables, name)?;
    let own = &constraint.text;
    let found = Found {
        check: table.checks.iter().position(|check| check.name == *own),
        key: table.foreign_keys.iter().position(|key| key.name == *own),
        not_null: table.not_null_column_of(own, dialect),
    };
    let exists = found.check.is_some()
        || found.key.is_some()
        || found.not_null.is_some()
        || table.constraint_name_taken(own);
    if !exists {
        return Err(unknown(&table, constraint, change, dialect));
    }
    refuse_on_other_kinds(&table, constraint, change, &found, dialect)?;
    if let Some(deferral) = change.deferral
        && let Some(key) = found.key.and_then(|at| table.foreign_keys.get_mut(at))
    {
        key.deferrable = deferral.is_deferrable();
        let validated = table.is_validated(own);
        table.set_status(own, validated, deferral == Deferral::InitiallyDeferred);
    }
    if let Some(inherited) = change.inherited
        && let Some(column) = found.not_null
    {
        let validated = table.never_null(column);
        table.mark_not_null(column, None, validated, !inherited);
    }
    if found.check.is_some() || found.key.is_some() {
        let was_enforced = table.is_enforced(own);
        match change.enforced {
            Some(false) if was_enforced => table.set_enforced(own, false),
            Some(true) => {
                if !was_enforced {
                    table.set_enforced(own, true);
                }
                let checks_rows = change.validates && (!was_enforced || dialect != Dialect::PostgreSql);
                if checks_rows && !table.is_validated(own) {
                    constraints::validate_existing(writer, tables, &table, found.check, found.key)?;
                    let deferred = table.is_initially_deferred(own);
                    table.set_status(own, true, deferred);
                }
            }
            _ => {}
        }
    }
    save(writer, &table)
}

/// Gives `column` of the table `name`, which inherits it, the `NOT NULL` constraint of its parent,
/// under the parent's name `given` when the column has none yet.
pub(super) fn take_inherited_not_null(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    name: &str,
    column: &Name,
    given: &str,
    validated: bool,
    dialect: Dialect,
) -> SqlResult<()> {
    let mut table = current(writer, tables, name)?;
    let at = column_index(&table, column, dialect)?;
    let has = table.not_null_name(at).is_some();
    if has && !table.passes_on_not_null(at) {
        return Err(cannot_change_inheritance(&table, at).at(column.position));
    }
    if table.never_null(at) || (has && !validated) {
        return Ok(());
    }
    if validated {
        refuse_nulls(&*writer, &table, at, dialect)?;
    }
    let inherited = (!has && dialect == Dialect::PostgreSql && !table.takes_constraint_name(given, dialect)).then_some(given);
    table.mark_not_null(at, inherited, validated, false);
    save(writer, &table)
}
