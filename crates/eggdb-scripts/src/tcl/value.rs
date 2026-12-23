//! Tcl's values. Every value is a text; numbers, lists and dictionaries keep their own form until
//! somebody asks for the text.

use crate::counted::{self, Text};
use crate::text::number_text;
use std::collections::BTreeMap;
use std::rc::Rc;

/// Lists nested deeper than this are kept as texts, so that no value nests without end.
const MOST_NESTING: usize = 64;

#[derive(Debug, Clone)]
pub(super) enum Value {
    Text(Text),
    Integer(i128),
    Number(f64),
    List(Rc<List>),
    Dict(Rc<Dict>),
}

#[derive(Debug)]
pub(super) struct List {
    items: Vec<Value>,
    depth: usize,
    bytes: usize,
}

/// Names with values, in the order they came.
#[derive(Debug)]
pub(super) struct Dict {
    entries: Vec<(Text, Value)>,
    places: BTreeMap<Text, usize>,
    depth: usize,
    bytes: usize,
}

const ITEM_BYTES: usize = size_of::<Value>() * 2;
const ENTRY_BYTES: usize = size_of::<(Text, Value)>() * 3;

impl Drop for List {
    fn drop(&mut self) {
        counted::subtract(self.bytes);
    }
}

impl Drop for Dict {
    fn drop(&mut self) {
        counted::subtract(self.bytes);
    }
}

impl Default for Value {
    fn default() -> Self {
        Self::text("")
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

fn shallow(value: Value) -> Value {
    if value.depth() >= MOST_NESTING { Value::Text(value.to_text()) } else { value }
}

impl List {
    pub(super) fn new(items: Vec<Value>) -> Self {
        let items: Vec<Value> = items.into_iter().map(shallow).collect();
        let bytes = items.len() * ITEM_BYTES;
        counted::add(bytes);
        let depth = items.iter().map(Value::depth).max().unwrap_or(0) + 1;
        Self { items, depth, bytes }
    }

    pub(super) fn items(&self) -> &[Value] {
        &self.items
    }

    fn push(&mut self, value: Value) {
        let value = shallow(value);
        self.depth = self.depth.max(value.depth() + 1);
        self.items.push(value);
        self.bytes += ITEM_BYTES;
        counted::add(ITEM_BYTES);
    }
}

impl Dict {
    pub(super) fn new(entries: impl IntoIterator<Item = (Text, Value)>) -> Self {
        let mut dict = Self { entries: Vec::new(), places: BTreeMap::new(), depth: 1, bytes: 0 };
        for (key, value) in entries {
            dict.set(key, value);
        }
        dict
    }

    pub(super) fn entries(&self) -> &[(Text, Value)] {
        &self.entries
    }

    pub(super) fn get(&self, key: &str) -> Option<&Value> {
        self.places.get(key).and_then(|at| self.entries.get(*at)).map(|(_, value)| value)
    }

    fn set(&mut self, key: Text, value: Value) {
        let value = shallow(value);
        self.depth = self.depth.max(value.depth() + 1);
        if let Some(entry) = self.places.get(&*key).and_then(|at| self.entries.get_mut(*at)) {
            entry.1 = value;
            return;
        }
        self.places.insert(key.clone(), self.entries.len());
        self.entries.push((key, value));
        self.bytes += ENTRY_BYTES;
        counted::add(ENTRY_BYTES);
    }

    fn remove(&mut self, key: &str) {
        let Some(at) = self.places.remove(key) else { return };
        self.entries.remove(at);
        for place in self.places.values_mut() {
            *place -= usize::from(*place > at);
        }
    }

    fn copied(&self) -> Self {
        Self::new(self.entries.iter().cloned())
    }
}

/// `dict` with `key` set, changed in place when nothing else holds it.
pub(super) fn with_entry(mut dict: Rc<Dict>, key: Text, value: Value) -> Rc<Dict> {
    match Rc::get_mut(&mut dict) {
        Some(own) => {
            own.set(key, value);
            dict
        }
        None => {
            let mut copy = dict.copied();
            copy.set(key, value);
            Rc::new(copy)
        }
    }
}

pub(super) fn without_entry(mut dict: Rc<Dict>, key: &str) -> Rc<Dict> {
    if dict.get(key).is_none() {
        return dict;
    }
    match Rc::get_mut(&mut dict) {
        Some(own) => {
            own.remove(key);
            dict
        }
        None => {
            let mut copy = dict.copied();
            copy.remove(key);
            Rc::new(copy)
        }
    }
}

/// `list` with `values` at its end, changed in place when nothing else holds it.
pub(super) fn with_items(mut list: Rc<List>, values: impl IntoIterator<Item = Value>) -> Rc<List> {
    match Rc::get_mut(&mut list) {
        Some(own) => {
            values.into_iter().for_each(|value| own.push(value));
            list
        }
        None => Rc::new(List::new(list.items.iter().cloned().chain(values).collect())),
    }
}

impl Value {
    pub(super) fn text(text: impl Into<Text>) -> Self {
        Self::Text(text.into())
    }

    pub(super) fn truth(value: bool) -> Self {
        Self::Integer(i128::from(value))
    }

    pub(super) fn count(count: usize) -> Self {
        Self::Integer(count as i128)
    }

    pub(super) fn list(items: Vec<Value>) -> Self {
        Self::List(Rc::new(List::new(items)))
    }

    fn depth(&self) -> usize {
        match self {
            Self::List(list) => list.depth,
            Self::Dict(dict) => dict.depth,
            _ => 0,
        }
    }

    pub(super) fn to_text(&self) -> Text {
        match self {
            Self::Text(text) => text.clone(),
            Self::Integer(number) => Text::from(number.to_string()),
            Self::Number(number) => Text::from(shown_number(*number)),
            Self::List(list) => {
                let mut text = String::new();
                for item in &list.items {
                    push_element(&item.to_text(), &mut text);
                }
                Text::from(text)
            }
            Self::Dict(dict) => {
                let mut text = String::new();
                for (key, value) in &dict.entries {
                    push_element(key, &mut text);
                    push_element(&value.to_text(), &mut text);
                }
                Text::from(text)
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Text(text) => text.is_empty(),
            Self::List(list) => list.items.is_empty(),
            Self::Dict(dict) => dict.entries.is_empty(),
            _ => false,
        }
    }

    /// The value as a number, when it is one.
    pub(super) fn numeric(&self) -> Option<Self> {
        match self {
            Self::Integer(_) | Self::Number(_) => Some(self.clone()),
            Self::Text(text) => number_of(text),
            other => number_of(&other.to_text()),
        }
    }

    pub(super) fn integer(&self) -> Result<i128, String> {
        match self.numeric() {
            Some(Self::Integer(number)) => Ok(number),
            _ => Err(format!("expected integer but got \"{}\"", &*self.to_text())),
        }
    }

    pub(super) fn number(&self) -> Result<f64, String> {
        match self.numeric() {
            Some(Self::Integer(number)) => Ok(number as f64),
            Some(Self::Number(number)) => Ok(number),
            _ => Err(format!("expected floating-point number but got \"{}\"", &*self.to_text())),
        }
    }

    pub(super) fn boolean(&self) -> Result<bool, String> {
        match self.numeric() {
            Some(Self::Integer(number)) => return Ok(number != 0),
            Some(Self::Number(number)) => return Ok(number != 0.0),
            _ => {}
        }
        let text = self.to_text();
        truth_word(&text).ok_or_else(|| format!("expected boolean value but got \"{}\"", &*text))
    }

    pub(super) fn to_list(&self) -> Result<Rc<List>, String> {
        match self {
            Self::List(list) => Ok(Rc::clone(list)),
            Self::Dict(dict) => {
                let items = dict.entries.iter().flat_map(|(key, value)| [Self::Text(key.clone()), value.clone()]).collect();
                Ok(Rc::new(List::new(items)))
            }
            other => {
                let items = split_list(&other.to_text())?;
                Ok(Rc::new(List::new(items.into_iter().map(Self::text).collect())))
            }
        }
    }

    pub(super) fn to_dict(&self) -> Result<Rc<Dict>, String> {
        if let Self::Dict(dict) = self {
            return Ok(Rc::clone(dict));
        }
        let list = self.to_list()?;
        let (pairs, rest) = list.items.as_chunks::<2>();
        if !rest.is_empty() {
            return Err("missing value to go with key".to_owned());
        }
        Ok(Rc::new(Dict::new(pairs.iter().map(|[key, value]| (key.to_text(), value.clone())))))
    }
}

pub(super) fn truth_word(text: &str) -> Option<bool> {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let is_start = |word: &str, least: usize| lower.len() >= least && word.starts_with(&*lower);
    if is_start("true", 1) || is_start("yes", 1) || lower == "on" {
        Some(true)
    } else if is_start("false", 1) || is_start("no", 1) || is_start("off", 2) {
        Some(false)
    } else {
        None
    }
}

fn shown_number(number: f64) -> String {
    if number.is_nan() {
        "NaN".to_owned()
    } else if number.is_infinite() {
        if number > 0.0 { "Inf" } else { "-Inf" }.to_owned()
    } else {
        number_text(number, true)
    }
}

/// The number a whole text is, with spaces around it allowed.
pub(super) fn number_of(text: &str) -> Option<Value> {
    let text = text.trim();
    let (is_negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if !digits.starts_with(|first: char| first.is_ascii_digit() || first == '.' || first == 'I' || first == 'i' || first == 'N' || first == 'n') {
        return None;
    }
    let lower = digits.get(..2).unwrap_or_default().to_ascii_lowercase();
    let radix = match lower.as_str() {
        "0x" => Some(16),
        "0o" => Some(8),
        "0b" => Some(2),
        _ => None,
    };
    let sign = if is_negative { -1 } else { 1 };
    if let Some(radix) = radix {
        let digits = digits.get(2..).filter(|digits| digits.starts_with(|digit: char| digit.is_digit(radix)))?;
        return i128::from_str_radix(digits, radix).ok().map(|number| Value::Integer(number * sign));
    }
    if digits.bytes().all(|digit| digit.is_ascii_digit()) && !digits.is_empty() {
        return match digits.parse::<i128>() {
            Ok(number) => Some(Value::Integer(number * sign)),
            Err(_) => digits.parse::<f64>().ok().map(|number| Value::Number(number * sign as f64)),
        };
    }
    let is_word = matches!(digits.to_ascii_lowercase().as_str(), "inf" | "infinity" | "nan");
    let is_number = digits.bytes().all(|letter| letter.is_ascii_digit() || matches!(letter, b'.' | b'e' | b'E' | b'+' | b'-'));
    (is_word || is_number).then(|| digits.parse::<f64>().ok().map(|number| Value::Number(number * sign as f64)))?
}

/// Adds one element to the text of a list, quoted so that it reads back as itself.
fn push_element(element: &str, list: &mut String) {
    if !list.is_empty() {
        list.push(' ');
    }
    if element.is_empty() {
        list.push_str("{}");
        return;
    }
    let is_special = |letter: char| letter.is_whitespace() || matches!(letter, '{' | '}' | '[' | ']' | '$' | '"' | ';' | '\\');
    let needs_quotes = element.chars().any(is_special) || list.is_empty() && element.starts_with('#');
    if !needs_quotes {
        list.push_str(element);
        return;
    }
    let mut depth = 0i64;
    let mut fits_braces = true;
    let mut letters = element.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '\\' => fits_braces &= letters.next().is_some_and(|next| next != '\n'),
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                fits_braces &= depth >= 0;
            }
            _ => {}
        }
    }
    if fits_braces && depth == 0 {
        list.push('{');
        list.push_str(element);
        list.push('}');
        return;
    }
    for (at, letter) in element.chars().enumerate() {
        match letter {
            '\n' => list.push_str("\\n"),
            '\t' => list.push_str("\\t"),
            '\r' => list.push_str("\\r"),
            '#' if at == 0 => list.push_str("\\#"),
            letter => {
                if is_special(letter) {
                    list.push('\\');
                }
                list.push(letter);
            }
        }
    }
}

/// The elements of a list's text.
pub(super) fn split_list(text: &str) -> Result<Vec<String>, String> {
    let mut items = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let mut item = String::new();
        match first {
            '{' => {
                let mut depth = 0usize;
                let mut end = None;
                let mut is_escaped = false;
                for (at, letter) in rest.char_indices() {
                    if is_escaped {
                        is_escaped = false;
                        continue;
                    }
                    match letter {
                        '\\' => is_escaped = true,
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = Some(at);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let Some(end) = end else { return Err("unmatched open brace in list".to_owned()) };
                item.push_str(rest.get(1..end).unwrap_or_default());
                rest = rest.get(end + 1..).unwrap_or_default();
                if rest.starts_with(|next: char| !next.is_whitespace()) {
                    let next: String = rest.chars().take_while(|letter| !letter.is_whitespace()).take(20).collect();
                    return Err(format!("list element in braces followed by \"{next}\" instead of space"));
                }
            }
            '"' => {
                rest = rest.get(1..).unwrap_or_default();
                loop {
                    let Some(letter) = rest.chars().next() else { return Err("unmatched open quote in list".to_owned()) };
                    rest = rest.get(letter.len_utf8()..).unwrap_or_default();
                    match letter {
                        '"' => break,
                        '\\' => rest = super::parse::escape(rest, &mut item),
                        letter => item.push(letter),
                    }
                }
                if rest.starts_with(|next: char| !next.is_whitespace()) {
                    let next: String = rest.chars().take_while(|letter| !letter.is_whitespace()).take(20).collect();
                    return Err(format!("list element in quotes followed by \"{next}\" instead of space"));
                }
            }
            _ => {
                while let Some(letter) = rest.chars().next().filter(|letter| !letter.is_whitespace()) {
                    rest = rest.get(letter.len_utf8()..).unwrap_or_default();
                    if letter == '\\' {
                        rest = super::parse::escape(rest, &mut item);
                    } else {
                        item.push(letter);
                    }
                }
            }
        }
        items.push(item);
        rest = rest.trim_start();
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::{Value, number_of, split_list};

    #[test]
    fn a_list_reads_back_as_its_elements() {
        let items = ["plain", "", "two words", "{", "a}b", "back\\", "#first", "$x [y]", "line\nbreak", "\"quoted\""];
        let list = Value::list(items.iter().map(|item| Value::from(*item)).collect());
        assert_eq!(split_list(&list.to_text()).unwrap(), items);
        assert_eq!(&*Value::list(vec!["a b".into(), "c".into(), "".into()]).to_text(), "{a b} c {}");
        assert!(split_list("{open").is_err());
        assert!(split_list("{a}b").is_err());
    }

    #[test]
    fn a_deeply_nested_list_keeps_its_text() {
        let mut nested = Value::from("x y");
        for _ in 0..1000 {
            nested = Value::list(vec![nested]);
        }
        assert_eq!(&*nested.to_text(), format!("{}x y{}", "{".repeat(1000), "}".repeat(1000)));
    }

    #[test]
    fn numbers_are_whole_texts() {
        assert!(matches!(number_of(" 42 "), Some(Value::Integer(42))));
        assert!(matches!(number_of("-0x1F"), Some(Value::Integer(-31))));
        assert!(matches!(number_of("1e3"), Some(Value::Number(1000.0))));
        assert!(number_of("12 eggs").is_none());
        assert!(number_of("").is_none());
        assert_eq!(Value::from("yes").boolean(), Ok(true));
    }
}
