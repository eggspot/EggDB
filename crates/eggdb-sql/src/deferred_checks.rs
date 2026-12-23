use crate::encoding::{IndexDefinition, TableDefinition};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::index_expressions::Deferral;
use crate::store::KeyValueRead;
use crate::triggers::StatementTriggerCall;
use crate::types::Value;
use std::cell::RefCell;
use std::collections::HashSet;

const MAX_PENDING: usize = 1 << 22;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PendingCheck {
    ParentOfChild {
        child: String,
        constraint: String,
        values: Vec<Value>,
    },
    ChildrenOfParent {
        parent: String,
        child: String,
        constraint: String,
        values: Vec<Value>,
    },
    /// A row that met another one in the index of a deferrable unique or exclusion constraint.
    Unique {
        table: String,
        index: u32,
        constraint: String,
        row_key: Vec<u8>,
    },
    Trigger(Box<StatementTriggerCall>),
}

impl PendingCheck {
    pub(crate) fn is_trigger(&self) -> bool {
        matches!(self, Self::Trigger(_))
    }

    pub(crate) fn constraint(&self) -> &str {
        match self {
            Self::ParentOfChild { constraint, .. }
            | Self::ChildrenOfParent { constraint, .. }
            | Self::Unique { constraint, .. } => constraint,
            Self::Trigger(call) => &call.trigger.name,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DeferralModes {
    all: Option<bool>,
    named: Vec<(String, bool)>,
}

impl DeferralModes {
    pub(crate) fn deferred(&self, constraint: &str, initially_deferred: bool) -> bool {
        self.named
            .iter()
            .rev()
            .find(|(name, _)| name == constraint)
            .map(|(_, deferred)| *deferred)
            .or(self.all)
            .unwrap_or(initially_deferred)
    }

    pub(crate) fn set(&mut self, names: Option<&[String]>, deferred: bool) {
        match names {
            None => {
                self.all = Some(deferred);
                self.named.clear();
            }
            Some(names) => {
                for name in names {
                    self.named.retain(|(known, _)| known != name);
                    self.named.push((name.clone(), deferred));
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct DeferredState {
    pub(crate) modes: DeferralModes,
    pub(crate) pending: Vec<PendingCheck>,
}

impl DeferredState {
    pub(crate) fn clear(&mut self) {
        self.modes = DeferralModes::default();
        self.pending.clear();
    }

    pub(crate) fn fires_triggers(&self) -> bool {
        self.pending.iter().any(PendingCheck::is_trigger)
    }

    pub(crate) fn tables_with_pending_triggers(&self) -> HashSet<String> {
        self.pending
            .iter()
            .filter_map(|check| match check {
                PendingCheck::Trigger(call) => Some(call.table.to_string()),
                PendingCheck::Unique { table, .. } => Some(table.clone()),
                PendingCheck::ParentOfChild { .. } | PendingCheck::ChildrenOfParent { .. } => None,
            })
            .collect()
    }

    pub(crate) fn add(&mut self, checks: Vec<PendingCheck>) -> SqlResult<()> {
        if self.pending.len().saturating_add(checks.len()) > MAX_PENDING {
            return Err(too_many());
        }
        self.pending.extend(checks);
        Ok(())
    }

    pub(crate) fn take_for(&mut self, names: Option<&[String]>) -> Vec<PendingCheck> {
        let (taken, kept): (Vec<PendingCheck>, Vec<PendingCheck>) =
            std::mem::take(&mut self.pending)
                .into_iter()
                .partition(|check| {
                    names.is_none_or(|names| names.iter().any(|name| name == check.constraint()))
                });
        self.pending = kept;
        taken
    }
}

/// Refuses to change a table whose deferred constraint triggers and uniqueness checks are still to
/// come.
pub(crate) fn refuse_pending_triggers(
    command: &str,
    table: &str,
    waiting: &HashSet<String>,
) -> SqlResult<()> {
    if !waiting.contains(table) {
        return Ok(());
    }
    Err(SqlError::new(
        SqlState::OBJECT_IN_USE,
        format!(
            "cannot {command} \"{}\" because it has pending trigger events",
            crate::schemas::base_name(table)
        ),
    ))
}

fn too_many() -> SqlError {
    SqlError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("a transaction may defer at most {MAX_PENDING} constraint checks and constraint triggers"),
    )
    .with_hint("Commit sooner, or run SET CONSTRAINTS ALL IMMEDIATE to check what is pending.")
}

/// Deferred work, and the places in it of the triggers a routine's `SET CONSTRAINTS ...
/// IMMEDIATE` already fired. Foreign key checks stay in it: checking them again is harmless.
#[derive(Debug, Default)]
pub(crate) struct Waiting {
    pub(crate) pending: Vec<PendingCheck>,
    pub(crate) done: Vec<usize>,
}

impl Waiting {
    fn take_due(&mut self, names: Option<&[String]>) -> Vec<PendingCheck> {
        let done: HashSet<usize> = self.done.iter().copied().collect();
        let mut due = Vec::new();
        for (at, check) in self.pending.iter().enumerate() {
            let named =
                names.is_none_or(|names| names.iter().any(|name| name == check.constraint()));
            if !named || done.contains(&at) {
                continue;
            }
            if check.is_trigger() {
                self.done.push(at);
            }
            due.push(check.clone());
        }
        due
    }

    pub(crate) fn left_to_do(self) -> Vec<PendingCheck> {
        if self.done.is_empty() {
            return self.pending;
        }
        let done: HashSet<usize> = self.done.into_iter().collect();
        self.pending
            .into_iter()
            .enumerate()
            .filter(|(at, _)| !done.contains(at))
            .map(|(_, check)| check)
            .collect()
    }
}

struct Frame {
    modes: DeferralModes,
    changed_modes: bool,
    statement: Waiting,
    earlier: Waiting,
}

/// What a statement leaves behind: the work it deferred, and the modes a routine's `SET
/// CONSTRAINTS` chose, when one ran.
#[derive(Debug, Default)]
pub(crate) struct Left {
    pub(crate) pending: Vec<PendingCheck>,
    pub(crate) modes: Option<DeferralModes>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

fn with_frame<T>(act: impl FnOnce(&mut Frame) -> T) -> Option<T> {
    FRAMES.with(|frames| {
        let mut frames = frames.try_borrow_mut().ok()?;
        frames.last_mut().map(act)
    })
}

pub(crate) fn enter(modes: &DeferralModes) {
    FRAMES.with(|frames| {
        if let Ok(mut frames) = frames.try_borrow_mut() {
            frames.push(Frame {
                modes: modes.clone(),
                changed_modes: false,
                statement: Waiting::default(),
                earlier: Waiting::default(),
            });
        }
    });
}

pub(crate) fn leave() -> Left {
    FRAMES.with(|frames| {
        frames
            .try_borrow_mut()
            .ok()
            .and_then(|mut frames| frames.pop())
            .map(|frame| Left {
                pending: frame.statement.left_to_do(),
                modes: frame.changed_modes.then_some(frame.modes),
            })
            .unwrap_or_default()
    })
}

/// Hands the running statement what earlier statements of the transaction deferred, so a routine
/// it calls can do that work; `false` when there is none, or no statement is running.
pub(crate) fn lend(pending: &mut Vec<PendingCheck>) -> bool {
    !pending.is_empty()
        && with_frame(|frame| {
            frame.earlier = Waiting {
                pending: std::mem::take(pending),
                done: Vec::new(),
            };
        })
        .is_some()
}

pub(crate) fn take_back() -> Waiting {
    with_frame(|frame| std::mem::take(&mut frame.earlier)).unwrap_or_default()
}

pub(crate) fn change_modes(names: Option<&[String]>, deferred: bool) {
    let _ = with_frame(|frame| {
        frame.modes.set(names, deferred);
        frame.changed_modes = true;
    });
}

/// The deferred work `SET CONSTRAINTS ... IMMEDIATE` in a routine has to do now, oldest first.
pub(crate) fn take_due(names: Option<&[String]>) -> Vec<PendingCheck> {
    with_frame(|frame| {
        let mut due = frame.earlier.take_due(names);
        due.extend(frame.statement.take_due(names));
        due
    })
    .unwrap_or_default()
}

pub(crate) fn take_statement_pending() -> Vec<PendingCheck> {
    with_frame(|frame| std::mem::take(&mut frame.statement).left_to_do()).unwrap_or_default()
}

/// Where the running statement's deferred work stands, for [`rewind_statement`].
pub(crate) struct StatementMark {
    pending: usize,
    done: usize,
    earlier_done: usize,
    modes: DeferralModes,
    changed_modes: bool,
}

pub(crate) fn statement_mark() -> Option<StatementMark> {
    with_frame(|frame| StatementMark {
        pending: frame.statement.pending.len(),
        done: frame.statement.done.len(),
        earlier_done: frame.earlier.done.len(),
        modes: frame.modes.clone(),
        changed_modes: frame.changed_modes,
    })
}

/// Puts the deferred work back as it was at `mark`: a block whose changes were undone deferred
/// nothing, fired nothing and changed no mode.
pub(crate) fn rewind_statement(mark: Option<StatementMark>) {
    let Some(mark) = mark else {
        return;
    };
    let _ = with_frame(|frame| {
        frame.statement.pending.truncate(mark.pending);
        frame.statement.done.truncate(mark.done);
        frame.earlier.done.truncate(mark.earlier_done);
        frame.modes = mark.modes;
        frame.changed_modes = mark.changed_modes;
    });
}

pub(crate) fn is_deferred(constraint: &str, initially_deferred: bool) -> bool {
    FRAMES.with(|frames| {
        frames.try_borrow().ok().is_some_and(|frames| {
            frames
                .last()
                .is_some_and(|frame| frame.modes.deferred(constraint, initially_deferred))
        })
    })
}

pub(crate) fn defer(check: PendingCheck) -> SqlResult<()> {
    FRAMES.with(|frames| {
        let Ok(mut frames) = frames.try_borrow_mut() else {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a deferred constraint check could not be recorded",
            ));
        };
        let Some(frame) = frames.last_mut() else {
            return Err(SqlError::new(
                SqlState::INTERNAL_ERROR,
                "a deferred constraint check outside a statement",
            ));
        };
        if frame.statement.pending.len() >= MAX_PENDING {
            return Err(too_many());
        }
        frame.statement.pending.push(check);
        Ok(())
    })
}

/// Leaves the conflict of the row stored under `row_key` for later when `index` backs a deferrable
/// constraint: for the end of the transaction while the constraint is deferred, else for the end of
/// the running statement. `false` when nothing would look at it again, so it counts at once.
pub(crate) fn postponed(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
    row_key: &[u8],
) -> SqlResult<bool> {
    if index.is_immediate() {
        return Ok(false);
    }
    let constraint = constraint_named(reader, table, index)?;
    let deferred = is_deferred(&constraint, index.computed.deferral == Deferral::InitiallyDeferred);
    let check = PendingCheck::Unique {
        table: table.name.clone(),
        index: index.id,
        constraint,
        row_key: row_key.to_vec(),
    };
    if deferred {
        defer(check)?;
        return Ok(true);
    }
    crate::triggers::queue_check(check)
}

/// The name `SET CONSTRAINTS` knows the constraint of `index` by: that of the partitioned table the
/// index came from, or its own.
fn constraint_named(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    index: &IndexDefinition,
) -> SqlResult<String> {
    let mut tables = crate::execute::TableCache::default();
    let catalog = crate::partitions::catalog(reader, &mut tables)?;
    let mut place = (table.name.clone(), index.id);
    while let Some((parent, parent_index)) = catalog.parent_index_of(&place.0, place.1) {
        place = (parent.to_owned(), parent_index);
    }
    if place.0 == table.name {
        return Ok(index.name.clone());
    }
    Ok(tables
        .table(reader, &place.0)?
        .and_then(|parent| parent.indexes.iter().find(|known| known.id == place.1).map(|known| known.name.clone()))
        .unwrap_or_else(|| index.name.clone()))
}

/// Refuses more work than a statement or transaction may leave for its end.
pub(crate) fn check_room(waiting: usize) -> SqlResult<()> {
    if waiting >= MAX_PENDING { Err(too_many()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::{DeferralModes, DeferredState, PendingCheck};
    use crate::types::Value;

    #[test]
    fn named_settings_override_all_which_overrides_the_declaration() {
        let mut modes = DeferralModes::default();
        assert!(modes.deferred("fk", true));
        assert!(!modes.deferred("fk", false));
        modes.set(None, true);
        assert!(modes.deferred("fk", false));
        modes.set(Some(&["fk".to_owned()]), false);
        assert!(!modes.deferred("fk", true));
        assert!(modes.deferred("other", false));
        modes.set(None, false);
        assert!(!modes.deferred("fk", true));
    }

    #[test]
    fn checks_are_taken_by_constraint() {
        let mut state = DeferredState::default();
        let check = |name: &str| PendingCheck::ParentOfChild {
            child: "c".into(),
            constraint: name.into(),
            values: vec![Value::Integer(1)],
        };
        state.add(vec![check("a"), check("b"), check("a")]).unwrap();
        let taken = state.take_for(Some(&["a".to_owned()]));
        assert_eq!(taken.len(), 2);
        assert_eq!(state.pending, vec![check("b")]);
        assert_eq!(state.take_for(None).len(), 1);
        assert!(state.pending.is_empty());
    }
}
