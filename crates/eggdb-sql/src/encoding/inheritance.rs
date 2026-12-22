use super::{MAX_COLUMNS, MAX_CONSTRAINTS, NAMESPACE, Reader, put_bytes, put_varint};
use crate::error::SqlResult;
use crate::inheritance::{InheritanceRecord, MAX_PARENTS};

pub(super) const INHERITANCE_SPACE: u8 = 0x29;
const RECORD_VERSION: u8 = 1;
const UNTYPED: u8 = 0;
const OF_TYPE: u8 = 1;

pub(crate) fn inheritance_key(table: &str) -> Vec<u8> {
    let mut key = NAMESPACE.to_vec();
    key.push(INHERITANCE_SPACE);
    key.extend_from_slice(table.as_bytes());
    key
}

pub(crate) fn inheritance_prefix() -> Vec<u8> {
    inheritance_key("")
}

fn put_names(out: &mut Vec<u8>, names: &[String]) {
    put_varint(out, names.len() as u64);
    for name in names {
        put_bytes(out, name.as_bytes());
    }
}

fn names(reader: &mut Reader<'_>, most: usize) -> SqlResult<Vec<String>> {
    let count = reader.count()?;
    if count > most {
        return Err(reader.damaged());
    }
    let mut names = Vec::with_capacity(count);
    for _ in 0..count {
        names.push(reader.text()?);
    }
    Ok(names)
}

pub(crate) fn encode_inheritance(record: &InheritanceRecord) -> Vec<u8> {
    let mut out = vec![RECORD_VERSION];
    put_names(&mut out, &record.parents);
    put_names(&mut out, &record.local_columns);
    put_names(&mut out, &record.local_checks);
    put_names(&mut out, &record.checks_not_inherited);
    match record.of_type {
        None => out.push(UNTYPED),
        Some(oid) => {
            out.push(OF_TYPE);
            put_varint(&mut out, u64::from(oid));
        }
    }
    out
}

pub(crate) fn decode_inheritance(table: &str, bytes: &[u8]) -> SqlResult<InheritanceRecord> {
    let mut reader = Reader::new(bytes, "inheritance");
    if !crate::schemas::is_well_formed(table) {
        return Err(reader.damaged());
    }
    reader.version_up_to(RECORD_VERSION)?;
    let parents = names(&mut reader, MAX_PARENTS)?;
    if parents
        .iter()
        .any(|parent| parent == table || !crate::schemas::is_well_formed(parent))
    {
        return Err(reader.damaged());
    }
    let record = InheritanceRecord {
        parents,
        local_columns: names(&mut reader, MAX_COLUMNS)?,
        local_checks: names(&mut reader, MAX_CONSTRAINTS)?,
        checks_not_inherited: names(&mut reader, MAX_CONSTRAINTS)?,
        of_type: match reader.byte()? {
            UNTYPED => None,
            OF_TYPE => Some(u32::try_from(reader.varint()?).map_err(|_| reader.damaged())?),
            _ => return Err(reader.damaged()),
        },
    };
    reader.finish()?;
    Ok(record)
}
