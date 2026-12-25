//! The ways the `sqlite3` shell prints results (`.mode`), as its documentation shows them:
//! `list`, `csv`, `column`, `box`, `json`, `insert` and the others, with `.headers`,
//! `.separator`, `.nullvalue` and `.width`.

use crate::cli::render::json_string;
use eggdb_sql::{Dialect, QueryResult, Value};

const LEAST_LINE_NAME: usize = 5;
const FIRST_PLAIN_BYTE: u8 = 33;
const LAST_PLAIN_BYTE: u8 = 126;

/// One of the `sqlite3` shell's output modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputMode {
    Ascii,
    Box,
    Column,
    Csv,
    Html,
    Insert,
    Json,
    Line,
    List,
    Markdown,
    Off,
    Quote,
    Table,
    Tabs,
    Tcl,
}

impl OutputMode {
    pub(super) const ALL: [Self; 15] = [
        Self::Ascii,
        Self::Box,
        Self::Column,
        Self::Csv,
        Self::Html,
        Self::Insert,
        Self::Json,
        Self::Line,
        Self::List,
        Self::Markdown,
        Self::Off,
        Self::Quote,
        Self::Table,
        Self::Tabs,
        Self::Tcl,
    ];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ascii => "ascii",
            Self::Box => "box",
            Self::Column => "column",
            Self::Csv => "csv",
            Self::Html => "html",
            Self::Insert => "insert",
            Self::Json => "json",
            Self::Line => "line",
            Self::List => "list",
            Self::Markdown => "markdown",
            Self::Off => "off",
            Self::Quote => "quote",
            Self::Table => "table",
            Self::Tabs => "tabs",
            Self::Tcl => "tcl",
        }
    }

    /// The mode `name` names: a whole name, `columns` and `lines`, or the start of one name only.
    pub(super) fn named(name: &str) -> Option<Self> {
        let name = match name {
            "columns" => "column",
            "lines" => "line",
            other => other,
        };
        if let Some(exact) = Self::ALL.into_iter().find(|mode| mode.name() == name) {
            return Some(exact);
        }
        let mut started = Self::ALL
            .into_iter()
            .filter(|mode| !name.is_empty() && mode.name().starts_with(name));
        started.next().filter(|_| started.next().is_none())
    }

    fn separators(self) -> Option<(&'static str, &'static str)> {
        Some(match self {
            Self::Ascii => ("\u{1f}", "\u{1e}"),
            Self::Csv => (",", "\r\n"),
            Self::List => ("|", "\n"),
            Self::Quote => (",", "\n"),
            Self::Tabs => ("\t", "\n"),
            Self::Tcl => (" ", "\n"),
            _ => return None,
        })
    }

    fn lines_up(self) -> bool {
        matches!(
            self,
            Self::Box | Self::Column | Self::Markdown | Self::Table
        )
    }
}

/// How control characters in a value are shown where they could change the screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ControlEscape {
    #[default]
    Caret,
    Symbol,
    Off,
}

impl ControlEscape {
    fn shown(self, text: String) -> String {
        let is_control =
            |c: char| (c as u32) < 32 && !matches!(c, '\t' | '\n' | '\r') || c == '\u{7f}';
        if self == Self::Off || !text.contains(is_control) {
            return text;
        }
        text.chars()
            .flat_map(|c| {
                let code = c as u32;
                let picture = if code == 127 { 0x2421 } else { 0x2400 + code };
                match self {
                    _ if !is_control(c) => vec![c],
                    Self::Caret => vec!['^', char::from_u32(code ^ 64).unwrap_or('?')],
                    _ => vec![char::from_u32(picture).unwrap_or('?')],
                }
            })
            .collect()
    }
}

/// A mode with the settings it prints with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResultStyle {
    pub(super) mode: OutputMode,
    pub(super) headers: Option<bool>,
    pub(super) column_separator: String,
    pub(super) row_separator: String,
    pub(super) null_text: String,
    pub(super) widths: Vec<i64>,
    pub(super) insert_table: String,
    pub(super) wrap: Option<usize>,
    pub(super) by_word: bool,
    pub(super) quoted: bool,
    pub(super) escape: ControlEscape,
}

impl Default for ResultStyle {
    fn default() -> Self {
        Self {
            mode: OutputMode::List,
            headers: None,
            column_separator: "|".to_owned(),
            row_separator: "\n".to_owned(),
            null_text: String::new(),
            widths: Vec::new(),
            insert_table: "table".to_owned(),
            wrap: None,
            by_word: false,
            quoted: false,
            escape: ControlEscape::default(),
        }
    }
}

impl ResultStyle {
    /// Changes the mode, with the separators the mode starts with.
    pub(super) fn choose(&mut self, mode: OutputMode) {
        self.mode = mode;
        if let Some((column, row)) = mode.separators() {
            self.column_separator = column.to_owned();
            self.row_separator = row.to_owned();
        }
    }

    pub(super) fn shows_headers(&self) -> bool {
        self.headers.unwrap_or_else(|| self.mode.lines_up())
    }

    /// The text the shell prints for `result`: nothing for a statement without a result.
    pub(super) fn text_of(&self, result: &QueryResult, dialect: Dialect) -> String {
        let Some(columns) = &result.columns else {
            return String::new();
        };
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        if result.rows.is_empty() {
            return String::new();
        }
        let plain = |value: &Value| self.plain(value, dialect);
        match self.mode {
            OutputMode::Off => String::new(),
            OutputMode::Json => json_rows(&names, &result.rows, dialect),
            OutputMode::Ascii | OutputMode::List | OutputMode::Tabs => {
                self.separated(&names, &result.rows, |name| name.to_owned(), plain)
            }
            OutputMode::Csv => self.separated(
                &names,
                &result.rows,
                |name| self.csv_field(name),
                |value| match value {
                    Value::Null => self.null_text.clone(),
                    value => self.csv_field(&plain(value)),
                },
            ),
            OutputMode::Quote => self.separated(
                &names,
                &result.rows,
                |name| text_literal(name),
                |value| literal(value, dialect),
            ),
            OutputMode::Tcl => self.separated(&names, &result.rows, c_quoted, |value| {
                c_quoted(&plain(value))
            }),
            OutputMode::Insert => self.inserts(&names, &result.rows, dialect),
            OutputMode::Html => {
                let mut text = String::new();
                if self.shows_headers() {
                    text.push_str(&html_row("TH", names.iter().map(|name| (*name).to_owned())));
                }
                for row in &result.rows {
                    text.push_str(&html_row("TD", row.iter().map(plain)));
                }
                text
            }
            OutputMode::Line => {
                let width = names
                    .iter()
                    .map(|name| name.chars().count())
                    .max()
                    .unwrap_or(0)
                    .max(LEAST_LINE_NAME);
                let records: Vec<String> = result
                    .rows
                    .iter()
                    .map(|row| {
                        names
                            .iter()
                            .zip(row)
                            .map(|(name, value)| format!("{name:>width$} = {}\n", plain(value)))
                            .collect()
                    })
                    .collect();
                records.join("\n")
            }
            OutputMode::Box | OutputMode::Column | OutputMode::Markdown | OutputMode::Table => {
                let rows: Vec<Vec<String>> = result
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|value| {
                                if self.quoted {
                                    literal(value, dialect)
                                } else {
                                    plain(value)
                                }
                            })
                            .collect()
                    })
                    .collect();
                self.lined_up(&names, &rows)
            }
        }
    }

    fn plain(&self, value: &Value, dialect: Dialect) -> String {
        let text = match value {
            Value::Null => return self.null_text.clone(),
            Value::Bytea(bytes) if dialect == Dialect::Sqlite => {
                let text = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
                String::from_utf8_lossy(text).into_owned()
            }
            value => dialect
                .value_text(value)
                .unwrap_or_else(|| self.null_text.clone()),
        };
        match self.mode {
            OutputMode::Ascii | OutputMode::Csv | OutputMode::Html | OutputMode::Tcl => text,
            _ => self.escape.shown(text),
        }
    }

    fn separated(
        &self,
        names: &[&str],
        rows: &[Vec<Value>],
        header: impl Fn(&str) -> String,
        cell: impl Fn(&Value) -> String,
    ) -> String {
        let mut text = String::new();
        if self.shows_headers() {
            let shown: Vec<String> = names.iter().map(|name| header(name)).collect();
            text.push_str(&shown.join(&self.column_separator));
            text.push_str(&self.row_separator);
        }
        for row in rows {
            let shown: Vec<String> = row.iter().map(&cell).collect();
            text.push_str(&shown.join(&self.column_separator));
            text.push_str(&self.row_separator);
        }
        text
    }

    fn csv_field(&self, text: &str) -> String {
        let plain = !text.is_empty()
            && !text.contains(self.column_separator.as_str())
            && text.bytes().all(|byte| {
                (FIRST_PLAIN_BYTE..=LAST_PLAIN_BYTE).contains(&byte)
                    && !matches!(byte, b'"' | b'\'')
            });
        if plain {
            text.to_owned()
        } else {
            format!("\"{}\"", text.replace('"', "\"\""))
        }
    }

    fn inserts(&self, names: &[&str], rows: &[Vec<Value>], dialect: Dialect) -> String {
        let target = super::sqlite_tools::sqlite_name(&self.insert_table);
        let columns = if self.shows_headers() {
            let names: Vec<String> = names
                .iter()
                .map(|name| super::sqlite_tools::sqlite_name(name))
                .collect();
            format!("({})", names.join(","))
        } else {
            String::new()
        };
        rows.iter()
            .map(|row| {
                let values: Vec<String> = row.iter().map(|value| literal(value, dialect)).collect();
                format!(
                    "INSERT INTO {target}{columns} VALUES({});\n",
                    values.join(",")
                )
            })
            .collect()
    }

    fn lined_up(&self, names: &[&str], rows: &[Vec<String>]) -> String {
        let asked = |column: usize| self.widths.get(column).copied().unwrap_or(0);
        let folded = |column: usize, text: &str| -> Vec<String> {
            let limit = match usize::try_from(asked(column).unsigned_abs()) {
                Ok(0) | Err(_) => self.wrap,
                Ok(width) => Some(width),
            };
            text.split('\n')
                .flat_map(|line| wrapped(line.trim_end_matches('\r'), limit, self.by_word))
                .collect()
        };
        let headers: Vec<Vec<String>> = names
            .iter()
            .enumerate()
            .map(|(column, name)| folded(column, name))
            .collect();
        let cells: Vec<Vec<Vec<String>>> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .enumerate()
                    .map(|(column, text)| folded(column, text))
                    .collect()
            })
            .collect();
        let widths: Vec<usize> = (0..names.len())
            .map(|column| {
                let shown = cells
                    .iter()
                    .filter_map(|row| row.get(column))
                    .chain(self.shows_headers().then(|| &headers[column]))
                    .flatten()
                    .map(|line| line.chars().count())
                    .max()
                    .unwrap_or(0);
                shown.max(usize::try_from(asked(column).unsigned_abs()).unwrap_or(0))
            })
            .collect();
        let frame = Frame::of(self.mode);
        let mut text = frame.rule(&frame.top, &widths);
        if self.shows_headers() {
            let height = headers.iter().map(Vec::len).max().unwrap_or(1);
            for line in 0..height {
                let shown: Vec<String> = headers
                    .iter()
                    .zip(&widths)
                    .map(|(lines, width)| {
                        let name = lines.get(line).map_or("", String::as_str);
                        if frame.centers_headers {
                            centered(name, *width)
                        } else {
                            padded(name, *width, false)
                        }
                    })
                    .collect();
                text.push_str(&frame.line(&shown));
            }
            text.push_str(&frame.rule(&frame.middle, &widths));
        }
        for row in &cells {
            let height = row.iter().map(Vec::len).max().unwrap_or(1);
            for line in 0..height {
                let shown: Vec<String> = row
                    .iter()
                    .zip(&widths)
                    .enumerate()
                    .map(|(column, (lines, width))| {
                        let part = lines.get(line).map_or("", String::as_str);
                        padded(part, *width, asked(column) < 0)
                    })
                    .collect();
                text.push_str(&frame.line(&shown));
            }
        }
        text.push_str(&frame.rule(&frame.bottom, &widths));
        text
    }
}

struct Rule {
    left: &'static str,
    fill: &'static str,
    cross: &'static str,
    right: &'static str,
}

struct Frame {
    left: &'static str,
    between: &'static str,
    right: &'static str,
    top: Option<Rule>,
    middle: Option<Rule>,
    bottom: Option<Rule>,
    margin: usize,
    centers_headers: bool,
}

impl Frame {
    fn of(mode: OutputMode) -> Self {
        let rule = |left, fill, cross, right| {
            Some(Rule {
                left,
                fill,
                cross,
                right,
            })
        };
        match mode {
            OutputMode::Box => Self {
                left: "│ ",
                between: " │ ",
                right: " │",
                top: rule("┌", "─", "┬", "┐"),
                middle: rule("├", "─", "┼", "┤"),
                bottom: rule("└", "─", "┴", "┘"),
                margin: 2,
                centers_headers: true,
            },
            OutputMode::Table => Self {
                left: "| ",
                between: " | ",
                right: " |",
                top: rule("+", "-", "+", "+"),
                middle: rule("+", "-", "+", "+"),
                bottom: rule("+", "-", "+", "+"),
                margin: 2,
                centers_headers: true,
            },
            OutputMode::Markdown => Self {
                left: "| ",
                between: " | ",
                right: " |",
                top: None,
                middle: rule("|", "-", "|", "|"),
                bottom: None,
                margin: 2,
                centers_headers: true,
            },
            _ => Self {
                left: "",
                between: "  ",
                right: "",
                top: None,
                middle: rule("", "-", "  ", ""),
                bottom: None,
                margin: 0,
                centers_headers: false,
            },
        }
    }

    fn rule(&self, rule: &Option<Rule>, widths: &[usize]) -> String {
        let Some(rule) = rule else {
            return String::new();
        };
        let parts: Vec<String> = widths
            .iter()
            .map(|width| rule.fill.repeat(width + self.margin))
            .collect();
        format!("{}{}{}\n", rule.left, parts.join(rule.cross), rule.right)
    }

    fn line(&self, cells: &[String]) -> String {
        format!("{}{}{}\n", self.left, cells.join(self.between), self.right)
    }
}

fn padded(text: &str, width: usize, right: bool) -> String {
    let fill = " ".repeat(width.saturating_sub(text.chars().count()));
    if right {
        format!("{fill}{text}")
    } else {
        format!("{text}{fill}")
    }
}

fn centered(text: &str, width: usize) -> String {
    let fill = width.saturating_sub(text.chars().count());
    let left = fill / 2;
    format!("{}{text}{}", " ".repeat(left), " ".repeat(fill - left))
}

fn wrapped(line: &str, limit: Option<usize>, by_word: bool) -> Vec<String> {
    let Some(limit) = limit.filter(|limit| *limit > 0) else {
        return vec![line.to_owned()];
    };
    let mut rest: Vec<char> = line.chars().collect();
    let mut lines = Vec::new();
    while rest.len() > limit {
        let cut = if by_word {
            rest[..=limit]
                .iter()
                .rposition(|character| character.is_whitespace())
                .filter(|at| *at > 0)
                .unwrap_or(limit)
        } else {
            limit
        };
        let tail = rest.split_off(cut);
        lines.push(rest.into_iter().collect());
        rest = if by_word {
            tail.into_iter()
                .skip_while(|character| character.is_whitespace())
                .collect()
        } else {
            tail
        };
    }
    if !rest.is_empty() || lines.is_empty() {
        lines.push(rest.into_iter().collect());
    }
    lines
}

fn text_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `value` as the literal that makes it again in SQL.
pub(super) fn literal(value: &Value, dialect: Dialect) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Bytea(bytes) => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
            if dialect == Dialect::PostgreSql {
                format!("'\\x{digits}'")
            } else {
                format!("X'{digits}'")
            }
        }
        Value::SmallInt(_)
        | Value::Integer(_)
        | Value::BigInt(_)
        | Value::Numeric(_)
        | Value::Oid(_) => value.to_text().unwrap_or_default(),
        Value::Boolean(flag) if dialect == Dialect::Sqlite => i32::from(*flag).to_string(),
        Value::Boolean(flag) => if *flag { "TRUE" } else { "FALSE" }.to_owned(),
        Value::Real(number) => real_literal(f64::from(*number), value, dialect),
        Value::Double(number) => real_literal(*number, value, dialect),
        value => text_literal(&dialect.value_text(value).unwrap_or_default()),
    }
}

fn real_literal(number: f64, value: &Value, dialect: Dialect) -> String {
    if number.is_nan() {
        "NULL".to_owned()
    } else if number.is_infinite() {
        if number > 0.0 {
            "9.0e+999"
        } else {
            "-9.0e+999"
        }
        .to_owned()
    } else {
        dialect.value_text(value).unwrap_or_default()
    }
}

fn json_value(value: &Value, dialect: Dialect) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bytea(bytes) => json_string(
            &bytes
                .iter()
                .map(|byte| char::from(*byte))
                .collect::<String>(),
        ),
        Value::Boolean(flag) if dialect != Dialect::Sqlite => flag.to_string(),
        Value::Json(text) | Value::Jsonb(text) if dialect != Dialect::Sqlite => text.clone(),
        Value::Boolean(_)
        | Value::SmallInt(_)
        | Value::Integer(_)
        | Value::BigInt(_)
        | Value::Numeric(_)
        | Value::Oid(_)
        | Value::Real(_)
        | Value::Double(_) => literal(value, dialect),
        value => json_string(&dialect.value_text(value).unwrap_or_default()),
    }
}

fn json_rows(names: &[&str], rows: &[Vec<Value>], dialect: Dialect) -> String {
    let objects: Vec<String> = rows
        .iter()
        .map(|row| {
            let members: Vec<String> = names
                .iter()
                .zip(row)
                .map(|(name, value)| {
                    let value = json_value(value, dialect);
                    let value = if value == "NULL" { "null" } else { &value };
                    format!("{}:{value}", json_string(name))
                })
                .collect();
            format!("{{{}}}", members.join(","))
        })
        .collect();
    format!("[{}]\n", objects.join(",\n"))
}

/// `text` between double quotes with C's escapes.
pub(super) fn c_quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other if (other as u32) < 32 || other as u32 == 127 => {
                out.push_str(&format!("\\{:03o}", other as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// `text` with C's escapes read: `\t`, `\n`, `\r`, `\\`, `\"` and three octal digits.
pub(super) fn c_unescaped(text: &str) -> String {
    let mut out = String::new();
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match characters.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(first @ '0'..='7') => {
                let mut code = first as u32 - '0' as u32;
                for _ in 0..2 {
                    match characters.peek().and_then(|digit| digit.to_digit(8)) {
                        Some(digit) => {
                            code = code * 8 + digit;
                            characters.next();
                        }
                        None => break,
                    }
                }
                out.push(char::from(u8::try_from(code).unwrap_or(b'?')));
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn html_row(cell: &str, texts: impl Iterator<Item = String>) -> String {
    let cells: Vec<String> = texts
        .map(|text| {
            let shown = text
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#39;");
            format!("<{cell}>{shown}</{cell}>\n")
        })
        .collect();
    format!("<TR>{}</TR>\n", cells.concat())
}

#[cfg(test)]
mod tests {
    use super::{OutputMode, ResultStyle, c_unescaped, wrapped};
    use eggdb::Database;
    use eggdb_sql::{Dialect, QueryResult};

    fn shown(mode: OutputMode, sql: &str) -> String {
        shown_with(mode, sql, |_| {})
    }

    fn shown_with(mode: OutputMode, sql: &str, change: impl FnOnce(&mut ResultStyle)) -> String {
        let db = Database::in_memory().unwrap();
        let store = db.sql_store();
        let mut session = store.session(Dialect::Sqlite);
        let mut style = ResultStyle::default();
        style.choose(mode);
        change(&mut style);
        let mut text = String::new();
        session
            .execute(sql, &mut |result: QueryResult| {
                text.push_str(&style.text_of(&result, Dialect::Sqlite));
            })
            .unwrap();
        text
    }

    const TWO_ROWS: &str = "SELECT 1 AS id, 'it''s' AS name UNION ALL SELECT 2, NULL ORDER BY 1";

    #[test]
    fn separated_modes_print_a_row_a_line() {
        assert_eq!(shown(OutputMode::List, TWO_ROWS), "1|it's\n2|\n");
        assert_eq!(shown(OutputMode::Tabs, TWO_ROWS), "1\tit's\n2\t\n");
        assert_eq!(shown(OutputMode::Csv, TWO_ROWS), "1,\"it's\"\r\n2,\r\n");
        assert_eq!(shown(OutputMode::Quote, TWO_ROWS), "1,'it''s'\n2,NULL\n");
        assert_eq!(
            shown(OutputMode::Tcl, TWO_ROWS),
            "\"1\" \"it's\"\n\"2\" \"\"\n"
        );
        assert_eq!(
            shown(OutputMode::Ascii, TWO_ROWS),
            "1\u{1f}it's\u{1e}2\u{1f}\u{1e}"
        );
    }

    #[test]
    fn headers_nulls_and_the_insert_table_are_settings() {
        let list = shown_with(OutputMode::List, TWO_ROWS, |style| {
            style.headers = Some(true);
            style.null_text = "-".to_owned();
        });
        assert_eq!(list, "id|name\n1|it's\n2|-\n");
        let insert = shown_with(OutputMode::Insert, TWO_ROWS, |style| {
            style.insert_table = "people".to_owned();
        });
        assert_eq!(
            insert,
            "INSERT INTO people VALUES(1,'it''s');\nINSERT INTO people VALUES(2,NULL);\n"
        );
    }

    #[test]
    fn lined_up_modes_draw_their_frames() {
        assert_eq!(
            shown(OutputMode::Column, TWO_ROWS),
            "id  name\n--  ----\n1   it's\n2       \n"
        );
        assert_eq!(
            shown(OutputMode::Table, TWO_ROWS),
            "+----+------+\n| id | name |\n+----+------+\n| 1  | it's |\n| 2  |      |\n+----+------+\n"
        );
        assert_eq!(
            shown(OutputMode::Markdown, TWO_ROWS),
            "| id | name |\n|----|------|\n| 1  | it's |\n| 2  |      |\n"
        );
        assert_eq!(
            shown(OutputMode::Box, TWO_ROWS),
            "┌────┬──────┐\n│ id │ name │\n├────┼──────┤\n│ 1  │ it's │\n│ 2  │      │\n└────┴──────┘\n"
        );
    }

    #[test]
    fn json_and_line_name_every_column() {
        assert_eq!(
            shown(OutputMode::Json, TWO_ROWS),
            "[{\"id\":1,\"name\":\"it's\"},\n{\"id\":2,\"name\":null}]\n"
        );
        assert_eq!(
            shown(OutputMode::Line, TWO_ROWS),
            "   id = 1\n name = it's\n\n   id = 2\n name = \n"
        );
        assert_eq!(shown(OutputMode::Json, "SELECT 1 WHERE 0"), "");
    }

    #[test]
    fn a_width_folds_longer_text_and_a_negative_one_aligns_right() {
        let text = shown_with(
            OutputMode::Column,
            "SELECT 'abcdef' AS a, 7 AS b",
            |style| {
                style.widths = vec![4, -3];
            },
        );
        assert_eq!(text, "a     b  \n----  ---\nabcd    7\nef       \n");
        assert_eq!(
            wrapped("one two three", Some(8), true),
            vec!["one two", "three"]
        );
    }

    #[test]
    fn control_characters_never_reach_the_screen_as_they_are() {
        assert_eq!(
            shown(OutputMode::List, "SELECT char(27) || '[2J'"),
            "^[[2J\n"
        );
        let kept = shown_with(OutputMode::List, "SELECT char(1)", |style| {
            style.escape = super::ControlEscape::Off;
        });
        assert_eq!(kept, "\u{1}\n");
    }

    #[test]
    fn names_may_be_shortened_and_escapes_are_read() {
        assert_eq!(OutputMode::named("mark"), Some(OutputMode::Markdown));
        assert_eq!(OutputMode::named("t"), None);
        assert_eq!(OutputMode::named("lines"), Some(OutputMode::Line));
        assert_eq!(c_unescaped("\\t\\037x"), "\t\u{1f}x");
    }
}
