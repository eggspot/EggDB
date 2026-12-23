//! The server's sign-in rules, for `pg_hba_file_rules` (#360). The process that loads the rule
//! file hands its rules over once; a rule's secrets, such as a directory password, never reach
//! this list.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

struct Loaded {
    file: String,
    rules: Arc<eggdb_auth::AuthRules>,
}

fn loaded() -> &'static Mutex<Option<Loaded>> {
    static LOADED: OnceLock<Mutex<Option<Loaded>>> = OnceLock::new();
    LOADED.get_or_init(Mutex::default)
}

/// Makes the rules the server read from `file` the ones `pg_hba_file_rules` lists.
pub fn publish(file: &Path, rules: Arc<eggdb_auth::AuthRules>) {
    *loaded().lock().unwrap_or_else(PoisonError::into_inner) = Some(Loaded {
        file: file.display().to_string(),
        rules,
    });
}

fn check_superuser(function: &str) -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied for function {function}"),
    ))
}

fn number(value: usize) -> Value {
    Value::Integer(i32::try_from(value).unwrap_or(i32::MAX))
}

fn rule_rows() -> Vec<Vec<Value>> {
    let held = loaded().lock().unwrap_or_else(PoisonError::into_inner);
    let Some(loaded) = held.as_ref() else {
        return Vec::new();
    };
    let one = |name: &Option<String>| crate::pg_catalog::text_array([name.as_deref().unwrap_or("all")]);
    loaded
        .rules
        .described()
        .iter()
        .enumerate()
        .map(|(at, rule)| {
            let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::Text);
            vec![
                number(at + 1),
                Value::Text(loaded.file.clone()),
                number(rule.line),
                Value::Text("host".to_owned()),
                one(&rule.database),
                one(&rule.user),
                rule.address.clone().map_or_else(|| Value::Text("all".to_owned()), Value::Text),
                text(&rule.netmask),
                Value::Text(rule.method.to_owned()),
                if rule.options.is_empty() {
                    Value::Null
                } else {
                    crate::pg_catalog::text_array(rule.options.iter().map(String::as_str))
                },
                Value::Null,
            ]
        })
        .collect()
}

/// The rows of `pg_hba_file_rules` and of `pg_ident_file_mappings`, which has none: a
/// certificate's or ticket's name is always the role's.
pub(crate) fn rows(name: &str) -> Option<SqlResult<Vec<Vec<Value>>>> {
    match name {
        "pg_hba_file_rules" => Some(check_superuser(name).map(|()| rule_rows())),
        "pg_ident_file_mappings" => Some(check_superuser(name).map(|()| Vec::new())),
        _ => None,
    }
}
