//! SQLite's C API on EggDB, declared in `include/sqlite3.h` and written from SQLite's published C
//! interface. Built as `libsqlite3`, a program written for SQLite links against it and runs its
//! SQL in EggDB's SQLite dialect, on an EggDB file or on an SQLite file as it is. The whole
//! interface is here: statements with values of every storage class in UTF-8 and UTF-16, functions,
//! window functions, collating sequences and virtual tables the program defines, its hooks,
//! blob handles, backups, serialized databases, the session extension, extensions loaded from
//! shared libraries and file systems of the program's own.

mod abi;
mod blob;
mod changeset;
mod codes;
mod config;
mod connection;
mod declaration;
mod extension;
mod filename;
mod functions;
mod hooks;
mod memory;
mod mutex;
mod printf;
mod scan;
mod serial;
mod session;
mod statement;
mod system;
mod value;
mod vfs;
mod vtab;

pub use abi::Destructor;
pub use blob::*;
pub use codes::*;
pub use config::*;
pub use connection::*;
pub use extension::*;
pub use filename::*;
pub use functions::*;
pub use hooks::*;
pub use memory::*;
pub use mutex::*;
pub use printf::*;
pub use serial::*;
pub use session::*;
pub use statement::*;
pub use system::*;
pub use value::*;
pub use vfs::*;
pub use vtab::*;
