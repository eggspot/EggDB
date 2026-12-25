//! Integration tests of `eggdb-pgwire`, built as one test program (docs/testing.md, D335).

mod column_privileges;
mod common;
mod copy;
mod hostile_messages;
mod limits;
mod oracle_procedures;
mod parked_connections;
mod protocol;
mod roles_and_databases;
mod tls;
mod transactions_and_cancel;
