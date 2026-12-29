use super::grantors::{GrantChange, GrantTerms, Place, apply};
use super::{PUBLIC, RECORD_VERSION, missing_role, role_closure, stored_role};
use crate::dialect::Dialect;
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::routines::RoutineDefinition;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::BTreeSet;

pub(crate) const OBJECT_GRANT_SPACE: u8 = 0x1D;

/// The objects that have an owner and that `GRANT` stores privileges on (D1190). The privileges on
/// relations are kept apart, as [`super::Privilege`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectKind {
    Relation,
    Database,
    Schema,
    Type,
    Parameter,
    Tablespace,
    Routine,
    Sequence,
}

impl ObjectKind {
    const ALL: [Self; 8] = [
        Self::Relation,
        Self::Database,
        Self::Schema,
        Self::Type,
        Self::Parameter,
        Self::Tablespace,
        Self::Routine,
        Self::Sequence,
    ];

    pub(super) fn of_byte(byte: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|known| known.byte() == byte)
    }

    pub(super) fn byte(self) -> u8 {
        match self {
            Self::Relation => 0,
            Self::Database => 7,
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
            Self::Relation => &[],
            Self::Database => &[
                ObjectPrivilege::Create,
                ObjectPrivilege::Connect,
                ObjectPrivilege::Temporary,
            ],
            Self::Schema => &[ObjectPrivilege::Usage, ObjectPrivilege::Create],
            Self::Type => &[ObjectPrivilege::Usage],
            Self::Parameter => &[ObjectPrivilege::Set, ObjectPrivilege::AlterSystem],
            Self::Tablespace => &[ObjectPrivilege::Create],
            Self::Routine => &[ObjectPrivilege::Execute],
            Self::Sequence => &[
                ObjectPrivilege::Usage,
                ObjectPrivilege::Select,
                ObjectPrivilege::Update,
            ],
        }
    }

    /// Its word in `GRANT ... ON <word>`.
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Relation => "table",
            Self::Database => "database",
            Self::Schema => "schema",
            Self::Type => "type",
            Self::Parameter => "parameter",
            Self::Tablespace => "tablespace",
            Self::Routine => "function",
            Self::Sequence => "sequence",
        }
    }
}

/// A privilege on an object other than a relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectPrivilege {
    Usage,
    Create,
    Set,
    AlterSystem,
    Execute,
    Select,
    Update,
    Connect,
    Temporary,
}

impl ObjectPrivilege {
    pub(crate) fn bit(self) -> u8 {
        match self {
            Self::Usage | Self::Temporary => 1,
            Self::Create => 2,
            Self::Set => 4,
            Self::AlterSystem => 8,
            Self::Execute => 16,
            Self::Select => 32,
            Self::Update => 64,
            Self::Connect => 128,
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
            Self::Connect => "CONNECT",
            Self::Temporary => "TEMPORARY",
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
    /// Who granted it; empty for the owner.
    pub(crate) grantor: String,
}

/// The name an object's grants and owner are stored under: a routine's with its schema always
/// written, any other's its internal name.
pub(crate) fn stored_name(kind: ObjectKind, internal: &str) -> String {
    match kind {
        ObjectKind::Routine => format!(
            "{}.{}",
            crate::schemas::schema_of(internal),
            crate::schemas::base_name(internal)
        ),
        _ => internal.to_owned(),
    }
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

/// What a `GRANT` or `REVOKE` on objects asks for, their names already stored names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ObjectChange<'a> {
    pub(crate) granting: bool,
    pub(crate) grant_option: bool,
    pub(crate) terms: &'a GrantTerms,
    pub(crate) grantor: &'a str,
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
        if change.kind == ObjectKind::Sequence && crate::sequences::read(writer, object)?.is_none()
        {
            return Err(SqlError::new(
                SqlState::UNDEFINED_TABLE,
                format!(
                    "relation \"{}\" does not exist",
                    crate::schemas::display(object)
                ),
            ));
        }
        for grantee in change.grantees {
            if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
                return Err(missing_role(grantee));
            }
            apply(
                writer,
                GrantChange {
                    place: Place::Object(change.kind, object),
                    bits,
                    granting: change.granting,
                    grant_option: change.grant_option,
                    grantor: change.grantor,
                    terms: change.terms,
                },
                grantee,
            )?;
        }
    }
    Ok(())
}

/// What a grantee holds before any grant: `PUBLIC` holds `EXECUTE` on routines, and `CONNECT` and
/// `TEMPORARY` on databases, as in PostgreSQL (D1312). A revoke from `PUBLIC` is then kept as a
/// record holding nothing, so the default stays gone.
fn held_by_default(kind: ObjectKind, grantee: &str) -> u8 {
    match kind {
        ObjectKind::Routine if grantee == PUBLIC => ObjectPrivilege::Execute.bit(),
        ObjectKind::Database if grantee == PUBLIC => {
            ObjectPrivilege::Connect.bit() | ObjectPrivilege::Temporary.bit()
        }
        _ => 0,
    }
}

/// What `grantee` holds on an object, and which of it it may grant on.
pub(super) fn object_grant_bits(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    object: &str,
    grantee: &str,
) -> SqlResult<(u8, u8)> {
    read_held(reader, kind, object, grantee)
}

pub(super) fn store_object_grant(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    object: &str,
    grantee: &str,
    held: u8,
    grantable: u8,
) -> SqlResult<()> {
    let key = key(kind, object, grantee);
    if held == 0 && held_by_default(kind, grantee) == 0 {
        return writer.delete(&key).map(|_| ());
    }
    writer.put(&key, &[RECORD_VERSION, held, grantable & held])
}

fn read_held(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    object: &str,
    grantee: &str,
) -> SqlResult<(u8, u8)> {
    let key = key(kind, object, grantee);
    let default = held_by_default(kind, grantee);
    if default != 0 && reader.get(&key)?.is_none() {
        return Ok((default, 0));
    }
    read(reader, &key)
}

/// `grant` as one entry per role that granted a part of it. A grant that takes a default away has
/// one entry, holding nothing.
fn by_grantor(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    object: &str,
    grant: ObjectGrant,
) -> SqlResult<Vec<ObjectGrant>> {
    let given = super::grantors::sources(reader, Place::Object(kind, object), &grant.grantee)?;
    if grant.privileges == 0 || given.is_empty() {
        return Ok(vec![grant]);
    }
    Ok(given
        .into_iter()
        .filter(|source| source.held != 0)
        .map(|source| ObjectGrant {
            grantee: grant.grantee.clone(),
            privileges: source.held,
            grantable: source.grantable,
            grantor: source.grantor,
        })
        .collect())
}

/// Every stored grant on an object other than a table, by kind, object, grantee and then grantor.
pub(crate) fn every_object_grant(
    reader: &dyn KeyValueRead,
) -> SqlResult<Vec<(ObjectKind, String, ObjectGrant)>> {
    let mut start = NAMESPACE.to_vec();
    start.push(OBJECT_GRANT_SPACE);
    let corrupt = || crate::encoding::corrupt("object grant");
    let mut grants = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            let (kind, rest) = key
                .get(start.len()..)
                .and_then(<[u8]>::split_first)
                .ok_or_else(corrupt)?;
            let kind = ObjectKind::of_byte(*kind).ok_or_else(corrupt)?;
            let split = rest
                .iter()
                .rposition(|byte| *byte == 0)
                .ok_or_else(corrupt)?;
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
                    grantor: String::new(),
                },
            ));
            Ok(true)
        },
    )?;
    let mut listed = Vec::with_capacity(grants.len());
    for (kind, object, grant) in grants {
        for grant in by_grantor(reader, kind, &object, grant)? {
            listed.push((kind, object.clone(), grant));
        }
    }
    Ok(listed)
}

/// Every grant stored on `object`, in grantee and then grantor order.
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
                    grantor: String::new(),
                });
            }
            Ok(true)
        },
    )?;
    let mut listed = Vec::with_capacity(grants.len());
    for grant in grants {
        listed.extend(by_grantor(reader, kind, object, grant)?);
    }
    Ok(listed)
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

fn routine_name(definition: &RoutineDefinition) -> String {
    stored_name(ObjectKind::Routine, super::definer::owned_name(definition))
}

/// Whether `role`, a role it belongs to or `PUBLIC` was granted `EXECUTE` on the routine, which
/// PostgreSQL's default for `PUBLIC` is not.
pub(super) fn holds_granted_execute(
    reader: &dyn KeyValueRead,
    role: &str,
    definition: &RoutineDefinition,
) -> SqlResult<bool> {
    let object = routine_name(definition);
    let schema = crate::schemas::schema_of(super::definer::owned_name(definition));
    let wide = [super::wide_name(schema), super::wide_name("")];
    for member in &role_closure(reader, role)? {
        for object in std::iter::once(&object).chain(&wide) {
            let (held, _) = read(reader, &key(ObjectKind::Routine, object, member))?;
            if held & ObjectPrivilege::Execute.bit() != 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Checks that `checked_role` may run a routine (D1312): always for a superuser session and the
/// routine's owner, else when the role, a role it belongs to or `PUBLIC` holds `EXECUTE` on it.
/// `PUBLIC` holds it until it is revoked, except on a routine of another dialect that runs with
/// its owner's rights: MySQL, Oracle and SQL Server let nobody run those without a grant.
pub(crate) fn check_execute(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    definition: &RoutineDefinition,
) -> SqlResult<()> {
    let Some(role) = checked_role else {
        return Ok(());
    };
    let owned = super::definer::owned_name(definition);
    let by_default = definition.dialect == Dialect::PostgreSql || !definition.security_definer;
    if holds_granted_execute(reader, role, definition)?
        || super::owns_object(
            reader,
            &role_closure(reader, role)?,
            ObjectKind::Routine,
            owned,
        )?
        || (by_default
            && holds(
                reader,
                role,
                ObjectKind::Routine,
                &stored_name(ObjectKind::Routine, owned),
                ObjectPrivilege::Execute,
                false,
            )?)
    {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!(
            "permission denied for {} {}",
            definition.kind.noun(),
            crate::schemas::base_name(&definition.name)
        ),
    ))
}

/// The privileges on sequence `sequence` that a role whose role closure is `held` may use,
/// as `ObjectPrivilege` bits (D1310): all of them when one of the roles owns the sequence or the
/// table it belongs to (`OWNED BY`, as a `serial` column's sequence does), else those granted
/// to one of them or to `PUBLIC`.
pub(crate) fn sequence_privileges(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    sequence: &str,
    owning_table: Option<&str>,
) -> SqlResult<u8> {
    let mut is_owned = super::owned_by(reader, held, sequence)?;
    if let Some(table) = owning_table {
        is_owned = is_owned || super::owned_by(reader, held, table)?;
    }
    if is_owned {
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

/// Forgets every grant on object `internal`: when it is dropped, so one made later under its name
/// starts with none.
pub(crate) fn forget(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    internal: &str,
) -> SqlResult<()> {
    let object = stored_name(kind, internal);
    crate::store::delete_prefix(writer, &prefix(kind, &object))?;
    super::grantors::forget_object(writer, kind, &object)
}

/// Moves every grant on object `from` to its new name.
pub(super) fn rename(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    let (from, to) = (stored_name(kind, from), stored_name(kind, to));
    let old = prefix(kind, &from);
    let mut moved = Vec::new();
    writer.scan(
        &old,
        &prefix_end(&old),
        ScanDirection::Forward,
        &mut |key, value| {
            moved.push((key.to_vec(), value.to_vec()));
            Ok(true)
        },
    )?;
    for (key, value) in moved {
        let mut target = prefix(kind, &to);
        target.extend_from_slice(key.get(old.len()..).unwrap_or_default());
        writer.delete(&key)?;
        writer.put(&target, &value)?;
    }
    super::grantors::move_object(writer, kind, &from, &to)
}
