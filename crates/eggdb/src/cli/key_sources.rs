//! Where a database key comes from (`--key-source`, D1196): a file, an environment variable, a
//! program's output (an HSM's or any vendor's tool), HashiCorp Vault's key-value store or its
//! Transit engine, AWS KMS, or a PKCS#11 token (an HSM). Every source gives the same 32 bytes `--key-file` gives.

use eggdb_auth::sigv4::{SignedRequest, authorization, format_amz_date};
use eggdb_http::{host_header, parse_http_url, request};
use std::time::Duration;

const KEY_BYTES: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(15);
const MOST_RESPONSE_BYTES: usize = 64 * 1024;
const MOST_OUTPUT_BYTES: usize = 4096;
const VAULT_TOKEN: &str = "VAULT_TOKEN";
const VAULT_NAMESPACE: &str = "VAULT_NAMESPACE";
const KMS_ENDPOINT: &str = "AWS_ENDPOINT_URL_KMS";
const KMS_TARGET: &str = "TrentService.Decrypt";
const KMS_ENCRYPT_TARGET: &str = "TrentService.Encrypt";
const KMS_KEY_ID: &str = "EGGDB_KMS_KEY_ID";
const NEXT_SUFFIX: &str = ".next";
const KMS_CONTENT_TYPE: &str = "application/x-amz-json-1.1";
const AZURE_TOKEN: &str = "AZURE_ACCESS_TOKEN";
const AZURE_IDENTITY_URL: &str = "http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource=https%3A%2F%2Fvault.azure.net";
const AZURE_SECRET_API: &str = "api-version=7.4";
const GOOGLE_TOKEN: &str = "GOOGLE_OAUTH_ACCESS_TOKEN";
const GOOGLE_IDENTITY_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
const KINDS: &str = "file:, env:, command:, vault:, vault-transit:, aws-kms:, azure-keyvault:, gcp-secret:, gcp-kms: or pkcs11:";

/// The key `spec` names: `file:<path>`, `env:<NAME>`, `command:<command line>`,
/// `vault:<URL of a KV secret>#<field>`, `vault-transit:<URL of a decrypt endpoint>@<file
/// holding the ciphertext>` or `aws-kms:<region>@<file holding the base64 ciphertext blob>`.
pub(crate) fn read_key(spec: &str) -> Result<[u8; KEY_BYTES], String> {
    let (kind, rest) = spec
        .split_once(':')
        .ok_or_else(|| format!("--key-source '{spec}' needs a kind: {KINDS}"))?;
    match kind {
        "file" => super::args::read_key_file(std::ffi::OsStr::new(rest)).map(|key| key.0),
        "env" => {
            let text = std::env::var(rest)
                .map_err(|_| format!("--key-source env:{rest}: the variable is not set"))?;
            key_from_text(&text).ok_or_else(|| shape_error(spec))
        }
        "command" => from_command(rest)
            .and_then(|text| key_from_text(&text).ok_or_else(|| shape_error(spec))),
        "vault" => from_vault(rest),
        "vault-transit" => from_vault_transit(rest),
        "aws-kms" => from_kms(rest),
        "azure-keyvault" => from_azure(rest),
        "gcp-secret" => from_google_secret(rest),
        "gcp-kms" => from_google_kms(rest),
        "pkcs11" => from_token(rest),
        _ => Err(format!(
            "--key-source kind '{kind}' is not known: use {KINDS}"
        )),
    }
}

fn shape_error(spec: &str) -> String {
    let kind = spec.split_once(':').map_or(spec, |(kind, _)| kind);
    format!("--key-source {kind}: must give 64 hexadecimal digits or the base64 of 32 bytes")
}

/// 32 bytes from `text`: 64 hexadecimal digits, or the standard base64 of 32 bytes.
pub(crate) fn key_from_text(text: &str) -> Option<[u8; KEY_BYTES]> {
    let text = text.trim();
    let mut key = [0u8; KEY_BYTES];
    if text.len() == 2 * KEY_BYTES && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(text.get(2 * index..2 * index + 2)?, 16).ok()?;
        }
        return Some(key);
    }
    let decoded = eggdb_crypto::base64_decode(text).ok()?;
    if decoded.len() != KEY_BYTES {
        return None;
    }
    key.copy_from_slice(&decoded);
    Some(key)
}

fn from_command(line: &str) -> Result<String, String> {
    let output = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", line])
            .output()
    } else {
        std::process::Command::new("sh").args(["-c", line]).output()
    }
    .map_err(|error| format!("--key-source command: cannot run it: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "--key-source command: it ended with {}",
            output.status
        ));
    }
    if output.stdout.len() > MOST_OUTPUT_BYTES {
        return Err("--key-source command: it printed more than a key".to_owned());
    }
    String::from_utf8(output.stdout)
        .map_err(|_| "--key-source command: it printed no text".to_owned())
}

/// The string value of the first `"name": "..."` member in a JSON text, unescaped; enough for
/// the flat answers Vault and KMS give.
pub(crate) fn json_string(text: &str, name: &str) -> Option<String> {
    let quoted = format!("\"{name}\"");
    let mut from = 0;
    while let Some(found) = text.get(from..)?.find(&quoted) {
        let after = from + found + quoted.len();
        let rest = text.get(after..)?.trim_start();
        if let Some(value) = rest.strip_prefix(':') {
            let value = value.trim_start().strip_prefix('"')?;
            let mut out = String::new();
            let mut characters = value.chars();
            while let Some(character) = characters.next() {
                match character {
                    '"' => return Some(out),
                    '\\' => match characters.next()? {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        '/' => out.push('/'),
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        _ => return None,
                    },
                    character => out.push(character),
                }
            }
            return None;
        }
        from = after;
    }
    None
}

fn protected(target: &eggdb_http::HttpTarget, kind: &str) -> Result<(), String> {
    let host = target.host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    if target.tls || loopback {
        Ok(())
    } else {
        Err(format!(
            "--key-source {kind}: use an https:// URL: over http:// the credentials and the key would cross the network in clear (http:// is allowed only to this machine)"
        ))
    }
}

fn vault_headers() -> Result<Vec<(String, String)>, String> {
    let token = std::env::var(VAULT_TOKEN).map_err(|_| {
        format!("--key-source vault: set {VAULT_TOKEN} to a token that may read the key")
    })?;
    let mut headers = vec![("X-Vault-Token".to_owned(), token)];
    if let Ok(namespace) = std::env::var(VAULT_NAMESPACE) {
        headers.push(("X-Vault-Namespace".to_owned(), namespace));
    }
    Ok(headers)
}

fn from_vault(rest: &str) -> Result<[u8; KEY_BYTES], String> {
    let (url, field) = rest
        .rsplit_once('#')
        .ok_or("--key-source vault: give the secret's URL and its field, as vault:https://vault:8200/v1/secret/data/eggdb#key")?;
    let target = parse_http_url(url).map_err(|error| format!("--key-source vault: {error}"))?;
    protected(&target, "vault")?;
    let response = request(
        &target,
        "GET",
        &target.path,
        &vault_headers()?,
        &[],
        TIMEOUT,
        MOST_RESPONSE_BYTES,
    )
    .map_err(|error| {
        format!(
            "--key-source vault: cannot reach {}: {error}",
            host_header(&target)
        )
    })?;
    if response.status != 200 {
        return Err(format!(
            "--key-source vault: the server answered HTTP {}",
            response.status
        ));
    }
    let text = String::from_utf8_lossy(&response.body);
    let value = json_string(&text, field)
        .ok_or_else(|| format!("--key-source vault: the secret has no text field '{field}'"))?;
    key_from_text(&value).ok_or_else(|| shape_error("vault:"))
}

fn ciphertext_file(path: &str, kind: &str) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .map_err(|error| format!("--key-source {kind}: cannot read {path}: {error}"))
}

fn from_vault_transit(rest: &str) -> Result<[u8; KEY_BYTES], String> {
    let (url, path) = rest.rsplit_once('@').ok_or(
        "--key-source vault-transit: give the decrypt URL and the file holding the ciphertext, as vault-transit:https://vault:8200/v1/transit/decrypt/eggdb@/etc/eggdb/key.wrapped",
    )?;
    let ciphertext = ciphertext_file(path, "vault-transit")?;
    if ciphertext.contains(['"', '\\']) {
        return Err("--key-source vault-transit: the ciphertext file holds quotes".to_owned());
    }
    let body = format!("{{\"ciphertext\":\"{ciphertext}\"}}");
    let text = transit_answer(url, &body)?;
    let plaintext = json_string(&text, "plaintext")
        .ok_or("--key-source vault-transit: the answer has no plaintext")?;
    key_from_text(&plaintext).ok_or_else(|| shape_error("vault-transit:"))
}

fn transit_answer(url: &str, body: &str) -> Result<String, String> {
    let target =
        parse_http_url(url).map_err(|error| format!("--key-source vault-transit: {error}"))?;
    protected(&target, "vault-transit")?;
    let mut headers = vault_headers()?;
    headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    let response = request(
        &target,
        "POST",
        &target.path,
        &headers,
        body.as_bytes(),
        TIMEOUT,
        MOST_RESPONSE_BYTES,
    )
    .map_err(|error| {
        format!(
            "--key-source vault-transit: cannot reach {}: {error}",
            host_header(&target)
        )
    })?;
    if response.status != 200 {
        return Err(format!(
            "--key-source vault-transit: the server answered HTTP {}",
            response.status
        ));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_kms(rest: &str) -> Result<[u8; KEY_BYTES], String> {
    let (region, path) = rest.split_once('@').ok_or(
        "--key-source aws-kms: give the region and the file holding the base64 ciphertext blob, as aws-kms:eu-west-1@/etc/eggdb/key.blob",
    )?;
    if region.is_empty()
        || !region
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(format!("--key-source aws-kms: '{region}' is not a region"));
    }
    let blob = ciphertext_file(path, "aws-kms")?;
    if eggdb_crypto::base64_decode(&blob).is_err() {
        return Err(format!("--key-source aws-kms: {path} does not hold base64"));
    }
    let body = format!("{{\"CiphertextBlob\":\"{blob}\"}}");
    let text = kms_answer(region, KMS_TARGET, &body)?;
    let plaintext = json_string(&text, "Plaintext")
        .ok_or("--key-source aws-kms: the answer has no Plaintext")?;
    key_from_text(&plaintext).ok_or_else(|| shape_error("aws-kms:"))
}

fn kms_answer(region: &str, action: &str, body: &str) -> Result<String, String> {
    let access_key = std::env::var("AWS_ACCESS_KEY_ID").map_err(|_| {
        "--key-source aws-kms: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".to_owned()
    })?;
    let secret = std::env::var("AWS_SECRET_ACCESS_KEY").map_err(|_| {
        "--key-source aws-kms: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY".to_owned()
    })?;
    let url = std::env::var(KMS_ENDPOINT)
        .unwrap_or_else(|_| format!("https://kms.{region}.amazonaws.com/"));
    let target = parse_http_url(&url).map_err(|error| format!("--key-source aws-kms: {error}"))?;
    protected(&target, "aws-kms")?;
    let mut headers = vec![
        ("host".to_owned(), host_header(&target)),
        ("content-type".to_owned(), KMS_CONTENT_TYPE.to_owned()),
        ("x-amz-date".to_owned(), format_amz_date(now())),
        ("x-amz-target".to_owned(), action.to_owned()),
        (
            "x-amz-content-sha256".to_owned(),
            hex(&eggdb_crypto::sha256(body.as_bytes())),
        ),
    ];
    let mut signed_names = vec![
        "host",
        "content-type",
        "x-amz-date",
        "x-amz-target",
        "x-amz-content-sha256",
    ];
    let token = std::env::var("AWS_SESSION_TOKEN").ok();
    if let Some(token) = &token {
        headers.push(("x-amz-security-token".to_owned(), token.clone()));
        signed_names.push("x-amz-security-token");
    }
    let signed = SignedRequest {
        method: "POST",
        path: &target.path,
        query: None,
        headers: &headers,
        body: body.as_bytes(),
    };
    let value = authorization(&signed, &signed_names, &access_key, &secret, region, "kms")
        .map_err(|error| format!("--key-source aws-kms: cannot sign the request: {error}"))?;
    headers.push(("authorization".to_owned(), value));
    let response = request(
        &target,
        "POST",
        &target.path,
        &headers,
        body.as_bytes(),
        TIMEOUT,
        MOST_RESPONSE_BYTES,
    )
    .map_err(|error| {
        format!(
            "--key-source aws-kms: cannot reach {}: {error}",
            host_header(&target)
        )
    })?;
    if response.status != 200 {
        let text = String::from_utf8_lossy(&response.body);
        let kind = json_string(&text, "__type").unwrap_or_default();
        return Err(format!(
            "--key-source aws-kms: KMS answered HTTP {} {kind}",
            response.status
        ));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

fn bearer_token(
    variable: &str,
    identity_url: &str,
    identity_header: (&str, &str),
    kind: &str,
) -> Result<String, String> {
    if let Ok(token) = std::env::var(variable) {
        return Ok(token);
    }
    let target =
        parse_http_url(identity_url).map_err(|error| format!("--key-source {kind}: {error}"))?;
    let path = identity_url
        .find(&target.path)
        .and_then(|at| identity_url.get(at..))
        .unwrap_or(&target.path)
        .to_owned();
    let headers = vec![(identity_header.0.to_owned(), identity_header.1.to_owned())];
    let response = request(&target, "GET", &path, &headers, &[], TIMEOUT, MOST_RESPONSE_BYTES).map_err(|error| {
        format!("--key-source {kind}: set {variable}, or run where the cloud's identity service answers ({error})")
    })?;
    if response.status != 200 {
        return Err(format!(
            "--key-source {kind}: the identity service answered HTTP {}",
            response.status
        ));
    }
    json_string(&String::from_utf8_lossy(&response.body), "access_token")
        .ok_or_else(|| format!("--key-source {kind}: the identity service gave no access_token"))
}

fn bearer_request(
    url: &str,
    method: &str,
    token: &str,
    body: &[u8],
    kind: &str,
) -> Result<String, String> {
    let target = parse_http_url(url).map_err(|error| format!("--key-source {kind}: {error}"))?;
    let path = url
        .find(&target.path)
        .and_then(|at| url.get(at..))
        .unwrap_or(&target.path)
        .to_owned();
    let mut headers = vec![("Authorization".to_owned(), format!("Bearer {token}"))];
    if !body.is_empty() {
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
    let response = request(
        &target,
        method,
        &path,
        &headers,
        body,
        TIMEOUT,
        MOST_RESPONSE_BYTES,
    )
    .map_err(|error| {
        format!(
            "--key-source {kind}: cannot reach {}: {error}",
            host_header(&target)
        )
    })?;
    if response.status != 200 {
        return Err(format!(
            "--key-source {kind}: the server answered HTTP {}",
            response.status
        ));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

fn checked_name(name: &str, kind: &str) -> Result<(), String> {
    match !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'))
    {
        true => Ok(()),
        false => Err(format!(
            "--key-source {kind}: '{name}' is not a resource name"
        )),
    }
}

fn from_azure(rest: &str) -> Result<[u8; KEY_BYTES], String> {
    let (vault, secret) = rest.split_once('/').ok_or(
        "--key-source azure-keyvault: give the vault and the secret, as azure-keyvault:myvault/eggdb-key",
    )?;
    checked_name(vault, "azure-keyvault")?;
    checked_name(secret, "azure-keyvault")?;
    let token = bearer_token(
        AZURE_TOKEN,
        AZURE_IDENTITY_URL,
        ("Metadata", "true"),
        "azure-keyvault",
    )?;
    let url = format!("https://{vault}.vault.azure.net/secrets/{secret}?{AZURE_SECRET_API}");
    let text = bearer_request(&url, "GET", &token, &[], "azure-keyvault")?;
    let value = json_string(&text, "value")
        .ok_or("--key-source azure-keyvault: the secret has no value")?;
    key_from_text(&value).ok_or_else(|| shape_error("azure-keyvault:"))
}

fn google_token() -> Result<String, String> {
    bearer_token(
        GOOGLE_TOKEN,
        GOOGLE_IDENTITY_URL,
        ("Metadata-Flavor", "Google"),
        "gcp",
    )
}

fn from_google_secret(rest: &str) -> Result<[u8; KEY_BYTES], String> {
    checked_name(rest, "gcp-secret")?;
    if !rest.starts_with("projects/") || !rest.contains("/secrets/") {
        return Err("--key-source gcp-secret: give the secret version, as gcp-secret:projects/p/secrets/eggdb-key/versions/latest".to_owned());
    }
    let url = format!("https://secretmanager.googleapis.com/v1/{rest}:access");
    let text = bearer_request(&url, "GET", &google_token()?, &[], "gcp-secret")?;
    let data =
        json_string(&text, "data").ok_or("--key-source gcp-secret: the answer has no payload")?;
    let payload = eggdb_crypto::base64_decode(&data)
        .map_err(|_| "--key-source gcp-secret: the payload is not base64".to_owned())?;
    let payload = String::from_utf8(payload).map_err(|_| shape_error("gcp-secret:"))?;
    key_from_text(&payload).ok_or_else(|| shape_error("gcp-secret:"))
}

fn from_google_kms(rest: &str) -> Result<[u8; KEY_BYTES], String> {
    let (key_name, path) = rest.rsplit_once('@').ok_or(
        "--key-source gcp-kms: give the key and the file holding the base64 ciphertext, as gcp-kms:projects/p/locations/global/keyRings/r/cryptoKeys/k@/etc/eggdb/key.blob",
    )?;
    checked_name(key_name, "gcp-kms")?;
    let ciphertext = ciphertext_file(path, "gcp-kms")?;
    if eggdb_crypto::base64_decode(&ciphertext).is_err() {
        return Err(format!("--key-source gcp-kms: {path} does not hold base64"));
    }
    let url = format!("https://cloudkms.googleapis.com/v1/{key_name}:decrypt");
    let body = format!("{{\"ciphertext\":\"{ciphertext}\"}}");
    let text = bearer_request(&url, "POST", &google_token()?, body.as_bytes(), "gcp-kms")?;
    let plaintext = json_string(&text, "plaintext")
        .ok_or("--key-source gcp-kms: the answer has no plaintext")?;
    key_from_text(&plaintext).ok_or_else(|| shape_error("gcp-kms:"))
}

/// The key file of the database `file` in the directory `directory`.
pub(crate) fn key_file_in(
    directory: &std::path::Path,
    file: &std::path::Path,
) -> std::sync::Arc<dyn eggdb::KeyStore> {
    let mut name = file.file_stem().unwrap_or_default().to_os_string();
    name.push(".key");
    std::sync::Arc::new(eggdb::KeyFile::new(directory.join(name)))
}

/// Where a change of the key that `source` names can be written: the key's own file, or the file of
/// its ciphertext when a key service encrypts it. `None` for a source that EggDB only reads.
pub(crate) fn key_store(source: &str) -> Option<std::sync::Arc<dyn eggdb::KeyStore>> {
    let (kind, rest) = source.split_once(':')?;
    if kind == "file" {
        return Some(std::sync::Arc::new(eggdb::KeyFile::new(rest)));
    }
    let service = match kind {
        "vault-transit" => KeyService::VaultTransit,
        "aws-kms" => KeyService::AwsKms,
        "gcp-kms" => KeyService::GoogleKms,
        _ => return None,
    };
    let (place, file) = match service {
        KeyService::AwsKms => rest.split_once('@')?,
        _ => rest.rsplit_once('@')?,
    };
    Some(std::sync::Arc::new(WrappedKey {
        service,
        place: place.to_owned(),
        file: std::path::PathBuf::from(file),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyService {
    VaultTransit,
    AwsKms,
    GoogleKms,
}

/// A key that a key service encrypts, whose ciphertext is in a file.
#[derive(Debug)]
struct WrappedKey {
    service: KeyService,
    place: String,
    file: std::path::PathBuf,
}

impl WrappedKey {
    fn next(&self) -> std::path::PathBuf {
        let mut path = self.file.clone().into_os_string();
        path.push(NEXT_SUFFIX);
        std::path::PathBuf::from(path)
    }

    fn unwrapped(&self, file: &std::path::Path) -> std::io::Result<Option<[u8; KEY_BYTES]>> {
        if !file.try_exists()? {
            return Ok(None);
        }
        let rest = format!("{}@{}", self.place, file.display());
        match self.service {
            KeyService::VaultTransit => from_vault_transit(&rest),
            KeyService::AwsKms => from_kms(&rest),
            KeyService::GoogleKms => from_google_kms(&rest),
        }
        .map(Some)
        .map_err(std::io::Error::other)
    }

    fn wrapped(&self, key: &[u8; KEY_BYTES]) -> Result<String, String> {
        let plaintext = eggdb_crypto::base64_encode(key);
        let (answer, member) = match self.service {
            KeyService::VaultTransit => {
                let url = encrypt_url(&self.place).ok_or(
                    "--key-source vault-transit: the URL is not one of a decrypt endpoint, so the new key cannot be encrypted",
                )?;
                let body = format!("{{\"plaintext\":\"{plaintext}\"}}");
                (transit_answer(&url, &body)?, "ciphertext")
            }
            KeyService::AwsKms => {
                let id = std::env::var(KMS_KEY_ID).map_err(|_| {
                    format!("--key-source aws-kms: set {KMS_KEY_ID} to the KMS key that encrypts the new key")
                })?;
                if id.contains(['"', '\\']) {
                    return Err(format!("--key-source aws-kms: {KMS_KEY_ID} holds quotes"));
                }
                let body = format!("{{\"KeyId\":\"{id}\",\"Plaintext\":\"{plaintext}\"}}");
                (
                    kms_answer(&self.place, KMS_ENCRYPT_TARGET, &body)?,
                    "CiphertextBlob",
                )
            }
            KeyService::GoogleKms => {
                checked_name(&self.place, "gcp-kms")?;
                let url = format!("https://cloudkms.googleapis.com/v1/{}:encrypt", self.place);
                let body = format!("{{\"plaintext\":\"{plaintext}\"}}");
                (
                    bearer_request(&url, "POST", &google_token()?, body.as_bytes(), "gcp-kms")?,
                    "ciphertext",
                )
            }
        };
        json_string(&answer, member)
            .filter(|ciphertext| !ciphertext.is_empty())
            .ok_or_else(|| format!("--key-source: the key service's answer has no {member}"))
    }
}

/// The Transit engine's encrypt URL beside its decrypt URL.
fn encrypt_url(decrypt: &str) -> Option<String> {
    let (before, name) = decrypt.rsplit_once("/decrypt/")?;
    Some(format!("{before}/encrypt/{name}"))
}

impl eggdb::KeyStore for WrappedKey {
    fn key(&self) -> std::io::Result<Option<[u8; KEY_BYTES]>> {
        self.unwrapped(&self.file)
    }

    fn staged_key(&self) -> std::io::Result<Option<[u8; KEY_BYTES]>> {
        self.unwrapped(&self.next())
    }

    fn stage(&self, key: &[u8; KEY_BYTES]) -> std::io::Result<()> {
        let ciphertext = self.wrapped(key).map_err(std::io::Error::other)?;
        eggdb::write_private_file(&self.next(), &format!("{ciphertext}\n"))
    }

    fn adopt(&self) -> std::io::Result<()> {
        eggdb::replace_file(&self.next(), &self.file)
    }
}

const TOKEN_PIN: &str = "EGGDB_PKCS11_PIN";

fn percent_decoded(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        if first != b'%' {
            bytes.push(first);
            rest = after;
            continue;
        }
        let digits = std::str::from_utf8(after.get(..2)?).ok()?;
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        rest = after.get(2..)?;
    }
    Some(bytes)
}

/// What a PKCS#11 URI (RFC 7512) says after its `pkcs11:`: the key, the module that holds it and
/// the PIN, which comes from `pin-source`, `pin-value` or `EGGDB_PKCS11_PIN`.
fn token_key(uri: &str) -> Result<eggdb_platform::pkcs11::TokenKey, String> {
    let failed = |message: &str| format!("--key-source pkcs11: {message}");
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let mut key = eggdb_platform::pkcs11::TokenKey::default();
    for attribute in path
        .split(';')
        .chain(query.split('&'))
        .filter(|part| !part.is_empty())
    {
        let (name, value) = attribute
            .split_once('=')
            .ok_or_else(|| failed(&format!("'{attribute}' is not name=value")))?;
        let bytes = percent_decoded(value)
            .ok_or_else(|| failed(&format!("the value of {name} has a broken % escape")))?;
        let text = || {
            String::from_utf8(bytes.clone())
                .map_err(|_| failed(&format!("the value of {name} is not UTF-8")))
        };
        match name {
            "token" => key.token_label = Some(text()?),
            "serial" => key.serial = Some(text()?),
            "object" => key.object_label = Some(text()?),
            "id" => key.object_id = Some(bytes),
            "type" if value == "secret-key" => {}
            "type" => return Err(failed("the key must be a secret key (type=secret-key)")),
            "module-path" => key.module = std::path::PathBuf::from(text()?),
            "pin-value" => key.pin = Some(bytes),
            "pin-source" => {
                let path = text()?;
                let path = path
                    .strip_prefix("file://")
                    .or(path.strip_prefix("file:"))
                    .unwrap_or(&path);
                let pin = std::fs::read_to_string(path).map_err(|error| {
                    failed(&format!("cannot read the PIN from {path}: {error}"))
                })?;
                key.pin = Some(pin.trim_end_matches(['\r', '\n']).as_bytes().to_vec());
            }
            "x-eggdb-context" => key.context = bytes,
            _ => return Err(failed(&format!("the attribute '{name}' is not known"))),
        }
    }
    if key.module.as_os_str().is_empty() {
        return Err(failed(
            "name the vendor's module, as pkcs11:token=prod;object=eggdb?module-path=/usr/lib/softhsm/libsofthsm2.so&pin-source=file:/etc/eggdb/pin",
        ));
    }
    if key.object_label.is_none() && key.object_id.is_none() {
        return Err(failed("name the key with object= or id="));
    }
    if key.pin.is_none() {
        key.pin = std::env::var(TOKEN_PIN).ok().map(String::into_bytes);
    }
    Ok(key)
}

fn from_token(uri: &str) -> Result<[u8; KEY_BYTES], String> {
    token_key(uri)?
        .derive()
        .map_err(|error| format!("--key-source pkcs11: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_that_a_key_service_encrypts_can_take_a_new_key() {
        assert_eq!(
            encrypt_url("https://vault:8200/v1/transit/decrypt/eggdb").as_deref(),
            Some("https://vault:8200/v1/transit/encrypt/eggdb")
        );
        assert_eq!(encrypt_url("https://vault:8200/v1/secret/data/eggdb"), None);
        for writable in [
            "file:/etc/eggdb/key",
            "vault-transit:https://vault:8200/v1/transit/decrypt/eggdb@/etc/eggdb/key.wrapped",
            "aws-kms:eu-west-1@/etc/eggdb/key.blob",
            "gcp-kms:projects/p/locations/global/keyRings/r/cryptoKeys/k@/etc/eggdb/key.blob",
        ] {
            assert!(key_store(writable).is_some(), "{writable}");
        }
        for only_read in [
            "env:KEY",
            "command:hsm-tool",
            "vault:https://vault:8200/v1/s#key",
            "aws-kms:eu-west-1",
        ] {
            assert!(key_store(only_read).is_none(), "{only_read}");
        }
    }

    #[test]
    fn a_pkcs11_uri_names_the_token_the_key_and_the_module() {
        let key = token_key("token=The%20HSM;object=eggdb;id=%01%ff?module-path=/lib/hsm.so&pin-value=1234&x-eggdb-context=2").unwrap();
        assert_eq!(key.token_label.as_deref(), Some("The HSM"));
        assert_eq!(key.object_label.as_deref(), Some("eggdb"));
        assert_eq!(key.object_id.as_deref(), Some(&[1u8, 0xff][..]));
        assert_eq!(key.module, std::path::PathBuf::from("/lib/hsm.so"));
        assert_eq!(key.pin.as_deref(), Some(&b"1234"[..]));
        assert_eq!(key.context, b"2");
        for (wrong, says) in [
            ("object=eggdb", "module-path"),
            ("token=a?module-path=/lib/hsm.so", "object="),
            ("object=%zz?module-path=/lib/hsm.so", "escape"),
            (
                "object=a;type=private?module-path=/lib/hsm.so",
                "secret key",
            ),
            ("object=a;colour=red?module-path=/lib/hsm.so", "colour"),
        ] {
            let error = token_key(wrong).unwrap_err();
            assert!(error.contains(says), "{wrong}: {error}");
        }
    }

    #[test]
    fn a_key_is_read_from_hex_or_base64_and_nothing_else() {
        let hex_key = "00".repeat(31) + "ff";
        assert_eq!(key_from_text(&hex_key).map(|key| key[31]), Some(0xff));
        let base64_key = eggdb_crypto::base64_encode(&[7u8; 32]);
        assert_eq!(key_from_text(&base64_key), Some([7u8; 32]));
        assert_eq!(key_from_text("abcd"), None);
        assert_eq!(
            key_from_text(&eggdb_crypto::base64_encode(&[1u8; 16])),
            None
        );
    }

    #[test]
    fn json_strings_are_found_by_name_and_unescaped() {
        let answer = r#"{"data": {"data": {"key": "a\/b\"c"}, "metadata": {}}}"#;
        assert_eq!(json_string(answer, "key").as_deref(), Some("a/b\"c"));
        assert_eq!(
            json_string(r#"{"Plaintext":"AAAA","KeyId":"k"}"#, "Plaintext").as_deref(),
            Some("AAAA")
        );
        assert_eq!(json_string(r#"{"other":"x"}"#, "key"), None);
    }

    #[test]
    fn an_environment_variable_and_a_program_give_a_key() {
        assert!(read_key("nowhere:x").is_err());
        assert!(read_key("azure-keyvault:my vault/key").is_err());
        assert!(read_key("gcp-secret:secrets/x").is_err());
        assert!(read_key("env:EGGDB_TEST_KEY_SOURCE_UNSET").is_err());
        if cfg!(unix) {
            let key = read_key(&format!("command:printf {}", "ab".repeat(32))).unwrap();
            assert_eq!(key, [0xab; 32]);
        }
    }

    #[test]
    fn key_services_are_reached_over_https_unless_on_this_machine() {
        for (url, allowed) in [
            ("https://vault.example:8200/v1/secret/data/eggdb", true),
            ("http://vault.example:8200/v1/secret/data/eggdb", false),
            ("http://10.0.0.5:8200/v1/transit/decrypt/eggdb", false),
            ("http://127.0.0.1:8200/v1/secret/data/eggdb", true),
            ("http://localhost:8200/v1/secret/data/eggdb", true),
            ("http://[::1]:8200/v1/secret/data/eggdb", true),
        ] {
            let target = parse_http_url(url).unwrap();
            assert_eq!(protected(&target, "vault").is_ok(), allowed, "{url}");
        }
        assert!(
            from_vault("http://vault.example:8200/v1/secret/data/eggdb#key")
                .unwrap_err()
                .contains("https://")
        );
    }
}
