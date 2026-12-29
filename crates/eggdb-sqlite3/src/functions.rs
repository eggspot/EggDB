//! Functions, aggregates, window functions and collating sequences a program defines, and the
//! answers its functions give.

use crate::abi::{Destructor, bytes_in, c_api, call, live, release, text_in, units_of};
use crate::codes::*;
use crate::connection::{Kept, LIMIT_LENGTH, Sqlite3, enter};
use crate::printf::Sqlite3Str;
use crate::statement::text_datum;
use crate::value::{Datum, HeldPointer, Sqlite3Value, datum_of, units_in};
use eggdb::sql::{NativeAggregate, NativeAggregateState, NativeCollation, NativeFunction, Value};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::ffi::{CString, c_char, c_double, c_int, c_uchar, c_uint, c_void};
use std::sync::Arc;

const MOST_ARGUMENTS: c_int = 1_000;
const MOST_NAME_BYTES: usize = 255;
const ALL_FLAGS: c_int = 0x0fff_ffff;

/// A user function's body, `xFunc`, `xStep` or `xInverse`.
pub type ScalarCallback =
    Option<unsafe extern "C" fn(*mut Sqlite3Context, c_int, *mut *mut Sqlite3Value)>;
/// A user aggregate's end or value so far, `xFinal` or `xValue`.
pub type FinalCallback = Option<unsafe extern "C" fn(*mut Sqlite3Context)>;
/// How a collating sequence orders two texts, each a length in bytes and a pointer.
pub type CompareCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int>;
/// Asked to define a collating sequence, by its UTF-8 name.
pub type CollationNeeded =
    Option<unsafe extern "C" fn(*mut c_void, *mut Sqlite3, c_int, *const c_char)>;
/// Asked to define a collating sequence, by its UTF-16 name.
pub type CollationNeeded16 =
    Option<unsafe extern "C" fn(*mut c_void, *mut Sqlite3, c_int, *const c_void)>;

pub(crate) type BodyFunction =
    unsafe extern "C" fn(*mut Sqlite3Context, c_int, *mut *mut Sqlite3Value);
type EndFunction = unsafe extern "C" fn(*mut Sqlite3Context);

/// The running call of a user function, `sqlite3_context`: what it was called with and what it
/// answers.
#[derive(Debug)]
pub struct Sqlite3Context {
    db: *const Sqlite3,
    function: usize,
    user_data: *mut c_void,
    memory: Option<*mut Vec<u64>>,
    steps: c_int,
    arguments: Vec<Datum>,
    answer: RefCell<Datum>,
    subtype: Cell<u32>,
    code: Cell<c_int>,
    message: RefCell<Option<String>>,
}

impl Sqlite3Context {
    pub(crate) fn new(db: *const Sqlite3, user_data: *mut c_void) -> Self {
        Self {
            db,
            function: 0,
            user_data,
            memory: None,
            steps: 0,
            arguments: Vec::new(),
            answer: RefCell::default(),
            subtype: Cell::new(0),
            code: Cell::new(SQLITE_OK),
            message: RefCell::default(),
        }
    }

    fn connection(&self) -> Option<&Sqlite3> {
        live!(self.db)
    }

    fn answers(&self, datum: Datum) {
        let length = match &datum {
            Datum::Text(text) => text.len(),
            Datum::Blob(bytes) => bytes.len(),
            _ => 0,
        };
        let most = self
            .connection()
            .map_or(usize::MAX, |connection| connection.limit(LIMIT_LENGTH));
        if length > most {
            self.fails(SQLITE_TOOBIG, None);
            return;
        }
        self.answer.replace(datum);
        self.code.set(SQLITE_OK);
        self.message.replace(None);
    }

    fn fails(&self, code: c_int, message: Option<String>) {
        self.code.set(code);
        self.message.replace(message);
    }

    /// What the call answered, or its error's message with the code kept for the statement.
    pub(crate) fn outcome(self) -> Result<Datum, String> {
        let code = self.code.get();
        let message = self.message.take();
        if code == SQLITE_OK && message.is_none() {
            let answer = self.answer.take();
            if let (subtype @ 1.., Datum::Text(text), Some(connection)) =
                (self.subtype.get(), &answer, self.connection())
            {
                let mut subtypes = connection.running.subtypes.borrow_mut();
                subtypes.insert(text.clone(), subtype);
            }
            return Ok(answer);
        }
        if let Some(connection) = self.connection() {
            connection.running.code.set(code.max(SQLITE_ERROR));
        }
        Err(message.unwrap_or_else(|| error_text(code).to_string_lossy().into_owned()))
    }
}

/// The arguments of a call as C sees them.
pub(crate) fn arguments_of(connection: Option<&Sqlite3>, values: &[Value]) -> Vec<Sqlite3Value> {
    values
        .iter()
        .map(|value| {
            let datum = Datum::of(value);
            let subtype = match (&datum, connection) {
                (Datum::Text(text), Some(connection)) => {
                    let subtypes = connection.running.subtypes.borrow();
                    subtypes.get(text).copied().unwrap_or(0)
                }
                _ => 0,
            };
            Sqlite3Value::with_subtype(datum, subtype)
        })
        .collect()
}

fn call_body(
    function: BodyFunction,
    mut context: Sqlite3Context,
    values: &[Value],
) -> Result<Datum, String> {
    let arguments = arguments_of(context.connection(), values);
    context.arguments = arguments.iter().map(Sqlite3Value::datum).collect();
    let mut pointers: Vec<*mut Sqlite3Value> = arguments
        .iter()
        .map(|argument| std::ptr::from_ref(argument).cast_mut())
        .collect();
    let count = crate::abi::as_int(pointers.len());
    call!(function, &raw mut context, count, pointers.as_mut_ptr());
    context.outcome()
}

fn call_end(function: EndFunction, mut context: Sqlite3Context) -> Result<Value, String> {
    call!(function, &raw mut context);
    context.outcome().map(|answer| answer.to_value())
}

/// The program's data for its functions, freed with the last of them.
struct UserData {
    db: *const Sqlite3,
    data: *mut c_void,
    destroy: Destructor,
}

// SAFETY: a connection is used by one thread at a time, which its mutex sees to, and the
// program's functions and data are only used inside calls on it.
unsafe impl Send for UserData {}
// SAFETY: as above.
unsafe impl Sync for UserData {}

impl Drop for UserData {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            call!(destroy, self.data);
        }
    }
}

#[derive(Clone, Copy)]
struct AggregateFunctions {
    step: BodyFunction,
    last: EndFunction,
    value: Option<EndFunction>,
    inverse: Option<BodyFunction>,
}

struct Group {
    functions: AggregateFunctions,
    user_data: Arc<UserData>,
    memory: Vec<u64>,
    steps: c_int,
}

impl Group {
    fn context(&mut self) -> Sqlite3Context {
        Sqlite3Context {
            memory: Some(&raw mut self.memory),
            steps: self.steps,
            function: self.functions.step as usize,
            ..Sqlite3Context::new(self.user_data.db, self.user_data.data)
        }
    }
}

impl NativeAggregateState for Group {
    fn step(&mut self, values: &[Value]) -> Result<(), String> {
        self.steps = self.steps.saturating_add(1);
        let context = self.context();
        call_body(self.functions.step, context, values).map(drop)
    }

    fn moves(&self) -> bool {
        self.functions.value.is_some() && self.functions.inverse.is_some()
    }

    fn remove(&mut self, values: &[Value]) -> Result<(), String> {
        let Some(inverse) = self.functions.inverse else {
            return Err("the aggregate has no inverse".to_owned());
        };
        self.steps = self.steps.saturating_sub(1);
        let context = self.context();
        call_body(inverse, context, values).map(drop)
    }

    fn current(&mut self) -> Result<Value, String> {
        let Some(value) = self.functions.value else {
            return Err("the aggregate has no value before its end".to_owned());
        };
        let context = self.context();
        call_end(value, context)
    }

    fn finish(mut self: Box<Self>) -> Result<Value, String> {
        let context = self.context();
        call_end(self.functions.last, context)
    }
}

/// What a definition of a function gives.
enum Definition {
    Scalar(BodyFunction),
    Aggregate(AggregateFunctions),
    Nothing,
}

fn is_name(name: Option<&str>) -> bool {
    name.is_some_and(|name| !name.is_empty() && name.len() <= MOST_NAME_BYTES)
}

fn define(
    db: *mut Sqlite3,
    name: Option<&str>,
    arguments: c_int,
    representation: c_int,
    definition: Option<Definition>,
    data: *mut c_void,
    destroy: Destructor,
) -> c_int {
    let user_data = UserData { db, data, destroy };
    let connection = enter!(db, SQLITE_MISUSE);
    let encoding = representation & 7;
    let (Some(name), Some(definition)) = (name, definition) else {
        return connection.fail(SQLITE_MISUSE);
    };
    if !is_name(Some(name))
        || !(-1..=MOST_ARGUMENTS).contains(&arguments)
        || representation & !ALL_FLAGS != 0
        || !(0..=SQLITE_ANY).contains(&encoding)
    {
        return connection.fail(SQLITE_MISUSE);
    }
    if connection.is_running() {
        return connection.record(
            SQLITE_BUSY,
            "unable to delete/modify user-function due to active statements",
        );
    }
    let count = usize::try_from(arguments).ok();
    let user_data = Arc::new(user_data);
    connection.define(|functions| match definition {
        Definition::Scalar(function) => {
            let native: NativeFunction = Arc::new(move |values: &[Value]| {
                let context = Sqlite3Context {
                    function: function as usize,
                    ..Sqlite3Context::new(user_data.db, user_data.data)
                };
                call_body(function, context, values).map(|answer| answer.to_value())
            });
            functions.define(name, count, native);
        }
        Definition::Aggregate(parts) => {
            let aggregate: NativeAggregate = Arc::new(move || {
                Box::new(Group {
                    functions: parts,
                    user_data: Arc::clone(&user_data),
                    memory: Vec::new(),
                    steps: 0,
                }) as Box<dyn NativeAggregateState>
            });
            functions.define_aggregate(name, count, aggregate);
        }
        Definition::Nothing => {
            functions.remove(name, count);
        }
    });
    connection.succeeded()
}

fn plain(
    function: ScalarCallback,
    step: ScalarCallback,
    last: FinalCallback,
) -> Option<Definition> {
    match (function, step, last) {
        (Some(function), None, None) => Some(Definition::Scalar(function)),
        (None, Some(step), Some(last)) => Some(Definition::Aggregate(AggregateFunctions {
            step,
            last,
            value: None,
            inverse: None,
        })),
        (None, None, None) => Some(Definition::Nothing),
        _ => None,
    }
}

/// Defines a scalar function that lives as long as the connection.
pub(crate) fn define_scalar(
    connection: &Sqlite3,
    name: &str,
    arguments: Option<usize>,
    function: BodyFunction,
    data: *mut c_void,
) {
    let user_data = Arc::new(UserData {
        db: connection.as_pointer(),
        data,
        destroy: None,
    });
    connection.define(|functions| {
        let native: NativeFunction = Arc::new(move |values: &[Value]| {
            let context = Sqlite3Context::new(user_data.db, user_data.data);
            call_body(function, context, values).map(|answer| answer.to_value())
        });
        functions.define(name, arguments, native);
    });
}

type Compare =
    unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int;

fn compared(encoding: c_int, compare: Compare, data: *mut c_void, texts: [&str; 2]) -> Ordering {
    let sides = texts.map(|text| match encoding {
        SQLITE_UTF8 => text.as_bytes().to_vec(),
        SQLITE_UTF16BE => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        SQLITE_UTF16LE => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        _ => text.encode_utf16().flat_map(u16::to_ne_bytes).collect(),
    });
    let [left, right] = &sides;
    let [left_length, right_length] = [left, right].map(|side| crate::abi::as_int(side.len()));
    call!(
        compare,
        data,
        left_length,
        left.as_ptr().cast(),
        right_length,
        right.as_ptr().cast(),
    )
    .cmp(&0)
}

fn define_collation(
    db: *mut Sqlite3,
    name: Option<&str>,
    encoding: c_int,
    data: *mut c_void,
    compare: CompareCallback,
    destroy: Destructor,
) -> c_int {
    let connection = enter!(db, SQLITE_MISUSE);
    let encoding = encoding & !SQLITE_UTF16_ALIGNED;
    let known = (SQLITE_UTF8..=SQLITE_UTF16).contains(&encoding) || encoding == 0;
    let Some(name) = name.filter(|_| known) else {
        return connection.fail(SQLITE_MISUSE);
    };
    let encoding = if encoding == 0 {
        SQLITE_UTF16
    } else {
        encoding
    };
    if connection.is_running() {
        return connection.record(
            SQLITE_BUSY,
            "unable to delete/modify collation sequence due to active statements",
        );
    }
    let user_data = UserData { db, data, destroy };
    connection.define(|functions| match compare {
        Some(compare) => {
            let collation: NativeCollation = Arc::new(move |left: &str, right: &str| {
                let user_data = &user_data;
                compared(encoding, compare, user_data.data, [left, right])
            });
            functions.define_collation(name, collation);
        }
        None => {
            functions.remove_collation(name);
        }
    });
    connection.succeeded()
}

/// Who is asked for a collating sequence that is not defined.
#[derive(Clone, Copy)]
pub(crate) enum CollationSource {
    Narrow(unsafe extern "C" fn(*mut c_void, *mut Sqlite3, c_int, *const c_char)),
    Wide(unsafe extern "C" fn(*mut c_void, *mut Sqlite3, c_int, *const c_void)),
}

/// Asks the program to define the collating sequence `name`, when it said it would.
/// Asks the program to define the collating sequence `name`; whether it is there now.
pub(crate) fn ask_for_collation(connection: &Sqlite3, name: &str) -> bool {
    let Some((source, argument)) = connection.collation_source.get() else {
        return false;
    };
    let db = connection.as_pointer();
    match source {
        CollationSource::Narrow(function) => {
            let name = CString::new(name).unwrap_or_default();
            call!(function, argument, db, SQLITE_UTF8, name.as_ptr());
        }
        CollationSource::Wide(function) => {
            let name = crate::value::wide(name);
            call!(function, argument, db, SQLITE_UTF16, name.as_ptr().cast());
        }
    }
    let functions = connection.functions.borrow();
    functions
        .collation_names()
        .any(|known| known.eq_ignore_ascii_case(name))
}

fn answer(context: *mut Sqlite3Context, datum: Datum) {
    if let Some(context) = live!(context) {
        context.answers(datum);
    }
}

fn answer_text(
    context: *mut Sqlite3Context,
    text: *const c_void,
    length: c_int,
    destructor: Destructor,
    big_endian: Option<bool>,
) {
    let units = match (big_endian, length) {
        (Some(big_endian), 0..) => bytes_in!(text, length).map(|bytes| units_in(bytes, big_endian)),
        // SAFETY: the caller passes that many readable bytes or text that ends in a zero unit.
        _ => unsafe { units_of(text, i64::from(length)) },
    };
    let native = cfg!(target_endian = "big");
    let swapped = length < 0 && big_endian.is_some_and(|big_endian| big_endian != native);
    let units = units.map(|units| match swapped {
        true => units.into_iter().map(u16::swap_bytes).collect(),
        false => units,
    });
    let datum = units.map_or(Datum::Null, |units| {
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        Datum::text_of_units(
            units[..end]
                .strip_prefix(&[0xfeff])
                .unwrap_or(&units[..end]),
        )
    });
    answer(context, datum);
    release(destructor, text.cast_mut());
}

fn until_nul(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}

c_api! {
    /// Defines, or with every function NULL removes, the SQL function `name` for a number of
    /// arguments (-1 for any): a scalar function with `function`, or an aggregate with `step`
    /// and `last`. `destroy` frees `data` once the definition goes.
    fn sqlite3_create_function_v2(
        db: *mut Sqlite3,
        name: *const c_char,
        arguments: c_int,
        representation: c_int,
        data: *mut c_void,
        function: ScalarCallback,
        step: ScalarCallback,
        last: FinalCallback,
        destroy: Destructor,
    ) -> c_int {
        let definition = plain(function, step, last);
        define(db, text_in!(name), arguments, representation, definition, data, destroy)
    }

    /// [`sqlite3_create_function_v2`] without a destructor.
    fn sqlite3_create_function(
        db: *mut Sqlite3,
        name: *const c_char,
        arguments: c_int,
        representation: c_int,
        data: *mut c_void,
        function: ScalarCallback,
        step: ScalarCallback,
        last: FinalCallback,
    ) -> c_int {
        let definition = plain(function, step, last);
        define(db, text_in!(name), arguments, representation, definition, data, None)
    }

    /// [`sqlite3_create_function`] with a UTF-16 name.
    fn sqlite3_create_function16(
        db: *mut Sqlite3,
        name: *const c_void,
        arguments: c_int,
        representation: c_int,
        data: *mut c_void,
        function: ScalarCallback,
        step: ScalarCallback,
        last: FinalCallback,
    ) -> c_int {
        // SAFETY: the caller passes text that ends in a zero unit.
        let name = unsafe { units_of(name, -1) }.map(|units| String::from_utf16_lossy(&units));
        let definition = plain(function, step, last);
        define(db, name.as_deref(), arguments, representation, definition, data, None)
    }

    /// Defines, or with every function NULL removes, an aggregate that is a window function too:
    /// `value` answers the frame so far, and `inverse` takes its oldest row out again.
    fn sqlite3_create_window_function(
        db: *mut Sqlite3,
        name: *const c_char,
        arguments: c_int,
        representation: c_int,
        data: *mut c_void,
        step: ScalarCallback,
        last: FinalCallback,
        value: FinalCallback,
        inverse: ScalarCallback,
        destroy: Destructor,
    ) -> c_int {
        let definition = match (step, last, value, inverse) {
            (Some(step), Some(last), Some(_), Some(_)) => {
                Some(Definition::Aggregate(AggregateFunctions { step, last, value, inverse }))
            }
            (Some(step), Some(last), None, None) => {
                Some(Definition::Aggregate(AggregateFunctions { step, last, value, inverse }))
            }
            (None, None, None, None) => Some(Definition::Nothing),
            _ => None,
        };
        define(db, text_in!(name), arguments, representation, definition, data, destroy)
    }

    /// Makes sure there is a function `name` for a number of arguments, one that fails when
    /// there is none, so that a virtual table can take its place.
    fn sqlite3_overload_function(
        db: *mut Sqlite3,
        name: *const c_char,
        arguments: c_int,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let Some(name) = text_in!(name).filter(|_| arguments >= -2) else {
            return connection.fail(SQLITE_MISUSE);
        };
        let sql = "SELECT 1 FROM pragma_function_list WHERE name = ?1 AND narg IN (?2, -1)";
        let wanted = [
            Datum::Text(name.to_ascii_lowercase()),
            Datum::Integer(i64::from(arguments)),
        ];
        match connection.rows(sql, &wanted) {
            Ok(rows) if rows.is_empty() => {
                let message = format!("unable to use function {name} in the requested context");
                let native: NativeFunction = Arc::new(move |_: &[Value]| Err(message.clone()));
                let count = usize::try_from(arguments).ok();
                connection.define(|functions| functions.define(name, count, native));
                connection.succeeded()
            }
            Ok(_) => connection.succeeded(),
            Err(code) => code,
        }
    }

    /// Defines, or with a NULL function removes, a collating sequence; `destroy` frees `data`
    /// once it goes.
    fn sqlite3_create_collation_v2(
        db: *mut Sqlite3,
        name: *const c_char,
        encoding: c_int,
        data: *mut c_void,
        compare: CompareCallback,
        destroy: Destructor,
    ) -> c_int {
        define_collation(db, text_in!(name), encoding, data, compare, destroy)
    }

    /// [`sqlite3_create_collation_v2`] without a destructor.
    fn sqlite3_create_collation(
        db: *mut Sqlite3,
        name: *const c_char,
        encoding: c_int,
        data: *mut c_void,
        compare: CompareCallback,
    ) -> c_int {
        define_collation(db, text_in!(name), encoding, data, compare, None)
    }

    /// [`sqlite3_create_collation`] with a UTF-16 name.
    fn sqlite3_create_collation16(
        db: *mut Sqlite3,
        name: *const c_void,
        encoding: c_int,
        data: *mut c_void,
        compare: CompareCallback,
    ) -> c_int {
        // SAFETY: the caller passes text that ends in a zero unit.
        let name = unsafe { units_of(name, -1) }.map(|units| String::from_utf16_lossy(&units));
        define_collation(db, name.as_deref(), encoding, data, compare, None)
    }

    /// Has `function` asked for each collating sequence a statement names that is not defined.
    fn sqlite3_collation_needed(
        db: *mut Sqlite3,
        argument: *mut c_void,
        function: CollationNeeded,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let source = function.map(|function| (CollationSource::Narrow(function), argument));
        connection.collation_source.set(source);
        SQLITE_OK
    }

    /// [`sqlite3_collation_needed`] with UTF-16 names.
    fn sqlite3_collation_needed16(
        db: *mut Sqlite3,
        argument: *mut c_void,
        function: CollationNeeded16,
    ) -> c_int {
        let connection = enter!(db, SQLITE_MISUSE);
        let source = function.map(|function| (CollationSource::Wide(function), argument));
        connection.collation_source.set(source);
        SQLITE_OK
    }

    /// The function answers NULL.
    fn sqlite3_result_null(context: *mut Sqlite3Context) {
        answer(context, Datum::Null);
    }

    /// The function answers a 32-bit integer.
    fn sqlite3_result_int(context: *mut Sqlite3Context, value: c_int) {
        answer(context, Datum::Integer(i64::from(value)));
    }

    /// The function answers a 64-bit integer.
    fn sqlite3_result_int64(context: *mut Sqlite3Context, value: i64) {
        answer(context, Datum::Integer(value));
    }

    /// The function answers a floating-point number, or NULL for none.
    fn sqlite3_result_double(context: *mut Sqlite3Context, value: c_double) {
        answer(context, if value.is_nan() { Datum::Null } else { Datum::Real(value) });
    }

    /// The function answers `length` bytes of UTF-8 text (up to its NUL when negative), which is
    /// copied and then freed with the destructor.
    fn sqlite3_result_text(
        context: *mut Sqlite3Context,
        text: *const c_char,
        length: c_int,
        destructor: Destructor,
    ) {
        let datum = bytes_in!(text, length)
            .map_or(Datum::Null, |bytes| Datum::text_of(until_nul(bytes)));
        answer(context, datum);
        release(destructor, text.cast_mut().cast());
    }

    /// The function answers text of a 64-bit length in one of SQLite's encodings.
    fn sqlite3_result_text64(
        context: *mut Sqlite3Context,
        text: *const c_char,
        length: u64,
        destructor: Destructor,
        encoding: c_uchar,
    ) {
        let most = u64::try_from(i32::MAX).unwrap_or(0);
        if length > most {
            // SAFETY: the same contract.
            unsafe { sqlite3_result_error_toobig(context) };
        } else {
            let datum = bytes_in!(text, length as i64)
                .and_then(|bytes| text_datum(bytes, c_int::from(encoding)));
            answer(context, datum.unwrap_or_default());
        }
        release(destructor, text.cast_mut().cast());
    }

    /// The function answers UTF-16 text in this machine's byte order.
    fn sqlite3_result_text16(
        context: *mut Sqlite3Context,
        text: *const c_void,
        length: c_int,
        destructor: Destructor,
    ) {
        answer_text(context, text, length, destructor, None);
    }

    /// The function answers little-endian UTF-16 text.
    fn sqlite3_result_text16le(
        context: *mut Sqlite3Context,
        text: *const c_void,
        length: c_int,
        destructor: Destructor,
    ) {
        answer_text(context, text, length, destructor, Some(false));
    }

    /// The function answers big-endian UTF-16 text.
    fn sqlite3_result_text16be(
        context: *mut Sqlite3Context,
        text: *const c_void,
        length: c_int,
        destructor: Destructor,
    ) {
        answer_text(context, text, length, destructor, Some(true));
    }

    /// The function answers the text of a `sqlite3_str`, which stays the program's.
    fn sqlite3_result_str(context: *mut Sqlite3Context, text: *mut Sqlite3Str, _flags: c_int) {
        // SAFETY: the same contract.
        let error = unsafe { crate::printf::sqlite3_str_errcode(text) };
        if error != SQLITE_OK {
            // SAFETY: the same contract.
            unsafe { sqlite3_result_error_code(context, error) };
            return;
        }
        // SAFETY: the same contract.
        let value = unsafe { crate::printf::sqlite3_str_value(text) };
        answer(context, Datum::text_of(bytes_in!(value, -1).unwrap_or_default()));
    }

    /// The function answers `length` bytes as a blob, copied as for [`sqlite3_result_text`].
    fn sqlite3_result_blob(
        context: *mut Sqlite3Context,
        blob: *const c_void,
        length: c_int,
        destructor: Destructor,
    ) {
        let datum = bytes_in!(blob, length.max(0))
            .map_or(Datum::Null, |bytes| Datum::Blob(bytes.to_vec()));
        answer(context, datum);
        release(destructor, blob.cast_mut());
    }

    /// The function answers a blob of a 64-bit length.
    fn sqlite3_result_blob64(
        context: *mut Sqlite3Context,
        blob: *const c_void,
        length: u64,
        destructor: Destructor,
    ) {
        match c_int::try_from(length) {
            // SAFETY: the same contract.
            Ok(length) => unsafe { sqlite3_result_blob(context, blob, length, destructor) },
            Err(_) => {
                // SAFETY: the same contract.
                unsafe { sqlite3_result_error_toobig(context) };
                release(destructor, blob.cast_mut());
            }
        }
    }

    /// The function answers a blob of `length` zero bytes.
    fn sqlite3_result_zeroblob(context: *mut Sqlite3Context, length: c_int) {
        answer(context, Datum::Blob(vec![0; usize::try_from(length).unwrap_or(0)]));
    }

    /// The function answers a blob of a 64-bit number of zero bytes, or fails when there are too
    /// many.
    fn sqlite3_result_zeroblob64(context: *mut Sqlite3Context, length: u64) -> c_int {
        let Some(running) = live!(context) else {
            return SQLITE_MISUSE;
        };
        let most = running
            .connection()
            .map_or(0, |connection| connection.limit(LIMIT_LENGTH) as u64);
        if length > most {
            running.fails(SQLITE_TOOBIG, None);
            return SQLITE_TOOBIG;
        }
        running.answers(Datum::Blob(vec![0; length as usize]));
        SQLITE_OK
    }

    /// The function answers a copy of a value.
    fn sqlite3_result_value(context: *mut Sqlite3Context, value: *mut Sqlite3Value) {
        let value = live!(value);
        if let Some(context) = live!(context) {
            context.subtype.set(value.map_or(0, Sqlite3Value::subtype));
            context.answers(datum_of(value));
        }
    }

    /// The function answers NULL to SQL, and `pointer` to a function that asks for the same
    /// `kind`.
    fn sqlite3_result_pointer(
        context: *mut Sqlite3Context,
        pointer: *mut c_void,
        kind: *const c_char,
        destructor: Destructor,
    ) {
        let held = HeldPointer::new(pointer, text_in!(kind).unwrap_or_default(), destructor);
        let Some(running) = live!(context) else {
            return;
        };
        running.answers(held.datum());
        if let Some(connection) = running.connection() {
            connection.running.pointers.borrow_mut().push(held);
        }
    }

    /// Gives the function's answer a subtype that a function around it can ask for.
    fn sqlite3_result_subtype(context: *mut Sqlite3Context, subtype: c_uint) {
        if let Some(context) = live!(context) {
            context.subtype.set(subtype & 0xff);
        }
    }

    /// The function fails with `length` bytes of `message` (up to its NUL when negative).
    fn sqlite3_result_error(
        context: *mut Sqlite3Context,
        message: *const c_char,
        length: c_int,
    ) {
        if let Some(context) = live!(context) {
            let text = bytes_in!(message, length).unwrap_or_default();
            let text = String::from_utf8_lossy(until_nul(text)).into_owned();
            context.fails(SQLITE_ERROR, Some(text));
        }
    }

    /// The function fails with a UTF-16 message.
    fn sqlite3_result_error16(
        context: *mut Sqlite3Context,
        message: *const c_void,
        length: c_int,
    ) {
        if let Some(context) = live!(context) {
            // SAFETY: the caller passes that many bytes or text that ends in a zero unit.
            let units = unsafe { units_of(message, i64::from(length)) }.unwrap_or_default();
            context.fails(SQLITE_ERROR, Some(String::from_utf16_lossy(&units)));
        }
    }

    /// The function fails with a result code, keeping a message set before.
    fn sqlite3_result_error_code(context: *mut Sqlite3Context, code: c_int) {
        if let Some(context) = live!(context) {
            context.code.set(if code == SQLITE_OK { SQLITE_ERROR } else { code });
        }
    }

    /// The function fails because a value is too large.
    fn sqlite3_result_error_toobig(context: *mut Sqlite3Context) {
        if let Some(context) = live!(context) {
            context.fails(SQLITE_TOOBIG, None);
        }
    }

    /// The function fails for lack of memory.
    fn sqlite3_result_error_nomem(context: *mut Sqlite3Context) {
        if let Some(context) = live!(context) {
            context.fails(SQLITE_NOMEM, None);
        }
    }

    /// The data given when the running function was defined.
    fn sqlite3_user_data(context: *mut Sqlite3Context) -> *mut c_void {
        live!(context).map_or(std::ptr::null_mut(), |context| context.user_data)
    }

    /// The connection running the function.
    fn sqlite3_context_db_handle(context: *mut Sqlite3Context) -> *mut Sqlite3 {
        live!(context).map_or(std::ptr::null_mut(), |context| context.db.cast_mut())
    }

    /// The running aggregate group's own memory: `bytes` zeroed bytes, aligned to 8, made by the
    /// first call and the same at every later one; NULL when none was made and `bytes` is 0 or
    /// below.
    fn sqlite3_aggregate_context(context: *mut Sqlite3Context, bytes: c_int) -> *mut c_void {
        let Some(memory) = live!(context).and_then(|context| context.memory) else {
            return std::ptr::null_mut();
        };
        // SAFETY: the memory belongs to the group whose step or end is running.
        let memory = unsafe { &mut *memory };
        if memory.is_empty() {
            let Some(bytes) = usize::try_from(bytes).ok().filter(|bytes| *bytes > 0) else {
                return std::ptr::null_mut();
            };
            memory.resize(bytes.div_ceil(8), 0);
        }
        memory.as_mut_ptr().cast()
    }

    /// How many rows the running aggregate group has stepped.
    fn sqlite3_aggregate_count(context: *mut Sqlite3Context) -> c_int {
        live!(context).map_or(0, |context| context.steps)
    }

    /// Keeps data about an argument until the statement ends, for later calls of the function
    /// with the same argument; a negative place keeps it for every call.
    fn sqlite3_set_auxdata(
        context: *mut Sqlite3Context,
        place: c_int,
        data: *mut c_void,
        destroy: Destructor,
    ) {
        let running = live!(context);
        let connection = running.and_then(Sqlite3Context::connection);
        let (Some(running), Some(connection)) = (running, connection) else {
            release(destroy, data);
            return;
        };
        let kept = Kept {
            function: running.function,
            place,
            argument: running.argument(place),
            data,
            destroy,
        };
        let mut all = connection.running.kept.borrow_mut();
        let before = all
            .iter()
            .position(|known| {
                known.function == kept.function
                    && known.place == place
                    && known.argument == kept.argument
            })
            .map(|at| all.swap_remove(at));
        all.push(kept);
        drop(all);
        drop(before);
    }

    /// The data kept about an argument, NULL for none (see [`sqlite3_set_auxdata`]).
    fn sqlite3_get_auxdata(context: *mut Sqlite3Context, place: c_int) -> *mut c_void {
        let running = live!(context);
        let connection = running.and_then(Sqlite3Context::connection);
        let (Some(running), Some(connection)) = (running, connection) else {
            return std::ptr::null_mut();
        };
        let argument = running.argument(place);
        let all = connection.running.kept.borrow();
        all.iter()
            .find(|known| {
                known.function == running.function
                    && known.place == place
                    && known.argument == argument
            })
            .map_or(std::ptr::null_mut(), |known| known.data)
    }
}

impl Sqlite3Context {
    fn argument(&self, place: c_int) -> Datum {
        usize::try_from(place)
            .ok()
            .and_then(|place| self.arguments.get(place).cloned())
            .unwrap_or_default()
    }
}
