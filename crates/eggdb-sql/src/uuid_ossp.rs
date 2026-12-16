//! The functions of PostgreSQL's uuid-ossp extension (#360), from RFC 4122:
//! `uuid_generate_v1` and `uuid_generate_v1mc` (time-based, with a random node marked as
//! multicast, since a server process has no network card address to give), `uuid_generate_v3`
//! and `uuid_generate_v5` (name-based, MD5 and SHA-1), and the constants `uuid_nil`, `uuid_ns_dns`, `uuid_ns_url`, `uuid_ns_oid` and `uuid_ns_x500`.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::types::{SqlType, Value};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const FUNCTIONS: [&str; 9] = [
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v3",
    "uuid_generate_v5",
    "uuid_nil",
    "uuid_ns_dns",
    "uuid_ns_url",
    "uuid_ns_oid",
    "uuid_ns_x500",
];

const GREGORIAN_TO_UNIX_100NS: u64 = 0x01B2_1DD2_1381_4000;

pub(crate) fn result_type(name: &str) -> Option<SqlType> {
    FUNCTIONS.contains(&name).then_some(SqlType::Uuid)
}

fn namespace(last_of_first_group: u8) -> [u8; 16] {
    [
        0x6b, 0xa7, 0xb8, last_of_first_group, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
    ]
}

fn versioned(mut bytes: [u8; 16], version: u8) -> Value {
    bytes[6] = (bytes[6] & 0x0F) | (version << 4);
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    Value::Uuid(bytes)
}

fn random_bytes<const N: usize>() -> SqlResult<[u8; N]> {
    let mut bytes = [0u8; N];
    crate::random::fill(&mut bytes)?;
    Ok(bytes)
}

fn time_based() -> SqlResult<Value> {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = eggdb_platform_core::time::SystemTime::now()
        .duration_since(eggdb_platform_core::time::UNIX_EPOCH)
        .map_or(0, |since| (since.as_nanos() / 100) as u64)
        .wrapping_add(GREGORIAN_TO_UNIX_100NS);
    let stamp = LAST
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| Some(now.max(last.wrapping_add(1))))
        .map_or(now, |last| now.max(last.wrapping_add(1)));
    let extra: [u8; 8] = random_bytes()?;
    let mut bytes = [0u8; 16];
    bytes[..4].copy_from_slice(&((stamp & 0xFFFF_FFFF) as u32).to_be_bytes());
    bytes[4..6].copy_from_slice(&(((stamp >> 32) & 0xFFFF) as u16).to_be_bytes());
    bytes[6..8].copy_from_slice(&(((stamp >> 48) & 0x0FFF) as u16).to_be_bytes());
    bytes[8..10].copy_from_slice(&extra[..2]);
    bytes[10..].copy_from_slice(&extra[2..8]);
    bytes[10] |= 0x01;
    Ok(versioned(bytes, 1))
}

fn name_based(values: &[Value], version: u8) -> SqlResult<Value> {
    let (Some(Value::Uuid(space)), Some(name)) = (values.first(), values.get(1).and_then(Value::to_text)) else {
        return Err(SqlError::new(
            SqlState::UNDEFINED_FUNCTION,
            "uuid_generate_v3 and uuid_generate_v5 take a namespace uuid and a name",
        ));
    };
    let mut hashed = [0u8; 16];
    if version == 3 {
        let mut hasher = eggdb_crypto::Md5::new();
        hasher.update(space);
        hasher.update(name.as_bytes());
        hashed.copy_from_slice(&hasher.finish());
    } else {
        let mut hasher = eggdb_crypto::Sha1::new();
        hasher.update(space);
        hasher.update(name.as_bytes());
        hashed.copy_from_slice(&hasher.finish()[..16]);
    }
    Ok(versioned(hashed, version))
}

/// The value of a uuid-ossp function, if `name` is one.
pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    if !FUNCTIONS.contains(&name) {
        return None;
    }
    if values.iter().any(Value::is_null) {
        return Some(Ok(Value::Null));
    }
    Some(match name {
        "uuid_generate_v1" | "uuid_generate_v1mc" => time_based(),
        "uuid_generate_v3" => name_based(values, 3),
        "uuid_generate_v5" => name_based(values, 5),
        "uuid_nil" => Ok(Value::Uuid([0; 16])),
        "uuid_ns_dns" => Ok(Value::Uuid(namespace(0x10))),
        "uuid_ns_url" => Ok(Value::Uuid(namespace(0x11))),
        "uuid_ns_oid" => Ok(Value::Uuid(namespace(0x12))),
        _ => Ok(Value::Uuid(namespace(0x14))),
    })
}

#[cfg(test)]
mod tests {
    use super::{function, namespace};
    use crate::types::Value;

    #[test]
    fn name_based_uuids_match_rfc_4122_examples() {
        let dns = Value::Uuid(namespace(0x10));
        let name = Value::Text("www.example.com".to_owned());
        let Some(Ok(Value::Uuid(v5))) = function("uuid_generate_v5", &[dns.clone(), name.clone()]) else {
            panic!("v5");
        };
        assert_eq!(crate::bytea::format_uuid(&v5), "2ed6657d-e927-568b-95e1-2665a8aea6a2");
        let Some(Ok(Value::Uuid(v3))) = function("uuid_generate_v3", &[dns, name]) else {
            panic!("v3");
        };
        assert_eq!(crate::bytea::format_uuid(&v3), "5df41881-3aed-3515-88a7-2f4a814cf09e");
    }
}
