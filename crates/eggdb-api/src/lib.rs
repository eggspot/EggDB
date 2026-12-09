//! EggDB's REST API generated from the schema (D235), following the URL conventions PostgREST
//! documents so its clients and examples work: `GET /<table>` with `select`, column filters
//! (`eq`, `neq`, `gt`, `gte`, `lt`, `lte`, `like`, `ilike`, `is`, `in`, and `not.` before any),
//! `order`, `limit`, `offset` and `Prefer: count=exact`; `POST` to insert one object or an array;
//! `PATCH` and `DELETE` with filters; `Prefer: return=representation` to get the rows back; and
//! `GET /` listing the tables and their columns. Every request runs as SQL in a session of the
//! signed-in user, so roles and row security apply unchanged. Rows read with `GET` are sent as
//! they are written out, in HTTP/1.1 chunks, so a large result never sits in memory twice.
//! `POST /graphql` (or `/v1/graphql`) answers GraphQL queries and mutations over the same
//! tables in Hasura's style, and `/odata` serves them as an OData v4 service. A `GET` of a
//! table with `Accept: text/event-stream`, and a GraphQL subscription, stay open as a live
//! query that sends Server-Sent Events whenever its result changes.
//! PostgREST and Hasura are trademarks of their owners; EggDB is compatible with their
//! conventions.

mod atlas;
mod cql2;
mod graphql;
mod graphql_execute;
mod graphql_schema;
mod grpc;
mod live;
mod live_ws;
mod realtime_channels;
mod saml_pages;
mod scim;
mod odata;
mod ogc;
mod openmetadata;
mod ogc_tiles;
mod request;

pub use grpc::{GrpcApi, serve_grpc};

use eggdb_http::{Reply, Request, Response, StreamedResponse};
use eggdb_sql::json::{Json, Node, parse_document};
use eggdb_sql::{Dialect, KeyValueStore, QueryResult, Session, Value};
use request::{Embed, Query, call_arguments, identifier, literal};
use eggdb_auth::{AuthMethod, AuthRules};
use std::io::{self, Write};
use std::sync::Arc;

/// The largest request body the API accepts.
pub const MAX_REQUEST_BYTES: usize = 8 << 20;

/// The REST API over one database.
pub struct Endpoint<'s, S: KeyValueStore> {
    store: &'s S,
    user: String,
    password_sha256: [u8; 32],
    database: String,
    schema: String,
    auth_rules: Option<Arc<AuthRules>>,
    claims: Option<String>,
}

enum Caller {
    Server,
    Role(String, Option<String>),
    Refused(String),
}

fn token_claims(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let standard: String = payload
        .trim_end_matches('=')
        .chars()
        .map(|character| match character {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let padded = format!("{standard}{}", "=".repeat((4 - standard.len() % 4) % 4));
    let decoded = eggdb_crypto::base64_decode(padded.as_bytes()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    matches!(parse_document(&text).ok()?.value, Json::Object(_)).then_some(text)
}

impl<S: KeyValueStore> std::fmt::Debug for Endpoint<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("user", &self.user)
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32))
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn json(status: u16, body: String) -> Response {
    Response {
        status,
        content_type: "application/json; charset=utf-8".to_owned(),
        body: body.into_bytes(),
        headers: Vec::new(),
    }
}

fn failure(status: u16, code: &str, message: &str) -> Response {
    json(
        status,
        format!(
            "{{\"code\":{},\"message\":{},\"details\":null,\"hint\":null}}",
            json_string(code),
            json_string(message)
        ),
    )
}

fn value_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Boolean(flag) => flag.to_string(),
        Value::SmallInt(_) | Value::Integer(_) | Value::BigInt(_) | Value::Numeric(_) => {
            value.to_text().unwrap_or_default()
        }
        Value::Double(number) if number.is_finite() => format!("{number}"),
        Value::Real(number) if number.is_finite() => format!("{number}"),
        Value::Json(text) | Value::Jsonb(text) => text.clone(),
        other => json_string(&other.to_text().unwrap_or_default()),
    }
}

fn column_names(result: &QueryResult) -> Vec<String> {
    result
        .columns
        .iter()
        .flatten()
        .map(|column| json_string(&column.name))
        .collect()
}

fn row_json(names: &[String], row: &[Value]) -> String {
    let fields: Vec<String> = names
        .iter()
        .zip(row)
        .map(|(name, value)| format!("{name}:{}", value_json(value)))
        .collect();
    format!("{{{}}}", fields.join(","))
}

fn websocket_token(request: &Request) -> Option<String> {
    request
        .query
        .as_deref()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| matches!(*name, "apikey" | "access_token"))
        .map(|(_, value)| request::percent_decode(value))
        .filter(|token| token.contains('.'))
}

fn rows_json(result: &QueryResult) -> String {
    let names = column_names(result);
    let rows: Vec<String> = result
        .rows
        .iter()
        .map(|row| row_json(&names, row))
        .collect();
    format!("[{}]", rows.join(","))
}

fn write_rows_json(result: &QueryResult, out: &mut dyn Write) -> io::Result<()> {
    let names = column_names(result);
    out.write_all(b"[")?;
    for (index, row) in result.rows.iter().enumerate() {
        if index > 0 {
            out.write_all(b",")?;
        }
        out.write_all(row_json(&names, row).as_bytes())?;
    }
    out.write_all(b"]")
}

fn json_literal(node: &Node, text: &str) -> Result<String, String> {
    Ok(match &node.value {
        Json::Null => "NULL".to_owned(),
        Json::Boolean(flag) => if *flag { "TRUE" } else { "FALSE" }.to_owned(),
        Json::Number(number) => {
            if !number.bytes().all(|byte| {
                byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E')
            }) {
                return Err(format!("{number} is not a number"));
            }
            number.clone()
        }
        Json::String(value) => literal(value),
        Json::Array(_) | Json::Object(_) => format!(
            "{}::jsonb",
            literal(text.get(node.start..node.end).unwrap_or_default())
        ),
    })
}

fn sql_failure(error: &eggdb_sql::SqlError) -> Response {
    let code = error.state().code().to_owned();
    let status = match code.as_str() {
        "42P01" | "42703" => 404,
        "42501" => 403,
        "23505" => 409,
        "23502" | "23503" | "23514" | "22P02" | "22023" | "42601" => 400,
        _ => 400,
    };
    failure(status, &code, error.message())
}

impl<'s, S: KeyValueStore> Endpoint<'s, S> {
    /// The API over `store`'s tables in `schema`, run as `user` in `database`, for clients
    /// that sign in with `user` and the password whose SHA-256 is `password_sha256`.
    pub fn new(
        store: &'s S,
        user: &str,
        password_sha256: [u8; 32],
        database: &str,
        schema: &str,
    ) -> Self {
        Self {
            store,
            user: user.to_owned(),
            password_sha256,
            database: database.to_owned(),
            schema: schema.to_owned(),
            auth_rules: None,
            claims: None,
        }
    }

    /// Also accepts `Authorization: Bearer <token>` for the users whose rule in `rules` is
    /// `jwt`: the request then runs as the role the token names, under that role's privileges
    /// and row-level security.
    #[must_use]
    pub fn with_auth_rules(mut self, rules: Arc<AuthRules>) -> Self {
        self.auth_rules = Some(rules);
        self
    }

    fn caller(&self, request: &Request) -> Caller {
        let query_token = (eggdb_http::wants_websocket(request) && request.header("authorization").is_none())
            .then(|| websocket_token(request))
            .flatten();
        let Some(token) = request
            .header("authorization")
            .and_then(|header| header.strip_prefix("Bearer "))
            .or(query_token.as_deref())
        else {
            return if self.authorized(request) {
                Caller::Server
            } else {
                Caller::Refused("sign in with the server's user and password (HTTP Basic)".to_owned())
            };
        };
        let Some(rules) = &self.auth_rules else {
            return Caller::Refused("this server takes no bearer tokens".to_owned());
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX));
        let mut why = "this server takes no bearer tokens".to_owned();
        for (keys, policy) in rules.bearer_methods() {
            match eggdb_auth::jwt::verify(token.trim(), keys, policy, now) {
                Ok(role) => {
                    let signs_in_this_role = match rules.method_for(&role) {
                        AuthMethod::Jwt { policy: own, .. } | AuthMethod::OAuthBearer { policy: own, .. } => own == policy,
                        _ => return Caller::Refused(format!("{role} does not sign in with a token")),
                    };
                    if !signs_in_this_role {
                        return Caller::Refused(format!("{role} signs in with tokens from another issuer"));
                    }
                    let may_log_in = self
                        .store
                        .begin_read()
                        .ok()
                        .and_then(|reader| eggdb_sql::stored_role(&reader, &role).ok().flatten())
                        .is_some_and(|stored| stored.login);
                    if !may_log_in {
                        return Caller::Refused(format!("{role} may not log in"));
                    }
                    return Caller::Role(role, token_claims(token.trim()));
                }
                Err(error) => why = error.to_string(),
            }
        }
        Caller::Refused(why)
    }

    pub(crate) fn copy(&self) -> Self {
        Self {
            store: self.store,
            user: self.user.clone(),
            password_sha256: self.password_sha256,
            database: self.database.clone(),
            schema: self.schema.clone(),
            auth_rules: self.auth_rules.clone(),
            claims: self.claims.clone(),
        }
    }

    fn acting_as(&self, role: String, claims: Option<String>) -> Self {
        Self {
            store: self.store,
            user: role,
            password_sha256: self.password_sha256,
            database: self.database.clone(),
            schema: self.schema.clone(),
            auth_rules: None,
            claims,
        }
    }

    fn authorized(&self, request: &Request) -> bool {
        let Some(encoded) = request
            .header("authorization")
            .and_then(|header| header.strip_prefix("Basic "))
        else {
            return false;
        };
        let Ok(decoded) = eggdb_crypto::base64_decode(encoded.trim().as_bytes()) else {
            return false;
        };
        let Some(split) = decoded.iter().position(|&byte| byte == b':') else {
            return false;
        };
        eggdb_crypto::constant_time_eq(&decoded[..split], self.user.as_bytes())
            && eggdb_crypto::constant_time_eq(
                &eggdb_crypto::sha256(&decoded[split + 1..]),
                &self.password_sha256,
            )
    }

    fn session(&self) -> Result<Session<'s>, eggdb_sql::SqlError> {
        let mut session = Session::with_dialect(self.store, Dialect::PostgreSql);
        session.identify(&self.user, &self.database);
        session.set_protocol("rest");
        if let Some(claims) = &self.claims {
            session.execute(&format!("SELECT set_config('request.jwt.claims', {}, false)", literal(claims)), &mut |_| {})?;
        }
        Ok(session)
    }

    fn run(&self, sql: &str) -> Result<Vec<QueryResult>, eggdb_sql::SqlError> {
        let mut session = self.session()?;
        let mut results = Vec::new();
        session.execute(sql, &mut |result| results.push(result))?;
        Ok(results)
    }

    fn atomically<T>(
        &self,
        body: impl FnOnce(&mut dyn FnMut(&str) -> Result<Vec<QueryResult>, eggdb_sql::SqlError>) -> Result<T, Response>,
    ) -> Result<T, Response> {
        let failed = |error: eggdb_sql::SqlError| failure(500, error.state().code(), &error.to_string());
        let mut session = self.session().map_err(failed)?;
        session.execute("BEGIN", &mut |_| {}).map_err(failed)?;
        let outcome = {
            let mut execute = |sql: &str| -> Result<Vec<QueryResult>, eggdb_sql::SqlError> {
                let mut results = Vec::new();
                session.execute(sql, &mut |result| results.push(result))?;
                Ok(results)
            };
            body(&mut execute)
        };
        match outcome {
            Ok(value) => {
                session.execute("COMMIT", &mut |_| {}).map_err(failed)?;
                Ok(value)
            }
            Err(response) => {
                let _ = session.execute("ROLLBACK", &mut |_| {});
                Err(response)
            }
        }
    }

    /// Answers one HTTP request with its whole response in memory.
    pub fn answer(&self, request: &Request) -> Response {
        self.reply(request).into_response()
    }

    /// Answers one HTTP request; the rows of a `GET` are a [`StreamedResponse`], written as
    /// they are sent.
    pub fn reply(&self, request: &Request) -> Reply<'s> {
        if let Some(page) = self.saml_page(request.path.trim_matches('/'), request) {
            return page.into();
        }
        let path = request.path.trim_matches('/');
        let scim_path = path == "scim/v2" || path.starts_with("scim/v2/");
        match self.caller(request) {
            Caller::Server if scim_path => self
                .scim_page(path, request)
                .unwrap_or_else(|| failure(404, "PGRST125", "no such SCIM path"))
                .into(),
            Caller::Server => self.serve(request),
            Caller::Role(..) if scim_path => {
                failure(403, "42501", "SCIM provisioning is the server user's").into()
            }
            Caller::Role(role, claims) => self.acting_as(role, claims).serve(request),
            Caller::Refused(why) => {
                let mut response = failure(401, "PGRST301", &why);
                response.headers.push((
                    "WWW-Authenticate".to_owned(),
                    if self.auth_rules.is_some() {
                        "Bearer realm=\"eggdb\", Basic realm=\"eggdb\"".to_owned()
                    } else {
                        "Basic realm=\"eggdb\"".to_owned()
                    },
                ));
                response.into()
            }
        }
    }

    fn serve(&self, request: &Request) -> Reply<'s> {
        let path = request.path.trim_matches('/');
        if path.is_empty() {
            let wants_openapi = request
                .header("accept")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains("openapi");
            return if wants_openapi {
                self.openapi().into()
            } else {
                self.describe().into()
            };
        }
        if path == "odata" || path.starts_with("odata/") {
            return self.odata(path["odata".len()..].trim_start_matches('/'), request).into();
        }
        if eggdb_http::wants_websocket(request) {
            return match path {
                "graphql" | "v1/graphql" => self.graphql_websocket(request),
                "realtime" => self.live_websocket(request),
                "realtime/v1/websocket" => self.realtime_channels(request),
                _ => failure(404, "PGRST125", "WebSockets are served at /graphql, /realtime and /realtime/v1/websocket").into(),
            };
        }
        if path == "graphql" || path == "v1/graphql" {
            return self.graphql(request);
        }
        if path == "grpc/eggdb.proto" {
            return match self.grpc_proto() {
                Ok(text) => Response {
                    status: 200,
                    content_type: "text/plain; charset=utf-8".to_owned(),
                    body: text.into_bytes(),
                    headers: Vec::new(),
                }
                .into(),
                Err(error) => failure(500, error.state().code(), &error.to_string()).into(),
            };
        }
        if let Some(rest) = path.strip_prefix("atlas/") {
            return self.atlas(rest, request).into();
        }
        if let Some(rest) = path.strip_prefix("openmetadata/") {
            return self.openmetadata(rest, request).into();
        }
        if path == "ogc" || path.starts_with("ogc/") {
            return self.ogc(&path[3..], request).into();
        }
        if let Some(function) = path.strip_prefix("rpc/") {
            let arguments =
                match call_arguments(request.query.as_deref().unwrap_or_default()) {
                    Ok(arguments) => arguments,
                    Err(message) => return failure(400, "PGRST100", &message).into(),
                };
            return self
                .call(function, request.method.as_str(), &request.body, &arguments)
                .into();
        }
        let Some(table) = identifier(path) else {
            return failure(404, "PGRST205", &format!("no table named {path}")).into();
        };
        let query = match Query::parse(request.query.as_deref().unwrap_or_default()) {
            Ok(query) => query,
            Err(message) => return failure(400, "PGRST100", &message).into(),
        };
        let target = format!(
            "{}.{table}",
            identifier(&self.schema).unwrap_or_else(|| "public".to_owned())
        );
        let prefer = request
            .header("prefer")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let representation = prefer.contains("return=representation");
        let resolution = if prefer.contains("resolution=merge-duplicates") {
            Some(true)
        } else if prefer.contains("resolution=ignore-duplicates") {
            Some(false)
        } else {
            None
        };
        match request.method.as_str() {
            "GET" if live::wanted(request) => match self.read_sql(&target, path, &query) {
                Ok(sql) => self.live_rows(sql, live::LiveOptions::of(request)),
                Err(response) => response.into(),
            },
            "GET" | "HEAD" => self.read(&target, path, &query, prefer.contains("count=exact")),
            "POST" => self
                .insert(&target, &request.body, representation, &query, resolution)
                .into(),
            "PATCH" => self
                .update(&target, &request.body, &query, representation)
                .into(),
            "DELETE" => self.delete(&target, &query, representation).into(),
            _ => failure(405, "PGRST117", "use GET, POST, PATCH or DELETE").into(),
        }
    }

    fn describe(&self) -> Response {
        let sql = format!(
            "SELECT table_name, column_name, data_type FROM information_schema.columns WHERE table_schema = {} ORDER BY table_name, ordinal_position",
            literal(&self.schema)
        );
        match self.run(&sql) {
            Ok(results) => {
                let mut tables: Vec<(String, Vec<String>)> = Vec::new();
                for row in results
                    .iter()
                    .filter(|result| result.columns.is_some())
                    .flat_map(|result| result.rows.iter())
                {
                    let text = |at: usize| row.get(at).and_then(Value::to_text).unwrap_or_default();
                    let column = format!(
                        "{}:{{\"type\":{}}}",
                        json_string(&text(1)),
                        json_string(&text(2))
                    );
                    match tables.last_mut() {
                        Some((name, columns)) if *name == text(0) => columns.push(column),
                        _ => tables.push((text(0), vec![column])),
                    }
                }
                let described: Vec<String> = tables
                    .iter()
                    .map(|(name, columns)| {
                        format!(
                            "{}:{{\"columns\":{{{}}}}}",
                            json_string(name),
                            columns.join(",")
                        )
                    })
                    .collect();
                json(
                    200,
                    format!(
                        "{{\"schema\":{},\"tables\":{{{}}}}}",
                        json_string(&self.schema),
                        described.join(",")
                    ),
                )
            }
            Err(error) => sql_failure(&error),
        }
    }

    fn relationship(&self, parent: &str, embed: &Embed) -> Result<String, Response> {
        let schema_literal = literal(&self.schema);
        let sql = format!(
            "SELECT fk.constraint_name, fk.table_name, fk.column_name, pk.table_name, pk.column_name FROM information_schema.referential_constraints rc JOIN information_schema.key_column_usage fk ON fk.constraint_schema = rc.constraint_schema AND fk.constraint_name = rc.constraint_name JOIN information_schema.key_column_usage pk ON pk.constraint_schema = rc.unique_constraint_schema AND pk.constraint_name = rc.unique_constraint_name AND pk.ordinal_position = fk.position_in_unique_constraint WHERE fk.table_schema = {schema_literal} AND ((fk.table_name = {parent_literal} AND pk.table_name = {child_literal}) OR (fk.table_name = {child_literal} AND pk.table_name = {parent_literal})) ORDER BY fk.constraint_name, fk.ordinal_position",
            parent_literal = literal(parent),
            child_literal = literal(&embed.table),
        );
        let rows = self.run(&sql).map_err(|error| sql_failure(&error))?;
        let mut constraints: Vec<(String, bool, Vec<(String, String)>)> = Vec::new();
        for row in rows
            .iter()
            .filter(|result| result.columns.is_some())
            .flat_map(|result| result.rows.iter())
        {
            let text = |at: usize| row.get(at).and_then(Value::to_text).unwrap_or_default();
            let (name, fk_table, fk_column, pk_table, pk_column) =
                (text(0), text(1), text(2), text(3), text(4));
            let to_one = fk_table == parent && pk_table == embed.table;
            let pair = if to_one {
                (pk_column, fk_column)
            } else {
                (fk_column, pk_column)
            };
            match constraints.last_mut() {
                Some((last, _, pairs)) if *last == name => pairs.push(pair),
                _ => constraints.push((name, to_one, vec![pair])),
            }
        }
        if let Some(hint) = &embed.hint {
            constraints.retain(|(name, _, pairs)| {
                name == hint || pairs.iter().any(|(child, parent)| child == hint || parent == hint)
            });
        }
        let (to_one, pairs) = match constraints.as_slice() {
            [] => {
                return Err(failure(
                    400,
                    "PGRST200",
                    &format!("no foreign key relates {parent} and {}", embed.table),
                ));
            }
            [(_, to_one, pairs)] => (*to_one, pairs.clone()),
            _ => {
                return Err(failure(
                    300,
                    "PGRST201",
                    &format!(
                        "more than one foreign key relates {parent} and {}; name one with {}!<constraint>",
                        embed.table, embed.table
                    ),
                ));
            }
        };
        let fields = match &embed.columns {
            Some(columns) => columns
                .iter()
                .map(|(label, column)| format!("{}, eggdb_embed.{column}", literal(label)))
                .collect::<Vec<String>>(),
            None => {
                let sql = format!(
                    "SELECT column_name FROM information_schema.columns WHERE table_schema = {schema_literal} AND table_name = {} ORDER BY ordinal_position",
                    literal(&embed.table)
                );
                let rows = self.run(&sql).map_err(|error| sql_failure(&error))?;
                rows.iter()
                    .filter(|result| result.columns.is_some())
                    .flat_map(|result| result.rows.iter())
                    .filter_map(|row| row.first().and_then(Value::to_text))
                    .filter_map(|name| {
                        identifier(&name)
                            .map(|quoted| format!("{}, eggdb_embed.{quoted}", literal(&name)))
                    })
                    .collect()
            }
        };
        let joined: Vec<String> = pairs
            .iter()
            .filter_map(|(child, parent)| {
                Some(format!(
                    "eggdb_embed.{} = eggdb_parent.{}",
                    identifier(child)?,
                    identifier(parent)?
                ))
            })
            .collect();
        let schema = identifier(&self.schema).unwrap_or_else(|| "public".to_owned());
        let child = identifier(&embed.table).unwrap_or_default();
        let label = identifier(&embed.label).unwrap_or_default();
        let object = format!("json_build_object({})", fields.join(", "));
        Ok(if to_one {
            format!(
                "(SELECT {object} FROM {schema}.{child} AS eggdb_embed WHERE {} LIMIT 1) AS {label}",
                joined.join(" AND ")
            )
        } else {
            format!(
                "(SELECT coalesce(json_agg({object}), '[]'::json) FROM {schema}.{child} AS eggdb_embed WHERE {}) AS {label}",
                joined.join(" AND ")
            )
        })
    }

    fn read_sql(&self, target: &str, table: &str, query: &Query) -> Result<String, Response> {
        Ok(if query.embeds.is_empty() {
            format!(
                "SELECT {} FROM {target}{}{}{}",
                query.projection(),
                query.where_clause(),
                query.order_clause(),
                query.page_clause()
            )
        } else {
            let mut items = query.parent_columns();
            for embed in &query.embeds {
                items.push(self.relationship(table, embed)?);
            }
            format!(
                "SELECT {} FROM {target} AS eggdb_parent{}{}{}",
                items.join(", "),
                query.where_clause(),
                query.order_clause(),
                query.page_clause()
            )
        })
    }

    fn read(&self, target: &str, table: &str, query: &Query, count: bool) -> Reply<'static> {
        let sql = match self.read_sql(target, table, query) {
            Ok(sql) => sql,
            Err(response) => return response.into(),
        };
        let rows = match self.run(&sql) {
            Ok(results) => results
                .into_iter()
                .rev()
                .find(|result| result.columns.is_some()),
            Err(error) => return sql_failure(&error).into(),
        };
        let Some(rows) = rows else {
            return json(200, "[]".to_owned()).into();
        };
        let first = query.offset.unwrap_or(0);
        let shown = rows.rows.len() as u64;
        let range = if shown == 0 {
            "*".to_owned()
        } else {
            format!("{first}-{}", first + shown - 1)
        };
        let total = if count {
            match self.run(&format!(
                "SELECT count(*) FROM {target}{}",
                query.where_clause()
            )) {
                Ok(results) => results
                    .iter()
                    .rev()
                    .find_map(|result| {
                        result
                            .rows
                            .first()
                            .and_then(|row| row.first())
                            .and_then(Value::to_text)
                    })
                    .unwrap_or_else(|| "*".to_owned()),
                Err(error) => return sql_failure(&error).into(),
            }
        } else {
            "*".to_owned()
        };
        let held_bytes = rows
            .rows
            .iter()
            .map(|row| eggdb_sql::held_row_bytes(row))
            .fold(0usize, usize::saturating_add);
        StreamedResponse::new(200, "application/json; charset=utf-8", move |out| {
            write_rows_json(&rows, out)
        })
        .with_header("Content-Range", &format!("{range}/{total}"))
        .with_held_bytes(held_bytes)
        .into()
    }

    fn primary_key(&self, target: &str) -> Vec<String> {
        let table = target.rsplit('.').next().unwrap_or(target).trim_matches('"');
        let sql = format!(
            "SELECT k.column_name FROM information_schema.table_constraints c JOIN information_schema.key_column_usage k ON k.constraint_name = c.constraint_name AND k.table_schema = c.table_schema AND k.table_name = c.table_name WHERE c.constraint_type = 'PRIMARY KEY' AND c.table_schema = {} AND c.table_name = {} ORDER BY k.ordinal_position",
            literal(&self.schema),
            literal(table)
        );
        self.run(&sql)
            .map(|results| {
                results
                    .iter()
                    .flat_map(|result| result.rows.iter())
                    .filter_map(|row| row.first().and_then(Value::to_text))
                    .filter_map(|name| identifier(&name))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn insert(
        &self,
        target: &str,
        body: &[u8],
        representation: bool,
        query: &Query,
        resolution: Option<bool>,
    ) -> Response {
        let text = String::from_utf8_lossy(body).into_owned();
        let Ok(document) = parse_document(&text) else {
            return failure(400, "PGRST102", "the body is not valid JSON");
        };
        let objects: Vec<&Node> = match &document.value {
            Json::Object(_) => vec![&document],
            Json::Array(items) => items.iter().collect(),
            _ => return failure(400, "PGRST102", "send a JSON object or an array of objects"),
        };
        let mut columns: Vec<String> = Vec::new();
        for object in &objects {
            let Json::Object(members) = &object.value else {
                return failure(400, "PGRST102", "every element must be a JSON object");
            };
            for (name, _) in members {
                if !columns.contains(name) {
                    columns.push(name.clone());
                }
            }
        }
        if columns.is_empty() {
            return failure(400, "PGRST102", "the objects have no columns");
        }
        let mut quoted = Vec::with_capacity(columns.len());
        for column in &columns {
            match identifier(column) {
                Some(name) => quoted.push(name),
                None => return failure(400, "PGRST204", &format!("{column} is not a column name")),
            }
        }
        let mut rows = Vec::with_capacity(objects.len());
        for object in &objects {
            let Json::Object(members) = &object.value else {
                continue;
            };
            let mut cells = Vec::with_capacity(columns.len());
            for column in &columns {
                let cell = match members.iter().find(|(name, _)| name == column) {
                    Some((_, node)) => match json_literal(node, &text) {
                        Ok(cell) => cell,
                        Err(message) => return failure(400, "PGRST102", &message),
                    },
                    None => "DEFAULT".to_owned(),
                };
                cells.push(cell);
            }
            rows.push(format!("({})", cells.join(", ")));
        }
        let returning = if representation {
            format!(" RETURNING {}", query.projection())
        } else {
            String::new()
        };
        let conflict = match resolution {
            None => String::new(),
            Some(merge) => {
                let keys = query
                    .on_conflict
                    .clone()
                    .unwrap_or_else(|| self.primary_key(target));
                if keys.is_empty() {
                    return failure(
                        400,
                        "PGRST109",
                        "an upsert needs on_conflict=columns or a primary key",
                    );
                }
                let updated: Vec<String> = quoted
                    .iter()
                    .filter(|column| !keys.contains(column))
                    .map(|column| format!("{column} = EXCLUDED.{column}"))
                    .collect();
                if merge && !updated.is_empty() {
                    format!(
                        " ON CONFLICT ({}) DO UPDATE SET {}",
                        keys.join(", "),
                        updated.join(", ")
                    )
                } else {
                    format!(" ON CONFLICT ({}) DO NOTHING", keys.join(", "))
                }
            }
        };
        let sql = format!(
            "INSERT INTO {target} ({}) VALUES {}{conflict}{returning}",
            quoted.join(", "),
            rows.join(", ")
        );
        self.changed(&sql, representation, 201)
    }

    fn update(&self, target: &str, body: &[u8], query: &Query, representation: bool) -> Response {
        let text = String::from_utf8_lossy(body).into_owned();
        let Ok(document) = parse_document(&text) else {
            return failure(400, "PGRST102", "the body is not valid JSON");
        };
        let Json::Object(members) = &document.value else {
            return failure(
                400,
                "PGRST102",
                "send a JSON object of the columns to change",
            );
        };
        let mut assignments = Vec::with_capacity(members.len());
        for (name, node) in members {
            let Some(column) = identifier(name) else {
                return failure(400, "PGRST204", &format!("{name} is not a column name"));
            };
            match json_literal(node, &text) {
                Ok(value) => assignments.push(format!("{column} = {value}")),
                Err(message) => return failure(400, "PGRST102", &message),
            }
        }
        if assignments.is_empty() {
            return failure(400, "PGRST102", "the object has no columns");
        }
        let returning = if representation {
            format!(" RETURNING {}", query.projection())
        } else {
            String::new()
        };
        self.changed(
            &format!(
                "UPDATE {target} SET {}{}{returning}",
                assignments.join(", "),
                query.where_clause()
            ),
            representation,
            200,
        )
    }

    fn delete(&self, target: &str, query: &Query, representation: bool) -> Response {
        let returning = if representation {
            format!(" RETURNING {}", query.projection())
        } else {
            String::new()
        };
        self.changed(
            &format!("DELETE FROM {target}{}{returning}", query.where_clause()),
            representation,
            200,
        )
    }

    fn call(
        &self,
        function: &str,
        method: &str,
        body: &[u8],
        query_arguments: &[(String, String)],
    ) -> Response {
        let Some(name) = identifier(function) else {
            return failure(404, "PGRST202", &format!("no function named {function}"));
        };
        let mut arguments: Vec<String> = Vec::new();
        match method {
            "GET" | "HEAD" => {
                for (parameter, value) in query_arguments {
                    arguments.push(format!("{parameter} => {}", literal(value)));
                }
            }
            "POST" => {
                let text = String::from_utf8_lossy(body).into_owned();
                if !text.trim().is_empty() {
                    let Ok(document) = parse_document(&text) else {
                        return failure(400, "PGRST102", "the body is not valid JSON");
                    };
                    let Json::Object(members) = &document.value else {
                        return failure(400, "PGRST102", "send the arguments as one JSON object");
                    };
                    for (parameter, node) in members {
                        let Some(parameter) = identifier(parameter) else {
                            return failure(400, "PGRST102", &format!("{parameter} is not a parameter name"));
                        };
                        match json_literal(node, &text) {
                            Ok(value) => arguments.push(format!("{parameter} => {value}")),
                            Err(message) => return failure(400, "PGRST102", &message),
                        }
                    }
                }
            }
            _ => return failure(405, "PGRST117", "call a function with GET or POST"),
        }
        let schema = identifier(&self.schema).unwrap_or_else(|| "public".to_owned());
        let sql = format!("SELECT * FROM {schema}.{name}({})", arguments.join(", "));
        match self.run(&sql) {
            Ok(results) => {
                let Some(rows) = results.iter().rev().find(|result| result.columns.is_some()) else {
                    return json(200, "null".to_owned());
                };
                let names = column_names(rows);
                let scalar = names.len() == 1
                    && rows.rows.len() == 1
                    && names[0].eq_ignore_ascii_case(function);
                if scalar {
                    return json(200, value_json(&rows.rows[0][0]));
                }
                json(200, rows_json(rows))
            }
            Err(error) => sql_failure(&error),
        }
    }

    fn openapi(&self) -> Response {
        let sql = format!(
            "SELECT table_name, column_name, data_type, is_nullable FROM information_schema.columns WHERE table_schema = {} ORDER BY table_name, ordinal_position",
            literal(&self.schema)
        );
        let results = match self.run(&sql) {
            Ok(results) => results,
            Err(error) => return sql_failure(&error),
        };
        let mut tables: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
        for row in results
            .iter()
            .filter(|result| result.columns.is_some())
            .flat_map(|result| result.rows.iter())
        {
            let text = |at: usize| row.get(at).and_then(Value::to_text).unwrap_or_default();
            let kind = match text(2).as_str() {
                "smallint" | "integer" | "bigint" => "integer",
                "real" | "double precision" | "numeric" => "number",
                "boolean" => "boolean",
                "json" | "jsonb" => "object",
                _ => "string",
            };
            let property = format!("{}:{{\"type\":\"{kind}\",\"format\":{}}}", json_string(&text(1)), json_string(&text(2)));
            let required = text(3) == "NO";
            match tables.last_mut() {
                Some((name, properties, needed)) if *name == text(0) => {
                    properties.push(property);
                    if required {
                        needed.push(json_string(&text(1)));
                    }
                }
                _ => tables.push((
                    text(0),
                    vec![property],
                    if required { vec![json_string(&text(1))] } else { Vec::new() },
                )),
            }
        }
        let rows_reply = |name: &str| {
            format!(
                "{{\"200\":{{\"description\":\"OK\",\"content\":{{\"application/json\":{{\"schema\":{{\"type\":\"array\",\"items\":{{\"$ref\":\"#/components/schemas/{name}\"}}}}}}}}}}}}"
            )
        };
        let paths: Vec<String> = tables
            .iter()
            .map(|(name, _, _)| {
                let body = format!(
                    "\"requestBody\":{{\"content\":{{\"application/json\":{{\"schema\":{{\"$ref\":\"#/components/schemas/{name}\"}}}}}}}}"
                );
                format!(
                    "{}:{{\"get\":{{\"tags\":[{}],\"responses\":{}}},\"post\":{{\"tags\":[{}],{body},\"responses\":{{\"201\":{{\"description\":\"Created\"}}}}}},\"patch\":{{\"tags\":[{}],{body},\"responses\":{{\"204\":{{\"description\":\"No Content\"}}}}}},\"delete\":{{\"tags\":[{}],\"responses\":{{\"204\":{{\"description\":\"No Content\"}}}}}}}}",
                    json_string(&format!("/{name}")),
                    json_string(name),
                    rows_reply(name),
                    json_string(name),
                    json_string(name),
                    json_string(name),
                )
            })
            .collect();
        let schemas: Vec<String> = tables
            .iter()
            .map(|(name, properties, required)| {
                format!(
                    "{}:{{\"type\":\"object\",\"required\":[{}],\"properties\":{{{}}}}}",
                    json_string(name),
                    required.join(","),
                    properties.join(",")
                )
            })
            .collect();
        let mut response = json(
            200,
            format!(
                "{{\"openapi\":\"3.0.3\",\"info\":{{\"title\":{},\"version\":\"1\"}},\"paths\":{{{}}},\"components\":{{\"schemas\":{{{}}}}}}}",
                json_string(&format!("EggDB {} {}", self.database, self.schema)),
                paths.join(","),
                schemas.join(",")
            ),
        );
        response.content_type = "application/openapi+json; charset=utf-8".to_owned();
        response
    }

    fn changed(&self, sql: &str, representation: bool, status: u16) -> Response {
        match self.run(sql) {
            Ok(results) => {
                if representation {
                    let rows = results.iter().rev().find(|result| result.columns.is_some());
                    json(status, rows.map_or_else(|| "[]".to_owned(), rows_json))
                } else {
                    json(if status == 201 { 201 } else { 204 }, String::new())
                }
            }
            Err(error) => sql_failure(&error),
        }
    }
}

#[cfg(test)]
mod tests;
