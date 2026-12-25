//! JSON as SQLite's functions read and write it: JSON5 text, the binary JSONB blob whose layout
//! SQLite publishes, and text laid out for people.

use crate::json::{Json, MAX_DEPTH, Node, write_string};

const NULL: u8 = 0;
const TRUE: u8 = 1;
const FALSE: u8 = 2;
const INTEGER: u8 = 3;
const INTEGER_5: u8 = 4;
const FLOAT: u8 = 5;
const FLOAT_5: u8 = 6;
const TEXT: u8 = 7;
const TEXT_ESCAPED: u8 = 8;
const TEXT_5: u8 = 9;
const TEXT_RAW: u8 = 10;
const ARRAY: u8 = 11;
const OBJECT: u8 = 12;
const LONGEST_INLINE: usize = 11;

fn node(value: Json) -> Node {
    Node {
        value,
        start: 0,
        end: 0,
    }
}

/// A reader of JSON5, the superset of JSON that SQLite accepts.
struct Reader<'t> {
    text: &'t str,
    at: usize,
}

type Read<T> = Result<T, usize>;

fn is_name_start(character: char) -> bool {
    character.is_alphabetic() || matches!(character, '_' | '$')
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.at..].chars().next()
    }

    fn starts(&self, with: &str) -> bool {
        self.text[self.at..].starts_with(with)
    }

    fn take(&mut self, wanted: char) -> bool {
        let found = self.peek() == Some(wanted);
        if found {
            self.at += wanted.len_utf8();
        }
        found
    }

    fn take_while(&mut self, holds: impl Fn(char) -> bool) -> &str {
        let rest = &self.text[self.at..];
        let end = rest
            .find(|character| !holds(character))
            .unwrap_or(rest.len());
        self.at += end;
        &rest[..end]
    }

    fn spaces(&mut self) -> Read<()> {
        loop {
            self.take_while(|character| character.is_whitespace() || character == '\u{feff}');
            if self.starts("//") {
                self.take_while(|character| {
                    !matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
                });
            } else if self.starts("/*") {
                let end = self.text[self.at..].find("*/").ok_or(self.at)?;
                self.at += end + 2;
            } else {
                return Ok(());
            }
        }
    }

    fn value(&mut self, depth: usize) -> Read<Json> {
        self.spaces()?;
        if depth > MAX_DEPTH {
            return Err(self.at);
        }
        match self.peek().ok_or(self.at)? {
            '{' => self.object(depth),
            '[' => self.array(depth),
            '"' | '\'' => self.string().map(Json::String),
            '+' | '-' | '.' | '0'..='9' | 'I' | 'N' | 'i' => self.number(),
            _ => self.word(),
        }
    }

    fn word(&mut self) -> Read<Json> {
        let start = self.at;
        match self.take_while(char::is_alphanumeric) {
            "null" => Ok(Json::Null),
            "true" => Ok(Json::Boolean(true)),
            "false" => Ok(Json::Boolean(false)),
            _ => Err(start),
        }
    }

    fn number(&mut self) -> Read<Json> {
        let start = self.at;
        let negative = self.take('-');
        if !negative {
            self.take('+');
        }
        let sign = if negative { "-" } else { "" };
        let word = self.peek().is_some_and(char::is_alphabetic);
        if word {
            return match self
                .take_while(char::is_alphabetic)
                .to_ascii_lowercase()
                .as_str()
            {
                "infinity" | "inf" => Ok(Json::Number(format!("{sign}9.0e+999"))),
                "nan" | "qnan" | "snan" => Ok(Json::Null),
                _ => Err(start),
            };
        }
        if self.starts("0x") || self.starts("0X") {
            self.at += 2;
            let from = self.at;
            let digits = self.take_while(|character| character.is_ascii_hexdigit());
            let number = u64::from_str_radix(digits, 16).map_err(|_| from)?;
            return Ok(Json::Number(match i64::try_from(number) {
                Ok(number) => format!("{sign}{number}"),
                Err(_) => format!("{sign}{:?}", number as f64),
            }));
        }
        let whole = self
            .take_while(|character| character.is_ascii_digit())
            .to_owned();
        if whole.len() > 1 && whole.starts_with('0') {
            return Err(start);
        }
        let has_point = self.take('.');
        let decimals = if has_point {
            self.take_while(|character| character.is_ascii_digit())
                .to_owned()
        } else {
            String::new()
        };
        if whole.is_empty() && decimals.is_empty() {
            return Err(self.at);
        }
        let mut written = format!("{sign}{}", if whole.is_empty() { "0" } else { &whole });
        if has_point {
            written.push('.');
            written.push_str(if decimals.is_empty() { "0" } else { &decimals });
        }
        if self.take('e') || self.take('E') {
            written.push('e');
            if self.take('-') {
                written.push('-');
            } else if self.take('+') {
                written.push('+');
            }
            let from = self.at;
            let digits = self.take_while(|character| character.is_ascii_digit());
            if digits.is_empty() {
                return Err(from);
            }
            written.push_str(digits);
        }
        if self.peek().is_some_and(is_name_start) {
            return Err(self.at);
        }
        Ok(Json::Number(written))
    }

    fn hexadecimal(&mut self, digits: usize) -> Read<u32> {
        let from = self.at;
        let found = self.text.get(from..from + digits).ok_or(from)?;
        if !found.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(from);
        }
        self.at += digits;
        u32::from_str_radix(found, 16).map_err(|_| from)
    }

    fn escape(&mut self, out: &mut String) -> Read<()> {
        let from = self.at;
        let character = self.peek().ok_or(from)?;
        self.at += character.len_utf8();
        out.push(match character {
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            '0' if !self.peek().is_some_and(|next| next.is_ascii_digit()) => '\0',
            '\n' | '\u{2028}' | '\u{2029}' => return Ok(()),
            '\r' => {
                self.take('\n');
                return Ok(());
            }
            'x' => char::from_u32(self.hexadecimal(2)?).ok_or(from)?,
            'u' => {
                let first = self.hexadecimal(4)?;
                let is_pair = (0xd800..0xdc00).contains(&first) && self.starts("\\u");
                let second = if is_pair {
                    self.at += 2;
                    self.hexadecimal(4)?
                } else {
                    0
                };
                let code = if (0xdc00..0xe000).contains(&second) {
                    0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                } else {
                    first
                };
                char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            '1'..='9' => return Err(from),
            other => other,
        });
        Ok(())
    }

    fn string(&mut self) -> Read<String> {
        let start = self.at;
        let quote = self.peek().ok_or(start)?;
        self.at += 1;
        let mut out = String::new();
        loop {
            let character = self.peek().ok_or(start)?;
            if character == '\n' || character == '\r' {
                return Err(self.at);
            }
            self.at += character.len_utf8();
            if character == quote {
                return Ok(out);
            }
            if character == '\\' {
                self.escape(&mut out)?;
            } else {
                out.push(character);
            }
        }
    }

    fn key(&mut self) -> Read<String> {
        match self.peek() {
            Some('"' | '\'') => self.string(),
            Some(character) if is_name_start(character) => Ok(self
                .take_while(|character| {
                    character.is_alphanumeric() || matches!(character, '_' | '$')
                })
                .to_owned()),
            _ => Err(self.at),
        }
    }

    fn array(&mut self, depth: usize) -> Read<Json> {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.spaces()?;
            if self.take(']') {
                return Ok(Json::Array(items));
            }
            items.push(node(self.value(depth + 1)?));
            self.spaces()?;
            if self.take(']') {
                return Ok(Json::Array(items));
            }
            if !self.take(',') {
                return Err(self.at);
            }
        }
    }

    fn object(&mut self, depth: usize) -> Read<Json> {
        self.at += 1;
        let mut members = Vec::new();
        loop {
            self.spaces()?;
            if self.take('}') {
                return Ok(Json::Object(members));
            }
            let key = self.key()?;
            self.spaces()?;
            if !self.take(':') {
                return Err(self.at);
            }
            members.push((key, node(self.value(depth + 1)?)));
            self.spaces()?;
            if self.take('}') {
                return Ok(Json::Object(members));
            }
            if !self.take(',') {
                return Err(self.at);
            }
        }
    }
}

/// Reads JSON5 text; fails with the byte where it stops being that.
pub(crate) fn parse_json5(text: &str) -> Result<Node, usize> {
    let mut reader = Reader { text, at: 0 };
    let value = reader.value(0)?;
    reader.spaces()?;
    if reader.at < text.len() {
        return Err(reader.at);
    }
    Ok(node(value))
}

fn put(out: &mut Vec<u8>, kind: u8, payload: &[u8]) {
    let length = payload.len();
    let bytes = (length as u64).to_be_bytes();
    let (size, written) = match length {
        0..=LONGEST_INLINE => (length as u8, &bytes[8..]),
        _ if length <= 0xff => (12, &bytes[7..]),
        _ if length <= 0xffff => (13, &bytes[6..]),
        _ if length <= 0xffff_ffff => (14, &bytes[4..]),
        _ => (15, &bytes[..]),
    };
    out.push(size << 4 | kind);
    out.extend_from_slice(written);
    out.extend_from_slice(payload);
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    let needs_escape = text
        .bytes()
        .any(|byte| byte < 0x20 || matches!(byte, b'"' | b'\\'));
    put(
        out,
        if needs_escape { TEXT_RAW } else { TEXT },
        text.as_bytes(),
    );
}

/// Writes a document as SQLite's JSONB.
pub(crate) fn encode(value: &Json, out: &mut Vec<u8>) {
    match value {
        Json::Null => put(out, NULL, &[]),
        Json::Boolean(true) => put(out, TRUE, &[]),
        Json::Boolean(false) => put(out, FALSE, &[]),
        Json::Number(text) => {
            let is_whole = text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-');
            put(out, if is_whole { INTEGER } else { FLOAT }, text.as_bytes());
        }
        Json::String(text) => put_text(out, text),
        Json::Array(items) => {
            let mut payload = Vec::new();
            for item in items {
                encode(&item.value, &mut payload);
            }
            put(out, ARRAY, &payload);
        }
        Json::Object(members) => {
            let mut payload = Vec::new();
            for (key, item) in members {
                put_text(&mut payload, key);
                encode(&item.value, &mut payload);
            }
            put(out, OBJECT, &payload);
        }
    }
}

/// One element's kind and payload, and the bytes after it.
fn element(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&head, rest) = bytes.split_first()?;
    let size = usize::from(head >> 4);
    let (length, rest) = match size {
        0..=LONGEST_INLINE => (size, rest),
        _ => {
            let (written, rest) = rest.split_at_checked(1 << (size - LONGEST_INLINE - 1))?;
            let length = written
                .iter()
                .fold(0u64, |length, byte| length << 8 | u64::from(*byte));
            (usize::try_from(length).ok()?, rest)
        }
    };
    let (payload, rest) = rest.split_at_checked(length)?;
    Some((head & 15, payload, rest))
}

/// Whether bytes look like JSONB from their first element alone.
pub(crate) fn looks_like_jsonb(bytes: &[u8]) -> bool {
    element(bytes).is_some_and(|(kind, payload, rest)| {
        rest.is_empty() && kind <= OBJECT && (kind > FALSE || payload.is_empty())
    })
}

fn string_of(kind: u8, payload: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(payload).ok()?;
    match kind {
        TEXT | TEXT_RAW => Some(text.to_owned()),
        TEXT_ESCAPED | TEXT_5 => {
            let mut reader = Reader { text, at: 0 };
            let mut out = String::with_capacity(text.len());
            while let Some(character) = reader.peek() {
                reader.at += character.len_utf8();
                if character == '\\' {
                    reader.escape(&mut out).ok()?;
                } else {
                    out.push(character);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn decoded(kind: u8, payload: &[u8], depth: usize) -> Option<Json> {
    if depth > MAX_DEPTH {
        return None;
    }
    Some(match kind {
        NULL | TRUE | FALSE if !payload.is_empty() => return None,
        NULL => Json::Null,
        TRUE => Json::Boolean(true),
        FALSE => Json::Boolean(false),
        INTEGER | INTEGER_5 | FLOAT | FLOAT_5 => {
            let text = std::str::from_utf8(payload).ok()?;
            match parse_json5(text).ok()?.value {
                Json::Number(text) => Json::Number(text),
                _ => return None,
            }
        }
        TEXT | TEXT_ESCAPED | TEXT_5 | TEXT_RAW => Json::String(string_of(kind, payload)?),
        ARRAY => {
            let mut items = Vec::new();
            let mut rest = payload;
            while !rest.is_empty() {
                let (kind, payload, after) = element(rest)?;
                items.push(node(decoded(kind, payload, depth + 1)?));
                rest = after;
            }
            Json::Array(items)
        }
        OBJECT => {
            let mut members = Vec::new();
            let mut rest = payload;
            while !rest.is_empty() {
                let (kind, payload, after) = element(rest)?;
                let key = string_of(kind, payload)?;
                let (kind, payload, after) = element(after)?;
                members.push((key, node(decoded(kind, payload, depth + 1)?)));
                rest = after;
            }
            Json::Object(members)
        }
        _ => return None,
    })
}

/// Reads SQLite's JSONB; `None` when the bytes are none.
pub(crate) fn decode(bytes: &[u8]) -> Option<Node> {
    let (kind, payload, rest) = element(bytes)?;
    if !rest.is_empty() {
        return None;
    }
    decoded(kind, payload, 0).map(node)
}

fn new_line(out: &mut String, indent: &str, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str(indent);
    }
}

/// Writes a document with a line for each element, each level in by one more `indent`.
pub(crate) fn write_pretty(value: &Json, indent: &str, depth: usize, out: &mut String) {
    let count = match value {
        Json::Array(items) => items.len(),
        Json::Object(members) => members.len(),
        _ => 0,
    };
    let (open, close) = match value {
        Json::Array(_) => ('[', ']'),
        Json::Object(_) => ('{', '}'),
        Json::Null => return out.push_str("null"),
        Json::Boolean(flag) => return out.push_str(if *flag { "true" } else { "false" }),
        Json::Number(text) => return out.push_str(text),
        Json::String(text) => return write_string(text, out),
    };
    out.push(open);
    let mut separate = |out: &mut String, at: usize| {
        if at > 0 {
            out.push(',');
        }
        new_line(out, indent, depth + 1);
    };
    match value {
        Json::Array(items) => {
            for (at, item) in items.iter().enumerate() {
                separate(out, at);
                write_pretty(&item.value, indent, depth + 1, out);
            }
        }
        Json::Object(members) => {
            for (at, (key, item)) in members.iter().enumerate() {
                separate(out, at);
                write_string(key, out);
                out.push_str(": ");
                write_pretty(&item.value, indent, depth + 1, out);
            }
        }
        _ => {}
    }
    if count > 0 {
        new_line(out, indent, depth);
    }
    out.push(close);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jsonb(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        encode(&parse_json5(text).unwrap().value, &mut out);
        out
    }

    #[test]
    fn json5_is_read_and_a_fault_is_placed() {
        let text = "{a: +1, 'b': [.5, 0x10, Infinity,], /* c */ \"d\": 'it\\'s\\x21', // e\n}";
        let read = parse_json5(text).unwrap().value;
        let Json::Object(members) = read else {
            panic!("not an object");
        };
        let names: Vec<&str> = members.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["a", "b", "d"]);
        assert_eq!(members[0].1.value, Json::Number("1".to_owned()));
        let Json::Array(items) = &members[1].1.value else {
            panic!("not an array");
        };
        let numbers = ["0.5", "16", "9.0e+999"].map(|text| node(Json::Number(text.to_owned())));
        assert_eq!(items.as_slice(), numbers);
        assert_eq!(members[2].1.value, Json::String("it's!".to_owned()));
        assert_eq!(parse_json5("[1,2").unwrap_err(), 4);
        assert_eq!(parse_json5("{\"a\" 1}").unwrap_err(), 5);
        assert_eq!(parse_json5("012").unwrap_err(), 0);
        assert!(parse_json5(&"[".repeat(5000)).is_err());
    }

    #[test]
    fn jsonb_has_the_layout_sqlite_publishes() {
        assert_eq!(jsonb("null"), [0x00]);
        assert_eq!(jsonb("true"), [0x01]);
        assert_eq!(jsonb("12"), [0x23, b'1', b'2']);
        assert_eq!(jsonb("1.5"), [0x35, b'1', b'.', b'5']);
        assert_eq!(jsonb("\"ab\""), [0x27, b'a', b'b']);
        assert_eq!(jsonb("[1,\"x\"]"), [0x4b, 0x13, b'1', 0x17, b'x']);
        assert_eq!(jsonb("{\"a\":2}"), [0x4c, 0x17, b'a', 0x13, b'2']);
        let long = format!("\"{}\"", "y".repeat(300));
        assert_eq!(jsonb(&long)[..3], [0xd7, 1, 44]);
        assert_eq!(jsonb("\"a\\nb\"")[0], 0x3a);
    }

    #[test]
    fn jsonb_is_read_back_and_broken_bytes_are_refused() {
        let text = "{\"a\":[1,2.5,null,true,\"q\\\"\"],\"b\":{}}";
        let bytes = jsonb(text);
        let mut again = Vec::new();
        encode(&decode(&bytes).unwrap().value, &mut again);
        assert_eq!(again, bytes);
        assert!(looks_like_jsonb(&bytes));
        for end in 0..bytes.len() {
            assert!(decode(&bytes[..end]).is_none());
        }
        assert!(decode(&[0x11, 0]).is_none());
        assert!(decode(&[0x0f]).is_none());
        assert!(decode(&[0xff; 9]).is_none());
    }

    #[test]
    fn pretty_text_has_a_line_for_each_element() {
        let mut out = String::new();
        let value = parse_json5("{\"a\":[1,2],\"b\":[]}").unwrap().value;
        write_pretty(&value, "  ", 0, &mut out);
        assert_eq!(out, "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": []\n}");
    }
}
