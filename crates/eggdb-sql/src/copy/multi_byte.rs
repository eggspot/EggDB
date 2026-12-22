//! The East Asian encodings (#160): EUC-JP, EUC-CN, EUC-KR, EUC-TW, EUC-JIS-2004, Shift JIS,
//! Shift JIS 2004, Big5, GBK, UHC, GB 18030 and Johab, decoded and encoded by `multi_byte.bin`.
//! `scripts/legacy-encodings/generate.py` writes that file from the Unicode Consortium's mapping
//! tables as Python's codecs carry them, and EUC-TW from ICU's `euc-tw-2014.ucm`.
//!
//! The file is a count of sections, then the offset and length of each, then the sections. A
//! table section holds a row count, an entry per row (first cell, cells, whether a bit map
//! follows, offset) and the cells as 16-bit code points; the bit map marks those of plane 2.
//! The other sections are sorted pairs or ranges of 32-bit words. Hangul syllables in Johab and
//! the code points above the basic plane in GB 18030 are computed. The way back from Unicode is
//! a sorted list each encoding builds the first time something is encoded in it.

use std::sync::OnceLock;

static TABLES: &[u8] = include_bytes!("multi_byte.bin");

const WINDOWS_JAPANESE: usize = 0;
const JAPANESE_SUPPLEMENT: usize = 1;
const JAPANESE_FIRST_PLANE: usize = 2;
const JAPANESE_SECOND_PLANE: usize = 3;
const CHINESE: usize = 4;
const KOREAN: usize = 5;
const TAIWANESE: usize = 6;
const TAIWANESE_PLANES: usize = 7;
const GBK_CHANGES: usize = 23;
const GB2312_CHANGES: usize = 24;
const EUC_KR_CHANGES: usize = 25;
const JOHAB_LETTERS: usize = 26;
const COMPOSED_PAIRS: usize = 27;
const GB18030_RANGES: usize = 28;
const PREFERRED_CODES: usize = 29;

const EUC_FIRST: u8 = 0xA1;
const SINGLE_SHIFT_TWO: u8 = 0x8E;
const SINGLE_SHIFT_THREE: u8 = 0x8F;
const HALF_WIDTH_KATAKANA: u32 = 0xFF61;
const PAIR_PLACEHOLDERS: u32 = 0xE000;
const PAIR_KEY: u32 = 0x8000_0000;
const JAPANESE_ROWS: usize = 94;
const SECOND_PLANE_ROWS: [usize; 10] = [1, 8, 3, 4, 5, 12, 13, 14, 15, 78];
const SECOND_PLANE_LATER_ROWS: usize = 69;
const GB18030_BASIC_CODES: u32 = 39_420;
const GB18030_SUPPLEMENTARY: u32 = 189_000;
const HANGUL_SYLLABLES: u32 = 0xAC00;
const HANGUL_FILLER: u32 = 0x3164;
const KOREAN_LETTER_ROW: usize = 3;
const KOREAN_FILLER_CELL: usize = 51;

const SHIFT_JIS_FALLBACKS: [(u32, u32); 8] = [
    (0x00A2, 0x8191),
    (0x00A3, 0x8192),
    (0x00A5, 0x5C),
    (0x00AC, 0x81CA),
    (0x203E, 0x7E),
    (0x2016, 0x8161),
    (0x2212, 0x817C),
    (0x301C, 0x8160),
];

const EUC_JP_FALLBACKS: [(u32, u32); 7] = [
    (0x00A2, 0xA1F1),
    (0x00A3, 0xA1F2),
    (0x00A6, 0x008F_A2C3),
    (0x00AC, 0xA2CC),
    (0x2016, 0xA1C2),
    (0x2212, 0xA1DD),
    (0x301C, 0xA1C1),
];

/// An encoding whose characters take one to four bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MultiByteEncoding {
    EucJp,
    EucCn,
    EucKr,
    EucTw,
    EucJis2004,
    ShiftJis,
    ShiftJis2004,
    Big5,
    Gbk,
    Uhc,
    Gb18030,
    Johab,
}

const ENCODINGS: usize = 12;

static CODES: [OnceLock<Vec<(u32, u32)>>; ENCODINGS] = [const { OnceLock::new() }; ENCODINGS];

/// What the start of some bytes is in an encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decoded {
    /// A character, or a letter and the mark that belongs to it, and how many bytes write it.
    Character {
        first: char,
        second: Option<char>,
        width: usize,
    },
    /// The first bytes of a character whose other bytes are missing.
    Incomplete,
    /// This many bytes that no character of the encoding starts with.
    Invalid(usize),
    /// This many bytes that are well formed but stand for no character.
    Unmapped(usize),
}

fn half_word(bytes: &[u8], at: usize) -> Option<u16> {
    bytes.get(at..at + 2).map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .map(|four| u32::from_le_bytes([four[0], four[1], four[2], four[3]]))
}

fn section(index: usize) -> &'static [u8] {
    let at = 4 + index * 8;
    let (Some(start), Some(length)) = (word(TABLES, at), word(TABLES, at + 4)) else {
        return &[];
    };
    let start = start as usize;
    TABLES.get(start..start + length as usize).unwrap_or(&[])
}

fn cell_of(table: &[u8], row: usize, column: usize) -> Option<u32> {
    let rows = word(table, 0)? as usize;
    if row >= rows {
        return None;
    }
    let entry = 4 + row * 8;
    let first = usize::from(*table.get(entry)?);
    let count = usize::from(*table.get(entry + 1)?);
    let has_plane_two = half_word(table, entry + 2)? != 0;
    let start = 4 + rows * 8 + word(table, entry + 4)? as usize;
    let at = column.checked_sub(first).filter(|at| *at < count)?;
    let low = u32::from(half_word(table, start + at * 2)?);
    let is_plane_two = has_plane_two && (table.get(start + count * 2 + at / 8)? >> (at % 8)) & 1 == 1;
    Some(if is_plane_two { 0x2_0000 | low } else { low })
}

fn cell(table: usize, row: usize, column: usize) -> u32 {
    cell_of(section(table), row, column).unwrap_or(0)
}

fn pairs(index: usize) -> impl Iterator<Item = (u32, u32)> {
    section(index)
        .chunks_exact(8)
        .filter_map(|pair| Some((word(pair, 0)?, word(pair, 4)?)))
}

fn paired(index: usize, key: u32) -> Option<u32> {
    let bytes = section(index);
    let (mut low, mut high) = (0, bytes.len() / 8);
    while low < high {
        let middle = (low + high) / 2;
        let found = word(bytes, middle * 8)?;
        if found == key {
            return word(bytes, middle * 8 + 4);
        }
        if found < key {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    None
}

fn number(code: &[u8]) -> u32 {
    code.iter().fold(0, |number, byte| (number << 8) | u32::from(*byte))
}

fn below(byte: u8, first: u8) -> usize {
    usize::from(byte.saturating_sub(first))
}

fn shift_jis_place(lead: u8, trail: u8) -> (usize, usize) {
    let half = below(lead, if lead < 0xA0 { 0x81 } else { 0xC1 });
    match trail {
        0x9F..=0xFF => (half * 2 + 1, below(trail, 0x9F)),
        0x80..=0x9E => (half * 2, below(trail, 0x41)),
        _ => (half * 2, below(trail, 0x40)),
    }
}

fn gb18030_number(code: [u8; 4]) -> u32 {
    let [first, second, third, fourth] = code.map(u32::from);
    (((first - 0x81) * 10 + second - 0x30) * 126 + third - 0x81) * 10 + fourth - 0x30
}

fn gb18030_code(number: u32) -> u32 {
    let fourth = number % 10 + 0x30;
    let third = number / 10 % 126 + 0x81;
    let second = number / 1260 % 10 + 0x30;
    let first = number / 12_600 + 0x81;
    (first << 24) | (second << 16) | (third << 8) | fourth
}

fn gb18030_ranges() -> impl Iterator<Item = (u32, u32, u32)> {
    section(GB18030_RANGES)
        .chunks_exact(12)
        .filter_map(|range| Some((word(range, 0)?, word(range, 4)?, word(range, 8)?)))
}

fn johab_syllable(code: u32) -> Option<u32> {
    let initial = match (code >> 10) & 31 {
        letter @ 2..=20 => letter - 2,
        _ => return None,
    };
    let medial = match (code >> 5) & 31 {
        letter @ 3..=7 => letter - 3,
        letter @ 10..=15 => letter - 5,
        letter @ 18..=23 => letter - 7,
        letter @ 26..=29 => letter - 9,
        _ => return None,
    };
    let last = match code & 31 {
        letter @ 1..=17 => letter - 1,
        letter @ 19..=29 => letter - 2,
        _ => return None,
    };
    Some(HANGUL_SYLLABLES + (initial * 21 + medial) * 28 + last)
}

fn johab_symbol(lead: u8, trail: u8) -> u32 {
    let place = match trail {
        0x31..=0x7E => below(trail, 0x31),
        0x91..=0xFE => below(trail, 0x91) + 78,
        _ => return 0,
    };
    let first_row = match lead {
        0xD9..=0xDE => below(lead, 0xD9) * 2,
        0xE0..=0xF9 => below(lead, 0xE0) * 2 + 41,
        _ => return 0,
    };
    let (row, column) = (first_row + place / 94, place % 94);
    match (row, column) {
        (KOREAN_LETTER_ROW, KOREAN_FILLER_CELL) => HANGUL_FILLER,
        (KOREAN_LETTER_ROW, 0..KOREAN_FILLER_CELL) => 0,
        _ => cell(KOREAN, row + 0x20, column + 0x60),
    }
}

impl MultiByteEncoding {
    /// PostgreSQL's name of the encoding.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::EucJp => "EUC_JP",
            Self::EucCn => "EUC_CN",
            Self::EucKr => "EUC_KR",
            Self::EucTw => "EUC_TW",
            Self::EucJis2004 => "EUC_JIS_2004",
            Self::ShiftJis => "SJIS",
            Self::ShiftJis2004 => "SHIFT_JIS_2004",
            Self::Big5 => "BIG5",
            Self::Gbk => "GBK",
            Self::Uhc => "UHC",
            Self::Gb18030 => "GB18030",
            Self::Johab => "JOHAB",
        }
    }

    /// The encoding `normalized` names: letters and digits only, in lower case.
    pub(crate) fn named(normalized: &str) -> Option<Self> {
        Some(match normalized {
            "eucjp" => Self::EucJp,
            "euccn" => Self::EucCn,
            "euckr" => Self::EucKr,
            "euctw" => Self::EucTw,
            "eucjis2004" => Self::EucJis2004,
            "sjis" | "shiftjis" | "mskanji" | "win932" | "windows932" | "cp932" => Self::ShiftJis,
            "shiftjis2004" => Self::ShiftJis2004,
            "big5" | "win950" | "windows950" | "cp950" => Self::Big5,
            "gbk" | "win936" | "windows936" | "cp936" => Self::Gbk,
            "uhc" | "win949" | "windows949" | "cp949" => Self::Uhc,
            "gb18030" => Self::Gb18030,
            "johab" => Self::Johab,
            _ => return None,
        })
    }

    /// How many bytes the character starting with `lead` takes: 0 when none starts with it,
    /// `None` when the second byte decides and is missing.
    fn width(self, lead: u8, second: Option<u8>) -> Option<usize> {
        Some(match (self, lead) {
            (_, 0..=0x7F) => 1,
            (Self::EucJp | Self::EucJis2004, SINGLE_SHIFT_TWO) => 2,
            (Self::EucJp | Self::EucJis2004, SINGLE_SHIFT_THREE) => 3,
            (Self::EucTw, SINGLE_SHIFT_TWO) => 4,
            (Self::EucJp | Self::EucJis2004 | Self::EucCn | Self::EucKr | Self::EucTw, EUC_FIRST..=0xFE) => 2,
            (Self::ShiftJis | Self::ShiftJis2004, 0xA1..=0xDF) => 1,
            (Self::ShiftJis | Self::ShiftJis2004, 0x81..=0x9F | 0xE0..=0xFC) => 2,
            (Self::Big5 | Self::Gbk | Self::Uhc, 0x81..=0xFE) => 2,
            (Self::Gb18030, 0x81..=0xFE) => match second? {
                b'0'..=b'9' => 4,
                _ => 2,
            },
            (Self::Johab, 0x84..=0xD3 | 0xD8..=0xDE | 0xE0..=0xF9) => 2,
            _ => 0,
        })
    }

    fn may_follow(self, lead: u8, width: usize, at: usize, byte: u8) -> bool {
        match self {
            Self::EucJp | Self::EucJis2004 if lead == SINGLE_SHIFT_TWO => (0xA1..=0xDF).contains(&byte),
            Self::EucTw if lead == SINGLE_SHIFT_TWO && at == 1 => (0xA1..=0xB0).contains(&byte),
            Self::EucJp | Self::EucJis2004 | Self::EucCn | Self::EucKr | Self::EucTw => {
                (EUC_FIRST..=0xFE).contains(&byte)
            }
            Self::ShiftJis | Self::ShiftJis2004 => matches!(byte, 0x40..=0x7E | 0x80..=0xFC),
            Self::Big5 => matches!(byte, 0x40..=0x7E | 0xA1..=0xFE),
            Self::Gb18030 if width == 4 && at == 2 => matches!(byte, 0x81..=0xFE),
            Self::Gb18030 if width == 4 => byte.is_ascii_digit(),
            Self::Gbk | Self::Gb18030 => matches!(byte, 0x40..=0x7E | 0x80..=0xFE),
            Self::Uhc => matches!(byte, 0x41..=0x5A | 0x61..=0x7A | 0x81..=0xFE),
            Self::Johab => matches!(byte, 0x31..=0x7E | 0x81..=0xFE),
        }
    }

    fn code_point(self, code: &[u8]) -> u32 {
        let euc = |byte: u8| below(byte, EUC_FIRST);
        let changed = |changes: usize, table: usize, lead: u8, column: usize| {
            paired(changes, number(code)).unwrap_or_else(|| cell(table, below(lead, 0x81), column))
        };
        match (self, code) {
            (Self::EucJp | Self::EucJis2004, &[SINGLE_SHIFT_TWO, kana]) => {
                HALF_WIDTH_KATAKANA + u32::from(kana - EUC_FIRST)
            }
            (Self::EucJp, &[SINGLE_SHIFT_THREE, row, column]) => cell(JAPANESE_SUPPLEMENT, euc(row), euc(column)),
            (Self::EucJp, &[row, column]) => cell(WINDOWS_JAPANESE, euc(row), euc(column)),
            (Self::EucJis2004, &[SINGLE_SHIFT_THREE, row, column]) => {
                cell(JAPANESE_SECOND_PLANE, euc(row), euc(column))
            }
            (Self::EucJis2004, &[row, column]) => cell(JAPANESE_FIRST_PLANE, euc(row), euc(column)),
            (Self::EucCn, &[lead, trail]) => changed(GB2312_CHANGES, CHINESE, lead, below(trail, 0x40)),
            (Self::EucKr, &[lead, trail]) => changed(EUC_KR_CHANGES, KOREAN, lead, below(trail, 0x41)),
            (Self::EucTw, &[_, plane, row, column]) => {
                cell(TAIWANESE_PLANES + euc(plane), euc(row), euc(column))
            }
            (Self::EucTw, &[row, column]) => cell(TAIWANESE_PLANES, euc(row), euc(column)),
            (Self::ShiftJis | Self::ShiftJis2004, &[kana]) => HALF_WIDTH_KATAKANA + u32::from(kana - EUC_FIRST),
            (Self::ShiftJis, &[lead, trail]) => {
                let (row, column) = shift_jis_place(lead, trail);
                cell(WINDOWS_JAPANESE, row, column)
            }
            (Self::ShiftJis2004, &[lead, trail]) => {
                let (row, column) = shift_jis_place(lead, trail);
                match row.checked_sub(JAPANESE_ROWS) {
                    None => cell(JAPANESE_FIRST_PLANE, row, column),
                    Some(late) => {
                        let row = SECOND_PLANE_ROWS
                            .get(late)
                            .copied()
                            .unwrap_or(late + SECOND_PLANE_LATER_ROWS);
                        cell(JAPANESE_SECOND_PLANE, row - 1, column)
                    }
                }
            }
            (Self::Big5, &[lead, trail]) => cell(TAIWANESE, below(lead, 0x81), below(trail, 0x40)),
            (Self::Gbk, &[lead, trail]) => changed(GBK_CHANGES, CHINESE, lead, below(trail, 0x40)),
            (Self::Uhc, &[lead, trail]) => cell(KOREAN, below(lead, 0x81), below(trail, 0x41)),
            (Self::Gb18030, &[lead, trail]) => cell(CHINESE, below(lead, 0x81), below(trail, 0x40)),
            (Self::Gb18030, &[first, second, third, fourth]) => {
                match gb18030_number([first, second, third, fourth]) {
                    number @ 0..GB18030_BASIC_CODES => gb18030_ranges()
                        .find(|(start, _, count)| (*start..start + count).contains(&number))
                        .map_or(0, |(start, value, _)| value + number - start),
                    number @ GB18030_SUPPLEMENTARY.. => 0x1_0000 + number - GB18030_SUPPLEMENTARY,
                    _ => 0,
                }
            }
            (Self::Johab, &[0..=0xD3, _]) => johab_syllable(number(code))
                .or_else(|| paired(JOHAB_LETTERS, number(code)))
                .unwrap_or(0),
            (Self::Johab, &[lead, trail]) => johab_symbol(lead, trail),
            _ => 0,
        }
    }

    fn writes_pairs(self) -> bool {
        matches!(self, Self::EucJis2004 | Self::ShiftJis2004)
    }

    /// The character `bytes` start with.
    pub(crate) fn decode(self, bytes: &[u8]) -> Decoded {
        let Some(&lead) = bytes.first() else {
            return Decoded::Incomplete;
        };
        if lead < 0x80 {
            return Decoded::Character {
                first: char::from(lead),
                second: None,
                width: 1,
            };
        }
        let width = match self.width(lead, bytes.get(1).copied()) {
            None => return Decoded::Incomplete,
            Some(0) => return Decoded::Invalid(1),
            Some(width) => width,
        };
        let present = &bytes[..width.min(bytes.len())];
        if present
            .iter()
            .enumerate()
            .skip(1)
            .any(|(at, byte)| !self.may_follow(lead, width, at, *byte))
        {
            return Decoded::Invalid(present.len());
        }
        if present.len() < width {
            return Decoded::Incomplete;
        }
        let value = self.code_point(present);
        if self.writes_pairs()
            && let Some(index) = value.checked_sub(PAIR_PLACEHOLDERS)
            && let Some((first, second)) = pairs(COMPOSED_PAIRS).nth(index as usize)
            && let (Some(first), second @ Some(_)) = (char::from_u32(first), char::from_u32(second))
        {
            return Decoded::Character { first, second, width };
        }
        match char::from_u32(value) {
            Some(first) if value != 0 => Decoded::Character {
                first,
                second: None,
                width,
            },
            _ => Decoded::Unmapped(width),
        }
    }

    fn each_code(self, visit: &mut dyn FnMut(&[u8])) {
        for lead in 0x80..=0xFF {
            visit(&[lead]);
            for trail in 0x30..=0xFF {
                visit(&[lead, trail]);
            }
        }
        let planes = match self {
            Self::EucJp | Self::EucJis2004 => 0..=0,
            Self::EucTw => 0xA2..=0xB0,
            _ => return,
        };
        for plane in planes {
            for row in EUC_FIRST..=0xFE {
                for column in EUC_FIRST..=0xFE {
                    if self == Self::EucTw {
                        visit(&[SINGLE_SHIFT_TWO, plane, row, column]);
                    } else {
                        visit(&[SINGLE_SHIFT_THREE, row, column]);
                    }
                }
            }
        }
    }

    /// Whether `code` is a second code of a character, which is read but never written: as in
    /// PostgreSQL, the IBM extensions of Shift JIS win over NEC's copies of them, and the JIS
    /// characters over both.
    fn is_only_read(self, code: u32) -> bool {
        self == Self::ShiftJis
            && matches!(
                code,
                0xED40..=0xEEFC
                    | 0x8754..=0x875D
                    | 0x8782
                    | 0x8784
                    | 0x878A
                    | 0x8790..=0x8792
                    | 0x8795..=0x8797
                    | 0x879A..=0x879C
                    | 0xFA54
                    | 0xFA5B
            )
    }

    fn preferred_codes(self) -> Option<usize> {
        Some(match self {
            Self::EucJp => PREFERRED_CODES + 1,
            Self::Gb18030 => PREFERRED_CODES + 2,
            Self::Gbk => PREFERRED_CODES + 3,
            Self::EucCn => PREFERRED_CODES + 4,
            Self::Uhc => PREFERRED_CODES + 5,
            Self::EucKr => PREFERRED_CODES + 6,
            Self::Big5 => PREFERRED_CODES + 7,
            _ => return None,
        })
    }

    fn codes(self) -> &'static [(u32, u32)] {
        CODES[self as usize].get_or_init(|| {
            let mut codes: Vec<(u32, u32)> = self
                .preferred_codes()
                .into_iter()
                .flat_map(pairs)
                .map(|(code, value)| (value, code))
                .collect();
            self.each_code(&mut |code| {
                let Decoded::Character { first, second, width } = self.decode(code) else {
                    return;
                };
                if width != code.len() || self.is_only_read(number(code)) {
                    return;
                }
                let key = match second {
                    None => u32::from(first),
                    Some(second) => match pair_key(first, second) {
                        Some(key) => key,
                        None => return,
                    },
                };
                codes.push((key, number(code)));
            });
            codes.extend_from_slice(match self {
                Self::ShiftJis => &SHIFT_JIS_FALLBACKS,
                Self::EucJp => &EUC_JP_FALLBACKS,
                _ => &[],
            });
            codes.sort_by_key(|(key, _)| *key);
            codes.dedup_by_key(|(key, _)| *key);
            codes.shrink_to_fit();
            codes
        })
    }

    fn code_of(self, key: u32) -> Option<u32> {
        let codes = self.codes();
        if let Ok(at) = codes.binary_search_by_key(&key, |(key, _)| *key) {
            return codes.get(at).map(|(_, code)| *code);
        }
        if self != Self::Gb18030 {
            return None;
        }
        if key >= 0x1_0000 {
            return Some(gb18030_code(key - 0x1_0000 + GB18030_SUPPLEMENTARY));
        }
        gb18030_ranges()
            .find(|(_, value, count)| (*value..value + count).contains(&key))
            .map(|(start, value, _)| gb18030_code(start + key - value))
    }

    /// Writes `character` to `out`, together with `next` where the encoding has one code for
    /// both, and returns how many characters it wrote; `None` when it has no code.
    pub(crate) fn encode(self, character: char, next: Option<char>, out: &mut Vec<u8>) -> Option<usize> {
        if character.is_ascii() {
            out.push(character as u8);
            return Some(1);
        }
        let together = next
            .filter(|_| self.writes_pairs())
            .and_then(|next| pair_key(character, next))
            .and_then(|key| self.code_of(key));
        let (code, written) = match together {
            Some(code) => (code, 2),
            None => (self.code_of(u32::from(character))?, 1),
        };
        let bytes = code.to_be_bytes();
        let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len() - 1);
        out.extend_from_slice(&bytes[start..]);
        Some(written)
    }
}

fn pair_key(first: char, second: char) -> Option<u32> {
    pairs(COMPOSED_PAIRS)
        .position(|pair| pair == (u32::from(first), u32::from(second)))
        .and_then(|index| u32::try_from(index).ok())
        .map(|index| PAIR_KEY | index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [MultiByteEncoding; ENCODINGS] = [
        MultiByteEncoding::EucJp,
        MultiByteEncoding::EucCn,
        MultiByteEncoding::EucKr,
        MultiByteEncoding::EucTw,
        MultiByteEncoding::EucJis2004,
        MultiByteEncoding::ShiftJis,
        MultiByteEncoding::ShiftJis2004,
        MultiByteEncoding::Big5,
        MultiByteEncoding::Gbk,
        MultiByteEncoding::Uhc,
        MultiByteEncoding::Gb18030,
        MultiByteEncoding::Johab,
    ];

    fn encoded(encoding: MultiByteEncoding, text: &str) -> Vec<u8> {
        let characters: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        let mut at = 0;
        while at < characters.len() {
            at += encoding
                .encode(characters[at], characters.get(at + 1).copied(), &mut out)
                .unwrap_or_else(|| panic!("{} has no {:?}", encoding.name(), characters[at]));
        }
        out
    }

    fn decoded(encoding: MultiByteEncoding, bytes: &[u8]) -> String {
        let mut text = String::new();
        let mut at = 0;
        while at < bytes.len() {
            match encoding.decode(&bytes[at..]) {
                Decoded::Character { first, second, width } => {
                    text.push(first);
                    text.extend(second);
                    at += width;
                }
                other => panic!("{} at {at}: {other:?}", encoding.name()),
            }
        }
        text
    }

    #[test]
    fn known_texts_have_the_bytes_their_standards_give_them() {
        for (encoding, text, bytes) in [
            (MultiByteEncoding::EucJp, "日本語ｱ", &b"\xc6\xfc\xcb\xdc\xb8\xec\x8e\xb1"[..]),
            (MultiByteEncoding::ShiftJis, "日本語ｱ", b"\x93\xfa\x96\x7b\x8c\xea\xb1"),
            (MultiByteEncoding::ShiftJis, "ⅰ①", b"\xfa\x40\x87\x40"),
            (MultiByteEncoding::ShiftJis2004, "日本か\u{309A}", b"\x93\xfa\x96\x7b\x82\xf5"),
            (MultiByteEncoding::EucJis2004, "か\u{309A}か", b"\xa4\xf7\xa4\xab"),
            (MultiByteEncoding::EucCn, "中文", b"\xd6\xd0\xce\xc4"),
            (MultiByteEncoding::Gbk, "中國", b"\xd6\xd0\x87\xf8"),
            (MultiByteEncoding::Gb18030, "中é😀", b"\xd6\xd0\xa8\xa6\x94\x39\xfc\x36"),
            (MultiByteEncoding::Big5, "中文", b"\xa4\xa4\xa4\xe5"),
            (MultiByteEncoding::EucTw, "中文", b"\xc4\xe3\xc5\xc6"),
            (MultiByteEncoding::EucKr, "한국", b"\xc7\xd1\xb1\xb9"),
            (MultiByteEncoding::Uhc, "한국똠", b"\xc7\xd1\xb1\xb9\x8c\x63"),
            (MultiByteEncoding::Johab, "가한", b"\x88\x61\xd0\x65"),
        ] {
            assert_eq!(encoded(encoding, text), bytes, "{}", encoding.name());
            assert_eq!(decoded(encoding, bytes), text, "{}", encoding.name());
        }
    }

    #[test]
    fn every_character_an_encoding_writes_reads_back_as_itself() {
        for encoding in ALL {
            let codes = encoding.codes();
            assert!(codes.len() > 7000, "{} has {} codes", encoding.name(), codes.len());
            let fallbacks: &[(u32, u32)] = match encoding {
                MultiByteEncoding::ShiftJis => &SHIFT_JIS_FALLBACKS,
                MultiByteEncoding::EucJp => &EUC_JP_FALLBACKS,
                _ => &[],
            };
            for &(key, _) in codes.iter().filter(|code| !fallbacks.contains(code)) {
                let Some(character) = char::from_u32(key) else {
                    continue;
                };
                let text = character.to_string();
                assert_eq!(decoded(encoding, &encoded(encoding, &text)), text, "{} {key:04x}", encoding.name());
            }
        }
    }

    #[test]
    fn broken_and_cut_characters_are_told_apart() {
        assert_eq!(MultiByteEncoding::EucJp.decode(b"\xc6"), Decoded::Incomplete);
        assert_eq!(MultiByteEncoding::EucJp.decode(b"\x8f\xb0"), Decoded::Incomplete);
        assert_eq!(MultiByteEncoding::EucJp.decode(b"\xc6a"), Decoded::Invalid(2));
        assert_eq!(MultiByteEncoding::EucJp.decode(b"\x80"), Decoded::Invalid(1));
        assert_eq!(MultiByteEncoding::Gb18030.decode(b"\x94"), Decoded::Incomplete);
        assert_eq!(MultiByteEncoding::Gb18030.decode(b"\x94\x39\xfc"), Decoded::Incomplete);
        assert_eq!(MultiByteEncoding::Gb18030.decode(b"\xfe\x39\xfe\x39"), Decoded::Unmapped(4));
        assert_eq!(MultiByteEncoding::Big5.decode(b"\x81\x40"), Decoded::Unmapped(2));
        assert_eq!(MultiByteEncoding::EucCn.encode('國', None, &mut Vec::new()), None);
    }
}
