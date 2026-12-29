//! Tables an embedding program supplies, as SQLite's virtual tables: a module makes or opens a
//! table by its arguments, and the table answers its rows and takes changes. `CREATE VIRTUAL
//! TABLE name USING module(arguments)` keeps the statement's text in the database; a module that
//! allows it is also a table-valued function, `FROM module(arguments)`.

use crate::Dialect;
use crate::ast::{
    BinaryOperator, Expr, ExprKind, GeneratedTable, Literal, Name, TableFunction, TableReference,
};
use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::lexer::{TokenKind, tokenize_in};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};
use std::sync::Arc;

const VIRTUAL_TABLE_SPACE: u8 = 0x2F;
/// The internal table function that a table of the program's is read through.
pub(crate) const FUNCTION: &str = "sqlite_native_table";
/// Its declaration, beside the pragmas'.
pub(crate) const DECLARATION: &str = "~!sqlite_native_table(call any*) given\n";
const HIDDEN: &str = "\u{2}h:";
const ROWID: &str = "\u{2}rowid";

/// A column of a program's table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeColumn {
    /// Its name.
    pub name: String,
    /// The type it was declared with, as written.
    pub declared_type: String,
    /// Whether `*` leaves it out; a table-valued function's arguments fill the hidden columns.
    pub hidden: bool,
}

/// How a query compares a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeOperator {
    /// `=`
    Equal,
    /// `>`
    Greater,
    /// `>=`
    GreaterOrEqual,
    /// `<`
    Less,
    /// `<=`
    LessOrEqual,
    /// `MATCH`
    Match,
    /// `LIKE`
    Like,
    /// `GLOB`
    Glob,
}

const OPERATORS: [NativeOperator; 8] = [
    NativeOperator::Equal,
    NativeOperator::Greater,
    NativeOperator::GreaterOrEqual,
    NativeOperator::Less,
    NativeOperator::LessOrEqual,
    NativeOperator::Match,
    NativeOperator::Like,
    NativeOperator::Glob,
];

/// A comparison every row a query wants meets. A table may use it to find fewer rows; the query
/// checks each row again.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeConstraint {
    /// The column's place, `None` for the rowid.
    pub column: Option<usize>,
    /// The comparison.
    pub operator: NativeOperator,
    /// What it is compared with.
    pub value: Value,
}

/// A change to a program's table.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeChange {
    /// A new row, with a rowid when the statement gave one.
    Insert {
        /// The rowid.
        rowid: Option<i64>,
        /// The row's values, a NULL for each column left out.
        values: Vec<Value>,
        /// What the statement asks for when the row is in the way of another.
        on_conflict: NativeConflict,
    },
    /// A row changed.
    Update {
        /// Its rowid before.
        rowid: i64,
        /// Its rowid after.
        new_rowid: i64,
        /// Its values after.
        values: Vec<Value>,
        /// What the statement asks for when the row is in the way of another.
        on_conflict: NativeConflict,
    },
    /// The row with this rowid is gone.
    Delete(i64),
}

/// `OR ROLLBACK`, `OR IGNORE` and the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NativeConflict {
    /// Undo the statement, the default.
    #[default]
    Abort,
    /// Undo the transaction.
    Rollback,
    /// Leave the row out.
    Ignore,
    /// Stop, keeping the rows before it.
    Fail,
    /// Remove the row in the way.
    Replace,
}

/// Where a transaction that changed a program's table stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeTransactionStep {
    /// The first change of the transaction is about to be made.
    Begin,
    /// The transaction is about to commit.
    Sync,
    /// It has committed.
    Commit,
    /// It was rolled back.
    Rollback,
}

/// Takes a row's rowid and values; answers whether to go on.
pub type NativeRowSink<'s> = dyn FnMut(i64, Vec<Value>) -> bool + 's;

/// A table the program supplies.
pub trait NativeTable: Send + Sync {
    /// Its columns.
    fn columns(&self) -> Vec<NativeColumn>;

    /// Sends its rows to `sink` until it answers `false`.
    ///
    /// # Errors
    /// A message that fails the statement.
    fn rows(
        &self,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> Result<(), String>;

    /// Makes a change and answers the row's rowid.
    ///
    /// # Errors
    /// A message that fails the statement; a table that is not changed this way refuses.
    fn change(&self, _change: &NativeChange) -> Result<i64, String> {
        Err("table may not be modified".to_owned())
    }

    /// Follows a transaction that changed the table.
    ///
    /// # Errors
    /// A message that keeps the transaction from committing.
    fn transaction(&self, _step: NativeTransactionStep) -> Result<(), String> {
        Ok(())
    }

    /// The table is dropped, and what the program keeps for it goes.
    ///
    /// # Errors
    /// A message that fails the `DROP TABLE`.
    fn dropped(&self) -> Result<(), String> {
        Ok(())
    }

    /// The table has a new name.
    ///
    /// # Errors
    /// A message that fails the `ALTER TABLE`.
    fn renamed(&self, _name: &str) -> Result<(), String> {
        Ok(())
    }
}

/// The text of a `CREATE VIRTUAL TABLE` with the table's name replaced.
pub(crate) fn renamed_text(text: &str, name: &str) -> Option<String> {
    let tokens = tokenize_in(text, Dialect::Sqlite).ok()?;
    let using = tokens.iter().position(
        |token| matches!(&token.kind, TokenKind::Word(word) if word.eq_ignore_ascii_case("using")),
    )?;
    let old = tokens.get(using.checked_sub(1)?)?;
    Some(format!(
        "{}\"{}\"{}",
        &text[..old.start],
        name.replace('"', "\"\""),
        &text[old.end..]
    ))
}

/// Makes and opens tables of one kind.
pub trait NativeModule: Send + Sync {
    /// Makes the table `name` when `creates`, or opens one made before, from the arguments of
    /// `USING module(arguments)` as they are written.
    ///
    /// # Errors
    /// A message that fails the statement.
    fn open(
        &self,
        name: &str,
        arguments: &[String],
        creates: bool,
    ) -> Result<Arc<dyn NativeTable>, String>;

    /// Whether the module's name is itself a table, made without `CREATE VIRTUAL TABLE`.
    fn is_eponymous(&self) -> bool {
        false
    }

    /// Whether the module only is a table by its own name, and `CREATE VIRTUAL TABLE` with it is
    /// refused.
    fn only_eponymous(&self) -> bool {
        false
    }
}

pub(crate) fn failed(message: String) -> SqlError {
    SqlError::new(SqlState::EXTERNAL_ROUTINE_EXCEPTION, message).with_sqlite_code(1)
}

pub(crate) fn key_of(name: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(VIRTUAL_TABLE_SPACE);
    key.extend_from_slice(name.as_bytes());
    key
}

/// Every virtual table the database keeps: its name and its `CREATE VIRTUAL TABLE` text.
pub(crate) fn every(reader: &dyn KeyValueRead) -> SqlResult<Vec<(String, String)>> {
    let prefix = key_of("");
    let mut tables = Vec::new();
    reader.scan(
        &prefix,
        &prefix_end(&prefix),
        ScanDirection::Forward,
        &mut |key, value| {
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            tables.push((text(&key[prefix.len()..]), text(value)));
            Ok(true)
        },
    )?;
    Ok(tables)
}

/// Whether a key of the store keeps a virtual table's text.
pub(crate) fn is_record_space(space: u8) -> bool {
    space == VIRTUAL_TABLE_SPACE
}

pub(crate) fn text_of(reader: &dyn KeyValueRead, name: &str) -> SqlResult<Option<String>> {
    Ok(reader
        .get(&key_of(name))?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

pub(crate) fn record(writer: &mut dyn KeyValueWrite, name: &str, text: &str) -> SqlResult<()> {
    writer.put(&key_of(name), text.as_bytes())
}

/// The module a `CREATE VIRTUAL TABLE` names and its arguments as written.
pub(crate) fn module_and_arguments(text: &str) -> Option<(String, Vec<String>)> {
    let tokens = tokenize_in(text, Dialect::Sqlite).ok()?;
    let using = tokens.iter().position(
        |token| matches!(&token.kind, TokenKind::Word(word) if word.eq_ignore_ascii_case("using")),
    )?;
    let module = match &tokens.get(using + 1)?.kind {
        TokenKind::Word(word) => word.to_ascii_lowercase(),
        TokenKind::QuotedIdentifier(name) => name.to_ascii_lowercase(),
        _ => return None,
    };
    let mut arguments = Vec::new();
    if tokens
        .get(using + 2)
        .is_none_or(|token| token.kind != TokenKind::LeftParen)
    {
        return Some((module, arguments));
    }
    let mut depth = 0usize;
    let mut start = tokens[using + 2].end;
    for token in tokens.get(using + 2..)? {
        match token.kind {
            TokenKind::LeftParen => depth += 1,
            TokenKind::RightParen => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    arguments.push(text.get(start..token.start)?.trim().to_owned());
                    break;
                }
            }
            TokenKind::Comma if depth == 1 => {
                arguments.push(text.get(start..token.start)?.trim().to_owned());
                start = token.end;
            }
            TokenKind::End => return None,
            _ => {}
        }
    }
    if arguments == [""] {
        arguments.clear();
    }
    Some((module, arguments))
}

/// The program's table called `name`, opened on this connection's first use of it: one the
/// database keeps, or a module's own.
pub(crate) fn opened(
    reader: Option<&dyn KeyValueRead>,
    name: &str,
) -> SqlResult<Option<Arc<dyn NativeTable>>> {
    if let Some(table) = crate::native_functions::opened_table(name) {
        return Ok(Some(table));
    }
    let text = match reader {
        Some(reader) => text_of(reader, name)?,
        None => None,
    };
    let table = match text {
        Some(text) => {
            let Some((module_name, arguments)) = module_and_arguments(&text) else {
                return Ok(None);
            };
            let Some(module) = crate::native_functions::module(&module_name) else {
                return Err(no_such_module(&module_name));
            };
            module.open(name, &arguments, false).map_err(failed)?
        }
        None => match crate::native_functions::module(name) {
            Some(module) if module.is_eponymous() => {
                module.open(name, &[], false).map_err(failed)?
            }
            _ => return Ok(None),
        },
    };
    crate::native_functions::keep_table(name, &table);
    Ok(Some(table))
}

pub(crate) fn no_such_module(name: &str) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("no such module: {name}"),
    )
    .with_sqlite_code(1)
}

fn shown_columns(table: &dyn NativeTable) -> (Vec<Name>, Vec<SqlType>) {
    let name = |text: String| Name { text, position: 0 };
    let mut names = Vec::new();
    let mut types = Vec::new();
    for column in table.columns() {
        let lowered = column.name.to_lowercase();
        names.push(name(if column.hidden {
            format!("{HIDDEN}{lowered}")
        } else {
            lowered
        }));
        types.push(SqlType::Dynamic(crate::parser::affinity_of(
            &column.declared_type,
        )));
    }
    names.push(name(ROWID.to_owned()));
    types.push(SqlType::BigInt);
    (names, types)
}

/// The hidden column a name means, in a table that lists it so.
pub(crate) fn hidden_name(name: &str) -> String {
    format!("{HIDDEN}{name}")
}

pub(crate) fn literal(kind: Literal) -> Expr {
    Expr {
        kind: ExprKind::Literal(kind),
        position: 0,
    }
}

/// Reads `reference` from the program's table `name`, whose hidden columns `arguments` fill.
pub(crate) fn read_through(
    reference: &mut TableReference,
    name: &str,
    table: &dyn NativeTable,
    arguments: Vec<Expr>,
    filter: Option<&Expr>,
) {
    let (column_names, column_types) = shown_columns(table);
    let label = reference
        .alias
        .clone()
        .unwrap_or_else(|| crate::schemas::base_name(name).to_owned());
    let mut call = vec![
        literal(Literal::String(name.to_owned())),
        literal(Literal::Integer(arguments.len() as i64)),
    ];
    call.extend(arguments);
    if let Some(filter) = filter {
        let columns = table.columns();
        add_constraints(filter, &label, &columns, &mut call);
    }
    reference.alias = Some(label);
    reference.generated = Some(Box::new(GeneratedTable::Function(TableFunction {
        name: FUNCTION.to_owned(),
        arguments: call,
        ordinality: false,
        column_names,
        column_types,
        together: Vec::new(),
        position: reference.name.position,
    })));
}

/// A call of the table `name` in `FROM`, whose columns are not known before the database is read.
pub(crate) fn unresolved_call(
    name: &Name,
    alias: Option<String>,
    arguments: Vec<Expr>,
) -> TableReference {
    let mut call = vec![
        literal(Literal::String(name.text.clone())),
        literal(Literal::Integer(arguments.len() as i64)),
    ];
    call.extend(arguments);
    let mut reference = TableReference::named(name.clone(), alias);
    reference.generated = Some(Box::new(GeneratedTable::Function(TableFunction {
        name: FUNCTION.to_owned(),
        arguments: call,
        ordinality: false,
        column_names: Vec::new(),
        column_types: Vec::new(),
        together: Vec::new(),
        position: name.position,
    })));
    reference
}

fn resolve_call(
    reference: &mut TableReference,
    reader: &dyn KeyValueRead,
    filter: Option<&Expr>,
) -> SqlResult<bool> {
    let Some(GeneratedTable::Function(function)) = reference.generated.as_deref_mut() else {
        return Ok(false);
    };
    if function.name != FUNCTION || !function.column_names.is_empty() {
        return Ok(false);
    }
    let arguments = function.arguments.split_off(2);
    let name = reference.name.text.clone();
    let Some(table) = opened(Some(reader), &name)? else {
        return Err(
            SqlError::new(SqlState::UNDEFINED_TABLE, format!("no such table: {name}"))
                .with_sqlite_code(1)
                .at(reference.name.position),
        );
    };
    read_through(reference, &name, table.as_ref(), arguments, filter);
    Ok(true)
}

/// Tells a read of a program's table made by [`read_through`] without the query's `WHERE` what
/// that `WHERE` asks of its columns.
pub(crate) fn narrow(
    reference: &mut TableReference,
    reader: &dyn KeyValueRead,
    filter: Option<&Expr>,
) -> SqlResult<()> {
    if resolve_call(reference, reader, filter)? {
        return Ok(());
    }
    let label = reference.alias.clone().unwrap_or_default();
    let (Some(filter), Some(GeneratedTable::Function(function))) =
        (filter, reference.generated.as_deref_mut())
    else {
        return Ok(());
    };
    if function.name != FUNCTION {
        return Ok(());
    }
    let (
        Some(ExprKind::Literal(Literal::String(name))),
        Some(ExprKind::Literal(Literal::Integer(count))),
    ) = (
        function
            .arguments
            .first()
            .map(|argument| argument.kind.clone()),
        function
            .arguments
            .get(1)
            .map(|argument| argument.kind.clone()),
    )
    else {
        return Ok(());
    };
    if function.arguments.len() as i64 == count + 2
        && let Some(table) = opened(Some(reader), &name)?
    {
        add_constraints(filter, &label, &table.columns(), &mut function.arguments);
    }
    Ok(())
}

fn is_constant(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::Literal(_) | ExprKind::Constant { .. })
        || matches!(&expr.kind, ExprKind::Unary(_, operand) if is_constant(operand))
}

fn add_constraints(filter: &Expr, label: &str, columns: &[NativeColumn], call: &mut Vec<Expr>) {
    let place = |expr: &Expr| match &expr.kind {
        ExprKind::Column { qualifier, name }
            if qualifier
                .as_deref()
                .is_none_or(|qualifier| qualifier == label) =>
        {
            let column = columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name));
            let is_rowid = crate::system_columns::SQLITE_ROWIDS.contains(&name.as_str());
            column.map(|at| at as i64).or(is_rowid.then_some(-1))
        }
        _ => None,
    };
    let mut add = |column: i64, operator: NativeOperator, value: &Expr| {
        let code = OPERATORS
            .iter()
            .position(|known| *known == operator)
            .unwrap_or(0);
        call.push(literal(Literal::Integer(column)));
        call.push(literal(Literal::Integer(code as i64)));
        call.push(value.clone());
    };
    match &filter.kind {
        ExprKind::And(parts) => {
            for part in parts {
                add_constraints(part, label, columns, call);
            }
        }
        ExprKind::Binary(operator, left, right) => {
            let (straight, mirrored) = match operator {
                BinaryOperator::Equal => (NativeOperator::Equal, NativeOperator::Equal),
                BinaryOperator::Greater => (NativeOperator::Greater, NativeOperator::Less),
                BinaryOperator::GreaterOrEqual => {
                    (NativeOperator::GreaterOrEqual, NativeOperator::LessOrEqual)
                }
                BinaryOperator::Less => (NativeOperator::Less, NativeOperator::Greater),
                BinaryOperator::LessOrEqual => {
                    (NativeOperator::LessOrEqual, NativeOperator::GreaterOrEqual)
                }
                _ => return,
            };
            if let Some(column) = place(left).filter(|_| is_constant(right)) {
                add(column, straight, right);
            } else if let Some(column) = place(right).filter(|_| is_constant(left)) {
                add(column, mirrored, left);
            }
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated: false,
            ..
        } => {
            if let Some(column) = place(expr) {
                if is_constant(low) {
                    add(column, NativeOperator::GreaterOrEqual, low);
                }
                if is_constant(high) {
                    add(column, NativeOperator::LessOrEqual, high);
                }
            }
        }
        ExprKind::Like {
            expr,
            pattern,
            negated: false,
            ..
        } => {
            if let Some(column) = place(expr).filter(|_| is_constant(pattern)) {
                add(column, NativeOperator::Like, pattern);
            }
        }
        ExprKind::Function { name, arguments } if name == crate::stored_modules::MATCH_FUNCTION => {
            if let [column, pattern] = arguments.as_slice()
                && let Some(at) = place(column).or_else(|| is_label(column, label).then_some(0))
                && is_constant(pattern)
            {
                add(at, NativeOperator::Match, pattern);
            }
        }
        ExprKind::SqliteFunction { name, arguments }
            if crate::stored_modules::NARROWING_FUNCTIONS.contains(name) =>
        {
            if let [shape, asked] = arguments.as_slice() {
                let sides = [(shape, asked), (asked, shape)];
                for (column, value) in sides {
                    if let Some(at) = place(column).filter(|_| is_constant(value)) {
                        add(at, NativeOperator::Match, value);
                    }
                }
            }
        }
        _ => {}
    }
}

fn is_label(expr: &Expr, label: &str) -> bool {
    matches!(&expr.kind, ExprKind::Column { qualifier: None, name } if name == label)
}

const MOST_LOADED: usize = 8;

struct LoadedRows {
    call: Vec<Value>,
    rows: std::rc::Rc<Vec<Vec<Value>>>,
}

thread_local! {
    static LOADED: std::cell::RefCell<Vec<LoadedRows>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Reads the rows of a call of [`FUNCTION`] on a table whose content the database keeps.
pub(crate) fn load(values: &[Value], reader: &dyn KeyValueRead) -> SqlResult<()> {
    let Some(Value::Text(name)) = values.first() else {
        return Ok(());
    };
    let Some(table) = crate::stored_modules::opened(reader, name)? else {
        return Ok(());
    };
    let columns = table.columns();
    let mut rows = Vec::new();
    collect(
        name,
        &columns,
        values,
        &mut |constraints, sink| table.rows(reader, constraints, sink),
        &mut |row| {
            rows.push(row);
            Ok(())
        },
    )?;
    LOADED.with(|loaded| {
        let mut loaded = loaded.borrow_mut();
        loaded.retain(|kept| kept.call != values);
        if loaded.len() >= MOST_LOADED {
            loaded.remove(0);
        }
        loaded.push(LoadedRows {
            call: values.to_vec(),
            rows: std::rc::Rc::new(rows),
        });
    });
    Ok(())
}

fn loaded_rows(values: &[Value]) -> Option<std::rc::Rc<Vec<Vec<Value>>>> {
    LOADED.with(|loaded| {
        let loaded = loaded.borrow();
        let kept = loaded.iter().find(|kept| kept.call == values)?;
        Some(std::rc::Rc::clone(&kept.rows))
    })
}

/// The rows a call of [`FUNCTION`] answers.
pub(crate) fn rows(
    values: &[Value],
    sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    if let Some(rows) = loaded_rows(values) {
        return rows.iter().cloned().try_for_each(sink);
    }
    let Some(Value::Text(name)) = values.first() else {
        return Err(malformed_read());
    };
    let table = opened(None, name)?.ok_or_else(|| no_such_module(name))?;
    collect(
        name,
        &table.columns(),
        values,
        &mut |constraints, sink| table.rows(constraints, sink).map_err(failed),
        sink,
    )
}

fn malformed_read() -> SqlError {
    failed("a malformed read of a virtual table".to_owned())
}

type RowSource<'t> = dyn FnMut(&[NativeConstraint], &mut NativeRowSink<'_>) -> SqlResult<()> + 't;

/// Reads the constraints of a call and sends the rows `read` answers for them, whole, to `sink`.
fn collect(
    name: &str,
    columns: &[NativeColumn],
    values: &[Value],
    read: &mut RowSource<'_>,
    sink: &mut dyn FnMut(Vec<Value>) -> SqlResult<()>,
) -> SqlResult<()> {
    let malformed = malformed_read;
    let count = values
        .get(1)
        .and_then(Value::as_integer)
        .ok_or_else(malformed)?;
    let hidden = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.hidden)
        .map(|(at, _)| at);
    let count = usize::try_from(count).map_err(|_| malformed())?;
    let arguments = values.get(2..2 + count).ok_or_else(malformed)?;
    if arguments.len() > hidden.clone().count() {
        return Err(failed(format!(
            "too many arguments on {name}() - max {}",
            hidden.count()
        )));
    }
    let mut constraints: Vec<NativeConstraint> = hidden
        .zip(arguments)
        .map(|(column, value)| NativeConstraint {
            column: Some(column),
            operator: NativeOperator::Equal,
            value: value.clone(),
        })
        .collect();
    for part in values[2 + count..].chunks_exact(3) {
        let column = part[0].as_integer().ok_or_else(malformed)?;
        let operator = part[1]
            .as_integer()
            .and_then(|code| OPERATORS.get(usize::try_from(code).ok()?))
            .ok_or_else(malformed)?;
        constraints.push(NativeConstraint {
            column: usize::try_from(column).ok(),
            operator: *operator,
            value: part[2].clone(),
        });
    }
    let mut failure = None;
    let width = columns.len();
    let given: Vec<(usize, Value)> = constraints
        .iter()
        .take(count)
        .filter_map(|constraint| Some((constraint.column?, constraint.value.clone())))
        .collect();
    read(&constraints, &mut |rowid, mut row| {
        row.resize(width, Value::Null);
        for (column, value) in &given {
            if row[*column].is_null() {
                row[*column] = value.clone();
            }
        }
        row.push(Value::BigInt(rowid));
        let kept = crate::cancel::check().and_then(|()| sink(row));
        match kept {
            Ok(()) => true,
            Err(error) => {
                failure = Some(error);
                false
            }
        }
    })?;
    failure.map_or(Ok(()), Err)
}

/// SQLite's `generate_series(start, stop, step)`.
struct Series;

struct SeriesTable;

impl NativeModule for Series {
    fn open(&self, _: &str, _: &[String], _: bool) -> Result<Arc<dyn NativeTable>, String> {
        Ok(Arc::new(SeriesTable))
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn only_eponymous(&self) -> bool {
        true
    }
}

const LAST_OF_AN_OPEN_SERIES: i64 = 0xffff_ffff;

impl NativeTable for SeriesTable {
    fn columns(&self) -> Vec<NativeColumn> {
        let column = |name: &str, hidden: bool| NativeColumn {
            name: name.to_owned(),
            declared_type: "INTEGER".to_owned(),
            hidden,
        };
        vec![
            column("value", false),
            column("start", true),
            column("stop", true),
            column("step", true),
        ]
    }

    fn rows(
        &self,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> Result<(), String> {
        let of = |column: usize| {
            constraints
                .iter()
                .find(|found| {
                    found.column == Some(column) && found.operator == NativeOperator::Equal
                })
                .map(|found| found.value.clone())
        };
        if [1, 2, 3]
            .iter()
            .any(|column| of(*column).is_some_and(|value| value.is_null()))
        {
            return Ok(());
        }
        let number = |column: usize| of(column).and_then(|value| value.as_integer());
        let Some(start) = number(1) else {
            return Err("first argument to \"generate_series()\" missing or unusable".to_owned());
        };
        let step = match number(3) {
            None | Some(0) => 1,
            Some(step) => step,
        };
        let mut stop = number(2).unwrap_or(LAST_OF_AN_OPEN_SERIES);
        let mut value = start;
        for found in constraints.iter().filter(|found| found.column == Some(0)) {
            let Some(bound) = found.value.as_integer() else {
                continue;
            };
            match found.operator {
                NativeOperator::Equal | NativeOperator::LessOrEqual | NativeOperator::Less
                    if step > 0 =>
                {
                    stop = stop.min(bound);
                }
                NativeOperator::Equal
                | NativeOperator::GreaterOrEqual
                | NativeOperator::Greater
                    if step < 0 =>
                {
                    stop = stop.max(bound);
                }
                _ => {}
            }
        }
        let mut rowid = 1;
        while (step > 0 && value <= stop) || (step < 0 && value >= stop) {
            let row = [value, start, stop, step].map(Value::BigInt).to_vec();
            if !sink(rowid, row) {
                break;
            }
            rowid += 1;
            value = match value.checked_add(step) {
                Some(next) => next,
                None => break,
            };
        }
        Ok(())
    }
}

/// The modules every connection has.
pub(crate) fn built_in(name: &str) -> Option<Arc<dyn NativeModule>> {
    use crate::stored_modules::{CsvModule, PageModule, PageTable, TokenizerTable};
    match name {
        "generate_series" => Some(Arc::new(Series)),
        "csv" => Some(Arc::new(CsvModule)),
        "dbstat" => Some(Arc::new(PageModule(PageTable::Uses))),
        "sqlite_dbpage" => Some(Arc::new(PageModule(PageTable::Bytes))),
        "fts3tokenize" => Some(Arc::new(TokenizerTable)),
        _ => crate::stored_modules::module(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_store::MemoryStore;
    use crate::{NativeFunctions, Session, with_native_functions};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Pairs {
        rows: Mutex<BTreeMap<i64, Vec<Value>>>,
        seen: Mutex<Vec<NativeConstraint>>,
        steps: Mutex<Vec<NativeTransactionStep>>,
    }

    struct PairsModule(Arc<Pairs>);

    impl NativeModule for PairsModule {
        fn open(
            &self,
            _: &str,
            arguments: &[String],
            _: bool,
        ) -> Result<Arc<dyn NativeTable>, String> {
            assert!(arguments.is_empty());
            Ok(Arc::clone(&self.0) as Arc<dyn NativeTable>)
        }
    }

    impl NativeTable for Pairs {
        fn columns(&self) -> Vec<NativeColumn> {
            ["a", "b"]
                .iter()
                .map(|name| NativeColumn {
                    name: (*name).to_owned(),
                    declared_type: String::new(),
                    hidden: false,
                })
                .collect()
        }

        fn rows(
            &self,
            constraints: &[NativeConstraint],
            sink: &mut NativeRowSink<'_>,
        ) -> Result<(), String> {
            self.seen.lock().unwrap().extend_from_slice(constraints);
            for (rowid, row) in self.rows.lock().unwrap().iter() {
                if !sink(*rowid, row.clone()) {
                    break;
                }
            }
            Ok(())
        }

        fn change(&self, change: &NativeChange) -> Result<i64, String> {
            let mut rows = self.rows.lock().unwrap();
            Ok(match change {
                NativeChange::Insert { rowid, values, .. } => {
                    let rowid = rowid.unwrap_or(rows.len() as i64 + 1);
                    rows.insert(rowid, values.clone());
                    rowid
                }
                NativeChange::Update {
                    rowid,
                    new_rowid,
                    values,
                    ..
                } => {
                    rows.remove(rowid);
                    rows.insert(*new_rowid, values.clone());
                    *new_rowid
                }
                NativeChange::Delete(rowid) => {
                    rows.remove(rowid);
                    *rowid
                }
            })
        }

        fn transaction(&self, step: NativeTransactionStep) -> Result<(), String> {
            self.steps.lock().unwrap().push(step);
            Ok(())
        }
    }

    #[test]
    fn arguments_are_split_at_their_own_commas_and_kept_as_written() {
        let text = "CREATE VIRTUAL TABLE t USING Csv(filename='a, b.csv', schema='CREATE TABLE x(a, b)', f(1, 2))";
        assert_eq!(
            module_and_arguments(text),
            Some((
                "csv".to_owned(),
                vec![
                    "filename='a, b.csv'".to_owned(),
                    "schema='CREATE TABLE x(a, b)'".to_owned(),
                    "f(1, 2)".to_owned()
                ]
            ))
        );
        assert_eq!(
            module_and_arguments("CREATE VIRTUAL TABLE t USING m"),
            Some(("m".to_owned(), vec![]))
        );
    }

    #[test]
    fn a_program_s_table_is_queried_joined_and_changed() {
        let pairs = Arc::new(Pairs::default());
        let mut functions = NativeFunctions::default();
        functions.define_module("pairs", Arc::new(PairsModule(Arc::clone(&pairs))));
        let functions = Arc::new(functions);
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::Sqlite);
        let mut run = |text: &str| {
            let mut rows = Vec::new();
            with_native_functions(&functions, || {
                session.execute(text, &mut |result| rows.extend(result.rows))
            })
            .unwrap_or_else(|error| panic!("{text}: {error}"));
            rows
        };
        run(
            "CREATE VIRTUAL TABLE p USING pairs; CREATE TABLE names (id INTEGER PRIMARY KEY, name TEXT)",
        );
        run("INSERT INTO names VALUES (1, 'one'), (2, 'two')");
        run(
            "INSERT INTO p (a, b) VALUES (1, 'x'), (2, 'y'); INSERT INTO p SELECT id + 10, name FROM names",
        );
        assert_eq!(
            run("SELECT p.rowid, name FROM p JOIN names ON names.id = p.a WHERE b = 'y'"),
            [[Value::BigInt(2), Value::Text("two".into())]]
        );
        let seen = pairs.seen.lock().unwrap().last().cloned();
        assert_eq!(
            seen,
            Some(NativeConstraint {
                column: Some(1),
                operator: NativeOperator::Equal,
                value: Value::Text("y".into())
            })
        );
        run("UPDATE p SET b = b || '!' WHERE a > 10; DELETE FROM p WHERE a = 1");
        assert_eq!(
            run("SELECT b FROM p ORDER BY a"),
            [
                [Value::Text("y".into())],
                [Value::Text("one!".into())],
                [Value::Text("two!".into())]
            ]
        );
        pairs.steps.lock().unwrap().clear();
        run("BEGIN; DELETE FROM p; INSERT INTO p VALUES (5, 5); COMMIT");
        use NativeTransactionStep::{Begin, Commit, Sync};
        assert_eq!(*pairs.steps.lock().unwrap(), [Begin, Sync, Commit]);
        assert_eq!(
            run("SELECT name, rootpage FROM sqlite_schema WHERE name = 'p'"),
            [[Value::Text("p".into()), Value::BigInt(0)]]
        );
        run("DROP TABLE p");
    }

    #[test]
    fn a_series_counts_up_down_and_under_a_bound() {
        let store = MemoryStore::default();
        let mut session = Session::with_dialect(&store, Dialect::Sqlite);
        let mut values = |text: &str| {
            let mut rows = Vec::new();
            session
                .execute(text, &mut |result| rows.extend(result.rows))
                .unwrap();
            rows.into_iter()
                .filter_map(|row| row[0].as_integer())
                .collect::<Vec<i64>>()
        };
        assert_eq!(
            values("SELECT value FROM generate_series(1, 9, 4)"),
            [1, 5, 9]
        );
        assert_eq!(
            values("SELECT value FROM generate_series(5, 1, -2)"),
            [5, 3, 1]
        );
        assert_eq!(
            values("SELECT value FROM generate_series(1) WHERE value <= 3"),
            [1, 2, 3]
        );
        assert_eq!(
            values("SELECT value FROM generate_series WHERE start = 2 AND stop = 3"),
            [2, 3]
        );
    }
}
