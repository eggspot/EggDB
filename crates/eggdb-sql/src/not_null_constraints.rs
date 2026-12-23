//! `NOT NULL` as a constraint with a name, as PostgreSQL has had it since version 18.
//!
//! Every column that refuses NULLs has one. Its name is `<table>_<column>_not_null` and is not
//! stored, unless another was given, or the constraint is `NO INHERIT` or `NOT VALID`: then a
//! [`ConstraintStatus`] of the table names the column.

use crate::ast::{ConstraintKind, ConstraintSpec, Name};
use crate::dialect::Dialect;
use crate::encoding::{ConstraintStatus, TableDefinition};
use crate::error::{SqlError, SqlResult, SqlState};

impl TableDefinition {
    fn not_null_status(&self, column: &str) -> Option<&ConstraintStatus> {
        self.constraint_statuses
            .iter()
            .find(|status| status.not_null_column.as_deref() == Some(column))
    }

    fn default_not_null_name(&self, column: &str) -> String {
        format!("{}_{column}_not_null", crate::schemas::base_name(&self.name))
    }

    /// The name of the `NOT NULL` constraint of the column at `column`, when it has one.
    pub(crate) fn not_null_name(&self, column: usize) -> Option<String> {
        let found = self.columns.get(column).filter(|found| found.not_null)?;
        Some(match self.not_null_status(&found.name) {
            Some(status) => status.name.clone(),
            None => self.default_not_null_name(&found.name),
        })
    }

    /// The name a statement gave the `NOT NULL` constraint of the column at `column`.
    pub(crate) fn given_not_null_name(&self, column: usize) -> Option<&str> {
        let found = self.columns.get(column)?;
        self.not_null_status(&found.name)
            .map(|status| status.name.as_str())
            .filter(|name| *name != self.default_not_null_name(&found.name))
    }

    /// The column whose `NOT NULL` constraint is `name`. Only PostgreSQL knows the names no
    /// statement gave.
    pub(crate) fn not_null_column_of(&self, name: &str, dialect: Dialect) -> Option<usize> {
        let other = self.checks.iter().any(|check| check.name == name)
            || self.foreign_keys.iter().any(|key| key.name == name)
            || self.indexes.iter().any(|index| index.name == name);
        if other {
            return None;
        }
        (0..self.columns.len()).find(|&column| match dialect {
            Dialect::PostgreSql => self.not_null_name(column).as_deref() == Some(name),
            Dialect::Oracle => {
                self.given_not_null_name(column) == Some(name)
                    || crate::oracle_dictionary::not_null_constraint_column(self, name) == Some(column)
            }
            _ => self.given_not_null_name(column) == Some(name),
        })
    }

    /// Whether a new constraint can't be called `name`.
    pub(crate) fn takes_constraint_name(&self, name: &str, dialect: Dialect) -> bool {
        self.constraint_name_taken(name) || self.not_null_column_of(name, dialect).is_some()
    }

    /// Whether no row holds NULL in the column at `column`: it is `NOT NULL`, and the rows from
    /// before it was have been checked.
    pub(crate) fn never_null(&self, column: usize) -> bool {
        self.columns
            .get(column)
            .is_some_and(|found| found.not_null && self.not_null_status(&found.name).is_none_or(|status| status.validated))
    }

    /// Whether the tables that inherit the column at `column` also refuse NULLs in it.
    pub(crate) fn passes_on_not_null(&self, column: usize) -> bool {
        self.columns
            .get(column)
            .is_some_and(|found| found.not_null && self.not_null_status(&found.name).is_none_or(|status| !status.no_inherit))
    }

    /// Makes the column at `column` refuse NULLs, under `name` or, without one, the name it has or
    /// one made up for it.
    pub(crate) fn mark_not_null(&mut self, column: usize, name: Option<&str>, validated: bool, no_inherit: bool) {
        let Some(found) = self.columns.get_mut(column) else {
            return;
        };
        let had = std::mem::replace(&mut found.not_null, true);
        let column = found.name.clone();
        let known = self.not_null_status(&column).map(|status| status.name.clone());
        self.constraint_statuses
            .retain(|status| status.not_null_column.as_deref() != Some(column.as_str()));
        let default = self.default_not_null_name(&column);
        let name = match (name, known) {
            (Some(name), _) => name.to_owned(),
            (None, Some(known)) => known,
            (None, None) if had => default.clone(),
            (None, None) => crate::constraints::generated_name(self, default.clone()),
        };
        if name == default && validated && !no_inherit {
            return;
        }
        self.replace_status(ConstraintStatus {
            validated,
            no_inherit,
            not_null_column: Some(column),
            ..ConstraintStatus::of(name)
        });
    }

    /// Lets the column at `column` hold NULLs, and forgets the constraint that kept them out.
    pub(crate) fn allow_null(&mut self, column: usize) {
        if let Some(found) = self.columns.get_mut(column) {
            found.not_null = false;
            let column = found.name.clone();
            self.constraint_statuses
                .retain(|status| status.not_null_column.as_deref() != Some(column.as_str()));
        }
    }

    /// Stores the `NOT NULL` constraints' names that follow from the table's or a column's, so that
    /// they stay when it is renamed. `column` is the one renamed, all of them when `None`.
    pub(crate) fn keep_not_null_names(&mut self, column: Option<usize>) {
        for at in 0..self.columns.len() {
            if column.is_some_and(|only| only != at) {
                continue;
            }
            let (Some(name), Some(found)) = (self.not_null_name(at), self.columns.get(at)) else {
                continue;
            };
            if self.not_null_status(&found.name).is_none() {
                let status = ConstraintStatus {
                    not_null_column: Some(found.name.clone()),
                    ..ConstraintStatus::of(name)
                };
                self.replace_status(status);
            }
        }
    }

    /// The definition that takes the rows the table has: NULLs are fine where a `NOT VALID`
    /// constraint only refuses new ones.
    pub(crate) fn with_unchecked_nulls(&self) -> Self {
        let mut accepting = self.clone();
        for (at, column) in accepting.columns.iter_mut().enumerate() {
            column.not_null = self.never_null(at);
        }
        accepting
    }

    /// The name the `NOT NULL` constraint of the column at `column` has, or gets when it is added.
    pub(crate) fn next_not_null_name(&self, column: usize) -> String {
        self.not_null_name(column).unwrap_or_else(|| {
            let name = self.columns.get(column).map_or("", |found| found.name.as_str());
            crate::constraints::generated_name(self, self.default_not_null_name(name))
        })
    }

    pub(crate) fn rename_not_null_column(&mut self, from: &str, to: &str) {
        for status in &mut self.constraint_statuses {
            if status.not_null_column.as_deref() == Some(from) {
                status.not_null_column = Some(to.to_owned());
            }
        }
    }
}

/// The constraint that gives the column at `column` of another table the `NOT NULL` constraint it
/// has in `table`, name and all; `None` when it has none, or outside PostgreSQL's dialect.
pub(crate) fn copied(table: &TableDefinition, column: usize, position: usize) -> Option<ConstraintSpec> {
    if crate::constraints::current_dialect() != Dialect::PostgreSql {
        return None;
    }
    let name = table.not_null_name(column)?;
    let on = Name {
        text: table.columns.get(column)?.name.clone(),
        position,
    };
    Some(named(&name, on, !table.passes_on_not_null(column)))
}

/// `CONSTRAINT name NOT NULL column [NO INHERIT]`.
pub(crate) fn named(name: &str, column: Name, no_inherit: bool) -> ConstraintSpec {
    let position = column.position;
    ConstraintSpec {
        name: Some(Name {
            text: name.to_owned(),
            position,
        }),
        kind: ConstraintKind::NotNull(column.clone()),
        position,
        column: Some(column),
        using_index: None,
        not_valid: false,
        no_inherit,
        not_enforced: false,
        without_overlaps: false,
        nulls_not_distinct: false,
        included: Vec::new(),
        deferral: crate::index_expressions::Deferral::default(),
    }
}

/// The column `spec` keeps free of NULLs, when it is a `NOT NULL` constraint.
pub(crate) fn column_of(spec: &ConstraintSpec) -> Option<&Name> {
    match &spec.kind {
        ConstraintKind::NotNull(column) => Some(column),
        _ => None,
    }
}

fn syntax(message: String, position: usize) -> SqlError {
    SqlError::new(SqlState::SYNTAX_ERROR, message).at(position)
}

/// Gives a table that is being created the `NOT NULL` constraint `spec` on `column`.
pub(crate) fn define(
    table: &mut TableDefinition,
    spec: &ConstraintSpec,
    column: &Name,
    dialect: Dialect,
) -> SqlResult<()> {
    let Some(at) = table.column_index(&column.text) else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_COLUMN,
            format!(
                "column \"{}\" of relation \"{}\" does not exist",
                column.text,
                crate::schemas::base_name(&table.name)
            ),
        )
        .at(column.position));
    };
    let in_key = table.primary_key.contains(&at) || table.primary_index().is_some_and(|key| key.columns.contains(&at));
    if spec.no_inherit && in_key {
        return Err(syntax(
            format!("conflicting NO INHERIT declaration for not-null constraint on column \"{}\"", column.text),
            spec.position,
        ));
    }
    if let Some(known) = table.not_null_status(&column.text) {
        if known.no_inherit != spec.no_inherit {
            return Err(syntax(
                format!("conflicting NO INHERIT declarations for not-null constraints on column \"{}\"", column.text),
                spec.position,
            ));
        }
        match &spec.name {
            Some(given) if given.text != known.name => {
                return Err(syntax(
                    format!("conflicting not-null constraint names \"{}\" and \"{}\"", known.name, given.text),
                    given.position,
                ));
            }
            _ => return Ok(()),
        }
    }
    if let Some(given) = &spec.name {
        crate::constraints::check_identifier(given)?;
        let own = table.not_null_name(at);
        if own.as_deref() != Some(given.text.as_str()) && table.takes_constraint_name(&given.text, dialect) {
            return Err(crate::constraints::duplicate_constraint(table, &given.text, dialect).at(given.position));
        }
    }
    table.mark_not_null(at, spec.name.as_ref().map(|given| given.text.as_str()), true, spec.no_inherit);
    Ok(())
}

/// Refuses a primary key over a column whose `NOT NULL` constraint doesn't hold for every row, here
/// or in the tables that inherit it.
pub(crate) fn refuse_in_primary_key(table: &TableDefinition, column: usize) -> SqlResult<()> {
    let Some(found) = table.columns.get(column).filter(|found| found.not_null) else {
        return Ok(());
    };
    let (marked, hint) = if !table.passes_on_not_null(column) {
        (
            "NO INHERIT",
            "You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.",
        )
    } else if !table.never_null(column) {
        (
            "NOT VALID",
            "You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.",
        )
    } else {
        return Ok(());
    };
    Err(SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("cannot create primary key on column \"{}\"", found.name),
    )
    .with_detail(format!(
        "The constraint \"{}\" on column \"{}\" of table \"{}\", marked {marked}, is incompatible with a primary key.",
        table.not_null_name(column).unwrap_or_default(),
        found.name,
        crate::schemas::base_name(&table.name)
    ))
    .with_hint(hint))
}
