# besu-sqlite-dialect

The SQLite dialect, DDL generation and introspection for [Besu](https://github.com/specta-rs/besu).
It has no driver and no SQLite library in its dependency graph, so a driver for a
SQLite-compatible engine can share the dialect without linking a second copy of SQLite.

`besu-sqlite` re-exports these items next to its `rusqlite` and `sqlx` drivers; use that crate
when a driver is wanted. `besu-libsql` uses this one directly, because libSQL brings its own
SQLite fork.

Part of [Besu](https://github.com/specta-rs/besu), a typesafe, async, database-agnostic SQL
query builder for Rust. The query you write is the SQL that runs.

## Documentation

- [The Besu guide](https://github.com/specta-rs/besu/tree/main/docs) — the full documentation
- [API reference](https://docs.rs/besu-sqlite-dialect) — on docs.rs

## License

Licensed under the [MIT License](https://github.com/specta-rs/besu/blob/main/LICENSE).