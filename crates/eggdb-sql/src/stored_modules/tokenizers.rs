//! The tokenizers of SQLite's full-text tables, from its FTS3 and FTS5 documentation:
//! `unicode61`, `ascii`, `simple`, `porter` (Porter's 1980 algorithm, from his paper) and
//! `trigram`; and the table `fts3tokenize`.

use super::wrong;
use crate::error::SqlResult;
use crate::native_tables::{
    NativeColumn, NativeConstraint, NativeModule, NativeOperator, NativeRowSink, NativeTable,
};
use crate::types::Value;
use std::sync::Arc;

/// A token with the bytes of the text it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) text: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Words {
    /// Letters and digits of every script.
    Unicode,
    /// ASCII's letters and digits, and every character beyond ASCII.
    Ascii,
    /// Three characters in a row.
    Trigram,
}

/// How a full-text table cuts its texts into tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tokenizer {
    words: Words,
    stems: bool,
    strips_marks: bool,
    keeps_case: bool,
    more: Vec<char>,
    fewer: Vec<char>,
}

fn is_mark(character: char) -> bool {
    eggdb_text::combining_class(character) != 0
}

impl Tokenizer {
    pub(crate) fn unicode() -> Self {
        Self {
            words: Words::Unicode,
            stems: false,
            strips_marks: true,
            keeps_case: false,
            more: Vec::new(),
            fewer: Vec::new(),
        }
    }

    pub(crate) fn simple() -> Self {
        Self {
            words: Words::Ascii,
            strips_marks: false,
            ..Self::unicode()
        }
    }

    /// The tokenizer FTS5's `tokenize` option names.
    pub(crate) fn of_fts5(words: &[String]) -> SqlResult<Self> {
        let unknown = |name: &str| wrong(format!("no such tokenizer: {name}"));
        let bad = || wrong("error in tokenizer constructor");
        let (name, options) = match words.split_first() {
            None => return Ok(Self::unicode()),
            Some((name, options)) => (name.to_ascii_lowercase(), options),
        };
        let mut tokenizer = match name.as_str() {
            "porter" => {
                let mut inner = Self::of_fts5(options)?;
                inner.stems = true;
                return Ok(inner);
            }
            "unicode61" => Self::unicode(),
            "ascii" => Self::simple(),
            "trigram" => Self {
                words: Words::Trigram,
                strips_marks: false,
                ..Self::unicode()
            },
            _ => return Err(unknown(&name)),
        };
        for pair in options.chunks(2) {
            let [option, value] = pair else {
                return Err(bad());
            };
            match (option.to_ascii_lowercase().as_str(), value.as_str()) {
                ("remove_diacritics", "0") => tokenizer.strips_marks = false,
                ("remove_diacritics", "1" | "2") => tokenizer.strips_marks = true,
                ("case_sensitive", "0" | "1") if tokenizer.words == Words::Trigram => {
                    tokenizer.keeps_case = value == "1";
                }
                ("tokenchars", characters) => tokenizer.more.extend(characters.chars()),
                ("separators", characters) => tokenizer.fewer.extend(characters.chars()),
                ("categories", _) => {}
                _ => return Err(bad()),
            }
        }
        Ok(tokenizer)
    }

    /// The tokenizer FTS3's and FTS4's `tokenize=` names.
    pub(crate) fn of_fts4(words: &[String]) -> SqlResult<Self> {
        let Some((name, options)) = words.split_first() else {
            return Ok(Self::simple());
        };
        let mut tokenizer = match name.to_ascii_lowercase().as_str() {
            "simple" => Self::simple(),
            "porter" => Self {
                stems: true,
                ..Self::simple()
            },
            "unicode61" => Self::unicode(),
            other => return Err(wrong(format!("unknown tokenizer: {other}"))),
        };
        for option in options {
            match option.split_once('=') {
                Some(("remove_diacritics", "0")) => tokenizer.strips_marks = false,
                Some(("remove_diacritics", "1" | "2")) => tokenizer.strips_marks = true,
                Some(("tokenchars", characters)) => tokenizer.more.extend(characters.chars()),
                Some(("separators", characters)) => tokenizer.fewer.extend(characters.chars()),
                _ => return Err(wrong("unknown tokenizer option")),
            }
        }
        Ok(tokenizer)
    }

    fn starts(&self, character: char) -> bool {
        if self.fewer.contains(&character) {
            return false;
        }
        self.more.contains(&character)
            || match self.words {
                Words::Unicode => character.is_alphanumeric() && !is_mark(character),
                Words::Ascii => character.is_ascii_alphanumeric() || !character.is_ascii(),
                Words::Trigram => true,
            }
    }

    fn continues(&self, character: char) -> bool {
        self.starts(character) || (self.words == Words::Unicode && is_mark(character))
    }

    fn folded(&self, word: &str) -> String {
        if self.words == Words::Ascii {
            return word.to_ascii_lowercase();
        }
        let lower = if self.keeps_case {
            word.to_owned()
        } else {
            word.to_lowercase()
        };
        if !self.strips_marks || lower.is_ascii() {
            return lower;
        }
        let plain: String = eggdb_text::normalize(&lower, eggdb_text::Form::Nfd)
            .chars()
            .filter(|character| !is_mark(*character))
            .collect();
        eggdb_text::normalize(&plain, eggdb_text::Form::Nfc)
    }

    pub(crate) fn tokens(&self, text: &str) -> Vec<Token> {
        if self.words == Words::Trigram {
            return self.trigrams(text);
        }
        let mut found = Vec::new();
        let mut start = None;
        let ends = text.char_indices().chain([(text.len(), '\0')]);
        for (at, character) in ends {
            let inside = at < text.len();
            match start {
                None if inside && self.starts(character) => start = Some(at),
                Some(from) if !inside || !self.continues(character) => {
                    found.push(self.token(text, from, at));
                    start = None;
                }
                _ => {}
            }
        }
        found
    }

    fn token(&self, text: &str, start: usize, end: usize) -> Token {
        let folded = self.folded(&text[start..end]);
        Token {
            text: if self.stems {
                porter_stem(&folded)
            } else {
                folded
            },
            start,
            end,
        }
    }

    fn trigrams(&self, text: &str) -> Vec<Token> {
        let places: Vec<usize> = text
            .char_indices()
            .map(|(at, _)| at)
            .chain([text.len()])
            .collect();
        places
            .windows(4)
            .map(|window| self.token(text, window[0], window[3]))
            .collect()
    }
}

/// The words of a tokenizer's option: apart at spaces, quoted ones whole.
pub(crate) fn option_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let end = if matches!(first, '\'' | '"') {
            let mut at = 1;
            loop {
                match rest[at..].find(first) {
                    Some(length) if rest[at + length + 1..].starts_with(first) => at += length + 2,
                    Some(length) => break at + length + 1,
                    None => break rest.len(),
                }
            }
        } else {
            rest.find(char::is_whitespace).unwrap_or(rest.len())
        };
        words.push(super::dequoted(&rest[..end]));
        rest = rest[end..].trim_start();
    }
    words
}

struct Stem(Vec<u8>);

impl Stem {
    fn is_consonant(&self, at: usize) -> bool {
        match self.0[at] {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' => at == 0 || !self.is_consonant(at - 1),
            _ => true,
        }
    }

    fn measure(&self, length: usize) -> usize {
        (1..length)
            .filter(|at| self.is_consonant(*at) && !self.is_consonant(at - 1))
            .count()
    }

    fn has_vowel(&self, length: usize) -> bool {
        (0..length).any(|at| !self.is_consonant(at))
    }

    fn ends_double(&self) -> bool {
        let length = self.0.len();
        length > 1 && self.0[length - 1] == self.0[length - 2] && self.is_consonant(length - 1)
    }

    fn ends_short(&self, length: usize) -> bool {
        length > 2
            && self.is_consonant(length - 3)
            && !self.is_consonant(length - 2)
            && self.is_consonant(length - 1)
            && !matches!(self.0[length - 1], b'w' | b'x' | b'y')
    }

    fn before(&self, ending: &str) -> Option<usize> {
        self.0
            .ends_with(ending.as_bytes())
            .then(|| self.0.len() - ending.len())
    }

    fn replace(&mut self, length: usize, with: &str) {
        self.0.truncate(length);
        self.0.extend_from_slice(with.as_bytes());
    }

    fn replace_first(&mut self, endings: &[(&str, &str)], least: usize) {
        for (ending, with) in endings {
            if let Some(length) = self.before(ending) {
                if self.measure(length) > least {
                    self.replace(length, with);
                }
                return;
            }
        }
    }

    fn step_one(&mut self) {
        if let Some(length) = self.before("sses").or_else(|| self.before("ies")) {
            let with = if self.0.ends_with(b"sses") { "ss" } else { "i" };
            self.replace(length, with);
        } else if self.before("ss").is_none()
            && let Some(length) = self.before("s")
        {
            self.0.truncate(length);
        }
        if let Some(length) = self.before("eed") {
            if self.measure(length) > 0 {
                self.replace(length, "ee");
            }
        } else if let Some(length) = self
            .before("ed")
            .or_else(|| self.before("ing"))
            .filter(|length| self.has_vowel(*length))
        {
            self.0.truncate(length);
            if ["at", "bl", "iz"]
                .iter()
                .any(|ending| self.before(ending).is_some())
            {
                self.0.push(b'e');
            } else if self.ends_double() && !matches!(self.0.last(), Some(b'l' | b's' | b'z')) {
                self.0.pop();
            } else if self.measure(length) == 1 && self.ends_short(length) {
                self.0.push(b'e');
            }
        }
        if let Some(length) = self.before("y").filter(|length| self.has_vowel(*length)) {
            self.replace(length, "i");
        }
    }

    fn last_steps(&mut self) {
        self.replace_first(
            &[
                ("ational", "ate"),
                ("tional", "tion"),
                ("enci", "ence"),
                ("anci", "ance"),
                ("izer", "ize"),
                ("logi", "log"),
                ("bli", "ble"),
                ("alli", "al"),
                ("entli", "ent"),
                ("eli", "e"),
                ("ousli", "ous"),
                ("ization", "ize"),
                ("ation", "ate"),
                ("ator", "ate"),
                ("alism", "al"),
                ("iveness", "ive"),
                ("fulness", "ful"),
                ("ousness", "ous"),
                ("aliti", "al"),
                ("iviti", "ive"),
                ("biliti", "ble"),
            ],
            0,
        );
        self.replace_first(
            &[
                ("icate", "ic"),
                ("ative", ""),
                ("alize", "al"),
                ("iciti", "ic"),
                ("ical", "ic"),
                ("ful", ""),
                ("ness", ""),
            ],
            0,
        );
        let ends_ion = self
            .before("ion")
            .is_some_and(|length| length > 0 && matches!(self.0[length - 1], b's' | b't'));
        if ends_ion {
            self.replace_first(&[("ion", "")], 1);
        } else {
            self.replace_first(
                &[
                    ("al", ""),
                    ("ance", ""),
                    ("ence", ""),
                    ("er", ""),
                    ("ic", ""),
                    ("able", ""),
                    ("ible", ""),
                    ("ant", ""),
                    ("ement", ""),
                    ("ment", ""),
                    ("ent", ""),
                    ("ou", ""),
                    ("ism", ""),
                    ("ate", ""),
                    ("iti", ""),
                    ("ous", ""),
                    ("ive", ""),
                    ("ize", ""),
                ],
                1,
            );
        }
        if let Some(length) = self.before("e") {
            let measure = self.measure(length);
            if measure > 1 || (measure == 1 && !self.ends_short(length)) {
                self.0.truncate(length);
            }
        }
        if self.0.ends_with(b"ll") && self.measure(self.0.len()) > 1 {
            self.0.pop();
        }
    }
}

const SHORTEST_STEMMED: usize = 3;
const LONGEST_STEMMED: usize = 64;

/// The stem of `word`, which is in lower case.
fn porter_stem(word: &str) -> String {
    if !(SHORTEST_STEMMED..=LONGEST_STEMMED).contains(&word.len())
        || !word.bytes().all(|byte| byte.is_ascii_lowercase())
    {
        return word.to_owned();
    }
    let mut stem = Stem(word.as_bytes().to_vec());
    stem.step_one();
    stem.last_steps();
    String::from_utf8(stem.0).unwrap_or_else(|_| word.to_owned())
}

/// The module `fts3tokenize`, whose table shows the tokens of its column `input`.
pub(crate) struct TokenizerTable;

struct Tokenized(Tokenizer);

impl NativeModule for TokenizerTable {
    fn open(&self, _: &str, arguments: &[String], _: bool) -> Result<Arc<dyn NativeTable>, String> {
        let words: Vec<String> = arguments.iter().map(|word| super::dequoted(word)).collect();
        Tokenizer::of_fts4(&words)
            .map(|tokenizer| Arc::new(Tokenized(tokenizer)) as Arc<dyn NativeTable>)
            .map_err(|error| error.message().to_owned())
    }
}

impl NativeTable for Tokenized {
    fn columns(&self) -> Vec<NativeColumn> {
        let mut columns = vec![super::hidden_column("input")];
        columns.extend(
            ["token", "start", "end", "position"].map(|name| super::shown_column(name, "")),
        );
        columns
    }

    fn rows(
        &self,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> Result<(), String> {
        let input = constraints
            .iter()
            .find(|found| found.column == Some(0) && found.operator == NativeOperator::Equal)
            .and_then(|found| found.value.to_text());
        let Some(input) = input else {
            return Ok(());
        };
        for (position, token) in self.0.tokens(&input).into_iter().enumerate() {
            let row = vec![
                Value::Text(input.clone()),
                Value::Text(token.text),
                Value::BigInt(token.start as i64),
                Value::BigInt(token.end as i64),
                Value::BigInt(position as i64),
            ];
            if !sink(position as i64 + 1, row) {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Tokenizer, option_words, porter_stem};

    fn words(tokenizer: &Tokenizer, text: &str) -> Vec<String> {
        tokenizer
            .tokens(text)
            .into_iter()
            .map(|token| token.text)
            .collect()
    }

    #[test]
    fn unicode61_folds_case_and_marks_and_takes_more_characters() {
        let plain = Tokenizer::unicode();
        assert_eq!(
            words(&plain, "Crème-brûlée, 2 œufs"),
            ["creme", "brulee", "2", "œufs"]
        );
        let options = option_words("unicode61 remove_diacritics 0 tokenchars '-_' separators 'x'");
        let own = Tokenizer::of_fts5(&options).unwrap();
        assert_eq!(words(&own, "Crème-brûlée axb"), ["crème-brûlée", "a", "b"]);
    }

    #[test]
    fn a_token_knows_the_bytes_it_stands_for() {
        let tokens = Tokenizer::unicode().tokens("é ab");
        assert_eq!((tokens[1].start, tokens[1].end), (3, 5));
    }

    #[test]
    fn porter_s_examples_stem_as_in_his_paper() {
        for (word, stem) in [
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("feed", "feed"),
            ("agreed", "agre"),
            ("plastered", "plaster"),
            ("motoring", "motor"),
            ("hopping", "hop"),
            ("falling", "fall"),
            ("filing", "file"),
            ("happy", "happi"),
            ("sky", "sky"),
            ("relational", "relat"),
            ("conditional", "condit"),
            ("vietnamization", "vietnam"),
            ("triplicate", "triplic"),
            ("goodness", "good"),
            ("adoption", "adopt"),
            ("adjustment", "adjust"),
            ("controll", "control"),
            ("rate", "rate"),
            ("cease", "ceas"),
        ] {
            assert_eq!(porter_stem(word), stem, "{word}");
        }
    }

    #[test]
    fn trigrams_are_three_characters_and_overlap() {
        let tokenizer = Tokenizer::of_fts5(&["trigram".to_owned()]).unwrap();
        assert_eq!(words(&tokenizer, "aBéd"), ["abé", "béd"]);
        assert!(words(&tokenizer, "ab").is_empty());
    }
}
