//! Functions written in Python, Perl, Tcl, JavaScript and Lua: how `eggdb-scripts` sees SQL's values
//! and SQL sees what a script returns. Running them is `plpgsql/run/scripts.rs`.

use crate::arrays::{ArrayElement, ArrayValue};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::records::{self, RECORD_OID, RecordValue};
use crate::routines::RoutineDefinition;
use crate::schemas::base_name;
use crate::settings::Settings;
use crate::types::{Conversion, DefinedKind, DefinedType, DefinedValue, SqlType, Value, convert, parse_input};
use crate::user_types::Attribute;
use eggdb_scripts::{Data, Language, Limits, ScriptError, Shared, data_of_json, json_of, text_of};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, PoisonError};

const MILLISECONDS_FROM_1970_TO_2000: f64 = 946_684_800_000.0;
const MICROSECONDS_PER_DAY: i64 = 86_400_000_000;
/// The most steps one call of a script may take; a role's own value caps its sessions'.
pub(crate) const STEPS_SETTING: &str = "eggdb.script_steps";
/// The most memory in megabytes one call of a script may use; a role's own value caps its sessions'.
pub(crate) const MEMORY_SETTING: &str = "eggdb.script_memory";

/// A procedural language whose functions run in a sandboxed interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ScriptLanguage {
    PlPython3u,
    PlPerl,
    PlPerlu,
    PlTcl,
    PlTclu,
    PlV8,
    PlLua,
    PlLuau,
}

impl ScriptLanguage {
    pub(crate) const ALL: [Self; 8] = [
        Self::PlPython3u,
        Self::PlPerl,
        Self::PlPerlu,
        Self::PlTcl,
        Self::PlTclu,
        Self::PlV8,
        Self::PlLua,
        Self::PlLuau,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PlPython3u => "plpython3u",
            Self::PlPerl => "plperl",
            Self::PlPerlu => "plperlu",
            Self::PlTcl => "pltcl",
            Self::PlTclu => "pltclu",
            Self::PlV8 => "plv8",
            Self::PlLua => "pllua",
            Self::PlLuau => "plluau",
        }
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.name() == name)
    }

    pub(crate) fn language(self) -> Language {
        match self {
            Self::PlPython3u => Language::Python,
            Self::PlPerl | Self::PlPerlu => Language::Perl,
            Self::PlTcl | Self::PlTclu => Language::Tcl,
            Self::PlV8 => Language::JavaScript,
            Self::PlLua | Self::PlLuau => Language::Lua,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self.language() {
            Language::Python => "PL/Python",
            Language::Perl => "PL/Perl",
            Language::Tcl => "PL/Tcl",
            Language::JavaScript => "PL/v8",
            Language::Lua => "PL/Lua",
        }
    }

    fn reads_json(self) -> bool {
        matches!(self.language(), Language::JavaScript | Language::Lua)
    }

    /// Whether a row a trigger function changed keeps the columns it doesn't name.
    pub(crate) fn keeps_unnamed_columns(self) -> bool {
        matches!(self.language(), Language::Python | Language::Perl)
    }

    /// Whether a row that names a column its type doesn't have is an error.
    pub(crate) fn refuses_unknown_columns(self) -> bool {
        self.language() != Language::JavaScript
    }
}

pub(crate) fn check(definition: &RoutineDefinition, language: ScriptLanguage) -> SqlResult<()> {
    eggdb_scripts::check(language.language(), &definition.body).map_err(|error| {
        let line = if error.line > 0 { format!(" near line {}", error.line) } else { String::new() };
        let name = base_name(&definition.name);
        failure(error).with_context(format!("compilation of {} function \"{name}\"{line}", language.label()))
    })
}

/// A script's error as the statement's.
pub(crate) fn failure(error: ScriptError) -> SqlError {
    let state = SqlState::from_text(&error.sqlstate).unwrap_or(SqlState::EXTERNAL_ROUTINE_EXCEPTION);
    let mut made = SqlError::new(state, error.message);
    if let Some(detail) = error.detail {
        made = made.with_detail(detail);
    }
    if let Some(hint) = error.hint {
        made = made.with_hint(hint);
    }
    made
}

/// The most a role's scripts may use: what `ALTER ROLE ... SET` gave it when its session logged in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ScriptCeiling {
    steps: Option<u64>,
    megabytes: Option<u64>,
}

impl ScriptCeiling {
    pub(crate) fn of_settings(settings: &[(String, String)]) -> Self {
        let number = |wanted: &str| {
            let (_, value) = settings.iter().rev().find(|(name, _)| name == wanted)?;
            value.trim().parse().ok()
        };
        Self { steps: number(STEPS_SETTING), megabytes: number(MEMORY_SETTING) }
    }
}

/// The defaults, lowered by the role's ceiling and by the session's own settings.
pub(crate) fn limits_for(settings: &Settings) -> Limits {
    let defaults = Limits::default();
    let of_session = |name: &str| settings.get(name).ok().and_then(|value| value.trim().parse::<u64>().ok());
    let lowest = |default: u64, ceiling: Option<u64>, name: &str| {
        [ceiling, of_session(name)].into_iter().flatten().fold(default, u64::min)
    };
    let ceiling = settings.script_ceiling;
    let megabytes = lowest((defaults.bytes >> 20) as u64, ceiling.megabytes, MEMORY_SETTING);
    Limits {
        steps: lowest(defaults.steps, ceiling.steps, STEPS_SETTING),
        bytes: usize::try_from(megabytes).map_or(defaults.bytes, |megabytes| megabytes << 20),
    }
}

#[derive(Debug, Default)]
struct Kept {
    session: Vec<(String, Data)>,
    functions: HashMap<String, Vec<(String, Data)>>,
}

/// What a session's scripts keep between calls, apart for each language and role, so that a
/// function running with its owner's rights never reads what another role left.
#[derive(Debug, Default)]
pub(crate) struct ScriptStates(Mutex<HashMap<(Language, String), Kept>>);

/// Whose kept values a call reads and writes.
pub(crate) struct StateKey {
    owner: (Language, String),
    function: String,
}

impl StateKey {
    pub(crate) fn of(language: ScriptLanguage, settings: &Settings, definition: &RoutineDefinition) -> Self {
        let mut hasher = DefaultHasher::new();
        definition.body.hash(&mut hasher);
        Self {
            owner: (language.language(), settings.checked_role.clone().unwrap_or_default()),
            function: format!("{}\0{:x}", crate::plpgsql::usage_name(definition), hasher.finish()),
        }
    }
}

impl ScriptStates {
    fn kept(&self) -> std::sync::MutexGuard<'_, HashMap<(Language, String), Kept>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn shared(&self, key: &StateKey) -> Shared {
        self.kept()
            .get(&key.owner)
            .map(|kept| Shared {
                function: kept.functions.get(&key.function).cloned().unwrap_or_default(),
                session: kept.session.clone(),
            })
            .unwrap_or_default()
    }

    pub(crate) fn keep(&self, key: StateKey, shared: Shared) {
        let mut states = self.kept();
        if shared.function.is_empty() && shared.session.is_empty() && !states.contains_key(&key.owner) {
            return;
        }
        let kept = states.entry(key.owner).or_default();
        kept.session = shared.session;
        if shared.function.is_empty() {
            kept.functions.remove(&key.function);
        } else {
            kept.functions.insert(key.function, shared.function);
        }
    }
}

fn moment(micros: i64, value: &Value) -> Data {
    let text = value.to_text().unwrap_or_default();
    if micros == i64::MAX || micros == i64::MIN {
        return Data::Text(text);
    }
    Data::Moment(micros as f64 / 1000.0 + MILLISECONDS_FROM_1970_TO_2000, text)
}

/// An SQL value as a script of `language` is given it.
pub(crate) fn data_of(value: &Value, language: ScriptLanguage) -> Data {
    match value {
        Value::Null => Data::Null,
        Value::Boolean(value) => Data::Boolean(*value),
        Value::SmallInt(number) => Data::Integer(i64::from(*number)),
        Value::Integer(number) => Data::Integer(i64::from(*number)),
        Value::BigInt(number) => Data::Integer(*number),
        Value::Oid(number) => Data::Integer(i64::from(*number)),
        Value::Real(number) if matches!(language.language(), Language::Perl | Language::Tcl) => {
            Data::Float(number.to_string().parse().unwrap_or(f64::from(*number)))
        }
        Value::Real(number) => Data::Float(f64::from(*number)),
        Value::Double(number) => Data::Float(*number),
        Value::Numeric(number) => Data::Decimal(number.to_text()),
        Value::Text(text) | Value::Bpchar(text) => Data::Text(text.clone()),
        Value::Json(text) | Value::Jsonb(text) if language.reads_json() => {
            data_of_json(text).unwrap_or_else(|| Data::Text(text.clone()))
        }
        Value::Json(text) | Value::Jsonb(text) => Data::Text(text.clone()),
        Value::Date(days) if *days == i32::MAX || *days == i32::MIN => Data::Text(value.to_text().unwrap_or_default()),
        Value::Date(days) => moment(i64::from(*days).saturating_mul(MICROSECONDS_PER_DAY), value),
        Value::Timestamp(micros) | Value::TimestampTz(micros) => moment(*micros, value),
        Value::Bytea(bytes) => Data::Bytes(bytes.clone()),
        Value::Array(array) => Data::List(array.items.iter().map(|item| data_of(item, language)).collect()),
        Value::Defined(defined) => match defined.as_ref() {
            DefinedValue::Record(record) => row_data(record, language),
            _ => Data::Text(value.to_text().unwrap_or_default()),
        },
        other => Data::Text(other.to_text().unwrap_or_default()),
    }
}

pub(crate) fn row_data(record: &RecordValue, language: ScriptLanguage) -> Data {
    let mut names = records::field_names(record).into_iter();
    let fields = record.fields.iter().enumerate().map(|(at, field)| {
        let name = names.next().unwrap_or_else(|| format!("f{}", at + 1));
        (name, data_of(field, language))
    });
    Data::Map(fields.collect())
}

fn is_true(data: &Data, language: Language) -> bool {
    if language == Language::Lua {
        return !matches!(data, Data::Null | Data::Boolean(false));
    }
    match data {
        Data::Null | Data::Code(_) => false,
        Data::Boolean(value) => *value,
        Data::Integer(number) => *number != 0,
        Data::Float(number) => *number != 0.0 && (language == Language::Python || !number.is_nan()),
        Data::Decimal(text) => text.bytes().any(|byte| (b'1'..=b'9').contains(&byte)) || text.eq_ignore_ascii_case("nan"),
        Data::Text(text) => !text.is_empty(),
        Data::Moment(..) => true,
        Data::Bytes(bytes) => language == Language::JavaScript || !bytes.is_empty(),
        Data::List(items) => language == Language::JavaScript || !items.is_empty(),
        Data::Map(entries) => language == Language::JavaScript || !entries.is_empty(),
    }
}

fn hstore_text(entries: &[(String, Data)], language: Language) -> String {
    let quoted = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
    let pairs = entries.iter().map(|(name, value)| match value {
        Data::Null => format!("{}=>NULL", quoted(name)),
        value => format!("{}=>{}", quoted(name), quoted(&text_of(language, value))),
    });
    pairs.collect::<Vec<_>>().join(", ")
}

/// What a script returned as a value of `sql_type`: numbers and truth values as themselves, lists
/// as arrays, names with values as rows or JSON, and the rest through the type's input text.
pub(crate) fn value_of(data: Data, sql_type: SqlType, language: ScriptLanguage) -> SqlResult<Value> {
    let spoken = language.language();
    match (sql_type, data) {
        (_, Data::Null | Data::Code(_)) => Ok(Value::Null),
        (SqlType::Dynamic(_), data) => natural(data, language),
        (SqlType::Boolean, data)
            if matches!(spoken, Language::Python | Language::JavaScript | Language::Lua) =>
        {
            Ok(Value::Boolean(is_true(&data, spoken)))
        }
        (SqlType::Array(element), data) => array_of(data, element, language).map(|array| Value::Array(Box::new(array))),
        (SqlType::Json | SqlType::Jsonb, data) => {
            let text = match data {
                Data::Text(text) if !language.reads_json() => text,
                data => json_of(&data),
            };
            parse_input(&text, sql_type)
        }
        (SqlType::Bytea, Data::Bytes(bytes)) => Ok(Value::Bytea(bytes)),
        (SqlType::Defined(defined), data) if defined.kind == DefinedKind::Composite => {
            match crate::user_types::composite_attributes(defined.oid) {
                Some(attributes) if defined.oid != RECORD_OID => {
                    let columns: Vec<(String, SqlType)> =
                        attributes.into_iter().map(|attribute| (attribute.name, attribute.sql_type)).collect();
                    row_of(data, &columns, defined.oid, language)
                }
                _ => record_of(data, language),
            }
        }
        (SqlType::Defined(defined), data) if defined.kind == DefinedKind::Domain => {
            let base = crate::user_types::domain_base(defined.oid).unwrap_or(SqlType::Text);
            convert(value_of(data, base, language)?, sql_type, Conversion::Assignment)
        }
        (SqlType::Defined(DefinedType::HSTORE), Data::Map(entries)) => {
            parse_input(&hstore_text(&entries, spoken), sql_type)
        }
        (SqlType::SmallInt | SqlType::Integer | SqlType::BigInt, Data::Integer(number)) => {
            convert(Value::BigInt(number), sql_type, Conversion::Assignment)
        }
        (SqlType::SmallInt | SqlType::Integer | SqlType::BigInt, Data::Float(number))
            if spoken == Language::JavaScript && number.is_finite() =>
        {
            convert(Value::Double(number.trunc()), sql_type, Conversion::Assignment)
        }
        (SqlType::Real | SqlType::Double, Data::Float(number)) => {
            convert(Value::Double(number), sql_type, Conversion::Assignment)
        }
        (SqlType::TimestampTz(_), Data::Moment(milliseconds, _)) if milliseconds.is_finite() => {
            convert(Value::TimestampTz(micros_of(milliseconds)), sql_type, Conversion::Assignment)
        }
        (SqlType::Date | SqlType::Timestamp(_), Data::Moment(milliseconds, _)) if milliseconds.is_finite() => {
            convert(Value::Timestamp(micros_of(milliseconds)), sql_type, Conversion::Assignment)
        }
        (SqlType::Text | SqlType::Varchar(_) | SqlType::Bpchar(_), data) => {
            convert(Value::Text(text_of(spoken, &data)), sql_type, Conversion::Assignment)
        }
        (_, data) => parse_input(&text_of(spoken, &data), sql_type),
    }
}

fn micros_of(milliseconds: f64) -> i64 {
    ((milliseconds - MILLISECONDS_FROM_1970_TO_2000) * 1000.0).round() as i64
}

fn array_of(data: Data, element: ArrayElement, language: ScriptLanguage) -> SqlResult<ArrayValue> {
    let items = match data {
        Data::List(items) => items,
        data => {
            let text = text_of(language.language(), &data);
            return match parse_input(&text, SqlType::Array(element))? {
                Value::Array(array) => Ok(*array),
                _ => Ok(ArrayValue::new(element, Vec::new())),
            };
        }
    };
    if items.iter().any(|item| matches!(item, Data::List(_))) {
        let rows = items.into_iter().map(|item| match item {
            item @ Data::List(_) => array_of(item, element, language),
            _ => Err(SqlError::new(
                SqlState::ARRAY_SUBSCRIPT_ERROR,
                "multidimensional arrays must have array expressions with matching dimensions",
            )),
        });
        return crate::array_dimensions::stacked(element, rows.collect::<SqlResult<_>>()?);
    }
    let values = items.into_iter().map(|item| value_of(item, element.sql_type(), language));
    Ok(ArrayValue::new(element, values.collect::<SqlResult<_>>()?))
}

/// The type a value nobody declared one for takes.
pub(crate) fn natural(data: Data, language: ScriptLanguage) -> SqlResult<Value> {
    let sql_type = match &data {
        Data::Null | Data::Code(_) => return Ok(Value::Null),
        Data::Boolean(_) => SqlType::Boolean,
        Data::Integer(number) if i32::try_from(*number).is_ok() => SqlType::Integer,
        Data::Integer(_) => SqlType::BigInt,
        Data::Float(_) => SqlType::Double,
        Data::Decimal(_) => SqlType::Numeric(None),
        Data::Text(_) => SqlType::Text,
        Data::Moment(..) => SqlType::TimestampTz(None),
        Data::Bytes(_) => SqlType::Bytea,
        Data::Map(_) => SqlType::Jsonb,
        Data::List(items) => match element_of(items) {
            Some(element) => SqlType::Array(element),
            None => SqlType::Jsonb,
        },
    };
    value_of(data, sql_type, language)
}

fn element_of(items: &[Data]) -> Option<ArrayElement> {
    let mut found = None;
    for item in items {
        let element = match item {
            Data::Null | Data::Code(_) => continue,
            Data::Map(_) => return None,
            Data::List(items) => element_of(items)?,
            Data::Boolean(_) => ArrayElement::Boolean,
            Data::Integer(_) => ArrayElement::BigInt,
            Data::Float(_) => ArrayElement::Double,
            Data::Decimal(_) => ArrayElement::Numeric,
            Data::Moment(..) => ArrayElement::TimestampTz,
            Data::Bytes(_) => ArrayElement::Bytea,
            Data::Text(_) => ArrayElement::Text,
        };
        found = Some(match (found, element) {
            (None, element) => element,
            (Some(known), element) if known == element => element,
            (Some(ArrayElement::BigInt), ArrayElement::Double) | (Some(ArrayElement::Double), ArrayElement::BigInt) => {
                ArrayElement::Double
            }
            _ => ArrayElement::Text,
        });
    }
    Some(found.unwrap_or(ArrayElement::Text))
}

fn nonexistent_column(name: &str) -> SqlError {
    SqlError::new(SqlState::UNDEFINED_COLUMN, format!("the row names a nonexistent column \"{name}\""))
}

/// Refuses names in `entries` that `columns` lacks, in the languages that mind them.
pub(crate) fn check_names<'n>(
    entries: &[(String, Data)],
    columns: impl Iterator<Item = &'n str> + Clone,
    language: ScriptLanguage,
) -> SqlResult<()> {
    if !language.refuses_unknown_columns() {
        return Ok(());
    }
    let unknown = entries.iter().find(|(name, _)| !columns.clone().any(|column| column == name));
    unknown.map_or(Ok(()), |(name, _)| Err(nonexistent_column(name)))
}

/// What a script returned as a row of `columns`: names with values, a list in their order, or the
/// row's text.
pub(crate) fn row_of(
    data: Data,
    columns: &[(String, SqlType)],
    type_oid: u32,
    language: ScriptLanguage,
) -> SqlResult<Value> {
    let names = || columns.iter().map(|(name, _)| name.clone()).collect();
    let fields = match data {
        Data::Null | Data::Code(_) => return Ok(Value::Null),
        Data::Map(entries) => {
            check_names(&entries, columns.iter().map(|(name, _)| name.as_str()), language)?;
            let mut given: HashMap<String, Data> = entries.into_iter().collect();
            let mut fields = Vec::with_capacity(columns.len());
            for (name, sql_type) in columns {
                let data = match given.remove(name) {
                    Some(data) => data,
                    None if language == ScriptLanguage::PlPython3u => {
                        return Err(SqlError::new(
                            SqlState::UNDEFINED_COLUMN,
                            format!("key \"{name}\" not found in mapping"),
                        )
                        .with_hint(
                            "Give the mapping that key; the value None makes the column null.",
                        ));
                    }
                    None => Data::Null,
                };
                fields.push(value_of(data, *sql_type, language)?);
            }
            fields
        }
        Data::List(items) => {
            if items.len() != columns.len() {
                return Err(SqlError::new(
                    SqlState::DATATYPE_MISMATCH,
                    "length of returned sequence did not match number of columns in row",
                )
                .with_detail(format!("It has {} items, and the row {} columns.", items.len(), columns.len())));
            }
            let fields = items.into_iter().zip(columns).map(|(item, (_, sql_type))| value_of(item, *sql_type, language));
            fields.collect::<SqlResult<_>>()?
        }
        Data::Text(text) => {
            let attributes: Vec<Attribute> =
                columns.iter().map(|(name, sql_type)| Attribute { name: name.clone(), sql_type: *sql_type }).collect();
            match records::parse_text(&text, type_oid, &attributes)? {
                Value::Defined(defined) => match *defined {
                    DefinedValue::Record(record) => record.fields,
                    _ => return Err(not_a_row(language)),
                },
                _ => return Err(not_a_row(language)),
            }
        }
        data => match columns {
            [(_, sql_type)] => vec![value_of(data, *sql_type, language)?],
            _ => return Err(not_a_row(language)),
        },
    };
    Ok(records::record_value(type_oid, fields, names()))
}

fn not_a_row(language: ScriptLanguage) -> SqlError {
    SqlError::new(
        SqlState::DATATYPE_MISMATCH,
        format!("the {} function returned one value where a row was expected", language.label()),
    )
    .with_hint("Return the row's column names with their values, or a list of the values in order.")
}

/// What a function that returns `record` gave: its own names, and types that fit its values.
pub(crate) fn record_of(data: Data, language: ScriptLanguage) -> SqlResult<Value> {
    let (names, items): (Vec<String>, Vec<Data>) = match data {
        Data::Null | Data::Code(_) => return Ok(Value::Null),
        Data::Map(entries) => entries.into_iter().unzip(),
        Data::List(items) => ((1..=items.len()).map(|at| format!("column{at}")).collect(), items),
        data => (vec!["column1".to_owned()], vec![data]),
    };
    let fields = items.into_iter().map(|item| natural(item, language)).collect::<SqlResult<_>>()?;
    Ok(records::record_value(RECORD_OID, fields, names))
}

/// The rows a function returning `record` gave, in the columns its caller listed.
pub(crate) fn in_listed_columns(elements: Vec<Value>, names: &[String], types: &[SqlType]) -> SqlResult<Vec<Value>> {
    let typed = |value: Value, sql_type: SqlType| match value {
        Value::Text(text) => parse_input(&text, sql_type),
        value => convert(value, sql_type, Conversion::Explicit),
    };
    let in_order = |element: Value| {
        let record = match element {
            Value::Defined(defined) => match *defined {
                DefinedValue::Record(record) => record,
                other => return Ok(Value::Defined(Box::new(other))),
            },
            other => return Ok(other),
        };
        let given = records::field_names(&record);
        if !names.iter().any(|name| given.contains(name)) {
            if record.fields.len() != types.len() {
                return Ok(Value::Defined(Box::new(DefinedValue::Record(record))));
            }
            let fields = record.fields.into_iter().zip(types).map(|(field, sql_type)| typed(field, *sql_type));
            return Ok(records::record_value(RECORD_OID, fields.collect::<SqlResult<_>>()?, names.to_vec()));
        }
        let mut fields: HashMap<String, Value> = given.into_iter().zip(record.fields).collect();
        let ordered = names
            .iter()
            .zip(types)
            .map(|(name, sql_type)| typed(fields.remove(name).unwrap_or(Value::Null), *sql_type))
            .collect::<SqlResult<_>>()?;
        Ok(records::record_value(RECORD_OID, ordered, names.to_vec()))
    };
    elements.into_iter().map(in_order).collect()
}
