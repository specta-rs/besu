//! The [SQLite](https://www.sqlite.org) dialect, DDL generation and introspection for
//! [Besu](https://docs.rs/besu).
//!
//! This crate holds the parts of SQLite support that never touch a database: the
//! [`Dialect`](besu_core::Dialect) implementation in [`SQLite`], the DDL generator in
//! [`SQLiteDdl`] and the schema reader in [`introspect`]. It names no driver and links no
//! SQLite library, which is the point: a driver for a SQLite-compatible engine can share this
//! code without pulling a second bundled SQLite into the same binary.
//!
//! `besu-sqlite` re-exports these items next to its `rusqlite` and `sqlx` drivers, so use
//! that crate when a driver is wanted. Use this one directly from a driver that brings its
//! own SQLite, as `besu-libsql` does for libSQL's engine.
//!
//! ```
//! use besu_core::Dialect;
//! use besu_sqlite_dialect::SQLite;
//!
//! assert_eq!(SQLite::NAME, "sqlite");
//! ```
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]

mod ddl;
mod dialect;
mod introspect;

/// The suffix a table rebuild gives its scratch copy.
///
/// `ddl` appends this suffix and a unique per-rebuild nonce, then renames the table into
/// place at the end. The rebuild is transactional, so it never has to delete a stale object
/// with this name.
pub(crate) const REBUILD_SUFFIX: &str = "__besu_tmp";

pub use ddl::SQLiteDdl;
pub use dialect::SQLite;
pub use introspect::introspect;

/// Pieces of the generated table-rebuild plan that a driver for a SQLite-compatible
/// database needs in order to run it safely.
///
/// This is an implementation detail of the SQLite dialect, not part of the supported public
/// API. `besu-libsql` uses it so the two crates cannot drift on the envelope they recognise.
#[doc(hidden)]
pub mod rebuild {
    pub use crate::ddl::{
        REBUILD_BEGIN, REBUILD_COMMIT, REBUILD_FOREIGN_KEYS_OFF, REBUILD_FOREIGN_KEYS_ON,
        is_foreign_key_check, split_rebuild,
    };
}
