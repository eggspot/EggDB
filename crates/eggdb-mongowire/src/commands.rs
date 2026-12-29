use crate::cursors::Cursors;
use crate::server::{ServerConfig, Session};
use eggdb_auth::scram::{ScramExchange, ScramFailure, ScramVerifier};
use eggdb_auth::scram_sha1::{SCRAM_SHA_1, ScramSha1Exchange, ScramSha1Verifier};
use eggdb_bson::{Bson, Document, compare};
use eggdb_documents::{
    DocumentError, Filter, Modification, Projection, SortSpec, Store, UpdateOptions,
    filter_with_time, parse_filter, parse_projection, parse_sort, parse_update_statement,
};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_WIRE_VERSION: i32 = 17;
pub(crate) const COMPATIBLE_VERSION: &str = "6.0.0";
const DEFAULT_FIRST_BATCH: usize = 101;
const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_WRITE_BATCH: usize = 100_000;

/// What every connection of one server shares.
pub(crate) struct Shared<'s> {
    pub(crate) store: &'s Store<'s>,
    pub(crate) config: &'s ServerConfig,
    pub(crate) logins: Option<&'s dyn crate::server::RoleLogins>,
    pub(crate) cursors: Mutex<Cursors<'s>>,
    pub(crate) started: Instant,
}

pub(crate) fn text(value: &str) -> Bson {
    Bson::String(value.to_owned())
}

pub(crate) fn document(entries: Vec<(&str, Bson)>) -> Document {
    Document::from_entries(
        entries
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

pub(crate) fn ok(mut reply: Document) -> Document {
    reply.insert("ok", Bson::Double(1.0));
    reply
}

pub(crate) fn failure(error: &DocumentError) -> Document {
    document(vec![
        ("ok", Bson::Double(0.0)),
        ("errmsg", text(&error.message)),
        ("code", Bson::Int32(error.code)),
        ("codeName", text(error.code_name)),
    ])
}

fn command_failure(code: i32, code_name: &'static str, message: impl Into<String>) -> Document {
    failure(&DocumentError {
        code,
        code_name,
        message: message.into(),
    })
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

pub(crate) fn collection_name<'b>(
    body: &'b Document,
    command: &str,
) -> Result<&'b str, DocumentError> {
    match body.get(command) {
        Some(Bson::String(name)) => {
            eggdb_documents::check_collection_name(name)?;
            Ok(name)
        }
        _ => Err(DocumentError::bad_value(format!(
            "collection name has invalid type {}",
            body.get(command).map_or("missing", Bson::type_name)
        ))),
    }
}

pub(crate) fn filter_of(body: &Document, name: &str) -> Result<Filter, DocumentError> {
    match body.get(name) {
        None | Some(Bson::Null) => parse_filter(&Document::new()),
        Some(Bson::Document(filter)) => parse_filter(&filter_with_time(filter, now_ms())),
        Some(other) => Err(DocumentError::type_mismatch(format!(
            "BSON field '{name}' is the wrong type '{}', expected type 'object'",
            other.type_name()
        ))),
    }
}

fn sort_of(body: &Document, name: &str) -> Result<SortSpec, DocumentError> {
    match body.get(name) {
        None | Some(Bson::Null) => Ok(SortSpec::default()),
        Some(Bson::Document(sort)) => parse_sort(sort),
        Some(other) => Err(DocumentError::type_mismatch(format!(
            "BSON field '{name}' is the wrong type '{}', expected type 'object'",
            other.type_name()
        ))),
    }
}

fn projection_of(body: &Document, name: &str) -> Result<Option<Projection>, DocumentError> {
    match body.get(name) {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::Document(spec)) if spec.is_empty() => Ok(None),
        Some(Bson::Document(spec)) => parse_projection(spec).map(Some),
        Some(other) => Err(DocumentError::type_mismatch(format!(
            "BSON field '{name}' is the wrong type '{}', expected type 'object'",
            other.type_name()
        ))),
    }
}

pub(crate) fn collation_of(
    body: &Document,
) -> Result<Option<eggdb_documents::Collation>, DocumentError> {
    match body.get("collation") {
        None | Some(Bson::Null) => Ok(None),
        Some(Bson::Document(given)) => eggdb_documents::Collation::parse(given),
        Some(_) => Err(DocumentError::type_mismatch(
            "BSON field 'collation' needs an object",
        )),
    }
}

fn raw_filter(body: &Document, name: &str) -> Document {
    match body.get(name) {
        Some(Bson::Document(filter)) => eggdb_documents::filter_with_time(filter, now_ms()),
        _ => Document::new(),
    }
}

fn collated_write_filter(
    shared: &Shared<'_>,
    database: &str,
    collection: &str,
    statement: &Document,
    filter_field: &str,
    sort: Option<&SortSpec>,
    only_one: bool,
) -> Result<Option<eggdb_documents::Filter>, DocumentError> {
    let Some(collation) = collation_of(statement)? else {
        return Ok(None);
    };
    let unsorted = SortSpec::default();
    collation.matched_ids_filter(
        shared.store,
        database,
        collection,
        &raw_filter(statement, filter_field),
        sort.unwrap_or(&unsorted),
        only_one,
    )
}

fn found_with(
    shared: &Shared<'_>,
    database: &str,
    collection: &str,
    body: &Document,
    filter_field: &str,
    filter: &eggdb_documents::Filter,
    sort: &SortSpec,
) -> Result<Vec<Document>, DocumentError> {
    match collation_of(body)? {
        Some(collation) => collation.find(
            shared.store,
            database,
            collection,
            &raw_filter(body, filter_field),
            sort,
        ),
        None => shared.store.find(database, collection, filter, sort),
    }
}

fn count_of(body: &Document, name: &str) -> Result<Option<i64>, DocumentError> {
    match body.get(name) {
        None | Some(Bson::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            DocumentError::type_mismatch(format!("BSON field '{name}' needs a number"))
        }),
    }
}

fn batch(remaining: &mut VecDeque<Document>, most: usize) -> (Vec<Bson>, usize) {
    let mut out = Vec::new();
    let mut bytes = 0;
    while out.len() < most {
        let Some(next) = remaining.front() else {
            break;
        };
        let size = next.to_bytes().len();
        if !out.is_empty() && bytes + size > MAX_BATCH_BYTES {
            break;
        }
        bytes += size;
        if let Some(next) = remaining.pop_front() {
            out.push(Bson::Document(next));
        }
    }
    (out, bytes)
}

pub(crate) const EXCEEDED_MEMORY_LIMIT: i32 = 146;

pub(crate) fn exceeded_memory_limit(what: &str) -> Document {
    command_failure(
        EXCEEDED_MEMORY_LIMIT,
        "ExceededMemoryLimit",
        format!(
            "{what} does not fit: the server's connections already hold their memory budget; retry once other clients close their cursors, or ask for a smaller batch"
        ),
    )
}

pub(crate) fn cursor_reply(
    shared: &Shared<'_>,
    namespace: String,
    mut remaining: VecDeque<Document>,
    first_batch: usize,
    single: bool,
) -> Document {
    let (first, _) = batch(&mut remaining, first_batch);
    let id = if remaining.is_empty() || single {
        0
    } else {
        let opened = shared
            .cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .open(namespace.clone(), remaining);
        match opened {
            Some(id) => id,
            None => return exceeded_memory_limit("the cursor's remaining documents"),
        }
    };
    ok(document(vec![(
        "cursor",
        Bson::Document(document(vec![
            ("firstBatch", Bson::Array(first)),
            ("id", Bson::Int64(id)),
            ("ns", text(&namespace)),
        ])),
    )]))
}

fn hello(shared: &Shared<'_>, session: &Session, body: &Document, legacy: bool) -> Document {
    let sha1 = shared.config.sha1_verifier.is_some();
    let mut reply = Document::new();
    reply.insert("helloOk", Bson::Boolean(true));
    reply.insert(
        if legacy {
            "ismaster"
        } else {
            "isWritablePrimary"
        },
        Bson::Boolean(true),
    );
    reply.insert(
        "maxBsonObjectSize",
        Bson::Int32(eggdb_documents::MAX_DOCUMENT_BYTES as i32),
    );
    reply.insert(
        "maxMessageSizeBytes",
        Bson::Int32(crate::MAX_MESSAGE_BYTES as i32),
    );
    reply.insert("maxWriteBatchSize", Bson::Int32(MAX_WRITE_BATCH as i32));
    reply.insert("localTime", Bson::DateTime(now_ms()));
    reply.insert("logicalSessionTimeoutMinutes", Bson::Int32(30));
    reply.insert("connectionId", Bson::Int32(session.id));
    reply.insert("minWireVersion", Bson::Int32(0));
    reply.insert("maxWireVersion", Bson::Int32(MAX_WIRE_VERSION));
    reply.insert("readOnly", Bson::Boolean(false));
    if let Some(set_name) = &shared.config.replica_set {
        reply.insert("setName", text(set_name));
        reply.insert("setVersion", Bson::Int32(1));
        reply.insert("secondary", Bson::Boolean(false));
        reply.insert("hosts", Bson::Array(vec![text(&session.local)]));
        reply.insert("primary", text(&session.local));
        reply.insert("me", text(&session.local));
    }
    if let Some(Bson::Array(offered)) = body.get("compression") {
        let agreed: Vec<Bson> = offered
            .iter()
            .filter_map(Bson::as_str)
            .filter(|name| crate::compression::NEGOTIATED.contains(name))
            .map(text)
            .collect();
        reply.insert("compression", Bson::Array(agreed));
    }
    if body.get_str("saslSupportedMechs").is_some() {
        reply.insert(
            "saslSupportedMechs",
            Bson::Array(if sha1 {
                vec![text(SCRAM_SHA_1), text(eggdb_auth::scram::SCRAM_SHA_256)]
            } else {
                vec![text(eggdb_auth::scram::SCRAM_SHA_256)]
            }),
        );
    }
    ok(reply)
}

fn sasl_user(client_first: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(client_first).ok()?;
    let bare = text.splitn(3, ',').nth(2)?;
    let name = bare.split(',').next()?.strip_prefix("n=")?;
    Some(name.replace("=2C", ",").replace("=3D", "="))
}

fn binary_payload(body: &Document) -> Option<Vec<u8>> {
    match body.get("payload") {
        Some(Bson::Binary { bytes, .. }) => Some(bytes.clone()),
        Some(Bson::String(text)) => Some(text.as_bytes().to_vec()),
        _ => None,
    }
}

fn authentication_failed() -> Document {
    command_failure(18, "AuthenticationFailed", "Authentication failed.")
}

fn payload_reply(done: bool, payload: Vec<u8>) -> Document {
    ok(document(vec![
        ("conversationId", Bson::Int32(1)),
        ("done", Bson::Boolean(done)),
        (
            "payload",
            Bson::Binary {
                subtype: 0,
                bytes: payload,
            },
        ),
    ]))
}

fn sasl_start(
    shared: &Shared<'_>,
    session: &mut Session,
    body: &Document,
    database: &str,
) -> Document {
    let mechanism = body.get_str("mechanism").unwrap_or_default();
    let wants_sha1 = mechanism == SCRAM_SHA_1;
    if mechanism != eggdb_auth::scram::SCRAM_SHA_256 && !wants_sha1 {
        return command_failure(
            334,
            "MechanismUnavailable",
            format!("Received authentication for mechanism {mechanism} which is not enabled"),
        );
    }
    let Some(payload) = binary_payload(body) else {
        return authentication_failed();
    };
    let user = sasl_user(&payload).unwrap_or_default();
    let mut nonce = [0u8; 18];
    if (shared.config.random)(&mut nonce).is_err() {
        return command_failure(1, "InternalError", "could not generate a random nonce");
    }
    let known = user == shared.config.user;
    let stored = if known {
        None
    } else {
        crate::users::stored_user(shared, database, &user)
    };
    let sha1_offered = match &stored {
        Some(stored) => stored.sha1.is_some(),
        None => shared.config.sha1_verifier.is_some(),
    };
    if wants_sha1 && !sha1_offered {
        return command_failure(
            334,
            "MechanismUnavailable",
            format!("Received authentication for mechanism {mechanism} which is not enabled"),
        );
    }
    let iterations_sha1 = shared
        .config
        .sha1_verifier
        .as_ref()
        .map_or(10_000, ScramSha1Verifier::iterations);
    let mut exchange = if wants_sha1 {
        let verifier = match (&stored, &shared.config.sha1_verifier) {
            (Some(stored), _) => stored.sha1.clone(),
            (None, Some(configured)) if known => Some(configured.clone()),
            _ => None,
        }
        .unwrap_or_else(|| {
            ScramSha1Verifier::for_unknown_user(
                &shared.config.unknown_user_secret,
                &user,
                iterations_sha1,
            )
        });
        crate::server::Exchange::Sha1(ScramSha1Exchange::new(verifier, &nonce))
    } else {
        let verifier = match &stored {
            Some(stored) => stored.sha256.clone(),
            None if known => Some(shared.config.verifier.clone()),
            None => None,
        }
        .unwrap_or_else(|| {
            ScramVerifier::for_unknown_user(
                &shared.config.unknown_user_secret,
                &user,
                shared.config.verifier.iterations(),
            )
        });
        crate::server::Exchange::Sha256(ScramExchange::new(verifier, &nonce))
    };
    session.authentication_database = database.to_owned();
    session.roles = None;
    match exchange.client_first(&payload) {
        Ok(server_first) => {
            let skip_empty = body
                .get_document("options")
                .and_then(|options| options.get_bool("skipEmptyExchange"))
                == Some(true);
            session.conversation = Some(crate::server::Conversation::AwaitingFinal {
                exchange: Box::new(exchange),
                skip_empty,
                user,
            });
            payload_reply(false, server_first.into_bytes())
        }
        Err(_) => authentication_failed(),
    }
}

fn sasl_continue(session: &mut Session, body: &Document) -> Document {
    let payload = binary_payload(body).unwrap_or_default();
    match session.conversation.take() {
        Some(crate::server::Conversation::AwaitingFinal {
            mut exchange,
            skip_empty,
            user,
        }) => match exchange.client_final(&payload) {
            Ok(server_final) => {
                if skip_empty {
                    session.authenticated_user = Some(user);
                    payload_reply(true, server_final.into_bytes())
                } else {
                    session.conversation =
                        Some(crate::server::Conversation::AwaitingEmpty { user });
                    payload_reply(false, server_final.into_bytes())
                }
            }
            Err(
                ScramFailure::WrongProof
                | ScramFailure::Malformed(_)
                | ScramFailure::Unsupported(_),
            ) => {
                session.failed_logins += 1;
                authentication_failed()
            }
        },
        Some(crate::server::Conversation::AwaitingEmpty { user }) => {
            session.authenticated_user = Some(user);
            payload_reply(true, Vec::new())
        }
        None => command_failure(17, "ProtocolError", "No SASL session state found"),
    }
}

fn may_run_unauthenticated(command: &str) -> bool {
    matches!(
        command,
        "hello"
            | "isMaster"
            | "ismaster"
            | "ping"
            | "buildInfo"
            | "buildinfo"
            | "saslStart"
            | "saslContinue"
            | "getnonce"
            | "endSessions"
            | "connectionStatus"
            | "logout"
            | "whatsmyuri"
    )
}

/// Runs one command for a session; returns the reply document.
pub(crate) fn run(
    shared: &Shared<'_>,
    session: &mut Session,
    database: &str,
    body: &Document,
) -> Document {
    let Some((command, _)) = body.first() else {
        return command_failure(59, "CommandNotFound", "no command given");
    };
    let command = command.clone();
    if session.authenticated_user.is_none() && !may_run_unauthenticated(&command) {
        return command_failure(
            13,
            "Unauthorized",
            format!("command {command} requires authentication"),
        );
    }
    if let Err(error) = eggdb_documents::check_database_name(database) {
        return failure(&error);
    }
    if !crate::users::allowed(shared, session, &command, database, body) {
        return command_failure(
            13,
            "Unauthorized",
            format!("not authorized on {database} to execute command {command}"),
        );
    }
    if let Some(reply) = crate::users::run(shared, &command, database, body) {
        return reply;
    }
    let outcome = match command.as_str() {
        "hello" => Ok(hello(shared, session, body, false)),
        "isMaster" | "ismaster" => Ok(hello(shared, session, body, true)),
        "ping" => Ok(ok(Document::new())),
        "buildInfo" | "buildinfo" => Ok(ok(document(vec![
            ("version", text(COMPATIBLE_VERSION)),
            ("gitVersion", text("eggdb")),
            (
                "versionArray",
                Bson::Array(vec![
                    Bson::Int32(6),
                    Bson::Int32(0),
                    Bson::Int32(0),
                    Bson::Int32(0),
                ]),
            ),
            ("bits", Bson::Int32(64)),
            (
                "maxBsonObjectSize",
                Bson::Int32(eggdb_documents::MAX_DOCUMENT_BYTES as i32),
            ),
            ("storageEngines", Bson::Array(vec![text("eggdb")])),
        ]))),
        "saslStart" => Ok(sasl_start(shared, session, body, database)),
        "saslContinue" => Ok(sasl_continue(session, body)),
        "logout" => {
            session.authenticated_user = None;
            session.roles = None;
            Ok(ok(Document::new()))
        }
        "connectionStatus" => {
            let users: Vec<Bson> = session
                .authenticated_user
                .iter()
                .map(|user| {
                    Bson::Document(document(vec![("user", text(user)), ("db", text("admin"))]))
                })
                .collect();
            let roles: Vec<Bson> = crate::users::session_roles(shared, session)
                .into_iter()
                .map(|(role, db)| {
                    Bson::Document(document(vec![("role", text(&role)), ("db", text(&db))]))
                })
                .collect();
            Ok(ok(document(vec![(
                "authInfo",
                Bson::Document(document(vec![
                    ("authenticatedUsers", Bson::Array(users)),
                    ("authenticatedUserRoles", Bson::Array(roles)),
                ])),
            )])))
        }
        "whatsmyuri" => Ok(ok(document(vec![("you", text(&session.peer))]))),
        "endSessions" | "killSessions" | "refreshSessions" | "killAllSessions" => {
            Ok(ok(Document::new()))
        }
        "getLog" => Ok(ok(document(vec![
            ("totalLinesWritten", Bson::Int32(0)),
            ("log", Bson::Array(Vec::new())),
        ]))),
        "hostInfo" => Ok(ok(document(vec![
            (
                "system",
                Bson::Document(document(vec![("hostname", text("eggdb"))])),
            ),
            ("os", Bson::Document(Document::new())),
            ("extra", Bson::Document(Document::new())),
        ]))),
        "getCmdLineOpts" => Ok(ok(document(vec![
            ("argv", Bson::Array(vec![text("eggdb")])),
            ("parsed", Bson::Document(Document::new())),
        ]))),
        "getParameter" => Ok(ok(document(vec![(
            "featureCompatibilityVersion",
            Bson::Document(document(vec![("version", text("6.0"))])),
        )]))),
        "serverStatus" => Ok(ok(document(vec![
            ("host", text("eggdb")),
            ("version", text(COMPATIBLE_VERSION)),
            ("process", text("eggdb")),
            (
                "uptime",
                Bson::Double(shared.started.elapsed().as_secs_f64()),
            ),
            ("localTime", Bson::DateTime(now_ms())),
        ]))),
        "listDatabases" => list_databases(shared, body),
        "listCollections" => list_collections(shared, database, body),
        "create" => collection_name(body, "create").and_then(|name| {
            shared.store.create_collection_with(database, name, body)?;
            Ok(ok(Document::new()))
        }),
        "drop" => collection_name(body, "drop").and_then(|name| {
            let indexes = shared
                .store
                .indexes(database, name)?
                .map_or(0, |indexes| indexes.len());
            shared.store.drop_collection(database, name)?;
            Ok(ok(document(vec![
                ("nIndexesWas", Bson::Int32(indexes as i32)),
                ("ns", text(&format!("{database}.{name}"))),
            ])))
        }),
        "renameCollection" => rename_collection(shared, database, body),
        "dropDatabase" => shared
            .store
            .drop_database(database)
            .map(|()| ok(document(vec![("dropped", text(database))]))),
        "insert" => insert(shared, database, body),
        "find" => find(shared, database, body),
        "getMore" => get_more(shared, database, body),
        "killCursors" => kill_cursors(shared, body),
        "update" => update(shared, database, body),
        "delete" => delete(shared, database, body),
        "findAndModify" | "findandmodify" => find_and_modify(shared, database, body, &command),
        "count" => count(shared, database, body),
        "distinct" => distinct(shared, database, body),
        "createIndexes" => create_indexes(shared, database, body),
        "listIndexes" => collection_name(body, "listIndexes").and_then(|name| {
            let Some(indexes) = shared.store.indexes(database, name)? else {
                return Err(DocumentError::namespace_not_found(format!(
                    "ns does not exist: {database}.{name}"
                )));
            };
            Ok(cursor_reply(
                shared,
                format!("{database}.{name}"),
                indexes.into(),
                usize::MAX,
                true,
            ))
        }),
        "dropIndexes" | "deleteIndexes" => drop_indexes(shared, database, body, &command),
        "dbStats" => db_stats(shared, database),
        "collStats" => collection_name(body, "collStats").and_then(|name| {
            let count = shared
                .store
                .find(
                    database,
                    name,
                    &parse_filter(&Document::new())?,
                    &SortSpec::default(),
                )?
                .len();
            Ok(ok(document(vec![
                ("ns", text(&format!("{database}.{name}"))),
                ("count", Bson::Int64(count as i64)),
            ])))
        }),
        "explain" => crate::explain::explain(shared, database, body),
        "aggregate" => crate::aggregate::aggregate(shared, database, body),
        other => Err(DocumentError {
            code: 59,
            code_name: "CommandNotFound",
            message: format!("no such command: '{other}'"),
        }),
    };
    outcome.unwrap_or_else(|error| failure(&error))
}

fn list_databases(shared: &Shared<'_>, body: &Document) -> Result<Document, DocumentError> {
    let databases = shared.store.databases()?;
    let filter = filter_of(body, "filter")?;
    let name_only = body.get_bool("nameOnly") == Some(true);
    let mut listed = Vec::new();
    let mut total = 0u64;
    for (name, bytes) in databases {
        let mut entry = document(vec![("name", text(&name))]);
        if !name_only {
            entry.insert("sizeOnDisk", Bson::Int64(bytes as i64));
            entry.insert("empty", Bson::Boolean(bytes == 0));
        }
        if eggdb_documents::matches(&filter, &entry) {
            total += bytes;
            listed.push(Bson::Document(entry));
        }
    }
    let mut reply = document(vec![("databases", Bson::Array(listed))]);
    if !name_only {
        reply.insert("totalSize", Bson::Int64(total as i64));
        reply.insert("totalSizeMb", Bson::Int64((total / (1024 * 1024)) as i64));
    }
    Ok(ok(reply))
}

fn list_collections(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
) -> Result<Document, DocumentError> {
    let filter = filter_of(body, "filter")?;
    let name_only = body.get_bool("nameOnly") == Some(true);
    let mut listed = VecDeque::new();
    for (name, info) in shared.store.collections_of(database)? {
        let options = eggdb_documents::Store::collection_options_document(&info);
        let kind = if options.get_document("timeseries").is_some() {
            "timeseries"
        } else {
            "collection"
        };
        let mut entry = document(vec![("name", text(&name)), ("type", text(kind))]);
        if !name_only {
            entry.insert("options", Bson::Document(options));
            entry.insert(
                "info",
                Bson::Document(document(vec![("readOnly", Bson::Boolean(false))])),
            );
            entry.insert(
                "idIndex",
                Bson::Document(document(vec![
                    ("v", Bson::Int32(2)),
                    (
                        "key",
                        Bson::Document(document(vec![("_id", Bson::Int32(1))])),
                    ),
                    ("name", text("_id_")),
                ])),
            );
        }
        if eggdb_documents::matches(&filter, &entry) {
            listed.push_back(entry);
        }
    }
    Ok(cursor_reply(
        shared,
        format!("{database}.$cmd.listCollections"),
        listed,
        usize::MAX,
        true,
    ))
}

fn documents_field(body: &Document, name: &str) -> Result<Vec<Document>, DocumentError> {
    let Some(Bson::Array(items)) = body.get(name) else {
        return Err(DocumentError::failed_to_parse(format!(
            "BSON field '{name}' is missing but a required field"
        )));
    };
    if items.len() > MAX_WRITE_BATCH {
        return Err(DocumentError::bad_value(format!(
            "Write batch sizes must be between 1 and {MAX_WRITE_BATCH}. Got {} operations.",
            items.len()
        )));
    }
    items
        .iter()
        .map(|item| match item {
            Bson::Document(inner) => Ok(inner.clone()),
            other => Err(DocumentError::type_mismatch(format!(
                "BSON field '{name}' holds a {} instead of an object",
                other.type_name()
            ))),
        })
        .collect()
}

fn write_errors(errors: Vec<(usize, DocumentError)>) -> Bson {
    Bson::Array(
        errors
            .into_iter()
            .map(|(index, error)| {
                Bson::Document(document(vec![
                    ("index", Bson::Int32(index as i32)),
                    ("code", Bson::Int32(error.code)),
                    ("errmsg", text(&error.message)),
                ]))
            })
            .collect(),
    )
}

fn insert(shared: &Shared<'_>, database: &str, body: &Document) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "insert")?;
    let documents = documents_field(body, "documents")?;
    let ordered = body.get_bool("ordered").unwrap_or(true);
    let outcome = shared
        .store
        .insert(database, collection, documents, ordered)?;
    let mut reply = document(vec![("n", Bson::Int32(outcome.inserted as i32))]);
    if !outcome.errors.is_empty() {
        reply.insert("writeErrors", write_errors(outcome.errors));
    }
    Ok(ok(reply))
}

fn namespace_parts<'b>(
    body: &'b Document,
    field: &str,
) -> Result<(&'b str, &'b str), DocumentError> {
    let Some(namespace) = body.get_str(field) else {
        return Err(DocumentError::type_mismatch(format!(
            "BSON field 'renameCollection.{field}' needs a string"
        )));
    };
    namespace
        .split_once('.')
        .filter(|(database, collection)| !database.is_empty() && !collection.is_empty())
        .ok_or_else(|| {
            DocumentError::invalid_namespace(format!("Invalid namespace specified '{namespace}'"))
        })
}

fn rename_collection(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
) -> Result<Document, DocumentError> {
    if database != "admin" {
        return Err(DocumentError {
            code: 13,
            code_name: "Unauthorized",
            message: "renameCollection may only be run against the admin database.".to_owned(),
        });
    }
    let from = namespace_parts(body, "renameCollection")?;
    let to = namespace_parts(body, "to")?;
    let drop_target = body.get("dropTarget").is_some_and(Bson::is_truthy);
    shared.store.rename_collection(from, to, drop_target)?;
    Ok(ok(Document::new()))
}

fn find(shared: &Shared<'_>, database: &str, body: &Document) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "find")?;
    let filter = filter_of(body, "filter")?;
    let sort = sort_of(body, "sort")?;
    let projection = projection_of(body, "projection")?;
    let skip = count_of(body, "skip")?.unwrap_or(0);
    let limit = count_of(body, "limit")?.unwrap_or(0);
    let batch_size = count_of(body, "batchSize")?;
    if skip < 0 || batch_size.is_some_and(|size| size < 0) {
        return Err(DocumentError::bad_value(
            "skip and batchSize may not be negative",
        ));
    }
    let single = body.get_bool("singleBatch") == Some(true) || limit < 0;
    let tailable = body.get_bool("tailable") == Some(true);
    if tailable && (!sort.is_empty() || single || limit != 0) {
        return Err(DocumentError::bad_value(
            "a tailable cursor takes no sort, limit or singleBatch",
        ));
    }
    if tailable && !shared.store.is_capped(database, collection)? {
        return Err(DocumentError::bad_value(&format!(
            "error processing query: ns={database}.{collection} tailable cursor requested on non capped collection"
        )));
    }
    let tail_from = if tailable {
        Some(shared.store.change_position()?)
    } else {
        None
    };
    let found = found_with(shared, database, collection, body, "filter", &filter, &sort)?;
    let mut remaining: VecDeque<Document> = found
        .into_iter()
        .skip(skip as usize)
        .take(if limit == 0 {
            usize::MAX
        } else {
            limit.unsigned_abs() as usize
        })
        .collect();
    if let Some(projection) = &projection {
        remaining = remaining
            .iter()
            .map(|document| projection.apply_matching(document, &filter))
            .collect();
    }
    for document in remaining.iter_mut() {
        eggdb_documents::without_text_score(document);
    }
    let first = batch_size.map_or(DEFAULT_FIRST_BATCH, |size| size as usize);
    if let Some(next) = tail_from {
        let tail = crate::tailable::Tail {
            next,
            database: database.to_owned(),
            collection: collection.to_owned(),
            filter,
            projection,
            await_data: body.get_bool("awaitData") == Some(true),
            returned_until: shared.store.change_position()?,
            returned_ids: remaining
                .iter()
                .filter_map(|document| document.get("_id").cloned())
                .collect(),
        };
        return Ok(tailable_reply(
            shared,
            format!("{database}.{collection}"),
            remaining,
            first,
            tail,
        ));
    }
    Ok(cursor_reply(
        shared,
        format!("{database}.{collection}"),
        remaining,
        first,
        single,
    ))
}

fn tailable_reply(
    shared: &Shared<'_>,
    namespace: String,
    mut remaining: VecDeque<Document>,
    first_batch: usize,
    tail: crate::tailable::Tail,
) -> Document {
    let (first, _) = batch(&mut remaining, first_batch);
    let opened = shared
        .cursors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .open_tailable(namespace.clone(), remaining, tail);
    let Some(id) = opened else {
        return exceeded_memory_limit("the tailable cursor");
    };
    ok(document(vec![(
        "cursor",
        Bson::Document(document(vec![
            ("firstBatch", Bson::Array(first)),
            ("id", Bson::Int64(id)),
            ("ns", text(&namespace)),
        ])),
    )]))
}

fn get_more(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
) -> Result<Document, DocumentError> {
    let Some(id) = body.get("getMore").and_then(Bson::as_i64) else {
        return Err(DocumentError::type_mismatch(
            "BSON field 'getMore' is the wrong type, expected type 'long'",
        ));
    };
    let collection = body.get_str("collection").unwrap_or_default();
    let namespace = format!("{database}.{collection}");
    let batch_size = count_of(body, "batchSize")?
        .filter(|size| *size > 0)
        .map_or(usize::MAX, |size| size as usize);
    let mut cursors = shared
        .cursors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(mut cursor) = cursors.take(id) else {
        return Err(DocumentError {
            code: 43,
            code_name: "CursorNotFound",
            message: format!("cursor id {id} not found"),
        });
    };
    if cursor.namespace == namespace
        && let Some(stream) = cursor.change_stream.take()
    {
        drop(cursors);
        let outcome = crate::change_streams::get_more(shared, id, &namespace, stream, body);
        let mut cursors = shared
            .cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return match outcome {
            Ok((reply, stream)) => {
                cursor.change_stream = Some(stream);
                cursors.put_back(id, cursor);
                Ok(reply)
            }
            Err(error) => Err(error),
        };
    }
    if cursor.namespace != namespace {
        let message = format!(
            "Requested getMore on namespace '{namespace}', but cursor belongs to a different namespace {}",
            cursor.namespace
        );
        cursors.put_back(id, cursor);
        return Err(DocumentError {
            code: 13,
            code_name: "Unauthorized",
            message,
        });
    }
    if cursor.remaining.is_empty()
        && let Some(tail) = cursor.tail.take()
    {
        drop(cursors);
        let outcome = crate::tailable::get_more(shared, tail, body);
        let mut cursors = shared
            .cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (found, tail) = outcome?;
        cursor.remaining.extend(found);
        cursor.tail = Some(tail);
        let (next, _) = batch(&mut cursor.remaining, batch_size);
        cursors.put_back(id, cursor);
        return Ok(ok(document(vec![(
            "cursor",
            Bson::Document(document(vec![
                ("nextBatch", Bson::Array(next)),
                ("id", Bson::Int64(id)),
                ("ns", text(&namespace)),
            ])),
        )])));
    }
    let (next, sent_bytes) = batch(&mut cursor.remaining, batch_size);
    cursor.release_sent(sent_bytes);
    let id = if cursor.remaining.is_empty() && cursor.tail.is_none() {
        0
    } else {
        cursors.put_back(id, cursor);
        id
    };
    Ok(ok(document(vec![(
        "cursor",
        Bson::Document(document(vec![
            ("nextBatch", Bson::Array(next)),
            ("id", Bson::Int64(id)),
            ("ns", text(&namespace)),
        ])),
    )])))
}

fn kill_cursors(shared: &Shared<'_>, body: &Document) -> Result<Document, DocumentError> {
    let ids = body.get_array("cursors").cloned().unwrap_or_default();
    let mut cursors = shared
        .cursors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut killed = Vec::new();
    let mut not_found = Vec::new();
    for id in ids {
        match id.as_i64() {
            Some(number) if cursors.kill(number) => killed.push(Bson::Int64(number)),
            Some(number) => not_found.push(Bson::Int64(number)),
            None => {}
        }
    }
    Ok(ok(document(vec![
        ("cursorsKilled", Bson::Array(killed)),
        ("cursorsNotFound", Bson::Array(not_found)),
        ("cursorsAlive", Bson::Array(Vec::new())),
        ("cursorsUnknown", Bson::Array(Vec::new())),
    ])))
}

fn update_statement(
    shared: &Shared<'_>,
    database: &str,
    collection: &str,
    statement: &Document,
) -> Result<eggdb_documents::UpdateOutcome, DocumentError> {
    let filter = filter_of(statement, "q")?;
    let update = match statement.get("u") {
        Some(update @ (Bson::Document(_) | Bson::Array(_))) => {
            parse_update_statement(update, statement.get("arrayFilters"))?
        }
        _ => {
            return Err(DocumentError::failed_to_parse(
                "BSON field 'update.updates.u' is missing but a required field",
            ));
        }
    };
    let options = UpdateOptions {
        multi: statement.get_bool("multi") == Some(true),
        upsert: statement.get_bool("upsert") == Some(true),
    };
    let filter = collated_write_filter(
        shared,
        database,
        collection,
        statement,
        "q",
        None,
        !options.multi,
    )?
    .unwrap_or(filter);
    shared
        .store
        .update(database, collection, &filter, &update, options)
}

fn update(shared: &Shared<'_>, database: &str, body: &Document) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "update")?;
    let statements = documents_field(body, "updates")?;
    let ordered = body.get_bool("ordered").unwrap_or(true);
    let mut matched = 0u64;
    let mut modified = 0u64;
    let mut upserted = Vec::new();
    let mut errors = Vec::new();
    for (index, statement) in statements.iter().enumerate() {
        let outcome = update_statement(shared, database, collection, statement);
        match outcome {
            Ok(outcome) => {
                matched += outcome.matched;
                modified += outcome.modified;
                if let Some(id) = outcome.upserted {
                    upserted.push(Bson::Document(document(vec![
                        ("index", Bson::Int32(index as i32)),
                        ("_id", id),
                    ])));
                }
            }
            Err(error) if error.code == 1 => return Err(error),
            Err(error) => {
                errors.push((index, error));
                if ordered {
                    break;
                }
            }
        }
    }
    let mut reply = document(vec![
        ("n", Bson::Int32((matched + upserted.len() as u64) as i32)),
        ("nModified", Bson::Int32(modified as i32)),
    ]);
    if !upserted.is_empty() {
        reply.insert("upserted", Bson::Array(upserted));
    }
    if !errors.is_empty() {
        reply.insert("writeErrors", write_errors(errors));
    }
    Ok(ok(reply))
}

fn delete(shared: &Shared<'_>, database: &str, body: &Document) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "delete")?;
    let statements = documents_field(body, "deletes")?;
    let ordered = body.get_bool("ordered").unwrap_or(true);
    let mut deleted = 0u64;
    let mut errors = Vec::new();
    for (index, statement) in statements.iter().enumerate() {
        let outcome = filter_of(statement, "q").and_then(|filter| {
            let only_one = match statement.get_i64("limit") {
                Some(0) => false,
                Some(1) => true,
                _ => {
                    return Err(DocumentError::failed_to_parse(
                        "The limit field in delete objects must be 0 or 1.",
                    ));
                }
            };
            match collation_of(statement)? {
                Some(_) => match collated_write_filter(
                    shared, database, collection, statement, "q", None, only_one,
                )? {
                    Some(filter) => shared.store.delete(database, collection, &filter, only_one),
                    None => Ok(0),
                },
                None => shared.store.delete(database, collection, &filter, only_one),
            }
        });
        match outcome {
            Ok(count) => deleted += count,
            Err(error) if error.code == 1 => return Err(error),
            Err(error) => {
                errors.push((index, error));
                if ordered {
                    break;
                }
            }
        }
    }
    let mut reply = document(vec![("n", Bson::Int32(deleted as i32))]);
    if !errors.is_empty() {
        reply.insert("writeErrors", write_errors(errors));
    }
    Ok(ok(reply))
}

fn find_and_modify(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
    command: &str,
) -> Result<Document, DocumentError> {
    let collection = collection_name(body, command)?;
    let filter = filter_of(body, "query")?;
    let sort = sort_of(body, "sort")?;
    let projection = projection_of(body, "fields")?;
    let remove = body.get_bool("remove") == Some(true);
    let modification = match (remove, body.get("update")) {
        (true, None) => Modification::Remove,
        (false, Some(update @ (Bson::Document(_) | Bson::Array(_)))) => Modification::Update {
            update: parse_update_statement(update, body.get("arrayFilters"))?,
            upsert: body.get_bool("upsert") == Some(true),
            new: body.get_bool("new") == Some(true),
        },
        (true, Some(_)) => {
            return Err(DocumentError::failed_to_parse(
                "Cannot specify both an update and remove=true",
            ));
        }
        (false, _) => {
            return Err(DocumentError::failed_to_parse(
                "Either an update or remove=true must be specified",
            ));
        }
    };
    let filter = collated_write_filter(
        shared,
        database,
        collection,
        body,
        "query",
        Some(&sort),
        true,
    )?
    .unwrap_or(filter);
    let (found, outcome) =
        shared
            .store
            .find_and_modify(database, collection, &filter, &sort, &modification)?;
    let mut last = document(vec![(
        "n",
        Bson::Int32(i32::from(found.is_some() || outcome.upserted.is_some())),
    )]);
    if !remove {
        last.insert("updatedExisting", Bson::Boolean(outcome.matched > 0));
    }
    if let Some(id) = outcome.upserted {
        last.insert("upserted", id);
    }
    let value = match found {
        Some(found) => Bson::Document(projection.map_or(found.clone(), |projection| {
            projection.apply_matching(&found, &filter)
        })),
        None => Bson::Null,
    };
    Ok(ok(document(vec![
        ("lastErrorObject", Bson::Document(last)),
        ("value", value),
    ])))
}

fn count(shared: &Shared<'_>, database: &str, body: &Document) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "count")?;
    let filter = filter_of(body, "query")?;
    let skip = count_of(body, "skip")?.unwrap_or(0).max(0) as usize;
    let limit = count_of(body, "limit")?.unwrap_or(0).unsigned_abs() as usize;
    let found = found_with(
        shared,
        database,
        collection,
        body,
        "query",
        &filter,
        &SortSpec::default(),
    )?
    .len();
    let mut n = found.saturating_sub(skip);
    if limit > 0 {
        n = n.min(limit);
    }
    Ok(ok(document(vec![("n", Bson::Int32(n as i32))])))
}

fn distinct(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "distinct")?;
    let Some(key) = body.get_str("key") else {
        return Err(DocumentError::failed_to_parse(
            "BSON field 'distinct.key' is missing but a required field",
        ));
    };
    let filter = filter_of(body, "query")?;
    let collation = collation_of(body)?;
    let mut values: Vec<Bson> = Vec::new();
    let compared = |left: &Bson, right: &Bson| match &collation {
        Some(collation) => compare(&collation.collated(left), &collation.collated(right)),
        None => compare(left, right),
    };
    for found in found_with(
        shared,
        database,
        collection,
        body,
        "query",
        &filter,
        &SortSpec::default(),
    )? {
        let mut add = |value: &Bson| {
            if !values
                .iter()
                .any(|held| compared(held, value) == Ordering::Equal)
            {
                values.push(value.clone());
            }
        };
        if let Some(value) = crate::aggregate::field_value(&found, key) {
            match &value {
                Bson::Array(items) => items.iter().for_each(&mut add),
                other => add(other),
            }
        }
    }
    values.sort_by(|left, right| compared(left, right));
    Ok(ok(document(vec![("values", Bson::Array(values))])))
}

fn create_indexes(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
) -> Result<Document, DocumentError> {
    let collection = collection_name(body, "createIndexes")?;
    let definitions = documents_field(body, "indexes")?;
    let existed = shared.store.indexes(database, collection)?.is_some();
    let (before, after) = shared
        .store
        .create_indexes(database, collection, &definitions)?;
    Ok(ok(document(vec![
        ("numIndexesBefore", Bson::Int32(before as i32)),
        ("numIndexesAfter", Bson::Int32(after as i32)),
        ("createdCollectionAutomatically", Bson::Boolean(!existed)),
    ])))
}

fn drop_indexes(
    shared: &Shared<'_>,
    database: &str,
    body: &Document,
    command: &str,
) -> Result<Document, DocumentError> {
    let collection = collection_name(body, command)?;
    let name = match body.get("index") {
        Some(Bson::String(name)) => name.clone(),
        Some(Bson::Document(key)) => {
            let indexes = shared
                .store
                .indexes(database, collection)?
                .unwrap_or_default();
            indexes
                .iter()
                .find(|index| index.get_document("key") == Some(key))
                .and_then(|index| index.get_str("name"))
                .map(str::to_owned)
                .ok_or_else(|| DocumentError {
                    code: 27,
                    code_name: "IndexNotFound",
                    message: "can't find index with key".to_owned(),
                })?
        }
        _ => {
            return Err(DocumentError::failed_to_parse(
                "BSON field 'index' is missing but a required field",
            ));
        }
    };
    let before = shared.store.drop_indexes(database, collection, &name)?;
    Ok(ok(document(vec![(
        "nIndexesWas",
        Bson::Int32(before as i32),
    )])))
}

fn db_stats(shared: &Shared<'_>, database: &str) -> Result<Document, DocumentError> {
    let collections = shared.store.collections_of(database)?;
    let mut objects = 0i64;
    for (name, _) in &collections {
        objects += shared
            .store
            .find(
                database,
                name,
                &parse_filter(&Document::new())?,
                &SortSpec::default(),
            )?
            .len() as i64;
    }
    let bytes = shared
        .store
        .databases()?
        .into_iter()
        .find(|(name, _)| name == database)
        .map_or(0, |(_, bytes)| bytes);
    Ok(ok(document(vec![
        ("db", text(database)),
        ("collections", Bson::Int32(collections.len() as i32)),
        ("objects", Bson::Int64(objects)),
        ("dataSize", Bson::Int64(bytes as i64)),
        ("storageSize", Bson::Int64(bytes as i64)),
    ])))
}
