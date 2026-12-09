//! The client's initial response of SASL's `OAUTHBEARER` mechanism (RFC 7628), as PostgreSQL 18's
//! clients send it.

/// The bearer token of an `OAUTHBEARER` client initial response (RFC 7628, section 3.1): the
/// GS2 header, then `\x01`-separated `key=value` pairs ending in `\x01\x01`; `Ok(None)` when the
/// client sent no token and asks where to get one.
pub fn bearer_token(data: &[u8]) -> Result<Option<String>, &'static str> {
    let text = std::str::from_utf8(data).map_err(|_| "the OAUTHBEARER message is not UTF-8")?;
    let (header, rest) = text
        .split_once('\x01')
        .ok_or("the OAUTHBEARER message has no key-value pairs")?;
    if !(header.starts_with("n,") || header.starts_with("y,")) || header.matches(',').count() != 2 {
        return Err("the OAUTHBEARER message has a malformed GS2 header");
    }
    let body = rest
        .strip_suffix("\x01\x01")
        .or_else(|| (rest == "\x01").then_some(""))
        .ok_or("the OAUTHBEARER message does not end with two separators")?;
    let mut token = None;
    for pair in body.split('\x01').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair
            .split_once('=')
            .ok_or("an OAUTHBEARER pair has no value")?;
        if key == "auth" {
            if value.is_empty() {
                return Ok(None);
            }
            let (scheme, credentials) = value
                .split_once(' ')
                .ok_or("the OAUTHBEARER auth value is not a bearer token")?;
            if !scheme.eq_ignore_ascii_case("bearer") || credentials.trim().is_empty() {
                return Err("the OAUTHBEARER auth value is not a bearer token");
            }
            token = Some(credentials.trim().to_owned());
        }
    }
    token.map(Some).ok_or("the OAUTHBEARER message has no auth value")
}

#[cfg(test)]
mod tests {
    use super::bearer_token;

    #[test]
    fn bearer_tokens_and_discovery_requests_are_read_from_the_initial_response() {
        assert_eq!(
            bearer_token(b"n,,\x01auth=Bearer abc.def.ghi\x01\x01"),
            Ok(Some("abc.def.ghi".to_owned()))
        );
        assert_eq!(bearer_token(b"n,,\x01auth=\x01\x01"), Ok(None));
        assert_eq!(
            bearer_token(b"y,a=ada,\x01host=db\x01auth=bearer xyz\x01\x01"),
            Ok(Some("xyz".to_owned()))
        );
        assert!(bearer_token(b"n,,\x01auth=Basic abc\x01\x01").is_err());
        assert!(bearer_token(b"n,,auth=Bearer abc").is_err());
        assert!(bearer_token(b"p=tls-unique,,\x01auth=Bearer abc\x01\x01").is_err());
        assert!(bearer_token(b"n,,\x01host=db\x01\x01").is_err());
    }
}
