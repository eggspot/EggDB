use crate::ast::{Expr, ExprKind, Literal};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::native_tables::{NativeModule, NativeTable};
use crate::types::Value;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// A scalar function the embedding program supplies: it gets the call's argument values and
/// answers a value, or a message that fails the statement.
pub type NativeFunction = Arc<dyn Fn(&[Value]) -> Result<Value, String> + Send + Sync>;

/// One group's run of an aggregate the program supplies: `step` sees each input row's argument
/// values in turn, then `finish` answers the group's value, or a message that fails the
/// statement.
pub trait NativeAggregateState {
    /// Takes one input row's argument values.
    ///
    /// # Errors
    /// A message that fails the statement.
    fn step(&mut self, arguments: &[Value]) -> Result<(), String>;

    /// Whether [`NativeAggregateState::current`] and [`NativeAggregateState::remove`] work, so a
    /// window's frame can move without starting over.
    fn moves(&self) -> bool {
        false
    }

    /// Takes a row stepped before out again, the oldest first.
    ///
    /// # Errors
    /// A message that fails the statement.
    fn remove(&mut self, _arguments: &[Value]) -> Result<(), String> {
        Err("the aggregate cannot take rows out".to_owned())
    }

    /// The value of the rows stepped so far, with more to come.
    ///
    /// # Errors
    /// A message that fails the statement.
    fn current(&mut self) -> Result<Value, String> {
        Err("the aggregate has no value before its end".to_owned())
    }

    /// Answers the group's value once every row has been stepped.
    ///
    /// # Errors
    /// A message that fails the statement.
    fn finish(self: Box<Self>) -> Result<Value, String>;
}

/// An aggregate the embedding program supplies: each call starts a fresh state for one group.
pub type NativeAggregate = Arc<dyn Fn() -> Box<dyn NativeAggregateState> + Send + Sync>;

/// A collating sequence the program supplies: how two texts order.
pub type NativeCollation = Arc<dyn Fn(&str, &str) -> Ordering + Send + Sync>;

type Overloads<T> = HashMap<String, Vec<(Option<usize>, T)>>;

/// The functions and aggregates a program defined for its connection, by lower-case name and
/// argument count (`None` for any count). One defined for an exact count wins over one for any
/// count, and both win over EggDB's built-in function of the same name, as
/// `sqlite3_create_function`'s do. A scalar function and an aggregate never share a name and
/// count: defining one replaces the other.
#[derive(Clone, Default)]
pub struct NativeFunctions {
    functions: Overloads<NativeFunction>,
    aggregates: Overloads<NativeAggregate>,
    collations: Vec<(String, Option<NativeCollation>)>,
    modules: HashMap<String, Arc<dyn NativeModule>>,
    tables: Arc<Mutex<HashMap<String, Arc<dyn NativeTable>>>>,
}

pub(crate) const AGGREGATE_ARGUMENTS: &str = "native_aggregate_arguments";

fn put<T>(overloads: &mut Overloads<T>, name: String, arguments: Option<usize>, item: T) {
    let entries = overloads.entry(name).or_default();
    entries.retain(|(count, _)| *count != arguments);
    entries.push((arguments, item));
}

fn take<T>(overloads: &mut Overloads<T>, name: &str, arguments: Option<usize>) -> bool {
    let Some(entries) = overloads.get_mut(name) else {
        return false;
    };
    let before = entries.len();
    entries.retain(|(count, _)| *count != arguments);
    let removed = entries.len() != before;
    if entries.is_empty() {
        overloads.remove(name);
    }
    removed
}

fn best<'a, T>(overloads: &'a Overloads<T>, name: &str, arguments: usize) -> Option<&'a T> {
    let entries = overloads.get(name)?;
    entries
        .iter()
        .find(|(count, _)| *count == Some(arguments))
        .or_else(|| entries.iter().find(|(count, _)| count.is_none()))
        .map(|(_, item)| item)
}

impl std::fmt::Debug for NativeFunctions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeFunctions")
            .field("names", &self.functions.keys().collect::<Vec<_>>())
            .field("aggregates", &self.aggregates.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl NativeFunctions {
    /// Defines `name` for `arguments` arguments (`None` for any number), replacing an earlier
    /// definition for the same name and count.
    pub fn define(&mut self, name: &str, arguments: Option<usize>, function: NativeFunction) {
        let lowered = name.to_lowercase();
        take(&mut self.aggregates, &lowered, arguments);
        put(&mut self.functions, lowered, arguments, function);
    }

    /// Defines the aggregate `name` for `arguments` arguments (`None` for any number),
    /// replacing an earlier function or aggregate for the same name and count.
    pub fn define_aggregate(
        &mut self,
        name: &str,
        arguments: Option<usize>,
        aggregate: NativeAggregate,
    ) {
        let lowered = name.to_lowercase();
        take(&mut self.functions, &lowered, arguments);
        put(&mut self.aggregates, lowered, arguments, aggregate);
    }

    /// Removes the function or aggregate `name` defined for `arguments`; whether there was one.
    pub fn remove(&mut self, name: &str, arguments: Option<usize>) -> bool {
        let lowered = name.to_lowercase();
        let function = take(&mut self.functions, &lowered, arguments);
        let aggregate = take(&mut self.aggregates, &lowered, arguments);
        function || aggregate
    }

    /// Defines the collating sequence `name`, replacing an earlier one of that name.
    pub fn define_collation(&mut self, name: &str, collation: NativeCollation) {
        let lowered = name.to_lowercase();
        match self
            .collations
            .iter_mut()
            .find(|(known, _)| *known == lowered)
        {
            Some((_, slot)) => *slot = Some(collation),
            None => self.collations.push((lowered, Some(collation))),
        }
    }

    /// Removes the collating sequence `name`; whether there was one.
    pub fn remove_collation(&mut self, name: &str) -> bool {
        let lowered = name.to_lowercase();
        self.collations
            .iter_mut()
            .find(|(known, _)| *known == lowered)
            .is_some_and(|(_, slot)| slot.take().is_some())
    }

    /// Defines the module `name`, whose tables `CREATE VIRTUAL TABLE ... USING name` makes.
    pub fn define_module(&mut self, name: &str, module: Arc<dyn NativeModule>) {
        self.modules.insert(name.to_ascii_lowercase(), module);
    }

    /// Removes the module `name`; whether there was one. Tables open already stay so.
    pub fn remove_module(&mut self, name: &str) -> bool {
        self.modules.remove(&name.to_ascii_lowercase()).is_some()
    }

    /// Closes the table `name`, so its next use opens it again.
    pub fn forget_open_table(&self, name: &str) {
        self.tables
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }

    /// The names of the modules.
    pub fn module_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.modules.keys().cloned().collect();
        names.sort();
        names
    }

    /// The names of the collating sequences, in the order they were defined.
    pub fn collation_names(&self) -> impl Iterator<Item = &str> {
        self.collations
            .iter()
            .filter(|(_, slot)| slot.is_some())
            .map(|(name, _)| name.as_str())
    }

    /// The names of the functions and aggregates, each with its argument count.
    pub fn function_names(&self) -> Vec<(String, Option<usize>)> {
        let functions = self.functions.iter().flat_map(|(name, entries)| {
            entries.iter().map(move |(count, _)| (name.clone(), *count))
        });
        let aggregates = self.aggregates.iter().flat_map(|(name, entries)| {
            entries.iter().map(move |(count, _)| (name.clone(), *count))
        });
        let mut names: Vec<(String, Option<usize>)> = functions.chain(aggregates).collect();
        names.sort();
        names
    }

    /// Whether nothing is defined.
    pub fn is_empty(&self) -> bool {
        self.functions.is_empty()
            && self.aggregates.is_empty()
            && self.collations.is_empty()
            && self.modules.is_empty()
    }
}

thread_local! {
    static ACTIVE: RefCell<Vec<Arc<NativeFunctions>>> = const { RefCell::new(Vec::new()) };
}

struct Active;

impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.with(|active| {
            active.borrow_mut().pop();
        });
        REPRESENTATIVES.with(|known| known.borrow_mut().clear());
    }
}

/// Runs `body` with `functions` callable from the SQL it runs on this thread.
pub fn with_native_functions<T>(functions: &Arc<NativeFunctions>, body: impl FnOnce() -> T) -> T {
    if functions.is_empty() {
        return body();
    }
    ACTIVE.with(|active| active.borrow_mut().push(Arc::clone(functions)));
    let _active = Active;
    body()
}

static COLLATION_NAMES: RwLock<Vec<&'static str>> = RwLock::new(Vec::new());

thread_local! {
    static READS_A_SCHEMA: Cell<bool> = const { Cell::new(false) };
    static MISSING_COLLATION: Cell<Option<u16>> = const { Cell::new(None) };
}

/// The number this process knows a collating sequence of an application by, the same for every
/// connection; `None` once there are too many.
fn collation_number(name: &str) -> Option<u16> {
    let place = |names: &[&'static str]| names.iter().position(|known| *known == name);
    let known = place(
        &COLLATION_NAMES
            .read()
            .unwrap_or_else(PoisonError::into_inner),
    );
    let at = match known {
        Some(at) => at,
        None => {
            let mut names = COLLATION_NAMES
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            place(&names).unwrap_or_else(|| {
                if names.len() < usize::from(u16::MAX) {
                    names.push(Box::leak(name.to_owned().into_boxed_str()));
                }
                names.len() - 1
            })
        }
    };
    let number = u16::try_from(at).ok()?;
    (collation_name(number) == name).then_some(number)
}

/// The name, in lower case, of the collating sequence with this number.
pub(crate) fn collation_name(number: u16) -> &'static str {
    COLLATION_NAMES
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(usize::from(number))
        .copied()
        .unwrap_or_default()
}

/// The number of a collating sequence a stored schema names, whether the program has defined it
/// yet or not.
pub(crate) fn stored_collation(name: &str) -> Option<u16> {
    collation_number(name)
}

/// Whether the tables of a file are being read, whose keys are known to differ.
pub(crate) fn reads_a_schema() -> bool {
    READS_A_SCHEMA.get()
}

/// Runs `body`, which makes and fills the tables of a file, taking the names of collating
/// sequences the program may define later.
pub(crate) fn while_reading_a_schema<T>(body: impl FnOnce() -> T) -> T {
    let before = READS_A_SCHEMA.replace(true);
    let answer = body();
    READS_A_SCHEMA.set(before);
    answer
}

/// Forgets a collating sequence an earlier statement missed.
pub(crate) fn forget_missing_collation() {
    MISSING_COLLATION.set(None);
}

/// Fails when a comparison needed a collating sequence the program has not defined.
pub(crate) fn check_missing_collation() -> SqlResult<()> {
    match MISSING_COLLATION.take() {
        None => Ok(()),
        Some(number) => Err(SqlError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("no such collation sequence: {}", collation_name(number)),
        )
        .with_sqlite_code(1)),
    }
}

fn active_collation(number: u16) -> Option<NativeCollation> {
    let name = collation_name(number);
    let found = ACTIVE.with(|active| {
        let active = active.borrow();
        active
            .last()?
            .collations
            .iter()
            .find(|(known, _)| known == name)?
            .1
            .clone()
    });
    if found.is_none() {
        MISSING_COLLATION.set(Some(number));
    }
    found
}

/// The number of the collating sequence `name` (in lower case), when the program defined it.
pub(crate) fn collation_place(name: &str) -> Option<u16> {
    let is_defined = ACTIVE.with(|active| {
        active.borrow().last().is_some_and(|functions| {
            functions
                .collations
                .iter()
                .any(|(known, slot)| known == name && slot.is_some())
        })
    });
    (is_defined || READS_A_SCHEMA.get())
        .then(|| collation_number(name))
        .flatten()
}

/// Whether the program defined a module of its own called `name` (in lower case).
pub(crate) fn replaces_module(name: &str) -> bool {
    ACTIVE.with(|active| {
        active
            .borrow()
            .last()
            .is_some_and(|functions| functions.modules.contains_key(name))
    })
}

/// The module `name` (in lower case): the program's, or one every connection has.
pub(crate) fn module(name: &str) -> Option<Arc<dyn NativeModule>> {
    ACTIVE
        .with(|active| active.borrow().last()?.modules.get(name).cloned())
        .or_else(|| crate::native_tables::built_in(name))
}

fn active_tables() -> Option<Arc<Mutex<HashMap<String, Arc<dyn NativeTable>>>>> {
    ACTIVE.with(|active| {
        active
            .borrow()
            .last()
            .map(|functions| Arc::clone(&functions.tables))
    })
}

/// The program's table `name`, when this connection opened it already.
pub(crate) fn opened_table(name: &str) -> Option<Arc<dyn NativeTable>> {
    let tables = active_tables()?;
    let tables = tables.lock().unwrap_or_else(PoisonError::into_inner);
    tables.get(name).cloned()
}

pub(crate) fn keep_table(name: &str, table: &Arc<dyn NativeTable>) {
    if let Some(tables) = active_tables() {
        let mut tables = tables.lock().unwrap_or_else(PoisonError::into_inner);
        tables.insert(name.to_owned(), Arc::clone(table));
    }
}

pub(crate) fn forget_table(name: &str) {
    if let Some(tables) = active_tables() {
        tables
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }
}

/// The names of the collating sequences the program defined for the running statement.
pub(crate) fn collation_names() -> Vec<String> {
    ACTIVE.with(|active| {
        active.borrow().last().map_or_else(Vec::new, |functions| {
            functions.collation_names().map(str::to_owned).collect()
        })
    })
}

/// The functions the program defined for the running statement, with their argument counts.
pub(crate) fn function_names() -> Vec<(String, Option<usize>)> {
    ACTIVE.with(|active| {
        active
            .borrow()
            .last()
            .map_or_else(Vec::new, |functions| functions.function_names())
    })
}

/// How the program's collating sequence at `place` orders two texts; byte by byte when it was
/// removed meanwhile.
pub(crate) fn compare_collated(place: u16, left: &str, right: &str) -> Ordering {
    match active_collation(place) {
        Some(collation) => collation(left, right),
        None => left.as_bytes().cmp(right.as_bytes()),
    }
}

thread_local! {
    static REPRESENTATIVES: RefCell<HashMap<u16, Vec<String>>> = RefCell::new(HashMap::new());
}

/// The same bytes for every text the collating sequence at `place` holds equal: the first of
/// them seen on this thread since the statement began.
pub(crate) fn collation_key(place: u16, text: &str) -> Vec<u8> {
    let Some(collation) = active_collation(place) else {
        return text.as_bytes().to_vec();
    };
    REPRESENTATIVES.with(|known| {
        let mut known = known.borrow_mut();
        let texts = known.entry(place).or_default();
        match texts.binary_search_by(|seen| collation(seen, text)) {
            Ok(at) => texts[at].as_bytes().to_vec(),
            Err(at) => {
                texts.insert(at, text.to_owned());
                text.as_bytes().to_vec()
            }
        }
    })
}

fn failed(message: String) -> SqlError {
    SqlError::new(SqlState::EXTERNAL_ROUTINE_EXCEPTION, message).with_sqlite_code(1)
}

pub(crate) fn call(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let function = ACTIVE.with(|active| {
        active
            .borrow()
            .last()
            .and_then(|functions| best(&functions.functions, name, values.len()).cloned())
    })?;
    Some(function(values).map_err(failed))
}

fn active_aggregate(name: &str, arguments: usize) -> Option<NativeAggregate> {
    let lowered = name.to_lowercase();
    ACTIVE.with(|active| {
        active
            .borrow()
            .last()
            .and_then(|functions| best(&functions.aggregates, &lowered, arguments).cloned())
    })
}

pub(crate) fn aggregate_defined(name: &str) -> bool {
    let lowered = name.to_lowercase();
    ACTIVE.with(|active| {
        active
            .borrow()
            .last()
            .is_some_and(|functions| functions.aggregates.contains_key(&lowered))
    })
}

pub(crate) fn aggregate_call(name: String, inputs: Vec<Expr>, position: usize) -> Expr {
    let mut arguments = Vec::with_capacity(inputs.len() + 1);
    arguments.push(Expr {
        kind: ExprKind::Literal(Literal::String(name)),
        position,
    });
    arguments.extend(inputs);
    Expr {
        kind: ExprKind::Function {
            name: AGGREGATE_ARGUMENTS.to_owned(),
            arguments,
        },
        position,
    }
}

pub(crate) fn aggregate_parts(argument: &Expr) -> Option<(&str, &[Expr])> {
    let ExprKind::Function { name, arguments } = &argument.kind else {
        return None;
    };
    if name != AGGREGATE_ARGUMENTS {
        return None;
    }
    let [called, inputs @ ..] = arguments.as_slice() else {
        return None;
    };
    let ExprKind::Literal(Literal::String(called)) = &called.kind else {
        return None;
    };
    Some((called.as_str(), inputs))
}

/// A program's aggregate over the frames of a window.
pub(crate) struct NativeFrames {
    aggregate: NativeAggregate,
    state: Box<dyn NativeAggregateState>,
}

impl NativeFrames {
    pub(crate) fn of(name: &str, width: usize) -> SqlResult<Self> {
        let aggregate = active_aggregate(name, width).ok_or_else(|| {
            SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("wrong number of arguments to function {name}()"),
            )
            .with_sqlite_code(1)
        })?;
        let state = aggregate();
        Ok(Self { aggregate, state })
    }

    pub(crate) fn moves(&self) -> bool {
        self.state.moves()
    }

    pub(crate) fn reset(&mut self) {
        self.state = (self.aggregate)();
    }

    pub(crate) fn add(&mut self, inputs: &[Value]) -> SqlResult<()> {
        self.state.step(inputs).map_err(failed)
    }

    pub(crate) fn remove(&mut self, inputs: &[Value]) -> SqlResult<()> {
        self.state.remove(inputs).map_err(failed)
    }

    /// The frame's value; an aggregate that only has one at its end is ended and starts over.
    pub(crate) fn value(&mut self) -> SqlResult<Value> {
        if self.state.moves() {
            return self.state.current().map_err(failed);
        }
        let ended = std::mem::replace(&mut self.state, (self.aggregate)());
        ended.finish().map_err(failed)
    }
}

pub(crate) fn finish_aggregate(name: &str, width: usize, rows: &[Vec<Value>]) -> SqlResult<Value> {
    let Some(aggregate) = active_aggregate(name, width) else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("aggregate {name} with {width} arguments is no longer defined"),
        )
        .with_sqlite_code(1));
    };
    let mut state = aggregate();
    for row in rows {
        state.step(row).map_err(failed)?;
    }
    state.finish().map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn constant(answer: i32) -> NativeFunction {
        Arc::new(move |_| Ok(Value::Integer(answer)))
    }

    #[test]
    fn an_exact_count_wins_over_any_count_and_names_ignore_case() {
        let mut functions = NativeFunctions::default();
        functions.define("Twice", None, constant(1));
        functions.define("twice", Some(2), constant(2));
        let functions = Arc::new(functions);
        with_native_functions(&functions, || {
            let two = [Value::Null, Value::Null];
            assert_eq!(
                call("twice", &two).map(Result::ok),
                Some(Some(Value::Integer(2)))
            );
            assert_eq!(
                call("twice", &[]).map(Result::ok),
                Some(Some(Value::Integer(1)))
            );
            assert!(call("other", &[]).is_none());
        });
        assert!(call("twice", &[]).is_none());
    }

    #[test]
    fn a_collation_the_program_defines_orders_texts_and_names_equal_ones() {
        let mut functions = NativeFunctions::default();
        functions.define_collation(
            "Length",
            Arc::new(|left, right| left.len().cmp(&right.len())),
        );
        assert_eq!(functions.collation_names().collect::<Vec<_>>(), ["length"]);
        let shared = Arc::new(functions.clone());
        with_native_functions(&shared, || {
            let place = collation_place("length").unwrap();
            assert_eq!(compare_collated(place, "abc", "xy"), Ordering::Greater);
            assert_eq!(collation_key(place, "abc"), collation_key(place, "xyz"));
            assert_ne!(collation_key(place, "ab"), collation_key(place, "xyz"));
        });
        assert_eq!(collation_place("length"), None);
        assert!(functions.remove_collation("LENGTH"));
        assert!(!functions.remove_collation("length"));
    }

    #[test]
    fn a_failing_function_fails_the_statement_and_removal_forgets_it() {
        let mut functions = NativeFunctions::default();
        functions.define("boom", Some(0), Arc::new(|_| Err("no".to_owned())));
        let shared = Arc::new(functions.clone());
        with_native_functions(&shared, || {
            assert!(matches!(call("boom", &[]), Some(Err(_))));
        });
        assert!(functions.remove("BOOM", Some(0)));
        assert!(functions.is_empty());
        assert!(!functions.remove("boom", Some(0)));
    }

    struct Total(i64);

    impl NativeAggregateState for Total {
        fn step(&mut self, arguments: &[Value]) -> Result<(), String> {
            match arguments {
                [Value::Integer(value)] => {
                    self.0 += i64::from(*value);
                    Ok(())
                }
                _ => Err("total takes integers".to_owned()),
            }
        }

        fn finish(self: Box<Self>) -> Result<Value, String> {
            Ok(Value::BigInt(self.0))
        }
    }

    fn total() -> NativeAggregate {
        Arc::new(|| Box::new(Total(0)) as Box<dyn NativeAggregateState>)
    }

    #[test]
    fn an_aggregate_steps_every_row_and_replaces_a_function_of_its_name() {
        let mut functions = NativeFunctions::default();
        functions.define("total", Some(1), constant(7));
        functions.define_aggregate("Total", Some(1), total());
        let shared = Arc::new(functions.clone());
        with_native_functions(&shared, || {
            assert!(aggregate_defined("TOTAL"));
            assert!(call("total", &[Value::Null]).is_none());
            let rows = vec![vec![Value::Integer(2)], vec![Value::Integer(5)]];
            assert_eq!(
                finish_aggregate("total", 1, &rows).ok(),
                Some(Value::BigInt(7))
            );
            assert_eq!(
                finish_aggregate("total", 1, &[]).ok(),
                Some(Value::BigInt(0))
            );
            assert!(finish_aggregate("total", 1, &[vec![Value::Null]]).is_err());
            assert!(finish_aggregate("total", 2, &rows).is_err());
        });
        assert!(!aggregate_defined("total"));
        assert!(functions.remove("total", Some(1)));
        assert!(functions.is_empty());
    }

    #[test]
    fn aggregate_parts_find_the_name_and_inputs_again() {
        let input = Expr {
            kind: ExprKind::Literal(Literal::Null),
            position: 3,
        };
        let call = aggregate_call("total".to_owned(), vec![input.clone()], 3);
        let (name, inputs) = aggregate_parts(&call).expect("parts");
        assert_eq!(name, "total");
        assert_eq!(inputs.len(), 1);
        assert!(aggregate_parts(&input).is_none());
    }
}
