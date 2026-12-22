use super::multi_byte::{Decoded, MultiByteEncoding};
use super::{CopyChannel, CopyStart};
use crate::error::{SqlError, SqlResult, SqlState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CopyEncoding {
    #[default]
    Utf8,
    Latin1,
    Latin9,
    Win1252,
    Utf16,
    Utf16Le,
    Utf16Be,
    SingleByte(&'static super::single_byte::SingleByteEncoding),
    MultiByte(MultiByteEncoding),
}

pub(crate) enum EncodingName {
    Supported(CopyEncoding),
    NotSupported,
    Unknown,
}

const ENCODING_WITHOUT_CONVERSION: &str = "muleinternal";

const WIN1252_HIGH: [u16; 32] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0, 0x017D, 0, 0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC,
    0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178,
];

const LATIN9_CHANGES: [(u8, u16); 8] = [
    (0xA4, 0x20AC),
    (0xA6, 0x0160),
    (0xA8, 0x0161),
    (0xB4, 0x017D),
    (0xB8, 0x017E),
    (0xBC, 0x0152),
    (0xBD, 0x0153),
    (0xBE, 0x0178),
];

const UTF16_BYTE_ORDER_MARK: char = '\u{FEFF}';

fn normalized(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

impl CopyEncoding {
    pub(crate) fn named(name: &str) -> EncodingName {
        let normalized = normalized(name);
        if let Some(table) = super::single_byte::SINGLE_BYTE_ENCODINGS
            .iter()
            .find(|table| table.aliases.contains(&normalized.as_str()))
        {
            return EncodingName::Supported(Self::SingleByte(table));
        }
        if let Some(encoding) = MultiByteEncoding::named(&normalized) {
            return EncodingName::Supported(Self::MultiByte(encoding));
        }
        let encoding = match normalized.as_str() {
            "utf8" | "unicode" | "sqlascii" => Self::Utf8,
            "latin1" | "iso88591" => Self::Latin1,
            "latin9" | "iso885915" => Self::Latin9,
            "win1252" | "windows1252" | "cp1252" => Self::Win1252,
            "utf16" => Self::Utf16,
            "utf16le" => Self::Utf16Le,
            "utf16be" => Self::Utf16Be,
            ENCODING_WITHOUT_CONVERSION => return EncodingName::NotSupported,
            _ => return EncodingName::Unknown,
        };
        EncodingName::Supported(encoding)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF8",
            Self::Latin1 => "LATIN1",
            Self::Latin9 => "LATIN9",
            Self::Win1252 => "WIN1252",
            Self::Utf16 => "UTF16",
            Self::Utf16Le => "UTF16LE",
            Self::Utf16Be => "UTF16BE",
            Self::SingleByte(table) => table.name,
            Self::MultiByte(encoding) => encoding.name(),
        }
    }

    pub(crate) fn is_utf16(self) -> bool {
        matches!(self, Self::Utf16 | Self::Utf16Le | Self::Utf16Be)
    }

    fn decoded_byte(self, byte: u8) -> Option<char> {
        let code = match (self, byte) {
            (Self::Win1252, 0x80..=0x9F) => WIN1252_HIGH[usize::from(byte - 0x80)],
            (Self::SingleByte(table), 0x80..=0xFF) => table.high[usize::from(byte - 0x80)],
            (Self::Latin9, _) => LATIN9_CHANGES
                .iter()
                .find(|(changed, _)| *changed == byte)
                .map_or(u16::from(byte), |(_, code)| *code),
            _ => u16::from(byte),
        };
        if code == 0 && byte != 0 {
            return None;
        }
        char::from_u32(u32::from(code))
    }

    fn encoded_char(self, character: char) -> Option<u8> {
        let code = u32::from(character);
        let high = |table: &[u16]| {
            table
                .iter()
                .position(|&entry| entry != 0 && u32::from(entry) == code)
        };
        match self {
            Self::Win1252 => match code {
                0x80..=0x9F => None,
                0..=0xFF => u8::try_from(code).ok(),
                _ => high(&WIN1252_HIGH).and_then(|at| u8::try_from(0x80 + at).ok()),
            },
            Self::SingleByte(table) => match code {
                0..=0x7F => u8::try_from(code).ok(),
                _ => high(&table.high).and_then(|at| u8::try_from(0x80 + at).ok()),
            },
            Self::Latin9 => {
                if let Some((byte, _)) = LATIN9_CHANGES
                    .iter()
                    .find(|(_, changed)| u32::from(*changed) == code)
                {
                    return Some(*byte);
                }
                let byte = u8::try_from(code).ok()?;
                (!LATIN9_CHANGES.iter().any(|(changed, _)| *changed == byte)).then_some(byte)
            }
            _ => u8::try_from(code).ok(),
        }
    }

    fn decoded_start(self, bytes: &[u8]) -> Decoded {
        match (bytes.first(), self) {
            (None, _) => Decoded::Incomplete,
            (Some(0), _) => Decoded::Invalid(1),
            (Some(_), Self::MultiByte(encoding)) => encoding.decode(bytes),
            (Some(&byte), _) => match self.decoded_byte(byte) {
                Some(first) => Decoded::Character {
                    first,
                    second: None,
                    width: 1,
                },
                None => Decoded::Unmapped(1),
            },
        }
    }

    /// Adds the characters of `bytes` to `text` and returns how many bytes they took: fewer
    /// than all when the last character is cut off.
    fn decode_whole_characters(self, bytes: &[u8], text: &mut String) -> SqlResult<usize> {
        let mut at = 0;
        while at < bytes.len() {
            match self.decoded_start(&bytes[at..]) {
                Decoded::Character { first, second, width } => {
                    text.push(first);
                    text.extend(second);
                    at += width;
                }
                Decoded::Incomplete => break,
                Decoded::Invalid(width) => return Err(invalid_sequence(self, &bytes[at..at + width])),
                Decoded::Unmapped(width) => {
                    return Err(no_equivalent(&bytes[at..at + width], self.name(), "UTF8"));
                }
            }
        }
        Ok(at)
    }

    /// `bytes` as text; a byte sequence the encoding does not have is `22021`, one without a
    /// character `22P05`.
    pub(crate) fn decode(self, bytes: &[u8]) -> SqlResult<String> {
        if self == Self::Utf8 {
            return match std::str::from_utf8(bytes) {
                Ok(text) if !text.contains('\0') => Ok(text.to_owned()),
                Ok(_) => Err(invalid_sequence(self, &[0])),
                Err(error) => {
                    let rest = &bytes[error.valid_up_to()..];
                    let width = error.error_len().unwrap_or(rest.len());
                    Err(invalid_sequence(self, &rest[..width]))
                }
            };
        }
        let mut text = String::with_capacity(bytes.len());
        let read = self.decode_whole_characters(bytes, &mut text)?;
        if read < bytes.len() {
            return Err(invalid_sequence(self, &bytes[read..]));
        }
        Ok(text)
    }

    fn decode_lossy(self, bytes: &[u8]) -> String {
        let mut text = String::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            at += match self.decoded_start(&bytes[at..]) {
                Decoded::Character { first, second, width } => {
                    text.push(first);
                    text.extend(second);
                    width
                }
                Decoded::Incomplete => {
                    text.push(char::REPLACEMENT_CHARACTER);
                    bytes.len() - at
                }
                Decoded::Invalid(_) if bytes[at] == 0 => {
                    text.push('\0');
                    1
                }
                Decoded::Invalid(_) => {
                    text.push(char::REPLACEMENT_CHARACTER);
                    1
                }
                Decoded::Unmapped(width) => {
                    text.push(char::REPLACEMENT_CHARACTER);
                    width
                }
            };
        }
        text
    }

    fn encode_or(
        self,
        text: &str,
        out: &mut Vec<u8>,
        missing: &mut dyn FnMut(char, &mut Vec<u8>) -> SqlResult<()>,
    ) -> SqlResult<()> {
        if self == Self::Utf8 {
            out.extend_from_slice(text.as_bytes());
            return Ok(());
        }
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            let written = match self {
                Self::MultiByte(encoding) => encoding.encode(character, characters.peek().copied(), out),
                _ => self.encoded_char(character).map(|byte| {
                    out.push(byte);
                    1
                }),
            };
            match written {
                Some(2) => {
                    characters.next();
                }
                Some(_) => {}
                None => missing(character, out)?,
            }
        }
        Ok(())
    }

    /// Adds `text` in the encoding to `out`; a character it has no code for is `22P05`.
    pub(crate) fn encode(self, text: &str, out: &mut Vec<u8>) -> SqlResult<()> {
        self.encode_or(text, out, &mut |character, _| {
            let mut buffer = [0u8; 4];
            Err(no_equivalent(character.encode_utf8(&mut buffer).as_bytes(), "UTF8", self.name()))
        })
    }
}

fn shown_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("0x{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn invalid_sequence(encoding: CopyEncoding, bytes: &[u8]) -> SqlError {
    SqlError::new(
        SqlState::CHARACTER_NOT_IN_REPERTOIRE,
        format!(
            "invalid byte sequence for encoding \"{}\": {}",
            encoding.name(),
            shown_bytes(bytes)
        ),
    )
}

fn no_equivalent(bytes: &[u8], from: &str, to: &str) -> SqlError {
    SqlError::new(
        SqlState::UNTRANSLATABLE_CHARACTER,
        format!(
            "character with byte sequence {} in encoding \"{from}\" has no equivalent in encoding \"{to}\"",
            shown_bytes(bytes)
        ),
    )
}

/// An encoding other than UTF-8 that a client speaks: a `client_encoding` of PostgreSQL's
/// protocol, a character set of MySQL's, a code page of SQL Server's or a character set Oracle's
/// packages name. Text the client sends is decoded to UTF-8 and text sent to it is encoded back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientEncoding(pub(super) CopyEncoding);

impl ClientEncoding {
    /// The encoding PostgreSQL names `name` (any case or spelling of its aliases);
    /// `None` for UTF-8, `SQL_ASCII` and every encoding EggDB does not speak on the wire.
    pub fn named(name: &str) -> Option<Self> {
        match CopyEncoding::named(name) {
            EncodingName::Supported(encoding) if encoding != CopyEncoding::Utf8 && !encoding.is_utf16() => {
                Some(Self(encoding))
            }
            _ => None,
        }
    }

    /// PostgreSQL's name of the encoding, such as `LATIN1` or `WIN1251`.
    pub fn name(self) -> &'static str {
        self.0.name()
    }

    pub(crate) fn copy_encoding(self) -> CopyEncoding {
        self.0
    }

    /// `bytes` the client sent, as UTF-8 text; a NUL, a broken or cut character and a code the
    /// encoding leaves undefined are errors.
    pub fn decode(self, bytes: &[u8]) -> SqlResult<String> {
        self.0.decode(bytes)
    }

    /// `bytes` as text, with U+FFFD for what the encoding has no character for.
    pub fn decode_lossy(self, bytes: &[u8]) -> String {
        self.0.decode_lossy(bytes)
    }

    /// `text` in the encoding; a character it has no code for is `22P05`, as PostgreSQL
    /// reports it.
    pub fn encode(self, text: &str) -> SqlResult<Vec<u8>> {
        let mut bytes = Vec::with_capacity(text.len());
        self.0.encode(text, &mut bytes)?;
        Ok(bytes)
    }

    /// `text` in the encoding with `?` for a character it has no code for, for messages,
    /// names and tags, which must reach the client whatever they hold.
    pub fn encode_lossy(self, text: &str) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(text.len());
        let _ = self.0.encode_or(text, &mut bytes, &mut |_, bytes| {
            bytes.push(b'?');
            Ok(())
        });
        bytes
    }
}

pub(crate) struct Transcoded<'c> {
    inner: &'c mut dyn CopyChannel,
    encoding: CopyEncoding,
    pending: Vec<u8>,
    little_endian: Option<bool>,
    input_ended: bool,
    written: Vec<u8>,
    wrote_any: bool,
}

impl<'c> Transcoded<'c> {
    pub(crate) fn new(inner: &'c mut dyn CopyChannel, encoding: CopyEncoding) -> Self {
        Self {
            inner,
            encoding,
            pending: Vec::new(),
            little_endian: match encoding {
                CopyEncoding::Utf16Be => Some(false),
                CopyEncoding::Utf16Le => Some(true),
                _ => None,
            },
            input_ended: false,
            written: Vec::new(),
            wrote_any: false,
        }
    }

    fn decode_pending(&mut self, data: &mut Vec<u8>, ended: bool) -> SqlResult<()> {
        if self.encoding.is_utf16() {
            return self.decode_utf16(data, ended);
        }
        let mut text = String::with_capacity(self.pending.len());
        let read = self.encoding.decode_whole_characters(&self.pending, &mut text)?;
        data.extend_from_slice(text.as_bytes());
        self.pending.drain(..read);
        if ended && !self.pending.is_empty() {
            return Err(invalid_sequence(self.encoding, &self.pending));
        }
        Ok(())
    }

    fn unit_at(&self, at: usize, little_endian: bool) -> Option<u16> {
        let pair = [*self.pending.get(at)?, *self.pending.get(at + 1)?];
        Some(if little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        })
    }

    fn decode_utf16(&mut self, data: &mut Vec<u8>, ended: bool) -> SqlResult<()> {
        let mut at = 0;
        let little_endian = match self.little_endian {
            Some(order) => order,
            None => {
                if self.pending.len() < 2 && !ended {
                    return Ok(());
                }
                let order = match self.pending.get(..2) {
                    Some([0xFE, 0xFF]) => {
                        at = 2;
                        false
                    }
                    Some([0xFF, 0xFE]) => {
                        at = 2;
                        true
                    }
                    _ => true,
                };
                self.little_endian = Some(order);
                order
            }
        };
        let mut buffer = [0u8; 4];
        while let Some(unit) = self.unit_at(at, little_endian) {
            let (character, width) = match unit {
                0 => return Err(invalid_sequence(self.encoding, &self.pending[at..at + 2])),
                0xD800..=0xDBFF => match self.unit_at(at + 2, little_endian) {
                    None if !ended => break,
                    Some(low @ 0xDC00..=0xDFFF) => {
                        let code = 0x10000
                            + ((u32::from(unit) - 0xD800) << 10)
                            + (u32::from(low) - 0xDC00);
                        (char::from_u32(code), 4)
                    }
                    _ => (None, 2),
                },
                0xDC00..=0xDFFF => (None, 2),
                unit => (char::from_u32(u32::from(unit)), 2),
            };
            let Some(character) = character else {
                let end = (at + 4).min(self.pending.len());
                return Err(invalid_sequence(self.encoding, &self.pending[at..end]));
            };
            at += width;
            data.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
        }
        self.pending.drain(..at);
        if ended && !self.pending.is_empty() {
            return Err(invalid_sequence(self.encoding, &self.pending));
        }
        Ok(())
    }

    fn encode(&mut self, data: &[u8]) -> SqlResult<()> {
        let text = std::str::from_utf8(data).map_err(|_| {
            SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a row of COPY data was not UTF-8 before its encoding",
            )
        })?;
        self.written.clear();
        if self.encoding == CopyEncoding::Utf16 && !self.wrote_any {
            self.push_utf16(UTF16_BYTE_ORDER_MARK);
        }
        self.wrote_any = true;
        if !self.encoding.is_utf16() {
            return self.encoding.encode(text, &mut self.written);
        }
        for character in text.chars() {
            self.push_utf16(character);
        }
        Ok(())
    }

    fn push_utf16(&mut self, character: char) {
        let mut units = [0u16; 2];
        let big_endian = self.encoding == CopyEncoding::Utf16Be;
        for unit in character.encode_utf16(&mut units) {
            let bytes = if big_endian {
                unit.to_be_bytes()
            } else {
                unit.to_le_bytes()
            };
            self.written.extend_from_slice(&bytes);
        }
    }
}

impl CopyChannel for Transcoded<'_> {
    fn start_copy_in(&mut self, start: &CopyStart) -> SqlResult<()> {
        self.inner.start_copy_in(start)
    }

    fn read_copy_data(&mut self, data: &mut Vec<u8>) -> SqlResult<bool> {
        let before = data.len();
        loop {
            if self.input_ended {
                return Ok(false);
            }
            if !self.inner.read_copy_data(&mut self.pending)? {
                self.input_ended = true;
                self.decode_pending(data, true)?;
                return Ok(data.len() > before);
            }
            self.decode_pending(data, false)?;
            if data.len() > before {
                return Ok(true);
            }
        }
    }

    fn abandon_copy_in(&mut self) {
        self.inner.abandon_copy_in();
    }

    fn start_copy_out(&mut self, start: &CopyStart) -> SqlResult<()> {
        self.inner.start_copy_out(start)
    }

    fn write_copy_data(&mut self, data: &[u8]) -> SqlResult<()> {
        self.encode(data)?;
        self.inner.write_copy_data(&self.written)
    }

    fn finish_copy_out(&mut self) -> SqlResult<()> {
        self.inner.finish_copy_out()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Pieces {
        pieces: Vec<Vec<u8>>,
        written: Vec<u8>,
    }

    impl CopyChannel for Pieces {
        fn start_copy_in(&mut self, _start: &CopyStart) -> SqlResult<()> {
            Ok(())
        }

        fn read_copy_data(&mut self, data: &mut Vec<u8>) -> SqlResult<bool> {
            if self.pieces.is_empty() {
                return Ok(false);
            }
            data.extend_from_slice(&self.pieces.remove(0));
            Ok(true)
        }

        fn start_copy_out(&mut self, _start: &CopyStart) -> SqlResult<()> {
            Ok(())
        }

        fn write_copy_data(&mut self, data: &[u8]) -> SqlResult<()> {
            self.written.extend_from_slice(data);
            Ok(())
        }

        fn finish_copy_out(&mut self) -> SqlResult<()> {
            Ok(())
        }
    }

    fn decoded(encoding: CopyEncoding, bytes: &[u8], piece: usize) -> SqlResult<String> {
        let mut inner = Pieces {
            pieces: bytes.chunks(piece.max(1)).map(<[u8]>::to_vec).collect(),
            ..Pieces::default()
        };
        let mut channel = Transcoded::new(&mut inner, encoding);
        let mut data = Vec::new();
        while channel.read_copy_data(&mut data)? {}
        Ok(String::from_utf8(data).unwrap())
    }

    fn encoded(encoding: CopyEncoding, rows: &[&str]) -> SqlResult<Vec<u8>> {
        let mut inner = Pieces::default();
        let mut channel = Transcoded::new(&mut inner, encoding);
        for row in rows {
            channel.write_copy_data(row.as_bytes())?;
        }
        Ok(inner.written)
    }

    fn supported(name: &str) -> CopyEncoding {
        match CopyEncoding::named(name) {
            EncodingName::Supported(encoding) => encoding,
            _ => panic!("{name} is not supported"),
        }
    }

    #[test]
    fn cyrillic_greek_and_central_european_tables_round_trip() {
        let win1251 = supported("WIN1251");
        assert_eq!(win1251.name(), "WIN1251");
        assert_eq!(decoded(win1251, b"\xcf\xf0\xe8\xe2\xe5\xf2\n", 3).unwrap(), "Привет\n");
        assert_eq!(encoded(win1251, &["Привет\n"]).unwrap(), b"\xcf\xf0\xe8\xe2\xe5\xf2\n");
        assert_eq!(decoded(supported("koi8-r"), b"\xf0\xd2\xc9\xd7\xc5\xd4", 1).unwrap(), "Привет");
        assert_eq!(decoded(supported("ISO-8859-5"), b"\xbf\xe0\xd8", 1).unwrap(), "При");
        assert_eq!(decoded(supported("cp866"), b"\x8f\xe0\xa8", 2).unwrap(), "При");
        assert_eq!(decoded(supported("ISO_8859_7"), b"\xe1\xe2", 1).unwrap(), "αβ");
        assert_eq!(encoded(supported("LATIN2"), &["Łódź"]).unwrap(), b"\xa3\xf3d\xbc");
        assert_eq!(supported("TCVN").name(), "WIN1258");
        assert!(decoded(win1251, b"\x98", 1).is_err());
        assert!(encoded(win1251, &["€\u{3042}"]).is_err());
    }

    #[test]
    fn single_byte_encodings_read_and_write_their_tables() {
        assert_eq!(
            decoded(CopyEncoding::Latin1, b"caf\xe9\t\x80\n", 1).unwrap(),
            "café\t\u{80}\n"
        );
        assert_eq!(
            decoded(CopyEncoding::Win1252, b"\x80 \x93q\x94 \x9f", 2).unwrap(),
            "€ \u{201C}q\u{201D} Ÿ"
        );
        assert_eq!(
            decoded(CopyEncoding::Latin9, b"\xa4\xbd\xe9", 1).unwrap(),
            "€œé"
        );
        let undefined = decoded(CopyEncoding::Win1252, b"a\x81", 1).unwrap_err();
        assert_eq!(undefined.state().code(), "22P05");
        assert_eq!(
            undefined.message(),
            "character with byte sequence 0x81 in encoding \"WIN1252\" has no equivalent in encoding \"UTF8\""
        );
        assert_eq!(
            decoded(CopyEncoding::Latin1, b"a\0b", 1)
                .unwrap_err()
                .state()
                .code(),
            "22021"
        );
        assert_eq!(
            encoded(CopyEncoding::Win1252, &["€ é\n"]).unwrap(),
            b"\x80 \xe9\n"
        );
        assert_eq!(encoded(CopyEncoding::Latin9, &["€\n"]).unwrap(), b"\xa4\n");
        let missing = encoded(CopyEncoding::Latin1, &["a€\n"]).unwrap_err();
        assert_eq!(missing.state().code(), "22P05");
        assert_eq!(
            missing.message(),
            "character with byte sequence 0xe2 0x82 0xac in encoding \"UTF8\" has no equivalent in encoding \"LATIN1\""
        );
        assert!(encoded(CopyEncoding::Latin9, &["\u{a4}"]).is_err());
        assert!(encoded(CopyEncoding::Win1252, &["\u{81}"]).is_err());
    }

    #[test]
    fn every_byte_of_a_single_byte_encoding_round_trips() {
        for encoding in [
            CopyEncoding::Latin1,
            CopyEncoding::Latin9,
            CopyEncoding::Win1252,
        ] {
            for byte in 1..=255u8 {
                if let Ok(text) = decoded(encoding, &[byte], 1) {
                    assert_eq!(encoded(encoding, &[&text]).unwrap(), [byte], "{byte}");
                }
            }
        }
    }

    #[test]
    fn utf16_reads_its_byte_order_mark_pairs_and_pieces_split_anywhere() {
        let text = "id\tnamé 😀\n";
        let little: Vec<u8> = std::iter::once(0xFEFFu16)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let big: Vec<u8> = std::iter::once(0xFEFFu16)
            .chain(text.encode_utf16())
            .flat_map(u16::to_be_bytes)
            .collect();
        for piece in 1..6 {
            assert_eq!(decoded(CopyEncoding::Utf16, &little, piece).unwrap(), text);
            assert_eq!(decoded(CopyEncoding::Utf16, &big, piece).unwrap(), text);
            assert_eq!(
                decoded(CopyEncoding::Utf16Le, &little[2..], piece).unwrap(),
                text
            );
        }
        assert_eq!(encoded(CopyEncoding::Utf16, &[text]).unwrap(), little);
        assert_eq!(encoded(CopyEncoding::Utf16Be, &[text]).unwrap(), big[2..]);
        for broken in [&[0x3D, 0xD8, b'a', 0][..], &[0x00, 0xDC], b"a", &[0, 0]] {
            assert_eq!(
                decoded(CopyEncoding::Utf16Le, broken, 1)
                    .unwrap_err()
                    .state()
                    .code(),
                "22021",
                "{broken:?}"
            );
        }
    }

    #[test]
    fn names_are_matched_as_postgresql_matches_them() {
        for (name, expected) in [
            ("UTF8", Some(CopyEncoding::Utf8)),
            ("utf-8", Some(CopyEncoding::Utf8)),
            ("Latin-1", Some(CopyEncoding::Latin1)),
            ("ISO_8859_1", Some(CopyEncoding::Latin1)),
            ("windows-1252", Some(CopyEncoding::Win1252)),
            ("LATIN9", Some(CopyEncoding::Latin9)),
            ("UTF-16LE", Some(CopyEncoding::Utf16Le)),
        ] {
            assert!(
                matches!(CopyEncoding::named(name), EncodingName::Supported(found) if Some(found) == expected),
                "{name}"
            );
        }
        assert!(matches!(
            CopyEncoding::named("MULE_INTERNAL"),
            EncodingName::NotSupported
        ));
        assert!(matches!(
            CopyEncoding::named("klingon"),
            EncodingName::Unknown
        ));
    }

    #[test]
    fn client_encodings_decode_and_encode_wire_text() {
        let latin1 = ClientEncoding::named("latin1").expect("LATIN1 is a client encoding");
        assert_eq!(latin1.name(), "LATIN1");
        assert!(ClientEncoding::named("UTF8").is_none());
        assert!(ClientEncoding::named("SQL_ASCII").is_none());
        assert!(ClientEncoding::named("utf16").is_none());
        assert_eq!(ClientEncoding::named("Shift_JIS").map(ClientEncoding::name), Some("SJIS"));
        assert_eq!(ClientEncoding::named("windows-949").map(ClientEncoding::name), Some("UHC"));
        assert_eq!(latin1.decode(b"caf\xe9").unwrap(), "café");
        assert_eq!(latin1.encode("café").unwrap(), b"caf\xe9");
        assert_eq!(latin1.encode("€").unwrap_err().state().code(), "22P05");
        assert_eq!(latin1.encode_lossy("a€b"), b"a?b");
        assert!(latin1.decode(b"a\0b").is_err());
        let win1251 = ClientEncoding::named("cp1251").expect("WIN1251 is a client encoding");
        assert_eq!(win1251.decode(b"\xcf\xf0\xe8").unwrap(), "При");
        assert!(win1251.decode(b"\x98").is_err());
    }

    #[test]
    fn east_asian_encodings_are_read_in_pieces_split_inside_a_character() {
        for (name, text, bytes) in [
            ("EUC_JP", "1\t日本ｱ\n", &b"1\t\xc6\xfc\xcb\xdc\x8e\xb1\n"[..]),
            ("SJIS", "表\t能\n", b"\x95\x5c\t\x94\x5c\n"),
            ("GB18030", "中😀\n", b"\xd6\xd0\x94\x39\xfc\x36\n"),
            ("EUC_JIS_2004", "か\u{309A}か\n", b"\xa4\xf7\xa4\xab\n"),
        ] {
            for piece in 1..6 {
                assert_eq!(decoded(supported(name), bytes, piece).unwrap(), text, "{name} {piece}");
            }
            assert_eq!(encoded(supported(name), &[text]).unwrap(), bytes, "{name}");
        }
        let cut = decoded(supported("EUC_KR"), b"a\xc7", 1).unwrap_err();
        assert_eq!(cut.state().code(), "22021");
        assert_eq!(cut.message(), "invalid byte sequence for encoding \"EUC_KR\": 0xc7");
        let missing = encoded(supported("EUC_CN"), &["國"]).unwrap_err();
        assert_eq!(missing.state().code(), "22P05");
    }

    #[test]
    fn lossy_conversions_mark_what_they_cannot_carry() {
        let gbk = ClientEncoding::named("GBK").expect("GBK is a client encoding");
        assert_eq!(gbk.encode_lossy("中é가"), b"\xd6\xd0\xa8\xa6?");
        assert_eq!(gbk.decode_lossy(b"\xd6\xd0\xffa\xd6"), "中\u{FFFD}a\u{FFFD}");
        assert!(gbk.decode(b"\xd6").is_err());
    }
}
