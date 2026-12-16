//! The unaccent extension's function (#360): `unaccent(text)` and
//! `unaccent(dictionary, text)` drop the accents and spell out the special letters of a text,
//! as the `unaccent` text search dictionary does inside a configuration.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    (name == "unaccent").then_some(SqlType::Text)
}

fn is_unaccent_dictionary(name: &str) -> bool {
    name.rsplit('.').next().is_some_and(|base| base.trim_matches('"').eq_ignore_ascii_case("unaccent"))
}

/// The value of `unaccent(...)`, if `name` is `unaccent`.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if name != "unaccent" {
        return None;
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    let text = match values {
        [text] => text.to_text(),
        [dictionary, text] => {
            let dictionary = dictionary.to_text().unwrap_or_default();
            if !is_unaccent_dictionary(&dictionary) {
                return Some(Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("text search dictionary \"{dictionary}\" is not an unaccent dictionary"),
                )));
            }
            text.to_text()
        }
        _ => {
            return Some(Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                "unaccent takes a text, or a dictionary and a text",
            )));
        }
    };
    Some(Ok(text.map_or(Value::Null, |text| Value::Text(eggdb_text::unaccent(&text)))))
}
