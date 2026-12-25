//! Subscriptions (#360): what `CREATE SUBSCRIPTION` stores of a publisher this database follows,
//! the tables it copies and how far each has come, and what the server's workers that apply the
//! changes report about themselves.

use crate::ast::Name;
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::publications::{push_texts, read_texts};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

pub(crate) const SUBSCRIPTION_SPACE: u8 = 0x2C;
const RECORD_VERSION: u8 = 1;
const ENABLED: u8 = 1;
const BINARY: u8 = 2;
const DISABLES_ON_ERROR: u8 = 4;
const NEEDS_PASSWORD: u8 = 8;
const RUNS_AS_OWNER: u8 = 16;
const SKIPS_FOREIGN_CHANGES: u8 = 32;
const FAILOVER: u8 = 64;
const HAS_SLOT: u8 = 128;
const FIRST_OID: u32 = 0x5500_0000;
const OID_RANGE: u32 = 0x00FF_FFFF;

/// How far a subscription's table has come: `pg_subscription_rel.srsubstate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableState {
    /// Its rows are not copied yet.
    Initialize,
    /// Its rows are copied; changes committed after the copy apply.
    Copied,
    /// Every change applies.
    Ready,
}

impl TableState {
    pub(crate) fn code(self) -> char {
        match self {
            Self::Initialize => 'i',
            Self::Copied => 's',
            Self::Ready => 'r',
        }
    }

    fn of(code: &str) -> Option<Self> {
        match code {
            "i" => Some(Self::Initialize),
            "s" => Some(Self::Copied),
            "r" => Some(Self::Ready),
            _ => None,
        }
    }
}

/// A table a subscription follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FollowedTable {
    /// Its internal name.
    pub(crate) table: String,
    pub(crate) state: TableState,
    /// The publisher's position its copy was taken at.
    pub(crate) position: u64,
}

/// Whether large transactions are asked for before they commit, as `pg_subscription.substream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Streaming {
    Off,
    On,
    Parallel,
}

impl Streaming {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Off => "f",
            Self::On => "t",
            Self::Parallel => "p",
        }
    }

    pub(crate) fn option(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Parallel => "parallel",
        }
    }
}

/// A stored subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredSubscription {
    pub(crate) name: String,
    pub(crate) oid: u32,
    pub(crate) owner: String,
    pub(crate) connection: String,
    pub(crate) slot: Option<String>,
    pub(crate) publications: Vec<String>,
    pub(crate) enabled: bool,
    pub(crate) binary: bool,
    pub(crate) streaming: Streaming,
    pub(crate) two_phase: bool,
    pub(crate) disables_on_error: bool,
    pub(crate) needs_password: bool,
    pub(crate) runs_as_owner: bool,
    /// Whether changes the publisher itself got from another server are left out
    /// (`origin = none`).
    pub(crate) skips_foreign_changes: bool,
    pub(crate) failover: bool,
    pub(crate) synchronous_commit: String,
    /// The transaction `ALTER SUBSCRIPTION ... SKIP` leaves out, 0 for none.
    pub(crate) skipped: u64,
    pub(crate) tables: Vec<FollowedTable>,
}

/// The name of the replication origin that holds the progress of the subscription `oid`.
pub(crate) fn origin_name(oid: u32) -> String {
    format!("pg_{oid}")
}

/// The Boolean a parameter's text means; a parameter with no value is on.
pub(crate) fn switch(written: Option<&str>) -> Option<bool> {
    let Some(written) = written else {
        return Some(true);
    };
    match written.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Some(true),
        "false" | "off" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn key(name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(SUBSCRIPTION_SPACE);
    key.extend_from_slice(name.as_bytes());
    key
}

impl StoredSubscription {
    pub(crate) fn new(name: &str, owner: &str, connection: &str) -> Self {
        Self {
            name: name.to_owned(),
            oid: 0,
            owner: owner.to_owned(),
            connection: connection.to_owned(),
            slot: Some(name.to_owned()),
            publications: Vec::new(),
            enabled: true,
            binary: false,
            streaming: Streaming::Parallel,
            two_phase: false,
            disables_on_error: false,
            needs_password: true,
            runs_as_owner: false,
            skips_foreign_changes: false,
            failover: false,
            synchronous_commit: "off".to_owned(),
            skipped: 0,
            tables: Vec::new(),
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let flags = [
            (self.enabled, ENABLED),
            (self.binary, BINARY),
            (self.disables_on_error, DISABLES_ON_ERROR),
            (self.needs_password, NEEDS_PASSWORD),
            (self.runs_as_owner, RUNS_AS_OWNER),
            (self.skips_foreign_changes, SKIPS_FOREIGN_CHANGES),
            (self.failover, FAILOVER),
            (self.slot.is_some(), HAS_SLOT),
        ]
        .into_iter()
        .filter(|(set, _)| *set)
        .fold(0, |flags, (_, flag)| flags | flag);
        let mut out = vec![RECORD_VERSION, flags];
        out.extend_from_slice(&self.oid.to_be_bytes());
        out.extend_from_slice(&self.skipped.to_be_bytes());
        push_texts(
            &mut out,
            &[
                self.owner.clone(),
                self.connection.clone(),
                self.slot.clone().unwrap_or_default(),
                self.synchronous_commit.clone(),
                self.streaming.code().to_owned(),
                if self.two_phase { "e" } else { "d" }.to_owned(),
            ],
        );
        push_texts(&mut out, &self.publications);
        let tables: Vec<String> = self
            .tables
            .iter()
            .flat_map(|followed| {
                [
                    followed.table.clone(),
                    followed.state.code().to_string(),
                    followed.position.to_string(),
                ]
            })
            .collect();
        push_texts(&mut out, &tables);
        out
    }

    pub(crate) fn decode(name: &str, bytes: &[u8]) -> SqlResult<Self> {
        let damaged = || crate::encoding::corrupt("subscription");
        let [RECORD_VERSION, flags, rest @ ..] = bytes else {
            return Err(damaged());
        };
        let (oid, rest) = rest.split_first_chunk::<4>().ok_or_else(damaged)?;
        let (skipped, rest) = rest.split_first_chunk::<8>().ok_or_else(damaged)?;
        let mut at = 0;
        let texts = read_texts(rest, &mut at)?;
        let [
            owner,
            connection,
            slot,
            synchronous_commit,
            streaming,
            two_phase,
        ] = texts.as_slice()
        else {
            return Err(damaged());
        };
        let publications = read_texts(rest, &mut at)?;
        let listed = read_texts(rest, &mut at)?;
        let mut tables = Vec::with_capacity(listed.len() / 3);
        for followed in listed.chunks(3) {
            let [table, state, position] = followed else {
                return Err(damaged());
            };
            tables.push(FollowedTable {
                table: table.clone(),
                state: TableState::of(state).ok_or_else(damaged)?,
                position: position.parse().map_err(|_| damaged())?,
            });
        }
        let has = |flag: u8| flags & flag != 0;
        Ok(Self {
            name: name.to_owned(),
            oid: u32::from_be_bytes(*oid),
            owner: owner.clone(),
            connection: connection.clone(),
            slot: has(HAS_SLOT).then(|| slot.clone()),
            publications,
            enabled: has(ENABLED),
            binary: has(BINARY),
            streaming: match streaming.as_str() {
                "p" => Streaming::Parallel,
                "t" => Streaming::On,
                _ => Streaming::Off,
            },
            two_phase: two_phase == "e",
            disables_on_error: has(DISABLES_ON_ERROR),
            needs_password: has(NEEDS_PASSWORD),
            runs_as_owner: has(RUNS_AS_OWNER),
            skips_foreign_changes: has(SKIPS_FOREIGN_CHANGES),
            failover: has(FAILOVER),
            synchronous_commit: synchronous_commit.clone(),
            skipped: u64::from_be_bytes(*skipped),
            tables,
        })
    }

    /// Gives a new subscription an object number no other has.
    pub(crate) fn take_oid(&mut self, others: &[Self]) {
        let mut hash = 0x811C_9DC5u32;
        for byte in self.name.bytes() {
            hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
        }
        let mut oid = FIRST_OID + (hash & OID_RANGE);
        while others.iter().any(|other| other.oid == oid) {
            oid = FIRST_OID + (oid.wrapping_add(1) & OID_RANGE);
        }
        self.oid = oid;
    }
}

/// Every subscription of the database, by name.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredSubscription>> {
    let prefix = key("");
    let mut found = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let name =
                String::from_utf8_lossy(key.get(prefix.len()..).unwrap_or_default()).into_owned();
            found.push(StoredSubscription::decode(&name, value)?);
            Ok(true)
        },
    )?;
    Ok(found)
}

pub(crate) fn stored(
    reader: &dyn KeyValueRead,
    name: &str,
) -> SqlResult<Option<StoredSubscription>> {
    reader
        .get(&key(name))?
        .map(|bytes| StoredSubscription::decode(name, &bytes))
        .transpose()
}

pub(crate) fn save(
    writer: &mut dyn KeyValueWrite,
    subscription: &StoredSubscription,
) -> SqlResult<()> {
    writer.put(&key(&subscription.name), &subscription.encode())
}

pub(crate) fn remove(writer: &mut dyn KeyValueWrite, name: &str) -> SqlResult<()> {
    writer.delete(&key(name)).map(drop)
}

pub(crate) fn missing(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("subscription \"{}\" does not exist", name.text),
    )
    .at(name.position)
}

pub(crate) fn exists(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::DUPLICATE_OBJECT,
        format!("subscription \"{}\" already exists", name.text),
    )
    .at(name.position)
}

/// Follows a table that is renamed or dropped in the subscriptions that list it.
pub(crate) fn rename_table(
    writer: &mut dyn KeyValueWrite,
    from: &str,
    to: Option<&str>,
) -> SqlResult<()> {
    for mut subscription in every(&*writer)? {
        if !subscription
            .tables
            .iter()
            .any(|followed| followed.table == from)
        {
            continue;
        }
        match to {
            Some(to) => {
                for followed in subscription
                    .tables
                    .iter_mut()
                    .filter(|followed| followed.table == from)
                {
                    to.clone_into(&mut followed.table);
                }
            }
            None => subscription
                .tables
                .retain(|followed| followed.table != from),
        }
        save(writer, &subscription)?;
    }
    Ok(())
}

/// A `(name, value)` list of `WITH (...)` or `SET (...)`.
pub(crate) type WrittenOptions = Vec<(Name, Option<String>)>;

/// `CREATE`, `ALTER` and `DROP SUBSCRIPTION`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubscriptionCommand {
    Create {
        name: Name,
        connection: String,
        publications: Vec<Name>,
        options: WrittenOptions,
    },
    Connection {
        name: Name,
        connection: String,
    },
    Publications {
        name: Name,
        change: crate::publications::TableChange,
        publications: Vec<Name>,
        options: WrittenOptions,
    },
    Refresh {
        name: Name,
        options: WrittenOptions,
    },
    Enable {
        name: Name,
        enabled: bool,
    },
    SetOptions {
        name: Name,
        options: WrittenOptions,
    },
    /// Leaves out the transaction that ends at a position, or none.
    Skip {
        name: Name,
        position: u64,
    },
    Rename {
        name: Name,
        to: Name,
    },
    Owner {
        name: Name,
        role: Name,
    },
    Drop {
        name: Name,
        if_exists: bool,
    },
}

impl SubscriptionCommand {
    pub(crate) fn tag(&self) -> &'static str {
        match self {
            Self::Create { .. } => "CREATE SUBSCRIPTION",
            Self::Drop { .. } => "DROP SUBSCRIPTION",
            _ => "ALTER SUBSCRIPTION",
        }
    }
}

/// What `CREATE SUBSCRIPTION` does besides storing: whether it connects to the publisher, makes
/// the slot there, and copies the rows the tables have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Creation {
    pub(crate) connect: bool,
    pub(crate) create_slot: bool,
    pub(crate) copy_data: bool,
}

fn exclusive(left: &str, right: &str) -> SqlError {
    SqlError::new(
        SqlState::SYNTAX_ERROR,
        format!("{left} and {right} are mutually exclusive options"),
    )
}

/// The options of a new subscription: what they change in `subscription`, and what to do with it.
pub(crate) fn creation_options(
    subscription: &mut StoredSubscription,
    options: &WrittenOptions,
) -> SqlResult<Creation> {
    let mut given: [Option<bool>; 4] = [None; 4];
    let mut kept = Vec::new();
    for (name, value) in options {
        let at = match name.text.to_ascii_lowercase().as_str() {
            "connect" => 0,
            "create_slot" => 1,
            "copy_data" => 2,
            "enabled" => 3,
            _ => {
                kept.push((name.clone(), value.clone()));
                continue;
            }
        };
        if given[at].is_some() {
            return Err(conflicting(name));
        }
        given[at] = Some(switch(value.as_deref()).ok_or_else(|| not_a_switch(name))?);
    }
    set_options(subscription, &kept)?;
    let [connect, create_slot, copy_data, enabled] = given;
    let connects = connect.unwrap_or(true);
    if !connects {
        for (option, text) in [
            (enabled, "enabled = true"),
            (create_slot, "create_slot = true"),
            (copy_data, "copy_data = true"),
        ] {
            if option == Some(true) {
                return Err(exclusive("connect = false", text));
            }
        }
    }
    let creates_slot = create_slot.unwrap_or(connects && subscription.slot.is_some());
    subscription.enabled = enabled.unwrap_or(connects);
    if subscription.slot.is_none() {
        if enabled == Some(true) {
            return Err(exclusive("slot_name = NONE", "enabled = true"));
        }
        if create_slot == Some(true) {
            return Err(exclusive("slot_name = NONE", "create_slot = true"));
        }
        for (option, text) in [
            (subscription.enabled, "enabled = false"),
            (creates_slot, "create_slot = false"),
        ] {
            if option {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("subscription with slot_name = NONE must also set {text}"),
                ));
            }
        }
    }
    Ok(Creation {
        connect: connects,
        create_slot: creates_slot,
        copy_data: copy_data.unwrap_or(connects),
    })
}

fn conflicting(name: &Name) -> SqlError {
    SqlError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options").at(name.position)
}

fn not_a_switch(name: &Name) -> SqlError {
    SqlError::new(
        SqlState::SYNTAX_ERROR,
        format!("{} requires a Boolean value", name.text),
    )
    .at(name.position)
}

/// Changes what `ALTER SUBSCRIPTION ... SET (...)` may change.
pub(crate) fn set_options(
    subscription: &mut StoredSubscription,
    options: &WrittenOptions,
) -> SqlResult<()> {
    let mut seen: Vec<String> = Vec::new();
    for (name, value) in options {
        let option = name.text.to_ascii_lowercase();
        if seen.contains(&option) {
            return Err(conflicting(name));
        }
        let value = value.as_deref();
        let flag = || switch(value).ok_or_else(|| not_a_switch(name));
        let invalid =
            |what: String| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, what).at(name.position);
        match option.as_str() {
            "slot_name" => {
                let slot = value.unwrap_or_default();
                if slot.eq_ignore_ascii_case("none") {
                    subscription.slot = None;
                } else {
                    crate::logical_decoding::valid_slot_name(slot)
                        .map_err(|error| error.at(name.position))?;
                    subscription.slot = Some(slot.to_owned());
                }
            }
            "synchronous_commit" => {
                let level = value.unwrap_or_default().to_ascii_lowercase();
                if !["on", "off", "local", "remote_write", "remote_apply"].contains(&level.as_str())
                {
                    return Err(invalid(format!(
                        "invalid value for parameter \"synchronous_commit\": \"{level}\""
                    )));
                }
                subscription.synchronous_commit = level;
            }
            "streaming" => {
                subscription.streaming =
                    if value.is_some_and(|value| value.eq_ignore_ascii_case("parallel")) {
                        Streaming::Parallel
                    } else if switch(value).ok_or_else(|| {
                        SqlError::new(
                            SqlState::SYNTAX_ERROR,
                            "streaming requires a Boolean value or \"parallel\"",
                        )
                        .at(name.position)
                    })? {
                        Streaming::On
                    } else {
                        Streaming::Off
                    };
            }
            "origin" => {
                subscription.skips_foreign_changes =
                    match value.unwrap_or_default().to_ascii_lowercase().as_str() {
                        "none" => true,
                        "any" => false,
                        other => {
                            return Err(invalid(format!("unrecognized origin value: \"{other}\"")));
                        }
                    };
            }
            "binary" => subscription.binary = flag()?,
            "two_phase" => subscription.two_phase = flag()?,
            "disable_on_error" => subscription.disables_on_error = flag()?,
            "password_required" => subscription.needs_password = flag()?,
            "run_as_owner" => subscription.runs_as_owner = flag()?,
            "failover" => subscription.failover = flag()?,
            _ => {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("unrecognized subscription parameter: \"{}\"", name.text),
                )
                .at(name.position));
            }
        }
        seen.push(option);
    }
    Ok(())
}

/// The `refresh` and `copy_data` options of a statement that changes what is followed.
pub(crate) fn refresh_options(
    options: &WrittenOptions,
    takes_refresh: bool,
) -> SqlResult<(bool, bool)> {
    let (mut refresh, mut copy_data) = (true, true);
    for (name, value) in options {
        let flag = switch(value.as_deref()).ok_or_else(|| not_a_switch(name))?;
        match name.text.to_ascii_lowercase().as_str() {
            "refresh" if takes_refresh => refresh = flag,
            "copy_data" => copy_data = flag,
            _ => {
                return Err(SqlError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("unrecognized subscription parameter: \"{}\"", name.text),
                )
                .at(name.position));
            }
        }
    }
    Ok((refresh, copy_data))
}

/// What the worker of a subscription last heard and counted.
#[derive(Debug, Clone, Default)]
pub(crate) struct Activity {
    /// Whether a worker runs.
    pub(crate) runs: bool,
    /// The publisher's position it got last.
    pub(crate) received: u64,
    /// When the last message was sent and when it came, microseconds since the Unix epoch.
    pub(crate) sent_at: i64,
    pub(crate) received_at: i64,
    /// The position reported to the publisher last, and when.
    pub(crate) reported: u64,
    pub(crate) reported_at: i64,
    pub(crate) counts: ConflictCounts,
}

/// The failures and conflicts of a subscription, as `pg_stat_subscription_stats` counts them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConflictCounts {
    /// Errors while changes were applied.
    pub apply_errors: u64,
    /// Errors while a table was copied.
    pub copy_errors: u64,
    /// Inserted rows whose key was there already.
    pub insert_exists: u64,
    /// Updated rows that were missing.
    pub update_missing: u64,
    /// Deleted rows that were missing.
    pub delete_missing: u64,
}

type Activities = HashMap<(usize, u32), Activity>;

static ACTIVITIES: LazyLock<Mutex<Activities>> = LazyLock::new(Mutex::default);

fn activities() -> MutexGuard<'static, Activities> {
    ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the worker of the subscription `oid` in the store `store` reported.
pub(crate) fn activity(store: usize, oid: u32) -> Activity {
    activities().get(&(store, oid)).cloned().unwrap_or_default()
}

pub(crate) fn forget_counts(store: usize, oid: Option<u32>) {
    for ((known, subscription), activity) in activities().iter_mut() {
        if *known == store && oid.is_none_or(|oid| oid == *subscription) {
            activity.counts = ConflictCounts::default();
        }
    }
}

/// A worker's place in `pg_stat_subscription`, until it drops.
#[derive(Debug)]
pub struct WorkerActivity {
    store: usize,
    oid: u32,
}

impl WorkerActivity {
    /// Marks the worker of the subscription `oid` as running; `None` when another one runs.
    pub(crate) fn begin(store: usize, oid: u32) -> Option<Self> {
        let mut activities = activities();
        let activity = activities.entry((store, oid)).or_default();
        if activity.runs {
            return None;
        }
        activity.runs = true;
        drop(activities);
        Some(Self { store, oid })
    }

    fn change(&self, change: impl FnOnce(&mut Activity)) {
        if let Some(activity) = activities().get_mut(&(self.store, self.oid)) {
            change(activity);
        }
    }

    /// Notes a message with its position and times, microseconds since the Unix epoch.
    pub fn received(&self, position: u64, sent_at: i64, received_at: i64) {
        self.change(|activity| {
            activity.received = activity.received.max(position);
            activity.sent_at = sent_at;
            activity.received_at = received_at;
        });
    }

    /// Notes the position reported to the publisher.
    pub fn reported(&self, position: u64, at: i64) {
        self.change(|activity| {
            activity.reported = position;
            activity.reported_at = at;
        });
    }

    /// Counts failures and conflicts.
    pub fn count(&self, count: impl FnOnce(&mut ConflictCounts)) {
        self.change(|activity| count(&mut activity.counts));
    }
}

impl Drop for WorkerActivity {
    fn drop(&mut self) {
        self.change(|activity| activity.runs = false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_and_refuses_damage() {
        let mut subscription = StoredSubscription::new("feed", "ada", "host=db dbname=shop");
        subscription.take_oid(&[]);
        subscription.publications = vec!["orders".to_owned()];
        subscription.skipped = 7;
        subscription.streaming = Streaming::Off;
        subscription.tables = vec![FollowedTable {
            table: "sales\0orders".to_owned(),
            state: TableState::Copied,
            position: 42,
        }];
        let record = subscription.encode();
        assert_eq!(
            StoredSubscription::decode("feed", &record).unwrap(),
            subscription
        );
        for length in 0..record.len() {
            assert!(
                StoredSubscription::decode("feed", &record[..length]).is_err(),
                "{length}"
            );
        }
        let mut twin = StoredSubscription::new("feed", "ada", "");
        twin.take_oid(std::slice::from_ref(&subscription));
        assert_ne!(twin.oid, subscription.oid);
    }

    #[test]
    fn a_second_worker_waits_for_the_first() {
        let first = WorkerActivity::begin(usize::MAX, 1).unwrap();
        assert!(WorkerActivity::begin(usize::MAX, 1).is_none());
        first.received(9, 1, 2);
        first.count(|counts| counts.apply_errors += 1);
        drop(first);
        assert_eq!(activity(usize::MAX, 1).received, 9);
        forget_counts(usize::MAX, Some(1));
        assert_eq!(activity(usize::MAX, 1).counts, ConflictCounts::default());
        assert!(WorkerActivity::begin(usize::MAX, 1).is_some());
    }
}
