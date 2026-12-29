//! A RADIUS client for passwords that a RADIUS server checks: Access-Request and its answers (RFC
//! 2865) with a Message-Authenticator (RFC 3579) on both, which a forged answer cannot carry.

use eggdb_crypto::{constant_time_eq, md5_checksum};
use std::fmt;
use std::net::{ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const ACCESS_REQUEST: u8 = 1;
const ACCESS_ACCEPT: u8 = 2;
const ACCESS_REJECT: u8 = 3;
const ACCESS_CHALLENGE: u8 = 11;
const USER_NAME: u8 = 1;
const USER_PASSWORD: u8 = 2;
const SERVICE_TYPE: u8 = 6;
const NAS_IDENTIFIER: u8 = 32;
const MESSAGE_AUTHENTICATOR: u8 = 80;
const AUTHENTICATE_ONLY: u32 = 8;
const HEADER_BYTES: usize = 20;
const LONGEST_PASSWORD: usize = 128;
const LONGEST_PACKET: usize = 4096;
const LONGEST_VALUE: usize = 253;
const HMAC_BLOCK_BYTES: usize = 64;
const DEFAULT_PORT: u16 = 1812;
const WAIT: Duration = Duration::from_secs(3);

/// One RADIUS server and the secret it shares with this one.
#[derive(Clone, PartialEq, Eq)]
pub struct RadiusServer {
    /// `host` or `host:port`; the port is 1812 when left out.
    pub address: String,
    /// The shared secret.
    pub secret: String,
    /// What this server calls itself (`NAS-Identifier`).
    pub identifier: String,
}

impl fmt::Debug for RadiusServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RadiusServer")
            .field("address", &self.address)
            .field("identifier", &self.identifier)
            .finish_non_exhaustive()
    }
}

/// The RADIUS servers of a rule, asked in order until one answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadiusConfig {
    /// The servers.
    pub servers: Vec<RadiusServer>,
}

/// HMAC-MD5 (RFC 2104), which RADIUS uses and nothing else here may.
fn hmac_md5(key: &[u8], message: &[u8]) -> [u8; 16] {
    let mut block = [0u8; HMAC_BLOCK_BYTES];
    if key.len() > HMAC_BLOCK_BYTES {
        block[..16].copy_from_slice(&md5_checksum(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner: Vec<u8> = block
        .iter()
        .map(|byte| byte ^ 0x36)
        .chain(message.iter().copied())
        .collect();
    let outer: Vec<u8> = block
        .iter()
        .map(|byte| byte ^ 0x5C)
        .chain(md5_checksum(&inner))
        .collect();
    md5_checksum(&outer)
}

fn put(packet: &mut Vec<u8>, kind: u8, value: &[u8]) {
    let value = &value[..value.len().min(LONGEST_VALUE)];
    packet.push(kind);
    packet.push(value.len() as u8 + 2);
    packet.extend_from_slice(value);
}

/// The password hidden as RFC 2865 section 5.2 says.
fn hidden_password(password: &[u8], secret: &[u8], authenticator: &[u8; 16]) -> Vec<u8> {
    let length = password.len().max(1).next_multiple_of(16);
    let mut out = password.to_vec();
    out.resize(length, 0);
    let mut before = *authenticator;
    for chunk in out.chunks_mut(16) {
        let mask = md5_checksum(&[secret, &before[..]].concat());
        for (byte, key) in chunk.iter_mut().zip(mask) {
            *byte ^= key;
        }
        before.copy_from_slice(chunk);
    }
    out
}

fn request(
    server: &RadiusServer,
    user: &str,
    password: &str,
    number: u8,
    authenticator: &[u8; 16],
) -> Vec<u8> {
    let secret = server.secret.as_bytes();
    let mut packet = vec![ACCESS_REQUEST, number, 0, 0];
    packet.extend_from_slice(authenticator);
    put(&mut packet, MESSAGE_AUTHENTICATOR, &[0; 16]);
    put(&mut packet, SERVICE_TYPE, &AUTHENTICATE_ONLY.to_be_bytes());
    put(&mut packet, USER_NAME, user.as_bytes());
    put(
        &mut packet,
        USER_PASSWORD,
        &hidden_password(password.as_bytes(), secret, authenticator),
    );
    put(&mut packet, NAS_IDENTIFIER, server.identifier.as_bytes());
    let length = (packet.len() as u16).to_be_bytes();
    packet[2..4].copy_from_slice(&length);
    let proof = hmac_md5(secret, &packet);
    packet[HEADER_BYTES + 2..HEADER_BYTES + 18].copy_from_slice(&proof);
    packet
}

/// Whether the answer `packet` accepts the request with `number` and `authenticator`; `None` for a
/// packet that is no answer to it, or that the server did not make.
fn answer(packet: &[u8], secret: &[u8], number: u8, authenticator: &[u8; 16]) -> Option<bool> {
    let (&[code, id, high, low], _) = packet.split_first_chunk::<4>()?;
    let length = usize::from(u16::from_be_bytes([high, low]));
    if id != number || length < HEADER_BYTES {
        return None;
    }
    let packet = packet.get(..length)?;
    let mut signed = packet.to_vec();
    signed[4..HEADER_BYTES].copy_from_slice(authenticator);
    let made = md5_checksum(&[&signed[..], secret].concat());
    if !constant_time_eq(&made, &packet[4..HEADER_BYTES]) {
        return None;
    }
    let mut at = HEADER_BYTES;
    let mut proven = false;
    while at < length {
        let (kind, size) = (packet[at], usize::from(*packet.get(at + 1)?));
        let value = packet.get(at + 2..at + size).filter(|_| size >= 2)?;
        if kind == MESSAGE_AUTHENTICATOR {
            let given: [u8; 16] = value.try_into().ok()?;
            signed[at + 2..at + 18].fill(0);
            proven = constant_time_eq(&hmac_md5(secret, &signed), &given);
            break;
        }
        at += size;
    }
    match code {
        ACCESS_ACCEPT if proven => Some(true),
        ACCESS_REJECT | ACCESS_CHALLENGE => Some(false),
        _ => None,
    }
}

impl RadiusServer {
    fn ask(&self, user: &str, password: &str) -> Result<bool, String> {
        let address = match self.address.rsplit_once(':') {
            Some((_, port)) if port.parse::<u16>().is_ok() && !self.address.ends_with(']') => {
                self.address.clone()
            }
            _ => format!("{}:{DEFAULT_PORT}", self.address),
        };
        let failed = |error: std::io::Error| {
            format!(
                "the RADIUS server {} cannot be asked: {error}",
                self.address
            )
        };
        let target = address
            .to_socket_addrs()
            .map_err(failed)?
            .next()
            .ok_or_else(|| format!("the RADIUS server {} has no address", self.address))?;
        let local = if target.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(local).map_err(failed)?;
        socket.connect(target).map_err(failed)?;
        let mut random = [0u8; 17];
        eggdb_tls::secure_random::fill(&mut random).map_err(|error| error.to_string())?;
        let number = random[16];
        let mut authenticator = [0u8; 16];
        authenticator.copy_from_slice(&random[..16]);
        socket
            .send(&request(self, user, password, number, &authenticator))
            .map_err(failed)?;
        let give_up = Instant::now() + WAIT;
        let mut packet = vec![0u8; LONGEST_PACKET];
        loop {
            let left = give_up.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "the RADIUS server {} did not answer in time",
                    self.address
                ));
            }
            socket.set_read_timeout(Some(left)).map_err(failed)?;
            match socket.recv(&mut packet) {
                Ok(length) => {
                    if let Some(accepted) = answer(
                        &packet[..length],
                        self.secret.as_bytes(),
                        number,
                        &authenticator,
                    ) {
                        return Ok(accepted);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(failed(error)),
            }
        }
    }
}

impl RadiusConfig {
    /// Whether the first server that answers accepts `password` for `user`.
    ///
    /// # Errors
    /// Why no server could be asked, or that the password is longer than RADIUS carries.
    pub fn authenticate(&self, user: &str, password: &str) -> Result<bool, String> {
        if password.is_empty() || password.len() > LONGEST_PASSWORD {
            return Err(format!(
                "RADIUS takes a password of 1 to {LONGEST_PASSWORD} bytes"
            ));
        }
        let mut problems = Vec::new();
        for server in &self.servers {
            match server.ask(user, password) {
                Ok(accepted) => return Ok(accepted),
                Err(problem) => problems.push(problem),
            }
        }
        Err(problems.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn hmac_md5_matches_rfc_2104() {
        assert_eq!(
            hex(&hmac_md5(&[0x0b; 16], b"Hi There")),
            "9294727a3638bb1c13f48ef8158bfc9d"
        );
        assert_eq!(
            hex(&hmac_md5(b"Jefe", b"what do ya want for nothing?")),
            "750c783e6ab0b503eaa86e310a5db738"
        );
    }

    #[test]
    fn a_password_is_hidden_as_in_rfc_2865_s_example() {
        let authenticator = [
            0x0f, 0x40, 0x3f, 0x94, 0x73, 0x97, 0x80, 0x57, 0xbd, 0x83, 0xd5, 0xcb, 0x98, 0xf4,
            0x22, 0x7a,
        ];
        assert_eq!(
            hex(&hidden_password(
                b"arctangent",
                b"xyzzy5461",
                &authenticator
            )),
            "0dbe708d93d413ce3196e43f782a0aee"
        );
    }

    fn answered(code: u8, secret: &[u8], request: &[u8], signs: bool) -> Vec<u8> {
        let mut packet = vec![code, request[1], 0, 0];
        packet.extend_from_slice(&request[4..20]);
        if signs {
            put(&mut packet, MESSAGE_AUTHENTICATOR, &[0; 16]);
        }
        let length = (packet.len() as u16).to_be_bytes();
        packet[2..4].copy_from_slice(&length);
        if signs {
            let proof = hmac_md5(secret, &packet);
            packet[22..38].copy_from_slice(&proof);
        }
        let made = md5_checksum(&[&packet[..], secret].concat());
        packet[4..20].copy_from_slice(&made);
        packet
    }

    #[test]
    fn only_a_signed_acceptance_of_this_request_counts() {
        let server = RadiusServer {
            address: "127.0.0.1".into(),
            secret: "s3cret".into(),
            identifier: "eggdb".into(),
        };
        let sent = request(&server, "ada", "pw", 7, &[9; 16]);
        let secret = server.secret.as_bytes();
        assert_eq!(
            answer(
                &answered(ACCESS_ACCEPT, secret, &sent, true),
                secret,
                7,
                &[9; 16]
            ),
            Some(true)
        );
        assert_eq!(
            answer(
                &answered(ACCESS_REJECT, secret, &sent, true),
                secret,
                7,
                &[9; 16]
            ),
            Some(false)
        );
        assert_eq!(
            answer(
                &answered(ACCESS_ACCEPT, secret, &sent, false),
                secret,
                7,
                &[9; 16]
            ),
            None
        );
        assert_eq!(
            answer(
                &answered(ACCESS_ACCEPT, b"other", &sent, true),
                secret,
                7,
                &[9; 16]
            ),
            None
        );
        assert_eq!(
            answer(
                &answered(ACCESS_ACCEPT, secret, &sent, true),
                secret,
                8,
                &[9; 16]
            ),
            None
        );
        assert_eq!(
            answer(
                &answered(ACCESS_ACCEPT, secret, &sent, true),
                secret,
                7,
                &[8; 16]
            ),
            None
        );
        let whole = answered(ACCESS_ACCEPT, secret, &sent, true);
        for cut in 0..whole.len() {
            assert_eq!(answer(&whole[..cut], secret, 7, &[9; 16]), None);
        }
    }

    #[test]
    fn a_server_that_answers_is_asked_over_udp() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        let config = RadiusConfig {
            servers: vec![RadiusServer {
                address: listener.local_addr().unwrap().to_string(),
                secret: "s3cret".into(),
                identifier: "eggdb".into(),
            }],
        };
        let serving = std::thread::spawn(move || {
            let mut packet = [0u8; 4096];
            let (length, from) = listener.recv_from(&mut packet).unwrap();
            let reply = answered(ACCESS_ACCEPT, b"s3cret", &packet[..length], true);
            listener.send_to(&reply, from).unwrap();
        });
        assert_eq!(config.authenticate("ada", "pw"), Ok(true));
        serving.join().unwrap();
        assert!(config.authenticate("ada", "").is_err());
    }
}
