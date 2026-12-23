//! Every run-time parameter PostgreSQL knows, with its type, unit, range, choices, context and
//! default, so that `SET`, `SHOW`, `pg_settings` and `ALTER ROLE`, `DATABASE` and `SYSTEM ... SET`
//! take and refuse the values PostgreSQL does.

use crate::error::{SqlError, SqlResult, SqlState};
use std::sync::OnceLock;

const TABLE: &str = include_str!("postgresql_settings.txt");

const CATEGORIES: [&str; 48] = [
    "Client Connection Defaults / Locale and Formatting",
    "Client Connection Defaults / Other Defaults",
    "Client Connection Defaults / Shared Library Preloading",
    "Client Connection Defaults / Statement Behavior",
    "Version and Platform Compatibility / Other Platforms and Clients",
    "Version and Platform Compatibility / Previous PostgreSQL Versions",
    "Connections and Authentication / Authentication",
    "Connections and Authentication / Connection Settings",
    "Connections and Authentication / SSL",
    "Connections and Authentication / TCP Settings",
    "Developer Options",
    "Error Handling",
    "File Locations",
    "Lock Management",
    "Reporting and Logging / What to Log",
    "Reporting and Logging / When to Log",
    "Reporting and Logging / Where to Log",
    "Preset Options",
    "Reporting and Logging / Process Title",
    "Query Tuning / Planner Cost Constants",
    "Query Tuning / Genetic Query Optimizer",
    "Query Tuning / Planner Method Configuration",
    "Query Tuning / Other Planner Options",
    "Replication / Primary Server",
    "Replication / Sending Servers",
    "Replication / Standby Servers",
    "Replication / Subscribers",
    "Resource Usage / Background Writer",
    "Resource Usage / Disk",
    "Resource Usage / I/O",
    "Resource Usage / Kernel Resources",
    "Resource Usage / Memory",
    "Resource Usage / Worker Processes",
    "Statistics / Cumulative Query and Index Statistics",
    "Statistics / Monitoring",
    "Ungrouped",
    "Vacuuming / Automatic Vacuuming",
    "Vacuuming / Cost-Based Vacuum Delay",
    "Vacuuming / Default Behavior",
    "Vacuuming / Freezing",
    "Write-Ahead Log / Archive Recovery",
    "Write-Ahead Log / Archiving",
    "Write-Ahead Log / Checkpoints",
    "Write-Ahead Log / Recovery",
    "Write-Ahead Log / Recovery Target",
    "Write-Ahead Log / Settings",
    "Write-Ahead Log / Summarization",
    "Customized Options",
];

/// What a setting that EggDB only remembers says about itself.
const KEPT: &str = "Accepted and shown for the programs that set it; EggDB works without it.";

/// The settings outside `settings::KNOWN` that change what EggDB does.
const ACTING: [(&str, &str); 26] = [
    ("array_nulls", "Reads an unquoted NULL in an array's text as a null element."),
    ("auth_delay.milliseconds", "The least time a failed sign-in waits before it is answered."),
    ("auto_explain.log_format", "The format of the plans auto_explain logs."),
    ("auto_explain.log_min_duration", "Logs the plan of every statement that runs at least this long; -1 logs none."),
    ("auto_explain.sample_rate", "The share of statements whose plans auto_explain may log."),
    ("default_transaction_deferrable", "The deferrable status new transactions show; every reader has its own snapshot, so none ever waits."),
    ("enable_bitmapscan", "Together with enable_indexscan: whether a table is read through its indexes."),
    ("enable_hashjoin", "Lets a join that could look rows up by a key build a hash table instead."),
    ("enable_indexscan", "Together with enable_bitmapscan: whether a table is read through its indexes."),
    ("enable_nestloop", "Lets a join look rows up by a key; without it, it builds a hash table."),
    ("enable_seqscan", "Without it, a sorted query reads any index that has its order, however many rows it reads."),
    ("enable_sort", "Without it, a sorted query reads any index that has its order, however many rows it reads."),
    ("event_triggers", "Fires event triggers."),
    ("idle_session_timeout", "Ends a connection that has been idle this long outside a transaction."),
    ("log_connections", "Writes a line to the server's log for every connection."),
    ("log_disconnections", "Writes a line to the server's log when a connection ends."),
    ("log_duration", "Writes the time of every statement to the server's log."),
    ("log_min_error_statement", "Writes the statements that fail to the server's log when it is error or lower."),
    ("log_statement", "Which statements the server's log gets as they start."),
    ("passwordcheck.min_password_length", "The fewest characters passwordcheck accepts in a password, when a preload library setting names it."),
    ("quote_all_identifiers", "Quotes every name quote_ident and format's %I write."),
    ("session_replication_role", "With replica, triggers and foreign keys leave this session's changes alone, as when they come from another server."),
    ("transaction_deferrable", "The deferrable status of the running transaction; every reader has its own snapshot, so none ever waits."),
    ("transform_null_equals", "Reads x = NULL as x IS NULL."),
    ("wal_level", "Every change can be decoded, so logical replication works without a restart."),
    ("xmlbinary", "How the XML mapping functions write bytea values."),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Boolean,
    Integer,
    Real,
    Text,
    Choice,
}

/// When a setting may be changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Context {
    User,
    Superuser,
    Reload,
    Restart,
    Internal,
    Connection,
    SuperuserConnection,
}

impl Context {
    /// Its name in `pg_settings.context`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Superuser => "superuser",
            Self::Reload => "sighup",
            Self::Restart => "postmaster",
            Self::Internal => "internal",
            Self::Connection => "backend",
            Self::SuperuserConnection => "superuser-backend",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Parameter {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) unit: &'static str,
    pub(crate) context: Context,
    pub(crate) category: &'static str,
    flags: &'static str,
    pub(crate) least: &'static str,
    pub(crate) most: &'static str,
    choices: &'static str,
    default: &'static str,
}

fn parsed(line: &'static str) -> Option<Parameter> {
    let mut fields = line.split('|');
    let name = fields.next()?;
    let kind = match fields.next()? {
        "b" => Kind::Boolean,
        "i" => Kind::Integer,
        "r" => Kind::Real,
        "s" => Kind::Text,
        _ => Kind::Choice,
    };
    let unit = fields.next()?;
    let context = match fields.next()? {
        "u" => Context::User,
        "s" => Context::Superuser,
        "h" => Context::Reload,
        "p" => Context::Restart,
        "b" => Context::Connection,
        "k" => Context::SuperuserConnection,
        _ => Context::Internal,
    };
    let category = fields
        .next()?
        .parse::<usize>()
        .ok()
        .and_then(|at| CATEGORIES.get(at))?;
    Some(Parameter {
        name,
        kind,
        unit,
        context,
        category,
        flags: fields.next()?,
        least: fields.next()?,
        most: fields.next()?,
        choices: fields.next()?,
        default: fields.next()?,
    })
}

/// Every parameter, in the order of its lower-case name.
pub(crate) fn all() -> &'static [Parameter] {
    static PARAMETERS: OnceLock<Vec<Parameter>> = OnceLock::new();
    PARAMETERS.get_or_init(|| TABLE.lines().filter_map(parsed).collect())
}

/// The parameter `name` names, whatever its case.
pub(crate) fn named(name: &str) -> Option<&'static Parameter> {
    let order = |known: &str| {
        known
            .bytes()
            .map(|byte| byte.to_ascii_lowercase())
            .cmp(name.bytes().map(|byte| byte.to_ascii_lowercase()))
    };
    let parameters = all();
    parameters
        .binary_search_by(|parameter| order(parameter.name))
        .ok()
        .and_then(|at| parameters.get(at))
}

const MEMORY_UNITS: [(&str, f64); 5] = [
    ("TB", 1_099_511_627_776.0),
    ("GB", 1_073_741_824.0),
    ("MB", 1_048_576.0),
    ("kB", 1024.0),
    ("B", 1.0),
];

const TIME_UNITS: [(&str, f64); 6] = [
    ("d", 86_400_000_000.0),
    ("h", 3_600_000_000.0),
    ("min", 60_000_000.0),
    ("s", 1_000_000.0),
    ("ms", 1000.0),
    ("us", 1.0),
];

enum Unreadable {
    NotANumber,
    WrongUnit,
    TooLarge,
}

fn number_prefix(text: &str) -> Option<(f64, &str)> {
    let digits_from = usize::from(text.starts_with(['-', '+']));
    let negative = text.starts_with('-');
    let unsigned = text.get(digits_from..)?;
    let based = |digits: &str, base: u32| {
        let end = digits
            .find(|character: char| !character.is_digit(base))
            .unwrap_or(digits.len());
        let value = u64::from_str_radix(digits.get(..end)?, base).ok()?;
        Some((value as f64, digits.len() - end))
    };
    let whole_digits = unsigned
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(unsigned.len());
    let next = unsigned.get(whole_digits..).and_then(|rest| rest.chars().next());
    let found = if let Some(digits) = unsigned.strip_prefix("0x").or_else(|| unsigned.strip_prefix("0X")) {
        based(digits, 16)
    } else if whole_digits > 1 && unsigned.starts_with('0') && !matches!(next, Some('.' | 'e' | 'E')) {
        based(unsigned, 8)
    } else {
        let bytes = unsigned.as_bytes();
        let digits_after = |from: usize| {
            bytes
                .iter()
                .skip(from)
                .take_while(|byte| byte.is_ascii_digit())
                .count()
        };
        let mut end = whole_digits;
        if bytes.get(end) == Some(&b'.') {
            end += 1 + digits_after(end + 1);
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'-' | b'+')));
            let digits = digits_after(end + 1 + sign);
            if digits > 0 {
                end += 1 + sign + digits;
            }
        }
        let value: f64 = unsigned.get(..end)?.parse().ok()?;
        Some((value, unsigned.len() - end))
    };
    let (value, left) = found?;
    let rest = text.get(text.len() - left..)?;
    Some((if negative { -value } else { value }, rest))
}

fn unit_size(unit: &str) -> Option<(f64, bool)> {
    if unit == "8kB" {
        return Some((8192.0, true));
    }
    MEMORY_UNITS
        .iter()
        .find(|(name, _)| *name == unit)
        .map(|(_, size)| (*size, true))
        .or_else(|| {
            TIME_UNITS
                .iter()
                .find(|(name, _)| *name == unit)
                .map(|(_, size)| (*size, false))
        })
}

/// A number the way C's `%g` writes it, which `SHOW` answers with.
fn general(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let scientific = format!("{value:.5e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trimmed = |text: &str| {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text.to_owned()
        }
    };
    if (-4..6).contains(&exponent) {
        let decimals = usize::try_from(5 - exponent).unwrap_or(0);
        trimmed(&format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trimmed(mantissa), exponent.abs())
    }
}

impl Parameter {
    /// The value it has before anybody sets it, as `SHOW` writes it.
    pub(crate) fn default_value(&self) -> String {
        self.shown(self.default)
    }

    /// What it does here, for `pg_settings.short_desc`.
    pub(crate) fn description(&self) -> &'static str {
        ACTING
            .iter()
            .find(|(name, _)| *name == self.name)
            .map_or(KEPT, |(_, description)| description)
    }

    pub(crate) fn is_shown_by_show_all(&self) -> bool {
        !self.flags.contains('S')
    }

    pub(crate) fn is_reset_by_reset_all(&self) -> bool {
        !self.flags.contains('A')
    }

    /// Its flags as `pg_settings_get_flags` names them.
    pub(crate) fn flag_names(&self) -> Vec<&'static str> {
        [
            ('E', "EXPLAIN"),
            ('R', "NO_RESET"),
            ('A', "NO_RESET_ALL"),
            ('S', "NO_SHOW_ALL"),
            ('N', "NOT_IN_SAMPLE"),
            ('C', "RUNTIME_COMPUTED"),
        ]
        .into_iter()
        .filter(|(flag, _)| self.flags.contains(*flag))
        .map(|(_, name)| name)
        .collect()
    }

    /// Its type as `pg_settings.vartype` names it.
    pub(crate) fn type_name(&self) -> &'static str {
        match self.kind {
            Kind::Boolean => "bool",
            Kind::Integer => "integer",
            Kind::Real => "real",
            Kind::Text => "string",
            Kind::Choice => "enum",
        }
    }

    /// The values a choice may have, without their other spellings.
    pub(crate) fn choices(&self) -> Vec<&'static str> {
        if self.kind != Kind::Choice {
            return Vec::new();
        }
        self.choices
            .split(',')
            .filter(|choice| !choice.contains('='))
            .collect()
    }

    fn choice(&self, value: &str) -> Option<&'static str> {
        self.choices.split(',').find_map(|choice| {
            let (spelling, meaning) = choice.split_once('=').unwrap_or((choice, choice));
            spelling.eq_ignore_ascii_case(value).then_some(meaning)
        })
    }

    fn invalid(&self, value: &str) -> SqlError {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{}\": \"{value}\"", self.name),
        )
    }

    fn number(&self, value: &str) -> Result<f64, Unreadable> {
        let text = value.trim();
        let (number, rest) = number_prefix(text).ok_or(Unreadable::NotANumber)?;
        let unit = rest.trim();
        let number = if unit.is_empty() {
            number
        } else {
            let (base, is_memory) = unit_size(self.unit).ok_or(Unreadable::NotANumber)?;
            let (written, written_is_memory) = unit_size(unit)
                .filter(|_| unit != "8kB")
                .ok_or(Unreadable::WrongUnit)?;
            if is_memory != written_is_memory {
                return Err(Unreadable::WrongUnit);
            }
            number * written / base
        };
        let number = if self.kind == Kind::Integer {
            number.round_ties_even()
        } else {
            number
        };
        if !number.is_finite()
            || (self.kind == Kind::Integer && !(-2_147_483_648.0..=2_147_483_647.0).contains(&number))
        {
            return Err(Unreadable::TooLarge);
        }
        Ok(number)
    }

    fn checked_number(&self, value: &str) -> SqlResult<f64> {
        let number = self.number(value).map_err(|unreadable| {
            let error = self.invalid(value);
            match unreadable {
                Unreadable::NotANumber => error,
                Unreadable::TooLarge => error.with_hint("Value exceeds integer range."),
                Unreadable::WrongUnit => error.with_hint(match unit_size(self.unit) {
                    Some((_, true)) => {
                        "Valid units for this parameter are \"B\", \"kB\", \"MB\", \"GB\", and \"TB\"."
                    }
                    _ => {
                        "Valid units for this parameter are \"us\", \"ms\", \"s\", \"min\", \"h\", and \"d\"."
                    }
                }),
            }
        })?;
        let bound = |text: &str| text.parse::<f64>().ok();
        let below = bound(self.least).is_some_and(|least| number < least);
        let above = bound(self.most).is_some_and(|most| number > most);
        if below || above {
            let unit = if self.unit.is_empty() {
                String::new()
            } else {
                format!(" {}", self.unit)
            };
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(
                    "{}{unit} is outside the valid range for parameter \"{}\" ({}{unit} .. {}{unit})",
                    self.written(number),
                    self.name,
                    self.least,
                    self.most
                ),
            ));
        }
        Ok(number)
    }

    fn written(&self, number: f64) -> String {
        if self.kind == Kind::Integer {
            format!("{number:.0}")
        } else {
            general(number)
        }
    }

    /// `value` checked and written the way `SHOW` answers it: `64MB` for 65536 kB.
    pub(crate) fn checked(&self, value: &str) -> SqlResult<String> {
        match self.kind {
            Kind::Text => Ok(value.to_owned()),
            Kind::Boolean => match crate::settings::boolean_setting(value) {
                Some(true) => Ok("on".to_owned()),
                Some(false) => Ok("off".to_owned()),
                None => Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("parameter \"{}\" requires a Boolean value", self.name),
                )),
            },
            Kind::Choice => self
                .choice(value)
                .map(str::to_owned)
                .ok_or_else(|| {
                    self.invalid(value)
                        .with_hint(format!("Available values: {}.", self.choices().join(", ")))
                }),
            Kind::Integer | Kind::Real => self
                .checked_number(value)
                .map(|number| self.number_shown(number)),
        }
    }

    fn shown(&self, base: &str) -> String {
        match (self.kind, base.parse::<f64>()) {
            (Kind::Integer | Kind::Real, Ok(number)) => self.number_shown(number),
            _ => base.to_owned(),
        }
    }

    fn number_shown(&self, number: f64) -> String {
        if matches!(self.name, "data_directory_mode" | "log_file_mode" | "unix_socket_permissions") {
            return format!("{:04o}", number as i64);
        }
        let Some((base, is_memory)) = unit_size(self.unit).filter(|_| number > 0.0) else {
            return self.written(number);
        };
        let whole = number * base;
        let units: &[(&str, f64)] = if is_memory { &MEMORY_UNITS } else { &TIME_UNITS };
        units
            .iter()
            .map(|(name, size)| (name, whole / size))
            .find(|(_, count)| *count >= 1.0 && (count - count.round()).abs() < 1e-8 * count)
            .map_or_else(
                || format!("{}{}", self.written(number), self.unit),
                |(name, count)| format!("{}{name}", self.written(count.round())),
            )
    }

    /// A value `SHOW` answers with, in the parameter's own unit, as `pg_settings.setting` has it.
    pub(crate) fn in_base_unit(&self, shown: &str) -> String {
        if !matches!(self.kind, Kind::Integer | Kind::Real) {
            return shown.to_owned();
        }
        match self.number(shown) {
            Ok(_) if self.unit.is_empty() && shown.starts_with('0') && shown.len() > 1 => shown.to_owned(),
            Ok(number) => self.written(number),
            Err(_) => shown.to_owned(),
        }
    }

    /// The default in the parameter's own unit.
    pub(crate) fn default_in_base_unit(&self) -> &'static str {
        self.default
    }

    /// Why a statement may not change it now, whoever runs it.
    pub(crate) fn refusal(&self) -> Option<SqlError> {
        let why = match self.context {
            Context::User | Context::Superuser => return None,
            Context::Internal => "cannot be changed",
            Context::Restart => "cannot be changed without restarting the server",
            Context::Reload => "cannot be changed now",
            Context::Connection | Context::SuperuserConnection => {
                "cannot be set after connection start"
            }
        };
        Some(SqlError::new(
            SqlState::CANT_CHANGE_RUNTIME_PARAM,
            format!("parameter \"{}\" {why}", self.name),
        ))
    }
}

/// Refuses a value `ALTER ROLE`, `ALTER DATABASE` or `ALTER SYSTEM ... SET` may not store.
pub(crate) fn check_stored(name: &str, value: Option<&str>, for_the_server: bool) -> SqlResult<()> {
    crate::settings::check_parameter_name(name)?;
    let Some(parameter) = named(name) else {
        return Ok(());
    };
    let refused = match parameter.context {
        Context::Reload | Context::Restart => !for_the_server,
        Context::Internal => true,
        _ => false,
    };
    if refused && let Some(error) = parameter.refusal() {
        return Err(error);
    }
    match value {
        Some(value) => parameter.checked(value).map(drop),
        None => Ok(()),
    }
}

fn is_off(name: &str) -> bool {
    crate::pg_catalog::statement_settings().is_switched_off(name)
}

/// Whether the session gave up reading tables through their indexes (`enable_indexscan` and
/// `enable_bitmapscan` both off).
pub(crate) fn index_reads_are_off() -> bool {
    let settings = crate::pg_catalog::statement_settings();
    settings.is_switched_off("enable_indexscan") && settings.is_switched_off("enable_bitmapscan")
}

/// Whether a join may look its rows up by a key.
pub(crate) fn key_lookups_are_on() -> bool {
    !is_off("enable_nestloop") && !index_reads_are_off()
}

/// Whether a join that can look rows up by a key may build a hash table instead.
pub(crate) fn hash_joins_are_on() -> bool {
    !is_off("enable_hashjoin")
}

/// Whether an index that has the wanted order is read however many rows that is.
pub(crate) fn avoids_sorting() -> bool {
    let settings = crate::pg_catalog::statement_settings();
    settings.is_switched_off("enable_sort") || settings.is_switched_off("enable_seqscan")
}

/// Whether this session applies another server's changes (`session_replication_role` is
/// `replica`), so ordinary triggers and foreign keys leave them alone.
pub(crate) fn applies_replicated_changes() -> bool {
    crate::pg_catalog::statement_settings().replaced_value("session_replication_role") == Some("replica")
}

/// Whether `quote_ident` quotes names that would not need it.
pub(crate) fn quotes_every_identifier() -> bool {
    crate::pg_catalog::statement_settings().replaced_value("quote_all_identifiers") == Some("on")
}

/// Whether an unquoted `NULL` in an array's text is a null element.
pub(crate) fn arrays_have_nulls() -> bool {
    !is_off("array_nulls")
}

/// Whether `XML` mapping writes `bytea` values in hexadecimal instead of base64.
pub(crate) fn xml_writes_hexadecimal() -> bool {
    crate::pg_catalog::statement_settings().replaced_value("xmlbinary") == Some("hex")
}

/// The rows of `pg_config`: what this program was built as.
pub(crate) fn build_configuration() -> Vec<(&'static str, String)> {
    let program = std::env::current_exe().ok();
    let folder = program
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|folder| folder.display().to_string())
        .unwrap_or_default();
    let unrecorded = || "not recorded".to_owned();
    vec![
        ("BINDIR", folder.clone()),
        ("DOCDIR", folder.clone()),
        ("HTMLDIR", folder.clone()),
        ("INCLUDEDIR", folder.clone()),
        ("PKGINCLUDEDIR", folder.clone()),
        ("INCLUDEDIR-SERVER", folder.clone()),
        ("LIBDIR", folder.clone()),
        ("PKGLIBDIR", folder.clone()),
        ("LOCALEDIR", folder.clone()),
        ("MANDIR", folder.clone()),
        ("SHAREDIR", folder.clone()),
        ("SYSCONFDIR", folder.clone()),
        ("PGXS", unrecorded()),
        ("CONFIGURE", unrecorded()),
        ("CC", "rustc".to_owned()),
        ("CPPFLAGS", unrecorded()),
        ("CFLAGS", unrecorded()),
        ("CFLAGS_SL", unrecorded()),
        ("LDFLAGS", unrecorded()),
        ("LDFLAGS_EX", unrecorded()),
        ("LDFLAGS_SL", unrecorded()),
        ("LIBS", unrecorded()),
        (
            "VERSION",
            format!(
                "PostgreSQL {} compatible (EggDB {})",
                crate::settings::POSTGRESQL_COMPATIBLE_VERSION,
                env!("CARGO_PKG_VERSION")
            ),
        ),
    ]
}
