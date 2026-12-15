//! `EGGDB.SQL <statements>`: SQL from a RESP connection (#147). Each connection that uses it
//! gets one SQL session of its own, opened by the server's [`SqlSessions`]. While that session
//! holds a transaction block (`EGGDB.SQL "BEGIN"`), the connection's key-value commands run
//! inside the block too, so `SAVEPOINT`, `ROLLBACK TO SAVEPOINT`, `ROLLBACK` and `COMMIT` take
//! the keys written by `SET`, `HSET`, `LPUSH` and the rest with the block's SQL changes.

use crate::commands::Client;
use crate::keyspace::{KeysRead, KeysWrite, Keyspace};
use crate::protocol::Reply;
use std::cell::RefCell;

/// One SQL statement's result, as `EGGDB.SQL` answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlAnswer {
    /// The command tag, such as `INSERT 0 1` or `BEGIN`.
    pub tag: String,
    /// The result's column names; empty for a statement without rows.
    pub columns: Vec<String>,
    /// The rows, each value as text or `None` for NULL.
    pub rows: Vec<Vec<Option<String>>>,
}

/// A connection's SQL session.
pub trait SqlSession {
    /// Runs the statements in `text`, answering each one's result, or the first error.
    fn run(&mut self, text: &str) -> Result<Vec<SqlAnswer>, String>;
    /// Whether a transaction block is open, so key-value commands join it.
    fn in_block(&self) -> bool;
    /// Runs `body` on RESP database `db`'s keys inside the open block, as one statement of it.
    fn in_block_keys(
        &mut self,
        db: u32,
        body: &mut dyn FnMut(&mut dyn KeysWrite) -> Result<(), String>,
    ) -> Result<(), String>;
}

/// What opens a SQL session for a RESP connection, on the database its keys are in.
pub trait SqlSessions: Sync {
    /// A new session for `user`, a stored role the connection logged in as, or for the
    /// server's own user when `None`.
    fn open(&self, user: Option<&str>) -> Result<Box<dyn SqlSession + '_>, String>;
}

/// The keyspace a connection's commands use while its SQL session holds a block.
pub(crate) struct BlockKeyspace<'s, 'a> {
    session: RefCell<&'s mut (dyn SqlSession + 'a)>,
}

impl<'s, 'a> BlockKeyspace<'s, 'a> {
    pub(crate) fn new(session: &'s mut (dyn SqlSession + 'a)) -> Self {
        Self {
            session: RefCell::new(session),
        }
    }
}

const SESSION_BUSY: &str = "ERR the connection's SQL session is busy";

impl Keyspace for BlockKeyspace<'_, '_> {
    fn read(
        &self,
        db: u32,
        body: &mut dyn FnMut(&dyn KeysRead) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut session = self.session.try_borrow_mut().map_err(|_| SESSION_BUSY.to_owned())?;
        session.in_block_keys(db, &mut |keys| body(&*keys))
    }

    fn write(
        &self,
        db: u32,
        body: &mut dyn FnMut(&mut dyn KeysWrite) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut session = self.session.try_borrow_mut().map_err(|_| SESSION_BUSY.to_owned())?;
        session.in_block_keys(db, body)
    }
}

fn answer_reply(answer: SqlAnswer) -> Reply {
    if answer.columns.is_empty() {
        return Reply::Status(answer.tag);
    }
    let mut lines = Vec::with_capacity(answer.rows.len() + 1);
    lines.push(Reply::Array(Some(answer.columns.into_iter().map(Reply::bulk).collect())));
    lines.extend(answer.rows.into_iter().map(|row| {
        Reply::Array(Some(
            row.into_iter()
                .map(|value| Reply::Bulk(value.map(String::into_bytes)))
                .collect(),
        ))
    }));
    Reply::Array(Some(lines))
}

/// Answers `EGGDB.SQL <statements>`: the result of a statement without rows as its tag, one
/// with rows as an array of the column names then each row; several statements as an array of
/// those. The session is opened on first use and kept for the connection.
pub(crate) fn sql_command<'a>(
    session: &mut Option<Box<dyn SqlSession + 'a>>,
    sessions: Option<&'a dyn SqlSessions>,
    client: &Client,
    arguments: &[Vec<u8>],
) -> Reply {
    let [text] = arguments else {
        return Reply::Error("ERR wrong number of arguments for 'eggdb.sql' command".to_owned());
    };
    let Ok(text) = std::str::from_utf8(text) else {
        return Reply::Error("ERR the statements are not valid UTF-8".to_owned());
    };
    if client.read_only {
        return Reply::Error("NOPERM this user has no permissions to run SQL".to_owned());
    }
    let Some(sessions) = sessions else {
        return Reply::Error("ERR EGGDB.SQL is not available on this server".to_owned());
    };
    if session.is_none() {
        match sessions.open(client.user.as_deref()) {
            Ok(opened) => *session = Some(opened),
            Err(reason) => return Reply::Error(format!("ERR {reason}")),
        }
    }
    let Some(open) = session.as_mut() else {
        return Reply::Error("ERR no SQL session".to_owned());
    };
    match open.run(text) {
        Ok(mut answers) if answers.len() == 1 => answers.pop().map_or_else(Reply::ok, answer_reply),
        Ok(answers) => Reply::Array(Some(answers.into_iter().map(answer_reply).collect())),
        Err(reason) => Reply::Error(format!("ERR {reason}")),
    }
}
