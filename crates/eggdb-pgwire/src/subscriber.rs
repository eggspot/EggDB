//! The workers behind `CREATE SUBSCRIPTION` (#360): for each enabled subscription of each database
//! a thread copies the tables that are new to it, then follows its slot on the publisher and
//! applies every transaction as one transaction here. How far it has come is written with the
//! changes, under the subscription's replication origin, so a crash neither loses nor repeats one.

use crate::client::{ClientError, PgClient};
use crate::replication::{
    Change, ChangeApplier, LogicalMessage, Lsn, Relation, StreamMessage, format_lsn,
    parse_logical_message, parse_lsn, parse_stream_message, quote_identifier, quote_literal,
    server_major_version, standby_status_update,
};
use eggdb_platform::time::{Instant, SystemTime, UNIX_EPOCH};
use eggdb_sql::{
    CopyChannel, CopyStart, DatabaseDirectory, KeyValueStore, Session, SqlError, SqlResult,
    SqlState, SubscribedTable, Subscription, TableState, Value, WorkerActivity,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

const CHECK_EVERY: Duration = Duration::from_secs(1);
const STOP_CHECK: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(500);
const REPORT_EVERY: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(5);
const TWO_PHASE_MAJOR_VERSION: u32 = 15;
const ORIGIN_MAJOR_VERSION: u32 = 16;

/// The publisher of a subscription, as a worker asks for a connection to it.
#[derive(Clone, Copy)]
pub struct Publisher<'a> {
    /// A `postgresql://` URL without a password.
    pub source: &'a str,
    /// The password the subscription holds, if any.
    pub password: Option<&'a str>,
    /// Whether the connection sends replication commands.
    pub replication: bool,
}

impl std::fmt::Debug for Publisher<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Publisher")
            .field("source", &self.source)
            .field("replication", &self.replication)
            .finish_non_exhaustive()
    }
}

/// Connects a worker to a publisher, or tells why it may not.
pub type Connect<'c> = dyn Fn(&Publisher<'_>) -> Result<PgClient, String> + Sync + 'c;

/// Applies the enabled subscriptions of the databases of `directory` until `stop`. A worker that
/// fails logs why and starts again after a few seconds.
pub fn apply_subscriptions<D: DatabaseDirectory + Sync>(
    directory: &D,
    connect: &Connect<'_>,
    stop: &(dyn Fn() -> bool + Sync),
    log: &(dyn Fn(&str) + Sync),
) {
    let running: Mutex<HashSet<(String, u32)>> = Mutex::default();
    let resting: Mutex<HashMap<(String, u32), Instant>> = Mutex::default();
    std::thread::scope(|scope| {
        while !stop() {
            for database in directory.names() {
                for subscription in subscriptions_of(directory, &database) {
                    let place = (database.clone(), subscription.oid);
                    let rests = resting
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(&place)
                        .is_some_and(|since| since.elapsed() < RETRY_AFTER);
                    if rests
                        || !running
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(place.clone())
                    {
                        continue;
                    }
                    let (running, resting) = (&running, &resting);
                    let started = std::thread::Builder::new()
                        .name("eggdb-subscription".to_owned())
                        .spawn_scoped(scope, move || {
                            let name = subscription.name.clone();
                            let outcome = follow(directory, &place.0, subscription, connect, stop);
                            if let Err(message) = outcome {
                                log(&format!("subscription \"{name}\": {message}"));
                                resting
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .insert(place.clone(), Instant::now());
                            }
                            running
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&place);
                        });
                    if let Err(error) = started {
                        log(&format!("a subscription's worker did not start: {error}"));
                    }
                }
            }
            let waited = Instant::now();
            while !stop() && waited.elapsed() < CHECK_EVERY {
                std::thread::sleep(STOP_CHECK);
            }
        }
    });
}

fn subscriptions_of<D: DatabaseDirectory>(directory: &D, database: &str) -> Vec<Subscription> {
    let Some(store) = directory.attach(database) else {
        return Vec::new();
    };
    let mut session = Session::new(&store);
    let found = session.enabled_subscriptions().unwrap_or_default();
    let _ = session.close();
    found
}

fn follow<D: DatabaseDirectory>(
    directory: &D,
    database: &str,
    subscription: Subscription,
    connect: &Connect<'_>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<(), String> {
    let Some(store) = directory.attach(database) else {
        return Ok(());
    };
    let session = Session::new(&store);
    let Some(activity) = session.begin_subscription_worker(&subscription) else {
        return Ok(());
    };
    let mut worker = Worker {
        session,
        subscription,
        activity,
        connect,
        stop,
        applier: ChangeApplier::new(),
        applied_relations: HashMap::new(),
        applied: 0,
        final_lsn: 0,
        prepared_as: String::new(),
        is_open: false,
        is_skipping: false,
    };
    let outcome = worker.run();
    if let Err(failure) = &outcome {
        let _ = worker.session.execute("ROLLBACK", &mut |_| {});
        let copying = failure.while_copying;
        worker.activity.count(|counts| {
            if copying {
                counts.copy_errors += 1;
            } else {
                counts.apply_errors += 1;
            }
        });
        if worker.subscription.disables_on_error && failure.is_from_changes {
            let name = worker.subscription.name.clone();
            worker
                .session
                .disable_subscription(&name)
                .map_err(|error| error.message().to_owned())?;
        }
    }
    let _ = worker.session.close();
    outcome.map_err(|failure| failure.message)
}

/// Why a worker stopped.
#[derive(Debug)]
struct Failure {
    message: String,
    while_copying: bool,
    /// Whether a change could not be applied, rather than the publisher reached.
    is_from_changes: bool,
}

impl Failure {
    fn from_changes(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            while_copying: false,
            is_from_changes: true,
        }
    }

    fn of_publisher(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            while_copying: false,
            is_from_changes: false,
        }
    }
}

impl From<SqlError> for Failure {
    fn from(error: SqlError) -> Self {
        Self::from_changes(error.message())
    }
}

impl From<ClientError> for Failure {
    fn from(error: ClientError) -> Self {
        Self::of_publisher(format!("the publisher: {error}"))
    }
}

fn unix_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_micros()).unwrap_or(i64::MAX)
        })
}

fn rows_of(client: &mut PgClient, sql: &str) -> Result<Vec<Vec<Option<String>>>, ClientError> {
    Ok(client
        .simple_query(sql)?
        .into_iter()
        .flat_map(|result| result.rows)
        .collect())
}

fn literals(texts: &[String]) -> String {
    texts
        .iter()
        .map(|text| quote_literal(text))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Rows of the publisher on their way into a table here.
struct CopiedRows<'c> {
    client: &'c mut PgClient,
    source: String,
    stop: &'c (dyn Fn() -> bool + Sync),
}

fn copies_in_only() -> SqlError {
    SqlError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "a subscription copies into this database only",
    )
}

fn lost(error: &ClientError) -> SqlError {
    SqlError::new(
        SqlState::CONNECTION_FAILURE,
        format!("reading from the publisher failed: {error}"),
    )
}

impl CopyChannel for CopiedRows<'_> {
    fn start_copy_in(&mut self, _start: &CopyStart) -> SqlResult<()> {
        self.client
            .start_copy_out(&self.source)
            .map_err(|error| lost(&error))
    }

    fn read_copy_data(&mut self, data: &mut Vec<u8>) -> SqlResult<bool> {
        if (self.stop)() {
            return Err(SqlError::new(SqlState::QUERY_CANCELED, "the server stops"));
        }
        match self.client.read_copy_out().map_err(|error| lost(&error))? {
            Some(piece) => {
                data.extend_from_slice(&piece);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn start_copy_out(&mut self, _start: &CopyStart) -> SqlResult<()> {
        Err(copies_in_only())
    }

    fn write_copy_data(&mut self, _data: &[u8]) -> SqlResult<()> {
        Err(copies_in_only())
    }

    fn finish_copy_out(&mut self) -> SqlResult<()> {
        Ok(())
    }
}

struct Worker<'w> {
    session: Session<'w>,
    subscription: Subscription,
    activity: WorkerActivity,
    connect: &'w Connect<'w>,
    stop: &'w (dyn Fn() -> bool + Sync),
    applier: ChangeApplier,
    /// Whether the changes of each relation the publisher described apply here.
    applied_relations: HashMap<u32, bool>,
    applied: Lsn,
    final_lsn: Lsn,
    /// What the publisher's prepared transaction in hand is called here.
    prepared_as: String,
    is_open: bool,
    is_skipping: bool,
}

impl Worker<'_> {
    fn run(&mut self) -> Result<(), Failure> {
        for statement in [
            "SET session_replication_role = replica",
            "SET search_path = ''",
            "SET application_name = 'logical replication worker'",
        ] {
            self.execute(statement)?;
        }
        for at in 0..self.subscription.tables.len() {
            if self.subscription.tables[at].state == TableState::Initialize {
                self.copy_table(at).map_err(|failure| Failure {
                    while_copying: true,
                    ..failure
                })?;
            }
        }
        self.stream()
    }

    fn execute(&mut self, sql: &str) -> Result<String, Failure> {
        let mut tag = String::new();
        self.session.execute(sql, &mut |result| tag = result.tag)?;
        Ok(tag)
    }

    fn value(&mut self, sql: &str) -> Result<Option<String>, Failure> {
        let mut found = None;
        self.session.execute(sql, &mut |result| {
            found = result
                .rows
                .first()
                .and_then(|row| row.first())
                .and_then(Value::to_text);
        })?;
        Ok(found)
    }

    fn connected(&self, replication: bool) -> Result<PgClient, Failure> {
        (self.connect)(&Publisher {
            source: &self.subscription.source,
            password: self.subscription.password.as_deref(),
            replication,
        })
        .map_err(Failure::of_publisher)
    }

    /// Copies the rows a table has on the publisher at the point a temporary slot marks, so the
    /// stream goes on exactly where the copy ends.
    fn copy_table(&mut self, at: usize) -> Result<(), Failure> {
        let table = self.subscription.tables[at].clone();
        let slot = format!(
            "pg_{}_sync_{at}_{}",
            self.subscription.oid,
            unix_micros().unsigned_abs() % 1_000_000_000_000
        );
        let mut marker = self.connected(true)?;
        let marked = rows_of(
            &mut marker,
            &format!(
                "CREATE_REPLICATION_SLOT {} TEMPORARY LOGICAL pgoutput EXPORT_SNAPSHOT",
                quote_identifier(&slot)
            ),
        )?;
        let mark = marked.into_iter().next().unwrap_or_default();
        let position = mark
            .get(1)
            .and_then(Option::as_deref)
            .and_then(parse_lsn)
            .ok_or_else(|| {
                Failure::of_publisher("the publisher gave no position for a table's copy")
            })?;
        let snapshot = mark.get(2).cloned().flatten();
        let mut reader = self.connected(false)?;
        reader.simple_query("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
        if let Some(snapshot) = snapshot {
            reader.simple_query(&format!(
                "SET TRANSACTION SNAPSHOT {}",
                quote_literal(&snapshot)
            ))?;
        }
        let copied = self.copied_columns(&mut reader, &table)?;
        let listed = copied
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", ");
        let filter = self.row_filter(&mut reader, &table)?;
        let name = format!(
            "{}.{}",
            quote_identifier(&table.schema),
            quote_identifier(&table.name)
        );
        let mut rows = CopiedRows {
            client: &mut reader,
            source: format!("COPY (SELECT {listed} FROM {name}{filter}) TO STDOUT"),
            stop: self.stop,
        };
        self.session.execute("BEGIN", &mut |_| {})?;
        self.session.execute_with_copy(
            &format!("COPY {name} ({listed}) FROM STDIN"),
            &mut |_| true,
            &mut rows,
        )?;
        let copied = SubscribedTable {
            state: TableState::Copied,
            position,
            ..table
        };
        let subscription = self.subscription.name.clone();
        self.session
            .set_subscribed_table_state(&subscription, &copied)?;
        self.session.execute("COMMIT", &mut |_| {})?;
        self.subscription.tables[at] = copied;
        let _ = marker.simple_query(&format!(
            "DROP_REPLICATION_SLOT {}",
            quote_identifier(&slot)
        ));
        marker.terminate();
        reader.terminate();
        Ok(())
    }

    /// The columns the publisher sends of `table`, each of which must be here.
    fn copied_columns(
        &mut self,
        reader: &mut PgClient,
        table: &SubscribedTable,
    ) -> Result<Vec<String>, Failure> {
        let sent = rows_of(
            reader,
            &format!(
                "SELECT DISTINCT c.name::text FROM pg_catalog.pg_publication_tables t, LATERAL unnest(t.attnames) AS c(name) WHERE t.pubname IN ({}) AND t.schemaname = {} AND t.tablename = {}",
                literals(&self.subscription.publications),
                quote_literal(&table.schema),
                quote_literal(&table.name)
            ),
        )?;
        let sent: Vec<String> = sent
            .into_iter()
            .filter_map(|row| row.into_iter().next().flatten())
            .collect();
        let own = self.own_columns(&table.schema, &table.name)?;
        check_columns(&table.schema, &table.name, &own, &sent)?;
        Ok(own
            .into_iter()
            .filter(|column| sent.contains(column))
            .collect())
    }

    fn own_columns(&mut self, schema: &str, name: &str) -> Result<Vec<String>, Failure> {
        self.session.columns_of_table(schema, name)?.ok_or_else(|| {
            Failure::from_changes(format!(
                "logical replication target relation \"{schema}.{name}\" does not exist"
            ))
        })
    }

    /// The `WHERE` clause for the rows of `table` any followed publication sends.
    fn row_filter(
        &self,
        reader: &mut PgClient,
        table: &SubscribedTable,
    ) -> Result<String, Failure> {
        let filters = rows_of(
            reader,
            &format!(
                "SELECT t.rowfilter FROM pg_catalog.pg_publication_tables t WHERE t.pubname IN ({}) AND t.schemaname = {} AND t.tablename = {}",
                literals(&self.subscription.publications),
                quote_literal(&table.schema),
                quote_literal(&table.name)
            ),
        )?;
        let filters: Option<Vec<String>> = filters
            .into_iter()
            .map(|row| row.into_iter().next().flatten())
            .collect();
        Ok(match filters {
            Some(filters) if !filters.is_empty() => {
                let any: Vec<String> = filters.iter().map(|filter| format!("({filter})")).collect();
                format!(" WHERE {}", any.join(" OR "))
            }
            _ => String::new(),
        })
    }

    fn start_command(&self, major_version: u32) -> String {
        let two_phase = self.subscription.two_phase && major_version >= TWO_PHASE_MAJOR_VERSION;
        let names: Vec<String> = self
            .subscription
            .publications
            .iter()
            .map(|publication| quote_identifier(publication))
            .collect();
        let mut options = format!(
            "proto_version '{}', publication_names {}",
            if two_phase { 3 } else { 1 },
            quote_literal(&names.join(","))
        );
        if two_phase {
            options.push_str(", two_phase 'on'");
        }
        if self.subscription.skips_foreign_changes && major_version >= ORIGIN_MAJOR_VERSION {
            options.push_str(", origin 'none'");
        }
        format!(
            "START_REPLICATION SLOT {} LOGICAL {} ({options})",
            quote_identifier(&self.subscription.slot),
            format_lsn(self.applied)
        )
    }

    fn stream(&mut self) -> Result<(), Failure> {
        let origin = quote_literal(&self.subscription.origin);
        self.applied = self
            .value(&format!(
                "SELECT pg_catalog.pg_replication_origin_progress({origin}, false)"
            ))?
            .as_deref()
            .and_then(parse_lsn)
            .unwrap_or(0);
        self.execute(&format!(
            "SELECT pg_catalog.pg_replication_origin_session_setup({origin})"
        ))?;
        self.applier.keep_identities();
        let mut stream = self.connected(true)?;
        let command = self.start_command(server_major_version(stream.server_version()));
        stream.start_copy_both(&command)?;
        stream.set_read_timeout(Some(POLL))?;
        let (mut reported, mut checked) = (Instant::now(), Instant::now());
        while !(self.stop)() {
            let mut answers = false;
            match stream.read_copy_both() {
                Ok(Some(data)) => {
                    let message = parse_stream_message(&data)
                        .map_err(|error| Failure::of_publisher(error.0))?;
                    let before = self.applied;
                    answers = self.receive(message)?;
                    answers |= self.applied != before;
                }
                Ok(None) => return Err(Failure::of_publisher("the publisher ended the stream")),
                Err(ClientError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error.into()),
            }
            if answers || reported.elapsed() >= REPORT_EVERY {
                let now = unix_micros();
                stream.send_copy_data(&standby_status_update(self.applied, now, false))?;
                self.activity.reported(self.applied, now);
                reported = Instant::now();
            }
            if !self.is_open && checked.elapsed() >= CHECK_EVERY {
                if self.has_changed()? {
                    break;
                }
                checked = Instant::now();
            }
        }
        stream.terminate();
        Ok(())
    }

    /// Whether the subscription was changed, disabled or dropped, or has a table to copy, so that
    /// its worker starts again.
    fn has_changed(&mut self) -> Result<bool, Failure> {
        let oid = self.subscription.oid;
        let now = self.session.enabled_subscriptions()?;
        let Some(now) = now.into_iter().find(|subscription| subscription.oid == oid) else {
            return Ok(true);
        };
        let names = |subscription: &Subscription| -> Vec<(String, String)> {
            subscription
                .tables
                .iter()
                .map(|table| (table.schema.clone(), table.name.clone()))
                .collect()
        };
        let known = Subscription {
            tables: now.tables.clone(),
            ..self.subscription.clone()
        };
        Ok(known != now || names(&self.subscription) != names(&now))
    }

    /// Handles one message of the stream; `true` when the publisher waits for an answer.
    fn receive(&mut self, message: StreamMessage) -> Result<bool, Failure> {
        match message {
            StreamMessage::XLogData {
                wal_end,
                sent_unix_micros,
                data,
                ..
            } => {
                self.activity
                    .received(wal_end, sent_unix_micros, unix_micros());
                let message =
                    parse_logical_message(&data).map_err(|error| Failure::of_publisher(error.0))?;
                self.apply(message)?;
                Ok(false)
            }
            StreamMessage::Keepalive {
                wal_end,
                sent_unix_micros,
                reply_requested,
            } => {
                self.activity
                    .received(wal_end, sent_unix_micros, unix_micros());
                if !self.is_open && self.final_lsn <= self.applied {
                    self.applied = self.applied.max(wal_end);
                }
                Ok(reply_requested)
            }
        }
    }

    fn applies(&self, relation: u32) -> bool {
        self.applied_relations
            .get(&relation)
            .copied()
            .unwrap_or(false)
    }

    /// Learns how the publisher describes a table, which must be here with every column it sends.
    fn describe(&mut self, relation: &Relation) -> Result<(), Failure> {
        let own = self.own_columns(&relation.namespace, &relation.name)?;
        let sent: Vec<String> = relation
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect();
        check_columns(&relation.namespace, &relation.name, &own, &sent)?;
        let followed = self
            .subscription
            .tables
            .iter()
            .find(|table| table.schema == relation.namespace && table.name == relation.name);
        self.applied_relations
            .insert(relation.id, followed.is_some());
        if let Some(table) = followed.filter(|table| table.state == TableState::Copied) {
            self.applier.copied(relation.id, None, table.position);
        }
        Ok(())
    }

    fn apply(&mut self, message: LogicalMessage) -> Result<(), Failure> {
        let message = match message {
            LogicalMessage::Insert { relation, .. }
            | LogicalMessage::Update { relation, .. }
            | LogicalMessage::Delete { relation, .. }
                if !self.applies(relation) =>
            {
                return Ok(());
            }
            LogicalMessage::Truncate { cascade, relations } => {
                let relations: Vec<u32> = relations
                    .into_iter()
                    .filter(|relation| self.applies(*relation))
                    .collect();
                if relations.is_empty() {
                    return Ok(());
                }
                LogicalMessage::Truncate { cascade, relations }
            }
            other => other,
        };
        match &message {
            LogicalMessage::Begin { final_lsn, .. } => {
                self.final_lsn = *final_lsn;
                self.is_skipping =
                    self.subscription.skipped != 0 && self.subscription.skipped == *final_lsn;
            }
            LogicalMessage::BeginPrepare {
                prepare_lsn, xid, ..
            } => {
                self.final_lsn = *prepare_lsn;
                self.is_skipping =
                    self.subscription.skipped != 0 && self.subscription.skipped == *prepare_lsn;
                self.prepared_as = self.name_of_prepared(*xid);
            }
            LogicalMessage::CommitPrepared { xid, .. }
            | LogicalMessage::RollbackPrepared { xid, .. } => {
                self.prepared_as = self.name_of_prepared(*xid);
            }
            LogicalMessage::Relation(relation) => self.describe(relation)?,
            _ => {}
        }
        let change = self
            .applier
            .apply(message)
            .map_err(|error| Failure::from_changes(error.0))?;
        match change {
            Change::Statement(statement) if !self.is_skipping => self.run_statement(&statement),
            Change::Commit {
                end_lsn,
                commit_unix_micros,
            } => self.commit(end_lsn, commit_unix_micros),
            Change::Prepare { end_lsn, .. } => self.prepare(end_lsn),
            Change::CommitPrepared { end_lsn, .. } => {
                self.finish_prepared("COMMIT PREPARED", end_lsn)
            }
            Change::RollbackPrepared { end_lsn, .. } => {
                self.finish_prepared("ROLLBACK PREPARED", end_lsn)
            }
            _ => Ok(()),
        }
    }

    fn name_of_prepared(&self, xid: u32) -> String {
        quote_literal(&format!("pg_gid_{}_{xid}", self.subscription.oid))
    }

    fn open(&mut self) -> Result<(), Failure> {
        if !self.is_open {
            self.execute("BEGIN")?;
            self.is_open = true;
        }
        Ok(())
    }

    fn run_statement(&mut self, statement: &str) -> Result<(), Failure> {
        self.open()?;
        let mut tag = String::new();
        let outcome = self
            .session
            .execute(statement, &mut |result| tag = result.tag);
        if let Err(error) = outcome {
            if error.state() == SqlState::UNIQUE_VIOLATION {
                self.activity.count(|counts| counts.insert_exists += 1);
            }
            let at = format_lsn(self.final_lsn);
            return Err(Failure::from_changes(format!(
                "{} (in the publisher's transaction that ends at {at})",
                error.message()
            )));
        }
        self.activity.count(|counts| match tag.as_str() {
            "UPDATE 0" => counts.update_missing += 1,
            "DELETE 0" => counts.delete_missing += 1,
            _ => {}
        });
        Ok(())
    }

    fn note_progress(&mut self, position: Lsn, unix_micros: i64) -> Result<(), Failure> {
        let seconds = unix_micros / 1_000_000;
        let micros = unix_micros % 1_000_000;
        self.execute(&format!(
            "SELECT pg_catalog.pg_replication_origin_xact_setup('{}', 'epoch'::pg_catalog.timestamptz + '{seconds} seconds {micros} microseconds'::pg_catalog.interval)",
            format_lsn(position)
        ))
        .map(drop)
    }

    fn commit(&mut self, end_lsn: Lsn, commit_unix_micros: i64) -> Result<(), Failure> {
        let name = self.subscription.name.clone();
        if self.is_skipping {
            self.open()?;
            self.session.clear_skipped_transaction(&name)?;
            self.subscription.skipped = 0;
            self.is_skipping = false;
        }
        if self.is_open {
            for at in 0..self.subscription.tables.len() {
                let table = &mut self.subscription.tables[at];
                if table.state == TableState::Copied && table.position <= end_lsn {
                    table.state = TableState::Ready;
                    let table = table.clone();
                    self.session.set_subscribed_table_state(&name, &table)?;
                }
            }
            self.note_progress(end_lsn, commit_unix_micros)?;
            self.execute("COMMIT")?;
            self.is_open = false;
        }
        self.applied = end_lsn;
        Ok(())
    }

    fn prepare(&mut self, end_lsn: Lsn) -> Result<(), Failure> {
        if self.is_open {
            let name = self.prepared_as.clone();
            let prepared = self
                .session
                .execute(&format!("PREPARE TRANSACTION {name}"), &mut |_| {});
            self.is_open = false;
            match prepared {
                Ok(()) => {}
                Err(error) if error.state() == SqlState::DUPLICATE_OBJECT => {
                    self.execute("ROLLBACK")?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        self.advance(end_lsn)
    }

    /// Ends a prepared transaction, which is not here when nothing of it applied.
    fn finish_prepared(&mut self, command: &str, end_lsn: Lsn) -> Result<(), Failure> {
        let statement = format!("{command} {}", self.prepared_as);
        match self.session.execute(&statement, &mut |_| {}) {
            Ok(()) => {}
            Err(error) if error.state() == SqlState::UNDEFINED_OBJECT => {}
            Err(error) => return Err(error.into()),
        }
        self.advance(end_lsn)
    }

    fn advance(&mut self, end_lsn: Lsn) -> Result<(), Failure> {
        let origin = quote_literal(&self.subscription.origin);
        self.execute(&format!(
            "SELECT pg_catalog.pg_replication_origin_advance({origin}, '{}')",
            format_lsn(end_lsn)
        ))?;
        self.applied = end_lsn;
        Ok(())
    }
}

fn check_columns(schema: &str, name: &str, own: &[String], sent: &[String]) -> Result<(), Failure> {
    let absent: Vec<String> = sent
        .iter()
        .filter(|column| !own.contains(column))
        .map(|column| format!("\"{column}\""))
        .collect();
    if absent.is_empty() {
        return Ok(());
    }
    Err(Failure::from_changes(format!(
        "logical replication target relation \"{schema}.{name}\" is missing replicated column{}: {}",
        if absent.len() == 1 { "" } else { "s" },
        absent.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::check_columns;

    #[test]
    fn a_table_here_may_have_more_columns_than_the_publisher_sends_but_not_fewer() {
        let names = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert!(
            check_columns("public", "t", &names(&["a", "b", "c"]), &names(&["c", "a"])).is_ok()
        );
        let failure =
            check_columns("public", "t", &names(&["a"]), &names(&["a", "b", "c"])).unwrap_err();
        assert_eq!(
            failure.message,
            "logical replication target relation \"public.t\" is missing replicated columns: \"b\", \"c\""
        );
        assert!(failure.is_from_changes);
    }
}
