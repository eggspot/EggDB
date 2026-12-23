use crate::ispell::Ispell;
use crate::segment::segmented_words;
use crate::thesaurus::Thesaurus;
use crate::vector::{Config, Lexer, words};
use std::collections::{BTreeMap, BTreeSet};

/// The token types of PostgreSQL's default text search parser, with its descriptions, as
/// `ts_token_type('default')` lists them.
pub const TOKEN_TYPES: [(&str, &str); 23] = [
    ("asciiword", "Word, all ASCII"),
    ("word", "Word, all letters"),
    ("numword", "Word, letters and digits"),
    ("asciihword", "Hyphenated word, all ASCII"),
    ("hword", "Hyphenated word, all letters"),
    ("numhword", "Hyphenated word, letters and digits"),
    ("hword_asciipart", "Hyphenated word part, all ASCII"),
    ("hword_part", "Hyphenated word part, all letters"),
    ("hword_numpart", "Hyphenated word part, letters and digits"),
    ("email", "Email address"),
    ("protocol", "Protocol head"),
    ("url", "URL"),
    ("host", "Host"),
    ("url_path", "URL path"),
    ("file", "File or path name"),
    ("sfloat", "Scientific notation"),
    ("float", "Decimal notation"),
    ("int", "Signed integer"),
    ("uint", "Unsigned integer"),
    ("version", "Version number"),
    ("tag", "XML tag"),
    ("entity", "XML entity"),
    ("blank", "Space symbols"),
];

const WORD_TYPES: [&str; 9] = [
    "asciiword",
    "word",
    "asciihword",
    "hword",
    "hword_asciipart",
    "hword_part",
    "numword",
    "numhword",
    "hword_numpart",
];

/// Whether `name` is one of the default parser's token types.
pub fn is_token_type(name: &str) -> bool {
    TOKEN_TYPES.iter().any(|(token_type, _)| *token_type == name)
}

/// The token type the default parser gives `word`, one of EggDB's words: `asciiword`,
/// `word`, `numword` or `uint`.
pub fn token_type_of(word: &str) -> &'static str {
    let digits = word.chars().filter(char::is_ascii_digit).count();
    let letters = word.chars().count() - digits;
    match (letters, digits) {
        (0, _) => "uint",
        (_, 0) if word.is_ascii() => "asciiword",
        (_, 0) => "word",
        _ => "numword",
    }
}

/// The stop words a dictionary drops.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StopWords {
    /// None.
    #[default]
    None,
    /// The list of a built-in configuration, as PostgreSQL's `<language>.stop` file holds it.
    Of(Config),
    /// The words listed (lower case).
    Listed(BTreeSet<String>),
}

impl StopWords {
    fn contains(&self, lower: &str) -> bool {
        match self {
            Self::None => false,
            Self::Of(config) => config.is_stop_word(lower),
            Self::Listed(words) => words.contains(lower),
        }
    }
}

/// What a dictionary makes of a word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recognition {
    /// The word becomes this lexeme.
    Lexeme(String),
    /// The word stands for each of these lexemes, all at its place.
    Several(Vec<String>),
    /// The word is a stop word and is dropped.
    Stop,
    /// The dictionary does not know the word; the next one in the mapping is asked.
    Unknown,
    /// The dictionary changed the word, and the next one in the mapping is asked about the
    /// changed word, as a filtering dictionary does.
    Filtered(String),
}

/// A text search dictionary, after one of PostgreSQL's templates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dictionary {
    /// The `simple` template: the word in lower case unless it is a stop word; with `accept`
    /// off, words that are not stop words are left to the next dictionary.
    Simple {
        /// The stop words dropped.
        stop_words: StopWords,
        /// Whether a word that is not a stop word is taken as it is.
        accept: bool,
    },
    /// The `snowball` template: the stem of every word that is not a stop word.
    Snowball {
        /// The language stemmed.
        language: Config,
        /// The stop words dropped.
        stop_words: StopWords,
    },
    /// The `ispell` template: a form of a listed word becomes its first base word; other
    /// words are left to the next dictionary.
    Ispell {
        /// The word list and affix rules.
        ispell: Box<Ispell>,
        /// The stop words dropped.
        stop_words: StopWords,
    },
    /// The `synonym` template: a listed word becomes its synonym; other words are left to the
    /// next dictionary.
    Synonym {
        /// Each word (lower case unless `case_sensitive`) with its replacement.
        synonyms: BTreeMap<String, String>,
        /// Whether words are matched as written.
        case_sensitive: bool,
    },
    /// The `thesaurus` template: a listed phrase becomes its substitute lexemes; other words
    /// are left to the next dictionary.
    Thesaurus {
        /// The rules and the subdictionary normalizing them.
        thesaurus: Box<Thesaurus>,
    },
    /// dict_int's `intdict_template`: a number cut to its first `longest` digits, or dropped
    /// when it is longer.
    Integer {
        /// The most digits a number keeps.
        longest: usize,
        /// Whether a longer number is a stop word instead of being cut.
        rejects_long: bool,
        /// Whether a leading sign is dropped.
        drops_sign: bool,
    },
    /// dict_xsyn's `xsyn_template`: a listed word stands for its synonyms.
    ExtendedSynonym {
        /// What each word (lower case) stands for.
        synonyms: BTreeMap<String, Vec<String>>,
    },
    /// The `unaccent` template, a filtering dictionary: the word without its accents goes on
    /// to the next dictionary.
    Unaccent,
}

impl Dictionary {
    /// What this dictionary makes of `word`.
    pub fn recognize(&self, word: &str) -> Recognition {
        let lower = word.to_lowercase();
        match self {
            Self::Simple { stop_words, accept } => {
                if stop_words.contains(&lower) {
                    Recognition::Stop
                } else if *accept {
                    Recognition::Lexeme(lower)
                } else {
                    Recognition::Unknown
                }
            }
            Self::Snowball { language, stop_words } => {
                if stop_words.contains(&lower) {
                    Recognition::Stop
                } else {
                    Recognition::Lexeme(language.stem(&lower))
                }
            }
            Self::Ispell { ispell, stop_words } => {
                if stop_words.contains(&lower) {
                    return Recognition::Stop;
                }
                match ispell.base_words(&lower).into_iter().next() {
                    Some(base) => Recognition::Lexeme(base),
                    None => Recognition::Unknown,
                }
            }
            Self::Synonym { synonyms, case_sensitive } => {
                let key = if *case_sensitive { word } else { lower.as_str() };
                match synonyms.get(key) {
                    Some(synonym) if *case_sensitive => Recognition::Lexeme(synonym.clone()),
                    Some(synonym) => Recognition::Lexeme(synonym.to_lowercase()),
                    None => Recognition::Unknown,
                }
            }
            Self::Thesaurus { thesaurus } => thesaurus.recognize(word),
            Self::Integer { longest, rejects_long, drops_sign } => {
                let digits = if *drops_sign { word.trim_start_matches(['+', '-']) } else { word };
                if digits.chars().count() <= *longest {
                    Recognition::Lexeme(digits.to_owned())
                } else if *rejects_long {
                    Recognition::Stop
                } else {
                    Recognition::Lexeme(digits.chars().take(*longest).collect())
                }
            }
            Self::ExtendedSynonym { synonyms } => match synonyms.get(&lower) {
                Some(lexemes) => Recognition::Several(lexemes.clone()),
                None => Recognition::Unknown,
            },
            Self::Unaccent => Recognition::Filtered(eggdb_text::unaccent(word)),
        }
    }
}

/// The words of a stop word list written as PostgreSQL's `.stop` files are, one per line, or
/// separated by spaces or commas; lower cased.
pub fn word_list(text: &str) -> BTreeSet<String> {
    text.split(|character: char| character.is_whitespace() || character == ',')
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The pairs of a synonym list written as PostgreSQL's `.syn` files are, a word and its
/// synonym on each line (or separated by commas); a line of one word is skipped.
pub fn synonym_list(text: &str, case_sensitive: bool) -> BTreeMap<String, String> {
    text.split(['\n', ','])
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let word = parts.next()?;
            let synonym = parts.next()?.trim_end_matches('*');
            let word = if case_sensitive { word.to_owned() } else { word.to_lowercase() };
            Some((word, synonym.to_owned()))
        })
        .collect()
}

/// What each word of an extended synonym list stands for, the list written as dict_xsyn's
/// `.rules` files are: a word and its synonyms on each line, `#` before a comment.
pub fn extended_synonyms(
    rules: &str,
    matches_word: bool,
    matches_synonyms: bool,
    keeps_word: bool,
    keeps_synonyms: bool,
) -> BTreeMap<String, Vec<String>> {
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in rules.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let words: Vec<String> = line.split_whitespace().map(str::to_lowercase).collect();
        let Some((word, synonyms)) = words.split_first() else {
            continue;
        };
        let kept: Vec<String> = keeps_word
            .then_some(word)
            .into_iter()
            .chain(synonyms.iter().filter(|_| keeps_synonyms))
            .cloned()
            .collect();
        let matched = matches_word.then_some(word).into_iter().chain(synonyms.iter().filter(|_| matches_synonyms));
        for key in matched {
            found.entry(key.clone()).or_insert_with(|| kept.clone());
        }
    }
    found
}

/// A text search configuration built from dictionaries, as `CREATE TEXT SEARCH
/// CONFIGURATION` and `ALTER ... MAPPING` make one: each token type with the dictionaries
/// asked in turn. A word whose token type maps to no dictionary, or that no dictionary knows,
/// is dropped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Analyzer {
    mappings: BTreeMap<String, Vec<Dictionary>>,
    segments: bool,
}

impl Analyzer {
    /// An analyzer with no mappings; `segments` cuts text without spaces into pieces as the
    /// `cjk` and `thai` configurations do.
    pub fn new(segments: bool) -> Self {
        Self {
            mappings: BTreeMap::new(),
            segments,
        }
    }

    /// Maps `token_type` to `dictionaries`, replacing its earlier mapping.
    pub fn map(&mut self, token_type: &str, dictionaries: Vec<Dictionary>) {
        self.mappings.insert(token_type.to_owned(), dictionaries);
    }

    /// The token types a built-in configuration maps to its own stemmer (the word types),
    /// the others mapping to the `simple` dictionary, as PostgreSQL's built-in configurations
    /// do.
    pub fn word_types() -> &'static [&'static str] {
        &WORD_TYPES
    }

    fn phrase_at(&self, words: &[&str], index: usize) -> Option<(usize, Vec<String>)> {
        let dictionaries = self.mappings.get(token_type_of(words[index]))?;
        for dictionary in dictionaries {
            if let Dictionary::Thesaurus { thesaurus } = dictionary {
                if let Some(found) = thesaurus.longest_match(&words[index..]) {
                    return Some(found);
                }
                continue;
            }
            if dictionary.recognize(words[index]) != Recognition::Unknown {
                return None;
            }
        }
        None
    }
}

impl Lexer for &Analyzer {
    fn words<'t>(self, text: &'t str) -> Vec<&'t str> {
        if self.segments {
            segmented_words(text)
        } else {
            words(text)
        }
    }

    fn lexeme(self, word: &str) -> Option<String> {
        self.alternatives(word).into_iter().next()
    }

    fn alternatives(self, word: &str) -> Vec<String> {
        let Some(dictionaries) = self.mappings.get(token_type_of(word)) else {
            return Vec::new();
        };
        let mut current = word.to_owned();
        let mut filtered = false;
        for dictionary in dictionaries {
            match dictionary.recognize(&current) {
                Recognition::Lexeme(lexeme) => return vec![lexeme],
                Recognition::Several(lexemes) => return lexemes,
                Recognition::Stop => return Vec::new(),
                Recognition::Unknown => {}
                Recognition::Filtered(changed) => {
                    current = changed;
                    filtered = true;
                }
            }
        }
        filtered.then(|| current.to_lowercase()).into_iter().collect()
    }

    fn lexemes(self, words: &[&str]) -> Vec<(usize, String)> {
        let mut found = Vec::new();
        let mut index = 0;
        while index < words.len() {
            match self.phrase_at(words, index) {
                Some((covered, substitute)) => {
                    found.extend(
                        substitute
                            .into_iter()
                            .enumerate()
                            .map(|(offset, lexeme)| (index + offset, lexeme)),
                    );
                    index += covered.max(1);
                }
                None => {
                    found.extend(self.alternatives(words[index]).into_iter().map(|lexeme| (index, lexeme)));
                    index += 1;
                }
            }
        }
        found
    }

    fn segments(self) -> bool {
        self.segments
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TsVector;

    #[test]
    fn mappings_ask_dictionaries_in_turn() {
        let synonyms = Dictionary::Synonym {
            synonyms: synonym_list("postgres pgsql\npostgresql pgsql", false),
            case_sensitive: false,
        };
        let stem = Dictionary::Snowball {
            language: Config::English,
            stop_words: StopWords::Listed(word_list("the, a")),
        };
        let mut analyzer = Analyzer::new(false);
        analyzer.map("asciiword", vec![synonyms, stem]);
        let vector = TsVector::from_text(&analyzer, "The Postgres databases 42");
        assert_eq!(vector.to_string(), "'databas':3 'pgsql':2");
        assert_eq!(token_type_of("42"), "uint");
        assert_eq!(token_type_of("über"), "word");
    }
}
