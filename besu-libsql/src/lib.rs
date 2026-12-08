//! [libSQL](https://turso.tech/libsql) dialect and driver for [Besu](https://docs.rs/besu).
//!
//! libSQL is a SQLite-compatible engine, so the dialect, the DDL and introspection are the
//! SQLite ones re-exported from `besu-sqlite-dialect`, the driver-free crate that
//! `besu-sqlite` also re-exports. This crate adds a driver on top of the official
//! [`libsql`](https://docs.rs/libsql) crate, and libSQL's bundled engine stays the only
//! SQLite in the binary.
//!
//! The default build is local: a file or `:memory:`, with no network stack in the dependency
//! graph. The other modes are opt-in features:
//!
//! - `remote` adds [`Libsql::remote`], which runs every statement against a Turso/libSQL
//!   server using libSQL's HTTP protocol.
//! - `replica` adds [`Libsql::remote_replica`] and [`Libsql::local_replica`], embedded
//!   replicas that keep a local copy and sync with a remote primary.
//! - `encryption` enables encryption-at-rest in the underlying engine. Build the
//!   `libsql::Database` yourself and pass it to [`Libsql::from_database`].
//!
//! ```no_run
//! # #[cfg(feature = "native")]
//! # {
//! use besu::prelude::*;
//! use besu_libsql::Libsql;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let db = Libsql::new("app.db").await?.database();
//! # let _ = db;
//! # Ok(())
//! # }
//! # }
//! ```
//!
//! # One connection
//!
//! libSQL is SQLite under the hood, and an in-memory SQLite database belongs to exactly one
//! connection. The driver therefore owns one libSQL connection and every clone of [`Libsql`]
//! shares it, the same trade `besu-sqlite`'s native driver makes. Statements run one at a
//! time on that connection, and a query issued through the `Database` while a transaction is
//! open runs inside that transaction.
//!
//! Sharing one connection also means a multi-statement sequence is not isolated from work
//! another clone issues meanwhile. A schema rebuild, for example, toggles `PRAGMA
//! foreign_keys` for the length of the rebuild; do not run one concurrently with other
//! statements on the same [`Libsql`].
//!
//! # Differences from `besu-sqlite`
//!
//! libSQL's public row type converts `TEXT` through a C string, so a text value containing a
//! NUL byte reads back truncated, and text that is not valid UTF-8 panics inside libSQL. Store
//! arbitrary bytes in a `BLOB` column (`Vec<u8>`) instead. libSQL's row type also cannot lend
//! out a value, which is why this driver copies each row's values into [`LibsqlRow`].
//!
//! libSQL's cursor owns the statement it reads, so the driver can keep it open across awaits
//! and copy one row at a time. [`Driver::query_stream`](besu_core::Driver::query_stream)
//! therefore reads rows as they arrive instead of collecting the result set first.
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]

#[cfg(feature = "native")]
mod decode;
#[cfg(feature = "native")]
mod driver;
#[cfg(feature = "native")]
mod encode;

pub use besu_sqlite_dialect::{SQLite, SQLiteDdl, introspect};

#[cfg(feature = "native")]
pub use driver::{Libsql, LibsqlError, LibsqlOutput, LibsqlRow, LibsqlTransaction};

/// A [`besu::Database`] backed by libSQL.
#[cfg(feature = "native")]
pub type Database = besu::Database<Libsql>;

/// A [`besu::Database`] backed by libSQL's native driver.
#[cfg(feature = "native")]
pub type NativeDatabase = besu::Database<Libsql>;

/// A [`besu::Database`] backed by libSQL, under the name the other drivers use.
#[cfg(feature = "native")]
pub type LibsqlDatabase = besu::Database<Libsql>;
