use crate::ast::Name;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::schemas::base_name;
use crate::session::QueryResult;
use crate::settings::Settings;
use crate::store::{KeyValueRead, KeyValueWrite};
use crate::triggers::SettleUntil;
use std::sync::Arc;

/// The constraints `SET CONSTRAINTS` names, each checked to exist and to be deferrable; `None`
/// for `ALL`.
pub(crate) fn named(
    reader: &dyn KeyValueRead,
    names: Option<&[Name]>,
) -> SqlResult<Option<Vec<String>>> {
    let Some(names) = names else {
        return Ok(None);
    };
    let mut found = Vec::with_capacity(names.len());
    for name in names {
        let base = base_name(&name.text);
        let (state, problem) = match crate::constraints::deferrable_constraint(reader, base)? {
            Some(true) => {
                found.push(base.to_owned());
                continue;
            }
            Some(false) => (SqlState::WRONG_OBJECT_TYPE, "is not deferrable"),
            None => (SqlState::UNDEFINED_OBJECT, "does not exist"),
        };
        return Err(
            SqlError::new(state, format!("constraint \"{base}\" {problem}")).at(name.position),
        );
    }
    Ok(Some(found))
}

/// `SET CONSTRAINTS` in a function, procedure or `DO` block: `IMMEDIATE` does what the
/// transaction deferred so far before the next statement of the routine, so the routine can
/// catch what fails.
pub(crate) fn run_in_routine(
    writer: &mut dyn KeyValueWrite,
    tables: &mut TableCache,
    settings: &Settings,
    names: Option<&[Name]>,
    deferred: bool,
) -> SqlResult<QueryResult> {
    let names = named(&*writer, names)?;
    crate::deferred_checks::change_modes(names.as_deref(), deferred);
    if !deferred {
        let due = crate::deferred_checks::take_due(names.as_deref());
        if !due.is_empty() {
            crate::triggers::settle_deferred(
                writer,
                tables,
                &Arc::new(settings.clone()),
                due,
                SettleUntil::TheseAreDone,
            )?;
        }
    }
    Ok(QueryResult::command("SET CONSTRAINTS"))
}
