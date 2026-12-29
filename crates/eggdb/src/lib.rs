//! EggDB: one database for every kind of data, written from scratch in Rust.
//!
//! This release is an embedded, crash-safe, transactional key-value store in one file: an
//! ordered map from byte-string keys to byte-string values, opened in your process like
//! SQLite. The guide is `docs/embedded.md` in the repository.
//!
//! # Quickstart
//!
//! ```
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let path = std::env::temp_dir().join(format!("eggdb-doc-quickstart-{}.db", std::process::id()));
//! use eggdb::Database;
//!
//! let db = Database::open(&path)?;
//!
//! db.write(|tx| {
//!     tx.put("fruit:apple", "red")?;
//!     tx.put("fruit:banana", "yellow")?;
//!     tx.put("veg:carrot", "orange")?;
//!     Ok(())
//! })?;
//!
//! assert_eq!(db.get("fruit:apple")?, Some(b"red".to_vec()));
//!
//! let tx = db.begin_read()?;
//! for entry in tx.scan_prefix("fruit:") {
//!     let (key, value) = entry?;
//!     println!("{} = {}", String::from_utf8_lossy(&key), String::from_utf8_lossy(&value));
//! }
//! drop(tx);
//!
//! db.close()?;
//! # std::fs::remove_file(&path)?;
//! # Ok(()) }
//! ```
//!
//! # What there is
//! - [`Database`]: [`open`](Database::open) a file (created if missing) or
//!   [`open_with`](Database::open_with) [`Options`] such as [`Durability`], the cache size or
//!   read-only access; one-step [`get`](Database::get), [`put`](Database::put) and
//!   [`delete`](Database::delete); [`check`](Database::check), [`stats`](Database::stats),
//!   [`sync`](Database::sync), [`checkpoint`](Database::checkpoint) and
//!   [`close`](Database::close).
//! - [`ReadTransaction`]: a snapshot of the last commit, from
//!   [`begin_read`](Database::begin_read) or [`read`](Database::read).
//! - [`WriteTransaction`]: the one writer, from [`begin_write`](Database::begin_write) or
//!   [`write`](Database::write), committed atomically or rolled back.
//! - [`Scan`]: the entries of a [`KeyRange`] or a prefix, in key order or reversed.
//! - Collections: named key spaces in the same file beside the default one, each its own
//!   ordered map. [`Database::create_collection`], [`Database::drop_collection`] and
//!   [`Database::collection_names`] manage them; [`Database::collection`] gives a
//!   [`Collection`] for one-step reads and writes, and [`ReadTransaction::collection`] and
//!   [`WriteTransaction::collection`] a [`ReadCollection`] or [`WriteCollection`] inside a
//!   transaction. One transaction can change several collections and the default key space
//!   together.
//! - Expiring keys and counters: [`WriteTransaction::put_with_expiry`],
//!   [`set_expiry`](WriteTransaction::set_expiry), [`clear_expiry`](WriteTransaction::clear_expiry)
//!   and [`time_to_live`](ReadTransaction::time_to_live) give keys a time to live, after which
//!   no read sees them and commits remove them; [`WriteTransaction::increment`] adds to a
//!   counter and [`WriteTransaction::compare_and_set`] changes a value only when it is the one
//!   expected, each atomic. [`Database`] and [`Collection`] have one-step versions of each, and
//!   [`Options::clock`] sets the clock time is read from, a [`SimClock`] in tests.
//! - [`Error`], with an [`ErrorKind`] to match on.
//! - [`sql`]: SQL on the same file, in PostgreSQL's, MySQL's, SQLite's or Oracle's dialect, from
//!   [`Database::sql_store`].

mod attach;
mod change_archive;
mod cluster_meta;
mod collection;
mod collection_counts;
mod concurrent;
mod consensus_store;
mod database;
mod error;
mod expiry;
pub mod inbox;
mod key_store;
pub mod keyspace;
mod lsm_tables;
mod memory_collections;
mod native_code;
mod options;
pub mod page_store;
pub mod quorum_store;
mod replay;
mod replication;
mod scan;
mod shard_copy;
pub mod sql;
/// The files an SQLite database is made of, for a program that keeps them somewhere else than in
/// the operating system's file system (see [`Options::sqlite_file_system`]).
pub mod sqlite_files {
    pub use eggdb_sqlite_format::{
        FileAccess, FileHold, FileRole, FileSystemAccess, MemoryFiles, OperatingSystemFiles,
    };
}
mod sqlite_link;
pub mod table_sync;
mod tenant_space;
mod transaction;
mod write_set;
mod writer_slot;

pub use change_archive::{
    ArchivedChange, ArchivedEvent, ChangeShipping, SHIPPED_CHANGES_PREFIX, ShippedArchives,
    ShippedHistory, continue_shipped_archive, read_change_archive, read_change_archive_from,
    read_change_file, read_shipped_archives, segment_latest_stamp, shipped_archive_of,
};
pub use cluster_meta::DatabaseDecisions;
pub use collection::{
    Collection, CollectionStats, DropProgress, ReadCollection, SQL_COLLECTION, WriteCollection,
};
pub use concurrent::{ConcurrentTransaction, Isolation, PreparedTransaction};
pub use database::{
    BackupReport, CheckReport, CloneReport, CompactReport, Database, DifferentialReport,
    OnlineCompactReport, Stats,
};
pub use eggdb_cluster as cluster;
pub use eggdb_consensus as consensus;
pub use eggdb_platform::PowerSource;
pub use eggdb_platform::{Clock, SimClock};
pub use eggdb_replication::{
    Batch as ReplicationBatch, Change as ReplicationChange, Mode as ReplicationMode,
    Refusal as ReplicationRefusal, Replica, ReplicaId, decode_batch, encode_batch,
};
pub use eggdb_storage::CommitStamp;
pub use eggdb_storage::ValueCompression;
pub use error::{Error, ErrorKind, Result};
pub use key_store::{KeyFile, KeyStore, replace_file, write_private_file};
pub use memory_collections::MemoryCollection;
pub use options::{Durability, Options};
pub use replay::{ReplayReport, replay_changes, replay_events};
pub use replication::{DatabaseApply, ReplicationPrimary};
pub use scan::{KeyRange, Scan};
pub use shard_copy::{
    ShardChange, ShardPage, decode_shard_changes, encode_shard_changes, shard_changes,
    tenant_changes,
};
pub use tenant_space::TenantSpace;
pub use transaction::{ReadTransaction, ValueReader, WriteTransaction};

#[cfg(doctest)]
#[doc = include_str!("../../../docs/embedded.md")]
pub struct EmbeddedGuide;

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
pub struct Readme;

/// The version of this EggDB build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_matches_the_package() {
        assert_eq!(VERSION, "0.5.0");
    }
}
