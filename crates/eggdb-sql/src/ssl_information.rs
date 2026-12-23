//! `sslinfo` (#360): what the session's own TLS connection and its client's certificate are.

use crate::session_activity::{SessionActivity, TlsFacts};
use crate::error::SqlResult;
use crate::types::{Conversion, SqlType, Value, convert};

fn own_session() -> Option<SessionActivity> {
    let pid = crate::pg_catalog::statement_settings().transaction.backend_pid();
    crate::session_activity::sessions().into_iter().find(|session| session.pid == pid)
}

fn own_connection() -> Option<TlsFacts> {
    own_session().and_then(|session| session.tls)
}

fn optional(text: Option<String>) -> Value {
    text.map_or(Value::Null, Value::Text)
}

/// The value of `field` in a name written as `/C=VN/O=Farm/CN=ada`.
pub(crate) fn field_of(name: &str, field: &str) -> Option<String> {
    let known = match field.to_ascii_lowercase().as_str() {
        "commonname" => "CN",
        "countryname" => "C",
        "organizationname" => "O",
        "organizationalunitname" => "OU",
        "localityname" => "L",
        "stateorprovincename" => "ST",
        _ => field,
    }
    .to_owned();
    name.split('/').find_map(|part| {
        let (label, value) = part.split_once('=')?;
        label.eq_ignore_ascii_case(&known).then(|| value.to_owned())
    })
}

pub(crate) fn function(name: &str, values: &[Value]) -> Option<SqlResult<Value>> {
    let named = |of: Option<String>, field: &Value| {
        optional(of.zip(field.to_text()).and_then(|(name, field)| field_of(&name, &field)))
    };
    let connection = || own_connection();
    Some(Ok(match (name, values) {
        ("ssl_is_used", _) => Value::Boolean(connection().is_some()),
        ("ssl_version", _) => optional(connection().map(|tls| tls.version)),
        ("ssl_cipher", _) => optional(connection().map(|tls| tls.cipher)),
        ("ssl_client_cert_present", _) => {
            Value::Boolean(connection().is_some_and(|tls| tls.client_serial.is_some()))
        }
        ("ssl_client_serial", _) => {
            let serial = optional(connection().and_then(|tls| tls.client_serial));
            return Some(convert(serial, SqlType::Numeric(None), Conversion::Explicit));
        }
        ("ssl_client_dn", _) => optional(connection().and_then(|tls| tls.client_subject)),
        ("ssl_issuer_dn", _) => optional(connection().and_then(|tls| tls.client_issuer)),
        ("ssl_client_dn_field", [field]) => named(connection().and_then(|tls| tls.client_subject), field),
        ("ssl_issuer_field", [field]) => named(connection().and_then(|tls| tls.client_issuer), field),
        ("lo_oid", [object]) => object.clone(),
        _ => return None,
    }))
}

pub(crate) fn rows(name: &str) -> Option<SqlResult<Vec<Vec<Value>>>> {
    (name == "ssl_extension_info").then(|| {
        Ok(own_connection()
            .map(|tls| tls.client_extensions)
            .unwrap_or_default()
            .into_iter()
            .map(|extension| {
                vec![
                    Value::Text(extension.name),
                    Value::Text(extension.value),
                    Value::Boolean(extension.critical),
                ]
            })
            .collect())
    })
}

#[cfg(test)]
mod tests {
    use super::field_of;

    #[test]
    fn a_field_of_a_name_is_found_by_its_short_and_its_long_name() {
        let name = "/C=VN/O=Farm/CN=ada";
        assert_eq!(field_of(name, "CN").as_deref(), Some("ada"));
        assert_eq!(field_of(name, "organizationName").as_deref(), Some("Farm"));
        assert_eq!(field_of(name, "OU"), None);
    }
}
