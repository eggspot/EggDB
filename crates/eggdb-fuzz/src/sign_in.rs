use crate::mutate::Random;
use crate::targets::guarded;
use eggdb_auth::kerberos::{KerberosConfig, KeytabEntry};
use eggdb_auth::saml::SamlConfig;
use eggdb_auth::scram::{ScramExchange, ScramVerifier};
use eggdb_auth::sigv4::SignedRequest;
use eggdb_auth::{JwtKeys, JwtPolicy, LdapConfig, LdapSearch, LdapSecurity};
use std::io::{Read, Write};
use std::sync::OnceLock;
use std::time::Duration;

const NOW: i64 = 1_800_000_000;
const NOW_TEXT: &str = "20270115080000Z";
const LATER_TEXT: &str = "20270115090000Z";
const AMZ_DATE: &str = "20270115T080000Z";
const SAML_INSTANT: &str = "2027-01-15T08:00:00Z";
const SAML_LATER: &str = "2027-01-15T08:05:00Z";
const ACCESS_KEY: &str = "AKIDEXAMPLE";
const SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
const SCRAM_PASSWORD: &[u8] = b"pencil";
const SCRAM_SERVER_NONCE: &[u8] = b"fixed server nonce bytes";
const ISSUER: &str = "https://login.example";
const AUDIENCE: &str = "eggdb";
const REALM: &str = "EXAMPLE.COM";
const AES256: i32 = 18;
const USAGE_TICKET: u32 = 2;
const USAGE_AUTHENTICATOR: u32 = 11;
const KRB5_OID: [u8; 9] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x02];
const SPNEGO_OID: [u8; 6] = [0x2b, 0x06, 0x01, 0x05, 0x05, 0x02];

/// A parser of something a client, an identity provider or a directory sends while a user signs
/// in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignIn {
    Saml,
    Kerberos,
    Keytab,
    Ldap,
    Jwt,
    Jwks,
    SigV4,
    SigV2,
    Scram,
    OAuthBearer,
    PgLogin,
    MysqlLogin,
    TdsLogin,
    Totp,
}

const ALL: [(SignIn, &str); 14] = [
    (SignIn::Saml, "saml"),
    (SignIn::Kerberos, "kerberos"),
    (SignIn::Keytab, "keytab"),
    (SignIn::Ldap, "ldap"),
    (SignIn::Jwt, "jwt"),
    (SignIn::Jwks, "jwks"),
    (SignIn::SigV4, "sigv4"),
    (SignIn::SigV2, "sigv2"),
    (SignIn::Scram, "scram"),
    (SignIn::OAuthBearer, "oauthbearer"),
    (SignIn::PgLogin, "pg-login"),
    (SignIn::MysqlLogin, "mysql-login"),
    (SignIn::TdsLogin, "tds-login"),
    (SignIn::Totp, "totp"),
];

impl SignIn {
    pub(crate) fn named(name: &str) -> Option<Self> {
        ALL.iter().find(|(_, named)| *named == name).map(|(target, _)| *target)
    }

    pub(crate) fn name(self) -> &'static str {
        ALL.iter().find(|(target, _)| *target == self).map_or("", |(_, name)| name)
    }

    pub(crate) fn names() -> impl Iterator<Item = &'static str> {
        ALL.iter().map(|(_, name)| *name)
    }

    /// Whether the keys, certificates and valid messages this target starts from could be made.
    pub(crate) fn ready(self) -> Result<(), String> {
        let ready = match self {
            Self::Saml => saml_config().is_some(),
            Self::Kerberos => kerberos_fixture().is_some(),
            Self::Jwt => jwt_fixture().is_some(),
            Self::Scram => scram_fixture().is_some(),
            _ => true,
        };
        if ready { Ok(()) } else { Err(format!("the {} target could not make its keys", self.name())) }
    }

    /// Valid inputs to start mutating from, and hostile ones the parser must refuse.
    pub(crate) fn corpus(self, random: &mut Random) -> Vec<Vec<u8>> {
        match self {
            Self::Saml => saml_corpus(random),
            Self::Kerberos => kerberos_fixture().map(|fixture| fixture.tokens.clone()).unwrap_or_default(),
            Self::Keytab => keytab_corpus(random),
            Self::Ldap => ldap_corpus(),
            Self::Jwt => jwt_fixture().map(|fixture| fixture.tokens.iter().map(|token| token.clone().into_bytes()).collect()).unwrap_or_default(),
            Self::Jwks => jwt_fixture().map(|fixture| vec![fixture.jwks.clone().into_bytes()]).unwrap_or_default(),
            Self::SigV4 | Self::SigV2 => signed_request_corpus(random),
            Self::Scram => scram_fixture().map(|fixture| fixture.exchanges.clone()).unwrap_or_default(),
            Self::OAuthBearer => oauthbearer_corpus(),
            Self::PgLogin => pg_login_corpus(),
            Self::MysqlLogin => mysql_login_corpus(),
            Self::TdsLogin => tds_login_corpus(),
            Self::Totp => vec![b"123456".to_vec(), b"000000".to_vec(), b"12345678".to_vec()],
        }
    }

    /// Runs the parser on `input`, which must not panic; where a forged input could sign
    /// someone in, a success it should not have is a finding too.
    pub(crate) fn check(self, input: &[u8]) -> Result<(), String> {
        match self {
            Self::Saml => check_saml(input),
            Self::Kerberos => check_kerberos(input),
            Self::Keytab => {
                guarded(|| eggdb_auth::kerberos::parse_keytab(input))?;
                Ok(())
            }
            Self::Ldap => check_ldap(input),
            Self::Jwt => check_jwt(input),
            Self::Jwks => {
                if let Ok(text) = std::str::from_utf8(input) {
                    guarded(|| JwtKeys::from_jwks(text))?;
                }
                Ok(())
            }
            Self::SigV4 => check_signed_request(input, false),
            Self::SigV2 => check_signed_request(input, true),
            Self::Scram => check_scram(input),
            Self::OAuthBearer => {
                guarded(|| eggdb_auth::oauthbearer::bearer_token(input))?;
                Ok(())
            }
            Self::PgLogin => {
                guarded(|| {
                    let _ = eggdb_pgwire::messages::parse_startup(input);
                    let _ = eggdb_pgwire::messages::parse_sasl_initial_response(input);
                })?;
                Ok(())
            }
            Self::MysqlLogin => {
                guarded(|| eggdb_mysqlwire::packets::parse_handshake_response(input))?;
                Ok(())
            }
            Self::TdsLogin => {
                guarded(|| {
                    let _ = eggdb_tdswire::messages::parse_prelogin(input);
                    let _ = eggdb_tdswire::messages::parse_login7(input);
                })?;
                Ok(())
            }
            Self::Totp => {
                let code = String::from_utf8_lossy(input);
                let found = guarded(|| eggdb_auth::totp::matching_step(b"12345678901234567890", &code, NOW, None))?;
                if found.is_some() && !code.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(format!("the one-time code {code:?} matched though it is not all digits"));
                }
                Ok(())
            }
        }
    }
}

fn counting_random(start: u8) -> impl FnMut(&mut [u8]) -> std::io::Result<()> {
    let mut state = start;
    move |bytes: &mut [u8]| {
        for byte in bytes.iter_mut() {
            state = state.wrapping_mul(31).wrapping_add(17);
            *byte = state;
        }
        Ok(())
    }
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let length = content.len();
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let skip = bytes.iter().take_while(|byte| **byte == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
    out.extend_from_slice(content);
    out
}

fn der_integer(value: u32) -> Vec<u8> {
    let mut content: Vec<u8> = value.to_be_bytes().iter().copied().skip_while(|byte| *byte == 0).collect();
    if content.first().is_none_or(|first| first & 0x80 != 0) {
        content.insert(0, 0);
    }
    der(0x02, &content)
}

fn base64url(bytes: &[u8]) -> String {
    eggdb_crypto::base64_encode(bytes)
        .chars()
        .filter(|character| *character != '=')
        .map(|character| match character {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect()
}

fn saml_config() -> Option<&'static SamlConfig> {
    static CONFIG: OnceLock<Option<SamlConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let request = eggdb_tls::self_signed::SelfSignedCertificateRequest {
                common_name: "idp.example".to_owned(),
                subject_alternative_names: Vec::new(),
                not_before_unix_seconds: 0,
                not_after_unix_seconds: 4_000_000_000,
            };
            let mut random = counting_random(7);
            let (certificate, _) = eggdb_tls::self_signed::generate_self_signed_certificate(&request, &mut random).ok()?;
            Some(SamlConfig::new(
                "https://idp.example".to_owned(),
                "https://idp.example/sso".to_owned(),
                certificate,
                "eggdb".to_owned(),
                "https://db.example/auth/saml/acs".to_owned(),
                None,
            ))
        })
        .as_ref()
}

fn saml_assertion(id: &str, name: &str, signature: &str) -> String {
    format!(
        "<saml:Assertion xmlns:saml=\"urn:oasis:names:tc:SAML:2.0:assertion\" ID=\"{id}\" Version=\"2.0\" IssueInstant=\"{SAML_INSTANT}\"><saml:Issuer>https://idp.example</saml:Issuer>{signature}<saml:Subject><saml:NameID>{name}</saml:NameID><saml:SubjectConfirmation Method=\"urn:oasis:names:tc:SAML:2.0:cm:bearer\"><saml:SubjectConfirmationData NotOnOrAfter=\"{SAML_LATER}\" Recipient=\"https://db.example/auth/saml/acs\"/></saml:SubjectConfirmation></saml:Subject><saml:Conditions NotBefore=\"{SAML_INSTANT}\" NotOnOrAfter=\"{SAML_LATER}\"><saml:AudienceRestriction><saml:Audience>eggdb</saml:Audience></saml:AudienceRestriction></saml:Conditions></saml:Assertion>"
    )
}

fn saml_signature(reference: &str, digest: &str, value: &str) -> String {
    format!(
        "<ds:Signature xmlns:ds=\"http://www.w3.org/2000/09/xmldsig#\"><ds:SignedInfo><ds:CanonicalizationMethod Algorithm=\"http://www.w3.org/2001/10/xml-exc-c14n#\"/><ds:SignatureMethod Algorithm=\"http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha256\"/><ds:Reference URI=\"#{reference}\"><ds:Transforms><ds:Transform Algorithm=\"http://www.w3.org/2000/09/xmldsig#enveloped-signature\"/><ds:Transform Algorithm=\"http://www.w3.org/2001/10/xml-exc-c14n#\"/></ds:Transforms><ds:DigestMethod Algorithm=\"http://www.w3.org/2001/04/xmlenc#sha256\"/><ds:DigestValue>{digest}</ds:DigestValue></ds:Reference></ds:SignedInfo><ds:SignatureValue>{value}</ds:SignatureValue></ds:Signature>"
    )
}

fn saml_response(inside: &str) -> String {
    format!(
        "<samlp:Response xmlns:samlp=\"urn:oasis:names:tc:SAML:2.0:protocol\" ID=\"_r1\" Version=\"2.0\"><samlp:Status><samlp:StatusCode Value=\"urn:oasis:names:tc:SAML:2.0:status:Success\"/></samlp:Status>{inside}</samlp:Response>"
    )
}

fn saml_corpus(random: &mut Random) -> Vec<Vec<u8>> {
    let digest = eggdb_crypto::base64_encode(&random.bytes(32));
    let value = eggdb_crypto::base64_encode(&random.bytes(64));
    let signature = saml_signature("_a1", &digest, &value);
    let signed = saml_assertion("_a1", "erin", &signature);
    let evil = saml_assertion("_evil", "root", "");
    let responses = [
        saml_response(&signed),
        saml_response(&format!("{evil}{signed}")),
        saml_response(&format!("<samlp:Extensions>{signed}</samlp:Extensions>{evil}")),
        saml_response(&saml_assertion("_a1", "root", &saml_signature("_a1", &digest, &value)).replace("<saml:Subject>", &format!("<saml:Advice>{signed}</saml:Advice><saml:Subject>"))),
        saml_response(&saml_assertion("_a1", "erin<!---->.evil", &signature)),
        saml_response(&saml_assertion("_a1", "root", &saml_signature("_other", &digest, &value))),
        format!("<samlp:Response xmlns:samlp=\"urn:oasis:names:tc:SAML:2.0:protocol\" ID=\"_r1\">{}{}</samlp:Response>", saml_signature("_r1", &digest, &value), evil),
        format!("<!DOCTYPE r [<!ENTITY x \"root\">]>{}", saml_response(&saml_assertion("_a1", "&x;", &signature))),
        saml_response(&format!("{}{}", "<a>".repeat(200), "</a>".repeat(200))),
    ];
    responses.into_iter().map(String::into_bytes).collect()
}

fn check_saml(input: &[u8]) -> Result<(), String> {
    let Some(config) = saml_config() else {
        return Ok(());
    };
    let posted = eggdb_crypto::base64_encode(input);
    let accepted = guarded(|| config.accept_response(&posted, NOW + 10))?;
    match accepted {
        Ok(login) => Err(format!("a SAML response with no valid signature signed {login:?} in")),
        Err(_) => Ok(()),
    }
}

struct KerberosFixture {
    keys: Vec<KeytabEntry>,
    tokens: Vec<Vec<u8>>,
}

fn kerberos_sequence(parts: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (number, content) in parts {
        body.extend(der(0xA0 | number, content));
    }
    der(0x30, &body)
}

fn kerberos_name(kind: u32, parts: &[&str]) -> Vec<u8> {
    let mut names = Vec::new();
    for part in parts {
        names.extend(der(0x1b, part.as_bytes()));
    }
    kerberos_sequence(&[(0, der_integer(kind)), (1, der(0x30, &names))])
}

fn kerberos_token(service_key: &[u8], microseconds: u32, spnego: bool) -> Option<Vec<u8>> {
    use eggdb_auth::kerberos::encrypt;
    let session_key = vec![5u8; 32];
    let realm = der(0x1b, REALM.as_bytes());
    let when = der(0x18, NOW_TEXT.as_bytes());
    let ticket_part = der(
        0x63,
        &kerberos_sequence(&[
            (0, der(0x03, &[0, 0, 0, 0, 0])),
            (1, kerberos_sequence(&[(0, der_integer(18)), (1, der(0x04, &session_key))])),
            (2, realm.clone()),
            (3, kerberos_name(1, &["alice"])),
            (4, kerberos_sequence(&[(0, der_integer(0)), (1, der(0x04, b""))])),
            (5, when.clone()),
            (7, der(0x18, LATER_TEXT.as_bytes())),
        ]),
    );
    let ticket = der(
        0x61,
        &kerberos_sequence(&[
            (0, der_integer(5)),
            (1, realm.clone()),
            (2, kerberos_name(2, &["postgres", "db.example.com"])),
            (
                3,
                kerberos_sequence(&[
                    (0, der_integer(18)),
                    (1, der_integer(3)),
                    (2, der(0x04, &encrypt(service_key, USAGE_TICKET, &ticket_part, [1; 16]).ok()?)),
                ]),
            ),
        ]),
    );
    let mut checksum = vec![16, 0, 0, 0];
    checksum.extend_from_slice(&[0; 16]);
    checksum.extend_from_slice(&0x22u32.to_le_bytes());
    let authenticator = der(
        0x62,
        &kerberos_sequence(&[
            (0, der_integer(5)),
            (1, realm),
            (2, kerberos_name(1, &["alice"])),
            (3, kerberos_sequence(&[(0, der_integer(0x8003)), (1, der(0x04, &checksum))])),
            (4, der_integer(microseconds)),
            (5, when),
        ]),
    );
    let request = der(
        0x6E,
        &kerberos_sequence(&[
            (0, der_integer(5)),
            (1, der_integer(14)),
            (2, der(0x03, &[0, 0x20, 0, 0, 0])),
            (3, ticket),
            (
                4,
                kerberos_sequence(&[
                    (0, der_integer(18)),
                    (2, der(0x04, &encrypt(&session_key, USAGE_AUTHENTICATOR, &authenticator, [2; 16]).ok()?)),
                ]),
            ),
        ]),
    );
    let mut body = der(0x06, &KRB5_OID);
    body.extend_from_slice(&[0x01, 0x00]);
    body.extend_from_slice(&request);
    let token = der(0x60, &body);
    if !spnego {
        return Some(token);
    }
    let mechanisms = der(0x30, &der(0x06, &KRB5_OID));
    let init = der(0xa0, &der(0x30, &[der(0xa0, &mechanisms), der(0xa2, &der(0x04, &token))].concat()));
    let mut wrapped = der(0x06, &SPNEGO_OID);
    wrapped.extend(init);
    Some(der(0x60, &wrapped))
}

fn kerberos_fixture() -> Option<&'static KerberosFixture> {
    static FIXTURE: OnceLock<Option<KerberosFixture>> = OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            let service_key = eggdb_auth::kerberos::string_to_key("service secret", "EXAMPLE.COMpostgresdb.example.com", 1, AES256).ok()?;
            let keys = vec![KeytabEntry {
                components: vec!["postgres".to_owned(), "db.example.com".to_owned()],
                realm: REALM.to_owned(),
                kvno: 3,
                enctype: AES256,
                key: service_key.clone(),
            }];
            let mut tokens = Vec::new();
            for microseconds in [7, 999_999] {
                for spnego in [false, true] {
                    tokens.push(kerberos_token(&service_key, microseconds, spnego)?);
                }
            }
            Some(KerberosFixture { keys, tokens })
        })
        .as_ref()
}

fn check_kerberos(input: &[u8]) -> Result<(), String> {
    let Some(fixture) = kerberos_fixture() else {
        return Ok(());
    };
    let config = KerberosConfig::new(fixture.keys.clone(), Some(REALM.to_owned()), false);
    let mut random = |bytes: &mut [u8]| bytes.fill(9);
    let first = guarded(|| config.accept(input, NOW + 10, &mut random))?;
    let Ok(accepted) = first else {
        return Ok(());
    };
    if accepted.principal() != "alice@EXAMPLE.COM" {
        return Err(format!("a Kerberos token signed {} in", accepted.principal()));
    }
    if guarded(|| config.accept(input, NOW + 11, &mut random))?.is_ok() {
        return Err("a Kerberos token was accepted twice".to_owned());
    }
    Ok(())
}

fn keytab_corpus(random: &mut Random) -> Vec<Vec<u8>> {
    let entry = |kvno: u8, key: &[u8]| {
        let mut entry = Vec::new();
        entry.extend_from_slice(&2u16.to_be_bytes());
        entry.extend_from_slice(&11u16.to_be_bytes());
        entry.extend_from_slice(REALM.as_bytes());
        for component in ["postgres", "db.example.com"] {
            entry.extend_from_slice(&(component.len() as u16).to_be_bytes());
            entry.extend_from_slice(component.as_bytes());
        }
        entry.extend_from_slice(&1u32.to_be_bytes());
        entry.extend_from_slice(&0u32.to_be_bytes());
        entry.push(kvno);
        entry.extend_from_slice(&(if key.len() == 16 { 17u16 } else { 18u16 }).to_be_bytes());
        entry.extend_from_slice(&(key.len() as u16).to_be_bytes());
        entry.extend_from_slice(key);
        let mut framed = (entry.len() as i32).to_be_bytes().to_vec();
        framed.extend(entry);
        framed
    };
    let mut one = vec![0x05, 0x02];
    one.extend(entry(3, &random.bytes(32)));
    let mut two = one.clone();
    two.extend(entry(4, &random.bytes(16)));
    two.extend_from_slice(&(-20i32).to_be_bytes());
    two.extend_from_slice(&[0; 20]);
    vec![one, two]
}

struct Directory<'i> {
    answer: &'i [u8],
}

impl Read for Directory<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.answer.read(buffer)
    }
}

impl Write for Directory<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn ldap_message(id: u32, operation: u8, content: &[u8]) -> Vec<u8> {
    let mut message = der_integer(id);
    message.extend(der(operation, content));
    der(0x30, &message)
}

fn ldap_result(code: u8) -> Vec<u8> {
    let mut result = der(0x0a, &[code]);
    result.extend(der(0x04, b""));
    result.extend(der(0x04, b"the directory's diagnostic message"));
    result
}

fn ldap_corpus() -> Vec<Vec<u8>> {
    let mut found = ldap_message(1, 0x61, &ldap_result(0));
    let mut entry = der(0x04, b"uid=ada,ou=people,dc=x");
    entry.extend(der(0x30, &der(0x30, &[der(0x04, b"uid"), der(0x31, &der(0x04, b"ada"))].concat())));
    found.extend(ldap_message(2, 0x64, &entry));
    found.extend(ldap_message(2, 0x73, &der(0x04, b"ldap://other/dc=x")));
    found.extend(ldap_message(2, 0x65, &ldap_result(0)));
    found.extend(ldap_message(3, 0x61, &ldap_result(0)));
    let mut two = ldap_message(1, 0x61, &ldap_result(0));
    two.extend(ldap_message(2, 0x64, &entry));
    two.extend(ldap_message(2, 0x64, &entry));
    two.extend(ldap_message(2, 0x65, &ldap_result(4)));
    vec![
        ldap_message(1, 0x61, &ldap_result(0)),
        ldap_message(1, 0x61, &ldap_result(49)),
        found,
        two,
        ldap_message(1, 0x78, &ldap_result(2)),
    ]
}

fn ldap_configs() -> [LdapConfig; 2] {
    let simple = LdapConfig {
        server: "127.0.0.1:1".to_owned(),
        prefix: "uid=".to_owned(),
        suffix: ",ou=people,dc=x".to_owned(),
        timeout: Duration::from_millis(10),
        security: LdapSecurity::Plain,
        trusted_pem: None,
        search: None,
    };
    let searching = LdapConfig {
        search: Some(LdapSearch {
            base_dn: "dc=x".to_owned(),
            attribute: "uid".to_owned(),
            bind_dn: Some("cn=reader,dc=x".to_owned()),
            bind_password: Some("reader secret".to_owned()),
        }),
        ..simple.clone()
    };
    [simple, searching]
}

fn check_ldap(input: &[u8]) -> Result<(), String> {
    for config in ldap_configs() {
        let mut directory = Directory { answer: input };
        guarded(|| config.authenticate_over(&mut directory, "ada", "the user's password"))?;
    }
    let mut directory = Directory { answer: input };
    guarded(|| eggdb_auth::ldap::simple_bind(&mut directory, "uid=ada,dc=x", "pw"))?;
    Ok(())
}

struct JwtFixture {
    jwks: String,
    keys: JwtKeys,
    tokens: Vec<String>,
}

fn jwt_policy() -> JwtPolicy {
    JwtPolicy {
        issuer: ISSUER.to_owned(),
        audience: AUDIENCE.to_owned(),
        user_claim: "sub".to_owned(),
        leeway_seconds: 60,
    }
}

fn jwt_fixture() -> Option<&'static JwtFixture> {
    static FIXTURE: OnceLock<Option<JwtFixture>> = OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            let key = eggdb_crypto::P256PrivateKey::from_bytes(&[0x2a; 32]).ok()?;
            let point = key.public_key().to_sec1_uncompressed();
            let jwks = format!(
                "{{\"keys\":[{{\"kty\":\"EC\",\"crv\":\"P-256\",\"kid\":\"k1\",\"x\":\"{}\",\"y\":\"{}\"}},{{\"kty\":\"oct\",\"k\":\"c2VjcmV0\"}}]}}",
                base64url(&point[1..33]),
                base64url(&point[33..65])
            );
            let keys = JwtKeys::from_jwks(&jwks).ok()?;
            let claims = [
                format!("{{\"iss\":\"{ISSUER}\",\"aud\":\"{AUDIENCE}\",\"sub\":\"alice\",\"exp\":{},\"nbf\":{}}}", NOW + 3_600, NOW - 60),
                format!("{{\"iss\":\"{ISSUER}\",\"aud\":[\"other\",\"{AUDIENCE}\"],\"sub\":\"bob\",\"exp\":{}}}", NOW + 600),
                format!("{{\"iss\":\"{ISSUER}\",\"aud\":\"{AUDIENCE}\",\"sub\":\"carol\",\"exp\":{},\"extra\":{{\"nested\":[1,2,{{\"deep\":null}}]}}}}", NOW + 60),
            ];
            let tokens = claims
                .iter()
                .map(|claims| {
                    let signed = format!("{}.{}", base64url(b"{\"alg\":\"ES256\",\"kid\":\"k1\",\"typ\":\"JWT\"}"), base64url(claims.as_bytes()));
                    let signature = eggdb_crypto::ecdsa_p256_sign::<eggdb_crypto::Sha256>(&key, &eggdb_crypto::sha256(signed.as_bytes()));
                    let mut raw = signature.r.to_vec();
                    raw.extend_from_slice(&signature.s);
                    format!("{signed}.{}", base64url(&raw))
                })
                .chain([format!("{}.{}.", base64url(b"{\"alg\":\"none\"}"), base64url(b"{\"sub\":\"root\"}"))])
                .chain([format!("{}.{}.{}", base64url(b"{\"alg\":\"HS256\",\"kid\":\"k1\"}"), base64url(b"{\"sub\":\"root\"}"), base64url(&[0; 32]))])
                .collect();
            Some(JwtFixture { jwks, keys, tokens })
        })
        .as_ref()
}

fn check_jwt(input: &[u8]) -> Result<(), String> {
    let (Some(fixture), Ok(token)) = (jwt_fixture(), std::str::from_utf8(input)) else {
        return Ok(());
    };
    let verified = guarded(|| eggdb_auth::jwt::verify(token, &fixture.keys, &jwt_policy(), NOW))?;
    let Ok(user) = verified else {
        return Ok(());
    };
    let signed_part = |token: &str| token.trim().rsplit_once('.').map(|(signed, _)| signed.to_owned());
    let issued = fixture.tokens.iter().any(|issued| signed_part(issued) == signed_part(token));
    if issued {
        Ok(())
    } else {
        Err(format!("a token whose signed part was never signed logged {user} in"))
    }
}

struct ParsedRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn parsed_request(input: &[u8]) -> ParsedRequest {
    let split = input.windows(2).position(|pair| pair == b"\n\n");
    let (head, body) = match split {
        Some(at) => (&input[..at], input[at + 2..].to_vec()),
        None => (input, Vec::new()),
    };
    let head = String::from_utf8_lossy(head);
    let mut lines = head.split('\n');
    let method = lines.next().unwrap_or_default().to_owned();
    let path = lines.next().unwrap_or_default().to_owned();
    let query = lines.next().filter(|query| !query.is_empty()).map(str::to_owned);
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    ParsedRequest { method, path, query, headers, body }
}

fn written_request(method: &str, path: &str, query: &str, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("{method}\n{path}\n{query}\n").into_bytes();
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\n").as_bytes());
    }
    out.push(b'\n');
    out.extend_from_slice(body);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn signed_request_corpus(random: &mut Random) -> Vec<Vec<u8>> {
    let length = random.below(64);
    let body = random.bytes(length);
    let mut headers = vec![
        ("host".to_owned(), "bucket.s3.example".to_owned()),
        ("x-amz-date".to_owned(), AMZ_DATE.to_owned()),
        ("x-amz-content-sha256".to_owned(), hex(&eggdb_crypto::sha256(&body))),
    ];
    let request = SignedRequest {
        method: "PUT",
        path: "/bucket/a%20key",
        query: Some("partNumber=1&uploadId=abc"),
        headers: &headers,
        body: &body,
    };
    let mut corpus = Vec::new();
    if let Ok(authorization) = eggdb_auth::sigv4::authorization(&request, &["host", "x-amz-content-sha256", "x-amz-date"], ACCESS_KEY, SECRET_KEY, "us-east-1", "s3") {
        headers.push(("authorization".to_owned(), authorization));
        corpus.push(written_request("PUT", "/bucket/a%20key", "partNumber=1&uploadId=abc", &headers, &body));
    }
    let presign = eggdb_auth::sigv4::Presign {
        method: "GET",
        path: "/bucket/a%20key",
        host: "bucket.s3.example",
        region: "us-east-1",
        service: "s3",
        amz_date: AMZ_DATE,
        expires_seconds: 600,
    };
    let query = eggdb_auth::sigv4::presigned_query(&presign, ACCESS_KEY, SECRET_KEY);
    corpus.push(written_request("GET", "/bucket/a%20key", &query, &[("host".to_owned(), "bucket.s3.example".to_owned())], b""));
    let v2_query = format!("AWSAccessKeyId={ACCESS_KEY}&Expires={}&Signature=c2lnbmF0dXJlIGJ5dGVz", NOW + 60);
    corpus.push(written_request("GET", "/bucket/a%20key", &v2_query, &[("host".to_owned(), "bucket.s3.example".to_owned())], b""));
    corpus
}

fn check_signed_request(input: &[u8], version_2: bool) -> Result<(), String> {
    let parsed = parsed_request(input);
    let request = SignedRequest {
        method: &parsed.method,
        path: &parsed.path,
        query: parsed.query.as_deref(),
        headers: &parsed.headers,
        body: &parsed.body,
    };
    guarded(|| {
        if version_2 {
            let _ = eggdb_auth::sigv2::is_query_signed(&request);
            let _ = eggdb_auth::sigv2::verify_query(&request, ACCESS_KEY, SECRET_KEY, NOW);
        } else {
            let _ = eggdb_auth::sigv4::verify(&request, ACCESS_KEY, SECRET_KEY, NOW);
            let _ = eggdb_auth::sigv4::verify_stated_payload(&request, ACCESS_KEY, SECRET_KEY, NOW);
        }
    })?;
    Ok(())
}

struct ScramFixture {
    verifier: ScramVerifier,
    exchanges: Vec<Vec<u8>>,
}

fn scram_proof(verifier: &ScramVerifier, client_first: &str, server_first: &str) -> Option<String> {
    let nonce = server_first.strip_prefix("r=")?.split(',').next()?;
    let without_proof = format!("c=biws,r={nonce}");
    let mut salted = [0u8; 32];
    eggdb_crypto::pbkdf2_hmac_sha256(SCRAM_PASSWORD, &verifier_salt(server_first)?, verifier.iterations(), &mut salted);
    let client_key = eggdb_crypto::hmac_sha256(&salted, b"Client Key");
    let stored_key = eggdb_crypto::sha256(&client_key);
    let message = format!("{},{server_first},{without_proof}", client_first.strip_prefix("n,,")?);
    let signature = eggdb_crypto::hmac_sha256(&stored_key, message.as_bytes());
    let proof: Vec<u8> = client_key.iter().zip(signature).map(|(key, mask)| key ^ mask).collect();
    Some(format!("{without_proof},p={}", eggdb_crypto::base64_encode(&proof)))
}

fn verifier_salt(server_first: &str) -> Option<Vec<u8>> {
    let salt = server_first.split(',').find_map(|field| field.strip_prefix("s="))?;
    eggdb_crypto::base64_decode(salt.as_bytes()).ok()
}

fn scram_fixture() -> Option<&'static ScramFixture> {
    static FIXTURE: OnceLock<Option<ScramFixture>> = OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            let verifier = ScramVerifier::derive(SCRAM_PASSWORD, b"salt of the fuzzer", 4096);
            let mut exchanges = Vec::new();
            for client_nonce in ["rOprNGfwEbeRWgbNEkqO", "a,b", "x"] {
                let client_first = format!("n,,n=user,r={client_nonce}");
                let mut exchange = ScramExchange::new(verifier.clone(), SCRAM_SERVER_NONCE);
                let Ok(server_first) = exchange.client_first(client_first.as_bytes()) else {
                    exchanges.push(client_first.into_bytes());
                    continue;
                };
                let final_message = scram_proof(&verifier, &client_first, &server_first)?;
                let mut both = client_first.into_bytes();
                both.push(0);
                both.extend_from_slice(final_message.as_bytes());
                exchanges.push(both);
            }
            exchanges.push(b"p=tls-server-end-point,,n=user,r=abc\0c=cD10bHMtc2VydmVyLWVuZC1wb2ludCws,r=abc,p=AAAA".to_vec());
            Some(ScramFixture { verifier, exchanges })
        })
        .as_ref()
}

fn check_scram(input: &[u8]) -> Result<(), String> {
    let Some(fixture) = scram_fixture() else {
        return Ok(());
    };
    let (first, last) = match input.iter().position(|byte| *byte == 0) {
        Some(at) => (&input[..at], Some(&input[at + 1..])),
        None => (input, None),
    };
    let signed_in = guarded(|| {
        let mut exchange = ScramExchange::new(fixture.verifier.clone(), SCRAM_SERVER_NONCE);
        exchange.client_first(first).is_ok() && last.is_some_and(|last| exchange.client_final(last).is_ok())
    })?;
    if signed_in && !fixture.exchanges.iter().any(|exchange| exchange == input) {
        return Err("a SCRAM exchange with a proof never computed from the password succeeded".to_owned());
    }
    Ok(())
}

fn oauthbearer_corpus() -> Vec<Vec<u8>> {
    vec![
        b"n,,\x01auth=Bearer abc.def.ghi\x01\x01".to_vec(),
        b"n,,\x01auth=\x01\x01".to_vec(),
        b"y,a=ada,\x01host=db\x01port=5432\x01auth=bearer xyz\x01\x01".to_vec(),
        b"p=tls-unique,,\x01auth=Bearer abc\x01\x01".to_vec(),
    ]
}

fn pg_login_corpus() -> Vec<Vec<u8>> {
    let mut startup = 196_608u32.to_be_bytes().to_vec();
    startup.extend_from_slice(b"user\0alice\0database\0db\0application_name\0psql\0options\0-c search_path=x\0\0");
    let mut sasl = b"SCRAM-SHA-256\0".to_vec();
    let client_first = b"n,,n=,r=rOprNGfwEbeRWgbNEkqO";
    sasl.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
    sasl.extend_from_slice(client_first);
    let mut oauth = b"OAUTHBEARER\0".to_vec();
    let bearer = b"n,,\x01auth=Bearer abc\x01\x01";
    oauth.extend_from_slice(&(bearer.len() as i32).to_be_bytes());
    oauth.extend_from_slice(bearer);
    let mut cancel = 80_877_102u32.to_be_bytes().to_vec();
    cancel.extend_from_slice(&42i32.to_be_bytes());
    cancel.extend_from_slice(&[7; 32]);
    vec![startup, sasl, oauth, cancel, 80_877_103u32.to_be_bytes().to_vec()]
}

fn length_encoded(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![bytes.len() as u8];
    out.extend_from_slice(bytes);
    out
}

fn mysql_login_corpus() -> Vec<Vec<u8>> {
    let capabilities: u32 = 0x0000_0200 | 0x0000_8000 | 0x0008_0000 | 0x0000_0008 | 0x0020_0000 | 0x0010_0000;
    let mut response = capabilities.to_le_bytes().to_vec();
    response.extend_from_slice(&(16u32 << 20).to_le_bytes());
    response.push(45);
    response.extend_from_slice(&[0; 23]);
    response.extend_from_slice(b"alice\0");
    response.extend(length_encoded(&[0x11; 32]));
    response.extend_from_slice(b"db\0caching_sha2_password\0");
    let mut attributes = length_encoded(b"_client_name");
    attributes.extend(length_encoded(b"libmysql"));
    response.extend(length_encoded(&attributes));
    let old: u32 = 0x0000_0200 | 0x0000_8000;
    let mut short = old.to_le_bytes().to_vec();
    short.extend_from_slice(&[0, 0, 0, 1, 33]);
    short.extend_from_slice(&[0; 23]);
    short.extend_from_slice(b"bob\0");
    short.extend(length_encoded(&[0x22; 20]));
    vec![response, short]
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn obfuscated(password: &str) -> Vec<u8> {
    utf16(password).into_iter().map(|byte| ((byte << 4) | (byte >> 4)) ^ 0xa5).collect()
}

fn tds_login_corpus() -> Vec<Vec<u8>> {
    const FIXED: usize = 94;
    let fields: [Vec<u8>; 9] = [
        utf16("client-host"),
        utf16("alice"),
        obfuscated("Passw0rd!"),
        utf16("sqlcmd"),
        utf16("db.example"),
        Vec::new(),
        utf16("ODBC"),
        utf16("us_english"),
        utf16("master"),
    ];
    let mut data = Vec::new();
    let mut pointers = Vec::new();
    for field in &fields {
        let offset = FIXED + data.len();
        pointers.extend_from_slice(&(offset as u16).to_le_bytes());
        let characters = if field.is_empty() { 0 } else { field.len() / 2 };
        pointers.extend_from_slice(&(characters as u16).to_le_bytes());
        data.extend_from_slice(field);
    }
    let mut login = Vec::with_capacity(FIXED + data.len());
    login.extend_from_slice(&((FIXED + data.len()) as u32).to_le_bytes());
    login.extend_from_slice(&0x7400_0004u32.to_le_bytes());
    login.extend_from_slice(&4096u32.to_le_bytes());
    login.extend_from_slice(&7u32.to_le_bytes());
    login.extend_from_slice(&1234u32.to_le_bytes());
    login.extend_from_slice(&0u32.to_le_bytes());
    login.extend_from_slice(&[0xe0, 0x03, 0x00, 0x00]);
    login.extend_from_slice(&0i32.to_le_bytes());
    login.extend_from_slice(&0x0409u32.to_le_bytes());
    login.extend_from_slice(&pointers);
    login.extend_from_slice(&[0, 1, 2, 3, 4, 5]);
    login.extend_from_slice(&(FIXED as u16).to_le_bytes());
    login.extend_from_slice(&0u16.to_le_bytes());
    login.extend_from_slice(&(FIXED as u16).to_le_bytes());
    login.extend_from_slice(&0u16.to_le_bytes());
    login.extend_from_slice(&(FIXED as u16).to_le_bytes());
    login.extend_from_slice(&0u16.to_le_bytes());
    login.extend_from_slice(&0u32.to_le_bytes());
    login.extend_from_slice(&data);
    let mut prelogin = vec![0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17, 0x00, 0x01, 0xff];
    prelogin.extend_from_slice(&[16, 0, 0x07, 0xd0, 0, 0]);
    prelogin.push(0x02);
    prelogin.push(0x00);
    vec![login, prelogin]
}
