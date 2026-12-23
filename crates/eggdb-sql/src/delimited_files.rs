//! Files a foreign table reads (#360): text and CSV as `COPY` reads them, with file_fdw's options.

use crate::copy::format::{FieldKind, Fields, Input, Layout, MAX_RECORD_BYTES, RecordReader, utf8_text};
use crate::copy::{CopyChannel, CopyColumns, CopyFormat, CopyHeader, CopyOnError, CopyOptions, CopyStart, transcoded_channel};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign_tables::{Options, options_from};
use crate::json::Json;
use crate::string_functions::quote_literal;
use crate::types::{Conversion, SqlType, convert, parse_input};

const PIECE_BYTES: usize = 1 << 16;
const COLUMN_LISTS: [&str; 2] = ["force_not_null", "force_null"];

struct FileChannel<'f> {
    file: &'f mut dyn std::io::Read,
    piece: Vec<u8>,
}

fn only_reads() -> SqlError {
    SqlError::new(SqlState::INTERNAL_ERROR, "a foreign table's file is only read")
}

impl CopyChannel for FileChannel<'_> {
    fn start_copy_in(&mut self, _: &CopyStart) -> SqlResult<()> {
        Ok(())
    }

    fn read_copy_data(&mut self, data: &mut Vec<u8>) -> SqlResult<bool> {
        let read = self
            .file
            .read(&mut self.piece)
            .map_err(|error| SqlError::new(SqlState::FDW_ERROR, format!("could not read from file: {error}")))?;
        data.extend_from_slice(self.piece.get(..read).unwrap_or_default());
        Ok(read > 0)
    }

    fn start_copy_out(&mut self, _: &CopyStart) -> SqlResult<()> {
        Err(only_reads())
    }

    fn write_copy_data(&mut self, _: &[u8]) -> SqlResult<()> {
        Err(only_reads())
    }

    fn finish_copy_out(&mut self) -> SqlResult<()> {
        Err(only_reads())
    }
}

fn copy_options(options: &[(String, String)]) -> SqlResult<CopyOptions> {
    let written: Vec<String> = options
        .iter()
        .map(|(name, value)| {
            let name = crate::schema::quoted(name);
            if COLUMN_LISTS.contains(&name.as_str()) {
                format!("{name} ({value})")
            } else {
                format!("{name} {}", quote_literal(value))
            }
        })
        .collect();
    let text = if written.is_empty() {
        "COPY file FROM STDIN".to_owned()
    } else {
        format!("COPY file FROM STDIN WITH ({})", written.join(", "))
    };
    let tokens = crate::lexer::tokenize(&text)?;
    let mut parser = crate::parser::Parser::new(&text, &tokens);
    match parser.statement()? {
        crate::ast::Statement::Copy(copy) => Ok(copy.options),
        _ => Err(SqlError::new(SqlState::INTERNAL_ERROR, "the options did not make a COPY")),
    }
}

/// Checks the options of a foreign table over a file.
pub(crate) fn check_options(options: &[(String, String)]) -> SqlResult<()> {
    let written: Options = options.iter().filter(|(name, _)| name != "filename").cloned().collect();
    if copy_options(&written)?.format == CopyFormat::Binary {
        return Err(SqlError::not_supported("a foreign table over a file in the binary format is not supported"));
    }
    Ok(())
}

fn forced(columns: &CopyColumns, names: &[String]) -> Vec<bool> {
    match columns {
        CopyColumns::None => vec![false; names.len()],
        CopyColumns::All => vec![true; names.len()],
        CopyColumns::Named(given) => names.iter().map(|name| given.iter().any(|given| given.text == *name)).collect(),
    }
}

struct FileColumns {
    names: Vec<String>,
    types: Vec<SqlType>,
}

fn described(query: &str) -> SqlResult<(FileColumns, CopyOptions)> {
    let damaged = || SqlError::new(SqlState::FDW_ERROR, "a file's columns and options are not readable");
    let document = crate::json::parse_document(query).map_err(|_| damaged())?;
    let Json::Object(members) = document.value else {
        return Err(damaged());
    };
    let part = |name: &str| -> SqlResult<Options> {
        let node = members.iter().find(|(key, _)| key == name).map(|(_, node)| node).ok_or_else(damaged)?;
        Ok(options_from(query.get(node.start..node.end).ok_or_else(damaged)?))
    };
    let columns = part("columns")?;
    let types = columns
        .iter()
        .map(|(_, type_text)| crate::type_functions::written_type(type_text))
        .collect::<SqlResult<Vec<SqlType>>>()?;
    let names = columns.into_iter().map(|(name, _)| name).collect();
    Ok((FileColumns { names, types }, copy_options(&part("options")?)?))
}

fn fits(text: &str, sql_type: SqlType) -> bool {
    parse_input(text, sql_type).and_then(|value| convert(value, sql_type, Conversion::Assignment)).is_ok()
}

fn rows(file: &mut dyn std::io::Read, query: &str, row: &mut dyn FnMut(String) -> Result<(), String>) -> SqlResult<()> {
    let (columns, options) = described(query)?;
    let layout = Layout::of(&options);
    let force_not_null = forced(&options.force_not_null, &columns.names);
    let force_null = forced(&options.force_null, &columns.names);
    let mut channel = FileChannel { file, piece: vec![0; PIECE_BYTES] };
    let mut transcoded = transcoded_channel(&mut channel, &options);
    let mut reader = RecordReader::new(Input::Channel(&mut *transcoded), &layout, MAX_RECORD_BYTES);
    let mut fields = Fields::default();
    let mut skipped = 0u64;
    let mut at_header = options.header != CopyHeader::Absent;
    while let Some(range) = reader.next_record()? {
        let line = reader.line();
        let bad = |message: String| SqlError::new(SqlState::BAD_COPY_FILE_FORMAT, format!("line {line}: {message}"));
        let record = reader.bytes(range);
        fields.split(record, &layout, &force_not_null, &force_null)?;
        if at_header {
            at_header = false;
            if options.header == CopyHeader::Match {
                let mut named = Vec::with_capacity(fields.fields.len());
                for field in &fields.fields {
                    named.push(utf8_text(fields.value(field))?);
                }
                if named != columns.names {
                    return Err(bad("the header's names are not the table's columns".to_owned()));
                }
            }
            continue;
        }
        if let Some(missing) = columns.names.get(fields.fields.len()) {
            return Err(bad(format!("missing data for column \"{missing}\"")));
        }
        if fields.fields.len() > columns.names.len() {
            return Err(bad("extra data after last expected column".to_owned()));
        }
        let mut object = String::from("{");
        let mut is_whole = true;
        for ((field, name), sql_type) in fields.fields.iter().zip(&columns.names).zip(&columns.types) {
            if object.len() > 1 {
                object.push(',');
            }
            crate::json::write_string(name, &mut object);
            object.push(':');
            if field.kind != FieldKind::Value {
                object.push_str("null");
                continue;
            }
            let text = utf8_text(fields.value(field))?;
            is_whole &= options.on_error == CopyOnError::Stop || fits(text, *sql_type);
            if sql_type.is_json() {
                object.push_str(text);
            } else {
                crate::json::write_string(text, &mut object);
            }
        }
        if !is_whole {
            skipped += 1;
            if let Some(limit) = options.reject_limit
                && skipped > limit
            {
                return Err(SqlError::new(
                    SqlState::BAD_COPY_FILE_FORMAT,
                    format!("skipped more than REJECT_LIMIT ({limit}) rows due to data type incompatibility"),
                ));
            }
            continue;
        }
        object.push('}');
        row(object).map_err(|message| SqlError::new(SqlState::FDW_ERROR, message))?;
    }
    Ok(())
}

/// Reads `file` as the foreign table that wrote `query` describes it, and gives `row` each row
/// as the text of a JSON object.
///
/// # Errors
///
/// What is wrong with the file, or `row`'s own error.
pub fn read_delimited_rows(
    file: &mut dyn std::io::Read,
    query: &str,
    row: &mut dyn FnMut(String) -> Result<(), String>,
) -> Result<(), String> {
    rows(file, query, row).map_err(|error| error.message().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(content: &str, query: &str) -> Result<Vec<String>, String> {
        let mut found = Vec::new();
        read_delimited_rows(&mut content.as_bytes(), query, &mut |row| {
            found.push(row);
            Ok(())
        })?;
        Ok(found)
    }

    #[test]
    fn a_file_is_read_with_the_options_copy_takes() {
        let csv = r#"{"columns":{"id":"integer","name":"text"},"options":{"format":"csv","header":"true","delimiter":";","null":"-"}}"#;
        assert_eq!(
            read("id;name\n1;\"a;b\"\n2;-\n", csv).unwrap(),
            [r#"{"id":"1","name":"a;b"}"#, r#"{"id":"2","name":null}"#]
        );
        let text = r#"{"columns":{"id":"integer","doc":"jsonb"},"options":{}}"#;
        assert_eq!(read("7\t{\"a\": 1}\n\\N\t\\N\n", text).unwrap(), [r#"{"id":"7","doc":{"a": 1}}"#, r#"{"id":null,"doc":null}"#]);
        assert!(read("1\n", text).unwrap_err().contains("missing data for column \"doc\""));
        assert!(read("1\t2\t3\n", text).unwrap_err().contains("extra data"));
    }

    #[test]
    fn rows_of_the_wrong_type_are_skipped_up_to_the_limit() {
        let query = r#"{"columns":{"id":"integer"},"options":{"format":"csv","on_error":"ignore","reject_limit":"1"}}"#;
        assert_eq!(read("1\nx\n3\n", query).unwrap(), [r#"{"id":"1"}"#, r#"{"id":"3"}"#]);
        assert!(read("x\ny\n", query).unwrap_err().contains("REJECT_LIMIT (1)"));
    }
}
