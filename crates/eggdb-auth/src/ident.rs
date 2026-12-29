//! Who the operating system says a client is: an ident server on the client's machine (RFC 1413),
//! and the maps that give such names the database users they may be.

use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const IDENT_PORT: u16 = 113;
const WAIT: Duration = Duration::from_secs(5);
const LONGEST_ANSWER: usize = 1024;
const LONGEST_NAME: usize = 512;

/// Finds the parts a pattern's groups match in a text: `None` when the pattern does not match, and an
/// error when it is not one. The program that reads the rules gives it, with its own expressions.
pub type PatternMatcher = fn(pattern: &str, text: &str) -> Result<Option<Vec<String>>, String>;

/// Asks the ident server beside the client at `client` whose connection to `server` that is.
///
/// # Errors
/// When it cannot be reached or gives no name.
pub fn ident_user(client: SocketAddr, server: SocketAddr) -> Result<String, String> {
    asked(client, server, SocketAddr::new(client.ip(), IDENT_PORT))
}

fn asked(client: SocketAddr, server: SocketAddr, ident: SocketAddr) -> Result<String, String> {
    let failed = |error: std::io::Error| {
        format!(
            "the ident server at {} cannot be asked: {error}",
            ident.ip()
        )
    };
    let mut stream = TcpStream::connect_timeout(&ident, WAIT).map_err(failed)?;
    stream.set_read_timeout(Some(WAIT)).map_err(failed)?;
    stream.set_write_timeout(Some(WAIT)).map_err(failed)?;
    stream
        .write_all(format!("{} , {}\r\n", client.port(), server.port()).as_bytes())
        .map_err(failed)?;
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while answer.len() < LONGEST_ANSWER && stream.read(&mut byte).map_err(failed)? == 1 {
        if byte[0] == b'\n' {
            break;
        }
        answer.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&answer).into_owned();
    named(&text, client.port(), server.port())
        .ok_or_else(|| format!("the ident server at {} names no user", ident.ip()))
}

/// The user in `answer`, as `port , port : USERID : system : name`.
fn named(answer: &str, client: u16, server: u16) -> Option<String> {
    let mut parts = answer.trim_end_matches('\r').splitn(4, ':');
    let ports = parts.next()?;
    let (first, second) = ports.split_once(',')?;
    let same = first.trim().parse() == Ok(client) && second.trim().parse() == Ok(server);
    if !same || parts.next()?.trim() != "USERID" {
        return None;
    }
    parts.next()?;
    let name = parts.next()?.trim();
    (!name.is_empty() && name.len() <= LONGEST_NAME).then(|| name.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mapping {
    map: String,
    system: String,
    database_user: String,
    line: usize,
}

/// The maps of a `pg_ident.conf`: which database users a name from outside may sign in as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserMaps {
    mappings: Vec<Mapping>,
}

/// One line of a map, as `pg_ident_file_mappings` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedMapping {
    /// The line it was read from, from 1.
    pub line: usize,
    /// The map's name.
    pub map: String,
    /// The name from outside, or a pattern after a slash.
    pub system_user: String,
    /// The database user.
    pub database_user: String,
}

/// A line of the file that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMapError {
    /// The line, from 1.
    pub line: usize,
    /// What is wrong with it.
    pub message: String,
}

impl fmt::Display for UserMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for UserMapError {}

impl UserMaps {
    /// Reads the maps in `text`: `map system-name database-name` on each line.
    ///
    /// # Errors
    /// The first line that is none of that.
    pub fn parse(text: &str) -> Result<Self, UserMapError> {
        let mut mappings = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let words =
                crate::rules::words_of(raw).map_err(|message| UserMapError { line, message })?;
            match words.as_slice() {
                [] => {}
                [map, system, user] => mappings.push(Mapping {
                    map: map.text.clone(),
                    system: system.text.clone(),
                    database_user: user.text.clone(),
                    line,
                }),
                _ => {
                    return Err(UserMapError {
                        line,
                        message: "a line needs a map, a system user and a database user".to_owned(),
                    });
                }
            }
        }
        Ok(Self { mappings })
    }

    /// Every line, in order.
    pub fn described(&self) -> Vec<DescribedMapping> {
        self.mappings
            .iter()
            .map(|mapping| DescribedMapping {
                line: mapping.line,
                map: mapping.map.clone(),
                system_user: mapping.system.clone(),
                database_user: mapping.database_user.clone(),
            })
            .collect()
    }

    /// Whether `system` may sign in as `user`: by a line of the map `map`, or by being the same name
    /// when no map is named. A system name after a slash is a pattern, whose first group stands for
    /// `\1` in the database user; `all` is every database user, and `+role` the members of a role.
    pub fn allows(
        &self,
        map: Option<&str>,
        system: &str,
        user: &str,
        is_member: &dyn Fn(&str) -> bool,
        matcher: Option<PatternMatcher>,
    ) -> bool {
        let Some(map) = map else {
            return system == user;
        };
        self.mappings
            .iter()
            .filter(|mapping| mapping.map == map)
            .any(|mapping| {
                let target = match mapping.system.strip_prefix('/') {
                    Some(pattern) => match matcher.map(|matcher| matcher(pattern, system)) {
                        Some(Ok(Some(groups))) => {
                            let first = groups.first().map(String::as_str).unwrap_or_default();
                            mapping.database_user.replacen("\\1", first, 1)
                        }
                        _ => return false,
                    },
                    None if mapping.system == system => mapping.database_user.clone(),
                    None => return false,
                };
                match target.strip_prefix('+') {
                    Some(role) => is_member(role),
                    None => target == "all" || target == user,
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ident_answer_names_the_user_of_this_connection_only() {
        assert_eq!(
            named("6193, 23 : USERID : UNIX : stjohns\r", 6193, 23).as_deref(),
            Some("stjohns")
        );
        assert_eq!(named("6193, 24 : USERID : UNIX : stjohns", 6193, 23), None);
        assert_eq!(named("6195, 23 : ERROR : NO-USER", 6195, 23), None);
        assert_eq!(named("6193, 23 : USERID : UNIX : ", 6193, 23), None);
        assert_eq!(named("", 1, 2), None);
    }

    #[test]
    fn an_ident_server_is_asked_over_tcp() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ident = listener.local_addr().unwrap();
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut question = [0u8; 64];
            let length = stream.read(&mut question).unwrap();
            assert_eq!(&question[..length], b"40000 , 5432\r\n");
            stream
                .write_all(b"40000 , 5432 : USERID : UNIX : ada\r\n")
                .unwrap();
        });
        let client = "127.0.0.1:40000".parse().unwrap();
        let server = "127.0.0.1:5432".parse().unwrap();
        assert_eq!(asked(client, server, ident).as_deref(), Ok("ada"));
        serving.join().unwrap();
    }

    #[test]
    fn maps_give_outside_names_their_database_users() {
        fn matcher(pattern: &str, text: &str) -> Result<Option<Vec<String>>, String> {
            assert_eq!(pattern, "^(.*)@example\\.com$");
            Ok(text
                .strip_suffix("@example.com")
                .map(|name| vec![name.to_owned()]))
        }
        let maps = UserMaps::parse(
            "# who is who\nstaff ada lovelace\nstaff \"grace hopper\" grace\nstaff root all\nstaff boss +managers\nmail /^(.*)@example\\.com$ \\1\n",
        )
        .unwrap();
        let member = |role: &str| role == "managers";
        let allows = |map: Option<&str>, system: &str, user: &str| {
            maps.allows(map, system, user, &member, Some(matcher))
        };
        assert!(allows(Some("staff"), "ada", "lovelace") && !allows(Some("staff"), "ada", "ada"));
        assert!(
            allows(Some("staff"), "grace hopper", "grace")
                && allows(Some("staff"), "root", "anyone")
        );
        assert!(
            allows(Some("staff"), "boss", "anyone") && !allows(Some("other"), "ada", "lovelace")
        );
        assert!(
            allows(Some("mail"), "ada@example.com", "ada")
                && !allows(Some("mail"), "ada@evil.com", "ada")
        );
        assert!(allows(None, "ada", "ada") && !allows(None, "ada", "grace"));
        assert_eq!(UserMaps::parse("a b\n").unwrap_err().line, 1);
    }
}
