//! The libSQL driver's own seam: the cursor, the file, the shared connection and its output.
//!
//! The rest of the suite is shared with `besu-sqlite`'s drivers and exercises the query
//! builders. These tests are about the parts that only libSQL has: a cursor whose rows borrow
//! the statement, a real streaming path, and one connection shared by every clone.
#![allow(missing_docs, clippy::unwrap_used, clippy::panic)]
#![cfg(feature = "native")]
use besu::prelude::*;
use besu::sql;
use besu_libsql::{Libsql, SQLite};

#[derive(Table, Debug, Clone, PartialEq)]
#[besu(table = "people")]
pub struct Person {
    #[besu(primary_key, auto_increment)]
    pub id: i64,
    pub name: String,
    pub age: i32,
}

async fn setup() -> besu::Database<Libsql> {
    let db = Libsql::in_memory().await.unwrap().database();
    db.push([people.def()]).await.unwrap();
    db
}

/// libSQL's `Row` reads through the statement at its current position, so a driver that keeps
/// the rows it collected used to hand back empty values once the cursor had advanced. Collecting
/// many rows and reading them after the query is what pins the copy.
#[tokio::test]
async fn collected_rows_keep_their_values_after_the_cursor_closes() {
    let db = setup().await;
    for index in 0..50 {
        db.insert(people)
            .value(people.insert(format!("Person {index}"), index))
            .await
            .unwrap();
    }

    let rows: Vec<Person> = db
        .select(people)
        .order_by(people.id.asc())
        .all()
        .await
        .unwrap();
    assert_eq!(rows.len(), 50);

    // Read every row after the cursor is gone and after another statement has run.
    let count: i64 = db
        .execute(sql!("SELECT count(*) FROM people"))
        .first::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count, 50);
    for (index, person) in rows.iter().enumerate() {
        assert_eq!(person.name, format!("Person {index}"));
        assert_eq!(person.age, index as i32);
    }
}

#[tokio::test]
async fn a_stream_yields_rows_from_a_connection_and_from_a_transaction() {
    let db = setup().await;
    for index in 0..5 {
        db.insert(people)
            .value(people.insert(format!("Person {index}"), index))
            .await
            .unwrap();
    }

    // Driving the stream one row at a time reads through libSQL's cursor rather than the
    // collected path.
    let statement = db
        .select(people)
        .order_by(people.id.asc())
        .to_sql()
        .unwrap();
    let mut rows = db.stream::<Person>(&statement).await.unwrap();
    let mut seen = 0;
    while let Some(person) = rows.next().await {
        let person = person.unwrap();
        assert_eq!(person.age, seen);
        seen += 1;
    }
    assert_eq!(seen, 5);

    let statement = db
        .select(people)
        .filter(people.age.gt(2))
        .order_by(people.id.asc())
        .to_sql()
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    let mut rows = tx.stream::<Person>(&statement).await.unwrap();
    let mut names = Vec::new();
    while let Some(person) = rows.next().await {
        names.push(person.unwrap().name);
    }
    drop(rows);
    tx.commit().await.unwrap();
    assert_eq!(names, ["Person 3".to_owned(), "Person 4".to_owned()]);
}

#[tokio::test]
async fn a_file_database_persists_across_a_reopen_and_uses_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("people.db");

    {
        let db = Libsql::open(&path).await.unwrap().database();
        db.push([people.def()]).await.unwrap();
        db.insert(people)
            .value(people.insert("Ada", 36))
            .await
            .unwrap();
        let mode: String = db
            .execute(sql!("PRAGMA journal_mode"))
            .first::<String>()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    // The first handle is gone, so this opens the same file from scratch.
    let db = Libsql::new(&path).await.unwrap().database();
    let rows: Vec<Person> = db.select(people).all().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Ada");
    assert_eq!(rows[0].age, 36);
}

#[tokio::test]
async fn output_reports_affected_rows_and_the_last_rowid() {
    let db = setup().await;

    let inserted = db
        .execute(sql!("INSERT INTO people (name, age) VALUES ('Ada', 36)"))
        .await
        .unwrap();
    assert_eq!(inserted.rows_affected(), 1);
    assert_eq!(inserted.last_insert_rowid(), 1);

    db.insert(people)
        .value(people.insert("Grace", 40))
        .await
        .unwrap();

    let updated = db
        .execute(sql!("UPDATE people SET age = age + 1"))
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 2);

    let deleted = db
        .execute(sql!("DELETE FROM people WHERE name = 'Ada'"))
        .await
        .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
}

#[tokio::test]
async fn a_clone_shares_the_one_connection_and_its_transaction() {
    let db = setup().await;
    let clone = db.driver().clone();

    let mut tx = db.begin().await.unwrap();
    tx.insert(people)
        .value(people.insert("Uncommitted", 1))
        .await
        .unwrap();

    // A statement sent through the database, not the transaction, runs on the same connection
    // and therefore inside the open transaction.
    let seen: i64 = db
        .execute(sql!("SELECT count(*) FROM people"))
        .first::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seen, 1);

    tx.rollback().await.unwrap();

    let clone = clone.database();
    let seen: i64 = clone
        .execute(sql!("SELECT count(*) FROM people"))
        .first::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(seen, 0);
}

#[tokio::test]
async fn a_caller_built_database_can_be_wrapped() {
    let database = libsql::Builder::new_local(":memory:")
        .build()
        .await
        .unwrap();
    let driver = Libsql::from_database(database).await.unwrap();

    // The escape hatches expose the handles Besu does not model.
    assert!(driver.libsql_database().connect().is_ok());
    driver
        .connection()
        .execute("CREATE TABLE raw (value INTEGER)", ())
        .await
        .unwrap();

    let db = driver.database();
    let value: i64 = db
        .execute(sql!("SELECT count(*) FROM raw"))
        .first::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(value, 0);
}

/// `Driver::execute` has to drain a statement that returns rows rather than reject it:
/// libSQL's own `execute` refuses one, so a `RETURNING` write, a `PRAGMA` and a `SELECT` all
/// go through the same drain. The output must still describe what the statement changed.
#[tokio::test]
async fn execute_drains_a_statement_that_returns_rows() {
    let db = setup().await;

    let inserted = db
        .execute(sql!(
            "INSERT INTO people (name, age) VALUES ('Ada', 36), ('Grace', 40) RETURNING id"
        ))
        .await
        .unwrap();
    assert_eq!(inserted.rows_affected(), 2);
    assert_eq!(inserted.last_insert_rowid(), 2);

    // A pragma returns a row; executing it drains that row instead of failing.
    let pragma = db.execute(sql!("PRAGMA page_count")).await.unwrap();
    assert_eq!(
        pragma.last_insert_rowid(),
        2,
        "reading a pragma does not insert"
    );

    // A select goes through the same path, and still reports the connection's last insert.
    let select = db
        .execute(sql!("SELECT id, name FROM people ORDER BY id"))
        .await
        .unwrap();
    assert_eq!(select.last_insert_rowid(), 2);
}

/// A live cursor is a resource on the one shared connection. Ending the stream early, or a
/// statement that fails part way through, must leave the connection usable for the next
/// statement rather than stranding the cursor.
#[tokio::test]
async fn ending_a_stream_early_or_with_an_error_leaves_the_connection_usable() {
    let db = setup().await;
    for index in 0..5 {
        db.insert(people)
            .value(people.insert(format!("Person {index}"), index))
            .await
            .unwrap();
    }

    // Drop the stream after its first row.
    let statement = db
        .select(people)
        .order_by(people.id.asc())
        .to_sql()
        .unwrap();
    {
        let mut rows = db.stream::<Person>(&statement).await.unwrap();
        assert_eq!(rows.next().await.unwrap().unwrap().age, 0);
    }
    let count: i64 = db
        .execute(sql!("SELECT count(*) FROM people"))
        .first::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count, 5, "the connection is usable after an early drop");

    // A statement that fails while stepping reports the error and ends the stream.
    let statement = sql!(
        "SELECT CASE WHEN age = 3 THEN abs(-9223372036854775808) ELSE age END \
         FROM people ORDER BY id"
    )
    .render::<SQLite>();
    let mut rows = db.stream::<i32>(&statement).await.unwrap();
    let mut seen = 0;
    let error = loop {
        match rows.next().await {
            Some(Ok(_)) => seen += 1,
            Some(Err(error)) => break error,
            None => panic!("the stream must report the overflow"),
        }
    };
    assert!(error.to_string().contains("integer overflow"), "{error}");
    assert_eq!(seen, 3);
    drop(rows);
    let count: i64 = db
        .execute(sql!("SELECT count(*) FROM people"))
        .first::<i64>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count, 5, "the connection is usable after a failed stream");
}

/// A SQLite rebuild toggles connection-global pragmas and opens its own transaction, so it
/// cannot join a caller's transaction. The refusal must not run any of the rebuild, and the
/// caller's transaction must still be able to commit its own work.
#[tokio::test]
async fn a_schema_rebuild_refuses_to_run_inside_a_callers_transaction() {
    let db = setup().await;

    let mut desired = db.introspect().await.unwrap();
    desired.table_mut("people").unwrap().columns[1].nullable = true;

    let mut tx = db.begin().await.unwrap();
    tx.execute(sql!("INSERT INTO people (name, age) VALUES ('Ada', 36)"))
        .await
        .unwrap();

    let error = db.push_schema_destructive(&desired).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cannot run inside an open transaction"),
        "{error}"
    );

    // The refused rebuild left the caller's transaction alone.
    let seen: Vec<String> = tx
        .execute(sql!("SELECT name FROM people"))
        .all()
        .await
        .unwrap();
    assert_eq!(seen, ["Ada"]);
    tx.commit().await.unwrap();

    // Nothing was rebuilt, and the committed row is still there.
    let nullable = db
        .introspect()
        .await
        .unwrap()
        .table("people")
        .unwrap()
        .column("name")
        .unwrap()
        .nullable;
    assert!(!nullable, "the rebuild must not have run");
    let rows: Vec<Person> = db.select(people).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "Ada");
}
