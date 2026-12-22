use super::{StatementTriggerCall, TriggerDefinition};
use crate::ast::Statement;
use crate::error::SqlResult;
use crate::table_variables::{self, EnteredVariables, TableVariable, TableVariableRules};
use crate::types::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

struct TransitionFrame {
    depth: usize,
    variables: Vec<(String, String)>,
}

/// The transition tables already made for the row triggers of the statement that is firing them:
/// every row's call reads the same ones, so they are made once.
#[derive(Default)]
pub(super) struct PreparedTransitionTables {
    made: Vec<TransitionTables>,
}

#[derive(Clone)]
struct TransitionTables {
    trigger: Arc<TriggerDefinition>,
    old_rows: Arc<Vec<Vec<Value>>>,
    new_rows: Arc<Vec<Vec<Value>>>,
    known: Arc<HashMap<String, TableVariable>>,
    names: Vec<(String, String)>,
}

impl TransitionTables {
    fn serves(&self, call: &StatementTriggerCall) -> bool {
        Arc::ptr_eq(&self.trigger, &call.trigger)
            && Arc::ptr_eq(&self.old_rows, &call.old_rows)
            && Arc::ptr_eq(&self.new_rows, &call.new_rows)
    }
}

impl PreparedTransitionTables {
    fn of(&mut self, call: &StatementTriggerCall, depth: usize) -> TransitionTables {
        if let Some(made) = self.made.iter().find(|made| made.serves(call)) {
            return made.clone();
        }
        let tables = make(call, depth);
        if call.row.is_some() {
            self.made.push(tables.clone());
        }
        tables
    }
}

thread_local! {
    static FRAMES: RefCell<Vec<TransitionFrame>> = const { RefCell::new(Vec::new()) };
}

pub(super) struct EnteredTransitionTables {
    _variables: EnteredVariables,
    height: usize,
}

impl Drop for EnteredTransitionTables {
    fn drop(&mut self) {
        FRAMES.with(|frames| {
            if let Ok(mut frames) = frames.try_borrow_mut() {
                frames.truncate(self.height);
            }
        });
    }
}

fn variable_name(depth: usize, name: &str) -> String {
    format!(
        "{}transition {depth} {name}",
        crate::temp_tables::HIDDEN_COLUMN_MARKER
    )
}

fn make(call: &StatementTriggerCall, depth: usize) -> TransitionTables {
    let trigger = &call.trigger;
    let mut known = (*table_variables::current()).clone();
    let mut names = Vec::with_capacity(2);
    let sources = [
        (&trigger.old_table, &call.old_rows),
        (&trigger.new_table, &call.new_rows),
    ];
    for (name, rows) in sources {
        let Some(name) = name else {
            continue;
        };
        let variable = variable_name(depth, name);
        known.insert(
            variable.clone(),
            TableVariable {
                columns: call.columns.as_ref().clone(),
                rows: rows.as_ref().clone(),
                rules: TableVariableRules::default(),
            },
        );
        names.push((name.clone(), variable));
    }
    TransitionTables {
        trigger: Arc::clone(trigger),
        old_rows: Arc::clone(&call.old_rows),
        new_rows: Arc::clone(&call.new_rows),
        known: Arc::new(known),
        names,
    }
}

pub(super) fn enter(
    call: &StatementTriggerCall,
    prepared: &mut PreparedTransitionTables,
) -> Option<EnteredTransitionTables> {
    if !call.trigger.has_transition_tables() {
        return None;
    }
    let depth = crate::plpgsql::routine_depth() + 1;
    let tables = prepared.of(call, depth);
    let entered = table_variables::enter(&tables.known);
    let variables = tables.names;
    let height = FRAMES.with(|frames| match frames.try_borrow_mut() {
        Ok(mut frames) => {
            let height = frames.len();
            frames.push(TransitionFrame { depth, variables });
            height
        }
        Err(_) => usize::MAX,
    });
    Some(EnteredTransitionTables {
        _variables: entered,
        height,
    })
}

fn visible_variables() -> Vec<(String, String)> {
    let depth = crate::plpgsql::routine_depth();
    FRAMES.with(|frames| {
        frames
            .try_borrow()
            .ok()
            .and_then(|frames| {
                frames
                    .last()
                    .filter(|frame| frame.depth == depth)
                    .map(|frame| frame.variables.clone())
            })
            .unwrap_or_default()
    })
}

pub(crate) fn replace_transition_tables(statement: &mut Statement) -> SqlResult<()> {
    let variables = visible_variables();
    if variables.is_empty() {
        return Ok(());
    }
    crate::with_statement::replace_named_tables(statement, &variables)
}
