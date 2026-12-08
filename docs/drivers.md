# Writing a driver

A driver is two things: a `Dialect`, which knows how a database spells SQL, and a `Driver`,
which knows how to run it. Keeping them apart is what lets Besu render a complete statement
with no database attached — the tests and the CLI depend on that.

`besu-sqlite` is the smallest complete driver; `besu-postgres` and `besu-mysql` follow the
same shape. Read one of them alongside this page. Several crates carry more than one driver
for the same dialect:

- `besu-sqlite` has a synchronous `rusqlite` driver, the default `Native`, which is the worked
  example for the connection-thread design below. `Sqlx` is opt-in behind the `sqlx` feature.
- `besu-postgres` has a `tokio-postgres` driver, the default `Native`: a real pool, real
  streaming and a type mapping that follows the server's inferred parameter types. It shares
  the dialect, the DDL and one introspection implementation with the sqlx driver, which is
  behind the optional `sqlx` feature.
- `besu-mysql` has a `mysql_async` driver, the default `Native`: a pool, a per-connection
  prepared-statement cache, MySQL's binary protocol, and one generic introspection shared with
  the sqlx driver, which is behind the optional `sqlx` feature.
- `besu-libsql` is a second driver for the SQLite dialect rather than a new dialect: libSQL is
  a SQLite fork, so `Libsql` re-exports the dialect, DDL and introspection from
  `besu-sqlite-dialect` and wraps the official `libsql` crate. That shared crate is what lets
  the two SQLite drivers agree without either linking the other's SQLite. The default build is
  local; `remote` and `replica` features add Turso and embedded-replica modes.

## The traits

| Trait | Crate | Responsibility |
| --- | --- | --- |
| `Dialect` | `besu-core` | Placeholders, identifier quoting, capability flags, type names |
| `Driver` | `besu-core` | Execution and row access |
| `TransactionDriver` | `besu-core` | `begin`, `commit`, `rollback`, queries inside a transaction |
| `Decode<D>` | `besu-core` | Turning one column, or a whole row, into a Rust value |
| `SchemaDriver` | `besu` | Introspection, plus an associated `Ddl` |
| `Ddl` | `besu-schema` | Rendering a `Schema` or a list of `Change`s as SQL |
| `Transport` | `besu-bridge` | Carrying a bridge request to a server and its response back |
| `BridgeSource<D>` | `besu-bridge` | Reading one of a server driver's rows as wire values |

`Driver`, `Dialect` and `Decode` have no dependency on the query builders. A driver crate
depends on `besu-core`, on `besu-schema` for DDL, and on `besu` only to implement
`SchemaDriver`.

## `Dialect`

```rust
pub trait Dialect: 'static + Sized {
    type Value: Clone + PartialEq + Send + Sync + core::fmt::Debug + 'static;

    const NAME: &'static str;
    const PLACEHOLDER: Placeholder;
    const SUPPORTS_RETURNING: bool;
    const SUPPORTS_ILIKE: bool;
    const SUPPORTS_FULL_JOIN: bool;
    const SUPPORTS_ALTER_COLUMN_TYPE: bool = true;
    const REQUIRES_LIMIT_WITH_OFFSET: bool = false;
    const SUPPORTS_NULLS_ORDER: bool = true;
    const SUPPORTS_DEFAULT_IN_VALUES: bool = true;
    const UNBOUNDED_LIMIT: i64 = -1;
    const UPSERT: UpsertStyle;
    const SUPPORTS_DELETE_LIMIT: bool = true;
    const MAX_PARAMS: usize = 65_535;
    const SUPPORTS_RIGHT_JOIN: bool = true;
    const SUPPORTS_ROW_LOCKING: bool = true;

    fn bind(value: Value) -> Result<Self::Value, Error>;
    fn write_placeholder(out: &mut String, index: usize);

    fn quote(ident: &str) -> String { /* double-quote, doubling internal quotes */ }
    fn write_ident(out: &mut String, ident: &str) { /* same, in place */ }

    fn type_name(ty: TypeDef) -> Cow<'static, str>;
}
```

A dialect is a type, not a value: it has no state and exactly one instance. Every method must
be total with respect to *expression*: it never fails because it cannot spell a construct.
`bind` is the exception in form — it returns `Result` so a value the database cannot represent
(such as a `u64` above `i64::MAX` on SQLite) is an encode error rather than a truncation. When
the database genuinely cannot express a construct (MySQL has no `RETURNING`), the capability
constants let the builder reject the query with a clear error before it is sent.

| Constant | What the query layer does with it |
| --- | --- |
| `PLACEHOLDER` | Chooses the spelling written by `write_placeholder` |
| `SUPPORTS_RETURNING` | Rejects `RETURNING` where it does not exist |
| `SUPPORTS_ILIKE` | Rejects `ILIKE` / `NOT ILIKE` |
| `SUPPORTS_FULL_JOIN` | Rejects `FULL OUTER JOIN` |
| `SUPPORTS_RIGHT_JOIN` | Rejects `RIGHT JOIN` |
| `SUPPORTS_NULLS_ORDER` | Emulates `NULLS FIRST` / `NULLS LAST` with `expr IS NULL` |
| `REQUIRES_LIMIT_WITH_OFFSET` | Writes `LIMIT UNBOUNDED_LIMIT` when only an offset is set |
| `SUPPORTS_DEFAULT_IN_VALUES` | Decides whether a ragged bulk insert is possible |
| `SUPPORTS_DELETE_LIMIT` | Rejects `DELETE ... LIMIT` |
| `SUPPORTS_ROW_LOCKING` | Rejects `FOR UPDATE` / `FOR SHARE` |
| `UPSERT` | Chooses `ON CONFLICT` or `ON DUPLICATE KEY UPDATE` |
| `MAX_PARAMS` | Rejects a bulk insert with too many bound values |
| `SUPPORTS_ALTER_COLUMN_TYPE` | Reserved; DDL decides with `Ddl::can_alter_column` |

`Placeholder` is `Question`, `QuestionNumbered` or `Dollar`. `UpsertStyle` is `OnConflict` or
`OnDuplicateKey`.

`type_name` is used by `CAST` and by DDL. It must return the database's native spelling:
`BIGINT`, `DOUBLE PRECISION`, `TIMESTAMPTZ`, and so on.

### A real dialect

The SQLite one is small enough to read in full:

```rust
impl Dialect for SQLite {
    type Value = Value;

    const NAME: &'static str = "sqlite";
    const PLACEHOLDER: Placeholder = Placeholder::Question;
    const SUPPORTS_RETURNING: bool = true;
    const SUPPORTS_ILIKE: bool = false;
    const SUPPORTS_FULL_JOIN: bool = true;
    const SUPPORTS_DEFAULT_IN_VALUES: bool = false;
    const UPSERT: UpsertStyle = UpsertStyle::OnConflict;
    const SUPPORTS_ROW_LOCKING: bool = false;
    const MAX_PARAMS: usize = 32_766;

    fn bind(value: Value) -> Result<Self::Value, Error> {
        sqlite_bind(value)
    }

    fn write_placeholder(out: &mut String, _index: usize) {
        out.push('?');
    }

    fn type_name(ty: TypeDef) -> Cow<'static, str> {
        Cow::Borrowed(match ty {
            TypeDef::Bool => "BOOLEAN",
            TypeDef::Int2 | TypeDef::Int4 | TypeDef::Int8 => "INTEGER",
            TypeDef::Float4 | TypeDef::Float8 => "REAL",
            TypeDef::Text | TypeDef::Char(_) | TypeDef::VarChar(_) => "TEXT",
            TypeDef::Bytes | TypeDef::Uuid => "BLOB",
            TypeDef::Json | TypeDef::Jsonb => "TEXT",
            TypeDef::Date | TypeDef::Time | TypeDef::Timestamp | TypeDef::TimestampTz => "TEXT",
            TypeDef::Decimal(_, _) => "NUMERIC",
            TypeDef::Custom(ref name) => return name.clone(),
            _ => "TEXT",
        })
    }
}
```

SQLite's `bind` rejects a `u64` that does not fit in an `i64`, because the database has no type
that could hold it. That is the shape of a real encode check: return `Error::encode(value,
reason)` rather than truncating.

## `Driver`

```rust
pub trait Driver: Clone + Send + Sync + 'static {
    type Dialect: Dialect;
    type Error: core::error::Error + Send + Sync + 'static;
    type Row: Send + 'static;
    type Output: Send + 'static;

    fn error(err: Error) -> Self::Error;
    fn row_len(row: &Self::Row) -> usize;
    fn is_null(row: &Self::Row, index: usize) -> bool;

    fn query(
        &self,
        sql: &Sql<Self::Dialect>,
    ) -> impl Future<Output = Result<Vec<Self::Row>, Self::Error>> + Send;

    fn execute(
        &self,
        sql: &Sql<Self::Dialect>,
    ) -> impl Future<Output = Result<Self::Output, Self::Error>> + Send;
}
```

- `Error` is the only error type callers see. A build error, an encode failure and a decode
  failure all arrive through `Self::Error`, so a query has one `?` type.
- `Row` is whatever the database's result API hands back; `is_null` and `Decode` are the only
  things that inspect it.
- `Output` is what a row-less statement reports: affected rows, a command tag, `()`.
- `error` converts a `besu_core::Error` into the driver's error. SQLite wraps it in
  `sqlx::Error::Protocol`.
- `query`/`execute` take `&self`, so a pool can be cloned freely and a connection can be
  shared. They return `impl Future + Send`, which lets a query be awaited from a `Send`
  context.

The `Sql` passed in is already rendered for `Self::Dialect`: `sql.sql()` is the text and
`sql.args()` is the slice of bound values, already converted by `Dialect::bind`. A driver
never sees an unbound value. If you want the same checks the builders use, call
`sql.render()` and handle the error before executing.

```rust
impl Driver for Sqlx {
    type Dialect = SQLite;
    type Error = sqlx::Error;
    type Row = SqliteRow;
    type Output = SqliteQueryResult;

    fn error(err: Error) -> Self::Error {
        sqlx::Error::Protocol(err.to_string())
    }

    fn row_len(row: &Self::Row) -> usize {
        row.len()
    }

    fn is_null(row: &Self::Row, index: usize) -> bool {
        row.try_get_raw(index)
            .map(|value| sqlx::ValueRef::is_null(&value))
            .unwrap_or(true)
    }

    async fn query(&self, sql: &Sql<SQLite>) -> Result<Vec<Self::Row>, Self::Error> {
        let arguments = arguments(sql)?;
        sqlx::query_with(sql.sql(), arguments)
            .fetch_all(&self.pool)
            .await
    }

    async fn execute(&self, sql: &Sql<SQLite>) -> Result<Self::Output, Self::Error> {
        let arguments = arguments(sql)?;
        sqlx::query_with(sql.sql(), arguments)
            .execute(&self.pool)
            .await
    }
}
```

`is_null` must not fail: an out-of-range index reports `true`. That is what makes an
outer-joined row decode as `None` instead of erroring when a driver hands back a short row.

`row_len` is part of the row-access contract even though the current `Decode` path walks the
offset itself. Implement it as the real column count.

## `Decode`

```rust
pub trait Decode<D: Driver>: Sized {
    const COLUMNS: usize = 1;

    fn decode(row: &D::Row, offset: &mut usize) -> Result<Self, D::Error>;
}
```

The contract: start at `*offset`, decode `Self::COLUMNS` columns, and advance `*offset` by
exactly that many. A scalar consumes one column; a tuple consumes the sum of its elements; the
`#[derive(Table)]` model consumes one per field.

Two implementations are provided for you:

- `Option<T>` peeks at `T::COLUMNS` columns with `D::is_null`, returns `None` and advances if
  they are all `NULL`, and otherwise decodes `T`.
- Tuples decode each element in order.

Everything else is database-specific and belongs in the driver. The SQLite driver, for
example, has one `impl Decode<Sqlx>` per primitive, generated by a small macro around this
helper:

```rust
fn decode_via_sqlx<T>(row: &SqliteRow, offset: &mut usize) -> Result<T, sqlx::Error>
where
    T: for<'r> sqlx::Decode<'r, Sqlite> + sqlx::Type<Sqlite>,
{
    let index = *offset;
    *offset += 1;
    row.try_get(index)
}
```

The macro expands to an impl like this for `i64`:

```rust
impl Decode<Sqlx> for i64 {
    fn decode(row: &SqliteRow, offset: &mut usize) -> Result<Self, sqlx::Error> {
        decode_via_sqlx(row, offset)
    }
}
```

A decode failure should become `D::error(Error::decode(index, reason))`. The index in the
error is the column that failed, which is the only useful location a row decoder can report.

A model does not need a hand-written `Decode` at all: the derive emits one with a bound per
field, so the model is decodable exactly when every field type is.

## `TransactionDriver`

```rust
pub trait TransactionDriver: Driver {
    type Transaction<'a>: Send + 'a where Self: 'a;

    fn begin<'a>(&'a self)
        -> impl Future<Output = Result<Self::Transaction<'a>, Self::Error>> + Send;
    fn commit<'a>(tx: Self::Transaction<'a>)
        -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn rollback<'a>(tx: Self::Transaction<'a>)
        -> impl Future<Output = Result<(), Self::Error>> + Send;

    fn txn_query<'c, 'a>(
        tx: &'c mut Self::Transaction<'a>,
        sql: &Sql<Self::Dialect>,
    ) -> impl Future<Output = Result<Vec<Self::Row>, Self::Error>> + Send;

    fn txn_execute<'c, 'a>(
        tx: &'c mut Self::Transaction<'a>,
        sql: &Sql<Self::Dialect>,
    ) -> impl Future<Output = Result<Self::Output, Self::Error>> + Send;
}
```

Transactions are a separate trait because not every database can offer them and because a
read-only driver should not be forced to implement them. `commit` and `rollback` consume the
transaction handle; that is what makes a double commit impossible.

The executor impls are what connect this to the builders:

```rust
impl<Dr: Driver> Executor for &Database<Dr> { /* ... */ }
impl<'a, Dr: TransactionDriver> Executor for &mut Transaction<'a, Dr> { /* ... */ }
```

A query builder is generic over `Executor`, so the same builder runs on a pool, on a
transaction, or on nothing at all (`DryDriver`).

### Synchronous drivers: the connection thread

Not every database library is async. `rusqlite` is synchronous, and handing each statement to
`spawn_blocking` pays a pool hand-off per statement. The alternative, and the one
`besu-sqlite`'s native driver uses, is a thread per driver that owns the connection and
executes requests in order:

```rust
enum Request {
    Query { transaction: Option<u64>, sql: String, params: Vec<rusqlite::types::Value>,
            reply: oneshot::Sender<Result<Vec<Row>, Error>> },
    Execute { /* ... */ },
    Begin { reply: oneshot::Sender<Result<u64, Error>> },
    Commit { transaction: u64, reply: oneshot::Sender<Result<(), Error>> },
    Rollback { transaction: u64, reply: oneshot::Sender<Result<(), Error>> },
    Statements { statements: Vec<String>, reply: oneshot::Sender<Result<(), Error>> },
}

impl Driver for Native {
    async fn query(&self, sql: &Sql<SQLite>) -> Result<Vec<Row>, Error> {
        let params = encode(sql)?;             // exactly once, into owned values
        let (reply, response) = oneshot::channel();
        self.sender.send(Request::Query { transaction: None, sql: sql.sql().into(), params, reply })?;
        response.await.unwrap_or(Err(Error::Closed))
    }
}
```

Four properties make this work:

- **Parameters are encoded on the caller's side.** The worker receives owned
  `rusqlite::types::Value`s and binds them with `params_from_iter`, so no conversion happens
  twice and the request has no borrow.
- **The reply is a `futures_channel::oneshot`.** The async side awaits a `Send` receiver, so
  the driver future is `Send` without `unsafe` even though the connection is not.
- **The last clone shuts the thread down.** The request sender is an `Option` in an `Arc`;
  dropping the last `Native` takes it, the worker's `recv` returns an error, the loop ends, and
  the drop joins the thread. There is no detached thread to leak.
- **The connection is the transaction.** `Begin` returns an id; every statement inside the
  transaction carries it and is rejected if it is no longer the open one. Nested transactions
  are `SAVEPOINT` statements sent through the same connection, exactly as they are for sqlx.
  The cost is that there is no pool: statements are serialised, and a query sent through the
  `Database` while a transaction is open runs inside that transaction.

A cursor cannot leave the worker thread, because it borrows the connection and holding it
across an `await` would block every other statement. A synchronous driver's `query_stream`
therefore collects the rows and returns a stream over them. The `RowStream` contract is still
met: the rows are owned, and the lifetime only ties the stream to the `Sql` the caller passed.

### A second asynchronous driver: inferred parameter types

`besu-postgres`'s native driver is the opposite case: `tokio-postgres` is async, so there
is no thread and no channel, only a `deadpool-postgres` pool. Two things are worth knowing
before writing one.

**The server infers a parameter type per placeholder.** sqlx declares a SQL type for every
bound value (`i64` is always `INT8`, a `String` always `TEXT`), sends those OIDs when it
prepares the statement, and relies on PostgreSQL's assignment casts to fit them to the
column. `tokio-postgres` has no such API in ordinary use: the SQL text declares nothing, so
`INSERT INTO t (small) VALUES ($1)` infers `INT2` for `$1`, and an encoder that always wrote
eight bytes for `Value::Int` would send `INT2` four bytes too long. The driver therefore
resolves a domain to its base type and writes the value in the inferred type:

```rust
impl ToSql for Param<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        encode(self.0, ty, out)?;          // INT2 / INT4 / INT8 / NUMERIC / ...
        Ok(if self.0.is_null() { IsNull::Yes } else { IsNull::No })
    }

    // The value decides compatibility, and `accepts` cannot see it.
    fn accepts(_: &Type) -> bool { true }
}
```

`Value::Null`, an enum label, an array, a range, a geometry and a vector are all written in
the form the inferred type expects, so no parameter is declared `TEXT` where an enum column
is expected. The trade is that a statement whose placeholder has no inferable type — a bare
`SELECT $1` — needs an explicit cast, exactly as it does for sqlx's untyped `NULL`.

**A pooled connection has to outlive a stream.** `tokio_postgres::RowStream` owns its rows
and borrows nothing, but the connection that is sending them must not go back to the pool
mid-stream. The driver's stream therefore owns both:

```rust
struct NativeRowStream {
    rows: Pin<Box<tokio_postgres::RowStream>>,
    _client: Option<Object>,   // checked out until the stream is dropped
}
```

Inside a transaction the client is borrowed rather than owned, and `_client` is `None`: the
returned stream's lifetime already keeps the transaction alive, which keeps the connection
checked out.

**A transaction is raw `BEGIN`.** `tokio_postgres::Transaction` borrows the client, and a
driver's `Transaction<'a>` is tied to `&'a self`, so a self-referential handle is not possible
without unsafe code. The native driver checks a connection out of the pool, runs `BEGIN`,
`COMMIT` and `ROLLBACK` itself, and detaches the connection on a drop without commit. That
closes the socket, which makes the server roll back; it also means the next borrower never
sees an open transaction. Nested `tx.transaction(..)` calls are `SAVEPOINT` statements sent
through the same connection, so they need nothing from the driver.

**Decoding reads raw bytes.** `tokio_postgres`'s `FromSql` checks the declared SQL type, but
Besu's `Decode` is about the Rust type — a `NUMERIC` must decode into an exact `String`, and a
domain into its base type. A tiny `FromSql` wrapper that accepts every type and returns the
payload lets the driver reuse the same binary parsers the sqlx driver tests. `Option<Raw>`
distinguishes `NULL`, because `Row` has no public null check.

### A third asynchronous driver: MySQL's binary protocol

`besu-mysql`'s native driver is `mysql_async` over its own pool. MySQL sits between the
other two: unlike PostgreSQL it declares no parameter types at the SQL level, and unlike
SQLite it speaks a binary protocol. `mysql_async` decodes that protocol into
`mysql_async::Value`, so most of the driver is a match on the variant rather than a byte
parser:

```rust
match value {
    MySqlValue::Int(value) => Ok(*value),
    MySqlValue::UInt(value) => i64::try_from(*value)
        .map_err(|_| column.error("a MySQL unsigned integer is larger than i64::MAX")),
    _ => Err(column.not_a("an integer")),
}
```

Three details are worth knowing.

**`DECIMAL` is text, and the column's type says so.** MySQL sends `DECIMAL`, `SET`, `ENUM`,
`JSON`, `BIT` and spatial values as byte strings. The declared column type is what tells the
driver that a byte string is a decimal rather than a `VARCHAR`. `String` returns the exact
text, including the column's scale, so `0.00` stays `0.00`; a 128-bit integer parses the
digits directly and truncates a fractional value toward zero, which is what the sqlx driver's
`BigDecimal` conversion does. `BIT(n)` keeps only its significant bits, because MySQL stores
the value as an integer and the width is not on the wire.

**A transaction pins one connection.** `mysql_async::Transaction` owns a pooled connection
until `commit` or `rollback`. Dropping it without either marks the connection as requiring a
rollback, and the pool's recycler rolls it back before the next borrower sees it. Nested
`tx.transaction(..)` calls are still `SAVEPOINT` statements from `besu`, so the driver does
not implement savepoints itself.

**A pooled stream needs a task, a transaction's does not.** `mysql_async`'s row stream borrows
the connection, so it cannot be returned from a function that owns the connection on its own
stack. The driver therefore checks a connection out, spawns one task that pumps its rows into
a bounded channel, and returns a stream over the receiver; a slow consumer applies
backpressure and memory stays at one row. Inside a transaction there is no spawn:
`stream_and_drop` takes ownership of the query result while borrowing the transaction, so the
returned stream has exactly the transaction's lifetime.


## `SchemaDriver` and `Ddl`

Migrations and the CLI need two more things: a way to read the live schema, and a way to
render DDL.

```rust
pub trait SchemaDriver: Driver {
    type Ddl: Ddl + Default;
    fn introspect(&self) -> impl Future<Output = Result<Schema, Self::Error>> + Send;
}
```

```rust
impl SchemaDriver for Sqlx {
    type Ddl = SQLiteDdl;

    async fn introspect(&self) -> Result<Schema, Self::Error> {
        let db = besu::Database::new(self.clone());
        crate::introspect::introspect(&db).await
    }
}
```

That call is generic:

```rust
pub async fn introspect<Dr>(db: &besu::Database<Dr>) -> Result<Schema, Dr::Error>
where
    Dr: besu::Driver<Dialect = SQLite>,
    String: besu_core::Decode<Dr>,
    i64: besu_core::Decode<Dr>,
```

so one implementation reads `sqlite_master` and the pragmas for both the sqlx and native
drivers, and the error type is whichever the driver chose. Every `besu-sqlite` driver that
implements `SchemaDriver` delegates to it; a second copy would be a second thing to drift.

`besu-postgres/src/introspect.rs` is generic the same way, over
`Dr: besu::Driver<Dialect = Postgres>` with `String`, `i64`, `bool` and `i16` decodable, so
`Sqlx` and `Native` read the catalogue through one implementation and return `Dr::Error`.
`execute_statements` is where the two drivers differ: the native one takes a single pooled
connection for the whole list, so a `push` is not spread across the pool even though it is
not wrapped in a transaction.

`Ddl` has working defaults for everything except `name`, `quote`, `type_name` and
`column_sql`:

```rust
pub trait Ddl {
    fn name(&self) -> &'static str;
    fn quote(&self, ident: &str) -> String;
    fn type_name(&self, ty: &TypeDef) -> String;
    fn column_sql(&self, column: &Column, inline_pk: bool) -> String;

    fn normalise_type(&self, ty: &TypeDef) -> TypeDef { ty.clone() }

    const INLINE_INDEXES: bool = false;
    const CREATE_INDEX_NEEDS_TYPES: bool = false;

    fn quote_table(&self, table: &str) -> String { /* schema.name */ }
    fn literal(&self, value: &Value) -> String { /* SQL literal */ }
    fn create_table(&self, table: &Table) -> String { /* ... */ }
    fn drop_table(&self, table: &str) -> String { /* ... */ }
    fn add_column(&self, table: &str, column: &Column) -> String { /* ... */ }
    fn drop_column(&self, table: &str, column: &str) -> String { /* ... */ }
    fn can_alter_column(&self) -> bool { true }
    fn alter_column(&self, table: &str, from: &Column, to: &Column) -> Vec<String> {
        /* default: drop + add */
    }
    fn create_index(&self, table: &str, index: &Index) -> String { /* ... */ }
    fn drop_index(&self, table: &str, index: &Index) -> String { /* ... */ }
    fn foreign_key_clause(&self, fk: &ForeignKey) -> String { /* ... */ }
    fn add_foreign_key(&self, table: &str, fk: &ForeignKey) -> String { /* ... */ }
    fn drop_foreign_key(&self, table: &str, fk: &ForeignKey) -> String { /* ... */ }
    fn change(&self, change: &Change) -> Vec<String> { self.default_change(change) }
    fn default_change(&self, change: &Change) -> Vec<String> { /* dispatch */ }
    fn create_schema(&self, schema: &Schema) -> Vec<String> { /* ... */ }
    fn apply(&self, changes: &[Change]) -> Vec<String> { /* ... */ }
}
```

Three defaults matter in practice:

- `alter_column` is deliberately blunt: drop the old column and add the new one. Override it
  with a real `ALTER` (MySQL does this with `MODIFY COLUMN`), or set
  `can_alter_column() == false` and require an explicit migration (SQLite does this).
- `drop_index` for MySQL needs the table name, so the method receives it even though SQLite
  and PostgreSQL ignore it.
- `column_sql` is where each database's auto-increment spelling lives. PostgreSQL uses
  `GENERATED BY DEFAULT AS IDENTITY`, SQLite requires `INTEGER PRIMARY KEY AUTOINCREMENT`
  inline, MySQL uses `AUTO_INCREMENT`.
- `INLINE_INDEXES` tells `create_schema` whether `create_table` already wrote the secondary
  indexes. MySQL sets it because a `TEXT`/`BLOB` index needs a prefix length, which only the
  column types can supply. `CREATE_INDEX_NEEDS_TYPES` is declared for the same reason but is
  not yet read anywhere: `create_index` receives only the table name and the index, so a
  dialect that needs the column types has no hook for them yet.
- `change` delegates to `default_change`. Override `change` only for a dialect that handles a
  subset of changes differently; calling `self.change(..)` from inside it recurses forever.

`create_schema` creates the tables in dependency order and then their indexes, so a foreign
key can reference a table that has not been created yet.

Introspection must produce the same normalised IR that `diff` expects: canonical `TypeDef`s,
normalised defaults, primary-key-first columns, sorted indexes and foreign keys. If it does
not, `push` will report a change on every run. The SQLite driver reads `PRAGMA table_info`,
`PRAGMA index_list` and `PRAGMA foreign_key_list`; MySQL reads `information_schema`.

`normalise_type` is the dialect's answer to "which canonical types does the database store
identically?". `push` passes it to `diff_with`, so a database with one integer type must fold
every integer width, and a database without unsigned integers must fold each `UInt` onto the
signed type that holds it. The default is the identity, which is right for a database that
keeps the declared types faithfully.

## A worked example of the seam

`besu::logged(driver)` wraps any driver and reports every statement through `tracing`, with
timing and a slow-query warning. It implements `Driver`, `TransactionDriver` and `SchemaDriver`
by delegation, which is the whole point of the split: a middleware is a plain wrapper and the
query layer never learns it exists. Read `besu/src/logged.rs` after `besu-sqlite` — it is the
smallest way to see what a driver actually has to provide, and the cost design (check
`tracing::enabled!` before formatting anything) is worth copying.

## `execute_statements`

`SchemaDriver` has one method beyond `introspect`: `execute_statements`, which runs a list of
schema statements. The default runs them one at a time and is right for almost every database.
Both SQLite drivers override it because the table rebuild toggles `PRAGMA foreign_keys`, a
*per-connection* setting. Through the sqlx pool the `DROP TABLE` would land on a connection
that still enforces foreign keys and cascade into child rows, so all statements have to reach
one connection; the native driver sends the whole list as one request for the same reason, and
to keep anything else from interleaving with a rebuild. The native PostgreSQL driver overrides
it too, to run the whole list on one pooled connection: `push` is not atomic, but it should
still be one session. The native MySQL driver does the same: DDL commits implicitly, but every
statement of one `push` still belongs to one session. Override it when your statements only
make sense together.

## Choosing a driver at runtime

A query builder is compile-time over a dialect on purpose: the SQL a query produces depends on
the dialect, so one query cannot be shared between two databases that spell it differently.
What can be dynamic is everything around it.

`besu-any` provides `AnyDatabase`, chosen from a connection string:

```rust
use besu_any::AnyDatabase;

let db = AnyDatabase::connect(&std::env::var("DATABASE_URL")?).await?;
db.push_schema(&schema, false).await?;
db.migrate(&Migrator::from_dir("migrations")?).await?;
```

That covers migrations, schema push and raw statements, which is what a config-driven binary
actually needs. For typed queries, match on the variant — the dialect comes back as soon as you
name one — and write the query once as a generic function:

```rust
match db {
    AnyDatabase::Sqlite(db) => list_users(db).await,
    AnyDatabase::Postgres(db) => list_users(db).await,
    AnyDatabase::MySql(db) => list_users(db).await,
}

async fn list_users<Dr: besu::Driver>(db: &besu::Database<Dr>) -> Result<Vec<User>, Dr::Error>
where
    User: besu::Decode<Dr>,
{
    db.select(user).await
}
```

Type erasure is deliberately not offered: `Driver` has associated types and returns `impl
Future`, so erasing it means boxed rows, boxed futures and a runtime decoder — an allocation
per row to solve a problem the `match` already solves.

## The bridge driver

`besu-bridge` is a driver whose "database" is an HTTP endpoint. It exists because a browser
cannot open a socket to PostgreSQL, but it can `fetch` a JSON body: the browser builds the
same typed query, and a server runs the rendered SQL against a real driver.

It is worth reading as a second kind of driver. The sqlx drivers hand bytes to a local
database; the bridge hands values to another process, which means it owns its `Decode` impls
and its parameter encoding, but not the SQL dialect.

### `BridgeDialect<D>`

A driver's `Dialect` is an associated type, and a bridge does not know which database is on
the other end. `Bridge<T, D>` therefore uses `BridgeDialect<D>`, which forwards `D`'s
`PLACEHOLDER`, quoting, capability constants, `function`, `type_name` and `cast_type_name`, and
replaces only `bind`:

```rust
impl<D: Dialect> Dialect for BridgeDialect<D> {
    type Value = BridgeValue; // not D::Value

    const PLACEHOLDER: Placeholder = D::PLACEHOLDER;
    // ... every other constant forwards to D ...

    fn bind(value: Value) -> Result<BridgeValue, Error> {
        BridgeValue::from_value(value)
    }
}
```

`D::bind` is never called, because nothing local needs the dialect's prepared-statement
encoding; the value travels as JSON and the server binds it again with its own dialect. The
one method that cannot be forwarded is `write_statement_suffix`: its argument is `&[D::Value]`
and its purpose is a per-connection prepared-statement cache, which an HTTP request does not
have.

A `Bridge<_, Postgres>` therefore emits exactly what `besu-postgres` would emit, and a
`Bridge<_, MySql>` emits MySQL's spelling, with no second implementation to drift.

### The wire format

Requests and responses are plain `serde` types in `besu_bridge::wire`:

```json
{"sql": "SELECT ... WHERE (\"users\".\"id\" = $1)", "params": [{"t":"int","v":7}], "kind": "query"}
{"columns": ["id","name"], "rows": [[{"t":"int","v":7},{"t":"text","v":"Oscar"}]]}
{"affected": 1}
{"error": {"message": "duplicate key value violates unique constraint"}}
```

`kind` distinguishes `query` from `execute`, because the server has to call `Driver::query`
for one and `Driver::execute` for the other. A value is a tagged object so its type survives
JSON: `{"t":"decimal","v":"123.45"}` is not a float, and `{"t":"uint128","v":"...max..."}` is
decimal text because a 128-bit integer does not fit a JavaScript number. `bytes` and
`geometry` are base64; `json` is a nested JSON document rather than a string containing one;
an `array` carries its element `TypeDef` so the server can bind it again exactly. The complete
table is in the `besu-bridge` crate documentation.

### `Transport` and the `Send` problem

```rust
pub trait Transport: Clone + Send + Sync + 'static {
    fn send(&self, request: Request) -> impl Future<Output = Result<Response, BridgeError>> + Send;
}
```

`Driver` requires a `Send` future. A `web_sys` fetch future holds JavaScript handles and is
`!Send`, so `FetchTransport` does not await it in `send`. It moves the fetch onto
`wasm_bindgen_futures::spawn_local` and returns a future that awaits a
`futures_channel::oneshot::Receiver`. The receiver is `Send` because `Response` and
`BridgeError` are, so the driver's future satisfies the trait without any `unsafe` and without
claiming the handles are shareable — the wasm module is single-threaded, and `spawn_local` is
where the JavaScript work lives.

`MemoryTransport` is the other implementation: a closure plus a request log. It is how the
crate's native and browser tests run a select and an insert with no server.

### The server half

`handle_request(driver, source, request)` is a real implementation, not a stub. It rebuilds a
`Sql` from the request through `D::Dialect`, calls the driver, and serialises the result.
`Driver::Row` is opaque, so the one thing it cannot do generically is read a row; that is
`BridgeSource<D>`:

```rust
pub trait BridgeSource<D: Driver> {
    fn encode_row(&self, row: &D::Row) -> Result<Vec<BridgeValue>, BridgeError>;
    fn affected(&self, output: &D::Output) -> u64;
}
```

A server implements it next to the driver it chose, where `D::Row` is a concrete type it can
read. Nothing is faked: a row the source cannot encode becomes `Response::error`, and a
driver error becomes the same. Column names come from `Driver::column_names` on the first row,
so an empty result set has none; a server that knows its columns can fill
`Response::columns` itself.

### Limitations

- No streaming: one HTTP response carries every row, so `query_stream` uses the default.
- No `TransactionDriver`: a transaction across requests would be a server-side session the
  bridge does not model.
- The browser test uses `MemoryTransport`. `FetchTransport` is covered by compilation and by
  a server that points it at an endpoint; running it end to end needs a server in the test
  process, which the CI job does not start.
- The endpoint runs SQL the client sends. Authenticate and authorise it like any SQL
  execution endpoint; the bridge adds no policy layer of its own.

## Testing a new driver

0. **If the library is synchronous, test the seam first.** The connection thread is where a
   query can hang, lose its transaction or leak, and none of that needs a database server.
   `besu-sqlite/tests/native.rs` is the template: `:memory:`, a commit and a rollback, a
   savepoint, a stream and a reopen of a file.
1. **SQL without a database.** `besu::dry::<MyDialect>()` builds every query and never
   executes it. Assert on `sql.sql()` and `sql.args()`. This catches placeholder and quoting
   mistakes before a server exists.
2. **Round-trip the schema.** Create a database, `push` the declared tables, then assert that
   a second `push` is empty and that `introspect` reports the columns, indexes and foreign
   keys you expect. `besu-sqlite/tests/query.rs` does exactly this in
   `schema_push_converges`, and `besu-postgres/tests/native.rs` does it for a driver that
   shares its introspection with another. `besu-mysql/tests/native.rs` does it for a driver
   speaking a binary protocol, where `information_schema` columns arrive as typed values
   rather than text.
3. **Decode every supported type.** The `Decode` impls are where a driver is most likely to
   be subtly wrong: an unsigned integer that wraps, a timestamp that loses its timezone, a
   `NULL` that becomes a zero.
4. **Test the capability errors.** Ask for `RETURNING` on a database without it, or
   `FOR UPDATE` on SQLite; the error should be the one you intended, not a database syntax
   error.

## Gotchas

- **`bind` is per value, not per statement.** Return `Error::encode` when a single value does
  not fit; do not silently clamp.
- **`write_placeholder`'s index is zero based.** PostgreSQL adds one to spell `$1`.
- **`type_name` serves both `CAST` and DDL.** MySQL's `CAST` accepts a much smaller set of
  target names than its DDL does, so a type map can be correct for `CREATE TABLE` and still
  produce an invalid `CAST`.
- **`is_null` must be infallible.** Return `true` for an index that is out of range rather
  than an error; `Option<T>` relies on it.
- **`row_len` and `Decode::COLUMNS` must agree.** A mismatch shows up as a decode that reads
  the wrong column, not as a clean error.
- **`MAX_PARAMS` is currently enforced for bulk inserts.** Individual statements are not
  pre-checked, so a query with a huge `IN` list still depends on the driver to reject it.
- **`Value` and `Error` are `#[non_exhaustive]`.** Match with a `_` arm; new variants are
  additive.
- **A driver's error type is part of its public API.** Wrapping `besu_core::Error` in the
  driver's own error keeps `?` usable; returning a boxed error loses the ability to match on
  encode versus decode failures.
