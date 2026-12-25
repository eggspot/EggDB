use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::Value;

pub(crate) const WORK_MEMORY_LIMIT: usize = 1 << 30;

/// The largest value a statement may build in any session, 1 GiB as in PostgreSQL; a session
/// may set a lower limit ([`crate::Session::set_max_value_bytes`]) but never a higher one.
pub const MAX_VALUE_BYTES: usize = 1 << 30;

/// The largest row a statement may build in any session, 2 GiB; a session may set a lower
/// limit ([`crate::Session::set_max_row_bytes`]) but never a higher one.
pub const MAX_ROW_BYTES: usize = 1 << 31;

const ROW_OVERHEAD: usize = 24;
const VALUE_SIZE: usize = std::mem::size_of::<Value>();
const RECORD_OVERHEAD: usize = 64;

#[derive(Clone, Copy)]
struct Shared {
    statement: u64,
    used: usize,
}

thread_local! {
    static SHARED: std::cell::Cell<Option<Shared>> = const { std::cell::Cell::new(None) };
    static STATEMENTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static VALUE_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_VALUE_BYTES) };
    static ROW_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_ROW_BYTES) };
}

pub(crate) fn held_bytes(value: &Value) -> usize {
    match value {
        Value::Text(text) | Value::Json(text) | Value::Jsonb(text) => text.len(),
        Value::Bytea(bytes) => bytes.len(),
        Value::Array(array) => crate::arrays::held_bytes(array),
        Value::Reg(reg) => reg.name.len(),
        Value::Defined(defined) => match defined.as_ref() {
            crate::types::DefinedValue::Enum(label) => label.label.len(),
            crate::types::DefinedValue::Record(record) => {
                let frame = RECORD_OVERHEAD
                    .saturating_add(record.fields.len().saturating_mul(VALUE_SIZE))
                    .saturating_add(
                        record
                            .names
                            .len()
                            .saturating_mul(std::mem::size_of::<String>()),
                    );
                record
                    .fields
                    .iter()
                    .map(held_bytes)
                    .chain(record.names.iter().map(String::len))
                    .fold(frame, usize::saturating_add)
            }
            crate::types::DefinedValue::Range(range) => range.bounds.as_ref().map_or(0, |bounds| {
                [&bounds.lower, &bounds.upper]
                    .into_iter()
                    .map(|bound| match bound {
                        crate::ranges::RangeBound::Unbounded => 0,
                        crate::ranges::RangeBound::Inclusive(value)
                        | crate::ranges::RangeBound::Exclusive(value) => held_bytes(value),
                    })
                    .sum()
            }),
            crate::types::DefinedValue::Citext(text) => text.len(),
            crate::types::DefinedValue::Hstore(hstore) => hstore.held_bytes(),
            crate::types::DefinedValue::Vector(values) => crate::vector_type::held_bytes(values),
            crate::types::DefinedValue::Geometry(ewkb) => crate::geometry_type::held_bytes(ewkb),
            crate::types::DefinedValue::TsVector(text)
            | crate::types::DefinedValue::TsQuery(text)
            | crate::types::DefinedValue::JsonPath(text)
            | crate::types::DefinedValue::RefCursor(text) => text.len(),
            crate::types::DefinedValue::Network(network) => network.text.len(),
            crate::types::DefinedValue::Money(_) => 0,
            crate::types::DefinedValue::Bits(bits) => bits.bits.len(),
            crate::types::DefinedValue::Geometric(geometric) => geometric.numbers.len() * 8,
            crate::types::DefinedValue::Collated(collated) => collated.text.len(),
            crate::types::DefinedValue::Contrib(contrib) => contrib.text.len(),
            crate::types::DefinedValue::Extension(value) => value.text.len(),
            crate::types::DefinedValue::Multirange(multirange) => multirange
                .ranges
                .iter()
                .map(|range| {
                    held_bytes(&Value::Defined(Box::new(
                        crate::types::DefinedValue::Range(range.clone()),
                    )))
                })
                .sum(),
        },
        _ => 0,
    }
}

/// The bytes a result row holds in memory: each value's own size plus the text, bytes and
/// nested values it owns, and a small overhead for the row itself.
pub fn held_row_bytes(row: &[Value]) -> usize {
    WorkMemory::row_bytes(row)
}

pub(crate) struct EnteredRowLimit {
    previous: usize,
}

impl Drop for EnteredRowLimit {
    fn drop(&mut self) {
        ROW_LIMIT.with(|limit| limit.set(self.previous));
    }
}

pub(crate) fn enter_row_limit(bytes: usize) -> EnteredRowLimit {
    EnteredRowLimit {
        previous: ROW_LIMIT.with(|limit| limit.replace(bytes.min(MAX_ROW_BYTES))),
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RowBytes {
    total: usize,
}

impl RowBytes {
    pub(crate) fn add(&mut self, value: &Value) -> SqlResult<()> {
        self.add_bytes(VALUE_SIZE.saturating_add(held_bytes(value)))
    }

    pub(crate) fn add_bytes(&mut self, bytes: usize) -> SqlResult<()> {
        self.total = self.total.saturating_add(bytes);
        let limit = ROW_LIMIT.with(std::cell::Cell::get);
        if self.total <= limit {
            return Ok(());
        }
        if limit >= MAX_ROW_BYTES {
            return Err(SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("a row of more than {limit} bytes is larger than EggDB's limit on one row"),
            )
            .with_hint("Build smaller rows: one row may hold at most 2 GiB."));
        }
        Err(SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!(
                "a row of more than {limit} bytes is larger than this session's limit on one row"
            ),
        )
        .with_hint("Select fewer or smaller columns: the session that runs this statement limits the size of one row."))
    }
}

pub(crate) struct EnteredValueLimit {
    previous: usize,
}

impl Drop for EnteredValueLimit {
    fn drop(&mut self) {
        VALUE_LIMIT.with(|limit| limit.set(self.previous));
    }
}

pub(crate) fn enter_value_limit(bytes: usize) -> EnteredValueLimit {
    EnteredValueLimit {
        previous: VALUE_LIMIT.with(|limit| limit.replace(bytes.min(MAX_VALUE_BYTES))),
    }
}

pub(crate) fn check_value_bytes(bytes: usize) -> SqlResult<()> {
    let limit = VALUE_LIMIT.with(std::cell::Cell::get);
    if bytes <= limit {
        return Ok(());
    }
    if limit >= MAX_VALUE_BYTES {
        return Err(SqlError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("a value of {bytes} bytes is larger than EggDB's limit of {limit} bytes on one value"),
        )
        .with_hint("Build smaller values: one value may be at most 1 GiB, as in PostgreSQL."));
    }
    Err(SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("a value of {bytes} bytes is larger than this session's limit of {limit} bytes"),
    )
    .with_hint(
        "Build smaller values: the session that runs this statement limits the size of one value.",
    ))
}

pub(crate) fn check_grown_value_bytes(
    most_bytes: usize,
    exact_bytes: impl FnOnce() -> usize,
) -> SqlResult<()> {
    if most_bytes <= VALUE_LIMIT.with(std::cell::Cell::get) {
        return Ok(());
    }
    check_value_bytes(exact_bytes())
}

pub(crate) struct SharedStatementMemory {
    outermost: bool,
}

impl Drop for SharedStatementMemory {
    fn drop(&mut self) {
        if self.outermost {
            SHARED.with(|shared| shared.set(None));
        }
    }
}

pub(crate) fn share_statement_memory() -> SharedStatementMemory {
    let outermost = SHARED.with(|shared| {
        if shared.get().is_some() {
            return false;
        }
        let statement = STATEMENTS.with(|statements| {
            let next = statements.get().wrapping_add(1);
            statements.set(next);
            next
        });
        shared.set(Some(Shared { statement, used: 0 }));
        true
    });
    SharedStatementMemory { outermost }
}

fn current_statement() -> Option<u64> {
    SHARED.with(|shared| shared.get().map(|shared| shared.statement))
}

fn shared_add(statement: u64, bytes: usize) -> Option<usize> {
    SHARED.with(|shared| {
        let current = shared
            .get()
            .filter(|current| current.statement == statement)?;
        let used = current.used.saturating_add(bytes);
        shared.set(Some(Shared { statement, used }));
        Some(used)
    })
}

fn shared_subtract(statement: u64, bytes: usize) {
    SHARED.with(|shared| {
        if let Some(current) = shared
            .get()
            .filter(|current| current.statement == statement)
        {
            shared.set(Some(Shared {
                statement,
                used: current.used.saturating_sub(bytes),
            }));
        }
    });
}

pub(crate) struct HeldMemory(WorkMemory);

impl HeldMemory {
    pub(crate) fn holding(bytes: usize) -> SqlResult<Self> {
        let mut memory = WorkMemory::new();
        memory.charge(bytes)?;
        Ok(Self(memory))
    }
}

impl std::fmt::Debug for HeldMemory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "HeldMemory({})", self.0.used)
    }
}

pub(crate) struct WorkMemory {
    used: usize,
    limit: usize,
    statement: Option<u64>,
}

impl Drop for WorkMemory {
    fn drop(&mut self) {
        if let Some(statement) = self.statement {
            shared_subtract(statement, self.used);
        }
    }
}

impl WorkMemory {
    pub(crate) fn new() -> Self {
        Self {
            used: 0,
            limit: WORK_MEMORY_LIMIT,
            statement: current_statement(),
        }
    }

    pub(crate) fn with_limit(limit: usize) -> Self {
        Self {
            used: 0,
            limit,
            statement: None,
        }
    }

    pub(crate) fn used(&self) -> usize {
        self.used
    }

    pub(crate) fn charge(&mut self, bytes: usize) -> SqlResult<()> {
        crate::cancel::check()?;
        self.used = self.used.saturating_add(bytes);
        let total = self
            .statement
            .and_then(|statement| shared_add(statement, bytes))
            .unwrap_or(self.used);
        if total > self.limit {
            return Err(SqlError::new(SqlState::OUT_OF_MEMORY, "out of memory")
                .with_detail(format!(
                    "The statement needs more than {} MiB to hold its joined tables, groups, distinct rows, sorted rows, subquery results and result.",
                    self.limit >> 20
                ))
                .with_hint(
                    "Narrow the statement with WHERE or LIMIT; spilling to disk is not supported yet.",
                ));
        }
        Ok(())
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        let released = bytes.min(self.used);
        self.used -= released;
        if let Some(statement) = self.statement {
            shared_subtract(statement, released);
        }
    }

    pub(crate) fn row_bytes(row: &[Value]) -> usize {
        let held: usize = row.iter().map(held_bytes).sum();
        ROW_OVERHEAD + row.len() * VALUE_SIZE + held
    }

    pub(crate) fn charge_row(&mut self, row: &[Value]) -> SqlResult<()> {
        self.charge(Self::row_bytes(row))
    }
}

#[cfg(test)]
mod tests {
    use super::{WORK_MEMORY_LIMIT, WorkMemory};
    use crate::types::Value;

    #[test]
    fn memory_charged_in_one_statement_never_counts_against_another() {
        let first = super::share_statement_memory();
        let mut held = WorkMemory::new();
        held.charge(1 << 20).unwrap();
        drop(first);
        let second = super::share_statement_memory();
        let mut fresh = WorkMemory::new();
        fresh.charge(1 << 10).unwrap();
        drop(held);
        assert_eq!(
            super::SHARED.with(|shared| shared.get().map(|now| now.used)),
            Some(1 << 10)
        );
        let mut before = WorkMemory::with_limit(WORK_MEMORY_LIMIT);
        before.charge(10).unwrap();
        drop(fresh);
        drop(second);
        assert!(super::SHARED.with(|shared| shared.get().is_none()));
    }

    #[test]
    fn a_rows_held_bytes_count_its_text() {
        let short = super::held_row_bytes(&[Value::Text("x".to_owned())]);
        let long = super::held_row_bytes(&[Value::Text("x".repeat(1000))]);
        assert_eq!(long - short, 999);
        assert!(super::held_row_bytes(&[]) > 0);
    }

    #[test]
    fn a_record_counts_its_fields_names_and_box() {
        let record = crate::records::construct(vec![Value::Integer(1), Value::Integer(2)])
            .expect("a record of two integers");
        let held = super::held_bytes(&record);
        assert!(
            held >= super::RECORD_OVERHEAD + 2 * super::VALUE_SIZE,
            "{held}"
        );
    }

    #[test]
    fn a_statement_past_the_limit_fails_with_out_of_memory() {
        let mut memory = WorkMemory::new();
        assert!(memory.charge_row(&[Value::Text("x".repeat(100))]).is_ok());
        let error = memory.charge(WORK_MEMORY_LIMIT).unwrap_err();
        assert_eq!(error.state().code(), "53200");
        assert!(error.hint().is_some());
        assert!(memory.charge(usize::MAX).is_err());
    }

    #[test]
    fn the_value_limit_holds_while_entered_and_is_restored_after() {
        use super::{MAX_VALUE_BYTES, check_value_bytes, enter_value_limit};
        assert!(check_value_bytes(MAX_VALUE_BYTES).is_ok());
        {
            let _outer = enter_value_limit(100);
            assert!(check_value_bytes(100).is_ok());
            assert_eq!(check_value_bytes(101).unwrap_err().state().code(), "54000");
            {
                let _inner = enter_value_limit(10);
                assert!(check_value_bytes(11).is_err());
            }
            assert!(check_value_bytes(100).is_ok());
        }
        assert!(check_value_bytes(MAX_VALUE_BYTES).is_ok());
    }

    #[test]
    fn every_session_stops_at_eggdbs_own_limits_on_one_value_and_one_row() {
        use super::{
            MAX_ROW_BYTES, MAX_VALUE_BYTES, RowBytes, check_value_bytes, enter_row_limit,
            enter_value_limit,
        };
        let error = check_value_bytes(MAX_VALUE_BYTES + 1).unwrap_err();
        assert_eq!(error.state().code(), "54000");
        assert_eq!(
            error.message(),
            format!(
                "a value of {} bytes is larger than EggDB's limit of {MAX_VALUE_BYTES} bytes on one value",
                MAX_VALUE_BYTES + 1
            )
        );
        assert_eq!(
            error.hint(),
            Some("Build smaller values: one value may be at most 1 GiB, as in PostgreSQL.")
        );
        {
            let _higher = enter_value_limit(usize::MAX);
            assert!(check_value_bytes(MAX_VALUE_BYTES + 1).is_err());
        }
        {
            let _session = enter_value_limit(16);
            assert_eq!(
                check_value_bytes(17).unwrap_err().message(),
                "a value of 17 bytes is larger than this session's limit of 16 bytes"
            );
        }
        let mut row = RowBytes::default();
        assert!(row.add_bytes(MAX_ROW_BYTES).is_ok());
        let error = row.add_bytes(1).unwrap_err();
        assert_eq!(error.state().code(), "54000");
        assert_eq!(
            error.message(),
            format!(
                "a row of more than {MAX_ROW_BYTES} bytes is larger than EggDB's limit on one row"
            )
        );
        let _higher = enter_row_limit(usize::MAX);
        let mut row = RowBytes::default();
        assert!(row.add_bytes(MAX_ROW_BYTES + 1).is_err());
    }

    #[test]
    fn a_row_stops_growing_at_the_row_limit_and_binary_values_count() {
        use super::{RowBytes, WorkMemory, enter_row_limit};
        let big = Value::Bytea(vec![0; 1000]);
        assert!(WorkMemory::row_bytes(std::slice::from_ref(&big)) > 1000);
        let _limit = enter_row_limit(2500);
        let mut row = RowBytes::default();
        assert!(row.add(&big).is_ok());
        assert!(row.add(&big).is_ok());
        assert_eq!(row.add(&big).unwrap_err().state().code(), "54000");
    }
}
