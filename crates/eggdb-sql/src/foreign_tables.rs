//! PostgreSQL's foreign data statements over `eggdb_foreign` (D229, D916, #360): `CREATE SERVER`
//! names a source, `CREATE USER MAPPING` says as whom each role reads it, and `CREATE FOREIGN
//! TABLE` declares columns over a query on it. A foreign table is a view that reads the source on
//! every use; one on a PostgreSQL-compatible server also takes writes.

use crate::ast::{Expr, ExprKind, GeneratedTable, Literal, Name, Select};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::execute::TableCache;
use crate::json::Json;
use crate::remote_queries::percent_encoded;
use crate::sqlserver_security::{literal, qualified};
use crate::store::KeyValueRead;

pub(crate) const SERVERS_TABLE: &str = "eggdb_internal.foreign_servers";
pub(crate) const TABLES_TABLE: &str = "eggdb_internal.foreign_tables";
pub(crate) const OPTIONS_TABLE: &str = "eggdb_internal.foreign_options";
pub(crate) const CREATE_REGISTRY: &str = "CREATE SCHEMA IF NOT EXISTS eggdb_internal; \
     CREATE TABLE IF NOT EXISTS eggdb_internal.foreign_servers (name text PRIMARY KEY, wrapper text NOT NULL, source text NOT NULL); \
     CREATE TABLE IF NOT EXISTS eggdb_internal.foreign_tables (name text PRIMARY KEY, server text NOT NULL); \
     CREATE TABLE IF NOT EXISTS eggdb_internal.foreign_options (kind text, object text, options text NOT NULL, PRIMARY KEY (kind, object))";
const ROW_ALIAS: &str = "eggdb_foreign_row";
const FOREIGN_READ: &str = "eggdb_foreign";
const SERVER_SOURCE: &str = "server:";
const POSTGRESQL_WRAPPERS: [&str; 4] = ["postgres_fdw", "dblink_fdw", "eggdb", "eggdb_fdw"];
/// The role name of `CREATE USER MAPPING FOR PUBLIC`.
pub(crate) const PUBLIC: &str = "";

/// What a row of the options table describes.
pub(crate) mod kind {
    /// A foreign data wrapper's options.
    pub(crate) const WRAPPER: &str = "wrapper";
    /// A server's options.
    pub(crate) const SERVER: &str = "server";
    /// The server an identity in a foreign table's view stands for.
    pub(crate) const IDENTITY: &str = "identity";
    /// A user mapping's options, by [`super::mapping_object`].
    pub(crate) const MAPPING: &str = "mapping";
    /// A foreign table's options.
    pub(crate) const TABLE: &str = "table";
    /// A foreign table's columns with their types, in order.
    pub(crate) const COLUMNS: &str = "columns";
    /// A foreign table's columns' options, by [`super::column_object`].
    pub(crate) const COLUMN: &str = "column";
    /// Who owns a server.
    pub(crate) const OWNER: &str = "owner";
}

pub(crate) type Options = Vec<(String, String)>;

/// How an `OPTIONS` list changes one option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OptionChange {
    Add(String, String),
    Set(String, String),
    Drop(String),
}

/// A foreign table's column: its type as written, and its options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForeignColumn {
    pub(crate) name: String,
    pub(crate) type_text: String,
    pub(crate) options: Options,
    /// What `INSERT` puts in the column when it gives no value, as SQL text.
    pub(crate) default: Option<String>,
}

impl ForeignColumn {
    pub(crate) fn plain(name: &str, type_text: &str) -> Self {
        Self {
            name: name.to_owned(),
            type_text: type_text.to_owned(),
            options: Vec::new(),
            default: None,
        }
    }

    /// The column's name on the server.
    pub(crate) fn remote_name(&self) -> &str {
        option(&self.options, "column_name").unwrap_or(&self.name)
    }

    /// Whether the column is part of what tells the server's rows apart.
    pub(crate) fn is_key(&self) -> bool {
        option(&self.options, "key").is_some_and(is_true)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AlterForeignTableAction {
    Options(Vec<OptionChange>),
    AddColumn(ForeignColumn),
    DropColumn {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    ColumnType {
        name: String,
        type_text: String,
    },
    ColumnOptions {
        name: String,
        changes: Vec<OptionChange>,
    },
    RenameColumn {
        from: String,
        to: String,
    },
    RenameTo(String),
    SetSchema(String),
    Owner(String),
    /// A constraint, which PostgreSQL takes and does not check on a foreign table either.
    Unchecked,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AlterServerAction {
    Options(Vec<OptionChange>),
    RenameTo(String),
    Owner(String),
}

/// A foreign data statement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ForeignDataCommand {
    CreateWrapper {
        name: Name,
        options: Options,
    },
    AlterWrapper {
        name: Name,
        changes: Vec<OptionChange>,
    },
    DropWrapper {
        names: Vec<Name>,
        if_exists: bool,
        cascade: bool,
    },
    CreateServer {
        name: Name,
        wrapper: String,
        options: Options,
        if_not_exists: bool,
    },
    AlterServer {
        name: Name,
        action: AlterServerAction,
    },
    DropServer {
        names: Vec<Name>,
        if_exists: bool,
        cascade: bool,
    },
    CreateMapping {
        role: Option<String>,
        server: String,
        options: Options,
        if_not_exists: bool,
    },
    AlterMapping {
        role: Option<String>,
        server: String,
        changes: Vec<OptionChange>,
    },
    DropMapping {
        role: Option<String>,
        server: String,
        if_exists: bool,
    },
    CreateTable {
        name: Name,
        columns: Vec<ForeignColumn>,
        server: String,
        options: Options,
        if_not_exists: bool,
    },
    AlterTable {
        name: Name,
        if_exists: bool,
        actions: Vec<AlterForeignTableAction>,
    },
    DropTable {
        names: Vec<Name>,
        if_exists: bool,
    },
    ImportSchema {
        remote: String,
        limit: Option<(bool, Vec<String>)>,
        server: String,
        local: String,
        options: Options,
    },
}

impl ForeignDataCommand {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::CreateWrapper { .. } => "CREATE FOREIGN DATA WRAPPER",
            Self::AlterWrapper { .. } => "ALTER FOREIGN DATA WRAPPER",
            Self::DropWrapper { .. } => "DROP FOREIGN DATA WRAPPER",
            Self::CreateServer { .. } => "CREATE SERVER",
            Self::AlterServer { .. } => "ALTER SERVER",
            Self::DropServer { .. } => "DROP SERVER",
            Self::CreateMapping { .. } => "CREATE USER MAPPING",
            Self::AlterMapping { .. } => "ALTER USER MAPPING",
            Self::DropMapping { .. } => "DROP USER MAPPING",
            Self::CreateTable { .. } => "CREATE FOREIGN TABLE",
            Self::AlterTable { .. } => "ALTER FOREIGN TABLE",
            Self::DropTable { .. } => "DROP FOREIGN TABLE",
            Self::ImportSchema { .. } => "IMPORT FOREIGN SCHEMA",
        }
    }
}

pub(crate) fn mapping_object(server: &str, role: &str) -> String {
    format!("{server}\n{role}")
}

pub(crate) fn column_object(table: &str, column: &str) -> String {
    format!("{table}\n{column}")
}

pub(crate) fn option<'o>(options: &'o [(String, String)], name: &str) -> Option<&'o str> {
    options
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

pub(crate) fn is_true(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "t" | "on" | "yes" | "y" | "1"
    )
}

fn is_boolean(value: &str) -> bool {
    is_true(value)
        || matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "false" | "f" | "off" | "no" | "n" | "0"
        )
}

pub(crate) fn options_text(options: &[(String, String)]) -> String {
    let mut text = String::from("{");
    for (at, (name, value)) in options.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        crate::json::write_string(name, &mut text);
        text.push(':');
        crate::json::write_string(value, &mut text);
    }
    text.push('}');
    text
}

pub(crate) fn options_from(text: &str) -> Options {
    let Ok(document) = crate::json::parse_document(text) else {
        return Vec::new();
    };
    let Json::Object(members) = document.value else {
        return Vec::new();
    };
    members
        .into_iter()
        .filter_map(|(name, node)| match node.value {
            Json::String(value) => Some((name, value.to_string())),
            _ => None,
        })
        .collect()
}

/// `options` once `changes` are made, as `ALTER ... OPTIONS` makes them.
pub(crate) fn changed_options(
    options: &[(String, String)],
    changes: &[OptionChange],
) -> SqlResult<Options> {
    let mut changed = options.to_vec();
    let missing = |name: &str| {
        SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("option \"{name}\" not found"),
        )
    };
    for change in changes {
        match change {
            OptionChange::Add(name, value) => {
                if option(&changed, name).is_some() {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("option \"{name}\" provided more than once"),
                    ));
                }
                changed.push((name.clone(), value.clone()));
            }
            OptionChange::Set(name, value) => {
                let entry = changed
                    .iter_mut()
                    .find(|(key, _)| key == name)
                    .ok_or_else(|| missing(name))?;
                entry.1.clone_from(value);
            }
            OptionChange::Drop(name) => {
                let at = changed
                    .iter()
                    .position(|(key, _)| key == name)
                    .ok_or_else(|| missing(name))?;
                changed.remove(at);
            }
        }
    }
    Ok(changed)
}

/// Where a foreign object's options stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptionPlace {
    Server,
    Mapping,
    Table,
    Column,
}

#[derive(Clone, Copy)]
enum OptionValue {
    Text,
    Boolean,
    Count,
    Cost,
}

const CONNECTION_OPTIONS: [(&str, OptionValue); 14] = [
    ("host", OptionValue::Text),
    ("hostaddr", OptionValue::Text),
    ("port", OptionValue::Count),
    ("dbname", OptionValue::Text),
    ("user", OptionValue::Text),
    ("source", OptionValue::Text),
    ("sslmode", OptionValue::Text),
    ("sslrootcert", OptionValue::Text),
    ("connect_timeout", OptionValue::Text),
    ("application_name", OptionValue::Text),
    ("options", OptionValue::Text),
    ("keepalives", OptionValue::Text),
    ("target_session_attrs", OptionValue::Text),
    ("channel_binding", OptionValue::Text),
];
const PLANNING_OPTIONS: [(&str, OptionValue); 10] = [
    ("fdw_startup_cost", OptionValue::Cost),
    ("fdw_tuple_cost", OptionValue::Cost),
    ("extensions", OptionValue::Text),
    ("parallel_commit", OptionValue::Boolean),
    ("parallel_abort", OptionValue::Boolean),
    ("keep_connections", OptionValue::Boolean),
    ("use_scram_passthrough", OptionValue::Boolean),
    ("password_required", OptionValue::Boolean),
    ("sslcert", OptionValue::Text),
    ("sslkey", OptionValue::Text),
];
const SHARED_OPTIONS: [(&str, OptionValue); 7] = [
    ("use_remote_estimate", OptionValue::Boolean),
    ("fetch_size", OptionValue::Count),
    ("batch_size", OptionValue::Count),
    ("async_capable", OptionValue::Boolean),
    ("analyze_sampling", OptionValue::Text),
    ("updatable", OptionValue::Boolean),
    ("truncatable", OptionValue::Boolean),
];
const TABLE_OPTIONS: [(&str, OptionValue); 3] = [
    ("schema_name", OptionValue::Text),
    ("table_name", OptionValue::Text),
    ("query", OptionValue::Text),
];
const COLUMN_OPTIONS: [(&str, OptionValue); 2] = [
    ("column_name", OptionValue::Text),
    ("key", OptionValue::Boolean),
];
const MAPPING_OPTIONS: [(&str, OptionValue); 5] = [
    ("user", OptionValue::Text),
    ("password_required", OptionValue::Boolean),
    ("sslcert", OptionValue::Text),
    ("sslkey", OptionValue::Text),
    ("use_scram_passthrough", OptionValue::Boolean),
];

fn known_options(place: OptionPlace) -> Vec<(&'static str, OptionValue)> {
    match place {
        OptionPlace::Server => [
            CONNECTION_OPTIONS.as_slice(),
            &PLANNING_OPTIONS,
            &SHARED_OPTIONS,
        ]
        .concat(),
        OptionPlace::Mapping => MAPPING_OPTIONS.to_vec(),
        OptionPlace::Table => [TABLE_OPTIONS.as_slice(), &SHARED_OPTIONS].concat(),
        OptionPlace::Column => COLUMN_OPTIONS.to_vec(),
    }
}

/// Checks the options a statement leaves a foreign object with: none holds a password, and
/// those of a PostgreSQL-compatible server are ones postgres_fdw knows, with values it takes.
pub(crate) fn check_options(
    wrapper: &str,
    place: OptionPlace,
    options: &[(String, String)],
) -> SqlResult<()> {
    if option(options, "password").is_some() {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "keep passwords out of the catalog: the eggdb program reads them from EGGDB_FOREIGN_PASSFILE or the source's own variable",
        ));
    }
    if !POSTGRESQL_WRAPPERS.contains(&wrapper) {
        return Ok(());
    }
    let known = known_options(place);
    for (name, value) in options {
        let Some((_, expected)) = known.iter().find(|(known, _)| known == name) else {
            let names: Vec<&str> = known.iter().map(|(name, _)| *name).collect();
            return Err(SqlError::new(
                SqlState::from_text("HV00D").unwrap_or(SqlState::FDW_ERROR),
                format!("invalid option \"{name}\""),
            )
            .with_hint(format!(
                "Valid options in this context are: {}",
                names.join(", ")
            )));
        };
        let trouble = match expected {
            OptionValue::Text => None,
            OptionValue::Boolean => (!is_boolean(value)).then_some("requires a Boolean value"),
            OptionValue::Count => (!value.trim().parse::<i32>().is_ok_and(|count| count > 0))
                .then_some("must be an integer value greater than zero"),
            OptionValue::Cost => (!value.trim().parse::<f64>().is_ok_and(|cost| cost >= 0.0))
                .then_some("must be a floating point value greater than or equal to zero"),
        };
        if let Some(trouble) = trouble {
            return Err(SqlError::new(
                SqlState::SYNTAX_ERROR,
                format!("\"{name}\" {trouble}"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn needs(options: &[(String, String)], name: &str, wrapper: &str) -> SqlResult<String> {
    option(options, name).map(str::to_owned).ok_or_else(|| {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("a {wrapper} server needs the option {name}"),
        )
    })
}

/// The `eggdb_foreign` source a server's wrapper and options name: `source` as given, or a
/// URL built from `host`, `port`, `dbname` and `user` for the PostgreSQL, MySQL and SQL Server
/// wrappers; `file_fdw` servers read the files their tables name. A PostgreSQL-compatible
/// server without a `user` leaves it out of the URL: a user mapping or the reading role's own
/// name fills it in.
pub(crate) fn server_source(wrapper: &str, options: &[(String, String)]) -> SqlResult<String> {
    check_options(wrapper, OptionPlace::Server, options)?;
    if let Some(source) = option(options, "source") {
        return Ok(source.to_owned());
    }
    let host = option(options, "host").unwrap_or("localhost");
    Ok(match wrapper {
        "postgres_fdw" | "dblink_fdw" | "eggdb" | "eggdb_fdw" => {
            let user = option(options, "user")
                .map(|user| format!("{}@", percent_encoded(user)))
                .unwrap_or_default();
            let parameters: Vec<String> = ["sslmode", "sslrootcert"]
                .into_iter()
                .filter_map(|name| {
                    option(options, name).map(|value| format!("{name}={}", percent_encoded(value)))
                })
                .collect();
            format!(
                "postgresql://{user}{}:{}/{}{}{}",
                option(options, "hostaddr").unwrap_or(host),
                option(options, "port").unwrap_or("5432"),
                percent_encoded(option(options, "dbname").unwrap_or_default()),
                if parameters.is_empty() { "" } else { "?" },
                parameters.join("&")
            )
        }
        "mysql_fdw" => format!(
            "mysql://{}@{host}:{}/{}",
            needs(options, "user", wrapper)?,
            option(options, "port").unwrap_or("3306"),
            option(options, "dbname").unwrap_or_default()
        ),
        "tds_fdw" => format!(
            "sqlserver://{}@{}:{}/{}",
            needs(options, "user", wrapper)?,
            option(options, "servername").unwrap_or(host),
            option(options, "port").unwrap_or("1433"),
            option(options, "database")
                .or_else(|| option(options, "dbname"))
                .unwrap_or_default()
        ),
        "file_fdw" => "file:".to_owned(),
        other => {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(
                    "the foreign data wrapper {other} is not supported: give the server a source option, or use postgres_fdw, mysql_fdw, tds_fdw or file_fdw"
                ),
            ));
        }
    })
}

/// A URL's scheme, its user when it names one, and what follows the user.
fn url_parts(source: &str) -> Option<(&str, Option<&str>, &str)> {
    let (scheme, rest) = source.split_once("://")?;
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    match rest.get(..authority_end)?.rfind('@') {
        Some(at) => Some((scheme, rest.get(..at), rest.get(at + 1..)?)),
        None => Some((scheme, None, rest)),
    }
}

/// `source` as `user`, whoever it named.
fn as_user(source: &str, user: &str) -> String {
    match url_parts(source) {
        Some((scheme, _, rest)) => format!("{scheme}://{}@{rest}", percent_encoded(user)),
        None => source.to_owned(),
    }
}

/// `source` as `user` when it names nobody.
pub(crate) fn with_default_user(source: &str, user: &str) -> String {
    match url_parts(source) {
        Some((_, None, _)) => as_user(source, user),
        _ => source.to_owned(),
    }
}

/// The role a statement runs as.
pub(crate) fn current_user() -> String {
    crate::pg_catalog::statement_settings()
        .get("session_authorization")
        .unwrap_or_default()
}

fn registry_rows(reader: &dyn KeyValueRead, table: &str) -> SqlResult<Vec<Vec<String>>> {
    let name = crate::schemas::qualified("eggdb_internal", table);
    let Some(definition) = TableCache::default().table(reader, &name)? else {
        return Ok(Vec::new());
    };
    Ok(crate::execute::every_row(reader, &definition)?
        .into_iter()
        .map(|(_, row)| {
            row.iter()
                .map(|value| value.to_text().unwrap_or_default())
                .collect()
        })
        .collect())
}

pub(crate) fn stored_options(
    reader: &dyn KeyValueRead,
    kind: &str,
    object: &str,
) -> SqlResult<Option<Options>> {
    Ok(registry_rows(reader, "foreign_options")?
        .into_iter()
        .find_map(|row| match row.as_slice() {
            [stored_kind, stored_object, options]
                if stored_kind == kind && stored_object == object =>
            {
                Some(options_from(options))
            }
            _ => None,
        }))
}

/// A server `CREATE SERVER` made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForeignServer {
    pub(crate) name: String,
    pub(crate) wrapper: String,
    pub(crate) source: String,
    pub(crate) options: Options,
}

impl ForeignServer {
    /// The user of the server that the role `role` reads it as: its own mapping's, `PUBLIC`'s,
    /// the server's own, or one of the same name.
    pub(crate) fn user_for(
        &self,
        reader: &dyn KeyValueRead,
        role: &str,
    ) -> SqlResult<Option<String>> {
        for role in [role, PUBLIC] {
            if let Some(options) =
                stored_options(reader, kind::MAPPING, &mapping_object(&self.name, role))?
                && let Some(user) = option(&options, "user")
            {
                return Ok(Some(user.to_owned()));
            }
        }
        Ok(None)
    }

    pub(crate) fn source_for(&self, reader: &dyn KeyValueRead, role: &str) -> SqlResult<String> {
        Ok(match self.user_for(reader, role)? {
            Some(user) => as_user(&self.source, &user),
            None if self.source.starts_with("postgres") => with_default_user(&self.source, role),
            None => self.source.clone(),
        })
    }

    pub(crate) fn is_postgresql(&self) -> bool {
        POSTGRESQL_WRAPPERS.contains(&self.wrapper.as_str())
    }
}

pub(crate) fn server_named(
    reader: &dyn KeyValueRead,
    name: &str,
) -> SqlResult<Option<ForeignServer>> {
    let found = registry_rows(reader, "foreign_servers")?
        .into_iter()
        .find_map(|row| match row.as_slice() {
            [stored, wrapper, source] if stored == name => Some((wrapper.clone(), source.clone())),
            _ => None,
        });
    let Some((wrapper, source)) = found else {
        return Ok(None);
    };
    Ok(Some(ForeignServer {
        name: name.to_owned(),
        wrapper,
        source,
        options: stored_options(reader, kind::SERVER, name)?.unwrap_or_default(),
    }))
}

/// A table `CREATE FOREIGN TABLE` made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForeignTable {
    pub(crate) server: String,
    pub(crate) options: Options,
    pub(crate) columns: Vec<ForeignColumn>,
}

/// The foreign table whose view is called `name` inside the database.
pub(crate) fn table_named(
    reader: &dyn KeyValueRead,
    name: &str,
) -> SqlResult<Option<ForeignTable>> {
    let server = registry_rows(reader, "foreign_tables")?
        .into_iter()
        .find_map(|row| match row.as_slice() {
            [stored, server] if stored == name => Some(server.clone()),
            _ => None,
        });
    let Some(server) = server else {
        return Ok(None);
    };
    let mut columns = Vec::new();
    for (column, type_text) in stored_options(reader, kind::COLUMNS, name)?.unwrap_or_default() {
        let options = stored_options(reader, kind::COLUMN, &column_object(name, &column))?
            .unwrap_or_default();
        columns.push(ForeignColumn {
            name: column,
            type_text,
            options,
            default: None,
        });
    }
    Ok(Some(ForeignTable {
        server,
        options: stored_options(reader, kind::TABLE, name)?.unwrap_or_default(),
        columns,
    }))
}

/// How a foreign table's view names its server, so the server can change under it.
pub(crate) fn identity_source(identity: &str) -> String {
    format!("{SERVER_SOURCE}{identity}")
}

/// Puts, in a `SELECT`, the source each `eggdb_foreign('server:...', query)` call stands for:
/// the server's URL as the user the reading role is mapped to.
pub(crate) fn resolve_servers(reader: &dyn KeyValueRead, select: &mut Select) -> SqlResult<()> {
    let Some(from) = &mut select.from else {
        return Ok(());
    };
    let references =
        std::iter::once(&mut from.first).chain(from.joins.iter_mut().map(|join| &mut join.table));
    for reference in references {
        let Some(GeneratedTable::Function(function)) = reference.generated.as_deref_mut() else {
            continue;
        };
        if function.name != FOREIGN_READ {
            continue;
        }
        let Some(Expr {
            kind: ExprKind::Literal(Literal::String(source)),
            ..
        }) = function.arguments.first_mut()
        else {
            continue;
        };
        let Some(identity) = source.strip_prefix(SERVER_SOURCE) else {
            continue;
        };
        let undefined = || {
            SqlError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("server \"{identity}\" does not exist"),
            )
        };
        let name = stored_options(reader, kind::IDENTITY, identity)?
            .and_then(|options| option(&options, "server").map(str::to_owned))
            .ok_or_else(undefined)?;
        let server = server_named(reader, &name)?.ok_or_else(undefined)?;
        *source = server.source_for(reader, &current_user())?;
    }
    Ok(())
}

pub(crate) fn source_quoted(source: &str, part: &str) -> String {
    if source.starts_with("mysql://") {
        format!("`{}`", part.replace('`', "``"))
    } else if source.starts_with("sqlserver://") {
        format!("[{}]", part.replace(']', "]]"))
    } else {
        format!("\"{}\"", part.replace('"', "\"\""))
    }
}

/// The source and query a foreign table reads: its `query` option, its `table_name` (with
/// `schema_name`) on the server, or for a `file:` server its `filename`.
pub(crate) fn table_source(
    server_source: &str,
    table: &str,
    options: &[(String, String)],
) -> SqlResult<(String, String)> {
    if server_source == "file:" {
        if option(options, "program").is_some() {
            return Err(SqlError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "a foreign table reads a file, never a program's output",
            )
            .with_hint("Give the option filename."));
        }
        let file = option(options, "filename").ok_or_else(|| {
            SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "a file_fdw foreign table needs the option filename",
            )
        })?;
        return Ok((format!("file:{file}"), "*".to_owned()));
    }
    if let Some(query) = option(options, "query") {
        return Ok((server_source.to_owned(), query.to_owned()));
    }
    let remote = option(options, "table_name").unwrap_or(table);
    let query = match option(options, "schema_name") {
        Some(schema) => format!(
            "SELECT * FROM {}.{}",
            source_quoted(server_source, schema),
            source_quoted(server_source, remote)
        ),
        None => format!("SELECT * FROM {}", source_quoted(server_source, remote)),
    };
    Ok((server_source.to_owned(), query))
}

/// The query that lists a remote schema's columns in the source's `information_schema`,
/// aliased so every dialect names the fields alike.
pub(crate) fn columns_query(source: &str, schema: &str) -> String {
    format!(
        "SELECT table_name AS table_name, column_name AS column_name, data_type AS data_type FROM information_schema.columns WHERE table_schema = {} ORDER BY table_name, ordinal_position",
        if source.starts_with("sqlserver://") {
            format!("N{}", literal(schema))
        } else {
            literal(schema)
        }
    )
}

/// The local type for a remote column's `information_schema` data type; text for one EggDB
/// does not know.
pub(crate) fn local_type(remote: &str) -> &'static str {
    match remote.trim().to_ascii_lowercase().as_str() {
        "smallint" | "tinyint" | "int2" | "year" => "smallint",
        "integer" | "int" | "int4" | "mediumint" => "integer",
        "bigint" | "int8" => "bigint",
        "real" | "float4" | "float" => "real",
        "double precision" | "double" | "float8" => "double precision",
        "numeric" | "decimal" | "money" | "smallmoney" => "numeric",
        "boolean" | "bool" | "bit" => "boolean",
        "date" => "date",
        "time" | "time without time zone" => "time",
        "timestamp"
        | "timestamp without time zone"
        | "datetime"
        | "datetime2"
        | "smalldatetime" => "timestamp",
        "timestamp with time zone" | "datetimeoffset" => "timestamptz",
        "uuid" | "uniqueidentifier" => "uuid",
        "json" | "jsonb" => "jsonb",
        "bytea" | "blob" | "longblob" | "mediumblob" | "tinyblob" | "binary" | "varbinary"
        | "image" => "bytea",
        "interval" => "interval",
        _ => "text",
    }
}

/// The query a file's reader decodes it with: the table's columns, and how the file is
/// written; `*` for a file that names its own columns.
pub(crate) fn file_query(columns: &[ForeignColumn], options: &[(String, String)]) -> String {
    let filename = option(options, "filename").unwrap_or_default();
    let written: Vec<(String, String)> = options
        .iter()
        .filter(|(name, _)| name != "filename")
        .cloned()
        .collect();
    if written.is_empty() && (filename.ends_with(".parquet") || filename.ends_with(".csv")) {
        return "*".to_owned();
    }
    let typed: Vec<(String, String)> = columns
        .iter()
        .map(|column| (column.remote_name().to_owned(), column.type_text.clone()))
        .collect();
    let marked = |name: &str| {
        let names: Vec<String> = columns
            .iter()
            .filter(|column| option(&column.options, name).is_some_and(is_true))
            .map(|column| column.remote_name().to_owned())
            .collect();
        names
    };
    let mut written = written;
    for name in ["force_not_null", "force_null"] {
        let names = marked(name);
        if !names.is_empty() {
            let quoted: Vec<String> = names
                .iter()
                .map(|name| crate::schema::quoted(name))
                .collect();
            written.push((name.to_owned(), quoted.join(", ")));
        }
    }
    format!(
        "{{\"columns\":{},\"options\":{}}}",
        options_text(&typed),
        options_text(&written)
    )
}

/// The view a foreign table becomes: each declared column read from the source's JSON rows
/// and cast to its declared type.
pub(crate) fn view_sql(
    table: &str,
    columns: &[ForeignColumn],
    source: &str,
    query: &str,
) -> String {
    let projected: Vec<String> = columns
        .iter()
        .map(|column| {
            let type_text = &column.type_text;
            let operator = if type_text.trim().to_ascii_lowercase().starts_with("json") {
                "->"
            } else {
                "->>"
            };
            format!(
                "({ROW_ALIAS}.o {operator} {})::{type_text} AS {}",
                literal(column.remote_name()),
                crate::schema::quoted(&column.name)
            )
        })
        .collect();
    format!(
        "VIEW {} AS SELECT {} FROM {FOREIGN_READ}({}, {}) AS {ROW_ALIAS}(o)",
        qualified(table),
        projected.join(", "),
        literal(source),
        literal(query)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn foreign_tables_become_views_over_their_server() {
        let store = crate::memory_store::MemoryStore::default();
        let mut session = crate::Session::new(&store);
        let mut run = |sql: &str| session.execute(sql, &mut |_| {});
        run("CREATE SERVER shop FOREIGN DATA WRAPPER postgres_fdw OPTIONS (host 'pg.internal', dbname 'shop', user 'reader')").unwrap();
        run("CREATE FOREIGN TABLE orders (id integer NOT NULL, total numeric(10, 2), doc jsonb) SERVER shop OPTIONS (schema_name 'sales', table_name 'orders')").unwrap();
        assert_eq!(
            run("CREATE SERVER shop FOREIGN DATA WRAPPER postgres_fdw OPTIONS (user 'x')")
                .unwrap_err()
                .state(),
            SqlState::DUPLICATE_OBJECT
        );
        let read = run("SELECT id FROM orders").unwrap_err();
        assert_eq!(read.state().code(), "HV000");
        assert_eq!(
            run("DROP SERVER shop").unwrap_err().state(),
            SqlState::DEPENDENT_OBJECTS_STILL_EXIST
        );
        run("DROP SERVER shop CASCADE").unwrap();
        assert_eq!(
            run("SELECT id FROM orders").unwrap_err().state(),
            SqlState::UNDEFINED_TABLE
        );
        run("DROP FOREIGN TABLE IF EXISTS orders").unwrap();
        run("CREATE FOREIGN DATA WRAPPER anything HANDLER h").unwrap();
    }

    #[test]
    fn remote_types_map_to_local_ones() {
        assert_eq!(local_type("character varying"), "text");
        assert_eq!(local_type("datetime2"), "timestamp");
        assert_eq!(local_type("TINYINT"), "smallint");
        assert_eq!(local_type("uniqueidentifier"), "uuid");
        assert!(columns_query("sqlserver://r@h:1433/d", "dbo").contains("table_schema = N'dbo'"));
    }

    #[test]
    fn servers_name_sources_and_tables_name_queries() {
        assert_eq!(
            server_source(
                "postgres_fdw",
                &options(&[
                    ("host", "pg.internal"),
                    ("dbname", "shop"),
                    ("user", "reader")
                ])
            )
            .unwrap(),
            "postgresql://reader@pg.internal:5432/shop"
        );
        assert_eq!(
            server_source(
                "mysql_fdw",
                &options(&[
                    ("host", "my.internal"),
                    ("port", "3307"),
                    ("user", "reader")
                ])
            )
            .unwrap(),
            "mysql://reader@my.internal:3307/"
        );
        assert!(
            server_source(
                "postgres_fdw",
                &options(&[("user", "reader"), ("password", "x")])
            )
            .is_err()
        );
        assert!(server_source("oracle_fdw", &options(&[("user", "reader")])).is_err());
        assert_eq!(
            table_source(
                "mysql://reader@my.internal:3307/shop",
                "orders",
                &options(&[("table_name", "Orders")])
            )
            .unwrap()
            .1,
            "SELECT * FROM `Orders`"
        );
        assert_eq!(
            table_source(
                "file:",
                "events",
                &options(&[("filename", "/data/events.csv")])
            )
            .unwrap(),
            ("file:/data/events.csv".to_owned(), "*".to_owned())
        );
        let view = view_sql(
            "orders",
            &[
                ForeignColumn::plain("id", "integer"),
                ForeignColumn::plain("doc", "jsonb"),
            ],
            "postgresql://r@h:5432/d",
            "SELECT 1",
        );
        assert_eq!(
            view,
            "VIEW \"public\".\"orders\" AS SELECT (eggdb_foreign_row.o ->> 'id')::integer AS id, (eggdb_foreign_row.o -> 'doc')::jsonb AS doc FROM eggdb_foreign('postgresql://r@h:5432/d', 'SELECT 1') AS eggdb_foreign_row(o)"
        );
    }
}
