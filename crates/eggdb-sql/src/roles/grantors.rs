use super::columns::{column_grant_bits, store_column_grant};
use super::object_grants::{ObjectKind, object_grant_bits, store_object_grant};
use super::{
    PUBLIC, RECORD_VERSION, grant_key, grant_option_key, privilege_bits, role_closure, store_bits,
};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};

pub(crate) const GRANTOR_SPACE: u8 = 0x31;

/// The grantor of everything the owner of an object, or a superuser acting for the owner, grants.
pub(crate) const OWNER_GRANTS: &str = "";

const RELATION: u8 = 0;

/// What privileges are granted on: a relation, one column of it, or another object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place<'a> {
    Relation(&'a str),
    Column(&'a str, &'a str),
    Object(ObjectKind, &'a str),
}

/// What one grantor gave a grantee, and which of it the grantee may grant on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantSource {
    pub(crate) grantor: String,
    pub(crate) held: u8,
    pub(crate) grantable: u8,
}

/// Whose grants a `REVOKE` takes back, and whether it follows them to the roles they were passed
/// on to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct GrantTerms {
    /// `GRANTED BY role`.
    pub(crate) granted_by: Option<String>,
    /// `REVOKE ... CASCADE`.
    pub(crate) cascade: bool,
    /// MySQL and Oracle keep no grantor: a `REVOKE` takes the privilege back whoever granted it.
    pub(crate) every_grantor: bool,
    /// `WITH ADMIN OPTION`, and `ADMIN OPTION FOR` in a `REVOKE`: the right to grant the role.
    pub(crate) admin_option: bool,
}

/// One `GRANT` or `REVOKE` on one place, as `grantor`.
#[derive(Debug, Clone, Copy)]
pub(super) struct GrantChange<'a> {
    pub(super) place: Place<'a>,
    pub(super) bits: u8,
    pub(super) granting: bool,
    pub(super) grant_option: bool,
    pub(super) grantor: &'a str,
    pub(super) terms: &'a GrantTerms,
}

fn relation_prefix(kind: u8, name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(GRANTOR_SPACE);
    key.push(kind);
    key.extend_from_slice(&(name.len() as u32).to_be_bytes());
    key.extend_from_slice(name.as_bytes());
    key
}

fn place_prefix(place: Place<'_>) -> Vec<u8> {
    let mut key = match place {
        Place::Relation(table) => relation_prefix(RELATION, table),
        Place::Column(table, column) => {
            let mut key = relation_prefix(RELATION, table);
            key.extend_from_slice(column.as_bytes());
            key
        }
        Place::Object(kind, object) => relation_prefix(kind.byte(), object),
    };
    key.push(0);
    key
}

fn source_key(place: Place<'_>, grantee: &str, grantor: &str) -> Vec<u8> {
    let mut key = place_prefix(place);
    key.extend_from_slice(grantee.as_bytes());
    key.push(0);
    key.extend_from_slice(grantor.as_bytes());
    key
}

fn corrupt() -> SqlError {
    crate::encoding::corrupt("grantor")
}

fn records_on(
    reader: &dyn KeyValueRead,
    place: Place<'_>,
) -> SqlResult<Vec<(String, GrantSource)>> {
    let prefix = place_prefix(place);
    let mut found = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let rest = key.get(prefix.len()..).unwrap_or_default();
            let split = rest
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(corrupt)?;
            let [RECORD_VERSION, held, grantable] = value else {
                return Err(corrupt());
            };
            found.push((
                String::from_utf8_lossy(&rest[..split]).into_owned(),
                GrantSource {
                    grantor: String::from_utf8_lossy(&rest[split + 1..]).into_owned(),
                    held: *held,
                    grantable: *grantable,
                },
            ));
            Ok(true)
        },
    )?;
    Ok(found)
}

fn granted_bits(reader: &dyn KeyValueRead, place: Place<'_>, grantee: &str) -> SqlResult<(u8, u8)> {
    match place {
        Place::Relation(table) => Ok((
            privilege_bits(reader, &grant_key(table, grantee), "grant")?,
            privilege_bits(reader, &grant_option_key(table, grantee), "grant option")?,
        )),
        Place::Column(table, column) => Ok((column_grant_bits(reader, table, grantee, column)?, 0)),
        Place::Object(kind, object) => object_grant_bits(reader, kind, object, grantee),
    }
}

/// Who gave `grantee` what it holds on `place`. A grant without a record of its own is the
/// owner's.
pub(crate) fn sources(
    reader: &dyn KeyValueRead,
    place: Place<'_>,
    grantee: &str,
) -> SqlResult<Vec<GrantSource>> {
    let (held, grantable) = granted_bits(reader, place, grantee)?;
    let mut found: Vec<GrantSource> = records_on(reader, place)?
        .into_iter()
        .filter(|(known, _)| known == grantee)
        .map(|(_, source)| source)
        .collect();
    let recorded = found.iter().fold((0, 0), |(held, grantable), source| {
        (held | source.held, grantable | source.grantable)
    });
    let missing = (held & !recorded.0, grantable & !recorded.1);
    if missing != (0, 0) {
        match found
            .iter_mut()
            .find(|source| source.grantor == OWNER_GRANTS)
        {
            Some(owner) => {
                owner.held |= missing.0;
                owner.grantable |= missing.1;
            }
            None => found.insert(
                0,
                GrantSource {
                    grantor: OWNER_GRANTS.to_owned(),
                    held: missing.0,
                    grantable: missing.1,
                },
            ),
        }
    }
    Ok(found)
}

fn store(
    writer: &mut dyn KeyValueWrite,
    place: Place<'_>,
    grantee: &str,
    sources: &[GrantSource],
) -> SqlResult<()> {
    let (held, grantable) = sources.iter().fold((0, 0), |(held, grantable), source| {
        (held | source.held, grantable | source.grantable)
    });
    match place {
        Place::Relation(table) => {
            store_bits(writer, &grant_key(table, grantee), held)?;
            store_bits(writer, &grant_option_key(table, grantee), grantable)?;
        }
        Place::Column(table, column) => store_column_grant(writer, table, grantee, column, held)?,
        Place::Object(kind, object) => {
            store_object_grant(writer, kind, object, grantee, held, grantable)?;
        }
    }
    let known: Vec<String> = records_on(writer, place)?
        .into_iter()
        .filter(|(known, _)| known == grantee)
        .map(|(_, source)| source.grantor)
        .collect();
    for grantor in known {
        writer.delete(&source_key(place, grantee, &grantor))?;
    }
    let keeps_column_option = matches!(place, Place::Column(..)) && grantable != 0;
    let only_the_owner = sources
        .iter()
        .all(|source| source.grantor == OWNER_GRANTS || source.held == 0);
    if only_the_owner && !keeps_column_option {
        return Ok(());
    }
    for source in sources.iter().filter(|source| source.held != 0) {
        writer.put(
            &source_key(place, grantee, &source.grantor),
            &[RECORD_VERSION, source.held, source.grantable & source.held],
        )?;
    }
    Ok(())
}

/// Applies `change` to what `grantee` holds. A role that loses the right to grant a privilege on
/// loses with it what it granted others: `CASCADE` takes that back too, and without it the
/// `REVOKE` fails, as in PostgreSQL.
pub(super) fn apply(
    writer: &mut dyn KeyValueWrite,
    change: GrantChange<'_>,
    grantee: &str,
) -> SqlResult<()> {
    let place = change.place;
    if change.granting {
        if change.grant_option && grantee == PUBLIC {
            return Err(SqlError::new(
                SqlState::INVALID_GRANT_OPERATION,
                "grant options can only be granted to roles",
            ));
        }
        let mut given = sources(writer, place, grantee)?;
        let at = given
            .iter()
            .position(|source| source.grantor == change.grantor)
            .unwrap_or_else(|| {
                given.push(GrantSource {
                    grantor: change.grantor.to_owned(),
                    held: 0,
                    grantable: 0,
                });
                given.len() - 1
            });
        if let Some(source) = given.get_mut(at) {
            source.held |= change.bits;
            if change.grant_option {
                source.grantable |= change.bits;
            }
        }
        return store(writer, place, grantee, &given);
    }
    let mut waiting = vec![(
        grantee.to_owned(),
        change.grantor.to_owned(),
        change.bits,
        change.grant_option,
        change.terms.every_grantor,
    )];
    while let Some((grantee, grantor, bits, only_option, every_grantor)) = waiting.pop() {
        let mut given = sources(writer, place, &grantee)?;
        let grantable = |given: &[GrantSource]| {
            given
                .iter()
                .fold(0, |grantable, source| grantable | source.grantable)
        };
        let before = grantable(&given);
        for source in given
            .iter_mut()
            .filter(|source| every_grantor || source.grantor == grantor)
        {
            if !only_option {
                source.held &= !bits;
            }
            source.grantable &= !bits;
        }
        let lost = before & !grantable(&given);
        store(writer, place, &grantee, &given)?;
        if lost == 0 {
            continue;
        }
        let dependents: Vec<(String, u8)> = records_on(writer, place)?
            .into_iter()
            .filter(|(_, source)| source.grantor == grantee && source.held & lost != 0)
            .map(|(dependent, source)| (dependent, source.held & lost))
            .collect();
        if !dependents.is_empty() && !change.terms.cascade && !change.terms.every_grantor {
            return Err(SqlError::new(
                SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                "dependent privileges exist",
            )
            .with_hint("Use CASCADE to revoke them too."));
        }
        for (dependent, bits) in dependents {
            waiting.push((dependent, grantee.clone(), bits, false, false));
        }
    }
    Ok(())
}

/// Who `role` grants `bits` on `place` as: the owner when it is one, else the role itself or one
/// it belongs to that holds all of them with the right to grant them on. `None` when it may not.
pub(super) fn grantor_of(
    reader: &dyn KeyValueRead,
    role: &str,
    owner: Option<&str>,
    place: Place<'_>,
    bits: u8,
) -> SqlResult<Option<String>> {
    let held = role_closure(reader, role)?;
    if owner.is_some_and(|owner| held.contains(owner)) {
        return Ok(Some(OWNER_GRANTS.to_owned()));
    }
    let own = std::iter::once(role).chain(
        held.iter()
            .map(String::as_str)
            .filter(|member| *member != role && *member != PUBLIC),
    );
    for member in own {
        let mut grantable = sources(reader, place, member)?
            .iter()
            .fold(0, |grantable, source| grantable | source.grantable);
        if let Place::Column(table, _) = place {
            grantable |= sources(reader, Place::Relation(table), member)?
                .iter()
                .fold(0, |grantable, source| grantable | source.grantable);
        }
        if bits != 0 && grantable & bits == bits {
            return Ok(Some(member.to_owned()));
        }
    }
    Ok(None)
}

/// The roles that granted something on any object, or were granted it by a role other than the
/// owner.
pub(super) fn names_role(reader: &dyn KeyValueRead, role: &str) -> SqlResult<bool> {
    let mut start = NAMESPACE.to_vec();
    start.push(GRANTOR_SPACE);
    let mut found = false;
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, _| {
            let mut parts = key.rsplit(|byte| *byte == 0);
            found = parts.next() == Some(role.as_bytes());
            Ok(!found)
        },
    )?;
    Ok(found)
}

/// Forgets who granted what on relation `table` and its columns.
pub(super) fn forget_relation(writer: &mut dyn KeyValueWrite, table: &str) -> SqlResult<()> {
    crate::store::delete_prefix(writer, &relation_prefix(RELATION, table))
}

/// Forgets who granted what on column `column` of `table`.
pub(super) fn forget_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    column: &str,
) -> SqlResult<()> {
    crate::store::delete_prefix(writer, &place_prefix(Place::Column(table, column)))
}

/// Forgets who granted what on an object other than a relation.
pub(super) fn forget_object(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    object: &str,
) -> SqlResult<()> {
    crate::store::delete_prefix(writer, &place_prefix(Place::Object(kind, object)))
}

fn move_prefix(writer: &mut dyn KeyValueWrite, from: &[u8], to: &[u8]) -> SqlResult<()> {
    let mut moved = Vec::new();
    writer.scan(
        from,
        &prefix_end(from),
        ScanDirection::Forward,
        &mut |key, value| {
            moved.push((key.to_vec(), value.to_vec()));
            Ok(true)
        },
    )?;
    for (key, value) in moved {
        let mut target = to.to_vec();
        target.extend_from_slice(key.get(from.len()..).unwrap_or_default());
        writer.delete(&key)?;
        writer.put(&target, &value)?;
    }
    Ok(())
}

pub(super) fn move_relation(writer: &mut dyn KeyValueWrite, from: &str, to: &str) -> SqlResult<()> {
    move_prefix(
        writer,
        &relation_prefix(RELATION, from),
        &relation_prefix(RELATION, to),
    )
}

pub(super) fn move_column(
    writer: &mut dyn KeyValueWrite,
    table: &str,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    move_prefix(
        writer,
        &place_prefix(Place::Column(table, from)),
        &place_prefix(Place::Column(table, to)),
    )
}

pub(super) fn move_object(
    writer: &mut dyn KeyValueWrite,
    kind: ObjectKind,
    from: &str,
    to: &str,
) -> SqlResult<()> {
    move_prefix(
        writer,
        &place_prefix(Place::Object(kind, from)),
        &place_prefix(Place::Object(kind, to)),
    )
}
