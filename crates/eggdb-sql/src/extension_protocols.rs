//! Wire protocols of extensions (#163): a server gives an extension's WebAssembly module the bytes
//! of each connection, and the module answers through the few functions EggDB lends it.
//!
//! A module that speaks a protocol exports `eggdb_alloc(i32) -> i32` and `eggdb_receive(i32, i32)
//! -> i32`, which gets the bytes that came and returns 0 to go on or anything else to close the
//! connection, and may export `eggdb_connect()`, called once at the start. It imports from
//! `eggdb`:
//!
//! - `send(address, length)` sends bytes to the client;
//! - `sign_in(user, user length, password, password length) -> i32` answers 1 when the server knows
//!   the user by that password; statements then run as that user;
//! - `query(address, length) -> i64` runs SQL and gives a status in the upper half, 0 when it
//!   succeeded, and the length of its result in the lower;
//! - `result(address)` copies that result there: a JSON object with `columns`, `rows` and `tag`, or
//!   with `code` and `message` for an error.

use crate::error::{SqlError, SqlResult, SqlState};
use crate::json::write_string;
use crate::session::Session;
use crate::wasm_routines::{
    ALLOCATOR_EXPORT, QUERY_IMPORT, RESULT_IMPORT, SEND_IMPORT, SIGN_IN_IMPORT, guest_bytes,
    passed_in_memory, trapped,
};
use eggdb_wasm_vm::{Instance, Limits, Module, Trap, Value, ValueType};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const CONNECT_EXPORT: &str = "eggdb_connect";
const RECEIVE_EXPORT: &str = "eggdb_receive";
const MOST_RESULT_BYTES: usize = 64 << 20;
const MOST_CREDENTIAL_BYTES: i32 = 4096;
const LONGEST_CALL: Duration = Duration::from_secs(30);

/// A protocol an installed extension speaks.
#[derive(Debug, Clone)]
pub struct ExtensionProtocol {
    module: Arc<Module>,
    database: String,
}

/// What a server lends an extension's protocol for one connection.
pub struct ProtocolHost<'c> {
    /// Sends bytes to the client; `false` when the client is gone.
    pub send: Box<dyn FnMut(&[u8]) -> bool + 'c>,
    /// Whether the server knows the user by the password.
    pub knows: Box<dyn Fn(&str, &str) -> bool + 'c>,
    /// Whether the user is the server's own, who has every right.
    pub is_owner: Box<dyn Fn(&str) -> bool + 'c>,
}

impl std::fmt::Debug for ProtocolHost<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProtocolHost")
    }
}

/// One client's connection, spoken by an extension.
#[derive(Debug)]
pub struct ProtocolConnection<'c> {
    instance: Instance<'c>,
    limits: Limits,
    began: Rc<Cell<eggdb_platform_core::time::Instant>>,
}

impl Session<'_> {
    /// The protocol the installed extension `name` speaks to clients of `database`.
    ///
    /// # Errors
    ///
    /// The extension is not installed or exports no protocol.
    pub fn extension_protocol(
        &mut self,
        name: &str,
        database: &str,
    ) -> SqlResult<ExtensionProtocol> {
        let module = self.read(|reader, _| {
            crate::wasm_routines::module_of(
                reader,
                &format!("{}{name}", crate::wasm_extensions::MODULE_PREFIX),
            )
        })?;
        let receives = module.export_types(RECEIVE_EXPORT)
            == Some((vec![ValueType::I32; 2], vec![ValueType::I32]));
        let allocates = module.export_types(ALLOCATOR_EXPORT)
            == Some((vec![ValueType::I32], vec![ValueType::I32]));
        if !receives || !allocates {
            return Err(SqlError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!(
                    "extension \"{name}\" speaks no protocol: its module does not export {RECEIVE_EXPORT}(i32, i32) -> i32 and {ALLOCATOR_EXPORT}(i32) -> i32"
                ),
            ));
        }
        crate::wasm_routines::check_imports(&module, 0)?;
        Ok(ExtensionProtocol {
            module,
            database: database.to_owned(),
        })
    }
}

/// The session a connection runs its statements in, and what its last statement gave.
struct Conversation<'c, 's> {
    session: &'c RefCell<Session<'s>>,
    host: ProtocolHost<'c>,
    database: String,
    signed_in: bool,
    result: Vec<u8>,
}

fn failure_text(code: &str, message: &str) -> String {
    let mut out = String::from("{\"code\":");
    write_string(code, &mut out);
    out.push_str(",\"message\":");
    write_string(message, &mut out);
    out.push('}');
    out
}

impl Conversation<'_, '_> {
    fn sign_in(&mut self, user: &str, password: &str) -> bool {
        if self.signed_in || !(self.host.knows)(user, password) {
            return false;
        }
        let known = if (self.host.is_owner)(user) {
            Ok(())
        } else {
            self.session
                .borrow_mut()
                .identify_role(user, &self.database)
        };
        self.signed_in = known.is_ok();
        self.signed_in
    }

    fn query(&mut self, sql: &str) -> bool {
        let outcome = if self.signed_in {
            self.answer(sql)
        } else {
            Err(SqlError::new(
                SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                "the client has not signed in",
            ))
        };
        let succeeded = outcome.is_ok();
        self.result = match outcome {
            Ok(answer) => answer,
            Err(error) => failure_text(error.state().code(), error.message()),
        }
        .into_bytes();
        succeeded
    }

    fn answer(&self, sql: &str) -> SqlResult<String> {
        let mut out = String::from("{\"columns\":[],\"rows\":[],\"tag\":\"\"}");
        let mut is_too_large = false;
        self.session.borrow_mut().execute(sql, &mut |result| {
            out = String::from("{\"columns\":[");
            for (at, column) in result.columns.iter().flatten().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_string(&column.name, &mut out);
            }
            out.push_str("],\"rows\":[");
            for (at, row) in result.rows.iter().enumerate() {
                out.push_str(if at > 0 { ",[" } else { "[" });
                for (at, value) in row.iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    match value.to_text() {
                        Some(text) => write_string(&text, &mut out),
                        None => out.push_str("null"),
                    }
                }
                out.push(']');
                if out.len() > MOST_RESULT_BYTES {
                    is_too_large = true;
                    break;
                }
            }
            out.push_str("],\"tag\":");
            write_string(&result.tag, &mut out);
            out.push('}');
        })?;
        if is_too_large {
            return Err(SqlError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!(
                    "a statement of an extension's protocol gave more than {MOST_RESULT_BYTES} bytes"
                ),
            ));
        }
        Ok(out)
    }
}

fn text(memory: &[u8], at: &Value, length: &Value) -> Result<String, Trap> {
    let (Value::I32(at), Value::I32(length)) = (at, length) else {
        return Err(Trap::Unreachable);
    };
    guest_bytes(memory, *at, *length).map(|bytes| String::from_utf8_lossy(bytes).into_owned())
}

fn answered(
    conversation: &mut Conversation<'_, '_>,
    import: (&str, &str),
    arguments: &[Value],
    memory: &mut [u8],
) -> Result<Vec<Value>, Trap> {
    match (import, arguments) {
        (SEND_IMPORT, [Value::I32(at), Value::I32(length)]) => {
            if (conversation.host.send)(guest_bytes(memory, *at, *length)?) {
                Ok(Vec::new())
            } else {
                Err(Trap::Stopped("the client is gone".to_owned()))
            }
        }
        (
            SIGN_IN_IMPORT,
            [
                user,
                user_length @ Value::I32(user_bytes),
                password,
                password_length @ Value::I32(password_bytes),
            ],
        ) => {
            let fits = |bytes: i32| (0..=MOST_CREDENTIAL_BYTES).contains(&bytes);
            let known = fits(*user_bytes)
                && fits(*password_bytes)
                && conversation.sign_in(
                    &text(memory, user, user_length)?,
                    &text(memory, password, password_length)?,
                );
            Ok(vec![Value::I32(i32::from(known))])
        }
        (QUERY_IMPORT, [at, length]) => {
            let succeeded = conversation.query(&text(memory, at, length)?);
            let status = if succeeded { 0 } else { 1i64 << 32 };
            Ok(vec![Value::I64(status | conversation.result.len() as i64)])
        }
        (RESULT_IMPORT, [Value::I32(at)]) => {
            let start = *at as u32 as usize;
            let slot = start
                .checked_add(conversation.result.len())
                .and_then(|end| memory.get_mut(start..end))
                .ok_or(Trap::MemoryOutOfBounds)?;
            slot.copy_from_slice(&conversation.result);
            Ok(Vec::new())
        }
        _ => Err(Trap::Unreachable),
    }
}

impl<'c> ProtocolConnection<'c> {
    /// Starts to speak `protocol` with one client, running its statements in `session`.
    ///
    /// # Errors
    ///
    /// The module cannot start, or its `eggdb_connect` traps.
    pub fn open<'s: 'c>(
        protocol: &ExtensionProtocol,
        session: &'c RefCell<Session<'s>>,
        host: ProtocolHost<'c>,
    ) -> SqlResult<Self> {
        let limits = Limits::default();
        let began = Rc::new(Cell::new(eggdb_platform_core::time::Instant::now()));
        let mut conversation = Conversation {
            session,
            host,
            database: protocol.database.clone(),
            signed_in: false,
            result: Vec::new(),
        };
        let watched = Rc::clone(&began);
        let instance = Instance::with_memory_host(
            Arc::clone(&protocol.module),
            &limits,
            Box::new(
                move |from: &str, name: &str, arguments: &[Value], memory: &mut [u8]| {
                    answered(&mut conversation, (from, name), arguments, memory)
                },
            ),
            Some(Box::new(move || {
                (watched.get().elapsed() > LONGEST_CALL)
                    .then(|| Trap::Stopped("the protocol took too long for one message".to_owned()))
            })),
        )
        .map_err(trapped)?;
        let mut connection = Self {
            instance,
            limits,
            began,
        };
        if protocol.module.export_types(CONNECT_EXPORT).is_some() {
            connection
                .instance
                .call(CONNECT_EXPORT, &[], &connection.limits)
                .map_err(trapped)?;
        }
        Ok(connection)
    }

    /// Gives the extension bytes the client sent; `false` when it closes the connection.
    ///
    /// # Errors
    ///
    /// The module traps, runs out of fuel or takes too long.
    pub fn receive(&mut self, bytes: &[u8]) -> SqlResult<bool> {
        self.began.set(eggdb_platform_core::time::Instant::now());
        let arguments = passed_in_memory(&mut self.instance, bytes, &self.limits)?;
        let answer = self
            .instance
            .call(RECEIVE_EXPORT, &arguments, &self.limits)
            .map_err(trapped)?;
        Ok(answer == Some(Value::I32(0)))
    }
}
