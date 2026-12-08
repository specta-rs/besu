# besu-libsql

The [libSQL](https://turso.tech/libsql) dialect and driver for
[Besu](https://github.com/specta-rs/besu).

libSQL is a SQLite-compatible engine with local, remote and embedded-replica modes. The
dialect, DDL and introspection are the SQLite ones, re-exported from `besu-sqlite-dialect`;
this crate adds a driver on top of the official `libsql` crate. libSQL's bundled engine stays
the only SQLite in the binary.

```rust,no_run
use besu::prelude::*;
use besu_libsql::Libsql;

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let db = Libsql::memory().await?.database();
# let _ = db;
# Ok(())
# }
```

The default build is local-only. Enable `remote` for `Libsql::remote`, `replica` for
`Libsql::remote_replica` and `Libsql::local_replica`, and `encryption` for encryption-at-rest.

Part of [Besu](https://github.com/specta-rs/besu), a typesafe, async, database-agnostic SQL
query builder for Rust.

## License

Licensed under the [MIT License](https://github.com/specta-rs/besu/blob/main/LICENSE).
