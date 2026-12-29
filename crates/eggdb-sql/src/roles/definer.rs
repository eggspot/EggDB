use super::object_grants::ObjectKind;
use super::{object_owner, stored_role};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::routines::RoutineDefinition;
use crate::settings::Settings;
use crate::store::KeyValueRead;
use std::cell::RefCell;
use std::sync::Arc;

/// The name of the setting that keeps the user of a Transact-SQL routine's `EXECUTE AS 'user'`.
pub(crate) const IMPERSONATED: &str = "execute_as";

/// The user `definition` runs as: its owner, or the one its `EXECUTE AS` names, whom the owner
/// must be allowed to impersonate.
fn run_as(reader: &dyn KeyValueRead, definition: &RoutineDefinition) -> SqlResult<Option<String>> {
    let owner = object_owner(reader, ObjectKind::Routine, owned_name(definition))?;
    let impersonated = definition
        .settings
        .iter()
        .find(|(name, _)| name == IMPERSONATED)
        .map(|(_, user)| user);
    let Some(user) = impersonated else {
        return Ok(owner);
    };
    if user == "dbo" {
        return Ok(None);
    }
    let allowed = match &owner {
        None => true,
        Some(owner) => {
            super::role_closure(reader, owner)?.contains(user)
                || stored_role(reader, owner)?.is_some_and(|role| role.superuser)
        }
    };
    if !allowed || stored_role(reader, user)?.is_none() {
        return Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!(
                "Cannot execute as the user '{user}', because it does not exist or you do not have permission."
            ),
        )
        .with_sqlserver_code(15517));
    }
    Ok(Some(user.clone()))
}

/// The settings a routine created with `SECURITY DEFINER` (`SQL SECURITY DEFINER`, `AUTHID
/// DEFINER`, `EXECUTE AS OWNER`) runs with: its owner is the current user and its owner's rights
/// are checked, while the session's user stays who it is. `None` when the caller's own settings
/// already say so, or the routine runs as its caller.
pub(crate) fn definer_settings(
    reader: &dyn KeyValueRead,
    caller: &Settings,
    definition: &RoutineDefinition,
) -> SqlResult<Option<Arc<Settings>>> {
    if !definition.security_definer {
        return Ok(None);
    }
    let owner = run_as(reader, definition)?;
    let settings = settings_of_owner(reader, caller, owner.as_deref())?;
    let changes = settings.checked_role != caller.checked_role
        || (owner.is_some() && settings.set_role() != caller.set_role());
    Ok(changes.then(|| Arc::new(settings)))
}

/// `caller`'s settings with the rights and the name of `owner`; the server's own user when there
/// is none.
pub(crate) fn settings_of_owner(
    reader: &dyn KeyValueRead,
    caller: &Settings,
    owner: Option<&str>,
) -> SqlResult<Settings> {
    let superuser = match owner {
        None => true,
        Some(owner) => stored_role(reader, owner)?.is_some_and(|role| role.superuser),
    };
    let mut settings = caller.clone();
    let name = owner.map_or_else(crate::settings::server_user, str::to_owned);
    settings.act_as(&name, superuser);
    Ok(settings)
}

/// The name a routine's owner is stored under: its package's for a package's own.
pub(crate) fn owned_name(definition: &RoutineDefinition) -> &str {
    definition
        .plsql
        .as_ref()
        .and_then(|plsql| plsql.package.as_deref())
        .unwrap_or(&definition.name)
}

/// What a routine's definer rights change until they are left: the role the statement's checks,
/// its sequences and its catalog functions see.
pub(crate) struct DefinerRights {
    _context: crate::constraints::ContextGuard,
    _catalog: crate::pg_catalog::EnteredStatement,
    sequences: crate::sequences::CallerRights,
}

impl DefinerRights {
    pub(crate) fn enter(reader: &dyn KeyValueRead, settings: &Arc<Settings>) -> SqlResult<Self> {
        let sequences = crate::sequences::enter_rights(reader, settings.checked_role.clone())?;
        Ok(Self {
            _context: crate::constraints::enter_as(super::ActingRole::of(settings)),
            _catalog: crate::pg_catalog::enter_statement(false, settings),
            sequences,
        })
    }

    pub(crate) fn leave(self, reader: &dyn KeyValueRead) -> SqlResult<()> {
        crate::sequences::leave_rights(reader, self.sequences)
    }
}

/// The owner a running Transact-SQL routine shares with the objects it may use without its
/// caller holding a privilege on them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChainOwner(Option<String>);

thread_local! {
    static OWNERSHIP_CHAIN: RefCell<Option<ChainOwner>> = const { RefCell::new(None) };
}

pub(crate) struct OwnershipChain(Option<ChainOwner>);

impl Drop for OwnershipChain {
    fn drop(&mut self) {
        let outer = self.0.take();
        OWNERSHIP_CHAIN.with(|chain| *chain.borrow_mut() = outer);
    }
}

/// Lets the statements of `definition` use the tables and views its owner also owns, as SQL
/// Server's ownership chaining does, when the caller was granted `EXECUTE` on it. A routine that
/// runs as its owner needs no chain.
pub(crate) fn enter_ownership_chain(
    reader: &dyn KeyValueRead,
    checked_role: Option<&str>,
    definition: &RoutineDefinition,
) -> SqlResult<OwnershipChain> {
    let chained = match checked_role {
        Some(role)
            if !definition.security_definer
                && super::object_grants::holds_granted_execute(reader, role, definition)? =>
        {
            let owner = object_owner(reader, ObjectKind::Routine, &definition.name)?;
            Some(ChainOwner(owner))
        }
        _ => None,
    };
    Ok(OwnershipChain(OWNERSHIP_CHAIN.with(|chain| {
        std::mem::replace(&mut *chain.borrow_mut(), chained)
    })))
}

/// Ends the ownership chain for dynamic SQL, whose text the caller's own rights are checked for.
pub(crate) fn break_ownership_chain() -> OwnershipChain {
    OwnershipChain(OWNERSHIP_CHAIN.with(|chain| chain.borrow_mut().take()))
}

/// Whether the running routine's owner owns relation `name` too.
pub(super) fn is_in_ownership_chain(reader: &dyn KeyValueRead, name: &str) -> SqlResult<bool> {
    let chain = OWNERSHIP_CHAIN.with(|chain| chain.borrow().clone());
    match chain {
        Some(ChainOwner(owner)) => Ok(super::owner_of(reader, name)? == owner),
        None => Ok(false),
    }
}
