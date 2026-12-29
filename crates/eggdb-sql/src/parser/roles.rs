use super::Parser;
use crate::ast::{Name, Statement};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::TokenKind;
use crate::roles::accounts::{AccountChanges, DefaultRoles, PasswordPolicy};
use crate::roles::{
    ActivatedRoles, DefaultPrivilegeChange, GrantTerms, ObjectKind, ObjectPrivilege, Privilege,
    RoleOptions, RoleStatement, SchemaReach,
};
use crate::settings::Settings;

const SQLSERVER_PASSWORD_DAYS: u32 = 42;

/// The number a constant expression such as `1/24` stands for.
fn constant_number(expression: &crate::ast::Expr) -> Option<f64> {
    use crate::ast::ExprKind;
    match &expression.kind {
        ExprKind::Constant { value, .. } => value.to_text()?.trim().parse().ok(),
        ExprKind::Binary(operator, left, right) => {
            let (left, right) = (constant_number(left)?, constant_number(right)?);
            match operator {
                crate::ast::BinaryOperator::Divide if right != 0.0 => Some(left / right),
                crate::ast::BinaryOperator::Multiply => Some(left * right),
                _ => None,
            }
        }
        _ => None,
    }
    .filter(|number: &f64| number.is_finite() && *number >= 0.0)
}

impl Parser<'_> {
    pub(super) fn at_role_definition(&self) -> bool {
        self.is_word("role") || self.is_word("user") || (self.sqlserver() && self.is_word("login"))
    }

    pub(super) fn create_role(&mut self) -> SqlResult<Statement> {
        let user = !self.take_word("role");
        if user {
            self.at += 1;
        }
        let if_not_exists = self.if_not_exists()?;
        let name = self.role_name()?;
        let mut options = self.role_options()?;
        if user && options.login.is_none() {
            options.login = Some(true);
        }
        Ok(Statement::Role(RoleStatement::Create {
            name,
            options,
            if_not_exists,
        }))
    }

    pub(super) fn alter_role(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let every_role = self.postgresql() && self.is_word("all") && self.at_role_setting_after(1);
        if every_role {
            self.at += 1;
            return self.role_setting(None);
        }
        let name = self.role_name()?;
        if self.postgresql() && self.at_role_setting_after(0) {
            return self.role_setting(Some(name.text));
        }
        let options = self.role_options()?;
        Ok(Statement::Role(RoleStatement::Alter { name, options }))
    }

    fn at_role_setting_after(&self, ahead: usize) -> bool {
        self.is_word_at(ahead, "set")
            || self.is_word_at(ahead, "reset")
            || (self.is_word_at(ahead, "in") && self.is_word_at(ahead + 1, "database"))
    }

    pub(super) fn alter_database_setting(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let database = self.name()?.text;
        let change = self.setting_change()?;
        Ok(Statement::Role(RoleStatement::Settings(
            crate::roles::RoleSettingStatement {
                role: None,
                database: Some(database),
                change,
                written_as_alter_database: true,
                for_the_server: false,
            },
        )))
    }

    pub(super) fn alter_system(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let change = self.setting_change()?;
        Ok(Statement::Role(RoleStatement::Settings(
            crate::roles::RoleSettingStatement {
                role: None,
                database: None,
                change,
                written_as_alter_database: false,
                for_the_server: true,
            },
        )))
    }

    fn role_setting(&mut self, role: Option<String>) -> SqlResult<Statement> {
        let database = if self.take_word("in") {
            self.expect_word("database")?;
            Some(self.name()?.text)
        } else {
            None
        };
        let change = self.setting_change()?;
        Ok(Statement::Role(RoleStatement::Settings(
            crate::roles::RoleSettingStatement {
                role,
                database,
                change,
                written_as_alter_database: false,
                for_the_server: false,
            },
        )))
    }

    fn setting_change(&mut self) -> SqlResult<crate::roles::SettingChange> {
        Ok(if self.take_word("reset") {
            if self.take_word("all") {
                crate::roles::SettingChange::ResetAll
            } else {
                crate::roles::SettingChange::Reset {
                    name: self.parameter_name()?,
                }
            }
        } else {
            self.expect_word("set")?;
            let name = self.parameter_name()?;
            if self.take_word("from") {
                self.expect_word("current")?;
                let value = self.setting_value_now(&name, false)?.unwrap_or_default();
                return Ok(crate::roles::SettingChange::Set { name, value });
            }
            if !self.take_word("to") && !self.take_operator("=") {
                return Err(self.unexpected());
            }
            match self.setting_value(&name)? {
                Some(value) => crate::roles::SettingChange::Set { name, value },
                None => crate::roles::SettingChange::Reset { name },
            }
        })
    }

    pub(super) fn drop_role(&mut self) -> SqlResult<Statement> {
        self.at += 1;
        let if_exists = self.if_exists()?;
        let mut names = vec![self.role_name()?];
        while self.take(&TokenKind::Comma) {
            names.push(self.role_name()?);
        }
        if self.oracle() {
            self.take_word("cascade");
        }
        Ok(Statement::Role(RoleStatement::Drop { names, if_exists }))
    }

    fn role_name(&mut self) -> SqlResult<Name> {
        if let TokenKind::String(text) = self.peek_kind()
            && self.mysql()
        {
            let text = text.as_ref().to_owned();
            let position = self.position();
            self.at += 1;
            self.skip_mysql_host()?;
            return Ok(Name { text, position });
        }
        let name = self.name()?;
        if self.mysql() {
            self.skip_mysql_host()?;
        }
        Ok(name)
    }

    fn skip_mysql_host(&mut self) -> SqlResult<()> {
        if let TokenKind::Variable(name) = self.peek_kind()
            && !name.starts_with("@@")
        {
            self.at += 1;
            if name.len() == 1 {
                let _ = self.label()?;
            }
        } else if self.take_operator("@") {
            let _ = self.label()?;
        }
        Ok(())
    }

    fn password_text(&mut self) -> SqlResult<Option<String>> {
        if self.take_word("null") {
            return Ok(None);
        }
        match self.peek_kind() {
            TokenKind::String(text) => {
                let text = text.as_ref().to_owned();
                self.at += 1;
                Ok(Some(text))
            }
            TokenKind::Word(_) | TokenKind::QuotedIdentifier(_) if self.oracle() => {
                Ok(Some(self.label()?))
            }
            _ => Err(self.unexpected()),
        }
    }

    /// `{DEFAULT | n}` or `INTERVAL n DAY` in MySQL's account options.
    fn day_count(&mut self) -> SqlResult<Option<u32>> {
        if self.take_word("default") {
            return Ok(None);
        }
        self.take_word("interval");
        let days = self.limit_count()?;
        self.take_word("day");
        Ok(Some(days))
    }

    /// `ON` or `OFF` after an equals sign.
    fn switch_given(&mut self) -> SqlResult<bool> {
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        if self.take_word("on") {
            return Ok(true);
        }
        self.expect_word("off").map(|()| false)
    }

    /// One option of an account beside its rights: what PostgreSQL, MySQL, Oracle and SQL Server
    /// let `CREATE` and `ALTER USER`, `ROLE` and `LOGIN` say of its password, its locks and its
    /// roles. Whether there was one.
    fn account_option(&mut self, changes: &mut AccountChanges) -> SqlResult<bool> {
        for (word, change) in [("createrole", true), ("nocreaterole", false)] {
            if self.take_word(word) {
                changes.creates_roles = Some(change);
                return Ok(true);
            }
        }
        for (word, change) in [("inherit", true), ("noinherit", false)] {
            if self.take_word(word) {
                changes.inherits = Some(change);
                return Ok(true);
            }
        }
        for (word, change) in [("replication", true), ("noreplication", false)] {
            if self.take_word(word) {
                changes.replicates = Some(change);
                return Ok(true);
            }
        }
        if self.take_word("valid") {
            self.expect_word("until")?;
            let position = self.position();
            let text = self.take_text().ok_or_else(|| self.unexpected())?;
            changes.valid_until = Some(match text.trim().to_ascii_lowercase().as_str() {
                "infinity" => None,
                _ => Some(
                    crate::datetime::parse_timestamp(&text, true)
                        .map_err(|error| error.at(position))?,
                ),
            });
            return Ok(true);
        }
        if self.postgresql()
            && (self.is_word("role") || self.is_word("admin") || self.is_word("user"))
        {
            let administers = self.is_word("admin");
            self.at += 1;
            let mut members = vec![self.role_name()?.text];
            while self.take(&TokenKind::Comma) {
                members.push(self.role_name()?.text);
            }
            match administers {
                true => changes.administrators = members,
                false => changes.members = members,
            }
            return Ok(true);
        }
        if self.take_words(&["account", "lock"]) {
            changes.locked = Some(true);
        } else if self.take_words(&["account", "unlock"]) {
            changes.locked = Some(false);
        } else if self.oracle() && self.take_word("profile") {
            changes.profile = Some(self.name()?.text);
        } else if (self.mysql() || self.oracle())
            && self.is_word("password")
            && self.is_word_at(1, "expire")
        {
            self.at += 2;
            if self.take_word("never") {
                changes.policy.lifetime_days = Some(0);
            } else if self.is_word("interval") || self.is_word("default") {
                changes.policy.lifetime_days = self.day_count()?;
            } else {
                changes.must_change = Some(true);
            }
        } else if self.mysql() && self.take_words(&["password", "history"]) {
            changes.policy.reuse_times = self.day_count()?;
        } else if self.mysql() && self.take_words(&["password", "reuse", "interval"]) {
            changes.policy.reuse_days = self.day_count()?;
        } else if self.mysql() && self.take_words(&["password", "require", "current"]) {
            let _ = self.take_word("default") || self.take_word("optional");
        } else if self.mysql() && self.take_word("failed_login_attempts") {
            changes.policy.failed_attempts = Some(self.limit_count()?);
        } else if self.mysql() && self.take_word("password_lock_time") {
            changes.policy.lock_seconds = Some(match self.take_word("unbounded") {
                true => 0,
                false => self.limit_count()?.saturating_mul(86_400),
            });
        } else if self.mysql() && self.take_words(&["retain", "current", "password"]) {
            changes.keeps_password = true;
        } else if self.mysql() && self.take_words(&["discard", "old", "password"]) {
            changes.drops_second = true;
        } else if self.mysql() && self.take_words(&["default", "role"]) {
            changes.default_roles = Some(self.default_role_list()?);
        } else if self.sqlserver() && self.take_word("must_change") {
            changes.must_change = Some(true);
        } else if self.sqlserver() && self.take_word("unlock") {
            changes.locked = Some(false);
        } else if self.sqlserver() && (self.is_word("enable") || self.is_word("disable")) {
            changes.locked = Some(self.is_word("disable"));
            self.at += 1;
        } else if self.sqlserver() && self.take_word("check_policy") {
            changes.policy.windows_rules = Some(u32::from(self.switch_given()?));
        } else if self.sqlserver() && self.take_word("check_expiration") {
            changes.policy.lifetime_days = Some(if self.switch_given()? {
                SQLSERVER_PASSWORD_DAYS
            } else {
                0
            });
        } else if self.sqlserver() && self.take_word("old_password") {
            self.take_operator("=");
            changes.old_password = self.password_text()?;
        } else if self.sqlserver()
            && [
                "default_database",
                "default_language",
                "default_schema",
                "sid",
                "name",
            ]
            .iter()
            .any(|word| self.is_word(word))
            && self.peek_kind_at(1) == &TokenKind::Operator("=")
        {
            if self.is_word("name") {
                return Err(self.not_supported("renaming a login"));
            }
            self.at += 3;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// `NONE`, `ALL` or a list of roles.
    fn default_role_list(&mut self) -> SqlResult<DefaultRoles> {
        if self.take_word("none") {
            return Ok(DefaultRoles::None);
        }
        if self.take_word("all") {
            return Ok(DefaultRoles::All);
        }
        self.role_names().map(DefaultRoles::Named)
    }

    fn role_names(&mut self) -> SqlResult<Vec<String>> {
        let mut names = vec![self.role_name()?.text];
        while self.take(&TokenKind::Comma) {
            names.push(self.role_name()?.text);
        }
        Ok(names)
    }

    /// MySQL's `SET ROLE ...`, `SET DEFAULT ROLE ... TO ...` and `SET PASSWORD [FOR user] = '...'`,
    /// after `SET`.
    pub(super) fn mysql_set_account(&mut self) -> SqlResult<Statement> {
        if self.take_words(&["default", "role"]) {
            let roles = self.default_role_list()?;
            self.expect_word("to")?;
            return Ok(Statement::Role(RoleStatement::DefaultRoles {
                users: self.role_names()?,
                roles,
            }));
        }
        if self.take_word("role") {
            let roles = if self.take_word("default") {
                ActivatedRoles::Default
            } else if self.take_word("none") {
                ActivatedRoles::None
            } else if self.take_word("all") {
                match self.take_word("except") {
                    true => ActivatedRoles::AllBut(self.role_names()?),
                    false => ActivatedRoles::AllBut(Vec::new()),
                }
            } else {
                ActivatedRoles::Named(self.role_names()?)
            };
            return Ok(Statement::Role(RoleStatement::ActivateRoles(roles)));
        }
        let position = self.position();
        self.expect_word("password")?;
        let name = if self.take_word("for") {
            self.role_name()?
        } else {
            let user = self.settings_or_default(|settings| settings.current_user());
            crate::ast::Name {
                text: user,
                position,
            }
        };
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        let mut options = RoleOptions {
            password: Some(self.password_text()?),
            ..RoleOptions::default()
        };
        if self.take_words(&["retain", "current", "password"]) {
            options.account.keeps_password = true;
        }
        Ok(Statement::Role(RoleStatement::Alter { name, options }))
    }

    /// Oracle's `CREATE`, `ALTER` and `DROP PROFILE`.
    pub(super) fn oracle_profile(&mut self) -> SqlResult<Statement> {
        let creating = self.is_word("create");
        let dropping = self.is_word("drop");
        self.at += 2;
        let name = match self.take_word("default") {
            true => crate::roles::accounts::DEFAULT_PROFILE.to_owned(),
            false => self.name()?.text,
        };
        if dropping {
            let cascade = self.take_word("cascade");
            return Ok(Statement::Role(RoleStatement::DropProfile {
                name,
                cascade,
            }));
        }
        self.expect_word("limit")?;
        let mut policy = PasswordPolicy::default();
        while let TokenKind::Word(limit) = self.peek_kind() {
            let limit = limit.to_ascii_lowercase();
            self.at += 1;
            self.profile_limit(&limit, &mut policy)?;
        }
        Ok(Statement::Role(RoleStatement::ChangeProfile {
            name,
            creating,
            policy,
        }))
    }

    fn profile_limit(&mut self, limit: &str, policy: &mut PasswordPolicy) -> SqlResult<()> {
        let is_text_limit = limit == "password_verify_function";
        if self.take_word("default") {
            return Ok(());
        }
        if is_text_limit {
            let position = self.position();
            let null = self.take_word("null");
            let function = if null {
                String::new()
            } else {
                self.name()?.text.to_ascii_lowercase()
            };
            let rule = |value: u32| Some(if null { 0 } else { value });
            if !null && !function.starts_with("ora12c") && !function.starts_with("verify_function")
            {
                return Err(self
                    .not_supported("a password function of your own in a profile")
                    .with_hint("Use ORA12C_VERIFY_FUNCTION or ORA12C_STRONG_VERIFY_FUNCTION, whose rules are built in.")
                    .at(position));
            }
            let strong = function.contains("strong");
            policy.least_length = rule(if strong { 9 } else { 8 });
            policy.least_mixed_case = rule(if strong { 2 } else { 0 });
            policy.least_digits = rule(if strong { 2 } else { 1 });
            policy.least_special = rule(if strong { 2 } else { 1 });
            policy.differs_from_name = rule(1);
            return Ok(());
        }
        let start = self.position();
        let amount = if self.take_word("unlimited") {
            None
        } else {
            let expression = self.expression()?;
            Some(constant_number(&expression).ok_or_else(|| {
                SqlError::syntax("invalid resource limit", start).with_oracle_code(2376)
            })?)
        };
        let days = |amount: Option<f64>| Some(amount.map_or(0, |days| days.ceil() as u32));
        match limit {
            "failed_login_attempts" => policy.failed_attempts = days(amount),
            "password_life_time" => policy.lifetime_days = days(amount),
            "password_grace_time" => policy.grace_days = days(amount),
            "password_reuse_time" => {
                policy.reuse_days = Some(amount.map_or(0, |days| days.ceil() as u32))
            }
            "password_reuse_max" => policy.reuse_times = days(amount),
            "password_lock_time" => {
                policy.lock_seconds =
                    Some(amount.map_or(0, |days| (days * 86_400.0).max(1.0) as u32))
            }
            "sessions_per_user"
            | "cpu_per_session"
            | "cpu_per_call"
            | "connect_time"
            | "idle_time"
            | "logical_reads_per_session"
            | "logical_reads_per_call"
            | "composite_limit"
            | "private_sga"
            | "inactive_account_time"
            | "password_rollover_time" => {
                if amount.is_some() {
                    return Err(self
                        .not_supported(&format!("the profile limit {}", limit.to_uppercase()))
                        .at(start));
                }
            }
            _ => return Err(self.unexpected()),
        }
        Ok(())
    }

    fn role_options(&mut self) -> SqlResult<RoleOptions> {
        let mut options = RoleOptions::default();
        self.take_word("with");
        loop {
            if self.take_word("login") {
                options.login = Some(true);
            } else if self.take_word("nologin") {
                options.login = Some(false);
            } else if self.sqlserver() && self.is_word("without") && self.is_word_at(1, "login") {
                self.at += 2;
                options.login = Some(false);
            } else if self.take_word("superuser") {
                options.superuser = Some(true);
            } else if self.take_word("nosuperuser") {
                options.superuser = Some(false);
            } else if self.take_word("password") {
                self.take_operator("=");
                options.password = Some(self.password_text()?);
            } else if self.take_word("encrypted") {
                self.expect_word("password")?;
                options.password = Some(self.password_text()?);
            } else if self.take_word("identified") {
                self.expect_word("by")?;
                options.password = Some(self.password_text()?);
            } else if self.take_word("in") {
                self.expect_word("role")?;
                options.member_of.push(self.role_name()?.text);
                while self.take(&TokenKind::Comma) {
                    options.member_of.push(self.role_name()?.text);
                }
            } else if self.take_word("createdb") {
                options.create_database = Some(true);
            } else if self.take_word("nocreatedb") {
                options.create_database = Some(false);
            } else if self.take_word("bypassrls") {
                options.bypass_row_security = Some(true);
            } else if self.take_word("nobypassrls") {
                options.bypass_row_security = Some(false);
            } else if self.account_option(&mut options.account)? {
                continue;
            } else if self.take_word("max_queries_per_hour") {
                options.limits.queries_per_hour = Some(self.limit_count()?);
            } else if self.take_word("max_updates_per_hour") {
                options.limits.updates_per_hour = Some(self.limit_count()?);
            } else if self.take_word("max_connections_per_hour") {
                options.limits.connections_per_hour = Some(self.limit_count()?);
            } else if self.take_word("max_user_connections") {
                options.limits.connections = Some(self.limit_count()?);
            } else if self.mysql() && self.take_word("with") {
            } else if self.take_word("connection") {
                self.expect_word("limit")?;
                options.limits.connections = Some(if self.take_operator("-") {
                    self.limit_count()?;
                    0
                } else {
                    self.limit_count()?
                });
            } else if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        Ok(options)
    }

    fn privileges_target(&self) -> Option<String> {
        let mut at = self.at;
        loop {
            match &self.tokens.get(at)?.kind {
                TokenKind::Semicolon | TokenKind::End => return None,
                TokenKind::Word(word) if word.as_ref() == "on" => {
                    let TokenKind::Word(target) = &self.tokens.get(at + 1)?.kind else {
                        return None;
                    };
                    if target.as_ref() != "all" {
                        return Some(target.as_ref().to_owned());
                    }
                    return match &self.tokens.get(at + 2)?.kind {
                        TokenKind::Word(kind) => Some(format!("all {}", kind.as_ref())),
                        _ => None,
                    };
                }
                _ => at += 1,
            }
        }
    }

    pub(super) fn sqlserver_deny(&mut self) -> SqlResult<Statement> {
        let position = self.position();
        match self.grant_or_revoke_privileges(true)? {
            Statement::Role(RoleStatement::Privileges {
                privileges,
                columns,
                tables,
                reach,
                grantees,
                ..
            }) => Ok(Statement::Role(RoleStatement::Deny {
                privileges,
                columns,
                tables,
                reach,
                grantees,
            })),
            _ => Err(crate::error::SqlError::not_supported(
                "DENY of anything but table permissions",
            )
            .at(position)),
        }
    }

    fn object_kind_of(&self, target: &str) -> Option<ObjectKind> {
        match target {
            "function" | "procedure" | "routine" => Some(ObjectKind::Routine),
            _ if self.sqlserver() || self.mysql() => None,
            "schema" => Some(ObjectKind::Schema),
            "type" | "domain" => Some(ObjectKind::Type),
            "parameter" => Some(ObjectKind::Parameter),
            "tablespace" => Some(ObjectKind::Tablespace),
            "sequence" | "all sequences" => Some(ObjectKind::Sequence),
            "database" => Some(ObjectKind::Database),
            "all functions" | "all procedures" | "all routines" => Some(ObjectKind::Routine),
            _ => None,
        }
    }

    /// `GRANT OPTION FOR`, which a `REVOKE` may begin with.
    fn grant_option_for(&mut self, granting: bool) -> SqlResult<bool> {
        if granting || !self.is_word("grant") {
            return Ok(false);
        }
        self.at += 1;
        self.expect_word("option")?;
        self.expect_word("for")?;
        Ok(true)
    }

    fn object_privilege(&mut self, kind: ObjectKind) -> SqlResult<Vec<ObjectPrivilege>> {
        if self.take_word("all") {
            self.take_word("privileges");
            return Ok(kind.privileges().to_vec());
        }
        if self.is_word("alter") && self.is_word_at(1, "routine") {
            self.at += 2;
            return Ok(Vec::new());
        }
        if self.take_word("alter") {
            self.expect_word("system")?;
            return Ok(vec![ObjectPrivilege::AlterSystem]);
        }
        let word = match self.peek_kind() {
            TokenKind::Word(word) => word.as_ref().to_owned(),
            _ => return Err(self.unexpected()),
        };
        let privilege = match word.as_str() {
            "usage" => ObjectPrivilege::Usage,
            "create" => ObjectPrivilege::Create,
            "set" => ObjectPrivilege::Set,
            "execute" => ObjectPrivilege::Execute,
            "select" => ObjectPrivilege::Select,
            "update" => ObjectPrivilege::Update,
            "connect" => ObjectPrivilege::Connect,
            "temporary" | "temp" => ObjectPrivilege::Temporary,
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        Ok(vec![privilege])
    }

    fn object_privileges(&mut self, granting: bool, kind: ObjectKind) -> SqlResult<Statement> {
        self.at += 1;
        let takes_admin_option = !granting && self.take_words(&["admin", "option", "for"]);
        let mut grant_option = self.grant_option_for(granting)?;
        let mut privileges = self.object_privilege(kind)?;
        while self.take(&TokenKind::Comma) {
            privileges.extend(self.object_privilege(kind)?);
        }
        self.expect_word("on")?;
        let mut objects = Vec::new();
        let mut reach = SchemaReach::default();
        if self.take_word("all") {
            self.at += 1;
            reach.existing_in = self.schemas_after_in()?;
        } else {
            self.at += 1;
            objects.push(self.granted_object(kind)?);
            while self.take(&TokenKind::Comma) {
                objects.push(self.granted_object(kind)?);
            }
        }
        let (grantees, terms) = self.grantees_and_terms(granting, &mut grant_option)?;
        Ok(Statement::Role(RoleStatement::ObjectPrivileges {
            granting,
            grant_option,
            kind,
            privileges,
            objects,
            reach,
            grantees,
            terms,
        }))
    }

    fn schemas_after_in(&mut self) -> SqlResult<Vec<String>> {
        self.expect_word("in")?;
        self.expect_word("schema")?;
        let mut schemas = vec![self.name()?.text];
        while self.take(&TokenKind::Comma) {
            schemas.push(self.name()?.text);
        }
        Ok(schemas)
    }

    fn granted_by(
        &mut self,
        grantees: Vec<String>,
        mut terms: GrantTerms,
    ) -> SqlResult<(Vec<String>, GrantTerms)> {
        if self.take_word("granted") {
            self.expect_word("by")?;
            terms.granted_by = Some(self.role_spec()?);
        }
        Ok((grantees, terms))
    }

    /// `TO grantees [WITH GRANT OPTION] [GRANTED BY role]` or `FROM grantees [GRANTED BY role]
    /// [CASCADE | RESTRICT]`.
    fn grantees_and_terms(
        &mut self,
        granting: bool,
        grant_option: &mut bool,
    ) -> SqlResult<(Vec<String>, GrantTerms)> {
        if granting || !self.take_word("from") {
            self.expect_word("to")?;
        }
        let mut grantees = vec![self.grantee()?];
        while self.take(&TokenKind::Comma) {
            grantees.push(self.grantee()?);
        }
        let mut terms = GrantTerms {
            every_grantor: self.mysql() || self.oracle(),
            ..GrantTerms::default()
        };
        if granting && self.take_word("with") {
            if self.take_word("grant") {
                *grant_option = true;
            } else if self.take_word("admin") {
                terms.admin_option = !self.take_word("false");
                if self.take_word("true") || !terms.admin_option {
                    return self.granted_by(grantees, terms);
                }
            } else if !self.take_word("hierarchy") {
                return Err(self.unexpected());
            }
            self.expect_word("option")?;
        }
        if self.take_word("granted") {
            self.expect_word("by")?;
            terms.granted_by = Some(self.role_spec()?);
        }
        if !granting {
            terms.cascade = self.take_word("cascade");
            if terms.cascade {
                self.take_word("constraints");
            } else {
                self.take_word("restrict");
            }
        }
        if self.sqlserver() && self.take_word("as") {
            terms.granted_by = Some(self.role_spec()?);
        }
        Ok((grantees, terms))
    }

    /// The schema a name written before a dot is, in this dialect: MySQL's current database and
    /// SQL Server's `dbo` are the public schema.
    fn granted_schema(&self, written: &str) -> String {
        let database = self
            .settings
            .map(|settings| settings.database.clone())
            .unwrap_or_default();
        let is_default = (self.mysql() && written.eq_ignore_ascii_case(&database))
            || (self.sqlserver() && written.eq_ignore_ascii_case("dbo"));
        match is_default {
            true => crate::schemas::DEFAULT_SCHEMA.to_owned(),
            false => written.replace("\\_", "_").replace("\\%", "%"),
        }
    }

    fn granted_object(&mut self, kind: ObjectKind) -> SqlResult<String> {
        let first = self.name()?.text;
        let has_schema = matches!(
            kind,
            ObjectKind::Sequence | ObjectKind::Routine | ObjectKind::Type
        );
        if !has_schema {
            return Ok(first);
        }
        let written = match self.take(&TokenKind::Dot) {
            true => {
                let schema = self.granted_schema(&first);
                crate::schemas::written_qualified(&schema, &self.name()?.text)
            }
            false => first,
        };
        if kind == ObjectKind::Routine && self.peek_kind() == &TokenKind::LeftParen {
            let mut depth = 0usize;
            loop {
                match self.peek_kind() {
                    TokenKind::LeftParen => depth += 1,
                    TokenKind::RightParen => depth = depth.saturating_sub(1),
                    TokenKind::Semicolon | TokenKind::End => return Err(self.unexpected()),
                    _ => {}
                }
                self.at += 1;
                if depth == 0 {
                    break;
                }
            }
        }
        Ok(written)
    }

    /// The words of a privilege only MySQL or Oracle has, up to the next comma or keyword.
    fn vendor_privilege(&mut self) -> Option<String> {
        const MYSQL: [&str; 24] = [
            "alter",
            "alter routine",
            "create",
            "create role",
            "create routine",
            "create tablespace",
            "create temporary tables",
            "create user",
            "create view",
            "drop",
            "drop role",
            "event",
            "file",
            "index",
            "lock tables",
            "process",
            "reload",
            "replication client",
            "replication slave",
            "show databases",
            "show view",
            "shutdown",
            "super",
            "usage",
        ];
        const ORACLE: [&str; 13] = [
            "create session",
            "create table",
            "create view",
            "create procedure",
            "create sequence",
            "create trigger",
            "create type",
            "create synonym",
            "create public synonym",
            "create materialized view",
            "unlimited tablespace",
            "alter session",
            "debug",
        ];
        let known: &[&str] = match (self.mysql(), self.oracle()) {
            (true, _) => &MYSQL,
            (_, true) => &ORACLE,
            _ => return None,
        };
        let mut words = Vec::new();
        while let TokenKind::Word(word) = self.peek_kind_at(words.len())
            && !matches!(word.as_ref(), "on" | "to" | "from")
        {
            words.push(word.as_ref().to_owned());
        }
        let phrase = words.join(" ");
        if !known.contains(&phrase.as_str()) {
            return None;
        }
        self.at += words.len();
        Some(phrase)
    }

    /// What `ON *.*`, `ON shop.*`, `ON *` and `ON SCHEMA::shop` reach: a whole schema, or every
    /// one when it is empty.
    fn whole_schema(&mut self) -> SqlResult<Option<String>> {
        if self.mysql() && self.take_operator("*") {
            if !self.take(&TokenKind::Dot) {
                return Ok(Some(crate::schemas::DEFAULT_SCHEMA.to_owned()));
            }
            if !self.take_operator("*") {
                return Err(self.unexpected());
            }
            return Ok(Some(String::new()));
        }
        let names_every_table = self.mysql()
            && self.peek_kind_at(1) == &TokenKind::Dot
            && matches!(self.peek_kind_at(2), TokenKind::Operator(word) if *word == "*");
        if names_every_table {
            let schema = self.name()?.text;
            self.at += 2;
            return Ok(Some(self.granted_schema(&schema)));
        }
        if self.sqlserver()
            && self.is_word("schema")
            && self.peek_kind_at(1) == &TokenKind::DoubleColon
        {
            self.at += 2;
            let schema = self.name()?.text;
            return Ok(Some(self.granted_schema(&schema)));
        }
        Ok(None)
    }

    pub(super) fn grant_or_revoke_privileges(&mut self, granting: bool) -> SqlResult<Statement> {
        let target = self.privileges_target();
        if let Some(kind) = target
            .as_deref()
            .and_then(|target| self.object_kind_of(target))
        {
            return self.object_privileges(granting, kind);
        }
        if let Some(target) =
            target.filter(|target| matches!(target.as_str(), "language" | "foreign" | "large"))
        {
            let tag = if granting { "GRANT" } else { "REVOKE" };
            self.skip_statement();
            return Ok(Statement::Ignored {
                tag,
                notice: Some(format!(
                    "WARNING:  {tag} on a {target} was accepted and ignored: every role may use every language, and only superusers use foreign servers"
                )),
            });
        }
        self.at += 1;
        let mut grant_option = self.grant_option_for(granting)?;
        let mut privileges = Vec::new();
        let mut columns = Vec::new();
        let mut role_names = Vec::new();
        let mut reach = SchemaReach::default();
        let mut takes_vendor_privileges = false;
        loop {
            if self.take_word("all") {
                self.take_word("privileges");
                if self.peek_kind() == &TokenKind::LeftParen {
                    let names = self.privilege_columns()?;
                    for privilege in crate::roles::COLUMN_PRIVILEGES {
                        columns.push((privilege, names.clone()));
                    }
                } else {
                    privileges.extend(Privilege::ALL);
                    reach.creates = true;
                    reach.executes = true;
                }
            } else if let Some(phrase) = self.vendor_privilege() {
                takes_vendor_privileges = true;
                reach.creates |= phrase.starts_with("create") && phrase != "create session";
            } else if !self.postgresql() && (self.take_word("execute") || self.take_word("exec")) {
                takes_vendor_privileges = true;
                reach.executes = true;
            } else if let Some(privilege) = self.privilege_word() {
                if self.peek_kind() == &TokenKind::LeftParen {
                    columns.push((privilege, self.privilege_columns()?));
                } else {
                    privileges.push(privilege);
                }
            } else {
                role_names.push(self.role_name()?.text);
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        let names_privileges =
            takes_vendor_privileges || !(privileges.is_empty() && columns.is_empty());
        if !role_names.is_empty() && names_privileges {
            return Err(self.unexpected());
        }
        if !role_names.is_empty() {
            let (members, terms) = self.grantees_and_terms(granting, &mut grant_option)?;
            return Ok(Statement::Role(RoleStatement::Membership {
                granting,
                roles: role_names,
                members,
                admin_option: terms.admin_option || takes_admin_option,
            }));
        }
        let mut tables = Vec::new();
        let on_whole_database = !self.postgresql() && !self.is_word("on");
        if on_whole_database {
            reach.whole = match self.oracle() {
                true => vec![crate::schemas::DEFAULT_SCHEMA.to_owned()],
                false => vec![String::new()],
            };
        } else {
            self.expect_word("on")?;
            if self.take_word("all") {
                self.expect_word("tables")?;
                reach.existing_in = self.schemas_after_in()?;
            } else if self.postgresql()
                && self.is_word("every")
                && self.is_word_at(1, "table")
                && self.is_word_at(2, "in")
            {
                self.at += 3;
                if self.take_word("database") {
                    reach.whole.push(String::new());
                } else {
                    self.expect_word("schema")?;
                    reach.whole.push(self.name()?.text);
                    while self.take(&TokenKind::Comma) {
                        reach.whole.push(self.name()?.text);
                    }
                }
            } else if let Some(schema) = self.whole_schema()? {
                reach.whole.push(schema);
            } else {
                self.take_word("table");
                if self.sqlserver() && self.is_word("object") {
                    self.at += 1;
                    self.expect(&TokenKind::DoubleColon)?;
                }
                let runs_only = reach.executes && privileges.is_empty() && columns.is_empty();
                if runs_only {
                    let object = self.granted_object(ObjectKind::Routine)?;
                    let (grantees, terms) = self.grantees_and_terms(granting, &mut grant_option)?;
                    return Ok(Statement::Role(RoleStatement::ObjectPrivileges {
                        granting,
                        grant_option,
                        kind: ObjectKind::Routine,
                        privileges: vec![ObjectPrivilege::Execute],
                        objects: vec![object],
                        reach: SchemaReach::default(),
                        grantees,
                        terms,
                    }));
                }
                tables.push(self.table_name()?);
                if self.sqlserver() && self.peek_kind() == &TokenKind::LeftParen {
                    let names = self.privilege_columns()?;
                    for privilege in std::mem::take(&mut privileges) {
                        if !crate::roles::COLUMN_PRIVILEGES.contains(&privilege) {
                            return Err(self.not_supported(&format!(
                                "{} on columns",
                                privilege.keyword().to_ascii_uppercase()
                            )));
                        }
                        columns.push((privilege, names.clone()));
                    }
                }
                while self.take(&TokenKind::Comma) {
                    tables.push(self.table_name()?);
                }
            }
        }
        let (grantees, terms) = self.grantees_and_terms(granting, &mut grant_option)?;
        Ok(Statement::Role(RoleStatement::Privileges {
            granting,
            privileges,
            columns,
            tables,
            reach,
            grantees,
            grant_option,
            terms,
        }))
    }

    /// `ALTER DEFAULT PRIVILEGES [FOR ROLE roles] [IN SCHEMA schemas]` with the `GRANT` or
    /// `REVOKE` that new objects get.
    pub(super) fn alter_default_privileges(&mut self) -> SqlResult<Statement> {
        self.at += 3;
        let mut creators = Vec::new();
        let mut schemas = Vec::new();
        loop {
            if self.take_word("for") {
                if !self.take_word("role") {
                    self.expect_word("user")?;
                }
                creators.push(self.role_spec()?);
                while self.take(&TokenKind::Comma) {
                    creators.push(self.role_spec()?);
                }
            } else if self.is_word("in") {
                schemas = self.schemas_after_in()?;
            } else {
                break;
            }
        }
        let granting = self.take_word("grant");
        if !granting {
            self.expect_word("revoke")?;
        }
        let mut grant_option = self.grant_option_for(granting)?;
        let mut words = Vec::new();
        loop {
            let TokenKind::Word(word) = self.peek_kind() else {
                return Err(self.unexpected());
            };
            words.push((word.as_ref().to_owned(), self.position()));
            self.at += 1;
            self.take_word("privileges");
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_word("on")?;
        let kind = match self.peek_kind() {
            TokenKind::Word(word) => match word.as_ref() {
                "tables" => ObjectKind::Relation,
                "sequences" => ObjectKind::Sequence,
                "functions" | "routines" => ObjectKind::Routine,
                "types" => ObjectKind::Type,
                "schemas" => ObjectKind::Schema,
                _ => return Err(self.unexpected()),
            },
            _ => return Err(self.unexpected()),
        };
        self.at += 1;
        let of_kind: Vec<(String, u8)> = match kind {
            ObjectKind::Relation => Privilege::ALL
                .into_iter()
                .map(|privilege| (privilege.keyword().to_owned(), privilege.bit()))
                .collect(),
            _ => kind
                .privileges()
                .iter()
                .map(|privilege| (privilege.name().to_ascii_lowercase(), privilege.bit()))
                .collect(),
        };
        let mut bits = 0;
        for (word, position) in words {
            let known = of_kind
                .iter()
                .filter(|(name, _)| word == "all" || *name == word)
                .fold(0, |bits, (_, bit)| bits | bit);
            if known == 0 {
                return Err(SqlError::new(
                    SqlState::INVALID_GRANT_OPERATION,
                    format!(
                        "invalid privilege type {} for {}",
                        word.to_ascii_uppercase(),
                        kind.keyword()
                    ),
                )
                .at(position));
            }
            bits |= known;
        }
        let (grantees, _) = self.grantees_and_terms(granting, &mut grant_option)?;
        Ok(Statement::Role(RoleStatement::DefaultPrivileges(
            DefaultPrivilegeChange {
                creators,
                schemas,
                kind,
                granting,
                grant_option,
                bits,
                grantees,
            },
        )))
    }

    pub(super) fn reassign_owned(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        self.expect_word("by")?;
        let from = self.role_specs()?;
        self.expect_word("to")?;
        let to = self.role_spec()?;
        Ok(Statement::Role(RoleStatement::ReassignOwned { from, to }))
    }

    pub(super) fn drop_owned(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        self.expect_word("by")?;
        let roles = self.role_specs()?;
        let _ = self.take_word("cascade") || self.take_word("restrict");
        Ok(Statement::Role(RoleStatement::DropOwned { roles }))
    }

    fn role_specs(&mut self) -> SqlResult<Vec<String>> {
        let mut roles = vec![self.role_spec()?];
        while self.take(&TokenKind::Comma) {
            roles.push(self.role_spec()?);
        }
        Ok(roles)
    }

    /// A role's name, or `CURRENT_USER`, `CURRENT_ROLE` or `SESSION_USER`.
    pub(super) fn role_spec(&mut self) -> SqlResult<String> {
        if self.take_word("current_user") || self.take_word("current_role") {
            return Ok(self
                .settings
                .map_or_else(crate::settings::server_user, Settings::current_user));
        }
        if self.take_word("session_user") {
            return Ok(self
                .settings
                .and_then(|settings| settings.get("session_authorization").ok())
                .unwrap_or_else(crate::settings::server_user));
        }
        Ok(self.role_name()?.text)
    }

    /// `OWNER TO role`, after its `OWNER`, for the object `name`.
    pub(super) fn owner_to(
        &mut self,
        kind: ObjectKind,
        name: Name,
        if_exists: bool,
        tag: &'static str,
    ) -> SqlResult<Statement> {
        self.expect_word("to")?;
        let owner = self.role_spec()?;
        Ok(Statement::Role(RoleStatement::OwnerTo {
            kind,
            name,
            owner,
            if_exists,
            tag,
        }))
    }

    /// Transact-SQL's `ALTER AUTHORIZATION ON [class::]name TO principal`.
    pub(super) fn sqlserver_alter_authorization(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        self.expect_word("on")?;
        let class = match (self.peek_kind(), self.peek_kind_at(1)) {
            (TokenKind::Word(word), TokenKind::DoubleColon) => Some(word.as_ref().to_owned()),
            _ => None,
        };
        if class.is_some() {
            self.at += 2;
        }
        let (kind, name) = match class.as_deref() {
            None | Some("object") => (ObjectKind::Relation, self.table_name()?),
            Some("type") => (ObjectKind::Type, self.table_name()?),
            Some("schema") => {
                let mut name = self.name()?;
                name.text = self.granted_schema(&name.text);
                (ObjectKind::Schema, name)
            }
            Some(other) => {
                return Err(self.not_supported(&format!("ALTER AUTHORIZATION ON {other}::")));
            }
        };
        self.expect_word("to")?;
        let owner = match self.is_word("schema") && self.is_word_at(1, "owner") {
            true => return Err(self.not_supported("ALTER AUTHORIZATION TO SCHEMA OWNER")),
            false => self.role_spec()?,
        };
        Ok(Statement::Role(RoleStatement::OwnerTo {
            kind,
            name,
            owner,
            if_exists: false,
            tag: "ALTER AUTHORIZATION",
        }))
    }

    /// Transact-SQL's `EXECUTE AS USER = 'name'`, `EXECUTE AS LOGIN = 'name'` and `EXECUTE AS
    /// CALLER`, which last until `REVERT`.
    pub(super) fn sqlserver_execute_as(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        if self.take_word("caller") {
            return Ok(self.sqlserver_revert_to_login());
        }
        if !self.take_word("user") {
            self.expect_word("login")?;
        }
        if !self.take_operator("=") {
            return Err(self.unexpected());
        }
        let TokenKind::String(role) = self.peek_kind() else {
            return Err(self.unexpected());
        };
        let role = role.as_ref().to_owned();
        self.at += 1;
        if self.take_word("with") {
            return Err(self.not_supported("EXECUTE AS ... WITH NO REVERT"));
        }
        Ok(Statement::Role(RoleStatement::SetRole {
            role: Some(role),
            reset: false,
        }))
    }

    pub(super) fn sqlserver_revert(&mut self) -> Statement {
        self.at += 1;
        self.sqlserver_revert_to_login()
    }

    fn sqlserver_revert_to_login(&self) -> Statement {
        Statement::Role(RoleStatement::SetRole {
            role: None,
            reset: true,
        })
    }

    fn limit_count(&mut self) -> SqlResult<u32> {
        match self.peek_kind() {
            TokenKind::Integer(text) => {
                let count = text.parse::<u32>().map_err(|_| self.unexpected())?;
                self.at += 1;
                Ok(count)
            }
            _ => Err(self.unexpected()),
        }
    }

    fn privilege_columns(&mut self) -> SqlResult<Vec<Name>> {
        self.expect(&TokenKind::LeftParen)?;
        let mut names = vec![self.name()?];
        while self.take(&TokenKind::Comma) {
            names.push(self.name()?);
        }
        self.expect(&TokenKind::RightParen)?;
        Ok(names)
    }

    fn privilege_word(&mut self) -> Option<Privilege> {
        let privilege = Privilege::ALL
            .into_iter()
            .find(|privilege| self.is_word(privilege.keyword()))?;
        self.at += 1;
        Some(privilege)
    }

    fn grantee(&mut self) -> SqlResult<String> {
        self.take_word("group");
        if self.take_word("public") {
            return Ok(crate::roles::PUBLIC.to_owned());
        }
        self.role_spec()
    }
}
