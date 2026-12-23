use crate::json::{self, Json};
use crate::text::number_text;
use crate::{Data, Language};

/// How `language` writes a value as text, which is how it becomes a value of an SQL type.
pub fn text_of(language: Language, data: &Data) -> String {
    match data {
        Data::Null => String::new(),
        Data::Boolean(value) if language == Language::Python => if *value { "True" } else { "False" }.to_owned(),
        Data::Boolean(value) => value.to_string(),
        Data::Integer(number) => number.to_string(),
        Data::Float(number) => number_text(*number, language == Language::Python),
        Data::Decimal(text) | Data::Text(text) | Data::Moment(_, text) | Data::Code(text) => text.clone(),
        Data::Bytes(bytes) => hex_of(bytes),
        Data::List(_) | Data::Map(_) => json_of(data),
    }
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().fold(String::from("\\x"), |text, byte| text + &format!("{byte:02x}"))
}

/// A value as JSON text.
pub fn json_of(data: &Data) -> String {
    let mut out = String::new();
    write_json(data, &mut out);
    out
}

fn write_json(data: &Data, out: &mut String) {
    match data {
        Data::Null | Data::Code(_) => out.push_str("null"),
        Data::Boolean(value) => out.push_str(if *value { "true" } else { "false" }),
        Data::Integer(number) => out.push_str(&number.to_string()),
        Data::Float(number) if number.is_finite() => out.push_str(&number_text(*number, false)),
        Data::Float(_) => out.push_str("null"),
        Data::Decimal(text) if text.bytes().any(|byte| byte.is_ascii_digit()) => out.push_str(text),
        Data::Decimal(_) => out.push_str("null"),
        Data::Text(text) | Data::Moment(_, text) => json::write_string(text, false, out),
        Data::Bytes(bytes) => json::write_string(&hex_of(bytes), false, out),
        Data::List(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Data::Map(entries) => {
            out.push('{');
            for (at, (name, value)) in entries.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                json::write_string(name, false, out);
                out.push(':');
                write_json(value, out);
            }
            out.push('}');
        }
    }
}

/// The value JSON text holds; `None` when it isn't JSON.
pub fn data_of_json(text: &str) -> Option<Data> {
    json::parse(text).ok().map(data_of)
}

fn data_of(json: Json) -> Data {
    match json {
        Json::Null => Data::Null,
        Json::Boolean(value) => Data::Boolean(value),
        Json::Number(text) => match text.parse::<i64>() {
            Ok(number) => Data::Integer(number),
            Err(_) => Data::Float(text.parse().unwrap_or(f64::NAN)),
        },
        Json::Text(text) => Data::Text(text),
        Json::List(items) => Data::List(items.into_iter().map(data_of).collect()),
        Json::Map(entries) => Data::Map(entries.into_iter().map(|(name, value)| (name, data_of(value))).collect()),
    }
}
