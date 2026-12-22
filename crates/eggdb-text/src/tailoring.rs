//! Language tailorings of the root collation (#360), from CLDR's collation rules for the
//! languages whose alphabets put letters of their own after a base letter: Swedish and Finnish
//! (å, ä, ö after z), Danish and Norwegian (æ, ø, å after z), Spanish (ñ after n), Turkish and
//! Azerbaijani (ç, ğ, ı, ö, ş, ü, and ə), Polish, Czech and Slovak (with `ch` after `h`), and
//! Lithuanian, Hungarian and Croatian (with their letters of two and three characters),
//! Romanian, Icelandic, Estonian, Latvian, and German as phone books order it (ä as ae). A
//! tailored letter is rewritten as its base letter followed by a private-use code
//! point, whose implicit weight is above every letter's, so it sorts after every word that
//! goes on with the base letter and before the next letter; letters the rules make equal at
//! the first level keep their difference at the second. Turkish and Azerbaijani also map case
//! by their dotted and dotless i. Chinese, Japanese and Korean have orders of their own, in the
//! `east_asian` module.

use crate::collation::key_of;
use crate::east_asian::EastAsian;
use crate::{Form, Strength, normalize, sort_key};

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
    /// German in the order of phone books.
    GermanPhonebook,
    /// Hungarian.
    Hungarian,
    /// Croatian and Bosnian.
    Croatian,
    /// Romanian.
    Romanian,
    /// Icelandic.
    Icelandic,
    /// Estonian.
    Estonian,
    /// Latvian.
    Latvian,
    /// Chinese by pinyin.
    ChinesePinyin,
    /// Chinese by the number of strokes.
    ChineseStroke,
    /// Chinese by zhuyin (bopomofo).
    ChineseZhuyin,
    /// Chinese in the order of the GB 2312 character set.
    ChineseGb2312,
    /// Chinese in the order of the Big5 character set.
    ChineseBig5,
    /// Japanese.
    Japanese,
    /// Korean.
    Korean,
}

const MARK: u32 = 0xE000;
const BEFORE: char = '\u{EFFF}';
const SECOND_LEVEL: char = '\u{0301}';

#[derive(Clone, Copy)]
enum Place {
    After(u32),
    BeforeNext,
    SameAsBase,
    BaseAndE,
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

const fn with_e(lower: char, upper: char, base: char) -> Letter {
    Letter {
        lower,
        upper,
        base,
        place: Place::BaseAndE,
        second_level: true,
    }
}

struct Compound {
    letters: &'static str,
    rank: u32,
}

const fn compound(letters: &'static str, rank: u32) -> Compound {
    Compound { letters, rank }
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

const GERMAN_PHONEBOOK: [Letter; 3] = [with_e('ä', 'Ä', 'a'), with_e('ö', 'Ö', 'o'), with_e('ü', 'Ü', 'u')];

const HUNGARIAN: [Letter; 4] = [
    after('ö', 'Ö', 'o', 0),
    like('ő', 'Ő', 'o', 0),
    after('ü', 'Ü', 'u', 0),
    like('ű', 'Ű', 'u', 0),
];

const HUNGARIAN_COMPOUNDS: [Compound; 9] = [
    compound("dzs", 1),
    compound("cs", 0),
    compound("dz", 0),
    compound("gy", 0),
    compound("ly", 0),
    compound("ny", 0),
    compound("sz", 0),
    compound("ty", 0),
    compound("zs", 0),
];

const CROATIAN: [Letter; 11] = [
    after('č', 'Č', 'c', 0),
    after('ć', 'Ć', 'c', 1),
    after('ǆ', 'Ǆ', 'd', 0),
    after('ǆ', 'ǅ', 'd', 0),
    after('đ', 'Đ', 'd', 1),
    after('ǉ', 'Ǉ', 'l', 0),
    after('ǉ', 'ǈ', 'l', 0),
    after('ǌ', 'Ǌ', 'n', 0),
    after('ǌ', 'ǋ', 'n', 0),
    after('š', 'Š', 's', 0),
    after('ž', 'Ž', 'z', 0),
];

const CROATIAN_COMPOUNDS: [Compound; 3] = [compound("dž", 0), compound("lj", 0), compound("nj", 0)];

const ROMANIAN: [Letter; 8] = [
    after('ă', 'Ă', 'a', 0),
    after('â', 'Â', 'a', 1),
    after('î', 'Î', 'i', 0),
    after('ș', 'Ș', 's', 0),
    after('ş', 'Ş', 's', 0),
    after('ț', 'Ț', 't', 0),
    after('ţ', 'Ţ', 't', 0),
    after('ż', 'Ż', 'z', 0),
];

const ICELANDIC: [Letter; 14] = [
    after('á', 'Á', 'a', 0),
    variant_of('đ', 'Đ', 'd'),
    after('ð', 'Ð', 'd', 0),
    after('é', 'É', 'e', 0),
    after('í', 'Í', 'i', 0),
    after('ó', 'Ó', 'o', 0),
    after('ú', 'Ú', 'u', 0),
    after('ý', 'Ý', 'y', 0),
    after('þ', 'Þ', 'z', 0),
    after('æ', 'Æ', 'z', 1),
    like('ä', 'Ä', 'z', 1),
    after('ö', 'Ö', 'z', 2),
    like('ø', 'Ø', 'z', 2),
    after('å', 'Å', 'z', 3),
];

const ESTONIAN: [Letter; 7] = [
    after('š', 'Š', 's', 0),
    after('z', 'Z', 's', 1),
    after('ž', 'Ž', 's', 2),
    after('õ', 'Õ', 'w', 0),
    after('ä', 'Ä', 'w', 1),
    after('ö', 'Ö', 'w', 2),
    after('ü', 'Ü', 'w', 3),
];

const LATVIAN: [Letter; 9] = [
    after('č', 'Č', 'c', 0),
    after('ģ', 'Ģ', 'g', 0),
    variant_of('y', 'Y', 'i'),
    after('ķ', 'Ķ', 'k', 0),
    after('ļ', 'Ļ', 'l', 0),
    after('ņ', 'Ņ', 'n', 0),
    after('ŗ', 'Ŗ', 'r', 0),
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
            "hu" => Self::Hungarian,
            "hr" | "bs" => Self::Croatian,
            "ro" => Self::Romanian,
            "is" => Self::Icelandic,
            "et" => Self::Estonian,
            "lv" => Self::Latvian,
            "zh" => Self::ChinesePinyin,
            "yue" => Self::ChineseStroke,
            "ja" => Self::Japanese,
            "ko" => Self::Korean,
            _ => return None,
        })
    }

    /// This language's order that CLDR calls `order` (`pinyin`, `stroke`, `phonebk`, ...), or
    /// `None` when the language has no such order.
    pub fn with_order(self, order: &str) -> Option<Self> {
        let is_chinese = matches!(self, Self::ChinesePinyin | Self::ChineseStroke);
        Some(match order {
            "standard" => self,
            "pinyin" if is_chinese => Self::ChinesePinyin,
            "stroke" if is_chinese => Self::ChineseStroke,
            "zhuyin" if is_chinese => Self::ChineseZhuyin,
            "gb2312" | "gb2312han" if is_chinese => Self::ChineseGb2312,
            "big5han" if is_chinese => Self::ChineseBig5,
            _ => return None,
        })
    }

    fn east_asian(self) -> Option<EastAsian> {
        Some(match self {
            Self::ChinesePinyin => EastAsian::Pinyin,
            Self::ChineseStroke => EastAsian::Stroke,
            Self::ChineseZhuyin => EastAsian::Zhuyin,
            Self::ChineseGb2312 => EastAsian::Gb2312,
            Self::ChineseBig5 => EastAsian::Big5,
            Self::Japanese => EastAsian::Japanese,
            Self::Korean => EastAsian::Korean,
            _ => return None,
        })
    }

    /// The sort key of `text` in this language's order at `strength`: comparing keys bytewise
    /// orders texts as the language does.
    pub fn sort_key(self, text: &str, strength: Strength) -> Vec<u8> {
        match self.east_asian().and_then(|order| order.elements(text)) {
            Some(found) => key_of(&found, strength),
            None => sort_key(&self.rewritten(text), strength),
        }
    }

    fn letters(self) -> &'static [Letter] {
        match self {
            Self::Root
            | Self::ChinesePinyin
            | Self::ChineseStroke
            | Self::ChineseZhuyin
            | Self::ChineseGb2312
            | Self::ChineseBig5
            | Self::Japanese
            | Self::Korean => &[],
            Self::Swedish | Self::Finnish => &NORDIC_SWEDISH,
            Self::Danish | Self::Norwegian => &NORDIC_DANISH,
            Self::Spanish => &SPANISH,
            Self::Turkish => &TURKISH,
            Self::Azerbaijani => &AZERBAIJANI,
            Self::Polish => &POLISH,
            Self::Czech => &CZECH,
            Self::Slovak => &SLOVAK,
            Self::Lithuanian => &LITHUANIAN,
            Self::GermanPhonebook => &GERMAN_PHONEBOOK,
            Self::Hungarian => &HUNGARIAN,
            Self::Croatian => &CROATIAN,
            Self::Romanian => &ROMANIAN,
            Self::Icelandic => &ICELANDIC,
            Self::Estonian => &ESTONIAN,
            Self::Latvian => &LATVIAN,
        }
    }

    fn compounds(self) -> &'static [Compound] {
        match self {
            Self::Hungarian => &HUNGARIAN_COMPOUNDS,
            Self::Croatian => &CROATIAN_COMPOUNDS,
            _ => &[],
        }
    }

    /// The compound letter `rest` starts with, how many characters write it and how often it
    /// is meant: Hungarian writes a doubled one with its first character doubled (`ssz`).
    fn compound_at(self, rest: &[char]) -> Option<(&'static Compound, usize, usize)> {
        let starts = |text: &[char], letters: &str| {
            letters
                .chars()
                .enumerate()
                .all(|(at, wanted)| text.get(at).is_some_and(|found| found.to_lowercase().eq([wanted])))
        };
        let compounds = self.compounds();
        if self == Self::Hungarian
            && let [first, second, ..] = rest
            && first.to_lowercase().eq(second.to_lowercase())
            && let Some(found) = compounds.iter().find(|compound| starts(&rest[1..], compound.letters))
        {
            return Some((found, found.letters.chars().count() + 1, 2));
        }
        let found = compounds.iter().find(|compound| starts(rest, compound.letters))?;
        Some((found, found.letters.chars().count(), 1))
    }

    fn has_ch(self) -> bool {
        matches!(self, Self::Czech | Self::Slovak)
    }

    fn rewritten(self, text: &str) -> String {
        if self.letters().is_empty() {
            return text.to_owned();
        }
        let composed = normalize(text, Form::Nfc);
        let letters = self.letters();
        let mut out = String::with_capacity(composed.len() + 8);
        let characters: Vec<char> = composed.chars().collect();
        let mut at = 0;
        while let Some(&character) = characters.get(at) {
            if let Some((found, length, times)) = self.compound_at(&characters[at..]) {
                let base = found.letters.chars().next().unwrap_or(character);
                for _ in 0..times {
                    out.push(if character.is_uppercase() { base.to_ascii_uppercase() } else { base });
                    out.push(char::from_u32(MARK + found.rank).unwrap_or(BEFORE));
                }
                at += length;
                continue;
            }
            at += 1;
            if self.has_ch() && matches!(character, 'c' | 'C') && matches!(characters.get(at), Some('h' | 'H')) {
                at += 1;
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
                Place::BaseAndE => out.push('e'),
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
    use crate::Strength;

    fn sorted(tailoring: Tailoring, words: &[&str]) -> Vec<String> {
        let mut words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        words.sort_by_key(|word| tailoring.sort_key(word, Strength::Tertiary));
        words
    }

    #[test]
    fn languages_put_their_own_letters_where_their_alphabets_do() {
        assert_eq!(sorted(Tailoring::Swedish, &["öl", "zebra", "ål", "äpple", "apa"]), ["apa", "zebra", "ål", "äpple", "öl"]);
        assert_eq!(sorted(Tailoring::Spanish, &["ñu", "nube", "oso"]), ["nube", "ñu", "oso"]);
        assert_eq!(sorted(Tailoring::Turkish, &["ılık", "iğne", "hoş", "çay", "cep", "dağ"]), ["cep", "çay", "dağ", "hoş", "ılık", "iğne"]);
        assert_eq!(sorted(Tailoring::Czech, &["chata", "hrad", "ihned"]), ["hrad", "chata", "ihned"]);
        assert_eq!(sorted(Tailoring::GermanPhonebook, &["Ofen", "Öl", "Oder"]), ["Oder", "Öl", "Ofen"]);
        assert_eq!(sorted(Tailoring::Hungarian, &["cukor", "csak", "dzsem", "dzeta", "dél", "ösz", "ozon"]), ["cukor", "csak", "dél", "dzeta", "dzsem", "ozon", "ösz"]);
        assert_eq!(sorted(Tailoring::Hungarian, &["kasza", "kassza", "kast"]), ["kast", "kasza", "kassza"]);
        assert_eq!(sorted(Tailoring::Croatian, &["ljeto", "luk", "ćup", "čas", "cvijet", "džep", "dva", "đak"]), ["cvijet", "čas", "ćup", "dva", "džep", "đak", "luk", "ljeto"]);
        assert_eq!(sorted(Tailoring::Romanian, &["âne", "ăla", "azi", "țara", "tu"]), ["azi", "ăla", "âne", "tu", "țara"]);
        assert_eq!(sorted(Tailoring::Icelandic, &["öl", "æfa", "þak", "zeta", "ást", "asni"]), ["asni", "ást", "zeta", "þak", "æfa", "öl"]);
        assert_eq!(sorted(Tailoring::Estonian, &["tema", "zoo", "šokk", "sai", "ära", "õlu"]), ["sai", "šokk", "zoo", "tema", "õlu", "ära"]);
        assert_eq!(sorted(Tailoring::Latvian, &["ķēve", "lācis", "kuģis", "čaula", "cita"]), ["cita", "čaula", "kuģis", "ķēve", "lācis"]);
        assert_eq!(sorted(Tailoring::Root, &["öl", "zebra", "apa"]), ["apa", "öl", "zebra"]);
    }

    #[test]
    fn turkish_maps_the_dotted_and_dotless_i() {
        assert_eq!(Tailoring::Turkish.upper("istanbul ılık"), "İSTANBUL ILIK");
        assert_eq!(Tailoring::Turkish.lower("İSTANBUL ILIK"), "istanbul ılık");
        assert_eq!(Tailoring::Root.upper("istanbul"), "ISTANBUL");
    }
}
