use super::grantors::{GrantChange, GrantTerms, OWNER_GRANTS, Place, apply};
use super::owners::owned_objects;
use super::{ObjectKind, every_column_grant, every_grant, every_object_grant};
use crate::ast::{DropRoutine, Name, RoutineTarget, Statement};
use crate::dialect::Dialect;
use crate::error::SqlResult;
use crate::execute::TableCache;
use crate::schemas::{base_name, schema_of, written_qualified};
use crate::session::QueryResult;
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite};

fn named(internal: &str) -> Name {
    Name {
        text: written_qualified(schema_of(internal), base_name(internal)),
        position: 0,
    }
}

/// The statement that drops an owned object, with what depends on it. `None` for one that is
/// gone already or that this statement leaves, as a database is.
fn drop_statement(
    reader: &dyn KeyValueRead,
    kind: ObjectKind,
    stored: &str,
) -> SqlResult<Option<Statement>> {
    let names = vec![named(stored)];
    Ok(match kind {
        ObjectKind::Relation | ObjectKind::Sequence => {
            match reader.get(&crate::encoding::table_key(stored))? {
                Some(bytes) if crate::encoding::is_view_record(&bytes) => {
                    Some(Statement::DropView {
                        names,
                        if_exists: true,
                        cascade: true,
                    })
                }
                Some(_) => Some(Statement::DropTable {
                    names,
                    if_exists: true,
                    cascade: true,
                }),
                None if crate::sequences::read(reader, stored)?.is_some() => {
                    Some(Statement::DropSequence {
                        names,
                        if_exists: true,
                        cascade: true,
                    })
                }
                None => None,
            }
        }
        ObjectKind::Type => crate::user_types::every_type(reader)?
            .named(stored)
            .map(|found| Statement::DropType {
                names,
                if_exists: true,
                cascade: true,
                domain: found.domain().is_some(),
            }),
        ObjectKind::Schema => Some(Statement::DropSchema {
            names: vec![Name {
                text: stored.to_owned(),
                position: 0,
            }],
            if_exists: true,
            cascade: true,
        }),
        ObjectKind::Routine
        | ObjectKind::Database
        | ObjectKind::Parameter
        | ObjectKind::Tablespace => None,
    })
}

fn drop_routines_named(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    stored: &str,
) -> SqlResult<()> {
    let Some((schema, base)) = stored.split_once('.') else {
        return Ok(());
    };
    let internal = crate::schemas::qualified(schema, base);
    let overloads: Vec<(
        Option<crate::routines::RoutineKind>,
        Vec<crate::types::SqlType>,
        Dialect,
    )> = crate::routines::of_name(&*writer, tables, &internal)?
        .iter()
        .flat_map(|named| &named.routines)
        .map(|routine| (Some(routine.kind), routine.input_types(), routine.dialect))
        .collect();
    for (kind, arguments, dialect) in overloads {
        let drop = DropRoutine {
            kind,
            targets: vec![RoutineTarget {
                name: named(&internal),
                arguments: Some(arguments),
            }],
            if_exists: true,
            cascade: true,
        };
        crate::routines::drop_routines(writer, tables, &drop, dialect)?;
    }
    if crate::plsql::resolve_package(&*writer, &named(&internal).text)?.is_some() {
        let drop = crate::ast::DropPackage {
            name: named(&internal),
            body: false,
            if_exists: true,
        };
        crate::plsql::drop_package(writer, &drop)?;
    }
    Ok(())
}

fn revoke_everything(writer: &mut dyn KeyValueWrite, role: &str) -> SqlResult<()> {
    let terms = GrantTerms {
        cascade: true,
        every_grantor: true,
        ..GrantTerms::default()
    };
    let revoke = |writer: &mut dyn KeyValueWrite, place: Place<'_>, grantee: &str| {
        apply(
            writer,
            GrantChange {
                place,
                bits: u8::MAX,
                granting: false,
                grant_option: false,
                grantor: OWNER_GRANTS,
                terms: &terms,
            },
            grantee,
        )
    };
    for grant in every_grant(writer)? {
        if grant.grantee == role {
            revoke(writer, Place::Relation(&grant.table), role)?;
        }
    }
    for grant in every_column_grant(writer)? {
        if grant.grantee == role {
            revoke(writer, Place::Column(&grant.table, &grant.column), role)?;
        }
    }
    for (kind, object, grant) in every_object_grant(writer)? {
        if grant.grantee == role {
            revoke(writer, Place::Object(kind, &object), role)?;
        }
    }
    super::default_privileges::forget_role(writer, role)
}

/// `DROP OWNED BY roles`: drops what the roles own, with what depends on it, and takes back every
/// privilege they were granted.
pub(super) fn run(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    roles: &[String],
) -> SqlResult<QueryResult> {
    let mut result = QueryResult::command("DROP OWNED");
    for role in roles {
        for (kind, stored) in owned_objects(writer, role)? {
            if kind == ObjectKind::Routine {
                drop_routines_named(writer, tables, &stored)?;
                continue;
            }
            let Some(statement) = drop_statement(writer, kind, &stored)? else {
                continue;
            };
            let dropped = crate::plpgsql::statements::run_sql(
                writer,
                tables,
                settings,
                statement,
                Dialect::PostgreSql,
            )?;
            for notice in dropped.notices {
                result = result.with_notice(notice);
            }
        }
        revoke_everything(writer, role)?;
    }
    Ok(result)
}
