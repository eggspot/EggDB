//! SQLite's SQL as the shell reads it before the engine does: where a statement ends, which
//! parameters it names, and which columns it compares, for `.parameter` and `.expert`.

use super::{Open, Pending};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PieceKind {
    Word,
    Name,
    Text,
    Blank,
    Parameter,
    Number,
    Symbol,
    Unfinished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Piece<'t> {
    pub(super) kind: PieceKind,
    pub(super) text: &'t str,
}

impl Piece<'_> {
    /// The name a word or a quoted name stands for, in lower case.
    fn name(&self) -> Option<String> {
        match self.kind {
            PieceKind::Word => Some(self.text.to_ascii_lowercase()),
            PieceKind::Name => {
                let inner = self.text.get(1..self.text.len().saturating_sub(1))?;
                let name = match self.text.as_bytes().first() {
                    Some(b'"') => inner.replace("\"\"", "\""),
                    Some(b'`') => inner.replace("``", "`"),
                    _ => inner.to_owned(),
                };
                Some(name.to_ascii_lowercase())
            }
            _ => None,
        }
    }

    fn is_word(&self, word: &str) -> bool {
        self.kind == PieceKind::Word && self.text.eq_ignore_ascii_case(word)
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric() || byte >= 0x80
}

fn run_of(bytes: &[u8], from: usize, holds: impl Fn(u8) -> bool) -> usize {
    bytes[from..]
        .iter()
        .position(|byte| !holds(*byte))
        .map_or(bytes.len(), |length| from + length)
}

fn quoted_end(bytes: &[u8], start: usize) -> Option<usize> {
    let close = if bytes[start] == b'[' {
        b']'
    } else {
        bytes[start]
    };
    let mut at = start + 1;
    while at < bytes.len() {
        if bytes[at] == close {
            if close != b']' && bytes.get(at + 1) == Some(&close) {
                at += 2;
                continue;
            }
            return Some(at + 1);
        }
        at += 1;
    }
    None
}

/// `text` in pieces, each byte of it in one of them.
pub(super) fn pieces(text: &str) -> Vec<Piece<'_>> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let next = bytes.get(at + 1).copied();
        let (kind, end) = match bytes[at] {
            byte if byte.is_ascii_whitespace() => (
                PieceKind::Blank,
                run_of(bytes, at, |b| b.is_ascii_whitespace()),
            ),
            b'-' if next == Some(b'-') => (PieceKind::Blank, run_of(bytes, at, |b| b != b'\n')),
            b'/' if next == Some(b'*') => {
                match text.get(at + 2..).and_then(|rest| rest.find("*/")) {
                    Some(length) => (PieceKind::Blank, at + 2 + length + 2),
                    None => (PieceKind::Unfinished, bytes.len()),
                }
            }
            quote @ (b'\'' | b'"' | b'`' | b'[') => match quoted_end(bytes, at) {
                Some(end) if quote == b'\'' => (PieceKind::Text, end),
                Some(end) => (PieceKind::Name, end),
                None => (PieceKind::Unfinished, bytes.len()),
            },
            b':' | b'@' | b'$' | b'#' if next.is_some_and(is_word_byte) => {
                (PieceKind::Parameter, run_of(bytes, at + 1, is_word_byte))
            }
            b'?' => (
                PieceKind::Parameter,
                run_of(bytes, at + 1, |b| b.is_ascii_digit()),
            ),
            byte if byte.is_ascii_digit() => (
                PieceKind::Number,
                run_of(bytes, at, |b| b == b'.' || is_word_byte(b)),
            ),
            byte if is_word_byte(byte) => (PieceKind::Word, run_of(bytes, at, is_word_byte)),
            _ => (PieceKind::Symbol, at + 1),
        };
        found.push(Piece {
            kind,
            text: &text[at..end],
        });
        at = end;
    }
    found
}

fn makes_a_trigger(words: &[String]) -> bool {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let rest = match words.as_slice() {
        ["EXPLAIN", "QUERY", "PLAN", rest @ ..] | ["EXPLAIN", rest @ ..] => rest,
        rest => rest,
    };
    matches!(
        rest,
        ["CREATE", "TRIGGER", ..] | ["CREATE", "TEMP" | "TEMPORARY", "TRIGGER", ..]
    )
}

const MOST_LEADING_WORDS: usize = 6;

/// The statements of `text`, each with its semicolon, and what follows the last one. The body
/// of a `CREATE TRIGGER` ends at `; END;`, as `sqlite3_complete` has it.
pub(super) fn statements(text: &str) -> (Vec<&str>, &str) {
    let mut found = Vec::new();
    let mut start = 0;
    let mut at = 0;
    let mut words: Vec<String> = Vec::new();
    let mut last_two = ["", ""];
    for piece in pieces(text) {
        at += piece.text.len();
        match piece.kind {
            PieceKind::Blank => continue,
            PieceKind::Word if words.len() < MOST_LEADING_WORDS => {
                words.push(piece.text.to_ascii_uppercase());
            }
            PieceKind::Symbol if piece.text == ";" => {
                let ends_body = last_two[0] == ";" && last_two[1].eq_ignore_ascii_case("END");
                if !makes_a_trigger(&words) || ends_body {
                    found.push(&text[start..at]);
                    start = at;
                    words.clear();
                    last_two = ["", ""];
                    continue;
                }
            }
            _ => {}
        }
        last_two = [last_two[1], piece.text];
    }
    (found, &text[start..])
}

/// Where the shell stands in `text`: how far its statements are whole, and what is open.
pub(super) fn pending(text: &str) -> Pending {
    let (_, rest) = statements(text);
    let open = match pieces(rest).last() {
        Some(piece) if piece.kind == PieceKind::Unfinished => match piece.text.as_bytes()[0] {
            b'\'' => Open::Single,
            b'"' | b'`' | b'[' => Open::Double,
            _ => Open::Other,
        },
        _ => Open::None,
    };
    Pending {
        complete_to: text.len() - rest.len(),
        open,
    }
}

/// `text` with each parameter replaced by the literal `values` gives it, and by NULL without
/// one, as the `sqlite3` shell binds them.
pub(super) fn with_parameters(text: &str, values: &BTreeMap<String, String>) -> String {
    let mut unnamed = 0;
    pieces(text)
        .iter()
        .map(|piece| {
            if piece.kind != PieceKind::Parameter {
                return piece.text;
            }
            let numbered;
            let name = if piece.text == "?" {
                unnamed += 1;
                numbered = format!("?{unnamed}");
                numbered.as_str()
            } else {
                piece.text
            };
            values.get(name).map_or("NULL", String::as_str)
        })
        .collect()
}

/// Whether `statement` starts with these words.
pub(super) fn starts_with(statement: &str, words: &[&str]) -> bool {
    let mut found = pieces(statement)
        .into_iter()
        .filter(|piece| piece.kind != PieceKind::Blank);
    words
        .iter()
        .all(|word| found.next().is_some_and(|piece| piece.is_word(word)))
}

/// The columns of one table a statement reads in a way an index helps with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ComparedColumns {
    pub(super) equal: Vec<String>,
    pub(super) range: Vec<String>,
    pub(super) order: Vec<String>,
}

impl ComparedColumns {
    /// The column lists worth an index: the compared ones together, with a range or the order
    /// after them, and each alone.
    pub(super) fn candidates(&self) -> Vec<Vec<String>> {
        let mut lists: BTreeSet<Vec<String>> = BTreeSet::new();
        let after_equal = |more: &[String]| -> Vec<String> {
            let mut list = self.equal.clone();
            list.extend(
                more.iter()
                    .filter(|name| !self.equal.contains(name))
                    .cloned(),
            );
            list
        };
        lists.insert(self.equal.clone());
        lists.insert(after_equal(&self.order));
        for name in &self.range {
            lists.insert(after_equal(std::slice::from_ref(name)));
            lists.insert(vec![name.clone()]);
        }
        for name in &self.equal {
            lists.insert(vec![name.clone()]);
        }
        lists.insert(self.order.clone());
        lists.into_iter().filter(|list| !list.is_empty()).collect()
    }
}

/// Which of `columns` (in lower case) `statement` compares, and sorts or groups by.
pub(super) fn compared_columns(statement: &str, columns: &[String]) -> ComparedColumns {
    let found: Vec<Piece<'_>> = pieces(statement)
        .into_iter()
        .filter(|piece| piece.kind != PieceKind::Blank)
        .collect();
    let mut compared = ComparedColumns::default();
    let mut ordering = false;
    let add = |list: &mut Vec<String>, name: String| {
        if !list.contains(&name) {
            list.push(name);
        }
    };
    for (at, piece) in found.iter().enumerate() {
        if (piece.is_word("order") || piece.is_word("group"))
            && found.get(at + 1).is_some_and(|next| next.is_word("by"))
        {
            ordering = true;
        } else if ["limit", "having", "union", "select", "where", "window"]
            .iter()
            .any(|word| piece.is_word(word))
            || piece.text == ")"
        {
            ordering = false;
        }
        let Some(name) = piece.name().filter(|name| columns.contains(name)) else {
            continue;
        };
        if ordering {
            add(&mut compared.order, name);
            continue;
        }
        let symbol = |place: Option<usize>| {
            place
                .and_then(|place| found.get(place))
                .map_or("", |piece| piece.text)
        };
        let owner = if symbol(at.checked_sub(1)) == "." {
            2
        } else {
            0
        };
        let before = symbol(at.checked_sub(owner + 1));
        let after = symbol(Some(at + 1)).to_ascii_lowercase();
        let then = symbol(Some(at + 2));
        match after.as_str() {
            "=" | "in" | "is" => add(&mut compared.equal, name),
            "<" | ">" if then != ">" => add(&mut compared.range, name),
            "between" | "like" | "glob" => add(&mut compared.range, name),
            _ => match before {
                "=" => add(&mut compared.equal, name),
                "<" | ">" => add(&mut compared.range, name),
                _ => {}
            },
        }
    }
    compared
}

/// The names `statement` holds, in lower case.
pub(super) fn names_in(statement: &str) -> BTreeSet<String> {
    pieces(statement).iter().filter_map(Piece::name).collect()
}

#[cfg(test)]
mod tests {
    use super::{ComparedColumns, compared_columns, pending, statements, with_parameters};
    use std::collections::BTreeMap;

    #[test]
    fn a_trigger_s_body_is_part_of_its_statement() {
        let trigger = "CREATE TEMP TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET b = CASE b WHEN 1 THEN 2 END; END;";
        let text = format!("{trigger} SELECT ';' -- ;\n; SELECT");
        assert_eq!(
            statements(&text),
            (vec![trigger, " SELECT ';' -- ;\n;"], " SELECT")
        );
        assert_eq!(pending("CREATE TRIGGER t BEGIN SELECT 1;").complete_to, 0);
        assert_eq!(pending("SELECT 1; SELECT '").complete_to, 9);
    }

    #[test]
    fn parameters_become_their_literals_outside_strings() {
        let values = BTreeMap::from([
            (":a".to_owned(), "'x'".to_owned()),
            ("?1".to_owned(), "7".to_owned()),
        ]);
        assert_eq!(
            with_parameters("SELECT :a, ':a', ?, ?1, $b", &values),
            "SELECT 'x', ':a', 7, 7, NULL"
        );
    }

    #[test]
    fn the_columns_a_statement_compares_are_found_with_their_use() {
        let columns: Vec<String> = ["a", "b", "c", "d"].map(str::to_owned).to_vec();
        assert_eq!(
            compared_columns(
                "SELECT d FROM t WHERE t.a = ? AND 5 < b ORDER BY c DESC",
                &columns
            ),
            ComparedColumns {
                equal: vec!["a".to_owned()],
                range: vec!["b".to_owned()],
                order: vec!["c".to_owned()],
            }
        );
    }
}
