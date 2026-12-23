use super::{Block, Session, is_dialect_setting};
use crate::dialect::Dialect;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::session::QueryResult;
use crate::settings::{SettingChange, SettingScope};
use std::sync::Arc;

const SET_LOCAL_OUTSIDE_TRANSACTION: &str =
    "WARNING:  SET LOCAL can only be used in transaction blocks";

impl Session<'_> {
    pub(super) fn settings_follow_transaction(&self) -> bool {
        self.dialect == Dialect::PostgreSql
            && (!matches!(self.block, Block::None)
                || (self.implicit_transaction && !self.statement_stands_alone))
    }

    pub(super) fn change_setting(
        &mut self,
        name: &str,
        value: Option<&str>,
        scope: SettingScope,
    ) -> SqlResult<bool> {
        self.may_change_setting(name)?;
        let follows = self.settings_follow_transaction();
        if scope == SettingScope::Transaction && !follows {
            return Ok(false);
        }
        let remembered = match value {
            Some(_) => None,
            None => self.connection_value(name),
        };
        let value = value.or(remembered.as_deref());
        if follows {
            self.transaction_settings
                .before_change(&self.settings, name, scope);
        }
        Arc::make_mut(&mut self.settings).set(name, value)?;
        Ok(true)
    }

    fn may_change_setting(&mut self, name: &str) -> SqlResult<()> {
        let Some(role) = self.settings.checked_role.clone() else {
            return Ok(());
        };
        if self.dialect != Dialect::PostgreSql || self.settings.is_superuser() {
            return Ok(());
        }
        let Some(parameter) = crate::postgresql_settings::named(name)
            .filter(|parameter| parameter.context == crate::postgresql_settings::Context::Superuser)
        else {
            return Ok(());
        };
        let granted = self.read(|reader, _| {
            crate::roles::holds_object_grant(
                reader,
                &role,
                crate::roles::ObjectKind::Parameter,
                &parameter.name.to_ascii_lowercase(),
                crate::roles::ObjectPrivilege::Set,
                false,
            )
        })?;
        if granted {
            Ok(())
        } else {
            Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to set parameter \"{}\"", parameter.name),
            ))
        }
    }

    pub(super) fn set_statement(
        &mut self,
        name: &str,
        value: Option<&str>,
        scope: SettingScope,
    ) -> SqlResult<QueryResult> {
        let changed = self.change_setting(name, value, scope)?;
        let result = QueryResult::command("SET");
        Ok(if changed {
            result
        } else {
            result.with_notice(SET_LOCAL_OUTSIDE_TRANSACTION.into())
        })
    }

    pub(super) fn apply_routine_setting_changes(
        &mut self,
        changes: Vec<SettingChange>,
    ) -> SqlResult<()> {
        let mut applied = Ok(());
        for change in changes {
            if is_dialect_setting(&change.name) {
                if let Err(error) = self.choose_dialect(change.value.as_deref()) {
                    applied = Err(error);
                }
                continue;
            }
            let _ = self.change_setting(&change.name, change.value.as_deref(), change.scope);
        }
        applied
    }

    pub(super) fn end_transaction_settings(&mut self, committed: bool) {
        if self.transaction_settings.is_empty() {
            return;
        }
        let settings = Arc::make_mut(&mut self.settings);
        if committed {
            self.transaction_settings.commit(settings);
        } else {
            self.transaction_settings.rollback(settings);
        }
    }
}
