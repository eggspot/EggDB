use super::{PUBLIC, RECORD_VERSION, missing_role, role_closure, stored_role};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::BTreeSet;

pub(crate) const OBJECT_GRANT_SPACE: u8 = 0x1D;

/// The objects other than tables that `GRANT` stores privileges on (D1190).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectKind {
    Schema,
    Type,
    Parameter,
    Tablespace,
    Routine,
    Sequence,
}

impl ObjectKind {
    const ALL: [Self; 6] = [
        Self::Schema,
        Self::Type,
        Self::Parameter,
        Self::Tablespace,
        Self::Routine,
        Self::Sequence,
    ];

    fn byte(self) -> u8 {
        match self {
            Self::Schema => 1,
            Self::Type => 2,
            Self::Parameter => 3,
            Self::Tablespace => 4,
            Self::Routine => 5,
            Self::Sequence => 6,
        }
    }

    /// The privileges this kind of object takes, as PostgreSQL lists them.
    pub(crate) fn privileges(self) -> &'static [ObjectPrivilege] {
        match self {
            Self::Schema => &[ObjectPrivilege::Usage, ObjectPrivilege::Create],
            Self::Type => &[ObjectPrivilege::Usage],
            Self::Parameter => &[ObjectPrivilege::Set, ObjectPrivilege::AlterSystem],
            Self::Tablespace => &[ObjectPrivilege::Create],
            Self::Routine => &[ObjectPrivilege::Execute],
            Self::Sequence => &[ObjectPrivilege::Usage, ObjectPrivilege::Select, ObjectPrivilege::Update],
        }
    }

    /// Its word in `GRANT ... ON <word>`.
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Schema => "schema",
            Self::Type => "type",
            Self::Parameter => "parameter",
            Self::Tablespace => "tablespace",
            Self::Routine => "function",
            Self::Sequence => "sequence",
        }
    }
}

/// A privilege on a schema, a type, a parameter or a tablespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectPrivilege {
    Usage,
    Create,
    Set,
    AlterSystem,
    Execute,
    Select,
    Update,
}

impl ObjectPrivilege {
    pub(crate) fn bit(self) -> u8 {
        match self {
            Self::Usage => 1,
            Self::Create => 2,
            Self::Set => 4,
            Self::AlterSystem => 8,
            Self::Execute => 16,
            Self::Select => 32,
            Self::Update => 64,
        }
    }

    /// Its name in error messages: `USAGE`, `ALTER SYSTEM`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Usage => "USAGE",
            Self::Create => "CREATE",
            Self::Set => "SET",
            Self::AlterSystem => "ALTER SYSTEM",
            Self::Execute => "EXECUTE",
            Self::Select => "SELECT",
            Self::Update => "UPDATE",
        }
    }
}

/// One stored grant on an object: who holds which privileges, and which of them they may grant
/// on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectGrant {
    pub(crate) grantee: String,
    pub(crate) privileges: u8,
    pub(crate) grantable: u8,
}

fn prefix(kind: ObjectKind, object: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(OBJECT_GRANT_SPACE);
    key.push(kind.byte());
    key.extend_from_slice(object.as_bytes());
    key.push(0);
    key
}

fn key(kind: ObjectKind, object: &str, grantee: &str) -> Vec<u8> {
    let mut key = prefix(kind, object);
    key.extend_from_slice(grantee.as_bytes());
    key
}

fn read(reader: &dyn KeyValueRead, key: &[u8]) -> SqlResult<(u8, u8)> {
    match reader.get(key)?.as_deref() {
        Some([RECORD_VERSION, held, grantable]) => Ok((*held, *grantable)),
        Some(_) => Err(crate::encoding::corrupt("object grant")),
        None => Ok((0, 0)),
    }
}

/// What a `GRANT` or `REVOKE` on objects asks for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ObjectChange<'a> {
    pub(crate) granting: bool,
    pub(crate) grant_option: bool,
    pub(crate) kind: ObjectKind,
    pub(crate) privileges: &'a [ObjectPrivilege],
    pub(crate) objects: &'a [String],
    pub(crate) grantees: &'a [String],
}

/// Stores `change`: the privileges granted (with the right to grant them on when
/// `grant_option`), revoked, or only that right revoked (`REVOKE GRANT OPTION FOR`).
pub(crate) fn change(writer: &mut dyn KeyValueWrite, change: &ObjectChange<'_>) -> SqlResult<()> {
    let bits = change
        .privileges
        .iter()
        .fold(0u8, |bits, privilege| bits | privilege.bit());
    for privilege in change.privileges {
        if !change.kind.privileges().contains(privilege) {
            return Err(SqlError::new(
                SqlState::INVALID_GRANT_OPERATION,
                format!(
                    "invalid privilege type {} for {}",
                    privilege.name(),
                    change.kind.keyword()
                ),
            ));
        }
    }
    for object in change.objects {
        if change.kind == ObjectKind::Schema && !crate::schemas::schema_exists(writer, object)? {
            return Err(SqlError::new(
                SqlState::INVALID_SCHEMA_NAME,
                format!("schema \"{object}\" does not exist"),
            ));
        }
        if change.kind == ObjectKind::Sequence && crate::sequences::read(writer, object)?.is_none() {
            return Err(SqlError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{}\" does not exist", crate::schemas::display(object)),
            ));
        }
        for grantee in change.grantees {
            if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
                return Err(missing_role(grantee));
            }
            let key = key(change.kind, object, grantee);
            let (held, grantable) = read(writer, &key)?;
            let (held, grantable) = match (change.granting, change.grant_option) {
                (true, true) => (held | bits, grantable | bits),
                (true, false) => (held | bits, grantable),
                (false, true) => (held, grantable & !bits),
                (false, false) => (held & !bits, grantable & !bits),
            };
            let keeps_revoked_default = held == 0 && public_holds_by_default(change.kind, grantee);
            match held {
                0 if !keeps_revoked_default => writer.delete(&key)?,
                _ => writer.put(&key, &[RECORD_VERSION, held, grantable & held])?,
            }
        }
    }
    Ok(())
}

/// Whether `PUBLIC` holds `EXECUTE` on routines before any grant, as in PostgreSQL (D1312): a
/// revoke from `PUBLIC` is then kept as a record holding nothing, so the default stays gone.
fn public_holds_by_default(kind: ObjectKind, grantee: &str) -> bool {
    kind == ObjectKind::Routine && grantee == PUBLIC
}

fn read_held(reader: &dyn KeyValueRead, kind: ObjectKind, object: &str, grantee: &str) -> SqlResult<(u8, u8)> {
    let key = key(kind, object, grantee);
    if public_holds_by_default(kind, grantee) && reader.get(&key)?.is_none() {
        return Ok((ObjectPrivilege::Execute.bit(), 0));
    }
    read(reader, &key)
}

/// Every stored grant on an object other than a table, by kind, object and then grantee.
pub(crate) fn every_object_grant(reader: &dyn KeyValueRead) -> SqlResult<Vec<(ObjectKind, String, ObjectGrant)>> {
    let mut start = NAMESPACE.to_vec();
    start.push(OBJECT_GRANT_SPACE);
    let corrupt = || crate::encoding::corrupt("object grant");
    let mut grants = Vec::new();
    reader.scan(&start, &prefix_end(&start), ScanDirection::Forward, &mut |key, value| {
        let (kind, rest) = key.get(start.len()..).and_then(<[u8]>::split_first).ok_or_else(corrupt)?;
        let kind = ObjectKind::ALL.into_iter().find(|known| known.byte() == *kind).ok_or_else(corrupt)?;
        let split = rest.iter().rposition(|byte| *byte == 0).ok_or_else(corrupt)?;
        let [RECORD_VERSION, held, grantable] = value else {
            return Err(corrupt());
        };
        grants.push((
            kind,
            String::from_utf8_lossy(&rest[..split]).into_owned(),
            ObjectGrant {
                grantee: String::from_utf8_lossy(&rest[split + 1..]).into_owned(),
                privileges: *held,
                grantable: *grantable,
            },
        ));
        Ok(true)
    })?;
    Ok(grants)
}

/// Every grant stored on `object`, in grantee order.
pub(crate) fn grants_on(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    object: &str,
) -> SqlResult<Vec<ObjectGrant>> {
    let prefix = prefix(kind, object);
    let mut grants = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let grantee = key.get(prefix.len()..).unwrap_or_default();
            if let (Ok(grantee), [RECORD_VERSION, held, grantable]) =
                (std::str::from_utf8(grantee), value)
                && !grantee.contains('\0')
            {
                grants.push(ObjectGrant {
                    grantee: grantee.to_owned(),
                    privileges: *held,
                    grantable: *grantable,
                });
            }
            Ok(true)
        },
    )?;
    Ok(grants)
}

/// Whether `role`, a role it belongs to, or `PUBLIC` holds `privilege` on `object` (with the
/// right to grant it on, when `with_option`).
pub(crate) fn holds(
    reader: &dyn KeyValueRead,
    role: &str,
    kind: ObjectKind,
    object: &str,
    privilege: ObjectPrivilege,
    with_option: bool,
) -> SqlResult<bool> {
    let held: BTreeSet<String> = role_closure(reader, role)?;
    for member in &held {
        let (privileges, grantable) = read_held(reader, kind, object, member)?;
        let bits = if with_option { grantable } else { privileges };
        if bits & privilege.bit() != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Checks that `checked_role` may run `routine` (D1312): always for a superuser session, else
/// when the role, a role it belongs to or `PUBLIC` holds `EXECUTE` on it, `PUBLIC` holding it
/// until it is revoked.
pub(crate) fn check_execute(reader: &dyn KeyValueRead, checked_role: Option<&str>, routine: &str) -> SqlResult<()> {
    let Some(role) = checked_role else {
        return Ok(());
    };
    let schema = crate::schemas::schema_of(routine);
    let object = format!("{schema}.{}", crate::schemas::base_name(routine));
    if holds(reader, role, ObjectKind::Routine, &object, ObjectPrivilege::Execute, false)? {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {}", crate::schemas::base_name(routine)),
    ))
}

/// The privileges on sequence `sequence` that a role whose role closure is `held` may use,
/// as `ObjectPrivilege` bits (D1310): all of them when one of the roles owns the table the
/// sequence belongs to (`OWNED BY`, as a `serial` column's sequence does), else those granted
/// to one of them or to `PUBLIC`.
pub(crate) fn sequence_privileges(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    sequence: &str,
    owning_table: Option<&str>,
) -> SqlResult<u8> {
    if let Some(table) = owning_table
        && super::owner_of(reader, table)?.is_some_and(|owner| held.contains(&owner))
    {
        return Ok(ObjectKind::Sequence
            .privileges()
            .iter()
            .fold(0, |bits, privilege| bits | privilege.bit()));
    }
    let mut bits = 0u8;
    for member in held {
        bits |= read(reader, &key(ObjectKind::Sequence, sequence, member))?.0;
    }
    Ok(bits)
}

/// Forgets every grant on `object`: when it is dropped, so one made later under its name starts
/// with none.
pub(crate) fn forget(writer: &mut dyn KeyValueWrite, kind: ObjectKind, object: &str) -> SqlResult<()> {
    let prefix = prefix(kind, object);
    let mut keys = Vec::new();
    writer.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, _| {
            keys.push(key.to_vec());
            Ok(true)
        },
    )?;
    for key in keys {
        writer.delete(&key)?;
    }
    Ok(())
}
