//! PostgreSQL's xml2 extension (#360), written from its manual: XPath functions that return
//! text, numbers, Booleans, lists and node sets, `xml_valid`, `xslt_process`, and `xpath_table`,
//! which runs a query and makes rows of what XPath expressions find in each document.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::extension_functions::FunctionRows;
use crate::store::KeyValueRead;
use crate::types::Value;
use crate::xml_path::{Document, Selected, escaped, transformed};

fn text_at(values: &[Value], at: usize) -> String {
    values.get(at).and_then(Value::to_text).unwrap_or_default()
}

fn tagged(tag: &str, body: &str) -> String {
    if tag.is_empty() { body.to_owned() } else { format!("<{tag}>{body}</{tag}>") }
}

fn node_set(selected: &Selected, top: &str, item: &str) -> String {
    let body: String = match selected {
        Selected::Nodes(nodes) => nodes.iter().map(|(_, markup)| tagged(item, markup)).collect(),
        other => tagged(item, &escaped(&other.text())),
    };
    tagged(top, &body)
}

fn parameters(text: &str) -> SqlResult<Vec<(&str, &str)>> {
    text.split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| {
            part.split_once('=').map(|(name, value)| (name.trim(), value)).ok_or_else(|| {
                SqlError::new(SqlState::INVALID_PARAMETER_VALUE, format!("stylesheet parameter \"{part}\" has no value"))
            })
        })
        .collect()
}

/// The value of one of xml2's functions; a document that is not well-formed gives NULL.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let selected = || -> SqlResult<Option<Selected>> {
        match Document::parse(&text_at(values, 0), true) {
            Ok(document) => document.selected(&text_at(values, 1)).map(Some),
            Err(_) => Ok(None),
        }
    };
    let of_selection = |make: &dyn Fn(Selected) -> Value| selected().map(|found| found.map_or(Value::Null, make));
    Some(match name {
        "xpath_string" => of_selection(&|found| Value::Text(found.text())),
        "xpath_number" => of_selection(&|found| {
            let number = found.number();
            if number.is_nan() { Value::Null } else { Value::Real(number as f32) }
        }),
        "xpath_bool" => of_selection(&|found| Value::Boolean(found.is_true())),
        "xpath_list" => {
            let separator = values.get(2).and_then(Value::to_text).unwrap_or_else(|| ",".to_owned());
            of_selection(&|found| {
                Value::Text(match &found {
                    Selected::Nodes(nodes) => nodes.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>().join(&separator),
                    other => other.text(),
                })
            })
        }
        "xpath_nodeset" => {
            if values.iter().take(2).any(Value::is_null) {
                return Some(Ok(Value::Null));
            }
            let (top, item) = match values.len() {
                0..=2 => (String::new(), String::new()),
                3 => (String::new(), text_at(values, 2)),
                _ => (text_at(values, 2), text_at(values, 3)),
            };
            of_selection(&|found| Value::Text(node_set(&found, &top, &item)))
        }
        "xml_valid" => Ok(Value::Boolean(Document::parse(&text_at(values, 0), true).is_ok())),
        "xml_encode_special_chars" => Ok(Value::Text(escaped(&text_at(values, 0)))),
        "xslt_process" => {
            let given = text_at(values, 2);
            parameters(&given)
                .and_then(|given| transformed(&text_at(values, 0), &text_at(values, 1), &given))
                .map(Value::Text)
        }
        _ => return None,
    })
}

/// The values one document gives a row of `xpath_table` after row number `at`, or `None` when
/// no expression has one there.
fn row_at(found: &[Selected], at: usize) -> Option<Vec<Value>> {
    let values: Vec<Option<Value>> = found
        .iter()
        .map(|selected| match selected {
            Selected::Nodes(nodes) => nodes.get(at).map(|(text, _)| Value::Text(text.clone())),
            other => (at == 0).then(|| Value::Text(other.text())),
        })
        .collect();
    values.iter().any(Option::is_some).then(|| values.into_iter().map(|value| value.unwrap_or(Value::Null)).collect())
}

fn table(values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<Vec<Vec<Value>>> {
    let paths = text_at(values, 3);
    let paths: Vec<&str> = paths.split('|').map(str::trim).filter(|path| !path.is_empty()).collect();
    let query = format!(
        "SELECT {}, {} FROM {} WHERE {}",
        text_at(values, 0),
        text_at(values, 1),
        text_at(values, 2),
        text_at(values, 4)
    );
    let mut rows = Vec::new();
    for row in crate::plpgsql::read_query(reader, &query)?.rows {
        let mut fields = row.into_iter();
        let (key, document) = (fields.next().unwrap_or(Value::Null), fields.next().unwrap_or(Value::Null));
        let parsed = document.to_text().and_then(|text| Document::parse(&text, true).ok());
        let Some(parsed) = parsed else {
            rows.push(std::iter::once(key).chain(paths.iter().map(|_| Value::Null)).collect());
            continue;
        };
        let found = paths.iter().map(|path| parsed.selected(path)).collect::<SqlResult<Vec<Selected>>>()?;
        let mut at = 0;
        while let Some(made) = row_at(&found, at) {
            crate::cancel::check()?;
            rows.push(std::iter::once(key.clone()).chain(made).collect());
            at += 1;
        }
    }
    Ok(rows)
}

/// The rows of `xpath_table(key, document, relation, paths, criteria)`.
pub(crate) fn load(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> Option<SqlResult<FunctionRows>> {
    (name == "xpath_table").then(|| table(values, reader).map(FunctionRows::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(name: &str, values: &[&str]) -> Value {
        let values: Vec<Value> = values.iter().map(|value| Value::Text((*value).to_owned())).collect();
        function(name, &values).unwrap().unwrap()
    }

    const FARM: &str = "<farm><hen age=\"3\">Ada</hen><hen>Bea</hen></farm>";

    #[test]
    fn xpath_functions_return_what_they_find() {
        assert_eq!(text("xpath_string", &[FARM, "/farm/hen"]), Value::Text("Ada".to_owned()));
        assert_eq!(text("xpath_number", &[FARM, "count(/farm/hen)"]), Value::Real(2.0));
        assert_eq!(text("xpath_number", &[FARM, "/farm/hen"]), Value::Null);
        assert_eq!(text("xpath_bool", &[FARM, "/farm/cow"]), Value::Boolean(false));
        assert_eq!(text("xpath_list", &[FARM, "/farm/hen", "; "]), Value::Text("Ada; Bea".to_owned()));
        assert_eq!(
            text("xpath_nodeset", &[FARM, "/farm/hen", "all", "one"]),
            Value::Text("<all><one><hen age=\"3\">Ada</hen></one><one><hen>Bea</hen></one></all>".to_owned())
        );
        assert_eq!(text("xpath_string", &["<broken", "/a"]), Value::Null);
        assert_eq!(text("xml_valid", &["<a/>"]), Value::Boolean(true));
        assert_eq!(text("xml_encode_special_chars", &["a<b"]), Value::Text("a&lt;b".to_owned()));
    }
}
