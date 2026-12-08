use std::{
    fmt,
    future::Future,
    marker::PhantomData,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use besu_core::{Decode, Driver, Error, RowStream, Sql, TransactionDriver};
use besu_schema::Ddl as _;
use besu_sqlite_dialect::rebuild::{
    REBUILD_BEGIN, REBUILD_COMMIT, REBUILD_FOREIGN_KEYS_OFF, REBUILD_FOREIGN_KEYS_ON,
    is_foreign_key_check, split_rebuild,
};
use futures_core::Stream;
use libsql::{Connection, Row, Rows, Transaction, params::Params};

use crate::{SQLite, SQLiteDdl, encode::arguments, introspect};

/// One row of a libSQL result set, with its values copied out of the cursor.
///
/// libSQL's own [`Row`] borrows the statement it came from: advancing the cursor changes what
/// every earlier row reads, and after the last row they all read `NULL`. A row that has to
/// outlive the cursor therefore owns its values. The column names are shared by every row of
/// one statement rather than copied per row.
#[derive(Clone, Debug)]
pub struct LibsqlRow {
    columns: Arc<[String]>,
    values: Vec<libsql::Value>,
}

impl LibsqlRow {
    /// The number of values in the row.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the row has no values.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Whether the value at `index` is `NULL`.
    ///
    /// An out-of-range index reports `true`, matching [`Driver::is_null`].
    pub fn is_null(&self, index: usize) -> bool {
        self.values.get(index).is_none_or(libsql::Value::is_null)
    }

    /// The names of the row's columns, in decode order.
    pub fn column_names(&self) -> Vec<String> {
        self.columns.to_vec()
    }

    /// The value at `index`, or `None` when the row is shorter than the decoder expects.
    pub(crate) fn value(&self, index: usize) -> Option<&libsql::Value> {
        self.values.get(index)
    }
}

/// The column names of a result set, shared by every row.
fn columns_of(rows: &Rows) -> Arc<[String]> {
    let count = rows.column_count().max(0);
    (0..count)
        .filter_map(|index| rows.column_name(index).map(ToOwned::to_owned))
        .collect::<Vec<_>>()
        .into()
}

/// Copy one cursor row into an owned row.
///
/// libSQL's row reads through the statement at its current position, so this has to run while
/// the cursor is still on that row.
fn own(row: &Row, columns: Arc<[String]>) -> Result<LibsqlRow, LibsqlError> {
    let count = row.column_count().max(0);
    let mut values = Vec::with_capacity(count as usize);
    for index in 0..count {
        values.push(row.get_value(index)?);
    }
    Ok(LibsqlRow { columns, values })
}

/// What a statement that returns no rows reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LibsqlOutput {
    rows_affected: u64,
    last_insert_rowid: i64,
}

impl LibsqlOutput {
    /// The number of rows the statement changed.
    pub const fn rows_affected(&self) -> u64 {
        self.rows_affected
    }

    /// The rowid of the most recent successful insert on this connection.
    pub const fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid
    }
}

/// Everything the libSQL driver can fail with.
///
/// A statement rejected by libSQL, a value that cannot be encoded or decoded, and a database
/// that cannot be opened all arrive here, so a caller has one `?` type.
#[derive(Debug)]
#[non_exhaustive]
pub enum LibsqlError {
    /// libSQL rejected a statement, or the database could not be opened.
    Libsql(libsql::Error),
    /// A query carried a value this driver cannot encode, or a column could not be decoded.
    Core(Error),
}

impl fmt::Display for LibsqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Libsql(err) => write!(f, "{err}"),
            Self::Core(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for LibsqlError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Libsql(err) => Some(err),
            Self::Core(err) => Some(err),
        }
    }
}

impl From<libsql::Error> for LibsqlError {
    fn from(err: libsql::Error) -> Self {
        Self::Libsql(err)
    }
}

impl From<Error> for LibsqlError {
    fn from(err: Error) -> Self {
        Self::Core(err)
    }
}

/// A libSQL driver.
///
/// The constructors are asynchronous because opening a libSQL database is: the engine is
/// initialised and, for a replica, the first sync may happen before a connection is handed
/// back.
///
/// Every clone of a [`Libsql`] shares one underlying connection. That is what makes
/// `:memory:` work — an in-memory SQLite database belongs to exactly one connection — and it
/// mirrors `besu-sqlite`'s native driver. The cost is that statements are serialised rather
/// than pooled.
#[derive(Clone)]
pub struct Libsql {
    inner: Arc<LibsqlInner>,
}

struct LibsqlInner {
    database: libsql::Database,
    connection: Connection,
}

impl fmt::Debug for Libsql {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Libsql").finish_non_exhaustive()
    }
}

impl Libsql {
    /// Open a libSQL database file, creating it if it does not exist.
    ///
    /// Foreign keys are enabled, the busy timeout is five seconds, and the journal is switched
    /// to WAL. Those are the defaults the SQLite drivers use.
    pub async fn new(path: impl AsRef<Path>) -> Result<Self, LibsqlError> {
        let database = libsql::Builder::new_local(path).build().await?;
        Self::open_database(database, true).await
    }

    /// Open a libSQL database file.
    ///
    /// This is [`Libsql::new`] under the name that matches the other drivers.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, LibsqlError> {
        Self::new(path).await
    }

    /// Open an in-memory database.
    ///
    /// An in-memory database lives for exactly one connection, and this driver has exactly one,
    /// so every clone of the returned [`Libsql`] sees the same tables.
    pub async fn memory() -> Result<Self, LibsqlError> {
        let database = libsql::Builder::new_local(":memory:").build().await?;
        Self::open_database(database, false).await
    }

    /// Open an in-memory database.
    ///
    /// This is [`Libsql::memory`] under the name that matches the SQLite driver.
    pub async fn in_memory() -> Result<Self, LibsqlError> {
        Self::memory().await
    }

    /// Take ownership of a libSQL database built by the caller.
    ///
    /// This is the escape hatch for configuration Besu does not expose, such as encryption or
    /// a custom HTTP connector. Foreign keys are enabled on the connection this driver opens;
    /// the journal mode is left as the caller configured it.
    pub async fn from_database(database: libsql::Database) -> Result<Self, LibsqlError> {
        Self::open_database(database, false).await
    }

    /// Open a remote libSQL/Turso database.
    ///
    /// Every statement is sent to the server over libSQL's HTTP protocol. There is no local
    /// copy and no transaction support beyond what a single request can carry.
    #[cfg(feature = "remote")]
    #[cfg_attr(docsrs, doc(cfg(feature = "remote")))]
    pub async fn remote(
        url: impl Into<String>,
        auth_token: impl Into<String>,
    ) -> Result<Self, LibsqlError> {
        let database = libsql::Builder::new_remote(url.into(), auth_token.into())
            .build()
            .await?;
        Self::open_database(database, false).await
    }

    /// Open an embedded replica that syncs from a remote primary.
    ///
    /// Writes go to the remote primary by default and become visible locally before the write
    /// returns. Use [`Libsql::libsql_database`] to call `sync` or `sync_interval` on the
    /// underlying handle.
    #[cfg(feature = "replica")]
    #[cfg_attr(docsrs, doc(cfg(feature = "replica")))]
    pub async fn remote_replica(
        path: impl AsRef<Path>,
        url: impl Into<String>,
        auth_token: impl Into<String>,
    ) -> Result<Self, LibsqlError> {
        let database = libsql::Builder::new_remote_replica(path, url.into(), auth_token.into())
            .build()
            .await?;
        Self::open_database(database, false).await
    }

    /// Open a local replica whose frames are applied by the caller.
    ///
    /// This is the lower-level replica mode: nothing is fetched until frames are supplied
    /// through [`Libsql::libsql_database`]. Use [`Libsql::remote_replica`] when libSQL should
    /// talk to the primary itself.
    #[cfg(feature = "replica")]
    #[cfg_attr(docsrs, doc(cfg(feature = "replica")))]
    pub async fn local_replica(path: impl AsRef<Path>) -> Result<Self, LibsqlError> {
        let database = libsql::Builder::new_local_replica(path).build().await?;
        Self::open_database(database, false).await
    }

    /// Wrap this driver in a [`besu::Database`].
    pub fn database(self) -> besu::Database<Self> {
        besu::Database::new(self)
    }

    /// The underlying libSQL database, for replica syncing and anything Besu does not cover.
    pub fn libsql_database(&self) -> &libsql::Database {
        &self.inner.database
    }

    /// The underlying libSQL connection, for anything Besu does not cover.
    pub fn connection(&self) -> &Connection {
        &self.inner.connection
    }

    async fn open_database(database: libsql::Database, wal: bool) -> Result<Self, LibsqlError> {
        let connection = database.connect()?;
        configure(&connection, wal).await?;
        Ok(Self {
            inner: Arc::new(LibsqlInner {
                database,
                connection,
            }),
        })
    }
}

async fn configure(connection: &Connection, wal: bool) -> Result<(), LibsqlError> {
    run_statement(connection, "PRAGMA foreign_keys = ON").await?;
    connection.busy_timeout(Duration::from_secs(5))?;
    if wal {
        // `journal_mode` always returns a row; `run_statement` drains it.
        run_statement(connection, "PRAGMA journal_mode = WAL").await?;
    }
    Ok(())
}

async fn collect(
    connection: &Connection,
    sql: &str,
    params: Params,
) -> Result<Vec<LibsqlRow>, LibsqlError> {
    let mut rows = connection.query(sql, params).await?;
    let columns = columns_of(&rows);
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(own(&row, Arc::clone(&columns))?);
    }
    Ok(out)
}

async fn execute_on(
    connection: &Connection,
    sql: &str,
    params: Params,
) -> Result<LibsqlOutput, LibsqlError> {
    let statement = connection.prepare(sql).await?;
    let affected = if statement.column_count() == 0 {
        statement.execute(params).await? as u64
    } else {
        // `execute` rejects a statement that returns rows. Draining them keeps a `RETURNING`
        // or a `PRAGMA` usable through `Driver::execute`, which is the path the migration
        // runner and the schema writer take.
        let mut rows = statement.query(params).await?;
        while rows.next().await?.is_some() {}
        connection.changes()
    };
    Ok(LibsqlOutput {
        rows_affected: affected,
        last_insert_rowid: connection.last_insert_rowid(),
    })
}

async fn run_statement(connection: &Connection, sql: &str) -> Result<(), LibsqlError> {
    execute_on(connection, sql, Params::None).await.map(|_| ())
}

async fn pragma_bool(connection: &Connection, name: &str) -> Result<bool, LibsqlError> {
    let mut rows = connection
        .query(&format!("PRAGMA {name}"), Params::None)
        .await?;
    match rows.next().await? {
        Some(row) => Ok(row.get::<i64>(0)? != 0),
        None => Ok(false),
    }
}

impl Driver for Libsql {
    type Dialect = SQLite;
    type Error = LibsqlError;
    type Row = LibsqlRow;
    type Output = LibsqlOutput;

    fn error(err: Error) -> Self::Error {
        LibsqlError::Core(err)
    }

    fn row_len(row: &Self::Row) -> usize {
        row.len()
    }

    fn is_null(row: &Self::Row, index: usize) -> bool {
        row.is_null(index)
    }

    /// The column names of the result set.
    ///
    /// libSQL reads these off the statement, so they are always known: a row with no columns
    /// reports an empty header rather than the trait's `None`, which is reserved for a
    /// driver that cannot name its columns at all.
    fn column_names(row: &Self::Row) -> Option<Vec<String>> {
        Some(row.column_names())
    }

    fn decode_text(row: &Self::Row, index: usize) -> Result<String, Self::Error> {
        let mut offset = index;
        <String as Decode<Self>>::decode(row, &mut offset)
    }

    async fn query(&self, sql: &Sql<SQLite>) -> Result<Vec<Self::Row>, Self::Error> {
        let params = arguments(sql)?;
        collect(&self.inner.connection, sql.sql(), params).await
    }

    async fn execute(&self, sql: &Sql<SQLite>) -> Result<Self::Output, Self::Error> {
        let params = arguments(sql)?;
        execute_on(&self.inner.connection, sql.sql(), params).await
    }

    async fn query_stream<'a>(
        &'a self,
        sql: &'a Sql<SQLite>,
    ) -> Result<RowStream<'a, Self>, Self::Error> {
        let params = arguments(sql)?;
        let rows = self.inner.connection.query(sql.sql(), params).await?;
        Ok(Box::pin(LibsqlRowStream::new(rows)) as RowStream<'a, Self>)
    }
}

impl besu::SchemaDriver for Libsql {
    type Ddl = SQLiteDdl;

    async fn introspect(&self) -> Result<besu::schema::Schema, Self::Error> {
        let db = besu::Database::new(self.clone());
        introspect(&db).await
    }

    /// Run every schema statement on the one connection, in order.
    ///
    /// SQLite's table rebuild toggles `PRAGMA foreign_keys`, which is per-connection state.
    /// Sending the whole list through one connection also keeps anything else from
    /// interleaving with a rebuild.
    async fn execute_statements(&self, statements: &[String]) -> Result<(), Self::Error> {
        let connection = &self.inner.connection;
        let mut statements = statements;
        while let Some((statement, rest)) = statements.split_first() {
            if let Some((body, after)) = split_rebuild(statements) {
                if !connection.is_autocommit() {
                    return Err(LibsqlError::Core(Error::invalid_query(
                        "a libSQL schema rebuild cannot run inside an open transaction",
                    )));
                }
                let foreign_keys = pragma_bool(connection, "foreign_keys").await?;
                let legacy_alter_table = pragma_bool(connection, "legacy_alter_table").await?;
                run_statement(connection, REBUILD_FOREIGN_KEYS_OFF).await?;
                let result = async {
                    run_statement(connection, "PRAGMA legacy_alter_table = ON").await?;
                    run_statement(connection, REBUILD_BEGIN).await?;
                    let result = run_rebuild(connection, body).await;
                    if result.is_err() {
                        let _ = run_statement(connection, "ROLLBACK").await;
                    }
                    result
                }
                .await;
                let restore_legacy = run_statement(
                    connection,
                    if legacy_alter_table {
                        "PRAGMA legacy_alter_table = ON"
                    } else {
                        "PRAGMA legacy_alter_table = OFF"
                    },
                )
                .await;
                let restore_foreign_keys = run_statement(
                    connection,
                    if foreign_keys {
                        REBUILD_FOREIGN_KEYS_ON
                    } else {
                        REBUILD_FOREIGN_KEYS_OFF
                    },
                )
                .await;
                result.and(restore_legacy).and(restore_foreign_keys)?;
                statements = after;
            } else {
                run_statement(connection, statement).await?;
                statements = rest;
            }
        }
        Ok(())
    }
}

async fn run_rebuild(connection: &Connection, statements: &[String]) -> Result<(), LibsqlError> {
    let views = valid_views(connection).await?;
    for statement in statements {
        execute_rebuild_statement(connection, statement).await?;
    }
    validate_views(connection, &views).await?;
    run_statement(connection, REBUILD_COMMIT).await
}

/// Views that can be prepared before a rebuild. Invalid pre-existing views are ignored; only a
/// view that used to work and is broken by the rebuild should fail the push.
async fn valid_views(connection: &Connection) -> Result<Vec<String>, LibsqlError> {
    let mut rows = connection
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'view' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            Params::None,
        )
        .await?;
    let mut names = Vec::new();
    while let Some(row) = rows.next().await? {
        names.push(row.get::<String>(0)?);
    }
    drop(rows);

    let mut views = Vec::new();
    for name in names {
        let sql = format!("SELECT * FROM {} LIMIT 0", SQLiteDdl.quote(&name));
        if connection.query(&sql, Params::None).await.is_ok() {
            views.push(name);
        }
    }
    Ok(views)
}

async fn validate_views(connection: &Connection, views: &[String]) -> Result<(), LibsqlError> {
    for view in views {
        let sql = format!("SELECT * FROM {} LIMIT 0", SQLiteDdl.quote(view));
        connection
            .query(&sql, Params::None)
            .await
            .map_err(|error| {
                LibsqlError::Core(Error::invalid_query(format!(
                    "view {view:?} is incompatible with the rebuilt table: {error}"
                )))
            })?;
    }
    Ok(())
}

async fn execute_rebuild_statement(
    connection: &Connection,
    statement: &str,
) -> Result<(), LibsqlError> {
    if !is_foreign_key_check(statement) {
        return run_statement(connection, statement).await;
    }

    let mut rows = connection.query(statement, Params::None).await?;
    if let Some(row) = rows.next().await? {
        let table: String = row.get(0)?;
        let rowid: Option<i64> = row.get(1)?;
        let parent: String = row.get(2)?;
        let constraint: i64 = row.get(3)?;
        let rowid = match rowid {
            Some(rowid) => rowid.to_string(),
            None => "<without rowid>".to_owned(),
        };
        return Err(LibsqlError::Core(Error::invalid_query(format!(
            "foreign key check failed for table {table:?}: row {rowid} references missing parent {parent:?} (constraint {constraint})"
        ))));
    }
    Ok(())
}

/// A transaction on the driver's one connection.
///
/// Dropping the handle without committing rolls back, which libSQL's transaction guard does
/// for the local engine. The lifetime ties the handle to the database it was begun from, so it
/// cannot outlive the `&Database`.
pub struct LibsqlTransaction<'a> {
    transaction: Transaction,
    marker: PhantomData<&'a Libsql>,
}

impl fmt::Debug for LibsqlTransaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LibsqlTransaction").finish_non_exhaustive()
    }
}

impl TransactionDriver for Libsql {
    type Transaction<'a> = LibsqlTransaction<'a>;

    async fn begin<'a>(&'a self) -> Result<Self::Transaction<'a>, Self::Error> {
        let transaction = self.inner.connection.transaction().await?;
        Ok(LibsqlTransaction {
            transaction,
            marker: PhantomData,
        })
    }

    async fn commit<'a>(tx: Self::Transaction<'a>) -> Result<(), Self::Error> {
        let LibsqlTransaction { transaction, .. } = tx;
        transaction.commit().await?;
        Ok(())
    }

    async fn rollback<'a>(tx: Self::Transaction<'a>) -> Result<(), Self::Error> {
        let LibsqlTransaction { transaction, .. } = tx;
        transaction.rollback().await?;
        Ok(())
    }

    async fn txn_query<'c, 'a>(
        tx: &'c mut Self::Transaction<'a>,
        sql: &Sql<SQLite>,
    ) -> Result<Vec<Self::Row>, Self::Error> {
        let params = arguments(sql)?;
        let connection: &Connection = &tx.transaction;
        collect(connection, sql.sql(), params).await
    }

    async fn txn_execute<'c, 'a>(
        tx: &'c mut Self::Transaction<'a>,
        sql: &Sql<SQLite>,
    ) -> Result<Self::Output, Self::Error> {
        let params = arguments(sql)?;
        let connection: &Connection = &tx.transaction;
        execute_on(connection, sql.sql(), params).await
    }

    async fn txn_query_stream<'c, 'a>(
        tx: &'c mut Self::Transaction<'a>,
        sql: &'c Sql<SQLite>,
    ) -> Result<RowStream<'c, Self>, Self::Error> {
        let params = arguments(sql)?;
        let rows = tx.transaction.query(sql.sql(), params).await?;
        Ok(Box::pin(LibsqlRowStream::new(rows)) as RowStream<'c, Self>)
    }
}

/// A stream over libSQL's own cursor.
///
/// `Rows::next` borrows the cursor, so each step moves the cursor into a boxed future and takes
/// it back when the future resolves. That keeps the stream free of self-reference and `unsafe`
/// while still reading one row at a time.
type NextRow = (Rows, libsql::Result<Option<Row>>);

struct LibsqlRowStream {
    rows: Option<Rows>,
    columns: Arc<[String]>,
    pending: Option<Pin<Box<dyn Future<Output = NextRow> + Send>>>,
}

impl LibsqlRowStream {
    fn new(rows: Rows) -> Self {
        let columns = columns_of(&rows);
        Self {
            rows: Some(rows),
            columns,
            pending: None,
        }
    }
}

impl Unpin for LibsqlRowStream {}

impl Stream for LibsqlRowStream {
    type Item = Result<LibsqlRow, LibsqlError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(future) = this.pending.as_mut() {
                match future.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready((rows, result)) => {
                        this.pending = None;
                        match result {
                            Ok(Some(row)) => {
                                let columns = Arc::clone(&this.columns);
                                match own(&row, columns) {
                                    Ok(row) => {
                                        this.rows = Some(rows);
                                        return Poll::Ready(Some(Ok(row)));
                                    }
                                    Err(err) => {
                                        this.rows = None;
                                        return Poll::Ready(Some(Err(err)));
                                    }
                                }
                            }
                            Ok(None) => {
                                this.rows = None;
                                return Poll::Ready(None);
                            }
                            Err(err) => {
                                this.rows = None;
                                return Poll::Ready(Some(Err(err.into())));
                            }
                        }
                    }
                }
            }
            match this.rows.take() {
                Some(rows) => {
                    this.pending = Some(Box::pin(async move {
                        let mut rows = rows;
                        let result = rows.next().await;
                        (rows, result)
                    }));
                }
                None => return Poll::Ready(None),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// Build a row directly, which is the only way to exercise a shape libSQL's own cursor
    /// never produces (an empty header, or fewer values than names).
    fn row(columns: &[&str], values: Vec<libsql::Value>) -> LibsqlRow {
        LibsqlRow {
            columns: columns
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
                .into(),
            values,
        }
    }

    #[test]
    fn a_row_reports_its_length_names_and_nulls() {
        let row = row(
            &["id", "name", "bio"],
            vec![
                libsql::Value::Integer(7),
                libsql::Value::Text("Ada".into()),
                libsql::Value::Null,
            ],
        );

        assert_eq!(row.len(), 3);
        assert!(!row.is_empty());
        assert_eq!(Libsql::row_len(&row), 3);
        assert_eq!(
            Libsql::column_names(&row),
            Some(vec!["id".to_owned(), "name".to_owned(), "bio".to_owned()])
        );
        assert!(!Libsql::is_null(&row, 0));
        assert!(!Libsql::is_null(&row, 1));
        assert!(Libsql::is_null(&row, 2));
        // An out-of-range index is `NULL`, which is what makes an outer-joined row decode as
        // `None` instead of erroring.
        assert!(Libsql::is_null(&row, 3));
    }

    #[test]
    fn a_row_with_no_columns_reports_an_empty_name_list() {
        let row = row(&[], Vec::new());

        assert_eq!(Libsql::row_len(&row), 0);
        assert!(row.is_empty());
        assert!(Libsql::is_null(&row, 0));
        // Every other driver reports the (empty) header; `None` means "cannot name columns",
        // which is not true here: libSQL read the names off the statement.
        assert_eq!(Libsql::column_names(&row), Some(Vec::new()));
        assert_eq!(row.column_names(), Vec::<String>::new());
    }

    #[test]
    fn a_short_row_is_null_past_its_values() {
        let row = row(&["a", "b"], vec![libsql::Value::Null]);

        assert_eq!(Libsql::row_len(&row), 1);
        assert!(Libsql::is_null(&row, 0));
        assert!(Libsql::is_null(&row, 1));
        assert_eq!(
            Libsql::column_names(&row),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
    }
}
