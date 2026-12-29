//! PostgreSQL's large objects (#360): byte strings of up to 4 TB kept in 2 KB pages under an
//! OID, with `lo_create`, `lo_creat`, `lo_unlink`, `lo_from_bytea`, `lo_get` and `lo_put`, the
//! descriptor functions `lo_open`, `loread`, `lowrite`, `lo_lseek`, `lo_tell`, `lo_truncate`
//! and `lo_close` (their 64-bit forms too), and the catalogs `pg_largeobject` and
//! `pg_largeobject_metadata`. Pages missing inside an object read as zeros, as PostgreSQL's
//! holes do. Descriptors last until the transaction ends. `lo_import` and `lo_export` would
//! read and write files on the server, which EggDB never does, so they answer `42501`.

use crate::encoding::{NAMESPACE, prefix_end};
use crate::error::{SqlError, SqlResult, SqlState};
use crate::store::{KeyValueRead, KeyValueWrite, ScanDirection};
use crate::types::{SqlType, Value};
use std::cell::{Cell, RefCell};

pub(crate) const LARGE_OBJECT_SPACE: u8 = 0x26;
const METADATA: u8 = 0;
const PAGE: u8 = 1;
const RECORD_VERSION: u8 = 1;
/// The bytes of each page, PostgreSQL's `LOBLKSIZE`.
pub(crate) const PAGE_BYTES: usize = 2048;
const FIRST_OID: u32 = 16_384;
const WRITE_MODE: i64 = 0x0002_0000;
const READ_MODE: i64 = 0x0004_0000;
const LARGEST_OFFSET: i64 = PAGE_BYTES as i64 * i32::MAX as i64;

pub(crate) const FUNCTIONS: [&str; 18] = [
    "lo_create",
    "lo_creat",
    "lo_unlink",
    "lo_open",
    "lo_close",
    "loread",
    "lowrite",
    "lo_lseek",
    "lo_lseek64",
    "lo_tell",
    "lo_tell64",
    "lo_truncate",
    "lo_truncate64",
    "lo_get",
    "lo_put",
    "lo_from_bytea",
    "lo_import",
    "lo_export",
];

#[derive(Debug, Clone, Copy)]
struct Descriptor {
    oid: u32,
    position: i64,
    writable: bool,
}

thread_local! {
    static DESCRIPTORS: RefCell<Vec<Option<Descriptor>>> = const { RefCell::new(Vec::new()) };
    static PAGES_WANTED: Cell<bool> = const { Cell::new(false) };
}

/// A large object as `pg_largeobject_metadata` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredLargeObject {
    pub(crate) oid: u32,
    pub(crate) owner: String,
}

/// A page as `pg_largeobject` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredPage {
    pub(crate) oid: u32,
    pub(crate) page: u32,
    pub(crate) bytes: Vec<u8>,
}

/// The function name a call names, without a `pg_catalog.` qualifier.
pub(crate) fn function_named(name: &str) -> Option<&'static str> {
    let base = name.strip_prefix("pg_catalog.").unwrap_or(name);
    FUNCTIONS.iter().copied().find(|known| *known == base)
}

/// Forgets every open descriptor, as a transaction ends.
pub(crate) fn close_all() {
    DESCRIPTORS.with(|descriptors| descriptors.borrow_mut().clear());
}

/// Notes that the statement about to run reads `pg_largeobject`, so the catalog snapshot
/// loads the pages too.
pub(crate) fn want_pages(wanted: bool) {
    PAGES_WANTED.with(|held| held.set(wanted));
}

pub(crate) fn pages_wanted() -> bool {
    PAGES_WANTED.with(Cell::get)
}

fn prefix(kind: u8) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(LARGE_OBJECT_SPACE);
    key.push(kind);
    key
}

fn metadata_key(oid: u32) -> Vec<u8> {
    let mut key = prefix(METADATA);
    key.extend_from_slice(&oid.to_be_bytes());
    key
}

fn pages_prefix(oid: u32) -> Vec<u8> {
    let mut key = prefix(PAGE);
    key.extend_from_slice(&oid.to_be_bytes());
    key
}

fn page_key(oid: u32, page: u32) -> Vec<u8> {
    let mut key = pages_prefix(oid);
    key.extend_from_slice(&page.to_be_bytes());
    key
}

fn missing(oid: u32) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("large object {oid} does not exist"),
    )
}

fn bad_descriptor(fd: i64) -> SqlError {
    SqlError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("invalid large-object descriptor: {fd}"),
    )
}

fn negative(what: &str) -> SqlError {
    SqlError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("{what} must not be negative"),
    )
}

fn exists(reader: &dyn KeyValueRead, oid: u32) -> SqlResult<bool> {
    Ok(reader.get(&metadata_key(oid))?.is_some())
}

fn decode_number(bytes: &[u8], at: usize) -> u32 {
    bytes
        .get(at..at + 4)
        .and_then(|four| four.try_into().ok())
        .map_or(0, u32::from_be_bytes)
}

fn size(reader: &dyn KeyValueRead, oid: u32) -> SqlResult<i64> {
    let start = pages_prefix(oid);
    let mut found = 0;
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Backward,
        &mut |key, value| {
            let page = decode_number(key, start.len());
            found = i64::from(page) * PAGE_BYTES as i64 + value.len() as i64;
            Ok(false)
        },
    )?;
    Ok(found)
}

fn read(reader: &dyn KeyValueRead, oid: u32, offset: i64, length: i64) -> SqlResult<Vec<u8>> {
    let end = size(reader, oid)?.min(offset.saturating_add(length));
    if offset >= end {
        return Ok(Vec::new());
    }
    let mut out = vec![0u8; (end - offset) as usize];
    let first = (offset / PAGE_BYTES as i64) as u32;
    let last = ((end - 1) / PAGE_BYTES as i64) as u32;
    let start = page_key(oid, first);
    let mut stop = page_key(oid, last);
    stop.push(0);
    reader.scan(&start, &stop, ScanDirection::Forward, &mut |key, value| {
        let page_start = i64::from(decode_number(key, start.len() - 4)) * PAGE_BYTES as i64;
        for (at, byte) in value.iter().enumerate() {
            let position = page_start + at as i64;
            if position >= offset && position < end {
                out[(position - offset) as usize] = *byte;
            }
        }
        Ok(true)
    })?;
    Ok(out)
}

fn write(writer: &mut dyn KeyValueWrite, oid: u32, offset: i64, bytes: &[u8]) -> SqlResult<()> {
    if offset.saturating_add(bytes.len() as i64) > LARGEST_OFFSET {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "large object write request is too large",
        ));
    }
    let mut written = 0;
    while written < bytes.len() {
        let position = offset + written as i64;
        let page = (position / PAGE_BYTES as i64) as u32;
        let within = (position % PAGE_BYTES as i64) as usize;
        let take = (PAGE_BYTES - within).min(bytes.len() - written);
        let key = page_key(oid, page);
        let mut stored = writer.get(&key)?.unwrap_or_default();
        if stored.len() < within + take {
            stored.resize(within + take, 0);
        }
        stored[within..within + take].copy_from_slice(&bytes[written..written + take]);
        writer.put(&key, &stored)?;
        written += take;
    }
    Ok(())
}

fn page_keys_from(reader: &dyn KeyValueRead, oid: u32, first: u32) -> SqlResult<Vec<Vec<u8>>> {
    let start = page_key(oid, first);
    let end = prefix_end(&pages_prefix(oid));
    let mut keys = Vec::new();
    reader.scan(&start, &end, ScanDirection::Forward, &mut |key, _| {
        keys.push(key.to_vec());
        Ok(true)
    })?;
    Ok(keys)
}

fn truncate(writer: &mut dyn KeyValueWrite, oid: u32, length: i64) -> SqlResult<()> {
    if length < 0 {
        return Err(negative("large object length"));
    }
    if length > LARGEST_OFFSET {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "large object truncation request is too large",
        ));
    }
    let current = size(&*writer, oid)?;
    if length >= current {
        if length > current {
            let page = ((length - 1) / PAGE_BYTES as i64) as u32;
            let key = page_key(oid, page);
            let mut stored = writer.get(&key)?.unwrap_or_default();
            stored.resize((length - i64::from(page) * PAGE_BYTES as i64) as usize, 0);
            writer.put(&key, &stored)?;
        }
        return Ok(());
    }
    let kept_pages = length.div_ceil(PAGE_BYTES as i64) as u32;
    for key in page_keys_from(&*writer, oid, kept_pages)? {
        writer.delete(&key)?;
    }
    if length % PAGE_BYTES as i64 != 0 {
        let page = kept_pages - 1;
        let key = page_key(oid, page);
        if let Some(mut stored) = writer.get(&key)? {
            stored.truncate((length - i64::from(page) * PAGE_BYTES as i64) as usize);
            writer.put(&key, &stored)?;
        }
    }
    Ok(())
}

fn next_oid(reader: &dyn KeyValueRead) -> SqlResult<u32> {
    let start = prefix(METADATA);
    let mut last = None;
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Backward,
        &mut |key, _| {
            last = Some(decode_number(key, start.len()));
            Ok(false)
        },
    )?;
    match last {
        Some(oid) if oid >= FIRST_OID => oid.checked_add(1).ok_or_else(|| {
            SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "no large object OIDs are left",
            )
        }),
        _ => Ok(FIRST_OID),
    }
}

fn current_user() -> String {
    crate::pg_catalog::statement_settings().current_user()
}

fn create(writer: &mut dyn KeyValueWrite, wanted: u32) -> SqlResult<u32> {
    let oid = if wanted == 0 {
        next_oid(&*writer)?
    } else {
        wanted
    };
    if exists(&*writer, oid)? {
        return Err(SqlError::new(
            SqlState::DUPLICATE_OBJECT,
            format!("large object {oid} already exists"),
        ));
    }
    let mut record = vec![RECORD_VERSION];
    record.extend_from_slice(current_user().as_bytes());
    writer.put(&metadata_key(oid), &record)?;
    Ok(oid)
}

fn unlink(writer: &mut dyn KeyValueWrite, oid: u32) -> SqlResult<()> {
    if !exists(&*writer, oid)? {
        return Err(missing(oid));
    }
    for key in page_keys_from(&*writer, oid, 0)? {
        writer.delete(&key)?;
    }
    writer.delete(&metadata_key(oid))?;
    DESCRIPTORS.with(|descriptors| {
        for slot in descriptors.borrow_mut().iter_mut() {
            if slot.is_some_and(|descriptor| descriptor.oid == oid) {
                *slot = None;
            }
        }
    });
    Ok(())
}

fn descriptor(fd: i64) -> SqlResult<Descriptor> {
    usize::try_from(fd)
        .ok()
        .and_then(|at| {
            DESCRIPTORS.with(|descriptors| descriptors.borrow().get(at).copied().flatten())
        })
        .ok_or_else(|| bad_descriptor(fd))
}

fn set_position(fd: i64, position: i64) {
    if let Ok(at) = usize::try_from(fd) {
        DESCRIPTORS.with(|descriptors| {
            if let Some(Some(descriptor)) = descriptors.borrow_mut().get_mut(at) {
                descriptor.position = position;
            }
        });
    }
}

fn open(reader: &dyn KeyValueRead, oid: u32, mode: i64) -> SqlResult<i64> {
    if !exists(reader, oid)? {
        return Err(missing(oid));
    }
    if mode & (READ_MODE | WRITE_MODE) == 0 {
        return Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid flags for opening a large object: {mode}"),
        ));
    }
    let opened = Descriptor {
        oid,
        position: 0,
        writable: mode & WRITE_MODE != 0,
    };
    Ok(DESCRIPTORS.with(|descriptors| {
        let mut descriptors = descriptors.borrow_mut();
        match descriptors.iter().position(Option::is_none) {
            Some(free) => {
                descriptors[free] = Some(opened);
                free as i64
            }
            None => {
                descriptors.push(Some(opened));
                descriptors.len() as i64 - 1
            }
        }
    }))
}

fn number_of(value: &Value) -> Option<i64> {
    match value {
        Value::Text(text) => text.trim().parse().ok(),
        other => other.as_integer(),
    }
}

fn oid_of(value: &Value) -> SqlResult<u32> {
    match value {
        Value::Oid(oid) => Ok(*oid),
        other => number_of(other)
            .and_then(|number| {
                u32::try_from(number)
                    .ok()
                    .or_else(|| i32::try_from(number).ok().map(|signed| signed as u32))
            })
            .ok_or_else(|| {
                SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "a large object OID was expected",
                )
            }),
    }
}

fn integer(value: &Value) -> SqlResult<i64> {
    number_of(value).ok_or_else(|| {
        SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "an integer argument was expected",
        )
    })
}

fn bytes(value: &Value) -> SqlResult<Vec<u8>> {
    match value {
        Value::Bytea(bytes) => Ok(bytes.clone()),
        Value::Text(text) => crate::bytea::from_text(text),
        _ => Err(SqlError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "a bytea argument was expected",
        )),
    }
}

fn fits_int(value: i64, what: &str) -> SqlResult<Value> {
    i32::try_from(value).map(Value::Integer).map_err(|_| {
        SqlError::new(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("{what} out of range: {value}"),
        )
    })
}

/// The type each large object function returns.
pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    let oid = SqlType::Catalog(crate::pg_catalog::CatalogType::Oid);
    Some(match function_named(name)? {
        "lo_create" | "lo_creat" | "lo_from_bytea" | "lo_import" => oid,
        "loread" | "lo_get" => SqlType::Bytea,
        "lo_lseek64" | "lo_tell64" => SqlType::BigInt,
        "lo_put" => SqlType::Text,
        _ => SqlType::Integer,
    })
}

/// `lo_oid`, which gives the OID a value of the `lo` extension's type holds.
pub(crate) fn declared_function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    match (name, values) {
        ("lo_oid", [object]) => Some(Ok(object.clone())),
        _ => None,
    }
}

/// Runs a large object function with write access, as a statement is prepared.
pub(crate) fn call(
    writer: &mut dyn KeyValueWrite,
    name: &str,
    values: &[Value],
) -> SqlResult<Value> {
    let name = function_named(name).ok_or_else(|| {
        SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("function {name} does not exist"),
        )
    })?;
    if values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    match (name, values) {
        ("lo_create", [oid]) => create(writer, oid_of(oid)?).map(Value::Oid),
        ("lo_creat", [_]) => create(writer, 0).map(Value::Oid),
        ("lo_from_bytea", [oid, data]) => {
            let oid = create(writer, oid_of(oid)?)?;
            write(writer, oid, 0, &bytes(data)?)?;
            Ok(Value::Oid(oid))
        }
        ("lo_unlink", [oid]) => unlink(writer, oid_of(oid)?).map(|()| Value::Integer(1)),
        ("lo_put", [oid, offset, data]) => {
            let oid = oid_of(oid)?;
            if !exists(&*writer, oid)? {
                return Err(missing(oid));
            }
            let offset = integer(offset)?;
            if offset < 0 {
                return Err(negative("offset"));
            }
            write(writer, oid, offset, &bytes(data)?)?;
            Ok(Value::Text(String::new()))
        }
        ("lowrite", [fd, data]) => {
            let fd = integer(fd)?;
            let opened = descriptor(fd)?;
            if !opened.writable {
                return Err(SqlError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("large object descriptor {fd} was not opened for writing"),
                ));
            }
            let data = bytes(data)?;
            write(writer, opened.oid, opened.position, &data)?;
            set_position(fd, opened.position + data.len() as i64);
            fits_int(data.len() as i64, "lowrite result")
        }
        ("lo_truncate" | "lo_truncate64", [fd, length]) => {
            let fd = integer(fd)?;
            let opened = descriptor(fd)?;
            if !opened.writable {
                return Err(SqlError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("large object descriptor {fd} was not opened for writing"),
                ));
            }
            truncate(writer, opened.oid, integer(length)?)?;
            Ok(Value::Integer(0))
        }
        ("lo_import" | "lo_export", _) => Err(SqlError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("{name} reads or writes files on the server, which EggDB does not do"),
        )
        .with_hint("Use the client's \\lo_import and \\lo_export, or lo_from_bytea and lo_get.")),
        _ => read_call(&*writer, name, values),
    }
}

/// Runs a large object function that only reads, inside a row.
pub(crate) fn read_call(
    reader: &dyn KeyValueRead,
    name: &str,
    values: &[Value],
) -> SqlResult<Value> {
    let name = function_named(name).unwrap_or(name);
    if values.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    match (name, values) {
        ("lo_open", [oid, mode]) => {
            open(reader, oid_of(oid)?, integer(mode)?).map(|fd| Value::Integer(fd as i32))
        }
        ("lo_close", [fd]) => {
            let fd = integer(fd)?;
            descriptor(fd)?;
            DESCRIPTORS.with(|descriptors| {
                if let Some(slot) = descriptors.borrow_mut().get_mut(fd as usize) {
                    *slot = None;
                }
            });
            Ok(Value::Integer(0))
        }
        ("loread", [fd, length]) => {
            let fd = integer(fd)?;
            let opened = descriptor(fd)?;
            let length = integer(length)?;
            if length < 0 {
                return Err(negative("length"));
            }
            let found = read(reader, opened.oid, opened.position, length)?;
            set_position(fd, opened.position + found.len() as i64);
            Ok(Value::Bytea(found))
        }
        ("lo_lseek" | "lo_lseek64", [fd, offset, whence]) => {
            let fd = integer(fd)?;
            let opened = descriptor(fd)?;
            let base = match integer(whence)? {
                0 => 0,
                1 => opened.position,
                2 => size(reader, opened.oid)?,
                other => {
                    return Err(SqlError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid whence setting: {other}"),
                    ));
                }
            };
            let position = base
                .checked_add(integer(offset)?)
                .filter(|position| (0..=LARGEST_OFFSET).contains(position));
            let Some(position) = position else {
                return Err(SqlError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "invalid seek offset",
                ));
            };
            set_position(fd, position);
            if name == "lo_lseek64" {
                Ok(Value::BigInt(position))
            } else {
                fits_int(position, "lo_lseek result")
            }
        }
        ("lo_tell" | "lo_tell64", [fd]) => {
            let position = descriptor(integer(fd)?)?.position;
            if name == "lo_tell64" {
                Ok(Value::BigInt(position))
            } else {
                fits_int(position, "lo_tell result")
            }
        }
        ("lo_get", [oid, rest @ ..]) if rest.len() != 1 && rest.len() <= 2 => {
            let oid = oid_of(oid)?;
            if !exists(reader, oid)? {
                return Err(missing(oid));
            }
            let (offset, length) = match rest {
                [offset, length] => (integer(offset)?, integer(length)?),
                _ => (0, i64::MAX),
            };
            if offset < 0 || length < 0 {
                return Err(negative("offset and length"));
            }
            read(reader, oid, offset, length).map(Value::Bytea)
        }
        _ => Err(SqlError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!(
                "{name} with these arguments writes to the database, so it takes values that do not depend on the row"
            ),
        )),
    }
}

/// Every large object, for `pg_largeobject_metadata`.
pub(crate) fn every_large_object(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredLargeObject>> {
    let start = prefix(METADATA);
    let mut found = Vec::new();
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            found.push(StoredLargeObject {
                oid: decode_number(key, start.len()),
                owner: String::from_utf8_lossy(value.get(1..).unwrap_or_default()).into_owned(),
            });
            Ok(true)
        },
    )?;
    Ok(found)
}

/// Every page of every large object, for `pg_largeobject`.
pub(crate) fn every_page(reader: &dyn KeyValueRead) -> SqlResult<Vec<StoredPage>> {
    let mut found = Vec::new();
    visit_pages(reader, &mut |oid, page, bytes| {
        found.push(StoredPage {
            oid,
            page,
            bytes: bytes.to_vec(),
        });
        Ok(())
    })?;
    Ok(found)
}

/// Hands every page of every large object to `visit`, one at a time: the object, the page's
/// number and its bytes.
pub(crate) fn visit_pages(
    reader: &dyn KeyValueRead,
    visit: &mut dyn FnMut(u32, u32, &[u8]) -> SqlResult<()>,
) -> SqlResult<()> {
    let start = prefix(PAGE);
    reader.scan(
        &start,
        &prefix_end(&start),
        ScanDirection::Forward,
        &mut |key, value| {
            visit(
                decode_number(key, start.len()),
                decode_number(key, start.len() + 4),
                value,
            )
            .map(|()| true)
        },
    )
}
