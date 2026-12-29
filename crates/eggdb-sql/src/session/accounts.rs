use super::Session;
use crate::Dialect;
use crate::ast::Statement;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::roles::accounts::{self, ActiveRoles};
use crate::roles::{ActivatedRoles, RoleStatement, StoredRole, stored_role};
use std::sync::Arc;

impl Session<'_> {
    /// What a session does as `role` signs in: its default roles become active, and an expired
    /// password must be changed before anything else.
    pub(super) fn start_account(&mut self, role: &StoredRole) -> SqlResult<()> {
        self.active_roles =
            self.with_block_reader(|reader| accounts::active_at_sign_in(reader, role))?;
        self.must_change_password = self.password_expired(role)?;
        Ok(())
    }

    /// Refuses `statement` while the password must be changed first, unless it changes it.
    pub(super) fn check_password_changed(&mut self, statement: &Statement) -> SqlResult<()> {
        if !self.must_change_password {
            return Ok(());
        }
        let allowed = match statement {
            Statement::Role(RoleStatement::Alter { name, options }) => {
                options.password.is_some() && Some(&name.text) == self.settings.login_role.as_ref()
            }
            Statement::Set { .. } | Statement::Show { .. } | Statement::MySql(_) => true,
            _ => false,
        };
        if allowed {
            return Ok(());
        }
        if let Some(login) = self.settings.login_role.clone()
            && let Some(role) = self.with_block_reader(|reader| stored_role(reader, &login))?
        {
            self.must_change_password = self.password_expired(&role)?;
        }
        if !self.must_change_password {
            return Ok(());
        }
        Err(match self.dialect {
            Dialect::Oracle => SqlError::new(SqlState::INVALID_PASSWORD, "the password has expired").with_oracle_code(28001),
            Dialect::SqlServer => SqlError::new(
                SqlState::INVALID_PASSWORD,
                "Login failed for user. Reason: The password of the account must be changed.",
            )
            .with_sqlserver_code(18488),
            _ => SqlError::new(
                SqlState::INVALID_PASSWORD,
                "You must reset your password using ALTER USER statement before executing this statement.",
            )
            .with_vendor_code(1820),
        }
        .with_hint("Change it with ALTER USER <you> and the new password."))
    }

    fn password_expired(&mut self, role: &StoredRole) -> SqlResult<bool> {
        self.with_block_reader(|reader| {
            let account = accounts::of(reader, &role.name)?;
            let policy = accounts::policy_of(reader, &account)?;
            Ok(role.scram_verifier.is_some()
                && account.password_expired(&policy, crate::datetime::system_now()))
        })
    }

    /// MySQL's `SET ROLE`.
    pub(super) fn activate_roles(&mut self, roles: &ActivatedRoles) -> SqlResult<()> {
        let Some(login) = self.settings.login_role.clone() else {
            return Ok(());
        };
        let active = self.with_block_reader(|reader| {
            let role = stored_role(reader, &login)?.ok_or_else(|| {
                SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("role \"{login}\" does not exist"),
                )
            })?;
            let named = match roles {
                ActivatedRoles::Default => return accounts::active_at_sign_in(reader, &role),
                ActivatedRoles::None => Vec::new(),
                ActivatedRoles::AllBut(others) => role
                    .member_of
                    .iter()
                    .filter(|name| !others.contains(name))
                    .cloned()
                    .collect(),
                ActivatedRoles::Named(named) => {
                    if let Some(other) = named.iter().find(|name| !role.member_of.contains(name)) {
                        return Err(SqlError::new(
                            SqlState::INVALID_GRANT_OPERATION,
                            format!("`{other}` is not granted to `{login}`"),
                        )
                        .with_vendor_code(3530));
                    }
                    named.clone()
                }
            };
            Ok(Some(ActiveRoles {
                user: login.clone(),
                roles: Arc::new(named.into_iter().collect()),
            }))
        })?;
        self.active_roles = active;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::memory_store::MemoryStore;
    use crate::tests::render;
    use crate::{Dialect, Session, SqlError, note_sign_in};

    fn try_run(session: &mut Session<'_>, sql: &str) -> Result<String, SqlError> {
        let mut last = String::new();
        session.execute(sql, &mut |result| last = render(&result))?;
        Ok(last)
    }

    fn run(session: &mut Session<'_>, sql: &str) -> String {
        try_run(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    fn signs_in(store: &MemoryStore, user: &str, password: &str) -> bool {
        let good = Session::new(store)
            .role_password_matches(user, password.as_bytes())
            .unwrap();
        note_sign_in(store, user, good);
        good
    }

    #[test]
    fn a_new_password_can_stand_beside_the_old_one_for_a_while() {
        let store = MemoryStore::default();
        let mut admin = Session::with_dialect(&store, Dialect::MySql);
        run(&mut admin, "CREATE USER app IDENTIFIED BY 'first'");
        run(
            &mut admin,
            "ALTER USER app IDENTIFIED BY 'second' RETAIN CURRENT PASSWORD",
        );
        assert!(signs_in(&store, "app", "first") && signs_in(&store, "app", "second"));
        assert!(!signs_in(&store, "app", "third"));
        run(&mut admin, "ALTER USER app DISCARD OLD PASSWORD");
        assert!(!signs_in(&store, "app", "first") && signs_in(&store, "app", "second"));
    }

    #[test]
    fn failed_sign_ins_lock_an_account_until_it_is_unlocked() {
        let store = MemoryStore::default();
        let mut admin = Session::with_dialect(&store, Dialect::MySql);
        run(
            &mut admin,
            "CREATE USER app IDENTIFIED BY 'right' FAILED_LOGIN_ATTEMPTS 2 PASSWORD_LOCK_TIME UNBOUNDED",
        );
        assert!(!signs_in(&store, "app", "wrong"));
        assert!(signs_in(&store, "app", "right"));
        assert!(!signs_in(&store, "app", "wrong") && !signs_in(&store, "app", "wrong"));
        assert!(!signs_in(&store, "app", "right"));
        run(&mut admin, "ALTER USER app ACCOUNT UNLOCK");
        assert!(signs_in(&store, "app", "right"));
        run(&mut admin, "ALTER USER app ACCOUNT LOCK");
        assert!(!signs_in(&store, "app", "right"));
    }

    #[test]
    fn an_expired_password_is_changed_before_anything_else() {
        let store = MemoryStore::default();
        let mut admin = Session::with_dialect(&store, Dialect::MySql);
        run(
            &mut admin,
            "CREATE USER app IDENTIFIED BY 'first' PASSWORD EXPIRE PASSWORD HISTORY 2",
        );
        let mut app = Session::with_dialect(&store, Dialect::MySql);
        app.identify_role("app", "eggdb").unwrap();
        assert_eq!(
            try_run(&mut app, "SELECT 1").unwrap_err().vendor_code(),
            Some(1820)
        );
        let reused = try_run(&mut app, "ALTER USER app IDENTIFIED BY 'first'").unwrap_err();
        assert_eq!(reused.vendor_code(), Some(3638));
        run(&mut app, "SET PASSWORD = 'second'");
        run(&mut app, "SELECT 1");
        assert!(try_run(&mut app, "ALTER USER app IDENTIFIED BY 'first'").is_err());
    }

    #[test]
    fn mysql_s_password_variables_rule_every_account() {
        let store = MemoryStore::default();
        let mut admin = Session::with_dialect(&store, Dialect::MySql);
        run(
            &mut admin,
            "INSTALL COMPONENT 'file://component_validate_password'",
        );
        run(&mut admin, "SET GLOBAL validate_password.length = 10");
        for weak in ["short&A1", "nodigits&Here", "app"] {
            let refused = try_run(
                &mut admin,
                &format!("CREATE USER app IDENTIFIED BY '{weak}'"),
            )
            .unwrap_err();
            assert_eq!(refused.vendor_code(), Some(1819), "{weak}");
        }
        run(&mut admin, "CREATE USER app IDENTIFIED BY 'Long&Enough1'");
        assert_eq!(
            run(&mut admin, "SHOW VARIABLES LIKE 'validate_password.length'"),
            "Variable_name|Value\nvalidate_password.length|10\nSELECT 1"
        );
        assert!(try_run(&mut admin, "SET GLOBAL validate_password.policy = 'fierce'").is_err());
        run(
            &mut admin,
            "UNINSTALL COMPONENT 'file://component_validate_password'",
        );
        run(&mut admin, "CREATE USER other IDENTIFIED BY 'weak'");
    }

    #[test]
    fn a_profile_rules_the_accounts_that_follow_it() {
        let store = MemoryStore::default();
        let mut admin = Session::with_dialect(&store, Dialect::Oracle);
        run(
            &mut admin,
            "CREATE PROFILE strict LIMIT FAILED_LOGIN_ATTEMPTS 1 PASSWORD_LOCK_TIME 1/24 PASSWORD_LIFE_TIME 90 PASSWORD_VERIFY_FUNCTION ora12c_strong_verify_function",
        );
        let weak = try_run(
            &mut admin,
            "CREATE USER hr IDENTIFIED BY \"weakling\" PROFILE strict",
        )
        .unwrap_err();
        assert_eq!(weak.vendor_code(), Some(28003));
        run(
            &mut admin,
            "CREATE USER hr IDENTIFIED BY \"Str0ng&Pa55!\" PROFILE strict",
        );
        assert!(!signs_in(&store, "hr", "guess"));
        assert!(!signs_in(&store, "hr", "Str0ng&Pa55!"));
        assert_eq!(
            try_run(&mut admin, "DROP PROFILE strict")
                .unwrap_err()
                .vendor_code(),
            Some(2382)
        );
        run(&mut admin, "DROP PROFILE strict CASCADE");
    }

    #[test]
    fn a_role_may_inherit_nothing_and_manage_others() {
        let store = MemoryStore::default();
        let mut owner = Session::new(&store);
        run(
            &mut owner,
            "CREATE TABLE ledger (id int PRIMARY KEY); CREATE ROLE reader; GRANT SELECT ON ledger TO reader;
             CREATE ROLE clerk LOGIN NOINHERIT; GRANT reader TO clerk;
             CREATE ROLE manager LOGIN CREATEROLE; CREATE ROLE head LOGIN; GRANT reader TO head WITH ADMIN OPTION;
             CREATE ROLE past LOGIN PASSWORD 'x' VALID UNTIL '2001-01-01'",
        );
        assert!(!signs_in(&store, "past", "x"));
        let mut clerk = Session::new(&store);
        clerk.identify_role("clerk", "eggdb").unwrap();
        assert!(try_run(&mut clerk, "SELECT * FROM ledger").is_err());
        run(&mut clerk, "SET ROLE reader");
        run(&mut clerk, "SELECT * FROM ledger");
        let mut manager = Session::new(&store);
        manager.identify_role("manager", "eggdb").unwrap();
        run(&mut manager, "CREATE ROLE intern LOGIN");
        assert!(try_run(&mut manager, "CREATE ROLE boss SUPERUSER").is_err());
        let mut head = Session::new(&store);
        head.identify_role("head", "eggdb").unwrap();
        run(&mut head, "GRANT reader TO intern");
        assert!(try_run(&mut head, "CREATE ROLE other").is_err());
        assert_eq!(
            run(
                &mut owner,
                "SELECT rolname, rolinherit, rolcreaterole FROM pg_roles WHERE rolname IN ('clerk', 'manager') ORDER BY 1"
            ),
            "rolname|rolinherit|rolcreaterole\nclerk|f|f\nmanager|t|t\nSELECT 2"
        );
    }

    #[test]
    fn only_default_roles_are_active_until_others_are_set() {
        let store = MemoryStore::default();
        let mut admin = Session::with_dialect(&store, Dialect::MySql);
        run(&mut admin, "CREATE TABLE sales (id int PRIMARY KEY)");
        for sql in [
            "CREATE ROLE reader",
            "CREATE ROLE writer",
            "GRANT SELECT ON sales TO reader",
            "GRANT INSERT ON sales TO writer",
            "CREATE USER app IDENTIFIED BY 'p'",
            "GRANT reader, writer TO app",
            "SET DEFAULT ROLE reader TO app",
        ] {
            run(&mut admin, sql);
        }
        let mut app = Session::with_dialect(&store, Dialect::MySql);
        app.identify_role("app", "eggdb").unwrap();
        run(&mut app, "SELECT * FROM sales");
        assert!(try_run(&mut app, "INSERT INTO sales VALUES (1)").is_err());
        run(&mut app, "SET ROLE ALL");
        run(&mut app, "INSERT INTO sales VALUES (1)");
        run(&mut app, "SET ROLE NONE");
        assert!(try_run(&mut app, "SELECT * FROM sales").is_err());
        run(&mut app, "SET ROLE DEFAULT");
        run(&mut app, "SELECT * FROM sales");
        assert!(try_run(&mut admin, "SET DEFAULT ROLE stranger TO app").is_err());
    }
}
