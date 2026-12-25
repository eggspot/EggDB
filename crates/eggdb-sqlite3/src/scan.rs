//! SQL text cut into tokens, as far as the C interface needs it: where a statement ends, what
//! its parameters are called, and how it reads without its values.

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Space,
    Comment,
    Text,
    Blob,
    Quoted,
    Word,
    Number,
    Variable,
    Semicolon,
    Other,
    Unfinished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: Kind,
    pub(crate) place: Range<usize>,
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn run(bytes: &[u8], from: usize, holds: impl Fn(u8) -> bool) -> usize {
    bytes
        .iter()
        .skip(from)
        .position(|&byte| !holds(byte))
        .map_or(bytes.len(), |length| from + length)
}

fn quoted(bytes: &[u8], from: usize, close: u8) -> Option<usize> {
    let mut at = from;
    loop {
        at += bytes.get(at..)?.iter().position(|&byte| byte == close)? + 1;
        if close == b']' || bytes.get(at) != Some(&close) {
            return Some(at);
        }
        at += 1;
    }
}

fn number(bytes: &[u8], from: usize) -> usize {
    if bytes[from] == b'0' && matches!(bytes.get(from + 1), Some(b'x' | b'X')) {
        return run(bytes, from + 2, is_name_byte);
    }
    let digits = |from| run(bytes, from, |byte| byte.is_ascii_digit() || byte == b'_');
    let mut end = digits(from);
    if bytes.get(end) == Some(&b'.') {
        end = digits(end + 1);
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        if bytes.get(end + 1 + sign).is_some_and(u8::is_ascii_digit) {
            end = digits(end + 1 + sign);
        }
    }
    end
}

/// Every token of `text`, spaces and comments among them.
pub(crate) fn tokens(text: &str) -> Vec<Token> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let next = bytes.get(at + 1).copied();
        let closed = |end: Option<usize>, kind| match end {
            Some(end) => (kind, end),
            None => (Kind::Unfinished, bytes.len()),
        };
        let (kind, end) = match byte {
            _ if byte.is_ascii_whitespace() => (
                Kind::Space,
                run(bytes, at, |byte| byte.is_ascii_whitespace()),
            ),
            b'-' if next == Some(b'-') => (Kind::Comment, run(bytes, at, |byte| byte != b'\n')),
            b'/' if next == Some(b'*') => closed(
                bytes[at + 2..]
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .map(|length| at + length + 4),
                Kind::Comment,
            ),
            b'\'' => closed(quoted(bytes, at + 1, b'\''), Kind::Text),
            b'"' | b'`' => closed(quoted(bytes, at + 1, byte), Kind::Quoted),
            b'[' => closed(quoted(bytes, at + 1, b']'), Kind::Quoted),
            b'x' | b'X' if next == Some(b'\'') => closed(quoted(bytes, at + 2, b'\''), Kind::Blob),
            b';' => (Kind::Semicolon, at + 1),
            b'?' => (
                Kind::Variable,
                run(bytes, at + 1, |byte| byte.is_ascii_digit()),
            ),
            b':' | b'@' | b'$' | b'#' if next.is_some_and(is_name_byte) => {
                (Kind::Variable, run(bytes, at + 1, is_name_byte))
            }
            b'0'..=b'9' => (Kind::Number, number(bytes, at)),
            b'.' if next.is_some_and(|next| next.is_ascii_digit()) => {
                (Kind::Number, number(bytes, at))
            }
            _ if is_name_byte(byte) => (Kind::Word, run(bytes, at, is_name_byte)),
            _ => (Kind::Other, at + 1),
        };
        found.push(Token {
            kind,
            place: at..end,
        });
        at = end;
    }
    found
}

/// Follows a script to the ends of its statements; a trigger's own statements end none.
#[derive(Default)]
struct Ends {
    words: usize,
    creates: bool,
    in_trigger: bool,
    depth: usize,
}

impl Ends {
    fn passes(&mut self, kind: Kind, text: &str) -> bool {
        match kind {
            Kind::Space | Kind::Comment => return false,
            Kind::Semicolon if self.depth == 0 => {
                *self = Self::default();
                return true;
            }
            Kind::Word => {
                let is = |word: &str| text.eq_ignore_ascii_case(word);
                match self.words {
                    0 => self.creates = is("create"),
                    1 | 2 if self.creates && is("trigger") => self.in_trigger = true,
                    _ if self.in_trigger && (is("begin") || is("case")) => self.depth += 1,
                    _ if self.in_trigger && is("end") => {
                        self.depth = self.depth.saturating_sub(1);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.words += 1;
        false
    }
}

/// Where the first statement of `text` ends, its semicolon included.
pub(crate) fn first_statement_end(text: &str) -> usize {
    let mut ends = Ends::default();
    tokens(text)
        .into_iter()
        .find(|token| ends.passes(token.kind, &text[token.place.clone()]))
        .map_or(text.len(), |token| token.place.end)
}

/// Whether `text` holds a statement at all.
pub(crate) fn has_statement(text: &str) -> bool {
    tokens(text)
        .iter()
        .any(|token| !matches!(token.kind, Kind::Space | Kind::Comment | Kind::Semicolon))
}

/// Whether `text` ends with a whole statement.
pub(crate) fn is_complete(text: &str) -> bool {
    incomplete(text) == 0
}

/// What `sqlite3_incomplete` answers: 0 for whole statements, 1 inside a comment, else what the
/// text still needs.
pub(crate) fn incomplete(text: &str) -> i64 {
    let mut ends = Ends::default();
    let mut ended = true;
    let mut empty = true;
    for token in tokens(text) {
        let written = &text[token.place.clone()];
        match token.kind {
            Kind::Unfinished if written.starts_with("/*") => return 1,
            Kind::Unfinished => return i64::from(written.as_bytes()[0]),
            Kind::Space | Kind::Comment => {}
            kind => {
                empty = false;
                ended = ends.passes(kind, written);
            }
        }
    }
    if ended && !empty { 0 } else { i64::from(b';') }
}

/// A parameter in a statement's text and the slot (from 0) its value is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Variable {
    pub(crate) place: Range<usize>,
    pub(crate) slot: usize,
}

/// The parameters of a statement, numbered as SQLite and EggDB's SQLite lexer number them: `?5`
/// takes the fifth slot, a plain `?` the one after the highest so far, and a name the same slot
/// each time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Variables {
    pub(crate) places: Vec<Variable>,
    pub(crate) names: Vec<Option<String>>,
}

const MOST_VARIABLES: usize = 32_766;

pub(crate) fn variables(text: &str) -> Variables {
    let mut found = Variables::default();
    for token in tokens(text) {
        if token.kind != Kind::Variable {
            continue;
        }
        let written = &text[token.place.clone()];
        let numbered = written
            .strip_prefix('?')
            .and_then(|digits| digits.parse::<usize>().ok())
            .filter(|number| (1..=MOST_VARIABLES).contains(number));
        let slot = match numbered {
            Some(number) => number - 1,
            None if written == "?" => found.names.len(),
            None => found
                .names
                .iter()
                .position(|name| {
                    name.as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(written))
                })
                .unwrap_or(found.names.len()),
        };
        if found.names.len() <= slot {
            found.names.resize(slot + 1, None);
        }
        if written != "?" && found.names[slot].is_none() {
            found.names[slot] = Some(written.to_owned());
        }
        found.places.push(Variable {
            place: token.place,
            slot,
        });
    }
    found
}

/// The statement with a `?` for each value written in it, words in lower case and no space more
/// than needed, so that statements that differ in values alone read the same.
pub(crate) fn normalized(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in tokens(text) {
        let written = &text[token.place];
        let shown = match token.kind {
            Kind::Space | Kind::Comment => continue,
            Kind::Text | Kind::Blob | Kind::Number | Kind::Variable => "?".to_owned(),
            Kind::Word if written.eq_ignore_ascii_case("null") => "?".to_owned(),
            Kind::Word => written.to_ascii_lowercase(),
            _ => written.to_owned(),
        };
        let joins = |byte: Option<u8>| byte.is_some_and(|byte| is_name_byte(byte) || byte == b'?');
        if joins(out.bytes().next_back()) && joins(shown.bytes().next()) {
            out.push(' ');
        }
        out.push_str(&shown);
    }
    out
}

/// The words of a statement that are not in quotes, in lower case, without its comments.
pub(crate) fn words(text: &str) -> Vec<String> {
    tokens(text)
        .into_iter()
        .filter(|token| token.kind == Kind::Word)
        .map(|token| text[token.place].to_ascii_lowercase())
        .collect()
}

/// A name as SQL writes it, without its quotes.
pub(crate) fn unquoted(written: &str) -> String {
    let mut characters = written.chars();
    let (Some(open), Some(close)) = (characters.next(), characters.next_back()) else {
        return written.to_owned();
    };
    let inside = characters.as_str();
    match (open, close) {
        ('[', ']') => inside.to_owned(),
        ('"', '"') | ('`', '`') | ('\'', '\'') => {
            inside.replace(&format!("{open}{open}"), &open.to_string())
        }
        _ => written.to_owned(),
    }
}

/// A name in quotes, for SQL this library writes.
pub(crate) fn quoted_name(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A call `name(arguments)` in a statement and how many arguments it has.
pub(crate) fn calls(text: &str) -> Vec<(String, usize)> {
    let tokens: Vec<Token> = tokens(text)
        .into_iter()
        .filter(|token| !matches!(token.kind, Kind::Space | Kind::Comment))
        .collect();
    let mut found = Vec::new();
    for (at, pair) in tokens.windows(2).enumerate() {
        let [name, open] = pair else { continue };
        if name.kind != Kind::Word || &text[open.place.clone()] != "(" {
            continue;
        }
        let mut depth = 0usize;
        let mut commas = 0;
        let mut empty = true;
        for token in &tokens[at + 1..] {
            match &text[token.place.clone()] {
                "(" => depth += 1,
                ")" => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                "," if depth == 1 => commas += 1,
                _ => {}
            }
            empty &= token.place == open.place;
        }
        let count = if empty { 0 } else { commas + 1 };
        found.push((text[name.place.clone()].to_ascii_lowercase(), count));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_parameters_share_a_slot_per_name() {
        let found = variables("SELECT :a, ?, @b, :a, ?5, $c -- :ignored\n FROM t WHERE x = ':no'");
        let names: Vec<Option<&str>> = found.names.iter().map(Option::as_deref).collect();
        assert_eq!(
            names,
            [Some(":a"), None, Some("@b"), None, Some("?5"), Some("$c")]
        );
        let slots: Vec<usize> = found.places.iter().map(|variable| variable.slot).collect();
        assert_eq!(slots, [0, 1, 2, 0, 4, 5]);
    }

    #[test]
    fn statements_are_complete_at_a_semicolon_outside_quotes_comments_and_triggers() {
        assert!(is_complete("SELECT 1;"));
        assert!(is_complete("SELECT 1; -- done\n"));
        assert!(!is_complete(""));
        assert!(!is_complete("SELECT 1"));
        assert!(!is_complete("SELECT ';'"));
        assert!(!is_complete("SELECT 1 /* ; */"));
        let trigger = "CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT CASE 1 WHEN 1 THEN 2 END;";
        assert!(!is_complete(trigger));
        assert!(is_complete(&format!("{trigger} END;")));
        assert_eq!(incomplete("SELECT /* 1"), 1);
        assert_eq!(incomplete("SELECT 'a"), i64::from(b'\''));
    }

    #[test]
    fn a_script_is_cut_after_its_first_statement() {
        let script =
            "-- first\nCREATE TEMP TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END; SELECT 2";
        assert_eq!(&script[first_statement_end(script)..], " SELECT 2");
        assert_eq!(first_statement_end("SELECT ';'"), 10);
        assert!(!has_statement(" ; -- nothing\n"));
    }

    #[test]
    fn statements_that_differ_in_values_alone_read_the_same() {
        let one = normalized("SELECT  a FROM \"T\" WHERE b = 12 AND c IN ('x', NULL)");
        let other = normalized("select a from \"T\" where b=1.5e3 and c in (x'00',?)");
        assert_eq!(one, other);
        assert_eq!(one, "select a from \"T\" where b=? and c in(?,?)");
    }

    #[test]
    fn calls_count_their_own_arguments() {
        assert_eq!(
            calls("SELECT f(a, g(1, 2), 'x)'), now ( )"),
            [
                ("f".to_owned(), 3),
                ("g".to_owned(), 2),
                ("now".to_owned(), 0)
            ]
        );
        assert_eq!(unquoted("\"a\"\"b\""), "a\"b");
        assert_eq!(quoted_name("a\"b"), "\"a\"\"b\"");
    }
}
