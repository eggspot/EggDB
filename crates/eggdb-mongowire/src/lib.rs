//! EggDB's server for the MongoDB wire protocol (D197), written from MongoDB's public wire
//! protocol and command documentation: `OP_MSG` with document sequences (and `OP_QUERY` for the
//! handshake older drivers start with), SCRAM-SHA-256 authentication, and the commands drivers
//! and `mongosh` use for CRUD, cursors, indexes and aggregation, over EggDB's document model in
//! `eggdb-documents`. MongoDB is a trademark of its owner; EggDB is compatible with its
//! protocol. No MongoDB code is used or read.

mod aggregate;
mod change_streams;
pub mod client;
mod commands;
mod compression;
mod cursors;
mod explain;
mod message;
mod roles;
mod server;
mod tailable;
mod transactions;
mod users;

pub use message::MAX_MESSAGE_BYTES;
pub use server::{RoleLogin, RoleLogins, ServerConfig, serve, serve_with_roles};

#[cfg(test)]
mod tests;
