//! External authentication for EggDB's servers, written from the public specifications:
//! JSON Web Tokens (RFC 7519) signed as JSON Web Signatures (RFC 7515) with keys from a JSON
//! Web Key Set (RFC 7517), as OpenID Connect providers issue them; LDAP simple binds (RFC 4511,
//! with distinguished names escaped as RFC 4514 says); and a rule file that picks the method for
//! each user. SCRAM-SHA-256 (RFC 5802 and RFC 7677) lives here too, so every wire protocol
//! that speaks SASL shares one implementation, and AWS Signature Version 4 lives here for the
//! AWS-compatible endpoints, with S3's Signature Version 2 presigned URLs.

mod ber;
pub mod ident;
mod json;
pub mod jwt;
pub mod kerberos;
pub mod ldap;
pub mod oauthbearer;
pub mod radius;
pub mod rules;
pub mod saml;
/// SCRAM-SHA-256 (RFC 5802, RFC 7677): verifiers, the server's side of the exchange and
/// parsing stored verifiers.
pub mod scram;
pub mod scram_sha1;
pub mod sigv2;
pub mod sigv4;
pub mod totp;

pub use eggdb_tls as tls;
pub use eggdb_tls::SessionInfo as TlsSession;
pub use jwt::{JwtError, JwtKeys, JwtPolicy};
pub use ldap::{LdapConfig, LdapError, LdapSearch, LdapSecurity};
pub use rules::{
    AuthMethod, AuthRules, ChosenRule, ClientCertificate, DescribedRule, RulesError, SignIn,
};
