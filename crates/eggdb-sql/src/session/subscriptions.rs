//! `CREATE`, `ALTER` and `DROP SUBSCRIPTION` (#360), which talk to the publisher outside any
//! transaction here, and what the server's workers read and record of the subscriptions.

use super::Session;
use crate::ast::Name;
use crate::error::{SqlError, SqlResult, SqlState};
use crate::foreign::RemoteResult;
use crate::publications::TableChange;
use crate::remote_links::Link;
use crate::session::QueryResult;
use crate::subscriptions::{
    self, FollowedTable, StoredSubscription, SubscriptionCommand, TableState, WorkerActivity,
    WrittenOptions,
};
use std::time::Duration;

const WORKER_WAIT: Duration = Duration::from_millis(100);
const MOST_WORKER_WAITS: usize = 300;
const PASSWORD_HINT: &str = "Use ALTER SUBSCRIPTION ... DISABLE to disable the subscription, and then use ALTER SUBSCRIPTION ... SET (slot_name = NONE) to disassociate it from the slot.";

/// A table a subscription follows, as its worker reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribedTable {
    /// The schema, the same here and on the publisher.
    pub schema: String,
    /// The table.
    pub name: String,
    /// How far it has come.
    pub state: TableState,
    /// The publisher's position its copy was taken at.
    pub position: u64,
}

/// An enabled subscription, as the worker that applies its changes reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct Subscription {
    /// Its name.
    pub name: String,
    /// Its object number.
    pub oid: u32,
    /// The replication origin that holds its progress.
    pub origin: String,
    /// The publisher, a `postgresql://` URL without a password.
    pub source: String,
    /// The password of its connection string.
    pub password: Option<String>,
    /// The replication slot on the publisher.
    pub slot: String,
    /// The publications it follows.
    pub publications: Vec<String>,
    /// Whether prepared transactions come when they are prepared.
    pub two_phase: bool,
    /// Whether the first error disables it.
    pub disables_on_error: bool,
    /// Whether changes the publisher got from another server are left out.
    pub skips_foreign_changes: bool,
    /// The transaction to leave out, by the position it ends at; 0 for none.
    pub skipped: u64,
    /// Its tables.
    pub tables: Vec<SubscribedTable>,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Subscription")
            .field("name", &self.name)
            .field("slot", &self.slot)
            .field("publications", &self.publications)
            .finish_non_exhaustive()
    }
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn literals(texts: &[String]) -> String {
    texts
        .iter()
        .map(|text| literal(text))
        .collect::<Vec<_>>()
        .join(", ")
}

fn rows(results: Vec<RemoteResult>) -> Vec<Vec<Option<String>>> {
    results.into_iter().flat_map(|result| result.rows).collect()
}

fn not_in_a_block(what: &str) -> SqlError {
    SqlError::new(
        SqlState::ACTIVE_SQL_TRANSACTION,
        format!("{what} cannot run inside a transaction block"),
    )
}

fn not_supported_while_enabled(what: &str) -> SqlError {
    SqlError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("{what} for enabled subscription"),
    )
}

impl Session<'_> {
    pub(super) fn run_subscription(
        &mut self,
        command: &SubscriptionCommand,
    ) -> SqlResult<QueryResult> {
        let tag = command.tag();
        self.check_may_subscribe()?;
        match command {
            SubscriptionCommand::Create {
                name,
                connection,
                publications,
                options,
            } => self.create_subscription(name, connection, publications, options, tag),
            SubscriptionCommand::Connection { name, connection } => {
                self.publisher_of(connection)?;
                self.change_subscription(name, tag, |subscription| {
                    connection.clone_into(&mut subscription.connection);
                    Ok(())
                })
            }
            SubscriptionCommand::Publications {
                name,
                change,
                publications,
                options,
            } => self.change_publications(name, *change, publications, options, tag),
            SubscriptionCommand::Refresh { name, options } => {
                let (_, copy_data) = subscriptions::refresh_options(options, false)?;
                let subscription = self.subscription_named(name)?;
                if !subscription.enabled {
                    return Err(SqlError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "ALTER SUBSCRIPTION ... REFRESH is not allowed for disabled subscriptions",
                    ));
                }
                self.refresh_subscription(name, &subscription.publications, copy_data, tag)
            }
            SubscriptionCommand::Enable { name, enabled } => {
                self.change_subscription(name, tag, |subscription| {
                    if *enabled && subscription.slot.is_none() {
                        return Err(SqlError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            "cannot enable subscription that does not have a slot name",
                        ));
                    }
                    subscription.enabled = *enabled;
                    Ok(())
                })
            }
            SubscriptionCommand::SetOptions { name, options } => {
                self.change_subscription(name, tag, |subscription| {
                    let before = subscription.clone();
                    subscriptions::set_options(subscription, options)?;
                    if before.enabled {
                        if subscription.slot.is_none() {
                            return Err(not_supported_while_enabled("cannot set slot_name = NONE"));
                        }
                        if before.two_phase != subscription.two_phase {
                            return Err(not_supported_while_enabled(
                                "cannot set option \"two_phase\"",
                            ));
                        }
                        if before.failover != subscription.failover {
                            return Err(not_supported_while_enabled(
                                "cannot set option \"failover\"",
                            ));
                        }
                    }
                    Ok(())
                })
            }
            SubscriptionCommand::Skip { name, position } => {
                self.change_subscription(name, tag, |subscription| {
                    subscription.skipped = *position;
                    Ok(())
                })
            }
            SubscriptionCommand::Rename { name, to } => self.write(tag, |writer, _| {
                let mut subscription = subscriptions::stored(writer, &name.text)?
                    .ok_or_else(|| subscriptions::missing(name))?;
                if subscriptions::stored(writer, &to.text)?.is_some() {
                    return Err(subscriptions::exists(to));
                }
                subscriptions::remove(writer, &name.text)?;
                to.text.clone_into(&mut subscription.name);
                subscriptions::save(writer, &subscription)?;
                Ok(QueryResult::command(tag))
            }),
            SubscriptionCommand::Owner { name, role } => self.write(tag, |writer, _| {
                if crate::roles::stored_role(writer, &role.text)?.is_none() {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("role \"{}\" does not exist", role.text),
                    )
                    .at(role.position));
                }
                let mut subscription = subscriptions::stored(writer, &name.text)?
                    .ok_or_else(|| subscriptions::missing(name))?;
                role.text.clone_into(&mut subscription.owner);
                subscriptions::save(writer, &subscription)?;
                Ok(QueryResult::command(tag))
            }),
            SubscriptionCommand::Drop { name, if_exists } => {
                self.drop_subscription(name, *if_exists, tag)
            }
        }
    }

    fn check_may_subscribe(&mut self) -> SqlResult<()> {
        self.read(|_, _| {
            if crate::pg_catalog::session_is_superuser() {
                return Ok(());
            }
            Err(SqlError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "permission denied to create subscription",
            )
            .with_detail("A subscription connects to another server and writes with its owner's rights, so only a superuser may make or change one."))
        })
    }

    fn subscription_named(&mut self, name: &Name) -> SqlResult<StoredSubscription> {
        self.read(|reader, _| subscriptions::stored(reader, &name.text))?
            .ok_or_else(|| subscriptions::missing(name))
    }

    fn change_subscription(
        &mut self,
        name: &Name,
        tag: &'static str,
        change: impl FnOnce(&mut StoredSubscription) -> SqlResult<()>,
    ) -> SqlResult<QueryResult> {
        self.write(tag, |writer, _| {
            let mut subscription = subscriptions::stored(writer, &name.text)?
                .ok_or_else(|| subscriptions::missing(name))?;
            change(&mut subscription)?;
            subscriptions::save(writer, &subscription)?;
            Ok(QueryResult::command(tag))
        })
    }

    /// Where a connection string leads, as a URL without its password, and the password.
    fn publisher_of(&mut self, connection: &str) -> SqlResult<(String, Option<String>)> {
        self.read(|reader, _| crate::remote_queries::target_of(connection, reader))
    }

    fn publisher(&mut self, connection: &str) -> SqlResult<Link> {
        let (source, password) = self.publisher_of(connection)?;
        Link::connect(&source, password.as_deref()).map_err(|error| {
            let shown = error.message().to_owned();
            SqlError::new(
                SqlState::CONNECTION_FAILURE,
                format!("could not connect to the publisher: {shown}"),
            )
        })
    }

    /// The tables the publisher sends in `publications`, by their internal names here, and a
    /// warning for each publication it does not have.
    fn published_tables(
        &mut self,
        link: &mut Link,
        publications: &[String],
    ) -> SqlResult<(Vec<String>, Vec<String>)> {
        let wanted = literals(publications);
        let known = rows(crate::remote_queries::run(
            link,
            &format!(
                "SELECT p.pubname FROM pg_catalog.pg_publication p WHERE p.pubname IN ({wanted})"
            ),
        )?);
        let absent = |name: &String| {
            !known
                .iter()
                .any(|row| row.first().and_then(Option::as_ref) == Some(name))
        };
        let warnings = publications
            .iter()
            .filter(|name| absent(name))
            .map(|name| format!("WARNING:  publication \"{name}\" does not exist on the publisher"))
            .collect();
        let listed = rows(crate::remote_queries::run(
            link,
            &format!(
                "SELECT DISTINCT t.schemaname, t.tablename FROM pg_catalog.pg_publication_tables t WHERE t.pubname IN ({wanted}) ORDER BY 1, 2"
            ),
        )?);
        let tables = listed
            .into_iter()
            .filter_map(|row| match row.as_slice() {
                [Some(schema), Some(table)] => Some(crate::schemas::qualified(schema, table)),
                _ => None,
            })
            .collect();
        Ok((tables, warnings))
    }

    fn create_subscription(
        &mut self,
        name: &Name,
        connection: &str,
        publications: &[Name],
        options: &WrittenOptions,
        tag: &'static str,
    ) -> SqlResult<QueryResult> {
        let owner = self
            .settings
            .get("session_authorization")
            .unwrap_or_default();
        let mut subscription = StoredSubscription::new(&name.text, &owner, connection);
        let creation = subscriptions::creation_options(&mut subscription, options)?;
        if creation.create_slot && self.in_block() {
            return Err(not_in_a_block(
                "CREATE SUBSCRIPTION ... WITH (create_slot = true)",
            ));
        }
        if let Some(slot) = &subscription.slot {
            crate::logical_decoding::valid_slot_name(slot)?;
        }
        if self
            .read(|reader, _| subscriptions::stored(reader, &name.text))?
            .is_some()
        {
            return Err(subscriptions::exists(name));
        }
        self.publisher_of(connection)?;
        subscription.publications = publications
            .iter()
            .map(|publication| publication.text.clone())
            .collect();
        let mut notices = Vec::new();
        let mut link = None;
        if creation.connect {
            let mut publisher = self.publisher(connection)?;
            let (tables, warnings) =
                self.published_tables(&mut publisher, &subscription.publications)?;
            notices.extend(warnings);
            subscription.tables = self.followed(tables, creation.copy_data)?;
            link = Some(publisher);
        } else {
            notices.push(
                "WARNING:  subscription was created, but is not connected\nHINT:  To initiate replication, you must manually create the replication slot, enable the subscription, and refresh the subscription."
                    .to_owned(),
            );
        }
        let slot = subscription.slot.clone().filter(|_| creation.create_slot);
        if let (Some(link), Some(slot)) = (&mut link, &slot) {
            crate::remote_queries::run(
                link,
                &format!(
                    "SELECT pg_catalog.pg_create_logical_replication_slot({}, 'pgoutput', false, {})",
                    literal(slot),
                    subscription.two_phase
                ),
            )?;
            notices.push(format!(
                "NOTICE:  created replication slot \"{slot}\" on publisher"
            ));
        }
        let stored = self.write(tag, |writer, _| {
            if subscriptions::stored(writer, &name.text)?.is_some() {
                return Err(subscriptions::exists(name));
            }
            subscription.take_oid(&subscriptions::every(writer)?);
            crate::replication_origins::create_if_absent(
                writer,
                &subscriptions::origin_name(subscription.oid),
            )?;
            subscriptions::save(writer, &subscription)?;
            Ok(QueryResult::command(tag))
        });
        if stored.is_err()
            && let (Some(link), Some(slot)) = (&mut link, &slot)
        {
            let _ = crate::remote_queries::run(
                link,
                &format!(
                    "SELECT pg_catalog.pg_drop_replication_slot({})",
                    literal(slot)
                ),
            );
        }
        Ok(notices.into_iter().fold(stored?, QueryResult::with_notice))
    }

    /// The tables to follow, each of which must be here.
    fn followed(&mut self, tables: Vec<String>, copy_data: bool) -> SqlResult<Vec<FollowedTable>> {
        self.read(|reader, cache| {
            tables
                .into_iter()
                .map(|table| {
                    if cache.table(reader, &table)?.is_none() {
                        return Err(SqlError::new(
                            SqlState::UNDEFINED_TABLE,
                            format!(
                                "relation \"{}\" does not exist",
                                crate::schemas::display(&table)
                            ),
                        ));
                    }
                    Ok(FollowedTable {
                        table,
                        state: if copy_data {
                            TableState::Initialize
                        } else {
                            TableState::Ready
                        },
                        position: 0,
                    })
                })
                .collect()
        })
    }

    fn refresh_subscription(
        &mut self,
        name: &Name,
        publications: &[String],
        copy_data: bool,
        tag: &'static str,
    ) -> SqlResult<QueryResult> {
        if self.in_block() {
            return Err(not_in_a_block("ALTER SUBSCRIPTION ... REFRESH"));
        }
        let subscription = self.subscription_named(name)?;
        let mut publisher = self.publisher(&subscription.connection)?;
        let (published, warnings) = self.published_tables(&mut publisher, publications)?;
        let listed = self.followed(published, copy_data)?;
        let result = self.change_subscription(name, tag, |subscription| {
            publications.clone_into(&mut subscription.publications);
            let known = std::mem::take(&mut subscription.tables);
            subscription.tables = listed
                .into_iter()
                .map(|table| {
                    known
                        .iter()
                        .find(|known| known.table == table.table)
                        .cloned()
                        .unwrap_or(table)
                })
                .collect();
            Ok(())
        })?;
        Ok(warnings.into_iter().fold(result, QueryResult::with_notice))
    }

    fn change_publications(
        &mut self,
        name: &Name,
        change: TableChange,
        publications: &[Name],
        options: &WrittenOptions,
        tag: &'static str,
    ) -> SqlResult<QueryResult> {
        let (refresh, copy_data) = subscriptions::refresh_options(options, true)?;
        let subscription = self.subscription_named(name)?;
        let mut listed = subscription.publications.clone();
        for publication in publications {
            let is_listed = listed.contains(&publication.text);
            match change {
                TableChange::Add if is_listed => {
                    return Err(SqlError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!(
                            "publication \"{}\" is already in subscription \"{}\"",
                            publication.text, name.text
                        ),
                    )
                    .at(publication.position));
                }
                TableChange::Add => listed.push(publication.text.clone()),
                TableChange::Drop if !is_listed => {
                    return Err(SqlError::new(
                        SqlState::SYNTAX_ERROR,
                        format!(
                            "publication \"{}\" is not in subscription \"{}\"",
                            publication.text, name.text
                        ),
                    )
                    .at(publication.position));
                }
                TableChange::Drop => listed.retain(|known| *known != publication.text),
                TableChange::Set => {}
            }
        }
        if change == TableChange::Set {
            listed = publications
                .iter()
                .map(|publication| publication.text.clone())
                .collect();
        }
        if listed.is_empty() {
            return Err(SqlError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "cannot drop all the publications from a subscription",
            ));
        }
        if !refresh {
            return self.change_subscription(name, tag, |subscription| {
                subscription.publications = listed;
                Ok(())
            });
        }
        if !subscription.enabled {
            return Err(SqlError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "ALTER SUBSCRIPTION with refresh is not allowed for disabled subscriptions",
            )
            .with_hint("Use ALTER SUBSCRIPTION ... SET PUBLICATION ... WITH (refresh = false)."));
        }
        self.refresh_subscription(name, &listed, copy_data, tag)
    }

    fn drop_subscription(
        &mut self,
        name: &Name,
        if_exists: bool,
        tag: &'static str,
    ) -> SqlResult<QueryResult> {
        let Some(subscription) =
            self.read(|reader, _| subscriptions::stored(reader, &name.text))?
        else {
            if if_exists {
                return Ok(QueryResult::command(tag).with_notice(format!(
                    "NOTICE:  subscription \"{}\" does not exist, skipping",
                    name.text
                )));
            }
            return Err(subscriptions::missing(name));
        };
        let mut notices = Vec::new();
        if let Some(slot) = &subscription.slot {
            if self.in_block() {
                return Err(not_in_a_block("DROP SUBSCRIPTION"));
            }
            if subscription.enabled {
                self.change_subscription(name, tag, |subscription| {
                    subscription.enabled = false;
                    Ok(())
                })?;
            }
            self.wait_for_worker(subscription.oid)?;
            let dropped = self.publisher(&subscription.connection).and_then(|mut link| {
                let slot = literal(slot);
                crate::remote_queries::run(
                    &mut link,
                    &format!(
                        "SELECT pg_catalog.pg_drop_replication_slot(s.slot_name) FROM pg_catalog.pg_replication_slots s WHERE s.slot_name = {slot}"
                    ),
                )
            });
            if let Err(error) = dropped {
                if subscription.enabled {
                    self.change_subscription(name, tag, |subscription| {
                        subscription.enabled = true;
                        Ok(())
                    })?;
                }
                return Err(SqlError::new(
                    error.state(),
                    format!(
                        "could not connect to publisher when attempting to drop replication slot \"{slot}\": {}",
                        error.message()
                    ),
                )
                .with_hint(PASSWORD_HINT));
            }
            notices.push(format!(
                "NOTICE:  dropped replication slot \"{slot}\" on publisher"
            ));
        }
        let result = self.write(tag, |writer, _| {
            subscriptions::remove(writer, &name.text)?;
            crate::replication_origins::remove(
                writer,
                &subscriptions::origin_name(subscription.oid),
            )?;
            Ok(QueryResult::command(tag))
        })?;
        Ok(notices.into_iter().fold(result, QueryResult::with_notice))
    }

    /// Waits until the worker of a disabled subscription let go of its slot.
    fn wait_for_worker(&mut self, oid: u32) -> SqlResult<()> {
        let store = self.store.erased_store_id();
        for _ in 0..MOST_WORKER_WAITS {
            if !subscriptions::activity(store, oid).runs {
                return Ok(());
            }
            crate::cancel::check()?;
            std::thread::sleep(WORKER_WAIT);
        }
        Err(SqlError::new(
            SqlState::OBJECT_IN_USE,
            "the worker of the subscription did not stop",
        ))
    }

    /// The subscriptions a server applies: those that are enabled and have a slot.
    ///
    /// # Errors
    ///
    /// A damaged record, or a connection string that cannot be read.
    pub fn enabled_subscriptions(&mut self) -> SqlResult<Vec<Subscription>> {
        self.read(|reader, _| {
            let mut found = Vec::new();
            for stored in subscriptions::every(reader)?
                .into_iter()
                .filter(|stored| stored.enabled)
            {
                let Some(slot) = stored.slot else {
                    continue;
                };
                let (source, password) =
                    crate::remote_queries::target_of(&stored.connection, reader)?;
                found.push(Subscription {
                    origin: subscriptions::origin_name(stored.oid),
                    name: stored.name,
                    oid: stored.oid,
                    source,
                    password,
                    slot,
                    publications: stored.publications,
                    two_phase: stored.two_phase,
                    disables_on_error: stored.disables_on_error,
                    skips_foreign_changes: stored.skips_foreign_changes,
                    skipped: stored.skipped,
                    tables: stored
                        .tables
                        .into_iter()
                        .map(|followed| SubscribedTable {
                            schema: crate::schemas::schema_of(&followed.table).to_owned(),
                            name: crate::schemas::base_name(&followed.table).to_owned(),
                            state: followed.state,
                            position: followed.position,
                        })
                        .collect(),
                });
            }
            Ok(found)
        })
    }

    /// Marks this session as the worker of `subscription`; `None` while another one runs.
    pub fn begin_subscription_worker(&self, subscription: &Subscription) -> Option<WorkerActivity> {
        WorkerActivity::begin(self.store.erased_store_id(), subscription.oid)
    }

    /// Records how far a table of the subscription `name` has come, in the open transaction or
    /// one of its own.
    ///
    /// # Errors
    ///
    /// The store does not take the record.
    pub fn set_subscribed_table_state(
        &mut self,
        name: &str,
        table: &SubscribedTable,
    ) -> SqlResult<()> {
        let internal = crate::schemas::qualified(&table.schema, &table.name);
        self.change_stored_subscription(name, |subscription| {
            for followed in subscription
                .tables
                .iter_mut()
                .filter(|followed| followed.table == internal)
            {
                followed.state = table.state;
                followed.position = table.position;
            }
        })
    }

    /// Forgets the transaction `ALTER SUBSCRIPTION ... SKIP` named, once it was left out.
    ///
    /// # Errors
    ///
    /// The store does not take the record.
    pub fn clear_skipped_transaction(&mut self, name: &str) -> SqlResult<()> {
        self.change_stored_subscription(name, |subscription| subscription.skipped = 0)
    }

    /// Disables the subscription `name` after an error, as `disable_on_error` asks.
    ///
    /// # Errors
    ///
    /// The store does not take the record.
    pub fn disable_subscription(&mut self, name: &str) -> SqlResult<()> {
        self.change_stored_subscription(name, |subscription| subscription.enabled = false)
    }

    fn change_stored_subscription(
        &mut self,
        name: &str,
        change: impl FnOnce(&mut StoredSubscription),
    ) -> SqlResult<()> {
        self.write("ALTER SUBSCRIPTION", |writer, _| {
            if let Some(mut subscription) = subscriptions::stored(writer, name)? {
                change(&mut subscription);
                subscriptions::save(writer, &subscription)?;
            }
            Ok(QueryResult::command("ALTER SUBSCRIPTION"))
        })
        .map(drop)
    }

    /// The columns of the table `name` of `schema`, in order; `None` when there is no such table.
    ///
    /// # Errors
    ///
    /// The store cannot be read.
    pub fn columns_of_table(&mut self, schema: &str, name: &str) -> SqlResult<Option<Vec<String>>> {
        let internal = crate::schemas::qualified(schema, name);
        self.read(|reader, tables| {
            Ok(tables.table(reader, &internal)?.map(|table| {
                table
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect()
            }))
        })
    }
}
