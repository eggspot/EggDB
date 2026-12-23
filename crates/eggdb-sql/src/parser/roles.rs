use super::Parser;
use crate::ast::{Name, Statement};
use crate::error::SqlResult;
use crate::lexer::TokenKind;
use crate::roles::{ObjectKind, ObjectPrivilege, Privilege, RoleOptions, RoleStatement};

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
        Ok(Statement::Role(RoleStatement::Settings(crate::roles::RoleSettingStatement {
            role: None,
            database: Some(database),
            change,
            written_as_alter_database: true,
            for_the_server: false,
        })))
    }

    pub(super) fn alter_system(&mut self) -> SqlResult<Statement> {
        self.at += 2;
        let change = self.setting_change()?;
        Ok(Statement::Role(RoleStatement::Settings(crate::roles::RoleSettingStatement {
            role: None,
            database: None,
            change,
            written_as_alter_database: false,
            for_the_server: true,
        })))
    }

    fn role_setting(&mut self, role: Option<String>) -> SqlResult<Statement> {
        let database = if self.take_word("in") {
            self.expect_word("database")?;
            Some(self.name()?.text)
        } else {
            None
        };
        let change = self.setting_change()?;
        Ok(Statement::Role(RoleStatement::Settings(crate::roles::RoleSettingStatement {
            role,
            database,
            change,
            written_as_alter_database: false,
            for_the_server: false,
        })))
    }

    fn setting_change(&mut self) -> SqlResult<crate::roles::SettingChange> {
        Ok(if self.take_word("reset") {
            if self.take_word("all") {
                crate::roles::SettingChange::ResetAll
            } else {
                crate::roles::SettingChange::Reset { name: self.parameter_name()? }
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

    fn role_options(&mut self) -> SqlResult<RoleOptions> {
        let mut options = RoleOptions::default();
        self.take_word("with");
        loop {
            if self.take_word("login") {
                options.login = Some(true);
            } else if self.take_word("nologin") {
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
            } else if [
                "createrole",
                "nocreaterole",
                "inherit",
                "noinherit",
                "replication",
                "noreplication",
            ]
            .iter()
            .any(|word| self.is_word(word))
            {
                self.at += 1;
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
            } else if self.take_word("valid") {
                self.expect_word("until")?;
                self.at += 1;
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
                grantees,
                ..
            }) => Ok(Statement::Role(RoleStatement::Deny {
                privileges,
                columns,
                tables,
                grantees,
            })),
            _ => Err(crate::error::SqlError::not_supported(
                "DENY of anything but table permissions",
            )
            .at(position)),
        }
    }

    fn object_kind_of(target: &str) -> Option<ObjectKind> {
        match target {
            "schema" => Some(ObjectKind::Schema),
            "type" | "domain" => Some(ObjectKind::Type),
            "parameter" => Some(ObjectKind::Parameter),
            "tablespace" => Some(ObjectKind::Tablespace),
            "function" | "procedure" | "routine" => Some(ObjectKind::Routine),
            "sequence" => Some(ObjectKind::Sequence),
            _ => None,
        }
    }

    fn object_privileges(&mut self, granting: bool, kind: ObjectKind) -> SqlResult<Statement> {
        self.at += 1;
        let mut grant_option = false;
        if !granting && self.is_word("grant") {
            self.at += 1;
            self.expect_word("option")?;
            self.expect_word("for")?;
            grant_option = true;
        }
        let mut privileges = Vec::new();
        loop {
            if self.take_word("all") {
                self.take_word("privileges");
                privileges.extend_from_slice(kind.privileges());
            } else if self.take_word("usage") {
                privileges.push(ObjectPrivilege::Usage);
            } else if self.take_word("create") {
                privileges.push(ObjectPrivilege::Create);
            } else if self.take_word("set") {
                privileges.push(ObjectPrivilege::Set);
            } else if self.take_word("alter") {
                self.expect_word("system")?;
                privileges.push(ObjectPrivilege::AlterSystem);
            } else if self.take_word("execute") {
                privileges.push(ObjectPrivilege::Execute);
            } else if self.take_word("select") {
                privileges.push(ObjectPrivilege::Select);
            } else if self.take_word("update") {
                privileges.push(ObjectPrivilege::Update);
            } else {
                return Err(self.unexpected());
            }
            if !self.take(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_word("on")?;
        self.at += 1;
        let mut objects = vec![self.granted_object(kind)?];
        while self.take(&TokenKind::Comma) {
            objects.push(self.granted_object(kind)?);
        }
        if granting || !self.take_word("from") {
            self.expect_word("to")?;
        }
        let mut grantees = vec![self.grantee()?];
        while self.take(&TokenKind::Comma) {
            grantees.push(self.grantee()?);
        }
        if granting && self.take_word("with") {
            self.expect_word("grant")?;
            self.expect_word("option")?;
            grant_option = true;
        }
        if !granting {
            let _ = self.take_word("cascade") || self.take_word("restrict");
        }
        Ok(Statement::Role(RoleStatement::ObjectPrivileges {
            granting,
            grant_option,
            kind,
            privileges,
            objects,
            grantees,
        }))
    }

    fn granted_object(&mut self, kind: ObjectKind) -> SqlResult<String> {
        let first = self.name()?.text;
        if kind == ObjectKind::Sequence {
            return Ok(match self.take(&TokenKind::Dot) {
                true => crate::schemas::qualified(&first, &self.name()?.text),
                false => first,
            });
        }
        if kind != ObjectKind::Routine {
            return Ok(first);
        }
        let qualified = match self.take(&TokenKind::Dot) {
            true => format!("{first}.{}", self.name()?.text),
            false => format!("{}.{first}", crate::schemas::DEFAULT_SCHEMA),
        };
        if self.peek_kind() == &TokenKind::LeftParen {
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
        Ok(qualified)
    }

    pub(super) fn grant_or_revoke_privileges(&mut self, granting: bool) -> SqlResult<Statement> {
        if let Some(kind) = self
            .privileges_target()
            .as_deref()
            .and_then(Self::object_kind_of)
            .filter(|_| !self.sqlserver() && !self.mysql())
        {
            return self.object_privileges(granting, kind);
        }
        if let Some(target) = self.privileges_target().filter(|target| {
            matches!(
                target.as_str(),
                "schema"
                    | "database"
                    | "sequence"
                    | "function"
                    | "procedure"
                    | "routine"
                    | "language"
                    | "type"
                    | "domain"
                    | "tablespace"
                    | "foreign"
                    | "large"
                    | "all sequences"
                    | "all functions"
                    | "all procedures"
                    | "all routines"
            )
        }) {
            let tag = if granting { "GRANT" } else { "REVOKE" };
            self.skip_statement();
            return Ok(Statement::Ignored {
                tag,
                notice: Some(format!(
                    "WARNING:  {tag} on a {target} was accepted and ignored: EggDB checks privileges on tables only so far"
                )),
            });
        }
        self.at += 1;
        let mut grant_option = false;
        if !granting && self.is_word("grant") {
            self.at += 1;
            self.expect_word("option")?;
            self.expect_word("for")?;
            grant_option = true;
        }
        let mut privileges = Vec::new();
        let mut columns = Vec::new();
        let mut role_names = Vec::new();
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
                }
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
        if !role_names.is_empty() && !(privileges.is_empty() && columns.is_empty()) {
            return Err(self.unexpected());
        }
        if role_names.is_empty() {
            self.expect_word("on")?;
            if self.take_word("all") {
                return Err(self.not_supported(if granting {
                    "GRANT ON ALL TABLES IN SCHEMA"
                } else {
                    "REVOKE ON ALL TABLES IN SCHEMA"
                }));
            }
            if self.is_word("schema")
                || self.is_word("database")
                || self.is_word("sequence")
                || self.is_word("function")
                || self.is_word("procedure")
            {
                return Err(self.not_supported(&format!(
                    "privileges on a {}",
                    self.text
                        .get(self.peek().start..self.peek().end)
                        .unwrap_or("")
                )));
            }
            self.take_word("table");
            if self.sqlserver() && self.is_word("object") {
                self.at += 1;
                self.expect(&TokenKind::DoubleColon)?;
            }
        }
        let mut tables = Vec::new();
        if role_names.is_empty() {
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
        if granting || !self.take_word("from") {
            self.expect_word("to")?;
        }
        let mut grantees = vec![self.grantee()?];
        while self.take(&TokenKind::Comma) {
            grantees.push(self.grantee()?);
        }
        if granting && self.take_word("with") {
            if self.take_word("grant") {
                grant_option = true;
            } else if !self.take_word("admin") {
                return Err(self.unexpected());
            }
            self.expect_word("option")?;
        }
        if !granting {
            let _ = self.take_word("cascade") || self.take_word("restrict");
        }
        Ok(Statement::Role(if role_names.is_empty() {
            RoleStatement::Privileges {
                granting,
                privileges,
                columns,
                tables,
                grantees,
                grant_option,
            }
        } else {
            RoleStatement::Membership {
                granting,
                roles: role_names,
                members: grantees,
            }
        }))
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
        Ok(self.role_name()?.text)
    }
}
