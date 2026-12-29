//! CQL's role and permission statements, run on the database's one role model: Cassandra's
//! permissions become the privileges every other protocol checks.

use crate::cql::TableName;
use crate::translate::literal;

/// `WITH PASSWORD = '...' AND LOGIN = true AND SUPERUSER = false`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RoleOptions {
    pub(crate) password: Option<String>,
    pub(crate) login: Option<bool>,
    pub(crate) superuser: Option<bool>,
}

/// What a permission is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resource {
    AllKeyspaces,
    Keyspace(String),
    Table(TableName),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoleStatement {
    Create {
        name: String,
        options: RoleOptions,
        if_not_exists: bool,
    },
    Alter {
        name: String,
        options: RoleOptions,
    },
    Drop {
        name: String,
        if_exists: bool,
    },
    Membership {
        granting: bool,
        role: String,
        member: String,
    },
    Permissions {
        granting: bool,
        permissions: Vec<String>,
        resource: Resource,
        role: String,
    },
    ListRoles {
        of: Option<String>,
    },
    ListPermissions {
        resource: Option<Resource>,
        of: Option<String>,
    },
}

const WRITES: &str = "INSERT, UPDATE, DELETE, TRUNCATE";

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn option_words(options: &RoleOptions) -> String {
    let mut words = String::new();
    for (value, on, off) in [
        (options.login, " LOGIN", " NOLOGIN"),
        (options.superuser, " SUPERUSER", " NOSUPERUSER"),
    ] {
        match value {
            Some(true) => words.push_str(on),
            Some(false) => words.push_str(off),
            None => {}
        }
    }
    if let Some(password) = &options.password {
        words.push_str(&format!(" PASSWORD {}", literal(password)));
    }
    words
}

fn keyspace_of(table: &TableName, current: Option<&str>) -> Result<String, String> {
    table
        .keyspace
        .clone()
        .or_else(|| current.map(str::to_owned))
        .ok_or_else(|| "No keyspace has been specified. USE a keyspace, or explicitly specify keyspace.tablename".to_owned())
}

/// The SQL privileges on tables that `permissions` stand for, and whether they include `CREATE`.
fn table_privileges(permissions: &[String]) -> Result<(Vec<&'static str>, bool), String> {
    let mut privileges = Vec::new();
    let mut creates = false;
    for permission in permissions {
        match permission.as_str() {
            "all" => {
                privileges.push("ALL");
                creates = true;
            }
            "select" => privileges.push("SELECT"),
            "modify" => privileges.push(WRITES),
            "create" => creates = true,
            "describe" => {}
            "alter" | "drop" | "authorize" => {
                return Err(format!(
                    "{} is not granted on its own: the role that creates a table owns it, and only its owner changes it, drops it or grants on it",
                    permission.to_ascii_uppercase()
                ));
            }
            other => {
                return Err(format!(
                    "no permission is named {}",
                    other.to_ascii_uppercase()
                ));
            }
        }
    }
    Ok((privileges, creates))
}

fn permission_sql(
    granting: bool,
    permissions: &[String],
    resource: &Resource,
    role: &str,
    current: Option<&str>,
    database: &str,
) -> Result<Vec<String>, String> {
    let (verb, preposition) = match granting {
        true => ("GRANT", "TO"),
        false => ("REVOKE", "FROM"),
    };
    let role = quoted(role);
    let (privileges, creates) = table_privileges(permissions)?;
    let on_tables = |target: &str| {
        (!privileges.is_empty()).then(|| {
            format!(
                "{verb} {} ON {target} {preposition} {role}",
                privileges.join(", ")
            )
        })
    };
    let mut statements = Vec::new();
    match resource {
        Resource::AllKeyspaces => {
            statements.extend(on_tables("EVERY TABLE IN DATABASE"));
            if creates {
                statements.push(format!(
                    "{verb} CREATE ON DATABASE {} {preposition} {role}",
                    quoted(database)
                ));
            }
        }
        Resource::Keyspace(keyspace) => {
            let keyspace = quoted(keyspace);
            statements.extend(on_tables(&format!("EVERY TABLE IN SCHEMA {keyspace}")));
            if creates {
                statements.push(format!(
                    "{verb} USAGE, CREATE ON SCHEMA {keyspace} {preposition} {role}"
                ));
            }
        }
        Resource::Table(table) => {
            let keyspace = quoted(&keyspace_of(table, current)?);
            if creates && !permissions.iter().any(|permission| permission == "all") {
                return Err("CREATE is granted on a keyspace, not on a table".to_owned());
            }
            statements.extend(on_tables(&format!("{keyspace}.{}", quoted(&table.table))));
            if granting {
                statements.push(format!("GRANT USAGE ON SCHEMA {keyspace} TO {role}"));
            }
        }
    }
    Ok(statements)
}

impl RoleStatement {
    /// The SQL that runs the statement; empty for a `LIST`, which reads instead.
    pub(crate) fn sql(&self, current: Option<&str>, database: &str) -> Result<Vec<String>, String> {
        Ok(match self {
            Self::Create {
                name,
                options,
                if_not_exists,
            } => vec![format!(
                "CREATE ROLE {}{}{}",
                if *if_not_exists { "IF NOT EXISTS " } else { "" },
                quoted(name),
                option_words(options)
            )],
            Self::Alter { name, options } => {
                vec![format!(
                    "ALTER ROLE {}{}",
                    quoted(name),
                    option_words(options)
                )]
            }
            Self::Drop { name, if_exists } => vec![format!(
                "DROP ROLE {}{}",
                if *if_exists { "IF EXISTS " } else { "" },
                quoted(name)
            )],
            Self::Membership {
                granting: true,
                role,
                member,
            } => vec![format!("GRANT {} TO {}", quoted(role), quoted(member))],
            Self::Membership { role, member, .. } => {
                vec![format!("REVOKE {} FROM {}", quoted(role), quoted(member))]
            }
            Self::Permissions {
                granting,
                permissions,
                resource,
                role,
            } => permission_sql(*granting, permissions, resource, role, current, database)?,
            Self::ListRoles { .. } | Self::ListPermissions { .. } => Vec::new(),
        })
    }

    /// The query a `LIST` answers from; `None` for the others.
    pub(crate) fn query(&self, current: Option<&str>) -> Result<Option<String>, String> {
        Ok(match self {
            Self::ListRoles { of } => Some(format!(
                "SELECT rolname, rolsuper, rolcanlogin FROM pg_catalog.pg_roles WHERE rolname NOT LIKE 'pg\\_%'{} ORDER BY 1",
                of.as_deref().map_or_else(String::new, |role| format!(
                    " AND pg_has_role({}, rolname, 'MEMBER')",
                    literal(role)
                ))
            )),
            Self::ListPermissions { resource, of } => {
                let mut conditions = String::new();
                if let Some(role) = of {
                    conditions.push_str(&format!(" AND grantee = {}", literal(role)));
                }
                match resource {
                    None | Some(Resource::AllKeyspaces) => {}
                    Some(Resource::Keyspace(keyspace)) => {
                        conditions.push_str(&format!(" AND table_schema = {}", literal(keyspace)));
                    }
                    Some(Resource::Table(table)) => conditions.push_str(&format!(
                        " AND table_schema = {} AND table_name = {}",
                        literal(&keyspace_of(table, current)?),
                        literal(&table.table)
                    )),
                }
                Some(format!(
                    "SELECT DISTINCT grantee, '<table ' || table_schema || '.' || table_name || '>', CASE privilege_type WHEN 'SELECT' THEN 'SELECT' ELSE 'MODIFY' END FROM information_schema.table_privileges WHERE privilege_type IN ('SELECT', 'INSERT', 'UPDATE', 'DELETE'){conditions} ORDER BY 1, 2, 3"
                ))
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cql::{Statement, parse};

    fn sql_of(text: &str) -> Vec<String> {
        match parse(text).unwrap().0 {
            Statement::Role(role) => role.sql(Some("shop"), "eggdb").unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn role_statements_become_the_one_role_models_sql() {
        assert_eq!(
            sql_of("CREATE ROLE IF NOT EXISTS app WITH PASSWORD = 'it''s' AND LOGIN = true"),
            ["CREATE ROLE IF NOT EXISTS \"app\" LOGIN PASSWORD 'it''s'"]
        );
        assert_eq!(
            sql_of("GRANT SELECT ON KEYSPACE shop TO app"),
            ["GRANT SELECT ON EVERY TABLE IN SCHEMA \"shop\" TO \"app\""]
        );
        assert_eq!(
            sql_of("GRANT MODIFY ON orders TO app"),
            [
                "GRANT INSERT, UPDATE, DELETE, TRUNCATE ON \"shop\".\"orders\" TO \"app\"",
                "GRANT USAGE ON SCHEMA \"shop\" TO \"app\"",
            ]
        );
        assert_eq!(
            sql_of("GRANT readers TO app"),
            ["GRANT \"readers\" TO \"app\""]
        );
        assert_eq!(
            sql_of("REVOKE ALL PERMISSIONS ON ALL KEYSPACES FROM app"),
            [
                "REVOKE ALL ON EVERY TABLE IN DATABASE FROM \"app\"",
                "REVOKE CREATE ON DATABASE \"eggdb\" FROM \"app\"",
            ]
        );
    }

    #[test]
    fn a_permission_only_an_owner_has_is_refused() {
        let Statement::Role(role) = parse("GRANT DROP ON KEYSPACE shop TO app").unwrap().0 else {
            panic!("a role statement");
        };
        assert!(role.sql(None, "eggdb").unwrap_err().contains("owner"));
    }
}
