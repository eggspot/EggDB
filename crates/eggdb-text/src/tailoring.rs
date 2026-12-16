//! Language tailorings of the root collation (#360), from CLDR's collation rules for the
//! languages whose alphabets put letters of their own after a base letter: Swedish and Finnish
//! (å, ä, ö after z), Danish and Norwegian (æ, ø, å after z), Spanish (ñ after n), Turkish and
//! Azerbaijani (ç, ğ, ı, ö, ş, ü, and ə), Polish, Czech and Slovak (with `ch` after `h`), and
//! Lithuanian. A tailored letter is rewritten as its base letter followed by a private-use code
//! point, whose implicit weight is above every letter's, so it sorts after every word that
//! goes on with the base letter and before the next letter; letters the rules make equal at
//! the first level keep their difference at the second. Turkish and Azerbaijani also map case
//! by their dotted and dotless i.

use crate::{Form, normalize};

/// A language whose collation differs from the root one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum Tailoring {
    /// The root collation.
    #[default]
    Root,
    /// Swedish.
    Swedish,
    /// Finnish.
    Finnish,
    /// Danish.
    Danish,
    /// Norwegian (Bokmål and Nynorsk).
    Norwegian,
    /// Spanish.
    Spanish,
    /// Turkish.
    Turkish,
    /// Azerbaijani.
    Azerbaijani,
    /// Polish.
    Polish,
    /// Czech.
    Czech,
    /// Slovak.
    Slovak,
    /// Lithuanian.
    Lithuanian,
}

const MARK: u32 = 0xE000;
const BEFORE: char = '\u{EFFF}';
const SECOND_LEVEL: char = '\u{0301}';

#[derive(Clone, Copy)]
enum Place {
    After(u32),
    BeforeNext,
    SameAsBase,
}

struct Letter {
    lower: char,
    upper: char,
    base: char,
    place: Place,
    second_level: bool,
}

const fn after(lower: char, upper: char, base: char, rank: u32) -> Letter {
    Letter {
        lower,
        upper,
        base,
        place: Place::After(rank),
        second_level: false,
    }
}

const fn before_next(lower: char, upper: char, base: char) -> Letter {
    Letter {
        lower,
        upper,
        base,
        place: Place::BeforeNext,
        second_level: false,
    }
}

const fn like(lower: char, upper: char, base: char, rank: u32) -> Letter {
    Letter {
        lower,
        upper,
        base,
        place: Place::After(rank),
        second_level: true,
    }
}

const fn variant_of(lower: char, upper: char, base: char) -> Letter {
    Letter {
        lower,
        upper,
        base,
        place: Place::SameAsBase,
        second_level: true,
    }
}

const NORDIC_SWEDISH: [Letter; 6] = [
    after('å', 'Å', 'z', 0),
    after('ä', 'Ä', 'z', 1),
    like('æ', 'Æ', 'z', 1),
    after('ö', 'Ö', 'z', 2),
    like('ø', 'Ø', 'z', 2),
    variant_of('ü', 'Ü', 'y'),
];

const NORDIC_DANISH: [Letter; 5] = [
    after('æ', 'Æ', 'z', 0),
    like('ä', 'Ä', 'z', 0),
    after('ø', 'Ø', 'z', 1),
    like('ö', 'Ö', 'z', 1),
    after('å', 'Å', 'z', 2),
];

const SPANISH: [Letter; 1] = [after('ñ', 'Ñ', 'n', 0)];

const TURKISH: [Letter; 6] = [
    after('ç', 'Ç', 'c', 0),
    after('ğ', 'Ğ', 'g', 0),
    after('ö', 'Ö', 'o', 0),
    after('ş', 'Ş', 's', 0),
    after('ü', 'Ü', 'u', 0),
    before_next('ı', 'I', 'h'),
];

const AZERBAIJANI: [Letter; 7] = [
    after('ç', 'Ç', 'c', 0),
    after('ə', 'Ə', 'e', 0),
    after('ğ', 'Ğ', 'g', 0),
    after('ö', 'Ö', 'o', 0),
    after('ş', 'Ş', 's', 0),
    after('ü', 'Ü', 'u', 0),
    before_next('ı', 'I', 'h'),
];

const POLISH: [Letter; 9] = [
    after('ą', 'Ą', 'a', 0),
    after('ć', 'Ć', 'c', 0),
    after('ę', 'Ę', 'e', 0),
    after('ł', 'Ł', 'l', 0),
    after('ń', 'Ń', 'n', 0),
    after('ó', 'Ó', 'o', 0),
    after('ś', 'Ś', 's', 0),
    after('ź', 'Ź', 'z', 0),
    after('ż', 'Ż', 'z', 1),
];

const CZECH: [Letter; 4] = [
    after('č', 'Č', 'c', 0),
    after('ř', 'Ř', 'r', 0),
    after('š', 'Š', 's', 0),
    after('ž', 'Ž', 'z', 0),
];

const SLOVAK: [Letter; 5] = [
    after('ä', 'Ä', 'a', 0),
    after('č', 'Č', 'c', 0),
    after('ô', 'Ô', 'o', 0),
    after('š', 'Š', 's', 0),
    after('ž', 'Ž', 'z', 0),
];

const LITHUANIAN: [Letter; 4] = [
    variant_of('y', 'Y', 'i'),
    after('č', 'Č', 'c', 0),
    after('š', 'Š', 's', 0),
    after('ž', 'Ž', 'z', 0),
];

impl Tailoring {
    /// The tailoring of the language with ISO 639 code `language`, or `None` when it has none
    /// of its own.
    pub fn of_language(language: &str) -> Option<Self> {
        Some(match language {
            "sv" => Self::Swedish,
            "fi" => Self::Finnish,
            "da" => Self::Danish,
            "nb" | "nn" | "no" => Self::Norwegian,
            "es" => Self::Spanish,
            "tr" => Self::Turkish,
            "az" => Self::Azerbaijani,
            "pl" => Self::Polish,
            "cs" => Self::Czech,
            "sk" => Self::Slovak,
            "lt" => Self::Lithuanian,
            _ => return None,
        })
    }

    fn letters(self) -> &'static [Letter] {
        match self {
            Self::Root => &[],
            Self::Swedish | Self::Finnish => &NORDIC_SWEDISH,
            Self::Danish | Self::Norwegian => &NORDIC_DANISH,
            Self::Spanish => &SPANISH,
            Self::Turkish => &TURKISH,
            Self::Azerbaijani => &AZERBAIJANI,
            Self::Polish => &POLISH,
            Self::Czech => &CZECH,
            Self::Slovak => &SLOVAK,
            Self::Lithuanian => &LITHUANIAN,
        }
    }

    fn has_ch(self) -> bool {
        matches!(self, Self::Czech | Self::Slovak)
    }

    /// `text` rewritten so that the root collation orders it as this language does.
    pub fn rewritten(self, text: &str) -> String {
        if self == Self::Root {
            return text.to_owned();
        }
        let composed = normalize(text, Form::Nfc);
        let letters = self.letters();
        let mut out = String::with_capacity(composed.len() + 8);
        let mut characters = composed.chars().peekable();
        while let Some(character) = characters.next() {
            if self.has_ch() && matches!(character, 'c' | 'C') && matches!(characters.peek(), Some('h' | 'H')) {
                characters.next();
                out.push(if character == 'C' { 'H' } else { 'h' });
                out.push(char::from_u32(MARK).unwrap_or(BEFORE));
                continue;
            }
            let Some(letter) = letters.iter().find(|letter| letter.lower == character || letter.upper == character) else {
                out.push(character);
                continue;
            };
            let upper = character == letter.upper;
            let base = if upper { letter.base.to_ascii_uppercase() } else { letter.base };
            out.push(base);
            match letter.place {
                Place::After(rank) => out.push(char::from_u32(MARK + rank).unwrap_or(BEFORE)),
                Place::BeforeNext => out.push(BEFORE),
                Place::SameAsBase => {}
            }
            if letter.second_level {
                out.push(SECOND_LEVEL);
            }
        }
        out
    }

    fn is_dotted_i_language(self) -> bool {
        matches!(self, Self::Turkish | Self::Azerbaijani)
    }

    /// `text` in upper case as this language writes it: Turkish and Azerbaijani `i` becomes
    /// `İ`, and `ı` becomes `I`.
    pub fn upper(self, text: &str) -> String {
        if !self.is_dotted_i_language() {
            return text.to_uppercase();
        }
        text.chars()
            .flat_map(|character| match character {
                'i' => vec!['İ'],
                'ı' => vec!['I'],
                other => other.to_uppercase().collect(),
            })
            .collect()
    }

    /// `text` in lower case as this language writes it: Turkish and Azerbaijani `I` becomes
    /// `ı`, and `İ` becomes `i`.
    pub fn lower(self, text: &str) -> String {
        if !self.is_dotted_i_language() {
            return text.to_lowercase();
        }
        let mapped: String = text
            .chars()
            .map(|character| match character {
                'I' => 'ı',
                'İ' => 'i',
                other => other,
            })
            .collect();
        mapped.to_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::Tailoring;
    use crate::{Strength, sort_key};

    fn sorted(tailoring: Tailoring, words: &[&str]) -> Vec<String> {
        let mut words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        words.sort_by_key(|word| sort_key(&tailoring.rewritten(word), Strength::Tertiary));
        words
    }

    #[test]
    fn languages_put_their_own_letters_where_their_alphabets_do() {
        assert_eq!(sorted(Tailoring::Swedish, &["öl", "zebra", "ål", "äpple", "apa"]), ["apa", "zebra", "ål", "äpple", "öl"]);
        assert_eq!(sorted(Tailoring::Spanish, &["ñu", "nube", "oso"]), ["nube", "ñu", "oso"]);
        assert_eq!(sorted(Tailoring::Turkish, &["ılık", "iğne", "hoş", "çay", "cep", "dağ"]), ["cep", "çay", "dağ", "hoş", "ılık", "iğne"]);
        assert_eq!(sorted(Tailoring::Czech, &["chata", "hrad", "ihned"]), ["hrad", "chata", "ihned"]);
        assert_eq!(sorted(Tailoring::Root, &["öl", "zebra", "apa"]), ["apa", "öl", "zebra"]);
    }

    #[test]
    fn turkish_maps_the_dotted_and_dotless_i() {
        assert_eq!(Tailoring::Turkish.upper("istanbul ılık"), "İSTANBUL ILIK");
        assert_eq!(Tailoring::Turkish.lower("İSTANBUL ILIK"), "istanbul ılık");
        assert_eq!(Tailoring::Root.upper("istanbul"), "ISTANBUL");
    }
}
