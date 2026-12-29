use super::object_grants::{self, ObjectKind};
use super::{RECORD_VERSION, missing_role, role_closure, stored_role};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::BTreeSet;

pub(crate) const OBJECT_OWNER_SPACE: u8 = 0x30;

/// Whose rights a statement runs with, and the stored role that owns what it creates.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ActingRole {
    /// The role every privilege is checked for; `None` for a superuser.
    pub(crate) checked: Option<String>,
    /// The stored role that acts, superusers included; `None` for the server's own user.
    pub(crate) creator: Option<String>,
}

impl ActingRole {
    pub(crate) fn of(settings: &Settings) -> Self {
        Self {
            checked: settings.checked_role.clone(),
            creator: settings
                .checked_role
                .clone()
                .or_else(|| settings.set_role().map(str::to_owned))
                .or_else(|| settings.login_role.clone()),
        }
    }
}

fn owner_key(kind: ObjectKind, name: &str) -> Vec<u8> {
    stored_owner_key(kind, &object_grants::stored_name(kind, name))
}

fn stored_owner_key(kind: ObjectKind, name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(OBJECT_OWNER_SPACE);
    key.push(kind.byte());
    key.extend_from_slice(name.as_bytes());
    key
}

fn is_relation(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Relation | ObjectKind::Sequence)
}

/// The stored role that owns object `name`; `None` while the server's own user does.
pub(crate) fn object_owner(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    name: &str,
) -> SqlResult<Option<String>> {
    if is_relation(kind) {
        return super::owner_of(reader, name);
    }
    match reader.get(&owner_key(kind, name))?.as_deref() {
        Some([RECORD_VERSION, owner @ ..]) => std::str::from_utf8(owner)
            .map(|owner| Some(owner.to_owned()))
            .map_err(|_| crate::encoding::corrupt("owner")),
        Some(_) => Err(crate::encoding::corrupt("owner")),
        None => Ok(None),
    }
}

fn store_owner(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    name: &str,
    owner: &str,
) -> SqlResult<()> {
    let key = match is_relation(kind) {
        true => super::owner_key(name),
        false => owner_key(kind, name),
    };
    writer.put(&key, &owner_record(owner))
}

fn owner_record(owner: &str) -> Vec<u8> {
    let mut value = vec![RECORD_VERSION];
    value.extend_from_slice(owner.as_bytes());
    value
}

/// Makes the stored role that runs the statement the owner of the object it just created.
pub(crate) fn record_creator(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    name: &str,
) -> SqlResult<()> {
    let is_temporary =
        crate::temporary::is_temporary_name(name) || crate::temp_tables::is_temp_table(name);
    if is_relation(kind) && is_temporary {
        return Ok(());
    }
    let Some(creator) = crate::constraints::creator() else {
        return super::default_privileges::apply(writer, None, kind, name);
    };
    if stored_role(writer, &creator)?.is_some() {
        store_owner(writer, kind, name, &creator)?;
    }
    super::default_privileges::apply(writer, Some(&creator), kind, name)
}

/// Every stored name's owner, for objects other than relations.
pub(crate) fn every_object_owner(
    reader: &dyn KeyValueRead,
) -> SqlResult<Vec<(ObjectKind, String, String)>> {
    let mut start = NAMESPACE.to_vec();
    start.push(OBJECT_OWNER_SPACE);
    let mut owners = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(start.len()..).unwrap_or_default();
            if let Some((kind, name)) = rest.split_first()
                && let Some(kind) = ObjectKind::of_byte(*kind)
            {
                owners.push((
                    kind,
                    String::from_utf8_lossy(name).into_owned(),
                    String::from_utf8_lossy(value.get(1..).unwrap_or_default()).into_owned(),
                ));
            }
            Ok(true)
        },
    )?;
    Ok(owners)
}

/// Forgets the owner, the grants and the grantors of an object that is dropped, or whose name a
/// new one takes.
pub(crate) fn forget_object(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    name: &str,
) -> SqlResult<()> {
    if !is_relation(kind) {
        writer.delete(&owner_key(kind, name))?;
    }
    object_grants::forget(writer, kind, name)
}

/// Moves the owner, the grants and the grantors of an object to its new name.
pub(crate) fn move_object(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    if from == to {
        return Ok(());
    }
    if let Some(value) = writer.get(&owner_key(kind, from))? {
        writer.delete(&owner_key(kind, from))?;
        writer.put(&owner_key(kind, to), &value)?;
    }
    object_grants::rename(writer, kind, from, to)
}

/// Whether one of the `held` roles owns object `name`.
pub(crate) fn owns_object(
    reader: &dyn KeyValueRead,
    held: &BTreeSet<String>,
    kind: ObjectKind,
    name: &str,
) -> SqlResult<bool> {
    Ok(object_owner(reader, kind, name)?.is_some_and(|owner| held.contains(&owner)))
}

/// The error PostgreSQL reports to a role that changes or drops what another role owns.
pub(crate) fn must_be_owner(kind: ObjectKind, name: &str) -> SqlError {
    SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!(
            "must be owner of {} {}",
            kind.keyword(),
            crate::schemas::display(name)
        ),
    )
}

/// `ALTER ... OWNER TO owner`: the new owner must exist, and a session that is not a superuser's
/// must own the object and be a member of the new owner, which must be allowed to create objects
/// where this one lives. A name the server has no stored role for (a dump's `OWNER TO postgres`)
/// leaves the owner as it was.
pub(crate) fn change_owner(
    writer: &mut dyn KeyValueWrite,
    checked_role: Option<&str>,
    kind: ObjectKind,
    name: &str,
    owner: &str,
) -> SqlResult<()> {
    let known = stored_role(writer, owner)?.is_some();
    if let Some(role) = checked_role {
        let held = role_closure(writer, role)?;
        if !owns_object(writer, &held, kind, name)? {
            return Err(must_be_owner(kind, name));
        }
        if !known {
            return Err(missing_role(owner));
        }
        if !held.contains(owner) {
            return Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("must be able to SET ROLE \"{owner}\""),
            ));
        }
        if kind != ObjectKind::Schema && kind != ObjectKind::Database {
            super::definitions::check_creation(writer, owner, crate::schemas::schema_of(name))?;
        }
    }
    if !known {
        return Ok(());
    }
    store_owner(writer, kind, name, owner)
}

/// Every object, relations included, that the stored role `owner` owns, under its stored name.
pub(crate) fn owned_objects(
    reader: &dyn KeyValueRead,
    owner: &str,
) -> SqlResult<Vec<(ObjectKind, String)>> {
    let mut owned = Vec::new();
    let mut relations = NAMESPACE.to_vec();
    relations.push(super::OWNER_SPACE);
    reader.scan(
        &relations,
        &prefix_end(&relations),
        ScanDirection::Forward,
        &mut |key, value| {
            if value.get(1..) == Some(owner.as_bytes()) {
                let name = key.get(relations.len()..).unwrap_or_default();
                owned.push((
                    ObjectKind::Relation,
                    String::from_utf8_lossy(name).into_owned(),
                ));
            }
            Ok(true)
        },
    )?;
    let mut others = NAMESPACE.to_vec();
    others.push(OBJECT_OWNER_SPACE);
    reader.scan(
        &others,
        &prefix_end(&others),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(others.len()..).unwrap_or_default();
            if value.get(1..) == Some(owner.as_bytes())
                && let Some((kind, name)) = rest.split_first()
                && let Some(kind) = ObjectKind::of_byte(*kind)
            {
                owned.push((kind, String::from_utf8_lossy(name).into_owned()));
            }
            Ok(true)
        },
    )?;
    Ok(owned)
}

/// `REASSIGN OWNED BY roles TO owner`.
pub(super) fn reassign_owned(
    writer: &mut dyn KeyValueWrite,
    checked_role: Option<&str>,
    from: &[String],
    to: &str,
) -> SqlResult<()> {
    let mut roles = from.to_vec();
    roles.push(to.to_owned());
    require_membership(writer, checked_role, &roles, "reassign objects")?;
    for role in from {
        for (kind, name) in owned_objects(writer, role)? {
            let key = match is_relation(kind) {
                true => super::owner_key(&name),
                false => stored_owner_key(kind, &name),
            };
            writer.put(&key, &owner_record(to))?;
        }
    }
    Ok(())
}

pub(super) fn require_membership(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    roles: &[String],
    what: &str,
) -> SqlResult<()> {
    for role in roles {
        if stored_role(reader, role)?.is_none() {
            return Err(missing_role(role));
        }
    }
    let Some(own) = checked_role else {
        return Ok(());
    };
    let held = role_closure(reader, own)?;
    match roles.iter().find(|role| !held.contains(*role)) {
        Some(role) => Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to {what}"),
        )
        .with_detail(format!(
            "Only roles with privileges of role \"{role}\" may {what} owned by it."
        ))),
        None => Ok(()),
    }
}
