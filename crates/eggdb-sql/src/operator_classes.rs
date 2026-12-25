//! Operator classes with a comparison function of the user's own (#360): B-tree indexes kept in
//! that function's order, `UNIQUE` by its equality, `WHERE` conditions answered through the
//! class's operators, and `ORDER BY ... USING` an operator of the class.
//!
//! An index on such a class keeps a label for each distinct value ([`crate::ordered_labels`])
//! beside its entries, under the index's own id with its highest bit set, and an entry holds the
//! label in place of the value. The function runs when a value new to the index is written and
//! when a query looks a constant up; reading, deleting and checking entries find the label by the
//! value alone.

use crate::ast::{Expr, ExprKind, IndexSpec, Literal, Select, SelectItem};
use crate::dialect::Dialect;
use crate::encoding::{
    Column, IndexDefinition, IndexMethod, NULL_IN_KEY, PRESENT, TableDefinition, decode_row,
    encode_column_key, encode_row, index_prefix, prefix_end, table_key,
};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{Evaluator, Scope, check_columns, children};
use crate::execute::TableCache;
use crate::memory::WorkMemory;
use crate::ordered_labels::{LabelledInMemory, LabelledValues, Place, between, place};
use crate::pg_catalog::type_oid;
use crate::pg_objects::{
    StoredOperatorClass, every_operator, every_operator_class, type_named, type_oid_named,
};
use crate::plan::{Access, KeyChoice, Path, Use};
use crate::routines::{ReturnType, RoutineKind, RoutineReturns};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{Conversion, SqlType, Value, convert};
use std::cmp::Ordering;
use std::collections::HashMap;

/// The internal call `ORDER BY x USING op` is until the operator's class is known.
pub(crate) const ORDER_BY_OPERATOR: &str = "*order_by_operator*";
/// The internal call that gives a value its place in the order of a class.
pub(crate) const ORDER_LABEL: &str = "*order_label*";
/// The access method whose classes order values.
pub(crate) const BTREE: &str = "btree";

const LABELS_OF_INDEX: u32 = 0x8000_0000;
const VALUE_BY_LABEL: u8 = 1;
const LABEL_BY_VALUE: u8 = 2;
const WHOLE_VALUE: u8 = 0;
const HASHED_VALUE: u8 = 1;
const LONGEST_WHOLE_VALUE: usize = 64;
const LESS: u16 = 1;
const LESS_OR_EQUAL: u16 = 2;
const EQUAL: u16 = 3;
const GREATER_OR_EQUAL: u16 = 4;
const GREATER: u16 = 5;
const NULLS_BEFORE: u8 = 0;
const NOT_NULL: u8 = 1;
const NULLS_AFTER: u8 = 2;
const AFTER_EVERY_LABEL: u8 = 0xFF;
const FIELD: char = '\u{2}';
const CANDIDATE: char = '\u{1}';
const BUILT_IN_COMPARISONS: [&str; 9] = ["<", "<=", "=", ">=", ">", "~<~", "~<=~", "~>=~", "~>~"];

/// The order one column of an index is kept in: its operator class and the class's comparison
/// function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnOrder {
    pub(crate) class: String,
    pub(crate) function: String,
    /// For an inverted index, the function that gives the parts a condition asks for; `function`
    /// then gives the parts of a value.
    pub(crate) wanted: Option<String>,
}

/// The id the labels of index `index_id` are kept under.
pub(crate) fn labels_id(index_id: u32) -> u32 {
    index_id | LABELS_OF_INDEX
}

/// The index an id in an index key belongs to, whether it is the id of its entries or labels.
pub(crate) fn index_of(id: u32) -> u32 {
    id & !LABELS_OF_INDEX
}

pub(crate) fn is_index_id(id: u32) -> bool {
    id < LABELS_OF_INDEX
}

pub(crate) fn base_name(class: &str) -> &str {
    class.rsplit('.').next().unwrap_or(class)
}

fn compared(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    function: &str,
    left: &Value,
    right: &Value,
) -> SqlResult<Ordering> {
    let values = vec![left.clone(), right.clone()];
    let answer = crate::routines::call_in_row(
        reader,
        tables,
        function,
        &[None, None],
        values,
        &[false, false],
    )?;
    answer.as_integer().map(|sign| sign.cmp(&0)).ok_or_else(|| {
        SqlError::new(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            format!(
                "comparison function {} returned no integer for two values that are not null",
                crate::schemas::base_name(function)
            ),
        )
    })
}

/// One column of an index kept in the order of a user's function.
pub(crate) struct OrderedColumn<'t> {
    prefix: Vec<u8>,
    column: &'t Column,
    function: &'t str,
}

struct StoredLabels<'r> {
    reader: &'r dyn KeyValueRead,
    prefix: Vec<u8>,
    column: &'r Column,
}

impl LabelledValues for StoredLabels<'_> {
    fn at_end(
        &self,
        from: &[u8],
        to: Option<&[u8]>,
        last: bool,
    ) -> SqlResult<Option<(Vec<u8>, Value)>> {
        let start = [self.prefix.as_slice(), from].concat();
        let end = match to {
            Some(to) => [self.prefix.as_slice(), to].concat(),
            None => prefix_end(&self.prefix),
        };
        if start >= end {
            return Ok(None);
        }
        let direction = if last {
            ScanDirection::Backward
        } else {
            ScanDirection::Forward
        };
        let mut found = None;
        self.reader
            .scan(&start, &end, direction, &mut |key, bytes| {
                let value = decode_row(bytes, std::slice::from_ref(self.column))?.pop();
                let label = key.get(self.prefix.len()..).unwrap_or_default().to_vec();
                found = Some((label, value.unwrap_or(Value::Null)));
                Ok(false)
            })?;
        Ok(found)
    }
}

impl<'t> OrderedColumn<'t> {
    /// The column of `index` at `position`, when a user's function orders it.
    pub(crate) fn of(
        table: &'t TableDefinition,
        index: &'t IndexDefinition,
        position: usize,
    ) -> Option<Self> {
        let order = index.own_orders.get(position)?.as_ref()?;
        let column = index.key_column(table, position)?;
        let mut prefix = index_prefix(table.id, labels_id(index.id));
        prefix.push(u8::try_from(position).ok()?);
        Some(Self {
            prefix,
            column,
            function: &order.function,
        })
    }

    fn labels_prefix(&self) -> Vec<u8> {
        let mut prefix = self.prefix.clone();
        prefix.push(VALUE_BY_LABEL);
        prefix
    }

    fn value_key(&self, value: &Value) -> Vec<u8> {
        let mut key = self.prefix.clone();
        key.push(LABEL_BY_VALUE);
        let encoded = encode_row(std::slice::from_ref(value));
        if encoded.len() <= LONGEST_WHOLE_VALUE {
            key.push(WHOLE_VALUE);
            key.extend_from_slice(&encoded);
        } else {
            key.push(HASHED_VALUE);
            key.extend_from_slice(&eggdb_crypto::sha256(&encoded));
        }
        key
    }

    /// The label `value` has in the index, found without calling the function.
    pub(crate) fn known(
        &self,
        reader: &dyn KeyValueRead,
        value: &Value,
    ) -> SqlResult<Option<Vec<u8>>> {
        reader.get(&self.value_key(value))
    }

    fn place(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        value: &Value,
    ) -> SqlResult<Place> {
        if let Some(label) = self.known(reader, value)? {
            return Ok(Place::At(label));
        }
        let labels = StoredLabels {
            reader,
            prefix: self.labels_prefix(),
            column: self.column,
        };
        place(&labels, &mut |other| {
            compared(reader, tables, self.function, value, other)
        })
    }

    /// The label of the values the function finds equal to `value`, when the index has one.
    pub(crate) fn equal(
        &self,
        reader: &dyn KeyValueRead,
        value: &Value,
    ) -> SqlResult<Option<Vec<u8>>> {
        Ok(
            match self.place(reader, &mut TableCache::default(), value)? {
                Place::At(label) => Some(label),
                Place::Between { .. } => None,
            },
        )
    }

    fn record(
        &self,
        writer: &mut dyn KeyValueWrite,
        tables: &mut TableCache,
        value: &Value,
    ) -> SqlResult<()> {
        if self.known(&*writer, value)?.is_some() {
            return Ok(());
        }
        let label = match self.place(&*writer, tables, value)? {
            Place::At(label) => label,
            Place::Between { below, above } => {
                let label = between(below.as_deref(), above.as_deref())?;
                let key = [self.labels_prefix(), label.clone()].concat();
                writer.put(&key, &encode_row(std::slice::from_ref(value)))?;
                label
            }
        };
        writer.put(&self.value_key(value), &label)
    }
}

/// Gives each of a row's `values` that is new to `index` its label.
pub(crate) fn record_labels(
    writer: &mut dyn KeyValueWrite,
    table: &TableDefinition,
    index: &IndexDefinition,
    values: &KeyValues<'_>,
) -> SqlResult<()> {
    if !index.has_own_order() {
        return Ok(());
    }
    let mut tables = TableCache::default();
    for position in 0..index.columns.len() {
        let value = values.at(position);
        if let Some(ordered) = OrderedColumn::of(table, index, position)
            && !value.is_null()
        {
            ordered.record(writer, &mut tables, value)?;
        }
    }
    Ok(())
}

pub(crate) fn push_label(key: &mut Vec<u8>, label: Vec<u8>) {
    encode_column_key(key, &Value::Bytea(label), SqlType::Bytea);
}

pub(crate) fn same_type(left: SqlType, right: SqlType) -> bool {
    type_oid(left) == type_oid(right) || (left.is_string() && right.is_string())
}

/// The order each column of a new index is kept in: that of the operator class it names, or of
/// the user's default class of its type.
pub(crate) fn orders_for(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    spec: &IndexSpec,
    dialect: Dialect,
) -> SqlResult<Vec<Option<OwnOrder>>> {
    if dialect != Dialect::PostgreSql || !spec.computed.operators.is_empty() {
        return Ok(Vec::new());
    }
    if matches!(spec.method, IndexMethod::Gin | IndexMethod::Gist) {
        return crate::extension_indexes::classes_for(reader, table, spec);
    }
    if spec.method != IndexMethod::BTree {
        return Ok(Vec::new());
    }
    let classes: Vec<StoredOperatorClass> = every_operator_class(reader)?
        .into_iter()
        .filter(|class| class.method == BTREE)
        .collect();
    let mut orders = Vec::with_capacity(spec.columns.len());
    for (position, name) in spec.columns.iter().enumerate() {
        let sql_type = match (
            spec.computed.expression_at(position),
            table.column_index(&name.text),
        ) {
            (Some(expression), _) => crate::index_expressions::expression_type(table, expression)?,
            (None, Some(column)) => table.columns[column].sql_type,
            (None, None) => {
                orders.push(None);
                continue;
            }
        };
        let accepts = |class: &StoredOperatorClass| {
            type_named(&class.type_name).is_some_and(|known| same_type(known, sql_type))
        };
        let class = match spec
            .operator_classes
            .get(position)
            .and_then(Option::as_deref)
        {
            Some(wanted) => match classes
                .iter()
                .find(|class| base_name(&class.name) == wanted)
            {
                Some(class) if !accepts(class) => {
                    return Err(SqlError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!(
                            "operator class \"{wanted}\" does not accept data type {}",
                            sql_type.name()
                        ),
                    )
                    .at(name.position));
                }
                Some(class) => Some(class),
                None if wanted.ends_with("_ops") => None,
                None => {
                    return Err(SqlError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("operator class \"{wanted}\" does not exist for access method \"{BTREE}\""),
                    )
                    .at(name.position));
                }
            },
            None => classes.iter().find(|class| class.default && accepts(class)),
        };
        orders.push(class.and_then(|class| {
            Some(OwnOrder {
                class: base_name(&class.name).to_owned(),
                function: class.comparison.clone()?,
                wanted: None,
            })
        }));
    }
    if orders.iter().all(Option::is_none) {
        orders.clear();
    }
    Ok(orders)
}

/// Refuses to change the type of a column that an index keeps in the order of a class made for
/// the old type.
pub(crate) fn refuse_type_change(
    table: &TableDefinition,
    column: usize,
    sql_type: SqlType,
    position: usize,
) -> SqlResult<()> {
    let ordered = table.indexes.iter().find_map(|index| {
        let (at, _) = index
            .plain_columns()
            .find(|&(_, indexed)| indexed == column)?;
        let order = index.own_orders.get(at)?.as_ref()?;
        Some((index, order))
    });
    match ordered {
        Some((index, order)) if !same_type(table.columns[column].sql_type, sql_type) => {
            Err(SqlError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "operator class \"{}\" does not accept data type {}",
                    order.class,
                    sql_type.name()
                ),
            )
            .with_hint(format!("Drop the index \"{}\" first.", index.name))
            .at(position))
        }
        _ => Ok(()),
    }
}

/// What `CREATE OPERATOR CLASS` says about a new class.
pub(crate) struct NewClass<'c> {
    pub(crate) name: &'c str,
    pub(crate) method: &'c str,
    pub(crate) type_name: &'c str,
    pub(crate) default: bool,
    pub(crate) operators: &'c [(u16, String)],
    pub(crate) functions: &'c [(u16, String)],
}

fn missing_function(function: &str, type_name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!(
            "function {}({type_name}, {type_name}) does not exist",
            crate::schemas::base_name(function)
        ),
    )
}

fn check_default(reader: &dyn KeyValueRead, class: &NewClass<'_>) -> SqlResult<()> {
    if !class.default {
        return Ok(());
    }
    let oid = type_oid_named(class.type_name);
    let known = every_operator_class(reader)?
        .into_iter()
        .find(|known| {
            known.default && known.method == class.method && type_oid_named(&known.type_name) == oid
        })
        .map(|known| known.name);
    let built_in = matches!(class.method, BTREE | "hash")
        && type_named(class.type_name)
            .is_some_and(|sql_type| crate::indexes::check_orderable(sql_type, 0).is_ok());
    if known.is_none() && !built_in {
        return Ok(());
    }
    let error = SqlError::new(
        SqlState::DUPLICATE_OBJECT,
        format!(
            "could not make operator class \"{}\" be default for type {}",
            class.name, class.type_name
        ),
    );
    Err(match known {
        Some(known) => error.with_detail(format!(
            "Operator class \"{known}\" already is the default."
        )),
        None => error.with_detail("The type's built-in operator class already is the default."),
    })
}

fn check_operators(reader: &dyn KeyValueRead, class: &NewClass<'_>) -> SqlResult<()> {
    let operators = every_operator(reader)?;
    for (strategy, symbol) in class.operators {
        if !(LESS..=GREATER).contains(strategy) {
            return Err(SqlError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("invalid operator number {strategy}, must be between {LESS} and {GREATER}"),
            ));
        }
        let defined = operators.iter().any(|operator| {
            operator.symbol == *symbol
                && operator.left.as_deref() == Some(class.type_name)
                && operator.right.as_deref() == Some(class.type_name)
        });
        if !defined && !BUILT_IN_COMPARISONS.contains(&symbol.as_str()) {
            return Err(SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!(
                    "operator does not exist: {} {symbol} {}",
                    class.type_name, class.type_name
                ),
            ));
        }
    }
    Ok(())
}

/// Checks a new class and gives the user's comparison function it orders values with; `None` when
/// it keeps the type's own order.
pub(crate) fn comparison_of(
    reader: &dyn KeyValueRead,
    class: &NewClass<'_>,
) -> SqlResult<Option<String>> {
    check_default(reader, class)?;
    if class.method != BTREE {
        return Ok(None);
    }
    check_operators(reader, class)?;
    let Some((_, function)) = class.functions.iter().find(|(number, _)| *number == 1) else {
        return Ok(None);
    };
    let Some(found) = crate::routines::resolve(reader, &mut TableCache::default(), function)?
    else {
        let base = crate::schemas::base_name(function);
        let built_in = (base.starts_with("bt") && base.ends_with("cmp")) || base.ends_with("_cmp");
        return if built_in {
            Ok(None)
        } else {
            Err(missing_function(function, class.type_name))
        };
    };
    let routine = found
        .routines
        .iter()
        .find(|routine| routine.kind == RoutineKind::Function && routine.input_types().len() == 2)
        .ok_or_else(|| missing_function(function, class.type_name))?;
    if routine.returns != RoutineReturns::One(ReturnType::Type(SqlType::Integer)) {
        return Err(SqlError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            "btree comparison functions must return integer",
        ));
    }
    Ok(Some(pinned(&found.name)))
}

pub(crate) fn pinned(function: &str) -> String {
    if crate::schemas::is_qualified(function) {
        function.to_owned()
    } else {
        crate::schemas::written_qualified(crate::schemas::DEFAULT_SCHEMA, function)
    }
}

fn is_function(stored: &str, function: &str) -> bool {
    crate::schemas::normalized(stored) == crate::schemas::normalized(function)
}

/// The classes that order values with the function `name`, whose argument types are `identity`.
pub(crate) fn classes_ordered_by(
    reader: &dyn KeyValueRead,
    name: &str,
    identity: &str,
    overloads: usize,
) -> SqlResult<Vec<StoredOperatorClass>> {
    let mut classes = every_operator_class(reader)?;
    classes.retain(|class| {
        let orders = class
            .comparison
            .as_deref()
            .is_some_and(|function| is_function(function, name))
            && (overloads == 1 || identity == format!("{0}, {0}", class.type_name));
        let gives_parts = class.parts.as_ref().is_some_and(|(of_value, of_query)| {
            is_function(of_value, name) || is_function(of_query, name)
        });
        orders || gives_parts
    });
    Ok(classes)
}

/// The class, if any, that uses the operator `symbol` on two values of a type.
pub(crate) fn class_with_operator(
    reader: &dyn KeyValueRead,
    symbol: &str,
    left: Option<&str>,
    right: Option<&str>,
) -> SqlResult<Option<StoredOperatorClass>> {
    Ok(every_operator_class(reader)?.into_iter().find(|class| {
        left == Some(class.type_name.as_str())
            && right == left
            && class.operators.iter().any(|(_, used)| used == symbol)
    }))
}

/// Drops the indexes kept in the order of the class `name`, or refuses when there are any and
/// `cascade` is off. Gives what was dropped.
pub(crate) fn release_class(
    writer: &mut dyn KeyValueWrite,
    method: &str,
    name: &str,
    cascade: bool,
) -> SqlResult<Vec<String>> {
    let class = base_name(name);
    let uses = |index: &IndexDefinition| {
        index.method.name() == method
            && index
                .own_orders
                .iter()
                .flatten()
                .any(|order| order.class == class)
    };
    let mut dropped = Vec::new();
    for mut table in crate::indexes::every_table(&*writer)? {
        while let Some(position) = table.indexes.iter().position(uses) {
            let index = &table.indexes[position];
            if !cascade || (table.referenced && index.unique) {
                return Err(SqlError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop operator class {class} for access method {method} because other objects depend on it"),
                )
                .with_detail(format!(
                    "index {} depends on operator class {class} for access method {method}",
                    index.name
                ))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
            dropped.push(format!("drop cascades to index {}", index.name));
            crate::indexes::remove_index(writer, &mut table, position)?;
        }
    }
    Ok(dropped)
}

/// Keeps the classes and indexes ordered by the function `from` working once it is named `to`.
pub(crate) fn rename_function(
    writer: &mut dyn KeyValueWrite,
    classes: &[StoredOperatorClass],
    from: &str,
    to: &str,
) -> SqlResult<()> {
    if classes.is_empty() {
        return Ok(());
    }
    let renamed = pinned(to);
    for class in classes {
        crate::pg_objects::rename_class_function(
            writer,
            class,
            &|function| is_function(function, from),
            &renamed,
        )?;
    }
    for mut table in crate::indexes::every_table(&*writer)? {
        let mut changed = false;
        for order in table
            .indexes
            .iter_mut()
            .flat_map(|index| index.own_orders.iter_mut().flatten())
        {
            if is_function(&order.function, from)
                && classes
                    .iter()
                    .any(|class| base_name(&class.name) == order.class)
            {
                order.function.clone_from(&renamed);
                changed = true;
            }
            if order
                .wanted
                .as_deref()
                .is_some_and(|function| is_function(function, from))
            {
                order.wanted = Some(renamed.clone());
                changed = true;
            }
        }
        if changed {
            writer.put(&table_key(&table.name), &table.encode())?;
        }
    }
    Ok(())
}

/// The operators of a class, and how a condition names them.
pub(crate) struct ClassOperators {
    by_symbol: Vec<(u16, String)>,
    by_function: Vec<(u16, String)>,
}

impl ClassOperators {
    pub(crate) fn of(
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        method: &str,
        class: &str,
    ) -> SqlResult<Option<Self>> {
        let Some(found) = every_operator_class(reader)?
            .into_iter()
            .find(|found| found.method == method && base_name(&found.name) == class)
        else {
            return Ok(None);
        };
        let mut known = Self {
            by_symbol: Vec::new(),
            by_function: Vec::new(),
        };
        for operator in every_operator(reader)? {
            let on_type = operator.left.as_deref() == Some(found.type_name.as_str())
                && operator.right == operator.left;
            let Some((strategy, _)) = found
                .operators
                .iter()
                .find(|(_, symbol)| on_type && *symbol == operator.symbol)
            else {
                continue;
            };
            if let Some(routine) = crate::routines::resolve(reader, tables, &operator.function)? {
                known.by_function.push((*strategy, routine.name.clone()));
            }
            known.by_symbol.push((*strategy, operator.symbol));
        }
        Ok(Some(known))
    }

    /// The symbol of the operator with the number `strategy`.
    pub(crate) fn symbol_of(&self, strategy: u16) -> &str {
        self.by_symbol
            .iter()
            .find(|(known, _)| *known == strategy)
            .map_or("", |(_, symbol)| symbol)
    }

    /// The strategy number of the class's operator that `condition` applies, and its operands.
    pub(crate) fn applied<'e>(
        &self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        condition: &'e Expr,
    ) -> SqlResult<Option<(u16, &'e Expr, &'e Expr)>> {
        let ExprKind::Function { name, arguments } = &condition.kind else {
            return Ok(None);
        };
        let strategy_of = |known: &[(u16, String)], wanted: &str| {
            known
                .iter()
                .find(|(_, name)| name == wanted)
                .map(|(strategy, _)| *strategy)
        };
        if name == crate::user_expressions::OPERATOR_CHOICE {
            let [symbol, _, _, left, right] = arguments.as_slice() else {
                return Ok(None);
            };
            return Ok(literal(symbol)
                .and_then(|symbol| strategy_of(&self.by_symbol, symbol))
                .map(|strategy| (strategy, left, right)));
        }
        if name != crate::routines::ROUTINE_CALL {
            return Ok(None);
        }
        let [called, _, left, right] = arguments.as_slice() else {
            return Ok(None);
        };
        let Some(called) = literal(called) else {
            return Ok(None);
        };
        Ok(crate::routines::resolve(reader, tables, called)?
            .and_then(|routine| strategy_of(&self.by_function, &routine.name))
            .map(|strategy| (strategy, left, right)))
    }
}

pub(crate) fn literal(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Literal(Literal::String(text)) => Some(text),
        _ => None,
    }
}

fn mentions_call(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Function { .. } | ExprKind::Subquery(_))
        || children(expr).into_iter().any(mentions_call)
}

pub(crate) fn constant(expr: &Expr, column: &Column) -> Option<Value> {
    if mentions_call(expr) || check_columns(expr, Scope::empty()).is_err() {
        return None;
    }
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: None,
    };
    let value = evaluator.eval(expr, Some(column.sql_type)).ok()?;
    let fits = literal(expr).is_some()
        || value
            .sql_type()
            .is_some_and(|sql_type| same_type(sql_type, column.sql_type));
    if value.is_null() || !fits {
        return None;
    }
    convert(value, column.sql_type, Conversion::Assignment).ok()
}

fn mirrored(strategy: u16) -> u16 {
    LESS + GREATER - strategy
}

fn symbol_of(strategy: u16) -> &'static str {
    match strategy {
        LESS => "<",
        LESS_OR_EQUAL => "<=",
        EQUAL => "=",
        GREATER_OR_EQUAL => ">=",
        _ => ">",
    }
}

fn entries_between(
    prefix: &[u8],
    strategy: u16,
    place: &Place,
) -> SqlResult<Option<(Vec<u8>, Vec<u8>)>> {
    let first = [prefix, &[PRESENT]].concat();
    let past_last = [prefix, &[NULL_IN_KEY]].concat();
    let (label, found) = match place {
        Place::At(label) => (label.clone(), true),
        Place::Between { below, above } => (between(below.as_deref(), above.as_deref())?, false),
    };
    let mut start = prefix.to_vec();
    push_label(&mut start, label);
    let after = if found {
        prefix_end(&start)
    } else {
        start.clone()
    };
    Ok(match strategy {
        LESS => Some((first, start)),
        LESS_OR_EQUAL => Some((first, after)),
        EQUAL if found => Some((start, after)),
        EQUAL => None,
        GREATER_OR_EQUAL => Some((start, past_last)),
        _ => Some((after, past_last)),
    })
}

pub(crate) fn conjuncts<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match &expr.kind {
        ExprKind::And(operands) => operands.iter().for_each(|operand| conjuncts(operand, out)),
        _ => out.push(expr),
    }
}

fn index_access(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    conditions: &[&Expr],
    position: usize,
) -> SqlResult<Option<Access>> {
    let index = &table.indexes[position];
    let (Some(ordered), Some(Some(order))) =
        (OrderedColumn::of(table, index, 0), index.own_orders.first())
    else {
        return Ok(None);
    };
    let mut tables = TableCache::default();
    let Some(operators) = ClassOperators::of(reader, &mut tables, BTREE, &order.class)? else {
        return Ok(None);
    };
    let column = index.columns[0];
    let prefix = index_prefix(table.id, index.id);
    let mut start = [prefix.as_slice(), &[PRESENT]].concat();
    let mut end = [prefix.as_slice(), &[NULL_IN_KEY]].concat();
    let mut answered = Vec::new();
    let mut nothing = false;
    for condition in conditions {
        let Some((strategy, left, right)) = operators.applied(reader, &mut tables, condition)?
        else {
            continue;
        };
        let (strategy, other) = if crate::plan::column_of(left, scope) == Some(column) {
            (strategy, right)
        } else if crate::plan::column_of(right, scope) == Some(column) {
            (mirrored(strategy), left)
        } else {
            continue;
        };
        let Some(value) = constant(other, ordered.column) else {
            continue;
        };
        let place = ordered.place(reader, &mut tables, &value)?;
        answered.push((column, symbol_of(strategy)));
        match entries_between(&prefix, strategy, &place)? {
            Some((from, to)) => {
                start = start.max(from);
                end = end.min(to);
            }
            None => nothing = true,
        }
    }
    if answered.is_empty() {
        return Ok(None);
    }
    let used = if answered.iter().any(|(_, symbol)| *symbol == "=") {
        Use::Equal
    } else {
        Use::Range
    };
    Ok(Some(Access {
        path: Path::Ranges {
            key: KeyChoice::Index(position),
            ranges: if nothing || start >= end {
                Vec::new()
            } else {
                vec![(start, end)]
            },
            backward: false,
        },
        ordered: false,
        ordered_prefix: 0,
        used,
        conditions: answered,
    }))
}

/// `access`, or the read of an index kept in a user's order that answers `filter` when `access`
/// would read the whole table.
pub(crate) fn refined(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    access: Access,
) -> SqlResult<Access> {
    let access = crate::extension_indexes::refined(reader, table, scope, filter, access)?;
    if access.path != Path::Scan || !table.indexes.iter().any(IndexDefinition::has_own_order) {
        return Ok(access);
    }
    if let Some(projection) = crate::index_projection::Projection::of(table, scope, filter) {
        return refined_over(
            reader,
            &projection.table,
            projection.scope(),
            projection.filter(),
            access,
        );
    }
    refined_over(reader, table, scope, filter, access)
}

fn refined_over(
    reader: &dyn KeyValueRead,
    table: &TableDefinition,
    scope: Scope<'_>,
    filter: Option<&Expr>,
    access: Access,
) -> SqlResult<Access> {
    let Some(filter) = filter else {
        return Ok(access);
    };
    let mut conditions = Vec::new();
    conjuncts(filter, &mut conditions);
    let mut best = access;
    for (position, index) in table.indexes.iter().enumerate() {
        if index.building || !index.has_own_order() {
            continue;
        }
        if let Some(found) = index_access(reader, table, scope, &conditions, position)? {
            if found.used == Use::Equal {
                return Ok(found);
            }
            if best.path == Path::Scan {
                best = found;
            }
        }
    }
    Ok(best)
}

/// `ORDER BY expr USING symbol`, kept until the statement is prepared. `nulls` is `first`, `last`
/// or empty, as the statement says.
pub(crate) fn order_by_operator(expr: Expr, symbol: String, nulls: &str) -> Expr {
    let position = expr.position;
    let text = |text: String| Expr {
        kind: ExprKind::Literal(Literal::String(text)),
        position,
    };
    Expr {
        kind: ExprKind::Function {
            name: ORDER_BY_OPERATOR.to_owned(),
            arguments: vec![text(symbol), text(nulls.to_owned()), expr],
        },
        position,
    }
}

/// Puts the select list's expression in place of an output name or position that `ORDER BY ...
/// USING` sorts by.
pub(crate) fn resolve_order_targets(select: &mut Select) -> SqlResult<()> {
    let Select {
        items, order_by, ..
    } = select;
    for item in order_by {
        let ExprKind::Function { name, arguments } = &mut item.expr.kind else {
            continue;
        };
        let Some(target) = arguments.get_mut(2).filter(|_| *name == ORDER_BY_OPERATOR) else {
            continue;
        };
        let output = match &target.kind {
            ExprKind::Column {
                qualifier: None,
                name,
            } => items.iter().find_map(|item| match item {
                SelectItem::Expr {
                    expr,
                    alias: Some(alias),
                } if alias == name => Some(expr.clone()),
                _ => None,
            }),
            ExprKind::Literal(Literal::Integer(number)) => {
                let at = usize::try_from(*number)
                    .ok()
                    .and_then(|number| number.checked_sub(1));
                let before = at.and_then(|at| items.get(..=at));
                match before {
                    Some(before)
                        if before
                            .iter()
                            .any(|item| matches!(item, SelectItem::Wildcard { .. })) =>
                    {
                        return Err(SqlError::not_supported(
                            "ORDER BY a position after * with USING",
                        )
                        .with_hint("Name the column to sort by.")
                        .at(target.position));
                    }
                    Some([.., SelectItem::Expr { expr, .. }]) => Some(expr.clone()),
                    _ => {
                        return Err(SqlError::new(
                            SqlState::INVALID_COLUMN_REFERENCE,
                            format!("ORDER BY position {number} is not in select list"),
                        )
                        .at(target.position));
                    }
                }
            }
            _ => None,
        };
        if let Some(output) = output {
            *target = output;
        }
    }
    Ok(())
}

/// The call that sorts by the operator of an [`ORDER_BY_OPERATOR`] call, whose arguments these
/// are.
pub(crate) fn sort_call(reader: &dyn KeyValueRead, arguments: &[Expr]) -> SqlResult<Expr> {
    let [symbol, nulls, sorted] = arguments else {
        return Err(lost_operator());
    };
    let position = sorted.position;
    let symbol = literal(symbol).ok_or_else(lost_operator)?;
    let mut candidates = Vec::new();
    for class in every_operator_class(reader)? {
        let Some(function) = class
            .comparison
            .as_deref()
            .filter(|_| class.method == BTREE)
        else {
            continue;
        };
        let strategy = class
            .operators
            .iter()
            .find(|(strategy, used)| used == symbol && matches!(*strategy, LESS | GREATER));
        if let Some((strategy, _)) = strategy {
            candidates.push(format!(
                "{}{FIELD}{strategy}{FIELD}{function}",
                type_oid_named(&class.type_name)
            ));
        }
    }
    if candidates.is_empty() {
        let exists = BUILT_IN_COMPARISONS.contains(&symbol)
            || every_operator(reader)?
                .iter()
                .any(|operator| operator.symbol == symbol);
        return Err(if exists {
            SqlError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("operator {symbol} is not a valid ordering operator"),
            )
            .with_hint(
                "Ordering operators must be \"<\" or \">\" members of btree operator families.",
            )
        } else {
            SqlError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("operator does not exist: {symbol}"),
            )
        }
        .at(position));
    }
    let packed = Expr {
        kind: ExprKind::Literal(Literal::String(candidates.join(&CANDIDATE.to_string()))),
        position,
    };
    Ok(Expr {
        kind: ExprKind::Function {
            name: ORDER_LABEL.to_owned(),
            arguments: vec![packed, nulls.clone(), sorted.clone()],
        },
        position,
    })
}

fn lost_operator() -> SqlError {
    SqlError::new(
        SqlState::INTERNAL_ERROR,
        "ORDER BY ... USING lost its operator",
    )
}

pub(crate) fn unresolved_order() -> SqlError {
    SqlError::not_supported(
        "ORDER BY ... USING an operator of your own in this part of a statement",
    )
    .with_hint("Sort in a query around it: SELECT * FROM (...) AS rows ORDER BY x USING operator.")
}

struct Candidate<'c> {
    oid: u32,
    descending: bool,
    function: &'c str,
}

fn unpacked(candidates: &str) -> Vec<Candidate<'_>> {
    candidates
        .split(CANDIDATE)
        .filter_map(|candidate| {
            let mut fields = candidate.splitn(3, FIELD);
            Some(Candidate {
                oid: fields.next()?.parse().ok()?,
                descending: fields.next()? == GREATER.to_string(),
                function: fields.next()?,
            })
        })
        .collect()
}

/// Runs [`ORDER_LABEL`]: bytes that sort as the class orders the values, NULLs included.
pub(crate) fn order_label(evaluator: &Evaluator<'_>, arguments: &[Expr]) -> SqlResult<Value> {
    let [candidates, nulls, sorted] = arguments else {
        return Err(lost_operator());
    };
    let candidates = unpacked(literal(candidates).ok_or_else(lost_operator)?);
    let value = evaluator.eval(sorted, None)?;
    if value.is_null() {
        let first = match literal(nulls) {
            Some("first") => true,
            Some("last") => false,
            _ => candidates
                .first()
                .is_some_and(|candidate| candidate.descending),
        };
        return Ok(Value::Bytea(vec![if first {
            NULLS_BEFORE
        } else {
            NULLS_AFTER
        }]));
    }
    let oid = value.sql_type().map(type_oid);
    let chosen = match candidates.as_slice() {
        [only] => Some(only),
        several => several.iter().find(|candidate| Some(candidate.oid) == oid),
    }
    .ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!(
                "could not identify an ordering operator for type {}",
                value
                    .sql_type()
                    .map_or_else(|| "unknown".to_owned(), SqlType::name)
            ),
        )
    })?;
    let label = evaluator
        .correlation
        .ok_or_else(unresolved_order)?
        .order_label(chosen.function, value)?;
    let mut bytes = Vec::with_capacity(label.len() + 2);
    bytes.push(NOT_NULL);
    if chosen.descending {
        bytes.extend(label.iter().map(|byte| !byte));
        bytes.push(AFTER_EVERY_LABEL);
    } else {
        bytes.extend(label);
    }
    Ok(Value::Bytea(bytes))
}

/// The labels one query gives the values it sorts, by comparison function.
#[derive(Default)]
pub(crate) struct SortLabels {
    by_function: HashMap<String, LabelledInMemory>,
    memory: Option<WorkMemory>,
}

impl SortLabels {
    pub(crate) fn label(
        &mut self,
        reader: &dyn KeyValueRead,
        tables: &mut TableCache,
        function: &str,
        value: Value,
    ) -> SqlResult<Vec<u8>> {
        let labels = self.by_function.entry(function.to_owned()).or_default();
        let encoded = encode_row(std::slice::from_ref(&value));
        if let Some(label) = labels.known(&encoded) {
            return Ok(label.clone());
        }
        let placed = place(labels, &mut |other| {
            compared(reader, tables, function, &value, other)
        })?;
        let label = match placed {
            Place::At(label) => label,
            Place::Between { below, above } => between(below.as_deref(), above.as_deref())?,
        };
        self.memory.get_or_insert_with(WorkMemory::new).charge(
            encoded.len() + 2 * label.len() + WorkMemory::row_bytes(std::slice::from_ref(&value)),
        )?;
        labels.remember(encoded, label.clone(), value);
        Ok(label)
    }
}

#[cfg(test)]
mod tests;
