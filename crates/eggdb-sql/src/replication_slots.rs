//! Replication slots as SQL sees them (#360): the functions that create, copy, advance and drop
//! a slot, those that read its changes as rows, and what a slot's record in the file holds.
//! The first 8 bytes of a record are the capture sequence its consumer has passed, as before
//! slots had kinds; what follows says what the slot is.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::log_positions::{POSITION_STEP, of_value, value as log_value};
use crate::logical_decoding::{SLOT_PREFIX, decode_after, number, prune, slot_key, valid_slot_name};
use crate::server_actions::{ServerAction, any_queued, count_queued, queue};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock, PoisonError};

const RECORD_VERSION: u8 = 1;
const LOGICAL: u8 = 1;
const TWO_PHASE: u8 = 2;
const FAILOVER: u8 = 4;
const RESERVED: u8 = 8;
const TEMPORARY: u8 = 16;
const RECORD_HEAD_BYTES: usize = 8 + 2 + 8 + 8 + 8;
const TRANSACTIONS_READ_AT_ONCE: usize = 1000;
pub(crate) const PGOUTPUT: &str = "pgoutput";
pub(crate) const TEST_DECODING: &str = "test_decoding";

/// The session a temporary slot belongs to: its process and its number there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotOwner {
    process: u64,
    session: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Slot {
    pub(crate) name: String,
    /// The capture sequence its consumer has passed.
    pub(crate) sequence: u64,
    pub(crate) plugin: Option<String>,
    pub(crate) two_phase: bool,
    pub(crate) failover: bool,
    /// Whether it keeps the changes its consumer has not passed.
    pub(crate) reserved: bool,
    pub(crate) owner: Option<SlotOwner>,
    /// The capture sequence it was created at.
    pub(crate) created_at: u64,
}

fn process_number() -> u64 {
    static NUMBER: OnceLock<u64> = OnceLock::new();
    *NUMBER.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        (nanos ^ (u64::from(std::process::id()) << 32)).max(1)
    })
}

impl Slot {
    pub(crate) fn decode(name: &str, record: &[u8]) -> Self {
        let sequence = number(record).unwrap_or(0);
        let plain = Self {
            name: name.to_owned(),
            sequence,
            plugin: Some(PGOUTPUT.to_owned()),
            two_phase: false,
            failover: false,
            reserved: true,
            owner: None,
            created_at: sequence,
        };
        let (Some([RECORD_VERSION, flags]), Some(plugin)) = (record.get(8..10), record.get(RECORD_HEAD_BYTES..)) else {
            return plain;
        };
        let at = |from: usize| record.get(from..).and_then(number).unwrap_or(0);
        Self {
            plugin: (flags & LOGICAL != 0).then(|| String::from_utf8_lossy(plugin).into_owned()),
            two_phase: flags & TWO_PHASE != 0,
            failover: flags & FAILOVER != 0,
            reserved: flags & RESERVED != 0,
            owner: (flags & TEMPORARY != 0).then(|| SlotOwner {
                process: at(10),
                session: at(18),
            }),
            created_at: at(26),
            ..plain
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let flag = |on: bool, bit: u8| if on { bit } else { 0 };
        let owner = self.owner.unwrap_or(SlotOwner { process: 0, session: 0 });
        let mut record = self.sequence.to_le_bytes().to_vec();
        record.push(RECORD_VERSION);
        record.push(
            flag(self.plugin.is_some(), LOGICAL)
                | flag(self.two_phase, TWO_PHASE)
                | flag(self.failover, FAILOVER)
                | flag(self.reserved, RESERVED)
                | flag(self.owner.is_some(), TEMPORARY),
        );
        record.extend_from_slice(&owner.process.to_le_bytes());
        record.extend_from_slice(&owner.session.to_le_bytes());
        record.extend_from_slice(&self.created_at.to_le_bytes());
        record.extend_from_slice(self.plugin.as_deref().unwrap_or_default().as_bytes());
        record
    }

    /// Whether the session a temporary slot belonged to has ended.
    pub(crate) fn is_abandoned(&self) -> bool {
        self.owner.is_some_and(|owner| {
            owner.process != process_number() || !crate::transaction_ids::is_live_session(owner.session)
        })
    }

    pub(crate) fn holds_changes(&self) -> bool {
        self.reserved && !self.is_abandoned()
    }

    fn position(&self) -> Value {
        if self.reserved { position(self.sequence) } else { Value::Null }
    }
}

/// A slot's record with its consumer at `sequence`.
pub(crate) fn advanced(record: &[u8], sequence: u64) -> Vec<u8> {
    let mut moved = sequence.to_le_bytes().to_vec();
    moved.extend_from_slice(record.get(8..).unwrap_or_default());
    moved
}

fn position(sequence: u64) -> Value {
    log_value(sequence.saturating_mul(POSITION_STEP))
}

/// Every slot whose session has not ended, in name order.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<Slot>> {
    let mut found = Vec::new();
    reader.scan(
        SLOT_PREFIX,
        &crate::encoding::prefix_end(SLOT_PREFIX),
        ScanDirection::Forward,
        &mut |key, record| {
            let name = String::from_utf8_lossy(key.get(SLOT_PREFIX.len()..).unwrap_or_default());
            let slot = Slot::decode(&name, record);
            if !slot.is_abandoned() {
                found.push(slot);
            }
            Ok(true)
        },
    )?;
    Ok(found)
}

fn missing(name: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_OBJECT, format!("replication slot \"{name}\" does not exist"))
}

fn exists(name: &str) -> SqlError {
    SqlError::new(SqlState::DUPLICATE_OBJECT, format!("replication slot \"{name}\" already exists"))
}

/// A change a function asks to make to the slots.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SlotChange {
    Create(Slot),
    Drop(String),
    Advance { name: String, sequence: u64 },
}

impl SlotChange {
    fn name(&self) -> &str {
        match self {
            Self::Create(slot) => &slot.name,
            Self::Drop(name) | Self::Advance { name, .. } => name,
        }
    }

    pub(crate) fn apply(&self, writer: &mut dyn KeyValueWrite) -> SqlResult<()> {
        let key = slot_key(self.name());
        let record = writer.get(&key)?;
        match self {
            Self::Create(slot) => {
                if record.is_some_and(|record| !Slot::decode(&slot.name, &record).is_abandoned()) {
                    return Err(exists(&slot.name));
                }
                writer.put(&key, &slot.encode())
            }
            Self::Drop(name) => {
                if !writer.delete(&key)? {
                    return Err(missing(name));
                }
                prune(writer, usize::MAX).map(drop)
            }
            Self::Advance { name, sequence } => {
                let record = record.ok_or_else(|| missing(name))?;
                if *sequence > number(&record).unwrap_or(0) {
                    writer.put(&key, &advanced(&record, *sequence))?;
                    prune(writer, 10_000)?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Holder {
    session: u64,
    pid: i32,
}

#[derive(Debug, Default)]
struct Uses {
    held: HashMap<(usize, String), Holder>,
    let_go: HashMap<(usize, String), i64>,
}

fn uses() -> std::sync::MutexGuard<'static, Uses> {
    static USES: OnceLock<Mutex<Uses>> = OnceLock::new();
    USES.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// A slot one session reads from; no other session can use it until this is dropped.
#[derive(Debug)]
pub struct SlotUse(Option<(usize, String)>);

impl SlotUse {
    /// Takes the slot `name` of the store `store` for the session `session`, which may already
    /// have it.
    pub(crate) fn take(store: usize, name: &str, session: u64, pid: i32) -> SqlResult<Self> {
        let key = (store, name.to_owned());
        let mut uses = uses();
        match uses.held.get(&key) {
            Some(holder) if holder.session == session => Ok(Self(None)),
            Some(holder) => Err(in_use(name, holder.pid)),
            None => {
                uses.held.insert(
                    key.clone(),
                    Holder { session, pid },
                );
                Ok(Self(Some(key)))
            }
        }
    }
}

impl Drop for SlotUse {
    fn drop(&mut self) {
        if let Some(key) = self.0.take() {
            let mut uses = uses();
            uses.held.remove(&key);
            uses.let_go.insert(key, crate::datetime::system_now());
        }
    }
}

fn in_use(name: &str, pid: i32) -> SqlError {
    SqlError::new(
        SqlState::OBJECT_IN_USE,
        format!("replication slot \"{name}\" is active for PID {pid}"),
    )
}

/// How much a slot's readers have been sent since the process started or its figures were
/// reset.
#[derive(Debug, Clone, Copy, Default)]
struct Decoded {
    transactions: u64,
    bytes: u64,
    reset_at: Option<i64>,
}

fn decoded() -> std::sync::MutexGuard<'static, HashMap<(usize, String), Decoded>> {
    static DECODED: OnceLock<Mutex<HashMap<(usize, String), Decoded>>> = OnceLock::new();
    DECODED.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts `transactions` of `bytes` decoded for the slot `name`, for
/// `pg_stat_replication_slots`.
pub(crate) fn note_decoded(store: usize, name: &str, transactions: u64, bytes: u64) {
    if transactions == 0 {
        return;
    }
    let mut decoded = decoded();
    let kept = decoded.entry((store, name.to_owned())).or_default();
    kept.transactions = kept.transactions.saturating_add(transactions);
    kept.bytes = kept.bytes.saturating_add(bytes);
}

/// Starts the figures of the slot `name`, or of every slot, again.
pub(crate) fn reset_decoded(name: Option<&str>) -> SqlResult<()> {
    let store = identity().store_key();
    let snapshot = crate::pg_catalog::require_snapshot()?;
    if let Some(name) = name
        && !snapshot.replication_slots.iter().any(|slot| slot.name == name)
    {
        return Err(missing(name));
    }
    let again = Decoded {
        reset_at: Some(crate::datetime::system_now()),
        ..Decoded::default()
    };
    let mut decoded = decoded();
    for slot in &snapshot.replication_slots {
        if name.is_none_or(|name| name == slot.name) {
            decoded.insert((store, slot.name.clone()), again);
        }
    }
    Ok(())
}

/// The row of `pg_stat_replication_slots` for the slot `name`. Changes are decoded one
/// transaction at a time and sent when it is whole, so nothing spills to disk or streams.
pub(crate) fn decoded_row(name: &str) -> SqlResult<Vec<Value>> {
    let kept = decoded().get(&(identity().store_key(), name.to_owned())).copied().unwrap_or_default();
    let count = |count: u64| Value::BigInt(i64::try_from(count).unwrap_or(i64::MAX));
    let mut row = vec![Value::Text(name.to_owned())];
    row.extend(std::iter::repeat_n(Value::BigInt(0), 6));
    row.extend([
        count(kept.transactions),
        count(kept.bytes),
        kept.reset_at.map_or(Value::Null, Value::TimestampTz),
    ]);
    Ok(row)
}

fn identity() -> std::sync::Arc<crate::transaction_ids::TransactionIdentity> {
    std::sync::Arc::clone(&crate::pg_catalog::statement_settings().transaction)
}

fn holder_of(name: &str) -> Option<Holder> {
    uses().held.get(&(identity().store_key(), name.to_owned())).copied()
}

fn check_may_replicate() -> SqlResult<()> {
    if crate::pg_catalog::session_is_superuser() {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        "permission denied to use replication slots",
    )
    .with_detail("Only a superuser may use replication slots."))
}

fn stored(name: &str) -> SqlResult<Option<Slot>> {
    let snapshot = crate::pg_catalog::require_snapshot()?;
    Ok(snapshot.replication_slots.iter().find(|slot| slot.name == name).cloned())
}

fn flag(value: &Value) -> bool {
    matches!(value, Value::Boolean(true))
}

fn text(value: &Value) -> String {
    value.to_text().unwrap_or_default()
}

fn queue_new(slot: Slot) -> SqlResult<Vec<Value>> {
    valid_slot_name(&slot.name)?;
    let action = ServerAction::Slot(SlotChange::Create(slot.clone()));
    let answer = vec![Value::Text(slot.name.clone()), slot.position()];
    if any_queued(|queued| *queued == action) {
        return Ok(answer);
    }
    let creating = |queued: &ServerAction| matches!(queued, ServerAction::Slot(SlotChange::Create(_)));
    let snapshot = crate::pg_catalog::require_snapshot()?;
    if snapshot.replication_slots.iter().any(|known| known.name == slot.name)
        || any_queued(|queued| {
            matches!(queued, ServerAction::Slot(SlotChange::Create(other)) if other.name == slot.name)
        })
    {
        return Err(exists(&slot.name));
    }
    let most = crate::pg_catalog::statement_settings()
        .get("max_replication_slots")
        .ok()
        .and_then(|most| most.parse::<usize>().ok())
        .unwrap_or(10);
    if snapshot.replication_slots.len() + count_queued(creating) >= most {
        return Err(SqlError::new(
            SqlState::CONFIGURATION_LIMIT_EXCEEDED,
            "all replication slots are in use",
        )
        .with_hint("Free one or increase \"max_replication_slots\"."));
    }
    queue(action)?;
    Ok(answer)
}

fn owner(temporary: bool) -> Option<SlotOwner> {
    temporary.then(|| SlotOwner {
        process: process_number(),
        session: identity().session_number(),
    })
}

fn known_plugin(plugin: &str) -> SqlResult<String> {
    if plugin == PGOUTPUT || plugin == TEST_DECODING {
        return Ok(plugin.to_owned());
    }
    Err(SqlError::new(
        SqlState::UNDEFINED_FILE,
        format!("could not access file \"{plugin}\": No such file or directory"),
    )
    .with_hint("EggDB decodes changes with the output plugins pgoutput and test_decoding."))
}

fn copied(values: &[Value], logical: bool) -> SqlResult<Vec<Value>> {
    let [source, target, temporary, rest @ ..] = values else {
        return Err(missing(""));
    };
    let source = text(source);
    let slot = stored(&source)?.ok_or_else(|| missing(&source))?;
    if slot.plugin.is_some() != logical {
        let (from, to) = if logical { ("physical", "logical") } else { ("logical", "physical") };
        return Err(SqlError::not_supported(format!(
            "cannot copy {from} replication slot \"{source}\" as a {to} replication slot"
        )));
    }
    if !slot.reserved {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot copy a replication slot that doesn't reserve WAL",
        ));
    }
    let plugin = match rest.first() {
        Some(plugin) if !plugin.is_null() => Some(known_plugin(&text(plugin))?),
        _ => slot.plugin.clone(),
    };
    let temporary = if temporary.is_null() { slot.owner.is_some() } else { flag(temporary) };
    queue_new(Slot {
        name: text(target),
        plugin,
        owner: owner(temporary),
        failover: false,
        ..slot
    })
}

fn advance(name: &str, target: &Value) -> SqlResult<Vec<Value>> {
    let target = of_value(target).filter(|target| *target > 0).ok_or_else(|| {
        SqlError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid target WAL LSN")
    })?;
    let slot = stored(name)?.ok_or_else(|| missing(name))?;
    if let Some(holder) = holder_of(name).filter(|holder| holder.session != identity().session_number()) {
        return Err(in_use(name, holder.pid));
    }
    if !slot.reserved {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("replication slot \"{name}\" cannot be advanced"),
        )
        .with_detail("This slot has never previously reserved WAL, or it has been invalidated."));
    }
    let least = slot.sequence.saturating_mul(POSITION_STEP);
    if target < least {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(
                "cannot advance replication slot to {}, minimum is {}",
                crate::log_positions::text_of(target),
                crate::log_positions::text_of(least)
            ),
        ));
    }
    let newest = crate::pg_catalog::require_snapshot()?.log_sequence;
    let sequence = (target / POSITION_STEP).min(newest).max(slot.sequence);
    queue(ServerAction::Slot(SlotChange::Advance {
        name: name.to_owned(),
        sequence,
    }))?;
    Ok(vec![Value::Text(name.to_owned()), position(sequence)])
}

/// The value of a slot function that returns one.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    match (name, values) {
        ("pg_drop_replication_slot", [slot]) => Some(drop_slot(&text(slot)).map(|()| Value::Null)),
        ("pg_sync_replication_slots", []) => Some(Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "replication slots can only be synchronized to a standby server",
        ))),
        _ => None,
    }
}

fn drop_slot(name: &str) -> SqlResult<()> {
    check_may_replicate()?;
    let action = ServerAction::Slot(SlotChange::Drop(name.to_owned()));
    if any_queued(|queued| *queued == action) {
        return Ok(());
    }
    if stored(name)?.is_none() {
        return Err(missing(name));
    }
    if let Some(holder) = holder_of(name) {
        return Err(in_use(name, holder.pid));
    }
    queue(action)
}

fn row_of(slot: &Slot, store: usize) -> Vec<Value> {
    let key = (store, slot.name.clone());
    let uses = uses();
    let holder = uses.held.get(&key);
    let let_go = uses.let_go.get(&key).copied();
    let logical = slot.plugin.is_some();
    vec![
        Value::Text(slot.name.clone()),
        slot.plugin.clone().map_or(Value::Null, Value::Text),
        Value::Text(if logical { "logical" } else { "physical" }.to_owned()),
        if logical { Value::Oid(crate::pg_catalog::DATABASE_OID) } else { Value::Null },
        Value::Boolean(slot.owner.is_some()),
        Value::Boolean(holder.is_some()),
        holder.map_or(Value::Null, |holder| Value::Integer(holder.pid)),
        Value::Null,
        Value::Null,
        slot.position(),
        if logical { slot.position() } else { Value::Null },
        if slot.reserved { Value::Text("reserved".to_owned()) } else { Value::Null },
        Value::Null,
        Value::Boolean(slot.two_phase),
        if slot.two_phase { position(slot.created_at) } else { Value::Null },
        match (holder, let_go) {
            (None, Some(at)) => Value::TimestampTz(at),
            _ => Value::Null,
        },
        if logical { Value::Boolean(false) } else { Value::Null },
        Value::Null,
        Value::Boolean(slot.failover),
        Value::Boolean(false),
    ]
}

/// The rows of `pg_get_replication_slots`.
pub(crate) fn listed() -> SqlResult<Vec<Vec<Value>>> {
    let store = identity().store_key();
    let snapshot = crate::pg_catalog::require_snapshot()?;
    Ok(snapshot.replication_slots.iter().map(|slot| row_of(slot, store)).collect())
}

/// The rows of a slot function that returns records.
pub(crate) fn rows(name: &str, values: &[Value]) -> Option<SqlResult<Vec<Vec<Value>>>> {
    if reads_changes(name) {
        return Some(loaded_changes(name, values));
    }
    if name == "pg_get_replication_slots" {
        return Some(listed());
    }
    let one = match (name, values) {
        ("pg_create_logical_replication_slot", [slot, plugin, temporary, two_phase, failover]) => {
            check_may_replicate().and_then(|()| {
                let sequence = crate::pg_catalog::require_snapshot()?.log_sequence;
                if flag(temporary) && flag(failover) {
                    return Err(SqlError::not_supported(
                        "cannot enable failover for a temporary replication slot",
                    ));
                }
                queue_new(Slot {
                    name: text(slot),
                    sequence,
                    plugin: Some(known_plugin(&text(plugin))?),
                    two_phase: flag(two_phase),
                    failover: flag(failover),
                    reserved: true,
                    owner: owner(flag(temporary)),
                    created_at: sequence,
                })
            })
        }
        ("pg_create_physical_replication_slot", [slot, reserve, temporary]) => {
            check_may_replicate().and_then(|()| {
                let sequence = crate::pg_catalog::require_snapshot()?.log_sequence;
                queue_new(Slot {
                    name: text(slot),
                    sequence,
                    plugin: None,
                    two_phase: false,
                    failover: false,
                    reserved: flag(reserve),
                    owner: owner(flag(temporary)),
                    created_at: sequence,
                })
            })
        }
        ("pg_copy_logical_replication_slot", _) => check_may_replicate().and_then(|()| copied(values, true)),
        ("pg_copy_physical_replication_slot", _) => check_may_replicate().and_then(|()| copied(values, false)),
        ("pg_replication_slot_advance", [slot, target]) => {
            check_may_replicate().and_then(|()| advance(&text(slot), target))
        }
        _ => return None,
    };
    Some(one.map(|row| vec![row]))
}

/// Whether the function `name` returns the changes a slot's consumer has not passed.
pub(crate) fn reads_changes(name: &str) -> bool {
    matches!(
        name,
        "pg_logical_slot_get_changes"
            | "pg_logical_slot_peek_changes"
            | "pg_logical_slot_get_binary_changes"
            | "pg_logical_slot_peek_binary_changes"
    )
}

struct Loaded {
    name: String,
    values: Vec<Value>,
    rows: Rc<Vec<Vec<Value>>>,
    slot: String,
    sequence: u64,
    _held: SlotUse,
}

thread_local! {
    static LOADED: RefCell<Vec<Loaded>> = const { RefCell::new(Vec::new()) };
}

/// Lets go of the slots this statement read.
pub(crate) fn forget_loaded() {
    LOADED.with(|loaded| loaded.borrow_mut().clear());
}

fn loaded_changes(name: &str, values: &[Value]) -> SqlResult<Vec<Vec<Value>>> {
    let found = LOADED.with(|loaded| {
        loaded
            .borrow()
            .iter()
            .find(|found| found.name == name && found.values == values)
            .map(|found| (Rc::clone(&found.rows), found.slot.clone(), found.sequence))
    });
    let Some((rows, slot, sequence)) = found else {
        return Err(SqlError::not_supported(format!("{name}() is not supported in this place"))
            .with_hint(format!("Call it in FROM: SELECT * FROM {name}(...).")));
    };
    if !name.contains("_peek_") {
        let action = ServerAction::Slot(SlotChange::Advance { name: slot, sequence });
        if !any_queued(|queued| *queued == action) {
            queue(action)?;
        }
    }
    Ok(rows.as_ref().clone())
}

/// The names and values of the options a call gives after the slot's own arguments.
fn options_of(values: &[Value]) -> SqlResult<Vec<(String, String)>> {
    let mut flat = Vec::new();
    for value in values {
        match value {
            Value::Array(array) => flat.extend(array.items.iter().cloned()),
            other => flat.push(other.clone()),
        }
    }
    if flat.iter().any(Value::is_null) {
        return Err(SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array must not contain nulls"));
    }
    if flat.len() % 2 != 0 {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "array must have even number of elements",
        ));
    }
    Ok(flat.chunks_exact(2).map(|pair| (text(&pair[0]), text(&pair[1]))).collect())
}

/// Decodes the changes a call of the function `name` returns, for [`rows`] to answer with.
pub(crate) fn load_changes(reader: &dyn KeyValueRead, name: &str, values: &[Value]) -> SqlResult<()> {
    check_may_replicate()?;
    let known = LOADED.with(|loaded| {
        loaded.borrow().iter().any(|found| found.name == name && found.values == values)
    });
    let [slot_name, up_to, most, options @ ..] = values else {
        return Ok(());
    };
    if known {
        return Ok(());
    }
    if slot_name.is_null() {
        return Err(SqlError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "slot name must not be null"));
    }
    let slot_name = text(slot_name);
    let up_to = of_value(up_to);
    let most = most.as_integer().map(|most| usize::try_from(most).unwrap_or(0)).filter(|most| *most > 0);
    let options = options_of(options)?;
    let identity = identity();
    let held = SlotUse::take(identity.store_key(), &slot_name, identity.session_number(), identity.backend_pid())?;
    let slot = reader
        .get(&slot_key(&slot_name))?
        .map(|record| Slot::decode(&slot_name, &record))
        .filter(|slot| !slot.is_abandoned())
        .ok_or_else(|| missing(&slot_name))?;
    let Some(plugin) = slot.plugin.as_deref() else {
        return Err(SqlError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot use physical replication slot for logical decoding",
        ));
    };
    let binary = name.ends_with("binary_changes");
    let mut output = Output::new(reader, plugin, name, binary, slot.two_phase, &options)?;
    let mut sequence = slot.sequence;
    let mut rows = Vec::new();
    let mut transactions = 0;
    'read: loop {
        let batch = decode_after(reader, sequence, TRANSACTIONS_READ_AT_ONCE)?;
        if batch.is_empty() {
            break;
        }
        for transaction in &batch {
            if up_to.is_some_and(|up_to| transaction.lsn.saturating_mul(POSITION_STEP) > up_to) {
                break 'read;
            }
            crate::cancel::check()?;
            output.append(transaction, &mut rows)?;
            sequence = transaction.lsn;
            transactions += 1;
            if most.is_some_and(|most| rows.len() >= most) {
                break 'read;
            }
        }
    }
    let bytes = rows
        .iter()
        .filter_map(|row: &Vec<Value>| match row.last()? {
            Value::Text(text) => Some(text.len() as u64),
            Value::Bytea(bytes) => Some(bytes.len() as u64),
            _ => None,
        })
        .sum();
    note_decoded(identity.store_key(), &slot_name, transactions, bytes);
    LOADED.with(|loaded| {
        loaded.borrow_mut().push(Loaded {
            name: name.to_owned(),
            values: values.to_vec(),
            rows: Rc::new(rows),
            slot: slot_name,
            sequence,
            _held: held,
        });
    });
    Ok(())
}

enum Output<'o> {
    Text {
        options: crate::test_decoding::Options,
        binary: bool,
    },
    Messages {
        plugin: crate::logical_decoding::BinaryPlugin,
        options: &'o [(String, String)],
        filter: crate::publications::PublicationFilter,
        described: HashSet<u32>,
    },
}

impl<'o> Output<'o> {
    fn new(
        reader: &dyn KeyValueRead,
        plugin: &str,
        function: &str,
        binary: bool,
        two_phase: bool,
        options: &'o [(String, String)],
    ) -> SqlResult<Self> {
        if plugin != PGOUTPUT {
            return Ok(Self::Text {
                options: crate::test_decoding::Options::parse(options, two_phase)?,
                binary,
            });
        }
        if !binary {
            return Err(SqlError::not_supported(format!(
                "logical decoding output plugin \"{plugin}\" produces binary output, but function \"{function}(name,pg_lsn,integer,text[])\" expects textual data"
            )));
        }
        let plugin = crate::logical_decoding::binary_plugin().ok_or_else(|| {
            SqlError::not_supported("the pgoutput messages are only available from a server")
        })?;
        let names = (plugin.publication_names)(options)
            .map_err(|message| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message))?;
        Ok(Self::Messages {
            plugin,
            options,
            filter: crate::publications::filter(reader, &names)?,
            described: HashSet::new(),
        })
    }

    fn append(
        &mut self,
        transaction: &crate::logical_decoding::DecodedTransaction,
        rows: &mut Vec<Vec<Value>>,
    ) -> SqlResult<()> {
        let xid = Value::Oid((transaction.lsn & u64::from(u32::MAX)) as u32);
        match self {
            Self::Text { options, binary } => {
                for (offset, line) in crate::test_decoding::lines(transaction, options)? {
                    let at = transaction.lsn.saturating_mul(POSITION_STEP).saturating_add(offset);
                    let data = if *binary { Value::Bytea(line.into_bytes()) } else { Value::Text(line) };
                    rows.push(vec![log_value(at), xid.clone(), data]);
                }
            }
            Self::Messages {
                plugin,
                options,
                filter,
                described,
            } => {
                let messages = (plugin.messages)(transaction, described, options, filter)
                    .map_err(|message| SqlError::new(SqlState::INVALID_PARAMETER_VALUE, message))?;
                for (at, message) in messages {
                    rows.push(vec![log_value(at), xid.clone(), Value::Bytea(message)]);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "replication_slots_tests.rs"]
mod tests;
