//! `sys.symmetric_keys`, `sys.asymmetric_keys`, `sys.certificates`, `sys.key_encryptions`,
//! `sys.openkeys` and `sys.crypt_properties`.

use super::{CatalogRow, DATABASE_ID, bit, column, int, text};
use crate::pg_catalog::{CatalogColumn, CatalogSnapshot};
use crate::sqlserver_keys::{KeyKind, KeyObject, Protection, serial_text, shown_name};
use crate::types::{SqlType, Value};

const INT: SqlType = SqlType::Integer;
const SYSNAME: SqlType = SqlType::Varchar(Some(128));
const SHORT_TEXT: SqlType = SqlType::Varchar(Some(60));
const DATETIME: SqlType = SqlType::Timestamp(Some(3));

pub(super) const SYMMETRIC_KEYS: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("principal_id", INT),
    column("symmetric_key_id", INT),
    column("key_length", INT),
    column("key_algorithm", SqlType::Varchar(Some(2))),
    column("algorithm_desc", SHORT_TEXT),
    column("create_date", DATETIME),
    column("modify_date", DATETIME),
    column("key_guid", SqlType::Uuid),
    column("key_thumbprint", SqlType::Bytea),
    column("provider_type", SHORT_TEXT),
];

pub(super) const ASYMMETRIC_KEYS: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("principal_id", INT),
    column("asymmetric_key_id", INT),
    column("pvt_key_encryption_type", SqlType::Varchar(Some(2))),
    column("pvt_key_encryption_type_desc", SHORT_TEXT),
    column("thumbprint", SqlType::Bytea),
    column("algorithm", SqlType::Varchar(Some(2))),
    column("algorithm_desc", SHORT_TEXT),
    column("key_length", INT),
    column("public_key", SqlType::Bytea),
];

pub(super) const CERTIFICATES: &[CatalogColumn] = &[
    column("name", SYSNAME),
    column("certificate_id", INT),
    column("principal_id", INT),
    column("pvt_key_encryption_type", SqlType::Varchar(Some(2))),
    column("pvt_key_encryption_type_desc", SHORT_TEXT),
    column("is_active_for_begin_dialog", SqlType::Boolean),
    column("issuer_name", SqlType::Text),
    column("cert_serial_number", SqlType::Varchar(Some(64))),
    column("subject", SqlType::Text),
    column("expiry_date", DATETIME),
    column("start_date", DATETIME),
    column("thumbprint", SqlType::Bytea),
    column("key_length", INT),
];

pub(super) const KEY_ENCRYPTIONS: &[CatalogColumn] = &[
    column("key_id", INT),
    column("thumbprint", SqlType::Bytea),
    column("crypt_type", SqlType::Varchar(Some(4))),
    column("crypt_type_desc", SHORT_TEXT),
    column("crypt_property", SqlType::Bytea),
];

pub(super) const OPENKEYS: &[CatalogColumn] = &[
    column("database_id", INT),
    column("database_name", SYSNAME),
    column("key_id", INT),
    column("key_name", SYSNAME),
    column("key_guid", SqlType::Uuid),
    column("opened_date", DATETIME),
    column("status", SqlType::SmallInt),
];

pub(super) const CRYPT_PROPERTIES: &[CatalogColumn] = &[
    column("class", SqlType::SmallInt),
    column("class_desc", SHORT_TEXT),
    column("major_id", INT),
    column("object_name", SYSNAME),
    column("thumbprint", SqlType::Bytea),
    column("crypt_type", SqlType::Varchar(Some(4))),
    column("crypt_type_desc", SHORT_TEXT),
    column("crypt_property", SqlType::Bytea),
];

fn principal_id(object: &KeyObject) -> Value {
    if object.owner.is_empty() {
        int(1)
    } else {
        Value::Null
    }
}

/// How a private key is kept, as `pvt_key_encryption_type` and its description say it.
fn private_key_encryption(object: &KeyObject) -> (&'static str, &'static str) {
    match object.protections.first() {
        Some(Protection::MasterKey) => ("MK", "ENCRYPTED_BY_MASTER_KEY"),
        Some(_) => ("PW", "ENCRYPTED_BY_PASSWORD"),
        None => ("NA", "NO_PRIVATE_KEY"),
    }
}

pub(super) fn symmetric_key_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .keys
        .of_kind(KeyKind::SymmetricKey)
        .map(|key| {
            let bits = key
                .algorithm
                .rsplit('_')
                .next()
                .and_then(|bits| bits.parse().ok())
                .unwrap_or(256);
            CatalogRow::new(SYMMETRIC_KEYS)
                .set("name", text(&key.name))
                .set("principal_id", principal_id(key))
                .set("symmetric_key_id", Value::Integer(key.id))
                .set("key_length", int(bits))
                .set(
                    "key_algorithm",
                    text(match bits {
                        128 => "A1",
                        192 => "A2",
                        _ => "A3",
                    }),
                )
                .set("algorithm_desc", text(&key.algorithm))
                .set("create_date", Value::Timestamp(key.created))
                .set("modify_date", Value::Timestamp(key.modified))
                .set("key_guid", Value::Uuid(key.guid))
                .done()
        })
        .collect()
}

pub(super) fn asymmetric_key_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .keys
        .of_kind(KeyKind::AsymmetricKey)
        .map(|key| {
            let (code, words) = private_key_encryption(key);
            CatalogRow::new(ASYMMETRIC_KEYS)
                .set("name", text(&key.name))
                .set("principal_id", principal_id(key))
                .set("asymmetric_key_id", Value::Integer(key.id))
                .set("pvt_key_encryption_type", text(code))
                .set("pvt_key_encryption_type_desc", text(words))
                .set("thumbprint", Value::Bytea(key.mark()))
                .set(
                    "algorithm",
                    text(match key.algorithm.as_str() {
                        "3072" => "3R",
                        "4096" => "4R",
                        _ => "2R",
                    }),
                )
                .set(
                    "algorithm_desc",
                    Value::Text(format!("RSA_{}", key.algorithm)),
                )
                .set("key_length", int(key.algorithm.parse().unwrap_or(2048)))
                .set("public_key", Value::Bytea(key.public.clone()))
                .done()
        })
        .collect()
}

pub(super) fn certificate_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .keys
        .of_kind(KeyKind::Certificate)
        .filter_map(|key| {
            let certificate = key.certificate()?;
            let (code, words) = private_key_encryption(key);
            let time = |seconds: i64| Value::Timestamp(seconds.saturating_mul(1_000_000));
            Some(
                CatalogRow::new(CERTIFICATES)
                    .set("name", text(&key.name))
                    .set("certificate_id", Value::Integer(key.id))
                    .set("principal_id", principal_id(key))
                    .set("pvt_key_encryption_type", text(code))
                    .set("pvt_key_encryption_type_desc", text(words))
                    .set("is_active_for_begin_dialog", bit(true))
                    .set("issuer_name", Value::Text(shown_name(certificate.issuer())))
                    .set("cert_serial_number", Value::Text(serial_text(&certificate)))
                    .set("subject", Value::Text(shown_name(certificate.subject())))
                    .set("expiry_date", time(certificate.not_after_unix_seconds()))
                    .set("start_date", time(certificate.not_before_unix_seconds()))
                    .set("thumbprint", Value::Bytea(key.mark()))
                    .set("key_length", int(key.algorithm.parse().unwrap_or(2048)))
                    .done(),
            )
        })
        .collect()
}

pub(super) fn key_encryption_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    for key in snapshot.keys.of_kind(KeyKind::SymmetricKey) {
        for protection in &key.protections {
            let (code, words, mark, sealed) = match protection {
                Protection::MasterKey => ("ESKM", "ENCRYPTION BY MASTER KEY", None, None),
                Protection::Password(sealed) => {
                    ("ESKP", "ENCRYPTION BY PASSWORD", None, Some(sealed))
                }
                Protection::Key { kind, mark, sealed } => {
                    let (code, words) = match kind {
                        KeyKind::SymmetricKey => ("ESKS", "ENCRYPTION BY SYMMETRIC KEY"),
                        KeyKind::AsymmetricKey => ("EPUA", "ENCRYPTION BY ASYMMETRIC KEY"),
                        KeyKind::Certificate => ("EPUC", "ENCRYPTION BY CERTIFICATE"),
                    };
                    (code, words, Some(mark), Some(sealed))
                }
            };
            let bytes = |found: Option<&Vec<u8>>| {
                found.map_or(Value::Null, |bytes| Value::Bytea(bytes.clone()))
            };
            rows.push(
                CatalogRow::new(KEY_ENCRYPTIONS)
                    .set("key_id", Value::Integer(key.id))
                    .set("thumbprint", bytes(mark))
                    .set("crypt_type", text(code))
                    .set("crypt_type_desc", text(words))
                    .set("crypt_property", bytes(sealed))
                    .done(),
            );
        }
    }
    rows
}

pub(super) fn open_key_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    crate::key_ring::open_keys()
        .iter()
        .map(|key| {
            CatalogRow::new(OPENKEYS)
                .set("database_id", Value::Integer(DATABASE_ID))
                .set("database_name", text(&snapshot.database))
                .set("key_id", Value::Integer(key.id))
                .set("key_name", text(&key.name))
                .set("key_guid", Value::Uuid(key.guid))
                .set("opened_date", Value::Timestamp(key.opened))
                .set("status", Value::SmallInt(1))
                .done()
        })
        .collect()
}

pub(super) fn crypt_property_rows(snapshot: &CatalogSnapshot) -> Vec<Vec<Value>> {
    snapshot
        .keys
        .signatures
        .iter()
        .map(|signature| {
            let (code, words) = match signature.kind {
                KeyKind::AsymmetricKey => ("SPVA", "SIGNATURE BY ASYMMETRIC KEY"),
                _ => ("SPVC", "SIGNATURE BY CERTIFICATE"),
            };
            CatalogRow::new(CRYPT_PROPERTIES)
                .set("class", Value::SmallInt(1))
                .set("class_desc", text("OBJECT_OR_COLUMN"))
                .set(
                    "object_name",
                    text(crate::schemas::base_name(&signature.module)),
                )
                .set("thumbprint", Value::Bytea(signature.mark.clone()))
                .set("crypt_type", text(code))
                .set("crypt_type_desc", text(words))
                .set("crypt_property", Value::Bytea(signature.signature.clone()))
                .done()
        })
        .collect()
}
