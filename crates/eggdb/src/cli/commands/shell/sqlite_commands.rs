//! The `sqlite3` shell's dot commands in `eggdb shell`, from its documentation
//! (<https://sqlite.org/cli.html>) and its `.help` text. Those that ask nothing of SQLite's
//! catalog work in every dialect; the rest in SQLite's.

use super::super::shell_modes::{ControlEscape, OutputMode, ResultStyle, c_quoted, c_unescaped};
use super::super::sqlite_tools::{
    recovered_script, rows_of, schema_objects, sqlite_name, sqlite_text, table_columns, texts_of,
};
use super::archive::ArchiveCommand;
use super::redirect::{Redirect, shell_command};
use super::sqlite_text::{compared_columns, names_in, starts_with, statements, with_parameters};
use super::{CopyFiles, Shell, Step, split_words};
use crate::cli::Console;
use crate::cli::args::Request;
use crate::cli::failure::Exit;
use crate::cli::output::Style;
use eggdb::{Database, Options};
use eggdb_sql::{Dialect, SqlError, SqlResult, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const DEEPEST_SCRIPT: usize = 25;
const SCREEN_WIDTH: usize = 80;
const ROWS_PER_INSERT: usize = 200;
const HELP_WIDTH: usize = 28;
const DEFAULT_WRAP: usize = 60;
const MOST_CANDIDATE_INDEXES: usize = 64;

/// A dot command: its name, its arguments, what it does, and whether it needs SQLite's dialect.
struct DotCommand {
    name: &'static str,
    arguments: &'static str,
    help: &'static str,
    needs_sqlite: bool,
}

const fn any(name: &'static str, arguments: &'static str, help: &'static str) -> DotCommand {
    DotCommand {
        name,
        arguments,
        help,
        needs_sqlite: false,
    }
}

const fn own(name: &'static str, arguments: &'static str, help: &'static str) -> DotCommand {
    DotCommand {
        name,
        arguments,
        help,
        needs_sqlite: true,
    }
}

const DOT_COMMANDS: &[DotCommand] = &[
    own(
        ".archive",
        "...",
        "Keep files in the table sqlar: -c -u -i -x -t -r, -f FILE, -C DIR, -v",
    ),
    own(
        ".auth",
        "on|off",
        "Show what each statement reads and changes",
    ),
    own(
        ".backup",
        "?DB? FILE",
        "Write the database to FILE in SQLite's format",
    ),
    any(".bail", "on|off", "Stop after the first error"),
    any(".cd", "DIRECTORY", "Change the working directory"),
    own(
        ".changes",
        "on|off",
        "Show the number of rows each statement changed",
    ),
    own(
        ".check",
        "GLOB",
        "Fail unless the output since .testcase matches GLOB",
    ),
    own(".clone", "NEWDB", "Copy the database into a new file NEWDB"),
    any(".collection", "?NAME|-?", "Work in a collection of keys"),
    own(
        ".connection",
        "?close? ?#?",
        "Show the shell's one connection",
    ),
    any(
        ".crlf",
        "on|off",
        "End lines with a carriage return and a line feed",
    ),
    own(".databases", "", "List the attached databases"),
    own(
        ".dbconfig",
        "?OP? ?VAL?",
        "List or change the connection's switches",
    ),
    own(".dbinfo", "", "Show the fields of the file's header"),
    own(".dbtotxt", "", "Show the file's pages in hexadecimal"),
    any(
        ".dump",
        "?OBJECTS?",
        "Print the database as SQL; --data-only, --nosys, --preserve-rowids",
    ),
    any(".echo", "on|off", "Print each statement before it runs"),
    own(
        ".eqp",
        "on|off|full",
        "Print the plan of each statement before it runs",
    ),
    any(
        ".excel",
        "",
        "Open the next result in the spreadsheet program",
    ),
    any(".exit", "?CODE?", "Leave, with CODE"),
    own(".expert", "", "Suggest indexes for the next statement"),
    own(
        ".explain",
        "?on|off|auto?",
        "Accepted; EXPLAIN always prints lined up",
    ),
    own(
        ".filectrl",
        "?CMD? ...",
        "Run a file control: data_version, size_limit, chunk_size and others",
    ),
    own(
        ".fullschema",
        "?--indent?",
        "Print the schema and the statistics tables",
    ),
    any(".headers", "on|off", "Print the column names"),
    any(
        ".help",
        "?PATTERN?",
        "This list, or the commands whose name starts with PATTERN",
    ),
    any(
        ".import",
        "FILE TABLE",
        "Load FILE into TABLE; --csv, --ascii, --skip N, -v",
    ),
    own(".indexes", "?TABLE?", "List the indexes"),
    own(
        ".intck",
        "?STEPS?",
        "Check the database without blocking writers",
    ),
    own(".limit", "?LIMIT? ?VAL?", "Show or change a limit"),
    own(
        ".lint",
        "fkey-indexes",
        "Find foreign keys without an index on their columns",
    ),
    own(
        ".load",
        "FILE ?ENTRY?",
        "Load an extension of SQLite's (through EggDB's libsqlite3)",
    ),
    any(".log", "FILE|on|off", "Write errors to FILE as well"),
    any(".mode", "MODE ?OPTIONS?", "Choose how results print"),
    any(".nullvalue", "STRING", "Print STRING for NULL"),
    any(".once", "?-e|-x|-w? ?FILE?", "Send the next result to FILE"),
    any(
        ".open",
        "?OPTIONS? ?FILE?",
        "Close this file and open FILE; --new, --readonly",
    ),
    any(
        ".output",
        "?FILE?",
        "Send the output to FILE, or back to the screen",
    ),
    own(
        ".parameter",
        "CMD ...",
        "Set the values of :name, @name, $name and ?N: set, list, unset, clear, init",
    ),
    any(".print", "STRING...", "Print STRING"),
    own(
        ".progress",
        "N",
        "Stop a statement after --limit times N steps",
    ),
    any(".prompt", "MAIN CONTINUE", "Change the prompts"),
    any(".quit", "", "Leave"),
    any(".read", "FILE", "Run the lines of FILE, or of |PROGRAM"),
    own(
        ".recover",
        "",
        "Print as SQL what a damaged file still holds",
    ),
    own(
        ".restore",
        "?DB? FILE",
        "Replace the database's content with FILE's",
    ),
    own(
        ".save",
        "?OPTIONS? FILE",
        "Write the database to FILE (.backup)",
    ),
    own(
        ".scanstats",
        "on|off",
        "Print each SELECT's plan with the rows it read",
    ),
    any(
        ".schema",
        "?PATTERN?",
        "Print the CREATE statements; --indent, --nosys",
    ),
    own(".selftest", "", "Run the tests in the table selftest"),
    any(
        ".separator",
        "COL ?ROW?",
        "Change the separators of columns and rows",
    ),
    own(
        ".sha3sum",
        "?LIKE?",
        "Print a SHA3 hash of the content; --schema, --sha3-224 to -512",
    ),
    any(".shell", "CMD ARGS...", "Run CMD in the machine's shell"),
    any(".show", "", "Show the settings"),
    any(
        ".stats",
        "?on|off?",
        "Show the page cache's figures after each statement",
    ),
    any(".system", "CMD ARGS...", "Run CMD in the machine's shell"),
    any(".tables", "?PATTERN?", "List the tables and views"),
    own(".testcase", "NAME", "Keep the output for .check"),
    own(
        ".timeout",
        "MS",
        "Wait up to MS milliseconds for a locked file",
    ),
    any(".timer", "on|off", "Print the time each statement takes"),
    any(
        ".trace",
        "?FILE?",
        "Write each statement to FILE as it runs; stdout, stderr, off",
    ),
    own(".version", "", "Show the versions"),
    own(".vfsinfo", "?AUX?", "Show the file system in use"),
    own(".vfslist", "", "List the file systems"),
    own(".vfsname", "?AUX?", "Name the file system in use"),
    any(
        ".width",
        "NUM1 NUM2 ...",
        "Set the least widths of columns; negative aligns right",
    ),
    any(".www", "", "Open the next result in the web browser"),
];

const LEFT_TO_THE_SHELL: [&str; 4] = [".collection", ".timer", ".scanstats", ".quit"];

const LIMITS: [(&str, i64); 12] = [
    ("length", 1_000_000_000),
    ("sql_length", 1_000_000_000),
    ("column", 2000),
    ("expr_depth", 1000),
    ("compound_select", 500),
    ("vdbe_op", 250_000_000),
    ("function_arg", 1000),
    ("attached", 10),
    ("like_pattern_length", 50_000),
    ("variable_number", 32_766),
    ("trigger_depth", 1000),
    ("worker_threads", 0),
];

const SWITCHES: [(&str, Option<&str>, bool); 17] = [
    ("defensive", None, false),
    ("dqs_ddl", None, true),
    ("dqs_dml", None, true),
    ("enable_fkey", Some("foreign_keys"), false),
    ("enable_qpsg", None, false),
    ("enable_trigger", None, true),
    ("enable_view", None, true),
    ("fts3_tokenizer", None, false),
    ("legacy_alter_table", Some("legacy_alter_table"), false),
    ("legacy_file_format", Some("legacy_file_format"), false),
    ("load_extension", None, false),
    ("no_ckpt_on_close", None, false),
    ("reset_database", None, false),
    (
        "reverse_scanorder",
        Some("reverse_unordered_selects"),
        false,
    ),
    ("trigger_eqp", None, false),
    ("trusted_schema", Some("trusted_schema"), true),
    ("writable_schema", Some("writable_schema"), false),
];

const FILE_CONTROLS: [(&str, &str); 8] = [
    ("chunk_size", "SIZE"),
    ("data_version", ""),
    ("has_moved", ""),
    ("lock_timeout", "MILLISEC"),
    ("persist_wal", "[01]"),
    ("psow", "[01]"),
    ("size_limit", "[LIMIT]"),
    ("tempfilename", ""),
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PlanPrinting {
    #[default]
    Off,
    On,
    Full,
}

struct Progress {
    every: u32,
    limit: Option<u64>,
    quiet: bool,
    once: bool,
}

enum StatementLog {
    Screen,
    Errors,
    File(BufWriter<File>),
}

impl StatementLog {
    fn to(name: &str) -> Result<Option<Self>, String> {
        Ok(match name {
            "off" => None,
            "stdout" | "on" => Some(Self::Screen),
            "stderr" => Some(Self::Errors),
            path => Some(Self::File(BufWriter::new(File::create(path).map_err(
                |error| format!("cannot open \"{path}\" for writing: {error}"),
            )?))),
        })
    }

    fn write(&mut self, console: &mut Console<'_>, line: &str) {
        let out: &mut dyn Write = match self {
            Self::Screen => &mut *console.stdout,
            Self::Errors => &mut *console.stderr,
            Self::File(file) => file,
        };
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
}

/// What the `sqlite3` shell's commands have set.
#[derive(Default)]
pub(super) struct SqliteShell {
    style: ResultStyle,
    styled: bool,
    echo: bool,
    plans: PlanPrinting,
    expert: bool,
    shows_changes: bool,
    shows_stats: bool,
    shows_actions: bool,
    crlf: bool,
    parameters: BTreeMap<String, String>,
    limits: BTreeMap<&'static str, i64>,
    progress: Option<Progress>,
    trace: Option<StatementLog>,
    log: Option<StatementLog>,
    prompts: Option<(String, String)>,
    output: Option<Redirect>,
    output_version: u64,
    ran_sql: bool,
    testcase: Option<(String, Rc<RefCell<Vec<u8>>>)>,
    depth: usize,
    pub(super) reopen: Option<Box<Request>>,
    pub(super) exit_code: Option<i32>,
}

impl SqliteShell {
    /// The style results print in, when one of the `sqlite3` shell's was asked for.
    pub(super) fn chosen_style(&self) -> Option<ResultStyle> {
        self.styled.then(|| self.style.clone())
    }

    /// Goes back to the shell's own result modes.
    pub(super) fn leave_style(&mut self) {
        self.styled = false;
    }

    pub(super) fn prompt(&self, continuing: bool) -> Option<&str> {
        self.prompts
            .as_ref()
            .map(|(main, more)| if continuing { more } else { main }.as_str())
    }

    fn looks_at_each_statement(&self) -> bool {
        self.echo
            || self.plans != PlanPrinting::Off
            || self.expert
            || self.shows_changes
            || self.shows_stats
            || self.shows_actions
            || self.progress.is_some()
            || self.trace.is_some()
            || !self.parameters.is_empty()
            || self.styled
    }
}

fn on_or_off(word: &str) -> Result<bool, String> {
    match word.to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" | "1" => Ok(true),
        "off" | "no" | "false" | "0" => Ok(false),
        _ => Err(format!("'{word}' is neither on nor off")),
    }
}

fn shown_switch(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The names of the dot commands, for completion.
pub(super) fn names() -> impl Iterator<Item = &'static str> {
    DOT_COMMANDS.iter().map(|command| command.name)
}

fn named(typed: &str) -> Option<&'static DotCommand> {
    let typed = match typed {
        ".h" => ".help",
        ".s" => ".schema",
        ".q" => ".quit",
        ".indices" => ".indexes",
        ".ar" => ".archive",
        other => other,
    };
    if let Some(exact) = DOT_COMMANDS.iter().find(|command| command.name == typed) {
        return Some(exact);
    }
    let mut started = DOT_COMMANDS
        .iter()
        .filter(|command| typed.len() > 1 && command.name.starts_with(typed));
    started.next().filter(|_| started.next().is_none())
}

/// `names` in columns down the screen, as `.tables` prints them.
fn in_columns(names: &[String]) -> String {
    let width = names
        .iter()
        .map(|name| name.chars().count())
        .max()
        .unwrap_or(0);
    let across = (SCREEN_WIDTH / (width + 2)).max(1);
    let down = names.len().div_ceil(across);
    (0..down)
        .map(|row| {
            let cells: Vec<String> = names
                .iter()
                .skip(row)
                .step_by(down)
                .map(|name| format!("{name:<width$}"))
                .collect();
            format!("{}\n", cells.join("  "))
        })
        .collect()
}

fn condition_like(column: &str, pattern: &str) -> String {
    let lower = pattern.to_lowercase();
    if pattern.contains(['*', '?', '[']) {
        format!("lower({column}) GLOB {}", sqlite_text(&lower))
    } else {
        format!("{column} LIKE {} ESCAPE '\\'", sqlite_text(pattern))
    }
}

fn indented(sql: &str) -> String {
    let is_table = sql
        .get(..12)
        .is_some_and(|start| start.eq_ignore_ascii_case("CREATE TABLE"));
    if !is_table {
        return sql.to_owned();
    }
    let mut out = String::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut fresh = false;
    for character in sql.chars() {
        if let Some(open) = quote {
            out.push(character);
            if character == open {
                quote = None;
            }
            continue;
        }
        if fresh && character.is_whitespace() {
            continue;
        }
        fresh = false;
        match character {
            '\'' | '"' | '`' => {
                quote = Some(character);
                out.push(character);
            }
            '[' => {
                quote = Some(']');
                out.push(character);
            }
            '(' => {
                depth += 1;
                out.push(character);
                if depth == 1 {
                    out.push_str("\n  ");
                    fresh = true;
                }
            }
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    out.truncate(out.trim_end().len());
                    out.push('\n');
                }
                out.push(character);
            }
            ',' if depth == 1 => {
                out.push_str(",\n  ");
                fresh = true;
            }
            '\n' | '\r' if depth > 0 => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn plan_tree(rows: &[Vec<Value>]) -> String {
    let steps: Vec<(i64, i64, String)> = rows
        .iter()
        .filter_map(|row| {
            let whole = |at: usize| Dialect::Sqlite.value_text(row.get(at)?)?.parse().ok();
            Some((
                whole(0)?,
                whole(1)?,
                Dialect::Sqlite.value_text(row.get(3)?)?,
            ))
        })
        .collect();
    let mut out = String::from("QUERY PLAN\n");
    plan_branches(&steps, 0, "", &mut out);
    out
}

fn plan_branches(steps: &[(i64, i64, String)], parent: i64, margin: &str, out: &mut String) {
    let below: Vec<&(i64, i64, String)> = steps
        .iter()
        .filter(|(id, over, _)| *over == parent && *id != parent)
        .collect();
    for (at, (id, _, detail)) in below.iter().enumerate() {
        let last = at + 1 == below.len();
        out.push_str(&format!(
            "{margin}{}{detail}\n",
            if last { "`--" } else { "|--" }
        ));
        if *id > parent {
            let margin = format!("{margin}{}", if last { "   " } else { "|  " });
            plan_branches(steps, *id, &margin, out);
        }
    }
}

struct ImportReader<'t> {
    text: &'t str,
    at: usize,
    line: usize,
    column: &'t str,
    row: &'t str,
    quotes: bool,
}

impl<'t> ImportReader<'t> {
    fn separator_at(&self, at: usize) -> Option<(usize, bool)> {
        let rest = &self.text[at..];
        if rest.starts_with(self.column) {
            return Some((self.column.len(), false));
        }
        if rest.starts_with(self.row) {
            return Some((self.row.len(), true));
        }
        (self.quotes && rest.starts_with("\r\n")).then_some((2, true))
    }

    /// The next record with the line it starts on.
    fn record(&mut self) -> Option<(usize, Vec<String>)> {
        if self.at >= self.text.len() {
            return None;
        }
        let first_line = self.line;
        let mut fields = Vec::new();
        loop {
            let mut field = String::new();
            if self.quotes && self.text[self.at..].starts_with('"') {
                self.at += 1;
                while let Some(length) = self.text[self.at..].find('"') {
                    field.push_str(&self.text[self.at..self.at + length]);
                    self.at += length + 1;
                    if self.text[self.at..].starts_with('"') {
                        field.push('"');
                        self.at += 1;
                    } else {
                        break;
                    }
                }
                if !self.text[..self.at].ends_with('"') {
                    field.push_str(&self.text[self.at..]);
                    self.at = self.text.len();
                }
            }
            let start = self.at;
            let end = self.text[start..]
                .char_indices()
                .map(|(offset, _)| start + offset)
                .find_map(|at| self.separator_at(at).map(|found| (at, found)));
            let (stop, separator) = match end {
                Some((at, found)) => (at, Some(found)),
                None => (self.text.len(), None),
            };
            field.push_str(&self.text[start..stop]);
            self.line += field.matches('\n').count();
            fields.push(field);
            self.at = stop;
            match separator {
                Some((length, false)) => self.at += length,
                Some((length, true)) => {
                    self.at += length;
                    self.line += 1;
                    return Some((first_line, fields));
                }
                None => return Some((first_line, fields)),
            }
        }
    }
}

fn program_output(line: &str) -> Result<String, String> {
    let output = shell_command(line)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot run \"{line}\": {error}"))?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn text_of_source(source: &str) -> Result<String, String> {
    match source.strip_prefix('|') {
        Some(line) => program_output(line),
        None => std::fs::read(source)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|error| format!("cannot open \"{source}\": {error}")),
    }
}

fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut staged = path.as_os_str().to_owned();
    staged.push(format!(".writing-{}", std::process::id()));
    let staged = PathBuf::from(staged);
    let written = File::create(&staged)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&staged, path));
    written.map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        format!("cannot write {}: {error}", path.display())
    })
}

fn big_endian(bytes: &[u8], at: usize, length: usize) -> u32 {
    bytes
        .get(at..at + length)
        .unwrap_or_default()
        .iter()
        .fold(0, |number, byte| number << 8 | u32::from(*byte))
}

fn header_text(image: &[u8], objects: &[(String, usize)], schema_bytes: usize) -> String {
    let page_size = match big_endian(image, 16, 2) {
        1 => 65_536,
        size => size,
    };
    let encoding = big_endian(image, 56, 4);
    let mut out = format!(
        "database page size:  {page_size}\nwrite format:        {}\nread format:         {}\nreserved bytes:      {}\n",
        big_endian(image, 18, 1),
        big_endian(image, 19, 1),
        big_endian(image, 20, 1)
    );
    for (label, at) in [
        ("file change counter:", 24),
        ("database page count:", 28),
        ("freelist page count:", 36),
        ("schema cookie:", 40),
        ("schema format:", 44),
        ("default cache size:", 48),
        ("autovacuum top root:", 52),
        ("incremental vacuum:", 64),
        ("text encoding:", 56),
        ("user version:", 60),
        ("application id:", 68),
        ("software version:", 96),
    ] {
        out.push_str(&format!("{label:<20} {}", big_endian(image, at, 4)));
        if at == 56 {
            out.push_str(match encoding {
                1 => " (utf8)",
                2 => " (utf16le)",
                3 => " (utf16be)",
                _ => "",
            });
        }
        out.push('\n');
    }
    for (label, count) in objects {
        out.push_str(&format!("{label:<20} {count}\n"));
    }
    out.push_str(&format!("{:<20} {schema_bytes}\n", "schema size:"));
    out
}

fn hexadecimal_pages(image: &[u8], name: &str) -> String {
    const ROW: usize = 16;
    let page_size = match big_endian(image, 16, 2) {
        1 => 65_536,
        size => (size as usize).max(512),
    };
    let mut out = format!(
        "| size {} pagesize {page_size} filename {name}\n",
        image.len()
    );
    for (number, page) in image.chunks(page_size).enumerate() {
        if page.iter().all(|byte| *byte == 0) {
            continue;
        }
        out.push_str(&format!(
            "| page {} offset {}\n",
            number + 1,
            number * page_size
        ));
        for (row, bytes) in page.chunks(ROW).enumerate() {
            if bytes.iter().all(|byte| *byte == 0) {
                continue;
            }
            let digits: String = bytes.iter().map(|byte| format!(" {byte:02x}")).collect();
            let shown: String = bytes
                .iter()
                .map(|byte| match byte {
                    b' '..=b'~' => char::from(*byte),
                    _ => '.',
                })
                .collect();
            out.push_str(&format!("|  {:>5}:{digits}   {shown}\n", row * ROW));
        }
    }
    out.push_str(&format!("| end {name}\n"));
    out
}

fn hash_piece(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(b'N'),
        Value::Text(text) => {
            out.extend_from_slice(format!("T{}:", text.len()).as_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Value::Bytea(bytes) => {
            out.extend_from_slice(format!("B{}:", bytes.len()).as_bytes());
            out.extend_from_slice(bytes);
        }
        Value::Real(number) => {
            out.push(b'F');
            out.extend_from_slice(&f64::from(*number).to_bits().to_be_bytes());
        }
        Value::Double(number) => {
            out.push(b'F');
            out.extend_from_slice(&number.to_bits().to_be_bytes());
        }
        other => match Dialect::Sqlite
            .value_text(other)
            .map(|text| (text.parse::<i64>(), text))
        {
            Some((Ok(number), _)) => {
                out.push(b'I');
                out.extend_from_slice(&number.to_be_bytes());
            }
            Some((Err(_), text)) => hash_piece(&Value::Text(text), out),
            None => out.push(b'N'),
        },
    }
}

impl<'s, 'db: 's> Shell<'s, 'db> {
    fn is_sqlite(&self) -> bool {
        self.sql.dialect() == Dialect::Sqlite
    }

    fn sql_failed(&mut self, console: &mut Console<'_>, error: &SqlError) -> Step {
        self.print_sql_error(console, error, "");
        self.log_error(console, error);
        Step::Continue(super::exit_for(error))
    }

    pub(super) fn log_error(&mut self, console: &mut Console<'_>, error: &SqlError) {
        if let Some(log) = &mut self.sqlite.log {
            log.write(
                console,
                &format!("({}) {}", error.state().code(), error.message()),
            );
        }
    }

    /// Runs `body` with its output going where `.output` or `.once` sends it.
    pub(super) fn redirecting(
        &mut self,
        console: &mut Console<'_>,
        body: impl FnOnce(&mut Self, &mut Console<'_>) -> Step,
    ) -> Step {
        let Some(mut target) = self.sqlite.output.take() else {
            return body(self, console);
        };
        let version = self.sqlite.output_version;
        self.sqlite.ran_sql = false;
        let step = {
            let mut inner = Console {
                stdin: &mut *console.stdin,
                stdout: &mut target,
                stderr: &mut *console.stderr,
                terminal: console.terminal,
            };
            body(self, &mut inner)
        };
        let _ = target.flush();
        let finished = target.once && self.sqlite.ran_sql;
        if self.sqlite.output_version == version && !finished {
            self.sqlite.output = Some(target);
        }
        step
    }

    fn send_output_to(&mut self, target: Option<Redirect>) {
        self.sqlite.output_version += 1;
        self.sqlite.output = target;
    }

    /// Runs `text` a statement at a time where a setting asks to look at each; `None` when the
    /// engine may take it whole.
    pub(super) fn run_each_statement(
        &mut self,
        console: &mut Console<'_>,
        text: &str,
    ) -> Option<Step> {
        self.sqlite.ran_sql = true;
        if !self.is_sqlite() || !self.sqlite.looks_at_each_statement() {
            return None;
        }
        let (mut found, rest) = statements(text);
        if !rest.trim().is_empty() {
            found.push(rest);
        }
        for statement in found {
            match self.run_statement(console, statement) {
                Step::Continue(Exit::Done) => {}
                stopped => return Some(stopped),
            }
        }
        Some(Step::Continue(Exit::Done))
    }

    fn run_statement(&mut self, console: &mut Console<'_>, statement: &str) -> Step {
        let shown = statement.trim();
        if self.sqlite.echo {
            self.print(console, &format!("{shown}\n"));
        }
        let bound = if self.sqlite.parameters.is_empty() {
            statement.to_owned()
        } else {
            with_parameters(statement, &self.sqlite.parameters)
        };
        if self.sqlite.expert {
            self.sqlite.expert = false;
            return self.suggest_indexes(console, &bound);
        }
        if let Some(trace) = &mut self.sqlite.trace {
            trace.write(console, bound.trim());
        }
        if self.sqlite.shows_actions {
            self.show_actions(console, &bound);
        }
        if self.sqlite.styled && starts_with(&bound, &["explain", "query", "plan"]) {
            return match rows_of(&mut self.sql, &bound) {
                Ok(rows) => {
                    self.print(console, &plan_tree(&rows));
                    Step::Continue(Exit::Done)
                }
                Err(error) => self.sql_failed(console, &error),
            };
        }
        let explained = [
            "select", "with", "insert", "update", "delete", "replace", "values",
        ]
        .iter()
        .any(|word| starts_with(&bound, &[word]));
        if self.sqlite.plans != PlanPrinting::Off && explained {
            match rows_of(&mut self.sql, &format!("EXPLAIN QUERY PLAN {bound}")) {
                Ok(rows) => {
                    self.print(console, &plan_tree(&rows));
                }
                Err(error) => return self.sql_failed(console, &error),
            }
            if self.sqlite.plans == PlanPrinting::Full {
                let program = self.run_with_copy(console, &format!("EXPLAIN {bound}"), no_files());
                if !matches!(program, Step::Continue(Exit::Done)) {
                    return program;
                }
            }
        }
        let step = self.run_under_progress(console, &bound);
        if matches!(step, Step::Continue(Exit::Done)) {
            if self.sqlite.shows_changes {
                let counts = texts_of(&mut self.sql, "SELECT changes(), total_changes()");
                if let Ok(rows) = counts
                    && let Some([changes, total]) = rows.first().map(Vec::as_slice)
                {
                    self.print(
                        console,
                        &format!("changes: {changes}   total_changes: {total}\n"),
                    );
                }
            }
            if self.sqlite.shows_stats {
                self.show_stats(console);
            }
        }
        step
    }

    fn run_under_progress(&mut self, console: &mut Console<'_>, bound: &str) -> Step {
        let Some(progress) = &self.sqlite.progress else {
            return self.run_with_copy(console, bound, no_files());
        };
        let (every, limit, quiet, once) = (
            progress.every,
            progress.limit,
            progress.quiet,
            progress.once,
        );
        let calls = Rc::new(Cell::new(0u64));
        let counted = Rc::clone(&calls);
        let step = eggdb_sql::with_progress_check(
            every,
            Rc::new(move || {
                counted.set(counted.get() + 1);
                limit.is_some_and(|limit| counted.get() >= limit)
            }),
            || self.run_with_copy(console, bound, no_files()),
        );
        if !quiet {
            self.print(console, &format!("Progress {}\n", calls.get()));
        }
        if once {
            self.sqlite.progress = None;
        }
        step
    }

    fn show_actions(&mut self, console: &mut Console<'_>, statement: &str) {
        if let Ok(facts) = self.sql.statement_facts(statement, &[]) {
            let lines: String = facts
                .actions
                .iter()
                .map(|action| {
                    let shown = |part: &Option<String>| {
                        part.as_ref()
                            .map_or_else(|| "NULL".to_owned(), |part| c_quoted(part))
                    };
                    format!(
                        "authorizer: {} {} {}\n",
                        action.code,
                        shown(&action.first),
                        shown(&action.second)
                    )
                })
                .collect();
            self.print(console, &lines);
        }
    }

    fn show_stats(&mut self, console: &mut Console<'_>) {
        if let Ok(stats) = self.db.stats() {
            let text: String = [
                ("Page cache hits:", stats.cache_hits),
                ("Page cache misses:", stats.cache_misses),
                ("Page cache pages:", stats.cached_pages as u64),
                (
                    "Page cache bytes:",
                    (stats.cached_pages * stats.page_size) as u64,
                ),
                ("File pages:", stats.page_count),
                ("Free pages:", stats.free_pages),
            ]
            .iter()
            .map(|(label, number)| format!("{label:<36} {number}\n"))
            .collect();
            self.print(console, &text);
        }
    }

    /// Runs a dot command of the `sqlite3` shell; `None` leaves the line to the shell's own.
    pub(super) fn sqlite_dot_command(
        &mut self,
        console: &mut Console<'_>,
        line: &str,
    ) -> Option<Step> {
        let words = match split_words(line) {
            Ok(words) => words,
            Err(message) => return Some(self.fail(console, &message, Exit::Usage)),
        };
        let (typed, arguments) = words.split_first()?;
        let command = named(typed)?;
        if self.sqlite.echo {
            self.print(console, &format!("{line}\n"));
        }
        let is_sqlite = self.is_sqlite();
        let plainly_the_shell_s = !is_sqlite
            && match command.name {
                ".tables" | ".schema" => true,
                ".mode" => arguments
                    .first()
                    .is_none_or(|name| super::ResultMode::parse(name).is_some()),
                _ => false,
            };
        let in_full = LEFT_TO_THE_SHELL.contains(&command.name)
            || plainly_the_shell_s
            || (matches!(command.name, ".exit" | ".help") && arguments.is_empty());
        if in_full {
            if command.name == typed {
                return None;
            }
            let rest = line.get(typed.len()..).unwrap_or_default();
            return Some(self.meta(console, &format!("{}{rest}", command.name)));
        }
        if command.needs_sqlite && !is_sqlite {
            return Some(self.fail(
                console,
                &format!(
                    "{} works in SQLite's dialect (eggdb shell --dialect sqlite)",
                    command.name
                ),
                Exit::Usage,
            ));
        }
        let ran = self.run_dot_command(console, command, line, arguments);
        Some(ran.unwrap_or_else(|message| self.fail(console, &message, Exit::Usage)))
    }

    fn run_dot_command(
        &mut self,
        console: &mut Console<'_>,
        command: &DotCommand,
        line: &str,
        arguments: &[String],
    ) -> Result<Step, String> {
        let done = Ok(Step::Continue(Exit::Done));
        let usage = || format!("Usage: {} {}", command.name, command.arguments);
        let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
        match (command.name, words.as_slice()) {
            (".archive", _) => self.archive(console, arguments),
            (".auth", [state]) => {
                self.sqlite.shows_actions = on_or_off(state)?;
                done
            }
            (".backup" | ".save", _) => {
                let files: Vec<&&str> = words.iter().filter(|word| !word.starts_with('-')).collect();
                if words.contains(&"--append") || words.contains(&"-append") {
                    return Err("--append is not supported: the file is written whole".to_owned());
                }
                match files.as_slice() {
                    [file] | [_, file] => self.write_image(Path::new(file)),
                    _ => Err(usage()),
                }
            }
            (".bail", [state]) => {
                self.request.shell.keep_going = !on_or_off(state)?;
                done
            }
            (".cd", [directory]) => {
                std::env::set_current_dir(directory)
                    .map_err(|error| format!("cannot change to {directory}: {error}"))?;
                done
            }
            (".changes", [state]) => {
                self.sqlite.shows_changes = on_or_off(state)?;
                done
            }
            (".check", _) => self.check_testcase(console, line),
            (".clone", [file]) => {
                if std::fs::symlink_metadata(file).is_ok() {
                    return Err(format!("File \"{file}\" already exists."));
                }
                self.write_image(Path::new(file))
            }
            (".connection", []) => {
                let file = self.file.clone();
                self.print(console, &format!("ACTIVE 0: {file}\n"));
                done
            }
            (".connection", ["0"]) => done,
            (".connection", _) => {
                Err("the shell has one connection; start a second eggdb shell for another".to_owned())
            }
            (".crlf", [state]) => {
                self.sqlite.crlf = on_or_off(state)?;
                self.sqlite.style.row_separator =
                    if self.sqlite.crlf { "\r\n" } else { "\n" }.to_owned();
                done
            }
            (".databases", []) => self.list_databases(console),
            (".dbconfig", _) => self.switches(console, &words),
            (".dbinfo", _) => self.header_fields(console),
            (".dbtotxt", _) => {
                let image = self.image()?;
                let name = Path::new(&self.file)
                    .file_name()
                    .map_or_else(|| self.file.clone(), |name| name.to_string_lossy().into_owned());
                self.print(console, &hexadecimal_pages(&image, &name));
                done
            }
            (".dump", _) => self.dump(console, &words),
            (".echo", [state]) => {
                self.sqlite.echo = on_or_off(state)?;
                done
            }
            (".eqp", [state]) => {
                self.sqlite.plans = match *state {
                    "full" => PlanPrinting::Full,
                    "trigger" => PlanPrinting::On,
                    state if on_or_off(state)? => PlanPrinting::On,
                    _ => PlanPrinting::Off,
                };
                done
            }
            (".excel", []) => self.once(&["-x"]),
            (".www", []) => self.once(&["-w"]),
            (".exit", [code]) => {
                self.sqlite.exit_code =
                    Some(code.parse().map_err(|_| format!("'{code}' is no number"))?);
                Ok(Step::Quit)
            }
            (".expert", _) => {
                self.sqlite.expert = true;
                done
            }
            (".explain", _) => done,
            (".filectrl", _) => self.file_control(console, &words),
            (".fullschema", _) => self.full_schema(console, &words),
            (".headers", [state]) => {
                self.sqlite.style.headers = Some(on_or_off(state)?);
                self.sqlite.styled = true;
                done
            }
            (".help", _) => {
                let pattern = words.iter().find(|word| !word.starts_with('-'));
                let text: String = DOT_COMMANDS
                    .iter()
                    .filter(|command| {
                        pattern.is_none_or(|pattern| {
                            let pattern = pattern.trim_start_matches('.');
                            command.name[1..].starts_with(pattern) || command.help.contains(pattern)
                        })
                    })
                    .map(|command| {
                        let call = format!("{} {}", command.name, command.arguments);
                        format!("{:<HELP_WIDTH$} {}\n", call.trim_end(), command.help)
                    })
                    .collect();
                if text.is_empty() {
                    return Err(format!("Nothing matches '{}'", pattern.unwrap_or(&"")));
                }
                self.print(console, &text);
                done
            }
            (".import", _) => self.import_file(console, &words),
            (".indexes", _) => {
                let condition = words.first().map_or_else(String::new, |table| {
                    format!(" AND {}", condition_like("tbl_name", table))
                });
                let sql = format!(
                    "SELECT name FROM sqlite_schema WHERE type = 'index'{condition} ORDER BY 1"
                );
                match texts_of(&mut self.sql, &sql) {
                    Ok(rows) => {
                        let names: Vec<String> = rows.into_iter().flatten().collect();
                        self.print(console, &in_columns(&names));
                        done
                    }
                    Err(error) => Ok(self.sql_failed(console, &error)),
                }
            }
            (".intck", _) => match texts_of(&mut self.sql, "PRAGMA integrity_check") {
                Ok(rows) => {
                    let faults: Vec<String> =
                        rows.into_iter().flatten().filter(|line| line != "ok").collect();
                    let mut text: String = faults.iter().map(|fault| format!("{fault}\n")).collect();
                    text.push_str(&format!("1 steps, {} errors\n", faults.len()));
                    self.print(console, &text);
                    done
                }
                Err(error) => Ok(self.sql_failed(console, &error)),
            },
            (".limit", _) => self.limits(console, &words),
            (".lint", ["fkey-indexes", ..]) => self.unindexed_foreign_keys(console),
            (".load", _) => Err(
                "an extension of SQLite's is loaded by a program linked with EggDB's libsqlite3 (docs/c-api.md); in the shell its functions come built in"
                    .to_owned(),
            ),
            (".log", [target]) => {
                self.sqlite.log = StatementLog::to(target)?;
                done
            }
            (".mode", _) => self.choose_mode(console, &words),
            (".nullvalue", [text]) => {
                self.sqlite.style.null_text = c_unescaped(text);
                self.sqlite.styled = true;
                done
            }
            (".once", _) => self.once(&words),
            (".open", _) => self.open_another(&words),
            (".output", []) | (".output", ["stdout"]) => {
                self.send_output_to(None);
                done
            }
            (".output", [target]) => {
                self.send_output_to(None);
                let target = Redirect::to(target, false)?;
                self.send_output_to(Some(target));
                done
            }
            (".parameter", _) => self.parameters(console, &words),
            (".print", _) => {
                let text: Vec<String> = words.iter().map(|word| c_unescaped(word)).collect();
                self.print(console, &format!("{}\n", text.join(" ")));
                done
            }
            (".progress", _) => self.set_progress(&words),
            (".prompt", [main]) => {
                let more = self
                    .sqlite
                    .prompts
                    .take()
                    .map_or_else(|| "   ...> ".to_owned(), |(_, more)| more);
                self.sqlite.prompts = Some((c_unescaped(main), more));
                done
            }
            (".prompt", [main, more]) => {
                self.sqlite.prompts = Some((c_unescaped(main), c_unescaped(more)));
                done
            }
            (".read", [source]) => self.read_script(console, source),
            (".recover", _) => {
                let bytes = std::fs::read(&self.request.file)
                    .map_err(|error| format!("cannot read {}: {error}", self.file))?;
                let recovered = recovered_script(&bytes)
                    .map_err(|error| format!("{}: {error}", self.file))?;
                self.print(console, &recovered.script);
                done
            }
            (".restore", [file] | [_, file]) => self.restore_from(console, Path::new(file)),
            (".schema", _) => self.print_schema(console, &words),
            (".selftest", _) => self.self_test(console),
            (".separator", [column]) => {
                self.sqlite.style.column_separator = c_unescaped(column);
                self.sqlite.styled = true;
                done
            }
            (".separator", [column, row]) => {
                self.sqlite.style.column_separator = c_unescaped(column);
                self.sqlite.style.row_separator = c_unescaped(row);
                self.sqlite.styled = true;
                done
            }
            (".sha3sum", _) => self.content_hash(console, &words),
            (".shell" | ".system", [_, ..]) => {
                let typed = line.split_whitespace().next().unwrap_or_default();
                let rest = line.get(typed.len()..).unwrap_or_default().trim();
                let _ = console.stdout.flush();
                let output = shell_command(rest)
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::inherit())
                    .output()
                    .map_err(|error| format!("cannot run \"{rest}\": {error}"))?;
                let _ = console.stdout.write_all(&output.stdout);
                match output.status.code() {
                    Some(0) => {}
                    Some(code) => {
                        self.print_err_styled(
                            console,
                            Style::Dim,
                            &format!("System command returns {code}"),
                        );
                    }
                    None => return Err(format!("\"{rest}\" was stopped by a signal")),
                }
                done
            }
            (".show", _) => {
                let text = self.settings_text();
                self.print(console, &text);
                done
            }
            (".stats", []) => {
                self.show_stats(console);
                done
            }
            (".stats", [state]) => {
                self.sqlite.shows_stats = on_or_off(state)?;
                done
            }
            (".tables", _) => self.list_tables(console, &words),
            (".testcase", _) => {
                let name = words.first().copied().unwrap_or("?").to_owned();
                let (target, kept) = Redirect::to_memory(&name);
                self.send_output_to(Some(target));
                self.sqlite.testcase = Some((name, kept));
                done
            }
            (".timeout", [milliseconds]) => {
                let wait: u64 = milliseconds
                    .parse()
                    .map_err(|_| format!("'{milliseconds}' is no number"))?;
                match texts_of(&mut self.sql, &format!("PRAGMA busy_timeout = {wait}")) {
                    Ok(_) => done,
                    Err(error) => Ok(self.sql_failed(console, &error)),
                }
            }
            (".trace", []) => {
                self.sqlite.trace = Some(StatementLog::Screen);
                done
            }
            (".trace", _) => {
                let target = words.iter().rfind(|word| !word.starts_with('-'));
                self.sqlite.trace = match target {
                    Some(target) => StatementLog::to(target)?,
                    None => Some(StatementLog::Screen),
                };
                done
            }
            (".version", _) => match texts_of(&mut self.sql, "SELECT sqlite_version()") {
                Ok(rows) => {
                    let version = rows.into_iter().flatten().next().unwrap_or_default();
                    self.print(
                        console,
                        &format!("EggDB {} (compatible with SQLite {version})\n", eggdb::VERSION),
                    );
                    done
                }
                Err(error) => Ok(self.sql_failed(console, &error)),
            },
            (".vfsname" | ".vfslist" | ".vfsinfo", _) => {
                let name = if cfg!(windows) { "win32" } else { "unix" };
                let text = match command.name {
                    ".vfsname" => format!("{name}\n"),
                    _ => format!("vfs.zName      = \"{name}\"\nvfs.mxPathname = 1024\n"),
                };
                self.print(console, &text);
                done
            }
            (".width", _) => {
                self.sqlite.style.widths = words
                    .iter()
                    .map(|word| word.parse().map_err(|_| format!("'{word}' is no number")))
                    .collect::<Result<_, _>>()?;
                done
            }
            _ => Err(usage()),
        }
    }

    fn image(&self) -> Result<Vec<u8>, String> {
        self.db
            .sqlite_image()
            .map_err(|error| format!("cannot copy {}: {error}", self.file))
    }

    fn write_image(&mut self, file: &Path) -> Result<Step, String> {
        let same = std::fs::canonicalize(file).is_ok_and(|path| {
            std::fs::canonicalize(&self.request.file).is_ok_and(|own| own == path)
        });
        if same {
            return Err("source and destination must be distinct".to_owned());
        }
        let image = self.image()?;
        replace_file(file, &image)?;
        Ok(Step::Continue(Exit::Done))
    }

    fn archive(&mut self, console: &mut Console<'_>, words: &[String]) -> Result<Step, String> {
        let command = ArchiveCommand::parse(words)?;
        let mut printed = String::new();
        let mut print = |text: &str| printed.push_str(text);
        let ran = match &command.file {
            None => command.run(&mut self.sql, &mut print),
            Some(file) => {
                let options = Options::new().sqlite_file(true);
                let db = Database::open_with(file, options)
                    .map_err(|error| format!("cannot open {}: {error}", file.display()))?;
                let ran = {
                    let store = db.sql_store();
                    let mut session = store.session(Dialect::Sqlite);
                    command.run(&mut session, &mut print)
                };
                db.close()
                    .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
                ran
            }
        };
        self.print(console, &printed);
        ran.map(|()| Step::Continue(Exit::Done))
    }

    fn check_testcase(&mut self, console: &mut Console<'_>, line: &str) -> Result<Step, String> {
        let (name, kept) = self
            .sqlite
            .testcase
            .take()
            .ok_or(".check follows a .testcase")?;
        self.send_output_to(None);
        let typed = line.split_whitespace().next().unwrap_or_default();
        let expected = line.get(typed.len()..).unwrap_or_default().trim();
        let got = String::from_utf8_lossy(&kept.borrow()).into_owned();
        let sql = format!(
            "SELECT {} GLOB {}",
            sqlite_text(got.trim_end()),
            sqlite_text(expected)
        );
        let matches = texts_of(&mut self.sql, &sql)
            .map_err(|error| error.message().to_owned())?
            .into_iter()
            .flatten()
            .next()
            .is_some_and(|answer| answer == "1");
        if matches {
            self.print(console, &format!("testcase-{name} ok\n"));
            Ok(Step::Continue(Exit::Done))
        } else {
            Ok(self.fail(
                console,
                &format!("testcase-{name} FAILED\n Expected: [{expected}]\n      Got: [{got}]"),
                Exit::DatabaseError,
            ))
        }
    }

    fn list_databases(&mut self, console: &mut Console<'_>) -> Result<Step, String> {
        let access = if self.read_only { "r/o" } else { "r/w" };
        match texts_of(&mut self.sql, "PRAGMA database_list") {
            Ok(rows) => {
                let text: String = rows
                    .iter()
                    .map(|row| {
                        let name = row.get(1).map_or("", String::as_str);
                        let file = row.get(2).map_or("", String::as_str);
                        let file = if file.is_empty() { "\"\"" } else { file };
                        format!("{name}: {file} {access}\n")
                    })
                    .collect();
                self.print(console, &text);
                Ok(Step::Continue(Exit::Done))
            }
            Err(error) => Ok(self.sql_failed(console, &error)),
        }
    }

    fn switches(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let chosen: Vec<_> = SWITCHES
            .iter()
            .filter(|(name, _, _)| words.first().is_none_or(|typed| typed == name))
            .collect();
        if chosen.is_empty() {
            return Err(format!("unknown dbconfig \"{}\"", words.join(" ")));
        }
        let mut text = String::new();
        for (name, pragma, fixed) in chosen {
            let on = match (pragma, words.get(1)) {
                (Some(pragma), value) => {
                    let sql = match value {
                        Some(value) => format!(
                            "PRAGMA {pragma} = {0}; PRAGMA {pragma}",
                            shown_switch(on_or_off(value)?)
                        ),
                        None => format!("PRAGMA {pragma}"),
                    };
                    texts_of(&mut self.sql, &sql)
                        .map_err(|error| error.message().to_owned())?
                        .into_iter()
                        .flatten()
                        .next_back()
                        .is_some_and(|answer| answer == "1")
                }
                (None, Some(value)) if on_or_off(value)? != *fixed => {
                    return Err(format!("{name} is always {}", shown_switch(*fixed)));
                }
                (None, _) => *fixed,
            };
            text.push_str(&format!("{name:>19} {}\n", shown_switch(on)));
        }
        self.print(console, &text);
        Ok(Step::Continue(Exit::Done))
    }

    fn header_fields(&mut self, console: &mut Console<'_>) -> Result<Step, String> {
        let image = self.image()?;
        let objects = match schema_objects(&mut self.sql) {
            Ok(objects) => objects,
            Err(error) => return Ok(self.sql_failed(console, &error)),
        };
        let counts: Vec<(String, usize)> = ["table", "index", "trigger", "view"]
            .iter()
            .map(|kind| {
                let plural = if *kind == "index" {
                    "indexes".to_owned()
                } else {
                    format!("{kind}s")
                };
                (
                    format!("number of {plural}:"),
                    objects.iter().filter(|object| object.kind == *kind).count(),
                )
            })
            .collect();
        let schema_bytes = objects.iter().map(|object| object.sql.len()).sum();
        self.print(console, &header_text(&image, &counts, schema_bytes));
        Ok(Step::Continue(Exit::Done))
    }

    fn dump(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let mut patterns = Vec::new();
        let (mut data_only, mut no_system, mut rowids) = (false, false, false);
        for word in words {
            match word.trim_start_matches('-') {
                "data-only" if word.starts_with('-') => data_only = true,
                "nosys" if word.starts_with('-') => no_system = true,
                "preserve-rowids" if word.starts_with('-') => rowids = true,
                "newlines" if word.starts_with('-') => {}
                _ if word.starts_with('-') => return Err(format!("unknown option {word}")),
                _ => patterns.push(*word),
            }
        }
        if !self.is_sqlite() {
            if !words.is_empty() {
                return Err(".dump takes arguments in SQLite's dialect only".to_owned());
            }
            let dialect = self.sql.dialect();
            let mut text = Vec::new();
            return match eggdb_sql::dump_sql(&mut self.sql, dialect, &mut text) {
                Ok(_) => {
                    self.print(console, &String::from_utf8_lossy(&text));
                    Ok(Step::Continue(Exit::Done))
                }
                Err(error) => Ok(self.sql_failed(console, &error)),
            };
        }
        match self.dump_text(&patterns, data_only, no_system, rowids) {
            Ok(text) => {
                self.print(console, &text);
                Ok(Step::Continue(Exit::Done))
            }
            Err(error) => {
                self.print(console, "ROLLBACK; -- due to errors\n");
                Ok(self.sql_failed(console, &error))
            }
        }
    }

    fn dump_text(
        &mut self,
        patterns: &[&str],
        data_only: bool,
        no_system: bool,
        rowids: bool,
    ) -> SqlResult<String> {
        let condition = if patterns.is_empty() {
            "1".to_owned()
        } else {
            patterns
                .iter()
                .map(|pattern| condition_like("name", pattern))
                .collect::<Vec<_>>()
                .join(" OR ")
        };
        let objects = texts_of(
            &mut self.sql,
            &format!(
                "SELECT type, name, sql FROM sqlite_schema WHERE ({condition}) AND sql IS NOT NULL ORDER BY tbl_name = 'sqlite_sequence', rowid"
            ),
        )?;
        let mut out = String::new();
        if !data_only {
            out.push_str("PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n");
        }
        for object in &objects {
            let [kind, name, sql] = object.as_slice() else {
                continue;
            };
            if kind != "table" {
                continue;
            }
            let own_table = name
                .get(..7)
                .is_some_and(|start| start.eq_ignore_ascii_case("sqlite_"));
            if own_table {
                match name.as_str() {
                    _ if no_system || data_only => continue,
                    "sqlite_sequence" => out.push_str("DELETE FROM sqlite_sequence;\n"),
                    "sqlite_stat1" | "sqlite_stat4" => out.push_str("ANALYZE sqlite_schema;\n"),
                    _ => continue,
                }
            } else if !data_only {
                out.push_str(sql);
                out.push_str(";\n");
            }
            self.dump_rows(
                name,
                rowids,
                starts_with(sql, &["create", "virtual"]),
                &mut out,
            )?;
        }
        if !data_only {
            for object in &objects {
                if let [kind, _, sql] = object.as_slice()
                    && kind != "table"
                {
                    out.push_str(sql);
                    out.push_str(";\n");
                }
            }
            out.push_str("COMMIT;\n");
        }
        Ok(out)
    }

    fn dump_rows(
        &mut self,
        table: &str,
        rowids: bool,
        is_virtual: bool,
        out: &mut String,
    ) -> SqlResult<()> {
        let columns: Vec<String> = table_columns(&mut self.sql, table)?
            .into_iter()
            .filter(|column| column.hidden == 0)
            .map(|column| sqlite_name(&column.name))
            .collect();
        if columns.is_empty() {
            return Ok(());
        }
        let mut shown: Vec<String> = columns
            .iter()
            .map(|name| format!("quote({name})"))
            .collect();
        let mut listed = String::new();
        if (rowids || is_virtual)
            && texts_of(
                &mut self.sql,
                &format!("SELECT rowid FROM {} LIMIT 1", sqlite_name(table)),
            )
            .is_ok()
        {
            shown.insert(0, "rowid".to_owned());
            listed = format!("(rowid,{})", columns.join(","));
        }
        let sql = format!("SELECT {} FROM {}", shown.join(","), sqlite_name(table));
        for row in texts_of(&mut self.sql, &sql)? {
            out.push_str(&format!(
                "INSERT INTO {}{listed} VALUES({});\n",
                sqlite_name(table),
                row.join(",")
            ));
        }
        Ok(())
    }

    fn once(&mut self, words: &[&str]) -> Result<Step, String> {
        let target = match words {
            ["-x" | "-e" | "-w", ..] => {
                let (extension, mode) = match words[0] {
                    "-x" => ("csv", Some(OutputMode::Csv)),
                    "-w" => ("html", Some(OutputMode::Html)),
                    _ => ("txt", None),
                };
                if let Some(mode) = mode {
                    self.sqlite.style.choose(mode);
                    self.sqlite.style.headers = Some(true);
                    self.sqlite.styled = true;
                }
                Redirect::to_a_program(extension)?
            }
            [target] => Redirect::to(target, true)?,
            _ => return Err("Usage: .once ?-e|-x|-w? ?FILE?".to_owned()),
        };
        self.send_output_to(Some(target));
        Ok(Step::Continue(Exit::Done))
    }

    fn file_control(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let words = match words {
            ["--schema", _, rest @ ..] | ["-schema", _, rest @ ..] => rest,
            rest => rest,
        };
        let Some(control) = words.first() else {
            let text: String = FILE_CONTROLS
                .iter()
                .map(|(name, value)| {
                    format!(".filectrl {name} {value}").trim_end().to_owned() + "\n"
                })
                .collect();
            self.print(console, &format!("Available file-controls:\n{text}"));
            return Ok(Step::Continue(Exit::Done));
        };
        let answer = match *control {
            "data_version" => texts_of(&mut self.sql, "PRAGMA data_version")
                .map_err(|error| error.message().to_owned())?
                .into_iter()
                .flatten()
                .next(),
            "has_moved" => {
                Some(i32::from(std::fs::symlink_metadata(&self.request.file).is_err()).to_string())
            }
            "persist_wal" | "psow" => Some("0".to_owned()),
            "size_limit" => Some("-1".to_owned()),
            "chunk_size" | "lock_timeout" => None,
            "tempfilename" => Some(std::env::temp_dir().display().to_string()),
            other => return Err(format!("unknown file-control: {other}")),
        };
        if let Some(answer) = answer {
            self.print(console, &format!("{answer}\n"));
        }
        Ok(Step::Continue(Exit::Done))
    }

    fn schema_text(&mut self, words: &[&str]) -> SqlResult<String> {
        let indent = words
            .iter()
            .any(|word| word.trim_start_matches('-') == "indent");
        let no_system = words
            .iter()
            .any(|word| word.trim_start_matches('-') == "nosys");
        let pattern = words.iter().find(|word| !word.starts_with('-'));
        if let Some(name) = pattern
            && ["sqlite_schema", "sqlite_master"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(name))
        {
            return Ok(format!(
                "CREATE TABLE {name} (\n  type text,\n  name text,\n  tbl_name text,\n  rootpage integer,\n  sql text\n);\n"
            ));
        }
        let mut condition = String::from("sql IS NOT NULL");
        if let Some(pattern) = pattern {
            condition.push_str(&format!(" AND {}", condition_like("tbl_name", pattern)));
        }
        if no_system {
            condition.push_str(" AND name NOT LIKE 'sqlite__%' ESCAPE '_'");
        }
        let rows = texts_of(
            &mut self.sql,
            &format!("SELECT type, name, sql FROM sqlite_schema WHERE {condition} ORDER BY rowid"),
        )?;
        let mut out = String::new();
        for row in rows {
            let [kind, name, sql] = row.as_slice() else {
                continue;
            };
            out.push_str(&if indent { indented(sql) } else { sql.clone() });
            if kind == "view"
                && let Ok(columns) = table_columns(&mut self.sql, name)
            {
                let names: Vec<String> = columns
                    .iter()
                    .map(|column| sqlite_name(&column.name))
                    .collect();
                out.push_str(&format!(
                    "\n/* {}({}) */",
                    sqlite_name(name),
                    names.join(",")
                ));
            }
            out.push_str(";\n");
        }
        Ok(out)
    }

    fn print_schema(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        match self.schema_text(words) {
            Ok(text) => {
                self.print(console, &text);
                Ok(Step::Continue(Exit::Done))
            }
            Err(error) => Ok(self.sql_failed(console, &error)),
        }
    }

    fn full_schema(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let mut text = match self.schema_text(words) {
            Ok(text) => text,
            Err(error) => return Ok(self.sql_failed(console, &error)),
        };
        let statistics = texts_of(
            &mut self.sql,
            "SELECT quote(tbl), quote(idx), quote(stat) FROM sqlite_stat1",
        );
        match statistics {
            Ok(rows) if !rows.is_empty() => {
                text.push_str("ANALYZE sqlite_schema;\n");
                for row in rows {
                    text.push_str(&format!(
                        "INSERT INTO sqlite_stat1 VALUES({});\n",
                        row.join(",")
                    ));
                }
                text.push_str("ANALYZE sqlite_schema;\n");
            }
            _ => text.push_str("/* No STAT tables available */\n"),
        }
        self.print(console, &text);
        Ok(Step::Continue(Exit::Done))
    }

    fn import_file(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let style = &self.sqlite.style;
        let (mut column, mut row) = if self.sqlite.styled {
            (style.column_separator.clone(), style.row_separator.clone())
        } else {
            ("|".to_owned(), "\n".to_owned())
        };
        let mut quotes = self.sqlite.styled && style.mode == OutputMode::Csv;
        let (mut skip, mut verbose) = (0usize, false);
        let mut names = Vec::new();
        let mut rest = words.iter();
        while let Some(word) = rest.next() {
            match *word {
                "--csv" | "-csv" => (column, row, quotes) = (",".to_owned(), "\n".to_owned(), true),
                "--ascii" | "-ascii" => {
                    (column, row, quotes) = ("\u{1f}".to_owned(), "\u{1e}".to_owned(), false);
                }
                "--skip" | "-skip" => {
                    skip = rest
                        .next()
                        .and_then(|count| count.parse().ok())
                        .ok_or("--skip needs a number of rows")?;
                }
                "--schema" | "-schema" => {
                    if rest.next().is_none_or(|schema| *schema != "main") {
                        return Err("rows are imported into the database main".to_owned());
                    }
                }
                "-v" => verbose = true,
                word if word.starts_with('-') => return Err(format!("unknown option {word}")),
                word => names.push(word),
            }
        }
        let [source, table] = names.as_slice() else {
            return Err("Usage: .import FILE TABLE".to_owned());
        };
        if quotes && row == "\r\n" {
            row = "\n".to_owned();
        }
        if column.is_empty() || row.is_empty() {
            return Err("empty separators cannot be imported with".to_owned());
        }
        let text = text_of_source(source)?;
        let mut reader = ImportReader {
            text: text.strip_prefix('\u{feff}').unwrap_or(&text),
            at: 0,
            line: 1,
            column: &column,
            row: &row,
            quotes,
        };
        for _ in 0..skip {
            reader.record();
        }
        match self.import_records(console, source, table, &mut reader) {
            Ok((added, failed)) => {
                if verbose {
                    self.print(
                        console,
                        &format!(
                            "Added {added} rows with {failed} errors using {} lines of input\n",
                            reader.line - 1
                        ),
                    );
                }
                Ok(Step::Continue(if failed == 0 {
                    Exit::Done
                } else {
                    Exit::DatabaseError
                }))
            }
            Err(error) => Ok(self.sql_failed(console, &error)),
        }
    }

    fn import_records(
        &mut self,
        console: &mut Console<'_>,
        source: &str,
        table: &str,
        reader: &mut ImportReader<'_>,
    ) -> SqlResult<(u64, u64)> {
        let is_sqlite = self.is_sqlite();
        let target = if is_sqlite {
            sqlite_name(table)
        } else {
            eggdb_sql::quoted(table)
        };
        let known = if is_sqlite {
            table_columns(&mut self.sql, table)?
                .iter()
                .filter(|column| column.hidden == 0)
                .count()
        } else {
            self.sql
                .tables()?
                .iter()
                .find(|found| found.name == table)
                .map_or(0, |found| found.columns.len())
        };
        let expected = if known > 0 {
            known
        } else {
            let Some((_, header)) = reader.record() else {
                return Ok((0, 0));
            };
            let mut seen = BTreeSet::new();
            let columns: Vec<String> = header
                .iter()
                .enumerate()
                .map(|(at, name)| {
                    let mut name = if name.is_empty() {
                        "?".to_owned()
                    } else {
                        name.clone()
                    };
                    if !seen.insert(name.to_lowercase()) {
                        name = format!("{name}_{}", at + 1);
                        seen.insert(name.to_lowercase());
                    }
                    let kind = if is_sqlite { "ANY" } else { "text" };
                    format!("\"{}\" {kind}", name.replace('"', "\"\""))
                })
                .collect();
            self.sql.execute(
                &format!("CREATE TABLE {target}(\n{})", columns.join(", ")),
                &mut |_| {},
            )?;
            header.len()
        };
        let own_block = self.sql.transaction_status() == eggdb_sql::TransactionStatus::Idle;
        if own_block {
            self.sql.execute("BEGIN", &mut |_| {})?;
        }
        let (mut added, mut failed) = (0, 0);
        let mut batch: Vec<(usize, String)> = Vec::new();
        loop {
            let record = reader.record();
            let ended = record.is_none();
            if let Some((line, mut fields)) = record {
                if fields.len() != expected {
                    let note = if fields.len() < expected {
                        "filling the rest with NULL"
                    } else {
                        "extras ignored"
                    };
                    self.print_err_styled(
                        console,
                        Style::Dim,
                        &format!(
                            "{source}:{line}: expected {expected} columns but found {} - {note}",
                            fields.len()
                        ),
                    );
                    fields.truncate(expected);
                }
                let mut values: Vec<String> =
                    fields.iter().map(|field| sqlite_text(field)).collect();
                values.resize(expected, "NULL".to_owned());
                batch.push((line, format!("({})", values.join(","))));
            }
            if batch.len() >= ROWS_PER_INSERT || (ended && !batch.is_empty()) {
                let (more, wrong) = self.import_batch(console, source, &target, &batch);
                added += more;
                failed += wrong;
                batch.clear();
            }
            if ended {
                break;
            }
        }
        if own_block {
            self.sql.execute("COMMIT", &mut |_| {})?;
        }
        Ok((added, failed))
    }

    fn import_batch(
        &mut self,
        console: &mut Console<'_>,
        source: &str,
        target: &str,
        batch: &[(usize, String)],
    ) -> (u64, u64) {
        let mut insert = |rows: &[&str]| -> SqlResult<()> {
            self.sql.execute("SAVEPOINT eggdb_import", &mut |_| {})?;
            let sql = format!("INSERT INTO {target} VALUES {}", rows.join(","));
            let ran = self.sql.execute(&sql, &mut |_| {});
            if ran.is_err() {
                self.sql
                    .execute("ROLLBACK TO SAVEPOINT eggdb_import", &mut |_| {})?;
            }
            self.sql
                .execute("RELEASE SAVEPOINT eggdb_import", &mut |_| {})?;
            ran
        };
        let all: Vec<&str> = batch.iter().map(|(_, values)| values.as_str()).collect();
        if insert(&all).is_ok() {
            return (batch.len() as u64, 0);
        }
        let mut wrong = Vec::new();
        for (line, values) in batch {
            if let Err(error) = insert(&[values]) {
                wrong.push(format!(
                    "{source}:{line}: INSERT failed: {}",
                    error.message()
                ));
            }
        }
        for message in &wrong {
            self.print_err_styled(console, Style::Red, message);
        }
        ((batch.len() - wrong.len()) as u64, wrong.len() as u64)
    }

    fn limits(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let chosen: Vec<&(&'static str, i64)> = LIMITS
            .iter()
            .filter(|(name, _)| words.first().is_none_or(|typed| name.starts_with(typed)))
            .collect();
        if chosen.is_empty() || (words.len() > 1 && chosen.len() > 1) {
            return Err(format!("unknown limit: \"{}\"", words[0]));
        }
        if let (Some(value), [(name, most)]) = (words.get(1), chosen.as_slice()) {
            let value: i64 = value
                .parse()
                .map_err(|_| format!("'{value}' is no number"))?;
            let value = value.clamp(0, *most);
            if *name == "length" {
                let bytes = usize::try_from(value).unwrap_or(usize::MAX);
                self.sql.set_max_value_bytes(bytes);
                self.sql.set_max_row_bytes(bytes);
            }
            self.sqlite.limits.insert(*name, value);
        }
        let text: String = chosen
            .iter()
            .map(|(name, most)| {
                let value = self.sqlite.limits.get(name).unwrap_or(most);
                format!("{name:>20} {value}\n")
            })
            .collect();
        self.print(console, &text);
        Ok(Step::Continue(Exit::Done))
    }

    fn unindexed_foreign_keys(&mut self, console: &mut Console<'_>) -> Result<Step, String> {
        match self.missing_key_indexes() {
            Ok(text) => {
                self.print(console, &text);
                Ok(Step::Continue(Exit::Done))
            }
            Err(error) => Ok(self.sql_failed(console, &error)),
        }
    }

    fn missing_key_indexes(&mut self) -> SqlResult<String> {
        let tables: Vec<String> = schema_objects(&mut self.sql)?
            .into_iter()
            .filter(|object| object.kind == "table")
            .map(|object| object.name)
            .collect();
        let mut out = String::new();
        for table in tables {
            let keys = texts_of(
                &mut self.sql,
                &format!("PRAGMA foreign_key_list({})", sqlite_text(&table)),
            )?;
            if keys.is_empty() {
                continue;
            }
            let mut indexed: Vec<Vec<String>> = Vec::new();
            let names = texts_of(
                &mut self.sql,
                &format!("PRAGMA index_list({})", sqlite_text(&table)),
            )?;
            for name in names.iter().filter_map(|row| row.get(1)) {
                indexed.push(
                    texts_of(
                        &mut self.sql,
                        &format!("PRAGMA index_info({})", sqlite_text(name)),
                    )?
                    .iter()
                    .filter_map(|row| row.get(2))
                    .map(|column| column.to_lowercase())
                    .collect(),
                );
            }
            let mut key: Vec<_> = table_columns(&mut self.sql, &table)?
                .into_iter()
                .filter(|column| column.key_place > 0)
                .collect();
            key.sort_by_key(|column| column.key_place);
            indexed.push(
                key.iter()
                    .map(|column| column.name.to_lowercase())
                    .collect(),
            );
            let mut groups: BTreeMap<i64, (String, Vec<String>, Vec<String>)> = BTreeMap::new();
            for row in &keys {
                let [id, _, parent, from, to, ..] = row.as_slice() else {
                    continue;
                };
                let group = groups
                    .entry(id.parse().unwrap_or(0))
                    .or_insert_with(|| (parent.clone(), Vec::new(), Vec::new()));
                group.1.push(from.clone());
                if !to.is_empty() {
                    group.2.push(to.clone());
                }
            }
            for (parent, from, to) in groups.values() {
                let wanted: BTreeSet<String> =
                    from.iter().map(|column| column.to_lowercase()).collect();
                let served = indexed.iter().any(|columns| {
                    columns.len() >= wanted.len()
                        && columns[..wanted.len()]
                            .iter()
                            .cloned()
                            .collect::<BTreeSet<_>>()
                            == wanted
                });
                if served {
                    continue;
                }
                let columns: Vec<String> = from.iter().map(|name| sqlite_name(name)).collect();
                let referred = if to.is_empty() {
                    String::new()
                } else {
                    format!("({})", to.join(","))
                };
                out.push_str(&format!(
                    "CREATE INDEX {} ON {}({}); --> {parent}{referred}\n",
                    sqlite_name(&format!("{table}_{}", from.join("_"))),
                    sqlite_name(&table),
                    columns.join(", ")
                ));
            }
        }
        Ok(out)
    }

    fn choose_mode(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let mut rest = words.iter();
        let mut chosen = None;
        let mut table = None;
        while let Some(word) = rest.next() {
            match *word {
                "--wrap" | "-wrap" => {
                    let width: usize = rest
                        .next()
                        .and_then(|width| width.parse().ok())
                        .ok_or("--wrap needs a width")?;
                    self.sqlite.style.wrap = (width > 0).then_some(width);
                }
                "--ww" | "-ww" => {
                    self.sqlite.style.by_word = true;
                    self.sqlite.style.wrap.get_or_insert(DEFAULT_WRAP);
                }
                "--wordwrap" | "-wordwrap" => {
                    let state = rest.next().ok_or("--wordwrap needs on or off")?;
                    self.sqlite.style.by_word = on_or_off(state)?;
                }
                "--escape" | "-escape" => {
                    let way = rest.next().ok_or("--escape needs ascii, symbol or off")?;
                    self.sqlite.style.escape = match *way {
                        "ascii" => ControlEscape::Caret,
                        "symbol" => ControlEscape::Symbol,
                        "off" => ControlEscape::Off,
                        _ => return Err("--escape takes ascii, symbol or off".to_owned()),
                    };
                }
                "--quote" | "-quote" => self.sqlite.style.quoted = true,
                "--noquote" | "-noquote" => self.sqlite.style.quoted = false,
                word if word.starts_with('-') => return Err(format!("unknown option {word}")),
                "qbox" if chosen.is_none() => {
                    chosen = Some(OutputMode::Box);
                    self.sqlite.style.quoted = true;
                    self.sqlite.style.wrap = Some(DEFAULT_WRAP);
                }
                word if chosen.is_none() => {
                    chosen = Some(OutputMode::named(word).ok_or_else(|| {
                        let names: Vec<&str> =
                            OutputMode::ALL.iter().map(|mode| mode.name()).collect();
                        format!("mode should be one of: {} qbox", names.join(" "))
                    })?);
                }
                word => table = Some(word.to_owned()),
            }
        }
        match chosen {
            Some(mode) => {
                self.sqlite.style.choose(mode);
                self.sqlite.style.insert_table = table.unwrap_or_else(|| "table".to_owned());
                self.sqlite.styled = true;
            }
            None => {
                let name = if self.sqlite.styled {
                    self.sqlite.style.mode.name()
                } else {
                    self.mode.name()
                };
                self.print(console, &format!("current output mode: {name}\n"));
            }
        }
        Ok(Step::Continue(Exit::Done))
    }

    fn open_another(&mut self, words: &[&str]) -> Result<Step, String> {
        let mut request = self.request.clone();
        let mut file = None;
        let mut fresh = false;
        for word in words {
            match word.trim_start_matches('-') {
                "new" if word.starts_with('-') => fresh = true,
                "readonly" if word.starts_with('-') => request.read_only = true,
                _ if word.starts_with('-') => return Err(format!("unknown option {word}")),
                _ => file = Some(*word),
            }
        }
        let file = file.ok_or("give .open the file to open")?;
        request.file = PathBuf::from(file);
        request.create = !request.read_only;
        if fresh && std::fs::symlink_metadata(file).is_ok() {
            std::fs::remove_file(file)
                .map_err(|error| format!("cannot start {file} anew: {error}"))?;
        }
        self.sqlite.reopen = Some(Box::new(request));
        Ok(Step::Quit)
    }

    fn parameters(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        match words {
            ["init"] => {}
            ["clear"] => self.sqlite.parameters.clear(),
            ["list"] => {
                let width = self
                    .sqlite
                    .parameters
                    .keys()
                    .map(String::len)
                    .max()
                    .unwrap_or(0);
                let text: String = self
                    .sqlite
                    .parameters
                    .iter()
                    .map(|(name, value)| format!("{name:<width$} {value}\n"))
                    .collect();
                self.print(console, &text);
            }
            ["set", name, value] => {
                let evaluated = texts_of(&mut self.sql, &format!("SELECT quote({value})"))
                    .ok()
                    .and_then(|rows| rows.into_iter().flatten().next())
                    .unwrap_or_else(|| sqlite_text(value));
                self.sqlite.parameters.insert((*name).to_owned(), evaluated);
            }
            ["unset", name] => {
                self.sqlite.parameters.remove(*name);
            }
            _ => {
                return Err(
                    "Usage: .parameter init | clear | list | set NAME VALUE | unset NAME"
                        .to_owned(),
                );
            }
        }
        Ok(Step::Continue(Exit::Done))
    }

    fn set_progress(&mut self, words: &[&str]) -> Result<Step, String> {
        let mut progress = Progress {
            every: 0,
            limit: None,
            quiet: false,
            once: false,
        };
        let mut rest = words.iter();
        while let Some(word) = rest.next() {
            match word.trim_start_matches('-') {
                "quiet" | "q" => progress.quiet = true,
                "reset" => {}
                "once" => progress.once = true,
                "limit" => {
                    progress.limit = Some(
                        rest.next()
                            .and_then(|limit| limit.parse().ok())
                            .ok_or("--limit needs a number")?,
                    );
                }
                number => {
                    progress.every = number
                        .parse()
                        .map_err(|_| format!("'{word}' is no number"))?;
                }
            }
        }
        self.sqlite.progress = (progress.every > 0).then_some(progress);
        Ok(Step::Continue(Exit::Done))
    }

    fn read_script(&mut self, console: &mut Console<'_>, source: &str) -> Result<Step, String> {
        if self.sqlite.depth >= DEEPEST_SCRIPT {
            return Err(format!(
                "Input nesting limit ({DEEPEST_SCRIPT}) reached at \"{source}\""
            ));
        }
        let text = text_of_source(source)?;
        self.sqlite.depth += 1;
        let lines = text.lines().map(str::to_owned).collect();
        let waiting = std::mem::replace(&mut self.pending, lines);
        let reader = self.line_reader.take();
        let unfinished = std::mem::take(&mut self.buffer);
        let mut failure = None;
        let mut quits = false;
        while let Some(line) = self.pending.pop_front() {
            match self.line(console, &line) {
                Step::Quit => {
                    quits = true;
                    break;
                }
                Step::Continue(Exit::Done) => {}
                Step::Continue(exit) => {
                    failure.get_or_insert(exit);
                    if !self.request.shell.keep_going && !self.interactive {
                        break;
                    }
                }
            }
        }
        if !quits && (failure.is_none() || self.request.shell.keep_going || self.interactive) {
            match self.flush(console) {
                Step::Quit => quits = true,
                Step::Continue(Exit::Done) => {}
                Step::Continue(exit) => {
                    failure.get_or_insert(exit);
                }
            }
        }
        if self.sqlite.reopen.is_some() {
            self.pending.extend(waiting);
        } else {
            self.pending = waiting;
        }
        self.line_reader = reader;
        self.buffer = unfinished;
        self.sqlite.depth -= 1;
        Ok(if quits {
            Step::Quit
        } else {
            Step::Continue(failure.unwrap_or(Exit::Done))
        })
    }

    fn restore_from(&mut self, console: &mut Console<'_>, file: &Path) -> Result<Step, String> {
        let shown = file.display();
        let source = Database::open_with(file, Options::new().read_only(true))
            .map_err(|error| format!("cannot open {shown}: {error}"))?;
        let script = {
            let request = Request {
                file: file.to_path_buf(),
                ..self.request.clone()
            };
            let store = eggdb::sql::SharedWriteStore::new(&source);
            let mut other = Shell::new(request, &source, &store, console.terminal, false);
            other
                .dump_text(&[], false, false, false)
                .map_err(|error| format!("cannot read {shown}: {}", error.message()))?
        };
        let content = script
            .strip_prefix("PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n")
            .and_then(|script| script.strip_suffix("COMMIT;\n"))
            .unwrap_or_default();
        match self.replace_content(content) {
            Ok(()) => Ok(Step::Continue(Exit::Done)),
            Err(error) => {
                let _ = self.sql.execute("ROLLBACK", &mut |_| {});
                Ok(self.sql_failed(console, &error))
            }
        }
    }

    fn replace_content(&mut self, content: &str) -> SqlResult<()> {
        let keys = texts_of(&mut self.sql, "PRAGMA foreign_keys")?
            .into_iter()
            .flatten()
            .next()
            .unwrap_or_else(|| "0".to_owned());
        let objects = schema_objects(&mut self.sql)?;
        self.sql
            .execute("PRAGMA foreign_keys = 0; BEGIN IMMEDIATE", &mut |_| {})?;
        for kind in ["trigger", "view", "table"] {
            for object in objects.iter().filter(|object| {
                object.kind == kind
                    && !object
                        .name
                        .get(..7)
                        .is_some_and(|start| start.eq_ignore_ascii_case("sqlite_"))
            }) {
                self.sql.execute(
                    &format!("DROP {kind} IF EXISTS {}", sqlite_name(&object.name)),
                    &mut |_| {},
                )?;
            }
        }
        self.sql.execute(content, &mut |_| {})?;
        self.sql.execute(
            &format!("COMMIT; PRAGMA foreign_keys = {keys}"),
            &mut |_| {},
        )
    }

    fn self_test(&mut self, console: &mut Console<'_>) -> Result<Step, String> {
        let tests = match texts_of(
            &mut self.sql,
            "SELECT tno, op, cmd, ans FROM selftest ORDER BY tno",
        ) {
            Ok(tests) => tests,
            Err(error) => return Ok(self.sql_failed(console, &error)),
        };
        let (mut ran, mut wrong) = (0, 0);
        let mut text = String::new();
        for test in &tests {
            let [number, action, command, expected] = test.as_slice() else {
                continue;
            };
            match action.as_str() {
                "memo" => text.push_str(&format!("{command}\n")),
                "run" => {
                    ran += 1;
                    let got = match texts_of(&mut self.sql, command) {
                        Ok(rows) => rows
                            .iter()
                            .map(|row| row.join(" "))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Err(error) => error.message().to_owned(),
                    };
                    if got != *expected {
                        wrong += 1;
                        text.push_str(&format!(
                            "{number}: Expected: [{expected}]\n{number}:      Got: [{got}]\n"
                        ));
                    }
                }
                other => {
                    return Err(format!(
                        "unknown operation \"{other}\" on selftest line {number}"
                    ));
                }
            }
        }
        text.push_str(&format!("{wrong} errors out of {ran} tests\n"));
        self.print(console, &text);
        Ok(Step::Continue(if wrong == 0 {
            Exit::Done
        } else {
            Exit::DatabaseError
        }))
    }

    fn content_hash(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let mut size = 224;
        let (mut with_schema, mut separate, mut pattern) = (false, false, None);
        for word in words {
            match word.trim_start_matches('-') {
                "schema" if word.starts_with('-') => with_schema = true,
                "sha3-224" => size = 224,
                "sha3-256" => size = 256,
                "sha3-384" => size = 384,
                "sha3-512" => size = 512,
                _ if word.starts_with('-') => return Err(format!("unknown option {word}")),
                _ => {
                    pattern = Some(*word);
                    separate = true;
                }
            }
        }
        match self.hash_lines(size, with_schema, separate, pattern) {
            Ok(text) => {
                self.print(console, &text);
                Ok(Step::Continue(Exit::Done))
            }
            Err(error) => Ok(self.sql_failed(console, &error)),
        }
    }

    fn hash_lines(
        &mut self,
        size: usize,
        with_schema: bool,
        separate: bool,
        pattern: Option<&str>,
    ) -> SqlResult<String> {
        let mut names: Vec<String> = schema_objects(&mut self.sql)?
            .into_iter()
            .filter(|object| object.kind == "table" && !object.name.starts_with("sqlite_"))
            .map(|object| object.name.to_lowercase())
            .collect();
        if with_schema {
            names.push("sqlite_schema".to_owned());
        }
        names.sort();
        if let Some(pattern) = pattern {
            names.retain(|name| {
                texts_of(
                    &mut self.sql,
                    &format!("SELECT {} LIKE {}", sqlite_text(name), sqlite_text(pattern)),
                )
                .is_ok_and(|rows| rows.first().is_some_and(|row| row == &["1"]))
            });
        }
        let digest = |content: &[u8]| -> String {
            let bytes: Vec<u8> = match size {
                256 => eggdb_crypto::sha3_256(&[content]).to_vec(),
                384 => eggdb_crypto::sha3_384(&[content]).to_vec(),
                512 => eggdb_crypto::sha3_512(&[content]).to_vec(),
                _ => eggdb_crypto::sha3_224(&[content]).to_vec(),
            };
            bytes.iter().map(|byte| format!("{byte:02x}")).collect()
        };
        let mut out = String::new();
        let mut content = Vec::new();
        for name in &names {
            let (hashed, asked) = if name == "sqlite_schema" {
                let sql = "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY name;";
                (sql.to_owned(), sql.to_owned())
            } else {
                let quoted = format!("\"{}\"", name.replace('"', "\"\""));
                (
                    format!("SELECT * FROM {quoted} NOT INDEXED;"),
                    format!("SELECT * FROM {quoted}"),
                )
            };
            content.extend_from_slice(format!("S{}:{hashed}", hashed.len()).as_bytes());
            for row in rows_of(&mut self.sql, &asked)? {
                content.push(b'R');
                for value in &row {
                    hash_piece(value, &mut content);
                }
            }
            if separate {
                out.push_str(&format!("{}|{name}\n", digest(&content)));
                content.clear();
            }
        }
        if !separate {
            out.push_str(&format!("{}\n", digest(&content)));
        }
        Ok(out)
    }

    fn settings_text(&self) -> String {
        let sqlite = &self.sqlite;
        let style = &sqlite.style;
        let mode = if sqlite.styled {
            style.mode.name()
        } else {
            self.mode.name()
        };
        let plans = match sqlite.plans {
            PlanPrinting::Off => "off",
            PlanPrinting::On => "on",
            PlanPrinting::Full => "full",
        };
        let widths: Vec<String> = style.widths.iter().map(i64::to_string).collect();
        let output = sqlite
            .output
            .as_ref()
            .map_or("stdout", |target| target.name.as_str());
        [
            ("echo", shown_switch(sqlite.echo).to_owned()),
            ("eqp", plans.to_owned()),
            ("explain", "auto".to_owned()),
            ("headers", shown_switch(style.shows_headers()).to_owned()),
            ("mode", mode.to_owned()),
            ("nullvalue", c_quoted(&style.null_text)),
            ("output", output.to_owned()),
            ("colseparator", c_quoted(&style.column_separator)),
            ("rowseparator", c_quoted(&style.row_separator)),
            ("stats", shown_switch(sqlite.shows_stats).to_owned()),
            ("width", widths.join(" ")),
            ("filename", self.file.clone()),
        ]
        .iter()
        .map(|(name, value)| format!("{name:>12}: {value}\n"))
        .collect()
    }

    fn list_tables(&mut self, console: &mut Console<'_>, words: &[&str]) -> Result<Step, String> {
        let condition = words.first().map_or_else(String::new, |pattern| {
            format!(" AND {}", condition_like("name", pattern))
        });
        let databases = match texts_of(&mut self.sql, "PRAGMA database_list") {
            Ok(databases) => databases,
            Err(error) => return Ok(self.sql_failed(console, &error)),
        };
        let mut names = Vec::new();
        for database in databases.iter().filter_map(|row| row.get(1)) {
            let prefix = if database == "main" {
                String::new()
            } else {
                format!("{database}.")
            };
            let sql = format!(
                "SELECT name FROM {}.sqlite_schema WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite__%' ESCAPE '_'{condition} ORDER BY name",
                sqlite_name(database)
            );
            match texts_of(&mut self.sql, &sql) {
                Ok(rows) => names.extend(
                    rows.into_iter()
                        .flatten()
                        .map(|name| format!("{prefix}{name}")),
                ),
                Err(error) if database == "main" => return Ok(self.sql_failed(console, &error)),
                Err(_) => {}
            }
        }
        names.sort();
        self.print(console, &in_columns(&names));
        Ok(Step::Continue(Exit::Done))
    }

    fn suggest_indexes(&mut self, console: &mut Console<'_>, statement: &str) -> Step {
        match self.suggested_indexes(statement) {
            Ok(text) => {
                self.print(console, &text);
                Step::Continue(Exit::Done)
            }
            Err(error) => self.sql_failed(console, &error),
        }
    }

    /// Tries candidate indexes on an empty copy of the schema, and answers those the plan of
    /// `statement` then uses, with that plan.
    fn suggested_indexes(&mut self, statement: &str) -> SqlResult<String> {
        let objects = schema_objects(&mut self.sql)?;
        let model = Database::in_memory().map_err(|error| {
            SqlError::new(eggdb_sql::SqlState::INTERNAL_ERROR, error.to_string())
        })?;
        let store = model.sql_store();
        let mut session = store.session(Dialect::Sqlite);
        for object in &objects {
            let _ = session.execute(&object.sql, &mut |_| {});
        }
        let used = names_in(statement);
        let mut candidates = Vec::new();
        for object in objects.iter().filter(|object| {
            object.kind == "table" && used.contains(&object.name.to_ascii_lowercase())
        }) {
            let columns: Vec<String> = table_columns(&mut session, &object.name)?
                .iter()
                .map(|column| column.name.to_ascii_lowercase())
                .collect();
            for list in compared_columns(statement, &columns).candidates() {
                candidates.push((object.name.clone(), list));
            }
        }
        candidates.truncate(MOST_CANDIDATE_INDEXES);
        let plan = format!("EXPLAIN QUERY PLAN {statement}");
        rows_of(&mut session, &plan)?;
        let mut made = Vec::new();
        for (number, (table, list)) in candidates.iter().enumerate() {
            let name = format!("{table}_idx_{number:08x}");
            let columns: Vec<String> = list.iter().map(|column| sqlite_name(column)).collect();
            let sql = format!(
                "CREATE INDEX {} ON {}({})",
                sqlite_name(&name),
                sqlite_name(table),
                columns.join(", ")
            );
            if session.execute(&sql, &mut |_| {}).is_ok() {
                made.push((name, sql));
            }
        }
        let rows = rows_of(&mut session, &plan)?;
        let details: Vec<String> = rows
            .iter()
            .filter_map(|row| Dialect::Sqlite.value_text(row.get(3)?))
            .collect();
        let chosen: Vec<String> = made
            .iter()
            .filter(|(name, _)| details.iter().any(|detail| detail.contains(name.as_str())))
            .map(|(_, sql)| format!("{sql};\n"))
            .collect();
        let indexes = if chosen.is_empty() {
            "(no new indexes)\n".to_owned()
        } else {
            chosen.concat()
        };
        Ok(format!("{indexes}\n{}\n\n", details.join("\n")))
    }
}

fn no_files() -> CopyFiles {
    CopyFiles {
        file_in: None,
        file_out: None,
        show_copy_tag: false,
    }
}

#[cfg(test)]
mod tests {
    use super::{ImportReader, in_columns, indented, named, plan_tree};
    use eggdb_sql::Value;

    #[test]
    fn commands_may_be_shortened_while_they_stay_clear() {
        assert_eq!(named(".tab").map(|command| command.name), Some(".tables"));
        assert_eq!(named(".q").map(|command| command.name), Some(".quit"));
        assert!(named(".e").is_none());
        assert!(named(".").is_none());
        assert!(named(".nope").is_none());
    }

    #[test]
    fn quoted_fields_keep_separators_quotes_and_line_ends() {
        let mut reader = ImportReader {
            text: "a,\"b,\"\"c\"\"\nd\"\r\n1,\nlast",
            at: 0,
            line: 1,
            column: ",",
            row: "\n",
            quotes: true,
        };
        assert_eq!(
            reader.record(),
            Some((1, vec!["a".to_owned(), "b,\"c\"\nd".to_owned()]))
        );
        assert_eq!(
            reader.record(),
            Some((3, vec!["1".to_owned(), String::new()]))
        );
        assert_eq!(reader.record(), Some((4, vec!["last".to_owned()])));
        assert_eq!(reader.record(), None);
    }

    #[test]
    fn names_fill_columns_downwards() {
        let names: Vec<String> = (0..5).map(|at| format!("{at}{}", "x".repeat(29))).collect();
        let text = in_columns(&names);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("0x") && lines[0].contains("  3x"));
        assert_eq!(in_columns(&[]), "");
    }

    #[test]
    fn a_plan_is_drawn_as_a_tree() {
        let row = |id, parent, detail: &str| {
            vec![
                Value::BigInt(id),
                Value::BigInt(parent),
                Value::BigInt(0),
                Value::Text(detail.to_owned()),
            ]
        };
        assert_eq!(
            plan_tree(&[
                row(2, 0, "SCAN a"),
                row(3, 0, "LIST SUBQUERY 1"),
                row(4, 3, "SCAN b")
            ]),
            "QUERY PLAN\n|--SCAN a\n`--LIST SUBQUERY 1\n   `--SCAN b\n"
        );
    }

    #[test]
    fn an_indented_table_has_a_column_a_line() {
        assert_eq!(
            indented("CREATE TABLE t(a INT, b DECIMAL(5,2) DEFAULT 'x,y')"),
            "CREATE TABLE t(\n  a INT,\n  b DECIMAL(5,2) DEFAULT 'x,y'\n)"
        );
    }
}
