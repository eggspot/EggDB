use super::grantors::{GrantChange, GrantTerms, Place, apply};
use super::{
    PUBLIC, Privilege, acl_text, grant_key, missing_role, permission_denied, role_closure,
    stored_role, table_grant_records, table_level_held,
};
use crate::ast::Name;
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::{Relation, TableCache};
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::BTreeSet;

pub(crate) const COLUMN_RECORD_VERSION: u8 = 2;

pub(crate) const COLUMN_PRIVILEGES: [Privilege; 4] = [
    Privilege::Select,
    Privilege::Insert,
    Privilege::Update,
    Privilege::References,
];

pub(crate) const COLUMN_GRANT_SPACE: u8 = 0x16;
pub(crate) const COLUMN_DENY_SPACE: u8 = 0x1F;

fn column_deny_prefix(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(COLUMN_DENY_SPACE);
    key.extend_from_slice(&(table.len() as u32).to_be_bytes());
    key.extend_from_slice(table.as_bytes());
    key
}

fn column_deny_key(table: &str, grantee: &str, column: &str) -> Vec<u8> {
    let mut key = column_deny_prefix(table);
    key.extend_from_slice(grantee.as_bytes());
    key.push(0);
    key.extend_from_slice(column.as_bytes());
    key
}

/// Every stored column denial on `table` (SQL Server's `DENY SELECT (column)`, D1195): the
/// key, the grantee, the column and the denied privileges.
fn column_denials_of(
    reader: &dyn KeyValueRead,
    table: &str,
) -> SqlResult<Vec<(Vec<u8>, String, String, u8)>> {
    let prefix = column_deny_prefix(table);
    let mut found = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(prefix.len()..).unwrap_or_default();
            if let Some((grantee, column)) = split_grantee_and_column(rest)
                && let [COLUMN_RECORD_VERSION, bits] = value
            {
                found.push((
                    key.to_vec(),
                    String::from_utf8_lossy(grantee).into_owned(),
                    String::from_utf8_lossy(column).into_owned(),
                    *bits,
                ));
            }
            Ok(true)
        },
    )?;
    Ok(found)
}

fn denied_columns(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    table: &str,
    privilege: Privilege,
) -> SqlResult<BTreeSet<String>> {
    Ok(column_denials_of(reader, table)?
        .into_iter()
        .filter(|(_, grantee, _, bits)| held.contains(grantee) && bits & privilege.bit() != 0)
        .map(|(_, _, column, _)| column)
        .collect())
}

fn store_column_bits(writer: &mut dyn KeyValueWrite, key: &[u8], bits: u8) -> SqlResult<()> {
    match bits {
        0 => writer.delete(key).map(|_| ()),
        bits => writer.put(key, &[COLUMN_RECORD_VERSION, bits]),
    }
}

/// The privileges `grantee` was granted on one column.
pub(super) fn column_grant_bits(
    reader: &dyn KeyValueRead,
    table: &str,
    grantee: &str,
    column: &str,
) -> SqlResult<u8> {
    column_bits(reader, &column_grant_key(table, grantee, column))
}

pub(super) fn store_column_grant(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    grantee: &str,
    column: &str,
    bits: u8,
) -> SqlResult<()> {
    store_column_bits(writer, &column_grant_key(table, grantee, column), bits)
}

fn column_bits(reader: &dyn KeyValueRead, key: &[u8]) -> SqlResult<u8> {
    match reader.get(key)?.as_deref() {
        Some([COLUMN_RECORD_VERSION, bits]) => Ok(*bits),
        Some(_) => Err(damaged_grant()),
        None => Ok(0),
    }
}

/// SQL Server's `DENY privilege (columns) ON table TO grantees` (D1195): the columns are
/// refused to the grantees whatever else they hold, and the same column grants are removed.
pub(super) fn deny_columns(
    writer: &mut dyn KeyValueWrite,
    columns: &[(Privilege, Vec<Name>)],
    tables: &[Name],
    grantees: &[String],
) -> SqlResult<()> {
    check_column_names(writer, columns, tables)?;
    for table in tables {
        for grantee in grantees {
            if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
                return Err(missing_role(grantee));
            }
            for (privilege, names) in columns {
                for name in names {
                    let key = column_deny_key(&table.text, grantee, &name.text);
                    let denied = column_bits(writer, &key)?;
                    store_column_bits(writer, &key, denied | privilege.bit())?;
                    let grant = column_grant_key(&table.text, grantee, &name.text);
                    let granted = column_bits(writer, &grant)?;
                    store_column_bits(writer, &grant, granted & !privilege.bit())?;
                }
            }
        }
    }
    Ok(())
}

fn check_column_names(
    reader: &dyn KeyValueRead,
    columns: &[(Privilege, Vec<Name>)],
    tables: &[Name],
) -> SqlResult<()> {
    for (privilege, _) in columns {
        if !COLUMN_PRIVILEGES.contains(privilege) {
            return Err(invalid_column_privilege(*privilege));
        }
    }
    for table in tables {
        let Some(existing) = relation_columns(reader, &table.text)? else {
            return Err(SqlError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{}\" does not exist", table.text),
            )
            .at(table.position));
        };
        for (_, names) in columns {
            for name in names {
                if !existing.contains(&name.text) {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_COLUMN,
                        format!(
                            "column \"{}\" of relation \"{}\" does not exist",
                            name.text,
                            crate::schemas::display(&table.text)
                        ),
                    )
                    .at(name.position));
                }
            }
        }
    }
    Ok(())
}

fn column_grant_prefix(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(COLUMN_GRANT_SPACE);
    key.extend_from_slice(&(table.len() as u32).to_be_bytes());
    key.extend_from_slice(table.as_bytes());
    key
}

fn column_grant_key(table: &str, grantee: &str, column: &str) -> Vec<u8> {
    let mut key = column_grant_prefix(table);
    key.extend_from_slice(grantee.as_bytes());
    key.push(0);
    key.extend_from_slice(column.as_bytes());
    key
}

struct ColumnGrantKey<'k> {
    table: &'k [u8],
    grantee: &'k [u8],
    column: &'k [u8],
}

fn split_column_grant_key(rest: &[u8]) -> Option<ColumnGrantKey<'_>> {
    let (length, rest) = rest.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    let (table, rest) = rest.split_at_checked(length)?;
    let (grantee, column) = split_grantee_and_column(rest)?;
    Some(ColumnGrantKey {
        table,
        grantee,
        column,
    })
}

fn split_grantee_and_column(rest: &[u8]) -> Option<(&[u8], &[u8])> {
    let split = rest.iter().position(|byte| *byte == 0)?;
    Some((rest.get(..split)?, rest.get(split + 1..)?))
}

/// The table and the column a stored column grant's key names, or `None` for any other key.
pub(crate) fn column_grant_target(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&space, rest) = key.strip_prefix(NAMESPACE)?.split_first()?;
    if space != COLUMN_GRANT_SPACE {
        return None;
    }
    split_column_grant_key(rest).map(|parts| (parts.table, parts.column))
}

struct StoredColumnGrant {
    key: Vec<u8>,
    grantee: String,
    column: String,
    privileges: u8,
}

fn damaged_grant() -> SqlError {
    crate::encoding::corrupt("grant")
}

fn column_grants_of(reader: &dyn KeyValueRead, table: &str) -> SqlResult<Vec<StoredColumnGrant>> {
    let prefix = column_grant_prefix(table);
    let mut found = Vec::new();
    let mut damaged = false;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(prefix.len()..).unwrap_or_default();
            let Some((grantee, column)) = split_grantee_and_column(rest) else {
                damaged = true;
                return Ok(false);
            };
            let (Ok(grantee), Ok(column), [COLUMN_RECORD_VERSION, privileges]) = (
                std::str::from_utf8(grantee),
                std::str::from_utf8(column),
                value,
            ) else {
                damaged = true;
                return Ok(false);
            };
            found.push(StoredColumnGrant {
                key: key.to_vec(),
                grantee: grantee.to_owned(),
                column: column.to_owned(),
                privileges: *privileges,
            });
            Ok(true)
        },
    )?;
    if damaged {
        return Err(damaged_grant());
    }
    Ok(found)
}

/// The columns of one relation a session may use with one privilege: every column when the
/// session holds the privilege on the whole relation, or only the columns granted one by one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnReach {
    Every,
    Only(BTreeSet<String>),
    EveryBut(BTreeSet<String>),
}

impl ColumnReach {
    pub(crate) fn allows(&self, column: &str) -> bool {
        match self {
            Self::Every => true,
            Self::Only(columns) => columns.contains(column),
            Self::EveryBut(columns) => !columns.contains(column),
        }
    }
}

/// What the session may do with `privilege` on the columns of `table`. Fails with `42501` when
/// it holds the privilege neither on the table nor on any of its columns.
pub(crate) fn column_reach(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    table: &str,
    privilege: Privilege,
) -> SqlResult<ColumnReach> {
    column_privilege_reach(reader, settings.checked_role.as_deref(), table, privilege)?
        .ok_or_else(|| permission_denied(table))
}

/// The columns of `table` that `checked_role` may use with `privilege`, by the rule every
/// statement is checked with: every column for a superuser session (`None`), on temporary
/// tables and when the role holds the privilege on the table, the granted columns otherwise,
/// and `None` when it holds the privilege neither on the table nor on any column.
pub(crate) fn column_privilege_reach(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    table: &str,
    privilege: Privilege,
) -> SqlResult<Option<ColumnReach>> {
    let Some(role) = checked_role else {
        return Ok(Some(ColumnReach::Every));
    };
    if crate::temporary::is_temporary_name(table) {
        return Ok(Some(ColumnReach::Every));
    }
    if super::definer::is_in_ownership_chain(reader, table)? {
        return Ok(Some(ColumnReach::Every));
    }
    let held = role_closure(reader, role)?;
    if super::denied(reader, &held, table, privilege)? {
        return Ok(None);
    }
    let denied = denied_columns(reader, &held, table, privilege)?;
    if table_level_held(reader, &held, table, privilege)? {
        return Ok(Some(match denied.is_empty() {
            true => ColumnReach::Every,
            false => ColumnReach::EveryBut(denied),
        }));
    }
    let granted: BTreeSet<String> = column_grants_of(reader, table)?
        .into_iter()
        .filter(|grant| held.contains(&grant.grantee) && grant.privileges & privilege.bit() != 0)
        .map(|grant| grant.column)
        .filter(|column| !denied.contains(column))
        .collect();
    if granted.is_empty() {
        return Ok(None);
    }
    Ok(Some(ColumnReach::Only(granted)))
}

/// Checks that the session may use `privilege` on each of `columns` of `table`. An empty list
/// passes when the session holds the privilege on the table or on any one of its columns, as
/// `INSERT ... DEFAULT VALUES` and `SELECT count(*)` do on PostgreSQL.
pub(crate) fn check_columns<'c>(
    reader: &dyn KeyValueRead,
    settings: &Settings,
    table: &str,
    privilege: Privilege,
    columns: impl IntoIterator<Item = &'c str>,
) -> SqlResult<()> {
    let reach = column_reach(reader, settings, table, privilege)?;
    for column in columns {
        if !reach.allows(column) {
            return Err(permission_denied(table));
        }
    }
    Ok(())
}

pub(crate) fn relation_columns(
    reader: &dyn KeyValueRead,
    table: &str,
) -> SqlResult<Option<Vec<String>>> {
    let mut cache = TableCache::default();
    Ok(match cache.relation(reader, table)? {
        Some(Relation::Table(definition)) => Some(
            definition
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
        ),
        Some(Relation::View(view)) => Some(
            view.columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
        ),
        None => None,
    })
}

fn invalid_column_privilege(privilege: Privilege) -> SqlError {
    SqlError::new(
        SqlState::INVALID_GRANT_OPERATION,
        format!(
            "invalid privilege type {} for column",
            privilege.keyword().to_ascii_uppercase()
        ),
    )
}

/// One `GRANT` or `REVOKE` of column privileges, as `grantor`.
#[derive(Debug, Clone, Copy)]
pub(super) struct ColumnChange<'a> {
    pub(super) granting: bool,
    pub(super) grant_option: bool,
    pub(super) terms: &'a GrantTerms,
    pub(super) grantor: &'a str,
}

pub(super) fn change_column_privileges(
    writer: &mut dyn KeyValueWrite,
    change: ColumnChange<'_>,
    columns: &[(Privilege, Vec<Name>)],
    table: &Name,
    grantees: &[String],
) -> SqlResult<()> {
    check_column_names(writer, columns, std::slice::from_ref(table))?;
    for grantee in grantees {
        if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
            return Err(missing_role(grantee));
        }
        for (privilege, names) in columns {
            for name in names {
                apply(
                    writer,
                    GrantChange {
                        place: Place::Column(&table.text, &name.text),
                        bits: privilege.bit(),
                        granting: change.granting,
                        grant_option: change.grant_option,
                        grantor: change.grantor,
                        terms: change.terms,
                    },
                    grantee,
                )?;
                let denial = column_deny_key(&table.text, grantee, &name.text);
                let denied = column_bits(writer, &denial)?;
                store_column_bits(writer, &denial, denied & !privilege.bit())?;
            }
        }
    }
    Ok(())
}

/// Takes the privileges `bits` that `grantor` granted `grantee` on single columns of `table` back
/// too, as a `REVOKE` on the whole table does.
pub(super) fn revoke_from_every_column(
    writer: &mut dyn KeyValueWrite,
    change: ColumnChange<'_>,
    table: &str,
    grantee: &str,
    bits: u8,
) -> SqlResult<()> {
    for grant in column_grants_of(writer, table)? {
        if grant.grantee == grantee && grant.privileges & bits != 0 {
            apply(
                writer,
                GrantChange {
                    place: Place::Column(table, &grant.column),
                    bits,
                    granting: false,
                    grant_option: false,
                    grantor: change.grantor,
                    terms: change.terms,
                },
                grantee,
            )?;
        }
    }
    Ok(())
}

/// Removes the column grants on `column` of `table`, when the column is dropped.
pub(crate) fn forget_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    column: &str,
) -> SqlResult<()> {
    for grant in column_grants_of(writer, table)? {
        if grant.column == column {
            writer.delete(&grant.key)?;
        }
    }
    for (key, _, denied, _) in column_denials_of(writer, table)? {
        if denied == column {
            writer.delete(&key)?;
        }
    }
    super::grantors::forget_column(writer, table, column)
}

/// Moves the column grants on `from` of `table` to `to`, when the column is renamed.
pub(crate) fn move_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    if from == to {
        return Ok(());
    }
    forget_column(writer, table, to)?;
    for grant in column_grants_of(writer, table)? {
        if grant.column == from {
            writer.delete(&grant.key)?;
            writer.put(
                &column_grant_key(table, &grant.grantee, to),
                &[COLUMN_RECORD_VERSION, grant.privileges],
            )?;
        }
    }
    for (key, grantee, column, bits) in column_denials_of(writer, table)? {
        if column == from {
            writer.delete(&key)?;
            store_column_bits(writer, &column_deny_key(table, &grantee, to), bits)?;
        }
    }
    super::grantors::move_column(writer, table, from, to)
}

/// Moves every grant on `from`, on the table and on its columns, to `to`, when the table is
/// renamed. The grants of the tables in a schema named like `from` stay where they are.
pub(crate) fn move_table(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    if from == to {
        return Ok(());
    }
    for (grantee, value) in table_grant_records(writer, from)? {
        writer.delete(&grant_key(from, &grantee))?;
        writer.put(&grant_key(to, &grantee), &value)?;
    }
    for grant in column_grants_of(writer, from)? {
        writer.delete(&grant.key)?;
        writer.put(
            &column_grant_key(to, &grant.grantee, &grant.column),
            &[COLUMN_RECORD_VERSION, grant.privileges],
        )?;
    }
    for (key, grantee, column, bits) in column_denials_of(writer, from)? {
        writer.delete(&key)?;
        store_column_bits(writer, &column_deny_key(to, &grantee, &column), bits)?;
    }
    super::grantors::move_relation(writer, from, to)?;
    super::move_table_records(writer, from, to)
}

/// Removes every column grant on `table`, when the table is dropped.
pub(super) fn forget_table_columns(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    crate::store::delete_prefix(writer, &column_deny_prefix(table))?;
    crate::store::delete_prefix(writer, &column_grant_prefix(table))?;
    super::grantors::forget_relation(writer, table)
}

/// One grantee's privileges on one column, as `GRANT ... (column)` stored them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ColumnGrant {
    pub(crate) table: String,
    pub(crate) grantee: String,
    pub(crate) column: String,
    pub(crate) privileges: u8,
    pub(crate) grantable: u8,
    /// Who granted it; empty for the table's owner.
    pub(crate) grantor: String,
}

impl ColumnGrant {
    /// The grant in PostgreSQL's `aclitem` text form, as `pg_attribute.attacl` lists it.
    pub(crate) fn acl_item(&self, owner: &str) -> String {
        let grantor = match self.grantor.is_empty() {
            true => owner,
            false => &self.grantor,
        };
        acl_text(&self.grantee, self.privileges, self.grantable, grantor)
    }

    pub(crate) fn holds(&self, privilege: Privilege) -> bool {
        self.privileges & privilege.bit() != 0
    }
}

/// Every stored column grant, in table, grantee, column and then grantor order.
pub(crate) fn every_column_grant(reader: &dyn KeyValueRead) -> SqlResult<Vec<ColumnGrant>> {
    let mut listed = Vec::new();
    for grant in every_column_record(reader, COLUMN_GRANT_SPACE)? {
        let place = Place::Column(&grant.table, &grant.column);
        for source in super::grantors::sources(reader, place, &grant.grantee)? {
            listed.push(ColumnGrant {
                privileges: source.held,
                grantable: source.grantable,
                grantor: source.grantor,
                ..grant.clone()
            });
        }
    }
    Ok(listed)
}

/// Every stored column denial (SQL Server's `DENY`), its `privileges` the denied ones.
pub(crate) fn every_column_denial(reader: &dyn KeyValueRead) -> SqlResult<Vec<ColumnGrant>> {
    every_column_record(reader, COLUMN_DENY_SPACE)
}

fn every_column_record(reader: &dyn KeyValueRead, space: u8) -> SqlResult<Vec<ColumnGrant>> {
    let mut prefix = NAMESPACE.to_vec();
    prefix.push(space);
    let mut grants = Vec::new();
    let mut damaged = false;
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(prefix.len()..).unwrap_or_default();
            let (Some(parts), [COLUMN_RECORD_VERSION, held]) =
                (split_column_grant_key(rest), value)
            else {
                damaged = true;
                return Ok(false);
            };
            grants.push(ColumnGrant {
                table: String::from_utf8_lossy(parts.table).into_owned(),
                grantee: String::from_utf8_lossy(parts.grantee).into_owned(),
                column: String::from_utf8_lossy(parts.column).into_owned(),
                privileges: *held,
                grantable: 0,
                grantor: String::new(),
            });
            Ok(true)
        },
    )?;
    if damaged {
        return Err(damaged_grant());
    }
    Ok(grants)
}

#[cfg(test)]
mod tests;
