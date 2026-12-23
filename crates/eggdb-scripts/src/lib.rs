//! EggDB's own interpreters of Python, JavaScript, Perl and Tcl, and Lua's from `eggdb-lua`, for
//! functions written in those languages (#360). A script reaches nothing but the [`Host`] it runs against: there are no
//! files, no network, no processes and no modules from outside. Every run has a budget of steps
//! and a ceiling on memory, so a hostile script is an error and never a hang or a crash.
//!
//! Written from the languages' public references; `NOTICE.md` names them.

mod calendar;
mod counted;
mod decimal;
mod exchange;
mod javascript;
mod json;
mod lua;
mod machine;
mod pattern;
mod perl;
mod python;
mod tcl;
mod text;

pub use exchange::{data_of_json, json_of, text_of};

use std::fmt;

/// A language this crate runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    /// Python 3, as PL/Python functions are written.
    Python,
    /// JavaScript, as PL/v8 functions are written.
    JavaScript,
    /// Perl 5, as PL/Perl functions are written.
    Perl,
    /// Tcl 8, as PL/Tcl functions are written.
    Tcl,
    /// Lua 5.1, as PL/Lua functions are written.
    Lua,
}

/// A value that passes between a script and its host.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Data {
    /// SQL's NULL.
    #[default]
    Null,
    /// A truth value.
    Boolean(bool),
    /// An integer.
    Integer(i64),
    /// A floating-point number.
    Float(f64),
    /// An exact decimal number, as its text.
    Decimal(String),
    /// Text.
    Text(String),
    /// A date or a time, as milliseconds since 1970 in UTC and as its text.
    Moment(f64, String),
    /// Bytes.
    Bytes(Vec<u8>),
    /// A subroutine a script kept for its next calls, as its source.
    Code(String),
    /// An array.
    List(Vec<Data>),
    /// A row or a JSON object: names with values, in order.
    Map(Vec<(String, Data)>),
}

impl Data {
    /// The value `name` has in a [`Data::Map`].
    pub fn get(&self, name: &str) -> Option<&Data> {
        match self {
            Self::Map(entries) => entries.iter().find(|(known, _)| known == name).map(|(_, value)| value),
            _ => None,
        }
    }
}

/// A statement a script asks its host to run.
#[derive(Debug, Clone, Copy)]
pub struct QueryRequest<'q> {
    /// The statement, with `$1`, `$2` and so on for its arguments.
    pub sql: &'q str,
    /// The arguments.
    pub arguments: &'q [Data],
    /// The arguments' types, when the statement was prepared with them.
    pub types: &'q [String],
    /// The most rows wanted.
    pub limit: Option<u64>,
}

/// What a statement answered.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryAnswer {
    /// The command tag's word, such as `SELECT`.
    pub command: String,
    /// How many rows the statement returned or changed.
    pub processed: u64,
    /// The result's columns; `None` for a statement that returns no rows.
    pub columns: Option<Vec<String>>,
    /// The columns' type numbers.
    pub column_types: Vec<u32>,
    /// The rows.
    pub rows: Vec<Vec<Data>>,
}

/// Why the host refused what a script asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostError {
    /// The SQLSTATE.
    pub sqlstate: String,
    /// The message.
    pub message: String,
    /// More about it.
    pub detail: Option<String>,
    /// What to do about it.
    pub hint: Option<String>,
    /// Whether the script must stop, whatever it catches: a cancelled statement.
    pub is_final: bool,
}

/// How serious a message of a script is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// For developers.
    Debug,
    /// For the server's log.
    Log,
    /// What the user asked to see.
    Info,
    /// Something to know.
    Notice,
    /// Something that may be wrong.
    Warning,
}

/// What a script runs against: the database's session.
pub trait Host {
    /// Runs one statement.
    fn query(&mut self, request: &QueryRequest<'_>) -> Result<QueryAnswer, HostError>;
    /// Checks that a statement parses, as preparing it does.
    fn check_query(&mut self, sql: &str) -> Result<(), HostError>;
    /// Sends a message.
    fn report(&mut self, severity: Severity, error: &HostError);
    /// Starts a subtransaction.
    fn begin_subtransaction(&mut self) -> Result<(), HostError>;
    /// Ends the newest subtransaction, keeping or undoing its changes.
    fn end_subtransaction(&mut self, keeps: bool) -> Result<(), HostError>;
    /// Calls a function of the database by name, for `find_function`.
    fn call_function(&mut self, name: &str, arguments: &[Data]) -> Result<Data, HostError>;
    /// A random number from 0 up to 1.
    fn random(&mut self) -> f64;
    /// The time in seconds since 1970.
    fn now(&mut self) -> f64;
    /// The name of a SQLSTATE's condition, such as `unique_violation` for `23505`.
    fn condition_name(&mut self, sqlstate: &str) -> Option<String>;
    /// The SQLSTATE of a condition's name.
    fn condition_sqlstate(&mut self, name: &str) -> Option<String>;
    /// Fails when the statement was cancelled.
    fn interrupted(&mut self) -> Result<(), HostError>;
    /// Fails when the thread has too little stack left for one more call.
    fn check_stack(&mut self) -> Result<(), HostError> {
        Ok(())
    }
}

/// Why a script failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptError {
    /// The message.
    pub message: String,
    /// The SQLSTATE it gave, or the one that fits.
    pub sqlstate: String,
    /// More about it.
    pub detail: Option<String>,
    /// What to do about it.
    pub hint: Option<String>,
    /// The line it happened on, from 1; 0 when none applies.
    pub line: u32,
}

const SYNTAX_ERROR: &str = "42601";
const EXTERNAL_ROUTINE_ERROR: &str = "38000";
const LIMIT_EXCEEDED: &str = "54000";

impl ScriptError {
    pub(crate) fn syntax(line: u32, message: impl Into<String>) -> Self {
        Self { message: message.into(), sqlstate: SYNTAX_ERROR.to_owned(), line, ..Self::default() }
    }

    pub(crate) fn raised(line: u32, message: impl Into<String>) -> Self {
        Self { message: message.into(), sqlstate: EXTERNAL_ROUTINE_ERROR.to_owned(), line, ..Self::default() }
    }

    pub(crate) fn limit(line: u32, message: impl Into<String>) -> Self {
        Self { message: message.into(), sqlstate: LIMIT_EXCEEDED.to_owned(), line, ..Self::default() }
    }

    pub(crate) fn of_host(error: HostError, line: u32) -> Self {
        Self { message: error.message, sqlstate: error.sqlstate, detail: error.detail, hint: error.hint, line }
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ScriptError {}

/// What one run may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most steps.
    pub steps: u64,
    /// The most bytes its values may take.
    pub bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { steps: 2_000_000_000, bytes: 256 << 20 }
    }
}

/// What a function's calls leave for its next ones in the session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Shared {
    /// What this function kept: PL/Python's `SD`, PL/Tcl's `GD`.
    pub function: Vec<(String, Data)>,
    /// What every function of the language kept: `GD`, `%_SHARED`, PL/v8's `globalThis`.
    pub session: Vec<(String, Data)>,
}

/// One argument of a call.
#[derive(Debug, Clone, PartialEq)]
pub struct Argument {
    /// Its name, when the function gave it one.
    pub name: Option<String>,
    /// Its value.
    pub value: Data,
}

/// One call of a script.
#[derive(Debug, Clone, Default)]
pub struct Invocation<'s> {
    /// The function's body.
    pub source: &'s str,
    /// The arguments.
    pub arguments: Vec<Argument>,
    /// What fired the function when it is a trigger function: `name`, `relid`, `table_name`,
    /// `table_schema`, `event`, `when`, `level`, `new`, `old`, `args` and `columns`.
    pub trigger: Option<Data>,
    /// Whether the function returns a set of rows.
    pub returns_set: bool,
    /// Whether what it returns is a row: Tcl's lists of names and values are read as one then.
    pub returns_row: bool,
}

/// What a call returned.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    /// The value it returned.
    pub value: Data,
    /// The rows it gave one at a time.
    pub rows: Vec<Data>,
    /// The row a trigger function wants stored instead of the one it was given.
    pub new_row: Option<Data>,
    /// Whether a trigger function wants the change of this row left out.
    pub skips_row: bool,
}

/// Checks that `source` parses as a function's body.
pub fn check(language: Language, source: &str) -> Result<(), ScriptError> {
    match language {
        Language::Python => python::check(source),
        Language::JavaScript => javascript::check(source),
        Language::Perl => perl::check(source),
        Language::Tcl => tcl::check(source),
        Language::Lua => lua::check(source),
    }
}

/// Runs a function's body.
pub fn run(
    language: Language,
    invocation: &Invocation<'_>,
    shared: &mut Shared,
    limits: Limits,
    host: &mut dyn Host,
) -> Result<Outcome, ScriptError> {
    match language {
        Language::Python => python::run(invocation, shared, limits, host),
        Language::JavaScript => javascript::run(invocation, shared, limits, host),
        Language::Perl => perl::run(invocation, shared, limits, host),
        Language::Tcl => tcl::run(invocation, shared, limits, host),
        Language::Lua => lua::run(invocation, shared, limits, host),
    }
}

/// `text` as an SQL string literal.
pub(crate) fn quote_literal(text: &str) -> String {
    let doubled = text.replace('\'', "''");
    if doubled.contains('\\') {
        format!("E'{}'", doubled.replace('\\', "\\\\"))
    } else {
        format!("'{doubled}'")
    }
}

/// `name` as an SQL identifier, quoted when it has to be.
pub(crate) fn quote_ident(name: &str) -> String {
    const RESERVED: [&str; 40] = [
        "all", "and", "any", "array", "as", "asc", "both", "case", "check", "column", "constraint", "create", "default",
        "desc", "distinct", "do", "else", "end", "except", "false", "for", "foreign", "from", "grant", "group", "having",
        "in", "limit", "not", "null", "or", "order", "primary", "references", "select", "table", "then", "true", "user",
        "where",
    ];
    let is_plain = name.starts_with(|first: char| first.is_ascii_lowercase() || first == '_')
        && name.chars().all(|letter| letter.is_ascii_lowercase() || letter.is_ascii_digit() || letter == '_')
        && !RESERVED.contains(&name);
    if is_plain { name.to_owned() } else { format!("\"{}\"", name.replace('"', "\"\"")) }
}

#[cfg(test)]
mod tests;
