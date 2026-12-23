//! PostgreSQL's functions over encodings: `convert_from`, `convert_to`, `convert`,
//! `length(bytea, encoding)`, `pg_char_to_encoding`, `pg_encoding_to_char` and
//! `pg_encoding_max_length`, with PostgreSQL's encoding numbers.

use crate::copy::{CopyEncoding, EncodingName};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;

const NAMES_AND_LONGEST_CHARACTERS: [(&str, i32); 42] = [
    ("SQL_ASCII", 1),
    ("EUC_JP", 3),
    ("EUC_CN", 2),
    ("EUC_KR", 3),
    ("EUC_TW", 4),
    ("EUC_JIS_2004", 3),
    ("UTF8", 4),
    ("MULE_INTERNAL", 4),
    ("LATIN1", 1),
    ("LATIN2", 1),
    ("LATIN3", 1),
    ("LATIN4", 1),
    ("LATIN5", 1),
    ("LATIN6", 1),
    ("LATIN7", 1),
    ("LATIN8", 1),
    ("LATIN9", 1),
    ("LATIN10", 1),
    ("WIN1256", 1),
    ("WIN1258", 1),
    ("WIN866", 1),
    ("WIN874", 1),
    ("KOI8R", 1),
    ("WIN1251", 1),
    ("WIN1252", 1),
    ("ISO_8859_5", 1),
    ("ISO_8859_6", 1),
    ("ISO_8859_7", 1),
    ("ISO_8859_8", 1),
    ("WIN1250", 1),
    ("WIN1253", 1),
    ("WIN1254", 1),
    ("WIN1255", 1),
    ("WIN1257", 1),
    ("KOI8U", 1),
    ("SJIS", 2),
    ("BIG5", 2),
    ("GBK", 2),
    ("UHC", 2),
    ("GB18030", 4),
    ("JOHAB", 3),
    ("SHIFT_JIS_2004", 2),
];

const UNKNOWN_ENCODING: i32 = -1;

/// The name of PostgreSQL's encoding number `number`, empty when it has none.
pub(crate) fn name_of(number: i64) -> &'static str {
    usize::try_from(number)
        .ok()
        .and_then(|number| NAMES_AND_LONGEST_CHARACTERS.get(number))
        .map_or("", |(name, _)| name)
}

pub(crate) fn number_of(name: &str) -> i32 {
    let normalized: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
    let known = if normalized.eq_ignore_ascii_case("sqlascii") {
        "SQL_ASCII"
    } else if normalized.eq_ignore_ascii_case("muleinternal") {
        "MULE_INTERNAL"
    } else {
        match CopyEncoding::named(name) {
            EncodingName::Supported(encoding) => encoding.name(),
            EncodingName::NotSupported | EncodingName::Unknown => return UNKNOWN_ENCODING,
        }
    };
    NAMES_AND_LONGEST_CHARACTERS
        .iter()
        .position(|(name, _)| *name == known)
        .and_then(|number| i32::try_from(number).ok())
        .unwrap_or(UNKNOWN_ENCODING)
}

fn encoding(name: &str, side: &str) -> SqlResult<CopyEncoding> {
    match CopyEncoding::named(name) {
        EncodingName::Supported(encoding) if !encoding.is_utf16() => Ok(encoding),
        EncodingName::NotSupported => Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("default conversion function for encoding \"{name}\" to \"UTF8\" does not exist"),
        )),
        EncodingName::Supported(_) | EncodingName::Unknown => Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid {side} encoding name \"{name}\""),
        )),
    }
}

fn converted(bytes: &[u8], source: &str, destination: &str) -> SqlResult<Vec<u8>> {
    let source = encoding(source, "source")?;
    let destination = encoding(destination, "destination")?;
    let text = source.decode(bytes)?;
    let mut out = Vec::with_capacity(text.len());
    destination.encode(&text, &mut out)?;
    crate::bytea::check_size(out.len())?;
    Ok(out)
}

pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let arguments = match name {
        "convert_from" | "convert_to" => 2,
        "convert" => 3,
        "length" if values.len() == 2 => 2,
        "pg_char_to_encoding" | "pg_encoding_max_length" => 1,
        _ => return None,
    };
    if values.len() != arguments {
        return None;
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    let text = |at: usize| values.get(at).and_then(Value::to_text).unwrap_or_default();
    Some(match (name, values) {
        ("convert_from", [Value::Bytea(bytes), _]) => encoding(&text(1), "source")
            .and_then(|source| source.decode(bytes))
            .and_then(|decoded| crate::bytea::check_size(decoded.len()).map(|()| Value::Text(decoded))),
        ("convert_to", [_, _]) => encoding(&text(1), "destination").and_then(|destination| {
            let mut out = Vec::new();
            destination.encode(&text(0), &mut out)?;
            crate::bytea::check_size(out.len())?;
            Ok(Value::Bytea(out))
        }),
        ("convert", [Value::Bytea(bytes), _, _]) => converted(bytes, &text(1), &text(2)).map(Value::Bytea),
        ("length", [Value::Bytea(bytes), _]) => encoding(&text(1), "source")
            .and_then(|source| source.decode(bytes))
            .map(|decoded| Value::Integer(i32::try_from(decoded.chars().count()).unwrap_or(i32::MAX))),
        ("pg_char_to_encoding", [_]) => Ok(Value::Integer(number_of(&text(0)))),
        ("pg_encoding_max_length", [number]) => Ok(number
            .as_integer()
            .and_then(|number| usize::try_from(number).ok())
            .and_then(|number| NAMES_AND_LONGEST_CHARACTERS.get(number))
            .map_or(Value::Null, |(_, longest)| Value::Integer(*longest))),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::Session;
    use crate::memory_store::MemoryStore;
    use crate::tests::render;

    fn answer(session: &mut Session<'_>, sql: &str) -> Result<String, String> {
        let mut outputs = Vec::new();
        session
            .execute(sql, &mut |result| outputs.push(render(&result)))
            .map_err(|error| error.state().code().to_owned())?;
        Ok(outputs.pop().unwrap_or_default())
    }

    #[test]
    fn text_is_converted_between_encodings_and_their_names_and_numbers_are_known() {
        let store = MemoryStore::default();
        let mut session = Session::new(&store);
        for (sql, expected) in [
            ("SELECT encode(convert_to('日本', 'EUC_JP'), 'hex') AS v", "v\nc6fccbdc\nSELECT 1"),
            ("SELECT convert_from('\\xd6d0'::bytea, 'GBK') AS v", "v\n中\nSELECT 1"),
            ("SELECT encode(convert('\\x93fa'::bytea, 'SJIS', 'UTF8'), 'hex') AS v", "v\ne697a5\nSELECT 1"),
            ("SELECT length('\\xc7d1b1b9'::bytea, 'EUC_KR') AS v", "v\n2\nSELECT 1"),
            ("SELECT convert_from(convert_to('é', 'UTF8'), 'utf-8') AS v", "v\né\nSELECT 1"),
            ("SELECT pg_char_to_encoding('Shift_JIS') AS v", "v\n35\nSELECT 1"),
            ("SELECT pg_char_to_encoding('klingon') AS v", "v\n-1\nSELECT 1"),
            ("SELECT pg_encoding_to_char(39) AS v", "v\nGB18030\nSELECT 1"),
            ("SELECT pg_encoding_max_length(4) AS v", "v\n4\nSELECT 1"),
            ("SELECT convert_to(NULL, 'UTF8') IS NULL AS v", "v\nt\nSELECT 1"),
        ] {
            assert_eq!(answer(&mut session, sql).as_deref(), Ok(expected), "{sql}");
        }
        assert_eq!(answer(&mut session, "SET client_encoding = 'BIG5'").as_deref(), Ok("SET"));
        assert_eq!(
            answer(&mut session, "SELECT pg_client_encoding()").as_deref(),
            Ok("pg_client_encoding\nBIG5\nSELECT 1")
        );
        for (sql, state) in [
            ("SELECT convert_from('\\xff'::bytea, 'UTF8')", "22021"),
            ("SELECT convert_from('\\xc7'::bytea, 'EUC_KR')", "22021"),
            ("SELECT convert_to('é', 'SJIS')", "22P05"),
            ("SELECT convert_to('a', 'klingon')", "22023"),
            ("SELECT convert_from('a'::bytea, 'MULE_INTERNAL')", "42883"),
        ] {
            assert_eq!(answer(&mut session, sql).unwrap_err(), state, "{sql}");
        }
    }
}
