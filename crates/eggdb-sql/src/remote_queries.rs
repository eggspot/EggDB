//! dblink, and postgres_fdw's own functions (#360): queries a statement sends to another
//! PostgreSQL-compatible server over a connection the session keeps, or one made for the call.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::extension_functions::{Fit, FunctionRows};
use crate::foreign::{RemoteFailure, RemoteResult};
use crate::pg_keywords::quote_ident;
use crate::plpgsql::{RaiseLevel, push_notice};
use crate::remote_links::{Link, Links, RemoteLinks, of_session, sql_error, state};
use crate::store::KeyValueRead;
use crate::string_functions::quote_literal;
use crate::types::Value;

const UNLIKE_LIST: &str =
    "remote query result rowtype does not match the specified FROM clause rowtype";
const OK: &str = "OK";

fn text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::to_text)
}

fn answered(message: &str) -> Value {
    Value::Text(message.to_owned())
}

fn no_connection(name: Option<&str>) -> SqlError {
    let message = match name {
        Some(name) => format!("connection \"{name}\" not available"),
        None => "connection not available".to_owned(),
    };
    SqlError::new(state("08003"), message)
}

fn malformed(what: impl Into<String>) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        "invalid connection string",
    )
    .with_detail(what)
}

/// The `key = value` pairs of a libpq connection string.
fn connection_pairs(written: &str) -> SqlResult<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    let mut characters = written.chars().peekable();
    loop {
        while characters
            .next_if(|character| character.is_whitespace())
            .is_some()
        {}
        if characters.peek().is_none() {
            return Ok(pairs);
        }
        let mut key = String::new();
        while let Some(character) =
            characters.next_if(|character| *character != '=' && !character.is_whitespace())
        {
            key.push(character);
        }
        while characters
            .next_if(|character| character.is_whitespace())
            .is_some()
        {}
        if characters.next() != Some('=') {
            return Err(malformed(format!(
                "Missing \"=\" after \"{key}\" in the connection string."
            )));
        }
        while characters
            .next_if(|character| character.is_whitespace())
            .is_some()
        {}
        let quoted = characters.next_if_eq(&'\'').is_some();
        let mut value = String::new();
        loop {
            match characters.next() {
                None if quoted => {
                    return Err(malformed(
                        "A quoted value in the connection string has no end.",
                    ));
                }
                None => break,
                Some('\'') if quoted => break,
                Some('\\') => value.extend(characters.next()),
                Some(character) if !quoted && character.is_whitespace() => break,
                Some(character) => value.push(character),
            }
        }
        pairs.push((key.to_ascii_lowercase(), value));
    }
}

pub(crate) fn percent_encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decoded(text: &str) -> SqlResult<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let digit = |byte: Option<u8>| byte.and_then(|byte| char::from(byte).to_digit(16));
        match (digit(bytes.next()), digit(bytes.next())) {
            (Some(high), Some(low)) => out.push(u8::try_from(high * 16 + low).unwrap_or(b'?')),
            _ => {
                return Err(malformed(
                    "A percent-encoded character in the URL is incomplete.",
                ));
            }
        }
    }
    String::from_utf8(out).map_err(|_| malformed("The URL is not UTF-8."))
}

/// A URL without its password, and the password.
fn without_password(url: &str) -> SqlResult<(String, Option<String>)> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Ok((url.to_owned(), None));
    };
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let Some((user_part, host)) = authority.rsplit_once('@') else {
        return Ok((url.to_owned(), None));
    };
    let Some((user, password)) = user_part.split_once(':') else {
        return Ok((url.to_owned(), None));
    };
    Ok((
        format!("{scheme}://{user}@{host}{tail}"),
        Some(percent_decoded(password)?),
    ))
}

/// Where the connection string `written` leads: a URL, `key = value` pairs, or the name of a
/// foreign server.
pub(crate) fn target_of(
    written: &str,
    reader: &dyn KeyValueRead,
) -> SqlResult<(String, Option<String>)> {
    let written = written.trim();
    let user = crate::foreign_tables::current_user();
    if written.starts_with("postgresql://") || written.starts_with("postgres://") {
        let (source, password) = without_password(written)?;
        return Ok((
            crate::foreign_tables::with_default_user(&source, &user),
            password,
        ));
    }
    if !written.contains('=') {
        let server = crate::foreign_tables::server_named(reader, written)?.ok_or_else(|| {
            malformed(format!(
                "\"{written}\" is neither a connection string nor a foreign server's name."
            ))
        })?;
        return Ok((server.source_for(reader, &user)?, None));
    }
    let mut parts = (
        String::from("localhost"),
        String::from("5432"),
        None,
        None,
        None,
    );
    let mut parameters = Vec::new();
    for (key, value) in connection_pairs(written)? {
        match key.as_str() {
            "host" | "hostaddr" => parts.0 = value,
            "port" => parts.1 = value,
            "dbname" => parts.2 = Some(value),
            "user" => parts.3 = Some(value),
            "password" => parts.4 = Some(value),
            "sslmode" | "sslrootcert" => {
                parameters.push(format!("{key}={}", percent_encoded(&value)))
            }
            "application_name"
            | "fallback_application_name"
            | "connect_timeout"
            | "client_encoding"
            | "options"
            | "keepalives"
            | "keepalives_idle"
            | "keepalives_interval"
            | "keepalives_count"
            | "target_session_attrs"
            | "gssencmode"
            | "channel_binding"
            | "sslnegotiation"
            | "passfile" => {}
            _ => return Err(malformed(format!("invalid connection option \"{key}\""))),
        }
    }
    let (host, port, database, given_user, password) = parts;
    let user = given_user.unwrap_or(user);
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let query = if parameters.is_empty() {
        String::new()
    } else {
        format!("?{}", parameters.join("&"))
    };
    let source = format!(
        "postgresql://{}@{host}:{port}/{}{query}",
        percent_encoded(&user),
        percent_encoded(&database.unwrap_or(user.clone()))
    );
    Ok((source, password))
}

fn connect(written: &str, reader: &dyn KeyValueRead) -> SqlResult<Link> {
    let (source, password) = target_of(written, reader)?;
    Link::connect(&source, password.as_deref())
}

/// The connection a call names, or the unnamed one.
fn kept<'l>(links: &'l mut Links, name: Option<&str>) -> SqlResult<&'l mut Link> {
    match name {
        Some(name) => links.named.get_mut(name),
        None => links.unnamed.as_mut(),
    }
    .ok_or_else(|| no_connection(name))
}

/// Whether a failure is an error, or a notice as the call asked.
fn reported<T>(outcome: SqlResult<T>, fails: bool) -> SqlResult<Option<T>> {
    match outcome {
        Ok(found) => Ok(Some(found)),
        Err(error) if fails || error.state().code() == "57014" => Err(error),
        Err(error) => {
            let settings = crate::pg_catalog::statement_settings();
            push_notice(RaiseLevel::Notice, error.message(), &settings);
            Ok(None)
        }
    }
}

pub(crate) fn run(link: &mut Link, sql: &str) -> SqlResult<Vec<RemoteResult>> {
    match link.run(sql)? {
        Ok(results) => {
            link.last_error = None;
            Ok(results)
        }
        Err(failure) => {
            if let RemoteFailure::Server { message, .. } | RemoteFailure::Lost(message) = &failure {
                link.last_error = Some(message.clone());
            }
            Err(sql_error(failure, sql))
        }
    }
}

/// Runs `sql` on the named connection, on the unnamed one, or on a new one that a connection
/// string describes.
fn run_on(
    remotes: &RemoteLinks,
    at: Option<&str>,
    sql: &str,
    reader: &dyn KeyValueRead,
) -> SqlResult<Vec<RemoteResult>> {
    let mut links = remotes.links();
    match at {
        Some(name) if !links.named.contains_key(name) => {
            drop(links);
            run(&mut connect(name, reader)?, sql)
        }
        name => run(kept(&mut links, name)?, sql),
    }
}

fn as_rows(result: RemoteResult) -> Vec<Vec<Value>> {
    if result.columns.is_empty() {
        return vec![vec![Value::Text(result.tag)]];
    }
    result
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| value.map_or(Value::Null, Value::Text))
                .collect()
        })
        .collect()
}

fn listed(rows: Vec<Vec<Value>>) -> FunctionRows {
    FunctionRows {
        rows,
        fit: Fit::Exact(UNLIKE_LIST),
    }
}

/// The last of `results` with rows, or the last status.
fn answer(results: Vec<RemoteResult>) -> FunctionRows {
    let with_rows = results
        .iter()
        .rposition(|result| !result.columns.is_empty());
    let at = with_rows.or(results.len().checked_sub(1));
    listed(
        at.and_then(|at| results.into_iter().nth(at))
            .map(as_rows)
            .unwrap_or_default(),
    )
}

/// The arguments of `dblink` and `dblink_exec`: where, what, and whether an error is one.
fn query_arguments(values: &[Value]) -> Option<(Option<String>, String, bool)> {
    let first = text(values.first())?;
    match (values.get(1), values.get(2)) {
        (None, _) => Some((None, first, true)),
        (Some(Value::Boolean(fails)), _) => Some((None, first, *fails)),
        (Some(sql), fails) => Some((
            Some(first),
            sql.to_text()?,
            !matches!(fails, Some(Value::Boolean(false))),
        )),
    }
}

struct CursorArguments {
    connection: Option<String>,
    cursor: String,
    rest: Option<Value>,
    fails: bool,
}

/// The arguments of `dblink_open`, `dblink_fetch` and `dblink_close`: an optional connection,
/// the cursor, what follows it when the function `takes_more`, and whether an error is one.
fn cursor_arguments(values: &[Value], takes_more: bool) -> Option<CursorArguments> {
    let mut values = values;
    let fails = match values.split_last() {
        Some((Value::Boolean(fails), before)) => {
            values = before;
            *fails
        }
        _ => true,
    };
    let own = 1 + usize::from(takes_more);
    let connection = if values.len() > own {
        let (first, others) = values.split_first()?;
        values = others;
        Some(first.to_text()?)
    } else {
        None
    };
    let rest = if takes_more {
        Some(values.get(1)?.clone())
    } else {
        None
    };
    if rest.as_ref().is_some_and(Value::is_null) {
        return None;
    }
    Some(CursorArguments {
        connection,
        cursor: text(values.first())?,
        rest,
        fails,
    })
}

fn open_cursor(remotes: &RemoteLinks, arguments: &CursorArguments) -> SqlResult<()> {
    let sql = text(arguments.rest.as_ref()).unwrap_or_default();
    let mut links = remotes.links();
    let link = kept(&mut links, arguments.connection.as_deref())?;
    if !link.in_transaction() {
        run(link, "BEGIN")?;
        link.cursors_in_own_transaction = Some(0);
    }
    run(
        link,
        &format!(
            "DECLARE {} CURSOR FOR {sql}",
            quote_ident(&arguments.cursor)
        ),
    )?;
    if let Some(open) = &mut link.cursors_in_own_transaction {
        *open += 1;
    }
    Ok(())
}

fn close_cursor(remotes: &RemoteLinks, arguments: &CursorArguments) -> SqlResult<()> {
    let mut links = remotes.links();
    let link = kept(&mut links, arguments.connection.as_deref())?;
    run(link, &format!("CLOSE {}", quote_ident(&arguments.cursor)))?;
    if let Some(open) = &mut link.cursors_in_own_transaction {
        *open = open.saturating_sub(1);
        if *open == 0 {
            link.cursors_in_own_transaction = None;
            run(link, "COMMIT")?;
        }
    }
    Ok(())
}

/// The next result of the query `dblink_send_query` sent; nothing once all were read.
fn next_result(remotes: &RemoteLinks, name: &str) -> SqlResult<Option<RemoteResult>> {
    let mut links = remotes.links();
    let link = kept(&mut links, Some(name))?;
    if link.has_sent_query() {
        match link.finish()? {
            Ok(results) => {
                link.last_error = None;
                link.results = results.into();
            }
            Err(failure) => {
                if let RemoteFailure::Server { message, .. } | RemoteFailure::Lost(message) =
                    &failure
                {
                    link.last_error = Some(message.clone());
                }
                return Err(sql_error(failure, "a query sent with dblink_send_query"));
            }
        }
    }
    Ok(link.results.pop_front())
}

struct LocalRelation {
    written: String,
    schema: String,
    name: String,
    columns: Vec<String>,
}

fn local_relation(reader: &dyn KeyValueRead, written: &str) -> SqlResult<LocalRelation> {
    let relation = quote_literal(written);
    let facts = crate::plpgsql::read_query(
        reader,
        &format!(
            "SELECT n.nspname, c.relname, c.oid::regclass::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = {relation}::regclass"
        ),
    )?;
    let row = facts.rows.first().ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_TABLE,
            format!("relation \"{written}\" does not exist"),
        )
    })?;
    let columns = crate::plpgsql::read_query(
        reader,
        &format!(
            "SELECT attname FROM pg_catalog.pg_attribute WHERE attrelid = {relation}::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ),
    )?;
    Ok(LocalRelation {
        written: text(row.get(2)).unwrap_or_default(),
        schema: text(row.first()).unwrap_or_default(),
        name: text(row.get(1)).unwrap_or_default(),
        columns: columns
            .rows
            .iter()
            .filter_map(|row| text(row.first()))
            .collect(),
    })
}

fn primary_key(reader: &dyn KeyValueRead, written: &str) -> SqlResult<Vec<Vec<Value>>> {
    let relation = local_relation(reader, written)?;
    let found = crate::plpgsql::read_query(
        reader,
        &format!(
            "SELECT k.ordinal_position, k.column_name FROM information_schema.table_constraints c JOIN information_schema.key_column_usage k ON k.constraint_name = c.constraint_name AND k.table_schema = c.table_schema AND k.table_name = c.table_name WHERE c.constraint_type = 'PRIMARY KEY' AND c.table_schema = {} AND c.table_name = {} ORDER BY k.ordinal_position",
            quote_literal(&relation.schema),
            quote_literal(&relation.name)
        ),
    )?;
    Ok(found.rows)
}

fn array_texts(value: Option<&Value>) -> SqlResult<Vec<Option<String>>> {
    match value {
        Some(Value::Array(array)) => Ok(array.items.iter().map(Value::to_text).collect()),
        _ => Err(SqlError::new(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            "the key values must be an array of text",
        )),
    }
}

/// The columns the attribute numbers in `numbers` name, the first `count` of them.
fn key_columns<'r>(
    relation: &'r LocalRelation,
    numbers: Option<&Value>,
    count: Option<&Value>,
) -> SqlResult<Vec<&'r str>> {
    let count = text(count)
        .and_then(|count| count.parse::<usize>().ok())
        .filter(|count| *count > 0)
        .ok_or_else(|| {
            SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "number of key attributes must be > 0",
            )
        })?;
    let written = text(numbers).unwrap_or_default();
    let numbers: Vec<&str> = written
        .split(|character: char| !character.is_ascii_digit() && character != '-')
        .filter(|part| !part.is_empty())
        .collect();
    if numbers.len() < count {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "fewer attribute numbers were given than the count says",
        ));
    }
    numbers
        .iter()
        .take(count)
        .map(|number| {
            number
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|at| relation.columns.get(at))
                .map(String::as_str)
                .ok_or_else(|| {
                    SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid attribute number {number}"),
                    )
                })
        })
        .collect()
}

fn key_condition(columns: &[&str], values: &[Option<String>], what: &str) -> SqlResult<String> {
    if columns.len() != values.len() {
        return Err(SqlError::new(
            SqlState::from_text("2202E").unwrap_or(SqlState::INVALID_PARAMETER_VALUE),
            format!("{what} key array length must match number of key attributes"),
        ));
    }
    let parts: Vec<String> = columns
        .iter()
        .zip(values)
        .map(|(column, value)| match value {
            Some(value) => format!("{} = {}", quote_ident(column), quote_literal(value)),
            None => format!("{} IS NULL", quote_ident(column)),
        })
        .collect();
    Ok(parts.join(" AND "))
}

fn literal_or_null(value: Option<&str>) -> String {
    value.map_or_else(|| "NULL".to_owned(), quote_literal)
}

/// `dblink_build_sql_insert`, `_delete` and `_update`: the statement that repeats, on another
/// server, a change of the row a local table's key names.
fn build_sql(name: &str, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<Value> {
    let relation = local_relation(reader, &text(values.first()).unwrap_or_default())?;
    let columns = key_columns(&relation, values.get(1), values.get(2))?;
    let written = &relation.written;
    if name == "dblink_build_sql_delete" {
        let target = array_texts(values.get(3))?;
        return Ok(Value::Text(format!(
            "DELETE FROM {written} WHERE {}",
            key_condition(&columns, &target, "target")?
        )));
    }
    let source = array_texts(values.get(3))?;
    let target = array_texts(values.get(4))?;
    let from = key_condition(&columns, &source, "source")?;
    let to = key_condition(&columns, &target, "target")?;
    let found =
        crate::plpgsql::read_query(reader, &format!("SELECT * FROM {written} WHERE {from}"))?;
    let row = match found.rows.as_slice() {
        [row] => row,
        [] => {
            return Err(SqlError::new(
                SqlState::CARDINALITY_VIOLATION,
                "source row not found",
            ));
        }
        _ => {
            return Err(SqlError::new(
                SqlState::CARDINALITY_VIOLATION,
                "source criteria matched more than one record",
            ));
        }
    };
    let shown: Vec<(String, String)> = relation
        .columns
        .iter()
        .enumerate()
        .map(|(at, column)| {
            let own = columns
                .iter()
                .position(|key| key == column)
                .and_then(|at| target.get(at))
                .cloned();
            let value = own.unwrap_or_else(|| text(row.get(at)));
            (quote_ident(column), literal_or_null(value.as_deref()))
        })
        .collect();
    Ok(Value::Text(if name == "dblink_build_sql_insert" {
        let names: Vec<&str> = shown.iter().map(|(column, _)| column.as_str()).collect();
        let given: Vec<&str> = shown.iter().map(|(_, value)| value.as_str()).collect();
        format!(
            "INSERT INTO {written}({}) VALUES({})",
            names.join(","),
            given.join(",")
        )
    } else {
        let changes: Vec<String> = shown
            .iter()
            .map(|(column, value)| format!("{column} = {value}"))
            .collect();
        format!("UPDATE {written} SET {} WHERE {to}", changes.join(", "))
    }))
}

fn connect_kept(
    remotes: &RemoteLinks,
    values: &[Value],
    reader: &dyn KeyValueRead,
) -> SqlResult<Value> {
    let (name, written) = match values {
        [written] => (None, text(Some(written))),
        [name, written, ..] => (text(Some(name)), text(Some(written))),
        [] => (None, None),
    };
    let Some(written) = written else {
        return Ok(Value::Null);
    };
    if let Some(name) = &name
        && remotes.links().named.contains_key(name)
    {
        return Err(SqlError::new(
            SqlState::DUPLICATE_OBJECT,
            "duplicate connection name",
        ));
    }
    let link = connect(&written, reader)?;
    let mut links = remotes.links();
    match name {
        Some(name) => {
            links.named.insert(name, link);
        }
        None => links.unnamed = Some(link),
    }
    Ok(answered(OK))
}

fn disconnect(remotes: &RemoteLinks, name: Option<&str>) -> SqlResult<Value> {
    let mut links = remotes.links();
    let closed = match name {
        Some(name) => links.named.remove(name),
        None => links.unnamed.take(),
    };
    closed
        .map(|_| answered(OK))
        .ok_or_else(|| no_connection(name))
}

fn execute(remotes: &RemoteLinks, values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<Value> {
    let Some((at, sql, fails)) = query_arguments(values) else {
        return Ok(Value::Null);
    };
    let Some(results) = reported(run_on(remotes, at.as_deref(), &sql, reader), fails)? else {
        return Ok(answered("ERROR"));
    };
    match results.into_iter().next_back() {
        Some(result) if !result.columns.is_empty() => Err(SqlError::new(
            state("2F003"),
            "statement returning results not allowed",
        )),
        Some(result) => Ok(Value::Text(result.tag)),
        None => Ok(answered("")),
    }
}

/// The value of a function that returns one; `None` for a name that is not of dblink's or
/// postgres_fdw's.
pub(crate) fn value(
    name: &str,
    values: &[Value],
    reader: &dyn KeyValueRead,
) -> Option<SqlResult<Value>> {
    let session = of_session();
    let remotes = session.remotes();
    let first = text(values.first());
    Some(match name {
        "dblink_connect" | "dblink_connect_u" => connect_kept(remotes, values, reader),
        "dblink_disconnect" => disconnect(remotes, first.as_deref()),
        "dblink_exec" => execute(remotes, values, reader),
        "dblink_open" => cursor_arguments(values, true).map_or(Ok(Value::Null), |arguments| {
            reported(open_cursor(remotes, &arguments), arguments.fails)
                .map(|opened| answered(if opened.is_some() { OK } else { "ERROR" }))
        }),
        "dblink_close" => cursor_arguments(values, false).map_or(Ok(Value::Null), |arguments| {
            reported(close_cursor(remotes, &arguments), arguments.fails)
                .map(|closed| answered(if closed.is_some() { OK } else { "ERROR" }))
        }),
        "dblink_get_connections" => {
            let names: Vec<String> = remotes.links().named.keys().cloned().collect();
            Ok(if names.is_empty() {
                Value::Null
            } else {
                crate::pg_catalog::text_array(names.iter().map(String::as_str))
            })
        }
        "dblink_error_message" => kept(&mut remotes.links(), first.as_deref())
            .map(|link| Value::Text(link.last_error.clone().unwrap_or_else(|| OK.to_owned()))),
        "dblink_send_query" => {
            let sql = text(values.get(1)).unwrap_or_default();
            kept(&mut remotes.links(), first.as_deref()).map(|link| {
                link.results.clear();
                match link.start(sql) {
                    Ok(()) => Value::Integer(1),
                    Err(error) => {
                        link.last_error = Some(error.message().to_owned());
                        Value::Integer(0)
                    }
                }
            })
        }
        "dblink_is_busy" => kept(&mut remotes.links(), first.as_deref())
            .map(|link| Value::Integer(i32::from(link.is_busy()))),
        "dblink_cancel_query" => kept(&mut remotes.links(), first.as_deref())
            .map(|link| Value::Text(link.cancel().err().unwrap_or_else(|| OK.to_owned()))),
        "dblink_build_sql_insert" | "dblink_build_sql_delete" | "dblink_build_sql_update" => {
            build_sql(name, values, reader)
        }
        "dblink_current_query" => {
            Ok(crate::current_query::current().map_or(Value::Null, Value::Text))
        }
        "postgres_fdw_disconnect" => {
            let server = first.unwrap_or_default();
            match crate::foreign_tables::server_named(reader, &server) {
                Ok(None) => Err(SqlError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("server \"{server}\" does not exist"),
                )),
                Ok(Some(_)) => Ok(disconnect_foreign(remotes, Some(&server))),
                Err(error) => Err(error),
            }
        }
        "postgres_fdw_disconnect_all" => Ok(disconnect_foreign(remotes, None)),
        _ => return None,
    })
}

fn disconnect_foreign(remotes: &RemoteLinks, server: Option<&str>) -> Value {
    let (closed, busy) = remotes.disconnect(server);
    let settings = crate::pg_catalog::statement_settings();
    for server in busy {
        push_notice(
            RaiseLevel::Warning,
            &format!("cannot close connection for server \"{server}\" because it is still in use"),
            &settings,
        );
    }
    Value::Boolean(closed)
}

/// The rows of a function that returns some; `None` for a name that is not of dblink's or
/// postgres_fdw's.
pub(crate) fn load(
    name: &str,
    values: &[Value],
    reader: &dyn KeyValueRead,
) -> Option<SqlResult<FunctionRows>> {
    let session = of_session();
    let remotes = session.remotes();
    let nothing = || Ok(listed(Vec::new()));
    let first = text(values.first());
    Some(match name {
        "dblink" => query_arguments(values).map_or_else(nothing, |(at, sql, fails)| {
            reported(run_on(remotes, at.as_deref(), &sql, reader), fails)
                .map(|results| results.map_or_else(|| listed(Vec::new()), answer))
        }),
        "dblink_fetch" => cursor_arguments(values, true).map_or_else(nothing, |arguments| {
            let count = text(arguments.rest.as_ref())
                .and_then(|count| count.parse::<i64>().ok())
                .unwrap_or(0);
            let sql = format!("FETCH {count} FROM {}", quote_ident(&arguments.cursor));
            let mut links = remotes.links();
            let fetched =
                kept(&mut links, arguments.connection.as_deref()).and_then(|link| run(link, &sql));
            reported(fetched, arguments.fails)
                .map(|results| results.map_or_else(|| listed(Vec::new()), answer))
        }),
        "dblink_get_result" => {
            let fails = !matches!(values.get(1), Some(Value::Boolean(false)));
            match &first {
                Some(name) => reported(next_result(remotes, name), fails)
                    .map(|result| listed(result.flatten().map(as_rows).unwrap_or_default())),
                None => nothing(),
            }
        }
        "dblink_get_notify" => kept(&mut remotes.links(), first.as_deref()).and_then(|link| {
            if !link.has_sent_query() {
                run(link, "")?;
            }
            Ok(FunctionRows::from(
                link.notifications()
                    .into_iter()
                    .map(|sent| {
                        vec![
                            Value::Text(sent.channel),
                            Value::Integer(sent.process_id),
                            Value::Text(sent.payload),
                        ]
                    })
                    .collect::<Vec<_>>(),
            ))
        }),
        "dblink_get_pkey" => match &first {
            Some(relation) => primary_key(reader, relation).map(FunctionRows::from),
            None => nothing(),
        },
        "postgres_fdw_get_connections" => {
            let checks = matches!(values.first(), Some(Value::Boolean(true)));
            Ok(FunctionRows::from(
                remotes
                    .foreign_connections()
                    .into_iter()
                    .map(|connection| {
                        vec![
                            Value::Text(connection.target.server),
                            Value::Text(connection.target.user),
                            Value::Boolean(connection.is_usable),
                            Value::Boolean(connection.in_transaction),
                            if checks {
                                Value::Boolean(!connection.is_usable)
                            } else {
                                Value::Null
                            },
                            connection.backend_pid.map_or(Value::Null, Value::Integer),
                        ]
                    })
                    .collect::<Vec<_>>(),
            ))
        }
        _ => return None,
    })
}

#[cfg(test)]
#[path = "remote_queries_tests.rs"]
mod tests;
