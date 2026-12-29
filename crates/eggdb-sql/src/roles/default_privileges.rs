use super::grantors::{GrantChange, GrantTerms, OWNER_GRANTS, Place, apply as apply_grant};
use super::object_grants::ObjectKind;
use super::{PUBLIC, RECORD_VERSION, missing_role, stored_role};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::SqlResult;
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};

pub(crate) const DEFAULT_PRIVILEGE_SPACE: u8 = 0x32;

/// `ALTER DEFAULT PRIVILEGES`: what the objects a role creates later are granted with.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DefaultPrivilegeChange {
    /// `FOR ROLE`; empty for the role that runs the statement.
    pub(crate) creators: Vec<String>,
    /// `IN SCHEMA`; empty for every schema.
    pub(crate) schemas: Vec<String>,
    pub(crate) kind: ObjectKind,
    pub(crate) granting: bool,
    pub(crate) grant_option: bool,
    pub(crate) bits: u8,
    pub(crate) grantees: Vec<String>,
}

/// One stored default: whose new objects, in which schema (empty for every one), are granted to
/// whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefaultPrivilege {
    pub(crate) creator: String,
    pub(crate) schema: String,
    pub(crate) kind: ObjectKind,
    pub(crate) grantee: String,
    pub(crate) held: u8,
    pub(crate) grantable: u8,
}

fn key(creator: &str, schema: &str, kind: ObjectKind, grantee: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(DEFAULT_PRIVILEGE_SPACE);
    key.extend_from_slice(creator.as_bytes());
    key.push(0);
    key.extend_from_slice(schema.as_bytes());
    key.push(0);
    key.push(kind.byte());
    key.extend_from_slice(grantee.as_bytes());
    key
}

fn corrupt() -> crate::error::SqlError {
    crate::encoding::corrupt("default privileges")
}

/// Every stored default, by creator, schema, kind and grantee.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<DefaultPrivilege>> {
    let mut start = NAMESPACE.to_vec();
    start.push(DEFAULT_PRIVILEGE_SPACE);
    let mut found = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(start.len()..).unwrap_or_default();
            let mut parts = rest.splitn(3, |byte| *byte == 0);
            let (Some(creator), Some(schema), Some(object)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(corrupt());
            };
            let (kind, grantee) = object.split_first().ok_or_else(corrupt)?;
            let [RECORD_VERSION, held, grantable] = value else {
                return Err(corrupt());
            };
            found.push(DefaultPrivilege {
                creator: String::from_utf8_lossy(creator).into_owned(),
                schema: String::from_utf8_lossy(schema).into_owned(),
                kind: ObjectKind::of_byte(*kind).ok_or_else(corrupt)?,
                grantee: String::from_utf8_lossy(grantee).into_owned(),
                held: *held,
                grantable: *grantable,
            });
            Ok(true)
        },
    )?;
    Ok(found)
}

pub(super) fn change(
    writer: &mut dyn KeyValueWrite,
    checked_role: Option<&str>,
    change: &DefaultPrivilegeChange,
) -> SqlResult<()> {
    let creators = match change.creators.is_empty() {
        true => vec![crate::constraints::creator().unwrap_or_default()],
        false => {
            super::owners::require_membership(
                writer,
                checked_role,
                &change.creators,
                "change default privileges",
            )?;
            change.creators.clone()
        }
    };
    let every_schema = [String::new()];
    let schemas = match change.schemas.is_empty() {
        true => &every_schema[..],
        false => &change.schemas[..],
    };
    for schema in schemas.iter().filter(|schema| !schema.is_empty()) {
        if !crate::schemas::schema_exists(writer, schema)? {
            return Err(crate::schemas::missing_schema(
                schema,
                crate::dialect::Dialect::PostgreSql,
            ));
        }
    }
    for grantee in &change.grantees {
        if grantee != PUBLIC && stored_role(writer, grantee)?.is_none() {
            return Err(missing_role(grantee));
        }
        for creator in &creators {
            for schema in schemas {
                let key = key(creator, schema, change.kind, grantee);
                let (held, grantable) = match writer.get(&key)?.as_deref() {
                    Some([RECORD_VERSION, held, grantable]) => (*held, *grantable),
                    Some(_) => return Err(corrupt()),
                    None if change.kind == ObjectKind::Routine
                        && grantee == PUBLIC
                        && schema.is_empty() =>
                    {
                        (super::ObjectPrivilege::Execute.bit(), 0)
                    }
                    None => (0, 0),
                };
                let (held, grantable) = match (change.granting, change.grant_option) {
                    (true, true) => (held | change.bits, grantable | change.bits),
                    (true, false) => (held | change.bits, grantable),
                    (false, true) => (held, grantable & !change.bits),
                    (false, false) => (held & !change.bits, grantable & !change.bits),
                };
                let is_public_routine =
                    change.kind == ObjectKind::Routine && grantee == PUBLIC && schema.is_empty();
                let is_built_in = match is_public_routine {
                    true => held == super::ObjectPrivilege::Execute.bit(),
                    false => held == 0,
                };
                match is_built_in {
                    true => writer.delete(&key).map(|_| ())?,
                    false => writer.put(&key, &[RECORD_VERSION, held, grantable & held])?,
                }
            }
        }
    }
    Ok(())
}

/// Grants the object `creator` just created what its default privileges say.
pub(super) fn apply(
    writer: &mut dyn KeyValueWrite,
    creator: Option<&str>,
    kind: ObjectKind,
    name: &str,
) -> SqlResult<()> {
    let creator = creator.unwrap_or_default();
    let schema = match kind {
        ObjectKind::Schema => "",
        _ => crate::schemas::schema_of(name),
    };
    let stored = super::object_grants::stored_name(kind, name);
    let applying: Vec<DefaultPrivilege> = every(writer)?
        .into_iter()
        .filter(|default| default.creator == creator && default.kind == kind)
        .filter(|default| default.schema.is_empty() || default.schema == schema)
        .collect();
    for default in applying {
        let place = match kind {
            ObjectKind::Relation => Place::Relation(name),
            _ => Place::Object(kind, &stored),
        };
        let revokes_the_built_in =
            kind == ObjectKind::Routine && default.grantee == PUBLIC && default.held == 0;
        if revokes_the_built_in {
            super::object_grants::store_object_grant(writer, kind, &stored, PUBLIC, 0, 0)?;
            continue;
        }
        let terms = GrantTerms::default();
        for (bits, grant_option) in [
            (default.held & !default.grantable, false),
            (default.grantable, true),
        ] {
            if bits != 0 {
                apply_grant(
                    writer,
                    GrantChange {
                        place,
                        bits,
                        granting: true,
                        grant_option,
                        grantor: OWNER_GRANTS,
                        terms: &terms,
                    },
                    &default.grantee,
                )?;
            }
        }
    }
    Ok(())
}

/// Forgets every default of, or for, a role that is dropped.
pub(super) fn forget_role(writer: &mut dyn KeyValueWrite, role: &str) -> SqlResult<()> {
    for default in every(writer)? {
        if default.creator == role || default.grantee == role {
            writer.delete(&key(
                &default.creator,
                &default.schema,
                default.kind,
                &default.grantee,
            ))?;
        }
    }
    Ok(())
}

/// Forgets the defaults of a schema that is dropped.
pub(super) fn forget_schema(writer: &mut dyn KeyValueWrite, schema: &str) -> SqlResult<()> {
    for default in every(writer)? {
        if default.schema == schema {
            writer.delete(&key(
                &default.creator,
                &default.schema,
                default.kind,
                &default.grantee,
            ))?;
        }
    }
    Ok(())
}
