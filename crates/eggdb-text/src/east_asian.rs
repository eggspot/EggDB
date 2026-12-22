//! The Chinese, Japanese and Korean collation orders (#360), as CLDR's rules give them:
//! Chinese by pinyin, by strokes, by zhuyin and in the order of the GB 2312 and Big5 character
//! sets, Japanese with its kanji in JIS order and its kana by JIS X 4061, and Korean with a
//! hanja right after the hangul syllable that reads it. `east_asian.bin`, written by
//! `scripts/unicode/generate_east_asian.py` from CLDR 46, lists the ideographs of each order as
//! differences between code points; the table that gives an ideograph its rank is built when a
//! collation is first used. An ideograph no list has comes after the listed ones, in the order
//! of its code point.

use crate::collation::{Element, Table, implicit, table};
use crate::{Form, normalize};
use std::sync::OnceLock;

static LISTS: &[u8] = include_bytes!("east_asian.bin");
const MAGIC: &[u8] = b"EGGCJK46";
const LIST_COUNT: usize = 7;

const BLOCK_STARTS: [u32; 14] = [
    0x2E80, 0x3400, 0x4E00, 0xF900, 0x2_0000, 0x2_A700, 0x2_B740, 0x2_B820, 0x2_CEB0, 0x2_EBF0, 0x2_F800, 0x3_0000,
    0x3_1350, 0xE000,
];
const SYLLABLE_TOKEN: u64 = 15;
const FIRST_HANGUL_SYLLABLE: u32 = 0xAC00;
const HANGUL_SYLLABLES: u32 = 11172;

const PAGE_CODES: usize = 256;
const PAGES: usize = 0x400;

const FIRST_LETTER: u16 = 0x2380;
const FIRST_IMPLICIT: u16 = 0xF000;
const COMMON_SECONDARY: u16 = 0x20;
const HAN_SLOTS: u16 = 12;
const RANKED: u16 = 0x8000;
const FIRST_HANJA_SECONDARY: u16 = 0x200;
const FIRST_ZHUYIN_TONE_SECONDARY: u16 = 0x300;

const PINYIN_COMPOUNDS: [([u32; 2], u32); 3] =
    [([0x91CD, 0x5E86], 0xE001), ([0x6C88, 0x9633], 0xE002), ([0x85CF, 0x6587], 0xE003)];

const ZHUYIN_TONES: [u32; 7] = [0x02C9, 0x02CA, 0x02C7, 0x02CB, 0x02D9, 0x02EA, 0x02EB];

const MACRON_ACUTE_CARON_GRAVE: [u32; 4] = [0x0304, 0x0301, 0x030C, 0x0300];
const CIRCUMFLEX: u32 = 0x0302;
const DIAERESIS: u32 = 0x0308;

const FIRST_KANA: u16 = 0x47E4;
const KANA_N: u16 = 0x4817;
const KANA_VOWELS: &[u8; 51] = b"aiu-eoaiueoaiueoaiueoaiueoaiueoaiueoa-u-oaiueoai-eo";
const SMALL_KANA: u8 = 0x0D;
const LENGTH_MARK_AFTER_KANA: u8 = 0x0C;
const ITERATION_MARK_AFTER_KANA: u8 = 0x0E;
const LARGE_KANA: u8 = 0x0F;
const VOICED_MARK: u32 = 0x3099;
const SEMI_VOICED_MARK: u32 = 0x309A;
const LENGTH_MARK: u32 = 0x30FC;
const HIRAGANA_ITERATION: u32 = 0x309D;
const KATAKANA_ITERATION: u32 = 0x30FD;
const KATAKANA_ITERATION_PRIMARY: u16 = 0x2146;
const ERA_NAMES: [u32; 5] = [0x337E, 0x337D, 0x337C, 0x337B, 0x32FF];
const FIRST_ERA_WEIGHT: u16 = 0xFFF0;

/// An East Asian order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EastAsian {
    Pinyin,
    Stroke,
    Zhuyin,
    Gb2312,
    Big5,
    Japanese,
    Korean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Latin,
    Hangul,
    Kana,
    Bopomofo,
    Han,
}

impl Block {
    fn primaries(self) -> (u16, u16) {
        match self {
            Self::Latin => (FIRST_LETTER, 0x2720),
            Self::Hangul => (0x467F, FIRST_KANA),
            Self::Kana => (FIRST_KANA, 0x4936),
            Self::Bopomofo => (0x4936, 0x496E),
            Self::Han => (0, 0),
        }
    }

    fn width(self) -> u16 {
        match self {
            Self::Han => HAN_SLOTS,
            other => {
                let (start, end) = other.primaries();
                end - start
            }
        }
    }
}

struct Ranks {
    pages: Vec<u16>,
    ranks: Vec<[u16; PAGE_CODES]>,
    syllables: Vec<u16>,
}

impl Ranks {
    fn read(list: &[u8]) -> Self {
        let mut found = Self {
            pages: vec![0; PAGES],
            ranks: Vec::new(),
            syllables: Vec::new(),
        };
        let mut last = BLOCK_STARTS.map(i64::from);
        let (mut value, mut shift) = (0u64, 0u32);
        let (mut rank, mut syllable) = (0u16, None);
        for &byte in list {
            value |= u64::from(byte & 0x7F) << shift;
            shift += 7;
            if byte & 0x80 != 0 {
                if shift > 28 {
                    break;
                }
                continue;
            }
            let (kind, number) = (value & 15, value >> 4);
            (value, shift) = (0, 0);
            if kind == SYLLABLE_TOKEN {
                syllable = u16::try_from(number).ok();
                continue;
            }
            let Some(code) = last.get_mut(kind as usize) else { break };
            let half = (number >> 1) as i64;
            *code += if number & 1 == 0 { half } else { -half - 1 };
            rank += 1;
            let Ok(code) = u32::try_from(*code) else { break };
            found.set(code, rank);
            if let Some(syllable) = syllable {
                found.syllables.push(syllable);
            }
        }
        found
    }

    fn set(&mut self, code: u32, rank: u16) {
        let Some(page) = self.pages.get_mut(code as usize / PAGE_CODES) else { return };
        if *page == 0 {
            self.ranks.push([0; PAGE_CODES]);
            *page = self.ranks.len() as u16;
        }
        self.ranks[usize::from(*page) - 1][code as usize % PAGE_CODES] = rank;
    }

    fn of(&self, code: u32) -> Option<u16> {
        let page = usize::from(*self.pages.get(code as usize / PAGE_CODES)?).checked_sub(1)?;
        Some(self.ranks.get(page)?[code as usize % PAGE_CODES]).filter(|&rank| rank != 0)
    }

    fn syllable_of(&self, rank: u16) -> Option<u32> {
        let index = u32::from(*self.syllables.get(usize::from(rank) - 1)?);
        (index < HANGUL_SYLLABLES).then_some(FIRST_HANGUL_SYLLABLE + index)
    }
}

fn list(index: usize) -> Option<&'static [u8]> {
    if index >= LIST_COUNT {
        return None;
    }
    let rest = LISTS.strip_prefix(MAGIC)?;
    let length = |at: usize| {
        let bytes = rest.get(at * 4..at * 4 + 4)?;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
    };
    let mut start = LIST_COUNT * 4;
    for before in 0..index {
        start += length(before)?;
    }
    rest.get(start..start + length(index)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kana {
    primary: u16,
    hiragana: bool,
    voiced: bool,
}

fn is_kana_letter(code: u32) -> bool {
    matches!(code, 0x3041..=0x3096 | 0x30A1..=0x30FA | 0x31F0..=0x31FF | 0xFF66..=0xFF6F | 0xFF71..=0xFF9D)
}

fn takes_a_voiced_mark(primary: u16) -> bool {
    matches!(primary, 0x47E6 | 0x47EA..=0x47F8 | 0x47FE..=0x4802 | 0x4812 | 0x4813 | 0x4815 | 0x4816)
}

fn is_ka_or_ke(primary: u16) -> bool {
    matches!(primary, 0x47EA | 0x47ED)
}

fn vowel_of(primary: u16) -> Option<u16> {
    let row = usize::from(primary.checked_sub(FIRST_KANA)?);
    Some(match KANA_VOWELS.get(row)? {
        b'a' => FIRST_KANA,
        b'i' => 0x47E5,
        b'u' => 0x47E6,
        b'e' => 0x47E8,
        b'o' => 0x47E9,
        _ => return None,
    })
}

fn same_in_japanese(code: u32) -> u32 {
    match code {
        0xFF01..=0xFF5E => code - 0xFEE0,
        0x3000 | 0xFFE3 => 0x20,
        0xFFE0 => 0xA2,
        0xFFE1 => 0xA3,
        0xFFE2 => 0xAC,
        0xFFE4 => 0xA6,
        0xFFE5 => 0xA5,
        0xFFE6 => 0x20A9,
        0xFFE8 => 0x2502,
        0xFFE9..=0xFFEC => code - 0xFFE9 + 0x2190,
        0xFFED => 0x25A0,
        0xFFEE => 0x25CB,
        0xFF61 => 0x3002,
        0xFF62 => 0x300C,
        0xFF63 => 0x300D,
        0xFF64 => 0x3001,
        other => other,
    }
}

fn element(primary: u16, secondary: u16, tertiary: u8) -> Element {
    Element {
        primary,
        secondary,
        tertiary,
    }
}

struct Writer {
    order: EastAsian,
    table: Table,
    ranks: &'static Ranks,
    out: Vec<Element>,
    kana: Option<Kana>,
}

impl EastAsian {
    fn ranks(self) -> &'static Ranks {
        static RANKS: [OnceLock<Ranks>; LIST_COUNT] = [const { OnceLock::new() }; LIST_COUNT];
        let index = self as usize;
        RANKS[index].get_or_init(|| Ranks::read(list(index).unwrap_or_default()))
    }

    fn first_blocks(self) -> &'static [Block] {
        match self {
            Self::Pinyin => &[Block::Han],
            Self::Stroke | Self::Zhuyin => &[Block::Han, Block::Bopomofo],
            Self::Gb2312 => &[Block::Latin, Block::Han],
            Self::Big5 => &[Block::Latin, Block::Han, Block::Bopomofo],
            Self::Japanese => &[Block::Latin, Block::Kana, Block::Han],
            Self::Korean => &[Block::Hangul, Block::Han],
        }
    }

    fn is_chinese(self) -> bool {
        !matches!(self, Self::Japanese | Self::Korean)
    }

    fn start_of(self, block: Block) -> u16 {
        self.first_blocks()
            .iter()
            .take_while(|&&found| found != block)
            .fold(FIRST_LETTER, |start, found| start + found.width())
    }

    fn reordered(self, primary: u16) -> u16 {
        if !(FIRST_LETTER..FIRST_IMPLICIT).contains(&primary) {
            return primary;
        }
        let mut moved_ahead = 0;
        for &block in self.first_blocks() {
            let (start, end) = block.primaries();
            if (start..end).contains(&primary) {
                return self.start_of(block) + (primary - start);
            }
            if start >= primary {
                moved_ahead += block.width();
            } else if block == Block::Han {
                moved_ahead += HAN_SLOTS;
            }
        }
        primary + moved_ahead
    }

    /// The collation elements of `text` in this order.
    pub(crate) fn elements(self, text: &str) -> Option<Vec<Element>> {
        let codes: Vec<u32> = normalize(text, Form::Nfd).chars().map(u32::from).collect();
        let mut writer = Writer {
            order: self,
            table: table()?,
            ranks: self.ranks(),
            out: Vec::with_capacity(codes.len() * 2),
            kana: None,
        };
        let mut at = 0;
        while at < codes.len() {
            at += writer.write(&codes[at..]);
        }
        Some(writer.out)
    }
}

impl Writer {
    fn write(&mut self, codes: &[u32]) -> usize {
        let special = match self.order {
            EastAsian::Japanese => self.write_japanese(codes),
            EastAsian::Korean => None,
            _ => self.write_chinese(codes),
        };
        if let Some(length) = special {
            return length;
        }
        let code = if self.order == EastAsian::Japanese { same_in_japanese(codes[0]) } else { codes[0] };
        if self.write_ranked(code, COMMON_SECONDARY, 0x02) {
            return 1;
        }
        let mut found = Vec::new();
        let length = match self.table.longest_contraction(codes) {
            Some((length, entry)) => {
                self.table.elements_of(entry, &mut found);
                length
            }
            None => {
                match self.table.single(code) {
                    Some(entry) => self.table.elements_of(entry, &mut found),
                    None => implicit(&self.table, code, &mut found),
                }
                1
            }
        };
        self.write_root(&found);
        length
    }

    fn write_ranked(&mut self, code: u32, secondary: u16, tertiary: u8) -> bool {
        let Some(rank) = self.ranks.of(code) else { return false };
        if let Some(syllable) = self.ranks.syllable_of(rank) {
            self.write_hanja(syllable, rank, tertiary);
        } else {
            self.out.push(element(self.order.start_of(Block::Han), secondary, tertiary));
            self.out.push(element(RANKED | rank, 0, 0));
        }
        true
    }

    fn write_hanja(&mut self, syllable: u32, rank: u16, tertiary: u8) {
        let start = self.out.len();
        let mut jamo = Vec::new();
        for letter in char::from_u32(syllable).map(String::from).map(|text| normalize(&text, Form::Nfd)).unwrap_or_default().chars() {
            if let Some(entry) = self.table.single(u32::from(letter)) {
                self.table.elements_of(entry, &mut jamo);
            }
        }
        self.write_root(&jamo);
        for element in &mut self.out[start..] {
            element.tertiary = tertiary;
        }
        if let Some(last) = self.out[start..].last_mut() {
            last.secondary = FIRST_HANJA_SECONDARY + rank;
        }
    }

    fn write_root(&mut self, found: &[Element]) {
        let mut at = 0;
        while let Some(first) = found.get(at) {
            at += 1;
            let implicit_han = match first.primary {
                0xFB40..=0xFB41 => Some((0, first.primary - 0xFB40)),
                0xFB80..=0xFB86 => Some((2, first.primary - 0xFB80)),
                _ => None,
            };
            let second = found.get(at).filter(|second| second.secondary == 0 && second.primary >= RANKED);
            if let (Some((slot, plane)), Some(second)) = (implicit_han, second) {
                at += 1;
                let code = (u32::from(plane) << 15) | u32::from(second.primary & 0x7FFF);
                if !self.write_ranked(code, first.secondary, first.tertiary) {
                    let lead = self.order.start_of(Block::Han) + 1 + slot + plane;
                    self.out.push(element(lead, first.secondary, first.tertiary));
                    self.out.push(*second);
                }
                continue;
            }
            let is_second_half = first.secondary == 0 && first.tertiary == 0;
            let primary = if is_second_half { first.primary } else { self.order.reordered(first.primary) };
            let tertiary = match first.tertiary {
                0x04 | 0x12 if self.order == EastAsian::Japanese && found.len() == 1 && is_hangul(first.primary) => 0x02,
                other => other,
            };
            self.out.push(element(primary, first.secondary, tertiary));
        }
    }

    fn write_chinese(&mut self, codes: &[u32]) -> Option<usize> {
        let first = codes[0];
        if self.order == EastAsian::Pinyin
            && let Some((_, place)) = PINYIN_COMPOUNDS.iter().find(|(compound, _)| codes.starts_with(compound))
        {
            return self.write_ranked(*place, COMMON_SECONDARY, 0x02).then_some(1);
        }
        if self.order == EastAsian::Zhuyin
            && let Some(tone) = ZHUYIN_TONES.iter().position(|&tone| tone == first)
        {
            self.out.push(element(0, FIRST_ZHUYIN_TONE_SECONDARY + tone as u16, 0x02));
            return Some(1);
        }
        let (secondary, length) = pinyin_tone(codes)?;
        let mut letter = Vec::new();
        self.table.elements_of(self.table.single(first)?, &mut letter);
        for element in &mut letter {
            element.secondary = secondary;
        }
        self.write_root(&letter);
        Some(length)
    }

    fn write_japanese(&mut self, codes: &[u32]) -> Option<usize> {
        let code = codes[0];
        if matches!(code, VOICED_MARK | SEMI_VOICED_MARK) {
            if let Some(kana) = &mut self.kana {
                kana.voiced = code == VOICED_MARK;
            }
            return None;
        }
        let kana = self.kana.take();
        if let Some(era) = ERA_NAMES.iter().position(|&name| name == code) {
            self.out.push(element(KATAKANA_ITERATION_PRIMARY, COMMON_SECONDARY, 0x02));
            self.out.push(element(FIRST_ERA_WEIGHT + era as u16, 0, 0));
            return Some(1);
        }
        match code {
            LENGTH_MARK => {
                let vowel = vowel_of(kana?.primary)?;
                self.push_kana(vowel, LENGTH_MARK_AFTER_KANA);
                Some(1)
            }
            HIRAGANA_ITERATION | KATAKANA_ITERATION => {
                let voiced = codes.get(1) == Some(&VOICED_MARK);
                match kana {
                    Some(kana)
                        if kana.hiragana == (code == HIRAGANA_ITERATION)
                            && (!voiced || takes_a_voiced_mark(kana.primary)) =>
                    {
                        self.push_kana(kana.primary, ITERATION_MARK_AFTER_KANA);
                        if kana.voiced && !voiced && is_ka_or_ke(kana.primary) {
                            self.push_root_of(VOICED_MARK);
                        }
                    }
                    _ => self.push_root_of(HIRAGANA_ITERATION),
                }
                Some(1)
            }
            0x309F | 0x30FF => {
                self.push_root_of(code);
                if let Some(last) = self.out.last_mut() {
                    last.secondary = COMMON_SECONDARY + 1;
                }
                Some(1)
            }
            _ if is_kana_letter(code) => {
                let mut found = Vec::new();
                self.table.elements_of(self.table.single(code)?, &mut found);
                let &[letter] = found.as_slice() else { return None };
                let small = matches!(letter.tertiary, 0x0D | 0x0F | 0x10);
                self.push_kana(letter.primary, if small { SMALL_KANA } else { LARGE_KANA });
                self.kana = (FIRST_KANA..=KANA_N).contains(&letter.primary).then_some(Kana {
                    primary: letter.primary,
                    hiragana: code <= 0x3096,
                    voiced: false,
                });
                Some(1)
            }
            _ => None,
        }
    }

    fn push_kana(&mut self, primary: u16, tertiary: u8) {
        self.out.push(element(self.order.reordered(primary), COMMON_SECONDARY, tertiary));
    }

    fn push_root_of(&mut self, code: u32) {
        let mut found = Vec::new();
        if let Some(entry) = self.table.single(code) {
            self.table.elements_of(entry, &mut found);
        }
        self.write_root(&found);
    }
}

fn is_hangul(primary: u16) -> bool {
    let (start, end) = Block::Hangul.primaries();
    (start..end).contains(&primary)
}

fn pinyin_tone(codes: &[u32]) -> Option<(u16, usize)> {
    let letter = char::from_u32(*codes.first()?)?.to_ascii_lowercase();
    if !matches!(letter, 'a' | 'e' | 'i' | 'm' | 'n' | 'o' | 'u') {
        return None;
    }
    let tone_at = |at: usize| {
        let mark = codes.get(at)?;
        MACRON_ACUTE_CARON_GRAVE.iter().position(|tone| tone == mark).map(|tone| tone as u16)
    };
    let after_letter = COMMON_SECONDARY + 1;
    match (letter, codes.get(1)?) {
        ('e', &CIRCUMFLEX) => Some((after_letter + tone_at(2)?, 3)),
        ('u', &DIAERESIS) => Some(tone_at(2).map_or((after_letter + 4, 2), |tone| (after_letter + tone, 3))),
        _ => Some((COMMON_SECONDARY - 4 + tone_at(1)?, 2)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Strength, Tailoring};

    fn sorted(tailoring: Tailoring, words: &[&str]) -> Vec<String> {
        let mut words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        words.sort_by_key(|word| (tailoring.sort_key(word, Strength::Tertiary), word.clone()));
        words
    }

    #[test]
    fn every_list_is_read_whole() {
        let counts = [21172, 24040, 22124, 6768, 13060, 6355, 7476];
        for (index, count) in counts.into_iter().enumerate() {
            let ranks = Ranks::read(list(index).expect("the list is there"));
            let listed: usize = ranks.ranks.iter().map(|page| page.iter().filter(|&&rank| rank != 0).count()).sum();
            assert_eq!(listed, count, "list {index}");
        }
        let korean = EastAsian::Korean.ranks();
        let house = korean.of(0x5BB6).and_then(|rank| korean.syllable_of(rank));
        assert_eq!(house.and_then(char::from_u32), Some('가'));
        assert!(list(LIST_COUNT).is_none());
    }

    #[test]
    fn a_list_that_is_cut_or_damaged_is_read_without_a_panic() {
        let whole = list(6).expect("the Korean list");
        for length in 0..64 {
            let _ = Ranks::read(&whole[..length]);
        }
        let _ = Ranks::read(&[0xFF; 32]);
        let _ = Ranks::read(&[0x0E, 0x1E, 0x13]);
    }

    #[test]
    fn blocks_move_ahead_and_keep_every_primary_apart() {
        for order in [
            EastAsian::Pinyin,
            EastAsian::Stroke,
            EastAsian::Zhuyin,
            EastAsian::Gb2312,
            EastAsian::Big5,
            EastAsian::Japanese,
            EastAsian::Korean,
        ] {
            let mut seen: Vec<u16> = (FIRST_LETTER..0xEFFF).map(|primary| order.reordered(primary)).collect();
            let han = order.start_of(Block::Han);
            seen.extend(han..han + HAN_SLOTS);
            seen.sort_unstable();
            assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");
            assert_eq!(seen.first(), Some(&FIRST_LETTER));
            assert!(seen.last().is_some_and(|&last| last < 0xFB00));
        }
    }

    #[test]
    fn chinese_sorts_by_pinyin_strokes_and_zhuyin() {
        let words = ["中国", "abc", "北京", "重庆", "安徽", "一"];
        assert_eq!(sorted(Tailoring::ChinesePinyin, &words), ["安徽", "北京", "重庆", "一", "中国", "abc"]);
        assert_eq!(sorted(Tailoring::ChineseStroke, &["中", "大", "ㄅ", "人", "a", "一"]), ["一", "人", "大", "中", "ㄅ", "a"]);
        assert_eq!(sorted(Tailoring::ChineseZhuyin, &["一", "安", "a", "中", "八"]), ["八", "中", "安", "一", "a"]);
        assert_eq!(sorted(Tailoring::ChineseGb2312, &["阿", "啊", "b"]), ["b", "啊", "阿"]);
        assert_eq!(sorted(Tailoring::ChineseBig5, &["丁", "一", "b", "乙"]), ["b", "一", "乙", "丁"]);
        assert_eq!(
            sorted(Tailoring::ChinesePinyin, &["ma", "mà", "mǎ", "má", "mā", "mb"]),
            ["mā", "má", "mǎ", "mà", "ma", "mb"]
        );
        assert_eq!(sorted(Tailoring::ChinesePinyin, &["lü", "lǜ", "lu", "lǖ", "lù"]), ["lù", "lu", "lǖ", "lǜ", "lü"]);
        assert_eq!(sorted(Tailoring::ChinesePinyin, &["\u{323AF}", "\u{3400}", "座"]), ["座", "\u{3400}", "\u{323AF}"]);
    }

    #[test]
    fn japanese_sorts_kana_as_jis_x_4061_and_kanji_in_jis_order() {
        assert_eq!(
            sorted(Tailoring::Japanese, &["漢字", "カタカナ", "ひらがな", "α", "abc", "亜鉛"]),
            ["abc", "カタカナ", "ひらがな", "亜鉛", "漢字", "α"]
        );
        assert_eq!(sorted(Tailoring::Japanese, &["はあと", "はいと", "ハート"]), ["ハート", "はあと", "はいと"]);
        assert_eq!(sorted(Tailoring::Japanese, &["ここ", "こゝ", "こご", "こゞ"]), ["こゝ", "ここ", "こゞ", "こご"]);
        assert_eq!(sorted(Tailoring::Japanese, &["つ", "っ", "ツ"]), ["っ", "つ", "ツ"]);
        assert_eq!(
            Tailoring::Japanese.sort_key("ｶﾅ Ａ", Strength::Tertiary),
            Tailoring::Japanese.sort_key("カナ A", Strength::Tertiary)
        );
        assert_eq!(sorted(Tailoring::Japanese, &["a", "㋿", "㍻", "㍾"]), ["㍾", "㍻", "㋿", "a"]);
    }

    #[test]
    fn korean_puts_a_hanja_after_the_syllable_that_reads_it() {
        assert_eq!(
            sorted(Tailoring::Korean, &["abc", "나라", "家", "각", "가", "韓國", "한국", "丂"]),
            ["가", "家", "각", "나라", "한국", "韓國", "丂", "abc"]
        );
        assert_eq!(
            Tailoring::Korean.sort_key("家", Strength::Primary),
            Tailoring::Korean.sort_key("가", Strength::Primary)
        );
    }
}
