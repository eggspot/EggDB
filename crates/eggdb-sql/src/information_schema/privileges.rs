use super::{InformationRelation, InformationRow, character_data, identifier, yes_or_no};
use crate::pg_catalog::{CatalogSnapshot, RelationEntry, RelationSource};
use crate::roles::{COLUMN_PRIVILEGES, PUBLIC, Privilege};
use crate::types::Value;
use std::collections::{BTreeSet, HashMap};

/// The role a grant names as its grantor: the owner of the object when it stores none.
fn grantor_name(
    snapshot: &CatalogSnapshot,
    kind: crate::roles::ObjectKind,
    internal: &str,
    grantor: &str,
) -> String {
    if !grantor.is_empty() {
        return grantor.to_owned();
    }
    crate::roles::object_owner(&snapshot.access, kind, internal)
        .ok()
        .flatten()
        .unwrap_or_else(|| snapshot.user.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    WithPublic,
    RolesOnly,
}

enum Viewer {
    Grantor,
    EnabledRoles(BTreeSet<String>),
}

impl Viewer {
    fn of(snapshot: &CatalogSnapshot) -> Self {
        match snapshot.settings.checked_role.as_deref() {
            None => Self::Grantor,
            Some(role) => Self::EnabledRoles(
                crate::roles::role_closure(&snapshot.access, role).unwrap_or_default(),
            ),
        }
    }

    fn sees(&self, grantee: &str, shown: Shown) -> bool {
        match self {
            Self::Grantor => true,
            Self::EnabledRoles(_) if grantee == PUBLIC => shown == Shown::WithPublic,
            Self::EnabledRoles(enabled) => enabled.contains(grantee),
        }
    }
}

fn shown_grantee(grantee: &str) -> &str {
    if grantee == PUBLIC { "PUBLIC" } else { grantee }
}

fn privilege_name(privilege: Privilege) -> String {
    privilege.keyword().to_ascii_uppercase()
}

fn relations_by_internal_name(snapshot: &CatalogSnapshot) -> HashMap<&str, &RelationEntry> {
    snapshot
        .relations
        .iter()
        .filter(|entry| {
            matches!(
                entry.source,
                RelationSource::Table(_) | RelationSource::View(_)
            )
        })
        .map(|entry| (entry.internal.as_str(), entry))
        .collect()
}

fn relation_column_names(entry: &RelationEntry) -> Vec<&str> {
    match &entry.source {
        RelationSource::Table(table) => table
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .filter(|name| !crate::temp_tables::is_hidden_column(name))
            .collect(),
        RelationSource::View(view) => view
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// `table_privileges` (with `PUBLIC`'s grants) and `role_table_grants` (without): each table
/// grant, one row per privilege, that names an enabled role of the current user as grantee,
/// as the SQL standard's views select them; a superuser session is the grantor of every grant
/// and sees them all.
pub(super) fn table_privileges_rows(snapshot: &CatalogSnapshot, shown: Shown) -> Vec<Vec<Value>> {
    let relation = match shown {
        Shown::WithPublic => InformationRelation::TablePrivileges,
        Shown::RolesOnly => InformationRelation::RoleTableGrants,
    };
    let viewer = Viewer::of(snapshot);
    let entries = relations_by_internal_name(snapshot);
    let mut rows = Vec::new();
    for grant in &snapshot.grants {
        if !viewer.sees(&grant.grantee, shown) {
            continue;
        }
        let Some(entry) = entries.get(grant.table.as_str()) else {
            continue;
        };
        for privilege in Privilege::ALL {
            if grant.privileges & privilege.bit() == 0 {
                continue;
            }
            rows.push(
                InformationRow::new(relation)
                    .set(
                        "grantor",
                        identifier(&grantor_name(
                            snapshot,
                            crate::roles::ObjectKind::Relation,
                            &grant.table,
                            &grant.grantor,
                        )),
                    )
                    .set("grantee", identifier(shown_grantee(&grant.grantee)))
                    .set("table_catalog", identifier(&snapshot.database))
                    .set("table_schema", identifier(&entry.schema))
                    .set("table_name", identifier(&entry.name))
                    .set("privilege_type", character_data(&privilege_name(privilege)))
                    .set(
                        "is_grantable",
                        yes_or_no(grant.grantable & privilege.bit() != 0),
                    )
                    .set("with_hierarchy", yes_or_no(privilege == Privilege::Select))
                    .done(),
            );
        }
    }
    rows
}

struct ColumnRow<'a> {
    entry: &'a RelationEntry,
    grantee: &'a str,
    column: &'a str,
    privilege: Privilege,
}

fn column_row(
    snapshot: &CatalogSnapshot,
    relation: InformationRelation,
    row: ColumnRow<'_>,
) -> Vec<Value> {
    InformationRow::new(relation)
        .set("grantor", identifier(&snapshot.user))
        .set("grantee", identifier(shown_grantee(row.grantee)))
        .set("table_catalog", identifier(&snapshot.database))
        .set("table_schema", identifier(&row.entry.schema))
        .set("table_name", identifier(&row.entry.name))
        .set("column_name", identifier(row.column))
        .set(
            "privilege_type",
            character_data(&privilege_name(row.privilege)),
        )
        .set("is_grantable", yes_or_no(false))
        .done()
}

/// `column_privileges` (with `PUBLIC`'s grants) and `role_column_grants` (without): each
/// column grant, and each table grant of `SELECT`, `INSERT`, `UPDATE` or `REFERENCES` spread
/// over the table's columns, whose grantee is an enabled role of the current user.
pub(super) fn column_privileges_rows(snapshot: &CatalogSnapshot, shown: Shown) -> Vec<Vec<Value>> {
    let relation = match shown {
        Shown::WithPublic => InformationRelation::ColumnPrivileges,
        Shown::RolesOnly => InformationRelation::RoleColumnGrants,
    };
    let viewer = Viewer::of(snapshot);
    let entries = relations_by_internal_name(snapshot);
    let mut rows = Vec::new();
    for grant in &snapshot.grants {
        if !viewer.sees(&grant.grantee, shown) {
            continue;
        }
        let Some(entry) = entries.get(grant.table.as_str()) else {
            continue;
        };
        for column in relation_column_names(entry) {
            for privilege in COLUMN_PRIVILEGES {
                if grant.privileges & privilege.bit() != 0 {
                    rows.push(column_row(
                        snapshot,
                        relation,
                        ColumnRow {
                            entry,
                            grantee: &grant.grantee,
                            column,
                            privilege,
                        },
                    ));
                }
            }
        }
    }
    for grant in &snapshot.column_grants {
        if !viewer.sees(&grant.grantee, shown) {
            continue;
        }
        let Some(entry) = entries.get(grant.table.as_str()) else {
            continue;
        };
        for privilege in COLUMN_PRIVILEGES {
            if grant.holds(privilege) {
                rows.push(column_row(
                    snapshot,
                    relation,
                    ColumnRow {
                        entry,
                        grantee: &grant.grantee,
                        column: &grant.column,
                        privilege,
                    },
                ));
            }
        }
    }
    rows
}

fn usage_row(
    snapshot: &CatalogSnapshot,
    schema: &str,
    name: &str,
    object_type: &str,
) -> Vec<Value> {
    InformationRow::new(InformationRelation::UsagePrivileges)
        .set("grantor", identifier(&snapshot.user))
        .set("grantee", identifier("PUBLIC"))
        .set("object_catalog", identifier(&snapshot.database))
        .set("object_schema", identifier(schema))
        .set("object_name", identifier(name))
        .set("object_type", character_data(object_type))
        .set("privilege_type", character_data("USAGE"))
        .set("is_grantable", yes_or_no(false))
        .done()
}

/// `usage_privileges`: `USAGE` held by `PUBLIC` on every domain and every sequence, since no
/// role is refused either until their privileges are stored (PostgreSQL grants `USAGE` on a
/// domain to `PUBLIC` by default too).
pub(super) fn usage_privileges_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for found in snapshot.user_types.types() {
        if matches!(found.body, crate::user_types::TypeBody::Domain(_)) {
            rows.push(usage_row(
                snapshot,
                crate::schemas::schema_of(&found.name),
                crate::schemas::base_name(&found.name),
                "DOMAIN",
            ));
        }
    }
    for entry in &snapshot.relations {
        if matches!(entry.source, RelationSource::Sequence(_)) {
            let open_to_every_role = crate::roles::object_grants_on(
                &snapshot.access,
                crate::roles::ObjectKind::Sequence,
                &entry.internal,
            )
            .unwrap_or_default()
            .iter()
            .any(|grant| {
                grant.grantee == PUBLIC
                    && grant.privileges & crate::roles::ObjectPrivilege::Usage.bit() != 0
            });
            if open_to_every_role {
                rows.push(usage_row(snapshot, &entry.schema, &entry.name, "SEQUENCE"));
            }
        }
    }
    rows
}

impl Viewer {
    fn enables(&self, role: &str) -> bool {
        match self {
            Self::Grantor => true,
            Self::EnabledRoles(enabled) => enabled.contains(role),
        }
    }

    fn is_grantor(&self) -> bool {
        matches!(self, Self::Grantor)
    }
}

const DATABASE_OWNER_ROLE: &str = "pg_database_owner";

fn every_role_name(snapshot: &CatalogSnapshot) -> Vec<&str> {
    let stored = |name: &str| snapshot.stored_roles.iter().any(|role| role.name == name);
    let mut names = Vec::new();
    if !stored(&snapshot.user) {
        names.push(snapshot.user.as_str());
    }
    for (_, name) in crate::pg_catalog::PREDEFINED_ROLES {
        if name != snapshot.user && !stored(name) {
            names.push(name);
        }
    }
    names.extend(snapshot.stored_roles.iter().map(|role| role.name.as_str()));
    names
}

/// `enabled_roles`: the current user and every role it belongs to, directly or through other
/// roles; a superuser session uses every role, as PostgreSQL's `pg_has_role` answers it.
pub(super) fn enabled_roles_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let viewer = Viewer::of(snapshot);
    every_role_name(snapshot)
        .into_iter()
        .filter(|name| viewer.enables(name))
        .map(|name| {
            InformationRow::new(InformationRelation::EnabledRoles)
                .set("role_name", identifier(name))
                .done()
        })
        .collect()
}

fn applicable_role_row(grantee: &str, role: &str) -> Vec<Value> {
    InformationRow::new(InformationRelation::ApplicableRoles)
        .set("grantee", identifier(grantee))
        .set("role_name", identifier(role))
        .set("is_grantable", yes_or_no(false))
        .done()
}

/// `applicable_roles`: each membership whose member is an enabled role of the current user, and
/// for a superuser session also the database owner's implicit membership in
/// `pg_database_owner`. No membership carries `ADMIN OPTION`, since only superusers grant roles.
pub(super) fn applicable_roles_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let viewer = Viewer::of(snapshot);
    let mut rows = Vec::new();
    for member in &snapshot.stored_roles {
        if !viewer.enables(&member.name) {
            continue;
        }
        for role in &member.member_of {
            rows.push(applicable_role_row(&member.name, role));
        }
    }
    if viewer.is_grantor() {
        rows.push(applicable_role_row(&snapshot.user, DATABASE_OWNER_ROLE));
    }
    rows
}

struct DefaultGrant<'a> {
    grantee: &'a str,
    is_grantable: bool,
}

fn default_grants<'a>(snapshot: &'a CatalogSnapshot, viewer: &Viewer) -> Vec<DefaultGrant<'a>> {
    let mut grants = vec![DefaultGrant {
        grantee: "PUBLIC",
        is_grantable: false,
    }];
    if viewer.is_grantor() {
        grants.push(DefaultGrant {
            grantee: &snapshot.user,
            is_grantable: true,
        });
    }
    grants
}

/// `routine_privileges` (with `PUBLIC`'s default `EXECUTE` on every routine until it is
/// revoked (D1312), and, for a superuser session, the owner's own `EXECUTE` with its grant option)
/// and `role_routine_grants` (without them): then each stored `GRANT EXECUTE` (D1191) whose
/// grantee is an enabled role of the current user.
pub(super) fn routine_privileges_rows(snapshot: &CatalogSnapshot, shown: Shown) -> Vec<Vec<Value>> {
    let relation = match shown {
        Shown::WithPublic => InformationRelation::RoutinePrivileges,
        Shown::RolesOnly => InformationRelation::RoleRoutineGrants,
    };
    let viewer = Viewer::of(snapshot);
    let defaults = match shown {
        Shown::WithPublic => default_grants(snapshot, &viewer),
        Shown::RolesOnly => Vec::new(),
    };
    let mut rows = Vec::new();
    for routine in &snapshot.routines {
        let specific = super::specific_name(routine);
        let object = format!("{}.{}", routine.schema, routine.name);
        let stored = crate::roles::object_grants_on(
            &snapshot.access,
            crate::roles::ObjectKind::Routine,
            &object,
        )
        .unwrap_or_default();
        let internal = crate::schemas::qualified(&routine.schema, &routine.name);
        let owner = grantor_name(snapshot, crate::roles::ObjectKind::Routine, &internal, "");
        let public_revoked = stored
            .iter()
            .any(|grant| grant.grantee == crate::roles::PUBLIC && grant.privileges == 0);
        let granted = defaults
            .iter()
            .filter(|grant| !(public_revoked && grant.grantee == "PUBLIC"))
            .map(|grant| (owner.clone(), grant.grantee.to_owned(), grant.is_grantable))
            .chain(
                stored
                    .into_iter()
                    .filter(|grant| grant.privileges != 0 && viewer.sees(&grant.grantee, shown))
                    .map(|grant| {
                        let grantable =
                            grant.grantable & crate::roles::ObjectPrivilege::Execute.bit() != 0;
                        let grantor = match grant.grantor.is_empty() {
                            true => owner.clone(),
                            false => grant.grantor.clone(),
                        };
                        (
                            grantor,
                            String::from(shown_grantee(&grant.grantee)),
                            grantable,
                        )
                    }),
            );
        for (grantor, grantee, is_grantable) in granted {
            rows.push(
                InformationRow::new(relation)
                    .set("grantor", identifier(&grantor))
                    .set("grantee", identifier(&grantee))
                    .set("specific_catalog", identifier(&snapshot.database))
                    .set("specific_schema", identifier(&routine.schema))
                    .set("specific_name", identifier(&specific))
                    .set("routine_catalog", identifier(&snapshot.database))
                    .set("routine_schema", identifier(&routine.schema))
                    .set("routine_name", identifier(&routine.name))
                    .set("privilege_type", character_data("EXECUTE"))
                    .set("is_grantable", yes_or_no(is_grantable))
                    .done(),
            );
        }
    }
    rows
}

/// `udt_privileges` (with `PUBLIC`'s default `TYPE USAGE` on every composite type and, for a
/// superuser session, the owner's with its grant option) and `role_udt_grants` (without them):
/// then each stored `GRANT USAGE ON TYPE` (D1190) whose grantee is an enabled role of the
/// current user.
pub(super) fn udt_privileges_rows(snapshot: &CatalogSnapshot, shown: Shown) -> Vec<Vec<Value>> {
    let relation = match shown {
        Shown::WithPublic => InformationRelation::UdtPrivileges,
        Shown::RolesOnly => InformationRelation::RoleUdtGrants,
    };
    let viewer = Viewer::of(snapshot);
    let defaults = match shown {
        Shown::WithPublic => default_grants(snapshot, &viewer),
        Shown::RolesOnly => Vec::new(),
    };
    let mut rows = Vec::new();
    for found in snapshot.user_types.types() {
        if !matches!(found.body, crate::user_types::TypeBody::Composite(_)) {
            continue;
        }
        let base = crate::schemas::base_name(&found.name);
        let stored = crate::roles::object_grants_on(
            &snapshot.access,
            crate::roles::ObjectKind::Type,
            &found.name,
        )
        .unwrap_or_default();
        let granted = defaults
            .iter()
            .map(|grant| (grant.grantee.to_owned(), grant.is_grantable))
            .chain(
                stored
                    .into_iter()
                    .filter(|grant| viewer.sees(&grant.grantee, shown))
                    .map(|grant| {
                        let grantable =
                            grant.grantable & crate::roles::ObjectPrivilege::Usage.bit() != 0;
                        (String::from(shown_grantee(&grant.grantee)), grantable)
                    }),
            );
        for (grantee, is_grantable) in granted {
            rows.push(
                InformationRow::new(relation)
                    .set(
                        "grantor",
                        identifier(&grantor_name(
                            snapshot,
                            crate::roles::ObjectKind::Type,
                            &found.name,
                            "",
                        )),
                    )
                    .set("grantee", identifier(&grantee))
                    .set("udt_catalog", identifier(&snapshot.database))
                    .set(
                        "udt_schema",
                        identifier(crate::schemas::schema_of(&found.name)),
                    )
                    .set("udt_name", identifier(base))
                    .set("privilege_type", character_data("TYPE USAGE"))
                    .set("is_grantable", yes_or_no(is_grantable))
                    .done(),
            );
        }
    }
    rows
}
