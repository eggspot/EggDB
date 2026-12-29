//! Virtual tables a C program supplies, `sqlite3_module`, and `carray`, which reads an array of
//! the program as a table.

use crate::abi::{Destructor, as_int, bytes_in, c_api, call, live, put, release, text_in};
use crate::codes::*;
use crate::connection::{Sqlite3, enter};
use crate::declaration::{DeclaredColumn, declared_columns};
use crate::functions::{BodyFunction, Sqlite3Context, define_scalar};
use crate::memory::free;
use crate::statement::{Sqlite3Stmt, sqlite3_bind_pointer};
use crate::value::{Datum, Sqlite3Value};
use eggdb::sql::{
    NativeChange, NativeColumn, NativeConflict, NativeConstraint, NativeModule, NativeOperator,
    NativeRowSink, NativeTable, NativeTransactionStep,
};
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_double, c_int, c_uchar, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// A table of a module, `sqlite3_vtab`; a module puts its own data after it.
#[repr(C)]
#[derive(Debug)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct Sqlite3Vtab {
    pub module: *const Sqlite3Module,
    pub references: c_int,
    pub message: *mut c_char,
}

/// A scan of a module's table, `sqlite3_vtab_cursor`; a module puts its own data after it.
#[repr(C)]
#[derive(Debug)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct Sqlite3VtabCursor {
    pub table: *mut Sqlite3Vtab,
}

/// A comparison a scan may use, `sqlite3_index_constraint`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct IndexConstraint {
    pub column: c_int,
    pub operator: c_uchar,
    pub usable: c_uchar,
    pub term: c_int,
}

/// A term of `ORDER BY`, `sqlite3_index_orderby`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct IndexOrder {
    pub column: c_int,
    pub descending: c_uchar,
}

/// What a module does with a comparison, `sqlite3_index_constraint_usage`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct IndexUsage {
    pub argument: c_int,
    pub omit: c_uchar,
}

/// How a module would scan its table, `sqlite3_index_info`.
#[repr(C)]
#[derive(Debug)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct Sqlite3IndexInfo {
    pub constraint_count: c_int,
    pub constraints: *mut IndexConstraint,
    pub order_count: c_int,
    pub orders: *mut IndexOrder,
    pub usages: *mut IndexUsage,
    pub index_number: c_int,
    pub index_text: *mut c_char,
    pub frees_text: c_int,
    pub is_ordered: c_int,
    pub cost: c_double,
    pub rows: i64,
    pub flags: c_int,
    pub columns_used: u64,
}

type Make = Option<
    unsafe extern "C" fn(
        *mut Sqlite3,
        *mut c_void,
        c_int,
        *const *const c_char,
        *mut *mut Sqlite3Vtab,
        *mut *mut c_char,
    ) -> c_int,
>;
type TableOnly = Option<unsafe extern "C" fn(*mut Sqlite3Vtab) -> c_int>;
type TableAndNumber = Option<unsafe extern "C" fn(*mut Sqlite3Vtab, c_int) -> c_int>;
type CursorOnly = Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor) -> c_int>;

/// The functions of a kind of virtual table, `sqlite3_module`.
#[repr(C)]
#[derive(Debug)]
#[allow(
    missing_docs,
    reason = "the fields are SQLite's, documented in its interface"
)]
pub struct Sqlite3Module {
    pub version: c_int,
    pub create: Make,
    pub connect: Make,
    pub best_index: Option<unsafe extern "C" fn(*mut Sqlite3Vtab, *mut Sqlite3IndexInfo) -> c_int>,
    pub disconnect: TableOnly,
    pub destroy: TableOnly,
    pub open: Option<unsafe extern "C" fn(*mut Sqlite3Vtab, *mut *mut Sqlite3VtabCursor) -> c_int>,
    pub close: CursorOnly,
    pub filter: Option<
        unsafe extern "C" fn(
            *mut Sqlite3VtabCursor,
            c_int,
            *const c_char,
            c_int,
            *mut *mut Sqlite3Value,
        ) -> c_int,
    >,
    pub next: CursorOnly,
    pub eof: CursorOnly,
    pub column:
        Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor, *mut Sqlite3Context, c_int) -> c_int>,
    pub rowid: Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor, *mut i64) -> c_int>,
    pub update: Option<
        unsafe extern "C" fn(*mut Sqlite3Vtab, c_int, *mut *mut Sqlite3Value, *mut i64) -> c_int,
    >,
    pub begin: TableOnly,
    pub sync: TableOnly,
    pub commit: TableOnly,
    pub rollback: TableOnly,
    pub find_function: Option<
        unsafe extern "C" fn(
            *mut Sqlite3Vtab,
            c_int,
            *const c_char,
            *mut Option<BodyFunction>,
            *mut *mut c_void,
        ) -> c_int,
    >,
    pub rename: Option<unsafe extern "C" fn(*mut Sqlite3Vtab, *const c_char) -> c_int>,
    pub savepoint: TableAndNumber,
    pub release: TableAndNumber,
    pub rollback_to: TableAndNumber,
    pub shadow_name: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
    pub integrity: Option<
        unsafe extern "C" fn(
            *mut Sqlite3Vtab,
            *const c_char,
            *const c_char,
            c_int,
            *mut *mut c_char,
        ) -> c_int,
    >,
}

/// The virtual tables a connection has open and what is being asked of one.
#[derive(Default)]
pub(crate) struct TablesInUse {
    declared: RefCell<Option<Vec<DeclaredColumn>>>,
    is_declaring: Cell<bool>,
    open: RefCell<Vec<*const ProgramTable>>,
    on_conflict: Cell<c_int>,
    has_carray: Cell<bool>,
}

/// The program's data for a module, freed with the last use of it.
struct ModuleData {
    db: *mut Sqlite3,
    module: *const Sqlite3Module,
    data: *mut c_void,
    destroy: Destructor,
}

// SAFETY: a connection is used by one thread at a time, which its mutex sees to, and the module's
// functions are only called inside calls on it.
unsafe impl Send for ModuleData {}
// SAFETY: as above.
unsafe impl Sync for ModuleData {}

impl Drop for ModuleData {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            call!(destroy, self.data);
        }
    }
}

impl ModuleData {
    fn functions(&self) -> &Sqlite3Module {
        // SAFETY: SQLite's contract has a module's functions live as long as the connection.
        unsafe { &*self.module }
    }

    fn connection(&self) -> &Sqlite3 {
        // SAFETY: the connection drops its modules and tables before it goes.
        unsafe { &*self.db }
    }
}

#[derive(Clone)]
struct ProgramModule {
    name: String,
    data: Arc<ModuleData>,
}

/// Takes a message of the module's out of its memory.
fn taken(message: *mut c_char) -> Option<String> {
    let text = bytes_in!(message, -1).map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    // SAFETY: SQLite's contract has the module allocate its messages with this library.
    unsafe { free(message.cast()) };
    text
}

fn is_same(one: Make, other: Make) -> bool {
    one.map(|function| function as usize) == other.map(|function| function as usize)
}

impl NativeModule for ProgramModule {
    fn open(
        &self,
        name: &str,
        arguments: &[String],
        creates: bool,
    ) -> Result<Arc<dyn NativeTable>, String> {
        let functions = self.data.functions();
        let connection = self.data.connection();
        let make = if creates {
            functions.create
        } else {
            functions.connect
        };
        let Some(make) = make.or(functions.connect) else {
            return Err(format!("no such module: {}", self.name));
        };
        let base = name.rsplit('.').next().unwrap_or(name);
        let texts: Vec<CString> = [self.name.as_str(), "main", base]
            .into_iter()
            .chain(arguments.iter().map(String::as_str))
            .map(|text| CString::new(text).unwrap_or_default())
            .collect();
        let pointers: Vec<*const c_char> = texts.iter().map(|text| text.as_ptr()).collect();
        let mut table: *mut Sqlite3Vtab = std::ptr::null_mut();
        let mut message: *mut c_char = std::ptr::null_mut();
        connection.tables.declared.replace(None);
        connection.tables.is_declaring.set(true);
        let code = call!(
            make,
            self.data.db,
            self.data.data,
            as_int(pointers.len()),
            pointers.as_ptr(),
            &raw mut table,
            &raw mut message,
        );
        connection.tables.is_declaring.set(false);
        let message = taken(message);
        if code != SQLITE_OK || table.is_null() {
            connection.running.code.set(code.max(SQLITE_ERROR));
            return Err(message.unwrap_or_else(|| format!("vtable constructor failed: {base}")));
        }
        // SAFETY: the module just made the table.
        let field = unsafe { &raw mut (*table).module };
        put!(field, self.data.module);
        let columns = connection.tables.declared.take();
        let made = Arc::new(ProgramTable {
            module: self.clone(),
            table,
            columns: columns.clone().unwrap_or_default(),
            is_gone: AtomicBool::new(false),
        });
        if columns.is_none() {
            return Err(format!("vtable constructor did not declare schema: {base}"));
        }
        connection.tables.open.borrow_mut().push(Arc::as_ptr(&made));
        Ok(made)
    }

    fn is_eponymous(&self) -> bool {
        let functions = self.data.functions();
        functions.create.is_none() || is_same(functions.create, functions.connect)
    }

    fn only_eponymous(&self) -> bool {
        self.data.functions().create.is_none()
    }
}

/// A table of a program's module, open on a connection.
struct ProgramTable {
    module: ProgramModule,
    table: *mut Sqlite3Vtab,
    columns: Vec<DeclaredColumn>,
    is_gone: AtomicBool,
}

// SAFETY: as for `ModuleData`.
unsafe impl Send for ProgramTable {}
// SAFETY: as for `ModuleData`.
unsafe impl Sync for ProgramTable {}

fn code_of(operator: NativeOperator) -> c_uchar {
    match operator {
        NativeOperator::Equal => 2,
        NativeOperator::Greater => 4,
        NativeOperator::LessOrEqual => 8,
        NativeOperator::Less => 16,
        NativeOperator::GreaterOrEqual => 32,
        NativeOperator::Match => 64,
        NativeOperator::Like => 65,
        NativeOperator::Glob => 66,
    }
}

/// A plan a module is asked for, with the values its comparisons are with.
#[repr(C)]
struct Plan {
    info: Sqlite3IndexInfo,
    values: Vec<Sqlite3Value>,
    constraints: Vec<IndexConstraint>,
    usages: Vec<IndexUsage>,
}

impl Plan {
    fn of(constraints: &[NativeConstraint]) -> Box<Self> {
        let values = constraints
            .iter()
            .map(|constraint| Sqlite3Value::new(Datum::of(&constraint.value)))
            .collect();
        let shown: Vec<IndexConstraint> = constraints
            .iter()
            .enumerate()
            .map(|(at, constraint)| IndexConstraint {
                column: constraint.column.map_or(-1, as_int),
                operator: code_of(constraint.operator),
                usable: 1,
                term: as_int(at),
            })
            .collect();
        let mut plan = Box::new(Self {
            info: Sqlite3IndexInfo {
                constraint_count: as_int(constraints.len()),
                constraints: std::ptr::null_mut(),
                order_count: 0,
                orders: std::ptr::null_mut(),
                usages: std::ptr::null_mut(),
                index_number: 0,
                index_text: std::ptr::null_mut(),
                frees_text: 0,
                is_ordered: 0,
                cost: 5e98,
                rows: 25,
                flags: 0,
                columns_used: u64::MAX,
            },
            values,
            constraints: shown,
            usages: vec![IndexUsage::default(); constraints.len()],
        });
        plan.info.constraints = plan.constraints.as_mut_ptr();
        plan.info.usages = plan.usages.as_mut_ptr();
        plan
    }

    /// The values the module wants, in the order it wants them.
    fn arguments(&self) -> Vec<*mut Sqlite3Value> {
        let mut wanted: Vec<(c_int, *mut Sqlite3Value)> = self
            .usages
            .iter()
            .zip(&self.values)
            .filter(|(usage, _)| usage.argument > 0)
            .map(|(usage, value)| (usage.argument, std::ptr::from_ref(value).cast_mut()))
            .collect();
        wanted.sort_by_key(|(argument, _)| *argument);
        wanted.into_iter().map(|(_, value)| value).collect()
    }
}

impl Drop for Plan {
    fn drop(&mut self) {
        if self.info.frees_text != 0 {
            // SAFETY: the module asked for its text, made with this library, to be freed.
            unsafe { free(self.info.index_text.cast()) };
        }
    }
}

struct Cursor<'t> {
    table: &'t ProgramTable,
    cursor: *mut Sqlite3VtabCursor,
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        if let Some(close) = self.table.functions().close {
            call!(close, self.cursor);
        }
    }
}

impl ProgramTable {
    fn functions(&self) -> &Sqlite3Module {
        self.module.data.functions()
    }

    fn connection(&self) -> &Sqlite3 {
        self.module.data.connection()
    }

    /// Turns a module's code into the message that fails the statement.
    fn checked(&self, code: c_int) -> Result<(), String> {
        if code == SQLITE_OK {
            return Ok(());
        }
        self.connection().running.code.set(code);
        // SAFETY: the table lives until it is disconnected, and only its message is taken.
        let field = unsafe { &raw mut (*self.table).message };
        // SAFETY: as above.
        let message = unsafe { field.replace(std::ptr::null_mut()) };
        Err(taken(message).unwrap_or_else(|| error_text(code).to_string_lossy().into_owned()))
    }

    fn missing(&self, what: &str) -> String {
        format!("the module {} has no {what}", self.module.name)
    }

    fn plan(&self, constraints: &[NativeConstraint]) -> Result<Box<Plan>, String> {
        let best_index = self
            .functions()
            .best_index
            .ok_or_else(|| self.missing("xBestIndex"))?;
        let mut plan = Plan::of(constraints);
        let code = call!(best_index, self.table, (&raw mut *plan).cast());
        if code != SQLITE_CONSTRAINT {
            self.checked(code)?;
            return Ok(plan);
        }
        let mut unhelped = Plan::of(constraints);
        for constraint in &mut unhelped.constraints {
            constraint.usable = 0;
        }
        let code = call!(best_index, self.table, (&raw mut *unhelped).cast());
        if code == SQLITE_CONSTRAINT {
            return Err("no query solution".to_owned());
        }
        self.checked(code)?;
        Ok(unhelped)
    }

    fn row(&self, cursor: *mut Sqlite3VtabCursor) -> Result<(i64, Vec<eggdb::sql::Value>), String> {
        let functions = self.functions();
        let column = functions.column.ok_or_else(|| self.missing("xColumn"))?;
        let mut rowid = 0;
        if let Some(read_rowid) = functions.rowid {
            self.checked(call!(read_rowid, cursor, &raw mut rowid))?;
        }
        let db = self.module.data.db;
        let mut values = Vec::with_capacity(self.columns.len());
        for at in 0..self.columns.len() {
            let mut context = Sqlite3Context::new(db, std::ptr::null_mut());
            let code = call!(column, cursor, &raw mut context, as_int(at));
            self.checked(code)?;
            values.push(context.outcome()?.to_value());
        }
        Ok((rowid, values))
    }
}

fn conflict_code(conflict: NativeConflict) -> c_int {
    match conflict {
        NativeConflict::Abort => SQLITE_ABORT,
        NativeConflict::Rollback => SQLITE_ROLLBACK,
        NativeConflict::Ignore => SQLITE_IGNORE,
        NativeConflict::Fail => SQLITE_FAIL,
        NativeConflict::Replace => SQLITE_REPLACE,
    }
}

impl NativeTable for ProgramTable {
    fn columns(&self) -> Vec<NativeColumn> {
        self.columns
            .iter()
            .map(|column| NativeColumn {
                name: column.name.clone(),
                declared_type: column.declared_type.clone(),
                hidden: column.hidden,
            })
            .collect()
    }

    fn rows(
        &self,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> Result<(), String> {
        let functions = self.functions();
        let open = functions.open.ok_or_else(|| self.missing("xOpen"))?;
        let filter = functions.filter.ok_or_else(|| self.missing("xFilter"))?;
        let next = functions.next.ok_or_else(|| self.missing("xNext"))?;
        let eof = functions.eof.ok_or_else(|| self.missing("xEof"))?;
        let plan = self.plan(constraints)?;
        let mut cursor: *mut Sqlite3VtabCursor = std::ptr::null_mut();
        self.checked(call!(open, self.table, &raw mut cursor))?;
        if cursor.is_null() {
            return Err(self.missing("cursor"));
        }
        // SAFETY: the module just made the cursor.
        let field = unsafe { &raw mut (*cursor).table };
        put!(field, self.table);
        let cursor = Cursor {
            table: self,
            cursor,
        };
        let mut arguments = plan.arguments();
        self.checked(call!(
            filter,
            cursor.cursor,
            plan.info.index_number,
            plan.info.index_text.cast_const(),
            as_int(arguments.len()),
            arguments.as_mut_ptr(),
        ))?;
        while call!(eof, cursor.cursor) == 0 {
            let (rowid, values) = self.row(cursor.cursor)?;
            if !sink(rowid, values) {
                break;
            }
            self.checked(call!(next, cursor.cursor))?;
        }
        Ok(())
    }

    fn change(&self, change: &NativeChange) -> Result<i64, String> {
        let Some(update) = self.functions().update else {
            return Err("table may not be modified".to_owned());
        };
        let (before, after, values, conflict) = match change {
            NativeChange::Insert {
                rowid,
                values,
                on_conflict,
            } => (None, *rowid, values.as_slice(), *on_conflict),
            NativeChange::Update {
                rowid,
                new_rowid,
                values,
                on_conflict,
            } => (
                Some(*rowid),
                Some(*new_rowid),
                values.as_slice(),
                *on_conflict,
            ),
            NativeChange::Delete(rowid) => {
                (Some(*rowid), None, [].as_slice(), NativeConflict::Abort)
            }
        };
        let rowid =
            |rowid: Option<i64>| Sqlite3Value::new(rowid.map_or(Datum::Null, Datum::Integer));
        let mut arguments = vec![rowid(before)];
        if !matches!(change, NativeChange::Delete(_)) {
            arguments.push(rowid(after));
            arguments.extend(
                values
                    .iter()
                    .map(|value| Sqlite3Value::new(Datum::of(value))),
            );
        }
        let mut pointers: Vec<*mut Sqlite3Value> = arguments
            .iter()
            .map(|value| std::ptr::from_ref(value).cast_mut())
            .collect();
        let mut made = after.or(before).unwrap_or(0);
        let tables = &self.connection().tables;
        let outer = tables.on_conflict.replace(conflict_code(conflict));
        let count = as_int(pointers.len());
        let code = call!(
            update,
            self.table,
            count,
            pointers.as_mut_ptr(),
            &raw mut made
        );
        tables.on_conflict.set(outer);
        self.checked(code)?;
        Ok(made)
    }

    fn transaction(&self, step: NativeTransactionStep) -> Result<(), String> {
        let functions = self.functions();
        let function = match step {
            NativeTransactionStep::Begin => functions.begin,
            NativeTransactionStep::Sync => functions.sync,
            NativeTransactionStep::Commit => functions.commit,
            NativeTransactionStep::Rollback => functions.rollback,
        };
        match function {
            Some(function) => self.checked(call!(function, self.table)),
            None => Ok(()),
        }
    }

    fn dropped(&self) -> Result<(), String> {
        let functions = self.functions();
        if let Some(destroy) = functions.destroy.or(functions.disconnect) {
            self.checked(call!(destroy, self.table))?;
        }
        self.is_gone.store(true, Relaxed);
        Ok(())
    }

    fn renamed(&self, name: &str) -> Result<(), String> {
        let Some(rename) = self.functions().rename else {
            return Err(self.missing("xRename"));
        };
        let name = CString::new(name).unwrap_or_default();
        self.checked(call!(rename, self.table, name.as_ptr()))
    }
}

impl Drop for ProgramTable {
    fn drop(&mut self) {
        let address: *const Self = self;
        self.connection()
            .tables
            .open
            .borrow_mut()
            .retain(|table| !std::ptr::eq(*table, address));
        if !self.is_gone.load(Relaxed)
            && let Some(disconnect) = self.functions().disconnect
        {
            call!(disconnect, self.table);
        }
    }
}

/// Defines the functions that the connection's open virtual tables have for the calls in `sql`;
/// answers whether there was one.
pub(crate) fn define_overloads(connection: &Sqlite3, sql: &str) -> bool {
    let open = connection.tables.open.borrow().clone();
    let mut any = false;
    for table in open {
        let Some(table) = live!(table) else {
            continue;
        };
        let Some(find) = table.functions().find_function else {
            continue;
        };
        for (name, count) in crate::scan::calls(sql) {
            let mut function: Option<BodyFunction> = None;
            let mut data = std::ptr::null_mut();
            let wanted = CString::new(name.as_str()).unwrap_or_default();
            let found = call!(
                find,
                table.table,
                as_int(count),
                wanted.as_ptr(),
                &raw mut function,
                &raw mut data,
            );
            if let Some(function) = function.filter(|_| found != 0) {
                define_scalar(connection, &name, Some(count), function, data);
                any = true;
            }
        }
    }
    any
}

fn define_module(
    db: *mut Sqlite3,
    name: *const c_char,
    module: *const Sqlite3Module,
    data: *mut c_void,
    destroy: Destructor,
) -> c_int {
    let made = Arc::new(ModuleData {
        db,
        module,
        data,
        destroy,
    });
    let connection = enter!(db, SQLITE_MISUSE);
    let Some(name) = text_in!(name) else {
        return connection.fail(SQLITE_MISUSE);
    };
    connection.define(|functions| {
        if module.is_null() {
            functions.remove_module(name);
        } else {
            let module = ProgramModule {
                name: name.to_owned(),
                data: made,
            };
            functions.define_module(name, Arc::new(module));
        }
    });
    connection.succeeded()
}

fn plan_of<'a>(info: *mut Sqlite3IndexInfo) -> Option<&'a Plan> {
    live!(info.cast::<Plan>())
}

fn constraint_at(info: *mut Sqlite3IndexInfo, at: c_int) -> Option<(&'static Plan, usize)> {
    let plan = plan_of(info)?;
    let at = usize::try_from(at)
        .ok()
        .filter(|at| *at < plan.values.len())?;
    Some((plan, at))
}

/// Sets how the virtual table being made works: SQLite's settings are accepted, and change
/// nothing here.
///
/// # Safety
/// `db` is a live connection inside a module's `xCreate` or `xConnect`, and the arguments are
/// those SQLite's interface names for `setting`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_config(
    db: *mut Sqlite3,
    setting: c_int,
    _arguments: ...
) -> c_int {
    let connection = enter!(db, SQLITE_MISUSE);
    if !connection.tables.is_declaring.get() {
        return connection.fail(SQLITE_MISUSE);
    }
    if (1..=4).contains(&setting) {
        SQLITE_OK
    } else {
        SQLITE_MISUSE
    }
}

c_api! {
    /// Defines, or with a NULL module removes, a kind of virtual table; `destroy` frees `data`
    /// once it goes.
    fn sqlite3_create_module_v2(
        db: *mut Sqlite3,
        name: *const c_char,
        module: *const Sqlite3Module,
        data: *mut c_void,
        destroy: Destructor,
    ) -> c_int {
        define_module(db, name, module, data, destroy)
    }

    /// [`sqlite3_create_module_v2`] without a destructor.
    fn sqlite3_create_module(
        db: *mut Sqlite3,
        name: *const c_char,
        module: *const Sqlite3Module,
        data: *mut c_void,
    ) -> c_int {
        define_module(db, name, module, data, None)
    }

    /// Removes every module but those named in `keep`, an array that ends in NULL.
    fn sqlite3_drop_modules(db: *mut Sqlite3, keep: *mut *const c_char) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let mut kept = Vec::new();
        while !keep.is_null() {
            // SAFETY: the array has not ended yet.
            let place = unsafe { keep.add(kept.len()) };
            // SAFETY: as above.
            match text_in!(unsafe { place.read() }) {
                Some(name) => kept.push(name.to_ascii_lowercase()),
                None => break,
            }
        }
        connection.define(|functions| {
            for name in functions.module_names() {
                if !kept.contains(&name) {
                    functions.remove_module(&name);
                }
            }
        });
        SQLITE_OK
    }

    /// Declares the columns of the virtual table being made, as a `CREATE TABLE`; a column with
    /// `HIDDEN` in its type is not in `*`.
    fn sqlite3_declare_vtab(db: *mut Sqlite3, sql: *const c_char) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        if !connection.tables.is_declaring.get() {
            return connection.fail(SQLITE_MISUSE);
        }
        let columns = declared_columns(text_in!(sql).unwrap_or_default());
        if columns.is_empty() {
            return connection.record(SQLITE_ERROR, "the virtual table declares no columns");
        }
        connection.tables.declared.replace(Some(columns));
        SQLITE_OK
    }

    /// What the running change of a virtual table is to do when a row is in the way of another.
    fn sqlite3_vtab_on_conflict(db: *mut Sqlite3) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        match connection.tables.on_conflict.get() {
            0 => SQLITE_ABORT,
            conflict => conflict,
        }
    }

    /// Whether the column asked for is one an update leaves as it is, whose value may be left
    /// out; EggDB always wants the value.
    fn sqlite3_vtab_nochange(_context: *mut Sqlite3Context) -> c_int {
        0
    }

    /// The collating sequence of a comparison: `BINARY`.
    fn sqlite3_vtab_collation(info: *mut Sqlite3IndexInfo, constraint: c_int) -> *const c_char {
        constraint_at(info, constraint).map_or(std::ptr::null(), |_| c"BINARY".as_ptr())
    }

    /// Whether the query needs the rows in order or without repeats: 0, since it sees to both
    /// itself.
    fn sqlite3_vtab_distinct(_info: *mut Sqlite3IndexInfo) -> c_int {
        0
    }

    /// Whether a comparison is with an `IN` list the module could take whole; such lists stay
    /// with the query.
    fn sqlite3_vtab_in(
        _info: *mut Sqlite3IndexInfo,
        _constraint: c_int,
        _handle: c_int,
    ) -> c_int {
        0
    }

    /// The first value of an `IN` list passed whole; there is none.
    fn sqlite3_vtab_in_first(_list: *mut Sqlite3Value, answer: *mut *mut Sqlite3Value) -> c_int {
        put!(answer, std::ptr::null_mut());
        SQLITE_ERROR
    }

    /// The next value of an `IN` list passed whole; there is none.
    fn sqlite3_vtab_in_next(_list: *mut Sqlite3Value, answer: *mut *mut Sqlite3Value) -> c_int {
        put!(answer, std::ptr::null_mut());
        SQLITE_ERROR
    }

    /// The value a comparison is with, valid during `xBestIndex`.
    fn sqlite3_vtab_rhs_value(
        info: *mut Sqlite3IndexInfo,
        constraint: c_int,
        answer: *mut *mut Sqlite3Value,
    ) -> c_int {
        match constraint_at(info, constraint) {
            Some((plan, at)) => {
                put!(answer, std::ptr::from_ref(&plan.values[at]).cast_mut());
                SQLITE_OK
            }
            None => {
                put!(answer, std::ptr::null_mut());
                SQLITE_NOTFOUND
            }
        }
    }

    /// Binds an array of the program's to a parameter, for `carray(?)`: `count` items of a kind,
    /// `SQLITE_CARRAY_INT32` and the rest. `destroy` is called with `argument` once it is done
    /// with.
    fn sqlite3_carray_bind_v2(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        items: *mut c_void,
        count: c_int,
        kind: c_int,
        destroy: Destructor,
        argument: *mut c_void,
    ) -> c_int {
        let is_copied = destroy.is_some_and(|destroy| destroy as usize == usize::MAX);
        let array = Array {
            items,
            count: usize::try_from(count).unwrap_or(0),
            kind,
            destroy: destroy.filter(|_| !is_copied),
            argument,
        };
        if !(SQLITE_CARRAY_INT32..=SQLITE_CARRAY_BLOB).contains(&kind) {
            return SQLITE_ERROR;
        }
        let values = is_copied.then(|| array.values());
        let array = Box::into_raw(Box::new(BoundArray { array, values }));
        // SAFETY: the same contract; the array goes with the binding.
        unsafe {
            sqlite3_bind_pointer(
                statement,
                index,
                array.cast(),
                BOUND_ARRAY.as_ptr(),
                Some(free_array),
            )
        }
    }

    /// [`sqlite3_carray_bind_v2`] with the array itself as the destructor's argument.
    fn sqlite3_carray_bind(
        statement: *mut Sqlite3Stmt,
        index: c_int,
        items: *mut c_void,
        count: c_int,
        kind: c_int,
        destroy: Destructor,
    ) -> c_int {
        // SAFETY: the same contract.
        unsafe { sqlite3_carray_bind_v2(statement, index, items, count, kind, destroy, items) }
    }
}

const BOUND_ARRAY: &std::ffi::CStr = c"carray-bind";

/// An array of a C program.
struct Array {
    items: *const c_void,
    count: usize,
    kind: c_int,
    destroy: Destructor,
    argument: *mut c_void,
}

struct BoundArray {
    array: Array,
    values: Option<Vec<Datum>>,
}

unsafe extern "C" fn free_array(array: *mut c_void) {
    // SAFETY: the array was made by sqlite3_carray_bind_v2 and is freed once.
    drop(unsafe { Box::from_raw(array.cast::<BoundArray>()) });
}

impl Drop for Array {
    fn drop(&mut self) {
        release(self.destroy, self.argument);
    }
}

/// A blob in an array, as `struct iovec` lays it out.
#[repr(C)]
#[derive(Clone, Copy)]
struct Piece {
    start: *const c_void,
    length: usize,
}

impl Array {
    fn item<T: Copy>(&self, at: usize) -> T {
        // SAFETY: the program passed an array of `count` items of this kind.
        let place = unsafe { self.items.cast::<T>().add(at) };
        // SAFETY: as above.
        unsafe { place.read_unaligned() }
    }

    fn value(&self, at: usize) -> Datum {
        match self.kind {
            SQLITE_CARRAY_INT32 => Datum::Integer(i64::from(self.item::<i32>(at))),
            SQLITE_CARRAY_INT64 => Datum::Integer(self.item(at)),
            SQLITE_CARRAY_DOUBLE => Datum::Real(self.item(at)),
            SQLITE_CARRAY_TEXT => {
                let text: *const c_char = self.item(at);
                bytes_in!(text, -1).map_or(Datum::Null, Datum::text_of)
            }
            _ => {
                let piece: Piece = self.item(at);
                let length = i64::try_from(piece.length).unwrap_or(0);
                bytes_in!(piece.start, length)
                    .map_or(Datum::Null, |bytes| Datum::Blob(bytes.to_vec()))
            }
        }
    }

    fn values(&self) -> Vec<Datum> {
        if self.items.is_null() {
            return Vec::new();
        }
        (0..self.count).map(|at| self.value(at)).collect()
    }
}

/// `carray(pointer, count, type)`, a table of the items of an array.
struct CarrayTable;

const POINTER: usize = 1;
const COUNT: usize = 2;
const KIND: usize = 3;

fn kind_of(name: &str) -> Option<c_int> {
    match name.to_ascii_lowercase().as_str() {
        "int32" => Some(SQLITE_CARRAY_INT32),
        "int64" => Some(SQLITE_CARRAY_INT64),
        "double" => Some(SQLITE_CARRAY_DOUBLE),
        "char*" => Some(SQLITE_CARRAY_TEXT),
        "struct iovec" => Some(SQLITE_CARRAY_BLOB),
        _ => None,
    }
}

impl NativeModule for CarrayTable {
    fn open(
        &self,
        _name: &str,
        _arguments: &[String],
        _creates: bool,
    ) -> Result<Arc<dyn NativeTable>, String> {
        Ok(Arc::new(Self))
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn only_eponymous(&self) -> bool {
        true
    }
}

impl NativeTable for CarrayTable {
    fn columns(&self) -> Vec<NativeColumn> {
        ["value", "pointer", "count", "ctype"]
            .iter()
            .enumerate()
            .map(|(at, name)| NativeColumn {
                name: (*name).to_owned(),
                declared_type: String::new(),
                hidden: at > 0,
            })
            .collect()
    }

    fn rows(
        &self,
        constraints: &[NativeConstraint],
        sink: &mut NativeRowSink<'_>,
    ) -> Result<(), String> {
        let given = |column: usize| {
            constraints
                .iter()
                .find(|constraint| {
                    constraint.column == Some(column)
                        && constraint.operator == NativeOperator::Equal
                })
                .map(|constraint| constraint.value.clone())
        };
        let Some(pointer) = given(POINTER) else {
            return Ok(());
        };
        let held = Sqlite3Value::new(Datum::of(&pointer));
        let count = given(COUNT);
        let kind = given(KIND);
        let bound = live!(held.pointer_of(BOUND_ARRAY).cast::<BoundArray>());
        let values = match bound {
            Some(bound) => match &bound.values {
                Some(values) => values.clone(),
                None => bound.array.values(),
            },
            None => {
                let kind = match &kind {
                    None => Some(SQLITE_CARRAY_INT32),
                    Some(kind) => kind.to_text().as_deref().and_then(kind_of),
                };
                let Some(kind) = kind else {
                    return Err("unknown datatype for carray()".to_owned());
                };
                let array = Array {
                    items: held.pointer_of(c"carray"),
                    count: count
                        .as_ref()
                        .and_then(|count| usize::try_from(Datum::of(count).integer()).ok())
                        .unwrap_or(0),
                    kind,
                    destroy: None,
                    argument: std::ptr::null_mut(),
                };
                array.values()
            }
        };
        let or_null =
            |value: &Option<eggdb::sql::Value>| value.clone().unwrap_or(eggdb::sql::Value::Null);
        for (at, value) in values.iter().enumerate() {
            let row = vec![
                value.to_value(),
                pointer.clone(),
                or_null(&count),
                or_null(&kind),
            ];
            if !sink(at as i64 + 1, row) {
                break;
            }
        }
        Ok(())
    }
}

/// `sqlite_stmt`: the statements prepared on the connection, as they were when the module was
/// defined.
struct StatementTable(Vec<Vec<eggdb::sql::Value>>);

const STATEMENT_COUNTERS: [(&str, c_int); 7] = [
    ("nscan", 1),
    ("nsort", 2),
    ("naidx", 3),
    ("nstep", 4),
    ("reprep", 5),
    ("run", 6),
    ("mem", 99),
];

struct StatementModule(Arc<StatementTable>);

impl NativeModule for StatementModule {
    fn open(
        &self,
        _name: &str,
        _arguments: &[String],
        _creates: bool,
    ) -> Result<Arc<dyn NativeTable>, String> {
        Ok(Arc::clone(&self.0) as Arc<dyn NativeTable>)
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn only_eponymous(&self) -> bool {
        true
    }
}

impl NativeTable for StatementTable {
    fn columns(&self) -> Vec<NativeColumn> {
        ["sql", "ncol", "ro", "busy"]
            .into_iter()
            .chain(STATEMENT_COUNTERS.iter().map(|(name, _)| *name))
            .map(|name| NativeColumn {
                name: name.to_owned(),
                declared_type: String::new(),
                hidden: false,
            })
            .collect()
    }

    fn rows(&self, _: &[NativeConstraint], sink: &mut NativeRowSink<'_>) -> Result<(), String> {
        for (at, row) in self.0.iter().enumerate() {
            if !sink(at as i64 + 1, row.clone()) {
                break;
            }
        }
        Ok(())
    }
}

fn asked(
    statement: *mut Sqlite3Stmt,
    question: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
) -> c_int {
    // SAFETY: the connection lists only statements that are not finalized.
    unsafe { question(statement) }
}

fn counted(statement: *mut Sqlite3Stmt, kind: c_int) -> c_int {
    // SAFETY: the connection lists only statements that are not finalized.
    unsafe { crate::sqlite3_stmt_status(statement, kind, 0) }
}

/// Lists the connection's statements in `sqlite_stmt` for the statement about to run.
pub(crate) fn define_statement_table(connection: &Sqlite3) {
    use eggdb::sql::Value;
    let statements = connection.statements.borrow().clone();
    let rows = statements
        .into_iter()
        .map(|statement| {
            let number = |value: c_int| Value::BigInt(i64::from(value));
            let mut row = vec![
                live!(statement).map_or(Value::Null, |held| {
                    Value::Text(held.sql_text().to_string_lossy().into_owned())
                }),
                number(asked(statement, crate::sqlite3_column_count)),
                number(asked(statement, crate::sqlite3_stmt_readonly)),
                number(asked(statement, crate::sqlite3_stmt_busy)),
            ];
            row.extend(
                STATEMENT_COUNTERS
                    .iter()
                    .map(|(_, kind)| number(counted(statement, *kind))),
            );
            row
        })
        .collect();
    let module = StatementModule(Arc::new(StatementTable(rows)));
    connection.define(|functions| functions.define_module("sqlite_stmt", Arc::new(module)));
    connection.forget_native_table("sqlite_stmt");
}

/// Defines `carray` on the connection, once.
pub(crate) fn define_carray(connection: &Sqlite3) {
    if !connection.tables.has_carray.replace(true) {
        connection.define(|functions| {
            functions.define_module("carray", Arc::new(CarrayTable));
        });
    }
}
