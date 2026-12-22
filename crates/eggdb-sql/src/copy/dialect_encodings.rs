//! The character sets the other dialects name (#160): MySQL's by name and collation number,
//! SQL Server's by the locale or sort order of a collation, and Oracle's by its own names. The
//! names and numbers come from MySQL's reference manual, [MS-LCID] and [MS-TDS], and Oracle's
//! Globalization Support Guide.

use super::encodings::{ClientEncoding, CopyEncoding};
use super::multi_byte::MultiByteEncoding;
use super::single_byte::{
    CP437, CP850, CP852, HP8, ISO_8859_5, ISO_8859_6, ISO_8859_7, ISO_8859_8, KOI8R, KOI8U, LATIN2, LATIN3,
    LATIN4, LATIN5, LATIN6, LATIN7, LATIN8, MACCE, MACROMAN, SingleByteEncoding, WIN866, WIN874, WIN1250,
    WIN1251, WIN1253, WIN1254, WIN1255, WIN1256, WIN1257, WIN1258,
};

/// A character set of MySQL that a client may speak.
#[derive(Debug, PartialEq, Eq)]
pub struct MySqlCharacterSet {
    name: &'static str,
    collations: &'static [u8],
    encoding: CopyEncoding,
}

const fn single(name: &'static str, collations: &'static [u8], table: &'static SingleByteEncoding) -> MySqlCharacterSet {
    MySqlCharacterSet {
        name,
        collations,
        encoding: CopyEncoding::SingleByte(table),
    }
}

const fn multi(name: &'static str, collations: &'static [u8], encoding: MultiByteEncoding) -> MySqlCharacterSet {
    MySqlCharacterSet {
        name,
        collations,
        encoding: CopyEncoding::MultiByte(encoding),
    }
}

const fn as_utf8(name: &'static str, collations: &'static [u8]) -> MySqlCharacterSet {
    MySqlCharacterSet {
        name,
        collations,
        encoding: CopyEncoding::Utf8,
    }
}

static UTF8MB4: MySqlCharacterSet = as_utf8("utf8mb4", &[255, 45, 46]);

static MYSQL_CHARACTER_SETS: [MySqlCharacterSet; 31] = [
    multi("big5", &[1, 84], MultiByteEncoding::Big5),
    single("cp850", &[4, 80], &CP850),
    single("hp8", &[6, 72], &HP8),
    single("koi8r", &[7, 74], &KOI8R),
    MySqlCharacterSet {
        name: "latin1",
        collations: &[8, 5, 15, 31, 47, 48, 49, 94],
        encoding: CopyEncoding::Win1252,
    },
    single("latin2", &[9, 2, 21, 27, 77], &LATIN2),
    as_utf8("ascii", &[11, 65]),
    multi("ujis", &[12, 91], MultiByteEncoding::EucJp),
    multi("sjis", &[13, 88], MultiByteEncoding::ShiftJis),
    single("hebrew", &[16, 71], &ISO_8859_8),
    single("tis620", &[18, 89], &WIN874),
    multi("euckr", &[19, 85], MultiByteEncoding::Uhc),
    single("koi8u", &[22, 75], &KOI8U),
    multi("gb2312", &[24, 86], MultiByteEncoding::EucCn),
    single("greek", &[25, 70], &ISO_8859_7),
    single("cp1250", &[26, 34, 44, 66, 99], &WIN1250),
    multi("gbk", &[28, 87], MultiByteEncoding::Gbk),
    single("latin5", &[30, 78], &LATIN5),
    as_utf8("utf8mb3", &[33, 76, 83]),
    single("cp866", &[36, 68], &WIN866),
    single("macce", &[38, 43], &MACCE),
    single("macroman", &[39, 53], &MACROMAN),
    single("cp852", &[40, 81], &CP852),
    single("latin7", &[41, 20, 42, 79], &LATIN7),
    single("cp1251", &[51, 14, 23, 50, 52], &WIN1251),
    single("cp1256", &[57, 67], &WIN1256),
    single("cp1257", &[59, 29, 58], &WIN1257),
    as_utf8("binary", &[63]),
    multi("cp932", &[95, 96], MultiByteEncoding::ShiftJis),
    multi("eucjpms", &[97, 98], MultiByteEncoding::EucJp),
    multi("gb18030", &[248, 249, 250], MultiByteEncoding::Gb18030),
];

impl MySqlCharacterSet {
    /// The character set MySQL calls `name`, in any letter case, if a client may speak it.
    pub fn named(name: &str) -> Option<&'static Self> {
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "utf8mb4" => Some(&UTF8MB4),
            "utf8" => Self::named("utf8mb3"),
            _ => MYSQL_CHARACTER_SETS.iter().find(|set| set.name == name),
        }
    }

    /// The character set of the collation a client names by number when it connects: `utf8mb4`
    /// for a number MySQL has no other set for.
    pub fn of_collation(collation: u8) -> &'static Self {
        MYSQL_CHARACTER_SETS
            .iter()
            .find(|set| set.collations.contains(&collation))
            .unwrap_or(&UTF8MB4)
    }

    /// MySQL's name of the character set.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The number of its default collation.
    pub fn default_collation(&self) -> u8 {
        self.collations.first().copied().unwrap_or(255)
    }

    /// The encoding its text is converted with, or `None` when it is sent as it is stored.
    pub fn encoding(&self) -> Option<ClientEncoding> {
        (self.encoding != CopyEncoding::Utf8).then_some(ClientEncoding(self.encoding))
    }
}

const LOCALE_BITS: u32 = 0xF_FFFF;
const PRIMARY_LANGUAGE_BITS: u32 = 0x3FF;

fn encoding_of_sort_order(sort_order: u8) -> CopyEncoding {
    match sort_order {
        30..=35 => CopyEncoding::SingleByte(&CP437),
        40..=49 | 55..=61 => CopyEncoding::SingleByte(&CP850),
        80..=98 => CopyEncoding::SingleByte(&WIN1250),
        104..=108 => CopyEncoding::SingleByte(&WIN1251),
        112..=124 => CopyEncoding::SingleByte(&WIN1253),
        128..=130 => CopyEncoding::SingleByte(&WIN1254),
        136..=138 => CopyEncoding::SingleByte(&WIN1255),
        144..=146 => CopyEncoding::SingleByte(&WIN1256),
        152..=160 => CopyEncoding::SingleByte(&WIN1257),
        192 | 193 | 200 => CopyEncoding::MultiByte(MultiByteEncoding::ShiftJis),
        194 | 195 | 201 => CopyEncoding::MultiByte(MultiByteEncoding::Uhc),
        196 | 197 | 202 => CopyEncoding::MultiByte(MultiByteEncoding::Big5),
        198 | 199 | 203 => CopyEncoding::MultiByte(MultiByteEncoding::Gbk),
        204..=206 => CopyEncoding::SingleByte(&WIN874),
        _ => CopyEncoding::Win1252,
    }
}

fn encoding_of_locale(locale: u32) -> CopyEncoding {
    match locale {
        0x0404 | 0x0C04 | 0x1404 | 0x3_0404 | 0x4_0404 => return CopyEncoding::MultiByte(MultiByteEncoding::Big5),
        0x0C1A | 0x1C1A | 0x201A | 0x082C | 0x0843 => return CopyEncoding::SingleByte(&WIN1251),
        _ => {}
    }
    match locale & PRIMARY_LANGUAGE_BITS {
        0x01 | 0x20 | 0x29 | 0x80 | 0x8C => CopyEncoding::SingleByte(&WIN1256),
        0x02 | 0x19 | 0x22 | 0x23 | 0x2F | 0x3F | 0x44 | 0x6D | 0x85 => CopyEncoding::SingleByte(&WIN1251),
        0x04 => CopyEncoding::MultiByte(MultiByteEncoding::Gbk),
        0x05 | 0x0E | 0x15 | 0x18 | 0x1A | 0x1B | 0x1C | 0x24 | 0x42 => CopyEncoding::SingleByte(&WIN1250),
        0x08 => CopyEncoding::SingleByte(&WIN1253),
        0x0D => CopyEncoding::SingleByte(&WIN1255),
        0x11 => CopyEncoding::MultiByte(MultiByteEncoding::ShiftJis),
        0x12 => CopyEncoding::MultiByte(MultiByteEncoding::Uhc),
        0x1E => CopyEncoding::SingleByte(&WIN874),
        0x1F | 0x2C | 0x43 => CopyEncoding::SingleByte(&WIN1254),
        0x25..=0x27 => CopyEncoding::SingleByte(&WIN1257),
        0x2A => CopyEncoding::SingleByte(&WIN1258),
        _ => CopyEncoding::Win1252,
    }
}

impl ClientEncoding {
    /// The code page of `char` and `varchar` text under a SQL Server collation, from the five
    /// bytes a collation takes on the wire: its locale and, for the older `SQL_` collations,
    /// its sort order.
    pub fn of_sqlserver_collation(collation: [u8; 5]) -> Self {
        let [first, second, third, fourth, sort_order] = collation;
        let locale = u32::from_le_bytes([first, second, third, fourth]) & LOCALE_BITS;
        Self(match sort_order {
            0 => encoding_of_locale(locale),
            sort_order => encoding_of_sort_order(sort_order),
        })
    }

    /// Whether this is Windows code page 1252.
    pub fn is_windows_1252(self) -> bool {
        self.0 == CopyEncoding::Win1252
    }

    /// The character set Oracle calls `name`, other than its Unicode ones and ASCII.
    pub fn named_by_oracle(name: &str) -> Option<Self> {
        let table = |table: &'static SingleByteEncoding| CopyEncoding::SingleByte(table);
        Some(Self(match name.to_ascii_uppercase().as_str() {
            "WE8ISO8859P1" => CopyEncoding::Latin1,
            "WE8ISO8859P15" => CopyEncoding::Latin9,
            "WE8MSWIN1252" => CopyEncoding::Win1252,
            "EE8ISO8859P2" => table(&LATIN2),
            "SE8ISO8859P3" => table(&LATIN3),
            "NEE8ISO8859P4" => table(&LATIN4),
            "CL8ISO8859P5" => table(&ISO_8859_5),
            "AR8ISO8859P6" => table(&ISO_8859_6),
            "EL8ISO8859P7" => table(&ISO_8859_7),
            "IW8ISO8859P8" => table(&ISO_8859_8),
            "WE8ISO8859P9" => table(&LATIN5),
            "NE8ISO8859P10" => table(&LATIN6),
            "BLT8ISO8859P13" => table(&LATIN7),
            "CEL8ISO8859P14" => table(&LATIN8),
            "EE8MSWIN1250" => table(&WIN1250),
            "CL8MSWIN1251" => table(&WIN1251),
            "EL8MSWIN1253" => table(&WIN1253),
            "TR8MSWIN1254" => table(&WIN1254),
            "IW8MSWIN1255" => table(&WIN1255),
            "AR8MSWIN1256" => table(&WIN1256),
            "BLT8MSWIN1257" => table(&WIN1257),
            "VN8MSWIN1258" => table(&WIN1258),
            "TH8TISASCII" => table(&WIN874),
            "CL8KOI8R" => table(&KOI8R),
            "CL8KOI8U" => table(&KOI8U),
            "RU8PC866" => table(&WIN866),
            "US8PC437" => table(&CP437),
            "WE8PC850" => table(&CP850),
            "EE8PC852" => table(&CP852),
            "WE8MACROMAN8" => table(&MACROMAN),
            "EE8MACCE" => table(&MACCE),
            "WE8ROMAN8" => table(&HP8),
            "JA16SJIS" | "JA16SJISTILDE" => CopyEncoding::MultiByte(MultiByteEncoding::ShiftJis),
            "JA16EUC" | "JA16EUCTILDE" => CopyEncoding::MultiByte(MultiByteEncoding::EucJp),
            "ZHS16GBK" => CopyEncoding::MultiByte(MultiByteEncoding::Gbk),
            "ZHS16CGB231280" => CopyEncoding::MultiByte(MultiByteEncoding::EucCn),
            "ZHS32GB18030" => CopyEncoding::MultiByte(MultiByteEncoding::Gb18030),
            "ZHT16BIG5" | "ZHT16MSWIN950" => CopyEncoding::MultiByte(MultiByteEncoding::Big5),
            "ZHT32EUC" => CopyEncoding::MultiByte(MultiByteEncoding::EucTw),
            "KO16KSC5601" => CopyEncoding::MultiByte(MultiByteEncoding::EucKr),
            "KO16MSWIN949" => CopyEncoding::MultiByte(MultiByteEncoding::Uhc),
            "KO16KSCCS" => CopyEncoding::MultiByte(MultiByteEncoding::Johab),
            _ => return None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_names_and_collation_numbers_find_the_same_set() {
        for set in &MYSQL_CHARACTER_SETS {
            assert_eq!(MySqlCharacterSet::named(set.name).map(MySqlCharacterSet::name), Some(set.name));
            for &collation in set.collations {
                assert_eq!(MySqlCharacterSet::of_collation(collation).name(), set.name, "{collation}");
            }
        }
        assert_eq!(MySqlCharacterSet::of_collation(255).name(), "utf8mb4");
        assert_eq!(MySqlCharacterSet::of_collation(224).name(), "utf8mb4");
        assert_eq!(MySqlCharacterSet::named("UTF8").map(MySqlCharacterSet::name), Some("utf8mb3"));
        assert!(MySqlCharacterSet::named("utf8mb4").is_some_and(|set| set.encoding().is_none()));
        assert!(MySqlCharacterSet::named("ucs2").is_none());
    }

    #[test]
    fn sqlserver_collations_name_their_code_page() {
        for (collation, bytes, text) in [
            ([0x09, 0x04, 0xD0, 0x00, 0x34], &b"caf\xe9"[..], "café"),
            ([0x11, 0x04, 0xD0, 0x00, 0x00], b"\x93\xfa\x96\x7b", "日本"),
            ([0x04, 0x08, 0xD0, 0x00, 0x00], b"\xd6\xd0", "中"),
            ([0x04, 0x04, 0xD0, 0x00, 0x00], b"\xa4\xa4", "中"),
            ([0x19, 0x04, 0xD0, 0x00, 0x00], b"\xcf\xf0\xe8", "При"),
            ([0x09, 0x04, 0x00, 0x00, 0x1E], b"\x82", "é"),
        ] {
            assert_eq!(ClientEncoding::of_sqlserver_collation(collation).decode(bytes).unwrap(), text);
        }
    }

    #[test]
    fn oracle_names_find_their_tables() {
        let shift_jis = ClientEncoding::named_by_oracle("ja16sjis").expect("Oracle has JA16SJIS");
        assert_eq!(shift_jis.encode("表").unwrap(), b"\x95\x5c");
        assert!(ClientEncoding::named_by_oracle("AL32UTF8").is_none());
    }
}
