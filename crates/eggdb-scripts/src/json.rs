//! JSON text, read and written for the languages' own JSON functions.

const MOST_NESTING: usize = 200;

/// A JSON value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Json {
    Null,
    Boolean(bool),
    Number(String),
    Text(String),
    List(Vec<Json>),
    Map(Vec<(String, Json)>),
}

struct Reader<'t> {
    text: &'t str,
    at: usize,
}

/// The value `text` writes, or what is wrong and at which byte.
pub(crate) fn parse(text: &str) -> Result<Json, (String, usize)> {
    let mut reader = Reader { text, at: 0 };
    let value = reader.value(0)?;
    reader.skip_blank();
    if reader.at < text.len() {
        return Err(("Extra data".to_owned(), reader.at));
    }
    Ok(value)
}

impl Reader<'_> {
    fn error<T>(&self, message: &str) -> Result<T, (String, usize)> {
        Err((message.to_owned(), self.at))
    }

    fn rest(&self) -> &str {
        self.text.get(self.at..).unwrap_or_default()
    }

    fn skip_blank(&mut self) {
        let rest = self.rest();
        self.at += rest.len() - rest.trim_start_matches([' ', '\t', '\n', '\r']).len();
    }

    fn take(&mut self, text: &str) -> bool {
        let found = self.rest().starts_with(text);
        if found {
            self.at += text.len();
        }
        found
    }

    fn value(&mut self, nesting: usize) -> Result<Json, (String, usize)> {
        if nesting > MOST_NESTING {
            return self.error("Nested too deeply");
        }
        self.skip_blank();
        for (word, value) in [("null", Json::Null), ("true", Json::Boolean(true)), ("false", Json::Boolean(false))] {
            if self.take(word) {
                return Ok(value);
            }
        }
        match self.rest().bytes().next() {
            Some(b'"') => self.string().map(Json::Text),
            Some(b'[') => {
                self.at += 1;
                let mut items = Vec::new();
                self.skip_blank();
                if self.take("]") {
                    return Ok(Json::List(items));
                }
                loop {
                    items.push(self.value(nesting + 1)?);
                    self.skip_blank();
                    if self.take("]") {
                        return Ok(Json::List(items));
                    }
                    if !self.take(",") {
                        return self.error("Expecting ',' delimiter");
                    }
                }
            }
            Some(b'{') => {
                self.at += 1;
                let mut entries = Vec::new();
                self.skip_blank();
                if self.take("}") {
                    return Ok(Json::Map(entries));
                }
                loop {
                    self.skip_blank();
                    if !self.rest().starts_with('"') {
                        return self.error("Expecting property name enclosed in double quotes");
                    }
                    let name = self.string()?;
                    self.skip_blank();
                    if !self.take(":") {
                        return self.error("Expecting ':' delimiter");
                    }
                    entries.push((name, self.value(nesting + 1)?));
                    self.skip_blank();
                    if self.take("}") {
                        return Ok(Json::Map(entries));
                    }
                    if !self.take(",") {
                        return self.error("Expecting ',' delimiter");
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                let rest = self.rest();
                let length = rest.bytes().take_while(|byte| matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')).count();
                let number = rest.get(..length).unwrap_or_default().to_owned();
                let digits = number.trim_start_matches('-');
                let is_number = number.parse::<f64>().is_ok()
                    && !(digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit())
                    && !digits.starts_with('.')
                    && !number.contains(".e")
                    && !number.ends_with('.');
                if !is_number {
                    return self.error("Expecting value");
                }
                self.at += length;
                Ok(Json::Number(number))
            }
            _ => self.error("Expecting value"),
        }
    }

    fn code_unit(&mut self) -> Result<u32, (String, usize)> {
        let unit = self.rest().get(..4).and_then(|digits| u32::from_str_radix(digits, 16).ok());
        match unit {
            Some(unit) => {
                self.at += 4;
                Ok(unit)
            }
            None => self.error("Invalid \\uXXXX escape"),
        }
    }

    fn string(&mut self) -> Result<String, (String, usize)> {
        let start = self.at;
        self.at += 1;
        let mut text = String::new();
        loop {
            let Some(letter) = self.rest().chars().next() else {
                return Err(("Unterminated string".to_owned(), start));
            };
            self.at += letter.len_utf8();
            match letter {
                '"' => return Ok(text),
                '\\' => {
                    let escape = self.rest().chars().next();
                    self.at += escape.map_or(0, char::len_utf8);
                    text.push(match escape {
                        Some('n') => '\n',
                        Some('t') => '\t',
                        Some('r') => '\r',
                        Some('b') => '\u{8}',
                        Some('f') => '\u{c}',
                        Some(letter @ ('"' | '\\' | '/')) => letter,
                        Some('u') => {
                            let unit = self.code_unit()?;
                            let code = if (0xD800..0xDC00).contains(&unit) && self.take("\\u") {
                                let low = self.code_unit()?;
                                0x10000 + ((unit - 0xD800) << 10) + (low.wrapping_sub(0xDC00) & 0x3FF)
                            } else {
                                unit
                            };
                            char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
                        }
                        _ => return self.error("Invalid \\escape"),
                    });
                }
                letter if (letter as u32) < 0x20 => return self.error("Invalid control character"),
                letter => text.push(letter),
            }
        }
    }
}

/// Writes `text` as a JSON string, characters outside ASCII escaped when `ascii_only`.
pub(crate) fn write_string(text: &str, ascii_only: bool, out: &mut String) {
    out.push('"');
    for letter in text.chars() {
        match letter {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            letter if (letter as u32) < 0x20 || ascii_only && !letter.is_ascii() => {
                for unit in letter.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            letter => out.push(letter),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::{Json, parse, write_string};

    #[test]
    fn documents_read_and_strings_write() {
        assert_eq!(
            parse(r#" {"a": [1, -2.5e3, true, null], "b": "x\u00e9\n"} "#),
            Ok(Json::Map(vec![
                (
                    "a".to_owned(),
                    Json::List(vec![Json::Number("1".to_owned()), Json::Number("-2.5e3".to_owned()), Json::Boolean(true), Json::Null])
                ),
                ("b".to_owned(), Json::Text("xé\n".to_owned())),
            ]))
        );
        for bad in ["", "[1,]", "{a:1}", "01", "\"x", "1 2", "[1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let mut out = String::new();
        write_string("é\"\n", true, &mut out);
        assert_eq!(out, r#""\u00e9\"\n""#);
    }
}
