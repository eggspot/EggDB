use crate::ast::{
    BinaryOperator, CommonTable, Expr, ExprKind, FromClause, GeneratedTable, Join, JoinCondition,
    Literal, Query, Select, SelectItem, SetExpr, Subquery, SubqueryRows, SubqueryState,
    SubqueryTest, TableFunction, TableReference,
};
use crate::dialect::Dialect;
use crate::encoding::{TableDefinition, encode_row};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::eval::{
    Evaluator, MergedNames, Scope, Source, Sources, and, children, children_mut, compare_truth, or,
};
use crate::execute::{self, TableCache};
use crate::hash_index::SeededIntegerHash;
use crate::join;
use crate::memory::WorkMemory;
use crate::search_cycle::SearchCycle;
use crate::session::{OutputColumn, QueryResult};
use crate::set_operations::{self, Branch};
use crate::store::KeyValueRead;
use crate::temp_tables::{Intermediate, Overlay, TempTableNames, TempTables};
use crate::types::{SqlType, Value, equality_key};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const FIRST_WINDOW_ROWS: u64 = 1024;
const MOST_WINDOW_ROWS: u64 = 1 << 20;
const WINDOWED_FUNCTIONS: [&str; 3] = ["generate_series", "generate_subscripts", "unnest"];

thread_local! {
    static GENERATION_WINDOW: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    static WINDOW_WAS_LAST: Cell<bool> = const { Cell::new(true) };
    static NEEDS_OUTER_ROW: Cell<bool> = const { Cell::new(false) };
}

const HASHED_FROM: usize = 8;
const MEMO_BYTES: usize = 32 << 20;
const MOST_RECURSION_STEPS: usize = 1_000_000;
const MYSQL_MOST_RECURSION_STEPS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Family {
    Exact,
    Float,
    Text,
    Boolean,
    Local,
    Zoned,
    Jsonb,
    Time,
    TimeTz,
    Interval,
    Bytea,
    Uuid,
}

fn family(value: &Value) -> Option<Family> {
    Some(match value {
        Value::SmallInt(_)
        | Value::Integer(_)
        | Value::BigInt(_)
        | Value::Numeric(_)
        | Value::Oid(_)
        | Value::Reg(_) => Family::Exact,
        Value::Real(_) | Value::Double(_) => Family::Float,
        Value::Text(_) | Value::Bpchar(_) => Family::Text,
        Value::Time(_) => Family::Time,
        Value::TimeTz { .. } => Family::TimeTz,
        Value::Interval(_) => Family::Interval,
        Value::Bytea(_) => Family::Bytea,
        Value::Uuid(_) => Family::Uuid,
        Value::Boolean(_) => Family::Boolean,
        Value::Date(_) | Value::Timestamp(_) => Family::Local,
        Value::TimestampTz(_) => Family::Zoned,
        Value::Jsonb(_) => Family::Jsonb,
        Value::Null | Value::Json(_) | Value::Array(_) | Value::Defined(_) => return None,
    })
}

#[derive(Debug)]
pub(crate) struct HashedValues {
    family: Family,
    keys: HashedKeys,
    has_null: bool,
}

#[derive(Debug)]
enum HashedKeys {
    Integers(HashSet<i64, SeededIntegerHash>),
    Encoded(HashSet<Vec<u8>>),
}

fn integer_of(value: &Value) -> Option<i64> {
    match value {
        Value::SmallInt(value) => Some(i64::from(*value)),
        Value::Integer(value) => Some(i64::from(*value)),
        Value::BigInt(value) => Some(*value),
        _ => None,
    }
}

impl HashedValues {
    fn contains(&self, value: &Value) -> Option<bool> {
        match &self.keys {
            HashedKeys::Integers(keys) => integer_of(value).map(|key| keys.contains(&key)),
            HashedKeys::Encoded(keys) => {
                let mut key = Vec::new();
                equality_key(&mut key, value);
                Some(keys.contains(&key))
            }
        }
    }
}

fn hashed(values: &[Value]) -> Option<HashedValues> {
    let mut shared = None;
    let mut has_null = false;
    let mut all_integers = true;
    for value in values {
        if value.is_null() {
            has_null = true;
            continue;
        }
        let found = family(value)?;
        if *shared.get_or_insert(found) != found {
            return None;
        }
        all_integers &= integer_of(value).is_some();
    }
    let present = values.iter().filter(|value| !value.is_null());
    let keys = if all_integers {
        let mut keys =
            HashSet::with_capacity_and_hasher(values.len(), SeededIntegerHash::default());
        keys.extend(present.filter_map(integer_of));
        HashedKeys::Integers(keys)
    } else {
        HashedKeys::Encoded(
            present
                .map(|value| {
                    let mut key = Vec::new();
                    equality_key(&mut key, value);
                    key
                })
                .collect(),
        )
    };
    Some(HashedValues {
        family: shared?,
        keys,
        has_null,
    })
}

impl SubqueryRows {
    fn from_result(result: QueryResult, test: &SubqueryTest) -> SqlResult<Self> {
        let sql_type = result
            .columns
            .as_ref()
            .and_then(|columns| columns.first())
            .and_then(|column| column.sql_type);
        let rows = result.rows.len();
        let values: Vec<Value> = if matches!(test, SubqueryTest::Exists) {
            Vec::new()
        } else if row_operand(test).is_some() {
            result
                .rows
                .into_iter()
                .map(crate::records::anonymous)
                .collect()
        } else {
            result
                .rows
                .into_iter()
                .map(|row| row.into_iter().next().unwrap_or(Value::Null))
                .collect()
        };
        let bytes = WorkMemory::row_bytes(&values);
        let hashing = if values.len() >= HASHED_FROM {
            bytes
        } else {
            0
        };
        Ok(Self {
            sql_type,
            values,
            rows,
            hashed: std::sync::OnceLock::new(),
            _held: crate::memory::HeldMemory::holding(bytes.saturating_add(hashing))?,
        })
    }

    fn bytes(&self) -> usize {
        WorkMemory::row_bytes(&self.values)
    }

    fn member(&self, value: &Value) -> SqlResult<Option<bool>> {
        if self.values.is_empty() {
            return Ok(Some(false));
        }
        if value.is_null() {
            return Ok(None);
        }
        if self.values.len() >= HASHED_FROM
            && let Some(hashed) = self.hashed.get_or_init(|| hashed(&self.values))
            && family(value) == Some(hashed.family)
            && let Some(found) = hashed.contains(value)
        {
            return Ok(if found {
                Some(true)
            } else if hashed.has_null {
                None
            } else {
                Some(false)
            });
        }
        let mut result = Some(false);
        for item in &self.values {
            result = or(result, compare_truth(value, item, "=")?);
            if result == Some(true) {
                break;
            }
        }
        Ok(result)
    }

    fn row_quantified(
        &self,
        fields: &[Value],
        operator: BinaryOperator,
        all: bool,
    ) -> SqlResult<Option<bool>> {
        let mut result = Some(all);
        for item in &self.values {
            let truth = crate::row_values::compare_with_record(fields, item, operator)?;
            result = if all {
                and(result, truth)
            } else {
                or(result, truth)
            };
            if result == Some(!all) {
                break;
            }
        }
        Ok(result)
    }

    fn quantified(
        &self,
        value: &Value,
        operator: BinaryOperator,
        all: bool,
    ) -> SqlResult<Option<bool>> {
        if operator == BinaryOperator::Equal && !all {
            return self.member(value);
        }
        if operator == BinaryOperator::NotEqual && all {
            return Ok(self.member(value)?.map(|found| !found));
        }
        let mut result = Some(all);
        for item in &self.values {
            let truth = compare_truth(value, item, operator.symbol())?;
            result = if all {
                and(result, truth)
            } else {
                or(result, truth)
            };
            if result == Some(!all) {
                break;
            }
        }
        Ok(result)
    }
}

fn internal(message: &str) -> SqlError {
    SqlError::new(SqlState::INTERNAL_ERROR, message.to_owned())
}

fn row_fields(expr: &Expr) -> Option<&[Expr]> {
    crate::row_values::constructor_fields(expr)
}

fn row_operand(test: &SubqueryTest) -> Option<&[Expr]> {
    match test {
        SubqueryTest::In { expr, .. }
        | SubqueryTest::Compare { expr, .. }
        | SubqueryTest::RowCompare { expr, .. } => row_fields(expr),
        SubqueryTest::Scalar | SubqueryTest::Exists | SubqueryTest::Array => None,
    }
}

fn more_than_one_row_in_row(dialect: Dialect) -> SqlError {
    match dialect {
        Dialect::MySql => SqlError::new(
            SqlState::CARDINALITY_VIOLATION,
            "Subquery returns more than 1 row",
        )
        .with_vendor_code(1242),
        _ => SqlError::new(
            SqlState::CARDINALITY_VIOLATION,
            "more than one row returned by a subquery used as an expression",
        ),
    }
}

fn more_than_one_row() -> SqlError {
    SqlError::new(
        SqlState::CARDINALITY_VIOLATION,
        "more than one row returned by a subquery used as an expression",
    )
}

pub(crate) fn evaluate(evaluator: &Evaluator<'_>, subquery: &Subquery) -> SqlResult<Value> {
    let is_grouped = matches!(
        &subquery.state,
        SubqueryState::Correlated {
            grouped: Some(_),
            ..
        }
    );
    if !is_grouped && let Some(aggregate) = subquery.outer_aggregates.first() {
        return Err(SqlError::new(
            SqlState::GROUPING_ERROR,
            "aggregate functions are not allowed in this part of the query around a subquery",
        )
        .at(aggregate.position));
    }
    let rows = match &subquery.state {
        SubqueryState::Rows(rows) => Arc::clone(rows),
        SubqueryState::Correlated {
            template, grouped, ..
        } => {
            let correlation = evaluator.correlation.ok_or_else(|| {
                SqlError::not_supported(
                    "a subquery that refers to the outer query here is not supported yet",
                )
            })?;
            match grouped {
                Some(map) => {
                    let width = map.iter().map(|&(offset, _)| offset + 1).max().unwrap_or(0);
                    let mut row = vec![Value::Null; width];
                    for &(offset, slot) in map.iter() {
                        if let (Some(target), Some(value)) =
                            (row.get_mut(offset), evaluator.row.get(slot))
                        {
                            *target = value.clone();
                        }
                    }
                    correlation.rows(*template, &row)?
                }
                None => correlation.rows(*template, evaluator.row)?,
            }
        }
        SubqueryState::Unprepared => {
            return Err(SqlError::not_supported(
                "a subquery in this part of a statement is not supported yet",
            ));
        }
    };
    let truth = |found: Option<bool>| Ok(found.map_or(Value::Null, Value::Boolean));
    match &subquery.test {
        SubqueryTest::Scalar => {
            if rows.rows > 1 && subquery.dialect != Dialect::Sqlite {
                return Err(more_than_one_row());
            }
            Ok(rows.values.first().cloned().unwrap_or(Value::Null))
        }
        SubqueryTest::Exists => Ok(Value::Boolean(rows.rows > 0)),
        SubqueryTest::Array => crate::arrays::from_rows(rows.values.clone(), rows.sql_type),
        SubqueryTest::In { expr, negated } => {
            if let Some(fields) = row_fields(expr) {
                let values =
                    crate::row_values::evaluate_fields(evaluator, fields, rows.values.first())?;
                let found = rows.row_quantified(&values, BinaryOperator::Equal, false)?;
                return truth(found.map(|found| found != *negated));
            }
            let value = evaluator.eval(expr, rows.sql_type)?;
            truth(rows.member(&value)?.map(|found| found != *negated))
        }
        SubqueryTest::RowCompare { expr, operator } => {
            if rows.rows > 1 {
                return Err(more_than_one_row_in_row(subquery.dialect));
            }
            let Some(record) = rows.values.first() else {
                return Ok(Value::Null);
            };
            let fields = row_fields(expr).unwrap_or_default();
            let values = crate::row_values::evaluate_fields(evaluator, fields, Some(record))?;
            truth(crate::row_values::compare_with_record(
                &values, record, *operator,
            )?)
        }
        SubqueryTest::Compare {
            expr,
            operator,
            all,
        } => {
            if let Some(fields) = row_fields(expr) {
                let values =
                    crate::row_values::evaluate_fields(evaluator, fields, rows.values.first())?;
                return truth(rows.row_quantified(&values, *operator, *all)?);
            }
            let value = evaluator.eval(expr, rows.sql_type)?;
            truth(rows.quantified(&value, *operator, *all)?)
        }
    }
}

pub(crate) fn result_type(subquery: &Subquery) -> Option<SqlType> {
    match &subquery.test {
        SubqueryTest::Scalar => match &subquery.state {
            SubqueryState::Rows(rows) => rows.sql_type,
            SubqueryState::Correlated { sql_type, .. } => *sql_type,
            SubqueryState::Unprepared => None,
        },
        SubqueryTest::Array => match &subquery.state {
            SubqueryState::Rows(rows) => rows.sql_type,
            SubqueryState::Correlated { sql_type, .. } => *sql_type,
            SubqueryState::Unprepared => None,
        }
        .and_then(crate::arrays::ArrayElement::of)
        .map(SqlType::Array),
        _ => Some(SqlType::Boolean),
    }
}

pub(crate) fn first_column_name(query: &Query) -> Option<String> {
    let mut body = &query.body;
    loop {
        match body {
            SetExpr::Select(select) => {
                return match select.items.first()? {
                    SelectItem::Expr {
                        alias: Some(alias), ..
                    } => Some(alias.clone()),
                    SelectItem::Expr { expr, .. } => Some(crate::eval::output_name(expr)),
                    SelectItem::Wildcard { .. } => None,
                };
            }
            SetExpr::Operation(operation) => body = &operation.left,
            SetExpr::Query(inner) => body = &inner.body,
        }
    }
}

/// Stops preparing a query that has to run inside `FROM`, a `WITH` list or a `LATERAL` item once
/// for each row of a query around it: whoever prepares the subquery or item for that row takes
/// the need with [`took_outer_row_need`] and prepares it again for each row's values.
fn needs_outer_row() -> SqlError {
    NEEDS_OUTER_ROW.with(|needed| needed.set(true));
    internal("a query inside a subquery waits for the row of the query around it")
}

fn took_outer_row_need() -> bool {
    NEEDS_OUTER_ROW.with(Cell::take)
}

/// A query around the one being prepared: its columns, the row they have when it is known, and
/// the places of the columns read so far.
#[derive(Clone, Copy)]
struct Outer<'a> {
    scope: Scope<'a>,
    next: Option<&'a Outer<'a>>,
    row: Option<&'a [Value]>,
    read: &'a RefCell<Vec<usize>>,
    /// The aggregates subqueries name that belong to this query. The value of the `n`-th comes
    /// after the query's columns in the row a subquery sees.
    aggregates: &'a RefCell<Vec<Expr>>,
}

impl Outer<'_> {
    fn levels(&self) -> Vec<&Outer<'_>> {
        let mut levels = vec![self];
        while let Some(next) = levels.last().and_then(|level| level.next) {
            levels.push(next);
        }
        levels
    }

    fn read_counts(&self) -> Vec<usize> {
        self.levels()
            .iter()
            .map(|level| level.read.borrow().len())
            .collect()
    }

    /// The columns of rows not known yet that were read after `before` was counted, each with
    /// how many queries out it is.
    fn unknown_reads_since(&self, before: &[usize]) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        for (at, (level, &start)) in self.levels().iter().zip(before).enumerate() {
            if level.row.is_some() {
                continue;
            }
            for &index in level.read.borrow().iter().skip(start) {
                if !found.contains(&(at + 1, index)) {
                    found.push((at + 1, index));
                }
            }
        }
        found
    }
}

struct KeptScope {
    tables: Vec<(String, TableDefinition, usize)>,
    merged: Vec<usize>,
    merged_names: Vec<(String, Vec<usize>)>,
    full_merged: Vec<(String, Expr)>,
    aggregates: Vec<Expr>,
}

impl KeptScope {
    fn of(level: &Outer<'_>) -> Self {
        let scope = level.scope;
        let (merged, merged_names) = match scope {
            Scope::Many(sources) => (
                sources.merged.clone(),
                sources
                    .merged_names
                    .iter()
                    .map(|names| (names.label.to_owned(), names.offsets.clone()))
                    .collect(),
            ),
            _ => (Vec::new(), Vec::new()),
        };
        Self {
            tables: scope
                .sources()
                .iter()
                .map(|source| (source.label.to_owned(), source.table.clone(), source.offset))
                .collect(),
            merged,
            merged_names,
            full_merged: match scope {
                Scope::Many(sources) => sources.full_merged.clone(),
                _ => Vec::new(),
            },
            aggregates: level.aggregates.borrow().clone(),
        }
    }

    fn sources(&self) -> Sources<'_> {
        Sources {
            list: self
                .tables
                .iter()
                .map(|(label, table, offset)| Source {
                    table,
                    label,
                    offset: *offset,
                })
                .collect(),
            merged: self.merged.clone(),
            out_of_reach: Vec::new(),
            star: Vec::new(),
            merged_names: self
                .merged_names
                .iter()
                .map(|(label, offsets)| MergedNames {
                    label,
                    offsets: offsets.clone(),
                })
                .collect(),
            full_merged: self.full_merged.clone(),
        }
    }
}

/// What a correlated subquery that is prepared again for each outer row sees: the columns of the
/// queries around it, nearest first, and the `WITH` queries in reach.
pub(crate) struct Surrounding {
    scopes: Vec<KeptScope>,
    ctes: Vec<(String, String)>,
}

impl Surrounding {
    fn of(outer: &Outer<'_>, ctes: Option<&CteScope<'_>>) -> Self {
        let mut names = Vec::new();
        let mut at = ctes;
        while let Some(scope) = at {
            names.splice(0..0, scope.names.iter().cloned());
            at = scope.parent;
        }
        Self {
            scopes: outer.levels().into_iter().map(KeptScope::of).collect(),
            ctes: names,
        }
    }
}

type KnownRun<'r> = dyn FnMut(Option<&Outer<'_>>) -> SqlResult<QueryResult> + 'r;

/// A query around the one being prepared, whose row is known unless only a plan is wanted.
struct KnownLevel<'k> {
    sources: Sources<'k>,
    row: Option<&'k [Value]>,
    aggregates: RefCell<Vec<Expr>>,
}

fn with_known_rows(
    levels: &[KnownLevel<'_>],
    read: &RefCell<Vec<usize>>,
    next: Option<&Outer<'_>>,
    run: &mut KnownRun<'_>,
) -> SqlResult<QueryResult> {
    let Some((level, nearer)) = levels.split_last() else {
        return run(next);
    };
    let outer = Outer {
        scope: Scope::Many(&level.sources),
        next,
        row: level.row,
        read,
        aggregates: &level.aggregates,
    };
    with_known_rows(nearer, read, Some(&outer), run)
}

pub(crate) struct Template {
    query: Query,
    prepared: Prepared,
    outer: Vec<(usize, usize)>,
    test: SubqueryTest,
    lookup: Option<KeyLookup>,
    surrounding: Option<Surrounding>,
    /// What the subquery sees around it, kept when only its plan is wanted.
    seen_from: Option<Arc<Surrounding>>,
}

struct KeyLookup {
    outer: Vec<usize>,
    families: Vec<Option<Family>>,
    keyed: KeyedRows,
    missing: Arc<SubqueryRows>,
    _held: crate::memory::HeldMemory,
}

enum KeyedRows {
    Existence {
        keys: HashSet<Vec<u8>>,
        found: Arc<SubqueryRows>,
    },
    Groups(HashMap<Vec<u8>, Arc<SubqueryRows>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookupShape {
    Existence,
    Members,
    RowMembers(usize),
    Aggregate,
}

fn lookup_shape(test: &SubqueryTest) -> Option<LookupShape> {
    if let Some(fields) = row_operand(test) {
        return match test {
            SubqueryTest::In { .. }
            | SubqueryTest::Compare {
                operator: BinaryOperator::Equal,
                all: false,
                ..
            }
            | SubqueryTest::Compare {
                operator: BinaryOperator::NotEqual,
                all: true,
                ..
            } => Some(LookupShape::RowMembers(fields.len())),
            _ => None,
        };
    }
    match test {
        SubqueryTest::Exists => Some(LookupShape::Existence),
        SubqueryTest::In { .. }
        | SubqueryTest::Compare {
            operator: BinaryOperator::Equal,
            all: false,
            ..
        }
        | SubqueryTest::Compare {
            operator: BinaryOperator::NotEqual,
            all: true,
            ..
        } => Some(LookupShape::Members),
        SubqueryTest::Scalar => Some(LookupShape::Aggregate),
        SubqueryTest::Compare { .. } | SubqueryTest::Array | SubqueryTest::RowCompare { .. } => {
            None
        }
    }
}

struct KeyQueries {
    keys: Query,
    outer: Vec<usize>,
    empty_group: Option<Query>,
}

impl KeyLookup {
    fn probe(&self, row: &[Value]) -> Option<Arc<SubqueryRows>> {
        let mut key = Vec::new();
        for (&index, family_of_keys) in self.outer.iter().zip(&self.families) {
            let value = row.get(index)?;
            if value.is_null() {
                return Some(Arc::clone(&self.missing));
            }
            match family_of_keys {
                None => return Some(Arc::clone(&self.missing)),
                Some(known) if family(value) != Some(*known) => return None,
                Some(_) => equality_key(&mut key, value),
            }
        }
        Some(match &self.keyed {
            KeyedRows::Existence { keys, found } => Arc::clone(if keys.contains(&key) {
                found
            } else {
                &self.missing
            }),
            KeyedRows::Groups(groups) => Arc::clone(groups.get(&key).unwrap_or(&self.missing)),
        })
    }
}

fn group_rows(sql_type: Option<SqlType>, values: Vec<Value>) -> SqlResult<Arc<SubqueryRows>> {
    let bytes = WorkMemory::row_bytes(&values);
    let hashing = if values.len() >= HASHED_FROM {
        bytes
    } else {
        0
    };
    Ok(Arc::new(SubqueryRows {
        sql_type,
        rows: values.len(),
        values,
        hashed: std::sync::OnceLock::new(),
        _held: crate::memory::HeldMemory::holding(bytes.saturating_add(hashing))?,
    }))
}

fn at_least_one_row(limit: Option<&Expr>) -> bool {
    match limit {
        None => true,
        Some(limit) => matches!(limit.kind, ExprKind::Literal(Literal::Integer(rows)) if rows >= 1),
    }
}

fn columns_only_in_aggregates(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Aggregate { .. } => true,
        ExprKind::Column { .. } => false,
        _ => children(expr).into_iter().all(columns_only_in_aggregates),
    }
}

fn single_item(select: &Select, shape: LookupShape) -> Option<&Expr> {
    let [SelectItem::Expr { expr, .. }] = select.items.as_slice() else {
        return None;
    };
    let plain = !mentions_outer(expr)
        && !mentions_subquery(expr)
        && select.order_by.is_empty()
        && !crate::set_returning::select_needs_expansion(select);
    let fits = match shape {
        LookupShape::Existence | LookupShape::RowMembers(_) => false,
        LookupShape::Members => true,
        LookupShape::Aggregate => !select.removes_duplicates() && columns_only_in_aggregates(expr),
    };
    (plain && fits).then_some(expr)
}

fn plain_row_items(select: &Select, width: usize) -> Option<Vec<&Expr>> {
    if select.items.len() != width
        || !select.order_by.is_empty()
        || crate::set_returning::select_needs_expansion(select)
    {
        return None;
    }
    select
        .items
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } if !mentions_outer(expr) && !mentions_subquery(expr) => {
                Some(expr)
            }
            _ => None,
        })
        .collect()
}

fn existence(rows: usize) -> SqlResult<Arc<SubqueryRows>> {
    Ok(Arc::new(SubqueryRows {
        sql_type: None,
        values: Vec::new(),
        rows,
        hashed: std::sync::OnceLock::new(),
        _held: crate::memory::HeldMemory::holding(0)?,
    }))
}

fn split_and(expr: Expr) -> Vec<Expr> {
    match expr.kind {
        ExprKind::And(parts) => parts,
        kind => vec![Expr {
            kind,
            position: expr.position,
        }],
    }
}

fn mentions_outer(expr: &Expr) -> bool {
    let mut found = Vec::new();
    collect_outer(expr, &mut found);
    !found.is_empty()
}

fn key_query(query: &Query, shape: LookupShape) -> Option<KeyQueries> {
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    let limits_kept = match shape {
        LookupShape::Members | LookupShape::RowMembers(_) => {
            query.limit.is_none() && select.limit.is_none()
        }
        LookupShape::Existence | LookupShape::Aggregate => {
            at_least_one_row(query.limit.as_ref()) && at_least_one_row(select.limit.as_ref())
        }
    };
    let item = match shape {
        LookupShape::Existence | LookupShape::RowMembers(_) => None,
        LookupShape::Members | LookupShape::Aggregate => Some(single_item(select, shape)?),
    };
    let row_items = match shape {
        LookupShape::RowMembers(width) => Some(plain_row_items(select, width)?),
        _ => None,
    };
    if !limits_kept
        || !query.with.is_empty()
        || !query.order_by.is_empty()
        || query.offset.is_some()
        || select.offset.is_some()
        || select.source_row_limit.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || crate::aggregate::is_aggregate_query(select) != (shape == LookupShape::Aggregate)
        || select_expressions(select).any(mentions_correlated)
    {
        return None;
    }
    if let Some(from) = &select.from
        && (from
            .joins
            .iter()
            .any(|join| matches!(&join.condition, JoinCondition::On(on) if mentions_outer(on)))
            || std::iter::once(&from.first)
                .chain(from.joins.iter().map(|join| &join.table))
                .any(|table| table.generated.is_some()))
    {
        return None;
    }
    let mut outer = Vec::new();
    let mut items = Vec::new();
    let mut kept = Vec::new();
    for conjunct in split_and(select.filter.clone()?) {
        if !mentions_outer(&conjunct) {
            kept.push(conjunct);
            continue;
        }
        let ExprKind::Binary(BinaryOperator::Equal, left, right) = &conjunct.kind else {
            return None;
        };
        let (inner, index) = match (&left.kind, &right.kind) {
            (
                _,
                ExprKind::OuterColumn {
                    index, depth: 1, ..
                },
            ) if !mentions_outer(left) => (left, *index),
            (
                ExprKind::OuterColumn {
                    index, depth: 1, ..
                },
                _,
            ) if !mentions_outer(right) => (right, *index),
            _ => return None,
        };
        if shape == LookupShape::Aggregate && !matches!(inner.kind, ExprKind::Column { .. }) {
            return None;
        }
        outer.push(index);
        items.push(SelectItem::Expr {
            expr: (**inner).clone(),
            alias: None,
        });
    }
    if outer.is_empty() {
        return None;
    }
    let position = select.filter.as_ref().map_or(0, |filter| filter.position);
    let filter = match kept.len() {
        0 => None,
        1 => kept.pop(),
        _ => Some(Expr {
            kind: ExprKind::And(kept),
            position,
        }),
    };
    let group_by: Vec<Expr> = match shape {
        LookupShape::Aggregate => items
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr { expr, .. } => Some(expr.clone()),
                SelectItem::Wildcard { .. } => None,
            })
            .collect(),
        LookupShape::Existence | LookupShape::Members | LookupShape::RowMembers(_) => Vec::new(),
    };
    let empty_group = match (shape, item) {
        (LookupShape::Aggregate, Some(item)) => Some(Query::of_select(
            Select {
                distinct: false,
                items: vec![SelectItem::Expr {
                    expr: item.clone(),
                    alias: None,
                }],
                from: select.from.clone(),
                filter: Some(Expr {
                    kind: ExprKind::Literal(Literal::Boolean(false)),
                    position,
                }),
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
                source_row_limit: None,
                locking: None,
                grouping_sets: None,
                distinct_on: Vec::new(),
            },
            query.position,
        )),
        _ => None,
    };
    if let Some(item) = item {
        items.push(SelectItem::Expr {
            expr: item.clone(),
            alias: None,
        });
    }
    for expr in row_items.into_iter().flatten() {
        items.push(SelectItem::Expr {
            expr: expr.clone(),
            alias: None,
        });
    }
    let keys = Select {
        distinct: shape != LookupShape::Aggregate,
        items,
        from: select.from.clone(),
        filter,
        group_by,
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: None,
        locking: None,
        grouping_sets: None,
        distinct_on: Vec::new(),
    };
    Some(KeyQueries {
        keys: Query::of_select(keys, query.position),
        outer,
        empty_group,
    })
}

fn build_lookup(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    prepared: &Prepared,
    shape: LookupShape,
    sql_type: Option<SqlType>,
) -> SqlResult<Option<KeyLookup>> {
    match lookup_over_every_inner_row(env, tables, query, prepared, shape, sql_type) {
        Err(error) if fails_only_on_rows_per_row_evaluation_may_skip(&error) => Ok(None),
        built => built,
    }
}

fn fails_only_on_rows_per_row_evaluation_may_skip(error: &SqlError) -> bool {
    let state = error.state();
    state.code().starts_with("22") || state == SqlState::OUT_OF_MEMORY
}

fn lookup_over_every_inner_row(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    prepared: &Prepared,
    shape: LookupShape,
    sql_type: Option<SqlType>,
) -> SqlResult<Option<KeyLookup>> {
    let Some(queries) = key_query(query, shape) else {
        return Ok(None);
    };
    let outer = queries.outer;
    let width = outer.len();
    let result =
        crate::step_times::unmeasured(|| execute_query(env, tables, &queries.keys, prepared))?;
    let mut families: Vec<Option<Family>> = vec![None; width];
    let mut mixed = false;
    let mut keys = HashSet::new();
    let mut grouped: HashMap<Vec<u8>, Vec<Value>> = HashMap::new();
    let mut bytes = 0usize;
    for row in result.rows {
        let Some(key_values) = row.get(..width) else {
            return Ok(None);
        };
        if key_values.iter().any(Value::is_null) {
            continue;
        }
        let mut key = Vec::new();
        for (value, known) in key_values.iter().zip(families.iter_mut()) {
            let found = family(value);
            match known {
                None => *known = found,
                Some(existing) if Some(*existing) != found => mixed = true,
                Some(_) => {}
            }
            equality_key(&mut key, value);
        }
        bytes = bytes.saturating_add(key.len() + 48);
        match shape {
            LookupShape::Existence => {
                keys.insert(key);
            }
            LookupShape::Members | LookupShape::Aggregate => {
                let value = row.into_iter().nth(width).unwrap_or(Value::Null);
                grouped.entry(key).or_default().push(value);
            }
            LookupShape::RowMembers(_) => {
                let fields: Vec<Value> = row.into_iter().skip(width).collect();
                grouped
                    .entry(key)
                    .or_default()
                    .push(crate::records::anonymous(fields));
            }
        }
    }
    let empty = keys.is_empty() && grouped.is_empty();
    if mixed || families.iter().any(Option::is_none) && !empty {
        return Ok(None);
    }
    let held = crate::memory::HeldMemory::holding(bytes)?;
    let (keyed, missing) = match shape {
        LookupShape::Existence => (
            KeyedRows::Existence {
                keys,
                found: existence(1)?,
            },
            existence(0)?,
        ),
        LookupShape::Members | LookupShape::Aggregate | LookupShape::RowMembers(_) => {
            let sql_type = if matches!(shape, LookupShape::RowMembers(_)) {
                None
            } else {
                sql_type
            };
            let mut groups = HashMap::with_capacity(grouped.len());
            for (key, values) in grouped {
                groups.insert(key, group_rows(sql_type, values)?);
            }
            let missing = match &queries.empty_group {
                Some(empty_group) => Arc::new(SubqueryRows::from_result(
                    crate::step_times::unmeasured(|| {
                        execute_query(env, tables, empty_group, prepared)
                    })?,
                    &SubqueryTest::Scalar,
                )?),
                None => group_rows(sql_type, Vec::new())?,
            };
            (KeyedRows::Groups(groups), missing)
        }
    };
    Ok(Some(KeyLookup {
        outer,
        families,
        keyed,
        missing,
        _held: held,
    }))
}

pub(crate) struct Prepared {
    temp: TempTables,
    templates: Vec<Template>,
}

impl Prepared {
    fn new() -> Self {
        Self {
            temp: TempTables::new(),
            templates: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct Env<'a> {
    reader: &'a dyn KeyValueRead,
    names: &'a TempTableNames,
    columns_only: bool,
}

impl<'a> Env<'a> {
    fn with_reader<'b>(&self, reader: &'b dyn KeyValueRead) -> Env<'b>
    where
        'a: 'b,
    {
        Env {
            reader,
            names: self.names,
            columns_only: self.columns_only,
        }
    }
}

struct CteScope<'p> {
    names: &'p [(String, String)],
    parent: Option<&'p CteScope<'p>>,
}

fn find_cte<'p>(scope: Option<&'p CteScope<'p>>, name: &str) -> Option<&'p str> {
    let mut at = scope;
    while let Some(scope) = at {
        if let Some((_, temp)) = scope.names.iter().rev().find(|(cte, _)| cte == name) {
            return Some(temp);
        }
        at = scope.parent;
    }
    None
}

pub(crate) struct Correlation<'a> {
    reader: &'a dyn KeyValueRead,
    templates: &'a [Template],
    names: &'a TempTableNames,
    tables: RefCell<TableCache>,
    memo: RefCell<Memo>,
    sort_labels: RefCell<crate::operator_classes::SortLabels>,
    enclosing: Vec<Vec<Value>>,
}

#[derive(Default)]
struct Memo {
    entries: HashMap<(usize, Vec<u8>), Arc<SubqueryRows>>,
    bytes: usize,
}

impl<'a> Correlation<'a> {
    fn new(env: &Env<'a>, templates: &'a [Template]) -> Self {
        Self {
            reader: env.reader,
            templates,
            names: env.names,
            tables: RefCell::new(TableCache::default()),
            memo: RefCell::new(Memo::default()),
            sort_labels: RefCell::default(),
            enclosing: Vec::new(),
        }
    }

    pub(crate) fn reader(&self) -> &dyn KeyValueRead {
        self.reader
    }

    pub(crate) fn call_routine(
        &self,
        name: &str,
        names: &[Option<String>],
        values: Vec<Value>,
        untyped: &[bool],
    ) -> SqlResult<Value> {
        let mut tables = self
            .tables
            .try_borrow_mut()
            .map_err(|_| internal("a routine call found the statement's tables in use"))?;
        crate::routines::call_in_row(self.reader, &mut tables, name, names, values, untyped)
    }

    /// The values the user function `name` gives, any number of them.
    pub(crate) fn call_set_routine(
        &self,
        name: &str,
        names: &[Option<String>],
        values: Vec<Value>,
        untyped: &[bool],
    ) -> SqlResult<Vec<Value>> {
        let mut tables = self
            .tables
            .try_borrow_mut()
            .map_err(|_| internal("a routine call found the statement's tables in use"))?;
        crate::routines::call_set_in_row(self.reader, &mut tables, name, names, values, untyped)
    }

    /// The type of what the user function `name` gives, when its declaration settles it.
    pub(crate) fn set_routine_type(&self, name: &str) -> SqlResult<Option<SqlType>> {
        let mut tables = self
            .tables
            .try_borrow_mut()
            .map_err(|_| internal("a routine's type found the statement's tables in use"))?;
        crate::routines::returned_type(self.reader, &mut tables, name)
    }

    /// Whether the query runs once for each row of a query around it.
    pub(crate) fn runs_for_outer_rows(&self) -> bool {
        !self.enclosing.is_empty()
    }

    /// The place of `value` among the values this query sorts by the comparison `function`.
    pub(crate) fn order_label(&self, function: &str, value: Value) -> SqlResult<Vec<u8>> {
        let in_use =
            |_| internal("a sort by a user's operator found the statement's tables in use");
        let mut tables = self.tables.try_borrow_mut().map_err(in_use)?;
        let mut labels = self.sort_labels.try_borrow_mut().map_err(in_use)?;
        labels.label(self.reader, &mut tables, function, value)
    }

    fn value_at(&self, row: &[Value], depth: usize, index: usize) -> Value {
        let source = match depth.checked_sub(2) {
            None => Some(row),
            Some(level) => self.enclosing.get(level).map(Vec::as_slice),
        };
        source
            .and_then(|values| values.get(index))
            .cloned()
            .unwrap_or(Value::Null)
    }

    pub(crate) fn rows(&self, template: usize, row: &[Value]) -> SqlResult<Arc<SubqueryRows>> {
        let position = self
            .templates
            .get(template)
            .map_or(0, |found| found.query.position);
        crate::step_times::measure_subplan(
            position,
            || self.evaluated_rows(template, row),
            |rows: &Arc<SubqueryRows>| rows.rows,
        )
    }

    fn evaluated_rows(&self, template: usize, row: &[Value]) -> SqlResult<Arc<SubqueryRows>> {
        let found = self
            .templates
            .get(template)
            .ok_or_else(|| internal("a correlated subquery is missing"))?;
        let outer: Vec<Value> = found
            .outer
            .iter()
            .map(|&(depth, index)| self.value_at(row, depth, index))
            .collect();
        let key = (template, encode_row(&outer));
        if let Some(lookup) = &found.lookup
            && let Some(rows) = lookup.probe(row)
        {
            return Ok(rows);
        }
        if let Some(rows) = self
            .memo
            .try_borrow()
            .ok()
            .and_then(|memo| memo.entries.get(&key).cloned())
        {
            return Ok(rows);
        }
        let result = match &found.surrounding {
            Some(surrounding) => self.result_prepared_again(found, surrounding, row)?,
            None => self.result_of_instance(found, row)?,
        };
        let rows = Arc::new(SubqueryRows::from_result(result, &found.test)?);
        if let Ok(mut memo) = self.memo.try_borrow_mut() {
            let bytes = key.1.len() + rows.bytes();
            if memo.bytes.saturating_add(bytes) > MEMO_BYTES {
                memo.entries.clear();
                memo.bytes = 0;
            }
            memo.bytes += bytes;
            memo.entries.insert(key, Arc::clone(&rows));
        }
        Ok(rows)
    }

    fn result_prepared_again(
        &self,
        template: &Template,
        surrounding: &Surrounding,
        row: &[Value],
    ) -> SqlResult<QueryResult> {
        let names = TempTableNames::default();
        let env = Env {
            reader: self.reader,
            names: &names,
            columns_only: false,
        };
        let ctes = CteScope {
            names: &surrounding.ctes,
            parent: None,
        };
        let rows = std::iter::once(row).chain(self.enclosing.iter().map(Vec::as_slice));
        let levels: Vec<KnownLevel<'_>> = surrounding
            .scopes
            .iter()
            .zip(rows.chain(std::iter::repeat(&[][..])))
            .map(|(scope, row)| KnownLevel {
                sources: scope.sources(),
                row: Some(row),
                aggregates: RefCell::new(scope.aggregates.clone()),
            })
            .collect();
        let read = RefCell::new(Vec::new());
        with_known_rows(&levels, &read, None, &mut |outer| {
            let ran = match self.tables.try_borrow_mut() {
                Ok(mut tables) => {
                    run_query_within(&env, &mut tables, &template.query, outer, Some(&ctes))
                }
                Err(_) => run_query_within(
                    &env,
                    &mut TableCache::default(),
                    &template.query,
                    outer,
                    Some(&ctes),
                ),
            };
            ran.map(|(result, _)| result)
        })
    }

    fn result_of_instance(&self, found: &Template, row: &[Value]) -> SqlResult<QueryResult> {
        let mut instance = found.query.clone();
        for_each_select_mut(&mut instance, &mut |select| {
            for expr in select_expressions_mut(select) {
                substitute(expr, row, &self.enclosing);
            }
        });
        let mut enclosing = Vec::with_capacity(self.enclosing.len() + 1);
        enclosing.push(row.to_vec());
        enclosing.extend(self.enclosing.iter().cloned());
        let generated = match self.tables.try_borrow_mut() {
            Ok(mut tables) => generated_rows(&mut instance, self.reader, &mut tables)?,
            Err(_) => generated_rows(&mut instance, self.reader, &mut TableCache::default())?,
        };
        let overlay = Overlay::new(self.reader, &found.prepared.temp);
        let instance_overlay;
        let reader: &dyn KeyValueRead = match &generated {
            Some(temp) => {
                instance_overlay = Overlay::new(&overlay, temp);
                &instance_overlay
            }
            None => &overlay,
        };
        let env = Env {
            reader,
            names: self.names,
            columns_only: false,
        };
        match self.tables.try_borrow_mut() {
            Ok(mut tables) => {
                execute_query_enclosed(&env, &mut tables, &instance, &found.prepared, enclosing)
            }
            Err(_) => execute_query_enclosed(
                &env,
                &mut TableCache::default(),
                &instance,
                &found.prepared,
                enclosing,
            ),
        }
    }
}

fn deferred_function_columns(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    function: &TableFunction,
    label: &str,
    alias_given: bool,
) -> SqlResult<Vec<OutputColumn>> {
    if !function.together.is_empty() {
        return columns_together(reader, tables, function, alias_given.then_some(label));
    }
    if crate::set_returning::named(&function.name).is_some() {
        return crate::set_returning::table_function_columns(
            function,
            label,
            alias_given,
            Scope::empty(),
        );
    }
    if let Some(columns) =
        crate::routines::correlated_table_function_columns(reader, tables, function)?
    {
        return Ok(columns);
    }
    let mut columns =
        crate::set_returning::table_function_columns(function, label, alias_given, Scope::empty())?;
    if let Some(sql_type) = crate::routines::returned_type(reader, tables, &function.name)?
        && let Some(first) = columns.first_mut()
    {
        first.sql_type = Some(sql_type);
    }
    Ok(columns)
}

/// The columns of `ROWS FROM (...)`: those of each function, then the row's number. The alias
/// names the column of a lone function.
fn columns_together(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    function: &TableFunction,
    alias: Option<&str>,
) -> SqlResult<Vec<OutputColumn>> {
    let alias = alias.filter(|_| function.together.len() == 1);
    let mut columns = Vec::new();
    for part in &function.together {
        let name = crate::schemas::base_name(&part.name);
        columns.extend(deferred_function_columns(
            reader,
            tables,
            part,
            alias.unwrap_or(name),
            true,
        )?);
    }
    if function.ordinality {
        columns.push(OutputColumn {
            name: "ordinality".to_owned(),
            sql_type: Some(SqlType::BigInt),
        });
    }
    Ok(columns)
}

/// The rows of `ROWS FROM (...)`: the functions' rows side by side, with NULLs after the last row
/// of a shorter one.
fn rows_together(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    function: &TableFunction,
    evaluator: &Evaluator<'_>,
) -> SqlResult<Vec<Vec<Value>>> {
    let mut memory = WorkMemory::new();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut width = 0;
    for part in &function.together {
        let label = crate::schemas::base_name(&part.name);
        let next_width =
            width + deferred_function_columns(reader, tables, part, label, true)?.len();
        let mut at = 0;
        generate_function(reader, tables, part, evaluator, &mut |own| {
            memory.charge_row(&own)?;
            if at == rows.len() {
                rows.push(vec![Value::Null; width]);
            }
            if let Some(row) = rows.get_mut(at) {
                row.extend(own);
            }
            at += 1;
            Ok(())
        })?;
        for row in &mut rows {
            row.resize(next_width, Value::Null);
        }
        width = next_width;
    }
    if function.ordinality {
        for (number, row) in rows.iter_mut().enumerate() {
            row.push(Value::BigInt(i64::try_from(number + 1).unwrap_or(i64::MAX)));
        }
    }
    Ok(rows)
}

fn generate_function(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    function: &TableFunction,
    evaluator: &Evaluator<'_>,
    store: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    if !function.together.is_empty() {
        return rows_together(reader, tables, function, evaluator)?
            .into_iter()
            .try_for_each(store);
    }
    if crate::set_returning::named(&function.name).is_none()
        && crate::routines::resolve(reader, tables, &function.name)?.is_some()
    {
        return crate::routines::correlated_table_function_rows(
            reader, tables, function, evaluator,
        )?
        .into_iter()
        .try_for_each(store);
    }
    let bound = crate::set_returning::bind_function(function, evaluator)?;
    bound.prepare(reader)?;
    bound.generate(store)
}

fn generate_from(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    generated: &GeneratedTable,
    evaluator: &Evaluator<'_>,
    store: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    match generated {
        GeneratedTable::Function(function) => {
            generate_function(reader, tables, function, evaluator, store)
        }
        _ => crate::set_returning::generate_rows(generated, evaluator, store),
    }
}

fn generated_rows(
    query: &mut Query,
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
) -> SqlResult<Option<TempTables>> {
    let mut temp: Option<TempTables> = None;
    let mut failure = None;
    for_each_select_mut(query, &mut |select| {
        let Some(from) = &select.from else {
            return;
        };
        for reference in
            std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
        {
            let Some(generated) = &reference.generated else {
                continue;
            };
            if failure.is_some() {
                return;
            }
            let filled = (|| {
                let definition = crate::temp_tables::temp_definition(&reference.name.text)
                    .ok_or_else(|| {
                        internal("a generated table of a correlated subquery is missing")
                    })?;
                let evaluator = Evaluator {
                    scope: Scope::empty(),
                    row: &[],
                    correlation: None,
                };
                temp.get_or_insert_with(TempTables::new)
                    .fill_streamed(&definition, |store| {
                        generate_from(reader, tables, generated, &evaluator, store)
                    })
            })();
            if let Err(error) = filled {
                failure = Some(error);
            }
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(temp),
    }
}

fn substitute(expr: &mut Expr, row: &[Value], enclosing: &[Vec<Value>]) {
    if let ExprKind::OuterColumn {
        index,
        sql_type,
        depth,
    } = &expr.kind
    {
        let source = match depth.checked_sub(2) {
            None => Some(row),
            Some(level) => enclosing.get(level).map(Vec::as_slice),
        };
        expr.kind = ExprKind::Constant {
            value: source
                .and_then(|values| values.get(*index))
                .cloned()
                .unwrap_or(Value::Null),
            sql_type: *sql_type,
        };
        return;
    }
    for child in children_mut(expr) {
        substitute(child, row, enclosing);
    }
}

fn collect_outer(expr: &Expr, out: &mut Vec<(usize, usize)>) {
    if let ExprKind::OuterColumn { index, depth, .. } = &expr.kind {
        if !out.contains(&(*depth, *index)) {
            out.push((*depth, *index));
        }
        return;
    }
    for child in children(expr) {
        collect_outer(child, out);
    }
}

fn for_each_select_mut(query: &mut Query, visit: &mut dyn FnMut(&mut Select)) {
    let mut pending: Vec<&mut SetExpr> = vec![&mut query.body];
    while let Some(body) = pending.pop() {
        match body {
            SetExpr::Select(select) => visit(select),
            SetExpr::Operation(operation) => {
                pending.push(&mut operation.left);
                pending.push(&mut operation.right);
            }
            SetExpr::Query(inner) => pending.push(&mut inner.body),
        }
    }
}

fn for_each_select(query: &Query, visit: &mut dyn FnMut(&Select)) {
    let mut pending: Vec<&SetExpr> = vec![&query.body];
    while let Some(body) = pending.pop() {
        match body {
            SetExpr::Select(select) => visit(select),
            SetExpr::Operation(operation) => {
                pending.push(&operation.left);
                pending.push(&operation.right);
            }
            SetExpr::Query(inner) => pending.push(&inner.body),
        }
    }
}

pub(crate) fn select_expressions_mut(select: &mut Select) -> impl Iterator<Item = &mut Expr> {
    let Select {
        items,
        from,
        filter,
        group_by,
        distinct_on,
        having,
        order_by,
        limit,
        offset,
        ..
    } = select;
    items
        .iter_mut()
        .filter_map(|item| match item {
            SelectItem::Expr { expr, .. } => Some(expr),
            SelectItem::Wildcard { .. } => None,
        })
        .chain(filter.iter_mut())
        .chain(group_by.iter_mut())
        .chain(having.iter_mut())
        .chain(distinct_on.iter_mut())
        .chain(order_by.iter_mut().map(|item| &mut item.expr))
        .chain(limit.iter_mut())
        .chain(offset.iter_mut())
        .chain(from.iter_mut().flat_map(|from| {
            let FromClause { first, joins } = from;
            first
                .generated
                .iter_mut()
                .flat_map(|generated| crate::set_returning::expressions_mut(generated))
                .chain(joins.iter_mut().flat_map(|join| {
                    let Join {
                        table, condition, ..
                    } = join;
                    let on = match condition {
                        JoinCondition::On(expr) => Some(expr),
                        _ => None,
                    };
                    on.into_iter().chain(
                        table
                            .generated
                            .iter_mut()
                            .flat_map(|generated| crate::set_returning::expressions_mut(generated)),
                    )
                }))
        }))
}

pub(crate) fn select_expressions(select: &Select) -> impl Iterator<Item = &Expr> {
    let tables = select.from.iter().flat_map(|from| {
        std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
    });
    let join_conditions = select
        .from
        .iter()
        .flat_map(|from| from.joins.iter())
        .filter_map(|join| match &join.condition {
            JoinCondition::On(expr) => Some(expr),
            _ => None,
        });
    select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expr, .. } => Some(expr),
            SelectItem::Wildcard { .. } => None,
        })
        .chain(select.filter.iter())
        .chain(select.group_by.iter())
        .chain(select.having.iter())
        .chain(select.distinct_on.iter())
        .chain(select.order_by.iter().map(|item| &item.expr))
        .chain(select.limit.iter())
        .chain(select.offset.iter())
        .chain(
            tables
                .filter_map(|table| table.generated.as_ref())
                .flat_map(|generated| crate::set_returning::expressions(generated)),
        )
        .chain(join_conditions)
}

pub(crate) fn mentions_subquery(expr: &Expr) -> bool {
    let any = |exprs: &[Expr]| exprs.iter().any(mentions_subquery);
    match &expr.kind {
        ExprKind::Subquery(_) => true,
        ExprKind::Function { name, .. } if crate::routines::is_routine_call(name) => true,
        ExprKind::Literal(_)
        | ExprKind::Column { .. }
        | ExprKind::Slot { .. }
        | ExprKind::SessionValue { .. }
        | ExprKind::CurrentSetting { .. }
        | ExprKind::OuterColumn { .. }
        | ExprKind::Constant { .. } => false,
        ExprKind::Unary(_, operand)
        | ExprKind::IsNull { expr: operand, .. }
        | ExprKind::IsTruth { expr: operand, .. }
        | ExprKind::Cast { expr: operand, .. } => mentions_subquery(operand),
        ExprKind::Binary(_, left, right)
        | ExprKind::IsDistinctFrom { left, right, .. }
        | ExprKind::Like {
            expr: left,
            pattern: right,
            ..
        } => mentions_subquery(left) || mentions_subquery(right),
        ExprKind::Between {
            expr, low, high, ..
        } => mentions_subquery(expr) || mentions_subquery(low) || mentions_subquery(high),
        ExprKind::InList { expr, list, .. } => mentions_subquery(expr) || any(list),
        ExprKind::And(operands) | ExprKind::Or(operands) => any(operands),
        ExprKind::Case {
            operand,
            branches,
            otherwise,
        } => {
            operand.as_deref().is_some_and(mentions_subquery)
                || branches.iter().any(|(condition, result)| {
                    mentions_subquery(condition) || mentions_subquery(result)
                })
                || otherwise.as_deref().is_some_and(mentions_subquery)
        }
        ExprKind::Function { arguments, .. }
        | ExprKind::SqliteFunction { arguments, .. }
        | ExprKind::OracleFunction { arguments, .. }
        | ExprKind::SqlServerFunction { arguments, .. } => any(arguments),
        ExprKind::Aggregate { argument, .. } => argument.as_deref().is_some_and(mentions_subquery),
    }
}

pub(crate) fn mentions_correlated(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Subquery(subquery) if matches!(subquery.state, SubqueryState::Correlated { .. })
    ) || matches!(&expr.kind, ExprKind::Function { name, .. } if crate::routines::is_routine_call(name))
        || children(expr).into_iter().any(mentions_correlated)
}

fn reads_derived_tables(select: &Select) -> bool {
    select.from.as_ref().is_some_and(|from| {
        std::iter::once(&from.first)
            .chain(from.joins.iter().map(|join| &join.table))
            .any(|table| table.derived.is_some())
    })
}

pub(crate) fn needs_preparation(select: &Select) -> bool {
    let derived = select.from.as_ref().is_some_and(|from| {
        std::iter::once(&from.first)
            .chain(from.joins.iter().map(|join| &join.table))
            .any(|table| table.derived.is_some() || table.generated.is_some())
    });
    derived
        || select
            .from
            .as_ref()
            .is_some_and(crate::join::has_full_using)
        || select_expressions(select).any(mentions_subquery)
        || crate::set_returning::select_needs_expansion(select)
}

pub(crate) struct PreparedForExplain {
    pub(crate) select: Select,
    pub(crate) correlated: Vec<CorrelatedForExplain>,
    _temp: TempTables,
}

/// A correlated subquery as `EXPLAIN` plans it: as a lone `SELECT` where it is one, or by itself
/// among the queries it sees around it.
pub(crate) struct CorrelatedForExplain {
    pub(crate) lone: Option<PreparedForExplain>,
    pub(crate) seen_from: Option<Arc<Surrounding>>,
}

/// What the query `EXPLAIN` is planning may name: the queries around it and their `WITH` tables.
#[derive(Clone, Default)]
struct ExplainedAround {
    outer: Option<Arc<Surrounding>>,
    with: Vec<CommonTable>,
}

thread_local! {
    static EXPLAINED_AROUND: RefCell<ExplainedAround> = RefCell::default();
}

fn explained_among<T>(around: ExplainedAround, run: impl FnOnce() -> T) -> T {
    let before = EXPLAINED_AROUND.with(|current| current.replace(around));
    let result = run();
    EXPLAINED_AROUND.with(|current| current.replace(before));
    result
}

/// The `WITH` tables the query being explained may name.
pub(crate) fn explained_with_tables() -> Vec<CommonTable> {
    EXPLAINED_AROUND.with(|around| around.borrow().with.clone())
}

/// Runs `run`, which plans a query that may name the `WITH` tables `with`.
pub(crate) fn explained_with<T>(with: &[CommonTable], run: impl FnOnce() -> T) -> T {
    let outer = EXPLAINED_AROUND.with(|around| around.borrow().outer.clone());
    let with = with.to_vec();
    explained_among(ExplainedAround { outer, with }, run)
}

/// Runs `run`, which plans a subquery that sees the queries `outer` tells.
pub(crate) fn explained_inside<T>(outer: &Arc<Surrounding>, run: impl FnOnce() -> T) -> T {
    let around = ExplainedAround {
        outer: Some(Arc::clone(outer)),
        with: explained_with_tables(),
    };
    explained_among(around, run)
}

fn prepare_explained(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    prepared: &mut Prepared,
) -> SqlResult<Query> {
    let outer = EXPLAINED_AROUND.with(|around| around.borrow().outer.clone());
    let Some(outer) = outer else {
        return prepare_query(env, tables, query, None, None, prepared).map(|(query, _)| query);
    };
    let levels: Vec<KnownLevel<'_>> = outer
        .scopes
        .iter()
        .map(|scope| KnownLevel {
            sources: scope.sources(),
            row: None,
            aggregates: RefCell::new(scope.aggregates.clone()),
        })
        .collect();
    let ctes = CteScope {
        names: &outer.ctes,
        parent: None,
    };
    let read = RefCell::new(Vec::new());
    let mut planned = None;
    with_known_rows(&levels, &read, None, &mut |around| {
        let (query, _) = prepare_query(env, tables, query, around, Some(&ctes), prepared)?;
        planned = Some(query);
        Ok(QueryResult::command("EXPLAIN"))
    })?;
    planned.ok_or_else(|| internal("a subquery lost its plan"))
}

pub(crate) fn subplans_not_supported() -> SqlError {
    SqlError::not_supported(
        "EXPLAIN of a query with derived tables, table functions, FULL JOIN ... USING, or WITH, set operations or an outer ORDER BY or LIMIT in a subquery",
    )
}

pub(crate) fn lone_select(query: &Query) -> Option<&Select> {
    match &query.body {
        SetExpr::Select(select)
            if query.with.is_empty()
                && query.order_by.is_empty()
                && query.limit.is_none()
                && query.offset.is_none() =>
        {
            Some(select)
        }
        _ => None,
    }
}

/// Whether the planner reads `select` straight from tables, so that its plan is its own steps
/// with its subqueries as subplans.
pub(crate) fn explains_as_subplans(select: &Select) -> bool {
    let plain_from = select.from.as_ref().is_none_or(|from| {
        !join::has_full_using(from)
            && std::iter::once(&from.first)
                .chain(from.joins.iter().map(|join| &join.table))
                .all(|table| table.derived.is_none() && table.generated.is_none())
    });
    plain_from && !crate::set_returning::select_needs_expansion(select)
}

/// Explains `query`, a lone `SELECT` with its WITH tables, after its derived tables and WITH
/// tables become the intermediate tables EXPLAIN reads their columns from (their rows are not
/// computed).
pub(crate) fn explain_prepared_query(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    query: &Query,
    explain: &mut dyn FnMut(
        &dyn KeyValueRead,
        &mut TableCache,
        &Select,
    ) -> SqlResult<crate::execute::ExplainedQuery>,
) -> SqlResult<crate::execute::ExplainedQuery> {
    let names = TempTableNames::default();
    let env = Env {
        reader,
        names: &names,
        columns_only: true,
    };
    let mut prepared = Prepared::new();
    let prepared_query = prepare_explained(&env, tables, query, &mut prepared)?;
    let SetExpr::Select(select) = &prepared_query.body else {
        return Err(subplans_not_supported());
    };
    let overlay = Overlay::new(reader, &prepared.temp);
    explain(&overlay, tables, select)
}

pub(crate) fn prepare_for_explain(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
) -> SqlResult<PreparedForExplain> {
    if !explains_as_subplans(select) {
        return Err(subplans_not_supported());
    }
    let names = TempTableNames::default();
    let env = Env {
        reader,
        names: &names,
        columns_only: true,
    };
    let mut prepared = Prepared::new();
    let scoped = Query {
        with: explained_with_tables(),
        ..Query::of_select(select.clone(), 0)
    };
    let query = prepare_explained(&env, tables, &scoped, &mut prepared)?;
    let SetExpr::Select(select) = query.body else {
        return Err(subplans_not_supported());
    };
    Ok(prepared_for_explain(*select, prepared))
}

fn prepared_for_explain(select: Select, prepared: Prepared) -> PreparedForExplain {
    let correlated = prepared
        .templates
        .into_iter()
        .map(|template| CorrelatedForExplain {
            seen_from: template.seen_from,
            lone: lone_select(&template.query)
                .cloned()
                .map(|select| prepared_for_explain(select, template.prepared)),
        })
        .collect();
    PreparedForExplain {
        select,
        correlated,
        _temp: prepared.temp,
    }
}

pub(crate) struct RowSubqueries {
    names: TempTableNames,
    templates: Vec<Template>,
    calls_routines: bool,
}

impl RowSubqueries {
    pub(crate) fn is_correlated(&self) -> bool {
        !self.templates.is_empty() || self.calls_routines
    }

    pub(crate) fn correlation<'a>(&'a self, reader: &'a dyn KeyValueRead) -> Correlation<'a> {
        let env = Env {
            reader,
            names: &self.names,
            columns_only: false,
        };
        Correlation::new(&env, &self.templates)
    }
}

/// Runs `act` with an evaluator over one row that can call routines.
pub(crate) fn with_routines<T>(
    reader: &dyn KeyValueRead,
    scope: Scope<'_>,
    row: &[Value],
    act: &dyn Fn(&Evaluator<'_>) -> SqlResult<T>,
) -> SqlResult<T> {
    let names = TempTableNames::default();
    let env = Env {
        reader,
        names: &names,
        columns_only: false,
    };
    let correlation = Correlation::new(&env, &[]);
    act(&Evaluator {
        scope,
        row,
        correlation: Some(&correlation),
    })
}

/// The value of an expression that reads no row but may call routines.
pub(crate) fn value_alone(reader: &dyn KeyValueRead, expr: &Expr) -> SqlResult<Value> {
    let names = TempTableNames::default();
    let env = Env {
        reader,
        names: &names,
        columns_only: false,
    };
    let correlation = Correlation::new(&env, &[]);
    let evaluator = Evaluator {
        scope: Scope::empty(),
        row: &[],
        correlation: Some(&correlation),
    };
    evaluator.eval(expr, None)
}

pub(crate) fn prepare_in_place(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    exprs: Vec<&mut Expr>,
    scope: Scope<'_>,
) -> SqlResult<RowSubqueries> {
    let _shared = crate::memory::share_statement_memory();
    let names = TempTableNames::default();
    let mut templates = Vec::new();
    let calls_routines = exprs
        .iter()
        .any(|expr| crate::routines::mentions_routine_call(expr));
    {
        let env = Env {
            reader,
            names: &names,
            columns_only: false,
        };
        let mut correlated = false;
        for expr in exprs {
            rewrite(
                &env,
                tables,
                expr,
                scope,
                None,
                None,
                &mut templates,
                &mut correlated,
            )?;
        }
    }
    Ok(RowSubqueries {
        names,
        templates,
        calls_routines,
    })
}

pub(crate) fn run_select(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    select: &Select,
    columns_only: bool,
) -> SqlResult<QueryResult> {
    run_statement(
        reader,
        tables,
        &Query::of_select(select.clone(), 0),
        columns_only,
    )
}

pub(crate) fn run_statement(
    reader: &dyn KeyValueRead,
    tables: &mut TableCache,
    query: &Query,
    columns_only: bool,
) -> SqlResult<QueryResult> {
    let _shared = crate::memory::share_statement_memory();
    let names = TempTableNames::default();
    let env = Env {
        reader,
        names: &names,
        columns_only,
    };
    run_query(&env, tables, query, None)
}

fn run_query(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    ctes: Option<&CteScope<'_>>,
) -> SqlResult<QueryResult> {
    match (ctes, windowed_limit(query)) {
        (None, Some((limit, offset))) => {
            run_in_generated_windows(env, tables, query, limit, offset)
        }
        _ => run_query_once(env, tables, query, ctes),
    }
}

fn names_no_column(expr: &Expr) -> bool {
    !matches!(expr.kind, ExprKind::Column { .. } | ExprKind::Subquery(_))
        && children(expr).into_iter().all(names_no_column)
}

/// The `LIMIT` and `OFFSET` of a query that can run over its first table's rows in windows
/// (#156): a `SELECT` reading first an immutable built-in set-returning function of constants,
/// joined (inner, cross or left) with other tables or filtered, that keeps its rows as they
/// come (no sorting, grouping, `DISTINCT`, aggregates or window functions) and asks for a
/// fixed number of them. Each output row then comes from one row of the function, so the
/// query's output over consecutive windows of the function's rows is its output, and the
/// function stops being read once the windows have given enough rows.
fn windowed_limit(query: &Query) -> Option<(u64, u64)> {
    if !query.with.is_empty()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
    {
        return None;
    }
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    let from = select.from.as_ref()?;
    let Some(GeneratedTable::Function(function)) = from.first.generated.as_deref() else {
        return None;
    };
    let windowed = WINDOWED_FUNCTIONS.contains(&function.name.to_ascii_lowercase().as_str())
        && function.arguments.iter().all(names_no_column)
        && from.first.derived.is_none()
        && from.joins.iter().all(|join| {
            matches!(
                join.kind,
                crate::ast::JoinKind::Inner
                    | crate::ast::JoinKind::Cross
                    | crate::ast::JoinKind::Comma
                    | crate::ast::JoinKind::Left
            )
        })
        && (select.filter.is_some() || !from.joins.is_empty())
        && !select.removes_duplicates()
        && select.order_by.is_empty()
        && select.locking.is_none()
        && select.source_row_limit.is_none()
        && !crate::aggregate::is_aggregate_query(select)
        && !crate::set_returning::select_mentions_window(select)
        && !crate::set_returning::select_needs_expansion(select);
    if !windowed {
        return None;
    }
    let limit = literal_row_count(select.limit.as_ref()?)?;
    let offset = match &select.offset {
        None => 0,
        Some(offset) => literal_row_count(offset)?,
    };
    Some((limit, offset))
}

/// Runs a query [`windowed_limit`] accepts over windows of its first function's rows, each
/// twice the last, until the rows found reach its `OFFSET` and `LIMIT` or the function has no
/// more, then applies them.
fn run_in_generated_windows(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    limit: u64,
    offset: u64,
) -> SqlResult<QueryResult> {
    let wanted = limit.saturating_add(offset);
    let mut unlimited = query.clone();
    if let SetExpr::Select(select) = &mut unlimited.body {
        select.limit = None;
        select.offset = None;
    }
    let mut found: Vec<Vec<Value>> = Vec::new();
    let mut first: Option<QueryResult> = None;
    let mut skip = 0u64;
    let mut take = FIRST_WINDOW_ROWS;
    loop {
        GENERATION_WINDOW.with(|window| window.set(Some((skip, take))));
        WINDOW_WAS_LAST.with(|last| last.set(true));
        let ran = run_query_once(env, tables, &unlimited, None);
        GENERATION_WINDOW.with(|window| window.set(None));
        let mut result = ran?;
        let was_last = WINDOW_WAS_LAST.with(Cell::get);
        found.append(&mut result.rows);
        if first.is_none() {
            first = Some(result);
        }
        if found.len() as u64 >= wanted || was_last {
            break;
        }
        crate::cancel::check()?;
        skip = skip.saturating_add(take);
        take = take.saturating_mul(2).min(MOST_WINDOW_ROWS);
    }
    let mut result =
        first.ok_or_else(|| SqlError::new(SqlState::INTERNAL_ERROR, "no window ran"))?;
    let kept: Vec<Vec<Value>> = found
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .collect();
    result.tag = format!("SELECT {}", kept.len());
    result.rows = kept;
    Ok(result)
}

fn run_query_once(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    ctes: Option<&CteScope<'_>>,
) -> SqlResult<QueryResult> {
    let mut prepared = Prepared::new();
    let (query, _) = prepare_query(env, tables, query, None, ctes, &mut prepared)?;
    let overlay = Overlay::new(env.reader, &prepared.temp);
    execute_query(&env.with_reader(&overlay), tables, &query, &prepared)
}

/// Runs a query that may name the columns of the queries around it, and says whether it does.
/// When it names a column whose row is not known yet, only its columns can be found; asked for
/// rows, it answers [`needs_outer_row`].
fn run_query_within(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
) -> SqlResult<(QueryResult, bool)> {
    if parent.is_none() {
        return run_query(env, tables, query, ctes).map(|result| (result, false));
    }
    let mut prepared = Prepared::new();
    let (query, correlated) = prepare_query(env, tables, query, parent, ctes, &mut prepared)?;
    if correlated && !env.columns_only {
        return Err(needs_outer_row());
    }
    let overlay = Overlay::new(env.reader, &prepared.temp);
    let result = execute_query(&env.with_reader(&overlay), tables, &query, &prepared)?;
    Ok((result, correlated))
}

fn execute_query(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    prepared: &Prepared,
) -> SqlResult<QueryResult> {
    execute_query_enclosed(env, tables, query, prepared, Vec::new())
}

fn execute_query_enclosed(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    prepared: &Prepared,
    enclosing: Vec<Vec<Value>>,
) -> SqlResult<QueryResult> {
    let mut correlation = Correlation::new(env, &prepared.templates);
    correlation.enclosing = enclosing;
    execute_query_with(env, tables, query, &correlation)
}

fn execute_query_with(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    correlation: &Correlation<'_>,
) -> SqlResult<QueryResult> {
    let result = match &query.body {
        SetExpr::Select(select) => {
            return execute::select_prepared(
                env.reader,
                tables,
                select,
                env.columns_only,
                Some(correlation),
            );
        }
        SetExpr::Query(inner) => execute_query_with(env, tables, inner, correlation)?,
        SetExpr::Operation(_) => execute_operations(env, tables, &query.body, correlation)?.result,
    };
    set_operations::order_and_limit(
        result,
        &query.order_by,
        query.limit.as_ref(),
        query.offset.as_ref(),
    )
}

fn execute_operations(
    env: &Env<'_>,
    tables: &mut TableCache,
    body: &SetExpr,
    correlation: &Correlation<'_>,
) -> SqlResult<Branch> {
    let mut spine = Vec::new();
    let mut leftmost = body;
    while let SetExpr::Operation(operation) = leftmost {
        spine.push(operation);
        leftmost = &operation.left;
    }
    let mut result = execute_branch(env, tables, leftmost, correlation)?;
    for operation in spine.into_iter().rev() {
        let right = execute_branch(env, tables, &operation.right, correlation)?;
        result = Branch {
            result: set_operations::combine(operation, result, right)?,
            unknown: Vec::new(),
        };
    }
    Ok(result)
}

fn execute_branch(
    env: &Env<'_>,
    tables: &mut TableCache,
    body: &SetExpr,
    correlation: &Correlation<'_>,
) -> SqlResult<Branch> {
    match body {
        SetExpr::Select(select) => Ok(Branch {
            result: execute::select_prepared(
                env.reader,
                tables,
                select,
                env.columns_only,
                Some(correlation),
            )?,
            unknown: if select
                .items
                .iter()
                .any(|item| matches!(item, SelectItem::Wildcard { .. }))
            {
                Vec::new()
            } else {
                set_operations::unknown_columns(&select.items)
            },
        }),
        SetExpr::Query(inner) => Ok(Branch {
            result: execute_query_with(env, tables, inner, correlation)?,
            unknown: Vec::new(),
        }),
        SetExpr::Operation(_) => execute_operations(env, tables, body, correlation),
    }
}

fn prepare_query(
    env: &Env<'_>,
    tables: &mut TableCache,
    query: &Query,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
    prepared: &mut Prepared,
) -> SqlResult<(Query, bool)> {
    let mut names: Vec<(String, String)> = Vec::with_capacity(query.with.len());
    let mut correlated = false;
    for table in &query.with {
        let visible = CteScope {
            names: &names,
            parent: ctes,
        };
        let recursive = (query.recursive
            || matches!(
                dialect_of(&table.query),
                Some(Dialect::Sqlite | Dialect::Oracle)
            ))
            && references_table(&table.query, &table.name.text);
        if !recursive && crate::search_cycle::has_clauses(table) {
            return Err(crate::search_cycle::not_recursive(table));
        }
        let (result, names_outer) = {
            let overlay = Overlay::new(env.reader, &prepared.temp);
            let env = env.with_reader(&overlay);
            if recursive {
                recursive_table(&env, tables, table, parent, Some(&visible))?
            } else {
                run_query_within(&env, tables, &table.query, parent, Some(&visible))?
            }
        };
        correlated |= names_outer;
        let columns = result.columns.unwrap_or_default();
        let temp = prepared.temp.add(
            env.names,
            Intermediate {
                columns: &columns,
                renamed: &table.column_names,
                label: &table.name.text,
                dialect: table.dialect,
                position: table.name.position,
            },
            result.rows,
        )?;
        names.push((table.name.text.clone(), temp));
    }
    let visible = CteScope {
        names: &names,
        parent: ctes,
    };
    let mut prepared_query = Query {
        with: Vec::new(),
        recursive: false,
        body: query.body.clone(),
        order_by: query.order_by.clone(),
        limit: query.limit.clone(),
        offset: query.offset.clone(),
        position: query.position,
    };
    let mut failure = None;
    let mut bodies: Vec<&mut SetExpr> = vec![&mut prepared_query.body];
    while let Some(body) = bodies.pop() {
        match body {
            SetExpr::Select(select) => {
                match prepare_select(env, tables, select, parent, Some(&visible), prepared) {
                    Ok(found) => correlated |= found,
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            SetExpr::Operation(operation) => {
                bodies.push(&mut operation.right);
                bodies.push(&mut operation.left);
            }
            SetExpr::Query(inner) => {
                match prepare_query(env, tables, inner, parent, Some(&visible), prepared) {
                    Ok((done, found)) => {
                        **inner = done;
                        correlated |= found;
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    for expr in prepared_query
        .limit
        .iter_mut()
        .chain(prepared_query.offset.iter_mut())
    {
        let overlay = Overlay::new(env.reader, &prepared.temp);
        let inner_env = env.with_reader(&overlay);
        let mut templates = Vec::new();
        let mut names_outer = false;
        rewrite(
            &inner_env,
            tables,
            expr,
            Scope::empty(),
            parent,
            Some(&visible),
            &mut templates,
            &mut names_outer,
        )?;
        if names_outer && !env.columns_only {
            return Err(needs_outer_row());
        }
        correlated |= names_outer;
    }
    Ok((prepared_query, correlated))
}

fn dialect_of(query: &Query) -> Option<Dialect> {
    match &query.body {
        SetExpr::Operation(operation) => Some(operation.dialect),
        _ => None,
    }
}

pub(crate) fn references_table(query: &Query, name: &str) -> bool {
    let mut found = false;
    for table in &query.with {
        found |= table.name.text != name && references_table(&table.query, name);
    }
    for_each_select(query, &mut |select| {
        if let Some(from) = &select.from {
            for table in
                std::iter::once(&from.first).chain(from.joins.iter().map(|join| &join.table))
            {
                found |= match &table.derived {
                    Some(derived) => references_table(&derived.query, name),
                    None => table.name.text == name,
                };
            }
        }
        for expr in select_expressions(select) {
            found |= expr_references_table(expr, name);
        }
    });
    found
}

fn expr_references_table(expr: &Expr, name: &str) -> bool {
    if let ExprKind::Subquery(subquery) = &expr.kind
        && references_table(&subquery.query, name)
    {
        return true;
    }
    children(expr)
        .into_iter()
        .any(|child| expr_references_table(child, name))
}

fn recursive_table(
    env: &Env<'_>,
    tables: &mut TableCache,
    table: &CommonTable,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
) -> SqlResult<(QueryResult, bool)> {
    let name = &table.name.text;
    let SetExpr::Operation(operation) = &table.query.body else {
        return Err(SqlError::new(
            SqlState::INVALID_RECURSION,
            format!(
                "recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"
            ),
        )
        .at(table.name.position));
    };
    if operation.operator != crate::ast::SetOperator::Union
        || !table.query.order_by.is_empty()
        || table.query.limit.is_some()
        || table.query.offset.is_some()
    {
        return Err(SqlError::new(
            SqlState::INVALID_RECURSION,
            format!(
                "recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"
            ),
        )
        .at(table.name.position));
    }
    let seed_query = Query {
        with: table.query.with.clone(),
        recursive: table.query.recursive,
        body: operation.left.clone(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        position: table.query.position,
    };
    if references_table(&seed_query, name) {
        return Err(SqlError::new(
            SqlState::INVALID_RECURSION,
            format!("recursive reference to query \"{name}\" must not appear within its non-recursive term"),
        )
        .at(table.name.position));
    }
    let (seed, mut correlated) = run_query_within(env, tables, &seed_query, parent, ctes)?;
    let columns = seed.columns.clone().unwrap_or_default();
    let search_cycle = SearchCycle::new(table, operation, &columns)?;
    let step_query = Query {
        body: search_cycle.as_ref().map_or_else(
            || operation.right.clone(),
            |found| found.recursive_term().clone(),
        ),
        ..seed_query.clone()
    };
    let mut working_columns = columns.clone();
    if let Some(found) = &search_cycle {
        working_columns.extend(found.added_columns());
    }
    let expands = |row: &[Value]| search_cycle.as_ref().is_none_or(|found| found.expands(row));
    let mut memory = WorkMemory::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut all_rows: Vec<Vec<Value>> = Vec::new();
    let mut working = Vec::new();
    let mut working_memory = WorkMemory::new();
    for row in seed.rows {
        let row = match &search_cycle {
            Some(found) => found.seed_row(row),
            None => row,
        };
        if operation.all || first_time(&mut seen, &row, &mut memory)? {
            memory.charge_row(&row)?;
            all_rows.push(row.clone());
            if expands(&row) {
                working_memory.charge_row(&row)?;
                working.push(row);
            }
        }
    }
    let most = if operation.dialect == Dialect::MySql {
        MYSQL_MOST_RECURSION_STEPS
    } else {
        MOST_RECURSION_STEPS
    };
    if env.columns_only && parent.is_some() {
        correlated |= recursive_term_names_outer(
            env,
            tables,
            table,
            &step_query,
            &working_columns,
            parent,
            ctes,
        )?;
    }
    let mut steps = 0usize;
    while !working.is_empty() {
        steps += 1;
        if steps > most {
            return Err(SqlError::new(
                SqlState::STATEMENT_TOO_COMPLEX,
                format!("Recursive query aborted after {} iterations.", most + 1),
            )
            .with_hint(format!(
                "A recursive WITH query may run at most {most} steps; make sure its recursive term stops producing rows."
            )));
        }
        let held_by_step = std::mem::replace(&mut working_memory, WorkMemory::new());
        let mut step_temp = TempTables::new();
        let temp = step_temp.add(
            env.names,
            Intermediate {
                columns: &working_columns,
                renamed: &table.column_names,
                label: name,
                dialect: table.dialect,
                position: table.name.position,
            },
            std::mem::take(&mut working),
        )?;
        let names = [(name.clone(), temp)];
        let visible = CteScope {
            names: &names,
            parent: ctes,
        };
        let overlay = Overlay::new(env.reader, &step_temp);
        let (step, _) = run_query_within(
            &env.with_reader(&overlay),
            tables,
            &step_query,
            parent,
            Some(&visible),
        )?;
        let width = columns.len();
        let parent_width = search_cycle.as_ref().map_or(0, SearchCycle::parent_width);
        if step.columns.as_ref().map_or(0, Vec::len) != width + parent_width {
            return Err(set_operations::column_count_mismatch(
                operation.operator,
                operation.dialect,
                operation.position,
            ));
        }
        for mut row in step.rows {
            let row = match &search_cycle {
                Some(found) => {
                    let parent = row.split_off(width.min(row.len()));
                    found.step_row(set_operations::conform(row, &columns)?, parent)
                }
                None => set_operations::conform(row, &columns)?,
            };
            if operation.all || first_time(&mut seen, &row, &mut memory)? {
                memory.charge_row(&row)?;
                all_rows.push(row.clone());
                if expands(&row) {
                    working_memory.charge_row(&row)?;
                    working.push(row);
                }
            }
        }
        drop(held_by_step);
    }
    let result = QueryResult::rows(
        format!("SELECT {}", all_rows.len()),
        working_columns,
        all_rows,
    );
    Ok((result, correlated))
}

fn recursive_term_names_outer(
    env: &Env<'_>,
    tables: &mut TableCache,
    table: &CommonTable,
    step_query: &Query,
    columns: &[OutputColumn],
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
) -> SqlResult<bool> {
    let mut temp = TempTables::new();
    let working = temp.add(
        env.names,
        Intermediate {
            columns,
            renamed: &table.column_names,
            label: &table.name.text,
            dialect: table.dialect,
            position: table.name.position,
        },
        Vec::new(),
    )?;
    let names = [(table.name.text.clone(), working)];
    let visible = CteScope {
        names: &names,
        parent: ctes,
    };
    let overlay = Overlay::new(env.reader, &temp);
    run_query_within(
        &env.with_reader(&overlay),
        tables,
        step_query,
        parent,
        Some(&visible),
    )
    .map(|(_, correlated)| correlated)
}

fn first_time(
    seen: &mut HashSet<Vec<u8>>,
    row: &[Value],
    memory: &mut WorkMemory,
) -> SqlResult<bool> {
    let mut key = Vec::new();
    for value in row {
        equality_key(&mut key, value);
    }
    if seen.contains(&key) {
        return Ok(false);
    }
    memory.charge(key.len() + 32)?;
    seen.insert(key);
    Ok(true)
}

fn prepare_select(
    env: &Env<'_>,
    tables: &mut TableCache,
    select: &mut Select,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
    prepared: &mut Prepared,
) -> SqlResult<bool> {
    let mut correlated_from = false;
    let generation_window = GENERATION_WINDOW.with(Cell::take);
    crate::routines::name_set_calls(env.reader, tables, select)?;
    if crate::set_returning::select_needs_expansion(select) {
        crate::set_returning::expand_select_list(select)?;
    }
    if select.filter.is_some() && reads_derived_tables(select) {
        let overlay = Overlay::new(env.reader, &prepared.temp);
        crate::pushdown::push_conditions_into_derived(select, &mut |name: &crate::ast::Name| {
            if find_cte(ctes, &name.text).is_some() {
                return None;
            }
            let definition = tables.require(&overlay, name).ok()?;
            Some(
                definition
                    .columns
                    .iter()
                    .filter(|column| !crate::temp_tables::is_hidden_column(&column.name))
                    .map(|column| column.name.to_string())
                    .collect(),
            )
        });
    }
    crate::foreign_tables::resolve_servers(env.reader, select)?;
    if select.filter.is_some() {
        crate::foreign_pushdown::push_filters_into_foreign_read(select);
    }
    if select
        .from
        .as_ref()
        .is_some_and(|from| !from.joins.is_empty())
        && ctes.is_none()
    {
        crate::join_order::order_inner_joins(env.reader, select)?;
    }
    let most_generated_rows = rows_a_lone_function_needs(select);
    let mut late_conditions: Vec<Expr> = Vec::new();
    if let Some(from) = &mut select.from {
        for index in 0..=from.joins.len() {
            if is_lateral(env, tables, prepared, from, index, ctes) {
                let lateral = prepare_lateral(env, tables, from, index, parent, ctes, prepared)?;
                correlated_from |= lateral.correlated;
                late_conditions.extend(lateral.condition);
                continue;
            }
            let checked = std::iter::once(&from.first)
                .chain(from.joins.iter().map(|join| &join.table))
                .nth(index)
                .is_some_and(may_name_siblings);
            let siblings = if checked {
                siblings_of(from, index, ctes)
            } else {
                Vec::new()
            };
            let Some(reference) = reference_mut(from, index) else {
                continue;
            };
            let surroundings = Surroundings {
                parent,
                ctes,
                siblings: &siblings,
                most_generated_rows,
                generation_window: if index == 0 { generation_window } else { None },
            };
            correlated_from |= prepare_reference(env, tables, reference, prepared, surroundings)?;
        }
    }
    if let Some(position) = late_conditions.first().map(|condition| condition.position) {
        late_conditions.extend(select.filter.take());
        select.filter = Some(Expr {
            kind: ExprKind::And(late_conditions),
            position,
        });
    }
    let overlay = Overlay::new(env.reader, &prepared.temp);
    let definitions: Vec<Arc<TableDefinition>> = match &select.from {
        Some(from) => std::iter::once(&from.first)
            .chain(from.joins.iter().map(|join| &join.table))
            .map(|reference| tables.require(&overlay, &reference.name))
            .collect::<SqlResult<_>>()?,
        None => Vec::new(),
    };
    let full_merged = if select.from.as_ref().is_some_and(join::has_full_using) {
        join::merge_full_using(select, &definitions)?
    } else {
        Vec::new()
    };
    let from = select.from.clone();
    let mut joined = match &from {
        Some(from) if !from.joins.is_empty() => Some(join::resolve(from, &definitions, None)?),
        _ => None,
    };
    if let Some(joined) = &mut joined {
        joined.sources.full_merged = full_merged;
    }
    let scope = match (&from, &joined, definitions.first()) {
        (_, Some(joined), _) => Scope::Many(&joined.sources),
        (Some(from), None, Some(table)) => Scope::One(Source {
            table,
            label: from.first.alias.as_deref().unwrap_or(&table.name),
            offset: 0,
        }),
        _ => Scope::empty(),
    };
    let mut correlated = false;
    let mut templates = std::mem::take(&mut prepared.templates);
    let outcome = (|| {
        let overlay = Overlay::new(env.reader, &prepared.temp);
        let inner_env = env.with_reader(&overlay);
        let mut targets: Vec<&mut Expr> = Vec::new();
        for item in &mut select.items {
            if let SelectItem::Expr { expr, .. } = item {
                targets.push(expr);
            }
        }
        targets.extend(select.filter.iter_mut());
        targets.extend(select.having.iter_mut());
        if let Some(from) = &mut select.from {
            for join in &mut from.joins {
                if let JoinCondition::On(expr) = &mut join.condition {
                    targets.push(expr);
                }
            }
        }
        for expr in targets {
            rewrite(
                &inner_env,
                tables,
                expr,
                scope,
                parent,
                ctes,
                &mut templates,
                &mut correlated,
            )?;
        }
        let outputs: Vec<String> = select
            .items
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr {
                    alias: Some(alias), ..
                } => Some(alias.clone()),
                SelectItem::Expr { expr, .. } => Some(crate::eval::output_name(expr)),
                SelectItem::Wildcard { .. } => None,
            })
            .collect();
        let mut others: Vec<&mut Expr> = select.group_by.iter_mut().collect();
        others.extend(select.distinct_on.iter_mut());
        others.extend(select.order_by.iter_mut().map(|item| &mut item.expr));
        others.extend(select.limit.iter_mut());
        others.extend(select.offset.iter_mut());
        for expr in others {
            let parent = parent.filter(|_| !names_an_output(expr, &outputs, scope));
            let mut names_outer = false;
            rewrite(
                &inner_env,
                tables,
                expr,
                scope,
                parent,
                ctes,
                &mut templates,
                &mut names_outer,
            )?;
            if names_outer && parent.is_some() && !env.columns_only {
                return Err(needs_outer_row());
            }
            correlated |= names_outer;
        }
        Ok(())
    })();
    prepared.templates = templates;
    outcome.map(|()| correlated || correlated_from)
}

/// Whether an expression of `ORDER BY`, `GROUP BY` or `LIMIT` takes a column the query's tables
/// do not have from its own select list, which comes before the queries around it.
fn names_an_output(expr: &Expr, outputs: &[String], scope: Scope<'_>) -> bool {
    match &expr.kind {
        ExprKind::Column {
            qualifier: None,
            name,
        } => {
            outputs.contains(name)
                && scope
                    .column(None, name, expr.position)
                    .is_err_and(|error| is_missing(&error))
        }
        _ => children(expr)
            .into_iter()
            .any(|child| names_an_output(child, outputs, scope)),
    }
}

fn prepare_reference(
    env: &Env<'_>,
    tables: &mut TableCache,
    reference: &mut TableReference,
    prepared: &mut Prepared,
    surroundings: Surroundings<'_>,
) -> SqlResult<bool> {
    let ctes = surroundings.ctes;
    if let Some(generated) = reference.generated.take() {
        return prepare_generated(env, tables, reference, *generated, surroundings, prepared);
    }
    if let Some(derived) = reference.derived.take() {
        let (result, correlated) = {
            let overlay = Overlay::new(env.reader, &prepared.temp);
            run_query_within(
                &env.with_reader(&overlay),
                tables,
                &derived.query,
                surroundings.parent,
                ctes,
            )?
        };
        let result = match &derived.hierarchy {
            Some(hierarchy) => crate::hierarchy::expanded(hierarchy, result)?,
            None => result,
        };
        let columns = result.columns.unwrap_or_default();
        let label = reference.alias.as_deref().unwrap_or("unnamed_subquery");
        let temp = prepared.temp.add(
            env.names,
            Intermediate {
                columns: &columns,
                renamed: &derived.column_names,
                label,
                dialect: derived.dialect,
                position: reference.name.position,
            },
            result.rows,
        )?;
        reference.name.text = temp;
        return Ok(correlated);
    }
    if let Some(temp) = find_cte(ctes, &reference.name.text) {
        if reference.alias.is_none() {
            reference.alias = Some(reference.name.text.clone());
        }
        reference.name.text = temp.to_owned();
    }
    Ok(false)
}

struct Surroundings<'s> {
    parent: Option<&'s Outer<'s>>,
    ctes: Option<&'s CteScope<'s>>,
    siblings: &'s [Sibling],
    most_generated_rows: Option<u64>,
    generation_window: Option<(u64, u64)>,
}

fn rows_a_lone_function_needs(select: &Select) -> Option<u64> {
    let from = select.from.as_ref()?;
    let reads_only_a_function = from.joins.is_empty()
        && from
            .first
            .generated
            .as_deref()
            .is_some_and(|generated| matches!(generated, GeneratedTable::Function(_)));
    let keeps_rows_as_they_come = !select.removes_duplicates()
        && select.filter.is_none()
        && select.order_by.is_empty()
        && select.source_row_limit.is_none()
        && !crate::aggregate::is_aggregate_query(select)
        && !crate::set_returning::select_mentions_window(select);
    if !reads_only_a_function || !keeps_rows_as_they_come {
        return None;
    }
    let limit = literal_row_count(select.limit.as_ref()?)?;
    let offset = match &select.offset {
        None => 0,
        Some(offset) => literal_row_count(offset)?,
    };
    Some(limit.saturating_add(offset))
}

fn literal_row_count(expr: &Expr) -> Option<u64> {
    match expr.kind {
        ExprKind::Literal(Literal::Integer(count)) => u64::try_from(count).ok(),
        _ if is_fixed_count(expr) => crate::execute::row_count(Some(expr), "LIMIT")
            .ok()
            .flatten(),
        _ => None,
    }
}

fn is_fixed_count(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Literal(_) | ExprKind::Constant { .. } => true,
        ExprKind::Cast { expr, .. } | ExprKind::Unary(_, expr) => is_fixed_count(expr),
        ExprKind::Binary(
            crate::ast::BinaryOperator::Add
            | crate::ast::BinaryOperator::Subtract
            | crate::ast::BinaryOperator::Multiply,
            left,
            right,
        ) => is_fixed_count(left) && is_fixed_count(right),
        _ => false,
    }
}

struct Sibling {
    labels: Vec<String>,
    table: Option<String>,
}

impl Sibling {
    fn answers_to(&self, qualifier: &str) -> bool {
        self.labels.iter().any(|label| label == qualifier)
            || self
                .table
                .as_deref()
                .and_then(crate::temp_tables::temp_definition)
                .is_some_and(|definition| {
                    crate::temp_tables::part_labels(&definition).contains(&qualifier)
                })
    }
}

fn reference_mut(from: &mut FromClause, index: usize) -> Option<&mut TableReference> {
    match index.checked_sub(1) {
        None => Some(&mut from.first),
        Some(join) => from.joins.get_mut(join).map(|join| &mut join.table),
    }
}

fn may_name_siblings(reference: &TableReference) -> bool {
    matches!(
        reference.generated.as_deref(),
        Some(GeneratedTable::Function(_))
    )
}

fn siblings_of(from: &FromClause, index: usize, ctes: Option<&CteScope<'_>>) -> Vec<Sibling> {
    siblings_where(from, ctes, |other| other != index)
}

fn siblings_where(
    from: &FromClause,
    ctes: Option<&CteScope<'_>>,
    wanted: impl Fn(usize) -> bool,
) -> Vec<Sibling> {
    std::iter::once(&from.first)
        .chain(from.joins.iter().map(|join| &join.table))
        .enumerate()
        .filter(|(other, _)| wanted(*other))
        .map(|(_, reference)| {
            let name = &reference.name.text;
            let readable = reference.derived.is_none()
                && (reference.generated.is_none() || crate::temp_tables::is_temp_table(name));
            Sibling {
                labels: match crate::join_groups::members(reference) {
                    Some(_) => crate::join_groups::labels_of(reference),
                    None => vec![reference.alias.clone().unwrap_or_else(|| name.clone())],
                },
                table: readable.then(|| find_cte(ctes, name).unwrap_or(name).to_owned()),
            }
        })
        .collect()
}

fn column_references<'e>(expr: &'e Expr, found: &mut Vec<(Option<&'e str>, &'e str, usize)>) {
    if let ExprKind::Column { qualifier, name } = &expr.kind {
        found.push((qualifier.as_deref(), name, expr.position));
        return;
    }
    for child in children(expr) {
        column_references(child, found);
    }
}

fn subquery_column_references(expr: &Expr, found: &mut Vec<(Option<String>, String, usize)>) {
    match &expr.kind {
        ExprKind::Column { qualifier, name } => {
            found.push((qualifier.clone(), name.clone(), expr.position));
            return;
        }
        ExprKind::Subquery(subquery) => for_each_select(&subquery.query, &mut |select| {
            for inner in select_expressions(select) {
                subquery_column_references(inner, found);
            }
        }),
        _ => {}
    }
    for child in children(expr) {
        subquery_column_references(child, found);
    }
}

fn names_sibling(
    env: &Env<'_>,
    tables: &mut TableCache,
    prepared: &Prepared,
    siblings: &[Sibling],
    (qualifier, name, position): (Option<&str>, &str, usize),
) -> bool {
    match qualifier {
        Some(qualifier) => siblings.iter().any(|sibling| sibling.answers_to(qualifier)),
        None => {
            let overlay = Overlay::new(env.reader, &prepared.temp);
            siblings.iter().any(|sibling| {
                sibling.table.as_ref().is_some_and(|table| {
                    tables
                        .require(
                            &overlay,
                            &crate::ast::Name {
                                text: table.clone(),
                                position,
                            },
                        )
                        .is_ok_and(|definition| definition.column_index(name).is_some())
                })
            })
        }
    }
}

fn lateral_not_supported(position: usize) -> SqlError {
    SqlError::not_supported(
        "a function in FROM that names another FROM item (LATERAL) is not supported yet",
    )
    .at(position)
}

fn lateral_reference(
    env: &Env<'_>,
    tables: &mut TableCache,
    prepared: &Prepared,
    generated: &GeneratedTable,
    siblings: &[Sibling],
) -> SqlResult<()> {
    if siblings.is_empty() {
        return Ok(());
    }
    let mut references = Vec::new();
    for expr in crate::set_returning::expressions(generated) {
        column_references(expr, &mut references);
    }
    for reference in references {
        if names_sibling(env, tables, prepared, siblings, reference) {
            return Err(lateral_not_supported(reference.2));
        }
    }
    Ok(())
}

fn lateral_through_subquery(
    env: &Env<'_>,
    tables: &mut TableCache,
    prepared: &Prepared,
    generated: &GeneratedTable,
    siblings: &[Sibling],
    error: SqlError,
) -> SqlError {
    let Some(missing_at) = error.position() else {
        return error;
    };
    if siblings.is_empty() || !is_missing(&error) {
        return error;
    }
    if !matches!(generated, GeneratedTable::Function(_)) {
        return error;
    }
    let mut references = Vec::new();
    for expr in crate::set_returning::expressions(generated) {
        subquery_column_references(expr, &mut references);
    }
    let lateral = references.iter().any(|(qualifier, name, position)| {
        *position == missing_at
            && names_sibling(
                env,
                tables,
                prepared,
                siblings,
                (qualifier.as_deref(), name, *position),
            )
    });
    if lateral {
        lateral_not_supported(missing_at)
    } else {
        error
    }
}

fn is_lateral(
    env: &Env<'_>,
    tables: &mut TableCache,
    prepared: &Prepared,
    from: &FromClause,
    index: usize,
    ctes: Option<&CteScope<'_>>,
) -> bool {
    if index == 0 {
        return false;
    }
    let Some(reference) = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|join| &join.table))
        .nth(index)
    else {
        return false;
    };
    if reference
        .derived
        .as_ref()
        .is_some_and(|derived| derived.lateral)
    {
        return true;
    }
    let Some(generated) = reference.generated.as_deref() else {
        return false;
    };
    if !matches!(generated, GeneratedTable::Function(_)) {
        return false;
    }
    let preceding = siblings_where(from, ctes, |other| other < index);
    let mut references = Vec::new();
    for expr in crate::set_returning::expressions(generated) {
        subquery_column_references(expr, &mut references);
    }
    references.iter().any(|(qualifier, name, position)| {
        names_sibling(
            env,
            tables,
            prepared,
            &preceding,
            (qualifier.as_deref(), name, *position),
        )
    })
}

struct LateralSource {
    query: Query,
    label: String,
    renamed: Vec<crate::ast::Name>,
    dialect: Dialect,
    position: usize,
}

fn lateral_source(reference: &TableReference) -> Option<LateralSource> {
    let position = reference.name.position;
    if let Some(derived) = &reference.derived {
        return Some(LateralSource {
            query: derived.query.clone(),
            label: reference
                .alias
                .clone()
                .unwrap_or_else(|| "unnamed_subquery".to_owned()),
            renamed: derived.column_names.clone(),
            dialect: derived.dialect,
            position,
        });
    }
    let generated = reference.generated.as_deref()?;
    let select = Select {
        distinct: false,
        items: vec![SelectItem::Wildcard {
            qualifier: None,
            position,
        }],
        from: Some(FromClause {
            first: TableReference {
                name: reference.name.clone(),
                alias: reference.alias.clone(),
                derived: None,
                generated: Some(Box::new(generated.clone())),
                only: false,
                partition_selection: None,
                system_time: None,
            },
            joins: Vec::new(),
        }),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        source_row_limit: None,
        locking: None,
        grouping_sets: None,
        distinct_on: Vec::new(),
    };
    Some(LateralSource {
        query: Query::of_select(select, position),
        label: reference
            .alias
            .clone()
            .unwrap_or_else(|| reference.name.text.clone()),
        renamed: Vec::new(),
        dialect: Dialect::PostgreSql,
        position,
    })
}

struct LateralKey {
    label: String,
    name: String,
    sql_type: Option<SqlType>,
    has_null: bool,
}

fn lateral_key_name(number: usize) -> String {
    format!(
        "{}lateral key {number}",
        crate::temp_tables::HIDDEN_COLUMN_MARKER
    )
}

struct LateralRows {
    keys: Vec<LateralKey>,
    columns: Vec<OutputColumn>,
    rows: Vec<Vec<Value>>,
    correlated: bool,
}

fn lateral_rows(
    env: &Env<'_>,
    tables: &mut TableCache,
    prior: &FromClause,
    source: &LateralSource,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
    prepared: &Prepared,
) -> SqlResult<LateralRows> {
    let overlay = Overlay::new(env.reader, &prepared.temp);
    let outer_env = env.with_reader(&overlay);
    let definitions: Vec<Arc<TableDefinition>> = std::iter::once(&prior.first)
        .chain(prior.joins.iter().map(|join| &join.table))
        .map(|reference| tables.require(&overlay, &reference.name))
        .collect::<SqlResult<_>>()?;
    let joined = if prior.joins.is_empty() {
        None
    } else {
        Some(join::resolve(prior, &definitions, None)?)
    };
    let first = definitions
        .first()
        .ok_or_else(|| internal("a LATERAL item has nothing before it"))?;
    let scope = match &joined {
        Some(joined) => Scope::Many(&joined.sources),
        None => Scope::One(Source {
            table: first,
            label: prior.first.alias.as_deref().unwrap_or(&first.name),
            offset: 0,
        }),
    };
    let read = RefCell::new(Vec::new());
    let aggregates = RefCell::new(Vec::new());
    let outer = Outer {
        scope,
        next: parent,
        row: None,
        read: &read,
        aggregates: &aggregates,
    };
    let farther = parent.map(Outer::read_counts).unwrap_or_default();
    let mut inner = Prepared::new();
    let attempt = prepare_query(
        &outer_env,
        tables,
        &source.query,
        Some(&outer),
        ctes,
        &mut inner,
    );
    let (planned, columns) = match attempt {
        Err(_) if took_outer_row_need() => {
            let shape_env = Env {
                columns_only: true,
                ..outer_env
            };
            let (shape, _) =
                run_query_within(&shape_env, tables, &source.query, Some(&outer), ctes)?;
            (None, shape.columns.unwrap_or_default())
        }
        attempt => {
            let (query, _) = attempt?;
            let shape_overlay = Overlay::new(&overlay, &inner.temp);
            let shape_env = Env {
                reader: &shape_overlay,
                names: env.names,
                columns_only: true,
            };
            let columns = execute_query(&shape_env, tables, &query, &inner)?
                .columns
                .unwrap_or_default();
            (Some(query), columns)
        }
    };
    if let Some(aggregate) = aggregates.borrow().first() {
        return Err(SqlError::new(
            SqlState::GROUPING_ERROR,
            "aggregate functions are not allowed in FROM clause of their own query level",
        )
        .at(aggregate.position));
    }
    let correlated = parent.is_some_and(|parent| !parent.unknown_reads_since(&farther).is_empty());
    if correlated && !env.columns_only {
        return Err(needs_outer_row());
    }
    let mut offsets: Vec<usize> = read.borrow().clone();
    offsets.sort_unstable();
    offsets.dedup();
    let mut keys = Vec::with_capacity(offsets.len());
    let mut items = Vec::with_capacity(offsets.len());
    for &offset in &offsets {
        let (found, index) = scope
            .source_of(offset)
            .ok_or_else(|| internal("a LATERAL reference lost its column"))?;
        let name = found.table.columns[index].name.clone();
        items.push(SelectItem::Expr {
            expr: Expr {
                kind: ExprKind::Column {
                    qualifier: Some(found.label.to_owned()),
                    name: name.clone(),
                },
                position: source.position,
            },
            alias: None,
        });
        keys.push(LateralKey {
            label: found.label.to_owned(),
            name,
            sql_type: scope.column_type(offset),
            has_null: false,
        });
    }
    if env.columns_only {
        return Ok(LateralRows {
            keys,
            columns,
            rows: Vec::new(),
            correlated,
        });
    }
    let tuples: Vec<Vec<Value>> = if offsets.is_empty() {
        vec![Vec::new()]
    } else {
        let distinct = Select {
            distinct: true,
            items,
            from: Some(prior.clone()),
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            source_row_limit: None,
            locking: None,
            grouping_sets: None,
            distinct_on: Vec::new(),
        };
        run_query_within(
            &outer_env,
            tables,
            &Query::of_select(distinct, source.position),
            parent,
            ctes,
        )?
        .0
        .rows
    };
    for (number, key) in keys.iter_mut().enumerate() {
        key.has_null = tuples
            .iter()
            .any(|tuple| tuple.get(number).is_some_and(Value::is_null));
    }
    let width = scope.width();
    let mut rows = Vec::new();
    let mut memory = WorkMemory::new();
    for tuple in tuples {
        let mut synthetic = vec![Value::Null; width];
        for (&offset, value) in offsets.iter().zip(&tuple) {
            if let Some(slot) = synthetic.get_mut(offset) {
                *slot = value.clone();
            }
        }
        let Some(query) = &planned else {
            let names = TempTableNames::default();
            let known = Outer {
                row: Some(&synthetic),
                ..outer
            };
            let run_env = Env {
                names: &names,
                ..outer_env
            };
            let (result, _) =
                run_query_within(&run_env, tables, &source.query, Some(&known), ctes)?;
            for row in result.rows {
                let mut keyed = tuple.clone();
                keyed.extend(row);
                memory.charge_row(&keyed)?;
                rows.push(keyed);
            }
            continue;
        };
        let mut instance = query.clone();
        for_each_select_mut(&mut instance, &mut |select| {
            for expr in select_expressions_mut(select) {
                substitute(expr, &synthetic, &[]);
            }
        });
        let generated = generated_rows(&mut instance, &overlay, tables)?;
        let base = Overlay::new(&overlay, &inner.temp);
        let instance_overlay;
        let reader: &dyn KeyValueRead = match &generated {
            Some(temp) => {
                instance_overlay = Overlay::new(&base, temp);
                &instance_overlay
            }
            None => &base,
        };
        let run_env = Env {
            reader,
            names: env.names,
            columns_only: false,
        };
        let result = execute_query_enclosed(&run_env, tables, &instance, &inner, vec![synthetic])?;
        for row in result.rows {
            let mut keyed = tuple.clone();
            keyed.extend(row);
            memory.charge_row(&keyed)?;
            rows.push(keyed);
        }
    }
    Ok(LateralRows {
        keys,
        columns,
        rows,
        correlated,
    })
}

/// What preparing a `LATERAL` item left to do: whether it reads the queries around it, and the
/// condition that joins its rows to those they were made for when its `JOIN` can't hold it.
struct PreparedLateral {
    correlated: bool,
    condition: Option<Expr>,
}

fn prepare_lateral(
    env: &Env<'_>,
    tables: &mut TableCache,
    from: &mut FromClause,
    index: usize,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
    prepared: &mut Prepared,
) -> SqlResult<PreparedLateral> {
    let Some(join_at) = index.checked_sub(1) else {
        return Ok(PreparedLateral {
            correlated: false,
            condition: None,
        });
    };
    let kind = from
        .joins
        .get(join_at)
        .map(|join| join.kind)
        .ok_or_else(|| internal("a LATERAL item lost its join"))?;
    let source = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|join| &join.table))
        .nth(index)
        .and_then(lateral_source)
        .ok_or_else(|| internal("a LATERAL item lost its query"))?;
    let earlier = from.joins.get(..join_at).unwrap_or(&[]);
    let group_starts_at = earlier
        .iter()
        .rposition(|join| join.kind == crate::ast::JoinKind::Comma)
        .map_or(0, |at| at + 1);
    let is_outer = |join: &Join| {
        matches!(
            join.kind,
            crate::ast::JoinKind::Right | crate::ast::JoinKind::Full
        )
    };
    let widens_an_outer_join = earlier
        .iter()
        .skip_while(|join| join.kind != crate::ast::JoinKind::Comma)
        .any(is_outer);
    let ends_its_group = !from
        .joins
        .get(join_at + 1..)
        .unwrap_or(&[])
        .iter()
        .take_while(|join| join.kind != crate::ast::JoinKind::Comma)
        .any(is_outer);
    let group_labels: Vec<String> = std::iter::once(&from.first)
        .chain(from.joins.iter().map(|join| &join.table))
        .take(index)
        .skip(group_starts_at)
        .map(|reference| {
            reference
                .alias
                .clone()
                .unwrap_or_else(|| reference.name.text.clone())
        })
        .collect();
    let prior = FromClause {
        first: from.first.clone(),
        joins: earlier.to_vec(),
    };
    let built = lateral_rows(env, tables, &prior, &source, parent, ctes, prepared)?;
    if !built.keys.is_empty()
        && matches!(
            kind,
            crate::ast::JoinKind::Right | crate::ast::JoinKind::Full
        )
    {
        return Err(SqlError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            format!(
                "invalid reference to FROM-clause entry for table \"{}\"",
                source.label
            ),
        )
        .with_hint("The combining JOIN type must be INNER or LEFT for a LATERAL reference.")
        .at(source.position));
    }
    let stays_in_its_group = kind != crate::ast::JoinKind::Comma
        && built
            .keys
            .iter()
            .all(|key| group_labels.contains(&key.label));
    let joins_in_where = widens_an_outer_join && !stays_in_its_group;
    let may_join_in_where = matches!(
        kind,
        crate::ast::JoinKind::Comma | crate::ast::JoinKind::Cross | crate::ast::JoinKind::Inner
    ) && ends_its_group;
    if !built.keys.is_empty() && joins_in_where && !may_join_in_where {
        return Err(SqlError::not_supported(
            "a LATERAL item of an outer join that reads a FROM item before the comma, after a RIGHT or FULL join",
        )
        .with_hint("Put the RIGHT or FULL join in a subquery.")
        .at(source.position));
    }
    let correlated = built.correlated;
    let mut columns = Vec::with_capacity(built.keys.len() + built.columns.len());
    let mut renamed = Vec::with_capacity(built.keys.len() + source.renamed.len());
    for (number, key) in built.keys.iter().enumerate() {
        let name = lateral_key_name(number);
        columns.push(OutputColumn {
            name: name.clone(),
            sql_type: key.sql_type,
        });
        renamed.push(crate::ast::Name {
            text: name,
            position: source.position,
        });
    }
    columns.extend(built.columns);
    if !source.renamed.is_empty() || !built.keys.is_empty() {
        renamed.extend(source.renamed.iter().cloned());
    }
    let temp = prepared.temp.add(
        env.names,
        Intermediate {
            columns: &columns,
            renamed: &renamed,
            label: &source.label,
            dialect: source.dialect,
            position: source.position,
        },
        built.rows,
    )?;
    if let Some(reference) = reference_mut(from, index) {
        reference.name.text = temp;
        reference.alias = Some(source.label.clone());
        reference.derived = None;
        reference.generated = None;
    }
    if built.keys.is_empty() {
        return Ok(PreparedLateral {
            correlated,
            condition: None,
        });
    }
    let position = source.position;
    let mut conditions: Vec<Expr> = Vec::with_capacity(built.keys.len() + 1);
    for (number, key) in built.keys.iter().enumerate() {
        let left = Expr {
            kind: ExprKind::Column {
                qualifier: Some(key.label.clone()),
                name: key.name.clone(),
            },
            position,
        };
        let right = Expr {
            kind: ExprKind::Column {
                qualifier: Some(source.label.clone()),
                name: lateral_key_name(number),
            },
            position,
        };
        conditions.push(Expr {
            kind: if key.has_null {
                ExprKind::IsDistinctFrom {
                    left: Box::new(left),
                    right: Box::new(right),
                    negated: true,
                }
            } else {
                ExprKind::Binary(BinaryOperator::Equal, Box::new(left), Box::new(right))
            },
            position,
        });
    }
    let all_of = |mut conditions: Vec<Expr>| match conditions.len() {
        1 => conditions.remove(0),
        _ => Expr {
            kind: ExprKind::And(conditions),
            position,
        },
    };
    if joins_in_where {
        return Ok(PreparedLateral {
            correlated,
            condition: Some(all_of(conditions)),
        });
    }
    if !widens_an_outer_join {
        for join in from.joins.iter_mut().take(join_at) {
            if join.kind == crate::ast::JoinKind::Comma {
                join.kind = crate::ast::JoinKind::Cross;
            }
        }
    }
    if let Some(join) = from.joins.get_mut(join_at) {
        if matches!(
            join.kind,
            crate::ast::JoinKind::Comma | crate::ast::JoinKind::Cross
        ) {
            join.kind = crate::ast::JoinKind::Inner;
        }
        match std::mem::replace(&mut join.condition, JoinCondition::Always) {
            JoinCondition::On(on) => {
                conditions.insert(0, on);
                join.condition = JoinCondition::On(all_of(conditions));
            }
            JoinCondition::Always => join.condition = JoinCondition::On(all_of(conditions)),
            by_name => {
                join.condition = by_name;
                join.lateral_keys = Some(all_of(conditions));
            }
        }
    }
    Ok(PreparedLateral {
        correlated,
        condition: None,
    })
}

enum Filling {
    Rows(crate::set_returning::GeneratedRows),
    Streamed {
        columns: Vec<crate::session::OutputColumn>,
        function: crate::set_returning::BoundFunction,
    },
}

fn prepare_generated(
    env: &Env<'_>,
    tables: &mut TableCache,
    reference: &mut TableReference,
    mut generated: GeneratedTable,
    surroundings: Surroundings<'_>,
    prepared: &mut Prepared,
) -> SqlResult<bool> {
    let Surroundings {
        parent,
        ctes,
        siblings,
        most_generated_rows,
        generation_window,
    } = surroundings;
    let alias_given = reference.alias.is_some();
    let label = reference
        .alias
        .clone()
        .unwrap_or_else(|| reference.name.text.clone());
    let position = reference.name.position;
    crate::set_returning::refuse_nested_in_from(&generated)?;
    let mut deferred = false;
    let mut names_outer = false;
    let built = match &mut generated {
        GeneratedTable::Expansion(expansion) => {
            let (inner, correlated) = {
                let overlay = Overlay::new(env.reader, &prepared.temp);
                run_query_within(
                    &env.with_reader(&overlay),
                    tables,
                    &expansion.query,
                    parent,
                    ctes,
                )?
            };
            names_outer = correlated;
            Filling::Rows(crate::set_returning::expanded(
                expansion,
                inner,
                &Correlation::new(env, &[]),
            )?)
        }
        GeneratedTable::Catalog(relation) => Filling::Rows(crate::pg_catalog::generated_rows(
            env.reader,
            *relation,
            env.columns_only,
        )?),
        GeneratedTable::Variable(name) => Filling::Rows(crate::table_variables::generated_rows(
            name,
            env.columns_only,
        )?),
        GeneratedTable::SystemColumns(name) => {
            Filling::Rows(crate::system_columns::generated_rows(
                env.reader,
                tables,
                name,
                env.columns_only,
                None,
            )?)
        }
        GeneratedTable::SystemColumnsAt(name, rowid) => {
            Filling::Rows(crate::system_columns::generated_rows(
                env.reader,
                tables,
                name,
                env.columns_only,
                Some(*rowid),
            )?)
        }
        GeneratedTable::Sequence(name) => Filling::Rows(crate::sequences::relation_rows(
            env.reader,
            name,
            env.columns_only,
        )?),
        GeneratedTable::Values(_) | GeneratedTable::Function(_) => {
            lateral_reference(env, tables, prepared, &generated, siblings)?;
            let mut correlated = false;
            {
                let overlay = Overlay::new(env.reader, &prepared.temp);
                let inner_env = env.with_reader(&overlay);
                let mut templates = Vec::new();
                let rewritten = crate::set_returning::expressions_mut(&mut generated)
                    .into_iter()
                    .try_for_each(|expr| {
                        rewrite(
                            &inner_env,
                            tables,
                            expr,
                            Scope::empty(),
                            parent,
                            ctes,
                            &mut templates,
                            &mut correlated,
                        )
                        .map(drop)
                    });
                if let Err(error) = rewritten {
                    return Err(lateral_through_subquery(
                        env, tables, prepared, &generated, siblings, error,
                    ));
                }
                if !templates.is_empty() && !env.columns_only {
                    return Err(needs_outer_row());
                }
            }
            deferred = correlated;
            let evaluator = Evaluator {
                scope: Scope::empty(),
                row: &[],
                correlation: None,
            };
            match &generated {
                GeneratedTable::Function(function) if correlated || env.columns_only => {
                    Filling::Rows(crate::set_returning::GeneratedRows::empty(
                        deferred_function_columns(
                            env.reader,
                            tables,
                            function,
                            &label,
                            alias_given,
                        )?,
                    ))
                }
                GeneratedTable::Values(list) if correlated || env.columns_only => {
                    Filling::Rows(crate::set_returning::GeneratedRows::empty(
                        crate::set_returning::values_columns(list, Scope::empty())?,
                    ))
                }
                GeneratedTable::Function(function) if !function.together.is_empty() => {
                    let columns = columns_together(
                        env.reader,
                        tables,
                        function,
                        alias_given.then_some(label.as_str()),
                    )?;
                    let rows = rows_together(env.reader, tables, function, &evaluator)?;
                    Filling::Rows(crate::set_returning::GeneratedRows::of(columns, rows)?)
                }
                GeneratedTable::Function(function) => {
                    let bound = crate::set_returning::bind_function(function, &evaluator)?;
                    bound.prepare(env.reader)?;
                    Filling::Streamed {
                        columns: bound.columns(function, &label, alias_given),
                        function: bound,
                    }
                }
                GeneratedTable::Values(list) => {
                    Filling::Rows(crate::set_returning::values_rows(list, &evaluator)?)
                }
                GeneratedTable::Expansion(_)
                | GeneratedTable::Catalog(_)
                | GeneratedTable::Variable(_)
                | GeneratedTable::Sequence(_)
                | GeneratedTable::SystemColumns(_)
                | GeneratedTable::SystemColumnsAt(..) => {
                    Filling::Rows(crate::set_returning::GeneratedRows::empty(Vec::new()))
                }
            }
        }
    };
    let renamed = match &generated {
        GeneratedTable::Function(function) => function.column_names.clone(),
        GeneratedTable::Values(list) => list.column_names.clone(),
        GeneratedTable::Expansion(_)
        | GeneratedTable::Catalog(_)
        | GeneratedTable::Variable(_)
        | GeneratedTable::Sequence(_)
        | GeneratedTable::SystemColumns(_)
        | GeneratedTable::SystemColumnsAt(..) => Vec::new(),
    };
    let (columns, rows, streamed, charge) = match built {
        Filling::Rows(built) => (built.columns, built.rows, None, Some(built.charge)),
        Filling::Streamed { columns, function } => (columns, Vec::new(), Some(function), None),
    };
    let shape = Intermediate {
        columns: &columns,
        renamed: &renamed,
        label: &label,
        dialect: Dialect::PostgreSql,
        position,
    };
    let temp = match streamed {
        Some(function) => {
            prepared
                .temp
                .add_streamed(env.names, shape, |store| match generation_window {
                    Some((skip, take)) => {
                        let was_last = function.generate_window(skip, take, store)?;
                        WINDOW_WAS_LAST.with(|last| last.set(was_last));
                        Ok(())
                    }
                    None => function.generate_at_most(most_generated_rows, store),
                })?
        }
        None => prepared.temp.add(env.names, shape, rows)?,
    };
    drop(charge);
    reference.name.text = temp;
    reference.alias = Some(label);
    if deferred {
        reference.generated = Some(Box::new(generated));
    }
    Ok(deferred || names_outer)
}

fn is_missing(error: &SqlError) -> bool {
    error.state() == SqlState::UNDEFINED_COLUMN || error.state() == SqlState::UNDEFINED_TABLE
}

#[allow(clippy::too_many_arguments)]
fn rewrite(
    env: &Env<'_>,
    tables: &mut TableCache,
    expr: &mut Expr,
    scope: Scope<'_>,
    parent: Option<&Outer<'_>>,
    ctes: Option<&CteScope<'_>>,
    templates: &mut Vec<Template>,
    correlated: &mut bool,
) -> SqlResult<()> {
    match &mut expr.kind {
        ExprKind::Column { qualifier, name } => {
            if parent.is_none() {
                return Ok(());
            }
            let Err(error) = scope.column(qualifier.as_deref(), name, expr.position) else {
                return Ok(());
            };
            if !is_missing(&error) {
                return Ok(());
            }
            let mut farther = parent;
            let mut depth = 1;
            while let Some(level) = farther {
                let merged = match level.scope {
                    Scope::Many(sources) if qualifier.is_none() => sources
                        .full_merged
                        .iter()
                        .find(|(merged, _)| merged == name)
                        .map(|(_, merged)| merged.clone()),
                    _ => None,
                };
                if let Some(merged) = merged {
                    *expr = merged;
                    return rewrite(
                        env, tables, expr, scope, parent, ctes, templates, correlated,
                    );
                }
                if let Ok(index) = level
                    .scope
                    .column(qualifier.as_deref(), name, expr.position)
                {
                    level.read.borrow_mut().push(index);
                    let sql_type = level.scope.column_type(index);
                    expr.kind = match level.row {
                        Some(row) => ExprKind::Constant {
                            value: row.get(index).cloned().unwrap_or(Value::Null),
                            sql_type,
                        },
                        None => {
                            *correlated = true;
                            ExprKind::OuterColumn {
                                index,
                                sql_type,
                                depth,
                            }
                        }
                    };
                    return Ok(());
                }
                farther = level.next;
                depth += 1;
            }
            Ok(())
        }
        ExprKind::Aggregate {
            argument: Some(argument),
            ..
        } => {
            if let Some(parent) = parent
                && let Some(depth) = query_of_aggregate(argument, scope, parent)
            {
                *expr = value_of_outer_aggregate(expr, parent, depth, correlated)?;
                return Ok(());
            }
            rewrite(
                env, tables, argument, scope, parent, ctes, templates, correlated,
            )
        }
        ExprKind::Subquery(subquery) => {
            if let Some(operand) = subquery.test.operand_mut() {
                rewrite(
                    env, tables, operand, scope, parent, ctes, templates, correlated,
                )?;
            }
            let read = RefCell::new(Vec::new());
            let aggregates = RefCell::new(Vec::new());
            let outer = Outer {
                scope,
                next: parent,
                row: None,
                read: &read,
                aggregates: &aggregates,
            };
            if prepare_subquery(env, tables, subquery, &outer, ctes, templates)? {
                *correlated = true;
            }
            subquery.outer_aggregates = aggregates.into_inner();
            for aggregate in &mut subquery.outer_aggregates {
                rewrite(
                    env, tables, aggregate, scope, parent, ctes, templates, correlated,
                )?;
            }
            Ok(())
        }
        _ => {
            for child in children_mut(expr) {
                rewrite(
                    env, tables, child, scope, parent, ctes, templates, correlated,
                )?;
            }
            Ok(())
        }
    }
}

/// How many queries out an aggregate over `argument` belongs: to the nearest query that has one of
/// the columns it names. `None` is the subquery's own.
fn query_of_aggregate(argument: &Expr, scope: Scope<'_>, parent: &Outer<'_>) -> Option<usize> {
    if mentions_query(argument) {
        return None;
    }
    let mut columns = Vec::new();
    column_references(argument, &mut columns);
    let levels = parent.levels();
    let mut nearest: Option<usize> = None;
    for (qualifier, name, position) in columns {
        match scope.column(qualifier, name, position) {
            Err(error) if is_missing(&error) => {}
            _ => return None,
        }
        let found = levels
            .iter()
            .position(|level| level.scope.column(qualifier, name, position).is_ok())?;
        nearest = Some(nearest.map_or(found + 1, |known| known.min(found + 1)));
    }
    nearest
}

fn mentions_query(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Subquery(_)) || children(expr).into_iter().any(mentions_query)
}

/// The value of an aggregate that belongs to the query `depth` out, as a column after that
/// query's own.
fn value_of_outer_aggregate(
    aggregate: &Expr,
    parent: &Outer<'_>,
    depth: usize,
    correlated: &mut bool,
) -> SqlResult<Expr> {
    let levels = parent.levels();
    let level = depth
        .checked_sub(1)
        .and_then(|at| levels.get(at))
        .ok_or_else(|| internal("the query an aggregate belongs to is missing"))?;
    let shape = crate::aggregate::shape_of(aggregate);
    let mut known = level.aggregates.borrow_mut();
    let at = known
        .iter()
        .position(|other| crate::aggregate::shape_of(other) == shape)
        .unwrap_or_else(|| {
            known.push(aggregate.clone());
            known.len() - 1
        });
    let index = level.scope.width() + at;
    level.read.borrow_mut().push(index);
    let sql_type = crate::aggregate::aggregate_type(aggregate, level.scope);
    let kind = match level.row {
        Some(row) => ExprKind::Constant {
            value: row.get(index).cloned().unwrap_or(Value::Null),
            sql_type,
        },
        None => {
            *correlated = true;
            ExprKind::OuterColumn {
                index,
                sql_type,
                depth,
            }
        }
    };
    Ok(Expr {
        kind,
        position: aggregate.position,
    })
}

fn row_cap(subquery: &Subquery) -> Option<i64> {
    match subquery.test {
        SubqueryTest::Exists => Some(1),
        SubqueryTest::Scalar | SubqueryTest::RowCompare { .. }
            if subquery.dialect == Dialect::Sqlite =>
        {
            Some(1)
        }
        SubqueryTest::Scalar | SubqueryTest::RowCompare { .. } => Some(2),
        _ => None,
    }
}

fn with_cap(mut query: Query, cap: Option<i64>) -> Query {
    let Some(cap) = cap else {
        return query;
    };
    let literal = Expr {
        kind: ExprKind::Literal(Literal::Integer(cap)),
        position: query.position,
    };
    match &mut query.body {
        SetExpr::Select(select) if query.with.is_empty() && query.limit.is_none() => {
            if select.limit.is_none() {
                select.limit = Some(literal);
            }
        }
        _ => {
            if query.limit.is_none() {
                query.limit = Some(literal);
            }
        }
    }
    query
}

fn subquery_columns_error(dialect: Dialect, count: usize, position: usize) -> SqlError {
    let error = if dialect == Dialect::Sqlite {
        SqlError::new(
            SqlState::SYNTAX_ERROR,
            format!("sub-select returns {count} columns - expected 1"),
        )
    } else {
        SqlError::new(
            SqlState::SYNTAX_ERROR,
            "subquery must return only one column",
        )
    };
    error.at(position)
}

fn check_subquery_width(subquery: &Subquery, result: &QueryResult) -> SqlResult<()> {
    let count = result.columns.as_ref().map_or(0, Vec::len);
    if let Some(fields) = row_operand(&subquery.test) {
        if count != fields.len() {
            return Err(crate::row_values::subquery_width_error(
                subquery.dialect,
                count,
                fields.len(),
                subquery.query.position,
            ));
        }
    } else if count != 1 && !matches!(subquery.test, SubqueryTest::Exists) {
        return Err(subquery_columns_error(
            subquery.dialect,
            count,
            subquery.query.position,
        ));
    }
    Ok(())
}

/// Prepares a correlated subquery whose `FROM`, `WITH`, `ORDER BY` or `LIMIT` names the queries
/// around it: only its columns are found now, and it is prepared and run again for each row.
fn prepare_for_each_row(
    env: &Env<'_>,
    tables: &mut TableCache,
    subquery: &mut Subquery,
    query: Query,
    outer: &Outer<'_>,
    ctes: Option<&CteScope<'_>>,
    templates: &mut Vec<Template>,
) -> SqlResult<bool> {
    let before = outer.read_counts();
    let shape_env = Env {
        columns_only: true,
        ..*env
    };
    let (shape, _) = run_query_within(&shape_env, tables, &query, Some(outer), ctes)?;
    check_subquery_width(subquery, &shape)?;
    let sql_type = SubqueryRows::from_result(shape, &subquery.test)?.sql_type;
    let read = outer.unknown_reads_since(&before);
    let reaches_beyond = read.iter().any(|&(depth, _)| depth >= 2);
    let reads: Arc<[usize]> = read
        .iter()
        .filter(|&&(depth, _)| depth == 1)
        .map(|&(_, index)| index)
        .collect();
    templates.push(Template {
        query,
        prepared: Prepared::new(),
        outer: read,
        test: subquery.test.clone(),
        lookup: None,
        surrounding: Some(Surrounding::of(outer, ctes)),
        seen_from: env
            .columns_only
            .then(|| Arc::new(Surrounding::of(outer, ctes))),
    });
    subquery.state = SubqueryState::Correlated {
        template: templates.len() - 1,
        sql_type,
        reads,
        grouped: None,
    };
    Ok(reaches_beyond)
}

fn prepare_subquery(
    env: &Env<'_>,
    tables: &mut TableCache,
    subquery: &mut Subquery,
    outer: &Outer<'_>,
    ctes: Option<&CteScope<'_>>,
    templates: &mut Vec<Template>,
) -> SqlResult<bool> {
    let query = with_cap(subquery.query.clone(), row_cap(subquery));
    let seen_from = env
        .columns_only
        .then(|| Arc::new(Surrounding::of(outer, ctes)));
    let mut inner = Prepared::new();
    let attempt = prepare_query(env, tables, &query, Some(outer), ctes, &mut inner);
    let (query, correlated) = match attempt {
        Err(_) if took_outer_row_need() => {
            return prepare_for_each_row(env, tables, subquery, query, outer, ctes, templates);
        }
        attempt => attempt?,
    };
    let overlay = Overlay::new(env.reader, &inner.temp);
    let inner_env = Env {
        reader: &overlay,
        names: env.names,
        columns_only: env.columns_only || correlated,
    };
    let mut run = || execute_query(&inner_env, tables, &query, &inner);
    let result = if inner_env.columns_only {
        run()?
    } else {
        crate::step_times::measure_subplan(subquery.query.position, run, |result: &QueryResult| {
            result.rows.len()
        })?
    };
    check_subquery_width(subquery, &result)?;
    let rows = SubqueryRows::from_result(result, &subquery.test)?;
    if correlated {
        let mut outer = Vec::new();
        for_each_select(&query, &mut |select| {
            for expr in select_expressions(select) {
                collect_outer(expr, &mut outer);
            }
        });
        for template in &inner.templates {
            for &(depth, index) in &template.outer {
                if depth >= 2 && !outer.contains(&(depth - 1, index)) {
                    outer.push((depth - 1, index));
                }
            }
        }
        let reaches_beyond = outer.iter().any(|&(depth, _)| depth >= 2);
        let reads: Arc<[usize]> = outer
            .iter()
            .filter(|&&(depth, _)| depth == 1)
            .map(|&(_, index)| index)
            .collect();
        let sql_type = rows.sql_type;
        let lookup = match lookup_shape(&subquery.test) {
            Some(shape) if !env.columns_only && !reaches_beyond => {
                let keys_env = Env {
                    reader: &overlay,
                    names: env.names,
                    columns_only: false,
                };
                build_lookup(&keys_env, tables, &query, &inner, shape, sql_type)?
            }
            _ => None,
        };
        templates.push(Template {
            query,
            prepared: inner,
            outer,
            test: subquery.test.clone(),
            lookup,
            surrounding: None,
            seen_from,
        });
        subquery.state = SubqueryState::Correlated {
            template: templates.len() - 1,
            sql_type,
            reads,
            grouped: None,
        };
        return Ok(reaches_beyond);
    }
    subquery.state = SubqueryState::Rows(Arc::new(rows));
    Ok(false)
}

pub(crate) fn output_column(expr: &Expr) -> Option<OutputColumn> {
    let ExprKind::Subquery(subquery) = &expr.kind else {
        return None;
    };
    Some(OutputColumn {
        name: match subquery.test {
            SubqueryTest::Scalar => first_column_name(&subquery.query)?,
            SubqueryTest::Exists => "exists".to_owned(),
            SubqueryTest::Array => "array".to_owned(),
            _ => return None,
        },
        sql_type: result_type(subquery),
    })
}
