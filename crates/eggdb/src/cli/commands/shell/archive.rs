//! `.archive`: files kept in the table `sqlar`, as the `sqlite3` shell and `sqlar` keep them
//! (<https://sqlite.org/sqlar.html>): a row a file, its content compressed in the zlib format
//! when that is shorter.

use super::super::sqlite_tools::{rows_of, sqlite_text};
use eggdb_sql::{Session, SqlResult, Value};
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const TABLE: &str = "CREATE TABLE IF NOT EXISTS sqlar(name TEXT PRIMARY KEY, mode INT, mtime INT, sz INT, data BLOB)";
const DIRECTORY_MODE: i64 = 0o040_000;
const FILE_MODE: i64 = 0o100_000;
const LINK_MODE: i64 = 0o120_000;
const KIND_BITS: i64 = 0o170_000;
const LINK_SIZE: i64 = -1;
const MOST_FILE_BYTES: usize = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArchiveAction {
    Create,
    Extract,
    Insert,
    List,
    Remove,
    Update,
}

/// An `.archive` command as its options say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ArchiveCommand {
    pub(super) action: ArchiveAction,
    pub(super) file: Option<PathBuf>,
    directory: Option<PathBuf>,
    verbose: bool,
    by_pattern: bool,
    dry_run: bool,
    names: Vec<String>,
}

impl ArchiveCommand {
    /// Reads options in `tar`'s way (`cvf file names`) or with dashes (`-c --file=x names`).
    pub(super) fn parse(words: &[String]) -> Result<Self, String> {
        let mut action = None;
        let mut command = Self {
            action: ArchiveAction::List,
            file: None,
            directory: None,
            verbose: false,
            by_pattern: false,
            dry_run: false,
            names: Vec::new(),
        };
        let mut rest = words.iter();
        let mut first = true;
        while let Some(word) = rest.next() {
            let letters: Vec<char> = if let Some(long) = word.strip_prefix("--") {
                let (name, value) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value.to_owned())),
                    None => (long, None),
                };
                let letter = match name {
                    "create" => 'c',
                    "extract" => 'x',
                    "insert" => 'i',
                    "list" => 't',
                    "remove" => 'r',
                    "update" => 'u',
                    "verbose" => 'v',
                    "glob" => 'g',
                    "dryrun" => 'n',
                    "file" => 'f',
                    "directory" => 'C',
                    _ => return Err(format!("unknown option --{name}")),
                };
                if let Some(value) = value {
                    match letter {
                        'f' => command.file = Some(PathBuf::from(value)),
                        'C' => command.directory = Some(PathBuf::from(value)),
                        _ => return Err(format!("--{name} takes no value")),
                    }
                    continue;
                }
                vec![letter]
            } else if let Some(short) = word.strip_prefix('-') {
                short.chars().collect()
            } else if first {
                word.chars().collect()
            } else {
                command.names.push(word.clone());
                continue;
            };
            first = false;
            for letter in letters {
                let chosen = match letter {
                    'c' => Some(ArchiveAction::Create),
                    'x' => Some(ArchiveAction::Extract),
                    'i' => Some(ArchiveAction::Insert),
                    't' => Some(ArchiveAction::List),
                    'r' => Some(ArchiveAction::Remove),
                    'u' => Some(ArchiveAction::Update),
                    _ => None,
                };
                match (letter, chosen) {
                    (_, Some(chosen)) => {
                        if action
                            .replace(chosen)
                            .is_some_and(|before| before != chosen)
                        {
                            return Err("only one of -c -i -r -t -u -x may be given".to_owned());
                        }
                    }
                    ('v', _) => command.verbose = true,
                    ('g', _) => command.by_pattern = true,
                    ('n', _) => command.dry_run = true,
                    ('f' | 'C', _) => {
                        let value = rest
                            .next()
                            .ok_or_else(|| format!("-{letter} needs a value"))?;
                        let path = Some(PathBuf::from(value));
                        if letter == 'f' {
                            command.file = path;
                        } else {
                            command.directory = path;
                        }
                    }
                    _ => return Err(format!("unknown option -{letter}")),
                }
            }
        }
        command.action = action.ok_or("one of -c -i -r -t -u -x says what to do")?;
        Ok(command)
    }

    fn condition(&self) -> String {
        if self.names.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = self
            .names
            .iter()
            .map(|name| {
                let name = name.trim_end_matches('/');
                if self.by_pattern {
                    format!("name GLOB {}", sqlite_text(name))
                } else {
                    format!(
                        "name = {0} OR substr(name, 1, length({0}) + 1) = {0} || '/'",
                        sqlite_text(name)
                    )
                }
            })
            .collect();
        format!(" WHERE {}", parts.join(" OR "))
    }

    fn inside(&self, name: &str) -> PathBuf {
        self.directory
            .as_ref()
            .map_or_else(|| PathBuf::from(name), |directory| directory.join(name))
    }

    /// Runs the command on the archive in `session`'s database, printing with `print`.
    pub(super) fn run(
        &self,
        session: &mut Session<'_>,
        print: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        match self.action {
            ArchiveAction::List => self.list(session, print),
            ArchiveAction::Extract => self.extract(session, print),
            ArchiveAction::Remove => {
                let sql = format!("DELETE FROM sqlar{}", self.condition());
                self.change(session, &[sql], print)
            }
            ArchiveAction::Create | ArchiveAction::Insert | ArchiveAction::Update => {
                let mut statements = vec![TABLE.to_owned()];
                if self.action == ArchiveAction::Create {
                    statements = vec!["DROP TABLE IF EXISTS sqlar".to_owned(), TABLE.to_owned()];
                }
                for name in &self.names {
                    self.store(name, &mut statements, print)?;
                }
                self.change(session, &statements, print)
            }
        }
    }

    fn change(
        &self,
        session: &mut Session<'_>,
        statements: &[String],
        print: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        if self.dry_run {
            for statement in statements {
                print(&format!("{statement};\n"));
            }
            return Ok(());
        }
        let ran = execute(session, "SAVEPOINT archive").and_then(|()| {
            statements
                .iter()
                .try_for_each(|statement| execute(session, statement))
        });
        match ran {
            Ok(()) => {
                execute(session, "RELEASE archive").map_err(|error| error.message().to_owned())
            }
            Err(error) => {
                let _ = execute(session, "ROLLBACK TO archive");
                let _ = execute(session, "RELEASE archive");
                Err(error.message().to_owned())
            }
        }
    }

    fn store(
        &self,
        name: &str,
        statements: &mut Vec<String>,
        print: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        let path = self.inside(name);
        let failed = |error: std::io::Error| format!("cannot read {}: {error}", path.display());
        let metadata = std::fs::symlink_metadata(&path).map_err(failed)?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs());
        let kept_name = name.trim_start_matches("./").trim_end_matches('/');
        if self.verbose {
            print(&format!("{kept_name}\n"));
        }
        let (size, content) = if metadata.is_dir() {
            (0, None)
        } else if metadata.is_symlink() {
            let target = std::fs::read_link(&path).map_err(failed)?;
            (
                LINK_SIZE,
                Some(target.to_string_lossy().into_owned().into_bytes()),
            )
        } else {
            let bytes = std::fs::read(&path).map_err(failed)?;
            let size = bytes.len() as i64;
            let packed = eggdb_content::zlib_deflate(&bytes);
            (
                size,
                Some(if packed.len() < bytes.len() {
                    packed
                } else {
                    bytes
                }),
            )
        };
        let data = content.map_or_else(
            || "NULL".to_owned(),
            |bytes| {
                let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("X'{digits}'")
            },
        );
        let only_newer = if self.action == ArchiveAction::Update {
            format!(
                " WHERE NOT EXISTS (SELECT 1 FROM sqlar WHERE name = {} AND mtime = {modified} AND mode = {})",
                sqlite_text(kept_name),
                mode_of(&metadata)
            )
        } else {
            String::new()
        };
        statements.push(format!(
            "REPLACE INTO sqlar(name, mode, mtime, sz, data) SELECT {}, {}, {modified}, {size}, {data}{only_newer}",
            sqlite_text(kept_name),
            mode_of(&metadata)
        ));
        if metadata.is_dir() {
            let mut below: Vec<String> = std::fs::read_dir(&path)
                .map_err(failed)?
                .map(|entry| {
                    entry
                        .map(|entry| format!("{kept_name}/{}", entry.file_name().to_string_lossy()))
                })
                .collect::<Result<_, _>>()
                .map_err(failed)?;
            below.sort();
            for name in below {
                self.store(&name, statements, print)?;
            }
        }
        Ok(())
    }

    fn list(&self, session: &mut Session<'_>, print: &mut dyn FnMut(&str)) -> Result<(), String> {
        let sql = format!(
            "SELECT name, mode, mtime, sz, datetime(mtime, 'unixepoch') FROM sqlar{} ORDER BY name",
            self.condition()
        );
        for row in rows_of(session, &sql).map_err(|error| error.message().to_owned())? {
            let text = |at: usize| {
                row.get(at)
                    .and_then(|value| eggdb_sql::Dialect::Sqlite.value_text(value))
                    .unwrap_or_default()
            };
            if self.verbose {
                let mode = text(1).parse().unwrap_or(0);
                print(&format!(
                    "{} {:>10} {} {}\n",
                    mode_text(mode),
                    text(3),
                    text(4),
                    text(0)
                ));
            } else {
                print(&format!("{}\n", text(0)));
            }
        }
        Ok(())
    }

    fn extract(
        &self,
        session: &mut Session<'_>,
        print: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        let sql = format!(
            "SELECT name, mode, mtime, sz, data FROM sqlar{} ORDER BY name",
            self.condition()
        );
        let mut directories = Vec::new();
        for row in rows_of(session, &sql).map_err(|error| error.message().to_owned())? {
            let [Value::Text(name), mode, modified, size, data] = row.as_slice() else {
                return Err("a row of sqlar has no name".to_owned());
            };
            if !stays_below(name) {
                return Err(format!("{name} would be written outside the directory"));
            }
            let (mode, modified, size) = (
                whole(mode).unwrap_or(FILE_MODE | 0o644),
                whole(modified).unwrap_or(0),
                whole(size).unwrap_or(0),
            );
            let path = self.inside(name);
            if self.verbose || self.dry_run {
                print(&format!("{name}\n"));
            }
            if self.dry_run {
                continue;
            }
            let failed =
                |error: std::io::Error| format!("cannot write {}: {error}", path.display());
            if passes_a_link(self.directory.as_deref(), name) {
                return Err(format!("{name} would be written through a link"));
            }
            let bytes = match data {
                Value::Bytea(bytes) => bytes.clone(),
                Value::Text(text) => text.clone().into_bytes(),
                _ => Vec::new(),
            };
            if mode & KIND_BITS == DIRECTORY_MODE {
                std::fs::create_dir_all(&path).map_err(failed)?;
                directories.push((path.clone(), mode, modified));
                continue;
            }
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent).map_err(failed)?;
            }
            if size == LINK_SIZE {
                make_link(&String::from_utf8_lossy(&bytes), &path).map_err(failed)?;
                continue;
            }
            let expected = usize::try_from(size).unwrap_or(0);
            let content = if bytes.len() < expected {
                eggdb_content::zlib_inflate(&bytes, expected.min(MOST_FILE_BYTES))
                    .map_err(|_| format!("the content of {name} is damaged"))?
            } else {
                bytes
            };
            std::fs::write(&path, content).map_err(failed)?;
            settle(&path, mode, modified).map_err(failed)?;
        }
        for (path, mode, modified) in directories.iter().rev() {
            settle(path, *mode, *modified)
                .map_err(|error| format!("cannot change {}: {error}", path.display()))?;
        }
        Ok(())
    }
}

fn execute(session: &mut Session<'_>, sql: &str) -> SqlResult<()> {
    session.execute(sql, &mut |_| {})
}

fn whole(value: &Value) -> Option<i64> {
    eggdb_sql::Dialect::Sqlite.value_text(value)?.parse().ok()
}

/// Whether a name of the archive stays below the directory it is written to.
fn stays_below(name: &str) -> bool {
    !name.is_empty()
        && Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

fn passes_a_link(directory: Option<&Path>, name: &str) -> bool {
    let mut path = directory.map(Path::to_path_buf).unwrap_or_default();
    Path::new(name).components().any(|part| {
        path.push(part);
        std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink())
    })
}

#[cfg(unix)]
fn mode_of(metadata: &Metadata) -> i64 {
    use std::os::unix::fs::PermissionsExt;
    i64::from(metadata.permissions().mode())
}

#[cfg(not(unix))]
fn mode_of(metadata: &Metadata) -> i64 {
    if metadata.is_dir() {
        DIRECTORY_MODE | 0o755
    } else if metadata.is_symlink() {
        LINK_MODE | 0o777
    } else if metadata.permissions().readonly() {
        FILE_MODE | 0o444
    } else {
        FILE_MODE | 0o644
    }
}

fn settle(path: &Path, mode: i64, modified: i64) -> std::io::Result<()> {
    if let (Ok(seconds), Ok(file)) = (u64::try_from(modified), std::fs::File::open(path)) {
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds));
    }
    set_mode(path, mode)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: i64) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode((mode & 0o777) as u32))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: i64) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_link(target: &str, path: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(not(unix))]
fn make_link(target: &str, path: &Path) -> std::io::Result<()> {
    std::fs::write(path, target)
}

fn mode_text(mode: i64) -> String {
    let kind = match mode & KIND_BITS {
        DIRECTORY_MODE => 'd',
        LINK_MODE => 'l',
        _ => '-',
    };
    let mut text = String::from(kind);
    for place in (0..9).rev() {
        let letter = ['x', 'w', 'r'][place % 3];
        text.push(if mode >> place & 1 == 1 { letter } else { '-' });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::{ArchiveAction, ArchiveCommand, mode_text, stays_below};
    use std::path::PathBuf;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn options_are_read_as_tar_s_and_with_dashes() {
        let command = ArchiveCommand::parse(&words("cvf a.sqlar one two")).unwrap();
        assert_eq!(command.action, ArchiveAction::Create);
        assert_eq!(command.file, Some(PathBuf::from("a.sqlar")));
        assert_eq!(command.names, ["one", "two"]);
        assert!(command.verbose);
        let same = ArchiveCommand::parse(&words("--create -v --file=a.sqlar one two")).unwrap();
        assert_eq!(command, same);
        assert!(ArchiveCommand::parse(&words("-c -x")).is_err());
        assert!(ArchiveCommand::parse(&words("one")).is_err());
    }

    #[test]
    fn names_that_leave_the_directory_are_refused() {
        assert!(stays_below("a/b"));
        assert!(!stays_below("../a"));
        assert!(!stays_below("/etc/passwd"));
        assert!(!stays_below(""));
    }

    #[test]
    fn a_mode_prints_as_ls_does() {
        assert_eq!(mode_text(0o100_644), "-rw-r--r--");
        assert_eq!(mode_text(0o040_755), "drwxr-xr-x");
    }
}
